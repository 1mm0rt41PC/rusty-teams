//! Optional TLS for the gateway listeners, with a self-signed certificate.
//!
//! The gateway runs on loopback, so there is no public CA to issue it a
//! certificate. [`generate_self_signed`] mints one for `localhost`/`127.0.0.1`;
//! the host app persists the PEM and trusts it in the mail client. At start the
//! app rebuilds a [`rustls::ServerConfig`] from the PEM with
//! [`server_config_from_pem`] and hands it to the listeners, which then speak
//! implicit TLS (the client connects with "SSL/TLS", not STARTTLS).

use std::sync::Arc;

use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

/// A ready-to-serve TLS configuration. Callers get one from
/// [`server_config_from_pem`] and hand it to the gateway listeners.
pub type TlsConfig = Arc<ServerConfig>;

/// A self-signed certificate and its private key, both PEM-encoded.
#[derive(Debug, Clone)]
pub struct SelfSigned {
    pub cert_pem: String,
    pub key_pem: String,
}

#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("could not generate a certificate: {0}")]
    Generate(String),
    #[error("the stored certificate or key is unreadable: {0}")]
    Pem(String),
    #[error("the certificate and key could not be loaded: {0}")]
    Config(String),
}

/// Mint a self-signed certificate for the given SANs (DNS names or IP literals),
/// e.g. `["localhost", "127.0.0.1"]`.
pub fn generate_self_signed(hosts: &[String]) -> Result<SelfSigned, TlsError> {
    let certified = rcgen::generate_simple_self_signed(hosts.to_vec())
        .map_err(|error| TlsError::Generate(error.to_string()))?;
    Ok(SelfSigned {
        cert_pem: certified.cert.pem(),
        key_pem: certified.key_pair.serialize_pem(),
    })
}

/// Build a server TLS configuration from a PEM certificate chain and private key.
pub fn server_config_from_pem(cert_pem: &str, key_pem: &str) -> Result<TlsConfig, TlsError> {
    let certs = rustls_pemfile::certs(&mut cert_pem.as_bytes())
        .collect::<Result<Vec<CertificateDer<'static>>, _>>()
        .map_err(|error| TlsError::Pem(error.to_string()))?;
    if certs.is_empty() {
        return Err(TlsError::Pem("no certificate in the PEM".to_owned()));
    }
    let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut key_pem.as_bytes())
        .map_err(|error| TlsError::Pem(error.to_string()))?
        .ok_or_else(|| TlsError::Pem("no private key in the PEM".to_owned()))?;
    let config = ServerConfig::builder_with_provider(
        rustls::crypto::ring::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .map_err(|error| TlsError::Config(error.to_string()))?
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .map_err(|error| TlsError::Config(error.to_string()))?;
    Ok(Arc::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_generated_cert_builds_a_server_config() {
        let signed =
            generate_self_signed(&["localhost".to_owned(), "127.0.0.1".to_owned()]).unwrap();
        assert!(signed.cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(signed.key_pem.contains("PRIVATE KEY"));
        server_config_from_pem(&signed.cert_pem, &signed.key_pem).unwrap();
    }

    #[test]
    fn broken_pem_is_rejected() {
        assert!(server_config_from_pem("not a cert", "not a key").is_err());
    }
}
