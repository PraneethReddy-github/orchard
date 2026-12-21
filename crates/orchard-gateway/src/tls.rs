//! The server certificate, replaced while running when the files change.

use std::path::Path;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use rustls::ServerConfig;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use tokio::time::{Instant, MissedTickBehavior, interval_at};
use tokio_rustls::TlsAcceptor;

use crate::error::Error;

#[expect(deprecated, reason = "the ring provider only has this constructor")]
fn provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

#[derive(Debug)]
pub struct Live(RwLock<Arc<CertifiedKey>>);

impl ResolvesServerCert for Live {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(
            self.0
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
    }
}

/// The file contents, to notice changes.
#[derive(PartialEq)]
pub struct Pem {
    certificate: Vec<u8>,
    key: Vec<u8>,
}

impl Pem {
    async fn read(certificate: &Path, key: &Path) -> Result<Self, Error> {
        let read = async |path: &Path| {
            tokio::fs::read(path)
                .await
                .map_err(|e| Error::Certificate(format!("cannot read {}: {e}", path.display())))
        };
        Ok(Self {
            certificate: read(certificate).await?,
            key: read(key).await?,
        })
    }

    fn parse(&self) -> Result<CertifiedKey, Error> {
        let unusable = |e: &dyn std::fmt::Display| Error::Certificate(e.to_string());
        let chain = CertificateDer::pem_slice_iter(&self.certificate)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| unusable(&e))?;
        if chain.is_empty() {
            return Err(Error::Certificate(
                "the certificate file holds no certificate".into(),
            ));
        }
        let key = PrivateKeyDer::from_pem_slice(&self.key).map_err(|e| unusable(&e))?;
        let pair = CertifiedKey::from_der(chain, key, &provider()).map_err(|e| unusable(&e))?;
        pair.keys_match().map_err(|e| unusable(&e))?;
        Ok(pair)
    }
}

pub async fn load(certificate: &Path, key: &Path) -> Result<(TlsAcceptor, Arc<Live>, Pem), Error> {
    let pem = Pem::read(certificate, key).await?;
    let live = Arc::new(Live(RwLock::new(Arc::new(pem.parse()?))));
    let mut config = ServerConfig::builder_with_provider(Arc::new(provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Certificate(e.to_string()))?
        .with_no_client_auth()
        .with_cert_resolver(live.clone());
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok((TlsAcceptor::from(Arc::new(config)), live, pem))
}

/// A file that cannot be used leaves the certificate in place.
pub async fn reload(
    live: Arc<Live>,
    certificate: &Path,
    key: &Path,
    mut seen: Pem,
    every: Duration,
) {
    let mut ticks = interval_at(Instant::now() + every, every);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let Ok(now) = Pem::read(certificate, key).await else {
            tracing::warn!("the certificate files cannot be read, keeping the old certificate");
            continue;
        };
        if now == seen {
            continue;
        }
        match now.parse() {
            Ok(pair) => {
                *live.0.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(pair);
                tracing::info!("loaded a new certificate");
            }
            Err(error) => {
                tracing::warn!(%error, "the new certificate is not usable, keeping the old one")
            }
        }
        seen = now;
    }
}
