use alloc::{boxed::Box, sync::Arc, vec};
use base64::{Engine, engine::general_purpose::STANDARD};
use core::{fmt, time::Duration};
use iface_platform::UtcClock;
use iface_tls::TlsError;
use rustls::{
    ClientConfig, NamedGroup, PeerMisbehaved, RootCertStore,
    client::Resumption,
    crypto::{ActiveKeyExchange, SharedSecret, SupportedKxGroup},
    pki_types::{CertificateDer, UnixTime, pem::PemObject},
    time_provider::TimeProvider,
};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

struct CertificateTime(Arc<dyn UtcClock>);
impl fmt::Debug for CertificateTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CertificateTime")
    }
}
impl TimeProvider for CertificateTime {
    fn current_time(&self) -> Option<UnixTime> {
        self.0
            .unix_seconds()
            .ok()
            .map(|secs| UnixTime::since_unix_epoch(Duration::from_secs(secs)))
    }
}

// The provider's default KX calls an infallible OsRng API. Instantiate the
// same X25519 primitive from a fallible getrandom fill. The key is used for
// exactly one handshake, and a hardware entropy failure becomes a TLS error.
#[derive(Debug)]
struct X25519;
struct Exchange {
    secret: StaticSecret,
    public: PublicKey,
}

impl SupportedKxGroup for X25519 {
    fn name(&self) -> NamedGroup {
        NamedGroup::X25519
    }
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, rustls::Error> {
        let _span = super::crypto_profile::Span::start("tls.kx.start");
        let mut bits = Zeroizing::new([0u8; 32]);
        getrandom::getrandom(bits.as_mut()).map_err(|_| rustls::Error::FailedToGetRandomBytes)?;
        let secret = StaticSecret::from(*bits);
        let public = PublicKey::from(&secret);
        Ok(Box::new(Exchange { secret, public }))
    }
}

impl ActiveKeyExchange for Exchange {
    fn group(&self) -> NamedGroup {
        NamedGroup::X25519
    }
    fn pub_key(&self) -> &[u8] {
        self.public.as_bytes()
    }
    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, rustls::Error> {
        let _span = super::crypto_profile::Span::start("tls.kx.complete");
        let key: [u8; 32] = peer
            .try_into()
            .map_err(|_| PeerMisbehaved::InvalidKeyShare)?;
        let shared = self.secret.diffie_hellman(&PublicKey::from(key));
        if !shared.was_contributory() {
            return Err(PeerMisbehaved::InvalidKeyShare.into());
        }
        Ok(shared.as_bytes().as_slice().into())
    }
}

pub fn client(
    clock: Arc<dyn UtcClock>,
    extra_ca: Option<&str>,
) -> Result<Arc<ClientConfig>, TlsError> {
    let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(pem) = extra_ca.filter(|s| s.starts_with("-----BEGIN CERTIFICATE-----")) {
        let mut count = 0;
        for cert in CertificateDer::pem_slice_iter(pem.as_bytes()) {
            roots
                .add(cert.map_err(|_| TlsError::InvalidCertificate)?)
                .map_err(|_| TlsError::InvalidCertificate)?;
            count += 1;
        }
        if count == 0 {
            return Err(TlsError::InvalidCertificate);
        }
    } else if let Some(encoded) = extra_ca {
        let der = STANDARD
            .decode(encoded)
            .map_err(|_| TlsError::InvalidCertificate)?;
        roots
            .add(CertificateDer::from(der))
            .map_err(|_| TlsError::InvalidCertificate)?;
    }
    let mut provider = rustls_rustcrypto::provider();
    provider.kx_groups = vec![&X25519];
    provider
        .cipher_suites
        .iter_mut()
        .for_each(super::crypto_profile::instrument);
    let provider = Arc::new(provider);
    let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
        Arc::new(roots),
        provider.clone(),
    )
    .build()
    .map_err(|_| TlsError::InvalidCertificate)?;
    let mut config = ClientConfig::builder_with_details(provider, Arc::new(CertificateTime(clock)))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(super::tls_error)?
        .dangerous()
        .with_custom_certificate_verifier(if agent_base::timing::AVAILABLE {
            Arc::new(super::crypto_profile::Verifier(verifier))
        } else {
            verifier
        })
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config.resumption = Resumption::store(Arc::new(super::tickets::Tickets::new()));
    Ok(Arc::new(config))
}
