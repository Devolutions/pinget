//! Verifies MSIX packages in-process with the psign libraries.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use psign_core::trust_verify_msix::{
    msix_options_with_auto_authroot, trust_verify_msix_current_or_timestamp, verify_msix_signature_without_trust,
};
use psign_core::trust_verify_pe::TrustVerifyPeOptions;
use x509_cert::Certificate;
use x509_cert::der::asn1::ObjectIdentifier;
use x509_cert::der::{Decode, Tag, Tagged};
use x509_cert::ext::pkix::ExtendedKeyUsage;

use crate::{PublisherError, Result};

const EXTENDED_KEY_USAGE: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.37");
const CODE_SIGNING: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.3.3");

/// How much of a signature [`verify`] checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SignaturePolicy {
    /// A package signed by this publication: the signer certificate must be currently valid and trusted.
    NewlySigned,
    /// An already published package: the chain must be trusted, but a certificate that has expired
    /// since signing is left to psign's trust verification, which honours timestamps.
    Published,
    /// The previously published package about to be replaced: digests and signer only, so an
    /// expired or rotated signing certificate never blocks the next publication.
    Superseded,
}

/// Verifies the package digests, its signer against `publisher`, and (unless `policy` is
/// [`SignaturePolicy::Superseded`]) its certificate chain.
///
/// Without `trusted_ca`, Windows uses the operating-system trust store (`signtool verify /pa`
/// semantics) and other platforms use operating-system CA roots with psign's portable chain policy.
pub(crate) fn verify(package: &Path, publisher: &str, trusted_ca: &[PathBuf], policy: SignaturePolicy) -> Result<()> {
    let mut file = File::options();
    file.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // Keep the path bound to these bytes while WinVerifyTrust reopens it.
        file.share_mode(1);
    }
    let mut file = file.open(package)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let certificate = verify_msix_signature_without_trust(&bytes, "msix")
        .map_err(|error| PublisherError::Invalid(format!("MSIX signature verification failed: {error:#}")))?;
    check_signing_certificate(&certificate, publisher, policy == SignaturePolicy::NewlySigned)?;
    if policy == SignaturePolicy::Superseded {
        return Ok(());
    }
    #[cfg(windows)]
    if trusted_ca.is_empty() {
        return psign_core::windows::verify_authenticode_path(package).map_err(|error| trust_error(&error));
    }
    let options = TrustVerifyPeOptions {
        trusted_ca_files: trusted_ca.to_vec(),
        ..Default::default()
    };
    let (options, _) = msix_options_with_auto_authroot(&options).map_err(|error| trust_error(&error))?;
    trust_verify_msix_current_or_timestamp(&bytes, "msix", &options)
        .map(|_| ())
        .map_err(|error| trust_error(&error))
}

/// Verifies digests, CMS signature, publisher subject match, Code Signing EKU, and current
/// certificate validity without checking a trust store (used after inline signing in `package`).
pub(crate) fn verify_package_signature(package: &Path, publisher: &str) -> Result<()> {
    let bytes = std::fs::read(package)?;
    let certificate = verify_msix_signature_without_trust(&bytes, "msix")
        .map_err(|error| PublisherError::Invalid(format!("MSIX signature verification failed: {error:#}")))?;
    check_signing_certificate(&certificate, publisher, true)
}

fn trust_error(error: &impl std::fmt::Display) -> PublisherError {
    PublisherError::Invalid(format!(
        "MSIX signature trust verification failed: {error:#}\n\
         Pass --trusted-ca with the signing root certificate when it is not trusted by default."
    ))
}
/// Requires the signer subject to match the package publisher, the Code Signing EKU and, when
/// `require_current_validity` is set, current validity.
pub(crate) fn check_signing_certificate(der: &[u8], publisher: &str, require_current_validity: bool) -> Result<()> {
    let certificate = Certificate::from_der(der)
        .map_err(|_| PublisherError::Invalid("signing certificate could not be parsed".to_owned()))?;
    let tbs = &certificate.tbs_certificate;
    let subject = windows_name(&tbs.subject);
    if !subject.eq_ignore_ascii_case(publisher) {
        return Err(PublisherError::Invalid(format!(
            "signing certificate subject does not match --publisher (expected {publisher:?}, found {subject:?})"
        )));
    }
    let now = SystemTime::now();
    if require_current_validity
        && (now < tbs.validity.not_before.to_system_time() || now > tbs.validity.not_after.to_system_time())
    {
        return Err(PublisherError::Invalid(
            "signing certificate is not currently valid".to_owned(),
        ));
    }
    let code_signing = tbs
        .extensions
        .iter()
        .flatten()
        .filter(|extension| extension.extn_id == EXTENDED_KEY_USAGE)
        .filter_map(|extension| ExtendedKeyUsage::from_der(extension.extn_value.as_bytes()).ok())
        .any(|usage| usage.0.contains(&CODE_SIGNING));
    if !code_signing {
        return Err(PublisherError::Invalid(
            "signing certificate must include the Code Signing enhanced key usage".to_owned(),
        ));
    }
    Ok(())
}

/// Formats a distinguished name like Windows `X509Certificate2.Subject`, which MSIX
/// `Identity/@Publisher` must match: most specific RDN first, `, ` separators.
fn windows_name(name: &x509_cert::name::Name) -> String {
    name.0
        .iter()
        .rev()
        .map(|rdn| {
            rdn.0
                .iter()
                .map(|attribute| {
                    format!(
                        "{}={}",
                        attribute_name(&attribute.oid),
                        attribute_value(&attribute.value)
                    )
                })
                .collect::<Vec<_>>()
                .join(" + ")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn attribute_name(oid: &ObjectIdentifier) -> String {
    let name = match oid.to_string().as_str() {
        "2.5.4.3" => "CN",
        "2.5.4.4" => "SN",
        "2.5.4.5" => "SERIALNUMBER",
        "2.5.4.6" => "C",
        "2.5.4.7" => "L",
        "2.5.4.8" => "S",
        "2.5.4.9" => "STREET",
        "2.5.4.10" => "O",
        "2.5.4.11" => "OU",
        "2.5.4.12" => "T",
        "2.5.4.17" => "PostalCode",
        "2.5.4.42" => "G",
        "2.5.4.43" => "I",
        "1.2.840.113549.1.9.1" => "E",
        "0.9.2342.19200300.100.1.1" => "UID",
        "0.9.2342.19200300.100.1.25" => "DC",
        other => return format!("OID.{other}"),
    };
    name.to_owned()
}

/// Renders a string value, quoted as needed, or any other ASN.1 value as unquoted `#<DER hex>`.
fn attribute_value(value: &x509_cert::attr::AttributeValue) -> String {
    let bytes = value.value();
    let text = match value.tag() {
        Tag::Utf8String | Tag::PrintableString | Tag::Ia5String | Tag::VisibleString => {
            String::from_utf8_lossy(bytes).into_owned()
        }
        Tag::TeletexString => bytes.iter().copied().map(char::from).collect(),
        Tag::BmpString => {
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_be_bytes(*pair))
                .collect();
            String::from_utf16_lossy(&units)
        }
        _ => {
            let encoded = x509_cert::der::Encode::to_der(value).unwrap_or_default();
            return format!(
                "#{}",
                encoded.iter().map(|byte| format!("{byte:02X}")).collect::<String>()
            );
        }
    };
    quote_value(&text)
}

fn quote_value(value: &str) -> String {
    let needs_quotes = value.is_empty()
        || value.starts_with(' ')
        || value.ends_with(' ')
        || value.contains([',', '+', '=', '"', '\n', '\r', '<', '>', '#', ';']);
    if needs_quotes {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;

    use super::*;

    // Self-signed P-256 certificates for `CN=Pinget Signer, O="Example, Inc."`, generated with
    // .NET `CertificateRequest`: Code Signing EKU valid 2020-2120, Server Authentication EKU
    // valid 2020-2120, and Code Signing EKU valid only 2000-2001.
    const CODE_SIGNING_CERTIFICATE: &str = "MIIBbjCCARWgAwIBAgIILqeVB9jlmbYwCgYIKoZIzj0EAwIwMDEWMBQGA1UEChMNRXhhbXBsZSwgSW5jLjEWMBQGA1UEAxMNUGluZ2V0IFNpZ25lcjAgFw0yMDAxMDEwMDAwMDBaGA8yMTIwMDEwMTAwMDAwMFowMDEWMBQGA1UEChMNRXhhbXBsZSwgSW5jLjEWMBQGA1UEAxMNUGluZ2V0IFNpZ25lcjBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABAnEqQFwHpVKOl9KXaBEHZZr/3uyj75uoYRvoyeSLE/T364LUGS6tscLdMf65OEncne+oq7/NPDPApiIuP3GGpCjFzAVMBMGA1UdJQQMMAoGCCsGAQUFBwMDMAoGCCqGSM49BAMCA0cAMEQCIB+T6jLBcFE+sLQ17Y6SOugN2mSGYRhURMXLA+xIbuRxAiBpsyRI+uTH4IkxsS9aNQAC0NW6CiVuGCH/EY3au63pfg==";
    const SERVER_AUTH_CERTIFICATE: &str = "MIIBbzCCARWgAwIBAgIIEcWCzfgUnKAwCgYIKoZIzj0EAwIwMDEWMBQGA1UEChMNRXhhbXBsZSwgSW5jLjEWMBQGA1UEAxMNUGluZ2V0IFNpZ25lcjAgFw0yMDAxMDEwMDAwMDBaGA8yMTIwMDEwMTAwMDAwMFowMDEWMBQGA1UEChMNRXhhbXBsZSwgSW5jLjEWMBQGA1UEAxMNUGluZ2V0IFNpZ25lcjBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABKBu+enic0Ebfmn+xAqWK4e9V17B+pWu+7/cWri2CgRxjRmPps6/WPvFhm4QlNAAnvnObDPt+ovB/C7aIXtk976jFzAVMBMGA1UdJQQMMAoGCCsGAQUFBwMBMAoGCCqGSM49BAMCA0gAMEUCID49A9CYbbocTNdecVkarzIutEztnOE5AQGqbkOcHjceAiEAhZIZcmSkS29PGfms/PkTBj+i/5uXDKQ97pMgz1xcxTc=";
    const EXPIRED_CERTIFICATE: &str = "MIIBbTCCAROgAwIBAgIIWdNsT75jefAwCgYIKoZIzj0EAwIwMDEWMBQGA1UEChMNRXhhbXBsZSwgSW5jLjEWMBQGA1UEAxMNUGluZ2V0IFNpZ25lcjAeFw0wMDAxMDEwMDAwMDBaFw0wMTAxMDEwMDAwMDBaMDAxFjAUBgNVBAoTDUV4YW1wbGUsIEluYy4xFjAUBgNVBAMTDVBpbmdldCBTaWduZXIwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAARRKZtwV+hYyLwxUZn5XEnvBH/hwn57hHWYcaIyVw3eq0cMwi2MknSjL3sK6siSDerWZawJUSaLKRNaBwznveAyoxcwFTATBgNVHSUEDDAKBggrBgEFBQcDAzAKBggqhkjOPQQDAgNIADBFAiBY4yzGE/tbmppuHreYTvBHR/EdQcMr503haoE/pAwSWwIhAJUuSdHf5t+k4Mrw2IC88vy8UnTdNjZ1CGmsNo1GsR5U";
    const SUBJECT: &str = "CN=Pinget Signer, O=\"Example, Inc.\"";

    fn der(base64: &str) -> Vec<u8> {
        BASE64.decode(base64).expect("fixture is valid base64")
    }

    fn invalid_message(result: Result<()>) -> String {
        match result {
            Err(PublisherError::Invalid(message)) => message,
            other => panic!("expected an invalid-certificate error, got {other:?}"),
        }
    }

    #[test]
    fn signing_certificate_requires_matching_subject_code_signing_and_validity() {
        let valid = der(CODE_SIGNING_CERTIFICATE);
        check_signing_certificate(&valid, SUBJECT, true).expect("matching code-signing certificate");
        check_signing_certificate(&valid, "cn=pinget signer, o=\"example, inc.\"", true)
            .expect("case-insensitive match");

        assert!(
            invalid_message(check_signing_certificate(&valid, "CN=Someone Else", true))
                .contains("does not match --publisher")
        );
        assert!(
            invalid_message(check_signing_certificate(&valid, &format!("{SUBJECT} "), true))
                .contains("does not match --publisher")
        );
        assert!(
            invalid_message(check_signing_certificate(&der(SERVER_AUTH_CERTIFICATE), SUBJECT, true))
                .contains("Code Signing")
        );
        assert!(
            invalid_message(check_signing_certificate(&der(EXPIRED_CERTIFICATE), SUBJECT, true))
                .contains("not currently valid")
        );
        assert!(invalid_message(check_signing_certificate(&[1, 2, 3], SUBJECT, true)).contains("could not be parsed"));
    }

    #[test]
    fn quoting_matches_windows_subject_format() {
        assert_eq!(quote_value("Example, Inc."), "\"Example, Inc.\"");
        assert_eq!(quote_value("Pinget Source"), "Pinget Source");
        assert_eq!(quote_value("say \"hi\""), "\"say \"\"hi\"\"\"");
    }

    #[test]
    fn non_string_attribute_values_are_unquoted_der_hex() {
        let integer = x509_cert::attr::AttributeValue::from_der(&[0x02, 0x01, 0x05]).expect("INTEGER 5");
        assert_eq!(attribute_value(&integer), "#020105");
        let text = x509_cert::attr::AttributeValue::from_der(&[0x0c, 0x02, b'#', b'x']).expect("UTF8String");
        assert_eq!(attribute_value(&text), "\"#x\"");
    }
}
