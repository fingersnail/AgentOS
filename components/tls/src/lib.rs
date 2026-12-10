#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
mod config;
mod crypto_profile;
#[cfg(target_os = "none")]
mod records;
mod session;
#[cfg(test)]
mod tests;
mod tickets;
mod transcript_hash;

use alloc::{boxed::Box, sync::Arc};
use iface_measure::{Measurements, Record};
use iface_platform::{Clock, CpuId, UtcClock};
use iface_tcp::Connection;
use iface_tls::{Session, Tls, TlsError};
use rustls::{
    CertificateError, ClientConfig, Error, client::UnbufferedClientConnection,
    pki_types::ServerName,
};

fn tls_error(e: Error) -> TlsError {
    match e {
        Error::InvalidCertificate(
            CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
        ) => TlsError::HostnameMismatch,
        Error::InvalidCertificate(_) | Error::NoCertificatesPresented => {
            TlsError::InvalidCertificate
        }
        Error::FailedToGetCurrentTime => TlsError::UntrustedTime,
        Error::FailedToGetRandomBytes => TlsError::EntropyUnavailable,
        _ => TlsError::HandshakeFailed,
    }
}

#[derive(Clone)]
pub struct Telemetry {
    pub clock: Arc<dyn Clock>,
    pub measurements: Arc<dyn Measurements>,
    pub cpu: fn() -> CpuId,
}
impl Telemetry {
    fn active(&self) -> bool {
        self.measurements.enabled() || agent_base::timing::active()
    }
    fn read(&self, delivered: &mut u64, bytes: usize) {
        if agent_base::timing::AVAILABLE {
            *delivered += bytes as u64;
            agent_base::timing::mark("tls.deliver", *delivered, bytes as u64);
        }
        self.record("tls.read.bytes", bytes as u64);
    }
    fn record(&self, kind: &'static str, value: u64) {
        if kind.starts_with("tls.handshake.") {
            agent_base::timing::mark(kind, value, 0);
        }
        if !self.measurements.enabled() {
            return;
        }
        self.measurements.record(Record {
            time_ns: self.clock.now_ns(),
            cpu: (self.cpu)(),
            kind: kind.into(),
            object: None,
            activity: None,
            cause: None,
            value,
        });
    }
}

pub struct Client {
    config: Arc<ClientConfig>,
    utc: Arc<dyn UtcClock>,
    telemetry: Telemetry,
}
impl Client {
    pub fn new(
        utc: Arc<dyn UtcClock>,
        extra_ca: Option<&str>,
        telemetry: Telemetry,
    ) -> Result<Self, TlsError> {
        Ok(Self {
            config: config::client(utc.clone(), extra_ca)?,
            utc,
            telemetry,
        })
    }
}
impl Tls for Client {
    fn connect(&self, name: &str, tcp: Box<dyn Connection>) -> Result<Box<dyn Session>, TlsError> {
        let name = ServerName::try_from(name)
            .map_err(|_| TlsError::InvalidName)?
            .to_owned();
        self.utc
            .unix_seconds()
            .map_err(|_| TlsError::UntrustedTime)?;
        let start = self
            .telemetry
            .active()
            .then(|| self.telemetry.clock.now_ns());
        agent_base::timing::mark("tls.start", 0, 0);
        let connection =
            UnbufferedClientConnection::new(self.config.clone(), name).map_err(tls_error)?;
        Ok(Box::new(session::Stream::new(
            tcp,
            connection,
            self.telemetry.clone(),
            start,
        )))
    }
}

#[cfg(target_os = "none")]
pub fn install(r: &mut agent_assembly::Registry) {
    use iface_platform::BootConfig;
    let telemetry = Telemetry {
        clock: r.require::<Arc<dyn Clock>>().clone(),
        measurements: r.require::<Arc<dyn Measurements>>().clone(),
        cpu: *r.require::<fn() -> CpuId>(),
    };
    let settings = r.require::<Arc<dyn BootConfig>>();
    let extra = match (
        settings.get("TLS_CA_PEM"),
        settings.get("TLS_CA_DER_BASE64"),
    ) {
        (Some(_), Some(_)) => panic!("conflicting TLS root settings"),
        (pem, der) => pem.or(der),
    };
    let client = Client::new(r.require::<Arc<dyn UtcClock>>().clone(), extra, telemetry)
        .expect("invalid TLS configuration");
    r.provide::<Arc<dyn Tls>>(Arc::new(client));
}
