use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
#[cfg(windows)]
use psign_core::artifact_signing::{ArtifactSigningCertificateKind, artifact_signing_identity_from_cert_bytes};
use psign_core::trust_verify_msix::{
    MsixPinVerifyOptions, MsixRecommendedPin, verify_msix_for_pinning, verify_msix_signature_without_trust,
    verify_msix_with_pins,
};
use quick_xml::Reader;
use quick_xml::events::Event;
use x509_cert::Certificate;
use x509_cert::der::asn1::ObjectIdentifier;
use x509_cert::der::{Decode, Encode, Tag, Tagged};
use x509_cert::ext::pkix::ExtendedKeyUsage;
use zip::ZipArchive;

use crate::{SourceAutoPinResult, SourceKind, SourceRecord, SourceSigningPinKind};

const HOME_BREW_SOURCE_IDENTITY: &str = "Pinget.HomebrewSource";
const MAX_INDEX_BYTES: u64 = 512 * 1024 * 1024;
const CODE_SIGNING: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.3.3");
const EXTENDED_KEY_USAGE: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.37");
const ARTIFACT_SIGNING_PUBLIC_TRUST_MARKER_OID: &str = "1.3.6.1.4.1.311.97.1.0";
const ARTIFACT_SIGNING_CI_POLICY_PREFIX: &str = "1.3.6.1.4.1.311.97.1.4.1.";
const ARTIFACT_SIGNING_OID_PREFIXES: &[&str] = &[
    "1.3.6.1.4.1.311.97.1.3.1.",
    "1.3.6.1.4.1.311.97.1.2.",
    "1.3.6.1.4.1.311.97.",
];

pub(super) struct VerifiedAutoPinMsix {
    pub(super) pin: SourceAutoPinResult,
    pub(super) index_bytes: Vec<u8>,
    pub(super) manifest_publisher: String,
}

pub(super) fn normalize_cert_thumbprint(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("certificate thumbprint must not be empty");
    }
    let lower = trimmed.to_ascii_lowercase();
    let (expected_len, remainder) = if let Some(rest) = lower.strip_prefix("sha256:") {
        (Some(64usize), rest)
    } else if let Some(rest) = lower.strip_prefix("sha1:") {
        (Some(40usize), rest)
    } else {
        (None, lower.as_str())
    };
    let mut cleaned = String::with_capacity(remainder.len());
    for ch in remainder.chars() {
        if ch == ':' || ch == '-' || ch.is_ascii_whitespace() {
            continue;
        }
        if !ch.is_ascii_hexdigit() {
            bail!("certificate thumbprint '{raw}' contains non-hexadecimal character '{ch}'");
        }
        cleaned.push(ch);
    }
    match expected_len {
        Some(len) if cleaned.len() != len => bail!(
            "certificate thumbprint '{raw}' must contain exactly {len} hexadecimal characters (got {})",
            cleaned.len()
        ),
        None if cleaned.len() != 64 && cleaned.len() != 40 => {
            bail!("certificate thumbprint '{raw}' must be a SHA-256 (64 hex chars) or SHA-1 (40 hex chars) thumbprint")
        }
        _ => Ok(cleaned),
    }
}

pub(super) fn normalize_cert_thumbprints(raw_values: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(raw_values.len());
    for raw in raw_values {
        let normalized = normalize_cert_thumbprint(raw)?;
        if !out.iter().any(|existing: &String| existing == &normalized) {
            out.push(normalized);
        }
    }
    Ok(out)
}

pub(super) fn normalize_artifact_signing_publisher_id(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Azure Artifact Signing publisher ID must not be empty");
    }
    if trimmed == ARTIFACT_SIGNING_PUBLIC_TRUST_MARKER_OID {
        bail!(
            "OID '{ARTIFACT_SIGNING_PUBLIC_TRUST_MARKER_OID}' is the Azure Artifact Signing public trust marker, not a publisher ID"
        );
    }
    if trimmed.starts_with(ARTIFACT_SIGNING_CI_POLICY_PREFIX)
        || trimmed == ARTIFACT_SIGNING_CI_POLICY_PREFIX.trim_end_matches('.')
    {
        bail!("Azure Artifact Signing Private Trust CI Policy OIDs are not valid code-signing publisher IDs");
    }
    let mut value = trimmed;
    for prefix in ARTIFACT_SIGNING_OID_PREFIXES {
        if let Some(rest) = value.strip_prefix(prefix) {
            value = rest;
            break;
        }
    }
    if value.is_empty() || value.len() > 256 {
        bail!("Azure Artifact Signing publisher ID '{raw}' must be 1..=256 characters");
    }
    for segment in value.split('.') {
        if segment.is_empty() || !segment.chars().all(|ch| ch.is_ascii_digit()) || segment.parse::<u64>().is_err() {
            bail!("Azure Artifact Signing publisher ID '{raw}' must contain dot-separated unsigned integer arcs");
        }
    }
    Ok(value.to_owned())
}

pub(super) fn normalize_artifact_signing_publisher_ids(raw_values: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(raw_values.len());
    for raw in raw_values {
        let normalized = normalize_artifact_signing_publisher_id(raw)?;
        if !out.iter().any(|existing: &String| existing == &normalized) {
            out.push(normalized);
        }
    }
    Ok(out)
}

pub(super) fn normalize_publisher(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 1024 || trimmed.chars().any(char::is_control) {
        bail!("expected MSIX publisher must be a nonempty distinguished name of at most 1024 characters.");
    }
    Ok(trimmed.to_owned())
}

pub(super) fn normalize_trusted_ca(paths: &[PathBuf]) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        let canonical = path
            .canonicalize()
            .with_context(|| format!("trusted CA does not exist: {}", path.display()))?;
        if !canonical.is_file() {
            bail!("trusted CA must be a file: {}", path.display());
        }
        let text = canonical.to_string_lossy().into_owned();
        if !out.iter().any(|existing: &String| existing.eq_ignore_ascii_case(&text)) {
            out.push(text);
        }
    }
    Ok(out)
}

pub(super) fn verify_msix(path: &Path, source: &SourceRecord) -> Result<Vec<u8>> {
    let bytes = fs::read(path).context("could not read source MSIX")?;
    verify_source_msix(path, &bytes, source)
}

pub(super) fn verify_source_msix(path: &Path, bytes: &[u8], source: &SourceRecord) -> Result<Vec<u8>> {
    #[cfg(not(windows))]
    let _ = path;
    let is_homebrew = source.kind == SourceKind::HomebrewPreIndexed;
    let label = if is_homebrew { "Homebrew source" } else { "source" };
    let expected_publisher = source.publisher.as_deref().filter(|value| !value.trim().is_empty());
    if is_homebrew && expected_publisher.is_none() {
        bail!("Homebrew source is missing its expected MSIX publisher");
    }

    let manifest = {
        let mut archive = ZipArchive::new(std::io::Cursor::new(bytes))
            .with_context(|| format!("{label} is not a valid MSIX archive"))?;
        read_member(&mut archive, "AppxManifest.xml", 1024 * 1024)?
    };
    let identity = parse_identity(&manifest)?;
    if is_homebrew && identity.0 != HOME_BREW_SOURCE_IDENTITY {
        bail!(
            "Homebrew source MSIX identity mismatch (expected {HOME_BREW_SOURCE_IDENTITY}, found {})",
            identity.0
        );
    }
    if let Some(publisher) = expected_publisher
        && !identity.1.eq_ignore_ascii_case(publisher)
    {
        bail!(
            "{label} MSIX publisher mismatch (expected {publisher:?}, found {:?})",
            identity.1
        );
    }

    let bound_der = verify_msix_signature_without_trust(bytes, "msix")
        .with_context(|| format!("{label} MSIX signature verification failed"))?;
    verify_signer_identity(&bound_der, expected_publisher.unwrap_or(&identity.1), label)?;

    let trusted_ca_files: Vec<PathBuf> = source.trusted_ca.iter().map(PathBuf::from).collect();
    let opts = MsixPinVerifyOptions {
        expected_cert_thumbprints: source.cert_thumbprints.clone(),
        expected_artifact_signing_publisher_ids: source.artifact_signing_publisher_ids.clone(),
        trusted_ca_files: trusted_ca_files.clone(),
        trusted_ca_der: Vec::new(),
        allow_pinned_leaf_trust: !source.cert_thumbprints.is_empty() && trusted_ca_files.is_empty(),
    };

    if let Err(portable_error) = verify_msix_with_pins(bytes, "msix", &opts) {
        #[cfg(windows)]
        let windows_fallback_ok = trusted_ca_files.is_empty()
            && source.artifact_signing_publisher_ids.is_empty()
            && artifact_signing_identity_from_cert_bytes(&bound_der)
                .ok()
                .flatten()
                .is_none_or(|id| {
                    id.kind != ArtifactSigningCertificateKind::PublicTrust
                        && id.kind != ArtifactSigningCertificateKind::PrivateTrustCiPolicy
                })
            && thumbprint_matches(&bound_der, &source.cert_thumbprints)
            && verify_windows_path_bound(path, bytes).is_ok();
        #[cfg(not(windows))]
        let windows_fallback_ok = false;

        if !windows_fallback_ok {
            return Err(portable_error).with_context(|| format!("{label} MSIX signature trust verification failed"));
        }
    }

    let mut archive = ZipArchive::new(std::io::Cursor::new(bytes))
        .with_context(|| format!("could not reopen verified {label} MSIX"))?;
    read_member(&mut archive, "Public/index.db", MAX_INDEX_BYTES)
        .with_context(|| format!("verified {label} MSIX has no usable Public/index.db"))
}

pub(super) fn inspect_and_verify_for_auto_pin(
    path: &Path,
    bytes: &[u8],
    kind: SourceKind,
    expected_publisher: Option<&str>,
    trusted_ca: &[String],
) -> Result<VerifiedAutoPinMsix> {
    #[cfg(not(windows))]
    let _ = path;
    let is_homebrew = kind == SourceKind::HomebrewPreIndexed;
    let label = if is_homebrew { "Homebrew source" } else { "source" };
    let manifest = {
        let mut archive = ZipArchive::new(std::io::Cursor::new(bytes))
            .with_context(|| format!("{label} is not a valid MSIX archive"))?;
        read_member(&mut archive, "AppxManifest.xml", 1024 * 1024)?
    };
    let identity = parse_identity(&manifest)?;
    if is_homebrew && identity.0 != HOME_BREW_SOURCE_IDENTITY {
        bail!(
            "Homebrew source MSIX identity mismatch (expected {HOME_BREW_SOURCE_IDENTITY}, found {})",
            identity.0
        );
    }
    if let Some(publisher) = expected_publisher
        && !identity.1.eq_ignore_ascii_case(publisher)
    {
        bail!(
            "{label} MSIX publisher mismatch (expected {publisher:?}, found {:?})",
            identity.1
        );
    }

    let trusted_ca_files: Vec<PathBuf> = trusted_ca.iter().map(PathBuf::from).collect();
    let verified = match verify_msix_for_pinning(bytes, "msix", &trusted_ca_files) {
        Ok(verified) => verified,
        Err(portable_error) => {
            #[cfg(windows)]
            if trusted_ca_files.is_empty()
                && let Ok(bound_der) = verify_msix_signature_without_trust(bytes, "msix")
                && let Ok(None) = artifact_signing_identity_from_cert_bytes(&bound_der)
                && verify_windows_path_bound(path, bytes).is_ok()
            {
                let sha256 = psign_core::cert_der_sha256_hex(&bound_der);
                let sha1 = psign_core::cert_der_sha1_hex(&bound_der);
                let subject = windows_subject_from_der(&bound_der)?;
                psign_core::MsixVerifiedSigner {
                    signer_certificate_der: bound_der,
                    signer_sha256_hex: sha256.clone(),
                    signer_sha1_hex: sha1,
                    signer_subject: subject,
                    artifact_signing: None,
                    recommended_pin: MsixRecommendedPin::CertificateSha256(sha256),
                }
            } else {
                return Err(portable_error).context(
                    "MSIX signature trust verification failed; cannot auto-pin an untrusted certificate. Pass --trusted-ca with the signing root certificate or pin the certificate explicitly with --cert-thumbprint",
                );
            }
            #[cfg(not(windows))]
            return Err(portable_error).context(
                "MSIX signature trust verification failed; cannot auto-pin an untrusted certificate. Pass --trusted-ca with the signing root certificate or pin the certificate explicitly with --cert-thumbprint",
            );
        }
    };

    verify_signer_identity(
        &verified.signer_certificate_der,
        expected_publisher.unwrap_or(&identity.1),
        label,
    )?;

    let (pin_kind, pin_value) = match verified.recommended_pin {
        MsixRecommendedPin::ArtifactSigningPublisherId(id) => (SourceSigningPinKind::ArtifactSigningPublisherId, id),
        MsixRecommendedPin::CertificateSha256(sha256) => (SourceSigningPinKind::CertificateSha256, sha256),
    };
    let signer_subject = windows_subject_from_der(&verified.signer_certificate_der)?;
    let mut archive = ZipArchive::new(std::io::Cursor::new(bytes))
        .with_context(|| format!("could not reopen verified {label} MSIX"))?;
    let index_bytes = read_member(&mut archive, "Public/index.db", MAX_INDEX_BYTES)
        .with_context(|| format!("verified {label} MSIX has no usable Public/index.db"))?;

    Ok(VerifiedAutoPinMsix {
        pin: SourceAutoPinResult {
            pin_kind,
            pin_value,
            signer_subject,
            signer_sha256_thumbprint: verified.signer_sha256_hex,
            signer_sha1_thumbprint: verified.signer_sha1_hex,
            artifact_signing_publisher_id: verified.artifact_signing.map(|id| id.publisher_id),
        },
        index_bytes,
        manifest_publisher: identity.1,
    })
}

#[cfg(windows)]
fn thumbprint_matches(der: &[u8], expected: &[String]) -> bool {
    if expected.is_empty() {
        return true;
    }
    let sha256 = psign_core::cert_der_sha256_hex(der);
    let sha1 = psign_core::cert_der_sha1_hex(der);
    expected.iter().any(|pin| {
        if pin.len() == 64 {
            pin.eq_ignore_ascii_case(&sha256)
        } else if pin.len() == 40 {
            pin.eq_ignore_ascii_case(&sha1)
        } else {
            false
        }
    })
}

#[cfg(windows)]
fn verify_windows_path_bound(path: &Path, expected_bytes: &[u8]) -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt as _;

    let mut file = fs::File::options()
        .read(true)
        .share_mode(1)
        .open(path)
        .context("failed to lock staged MSIX for Windows Authenticode verification")?;
    let mut current = Vec::new();
    file.read_to_end(&mut current)?;
    if current != expected_bytes {
        bail!("staged MSIX changed on disk during Windows Authenticode verification");
    }
    psign_core::windows::verify_authenticode_path(path)
}

fn windows_subject_from_der(der: &[u8]) -> Result<String> {
    let certificate = Certificate::from_der(der).context("source signer certificate could not be parsed")?;
    Ok(windows_name(&certificate.tbs_certificate.subject))
}

fn read_member<R: Read + std::io::Seek>(archive: &mut ZipArchive<R>, name: &str, max_bytes: u64) -> Result<Vec<u8>> {
    let entry = archive
        .by_name(name)
        .map_err(|_| anyhow!("source MSIX is missing {name}"))?;
    if entry.size() > max_bytes {
        bail!("source MSIX member {name} exceeds the {max_bytes}-byte limit");
    }
    let capacity = usize::try_from(entry.size()).context("MSIX member exceeds the host address space")?;
    let mut bytes = Vec::with_capacity(capacity);
    entry
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("could not read source MSIX member {name}"))?;
    if bytes.len() as u64 > max_bytes {
        bail!("source MSIX member {name} exceeds the {max_bytes}-byte limit");
    }
    Ok(bytes)
}

fn parse_identity(manifest: &[u8]) -> Result<(String, String)> {
    let mut reader = Reader::from_reader(manifest);
    reader.config_mut().trim_text(true);
    let mut buffer = Vec::new();
    loop {
        match reader
            .read_event_into(&mut buffer)
            .context("could not parse source AppxManifest.xml")?
        {
            Event::Start(element) | Event::Empty(element) if element.local_name().as_ref() == b"Identity" => {
                let mut name = None;
                let mut publisher = None;
                for attribute in element.attributes() {
                    let attribute = attribute.context("invalid source identity attribute")?;
                    let value = attribute
                        .decode_and_unescape_value(reader.decoder())
                        .context("invalid source identity attribute value")?
                        .into_owned();
                    match attribute.key.local_name().as_ref() {
                        b"Name" => name = Some(value),
                        b"Publisher" => publisher = Some(value),
                        _ => {}
                    }
                }
                return Ok((
                    name.ok_or_else(|| anyhow!("source MSIX identity has no Name"))?,
                    publisher.ok_or_else(|| anyhow!("source MSIX identity has no Publisher"))?,
                ));
            }
            Event::Eof => bail!("source AppxManifest.xml has no Identity element"),
            _ => {}
        }
        buffer.clear();
    }
}

fn verify_signer_identity(der: &[u8], publisher: &str, label: &str) -> Result<()> {
    let certificate =
        Certificate::from_der(der).with_context(|| format!("{label} signer certificate could not be parsed"))?;
    let tbs = &certificate.tbs_certificate;
    let subject = windows_name(&tbs.subject);
    if !subject.eq_ignore_ascii_case(publisher) {
        bail!("{label} signer does not match the expected publisher");
    }
    let code_signing = tbs
        .extensions
        .iter()
        .flatten()
        .filter(|extension| extension.extn_id == EXTENDED_KEY_USAGE)
        .filter_map(|extension| ExtendedKeyUsage::from_der(extension.extn_value.as_bytes()).ok())
        .any(|usage| usage.0.contains(&CODE_SIGNING));
    if !code_signing {
        bail!("{label} signer lacks the Code Signing enhanced key usage");
    }
    Ok(())
}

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
    match oid.to_string().as_str() {
        "2.5.4.3" => "CN".to_owned(),
        "2.5.4.6" => "C".to_owned(),
        "2.5.4.7" => "L".to_owned(),
        "2.5.4.8" => "S".to_owned(),
        "2.5.4.10" => "O".to_owned(),
        "2.5.4.11" => "OU".to_owned(),
        "2.5.4.5" => "SERIALNUMBER".to_owned(),
        "1.2.840.113549.1.9.1" => "E".to_owned(),
        other => format!("OID.{other}"),
    }
}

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
            let encoded = value.to_der().unwrap_or_default();
            return format!(
                "#{}",
                encoded.iter().map(|byte| format!("{byte:02X}")).collect::<String>()
            );
        }
    };
    if text.is_empty()
        || text.starts_with(' ')
        || text.ends_with(' ')
        || text.contains([',', '+', '=', '"', '\n', '\r', '<', '>', '#', ';'])
    {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text
    }
}
