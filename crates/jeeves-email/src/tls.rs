//! TLS for IMAP: public certificate authorities for ordinary mail servers, or
//! one pinned certificate for Proton Mail Bridge, which makes its own.
//!
//! A pinned connection accepts exactly that certificate and still checks that
//! the server holds its private key (the handshake signature); the host name
//! isn't checked, since Bridge's certificate names 127.0.0.1.

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rustls::DigitallySignedStruct;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

fn builder() -> rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier> {
    rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports the default TLS versions")
}

/// Trusts the public certificate authorities.
pub fn public_roots() -> rustls::ClientConfig {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    builder()
        .with_root_certificates(roots)
        .with_no_client_auth()
}

/// Trusts exactly `cert` (DER).
pub fn pinned(cert: Vec<u8>) -> rustls::ClientConfig {
    builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned {
            cert,
            seen: None,
            provider: provider(),
        }))
        .with_no_client_auth()
}

/// Accepts any certificate and records it: only for `jeeves proton-cert`,
/// where the admin checks the fingerprint.
pub fn capture() -> (rustls::ClientConfig, Arc<Mutex<Option<Vec<u8>>>>) {
    let seen = Arc::new(Mutex::new(None));
    let config = builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned {
            cert: Vec::new(),
            seen: Some(seen.clone()),
            provider: provider(),
        }))
        .with_no_client_auth();
    (config, seen)
}

#[derive(Debug)]
struct Pinned {
    cert: Vec<u8>,
    /// Capturing: accept anything, keep what was offered.
    seen: Option<Arc<Mutex<Option<Vec<u8>>>>>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if let Some(seen) = &self.seen {
            *seen.lock().unwrap() = Some(end_entity.as_ref().to_vec());
            return Ok(ServerCertVerified::assertion());
        }
        if end_entity.as_ref() == self.cert.as_slice() {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "the server's certificate isn't the pinned one (run jeeves proton-cert again if Bridge was reinstalled)".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// The first certificate in a PEM file, as DER.
pub fn pem_to_der(pem: &str) -> Result<Vec<u8>> {
    let begin = "-----BEGIN CERTIFICATE-----";
    let start = pem.find(begin).context("no certificate in the PEM file")? + begin.len();
    let end = pem[start..]
        .find("-----END CERTIFICATE-----")
        .context("the certificate in the PEM file isn't closed")?;
    let body: String = pem[start..start + end]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let der = STANDARD
        .decode(body)
        .context("the certificate isn't valid base64")?;
    if der.is_empty() {
        bail!("the certificate is empty");
    }
    Ok(der)
}

pub fn der_to_pem(der: &[u8]) -> String {
    let b64 = STANDARD.encode(der);
    let mut out = String::from("-----BEGIN CERTIFICATE-----\n");
    for line in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(line).expect("base64 is ASCII"));
        out.push('\n');
    }
    out.push_str("-----END CERTIFICATE-----\n");
    out
}

/// SHA-256 fingerprint as colon-separated hex, as Bridge and openssl show it.
pub fn fingerprint(der: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, der);
    digest
        .as_ref()
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}
