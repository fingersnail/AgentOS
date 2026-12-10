use agent_base::timing;
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    hmac,
    tls13::{Hkdf, HkdfExpander, OkmBlock, OutputLengthError},
};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CipherSuiteCommon, DigitallySignedStruct, DistinguishedName, Error, SignatureScheme,
    SupportedCipherSuite, Tls13CipherSuite,
};

pub(super) struct Span(&'static str, u64);

impl Span {
    pub fn start(name: &'static str) -> Self {
        Self(name, timing::now())
    }
}
impl Drop for Span {
    fn drop(&mut self) {
        if self.1 != 0 {
            let end = timing::now();
            timing::at(end, self.0, end.saturating_sub(self.1), 0);
        }
    }
}

#[derive(Debug)]
pub(super) struct Verifier(pub Arc<dyn ServerCertVerifier>);
impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let _span = Span::start("tls.certificate");
        self.0.verify_server_cert(end, chain, name, ocsp, now)
    }
    fn verify_tls12_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.0.verify_tls12_signature(msg, cert, sig)
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let _span = Span::start("tls.signature");
        self.0.verify_tls13_signature(msg, cert, sig)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
    fn requires_raw_public_keys(&self) -> bool {
        self.0.requires_raw_public_keys()
    }
    fn root_hint_subjects(&self) -> Option<&[DistinguishedName]> {
        self.0.root_hint_subjects()
    }
}

struct Kdf(&'static dyn Hkdf);
struct Expander(Box<dyn HkdfExpander>);
fn expanders(f: impl FnOnce() -> Box<dyn HkdfExpander>) -> Box<dyn HkdfExpander> {
    let span = Span::start("tls.kdf");
    let expander = f();
    if span.1 == 0 {
        expander
    } else {
        Box::new(Expander(expander))
    }
}
impl Hkdf for Kdf {
    fn extract_from_zero_ikm(&self, salt: Option<&[u8]>) -> Box<dyn HkdfExpander> {
        expanders(|| self.0.extract_from_zero_ikm(salt))
    }
    fn extract_from_secret(&self, salt: Option<&[u8]>, secret: &[u8]) -> Box<dyn HkdfExpander> {
        expanders(|| self.0.extract_from_secret(salt, secret))
    }
    fn expander_for_okm(&self, okm: &OkmBlock) -> Box<dyn HkdfExpander> {
        expanders(|| self.0.expander_for_okm(okm))
    }
    fn hmac_sign(&self, key: &OkmBlock, msg: &[u8]) -> hmac::Tag {
        let _span = Span::start("tls.kdf");
        self.0.hmac_sign(key, msg)
    }
}
impl HkdfExpander for Expander {
    fn expand_slice(&self, info: &[&[u8]], output: &mut [u8]) -> Result<(), OutputLengthError> {
        let _span = Span::start("tls.kdf");
        self.0.expand_slice(info, output)
    }
    fn expand_block(&self, info: &[&[u8]]) -> OkmBlock {
        let _span = Span::start("tls.kdf");
        self.0.expand_block(info)
    }
    fn hash_len(&self) -> usize {
        self.0.hash_len()
    }
}

const fn original(s: SupportedCipherSuite) -> &'static Tls13CipherSuite {
    match s {
        SupportedCipherSuite::Tls13(s) => s,
        #[allow(unreachable_patterns)]
        _ => panic!("TLS 1.3 required"),
    }
}
const fn wrap(
    s: &'static Tls13CipherSuite,
    hkdf: &'static dyn Hkdf,
    aead_alg: &'static dyn rustls::crypto::cipher::Tls13AeadAlgorithm,
) -> Tls13CipherSuite {
    Tls13CipherSuite {
        common: CipherSuiteCommon {
            suite: s.common.suite,
            hash_provider: match s.common.suite {
                rustls::CipherSuite::TLS13_AES_128_GCM_SHA256
                | rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256 => {
                    &crate::transcript_hash::TranscriptHash
                }
                _ => s.common.hash_provider,
            },
            confidentiality_limit: s.common.confidentiality_limit,
        },
        hkdf_provider: hkdf,
        aead_alg,
        quic: s.quic,
    }
}
macro_rules! measured_suite {
    ($name:ident, $aes:literal) => {{
        const BASE: &Tls13CipherSuite = original(rustls_rustcrypto::$name);
        static KDF: Kdf = Kdf(BASE.hkdf_provider);
        #[cfg(target_os = "none")]
        static ACCEL: crate::records::AesGcm = crate::records::AesGcm(BASE.aead_alg);
        static SUITE: Tls13CipherSuite = {
            #[cfg(target_os = "none")]
            let algorithm = if $aes { &ACCEL } else { BASE.aead_alg };
            #[cfg(not(target_os = "none"))]
            let algorithm = BASE.aead_alg;
            let hkdf = if timing::AVAILABLE {
                &KDF
            } else {
                BASE.hkdf_provider
            };
            wrap(BASE, hkdf, algorithm)
        };
        SupportedCipherSuite::Tls13(&SUITE)
    }};
}
pub(super) fn instrument(s: &mut SupportedCipherSuite) {
    use rustls::CipherSuite::*;
    *s = match s.suite() {
        TLS13_AES_128_GCM_SHA256 => measured_suite!(TLS13_AES_128_GCM_SHA256, true),
        TLS13_AES_256_GCM_SHA384 => measured_suite!(TLS13_AES_256_GCM_SHA384, true),
        TLS13_CHACHA20_POLY1305_SHA256 => measured_suite!(TLS13_CHACHA20_POLY1305_SHA256, false),
        _ => *s,
    };
}
