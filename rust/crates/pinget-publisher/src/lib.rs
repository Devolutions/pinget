//! Builds, packages, and publishes WinGet v2 static preindexed sources.
//!
//! The publisher reads standard manifest YAML without opening client source
//! state, writes immutable snapshots, and publishes only from those snapshots.
//! It enforces an explicit supported `ManifestVersion` set and structural
//! publishing invariants; it is not a full manifest-schema validator.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::Utc;
#[cfg(not(windows))]
use flate2::Compression;
#[cfg(not(windows))]
use flate2::write::DeflateEncoder;
use quick_xml::NsReader;
use quick_xml::events::Event;
use quick_xml::name::ResolveResult;
use rusqlite::{Connection, OptionalExtension, params};
use serde::ser::{SerializeMap, SerializeSeq, Serializer};
use serde::{Deserialize, Serialize};
use serde_yaml::{Mapping, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;
use zip::ZipArchive;

pub mod homebrew;
mod msix;
mod psign;
mod psign_sign;
#[cfg(test)]
mod review_b_tests;
#[cfg(test)]
mod wave12_tests;
#[cfg(test)]
mod wave21_tests;
#[cfg(test)]
mod wave6_tests;

// Includes all upstream WinGet frozen manifest versions (plus 1.11.0/1.8.0/1.3.0 minor slots accepted for compatibility).
const SUPPORTED_MANIFEST_VERSIONS: &[&str] = &[
    "1.0.0", "1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0", "1.6.0", "1.7.0", "1.8.0", "1.9.0", "1.10.0", "1.11.0",
    "1.12.0", "1.28.0", "1.31.0",
];
const INDEX_SCHEMA: &str = include_str!("index-schema.sql");
const STATE_SCHEMA: &str = include_str!("state-schema.sql");
const MAX_MSZIP_SIZE: usize = 64 * 1024 * 1024;
const PUBLISHER_FORMAT_VERSION: u32 = 2;

/// Errors returned by the repository publisher.
#[derive(Debug, Error)]
pub enum PublisherError {
    /// An underlying filesystem operation failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// An underlying SQLite operation failed.
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// A manifest could not be parsed.
    #[error("manifest YAML error in {path}: {source}")]
    Yaml {
        /// Manifest path.
        path: PathBuf,
        /// Parser error.
        #[source]
        source: serde_yaml::Error,
    },
    /// A valid parsed YAML value could not be serialized.
    #[error("manifest YAML serialization error: {0}")]
    YamlSerialization(#[from] serde_yaml::Error),
    /// State or ownership data could not be parsed.
    #[error("publisher metadata error: {0}")]
    Json(#[from] serde_json::Error),
    /// Manifest input violated a publishing invariant.
    #[error("{0}")]
    Invalid(String),
    /// A requested platform tool is unavailable or failed.
    #[error("{0}")]
    Tool(String),
}

/// Result type used by publisher operations.
pub type Result<T> = std::result::Result<T, PublisherError>;

/// Input locations for a new immutable repository snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildOptions {
    /// Directory containing WinGet manifest YAML files.
    pub input: PathBuf,
    /// Publisher work directory holding state and immutable snapshots.
    pub state: PathBuf,
}

/// Summary of a completed build snapshot.
///
/// The serialized form is the shared CLI JSON contract for `repository build`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BuildReport {
    /// Immutable snapshot identifier.
    pub build_id: String,
    /// Absolute snapshot directory under the state root.
    pub snapshot_directory: PathBuf,
    /// Number of merged hosted manifest artifacts.
    #[serde(rename = "manifestCount")]
    pub manifests: usize,
    /// Number of package identifiers.
    #[serde(rename = "packageCount")]
    pub packages: usize,
    /// Input files added or changed relative to the previous build (0 for the first build).
    pub changed_files: usize,
    /// Input files removed relative to the previous build.
    pub removed_files: usize,
    /// Number of immutable snapshot files (feed artifacts plus the index).
    #[serde(skip)]
    pub files: usize,
}

/// Difference between current inputs and the most recent successful build.
///
/// The serialized form is the shared CLI JSON contract for `repository diff`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiffReport {
    /// Most recent successful build, if any.
    pub last_build_id: Option<String>,
    /// Whether the last successful build has a completed publication record.
    #[serde(rename = "published")]
    pub last_build_published: bool,
    /// Relative paths added since the last build.
    pub added: Vec<String>,
    /// Relative paths whose bytes changed since the last build.
    pub changed: Vec<String>,
    /// Relative paths removed since the last build.
    pub removed: Vec<String>,
}

/// Summary of publisher state without rescanning input manifests.
///
/// The serialized form is the shared CLI JSON contract for `repository status`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StatusReport {
    /// Most recent successful build, if any.
    pub last_build_id: Option<String>,
    /// Most recently published build, if any.
    pub last_published_build_id: Option<String>,
    /// Number of builds recorded in state.
    pub build_count: usize,
    /// Creation time (UTC) of the most recent build.
    pub last_build_timestamp: Option<String>,
    /// Most recent build details, if one exists.
    #[serde(skip)]
    pub last_build: Option<BuildReport>,
    /// Whether the most recent build has been published.
    #[serde(skip)]
    pub last_build_published: bool,
}

/// Result of a successful snapshot or destination verification.
///
/// The serialized form is the shared CLI JSON contract for `repository verify`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VerifyReport {
    /// Always true; failures are returned as errors.
    pub valid: bool,
    /// What was verified.
    pub subject: String,
    /// Number of verified artifacts.
    pub artifact_count: usize,
    /// Verified build, when known.
    pub build_id: Option<String>,
}

/// Options for built-in in-process MSIX Authenticode signing, aligned with `psign-tool sign`.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SigningOptions {
    /// Signing mode (`auto` or `portable`; falls back to `PSIGN_TOOL_MODE`).
    pub mode: Option<String>,
    /// Path to a PFX/PKCS#12 signing certificate.
    pub pfx: Option<PathBuf>,
    /// Password for `--pfx`.
    pub password: Option<String>,
    /// SHA-1 certificate thumbprint in the portable certificate store.
    pub cert_sha1: Option<String>,
    /// Portable certificate store root directory (defaults to `PSIGN_CERT_STORE`).
    pub cert_store_dir: Option<PathBuf>,
    /// Use machine scope in the portable certificate store.
    pub machine_store: bool,
    /// Portable certificate store name (default `MY`).
    pub store_name: Option<String>,
    /// File digest algorithm (`sha256`, `sha384`, or `sha512`; default `sha256`).
    pub digest: Option<String>,
    /// RFC 3161 timestamp server URL.
    pub timestamp_url: Option<String>,
    /// Timestamp digest algorithm (`sha1`, `sha256`, `sha384`, or `sha512`; default `sha256`).
    pub timestamp_digest: Option<String>,
    /// Additional chain/intermediate certificate files to embed.
    pub additional_certs: Vec<PathBuf>,
    /// Azure Key Vault URL.
    pub azure_key_vault_url: Option<String>,
    /// Azure Key Vault certificate name.
    pub azure_key_vault_certificate: Option<String>,
    /// Azure Key Vault certificate version.
    pub azure_key_vault_certificate_version: Option<String>,
    /// Azure Key Vault client ID.
    pub azure_key_vault_client_id: Option<String>,
    /// Azure Key Vault client secret.
    pub azure_key_vault_client_secret: Option<String>,
    /// Azure Key Vault tenant ID.
    pub azure_key_vault_tenant_id: Option<String>,
    /// Azure Key Vault bearer access token.
    pub azure_key_vault_accesstoken: Option<String>,
    /// Authenticate to Azure Key Vault using managed identity.
    pub azure_key_vault_managed_identity: bool,
    /// Azure Key Vault credential type.
    pub azure_key_vault_credential_type: Option<String>,
    /// Azure AD / Entra ID authority URL.
    pub azure_authority: Option<String>,
    /// Azure Artifact Signing metadata JSON file.
    pub artifact_signing_metadata: Option<PathBuf>,
    /// Azure Artifact Signing region.
    pub artifact_signing_region: Option<String>,
    /// Azure Artifact Signing endpoint URL.
    pub artifact_signing_endpoint: Option<String>,
    /// Azure Artifact Signing account name.
    pub artifact_signing_account_name: Option<String>,
    /// Azure Artifact Signing certificate profile name.
    pub artifact_signing_profile_name: Option<String>,
    /// Azure Artifact Signing signature algorithm.
    pub artifact_signing_signature_algorithm: Option<String>,
    /// Azure Artifact Signing API version.
    pub artifact_signing_api_version: Option<String>,
    /// Azure Artifact Signing correlation ID.
    pub artifact_signing_correlation_id: Option<String>,
    /// Azure Artifact Signing bearer access token.
    pub artifact_signing_access_token: Option<String>,
    /// Authenticate to Azure Artifact Signing using managed identity.
    pub artifact_signing_managed_identity: bool,
    /// Azure Artifact Signing managed identity resource ID.
    pub artifact_signing_managed_identity_resource_id: Option<String>,
    /// Azure Artifact Signing credential type.
    pub artifact_signing_credential_type: Option<String>,
    /// Azure Artifact Signing tenant ID.
    pub artifact_signing_tenant_id: Option<String>,
    /// Azure Artifact Signing client ID.
    pub artifact_signing_client_id: Option<String>,
    /// Azure Artifact Signing client secret.
    pub artifact_signing_client_secret: Option<String>,
    /// Azure Artifact Signing federated token file.
    pub artifact_signing_federated_token_file: Option<PathBuf>,
    /// Azure Artifact Signing authority URL.
    pub artifact_signing_authority: Option<String>,
    /// Override Artifact Signing endpoint base URL for testing.
    pub artifact_signing_endpoint_base_url: Option<String>,
}

impl SigningOptions {
    /// Returns true if any signing flag or option has been populated.
    #[must_use]
    pub fn has_any_configuration(&self) -> bool {
        self.mode.is_some()
            || self.pfx.is_some()
            || self.password.is_some()
            || self.cert_sha1.is_some()
            || self.cert_store_dir.is_some()
            || self.machine_store
            || self.store_name.is_some()
            || self.digest.is_some()
            || self.timestamp_url.is_some()
            || self.timestamp_digest.is_some()
            || !self.additional_certs.is_empty()
            || self.azure_key_vault_url.is_some()
            || self.azure_key_vault_certificate.is_some()
            || self.azure_key_vault_certificate_version.is_some()
            || self.azure_key_vault_client_id.is_some()
            || self.azure_key_vault_client_secret.is_some()
            || self.azure_key_vault_tenant_id.is_some()
            || self.azure_key_vault_accesstoken.is_some()
            || self.azure_key_vault_managed_identity
            || self.azure_key_vault_credential_type.is_some()
            || self.azure_authority.is_some()
            || self.artifact_signing_metadata.is_some()
            || self.artifact_signing_region.is_some()
            || self.artifact_signing_endpoint.is_some()
            || self.artifact_signing_account_name.is_some()
            || self.artifact_signing_profile_name.is_some()
            || self.artifact_signing_signature_algorithm.is_some()
            || self.artifact_signing_api_version.is_some()
            || self.artifact_signing_correlation_id.is_some()
            || self.artifact_signing_access_token.is_some()
            || self.artifact_signing_managed_identity
            || self.artifact_signing_managed_identity_resource_id.is_some()
            || self.artifact_signing_credential_type.is_some()
            || self.artifact_signing_tenant_id.is_some()
            || self.artifact_signing_client_id.is_some()
            || self.artifact_signing_client_secret.is_some()
            || self.artifact_signing_federated_token_file.is_some()
            || self.artifact_signing_authority.is_some()
            || self.artifact_signing_endpoint_base_url.is_some()
    }
}

impl fmt::Debug for SigningOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SigningOptions")
            .field("mode", &self.mode)
            .field("pfx", &self.pfx)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("cert_sha1", &self.cert_sha1)
            .field("cert_store_dir", &self.cert_store_dir)
            .field("machine_store", &self.machine_store)
            .field("store_name", &self.store_name)
            .field("digest", &self.digest)
            .field("timestamp_url", &self.timestamp_url)
            .field("timestamp_digest", &self.timestamp_digest)
            .field("additional_certs", &self.additional_certs)
            .field("azure_key_vault_url", &self.azure_key_vault_url)
            .field("azure_key_vault_certificate", &self.azure_key_vault_certificate)
            .field(
                "azure_key_vault_certificate_version",
                &self.azure_key_vault_certificate_version,
            )
            .field("azure_key_vault_client_id", &self.azure_key_vault_client_id)
            .field(
                "azure_key_vault_client_secret",
                &self.azure_key_vault_client_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("azure_key_vault_tenant_id", &self.azure_key_vault_tenant_id)
            .field(
                "azure_key_vault_accesstoken",
                &self.azure_key_vault_accesstoken.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "azure_key_vault_managed_identity",
                &self.azure_key_vault_managed_identity,
            )
            .field("azure_key_vault_credential_type", &self.azure_key_vault_credential_type)
            .field("azure_authority", &self.azure_authority)
            .field("artifact_signing_metadata", &self.artifact_signing_metadata)
            .field("artifact_signing_region", &self.artifact_signing_region)
            .field("artifact_signing_endpoint", &self.artifact_signing_endpoint)
            .field("artifact_signing_account_name", &self.artifact_signing_account_name)
            .field("artifact_signing_profile_name", &self.artifact_signing_profile_name)
            .field(
                "artifact_signing_signature_algorithm",
                &self.artifact_signing_signature_algorithm,
            )
            .field("artifact_signing_api_version", &self.artifact_signing_api_version)
            .field("artifact_signing_correlation_id", &self.artifact_signing_correlation_id)
            .field(
                "artifact_signing_access_token",
                &self.artifact_signing_access_token.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "artifact_signing_managed_identity",
                &self.artifact_signing_managed_identity,
            )
            .field(
                "artifact_signing_managed_identity_resource_id",
                &self.artifact_signing_managed_identity_resource_id,
            )
            .field(
                "artifact_signing_credential_type",
                &self.artifact_signing_credential_type,
            )
            .field("artifact_signing_tenant_id", &self.artifact_signing_tenant_id)
            .field("artifact_signing_client_id", &self.artifact_signing_client_id)
            .field(
                "artifact_signing_client_secret",
                &self.artifact_signing_client_secret.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "artifact_signing_federated_token_file",
                &self.artifact_signing_federated_token_file,
            )
            .field("artifact_signing_authority", &self.artifact_signing_authority)
            .field(
                "artifact_signing_endpoint_base_url",
                &self.artifact_signing_endpoint_base_url,
            )
            .finish()
    }
}

/// Result of in-process MSIX signing (`repository sign`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SignReport {
    /// Path to the signed MSIX package.
    pub msix_path: PathBuf,
    /// Always true on success.
    pub signed: bool,
    /// Normalized file digest algorithm used.
    pub digest_algorithm: String,
    /// Whether an RFC 3161 timestamp was applied.
    pub timestamped: bool,
    /// Bundled signing backend identifier.
    pub signing_backend: String,
}

/// Inputs required to create an unsigned or signed source MSIX from an immutable snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageOptions {
    /// Publisher state directory.
    pub state: PathBuf,
    /// Snapshot to package; `None` selects the latest successful snapshot.
    pub build_id: Option<String>,
    /// Output path for the MSIX package.
    pub msix: PathBuf,
    /// Stable AppX package identity name.
    pub name: String,
    /// Publisher distinguished name used by the package and signing certificate.
    pub publisher: String,
    /// Four-component AppX package version.
    pub version: String,
    /// Optional destination directory for pre-flight ownership and version validation.
    pub destination: Option<PathBuf>,
    /// Optional built-in code signing configuration; when `None`, emits an unsigned MSIX.
    pub signing: Option<SigningOptions>,
}

/// Summary of a packaged source MSIX.
///
/// The serialized form is the shared CLI JSON contract for `repository package`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PackageReport {
    /// Snapshot packaged into the MSIX.
    pub build_id: String,
    /// Output path of the written MSIX.
    pub msix_path: PathBuf,
    /// AppX package identity name.
    pub package_name: String,
    /// AppX publisher distinguished name.
    pub publisher: String,
    /// Canonical four-part AppX package version.
    pub package_version: String,
    /// Lowercase hex SHA-256 of `Public/index.db`.
    pub index_hash: String,
    /// Lowercase hex SHA-256 of the written MSIX bytes.
    pub package_hash: String,
}

/// Inputs required to publish an immutable snapshot to a local static directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublishOptions {
    /// Publisher state directory.
    pub state: PathBuf,
    /// Snapshot to publish; `None` selects the latest successful snapshot.
    pub build_id: Option<String>,
    /// Local static hosting directory.
    pub destination: PathBuf,
    /// Pre-packaged source MSIX; omit to package inline with `name`, `publisher`, and `version`.
    pub msix: Option<PathBuf>,
    /// AppX package identity name for single-step inline packaging.
    pub name: Option<String>,
    /// AppX publisher distinguished name for single-step inline packaging.
    pub publisher: Option<String>,
    /// Four-part AppX package version for single-step inline packaging.
    pub version: Option<String>,
    /// Permit publishing an unsigned MSIX for development only.
    pub unsigned_development: bool,
    /// Legacy compatibility option; verification uses the bundled psign libraries.
    pub psign_tool: Option<PathBuf>,
    /// Certificates trusted as signature anchors instead of the platform default.
    pub trusted_ca: Vec<PathBuf>,
    /// Optional built-in code signing configuration.
    pub signing: Option<SigningOptions>,
}

/// Local publication result.
///
/// The serialized form is the shared CLI JSON contract for `repository publish`:
/// the verification result of the published destination.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PublishReport {
    /// True only after the destination passed full verification.
    pub valid: bool,
    /// What was verified.
    pub subject: String,
    /// Number of published artifacts listed in the ownership marker.
    pub artifact_count: usize,
    /// Snapshot that was published.
    pub build_id: String,
    /// Destination directory.
    #[serde(skip)]
    pub destination: PathBuf,
    /// Whether the result is unsigned and development-only.
    #[serde(skip)]
    pub unsigned_development: bool,
    /// Whether this was an idempotent retry of an already-published build.
    #[serde(skip)]
    pub reused: bool,
}

/// Tool and platform capabilities discovered by `doctor`.
///
/// The serialized form is the shared CLI JSON contract for `repository doctor`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DoctorReport {
    /// Informational host operating-system description.
    pub operating_system: String,
    /// Legacy compatibility field; always `None` because verification is in-process.
    #[serde(rename = "psignToolPath")]
    pub psign_tool_path: Option<PathBuf>,
    /// Bundled signature verification library backend.
    pub signature_verification_backend: String,
    /// Bundled code signing library backend.
    pub code_signing_backend: String,
    /// Whether this host supports signed MSIX publication.
    #[serde(rename = "signedPublishAvailable")]
    pub signed_publish: bool,
    /// Whether built-in in-process code signing is available.
    pub built_in_signing_available: bool,
    /// Host can generate the native WinGet MSZIP stream.
    #[serde(rename = "nativeMsZipAvailable")]
    pub native_mszip_available: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Inventory {
    files: BTreeMap<String, String>,
    manifests: Vec<ManifestInventory>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotMetadata {
    schema_version: u32,
    #[serde(default)]
    artifact_format_version: u32,
    build_id: String,
    #[serde(default)]
    profile: PublisherProfile,
    created_utc: String,
    manifest_count: usize,
    package_count: usize,
    index_hash: String,
    #[serde(serialize_with = "serialize_inventory")]
    inventory: BTreeMap<String, String>,
    #[serde(serialize_with = "serialize_inventory")]
    artifacts: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum PublisherProfile {
    #[default]
    Windows,
    Homebrew,
}

impl PublisherProfile {
    fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Homebrew => "homebrew",
        }
    }

    fn package_file_name(self) -> &'static str {
        match self {
            Self::Windows => "source2.msix",
            Self::Homebrew => "brew.msix",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ManifestInventory {
    id: String,
    name: String,
    version: String,
    moniker: Option<String>,
    latest_version: String,
    manifest_path: String,
    manifest_hash: String,
    sidecar_path: String,
    sidecar_hash: String,
    tags: Vec<String>,
    commands: Vec<String>,
    pfns: Vec<String>,
    product_codes: Vec<String>,
    upgrade_codes: Vec<String>,
    normalized_names: Vec<String>,
    normalized_publishers: Vec<String>,
    arp_min_version: Option<String>,
    arp_max_version: Option<String>,
}

#[derive(Debug, Clone)]
struct ManifestDocument {
    path: PathBuf,
    kind: String,
    id: String,
    version: String,
    locale: Option<String>,
    document: Value,
}

type ManifestGroups = BTreeMap<(String, String), Vec<ManifestDocument>>;

fn profile_for_manifests(groups: &ManifestGroups) -> Result<PublisherProfile> {
    let mut has_homebrew = false;
    let mut has_windows = false;
    for documents in groups.values() {
        let package_is_homebrew = documents.iter().any(|document| {
            document.id.starts_with("Pinget.Homebrew.")
                || document
                    .document
                    .get("Pinget")
                    .and_then(|pinget| pinget.get("Homebrew"))
                    .is_some()
                || document
                    .document
                    .get("Installers")
                    .and_then(Value::as_sequence)
                    .is_some_and(|installers| {
                        installers.iter().any(|installer| {
                            installer
                                .get("InstallerType")
                                .and_then(Value::as_str)
                                .is_some_and(|kind| kind.eq_ignore_ascii_case("homebrew-bottle"))
                        })
                    })
        });
        if package_is_homebrew {
            has_homebrew = true;
        } else {
            has_windows = true;
        }
    }
    if has_homebrew && has_windows {
        return Err(PublisherError::Invalid(
            "a publisher snapshot cannot mix Homebrew and Windows package profiles".to_owned(),
        ));
    }
    Ok(if has_homebrew {
        PublisherProfile::Homebrew
    } else {
        PublisherProfile::Windows
    })
}

fn collect_bottle_assets(input: &Path, inventory: &mut Inventory) -> Result<Vec<String>> {
    let root = input.join("bottles");
    if !root.exists() {
        return Ok(Vec::new());
    }
    reject_reparse_components(&root)?;
    if !root.is_dir() {
        return Err(PublisherError::Invalid("bottles must be a directory".to_owned()));
    }
    let mut assets = Vec::new();
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.file_type().is_file() {
            return Err(PublisherError::Invalid(
                "bottles/ may contain only regular content-addressed bottle files".to_owned(),
            ));
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(expected_hash) = name.strip_suffix(".tar.gz") else {
            return Err(PublisherError::Invalid(format!(
                "invalid bottle mirror filename: {name}"
            )));
        };
        if expected_hash.len() != 64
            || !expected_hash
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err(PublisherError::Invalid(format!(
                "invalid bottle mirror filename: {name}"
            )));
        }
        if sha256_file(&path)? != expected_hash {
            return Err(PublisherError::Invalid(format!(
                "bottle mirror hash does not match filename: {name}"
            )));
        }
        let relative = format!("bottles/{name}");
        inventory.files.insert(relative.clone(), expected_hash.to_owned());
        assets.push(relative);
    }
    assets.sort();
    Ok(assets)
}

fn validate_homebrew_bottle_assets(groups: &ManifestGroups, inventory: &BTreeMap<String, String>) -> Result<()> {
    for documents in groups.values() {
        for document in documents {
            let Some(installers) = document.document.get("Installers").and_then(Value::as_sequence) else {
                continue;
            };
            for installer in installers {
                if !installer
                    .get("InstallerType")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("homebrew-bottle"))
                {
                    continue;
                }
                let sha256 = installer
                    .get("InstallerSha256")
                    .and_then(Value::as_str)
                    .ok_or_else(|| PublisherError::Invalid("Homebrew installer is missing InstallerSha256".to_owned()))?
                    .to_ascii_lowercase();
                let url = installer
                    .get("InstallerUrl")
                    .and_then(Value::as_str)
                    .ok_or_else(|| PublisherError::Invalid("Homebrew installer is missing InstallerUrl".to_owned()))?;
                let rest = url.strip_prefix("https://").ok_or_else(|| {
                    PublisherError::Invalid("Homebrew bottle URL must be an HTTPS static URL".to_owned())
                })?;
                let (authority, path) = rest.split_once('/').ok_or_else(|| {
                    PublisherError::Invalid("Homebrew bottle URL must include a static path".to_owned())
                })?;
                if authority.is_empty() || authority.contains('@') {
                    return Err(PublisherError::Invalid(
                        "Homebrew bottle URL has an invalid authority".to_owned(),
                    ));
                }
                if path.contains(['?', '#', '%']) || path.split('/').any(|part| matches!(part, "." | "..")) {
                    return Err(PublisherError::Invalid(
                        "Homebrew bottle URL contains unsupported path syntax".to_owned(),
                    ));
                }
                let segments: Vec<_> = path.split('/').collect();
                if segments.len() < 2 || segments[segments.len() - 2] != "bottles" {
                    return Err(PublisherError::Invalid(
                        "Homebrew bottle URL must end in /bottles/<sha256>.tar.gz".to_owned(),
                    ));
                }
                let filename = format!("{sha256}.tar.gz");
                if segments.last().copied() != Some(filename.as_str()) || sha256.len() != 64 {
                    return Err(PublisherError::Invalid(
                        "Homebrew bottle URL and InstallerSha256 do not identify a content-addressed mirror file"
                            .to_owned(),
                    ));
                }
                if inventory.get(&format!("bottles/{filename}")) != Some(&sha256) {
                    return Err(PublisherError::Invalid(format!(
                        "Homebrew bottle is missing from the bottles/ mirror inventory: {filename}"
                    )));
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct PackageManifest {
    id: String,
    name: String,
    version: String,
    moniker: Option<String>,
    locale_docs: Vec<LocaleDocument>,
}

#[derive(Debug, Clone)]
struct LocaleDocument {
    locale: String,
    document: Value,
}

struct CanonicalYaml<'a>(&'a Value);

impl Serialize for CanonicalYaml<'_> {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self.0 {
            Value::Null => serializer.serialize_unit(),
            Value::Bool(value) => serializer.serialize_bool(*value),
            Value::Number(value) => value.serialize(serializer),
            Value::String(value) => serializer.serialize_str(value),
            Value::Sequence(values) => {
                let mut sequence = serializer.serialize_seq(Some(values.len()))?;
                for value in values {
                    sequence.serialize_element(&CanonicalYaml(value))?;
                }
                sequence.end()
            }
            Value::Mapping(values) => {
                let mut entries: Vec<_> = values.iter().collect();
                entries.sort_by(|(left, _), (right, _)| {
                    compare_utf16(left.as_str().unwrap_or_default(), right.as_str().unwrap_or_default())
                });
                let mut map = serializer.serialize_map(Some(entries.len()))?;
                for (key, value) in entries {
                    let key = key
                        .as_str()
                        .ok_or_else(|| serde::ser::Error::custom("manifest JSON object keys must be strings"))?;
                    map.serialize_entry(key, &CanonicalYaml(value))?;
                }
                map.end()
            }
            Value::Tagged(_) => Err(serde::ser::Error::custom(
                "YAML tags are not supported in WinGet manifests",
            )),
        }
    }
}

struct CanonicalInventory<'a>(&'a BTreeMap<String, String>);

impl Serialize for CanonicalInventory<'_> {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut entries: Vec<_> = self.0.iter().collect();
        entries.sort_by(|(left, _), (right, _)| compare_utf16(left, right));
        let mut map = serializer.serialize_map(Some(entries.len()))?;
        for (path, hash) in entries {
            map.serialize_entry(path, hash)?;
        }
        map.end()
    }
}

struct WriterLock {
    _file: File,
}

/// Builds a complete, self-contained v2 index snapshot from manifest files.
///
/// The input and state roots must not overlap. MSZIP sidecars use the native
/// Windows encoder on Windows and portable compatible framing elsewhere.
///
/// # Errors
///
/// Returns an error for unsafe paths, unsupported manifest schema versions,
/// malformed or incomplete manifest sets, filesystem failures, or SQLite failures.
pub fn build(options: &BuildOptions) -> Result<BuildReport> {
    reject_reparse_components(&options.input)?;
    let input = fs::canonicalize(&options.input)?;
    if !input.is_dir() {
        return Err(PublisherError::Invalid(format!(
            "manifest input is not a directory: {}",
            input.display()
        )));
    }
    let state_abs = canonicalize_future_path(&options.state)?;
    ensure_disjoint_roots(&input, &state_abs)?;
    fs::create_dir_all(&state_abs)?;
    let state = fs::canonicalize(&state_abs)?;
    ensure_disjoint_roots(&input, &state)?;
    if state.join("publisher.db").exists() {
        drop(open_state(&state, false)?);
    }
    let _lock = acquire_lock(&state)?;

    let (mut inventory, groups) = scan_manifests(&input)?;
    if groups.is_empty() {
        return Err(PublisherError::Invalid(format!(
            "no supported manifest YAML files found under {}",
            input.display()
        )));
    }
    let profile = profile_for_manifests(&groups)?;
    let bottle_assets = collect_bottle_assets(&input, &mut inventory)?;
    if profile == PublisherProfile::Homebrew {
        validate_homebrew_bottle_assets(&groups, &inventory.files)?;
    } else if !bottle_assets.is_empty() {
        return Err(PublisherError::Invalid(
            "bottles/ assets are only supported by the Homebrew publisher profile".to_owned(),
        ));
    }
    let mut previous: Option<BTreeMap<String, String>> = None;
    if state.join("publisher.db").is_file() {
        let connection = open_state(&state, false)?;
        let latest: Option<String> = connection
            .query_row("SELECT value FROM metadata WHERE name='lastBuildId'", [], |row| {
                row.get(0)
            })
            .optional()?;
        if let Some(build_id) = latest {
            let old_inventory: String =
                connection.query_row("SELECT inventory FROM builds WHERE id=?1", [&build_id], |row| {
                    row.get(0)
                })?;
            let old: BTreeMap<String, String> = serde_json::from_str(&old_inventory)?;
            let snapshot = state.join("builds").join(&build_id);
            // A removed snapshot directory is rebuilt below instead of failing every later build.
            if old == inventory.files && fs::symlink_metadata(&snapshot).is_ok() {
                verify_snapshot_path(&snapshot)?;
                let metadata: SnapshotMetadata = serde_json::from_slice(&fs::read(snapshot.join("snapshot.json"))?)?;
                validate_recorded_snapshot(&connection, &metadata)?;
                if metadata.profile != profile {
                    return Err(PublisherError::Invalid(
                        "snapshot profile does not match the scanned manifests".to_owned(),
                    ));
                }
                return report_from_snapshot(&snapshot, &build_id, (0, 0));
            }
            previous = Some(old);
        }
    }
    let changes = previous.as_ref().map_or((0, 0), |old| {
        let changed = inventory
            .files
            .iter()
            .filter(|(path, hash)| old.get(*path) != Some(*hash))
            .count();
        let removed = old.keys().filter(|path| !inventory.files.contains_key(*path)).count();
        (changed, removed)
    });
    let build_id = build_identifier(&inventory)?;
    let snapshots = state.join("builds");
    reject_reparse_components(&snapshots)?;
    fs::create_dir_all(&snapshots)?;
    let snapshot = snapshots.join(&build_id);
    if snapshot.exists() {
        verify_snapshot_path(&snapshot)?;
        let snapshot_data: SnapshotMetadata = serde_json::from_slice(&fs::read(snapshot.join("snapshot.json"))?)?;
        if snapshot_data.profile != profile {
            return Err(PublisherError::Invalid(
                "snapshot profile does not match the scanned manifests".to_owned(),
            ));
        }
        record_build(&state, &build_id, &snapshot_data)?;
        return report_from_snapshot(&snapshot, &build_id, changes);
    }
    let staging = snapshots.join(format!(".staging-{build_id}"));
    if staging.exists() {
        remove_owned_staging(&staging)?;
    }
    fs::create_dir(&staging)?;
    let result = (|| {
        build_snapshot(&staging, groups, &build_id, &input, &bottle_assets)?;
        let snapshot_data = snapshot_metadata(&staging, &inventory, &build_id, profile)?;
        write_json(&staging.join("snapshot.json"), &snapshot_data)?;
        Ok::<_, PublisherError>(snapshot_data)
    })();
    let snapshot_data = match result {
        Ok(snapshot_data) => snapshot_data,
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }
    };
    if let Err(error) = fs::rename(&staging, &snapshot) {
        let _ = fs::remove_dir_all(&staging);
        return Err(error.into());
    }
    record_build(&state, &build_id, &snapshot_data)?;
    report_from_snapshot(&snapshot, &build_id, changes)
}

/// Computes input changes relative to the most recent successful build.
///
/// # Errors
///
/// Returns an error if state is absent or unreadable, or if manifest inputs are invalid.
pub fn diff(options: &BuildOptions) -> Result<DiffReport> {
    reject_reparse_components(&options.input)?;
    reject_reparse_components(&options.state)?;
    let input = fs::canonicalize(&options.input)?;
    let state = fs::canonicalize(&options.state)?;
    ensure_disjoint_roots(&input, &state)?;
    let connection = open_state(&state, false)?;
    let previous: Option<String> = connection
        .query_row("SELECT value FROM metadata WHERE name='lastBuildId'", [], |row| {
            row.get(0)
        })
        .optional()?;
    let (current, _) = scan_manifests(&input)?;
    let Some(build_id) = previous else {
        return Ok(DiffReport {
            added: current.files.keys().cloned().collect(),
            ..DiffReport::default()
        });
    };
    let previous_inventory: String =
        connection.query_row("SELECT inventory FROM builds WHERE id=?1", [&build_id], |row| {
            row.get(0)
        })?;
    let previous_files: BTreeMap<String, String> = serde_json::from_str(&previous_inventory)?;
    let mut added = Vec::new();
    let mut changed = Vec::new();
    let mut removed = Vec::new();
    for (path, hash) in &current.files {
        match previous_files.get(path) {
            None => added.push(path.clone()),
            Some(previous_hash) if previous_hash != hash => changed.push(path.clone()),
            _ => {}
        }
    }
    for path in previous_files.keys() {
        if !current.files.contains_key(path) {
            removed.push(path.clone());
        }
    }
    let published = is_published(&connection, &build_id)?;
    Ok(DiffReport {
        last_build_id: Some(build_id),
        last_build_published: published,
        added,
        changed,
        removed,
    })
}

/// Reads publisher state without creating or changing files.
///
/// # Errors
///
/// Returns an error if the state directory is absent, incompatible, or unreadable.
pub fn status(state: impl AsRef<Path>) -> Result<StatusReport> {
    reject_reparse_components(state.as_ref())?;
    let state = fs::canonicalize(state)?;
    let connection = open_state(&state, false)?;
    let latest: Option<String> = connection
        .query_row("SELECT value FROM metadata WHERE name='lastBuildId'", [], |row| {
            row.get(0)
        })
        .optional()?;
    let last_published_build_id: Option<String> = connection
        .query_row(
            "SELECT value FROM metadata WHERE name='lastPublishedBuildId'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let build_count: i64 = connection.query_row("SELECT COUNT(*) FROM builds", [], |row| row.get(0))?;
    let build_count = usize::try_from(build_count)
        .map_err(|_| PublisherError::Invalid("publisher build count is invalid".to_owned()))?;
    let Some(build_id) = latest else {
        return Ok(StatusReport {
            last_published_build_id,
            build_count,
            ..StatusReport::default()
        });
    };
    let (inventory, summary): (String, String) = connection.query_row(
        "SELECT inventory, summary FROM builds WHERE id=?1",
        [&build_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let summary: serde_json::Value = serde_json::from_str(&summary)?;
    let report = BuildReport {
        build_id: build_id.clone(),
        snapshot_directory: display_path(&state.join("builds").join(&build_id)),
        packages: json_count(&summary, "packageCount")?,
        manifests: json_count(&summary, "manifestCount")?,
        changed_files: 0,
        removed_files: 0,
        files: serde_json::from_str::<BTreeMap<String, String>>(&inventory)?.len(),
    };
    Ok(StatusReport {
        last_build_published: is_published(&connection, &build_id)?,
        last_build_timestamp: summary["createdUtc"].as_str().map(str::to_owned),
        last_build_id: Some(build_id),
        last_published_build_id,
        build_count,
        last_build: Some(report),
    })
}

/// Checks a snapshot or a previously published static directory.
///
/// # Errors
///
/// Returns an error if any inventory file is missing or differs from its stored hash.
pub fn verify(state: impl AsRef<Path>, build_id: Option<&str>, destination: Option<&Path>) -> Result<VerifyReport> {
    if let Some(destination) = destination {
        if build_id.is_some() {
            return Err(PublisherError::Invalid(
                "--build cannot be used with --destination".to_owned(),
            ));
        }
        return verify_destination(destination);
    }
    reject_reparse_components(state.as_ref())?;
    let state = fs::canonicalize(state)?;
    let connection = open_state(&state, false)?;
    let selected = match build_id {
        Some(value) => value.to_owned(),
        None => connection.query_row("SELECT value FROM metadata WHERE name='lastBuildId'", [], |row| {
            row.get::<_, String>(0)
        })?,
    };
    validate_build_id(&selected)?;
    let snapshot = state.join("builds").join(&selected);
    verify_snapshot_path(&snapshot)?;
    let metadata: SnapshotMetadata = serde_json::from_slice(&fs::read(snapshot.join("snapshot.json"))?)?;
    validate_recorded_snapshot(&connection, &metadata)?;
    Ok(VerifyReport {
        valid: true,
        subject: "unsigned build snapshot".to_owned(),
        artifact_count: metadata.artifacts.len() + 1,
        build_id: Some(selected),
    })
}

/// Reports packaging tools available on the current host.
#[must_use]
pub fn doctor() -> DoctorReport {
    doctor_with_tools(None)
}

/// Reports publisher capabilities. The legacy tool path is ignored.
#[must_use]
pub fn doctor_with_tools(_psign_tool_path: Option<&Path>) -> DoctorReport {
    DoctorReport {
        operating_system: format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
        psign_tool_path: None,
        signature_verification_backend: psign_sign::VERIFICATION_BACKEND_NAME.to_owned(),
        code_signing_backend: psign_sign::SIGNING_BACKEND_NAME.to_owned(),
        signed_publish: true,
        built_in_signing_available: true,
        native_mszip_available: cfg!(windows),
    }
}

/// Signs an MSIX-family package in-process using the bundled `psign-signing` library.
///
/// # Errors
///
/// Returns an error for missing/unsafe target paths, non-MSIX extensions, invalid or
/// conflicting signing options, or signing/self-verification failures.
pub fn sign_msix(msix: &Path, signing: &SigningOptions) -> Result<SignReport> {
    psign_sign::sign_file(msix, signing)
}

/// Verifies a published static source and, unless unsigned-development, its MSIX signature.
///
/// Signature trust uses `trusted_ca` when given; otherwise the Windows trust store on
/// Windows and Microsoft AuthRoot anchors elsewhere.
///
/// # Errors
///
/// Returns an error when the ownership inventory, MSIX contents, or signature is invalid.
pub fn verify_published_destination(
    destination: &Path,
    psign_tool: Option<&Path>,
    trusted_ca: &[PathBuf],
) -> Result<VerifyReport> {
    verify_destination_with_tool(
        destination,
        psign_tool,
        trusted_ca,
        psign::SignaturePolicy::Published,
        &BTreeMap::new(),
    )
}

/// Builds an unsigned source MSIX from an immutable snapshot for external signing.
/// The snapshot profile selects `source2.msix` (Windows) or `brew.msix` (Homebrew).
///
/// # Errors
///
/// Returns an error for invalid package identity/version, overlapping or unsafe paths,
/// invalid snapshot state, or failed optional pre-flight destination checks.
pub fn package(options: &PackageOptions) -> Result<PackageReport> {
    if options.msix.as_os_str().is_empty() {
        return Err(PublisherError::Invalid("MSIX output path must not be empty".to_owned()));
    }
    reject_reparse_components(&options.state)?;
    reject_reparse_components(&options.msix)?;
    if options.msix.is_dir() {
        return Err(PublisherError::Invalid(format!(
            "MSIX output path is a directory: {}",
            options.msix.display()
        )));
    }
    validate_package_identity(&options.name, &options.publisher)?;
    let package_version = normalize_msix_version(&options.version)?;
    let active_signing = options.signing.as_ref().filter(|s| s.has_any_configuration());
    if let Some(signing) = active_signing {
        psign_sign::validate_msix_extension(&options.msix)?;
        psign_sign::validate_options(signing)?;
    }
    let state = fs::canonicalize(&options.state)?;
    let msix_abs = canonicalize_future_path(&options.msix)?;
    if msix_abs.is_dir() {
        return Err(PublisherError::Invalid(format!(
            "MSIX output path is a directory: {}",
            options.msix.display()
        )));
    }
    ensure_disjoint_roots(&state, &msix_abs)?;
    let destination_abs = match &options.destination {
        Some(dest) => {
            if dest.as_os_str().is_empty() {
                return Err(PublisherError::Invalid(
                    "destination directory must not be empty".to_owned(),
                ));
            }
            reject_reparse_components(dest)?;
            let abs = canonicalize_future_path(dest)?;
            ensure_disjoint_roots(&state, &abs)?;
            ensure_disjoint_roots(&abs, &msix_abs)?;
            Some(abs)
        }
        None => None,
    };

    let connection = open_state(&state, false)?;
    let _lock = acquire_lock(&state)?;
    let build_id = match &options.build_id {
        Some(value) => value.clone(),
        None => connection.query_row("SELECT value FROM metadata WHERE name='lastBuildId'", [], |row| {
            row.get::<_, String>(0)
        })?,
    };
    validate_build_id(&build_id)?;
    let snapshot = state.join("builds").join(&build_id);
    verify_snapshot_path(&snapshot)?;
    let snapshot_metadata: SnapshotMetadata = serde_json::from_slice(&fs::read(snapshot.join("snapshot.json"))?)?;
    validate_recorded_snapshot(&connection, &snapshot_metadata)?;
    if snapshot_metadata.profile == PublisherProfile::Homebrew
        && options.msix.file_name().and_then(|name| name.to_str()) != Some("brew.msix")
    {
        return Err(PublisherError::Invalid(
            "Homebrew profile requires the package output file to be named brew.msix".to_owned(),
        ));
    }

    if let Some(dest) = destination_abs.filter(|path| path.exists()) {
        let dest = fs::canonicalize(&dest)?;
        let raw_marker = read_owner_marker(&dest.join(".pinget-publisher.json"))?;
        let had_uncommitted_marker = raw_marker.is_some();
        let effective_marker = match raw_marker {
            Some(marker) => resolve_pending_commit(&dest, marker)?,
            None => None,
        };
        match effective_marker {
            Some(owner) => {
                if owner.package_name != options.name || owner.publisher != options.publisher {
                    return Err(PublisherError::Invalid(
                        "destination is owned by a different package identity".to_owned(),
                    ));
                }
                match compare_quad_version(&package_version, &owner.package_version)? {
                    std::cmp::Ordering::Less => {
                        return Err(PublisherError::Invalid(format!(
                            "package version {package_version} must be greater than previously published version {}",
                            owner.package_version
                        )));
                    }
                    std::cmp::Ordering::Equal
                        if owner.build_id != build_id || owner.index_hash != snapshot_metadata.index_hash =>
                    {
                        return Err(PublisherError::Invalid(
                            "the package version has already been used for different build content or index; use a higher version".to_owned(),
                        ));
                    }
                    std::cmp::Ordering::Equal | std::cmp::Ordering::Greater => {}
                }
            }
            None => {
                ensure_adoptable_unowned_destination(&dest, &snapshot_metadata.artifacts, had_uncommitted_marker)?;
            }
        }
    }

    let index_bytes = fs::read(snapshot.join("Public").join("index.db"))?;
    let index_hash = sha256_hex(&index_bytes);
    if index_hash != snapshot_metadata.index_hash {
        return Err(PublisherError::Invalid("snapshot index hash mismatch".to_owned()));
    }
    let mut package_files = appx_assets(&options.name, &options.publisher, &package_version)?;
    package_files.push(("Public/index.db".to_owned(), index_bytes));
    let msix_bytes = msix::write_package(&package_files)?;

    let parent = msix_abs.parent().ok_or_else(|| {
        PublisherError::Invalid(format!(
            "MSIX output path has no parent directory: {}",
            options.msix.display()
        ))
    })?;
    fs::create_dir_all(parent)?;
    reject_reparse_components(&msix_abs)?;
    let file_name = msix_abs
        .file_name()
        .ok_or_else(|| PublisherError::Invalid(format!("invalid MSIX output path: {}", options.msix.display())))?
        .to_string_lossy();
    let suffix = unique_temporary_suffix();
    let temp_msix = if active_signing.is_some() {
        psign_sign::sibling_temp_msix_path(parent, &msix_abs, &suffix)
    } else {
        parent.join(format!(".{file_name}.{suffix}.tmp"))
    };
    let write_result = (|| -> Result<String> {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&temp_msix)?;
        file.write_all(&msix_bytes)?;
        file.sync_all()?;
        drop(file);
        let package_hash = if let Some(signing) = active_signing {
            let _ = psign_sign::sign_file(&temp_msix, signing)?;
            psign::verify_package_signature(&temp_msix, &options.publisher)?;
            sha256_hex(&fs::read(&temp_msix)?)
        } else {
            sha256_hex(&msix_bytes)
        };
        atomic_replace(&temp_msix, &msix_abs)?;
        Ok(package_hash)
    })();
    let package_hash = match write_result {
        Ok(hash) => hash,
        Err(error) => {
            let _ = fs::remove_file(&temp_msix);
            return Err(error);
        }
    };

    Ok(PackageReport {
        build_id,
        msix_path: display_path(&fs::canonicalize(&msix_abs)?),
        package_name: options.name.clone(),
        publisher: options.publisher.clone(),
        package_version,
        index_hash,
        package_hash,
    })
}

/// Verifies a source MSIX and publishes one immutable snapshot to a local static directory.
///
/// # Errors
///
/// Returns an error for invalid MSIX contents or identity/version, missing verification tools,
/// untrusted or missing signatures, unsafe destinations, or conflicting immutable files.
pub fn publish(options: &PublishOptions) -> Result<PublishReport> {
    publish_with_hooks(options, |_| Ok(()), |_, _| {})
}

/// Package-swap points observed by [`publish_with_hooks`]; tests use them to capture the
/// destination exactly as a process killed at that point would leave it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommitStep {
    /// The pending marker is written and the package is staged; the root MSIX is not yet replaced.
    BeforePackageSwap,
    /// The root MSIX is replaced; the pending record is not yet dropped.
    AfterPackageSwap,
}

/// Publishes with test hooks: `after_copy` runs after the feed artifacts are copied (an error
/// aborts and rolls back), and `on_commit_step` observes the package-swap steps.
fn publish_with_hooks(
    options: &PublishOptions,
    after_copy: impl FnOnce(&Path) -> Result<()>,
    on_commit_step: impl FnMut(CommitStep, &Path),
) -> Result<PublishReport> {
    reject_reparse_components(&options.state)?;
    reject_reparse_components(&options.destination)?;

    let has_inline_identity = options.name.is_some() || options.publisher.is_some() || options.version.is_some();
    let active_signing = options.signing.as_ref().filter(|s| s.has_any_configuration());
    if options.msix.is_some() && has_inline_identity {
        return Err(PublisherError::Invalid(
            "Do not combine --msix with --name, --publisher, or --version.".to_owned(),
        ));
    }
    if options.unsigned_development && active_signing.is_some() {
        return Err(PublisherError::Invalid(
            "Do not combine --unsigned-development with signing options.".to_owned(),
        ));
    }

    let inline_identity = if options.msix.is_none() {
        let (Some(name), Some(publisher), Some(version)) = (
            options.name.as_deref(),
            options.publisher.as_deref(),
            options.version.as_deref(),
        ) else {
            return Err(PublisherError::Invalid(
                "Provide --msix, or provide all of --name, --publisher, and --version to package inline.".to_owned(),
            ));
        };
        validate_package_identity(name, publisher)?;
        let normalized_version = normalize_msix_version(version)?;
        if !options.unsigned_development && active_signing.is_none() {
            return Err(PublisherError::Invalid(
                "Provide signing options (such as --pfx, --cert-sha1, --azure-key-vault-url, or --artifact-signing-*) or pass a pre-signed --msix file."
                    .to_owned(),
            ));
        }
        Some((name.to_owned(), publisher.to_owned(), normalized_version))
    } else {
        None
    };

    if let Some(signing) = active_signing {
        psign_sign::validate_options(signing)?;
    }

    let state = fs::canonicalize(&options.state)?;
    let destination_abs = canonicalize_future_path(&options.destination)?;
    ensure_disjoint_roots(&state, &destination_abs)?;

    let msix_abs = match options.msix.as_deref() {
        Some(msix) => {
            reject_reparse_components(msix)?;
            if !msix.exists() || msix.is_dir() {
                return Err(PublisherError::Invalid(format!(
                    "source MSIX does not exist: {}",
                    msix.display()
                )));
            }
            let abs = fs::canonicalize(msix)?;
            ensure_disjoint_roots(&state, &abs)?;
            ensure_disjoint_roots(&destination_abs, &abs)?;
            Some(abs)
        }
        None => None,
    };

    let connection = open_state(&state, false)?;
    let _lock = acquire_lock(&state)?;
    let build_id = match &options.build_id {
        Some(value) => value.clone(),
        None => connection.query_row("SELECT value FROM metadata WHERE name='lastBuildId'", [], |row| {
            row.get::<_, String>(0)
        })?,
    };
    validate_build_id(&build_id)?;
    let snapshot = state.join("builds").join(&build_id);
    verify_snapshot_path(&snapshot)?;
    let snapshot_metadata: SnapshotMetadata = serde_json::from_slice(&fs::read(snapshot.join("snapshot.json"))?)?;
    validate_recorded_snapshot(&connection, &snapshot_metadata)?;
    let msix_name = snapshot_metadata.profile.package_file_name();
    if let Some(msix) = options.msix.as_deref()
        && snapshot_metadata.profile == PublisherProfile::Homebrew
        && msix.file_name().and_then(|name| name.to_str()) != Some(msix_name)
    {
        return Err(PublisherError::Invalid(
            "Homebrew profile requires the signed package file to be named brew.msix".to_owned(),
        ));
    }

    // Stage the package into private state immediately so all packaging, signing, inspection,
    // verification, hashing, and promotion run against an immutable copy.
    let temporary = state.join(format!(".publish-{build_id}.staging"));
    if temporary.exists() {
        remove_owned_staging(&temporary)?;
    }
    fs::create_dir(&temporary)?;
    let result = (|| -> Result<PublishReport> {
        let staged_msix = temporary.join(msix_name);
        if let Some((name, publisher, normalized_version)) = inline_identity {
            let index_bytes = fs::read(snapshot.join("Public").join("index.db"))?;
            if sha256_hex(&index_bytes) != snapshot_metadata.index_hash {
                return Err(PublisherError::Invalid("snapshot index hash mismatch".to_owned()));
            }
            let mut package_files = appx_assets(&name, &publisher, &normalized_version)?;
            package_files.push(("Public/index.db".to_owned(), index_bytes));
            let msix_bytes = msix::write_package(&package_files)?;
            fs::write(&staged_msix, msix_bytes)?;
            if let Some(signing) = active_signing {
                let _ = psign_sign::sign_file(&staged_msix, signing)?;
            }
        } else if let Some(source_msix) = msix_abs.as_deref() {
            fs::copy(source_msix, &staged_msix)?;
            if let Some(signing) = active_signing {
                let pre_sign = parse_source_msix(&staged_msix)?;
                if pre_sign.has_signature_parts {
                    return Err(PublisherError::Invalid(
                        "cannot apply built-in signing to an already signed --msix; omit signing options to publish the pre-signed package"
                            .to_owned(),
                    ));
                }
                let _ = psign_sign::sign_file(&staged_msix, signing)?;
            }
        }

        let parsed_msix = parse_source_msix(&staged_msix)?;
        validate_package_identity(&parsed_msix.package_name, &parsed_msix.publisher)?;
        let canonical_version = normalize_msix_version(&parsed_msix.package_version)?;
        if parsed_msix.package_version != canonical_version {
            return Err(PublisherError::Invalid(format!(
                "source MSIX manifest version '{}' is not in canonical four-part form '{canonical_version}'",
                parsed_msix.package_version
            )));
        }
        if parsed_msix.index_hash != snapshot_metadata.index_hash {
            return Err(PublisherError::Invalid(
                "source MSIX contains a v2 index different from the published build".to_owned(),
            ));
        }
        if options.unsigned_development {
            if parsed_msix.has_signature_parts {
                return Err(PublisherError::Invalid(
                    "cannot publish a signed MSIX with --unsigned-development; omit --unsigned-development so signature verification runs"
                        .to_owned(),
                ));
            }
        } else {
            psign::verify(
                &staged_msix,
                &parsed_msix.publisher,
                &options.trusted_ca,
                psign::SignaturePolicy::NewlySigned,
            )?;
        }

        read_owner_marker(&destination_abs.join(".pinget-publisher.json"))?;
        let _destination_lock = acquire_destination_lock(&destination_abs)?;
        fs::create_dir_all(&destination_abs)?;
        let destination = fs::canonicalize(&destination_abs)?;
        ensure_disjoint_roots(&state, &destination)?;
        if let Some(source_msix) = msix_abs.as_deref() {
            ensure_disjoint_roots(&destination, source_msix)?;
        }
        let marker_path = destination.join(".pinget-publisher.json");
        // An interrupted package swap is completed or rolled back before anything else looks at the marker.
        let prior = finalize_pending_commit(&destination, read_owner_marker(&marker_path)?)?;
        match prior.as_ref() {
            Some(owner) => remove_stale_publication_temporaries(&destination, &owner.artifacts)?,
            None => {
                ensure_adoptable_unowned_destination(&destination, &snapshot_metadata.artifacts, false)?;
                remove_stale_publication_temporaries(&destination, &BTreeMap::new())?;
            }
        }
        let unsigned_development = options.unsigned_development;
        if let Some(owner) = prior.as_ref() {
            let reuse = owner.build_id == build_id
                && owner.index_hash == snapshot_metadata.index_hash
                && compare_quad_version(&canonical_version, &owner.package_version)? == std::cmp::Ordering::Equal;
            // The package about to be replaced only needs intact digests and the expected signer: an
            // expired or rotated signing certificate must not block the next publication.
            let policy = if reuse {
                psign::SignaturePolicy::Published
            } else {
                psign::SignaturePolicy::Superseded
            };
            // Fully copied artifacts of this snapshot left by an interrupted publication are adopted.
            let verified = verify_destination_with_tool(
                &destination,
                options.psign_tool.as_deref(),
                &options.trusted_ca,
                policy,
                &snapshot_metadata.artifacts,
            )?;
            if owner.package_name != parsed_msix.package_name || owner.publisher != parsed_msix.publisher {
                return Err(PublisherError::Invalid(
                    "destination is owned by a different package identity".to_owned(),
                ));
            }
            if reuse {
                if owner.unsigned_development != unsigned_development {
                    return Err(PublisherError::Invalid(
                        "the package version has already been published with a different signing mode".to_owned(),
                    ));
                }
                mark_published(&state, &build_id)?;
                return Ok(PublishReport {
                    valid: true,
                    subject: verified.subject,
                    artifact_count: verified.artifact_count,
                    build_id: build_id.clone(),
                    destination: display_path(&destination),
                    unsigned_development: owner.unsigned_development,
                    reused: true,
                });
            }
            match compare_quad_version(&canonical_version, &owner.package_version)? {
                std::cmp::Ordering::Less => {
                    return Err(PublisherError::Invalid(format!(
                        "package version {} must be greater than previously published version {}",
                        canonical_version, owner.package_version
                    )));
                }
                std::cmp::Ordering::Equal => {
                    return Err(PublisherError::Invalid(
                        "the package version has already been used for different build content or index; use a higher version".to_owned(),
                    ));
                }
                std::cmp::Ordering::Greater => {}
            }
        }
        let current_inventory = published_inventory(&destination)?;
        if let Some(owner) = prior.as_ref() {
            for (path, expected) in &owner.artifacts {
                if current_inventory.get(path) != Some(expected) {
                    return Err(PublisherError::Invalid(format!(
                        "owned publication file is missing or modified: {path}"
                    )));
                }
            }
            for (path, actual) in &current_inventory {
                if owner.artifacts.get(path) != Some(actual) && snapshot_metadata.artifacts.get(path) != Some(actual) {
                    return Err(PublisherError::Invalid(format!(
                        "destination contains an untracked or modified file: {path}"
                    )));
                }
            }
        }
        reject_case_variant_paths(&destination, prior.as_ref(), &snapshot_metadata.artifacts)?;
        promote_staged_package(
            &snapshot,
            &staged_msix,
            &destination,
            options,
            &parsed_msix.package_name,
            &parsed_msix.publisher,
            &canonical_version,
            &build_id,
            msix_name,
            prior,
            after_copy,
            on_commit_step,
        )
    })();
    let _ = fs::remove_dir_all(&temporary);
    result
}

fn build_snapshot(
    staging: &Path,
    groups: BTreeMap<(String, String), Vec<ManifestDocument>>,
    build_id: &str,
    input: &Path,
    bottle_assets: &[String],
) -> Result<()> {
    let feed = staging.join("feed");
    fs::create_dir_all(&feed)?;
    for relative in bottle_assets {
        copy_bottle_asset(input, &feed, relative)?;
    }
    fs::create_dir_all(staging.join("Public"))?;
    let mut db = Connection::open(staging.join("Public").join("index.db"))?;
    db.execute_batch(INDEX_SCHEMA)?;
    db.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;")?;
    db.execute(
        "INSERT INTO metadata(name,value) VALUES('majorVersion','2'),('minorVersion','0'),('databaseIdentifier',?1),('lastwritetime',?2)",
        params![format!("{{{}}}", uuid_string(build_id)), Utc::now().timestamp().to_string()],
    )?;
    let transaction = db.transaction()?;
    // Keyed and ordered like the .NET publisher's OrdinalIgnoreCase grouping, so package rows
    // get the same rowids on both sides.
    let mut by_package: BTreeMap<Vec<u16>, Vec<PackageManifest>> = BTreeMap::new();
    let mut package_spellings = BTreeMap::<Vec<u16>, String>::new();
    for ((id, _), documents) in groups {
        let package = merge_documents(&id, documents)?;
        let key = ordinal_ignore_case_key(&package.id);
        if let Some(previous) = package_spellings.get(&key)
            && previous != &package.id
        {
            return Err(PublisherError::Invalid(format!(
                "PackageIdentifier differs only by casing: '{previous}' and '{}'.",
                package.id
            )));
        }
        package_spellings
            .entry(key.clone())
            .or_insert_with(|| package.id.clone());
        by_package.entry(key).or_default().push(package);
    }
    for (row_index, (_, mut versions)) in by_package.into_iter().enumerate() {
        versions.sort_by(|left, right| compare_winget_versions(&left.version, &right.version));
        if versions
            .windows(2)
            .any(|pair| compare_winget_versions(&pair[0].version, &pair[1].version) == std::cmp::Ordering::Equal)
        {
            return Err(PublisherError::Invalid(format!(
                "duplicate package version {} for {}",
                versions[0].version, versions[0].id
            )));
        }
        let latest = versions
            .last()
            .ok_or_else(|| PublisherError::Invalid("empty package version group".to_owned()))?
            .clone();
        reject_overlapping_arp_ranges(&latest.id, &versions)?;
        let mut version_records = Vec::new();
        for package in &versions {
            let mut locale_docs = package.locale_docs.clone();
            locale_docs.sort_by_key(|left| left.locale.to_ascii_lowercase());
            for locale in locale_docs {
                let locale_package = PackageManifest {
                    id: package.id.clone(),
                    name: package.name.clone(),
                    version: package.version.clone(),
                    moniker: package.moniker.clone(),
                    locale_docs: vec![locale.clone()],
                };
                let locale_fields = catalog_fields_all(std::slice::from_ref(&locale_package))?;
                let manifest_bytes = serialize_merged(&locale.document)?;
                let manifest_hash = sha256_hex(&manifest_bytes);
                let manifest_relative = format!(
                    "manifests/{}/{}/{}/{}.yaml",
                    safe_component(&package.id)?,
                    safe_component(&package.version)?,
                    safe_component(&locale.locale)?,
                    &manifest_hash[..16]
                );
                write_relative(&feed, &manifest_relative, &manifest_bytes)?;
                version_records.push((
                    package.version.clone(),
                    locale.locale,
                    manifest_relative,
                    manifest_hash,
                    locale_fields.7,
                    locale_fields.8,
                ));
            }
        }
        version_records
            .sort_by(|left, right| compare_winget_versions(&right.0, &left.0).then_with(|| left.1.cmp(&right.1)));
        let mut version_yaml = String::from("sV: \"1.0\"\nvD:\n");
        for (version, _, path, hash, min_version, max_version) in &version_records {
            version_yaml.push_str(&format!("  - v: {}\n", json_quote(version)?,));
            if let Some(min_version) = min_version {
                version_yaml.push_str(&format!("    aMiV: {}\n", json_quote(min_version)?));
            }
            if let Some(max_version) = max_version {
                version_yaml.push_str(&format!("    aMaV: {}\n", json_quote(max_version)?));
            }
            version_yaml.push_str(&format!(
                "    rP: {}\n    s256H: {}\n",
                json_quote(path)?,
                json_quote(hash)?
            ));
        }
        let sidecar_bytes = compress_mszip(version_yaml.as_bytes())?;
        let sidecar_hash = sha256_hex(&sidecar_bytes);
        let sidecar_relative = format!(
            "packages/{}/{}/versionData.mszyml",
            safe_component(&latest.id)?,
            &sidecar_hash[..8]
        );
        write_relative(&feed, &sidecar_relative, &sidecar_bytes)?;
        let fields = catalog_fields_all(&versions)?;
        // WinGet fills the package row's ARP bounds from the latest version only (Interface_2_0 PrepareForPackaging).
        let (arp_min_version, arp_max_version) = arp_version_range(std::slice::from_ref(&latest))?.unzip();
        let row_id =
            i64::try_from(row_index + 1).map_err(|_| PublisherError::Invalid("too many package rows".to_owned()))?;
        // WinGet trims PackageName and Moniker and stores no moniker rather than an empty one
        // (ManifestYamlPopulator, Interface_2_0 PrepareForPackaging `addIfPresent`).
        let moniker = latest
            .moniker
            .as_deref()
            .map(winget_trim)
            .filter(|moniker| !moniker.is_empty());
        transaction.execute(
            "INSERT INTO packages(rowid,id,name,moniker,latest_version,arp_min_version,arp_max_version,hash) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                row_id,
                latest.id,
                winget_trim(&latest.name),
                moniker,
                latest.version,
                arp_min_version,
                arp_max_version,
                Sha256::digest(&sidecar_bytes).as_slice()
            ],
        )?;
        insert_terms(&transaction, "tags2", "tag", "tags2_map", "tag", row_id, &fields.0)?;
        insert_terms(
            &transaction,
            "commands2",
            "command",
            "commands2_map",
            "command",
            row_id,
            &fields.1,
        )?;
        insert_correlations(&transaction, "pfns2", "pfn", row_id, &fields.2)?;
        insert_correlations(&transaction, "productcodes2", "productcode", row_id, &fields.3)?;
        insert_correlations(&transaction, "upgradecodes2", "upgradecode", row_id, &fields.4)?;
        insert_correlations(&transaction, "norm_names2", "norm_name", row_id, &fields.5)?;
        insert_correlations(&transaction, "norm_publishers2", "norm_publisher", row_id, &fields.6)?;
    }
    transaction.commit()?;
    drop(db);
    let _ = build_id;
    Ok(())
}

fn scan_manifests(root: &Path) -> Result<(Inventory, ManifestGroups)> {
    let mut files = BTreeMap::new();
    let mut case_paths = BTreeSet::new();
    let mut documents = Vec::new();
    scan_directory(root, root, &mut files, &mut case_paths, &mut documents)?;
    let mut grouped: BTreeMap<(String, String), Vec<ManifestDocument>> = BTreeMap::new();
    // Folded like .NET OrdinalIgnoreCase (full Unicode simple case mapping, not ASCII only): ids that
    // differ only by casing would share one directory on case-insensitive file systems.
    let mut identifiers: BTreeMap<Vec<u16>, String> = BTreeMap::new();
    for document in documents {
        let spelling = identifiers
            .entry(ordinal_ignore_case_key(&document.id))
            .or_insert_with(|| document.id.clone());
        if spelling != &document.id {
            return Err(PublisherError::Invalid(format!(
                "PackageIdentifier differs only by casing: '{spelling}' and '{}'.",
                document.id
            )));
        }
        grouped
            .entry((document.id.clone(), document.version.clone()))
            .or_default()
            .push(document);
    }
    let mut manifests = Vec::with_capacity(grouped.len());
    for ((_, _), docs) in &grouped {
        let first = docs
            .first()
            .ok_or_else(|| PublisherError::Invalid("empty manifest group".to_owned()))?;
        let package = merge_documents(&first.id, docs.clone())?;
        let fields = catalog_fields_all(std::slice::from_ref(&package))?;
        manifests.push(ManifestInventory {
            id: package.id,
            name: package.name,
            latest_version: package.version.clone(),
            version: package.version,
            moniker: package.moniker,
            manifest_path: String::new(),
            manifest_hash: String::new(),
            sidecar_path: String::new(),
            sidecar_hash: String::new(),
            tags: fields.0,
            commands: fields.1,
            pfns: fields.2,
            product_codes: fields.3,
            upgrade_codes: fields.4,
            normalized_names: fields.5,
            normalized_publishers: fields.6,
            arp_min_version: fields.7,
            arp_max_version: fields.8,
        });
    }
    let inventory = Inventory { files, manifests };
    Ok((inventory, grouped))
}

fn scan_directory(
    root: &Path,
    directory: &Path,
    files: &mut BTreeMap<String, String>,
    case_paths: &mut BTreeSet<String>,
    documents: &mut Vec<ManifestDocument>,
) -> Result<()> {
    let mut entries = fs::read_dir(directory)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if is_reparse_point(&metadata) {
            return Err(PublisherError::Invalid(format!(
                "symbolic links and reparse points are not allowed in manifest input: {}",
                path.display()
            )));
        }
        if metadata.is_dir() {
            scan_directory(root, &path, files, case_paths, documents)?;
            continue;
        }
        let extension = path.extension().and_then(|v| v.to_str()).unwrap_or_default();
        if !extension.eq_ignore_ascii_case("yaml") && !extension.eq_ignore_ascii_case("yml") {
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .map_err(|_| PublisherError::Invalid(format!("manifest escaped input root: {}", path.display())))?;
        validate_relative_path(relative)?;
        let path_key = relative
            .to_str()
            .ok_or_else(|| PublisherError::Invalid(format!("manifest path is not valid Unicode: {}", path.display())))?
            .replace('\\', "/");
        if !case_paths.insert(path_key.to_lowercase()) {
            return Err(PublisherError::Invalid(format!(
                "case-colliding manifest path: {path_key}"
            )));
        }
        let bytes = fs::read(&path)?;
        if bytes.len() > 8 * 1024 * 1024 {
            return Err(PublisherError::Invalid(format!(
                "manifest exceeds the 8 MiB limit: {path_key}"
            )));
        }
        files.insert(path_key, sha256_hex(&bytes));
        // The inventory hashes the raw bytes; the parser gets the content without a UTF-8 BOM,
        // which serde_yaml otherwise splits into spurious extra documents.
        let content = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
        let deserializer = serde_yaml::Deserializer::from_slice(content);
        let mut any_document = false;
        let mut document_count = 0usize;
        for document in deserializer {
            // Empty documents count too: WinGet reads only the first document of a file, so a
            // manifest that follows an empty `---` document would be invisible to it.
            document_count += 1;
            if document_count > 1 {
                return Err(PublisherError::Invalid(format!(
                    "expected one YAML document in {}",
                    path.display()
                )));
            }
            let value = serde::de::DeserializeSeed::deserialize(ManifestValue, document).map_err(|source| {
                PublisherError::Yaml {
                    path: path.clone(),
                    source,
                }
            })?;
            validate_yaml_value(&value, 0)?;
            if value.is_null() {
                continue;
            }
            any_document = true;
            let mapping = value.as_mapping().ok_or_else(|| {
                PublisherError::Invalid(format!("manifest document in {} is not a YAML mapping", path.display()))
            })?;
            let manifest_type = required_string(mapping, "ManifestType", &path)?;
            let manifest_version = required_string(mapping, "ManifestVersion", &path)?;
            if !SUPPORTED_MANIFEST_VERSIONS.contains(&manifest_version.as_str()) {
                return Err(PublisherError::Invalid(format!(
                    "unsupported ManifestVersion {manifest_version} in {}; supported versions: {}",
                    path.display(),
                    SUPPORTED_MANIFEST_VERSIONS.join(", ")
                )));
            }
            let kind = manifest_type.clone();
            if !["singleton", "version", "installer", "defaultLocale", "locale"].contains(&kind.as_str()) {
                return Err(PublisherError::Invalid(format!(
                    "unsupported ManifestType {manifest_type} in {}",
                    path.display()
                )));
            }
            let id = required_string(mapping, "PackageIdentifier", &path)?;
            validate_package_identifier(&id)?;
            let version = required_string(mapping, "PackageVersion", &path)?;
            validate_package_version(&version)?;
            let locale = optional_string(mapping, "PackageLocale");
            if matches!(kind.as_str(), "singleton" | "defaultLocale" | "locale") {
                validate_locale(
                    locale.as_deref().ok_or_else(|| {
                        PublisherError::Invalid(format!("missing PackageLocale in {}", path.display()))
                    })?,
                )?;
            }
            documents.push(ManifestDocument {
                path: path.clone(),
                kind: kind.to_ascii_lowercase(),
                id,
                version,
                locale,
                document: value,
            });
        }
        if !any_document {
            return Err(PublisherError::Invalid(format!(
                "manifest file is empty: {}",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Parses one manifest YAML document the way WinGet reads it: string-typed manifest fields keep
/// their original scalar text (`PackageVersion: 1.10` stays `"1.10"`, not the number 1.1).
pub fn parse_manifest_yaml(content: &str) -> std::result::Result<Value, serde_yaml::Error> {
    serde::de::DeserializeSeed::deserialize(ManifestValue, serde_yaml::Deserializer::from_str(content))
}

struct ManifestValue;

struct ManifestString;

impl<'de> serde::de::DeserializeSeed<'de> for ManifestString {
    type Value = Value;

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> std::result::Result<Value, D::Error> {
        deserializer.deserialize_string(self)
    }
}

impl<'de> serde::de::Visitor<'de> for ManifestString {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a string-valued manifest field")
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> std::result::Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_map<M: serde::de::MapAccess<'de>>(self, access: M) -> std::result::Result<Value, M::Error> {
        serde::de::Visitor::visit_map(ManifestValue, access)
    }

    fn visit_seq<S: serde::de::SeqAccess<'de>>(self, mut access: S) -> std::result::Result<Value, S::Error> {
        let mut items = Vec::new();
        while let Some(value) = access.next_element_seed(ManifestString)? {
            items.push(value);
        }
        Ok(Value::Sequence(items))
    }
}

impl<'de> serde::de::DeserializeSeed<'de> for ManifestValue {
    type Value = Value;

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> std::result::Result<Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> serde::de::Visitor<'de> for ManifestValue {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a manifest YAML value")
    }

    fn visit_map<M: serde::de::MapAccess<'de>>(self, mut access: M) -> std::result::Result<Value, M::Error> {
        let mut map = Mapping::new();
        while let Some(key) = access.next_key::<Value>()? {
            let key = key
                .as_str()
                .ok_or_else(|| serde::de::Error::custom("manifest mapping keys must be strings"))?
                .to_owned();
            let value = if matches!(
                key.as_str(),
                "Commands"
                    | "Tags"
                    | "FileExtensions"
                    | "Protocols"
                    | "Capabilities"
                    | "RestrictedCapabilities"
                    | "InstallModes"
                    | "Platform"
                    | "WindowsFeatures"
                    | "WindowsLibraries"
                    | "ExternalDependencies"
                    | "AllowedMarkets"
                    | "ExcludedMarkets"
                    | "UnsupportedOSArchitectures"
                    | "UnsupportedArguments"
            ) {
                Value::Sequence(
                    access
                        .next_value::<Vec<String>>()?
                        .into_iter()
                        .map(Value::String)
                        .collect(),
                )
            } else if is_manifest_string_field(&key) {
                // deserialize_string asks YAML for its original scalar text, not its inferred number.
                access.next_value_seed(ManifestString)?
            } else {
                access.next_value_seed(ManifestValue)?
            };
            if map.insert(Value::String(key.clone()), value).is_some() {
                return Err(serde::de::Error::custom(format!("duplicate manifest key {key}")));
            }
        }
        Ok(Value::Mapping(map))
    }

    fn visit_seq<S: serde::de::SeqAccess<'de>>(self, mut access: S) -> std::result::Result<Value, S::Error> {
        let mut items = Vec::new();
        while let Some(value) = access.next_element_seed(ManifestValue)? {
            items.push(value);
        }
        Ok(Value::Sequence(items))
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> std::result::Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_bool<E: serde::de::Error>(self, value: bool) -> std::result::Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E: serde::de::Error>(self, value: i64) -> std::result::Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> std::result::Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> std::result::Result<Value, E> {
        if !value.is_finite() {
            return Err(E::custom(
                "non-finite numbers cannot be represented in merged manifest JSON",
            ));
        }
        Ok(Value::Number(value.into()))
    }

    fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Value, E> {
        Ok(Value::Null)
    }
}

fn is_manifest_string_field(key: &str) -> bool {
    key.ends_with("Sha256")
        || key.ends_with("Url")
        || matches!(
            key,
            "PackageIdentifier"
                | "PackageVersion"
                | "ManifestVersion"
                | "ManifestType"
                | "DefaultLocale"
                | "PackageLocale"
                | "PackageName"
                | "Publisher"
                | "Moniker"
                | "DisplayName"
                | "DisplayVersion"
                | "MinimumVersion"
                | "MinimumOSVersion"
                | "PackageFamilyName"
                | "ProductCode"
                | "UpgradeCode"
                | "InstallerUrl"
                | "InstallerLocale"
                | "InstallerType"
                | "NestedInstallerType"
                | "Architecture"
                | "Scope"
                | "License"
                | "ShortDescription"
                | "Description"
                | "Copyright"
                | "PublisherUrl"
                | "PublisherSupportUrl"
                | "PrivacyUrl"
                | "Author"
                | "PackageUrl"
                | "LicenseUrl"
                | "CopyrightUrl"
                | "ReleaseNotes"
                | "ReleaseNotesUrl"
                | "PurchaseUrl"
                | "InstallationNotes"
                | "InstallLocation"
                | "DefaultInstallLocation"
                | "RelativeFilePath"
                | "PortableCommandAlias"
                | "IconUrl"
                | "IconFileType"
                | "IconResolution"
                | "IconTheme"
                | "DocumentLabel"
                | "DocumentUrl"
                | "Silent"
                | "SilentWithProgress"
                | "Interactive"
                | "Log"
                | "Upgrade"
                | "Custom"
                | "Repair"
                | "FileType"
                | "ReleaseDate"
                | "Commands"
                | "Tags"
                | "FileExtensions"
                | "Protocols"
                | "Capabilities"
                | "RestrictedCapabilities"
                | "InstallModes"
                | "Platform"
                | "UpgradeBehavior"
                | "AuthenticationType"
                | "Resource"
                | "ModuleName"
                | "Argument"
                | "Command"
                | "Uninstall"
                | "Update"
                | "Channel"
                | "InvocationParameter"
                | "ReturnResponse"
                | "ElevationRequirement"
                | "RepairBehavior"
                | "InstallerIdentifier"
                | "ProductId"
                | "StoreProductId"
                | "Agreement"
                | "AgreementLabel"
        )
}

fn merge_documents(id: &str, documents: Vec<ManifestDocument>) -> Result<PackageManifest> {
    let mut singleton: Option<Value> = None;
    let mut version: Option<Value> = None;
    let mut default_locale: Option<Value> = None;
    let mut locales: Vec<(String, Value)> = Vec::new();
    let mut installer: Option<Value> = None;
    let mut seen_locale = BTreeSet::new();
    let mut manifest_version: Option<String> = None;
    for document in documents {
        if !document.id.eq_ignore_ascii_case(id) {
            return Err(PublisherError::Invalid(format!(
                "inconsistent PackageIdentifier {} in {}",
                document.id,
                document.path.display()
            )));
        }
        let document_version = document
            .document
            .as_mapping()
            .and_then(|mapping| optional_string(mapping, "ManifestVersion"));
        match (&manifest_version, document_version) {
            (Some(expected), Some(actual)) if expected != &actual => {
                return Err(PublisherError::Invalid(format!(
                    "inconsistent ManifestVersion {actual} in {} (expected {expected}) for {id} {}",
                    document.path.display(),
                    document.version
                )));
            }
            (None, actual) => manifest_version = actual,
            _ => {}
        }
        match document.kind.as_str() {
            "singleton" => replace_once(&mut singleton, document.document, "singleton manifest")?,
            "version" => replace_once(&mut version, document.document, "version manifest")?,
            "installer" => replace_once(&mut installer, document.document, "installer manifest")?,
            "defaultlocale" => replace_once(&mut default_locale, document.document, "default-locale manifest")?,
            "locale" => {
                let locale = document.locale.ok_or_else(|| {
                    PublisherError::Invalid(format!(
                        "locale manifest lacks PackageLocale: {}",
                        document.path.display()
                    ))
                })?;
                if !seen_locale.insert(locale.to_ascii_lowercase()) {
                    return Err(PublisherError::Invalid(format!("duplicate locale {locale} for {id}")));
                }
                locales.push((locale, document.document));
            }
            _ => return Err(PublisherError::Invalid("unsupported manifest type".to_owned())),
        }
    }
    if let Some(singleton) = singleton {
        if version.is_some() || default_locale.is_some() || installer.is_some() || !locales.is_empty() {
            return Err(PublisherError::Invalid(format!(
                "singleton and multi-file manifests are mixed for {id}"
            )));
        }
        let mapping = as_mapping(&singleton)?;
        let locale = required_string(mapping, "PackageLocale", Path::new("<singleton>"))?;
        validate_locale(&locale)?;
        if map_get(mapping, "Installers")
            .and_then(Value::as_sequence)
            .is_none_or(Vec::is_empty)
        {
            return Err(PublisherError::Invalid(format!("no installers found for {id}")));
        }
        required_string(mapping, "Publisher", Path::new("<singleton>"))?;
        return Ok(PackageManifest {
            id: required_string(mapping, "PackageIdentifier", Path::new("<singleton>"))?,
            name: required_string(mapping, "PackageName", Path::new("<singleton>"))?,
            version: required_string(mapping, "PackageVersion", Path::new("<singleton>"))?,
            moniker: optional_string(mapping, "Moniker"),
            locale_docs: vec![LocaleDocument {
                locale,
                document: canonicalize_value(singleton),
            }],
        });
    }
    let version = version.ok_or_else(|| PublisherError::Invalid(format!("missing version manifest for {id}")))?;
    let version_map = as_mapping(&version)?.clone();
    let default_locale =
        default_locale.ok_or_else(|| PublisherError::Invalid(format!("missing defaultLocale manifest for {id}")))?;
    let default_map = as_mapping(&default_locale)?.clone();
    let version_id = required_string(&version_map, "PackageIdentifier", Path::new("<version>"))?;
    let version_number = required_string(&version_map, "PackageVersion", Path::new("<version>"))?;
    if !version_id.eq_ignore_ascii_case(id) {
        return Err(PublisherError::Invalid(format!(
            "inconsistent PackageIdentifier in {id}"
        )));
    }
    let installer_map = installer.as_ref().map(as_mapping).transpose()?;
    let installer_map = installer_map
        .ok_or_else(|| PublisherError::Invalid(format!("missing installer manifest for {id} {version_number}")))?;
    let doc_id = required_string(installer_map, "PackageIdentifier", Path::new("<installer>"))?;
    let doc_version = required_string(installer_map, "PackageVersion", Path::new("<installer>"))?;
    if !doc_id.eq_ignore_ascii_case(id) || doc_version != version_number {
        return Err(PublisherError::Invalid(format!(
            "inconsistent installer manifest for {id} {version_number}"
        )));
    }
    let installer_entries = map_get(installer_map, "Installers")
        .and_then(Value::as_sequence)
        .cloned()
        .unwrap_or_default();
    if installer_entries.is_empty() {
        return Err(PublisherError::Invalid(format!(
            "no installers found for {id} {version_number}"
        )));
    }
    let default_locale_name = required_string(&default_map, "PackageLocale", Path::new("<defaultLocale>"))?;
    validate_locale(&default_locale_name)?;
    let has_default_locale = locales
        .iter()
        .any(|(locale, _)| locale.eq_ignore_ascii_case(&default_locale_name));
    if has_default_locale {
        return Err(PublisherError::Invalid(format!(
            "duplicate default locale {default_locale_name} for {id}"
        )));
    }
    let declared_default = required_string(&version_map, "DefaultLocale", Path::new("<version>"))?;
    if !declared_default.eq_ignore_ascii_case(&default_locale_name) {
        return Err(PublisherError::Invalid(format!(
            "DefaultLocale {declared_default} does not match {default_locale_name} for {id}"
        )));
    }
    locales.sort_by(|left, right| compare_utf16(&left.0, &right.0));
    let mut localizations = Vec::with_capacity(locales.len());
    for (locale, locale_value) in locales {
        validate_locale(&locale)?;
        let mut locale_map = as_mapping(&locale_value)?.clone();
        for key in ["ManifestType", "ManifestVersion", "PackageIdentifier", "PackageVersion"] {
            locale_map.remove(Value::String(key.to_owned()));
        }
        localizations.push(Value::Mapping(locale_map));
    }
    let mut merged = version_map.clone();
    merge_yaml_mapping(&mut merged, installer_map);
    merge_yaml_mapping(&mut merged, &default_map);
    merged.insert(
        Value::String("Installers".to_owned()),
        Value::Sequence(installer_entries),
    );
    if !localizations.is_empty() {
        merged.insert(Value::String("Localization".to_owned()), Value::Sequence(localizations));
    }
    set_string(&mut merged, "ManifestType", "singleton");
    required_string(&merged, "Publisher", Path::new("<defaultLocale>"))?;
    let locale_docs = vec![LocaleDocument {
        locale: default_locale_name,
        document: canonicalize_value(Value::Mapping(merged)),
    }];
    let name = required_string(&default_map, "PackageName", Path::new("<defaultLocale>"))?;
    let moniker = optional_string(&default_map, "Moniker").or_else(|| optional_string(&version_map, "Moniker"));
    Ok(PackageManifest {
        id: version_id,
        name,
        version: version_number,
        moniker,
        locale_docs,
    })
}

fn serialize_merged(document: &Value) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(&CanonicalYaml(document))?;
    bytes.push(b'\n');
    Ok(bytes)
}

type CatalogFields = (
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Option<String>,
    Option<String>,
);

fn catalog_fields_all(packages: &[PackageManifest]) -> Result<CatalogFields> {
    let mut tags = BTreeSet::new();
    let mut commands = BTreeSet::new();
    let mut pfns = BTreeSet::new();
    let mut product_codes = BTreeSet::new();
    let mut upgrade_codes = BTreeSet::new();
    let mut normalized_names = BTreeSet::new();
    let mut normalized_publishers = BTreeSet::new();
    for document in packages.iter().flat_map(|package| &package.locale_docs) {
        let map = as_mapping(&document.document)?;
        extend_strings(&mut tags, map, "Tags");
        let mut scopes = vec![map];
        for key in ["Localization", "Installers"] {
            if let Some(values) = map_get(map, key).and_then(Value::as_sequence) {
                scopes.extend(values.iter().filter_map(Value::as_mapping));
            }
        }
        for nested in scopes {
            extend_strings(&mut tags, nested, "Tags");
            if let Some(value) = optional_string(nested, "PackageName") {
                let normalized = pinget_core::normalize_catalog_name(&value);
                if !normalized.name.is_empty() {
                    normalized_names.insert(normalized.name);
                }
            }
            if let Some(value) = optional_string(nested, "Publisher") {
                let normalized = pinget_core::normalize_catalog_publisher(&value);
                if !normalized.is_empty() {
                    normalized_publishers.insert(normalized);
                }
            }
        }
        // System reference strings come from each installer after WinGet's root-default
        // inheritance, never from the root scope itself (Manifest::GetSystemReferenceStrings).
        for installer in effective_installers(map) {
            pfns.extend(installer.package_family_name);
            product_codes.extend(installer.product_code);
            extend_strings(&mut upgrade_codes, installer.installer, "UpgradeCode");
            // Root `Commands` are a default that an installer's own `Commands` replace
            // (Manifest::GetAggregatedCommands over the populated installers).
            let command_scope = if map_get(installer.installer, "Commands").is_some() {
                installer.installer
            } else {
                map
            };
            extend_strings(&mut commands, command_scope, "Commands");
            for entry in installer.entries {
                if let Some(value) = optional_string(entry, "DisplayName") {
                    let normalized = pinget_core::normalize_catalog_name(&value);
                    // WinGet also indexes ARP display names with their architecture
                    // (Interface_1_2 GetNormalizedNames, NormalizationField::Architecture).
                    if let Some(architecture) = winget_architecture_name(&normalized.architecture) {
                        normalized_names.insert(format!("{}({architecture})", normalized.name));
                    }
                    if !normalized.name.is_empty() {
                        normalized_names.insert(normalized.name);
                    }
                }
                if let Some(value) = optional_string(entry, "Publisher") {
                    let normalized = pinget_core::normalize_catalog_publisher(&value);
                    if !normalized.is_empty() {
                        normalized_publishers.insert(normalized);
                    }
                }
                extend_strings(&mut product_codes, entry, "ProductCode");
                extend_strings(&mut upgrade_codes, entry, "UpgradeCode");
            }
        }
    }
    let (min, max) = arp_version_range(packages)?.unzip();
    Ok((
        canonical_terms(tags),
        canonical_terms(commands),
        // WinGet stores these correlation values case-folded and folds exact lookups the same way.
        canonical_terms(fold_case_terms(pfns)),
        canonical_terms(fold_case_terms(product_codes)),
        canonical_terms(fold_case_terms(upgrade_codes)),
        canonical_terms(normalized_names),
        canonical_terms(normalized_publishers),
        min,
        max,
    ))
}

/// An installer after WinGet's root-default inheritance (`ManifestYamlPopulator::PopulateManifestInternal`).
struct EffectiveInstaller<'a> {
    installer: &'a Mapping,
    /// `EffectiveInstallerType`: the nested type for zip installers, lowercase, `appx` as `msix`.
    installer_type: String,
    package_family_name: Option<String>,
    product_code: Option<String>,
    entries: Vec<&'a Mapping>,
}

/// WinGet `ConvertToInstallerTypeEnum` spelling: case-insensitive, `appx` is `msix`.
fn installer_type_name(value: Option<String>) -> String {
    let value = value.unwrap_or_default().to_ascii_lowercase();
    if value == "appx" { "msix".to_owned() } else { value }
}

/// `DoesInstallerTypeWriteAppsAndFeaturesEntry`, which equals `DoesInstallerTypeUseProductCode`.
fn installer_type_writes_arp_entry(installer_type: &str) -> bool {
    matches!(
        installer_type,
        "exe" | "inno" | "msi" | "nullsoft" | "wix" | "burn" | "portable"
    )
}

/// `DoesInstallerTypeUsePackageFamilyName`.
fn installer_type_uses_package_family_name(installer_type: &str) -> bool {
    matches!(installer_type, "msix" | "msstore")
}

/// `DoesInstallerTypeSupportArpVersionRange`.
fn installer_type_supports_arp_version_range(installer_type: &str) -> bool {
    matches!(
        installer_type,
        "exe" | "inno" | "msi" | "nullsoft" | "wix" | "burn" | "msix"
    )
}

fn non_empty_string(mapping: &Mapping, key: &str) -> Option<String> {
    optional_string(mapping, key).filter(|value| !value.is_empty())
}

fn arp_entries(mapping: &Mapping) -> Vec<&Mapping> {
    map_get(mapping, "AppsAndFeaturesEntries")
        .and_then(Value::as_sequence)
        .map(|entries| entries.iter().filter_map(Value::as_mapping).collect())
        .unwrap_or_default()
}

/// Applies WinGet's root defaults to every installer: root `AppsAndFeaturesEntries`,
/// `PackageFamilyName` and `ProductCode` are copied only into installers that lack them and
/// whose effective type uses them.
fn effective_installers(root: &Mapping) -> Vec<EffectiveInstaller<'_>> {
    let root_entries = arp_entries(root);
    let Some(installers) = map_get(root, "Installers").and_then(Value::as_sequence) else {
        return Vec::new();
    };
    installers
        .iter()
        .filter_map(Value::as_mapping)
        .map(|installer| {
            let base = installer_type_name(
                optional_string(installer, "InstallerType").or_else(|| optional_string(root, "InstallerType")),
            );
            let installer_type = if base == "zip" {
                installer_type_name(
                    optional_string(installer, "NestedInstallerType")
                        .or_else(|| optional_string(root, "NestedInstallerType")),
                )
            } else {
                base
            };
            let mut entries = arp_entries(installer);
            if entries.is_empty() && installer_type_writes_arp_entry(&installer_type) {
                entries.clone_from(&root_entries);
            }
            let entry_uses_package_family_name = entries.iter().any(|entry| {
                installer_type_uses_package_family_name(&installer_type_name(optional_string(entry, "InstallerType")))
            });
            let package_family_name = non_empty_string(installer, "PackageFamilyName").or_else(|| {
                (installer_type_uses_package_family_name(&installer_type) || entry_uses_package_family_name)
                    .then(|| non_empty_string(root, "PackageFamilyName"))
                    .flatten()
            });
            let product_code = non_empty_string(installer, "ProductCode").or_else(|| {
                installer_type_writes_arp_entry(&installer_type)
                    .then(|| non_empty_string(root, "ProductCode"))
                    .flatten()
            });
            EffectiveInstaller {
                installer,
                installer_type,
                package_family_name,
                product_code,
                entries,
            }
        })
        .collect()
}

/// `Manifest::GetArpVersionRange` over the given manifests: `DisplayVersion` of the effective
/// ARP entries of installers whose effective type supports ARP version ranges.
fn arp_version_range(packages: &[PackageManifest]) -> Result<Option<(String, String)>> {
    let mut versions = Vec::new();
    for document in packages.iter().flat_map(|package| &package.locale_docs) {
        for installer in effective_installers(as_mapping(&document.document)?) {
            if installer_type_supports_arp_version_range(&installer.installer_type) {
                versions.extend(
                    installer
                        .entries
                        .iter()
                        .filter_map(|entry| optional_string(entry, "DisplayVersion"))
                        .map(|value| winget_trim(&value).to_owned())
                        .filter(|value| !value.trim().is_empty()),
                );
            }
        }
    }
    // Ties between equal versions keep the ordinal-first spelling, like the .NET publisher.
    versions.sort_by(|left, right| compare_winget_versions(left, right).then_with(|| compare_utf16(left, right)));
    Ok(versions.first().cloned().zip(versions.last().cloned()))
}

/// Rejects packages whose versions declare overlapping ARP version ranges, which WinGet's index
/// refuses with `APPINSTALLER_CLI_ERROR_ARP_VERSION_VALIDATION_FAILED` (`Interface_1_5.cpp`).
fn reject_overlapping_arp_ranges(id: &str, versions: &[PackageManifest]) -> Result<()> {
    let mut ranges = Vec::new();
    for package in versions {
        if let Some((min, max)) = arp_version_range(std::slice::from_ref(package))? {
            ranges.push((&package.version, min, max));
        }
    }
    for (index, (version, min, max)) in ranges.iter().enumerate() {
        for (other_version, other_min, other_max) in &ranges[index + 1..] {
            if compare_winget_versions(min, other_max).is_le() && compare_winget_versions(max, other_min).is_ge() {
                return Err(PublisherError::Invalid(format!(
                    "ARP version ranges overlap for {id}: {version} [{min}, {max}] and {other_version} [{other_min}, {other_max}]"
                )));
            }
        }
    }
    Ok(())
}

/// Case-folds like .NET `StringComparer.OrdinalIgnoreCase`: each character's simple uppercase
/// mapping (characters without a single-character uppercase form are kept).
fn ordinal_ignore_case_fold(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            let mut upper = character.to_uppercase();
            match (upper.next(), upper.next()) {
                (Some(single), None) => single,
                _ => character,
            }
        })
        .collect()
}

/// Sort and lookup key matching .NET `OrdinalIgnoreCase` ordering (UTF-16 code units).
fn ordinal_ignore_case_key(value: &str) -> Vec<u16> {
    ordinal_ignore_case_fold(value).encode_utf16().collect()
}

fn fold_case_terms(terms: BTreeSet<String>) -> BTreeSet<String> {
    terms.into_iter().map(|term| term.to_ascii_lowercase()).collect()
}

fn canonical_terms(terms: BTreeSet<String>) -> Vec<String> {
    let mut unique: BTreeMap<String, String> = BTreeMap::new();
    for term in terms.into_iter().filter(|term| !term.trim().is_empty()) {
        let key = term.to_ascii_lowercase();
        let current = unique.entry(key).or_insert_with(|| term.clone());
        if compare_utf16(&term, current).is_lt() {
            *current = term;
        }
    }
    let mut terms: Vec<_> = unique.into_values().collect();
    terms.sort_by(|left, right| compare_utf16(left, right));
    terms
}

fn insert_terms(
    connection: &Connection,
    table: &str,
    value_column: &str,
    map_table: &str,
    map_column: &str,
    package_row: i64,
    terms: &[String],
) -> Result<()> {
    for term in terms {
        let query = format!(
            "SELECT rowid,{value_column} FROM {table} WHERE {value_column}=?1 COLLATE NOCASE ORDER BY rowid LIMIT 1"
        );
        let existing: Option<(i64, String)> = connection
            .query_row(&query, [term], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let value_row = if let Some((value_row, spelling)) = existing {
            if compare_utf16(term, &spelling).is_lt() {
                connection.execute(
                    &format!("UPDATE {table} SET {value_column}=?1 WHERE rowid=?2"),
                    params![term, value_row],
                )?;
            }
            value_row
        } else {
            connection.execute(&format!("INSERT INTO {table}({value_column}) VALUES(?1)"), [term])?;
            connection.last_insert_rowid()
        };
        let map_sql = format!("INSERT OR IGNORE INTO {map_table}({map_column},package) VALUES(?1,?2)");
        connection.execute(&map_sql, params![value_row, package_row])?;
    }
    Ok(())
}

fn insert_correlations(
    connection: &Connection,
    table: &str,
    value_column: &str,
    package_row: i64,
    values: &[String],
) -> Result<()> {
    let sql = format!("INSERT OR IGNORE INTO {table}({value_column},package) VALUES(?1,?2)");
    for value in values {
        connection.execute(&sql, params![value, package_row])?;
    }
    Ok(())
}

fn snapshot_metadata(
    staging: &Path,
    inventory: &Inventory,
    build_id: &str,
    profile: PublisherProfile,
) -> Result<SnapshotMetadata> {
    let artifacts = hash_tree(&staging.join("feed"))?;
    let index_path = staging.join("Public").join("index.db");
    let index_hash = sha256_hex(&fs::read(&index_path)?);
    let db = Connection::open_with_flags(index_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let package_count: i64 = db.query_row("SELECT COUNT(*) FROM packages", [], |row| row.get(0))?;
    let manifest_count = artifacts.keys().filter(|path| path.starts_with("manifests/")).count();
    Ok(SnapshotMetadata {
        schema_version: 1,
        artifact_format_version: PUBLISHER_FORMAT_VERSION,
        build_id: build_id.to_owned(),
        profile,
        created_utc: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        manifest_count,
        package_count: usize::try_from(package_count)
            .map_err(|_| PublisherError::Invalid("negative package count in generated index".to_owned()))?,
        index_hash,
        inventory: inventory.files.clone(),
        artifacts,
    })
}

fn verify_snapshot_path(snapshot: &Path) -> Result<()> {
    reject_reparse_components(snapshot)?;
    require_directory(snapshot)?;
    let snapshot_file = snapshot.join("snapshot.json");
    require_regular_file(&snapshot_file)?;
    let metadata: SnapshotMetadata = serde_json::from_slice(&fs::read(snapshot_file)?)?;
    validate_format_version(metadata.artifact_format_version, "snapshot")?;
    if metadata.schema_version != 1
        || metadata.build_id != snapshot.file_name().and_then(|v| v.to_str()).unwrap_or_default()
    {
        return Err(PublisherError::Invalid(
            "snapshot identity or schema version is invalid".to_owned(),
        ));
    }
    validate_build_id(&metadata.build_id)?;
    if build_identifier(&Inventory {
        files: metadata.inventory.clone(),
        manifests: Vec::new(),
    })? != metadata.build_id
        || metadata.inventory.values().any(|hash| !is_lower_hex_hash(hash))
    {
        return Err(PublisherError::Invalid(
            "snapshot input inventory does not match its build identifier".to_owned(),
        ));
    }
    let feed = snapshot.join("feed");
    require_directory(&feed)?;
    for (relative, expected_hash) in &metadata.artifacts {
        let path = safe_join(&feed, relative)?;
        let metadata = fs::symlink_metadata(&path)?;
        if is_reparse_point(&metadata) || !metadata.is_file() {
            return Err(PublisherError::Invalid(format!(
                "snapshot contains an unsafe path: {relative}"
            )));
        }
        let bytes = fs::read(&path)?;
        let found = sha256_hex(&bytes);
        if &found != expected_hash {
            return Err(PublisherError::Invalid(format!(
                "snapshot file hash mismatch: {relative}"
            )));
        }
    }
    let found_files = hash_tree(&feed)?;
    if found_files != metadata.artifacts {
        return Err(PublisherError::Invalid(
            "snapshot contains missing or untracked files".to_owned(),
        ));
    }
    if metadata.artifacts.values().any(|hash| !is_lower_hex_hash(hash)) {
        return Err(PublisherError::Invalid(
            "snapshot artifact inventory contains an invalid hash".to_owned(),
        ));
    }
    let manifest_count = metadata
        .artifacts
        .keys()
        .filter(|path| path.starts_with("manifests/"))
        .count();
    if manifest_count != metadata.manifest_count {
        return Err(PublisherError::Invalid(
            "snapshot manifest count does not match its artifact inventory".to_owned(),
        ));
    }
    let index = snapshot.join("Public").join("index.db");
    let public = index
        .parent()
        .ok_or_else(|| PublisherError::Invalid("snapshot index path has no parent".to_owned()))?;
    require_directory(public)?;
    require_regular_file(&index)?;
    if !is_lower_hex_hash(&metadata.index_hash) || sha256_hex(&fs::read(&index)?) != metadata.index_hash {
        return Err(PublisherError::Invalid(
            "snapshot v2 index hash does not match snapshot metadata".to_owned(),
        ));
    }
    let db = Connection::open_with_flags(index, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let integrity: String = db.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        return Err(PublisherError::Invalid(format!(
            "SQLite integrity check failed: {integrity}"
        )));
    }
    let (major, minor): (String, String) = db.query_row(
        "SELECT (SELECT value FROM metadata WHERE name='majorVersion'), (SELECT value FROM metadata WHERE name='minorVersion')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if major != "2" || minor != "0" {
        return Err(PublisherError::Invalid(format!(
            "snapshot index has unsupported schema version {major}.{minor}"
        )));
    }
    let package_count: i64 = db.query_row("SELECT COUNT(*) FROM packages", [], |row| row.get(0))?;
    if usize::try_from(package_count).ok() != Some(metadata.package_count) {
        return Err(PublisherError::Invalid(
            "snapshot package count does not match its index".to_owned(),
        ));
    }
    let mut statement = db.prepare("SELECT id,hash FROM packages")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let hash: Vec<u8> = row.get(1)?;
        if hash.len() != 32 {
            return Err(PublisherError::Invalid(format!(
                "package {id} has an invalid sidecar hash length"
            )));
        }
        let hash_hex = hash.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        let relative = format!("packages/{id}/{}/versionData.mszyml", &hash_hex[..8]);
        let sidecar = safe_join(&feed, &relative)?;
        let bytes = fs::read(sidecar).map_err(|error| {
            PublisherError::Invalid(format!("package {id} version-data sidecar is missing: {error}"))
        })?;
        if sha256_hex(&bytes) != hash_hex {
            return Err(PublisherError::Invalid(format!(
                "package {id} version-data hash mismatch"
            )));
        }
        let version_data = decompress_mszip(&bytes)?;
        let value: Value = serde_yaml::from_slice(&version_data)?;
        let version_data_map = value
            .as_mapping()
            .ok_or_else(|| PublisherError::Invalid(format!("package {id} version data is not a mapping")))?;
        if required_string(version_data_map, "sV", Path::new("<versionData>"))? != "1.0" {
            return Err(PublisherError::Invalid(format!(
                "package {id} has an unsupported version-data schema"
            )));
        }
        let versions = map_get(version_data_map, "vD")
            .and_then(Value::as_sequence)
            .ok_or_else(|| PublisherError::Invalid(format!("package {id} version data has no vD entries")))?;
        let mut seen_versions = Vec::new();
        for entry in versions {
            let map = entry
                .as_mapping()
                .ok_or_else(|| PublisherError::Invalid(format!("invalid version entry for {id}")))?;
            let version = required_string(map, "v", Path::new("<versionData>"))?;
            if seen_versions
                .iter()
                .any(|previous: &String| compare_winget_versions(previous, &version).is_eq())
            {
                return Err(PublisherError::Invalid(format!(
                    "duplicate version {version} in version data for {id}"
                )));
            }
            seen_versions.push(version.clone());
            let path = required_string(map, "rP", Path::new("<versionData>"))?;
            let expected = required_string(map, "s256H", Path::new("<versionData>"))?;
            if !is_lower_hex_hash(&expected) {
                return Err(PublisherError::Invalid(format!(
                    "package {id} version data contains an invalid manifest hash"
                )));
            }
            let manifest = safe_join(&feed, &path)?;
            let manifest_bytes = fs::read(manifest)?;
            if sha256_hex(&manifest_bytes) != expected {
                return Err(PublisherError::Invalid(format!(
                    "package {id} manifest hash mismatch: {path}"
                )));
            }
            let value: Value = serde_yaml::from_slice(&manifest_bytes)?;
            let manifest_map = as_mapping(&value)?;
            if required_string(manifest_map, "PackageIdentifier", Path::new("<merged manifest>"))? != id
                || required_string(manifest_map, "PackageVersion", Path::new("<merged manifest>"))? != version
            {
                return Err(PublisherError::Invalid(format!(
                    "version-data manifest identity mismatch for {id} {version}"
                )));
            }
        }
    }
    Ok(())
}

/// Builds the report for a verified snapshot; `changes` is `(changed_files, removed_files)`.
fn report_from_snapshot(snapshot: &Path, build_id: &str, changes: (usize, usize)) -> Result<BuildReport> {
    let metadata: SnapshotMetadata = serde_json::from_slice(&fs::read(snapshot.join("snapshot.json"))?)?;
    Ok(BuildReport {
        build_id: build_id.to_owned(),
        snapshot_directory: display_path(snapshot),
        changed_files: changes.0,
        removed_files: changes.1,
        packages: metadata.package_count,
        manifests: metadata.manifest_count,
        files: metadata.artifacts.len() + 1,
    })
}

fn json_count(value: &serde_json::Value, property: &str) -> Result<usize> {
    let count = value[property]
        .as_u64()
        .ok_or_else(|| PublisherError::Invalid(format!("publisher summary is missing {property}")))?;
    usize::try_from(count).map_err(|_| PublisherError::Invalid(format!("publisher summary {property} is too large")))
}

fn record_build(state: &Path, build_id: &str, snapshot: &SnapshotMetadata) -> Result<()> {
    let mut connection = open_state(state, true)?;
    let transaction = connection.transaction()?;
    let summary = serde_json::json!({
        "manifestCount": snapshot.manifest_count,
        "packageCount": snapshot.package_count,
        "profile": snapshot.profile.as_str(),
        "createdUtc": snapshot.created_utc,
        "snapshot": format!("builds/{build_id}"),
    });
    transaction.execute(
        "INSERT OR REPLACE INTO builds(id,inventory,summary) VALUES(?1,?2,?3)",
        params![
            build_id,
            canonical_inventory_json(&snapshot.inventory)?,
            serde_json::to_string(&summary)?
        ],
    )?;
    transaction.execute(
        "INSERT INTO metadata(name,value) VALUES('lastBuildId',?1) ON CONFLICT(name) DO UPDATE SET value=excluded.value",
        [build_id],
    )?;
    transaction.commit()?;
    Ok(())
}

fn open_state(state: &Path, create: bool) -> Result<Connection> {
    let path = state.join("publisher.db");
    let existed = path.exists();
    match fs::symlink_metadata(&path) {
        Ok(_) => require_regular_file(&path)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    if !create && !path.is_file() {
        return Err(PublisherError::Invalid(format!(
            "publisher state does not exist: {}",
            path.display()
        )));
    }
    if create && !existed {
        drop(OpenOptions::new().write(true).create_new(true).open(&path)?);
    } else if create {
        // Validate existing files through a read-only connection before opening a writer.
        drop(open_state(state, false)?);
    }
    let connection = if create {
        Connection::open(&path)?
    } else {
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?
    };
    if create && !existed {
        connection.execute_batch(STATE_SCHEMA)?;
        connection.execute(
            "INSERT OR IGNORE INTO metadata(name,value) VALUES('schemaVersion','1')",
            [],
        )?;
        connection.execute(
            "INSERT INTO metadata(name,value) VALUES('artifactFormatVersion',?1)",
            [PUBLISHER_FORMAT_VERSION.to_string()],
        )?;
    }
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version != 1 {
        return Err(PublisherError::Invalid(format!(
            "unsupported publisher state schema version: {version}"
        )));
    }
    let schema_version: Option<String> = connection
        .query_row("SELECT value FROM metadata WHERE name='schemaVersion'", [], |row| {
            row.get(0)
        })
        .optional()?;
    if schema_version.as_deref() != Some("1") {
        return Err(PublisherError::Invalid(format!(
            "unsupported or missing publisher state schemaVersion: {}",
            schema_version.as_deref().unwrap_or("<missing>")
        )));
    }
    let format_version: Option<String> = connection
        .query_row(
            "SELECT value FROM metadata WHERE name='artifactFormatVersion'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let format_version = format_version
        .as_deref()
        .unwrap_or("1")
        .parse::<u32>()
        .map_err(|_| PublisherError::Invalid("publisher state artifactFormatVersion is invalid".to_owned()))?;
    validate_format_version(format_version, "publisher state")?;
    let tables: Vec<String> = {
        let mut statement = connection
            .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")?;
        statement
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?
    };
    if tables != ["builds", "metadata"] {
        return Err(PublisherError::Invalid(
            "publisher state has an unexpected schema".to_owned(),
        ));
    }
    connection.prepare("SELECT name,value FROM metadata LIMIT 0")?;
    connection.prepare("SELECT id,inventory,summary FROM builds LIMIT 0")?;
    Ok(connection)
}

fn validate_recorded_snapshot(connection: &Connection, snapshot: &SnapshotMetadata) -> Result<()> {
    validate_format_version(snapshot.artifact_format_version, "snapshot")?;
    let record: Option<(String, String)> = connection
        .query_row(
            "SELECT inventory,summary FROM builds WHERE id=?1",
            [&snapshot.build_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (inventory, summary) = record.ok_or_else(|| {
        PublisherError::Invalid(format!(
            "snapshot {} is not recorded in publisher state",
            snapshot.build_id
        ))
    })?;
    let inventory: BTreeMap<String, String> = serde_json::from_str(&inventory)?;
    let summary: serde_json::Value = serde_json::from_str(&summary)?;
    if inventory != snapshot.inventory
        || summary["profile"].as_str().unwrap_or("windows") != snapshot.profile.as_str()
        || json_count(&summary, "manifestCount")? != snapshot.manifest_count
        || json_count(&summary, "packageCount")? != snapshot.package_count
        || summary["createdUtc"].as_str() != Some(snapshot.created_utc.as_str())
    {
        return Err(PublisherError::Invalid(
            "snapshot metadata does not match its recorded build".to_owned(),
        ));
    }
    Ok(())
}

fn validate_format_version(version: u32, subject: &str) -> Result<()> {
    if version != PUBLISHER_FORMAT_VERSION {
        return Err(PublisherError::Invalid(format!(
            "{subject} uses unsupported artifact format version {}; use a new --state directory; existing state and snapshots are preserved",
            if version == 0 { 1 } else { version }
        )));
    }
    Ok(())
}

fn remove_owned_staging(path: &Path) -> Result<()> {
    reject_reparse_components(path)?;
    require_directory(path)?;
    let mut files = Vec::new();
    gather_files(path, path, &mut files)?;
    fs::remove_dir_all(path)?;
    Ok(())
}

/// Removes temporaries an interrupted publish (Rust or .NET) left in an owned destination, so
/// they do not fail the untracked-file verification of the next publish. Must run under the
/// destination writer lock. Paths tracked by the ownership marker are never treated as temporary.
fn remove_stale_publication_temporaries(destination: &Path, tracked: &BTreeMap<String, String>) -> Result<()> {
    let mut pending = vec![destination.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let mut entries = fs::read_dir(&directory)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if is_reparse_point(&metadata) {
                return Err(PublisherError::Invalid(format!(
                    "symlink or reparse point is not allowed: {}",
                    path.display()
                )));
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let at_root = directory == destination;
            if metadata.is_dir() {
                if at_root && is_rust_publish_staging_name(&name) {
                    remove_owned_staging(&path)?;
                } else {
                    pending.push(path);
                }
                continue;
            }
            let relative = path
                .strip_prefix(destination)
                .map_err(|_| PublisherError::Invalid("published path escaped destination".to_owned()))?
                .to_string_lossy()
                .replace('\\', "/");
            if is_publication_temporary_name(&name, at_root) && !tracked.contains_key(&relative) {
                fs::remove_file(&path)?;
            }
        }
    }
    Ok(())
}

/// Temporary files written by the Rust or .NET publisher while publishing.
fn is_publication_temporary_name(name: &str, at_root: bool) -> bool {
    let rust_temporary = at_root
        && (name == ".pinget-publisher.json.new"
            || (name.starts_with(".pinget-msix-") && name.ends_with(".new"))
            || (name.starts_with(".source2.") && name.ends_with(".new") && name.len() > ".source2..new".len()));
    rust_temporary || is_dotnet_atomic_temporary_name(name)
}

/// Allows publishing into a destination without an ownership marker only when it is empty or
/// holds nothing but what an interrupted first publication of this snapshot left behind:
/// publisher temporaries, Rust staging directories and fully copied artifacts of the snapshot.
fn ensure_adoptable_unowned_destination(
    destination: &Path,
    snapshot: &BTreeMap<String, String>,
    allow_uncommitted_marker: bool,
) -> Result<()> {
    let mut pending = vec![destination.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if is_reparse_point(&metadata) {
                return Err(PublisherError::Invalid(format!(
                    "symlink or reparse point is not allowed: {}",
                    path.display()
                )));
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let at_root = directory == destination;
            if metadata.is_dir() {
                if !(at_root && is_rust_publish_staging_name(&name)) {
                    pending.push(path);
                }
                continue;
            }
            let relative = path
                .strip_prefix(destination)
                .map_err(|_| PublisherError::Invalid("published path escaped destination".to_owned()))?
                .to_string_lossy()
                .replace('\\', "/");
            let adoptable = (allow_uncommitted_marker && at_root && name == ".pinget-publisher.json")
                || is_publication_temporary_name(&name, at_root)
                || match snapshot.get(&relative) {
                    Some(expected) => sha256_hex(&fs::read(&path)?) == *expected,
                    None => false,
                };
            if !adoptable {
                return Err(PublisherError::Invalid(format!(
                    "refusing to publish into non-empty unowned destination: {}",
                    destination.display()
                )));
            }
        }
    }
    Ok(())
}

/// Refuses snapshot paths that differ only by casing from a path already in the destination
/// (for example after a PackageIdentifier casing change): on case-insensitive file systems the
/// files would land under the old spelling while the index references the new one.
fn reject_case_variant_paths(
    destination: &Path,
    prior: Option<&OwnerMarker>,
    snapshot: &BTreeMap<String, String>,
) -> Result<()> {
    fn prefixes(path: &str) -> impl Iterator<Item = &str> {
        path.match_indices('/')
            .map(|(index, _)| &path[..index])
            .chain(std::iter::once(path))
    }
    let mut existing = BTreeMap::new();
    let mut known = destination_entry_paths(destination)?;
    known.extend(prior.into_iter().flat_map(|owner| owner.artifacts.keys().cloned()));
    for path in &known {
        for prefix in prefixes(path) {
            existing
                .entry(ordinal_ignore_case_fold(prefix))
                .or_insert_with(|| prefix.to_owned());
        }
    }
    for path in snapshot.keys() {
        for prefix in prefixes(path) {
            if let Some(spelling) = existing.get(&ordinal_ignore_case_fold(prefix))
                && spelling != prefix
            {
                return Err(PublisherError::Invalid(format!(
                    "publication path '{prefix}' differs only by casing from the published path '{spelling}'; keep the previous casing or publish to a new destination"
                )));
            }
        }
    }
    Ok(())
}

/// Relative paths of every file and directory under `root`.
fn destination_entry_paths(root: &Path) -> Result<Vec<String>> {
    let mut paths = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            let metadata = fs::symlink_metadata(&path)?;
            if is_reparse_point(&metadata) {
                return Err(PublisherError::Invalid(format!(
                    "symlink or reparse point is not allowed: {}",
                    path.display()
                )));
            }
            let relative = path
                .strip_prefix(root)
                .map_err(|_| PublisherError::Invalid("published path escaped destination".to_owned()))?
                .to_string_lossy()
                .replace('\\', "/");
            paths.push(relative);
            if metadata.is_dir() {
                pending.push(path);
            }
        }
    }
    Ok(paths)
}

/// `.publish-<build-id>.staging`, created in the destination root by earlier Rust publishers; the
/// package is now staged under the private state.
fn is_rust_publish_staging_name(name: &str) -> bool {
    name.strip_prefix(".publish-")
        .and_then(|rest| rest.strip_suffix(".staging"))
        .is_some_and(is_lower_hex_hash)
}

/// `.pinget-publisher.json.new` (Rust) or `.pinget-publisher.json.<32-hex-guid>.tmp` (.NET): an
/// ownership marker being written.
fn is_marker_temporary_name(name: &str) -> bool {
    name == ".pinget-publisher.json.new"
        || name.strip_prefix(".pinget-publisher.json").is_some_and(|guid_suffix| {
            guid_suffix.len() == ".".len() + 32 + ".tmp".len() && is_dotnet_atomic_temporary_name(name)
        })
}

/// `<file>.<32-hex-guid>.tmp`, created by the .NET publisher's atomic copy and marker writes.
fn is_dotnet_atomic_temporary_name(name: &str) -> bool {
    name.strip_suffix(".tmp")
        .and_then(|rest| rest.rsplit_once('.'))
        .is_some_and(|(stem, guid)| {
            !stem.is_empty()
                && guid.len() == 32
                && guid
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
}

fn acquire_destination_lock(destination: &Path) -> Result<WriterLock> {
    let parent = destination
        .parent()
        .ok_or_else(|| PublisherError::Invalid("destination must not be a volume root".to_owned()))?;
    let name = destination
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| PublisherError::Invalid("destination name must be Unicode".to_owned()))?;
    reject_reparse_components(parent)?;
    fs::create_dir_all(parent)?;
    let lock = parent.join(format!("{name}.pinget-publisher.lock"));
    let result = (|| {
        reject_reparse_components(&lock)?;
        if lock.exists() {
            require_regular_file(&lock)?;
        }
        Ok(WriterLock {
            _file: lock_file(&lock)?,
        })
    })();
    result.map_err(|error: PublisherError| {
        PublisherError::Invalid(format!(
            "destination writer lock unavailable at {}: {error}",
            lock.display()
        ))
    })
}

fn is_published(connection: &Connection, build_id: &str) -> Result<bool> {
    let published: Option<String> = connection
        .query_row(
            "SELECT value FROM metadata WHERE name='lastPublishedBuildId'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(published.as_deref() == Some(build_id))
}

fn acquire_lock(state: &Path) -> Result<WriterLock> {
    let lock_path = state.join(".publisher.lock");
    match fs::symlink_metadata(&lock_path) {
        Ok(_) => require_regular_file(&lock_path)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let file = lock_file(&lock_path)?;
    Ok(WriterLock { _file: file })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OwnerMarker {
    schema_version: u32,
    owner: String,
    package_name: String,
    publisher: String,
    package_version: String,
    #[serde(default)]
    profile: PublisherProfile,
    #[serde(default = "default_package_file_name")]
    package_file_name: String,
    build_id: String,
    index_hash: String,
    unsigned_development: bool,
    published_utc: String,
    artifacts: BTreeMap<String, String>,
    /// Present while the profile-selected root MSIX is being replaced; see [`resolve_pending_commit`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_commit: Option<PendingCommit>,
}

fn default_package_file_name() -> String {
    "source2.msix".to_owned()
}

fn validate_msix_file_name(name: &str) -> Result<()> {
    let stem = name.strip_suffix(".msix").unwrap_or_default();
    if stem.is_empty()
        || stem.len() > 100
        || !stem
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(PublisherError::Invalid(
            "source MSIX file name must be a simple ASCII .msix name".to_owned(),
        ));
    }
    Ok(())
}

/// Commit record written before the package swap: the marker describes the new publication, and
/// `previous` is the marker to restore if the swap did not happen (`None` for a first publication).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingCommit {
    #[serde(default)]
    previous: Option<Box<OwnerMarker>>,
}

#[derive(Default)]
struct PublicationRollback {
    files: Vec<PathBuf>,
    directories: Vec<PathBuf>,
    committed: bool,
}

impl PublicationRollback {
    fn create_directories(&mut self, root: &Path, directory: &Path) -> Result<()> {
        let relative = directory
            .strip_prefix(root)
            .map_err(|_| PublisherError::Invalid("publication directory escaped root".to_owned()))?;
        let mut current = root.to_path_buf();
        for component in relative.components() {
            current.push(component);
            reject_reparse_components(&current)?;
            if !current.exists() {
                fs::create_dir(&current)?;
                self.directories.push(current.clone());
            }
        }
        Ok(())
    }
}

impl Drop for PublicationRollback {
    fn drop(&mut self) {
        if !self.committed {
            for file in self.files.iter().rev() {
                let _ = fs::remove_file(file);
            }
            for directory in self.directories.iter().rev() {
                let _ = fs::remove_dir(directory);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn promote_staged_package(
    snapshot: &Path,
    staged_msix: &Path,
    destination: &Path,
    options: &PublishOptions,
    package_name: &str,
    publisher: &str,
    package_version: &str,
    build_id: &str,
    package_file_name: &str,
    prior: Option<OwnerMarker>,
    after_copy: impl FnOnce(&Path) -> Result<()>,
    mut on_commit_step: impl FnMut(CommitStep, &Path),
) -> Result<PublishReport> {
    let unsigned_development = options.unsigned_development;
    let metadata: SnapshotMetadata = serde_json::from_slice(&fs::read(snapshot.join("snapshot.json"))?)?;
    let previous_marker = prior.clone();
    let mut marker = prior.unwrap_or_else(|| OwnerMarker {
        schema_version: 1,
        owner: "Pinget.Publisher".to_owned(),
        package_name: package_name.to_owned(),
        publisher: publisher.to_owned(),
        package_version: package_version.to_owned(),
        profile: metadata.profile,
        package_file_name: package_file_name.to_owned(),
        build_id: build_id.to_owned(),
        index_hash: metadata.index_hash.clone(),
        unsigned_development,
        published_utc: String::new(),
        artifacts: BTreeMap::new(),
        pending_commit: None,
    });
    if marker.package_file_name != package_file_name {
        return Err(PublisherError::Invalid(
            "publication destination is already owned by a different source package file name".to_owned(),
        ));
    }
    if marker.profile != metadata.profile || package_file_name != metadata.profile.package_file_name() {
        return Err(PublisherError::Invalid(
            "published package profile does not match the immutable snapshot".to_owned(),
        ));
    }
    marker.package_version = package_version.to_owned();
    marker.profile = metadata.profile;
    marker.build_id = build_id.to_owned();
    marker.index_hash = metadata.index_hash.clone();
    marker.unsigned_development = unsigned_development;
    verify_msix_contents(staged_msix, &marker)?;
    let package_hash = sha256_hex(&fs::read(staged_msix)?);
    let mut rollback = PublicationRollback::default();
    for relative in metadata.artifacts.keys() {
        let target = safe_join(destination, relative)?;
        if target.exists() {
            let hash = sha256_hex(&fs::read(&target)?);
            if metadata.artifacts.get(relative) != Some(&hash) {
                return Err(PublisherError::Invalid(format!(
                    "immutable publication path conflicts: {relative}"
                )));
            }
        }
    }
    for relative in metadata.artifacts.keys() {
        let target = safe_join(destination, relative)?;
        if !target.exists() {
            let source = safe_join(&snapshot.join("feed"), relative)?;
            let parent = target
                .parent()
                .ok_or_else(|| PublisherError::Invalid(format!("invalid publication path {relative}")))?;
            rollback.create_directories(destination, parent)?;
            // Copy through a temporary so an interrupted publication never leaves a truncated
            // artifact under its final name; stale temporaries are removed by the next publish.
            let file_name = target
                .file_name()
                .ok_or_else(|| PublisherError::Invalid(format!("invalid publication path {relative}")))?
                .to_string_lossy()
                .into_owned();
            let copy = parent.join(format!("{file_name}.{}.tmp", unique_temporary_suffix()));
            let result = (|| -> Result<()> {
                let mut output = OpenOptions::new().write(true).create_new(true).open(&copy)?;
                let mut input = File::open(&source)?;
                std::io::copy(&mut input, &mut output)?;
                output.sync_all()?;
                drop(output);
                if metadata.artifacts.get(relative) != Some(&sha256_hex(&fs::read(&copy)?)) {
                    return Err(PublisherError::Invalid(format!(
                        "copied publication hash mismatch: {relative}"
                    )));
                }
                fs::rename(&copy, &target)?;
                Ok(())
            })();
            if let Err(error) = result {
                let _ = fs::remove_file(&copy);
                return Err(error);
            }
            rollback.files.push(target.clone());
        }
    }
    after_copy(destination)?;
    let target_msix = destination.join(package_file_name);

    marker.owner = "Pinget.Publisher".to_owned();
    marker.package_name = package_name.to_owned();
    marker.publisher = publisher.to_owned();
    marker.package_version = package_version.to_owned();
    marker.package_file_name = package_file_name.to_owned();
    marker.build_id = build_id.to_owned();
    marker.index_hash = metadata.index_hash;
    marker.unsigned_development = unsigned_development;
    marker.published_utc = Utc::now().to_rfc3339();
    marker.artifacts = published_inventory(destination)?;
    marker.artifacts.insert(package_file_name.to_owned(), package_hash);
    marker.pending_commit = None;
    // Three-step commit: (1) the marker records the new publication plus the marker to restore,
    // (2) the package is staged next to the root MSIX and swapped in, (3) the pending record is
    // dropped. A run interrupted between the steps is completed or rolled back by the next publish
    // (`finalize_pending_commit`); the staged package only exists while the record is pending.
    let pending_marker = OwnerMarker {
        pending_commit: Some(PendingCommit {
            previous: previous_marker.clone().map(Box::new),
        }),
        ..marker.clone()
    };
    replace_owner_marker(destination, &pending_marker)?;
    let swapped = stage_package(staged_msix, destination, build_id, package_file_name).and_then(|staged_package| {
        on_commit_step(CommitStep::BeforePackageSwap, destination);
        atomic_replace(&staged_package, &target_msix).inspect_err(|_| {
            let _ = fs::remove_file(&staged_package);
        })
    });
    if let Err(error) = swapped {
        let _ = match &previous_marker {
            Some(previous) => replace_owner_marker(destination, previous),
            None => fs::remove_file(destination.join(".pinget-publisher.json")).map_err(PublisherError::from),
        };
        return Err(error);
    }
    rollback.committed = true;
    on_commit_step(CommitStep::AfterPackageSwap, destination);
    replace_owner_marker(destination, &marker)?;

    // The marker is the publication commit record. Persist a matching state row.
    let state = options.state.canonicalize()?;
    mark_published(&state, build_id)?;
    let verified = verify_destination_with_tool(
        destination,
        options.psign_tool.as_deref(),
        &options.trusted_ca,
        psign::SignaturePolicy::Published,
        &BTreeMap::new(),
    )?;
    Ok(PublishReport {
        valid: true,
        subject: verified.subject,
        artifact_count: verified.artifact_count,
        build_id: build_id.to_owned(),
        destination: display_path(destination),
        unsigned_development,
        reused: false,
    })
}

fn stage_package(source: &Path, destination: &Path, build_id: &str, package_file_name: &str) -> Result<PathBuf> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| PublisherError::Invalid(format!("system clock is before Unix epoch: {error}")))?
        .as_nanos();
    let staged = destination.join(format!(
        ".pinget-msix-{package_file_name}-{build_id}-{}-{timestamp}.new",
        std::process::id()
    ));
    let mut output = OpenOptions::new().write(true).create_new(true).open(&staged)?;
    let result = (|| -> Result<()> {
        let mut input = File::open(source)?;
        std::io::copy(&mut input, &mut output)?;
        output.sync_all()?;
        Ok(())
    })();
    if let Err(error) = result {
        drop(output);
        let _ = fs::remove_file(&staged);
        return Err(error);
    }
    Ok(staged)
}

/// Removes the verbatim \\?\ prefix added by canonicalization when the plain form is equivalent.
fn display_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\")
        && rest.as_bytes().get(1) == Some(&b':')
    {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

fn mark_published(state: &Path, build_id: &str) -> Result<()> {
    let mut connection = open_state(state, true)?;
    let transaction = connection.transaction()?;
    transaction.execute(
        "INSERT INTO metadata(name,value) VALUES('lastPublishedBuildId',?1) ON CONFLICT(name) DO UPDATE SET value=excluded.value",
        [build_id],
    )?;
    transaction.commit()?;
    Ok(())
}

#[cfg(windows)]
fn atomic_replace(source: &Path, destination: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    let source_wide: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let destination_wide: Vec<u16> = destination.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: both paths are NUL-terminated UTF-16 buffers that remain live for the call.
    if unsafe {
        MoveFileExW(
            source_wide.as_ptr(),
            destination_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(not(windows))]
fn atomic_replace(source: &Path, destination: &Path) -> Result<()> {
    fs::rename(source, destination)?;
    Ok(())
}

#[cfg(windows)]
fn lock_file(path: &Path) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .share_mode(0)
        .open(path)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::PermissionDenied {
                PublisherError::Invalid(format!("another publisher is active: {}", path.display()))
            } else {
                error.into()
            }
        })
}

#[cfg(not(windows))]
fn lock_file(path: &Path) -> Result<File> {
    use fs2::FileExt;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    file.try_lock_exclusive()
        .map_err(|_| PublisherError::Invalid(format!("another publisher is active: {}", path.display())))?;
    Ok(file)
}

const APPX_FOUNDATION_NS: &[u8] = b"http://schemas.microsoft.com/appx/manifest/foundation/windows10";
const APPX_UAP3_NS: &[u8] = b"http://schemas.microsoft.com/appx/manifest/uap/windows10/3";

struct ParsedSourceMsix {
    package_name: String,
    publisher: String,
    package_version: String,
    index_hash: String,
    has_signature_parts: bool,
}

/// Scans raw ZIP central-directory records from `cd_start` so exact-name duplicates (which
/// `zip::ZipArchive` collapses in its index map), case-variant duplicates, and backslash entry
/// paths are rejected consistently with the .NET publisher.
fn inspect_msix_central_directory(package_path: &Path, archive_len: usize, cd_start: u64) -> Result<bool> {
    let mut file = File::open(package_path)?;
    file.seek(SeekFrom::Start(cd_start))?;
    let mut seen_lower = BTreeSet::new();
    let mut raw_count = 0usize;
    let mut has_signature_parts = false;
    let mut header_tail = [0u8; 42];
    loop {
        let mut sig = [0u8; 4];
        file.read_exact(&mut sig).map_err(|error| {
            PublisherError::Invalid(format!("could not read source MSIX central directory: {error}"))
        })?;
        let signature = u32::from_le_bytes(sig);
        if signature != 0x0201_4b50 {
            if signature == 0x0605_4b50 || signature == 0x0606_4b50 {
                break;
            }
            return Err(PublisherError::Invalid(
                "source MSIX has a corrupt central directory".to_owned(),
            ));
        }
        file.read_exact(&mut header_tail).map_err(|error| {
            PublisherError::Invalid(format!("could not read source MSIX central directory header: {error}"))
        })?;
        let name_len = usize::from(u16::from_le_bytes([header_tail[24], header_tail[25]]));
        let extra_len = i64::from(u16::from_le_bytes([header_tail[26], header_tail[27]]));
        let comment_len = i64::from(u16::from_le_bytes([header_tail[28], header_tail[29]]));
        let mut name_bytes = vec![0u8; name_len];
        file.read_exact(&mut name_bytes)
            .map_err(|error| PublisherError::Invalid(format!("could not read source MSIX entry name: {error}")))?;
        file.seek(SeekFrom::Current(extra_len + comment_len))?;
        let name = std::str::from_utf8(&name_bytes)
            .map_err(|_| PublisherError::Invalid("source MSIX contains a non-UTF-8 entry name".to_owned()))?;
        if name.contains('\\') {
            return Err(PublisherError::Invalid(format!(
                "source MSIX contains a backslash entry path: {name}"
            )));
        }
        let lower = name.to_ascii_lowercase();
        if !seen_lower.insert(lower.clone()) {
            return Err(PublisherError::Invalid(format!(
                "source MSIX contains duplicate or case-conflicting entry: {name}"
            )));
        }
        if lower == "appxsignature.p7x" || lower == "appxmetadata/codeintegrity.cat" {
            has_signature_parts = true;
        }
        raw_count += 1;
    }
    if raw_count != archive_len {
        return Err(PublisherError::Invalid(
            "source MSIX central directory entry count mismatch".to_owned(),
        ));
    }
    Ok(has_signature_parts)
}

fn parse_source_msix(package_path: &Path) -> Result<ParsedSourceMsix> {
    let file = File::open(package_path)?;
    let mut archive = ZipArchive::new(file)
        .map_err(|error| PublisherError::Invalid(format!("could not read source MSIX: {error}")))?;
    let has_signature_parts =
        inspect_msix_central_directory(package_path, archive.len(), archive.central_directory_start())?;
    let index_hash = {
        let mut index = archive.by_name("Public/index.db").map_err(|error| {
            PublisherError::Invalid(format!("source MSIX does not contain Public/index.db: {error}"))
        })?;
        let mut bytes = Vec::new();
        index.read_to_end(&mut bytes)?;
        sha256_hex(&bytes)
    };
    let manifest = {
        let mut entry = archive.by_name("AppxManifest.xml").map_err(|error| {
            PublisherError::Invalid(format!("source MSIX does not contain AppxManifest.xml: {error}"))
        })?;
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        bytes
    };
    let mut reader = NsReader::from_reader(manifest.as_slice());
    reader.config_mut().trim_text(true);
    let mut depth = 0usize;
    let mut has_package_root = false;
    let mut identity = None;
    let mut extension = None;
    let mut visit_element = |ns: ResolveResult<'_>,
                             element: &quick_xml::events::BytesStart<'_>,
                             elem_depth: usize,
                             decoder: quick_xml::Decoder|
     -> Result<()> {
        let ns_bytes = match ns {
            ResolveResult::Bound(namespace) => Some(namespace.into_inner()),
            ResolveResult::Unbound => None,
            ResolveResult::Unknown(_) => {
                return Err(PublisherError::Invalid(
                    "source MSIX manifest uses an undeclared XML namespace prefix".to_owned(),
                ));
            }
        };
        let local_name = element.local_name();
        if elem_depth == 0 {
            if has_package_root || ns_bytes != Some(APPX_FOUNDATION_NS) || local_name.as_ref() != b"Package" {
                return Err(PublisherError::Invalid(
                    "source MSIX manifest root must be foundation Package".to_owned(),
                ));
            }
            has_package_root = true;
            return Ok(());
        }
        if ns_bytes == Some(APPX_FOUNDATION_NS) && local_name.as_ref() == b"Identity" {
            if elem_depth != 1 {
                return Err(PublisherError::Invalid(
                    "source MSIX Identity must be a direct child of Package".to_owned(),
                ));
            }
            if identity.replace(unprefixed_xml_attributes(decoder, element)?).is_some() {
                return Err(PublisherError::Invalid(
                    "source MSIX has multiple package identities".to_owned(),
                ));
            }
        } else if ns_bytes == Some(APPX_UAP3_NS) && local_name.as_ref() == b"AppExtension" {
            let attributes = unprefixed_xml_attributes(decoder, element)?;
            match (attributes.get("Name").map(String::as_str), extension.is_some()) {
                (Some("com.microsoft.winget.source"), true) => {
                    return Err(PublisherError::Invalid(
                        "source MSIX has multiple WinGet source extensions".to_owned(),
                    ));
                }
                (Some("com.microsoft.winget.source"), false) => {
                    extension = Some(attributes);
                }
                _ => {}
            }
        }
        Ok(())
    };
    loop {
        let decoder = reader.decoder();
        match reader.read_resolved_event()? {
            (ns, Event::Start(element)) => {
                visit_element(ns, &element, depth, decoder)?;
                depth += 1;
            }
            (ns, Event::Empty(element)) => {
                visit_element(ns, &element, depth, decoder)?;
            }
            (_, Event::End(_)) => {
                depth = depth.saturating_sub(1);
            }
            (_, Event::DocType(_)) => {
                return Err(PublisherError::Invalid(
                    "source MSIX manifest must not contain a DOCTYPE declaration".to_owned(),
                ));
            }
            (_, Event::Eof) => break,
            _ => {}
        }
    }
    if !has_package_root {
        return Err(PublisherError::Invalid(
            "source MSIX manifest has no Package root".to_owned(),
        ));
    }
    let mut identity =
        identity.ok_or_else(|| PublisherError::Invalid("source MSIX manifest has no Identity element".to_owned()))?;
    let package_name = identity
        .remove("Name")
        .ok_or_else(|| PublisherError::Invalid("source MSIX Identity has no Name attribute".to_owned()))?;
    let publisher = identity
        .remove("Publisher")
        .ok_or_else(|| PublisherError::Invalid("source MSIX Identity has no Publisher attribute".to_owned()))?;
    let package_version = identity
        .remove("Version")
        .ok_or_else(|| PublisherError::Invalid("source MSIX Identity has no Version attribute".to_owned()))?;
    let extension = extension
        .ok_or_else(|| PublisherError::Invalid("source MSIX has no WinGet preindexed source extension".to_owned()))?;
    if extension.get("PublicFolder").is_none_or(|value| value != "Public") {
        return Err(PublisherError::Invalid(
            "source MSIX extension does not expose the Public folder".to_owned(),
        ));
    }
    Ok(ParsedSourceMsix {
        package_name,
        publisher,
        package_version,
        index_hash,
        has_signature_parts,
    })
}

impl From<quick_xml::Error> for PublisherError {
    fn from(error: quick_xml::Error) -> Self {
        Self::Invalid(format!("could not parse source MSIX manifest: {error}"))
    }
}

fn verify_msix_contents(package_path: &Path, marker: &OwnerMarker) -> Result<()> {
    let parsed = parse_source_msix(package_path)?;
    if parsed.index_hash != marker.index_hash {
        return Err(PublisherError::Invalid(
            "source MSIX contains a v2 index different from the published build".to_owned(),
        ));
    }
    if parsed.package_name != marker.package_name
        || parsed.publisher != marker.publisher
        || parsed.package_version != marker.package_version
    {
        return Err(PublisherError::Invalid(
            "source MSIX identity does not match the publisher ownership marker".to_owned(),
        ));
    }
    validate_package_identity(&parsed.package_name, &parsed.publisher)?;
    let canonical_version = normalize_msix_version(&parsed.package_version)?;
    if parsed.package_version != canonical_version {
        return Err(PublisherError::Invalid(format!(
            "source MSIX manifest version '{}' is not in canonical four-part form '{canonical_version}'",
            parsed.package_version
        )));
    }
    if marker.unsigned_development && parsed.has_signature_parts {
        return Err(PublisherError::Invalid(format!(
            "unsigned development destination contains a signed {}",
            marker.package_file_name
        )));
    }
    Ok(())
}

fn unprefixed_xml_attributes(
    decoder: quick_xml::Decoder,
    element: &quick_xml::events::BytesStart<'_>,
) -> Result<BTreeMap<String, String>> {
    let mut attributes = BTreeMap::new();
    for attribute in element.attributes() {
        let attribute =
            attribute.map_err(|error| PublisherError::Invalid(format!("invalid AppxManifest attribute: {error}")))?;
        if attribute.key.prefix().is_some() || attribute.key.as_ref() == b"xmlns" {
            continue;
        }
        let name = std::str::from_utf8(attribute.key.local_name().as_ref())
            .map_err(|_| PublisherError::Invalid("invalid UTF-8 in AppxManifest attribute name".to_owned()))?
            .to_owned();
        let value = attribute
            .decode_and_unescape_value(decoder)
            .map_err(|error| PublisherError::Invalid(format!("invalid AppxManifest attribute: {error}")))?
            .into_owned();
        if attributes.insert(name.clone(), value).is_some() {
            return Err(PublisherError::Invalid(format!(
                "duplicate AppxManifest attribute: {name}"
            )));
        }
    }
    Ok(attributes)
}

fn verify_destination(destination: &Path) -> Result<VerifyReport> {
    verify_destination_with_tool(
        destination,
        None,
        &[],
        psign::SignaturePolicy::Published,
        &BTreeMap::new(),
    )
}

/// Verifies an owned destination. Files missing from the marker are accepted only when
/// `adoptable` lists them with the same hash (the snapshot being published).
fn verify_destination_with_tool(
    destination: &Path,
    _psign_tool: Option<&Path>,
    trusted_ca: &[PathBuf],
    policy: psign::SignaturePolicy,
    adoptable: &BTreeMap<String, String>,
) -> Result<VerifyReport> {
    reject_reparse_components(destination)?;
    let destination = fs::canonicalize(destination)?;
    let marker = read_owner_marker(&destination.join(".pinget-publisher.json"))?
        .ok_or_else(|| PublisherError::Invalid("destination has no Pinget ownership marker".to_owned()))?;
    let interrupted_swap = marker.pending_commit.is_some();
    let marker = resolve_pending_commit(&destination, marker)?.ok_or_else(|| {
        PublisherError::Invalid(
            "the first publication to this destination was interrupted before it was committed; publish again"
                .to_owned(),
        )
    })?;
    for (relative, expected) in &marker.artifacts {
        let path = safe_join(&destination, relative)?;
        let bytes = fs::read(&path)?;
        let found = sha256_hex(&bytes);
        if &found != expected {
            return Err(PublisherError::Invalid(format!(
                "published file hash mismatch: {relative}"
            )));
        }
    }
    // An interrupted package swap leaves its staged package or partial copy at the root; they are
    // the publisher's own and are removed by the next publish. Anything else stays untracked.
    let current = published_inventory_excluding(&destination, |name, is_directory| {
        interrupted_swap
            && !marker.artifacts.contains_key(name)
            && if is_directory {
                is_rust_publish_staging_name(name)
            } else {
                is_publication_temporary_name(name, true)
            }
    })?;
    if current.iter().any(|(path, hash)| {
        marker.artifacts.get(path) != Some(hash)
            && (marker.artifacts.contains_key(path) || adoptable.get(path) != Some(hash))
    }) || marker.artifacts.keys().any(|path| !current.contains_key(path))
    {
        return Err(PublisherError::Invalid(
            "published directory has missing or untracked files".to_owned(),
        ));
    }
    if !is_lower_hex_hash(&marker.index_hash) {
        return Err(PublisherError::Invalid(
            "publisher marker contains an invalid index hash".to_owned(),
        ));
    }
    let package_path = destination.join(&marker.package_file_name);
    verify_msix_contents(&package_path, &marker)?;
    if !marker.unsigned_development {
        psign::verify(&package_path, &marker.publisher, trusted_ca, policy)?;
    }
    Ok(VerifyReport {
        valid: true,
        subject: "published WinGet v2 static source".to_owned(),
        artifact_count: marker.artifacts.len(),
        build_id: Some(marker.build_id),
    })
}

/// Resolves a marker left by an interrupted package swap. When the marked MSIX is the package the
/// marker records, the swap happened and the marker is committed; otherwise the previous marker
/// is restored, keeping the interrupted publication's fully copied feed artifacts as owned files.
/// Returns `None` when an interrupted first publication never swapped its package in.
fn resolve_pending_commit(destination: &Path, marker: OwnerMarker) -> Result<Option<OwnerMarker>> {
    let Some(pending) = marker.pending_commit.clone() else {
        return Ok(Some(marker));
    };
    let package_hash = match fs::read(destination.join(&marker.package_file_name)) {
        Ok(bytes) => Some(sha256_hex(&bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if package_hash.as_ref() == marker.artifacts.get(&marker.package_file_name) {
        return Ok(Some(OwnerMarker {
            pending_commit: None,
            ..marker
        }));
    }
    let Some(previous) = pending.previous else {
        return Ok(None);
    };
    let mut previous = *previous;
    for (relative, expected) in &marker.artifacts {
        if relative == &marker.package_file_name || previous.artifacts.contains_key(relative) {
            continue;
        }
        if fs::read(safe_join(destination, relative)?).is_ok_and(|bytes| sha256_hex(&bytes) == *expected) {
            previous.artifacts.insert(relative.clone(), expected.clone());
        }
    }
    Ok(Some(previous))
}

/// Persists the resolution of an interrupted package swap (see [`resolve_pending_commit`]).
/// Must run under the destination writer lock.
fn finalize_pending_commit(destination: &Path, marker: Option<OwnerMarker>) -> Result<Option<OwnerMarker>> {
    let Some(marker) = marker else {
        return Ok(None);
    };
    if marker.pending_commit.is_none() {
        return Ok(Some(marker));
    }
    let resolved = resolve_pending_commit(destination, marker)?;
    match &resolved {
        Some(effective) => replace_owner_marker(destination, effective)?,
        None => fs::remove_file(destination.join(".pinget-publisher.json"))?,
    }
    Ok(resolved)
}

/// Atomically replaces the ownership marker.
fn replace_owner_marker(destination: &Path, marker: &OwnerMarker) -> Result<()> {
    let temporary = destination.join(".pinget-publisher.json.new");
    match fs::symlink_metadata(&temporary) {
        Ok(_) => {
            require_regular_file(&temporary)?;
            fs::remove_file(&temporary)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    write_json(&temporary, marker)?;
    let result = atomic_replace(&temporary, &destination.join(".pinget-publisher.json"));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// 32 lowercase hex characters, unique per call, for `<file>.<suffix>.tmp` copy temporaries.
fn unique_temporary_suffix() -> String {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!(
        "{:08x}{:024x}",
        std::process::id(),
        nanos.wrapping_add(u128::from(sequence)) & ((1u128 << 96) - 1)
    )
}

fn read_owner_marker(path: &Path) -> Result<Option<OwnerMarker>> {
    match fs::symlink_metadata(path) {
        Ok(_) => require_regular_file(path)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let bytes = fs::read(path)?;
    if bytes.len() > 8 * 1024 * 1024 {
        return Err(PublisherError::Invalid(
            "publication ownership marker exceeds the 8 MiB limit".to_owned(),
        ));
    }
    let marker: OwnerMarker = serde_json::from_slice(&bytes)?;
    validate_owner_marker(&marker)?;
    if let Some(previous) = marker
        .pending_commit
        .as_ref()
        .and_then(|pending| pending.previous.as_deref())
    {
        validate_owner_marker(previous)?;
        if previous.pending_commit.is_some() {
            return Err(PublisherError::Invalid(
                "publisher ownership marker has a nested pending commit".to_owned(),
            ));
        }
    }
    Ok(Some(marker))
}

fn validate_owner_marker(marker: &OwnerMarker) -> Result<()> {
    if marker.schema_version != 1 {
        return Err(PublisherError::Invalid(format!(
            "unsupported publication inventory schema version {}",
            marker.schema_version
        )));
    }
    if marker.owner != "Pinget.Publisher"
        || marker.package_name.is_empty()
        || marker.publisher.is_empty()
        || !is_lower_hex_hash(&marker.index_hash)
    {
        return Err(PublisherError::Invalid(
            "publisher ownership marker identity is invalid".to_owned(),
        ));
    }
    validate_msix_file_name(&marker.package_file_name)?;
    if marker.package_file_name != marker.profile.package_file_name() {
        return Err(PublisherError::Invalid(
            "publisher ownership marker package name does not match its profile".to_owned(),
        ));
    }
    validate_build_id(&marker.build_id)?;
    validate_msix_version(&marker.package_version)?;
    for (relative, hash) in &marker.artifacts {
        validate_relative_path(Path::new(relative))?;
        if relative == ".pinget-publisher.json" || !is_lower_hex_hash(hash) {
            return Err(PublisherError::Invalid(
                "publication ownership marker contains an invalid inventory entry".to_owned(),
            ));
        }
    }
    if !marker.artifacts.contains_key(&marker.package_file_name) {
        return Err(PublisherError::Invalid(
            "publisher ownership marker does not list its root MSIX".to_owned(),
        ));
    }
    Ok(())
}

fn published_inventory(root: &Path) -> Result<BTreeMap<String, String>> {
    published_inventory_excluding(root, |_, _| false)
}

/// Hashes every file under `root` except the ownership marker, its write temporaries and the
/// root entries `skip(name, is_directory)` selects.
fn published_inventory_excluding(root: &Path, skip: impl Fn(&str, bool) -> bool) -> Result<BTreeMap<String, String>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".pinget-publisher.json" || is_marker_temporary_name(&name) {
            continue;
        }
        if skip(&name, fs::symlink_metadata(entry.path())?.is_dir()) {
            continue;
        }
        gather_files(root, &entry.path(), &mut files)?;
    }
    files.sort();
    let mut inventory = BTreeMap::new();
    for path in files {
        let relative = path
            .strip_prefix(root)
            .map_err(|_| PublisherError::Invalid("published path escaped destination".to_owned()))?;
        let key = relative.to_string_lossy().replace('\\', "/");
        inventory.insert(key, sha256_hex(&fs::read(path)?));
    }
    Ok(inventory)
}

/// A 1x1 blue PNG used for every required logo; the source package has no app list entry.
const LOGO_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0b, 0x49,
    0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x60, 0x00, 0x02, 0x00, 0x00, 0x05, 0x00, 0x01, 0xa5, 0xf6, 0x45, 0x40, 0x00,
    0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

/// Builds the source package manifest and logos, byte-identical to the .NET publisher's.
fn appx_assets(name: &str, publisher: &str, version: &str) -> Result<Vec<(String, Vec<u8>)>> {
    let name = escape_xml(name);
    let publisher = escape_xml(publisher);
    let manifest = format!(
        r##"<?xml version="1.0" encoding="utf-8"?>
<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"
         xmlns:uap="http://schemas.microsoft.com/appx/manifest/uap/windows10"
         xmlns:uap3="http://schemas.microsoft.com/appx/manifest/uap/windows10/3"
         IgnorableNamespaces="uap uap3">
  <Identity Name="{name}" ProcessorArchitecture="neutral" Publisher="{publisher}" Version="{version}" />
  <Properties>
    <DisplayName>Pinget preindexed source</DisplayName>
    <PublisherDisplayName>Pinget source publisher</PublisherDisplayName>
    <Logo>Assets\StoreLogo.png</Logo>
  </Properties>
  <Dependencies>
    <TargetDeviceFamily Name="Windows.Universal" MinVersion="10.0.17763.0" MaxVersionTested="10.0.26100.0" />
  </Dependencies>
  <Applications>
    <Application Id="SourceData">
      <uap:VisualElements DisplayName="Pinget preindexed source" Square150x150Logo="Assets\Logo150.png" Square44x44Logo="Assets\Logo44.png" Description="Pinget WinGet v2 package source" BackgroundColor="#0078d7" AppListEntry="none">
        <uap:DefaultTile />
      </uap:VisualElements>
      <Extensions>
        <uap3:Extension Category="windows.appExtension">
          <uap3:AppExtension Name="com.microsoft.winget.source" Id="IndexDB" DisplayName="Pinget preindexed source" Description="Pinget WinGet v2 package source" PublicFolder="Public" />
        </uap3:Extension>
      </Extensions>
    </Application>
  </Applications>
  <Resources><Resource Language="und" /></Resources>
</Package>"##
    );
    Ok(vec![
        ("AppxManifest.xml".to_owned(), manifest.into_bytes()),
        ("Assets/StoreLogo.png".to_owned(), LOGO_PNG.to_vec()),
        ("Assets/Logo150.png".to_owned(), LOGO_PNG.to_vec()),
        ("Assets/Logo44.png".to_owned(), LOGO_PNG.to_vec()),
    ])
}

fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let result = (|| {
        file.write_all(&bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        drop(file);
        let _ = fs::remove_file(path);
    }
    result
}

fn write_relative(root: &Path, relative: &str, bytes: &[u8]) -> Result<()> {
    let path = safe_join(root, relative)?;
    if path.exists() {
        let old = fs::read(&path)?;
        if old != bytes {
            return Err(PublisherError::Invalid(format!(
                "content-addressed path already contains different bytes: {relative}"
            )));
        }
        return Ok(());
    }
    let parent = path
        .parent()
        .ok_or_else(|| PublisherError::Invalid(format!("invalid output path {relative}")))?;
    fs::create_dir_all(parent)?;
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn safe_join(root: &Path, relative: &str) -> Result<PathBuf> {
    let path = Path::new(relative);
    validate_relative_path(path)?;
    if path
        .components()
        .any(|component| !is_windows_safe_name(&component.as_os_str().to_string_lossy()))
    {
        return Err(PublisherError::Invalid(format!(
            "unsafe publisher relative path: {relative}"
        )));
    }
    let target = root.join(path);
    if target.starts_with(root) {
        reject_reparse_components(&target)?;
        Ok(target)
    } else {
        Err(PublisherError::Invalid(format!("path escapes root: {relative}")))
    }
}

fn validate_relative_path(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(PublisherError::Invalid(format!(
            "unsafe relative path: {}",
            path.display()
        )));
    }
    Ok(())
}

fn safe_component(value: &str) -> Result<String> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value
            .chars()
            .any(|character| character == '/' || character == '\\' || character == ':' || character.is_control())
        || !is_windows_safe_name(value)
    {
        return Err(PublisherError::Invalid(format!("unsafe path component: {value:?}")));
    }
    Ok(value.to_owned())
}

/// Rejects names Windows silently rewrites or maps to devices: a trailing `.` or space,
/// and reserved device names (also when followed by an extension, e.g. `NUL.txt`).
fn is_windows_safe_name(value: &str) -> bool {
    if value.ends_with('.') || value.ends_with(' ') {
        return false;
    }
    let stem = value.split('.').next().unwrap_or_default().trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    let reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || ["COM", "LPT"].iter().any(|prefix| {
            upper.strip_prefix(prefix).is_some_and(|suffix| {
                matches!(
                    suffix,
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "\u{b9}" | "\u{b2}" | "\u{b3}"
                )
            })
        });
    !reserved
}

/// Characters WinGet's manifest schema forbids in PackageIdentifier segments.
fn is_identifier_forbidden_char(character: char) -> bool {
    character.is_whitespace()
        || character == '\u{feff}'
        || character.is_control()
        || matches!(character, '.' | '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
}

/// Validates a PackageIdentifier with WinGet's schema rule: 2-8 dot-separated segments
/// of 1-32 characters, at most 128 characters, no whitespace, control or path/URL
/// metacharacters; plus Windows path-safety rejections for the output directory name.
fn validate_package_identifier(id: &str) -> Result<()> {
    safe_component(id)?;
    let segments: Vec<_> = id.split('.').collect();
    if id.chars().count() > 128
        || !(2..=8).contains(&segments.len())
        || segments.iter().any(|segment| {
            !(1..=32).contains(&segment.chars().count()) || segment.chars().any(is_identifier_forbidden_char)
        })
        || !is_windows_safe_name(id)
    {
        return Err(PublisherError::Invalid(format!("PackageIdentifier is invalid: {id:?}")));
    }
    Ok(())
}

fn validate_package_version(version: &str) -> Result<()> {
    let mut chars = version.chars();
    if version.len() > 128
        || !chars.next().is_some_and(|ch| ch.is_ascii_alphanumeric())
        || !chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '+' | '-'))
        || !is_windows_safe_name(version)
    {
        return Err(PublisherError::Invalid(format!(
            "PackageVersion is invalid: {version:?}"
        )));
    }
    safe_component(version)?;
    Ok(())
}

fn validate_locale(locale: &str) -> Result<()> {
    let mut components = locale.split('-');
    let language = components.next().unwrap_or_default();
    let valid_language = (2..=3).contains(&language.len()) && language.bytes().all(|byte| byte.is_ascii_alphabetic());
    let valid_subtags =
        components.all(|part| (2..=8).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_alphanumeric()));
    if !valid_language || !valid_subtags || locale.len() > 35 {
        return Err(PublisherError::Invalid(format!("PackageLocale is invalid: {locale:?}")));
    }
    safe_component(locale)?;
    Ok(())
}

fn validate_yaml_value(value: &Value, depth: usize) -> Result<()> {
    if depth > 100 {
        return Err(PublisherError::Invalid(
            "YAML nesting depth exceeds the 100-level limit".to_owned(),
        ));
    }
    match value {
        Value::Mapping(mapping) => {
            for (key, child) in mapping {
                if key.as_str().is_none_or(str::is_empty) {
                    return Err(PublisherError::Invalid(
                        "manifest mapping keys must be non-empty strings".to_owned(),
                    ));
                }
                validate_yaml_value(child, depth + 1)?;
            }
        }
        Value::Sequence(sequence) => {
            for child in sequence {
                validate_yaml_value(child, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Validates the AppX `ST_PackageName` rule (3-50 characters of `[-.A-Za-z0-9]`), additionally
/// rejecting empty dot-separated segments.
fn validate_package_identity(name: &str, publisher: &str) -> Result<()> {
    if !(3..=50).contains(&name.len())
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-')
        || name.split('.').any(str::is_empty)
    {
        return Err(PublisherError::Invalid(
            "invalid MSIX package identity name: use 3-50 letters, digits, periods or hyphens without empty dot-separated segments"
                .to_owned(),
        ));
    }
    if publisher.trim().is_empty()
        || publisher.trim() != publisher
        || publisher.contains(['<', '>'])
        || publisher.chars().any(char::is_control)
    {
        return Err(PublisherError::Invalid("invalid MSIX package publisher".to_owned()));
    }
    Ok(())
}

fn validate_msix_version(version: &str) -> Result<()> {
    let parts: Vec<_> = version.split('.').collect();
    if parts.len() != 4
        || parts.iter().any(|part| {
            part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) || part.parse::<u16>().is_err()
        })
    {
        return Err(PublisherError::Invalid(format!(
            "MSIX package version must contain four numeric components: {version}"
        )));
    }
    Ok(())
}

/// Returns the canonical four-part form (`01.0.0.0` -> `1.0.0.0`), matching .NET `Version.ToString()`.
fn normalize_msix_version(version: &str) -> Result<String> {
    validate_msix_version(version)?;
    let parts = version
        .split('.')
        .map(|part| part.parse::<u16>().map(|value| value.to_string()))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| PublisherError::Invalid(format!("invalid package version: {version}")))?;
    Ok(parts.join("."))
}

fn compare_winget_versions(left: &str, right: &str) -> std::cmp::Ordering {
    let left = ParsedVersion::parse(left);
    let right = ParsedVersion::parse(right);
    if left.latest != right.latest {
        return left.latest.cmp(&right.latest);
    }
    if left.unknown != right.unknown {
        return right.unknown.cmp(&left.unknown);
    }
    for index in 0..left.parts.len().max(right.parts.len()) {
        let part = compare_version_parts(
            left.parts.get(index).unwrap_or(&VersionPart::ZERO),
            right.parts.get(index).unwrap_or(&VersionPart::ZERO),
        );
        if part != std::cmp::Ordering::Equal {
            return part;
        }
    }
    left.approximation.cmp(&right.approximation)
}

#[derive(Debug)]
struct ParsedVersion {
    latest: bool,
    unknown: bool,
    approximation: i32,
    parts: Vec<VersionPart>,
}

impl ParsedVersion {
    fn parse(source: &str) -> Self {
        let mut value = source.trim();
        let mut approximation = 0;
        if let Some(rest) = value.strip_prefix("< ") {
            approximation = -1;
            value = rest;
        } else if let Some(rest) = value.strip_prefix("> ") {
            approximation = 1;
            value = rest;
        }
        let first_digit = value.find(|character: char| character.is_ascii_digit());
        let first_separator = value.find('.');
        if let Some(first_digit) = first_digit
            && first_separator.is_none_or(|first_separator| first_digit < first_separator)
        {
            value = &value[first_digit..];
        }
        let mut parts: Vec<_> = value.split('.').map(VersionPart::parse).collect();
        while parts.last().is_some_and(|part| *part == VersionPart::ZERO) {
            parts.pop();
        }
        let latest = parts.len() == 1 && parts[0].integer == 0 && parts[0].other.eq_ignore_ascii_case("latest");
        let unknown = parts.len() == 1 && parts[0].integer == 0 && parts[0].other.eq_ignore_ascii_case("unknown");
        Self {
            latest,
            unknown,
            approximation,
            parts,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct VersionPart {
    integer: u64,
    other: String,
}

impl VersionPart {
    const ZERO: Self = Self {
        integer: 0,
        other: String::new(),
    };

    fn parse(raw: &str) -> Self {
        let part = raw.trim();
        let digits = part.bytes().take_while(u8::is_ascii_digit).count();
        let Some(integer) = part.get(..digits).and_then(|value| value.parse::<u64>().ok()) else {
            return Self {
                integer: 0,
                other: part.to_lowercase(),
            };
        };
        Self {
            integer,
            other: part[digits..].to_lowercase(),
        }
    }
}

fn compare_version_parts(left: &VersionPart, right: &VersionPart) -> std::cmp::Ordering {
    let integer = left.integer.cmp(&right.integer);
    if integer != std::cmp::Ordering::Equal {
        return integer;
    }
    match (left.other.is_empty(), right.other.is_empty()) {
        (true, true) => std::cmp::Ordering::Equal,
        (true, false) => std::cmp::Ordering::Greater,
        (false, true) => std::cmp::Ordering::Less,
        (false, false) => left.other.encode_utf16().cmp(right.other.encode_utf16()),
    }
}

fn compare_quad_version(left: &str, right: &str) -> Result<std::cmp::Ordering> {
    validate_msix_version(left)?;
    validate_msix_version(right)?;
    let left: Vec<u16> = left
        .split('.')
        .map(|part| part.parse::<u16>())
        .collect::<std::result::Result<_, _>>()
        .map_err(|_| PublisherError::Invalid("invalid package version".to_owned()))?;
    let right: Vec<u16> = right
        .split('.')
        .map(|part| part.parse::<u16>())
        .collect::<std::result::Result<_, _>>()
        .map_err(|_| PublisherError::Invalid("invalid package version".to_owned()))?;
    Ok(left.cmp(&right))
}

fn required_string(mapping: &Mapping, key: &str, path: &Path) -> Result<String> {
    optional_string(mapping, key)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| PublisherError::Invalid(format!("required field {key} is missing in {}", path.display())))
}

fn optional_string(mapping: &Mapping, key: &str) -> Option<String> {
    map_get(mapping, key).and_then(|value| value.as_str().map(str::to_owned))
}

fn map_get<'a>(mapping: &'a Mapping, key: &str) -> Option<&'a Value> {
    mapping.get(Value::String(key.to_owned()))
}

fn as_mapping(value: &Value) -> Result<&Mapping> {
    value
        .as_mapping()
        .ok_or_else(|| PublisherError::Invalid("manifest document must be a mapping".to_owned()))
}

fn replace_once(slot: &mut Option<Value>, value: Value, label: &str) -> Result<()> {
    if slot.replace(value).is_some() {
        return Err(PublisherError::Invalid(format!("duplicate {label}")));
    }
    Ok(())
}

fn merge_yaml_mapping(target: &mut Mapping, source: &Mapping) {
    for (key, value) in source {
        let is_identity = matches!(
            key.as_str(),
            Some("ManifestType" | "ManifestVersion" | "PackageIdentifier" | "PackageVersion")
        );
        if is_identity && target.contains_key(key) {
            continue;
        }
        match (target.get_mut(key), value) {
            (Some(Value::Mapping(existing)), Value::Mapping(incoming)) => {
                merge_yaml_mapping(existing, incoming);
            }
            _ => {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

fn set_string(mapping: &mut Mapping, key: &str, value: &str) {
    mapping.insert(Value::String(key.to_owned()), Value::String(value.to_owned()));
}

fn json_quote(value: &str) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

/// Collects catalog strings trimmed like WinGet's manifest populator, which trims `Tags`,
/// `Commands` and the ARP entry codes before they are indexed.
fn extend_strings(target: &mut BTreeSet<String>, mapping: &Mapping, key: &str) {
    match map_get(mapping, key) {
        Some(Value::String(value)) => {
            target.insert(winget_trim(value).to_owned());
        }
        Some(Value::Sequence(values)) => {
            target.extend(
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|value| winget_trim(value).to_owned()),
            );
        }
        _ => {}
    }
}

/// WinGet `Utility::Trim`: strips `AICLI_SPACE_CHARS` (space, `\f`, `\n`, `\r`, `\t`, `\v`).
fn winget_trim(value: &str) -> &str {
    value.trim_matches([' ', '\x0c', '\n', '\r', '\t', '\x0b'])
}

/// WinGet `ToString(Architecture)` for a normalizer-detected architecture; `None` when unknown.
fn winget_architecture_name(architecture: &str) -> Option<&'static str> {
    match architecture {
        "x86" => Some("X86"),
        "x64" => Some("X64"),
        "arm" => Some("Arm"),
        "arm64" => Some("Arm64"),
        _ => None,
    }
}

fn canonicalize_value(value: Value) -> Value {
    match value {
        Value::Mapping(mapping) => {
            let mut entries: Vec<_> = mapping.into_iter().collect();
            entries.sort_by(|left, right| left.0.as_str().unwrap_or("").cmp(right.0.as_str().unwrap_or("")));
            let mut sorted = Mapping::new();
            for (key, value) in entries {
                sorted.insert(key, canonicalize_value(value));
            }
            Value::Mapping(sorted)
        }
        Value::Sequence(sequence) => Value::Sequence(sequence.into_iter().map(canonicalize_value).collect()),
        other => other,
    }
}

fn gather_files(root: &Path, path: &Path, output: &mut Vec<PathBuf>) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if is_reparse_point(&metadata) {
        return Err(PublisherError::Invalid(format!(
            "symlink or reparse point is not allowed: {}",
            path.display()
        )));
    }
    if metadata.is_file() {
        output.push(path.to_path_buf());
    } else if metadata.is_dir() {
        let mut entries = fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            gather_files(root, &entry.path(), output)?;
        }
    }
    let _ = root;
    Ok(())
}

fn hash_tree(root: &Path) -> Result<BTreeMap<String, String>> {
    let mut files = Vec::new();
    gather_files(root, root, &mut files)?;
    files.sort();
    let mut inventory = BTreeMap::new();
    for path in files {
        let relative = path
            .strip_prefix(root)
            .map_err(|_| PublisherError::Invalid(format!("file escaped inventory root: {}", path.display())))?;
        let key = relative.to_string_lossy().replace('\\', "/");
        inventory.insert(key, sha256_file(&path)?);
    }
    Ok(inventory)
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(digest.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
}

fn copy_bottle_asset(input: &Path, feed: &Path, relative: &str) -> Result<()> {
    let source = safe_join(input, relative)?;
    reject_reparse_components(&source)?;
    let target = safe_join(feed, relative)?;
    let parent = target
        .parent()
        .ok_or_else(|| PublisherError::Invalid("invalid bottle asset path".to_owned()))?;
    fs::create_dir_all(parent)?;
    let mut source_file = File::open(&source)?;
    let mut target_file = OpenOptions::new().write(true).create_new(true).open(&target)?;
    std::io::copy(&mut source_file, &mut target_file)?;
    target_file.sync_all()?;
    drop(target_file);
    let expected_hash = Path::new(relative)
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".tar.gz"))
        .ok_or_else(|| PublisherError::Invalid("invalid bottle asset name".to_owned()))?;
    if sha256_file(&target)? != expected_hash {
        return Err(PublisherError::Invalid(format!(
            "bottle changed while creating immutable snapshot: {relative}"
        )));
    }
    Ok(())
}

fn reject_reparse_components(path: &Path) -> Result<()> {
    let absolute = absolute_normalized(path)?;
    let mut current = PathBuf::new();
    for component in absolute.components() {
        current.push(component.as_os_str());
        // A bare prefix such as `\\?\D:` names the volume device, not a directory.
        if matches!(component, Component::Prefix(_)) {
            continue;
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) if is_reparse_point(&metadata) => {
                return Err(PublisherError::Invalid(format!(
                    "symbolic links and reparse points are not allowed in publisher paths: {}",
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn require_directory(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if is_reparse_point(&metadata) || !metadata.is_dir() {
        return Err(PublisherError::Invalid(format!(
            "expected a regular directory: {}",
            path.display()
        )));
    }
    Ok(())
}

fn require_regular_file(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if is_reparse_point(&metadata) || !metadata.is_file() {
        return Err(PublisherError::Invalid(format!(
            "expected a regular file: {}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(windows)]
fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_type().is_symlink() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

fn validate_build_id(build_id: &str) -> Result<()> {
    if !is_lower_hex_hash(build_id) {
        return Err(PublisherError::Invalid(format!(
            "build identifier must be a lowercase SHA-256 digest: {build_id:?}"
        )));
    }
    Ok(())
}

fn is_lower_hex_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn build_identifier(inventory: &Inventory) -> Result<String> {
    let inventory_json = canonical_inventory_json(&inventory.files)?;
    let input = format!("pinget-publisher-state-v{PUBLISHER_FORMAT_VERSION}\n{inventory_json}");
    Ok(sha256_hex(input.as_bytes()))
}

fn canonical_inventory_json(inventory: &BTreeMap<String, String>) -> Result<String> {
    Ok(serde_json::to_string(&CanonicalInventory(inventory))?)
}

fn serialize_inventory<S>(inventory: &BTreeMap<String, String>, serializer: S) -> std::result::Result<S::Ok, S::Error>
where
    S: Serializer,
{
    CanonicalInventory(inventory).serialize(serializer)
}

fn compare_utf16(left: &str, right: &str) -> std::cmp::Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

fn absolute_normalized(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

fn canonicalize_future_path(path: &Path) -> Result<PathBuf> {
    reject_reparse_components(path)?;
    let absolute = absolute_normalized(path)?;
    if absolute.exists() {
        return Ok(fs::canonicalize(absolute)?);
    }

    let mut existing = absolute.as_path();
    let mut suffix = Vec::new();
    while !existing.exists() {
        let name = existing
            .file_name()
            .ok_or_else(|| PublisherError::Invalid(format!("no existing parent directory for {}", path.display())))?;
        suffix.push(name.to_os_string());
        existing = existing
            .parent()
            .ok_or_else(|| PublisherError::Invalid(format!("no existing parent directory for {}", path.display())))?;
    }
    let mut resolved = fs::canonicalize(existing)?;
    for component in suffix.into_iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}

fn ensure_disjoint_roots(left: &Path, right: &Path) -> Result<()> {
    #[cfg(windows)]
    let overlaps = {
        let left = windows_path_key(left);
        let right = windows_path_key(right);
        left == right || left.starts_with(&format!("{right}\\")) || right.starts_with(&format!("{left}\\"))
    };
    #[cfg(not(windows))]
    let overlaps = left.starts_with(right) || right.starts_with(left);
    if overlaps {
        return Err(PublisherError::Invalid(format!(
            "publisher roots must not overlap: {} and {}",
            left.display(),
            right.display()
        )));
    }
    Ok(())
}

#[cfg(windows)]
fn windows_path_key(path: &Path) -> String {
    let mut value = path.to_string_lossy().replace('/', "\\");
    if let Some(rest) = value.strip_prefix(r"\\?\UNC\") {
        value = format!(r"\\{rest}");
    } else if let Some(rest) = value.strip_prefix(r"\\?\") {
        value = rest.to_owned();
    }
    value.trim_end_matches('\\').to_lowercase()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn uuid_string(build_id: &str) -> String {
    let digest = Sha256::digest(build_id.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
    .to_ascii_uppercase()
}

#[cfg(windows)]
fn win32_last_error() -> u32 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLastError() -> u32;
    }

    // SAFETY: GetLastError reads the calling thread's last-error value and has no pointer arguments.
    unsafe { GetLastError() }
}

#[cfg(windows)]
fn compress_mszip(input: &[u8]) -> Result<Vec<u8>> {
    validate_mszip_input(input)?;
    use std::ffi::c_void;
    type CompressorHandle = *mut c_void;

    #[link(name = "cabinet")]
    unsafe extern "system" {
        fn CreateCompressor(algorithm: u32, options: *const c_void, handle: *mut CompressorHandle) -> i32;
        fn Compress(
            handle: CompressorHandle,
            input: *const c_void,
            input_size: usize,
            output: *mut c_void,
            output_size: usize,
            bytes_written: *mut usize,
        ) -> i32;
        fn CloseCompressor(handle: CompressorHandle) -> i32;
    }

    const COMPRESS_ALGORITHM_MSZIP: u32 = 2;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    let mut handle = std::ptr::null_mut();
    // SAFETY: API receives a valid output pointer and null optional options.
    if unsafe { CreateCompressor(COMPRESS_ALGORITHM_MSZIP, std::ptr::null(), &mut handle) } == 0 {
        return Err(PublisherError::Tool(format!(
            "CreateCompressor failed: {}",
            win32_last_error()
        )));
    }
    let result = (|| {
        let mut required = 0usize;
        // SAFETY: query mode uses null output and a valid input slice.
        let success = unsafe {
            Compress(
                handle,
                input.as_ptr().cast(),
                input.len(),
                std::ptr::null_mut(),
                0,
                &mut required,
            )
        };
        if success == 0 && win32_last_error() != ERROR_INSUFFICIENT_BUFFER {
            return Err(PublisherError::Tool(format!(
                "MSZIP size query failed: {}",
                win32_last_error()
            )));
        }
        let mut output = vec![0u8; required];
        let mut written = 0usize;
        // SAFETY: output has the API-reported capacity and both slices remain alive.
        if unsafe {
            Compress(
                handle,
                input.as_ptr().cast(),
                input.len(),
                output.as_mut_ptr().cast(),
                output.len(),
                &mut written,
            )
        } == 0
        {
            return Err(PublisherError::Tool(format!(
                "MSZIP compression failed: {}",
                win32_last_error()
            )));
        }
        output.truncate(written);
        Ok(output)
    })();
    // SAFETY: handle was successfully created and is closed exactly once.
    unsafe {
        CloseCompressor(handle);
    }
    result
}

#[cfg(windows)]
fn decompress_mszip(input: &[u8]) -> Result<Vec<u8>> {
    validate_mszip_size(input)?;
    use std::ffi::c_void;
    type DecompressorHandle = *mut c_void;

    #[link(name = "cabinet")]
    unsafe extern "system" {
        fn CreateDecompressor(algorithm: u32, options: *const c_void, handle: *mut DecompressorHandle) -> i32;
        fn Decompress(
            handle: DecompressorHandle,
            input: *const c_void,
            input_size: usize,
            output: *mut c_void,
            output_size: usize,
            bytes_written: *mut usize,
        ) -> i32;
        fn CloseDecompressor(handle: DecompressorHandle) -> i32;
    }

    const COMPRESS_ALGORITHM_MSZIP: u32 = 2;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    let mut handle = std::ptr::null_mut();
    // SAFETY: API receives a valid output pointer and null optional options.
    if unsafe { CreateDecompressor(COMPRESS_ALGORITHM_MSZIP, std::ptr::null(), &mut handle) } == 0 {
        return Err(PublisherError::Tool(format!(
            "CreateDecompressor failed: {}",
            win32_last_error()
        )));
    }
    let result = (|| {
        let mut required = 0usize;
        // SAFETY: query mode uses null output and a valid input slice.
        let success = unsafe {
            Decompress(
                handle,
                input.as_ptr().cast(),
                input.len(),
                std::ptr::null_mut(),
                0,
                &mut required,
            )
        };
        if success == 0 && win32_last_error() != ERROR_INSUFFICIENT_BUFFER {
            return Err(PublisherError::Tool(format!(
                "MSZIP size query failed: {}",
                win32_last_error()
            )));
        }
        if required > MAX_MSZIP_SIZE {
            return Err(PublisherError::Invalid(
                "MSZIP decoded payload exceeds the 64 MiB limit".to_owned(),
            ));
        }
        let mut output = vec![0u8; required];
        let mut written = 0usize;
        // SAFETY: output has the API-reported capacity and both slices remain alive.
        if unsafe {
            Decompress(
                handle,
                input.as_ptr().cast(),
                input.len(),
                output.as_mut_ptr().cast(),
                output.len(),
                &mut written,
            )
        } == 0
        {
            return Err(PublisherError::Tool(format!(
                "MSZIP decompression failed: {}",
                win32_last_error()
            )));
        }
        output.truncate(written);
        Ok(output)
    })();
    // SAFETY: handle was successfully created and is closed exactly once.
    unsafe {
        CloseDecompressor(handle);
    }
    result
}

fn validate_mszip_input(input: &[u8]) -> Result<()> {
    if input.is_empty() {
        return Err(PublisherError::Invalid("MSZIP payload must not be empty".to_owned()));
    }
    if input.len() > MAX_MSZIP_SIZE {
        return Err(PublisherError::Invalid(
            "MSZIP payload exceeds the 64 MiB limit".to_owned(),
        ));
    }
    Ok(())
}

fn validate_mszip_size(input: &[u8]) -> Result<()> {
    let size = input
        .get(8..16)
        .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
        .map(u64::from_le_bytes)
        .ok_or_else(|| PublisherError::Invalid("truncated MSZIP header".to_owned()))?;
    if size > MAX_MSZIP_SIZE as u64 {
        return Err(PublisherError::Invalid(
            "MSZIP decoded payload exceeds the 64 MiB limit".to_owned(),
        ));
    }
    if has_legacy_portable_mszip_header(input) {
        return Err(PublisherError::Invalid(
            "legacy portable MSZIP header is not Windows-compatible; rebuild with a fresh --state directory".to_owned(),
        ));
    }
    if has_oversized_mszip_block(input) {
        return Err(PublisherError::Invalid(
            "portable MSZIP block is not Windows-compatible; rebuild with a fresh --state directory".to_owned(),
        ));
    }
    Ok(())
}

fn has_legacy_portable_mszip_header(input: &[u8]) -> bool {
    input.starts_with(&[0x0a, 0x51, 0xe5, 0xc0, 0, 0, 0, 0])
}

fn has_oversized_mszip_block(input: &[u8]) -> bool {
    if input.len() < 24
        || !input.starts_with(&[0x0a, 0x51, 0xe5, 0xc0, 24, 0])
        || input[7] != 2
        || input[20..24] != [0; 4]
    {
        return false;
    }
    let mut remaining = u64::from_le_bytes(input[8..16].try_into().expect("header length checked"));
    let block_size = u64::from(u32::from_le_bytes(
        input[16..20].try_into().expect("header length checked"),
    ));
    if block_size == 0 || block_size > 32 * 1024 {
        return false;
    }
    let mut offset = 24usize;
    while remaining > 0 {
        let Some(length_bytes) = input.get(offset..offset + 4) else {
            return false;
        };
        let length = u32::from_le_bytes(length_bytes.try_into().expect("block length checked"));
        let expected = remaining.min(block_size);
        if length > 32 * 1024 + 12 {
            return true;
        }
        let Ok(length) = usize::try_from(length) else {
            return false;
        };
        let Some(end) = offset.checked_add(4).and_then(|start| start.checked_add(length)) else {
            return false;
        };
        if end > input.len() {
            return false;
        }
        offset = end;
        remaining -= expected;
    }
    false
}

#[cfg(not(windows))]
fn compress_mszip(input: &[u8]) -> Result<Vec<u8>> {
    const HEADER_SIZE: u16 = 24;
    const BLOCK_SIZE: usize = 32 * 1024;
    const SIGNATURE: [u8; 4] = [0x0a, 0x51, 0xe5, 0xc0];

    validate_mszip_input(input)?;

    let mut output = vec![0; usize::from(HEADER_SIZE)];
    output[..4].copy_from_slice(&SIGNATURE);
    output[4..6].copy_from_slice(&HEADER_SIZE.to_le_bytes());
    output[7] = 2;
    output[8..16].copy_from_slice(&(input.len() as u64).to_le_bytes());
    let block_size = input.len().min(BLOCK_SIZE);
    output[16..24].copy_from_slice(&(block_size as u64).to_le_bytes());
    let mut checksum = flate2::Crc::new();
    checksum.update(&output[..6]);
    checksum.update(&output[7..usize::from(HEADER_SIZE)]);
    output[6] = checksum.sum().to_le_bytes()[0];
    for block in input.chunks(BLOCK_SIZE) {
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(block)?;
        let compressed = encoder.finish()?;
        let stored = compressed.len() > block.len() + 5;
        let framed_len = u32::try_from(if stored { block.len() + 7 } else { compressed.len() + 2 })
            .map_err(|_| PublisherError::Invalid("MSZIP compressed block is too large".to_owned()))?;
        output.extend_from_slice(&framed_len.to_le_bytes());
        output.extend_from_slice(b"CK");
        if stored {
            let length = u16::try_from(block.len())
                .map_err(|_| PublisherError::Invalid("MSZIP uncompressed block is too large".to_owned()))?;
            output.push(1);
            output.extend_from_slice(&length.to_le_bytes());
            output.extend_from_slice(&(!length).to_le_bytes());
            output.extend_from_slice(block);
        } else {
            output.extend_from_slice(&compressed);
        }
    }
    Ok(output)
}

#[cfg(not(windows))]
fn decompress_mszip(input: &[u8]) -> Result<Vec<u8>> {
    validate_mszip_size(input)?;
    pinget_core::decompress_mszip_buffer(input)
        .map_err(|error| PublisherError::Invalid(format!("invalid MSZIP version data: {error:#}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comparer_orders_numeric_release_and_special_versions() {
        assert_eq!(compare_winget_versions("1.10.0", "1.9.0"), std::cmp::Ordering::Greater);
        assert_eq!(compare_winget_versions("1.2.0", "1.2"), std::cmp::Ordering::Equal);
        assert_eq!(compare_winget_versions("1.2-rc1", "1.2"), std::cmp::Ordering::Less);
        assert_eq!(compare_winget_versions("< 1.2", "1.2"), std::cmp::Ordering::Less);
        assert_eq!(compare_winget_versions("> 1.2", "1.2"), std::cmp::Ordering::Greater);
        assert_eq!(compare_winget_versions("unknown", "0.1"), std::cmp::Ordering::Less);
        assert_eq!(compare_winget_versions("latest", "99.0"), std::cmp::Ordering::Greater);
    }

    #[test]
    fn schema_scalars_preserve_raw_spelling_in_block_and_flow_yaml() {
        let hash = "1".repeat(64);
        let input = format!(
            "PackageVersion: 1.0\nUnknown: 2024\nFlag: true\nTags: [1.0, 2024, true]\nInstallers:\n- InstallerSha256: {hash}\n  SignatureSha256: {hash}\n  Details: {{MinimumVersion: 2024, DisplayVersion: 1.0}}\nDescription: |\n  InstallerSha256: 123\n"
        );
        let output = serde::de::DeserializeSeed::deserialize(ManifestValue, serde_yaml::Deserializer::from_str(&input))
            .expect("schema-aware YAML");
        let map = output.as_mapping().expect("mapping");
        assert_eq!(optional_string(map, "PackageVersion").as_deref(), Some("1.0"));
        assert_eq!(map_get(map, "Unknown").and_then(Value::as_u64), Some(2024));
        assert_eq!(map_get(map, "Flag").and_then(Value::as_bool), Some(true));
        assert_eq!(
            map_get(map, "Tags").and_then(Value::as_sequence).expect("tags"),
            &["1.0", "2024", "true"].map(|value| Value::String(value.to_owned()))
        );
        let installer = map_get(map, "Installers")
            .and_then(Value::as_sequence)
            .expect("installers")[0]
            .as_mapping()
            .expect("installer");
        assert_eq!(
            optional_string(installer, "InstallerSha256").as_deref(),
            Some(hash.as_str())
        );
        assert_eq!(
            optional_string(installer, "SignatureSha256").as_deref(),
            Some(hash.as_str())
        );
        let details = map_get(installer, "Details")
            .and_then(Value::as_mapping)
            .expect("details");
        assert_eq!(optional_string(details, "MinimumVersion").as_deref(), Some("2024"));
        assert_eq!(optional_string(details, "DisplayVersion").as_deref(), Some("1.0"));
        assert_eq!(
            optional_string(map, "Description").as_deref(),
            Some("InstallerSha256: 123\n")
        );
    }

    #[test]
    fn catalog_terms_use_ascii_nocase_with_ordinal_spelling() {
        let terms = ["tool", "TOOL", "Tool", "", "  ", "é", "É"]
            .map(str::to_owned)
            .into_iter()
            .collect();
        assert_eq!(canonical_terms(terms), vec!["TOOL", "É", "é"]);
    }

    #[test]
    fn unknown_numeric_scalars_keep_number_types_and_canonical_text() {
        let yaml = "[1.0, 0.5, 1e-5, 1e-6, 1e15, 1e16, 1e20, -0.0, 18446744073709551615]";
        let value = serde::de::DeserializeSeed::deserialize(ManifestValue, serde_yaml::Deserializer::from_str(yaml))
            .expect("numbers");
        let json = serde_json::to_string(&CanonicalYaml(&value)).expect("canonical numbers");
        assert_eq!(
            json,
            "[1.0,0.5,0.00001,1e-6,1000000000000000.0,1e+16,1e+20,-0.0,18446744073709551615]"
        );
    }

    #[test]
    fn mszip_declared_size_limit_is_checked_before_allocation() {
        let mut header = [0u8; 24];
        header[8..16].copy_from_slice(&(MAX_MSZIP_SIZE as u64).to_le_bytes());
        assert!(validate_mszip_size(&header).is_ok(), "64 MiB boundary is supported");
        header[8..16].copy_from_slice(&((MAX_MSZIP_SIZE as u64) + 1).to_le_bytes());
        assert!(
            validate_mszip_size(&header).is_err(),
            "over limit must fail without decompression"
        );
        assert!(
            validate_mszip_size(&header[..12]).is_err(),
            "truncated header must fail"
        );
    }

    fn unit_directory(label: &str) -> PathBuf {
        let name = format!(
            ".publisher-unit-{label}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_nanos()
        );
        let directory = std::env::current_dir().expect("cwd").join(name);
        fs::create_dir(&directory).expect("create unit directory");
        directory
    }

    #[test]
    fn future_or_unrelated_state_is_never_initialized_or_mutated() {
        for future in [false, true] {
            let directory = unit_directory("state");
            let path = directory.join("publisher.db");
            let connection = Connection::open(&path).expect("create database");
            connection
                .execute_batch("CREATE TABLE unrelated(value TEXT); INSERT INTO unrelated VALUES('keep');")
                .expect("schema");
            if future {
                connection
                    .execute_batch("PRAGMA user_version=42")
                    .expect("future version");
            }

            drop(connection);
            let original = fs::read(&path).expect("database");
            assert!(open_state(&directory, true).is_err(), "foreign state must be rejected");
            assert_eq!(
                fs::read(&path).expect("database after"),
                original,
                "database bytes must remain unchanged"
            );
            fs::remove_dir_all(directory).expect("cleanup");
        }
    }

    #[test]
    fn legacy_artifact_format_requires_fresh_state_without_migration() {
        let root = unit_directory("legacy");
        let connection = open_state(&root, true).expect("current state");
        connection
            .execute("DELETE FROM metadata WHERE name='artifactFormatVersion'", [])
            .expect("legacy metadata");
        drop(connection);
        let database = fs::read(root.join("publisher.db")).expect("legacy state");
        fs::write(root.join("old-snapshot"), b"preserve").expect("prior artifact");
        let error = open_state(&root, true).expect_err("legacy format must be refused");
        assert!(
            error.to_string().contains("new --state"),
            "actionable fresh-state guidance"
        );
        assert_eq!(
            fs::read(root.join("publisher.db")).expect("unchanged database"),
            database
        );
        assert_eq!(
            fs::read(root.join("old-snapshot")).expect("prior artifact"),
            b"preserve"
        );
        let inventory = Inventory {
            files: BTreeMap::new(),
            manifests: Vec::new(),
        };
        assert_eq!(
            build_identifier(&inventory).expect("identifier"),
            sha256_hex(b"pinget-publisher-state-v2\n{}")
        );
        assert_ne!(
            build_identifier(&inventory).expect("identifier"),
            sha256_hex(b"pinget-publisher-state-v1\n{}")
        );
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn owned_staging_recovery_leaves_sibling_artifacts_untouched() {
        let root = unit_directory("staging");
        let staging = root.join(format!(".staging-{}", "1".repeat(64)));
        fs::create_dir_all(staging.join("feed")).expect("stale staging");
        fs::write(staging.join("feed").join("partial"), b"partial").expect("partial artifact");
        fs::write(root.join("keep"), b"immutable").expect("sibling");
        remove_owned_staging(&staging).expect("recover owned staging");
        assert!(!staging.exists());
        assert_eq!(fs::read(root.join("keep")).expect("sibling"), b"immutable");
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn failed_publication_removes_only_new_files_and_empty_directories() {
        let root = unit_directory("rollback");
        let existing = root.join("existing");
        fs::create_dir(&existing).expect("existing directory");
        fs::write(existing.join("keep"), b"old").expect("existing artifact");
        {
            let mut rollback = PublicationRollback::default();
            let directory = root.join("new").join("nested");
            rollback
                .create_directories(&root, &directory)
                .expect("created directories");
            let path = directory.join("artifact");
            rollback.files.push(path.clone());
            fs::write(path, b"new").expect("new artifact");
        }
        assert!(!root.join("new").exists(), "new directory tree must be removed");
        assert_eq!(fs::read(existing.join("keep")).expect("existing artifact"), b"old");
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[cfg(windows)]
    #[test]
    fn initial_publish_post_copy_failure_cleans_destination_and_allows_retry() {
        let root = unit_directory("initial-publish");
        let input = root.join("input");
        let state = root.join("state");
        let destination = root.join("destination");
        fs::create_dir(&input).expect("manifest input");
        fs::write(
            input.join("package.yaml"),
            concat!(
                "PackageIdentifier: Pinget.Test.InitialRollback\n",
                "PackageVersion: 1.0.0\nPackageLocale: en-US\n",
                "Publisher: Pinget Test\nPackageName: Initial Rollback\n",
                "License: MIT\nShortDescription: Initial publication rollback regression\n",
                "Installers:\n  - Architecture: x64\n    InstallerType: exe\n",
                "    InstallerUrl: https://example.invalid/unused.exe\n",
                "    InstallerSha256: 1111111111111111111111111111111111111111111111111111111111111111\n",
                "ManifestType: singleton\nManifestVersion: 1.9.0\n",
            ),
        )
        .expect("manifest");
        let build_report = build(&BuildOptions {
            input,
            state: state.clone(),
        })
        .expect("build snapshot");
        let metadata: SnapshotMetadata = serde_json::from_slice(
            &fs::read(build_report.snapshot_directory.join("snapshot.json")).expect("snapshot metadata"),
        )
        .expect("snapshot");
        assert!(
            metadata.artifacts.len() >= 2,
            "manifest and version sidecar must be copied"
        );
        let staged_msix = root.join("source2.unsigned.msix");
        let package_report = package(&PackageOptions {
            state: state.clone(),
            build_id: Some(build_report.build_id.clone()),
            msix: staged_msix.clone(),
            name: "Pinget.Test.InitialRollback".to_owned(),
            publisher: "CN=Pinget Initial Rollback Test".to_owned(),
            version: "1.0.0.0".to_owned(),
            destination: Some(destination.clone()),
            signing: None,
        })
        .expect("package unsigned source MSIX");
        assert_eq!(package_report.build_id, build_report.build_id);
        assert_eq!(package_report.index_hash, metadata.index_hash);
        assert!(staged_msix.is_file());
        let options = PublishOptions {
            state: state.clone(),
            destination: destination.clone(),
            build_id: Some(build_report.build_id.clone()),
            msix: Some(staged_msix),
            unsigned_development: true,
            ..Default::default()
        };
        let mut reached_after_copy = false;
        let error = publish_with_hooks(
            &options,
            |feed| {
                reached_after_copy = true;
                for (relative, expected) in &metadata.artifacts {
                    let path = safe_join(feed, relative).expect("copied artifact path");
                    assert!(
                        path.is_file(),
                        "artifact must exist before injected failure: {relative}"
                    );
                    assert_eq!(sha256_hex(&fs::read(path).expect("copied artifact")), *expected);
                }
                assert!(
                    !feed.join(".pinget-publisher.json").exists(),
                    "no ownership marker before promotion"
                );
                assert!(!feed.join("source2.msix").exists(), "no root package before promotion");
                Err(PublisherError::Invalid("injected initial post-copy failure".to_owned()))
            },
            |_, _| {},
        )
        .expect_err("injected post-copy failure");
        assert!(reached_after_copy, "failure must occur after actual verified copies");
        assert!(error.to_string().contains("injected initial post-copy failure"));
        assert_eq!(
            fs::read_dir(&destination).expect("destination").count(),
            0,
            "initial failure must leave no files, directories, marker, package or staging"
        );
        let failed_status = status(&state).expect("state after failure");
        assert_eq!(failed_status.last_published_build_id, None);
        assert!(!failed_status.last_build_published);
        verify(&state, Some(&build_report.build_id), None).expect("snapshot preserved after failure");

        let published = publish(&options).expect("normal initial retry");
        assert!(published.valid);
        assert!(
            !published.reused,
            "retry must perform publication rather than reuse a false commit"
        );
        assert_eq!(published.build_id, build_report.build_id);
        let verified = verify_published_destination(&destination, None, &[]).expect("destination verification");
        assert!(verified.valid);
        assert_eq!(verified.build_id.as_deref(), Some(build_report.build_id.as_str()));
        assert_eq!(
            verified.artifact_count,
            metadata.artifacts.len() + 1,
            "feed artifacts plus root package"
        );
        let published_status = status(&state).expect("published state");
        assert_eq!(
            published_status.last_published_build_id.as_deref(),
            Some(build_report.build_id.as_str())
        );
        assert!(published_status.last_build_published);
        verify(&state, Some(&build_report.build_id), None).expect("snapshot preserved after retry");
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn destination_lock_serializes_independent_publisher_states() {
        let root = unit_directory("lock");
        let destination = root.join("feed");
        let first = acquire_destination_lock(&destination).expect("first lock");
        assert!(
            acquire_destination_lock(&destination).is_err(),
            "same destination must be exclusive"
        );
        assert!(!destination.exists(), "locking must not create a feed");
        drop(first);
        drop(acquire_destination_lock(&destination).expect("released lock"));
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[cfg(not(windows))]
    #[test]
    fn portable_mszip_writer_roundtrips_single_and_multiblock_payloads() {
        for input in [
            b"small sidecar".to_vec(),
            (0..200_000u32)
                .flat_map(|value| format!("  - v: \"{}\"\n", value % 977).into_bytes())
                .collect(),
        ] {
            let compressed = compress_mszip(&input).expect("MSZIP compression");
            assert_eq!(
                pinget_core::decompress_mszip_buffer(&compressed).expect("portable decode"),
                input
            );
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn portable_mszip_writer_matches_native_headers_at_single_and_multiblock_sizes() {
        for (size, native_header) in [
            (1, "0a51e5c018001f0201000000000000000100000000000000"),
            (78_000, "0a51e5c018005202b0300100000000000080000000000000"),
        ] {
            let compressed = compress_mszip(&vec![0; size]).expect("portable MSZIP");
            let actual: String = compressed[..24].iter().map(|byte| format!("{byte:02x}")).collect();
            assert_eq!(actual, native_header, "header for {size} bytes");
        }
    }

    #[test]
    fn mszip_writer_rejects_empty_input_on_every_platform() {
        let error = compress_mszip(&[]).expect_err("empty MSZIP input");
        assert!(error.to_string().contains("must not be empty"), "{error}");
    }

    #[cfg(not(windows))]
    #[test]
    fn portable_mszip_writer_bounds_incompressible_blocks() {
        let mut input = Vec::new();
        for value in 0..1029u32 {
            input.extend_from_slice(&Sha256::digest(value.to_le_bytes()));
        }
        let encoded = compress_mszip(&input).expect("portable MSZIP");
        let framed_length = u32::from_le_bytes(encoded[24..28].try_into().expect("block length"));
        assert_eq!(framed_length, 32 * 1024 + 7);
        assert_eq!(&encoded[28..35], b"CK\x01\x00\x80\xff\x7f");
        assert_eq!(&encoded[35..35 + 32 * 1024], &input[..32 * 1024]);
        assert_eq!(pinget_core::decompress_mszip_buffer(&encoded).expect("decode"), input);
    }

    #[cfg(not(windows))]
    #[test]
    fn publisher_rejects_oversized_portable_block_without_breaking_client_reads() {
        let input: Vec<u8> = (0u8..=u8::MAX).cycle().take(32 * 1024).collect();
        let mut compatible = compress_mszip(&input).expect("portable MSZIP")[..24].to_vec();
        let length = u32::try_from(input.len()).expect("test length") + 12;
        compatible.extend_from_slice(&length.to_le_bytes());
        compatible.extend_from_slice(b"CK");
        for (index, block) in input.chunks(16 * 1024).enumerate() {
            let size = u16::try_from(block.len()).expect("test block length");
            compatible.push(u8::from(index == 1));
            compatible.extend_from_slice(&size.to_le_bytes());
            compatible.extend_from_slice(&(!size).to_le_bytes());
            compatible.extend_from_slice(block);
        }
        assert_eq!(decompress_mszip(&compatible).expect("maximum valid frame"), input);
        let mut legacy = compatible;
        legacy[30 + 5 + 16 * 1024] = 0;
        legacy.extend_from_slice(&[0x03, 0x00]);
        legacy[24..28].copy_from_slice(&(length + 2).to_le_bytes());
        assert_eq!(
            pinget_core::decompress_mszip_buffer(&legacy).expect("legacy client read"),
            input
        );
        let error = decompress_mszip(&legacy).expect_err("oversized publisher block");
        assert!(error.to_string().contains("fresh --state"), "{error}");
    }

    #[test]
    fn publisher_rejects_legacy_portable_header_without_breaking_client_reads() {
        let legacy = b"\x0a\x51\xe5\xc0\x00\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\
                       \x00\x80\x00\x00\x00\x00\x00\x00\x05\x00\x00\x00CK\x5b\x0e\x00";
        assert_eq!(
            pinget_core::decompress_mszip_buffer(legacy).expect("legacy client read"),
            [0xa7]
        );
        let error = decompress_mszip(legacy).expect_err("legacy publisher snapshot");
        assert!(error.to_string().contains("fresh --state"), "{error}");
    }

    #[cfg(windows)]
    #[test]
    fn portable_mszip_decoder_reads_native_compressor_output() {
        let input: Vec<u8> = (0..200_000u32)
            .flat_map(|value| format!("  - v: \"{}\"\n", value % 977).into_bytes())
            .collect();
        let compressed = compress_mszip(&input).expect("native MSZIP");
        assert_eq!(
            pinget_core::decompress_mszip_buffer(&compressed).expect("portable decode"),
            input
        );
    }

    #[test]
    fn recorded_snapshot_requires_matching_input_inventory_and_summary() {
        let connection = Connection::open_in_memory().expect("state");
        connection.execute_batch(STATE_SCHEMA).expect("schema");
        let mut snapshot = SnapshotMetadata {
            schema_version: 1,
            artifact_format_version: PUBLISHER_FORMAT_VERSION,
            build_id: "1".repeat(64),
            profile: PublisherProfile::Windows,
            created_utc: "now".to_owned(),
            manifest_count: 1,
            package_count: 1,
            index_hash: "2".repeat(64),
            inventory: [("input.yaml".to_owned(), "3".repeat(64))].into_iter().collect(),
            artifacts: BTreeMap::new(),
        };
        assert!(
            validate_recorded_snapshot(&connection, &snapshot).is_err(),
            "orphan snapshot rejected"
        );
        connection
            .execute(
                "INSERT INTO builds(id,inventory,summary) VALUES(?1,?2,?3)",
                params![
                    snapshot.build_id,
                    canonical_inventory_json(&snapshot.inventory).expect("inventory"),
                    r#"{"createdUtc":"now","manifestCount":1,"packageCount":1}"#
                ],
            )
            .expect("record");
        validate_recorded_snapshot(&connection, &snapshot).expect("matching snapshot");
        snapshot.inventory.insert("other.yaml".to_owned(), "4".repeat(64));
        assert!(
            validate_recorded_snapshot(&connection, &snapshot).is_err(),
            "different inventory rejected"
        );
        snapshot.inventory.remove("other.yaml");
        snapshot.package_count = 2;
        assert!(
            validate_recorded_snapshot(&connection, &snapshot).is_err(),
            "different summary rejected"
        );
    }

    #[test]
    fn shared_tag_rows_use_nocase_and_minimum_spelling_across_packages() {
        let connection = Connection::open_in_memory().expect("index");
        connection.execute_batch(INDEX_SCHEMA).expect("schema");
        insert_terms(&connection, "tags2", "tag", "tags2_map", "tag", 1, &["tool".to_owned()]).expect("first tag");
        insert_terms(&connection, "tags2", "tag", "tags2_map", "tag", 2, &["TOOL".to_owned()]).expect("second tag");
        let tags: Vec<String> = connection
            .prepare("SELECT tag FROM tags2")
            .expect("query")
            .query_map([], |row| row.get(0))
            .expect("rows")
            .collect::<std::result::Result<_, _>>()
            .expect("tags");
        assert_eq!(tags, vec!["TOOL"]);
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM tags2_map", [], |row| row.get(0))
            .expect("maps");
        assert_eq!(count, 2, "both packages retain the same shared row");
    }

    #[cfg(windows)]
    #[test]
    fn package_and_publish_enforce_msix_disjointness_canonical_manifest_and_signing_mode() {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = unit_directory("package-publish-guards");
        let _cleanup = Cleanup(root.clone());
        let input = root.join("input");
        let state = root.join("state");
        let destination = root.join("destination");
        fs::create_dir(&input).expect("manifest input");
        fs::write(
            input.join("package.yaml"),
            concat!(
                "PackageIdentifier: Pinget.Test.Guards\n",
                "PackageVersion: 1.0.0\nPackageLocale: en-US\n",
                "Publisher: Pinget Test\nPackageName: Guards\n",
                "License: MIT\nShortDescription: Package and publish guard tests\n",
                "Installers:\n  - Architecture: x64\n    InstallerType: exe\n",
                "    InstallerUrl: https://example.invalid/unused.exe\n",
                "    InstallerSha256: 1111111111111111111111111111111111111111111111111111111111111111\n",
                "ManifestType: singleton\nManifestVersion: 1.9.0\n",
            ),
        )
        .expect("manifest");
        let build_report = build(&BuildOptions {
            input,
            state: state.clone(),
        })
        .expect("build snapshot");

        // `--msix` must not overlap `--state` or `--destination` or point to a directory.
        for bad_msix in [state.join("source2.msix"), destination.join("source2.msix")] {
            let err = package(&PackageOptions {
                state: state.clone(),
                build_id: Some(build_report.build_id.clone()),
                msix: bad_msix,
                name: "Pinget.Test.Guards".to_owned(),
                publisher: "CN=Pinget Guards".to_owned(),
                version: "1.0.0.0".to_owned(),
                destination: Some(destination.clone()),
                signing: None,
            })
            .expect_err("overlapping msix path must fail");
            assert!(err.to_string().contains("overlap"), "{err}");
        }
        let existing_dir = root.join("msix-dir");
        fs::create_dir(&existing_dir).expect("dir");
        assert!(
            package(&PackageOptions {
                state: state.clone(),
                build_id: Some(build_report.build_id.clone()),
                msix: existing_dir,
                name: "Pinget.Test.Guards".to_owned(),
                publisher: "CN=Pinget Guards".to_owned(),
                version: "1.0.0.0".to_owned(),
                destination: None,
                signing: None,
            })
            .is_err()
        );

        let staged = root.join("staged").join("source2.msix");
        let pkg_report = package(&PackageOptions {
            state: state.clone(),
            build_id: Some(build_report.build_id.clone()),
            msix: staged.clone(),
            name: "Pinget.Test.Guards".to_owned(),
            publisher: "CN=Pinget Guards".to_owned(),
            version: "01.0.0.0".to_owned(),
            destination: Some(destination.clone()),
            signing: None,
        })
        .expect("package");
        assert_eq!(pkg_report.package_version, "1.0.0.0");

        // Injecting `AppxSignature.p7x` into an MSIX passed with `--unsigned-development` must fail.
        let fake_signed = root.join("fake-signed.msix");
        {
            let mut reader = ZipArchive::new(File::open(&staged).expect("open staged")).expect("zip");
            let mut writer = zip::ZipWriter::new(File::create(&fake_signed).expect("create fake signed"));
            let zip_opts = zip::write::SimpleFileOptions::default();
            for idx in 0..reader.len() {
                let mut entry = reader.by_index(idx).expect("entry");
                let mut buf = Vec::new();
                entry.read_to_end(&mut buf).expect("read");
                writer.start_file(entry.name(), zip_opts).expect("start");
                writer.write_all(&buf).expect("write");
            }
            writer.start_file("AppxSignature.p7x", zip_opts).expect("sig");
            writer.write_all(b"PKCX").expect("sig bytes");
            writer.finish().expect("finish");
        }
        let signed_in_unsigned_err = publish(&PublishOptions {
            state: state.clone(),
            build_id: Some(build_report.build_id.clone()),
            destination: destination.clone(),
            msix: Some(fake_signed.clone()),
            unsigned_development: true,
            ..Default::default()
        })
        .expect_err("signed MSIX must be rejected in unsigned-development mode");
        assert!(
            signed_in_unsigned_err.to_string().contains("--unsigned-development"),
            "{signed_in_unsigned_err}"
        );
        assert!(!destination.exists());

        // Non-canonical `Version="01.0.0.0"` inside `AppxManifest.xml` must be rejected by `publish`.
        let non_canonical = root.join("non-canonical.msix");
        {
            let mut files = appx_assets("Pinget.Test.Guards", "CN=Pinget Guards", "01.0.0.0").expect("assets");
            let index_bytes = fs::read(build_report.snapshot_directory.join("Public/index.db")).expect("index");
            files.push(("Public/index.db".to_owned(), index_bytes));
            fs::write(&non_canonical, msix::write_package(&files).expect("msix")).expect("write");
        }
        let non_canonical_err = publish(&PublishOptions {
            state: state.clone(),
            build_id: Some(build_report.build_id.clone()),
            destination: destination.clone(),
            msix: Some(non_canonical),
            unsigned_development: true,
            ..Default::default()
        })
        .expect_err("non-canonical manifest version must fail");
        assert!(
            non_canonical_err.to_string().contains("canonical"),
            "{non_canonical_err}"
        );

        // Valid unsigned publish succeeds, and tampering `destination/source2.msix` to include a
        // signature fails `verify_published_destination` even if its hash is updated in the marker.
        publish(&PublishOptions {
            state: state.clone(),
            build_id: Some(build_report.build_id),
            destination: destination.clone(),
            msix: Some(staged),
            unsigned_development: true,
            ..Default::default()
        })
        .expect("valid unsigned publish");
        fs::copy(&fake_signed, destination.join("source2.msix")).expect("tamper msix");
        let mut marker = read_owner_marker(&destination.join(".pinget-publisher.json"))
            .expect("read marker")
            .expect("marker");
        marker.artifacts.insert(
            "source2.msix".to_owned(),
            sha256_hex(&fs::read(&fake_signed).expect("bytes")),
        );
        replace_owner_marker(&destination, &marker).expect("write tampered marker");
        let tampered_verify = verify_published_destination(&destination, None, &[])
            .expect_err("unsigned destination with signed MSIX must fail verification");
        assert!(tampered_verify.to_string().contains("signed"), "{tampered_verify}");

        // Interrupted first publication marker (`pendingCommit: { previous: null }`) is allowed in
        // `package --destination` pre-flight without mutating the destination.
        let interrupted_dest = root.join("interrupted-first");
        fs::create_dir(&interrupted_dest).expect("interrupted dir");
        let uncommitted_marker = OwnerMarker {
            schema_version: 1,
            owner: "Pinget.Publisher".to_owned(),
            package_name: "Pinget.Test.Other".to_owned(),
            publisher: "CN=Other".to_owned(),
            package_version: "9.9.9.9".to_owned(),
            profile: PublisherProfile::Windows,
            package_file_name: "source2.msix".to_owned(),
            build_id: "0".repeat(64),
            index_hash: "0".repeat(64),
            unsigned_development: true,
            published_utc: "2026-01-01T00:00:00Z".to_owned(),
            artifacts: [("source2.msix".to_owned(), "0".repeat(64))].into_iter().collect(),
            pending_commit: Some(PendingCommit { previous: None }),
        };
        replace_owner_marker(&interrupted_dest, &uncommitted_marker).expect("write uncommitted marker");
        let marker_before = fs::read(interrupted_dest.join(".pinget-publisher.json")).expect("read marker");
        package(&PackageOptions {
            state: state.clone(),
            build_id: Some(pkg_report.build_id.clone()),
            msix: root.join("after-interrupted.msix"),
            name: "Pinget.Test.Guards".to_owned(),
            publisher: "CN=Pinget Guards".to_owned(),
            version: "1.0.0.0".to_owned(),
            destination: Some(interrupted_dest.clone()),
            signing: None,
        })
        .expect("package preflight must allow uncommitted initial marker");
        assert_eq!(
            fs::read(interrupted_dest.join(".pinget-publisher.json")).expect("marker preserved"),
            marker_before
        );

        // Prefixed attribute shadowing (`x:Publisher`), DOCTYPE, and backslash/duplicate ZIP entries fail.
        let shadowed_manifest = br#"<?xml version="1.0" encoding="utf-8"?>
<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"
         xmlns:uap3="http://schemas.microsoft.com/appx/manifest/uap/windows10/3"
         xmlns:x="http://example.invalid/shadow">
  <Identity Name="Pinget.Test.Guards" Publisher="CN=Untrusted" x:Publisher="CN=Pinget Guards" Version="1.0.0.0" />
  <Applications><Application Id="SourceData"><Extensions>
    <uap3:Extension Category="windows.appExtension">
      <uap3:AppExtension Name="com.microsoft.winget.source" Id="IndexDB" PublicFolder="Public" />
    </uap3:Extension>
  </Extensions></Application></Applications>
</Package>"#;
        let shadowed_msix = root.join("shadowed.msix");
        let index_bytes =
            fs::read(state.join("builds").join(&pkg_report.build_id).join("Public/index.db")).expect("index");
        fs::write(
            &shadowed_msix,
            msix::write_package(&[
                ("AppxManifest.xml".to_owned(), shadowed_manifest.to_vec()),
                ("Public/index.db".to_owned(), index_bytes.clone()),
            ])
            .expect("msix"),
        )
        .expect("write shadowed");
        let parsed_shadow = parse_source_msix(&shadowed_msix).expect("parse unprefixed attributes");
        assert_eq!(parsed_shadow.publisher, "CN=Untrusted");

        let doctype_msix = root.join("doctype.msix");
        let doctype_manifest = [b"<!DOCTYPE Package>\n".as_slice(), shadowed_manifest.as_slice()].concat();
        fs::write(
            &doctype_msix,
            msix::write_package(&[
                ("AppxManifest.xml".to_owned(), doctype_manifest),
                ("Public/index.db".to_owned(), index_bytes.clone()),
            ])
            .expect("msix"),
        )
        .expect("write doctype");
        assert!(parse_source_msix(&doctype_msix).is_err());

        let backslash_zip = root.join("backslash.msix");
        {
            let mut zw = zip::ZipWriter::new(File::create(&backslash_zip).expect("zip"));
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("AppxManifest.xml", opts).expect("start");
            zw.write_all(shadowed_manifest).expect("write");
            zw.start_file("Public/index.db", opts).expect("start");
            zw.write_all(&index_bytes).expect("write");
            zw.start_file("Assets\\Logo.png", opts).expect("start");
            zw.write_all(LOGO_PNG).expect("write");
            zw.finish().expect("finish");
        }
        assert!(parse_source_msix(&backslash_zip).is_err());

        fs::remove_dir_all(root).expect("cleanup");
    }
}
