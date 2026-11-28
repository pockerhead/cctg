//! The certificate pin of the cctg hub (TASK-035), shared by the hub's
//! clients: cctg devices and the frontend client (TASK-103).

use std::fmt;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, aws_lc_rs};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use subtle::ConstantTimeEq;

/// sha256 of a DER certificate: what a device pins. Not a secret.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct CertPin([u8; 32]);

impl CertPin {
    /// 64 hex digits, any case, `:` or spaces between them allowed; an
    /// `openssl x509 -fingerprint -sha256` line (`sha256 Fingerprint=AB:..`)
    /// is taken as it is printed.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.rsplit_once('=').map_or(text, |(_, value)| value);
        let digits: Vec<u8> = text
            .bytes()
            .filter(|byte| !matches!(byte, b':' | b' '))
            .collect();
        if digits.len() != 64 {
            return None;
        }
        let mut pin = [0u8; 32];
        for (index, pair) in digits.chunks(2).enumerate() {
            let pair = std::str::from_utf8(pair).ok()?;
            pin[index] = u8::from_str_radix(pair, 16).ok()?;
        }
        // `from_str_radix` takes a sign: "+f" must not pass as a digit pair.
        digits
            .iter()
            .all(u8::is_ascii_hexdigit)
            .then_some(Self(pin))
    }

    pub fn of(der: &[u8]) -> Self {
        let digest = ::aws_lc_rs::digest::digest(&::aws_lc_rs::digest::SHA256, der);
        let mut pin = [0u8; 32];
        pin.copy_from_slice(digest.as_ref());
        Self(pin)
    }

    fn matches(&self, der: &[u8]) -> bool {
        bool::from(Self::of(der).0.ct_eq(&self.0))
    }
}

/// `AB:CD:...`, as openssl prints it.
impl fmt::Display for CertPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str(":")?;
            }
            write!(f, "{byte:02X}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for CertPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CertPin({self})")
    }
}

/// The crypto provider shared by the hub and its clients.
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(aws_lc_rs::default_provider())
}

/// Accepts exactly the pinned certificate; the handshake signature is
/// checked as usual.
#[derive(Debug)]
struct Pinned {
    pin: CertPin,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if self.pin.matches(end_entity.as_ref()) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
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
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// The client side of TLS 1.3 accepting only the certificate `pin`.
pub fn pinned_config(pin: CertPin) -> Result<Arc<rustls::ClientConfig>, rustls::Error> {
    let provider = provider();
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned { pin, provider }))
        .with_no_client_auth();
    Ok(Arc::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FP: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn pins_parse_in_every_usual_spelling() {
        let pin = CertPin::parse(FP).unwrap();
        assert_eq!(pin, CertPin::of(b"abc"));
        let colons = pin.to_string();
        assert_eq!(colons.len(), 64 + 31);
        assert_eq!(CertPin::parse(&colons), Some(pin));
        assert_eq!(CertPin::parse(&FP.to_uppercase()), Some(pin));
        assert_eq!(
            CertPin::parse(&format!("sha256 Fingerprint={colons}")),
            Some(pin)
        );
        for bad in [
            "",
            "abc",
            &FP[..62],
            &format!("{FP}00"),
            &FP.replace('b', "g"),
        ] {
            assert_eq!(CertPin::parse(bad), None, "{bad}");
        }
        let signed = format!("+f{}", &FP[2..]);
        assert_eq!(CertPin::parse(&signed), None);
    }
}
