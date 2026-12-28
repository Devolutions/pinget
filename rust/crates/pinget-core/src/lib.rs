#[cfg(test)]
mod github_mirror_tests;
mod homebrew_bottle;
mod homebrew_keg;
mod homebrew_source;
#[cfg(test)]
mod homebrew_source_tests;
#[cfg(test)]
mod homebrew_tests;
mod name_normalization;
#[cfg(test)]
mod portable_payload_tests;
#[cfg(test)]
mod portable_regression_tests;
#[cfg(test)]
mod review_a_tests;
#[cfg(test)]
mod review_c_tests;
#[cfg(test)]
mod source_pinning_tests;
#[cfg(test)]
mod wave10_tests;
#[cfg(test)]
mod wave11_tests;
#[cfg(test)]
mod wave13_tests;
#[cfg(test)]
mod wave14_tests;
#[cfg(test)]
mod wave15_tests;
#[cfg(test)]
mod wave16_tests;
#[cfg(test)]
mod wave17_tests;
#[cfg(test)]
mod wave18_tests;
#[cfg(test)]
mod wave19_tests;
#[cfg(test)]
mod wave1_tests;
#[cfg(test)]
mod wave2_tests;
#[cfg(test)]
mod wave3_tests;
#[cfg(test)]
mod wave4_tests;
#[cfg(test)]
mod wave7_tests;
#[cfg(test)]
mod wave8_tests;
#[cfg(test)]
mod wave9_tests;

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fmt::{Display, Formatter};
use std::fs::{self, OpenOptions};
use std::io::{Cursor, Read, Write};
#[cfg(windows)]
use std::mem::{MaybeUninit, size_of};
#[cfg(windows)]
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration as StdDuration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Duration, Utc};
use reqwest::StatusCode;
use reqwest::blocking::{Client, Response};
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, HeaderMap, HeaderValue, IF_MODIFIED_SINCE,
    IF_NONE_MATCH, IF_RANGE, LAST_MODIFIED, RANGE,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value as JsonValue};
use serde_yaml::{Mapping as YamlMapping, Value as YamlValue};
use sha2::{Digest, Sha256};
use turso::{Builder as SqlBuilder, Connection, Row as SqlRow, Value as SqlValue, params_from_iter};
#[cfg(windows)]
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
#[cfg(windows)]
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
#[cfg(windows)]
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW};
#[cfg(windows)]
use windows_sys::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
#[cfg(windows)]
use winreg::types::{FromRegValue, ToRegValue};
#[cfg(windows)]
use winreg::{RegKey, enums::*};
use zip::ZipArchive;

/// Normalized fields used by WinGet's installed-package identity correlation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogNameNormalization {
    /// Name value used by the v2 `norm_names2` correlation table.
    pub name: String,
    /// Architecture suffix recognized by the normalizer, when present.
    pub architecture: String,
    /// Locale suffix recognized by the normalizer, when present.
    pub locale: String,
}

/// Normalizes a package display name with Pinget's WinGet-compatible algorithm.
#[must_use]
pub fn normalize_catalog_name(value: &str) -> CatalogNameNormalization {
    let normalized = name_normalization::normalize_name(value);
    CatalogNameNormalization {
        name: normalized.name,
        architecture: format!("{:?}", normalized.architecture).to_ascii_lowercase(),
        locale: normalized.locale,
    }
}

/// Normalizes a publisher with Pinget's WinGet-compatible algorithm.
#[must_use]
pub fn normalize_catalog_publisher(value: &str) -> String {
    name_normalization::normalize_publisher(value)
}

const DEFAULT_MARKET: &str = "US";
const DEFAULT_MAX_RESULTS: usize = 50;
const LIST_LOOKUP_MAX_RESULTS: usize = 500;
const PREINDEXED_CANDIDATES: &[&str] = &["source2.msix", "source.msix"];
const DEFAULT_USER_AGENT: &str = "pinget-rs/0.1";
const DEFAULT_PREINDEXED_AUTO_UPDATE_MINUTES: i64 = 15;
const PREINDEXED_REFRESH_RETRY_MINUTES: i64 = 5;
const SYSTEM_WINGET_MIRROR_STORE_FILE_NAME: &str = "system-sources.json";
const SYSTEM_WINGET_MIRROR_EXPORT_STAMP_FILE_NAME: &str = "system-sources.stamp";
const APP_ROOT_ENV_VAR: &str = "PINGET_APPROOT";
const SOURCE_MODE_ENV_VAR: &str = "PINGET_SOURCE_MODE";
const SYSTEM_WINGET_PROGRAM_ENV_VAR: &str = "PINGET_WINGET_PATH";
const SYSTEM_WINGET_MIRROR_AUTO_REFRESH_MINUTES: u64 = 15;
#[cfg(windows)]
const SYSTEM_WINGET_PROGRAM_NAME: &str = "winget.exe";
#[cfg(not(windows))]
const SYSTEM_WINGET_PROGRAM_NAME: &str = "winget";
#[cfg(windows)]
const APPMODEL_PACKAGES_PATH: &str =
    r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages";
#[cfg(windows)]
const PACKAGED_FAMILY_NAME: &str = "Microsoft.DesktopAppInstaller_8wekyb3d8bbwe";
#[cfg(windows)]
const PACKAGED_NAME: &str = "Microsoft.DesktopAppInstaller";
const INSTALLED_STATE_UNSUPPORTED_WARNING: &str =
    "Installed package discovery is not supported on this platform; returning no installed packages.";
const INSTALL_UNSUPPORTED_WARNING: &str =
    "Installing packages is not supported on this platform; no changes were made.";
const REPAIR_UNSUPPORTED_WARNING: &str = "Repairing packages is not supported on this platform; no changes were made.";
const REPAIR_REINSTALL_WARNING: &str =
    "Pinget repair currently re-runs the package install flow for the selected package.";
const UNINSTALL_UNSUPPORTED_WARNING: &str =
    "Uninstalling packages is not supported on this platform; no changes were made.";
#[cfg(windows)]
const WINGET_PACKAGE_NOT_FOUND_EXIT_CODE: i32 = -1978335212;
const SUPPORTED_ADMIN_SETTINGS: &[&str] = &[
    "LocalManifestFiles",
    "BypassCertificatePinningForMicrosoftStore",
    "InstallerHashOverride",
    "LocalArchiveMalwareScanOverride",
    "ProxyCommandLineOptions",
];
/// Cache lifetime for a REST `/information` response without a usable Cache-Control max-age.
const REST_INFORMATION_DEFAULT_MAX_AGE_SECONDS: u64 = 60;
/// Upper bound on the server-supplied Cache-Control max-age for REST `/information` (one day).
const REST_INFORMATION_MAX_AGE_SECONDS: u64 = 86_400;
const REST_SUPPORTED_CONTRACTS: &[&str] = &[
    "1.12.0", "1.10.0", "1.9.0", "1.7.0", "1.6.0", "1.5.0", "1.4.0", "1.1.0", "1.0.0",
];

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum SourceKind {
    #[serde(rename = "PreIndexed", alias = "preIndexed")]
    PreIndexed,
    #[serde(rename = "HomebrewPreIndexed", alias = "homebrewPreIndexed")]
    HomebrewPreIndexed,
    #[serde(rename = "Rest", alias = "rest")]
    Rest,
}

impl Display for SourceKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            SourceKind::PreIndexed => f.write_str("preindexed"),
            SourceKind::HomebrewPreIndexed => f.write_str("homebrew-preindexed"),
            SourceKind::Rest => f.write_str("rest"),
        }
    }
}

impl SourceKind {
    fn is_preindexed(self) -> bool {
        matches!(self, Self::PreIndexed | Self::HomebrewPreIndexed)
    }
}

/// A configured source. Serialized with the same camelCase keys the C# implementation
/// writes to `sources.json`, so both can share one store; the snake_case aliases keep
/// stores written by earlier Rust builds readable.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceRecord {
    pub name: String,
    pub kind: SourceKind,
    pub arg: String,
    pub identifier: String,
    #[serde(default = "default_source_trust_level", alias = "trust_level")]
    pub trust_level: String,
    #[serde(default)]
    pub explicit: bool,
    #[serde(default)]
    pub priority: i32,
    #[serde(default, alias = "last_update")]
    pub last_update: Option<DateTime<Utc>>,
    #[serde(default, alias = "source_version")]
    pub source_version: Option<String>,
    #[serde(default, rename = "eTag", alias = "etag")]
    pub etag: Option<String>,
    #[serde(default, alias = "last_modified")]
    pub last_modified: Option<String>,
    #[serde(default)]
    pub publisher: Option<String>,
    #[serde(default)]
    pub trusted_ca: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cert_thumbprints: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_signing_publisher_ids: Vec<String>,
}

impl SourceRecord {
    /// Returns true if any MSIX code-signing verification or pinning configuration is set on this source.
    #[must_use]
    pub fn has_signing_pins(&self) -> bool {
        !self.cert_thumbprints.is_empty()
            || !self.artifact_signing_publisher_ids.is_empty()
            || self.publisher.as_deref().is_some_and(|value| !value.trim().is_empty())
            || !self.trusted_ca.is_empty()
    }
}

/// Kind of pin selected by automatic code-signing pinning (`source add --auto-pin`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SourceSigningPinKind {
    /// Pinned by leaf code-signing certificate SHA-256 thumbprint.
    CertificateSha256,
    /// Pinned by Azure Artifact Signing durable publisher ID.
    ArtifactSigningPublisherId,
}

/// Optional code-signing pinning configuration for MSIX pre-indexed sources.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceSigningPinOptions {
    /// Pinned leaf code-signing certificate thumbprints (SHA-256 or SHA-1 hex).
    pub cert_thumbprints: Vec<String>,
    /// Pinned Azure Artifact Signing publisher IDs (dotted-decimal or full EKU OID).
    pub artifact_signing_publisher_ids: Vec<String>,
    /// Optional expected MSIX `Identity/@Publisher` distinguished name.
    pub publisher: Option<String>,
    /// Optional explicit TLS and MSIX signing root CA certificate files.
    pub trusted_ca: Vec<PathBuf>,
    /// When true, download and trust-verify the source MSIX immediately and pin its signer automatically.
    pub auto_pin: bool,
}

impl SourceSigningPinOptions {
    /// Returns true if any pin, trust anchor, publisher, or auto-pin option is set.
    #[must_use]
    pub fn has_any(&self) -> bool {
        self.auto_pin
            || !self.cert_thumbprints.is_empty()
            || !self.artifact_signing_publisher_ids.is_empty()
            || self.publisher.is_some()
            || !self.trusted_ca.is_empty()
    }
}

/// Result returned when a source is automatically pinned from its verified MSIX signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceAutoPinResult {
    /// Whether an Azure Artifact Signing publisher ID or a certificate SHA-256 thumbprint was pinned.
    pub pin_kind: SourceSigningPinKind,
    /// The canonical value that was pinned.
    pub pin_value: String,
    /// Verified leaf signer certificate subject distinguished name.
    pub signer_subject: String,
    /// Verified leaf signer certificate SHA-256 thumbprint (lowercase hex).
    pub signer_sha256_thumbprint: String,
    /// Verified leaf signer certificate SHA-1 thumbprint (lowercase hex).
    pub signer_sha1_thumbprint: String,
    /// Verified Azure Artifact Signing publisher ID, when the signer carries an Artifact Signing EKU.
    pub artifact_signing_publisher_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SourceStore {
    sources: Vec<SourceRecord>,
}

struct DownloadedAutoPinBundle {
    pin: SourceAutoPinResult,
    manifest_publisher: String,
    package_bytes: Vec<u8>,
    index_bytes: Vec<u8>,
    source_version: Option<String>,
    headers: HeaderMap,
}

impl Default for SourceStore {
    fn default() -> Self {
        Self {
            sources: vec![
                SourceRecord {
                    name: "winget".to_owned(),
                    kind: SourceKind::PreIndexed,
                    arg: "https://cdn.winget.microsoft.com/cache".to_owned(),
                    identifier: "Microsoft.Winget.Source_8wekyb3d8bbwe".to_owned(),
                    trust_level: "Trusted".to_owned(),
                    explicit: false,
                    priority: 0,
                    last_update: None,
                    source_version: None,
                    etag: None,
                    last_modified: None,
                    publisher: None,
                    trusted_ca: Vec::new(),
                    cert_thumbprints: Vec::new(),
                    artifact_signing_publisher_ids: Vec::new(),
                },
                SourceRecord {
                    name: "msstore".to_owned(),
                    kind: SourceKind::Rest,
                    arg: "https://storeedgefd.dsx.mp.microsoft.com/v9.0".to_owned(),
                    identifier: "StoreEdgeFD".to_owned(),
                    trust_level: "Trusted".to_owned(),
                    explicit: false,
                    priority: 0,
                    last_update: None,
                    source_version: None,
                    etag: None,
                    last_modified: None,
                    publisher: None,
                    trusted_ca: Vec::new(),
                    cert_thumbprints: Vec::new(),
                    artifact_signing_publisher_ids: Vec::new(),
                },
            ],
        }
    }
}

/// Options for embedding the WinGet core library in another application.
#[derive(Debug, Clone)]
pub struct RepositoryOptions {
    pub app_root: PathBuf,
    pub user_agent: String,
    pub source_mode: SourceMode,
    pub pre_indexed_source_auto_update_interval: Option<Duration>,
    pub install_progress: Option<fn(&InstallProgress)>,
    pub package_agreements_prompt: Option<fn(&Manifest) -> Result<bool>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceMode {
    Auto,
    Private,
    SystemWingetMirror,
}

impl SourceMode {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "private" => Some(Self::Private),
            "system-winget-mirror" | "systemwingetmirror" => Some(Self::SystemWingetMirror),
            _ => None,
        }
    }

    fn from_env() -> Option<Self> {
        Self::parse(&std::env::var(SOURCE_MODE_ENV_VAR).ok()?)
    }

    fn resolve(from_env: Option<Self>, has_app_root_override: bool) -> Self {
        from_env.unwrap_or(if has_app_root_override {
            Self::Private
        } else {
            Self::Auto
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EffectiveSourceMode {
    Private,
    SystemWingetDirect,
    SystemWingetMirror,
}

impl RepositoryOptions {
    /// Creates library options that keep all persistent state under the supplied root.
    pub fn new(app_root: impl Into<PathBuf>) -> Self {
        Self {
            app_root: app_root.into(),
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            source_mode: SourceMode::Private,
            pre_indexed_source_auto_update_interval: Some(Duration::minutes(DEFAULT_PREINDEXED_AUTO_UPDATE_MINUTES)),
            install_progress: None,
            package_agreements_prompt: None,
        }
    }

    /// Uses the default per-user app-data root that the CLI also uses.
    pub fn for_current_user() -> Result<Self> {
        let source_mode = SourceMode::resolve(SourceMode::from_env(), std::env::var_os(APP_ROOT_ENV_VAR).is_some());
        Ok(Self::new(default_app_root()?).with_source_mode(source_mode))
    }

    /// Overrides the HTTP user-agent sent to source endpoints.
    #[must_use]
    pub fn with_user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = user_agent.into();
        self
    }

    #[must_use]
    pub fn with_source_mode(mut self, source_mode: SourceMode) -> Self {
        self.source_mode = source_mode;
        self
    }

    /// Overrides automatic freshness checks for existing pre-indexed source indexes.
    #[must_use]
    pub fn with_pre_indexed_source_auto_update_interval(mut self, interval: Option<Duration>) -> Self {
        self.pre_indexed_source_auto_update_interval = interval;
        self
    }

    /// Receives coarse install/update phase notifications. Intended for CLIs
    /// and host applications that need to show progress while downloads or
    /// silent installers are running.
    #[must_use]
    pub fn with_install_progress(mut self, progress: fn(&InstallProgress)) -> Self {
        self.install_progress = Some(progress);
        self
    }

    /// Prompts the user to accept package agreements when `--accept-package-agreements`
    /// was not supplied. Intended for interactive CLI sessions.
    #[must_use]
    pub fn with_package_agreements_prompt(mut self, prompt: fn(&Manifest) -> Result<bool>) -> Self {
        self.package_agreements_prompt = Some(prompt);
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct PackageQuery {
    pub query: Option<String>,
    pub id: Option<String>,
    pub name: Option<String>,
    pub moniker: Option<String>,
    pub tag: Option<String>,
    pub command: Option<String>,
    pub source: Option<String>,
    pub count: Option<usize>,
    pub exact: bool,
    pub version: Option<String>,
    pub channel: Option<String>,
    pub locale: Option<String>,
    pub installer_type: Option<String>,
    pub installer_architecture: Option<String>,
    pub platform: Option<String>,
    pub os_version: Option<String>,
    pub install_scope: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ListQuery {
    pub query: Option<String>,
    pub id: Option<String>,
    pub name: Option<String>,
    pub moniker: Option<String>,
    pub tag: Option<String>,
    pub command: Option<String>,
    pub product_code: Option<String>,
    pub version: Option<String>,
    pub source: Option<String>,
    pub count: Option<usize>,
    pub exact: bool,
    pub install_scope: Option<String>,
    pub upgrade_only: bool,
    pub include_unknown: bool,
    pub include_pinned: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct SearchMatch {
    pub source_name: String,
    pub source_kind: SourceKind,
    pub id: String,
    pub name: String,
    pub moniker: Option<String>,
    pub version: Option<String>,
    pub channel: Option<String>,
    pub match_criteria: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct SearchResponse {
    pub matches: Vec<SearchMatch>,
    pub warnings: Vec<String>,
    pub truncated: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ListMatch {
    pub name: String,
    pub id: String,
    pub local_id: String,
    pub installed_version: String,
    pub available_version: Option<String>,
    pub source_name: Option<String>,
    pub publisher: Option<String>,
    pub scope: Option<String>,
    pub installer_category: Option<String>,
    pub install_location: Option<String>,
    pub package_family_names: Vec<String>,
    pub product_codes: Vec<String>,
    pub upgrade_codes: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ListResponse {
    pub matches: Vec<ListMatch>,
    pub warnings: Vec<String>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct VersionKey {
    pub version: String,
    pub channel: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct HomebrewFormulaMetadata {
    pub schema_version: u32,
    pub formula: String,
    pub tap: String,
    pub upstream_version: String,
    pub revision: u32,
    pub version_scheme: u32,
    pub aliases: Vec<String>,
    pub old_names: Vec<String>,
    pub keg_only: bool,
    pub bottles: Vec<HomebrewBottleMetadata>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct HomebrewBottleMetadata {
    pub url: String,
    pub sha256: String,
    pub target_os: String,
    pub architecture: String,
    pub bottle_tag: String,
    pub rebuild: u32,
    pub relocation: String,
    pub minimum_os_version: Option<String>,
    pub maximum_os_version: Option<String>,
    pub minimum_glibc: Option<String>,
    pub loader: Option<String>,
}

impl HomebrewBottleMetadata {
    pub fn fixed_cellar_for_tag(tag: &str) -> Option<&'static str> {
        match tag {
            "arm64_sonoma" | "arm64_sequoia" => Some("/opt/homebrew/Cellar"),
            "sonoma" | "sequoia" => Some("/usr/local/Cellar"),
            "x86_64_linux" | "aarch64_linux" => Some("/home/linuxbrew/.linuxbrew/Cellar"),
            _ => None,
        }
    }
}

/// Creates a stable Pinget identifier from the exact Homebrew tap and formula names.
///
/// The formula slug fits WinGet's 32-character segment limit; a digest of the
/// normalized, fully qualified identity distinguishes separators and taps.
pub fn homebrew_package_identifier(tap: &str, formula: &str) -> Result<String> {
    let tap_parts = tap.split('/').collect::<Vec<_>>();
    if tap_parts.len() != 2
        || tap_parts.iter().any(|part| {
            part.trim().is_empty()
                || *part != part.trim()
                || !part.is_ascii()
                || part.chars().any(char::is_whitespace)
                || !part.bytes().any(|byte| byte.is_ascii_alphanumeric())
        })
        || formula.trim().is_empty()
        || formula != formula.trim()
        || !formula.is_ascii()
        || formula.chars().any(char::is_whitespace)
        || !formula.bytes().any(|byte| byte.is_ascii_alphanumeric())
    {
        bail!("Homebrew package identity requires a formula name and fully qualified tap");
    }

    let identity = format!("{tap}/{formula}").to_ascii_lowercase();
    let mut slug = String::new();
    for character in formula.to_ascii_lowercase().chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug
        .trim_matches('-')
        .chars()
        .take(15)
        .collect::<String>()
        .trim_matches('-')
        .to_owned();
    let digest = Sha256::digest(identity.as_bytes());
    let suffix = digest[..8].iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    Ok(format!("Pinget.Homebrew.{slug}-{suffix}"))
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub channel: String,
    pub publisher: Option<String>,
    pub description: Option<String>,
    pub moniker: Option<String>,
    pub package_url: Option<String>,
    pub publisher_url: Option<String>,
    pub publisher_support_url: Option<String>,
    pub license: Option<String>,
    pub license_url: Option<String>,
    pub privacy_url: Option<String>,
    pub author: Option<String>,
    pub copyright: Option<String>,
    pub copyright_url: Option<String>,
    pub release_notes: Option<String>,
    pub release_notes_url: Option<String>,
    pub tags: Vec<String>,
    pub agreements: Vec<PackageAgreement>,
    pub package_dependencies: Vec<String>,
    pub documentation: Vec<Documentation>,
    pub icons: Vec<PackageIcon>,
    pub installers: Vec<Installer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub homebrew: Option<HomebrewFormulaMetadata>,
    // `RequireExplicitUpgrade: true` opts a package out of bulk
    // `pinget upgrade` output (winget parity). Users can still upgrade by
    // explicit `id`. Set at top-level or per-installer; treated as true
    // when any installer asserts it.
    pub require_explicit_upgrade: bool,
}

impl Manifest {
    pub fn icon(&self) -> Option<&PackageIcon> {
        select_best_icon(&self.icons)
    }

    pub fn icon_url(&self) -> Option<&str> {
        self.icon().and_then(|icon| icon.icon_url.as_deref())
    }
}

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct PackageIcon {
    pub icon_url: Option<String>,
    pub icon_file_type: Option<String>,
    pub icon_resolution: Option<String>,
    pub icon_theme: Option<String>,
    pub icon_sha256: Option<String>,
}

impl PackageIcon {
    fn is_empty(&self) -> bool {
        self.icon_url.as_deref().is_none_or(|value| value.trim().is_empty())
            && self
                .icon_file_type
                .as_deref()
                .is_none_or(|value| value.trim().is_empty())
            && self
                .icon_resolution
                .as_deref()
                .is_none_or(|value| value.trim().is_empty())
            && self.icon_theme.as_deref().is_none_or(|value| value.trim().is_empty())
            && self.icon_sha256.as_deref().is_none_or(|value| value.trim().is_empty())
    }
}

fn select_best_icon(icons: &[PackageIcon]) -> Option<&PackageIcon> {
    icons
        .iter()
        .enumerate()
        .filter(|(_, icon)| icon.icon_url.as_deref().is_some_and(|url| !url.trim().is_empty()))
        .max_by(|(left_index, left), (right_index, right)| {
            icon_theme_score(left.icon_theme.as_deref())
                .cmp(&icon_theme_score(right.icon_theme.as_deref()))
                .then_with(|| {
                    icon_resolution_score(left.icon_resolution.as_deref())
                        .cmp(&icon_resolution_score(right.icon_resolution.as_deref()))
                })
                .then_with(|| {
                    icon_file_type_score(left.icon_file_type.as_deref())
                        .cmp(&icon_file_type_score(right.icon_file_type.as_deref()))
                })
                .then_with(|| right_index.cmp(left_index))
        })
        .map(|(_, icon)| icon)
}

fn icon_theme_score(theme: Option<&str>) -> usize {
    match theme {
        None => 1,
        Some(value) if value.trim().is_empty() || value.eq_ignore_ascii_case("default") => 1,
        Some(_) => 0,
    }
}

fn icon_file_type_score(file_type: Option<&str>) -> usize {
    match file_type {
        Some(value) if value.eq_ignore_ascii_case("ico") => 2,
        Some(value) if value.eq_ignore_ascii_case("png") => 1,
        _ => 0,
    }
}

fn icon_resolution_score(resolution: Option<&str>) -> usize {
    let Some(resolution) = resolution else {
        return 0;
    };
    let resolution = resolution.trim();
    let Some(separator) = resolution.find(['x', 'X']) else {
        return 0;
    };
    let (width, height) = resolution.split_at(separator);
    let height = &height[1..];
    let (Ok(width), Ok(height)) = (width.parse::<usize>(), height.parse::<usize>()) else {
        return 0;
    };
    if width == height { width } else { 0 }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Documentation {
    pub label: Option<String>,
    pub url: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PackageAgreement {
    pub label: Option<String>,
    pub text: Option<String>,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Installer {
    pub architecture: Option<String>,
    pub installer_type: Option<String>,
    pub nested_installer_type: Option<String>,
    pub nested_installer_files: Vec<NestedInstallerFile>,
    pub url: Option<String>,
    pub sha256: Option<String>,
    pub product_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msstore_product_identifier: Option<String>,
    pub locale: Option<String>,
    pub scope: Option<String>,
    pub release_date: Option<String>,
    pub package_family_name: Option<String>,
    pub upgrade_code: Option<String>,
    pub platforms: Vec<String>,
    pub minimum_os_version: Option<String>,
    pub switches: InstallerSwitches,
    pub commands: Vec<String>,
    pub package_dependencies: Vec<String>,
    pub require_explicit_upgrade: bool,
    /// Non-zero installer exit codes the manifest declares as success
    /// (`InstallerSuccessCodes`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub installer_success_codes: Vec<i64>,
    /// Manifest `ExpectedReturnCodes` entries (code + `ReturnResponse`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub expected_return_codes: Vec<ExpectedReturnCode>,
    /// `DownloadCommandProhibited`: `download` must refuse this installer (WinGet
    /// `APPINSTALLER_CLI_ERROR_DOWNLOAD_COMMAND_PROHIBITED`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub download_command_prohibited: bool,
    /// `Markets.AllowedMarkets`: when non-empty, only these markets may use the installer.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_markets: Vec<String>,
    /// `Markets.ExcludedMarkets`: markets that may not use the installer (ignored when
    /// `allowed_markets` is set, as in WinGet).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub excluded_markets: Vec<String>,
    /// `UnsupportedOSArchitectures`: OS architectures the installer must not run on.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unsupported_os_architectures: Vec<String>,
    /// `UpgradeBehavior` (`install`, `uninstallPrevious` or `deny`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upgrade_behavior: Option<String>,
    /// Every dependency kind the installer declares (root `Dependencies` are inherited only
    /// when the installer declares none of any kind, as in WinGet).
    #[serde(skip_serializing_if = "InstallerDependencies::is_empty")]
    pub dependencies: InstallerDependencies,
    /// `AppsAndFeaturesEntries`: the ARP identities the installer writes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub apps_and_features_entries: Vec<AppsAndFeaturesEntry>,
}

/// The `Dependencies` an installer declares.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct InstallerDependencies {
    pub windows_features: Vec<String>,
    pub windows_libraries: Vec<String>,
    pub package_dependencies: Vec<PackageDependency>,
    pub external_dependencies: Vec<String>,
}

impl InstallerDependencies {
    /// True when no dependency of any kind is declared (the negation of WinGet `DependencyList::HasAny`).
    pub fn is_empty(&self) -> bool {
        self.windows_features.is_empty()
            && self.windows_libraries.is_empty()
            && self.package_dependencies.is_empty()
            && self.external_dependencies.is_empty()
    }
}

/// One `Dependencies.PackageDependencies` entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct PackageDependency {
    pub package_identifier: String,
    /// `MinimumVersion`, kept as the manifest's original text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum_version: Option<String>,
}

/// One `AppsAndFeaturesEntries` entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct AppsAndFeaturesEntry {
    pub display_name: Option<String>,
    pub publisher: Option<String>,
    pub display_version: Option<String>,
    pub product_code: Option<String>,
    pub upgrade_code: Option<String>,
    pub installer_type: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ExpectedReturnCode {
    pub installer_return_code: i64,
    pub return_response: String,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct NestedInstallerFile {
    /// Path to the executable within the extracted archive.
    pub relative_file_path: String,
    /// Optional alias winget exposes for portable invocation. Pinget records it
    /// for parity and uses it during portable installation to create a
    /// `Links\\<alias>.exe` symlink; `Links\\` may also be added to the user PATH.
    pub portable_command_alias: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct InstallerSwitches {
    pub silent: Option<String>,
    pub silent_with_progress: Option<String>,
    pub interactive: Option<String>,
    pub custom: Option<String>,
    pub log: Option<String>,
    pub install_location: Option<String>,
    /// `Upgrade`: appended only when the install updates an existing installation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upgrade: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallerMode {
    Interactive,
    SilentWithProgress,
    Silent,
}

#[derive(Debug, Clone)]
pub struct InstallRequest {
    pub query: PackageQuery,
    pub manifest_path: Option<PathBuf>,
    pub mode: InstallerMode,
    pub log_path: Option<PathBuf>,
    pub custom: Option<String>,
    pub override_args: Option<String>,
    pub install_location: Option<String>,
    pub skip_dependencies: bool,
    pub dependencies_only: bool,
    pub accept_package_agreements: bool,
    pub force: bool,
    pub rename: Option<String>,
    pub uninstall_previous: bool,
    pub ignore_security_hash: bool,
    pub github_mirror: Option<String>,
    pub dependency_source: Option<String>,
    pub no_upgrade: bool,
}

impl InstallRequest {
    pub fn new(query: PackageQuery) -> Self {
        Self {
            query,
            manifest_path: None,
            mode: InstallerMode::SilentWithProgress,
            log_path: None,
            custom: None,
            override_args: None,
            install_location: None,
            skip_dependencies: false,
            dependencies_only: false,
            accept_package_agreements: false,
            force: false,
            rename: None,
            uninstall_previous: false,
            ignore_security_hash: false,
            github_mirror: None,
            dependency_source: None,
            no_upgrade: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct UninstallRequest {
    pub query: PackageQuery,
    pub manifest_path: Option<PathBuf>,
    pub product_code: Option<String>,
    pub mode: InstallerMode,
    pub all_versions: bool,
    pub force: bool,
    pub purge: bool,
    pub preserve: bool,
    pub log_path: Option<PathBuf>,
}

impl UninstallRequest {
    pub fn new(query: PackageQuery) -> Self {
        Self {
            query,
            manifest_path: None,
            product_code: None,
            mode: InstallerMode::SilentWithProgress,
            all_versions: false,
            force: false,
            purge: false,
            preserve: false,
            log_path: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RepairRequest {
    pub query: PackageQuery,
    pub manifest_path: Option<PathBuf>,
    pub product_code: Option<String>,
    pub mode: InstallerMode,
    pub log_path: Option<PathBuf>,
    pub accept_package_agreements: bool,
    pub force: bool,
    pub ignore_security_hash: bool,
}

impl RepairRequest {
    pub fn new(query: PackageQuery) -> Self {
        Self {
            query,
            manifest_path: None,
            product_code: None,
            mode: InstallerMode::SilentWithProgress,
            log_path: None,
            accept_package_agreements: false,
            force: false,
            ignore_security_hash: false,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ShowResult {
    pub package: SearchMatch,
    pub manifest: Manifest,
    pub selected_installer: Option<Installer>,
    pub cached_files: Vec<PathBuf>,
    pub warnings: Vec<String>,
    #[serde(skip_serializing)]
    manifest_documents: JsonValue,
}

impl ShowResult {
    pub fn structured_document(&self) -> JsonValue {
        add_icon_fields_to_structured_document(collapse_structured_document(&self.manifest_documents), &self.manifest)
    }
}

/// Result of a `download` operation. In addition to the resolved installer
/// file on disk, pinget mirrors `winget download` by writing a flattened YAML
/// manifest next to the installer so users get a self-contained snapshot of
/// the package version they downloaded.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DownloadOutput {
    pub manifest: Manifest,
    pub installer_path: PathBuf,
    pub manifest_path: PathBuf,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct VersionsResult {
    pub package: SearchMatch,
    pub versions: Vec<VersionKey>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct CacheWarmResult {
    pub package: SearchMatch,
    pub cached_files: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct SourceUpdateResult {
    pub name: String,
    pub kind: SourceKind,
    /// What the update did, or the error message when `success` is false.
    pub detail: String,
    pub success: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct PinRecord {
    pub package_id: String,
    pub version: String,
    pub source_id: String,
    pub pin_type: PinType,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum PinType {
    Pinning,
    Blocking,
    Gating,
}

impl Display for PinType {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            PinType::Pinning => f.write_str("Pinning"),
            PinType::Blocking => f.write_str("Blocking"),
            PinType::Gating => f.write_str("Gating"),
        }
    }
}

/// Result of an install/uninstall/upgrade operation
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct InstallResult {
    pub package_id: String,
    pub version: String,
    pub installer_path: PathBuf,
    pub installer_type: String,
    pub exit_code: i32,
    pub success: bool,
    pub no_op: bool,
    /// The installer reported success but needs a restart to finish (WinGet `RebootRequired`).
    #[serde(default)]
    pub reboot_required: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum InstallProgress {
    ResolvingManifest,
    ResolvedManifest { package_id: String, version: String },
    CheckingInstalled,
    InstallingDependencies,
    SelectingInstaller,
    DownloadingInstaller { url: String, path: PathBuf },
    VerifyingInstaller { path: PathBuf },
    StartingInstaller { installer_type: String, path: PathBuf },
    WaitingForInstaller { installer_type: String },
    InstallerFinished { exit_code: i32 },
}

impl InstallerSwitches {
    fn with_fallback(&self, fallback: &Self) -> Self {
        Self {
            silent: self.silent.clone().or_else(|| fallback.silent.clone()),
            silent_with_progress: self
                .silent_with_progress
                .clone()
                .or_else(|| fallback.silent_with_progress.clone()),
            interactive: self.interactive.clone().or_else(|| fallback.interactive.clone()),
            custom: self.custom.clone().or_else(|| fallback.custom.clone()),
            log: self.log.clone().or_else(|| fallback.log.clone()),
            install_location: self
                .install_location
                .clone()
                .or_else(|| fallback.install_location.clone()),
            upgrade: self.upgrade.clone().or_else(|| fallback.upgrade.clone()),
        }
    }
}

fn installed_package_discovery_supported() -> bool {
    cfg!(windows)
}

fn package_actions_supported() -> bool {
    cfg!(windows)
}

fn unsupported_action_result(
    package_id: impl Into<String>,
    version: impl Into<String>,
    installer_type: impl Into<String>,
    warning: &str,
) -> InstallResult {
    InstallResult {
        package_id: package_id.into(),
        version: version.into(),
        installer_path: PathBuf::new(),
        installer_type: installer_type.into(),
        exit_code: 0,
        success: true,
        no_op: true,
        reboot_required: false,
        warnings: vec![warning.to_owned()],
    }
}

#[derive(Debug, Clone)]
struct InstalledPackage {
    name: String,
    local_id: String,
    installed_version: String,
    publisher: Option<String>,
    scope: Option<String>,
    installer_category: Option<String>,
    install_location: Option<String>,
    winget_package_identifier: Option<String>,
    winget_source_identifier: Option<String>,
    package_family_names: Vec<String>,
    product_codes: Vec<String>,
    upgrade_codes: Vec<String>,
    correlated: Option<SearchMatch>,
    // True when `installed_version` was rewritten to a catalog Version via
    // versionData.mszyml's aMiV/aMaV range. Such versions compare meaningfully
    // against the catalog's Version; raw ARP DisplayVersions usually don't.
    // Used by dedupe so that, when the same id has both a canonical and a raw
    // install row, we prefer the canonical (e.g. `Microsoft.DotNet.SDK.10`
    // 10.0.108 over the VS-installed 40.10.18029 that doesn't map).
    installed_version_canonical: bool,
    // True when the correlated catalog package's latest version sets
    // `RequireExplicitUpgrade: true`. winget hides those rows from bulk
    // `upgrade`; we mirror that. Users can still upgrade by explicit id.
    correlated_requires_explicit_upgrade: bool,
    // True when the correlated catalog package's latest version has no
    // installer for an architecture the user can actually run. winget
    // hides those from `upgrade`; we mirror that.
    correlated_lacks_compatible_installer: bool,
}

#[derive(Debug, Clone)]
struct LocatedMatch {
    display: SearchMatch,
    source_index: usize,
    locator: MatchLocator,
}

#[derive(Debug)]
struct SearchSourceMatches {
    matches: Vec<LocatedMatch>,
    truncated: bool,
}

#[derive(Debug, Clone)]
struct SourceSearchFailure {
    source_name: String,
    message: String,
}

#[derive(Debug)]
struct SearchLocatedResult {
    matches: Vec<LocatedMatch>,
    warnings: Vec<String>,
    failures: Vec<SourceSearchFailure>,
    truncated: bool,
}

fn single_match_from_located(
    located: SearchLocatedResult,
    report_first_source_failure: bool,
) -> Result<(LocatedMatch, Vec<String>)> {
    if located.matches.is_empty() {
        if report_first_source_failure && let Some(failure) = located.failures.first() {
            bail!("failed to search source '{}': {}", failure.source_name, failure.message);
        }
        bail!("no package matched the supplied query");
    }

    if located.matches.len() > 1 {
        let choices = located
            .matches
            .iter()
            .take(10)
            .map(|item| {
                format!(
                    "{} [{}] ({})",
                    item.display.name, item.display.id, item.display.source_name
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        bail!("multiple packages matched: {choices}");
    }

    Ok((located.matches.into_iter().next().expect("one match"), located.warnings))
}

fn should_retry_show_across_system_winget_sources(
    uses_system_winget_sources: bool,
    query: &PackageQuery,
    located: &SearchLocatedResult,
) -> bool {
    uses_system_winget_sources
        && query
            .source
            .as_deref()
            .is_some_and(|source| source.eq_ignore_ascii_case("winget"))
        && located.matches.is_empty()
        && located.failures.is_empty()
}

#[derive(Debug, Clone)]
enum MatchLocator {
    PreIndexedV1 {
        package_rowid: i64,
    },
    PreIndexedV2 {
        package_rowid: i64,
        package_hash: String,
    },
    Rest {
        package_id: String,
        versions: Vec<VersionKey>,
        package_family_names: Vec<String>,
        product_codes: Vec<String>,
        upgrade_codes: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchSemantics {
    Many,
    Single,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RestInfoCache {
    expires_at: DateTime<Utc>,
    value: RestInformation,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct RestInformation {
    #[serde(rename = "SourceIdentifier")]
    source_identifier: String,
    #[serde(
        rename = "ServerSupportedVersions",
        default,
        deserialize_with = "lenient_string_list"
    )]
    server_supported_versions: Vec<String>,
    #[serde(
        rename = "RequiredPackageMatchFields",
        default,
        deserialize_with = "lenient_string_list"
    )]
    required_package_match_fields: Vec<String>,
    #[serde(
        rename = "UnsupportedPackageMatchFields",
        default,
        deserialize_with = "lenient_string_list"
    )]
    unsupported_package_match_fields: Vec<String>,
    #[serde(
        rename = "RequiredQueryParameters",
        default,
        deserialize_with = "lenient_string_list"
    )]
    required_query_parameters: Vec<String>,
    #[serde(
        rename = "UnsupportedQueryParameters",
        default,
        deserialize_with = "lenient_string_list"
    )]
    unsupported_query_parameters: Vec<String>,
}

/// A JSON string array read the way WinGet's `GetRawStringArrayFromJsonNode` does: `null`
/// or a non-array is empty and non-string items are skipped, so an optional `/information`
/// field sent as `null` does not make the whole source unusable.
fn lenient_string_list<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match Option::<JsonValue>::deserialize(deserializer)? {
        Some(JsonValue::Array(items)) => items
            .into_iter()
            .filter_map(|item| match item {
                JsonValue::String(value) => Some(value),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    })
}

#[derive(Debug, Clone, Deserialize)]
struct PackageVersionDataDocument {
    #[serde(rename = "vD", default)]
    versions: Vec<PackageVersionDataEntry>,
}

#[derive(Debug, Clone, Deserialize)]
struct PackageVersionDataEntry {
    #[serde(rename = "v")]
    version: String,
    #[serde(rename = "rP")]
    manifest_relative_path: String,
    #[serde(rename = "s256H")]
    manifest_hash: String,
    // ARP version range covered by this catalog version. WinGet writes these
    // into versionData.mszyml so an installed ARP DisplayVersion (which may be
    // an MSI build number with no relation to the catalog Version) can be
    // mapped back to the catalog Version it corresponds to.
    #[serde(rename = "aMiV", default)]
    arp_min_version: Option<String>,
    #[serde(rename = "aMaV", default)]
    arp_max_version: Option<String>,
}

pub struct Repository {
    app_root: PathBuf,
    user_agent: String,
    client: Client,
    store: SourceStore,
    source_mode: EffectiveSourceMode,
    install_progress: Option<fn(&InstallProgress)>,
    package_agreements_prompt: Option<fn(&Manifest) -> Result<bool>>,
    pre_indexed_source_auto_update_interval: Option<Duration>,
    preindexed_refresh_attempts: HashMap<String, PreindexedRefreshAttempt>,
}

#[derive(Debug, Clone)]
struct PreindexedRefreshAttempt {
    attempted_at: DateTime<Utc>,
    succeeded: bool,
}

#[derive(Debug, Clone, Default)]
struct PreindexedRefreshOutcome {
    attempted: bool,
    reused_recent_attempt: bool,
    error: Option<String>,
}

struct PreindexedOpenConnection {
    connection: Connection,
    refresh: PreindexedRefreshOutcome,
}

#[derive(Debug)]
struct MissingPackageVersionError {
    package_id: String,
    source_name: String,
    requested_version: String,
    requested_channel: Option<String>,
}

impl Display for MissingPackageVersionError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let channel = self
            .requested_channel
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(|value| format!(" with channel '{value}'"))
            .unwrap_or_default();
        write!(
            f,
            "Version '{}'{} was not found for package '{}' in source '{}'.",
            self.requested_version, channel, self.package_id, self.source_name
        )
    }
}

impl std::error::Error for MissingPackageVersionError {}

fn preindexed_refresh_locks() -> &'static RwLock<HashMap<String, Arc<Mutex<()>>>> {
    static LOCKS: OnceLock<RwLock<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(|| RwLock::new(HashMap::new()))
}

impl Repository {
    /// Opens the repository with the default per-user CLI storage layout.
    pub fn open() -> Result<Self> {
        Self::open_with_options(RepositoryOptions::for_current_user()?)
    }

    /// Opens the repository with explicit hosting options for library consumers.
    pub fn open_with_options(options: RepositoryOptions) -> Result<Self> {
        ensure_app_dirs(&options.app_root)?;
        let (source_mode, store) = load_effective_source_store(&options.app_root, options.source_mode)?;
        let client = Client::builder()
            .user_agent(&options.user_agent)
            .timeout(StdDuration::from_secs(30 * 60))
            .build()
            .context("failed to build HTTP client")?;
        Ok(Self {
            app_root: options.app_root,
            user_agent: options.user_agent,
            client,
            store,
            source_mode,
            install_progress: options.install_progress,
            package_agreements_prompt: options.package_agreements_prompt,
            pre_indexed_source_auto_update_interval: options.pre_indexed_source_auto_update_interval,
            preindexed_refresh_attempts: HashMap::new(),
        })
    }

    fn uses_system_winget_sources(&self) -> bool {
        self.source_mode != EffectiveSourceMode::Private
    }

    fn mirrors_system_winget_sources(&self) -> bool {
        self.source_mode == EffectiveSourceMode::SystemWingetMirror
    }

    fn emit_install_progress(&self, progress: InstallProgress) {
        if let Some(callback) = self.install_progress {
            callback(&progress);
        }
    }

    pub fn app_root(&self) -> &Path {
        &self.app_root
    }

    pub fn list_sources(&self) -> Vec<SourceRecord> {
        self.store.sources.clone()
    }

    pub fn add_source(&mut self, name: &str, arg: &str, kind: SourceKind) -> Result<()> {
        self.add_source_with_metadata(name, arg, kind, None, false, 0)
    }

    pub fn add_source_with_metadata(
        &mut self,
        name: &str,
        arg: &str,
        kind: SourceKind,
        trust_level: Option<&str>,
        explicit: bool,
        priority: i32,
    ) -> Result<()> {
        let _ = self.add_source_with_signing_pins(name, arg, kind, trust_level, explicit, priority, None)?;
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors add_source_with_metadata parameters plus optional signing pins"
    )]
    pub fn add_source_with_signing_pins(
        &mut self,
        name: &str,
        arg: &str,
        kind: SourceKind,
        trust_level: Option<&str>,
        explicit: bool,
        priority: i32,
        signing_pins: Option<&SourceSigningPinOptions>,
    ) -> Result<Option<SourceAutoPinResult>> {
        self.add_source_with_signing_pins_inner(name, arg, kind, trust_level, explicit, priority, signing_pins, true)
    }

    #[cfg(test)]
    #[expect(
        clippy::too_many_arguments,
        reason = "test seam mirroring add_source_with_signing_pins"
    )]
    pub(crate) fn add_source_with_signing_pins_unvalidated(
        &mut self,
        name: &str,
        arg: &str,
        kind: SourceKind,
        trust_level: Option<&str>,
        explicit: bool,
        priority: i32,
        signing_pins: Option<&SourceSigningPinOptions>,
    ) -> Result<Option<SourceAutoPinResult>> {
        self.add_source_with_signing_pins_inner(name, arg, kind, trust_level, explicit, priority, signing_pins, false)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper backing add_source_with_signing_pins"
    )]
    fn add_source_with_signing_pins_inner(
        &mut self,
        name: &str,
        arg: &str,
        kind: SourceKind,
        trust_level: Option<&str>,
        explicit: bool,
        priority: i32,
        signing_pins: Option<&SourceSigningPinOptions>,
        validate_url: bool,
    ) -> Result<Option<SourceAutoPinResult>> {
        let default_pins = SourceSigningPinOptions::default();
        let pins = signing_pins.unwrap_or(&default_pins);
        if kind == SourceKind::Rest && pins.has_any() {
            bail!(
                "Code signing pinning is only supported for MSIX pre-indexed sources (Microsoft.PreIndexed.Package and Pinget.PreIndexed.Homebrew)."
            );
        }
        if pins.auto_pin && (!pins.cert_thumbprints.is_empty() || !pins.artifact_signing_publisher_ids.is_empty()) {
            bail!("Do not combine --auto-pin with explicit --cert-thumbprint or --artifact-signing-publisher-id.");
        }

        let mut cert_thumbprints = homebrew_source::normalize_cert_thumbprints(&pins.cert_thumbprints)?;
        let mut artifact_signing_publisher_ids =
            homebrew_source::normalize_artifact_signing_publisher_ids(&pins.artifact_signing_publisher_ids)?;
        let mut publisher = match pins.publisher.as_deref() {
            Some(value) => Some(homebrew_source::normalize_publisher(value)?),
            None => None,
        };
        let trusted_ca = homebrew_source::normalize_trusted_ca(&pins.trusted_ca)?;

        let normalized_arg = if kind == SourceKind::HomebrewPreIndexed {
            if cfg!(windows) {
                bail!("Homebrew sources are only supported on native macOS and Linux clients.");
            }
            if self.uses_system_winget_sources() {
                bail!("Homebrew sources require Pinget's private source store, not WinGet source management.");
            }
            if trust_level.is_some() || explicit || priority != 0 {
                bail!("--trust-level, --explicit, and priority are not supported for Pinget Homebrew sources.");
            }
            if publisher.is_none() && !pins.auto_pin {
                bail!("Homebrew static sources require an expected publisher or --auto-pin.");
            }
            if validate_url {
                validate_homebrew_source_base_url(arg)?;
            }
            arg.trim().trim_end_matches('/').to_owned()
        } else {
            if validate_url {
                validate_source_argument(arg)?;
            }
            arg.to_owned()
        };

        if self.source_mode == EffectiveSourceMode::SystemWingetDirect && pins.has_any() {
            bail!(
                "Code signing pins require Pinget's private or mirrored source store, not direct system WinGet source management."
            );
        }

        if !self.uses_system_winget_sources() {
            if self.store.sources.iter().any(|s| s.name.eq_ignore_ascii_case(name)) {
                bail!("A source with name '{name}' already exists.");
            }
            if self
                .store
                .sources
                .iter()
                .any(|s| same_source_argument(&s.arg, &normalized_arg))
            {
                bail!("A source with argument '{arg}' already exists.");
            }
        }

        let normalized_trust_level = if kind == SourceKind::HomebrewPreIndexed {
            "Trusted".to_owned()
        } else {
            normalize_source_trust_level(trust_level)?
        };

        let auto_pin_bundle = if pins.auto_pin {
            let bundle = self.download_and_auto_pin_source(&normalized_arg, kind, publisher.as_deref(), &trusted_ca)?;
            match bundle.pin.pin_kind {
                SourceSigningPinKind::ArtifactSigningPublisherId => {
                    artifact_signing_publisher_ids = vec![bundle.pin.pin_value.clone()];
                }
                SourceSigningPinKind::CertificateSha256 => {
                    cert_thumbprints = vec![bundle.pin.pin_value.clone()];
                }
            }
            if kind == SourceKind::HomebrewPreIndexed && publisher.is_none() {
                publisher = Some(bundle.manifest_publisher.clone());
            }
            Some(bundle)
        } else {
            None
        };

        if self.uses_system_winget_sources() {
            system_winget_add_source(name, &normalized_arg, kind, &normalized_trust_level, explicit)?;
            self.refresh_system_winget_sources()?;
            if pins.has_any()
                && let Some(source_index) = self
                    .store
                    .sources
                    .iter()
                    .position(|s| s.name.eq_ignore_ascii_case(name))
            {
                let source = &mut self.store.sources[source_index];
                source.publisher = publisher;
                source.trusted_ca = trusted_ca;
                source.cert_thumbprints = cert_thumbprints;
                source.artifact_signing_publisher_ids = artifact_signing_publisher_ids;
                let pin_result = if let Some(bundle) = auto_pin_bundle {
                    self.persist_verified_source_cache(source_index, &bundle)?;
                    Some(bundle.pin)
                } else {
                    None
                };
                self.save_store()?;
                return Ok(pin_result);
            }
            return Ok(auto_pin_bundle.map(|bundle| bundle.pin));
        }

        let identifier = name.to_owned();
        self.store.sources.push(SourceRecord {
            name: name.to_owned(),
            kind,
            arg: normalized_arg,
            identifier,
            trust_level: normalized_trust_level,
            explicit,
            priority,
            last_update: None,
            source_version: None,
            etag: None,
            last_modified: None,
            publisher,
            trusted_ca,
            cert_thumbprints,
            artifact_signing_publisher_ids,
        });
        let source_index = self.store.sources.len() - 1;
        let pin_result = if let Some(bundle) = auto_pin_bundle {
            self.persist_verified_source_cache(source_index, &bundle)?;
            Some(bundle.pin)
        } else {
            None
        };
        if self.source_mode != EffectiveSourceMode::SystemWingetDirect {
            self.save_store()?;
        }
        Ok(pin_result)
    }

    pub fn add_homebrew_source(
        &mut self,
        name: &str,
        arg: &str,
        publisher: &str,
        trusted_ca: &[PathBuf],
    ) -> Result<()> {
        let pins = SourceSigningPinOptions {
            publisher: Some(publisher.to_owned()),
            trusted_ca: trusted_ca.to_vec(),
            ..Default::default()
        };
        let _ =
            self.add_source_with_signing_pins(name, arg, SourceKind::HomebrewPreIndexed, None, false, 0, Some(&pins))?;
        Ok(())
    }

    pub fn edit_source(&mut self, name: &str, explicit: Option<bool>, trust_level: Option<&str>) -> Result<()> {
        let _ = self.edit_source_with_signing_pins(name, explicit, trust_level, None, false)?;
        Ok(())
    }

    pub fn edit_source_with_signing_pins(
        &mut self,
        name: &str,
        explicit: Option<bool>,
        trust_level: Option<&str>,
        signing_pins: Option<&SourceSigningPinOptions>,
        clear_signing_pins: bool,
    ) -> Result<Option<SourceAutoPinResult>> {
        let default_pins = SourceSigningPinOptions::default();
        let pins = signing_pins.unwrap_or(&default_pins);
        if clear_signing_pins && pins.has_any() {
            bail!("Do not combine --clear-signing-pins with signing pin options.");
        }
        if pins.auto_pin && (!pins.cert_thumbprints.is_empty() || !pins.artifact_signing_publisher_ids.is_empty()) {
            bail!("Do not combine --auto-pin with explicit --cert-thumbprint or --artifact-signing-publisher-id.");
        }
        if self.uses_system_winget_sources()
            && (explicit.is_some() || trust_level.is_some() || !self.mirrors_system_winget_sources())
        {
            bail!("Editing system WinGet sources is not supported by winget source commands.");
        }

        let source_index = self
            .store
            .sources
            .iter()
            .position(|source| source.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| anyhow!("Source '{name}' not found."))?;
        let source_kind = self.store.sources[source_index].kind;
        if source_kind == SourceKind::Rest && (clear_signing_pins || pins.has_any()) {
            bail!(
                "Code signing pinning is only supported for MSIX pre-indexed sources (Microsoft.PreIndexed.Package and Pinget.PreIndexed.Homebrew)."
            );
        }

        let normalized_trust_level = if trust_level.is_some() {
            Some(normalize_source_trust_level(trust_level)?)
        } else {
            None
        };

        let mut auto_pin_result = None;
        let mut pins_changed = false;

        if clear_signing_pins {
            let source = &mut self.store.sources[source_index];
            source.cert_thumbprints.clear();
            source.artifact_signing_publisher_ids.clear();
            pins_changed = true;
        } else if pins.auto_pin {
            let effective_trusted_ca = if !pins.trusted_ca.is_empty() {
                homebrew_source::normalize_trusted_ca(&pins.trusted_ca)?
            } else {
                self.store.sources[source_index].trusted_ca.clone()
            };
            let explicit_publisher = match pins.publisher.as_deref() {
                Some(value) => Some(homebrew_source::normalize_publisher(value)?),
                None => None,
            };
            let source_arg = self.store.sources[source_index].arg.clone();
            let bundle = self.download_and_auto_pin_source(
                &source_arg,
                source_kind,
                explicit_publisher.as_deref(),
                &effective_trusted_ca,
            )?;
            {
                let source = &mut self.store.sources[source_index];
                match bundle.pin.pin_kind {
                    SourceSigningPinKind::ArtifactSigningPublisherId => {
                        source.artifact_signing_publisher_ids = vec![bundle.pin.pin_value.clone()];
                        source.cert_thumbprints.clear();
                    }
                    SourceSigningPinKind::CertificateSha256 => {
                        source.cert_thumbprints = vec![bundle.pin.pin_value.clone()];
                        source.artifact_signing_publisher_ids.clear();
                    }
                }
                if !pins.trusted_ca.is_empty() {
                    source.trusted_ca = effective_trusted_ca;
                }
                if let Some(publisher) = explicit_publisher {
                    source.publisher = Some(publisher);
                } else if source_kind == SourceKind::HomebrewPreIndexed {
                    source.publisher = Some(bundle.manifest_publisher.clone());
                }
            }
            self.persist_verified_source_cache(source_index, &bundle)?;
            auto_pin_result = Some(bundle.pin);
        } else if pins.has_any() {
            let cert_thumbprints = if !pins.cert_thumbprints.is_empty() {
                Some(homebrew_source::normalize_cert_thumbprints(&pins.cert_thumbprints)?)
            } else {
                None
            };
            let publisher_ids = if !pins.artifact_signing_publisher_ids.is_empty() {
                Some(homebrew_source::normalize_artifact_signing_publisher_ids(
                    &pins.artifact_signing_publisher_ids,
                )?)
            } else {
                None
            };
            let publisher = match pins.publisher.as_deref() {
                Some(value) => Some(homebrew_source::normalize_publisher(value)?),
                None => None,
            };
            let trusted_ca = if !pins.trusted_ca.is_empty() {
                Some(homebrew_source::normalize_trusted_ca(&pins.trusted_ca)?)
            } else {
                None
            };
            let source = &mut self.store.sources[source_index];
            if let Some(thumbprints) = cert_thumbprints {
                source.cert_thumbprints = thumbprints;
            }
            if let Some(ids) = publisher_ids {
                source.artifact_signing_publisher_ids = ids;
            }
            if let Some(publisher) = publisher {
                source.publisher = Some(publisher);
            }
            if let Some(anchors) = trusted_ca {
                source.trusted_ca = anchors;
            }
            pins_changed = true;
        }

        let source = &mut self.store.sources[source_index];
        if let Some(explicit) = explicit {
            source.explicit = explicit;
        }
        if let Some(trust_level) = normalized_trust_level {
            source.trust_level = trust_level;
        }
        if pins_changed {
            source.etag = None;
            source.last_modified = None;
            source.source_version = None;
        }

        self.save_store()?;
        Ok(auto_pin_result)
    }

    pub fn remove_source(&mut self, name: &str) -> Result<()> {
        if self.uses_system_winget_sources() {
            system_winget_remove_source(name)?;
            self.refresh_system_winget_sources()?;
            return Ok(());
        }

        let idx = self
            .store
            .sources
            .iter()
            .position(|s| s.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| anyhow!("Source '{name}' not found."))?;
        let source = self.store.sources.remove(idx);
        // Clean up cached state for this source
        self.remove_source_caches(&source);
        self.save_store()?;
        Ok(())
    }

    pub fn reset_source(&mut self, name: &str) -> Result<()> {
        if self.uses_system_winget_sources() {
            system_winget_reset_source(name)?;
            self.refresh_system_winget_sources()?;
            return Ok(());
        }

        let idx = self
            .store
            .sources
            .iter()
            .position(|source| source.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| anyhow!("Source '{name}' not found."))?;

        let source = self.store.sources[idx].clone();
        self.remove_source_caches(&source);

        if let Some(default_source) = SourceStore::default()
            .sources
            .into_iter()
            .find(|source| source.name.eq_ignore_ascii_case(name))
        {
            self.store.sources[idx] = default_source;
        } else {
            self.store.sources[idx].last_update = None;
            self.store.sources[idx].source_version = None;
            self.store.sources[idx].etag = None;
            self.store.sources[idx].last_modified = None;
        }

        self.save_store()?;
        Ok(())
    }

    pub fn reset_sources(&mut self) -> Result<()> {
        if self.uses_system_winget_sources() {
            system_winget_reset_sources()?;
            self.refresh_system_winget_sources()?;
            return Ok(());
        }

        // Remove cached state for all current sources
        for source in &self.store.sources {
            self.remove_source_caches(source);
        }
        self.store = SourceStore::default();
        self.save_store()?;
        Ok(())
    }

    pub fn supported_admin_settings() -> &'static [&'static str] {
        SUPPORTED_ADMIN_SETTINGS
    }

    pub fn get_user_settings(&self) -> Result<JsonValue> {
        Ok(JsonValue::Object(load_json_object(&user_settings_path(
            &self.app_root,
        ))?))
    }

    pub fn set_user_settings(&self, user_settings: &JsonValue, merge: bool) -> Result<JsonValue> {
        let update = match user_settings {
            JsonValue::Object(object) => object.clone(),
            _ => bail!("user settings must be a JSON object"),
        };

        let effective = if merge {
            merge_json_objects(&load_json_object(&user_settings_path(&self.app_root))?, &update)
        } else {
            update
        };
        save_json_object(user_settings_path(&self.app_root), &effective)?;
        Ok(JsonValue::Object(effective))
    }

    pub fn test_user_settings(&self, expected: &JsonValue, ignore_not_set: bool) -> Result<bool> {
        let current = self.get_user_settings()?;
        Ok(if ignore_not_set {
            json_contains(&current, expected)
        } else {
            current == *expected
        })
    }

    pub fn get_admin_settings(&self) -> Result<JsonValue> {
        let mut settings = load_json_object(&admin_settings_path(&self.app_root))?;
        for name in SUPPORTED_ADMIN_SETTINGS {
            settings.entry((*name).to_owned()).or_insert(JsonValue::Bool(false));
        }

        Ok(JsonValue::Object(settings))
    }

    /// Admin settings gate security-sensitive arguments, as in WinGet: without them,
    /// `--ignore-security-hash` and `--manifest` are refused rather than silently honored.
    fn ensure_admin_setting_enabled(&self, name: &str, argument: &str) -> Result<()> {
        let enabled = self
            .get_admin_settings()?
            .get(name)
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        if !enabled {
            bail!(
                "{argument} is disabled by policy; an administrator must enable it with 'pinget settings --enable {name}'."
            );
        }
        Ok(())
    }

    fn ensure_hash_override_allowed(&self, ignore_security_hash: bool) -> Result<()> {
        if ignore_security_hash {
            self.ensure_admin_setting_enabled("InstallerHashOverride", "--ignore-security-hash")?;
        }
        Ok(())
    }

    pub fn set_admin_setting(&self, name: &str, enabled: bool) -> Result<()> {
        let normalized = normalize_admin_setting_name(name)?;
        let mut settings = match self.get_admin_settings()? {
            JsonValue::Object(settings) => settings,
            _ => JsonMap::new(),
        };
        settings.insert(normalized.to_owned(), JsonValue::Bool(enabled));
        save_json_object(admin_settings_path(&self.app_root), &settings)
    }

    pub fn reset_admin_setting(&self, name: Option<&str>, reset_all: bool) -> Result<()> {
        if !reset_all && name.is_none() {
            bail!("resetting admin settings requires a setting name or reset-all");
        }

        let mut settings = match self.get_admin_settings()? {
            JsonValue::Object(settings) => settings,
            _ => JsonMap::new(),
        };

        if reset_all {
            for setting_name in SUPPORTED_ADMIN_SETTINGS {
                settings.insert((*setting_name).to_owned(), JsonValue::Bool(false));
            }
        } else {
            settings.insert(
                normalize_admin_setting_name(name.expect("checked above"))?.to_owned(),
                JsonValue::Bool(false),
            );
        }

        save_json_object(admin_settings_path(&self.app_root), &settings)
    }

    pub fn ensure_settings_files(&self) -> Result<()> {
        let user_settings = user_settings_path(&self.app_root);
        if !user_settings.exists() {
            save_json_object(user_settings, &JsonMap::new())?;
        }

        let admin_settings = admin_settings_path(&self.app_root);
        if !admin_settings.exists() {
            let mut values = JsonMap::new();
            for name in SUPPORTED_ADMIN_SETTINGS {
                values.insert((*name).to_owned(), JsonValue::Bool(false));
            }
            save_json_object(admin_settings, &values)?;
        }

        Ok(())
    }

    pub fn update_sources(&mut self, source_name: Option<&str>) -> Result<Vec<SourceUpdateResult>> {
        if self.source_mode == EffectiveSourceMode::SystemWingetDirect {
            return self.update_system_winget_sources(source_name);
        }

        if self.mirrors_system_winget_sources() {
            self.refresh_system_winget_sources()?;
        }

        // Like `winget source update`, updating without a name refreshes every source,
        // explicit ones included; only search resolution skips explicit sources.
        let indexes = match source_name {
            Some(_) => self.resolve_source_indexes(source_name)?,
            None => (0..self.store.sources.len()).collect(),
        };
        let mut results = Vec::new();

        // One failing source must not stop the others or discard their refreshed metadata:
        // record the failure in its result, keep going, and save what succeeded.
        for index in indexes {
            let outcome = match self.store.sources[index].kind {
                SourceKind::PreIndexed => self.update_preindexed(index),
                SourceKind::HomebrewPreIndexed => self.update_homebrew_preindexed(index),
                SourceKind::Rest => self.update_rest(index),
            };
            let (success, detail) = match outcome {
                Ok(detail) => (true, detail),
                Err(error) => (false, format!("{error:#}")),
            };

            results.push(SourceUpdateResult {
                name: self.store.sources[index].name.clone(),
                kind: self.store.sources[index].kind,
                detail,
                success,
            });
        }

        self.save_store()?;
        Ok(results)
    }

    pub fn search(&mut self, query: &PackageQuery) -> Result<SearchResponse> {
        let located = self.search_located(query, SearchSemantics::Many)?;
        Ok(SearchResponse {
            matches: located.matches.into_iter().map(|item| item.display).collect(),
            warnings: located.warnings,
            truncated: located.truncated,
        })
    }

    pub fn search_manifests(&mut self, query: &PackageQuery) -> Result<Vec<JsonValue>> {
        let located = self.search_located(query, SearchSemantics::Many)?;
        let mut structured_documents = Vec::with_capacity(located.matches.len());
        for located in located.matches {
            let (_, manifest_documents, _) = self.manifest_for_match(&located, query)?;
            structured_documents.push(manifest_documents);
        }

        Ok(collapse_structured_documents(&structured_documents))
    }

    pub fn list(&mut self, query: &ListQuery) -> Result<ListResponse> {
        self.list_with_pin_filter(query, true)
    }

    /// Like [`Repository::list`], but never hides upgrade rows because of a
    /// pin. Explicit (named) upgrades use this: the caller evaluates the pin
    /// against the requested target version and reports a pinned package
    /// instead of silently finding nothing to upgrade.
    pub fn list_ignoring_pins(&mut self, query: &ListQuery) -> Result<ListResponse> {
        self.list_with_pin_filter(query, false)
    }

    fn list_with_pin_filter(&mut self, query: &ListQuery, apply_pins: bool) -> Result<ListResponse> {
        if (query.include_unknown || query.include_pinned) && !query.upgrade_only {
            bail!("--include-unknown and --include-pinned require --upgrade-available");
        }
        if query.source.is_some()
            && !query.upgrade_only
            && query.query.is_none()
            && query.id.is_none()
            && query.name.is_none()
            && query.moniker.is_none()
            && query.tag.is_none()
            && query.command.is_none()
        {
            bail!("list --source currently requires a query or explicit filter");
        }

        let source_refresh_warning = self.refresh_system_winget_sources_for_query();

        let has_filter = list_query_needs_available_lookup(query);
        let needs_available = has_filter || query.upgrade_only;

        let mut warnings = Vec::new();
        warnings.extend(source_refresh_warning);
        let native_installed = homebrew_keg::installed_packages(&self.app_root, query.install_scope.as_deref())?;
        if !installed_package_discovery_supported() && native_installed.is_empty() {
            warnings.push(INSTALLED_STATE_UNSUPPORTED_WARNING.to_owned());
        }
        let mut installed = collect_installed_packages(query.install_scope.as_deref())?;
        installed.extend(native_installed);

        // Plain `list` should still correlate installed packages back to their
        // catalog identities so callers see canonical package ids/source names.
        // Available-version lookups and loose name-only enrichment remain gated
        // by `needs_available` below.
        warnings.extend(self.correlate_installed_via_installed_db(&mut installed, query.source.as_deref())?);
        warnings.extend(self.correlate_installed_via_index(&mut installed, query.source.as_deref())?);
        warnings.extend(self.correlate_installed_by_normalized_identity(&mut installed, query.source.as_deref())?);

        if needs_available && has_filter {
            // Filtered lookup: search sources with the user's query for any
            // installed package not already resolved by identity.
            let available_query = package_query_from_list_query(query);
            let located = self.search_located(&available_query, SearchSemantics::Many)?;
            warnings.extend(located.warnings);
            let candidates: Vec<SearchMatch> = located.matches.iter().map(|c| c.display.clone()).collect();
            for package in &mut installed {
                if package.correlated.is_some() {
                    continue;
                }
                if let Some(matched) = correlate_installed_package_from_located(package, &located.matches) {
                    if package.name.starts_with("ms-resource:") && !matched.name.trim().is_empty() {
                        package.name = matched.name.clone();
                    }
                    package.correlated = Some(matched);
                    continue;
                }
                package.correlated =
                    correlate_installed_package(package, &candidates, allow_loose_list_correlation(query));
            }
        } else if needs_available && !query.upgrade_only {
            // Plain unfiltered list: preserve legacy best-effort catalog
            // display/source enrichment. Bulk upgrade avoids this loose
            // name-only pass because winget only upgrades packages correlated
            // through stronger identity/normalization paths.
            warnings.extend(self.correlate_all_installed(&mut installed)?);
        }

        if needs_available {
            // Enrich rows that correlated via the name-based fallback. Those
            // rows skipped the v2-index aMiV/aMaV pass that runs inside
            // `correlate_installed_via_index`, so they still carry the raw
            // ARP DisplayVersion (e.g. `JetBrains Rider 2025.3.0.1` showing
            // build `253.28294.112` instead of the marketing `2025.3.0.1`).
            // Also resolves MSIX placeholder names like
            // `ms-resource:appDisplayName` to the catalog's display name —
            // winget pulls these through Windows.Management.Deployment; the
            // catalog name is the parity-faithful substitute pinget has
            // available without taking a WinRT dependency.
            warnings.extend(self.enrich_correlated_via_index(&mut installed, query.source.as_deref())?);
            warnings.extend(self.resolve_rest_correlated_versions(&mut installed));
        }

        // For `upgrade`, collapse multiple installed entries that map to the
        // same catalog package id (different ARP rows for side-by-side .NET
        // SDKs, several runtime versions of WindowsAppRuntime, the MSIX shim
        // alongside an ARP install of Edge, etc.). Keep the entry with the
        // highest installed_version so the upgrade comparison runs against
        // the user's newest install — matches winget's one-row-per-id output.
        if query.upgrade_only {
            installed = dedupe_correlated_for_upgrade(installed);
        }

        let mut matches = installed
            .into_iter()
            .filter(|package| {
                list_package_matches(package, query)
                    && (!query.upgrade_only || installed_package_matches_upgrade_filter(package, query))
            })
            .collect::<Vec<_>>();

        matches.sort_by(|left, right| {
            list_sort_weight(left)
                .cmp(&list_sort_weight(right))
                .then_with(|| left.name.to_ascii_lowercase().cmp(&right.name.to_ascii_lowercase()))
                .then_with(|| left.local_id.cmp(&right.local_id))
        });

        // Load every pin: source-less pins apply to all sources, and the
        // source match in `find_applicable_pin` is case-insensitive.
        // `--include-pinned` relaxes only Pinning pins; Blocking and Gating
        // pins still apply.
        let pins = if query.upgrade_only && apply_pins {
            self.list_pins(None)?
        } else {
            Vec::new()
        };
        let mut list_matches = matches
            .into_iter()
            .map(|package| list_match_from_installed(package, &self.store.sources))
            .filter(|item| !query.upgrade_only || !upgrade_blocked_by_pin(item, &pins, query.include_pinned))
            .collect::<Vec<_>>();
        if !query.upgrade_only {
            list_matches = suppress_duplicate_available_versions(list_matches);
        }
        let truncated = if let Some(limit) = query.count {
            let was_truncated = list_matches.len() > limit;
            list_matches.truncate(limit);
            was_truncated
        } else {
            false
        };

        Ok(ListResponse {
            matches: list_matches,
            warnings,
            truncated,
        })
    }

    /// For unfiltered upgrade/list, search the entire available index and correlate
    /// against all installed packages. Skips packages already correlated via the
    /// v2 identity tables.
    fn correlate_all_installed(&mut self, installed: &mut [InstalledPackage]) -> Result<Vec<String>> {
        if installed.iter().all(|p| p.correlated.is_some()) {
            return Ok(Vec::new());
        }
        let all_query = PackageQuery {
            query: None,
            id: None,
            name: None,
            moniker: None,
            tag: None,
            command: None,
            source: None,
            count: Some(100_000), // fetch the entire index
            exact: false,
            version: None,
            channel: None,
            locale: None,
            installer_type: None,
            installer_architecture: None,
            platform: None,
            os_version: None,
            install_scope: None,
        };
        let located = self.search_located(&all_query, SearchSemantics::Many)?;
        let candidates: Vec<SearchMatch> = located.matches.into_iter().map(|c| c.display).collect();

        for package in installed.iter_mut() {
            if package.correlated.is_some() {
                continue;
            }
            package.correlated = correlate_installed_package(package, &candidates, true);
        }

        Ok(located.warnings)
    }

    /// Uses winget's per-source installed tracking DB when available. This is
    /// an exact identity signal recorded by winget itself, and it preserves
    /// source order for sources that do not expose a preindexed identity table
    /// such as REST sources.
    fn correlate_installed_via_installed_db(
        &mut self,
        installed: &mut [InstalledPackage],
        requested_source: Option<&str>,
    ) -> Result<Vec<String>> {
        let source_indices = self
            .store
            .sources
            .iter()
            .enumerate()
            .filter(|(_, source)| {
                requested_source
                    .map(|name| source.name.eq_ignore_ascii_case(name))
                    .unwrap_or(true)
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>();

        for source_index in source_indices {
            let source = self.source_clone(source_index);
            let installed_db_path = self.source_installed_db_path(&source);
            if !installed_db_path.exists() {
                continue;
            }

            let connection = Self::open_sqlite_connection(installed_db_path)?;
            if !installed_db_identity_tables_present(&connection)? {
                continue;
            }

            for package in installed.iter_mut() {
                if package.correlated.is_some() {
                    continue;
                }
                let Some((id, name, matched_by)) = lookup_installed_db_identity_match(&connection, package)? else {
                    continue;
                };
                let (id, name, moniker, version) = if source.kind.is_preindexed() {
                    match self
                        .open_preindexed_connection(source_index)
                        .and_then(|index_connection| {
                            let Some(meta) = lookup_v2_metadata_by_id(&index_connection, &id)? else {
                                return Ok((id.clone(), name.clone(), None, None));
                            };
                            let (canonical_installed, anchored_latest) =
                                match self.load_v2_version_data(&source, meta.rowid, &meta.package_hash) {
                                    Ok((entries, _)) => (
                                        map_arp_version_to_catalog(&entries, &package.installed_version)
                                            .or_else(|| {
                                                less_than_latest_arp_anchored_version(
                                                    &entries,
                                                    &package.installed_version,
                                                )
                                            })
                                            .or_else(|| {
                                                greater_than_latest_arp_anchored_version(
                                                    &entries,
                                                    &package.installed_version,
                                                    &meta.latest_version,
                                                )
                                            }),
                                        latest_arp_anchored_version(&entries),
                                    ),
                                    Err(_) => (None, None),
                                };
                            let version = match (&canonical_installed, anchored_latest) {
                                (Some(canonical), _) if is_greater_than_version_marker(canonical) => None,
                                (Some(_), Some(anchored)) => Some(anchored),
                                (Some(_), None) => None,
                                _ => Some(meta.latest_version.clone()),
                            };
                            if let Some(version) = canonical_installed {
                                package.installed_version = version;
                                package.installed_version_canonical = true;
                            }
                            Ok((meta.id, meta.name, meta.moniker, version))
                        }) {
                        Ok(enriched) => enriched,
                        Err(_) => (id, name, None, None),
                    }
                } else {
                    (id, name, None, None)
                };
                package.correlated = Some(SearchMatch {
                    source_name: source.name.clone(),
                    source_kind: source.kind,
                    id,
                    name,
                    moniker,
                    version,
                    channel: None,
                    match_criteria: Some(matched_by.to_owned()),
                });
            }
        }

        Ok(Vec::new())
    }

    /// Rows correlated to a REST source (such as msstore) through that
    /// source's installed.db carry no available version, so they could never
    /// show as upgradeable. Resolve the latest version with an exact-id single
    /// lookup against the source, the same request `search` makes.
    fn resolve_rest_correlated_versions(&mut self, installed: &mut [InstalledPackage]) -> Vec<String> {
        let mut warnings = Vec::new();
        let mut failed_sources = HashSet::new();
        for package in installed.iter_mut() {
            let Some(correlated) = package.correlated.as_mut() else {
                continue;
            };
            if correlated.source_kind != SourceKind::Rest || correlated.version.is_some() {
                continue;
            }
            let Some(source_index) = self
                .store
                .sources
                .iter()
                .position(|source| source.name.eq_ignore_ascii_case(&correlated.source_name))
            else {
                continue;
            };
            if failed_sources.contains(&source_index) {
                continue;
            }
            let query = PackageQuery {
                id: Some(correlated.id.clone()),
                source: Some(correlated.source_name.clone()),
                exact: true,
                ..PackageQuery::default()
            };
            match self.search_source(source_index, &query, SearchSemantics::Single) {
                Ok(found) => {
                    if let Some(hit) = found
                        .matches
                        .into_iter()
                        .find(|candidate| candidate.display.id.eq_ignore_ascii_case(&correlated.id))
                    {
                        correlated.version = hit.display.version;
                        correlated.channel = hit.display.channel;
                    }
                }
                Err(error) => {
                    failed_sources.insert(source_index);
                    warnings.push(format!(
                        "Failed when searching source '{}'; results will not be included: {error:#}",
                        correlated.source_name
                    ));
                }
            }
        }
        warnings
    }

    /// Correlates installed packages against the v2 pre-indexed catalog using
    /// PackageFamilyName / ProductCode / UpgradeCode lookups — winget's
    /// authoritative correlation path. Also rewrites `installed_version` to
    /// the catalog Version whose ARP range covers the ARP DisplayVersion, so
    /// packages whose ARP version is an MSI build number (e.g. .NET SDK,
    /// Python) compare against a meaningful catalog version. Packages without
    /// any of the three identifiers, or whose identifiers don't match a
    /// catalog entry, are left untouched for the name-based fallback.
    fn correlate_installed_via_index(
        &mut self,
        installed: &mut [InstalledPackage],
        requested_source: Option<&str>,
    ) -> Result<Vec<String>> {
        let source_indices: Vec<usize> = self
            .store
            .sources
            .iter()
            .enumerate()
            .filter(|(_, source)| {
                source.kind.is_preindexed()
                    && match requested_source {
                        Some(name) => source.name.eq_ignore_ascii_case(name),
                        None => true,
                    }
            })
            .map(|(index, _)| index)
            .collect();

        for source_index in source_indices {
            let resolved: Vec<(usize, V2PackageMetadata, &'static str)> = {
                let connection = match self.open_preindexed_connection(source_index) {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                if !v2_identity_tables_present(&connection) {
                    continue;
                }
                let mut acc = Vec::new();
                for (idx, package) in installed.iter().enumerate() {
                    if package.correlated.is_some() {
                        continue;
                    }
                    let Some((rowid, by)) = lookup_identity_match_v2(&connection, package)? else {
                        continue;
                    };
                    let Some(meta) = fetch_v2_package_metadata(&connection, rowid)? else {
                        continue;
                    };
                    acc.push((idx, meta, by));
                }
                acc
            };

            let source = self.source_clone(source_index);
            for (idx, meta, by) in resolved {
                let (canonical_installed, anchored_latest) =
                    match self.load_v2_version_data(&source, meta.rowid, &meta.package_hash) {
                        Ok((entries, _)) => (
                            map_arp_version_to_catalog(&entries, &installed[idx].installed_version)
                                .or_else(|| {
                                    less_than_latest_arp_anchored_version(&entries, &installed[idx].installed_version)
                                })
                                .or_else(|| {
                                    greater_than_latest_arp_anchored_version(
                                        &entries,
                                        &installed[idx].installed_version,
                                        &meta.latest_version,
                                    )
                                }),
                            latest_arp_anchored_version(&entries),
                        ),
                        Err(_) => (None, None),
                    };
                // When the installed side was rebased to a catalog Version via
                // aMiV/aMaV, the available side must compare on the same scale:
                // prefer the latest ARP-anchored Version over `latest_version`,
                // which can be an internal/MSI build number (e.g. WinAppRuntime
                // 1.8's `8000.836.2153.0`) that would manufacture a phantom
                // upgrade against an installed canonical like `1.8.6`.
                let available_version = match (&canonical_installed, anchored_latest) {
                    (Some(canonical), _) if is_greater_than_version_marker(canonical) => None,
                    (Some(_), Some(anchored)) => Some(anchored),
                    (Some(_), None) => None,
                    _ => Some(meta.latest_version),
                };
                let installed_pkg = &mut installed[idx];
                installed_pkg.correlated = Some(SearchMatch {
                    source_name: source.name.clone(),
                    source_kind: source.kind,
                    id: meta.id,
                    name: meta.name,
                    moniker: meta.moniker,
                    version: available_version,
                    channel: None,
                    match_criteria: Some(by.to_owned()),
                });
                if let Some(version) = canonical_installed {
                    installed_pkg.installed_version = version;
                    installed_pkg.installed_version_canonical = true;
                }
            }
        }

        Ok(Vec::new())
    }

    /// Mid-tier correlation that mirrors winget's ARP normalization path.
    /// For each installed package without a PFN/PC/UC identity match, the
    /// (DisplayName, Publisher) is run through the NameNormalizer and
    /// intersected against the v2 index's `norm_names2` and
    /// `norm_publishers2` tables. A single resulting `package_rowid`
    /// produces a correlation; ambiguous matches are skipped, matching
    /// winget's empty-Source behavior when normalization can't pick a
    /// winner.
    fn correlate_installed_by_normalized_identity(
        &mut self,
        installed: &mut [InstalledPackage],
        requested_source: Option<&str>,
    ) -> Result<Vec<String>> {
        let source_indices: Vec<usize> = self
            .store
            .sources
            .iter()
            .enumerate()
            .filter(|(_, source)| {
                source.kind.is_preindexed()
                    && match requested_source {
                        Some(name) => source.name.eq_ignore_ascii_case(name),
                        None => true,
                    }
            })
            .map(|(index, _)| index)
            .collect();

        for source_index in source_indices {
            let resolved: Vec<(usize, V2PackageMetadata)> = {
                let connection = match self.open_preindexed_connection(source_index) {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                if !v2_normalized_identity_tables_present(&connection) {
                    continue;
                }
                let mut acc = Vec::new();
                for (idx, pkg) in installed.iter().enumerate() {
                    if pkg.correlated.is_some() {
                        continue;
                    }
                    // MSIX entries belong to the PFN-only path; skipping
                    // here mirrors `correlate_installed_package`'s
                    // hard-block on MSIX (their `ms-resource:` placeholder
                    // names normalize to garbage anyway).
                    if pkg.local_id.starts_with("MSIX\\") {
                        continue;
                    }
                    let Some(publisher) = pkg.publisher.as_deref() else {
                        continue;
                    };
                    let normalized_name = name_normalization::normalize_name(&pkg.name);
                    if normalized_name.name.is_empty() {
                        continue;
                    }
                    let normalized_publisher = name_normalization::normalize_publisher(publisher);
                    if normalized_publisher.is_empty() {
                        continue;
                    }
                    let Some(rowid) =
                        lookup_installed_normalized_identity(&connection, &normalized_name, &normalized_publisher)?
                    else {
                        continue;
                    };
                    let Some(meta) = fetch_v2_package_metadata(&connection, rowid)? else {
                        continue;
                    };
                    acc.push((idx, meta));
                }
                acc
            };

            let source = self.source_clone(source_index);
            for (idx, meta) in resolved {
                let (canonical_installed, anchored_latest) =
                    match self.load_v2_version_data(&source, meta.rowid, &meta.package_hash) {
                        Ok((entries, _)) => (
                            map_arp_version_to_catalog(&entries, &installed[idx].installed_version)
                                .or_else(|| {
                                    less_than_latest_arp_anchored_version(&entries, &installed[idx].installed_version)
                                })
                                .or_else(|| {
                                    greater_than_latest_arp_anchored_version(
                                        &entries,
                                        &installed[idx].installed_version,
                                        &meta.latest_version,
                                    )
                                }),
                            latest_arp_anchored_version(&entries),
                        ),
                        Err(_) => (None, None),
                    };
                let available_version = match (&canonical_installed, anchored_latest) {
                    (Some(canonical), _) if is_greater_than_version_marker(canonical) => None,
                    (Some(_), Some(anchored)) => Some(anchored),
                    (Some(_), None) => None,
                    _ => Some(meta.latest_version),
                };
                let installed_pkg = &mut installed[idx];
                installed_pkg.correlated = Some(SearchMatch {
                    source_name: source.name.clone(),
                    source_kind: source.kind,
                    id: meta.id,
                    name: meta.name,
                    moniker: meta.moniker,
                    version: available_version,
                    channel: None,
                    match_criteria: Some("NormalizedNameAndPublisher".to_owned()),
                });
                if let Some(version) = canonical_installed {
                    installed_pkg.installed_version = version;
                    installed_pkg.installed_version_canonical = true;
                }
            }
        }

        Ok(Vec::new())
    }

    /// Runs after both correlation paths to enrich already-correlated rows
    /// with information that the identity path applies inline but that
    /// name-based correlation skips:
    ///   • The MSIX-placeholder name fix — when an MSIX entry's installed
    ///     name is an unresolved Windows resource string (`ms-resource:...`)
    ///     winget renders the catalog's `PackageName` instead. We do the
    ///     same so display-name comparisons match.
    ///   • The aMiV/aMaV version remap — `JetBrains.Rider` has no
    ///     ProductCode/PFN/UpgradeCode so it correlates by name; without
    ///     this pass its installed version stays as the ARP build number
    ///     `253.28294.112` instead of the catalog Version `2025.3.0.1`.
    fn enrich_correlated_via_index(
        &mut self,
        installed: &mut [InstalledPackage],
        requested_source: Option<&str>,
    ) -> Result<Vec<String>> {
        // Cheap pass first — no SQL required.
        for package in installed.iter_mut() {
            apply_msix_resource_string_name_fix(package);
        }

        // Expensive pass — load versionData for rows whose installed_version
        // wasn't remapped earlier.
        let source_indices: Vec<usize> = self
            .store
            .sources
            .iter()
            .enumerate()
            .filter(|(_, source)| {
                source.kind.is_preindexed()
                    && match requested_source {
                        Some(name) => source.name.eq_ignore_ascii_case(name),
                        None => true,
                    }
            })
            .map(|(index, _)| index)
            .collect();

        for source_index in source_indices {
            let needs: Vec<(usize, V2PackageMetadata)> = {
                let connection = match self.open_preindexed_connection(source_index) {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                if !v2_identity_tables_present(&connection) {
                    continue;
                }
                let mut acc = Vec::new();
                for (idx, pkg) in installed.iter().enumerate() {
                    let Some(candidate) = pkg.correlated.as_ref() else {
                        continue;
                    };
                    // Stay within the source the row was correlated to —
                    // looking up `JetBrains.Rider` in a different catalog
                    // would either miss or pull the wrong package's range.
                    if !candidate
                        .source_name
                        .eq_ignore_ascii_case(&self.store.sources[source_index].name)
                    {
                        continue;
                    }
                    let Some(meta) = lookup_v2_metadata_by_id(&connection, &candidate.id)? else {
                        continue;
                    };
                    acc.push((idx, meta));
                }
                acc
            };

            let source = self.source_clone(source_index);
            for (idx, meta) in needs {
                // Load versionData once: we may need it for both the
                // aMiV/aMaV remap (only if installed_version isn't already
                // canonical) and to locate the latest manifest for the
                // RequireExplicitUpgrade flag.
                let entries = match self.load_v2_version_data(&source, meta.rowid, &meta.package_hash) {
                    Ok((entries, _)) => entries,
                    Err(_) => continue,
                };

                if !installed[idx].installed_version_canonical {
                    let canonical_installed = map_arp_version_to_catalog(&entries, &installed[idx].installed_version)
                        .or_else(|| less_than_latest_arp_anchored_version(&entries, &installed[idx].installed_version))
                        .or_else(|| {
                            greater_than_latest_arp_anchored_version(
                                &entries,
                                &installed[idx].installed_version,
                                &meta.latest_version,
                            )
                        });
                    let anchored_latest = latest_arp_anchored_version(&entries);
                    if let Some(canonical) = canonical_installed {
                        let greater_than_latest = is_greater_than_version_marker(&canonical);
                        installed[idx].installed_version = canonical;
                        installed[idx].installed_version_canonical = true;
                        if let Some(correlated) = installed[idx].correlated.as_mut() {
                            correlated.version = if greater_than_latest { None } else { anchored_latest };
                        }
                    }
                }

                // RequireExplicitUpgrade is set on the installer manifest.
                // winget hides these from bulk `upgrade` (Edge, Steam,
                // Discord and others). Read the manifest of the version the
                // row would upgrade to: versionData is not sorted, so take
                // the entry matching the correlated available version, else
                // the highest version.
                let target_version = installed[idx].correlated.as_ref().and_then(|c| c.version.clone());
                if let Some(latest) = upgrade_target_version_entry(&entries, target_version.as_deref()) {
                    let bytes_result = self.get_cached_source_file(
                        "V2_M",
                        &source,
                        &latest.manifest_relative_path,
                        Some(latest.manifest_hash.as_str()),
                    );
                    if let Ok(bytes) = bytes_result
                        && let Ok(manifest) = parse_yaml_manifest(&bytes.bytes)
                    {
                        installed[idx].correlated_requires_explicit_upgrade = manifest.require_explicit_upgrade;
                        installed[idx].correlated_lacks_compatible_installer =
                            !manifest_has_compatible_installer(&manifest);
                    }
                }
            }
        }

        Ok(Vec::new())
    }

    pub fn search_versions(&mut self, query: &PackageQuery) -> Result<VersionsResult> {
        let (located, warnings) = self.find_single_match_with_semantics(query, SearchSemantics::Many)?;
        let versions = self.versions_for_match(&located, query)?;
        Ok(VersionsResult {
            package: located.display,
            versions,
            warnings,
        })
    }

    pub fn show_versions(&mut self, query: &PackageQuery) -> Result<VersionsResult> {
        let (located, warnings) = self.find_single_match_for_show(query, SearchSemantics::Single)?;
        let versions = self.versions_for_match(&located, query)?;
        Ok(VersionsResult {
            package: located.display,
            versions,
            warnings,
        })
    }

    pub fn show(&mut self, query: &PackageQuery) -> Result<ShowResult> {
        let (located, warnings) = self.find_single_match_for_show(query, SearchSemantics::Single)?;
        let (manifest, manifest_documents, cached_files) = self.manifest_for_match(&located, query)?;
        let selected_installer = select_installer(&manifest.installers, query);

        Ok(ShowResult {
            package: located.display,
            manifest,
            selected_installer,
            cached_files,
            warnings,
            manifest_documents,
        })
    }

    pub fn warm_cache(&mut self, query: &PackageQuery) -> Result<CacheWarmResult> {
        let (located, warnings) = self.find_single_match(query)?;
        let (_, _, cached_files) = self.manifest_for_match(&located, query)?;

        Ok(CacheWarmResult {
            package: located.display,
            cached_files,
            warnings,
        })
    }

    // ── Pin management ──

    pub fn list_pins(&self, source_id: Option<&str>) -> Result<Vec<PinRecord>> {
        let db_path = pins_db_path(&self.app_root);
        if !db_path.exists() {
            return Ok(Vec::new());
        }
        let conn = Self::open_sqlite_connection(db_path)?;
        let pin_type_column = match resolve_pin_type_column(&conn)? {
            Some(column) => column,
            None => return Ok(Vec::new()),
        };
        let sql = if source_id.is_some() {
            format!(
                "SELECT package_id, version, source_id, {pin_type_column} FROM pin WHERE source_id = ?1 COLLATE NOCASE"
            )
        } else {
            format!("SELECT package_id, version, source_id, {pin_type_column} FROM pin")
        };
        let params = if let Some(source_id) = source_id {
            vec![SqlValue::Text(source_id.to_owned())]
        } else {
            Vec::new()
        };
        query_rows(&conn, &sql, params, |row| {
            let pin_type_int = row_i64(row, 3)?;
            Ok(PinRecord {
                package_id: row_string(row, 0)?,
                version: row_string(row, 1)?,
                source_id: row_string(row, 2)?,
                pin_type: decode_pin_type(pin_type_int),
            })
        })
    }

    pub fn add_pin(&self, package_id: &str, version: &str, source_id: &str, pin_type: PinType) -> Result<()> {
        let db_path = pins_db_path(&self.app_root);
        let conn = Self::open_sqlite_connection(db_path)?;
        ensure_pin_schema(&conn)?;
        let pin_type_column = resolve_pin_type_column(&conn)?.unwrap_or("type");
        let type_int: i64 = match pin_type {
            PinType::Pinning => 2,
            PinType::Blocking => 4,
            PinType::Gating => 3,
        };
        // Pins are matched case-insensitively, but WinGet's `pin_index` is a
        // BINARY unique index, so `INSERT OR REPLACE` alone would add a second
        // row for an id/source that differs only by case. Replace such a row
        // in the same transaction.
        execute_batch_sql(&conn, "BEGIN")?;
        let replaced = execute_sql(
            &conn,
            "DELETE FROM pin WHERE package_id = ?1 COLLATE NOCASE AND source_id = ?2 COLLATE NOCASE",
            vec![
                SqlValue::Text(package_id.to_owned()),
                SqlValue::Text(source_id.to_owned()),
            ],
        )
        .and_then(|_| {
            execute_sql(
                &conn,
                &format!(
                    "INSERT OR REPLACE INTO pin (package_id, version, source_id, {pin_type_column}) VALUES (?1, ?2, ?3, ?4)"
                ),
                vec![
                    SqlValue::Text(package_id.to_owned()),
                    SqlValue::Text(version.to_owned()),
                    SqlValue::Text(source_id.to_owned()),
                    SqlValue::Integer(type_int),
                ],
            )
        });
        if let Err(error) = replaced {
            let _ = execute_batch_sql(&conn, "ROLLBACK");
            return Err(error);
        }
        execute_batch_sql(&conn, "COMMIT")?;
        conn.cacheflush().context("failed to flush pin database")?;
        Ok(())
    }

    pub fn remove_pin(&self, package_id: &str, source_id: Option<&str>) -> Result<bool> {
        let db_path = pins_db_path(&self.app_root);
        if !db_path.exists() {
            return Ok(false);
        }
        let conn = Self::open_sqlite_connection(db_path)?;
        let count = if let Some(source_id) = source_id {
            execute_sql(
                &conn,
                "DELETE FROM pin WHERE package_id = ?1 COLLATE NOCASE AND source_id = ?2 COLLATE NOCASE",
                vec![
                    SqlValue::Text(package_id.to_owned()),
                    SqlValue::Text(source_id.to_owned()),
                ],
            )?
        } else {
            execute_sql(
                &conn,
                "DELETE FROM pin WHERE package_id = ?1 COLLATE NOCASE",
                vec![SqlValue::Text(package_id.to_owned())],
            )?
        };
        conn.cacheflush().context("failed to flush pin database")?;
        Ok(count > 0)
    }

    pub fn reset_pins(&self, source_id: Option<&str>) -> Result<()> {
        let db_path = pins_db_path(&self.app_root);
        if !db_path.exists() {
            return Ok(());
        }

        if let Some(source_id) = source_id {
            let conn = Self::open_sqlite_connection(db_path)?;
            execute_sql(
                &conn,
                "DELETE FROM pin WHERE source_id = ?1 COLLATE NOCASE",
                vec![SqlValue::Text(source_id.to_owned())],
            )?;
            conn.cacheflush().context("failed to flush pin database")?;
        } else {
            fs::remove_file(&db_path)?;
        }
        Ok(())
    }

    fn save_store(&self) -> Result<()> {
        if self.mirrors_system_winget_sources() {
            save_system_winget_mirror_store(&self.app_root, &self.store)
        } else {
            save_store(&self.app_root, &self.store)
        }
    }

    fn source_state_dir(&self, source: &SourceRecord) -> PathBuf {
        source_state_dir_with_keying(&self.app_root, source, self.mirrors_system_winget_sources())
    }

    fn source_installed_db_path(&self, source: &SourceRecord) -> PathBuf {
        source_installed_db_path_with_keying(&self.app_root, source, self.mirrors_system_winget_sources())
    }

    fn preindexed_package_path(&self, source: &SourceRecord) -> PathBuf {
        self.source_state_dir(source)
            .join(if source.kind == SourceKind::HomebrewPreIndexed {
                "brew.msix"
            } else {
                "source.msix"
            })
    }

    fn preindexed_index_path(&self, source: &SourceRecord) -> PathBuf {
        self.source_state_dir(source).join("index.db")
    }

    fn rest_information_cache_path(&self, source: &SourceRecord) -> PathBuf {
        self.source_state_dir(source).join("rest-information.json")
    }

    /// Best-effort removal of everything cached for a source: its state directory and its
    /// per-identifier file caches (`REST_M` is the manifest cache older builds wrote).
    fn remove_source_caches(&self, source: &SourceRecord) {
        let state_dir = self.source_state_dir(source);
        if state_dir.exists() {
            let _ = fs::remove_dir_all(&state_dir);
        }
        for bucket in SOURCE_FILE_CACHE_BUCKETS {
            let cache_dir = temp_cache_path(&self.app_root, bucket, &source.identifier);
            if cache_dir.exists() {
                let _ = fs::remove_dir_all(&cache_dir);
            }
        }
    }

    // ── Install / download ──

    pub fn download_installer(&mut self, query: &PackageQuery, download_dir: &Path) -> Result<DownloadOutput> {
        self.download_installer_for_request(&InstallRequest::new(query.clone()), download_dir)
    }

    pub fn download_installer_for_request(
        &mut self,
        request: &InstallRequest,
        download_dir: &Path,
    ) -> Result<DownloadOutput> {
        self.ensure_hash_override_allowed(request.ignore_security_hash)?;
        let (manifest, manifest_documents) = self.resolve_manifest_and_documents_for_install(request)?;
        let installer = select_installer(&manifest.installers, &request.query)
            .ok_or_else(|| anyhow!("No applicable installer found for the current system"))?;
        // `winget download` gates: the package agreements must be accepted (DownloadCommand's
        // `ShowPromptsForSinglePackage`), then an installer marked `DownloadCommandProhibited` is
        // refused (`EnsureSupportForDownload`). Install does not apply these download-only checks.
        self.ensure_package_agreements_accepted(&manifest, request)?;
        ensure_installer_download_supported(&installer)?;
        let installer_path =
            self.fetch_installer_for_request(request, &manifest, &installer, request.rename.as_deref(), download_dir)?;
        let manifest_yaml = build_download_manifest_yaml(&manifest, &manifest_documents, &installer)
            .context("failed to render manifest YAML")?;
        let manifest_filename = derive_download_manifest_filename(&manifest, &installer);
        let manifest_path = download_dir.join(&manifest_filename);
        fs::write(&manifest_path, manifest_yaml.as_bytes())
            .with_context(|| format!("failed to write manifest to {}", manifest_path.display()))?;

        Ok(DownloadOutput {
            manifest,
            installer_path,
            manifest_path,
        })
    }

    /// Fetches the file of an installer the caller already selected, without
    /// emitting the YAML manifest. The install flow passes the manifest and
    /// installer it resolved, so the downloaded (and hash-verified) file always
    /// belongs to the installer that is then dispatched; resolving again here
    /// could return a different manifest (a newly published version, a source
    /// refresh) whose file would run with the first one's type and switches.
    fn fetch_installer_for_request(
        &mut self,
        request: &InstallRequest,
        manifest: &Manifest,
        installer: &Installer,
        rename: Option<&str>,
        download_dir: &Path,
    ) -> Result<PathBuf> {
        self.ensure_hash_override_allowed(request.ignore_security_hash)?;
        if installer
            .installer_type
            .as_deref()
            .is_some_and(|value| value.eq_ignore_ascii_case("msstore"))
            && installer.url.is_none()
        {
            bail!("Downloading Microsoft Store (msstore) installers is not supported; use 'install' instead.");
        }
        let url = installer
            .url
            .as_deref()
            .ok_or_else(|| anyhow!("Installer has no URL"))?;
        let installer_type = installer
            .installer_type
            .as_deref()
            .unwrap_or("exe")
            .to_ascii_lowercase();
        let expected_hash = installer_expected_hash(installer, request.ignore_security_hash)?;
        let download_url = effective_installer_download_url(
            url,
            request.github_mirror.as_deref(),
            expected_hash,
            request.ignore_security_hash,
        )?;

        let filename = installer_download_file_name(url, rename, &installer_type, manifest)?;
        fs::create_dir_all(download_dir)?;
        let dest = download_dir.join(filename);

        self.emit_install_progress(InstallProgress::DownloadingInstaller {
            url: download_url.clone(),
            path: dest.clone(),
        });
        let trusted_ca = if manifest.homebrew.is_some() && request.manifest_path.is_none() {
            let (located, _) = self.find_single_match(&request.query)?;
            self.store.sources[located.source_index].trusted_ca.clone()
        } else {
            Vec::new()
        };
        let actual_hash = download_installer_to_file(&self.user_agent, &download_url, &dest, &trusted_ca)?;

        self.emit_install_progress(InstallProgress::VerifyingInstaller { path: dest.clone() });
        if let Some(expected_hash) = expected_hash
            && let Err(error) =
                verify_installer_hash_hex(Some(expected_hash), &actual_hash, request.ignore_security_hash)
        {
            let _ = fs::remove_file(&dest);
            return Err(error);
        }

        Ok(dest)
    }

    pub fn install(&mut self, query: &PackageQuery, silent: bool) -> Result<InstallResult> {
        let mut request = InstallRequest::new(query.clone());
        request.mode = if silent {
            InstallerMode::Silent
        } else {
            InstallerMode::SilentWithProgress
        };
        self.install_request(&request)
    }

    pub fn install_with_mode(&mut self, query: &PackageQuery, mode: InstallerMode) -> Result<InstallResult> {
        let mut request = InstallRequest::new(query.clone());
        request.mode = mode;
        self.install_request(&request)
    }

    pub fn install_request(&mut self, request: &InstallRequest) -> Result<InstallResult> {
        self.install_request_with_visited(request, &mut HashSet::new())
    }

    pub fn has_homebrew_packages(&self) -> Result<bool> {
        Ok(!homebrew_keg::read_all(&self.app_root)?.is_empty())
    }

    /// `visited` holds the lowercased ids of every package already on the current dependency
    /// chain or already handled, shared across the whole recursion so a dependency cycle (or a
    /// self-dependency) is skipped instead of recursing forever, as WinGet's dependency graph does.
    fn install_request_with_visited(
        &mut self,
        request: &InstallRequest,
        visited: &mut HashSet<String>,
    ) -> Result<InstallResult> {
        // Refuse a disabled override before any side effect (agreement prompt, dependency
        // installs) and on paths that never fetch an installer (no-op, msstore, dependencies-only).
        self.ensure_hash_override_allowed(request.ignore_security_hash)?;
        let normalized_request = apply_install_scope(request, None)?;
        let request = &normalized_request;
        self.emit_install_progress(InstallProgress::ResolvingManifest);
        let manifest = self.resolve_manifest_for_install(request)?;
        self.emit_install_progress(InstallProgress::ResolvedManifest {
            package_id: manifest.id.clone(),
            version: manifest.version.clone(),
        });
        if !package_actions_supported() && manifest.homebrew.is_none() {
            let installer_type = select_installer(&manifest.installers, &request.query)
                .and_then(|installer| installer.installer_type)
                .unwrap_or_else(|| "install".to_owned())
                .to_lowercase();
            return Ok(unsupported_action_result(
                manifest.id.clone(),
                manifest.version.clone(),
                installer_type,
                INSTALL_UNSUPPORTED_WARNING,
            ));
        }

        self.emit_install_progress(InstallProgress::CheckingInstalled);
        let existing_match = self.find_installed_package_for_install(request, &manifest)?;
        if let Some(no_op_result) = Self::create_install_no_op_result(request, &manifest, existing_match.as_ref()) {
            return Ok(no_op_result);
        }

        let effective_request =
            apply_install_scope(request, existing_match.as_ref().and_then(|item| item.scope.as_deref()))?;
        let request = &effective_request;

        // Select the installer first: it decides which dependencies apply, and a manifest with no
        // applicable installer must fail before any dependency is installed.
        self.emit_install_progress(InstallProgress::SelectingInstaller);
        let mut installer = select_installer(&manifest.installers, &request.query)
            .ok_or_else(|| anyhow!("No applicable installer found"))?;

        let native_spec = if manifest.homebrew.is_some() {
            if request.ignore_security_hash || request.query.install_scope.as_deref() == Some("machine") {
                bail!("Homebrew bottles require verified hashes and a user-scoped private prefix");
            }
            if request.install_location.is_some()
                || request.rename.is_some()
                || request.custom.is_some()
                || request.override_args.is_some()
            {
                bail!("Homebrew bottles do not support installer arguments, custom locations, or renamed commands");
            }
            let (source_identifier, source_name) = if request.manifest_path.is_some() {
                ("local-manifest".to_owned(), "local-manifest".to_owned())
            } else {
                let (located, _) = self.find_single_match(&request.query)?;
                let source = &self.store.sources[located.source_index];
                (source.identifier.clone(), source.name.clone())
            };
            Some(homebrew_keg::spec(
                &manifest,
                &installer,
                source_identifier,
                source_name,
            )?)
        } else {
            None
        };

        // Installing a different version over an existing installation is an update (WinGet converts
        // such an install to the upgrade flow). A same-version reinstall (repair, --force) is not.
        let is_update = existing_match
            .as_ref()
            .is_some_and(|existing| install_is_update(&existing.installed_version, &manifest.version));
        ensure_upgrade_allowed(&installer, is_update)?;
        let uninstall_previous = uninstalls_previous_version(request, &installer, is_update);
        if native_spec.is_some() && uninstall_previous {
            bail!("Homebrew upgrades replace the managed keg transactionally; uninstall-previous is unsupported");
        }
        if !upgrade_switch_applies(is_update, uninstall_previous) {
            // The `Upgrade` switch only applies when updating an existing installation.
            installer.switches.upgrade = None;
        }

        self.ensure_package_agreements_accepted(&manifest, request)?;
        self.emit_install_progress(InstallProgress::InstallingDependencies);
        visited.insert(manifest.id.to_lowercase());
        self.install_dependencies(&manifest, &installer, request, visited)?;

        if request.dependencies_only {
            return Ok(InstallResult {
                package_id: manifest.id.clone(),
                version: manifest.version.clone(),
                installer_path: PathBuf::new(),
                installer_type: "dependencies".to_owned(),
                exit_code: 0,
                success: true,
                no_op: false,
                reboot_required: false,
                warnings: Vec::new(),
            });
        }

        let mut warnings = Vec::new();
        if uninstall_previous && let Some(previous) = existing_match.as_ref() {
            // Remove the installed version that was found above, not whatever the
            // install query (which may pin the *new* version) happens to match.
            let exit_code = self
                .uninstall_installed(previous, &create_uninstall_previous_request(previous), &mut warnings)
                .with_context(|| format!("Failed to uninstall the previous version of {}", manifest.id))?;
            ensure_previous_version_uninstalled(&manifest.id, exit_code)?;
        }

        let installer_type = installer.installer_type.as_deref().unwrap_or("exe").to_lowercase();
        let (installer_path, progress_path) = if installer_type == "msstore" {
            let store_target = installer
                .msstore_product_identifier
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or(&manifest.id);
            (PathBuf::new(), PathBuf::from(store_target))
        } else {
            let temp_dir = if native_spec.is_some() {
                self.app_root.join("homebrew-downloads")
            } else {
                std::env::temp_dir().join("pinget-install")
            };
            // Like WinGet, `--rename` never names the installer an install downloads: it only
            // names a portable's command alias (see `determine_portable_links`).
            let fetched_path = self.fetch_installer_for_request(request, &manifest, &installer, None, &temp_dir)?;
            let prepared_path = prepare_installer_for_execution(&fetched_path, &installer_type)?;
            (prepared_path.clone(), prepared_path)
        };

        self.emit_install_progress(InstallProgress::StartingInstaller {
            installer_type: installer_type.clone(),
            path: progress_path,
        });
        self.emit_install_progress(InstallProgress::WaitingForInstaller {
            installer_type: installer_type.clone(),
        });
        let exit_code = if let Some(spec) = native_spec {
            homebrew_keg::install(&self.app_root, &installer_path, spec, &mut warnings)?;
            0
        } else {
            dispatch_installer(
                &installer_path,
                &installer_type,
                request,
                &manifest,
                &installer,
                &mut warnings,
            )?
        };
        self.emit_install_progress(InstallProgress::InstallerFinished { exit_code });
        let mut result = completed_install_result(
            &manifest,
            &installer,
            installer_path,
            installer_type,
            exit_code,
            warnings,
        );
        remove_installer_after_success(&mut result);
        Ok(result)
    }

    fn find_installed_package_for_install(
        &mut self,
        request: &InstallRequest,
        manifest: &Manifest,
    ) -> Result<Option<ListMatch>> {
        let installed_matches = self.list(&ListQuery {
            query: request.query.query.clone(),
            id: request.query.id.clone().or_else(|| Some(manifest.id.clone())),
            name: request.query.name.clone(),
            moniker: request.query.moniker.clone(),
            tag: None,
            command: None,
            product_code: None,
            version: None,
            source: request.query.source.clone(),
            count: Some(100),
            exact: request.query.exact || !manifest.id.trim().is_empty(),
            install_scope: request.query.install_scope.clone(),
            upgrade_only: false,
            include_unknown: false,
            include_pinned: false,
        })?;

        let correlation_codes = ManifestCorrelationCodes::from_manifest(manifest);
        if let Some(found) = installed_matches.matches.into_iter().find(|candidate| {
            candidate.id.eq_ignore_ascii_case(&manifest.id)
                || candidate.local_id.eq_ignore_ascii_case(&manifest.id)
                || manifest_matches_installed_package_family_name(manifest, &candidate.package_family_names)
                || correlation_codes.matches(&candidate.product_codes, &candidate.upgrade_codes)
        }) {
            return Ok(Some(found));
        }

        if !correlation_codes.is_empty()
            || manifest.installers.iter().any(|installer| {
                installer
                    .package_family_name
                    .as_deref()
                    .is_some_and(|pfn| !pfn.trim().is_empty())
            })
        {
            let all_installed = collect_installed_packages(request.query.install_scope.as_deref())?;
            if let Some(found) = all_installed.into_iter().find(|candidate| {
                manifest_matches_installed_package_family_name(manifest, &candidate.package_family_names)
                    || correlation_codes.matches(&candidate.product_codes, &candidate.upgrade_codes)
            }) {
                return Ok(Some(list_match_from_installed(found, &self.store.sources)));
            }
        }

        Ok(None)
    }

    fn create_install_no_op_result(
        request: &InstallRequest,
        manifest: &Manifest,
        existing_match: Option<&ListMatch>,
    ) -> Option<InstallResult> {
        let existing_match = existing_match?;

        if request.no_upgrade {
            return Some(InstallResult {
                package_id: manifest.id.clone(),
                version: existing_match.installed_version.clone(),
                installer_path: PathBuf::new(),
                installer_type: "install".to_owned(),
                exit_code: 0,
                success: true,
                no_op: true,
                reboot_required: false,
                warnings: vec!["Package is already installed; skipping because --no-upgrade was specified.".to_owned()],
            });
        }

        if !request.force
            && !existing_match.installed_version.trim().is_empty()
            && !is_unknown_version(&existing_match.installed_version)
            && !is_unknown_version(&manifest.version)
            && compare_version(&existing_match.installed_version, &manifest.version) != Ordering::Less
        {
            return Some(InstallResult {
                package_id: manifest.id.clone(),
                version: existing_match.installed_version.clone(),
                installer_path: PathBuf::new(),
                installer_type: "install".to_owned(),
                exit_code: 0,
                success: true,
                no_op: true,
                reboot_required: false,
                warnings: vec![
                    "Package is already installed and up to date; rerun with --force to reinstall.".to_owned(),
                ],
            });
        }

        None
    }

    pub fn repair(&mut self, request: &RepairRequest) -> Result<InstallResult> {
        self.ensure_hash_override_allowed(request.ignore_security_hash)?;
        if request.manifest_path.is_none()
            && !package_actions_supported()
            && homebrew_keg::read_all(&self.app_root)?.is_empty()
        {
            let package_id = request
                .query
                .id
                .clone()
                .or_else(|| request.query.name.clone())
                .or_else(|| request.query.moniker.clone())
                .or_else(|| request.query.query.clone())
                .or_else(|| request.product_code.clone())
                .unwrap_or_else(|| "repair".to_owned());
            return Ok(unsupported_action_result(
                package_id,
                request.query.version.clone().unwrap_or_default(),
                "repair".to_owned(),
                REPAIR_UNSUPPORTED_WARNING,
            ));
        }

        let mut warnings = Vec::new();
        let installed_match = if request.manifest_path.is_some() {
            None
        } else {
            let installed = self.list(&Self::create_repair_list_query(request))?;
            warnings.extend(installed.warnings);
            if installed.matches.is_empty() {
                bail!("No installed package matched the supplied repair query.");
            }
            if installed.matches.len() > 1 {
                bail!("Multiple installed packages matched the supplied repair query.");
            }
            installed.matches.into_iter().next()
        };

        // An installed MSI is repaired in place with `msiexec /f <ProductCode>`, as WinGet does.
        // Re-running `msiexec /i` on the same package is a maintenance run without REINSTALL
        // that changes nothing yet reports success.
        if let Some(installed) = installed_match.as_ref()
            && let Some(product_code) = msi_repair_product_code(installed)
        {
            let exit_code = run_msi_repair(&product_code, request)?;
            let outcome = classify_installer_exit_code(&Installer::default(), "msi", exit_code);
            if outcome.reboot_required {
                warnings.push(INSTALL_REBOOT_REQUIRED_WARNING.to_owned());
            }
            return Ok(InstallResult {
                package_id: installed.id.clone(),
                version: installed.installed_version.clone(),
                installer_path: PathBuf::new(),
                installer_type: "msi".to_owned(),
                exit_code,
                success: outcome.success,
                no_op: false,
                reboot_required: outcome.reboot_required,
                warnings,
            });
        }

        warnings.insert(0, REPAIR_REINSTALL_WARNING.to_owned());
        let mut result =
            self.install_request(&Self::create_repair_install_request(request, installed_match.as_ref()))?;
        warnings.extend(result.warnings);
        result.warnings = warnings;
        Ok(result)
    }

    pub fn uninstall(&mut self, query: &PackageQuery, silent: bool) -> Result<InstallResult> {
        let mut request = UninstallRequest::new(query.clone());
        request.mode = if silent {
            InstallerMode::Silent
        } else {
            InstallerMode::SilentWithProgress
        };
        self.uninstall_request(&request)
    }

    pub fn uninstall_request(&mut self, request: &UninstallRequest) -> Result<InstallResult> {
        if !package_actions_supported() && homebrew_keg::read_all(&self.app_root)?.is_empty() {
            let (package_id, version) = if let Some(path) = &request.manifest_path {
                let manifest = self.load_manifest_from_path(path)?;
                (manifest.id, request.query.version.clone().unwrap_or(manifest.version))
            } else {
                (
                    request
                        .query
                        .id
                        .clone()
                        .or_else(|| request.query.query.clone())
                        .or_else(|| request.query.name.clone())
                        .or_else(|| request.query.moniker.clone())
                        .or_else(|| request.product_code.clone())
                        .unwrap_or_else(|| "unknown".to_owned()),
                    request.query.version.clone().unwrap_or_default(),
                )
            };

            return Ok(unsupported_action_result(
                package_id,
                version,
                "uninstall",
                UNINSTALL_UNSUPPORTED_WARNING,
            ));
        }

        let matches = self.resolve_uninstall_matches(request)?;
        let mut warnings = Vec::new();
        let exit_code = uninstall_each_match(&matches, request.all_versions, |installed| {
            self.uninstall_installed(installed, request, &mut warnings)
        })?;

        let installed = matches
            .first()
            .ok_or_else(|| anyhow!("No installed package found matching the query"))?;

        Ok(InstallResult {
            package_id: installed.id.clone(),
            version: installed.installed_version.clone(),
            installer_path: PathBuf::new(),
            installer_type: "uninstall".to_owned(),
            exit_code,
            success: exit_code == 0,
            no_op: false,
            reboot_required: false,
            warnings,
        })
    }

    fn uninstall_installed(
        &self,
        installed: &ListMatch,
        request: &UninstallRequest,
        warnings: &mut Vec<String>,
    ) -> Result<i32> {
        if installed.installer_category.as_deref() == Some("homebrew-bottle") {
            homebrew_keg::uninstall(&self.app_root, &installed.id, request.force, warnings)?;
            Ok(0)
        } else {
            uninstall_package(installed, request, warnings)
        }
    }

    fn resolve_manifest_for_install(&mut self, request: &InstallRequest) -> Result<Manifest> {
        self.resolve_manifest_and_documents_for_install(request)
            .map(|(manifest, _)| manifest)
    }

    fn resolve_manifest_and_documents_for_install(
        &mut self,
        request: &InstallRequest,
    ) -> Result<(Manifest, JsonValue)> {
        if let Some(path) = &request.manifest_path {
            return self.load_manifest_from_path_with_documents(path);
        }

        let (located, _warnings) = self.find_single_match(&request.query)?;
        let (manifest, documents, _cached_files) = self.manifest_for_match(&located, &request.query)?;
        Ok((manifest, documents))
    }

    fn ensure_package_agreements_accepted(&self, manifest: &Manifest, request: &InstallRequest) -> Result<()> {
        if request.accept_package_agreements || manifest.agreements.is_empty() {
            return Ok(());
        }
        if let Some(prompt) = self.package_agreements_prompt {
            if prompt(manifest)? {
                return Ok(());
            }
            bail!("Package agreements were not agreed to.");
        }
        bail!("Package agreements are present; rerun with --accept-package-agreements to continue.");
    }

    fn install_dependencies(
        &mut self,
        manifest: &Manifest,
        installer: &Installer,
        request: &InstallRequest,
        visited: &mut HashSet<String>,
    ) -> Result<()> {
        if request.skip_dependencies {
            return Ok(());
        }

        for dependency in selected_installer_dependencies(manifest, installer) {
            let dependency_id = dependency.package_identifier.clone();
            // Already installed in this run, or a dependency loop back to a package on the chain.
            if !visited.insert(dependency_id.to_lowercase()) {
                continue;
            }

            let mut dependency_request = Self::create_dependency_install_request(dependency_id.clone(), request);
            if let Some(minimum_version) = dependency.minimum_version.as_deref() {
                // WinGet's DependencyNodeProcessor: an installed version that satisfies
                // `MinimumVersion` is skipped; otherwise the latest available version is
                // installed (upgrading an older one), and it must itself satisfy the minimum.
                let installed_version = self.installed_dependency_version(&dependency_request)?;
                if installed_version
                    .as_deref()
                    .is_some_and(|version| dependency_version_satisfies(version, minimum_version))
                {
                    continue;
                }
                let available = self.resolve_manifest_for_install(&dependency_request)?;
                ensure_dependency_minimum_version(&dependency_id, &available.version, minimum_version)?;
                dependency_request.no_upgrade = false;
                dependency_request.query.version = Some(available.version);
            }
            let result = self.install_request_with_visited(&dependency_request, visited)?;
            ensure_dependency_installed(&dependency_id, &result)?;
        }

        Ok(())
    }

    /// Installed version of a dependency (by exact id), if it is installed.
    fn installed_dependency_version(&mut self, dependency_request: &InstallRequest) -> Result<Option<String>> {
        let Some(id) = dependency_request.query.id.as_deref() else {
            return Ok(None);
        };
        let installed = self.list(&ListQuery {
            id: Some(id.to_owned()),
            source: dependency_request.query.source.clone(),
            exact: true,
            count: Some(100),
            ..ListQuery::default()
        })?;
        Ok(installed
            .matches
            .into_iter()
            .find(|candidate| candidate.id.eq_ignore_ascii_case(id) || candidate.local_id.eq_ignore_ascii_case(id))
            .map(|candidate| candidate.installed_version))
    }

    fn create_dependency_install_request(dependency_id: String, request: &InstallRequest) -> InstallRequest {
        let mut dependency_request = InstallRequest::new(PackageQuery {
            id: Some(dependency_id),
            source: request
                .dependency_source
                .clone()
                .or_else(|| request.query.source.clone()),
            exact: true,
            ..PackageQuery::default()
        });
        dependency_request.mode = match request.mode {
            InstallerMode::Interactive => InstallerMode::Interactive,
            InstallerMode::SilentWithProgress | InstallerMode::Silent => InstallerMode::Silent,
        };
        dependency_request.accept_package_agreements = request.accept_package_agreements;
        dependency_request.no_upgrade = true;
        dependency_request.ignore_security_hash = request.ignore_security_hash;
        dependency_request.github_mirror = request.github_mirror.clone();
        dependency_request.dependency_source = request.dependency_source.clone();
        dependency_request
    }

    fn create_repair_list_query(request: &RepairRequest) -> ListQuery {
        ListQuery {
            query: request.query.query.clone(),
            id: request.query.id.clone(),
            name: request.query.name.clone(),
            moniker: request.query.moniker.clone(),
            product_code: request.product_code.clone(),
            version: request.query.version.clone(),
            source: request.query.source.clone(),
            count: Some(100),
            exact: request.query.exact,
            install_scope: request.query.install_scope.clone(),
            ..ListQuery::default()
        }
    }

    fn create_repair_install_request(request: &RepairRequest, installed_match: Option<&ListMatch>) -> InstallRequest {
        let mut query = request.query.clone();
        query.query = if installed_match.is_none() {
            request.query.query.clone()
        } else {
            None
        };
        query.id = installed_match
            .map(|item| item.id.clone())
            .or_else(|| request.query.id.clone());
        query.name = if installed_match.is_none() {
            request.query.name.clone()
        } else {
            None
        };
        query.moniker = if installed_match.is_none() {
            request.query.moniker.clone()
        } else {
            None
        };
        query.source = request
            .query
            .source
            .clone()
            .or_else(|| installed_match.and_then(|item| item.source_name.clone()));
        query.exact = true;
        query.version = request.query.version.clone().or_else(|| {
            installed_match.and_then(|item| {
                let is_msstore = item
                    .source_name
                    .as_deref()
                    .is_some_and(|source| source.eq_ignore_ascii_case("msstore"));
                (!is_msstore && !is_unknown_version(&item.installed_version)).then(|| item.installed_version.clone())
            })
        });

        InstallRequest {
            query,
            manifest_path: request.manifest_path.clone(),
            mode: request.mode,
            log_path: request.log_path.clone(),
            custom: None,
            override_args: None,
            install_location: None,
            skip_dependencies: false,
            dependencies_only: false,
            accept_package_agreements: request.accept_package_agreements,
            force: true,
            rename: None,
            uninstall_previous: false,
            ignore_security_hash: request.ignore_security_hash,
            github_mirror: None,
            dependency_source: None,
            no_upgrade: false,
        }
    }

    fn resolve_uninstall_matches(&mut self, request: &UninstallRequest) -> Result<Vec<ListMatch>> {
        let mut effective_query = request.query.clone();
        let mut effective_product_code = request.product_code.clone();

        if let Some(path) = &request.manifest_path {
            let manifest = self.load_manifest_from_path(path)?;
            // Like WinGet's manifest correlation, the product and upgrade codes the manifest
            // declares (including `AppsAndFeaturesEntries`) identify the installed package even
            // when it is not correlated to the manifest's package id.
            if request.product_code.is_none()
                && let Some(matches) = self.installed_matches_for_manifest_codes(&manifest, request)?
            {
                return Ok(matches);
            }
            effective_query = PackageQuery {
                query: Some(manifest.id.clone()),
                id: Some(manifest.id.clone()),
                name: Some(manifest.name.clone()),
                exact: true,
                version: effective_query.version.clone().or(Some(manifest.version)),
                ..PackageQuery::default()
            };
            effective_product_code = effective_product_code.or_else(|| {
                manifest
                    .installers
                    .iter()
                    .find_map(|installer| installer.product_code.clone())
            });
        }

        let list_query = ListQuery {
            query: effective_query.query.clone(),
            id: effective_query.id.clone(),
            name: effective_query.name.clone(),
            moniker: effective_query.moniker.clone(),
            tag: None,
            command: None,
            product_code: effective_product_code,
            version: effective_query.version.clone(),
            source: effective_query.source.clone(),
            count: if request.all_versions { None } else { Some(100) },
            exact: effective_query.exact,
            install_scope: effective_query.install_scope,
            upgrade_only: false,
            include_unknown: false,
            include_pinned: false,
        };

        let list_result = self.list(&list_query)?;
        if list_result.matches.is_empty() {
            bail!("No installed package found matching the query");
        }
        if !request.all_versions && list_result.matches.len() > 1 && !request.force {
            bail!("Multiple installed packages matched the query; refine the query or use --all-versions.");
        }

        Ok(if request.all_versions {
            list_result.matches
        } else {
            vec![list_result.matches[0].clone()]
        })
    }

    /// Installed packages whose product or upgrade codes match the codes declared by `manifest`.
    /// `None` when the manifest declares no codes or nothing installed matches them.
    fn installed_matches_for_manifest_codes(
        &self,
        manifest: &Manifest,
        request: &UninstallRequest,
    ) -> Result<Option<Vec<ListMatch>>> {
        let codes = ManifestCorrelationCodes::from_manifest(manifest);
        if codes.is_empty() {
            return Ok(None);
        }
        let matches = collect_installed_packages(request.query.install_scope.as_deref())?
            .into_iter()
            .filter(|candidate| codes.matches(&candidate.product_codes, &candidate.upgrade_codes))
            .filter(|candidate| {
                request
                    .query
                    .version
                    .as_deref()
                    .is_none_or(|version| candidate.installed_version.eq_ignore_ascii_case(version))
            })
            .map(|candidate| list_match_from_installed(candidate, &self.store.sources))
            .collect::<Vec<_>>();
        if matches.is_empty() {
            return Ok(None);
        }
        if !request.all_versions && matches.len() > 1 && !request.force {
            bail!("Multiple installed packages matched the query; refine the query or use --all-versions.");
        }
        Ok(Some(if request.all_versions {
            matches
        } else {
            matches.into_iter().take(1).collect()
        }))
    }

    fn load_manifest_from_path(&self, manifest_path: &Path) -> Result<Manifest> {
        self.load_manifest_from_path_with_documents(manifest_path)
            .map(|(manifest, _)| manifest)
    }

    /// Loads a user-supplied `--manifest`. Every local-manifest load goes through here, so the
    /// `LocalManifestFiles` admin setting gates install, repair, download, and uninstall alike.
    fn load_manifest_from_path_with_documents(&self, manifest_path: &Path) -> Result<(Manifest, JsonValue)> {
        self.ensure_admin_setting_enabled("LocalManifestFiles", "--manifest")?;
        let parts = resolve_manifest_paths(manifest_path)?
            .into_iter()
            .map(|path| fs::read(&path).with_context(|| format!("failed to read manifest from {}", path.display())))
            .collect::<Result<Vec<_>>>()?;
        parse_yaml_manifest_bundle_parts(&parts)
    }

    fn find_single_match(&mut self, query: &PackageQuery) -> Result<(LocatedMatch, Vec<String>)> {
        self.find_single_match_with_semantics(query, SearchSemantics::Single)
    }

    fn find_single_match_for_show(
        &mut self,
        query: &PackageQuery,
        semantics: SearchSemantics,
    ) -> Result<(LocatedMatch, Vec<String>)> {
        let located = self.search_located(query, semantics)?;
        if self.should_retry_show_across_system_winget_sources(query, &located) {
            let mut fallback_query = query.clone();
            fallback_query.source = None;
            return single_match_from_located(self.search_located(&fallback_query, semantics)?, false);
        }

        single_match_from_located(located, query.source.is_some())
    }

    fn should_retry_show_across_system_winget_sources(
        &self,
        query: &PackageQuery,
        located: &SearchLocatedResult,
    ) -> bool {
        should_retry_show_across_system_winget_sources(self.uses_system_winget_sources(), query, located)
    }

    fn find_single_match_with_semantics(
        &mut self,
        query: &PackageQuery,
        semantics: SearchSemantics,
    ) -> Result<(LocatedMatch, Vec<String>)> {
        let located = self.search_located(query, semantics)?;
        single_match_from_located(located, query.source.is_some())
    }

    fn search_located(&mut self, query: &PackageQuery, semantics: SearchSemantics) -> Result<SearchLocatedResult> {
        let indexes = self.resolve_source_indexes(query.source.as_deref())?;
        let mut matches = Vec::new();
        let mut warnings = Vec::new();
        let mut failures = Vec::new();
        let mut truncated = false;

        for index in indexes {
            match self.search_source(index, query, semantics) {
                Ok(mut source_matches) => {
                    truncated |= source_matches.truncated;
                    matches.append(&mut source_matches.matches);
                }
                Err(error) => {
                    let source_name = self.store.sources[index].name.clone();
                    let message = format!("{error:#}");
                    warnings.push(format!(
                        "Failed when searching source '{}'; results will not be included: {}",
                        source_name, message
                    ));
                    failures.push(SourceSearchFailure { source_name, message });
                }
            }
        }

        if semantics == SearchSemantics::Many {
            matches.sort_by(|left, right| {
                search_match_sort_score(&right.display, query).cmp(&search_match_sort_score(&left.display, query))
            });
            let limit = max_results(query);
            if matches.len() > limit {
                truncated = true;
                matches.truncate(limit);
            }
        }

        Ok(SearchLocatedResult {
            matches,
            warnings,
            failures,
            truncated,
        })
    }

    fn search_source(
        &mut self,
        source_index: usize,
        query: &PackageQuery,
        semantics: SearchSemantics,
    ) -> Result<SearchSourceMatches> {
        match self.store.sources[source_index].kind {
            SourceKind::PreIndexed | SourceKind::HomebrewPreIndexed => {
                self.search_preindexed(source_index, query, semantics)
            }
            SourceKind::Rest => self.search_rest(source_index, query, semantics),
        }
    }

    fn versions_for_match(&mut self, located: &LocatedMatch, _query: &PackageQuery) -> Result<Vec<VersionKey>> {
        match &located.locator {
            MatchLocator::PreIndexedV1 { package_rowid } => {
                let source = self.source_clone(located.source_index);
                let connection = self.open_preindexed_connection(located.source_index)?;
                let versions = query_v1_versions(&connection, *package_rowid)?;
                let mut keys = versions
                    .into_iter()
                    .map(|row| VersionKey {
                        version: row.version,
                        channel: row.channel,
                    })
                    .collect::<Vec<_>>();
                sort_versions_desc(&mut keys);
                if keys.is_empty() {
                    bail!("no versions found for {} in {}", located.display.id, source.name);
                }
                Ok(keys)
            }
            MatchLocator::PreIndexedV2 {
                package_rowid,
                package_hash,
            } => {
                let source = self.source_clone(located.source_index);
                let (entries, _) = self.load_v2_version_data(&source, *package_rowid, package_hash.as_str())?;
                let mut keys = entries
                    .into_iter()
                    .map(|entry| VersionKey {
                        version: entry.version,
                        channel: String::new(),
                    })
                    .collect::<Vec<_>>();
                sort_versions_desc(&mut keys);
                Ok(keys)
            }
            MatchLocator::Rest { versions, .. } => {
                let mut keys = versions.clone();
                sort_versions_desc(&mut keys);
                Ok(keys)
            }
        }
    }

    fn manifest_for_match(
        &mut self,
        located: &LocatedMatch,
        query: &PackageQuery,
    ) -> Result<(Manifest, JsonValue, Vec<PathBuf>)> {
        self.manifest_for_match_with_refresh(located, query, true)
    }

    fn manifest_for_match_with_refresh(
        &mut self,
        located: &LocatedMatch,
        query: &PackageQuery,
        allow_explicit_version_refresh: bool,
    ) -> Result<(Manifest, JsonValue, Vec<PathBuf>)> {
        match &located.locator {
            MatchLocator::PreIndexedV1 { package_rowid } => {
                let source = self.source_clone(located.source_index);
                let opened = self.open_preindexed_connection_with_refresh(located.source_index)?;
                let versions = query_v1_versions(&opened.connection, *package_rowid)?;
                let selected = match select_v1_version(
                    &versions,
                    query.version.as_deref(),
                    query.channel.as_deref(),
                    &located.display.id,
                    &source.name,
                ) {
                    Ok(selected) => selected,
                    Err(error)
                        if allow_explicit_version_refresh
                            && query.version.is_some()
                            && error.downcast_ref::<MissingPackageVersionError>().is_some() =>
                    {
                        let open_refresh = opened.refresh.clone();
                        if open_refresh.attempted && !open_refresh.reused_recent_attempt {
                            return missing_error_after_open_refresh(error, &open_refresh);
                        }
                        if self.has_recent_successful_preindexed_refresh_attempt(
                            &self.preindexed_refresh_lock_key(&source),
                        ) {
                            return Err(error);
                        }
                        drop(opened);
                        return self.refresh_preindexed_and_retry_manifest(
                            located.source_index,
                            &located.display,
                            query,
                            error,
                        );
                    }
                    Err(error) => return Err(error),
                };
                let relative_path = resolve_v1_relative_path(&opened.connection, selected.pathpart_id)?;
                let bytes =
                    self.get_cached_source_file("V1_M", &source, &relative_path, selected.manifest_hash.as_deref())?;
                let (mut manifest, manifest_documents) = parse_yaml_manifest_bundle(&bytes.bytes)?;
                manifest.version = selected.version.clone();
                manifest.channel = selected.channel;
                Ok((manifest, manifest_documents, vec![bytes.path]))
            }
            MatchLocator::PreIndexedV2 {
                package_rowid,
                package_hash,
            } => {
                let source = self.source_clone(located.source_index);
                let opened = self.open_preindexed_connection_with_refresh(located.source_index)?;
                let (entries, version_data_file) =
                    self.load_v2_version_data(&source, *package_rowid, package_hash.as_str())?;
                let selected = match select_v2_version(
                    &entries,
                    query.version.as_deref(),
                    query.channel.as_deref(),
                    &located.display.id,
                    &source.name,
                ) {
                    Ok(selected) => selected,
                    Err(error)
                        if allow_explicit_version_refresh
                            && query.version.is_some()
                            && error.downcast_ref::<MissingPackageVersionError>().is_some() =>
                    {
                        let open_refresh = opened.refresh.clone();
                        if open_refresh.attempted && !open_refresh.reused_recent_attempt {
                            return missing_error_after_open_refresh(error, &open_refresh);
                        }
                        if self.has_recent_successful_preindexed_refresh_attempt(
                            &self.preindexed_refresh_lock_key(&source),
                        ) {
                            return Err(error);
                        }
                        drop(opened);
                        return self.refresh_preindexed_and_retry_manifest(
                            located.source_index,
                            &located.display,
                            query,
                            error,
                        );
                    }
                    Err(error) => return Err(error),
                };
                let manifest_bytes = self.get_cached_source_file(
                    "V2_M",
                    &source,
                    &selected.manifest_relative_path,
                    Some(selected.manifest_hash.as_str()),
                )?;
                let (mut manifest, manifest_documents) = parse_yaml_manifest_bundle(&manifest_bytes.bytes)?;
                manifest.version = selected.version;
                Ok((
                    manifest,
                    manifest_documents,
                    vec![version_data_file, manifest_bytes.path],
                ))
            }
            MatchLocator::Rest {
                package_id, versions, ..
            } => {
                let source = self.source_clone(located.source_index);
                let selected = select_rest_version(
                    versions,
                    query.version.as_deref(),
                    query.channel.as_deref(),
                    &located.display.id,
                    &source.name,
                )?;
                let bytes = self.fetch_rest_manifest(&source, package_id, &selected.version, &selected.channel)?;
                let (manifest, manifest_documents) =
                    parse_rest_manifest(&bytes, package_id, &selected.version, &selected.channel)?;
                Ok((manifest, manifest_documents, Vec::new()))
            }
        }
    }

    fn refresh_preindexed_and_retry_manifest(
        &mut self,
        source_index: usize,
        previous_display: &SearchMatch,
        query: &PackageQuery,
        missing_error: anyhow::Error,
    ) -> Result<(Manifest, JsonValue, Vec<PathBuf>)> {
        self.refresh_preindexed_source(source_index, true)
            .with_context(|| format!("{missing_error} The source refresh also failed"))?;
        let refreshed = self.find_refreshed_preindexed_match(source_index, previous_display, query)?;
        self.manifest_for_match_with_refresh(&refreshed, query, false)
    }

    fn find_refreshed_preindexed_match(
        &mut self,
        source_index: usize,
        previous_display: &SearchMatch,
        query: &PackageQuery,
    ) -> Result<LocatedMatch> {
        let source_name = self.store.sources[source_index].name.clone();
        let mut source_query = query.clone();
        source_query.source = Some(source_name.clone());
        let matches = self
            .search_preindexed(source_index, &source_query, SearchSemantics::Single)?
            .matches;
        if let Some(found) = matches
            .iter()
            .find(|candidate| candidate.display.id.eq_ignore_ascii_case(&previous_display.id))
        {
            return Ok(found.clone());
        }
        if matches.len() == 1 {
            return Ok(matches.into_iter().next().expect("single match"));
        }
        bail!(
            "Package '{}' was not found in source '{}' after refreshing the pre-indexed source.",
            previous_display.id,
            source_name
        )
    }

    fn search_preindexed(
        &mut self,
        source_index: usize,
        query: &PackageQuery,
        semantics: SearchSemantics,
    ) -> Result<SearchSourceMatches> {
        let connection = self.open_preindexed_connection(source_index)?;
        let source = self.source_clone(source_index);

        match query_v2_matches(&connection, query, semantics) {
            Ok((rows, truncated)) => Ok(SearchSourceMatches {
                truncated,
                matches: rows
                    .into_iter()
                    .map(|row| LocatedMatch {
                        display: SearchMatch {
                            source_name: source.name.clone(),
                            source_kind: source.kind,
                            id: row.id.clone(),
                            name: row.name.clone(),
                            moniker: row.moniker.clone(),
                            version: Some(row.version.clone()),
                            channel: None,
                            match_criteria: row.match_criteria.clone(),
                        },
                        source_index,
                        locator: MatchLocator::PreIndexedV2 {
                            package_rowid: row.package_rowid,
                            package_hash: row.package_hash,
                        },
                    })
                    .collect(),
            }),
            Err(error) if can_fallback_to_v1(&error) => {
                let (grouped, truncated) = query_v1_matches(&connection, query, semantics)?;

                Ok(SearchSourceMatches {
                    truncated,
                    matches: grouped
                        .into_iter()
                        .map(|row| LocatedMatch {
                            display: SearchMatch {
                                source_name: source.name.clone(),
                                source_kind: source.kind,
                                id: row.id.clone(),
                                name: row.name.clone(),
                                moniker: row.moniker.clone(),
                                version: Some(row.version.clone()),
                                channel: Some(row.channel.clone()),
                                match_criteria: row.match_criteria.clone(),
                            },
                            source_index,
                            locator: MatchLocator::PreIndexedV1 {
                                package_rowid: row.package_rowid,
                            },
                        })
                        .collect(),
                })
            }
            Err(error) => Err(error),
        }
    }

    fn search_rest(
        &mut self,
        source_index: usize,
        query: &PackageQuery,
        semantics: SearchSemantics,
    ) -> Result<SearchSourceMatches> {
        let source = self.source_clone(source_index);
        let info = self.load_rest_information(source_index)?;
        let contract = choose_contract(&info.server_supported_versions)
            .ok_or_else(|| anyhow!("no compatible REST contract for {}", source.name))?;

        let url = format!("{}/manifestSearch", source.arg.trim_end_matches('/'));
        let body = build_rest_search_body(query, &info, semantics)?;
        if rest_search_body_has_no_criteria(&body) {
            // Every inclusion named a field the source does not support (WinGet's SearchInternal).
            return Ok(SearchSourceMatches {
                truncated: false,
                matches: Vec::new(),
            });
        }
        let body = serde_json::to_vec(&body).context("failed to serialize REST search request")?;
        let max_results = source_fetch_results(query, semantics);

        // Like WinGet's SearchInternal: resend the same body with the `ContinuationToken`
        // header until the server stops returning one or enough results arrived.
        let mut data = Vec::new();
        let mut continuation_token: Option<String> = None;
        let mut used_tokens = HashSet::new();
        loop {
            let mut request = self
                .client
                .post(&url)
                .header("Version", contract)
                .header(CONTENT_TYPE, "application/json")
                .body(body.clone());
            if let Some(token) = &continuation_token {
                request = request.header("ContinuationToken", token.as_str());
            }
            let response = request.send().context("REST search request failed")?;
            let Some(page) = read_rest_response_body(response, "REST search")? else {
                continuation_token = None;
                break;
            };
            let json = serde_json::from_slice::<JsonValue>(&page).context("failed to parse REST search response")?;
            let page_data = json
                .get("Data")
                .and_then(JsonValue::as_array)
                .cloned()
                .unwrap_or_default();
            if page_data.is_empty() {
                ensure_rest_search_request_supported(&json)?;
            }
            data.extend(page_data);
            continuation_token = json_string(&json, "ContinuationToken").filter(|token| !token.trim().is_empty());
            let Some(token) = &continuation_token else {
                break;
            };
            if data.len() >= max_results {
                break;
            }
            if !used_tokens.insert(token.clone()) {
                bail!("REST source returned a repeated continuation token");
            }
        }

        let mut results = Vec::new();
        for item in data {
            // WinGet trims the identifier and version from a REST search response.
            let package_id = json_string(&item, "PackageIdentifier")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| anyhow!("REST search result missing PackageIdentifier"))?;
            let package_name =
                json_string(&item, "PackageName").ok_or_else(|| anyhow!("REST search result missing PackageName"))?;
            let mut versions = parse_rest_versions(&item)?;
            let (package_family_names, product_codes, upgrade_codes) = parse_rest_version_identities(&item);
            sort_versions_desc(&mut versions);
            let latest = versions
                .first()
                .cloned()
                .ok_or_else(|| anyhow!("REST search result had no versions"))?;

            results.push(LocatedMatch {
                display: SearchMatch {
                    source_name: source.name.clone(),
                    source_kind: source.kind,
                    id: package_id.clone(),
                    name: package_name,
                    moniker: json_string(&item, "Moniker"),
                    version: Some(latest.version),
                    channel: if latest.channel.is_empty() {
                        None
                    } else {
                        Some(latest.channel)
                    },
                    match_criteria: rest_match_criteria(&item, query, semantics),
                },
                source_index,
                locator: MatchLocator::Rest {
                    package_id,
                    versions,
                    package_family_names,
                    product_codes,
                    upgrade_codes,
                },
            });
        }

        let truncated = rest_search_truncated(continuation_token.as_deref(), results.len(), max_results);
        results.truncate(max_results);
        Ok(SearchSourceMatches {
            truncated,
            matches: results,
        })
    }

    fn open_preindexed_connection(&mut self, source_index: usize) -> Result<Connection> {
        Ok(self.open_preindexed_connection_with_refresh(source_index)?.connection)
    }

    fn open_preindexed_connection_with_refresh(&mut self, source_index: usize) -> Result<PreindexedOpenConnection> {
        let source = self.source_clone(source_index);
        let index_path = self.preindexed_index_path(&source);
        let mut refresh = PreindexedRefreshOutcome::default();
        if !index_path.exists() {
            let _ = self.refresh_preindexed_source(source_index, true)?;
            refresh.attempted = true;
        } else if self.is_preindexed_index_stale(&source, &index_path) {
            let lock_key = self.preindexed_refresh_lock_key(&source);
            if self.has_recent_preindexed_refresh_attempt(&lock_key) {
                refresh.attempted = true;
                refresh.reused_recent_attempt = true;
            } else {
                refresh.attempted = true;
                if let Err(error) = self.refresh_preindexed_source(source_index, false) {
                    refresh.error = Some(format!("{error:#}"));
                }
            }
        }

        Ok(PreindexedOpenConnection {
            connection: Self::open_sqlite_connection(index_path).context("failed to open preindexed index")?,
            refresh,
        })
    }

    fn is_preindexed_index_stale(&self, source: &SourceRecord, index_path: &Path) -> bool {
        let Some(interval) = self.pre_indexed_source_auto_update_interval else {
            return false;
        };

        let index_modified = || {
            fs::metadata(index_path)
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .map(DateTime::<Utc>::from)
        };

        let last_update = match (source.last_update, index_modified()) {
            (Some(source_last_update), Some(index_last_write)) => Some(source_last_update.max(index_last_write)),
            (Some(source_last_update), None) => Some(source_last_update),
            (None, Some(index_last_write)) => Some(index_last_write),
            (None, None) => None,
        };

        match last_update {
            Some(last_update) => Utc::now() - last_update >= interval,
            None => true,
        }
    }

    fn preindexed_refresh_lock_key(&self, source: &SourceRecord) -> String {
        format!("{}|{}|{}", self.app_root.display(), source.identifier, source.name)
    }

    fn has_recent_preindexed_refresh_attempt(&self, lock_key: &str) -> bool {
        self.preindexed_refresh_attempts.get(lock_key).is_some_and(|attempt| {
            Utc::now() - attempt.attempted_at < Duration::minutes(PREINDEXED_REFRESH_RETRY_MINUTES)
        })
    }

    fn has_recent_successful_preindexed_refresh_attempt(&self, lock_key: &str) -> bool {
        self.preindexed_refresh_attempts.get(lock_key).is_some_and(|attempt| {
            attempt.succeeded && Utc::now() - attempt.attempted_at < Duration::minutes(PREINDEXED_REFRESH_RETRY_MINUTES)
        })
    }

    fn record_preindexed_refresh_attempt(&mut self, lock_key: String, succeeded: bool) {
        self.preindexed_refresh_attempts.insert(
            lock_key,
            PreindexedRefreshAttempt {
                attempted_at: Utc::now(),
                succeeded,
            },
        );
    }

    fn preindexed_refresh_lock(lock_key: &str) -> Result<Arc<Mutex<()>>> {
        {
            let locks = preindexed_refresh_locks()
                .read()
                .map_err(|_| anyhow!("pre-indexed refresh lock registry was poisoned"))?;
            if let Some(existing) = locks.get(lock_key) {
                return Ok(Arc::clone(existing));
            }
        }

        let mut locks = preindexed_refresh_locks()
            .write()
            .map_err(|_| anyhow!("pre-indexed refresh lock registry was poisoned"))?;
        Ok(Arc::clone(
            locks
                .entry(lock_key.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        ))
    }

    fn refresh_preindexed_source(&mut self, source_index: usize, force: bool) -> Result<String> {
        let source = self.source_clone(source_index);
        let index_path = self.preindexed_index_path(&source);
        let lock_key = self.preindexed_refresh_lock_key(&source);
        let refresh_lock = Self::preindexed_refresh_lock(&lock_key)?;
        let _guard = refresh_lock
            .lock()
            .map_err(|_| anyhow!("pre-indexed source refresh lock was poisoned"))?;

        if !force && index_path.exists() && !self.is_preindexed_index_stale(&source, &index_path) {
            return Ok("source already refreshed".to_owned());
        }

        let result = self.update_preindexed(source_index);
        self.record_preindexed_refresh_attempt(lock_key, result.is_ok());
        let detail = result?;
        // In direct mode the source list belongs to WinGet and cannot be written by Pinget;
        // the refreshed index is already on disk, so only persist metadata elsewhere.
        if self.source_mode != EffectiveSourceMode::SystemWingetDirect {
            self.save_store()?;
        }
        Ok(detail)
    }

    fn build_source_http_client(&self, kind: SourceKind, trusted_ca: &[String]) -> Result<Option<Client>> {
        if kind != SourceKind::HomebrewPreIndexed && trusted_ca.is_empty() {
            return Ok(None);
        }
        let mut builder = Client::builder()
            .user_agent(&self.user_agent)
            .timeout(StdDuration::from_secs(30 * 60));
        if kind == SourceKind::HomebrewPreIndexed {
            builder = builder.redirect(reqwest::redirect::Policy::none());
        }
        for anchor in trusted_ca {
            builder = builder.add_root_certificate(load_homebrew_trust_anchor(anchor)?);
        }
        builder.build().context("failed to build source HTTP client").map(Some)
    }

    fn download_and_auto_pin_source(
        &self,
        base_url: &str,
        kind: SourceKind,
        expected_publisher: Option<&str>,
        trusted_ca: &[String],
    ) -> Result<DownloadedAutoPinBundle> {
        let custom_client = self.build_source_http_client(kind, trusted_ca)?;
        let client = custom_client.as_ref().unwrap_or(&self.client);
        let candidates: &[&str] = match kind {
            SourceKind::HomebrewPreIndexed => &["brew.msix"],
            SourceKind::PreIndexed => PREINDEXED_CANDIDATES,
            SourceKind::Rest => bail!("Auto-pinning is only supported for MSIX pre-indexed sources."),
        };

        const MAX_SOURCE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
        let mut last_error = None;
        for candidate in candidates {
            let url = format!("{}/{}", base_url.trim_end_matches('/'), candidate);
            let response = match client.get(&url).send() {
                Ok(response) => response,
                Err(error) => {
                    last_error = Some(anyhow!("candidate {candidate} failed: {error}"));
                    continue;
                }
            };
            if !response.status().is_success() {
                last_error = Some(anyhow!("candidate {candidate} returned HTTP {}", response.status()));
                continue;
            }
            if response
                .content_length()
                .is_some_and(|length| length > MAX_SOURCE_BYTES)
            {
                bail!("source MSIX exceeds the 2 GiB size limit");
            }
            let headers = response.headers().clone();
            let source_version = headers
                .get("x-ms-meta-sourceversion")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let mut package_bytes = Vec::new();
            response
                .take(MAX_SOURCE_BYTES + 1)
                .read_to_end(&mut package_bytes)
                .with_context(|| format!("failed to read source package from {url}"))?;
            if package_bytes.len() as u64 > MAX_SOURCE_BYTES {
                bail!("source MSIX exceeds the 2 GiB size limit");
            }

            let stamp = Utc::now().timestamp_nanos_opt().unwrap_or_default();
            let temp_msix = std::env::temp_dir().join(format!("pinget-autopin-{}-{stamp}.msix", std::process::id()));
            fs::write(&temp_msix, &package_bytes).context("failed to stage MSIX for auto-pin verification")?;
            let verified = homebrew_source::inspect_and_verify_for_auto_pin(
                &temp_msix,
                &package_bytes,
                kind,
                expected_publisher,
                trusted_ca,
            );
            let _ = fs::remove_file(&temp_msix);
            let verified = verified?;

            return Ok(DownloadedAutoPinBundle {
                pin: verified.pin,
                manifest_publisher: verified.manifest_publisher,
                package_bytes,
                index_bytes: verified.index_bytes,
                source_version,
                headers,
            });
        }

        Err(last_error.unwrap_or_else(|| anyhow!("failed to download source MSIX for auto-pinning")))
    }

    fn persist_verified_source_cache(&mut self, source_index: usize, bundle: &DownloadedAutoPinBundle) -> Result<()> {
        let source_snapshot = self.store.sources[source_index].clone();
        let state_dir = self.source_state_dir(&source_snapshot);
        fs::create_dir_all(&state_dir).context("failed to create source state directory")?;
        let stamp = Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let index_temp = state_dir.join(format!("index.{stamp}.tmp"));
        let package_temp = state_dir.join(format!("source.{stamp}.tmp.msix"));

        let persist = (|| -> Result<()> {
            fs::write(&index_temp, &bundle.index_bytes).context("failed to persist temporary source index")?;
            Self::validate_preindexed_sqlite_index(&index_temp, source_snapshot.kind)?;
            fs::write(&package_temp, &bundle.package_bytes).context("failed to persist temporary source package")?;
            let index_path = self.preindexed_index_path(&source_snapshot);
            replace_file(&index_temp, &index_path).context("failed to activate verified source index")?;
            remove_sqlite_sidecars(&index_path);
            replace_file(&package_temp, &self.preindexed_package_path(&source_snapshot))
                .context("failed to persist verified source package")?;
            Ok(())
        })();
        if let Err(error) = persist {
            let _ = fs::remove_file(&index_temp);
            let _ = fs::remove_file(&package_temp);
            return Err(error);
        }

        let source = &mut self.store.sources[source_index];
        source.last_update = Some(Utc::now());
        source.source_version = bundle.source_version.clone();
        update_preindexed_http_validators(source, &bundle.headers);
        Ok(())
    }

    fn validate_preindexed_sqlite_index(index_path: &Path, kind: SourceKind) -> Result<()> {
        let connection = Self::open_sqlite_connection(index_path.to_path_buf())?;
        if kind == SourceKind::HomebrewPreIndexed {
            query_v2_matches(&connection, &PackageQuery::default(), SearchSemantics::Many)
                .context("verified Homebrew source index has an unsupported schema")?;
            return Ok(());
        }
        let mut rows = pollster::block_on(connection.query(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN ('packages', 'manifest')",
            (),
        ))
        .context("verified source index is not a readable SQLite database")?;
        let mut has_packages = false;
        let mut has_manifest = false;
        while let Some(row) = pollster::block_on(rows.next())? {
            if let Ok(name) = row.get::<String>(0) {
                if name.eq_ignore_ascii_case("packages") {
                    has_packages = true;
                } else if name.eq_ignore_ascii_case("manifest") {
                    has_manifest = true;
                }
            }
        }
        if has_packages {
            query_v2_matches(&connection, &PackageQuery::default(), SearchSemantics::Many)
                .context("verified v2 source index has an unsupported schema")?;
            return Ok(());
        }
        if has_manifest {
            return Ok(());
        }
        bail!("verified source index does not contain a recognized WinGet v1 or v2 schema")
    }

    fn open_sqlite_connection(path: PathBuf) -> Result<Connection> {
        let path_text = path.to_string_lossy().into_owned();
        let database = pollster::block_on(SqlBuilder::new_local(&path_text).build())
            .with_context(|| format!("failed to open SQLite database at {path_text}"))?;
        database
            .connect()
            .with_context(|| format!("failed to connect to SQLite database at {path_text}"))
    }

    fn update_preindexed(&mut self, source_index: usize) -> Result<String> {
        let source_snapshot = self.store.sources[source_index].clone();
        if source_snapshot.has_signing_pins() {
            return self.update_preindexed_pinned(source_index);
        }
        let state_dir = self.source_state_dir(&source_snapshot);
        fs::create_dir_all(&state_dir).context("failed to create source state directory")?;
        let index_path = self.preindexed_index_path(&source_snapshot);
        let has_local_index = index_path.exists();

        let mut last_error = None;
        for candidate in PREINDEXED_CANDIDATES {
            let url = format!("{}/{}", source_snapshot.arg.trim_end_matches('/'), candidate);
            if has_local_index
                && let Some(detail) =
                    self.try_skip_unchanged_preindexed_by_source_version(source_index, &url, candidate)
            {
                return Ok(detail);
            }

            let mut request = self.client.get(&url);
            if has_local_index {
                if let Some(etag) = &source_snapshot.etag
                    && let Ok(value) = HeaderValue::from_str(etag)
                {
                    request = request.header(IF_NONE_MATCH, value);
                }
                if let Some(last_modified) = &source_snapshot.last_modified
                    && let Ok(value) = HeaderValue::from_str(last_modified)
                {
                    request = request.header(IF_MODIFIED_SINCE, value);
                }
            }

            match request.send() {
                Ok(response) if response.status() == StatusCode::NOT_MODIFIED && has_local_index => {
                    let source = &mut self.store.sources[source_index];
                    update_preindexed_http_validators(source, response.headers());
                    source.last_update = Some(Utc::now());
                    return Ok(format!("already up to date from {}", candidate));
                }
                Ok(response) if response.status().is_success() => {
                    let header_version = response
                        .headers()
                        .get("x-ms-meta-sourceversion")
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned);
                    let headers = response.headers().clone();
                    // A candidate whose body cannot be read or carries no index is skipped like
                    // a failed request, so a broken source2.msix still falls back to source.msix.
                    let downloaded = response
                        .bytes()
                        .context("failed to read preindexed package bytes")
                        .and_then(|bytes| {
                            let payload = bytes.to_vec();
                            extract_zip_member(&payload, "Public/index.db")
                                .context("preindexed package did not contain Public/index.db")
                                .map(|index_bytes| (payload, index_bytes))
                        });
                    let (payload, index_bytes) = match downloaded {
                        Ok(downloaded) => downloaded,
                        Err(error) => {
                            last_error = Some(error.context(format!("candidate {candidate} was unusable")));
                            continue;
                        }
                    };

                    fs::write(self.preindexed_package_path(&source_snapshot), &payload)
                        .context("failed to persist source package")?;
                    let temp_index_path = state_dir.join(format!(
                        "index.{}.tmp",
                        Utc::now().timestamp_nanos_opt().unwrap_or_default()
                    ));
                    fs::write(&temp_index_path, index_bytes).context("failed to persist temporary source index")?;
                    if let Err(error) = replace_file(&temp_index_path, &index_path) {
                        let _ = fs::remove_file(&temp_index_path);
                        return Err(error).context("failed to persist source index");
                    }
                    // The new index.db is a fresh database; any WAL/SHM sidecars
                    // left from the previous one no longer match it and would make
                    // SQLite recover against the wrong database. Drop them so the
                    // next open starts clean.
                    remove_sqlite_sidecars(&index_path);
                    let source = &mut self.store.sources[source_index];
                    source.last_update = Some(Utc::now());
                    source.source_version = header_version;
                    update_preindexed_http_validators(source, &headers);
                    return Ok(format!("downloaded {}", candidate));
                }
                Ok(response) => {
                    last_error = Some(anyhow!("candidate {} returned HTTP {}", candidate, response.status()));
                }
                Err(error) => {
                    last_error = Some(anyhow!("candidate {} failed: {error}", candidate));
                }
            }
        }

        Err(last_error.unwrap_or_else(|| anyhow!("no preindexed source candidate succeeded")))
    }

    fn update_preindexed_pinned(&mut self, source_index: usize) -> Result<String> {
        let source_snapshot = self.store.sources[source_index].clone();
        let client = self
            .build_source_http_client(source_snapshot.kind, &source_snapshot.trusted_ca)?
            .unwrap_or_else(|| self.client.clone());
        let state_dir = self.source_state_dir(&source_snapshot);
        fs::create_dir_all(&state_dir).context("failed to create source state directory")?;
        let index_path = self.preindexed_index_path(&source_snapshot);
        let has_local_index = index_path.exists();

        const MAX_SOURCE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
        let mut last_error = None;
        for candidate in PREINDEXED_CANDIDATES {
            let url = format!("{}/{}", source_snapshot.arg.trim_end_matches('/'), candidate);
            if has_local_index
                && let Some(detail) = self.try_skip_unchanged_preindexed_by_source_version_with_client(
                    &client,
                    source_index,
                    &url,
                    candidate,
                )
            {
                return Ok(detail);
            }

            let mut request = client.get(&url);
            if has_local_index {
                if let Some(etag) = &source_snapshot.etag
                    && let Ok(value) = HeaderValue::from_str(etag)
                {
                    request = request.header(IF_NONE_MATCH, value);
                }
                if let Some(last_modified) = &source_snapshot.last_modified
                    && let Ok(value) = HeaderValue::from_str(last_modified)
                {
                    request = request.header(IF_MODIFIED_SINCE, value);
                }
            }

            let response = match request.send() {
                Ok(response) => response,
                Err(error) => {
                    last_error = Some(anyhow!("candidate {candidate} failed: {error}"));
                    continue;
                }
            };
            if response.status() == StatusCode::NOT_MODIFIED && has_local_index {
                let source = &mut self.store.sources[source_index];
                update_preindexed_http_validators(source, response.headers());
                source.last_update = Some(Utc::now());
                return Ok(format!("already up to date from {candidate}"));
            }
            if !response.status().is_success() {
                last_error = Some(anyhow!("candidate {candidate} returned HTTP {}", response.status()));
                continue;
            }
            if response
                .content_length()
                .is_some_and(|length| length > MAX_SOURCE_BYTES)
            {
                bail!("source MSIX {candidate} exceeds the 2 GiB size limit");
            }
            let header_version = response
                .headers()
                .get("x-ms-meta-sourceversion")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let headers = response.headers().clone();

            let mut payload = Vec::new();
            response
                .take(MAX_SOURCE_BYTES + 1)
                .read_to_end(&mut payload)
                .with_context(|| format!("failed to read preindexed package {candidate}"))?;
            if payload.len() as u64 > MAX_SOURCE_BYTES {
                bail!("source MSIX {candidate} exceeds the 2 GiB size limit");
            }

            // Once a candidate returns HTTP 200 OK, never fall back to an unsigned candidate if
            // signature, pin, or index validation fails.
            let stamp = Utc::now().timestamp_nanos_opt().unwrap_or_default();
            let package_temp = state_dir.join(format!("{candidate}.{stamp}.tmp.msix"));
            let index_temp = state_dir.join(format!("index.{stamp}.tmp"));
            let result = (|| -> Result<()> {
                let mut package_file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&package_temp)
                    .context("failed to create temporary source package")?;
                package_file.write_all(&payload)?;
                package_file.sync_all()?;
                drop(package_file);

                let index_bytes = homebrew_source::verify_source_msix(&package_temp, &payload, &source_snapshot)?;
                let mut index_file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&index_temp)
                    .context("failed to create temporary verified source index")?;
                index_file.write_all(&index_bytes)?;
                index_file.sync_all()?;
                drop(index_file);

                Self::validate_preindexed_sqlite_index(&index_temp, source_snapshot.kind)?;
                replace_file(&index_temp, &index_path).context("failed to activate verified source index")?;
                remove_sqlite_sidecars(&index_path);
                replace_file(&package_temp, &self.preindexed_package_path(&source_snapshot))
                    .context("failed to persist verified source package")?;
                Ok(())
            })();
            if let Err(error) = result {
                let _ = fs::remove_file(&package_temp);
                let _ = fs::remove_file(&index_temp);
                return Err(error);
            }

            let source = &mut self.store.sources[source_index];
            source.last_update = Some(Utc::now());
            source.source_version = header_version;
            update_preindexed_http_validators(source, &headers);
            return Ok(format!("downloaded and verified {candidate}"));
        }

        Err(last_error.unwrap_or_else(|| anyhow!("no preindexed source candidate succeeded")))
    }

    fn update_homebrew_preindexed(&mut self, source_index: usize) -> Result<String> {
        if cfg!(windows) {
            bail!("Homebrew static sources are only supported on native macOS and Linux clients.");
        }
        let source_snapshot = self.store.sources[source_index].clone();
        if source_snapshot
            .publisher
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .is_none()
        {
            bail!("Homebrew source has no expected publisher configured");
        }
        validate_homebrew_source_base_url(&source_snapshot.arg)?;
        let state_dir = self.source_state_dir(&source_snapshot);
        fs::create_dir_all(&state_dir).context("failed to create Homebrew source state directory")?;
        let url = format!("{}/brew.msix", source_snapshot.arg.trim_end_matches('/'));
        let mut client_builder = Client::builder()
            .user_agent(&self.user_agent)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(StdDuration::from_secs(30 * 60));
        for anchor in &source_snapshot.trusted_ca {
            client_builder = client_builder.add_root_certificate(load_homebrew_trust_anchor(anchor)?);
        }
        let client = client_builder
            .build()
            .context("failed to build non-redirecting Homebrew source HTTP client")?;
        let response = client
            .get(&url)
            .send()
            .with_context(|| format!("failed to download Homebrew source package from {url}"))?
            .error_for_status()
            .with_context(|| format!("Homebrew source request failed for {url}"))?;
        const MAX_SOURCE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
        if response
            .content_length()
            .is_some_and(|length| length > MAX_SOURCE_BYTES)
        {
            bail!("Homebrew source MSIX exceeds the 2 GiB size limit");
        }
        let headers = response.headers().clone();
        let stamp = Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let package_temp = state_dir.join(format!("brew.{stamp}.tmp.msix"));
        let index_temp = state_dir.join(format!("index.{stamp}.tmp"));
        let result = (|| {
            let mut package_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&package_temp)
                .context("failed to create temporary Homebrew source package")?;
            let copied = std::io::copy(&mut response.take(MAX_SOURCE_BYTES + 1), &mut package_file)
                .context("failed to read Homebrew source package")?;
            if copied > MAX_SOURCE_BYTES {
                bail!("Homebrew source MSIX exceeds the 2 GiB size limit");
            }
            package_file
                .sync_all()
                .context("failed to flush temporary Homebrew source package")?;
            drop(package_file);

            let index_bytes = homebrew_source::verify_msix(&package_temp, &source_snapshot)?;
            let mut index_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&index_temp)
                .context("failed to create temporary verified Homebrew source index")?;
            index_file
                .write_all(&index_bytes)
                .context("failed to persist temporary verified Homebrew source index")?;
            index_file
                .sync_all()
                .context("failed to flush temporary verified Homebrew source index")?;
            drop(index_file);

            let connection = Self::open_sqlite_connection(index_temp.clone())?;
            query_v2_matches(&connection, &PackageQuery::default(), SearchSemantics::Many)
                .context("verified Homebrew source index has an unsupported schema")?;
            drop(connection);

            let index_path = self.preindexed_index_path(&source_snapshot);
            replace_file(&index_temp, &index_path).context("failed to activate verified Homebrew source index")?;
            remove_sqlite_sidecars(&index_path);
            replace_file(&package_temp, &self.preindexed_package_path(&source_snapshot))
                .context("failed to persist verified Homebrew source package")?;
            Ok::<_, anyhow::Error>(())
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(&package_temp);
            let _ = fs::remove_file(&index_temp);
            return Err(error);
        }

        let source = &mut self.store.sources[source_index];
        source.last_update = Some(Utc::now());
        source.source_version = headers
            .get("x-ms-meta-sourceversion")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        update_preindexed_http_validators(source, &headers);
        Ok("downloaded and verified brew.msix".to_owned())
    }

    fn try_skip_unchanged_preindexed_by_source_version(
        &mut self,
        source_index: usize,
        url: &str,
        candidate: &str,
    ) -> Option<String> {
        let client = self.client.clone();
        self.try_skip_unchanged_preindexed_by_source_version_with_client(&client, source_index, url, candidate)
    }

    fn try_skip_unchanged_preindexed_by_source_version_with_client(
        &mut self,
        client: &Client,
        source_index: usize,
        url: &str,
        candidate: &str,
    ) -> Option<String> {
        let current_version = self.store.sources[source_index].source_version.as_deref()?;
        let response = client.head(url).send().ok()?;
        if !response.status().is_success() {
            return None;
        }

        let header_version = response
            .headers()
            .get("x-ms-meta-sourceversion")
            .and_then(|value| value.to_str().ok())?;
        if !header_version.eq_ignore_ascii_case(current_version) {
            return None;
        }

        let source = &mut self.store.sources[source_index];
        update_preindexed_http_validators(source, response.headers());
        source.last_update = Some(Utc::now());
        Some(format!("already up to date from {} (v{})", candidate, header_version))
    }

    fn update_rest(&mut self, source_index: usize) -> Result<String> {
        let info = self.fetch_rest_information(source_index, true)?;
        let source = &mut self.store.sources[source_index];
        if !info.source_identifier.is_empty() {
            source.identifier = info.source_identifier.clone();
        }
        source.last_update = Some(Utc::now());
        source.source_version = choose_contract(&info.server_supported_versions).map(str::to_owned);
        Ok("refreshed information cache".to_owned())
    }

    fn load_rest_information(&mut self, source_index: usize) -> Result<RestInformation> {
        let source = self.source_clone(source_index);
        let cache_path = self.rest_information_cache_path(&source);

        if cache_path.exists() {
            let cache = serde_json::from_slice::<RestInfoCache>(
                &fs::read(&cache_path).context("failed to read REST information cache")?,
            )
            .context("failed to parse REST information cache")?;
            if cache.expires_at > Utc::now() {
                return Ok(cache.value);
            }
        }

        self.fetch_rest_information(source_index, true)
    }

    fn fetch_rest_information(&mut self, source_index: usize, persist: bool) -> Result<RestInformation> {
        let source = self.source_clone(source_index);
        let url = format!("{}/information", source.arg.trim_end_matches('/'));
        let response = self
            .client
            .get(url)
            .send()
            .context("REST information request failed")?
            .error_for_status()
            .context("REST information request returned an error")?;

        let cache_control = cache_control_header(&response);
        let json =
            serde_json::from_slice::<JsonValue>(&response.bytes().context("failed to read REST information response")?)
                .context("failed to parse REST information response")?;
        let data = json
            .get("Data")
            .cloned()
            .ok_or_else(|| anyhow!("REST information response missing Data"))?;
        let info = serde_json::from_value::<RestInformation>(data)
            .context("failed to deserialize REST information payload")?;

        if persist {
            let cache_path = self.rest_information_cache_path(&source);
            if cache_control_forbids_caching(cache_control.as_deref()) {
                // Drop any earlier entry too, so the next lookup asks the server again.
                let _ = fs::remove_file(&cache_path);
            } else {
                let cache = RestInfoCache {
                    expires_at: rest_information_cache_expiry(
                        Utc::now(),
                        parse_cache_control_max_age(cache_control.as_deref()),
                    ),
                    value: info.clone(),
                };
                write_json(cache_path, &cache)?;
            }
        }

        Ok(info)
    }

    fn load_v2_version_data(
        &self,
        source: &SourceRecord,
        package_rowid: i64,
        package_hash: &str,
    ) -> Result<(Vec<PackageVersionDataEntry>, PathBuf)> {
        let connection = Self::open_sqlite_connection(self.preindexed_index_path(source))
            .context("failed to reopen preindexed index for V2 version data")?;
        let package_hash = package_hash.to_ascii_lowercase();
        let package_id = query_optional_value(
            &connection,
            "SELECT id FROM packages WHERE rowid = ?1",
            vec![SqlValue::Integer(package_rowid)],
            |row| row_string(row, 0),
        )?
        .ok_or_else(|| anyhow!("failed to resolve package id for V2 version data"))?;
        let relative_path = package_version_data_relative_path(&package_id, &package_hash);
        let file = self.get_cached_source_file("V2_PVD", source, &relative_path, Some(&package_hash))?;
        let yaml = decompress_mszyml(&file.bytes)?;
        let document =
            serde_yaml::from_str::<PackageVersionDataDocument>(&yaml).context("failed to parse versionData.mszyml")?;
        Ok((document.versions, file.path))
    }

    fn get_cached_source_file(
        &self,
        bucket: &str,
        source: &SourceRecord,
        relative_path: &str,
        expected_hash: Option<&str>,
    ) -> Result<CachedBytes> {
        let segments = validated_source_relative_segments(relative_path)?;
        let normalized_relative = segments.join("/");
        let cache_dir = temp_cache_path(&self.app_root, bucket, &source.identifier);
        let cache_path = segments
            .iter()
            .fold(cache_dir.clone(), |path, segment| path.join(segment));
        if !cache_path.starts_with(&cache_dir) {
            bail!("source file path '{relative_path}' escapes the source cache");
        }

        if cache_path.exists() {
            let cached = fs::read(&cache_path).context("failed to read cached source file")?;
            if hash_matches(expected_hash, &cached) {
                return Ok(CachedBytes {
                    path: cache_path,
                    bytes: cached,
                });
            }
        }

        let url = format!("{}/{}", source.arg.trim_end_matches('/'), normalized_relative);
        let client = self.client_for_source(source)?;
        let response = client
            .get(url)
            .send()
            .context("failed to fetch source file")?
            .error_for_status()
            .context("source file request returned an error")?;
        let bytes = response.bytes().context("failed to read source file body")?.to_vec();

        if let Some(hash) = expected_hash {
            verify_hash(hash, &bytes)?;
        }

        if let Some(parent) = cache_path.parent() {
            fs::create_dir_all(parent).context("failed to create cache directory")?;
        }
        fs::write(&cache_path, &bytes).context("failed to write cache file")?;

        Ok(CachedBytes {
            path: cache_path,
            bytes,
        })
    }

    fn client_for_source(&self, source: &SourceRecord) -> Result<Client> {
        if source.kind != SourceKind::HomebrewPreIndexed {
            return Ok(self.client.clone());
        }

        let mut builder = Client::builder()
            .user_agent(&self.user_agent)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(StdDuration::from_secs(30 * 60));
        for anchor in &source.trusted_ca {
            builder = builder.add_root_certificate(load_homebrew_trust_anchor(anchor)?);
        }
        builder
            .build()
            .context("failed to build non-redirecting Homebrew source HTTP client")
    }

    /// Fetches a REST manifest. Like the C# implementation (and WinGet), REST manifests are
    /// not cached on disk: a persistent cache keyed by version never noticed a republished
    /// manifest, and msstore versions are all "Unknown".
    fn fetch_rest_manifest(
        &mut self,
        source: &SourceRecord,
        package_id: &str,
        version: &str,
        channel: &str,
    ) -> Result<Vec<u8>> {
        let info = self.load_rest_information_by_name(&source.name)?;
        let contract = choose_contract(&info.server_supported_versions)
            .ok_or_else(|| anyhow!("no compatible REST contract for {}", source.name))?;
        let url = rest_package_manifest_url(&source.arg, package_id);
        let params = build_rest_manifest_query_params(version, channel, &info);

        let response = self
            .client
            .get(url)
            .header("Version", contract)
            .query(&params)
            .send()
            .context("REST manifest request failed")?;
        read_rest_response_body(response, "REST manifest")?.ok_or_else(|| {
            anyhow!(
                "No manifest found for package '{package_id}' version '{version}' in source '{}'",
                source.name
            )
        })
    }

    fn load_rest_information_by_name(&mut self, name: &str) -> Result<RestInformation> {
        let index = self
            .store
            .sources
            .iter()
            .position(|source| source.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| anyhow!("source '{name}' was not configured"))?;
        self.load_rest_information(index)
    }

    fn resolve_source_indexes(&self, source_name: Option<&str>) -> Result<Vec<usize>> {
        if let Some(name) = source_name {
            if let Some(index) = self
                .store
                .sources
                .iter()
                .position(|source| source.name.eq_ignore_ascii_case(name))
            {
                return Ok(vec![index]);
            }

            let index = self
                .store
                .sources
                .iter()
                .position(|source| source.identifier.eq_ignore_ascii_case(name))
                .ok_or_else(|| anyhow!("source '{name}' was not configured"))?;
            return Ok(vec![index]);
        }

        let mut indexes: Vec<_> = self
            .store
            .sources
            .iter()
            .enumerate()
            .filter(|(_, source)| !source.explicit)
            .collect();
        indexes.sort_by(|(left_index, left_source), (right_index, right_source)| {
            right_source
                .priority
                .cmp(&left_source.priority)
                .then_with(|| left_index.cmp(right_index))
        });
        Ok(indexes.into_iter().map(|(index, _)| index).collect())
    }

    fn source_clone(&self, index: usize) -> SourceRecord {
        self.store.sources[index].clone()
    }

    fn refresh_system_winget_sources(&mut self) -> Result<()> {
        self.store = match self.source_mode {
            EffectiveSourceMode::Private => self.store.clone(),
            EffectiveSourceMode::SystemWingetDirect => load_system_winget_source_store()?,
            EffectiveSourceMode::SystemWingetMirror => refresh_system_winget_mirror_store(&self.app_root)?,
        };
        Ok(())
    }

    /// A query must not fail because the sources could not be re-mirrored: the cached
    /// mirror is what the previous queries already ran against. Mutating commands keep
    /// using the strict refresh above, since they have to see the real source list.
    fn refresh_system_winget_sources_for_query(&mut self) -> Option<String> {
        self.refresh_system_winget_sources_for_query_with_max_age(StdDuration::from_secs(
            SYSTEM_WINGET_MIRROR_AUTO_REFRESH_MINUTES * 60,
        ))
    }

    fn refresh_system_winget_sources_for_query_with_max_age(&mut self, max_age: StdDuration) -> Option<String> {
        match self.source_mode {
            EffectiveSourceMode::Private => None,
            EffectiveSourceMode::SystemWingetDirect => match load_system_winget_source_store() {
                Ok(store) => {
                    self.store = store;
                    None
                }
                Err(error) => Some(system_winget_source_refresh_warning(&error)),
            },
            EffectiveSourceMode::SystemWingetMirror => {
                if system_winget_mirror_is_fresh(&self.app_root, max_age) {
                    return None;
                }

                match refresh_system_winget_mirror_store(&self.app_root) {
                    Ok(store) => {
                        self.store = store;
                        None
                    }
                    Err(error) => Some(system_winget_source_refresh_warning(&error)),
                }
            }
        }
    }

    fn update_system_winget_sources(&mut self, source_name: Option<&str>) -> Result<Vec<SourceUpdateResult>> {
        self.refresh_system_winget_sources()?;
        let selected_names: Vec<_> = if source_name.is_none() {
            self.store.sources.iter().map(|source| source.name.clone()).collect()
        } else {
            self.resolve_source_indexes(source_name)?
                .into_iter()
                .map(|index| self.store.sources[index].name.clone())
                .collect()
        };

        // A source may be selected by its identifier, but `winget source update --name`
        // only knows source names, so hand WinGet the name it was resolved to.
        let winget_name = source_name.and_then(|_| selected_names.first().cloned());
        let detail = system_winget_update_sources(winget_name.as_deref())?;
        self.refresh_system_winget_sources()?;

        Ok(selected_names
            .into_iter()
            .filter_map(|name| {
                self.store
                    .sources
                    .iter()
                    .find(|source| source.name.eq_ignore_ascii_case(&name))
                    .map(|source| SourceUpdateResult {
                        name: source.name.clone(),
                        kind: source.kind,
                        detail: detail.clone(),
                        success: true,
                    })
            })
            .collect())
    }
}

#[derive(Debug)]
struct CachedBytes {
    path: PathBuf,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
struct V1SearchRow {
    manifest_rowid: i64,
    package_rowid: i64,
    version: String,
    channel: String,
    id: String,
    name: String,
    moniker: Option<String>,
    match_criteria: Option<String>,
}

#[derive(Debug, Clone)]
struct V1VersionRow {
    version: String,
    channel: String,
    pathpart_id: i64,
    manifest_hash: Option<String>,
}

#[derive(Debug, Clone)]
struct V2SearchRow {
    package_rowid: i64,
    package_hash: String,
    id: String,
    name: String,
    moniker: Option<String>,
    version: String,
    match_criteria: Option<String>,
}

fn list_query_needs_available_lookup(query: &ListQuery) -> bool {
    query.query.is_some()
        || query.id.is_some()
        || query.name.is_some()
        || query.moniker.is_some()
        || query.tag.is_some()
        || query.command.is_some()
}

fn package_query_from_list_query(query: &ListQuery) -> PackageQuery {
    PackageQuery {
        query: query.query.clone(),
        id: query.id.clone(),
        name: query.name.clone(),
        moniker: query.moniker.clone(),
        tag: query.tag.clone(),
        command: query.command.clone(),
        source: query.source.clone(),
        count: Some(LIST_LOOKUP_MAX_RESULTS),
        exact: query.exact,
        version: None,
        channel: None,
        locale: None,
        installer_type: None,
        installer_architecture: None,
        platform: None,
        os_version: None,
        install_scope: query.install_scope.clone(),
    }
}

fn allow_loose_list_correlation(query: &ListQuery) -> bool {
    !query.exact && (query.query.is_some() || query.id.is_some() || query.name.is_some())
}

fn installed_package_has_upgrade(package: &InstalledPackage) -> bool {
    if is_greater_than_version_marker(&package.installed_version) || installed_package_has_unknown_version(package) {
        return false;
    }
    package
        .correlated
        .as_ref()
        .and_then(|candidate| candidate.version.as_deref())
        .is_some_and(|version| compare_version(version, &package.installed_version) == Ordering::Greater)
}

fn is_greater_than_version_marker(version: &str) -> bool {
    version.trim_start().starts_with('>')
}

fn installed_package_has_unknown_version(package: &InstalledPackage) -> bool {
    package.installed_version.eq_ignore_ascii_case("Unknown")
}

fn installed_package_matches_upgrade_filter(package: &InstalledPackage, query: &ListQuery) -> bool {
    // Hide RequireExplicitUpgrade rows from bulk `upgrade` (Edge, Steam,
    // Discord). Explicit `--id` filters surface them regardless.
    if package.correlated_requires_explicit_upgrade && !list_query_needs_available_lookup(query) {
        return false;
    }
    // Hide rows whose latest catalog version has no installer the host can
    // run — winget refuses to upgrade past an unusable architecture.
    if package.correlated_lacks_compatible_installer && !list_query_needs_available_lookup(query) {
        return false;
    }
    installed_package_has_upgrade(package)
        || (query.include_unknown && installed_package_has_unknown_version(package) && package.correlated.is_some())
}

/// Collapses installed entries that correlate to the same catalog package id
/// (case-insensitive within a source) down to a single representative — the
/// one with the highest installed version. Uncorrelated entries pass through
/// untouched; they can't appear in `upgrade` output anyway (the upgrade
/// filter requires a correlation), so they're effectively a no-op here.
fn dedupe_correlated_for_upgrade(packages: Vec<InstalledPackage>) -> Vec<InstalledPackage> {
    let mut by_id: HashMap<(String, String), InstalledPackage> = HashMap::new();
    let mut uncorrelated: Vec<InstalledPackage> = Vec::new();

    for package in packages {
        match package.correlated.as_ref() {
            Some(candidate) => {
                let key = (
                    candidate.id.to_ascii_lowercase(),
                    candidate.source_name.to_ascii_lowercase(),
                );
                let keep_new = match by_id.get(&key) {
                    Some(existing) => {
                        // Prefer rows whose `installed_version` was remapped to
                        // a catalog Version (via aMiV/aMaV). Comparing a raw
                        // ARP DisplayVersion like `40.10.18029` against the
                        // catalog's `10.0.300` is meaningless and would also
                        // hide the row that legitimately upgrades to it.
                        match (
                            package.installed_version_canonical,
                            existing.installed_version_canonical,
                        ) {
                            (true, false) => true,
                            (false, true) => false,
                            _ => {
                                compare_version(&package.installed_version, &existing.installed_version)
                                    == Ordering::Greater
                            }
                        }
                    }
                    None => true,
                };
                if keep_new {
                    by_id.insert(key, package);
                }
            }
            None => uncorrelated.push(package),
        }
    }

    let mut result = uncorrelated;
    result.extend(by_id.into_values());
    result
}

fn find_applicable_pin<'a>(item: &ListMatch, pins: &'a [PinRecord]) -> Option<&'a PinRecord> {
    let mut source_specific = None;
    let mut source_agnostic = None;

    for pin in pins {
        if !pin.package_id.eq_ignore_ascii_case(&item.id) && !pin.package_id.eq_ignore_ascii_case(&item.local_id) {
            continue;
        }

        if pin.source_id.is_empty() {
            if source_agnostic.is_none() {
                source_agnostic = Some(pin);
            }
        } else if item
            .source_name
            .as_deref()
            .is_some_and(|source| pin.source_id.eq_ignore_ascii_case(source))
        {
            source_specific = Some(pin);
            break;
        }
    }

    source_specific.or(source_agnostic)
}

/// Whether `pin` prevents upgrading to `target_version`, following WinGet's pin
/// semantics: Blocking always blocks, Pinning blocks unless pinned packages are
/// included (`--include-pinned` or an explicit single-package upgrade), and
/// Gating only allows versions inside the gated range.
pub fn pin_blocks_upgrade(pin: &PinRecord, target_version: &str, include_pinned: bool) -> bool {
    match pin.pin_type {
        PinType::Blocking => true,
        PinType::Pinning => !include_pinned,
        PinType::Gating => {
            !target_version.trim().is_empty() && !version_matches_pin_pattern(target_version, &pin.version)
        }
    }
}

/// Pin check for the implicit (`upgrade` / `upgrade --all`) path.
#[cfg(test)]
fn is_upgrade_blocked_by_pin(item: &ListMatch, pins: &[PinRecord]) -> bool {
    upgrade_blocked_by_pin(item, pins, false)
}

/// Whether a pin hides `item` from the upgrade list. `include_pinned` relaxes
/// only Pinning pins, as in WinGet's `EvaluatePinnedStateForVersion`: Blocking
/// pins still block and Gating pins still reject versions outside their range.
fn upgrade_blocked_by_pin(item: &ListMatch, pins: &[PinRecord], include_pinned: bool) -> bool {
    let Some(available_version) = item.available_version.as_deref() else {
        return false;
    };
    let Some(pin) = find_applicable_pin(item, pins) else {
        return false;
    };

    pin_blocks_upgrade(pin, available_version, include_pinned)
}

/// Mirrors WinGet's `GatedVersion::IsValidVersion`: a pattern ending in `.*`
/// matches versions whose leading parts equal the pattern's parts (missing
/// version parts count as 0); any other pattern must equal the version. Parts
/// are compared as versions, so `1.2.*` matches `1.2`, `1.2.0` and `1.2.5` but
/// not `1.20`, and `1.2` equals `1.2.0`.
fn version_matches_pin_pattern(version: &str, pattern: &str) -> bool {
    let pattern = pattern.trim();
    if pattern.is_empty() || pattern == "*" {
        return true;
    }

    let gate_parts = pattern.split('.').map(str::trim).collect::<Vec<_>>();
    let Some((last, prefix)) = gate_parts.split_last() else {
        return true;
    };
    if *last != "*" {
        return compare_version(version, pattern) == Ordering::Equal;
    }

    let version_parts = version.trim().split('.').map(str::trim).collect::<Vec<_>>();
    prefix.iter().enumerate().all(|(index, gate_part)| {
        let version_part = version_parts.get(index).copied().unwrap_or("0");
        compare_version(version_part, gate_part) == Ordering::Equal
    })
}

fn list_match_from_installed(package: InstalledPackage, sources: &[SourceRecord]) -> ListMatch {
    let available_version = package.correlated.as_ref().and_then(|candidate| {
        candidate.version.as_ref().and_then(|candidate_version| {
            if !is_greater_than_version_marker(&package.installed_version)
                && (installed_package_has_unknown_version(&package)
                    || compare_version(candidate_version, &package.installed_version) == Ordering::Greater)
            {
                Some(candidate_version.clone())
            } else {
                None
            }
        })
    });
    let mut source_name = package
        .correlated
        .as_ref()
        .map(|candidate| candidate.source_name.clone())
        .filter(|value| !value.is_empty());
    let mut id = package
        .correlated
        .as_ref()
        .map(|candidate| candidate.id.clone())
        .unwrap_or_else(|| package.local_id.clone());

    if source_name.is_none()
        && let Some(package_id) = package
            .winget_package_identifier
            .as_deref()
            .filter(|value| !value.trim().is_empty())
    {
        id = package_id.to_owned();
        source_name = package
            .winget_source_identifier
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .map(|identifier| source_name_from_identifier(identifier, sources));
    }

    if source_name.is_none()
        && let Some((local_package_id, local_source_name)) =
            winget_package_identity_from_local_id(&package.local_id, sources)
    {
        id = local_package_id;
        source_name = Some(local_source_name);
    }

    ListMatch {
        name: package.name,
        id,
        local_id: package.local_id,
        installed_version: package.installed_version,
        available_version,
        source_name,
        publisher: package.publisher,
        scope: package.scope,
        installer_category: package.installer_category,
        install_location: package.install_location,
        package_family_names: package.package_family_names,
        product_codes: package.product_codes,
        upgrade_codes: package.upgrade_codes,
    }
}

fn suppress_duplicate_available_versions(matches: Vec<ListMatch>) -> Vec<ListMatch> {
    let mut grouped: HashMap<(String, String), Vec<usize>> = HashMap::new();
    for (index, item) in matches.iter().enumerate() {
        let Some(source_name) = item.source_name.as_ref().filter(|value| !value.trim().is_empty()) else {
            continue;
        };
        grouped
            .entry((source_name.to_ascii_lowercase(), item.id.to_ascii_lowercase()))
            .or_default()
            .push(index);
    }

    let mut keep = BTreeSet::new();
    for indexes in grouped.values().filter(|indexes| indexes.len() > 1) {
        let Some(best) = indexes
            .iter()
            .map(|index| matches[*index].installed_version.as_str())
            .max_by(|left, right| compare_version(left, right))
        else {
            continue;
        };
        for index in indexes {
            if compare_version(&matches[*index].installed_version, best) == Ordering::Equal {
                keep.insert(*index);
            }
        }
    }

    matches
        .into_iter()
        .enumerate()
        .map(|(index, mut item)| {
            if item.available_version.is_some() && !keep.contains(&index) {
                let is_duplicate = item
                    .source_name
                    .as_ref()
                    .map(|source_name| {
                        grouped
                            .get(&(source_name.to_ascii_lowercase(), item.id.to_ascii_lowercase()))
                            .is_some_and(|indexes| indexes.len() > 1)
                    })
                    .unwrap_or(false);
                if is_duplicate {
                    item.available_version = None;
                }
            }
            item
        })
        .collect()
}

fn source_name_from_identifier(identifier: &str, sources: &[SourceRecord]) -> String {
    sources
        .iter()
        .find(|source| source.identifier.eq_ignore_ascii_case(identifier))
        .map(|source| source.name.clone())
        .unwrap_or_else(|| identifier.to_owned())
}

fn winget_package_identity_from_local_id(local_id: &str, sources: &[SourceRecord]) -> Option<(String, String)> {
    let package_id_start_index = local_id.rfind('\\').map_or(0, |index| index + 1);
    for source in sources {
        let source_suffix = format!("_{}", source.identifier);
        let Some(source_identifier_start_index) = local_id.len().checked_sub(source_suffix.len()) else {
            continue;
        };
        // `get` rather than indexing: the offset is computed in bytes and may fall inside a
        // multi-byte character of a non-ASCII registry key name (e.g. "Äpfel Editor").
        if !local_id
            .get(source_identifier_start_index..)
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(&source_suffix))
        {
            continue;
        }
        if source_identifier_start_index <= package_id_start_index {
            return None;
        }
        let package_id = local_id[package_id_start_index..source_identifier_start_index].to_owned();
        if package_id.trim().is_empty() {
            return None;
        }
        return Some((package_id, source.name.clone()));
    }
    None
}

fn list_sort_weight(package: &InstalledPackage) -> usize {
    if package.local_id.starts_with("ARP\\") {
        0
    } else if package.name.contains(".SparseApp") || package.local_id.contains(".SparseApp_") {
        1
    } else {
        2
    }
}

fn list_package_matches(package: &InstalledPackage, query: &ListQuery) -> bool {
    let correlated = package.correlated.as_ref();

    if let Some(value) = &query.id {
        let local_match = matches_text(&package.local_id, value, query.exact);
        let correlated_match = correlated
            .map(|candidate| matches_text(&candidate.id, value, query.exact))
            .unwrap_or(false);
        if !local_match && !correlated_match {
            return false;
        }
    }

    // Like `--id`, `--name` also matches through the correlated catalog
    // package: WinGet's installed search runs the request against the
    // available sources too and maps those results back to installed rows.
    if let Some(value) = &query.name
        && !matches_text(&package.name, value, query.exact)
        && !correlated.is_some_and(|candidate| matches_text(&candidate.name, value, query.exact))
    {
        return false;
    }

    if let Some(value) = &query.product_code
        && !package
            .product_codes
            .iter()
            .any(|code| code.eq_ignore_ascii_case(value))
    {
        return false;
    }

    if let Some(value) = &query.version
        && !package.installed_version.eq_ignore_ascii_case(value)
    {
        return false;
    }

    if let Some(value) = &query.query {
        // WinGet's query search first looks for an exact (folded) match on
        // the system reference strings — PackageFamilyName, ProductCode and
        // UpgradeCode — before the Id/Name/Moniker/Command/Tag fields.
        let system_reference_match = package
            .package_family_names
            .iter()
            .chain(&package.product_codes)
            .chain(&package.upgrade_codes)
            .any(|reference| reference.eq_ignore_ascii_case(value));
        let local_match = system_reference_match
            || matches_text(&package.name, value, query.exact)
            || matches_text(&package.local_id, value, query.exact);
        let correlated_match = correlated
            .map(|candidate| {
                matches_text(&candidate.id, value, query.exact) || matches_text(&candidate.name, value, query.exact)
            })
            .unwrap_or(false);
        if !local_match && !correlated_match {
            return false;
        }
    }

    if let Some(source) = &query.source
        && correlated
            .map(|candidate| !candidate.source_name.eq_ignore_ascii_case(source))
            .unwrap_or(true)
    {
        return false;
    }

    !((query.moniker.is_some() || query.tag.is_some() || query.command.is_some()) && correlated.is_none())
}

fn manifest_matches_installed_package_family_name(manifest: &Manifest, installed_pfns: &[String]) -> bool {
    if installed_pfns.is_empty() {
        return false;
    }
    manifest.installers.iter().any(|installer| {
        installer.package_family_name.as_deref().is_some_and(|pfn| {
            installed_pfns
                .iter()
                .any(|installed| installed.eq_ignore_ascii_case(pfn))
        })
    })
}

fn correlate_installed_package_from_located(
    package: &InstalledPackage,
    located_matches: &[LocatedMatch],
) -> Option<SearchMatch> {
    for located in located_matches {
        let MatchLocator::Rest {
            package_family_names,
            product_codes,
            upgrade_codes,
            ..
        } = &located.locator
        else {
            continue;
        };

        let pfn_match = !package.package_family_names.is_empty()
            && package.package_family_names.iter().any(|installed_pfn| {
                package_family_names
                    .iter()
                    .any(|candidate_pfn| candidate_pfn.eq_ignore_ascii_case(installed_pfn))
            });
        let product_code_match = !package.product_codes.is_empty()
            && package.product_codes.iter().any(|installed_code| {
                product_codes
                    .iter()
                    .any(|candidate_code| candidate_code.eq_ignore_ascii_case(installed_code))
            });
        let upgrade_code_match = !package.upgrade_codes.is_empty()
            && package.upgrade_codes.iter().any(|installed_code| {
                upgrade_codes
                    .iter()
                    .any(|candidate_code| candidate_code.eq_ignore_ascii_case(installed_code))
            });

        if pfn_match || product_code_match || upgrade_code_match {
            return Some(located.display.clone());
        }
    }

    None
}

fn correlate_installed_package(
    package: &InstalledPackage,
    candidates: &[SearchMatch],
    allow_loose_name_match: bool,
) -> Option<SearchMatch> {
    // MSIX entries can only be correlated through their PackageFamilyName.
    // That lookup happens earlier in `correlate_installed_via_index`; if it
    // didn't find a match, name-based fallback is wrong — the catalog
    // doesn't carry this MSIX's identity, so any name collision (e.g. the
    // self-updating `Microsoft Edge Stable` MSIX or the Store stub
    // `Notepad++` MSIX) would manufacture a phantom correlation that winget
    // doesn't make.
    if package.local_id.starts_with("MSIX\\") {
        return None;
    }

    let installed_name = normalize_correlation_name(&package.name);
    let installed_name_lower = package.name.to_ascii_lowercase();
    let candidate_names = correlation_name_candidates(&package.name);

    let mut scored: Vec<(i32, SearchMatch)> = candidates
        .iter()
        .filter_map(|candidate| {
            let candidate_name = normalize_correlation_name(&candidate.name);
            let base_score = if candidate.id.eq_ignore_ascii_case(&package.local_id) {
                1000
            } else if candidate_names.iter().any(|name| {
                let normalized = normalize_correlation_name(name);
                normalized == candidate_name
            }) {
                900
            } else if allow_loose_name_match && candidate_name.len() >= 6 && installed_name.contains(&candidate_name) {
                700
            } else {
                0
            };

            if base_score == 0 {
                return None;
            }

            // Tiebreaker so we pick the *right* candidate when multiple catalog
            // entries collapse to the same normalized name or all loose-match a
            // long installed name. Two failure modes this addresses:
            //   • `Notepad++` and `Notepad--` both normalize to `notepad` (the
            //     alphanumeric filter strips `+`/`-`), so both score 900 and
            //     `max_by_key` arbitrarily picked the latter.
            //   • Loose substring match picks up `Studio` inside
            //     `...from Visual Studio` and lets `ZeroBrane.Studio` outrank
            //     `Microsoft.DotNet.SDK.10` when both score 700.
            // The bonus rewards catalog names that appear verbatim in the
            // installed display name — strongly when they anchor the start,
            // weaker when they're embedded.
            let candidate_lower = candidate.name.to_ascii_lowercase();
            let prefix_bonus = if installed_name_lower.starts_with(&candidate_lower) {
                100
            } else if installed_name_lower.contains(&candidate_lower) {
                50
            } else {
                0
            };

            Some((base_score + prefix_bonus, candidate.clone()))
        })
        .collect();

    scored.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let mut iter = scored.into_iter();
    let (top_score, top_match) = iter.next()?;

    // Reject ambiguous wins. When the user has e.g. `Git` (publisher "The Git
    // Development Community") installed, both `Git.Git` and `Microsoft.Git`
    // normalize their names to `git` and tie at the same score — the only
    // signal that disambiguates them, publisher, isn't part of this scoring
    // function. winget refuses the correlation in this case (the install
    // shows up with an empty Source); we do the same to avoid manufacturing
    // a fake upgrade against the wrong package.
    if let Some((next_score, _)) = iter.next()
        && next_score == top_score
    {
        return None;
    }
    Some(top_match)
}

fn correlation_name_candidates(name: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    candidates.push(name.trim().to_owned());

    let mut trimmed = name.trim().to_owned();
    if let Some(index) = trimmed.find(" (") {
        trimmed.truncate(index);
    }

    let mut words = Vec::new();
    for token in trimmed.split_whitespace() {
        let lower = token
            .trim_matches(|ch: char| ch == '(' || ch == ')')
            .to_ascii_lowercase();
        if !words.is_empty()
            && (lower == "x64" || lower == "x86" || lower == "arm64" || token.chars().any(|ch| ch.is_ascii_digit()))
        {
            break;
        }
        words.push(token);
    }

    if !words.is_empty() {
        candidates.push(words.join(" "));
    }

    candidates.sort();
    candidates.dedup();
    candidates
}

fn normalize_correlation_name(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(|ch| ch.to_lowercase())
        .collect()
}

struct V2PackageMetadata {
    rowid: i64,
    id: String,
    name: String,
    moniker: Option<String>,
    latest_version: String,
    package_hash: String,
}

/// Looks up a v2 catalog package whose identity (PackageFamilyName, ProductCode,
/// or UpgradeCode) matches the installed package. Returns the `packages.rowid`
/// and the field that produced the match. Shared identifiers require a unique
/// normalized DisplayName match; unresolved ties are left for the normalized
/// name/publisher fallback.
fn lookup_identity_match_v2(
    connection: &Connection,
    package: &InstalledPackage,
) -> Result<Option<(i64, &'static str)>> {
    for pfn in &package.package_family_names {
        if let Some(rowid) = lookup_identity_candidate_v2(
            connection,
            "SELECT DISTINCT p.rowid, p.name FROM pfns2 c JOIN packages p ON p.rowid = c.package WHERE c.pfn = ?1",
            pfn,
            &package.name,
        )? {
            return Ok(Some((rowid, "PackageFamilyName")));
        }
    }
    // UpgradeCode wins over ProductCode. The UpgradeCode is the MSI *family*
    // identity — it stays stable across versions, while ProductCode changes
    // every release. When a single ProductCode happens to also be listed
    // under a sibling catalog package (e.g. `OpenJS.NodeJS.LTS` carries
    // installer rows from earlier LTS-line ProductCodes, while the v24
    // install actually belongs to `OpenJS.NodeJS.22` via its UpgradeCode),
    // the upgrade-side match represents the user's "package family" — the
    // one winget uses.
    for code in &package.upgrade_codes {
        if let Some(rowid) = lookup_identity_candidate_v2(
            connection,
            "SELECT DISTINCT p.rowid, p.name FROM upgradecodes2 c JOIN packages p ON p.rowid = c.package WHERE c.upgradecode = ?1",
            code,
            &package.name,
        )? {
            return Ok(Some((rowid, "UpgradeCode")));
        }
    }
    for code in &package.product_codes {
        if let Some(rowid) = lookup_identity_candidate_v2(
            connection,
            "SELECT DISTINCT p.rowid, p.name FROM productcodes2 c JOIN packages p ON p.rowid = c.package WHERE c.productcode = ?1",
            code,
            &package.name,
        )? {
            return Ok(Some((rowid, "ProductCode")));
        }
    }
    Ok(None)
}

fn lookup_identity_candidate_v2(
    connection: &Connection,
    sql: &str,
    value: &str,
    installed_name: &str,
) -> Result<Option<i64>> {
    let candidates = query_rows(
        connection,
        sql,
        vec![SqlValue::Text(value.to_ascii_lowercase())],
        |row| Ok((row_i64(row, 0)?, row_string(row, 1)?)),
    )?;
    if let [(rowid, _)] = candidates.as_slice() {
        return Ok(Some(*rowid));
    }
    if candidates.is_empty() {
        return Ok(None);
    }
    // Historical identifiers can belong to several channels. Only a unique
    // normalized DisplayName match can safely break that tie.
    let normalized_name = name_normalization::normalize_name(installed_name).name;
    if normalized_name.is_empty() {
        return Ok(None);
    }
    let mut matching = candidates
        .iter()
        .filter(|(_, name)| name_normalization::normalize_name(name).name == normalized_name);
    let rowid = matching.next().map(|(rowid, _)| *rowid);
    Ok(if matching.next().is_none() { rowid } else { None })
}

fn installed_db_identity_tables_present(connection: &Connection) -> Result<bool> {
    Ok(table_exists(connection, "manifest")?
        && table_exists(connection, "ids")?
        && table_exists(connection, "names")?
        && ((table_exists(connection, "pfns")? && table_exists(connection, "pfns_map")?)
            || (table_exists(connection, "productcodes")? && table_exists(connection, "productcodes_map")?)
            || (table_exists(connection, "upgradecodes")? && table_exists(connection, "upgradecodes_map")?)))
}

fn table_exists(connection: &Connection, name: &str) -> Result<bool> {
    query_optional_value(
        connection,
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        vec![SqlValue::Text(name.to_owned())],
        |row| row_i64(row, 0),
    )
    .map(|value| value.is_some())
}

fn lookup_installed_db_identity_match(
    connection: &Connection,
    package: &InstalledPackage,
) -> Result<Option<(String, String, &'static str)>> {
    // `installed_db_identity_tables_present` only requires one identity
    // table pair: a tracking DB from an older schema (no `upgradecodes`
    // before 1.6) must not fail the whole lookup with "no such table".
    let pair_present = |value_table: &str, map_table: &str| -> Result<bool> {
        Ok(table_exists(connection, value_table)? && table_exists(connection, map_table)?)
    };
    let pfns_present = !package.package_family_names.is_empty() && pair_present("pfns", "pfns_map")?;
    let upgrade_codes_present = !package.upgrade_codes.is_empty() && pair_present("upgradecodes", "upgradecodes_map")?;
    let product_codes_present = !package.product_codes.is_empty() && pair_present("productcodes", "productcodes_map")?;

    for pfn in package.package_family_names.iter().filter(|_| pfns_present) {
        if let Some(hit) =
            lookup_installed_db_identity_match_value(connection, "pfns", "pfns_map", "pfn", pfn, "PackageFamilyName")?
        {
            return Ok(Some(hit));
        }
    }
    for code in package.upgrade_codes.iter().filter(|_| upgrade_codes_present) {
        if let Some(hit) = lookup_installed_db_identity_match_value(
            connection,
            "upgradecodes",
            "upgradecodes_map",
            "upgradecode",
            code,
            "UpgradeCode",
        )? {
            return Ok(Some(hit));
        }
    }
    for code in package.product_codes.iter().filter(|_| product_codes_present) {
        if let Some(hit) = lookup_installed_db_identity_match_value(
            connection,
            "productcodes",
            "productcodes_map",
            "productcode",
            code,
            "ProductCode",
        )? {
            return Ok(Some(hit));
        }
    }
    Ok(None)
}

fn lookup_installed_db_identity_match_value(
    connection: &Connection,
    value_table: &'static str,
    map_table: &'static str,
    value_column: &'static str,
    value: &str,
    matched_by: &'static str,
) -> Result<Option<(String, String, &'static str)>> {
    let sql = format!(
        "SELECT ids.id, names.name \
         FROM {map_table} map \
         JOIN {value_table} value ON map.{value_column} = value.rowid \
         JOIN manifest ON map.manifest = manifest.rowid \
         JOIN ids ON manifest.id = ids.rowid \
         JOIN names ON manifest.name = names.rowid \
         WHERE value.{value_column} = ?1 \
         LIMIT 1"
    );
    query_optional_value(
        connection,
        &sql,
        vec![SqlValue::Text(value.to_ascii_lowercase())],
        |row| Ok((row_string(row, 0)?, row_string(row, 1)?, matched_by)),
    )
}

/// Resolves a v2 package by its catalog id back to its rowid + hash so the
/// post-correlation enrichment pass can load versionData for rows that
/// correlated through the name-based fallback (which throws the rowid away).
fn lookup_v2_metadata_by_id(connection: &Connection, package_id: &str) -> Result<Option<V2PackageMetadata>> {
    query_optional_value(
        connection,
        "SELECT rowid, id, name, moniker, latest_version, hash FROM packages WHERE id = ?1 COLLATE NOCASE LIMIT 1",
        vec![SqlValue::Text(package_id.to_owned())],
        |row| {
            Ok(V2PackageMetadata {
                rowid: row_i64(row, 0)?,
                id: row_string(row, 1)?,
                name: row_string(row, 2)?,
                moniker: row_opt_string(row, 3)?,
                latest_version: row_string(row, 4)?,
                package_hash: row_hex_string(row, 5)?,
            })
        },
    )
}

/// MSIX entries whose Windows resource-string display name (e.g.
/// `ms-resource:appDisplayName`) hasn't been resolved by the AppX runtime
/// would otherwise leak that placeholder into pinget's output. winget
/// resolves it via `Windows.Management.Deployment` and shows the catalog's
/// `PackageName`; we mirror that by substituting the correlated catalog
/// name once the package is correlated, which is the parity-faithful
/// substitute we can produce without taking a WinRT dependency.
fn apply_msix_resource_string_name_fix(package: &mut InstalledPackage) {
    if !package.local_id.starts_with("MSIX\\") {
        return;
    }
    if !package.name.starts_with("ms-resource:") {
        return;
    }
    let Some(candidate) = package.correlated.as_ref() else {
        return;
    };
    if !candidate.name.is_empty() {
        package.name = candidate.name.clone();
    }
}

fn fetch_v2_package_metadata(connection: &Connection, package_rowid: i64) -> Result<Option<V2PackageMetadata>> {
    query_optional_value(
        connection,
        "SELECT id, name, moniker, latest_version, hash FROM packages WHERE rowid = ?1",
        vec![SqlValue::Integer(package_rowid)],
        |row| {
            Ok(V2PackageMetadata {
                rowid: package_rowid,
                id: row_string(row, 0)?,
                name: row_string(row, 1)?,
                moniker: row_opt_string(row, 2)?,
                latest_version: row_string(row, 3)?,
                package_hash: row_hex_string(row, 4)?,
            })
        },
    )
}

fn v2_normalized_identity_tables_present(connection: &Connection) -> bool {
    query_optional_value(
        connection,
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'norm_names2' LIMIT 1",
        Vec::new(),
        |row| row_i64(row, 0),
    )
    .ok()
    .flatten()
    .is_some()
}

/// Returns the catalog `packages.rowid` whose `(norm_name, norm_publisher)`
/// pair matches the installed package — if and only if the match is
/// unique. Multiple matches mean the normalization wasn't strong enough to
/// disambiguate (e.g. an ARP DisplayName that normalizes the same as two
/// distinct catalog packages); winget refuses to correlate in that case
/// and we do the same.
fn lookup_unique_normalized_identity(
    connection: &Connection,
    norm_name: &str,
    norm_publisher: &str,
) -> Result<Option<i64>> {
    let rows = lookup_normalized_identity_rows(connection, norm_name, norm_publisher)?;
    if rows.len() == 1 { Ok(Some(rows[0])) } else { Ok(None) }
}

/// WinGet's installed → available `NormalizedNameAndPublisher` search
/// (`SearchPurpose::CorrelationToAvailable`): when the installed DisplayName
/// carries an architecture, the index is searched first for the
/// architecture-qualified name it stores for ARP DisplayNames
/// (`foo(X64)`), and only when that finds nothing for the plain name. This
/// tells `Foo (x64)` apart from `Foo (x86)` packages whose plain normalized
/// names collide.
///
/// Before that, a qualifier in the DisplayName picks between packages that share
/// a normalized name: `Mozilla Firefox (x64 de)` is `Mozilla Firefox (de)`,
/// although only the en-US package is indexed as `mozillafirefox(X64)`.
fn lookup_installed_normalized_identity(
    connection: &Connection,
    normalized_name: &name_normalization::NormalizedName,
    norm_publisher: &str,
) -> Result<Option<i64>> {
    if let Some(rowid) = lookup_qualified_name_identity(connection, normalized_name, norm_publisher)? {
        return Ok(Some(rowid));
    }
    if let Some(suffix) = normalized_name.architecture.normalized_name_suffix() {
        let qualified = format!("{}{suffix}", normalized_name.name);
        let rows = lookup_normalized_identity_rows(connection, &qualified, norm_publisher)?;
        if !rows.is_empty() {
            return Ok((rows.len() == 1).then(|| rows[0]));
        }
    }
    lookup_unique_normalized_identity(connection, &normalized_name.name, norm_publisher)
}

/// The only catalog package matching `(norm_name, norm_publisher)` whose name
/// carries the same qualifier and does not name another architecture. A name
/// without a qualifier proves nothing, because prereleases can register the
/// plain product name too.
fn lookup_qualified_name_identity(
    connection: &Connection,
    normalized_name: &name_normalization::NormalizedName,
    norm_publisher: &str,
) -> Result<Option<i64>> {
    if normalized_name.qualified_name == normalized_name.name {
        return Ok(None);
    }
    let mut candidates = query_rows(
        connection,
        "SELECT DISTINCT n.package, pkg.name FROM norm_names2 n \
         JOIN packages pkg ON pkg.rowid = n.package \
         WHERE n.norm_name = ?1 \
         AND EXISTS (SELECT 1 FROM norm_publishers2 p WHERE p.package = n.package AND p.norm_publisher = ?2)",
        vec![
            SqlValue::Text(normalized_name.name.clone()),
            SqlValue::Text(norm_publisher.to_owned()),
        ],
        |row| Ok((row_i64(row, 0)?, row_string(row, 1)?)),
    )?;
    candidates.retain(|(_, name)| {
        let candidate = name_normalization::normalize_name(name);
        candidate.qualified_name == normalized_name.qualified_name
            && (candidate.architecture == name_normalization::Architecture::Unknown
                || normalized_name.architecture == name_normalization::Architecture::Unknown
                || candidate.architecture == normalized_name.architecture)
    });
    Ok(match candidates.as_slice() {
        [(rowid, _)] => Some(*rowid),
        _ => None,
    })
}

/// Up to two distinct catalog packages matching `(norm_name, norm_publisher)`.
fn lookup_normalized_identity_rows(connection: &Connection, norm_name: &str, norm_publisher: &str) -> Result<Vec<i64>> {
    query_rows(
        connection,
        "SELECT DISTINCT n.package FROM norm_names2 n \
         WHERE n.norm_name = ?1 \
         AND EXISTS (SELECT 1 FROM norm_publishers2 p WHERE p.package = n.package AND p.norm_publisher = ?2) \
         LIMIT 2",
        vec![
            SqlValue::Text(norm_name.to_owned()),
            SqlValue::Text(norm_publisher.to_owned()),
        ],
        |row| row_i64(row, 0),
    )
}

fn v2_identity_tables_present(connection: &Connection) -> bool {
    query_optional_value(
        connection,
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'productcodes2' LIMIT 1",
        Vec::new(),
        |row| row_i64(row, 0),
    )
    .ok()
    .flatten()
    .is_some()
}

/// Translates an ARP DisplayVersion to the catalog Version it maps to.
/// For packages like the .NET SDK or Python the ARP version is an MSI build
/// number (e.g. `10.1.826.23019`) unrelated to the public version
/// (`10.0.108`). winget records the ARP range per catalog version in
/// versionData.mszyml as `aMiV` / `aMaV`; we look for the entry whose range
/// contains the installed version.
fn map_arp_version_to_catalog(entries: &[PackageVersionDataEntry], arp_version: &str) -> Option<String> {
    if arp_version.is_empty() || arp_version.eq_ignore_ascii_case("Unknown") {
        return None;
    }
    for entry in entries {
        let (Some(min), Some(max)) = (entry.arp_min_version.as_deref(), entry.arp_max_version.as_deref()) else {
            continue;
        };
        if compare_version(arp_version, min) != Ordering::Less && compare_version(arp_version, max) != Ordering::Greater
        {
            return Some(entry.version.clone());
        }
    }
    None
}

/// Returns `< latest>` when ARP range metadata proves the installed version is
/// below the newest catalog version, but the raw DisplayVersion is too coarse
/// to map into a concrete aMiV/aMaV bucket. Snagit 2025 reports `25.4.1` while
/// the catalog's latest ARP build is `25.4.1.10325`; winget renders that as
/// installed `< 25.4.1` with available `25.4.1`.
fn less_than_latest_arp_anchored_version(entries: &[PackageVersionDataEntry], arp_version: &str) -> Option<String> {
    if arp_version.is_empty() || arp_version.eq_ignore_ascii_case("Unknown") {
        return None;
    }

    let latest = entries
        .iter()
        .filter(|e| e.arp_min_version.is_some() && e.arp_max_version.is_some())
        .max_by(|a, b| compare_version(&a.version, &b.version))?;
    if compare_version(arp_version, &latest.version) != Ordering::Equal {
        return None;
    }
    let latest_min = latest.arp_min_version.as_deref()?;
    if compare_version(arp_version, latest_min) != Ordering::Less {
        return None;
    }

    let previous_max = entries
        .iter()
        .filter(|entry| compare_version(&entry.version, &latest.version) == Ordering::Less)
        .filter_map(|entry| entry.arp_max_version.as_deref())
        .max_by(|left, right| compare_version(left, right));
    if previous_max.is_some_and(|max| compare_version(arp_version, max) != Ordering::Greater) {
        return None;
    }

    Some(format!("< {}", latest.version))
}

/// Returns `> latest` when ARP range metadata proves the installed package
/// version is newer than the newest catalog version that has ARP bounds. This
/// happens for inbox MSIX frameworks that Windows services beyond winget's
/// latest user-facing catalog mapping.
fn greater_than_latest_arp_anchored_version(
    entries: &[PackageVersionDataEntry],
    arp_version: &str,
    catalog_latest_version: &str,
) -> Option<String> {
    if arp_version.is_empty() || arp_version.eq_ignore_ascii_case("Unknown") {
        return None;
    }

    let latest = entries
        .iter()
        .filter(|e| e.arp_min_version.is_some() && e.arp_max_version.is_some())
        .max_by(|a, b| compare_version(&a.version, &b.version))?;
    let latest_max = latest.arp_max_version.as_deref()?;
    if !latest.version.eq_ignore_ascii_case(catalog_latest_version) {
        return None;
    }
    if !has_different_leading_version_number(latest_max, &latest.version) {
        return None;
    }
    if compare_version(arp_version, latest_max) != Ordering::Greater {
        return None;
    }

    Some(format!("> {}", latest.version))
}

fn has_different_leading_version_number(left: &str, right: &str) -> bool {
    let Some(left) = leading_version_number(left) else {
        return false;
    };
    let Some(right) = leading_version_number(right) else {
        return false;
    };
    !left.eq_ignore_ascii_case(right)
}

fn leading_version_number(value: &str) -> Option<&str> {
    let trimmed = value.trim_start();
    let length = trimmed
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .map(char::len_utf8)
        .sum();
    (length > 0).then_some(&trimmed[..length])
}

/// Returns the latest catalog Version that carries ARP-range metadata
/// (`aMiV` / `aMaV`). Packages like `Microsoft.WindowsAppRuntime.1.8` also
/// publish "internal" version rows whose `v` is an MSI build number
/// (`8000.836.2153.0`) without ARP bounds. Those rows are not user-facing
/// upgrade targets — when the installed side was matched through an ARP
/// range, the available side must be a peer that also exposes ARP bounds so
/// the two versions compare on the same scale. Returns `None` when no entry
/// has bounds; the caller should fall back to `packages.latest_version`.
/// The versionData entry whose manifest describes the upgrade target: the
/// entry equal to `target_version` when there is one, otherwise the highest
/// version. versionData lists versions in file order, not sorted.
fn upgrade_target_version_entry<'a>(
    entries: &'a [PackageVersionDataEntry],
    target_version: Option<&str>,
) -> Option<&'a PackageVersionDataEntry> {
    target_version
        .filter(|version| !version.trim().is_empty())
        .and_then(|version| {
            entries
                .iter()
                .find(|entry| compare_version(&entry.version, version) == Ordering::Equal)
        })
        .or_else(|| entries.iter().max_by(|a, b| compare_version(&a.version, &b.version)))
}

fn latest_arp_anchored_version(entries: &[PackageVersionDataEntry]) -> Option<String> {
    entries
        .iter()
        .filter(|e| e.arp_min_version.is_some() && e.arp_max_version.is_some())
        .max_by(|a, b| compare_version(&a.version, &b.version))
        .map(|entry| entry.version.clone())
}

#[cfg(windows)]
fn collect_installed_packages(scope: Option<&str>) -> Result<Vec<InstalledPackage>> {
    let mut packages = Vec::new();
    let mut seen = BTreeSet::new();

    let machine = !matches!(scope, Some(value) if value.eq_ignore_ascii_case("user"));
    let user = !matches!(scope, Some(value) if value.eq_ignore_ascii_case("machine"));

    // MSI registers UpgradeCode → ProductCode mappings under
    // `HKLM\SOFTWARE\Classes\Installer\UpgradeCodes` (per-machine) and
    // `HKCU\Software\Microsoft\Installer\UpgradeCodes` (per-user). Most ARP
    // entries don't expose `UpgradeCode` directly, so winget reads it from
    // here. Without it, packages like `OpenJS.NodeJS.22` (correlated only via
    // UpgradeCode in the v2 index) fall back to a sibling correlation (e.g.
    // `OpenJS.NodeJS.LTS`) that manufactures a spurious upgrade.
    let upgrade_codes = collect_msi_upgrade_codes(machine, user);

    if machine {
        collect_uninstall_view(
            &mut packages,
            &mut seen,
            &upgrade_codes,
            RegKey::predef(HKEY_LOCAL_MACHINE),
            "Machine",
            "X64",
            KEY_READ | KEY_WOW64_64KEY,
        )?;
        collect_uninstall_view(
            &mut packages,
            &mut seen,
            &upgrade_codes,
            RegKey::predef(HKEY_LOCAL_MACHINE),
            "Machine",
            "X86",
            KEY_READ | KEY_WOW64_32KEY,
        )?;
        collect_appmodel_packages(
            &mut packages,
            &mut seen,
            RegKey::predef(HKEY_LOCAL_MACHINE),
            "Machine",
            KEY_READ | KEY_WOW64_64KEY,
        )?;
    }

    if user {
        collect_uninstall_view(
            &mut packages,
            &mut seen,
            &upgrade_codes,
            RegKey::predef(HKEY_CURRENT_USER),
            "User",
            "X64",
            KEY_READ,
        )?;
        collect_appmodel_packages(
            &mut packages,
            &mut seen,
            RegKey::predef(HKEY_CURRENT_USER),
            "User",
            KEY_READ,
        )?;
    }

    Ok(packages)
}

/// Builds a `ProductCode → UpgradeCode` map (both in standard
/// `{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}` lowercase format) by walking the
/// MSI Installer registry. Subkeys under `Installer\UpgradeCodes` are named
/// by the flipped UpgradeCode GUID, and each subkey's *value names* are the
/// flipped ProductCodes registered under that UpgradeCode.
#[cfg(windows)]
fn collect_msi_upgrade_codes(include_machine: bool, include_user: bool) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if include_machine {
        collect_msi_upgrade_codes_from(
            RegKey::predef(HKEY_LOCAL_MACHINE),
            r"SOFTWARE\Classes\Installer\UpgradeCodes",
            KEY_READ | KEY_WOW64_64KEY,
            &mut map,
        );
    }
    if include_user {
        collect_msi_upgrade_codes_from(
            RegKey::predef(HKEY_CURRENT_USER),
            r"Software\Microsoft\Installer\UpgradeCodes",
            KEY_READ,
            &mut map,
        );
    }
    map
}

#[cfg(windows)]
fn collect_msi_upgrade_codes_from(root: RegKey, path: &str, flags: u32, map: &mut HashMap<String, String>) {
    let Ok(upgrade_codes) = root.open_subkey_with_flags(path, flags) else {
        return;
    };
    for key_name in upgrade_codes.enum_keys().flatten() {
        let Some(upgrade_code) = unflip_packed_guid(&key_name) else {
            continue;
        };
        let Ok(subkey) = upgrade_codes.open_subkey_with_flags(&key_name, flags) else {
            continue;
        };
        for (value_name, _) in subkey.enum_values().flatten() {
            if let Some(product_code) = unflip_packed_guid(&value_name) {
                // ARP-side keys are likely to win the latest insert; first one
                // is fine — we just need *any* mapping. Use `entry` so the
                // first writer per ProductCode wins to stay deterministic.
                map.entry(product_code).or_insert_with(|| upgrade_code.clone());
            }
        }
    }
}

/// Converts the 32-character "packed GUID" used inside the MSI Installer
/// registry hive back to the standard `{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}`
/// lowercase form. The packing reverses each of the 11 chunks (sized 8/4/4
/// then eight 2-char byte pairs) of the GUID's hex representation.
#[cfg(windows)]
fn unflip_packed_guid(packed: &str) -> Option<String> {
    if packed.len() != 32 || !packed.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    const CHUNKS: [usize; 11] = [8, 4, 4, 2, 2, 2, 2, 2, 2, 2, 2];
    let bytes = packed.as_bytes();
    let mut reversed = String::with_capacity(32);
    let mut offset = 0;
    for size in CHUNKS {
        let chunk = &bytes[offset..offset + size];
        for &c in chunk.iter().rev() {
            reversed.push(c as char);
        }
        offset += size;
    }
    let r = reversed.to_ascii_lowercase();
    Some(format!(
        "{{{}-{}-{}-{}-{}}}",
        &r[0..8],
        &r[8..12],
        &r[12..16],
        &r[16..20],
        &r[20..32]
    ))
}

#[cfg(not(windows))]
fn collect_installed_packages(_scope: Option<&str>) -> Result<Vec<InstalledPackage>> {
    Ok(Vec::new())
}

#[cfg(windows)]
fn collect_uninstall_view(
    packages: &mut Vec<InstalledPackage>,
    seen: &mut BTreeSet<String>,
    upgrade_code_map: &HashMap<String, String>,
    root: RegKey,
    scope: &str,
    arch: &str,
    flags: u32,
) -> Result<()> {
    const UNINSTALL_PATH: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";

    let uninstall = match root.open_subkey_with_flags(UNINSTALL_PATH, flags) {
        Ok(key) => key,
        Err(_) => return Ok(()),
    };

    for key_name in uninstall.enum_keys().flatten() {
        let subkey = match uninstall.open_subkey_with_flags(&key_name, flags) {
            Ok(key) => key,
            Err(_) => continue,
        };
        // WinGet's ARPHelper only skips SystemComponent entries; entries with
        // a ParentKeyName (updates/add-ons registered under a parent product)
        // are still listed.
        if is_arp_flag_set(read_reg_dword(&subkey, "SystemComponent")) {
            continue;
        }

        let Some(name) = read_reg_string(&subkey, "DisplayName").filter(|value| !value.is_empty()) else {
            continue;
        };

        let local_id = format!(r"ARP\{scope}\{arch}\{key_name}");
        let installed_version = determine_arp_version(&ArpVersionValues {
            display_version: read_reg_string(&subkey, "DisplayVersion"),
            version_major: read_reg_dword(&subkey, "VersionMajor"),
            version_minor: read_reg_dword(&subkey, "VersionMinor"),
            major_version: read_reg_dword(&subkey, "MajorVersion"),
            minor_version: read_reg_dword(&subkey, "MinorVersion"),
            version: read_reg_dword(&subkey, "Version"),
        });
        let publisher = read_reg_string(&subkey, "Publisher");
        let install_location = read_reg_string(&subkey, "InstallLocation");
        let winget_package_identifier = read_reg_string(&subkey, "WinGetPackageIdentifier");
        let winget_source_identifier = read_reg_string(&subkey, "WinGetSourceIdentifier");
        let package_family_names = read_reg_string(&subkey, "PackageFamilyName")
            .into_iter()
            .collect::<Vec<_>>();
        let mut product_codes = read_reg_string(&subkey, "ProductCode").into_iter().collect::<Vec<_>>();
        if !product_codes.iter().any(|code| code.eq_ignore_ascii_case(&key_name)) {
            product_codes.push(key_name.to_ascii_lowercase());
        }
        let mut upgrade_codes = read_reg_string(&subkey, "UpgradeCode").into_iter().collect::<Vec<_>>();
        if upgrade_codes.is_empty() {
            // ARP rarely exposes UpgradeCode directly. Recover it from the MSI
            // Installer registry hive so identity correlation can fall back to
            // upgradecodes2 when productcodes2 picks the wrong sibling.
            for code in &product_codes {
                if let Some(uc) = upgrade_code_map.get(&code.to_ascii_lowercase()) {
                    upgrade_codes.push(uc.clone());
                    break;
                }
            }
        }
        let installer_category = if read_reg_string(&subkey, "WinGetInstallerType")
            .as_deref()
            .is_some_and(|value| value.eq_ignore_ascii_case("portable"))
        {
            // Honor the WinGet ARP signal so uninstall flows through
            // uninstall_portable (clean dir + registry removal) instead of
            // delegating the WinGet portable UninstallString to a winget
            // subprocess that only fully cleans up entries winget itself
            // installed.
            Some("portable".to_owned())
        } else if local_id.starts_with("ARP\\") && read_reg_dword(&subkey, "WindowsInstaller") == Some(1) {
            Some("msi".to_owned())
        } else if key_name.starts_with("MSIX\\") {
            Some("msix".to_owned())
        } else {
            Some("exe".to_owned())
        };

        let dedupe_key = format!(
            "{}|{}|{}|{}",
            local_id,
            name.to_ascii_lowercase(),
            installed_version.to_ascii_lowercase(),
            publisher.clone().unwrap_or_default().to_ascii_lowercase()
        );
        if !seen.insert(dedupe_key) {
            continue;
        }

        packages.push(InstalledPackage {
            name,
            local_id,
            installed_version,
            publisher,
            scope: Some(scope.to_owned()),
            installer_category,
            install_location,
            winget_package_identifier,
            winget_source_identifier,
            package_family_names,
            product_codes,
            upgrade_codes,
            correlated: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        });
    }

    Ok(())
}

#[cfg(windows)]
fn collect_appmodel_packages(
    packages: &mut Vec<InstalledPackage>,
    seen: &mut BTreeSet<String>,
    root: RegKey,
    scope: &str,
    flags: u32,
) -> Result<()> {
    let appmodel = match root.open_subkey_with_flags(APPMODEL_PACKAGES_PATH, flags) {
        Ok(key) => key,
        Err(_) => return Ok(()),
    };

    for key_name in appmodel.enum_keys().flatten() {
        let subkey = match appmodel.open_subkey_with_flags(&key_name, flags) {
            Ok(key) => key,
            Err(_) => continue,
        };

        let install_location = read_reg_string(&subkey, "PackageRootFolder");
        if install_location.as_deref().is_some_and(is_windows_system_path) {
            continue;
        }

        let Some(metadata) = parse_msix_package_full_name(&key_name) else {
            continue;
        };
        if is_msix_split_resource_package(&metadata.resource_id) {
            continue;
        }

        // Like WinGet's MSIX enumeration, fall back to the package name from
        // the identity when no display name is available instead of
        // dropping the package from the list.
        let name = read_reg_string(&subkey, "DisplayName")
            .or_else(|| read_appmodel_display_name(&subkey))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| metadata.name.clone());

        let local_id = format!(r"MSIX\{key_name}");
        let dedupe_key = format!(
            "{}|{}|{}",
            local_id,
            name.to_ascii_lowercase(),
            metadata.version.to_ascii_lowercase()
        );
        if !seen.insert(dedupe_key) {
            continue;
        }

        packages.push(InstalledPackage {
            name,
            local_id,
            installed_version: metadata.version,
            publisher: None,
            scope: Some(scope.to_owned()),
            installer_category: Some("msix".to_owned()),
            install_location,
            winget_package_identifier: None,
            winget_source_identifier: None,
            package_family_names: vec![metadata.family_name],
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        });
    }

    Ok(())
}

#[cfg(windows)]
struct ParsedMsixPackageFullName {
    name: String,
    version: String,
    resource_id: String,
    family_name: String,
}

#[cfg(windows)]
fn parse_msix_package_full_name(value: &str) -> Option<ParsedMsixPackageFullName> {
    let segments = value.split('_').collect::<Vec<_>>();
    if segments.len() < 5 {
        return None;
    }

    let name = segments[..segments.len() - 4].join("_");
    if name.is_empty() {
        return None;
    }

    let version = segments[segments.len() - 4].trim();
    let resource_id = segments[segments.len() - 2].trim();
    let publisher_id = segments[segments.len() - 1].trim();
    if version.is_empty() || publisher_id.is_empty() {
        return None;
    }

    // The package family name is always `Name_PublisherId`; the resource id
    // only appears in the full name.
    let family_name = format!("{name}_{publisher_id}");

    Some(ParsedMsixPackageFullName {
        name,
        version: version.to_owned(),
        resource_id: resource_id.to_owned(),
        family_name,
    })
}

#[cfg(windows)]
fn read_appmodel_display_name(package_key: &RegKey) -> Option<String> {
    let app_key = package_key.open_subkey(r"App\Capabilities").ok()?;
    read_reg_string(&app_key, "ApplicationDescription").or_else(|| read_reg_string(&app_key, "ApplicationName"))
}

#[cfg(windows)]
fn is_msix_split_resource_package(resource_id: &str) -> bool {
    resource_id.trim().to_ascii_lowercase().starts_with("split.")
}

/// Version-related values of an ARP (Uninstall) registry key. DWORD fields are
/// `None` when the value is missing or not a DWORD.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Default, Clone)]
struct ArpVersionValues {
    display_version: Option<String>,
    version_major: Option<u32>,
    version_minor: Option<u32>,
    major_version: Option<u32>,
    minor_version: Option<u32>,
    version: Option<u32>,
}

/// Mirrors WinGet's `ARPHelper::DetermineVersion`: `DisplayVersion`, then
/// `VersionMajor.VersionMinor`, then `MajorVersion.MinorVersion` (when either
/// part is nonzero), then the packed `Version` DWORD, then `Unknown`.
#[cfg_attr(not(windows), allow(dead_code))]
fn determine_arp_version(values: &ArpVersionValues) -> String {
    if let Some(display_version) = values.display_version.as_deref().filter(|value| !value.is_empty()) {
        return display_version.to_owned();
    }

    for (major, minor) in [
        (values.version_major, values.version_minor),
        (values.major_version, values.minor_version),
    ] {
        let major = major.unwrap_or(0);
        let minor = minor.unwrap_or(0);
        if major != 0 || minor != 0 {
            return format!("{major}.{minor}");
        }
    }

    if let Some(version) = values.version.filter(|value| *value != 0) {
        return format!("{}.{}.{}", version >> 24, (version >> 16) & 0xFF, version & 0xFFFF);
    }

    "Unknown".to_owned()
}

/// Whether `path` is inside the Windows directory (`%SystemRoot%`), where
/// inbox MSIX packages live.
#[cfg(windows)]
fn is_windows_system_path(path: &str) -> bool {
    windows_directory().is_some_and(|windows_dir| is_path_under_windows_directory(path, &windows_dir))
}

#[cfg(windows)]
fn windows_directory() -> Option<String> {
    static WINDOWS_DIR: OnceLock<Option<String>> = OnceLock::new();
    WINDOWS_DIR
        .get_or_init(|| {
            const BUFFER_LEN: u32 = 260;
            let mut buffer = [0u16; BUFFER_LEN as usize];
            // SAFETY: the buffer is valid for `BUFFER_LEN` UTF-16 units.
            let length = unsafe {
                windows_sys::Win32::System::SystemInformation::GetWindowsDirectoryW(buffer.as_mut_ptr(), BUFFER_LEN)
            } as usize;
            if length > 0 && length < buffer.len() {
                Some(String::from_utf16_lossy(&buffer[..length]))
            } else {
                std::env::var("SystemRoot")
                    .ok()
                    .filter(|value| !value.trim().is_empty())
            }
        })
        .clone()
}

/// Case-insensitive prefix test of `path` against `windows_dir` plus a
/// trailing separator, so `C:\WindowsApps` is not treated as `C:\Windows`.
#[cfg_attr(not(windows), allow(dead_code))]
fn is_path_under_windows_directory(path: &str, windows_dir: &str) -> bool {
    let windows_dir = windows_dir.trim().trim_end_matches(['\\', '/']);
    if windows_dir.is_empty() {
        return false;
    }
    let prefix = format!("{}\\", windows_dir.to_lowercase());
    path.trim().replace('/', "\\").to_lowercase().starts_with(&prefix)
}

#[cfg(windows)]
fn read_reg_string(key: &RegKey, value_name: &str) -> Option<String> {
    key.get_value::<String, _>(value_name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[cfg(windows)]
fn read_reg_dword(key: &RegKey, value_name: &str) -> Option<u32> {
    key.get_value::<u32, _>(value_name).ok()
}

/// WinGet treats any nonzero DWORD flag (e.g. `SystemComponent`) as set.
#[cfg(windows)]
fn is_arp_flag_set(value: Option<u32>) -> bool {
    value.is_some_and(|value| value != 0)
}

fn ensure_app_dirs(app_root: &Path) -> Result<()> {
    fs::create_dir_all(app_root).context("failed to create app root directory")?;
    if uses_packaged_layout(app_root) {
        fs::create_dir_all(packaged_file_cache_root(app_root)).context("failed to create packaged file cache root")?;
        let user_sources_path = packaged_user_sources_path(app_root)?;
        if let Some(parent) = user_sources_path.parent() {
            fs::create_dir_all(parent).context("failed to create packaged secure settings directory")?;
        }
    } else {
        fs::create_dir_all(app_root.join("sources")).context("failed to create app source directory")?;
    }
    Ok(())
}

fn default_app_root() -> Result<PathBuf> {
    if let Some(app_root) = std::env::var_os(APP_ROOT_ENV_VAR) {
        return Ok(PathBuf::from(app_root));
    }

    let local_app_data = dirs::data_local_dir().ok_or_else(|| anyhow!("unable to determine LocalAppData path"))?;

    #[cfg(windows)]
    {
        if has_current_package_identity() {
            return Ok(local_app_data
                .join("Packages")
                .join(PACKAGED_FAMILY_NAME)
                .join("LocalState"));
        }
        Ok(local_app_data.join("Devolutions").join("Pinget"))
    }

    #[cfg(not(windows))]
    {
        Ok(local_app_data.join("pinget"))
    }
}

#[cfg(windows)]
fn has_current_package_identity() -> bool {
    // APPMODEL_ERROR_NO_PACKAGE; documented Win32 error returned when the calling
    // process has no AppX package identity.
    const APPMODEL_ERROR_NO_PACKAGE: u32 = 15700;

    let mut length: u32 = 0;
    // SAFETY: GetCurrentPackageFullName accepts a null name buffer when length is 0; it returns
    // ERROR_INSUFFICIENT_BUFFER for packaged callers and APPMODEL_ERROR_NO_PACKAGE otherwise.
    let rc = unsafe { GetCurrentPackageFullName(&mut length, std::ptr::null_mut()) };
    rc != APPMODEL_ERROR_NO_PACKAGE
}

fn store_path(app_root: &Path) -> PathBuf {
    app_root.join("sources.json")
}

fn user_settings_path(app_root: &Path) -> PathBuf {
    if uses_packaged_layout(app_root) {
        app_root.join("settings.json")
    } else {
        app_root.join("user-settings.json")
    }
}

fn admin_settings_path(app_root: &Path) -> PathBuf {
    app_root.join("admin-settings.json")
}

#[cfg(test)]
fn source_state_dir(app_root: &Path, source: &SourceRecord) -> PathBuf {
    source_state_dir_with_keying(app_root, source, false)
}

fn source_state_dir_with_keying(app_root: &Path, source: &SourceRecord, identifier_keyed: bool) -> PathBuf {
    if uses_packaged_layout(app_root) {
        return app_root
            .join(packaged_source_type(source.kind))
            .join(sanitize_path_segment(&source.identifier));
    }

    if identifier_keyed {
        return app_root.join("sources").join(sanitize_path_segment(&source.identifier));
    }

    app_root.join("sources").join(sanitize_path_segment(&source.name))
}

fn source_installed_db_path_with_keying(app_root: &Path, source: &SourceRecord, identifier_keyed: bool) -> PathBuf {
    if uses_packaged_layout(app_root) {
        return app_root
            .join(sanitize_path_segment(&source.identifier))
            .join("installed.db");
    }

    source_state_dir_with_keying(app_root, source, identifier_keyed).join("installed.db")
}

#[cfg(test)]
fn preindexed_index_path(app_root: &Path, source: &SourceRecord) -> PathBuf {
    source_state_dir(app_root, source).join("index.db")
}

fn update_preindexed_http_validators(source: &mut SourceRecord, headers: &HeaderMap) {
    if let Some(value) = headers.get(ETAG).and_then(|value| value.to_str().ok()) {
        source.etag = Some(value.to_owned());
    }

    if let Some(value) = headers.get(LAST_MODIFIED).and_then(|value| value.to_str().ok()) {
        source.last_modified = Some(value.to_owned());
    }
}

/// Removes the `-wal` and `-shm` sidecars that SQLite/Turso leaves next to a
/// database file. Used after replacing `index.db` so a stale write-ahead log
/// from the previous database is not replayed against the new one.
fn remove_sqlite_sidecars(db_path: &Path) {
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = db_path.as_os_str().to_owned();
        sidecar.push(suffix);
        let _ = fs::remove_file(PathBuf::from(sidecar));
    }
}

#[cfg(windows)]
const REPLACE_FILE_RETRY_ATTEMPTS: u32 = 5;

#[cfg(windows)]
fn move_replace_existing(source: &Path, target: &Path) -> std::io::Result<()> {
    let source_wide = source
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let target_wide = target
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
    // SAFETY: Both paths are converted to null-terminated UTF-16 buffers that
    // live for the duration of the call; MoveFileExW does not retain them.
    let ok = unsafe { MoveFileExW(source_wide.as_ptr(), target_wide.as_ptr(), flags) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn replace_file(source: &Path, target: &Path) -> Result<()> {
    let to_err = |error: std::io::Error| -> anyhow::Error {
        anyhow::Error::new(error).context(format!(
            "failed to replace {} with {}",
            target.display(),
            source.display()
        ))
    };

    // Fast path: atomic replace. Succeeds whenever nothing holds the target open.
    let first = match move_replace_existing(source, target) {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };

    // A missing source or absent target is not a transient lock — fail fast
    // instead of spinning through the retry/stage-aside path.
    if !source.exists() || !target.exists() {
        return Err(to_err(first));
    }

    // MOVEFILE_REPLACE_EXISTING is denied while another handle holds the target
    // open. In practice that handle is an on-access AV scan of the freshly
    // written file or a concurrent pinget process reading the index; both are
    // short-lived, so retry briefly with a small backoff before falling back.
    let mut last = first;
    for attempt in 1..=REPLACE_FILE_RETRY_ATTEMPTS {
        std::thread::sleep(std::time::Duration::from_millis(50 * u64::from(attempt)));
        match move_replace_existing(source, target) {
            Ok(()) => return Ok(()),
            Err(error) => last = error,
        }
    }

    // Persistent holder: stage the existing index aside, then move the new file
    // into the freed name. Renaming the existing file succeeds even while a
    // reader keeps its handle, because SQLite/Turso opens with FILE_SHARE_DELETE.
    // The staged copy is only removed once the new file is in place, and restored
    // if the swap fails, so a working file is never lost.
    let staged = target.with_extension("old.tmp");
    if move_replace_existing(target, &staged).is_err() {
        return Err(to_err(last));
    }
    match move_replace_existing(source, target) {
        Ok(()) => {
            let _ = fs::remove_file(&staged);
            Ok(())
        }
        Err(error) => {
            let _ = move_replace_existing(&staged, target);
            Err(to_err(error))
        }
    }
}

#[cfg(not(windows))]
fn replace_file(source: &Path, target: &Path) -> Result<()> {
    fs::rename(source, target)
        .with_context(|| format!("failed to replace {} with {}", target.display(), source.display()))
}

/// `source add` accepts only secure remote URLs, like WinGet's RestSourceFactory::Add
/// (SOURCE_NOT_REMOTE / SOURCE_NOT_SECURE) and the pre-indexed forms (SOURCE_NOT_SECURE).
/// Manifests carry installer URLs and hashes, so a plain-HTTP source can be tampered with
/// in transit. Pinget fetches pre-indexed sources over HTTP(S) only, so a local path is
/// "not remote" for both kinds.
fn validate_source_argument(arg: &str) -> Result<()> {
    let lower = arg.trim().to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        bail!("The source argument '{arg}' is not remote; only https:// sources are supported.");
    }
    if !lower.starts_with("https://") {
        bail!("The source argument '{arg}' is not secure; only https:// sources are supported.");
    }
    let has_host = reqwest::Url::parse(arg.trim())
        .ok()
        .and_then(|url| url.host_str().map(|host| !host.is_empty()))
        .unwrap_or(false);
    if !has_host {
        bail!("The source argument '{arg}' is not a valid https:// URL.");
    }
    Ok(())
}

fn validate_homebrew_source_base_url(arg: &str) -> Result<()> {
    validate_source_argument(arg)?;
    let base_url = reqwest::Url::parse(arg.trim()).context("invalid Homebrew source base URL")?;
    let raw_path = arg
        .trim()
        .split_once("://")
        .and_then(|(_, remainder)| remainder.split_once('/').map(|(_, path)| path))
        .unwrap_or_default();
    if !base_url.username().is_empty()
        || base_url.password().is_some()
        || base_url.query().is_some()
        || base_url.fragment().is_some()
        || arg.contains('%')
        || raw_path.split('/').any(|part| matches!(part, "." | ".."))
    {
        bail!(
            "Homebrew source base URL must not contain credentials, query strings, fragments, escapes, or dot segments."
        );
    }
    Ok(())
}

/// Per-identifier source file caches under [`cache_root`].
const SOURCE_FILE_CACHE_BUCKETS: [&str; 4] = ["REST_M", "V1_M", "V2_M", "V2_PVD"];

fn temp_cache_path(app_root: &Path, bucket: &str, identifier: &str) -> PathBuf {
    cache_root(app_root)
        .join(bucket)
        .join(sanitize_path_segment(identifier))
}

/// Splits a relative path taken from a source index (V1 pathparts, V2 `rP`, or a
/// `packages/<id>/...` path built from an index id) into segments that are safe to
/// join under the source file cache. The index is source data, so a path that is
/// rooted, drive- or UNC-qualified, or walks up with `..` is rejected rather than
/// allowed to write outside the cache. Each segment must also be a Windows-safe
/// file name (no trailing dot or space, no reserved device name, no wildcard,
/// quote, redirection or control character) and must not carry `#`, which would
/// turn the rest of the source URL into a fragment.
fn validated_source_relative_segments(relative_path: &str) -> Result<Vec<String>> {
    let normalized = relative_path.replace('\\', "/");
    let unsafe_path = || anyhow!("source index path '{relative_path}' is not a safe relative path");
    if normalized.is_empty() || normalized.starts_with('/') {
        return Err(unsafe_path());
    }

    normalized
        .split('/')
        .map(|segment| {
            if is_safe_file_name(segment) && !segment.contains('#') {
                Ok(segment.to_owned())
            } else {
                Err(unsafe_path())
            }
        })
        .collect()
}

fn load_store(app_root: &Path) -> Result<SourceStore> {
    if uses_packaged_layout(app_root)
        && let Some(store) = load_packaged_store(app_root)?
    {
        return Ok(store);
    }

    let path = store_path(app_root);
    if !path.exists() {
        let store = SourceStore::default();
        save_store(app_root, &store)?;
        return Ok(store);
    }

    let bytes = fs::read(path).context("failed to read source store")?;
    serde_json::from_slice(&bytes).context("failed to parse source store")
}

fn load_effective_source_store(app_root: &Path, source_mode: SourceMode) -> Result<(EffectiveSourceMode, SourceStore)> {
    if uses_system_winget_source_commands(app_root) {
        return Ok((
            EffectiveSourceMode::SystemWingetDirect,
            load_system_winget_source_store()?,
        ));
    }

    match source_mode {
        SourceMode::Private => Ok((EffectiveSourceMode::Private, load_store(app_root)?)),
        SourceMode::SystemWingetMirror => {
            let store = load_or_refresh_system_winget_mirror_store(app_root, false)?;
            Ok((EffectiveSourceMode::SystemWingetMirror, store))
        }
        SourceMode::Auto => match load_or_refresh_system_winget_mirror_store(app_root, false) {
            Ok(store) => Ok((EffectiveSourceMode::SystemWingetMirror, store)),
            Err(_) => Ok((EffectiveSourceMode::Private, load_store(app_root)?)),
        },
    }
}

fn system_winget_mirror_store_path(app_root: &Path) -> PathBuf {
    app_root.join(SYSTEM_WINGET_MIRROR_STORE_FILE_NAME)
}

fn load_system_winget_mirror_store(app_root: &Path) -> Result<Option<SourceStore>> {
    let path = system_winget_mirror_store_path(app_root);
    if !path.exists() {
        return Ok(None);
    }

    let bytes = fs::read(path).context("failed to read system WinGet mirror source store")?;
    serde_json::from_slice(&bytes)
        .context("failed to parse system WinGet mirror source store")
        .map(Some)
}

fn save_system_winget_mirror_store(app_root: &Path, store: &SourceStore) -> Result<()> {
    write_json(system_winget_mirror_store_path(app_root), store)
}

/// Freshness follows a stamp that only a successful `winget source export` writes. The
/// mirror store file itself is rewritten by ordinary pre-indexed metadata saves, so its
/// timestamp would let index activity keep a stale source list looking fresh forever.
fn system_winget_mirror_is_fresh(app_root: &Path, max_age: StdDuration) -> bool {
    if !system_winget_mirror_store_path(app_root).exists() {
        return false;
    }

    fs::metadata(system_winget_mirror_export_stamp_path(app_root))
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < max_age)
}

fn system_winget_mirror_export_stamp_path(app_root: &Path) -> PathBuf {
    app_root.join(SYSTEM_WINGET_MIRROR_EXPORT_STAMP_FILE_NAME)
}

/// A stamp that cannot be written only costs the export gate, so it must not fail the
/// export that just succeeded.
fn stamp_system_winget_mirror_export(app_root: &Path) {
    let _ = fs::write(
        system_winget_mirror_export_stamp_path(app_root),
        Utc::now().to_rfc3339(),
    );
}

fn system_winget_source_refresh_warning(error: &anyhow::Error) -> String {
    format!("Could not refresh the system WinGet sources; using the sources Pinget cached earlier. {error:#}")
}

fn load_or_refresh_system_winget_mirror_store(app_root: &Path, force_refresh: bool) -> Result<SourceStore> {
    // The mirror is only a cache of `winget source export`: an unreadable one (say, cut short
    // by an interrupted write) is re-exported rather than failing every open from then on.
    if !force_refresh && let Ok(Some(store)) = load_system_winget_mirror_store(app_root) {
        return Ok(store);
    }

    refresh_system_winget_mirror_store(app_root)
}

fn refresh_system_winget_mirror_store(app_root: &Path) -> Result<SourceStore> {
    // The prior mirror only contributes cached refresh metadata, so an unreadable one is dropped.
    let prior = load_system_winget_mirror_store(app_root)
        .ok()
        .flatten()
        .unwrap_or_default();
    let mut exported = load_system_winget_source_store()?;
    merge_source_cache_metadata(&mut exported, &prior);
    save_system_winget_mirror_store(app_root, &exported)?;
    stamp_system_winget_mirror_export(app_root);
    Ok(exported)
}

fn merge_source_cache_metadata(target: &mut SourceStore, prior: &SourceStore) {
    for source in &mut target.sources {
        // ETag, Last-Modified and the source version describe what was fetched from the old
        // argument; a source re-added at another URL must not revalidate against them.
        let Some(previous) = prior.sources.iter().find(|previous| {
            previous.identifier.eq_ignore_ascii_case(&source.identifier)
                && same_source_argument(&previous.arg, &source.arg)
        }) else {
            continue;
        };
        source.last_update = previous.last_update;
        source.source_version = previous.source_version.clone();
        source.etag = previous.etag.clone();
        source.last_modified = previous.last_modified.clone();
        source.publisher = previous.publisher.clone();
        source.trusted_ca = previous.trusted_ca.clone();
        source.cert_thumbprints = previous.cert_thumbprints.clone();
        source.artifact_signing_publisher_ids = previous.artifact_signing_publisher_ids.clone();
    }
}

fn same_source_argument(left: &str, right: &str) -> bool {
    left.trim()
        .trim_end_matches('/')
        .eq_ignore_ascii_case(right.trim().trim_end_matches('/'))
}

fn save_store(app_root: &Path, store: &SourceStore) -> Result<()> {
    if uses_system_winget_source_commands(app_root) {
        bail!("System WinGet source settings must be modified through winget.");
    }

    if uses_packaged_layout(app_root) {
        return save_packaged_store(app_root, store);
    }

    write_json(store_path(app_root), store)
}

fn load_packaged_store(app_root: &Path) -> Result<Option<SourceStore>> {
    let user_sources_path = packaged_user_sources_path(app_root)?;
    let metadata_path = app_root.join("sources_metadata");
    let user_sources_yaml = fs::read_to_string(&user_sources_path).ok();
    let metadata_yaml = fs::read_to_string(&metadata_path).ok();
    load_packaged_store_from_streams(user_sources_yaml.as_deref(), metadata_yaml.as_deref())
}

fn load_packaged_store_from_streams(
    user_sources_yaml: Option<&str>,
    metadata_yaml: Option<&str>,
) -> Result<Option<SourceStore>> {
    if is_secure_settings_stub(user_sources_yaml) {
        return load_system_winget_source_store().map(Some);
    }

    Ok(parse_packaged_source_store(user_sources_yaml, metadata_yaml))
}

fn save_packaged_store(app_root: &Path, store: &SourceStore) -> Result<()> {
    let user_sources_path = packaged_user_sources_path(app_root)?;
    if let Some(parent) = user_sources_path.parent() {
        fs::create_dir_all(parent).context("failed to create packaged source stream directory")?;
    }

    fs::write(&user_sources_path, render_packaged_sources_yaml(store))
        .context("failed to write packaged user_sources stream")?;
    fs::write(app_root.join("sources_metadata"), render_packaged_metadata_yaml(store))
        .context("failed to write packaged source metadata")?;
    Ok(())
}

fn uses_system_winget_source_commands(app_root: &Path) -> bool {
    if !uses_packaged_layout(app_root) {
        return false;
    }

    #[cfg(windows)]
    {
        let Ok(user_sources_path) = packaged_user_sources_path(app_root) else {
            return false;
        };

        let user_sources_yaml = fs::read_to_string(user_sources_path).ok();
        is_secure_settings_stub(user_sources_yaml.as_deref())
    }

    #[cfg(not(windows))]
    {
        false
    }
}

fn is_secure_settings_stub(value: Option<&str>) -> bool {
    value
        .map(str::trim_start)
        .is_some_and(|value| value.starts_with("SHA256:") || value.starts_with("sha256:"))
}

fn load_system_winget_source_store() -> Result<SourceStore> {
    let result = run_checked_winget_source_command(build_winget_source_export_arguments(), "export WinGet sources")?;
    Ok(SourceStore {
        sources: parse_system_winget_source_export(&result.stdout)?,
    })
}

fn system_winget_add_source(name: &str, arg: &str, kind: SourceKind, trust_level: &str, explicit: bool) -> Result<()> {
    run_checked_winget_source_command(
        build_winget_source_add_arguments(name, arg, kind, trust_level, explicit),
        &format!("add WinGet source '{name}'"),
    )?;
    Ok(())
}

fn system_winget_remove_source(name: &str) -> Result<()> {
    run_checked_winget_source_command(
        vec![
            "source".to_owned(),
            "remove".to_owned(),
            "--name".to_owned(),
            name.to_owned(),
            "--disable-interactivity".to_owned(),
        ],
        &format!("remove WinGet source '{name}'"),
    )?;
    Ok(())
}

fn system_winget_reset_source(name: &str) -> Result<()> {
    run_checked_winget_source_command(
        vec![
            "source".to_owned(),
            "reset".to_owned(),
            "--name".to_owned(),
            name.to_owned(),
            "--force".to_owned(),
            "--disable-interactivity".to_owned(),
        ],
        &format!("reset WinGet source '{name}'"),
    )?;
    Ok(())
}

fn system_winget_reset_sources() -> Result<()> {
    run_checked_winget_source_command(
        vec![
            "source".to_owned(),
            "reset".to_owned(),
            "--force".to_owned(),
            "--disable-interactivity".to_owned(),
        ],
        "reset WinGet sources",
    )?;
    Ok(())
}

fn system_winget_update_sources(name: Option<&str>) -> Result<String> {
    let mut args = vec!["source".to_owned(), "update".to_owned()];
    if let Some(name) = name {
        args.push("--name".to_owned());
        args.push(name.to_owned());
    }

    args.push("--disable-interactivity".to_owned());
    let result = run_checked_winget_source_command(
        args,
        if name.is_some() {
            "update WinGet source"
        } else {
            "update WinGet sources"
        },
    )?;
    let detail = result.stdout.trim();
    Ok(if detail.is_empty() {
        "Done".to_owned()
    } else {
        detail.to_owned()
    })
}

fn build_winget_source_export_arguments() -> Vec<String> {
    vec![
        "source".to_owned(),
        "export".to_owned(),
        "--disable-interactivity".to_owned(),
    ]
}

fn build_winget_source_add_arguments(
    name: &str,
    arg: &str,
    kind: SourceKind,
    trust_level: &str,
    explicit: bool,
) -> Vec<String> {
    let mut args = vec![
        "source".to_owned(),
        "add".to_owned(),
        "--name".to_owned(),
        name.to_owned(),
        "--arg".to_owned(),
        arg.to_owned(),
        "--type".to_owned(),
        packaged_source_type(kind).to_owned(),
        "--disable-interactivity".to_owned(),
    ];

    if !trust_level.trim().is_empty() {
        args.push("--trust-level".to_owned());
        args.push(if trust_level.eq_ignore_ascii_case("Trusted") {
            "trusted".to_owned()
        } else {
            "none".to_owned()
        });
    }

    if explicit {
        args.push("--explicit".to_owned());
    }

    args
}

#[derive(Debug)]
struct WingetSourceCommandResult {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

type WingetSourceCommandRunner = fn(&[String]) -> Result<WingetSourceCommandResult>;

static SYSTEM_WINGET_SOURCE_COMMAND_RUNNER: RwLock<WingetSourceCommandRunner> =
    RwLock::new(run_winget_source_command_process);

/// Serializes the tests (in every test module) that swap the global WinGet command runner.
#[cfg(test)]
static SYSTEM_WINGET_RUNNER_TEST_LOCK: Mutex<()> = Mutex::new(());

fn run_checked_winget_source_command(args: Vec<String>, action: &str) -> Result<WingetSourceCommandResult> {
    let result = run_winget_source_command(&args)?;
    if result.exit_code == 0 {
        return Ok(result);
    }

    let detail = [result.stderr.trim(), result.stdout.trim()]
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if detail.is_empty() {
        bail!("Failed to {action}; winget exited with code {}.", result.exit_code);
    }

    bail!(
        "Failed to {action}; winget exited with code {}:\n{}",
        result.exit_code,
        detail
    );
}

fn run_winget_source_command(args: &[String]) -> Result<WingetSourceCommandResult> {
    let runner = *SYSTEM_WINGET_SOURCE_COMMAND_RUNNER
        .read()
        .map_err(|_| anyhow!("failed to read WinGet source command runner"))?;
    runner(args)
}

fn run_winget_source_command_process(args: &[String]) -> Result<WingetSourceCommandResult> {
    use std::process::Command;

    let program = resolve_system_winget_program()?;
    let output = Command::new(&program)
        .args(args)
        .output()
        .with_context(|| format!("failed to run the WinGet source command with {}", program.display()))?;

    Ok(WingetSourceCommandResult {
        exit_code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn resolve_system_winget_program() -> Result<PathBuf> {
    resolve_system_winget_program_from(
        std::env::var_os(SYSTEM_WINGET_PROGRAM_ENV_VAR),
        current_executable_directory(),
        std::env::var_os("PATH"),
        &system_winget_fallback_directories,
        &|candidate| candidate.is_file(),
    )
}

fn current_executable_directory() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|executable| executable.parent().map(Path::to_path_buf))
}

/// WinGet ships as an App Execution Alias, so a host that inherited a PATH without
/// %LOCALAPPDATA%\Microsoft\WindowsApps cannot spawn it by name at all. Look past the
/// PATH before giving up, and let a host that already knows the location say so.
///
/// The directory of the running executable keeps the precedence it had while this spawned
/// `winget` by name: Windows resolves a bare program name against the application directory
/// before the PATH, and a host that ships its own copy relies on that.
fn resolve_system_winget_program_from(
    configured: Option<OsString>,
    application_directory: Option<PathBuf>,
    search_path: Option<OsString>,
    fallback_directories: &dyn Fn() -> Vec<PathBuf>,
    is_file: &dyn Fn(&Path) -> bool,
) -> Result<PathBuf> {
    if let Some(configured) = configured.filter(|value| !value.to_string_lossy().trim().is_empty()) {
        let configured = PathBuf::from(configured);
        if is_file(&configured) {
            return Ok(configured);
        }

        let nested = configured.join(SYSTEM_WINGET_PROGRAM_NAME);
        if is_file(&nested) {
            return Ok(nested);
        }

        bail!(
            "{SYSTEM_WINGET_PROGRAM_ENV_VAR} is set to {}, where no {SYSTEM_WINGET_PROGRAM_NAME} was found.",
            configured.display()
        );
    }

    if let Some(program) = first_system_winget_program(application_directory, is_file) {
        return Ok(program);
    }

    let search_directories = search_path
        .as_deref()
        .map(|value| std::env::split_paths(value).collect::<Vec<_>>())
        .unwrap_or_default();

    if let Some(program) = first_system_winget_program(search_directories, is_file) {
        return Ok(program);
    }

    // Enumerating the App Installer package locations reads the registry, so it stays
    // behind the PATH: the machines that already resolve winget by name pay nothing.
    if let Some(program) = first_system_winget_program(fallback_directories(), is_file) {
        return Ok(program);
    }

    bail!(
        "{SYSTEM_WINGET_PROGRAM_NAME} was not found on the PATH or in the App Installer install locations. Set {SYSTEM_WINGET_PROGRAM_ENV_VAR} to its full path, or install the App Installer."
    )
}

fn first_system_winget_program(
    directories: impl IntoIterator<Item = PathBuf>,
    is_file: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    directories.into_iter().find_map(|directory| {
        let candidate = directory.join(SYSTEM_WINGET_PROGRAM_NAME);
        is_file(&candidate).then_some(candidate)
    })
}

#[cfg(windows)]
fn system_winget_fallback_directories() -> Vec<PathBuf> {
    let mut directories = Vec::new();
    if let Some(local_app_data) = dirs::data_local_dir() {
        directories.push(local_app_data.join("Microsoft").join("WindowsApps"));
    }

    directories.extend(app_installer_package_directories());
    directories
}

#[cfg(not(windows))]
fn system_winget_fallback_directories() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(windows)]
fn app_installer_package_directories() -> Vec<PathBuf> {
    let Ok(packages) = RegKey::predef(HKEY_CURRENT_USER).open_subkey(APPMODEL_PACKAGES_PATH) else {
        return Vec::new();
    };

    let mut found: Vec<(String, PathBuf)> = Vec::new();
    for key_name in packages.enum_keys().flatten() {
        let Some(metadata) = parse_msix_package_full_name(&key_name) else {
            continue;
        };
        if metadata.family_name != PACKAGED_FAMILY_NAME || is_msix_split_resource_package(&metadata.resource_id) {
            continue;
        }

        let Ok(entry) = packages.open_subkey(&key_name) else {
            continue;
        };
        let Some(package_root) = read_reg_string(&entry, "PackageRootFolder") else {
            continue;
        };

        found.push((metadata.version, PathBuf::from(package_root)));
    }

    found.sort_by(|left, right| compare_version(&right.0, &left.0));
    found.into_iter().map(|(_, directory)| directory).collect()
}

fn parse_system_winget_source_export(output: &str) -> Result<Vec<SourceRecord>> {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    if let Ok(value) = serde_json::from_str::<JsonValue>(trimmed)
        && let Some(sources) = parse_system_winget_source_export_value(&value)?
    {
        return Ok(sources);
    }

    // With nothing configured, WinGet's ExportSourceList prints the localized
    // SourceListNoSources message instead of JSON; that is an empty list, not an error.
    if !output
        .lines()
        .map(str::trim)
        .any(|line| line.starts_with('{') || line.starts_with('['))
    {
        return Ok(Vec::new());
    }

    let mut sources = Vec::new();
    for line in output.replace("\r\n", "\n").lines().map(str::trim) {
        if line.is_empty() {
            continue;
        }

        let value: JsonValue = serde_json::from_str(line)
            .with_context(|| format!("WinGet source export returned a non-source line: {line}"))?;
        let Some(mut parsed) = parse_system_winget_source_export_value(&value)? else {
            bail!("WinGet source export returned a non-source line: {line}");
        };
        sources.append(&mut parsed);
    }

    Ok(sources)
}

fn parse_system_winget_source_export_value(value: &JsonValue) -> Result<Option<Vec<SourceRecord>>> {
    match value {
        JsonValue::Array(items) => items
            .iter()
            .map(parse_system_winget_source_record)
            .collect::<Result<Vec<_>>>()
            .map(Some),
        JsonValue::Object(object) => {
            if let Some(JsonValue::Array(items)) = object.get("Sources") {
                items
                    .iter()
                    .map(parse_system_winget_source_record)
                    .collect::<Result<Vec<_>>>()
                    .map(Some)
            } else if object.contains_key("Name") {
                Ok(Some(vec![parse_system_winget_source_record(value)?]))
            } else {
                Ok(None)
            }
        }
        _ => Ok(None),
    }
}

fn parse_system_winget_source_record(value: &JsonValue) -> Result<SourceRecord> {
    let object = value
        .as_object()
        .ok_or_else(|| anyhow!("WinGet source export entry was not an object"))?;
    let name = required_json_string(object, "Name")?;
    let source_type = required_json_string(object, "Type")?;
    let arg = required_json_string(object, "Arg")?;
    let kind = parse_system_winget_source_kind(&source_type)?;
    let identifier = optional_json_string(object, "Identifier")
        .or_else(|| optional_json_string(object, "Data"))
        .unwrap_or_else(|| name.clone());

    Ok(SourceRecord {
        name,
        kind,
        arg,
        identifier,
        trust_level: parse_system_winget_trust_level(object),
        explicit: optional_json_bool(object, "Explicit").unwrap_or(false),
        priority: optional_json_i32(object, "Priority").unwrap_or_default(),
        last_update: None,
        source_version: None,
        etag: None,
        last_modified: None,
        publisher: None,
        trusted_ca: Vec::new(),
        cert_thumbprints: Vec::new(),
        artifact_signing_publisher_ids: Vec::new(),
    })
}

fn required_json_string(object: &JsonMap<String, JsonValue>, key: &str) -> Result<String> {
    optional_json_string(object, key).ok_or_else(|| anyhow!("WinGet source export did not include '{key}'."))
}

fn optional_json_string(object: &JsonMap<String, JsonValue>, key: &str) -> Option<String> {
    match object.get(key)? {
        JsonValue::String(value) => Some(value.clone()),
        JsonValue::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn optional_json_bool(object: &JsonMap<String, JsonValue>, key: &str) -> Option<bool> {
    match object.get(key)? {
        JsonValue::Bool(value) => Some(*value),
        JsonValue::String(value) => value.parse().ok(),
        _ => None,
    }
}

fn optional_json_i32(object: &JsonMap<String, JsonValue>, key: &str) -> Option<i32> {
    match object.get(key)? {
        JsonValue::Number(value) => value.as_i64().and_then(|value| i32::try_from(value).ok()),
        JsonValue::String(value) => value.parse().ok(),
        _ => None,
    }
}

fn parse_system_winget_source_kind(value: &str) -> Result<SourceKind> {
    if value.eq_ignore_ascii_case("Microsoft.PreIndexed.Package") {
        Ok(SourceKind::PreIndexed)
    } else if value.eq_ignore_ascii_case("Microsoft.Rest") {
        Ok(SourceKind::Rest)
    } else {
        bail!("Unsupported WinGet source type '{value}'.")
    }
}

fn parse_system_winget_trust_level(object: &JsonMap<String, JsonValue>) -> String {
    let Some(value) = object.get("TrustLevel") else {
        return "None".to_owned();
    };

    match value {
        JsonValue::Array(items) if items.iter().any(json_trust_value_is_trusted) => "Trusted".to_owned(),
        JsonValue::String(_) if json_trust_value_is_trusted(value) => "Trusted".to_owned(),
        JsonValue::Number(value) if value.as_i64().unwrap_or_default() > 0 => "Trusted".to_owned(),
        _ => "None".to_owned(),
    }
}

fn json_trust_value_is_trusted(value: &JsonValue) -> bool {
    value
        .as_str()
        .is_some_and(|value| value.eq_ignore_ascii_case("Trusted"))
}

fn parse_packaged_source_store(user_sources_yaml: Option<&str>, metadata_yaml: Option<&str>) -> Option<SourceStore> {
    if user_sources_yaml.is_none() && metadata_yaml.is_none() {
        return None;
    }

    let mut sources = SourceStore::default().sources;
    for entry in parse_packaged_yaml_entries(user_sources_yaml) {
        let Some(name) = entry.get("Name").and_then(|value| value.clone()) else {
            continue;
        };

        if yaml_bool(entry.get("IsTombstone")) {
            sources.retain(|source| !source.name.eq_ignore_ascii_case(&name));
            continue;
        }

        let Some(mapped) = map_packaged_source_entry(&entry) else {
            continue;
        };

        if let Some(existing) = sources
            .iter_mut()
            .find(|source| source.name.eq_ignore_ascii_case(&name))
        {
            *existing = mapped;
        } else {
            sources.push(mapped);
        }
    }

    for entry in parse_packaged_yaml_entries(metadata_yaml) {
        let Some(name) = entry.get("Name").and_then(|value| value.clone()) else {
            continue;
        };

        let Some(source) = sources
            .iter_mut()
            .find(|source| source.name.eq_ignore_ascii_case(&name))
        else {
            continue;
        };

        if let Some(last_update) = entry
            .get("LastUpdate")
            .and_then(|value| value.as_deref())
            .and_then(parse_packaged_datetime)
        {
            source.last_update = Some(last_update);
        }

        if let Some(source_version) = entry.get("SourceVersion").and_then(|value| value.clone())
            && !source_version.is_empty()
        {
            source.source_version = Some(source_version);
        }

        if let Some(etag) = entry.get("ETag").and_then(|value| value.clone())
            && !etag.is_empty()
        {
            source.etag = Some(etag);
        }

        if let Some(last_modified) = entry.get("LastModified").and_then(|value| value.clone())
            && !last_modified.is_empty()
        {
            source.last_modified = Some(last_modified);
        }
    }

    // Like WinGet's SourceList (a stable sort on Priority), higher priorities come first and
    // sources of equal priority keep their listed order.
    sources.sort_by_key(|source| std::cmp::Reverse(source.priority));
    Some(SourceStore { sources })
}

fn parse_packaged_yaml_entries(yaml: Option<&str>) -> Vec<BTreeMap<String, Option<String>>> {
    let Some(yaml) = yaml else {
        return Vec::new();
    };

    let mut entries = Vec::new();
    let mut current: Option<BTreeMap<String, Option<String>>> = None;
    for raw_line in yaml.replace("\r\n", "\n").split('\n') {
        let line = raw_line.trim_end();
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.eq_ignore_ascii_case("Sources:") {
            continue;
        }

        if let Some(remainder) = trimmed.strip_prefix("- ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }

            let mut entry = BTreeMap::new();
            add_packaged_yaml_key_value(&mut entry, remainder);
            current = Some(entry);
            continue;
        }

        if let Some(entry) = current.as_mut() {
            add_packaged_yaml_key_value(entry, trimmed);
        }
    }

    if let Some(entry) = current {
        entries.push(entry);
    }

    entries
}

fn add_packaged_yaml_key_value(entry: &mut BTreeMap<String, Option<String>>, line: &str) {
    let Some((key, value)) = line.split_once(':') else {
        return;
    };

    entry.insert(key.trim().to_owned(), Some(unquote_yaml_scalar(value.trim())));
}

/// Reads a flow scalar: single-quoted (`''` is a literal `'`), double-quoted (backslash
/// escapes), or plain.
fn unquote_yaml_scalar(value: &str) -> String {
    if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        return value[1..value.len() - 1].replace("''", "'");
    }
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        return unescape_yaml_double_quoted(&value[1..value.len() - 1]);
    }

    value.to_owned()
}

fn unescape_yaml_double_quoted(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            result.push(ch);
            continue;
        }

        let Some(escape) = chars.next() else {
            result.push('\\');
            break;
        };
        let hex_digits = match escape {
            'x' => 2,
            'u' => 4,
            'U' => 8,
            _ => 0,
        };
        if hex_digits > 0 {
            let digits: String = chars.clone().take(hex_digits).collect();
            let decoded = if digits.len() == hex_digits && digits.chars().all(|digit| digit.is_ascii_hexdigit()) {
                u32::from_str_radix(&digits, 16).ok().and_then(char::from_u32)
            } else {
                None
            };
            if let Some(decoded) = decoded {
                result.push(decoded);
                for _ in 0..hex_digits {
                    chars.next();
                }
            } else {
                result.push('\\');
                result.push(escape);
            }
            continue;
        }

        match escape {
            '0' => result.push('\0'),
            'a' => result.push('\u{7}'),
            'b' => result.push('\u{8}'),
            't' | '\t' => result.push('\t'),
            'n' => result.push('\n'),
            'v' => result.push('\u{b}'),
            'f' => result.push('\u{c}'),
            'r' => result.push('\r'),
            'e' => result.push('\u{1b}'),
            ' ' => result.push(' '),
            '"' => result.push('"'),
            '/' => result.push('/'),
            '\\' => result.push('\\'),
            'N' => result.push('\u{85}'),
            '_' => result.push('\u{a0}'),
            'L' => result.push('\u{2028}'),
            'P' => result.push('\u{2029}'),
            other => {
                result.push('\\');
                result.push(other);
            }
        }
    }
    result
}

fn map_packaged_source_entry(entry: &BTreeMap<String, Option<String>>) -> Option<SourceRecord> {
    let name = entry.get("Name").and_then(|value| value.clone())?;
    let source_type = entry.get("Type").and_then(|value| value.clone())?;
    let arg = entry.get("Arg").and_then(|value| value.clone())?;
    let kind = parse_packaged_source_kind(&source_type)?;

    Some(SourceRecord {
        name: name.clone(),
        kind,
        arg,
        identifier: entry
            .get("Identifier")
            .and_then(|value| value.clone())
            .or_else(|| entry.get("Data").and_then(|value| value.clone()))
            .unwrap_or(name),
        trust_level: parse_packaged_trust_level(entry.get("TrustLevel").and_then(|value| value.as_deref())),
        explicit: yaml_bool(entry.get("Explicit")),
        priority: entry
            .get("Priority")
            .and_then(|value| value.as_deref())
            .and_then(|value| value.parse::<i32>().ok())
            .unwrap_or_default(),
        last_update: None,
        source_version: None,
        etag: None,
        last_modified: None,
        publisher: None,
        trusted_ca: Vec::new(),
        cert_thumbprints: Vec::new(),
        artifact_signing_publisher_ids: Vec::new(),
    })
}

fn parse_packaged_source_kind(value: &str) -> Option<SourceKind> {
    if value.eq_ignore_ascii_case("Microsoft.PreIndexed.Package") {
        Some(SourceKind::PreIndexed)
    } else if value.eq_ignore_ascii_case("Pinget.PreIndexed.Homebrew") {
        Some(SourceKind::HomebrewPreIndexed)
    } else if value.eq_ignore_ascii_case("Microsoft.Rest") {
        Some(SourceKind::Rest)
    } else {
        None
    }
}

fn parse_packaged_trust_level(value: Option<&str>) -> String {
    match value {
        Some(raw) if raw.eq_ignore_ascii_case("Trusted") => "Trusted".to_owned(),
        Some(raw) if raw.parse::<i64>().ok().unwrap_or_default() > 0 => "Trusted".to_owned(),
        _ => "None".to_owned(),
    }
}

fn yaml_bool(value: Option<&Option<String>>) -> bool {
    value
        .and_then(|raw| raw.as_deref())
        .and_then(|raw| raw.parse::<bool>().ok())
        .unwrap_or(false)
}

fn parse_packaged_datetime(value: &str) -> Option<DateTime<Utc>> {
    if let Ok(unix_seconds) = value.parse::<i64>() {
        return DateTime::<Utc>::from_timestamp(unix_seconds, 0);
    }

    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|value| value.with_timezone(&Utc))
}

fn render_packaged_sources_yaml(store: &SourceStore) -> String {
    let mut lines = vec!["Sources:".to_owned()];
    for source in &store.sources {
        lines.push(format!("  - Name: {}", yaml_scalar(&source.name)));
        lines.push(format!("    Type: {}", packaged_source_type(source.kind)));
        lines.push(format!("    Arg: {}", yaml_scalar(&source.arg)));
        lines.push(format!("    Data: {}", yaml_scalar(&source.identifier)));
        // WinGet's SourceList reads the identifier from `Identifier`, never from `Data`.
        lines.push(format!("    Identifier: {}", yaml_scalar(&source.identifier)));
        lines.push(format!(
            "    TrustLevel: {}",
            if source.trust_level.eq_ignore_ascii_case("Trusted") {
                1
            } else {
                0
            }
        ));
        lines.push(format!("    Explicit: {}", source.explicit));
        lines.push(format!("    Priority: {}", source.priority));
        lines.push("    IsTombstone: false".to_owned());
    }
    // A removed default source is only remembered as a tombstone; without one the
    // defaults come back on the next load (WinGet SourceList::RemoveSource).
    for default_source in SourceStore::default().sources {
        if store
            .sources
            .iter()
            .any(|source| source.name.eq_ignore_ascii_case(&default_source.name))
        {
            continue;
        }
        lines.push(format!("  - Name: {}", yaml_scalar(&default_source.name)));
        lines.push("    Type: ''".to_owned());
        lines.push("    Arg: ''".to_owned());
        lines.push("    Data: ''".to_owned());
        lines.push("    IsTombstone: true".to_owned());
    }
    lines.push(String::new());
    lines.join("\n")
}

fn render_packaged_metadata_yaml(store: &SourceStore) -> String {
    let mut lines = vec!["Sources:".to_owned()];
    for source in &store.sources {
        if source.last_update.is_none()
            && source.source_version.is_none()
            && source.etag.is_none()
            && source.last_modified.is_none()
        {
            continue;
        }

        lines.push(format!("  - Name: {}", yaml_scalar(&source.name)));
        if let Some(last_update) = source.last_update {
            lines.push(format!("    LastUpdate: {}", last_update.timestamp()));
        }
        if let Some(source_version) = &source.source_version {
            lines.push(format!("    SourceVersion: {}", yaml_scalar(source_version)));
        }
        if let Some(etag) = &source.etag {
            lines.push(format!("    ETag: {}", yaml_scalar(etag)));
        }
        if let Some(last_modified) = &source.last_modified {
            lines.push(format!("    LastModified: {}", yaml_scalar(last_modified)));
        }
    }
    lines.push(String::new());
    lines.join("\n")
}

/// Always single-quoted, so a value that YAML would read as something else (a quoted
/// ETag, `#comment`, `true`, a number) round-trips as the same string.
fn yaml_scalar(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn uses_packaged_layout(app_root: &Path) -> bool {
    #[cfg(windows)]
    {
        try_get_packaged_local_state_root(app_root).is_some()
    }

    #[cfg(not(windows))]
    {
        let _ = app_root;
        false
    }
}

#[cfg(windows)]
fn try_get_packaged_local_state_root(app_root: &Path) -> Option<PathBuf> {
    let local_state = app_root.file_name()?.to_string_lossy();
    if !local_state.eq_ignore_ascii_case("LocalState") {
        return None;
    }

    let family = app_root.parent()?.file_name()?.to_string_lossy();
    if !family.eq_ignore_ascii_case(PACKAGED_FAMILY_NAME) {
        return None;
    }

    let packages = app_root.parent()?.parent()?.file_name()?.to_string_lossy();
    if !packages.eq_ignore_ascii_case("Packages") {
        return None;
    }

    Some(app_root.to_path_buf())
}

#[cfg(windows)]
fn packaged_user_sources_path(app_root: &Path) -> Result<PathBuf> {
    let _ = try_get_packaged_local_state_root(app_root).ok_or_else(|| anyhow!("not a packaged WinGet app root"))?;
    Ok(packaged_secure_settings_root()?.join("user_sources"))
}

#[cfg(not(windows))]
fn packaged_user_sources_path(_app_root: &Path) -> Result<PathBuf> {
    bail!("packaged WinGet source streams are only available on Windows")
}

#[cfg(windows)]
fn packaged_secure_settings_root() -> Result<PathBuf> {
    let program_data = std::env::var_os("PROGRAMDATA")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("unable to determine ProgramData path"))?;
    Ok(program_data
        .join("Microsoft")
        .join("WinGet")
        .join(current_user_sid()?)
        .join("settings")
        .join("pkg")
        .join(PACKAGED_NAME))
}

#[cfg(windows)]
#[allow(clippy::multiple_unsafe_ops_per_block)]
fn current_user_sid() -> Result<String> {
    fn close_token(token: HANDLE) {
        if !token.is_null() {
            // SAFETY: token is a HANDLE returned by OpenProcessToken and may be closed once here.
            unsafe {
                CloseHandle(token);
            }
        }
    }

    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: GetCurrentProcess returns a pseudo-handle valid for OpenProcessToken in this process.
    let current_process = unsafe { GetCurrentProcess() };
    // SAFETY: token points to valid storage for the process token handle on success.
    if unsafe { OpenProcessToken(current_process, TOKEN_QUERY, &mut token) } == 0 {
        bail!("failed to open current process token")
    }

    let mut length = 0;
    // SAFETY: The null buffer call asks Windows for the required buffer length.
    unsafe {
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut length);
    }

    let element_size = size_of::<TOKEN_USER>();
    let element_count = (length as usize).div_ceil(element_size);
    let mut buffer = vec![MaybeUninit::<TOKEN_USER>::uninit(); element_count];
    // SAFETY: buffer is aligned for TOKEN_USER and has at least length bytes of storage.
    if unsafe { GetTokenInformation(token, TokenUser, buffer.as_mut_ptr().cast(), length, &mut length) } == 0 {
        close_token(token);
        bail!("failed to get current user token information")
    }

    // SAFETY: GetTokenInformation initialized the buffer as a TOKEN_USER structure.
    let token_user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let mut sid_ptr: *mut u16 = std::ptr::null_mut();
    // SAFETY: token_user.User.Sid is supplied by Windows and sid_ptr receives a LocalAlloc buffer on success.
    if unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_ptr) } == 0 {
        close_token(token);
        bail!("failed to convert current user SID")
    }

    let mut len = 0usize;
    // SAFETY: sid_ptr is a null-terminated UTF-16 string returned by ConvertSidToStringSidW.
    while unsafe { *sid_ptr.wrapping_add(len) } != 0 {
        len += 1;
    }

    // SAFETY: sid_ptr points to len initialized UTF-16 code units.
    let sid_slice = unsafe { std::slice::from_raw_parts(sid_ptr, len) };
    let sid = OsString::from_wide(sid_slice).to_string_lossy().into_owned();
    // SAFETY: sid_ptr was allocated by ConvertSidToStringSidW and must be released with LocalFree.
    unsafe {
        LocalFree(sid_ptr.cast());
    }
    close_token(token);
    Ok(sid)
}

fn packaged_file_cache_root(app_root: &Path) -> PathBuf {
    app_root.join("Microsoft").join("Windows Package Manager")
}

fn cache_root(app_root: &Path) -> PathBuf {
    packaged_file_cache_root(app_root)
}

fn packaged_source_type(kind: SourceKind) -> &'static str {
    match kind {
        SourceKind::PreIndexed => "Microsoft.PreIndexed.Package",
        SourceKind::HomebrewPreIndexed => "Pinget.PreIndexed.Homebrew",
        SourceKind::Rest => "Microsoft.Rest",
    }
}

/// Turns a source name or identifier (a REST server picks its `SourceIdentifier`)
/// into a single Windows-safe directory name: path and wildcard characters and
/// control characters become `_`, and trailing dots and spaces (which Windows
/// drops) are trimmed. A name that is still unsafe — empty or dot-only (it would
/// name the parent directory), a reserved device name, a leading space, or too
/// long — is prefixed with `_`, falling back to `_` alone.
fn sanitize_path_segment(value: &str) -> String {
    let replaced: String = value
        .chars()
        .map(|ch| match ch {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ if ch.is_control() => '_',
            _ => ch,
        })
        .collect();
    let trimmed = replaced.trim_end_matches(['.', ' ']);
    if is_safe_file_name(trimmed) {
        return trimmed.to_owned();
    }
    let prefixed = format!("_{trimmed}");
    if is_safe_file_name(&prefixed) {
        prefixed
    } else {
        "_".to_owned()
    }
}

fn load_json_object(path: &Path) -> Result<JsonMap<String, JsonValue>> {
    if !path.exists() {
        return Ok(JsonMap::new());
    }

    let text = fs::read_to_string(path).context("failed to read JSON file")?;
    let value = parse_lenient_json(&text).context("failed to parse JSON file")?;
    Ok(match value {
        JsonValue::Object(object) => object,
        _ => JsonMap::new(),
    })
}

/// Parses settings JSON the way WinGet accepts it: a leading UTF-8 BOM, `//`
/// and `/* */` comments, and trailing commas are allowed.
fn parse_lenient_json(text: &str) -> serde_json::Result<JsonValue> {
    serde_json::from_str(&strip_json_comments_and_trailing_commas(
        text.strip_prefix('\u{feff}').unwrap_or(text),
    ))
}

/// Removes comments and trailing commas outside string literals. Comments are
/// replaced with whitespace so parse error positions stay meaningful.
fn strip_json_comments_and_trailing_commas(text: &str) -> String {
    let chars = text.chars().collect::<Vec<_>>();
    let mut output = String::with_capacity(text.len());
    // Byte offset in `output` of a comma followed only by whitespace/comments so far.
    let mut pending_comma: Option<usize> = None;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        match ch {
            '"' => {
                pending_comma = None;
                output.push(ch);
                index += 1;
                while index < chars.len() {
                    let string_char = chars[index];
                    output.push(string_char);
                    index += 1;
                    if string_char == '\\' {
                        if let Some(&escaped) = chars.get(index) {
                            output.push(escaped);
                            index += 1;
                        }
                    } else if string_char == '"' {
                        break;
                    }
                }
            }
            '/' if chars.get(index + 1) == Some(&'/') => {
                while index < chars.len() && chars[index] != '\n' {
                    index += 1;
                }
            }
            '/' if chars.get(index + 1) == Some(&'*') => {
                index += 2;
                while index < chars.len() && !(chars[index] == '*' && chars.get(index + 1) == Some(&'/')) {
                    if chars[index] == '\n' {
                        output.push('\n');
                    }
                    index += 1;
                }
                index = (index + 2).min(chars.len());
                output.push(' ');
            }
            '}' | ']' => {
                if let Some(comma) = pending_comma.take() {
                    output.replace_range(comma..=comma, " ");
                }
                output.push(ch);
                index += 1;
            }
            ',' => {
                pending_comma = Some(output.len());
                output.push(ch);
                index += 1;
            }
            _ => {
                if !ch.is_whitespace() {
                    pending_comma = None;
                }
                output.push(ch);
                index += 1;
            }
        }
    }

    output
}

fn save_json_object(path: PathBuf, value: &JsonMap<String, JsonValue>) -> Result<()> {
    write_json(path, value)
}

fn write_json<T: Serialize>(path: PathBuf, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).context("failed to create JSON parent directory")?;
    }

    let bytes = serde_json::to_vec_pretty(value).context("failed to serialize JSON")?;
    fs::write(path, bytes).context("failed to write JSON file")
}

fn merge_json_objects(
    current: &JsonMap<String, JsonValue>,
    update: &JsonMap<String, JsonValue>,
) -> JsonMap<String, JsonValue> {
    let mut merged = current.clone();
    for (key, value) in update {
        match (merged.get(key), value) {
            (Some(JsonValue::Object(current_object)), JsonValue::Object(update_object)) => {
                merged.insert(
                    key.clone(),
                    JsonValue::Object(merge_json_objects(current_object, update_object)),
                );
            }
            _ => {
                merged.insert(key.clone(), value.clone());
            }
        }
    }

    merged
}

fn json_contains(current: &JsonValue, expected: &JsonValue) -> bool {
    match expected {
        JsonValue::Object(expected_object) => match current {
            JsonValue::Object(current_object) => expected_object.iter().all(|(key, expected_child)| {
                current_object
                    .get(key)
                    .is_some_and(|current_child| json_contains(current_child, expected_child))
            }),
            _ => false,
        },
        JsonValue::Array(expected_array) => match current {
            JsonValue::Array(current_array) => {
                current_array.len() == expected_array.len()
                    && current_array
                        .iter()
                        .zip(expected_array.iter())
                        .all(|(current_child, expected_child)| json_contains(current_child, expected_child))
            }
            _ => false,
        },
        _ => current == expected,
    }
}

fn normalize_source_trust_level(trust_level: Option<&str>) -> Result<String> {
    match trust_level.unwrap_or("none").trim().to_ascii_lowercase().as_str() {
        "none" | "default" => Ok("None".to_owned()),
        "trusted" => Ok("Trusted".to_owned()),
        other => bail!("unsupported source trust level: {other}"),
    }
}

fn normalize_admin_setting_name(name: &str) -> Result<&'static str> {
    SUPPORTED_ADMIN_SETTINGS
        .iter()
        .copied()
        .find(|setting| setting.eq_ignore_ascii_case(name))
        .ok_or_else(|| anyhow!("unsupported admin setting: {name}"))
}

fn default_source_trust_level() -> String {
    "None".to_owned()
}

fn query_rows<T, F>(connection: &Connection, sql: &str, params: Vec<SqlValue>, mut map: F) -> Result<Vec<T>>
where
    F: FnMut(&SqlRow) -> Result<T>,
{
    let mut rows = pollster::block_on(connection.query(sql, params_from_iter(params)))
        .with_context(|| format!("failed to execute SQL query: {sql}"))?;
    let mut result = Vec::new();

    while let Some(row) = pollster::block_on(rows.next()).context("failed to read SQL row")? {
        result.push(map(&row)?);
    }

    Ok(result)
}

fn query_optional_value<T, F>(connection: &Connection, sql: &str, params: Vec<SqlValue>, map: F) -> Result<Option<T>>
where
    F: FnOnce(&SqlRow) -> Result<T>,
{
    let mut rows = pollster::block_on(connection.query(sql, params_from_iter(params)))
        .with_context(|| format!("failed to execute SQL query: {sql}"))?;

    match pollster::block_on(rows.next()).context("failed to read SQL row")? {
        Some(row) => Ok(Some(map(&row)?)),
        None => Ok(None),
    }
}

fn execute_sql(connection: &Connection, sql: &str, params: Vec<SqlValue>) -> Result<u64> {
    pollster::block_on(connection.execute(sql, params_from_iter(params)))
        .with_context(|| format!("failed to execute SQL statement: {sql}"))
}

fn execute_batch_sql(connection: &Connection, sql: &str) -> Result<()> {
    pollster::block_on(connection.execute_batch(sql)).with_context(|| format!("failed to execute SQL batch: {sql}"))
}

fn row_value(row: &SqlRow, index: usize) -> Result<SqlValue> {
    row.get_value(index)
        .with_context(|| format!("failed to read SQL column {index}"))
}

fn row_string(row: &SqlRow, index: usize) -> Result<String> {
    match row_value(row, index)? {
        SqlValue::Text(value) => Ok(value),
        SqlValue::Integer(value) => Ok(value.to_string()),
        SqlValue::Real(value) => Ok(value.to_string()),
        SqlValue::Blob(value) => String::from_utf8(value).context("SQL blob column was not valid UTF-8"),
        SqlValue::Null => bail!("SQL column {index} was unexpectedly NULL"),
    }
}

fn row_opt_string(row: &SqlRow, index: usize) -> Result<Option<String>> {
    match row_value(row, index)? {
        SqlValue::Null => Ok(None),
        SqlValue::Text(value) => Ok(Some(value)),
        SqlValue::Integer(value) => Ok(Some(value.to_string())),
        SqlValue::Real(value) => Ok(Some(value.to_string())),
        SqlValue::Blob(value) => Ok(Some(
            String::from_utf8(value).context("SQL blob column was not valid UTF-8")?,
        )),
    }
}

fn row_i64(row: &SqlRow, index: usize) -> Result<i64> {
    match row_value(row, index)? {
        SqlValue::Integer(value) => Ok(value),
        SqlValue::Text(value) => value
            .parse::<i64>()
            .with_context(|| format!("failed to parse integer from SQL text column {index}")),
        SqlValue::Real(value) => f64_to_i64_checked(value, index),
        SqlValue::Null => bail!("SQL column {index} was unexpectedly NULL"),
        SqlValue::Blob(_) => bail!("SQL column {index} was unexpectedly a blob"),
    }
}

fn row_hex_string(row: &SqlRow, index: usize) -> Result<String> {
    match row_value(row, index)? {
        SqlValue::Blob(value) => Ok(bytes_to_hex(&value)),
        SqlValue::Text(value) => Ok(value.to_ascii_lowercase()),
        SqlValue::Null => bail!("SQL column {index} was unexpectedly NULL"),
        SqlValue::Integer(value) => Ok(format!("{value:x}")),
        SqlValue::Real(value) => Ok(format!("{:x}", f64_to_i64_checked(value, index)?)),
    }
}

fn row_opt_hex_string(row: &SqlRow, index: usize) -> Result<Option<String>> {
    match row_value(row, index)? {
        SqlValue::Null => Ok(None),
        SqlValue::Blob(value) => Ok(Some(bytes_to_hex(&value))),
        SqlValue::Text(value) => Ok(Some(value.to_ascii_lowercase())),
        SqlValue::Integer(value) => Ok(Some(format!("{value:x}"))),
        SqlValue::Real(value) => Ok(Some(format!("{:x}", f64_to_i64_checked(value, index)?))),
    }
}

fn f64_to_i64_checked(value: f64, index: usize) -> Result<i64> {
    if !value.is_finite() {
        bail!("SQL column {index} contained a non-finite floating-point value");
    }

    if value.fract() != 0.0 {
        bail!("SQL column {index} contained a non-integer floating-point value");
    }

    if !(-9_223_372_036_854_775_808.0..=9_223_372_036_854_775_807.0).contains(&value) {
        bail!("SQL column {index} contained a floating-point value outside the i64 range");
    }

    format!("{value:.0}")
        .parse::<i64>()
        .with_context(|| format!("failed to parse integer from SQL floating-point column {index}"))
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        result.push_str(&format!("{byte:02x}"));
    }
    result
}

fn query_v2_matches(
    connection: &Connection,
    query: &PackageQuery,
    semantics: SearchSemantics,
) -> Result<(Vec<V2SearchRow>, bool)> {
    let (where_clause, params) = build_preindexed_where_clause(query, true, semantics);
    let limit = source_fetch_results(query, semantics);
    let sql = format!(
        "SELECT rowid, id, name, moniker, latest_version, hash \
         FROM packages WHERE {where_clause} LIMIT {}",
        limit + 1
    );
    let mut rows = query_rows(
        connection,
        &sql,
        params.into_iter().map(SqlValue::Text).collect(),
        |row| {
            Ok(V2SearchRow {
                package_rowid: row_i64(row, 0)?,
                id: row_string(row, 1)?,
                name: row_string(row, 2)?,
                moniker: row_opt_string(row, 3)?,
                version: row_string(row, 4)?,
                package_hash: row_hex_string(row, 5)?,
                match_criteria: None,
            })
        },
    )?;
    for row in &mut rows {
        row.match_criteria = infer_preindexed_match_criteria_v2(connection, row, query, semantics)?;
    }
    let truncated = rows.len() > limit;
    rows.truncate(limit);
    Ok((rows, truncated))
}

fn query_v1_matches(
    connection: &Connection,
    query: &PackageQuery,
    semantics: SearchSemantics,
) -> Result<(Vec<V1SearchRow>, bool)> {
    let (where_clause, params) = build_preindexed_where_clause(query, false, semantics);
    let limit = source_fetch_results(query, semantics);
    let params: Vec<SqlValue> = params.into_iter().map(SqlValue::Text).collect();
    const V1_JOINS: &str = "FROM manifest \
         JOIN ids ON manifest.id = ids.rowid \
         JOIN names ON manifest.name = names.rowid \
         LEFT JOIN monikers ON manifest.moniker = monikers.rowid \
         JOIN versions ON manifest.version = versions.rowid \
         JOIN channels ON manifest.channel = channels.rowid";

    // The V1 manifest table has one row per version, so the result limit must apply to
    // distinct packages: limiting manifest rows let a few many-versioned packages crowd
    // out the rest and under-reported truncation.
    let mut package_rowids = query_rows(
        connection,
        &format!(
            "SELECT DISTINCT manifest.id {V1_JOINS} WHERE {where_clause} LIMIT {}",
            limit + 1
        ),
        params.clone(),
        |row| row_i64(row, 0),
    )?;
    let truncated = package_rowids.len() > limit;
    package_rowids.truncate(limit);
    if package_rowids.is_empty() {
        return Ok((Vec::new(), truncated));
    }

    let package_list = package_rowids.iter().map(i64::to_string).collect::<Vec<_>>().join(", ");
    let sql = format!(
        "SELECT manifest.rowid, manifest.id, versions.version, channels.channel, ids.id, names.name, monikers.moniker \
         {V1_JOINS} \
         WHERE ({where_clause}) AND manifest.id IN ({package_list})"
    );
    let rows = query_rows(connection, &sql, params, |row| {
        Ok(V1SearchRow {
            manifest_rowid: row_i64(row, 0)?,
            package_rowid: row_i64(row, 1)?,
            version: row_string(row, 2)?,
            channel: row_string(row, 3)?,
            id: row_string(row, 4)?,
            name: row_string(row, 5)?,
            moniker: row_opt_string(row, 6)?,
            match_criteria: None,
        })
    })?;
    let mut rows = group_v1_rows(rows);
    for row in &mut rows {
        row.match_criteria = infer_preindexed_match_criteria_v1(connection, row, query, semantics)?;
    }
    Ok((rows, truncated))
}

fn group_v1_rows(rows: Vec<V1SearchRow>) -> Vec<V1SearchRow> {
    let mut grouped = BTreeMap::<i64, V1SearchRow>::new();

    for row in rows {
        match grouped.get(&row.package_rowid) {
            Some(existing)
                if compare_version_and_channel(&existing.version, &existing.channel, &row.version, &row.channel)
                    != Ordering::Less => {}
            _ => {
                grouped.insert(row.package_rowid, row);
            }
        }
    }

    grouped.into_values().collect()
}

fn query_v1_versions(connection: &Connection, package_rowid: i64) -> Result<Vec<V1VersionRow>> {
    let has_hash = table_has_column(connection, "manifest", "hash")?;
    let hash_sql = if has_hash { "manifest.hash" } else { "NULL" };
    let sql = format!(
        "SELECT versions.version, channels.channel, manifest.pathpart, {hash_sql} \
         FROM manifest \
         JOIN versions ON manifest.version = versions.rowid \
         JOIN channels ON manifest.channel = channels.rowid \
         WHERE manifest.id = ?1"
    );
    query_rows(connection, &sql, vec![SqlValue::Integer(package_rowid)], |row| {
        Ok(V1VersionRow {
            version: row_string(row, 0)?,
            channel: row_string(row, 1)?,
            pathpart_id: row_i64(row, 2)?,
            manifest_hash: row_opt_hex_string(row, 3)?,
        })
    })
}

fn resolve_v1_relative_path(connection: &Connection, pathpart_id: i64) -> Result<String> {
    let mut parts = Vec::new();
    let mut current = Some(pathpart_id);
    // The index is source data: a parent chain that loops back must not spin forever.
    let mut visited = HashSet::new();

    while let Some(id) = current {
        if !visited.insert(id) {
            bail!("pathpart {pathpart_id} has a parent cycle at pathpart {id}");
        }
        let (parent, pathpart) = query_optional_value(
            connection,
            "SELECT parent, pathpart FROM pathparts WHERE rowid = ?1",
            vec![SqlValue::Integer(id)],
            |row| {
                Ok((
                    row_opt_string(row, 0)?
                        .and_then(|value| value.parse::<i64>().ok())
                        .filter(|value| *value != 0),
                    row_string(row, 1)?,
                ))
            },
        )?
        .ok_or_else(|| anyhow!("failed to resolve pathpart {id}"))?;
        parts.push(pathpart);
        current = parent;
    }

    parts.reverse();
    Ok(parts.join("/"))
}

fn package_version_data_relative_path(package_id: &str, package_hash: &str) -> String {
    format!(
        "packages/{}/{}/versionData.mszyml",
        package_id,
        package_hash[..package_hash.len().min(8)].to_ascii_lowercase()
    )
}

fn can_fallback_to_v1(error: &anyhow::Error) -> bool {
    let message = format!("{error:#}").to_ascii_lowercase();
    message.contains("no such table") && message.contains("packages")
}

fn table_has_column(connection: &Connection, table: &str, column: &str) -> Result<bool> {
    for value in query_rows(connection, &format!("PRAGMA table_info({table})"), Vec::new(), |row| {
        row_string(row, 1)
    })? {
        if value.eq_ignore_ascii_case(column) {
            return Ok(true);
        }
    }

    Ok(false)
}

fn build_preindexed_where_clause(query: &PackageQuery, v2: bool, semantics: SearchSemantics) -> (String, Vec<String>) {
    let rowid_column = if v2 { "packages.rowid" } else { "manifest.rowid" };
    let id_column = if v2 { "id" } else { "ids.id" };
    let name_column = if v2 { "name" } else { "names.name" };
    let moniker_column = if v2 { "moniker" } else { "monikers.moniker" };
    let exact_match = query.exact || semantics == SearchSemantics::Single;
    let mut params = Vec::new();
    // Like WinGet's SearchRequest, the query and every filter must all match (AND); each
    // filter uses the request's match type (substring for a many-search unless --exact).
    let mut conditions = Vec::new();

    if let Some(value) = &query.id {
        conditions.push(single_field_condition(id_column, value, exact_match, &mut params));
    }
    if let Some(value) = &query.name {
        conditions.push(single_field_condition(name_column, value, exact_match, &mut params));
    }
    if let Some(value) = &query.moniker {
        conditions.push(single_field_condition(moniker_column, value, exact_match, &mut params));
    }
    if let Some(value) = &query.tag {
        conditions.push(mapped_field_condition(
            v2,
            "tag",
            value,
            rowid_column,
            exact_match,
            &mut params,
        ));
    }
    if let Some(value) = &query.command {
        conditions.push(mapped_field_condition(
            v2,
            "command",
            value,
            rowid_column,
            exact_match,
            &mut params,
        ));
    }
    if let Some(value) = &query.query {
        conditions.push(preindexed_query_condition(
            value,
            v2,
            exact_match,
            semantics,
            [id_column, name_column, moniker_column, rowid_column],
            &mut params,
        ));
    }

    if conditions.is_empty() {
        ("1 = 1".to_owned(), params)
    } else {
        (conditions.join(" AND "), params)
    }
}

fn preindexed_query_condition(
    value: &str,
    v2: bool,
    exact_match: bool,
    semantics: SearchSemantics,
    [id_column, name_column, moniker_column, rowid_column]: [&str; 4],
    params: &mut Vec<String>,
) -> String {
    let mut conditions = vec![
        single_field_condition(id_column, value, exact_match, params),
        single_field_condition(name_column, value, exact_match, params),
        single_field_condition(moniker_column, value, exact_match, params),
    ];
    if !exact_match && semantics == SearchSemantics::Many {
        conditions.push(mapped_field_condition(v2, "tag", value, rowid_column, false, params));
        conditions.push(mapped_field_condition(
            v2,
            "command",
            value,
            rowid_column,
            false,
            params,
        ));
    }
    format!("({})", conditions.join(" OR "))
}

fn single_field_condition(column: &str, value: &str, exact: bool, params: &mut Vec<String>) -> String {
    params.push(match_parameter(value, exact));
    format!("{column} LIKE ?{} ESCAPE '\\'", params.len())
}

fn mapped_field_condition(
    v2: bool,
    value_name: &str,
    value: &str,
    rowid_column: &str,
    exact: bool,
    params: &mut Vec<String>,
) -> String {
    let (table_name, map_table_name, map_value_column, map_owner_column) = if v2 {
        (
            format!("{value_name}s2"),
            format!("{value_name}s2_map"),
            value_name.to_owned(),
            "package".to_owned(),
        )
    } else {
        (
            format!("{value_name}s"),
            format!("{value_name}s_map"),
            value_name.to_owned(),
            "manifest".to_owned(),
        )
    };
    params.push(match_parameter(value, exact));
    let parameter = params.len();
    // Use a non-correlated `rowid IN (...)` subquery rather than a correlated
    // `EXISTS (... WHERE map.owner = packages.rowid ...)`. The correlated form
    // re-scans the (un-indexed) map table once per candidate package row, which
    // is quadratic: on the real winget index it takes ~19s under SQLite and
    // effectively hangs under the Turso engine. The `IN` form evaluates the
    // owner-id set a single time, collapsing the search back to milliseconds.
    format!(
        "{rowid_column} IN (SELECT {map_table_name}.{map_owner_column} \
         FROM {map_table_name} JOIN {table_name} ON \
         {map_table_name}.{value_name} = {table_name}.rowid \
         WHERE {table_name}.{map_value_column} LIKE ?{parameter} ESCAPE '\\')"
    )
}

/// Builds the LIKE pattern for user input. `%` and `_` in the input are escaped with `\`
/// (every LIKE using this pattern declares `ESCAPE '\'`), so they match literally instead
/// of acting as wildcards; only the substring `%...%` wrapper is a wildcard.
fn match_parameter(value: &str, exact: bool) -> String {
    let escaped = escape_like_pattern(value);
    if exact { escaped } else { format!("%{escaped}%") }
}

fn escape_like_pattern(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(character, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

fn build_rest_search_body(
    query: &PackageQuery,
    info: &RestInformation,
    semantics: SearchSemantics,
) -> Result<JsonValue> {
    let mut root = serde_json::Map::new();
    root.insert(
        "MaximumResults".to_owned(),
        JsonValue::from(source_fetch_results(query, semantics) as u64),
    );
    // WinGet's GetSearchRequestForSingle uses CaseInsensitive unless --exact is given; in
    // the REST contract `Exact` is case-sensitive. Many-search uses Substring.
    let match_type = if query.exact {
        "Exact"
    } else if semantics == SearchSemantics::Single {
        "CaseInsensitive"
    } else {
        "Substring"
    };

    if let Some(value) = &query.query {
        if semantics == SearchSemantics::Single {
            // The REST contract evaluates `(Query || Inclusions...) && Filters...`, so the
            // alternative identity fields must be Inclusions (ORed). As Filters they would be
            // ANDed and only match a package whose id, name and moniker are all equal.
            // An inclusion on a field the source lists as unsupported is dropped (WinGet's V1_1
            // GetValidatedSearchRequest); it would otherwise be rejected or misread by the server.
            let inclusions = ["PackageIdentifier", "PackageName", "Moniker"]
                .into_iter()
                .filter(|field| !rest_field_listed(&info.unsupported_package_match_fields, field))
                .map(|field| rest_filter(field, value, match_type))
                .collect::<Vec<_>>();
            root.insert("Inclusions".to_owned(), JsonValue::Array(inclusions));
        } else {
            root.insert(
                "Query".to_owned(),
                serde_json::json!({
                    "KeyWord": value,
                    "MatchType": match_type,
                }),
            );
        }
    }

    // Every filter uses the request's match type, like WinGet's SearchSourceApplyFilters
    // (a many-search tag or command filter is a substring match unless --exact is given).
    let tag_match_type = match_type;
    let mut filters = Vec::new();
    if let Some(value) = &query.id {
        filters.push(rest_filter("PackageIdentifier", value, match_type));
    }
    if let Some(value) = &query.name {
        filters.push(rest_filter("PackageName", value, match_type));
    }
    if let Some(value) = &query.moniker {
        filters.push(rest_filter("Moniker", value, match_type));
    }
    if let Some(value) = &query.tag {
        filters.push(rest_filter("Tag", value, tag_match_type));
    }
    if let Some(value) = &query.command {
        filters.push(rest_filter("Command", value, tag_match_type));
    }
    validate_rest_search_filters(&filters, info)?;
    append_required_rest_filters(&mut filters, info);

    if !filters.is_empty() {
        root.insert("Filters".to_owned(), JsonValue::Array(filters));
    }

    Ok(JsonValue::Object(root))
}

/// WinGet's RestInterface marks a search truncated only when the server returned more than
/// `MaximumResults` matches or a `ContinuationToken` says more are available; exactly
/// `MaximumResults` matches with no token is the complete result.
fn rest_search_truncated(continuation_token: Option<&str>, result_count: usize, max_results: usize) -> bool {
    result_count > max_results || continuation_token.is_some_and(|token| !token.trim().is_empty())
}

fn rest_field_listed(fields: &[String], field: &str) -> bool {
    fields
        .iter()
        .any(|candidate| candidate.trim().eq_ignore_ascii_case(field))
}

fn rest_filter_field(filter: &JsonValue) -> &str {
    filter
        .get("PackageMatchField")
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
}

/// WinGet's V1_1 GetValidatedSearchRequest for Filters: every required package match field
/// other than Market (which is filled in) must be filtered on, and a filter on a field the
/// source lists as unsupported fails the search instead of being sent and ignored, which
/// would return packages the filter should have excluded.
fn validate_rest_search_filters(filters: &[JsonValue], info: &RestInformation) -> Result<()> {
    for field in &info.required_package_match_fields {
        let field = field.trim();
        if field.eq_ignore_ascii_case("Market") {
            continue;
        }
        if !filters
            .iter()
            .any(|filter| rest_filter_field(filter).eq_ignore_ascii_case(field))
        {
            bail!("the REST source requires the package match field '{field}', which this search does not provide");
        }
    }
    if let Some(filter) = filters
        .iter()
        .find(|filter| rest_field_listed(&info.unsupported_package_match_fields, rest_filter_field(filter)))
    {
        bail!(
            "the REST source does not support the package match field '{}'",
            rest_filter_field(filter)
        );
    }
    Ok(())
}

/// True when a request had inclusions but every one was dropped as unsupported and there is
/// no `Query`: WinGet returns no results without contacting the server.
fn rest_search_body_has_no_criteria(body: &JsonValue) -> bool {
    body.get("Query").is_none()
        && body
            .get("Inclusions")
            .and_then(JsonValue::as_array)
            .is_some_and(Vec::is_empty)
}

/// WinGet's V1_1 GetSearchResult: an empty search response that lists required or
/// unsupported package match fields means the server rejected the request shape, which is
/// an error rather than "no packages found".
fn ensure_rest_search_request_supported(response: &JsonValue) -> Result<()> {
    let required = json_string_list(response, "RequiredPackageMatchFields");
    let unsupported = json_string_list(response, "UnsupportedPackageMatchFields");
    if required.is_empty() && unsupported.is_empty() {
        return Ok(());
    }
    bail!(
        "the REST source does not support this search (required package match fields: [{}]; unsupported package match fields: [{}])",
        required.join(", "),
        unsupported.join(", ")
    )
}

fn append_required_rest_filters(filters: &mut Vec<JsonValue>, info: &RestInformation) {
    if info
        .required_package_match_fields
        .iter()
        .any(|field| field.eq_ignore_ascii_case("Market"))
    {
        filters.push(rest_filter("Market", &default_market(), "Exact"));
    }
}

/// Reads a REST response body, or `None` for the responses WinGet treats as an empty
/// result: 204 No Content (HttpClientHelper), and 404 with a JSON body that carries both
/// `code` and `message` (RestInterface_1_0 CustomRestCallResponseHandler). Any other
/// non-success status stays an error.
fn read_rest_response_body(response: Response, what: &str) -> Result<Option<Vec<u8>>> {
    let status = response.status();
    if status == StatusCode::NO_CONTENT {
        return Ok(None);
    }

    if status == StatusCode::NOT_FOUND {
        let is_json = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.trim_start().to_ascii_lowercase().starts_with("application/json"));
        if is_json {
            let body = response
                .bytes()
                .with_context(|| format!("failed to read {what} response"))?;
            if serde_json::from_slice::<JsonValue>(&body)
                .ok()
                .and_then(|json| json.as_object().cloned())
                .is_some_and(|object| object.contains_key("code") && object.contains_key("message"))
            {
                return Ok(None);
            }
        }
        bail!("{what} request returned an error: HTTP status {status}");
    }

    let response = response
        .error_for_status()
        .with_context(|| format!("{what} request returned an error"))?;
    Ok(Some(
        response
            .bytes()
            .with_context(|| format!("failed to read {what} response"))?
            .to_vec(),
    ))
}

/// `<arg>/packageManifests/<id>` with the id percent-encoded as one path segment, the
/// way C# `Uri.EscapeDataString` (and WinGet's `append_path(.., true)`) encode it: a `#`,
/// `?`, `/` or `%` in an id must not change which resource is requested.
fn rest_package_manifest_url(arg: &str, package_id: &str) -> String {
    let mut encoded = String::with_capacity(package_id.len());
    for byte in package_id.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("{}/packageManifests/{encoded}", arg.trim_end_matches('/'))
}

fn build_rest_manifest_query_params(
    version: &str,
    channel: &str,
    info: &RestInformation,
) -> Vec<(&'static str, String)> {
    let mut params = Vec::new();
    if !version.trim().is_empty()
        && !is_unknown_version(version)
        && !info
            .unsupported_query_parameters
            .iter()
            .any(|value| value.eq_ignore_ascii_case("Version"))
    {
        params.push(("Version", version.to_owned()));
    }
    if !channel.trim().is_empty()
        && !info
            .unsupported_query_parameters
            .iter()
            .any(|value| value.eq_ignore_ascii_case("Channel"))
    {
        params.push(("Channel", channel.to_owned()));
    }
    if info
        .required_query_parameters
        .iter()
        .any(|value| value.eq_ignore_ascii_case("Market"))
        && !info
            .unsupported_query_parameters
            .iter()
            .any(|value| value.eq_ignore_ascii_case("Market"))
    {
        params.push(("Market", default_market()));
    }
    params
}

fn rest_filter(field: &str, value: &str, match_type: &str) -> JsonValue {
    serde_json::json!({
        "PackageMatchField": field,
        "RequestMatch": {
            "KeyWord": value,
            "MatchType": match_type,
        }
    })
}

fn max_results(query: &PackageQuery) -> usize {
    query.count.unwrap_or(DEFAULT_MAX_RESULTS).max(1)
}

fn source_fetch_results(query: &PackageQuery, semantics: SearchSemantics) -> usize {
    match semantics {
        SearchSemantics::Many => max_results(query).max(DEFAULT_MAX_RESULTS),
        SearchSemantics::Single => max_results(query),
    }
}

fn infer_preindexed_match_criteria_v2(
    connection: &Connection,
    row: &V2SearchRow,
    query: &PackageQuery,
    semantics: SearchSemantics,
) -> Result<Option<String>> {
    infer_match_criteria(
        &row.id,
        &row.name,
        row.moniker.as_deref(),
        query,
        semantics,
        |value| {
            find_mapped_value_v2(
                connection,
                "tags2",
                "tags2_map",
                "tag",
                row.package_rowid,
                value,
                query.exact,
            )
        },
        |value| {
            find_mapped_value_v2(
                connection,
                "commands2",
                "commands2_map",
                "command",
                row.package_rowid,
                value,
                query.exact,
            )
        },
    )
}

fn infer_preindexed_match_criteria_v1(
    connection: &Connection,
    row: &V1SearchRow,
    query: &PackageQuery,
    semantics: SearchSemantics,
) -> Result<Option<String>> {
    infer_match_criteria(
        &row.id,
        &row.name,
        row.moniker.as_deref(),
        query,
        semantics,
        |value| {
            find_mapped_value_v1(
                connection,
                "tags",
                "tags_map",
                "tag",
                row.manifest_rowid,
                value,
                query.exact,
            )
        },
        |value| {
            find_mapped_value_v1(
                connection,
                "commands",
                "commands_map",
                "command",
                row.manifest_rowid,
                value,
                query.exact,
            )
        },
    )
}

fn infer_match_criteria<FTag, FCommand>(
    id: &str,
    name: &str,
    moniker: Option<&str>,
    query: &PackageQuery,
    semantics: SearchSemantics,
    find_tag: FTag,
    find_command: FCommand,
) -> Result<Option<String>>
where
    FTag: FnOnce(&str) -> Result<Option<String>>,
    FCommand: FnOnce(&str) -> Result<Option<String>>,
{
    if let Some(value) = &query.tag {
        return Ok(Some(format_match_criteria("Tag", value)));
    }
    if let Some(value) = &query.command {
        return Ok(Some(format_match_criteria("Command", value)));
    }
    if let Some(value) = &query.moniker {
        return Ok(Some(format_match_criteria("Moniker", moniker.unwrap_or(value))));
    }
    if semantics == SearchSemantics::Single {
        return Ok(None);
    }
    if let Some(value) = &query.query {
        if matches_text(id, value, query.exact) || matches_text(name, value, query.exact) {
            return Ok(None);
        }
        if let Some(moniker_value) = moniker.filter(|candidate| matches_text(candidate, value, query.exact)) {
            return Ok(Some(format_match_criteria("Moniker", moniker_value)));
        }
        if let Some(tag) = find_tag(value)? {
            return Ok(Some(format_match_criteria("Tag", &tag)));
        }
        if let Some(command) = find_command(value)? {
            return Ok(Some(format_match_criteria("Command", &command)));
        }
    }
    Ok(None)
}

fn find_mapped_value_v2(
    connection: &Connection,
    table_name: &str,
    map_table_name: &str,
    value_name: &str,
    package_rowid: i64,
    query: &str,
    exact: bool,
) -> Result<Option<String>> {
    let sql = format!(
        "SELECT {table_name}.{value_name} FROM {map_table_name} \
         JOIN {table_name} ON {map_table_name}.{value_name} = {table_name}.rowid \
         WHERE {map_table_name}.package = ?1 AND {table_name}.{value_name} LIKE ?2 ESCAPE '\\'"
    );
    let values = query_rows(
        connection,
        &sql,
        vec![
            SqlValue::Integer(package_rowid),
            SqlValue::Text(match_parameter(query, exact)),
        ],
        |row| row_string(row, 0),
    )?;
    Ok(select_best_text_match(values, query, exact))
}

fn find_mapped_value_v1(
    connection: &Connection,
    table_name: &str,
    map_table_name: &str,
    value_name: &str,
    manifest_rowid: i64,
    query: &str,
    exact: bool,
) -> Result<Option<String>> {
    let sql = format!(
        "SELECT {table_name}.{value_name} FROM {map_table_name} \
         JOIN {table_name} ON {map_table_name}.{value_name} = {table_name}.rowid \
         WHERE {map_table_name}.manifest = ?1 AND {table_name}.{value_name} LIKE ?2 ESCAPE '\\'"
    );
    let values = query_rows(
        connection,
        &sql,
        vec![
            SqlValue::Integer(manifest_rowid),
            SqlValue::Text(match_parameter(query, exact)),
        ],
        |row| row_string(row, 0),
    )?;
    Ok(select_best_text_match(values, query, exact))
}

fn rest_match_criteria(item: &JsonValue, query: &PackageQuery, semantics: SearchSemantics) -> Option<String> {
    if let Some(value) = &query.tag {
        return Some(format_match_criteria("Tag", value));
    }
    if let Some(value) = &query.command {
        return Some(format_match_criteria("Command", value));
    }
    if let Some(value) = &query.moniker {
        return Some(format_match_criteria("Moniker", value));
    }
    if semantics == SearchSemantics::Single {
        return None;
    }
    let value = query.query.as_deref()?;
    if json_string(item, "PackageIdentifier")
        .as_deref()
        .is_some_and(|candidate| matches_text(candidate, value, query.exact))
        || json_string(item, "PackageName")
            .as_deref()
            .is_some_and(|candidate| matches_text(candidate, value, query.exact))
    {
        return None;
    }
    json_string(item, "Moniker")
        .filter(|candidate| matches_text(candidate, value, query.exact))
        .map(|candidate| format_match_criteria("Moniker", &candidate))
}

fn format_match_criteria(field: &str, value: &str) -> String {
    format!("{field}: {value}")
}

fn matches_text(candidate: &str, query: &str, exact: bool) -> bool {
    if exact {
        candidate.eq_ignore_ascii_case(query)
    } else {
        candidate.to_ascii_lowercase().contains(&query.to_ascii_lowercase())
    }
}

fn search_match_sort_score(candidate: &SearchMatch, query: &PackageQuery) -> usize {
    let mut score = 0;

    if let Some(value) = &query.query {
        score = score.max(score_text_match(&candidate.name, value, query.exact, 140, 50, 30));
        score = score.max(score_text_match(&candidate.id, value, query.exact, 135, 45, 25));
        if let Some(moniker) = candidate.moniker.as_deref() {
            score = score.max(score_text_match(moniker, value, query.exact, 130, 55, 35));
        }
    }

    if let Some(value) = &query.id {
        score = score.max(score_text_match(&candidate.id, value, query.exact, 220, 200, 180));
    }
    if let Some(value) = &query.name {
        score = score.max(score_text_match(&candidate.name, value, query.exact, 210, 190, 170));
    }
    if let Some(value) = &query.moniker
        && let Some(moniker) = candidate.moniker.as_deref()
    {
        score = score.max(score_text_match(moniker, value, query.exact, 205, 185, 165));
    }
    if let Some(value) = &query.tag
        && let Some(("Tag", matched_value)) = candidate.match_criteria.as_deref().and_then(parse_match_criteria)
    {
        score = score.max(score_text_match(matched_value, value, query.exact, 160, 150, 140));
    }
    if let Some(value) = &query.command
        && let Some(("Command", matched_value)) = candidate.match_criteria.as_deref().and_then(parse_match_criteria)
    {
        score = score.max(score_text_match(matched_value, value, query.exact, 155, 145, 135));
    }

    if candidate.source_kind.is_preindexed() {
        score += 5;
    }
    if search_match_has_unknown_version(candidate) {
        score = score.saturating_sub(10);
    }

    score
}

fn search_match_has_unknown_version(candidate: &SearchMatch) -> bool {
    candidate
        .version
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case("Unknown"))
}

/// Builds the YAML manifest emitted next to the installer by `winget download`.
///
/// `documents` is the merged singleton JSON the source provided; we narrow the
/// `Installers` array down to just the resolved installer so the file describes
/// exactly the binary that was written, mirroring native winget behavior. The
/// typed `manifest` overrides identity fields (id, version, name, channel) on
/// the JSON because callers like `manifest_for_match` correct those after the
/// initial YAML parse.
fn build_download_manifest_yaml(manifest: &Manifest, documents: &JsonValue, installer: &Installer) -> Result<String> {
    let mut document = match documents {
        JsonValue::Object(map) => map.clone(),
        _ => serde_json::Map::new(),
    };

    document.insert("PackageIdentifier".to_owned(), JsonValue::String(manifest.id.clone()));
    document.insert("PackageVersion".to_owned(), JsonValue::String(manifest.version.clone()));
    document.insert("PackageName".to_owned(), JsonValue::String(manifest.name.clone()));
    if !manifest.channel.is_empty() {
        document.insert("Channel".to_owned(), JsonValue::String(manifest.channel.clone()));
    } else {
        document.remove("Channel");
    }

    // Replace the multi-installer array with the single resolved installer so
    // the emitted manifest describes the file the user actually downloaded. Like
    // WinGet's YamlWriter, keep every field of that installer's entry (switches,
    // nested installers, dependencies, return codes, ...); the typed values below
    // only fill in what the entry inherits from the root.
    let mut single_installer = document
        .get("Installers")
        .and_then(JsonValue::as_array)
        .and_then(|entries| {
            entries
                .iter()
                .filter_map(JsonValue::as_object)
                .find(|entry| download_manifest_entry_matches(entry, &document, installer))
        })
        .cloned()
        .unwrap_or_default();
    if let Some(arch) = installer.architecture.as_ref() {
        single_installer.insert("Architecture".to_owned(), JsonValue::String(arch.clone()));
    }
    if let Some(installer_type) = installer.installer_type.as_ref() {
        single_installer.insert("InstallerType".to_owned(), JsonValue::String(installer_type.clone()));
    }
    if let Some(url) = installer.url.as_ref() {
        single_installer.insert("InstallerUrl".to_owned(), JsonValue::String(url.clone()));
    }
    if let Some(sha) = installer.sha256.as_ref() {
        single_installer.insert("InstallerSha256".to_owned(), JsonValue::String(sha.clone()));
    }
    if let Some(scope) = installer.scope.as_ref() {
        single_installer.insert("Scope".to_owned(), JsonValue::String(scope.clone()));
    }
    if let Some(locale) = installer.locale.as_ref() {
        single_installer.insert("InstallerLocale".to_owned(), JsonValue::String(locale.clone()));
    }
    if let Some(product_code) = installer.product_code.as_ref() {
        single_installer.insert("ProductCode".to_owned(), JsonValue::String(product_code.clone()));
    }
    if let Some(store_product_id) = installer.msstore_product_identifier.as_ref() {
        single_installer.insert(
            "MSStoreProductIdentifier".to_owned(),
            JsonValue::String(store_product_id.clone()),
        );
    }
    if let Some(release_date) = installer.release_date.as_ref() {
        single_installer.insert("ReleaseDate".to_owned(), JsonValue::String(release_date.clone()));
    }

    document.insert(
        "Installers".to_owned(),
        JsonValue::Array(vec![JsonValue::Object(single_installer)]),
    );
    document.insert("ManifestType".to_owned(), JsonValue::String("merged".to_owned()));

    let value = JsonValue::Object(document);
    serde_yaml::to_string(&value).context("failed to serialize manifest YAML")
}

/// True when a manifest `Installers` entry (with root-level fallbacks) is the selected installer.
fn download_manifest_entry_matches(
    entry: &JsonMap<String, JsonValue>,
    root: &JsonMap<String, JsonValue>,
    installer: &Installer,
) -> bool {
    let field = |key: &str| {
        entry
            .get(key)
            .or_else(|| root.get(key))
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let same = |key: &str, expected: Option<&String>| match (field(key), expected.map(|value| value.trim())) {
        (Some(actual), Some(expected)) => actual.eq_ignore_ascii_case(expected),
        (None, None) => true,
        (None, Some(expected)) => expected.is_empty(),
        (Some(_), None) => false,
    };
    same("InstallerUrl", installer.url.as_ref())
        && same("Architecture", installer.architecture.as_ref())
        && same("InstallerType", installer.installer_type.as_ref())
        && same("Scope", installer.scope.as_ref())
        && same("InstallerLocale", installer.locale.as_ref())
}

/// Computes the file name `winget download` uses for the YAML manifest
/// emitted next to the installer:
/// `{PackageName}_{Version?}_{Scope?}_{Architecture}_{InstallerType}_{Locale?}.yaml`.
/// Mirrors `GetInstallerDownloadOnlyFileName` in winget-cli's DownloadFlow.
fn derive_download_manifest_filename(manifest: &Manifest, installer: &Installer) -> String {
    let mut filename = derive_download_filename_stem(manifest, installer);
    filename.push_str(".yaml");
    filename
}

fn derive_download_filename_stem(manifest: &Manifest, installer: &Installer) -> String {
    let mut stem = sanitize_filename_component(&manifest.name);
    if !manifest.version.is_empty() && !manifest.version.eq_ignore_ascii_case("Unknown") {
        stem.push('_');
        stem.push_str(&sanitize_filename_component(&manifest.version));
    }
    if let Some(scope) = installer.scope.as_deref() {
        stem.push('_');
        stem.push_str(&sanitize_filename_component(&capitalize_first(scope)));
    }
    let architecture = installer.architecture.as_deref().unwrap_or("neutral");
    stem.push('_');
    stem.push_str(&sanitize_filename_component(&format_architecture(architecture)));

    let installer_type = installer.installer_type.as_deref().unwrap_or("");
    if !installer_type.is_empty() {
        stem.push('_');
        stem.push_str(&sanitize_filename_component(&installer_type.to_ascii_lowercase()));
    }
    if let Some(locale) = installer.locale.as_deref().filter(|value| !value.is_empty()) {
        stem.push('_');
        stem.push_str(&sanitize_filename_component(locale));
    }

    stem
}

fn capitalize_first(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => {
            let mut out = first.to_ascii_uppercase().to_string();
            out.push_str(&chars.as_str().to_ascii_lowercase());
            out
        }
        None => String::new(),
    }
}

fn format_architecture(value: &str) -> String {
    match value.to_ascii_lowercase().as_str() {
        "x64" => "X64".to_owned(),
        "x86" => "X86".to_owned(),
        "arm" => "Arm".to_owned(),
        "arm64" => "Arm64".to_owned(),
        "neutral" => "Neutral".to_owned(),
        other => capitalize_first(other),
    }
}

fn sanitize_filename_component(value: &str) -> String {
    value
        .chars()
        .map(|ch| match ch {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            ch if ch.is_control() => '_',
            ch => ch,
        })
        .collect()
}

/// Resolves `--manifest` to the files to load: the file itself, or every `*.yaml`/`*.yml` file
/// in a directory, since a WinGet multi-file manifest (version, defaultLocale, installer and
/// locale files) is passed as its directory.
fn resolve_manifest_paths(manifest_path: &Path) -> Result<Vec<PathBuf>> {
    if manifest_path.is_file() {
        return Ok(vec![manifest_path.to_path_buf()]);
    }

    if !manifest_path.is_dir() {
        bail!("Manifest path not found: {}", manifest_path.display());
    }

    let mut candidates = fs::read_dir(manifest_path)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| {
            path.extension()
                .and_then(|value| value.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml"))
        })
        .collect::<Vec<_>>();
    candidates.sort();

    if candidates.is_empty() {
        bail!("No manifest file found under: {}", manifest_path.display());
    }
    Ok(candidates)
}

fn score_text_match(
    candidate: &str,
    query: &str,
    exact: bool,
    exact_score: usize,
    prefix_score: usize,
    substring_score: usize,
) -> usize {
    if candidate.eq_ignore_ascii_case(query) {
        return exact_score;
    }
    if exact {
        return 0;
    }

    let candidate_lower = candidate.to_ascii_lowercase();
    let query_lower = query.to_ascii_lowercase();
    if candidate_lower.starts_with(&query_lower) {
        prefix_score
    } else if candidate_lower.contains(&query_lower) {
        substring_score
    } else {
        0
    }
}

fn select_best_text_match<I>(values: I, query: &str, exact: bool) -> Option<String>
where
    I: IntoIterator<Item = String>,
{
    values
        .into_iter()
        .filter_map(|candidate| {
            let score = score_text_match(&candidate, query, exact, 3, 2, 1);
            (score > 0).then_some((score, candidate))
        })
        .max_by(|(left_score, left_value), (right_score, right_value)| {
            left_score
                .cmp(right_score)
                .then_with(|| right_value.len().cmp(&left_value.len()))
                .then_with(|| right_value.to_ascii_lowercase().cmp(&left_value.to_ascii_lowercase()))
        })
        .map(|(_, candidate)| candidate)
}

fn parse_match_criteria(criteria: &str) -> Option<(&str, &str)> {
    let (field, value) = criteria.split_once(": ")?;
    Some((field, value))
}

fn parse_rest_versions(item: &JsonValue) -> Result<Vec<VersionKey>> {
    let versions = item
        .get("Versions")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| anyhow!("REST search result missing Versions"))?;
    let mut result = Vec::new();
    for version in versions {
        let value = json_string(version, "PackageVersion")
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("REST version entry missing PackageVersion"))?;
        let channel = json_string(version, "Channel").unwrap_or_default();
        result.push(VersionKey {
            version: value,
            channel,
        });
    }
    Ok(result)
}

fn parse_rest_version_identities(item: &JsonValue) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut package_family_names = Vec::new();
    let mut product_codes = Vec::new();
    let mut upgrade_codes = Vec::new();

    if let Some(versions) = item.get("Versions").and_then(JsonValue::as_array) {
        for version in versions {
            for pfn in json_string_list(version, "PackageFamilyNames") {
                if !package_family_names
                    .iter()
                    .any(|existing: &String| existing.eq_ignore_ascii_case(&pfn))
                {
                    package_family_names.push(pfn);
                }
            }
            for code in json_string_list(version, "ProductCodes") {
                if !product_codes
                    .iter()
                    .any(|existing: &String| existing.eq_ignore_ascii_case(&code))
                {
                    product_codes.push(code);
                }
            }
            for code in json_string_list(version, "UpgradeCodes") {
                if !upgrade_codes
                    .iter()
                    .any(|existing: &String| existing.eq_ignore_ascii_case(&code))
                {
                    upgrade_codes.push(code);
                }
            }
        }
    }

    (package_family_names, product_codes, upgrade_codes)
}

fn parse_yaml_manifest_bundle(bytes: &[u8]) -> Result<(Manifest, JsonValue)> {
    parse_yaml_manifest_bundle_parts(&[bytes])
}

/// Parses the YAML documents of one or more manifest files (a multi-file manifest directory)
/// into one manifest. Root fields merge version, then defaultLocale, then installer documents;
/// non-default `locale` documents stay in the structured output but never override the
/// default-locale root fields.
fn parse_yaml_manifest_bundle_parts<B: AsRef<[u8]>>(parts: &[B]) -> Result<(Manifest, JsonValue)> {
    let mut mappings = Vec::new();
    let mut documents = Vec::new();
    for bytes in parts {
        // A UTF-8 BOM would make serde_yaml split the stream into a spurious extra document.
        let bytes = strip_utf8_bom(bytes.as_ref());
        let raw_versions = raw_package_versions(bytes);
        let raw_documents = serde_yaml::Deserializer::from_slice(bytes);
        for ((index, document), raw_document) in serde_yaml::Deserializer::from_slice(bytes)
            .enumerate()
            .zip(raw_documents)
        {
            let mut value = YamlValue::deserialize(document).context("failed to deserialize YAML document")?;
            // WinGet reads every scalar as text: re-read the document so numbers keep their source
            // text (`Tags: [1.10]`, `MinimumVersion: 14.30`) in both the model and the structured
            // document (`download` manifests, `show -o json|yaml`), like the C# reader.
            let model_value = match serde::de::DeserializeSeed::deserialize(RawScalarSeed(&value), raw_document) {
                Ok(model_value) => model_value,
                Err(_) => {
                    // `YamlValue` resolves plain scalars by YAML type, so `PackageVersion: 1.10`
                    // would become the float 1.1; at least restore the version text.
                    if let (Some(Some(raw_version)), Some(mapping)) = (raw_versions.get(index), value.as_mapping_mut())
                    {
                        let key = YamlValue::from("PackageVersion");
                        if mapping.contains_key(&key) {
                            mapping.insert(key, YamlValue::String(raw_version.clone()));
                        }
                    }
                    value
                }
            };
            // An empty document (a stray `---`) is not a manifest part; keeping it as `null` would make
            // the structured document look like a multi-file manifest and drop the real content.
            if model_value.is_null() {
                continue;
            }
            documents.push(serde_json::to_value(&model_value).context("failed to convert YAML manifest document")?);
            if let YamlValue::Mapping(mapping) = model_value {
                mappings.push(mapping);
            }
        }
    }

    let mut ordered = mappings
        .iter()
        .filter_map(|mapping| yaml_manifest_merge_rank(mapping).map(|rank| (rank, mapping)))
        .collect::<Vec<_>>();
    ordered.sort_by_key(|(rank, _)| *rank);
    let mut merged = YamlMapping::new();
    for (_, mapping) in ordered {
        merge_yaml_mapping(&mut merged, mapping);
    }

    let id = yaml_string_from_root(&merged, "PackageIdentifier")
        .ok_or_else(|| anyhow!("manifest missing PackageIdentifier"))?;
    let version =
        yaml_string_from_root(&merged, "PackageVersion").ok_or_else(|| anyhow!("manifest missing PackageVersion"))?;
    let name = yaml_localized_string(&merged, "PackageName").ok_or_else(|| anyhow!("manifest missing PackageName"))?;

    let installers = parse_yaml_installers(&merged);
    let homebrew = yaml_homebrew_metadata(&merged)?;
    validate_homebrew_bottle_installers(homebrew.as_ref(), &installers)?;
    let top_level_require_explicit = yaml_scalar_bool(&merged, "RequireExplicitUpgrade");
    let any_installer_require_explicit = installers.iter().any(|i| i.require_explicit_upgrade);

    Ok((
        Manifest {
            id,
            name,
            version,
            channel: yaml_string_from_root(&merged, "Channel").unwrap_or_default(),
            publisher: yaml_localized_string(&merged, "Publisher"),
            // WinGet `show`: an empty Description falls back to ShortDescription.
            description: yaml_localized_string(&merged, "Description")
                .filter(|value| !value.is_empty())
                .or_else(|| yaml_localized_string(&merged, "ShortDescription")),
            moniker: yaml_string_from_root(&merged, "Moniker"),
            package_url: yaml_localized_string(&merged, "PackageUrl"),
            publisher_url: yaml_localized_string(&merged, "PublisherUrl"),
            publisher_support_url: yaml_localized_string(&merged, "PublisherSupportUrl"),
            license: yaml_localized_string(&merged, "License"),
            license_url: yaml_localized_string(&merged, "LicenseUrl"),
            privacy_url: yaml_localized_string(&merged, "PrivacyUrl"),
            author: yaml_localized_string(&merged, "Author"),
            copyright: yaml_localized_string(&merged, "Copyright"),
            copyright_url: yaml_localized_string(&merged, "CopyrightUrl"),
            release_notes: yaml_localized_string(&merged, "ReleaseNotes"),
            release_notes_url: yaml_localized_string(&merged, "ReleaseNotesUrl"),
            tags: yaml_string_list(&merged, "Tags"),
            agreements: yaml_agreement_list(&merged),
            package_dependencies: package_dependency_ids(&yaml_dependencies(&merged)),
            documentation: yaml_documentation_list(&merged),
            icons: yaml_icon_list(&merged),
            installers,
            homebrew,
            require_explicit_upgrade: top_level_require_explicit || any_installer_require_explicit,
        },
        collapse_structured_document(&JsonValue::Array(documents)),
    ))
}

/// Merge order of a manifest document into the root manifest: version, then defaultLocale, then
/// installer, then anything else (singleton/merged). `None` for a non-default `locale` document.
fn yaml_manifest_merge_rank(mapping: &YamlMapping) -> Option<u8> {
    let manifest_type = mapping
        .get(YamlValue::from("ManifestType"))
        .and_then(YamlValue::as_str)
        .unwrap_or_default();
    if manifest_type.eq_ignore_ascii_case("locale") {
        None
    } else if manifest_type.eq_ignore_ascii_case("version") {
        Some(0)
    } else if manifest_type.eq_ignore_ascii_case("defaultLocale") {
        Some(1)
    } else if manifest_type.eq_ignore_ascii_case("installer") {
        Some(2)
    } else {
        Some(3)
    }
}

fn yaml_homebrew_metadata(root: &YamlMapping) -> Result<Option<HomebrewFormulaMetadata>> {
    let Some(pinget) = root.get(YamlValue::from("Pinget")) else {
        return Ok(None);
    };
    let Some(pinget) = pinget.as_mapping() else {
        bail!("Pinget manifest extension must be a mapping");
    };
    let Some(homebrew) = pinget.get(YamlValue::from("Homebrew")) else {
        return Ok(None);
    };
    let Some(homebrew) = homebrew.as_mapping() else {
        bail!("Pinget.Homebrew manifest extension must be a mapping");
    };

    let required = |mapping: &YamlMapping, key: &str| -> Result<String> {
        let value = yaml_string(mapping, key)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| anyhow!("Pinget.Homebrew.{key} is required"))?;
        Ok(value)
    };
    let integer = |mapping: &YamlMapping, key: &str| -> Result<u32> {
        required(mapping, key)?
            .parse::<u32>()
            .with_context(|| format!("Pinget.Homebrew.{key} must be an unsigned integer"))
    };
    let schema_version = integer(homebrew, "SchemaVersion")?;
    if schema_version != 1 {
        bail!("unsupported Pinget.Homebrew.SchemaVersion {schema_version}");
    }

    let formula = required(homebrew, "Formula")?;
    let tap = required(homebrew, "Tap")?;
    let upstream_version = required(homebrew, "UpstreamVersion")?;
    let tap_parts = tap.split('/').collect::<Vec<_>>();
    if tap_parts.len() != 2 || tap_parts.iter().any(|part| part.trim().is_empty()) {
        bail!("Pinget.Homebrew.Tap must be a fully qualified tap such as homebrew/core");
    }
    let expected_package_id = homebrew_package_identifier(&tap, &formula)?;
    if yaml_string(root, "PackageIdentifier").as_deref() != Some(expected_package_id.as_str()) {
        bail!("PackageIdentifier must equal Homebrew-derived identifier '{expected_package_id}'");
    }
    let revision = integer(homebrew, "Revision")?;
    let expected_package_version = if revision == 0 {
        upstream_version.clone()
    } else {
        format!("{upstream_version}_{revision}")
    };
    let version_scheme = integer(homebrew, "VersionScheme")?;
    if version_scheme > 5 {
        bail!("unsupported Homebrew version scheme {version_scheme}");
    }
    let keg_only = match homebrew.get(YamlValue::from("KegOnly")) {
        Some(YamlValue::Bool(value)) => *value,
        Some(YamlValue::String(value)) if value.eq_ignore_ascii_case("true") => true,
        Some(YamlValue::String(value)) if value.eq_ignore_ascii_case("false") => false,
        _ => bail!("Pinget.Homebrew.KegOnly must be true or false"),
    };

    let bottle_values = homebrew
        .get(YamlValue::from("Bottles"))
        .and_then(YamlValue::as_sequence)
        .ok_or_else(|| anyhow!("Pinget.Homebrew.Bottles must be a sequence"))?;
    if bottle_values.is_empty() {
        bail!("Pinget.Homebrew.Bottles must contain at least one target");
    }
    let mut bottles = Vec::with_capacity(bottle_values.len());
    for (index, value) in bottle_values.iter().enumerate() {
        let bottle = value
            .as_mapping()
            .ok_or_else(|| anyhow!("Pinget.Homebrew.Bottles[{index}] must be a mapping"))?;
        let bottle_required = |key: &str| -> Result<String> {
            yaml_string(bottle, key)
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| anyhow!("Pinget.Homebrew.Bottles[{index}].{key} is required"))
        };
        let url = bottle_required("Url")?;
        let sha256 = bottle_required("Sha256")?.to_ascii_lowercase();
        if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!("Pinget.Homebrew.Bottles[{index}].Sha256 must be a 64-digit SHA-256");
        }
        let target_os = bottle_required("TargetOS")?;
        if !matches!(target_os.as_str(), "macOS" | "Linux") {
            bail!("unsupported Homebrew bottle target OS '{target_os}'");
        }
        let architecture = bottle_required("Architecture")?;
        if !matches!(architecture.as_str(), "x64" | "arm64") {
            bail!("unsupported Homebrew bottle architecture '{architecture}'");
        }
        let bottle_tag = bottle_required("BottleTag")?;
        let Some((tag_target_os, tag_architecture)) = map_homebrew_bottle_tag(&bottle_tag) else {
            bail!("unsupported Homebrew bottle tag '{bottle_tag}'");
        };
        if target_os != tag_target_os || architecture != tag_architecture {
            bail!(
                "Homebrew bottle tag '{bottle_tag}' maps to {tag_target_os}/{tag_architecture}, not {target_os}/{architecture}"
            );
        }
        let rebuild = bottle_required("Rebuild")?
            .parse::<u32>()
            .with_context(|| format!("Pinget.Homebrew.Bottles[{index}].Rebuild must be an unsigned integer"))?;
        let relocation = bottle_required("Relocation")?;
        let expected_fixed_cellar = HomebrewBottleMetadata::fixed_cellar_for_tag(&bottle_tag);
        if !matches!(relocation.as_str(), "any" | "any_skip_relocation")
            && Some(relocation.as_str()) != expected_fixed_cellar
        {
            bail!("unsupported Homebrew bottle relocation value '{relocation}'");
        }
        let minimum_os_version = yaml_string(bottle, "MinimumOSVersion");
        let maximum_os_version = yaml_string(bottle, "MaximumOSVersion");
        let minimum_glibc = yaml_string(bottle, "MinimumGlibc");
        let loader = yaml_string(bottle, "Loader");
        match target_os.as_str() {
            "macOS" if minimum_glibc.is_some() || loader.is_some() => {
                bail!("Linux ABI fields cannot be used for a macOS bottle target")
            }
            "Linux" if minimum_os_version.is_some() || maximum_os_version.is_some() => {
                bail!("macOS product-version fields cannot be used for a Linux bottle target")
            }
            _ => {}
        }
        bottles.push(HomebrewBottleMetadata {
            url,
            sha256,
            target_os,
            architecture,
            bottle_tag,
            rebuild,
            relocation,
            minimum_os_version,
            maximum_os_version,
            minimum_glibc,
            loader,
        });
    }
    let rebuilt_version = format!("{expected_package_version}.bottle.{}", bottles[0].rebuild);
    let package_version = yaml_string(root, "PackageVersion");
    if package_version.as_deref() != Some(expected_package_version.as_str())
        && (package_version.as_deref() != Some(rebuilt_version.as_str())
            || bottles.iter().any(|bottle| bottle.rebuild != bottles[0].rebuild))
    {
        bail!(
            "PackageVersion must equal Homebrew stable pkg_version '{expected_package_version}' or its matching .bottle.Rebuild version"
        );
    }

    Ok(Some(HomebrewFormulaMetadata {
        schema_version,
        formula,
        tap,
        upstream_version,
        revision,
        version_scheme,
        aliases: yaml_homebrew_string_list(homebrew, "Aliases")?,
        old_names: yaml_homebrew_string_list(homebrew, "OldNames")?,
        keg_only,
        bottles,
    }))
}

fn map_homebrew_bottle_tag(tag: &str) -> Option<(&'static str, &'static str)> {
    const MACOS_RELEASES: &[&str] = &[
        "tahoe",
        "sequoia",
        "sonoma",
        "ventura",
        "monterey",
        "big_sur",
        "catalina",
        "mojave",
        "high_sierra",
        "sierra",
        "el_capitan",
        "yosemite",
    ];

    if let Some(release) = tag.strip_prefix("arm64_")
        && MACOS_RELEASES.contains(&release)
    {
        return Some(("macOS", "arm64"));
    }
    if MACOS_RELEASES.contains(&tag) {
        return Some(("macOS", "x64"));
    }
    match tag {
        "x86_64_linux" => Some(("Linux", "x64")),
        "aarch64_linux" => Some(("Linux", "arm64")),
        _ => None,
    }
}

fn yaml_homebrew_string_list(root: &YamlMapping, key: &str) -> Result<Vec<String>> {
    let Some(value) = root.get(YamlValue::from(key)) else {
        return Ok(Vec::new());
    };
    let items = value
        .as_sequence()
        .ok_or_else(|| anyhow!("Pinget.Homebrew.{key} must be a sequence of strings"))?;
    items
        .iter()
        .enumerate()
        .map(|(index, item)| match item {
            YamlValue::String(value) if !value.trim().is_empty() => Ok(value.clone()),
            _ => bail!("Pinget.Homebrew.{key}[{index}] must be a non-empty string"),
        })
        .collect()
}

fn validate_homebrew_bottle_installers(
    metadata: Option<&HomebrewFormulaMetadata>,
    installers: &[Installer],
) -> Result<()> {
    let homebrew_installers = installers
        .iter()
        .filter(|installer| {
            installer
                .installer_type
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case("homebrew-bottle"))
        })
        .collect::<Vec<_>>();
    let Some(metadata) = metadata else {
        if !homebrew_installers.is_empty() {
            bail!("InstallerType homebrew-bottle requires Pinget.Homebrew metadata");
        }
        return Ok(());
    };
    if homebrew_installers.len() != installers.len() {
        bail!("all installers in a Pinget.Homebrew manifest must use InstallerType homebrew-bottle");
    }

    for bottle in &metadata.bottles {
        let matches = homebrew_installers
            .iter()
            .filter(|installer| {
                installer.url.as_deref() == Some(bottle.url.as_str())
                    && installer
                        .sha256
                        .as_deref()
                        .is_some_and(|sha256| sha256.eq_ignore_ascii_case(&bottle.sha256))
            })
            .collect::<Vec<_>>();
        let [installer] = matches.as_slice() else {
            bail!(
                "Pinget.Homebrew bottle '{}' must match exactly one homebrew-bottle installer by URL and SHA-256",
                bottle.bottle_tag
            );
        };
        if installer.architecture.as_deref() != Some(bottle.architecture.as_str())
            || !installer.platforms.iter().any(|platform| platform == &bottle.target_os)
        {
            bail!(
                "Pinget.Homebrew bottle '{}' target must match its installer Platform and Architecture",
                bottle.bottle_tag
            );
        }
    }
    if metadata.bottles.len() != homebrew_installers.len() {
        bail!("each homebrew-bottle installer must have exactly one Pinget.Homebrew.Bottles entry");
    }
    Ok(())
}

fn parse_yaml_manifest(bytes: &[u8]) -> Result<Manifest> {
    parse_yaml_manifest_bundle(bytes).map(|(manifest, _)| manifest)
}

fn parse_rest_manifest(bytes: &[u8], package_id: &str, version: &str, channel: &str) -> Result<(Manifest, JsonValue)> {
    let root = serde_json::from_slice::<JsonValue>(bytes).context("failed to deserialize REST manifest JSON")?;
    let data = root
        .get("Data")
        .ok_or_else(|| anyhow!("REST manifest response missing Data"))?;
    let versions = data
        .get("Versions")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| anyhow!("REST manifest response missing Versions"))?;
    // WinGet trims PackageVersion from a REST manifest before matching it against the
    // requested version, so `"1.2.3 "` is version 1.2.3.
    let selected = versions
        .iter()
        .find(|item| {
            json_string(item, "PackageVersion")
                .as_deref()
                .is_some_and(|pv| pv.trim().eq_ignore_ascii_case(version.trim()))
                && json_string(item, "Channel")
                    .unwrap_or_default()
                    .eq_ignore_ascii_case(channel)
        })
        .or_else(|| {
            if !version.trim().is_empty() && !is_unknown_version(version) {
                return None;
            }
            versions
                .iter()
                .filter(|item| {
                    channel.is_empty()
                        || json_string(item, "Channel")
                            .unwrap_or_default()
                            .eq_ignore_ascii_case(channel)
                })
                .max_by(|left, right| {
                    let left_version = json_string(left, "PackageVersion").unwrap_or_default();
                    let left_channel = json_string(left, "Channel").unwrap_or_default();
                    let right_version = json_string(right, "PackageVersion").unwrap_or_default();
                    let right_channel = json_string(right, "Channel").unwrap_or_default();
                    compare_version_and_channel(&left_version, &left_channel, &right_version, &right_channel)
                })
        })
        .ok_or_else(|| anyhow!("REST manifest response did not contain a version payload for version '{version}'"))?;
    let resolved_version = json_string(selected, "PackageVersion")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| version.to_owned());
    let resolved_channel = json_string(selected, "Channel").unwrap_or_else(|| channel.to_owned());

    let default_locale = selected
        .get("DefaultLocale")
        .ok_or_else(|| anyhow!("REST manifest response missing DefaultLocale"))?;
    let package_default_locale = data.get("DefaultLocale");
    let name = json_string(default_locale, "PackageName")
        .ok_or_else(|| anyhow!("REST manifest response missing PackageName"))?;
    let installer_switch_defaults = json_installer_switches(selected);
    let top_platforms = json_string_list(selected, "Platform");
    let top_minimum_os_version = json_string(selected, "MinimumOSVersion");
    let top_installer_type = json_string(selected, "InstallerType");
    let top_nested_installer_type = json_string(selected, "NestedInstallerType");
    let top_nested_installer_files = json_nested_installer_files(selected);
    let top_msstore_product_identifier = json_string(selected, "MSStoreProductIdentifier");
    let top_installer_success_codes = json_return_code_list(selected, "InstallerSuccessCodes");
    let top_expected_return_codes = json_expected_return_codes(selected);
    let top_dependencies = json_dependencies(selected);

    let installers = selected
        .get("Installers")
        .and_then(JsonValue::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    // Installer-level values win; the version-level object supplies defaults.
                    let inherited = |key: &str| if item.get(key).is_some() { item } else { selected };
                    let dependencies = match json_dependencies(item) {
                        dependencies if dependencies.is_empty() => top_dependencies.clone(),
                        dependencies => dependencies,
                    };
                    (
                        item,
                        inherited("Markets"),
                        inherited("UnsupportedOSArchitectures"),
                        dependencies,
                    )
                })
                .map(|(item, markets_source, unsupported_source, dependencies)| Installer {
                    platforms: {
                        let platforms = json_string_list(item, "Platform");
                        if platforms.is_empty() {
                            top_platforms.clone()
                        } else {
                            platforms
                        }
                    },
                    minimum_os_version: json_string(item, "MinimumOSVersion")
                        .or_else(|| top_minimum_os_version.clone()),
                    architecture: json_string(item, "Architecture"),
                    installer_type: json_string(item, "InstallerType").or_else(|| top_installer_type.clone()),
                    nested_installer_type: json_string(item, "NestedInstallerType")
                        .or_else(|| top_nested_installer_type.clone()),
                    nested_installer_files: {
                        let files = json_nested_installer_files(item);
                        if files.is_empty() {
                            top_nested_installer_files.clone()
                        } else {
                            files
                        }
                    },
                    url: json_string(item, "InstallerUrl"),
                    sha256: json_string(item, "InstallerSha256"),
                    product_code: json_string(item, "ProductCode"),
                    msstore_product_identifier: json_string(item, "MSStoreProductIdentifier")
                        .or_else(|| top_msstore_product_identifier.clone()),
                    locale: json_string(item, "InstallerLocale"),
                    scope: json_string(item, "Scope"),
                    release_date: json_string(item, "ReleaseDate"),
                    package_family_name: json_string(item, "PackageFamilyName"),
                    upgrade_code: json_string(item, "UpgradeCode"),
                    switches: json_installer_switches(item).with_fallback(&installer_switch_defaults),
                    commands: json_string_list(item, "Commands"),
                    package_dependencies: package_dependency_ids(&dependencies),
                    require_explicit_upgrade: json_bool(item, "RequireExplicitUpgrade"),
                    installer_success_codes: if item.get("InstallerSuccessCodes").is_some() {
                        json_return_code_list(item, "InstallerSuccessCodes")
                    } else {
                        top_installer_success_codes.clone()
                    },
                    expected_return_codes: if item.get("ExpectedReturnCodes").is_some() {
                        json_expected_return_codes(item)
                    } else {
                        top_expected_return_codes.clone()
                    },
                    download_command_prohibited: if item.get("DownloadCommandProhibited").is_some() {
                        json_bool(item, "DownloadCommandProhibited")
                    } else {
                        json_bool(selected, "DownloadCommandProhibited")
                    },
                    allowed_markets: json_markets(markets_source, "AllowedMarkets"),
                    excluded_markets: json_markets(markets_source, "ExcludedMarkets"),
                    unsupported_os_architectures: json_string_list(unsupported_source, "UnsupportedOSArchitectures"),
                    upgrade_behavior: json_string(item, "UpgradeBehavior")
                        .or_else(|| json_string(selected, "UpgradeBehavior")),
                    dependencies,
                    apps_and_features_entries: match json_apps_and_features_entries(item) {
                        entries if entries.is_empty() => json_apps_and_features_entries(selected),
                        entries => entries,
                    },
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let top_level_require_explicit = json_bool(selected, "RequireExplicitUpgrade");
    let any_installer_require_explicit = installers.iter().any(|i| i.require_explicit_upgrade);
    let mut icons = json_icon_list(default_locale);
    if icons.is_empty() {
        icons = package_default_locale.map(json_icon_list).unwrap_or_default();
    }

    let manifest = Manifest {
        id: package_id.to_owned(),
        name,
        version: resolved_version.clone(),
        channel: resolved_channel.clone(),
        publisher: json_string(default_locale, "Publisher"),
        description: json_string(default_locale, "Description")
            .filter(|value| !value.is_empty())
            .or_else(|| json_string(default_locale, "ShortDescription")),
        moniker: json_string(default_locale, "Moniker"),
        package_url: json_string(default_locale, "PackageUrl"),
        publisher_url: json_string(default_locale, "PublisherUrl"),
        publisher_support_url: json_string(default_locale, "PublisherSupportUrl"),
        license: json_string(default_locale, "License"),
        license_url: json_string(default_locale, "LicenseUrl"),
        privacy_url: json_string(default_locale, "PrivacyUrl"),
        author: json_string(default_locale, "Author"),
        copyright: json_string(default_locale, "Copyright"),
        copyright_url: json_string(default_locale, "CopyrightUrl"),
        release_notes: json_string(default_locale, "ReleaseNotes"),
        release_notes_url: json_string(default_locale, "ReleaseNotesUrl"),
        tags: json_string_list(default_locale, "Tags"),
        agreements: json_agreement_list(default_locale),
        package_dependencies: json_package_dependencies(selected),
        documentation: json_documentation_list(default_locale),
        icons,
        installers,
        homebrew: None,
        require_explicit_upgrade: top_level_require_explicit || any_installer_require_explicit,
    };

    Ok((
        manifest,
        build_rest_manifest_documents(
            data,
            selected,
            default_locale,
            package_id,
            &resolved_version,
            &resolved_channel,
        ),
    ))
}

fn collapse_structured_document(document: &JsonValue) -> JsonValue {
    match document {
        JsonValue::Array(documents) if documents.len() == 1 && is_merged_manifest_document(&documents[0]) => {
            merge_manifest_documents(&split_merged_manifest_document(&documents[0]))
        }
        // A lone singleton document is already the whole manifest; only multi-file parts
        // (version/defaultLocale/installer) need merging.
        JsonValue::Array(documents) if documents.len() == 1 && !is_multi_file_manifest_part(&documents[0]) => {
            documents[0].clone()
        }
        JsonValue::Array(documents) => merge_manifest_documents(documents),
        JsonValue::Object(_) if is_merged_manifest_document(document) => {
            merge_manifest_documents(&split_merged_manifest_document(document))
        }
        _ => document.clone(),
    }
}

fn collapse_structured_documents(documents: &[JsonValue]) -> Vec<JsonValue> {
    documents.iter().map(collapse_structured_document).collect()
}

fn add_icon_fields_to_structured_document(mut document: JsonValue, manifest: &Manifest) -> JsonValue {
    let Some(root) = document.as_object_mut() else {
        return document;
    };

    root.insert(
        "IconUrl".to_owned(),
        manifest
            .icon_url()
            .map(|url| JsonValue::String(url.to_owned()))
            .unwrap_or(JsonValue::Null),
    );
    root.insert(
        "Icon".to_owned(),
        manifest.icon().map(icon_to_json_value).unwrap_or(JsonValue::Null),
    );
    root.entry("Icons".to_owned())
        .or_insert_with(|| serde_json::to_value(&manifest.icons).expect("package icon serialization cannot fail"));

    document
}

fn icon_to_json_value(icon: &PackageIcon) -> JsonValue {
    serde_json::to_value(icon).expect("package icon serialization cannot fail")
}

fn merge_manifest_documents(documents: &[JsonValue]) -> JsonValue {
    let version = documents.iter().find(|document| {
        document
            .get("ManifestType")
            .and_then(JsonValue::as_str)
            .is_some_and(|manifest_type| manifest_type.eq_ignore_ascii_case("version"))
    });
    let default_locale = documents.iter().find(|document| {
        document
            .get("ManifestType")
            .and_then(JsonValue::as_str)
            .is_some_and(|manifest_type| manifest_type.eq_ignore_ascii_case("defaultLocale"))
    });
    let installer = documents.iter().find(|document| {
        document
            .get("ManifestType")
            .and_then(JsonValue::as_str)
            .is_some_and(|manifest_type| manifest_type.eq_ignore_ascii_case("installer"))
    });

    let mut singleton = JsonMap::new();
    copy_manifest_keys(&mut singleton, version, &["PackageIdentifier", "PackageVersion"]);
    copy_all_manifest_keys_except(&mut singleton, default_locale, &["ManifestType", "ManifestVersion"]);
    copy_all_manifest_keys_except(&mut singleton, installer, &["ManifestType", "ManifestVersion"]);

    if !singleton.contains_key("PackageLocale")
        && let Some(package_locale) = default_locale
            .and_then(|document| json_string(document, "PackageLocale"))
            .or_else(|| version.and_then(|document| json_string(document, "DefaultLocale")))
    {
        singleton.insert("PackageLocale".to_owned(), JsonValue::String(package_locale));
    }

    singleton.insert("ManifestType".to_owned(), JsonValue::String("singleton".to_owned()));
    singleton.insert(
        "ManifestVersion".to_owned(),
        JsonValue::String(
            installer
                .and_then(|document| json_string(document, "ManifestVersion"))
                .or_else(|| default_locale.and_then(|document| json_string(document, "ManifestVersion")))
                .or_else(|| version.and_then(|document| json_string(document, "ManifestVersion")))
                .unwrap_or_else(|| "1.10.0".to_owned()),
        ),
    );
    singleton.remove("DefaultLocale");

    JsonValue::Object(singleton)
}

fn is_multi_file_manifest_part(document: &JsonValue) -> bool {
    document
        .get("ManifestType")
        .and_then(JsonValue::as_str)
        .is_some_and(|manifest_type| {
            ["version", "defaultLocale", "installer", "locale"]
                .iter()
                .any(|part| manifest_type.eq_ignore_ascii_case(part))
        })
}

fn is_merged_manifest_document(document: &JsonValue) -> bool {
    document
        .get("ManifestType")
        .and_then(JsonValue::as_str)
        .is_some_and(|manifest_type| manifest_type.eq_ignore_ascii_case("merged"))
}

fn split_merged_manifest_document(merged: &JsonValue) -> Vec<JsonValue> {
    let package_identifier = json_string(merged, "PackageIdentifier").unwrap_or_default();
    let package_version = json_string(merged, "PackageVersion").unwrap_or_default();
    let package_locale = json_string(merged, "PackageLocale").unwrap_or_else(|| "en-US".to_owned());
    let manifest_version = json_string(merged, "ManifestVersion").unwrap_or_else(|| "1.10.0".to_owned());

    let version_document = serde_json::json!({
        "PackageIdentifier": package_identifier,
        "PackageVersion": package_version,
        "DefaultLocale": package_locale,
        "ManifestType": "version",
        "ManifestVersion": manifest_version,
    });

    let mut default_locale_document = project_manifest_document(
        merged,
        &[
            "PackageIdentifier",
            "PackageVersion",
            "PackageLocale",
            "Publisher",
            "PublisherUrl",
            "PublisherSupportUrl",
            "PrivacyUrl",
            "Author",
            "PackageName",
            "PackageUrl",
            "License",
            "LicenseUrl",
            "Copyright",
            "CopyrightUrl",
            "ShortDescription",
            "Description",
            "Moniker",
            "Tags",
            "Agreements",
            "ReleaseNotes",
            "ReleaseNotesUrl",
            "PurchaseUrl",
            "InstallationNotes",
            "Documentations",
            "Icons",
            // A merged manifest carries its non-default locales here; keep them in the round trip.
            "Localization",
        ],
    );
    default_locale_document.insert(
        "PackageIdentifier".to_owned(),
        JsonValue::String(json_string(merged, "PackageIdentifier").unwrap_or_default()),
    );
    default_locale_document.insert(
        "PackageVersion".to_owned(),
        JsonValue::String(json_string(merged, "PackageVersion").unwrap_or_default()),
    );
    default_locale_document.insert(
        "PackageLocale".to_owned(),
        JsonValue::String(json_string(merged, "PackageLocale").unwrap_or_else(|| "en-US".to_owned())),
    );
    default_locale_document.insert("ManifestType".to_owned(), JsonValue::String("defaultLocale".to_owned()));
    default_locale_document.insert(
        "ManifestVersion".to_owned(),
        JsonValue::String(json_string(merged, "ManifestVersion").unwrap_or_else(|| "1.10.0".to_owned())),
    );

    let mut installer_document = project_manifest_document(
        merged,
        &[
            "PackageIdentifier",
            "PackageVersion",
            "Channel",
            "InstallerLocale",
            "Platform",
            "MinimumOSVersion",
            "InstallerType",
            "NestedInstallerType",
            "NestedInstallerFiles",
            "Scope",
            "InstallModes",
            "InstallerSwitches",
            "InstallerSuccessCodes",
            "ExpectedReturnCodes",
            "UpgradeBehavior",
            "Commands",
            "Protocols",
            "FileExtensions",
            "Dependencies",
            "PackageFamilyName",
            "ProductCode",
            "MSStoreProductIdentifier",
            "Capabilities",
            "RestrictedCapabilities",
            "Markets",
            "InstallerAbortsTerminal",
            "ReleaseDate",
            "InstallLocationRequired",
            "RequireExplicitUpgrade",
            "DisplayInstallWarnings",
            "UnsupportedOSArchitectures",
            "UnsupportedArguments",
            "AppsAndFeaturesEntries",
            "ElevationRequirement",
            "InstallationMetadata",
            "DownloadCommandProhibited",
            "RepairBehavior",
            "ArchiveBinariesDependOnPath",
            "Authentication",
            "Installers",
        ],
    );
    installer_document.insert(
        "PackageIdentifier".to_owned(),
        JsonValue::String(json_string(merged, "PackageIdentifier").unwrap_or_default()),
    );
    installer_document.insert(
        "PackageVersion".to_owned(),
        JsonValue::String(json_string(merged, "PackageVersion").unwrap_or_default()),
    );
    installer_document.insert("ManifestType".to_owned(), JsonValue::String("installer".to_owned()));
    installer_document.insert(
        "ManifestVersion".to_owned(),
        JsonValue::String(json_string(merged, "ManifestVersion").unwrap_or_else(|| "1.10.0".to_owned())),
    );

    vec![
        version_document,
        JsonValue::Object(default_locale_document),
        JsonValue::Object(installer_document),
    ]
}

fn project_manifest_document(source: &JsonValue, keys: &[&str]) -> JsonMap<String, JsonValue> {
    let mut result = JsonMap::new();
    if let Some(source) = source.as_object() {
        for key in keys {
            if let Some(value) = source.get(*key) {
                result.insert((*key).to_owned(), value.clone());
            }
        }
    }

    result
}

fn copy_manifest_keys(target: &mut JsonMap<String, JsonValue>, source: Option<&JsonValue>, keys: &[&str]) {
    if let Some(source) = source.and_then(JsonValue::as_object) {
        for key in keys {
            if let Some(value) = source.get(*key) {
                target.insert((*key).to_owned(), value.clone());
            }
        }
    }
}

fn copy_all_manifest_keys_except(
    target: &mut JsonMap<String, JsonValue>,
    source: Option<&JsonValue>,
    excluded_keys: &[&str],
) {
    if let Some(source) = source.and_then(JsonValue::as_object) {
        for (key, value) in source {
            if !excluded_keys.iter().any(|excluded| key.eq_ignore_ascii_case(excluded)) {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

fn build_rest_manifest_documents(
    data: &JsonValue,
    installer_source: &JsonValue,
    default_locale: &JsonValue,
    package_id: &str,
    version: &str,
    channel: &str,
) -> JsonValue {
    let package_identifier = json_string(data, "PackageIdentifier").unwrap_or_else(|| package_id.to_owned());
    let package_locale = json_string(default_locale, "PackageLocale").unwrap_or_else(|| "en-US".to_owned());
    let manifest_version = json_string(installer_source, "ManifestVersion")
        .or_else(|| json_string(default_locale, "ManifestVersion"))
        .or_else(|| json_string(data, "ManifestVersion"))
        .unwrap_or_else(|| "1.10.0".to_owned());

    let mut version_document = JsonMap::new();
    version_document.insert(
        "PackageIdentifier".to_owned(),
        JsonValue::String(package_identifier.clone()),
    );
    version_document.insert("PackageVersion".to_owned(), JsonValue::String(version.to_owned()));
    version_document.insert("DefaultLocale".to_owned(), JsonValue::String(package_locale.clone()));
    version_document.insert("ManifestType".to_owned(), JsonValue::String("version".to_owned()));
    version_document.insert(
        "ManifestVersion".to_owned(),
        JsonValue::String(manifest_version.clone()),
    );

    let mut default_locale_document = default_locale.as_object().cloned().unwrap_or_else(JsonMap::new);
    default_locale_document.insert(
        "PackageIdentifier".to_owned(),
        JsonValue::String(package_identifier.clone()),
    );
    default_locale_document.insert("PackageVersion".to_owned(), JsonValue::String(version.to_owned()));
    default_locale_document.insert("PackageLocale".to_owned(), JsonValue::String(package_locale));
    default_locale_document.insert("ManifestType".to_owned(), JsonValue::String("defaultLocale".to_owned()));
    default_locale_document.insert(
        "ManifestVersion".to_owned(),
        JsonValue::String(manifest_version.clone()),
    );

    let mut installer_document = installer_source.as_object().cloned().unwrap_or_else(JsonMap::new);
    installer_document.remove("DefaultLocale");
    installer_document.remove("Locales");
    installer_document.insert("PackageIdentifier".to_owned(), JsonValue::String(package_identifier));
    installer_document.insert("PackageVersion".to_owned(), JsonValue::String(version.to_owned()));
    if !channel.is_empty() {
        installer_document.insert("Channel".to_owned(), JsonValue::String(channel.to_owned()));
    }
    installer_document.insert("ManifestType".to_owned(), JsonValue::String("installer".to_owned()));
    installer_document.insert("ManifestVersion".to_owned(), JsonValue::String(manifest_version));

    let documents = vec![
        JsonValue::Object(version_document),
        JsonValue::Object(default_locale_document),
        JsonValue::Object(installer_document),
    ];

    merge_manifest_documents(&documents)
}

fn parse_yaml_installers(root: &YamlMapping) -> Vec<Installer> {
    let base = installer_defaults(root);
    let base_switches = yaml_installer_switches(root);
    let root_dependencies = yaml_dependencies(root);
    if let Some(items) = root.get(YamlValue::from("Installers")).and_then(YamlValue::as_sequence) {
        let installers = items
            .iter()
            .filter_map(YamlValue::as_mapping)
            .map(|item| {
                let merged = merge_installer_over_root_defaults(&base, item);
                let switches = yaml_installer_switches(item).with_fallback(&base_switches);
                let mut installer = installer_from_yaml(&merged, switches);
                // WinGet: installer `Dependencies` of any kind override the root ones entirely;
                // only an installer that declares none inherits the root dependencies.
                if installer.dependencies.is_empty() {
                    installer.dependencies = root_dependencies.clone();
                    installer.package_dependencies = package_dependency_ids(&installer.dependencies);
                }
                installer
            })
            .collect::<Vec<_>>();

        if !installers.is_empty() {
            return installers;
        }
    }

    if base.is_empty() {
        Vec::new()
    } else {
        let mut installer = installer_from_yaml(&base, base_switches);
        installer.dependencies = root_dependencies;
        installer.package_dependencies = package_dependency_ids(&installer.dependencies);
        vec![installer]
    }
}

/// Root fields WinGet stashes before populating an installer and only restores when the
/// installer's effective type uses them (see `ManifestYamlPopulator::PopulateManifest`).
const TYPE_GATED_INSTALLER_KEYS: [&str; 5] = [
    "ProductCode",
    "PackageFamilyName",
    "AppsAndFeaturesEntries",
    "NestedInstallerType",
    "NestedInstallerFiles",
];

/// One installer entry over the root installer defaults, the way WinGet populates it: an installer
/// key with an empty (null) value is ignored instead of erasing the root value, and the root
/// `ProductCode`, `PackageFamilyName`, `AppsAndFeaturesEntries` and nested-installer fields only
/// apply to installer types that use them.
fn merge_installer_over_root_defaults(base: &YamlMapping, item: &YamlMapping) -> YamlMapping {
    let mut merged = base.clone();
    for key in TYPE_GATED_INSTALLER_KEYS {
        merged.remove(YamlValue::from(key));
    }
    for (key, value) in item {
        if !value.is_null() {
            merged.insert(key.clone(), value.clone());
        }
    }

    // Only an absent key inherits; an explicit empty list still overrides the root (review A #8).
    let restore = |merged: &mut YamlMapping, key: &str| {
        if !merged.contains_key(YamlValue::from(key))
            && let Some(value) = base.get(YamlValue::from(key))
        {
            merged.insert(YamlValue::from(key), value.clone());
        }
    };

    let base_type = yaml_string(&merged, "InstallerType")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if base_type == "zip" {
        restore(&mut merged, "NestedInstallerFiles");
        restore(&mut merged, "NestedInstallerType");
    }
    let effective_type = if base_type == "zip" {
        yaml_string(&merged, "NestedInstallerType")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
    } else {
        base_type
    };

    if installer_type_writes_arp_entry(&effective_type) {
        restore(&mut merged, "AppsAndFeaturesEntries");
    }
    let entries_use_package_family_name = yaml_apps_and_features_entries(&merged).iter().any(|entry| {
        entry
            .installer_type
            .as_deref()
            .is_some_and(|value| installer_type_uses_package_family_name(&value.trim().to_ascii_lowercase()))
    });
    if installer_type_uses_package_family_name(&effective_type) || entries_use_package_family_name {
        restore(&mut merged, "PackageFamilyName");
    }
    if installer_type_writes_arp_entry(&effective_type) {
        restore(&mut merged, "ProductCode");
    }
    merged
}

/// WinGet `DoesInstallerTypeUseProductCode` / `DoesInstallerTypeWriteAppsAndFeaturesEntry`
/// (lowercase installer type).
fn installer_type_writes_arp_entry(installer_type: &str) -> bool {
    matches!(
        installer_type,
        "exe" | "inno" | "msi" | "nullsoft" | "wix" | "burn" | "portable"
    )
}

/// WinGet `DoesInstallerTypeUsePackageFamilyName` (lowercase installer type; `appx` is msix).
fn installer_type_uses_package_family_name(installer_type: &str) -> bool {
    matches!(installer_type, "msix" | "appx" | "msstore")
}

fn installer_defaults(root: &YamlMapping) -> YamlMapping {
    let keys = [
        "Architecture",
        "InstallerType",
        "NestedInstallerType",
        "NestedInstallerFiles",
        "InstallerUrl",
        "InstallerSha256",
        "ProductCode",
        "MSStoreProductIdentifier",
        "InstallerLocale",
        "Platform",
        "MinimumOSVersion",
        "Scope",
        "ReleaseDate",
        "PackageFamilyName",
        "UpgradeCode",
        "Commands",
        "InstallerSuccessCodes",
        "ExpectedReturnCodes",
        "Markets",
        "UnsupportedOSArchitectures",
        "UpgradeBehavior",
        "DownloadCommandProhibited",
        "AppsAndFeaturesEntries",
    ];
    let mut defaults = YamlMapping::new();
    for key in keys {
        if let Some(value) = root.get(YamlValue::from(key)) {
            defaults.insert(YamlValue::from(key), value.clone());
        }
    }
    defaults
}

fn installer_from_yaml(root: &YamlMapping, switches: InstallerSwitches) -> Installer {
    let dependencies = yaml_dependencies(root);
    Installer {
        architecture: yaml_string(root, "Architecture"),
        installer_type: yaml_string(root, "InstallerType"),
        nested_installer_type: yaml_string(root, "NestedInstallerType"),
        nested_installer_files: yaml_nested_installer_files(root),
        url: yaml_string(root, "InstallerUrl"),
        sha256: yaml_string(root, "InstallerSha256"),
        product_code: yaml_string(root, "ProductCode"),
        msstore_product_identifier: yaml_string(root, "MSStoreProductIdentifier"),
        locale: yaml_string(root, "InstallerLocale"),
        scope: yaml_string(root, "Scope"),
        release_date: yaml_string(root, "ReleaseDate"),
        package_family_name: yaml_string(root, "PackageFamilyName"),
        upgrade_code: yaml_string(root, "UpgradeCode"),
        platforms: yaml_string_list(root, "Platform"),
        minimum_os_version: yaml_string(root, "MinimumOSVersion"),
        switches,
        commands: yaml_string_list(root, "Commands"),
        package_dependencies: package_dependency_ids(&dependencies),
        require_explicit_upgrade: yaml_scalar_bool(root, "RequireExplicitUpgrade"),
        installer_success_codes: yaml_return_code_list(root, "InstallerSuccessCodes"),
        expected_return_codes: yaml_expected_return_codes(root),
        download_command_prohibited: yaml_scalar_bool(root, "DownloadCommandProhibited"),
        allowed_markets: yaml_markets(root, "AllowedMarkets"),
        excluded_markets: yaml_markets(root, "ExcludedMarkets"),
        unsupported_os_architectures: yaml_string_list(root, "UnsupportedOSArchitectures"),
        upgrade_behavior: yaml_string(root, "UpgradeBehavior"),
        dependencies,
        apps_and_features_entries: yaml_apps_and_features_entries(root),
    }
}

fn yaml_markets(root: &YamlMapping, key: &str) -> Vec<String> {
    root.get(YamlValue::from("Markets"))
        .and_then(YamlValue::as_mapping)
        .map(|markets| yaml_string_list(markets, key))
        .unwrap_or_default()
}

fn yaml_dependencies(root: &YamlMapping) -> InstallerDependencies {
    let Some(dependencies) = root
        .get(YamlValue::from("Dependencies"))
        .and_then(YamlValue::as_mapping)
    else {
        return InstallerDependencies::default();
    };
    let mut package_dependencies: Vec<PackageDependency> = Vec::new();
    for item in dependencies
        .get(YamlValue::from("PackageDependencies"))
        .and_then(YamlValue::as_sequence)
        .into_iter()
        .flatten()
        .filter_map(YamlValue::as_mapping)
    {
        let Some(id) = yaml_string(item, "PackageIdentifier").map(|value| value.trim().to_owned()) else {
            continue;
        };
        let minimum_version = yaml_string(item, "MinimumVersion")
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        // WinGet `DependencyList::Add`: a repeated id keeps its first position and the highest minimum.
        if let Some(existing) = package_dependencies
            .iter_mut()
            .find(|existing| existing.package_identifier.eq_ignore_ascii_case(&id))
        {
            if let Some(minimum) = minimum_version
                && existing
                    .minimum_version
                    .as_deref()
                    .is_none_or(|current| compare_version(&minimum, current) == Ordering::Greater)
            {
                existing.minimum_version = Some(minimum);
            }
            continue;
        }
        package_dependencies.push(PackageDependency {
            package_identifier: id,
            minimum_version,
        });
    }
    InstallerDependencies {
        windows_features: yaml_dependency_id_list(dependencies, "WindowsFeatures"),
        windows_libraries: yaml_dependency_id_list(dependencies, "WindowsLibraries"),
        package_dependencies,
        external_dependencies: yaml_dependency_id_list(dependencies, "ExternalDependencies"),
    }
}

/// A `WindowsFeatures`/`WindowsLibraries`/`ExternalDependencies` list as WinGet stores it: ids
/// trimmed, blanks dropped and repeats removed case-insensitively (`DependencyList::Add`).
fn yaml_dependency_id_list(dependencies: &YamlMapping, key: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for id in yaml_string_list(dependencies, key) {
        let id = id.trim();
        if !id.is_empty() && !ids.iter().any(|existing| existing.eq_ignore_ascii_case(id)) {
            ids.push(id.to_owned());
        }
    }
    ids
}

fn yaml_apps_and_features_entries(root: &YamlMapping) -> Vec<AppsAndFeaturesEntry> {
    root.get(YamlValue::from("AppsAndFeaturesEntries"))
        .and_then(YamlValue::as_sequence)
        .map(|items| {
            items
                .iter()
                .filter_map(YamlValue::as_mapping)
                .map(|item| AppsAndFeaturesEntry {
                    display_name: yaml_string(item, "DisplayName"),
                    publisher: yaml_string(item, "Publisher"),
                    display_version: yaml_string(item, "DisplayVersion"),
                    product_code: yaml_string(item, "ProductCode"),
                    upgrade_code: yaml_string(item, "UpgradeCode"),
                    installer_type: yaml_string(item, "InstallerType"),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn json_markets(value: &JsonValue, key: &str) -> Vec<String> {
    value
        .get("Markets")
        .map(|markets| json_string_list(markets, key))
        .unwrap_or_default()
}

fn json_dependencies(value: &JsonValue) -> InstallerDependencies {
    let Some(dependencies) = value.get("Dependencies").filter(|value| value.is_object()) else {
        return InstallerDependencies::default();
    };
    InstallerDependencies {
        windows_features: json_string_list(dependencies, "WindowsFeatures"),
        windows_libraries: json_string_list(dependencies, "WindowsLibraries"),
        package_dependencies: dependencies
            .get("PackageDependencies")
            .and_then(JsonValue::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(PackageDependency {
                            package_identifier: json_string(item, "PackageIdentifier")?,
                            minimum_version: json_string(item, "MinimumVersion")
                                .map(|value| value.trim().to_owned())
                                .filter(|value| !value.is_empty()),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
        external_dependencies: json_string_list(dependencies, "ExternalDependencies"),
    }
}

fn json_apps_and_features_entries(value: &JsonValue) -> Vec<AppsAndFeaturesEntry> {
    value
        .get("AppsAndFeaturesEntries")
        .and_then(JsonValue::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| item.is_object())
                .map(|item| AppsAndFeaturesEntry {
                    display_name: json_string(item, "DisplayName"),
                    publisher: json_string(item, "Publisher"),
                    display_version: json_string(item, "DisplayVersion"),
                    product_code: json_string(item, "ProductCode"),
                    upgrade_code: json_string(item, "UpgradeCode"),
                    installer_type: json_string(item, "InstallerType"),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Ids of the declared package dependencies, in manifest order.
fn package_dependency_ids(dependencies: &InstallerDependencies) -> Vec<String> {
    dependencies
        .package_dependencies
        .iter()
        .map(|dependency| dependency.package_identifier.clone())
        .collect()
}

fn parse_return_code(value: &str) -> Option<i64> {
    let value = value.trim();
    // Manifest scalars are read as text, so a YAML hex integer (`0x8A150001`) arrives as such.
    if let Some(hex) = value.strip_prefix("0x").or_else(|| value.strip_prefix("0X")) {
        return i64::from_str_radix(hex, 16).ok();
    }
    value.parse::<i64>().ok()
}

fn yaml_return_code(value: &YamlValue) -> Option<i64> {
    match value {
        YamlValue::Number(number) => number.as_i64(),
        YamlValue::String(text) => parse_return_code(text),
        YamlValue::Tagged(tagged) => yaml_return_code(&tagged.value),
        _ => None,
    }
}

fn yaml_return_code_list(root: &YamlMapping, key: &str) -> Vec<i64> {
    root.get(YamlValue::from(key))
        .and_then(YamlValue::as_sequence)
        .map(|items| items.iter().filter_map(yaml_return_code).collect())
        .unwrap_or_default()
}

fn yaml_expected_return_codes(root: &YamlMapping) -> Vec<ExpectedReturnCode> {
    root.get(YamlValue::from("ExpectedReturnCodes"))
        .and_then(YamlValue::as_sequence)
        .map(|items| {
            items
                .iter()
                .filter_map(YamlValue::as_mapping)
                .filter_map(|item| {
                    Some(ExpectedReturnCode {
                        installer_return_code: yaml_return_code(item.get(YamlValue::from("InstallerReturnCode"))?)?,
                        return_response: yaml_string(item, "ReturnResponse")?,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn json_return_code(value: &JsonValue) -> Option<i64> {
    match value {
        JsonValue::Number(number) => number.as_i64(),
        JsonValue::String(text) => parse_return_code(text),
        _ => None,
    }
}

fn json_return_code_list(value: &JsonValue, key: &str) -> Vec<i64> {
    value
        .get(key)
        .and_then(JsonValue::as_array)
        .map(|items| items.iter().filter_map(json_return_code).collect())
        .unwrap_or_default()
}

fn json_expected_return_codes(value: &JsonValue) -> Vec<ExpectedReturnCode> {
    value
        .get("ExpectedReturnCodes")
        .and_then(JsonValue::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(ExpectedReturnCode {
                        installer_return_code: json_return_code(item.get("InstallerReturnCode")?)?,
                        return_response: json_string(item, "ReturnResponse")?,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Win32 `ERROR_SUCCESS_REBOOT_REQUIRED`. WinGet maps it to
/// `RebootRequiredToFinish` for MSI/WiX/Burn installers, which counts as a
/// successful install that needs a restart.
const ERROR_SUCCESS_REBOOT_REQUIRED: i64 = 3010;

const INSTALL_REBOOT_REQUIRED_WARNING: &str =
    "The installer reported that a restart is required to finish the installation.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InstallerExitOutcome {
    success: bool,
    reboot_required: bool,
}

fn installer_return_code_matches(code: i64, exit_code: i32) -> bool {
    code == i64::from(exit_code) || code == i64::from(exit_code.cast_unsigned())
}

/// Classifies an installer exit code the way WinGet does: 0 and any
/// `InstallerSuccessCodes` entry are successes; an `ExpectedReturnCodes`
/// entry (or, when the manifest does not list the code, the installer type's
/// default known codes) of `rebootRequiredToFinish` is a success that needs a
/// restart. Everything else is a failure.
fn classify_installer_exit_code(installer: &Installer, installer_type: &str, exit_code: i32) -> InstallerExitOutcome {
    if exit_code == 0
        || installer
            .installer_success_codes
            .iter()
            .any(|code| installer_return_code_matches(*code, exit_code))
    {
        return InstallerExitOutcome {
            success: true,
            reboot_required: false,
        };
    }

    let reboot_required_to_finish = match installer
        .expected_return_codes
        .iter()
        .find(|entry| installer_return_code_matches(entry.installer_return_code, exit_code))
    {
        Some(entry) => entry.return_response.eq_ignore_ascii_case("rebootRequiredToFinish"),
        None => {
            matches!(installer_type, "msi" | "wix" | "burn")
                && installer_return_code_matches(ERROR_SUCCESS_REBOOT_REQUIRED, exit_code)
        }
    };
    InstallerExitOutcome {
        success: reboot_required_to_finish,
        reboot_required: reboot_required_to_finish,
    }
}

/// Builds the result of a finished installer run from its classified exit code. A
/// reboot-required success is surfaced both as `reboot_required` and as a warning.
fn completed_install_result(
    manifest: &Manifest,
    installer: &Installer,
    installer_path: PathBuf,
    installer_type: String,
    exit_code: i32,
    mut warnings: Vec<String>,
) -> InstallResult {
    // A zip's exit code comes from its nested installer, so classify it with the nested type.
    let outcome = classify_installer_exit_code(
        installer,
        &effective_installer_type(installer, &installer_type),
        exit_code,
    );
    if outcome.reboot_required {
        warnings.push(INSTALL_REBOOT_REQUIRED_WARNING.to_owned());
    }

    InstallResult {
        package_id: manifest.id.clone(),
        version: manifest.version.clone(),
        installer_path,
        installer_type,
        exit_code,
        success: outcome.success,
        no_op: false,
        reboot_required: outcome.reboot_required,
        warnings,
    }
}

/// Reads a YAML scalar boolean. Accepts `true`/`false` (any casing) plus
/// the legacy `True`/`False` variants the winget catalog mixes in.
fn yaml_scalar_bool(root: &YamlMapping, key: &str) -> bool {
    let Some(value) = root.get(YamlValue::from(key)) else {
        return false;
    };
    match value {
        YamlValue::Bool(b) => *b,
        YamlValue::String(s) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

fn json_bool(value: &JsonValue, key: &str) -> bool {
    match value.get(key) {
        Some(JsonValue::Bool(b)) => *b,
        Some(JsonValue::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

fn yaml_installer_switches(root: &YamlMapping) -> InstallerSwitches {
    let mapping = root
        .get(YamlValue::from("InstallerSwitches"))
        .or_else(|| root.get(YamlValue::from("Switches")))
        .and_then(YamlValue::as_mapping);
    yaml_installer_switches_from_mapping(mapping)
}

fn yaml_installer_switches_from_mapping(mapping: Option<&YamlMapping>) -> InstallerSwitches {
    let string = |key: &str| mapping.and_then(|mapping| mapping.get(YamlValue::from(key)).and_then(yaml_scalar_string));

    InstallerSwitches {
        silent: string("Silent"),
        silent_with_progress: string("SilentWithProgress"),
        interactive: string("Interactive"),
        custom: string("Custom"),
        log: string("Log"),
        install_location: string("InstallLocation"),
        upgrade: string("Upgrade"),
    }
}

fn yaml_localized_string(root: &YamlMapping, key: &str) -> Option<String> {
    yaml_string(root, key).or_else(|| {
        root.get(YamlValue::from("DefaultLocale"))
            .and_then(YamlValue::as_mapping)
            .and_then(|mapping| yaml_string(mapping, key))
    })
}

fn yaml_string_from_root(root: &YamlMapping, key: &str) -> Option<String> {
    yaml_string(root, key)
}

fn yaml_string(root: &YamlMapping, key: &str) -> Option<String> {
    root.get(YamlValue::from(key)).and_then(yaml_scalar_string)
}

fn yaml_scalar_string(value: &YamlValue) -> Option<String> {
    match value {
        YamlValue::Null => None,
        YamlValue::Bool(value) => Some(value.to_string()),
        YamlValue::Number(value) => Some(value.to_string()),
        YamlValue::String(value) => Some(value.clone()),
        YamlValue::Tagged(tagged) => yaml_scalar_string(&tagged.value),
        YamlValue::Sequence(_) | YamlValue::Mapping(_) => None,
    }
}

fn yaml_string_list(root: &YamlMapping, key: &str) -> Vec<String> {
    root.get(YamlValue::from(key))
        .and_then(YamlValue::as_sequence)
        .map(|items| items.iter().filter_map(yaml_scalar_string).collect())
        .unwrap_or_default()
}

fn yaml_documentation_list(root: &YamlMapping) -> Vec<Documentation> {
    root.get(YamlValue::from("Documentations"))
        .and_then(YamlValue::as_sequence)
        .map(|items| {
            items
                .iter()
                .filter_map(YamlValue::as_mapping)
                .filter_map(|item| {
                    let url = yaml_string(item, "DocumentUrl")?;
                    Some(Documentation {
                        label: yaml_string(item, "DocumentLabel"),
                        url,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn yaml_icon_list(root: &YamlMapping) -> Vec<PackageIcon> {
    root.get(YamlValue::from("Icons"))
        .and_then(YamlValue::as_sequence)
        .map(|items| {
            items
                .iter()
                .filter_map(YamlValue::as_mapping)
                .filter_map(|item| {
                    let icon = PackageIcon {
                        icon_url: yaml_string(item, "IconUrl"),
                        icon_file_type: yaml_string(item, "IconFileType"),
                        icon_resolution: yaml_string(item, "IconResolution"),
                        icon_theme: yaml_string(item, "IconTheme"),
                        icon_sha256: yaml_string(item, "IconSha256"),
                    };
                    (!icon.is_empty()).then_some(icon)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn yaml_agreement_list(root: &YamlMapping) -> Vec<PackageAgreement> {
    root.get(YamlValue::from("Agreements"))
        .and_then(YamlValue::as_sequence)
        .map(|items| {
            items
                .iter()
                .filter_map(YamlValue::as_mapping)
                .map(|item| PackageAgreement {
                    label: yaml_string(item, "AgreementLabel"),
                    text: yaml_string(item, "Agreement"),
                    url: yaml_string(item, "AgreementUrl"),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Package dependencies of the selected installer, falling back to the manifest-level
/// `Dependencies` (WinGet inherits root `Dependencies` into installers that declare none).
/// Blank ids are dropped and duplicates removed case-insensitively, keeping manifest order.
#[cfg(test)]
fn selected_installer_package_dependencies(manifest: &Manifest, installer: &Installer) -> Vec<String> {
    selected_installer_dependencies(manifest, installer)
        .into_iter()
        .map(|dependency| dependency.package_identifier)
        .collect()
}

/// Package dependencies (with `MinimumVersion`) of the selected installer. An installer that
/// declares dependencies of any kind uses only its own; otherwise the root ones apply. A
/// duplicated id keeps its first position and the highest minimum version, like WinGet.
fn selected_installer_dependencies(manifest: &Manifest, installer: &Installer) -> Vec<PackageDependency> {
    let declared = if !installer.dependencies.is_empty() {
        installer.dependencies.package_dependencies.clone()
    } else {
        let ids = if installer.package_dependencies.is_empty() {
            &manifest.package_dependencies
        } else {
            &installer.package_dependencies
        };
        ids.iter()
            .map(|id| PackageDependency {
                package_identifier: id.clone(),
                minimum_version: None,
            })
            .collect()
    };

    let mut result: Vec<PackageDependency> = Vec::new();
    for dependency in declared {
        let id = dependency.package_identifier.trim();
        if id.is_empty() {
            continue;
        }
        if let Some(existing) = result
            .iter_mut()
            .find(|existing| existing.package_identifier.eq_ignore_ascii_case(id))
        {
            if let Some(minimum) = dependency.minimum_version
                && existing
                    .minimum_version
                    .as_deref()
                    .is_none_or(|current| compare_version(&minimum, current) == Ordering::Greater)
            {
                existing.minimum_version = Some(minimum);
            }
            continue;
        }
        result.push(PackageDependency {
            package_identifier: id.to_owned(),
            minimum_version: dependency.minimum_version,
        });
    }
    result
}

/// True when `version` satisfies a dependency's `MinimumVersion`.
fn dependency_version_satisfies(version: &str, minimum_version: &str) -> bool {
    !is_unknown_version(version) && compare_version(version, minimum_version) != Ordering::Less
}

/// WinGet `DependenciesFlowNoMinVersion`: the version that would be installed must satisfy the
/// dependency's `MinimumVersion`.
fn ensure_dependency_minimum_version(
    dependency_id: &str,
    available_version: &str,
    minimum_version: &str,
) -> Result<()> {
    if dependency_version_satisfies(available_version, minimum_version) {
        return Ok(());
    }
    bail!(
        "No suitable version of dependency {dependency_id} was found: {available_version} is older than the required minimum version {minimum_version}"
    )
}

/// WinGet `APPINSTALLER_CLI_ERROR_DOWNLOAD_COMMAND_PROHIBITED`.
fn ensure_installer_download_supported(installer: &Installer) -> Result<()> {
    if installer.download_command_prohibited {
        bail!("Installer is prohibited from being downloaded for later offline installation.");
    }
    Ok(())
}

fn upgrade_behavior_is(installer: &Installer, behavior: &str) -> bool {
    installer
        .upgrade_behavior
        .as_deref()
        .is_some_and(|value| value.trim().eq_ignore_ascii_case(behavior))
}

/// WinGet ExecuteInstallerForType: the previous version is uninstalled first only when the install
/// updates an existing installation and `--uninstall-previous` or `UpgradeBehavior:
/// uninstallPrevious` asks for it; a same-version reinstall keeps the installed package.
fn uninstalls_previous_version(request: &InstallRequest, installer: &Installer, is_update: bool) -> bool {
    is_update && (request.uninstall_previous || upgrade_behavior_is(installer, "uninstallPrevious"))
}

/// The `Upgrade` switch applies only to an update that runs over the existing installation. Once
/// the previous version has been uninstalled the installer runs as a fresh install (WinGet clears
/// `InstallerExecutionUseUpdate`).
fn upgrade_switch_applies(is_update: bool, uninstalls_previous: bool) -> bool {
    is_update && !uninstalls_previous
}

/// Like WinGet's RemoveInstaller, deletes the downloaded installer once it ran successfully so
/// installers do not pile up in the temporary directory. A failed run keeps it for diagnosis.
fn remove_installer_after_success(result: &mut InstallResult) {
    if !result.success || result.installer_path.as_os_str().is_empty() {
        return;
    }
    if let Err(error) = fs::remove_file(&result.installer_path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        result.warnings.push(format!(
            "Could not remove the downloaded installer '{}': {error}",
            result.installer_path.display()
        ));
    }
}

/// True when installing `target_version` over `installed_version` changes the installed version.
fn install_is_update(installed_version: &str, target_version: &str) -> bool {
    compare_version(installed_version, target_version) != Ordering::Equal
}

/// WinGet `APPINSTALLER_CLI_ERROR_INSTALL_UPGRADE_NOT_SUPPORTED`: `UpgradeBehavior: deny` blocks
/// updating an existing installation with this installer.
fn ensure_upgrade_allowed(installer: &Installer, is_update: bool) -> Result<()> {
    if is_update && upgrade_behavior_is(installer, "deny") {
        bail!(
            "The package cannot be upgraded using WinGet. Please use the method provided by the publisher for upgrading this package."
        );
    }
    Ok(())
}

/// The product and upgrade codes a manifest declares (installer `ProductCode`/`UpgradeCode`
/// and every `AppsAndFeaturesEntries` entry), used to find its installed package.
#[derive(Debug, Default)]
struct ManifestCorrelationCodes {
    product_codes: Vec<String>,
    upgrade_codes: Vec<String>,
}

impl ManifestCorrelationCodes {
    fn from_manifest(manifest: &Manifest) -> Self {
        let mut codes = Self::default();
        let push = |list: &mut Vec<String>, value: Option<&String>| {
            if let Some(value) = value.map(|value| value.trim()).filter(|value| !value.is_empty())
                && !list.iter().any(|existing| existing.eq_ignore_ascii_case(value))
            {
                list.push(value.to_owned());
            }
        };
        for installer in &manifest.installers {
            push(&mut codes.product_codes, installer.product_code.as_ref());
            push(&mut codes.upgrade_codes, installer.upgrade_code.as_ref());
            for entry in &installer.apps_and_features_entries {
                push(&mut codes.product_codes, entry.product_code.as_ref());
                push(&mut codes.upgrade_codes, entry.upgrade_code.as_ref());
            }
        }
        codes
    }

    fn is_empty(&self) -> bool {
        self.product_codes.is_empty() && self.upgrade_codes.is_empty()
    }

    fn matches(&self, installed_product_codes: &[String], installed_upgrade_codes: &[String]) -> bool {
        let any = |declared: &[String], installed: &[String]| {
            installed
                .iter()
                .any(|code| declared.iter().any(|declared| declared.eq_ignore_ascii_case(code)))
        };
        any(&self.product_codes, installed_product_codes) || any(&self.upgrade_codes, installed_upgrade_codes)
    }
}

fn yaml_nested_installer_files(root: &YamlMapping) -> Vec<NestedInstallerFile> {
    root.get(YamlValue::from("NestedInstallerFiles"))
        .and_then(YamlValue::as_sequence)
        .map(|items| {
            items
                .iter()
                .filter_map(YamlValue::as_mapping)
                .filter_map(|item| {
                    let relative = yaml_string(item, "RelativeFilePath")?;
                    Some(NestedInstallerFile {
                        relative_file_path: relative,
                        portable_command_alias: yaml_string(item, "PortableCommandAlias"),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn json_string(value: &JsonValue, key: &str) -> Option<String> {
    value.get(key).and_then(JsonValue::as_str).map(str::to_owned)
}

fn json_string_list(value: &JsonValue, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(JsonValue::as_array)
        .map(|items| items.iter().filter_map(JsonValue::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

fn json_documentation_list(value: &JsonValue) -> Vec<Documentation> {
    value
        .get("Documentations")
        .and_then(JsonValue::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let url = json_string(item, "DocumentUrl")?;
                    Some(Documentation {
                        label: json_string(item, "DocumentLabel"),
                        url,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn json_icon_list(value: &JsonValue) -> Vec<PackageIcon> {
    value
        .get("Icons")
        .and_then(JsonValue::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let icon = PackageIcon {
                        icon_url: json_string(item, "IconUrl"),
                        icon_file_type: json_string(item, "IconFileType"),
                        icon_resolution: json_string(item, "IconResolution"),
                        icon_theme: json_string(item, "IconTheme"),
                        icon_sha256: json_string(item, "IconSha256"),
                    };
                    (!icon.is_empty()).then_some(icon)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn json_agreement_list(value: &JsonValue) -> Vec<PackageAgreement> {
    value
        .get("Agreements")
        .and_then(JsonValue::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| PackageAgreement {
                    label: json_string(item, "AgreementLabel"),
                    text: json_string(item, "Agreement"),
                    url: json_string(item, "AgreementUrl"),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn json_package_dependencies(value: &JsonValue) -> Vec<String> {
    value
        .get("Dependencies")
        .and_then(JsonValue::as_object)
        .and_then(|deps| deps.get("PackageDependencies"))
        .and_then(JsonValue::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| json_string(item, "PackageIdentifier"))
                .collect()
        })
        .unwrap_or_default()
}

fn json_nested_installer_files(value: &JsonValue) -> Vec<NestedInstallerFile> {
    value
        .get("NestedInstallerFiles")
        .and_then(JsonValue::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let relative = json_string(item, "RelativeFilePath")?;
                    Some(NestedInstallerFile {
                        relative_file_path: relative,
                        portable_command_alias: json_string(item, "PortableCommandAlias"),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn json_installer_switches(value: &JsonValue) -> InstallerSwitches {
    let switches = value
        .get("InstallerSwitches")
        .or_else(|| value.get("Switches"))
        .and_then(JsonValue::as_object);

    // Like WinGet's TryParseInstallerSwitchField, an empty switch is absent, so it neither
    // hides the version-level default nor the SilentWithProgress/Silent fallback.
    let string = |key: &str| {
        switches
            .and_then(|switches| switches.get(key))
            .and_then(JsonValue::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };

    InstallerSwitches {
        silent: string("Silent"),
        silent_with_progress: string("SilentWithProgress"),
        interactive: string("Interactive"),
        custom: string("Custom"),
        log: string("Log"),
        install_location: string("InstallLocation"),
        upgrade: string("Upgrade"),
    }
}

/// Re-deserializes a YAML document guided by `self.0`, the same document already parsed as a
/// `YamlValue`, turning every number scalar into its original source text. serde_yaml keeps the
/// source representation only when a scalar is deserialized as a string, so `1.10` would
/// otherwise become the float `1.1`.
struct RawScalarSeed<'a>(&'a YamlValue);

impl<'de> serde::de::DeserializeSeed<'de> for RawScalarSeed<'_> {
    type Value = YamlValue;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match self.0 {
            YamlValue::Number(_) => String::deserialize(deserializer).map(YamlValue::String),
            // `True`/`FALSE` stay text like WinGet and the C# reader read them; only the canonical
            // spellings stay booleans so `show -o json` keeps `true`/`false` values.
            YamlValue::Bool(value) => String::deserialize(deserializer).map(|text| {
                if text == value.to_string() {
                    YamlValue::Bool(*value)
                } else {
                    YamlValue::String(text)
                }
            }),
            YamlValue::Sequence(items) => deserializer.deserialize_seq(RawScalarSequenceVisitor(items)),
            YamlValue::Mapping(mapping) => deserializer.deserialize_map(RawScalarMappingVisitor(mapping)),
            other => {
                serde::de::IgnoredAny::deserialize(deserializer)?;
                Ok(other.clone())
            }
        }
    }
}

struct RawScalarSequenceVisitor<'a>(&'a [YamlValue]);

impl<'de> serde::de::Visitor<'de> for RawScalarSequenceVisitor<'_> {
    type Value = YamlValue;

    fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a YAML sequence")
    }

    fn visit_seq<A>(self, mut sequence: A) -> std::result::Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        let mut items = Vec::with_capacity(self.0.len());
        for shape in self.0 {
            let item = sequence
                .next_element_seed(RawScalarSeed(shape))?
                .ok_or_else(|| serde::de::Error::custom("YAML sequence shape mismatch"))?;
            items.push(item);
        }
        if sequence.next_element::<serde::de::IgnoredAny>()?.is_some() {
            return Err(serde::de::Error::custom("YAML sequence shape mismatch"));
        }
        Ok(YamlValue::Sequence(items))
    }
}

struct RawScalarMappingVisitor<'a>(&'a YamlMapping);

impl<'de> serde::de::Visitor<'de> for RawScalarMappingVisitor<'_> {
    type Value = YamlValue;

    fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a YAML mapping")
    }

    fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut result = YamlMapping::new();
        while let Some(key) = map.next_key::<YamlValue>()? {
            let shape = self
                .0
                .get(&key)
                .ok_or_else(|| serde::de::Error::custom("YAML mapping shape mismatch"))?;
            let value = map.next_value_seed(RawScalarSeed(shape))?;
            result.insert(key, value);
        }
        Ok(YamlValue::Mapping(result))
    }
}

fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes)
}

/// Reads each document's `PackageVersion` as its original scalar text. Deserializing into a
/// `String` makes serde_yaml keep the source representation (`1.10`, not `1.1`).
fn raw_package_versions(bytes: &[u8]) -> Vec<Option<String>> {
    #[derive(Deserialize)]
    struct RawPackageVersion {
        #[serde(rename = "PackageVersion", default)]
        package_version: Option<String>,
    }

    serde_yaml::Deserializer::from_slice(bytes)
        .map(|document| {
            RawPackageVersion::deserialize(document)
                .ok()
                .and_then(|raw| raw.package_version)
        })
        .collect()
}

fn merge_yaml_mapping(target: &mut YamlMapping, source: &YamlMapping) {
    for (key, value) in source {
        target.insert(key.clone(), value.clone());
    }
}

fn extract_zip_member(bytes: &[u8], member_name: &str) -> Result<Vec<u8>> {
    let reader = Cursor::new(bytes.to_vec());
    let mut archive = ZipArchive::new(reader).context("failed to read zip payload")?;
    let mut file = archive
        .by_name(member_name)
        .with_context(|| format!("zip payload missing {member_name}"))?;
    let mut output = Vec::new();
    file.read_to_end(&mut output)
        .with_context(|| format!("failed to read {member_name} from zip payload"))?;
    Ok(output)
}

/// Signature of the Windows Compression API buffer framing used by WinGet `.mszyml` files.
const COMPRESSION_API_SIGNATURE: [u8; 4] = [0x0a, 0x51, 0xe5, 0xc0];
/// Size of the Compression API header: signature, 4 header bytes, u64 content size, u64 block size.
const COMPRESSION_API_HEADER_LEN: usize = 24;
/// MSZIP limits each block to 32 KiB of output and keeps a 32 KiB history window across blocks.
const MSZIP_BLOCK_SIZE: usize = 32 * 1024;
/// Upper bound on decoded version-data sidecars, including legacy unframed input.
const MAX_MSZYML_SIZE: usize = 64 * 1024 * 1024;

fn decompress_mszyml(bytes: &[u8]) -> Result<String> {
    if bytes.starts_with(&COMPRESSION_API_SIGNATURE) {
        let output = decompress_compression_api_mszip(bytes)?;
        return String::from_utf8(output).context("MSZIP payload is not valid UTF-8");
    }
    if let Ok(output) = decompress_mszyml_payload(if bytes.starts_with(b"CK") { &bytes[2..] } else { bytes }) {
        return Ok(output);
    }

    if !bytes.starts_with(b"CK")
        && let Some(offset) = bytes.windows(2).position(|window| window == b"CK")
    {
        return decompress_mszyml_payload(&bytes[offset + 2..]);
    }

    decompress_mszyml_payload(bytes).context("failed to decompress MSZIP payload")
}

/// Decodes a Windows Compression API MSZIP buffer such as a WinGet `versionData.mszyml` sidecar.
///
/// # Errors
///
/// Returns an error for malformed framing, invalid deflate data, or output above 64 MiB.
pub fn decompress_mszip_buffer(bytes: &[u8]) -> Result<Vec<u8>> {
    decompress_compression_api_mszip(bytes)
}

/// Decodes every `[u32 length]["CK" + deflate]` block of a Compression API MSZIP buffer.
///
/// Each block may back-reference the previous block's output, so the history window is
/// replayed ahead of the block as an uncompressed deflate block.
fn decompress_compression_api_mszip(bytes: &[u8]) -> Result<Vec<u8>> {
    let read_u64 = |offset: usize| -> Result<usize> {
        let field: [u8; 8] = bytes
            .get(offset..offset + 8)
            .and_then(|slice| slice.try_into().ok())
            .context("truncated MSZIP header")?;
        usize::try_from(u64::from_le_bytes(field)).context("MSZIP header size is too large")
    };
    let expected_len = read_u64(8)?;
    if expected_len > MAX_MSZYML_SIZE {
        bail!("MSZIP payload exceeds the 64 MiB decoded size limit");
    }
    let block_size = read_u64(16)?;
    if block_size == 0 || block_size > MSZIP_BLOCK_SIZE {
        bail!("unsupported MSZIP block size {block_size}");
    }
    let mut output = Vec::with_capacity(expected_len.min(MSZIP_BLOCK_SIZE));
    let mut offset = COMPRESSION_API_HEADER_LEN;
    while offset < bytes.len() {
        let length_field: [u8; 4] = bytes
            .get(offset..offset + 4)
            .and_then(|slice| slice.try_into().ok())
            .context("truncated MSZIP block length")?;
        let block_len = usize::try_from(u32::from_le_bytes(length_field)).context("MSZIP block length is too large")?;
        offset += 4;
        let end = offset.checked_add(block_len).context("MSZIP block length overflow")?;
        let block = bytes.get(offset..end).context("truncated MSZIP block")?;
        offset = end;
        let deflate = block
            .strip_prefix(b"CK")
            .context("MSZIP block is missing its CK signature")?;

        let history = &output[output.len().saturating_sub(MSZIP_BLOCK_SIZE)..];
        let history_len = u16::try_from(history.len()).context("MSZIP history window is too large")?;
        let mut stream = Vec::with_capacity(5 + history.len());
        stream.push(0x00);
        stream.extend_from_slice(&history_len.to_le_bytes());
        stream.extend_from_slice(&(!history_len).to_le_bytes());
        stream.extend_from_slice(history);

        let mut decoded = Vec::with_capacity(history.len() + block_size);
        flate2::read::DeflateDecoder::new(stream.as_slice().chain(deflate))
            .take((history.len() + block_size + 1) as u64)
            .read_to_end(&mut decoded)
            .context("failed to decompress MSZIP block")?;
        let produced = decoded.len() - history.len();
        if produced == 0 || produced > block_size {
            bail!("MSZIP block produced {produced} bytes; expected 1..={block_size}");
        }
        if output.len() + produced > expected_len {
            bail!("MSZIP payload exceeds its declared size of {expected_len} bytes");
        }
        output.extend_from_slice(&decoded[history.len()..]);
    }
    if output.len() != expected_len {
        bail!(
            "MSZIP payload produced {} bytes; header declares {expected_len}",
            output.len()
        );
    }
    Ok(output)
}

fn decompress_mszyml_payload(payload: &[u8]) -> Result<String> {
    let mut decoder = flate2::read::DeflateDecoder::new(payload).take((MAX_MSZYML_SIZE + 1) as u64);
    let mut output = String::new();
    decoder.read_to_string(&mut output)?;
    if output.len() > MAX_MSZYML_SIZE {
        bail!("MSZIP payload exceeds the 64 MiB decoded size limit");
    }
    Ok(output)
}

fn cache_control_header(response: &Response) -> Option<String> {
    response
        .headers()
        .get(reqwest::header::CACHE_CONTROL)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// Seconds to cache a REST `/information` response: the Cache-Control max-age, or
/// [`REST_INFORMATION_DEFAULT_MAX_AGE_SECONDS`] when absent or unparsable. Directive names
/// are case-insensitive and may have spaces around `=` (`Max-Age = 42`), like WinGet's
/// `CacheControlPolicy`.
fn parse_cache_control_max_age(header: Option<&str>) -> u64 {
    header
        .and_then(|header| {
            header.split(',').find_map(|part| {
                let (name, value) = part.split_once('=')?;
                if !name.trim().eq_ignore_ascii_case("max-age") {
                    return None;
                }
                value.trim().parse::<u64>().ok()
            })
        })
        .unwrap_or(REST_INFORMATION_DEFAULT_MAX_AGE_SECONDS)
}

/// True when Cache-Control carries `no-store` or `no-cache`: WinGet's RestInformationCache
/// does not cache such an `/information` response at all.
fn cache_control_forbids_caching(header: Option<&str>) -> bool {
    header.is_some_and(|header| {
        header.split(',').any(|part| {
            let directive = part.trim();
            directive.eq_ignore_ascii_case("no-store") || directive.eq_ignore_ascii_case("no-cache")
        })
    })
}

/// When a REST `/information` cache entry expires. A server-supplied max-age is clamped
/// to [`REST_INFORMATION_MAX_AGE_SECONDS`] so a huge value can neither overflow the
/// timestamp arithmetic nor pin stale source information for years.
fn rest_information_cache_expiry(now: DateTime<Utc>, max_age_seconds: u64) -> DateTime<Utc> {
    let seconds = max_age_seconds.min(REST_INFORMATION_MAX_AGE_SECONDS);
    Duration::try_seconds(i64::try_from(seconds).unwrap_or_default())
        .and_then(|lifetime| now.checked_add_signed(lifetime))
        .unwrap_or(now)
}

fn choose_contract(server_versions: &[String]) -> Option<&'static str> {
    REST_SUPPORTED_CONTRACTS.iter().copied().find(|candidate| {
        let (major, minor) = major_minor(candidate);
        server_versions.iter().any(|version| {
            let (server_major, server_minor) = major_minor(version);
            server_major == major && server_minor == minor
        })
    })
}

fn major_minor(version: &str) -> (String, String) {
    let mut parts = version.split('.');
    (
        parts.next().unwrap_or_default().to_owned(),
        parts.next().unwrap_or_default().to_owned(),
    )
}

fn default_market() -> String {
    for var_name in ["PINGET_MARKET", "WINGET_RS_MARKET", "WINGET_DOTNET_MARKET"] {
        if let Ok(value) = std::env::var(var_name) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    os_geographic_region().unwrap_or_else(|| DEFAULT_MARKET.to_owned())
}

#[cfg(windows)]
fn os_geographic_region() -> Option<String> {
    let geo = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Control Panel\International\Geo")
        .ok()?;
    let name = read_reg_string(&geo, "Name")?;
    let trimmed = name.trim();
    (trimmed.len() == 2 && trimmed.chars().all(|ch| ch.is_ascii_alphabetic())).then(|| trimmed.to_ascii_uppercase())
}

#[cfg(not(windows))]
fn os_geographic_region() -> Option<String> {
    None
}

fn select_installer(installers: &[Installer], query: &PackageQuery) -> Option<Installer> {
    select_installer_for_system(installers, query, &default_market(), preferred_installer_locales())
}

/// Installer selection with the host's market (`Markets` filter) and preferred UI languages
/// (installer locale preference when no `--locale` is requested) passed in explicitly.
fn select_installer_for_system(
    installers: &[Installer],
    query: &PackageQuery,
    market: &str,
    preferred_locales: &[String],
) -> Option<Installer> {
    let requested_locale = query.locale.as_deref();
    let requested_architecture = query.installer_architecture.as_deref();
    let requested_type = query.installer_type.as_deref();
    let requested_scope = query.install_scope.as_deref();
    let requested_platform = query.platform.as_deref();
    let requested_os_version = query.os_version.as_deref();
    let system_architecture = current_architecture();
    let system_platform = current_platform();
    let current_os_version = current_os_version();
    let preference = InstallerPreference {
        requested_locale,
        preferred_locales,
        requested_architecture,
        requested_type,
        system_architecture,
        preferred_scope: requested_scope
            .map(str::trim)
            .filter(|scope| !scope.is_empty())
            .unwrap_or("user"),
    };

    installers
        .iter()
        .enumerate()
        .filter(|(_, installer)| homebrew_keg::installer_matches_host(installer))
        .filter(|(_, installer)| {
            installer_matches_requested(
                installer,
                requested_type,
                requested_scope,
                requested_platform,
                requested_os_version,
                system_platform,
                current_os_version.as_deref(),
            )
        })
        .filter(|(_, installer)| installer_matches_architecture(installer, requested_architecture, system_architecture))
        .filter(|(_, installer)| !installer_unsupported_on_architecture(installer, system_architecture))
        .filter(|(_, installer)| installer_matches_market(installer, market))
        .filter(|(_, installer)| installer_matches_locale(installer.locale.as_deref(), requested_locale))
        .map(|(_, installer)| installer)
        .fold(None::<&Installer>, |best, candidate| match best {
            Some(current) if !installer_is_better(candidate, current, &preference) => Some(current),
            _ => Some(candidate),
        })
        .cloned()
}

/// What installer selection prefers, after WinGet's `ManifestComparator` comparators.
struct InstallerPreference<'a> {
    requested_locale: Option<&'a str>,
    preferred_locales: &'a [String],
    requested_architecture: Option<&'a str>,
    requested_type: Option<&'a str>,
    system_architecture: &'a str,
    /// The requested scope, else WinGet's default `installBehavior.preferences.scope` (user).
    preferred_scope: &'a str,
}

/// One comparator's verdict on two installers: a strong verdict decides at once, otherwise the
/// first weak verdict (in comparator priority order) decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallerComparison {
    Neither,
    Weak(bool),
    Strong(bool),
}

fn rank_comparison(first: i32, second: i32, strong: bool) -> InstallerComparison {
    match first.cmp(&second) {
        Ordering::Equal => InstallerComparison::Neither,
        ordering if strong => InstallerComparison::Strong(ordering == Ordering::Greater),
        ordering => InstallerComparison::Weak(ordering == Ordering::Greater),
    }
}

/// WinGet `ManifestComparator::IsFirstBetter`: comparators in priority order (locale, scope,
/// architecture, installer type, then Pinget's command tie-break); the first strong verdict
/// wins, else the first weak one; a full tie keeps the earlier installer.
fn installer_is_better(first: &Installer, second: &Installer, preference: &InstallerPreference<'_>) -> bool {
    let comparisons = [
        locale_comparison(first, second, preference),
        scope_comparison(first, second, preference.preferred_scope),
        architecture_comparison(first, second, preference),
        // A requested installer type is a requirement; the default type preference only
        // orders installers when no type was requested.
        match preference.requested_type {
            Some(_) => InstallerComparison::Neither,
            None => rank_comparison(installer_type_rank(first), installer_type_rank(second), false),
        },
        rank_comparison(
            i32::from(!first.commands.is_empty()),
            i32::from(!second.commands.is_empty()),
            false,
        ),
    ];
    let mut weak = None;
    for comparison in comparisons {
        match comparison {
            InstallerComparison::Strong(first_is_better) => return first_is_better,
            InstallerComparison::Weak(first_is_better) => {
                weak.get_or_insert(first_is_better);
            }
            InstallerComparison::Neither => {}
        }
    }
    weak.unwrap_or(false)
}

/// WinGet `LocaleComparator`: a better (compatible) locale match is strong; an undeclared locale
/// over one that matches nothing is weak.
fn locale_comparison(
    first: &Installer,
    second: &Installer,
    preference: &InstallerPreference<'_>,
) -> InstallerComparison {
    let rank = |installer: &Installer| match preference.requested_locale {
        Some(_) => locale_rank(installer.locale.as_deref(), preference.requested_locale),
        None => preferred_locale_rank(installer.locale.as_deref(), preference.preferred_locales),
    };
    // Requested-locale ranks: 3 exact, 2 same language, 1 undeclared. Preferred-language ranks:
    // 4 and up match a preference, 1 undeclared, 0 no match.
    let compatible_rank = if preference.requested_locale.is_some() { 2 } else { 4 };
    let (first_rank, second_rank) = (rank(first), rank(second));
    rank_comparison(
        first_rank,
        second_rank,
        first_rank >= compatible_rank || second_rank >= compatible_rank,
    )
}

fn declared_installer_scope(installer: &Installer) -> Option<&str> {
    installer
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|scope| !scope.is_empty())
}

/// WinGet `ScopeComparator`: the preferred scope beats the other scope strongly and an
/// undeclared scope weakly.
fn scope_comparison(first: &Installer, second: &Installer, preferred_scope: &str) -> InstallerComparison {
    let matches = |installer: &Installer| {
        declared_installer_scope(installer).is_some_and(|scope| scope.eq_ignore_ascii_case(preferred_scope))
    };
    match (matches(first), matches(second)) {
        (true, false) if declared_installer_scope(second).is_some() => InstallerComparison::Strong(true),
        (true, false) => InstallerComparison::Weak(true),
        (false, true) if declared_installer_scope(first).is_some() => InstallerComparison::Strong(false),
        (false, true) => InstallerComparison::Weak(false),
        _ => InstallerComparison::Neither,
    }
}

/// WinGet `MachineArchitectureComparator`: a better architecture is a strong verdict when it is
/// the requested (else the system) architecture, a weak one otherwise.
fn architecture_comparison(
    first: &Installer,
    second: &Installer,
    preference: &InstallerPreference<'_>,
) -> InstallerComparison {
    let rank = |installer: &Installer| {
        architecture_rank(
            installer.architecture.as_deref(),
            preference.requested_architecture,
            preference.system_architecture,
        )
    };
    let (first_rank, second_rank) = (rank(first), rank(second));
    let better = if first_rank >= second_rank { first } else { second };
    let strong_architecture = preference
        .requested_architecture
        .unwrap_or(preference.system_architecture);
    let strong = better
        .architecture
        .as_deref()
        .is_some_and(|architecture| architecture.eq_ignore_ascii_case(strong_architecture));
    rank_comparison(first_rank, second_rank, strong)
}

/// WinGet `ManifestInstaller::EffectiveInstallerType`: an archive (`zip`) installs its nested
/// installer type. `appx` is the same installer type as `msix`.
fn installer_selection_types(installer: &Installer) -> [Option<String>; 2] {
    let base = installer.installer_type.as_deref().map(canonical_installer_type);
    let effective = match base.as_deref() {
        Some("zip") => installer
            .nested_installer_type
            .as_deref()
            .map(canonical_installer_type)
            .filter(|value| !value.is_empty()),
        _ => None,
    };
    [base, effective]
}

fn canonical_installer_type(value: &str) -> String {
    let value = value.trim().to_ascii_lowercase();
    if value == "appx" { "msix".to_owned() } else { value }
}

/// `--installer-type` matches the base or the effective (nested) installer type, like WinGet's
/// `InstallerTypeComparator`.
fn installer_matches_type(installer: &Installer, requested_type: Option<&str>) -> bool {
    let Some(requested) = requested_type.map(canonical_installer_type) else {
        return true;
    };
    installer_selection_types(installer)
        .into_iter()
        .flatten()
        .any(|installer_type| installer_type == requested)
}

/// WinGet's default installer type preference (used when no type is requested): earlier types
/// rank higher; an archive ranks by its nested type.
fn installer_type_rank(installer: &Installer) -> i32 {
    const PREFERENCE: [&str; 9] = [
        "msstore", "msix", "msi", "wix", "burn", "nullsoft", "inno", "exe", "portable",
    ];
    installer_selection_types(installer)
        .into_iter()
        .flatten()
        .filter_map(|installer_type| PREFERENCE.iter().position(|candidate| *candidate == installer_type))
        .map(|position| i32::try_from(PREFERENCE.len() - position).unwrap_or(0))
        .max()
        .unwrap_or(0)
}

fn installer_matches_requested(
    installer: &Installer,
    requested_type: Option<&str>,
    requested_scope: Option<&str>,
    requested_platform: Option<&str>,
    requested_os_version: Option<&str>,
    system_platform: Option<&str>,
    current_os_version: Option<&str>,
) -> bool {
    installer_matches_type(installer, requested_type)
        && installer_matches_scope(installer.scope.as_deref(), requested_scope)
        && installer_matches_platform(installer, requested_platform, system_platform)
        && installer_matches_os_version(installer, requested_os_version, current_os_version)
}

/// An installer that does not declare a scope can install into either scope, so it stays
/// applicable when a scope is requested (or inherited from the installed package).
fn installer_matches_scope(installer_scope: Option<&str>, requested_scope: Option<&str>) -> bool {
    match (installer_scope, requested_scope) {
        (Some(scope), Some(requested)) => scope.eq_ignore_ascii_case(requested),
        _ => true,
    }
}

fn installer_matches_platform(
    installer: &Installer,
    requested_platform: Option<&str>,
    system_platform: Option<&str>,
) -> bool {
    if installer.platforms.is_empty() {
        return true;
    }

    let Some(effective_platform) = requested_platform.or(system_platform) else {
        return true;
    };

    // WinGet does not filter on Platform for install, and Windows.Universal (UWP) packages run on
    // desktop Windows: unless a platform was requested explicitly, Universal installers apply.
    installer.platforms.iter().any(|platform| {
        platform.eq_ignore_ascii_case(effective_platform)
            || (requested_platform.is_none() && platform.eq_ignore_ascii_case(UNIVERSAL_PLATFORM))
    })
}

const UNIVERSAL_PLATFORM: &str = "Windows.Universal";

fn installer_matches_os_version(
    installer: &Installer,
    requested_os_version: Option<&str>,
    current_os_version: Option<&str>,
) -> bool {
    let Some(minimum_os_version) = installer.minimum_os_version.as_deref() else {
        return true;
    };

    let Some(actual_os_version) = requested_os_version.or(current_os_version) else {
        return true;
    };

    match (
        parse_dotted_version(minimum_os_version),
        parse_dotted_version(actual_os_version),
    ) {
        (Some(minimum), Some(actual)) => compare_dotted_versions(&actual, &minimum) != Ordering::Less,
        _ => minimum_os_version.eq_ignore_ascii_case(actual_os_version),
    }
}

/// Compares dotted numeric versions component by component, treating missing trailing
/// components as zero, so `10.0.19041` equals `10.0.19041.0`.
fn compare_dotted_versions(left: &[u64], right: &[u64]) -> Ordering {
    (0..left.len().max(right.len()))
        .map(|index| {
            let left = left.get(index).copied().unwrap_or(0);
            let right = right.get(index).copied().unwrap_or(0);
            left.cmp(&right)
        })
        .find(|ordering| *ordering != Ordering::Equal)
        .unwrap_or(Ordering::Equal)
}

fn installer_matches_architecture(
    installer: &Installer,
    requested_architecture: Option<&str>,
    system_architecture: &str,
) -> bool {
    let Some(architecture) = installer.architecture.as_deref() else {
        return true;
    };

    let architecture = architecture.to_ascii_lowercase();
    if let Some(requested) = requested_architecture {
        return architecture.eq_ignore_ascii_case(requested);
    }

    preferred_architectures(system_architecture)
        .iter()
        .any(|candidate| architecture.eq_ignore_ascii_case(candidate))
}

/// WinGet `MarketFilter`: a non-empty `AllowedMarkets` must contain the market; otherwise the
/// market must not be in `ExcludedMarkets`. Compared case-insensitively.
fn installer_matches_market(installer: &Installer, market: &str) -> bool {
    let contains = |markets: &[String]| markets.iter().any(|value| value.trim().eq_ignore_ascii_case(market));
    if !installer.allowed_markets.is_empty() {
        contains(&installer.allowed_markets)
    } else {
        !contains(&installer.excluded_markets)
    }
}

/// WinGet `MachineArchitectureComparator`: an installer listing the system architecture in
/// `UnsupportedOSArchitectures` is not applicable (it would otherwise run under emulation).
fn installer_unsupported_on_architecture(installer: &Installer, system_architecture: &str) -> bool {
    installer
        .unsupported_os_architectures
        .iter()
        .any(|value| value.trim().eq_ignore_ascii_case(system_architecture))
}

/// WinGet `IsApplicableArchitecture`: the requested architecture, else the system's applicable
/// architectures in preference order (`neutral` last), ranked from the end of that list.
fn architecture_rank(
    installer_architecture: Option<&str>,
    requested_architecture: Option<&str>,
    system_architecture: &str,
) -> i32 {
    let Some(value) = installer_architecture else {
        return 0;
    };
    if let Some(requested) = requested_architecture {
        return if value.eq_ignore_ascii_case(requested) { 1 } else { -1 };
    }

    preferred_architectures(system_architecture)
        .iter()
        .rev()
        .position(|candidate| value.eq_ignore_ascii_case(candidate))
        .and_then(|index| i32::try_from(index).ok())
        .and_then(|index| index.checked_add(1))
        .unwrap_or(-1)
}

/// True when the host can use at least one installer in `manifest.installers`, applying the
/// same applicability rules as install (architecture, platform, minimum OS version). winget
/// hides upgrades whose latest version publishes no applicable installer.
fn manifest_has_compatible_installer(manifest: &Manifest) -> bool {
    if manifest.installers.is_empty() {
        return true;
    }
    select_installer(&manifest.installers, &PackageQuery::default()).is_some()
}

/// WinGet `CreateApplicableArchitecturesVector`: the native architecture, then the emulated
/// ones, then `neutral` last.
fn preferred_architectures(system_architecture: &str) -> &'static [&'static str] {
    match system_architecture {
        "arm64" => &["arm64", "x64", "x86", "neutral"],
        "x64" => &["x64", "x86", "neutral"],
        "x86" => &["x86", "neutral"],
        _ => &["neutral"],
    }
}

/// A requested `--locale` is a requirement, not a preference: an installer that declares a
/// different language is not applicable. Installers that declare no locale stay applicable.
fn installer_matches_locale(installer_locale: Option<&str>, requested_locale: Option<&str>) -> bool {
    locale_rank(installer_locale, requested_locale) >= 0
}

/// Locale preference without `--locale`, after WinGet's `LocaleComparator`: the first preferred
/// language that an installer matches decides (an exact tag beats the same language), an
/// installer declaring no locale beats one whose locale matches no preference, and with no
/// preferences at all the locale does not rank installers.
fn preferred_locale_rank(installer_locale: Option<&str>, preferred_locales: &[String]) -> i32 {
    if preferred_locales.is_empty() {
        return 0;
    }
    let Some(installer_locale) = installer_locale.map(str::trim).filter(|value| !value.is_empty()) else {
        return 1;
    };
    let count = i32::try_from(preferred_locales.len()).unwrap_or(i32::MAX / 4);
    preferred_locales
        .iter()
        .zip(0..)
        .find_map(|(preferred, index)| {
            let preferred = preferred.trim();
            let weight = 2 + (count - index) * 2;
            if installer_locale.eq_ignore_ascii_case(preferred) {
                Some(weight + 1)
            } else if same_locale_language(installer_locale, preferred) {
                Some(weight)
            } else {
                None
            }
        })
        .unwrap_or(0)
}

fn same_locale_language(left: &str, right: &str) -> bool {
    left.split('-')
        .next()
        .zip(right.split('-').next())
        .is_some_and(|(left, right)| !left.is_empty() && left.eq_ignore_ascii_case(right))
}

/// The user's preferred UI languages (BCP-47 tags, most preferred first), which WinGet uses as
/// the installer locale preference when no locale is requested.
fn preferred_installer_locales() -> &'static [String] {
    static CELL: OnceLock<Vec<String>> = OnceLock::new();
    CELL.get_or_init(read_preferred_ui_languages)
}

#[cfg(windows)]
fn read_preferred_ui_languages() -> Vec<String> {
    use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};

    let mut count = 0u32;
    let mut length = 0u32;
    // SAFETY: a null buffer with a zero length asks only for the required length.
    if unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, std::ptr::null_mut(), &mut length) } == 0
        || length == 0
    {
        return Vec::new();
    }
    let mut buffer = vec![0u16; length as usize];
    // SAFETY: `buffer` holds `length` UTF-16 units, as the previous call requested.
    if unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buffer.as_mut_ptr(), &mut length) } == 0 {
        return Vec::new();
    }
    buffer
        .split(|unit| *unit == 0)
        .filter(|tag| !tag.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

#[cfg(not(windows))]
fn read_preferred_ui_languages() -> Vec<String> {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .map(|value| value.split(['.', '@']).next().unwrap_or_default().replace('_', "-"))
        .find(|value| !value.is_empty() && value != "C" && value != "POSIX")
        .into_iter()
        .collect()
}

fn locale_rank(installer_locale: Option<&str>, requested_locale: Option<&str>) -> i32 {
    match (installer_locale, requested_locale) {
        (Some(installer), Some(requested)) if installer.eq_ignore_ascii_case(requested) => 3,
        (Some(installer), Some(requested))
            if installer
                .split('-')
                .next()
                .zip(requested.split('-').next())
                .is_some_and(|(left, right)| left.eq_ignore_ascii_case(right)) =>
        {
            2
        }
        (None, Some(_)) => 1,
        (Some(_), None) => 1,
        (None, None) => 0,
        _ => -1,
    }
}

#[cfg(windows)]
fn current_architecture() -> &'static str {
    use std::sync::OnceLock;
    static CELL: OnceLock<&'static str> = OnceLock::new();
    CELL.get_or_init(|| {
        // IsWow64Process2's `native_machine` is the OS architecture even
        // when the process is running under emulation (x64 binary on
        // arm64 Windows, x86 on x64). Compile-time `consts::ARCH` would
        // mis-report the host arch in that case.
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};
        let mut process_machine: u16 = 0;
        let mut native_machine: u16 = 0;
        // SAFETY: GetCurrentProcess returns a pseudo-handle that never fails;
        // both out-pointers reference local stack u16s that outlive the call.
        let handle = unsafe { GetCurrentProcess() };
        // SAFETY: handle is valid per above; pointers are valid.
        let ok = unsafe { IsWow64Process2(handle, &mut process_machine, &mut native_machine) };
        if ok != 0 {
            match native_machine {
                0xAA64 => return "arm64",
                0x8664 => return "x64",
                0x014C => return "x86",
                _ => {}
            }
        }
        compiled_architecture()
    })
}

#[cfg(not(windows))]
fn current_architecture() -> &'static str {
    compiled_architecture()
}

fn compiled_architecture() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "x86" => "x86",
        "aarch64" => "arm64",
        _ => "neutral",
    }
}

fn current_platform() -> Option<&'static str> {
    if cfg!(windows) { Some("Windows.Desktop") } else { None }
}

#[cfg(windows)]
fn current_os_version() -> Option<String> {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let key = hklm.open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion").ok()?;
    let build: String = key.get_value("CurrentBuildNumber").ok()?;
    let ubr: u32 = key.get_value("UBR").unwrap_or(0);
    let major: u32 = key.get_value("CurrentMajorVersionNumber").unwrap_or(10);
    let minor: u32 = key.get_value("CurrentMinorVersionNumber").unwrap_or(0);
    Some(format!("{major}.{minor}.{build}.{ubr}"))
}

#[cfg(not(windows))]
fn current_os_version() -> Option<String> {
    None
}

fn parse_dotted_version(version: &str) -> Option<Vec<u64>> {
    let mut parsed = Vec::new();
    for component in version.split('.') {
        if component.is_empty() {
            continue;
        }
        parsed.push(component.parse().ok()?);
    }

    if parsed.is_empty() { None } else { Some(parsed) }
}

fn select_v1_version(
    versions: &[V1VersionRow],
    requested_version: Option<&str>,
    requested_channel: Option<&str>,
    package_id: &str,
    source_name: &str,
) -> Result<V1VersionRow> {
    let mut ordered = versions.to_vec();
    ordered.sort_by(|left, right| {
        compare_version_and_channel(&right.version, &right.channel, &left.version, &left.channel)
    });

    if let Some(version) = requested_version {
        let channel = requested_channel.unwrap_or_default();
        return ordered
            .iter()
            .find(|candidate| {
                candidate.version.eq_ignore_ascii_case(version)
                    && (channel.is_empty() || candidate.channel.eq_ignore_ascii_case(channel))
            })
            .cloned()
            .ok_or_else(|| missing_package_version(package_id, source_name, version, requested_channel));
    }

    if let Some(channel) = requested_channel {
        return ordered
            .iter()
            .find(|candidate| candidate.channel.eq_ignore_ascii_case(channel))
            .cloned()
            .ok_or_else(|| {
                anyhow!("Channel '{channel}' was not found for package '{package_id}' in source '{source_name}'.")
            });
    }

    ordered
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("package had no versions"))
}

fn select_v2_version(
    versions: &[PackageVersionDataEntry],
    requested_version: Option<&str>,
    requested_channel: Option<&str>,
    package_id: &str,
    source_name: &str,
) -> Result<PackageVersionDataEntry> {
    let mut ordered = versions.to_vec();
    ordered.sort_by(|left, right| compare_version(&right.version, &left.version));

    if let Some(channel) = requested_channel {
        bail!(
            "Channel '{channel}' cannot be matched for package '{package_id}' in pre-indexed V2 source '{source_name}' because the local source index does not include channel metadata."
        );
    }

    if let Some(version) = requested_version {
        return ordered
            .iter()
            .find(|candidate| candidate.version.eq_ignore_ascii_case(version))
            .cloned()
            .ok_or_else(|| missing_package_version(package_id, source_name, version, requested_channel));
    }

    ordered
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("package had no V2 versions"))
}

fn missing_package_version(
    package_id: &str,
    source_name: &str,
    requested_version: &str,
    requested_channel: Option<&str>,
) -> anyhow::Error {
    anyhow!(MissingPackageVersionError {
        package_id: package_id.to_owned(),
        source_name: source_name.to_owned(),
        requested_version: requested_version.to_owned(),
        requested_channel: requested_channel.map(str::to_owned),
    })
}

fn missing_error_after_open_refresh<T>(error: anyhow::Error, refresh: &PreindexedRefreshOutcome) -> Result<T> {
    if let Some(refresh_error) = refresh.error.as_deref() {
        let missing_error = error.to_string();
        return Err(error).with_context(|| format!("{missing_error} The source refresh also failed: {refresh_error}"));
    }

    Err(error)
}

fn select_rest_version<'a>(
    versions: &'a [VersionKey],
    requested_version: Option<&str>,
    requested_channel: Option<&str>,
    package_id: &str,
    source_name: &str,
) -> Result<&'a VersionKey> {
    if let Some(version) = requested_version {
        let channel = requested_channel.unwrap_or_default();
        return versions
            .iter()
            .find(|candidate| {
                candidate.version.eq_ignore_ascii_case(version)
                    && (channel.is_empty() || candidate.channel.eq_ignore_ascii_case(channel))
            })
            .ok_or_else(|| missing_package_version(package_id, source_name, version, requested_channel));
    }

    if let Some(channel) = requested_channel {
        return versions
            .iter()
            .find(|candidate| candidate.channel.eq_ignore_ascii_case(channel))
            .ok_or_else(|| {
                anyhow!("Channel '{channel}' was not found for package '{package_id}' in source '{source_name}'.")
            });
    }

    versions.first().ok_or_else(|| anyhow!("package had no REST versions"))
}

fn sort_versions_desc(versions: &mut [VersionKey]) {
    versions.sort_by(|left, right| {
        compare_version_and_channel(&right.version, &right.channel, &left.version, &left.channel)
    });
}

fn compare_version_and_channel(
    left_version: &str,
    left_channel: &str,
    right_version: &str,
    right_channel: &str,
) -> Ordering {
    compare_version(left_version, right_version).then_with(|| {
        left_channel
            .to_ascii_lowercase()
            .cmp(&right_channel.to_ascii_lowercase())
    })
}

fn is_unknown_version(version: &str) -> bool {
    version.trim().eq_ignore_ascii_case("Unknown")
}

fn is_latest_version(version: &str) -> bool {
    version.trim().eq_ignore_ascii_case("Latest")
}

/// WinGet's approximate version comparator (`< 1.0`, `> 1.0`). With equal base versions it
/// orders `< 1.0` below `1.0` below `> 1.0` (`Version::ApproximateCompareLessThan`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ApproximateComparator {
    LessThan,
    None,
    GreaterThan,
}

fn split_approximate_version(value: &str) -> (&str, ApproximateComparator) {
    let value = value.trim();
    if let Some(base) = value.strip_prefix('<') {
        (base.trim(), ApproximateComparator::LessThan)
    } else if let Some(base) = value.strip_prefix('>') {
        (base.trim(), ApproximateComparator::GreaterThan)
    } else {
        (value, ApproximateComparator::None)
    }
}

fn compare_version(left: &str, right: &str) -> Ordering {
    let (left_base, left_comparator) = split_approximate_version(left);
    let (right_base, right_comparator) = split_approximate_version(right);
    compare_base_version(left_base, right_base).then(left_comparator.cmp(&right_comparator))
}

fn compare_base_version(left: &str, right: &str) -> Ordering {
    // WinGet sorts `Latest` above every other version and `Unknown` below every known one.
    match (is_latest_version(left), is_latest_version(right)) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Greater,
        (false, true) => return Ordering::Less,
        (false, false) => {}
    }
    match (is_unknown_version(left), is_unknown_version(right)) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Less,
        (false, true) => return Ordering::Greater,
        (false, false) => {}
    }

    let left_parts = tokenize_version(left);
    let right_parts = tokenize_version(right);
    let max_len = left_parts.len().max(right_parts.len());

    for index in 0..max_len {
        let left_part = left_parts.get(index).map(String::as_str).unwrap_or("0");
        let right_part = right_parts.get(index).map(String::as_str).unwrap_or("0");
        // A text token against a number (or a missing part) is a pre-release style suffix,
        // which WinGet ranks below the plain release: "1.0.0" > "1.0.0-rc1", "1.0.1" > "1.0b".
        let ordering = match (is_numeric_token(left_part), is_numeric_token(right_part)) {
            (true, true) => compare_numeric_tokens(left_part, right_part),
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => left_part.to_ascii_lowercase().cmp(&right_part.to_ascii_lowercase()),
        };

        if ordering != Ordering::Equal {
            return ordering;
        }
    }

    Ordering::Equal
}

fn is_numeric_token(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_digit())
}

/// Compares digit runs of any length (no u64 overflow): ignore leading zeros, then the longer
/// run is larger.
fn compare_numeric_tokens(left: &str, right: &str) -> Ordering {
    let left = left.trim_start_matches('0');
    let right = right.trim_start_matches('0');
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

/// Drops a leading non-digit prefix such as the `v` in `v1.2`, as WinGet's `Version::Assign`
/// does: when the first digit comes before the first `.` (or there is no `.`), everything
/// before that digit is trimmed. Versions with no digit at all are left untouched.
fn trim_version_prefix(value: &str) -> &str {
    let value = value.trim();
    match (value.find(|ch: char| ch.is_ascii_digit()), value.find('.')) {
        (Some(digit), Some(split)) if digit < split => &value[digit..],
        (Some(digit), None) => &value[digit..],
        _ => value,
    }
}

fn tokenize_version(value: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut current_is_digit = None;

    for ch in trim_version_prefix(value).chars() {
        if ch == '.' || ch == '-' || ch == '_' || ch == '+' {
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
            current_is_digit = None;
            continue;
        }

        let is_digit = ch.is_ascii_digit();
        match current_is_digit {
            Some(previous) if previous != is_digit => {
                parts.push(std::mem::take(&mut current));
                current.push(ch);
                current_is_digit = Some(is_digit);
            }
            Some(_) => current.push(ch),
            None => {
                current.push(ch);
                current_is_digit = Some(is_digit);
            }
        }
    }

    if !current.is_empty() {
        parts.push(current);
    }

    parts
}

fn verify_hash(expected_hash: &str, bytes: &[u8]) -> Result<()> {
    if !hash_matches(Some(expected_hash), bytes) {
        bail!("downloaded file hash did not match expected SHA256");
    }
    Ok(())
}

/// Chooses the on-disk name of a downloaded installer. A `--rename` value must
/// already be a plain file name. A name taken from the URL is percent-decoded
/// and used only when it is a safe single path segment (otherwise the
/// `<id>.<version>` fallback WinGet uses applies). Either name always receives
/// an extension that matches the installer type so it cannot be launched as
/// something else (or, without one, fail to launch).
fn installer_download_file_name(
    url: &str,
    rename: Option<&str>,
    installer_type: &str,
    manifest: &Manifest,
) -> Result<String> {
    if let Some(rename) = rename {
        if !is_safe_file_name(rename) {
            bail!("Invalid --rename value '{rename}': it must be a plain file name without path separators.");
        }
        return Ok(with_installer_extension(rename.to_owned(), installer_type));
    }

    let path = url.split(['?', '#']).next().unwrap_or_default();
    let segment = path.rsplit('/').next().unwrap_or_default();
    let decoded = percent_decode_url_segment(segment);
    let name = if is_safe_file_name(&decoded) {
        decoded
    } else {
        make_safe_file_name(&format!("{}.{}", manifest.id, manifest.version))
    };
    Ok(with_installer_extension(name, installer_type))
}

fn percent_decode_url_segment(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (
                (bytes[index + 1] as char).to_digit(16),
                (bytes[index + 2] as char).to_digit(16),
            )
        {
            decoded.push(u8::try_from(high * 16 + low).unwrap_or(b'_'));
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).unwrap_or_else(|_| segment.to_owned())
}

const MAX_INSTALLER_FILE_NAME_LENGTH: usize = 200;

fn is_safe_file_name(name: &str) -> bool {
    if name.is_empty()
        || name.chars().count() > MAX_INSTALLER_FILE_NAME_LENGTH
        || name == "."
        || name == ".."
        || name.ends_with(['.', ' '])
        || name.starts_with(' ')
        || name
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
    {
        return false;
    }
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    !is_reserved_windows_device_name(stem)
}

fn is_reserved_windows_device_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.len() == 4
            && upper.as_bytes()[3].is_ascii_digit()
            && upper.as_bytes()[3] != b'0')
}

fn make_safe_file_name(value: &str) -> String {
    let replaced = value
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                ch
            }
        })
        .collect::<String>();
    let trimmed = replaced.trim().trim_end_matches('.').trim_end();
    let truncated = trimmed.chars().take(MAX_INSTALLER_FILE_NAME_LENGTH).collect::<String>();
    if is_safe_file_name(&truncated) {
        truncated
    } else {
        "installer".to_owned()
    }
}

/// Extensions accepted for each installer type; the first one is appended when
/// the name does not already end with an accepted extension.
fn installer_type_extensions(installer_type: &str) -> &'static [&'static str] {
    match installer_type {
        "exe" | "burn" | "inno" | "nullsoft" | "nsis" | "portable" => &[".exe"],
        "msi" | "wix" => &[".msi"],
        "msix" | "appx" => &[".msix", ".msixbundle", ".appx", ".appxbundle"],
        "zip" => &[".zip"],
        _ => &[],
    }
}

fn with_installer_extension(name: String, installer_type: &str) -> String {
    let extensions = installer_type_extensions(installer_type);
    let lower = name.to_ascii_lowercase();
    match extensions.first() {
        Some(default_extension) if !extensions.iter().any(|extension| lower.ends_with(extension)) => {
            format!("{name}{default_extension}")
        }
        _ => name,
    }
}

const MISSING_INSTALLER_HASH_ERROR: &str = "The manifest does not provide an InstallerSha256 for this installer; use --ignore-security-hash to install it anyway.";
const GITHUB_MIRROR_HASH_OVERRIDE_ERROR: &str =
    "--github-mirror cannot be combined with --ignore-security-hash for GitHub release downloads.";

fn effective_installer_download_url(
    url: &str,
    github_mirror: Option<&str>,
    expected_hash: Option<&str>,
    ignore_security_hash: bool,
) -> Result<String> {
    let Some(mirrored_url) = github_mirror_url(github_mirror, url)? else {
        return Ok(url.to_owned());
    };

    if ignore_security_hash {
        bail!(GITHUB_MIRROR_HASH_OVERRIDE_ERROR);
    }
    if expected_hash.is_none() {
        bail!(MISSING_INSTALLER_HASH_ERROR);
    }

    Ok(mirrored_url)
}

fn github_mirror_url(github_mirror: Option<&str>, installer_url: &str) -> Result<Option<String>> {
    let Some(github_mirror) = github_mirror else {
        return Ok(None);
    };
    let mirror = reqwest::Url::parse(github_mirror).context("--github-mirror must be an absolute HTTPS URL prefix")?;
    if mirror.scheme() != "https"
        || mirror.host_str().is_none()
        || !mirror.username().is_empty()
        || mirror.password().is_some()
        || mirror.query().is_some()
        || mirror.fragment().is_some()
    {
        bail!("--github-mirror must be an HTTPS URL prefix without credentials, query, or fragment");
    }

    let installer = reqwest::Url::parse(installer_url).context("invalid installer URL")?;
    if installer.scheme() != "https"
        || !installer
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case("github.com"))
        || !installer.username().is_empty()
        || installer.password().is_some()
    {
        return Ok(None);
    }

    let path_segments: Vec<_> = installer.path().split('/').collect();
    if path_segments.len() < 7
        || !path_segments[1..3].iter().all(|segment| !segment.is_empty())
        || path_segments[3] != "releases"
        || path_segments[4] != "download"
        || !path_segments[5..].iter().all(|segment| !segment.is_empty())
    {
        return Ok(None);
    }

    Ok(Some(format!(
        "{}/{}",
        github_mirror.trim_end_matches('/'),
        installer_url
    )))
}

/// Returns the hash the downloaded installer must match, or `None` when no
/// verification applies (the user overrode it, or an msstore installer has no
/// hash). Like WinGet, every other installer type requires `InstallerSha256`.
fn installer_expected_hash(installer: &Installer, ignore_security_hash: bool) -> Result<Option<&str>> {
    let expected_hash = installer.sha256.as_deref().filter(|value| !value.trim().is_empty());
    if expected_hash.is_some() || ignore_security_hash {
        return Ok(expected_hash);
    }
    if installer
        .installer_type
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case("msstore"))
    {
        return Ok(None);
    }
    bail!(MISSING_INSTALLER_HASH_ERROR)
}

#[cfg(test)]
fn verify_installer_hash(expected_hash: Option<&str>, bytes: &[u8], ignore_security_hash: bool) -> Result<()> {
    if ignore_security_hash {
        return Ok(());
    }
    let Some(expected_hash) = expected_hash.filter(|value| !value.trim().is_empty()) else {
        bail!(MISSING_INSTALLER_HASH_ERROR);
    };

    if !hash_matches(Some(expected_hash), bytes) {
        let actual = sha256_hex(bytes);
        bail!("Installer hash mismatch. Expected: {expected_hash}, Got: {actual}");
    }
    Ok(())
}

fn verify_installer_hash_hex(expected_hash: Option<&str>, actual_hash: &str, ignore_security_hash: bool) -> Result<()> {
    if ignore_security_hash {
        return Ok(());
    }
    let Some(expected_hash) = expected_hash.filter(|value| !value.trim().is_empty()) else {
        bail!(MISSING_INSTALLER_HASH_ERROR);
    };

    if !actual_hash.eq_ignore_ascii_case(expected_hash) {
        bail!("Installer hash mismatch. Expected: {expected_hash}, Got: {actual_hash}");
    }
    Ok(())
}

const INSTALLER_DOWNLOAD_ATTEMPTS: usize = 3;
const INSTALLER_DOWNLOAD_CONNECT_TIMEOUT: StdDuration = StdDuration::from_secs(30);
const INSTALLER_DOWNLOAD_IDLE_TIMEOUT: StdDuration = StdDuration::from_secs(60);
const INSTALLER_DOWNLOAD_TOTAL_TIMEOUT: StdDuration = StdDuration::from_secs(30 * 60);
const INSTALLER_DOWNLOAD_METADATA_INTERVAL: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstallerDownloadMetadata {
    url: String,
    etag: Option<String>,
    last_modified: Option<String>,
    total_length: Option<u64>,
    offset: u64,
}

#[derive(Debug)]
struct DownloadAttempt {
    total_length: Option<u64>,
}

fn load_homebrew_trust_anchor(path: &str) -> Result<reqwest::Certificate> {
    let bytes = fs::read(path).with_context(|| format!("failed to read Homebrew trust anchor {path}"))?;
    let certificate = if bytes.starts_with(b"-----BEGIN CERTIFICATE-----") {
        reqwest::Certificate::from_pem(&bytes)
    } else {
        reqwest::Certificate::from_der(&bytes)
    };
    certificate.with_context(|| format!("invalid Homebrew TLS trust anchor {path}"))
}

fn download_installer_to_file(user_agent: &str, url: &str, dest: &Path, trusted_ca: &[String]) -> Result<String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to create installer download runtime")?;
    runtime.block_on(download_installer_to_file_async(user_agent, url, dest, trusted_ca))
}

async fn download_installer_to_file_async(
    user_agent: &str,
    url: &str,
    dest: &Path,
    trusted_ca: &[String],
) -> Result<String> {
    let part_path = sidecar_path(dest, "part");
    let metadata_path = sidecar_path(dest, "part.json");
    let started_at = Instant::now();
    let mut last_error = None;

    for _attempt in 1..=INSTALLER_DOWNLOAD_ATTEMPTS {
        if started_at.elapsed() >= INSTALLER_DOWNLOAD_TOTAL_TIMEOUT {
            break;
        }

        let remaining = INSTALLER_DOWNLOAD_TOTAL_TIMEOUT
            .checked_sub(started_at.elapsed())
            .unwrap_or_else(|| StdDuration::from_secs(1));
        match try_download_installer_to_part(user_agent, url, &part_path, &metadata_path, remaining, trusted_ca).await {
            Ok(()) => {
                let actual_hash = sha256_file_hex(&part_path)?;
                replace_file(&part_path, dest)?;
                let _ = fs::remove_file(&metadata_path);
                return Ok(actual_hash);
            }
            Err(error) => {
                last_error = Some(error);
            }
        }
    }

    Err(last_error.unwrap_or_else(|| anyhow!("installer download timed out")))
}

async fn try_download_installer_to_part(
    user_agent: &str,
    url: &str,
    part_path: &Path,
    metadata_path: &Path,
    remaining: StdDuration,
    trusted_ca: &[String],
) -> Result<()> {
    let metadata = read_installer_download_metadata(metadata_path, part_path, url)?;
    let mut offset = metadata.as_ref().map_or(0, |metadata| metadata.offset);
    let mut builder = reqwest::Client::builder()
        .user_agent(user_agent)
        // Match WinINet and .NET: redirects must not synthesize a browser Referer.
        .referer(false)
        .connect_timeout(INSTALLER_DOWNLOAD_CONNECT_TIMEOUT)
        .timeout(remaining);
    for anchor in trusted_ca {
        builder = builder.add_root_certificate(load_homebrew_trust_anchor(anchor)?);
    }
    let client = builder.build().context("failed to build installer download client")?;
    let mut request = client.get(url).header(ACCEPT_ENCODING, "identity");

    if offset > 0 {
        request = request.header(RANGE, format!("bytes={offset}-"));
        if let Some(if_range) = metadata.as_ref().and_then(installer_download_if_range) {
            request = request.header(IF_RANGE, if_range);
        }
    }

    let mut response = request.send().await.context("failed to download installer")?;
    let headers = response.headers().clone();
    let status = response.status();
    let attempt = if status == StatusCode::PARTIAL_CONTENT && offset > 0 {
        parse_content_range(headers.get(CONTENT_RANGE), offset)?
    } else if status == StatusCode::OK {
        offset = 0;
        DownloadAttempt {
            total_length: content_length(&headers),
        }
    } else if status == StatusCode::RANGE_NOT_SATISFIABLE {
        let _ = fs::remove_file(part_path);
        let _ = fs::remove_file(metadata_path);
        bail!("installer partial download could not be resumed; retrying from the beginning");
    } else if status.is_success() {
        bail!("unexpected installer download HTTP status {status}");
    } else {
        bail!("Download failed: HTTP {status}");
    };

    if offset == 0 {
        let _ = fs::remove_file(part_path);
    }

    let mut file = if offset == 0 {
        fs::File::create(part_path).with_context(|| format!("failed to create {}", part_path.display()))?
    } else {
        OpenOptions::new()
            .append(true)
            .open(part_path)
            .with_context(|| format!("failed to open {}", part_path.display()))?
    };

    let mut metadata = InstallerDownloadMetadata {
        url: url.to_owned(),
        etag: strong_etag(&headers),
        last_modified: header_string(&headers, LAST_MODIFIED),
        total_length: attempt.total_length,
        offset,
    };
    write_installer_download_metadata(metadata_path, &metadata)?;

    let mut next_metadata_offset = offset.saturating_add(INSTALLER_DOWNLOAD_METADATA_INTERVAL);
    while let Some(chunk) = tokio::time::timeout(INSTALLER_DOWNLOAD_IDLE_TIMEOUT, response.chunk())
        .await
        .context("installer download stalled while waiting for data")?
        .context("failed to read installer response body")?
    {
        file.write_all(&chunk)
            .with_context(|| format!("failed to write {}", part_path.display()))?;
        offset += u64::try_from(chunk.len()).expect("chunk length fits in u64");

        if offset >= next_metadata_offset {
            file.flush()
                .with_context(|| format!("failed to flush {}", part_path.display()))?;
            metadata.offset = offset;
            write_installer_download_metadata(metadata_path, &metadata)?;
            next_metadata_offset = offset.saturating_add(INSTALLER_DOWNLOAD_METADATA_INTERVAL);
        }
    }

    file.flush()
        .with_context(|| format!("failed to flush {}", part_path.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to sync {}", part_path.display()))?;

    if let Some(total_length) = attempt.total_length
        && offset != total_length
    {
        bail!("installer download ended early: received {offset} of {total_length} bytes");
    }

    metadata.offset = offset;
    metadata.total_length = attempt.total_length;
    write_installer_download_metadata(metadata_path, &metadata)?;
    Ok(())
}

fn read_installer_download_metadata(
    metadata_path: &Path,
    part_path: &Path,
    url: &str,
) -> Result<Option<InstallerDownloadMetadata>> {
    let Some(mut metadata) = fs::read(metadata_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<InstallerDownloadMetadata>(&bytes).ok())
    else {
        let _ = fs::remove_file(part_path);
        let _ = fs::remove_file(metadata_path);
        return Ok(None);
    };

    if metadata.url != url || metadata.offset == 0 {
        let _ = fs::remove_file(part_path);
        let _ = fs::remove_file(metadata_path);
        return Ok(None);
    }

    let part_len = fs::metadata(part_path).map(|metadata| metadata.len()).unwrap_or(0);
    metadata.offset = metadata.offset.min(part_len);
    if metadata.offset == 0 {
        let _ = fs::remove_file(part_path);
        let _ = fs::remove_file(metadata_path);
        return Ok(None);
    }

    OpenOptions::new()
        .write(true)
        .open(part_path)
        .with_context(|| format!("failed to open {}", part_path.display()))?
        .set_len(metadata.offset)
        .with_context(|| format!("failed to truncate {}", part_path.display()))?;

    Ok(Some(metadata))
}

fn write_installer_download_metadata(path: &Path, metadata: &InstallerDownloadMetadata) -> Result<()> {
    let bytes = serde_json::to_vec(metadata).context("failed to serialize installer download metadata")?;
    fs::write(path, bytes).with_context(|| format!("failed to write {}", path.display()))
}

fn installer_download_if_range(metadata: &InstallerDownloadMetadata) -> Option<String> {
    metadata
        .etag
        .as_ref()
        .filter(|etag| !etag.starts_with("W/"))
        .cloned()
        .or_else(|| metadata.last_modified.clone())
}

fn parse_content_range(value: Option<&HeaderValue>, expected_start: u64) -> Result<DownloadAttempt> {
    let value = value
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| anyhow!("partial installer response missing Content-Range"))?;
    let range = value
        .strip_prefix("bytes ")
        .ok_or_else(|| anyhow!("unsupported Content-Range value: {value}"))?;
    let (span, total) = range
        .split_once('/')
        .ok_or_else(|| anyhow!("invalid Content-Range value: {value}"))?;
    let (start, _) = span
        .split_once('-')
        .ok_or_else(|| anyhow!("invalid Content-Range byte span: {value}"))?;
    let start = start
        .parse::<u64>()
        .with_context(|| format!("invalid Content-Range start: {value}"))?;
    if start != expected_start {
        bail!("partial installer response started at {start}, expected {expected_start}");
    }
    let total_length = if total == "*" {
        None
    } else {
        Some(
            total
                .parse::<u64>()
                .with_context(|| format!("invalid Content-Range total: {value}"))?,
        )
    };
    Ok(DownloadAttempt { total_length })
}

fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
}

fn strong_etag(headers: &HeaderMap) -> Option<String> {
    header_string(headers, ETAG).filter(|value| !value.starts_with("W/"))
}

fn header_string(headers: &HeaderMap, name: reqwest::header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(".");
    value.push(suffix);
    PathBuf::from(value)
}

fn hash_matches(expected_hash: Option<&str>, bytes: &[u8]) -> bool {
    expected_hash
        .map(|expected| sha256_hex(bytes).eq_ignore_ascii_case(expected))
        .unwrap_or(true)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    sha256_digest_hex(digest)
}

fn sha256_file_hex(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 128 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(sha256_digest_hex(hasher.finalize()))
}

fn sha256_digest_hex(digest: impl AsRef<[u8]>) -> String {
    let digest = digest.as_ref();
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        output.push_str(&format!("{byte:02X}"));
    }
    output
}

fn pins_db_path(app_root: &Path) -> PathBuf {
    if uses_packaged_layout(app_root) {
        app_root.join("pinning.db")
    } else {
        app_root.join("pins.db")
    }
}

/// Creates WinGet's pinning database schema (`PinningIndex` 1.0) when it is
/// missing. WinGet opens `pinning.db` through `SQLiteStorageBase`, which reads
/// `metadata.majorVersion` / `minorVersion`; a file without them is treated as
/// corrupt and deleted, losing every pin. The pin table and its unique index
/// match `Pinning_1_0/PinTable.cpp`.
///
/// WinGet declares `metadata` as `WITHOUT ROWID`, which turso only parses
/// behind an experimental flag (even for `CREATE TABLE IF NOT EXISTS` on an
/// existing table), so a missing table is created as a plain rowid table with
/// the same columns. WinGet only selects and upserts named values in it, which
/// behaves the same. An existing `metadata` table is left untouched.
fn ensure_pin_schema(conn: &Connection) -> Result<()> {
    if !table_exists(conn, "metadata")? {
        execute_batch_sql(
            conn,
            "CREATE TABLE [metadata]([name] TEXT PRIMARY KEY NOT NULL,[value] TEXT NOT NULL);
             INSERT OR IGNORE INTO [metadata] ([name], [value]) VALUES ('majorVersion', '1');
             INSERT OR IGNORE INTO [metadata] ([name], [value]) VALUES ('minorVersion', '0');",
        )?;
    }
    execute_batch_sql(
        conn,
        "CREATE TABLE IF NOT EXISTS pin (package_id TEXT NOT NULL, source_id TEXT NOT NULL, type INT64 NOT NULL, version TEXT NOT NULL);
         CREATE UNIQUE INDEX IF NOT EXISTS pin_index ON pin (package_id, source_id);",
    )
}

fn resolve_pin_type_column(conn: &Connection) -> Result<Option<&'static str>> {
    let mut has_current_column = false;
    let mut has_legacy_column = false;

    for column_name in query_rows(conn, "PRAGMA table_info(pin)", Vec::new(), |row| row_string(row, 1))? {
        match column_name.as_str() {
            "type" => has_current_column = true,
            "pin_type" => has_legacy_column = true,
            _ => {}
        }
    }

    Ok(if has_current_column {
        Some("type")
    } else if has_legacy_column {
        Some("pin_type")
    } else {
        None
    })
}

fn decode_pin_type(pin_type_int: i64) -> PinType {
    match pin_type_int {
        4 => PinType::Blocking,
        3 => PinType::Gating,
        _ => PinType::Pinning,
    }
}

fn prepare_installer_for_execution(installer_path: &Path, installer_type: &str) -> Result<PathBuf> {
    if !(installer_type.eq_ignore_ascii_case("nullsoft") || installer_type.eq_ignore_ascii_case("nsis"))
        || installer_path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
    {
        return Ok(installer_path.to_path_buf());
    }

    // Like WinGet, give the verified NSIS payload an executable extension before ShellExecute.
    let executable_path = installer_path.with_extension("exe");
    replace_file(installer_path, &executable_path).context("failed to prepare NSIS installer for execution")?;
    Ok(executable_path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortableScope {
    User,
    Machine,
}

impl PortableScope {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Machine => "machine",
        }
    }
}

fn resolve_portable_scope(
    requested_scope: Option<&str>,
    installed_scope: Option<&str>,
    manifest_scope: Option<&str>,
) -> Result<PortableScope> {
    let scope = [requested_scope, installed_scope, manifest_scope]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty());
    match scope {
        None => Ok(PortableScope::User),
        Some(value) if value.eq_ignore_ascii_case("user") => Ok(PortableScope::User),
        Some(value) if value.eq_ignore_ascii_case("machine") => Ok(PortableScope::Machine),
        Some(value) => bail!("Unsupported install scope '{value}'."),
    }
}

/// Uses the zip crate's own predicate (`mode & S_IFLNK == S_IFLNK`), which is what
/// `ZipArchive::extract` uses to decide whether to create a symlink. A stricter file-type test
/// (`mode & S_IFMT == S_IFLNK`) lets modes like `0o160777` through and still get extracted as
/// links pointing outside the install directory.
#[cfg(any(windows, test))]
fn zip_entry_is_symlink<R: Read>(entry: &zip::read::ZipFile<'_, R>) -> bool {
    entry.is_symlink()
}

/// A failed dependency must stop the dependent install (as WinGet does). Installer failures come
/// back as `success == false` rather than as errors, so they have to be checked explicitly.
fn ensure_dependency_installed(dependency_id: &str, result: &InstallResult) -> Result<()> {
    if result.success || result.no_op {
        return Ok(());
    }
    bail!(
        "dependency {dependency_id} failed to install (exit code: {})",
        result.exit_code
    )
}

/// The installer type that actually runs: a `zip` whose `NestedInstallerType` is an installer
/// (not `portable`) runs that nested installer, so its exit codes follow the nested type.
fn effective_installer_type(installer: &Installer, installer_type: &str) -> String {
    if installer_type.eq_ignore_ascii_case("zip")
        && let Some(nested) = installer
            .nested_installer_type
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("portable"))
    {
        return nested.to_ascii_lowercase();
    }
    installer_type.to_owned()
}

fn apply_install_scope(request: &InstallRequest, installed_scope: Option<&str>) -> Result<InstallRequest> {
    let mut effective = request.clone();
    let scope = request
        .query
        .install_scope
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| installed_scope.filter(|value| !value.trim().is_empty()));
    effective.query.install_scope = match scope {
        Some(value) => Some(resolve_portable_scope(Some(value), None, None)?.as_str().to_owned()),
        None => None,
    };
    Ok(effective)
}

#[cfg(windows)]
fn program_files_dir() -> Result<PathBuf> {
    known_folder_dir(&windows_sys::Win32::UI::Shell::FOLDERID_ProgramFiles, "Program Files")
}

/// `Program Files (x86)`, where WinGet roots machine-scope x86 portables.
#[cfg(windows)]
fn program_files_x86_dir() -> Result<PathBuf> {
    known_folder_dir(
        &windows_sys::Win32::UI::Shell::FOLDERID_ProgramFilesX86,
        "Program Files (x86)",
    )
}

#[cfg(windows)]
fn known_folder_dir(folder_id: &windows_sys::core::GUID, label: &str) -> Result<PathBuf> {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::SHGetKnownFolderPath;

    struct KnownFolderPath(*mut u16);
    impl Drop for KnownFolderPath {
        fn drop(&mut self) {
            // SAFETY: SHGetKnownFolderPath allocates this pointer with the COM task allocator.
            unsafe { CoTaskMemFree(self.0.cast()) };
        }
    }

    let mut raw = std::ptr::null_mut();
    // SAFETY: The folder ID and output pointer are valid; no user token is required.
    let status = unsafe { SHGetKnownFolderPath(folder_id, 0, std::ptr::null_mut(), &mut raw) };
    let folder = KnownFolderPath(raw);
    if status < 0 {
        bail!("failed to resolve the {label} known folder (HRESULT {status:#x})");
    }
    if folder.0.is_null() {
        bail!("the {label} known folder is unavailable");
    }
    let mut length = 0;
    loop {
        // SAFETY: SHGetKnownFolderPath returns a valid NUL-terminated UTF-16 string.
        let unit = unsafe { folder.0.wrapping_add(length).read() };
        if unit == 0 {
            break;
        }
        length += 1;
    }
    // SAFETY: `length` counts the initialized UTF-16 units before the terminator.
    let wide = unsafe { std::slice::from_raw_parts(folder.0, length) };
    let path = PathBuf::from(OsString::from_wide(wide));
    if !path.is_absolute() {
        bail!("{label} is not an absolute path: {}", path.display());
    }
    Ok(path)
}

#[cfg(windows)]
fn local_app_data_dir() -> Result<PathBuf> {
    dirs::data_local_dir().context("local application data directory is unavailable")
}

#[cfg(windows)]
const MSIEXEC_EXE: &str = "msiexec.exe";
#[cfg(windows)]
const CMD_EXE: &str = "cmd.exe";
#[cfg(windows)]
const WINDOWS_POWERSHELL_EXE: &str = r"WindowsPowerShell\v1.0\powershell.exe";

/// Absolute path of a tool under the Windows system directory (`System32`). Launching
/// msiexec, cmd or powershell by bare name lets ShellExecute / CreateProcess pick up a
/// planted copy from the current or application directory, sometimes elevated; WinGet runs
/// `%windir%\system32\msiexec.exe` for the same reason.
#[cfg(windows)]
fn system_tool_path(relative: &str) -> Result<PathBuf> {
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

    let mut buffer = vec![0u16; 260];
    loop {
        let capacity = u32::try_from(buffer.len()).context("system directory buffer is too large")?;
        // SAFETY: `buffer` is a writable UTF-16 buffer of `capacity` units.
        let length = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), capacity) } as usize;
        if length == 0 {
            return Err(std::io::Error::last_os_error()).context("resolving the Windows system directory");
        }
        if length < buffer.len() {
            buffer.truncate(length);
            break;
        }
        // The buffer was too small; `length` is the required size including the terminator.
        buffer.resize(length, 0);
    }
    let directory = PathBuf::from(OsString::from_wide(&buffer));
    if !directory.is_absolute() {
        bail!("the Windows system directory is not absolute: {}", directory.display());
    }
    Ok(directory.join(relative))
}

#[cfg(windows)]
fn dispatch_installer(
    installer_path: &Path,
    installer_type: &str,
    request: &InstallRequest,
    manifest: &Manifest,
    installer: &Installer,
    warnings: &mut Vec<String>,
) -> Result<i32> {
    match installer_type {
        "msi" | "wix" if should_run_msi_direct(request, installer) => run_msi_direct(
            installer_path,
            &installer_direct_msi_arguments(installer_type, request, manifest, installer_path, installer),
        ),
        "msi" | "wix" => shell_execute_installer(
            &system_tool_path(MSIEXEC_EXE)?,
            &installer_shell_execute_arguments(installer_type, request, manifest, installer_path, installer),
            should_elevate_msi_shell_execute(installer),
        ),
        "msix" | "appx" => {
            use std::process::Command;

            // Pass the path through the environment rather than interpolating it into the
            // script: the file name comes from the manifest URL, and PowerShell treats both
            // ASCII and typographic quotes as string delimiters.
            let mut cmd = Command::new(system_tool_path(WINDOWS_POWERSHELL_EXE)?);
            cmd.arg("-NoProfile")
                .arg("-NonInteractive")
                .arg("-Command")
                .arg(MSIX_INSTALL_SCRIPT)
                .env(MSIX_INSTALL_PATH_ENV, installer_path);
            let status = cmd.status().context("failed to run Add-AppxPackage")?;
            Ok(status.code().unwrap_or(-1))
        }
        "msstore" => run_msstore_installer(request, manifest, installer),
        "zip" => {
            let scope =
                resolve_portable_scope(request.query.install_scope.as_deref(), None, installer.scope.as_deref())?;
            // A `zip` at the top-level installer position is treated as portable when
            // `NestedInstallerType=portable` is specified — that's the shape every
            // portable in the winget catalog uses (e.g. BurntSushi.ripgrep.MSVC).
            // Any other nested type names the installer inside the archive to run.
            if installer
                .nested_installer_type
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case("portable"))
            {
                return install_portable(installer_path, request, manifest, installer, scope, warnings);
            }
            install_nested_archive_installer(installer_path, request, manifest, installer, warnings)
        }
        "portable" => install_portable(
            installer_path,
            request,
            manifest,
            installer,
            resolve_portable_scope(request.query.install_scope.as_deref(), None, installer.scope.as_deref())?,
            warnings,
        ),
        // exe, inno, nullsoft, burn, etc. are launched through ShellExecute so
        // Windows can honor installer manifests and legacy elevation detection.
        _ => shell_execute_installer(
            installer_path,
            &installer_shell_execute_arguments(installer_type, request, manifest, installer_path, installer),
            false,
        ),
    }
}

/// The installer type and archive-relative path of the installer a non-portable `zip` runs.
/// Fails when the manifest does not name one, instead of extracting the archive and reporting
/// success without running anything.
#[cfg(any(windows, test))]
fn nested_archive_installer_target(installer: &Installer) -> Result<(String, String)> {
    let nested_type = installer
        .nested_installer_type
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("the zip installer does not declare a NestedInstallerType"))?
        .to_ascii_lowercase();
    if matches!(nested_type.as_str(), "zip" | "portable" | "msstore") {
        bail!("unsupported NestedInstallerType for a zip installer: {nested_type}");
    }
    let nested_file = installer
        .nested_installer_files
        .first()
        .ok_or_else(|| anyhow!("the zip installer does not declare NestedInstallerFiles"))?;
    // Like WinGet (ArchiveFlow.cpp), only portable archives may name several nested files;
    // silently running the first of several installers would skip the rest.
    if installer.nested_installer_files.len() > 1 {
        bail!("multiple NestedInstallerFiles are not supported for NestedInstallerType {nested_type}");
    }
    let relative = normalize_portable_relative_path(&nested_file.relative_file_path)?;
    Ok((nested_type, relative))
}

/// Runs the installer nested in a `zip` (`NestedInstallerType` exe, msi, inno, …), as WinGet
/// does: the archive is extracted into a fresh temporary directory (never into a shared
/// Programs folder), the `NestedInstallerFiles` entry is dispatched with the nested type and
/// the same manifest switches, and the extracted files are removed afterwards.
#[cfg(windows)]
fn install_nested_archive_installer(
    installer_path: &Path,
    request: &InstallRequest,
    manifest: &Manifest,
    installer: &Installer,
    warnings: &mut Vec<String>,
) -> Result<i32> {
    static NESTED_EXTRACT_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let (nested_type, relative) = nested_archive_installer_target(installer)?;
    let extract_dir = std::env::temp_dir().join("pinget-install").join(format!(
        "extracted-{}-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or_default(),
        NESTED_EXTRACT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    if extract_dir.exists() {
        bail!(
            "temporary extraction directory already exists: {}",
            extract_dir.display()
        );
    }
    fs::create_dir_all(&extract_dir)
        .with_context(|| format!("failed to create extraction directory: {}", extract_dir.display()))?;

    let result = (|| -> Result<i32> {
        let file = fs::File::open(installer_path)
            .with_context(|| format!("failed to open installer zip: {}", installer_path.display()))?;
        let mut archive = ZipArchive::new(file).context("failed to read installer zip")?;
        for index in 0..archive.len() {
            let entry = archive.by_index(index)?;
            if zip_entry_is_symlink(&entry) {
                bail!("installer archive contains a symbolic link: {}", entry.name());
            }
            if entry.enclosed_name().is_none() {
                bail!("installer archive contains an unsafe path: {}", entry.name());
            }
        }
        archive
            .extract(&extract_dir)
            .with_context(|| format!("failed to extract zip into: {}", extract_dir.display()))?;

        let nested_path = safe_portable_path(&extract_dir, &relative)?;
        if !nested_path.is_file() {
            bail!("nested installer '{relative}' is not present in the installer archive");
        }
        let nested_path = prepare_installer_for_execution(&nested_path, &nested_type)?;
        dispatch_installer(&nested_path, &nested_type, request, manifest, installer, warnings)
    })();

    if let Err(error) = fs::remove_dir_all(&extract_dir)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        warnings.push(format!(
            "Could not remove the extracted installer files '{}': {error}",
            extract_dir.display()
        ));
    }
    result
}

#[cfg(any(windows, test))]
fn should_run_msi_direct(request: &InstallRequest, installer: &Installer) -> bool {
    // The direct MSI parser needs individual arguments. Supplied command-line fragments
    // must instead reach msiexec verbatim, including their installer-specific quoting.
    request.mode == InstallerMode::Silent
        && !should_elevate_msi_shell_execute(installer)
        && request.override_args.is_none()
        && request.custom.is_none()
        && [
            &installer.switches.silent,
            &installer.switches.silent_with_progress,
            &installer.switches.interactive,
            &installer.switches.custom,
            &installer.switches.log,
            &installer.switches.install_location,
            &installer.switches.upgrade,
        ]
        .iter()
        .all(|value| value.as_deref().is_none_or(|value| value.trim().is_empty()))
}

#[cfg(windows)]
fn run_msstore_installer(request: &InstallRequest, manifest: &Manifest, installer: &Installer) -> Result<i32> {
    use std::process::Command;

    let product_id = installer
        .msstore_product_identifier
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(&manifest.id);
    let is_machine = request
        .query
        .install_scope
        .as_deref()
        .or(installer.scope.as_deref())
        .is_some_and(|scope| scope.eq_ignore_ascii_case("machine"));
    let is_silent = request.mode == InstallerMode::Silent;
    let script = build_msstore_install_script(product_id, is_machine, is_silent, request.force);
    let args = vec![
        "-NoProfile".to_owned(),
        "-NonInteractive".to_owned(),
        "-Command".to_owned(),
        script,
    ];

    let powershell = system_tool_path(WINDOWS_POWERSHELL_EXE)?;
    if is_machine {
        return shell_execute_installer(&powershell, &join_windows_arguments(&args), true);
    }

    let mut cmd = Command::new(&powershell);
    cmd.args(&args);
    let status = cmd.status().context("failed to run MSStore installer via PowerShell")?;
    Ok(status.code().unwrap_or(-1))
}

#[cfg(windows)]
const MSIX_INSTALL_PATH_ENV: &str = "PINGET_MSIX_INSTALLER_PATH";
#[cfg(windows)]
const MSIX_INSTALL_SCRIPT: &str = "Add-AppxPackage -Path $env:PINGET_MSIX_INSTALLER_PATH";

#[cfg(any(windows, test))]
fn build_msstore_install_script(product_id: &str, is_machine: bool, is_silent: bool, force: bool) -> String {
    let escaped_product_id = product_id.replace('\'', "''");
    let machine_literal = if is_machine { "$true" } else { "$false" };
    let silent_literal = if is_silent { "$true" } else { "$false" };
    let force_literal = if force { "$true" } else { "$false" };

    format!(
        "$ErrorActionPreference = 'Stop'\n\
         $productId = '{escaped_product_id}'\n\
         $isMachine = {machine_literal}\n\
         $isSilent = {silent_literal}\n\
         $force = {force_literal}\n\
         Add-Type -AssemblyName System.Runtime.WindowsRuntime\n\
         $asTaskGeneric = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {{\n\
             $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1'\n\
         }})[0]\n\
         $asTaskProgressGeneric = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {{\n\
             $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperationWithProgress`2'\n\
         }})[0]\n\
         function Await-WinRt($op, [Type]$resultType) {{\n\
             $asTask = $asTaskGeneric.MakeGenericMethod($resultType)\n\
             $task = $asTask.Invoke($null, @($op))\n\
             $task.GetAwaiter().GetResult()\n\
         }}\n\
         function Await-WinRtWithProgress($op, [Type]$resultType, [Type]$progressType) {{\n\
             $asTask = $asTaskProgressGeneric.MakeGenericMethod($resultType, $progressType)\n\
             $task = $asTask.Invoke($null, @($op))\n\
             $task.GetAwaiter().GetResult()\n\
         }}\n\
         $mgr = [Windows.ApplicationModel.Store.Preview.InstallControl.AppInstallManager, Windows.ApplicationModel, ContentType=WindowsRuntime]::new()\n\
         [void][Windows.ApplicationModel.Store.Preview.InstallControl.GetEntitlementResult, Windows.ApplicationModel, ContentType=WindowsRuntime]\n\
         [void][Windows.ApplicationModel.Store.Preview.InstallControl.GetEntitlementStatus, Windows.ApplicationModel, ContentType=WindowsRuntime]\n\
         [void][Windows.ApplicationModel.Store.Preview.InstallControl.AppInstallItem, Windows.ApplicationModel, ContentType=WindowsRuntime]\n\
         [void][Windows.ApplicationModel.Store.Preview.InstallControl.AppInstallState, Windows.ApplicationModel, ContentType=WindowsRuntime]\n\
         [void][Windows.ApplicationModel.Store.Preview.InstallControl.AppInstallationToastNotificationMode, Windows.ApplicationModel, ContentType=WindowsRuntime]\n\
         if (Await-WinRt ($mgr.IsStoreBlockedByPolicyAsync('Microsoft.WindowsStore', 'CN=Microsoft Corporation, O=Microsoft Corporation, L=Redmond, S=Washington, C=US')) ([bool])) {{\n\
             [Console]::Error.WriteLine('The Microsoft Store client is blocked by policy.')\n\
             exit -1978335205\n\
         }}\n\
         if (-not (Await-WinRt ($mgr.GetIsAppAllowedToInstallAsync($productId)) ([bool]))) {{\n\
             [Console]::Error.WriteLine('The Microsoft Store app is blocked by policy.')\n\
             exit -1978335204\n\
         }}\n\
         try {{\n\
             if ($isMachine) {{\n\
                 [void](Await-WinRt ($mgr.GetFreeDeviceEntitlementAsync($productId, '', '')) ([Windows.ApplicationModel.Store.Preview.InstallControl.GetEntitlementResult]))\n\
             }} else {{\n\
                 $entitlement = Await-WinRt ($mgr.GetFreeUserEntitlementAsync($productId, '', '')) ([Windows.ApplicationModel.Store.Preview.InstallControl.GetEntitlementResult])\n\
                 if ($null -eq $entitlement -or $entitlement.Status -eq [Windows.ApplicationModel.Store.Preview.InstallControl.GetEntitlementStatus]::NoStoreAccount) {{\n\
                     [void](Await-WinRt ($mgr.GetFreeDeviceEntitlementAsync($productId, '', '')) ([Windows.ApplicationModel.Store.Preview.InstallControl.GetEntitlementResult]))\n\
                 }}\n\
             }}\n\
         }} catch {{}}\n\
         $options = [Windows.ApplicationModel.Store.Preview.InstallControl.AppInstallOptions, Windows.ApplicationModel, ContentType=WindowsRuntime]::new()\n\
         $options.AllowForcedAppRestart = $force\n\
         if ($isSilent) {{\n\
             $noToast = [Windows.ApplicationModel.Store.Preview.InstallControl.AppInstallationToastNotificationMode]::NoToast\n\
             $options.InstallInProgressToastNotificationMode = $noToast\n\
             $options.CompletedInstallToastNotificationMode = $noToast\n\
         }}\n\
         if ($isMachine) {{\n\
             $options.InstallForAllUsers = $true\n\
         }}\n\
         $itemsType = [System.Collections.Generic.IReadOnlyList[Windows.ApplicationModel.Store.Preview.InstallControl.AppInstallItem]]\n\
         $items = Await-WinRt ($mgr.StartProductInstallAsync($productId, '', 'WinGetCli', '', $options)) $itemsType\n\
         $action = 'None'\n\
         foreach ($item in $items) {{\n\
             $state = $item.GetCurrentStatus().InstallState\n\
             if ($state -eq [Windows.ApplicationModel.Store.Preview.InstallControl.AppInstallState]::Canceled -or\n\
                 $state -eq [Windows.ApplicationModel.Store.Preview.InstallControl.AppInstallState]::Error) {{\n\
                 $action = 'Cancel'\n\
                 break\n\
             }}\n\
             if ($state -eq [Windows.ApplicationModel.Store.Preview.InstallControl.AppInstallState]::Paused -or\n\
                 $state -eq [Windows.ApplicationModel.Store.Preview.InstallControl.AppInstallState]::PausedLowBattery -or\n\
                 $state -eq [Windows.ApplicationModel.Store.Preview.InstallControl.AppInstallState]::PausedWiFiRecommended -or\n\
                 $state -eq [Windows.ApplicationModel.Store.Preview.InstallControl.AppInstallState]::PausedWiFiRequired -or\n\
                 $state -eq [Windows.ApplicationModel.Store.Preview.InstallControl.AppInstallState]::ReadyToDownload) {{\n\
                 $action = 'Restart'\n\
             }}\n\
         }}\n\
         if ($action -eq 'Cancel') {{\n\
             $mgr.Cancel($productId)\n\
             for ($i = 0; $i -lt 50; $i++) {{\n\
                 Start-Sleep -Milliseconds 200\n\
                 $stillPresent = $false\n\
                 foreach ($active in $mgr.AppInstallItems) {{\n\
                     if ($active.ProductId -ieq $productId) {{ $stillPresent = $true; break }}\n\
                 }}\n\
                 if (-not $stillPresent) {{ break }}\n\
             }}\n\
             $items = Await-WinRt ($mgr.StartProductInstallAsync($productId, '', 'WinGetCli', '', $options)) $itemsType\n\
         }} elseif ($action -eq 'Restart') {{\n\
             $mgr.Restart($productId)\n\
             $items = Await-WinRt ($mgr.StartProductInstallAsync($productId, '', 'WinGetCli', '', $options)) $itemsType\n\
         }}\n\
         if ($isSilent) {{\n\
             $noToast = [Windows.ApplicationModel.Store.Preview.InstallControl.AppInstallationToastNotificationMode]::NoToast\n\
             foreach ($item in $items) {{\n\
                 $item.InstallInProgressToastNotificationMode = $noToast\n\
                 $item.CompletedInstallToastNotificationMode = $noToast\n\
             }}\n\
         }}\n\
         $maxProgress = 100 * $items.Count\n\
         $currentProgress = 0\n\
         while ($currentProgress -lt $maxProgress) {{\n\
             $currentProgress = 0\n\
             $allCompleted = $true\n\
             foreach ($item in $items) {{\n\
                 $status = $item.GetCurrentStatus()\n\
                 $currentProgress += [int]$status.PercentComplete\n\
                 if ($status.InstallState -ne [Windows.ApplicationModel.Store.Preview.InstallControl.AppInstallState]::Completed) {{\n\
                     $allCompleted = $false\n\
                 }}\n\
                 $err = $status.ErrorCode\n\
                 if ($null -ne $err -and $err.HResult -lt 0) {{\n\
                     try {{ $mgr.Cancel($productId) }} catch {{}}\n\
                     exit $err.HResult\n\
                 }}\n\
                 if ($status.InstallState -eq [Windows.ApplicationModel.Store.Preview.InstallControl.AppInstallState]::Canceled -or\n\
                     $status.InstallState -eq [Windows.ApplicationModel.Store.Preview.InstallControl.AppInstallState]::Error) {{\n\
                     try {{ $mgr.Cancel($productId) }} catch {{}}\n\
                     exit 1\n\
                 }}\n\
             }}\n\
             if ($allCompleted -or $currentProgress -ge $maxProgress) {{ break }}\n\
             Start-Sleep -Milliseconds 100\n\
         }}\n\
         if ($isMachine) {{\n\
             $pkgMgr = [Windows.Management.Deployment.PackageManager, Windows.Management.Deployment, ContentType=WindowsRuntime]::new()\n\
             [void][Windows.Management.Deployment.DeploymentResult, Windows.Management.Deployment, ContentType=WindowsRuntime]\n\
             [void][Windows.Management.Deployment.DeploymentProgress, Windows.Management.Deployment, ContentType=WindowsRuntime]\n\
             $provisioned = $pkgMgr.FindProvisionedPackages()\n\
             foreach ($item in $items) {{\n\
                 $familyName = $item.PackageFamilyName\n\
                 if ([string]::IsNullOrWhiteSpace($familyName)) {{ continue }}\n\
                 $already = $false\n\
                 foreach ($p in $provisioned) {{\n\
                     if ($p.Id.FamilyName -eq $familyName) {{ $already = $true; break }}\n\
                 }}\n\
                 if (-not $already) {{\n\
                     $provResult = Await-WinRtWithProgress ($pkgMgr.ProvisionPackageForAllUsersAsync($familyName)) ([Windows.Management.Deployment.DeploymentResult]) ([Windows.Management.Deployment.DeploymentProgress])\n\
                     $provErr = $provResult.ExtendedErrorCode\n\
                     if ($null -ne $provErr -and $provErr.HResult -lt 0) {{\n\
                         exit $provErr.HResult\n\
                     }}\n\
                 }}\n\
             }}\n\
         }}\n\
         exit 0"
    )
}

#[cfg(any(windows, test))]
fn should_elevate_msi_shell_execute(installer: &Installer) -> bool {
    installer
        .scope
        .as_deref()
        .is_some_and(|scope| scope.eq_ignore_ascii_case("machine"))
}

#[cfg(windows)]
fn shell_execute_installer(installer_path: &Path, parameters: &str, run_as: bool) -> Result<i32> {
    use std::ffi::OsStr;

    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOW;

    let file = wide_null(installer_path.as_os_str());
    let parameters = wide_null(OsStr::new(parameters));
    let verb = run_as.then(|| wide_null(OsStr::new("runas")));

    // SAFETY: SHELLEXECUTEINFOW is a plain Win32 data structure; zero initialization
    // is the documented starting point before setting cbSize and the fields we use.
    let mut exec_info = unsafe { std::mem::zeroed::<SHELLEXECUTEINFOW>() };
    exec_info.cbSize =
        u32::try_from(std::mem::size_of::<SHELLEXECUTEINFOW>()).expect("SHELLEXECUTEINFOW size fits in u32");
    exec_info.fMask = SEE_MASK_NOCLOSEPROCESS;
    exec_info.lpFile = file.as_ptr();
    exec_info.lpParameters = parameters.as_ptr();
    if let Some(verb) = verb.as_ref() {
        exec_info.lpVerb = verb.as_ptr();
    }
    exec_info.nShow = SW_SHOW;

    // SAFETY: exec_info points to a valid SHELLEXECUTEINFOW whose string pointers
    // reference live, nul-terminated UTF-16 buffers for the duration of the call.
    if unsafe { ShellExecuteExW(&mut exec_info) } == 0 {
        bail!(
            "failed to launch installer through ShellExecute (Win32 error {})",
            // SAFETY: GetLastError reads the calling thread's last-error value.
            unsafe { GetLastError() }
        );
    }

    if exec_info.hProcess.is_null() {
        bail!("ShellExecute did not return an installer process handle");
    }

    // SAFETY: ShellExecuteExW returned a non-null process handle with
    // SEE_MASK_NOCLOSEPROCESS, so waiting on it is valid.
    let wait_result = unsafe { WaitForSingleObject(exec_info.hProcess, INFINITE) };
    if wait_result != WAIT_OBJECT_0 {
        // SAFETY: hProcess is the owned process handle returned by ShellExecuteExW.
        let _ = unsafe { CloseHandle(exec_info.hProcess) };
        bail!("failed while waiting for installer process (Win32 wait result {wait_result})");
    }

    let mut exit_code = 0u32;
    // SAFETY: hProcess is still open and valid, and exit_code points to writable memory.
    let got_exit_code = unsafe { GetExitCodeProcess(exec_info.hProcess, &mut exit_code) };
    // SAFETY: hProcess is the owned process handle returned by ShellExecuteExW.
    let _ = unsafe { CloseHandle(exec_info.hProcess) };
    if got_exit_code == 0 {
        // SAFETY: GetLastError reads the calling thread's last-error value.
        let error = unsafe { GetLastError() };
        bail!("failed to retrieve installer exit code (Win32 error {error})");
    }

    Ok(exit_code.cast_signed())
}

#[cfg(windows)]
fn wide_null(value: &std::ffi::OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn run_msi_direct(installer_path: &Path, args: &[String]) -> Result<i32> {
    use std::ffi::OsStr;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::System::ApplicationInstallationAndServicing::{
        INSTALLUILEVEL_NONE, INSTALLUILEVEL_UACONLY, MsiEnableLogW, MsiInstallProductW, MsiSetInternalUI,
    };

    let parsed = parse_msi_direct_arguments(args)?;
    let package_path = wide_null(installer_path.as_os_str());
    let properties = wide_null(OsStr::new(&parsed.properties));
    let property_ptr = if parsed.properties.is_empty() {
        null()
    } else {
        properties.as_ptr()
    };
    let log_path = parsed.log_path.as_ref().map(|path| wide_null(OsStr::new(path)));

    if let Some(path) = log_path.as_ref() {
        // SAFETY: path is a live, nul-terminated UTF-16 buffer; mode and attributes
        // are parsed from MSI logging switches.
        let result = unsafe { MsiEnableLogW(parsed.log_mode, path.as_ptr(), parsed.log_attributes) };
        if result != 0 {
            bail!("failed to enable MSI logging (Win32 error {result})");
        }
    } else {
        // SAFETY: Passing a null file with mode 0 disables MSI logging.
        let _ = unsafe { MsiEnableLogW(0, null(), 0) };
    }

    let ui_level = if parsed.ui_level == INSTALLUILEVEL_NONE as u32 {
        (INSTALLUILEVEL_NONE | INSTALLUILEVEL_UACONLY) as u32
    } else {
        parsed.ui_level
    };
    // SAFETY: ui_level is composed from documented INSTALLUILEVEL flags; null HWND
    // matches the MsiSetInternalUI contract when no owner window is supplied.
    unsafe { MsiSetInternalUI(ui_level.cast_signed(), null_mut()) };
    // SAFETY: package_path and property_ptr are valid, nul-terminated UTF-16
    // strings (or null for no properties) for the duration of the call.
    let result = unsafe { MsiInstallProductW(package_path.as_ptr(), property_ptr) };
    Ok(result.cast_signed())
}

#[cfg(any(windows, test))]
#[derive(Debug, PartialEq, Eq)]
struct MsiDirectArguments {
    ui_level: u32,
    properties: String,
    log_mode: u32,
    log_path: Option<String>,
    log_attributes: u32,
}

#[cfg(any(windows, test))]
fn parse_msi_direct_arguments(args: &[String]) -> Result<MsiDirectArguments> {
    const INSTALLUILEVEL_DEFAULT: u32 = 1;
    const INSTALLUILEVEL_NONE: u32 = 2;
    const INSTALLUILEVEL_BASIC: u32 = 3;
    const INSTALLUILEVEL_PROGRESSONLY: u32 = 0x40;
    const INSTALLUILEVEL_HIDECANCEL: u32 = 0x20;
    const INSTALLUILEVEL_UACONLY: u32 = 0x100;
    const LOGMODE_DEFAULT: u32 = 1 | 2 | 4 | 16 | 128 | 256 | 512;
    const LOGMODE_ALL: u32 = LOGMODE_DEFAULT | 8 | 1024 | 2048;
    const LOGMODE_VERBOSE: u32 = 4096;
    const LOGMODE_EXTRADEBUG: u32 = 8192;
    const LOGATTR_APPEND: u32 = 1;
    const LOGATTR_FLUSH: u32 = 2;

    let mut parsed = MsiDirectArguments {
        ui_level: INSTALLUILEVEL_DEFAULT,
        properties: String::new(),
        log_mode: 0,
        log_path: None,
        log_attributes: 0,
    };

    let mut index = 0;
    while index < args.len() {
        let token = &args[index];
        if is_msi_switch(token) {
            let option = &token[1..];
            if option.eq_ignore_ascii_case("quiet") {
                parsed.ui_level = INSTALLUILEVEL_NONE | INSTALLUILEVEL_UACONLY;
            } else if option.eq_ignore_ascii_case("passive") {
                parsed.ui_level = INSTALLUILEVEL_BASIC | INSTALLUILEVEL_PROGRESSONLY | INSTALLUILEVEL_HIDECANCEL;
                append_msi_property(&mut parsed.properties, "REBOOTPROMPT=S");
            } else if option.eq_ignore_ascii_case("norestart") {
                append_msi_property(&mut parsed.properties, "REBOOT=ReallySuppress");
            } else if option.eq_ignore_ascii_case("forcerestart") {
                append_msi_property(&mut parsed.properties, "REBOOT=Force");
            } else if option.eq_ignore_ascii_case("promptrestart") {
                append_msi_property(&mut parsed.properties, "REBOOTPROMPT=\"\"");
            } else if option.eq_ignore_ascii_case("log") {
                index += 1;
                let path = args.get(index).ok_or_else(|| anyhow!("MSI /log requires a log path"))?;
                parsed.log_mode = LOGMODE_ALL;
                parsed.log_path = Some(path.clone());
            } else if option.len() == 1 && option.eq_ignore_ascii_case("q") {
                parsed.ui_level = INSTALLUILEVEL_NONE | INSTALLUILEVEL_UACONLY;
            } else if option.starts_with(['q', 'Q']) {
                parsed.ui_level = parse_msi_ui_level(&option[1..])?;
            } else if option.starts_with(['l', 'L']) {
                index += 1;
                let path = args
                    .get(index)
                    .ok_or_else(|| anyhow!("MSI logging switch requires a log path"))?;
                let (mode, attributes) = parse_msi_log_mode(
                    &option[1..],
                    LOGMODE_DEFAULT,
                    LOGMODE_ALL,
                    LOGMODE_VERBOSE,
                    LOGMODE_EXTRADEBUG,
                    LOGATTR_APPEND,
                    LOGATTR_FLUSH,
                )?;
                parsed.log_mode = mode;
                parsed.log_attributes = attributes;
                parsed.log_path = Some(path.clone());
            } else {
                bail!("unsupported MSI switch for direct MSI execution: {token}");
            }
        } else {
            append_msi_property(&mut parsed.properties, &format_msi_property(token)?);
        }
        index += 1;
    }

    Ok(parsed)
}

#[cfg(any(windows, test))]
fn is_msi_switch(token: &str) -> bool {
    token.starts_with('/') || token.starts_with('-')
}

#[cfg(any(windows, test))]
fn append_msi_property(properties: &mut String, property: &str) {
    if !properties.is_empty() {
        properties.push(' ');
    }
    properties.push_str(property);
}

#[cfg(any(windows, test))]
fn format_msi_property(token: &str) -> Result<String> {
    let Some((name, value)) = token.split_once('=') else {
        bail!("invalid MSI property argument: {token}");
    };
    // Like WinGet's ParsePropertyToken: the name starts with a letter, digit, `_` or `%`
    // (environment variable) and runs to the `=`, so names such as `MY.PROP` are valid.
    if !name
        .chars()
        .next()
        .is_some_and(|first| first.is_alphanumeric() || first == '_' || first == '%')
        || name.chars().any(char::is_whitespace)
    {
        bail!("invalid MSI property name: {name}");
    }
    if value.contains(char::is_whitespace) && !(value.starts_with('"') && value.ends_with('"')) {
        Ok(format!("{name}=\"{}\"", value.replace('"', "\"\"")))
    } else {
        Ok(token.to_owned())
    }
}

#[cfg(any(windows, test))]
fn parse_msi_ui_level(modifier: &str) -> Result<u32> {
    const INSTALLUILEVEL_NONE: u32 = 2;
    const INSTALLUILEVEL_BASIC: u32 = 3;
    const INSTALLUILEVEL_REDUCED: u32 = 4;
    const INSTALLUILEVEL_FULL: u32 = 5;
    const INSTALLUILEVEL_ENDDIALOG: u32 = 0x80;
    const INSTALLUILEVEL_PROGRESSONLY: u32 = 0x40;
    const INSTALLUILEVEL_HIDECANCEL: u32 = 0x20;
    const INSTALLUILEVEL_UACONLY: u32 = 0x100;

    let modifier = if modifier.is_empty() { "n" } else { modifier };
    let mut chars = modifier.chars();
    let Some(first) = chars.next() else {
        return Ok(INSTALLUILEVEL_NONE | INSTALLUILEVEL_UACONLY);
    };
    let mut ui_level = match first.to_ascii_lowercase() {
        'f' => INSTALLUILEVEL_FULL,
        'r' => INSTALLUILEVEL_REDUCED,
        'b' => INSTALLUILEVEL_BASIC,
        'n' => INSTALLUILEVEL_NONE,
        '+' => INSTALLUILEVEL_NONE | INSTALLUILEVEL_ENDDIALOG,
        _ => bail!("invalid MSI /q modifier: {modifier}"),
    };

    for ch in chars {
        match ch {
            '+' => ui_level |= INSTALLUILEVEL_ENDDIALOG,
            '-' if ui_level & 0xF == INSTALLUILEVEL_BASIC => ui_level |= INSTALLUILEVEL_PROGRESSONLY,
            '!' if ui_level & 0xF == INSTALLUILEVEL_BASIC => ui_level |= INSTALLUILEVEL_HIDECANCEL,
            '-' | '!' => bail!("MSI /q modifier {ch} is only valid with basic UI"),
            _ => bail!("invalid MSI /q modifier: {modifier}"),
        }
    }

    if ui_level & 0xF == INSTALLUILEVEL_NONE {
        ui_level |= INSTALLUILEVEL_UACONLY;
    }
    Ok(ui_level)
}

#[cfg(any(windows, test))]
#[allow(clippy::too_many_arguments)]
fn parse_msi_log_mode(
    modifier: &str,
    default_mode: u32,
    all_mode: u32,
    verbose: u32,
    extra_debug: u32,
    append: u32,
    flush: u32,
) -> Result<(u32, u32)> {
    let mut mode = 0;
    let mut attributes = 0;
    for ch in modifier.chars() {
        match ch.to_ascii_lowercase() {
            '*' => mode |= all_mode,
            'm' => mode |= 1,
            'e' => mode |= 2,
            'w' => mode |= 4,
            'u' => mode |= 8,
            'i' => mode |= 16,
            'o' => mode |= 128,
            'a' => mode |= 256,
            'r' => mode |= 512,
            'p' => mode |= 1024,
            'c' => mode |= 2048,
            'v' => mode |= verbose,
            'x' => mode |= extra_debug,
            '+' => attributes |= append,
            '!' => attributes |= flush,
            _ => bail!("invalid MSI /l modifier: {modifier}"),
        }
    }
    if mode == 0 {
        mode = default_mode;
    }
    Ok((mode, attributes))
}

#[cfg(not(windows))]
fn dispatch_installer(
    _installer_path: &Path,
    _installer_type: &str,
    _request: &InstallRequest,
    _manifest: &Manifest,
    _installer: &Installer,
    _warnings: &mut Vec<String>,
) -> Result<i32> {
    bail!("Installing packages is only supported on Windows")
}

#[cfg(test)]
fn installer_command_arguments(
    installer_type: &str,
    request: &InstallRequest,
    _manifest: &Manifest,
    installer_path: &Path,
    installer: &Installer,
) -> Vec<String> {
    installer_command_arguments_with_options(installer_type, request, installer_path, installer, true)
}

#[cfg(any(windows, test))]
fn installer_direct_msi_arguments(
    installer_type: &str,
    request: &InstallRequest,
    _manifest: &Manifest,
    installer_path: &Path,
    installer: &Installer,
) -> Vec<String> {
    installer_command_arguments_with_options(installer_type, request, installer_path, installer, false)
}

#[cfg(any(windows, test))]
fn installer_shell_execute_arguments(
    installer_type: &str,
    request: &InstallRequest,
    _manifest: &Manifest,
    installer_path: &Path,
    installer: &Installer,
) -> String {
    installer_argument_parts(installer_type, request, installer_path, installer, true, true).join(" ")
}

#[cfg(any(windows, test))]
fn installer_command_arguments_with_options(
    installer_type: &str,
    request: &InstallRequest,
    installer_path: &Path,
    installer: &Installer,
    include_msi_install_target: bool,
) -> Vec<String> {
    installer_argument_parts(
        installer_type,
        request,
        installer_path,
        installer,
        include_msi_install_target,
        false,
    )
}

#[cfg(any(windows, test))]
fn installer_argument_parts(
    installer_type: &str,
    request: &InstallRequest,
    installer_path: &Path,
    installer: &Installer,
    include_msi_install_target: bool,
    verbatim_switches: bool,
) -> Vec<String> {
    let mut args = Vec::new();
    let append = if verbatim_switches {
        append_raw_switches
    } else {
        append_switches
    };
    // `--override` replaces the installer switches, never the msiexec target: without
    // `/i <package>`, msiexec has nothing to install (WinGet always keeps it).
    if include_msi_install_target && matches!(installer_type, "msi" | "wix") {
        args.push("/i".to_owned());
        let path = installer_path.display().to_string();
        args.push(if verbatim_switches {
            quote_windows_argument(&path)
        } else {
            path
        });
    }

    if let Some(override_args) = request.override_args.as_deref() {
        if verbatim_switches {
            args.push(override_args.to_owned());
        } else {
            args.extend(split_installer_switches(override_args));
        }
        return args;
    }

    if matches!(installer_type, "msix" | "appx" | "zip") {
        return Vec::new();
    }

    // WinGet merges the installer type's default switches into the manifest per switch kind, so
    // the requested mode's own switch (manifest, then type default) wins; the other silent mode's
    // manifest switch is only a fallback for types without defaults (e.g. a generic exe).
    let non_blank = |value: &Option<String>| value.clone().filter(|value| !value.trim().is_empty());
    let (requested, other) = match request.mode {
        InstallerMode::Interactive => (non_blank(&installer.switches.interactive), None),
        InstallerMode::SilentWithProgress => (
            non_blank(&installer.switches.silent_with_progress),
            non_blank(&installer.switches.silent),
        ),
        InstallerMode::Silent => (
            non_blank(&installer.switches.silent),
            non_blank(&installer.switches.silent_with_progress),
        ),
    };

    if let Some(value) = requested {
        append(&mut args, Some(value));
    } else {
        let defaults = default_installer_arguments(installer_type, request.mode);
        if defaults.is_empty()
            && let Some(value) = other
        {
            append(&mut args, Some(value));
        } else {
            args.extend(defaults);
        }
    }

    let log_path = request.log_path.as_ref().map(|path| path.display().to_string());
    let install_path = request.install_location.as_deref();
    append(
        &mut args,
        resolve_template_switch(
            installer.switches.log.as_deref(),
            default_log_switch(installer_type),
            log_path.as_deref(),
            install_path,
        ),
    );
    append(&mut args, installer.switches.custom.clone());
    append(&mut args, request.custom.clone());
    // WinGet appends `Upgrade` after the custom switches when updating an existing installation;
    // the install flow clears it for a fresh install.
    append(&mut args, installer.switches.upgrade.clone());
    // Like WinGet, the InstallLocation switch is only added when `--location` is supplied, even
    // when the manifest's switch has no `<INSTALLPATH>` token.
    if install_path.is_some_and(|path| !path.trim().is_empty()) {
        let append_location = if verbatim_switches {
            append_raw_switches
        } else {
            append_install_location_switch
        };
        append_location(
            &mut args,
            resolve_template_switch(
                installer.switches.install_location.as_deref(),
                default_install_location_switch(installer_type),
                log_path.as_deref(),
                install_path,
            ),
        );
    }
    args
}

#[cfg(any(windows, test))]
fn join_windows_arguments(args: &[String]) -> String {
    args.iter()
        .enumerate()
        .map(|(index, arg)| {
            // A trailing NSIS `/D=` must reach the installer verbatim (no quotes).
            if index + 1 == args.len() && arg.starts_with("/D=") {
                arg.clone()
            } else {
                quote_windows_argument(arg)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(any(windows, test))]
fn quote_windows_argument(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|ch| ch.is_whitespace() || ch == '"') {
        return arg.to_owned();
    }

    let mut quoted = String::from("\"");
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                quoted.push_str(&"\\".repeat(backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                quoted.push_str(&"\\".repeat(backslashes));
                backslashes = 0;
                quoted.push(ch);
            }
        }
    }
    quoted.push_str(&"\\".repeat(backslashes * 2));
    quoted.push('"');
    quoted
}

#[cfg(any(windows, test))]
fn default_installer_arguments(installer_type: &str, mode: InstallerMode) -> Vec<String> {
    match mode {
        InstallerMode::Interactive => Vec::new(),
        InstallerMode::SilentWithProgress => match installer_type {
            "inno" => vec![
                "/SP-".to_owned(),
                "/SILENT".to_owned(),
                "/SUPPRESSMSGBOXES".to_owned(),
                "/NORESTART".to_owned(),
            ],
            "burn" | "wix" | "msi" => vec!["/passive".to_owned(), "/norestart".to_owned()],
            "nullsoft" | "nsis" => vec!["/S".to_owned()],
            // Like WinGet (GetDefaultKnownSwitches), a generic `exe` gets no guessed switches:
            // installers that reject unknown arguments would abort.
            _ => Vec::new(),
        },
        InstallerMode::Silent => match installer_type {
            "inno" => vec![
                "/SP-".to_owned(),
                "/VERYSILENT".to_owned(),
                "/SUPPRESSMSGBOXES".to_owned(),
                "/NORESTART".to_owned(),
            ],
            "burn" | "wix" | "msi" => vec!["/quiet".to_owned(), "/norestart".to_owned()],
            "nullsoft" | "nsis" => vec!["/S".to_owned()],
            _ => Vec::new(),
        },
    }
}

#[cfg(any(windows, test))]
fn default_log_switch(installer_type: &str) -> Option<&'static str> {
    match installer_type {
        "burn" | "wix" | "msi" => Some("/log \"<LOGPATH>\""),
        "inno" => Some("/LOG=\"<LOGPATH>\""),
        _ => None,
    }
}

#[cfg(any(windows, test))]
fn default_install_location_switch(installer_type: &str) -> Option<&'static str> {
    match installer_type {
        "burn" | "wix" | "msi" => Some("TARGETDIR=\"<INSTALLPATH>\""),
        "nullsoft" | "nsis" => Some("/D=<INSTALLPATH>"),
        "inno" => Some("/DIR=\"<INSTALLPATH>\""),
        _ => None,
    }
}

#[cfg(any(windows, test))]
fn resolve_template_switch(
    manifest_value: Option<&str>,
    fallback: Option<&str>,
    log_path: Option<&str>,
    install_path: Option<&str>,
) -> Option<String> {
    let template = manifest_value.filter(|value| !value.trim().is_empty()).or(fallback)?;
    populate_switch_template(template, log_path, install_path)
}

/// Replaces `<LOGPATH>` / `<INSTALLPATH>` (case-insensitively). A switch that
/// contains a token with no supplied value is dropped; a token-less switch is
/// kept as-is.
#[cfg(any(windows, test))]
fn populate_switch_template(template: &str, log_path: Option<&str>, install_path: Option<&str>) -> Option<String> {
    let mut value = template.to_owned();
    for (token, replacement) in [("<LOGPATH>", log_path), ("<INSTALLPATH>", install_path)] {
        if find_ignore_ascii_case(&value, token).is_some() {
            let replacement = replacement.filter(|replacement| !replacement.trim().is_empty())?;
            value = replace_ignore_ascii_case(&value, token, replacement);
        }
    }
    Some(value)
}

#[cfg(any(windows, test))]
fn find_ignore_ascii_case(haystack: &str, needle: &str) -> Option<usize> {
    haystack.to_ascii_lowercase().find(&needle.to_ascii_lowercase())
}

#[cfg(any(windows, test))]
fn replace_ignore_ascii_case(value: &str, token: &str, replacement: &str) -> String {
    let mut result = String::with_capacity(value.len());
    let mut rest = value;
    // ASCII lowercasing keeps byte offsets stable, so indexes map back to `rest`.
    while let Some(index) = find_ignore_ascii_case(rest, token) {
        result.push_str(&rest[..index]);
        result.push_str(replacement);
        rest = &rest[index + token.len()..];
    }
    result.push_str(rest);
    result
}

/// Appends the install-location switch. NSIS requires `/D=<path>` to be the
/// last argument and unquoted even when the path contains spaces, so it is
/// kept as a single argument (see `join_windows_arguments`).
#[cfg(any(windows, test))]
fn append_install_location_switch(args: &mut Vec<String>, value: Option<String>) {
    let Some(value) = value.filter(|value| !value.trim().is_empty()) else {
        return;
    };
    if let Some(directory) = value.trim().strip_prefix("/D=") {
        args.push(format!("/D={}", directory.trim().trim_matches('"')));
    } else {
        args.extend(split_installer_switches(&value));
    }
}

#[cfg(any(windows, test))]
fn append_switches(args: &mut Vec<String>, value: Option<String>) {
    if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
        args.extend(split_installer_switches(&value));
    }
}

#[cfg(any(windows, test))]
fn append_raw_switches(args: &mut Vec<String>, value: Option<String>) {
    if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
        args.push(value);
    }
}

#[cfg(any(windows, test))]
fn split_installer_switches(value: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;

    for ch in value.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }

    if !current.is_empty() {
        args.push(current);
    }

    args
}

/// Runs `uninstall` for each match and reports the first failing exit code, so a
/// later successful version cannot mask an earlier failure under `--all-versions`.
fn uninstall_each_match(
    matches: &[ListMatch],
    all_versions: bool,
    mut uninstall: impl FnMut(&ListMatch) -> Result<i32>,
) -> Result<i32> {
    let mut first_failure = 0;
    for installed in matches {
        let exit_code = uninstall(installed)?;
        if exit_code != 0 {
            if first_failure == 0 {
                first_failure = exit_code;
            }
            if !all_versions {
                break;
            }
        }
    }
    Ok(first_failure)
}

/// Builds the request used by `--uninstall-previous` to remove the installed
/// version that the install flow already located.
fn create_uninstall_previous_request(previous: &ListMatch) -> UninstallRequest {
    let mut request = UninstallRequest::new(PackageQuery {
        id: Some(previous.id.clone()),
        exact: true,
        ..PackageQuery::default()
    });
    request.mode = InstallerMode::Silent;
    request.force = true;
    request
}

fn ensure_previous_version_uninstalled(package_id: &str, exit_code: i32) -> Result<()> {
    if exit_code != 0 {
        bail!("Failed to uninstall the previous version of {package_id} (exit code: {exit_code})");
    }
    Ok(())
}

#[cfg(windows)]
fn uninstall_package(installed: &ListMatch, request: &UninstallRequest, warnings: &mut Vec<String>) -> Result<i32> {
    if request.purge && request.preserve {
        bail!("--purge and --preserve cannot be used together.");
    }

    if installed
        .installer_category
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case("portable"))
    {
        return uninstall_portable(installed, request, warnings);
    }

    if (request.purge || request.preserve) && !request.force {
        bail!("--purge and --preserve are currently only supported for portable packages.");
    }

    if let Some(exit_code) = try_uninstall_arp(installed, request)? {
        return Ok(exit_code);
    }

    if let Some(exit_code) = try_uninstall_msix(installed)? {
        return Ok(exit_code);
    }

    bail!(
        "No uninstall command found for installed package '{}' ({})",
        installed.name,
        installed.local_id
    );
}

/// One registry location to look up for an `ARP\<User|Machine>\<X64|X86>\<subkey>`
/// local id: the hive, whether to use the 32-bit registry view, and the full
/// key path (including the entry's subkey).
#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ArpUninstallKeyCandidate {
    machine: bool,
    wow64_32: bool,
    key_path: String,
}

/// Maps an ARP local id to the exact registry keys it was read from, so
/// uninstall does not pick a same-named entry from another hive or view.
/// Returns `None` when the local id is not a well-formed ARP id.
#[cfg(any(windows, test))]
fn arp_uninstall_key_candidates(local_id: &str) -> Option<Vec<ArpUninstallKeyCandidate>> {
    const UNINSTALL: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";
    const WOW64_UNINSTALL: &str = r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall";

    let (prefix, rest) = local_id.split_once('\\')?;
    if !prefix.eq_ignore_ascii_case("ARP") {
        return None;
    }
    let mut parts = rest.splitn(3, '\\');
    let scope = parts.next()?;
    let arch = parts.next()?;
    let subkey_name = parts.next()?;
    if subkey_name.trim().is_empty() || subkey_name.contains('\\') {
        return None;
    }
    let machine = if scope.eq_ignore_ascii_case("Machine") {
        true
    } else if scope.eq_ignore_ascii_case("User") {
        false
    } else {
        return None;
    };
    let x86 = if arch.eq_ignore_ascii_case("X86") {
        true
    } else if arch.eq_ignore_ascii_case("X64") {
        false
    } else {
        return None;
    };

    let candidate = |wow64_32: bool, root: &str| ArpUninstallKeyCandidate {
        machine,
        wow64_32,
        key_path: format!(r"{root}\{subkey_name}"),
    };
    Some(match (machine, x86) {
        (_, false) => vec![candidate(false, UNINSTALL)],
        (true, true) => vec![candidate(true, UNINSTALL)],
        // HKCU is shared between views; 32-bit user entries live under the
        // explicit WOW6432Node path.
        (false, true) => vec![candidate(false, WOW64_UNINSTALL), candidate(true, UNINSTALL)],
    })
}

/// `cmd.exe` arguments for running an ARP `UninstallString` verbatim: `/S`
/// strips only the outer quotes so the command's own quoting (and characters
/// like parentheses) survive; `/D` skips AutoRun commands.
#[cfg(any(windows, test))]
fn cmd_uninstall_arguments(uninstall_line: &str) -> String {
    format!("/D /S /C \"{uninstall_line}\"")
}

/// The ARP command to run and whether it is the `QuietUninstallString`. Like WinGet's
/// GetUninstallInfo, silent modes prefer `QuietUninstallString` and interactive prefers
/// `UninstallString`, each falling back to the other. A blank value is ignored: cmd.exe would
/// run nothing and exit 0, reporting an uninstall that never happened.
#[cfg(any(windows, test))]
fn select_arp_uninstall_command(
    mode: InstallerMode,
    quiet: Option<String>,
    standard: Option<String>,
) -> Option<(String, bool)> {
    let quiet = quiet
        .filter(|value| !value.trim().is_empty())
        .map(|value| (value, true));
    let standard = standard
        .filter(|value| !value.trim().is_empty())
        .map(|value| (value, false));
    if mode == InstallerMode::Interactive {
        standard.or(quiet)
    } else {
        quiet.or(standard)
    }
}

#[cfg(windows)]
fn try_uninstall_arp(installed: &ListMatch, request: &UninstallRequest) -> Result<Option<i32>> {
    if let Some(candidates) = arp_uninstall_key_candidates(&installed.local_id) {
        for candidate in candidates {
            let root = RegKey::predef(if candidate.machine {
                HKEY_LOCAL_MACHINE
            } else {
                HKEY_CURRENT_USER
            });
            let view = if candidate.wow64_32 {
                KEY_WOW64_32KEY
            } else {
                KEY_WOW64_64KEY
            };
            let Ok(subkey) = root.open_subkey_with_flags(&candidate.key_path, KEY_READ | view) else {
                continue;
            };
            let subkey_name = candidate.key_path.rsplit('\\').next().unwrap_or_default();
            return run_arp_uninstall_entry(installed, request, subkey_name, &subkey).map(Some);
        }
        return Ok(None);
    }

    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);

    let arp_paths = [
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
        r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
    ];

    for root in [&hklm, &hkcu] {
        for arp_path in &arp_paths {
            if let Ok(key) = root.open_subkey(arp_path) {
                for subkey_name in key.enum_keys().filter_map(|k| k.ok()) {
                    if let Ok(subkey) = key.open_subkey(&subkey_name) {
                        let display_name: String = subkey.get_value("DisplayName").unwrap_or_default();
                        let product_code = subkey.get_value::<String, _>("ProductCode").ok();
                        if !registry_entry_matches_installed_package(
                            &subkey_name,
                            &display_name,
                            product_code.as_deref(),
                            installed,
                        ) {
                            continue;
                        }

                        return run_arp_uninstall_entry(installed, request, &subkey_name, &subkey).map(Some);
                    }
                }
            }
        }
    }

    Ok(None)
}

#[cfg(windows)]
fn run_arp_uninstall_entry(
    installed: &ListMatch,
    request: &UninstallRequest,
    subkey_name: &str,
    subkey: &RegKey,
) -> Result<i32> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    let product_code = subkey.get_value::<String, _>("ProductCode").ok();
    if is_msi_arp_entry(read_reg_dword(subkey, "WindowsInstaller"))
        && let Some(exit_code) = try_run_msi_uninstall(installed, subkey_name, product_code.as_deref(), request)?
    {
        return Ok(exit_code);
    }

    let (uninstall_cmd, is_quiet_command) = select_arp_uninstall_command(
        request.mode,
        subkey.get_value::<String, _>("QuietUninstallString").ok(),
        subkey.get_value::<String, _>("UninstallString").ok(),
    )
    .context("No uninstall command found in registry")?;

    if is_winget_uninstall_command(&uninstall_cmd)
        && let Some(exit_code) = try_uninstall_via_winget(installed, request)?
    {
        return Ok(exit_code);
    }

    let log_path = request.log_path.as_ref().map(|value| value.display().to_string());
    let uninstall_line =
        build_uninstall_command_with_mode(&uninstall_cmd, request.mode, is_quiet_command, log_path.as_deref());
    // `UninstallString` is a complete command line and may already contain
    // its own quotes (e.g. `"C:\path with spaces\unins.exe"`). Passing it
    // through Command::arg causes Rust's CRT-style quoting to backslash-escape
    // those embedded quotes (`\"...\"`), which cmd.exe does not understand and
    // rejects with "is not recognized as an internal or external command".
    // `raw_arg` bypasses Rust's automatic quoting so cmd receives the literal
    // command line (see `cmd_uninstall_arguments`).
    let mut cmd = Command::new(system_tool_path(CMD_EXE)?);
    cmd.raw_arg(cmd_uninstall_arguments(&uninstall_line));
    let status = cmd.status().context("failed to run uninstaller")?;
    Ok(status.code().unwrap_or(-1))
}

#[cfg(windows)]
fn try_uninstall_msix(installed: &ListMatch) -> Result<Option<i32>> {
    use std::process::Command;

    if !installed.local_id.starts_with("MSIX\\") && installed.package_family_names.is_empty() {
        return Ok(None);
    }

    let package_full_name = installed.local_id.strip_prefix("MSIX\\");
    let mut cmd = Command::new(system_tool_path(WINDOWS_POWERSHELL_EXE)?);
    cmd.arg("-NoProfile").arg("-Command").arg(build_msix_uninstall_script(
        package_full_name,
        &installed.package_family_names,
    ));
    let status = cmd.status().context("failed to run Remove-AppxPackage")?;
    Ok(Some(status.code().unwrap_or(-1)))
}

#[cfg(windows)]
fn arp_subkey_name(local_id: &str) -> Option<&str> {
    local_id.strip_prefix("ARP\\")?.splitn(3, '\\').nth(2)
}

#[cfg(windows)]
fn registry_entry_matches_installed_package(
    subkey_name: &str,
    display_name: &str,
    product_code: Option<&str>,
    installed: &ListMatch,
) -> bool {
    // An MSIX package has no ARP entry of its own; a same-named ARP entry belongs to another
    // (unpackaged) install, and running its uninstaller would remove the wrong product.
    if installed
        .local_id
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("MSIX\\"))
    {
        return false;
    }

    if let Some(arp_subkey_name) = arp_subkey_name(&installed.local_id)
        && subkey_name.eq_ignore_ascii_case(arp_subkey_name)
    {
        return true;
    }

    if installed.product_codes.iter().any(|code| {
        code.eq_ignore_ascii_case(subkey_name)
            || product_code
                .map(|value| code.eq_ignore_ascii_case(value))
                .unwrap_or(false)
    }) {
        return true;
    }

    display_name.eq_ignore_ascii_case(&installed.name)
}

#[cfg(all(windows, test))]
fn build_uninstall_command(uninstall_cmd: &str, silent: bool, has_quiet_command: bool) -> String {
    build_uninstall_command_with_mode(
        uninstall_cmd,
        if silent {
            InstallerMode::Silent
        } else {
            InstallerMode::Interactive
        },
        has_quiet_command,
        None,
    )
}

#[cfg(windows)]
fn build_uninstall_command_with_mode(
    uninstall_cmd: &str,
    mode: InstallerMode,
    has_quiet_command: bool,
    log_path: Option<&str>,
) -> String {
    let uninstall_cmd = log_path
        .filter(|value| !value.trim().is_empty())
        .map(|value| replace_ignore_ascii_case(uninstall_cmd, "<LOGPATH>", value))
        .unwrap_or_else(|| uninstall_cmd.to_owned());
    if mode == InstallerMode::Interactive || has_quiet_command {
        return uninstall_cmd;
    }

    let lower = uninstall_cmd.to_ascii_lowercase();
    if is_winget_uninstall_command_lower(&lower) {
        return uninstall_cmd;
    }
    if lower.contains("/quiet")
        || lower.contains("/passive")
        || lower.contains("/verysilent")
        || lower.contains("/silent")
        || lower.contains(" /s")
    {
        return uninstall_cmd;
    }

    format!("{uninstall_cmd} /S")
}

#[cfg(windows)]
fn try_uninstall_via_winget(installed: &ListMatch, request: &UninstallRequest) -> Result<Option<i32>> {
    let Some(args) = build_winget_uninstall_arguments(installed, request) else {
        return Ok(None);
    };

    let exit_code = run_winget_uninstall(&args)?;
    if exit_code == WINGET_PACKAGE_NOT_FOUND_EXIT_CODE && request.query.install_scope.is_some() {
        let Some(args_without_scope) = build_winget_uninstall_arguments_with_scope(installed, request, false) else {
            return Ok(Some(exit_code));
        };

        return Ok(Some(run_winget_uninstall(&args_without_scope)?));
    }

    Ok(Some(exit_code))
}

#[cfg(windows)]
fn run_winget_uninstall(args: &[String]) -> Result<i32> {
    use std::process::Command;

    let status = Command::new("winget")
        .args(args)
        .status()
        .context("failed to run delegated winget uninstall")?;
    Ok(status.code().unwrap_or(-1))
}

#[cfg(windows)]
fn build_winget_uninstall_arguments(installed: &ListMatch, request: &UninstallRequest) -> Option<Vec<String>> {
    build_winget_uninstall_arguments_with_scope(installed, request, true)
}

#[cfg(windows)]
fn build_winget_uninstall_arguments_with_scope(
    installed: &ListMatch,
    request: &UninstallRequest,
    include_scope: bool,
) -> Option<Vec<String>> {
    if installed.id.eq_ignore_ascii_case(&installed.local_id) {
        return None;
    }

    let mut args = vec![
        "uninstall".to_owned(),
        "--id".to_owned(),
        installed.id.clone(),
        "--exact".to_owned(),
        "--disable-interactivity".to_owned(),
    ];

    if let Some(source_name) = installed.source_name.as_deref().filter(|value| !value.is_empty()) {
        args.push("--source".to_owned());
        args.push(source_name.to_owned());
    }

    if include_scope && let Some(scope) = request.query.install_scope.as_deref().filter(|value| !value.is_empty()) {
        args.push("--scope".to_owned());
        args.push(scope.to_owned());
    }

    match request.mode {
        InstallerMode::Silent => args.push("--silent".to_owned()),
        // winget's default is silent-with-progress, so an interactive request must say so.
        InstallerMode::Interactive => args.push("--interactive".to_owned()),
        InstallerMode::SilentWithProgress => {}
    }

    Some(args)
}

#[cfg(windows)]
fn is_winget_uninstall_command(command: &str) -> bool {
    is_winget_uninstall_command_lower(&command.to_ascii_lowercase())
}

#[cfg(windows)]
fn is_winget_uninstall_command_lower(command: &str) -> bool {
    command.contains("winget uninstall") || command.contains("winget.exe uninstall")
}

#[cfg(windows)]
fn build_msix_uninstall_script(package_full_name: Option<&str>, package_family_names: &[String]) -> String {
    let full_name_literal = package_full_name
        .map(|value| format!("'{}'", value.replace('\'', "''")))
        .unwrap_or_else(|| "$null".to_owned());
    let family_names_literal = if package_family_names.is_empty() {
        "@()".to_owned()
    } else {
        format!(
            "@({})",
            package_family_names
                .iter()
                .map(|value| format!("'{}'", value.replace('\'', "''")))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };

    format!(
        "$fullName = {full_name_literal}; \
         $familyNames = {family_names_literal}; \
         $targets = Get-AppxPackage | Where-Object {{ \
         (($fullName -ne $null) -and $_.PackageFullName -eq $fullName) -or \
         ($familyNames.Count -gt 0 -and ($familyNames -contains $_.PackageFamilyName)) }}; \
         if (-not $targets) {{ exit 1 }}; \
         $targets | Remove-AppxPackage"
    )
}

/// The product code to repair with msiexec when the installed package is a Windows Installer
/// (MSI/WiX) ARP entry, or None when repair has to fall back to reinstalling.
fn msi_repair_product_code(installed: &ListMatch) -> Option<String> {
    if !installed
        .installer_category
        .as_deref()
        .is_some_and(|category| category.eq_ignore_ascii_case("msi"))
    {
        return None;
    }
    // The installed scan records the ARP subkey name (the ProductCode for MSI entries) too.
    installed
        .product_codes
        .iter()
        .map(|code| code.trim())
        .find(|code| code.len() > 2 && code.starts_with('{') && code.ends_with('}'))
        .map(str::to_owned)
}

/// `msiexec` arguments for repairing an installed product, matching WinGet's
/// GetMsiExecRepairArgs (`/f` defaults to `omus`) plus pinget's `--log` support.
#[cfg_attr(not(windows), allow(dead_code))]
fn build_msi_repair_arguments(product_code: &str, mode: InstallerMode, log_path: Option<&Path>) -> Vec<String> {
    let mut args = vec!["/f".to_owned(), product_code.to_owned()];
    match mode {
        InstallerMode::Interactive => {}
        InstallerMode::SilentWithProgress => args.extend(["/passive".to_owned(), "/norestart".to_owned()]),
        InstallerMode::Silent => args.extend(["/quiet".to_owned(), "/norestart".to_owned()]),
    }
    if let Some(log_path) = log_path {
        args.push("/log".to_owned());
        args.push(log_path.display().to_string());
    }
    args
}

#[cfg(windows)]
fn run_msi_repair(product_code: &str, request: &RepairRequest) -> Result<i32> {
    use std::process::Command;

    let status = Command::new(system_tool_path(MSIEXEC_EXE)?)
        .args(build_msi_repair_arguments(
            product_code,
            request.mode,
            request.log_path.as_deref(),
        ))
        .status()
        .context("failed to run msiexec repair")?;
    Ok(status.code().unwrap_or(-1))
}

#[cfg(not(windows))]
fn run_msi_repair(_product_code: &str, _request: &RepairRequest) -> Result<i32> {
    bail!("Repairing packages is only supported on Windows")
}

#[cfg(any(windows, test))]
fn is_msi_arp_entry(windows_installer: Option<u32>) -> bool {
    windows_installer == Some(1)
}

#[cfg(windows)]
fn try_run_msi_uninstall(
    installed: &ListMatch,
    subkey_name: &str,
    product_code: Option<&str>,
    request: &UninstallRequest,
) -> Result<Option<i32>> {
    use std::process::Command;

    let uninstall_code = installed
        .product_codes
        .iter()
        .map(String::as_str)
        .chain(product_code)
        .chain(Some(subkey_name))
        .find(|value| is_product_code_like(value));

    let Some(uninstall_code) = uninstall_code else {
        return Ok(None);
    };

    let mut cmd = Command::new(system_tool_path(MSIEXEC_EXE)?);
    cmd.arg("/x").arg(uninstall_code);
    match request.mode {
        InstallerMode::Interactive => {}
        InstallerMode::SilentWithProgress => {
            cmd.arg("/passive").arg("/norestart");
        }
        InstallerMode::Silent => {
            cmd.arg("/quiet").arg("/norestart");
        }
    }
    if let Some(log_path) = &request.log_path {
        cmd.arg("/log").arg(log_path);
    }

    let status = cmd.status().context("failed to run msiexec uninstall")?;
    Ok(Some(status.code().unwrap_or(-1)))
}

#[cfg(windows)]
fn uninstall_portable(installed: &ListMatch, request: &UninstallRequest, warnings: &mut Vec<String>) -> Result<i32> {
    let (existing_entry, recorded_links, directory_on_path) = match read_portable_entry_for_installed(installed)? {
        Some(record) => (
            Some(record.entry),
            record.symlinks,
            record.install_directory_added_to_path,
        ),
        None => (None, Vec::new(), false),
    };
    let known_symlink = existing_entry
        .as_ref()
        .and_then(|entry| entry.portable_symlink_full_path.as_ref())
        .map(|path| path.to_string_lossy().to_string());

    // Like WinGet (PortableInstaller.cpp Uninstall), a package whose install location is
    // unknown or already gone is still unregistered: there are no files left to remove.
    let Some(location) = installed
        .install_location
        .as_deref()
        .filter(|location| !location.trim().is_empty())
    else {
        try_remove_portable_symlinks(
            known_symlink.as_deref().map(Path::new),
            None,
            installed_portable_scope(installed)?,
            warnings,
        );
        if let Err(error) = remove_portable_registry_entry(installed) {
            warnings.push(format!("Could not remove the portable registry entry: {error:#}"));
        }
        return Ok(0);
    };

    let path = Path::new(location);
    // `--preserve` keeps the package files, but like WinGet the package is still
    // unregistered: its command links and ARP entry are removed below.
    let removed = if request.preserve {
        true
    } else if path.is_dir() {
        remove_portable_directory(path, existing_entry.as_ref(), request.purge, warnings)?;
        true
    } else if path.is_file() {
        fs::remove_file(path)?;
        true
    } else {
        // The directory is already gone; only the registration is left to remove.
        fs::symlink_metadata(path).is_err()
    };

    if removed || request.force {
        // Once the files are gone (or the user forced past missing files), drop
        // the symlink shims and ARP entry too so the package fully disappears.
        let scope = installed_portable_scope(installed)?;
        if is_owned_portable_directory(
            true,
            existing_entry
                .as_ref()
                .and_then(|entry| entry.install_location.as_deref()),
            path,
        )? {
            remove_recorded_portable_links(&recorded_links, path, scope, warnings);
        }
        let boundary = portable_link_target_boundary(existing_entry.as_ref(), Some(path))?;
        try_remove_portable_symlinks(
            known_symlink.as_deref().map(Path::new),
            boundary.as_deref(),
            scope,
            warnings,
        );
        if directory_on_path
            && path.is_absolute()
            && let Err(error) = try_remove_directory_from_path(scope, path, warnings)
        {
            warnings.push(format!(
                "Could not remove the portable install directory from PATH: {error:#}"
            ));
        }
        if let Err(error) = remove_portable_registry_entry(installed) {
            warnings.push(format!("Could not remove the portable registry entry: {error:#}"));
        }
        return Ok(0);
    }

    bail!("Portable package location not found: {location}")
}

/// Removes every command link the package recorded (one per nested file), as long as it
/// still points into the package's install location.
#[cfg(windows)]
fn remove_recorded_portable_links(
    links: &[PathBuf],
    install_location: &Path,
    scope: PortableScope,
    warnings: &mut Vec<String>,
) {
    if links.is_empty() {
        return;
    }
    let links_root = match winget_links_dir(scope) {
        Ok(path) => path,
        Err(error) => {
            warnings.push(format!("Could not locate the portable links directory: {error:#}"));
            return;
        }
    };
    for link in links {
        if let Err(error) = remove_owned_portable_link(link, &links_root, Some(install_location)) {
            warnings.push(format!("Could not remove the portable command link: {error:#}"));
        }
    }
}

/// Removes a portable package's files from `path`. Like WinGet (PortableInstaller.cpp
/// RemoveInstallDirectory), only the files the package installed are deleted; a directory the
/// package created is then removed only when nothing else is left in it, and is deleted with
/// everything in it only with `--purge`. User data (settings, logs) written next to the
/// binary survives a normal uninstall.
#[cfg(windows)]
fn remove_portable_directory(
    path: &Path,
    entry: Option<&ExistingPortableEntry>,
    purge: bool,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let matches_location =
        is_owned_portable_directory(true, entry.and_then(|entry| entry.install_location.as_deref()), path)?;
    let directory_created = matches_location && entry.and_then(|entry| entry.install_directory_created) == Some(1);
    if directory_created && purge {
        ensure_not_portable_reparse_point(path)?;
        fs::remove_dir_all(path)?;
        return Ok(());
    }

    if let Some(files) = entry
        .filter(|_| matches_location)
        .and_then(|entry| entry.files.as_deref())
    {
        let directories = entry.and_then(|entry| entry.directories.as_deref()).unwrap_or_default();
        remove_tracked_portable_files(path, files, directories)?;
    } else {
        if matches_location
            && let Some(target) = entry
                .and_then(|entry| entry.portable_target_full_path.as_deref())
                .filter(|target| target.is_absolute())
            && let Some(relative) = portable_relative_target(path, target)?
        {
            remove_tracked_portable_files(path, &[relative], &[])?;
        }
        if !directory_created {
            warnings.push(format!(
                "The portable directory '{}' was preserved because complete file ownership information is unavailable; remove any remaining package files manually.",
                path.display()
            ));
        }
    }

    if directory_created {
        ensure_not_portable_reparse_point(path)?;
        let empty = fs::read_dir(path)
            .with_context(|| format!("reading {}", path.display()))?
            .next()
            .transpose()?
            .is_none();
        if empty {
            fs::remove_dir(path).with_context(|| format!("removing {}", path.display()))?;
        } else {
            warnings.push(format!(
                "Files remain in the portable install directory '{}'; they were preserved. Use --purge to remove them.",
                path.display()
            ));
        }
    }
    Ok(())
}

#[cfg(windows)]
fn read_portable_entry_for_installed(installed: &ListMatch) -> Result<Option<ExistingPortableRecord>> {
    // Same exact keys as ARP uninstall (including `ARP\User\X86`'s WOW6432Node lookup).
    let Some(candidates) = arp_uninstall_key_candidates(&installed.local_id) else {
        return Ok(None);
    };
    for candidate in candidates {
        let subkey = match arp_candidate_root(&candidate)
            .open_subkey_with_flags(&candidate.key_path, KEY_READ | arp_candidate_view(&candidate))
        {
            Ok(subkey) => subkey,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).context("reading the portable registry entry"),
        };
        let subkey_name = candidate.key_path.rsplit('\\').next().unwrap_or_default();
        let entry = portable_entry_from_registry(&subkey, subkey_name.to_owned());
        return Ok(Some(ExistingPortableRecord {
            symlinks: portable_symlinks_from_registry(&subkey, &entry),
            entry,
            registry_32: candidate.machine && candidate.wow64_32,
            install_directory_added_to_path: portable_install_directory_added_to_path(&subkey),
        }));
    }
    Ok(None)
}

#[cfg(windows)]
fn arp_candidate_root(candidate: &ArpUninstallKeyCandidate) -> RegKey {
    RegKey::predef(if candidate.machine {
        HKEY_LOCAL_MACHINE
    } else {
        HKEY_CURRENT_USER
    })
}

#[cfg(windows)]
fn arp_candidate_view(candidate: &ArpUninstallKeyCandidate) -> u32 {
    if candidate.wow64_32 {
        KEY_WOW64_32KEY
    } else {
        KEY_WOW64_64KEY
    }
}

#[cfg(windows)]
fn installed_portable_scope(installed: &ListMatch) -> Result<PortableScope> {
    let mut parts = installed.local_id.split('\\');
    let prefix = parts.next().unwrap_or("");
    let scope = parts.next().unwrap_or("");
    if prefix.eq_ignore_ascii_case("ARP") && scope.eq_ignore_ascii_case("Machine") {
        return Ok(PortableScope::Machine);
    }
    if prefix.eq_ignore_ascii_case("ARP") && scope.eq_ignore_ascii_case("User") {
        return Ok(PortableScope::User);
    }
    resolve_portable_scope(None, installed.scope.as_deref(), None)
}

#[cfg(windows)]
fn try_remove_portable_symlinks(
    known_symlink: Option<&Path>,
    target_boundary: Option<&Path>,
    scope: PortableScope,
    warnings: &mut Vec<String>,
) {
    let links_root = match winget_links_dir(scope) {
        Ok(path) => path,
        Err(error) => {
            warnings.push(format!("Could not locate the portable links directory: {error:#}"));
            return;
        }
    };
    remove_portable_links_in_directory(known_symlink, target_boundary, &links_root, warnings);
}

#[cfg(windows)]
fn remove_portable_links_in_directory(
    known_symlink: Option<&Path>,
    target_boundary: Option<&Path>,
    links_root: &Path,
    warnings: &mut Vec<String>,
) {
    if let Err(error) = ensure_not_portable_reparse_point(links_root) {
        warnings.push(format!("Could not scan the portable links directory: {error:#}"));
        return;
    }
    if let Some(link) = known_symlink
        && let Err(error) = remove_owned_portable_link(link, links_root, target_boundary)
    {
        warnings.push(format!("Could not remove the portable command link: {error:#}"));
    }
    let Some(boundary) = target_boundary else { return };
    let entries = match fs::read_dir(links_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            warnings.push(format!("Could not scan the portable links directory: {error}"));
            return;
        }
    };
    for entry in entries {
        let result = (|| -> Result<()> {
            let path = entry?.path();
            if !fs::symlink_metadata(&path)?.file_type().is_symlink() {
                return Ok(());
            }
            let target = fs::read_link(&path)?;
            let target = if target.is_absolute() {
                target
            } else {
                links_root.join(target)
            };
            if path_starts_with_case_insensitive(
                &normalized_absolute_path(&target)?,
                &normalized_absolute_path(boundary)?,
            )? {
                remove_owned_portable_link(&path, links_root, Some(boundary))?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            warnings.push(format!(
                "Could not inspect or remove a portable command link: {error:#}"
            ));
        }
    }
}

#[cfg(windows)]
fn portable_case_insensitive_equal(left: &std::ffi::OsStr, right: &std::ffi::OsStr) -> Result<bool> {
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};

    let left: Vec<u16> = left.encode_wide().collect();
    let right: Vec<u16> = right.encode_wide().collect();
    if left.is_empty() || right.is_empty() {
        return Ok(left.is_empty() && right.is_empty());
    }
    let left_len = i32::try_from(left.len()).context("portable path is too long to compare")?;
    let right_len = i32::try_from(right.len()).context("portable path is too long to compare")?;
    // SAFETY: Both pointers reference initialized UTF-16 buffers of the lengths passed to Windows.
    let comparison = unsafe { CompareStringOrdinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1) };
    if comparison == 0 {
        return Err(std::io::Error::last_os_error()).context("comparing portable paths");
    }
    Ok(comparison == CSTR_EQUAL)
}

/// Compares path components rather than string prefixes so sibling paths do not overlap.
#[cfg(windows)]
fn path_starts_with_case_insensitive(child: &Path, parent: &Path) -> Result<bool> {
    let mut child_components = child.components();
    let mut parent_components = parent.components().peekable();
    if parent_components.peek().is_none() {
        return Ok(false);
    }
    for parent_component in parent_components {
        let Some(child_component) = child_components.next() else {
            return Ok(false);
        };
        if !portable_case_insensitive_equal(child_component.as_os_str(), parent_component.as_os_str())? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(windows)]
fn remove_portable_registry_entry(installed: &ListMatch) -> Result<()> {
    // Same exact keys as ARP uninstall (including `ARP\User\X86`'s WOW6432Node
    // lookup); the entry that was read, the first existing candidate, is removed.
    let Some(candidates) = arp_uninstall_key_candidates(&installed.local_id) else {
        bail!("the exact portable registry key is unavailable");
    };

    for candidate in candidates {
        let Some((parent_path, name)) = candidate.key_path.rsplit_once('\\') else {
            continue;
        };
        let view = arp_candidate_view(&candidate);
        let parent =
            match arp_candidate_root(&candidate).open_subkey_with_flags(parent_path, KEY_READ | KEY_WRITE | view) {
                Ok(parent) => parent,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error).context("opening the portable uninstall registry key for removal"),
            };
        match parent.open_subkey_with_flags(name, KEY_READ | view) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).context("opening the portable uninstall registry entry for removal"),
        }
        if let Err(error) = parent.delete_subkey_all(name)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error).context("deleting the portable uninstall registry entry");
        }
        return Ok(());
    }
    Ok(())
}

#[cfg(windows)]
fn is_product_code_like(value: &str) -> bool {
    value.starts_with('{') && value.ends_with('}')
}

#[cfg(not(windows))]
fn uninstall_package(_installed: &ListMatch, _request: &UninstallRequest, _warnings: &mut Vec<String>) -> Result<i32> {
    bail!("Uninstalling packages is only supported on Windows")
}

/// Installs (or upgrades) a portable WinGet package.
///
/// Handles both `InstallerType: portable` (single binary download) and
/// `InstallerType: zip` with `NestedInstallerType: portable` (zip containing
/// the binary at a relative path), which is the shape every portable in the
/// community winget catalog uses today.
///
/// Behavior matches winget's portable workflow closely enough that the resulting
/// scoped ARP entry is recognized by `winget list` and by pinget's own list view:
/// - Resolves the target install directory in this priority order:
///   1. `request.install_location` if provided (passed for upgrades)
///   2. Existing `InstallLocation` from the registry ARP entry (so upgrades
///      with no explicit location still preserve the user's custom path)
///   3. WinGet's default portable root for the selected scope
/// - On upgrade, removes only the files the previous version installed (its
///   tracked file list) that the new version no longer ships, so files the
///   user added to the directory survive, as with WinGet.
/// - Extracts the zip (or copies the standalone binary), creates a command
///   link for every nested file (or the standalone binary), then writes the
///   ARP registry entry that `winget list` and pinget's
///   `collect_uninstall_view` both read from.
#[cfg(windows)]
fn install_portable(
    installer_path: &Path,
    request: &InstallRequest,
    manifest: &Manifest,
    installer: &Installer,
    scope: PortableScope,
    warnings: &mut Vec<String>,
) -> Result<i32> {
    let source_identifier = portable_install_source_identifier(request);
    let x86_machine_layout = portable_uses_x86_machine_layout(scope, installer);
    let (existing_entry, previous_links, registry_32, previous_directory_on_path) =
        match read_existing_portable_entry(&manifest.id, scope)? {
            // Upgrade in place: keep the registry view the existing entry lives in.
            Some(record) => (
                Some(record.entry),
                record.symlinks,
                record.registry_32,
                record.install_directory_added_to_path,
            ),
            None => (None, Vec::new(), x86_machine_layout, false),
        };
    // Reuse the existing subkey name on upgrade so we don't orphan the prior
    // entry by writing to a different one.
    let subkey_name = existing_entry
        .as_ref()
        .map(|entry| entry.subkey_name.clone())
        .unwrap_or_else(|| portable_subkey_name(&manifest.id, &source_identifier));
    if subkey_name.contains(['\\', '/']) || normalize_portable_relative_path(&subkey_name)? != subkey_name {
        bail!("invalid portable package identifier: {subkey_name}");
    }

    if request
        .install_location
        .as_deref()
        .is_none_or(|value| value.trim().is_empty())
        && let Some(previous_location) = existing_entry
            .as_ref()
            .and_then(|entry| entry.install_location.as_deref())
            .filter(|path| !path.as_os_str().is_empty())
        && !previous_location.is_absolute()
    {
        bail!("the previous portable install location is relative; specify an absolute install location");
    }
    let target_dir = normalized_absolute_path(&resolve_portable_install_location(
        request,
        &existing_entry,
        &subkey_name,
        scope,
        x86_machine_layout,
    )?)?;

    // A directory we created on a previous install (InstallDirectoryCreated=1)
    // is ours to remove on uninstall; the files in it are still only removed
    // when we tracked them, so user data in it survives upgrades.
    let prev_dir_created = is_owned_portable_directory(
        existing_entry
            .as_ref()
            .and_then(|entry| entry.install_directory_created)
            == Some(1),
        existing_entry
            .as_ref()
            .and_then(|entry| entry.install_location.as_deref()),
        &target_dir,
    )?;
    let dir_existed = target_dir.is_dir();
    let installer_type = installer.installer_type.as_deref().unwrap_or("");
    let is_zip = installer_type.eq_ignore_ascii_case("zip");
    let payload = read_portable_payload(installer_path, is_zip)?;
    let standalone_file_name = installer_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("portable installer has no valid filename"))?;
    let links = determine_portable_links(installer, is_zip, request.rename.as_deref(), Some(standalone_file_name))?;
    // Every nested file the manifest names must ship in the archive, not just the first.
    for path in links.iter().filter_map(|link| link.relative_path.as_deref()) {
        if !payload.files.iter().any(|file| file.eq_ignore_ascii_case(path)) {
            bail!("portable target '{path}' is not present in the installer archive");
        }
    }
    let nested_path = links.iter().find_map(|link| link.relative_path.clone());
    let same_existing_location = is_owned_portable_directory(
        true,
        existing_entry
            .as_ref()
            .and_then(|entry| entry.install_location.as_deref()),
        &target_dir,
    )?;
    let mut previous_files = if same_existing_location {
        existing_entry
            .as_ref()
            .and_then(|entry| entry.files.clone())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let previous_directories = if same_existing_location {
        existing_entry
            .as_ref()
            .and_then(|entry| entry.directories.clone())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if same_existing_location && existing_entry.as_ref().is_some_and(|entry| entry.files.is_none()) {
        if let Some(target) = existing_entry
            .as_ref()
            .and_then(|entry| entry.portable_target_full_path.as_deref())
            .filter(|target| target.is_absolute())
            && let Some(relative) = portable_relative_target(&target_dir, target)?
        {
            previous_files.push(relative);
        }
        warnings.push(
            "The previous portable install did not track all files; unrecognized files in its existing directory will be preserved."
                .to_owned(),
        );
    }
    let created_directories = plan_portable_payload(
        &payload,
        &target_dir,
        prev_dir_created,
        &previous_files,
        &previous_directories,
    )?;
    if prev_dir_created
        && path_starts_with_case_insensitive(
            &normalized_absolute_path(installer_path)?,
            &normalized_absolute_path(&target_dir)?,
        )?
    {
        bail!("the portable installer is inside the directory that would be cleaned");
    }

    fs::create_dir_all(&target_dir)
        .with_context(|| format!("failed to create portable install directory: {}", target_dir.display()))?;
    // The "we created it" flag stays sticky across upgrades — if a previous
    // install marked it created, it still counts as created by us even when
    // the dir already existed this round.
    let install_directory_created = !dir_existed || prev_dir_created;

    let placed = (|| -> Result<PathBuf> {
        if is_zip {
            let file = fs::File::open(installer_path)
                .with_context(|| format!("failed to open installer zip: {}", installer_path.display()))?;
            let mut archive = ZipArchive::new(file).context("failed to read installer zip")?;
            archive
                .extract(&target_dir)
                .with_context(|| format!("failed to extract zip into: {}", target_dir.display()))?;
            // For nested-portable zips the binary lives at the RelativeFilePath the
            // manifest declares. We record the first one as TargetFullPath so
            // winget's portable uninstall workflow can identify which file to remove.
            Ok(nested_path
                .as_deref()
                .map(|path| target_dir.join(path))
                .unwrap_or_else(|| target_dir.clone()))
        } else {
            // Standalone portable: copy the downloaded file into target_dir under
            // its original (URL-derived) name; like WinGet, `--rename` names the
            // command alias, not the binary.
            let copied = target_dir.join(standalone_file_name);
            fs::copy(installer_path, &copied)
                .with_context(|| format!("failed to copy portable binary into: {}", target_dir.display()))?;
            Ok(copied)
        }
    })();
    let portable_target_full_path = match placed {
        Ok(path) => path,
        Err(error) => {
            // Like WinGet (PortableFlow.cpp PortableInstallImpl), a failed fresh install is
            // rolled back instead of leaving a partial payload behind.
            if existing_entry.is_none() {
                rollback_failed_portable_install(&target_dir, dir_existed, &payload, &created_directories, warnings);
            }
            return Err(error);
        }
    };

    if same_existing_location {
        remove_obsolete_portable_files(&target_dir, &payload, &previous_files, &previous_directories)?;
    }
    let created_directories = retained_portable_directories(&target_dir, &payload, created_directories);

    // Create a Links\<alias>.exe shim for every command so users can invoke
    // the portable from any shell, matching winget's portable workflow.
    // Failures are non-fatal — when the user lacks SeCreateSymbolicLink (no
    // Developer Mode, not admin) we still leave the package installed.
    let mut symlinks = Vec::new();
    for link in &links {
        let target = link
            .relative_path
            .as_deref()
            .map(|path| target_dir.join(path))
            .unwrap_or_else(|| portable_target_full_path.clone());
        match try_create_portable_symlink(&target, &link.alias, scope, existing_entry.as_ref(), &previous_links) {
            Ok(path) => symlinks.push(path),
            Err(error) => warnings.push(format!(
                "Could not create the portable command link '{}': {error:#}",
                link.alias
            )),
        }
    }
    let symlink_full_path = symlinks.first().cloned();

    for previous in &previous_links {
        let mut kept = false;
        for new in &symlinks {
            if paths_equal_case_insensitive(previous, new)? {
                kept = true;
                break;
            }
        }
        if kept {
            continue;
        }
        let result = winget_links_dir(scope).and_then(|links_dir| {
            let boundary = existing_entry
                .as_ref()
                .and_then(|entry| entry.install_location.as_deref())
                .filter(|location| location.is_absolute());
            remove_owned_portable_link(previous, &links_dir, boundary)
        });
        if let Err(error) = result {
            warnings.push(format!(
                "Could not remove the previous portable command link: {error:#}"
            ));
        }
    }

    // Add the scope's links directory to PATH when a command link exists.
    if symlink_full_path.is_some()
        && let Err(error) = try_add_links_dir_to_path(scope, warnings)
    {
        warnings.push(format!("Could not add the portable links directory to PATH: {error:#}"));
    }

    write_portable_arp_entry(
        &PortableArpEntry {
            subkey_name: &subkey_name,
            install_location: &target_dir,
            portable_target_full_path: &portable_target_full_path,
            portable_symlink_full_path: symlink_full_path.as_deref(),
            symlinks: &symlinks,
            install_directory_created,
            // An install directory WinGet put on PATH stays there while the package lives in it.
            install_directory_added_to_path: same_existing_location && previous_directory_on_path,
            files: &payload.files,
            directories: &created_directories,
            source_identifier: &source_identifier,
            registry_32,
            manifest,
            installer,
        },
        scope,
    )?;

    cleanup_previous_portable_install(existing_entry.as_ref(), &target_dir, warnings);
    Ok(0)
}

/// Removes what a failed fresh portable install placed: the whole directory when the install
/// created it, otherwise only the payload files and directories, which did not exist before
/// (`plan_portable_payload` refuses conflicts with existing files).
#[cfg(windows)]
fn rollback_failed_portable_install(
    target_dir: &Path,
    dir_existed: bool,
    payload: &PortablePayload,
    created_directories: &[String],
    warnings: &mut Vec<String>,
) {
    let result = if dir_existed {
        remove_tracked_portable_files(target_dir, &payload.files, created_directories)
    } else {
        ensure_not_portable_reparse_point(target_dir)
            .and_then(|()| fs::remove_dir_all(target_dir).with_context(|| format!("removing {}", target_dir.display())))
    };
    if let Err(error) = result {
        warnings.push(format!(
            "Could not roll back the failed portable install in '{}': {error:#}",
            target_dir.display()
        ));
    }
}

#[cfg(windows)]
fn cleanup_previous_portable_install(
    previous: Option<&ExistingPortableEntry>,
    current_location: &Path,
    warnings: &mut Vec<String>,
) {
    let Some(old_location) = previous.and_then(|entry| entry.install_location.as_deref()) else {
        return;
    };
    if !old_location.is_absolute() {
        warnings.push(format!(
            "The previous portable directory '{}' is relative and was preserved; remove any remaining package files manually.",
            old_location.display()
        ));
        return;
    }
    let result = (|| -> Result<()> {
        if paths_equal_case_insensitive(old_location, current_location)? || !old_location.is_dir() {
            return Ok(());
        }
        let old_path = normalized_absolute_path(old_location)?;
        let new_path = normalized_absolute_path(current_location)?;
        if path_starts_with_case_insensitive(&old_path, &new_path)?
            || path_starts_with_case_insensitive(&new_path, &old_path)?
        {
            warnings.push(format!(
                "The previous portable directory '{}' overlaps the new location and was preserved; remove any remaining package files manually.",
                old_location.display()
            ));
            return Ok(());
        }
        remove_portable_directory(old_location, previous, false, warnings)
    })();
    if let Err(error) = result {
        warnings.push(format!(
            "Could not clean the previous portable directory '{}': {error:#}",
            old_location.display()
        ));
    }
}

#[cfg(any(windows, test))]
struct PortablePayload {
    files: Vec<String>,
    directories: Vec<String>,
}

#[cfg(any(windows, test))]
fn read_portable_payload(installer_path: &Path, is_zip: bool) -> Result<PortablePayload> {
    let mut files = BTreeMap::<String, String>::new();
    let mut directories = BTreeMap::<String, String>::new();
    let mut add_path = |path: &str, is_directory: bool| -> Result<()> {
        let normalized = normalize_portable_relative_path(path)?;
        if is_directory {
            directories.insert(normalized.to_lowercase(), normalized.clone());
        } else if files.insert(normalized.to_lowercase(), normalized.clone()).is_some() {
            bail!("the portable installer contains duplicate files: {normalized}");
        }
        let mut parent = normalized.as_str();
        while let Some((prefix, _)) = parent.rsplit_once('\\') {
            directories.insert(prefix.to_lowercase(), prefix.to_owned());
            parent = prefix;
        }
        Ok(())
    };

    if is_zip {
        let file = fs::File::open(installer_path)
            .with_context(|| format!("opening installer zip {}", installer_path.display()))?;
        let mut archive = ZipArchive::new(file).context("reading installer zip")?;
        for index in 0..archive.len() {
            let entry = archive.by_index(index)?;
            if zip_entry_is_symlink(&entry) {
                bail!("portable installer contains a symbolic link: {}", entry.name());
            }
            let name = entry.name();
            let is_directory = name.ends_with(['/', '\\']);
            let name = name.trim_end_matches(['/', '\\']);
            if is_directory && name == "." {
                continue;
            }
            add_path(name, is_directory)?;
        }
    } else {
        let name = installer_path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| anyhow!("portable installer has no valid filename"))?;
        add_path(name, false)?;
    }

    if files.is_empty() {
        bail!("the portable installer contains no files");
    }
    if files.keys().any(|path| directories.contains_key(path)) {
        bail!("the portable installer contains conflicting file and directory paths");
    }
    Ok(PortablePayload {
        files: files.into_values().collect(),
        directories: directories.into_values().collect(),
    })
}

#[cfg(any(windows, test))]
fn plan_portable_payload(
    payload: &PortablePayload,
    target_dir: &Path,
    directory_owned: bool,
    previous_files: &[String],
    previous_directories: &[String],
) -> Result<Vec<String>> {
    let previous_file_set: HashSet<String> = previous_files
        .iter()
        .map(|path| normalize_portable_relative_path(path).map(|path| path.to_lowercase()))
        .collect::<Result<_>>()?;
    for relative_path in &payload.files {
        let destination = safe_portable_path(target_dir, relative_path)?;
        if !directory_owned && destination.is_dir() {
            bail!(
                "portable file conflicts with an existing directory: {}",
                destination.display()
            );
        }
        if !directory_owned && destination.exists() && !previous_file_set.contains(&relative_path.to_lowercase()) {
            bail!(
                "portable file conflicts with an existing file: {}",
                destination.display()
            );
        }
    }
    let mut created_directories: BTreeMap<String, String> = previous_directories
        .iter()
        .map(|path| normalize_portable_relative_path(path).map(|path| (path.to_lowercase(), path)))
        .collect::<Result<_>>()?;
    for relative_path in &payload.directories {
        let directory = safe_portable_path(target_dir, relative_path)?;
        if !directory_owned && directory.is_file() {
            bail!(
                "portable directory conflicts with an existing file: {}",
                directory.display()
            );
        }
        if !directory.is_dir() {
            created_directories.insert(relative_path.to_lowercase(), relative_path.clone());
        }
    }
    Ok(created_directories.into_values().collect())
}

#[cfg(any(windows, test))]
fn normalize_portable_relative_path(path: &str) -> Result<String> {
    if path.trim().is_empty() || path.starts_with(['/', '\\']) || path.contains(':') {
        bail!("invalid portable relative path: {path}");
    }
    let normalized = path.replace('/', "\\");
    let parts: Vec<&str> = normalized
        .split('\\')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.is_empty()
        || parts.iter().any(|part| {
            *part == ".."
                || part.ends_with([' ', '.'])
                || part
                    .chars()
                    .any(|ch| ch <= '\u{1f}' || matches!(ch, '<' | '>' | '"' | '|' | '?' | '*'))
                || is_reserved_portable_name(part)
        })
    {
        bail!("invalid portable relative path: {path}");
    }
    Ok(parts.join("\\"))
}

#[cfg(any(windows, test))]
fn is_reserved_portable_name(part: &str) -> bool {
    let name = part.split('.').next().unwrap_or_default().to_ascii_uppercase();
    if matches!(name.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    // COM1-9 / LPT1-9, and (like WinGet's MakeSuitablePathPart) the superscript-digit
    // forms COM¹ COM² COM³ / LPT¹ LPT² LPT³, which Windows also reserves as devices.
    let Some(suffix) = name.strip_prefix("COM").or_else(|| name.strip_prefix("LPT")) else {
        return false;
    };
    let mut chars = suffix.chars();
    matches!(
        (chars.next(), chars.next()),
        (Some('1'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None)
    )
}

#[cfg(windows)]
fn portable_relative_target(root: &Path, target: &Path) -> Result<Option<String>> {
    let root = normalized_absolute_path(root)?;
    let target = normalized_absolute_path(target)?;
    if !path_starts_with_case_insensitive(&target, &root)? {
        bail!(
            "portable target is outside the installation directory: {}",
            target.display()
        );
    }
    let relative: PathBuf = target.components().skip(root.components().count()).collect();
    if relative.as_os_str().is_empty() {
        return Ok(None);
    }
    normalize_portable_relative_path(&relative.to_string_lossy()).map(Some)
}

#[cfg(any(windows, test))]
fn safe_portable_path(root: &Path, relative_path: &str) -> Result<PathBuf> {
    let normalized = normalize_portable_relative_path(relative_path)?;
    let mut current = root.to_path_buf();
    for component in std::iter::once("").chain(normalized.split('\\')) {
        if !component.is_empty() {
            current.push(component);
        }
        ensure_not_portable_reparse_point(&current)?;
    }
    Ok(current)
}

#[cfg(any(windows, test))]
fn ensure_not_portable_reparse_point(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            #[cfg(windows)]
            let is_reparse = {
                use std::os::windows::fs::MetadataExt;
                metadata.file_attributes() & 0x400 != 0
            };
            #[cfg(not(windows))]
            let is_reparse = metadata.file_type().is_symlink();
            if is_reparse {
                bail!(
                    "portable path contains a symbolic link or reparse point: {}",
                    path.display()
                );
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("examining {}", path.display())),
    }
    Ok(())
}

/// After a portable upgrade extracted the new payload into the same directory, removes what the
/// previous version installed (its tracked files and created directories) that the new version
/// no longer ships. Like WinGet, nothing else is touched, so files the user added survive.
#[cfg(any(windows, test))]
fn remove_obsolete_portable_files(
    target_dir: &Path,
    payload: &PortablePayload,
    previous_files: &[String],
    previous_directories: &[String],
) -> Result<()> {
    let current_files: HashSet<String> = payload.files.iter().map(|path| path.to_lowercase()).collect();
    let current_directories: HashSet<String> = payload.directories.iter().map(|path| path.to_lowercase()).collect();
    let obsolete_files: Vec<String> = previous_files
        .iter()
        .filter(|file| !current_files.contains(&file.to_lowercase()))
        .cloned()
        .collect();
    let obsolete_directories: Vec<String> = previous_directories
        .iter()
        .filter(|directory| !current_directories.contains(&directory.to_lowercase()))
        .cloned()
        .collect();
    remove_tracked_portable_files(target_dir, &obsolete_files, &obsolete_directories)
}

/// The created directories to record in `PingetPortableDirectories` after an
/// install or upgrade: the planned list minus obsolete directories that are no
/// longer on disk (removed by [`remove_obsolete_portable_files`]). Tracking a
/// removed directory would let a later upgrade or uninstall claim, and delete,
/// a directory the user creates with the same name. An obsolete directory kept
/// because it still holds files stays tracked.
#[cfg(any(windows, test))]
fn retained_portable_directories(
    target_dir: &Path,
    payload: &PortablePayload,
    created_directories: Vec<String>,
) -> Vec<String> {
    let current_directories: HashSet<String> = payload.directories.iter().map(|path| path.to_lowercase()).collect();
    created_directories
        .into_iter()
        .filter(|directory| {
            current_directories.contains(&directory.to_lowercase())
                || safe_portable_path(target_dir, directory).is_ok_and(|path| path.is_dir())
        })
        .collect()
}

#[cfg(any(windows, test))]
fn remove_tracked_portable_files(root: &Path, files: &[String], directories: &[String]) -> Result<()> {
    let file_paths = files
        .iter()
        .map(|path| safe_portable_path(root, path))
        .collect::<Result<Vec<_>>>()?;
    let mut directory_paths = directories
        .iter()
        .map(|path| safe_portable_path(root, path))
        .collect::<Result<Vec<_>>>()?;
    directory_paths.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for path in &file_paths {
        if path.is_dir() {
            bail!("tracked portable file is now a directory: {}", path.display());
        }
    }
    for path in &file_paths {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("removing {}", path.display())),
        }
    }
    for path in &directory_paths {
        match fs::read_dir(path) {
            Ok(mut entries) => {
                if entries.next().transpose()?.is_none() {
                    fs::remove_dir(path).with_context(|| format!("removing {}", path.display()))?;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }
    Ok(())
}

#[cfg(windows)]
struct PortableArpEntry<'a> {
    subkey_name: &'a str,
    install_location: &'a Path,
    portable_target_full_path: &'a Path,
    portable_symlink_full_path: Option<&'a Path>,
    symlinks: &'a [PathBuf],
    install_directory_created: bool,
    install_directory_added_to_path: bool,
    files: &'a [String],
    directories: &'a [String],
    source_identifier: &'a str,
    registry_32: bool,
    manifest: &'a Manifest,
    installer: &'a Installer,
}

/// One `Links\<alias>.exe` command link a portable install creates.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct PortableCommandLink {
    /// Link name without the `.exe` the link always gets.
    alias: String,
    /// Archive-relative path of the linked nested file; `None` links the standalone binary.
    relative_path: Option<String>,
}

/// The command links of a portable install, as WinGet resolves them (PortableFlow.cpp
/// GetDesiredStateForPortableInstall): an archive links every `NestedInstallerFiles` entry,
/// named by its `PortableCommandAlias` or else its file name; a standalone binary gets one
/// link named by `--rename`, else `Commands[0]`, else its own file name.
#[cfg(any(windows, test))]
fn determine_portable_links(
    installer: &Installer,
    is_archive: bool,
    rename: Option<&str>,
    standalone_file_name: Option<&str>,
) -> Result<Vec<PortableCommandLink>> {
    let non_empty = |value: &str| -> Option<String> {
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    };
    if is_archive {
        // Like WinGet (ArchiveFlow.cpp EnsureValidNestedInstallerMetadataForArchiveInstall), an
        // archive portable must name its files; otherwise nothing would be linked or tracked.
        if installer.nested_installer_files.is_empty() {
            bail!("the portable archive does not declare NestedInstallerFiles");
        }
        return installer
            .nested_installer_files
            .iter()
            .map(|file| {
                let relative = normalize_portable_relative_path(&file.relative_file_path)?;
                let alias = file
                    .portable_command_alias
                    .as_deref()
                    .and_then(non_empty)
                    .unwrap_or_else(|| relative.rsplit('\\').next().unwrap_or(&relative).to_owned());
                Ok(PortableCommandLink {
                    alias: portable_link_alias(&alias),
                    relative_path: Some(relative),
                })
            })
            .collect();
    }
    let alias = rename
        .and_then(non_empty)
        .or_else(|| installer.commands.first().and_then(|command| non_empty(command)))
        .or_else(|| standalone_file_name.and_then(non_empty));
    Ok(alias
        .map(|alias| PortableCommandLink {
            alias: portable_link_alias(&alias),
            relative_path: None,
        })
        .into_iter()
        .collect())
}

/// Links are always `<alias>.exe`; like WinGet's AppendExtension, an alias that already ends in
/// `.exe` does not get a second one.
#[cfg(any(windows, test))]
fn portable_link_alias(alias: &str) -> String {
    alias
        .len()
        .checked_sub(4)
        .and_then(|split| Some((alias.get(..split)?, alias.get(split..)?)))
        .filter(|(stem, extension)| !stem.is_empty() && extension.eq_ignore_ascii_case(".exe"))
        .map_or_else(|| alias.to_owned(), |(stem, _)| stem.to_owned())
}

/// The primary (first) command alias of a portable installer.
#[cfg(test)]
#[cfg_attr(not(windows), allow(dead_code))]
fn determine_portable_alias(installer: &Installer) -> Option<String> {
    determine_portable_links(installer, !installer.nested_installer_files.is_empty(), None, None)
        .ok()?
        .into_iter()
        .next()
        .map(|link| link.alias)
}

#[cfg(windows)]
fn winget_links_dir(scope: PortableScope) -> Result<PathBuf> {
    match scope {
        PortableScope::User => Ok(local_app_data_dir()?.join("Microsoft").join("WinGet").join("Links")),
        PortableScope::Machine => Ok(program_files_dir()?.join("WinGet").join("Links")),
    }
}

#[cfg(windows)]
fn try_create_portable_symlink(
    target: &Path,
    alias: &str,
    scope: PortableScope,
    existing_entry: Option<&ExistingPortableEntry>,
    previous_links: &[PathBuf],
) -> Result<PathBuf> {
    use std::os::windows::fs::symlink_file;
    let links_dir = winget_links_dir(scope)?;
    fs::create_dir_all(&links_dir).with_context(|| format!("creating {}", links_dir.display()))?;
    ensure_not_portable_reparse_point(&links_dir)?;
    if alias.contains(['\\', '/']) || normalize_portable_relative_path(alias)? != alias {
        bail!("invalid portable command alias: {alias}");
    }
    let link_path = links_dir.join(format!("{alias}.exe"));

    if link_path.symlink_metadata().is_ok() {
        let mut owned = false;
        for previous in previous_links {
            if paths_equal_case_insensitive(&link_path, previous)? {
                owned = true;
                break;
            }
        }
        if !owned {
            bail!("the portable command link already exists: {}", link_path.display());
        }
        // A link this package recorded: it must still point into the previous install.
        let boundary = existing_entry
            .and_then(|entry| entry.install_location.as_deref())
            .filter(|location| location.is_absolute());
        remove_owned_portable_link(&link_path, &links_dir, boundary)?;
    }

    symlink_file(target, &link_path).with_context(|| format!("linking {}", link_path.display()))?;
    Ok(link_path)
}

#[cfg(windows)]
fn normalized_absolute_path(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    bail!("path escapes its root: {}", path.display());
                }
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    Ok(normalized)
}

#[cfg(windows)]
fn paths_equal_case_insensitive(left: &Path, right: &Path) -> Result<bool> {
    let left = normalized_absolute_path(left)?;
    let right = normalized_absolute_path(right)?;
    portable_case_insensitive_equal(left.as_os_str(), right.as_os_str())
}

#[cfg(windows)]
fn remove_owned_portable_link(link: &Path, links_root: &Path, install_location: Option<&Path>) -> Result<bool> {
    let root = normalized_absolute_path(links_root)?;
    ensure_not_portable_reparse_point(&root)?;
    let link = normalized_absolute_path(link)?;
    let parent = link
        .parent()
        .ok_or_else(|| anyhow!("portable command link has no parent"))?;
    if !paths_equal_case_insensitive(parent, &root)? {
        bail!(
            "portable command link is outside the links directory: {}",
            link.display()
        );
    }
    match fs::symlink_metadata(&link) {
        Ok(metadata) if !metadata.file_type().is_symlink() => {
            bail!("portable command link is not a symbolic link: {}", link.display());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("examining {}", link.display())),
    }
    let target = fs::read_link(&link).with_context(|| format!("reading {}", link.display()))?;
    let target = if target.is_absolute() {
        target
    } else {
        root.join(target)
    };
    let target = normalized_absolute_path(&target)?;
    let Some(install_location) = install_location else {
        bail!("portable command link ownership cannot be verified: {}", link.display());
    };
    let install_location = normalized_absolute_path(install_location)?;
    if !path_starts_with_case_insensitive(&target, &install_location)? {
        bail!(
            "portable command link points outside the installation: {}",
            link.display()
        );
    }
    fs::remove_file(&link).with_context(|| format!("removing {}", link.display()))?;
    Ok(true)
}

#[cfg(windows)]
fn portable_link_target_boundary(
    entry: Option<&ExistingPortableEntry>,
    location: Option<&Path>,
) -> Result<Option<PathBuf>> {
    let (Some(entry), Some(location)) = (entry, location) else {
        return Ok(None);
    };
    if !is_owned_portable_directory(true, entry.install_location.as_deref(), location)? {
        return Ok(None);
    }
    if entry.install_directory_created == Some(1) {
        return Ok(Some(location.to_path_buf()));
    }
    let Some(target) = entry.portable_target_full_path.as_deref() else {
        return Ok(None);
    };
    if !target.is_absolute() {
        return Ok(None);
    }
    let target = normalized_absolute_path(target)?;
    let location = normalized_absolute_path(location)?;
    if !paths_equal_case_insensitive(&target, &location)? && path_starts_with_case_insensitive(&target, &location)? {
        Ok(Some(target))
    } else {
        Ok(None)
    }
}

#[cfg(windows)]
fn append_portable_links_path(existing: &str, links_dir: &str, expand: impl Fn(&str) -> String) -> Option<String> {
    let normalize = |value: &str| value.trim_end_matches(['\\', '/']).to_lowercase();
    let normalized_links = normalize(links_dir);
    if existing.split(';').any(|component| {
        let expanded = expand(component.trim().trim_matches('"'));
        normalize(&expanded) == normalized_links
    }) {
        return None;
    }
    if existing.is_empty() {
        Some(links_dir.to_owned())
    } else if existing.ends_with(';') {
        Some(format!("{existing}{links_dir}"))
    } else {
        Some(format!("{existing};{links_dir}"))
    }
}

#[cfg(windows)]
fn expand_environment_path(value: &str) -> String {
    let mut expanded = String::new();
    let mut remaining = value;
    while let Some((before, after_start)) = remaining.split_once('%') {
        expanded.push_str(before);
        let Some((name, after_end)) = after_start.split_once('%') else {
            expanded.push('%');
            expanded.push_str(after_start);
            return expanded;
        };
        match std::env::var(name) {
            Ok(value) => expanded.push_str(&value),
            Err(_) => {
                expanded.push('%');
                expanded.push_str(name);
                expanded.push('%');
            }
        }
        remaining = after_end;
    }
    expanded.push_str(remaining);
    expanded
}

#[cfg(windows)]
fn try_add_links_dir_to_path(scope: PortableScope, warnings: &mut Vec<String>) -> Result<bool> {
    let links_dir = winget_links_dir(scope)?;
    let links_str = links_dir.to_string_lossy().to_string();

    let (hive, key_path) = match scope {
        PortableScope::User => (RegKey::predef(HKEY_CURRENT_USER), r"Environment"),
        PortableScope::Machine => (
            RegKey::predef(HKEY_LOCAL_MACHINE),
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ),
    };
    let env_key = hive
        .open_subkey_with_flags(key_path, KEY_READ | KEY_WRITE)
        .with_context(|| format!("opening the {scope:?} environment registry key"))?;
    let existing = match env_key.get_raw_value("Path") {
        Ok(raw) => Some(raw),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("reading the PATH registry value"),
    };
    let Some(update) = prepare_portable_path_update(existing, &links_str, expand_environment_path)? else {
        return Ok(false);
    };
    env_key
        .set_raw_value("Path", &update)
        .context("writing the PATH registry value")?;
    if let Err(error) = broadcast_environment_change() {
        warnings.push(format!(
            "PATH was updated, but the environment-change notification failed: {error:#}"
        ));
    }
    Ok(true)
}

#[cfg(windows)]
fn prepare_portable_path_update(
    existing: Option<winreg::reg_value::RegValue>,
    links_dir: &str,
    expand: impl Fn(&str) -> String,
) -> Result<Option<winreg::reg_value::RegValue>> {
    let (existing_path, value_type) = match existing {
        Some(raw) => decode_path_registry_value(&raw)?,
        None => (String::new(), REG_EXPAND_SZ),
    };
    let expandable = value_type == REG_EXPAND_SZ;
    let Some(new_path) = append_portable_links_path(&existing_path, links_dir, |component| {
        if expandable {
            expand(component)
        } else {
            component.to_owned()
        }
    }) else {
        return Ok(None);
    };
    let mut raw = new_path.to_reg_value();
    raw.vtype = value_type;
    Ok(Some(raw))
}

#[cfg(windows)]
fn decode_path_registry_value(raw: &winreg::reg_value::RegValue) -> Result<(String, RegType)> {
    if raw.vtype != REG_SZ && raw.vtype != REG_EXPAND_SZ {
        bail!("the existing PATH registry value has an unsupported type");
    }
    if !raw.bytes.len().is_multiple_of(2) {
        bail!("the existing PATH registry value has invalid UTF-16 data");
    }
    let value = OsString::from_reg_value(raw)
        .context("decoding the PATH registry value")?
        .into_string()
        .map_err(|_| anyhow!("the existing PATH registry value has invalid UTF-16 data"))?;
    if value.contains('\0') {
        bail!("the existing PATH registry value contains an embedded null");
    }
    Ok((value, raw.vtype.clone()))
}

/// Drops every PATH component that names `directory` (compared like
/// [`append_portable_links_path`]: expanded, unquoted, case-insensitive, ignoring trailing
/// separators), keeping every other component as written. `None` when nothing matched.
#[cfg(windows)]
fn remove_portable_path_entry(existing: &str, directory: &str, expand: impl Fn(&str) -> String) -> Option<String> {
    let normalize = |value: &str| value.trim_end_matches(['\\', '/']).to_lowercase();
    let target = normalize(directory);
    if target.is_empty() {
        return None;
    }
    let components: Vec<&str> = existing.split(';').collect();
    let kept: Vec<&str> = components
        .iter()
        .copied()
        .filter(|component| normalize(&expand(component.trim().trim_matches('"'))) != target)
        .collect();
    (kept.len() != components.len()).then(|| kept.join(";"))
}

/// The PATH registry value with `directory` removed, keeping the value's type; `None` when
/// PATH is missing or does not contain it.
#[cfg(windows)]
fn prepare_portable_path_removal(
    existing: Option<winreg::reg_value::RegValue>,
    directory: &str,
    expand: impl Fn(&str) -> String,
) -> Result<Option<winreg::reg_value::RegValue>> {
    let Some(raw) = existing else {
        return Ok(None);
    };
    let (existing_path, value_type) = decode_path_registry_value(&raw)?;
    let expandable = value_type == REG_EXPAND_SZ;
    let Some(new_path) = remove_portable_path_entry(&existing_path, directory, |component| {
        if expandable {
            expand(component)
        } else {
            component.to_owned()
        }
    }) else {
        return Ok(None);
    };
    let mut raw = new_path.to_reg_value();
    raw.vtype = value_type;
    Ok(Some(raw))
}

/// Like WinGet (PortableInstaller.cpp Uninstall), removes an install directory that was put on
/// PATH (`InstallDirectoryAddedToPath`) from the scope's PATH.
#[cfg(windows)]
fn try_remove_directory_from_path(scope: PortableScope, directory: &Path, warnings: &mut Vec<String>) -> Result<bool> {
    let (hive, key_path) = match scope {
        PortableScope::User => (RegKey::predef(HKEY_CURRENT_USER), r"Environment"),
        PortableScope::Machine => (
            RegKey::predef(HKEY_LOCAL_MACHINE),
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ),
    };
    let env_key = hive
        .open_subkey_with_flags(key_path, KEY_READ | KEY_WRITE)
        .with_context(|| format!("opening the {scope:?} environment registry key"))?;
    let existing = match env_key.get_raw_value("Path") {
        Ok(raw) => Some(raw),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("reading the PATH registry value"),
    };
    let Some(update) = prepare_portable_path_removal(existing, &directory.to_string_lossy(), expand_environment_path)?
    else {
        return Ok(false);
    };
    env_key
        .set_raw_value("Path", &update)
        .context("writing the PATH registry value")?;
    if let Err(error) = broadcast_environment_change() {
        warnings.push(format!(
            "PATH was updated, but the environment-change notification failed: {error:#}"
        ));
    }
    Ok(true)
}

#[cfg(windows)]
fn broadcast_environment_change() -> Result<()> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    };

    let param: Vec<u16> = OsStr::new("Environment")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: SendMessageTimeoutW only reads `param` for the duration of the
    // call (it copies the string before returning), and `result` is a stack
    // local we provide. No aliasing or lifetime issues.
    let sent = unsafe {
        let mut result: usize = 0;
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0usize,
            param.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            5000,
            &mut result,
        )
    };
    if sent == 0 {
        return Err(std::io::Error::last_os_error()).context("broadcasting the environment change");
    }
    Ok(())
}

/// Source identifier embedded in the ARP subkey name. We mirror winget for
/// the community repo so winget's UninstallString can resolve the subkey and
/// `winget list` still finds the package; everything else uses the source
/// name verbatim.
#[cfg(windows)]
fn portable_source_identifier(query: &PackageQuery) -> String {
    match query.source.as_deref() {
        Some(name) if name.eq_ignore_ascii_case("winget") => "Microsoft.Winget.Source_8wekyb3d8bbwe".to_owned(),
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => "Microsoft.Winget.Source_8wekyb3d8bbwe".to_owned(),
    }
}

/// WinGet's source identifier for a package installed from a local manifest (`--manifest`),
/// which comes from no source (PortableFlow.cpp `s_DefaultSource`).
#[cfg(windows)]
const PORTABLE_LOCAL_MANIFEST_SOURCE: &str = "*DefaultSource";

/// The source identifier recorded for a portable install. Like WinGet (PortableFlow.cpp
/// GetPortableProductCode), a local manifest install is attributed to `*DefaultSource`, not to
/// the community source it never came from.
#[cfg(windows)]
fn portable_install_source_identifier(request: &InstallRequest) -> String {
    if request.manifest_path.is_some() {
        return PORTABLE_LOCAL_MANIFEST_SOURCE.to_owned();
    }
    portable_source_identifier(&request.query)
}

/// The ARP subkey (WinGet product code) of a portable: `<id>_<source>`, made suitable as a path
/// part the way WinGet's MakeSuitablePathPart does (illegal characters become `_`).
#[cfg(windows)]
fn portable_subkey_name(package_id: &str, source_identifier: &str) -> String {
    format!("{package_id}_{source_identifier}")
        .chars()
        .map(|ch| {
            if ch < ' ' || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                ch
            }
        })
        .collect()
}

#[cfg(windows)]
struct ExistingPortableEntry {
    install_location: Option<PathBuf>,
    install_directory_created: Option<u32>,
    portable_target_full_path: Option<PathBuf>,
    portable_symlink_full_path: Option<PathBuf>,
    files: Option<Vec<String>>,
    directories: Option<Vec<String>>,
    subkey_name: String,
}

/// A portable ARP entry found by package id, with the extra state pinget tracks for it: every
/// command link it created and whether the entry lives in the 32-bit registry view.
#[cfg(windows)]
struct ExistingPortableRecord {
    entry: ExistingPortableEntry,
    symlinks: Vec<PathBuf>,
    registry_32: bool,
    /// WinGet's `InstallDirectoryAddedToPath`: the install directory itself was put on PATH
    /// (symlink creation failed, or `ArchiveBinariesDependOnPath`).
    install_directory_added_to_path: bool,
}

/// Registry views searched for an existing portable entry. HKCU is shared between views; a
/// machine-scope entry can be in either view, because WinGet writes x86 portables to
/// WOW6432Node (PortableARPEntry.cpp).
#[cfg(windows)]
fn portable_registry_views(scope: PortableScope) -> &'static [bool] {
    match scope {
        PortableScope::User => &[false],
        PortableScope::Machine => &[false, true],
    }
}

#[cfg(windows)]
fn read_existing_portable_entry(package_id: &str, scope: PortableScope) -> Result<Option<ExistingPortableRecord>> {
    for &registry_32 in portable_registry_views(scope) {
        let hive = match scope {
            PortableScope::User => RegKey::predef(HKEY_CURRENT_USER),
            PortableScope::Machine => RegKey::predef(HKEY_LOCAL_MACHINE),
        };
        let view = if registry_32 { KEY_WOW64_32KEY } else { KEY_WOW64_64KEY };
        let uninstall = match hive
            .open_subkey_with_flags(r"Software\Microsoft\Windows\CurrentVersion\Uninstall", KEY_READ | view)
        {
            Ok(uninstall) => uninstall,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).context("opening portable uninstall registry entries"),
        };
        for name in uninstall.enum_keys() {
            let name = name.context("enumerating portable uninstall registry entries")?;
            let subkey = match uninstall.open_subkey_with_flags(&name, KEY_READ | view) {
                Ok(subkey) => subkey,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error).with_context(|| format!("reading portable registry entry {name}")),
            };
            if !read_reg_string(&subkey, "WinGetPackageIdentifier")
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(package_id))
            {
                continue;
            }
            if !read_reg_string(&subkey, "WinGetInstallerType")
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case("portable"))
            {
                continue;
            }
            let entry = portable_entry_from_registry(&subkey, name);
            return Ok(Some(ExistingPortableRecord {
                symlinks: portable_symlinks_from_registry(&subkey, &entry),
                entry,
                registry_32,
                install_directory_added_to_path: portable_install_directory_added_to_path(&subkey),
            }));
        }
    }
    Ok(None)
}

/// Every command link recorded for a portable entry: pinget's `PingetPortableSymlinks` list
/// (one per nested file) plus WinGet's single `PortableSymlinkFullPath`.
#[cfg(windows)]
fn portable_symlinks_from_registry(subkey: &RegKey, entry: &ExistingPortableEntry) -> Vec<PathBuf> {
    let mut links: Vec<PathBuf> = entry.portable_symlink_full_path.iter().cloned().collect();
    for link in subkey
        .get_value::<Vec<String>, _>("PingetPortableSymlinks")
        .unwrap_or_default()
        .into_iter()
        .filter(|link| !link.is_empty())
        .map(PathBuf::from)
    {
        if !links
            .iter()
            .any(|known| known.as_os_str().eq_ignore_ascii_case(link.as_os_str()))
        {
            links.push(link);
        }
    }
    links
}

/// WinGet's portable ARP value names (PortableARPEntry.cpp).
#[cfg(windows)]
const PORTABLE_TARGET_VALUE: &str = "TargetFullPath";
#[cfg(windows)]
const PORTABLE_SYMLINK_VALUE: &str = "SymlinkFullPath";
/// The value names earlier pinget versions wrote instead of WinGet's.
#[cfg(windows)]
const LEGACY_PORTABLE_TARGET_VALUE: &str = "PortableTargetFullPath";
#[cfg(windows)]
const LEGACY_PORTABLE_SYMLINK_VALUE: &str = "PortableSymlinkFullPath";

#[cfg(windows)]
fn portable_install_directory_added_to_path(subkey: &RegKey) -> bool {
    is_arp_flag_set(read_reg_dword(subkey, "InstallDirectoryAddedToPath"))
}

#[cfg(windows)]
fn portable_entry_from_registry(subkey: &RegKey, subkey_name: String) -> ExistingPortableEntry {
    let read_paths = |name| -> Option<Vec<String>> {
        subkey
            .get_value::<Vec<String>, _>(name)
            .ok()
            .map(|paths| paths.into_iter().filter(|path| !path.is_empty()).collect())
    };
    ExistingPortableEntry {
        install_location: read_reg_string(subkey, "InstallLocation").map(PathBuf::from),
        install_directory_created: read_reg_dword(subkey, "InstallDirectoryCreated"),
        // WinGet names these `TargetFullPath` / `SymlinkFullPath` (PortableARPEntry.cpp); earlier
        // pinget versions wrote `Portable`-prefixed names, which are still honored.
        portable_target_full_path: read_reg_string(subkey, PORTABLE_TARGET_VALUE)
            .or_else(|| read_reg_string(subkey, LEGACY_PORTABLE_TARGET_VALUE))
            .map(PathBuf::from),
        portable_symlink_full_path: read_reg_string(subkey, PORTABLE_SYMLINK_VALUE)
            .or_else(|| read_reg_string(subkey, LEGACY_PORTABLE_SYMLINK_VALUE))
            .map(PathBuf::from),
        files: read_paths("PingetPortableFiles"),
        directories: read_paths("PingetPortableDirectories"),
        subkey_name,
    }
}

#[cfg(windows)]
fn resolve_portable_install_location(
    request: &InstallRequest,
    existing: &Option<ExistingPortableEntry>,
    subkey_name: &str,
    scope: PortableScope,
    x86_machine_layout: bool,
) -> Result<PathBuf> {
    Ok(resolve_portable_install_location_pure(
        request.install_location.as_deref(),
        existing
            .as_ref()
            .and_then(|e| e.install_location.as_deref())
            .and_then(Path::to_str),
        subkey_name,
        &default_portable_root(scope, x86_machine_layout)?,
    ))
}

/// Pure resolution rule for the portable install directory. Priority:
/// `request_location` (CLI override) → `existing_location` (so upgrades
/// preserve a winget-installed location) → default user portable root joined
/// with the package's ARP subkey name.
#[cfg(windows)]
fn resolve_portable_install_location_pure(
    request_location: Option<&str>,
    existing_location: Option<&str>,
    subkey_name: &str,
    default_user_portable_root: &Path,
) -> PathBuf {
    if let Some(custom) = request_location
        && !custom.trim().is_empty()
    {
        return PathBuf::from(custom);
    }
    if let Some(loc) = existing_location
        && !loc.trim().is_empty()
    {
        return PathBuf::from(loc);
    }
    default_user_portable_root.join(subkey_name)
}

#[cfg(windows)]
fn default_portable_root(scope: PortableScope, x86_machine_layout: bool) -> Result<PathBuf> {
    match scope {
        PortableScope::User => Ok(local_app_data_dir()?.join("Microsoft").join("WinGet").join("Packages")),
        PortableScope::Machine if x86_machine_layout => Ok(program_files_x86_dir()?.join("WinGet").join("Packages")),
        PortableScope::Machine => Ok(program_files_dir()?.join("WinGet").join("Packages")),
    }
}

/// Like WinGet (PortableInstaller.cpp GetPortableInstallRoot, PortableARPEntry.cpp), a
/// machine-scope x86 portable lives under `Program Files (x86)` and is registered in the
/// 32-bit (WOW6432Node) uninstall view.
#[cfg(any(windows, test))]
fn portable_uses_x86_machine_layout(scope: PortableScope, installer: &Installer) -> bool {
    scope == PortableScope::Machine
        && installer
            .architecture
            .as_deref()
            .is_some_and(|architecture| architecture.trim().eq_ignore_ascii_case("x86"))
}

#[cfg(windows)]
fn is_owned_portable_directory(
    previously_created: bool,
    existing_location: Option<&Path>,
    target_dir: &Path,
) -> Result<bool> {
    let Some(existing_location) = existing_location.filter(|path| previously_created && path.is_absolute()) else {
        return Ok(false);
    };
    paths_equal_case_insensitive(existing_location, target_dir)
}

/// Writes the HKCU ARP entry winget would normally write for a portable
/// install. Only the subset that winget's portable list view and pinget's
/// `collect_uninstall_view` actually read.
#[cfg(windows)]
fn write_portable_arp_entry(entry: &PortableArpEntry<'_>, scope: PortableScope) -> Result<()> {
    let hive = match scope {
        PortableScope::User => RegKey::predef(HKEY_CURRENT_USER),
        PortableScope::Machine => RegKey::predef(HKEY_LOCAL_MACHINE),
    };
    let uninstall_path = format!(
        r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{}",
        entry.subkey_name
    );
    let view = if entry.registry_32 && scope == PortableScope::Machine {
        KEY_WOW64_32KEY
    } else {
        KEY_WOW64_64KEY
    };
    let (subkey, _) = hive
        .create_subkey_with_flags(&uninstall_path, KEY_READ | KEY_WRITE | view)
        .context("failed to create portable ARP registry subkey")?;

    let manifest = entry.manifest;
    let install_location_str = entry.install_location.to_string_lossy().to_string();
    subkey.set_value("WinGetPackageIdentifier", &manifest.id)?;
    subkey.set_value("WinGetSourceIdentifier", &entry.source_identifier.to_owned())?;
    subkey.set_value("WinGetInstallerType", &"portable".to_owned())?;
    subkey.set_value("InstallLocation", &install_location_str)?;
    // WinGet's value names (PortableARPEntry.cpp), plus the target's SHA256, which WinGet checks
    // before it removes the file on uninstall or upgrade.
    subkey.set_value(
        PORTABLE_TARGET_VALUE,
        &entry.portable_target_full_path.to_string_lossy().to_string(),
    )?;
    if entry.portable_target_full_path.is_file() {
        subkey.set_value(
            "SHA256",
            &sha256_file_hex(entry.portable_target_full_path)?.to_ascii_lowercase(),
        )?;
    }
    if let Some(symlink_path) = entry.portable_symlink_full_path {
        subkey.set_value(PORTABLE_SYMLINK_VALUE, &symlink_path.to_string_lossy().to_string())?;
    } else if let Err(error) = subkey.delete_value(PORTABLE_SYMLINK_VALUE)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(error).context("removing the previous portable symlink registry value");
    }
    for legacy in [LEGACY_PORTABLE_TARGET_VALUE, LEGACY_PORTABLE_SYMLINK_VALUE] {
        if let Err(error) = subkey.delete_value(legacy)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error).context("removing a legacy portable registry value");
        }
    }
    let symlinks: Vec<String> = entry
        .symlinks
        .iter()
        .map(|path| path.to_string_lossy().to_string())
        .collect();
    subkey.set_value("PingetPortableSymlinks", &symlinks)?;
    // Like WinGet, this flag means the install directory itself is on PATH; adding the shared
    // Links directory to PATH does not set it.
    subkey.set_value(
        "InstallDirectoryAddedToPath",
        &(if entry.install_directory_added_to_path {
            1u32
        } else {
            0u32
        }),
    )?;
    subkey.set_value(
        "InstallDirectoryCreated",
        &(if entry.install_directory_created { 1u32 } else { 0u32 }),
    )?;
    subkey.set_value("PingetPortableFiles", &entry.files.to_vec())?;
    subkey.set_value("PingetPortableDirectories", &entry.directories.to_vec())?;
    // Like WinGet (PortableInstaller.cpp SetAppsAndFeaturesMetadata), the installer's first
    // AppsAndFeaturesEntries entry wins over the manifest's name, version and publisher, so the
    // entry matches the ARP identity the manifest declares for version mapping.
    let arp = entry.installer.apps_and_features_entries.first();
    let arp_value = |select: fn(&AppsAndFeaturesEntry) -> Option<&String>| {
        arp.and_then(select)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let display_name = arp_value(|arp| arp.display_name.as_ref()).unwrap_or_else(|| {
        if manifest.name.is_empty() {
            manifest.id.clone()
        } else {
            manifest.name.clone()
        }
    });
    subkey.set_value("DisplayName", &display_name)?;
    let display_version = arp_value(|arp| arp.display_version.as_ref()).unwrap_or_else(|| manifest.version.clone());
    subkey.set_value("DisplayVersion", &display_version)?;
    if let Some(publisher) = arp_value(|arp| arp.publisher.as_ref()).or_else(|| manifest.publisher.clone()) {
        subkey.set_value("Publisher", &publisher)?;
    }
    if let Some(help_link) = manifest.publisher_support_url.as_ref() {
        subkey.set_value("HelpLink", help_link)?;
    }
    subkey.set_value(
        "UninstallString",
        &format!("winget uninstall --product-code {}", entry.subkey_name),
    )?;
    let today = Utc::now().format("%Y%m%d").to_string();
    subkey.set_value("InstallDate", &today)?;
    if let Some(url) = manifest.package_url.as_ref() {
        subkey.set_value("URLInfoAbout", url)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
    use std::thread::{self, JoinHandle};

    use flate2::Compression;
    use flate2::write::DeflateEncoder;
    use zip::write::SimpleFileOptions;

    use super::*;

    fn sample_manifest(id: &str, version: &str, name: &str) -> Manifest {
        Manifest {
            id: id.to_owned(),
            name: name.to_owned(),
            version: version.to_owned(),
            channel: String::new(),
            publisher: Some("Acme".to_owned()),
            description: Some("desc".to_owned()),
            moniker: None,
            package_url: None,
            publisher_url: None,
            publisher_support_url: None,
            license: None,
            license_url: None,
            privacy_url: None,
            author: None,
            copyright: None,
            copyright_url: None,
            release_notes: None,
            release_notes_url: None,
            tags: Vec::new(),
            agreements: Vec::new(),
            package_dependencies: Vec::new(),
            documentation: Vec::new(),
            icons: Vec::new(),
            installers: Vec::new(),
            homebrew: None,
            require_explicit_upgrade: false,
        }
    }

    #[test]
    fn derive_download_filename_matches_winget_pattern() {
        let manifest = sample_manifest("Spotify.Spotify", "1.2.90.451.gb094aab0", "Spotify");
        let installer = Installer {
            architecture: Some("arm64".to_owned()),
            installer_type: Some("exe".to_owned()),
            scope: Some("user".to_owned()),
            locale: Some("en-US".to_owned()),
            ..Installer::default()
        };
        assert_eq!(
            derive_download_manifest_filename(&manifest, &installer),
            "Spotify_1.2.90.451.gb094aab0_User_Arm64_exe_en-US.yaml"
        );
    }

    #[test]
    fn derive_download_filename_omits_optional_components() {
        let manifest = sample_manifest("7zip.7zip", "26.01", "7-Zip");
        let installer = Installer {
            architecture: Some("x64".to_owned()),
            installer_type: Some("exe".to_owned()),
            ..Installer::default()
        };
        // No scope, no locale → both omitted; architecture remains PascalCase.
        assert_eq!(
            derive_download_manifest_filename(&manifest, &installer),
            "7-Zip_26.01_X64_exe.yaml"
        );
    }

    #[test]
    fn derive_download_filename_skips_unknown_version() {
        let manifest = sample_manifest("Test.Package", "Unknown", "Test");
        let installer = Installer {
            architecture: Some("neutral".to_owned()),
            installer_type: Some("msi".to_owned()),
            ..Installer::default()
        };
        assert_eq!(
            derive_download_manifest_filename(&manifest, &installer),
            "Test_Neutral_msi.yaml"
        );
    }

    #[test]
    fn derive_download_filename_sanitizes_illegal_chars() {
        let manifest = sample_manifest("Vendor.App", "1.0", "Some/Bad:Name");
        let installer = Installer {
            architecture: Some("x64".to_owned()),
            installer_type: Some("exe".to_owned()),
            ..Installer::default()
        };
        // `/` and `:` are illegal in Windows filenames; both must be replaced.
        let filename = derive_download_manifest_filename(&manifest, &installer);
        assert!(!filename.contains('/') && !filename.contains(':'));
        assert!(filename.starts_with("Some_Bad_Name_1.0"));
    }

    #[test]
    fn build_download_manifest_yaml_overrides_identity_fields() {
        let manifest = sample_manifest("App.Id", "2.0.0", "App Name");
        // Documents contain a stale PackageVersion (e.g. empty) — the typed
        // manifest's corrected version must win.
        let documents = serde_json::json!({
            "PackageIdentifier": "stale-id",
            "PackageVersion": "",
            "PackageName": "Old Name",
            "Channel": "preview",
            "Installers": [
                { "Architecture": "x64", "InstallerType": "exe", "InstallerUrl": "https://example.com/a" },
                { "Architecture": "x86", "InstallerType": "exe", "InstallerUrl": "https://example.com/b" },
            ],
        });
        let installer = Installer {
            architecture: Some("x64".to_owned()),
            installer_type: Some("exe".to_owned()),
            url: Some("https://example.com/a".to_owned()),
            ..Installer::default()
        };
        let yaml = build_download_manifest_yaml(&manifest, &documents, &installer).expect("yaml");
        assert!(yaml.contains("PackageIdentifier: App.Id"));
        assert!(yaml.contains("PackageVersion: 2.0.0"));
        assert!(yaml.contains("PackageName: App Name"));
        assert!(yaml.contains("ManifestType: merged"));
        // Channel had a value in docs but the typed manifest's channel is empty
        // → expect it stripped, since winget download manifests don't carry it.
        assert!(!yaml.contains("Channel: preview"));
        // Installers array narrows to the single selected installer.
        assert_eq!(yaml.matches("InstallerUrl").count(), 1);
        assert!(yaml.contains("https://example.com/a"));
        assert!(!yaml.contains("https://example.com/b"));
    }

    #[test]
    fn build_download_manifest_yaml_preserves_typed_channel() {
        let mut manifest = sample_manifest("App.Id", "2.0.0", "App Name");
        manifest.channel = "beta".to_owned();
        let documents = serde_json::json!({
            "PackageIdentifier": "App.Id",
            "PackageVersion": "2.0.0",
            "Installers": [],
        });
        let installer = Installer::default();
        let yaml = build_download_manifest_yaml(&manifest, &documents, &installer).expect("yaml");
        assert!(yaml.contains("Channel: beta"));
    }

    fn temp_app_root(label: &str) -> PathBuf {
        static TEMP_APP_ROOT_COUNTER: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "pinget-rs-tests-{label}-{}-{}",
            std::process::id(),
            TEMP_APP_ROOT_COUNTER.fetch_add(1, AtomicOrdering::SeqCst)
        ))
    }

    #[cfg(windows)]
    #[test]
    fn path_prefix_check_rejects_string_prefix_collisions() {
        // Regression: a naive str::starts_with would falsely consider
        // C:\Foobar a child of C:\Foo and let the Links\ sweep delete unrelated
        // symlinks. The component-aware check must reject these.
        assert!(
            !path_starts_with_case_insensitive(Path::new(r"C:\Foobar\bin.exe"), Path::new(r"C:\Foo"),)
                .expect("compare sibling paths")
        );
        assert!(
            !path_starts_with_case_insensitive(Path::new(r"C:\Foo\bin.exe.bak"), Path::new(r"C:\Foo\bin.exe"),)
                .expect("compare sibling files")
        );
    }

    #[cfg(windows)]
    #[test]
    fn path_prefix_check_accepts_real_children_and_self() {
        // Dir install: the symlink target lives inside the install dir.
        assert!(
            path_starts_with_case_insensitive(Path::new(r"C:\Foo\sub\bin.exe"), Path::new(r"C:\Foo"),)
                .expect("compare child path")
        );
        // File install: the symlink points at the same file we removed.
        assert!(
            path_starts_with_case_insensitive(Path::new(r"C:\Foo\bin.exe"), Path::new(r"C:\Foo\bin.exe"),)
                .expect("compare identical paths")
        );
    }

    #[cfg(windows)]
    #[test]
    fn path_prefix_check_is_case_insensitive() {
        // Windows paths are case-insensitive — winget and pinget may write
        // them with different casing.
        assert!(
            path_starts_with_case_insensitive(
                Path::new(r"c:\users\test\appdata\local\microsoft\winget\packages\foo\bin.exe"),
                Path::new(r"C:\Users\test\AppData\Local\Microsoft\WinGet\Packages\Foo"),
            )
            .expect("compare paths with different case")
        );
    }

    #[cfg(windows)]
    #[test]
    fn portable_source_identifier_maps_winget_catalog_to_canonical_id() {
        let query = PackageQuery {
            source: Some("winget".to_owned()),
            ..PackageQuery::default()
        };
        assert_eq!(
            portable_source_identifier(&query),
            "Microsoft.Winget.Source_8wekyb3d8bbwe"
        );
        // Case-insensitive — manifests/catalog may report differently.
        let query = PackageQuery {
            source: Some("WINGET".to_owned()),
            ..PackageQuery::default()
        };
        assert_eq!(
            portable_source_identifier(&query),
            "Microsoft.Winget.Source_8wekyb3d8bbwe"
        );
    }

    #[cfg(windows)]
    #[test]
    fn portable_source_identifier_passes_through_custom_sources() {
        let query = PackageQuery {
            source: Some("internal-feed".to_owned()),
            ..PackageQuery::default()
        };
        assert_eq!(portable_source_identifier(&query), "internal-feed");
    }

    #[cfg(windows)]
    #[test]
    fn portable_source_identifier_defaults_for_missing_or_empty_source() {
        let query = PackageQuery {
            source: None,
            ..PackageQuery::default()
        };
        assert_eq!(
            portable_source_identifier(&query),
            "Microsoft.Winget.Source_8wekyb3d8bbwe"
        );
        let query = PackageQuery {
            source: Some(String::new()),
            ..PackageQuery::default()
        };
        assert_eq!(
            portable_source_identifier(&query),
            "Microsoft.Winget.Source_8wekyb3d8bbwe"
        );
    }

    #[cfg(windows)]
    #[test]
    fn portable_subkey_name_matches_winget_format() {
        assert_eq!(
            portable_subkey_name("BurntSushi.ripgrep.MSVC", "Microsoft.Winget.Source_8wekyb3d8bbwe"),
            "BurntSushi.ripgrep.MSVC_Microsoft.Winget.Source_8wekyb3d8bbwe"
        );
    }

    #[cfg(windows)]
    #[test]
    fn determine_portable_alias_prefers_nested_installer_alias() {
        let installer = Installer {
            nested_installer_files: vec![NestedInstallerFile {
                relative_file_path: "ripgrep/rg.exe".to_owned(),
                portable_command_alias: Some("rg".to_owned()),
            }],
            commands: vec!["other-name".to_owned()],
            ..Installer::default()
        };
        assert_eq!(determine_portable_alias(&installer).as_deref(), Some("rg"));
    }

    #[cfg(windows)]
    #[test]
    fn determine_portable_alias_falls_back_to_commands() {
        let installer = Installer {
            // No nested files at all (standalone portable case).
            commands: vec!["nuget".to_owned()],
            ..Installer::default()
        };
        assert_eq!(determine_portable_alias(&installer).as_deref(), Some("nuget"));

        // Nested files exist but none declare PortableCommandAlias.
        let installer = Installer {
            nested_installer_files: vec![NestedInstallerFile {
                relative_file_path: "subdir/bin.exe".to_owned(),
                portable_command_alias: None,
            }],
            commands: vec!["bin".to_owned()],
            ..Installer::default()
        };
        assert_eq!(determine_portable_alias(&installer).as_deref(), Some("bin"));
    }

    #[cfg(windows)]
    #[test]
    fn determine_portable_alias_returns_none_without_alias_or_commands() {
        let installer = Installer::default();
        assert!(determine_portable_alias(&installer).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn resolve_portable_install_location_prefers_request_override() {
        let result = resolve_portable_install_location_pure(
            Some(r"D:\Tools\rg"),
            Some(r"C:\Software\rg-test"),
            "Sub_Source",
            Path::new(r"C:\default"),
        );
        assert_eq!(result, PathBuf::from(r"D:\Tools\rg"));
    }

    #[cfg(windows)]
    #[test]
    fn resolve_portable_install_location_preserves_existing_location_for_upgrades() {
        // The #4823 scenario: pinget upgrade with no explicit --location must
        // resolve to the install_location the prior install recorded, not the
        // default portable root.
        let result = resolve_portable_install_location_pure(
            None,
            Some(r"C:\Software\rg-test"),
            "Sub_Source",
            Path::new(r"C:\default"),
        );
        assert_eq!(result, PathBuf::from(r"C:\Software\rg-test"));
    }

    #[cfg(windows)]
    #[test]
    fn resolve_portable_install_location_falls_back_to_default_root() {
        let result = resolve_portable_install_location_pure(None, None, "Sub_Source", Path::new(r"C:\default"));
        assert_eq!(result, PathBuf::from(r"C:\default\Sub_Source"));
    }

    #[cfg(windows)]
    #[test]
    fn resolve_portable_install_location_treats_empty_strings_as_unset() {
        // Defensive: PackageQuery / registry reads can yield "" instead of
        // None for missing values.
        let result = resolve_portable_install_location_pure(Some(""), Some(""), "Sub_Source", Path::new(r"C:\default"));
        assert_eq!(result, PathBuf::from(r"C:\default\Sub_Source"));
    }

    #[cfg(windows)]
    #[test]
    fn path_prefix_check_handles_mixed_separators() {
        // NestedInstallerFiles RelativeFilePath uses '/' in manifests, so the
        // path we joined can end up mixed-separator on Windows.
        assert!(
            path_starts_with_case_insensitive(Path::new(r"C:\Foo\sub/bin.exe"), Path::new(r"C:\Foo"),)
                .expect("compare paths with mixed separators")
        );
    }

    #[test]
    fn repository_options_capture_custom_host_settings() {
        let options = RepositoryOptions::new(PathBuf::from(r"C:\temp\pinget-test"))
            .with_user_agent("pinget-rs-tests/1.0")
            .with_pre_indexed_source_auto_update_interval(None);

        assert_eq!(options.app_root, PathBuf::from(r"C:\temp\pinget-test"));
        assert_eq!(options.user_agent, "pinget-rs-tests/1.0");
        assert!(options.pre_indexed_source_auto_update_interval.is_none());
    }

    #[test]
    fn dependency_install_requests_are_silent_and_not_forced() {
        let mut parent = InstallRequest::new(PackageQuery {
            source: Some("winget".to_owned()),
            ..PackageQuery::default()
        });
        parent.mode = InstallerMode::SilentWithProgress;
        parent.force = true;
        parent.accept_package_agreements = true;
        parent.ignore_security_hash = true;
        parent.dependency_source = Some("dependencies".to_owned());

        let dependency =
            Repository::create_dependency_install_request("Microsoft.VCRedist.2015+.x64".to_owned(), &parent);

        assert_eq!(dependency.query.id.as_deref(), Some("Microsoft.VCRedist.2015+.x64"));
        assert_eq!(dependency.query.source.as_deref(), Some("dependencies"));
        assert_eq!(dependency.mode, InstallerMode::Silent);
        assert!(!dependency.force);
        assert!(dependency.no_upgrade);
        assert!(dependency.accept_package_agreements);
        assert!(dependency.ignore_security_hash);
    }

    #[test]
    fn storage_paths_use_configured_app_root() {
        let app_root = PathBuf::from(r"C:\temp\pinget-test");
        let source = SourceRecord {
            name: "winget/test".to_owned(),
            kind: SourceKind::PreIndexed,
            arg: "https://example.com/cache".to_owned(),
            identifier: "Test.Source".to_owned(),
            trust_level: "None".to_owned(),
            explicit: false,
            priority: 0,
            last_update: None,
            source_version: None,
            etag: None,
            last_modified: None,
            publisher: None,
            trusted_ca: Vec::new(),
            cert_thumbprints: Vec::new(),
            artifact_signing_publisher_ids: Vec::new(),
        };

        assert_eq!(store_path(&app_root), app_root.join("sources.json"));
        assert_eq!(
            source_state_dir(&app_root, &source),
            app_root.join("sources").join("winget_test")
        );
        assert_eq!(pins_db_path(&app_root), app_root.join("pins.db"));
        assert_eq!(
            temp_cache_path(&app_root, "V1_M", &source.identifier),
            app_root
                .join("Microsoft")
                .join("Windows Package Manager")
                .join("V1_M")
                .join("Test.Source")
        );
    }

    #[cfg(windows)]
    #[test]
    fn packaged_layout_paths_resolve_from_packaged_app_root() {
        let local_app_data = dirs::data_local_dir().expect("LocalAppData");
        let app_root = local_app_data
            .join("Packages")
            .join(PACKAGED_FAMILY_NAME)
            .join("LocalState");
        let source = SourceStore::default()
            .sources
            .into_iter()
            .find(|source| source.name == "winget")
            .expect("winget source");
        assert!(uses_packaged_layout(&app_root));
        assert!(
            user_settings_path(&app_root)
                .display()
                .to_string()
                .ends_with(&format!(r"Packages\{}\LocalState\settings.json", PACKAGED_FAMILY_NAME))
        );
        assert!(
            packaged_file_cache_root(&app_root)
                .display()
                .to_string()
                .ends_with(&format!(
                    r"Packages\{}\LocalState\Microsoft\Windows Package Manager",
                    PACKAGED_FAMILY_NAME
                ))
        );
        assert!(
            source_state_dir(&app_root, &source)
                .display()
                .to_string()
                .ends_with(&format!(
                    r"Packages\{}\LocalState\Microsoft.PreIndexed.Package\Microsoft.Winget.Source_8wekyb3d8bbwe",
                    PACKAGED_FAMILY_NAME
                ))
        );
        assert!(
            source_installed_db_path_with_keying(&app_root, &source, false)
                .display()
                .to_string()
                .ends_with(&format!(
                    r"Packages\{}\LocalState\Microsoft.Winget.Source_8wekyb3d8bbwe\installed.db",
                    PACKAGED_FAMILY_NAME
                ))
        );
    }

    #[test]
    fn source_mode_parses_accepted_spellings() {
        assert_eq!(SourceMode::parse("auto"), Some(SourceMode::Auto));
        assert_eq!(SourceMode::parse("  Auto  "), Some(SourceMode::Auto));
        assert_eq!(SourceMode::parse("PRIVATE"), Some(SourceMode::Private));
        assert_eq!(
            SourceMode::parse("system-winget-mirror"),
            Some(SourceMode::SystemWingetMirror)
        );
        assert_eq!(
            SourceMode::parse("SystemWingetMirror"),
            Some(SourceMode::SystemWingetMirror)
        );
    }

    #[test]
    fn source_mode_rejects_unknown_spellings() {
        assert_eq!(SourceMode::parse(""), None);
        assert_eq!(SourceMode::parse("mirror"), None);
        assert_eq!(SourceMode::parse("system_winget_mirror"), None);
    }

    #[test]
    fn source_mode_resolution_keeps_private_default_for_a_custom_app_root() {
        assert_eq!(SourceMode::resolve(None, true), SourceMode::Private);
        assert_eq!(SourceMode::resolve(None, false), SourceMode::Auto);
    }

    #[test]
    fn source_mode_resolution_lets_the_environment_override_a_custom_app_root() {
        assert_eq!(SourceMode::resolve(Some(SourceMode::Auto), true), SourceMode::Auto);
        assert_eq!(
            SourceMode::resolve(Some(SourceMode::SystemWingetMirror), true),
            SourceMode::SystemWingetMirror
        );
        assert_eq!(
            SourceMode::resolve(Some(SourceMode::Private), false),
            SourceMode::Private
        );
    }

    #[cfg(windows)]
    #[test]
    fn default_app_root_outside_package_avoids_packaged_layout() {
        // Tests run without AppX package identity, so the default app root must not
        // resolve to the WinGet packaged LocalState — that location requires a
        // brokered/elevated writer for its secure-settings stream.
        let prior = std::env::var_os(APP_ROOT_ENV_VAR);
        // SAFETY: tests in this module are not run concurrently with other env mutators.
        unsafe { std::env::remove_var(APP_ROOT_ENV_VAR) };

        let result = default_app_root();

        if let Some(prior) = prior {
            // SAFETY: restoring the prior value before assertions panic, single-threaded test.
            unsafe { std::env::set_var(APP_ROOT_ENV_VAR, prior) };
        }

        let app_root = result.expect("default app root");
        assert!(!uses_packaged_layout(&app_root), "got packaged layout for {app_root:?}");
        assert!(
            app_root.ends_with(Path::new("Devolutions").join("Pinget")),
            "unexpected fallback app root: {app_root:?}"
        );
    }

    #[test]
    fn packaged_source_stream_overlays_defaults_and_metadata() {
        let store = parse_packaged_source_store(
            Some(
                "Sources:\n  - Name: winget\n    Type: Microsoft.PreIndexed.Package\n    Arg: https://cdn.winget.microsoft.com/cache\n    Data: Microsoft.Winget.Source_8wekyb3d8bbwe\n    IsTombstone: true\n  - Name: corp\n    Type: Microsoft.Rest\n    Arg: https://packages.contoso.test/api\n    Data: Contoso.Rest\n    Explicit: true\n    Priority: 7\n    TrustLevel: 1\n    IsTombstone: false\n",
            ),
            Some(
                "Sources:\n  - Name: corp\n    LastUpdate: 1700000000\n    SourceVersion: 1.2.3\n    ETag: \"etag-v1\"\n    LastModified: \"Wed, 03 Jun 2026 12:00:00 GMT\"\n",
            ),
        )
        .expect("packaged store");

        assert!(!store.sources.iter().any(|source| source.name == "winget"));
        let corp = store
            .sources
            .iter()
            .find(|source| source.name == "corp")
            .expect("corp source");
        assert_eq!(corp.kind, SourceKind::Rest);
        assert_eq!(corp.identifier, "Contoso.Rest");
        assert_eq!(corp.trust_level, "Trusted");
        assert!(corp.explicit);
        assert_eq!(corp.priority, 7);
        assert_eq!(corp.source_version.as_deref(), Some("1.2.3"));
        assert_eq!(corp.etag.as_deref(), Some("etag-v1"));
        assert_eq!(corp.last_modified.as_deref(), Some("Wed, 03 Jun 2026 12:00:00 GMT"));
        assert_eq!(corp.last_update, DateTime::<Utc>::from_timestamp(1_700_000_000, 0));
    }

    #[test]
    fn system_winget_export_parses_json_lines() {
        let output = r#"{"Arg":"https://api.winget.pro/feed","Data":"","Explicit":false,"Identifier":"api.winget.pro","Name":"winget.pro","TrustLevel":["Trusted"],"Type":"Microsoft.Rest"}
{"Arg":"https://storeedgefd.dsx.mp.microsoft.com/v9.0","Data":"","Explicit":false,"Identifier":"StoreEdgeFD","Name":"msstore","TrustLevel":["Trusted"],"Type":"Microsoft.Rest"}
{"Arg":"https://cdn.winget.microsoft.com/cache","Data":"Microsoft.Winget.Source_8wekyb3d8bbwe","Explicit":false,"Identifier":"Microsoft.Winget.Source_8wekyb3d8bbwe","Name":"winget","TrustLevel":["Trusted","StoreOrigin"],"Type":"Microsoft.PreIndexed.Package"}
{"Arg":"https://cdn.winget.microsoft.com/fonts","Data":"Microsoft.Winget.Fonts.Source_8wekyb3d8bbwe","Explicit":true,"Identifier":"Microsoft.Winget.Fonts.Source_8wekyb3d8bbwe","Name":"winget-font","TrustLevel":["Trusted","StoreOrigin"],"Type":"Microsoft.PreIndexed.Package"}
"#;

        let sources = parse_system_winget_source_export(output).expect("source export");

        assert_eq!(
            sources.iter().map(|source| source.name.as_str()).collect::<Vec<_>>(),
            vec!["winget.pro", "msstore", "winget", "winget-font"]
        );
        assert_eq!(sources[0].kind, SourceKind::Rest);
        assert_eq!(sources[0].arg, "https://api.winget.pro/feed");
        assert_eq!(sources[0].identifier, "api.winget.pro");
        assert_eq!(sources[0].trust_level, "Trusted");
        assert!(!sources[0].explicit);
        assert_eq!(sources[2].kind, SourceKind::PreIndexed);
        assert_eq!(sources[2].identifier, "Microsoft.Winget.Source_8wekyb3d8bbwe");
        assert!(!sources[2].explicit);
    }

    #[test]
    fn system_winget_export_parses_wrapped_sources() {
        let output = r#"{
  "Sources": [
    {
      "Name": "corp",
      "Type": "Microsoft.Rest",
      "Arg": "https://packages.contoso.test/api",
      "Identifier": "Contoso.Rest",
      "TrustLevel": "Trusted",
      "Explicit": true,
      "Priority": 9
    }
  ]
}"#;

        let sources = parse_system_winget_source_export(output).expect("source export");
        let source = sources.first().expect("source");
        assert_eq!(sources.len(), 1);
        assert_eq!(source.name, "corp");
        assert_eq!(source.kind, SourceKind::Rest);
        assert_eq!(source.identifier, "Contoso.Rest");
        assert_eq!(source.trust_level, "Trusted");
        assert!(source.explicit);
        assert_eq!(source.priority, 9);
    }

    #[test]
    fn system_winget_source_store_detects_secure_settings_stub() {
        assert!(is_secure_settings_stub(Some(
            "SHA256: d52f7aa273206e81585b714fc627ecb6f6e17b6aeba7b28025124da0d25db334"
        )));
        assert!(!is_secure_settings_stub(Some("Sources:\n  - Name: winget\n")));
    }

    #[test]
    fn system_winget_source_store_builds_add_arguments() {
        let args = build_winget_source_add_arguments(
            "corp",
            "https://packages.contoso.test/api",
            SourceKind::Rest,
            "Trusted",
            true,
        );

        assert_eq!(
            args,
            vec![
                "source",
                "add",
                "--name",
                "corp",
                "--arg",
                "https://packages.contoso.test/api",
                "--type",
                "Microsoft.Rest",
                "--disable-interactivity",
                "--trust-level",
                "trusted",
                "--explicit",
            ]
        );
    }

    fn fake_system_winget_source_export(_args: &[String]) -> Result<WingetSourceCommandResult> {
        Ok(WingetSourceCommandResult {
            exit_code: 0,
            stdout: r#"{"Arg":"https://api.contoso.test/feed","Data":"","Explicit":false,"Identifier":"api.contoso.test","Name":"contoso","TrustLevel":["Trusted"],"Type":"Microsoft.Rest"}
"#
            .to_owned(),
            stderr: String::new(),
        })
    }

    fn failing_system_winget_source_command(_args: &[String]) -> Result<WingetSourceCommandResult> {
        bail!("{SYSTEM_WINGET_PROGRAM_NAME} was not found on the PATH")
    }

    fn lock_system_winget_source_command_runner() -> std::sync::MutexGuard<'static, ()> {
        SYSTEM_WINGET_RUNNER_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn swap_system_winget_source_command_runner(runner: WingetSourceCommandRunner) -> WingetSourceCommandRunner {
        let mut current = SYSTEM_WINGET_SOURCE_COMMAND_RUNNER.write().expect("runner lock");
        let previous = *current;
        *current = runner;
        previous
    }

    fn search_path_of(directories: &[&Path]) -> OsString {
        std::env::join_paths(directories).expect("search path")
    }

    #[test]
    fn configured_system_winget_program_wins_over_the_search_path() {
        let configured = PathBuf::from("tools").join(SYSTEM_WINGET_PROGRAM_NAME);
        let on_path = PathBuf::from("windows");

        let program = resolve_system_winget_program_from(
            Some(configured.as_os_str().to_os_string()),
            None,
            Some(search_path_of(&[on_path.as_path()])),
            &Vec::new,
            &|candidate| candidate == configured || candidate == on_path.join(SYSTEM_WINGET_PROGRAM_NAME),
        )
        .expect("program");

        assert_eq!(program, configured);
    }

    #[test]
    fn configured_system_winget_directory_resolves_to_the_executable() {
        let directory = PathBuf::from("tools");
        let program = directory.join(SYSTEM_WINGET_PROGRAM_NAME);

        let resolved = resolve_system_winget_program_from(
            Some(directory.as_os_str().to_os_string()),
            None,
            None,
            &Vec::new,
            &|candidate| candidate == program,
        )
        .expect("program");

        assert_eq!(resolved, program);
    }

    #[test]
    fn configured_system_winget_program_that_is_missing_is_reported() {
        let error = resolve_system_winget_program_from(
            Some(PathBuf::from("tools").into_os_string()),
            None,
            None,
            &Vec::new,
            &|_| false,
        )
        .expect_err("missing configured program");

        assert!(
            error.to_string().contains(SYSTEM_WINGET_PROGRAM_ENV_VAR),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn system_winget_program_is_found_on_the_search_path() {
        let first = PathBuf::from("empty");
        let second = PathBuf::from("windows");
        let program = second.join(SYSTEM_WINGET_PROGRAM_NAME);

        let resolved = resolve_system_winget_program_from(
            None,
            None,
            Some(search_path_of(&[first.as_path(), second.as_path()])),
            &Vec::new,
            &|candidate| candidate == program,
        )
        .expect("program");

        assert_eq!(resolved, program);
    }

    #[test]
    fn system_winget_program_falls_back_to_the_app_installer_locations() {
        let on_path = PathBuf::from("windows");
        let alias_directory = PathBuf::from("WindowsApps");
        let program = alias_directory.join(SYSTEM_WINGET_PROGRAM_NAME);

        let resolved = resolve_system_winget_program_from(
            None,
            None,
            Some(search_path_of(&[on_path.as_path()])),
            &|| vec![alias_directory.clone()],
            &|candidate| candidate == program,
        )
        .expect("program");

        assert_eq!(resolved, program);
    }

    #[test]
    fn unresolvable_system_winget_program_points_at_the_environment_variable() {
        let error = resolve_system_winget_program_from(
            None,
            None,
            Some(search_path_of(&[Path::new("windows")])),
            &Vec::new,
            &|_| false,
        )
        .expect_err("no program");

        assert!(
            error.to_string().contains(SYSTEM_WINGET_PROGRAM_ENV_VAR),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn the_application_directory_keeps_precedence_over_the_search_path() {
        let application_directory = PathBuf::from("app");
        let on_path = PathBuf::from("windows");
        let bundled = application_directory.join(SYSTEM_WINGET_PROGRAM_NAME);
        let on_path_program = on_path.join(SYSTEM_WINGET_PROGRAM_NAME);

        let resolved = resolve_system_winget_program_from(
            None,
            Some(application_directory),
            Some(search_path_of(&[on_path.as_path()])),
            &Vec::new,
            &|candidate| candidate == bundled || candidate == on_path_program,
        )
        .expect("program");

        assert_eq!(resolved, bundled);
    }

    #[test]
    fn the_app_installer_locations_are_not_enumerated_when_the_path_resolves_winget() {
        let on_path = PathBuf::from("windows");
        let program = on_path.join(SYSTEM_WINGET_PROGRAM_NAME);
        let enumerated = AtomicBool::new(false);

        let resolved = resolve_system_winget_program_from(
            None,
            None,
            Some(search_path_of(&[on_path.as_path()])),
            &|| {
                enumerated.store(true, AtomicOrdering::SeqCst);
                Vec::new()
            },
            &|candidate| candidate == program,
        )
        .expect("program");

        assert_eq!(resolved, program);
        assert!(!enumerated.load(AtomicOrdering::SeqCst));
    }

    #[test]
    fn a_blank_configured_system_winget_program_falls_through_to_the_path() {
        let on_path = PathBuf::from("windows");
        let program = on_path.join(SYSTEM_WINGET_PROGRAM_NAME);

        let resolved = resolve_system_winget_program_from(
            Some(OsString::from(" ")),
            None,
            Some(search_path_of(&[on_path.as_path()])),
            &Vec::new,
            &|candidate| candidate == program,
        )
        .expect("program");

        assert_eq!(resolved, program);
    }

    #[test]
    fn mirror_freshness_follows_the_export_stamp_not_the_store_file() {
        let app_root = temp_app_root("mirror-freshness");
        assert!(!system_winget_mirror_is_fresh(&app_root, StdDuration::from_secs(900)));

        // A pre-indexed metadata save rewrites the mirror store without re-exporting.
        save_system_winget_mirror_store(&app_root, &SourceStore::default()).expect("save mirror");
        assert!(!system_winget_mirror_is_fresh(&app_root, StdDuration::from_secs(900)));

        stamp_system_winget_mirror_export(&app_root);
        assert!(system_winget_mirror_is_fresh(&app_root, StdDuration::from_secs(900)));
        assert!(!system_winget_mirror_is_fresh(&app_root, StdDuration::ZERO));

        let _ = fs::remove_dir_all(&app_root);
    }

    #[test]
    fn a_query_keeps_the_cached_mirror_when_the_system_winget_cannot_be_run() {
        let _runner_guard = lock_system_winget_source_command_runner();
        let app_root = temp_app_root("mirror-refresh-failure");
        let previous = swap_system_winget_source_command_runner(fake_system_winget_source_export);
        let opened = Repository::open_with_options(
            RepositoryOptions::new(app_root.clone()).with_source_mode(SourceMode::SystemWingetMirror),
        );
        swap_system_winget_source_command_runner(previous);

        let result = (|| -> Result<()> {
            let mut repository = opened?;
            let cached: Vec<String> = repository
                .list_sources()
                .into_iter()
                .map(|source| source.name)
                .collect();
            assert_eq!(cached, vec!["contoso".to_owned()]);

            let previous = swap_system_winget_source_command_runner(failing_system_winget_source_command);
            let warning = repository.refresh_system_winget_sources_for_query_with_max_age(StdDuration::ZERO);
            swap_system_winget_source_command_runner(previous);

            let warning = warning.expect("refresh warning");
            assert!(
                warning.contains("Could not refresh the system WinGet sources"),
                "{warning}"
            );
            let kept: Vec<String> = repository
                .list_sources()
                .into_iter()
                .map(|source| source.name)
                .collect();
            assert_eq!(kept, cached);
            Ok(())
        })();

        let _ = fs::remove_dir_all(&app_root);
        result.expect("cached mirror query");
    }

    #[test]
    fn a_query_does_not_re_export_a_fresh_mirror() {
        let _runner_guard = lock_system_winget_source_command_runner();
        let app_root = temp_app_root("mirror-refresh-fresh");
        let previous = swap_system_winget_source_command_runner(fake_system_winget_source_export);
        let opened = Repository::open_with_options(
            RepositoryOptions::new(app_root.clone()).with_source_mode(SourceMode::SystemWingetMirror),
        );
        swap_system_winget_source_command_runner(previous);

        let result = (|| -> Result<()> {
            let mut repository = opened?;
            let previous = swap_system_winget_source_command_runner(failing_system_winget_source_command);
            let warning = repository.refresh_system_winget_sources_for_query();
            swap_system_winget_source_command_runner(previous);

            assert!(warning.is_none(), "{warning:?}");
            Ok(())
        })();

        let _ = fs::remove_dir_all(&app_root);
        result.expect("fresh mirror query");
    }

    #[test]
    fn packaged_secure_settings_stub_delegates_to_system_winget_export() {
        let _runner_guard = lock_system_winget_source_command_runner();
        let original_runner = {
            let mut runner = SYSTEM_WINGET_SOURCE_COMMAND_RUNNER.write().expect("runner lock");
            let original = *runner;
            *runner = fake_system_winget_source_export;
            original
        };

        let result = load_packaged_store_from_streams(
            Some("SHA256: d52f7aa273206e81585b714fc627ecb6f6e17b6aeba7b28025124da0d25db334"),
            None,
        );

        {
            let mut runner = SYSTEM_WINGET_SOURCE_COMMAND_RUNNER.write().expect("runner lock");
            *runner = original_runner;
        }

        let store = result.expect("packaged store").expect("packaged store");
        let source = store.sources.first().expect("source");
        assert_eq!(store.sources.len(), 1);
        assert_eq!(source.name, "contoso");
        assert_eq!(source.kind, SourceKind::Rest);
    }

    #[test]
    fn system_winget_mirror_store_uses_private_cache_and_preserves_metadata() {
        let _runner_guard = lock_system_winget_source_command_runner();
        let original_runner = {
            let mut runner = SYSTEM_WINGET_SOURCE_COMMAND_RUNNER.write().expect("runner lock");
            let original = *runner;
            *runner = fake_system_winget_source_export;
            original
        };

        let app_root = temp_app_root("system-winget-mirror");
        let result = load_effective_source_store(&app_root, SourceMode::SystemWingetMirror);

        {
            let mut runner = SYSTEM_WINGET_SOURCE_COMMAND_RUNNER.write().expect("runner lock");
            *runner = original_runner;
        }

        let (mode, mut store) = result.expect("mirror store");
        assert_eq!(mode, EffectiveSourceMode::SystemWingetMirror);
        assert!(system_winget_mirror_store_path(&app_root).exists());
        assert!(
            !store_path(&app_root).exists(),
            "mirror mode must not write private sources.json"
        );

        let source = store.sources.first_mut().expect("source");
        source.last_update = Some(Utc::now());
        source.source_version = Some("cached-contract".to_owned());
        source.etag = Some("\"etag\"".to_owned());
        source.last_modified = Some("Wed, 03 Jun 2026 12:00:00 GMT".to_owned());
        save_system_winget_mirror_store(&app_root, &store).expect("save mirror");

        let original_runner = {
            let mut runner = SYSTEM_WINGET_SOURCE_COMMAND_RUNNER.write().expect("runner lock");
            let original = *runner;
            *runner = fake_system_winget_source_export;
            original
        };
        let refreshed = refresh_system_winget_mirror_store(&app_root);
        {
            let mut runner = SYSTEM_WINGET_SOURCE_COMMAND_RUNNER.write().expect("runner lock");
            *runner = original_runner;
        }

        let refreshed = refreshed.expect("refresh mirror");
        let source = refreshed.sources.first().expect("source");
        assert_eq!(source.source_version.as_deref(), Some("cached-contract"));
        assert_eq!(source.etag.as_deref(), Some("\"etag\""));
        assert_eq!(
            source_state_dir_with_keying(&app_root, source, true),
            app_root.join("sources").join("api.contoso.test")
        );
        assert_eq!(
            source_state_dir_with_keying(&app_root, source, false),
            app_root.join("sources").join("contoso")
        );

        let _ = fs::remove_dir_all(&app_root);
    }

    #[test]
    fn source_metadata_and_named_reset_round_trip() {
        let app_root = temp_app_root("source-reset");
        let result = (|| -> Result<()> {
            let mut repository = Repository::open_with_options(RepositoryOptions::new(app_root.clone()))?;
            repository.add_source_with_metadata(
                "test",
                "https://example.com/test",
                SourceKind::Rest,
                Some("trusted"),
                true,
                4,
            )?;

            repository.edit_source("test", Some(false), None)?;
            let edited = repository
                .list_sources()
                .into_iter()
                .find(|source| source.name == "test")
                .expect("source");
            assert_eq!(edited.trust_level, "Trusted");
            assert!(!edited.explicit);
            assert_eq!(edited.priority, 4);

            repository.reset_source("test")?;
            let reset = repository
                .list_sources()
                .into_iter()
                .find(|source| source.name == "test")
                .expect("source");
            assert_eq!(reset.trust_level, "Trusted");
            assert!(!reset.explicit);
            assert_eq!(reset.priority, 4);
            assert!(reset.last_update.is_none());
            assert!(reset.source_version.is_none());
            Ok(())
        })();

        let _ = fs::remove_dir_all(&app_root);
        result.expect("source metadata");
    }

    #[test]
    fn explicit_sources_are_skipped_by_default_search_resolution() {
        let app_root = temp_app_root("source-resolution");
        let result = (|| -> Result<()> {
            let mut repository = Repository::open_with_options(RepositoryOptions::new(app_root.clone()))?;
            repository.add_source_with_metadata(
                "explicit-test",
                "https://example.com/explicit",
                SourceKind::Rest,
                Some("trusted"),
                true,
                10,
            )?;

            let indexes = repository.resolve_source_indexes(None)?;
            let names: Vec<_> = indexes
                .into_iter()
                .map(|index| repository.list_sources()[index].name.clone())
                .collect();
            assert!(!names.iter().any(|name| name == "explicit-test"));
            Ok(())
        })();

        let _ = fs::remove_dir_all(&app_root);
        result.expect("source resolution");
    }

    #[test]
    fn source_resolution_accepts_source_identifier() {
        let app_root = temp_app_root("source-identifier-resolution");
        let result = (|| -> Result<()> {
            let mut repository = Repository::open_with_options(RepositoryOptions::new(app_root.clone()))?;
            repository.add_source_with_metadata(
                "winget.pro",
                "https://api.winget.pro/feed",
                SourceKind::Rest,
                Some("trusted"),
                false,
                0,
            )?;
            repository.store.sources[0].identifier = "api.winget.pro".to_owned();

            let indexes = repository.resolve_source_indexes(Some("api.winget.pro"))?;
            assert_eq!(indexes, vec![0]);
            Ok(())
        })();

        let _ = fs::remove_dir_all(&app_root);
        result.expect("source identifier resolution");
    }

    #[test]
    fn show_metadata_retries_winget_manager_alias_only_for_clean_misses() {
        let query = PackageQuery {
            id: Some("tessl.tessl".to_owned()),
            source: Some("winget".to_owned()),
            exact: true,
            ..PackageQuery::default()
        };
        let clean_miss = SearchLocatedResult {
            matches: Vec::new(),
            warnings: Vec::new(),
            failures: Vec::new(),
            truncated: false,
        };
        assert!(should_retry_show_across_system_winget_sources(
            true,
            &query,
            &clean_miss
        ));

        let private_mode = false;
        assert!(!should_retry_show_across_system_winget_sources(
            private_mode,
            &query,
            &clean_miss
        ));

        let explicit_custom_source = PackageQuery {
            source: Some("winget.pro".to_owned()),
            ..query.clone()
        };
        assert!(!should_retry_show_across_system_winget_sources(
            true,
            &explicit_custom_source,
            &clean_miss
        ));

        let failed_source = SearchLocatedResult {
            failures: vec![SourceSearchFailure {
                source_name: "winget".to_owned(),
                message: "network failure".to_owned(),
            }],
            ..clean_miss
        };
        assert!(!should_retry_show_across_system_winget_sources(
            true,
            &query,
            &failed_source
        ));
    }

    #[test]
    fn user_and_admin_settings_round_trip() {
        let app_root = temp_app_root("settings");
        let result = (|| -> Result<()> {
            let repository = Repository::open_with_options(RepositoryOptions::new(app_root.clone()))?;
            repository.set_user_settings(
                &serde_json::json!({
                    "visual": {
                        "progressBar": "retro"
                    }
                }),
                false,
            )?;
            repository.set_user_settings(
                &serde_json::json!({
                    "experimentalFeatures": {
                        "directMSI": true
                    }
                }),
                true,
            )?;

            let user_settings = repository.get_user_settings()?;
            assert_eq!(
                user_settings["visual"]["progressBar"],
                serde_json::Value::String("retro".to_owned())
            );
            assert_eq!(
                user_settings["experimentalFeatures"]["directMSI"],
                serde_json::Value::Bool(true)
            );
            assert!(repository.test_user_settings(
                &serde_json::json!({
                    "experimentalFeatures": {
                        "directMSI": true
                    }
                }),
                true
            )?);

            repository.set_admin_setting("LocalManifestFiles", true)?;
            repository.set_admin_setting("InstallerHashOverride", true)?;
            let admin_settings = repository.get_admin_settings()?;
            assert_eq!(admin_settings["LocalManifestFiles"], serde_json::Value::Bool(true));
            assert_eq!(admin_settings["InstallerHashOverride"], serde_json::Value::Bool(true));

            repository.reset_admin_setting(Some("LocalManifestFiles"), false)?;
            let reset_one = repository.get_admin_settings()?;
            assert_eq!(reset_one["LocalManifestFiles"], serde_json::Value::Bool(false));

            repository.reset_admin_setting(None, true)?;
            let reset_all = repository.get_admin_settings()?;
            for name in Repository::supported_admin_settings() {
                assert_eq!(reset_all[*name], serde_json::Value::Bool(false));
            }
            Ok(())
        })();

        let _ = fs::remove_dir_all(&app_root);
        result.expect("settings");
    }

    #[test]
    fn show_result_structured_document_is_manifest_oriented() {
        let result = ShowResult {
            package: SearchMatch {
                source_name: "winget".to_owned(),
                source_kind: SourceKind::PreIndexed,
                id: "Test.Package".to_owned(),
                name: "Test Package".to_owned(),
                moniker: Some("testpkg".to_owned()),
                version: Some("1.2.3".to_owned()),
                channel: Some("stable".to_owned()),
                match_criteria: Some("Id".to_owned()),
            },
            manifest: Manifest {
                id: "Test.Package".to_owned(),
                name: "Test Package".to_owned(),
                version: "1.2.3".to_owned(),
                channel: "stable".to_owned(),
                publisher: Some("Contoso".to_owned()),
                description: Some("Structured output".to_owned()),
                moniker: Some("testpkg".to_owned()),
                package_url: None,
                publisher_url: None,
                publisher_support_url: None,
                license: None,
                license_url: None,
                privacy_url: None,
                author: None,
                copyright: None,
                copyright_url: None,
                release_notes: None,
                release_notes_url: None,
                tags: vec!["utility".to_owned()],
                agreements: Vec::new(),
                package_dependencies: vec!["Microsoft.VCRedist.2015+.x64".to_owned()],
                documentation: vec![Documentation {
                    label: Some("Docs".to_owned()),
                    url: "https://example.test/docs".to_owned(),
                }],
                icons: vec![PackageIcon {
                    icon_url: Some("https://example.test/default-256.ico".to_owned()),
                    icon_file_type: Some("ico".to_owned()),
                    icon_resolution: Some("256x256".to_owned()),
                    icon_theme: Some("default".to_owned()),
                    icon_sha256: Some("DEF456".to_owned()),
                }],
                installers: vec![Installer {
                    architecture: Some("x64".to_owned()),
                    installer_type: Some("msix".to_owned()),
                    url: Some("https://example.test/Test.Package.msix".to_owned()),
                    sha256: Some("ABC123".to_owned()),
                    product_code: None,
                    msstore_product_identifier: None,
                    locale: Some("en-US".to_owned()),
                    scope: Some("machine".to_owned()),
                    release_date: None,
                    package_family_name: None,
                    upgrade_code: None,
                    platforms: Vec::new(),
                    minimum_os_version: None,
                    switches: InstallerSwitches {
                        silent: Some("/quiet".to_owned()),
                        ..InstallerSwitches::default()
                    },
                    commands: vec!["testpkg".to_owned()],
                    package_dependencies: vec!["Microsoft.UI.Xaml.2.8".to_owned()],
                    require_explicit_upgrade: false,
                    nested_installer_type: None,
                    nested_installer_files: Vec::new(),
                    installer_success_codes: Vec::new(),
                    expected_return_codes: Vec::new(),
                    ..Installer::default()
                }],
                homebrew: None,
                require_explicit_upgrade: false,
            },
            selected_installer: Some(Installer {
                architecture: Some("x64".to_owned()),
                installer_type: Some("msix".to_owned()),
                url: Some("https://example.test/Test.Package.msix".to_owned()),
                sha256: Some("ABC123".to_owned()),
                product_code: None,
                msstore_product_identifier: None,
                locale: Some("en-US".to_owned()),
                scope: Some("machine".to_owned()),
                release_date: None,
                package_family_name: None,
                upgrade_code: None,
                platforms: Vec::new(),
                minimum_os_version: None,
                switches: InstallerSwitches {
                    silent: Some("/quiet".to_owned()),
                    ..InstallerSwitches::default()
                },
                commands: vec!["testpkg".to_owned()],
                package_dependencies: vec!["Microsoft.UI.Xaml.2.8".to_owned()],
                require_explicit_upgrade: false,
                nested_installer_type: None,
                nested_installer_files: Vec::new(),
                installer_success_codes: Vec::new(),
                expected_return_codes: Vec::new(),
                ..Installer::default()
            }),
            cached_files: vec![PathBuf::from(r"C:\temp\cache\Test.Package.yaml")],
            warnings: vec!["cache warmed".to_owned()],
            manifest_documents: JsonValue::Array(vec![
                serde_json::json!({
                    "PackageIdentifier": "Test.Package",
                    "PackageVersion": "1.2.3",
                    "DefaultLocale": "en-US",
                    "ManifestType": "version",
                    "ManifestVersion": "1.10.0"
                }),
                serde_json::json!({
                    "PackageIdentifier": "Test.Package",
                    "PackageVersion": "1.2.3",
                    "PackageLocale": "en-US",
                    "PackageName": "Test Package",
                    "Publisher": "Example",
                    "License": "MIT",
                    "ShortDescription": "Structured output",
                    "Icons": [
                        {
                            "IconUrl": "https://example.test/default-256.ico",
                            "IconFileType": "ico",
                            "IconResolution": "256x256",
                            "IconTheme": "default",
                            "IconSha256": "DEF456"
                        }
                    ],
                    "ManifestType": "defaultLocale",
                    "ManifestVersion": "1.10.0"
                }),
                serde_json::json!({
                    "PackageIdentifier": "Test.Package",
                    "PackageVersion": "1.2.3",
                    "ManifestType": "installer",
                    "ManifestVersion": "1.10.0",
                    "Installers": [
                        {
                            "Architecture": "x64",
                            "InstallerType": "msix",
                            "InstallerUrl": "https://example.test/Test.Package.msix",
                            "InstallerSha256": "ABC123",
                            "Commands": ["testpkg"],
                            "InstallerSwitches": { "Silent": "/quiet" },
                            "Dependencies": {
                                "PackageDependencies": [
                                    { "PackageIdentifier": "Microsoft.VCRedist.2015+.x64" }
                                ]
                            }
                        }
                    ]
                }),
            ]),
        };

        let document = result.structured_document();

        assert_eq!(document["ManifestType"].as_str(), Some("singleton"));
        assert_eq!(document["ManifestVersion"].as_str(), Some("1.10.0"));
        assert_eq!(document["PackageLocale"].as_str(), Some("en-US"));
        assert_eq!(
            document["Installers"][0]["Dependencies"]["PackageDependencies"][0]["PackageIdentifier"].as_str(),
            Some("Microsoft.VCRedist.2015+.x64")
        );
        assert_eq!(document["Installers"][0]["Commands"][0].as_str(), Some("testpkg"));
        assert_eq!(
            document["Installers"][0]["InstallerSwitches"]["Silent"].as_str(),
            Some("/quiet")
        );
        assert_eq!(
            document["IconUrl"].as_str(),
            Some("https://example.test/default-256.ico")
        );
        assert_eq!(document["Icon"]["IconFileType"].as_str(), Some("ico"));
        assert_eq!(
            document["Icons"][0]["IconUrl"].as_str(),
            Some("https://example.test/default-256.ico")
        );
    }

    #[test]
    fn manifest_parses_require_explicit_upgrade_at_top_level() {
        // Top-level RequireExplicitUpgrade flag should propagate to
        // Manifest.require_explicit_upgrade. winget catalogs typically
        // place the flag here for browser packages and similar
        // self-updating apps that opt out of bulk `upgrade`.
        let yaml = r#"
PackageIdentifier: Test.Package
PackageVersion: 1.2.3
DefaultLocale: en-US
ManifestType: singleton
ManifestVersion: 1.10.0
PackageLocale: en-US
PackageName: Test Package
Publisher: Example
License: MIT
ShortDescription: explicit-upgrade fixture
RequireExplicitUpgrade: true
Installers:
  - Architecture: x64
    InstallerType: exe
    InstallerUrl: https://example.test/Test.Package.exe
    InstallerSha256: ABC123
"#;
        let manifest = parse_yaml_manifest(yaml.as_bytes()).expect("parse");
        assert!(manifest.require_explicit_upgrade);
    }

    #[test]
    fn manifest_parses_require_explicit_upgrade_on_installer() {
        // Per-installer flag — only one of several installers declares it,
        // but the Manifest aggregate must still be `true` because the user
        // could pick that installer when upgrading.
        let yaml = r#"
PackageIdentifier: Test.Package
PackageVersion: 1.2.3
DefaultLocale: en-US
ManifestType: singleton
ManifestVersion: 1.10.0
PackageLocale: en-US
PackageName: Test Package
Publisher: Example
License: MIT
ShortDescription: explicit-upgrade fixture
Installers:
  - Architecture: x64
    InstallerType: exe
    InstallerUrl: https://example.test/Test.Package.x64.exe
    InstallerSha256: ABC123
  - Architecture: arm64
    InstallerType: exe
    InstallerUrl: https://example.test/Test.Package.arm64.exe
    InstallerSha256: DEF456
    RequireExplicitUpgrade: true
"#;
        let manifest = parse_yaml_manifest(yaml.as_bytes()).expect("parse");
        assert!(manifest.require_explicit_upgrade);
        assert!(!manifest.installers[0].require_explicit_upgrade);
        assert!(manifest.installers[1].require_explicit_upgrade);
    }

    #[test]
    fn manifest_without_require_explicit_upgrade_defaults_to_false() {
        let yaml = r#"
PackageIdentifier: Test.Package
PackageVersion: 1.2.3
DefaultLocale: en-US
ManifestType: singleton
ManifestVersion: 1.10.0
PackageLocale: en-US
PackageName: Test Package
Publisher: Example
License: MIT
ShortDescription: baseline fixture
Installers:
  - Architecture: x64
    InstallerType: exe
    InstallerUrl: https://example.test/Test.Package.exe
    InstallerSha256: ABC123
"#;
        let manifest = parse_yaml_manifest(yaml.as_bytes()).expect("parse");
        assert!(!manifest.require_explicit_upgrade);
    }

    #[test]
    fn manifest_parses_icons_and_selects_best_icon_from_yaml() {
        let yaml = r#"
PackageIdentifier: Test.Package
PackageVersion: 1.2.3
DefaultLocale: en-US
ManifestType: singleton
ManifestVersion: 1.10.0
PackageLocale: en-US
PackageName: Test Package
Publisher: Example
License: MIT
ShortDescription: icon fixture
Icons:
  - IconUrl: https://example.test/dark-512.png
    IconFileType: png
    IconResolution: 512x512
    IconTheme: dark
    IconSha256: DARK
  - IconUrl: https://example.test/default-64.png
    IconFileType: png
    IconResolution: 64x64
    IconTheme: default
  - IconUrl: https://example.test/default-256.ico
    IconFileType: ico
    IconResolution: 256x256
    IconTheme: default
  - IconFileType: png
    IconResolution: 1024x1024
Installers:
  - Architecture: x64
    InstallerType: exe
    InstallerUrl: https://example.test/Test.Package.exe
    InstallerSha256: ABC123
"#;
        let manifest = parse_yaml_manifest(yaml.as_bytes()).expect("parse");

        assert_eq!(manifest.icons.len(), 4);
        assert_eq!(
            manifest.icons[0].icon_url.as_deref(),
            Some("https://example.test/dark-512.png")
        );
        assert_eq!(manifest.icon_url(), Some("https://example.test/default-256.ico"));
        let selected = manifest.icon().expect("selected icon");
        assert_eq!(selected.icon_file_type.as_deref(), Some("ico"));
        assert_eq!(selected.icon_resolution.as_deref(), Some("256x256"));
    }

    #[test]
    fn manifest_without_icons_returns_empty_icon_list_and_no_selection() {
        let yaml = r#"
PackageIdentifier: Test.Package
PackageVersion: 1.2.3
DefaultLocale: en-US
ManifestType: singleton
ManifestVersion: 1.10.0
PackageLocale: en-US
PackageName: Test Package
Publisher: Example
License: MIT
ShortDescription: no-icon fixture
Installers:
  - Architecture: x64
    InstallerType: exe
    InstallerUrl: https://example.test/Test.Package.exe
    InstallerSha256: ABC123
"#;
        let manifest = parse_yaml_manifest(yaml.as_bytes()).expect("parse");

        assert!(manifest.icons.is_empty());
        assert!(manifest.icon().is_none());
        assert!(manifest.icon_url().is_none());
    }

    #[test]
    fn rest_manifest_parses_icons_from_default_locale() {
        let response = serde_json::json!({
            "Data": {
                "PackageIdentifier": "Test.Package",
                "Versions": [
                    {
                        "PackageVersion": "1.2.3",
                        "DefaultLocale": {
                            "PackageName": "Test Package",
                            "Publisher": "Example",
                            "ShortDescription": "REST icon fixture",
                            "Icons": [
                                {
                                    "IconUrl": "https://example.test/default-128.png",
                                    "IconFileType": "png",
                                    "IconResolution": "128x128",
                                    "IconTheme": "default"
                                },
                                {
                                    "IconUrl": "https://example.test/default-256.ico",
                                    "IconFileType": "ico",
                                    "IconResolution": "256x256"
                                }
                            ]
                        },
                        "Installers": [
                            {
                                "Architecture": "x64",
                                "InstallerType": "exe",
                                "InstallerUrl": "https://example.test/Test.Package.exe",
                                "InstallerSha256": "ABC123"
                            }
                        ],
                        "ManifestVersion": "1.10.0"
                    }
                ],
                "ManifestVersion": "1.10.0"
            }
        });
        let bytes = serde_json::to_vec(&response).expect("json");

        let (manifest, document) = parse_rest_manifest(&bytes, "Test.Package", "1.2.3", "").expect("parse");

        assert_eq!(manifest.icons.len(), 2);
        assert_eq!(manifest.icon_url(), Some("https://example.test/default-256.ico"));
        assert_eq!(
            document["Icons"][0]["IconUrl"].as_str(),
            Some("https://example.test/default-128.png")
        );
    }

    #[test]
    fn upgrade_filter_hides_require_explicit_upgrade_by_default() {
        // winget hides `RequireExplicitUpgrade` rows from bulk `upgrade`
        // (Edge, Steam, Discord). pinget must do the same — the filter is
        // the only gate that enforces it.
        let mut pkg = InstalledPackage {
            name: "Edge".to_owned(),
            local_id: r"ARP\Machine\X64\Edge".to_owned(),
            installed_version: "100.0".to_owned(),
            publisher: None,
            scope: Some("Machine".to_owned()),
            installer_category: Some("exe".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: Some(SearchMatch {
                source_name: "winget".to_owned(),
                source_kind: SourceKind::PreIndexed,
                id: "Microsoft.Edge".to_owned(),
                name: "Microsoft Edge".to_owned(),
                moniker: None,
                version: Some("110.0".to_owned()),
                channel: None,
                match_criteria: None,
            }),
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: true,
            correlated_lacks_compatible_installer: false,
        };
        let bulk_query = ListQuery {
            upgrade_only: true,
            ..ListQuery::default()
        };
        assert!(
            !installed_package_matches_upgrade_filter(&pkg, &bulk_query),
            "RequireExplicitUpgrade row must be hidden from bulk upgrade"
        );

        // When the user explicitly targets it by id, winget shows it —
        // pinget must do the same so `pinget upgrade Microsoft.Edge` works.
        let filtered_query = ListQuery {
            upgrade_only: true,
            id: Some("Microsoft.Edge".to_owned()),
            ..ListQuery::default()
        };
        assert!(
            installed_package_matches_upgrade_filter(&pkg, &filtered_query),
            "RequireExplicitUpgrade row must surface when the user filters for it explicitly"
        );

        // Without the flag, the row appears in bulk upgrade as usual.
        pkg.correlated_requires_explicit_upgrade = false;
        assert!(installed_package_matches_upgrade_filter(&pkg, &bulk_query));
    }

    #[test]
    fn upgrade_filter_hides_lacks_compatible_installer_by_default() {
        let mut pkg = InstalledPackage {
            name: "Foo".to_owned(),
            local_id: r"ARP\Machine\X64\Foo".to_owned(),
            installed_version: "1.0".to_owned(),
            publisher: None,
            scope: Some("Machine".to_owned()),
            installer_category: Some("exe".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: Some(SearchMatch {
                source_name: "winget".to_owned(),
                source_kind: SourceKind::PreIndexed,
                id: "Test.Foo".to_owned(),
                name: "Foo".to_owned(),
                moniker: None,
                version: Some("2.0".to_owned()),
                channel: None,
                match_criteria: None,
            }),
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: true,
        };
        let bulk_query = ListQuery {
            upgrade_only: true,
            ..ListQuery::default()
        };
        assert!(!installed_package_matches_upgrade_filter(&pkg, &bulk_query));

        // Explicit `--id` still surfaces it.
        let filtered_query = ListQuery {
            upgrade_only: true,
            id: Some("Test.Foo".to_owned()),
            ..ListQuery::default()
        };
        assert!(installed_package_matches_upgrade_filter(&pkg, &filtered_query));

        // Cleared flag → visible in bulk.
        pkg.correlated_lacks_compatible_installer = false;
        assert!(installed_package_matches_upgrade_filter(&pkg, &bulk_query));
    }

    fn synthetic_manifest_with_installer_arches(arches: &[&str]) -> Manifest {
        let installers = arches
            .iter()
            .map(|a| Installer {
                architecture: Some((*a).to_owned()),
                ..Installer::default()
            })
            .collect();
        Manifest {
            id: "Test".to_owned(),
            name: "Test".to_owned(),
            version: "1.0".to_owned(),
            channel: String::new(),
            publisher: None,
            description: None,
            moniker: None,
            package_url: None,
            publisher_url: None,
            publisher_support_url: None,
            license: None,
            license_url: None,
            privacy_url: None,
            author: None,
            copyright: None,
            copyright_url: None,
            release_notes: None,
            release_notes_url: None,
            tags: Vec::new(),
            agreements: Vec::new(),
            package_dependencies: Vec::new(),
            documentation: Vec::new(),
            icons: Vec::new(),
            installers,
            homebrew: None,
            require_explicit_upgrade: false,
        }
    }

    #[test]
    fn manifest_compatible_installer_neutral_always_matches() {
        // `neutral` is in every host's allowed list.
        assert!(manifest_has_compatible_installer(
            &synthetic_manifest_with_installer_arches(&["neutral"])
        ));
    }

    #[test]
    fn manifest_compatible_installer_empty_installers_pass_through() {
        // Manifest with no installers (e.g. a docs-only entry): nothing to
        // filter against, don't hide the row.
        assert!(manifest_has_compatible_installer(
            &synthetic_manifest_with_installer_arches(&[])
        ));
    }

    #[test]
    fn manifest_compatible_installer_rejects_alien_arch_only() {
        // `ppc` is in no host's allowed list — manifest has nothing runnable.
        assert!(!manifest_has_compatible_installer(
            &synthetic_manifest_with_installer_arches(&["ppc"])
        ));
    }

    #[test]
    fn manifest_compatible_installer_mixed_set_passes_if_any_match() {
        // Mixed list where at least `neutral` is in every host's preference.
        assert!(manifest_has_compatible_installer(
            &synthetic_manifest_with_installer_arches(&["ppc", "neutral"])
        ));
    }

    #[test]
    fn lookup_unique_normalized_identity_returns_unique_match() {
        // Single (norm_name, norm_publisher) intersection — happy path.
        let connection = Repository::open_sqlite_connection(PathBuf::from(":memory:")).expect("open in-memory db");
        execute_batch_sql(
            &connection,
            "CREATE TABLE norm_names2 (norm_name TEXT, package INT64);\n\
             CREATE TABLE norm_publishers2 (norm_publisher TEXT, package INT64);\n\
             INSERT INTO norm_names2 VALUES ('microsoftedge', 100);\n\
             INSERT INTO norm_publishers2 VALUES ('microsoft', 100);",
        )
        .expect("seed schema");

        let rowid = lookup_unique_normalized_identity(&connection, "microsoftedge", "microsoft")
            .expect("query")
            .expect("unique match");
        assert_eq!(rowid, 100);
    }

    fn shared_identity_fixture(field: &str) -> (Connection, InstalledPackage) {
        let connection = Repository::open_sqlite_connection(PathBuf::from(":memory:")).expect("open in-memory db");
        execute_batch_sql(
            &connection,
            "CREATE TABLE packages (rowid INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE productcodes2 (productcode TEXT, package INT64);
             CREATE TABLE upgradecodes2 (upgradecode TEXT, package INT64);
             CREATE TABLE pfns2 (pfn TEXT, package INT64);
             CREATE TABLE norm_names2 (norm_name TEXT, package INT64);
             CREATE TABLE norm_publishers2 (norm_publisher TEXT, package INT64);
             INSERT INTO packages VALUES (100, 'Google Chrome Dev'), (200, 'Google Chrome');
             INSERT INTO productcodes2 VALUES ('google chrome', 100), ('google chrome', 200);
             INSERT INTO upgradecodes2 VALUES ('google chrome', 100), ('google chrome', 200);
             INSERT INTO pfns2 VALUES ('google chrome', 100), ('google chrome', 200);
             INSERT INTO norm_names2 VALUES ('googlechrome', 200);
             INSERT INTO norm_publishers2 VALUES ('google', 200);",
        )
        .expect("seed shared identifiers");
        let package = InstalledPackage {
            name: "GOOGLE Chrome".to_owned(),
            local_id: "Google Chrome".to_owned(),
            installed_version: "158.0.8127.108".to_owned(),
            publisher: Some("Google".to_owned()),
            scope: None,
            installer_category: None,
            install_location: None,
            winget_package_identifier: None,
            winget_source_identifier: None,
            package_family_names: if field == "PackageFamilyName" {
                vec!["Google Chrome".to_owned()]
            } else {
                Vec::new()
            },
            product_codes: if field == "ProductCode" {
                vec!["Google Chrome".to_owned()]
            } else {
                Vec::new()
            },
            upgrade_codes: if field == "UpgradeCode" {
                vec!["Google Chrome".to_owned()]
            } else {
                Vec::new()
            },
            correlated: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        (connection, package)
    }

    #[test]
    fn identity_match_v2_disambiguates_shared_identifiers_by_display_name() {
        for field in ["ProductCode", "UpgradeCode", "PackageFamilyName"] {
            let (connection, package) = shared_identity_fixture(field);
            assert_eq!(
                lookup_identity_match_v2(&connection, &package).expect("lookup"),
                Some((200, field)),
                "{field}"
            );
            // Changing insertion order must not change the chosen channel.
            execute_batch_sql(
                &connection,
                "DELETE FROM productcodes2;
                DELETE FROM upgradecodes2;
                DELETE FROM pfns2;
                INSERT INTO productcodes2 VALUES ('google chrome', 200), ('google chrome', 100);
                INSERT INTO upgradecodes2 VALUES ('google chrome', 200), ('google chrome', 100);
                INSERT INTO pfns2 VALUES ('google chrome', 200), ('google chrome', 100);",
            )
            .expect("reorder");
            assert_eq!(
                lookup_identity_match_v2(&connection, &package).expect("lookup"),
                Some((200, field)),
                "{field}"
            );
        }
    }

    #[test]
    fn identity_match_v2_leaves_ambiguous_names_for_normalized_fallback() {
        for field in ["ProductCode", "UpgradeCode", "PackageFamilyName"] {
            let (connection, mut package) = shared_identity_fixture(field);
            execute_batch_sql(
                &connection,
                "UPDATE packages SET name = 'Google Chrome' WHERE rowid = 100;",
            )
            .expect("tie");
            assert_eq!(
                lookup_identity_match_v2(&connection, &package).expect("lookup"),
                None,
                "{field}"
            );
            let normalized_name = name_normalization::normalize_name(&package.name);
            assert_eq!(
                lookup_installed_normalized_identity(&connection, &normalized_name, "google").expect("fallback"),
                Some(200)
            );
            for name in ["Unrelated Browser", ""] {
                package.name = name.to_owned();
                assert_eq!(
                    lookup_identity_match_v2(&connection, &package).expect("lookup"),
                    None,
                    "{field}: {name}"
                );
            }
        }
    }

    #[test]
    fn identity_match_v2_preserves_unique_identifiers_and_upgrade_precedence() {
        let (connection, mut package) = shared_identity_fixture("ProductCode");
        execute_batch_sql(
            &connection,
            "DELETE FROM productcodes2;
            INSERT INTO productcodes2 VALUES ('google chrome', 100), ('google chrome', 100);
            DELETE FROM upgradecodes2;
            INSERT INTO upgradecodes2 VALUES ('chrome family', 200);",
        )
        .expect("unique identifiers");
        assert_eq!(
            lookup_identity_match_v2(&connection, &package).expect("lookup"),
            Some((100, "ProductCode"))
        );
        package.upgrade_codes = vec!["Chrome Family".to_owned()];
        assert_eq!(
            lookup_identity_match_v2(&connection, &package).expect("lookup"),
            Some((200, "UpgradeCode"))
        );
        package.package_family_names = vec!["Missing PFN".to_owned()];
        assert_eq!(
            lookup_identity_match_v2(&connection, &package).expect("lookup"),
            Some((200, "UpgradeCode"))
        );
    }

    #[test]
    fn lookup_installed_db_identity_match_returns_product_code_match() {
        let connection = Repository::open_sqlite_connection(PathBuf::from(":memory:")).expect("open in-memory db");
        execute_batch_sql(
            &connection,
            "CREATE TABLE ids (rowid INTEGER PRIMARY KEY, id TEXT NOT NULL);\n\
             CREATE TABLE names (rowid INTEGER PRIMARY KEY, name TEXT NOT NULL);\n\
             CREATE TABLE manifest (rowid INTEGER PRIMARY KEY, id INT64 NOT NULL, name INT64 NOT NULL);\n\
             CREATE TABLE productcodes (rowid INTEGER PRIMARY KEY, productcode TEXT NOT NULL);\n\
             CREATE TABLE productcodes_map (manifest INT64 NOT NULL, productcode INT64 NOT NULL);\n\
             INSERT INTO ids VALUES (1, 'Git.Git');\n\
             INSERT INTO names VALUES (1, 'Git');\n\
             INSERT INTO manifest VALUES (10, 1, 1);\n\
             INSERT INTO productcodes VALUES (20, 'git_is1');\n\
             INSERT INTO productcodes_map VALUES (10, 20);",
        )
        .expect("seed schema");
        let package = InstalledPackage {
            name: "Git".to_owned(),
            local_id: r"ARP\Machine\X64\Git_is1".to_owned(),
            installed_version: "2.54.0".to_owned(),
            publisher: None,
            scope: None,
            installer_category: None,
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: vec!["git_is1".to_owned()],
            upgrade_codes: Vec::new(),
            correlated: None,
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };

        let (id, name, matched_by) = lookup_installed_db_identity_match(&connection, &package)
            .expect("query")
            .expect("product code match");

        assert_eq!(id, "Git.Git");
        assert_eq!(name, "Git");
        assert_eq!(matched_by, "ProductCode");
    }

    #[test]
    fn lookup_unique_normalized_identity_rejects_ambiguous_match() {
        // Two distinct packages share the same (norm_name, norm_publisher)
        // — the Git case where both `Git.Git` and a hypothetical sibling
        // normalize identically. winget refuses to correlate when it can't
        // disambiguate; pinget must do the same.
        let connection = Repository::open_sqlite_connection(PathBuf::from(":memory:")).expect("open in-memory db");
        execute_batch_sql(
            &connection,
            "CREATE TABLE norm_names2 (norm_name TEXT, package INT64);\n\
             CREATE TABLE norm_publishers2 (norm_publisher TEXT, package INT64);\n\
             INSERT INTO norm_names2 VALUES ('git', 100), ('git', 200);\n\
             INSERT INTO norm_publishers2 VALUES ('thegitdevelopmentcommunity', 100), ('thegitdevelopmentcommunity', 200);",
        )
        .expect("seed schema");

        let rowid = lookup_unique_normalized_identity(&connection, "git", "thegitdevelopmentcommunity").expect("query");
        assert!(rowid.is_none(), "ambiguous match must not correlate");
    }

    #[test]
    fn lookup_unique_normalized_identity_requires_publisher_intersect() {
        // norm_name has multiple matches but only one shares its
        // norm_publisher with the installed package. Winget's intersect
        // logic still picks the right one — verify.
        let connection = Repository::open_sqlite_connection(PathBuf::from(":memory:")).expect("open in-memory db");
        execute_batch_sql(
            &connection,
            "CREATE TABLE norm_names2 (norm_name TEXT, package INT64);\n\
             CREATE TABLE norm_publishers2 (norm_publisher TEXT, package INT64);\n\
             INSERT INTO norm_names2 VALUES ('git', 100), ('git', 200);\n\
             INSERT INTO norm_publishers2 VALUES ('thegitdevelopmentcommunity', 100), ('microsoft', 200);",
        )
        .expect("seed schema");

        let rowid = lookup_unique_normalized_identity(&connection, "git", "thegitdevelopmentcommunity").expect("query");
        assert_eq!(rowid, Some(100));
    }

    #[test]
    fn lookup_unique_normalized_identity_misses_when_publisher_does_not_match() {
        // Name matches but no publisher row for that package id —
        // intersection is empty so we don't correlate.
        let connection = Repository::open_sqlite_connection(PathBuf::from(":memory:")).expect("open in-memory db");
        execute_batch_sql(
            &connection,
            "CREATE TABLE norm_names2 (norm_name TEXT, package INT64);\n\
             CREATE TABLE norm_publishers2 (norm_publisher TEXT, package INT64);\n\
             INSERT INTO norm_names2 VALUES ('foo', 100);\n\
             INSERT INTO norm_publishers2 VALUES ('bar', 200);",
        )
        .expect("seed schema");

        let rowid = lookup_unique_normalized_identity(&connection, "foo", "bar").expect("query");
        assert!(
            rowid.is_none(),
            "name matches package 100 but publisher matches 200 — no intersection"
        );
    }

    #[test]
    fn parse_yaml_manifest_bundle_keeps_numeric_looking_version_text() {
        let yaml = r#"
PackageIdentifier: Test.Package
PackageVersion: 1.10
DefaultLocale: en-US
ManifestType: version
ManifestVersion: 1.10.0
---
PackageIdentifier: Test.Package
PackageVersion: 1.10
PackageLocale: en-US
PackageName: Test Package
Publisher: Example
ManifestType: defaultLocale
ManifestVersion: 1.10.0
---
PackageIdentifier: Test.Package
PackageVersion: 1.10
ManifestType: installer
ManifestVersion: 1.10.0
Installers:
  - Architecture: x64
    InstallerType: exe
    InstallerUrl: https://example.test/Test.Package.exe
    InstallerSha256: ABC123
"#;

        let (manifest, documents) = parse_yaml_manifest_bundle(yaml.as_bytes()).expect("bundle");
        assert_eq!(manifest.version, "1.10");
        assert_eq!(documents["PackageVersion"].as_str(), Some("1.10"));
    }

    #[test]
    fn parse_yaml_manifest_bundle_returns_singleton_document() {
        let yaml = r#"
PackageIdentifier: Test.Package
PackageVersion: 1.2.3
DefaultLocale: en-US
ManifestType: version
ManifestVersion: 1.10.0
---
PackageIdentifier: Test.Package
PackageVersion: 1.2.3
PackageLocale: en-US
PackageName: Test Package
Publisher: Example
License: MIT
ShortDescription: Structured output
ManifestType: defaultLocale
ManifestVersion: 1.10.0
---
PackageIdentifier: Test.Package
PackageVersion: 1.2.3
ManifestType: installer
ManifestVersion: 1.10.0
Installers:
  - Architecture: x64
    InstallerType: exe
    InstallerUrl: https://example.test/Test.Package.exe
    InstallerSha256: ABC123
"#;

        let (_manifest, documents) = parse_yaml_manifest_bundle(yaml.as_bytes()).expect("bundle");

        assert_eq!(documents["ManifestType"].as_str(), Some("singleton"));
        assert_eq!(documents["PackageIdentifier"].as_str(), Some("Test.Package"));
        assert_eq!(documents["PackageName"].as_str(), Some("Test Package"));
    }

    #[test]
    fn collapse_structured_documents_returns_plural_show_documents() {
        let documents = collapse_structured_documents(&[
            JsonValue::Array(vec![
                serde_json::json!({
                    "PackageIdentifier": "Test.Package.One",
                    "PackageVersion": "1.0.0",
                    "DefaultLocale": "en-US",
                    "ManifestType": "version",
                    "ManifestVersion": "1.10.0"
                }),
                serde_json::json!({
                    "PackageIdentifier": "Test.Package.One",
                    "PackageVersion": "1.0.0",
                    "PackageLocale": "en-US",
                    "PackageName": "Test Package One",
                    "ManifestType": "defaultLocale",
                    "ManifestVersion": "1.10.0"
                }),
                serde_json::json!({
                    "PackageIdentifier": "Test.Package.One",
                    "PackageVersion": "1.0.0",
                    "ManifestType": "installer",
                    "ManifestVersion": "1.10.0",
                    "Installers": [
                        {
                            "Architecture": "x64",
                            "InstallerType": "exe",
                            "InstallerUrl": "https://example.test/one.exe",
                            "InstallerSha256": "ABC123"
                        }
                    ]
                }),
            ]),
            serde_json::json!({
                "PackageIdentifier": "Test.Package.Two",
                "PackageVersion": "2.0.0",
                "PackageLocale": "en-US",
                "PackageName": "Test Package Two",
                "ManifestType": "singleton",
                "ManifestVersion": "1.12.0"
            }),
        ]);

        assert_eq!(documents.len(), 2);
        assert_eq!(documents[0]["ManifestType"].as_str(), Some("singleton"));
        assert_eq!(documents[0]["PackageIdentifier"].as_str(), Some("Test.Package.One"));
        assert_eq!(documents[0]["PackageName"].as_str(), Some("Test Package One"));
        assert_eq!(documents[1]["ManifestType"].as_str(), Some("singleton"));
        assert_eq!(documents[1]["PackageIdentifier"].as_str(), Some("Test.Package.Two"));
    }

    #[test]
    fn unsupported_action_result_marks_noop_and_warning() {
        let result = unsupported_action_result("Contoso.App", "1.2.3", "install", INSTALL_UNSUPPORTED_WARNING);

        assert!(result.success);
        assert!(result.no_op);
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.warnings, vec![INSTALL_UNSUPPORTED_WARNING.to_owned()]);
    }

    #[test]
    fn create_install_no_op_result_honors_no_upgrade() {
        let mut request = InstallRequest::new(PackageQuery {
            id: Some("Contoso.App".to_owned()),
            ..PackageQuery::default()
        });
        request.no_upgrade = true;

        let manifest = Manifest {
            id: "Contoso.App".to_owned(),
            name: "Contoso App".to_owned(),
            version: "2.0.0".to_owned(),
            channel: String::new(),
            publisher: None,
            description: None,
            moniker: None,
            package_url: None,
            publisher_url: None,
            publisher_support_url: None,
            license: None,
            license_url: None,
            privacy_url: None,
            author: None,
            copyright: None,
            copyright_url: None,
            release_notes: None,
            release_notes_url: None,
            tags: Vec::new(),
            agreements: Vec::new(),
            package_dependencies: Vec::new(),
            documentation: Vec::new(),
            icons: Vec::new(),
            installers: Vec::new(),
            homebrew: None,
            require_explicit_upgrade: false,
        };
        let existing = ListMatch {
            name: "Contoso App".to_owned(),
            id: "Contoso.App".to_owned(),
            local_id: "Contoso.App".to_owned(),
            installed_version: "1.0.0".to_owned(),
            available_version: Some("2.0.0".to_owned()),
            source_name: Some("winget".to_owned()),
            publisher: None,
            scope: None,
            installer_category: None,
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
        };

        let result =
            Repository::create_install_no_op_result(&request, &manifest, Some(&existing)).expect("no-op result");

        assert!(result.success);
        assert!(result.no_op);
        assert_eq!(result.version, "1.0.0");
        assert_eq!(
            result.warnings,
            vec!["Package is already installed; skipping because --no-upgrade was specified.".to_owned()]
        );
    }

    #[test]
    fn create_install_no_op_result_skips_reinstall_when_current() {
        let request = InstallRequest::new(PackageQuery {
            id: Some("Contoso.App".to_owned()),
            ..PackageQuery::default()
        });

        let manifest = Manifest {
            id: "Contoso.App".to_owned(),
            name: "Contoso App".to_owned(),
            version: "2.0.0".to_owned(),
            channel: String::new(),
            publisher: None,
            description: None,
            moniker: None,
            package_url: None,
            publisher_url: None,
            publisher_support_url: None,
            license: None,
            license_url: None,
            privacy_url: None,
            author: None,
            copyright: None,
            copyright_url: None,
            release_notes: None,
            release_notes_url: None,
            tags: Vec::new(),
            agreements: Vec::new(),
            package_dependencies: Vec::new(),
            documentation: Vec::new(),
            icons: Vec::new(),
            installers: Vec::new(),
            homebrew: None,
            require_explicit_upgrade: false,
        };
        let existing = ListMatch {
            name: "Contoso App".to_owned(),
            id: "Contoso.App".to_owned(),
            local_id: "Contoso.App".to_owned(),
            installed_version: "2.0.0".to_owned(),
            available_version: Some("2.0.0".to_owned()),
            source_name: Some("winget".to_owned()),
            publisher: None,
            scope: None,
            installer_category: None,
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
        };

        let result =
            Repository::create_install_no_op_result(&request, &manifest, Some(&existing)).expect("no-op result");

        assert!(result.success);
        assert!(result.no_op);
        assert_eq!(result.version, "2.0.0");
        assert_eq!(
            result.warnings,
            vec!["Package is already installed and up to date; rerun with --force to reinstall.".to_owned()]
        );
    }

    #[test]
    fn collapse_structured_document_projects_merged_manifest() {
        let document = collapse_structured_document(&serde_json::json!({
            "PackageIdentifier": "Test.Package",
            "PackageVersion": "1.2.3",
            "PackageLocale": "en-US",
            "PackageName": "Test Package",
            "Publisher": "Example",
            "InstallerType": "exe",
            "Installers": [
                {
                    "Architecture": "x64",
                    "InstallerUrl": "https://example.test/Test.Package.exe",
                    "InstallerSha256": "ABC123"
                }
            ],
            "ManifestType": "merged",
            "ManifestVersion": "1.10.0"
        }));

        assert_eq!(document["ManifestType"].as_str(), Some("singleton"));
        assert_eq!(document["PackageIdentifier"].as_str(), Some("Test.Package"));
        assert_eq!(document["PackageName"].as_str(), Some("Test Package"));
        assert_eq!(document["InstallerType"].as_str(), Some("exe"));
        assert_eq!(document["Installers"][0]["Architecture"].as_str(), Some("x64"));
    }

    #[test]
    fn parses_fixture_manifest() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("ManifestV1_28-Singleton.yaml");
        let bytes = fs::read(root).expect("fixture bytes");
        let manifest = parse_yaml_manifest(&bytes).expect("manifest");
        assert_eq!(manifest.id, "microsoft.msixsdk");
        assert_eq!(manifest.version, "1.7.32");
        assert_eq!(manifest.name, "MSIX SDK");
        assert!(!manifest.installers.is_empty());
    }

    #[test]
    fn parses_installer_switches_from_yaml_manifest() {
        let yaml = r#"
PackageIdentifier: Test.Package
PackageVersion: 1.2.3
PackageName: Test Package
InstallerSwitches:
  SilentWithProgress: /SILENT
Installers:
  - Architecture: x64
    InstallerType: inno
    InstallerUrl: https://example.test/Test.Package.exe
    InstallerSha256: ABC123
    InstallerSwitches:
      Silent: /VERYSILENT
      Interactive: /HELP
"#;

        let manifest = parse_yaml_manifest(yaml.as_bytes()).expect("manifest");
        let installer = &manifest.installers[0];

        assert_eq!(installer.switches.silent_with_progress.as_deref(), Some("/SILENT"));
        assert_eq!(installer.switches.silent.as_deref(), Some("/VERYSILENT"));
        assert_eq!(installer.switches.interactive.as_deref(), Some("/HELP"));
    }

    #[test]
    fn parses_platform_and_minimum_os_version_from_yaml_manifest() {
        let yaml = r#"
PackageIdentifier: Test.Package
PackageVersion: 1.2.3
PackageName: Test Package
Platform:
  - Windows.Desktop
MinimumOSVersion: 10.0.19041.0
Installers:
  - Architecture: x64
    InstallerType: exe
    InstallerUrl: https://example.test/Test.Package.exe
    InstallerSha256: ABC123
  - Architecture: x64
    InstallerType: msix
    Platform:
      - Windows.Universal
    MinimumOSVersion: 10.0.22621.0
    InstallerUrl: https://example.test/Test.Package.msix
    InstallerSha256: DEF456
"#;

        let manifest = parse_yaml_manifest(yaml.as_bytes()).expect("manifest");

        assert_eq!(manifest.installers[0].platforms, vec!["Windows.Desktop".to_owned()]);
        assert_eq!(
            manifest.installers[0].minimum_os_version.as_deref(),
            Some("10.0.19041.0")
        );
        assert_eq!(manifest.installers[1].platforms, vec!["Windows.Universal".to_owned()]);
        assert_eq!(
            manifest.installers[1].minimum_os_version.as_deref(),
            Some("10.0.22621.0")
        );
    }

    #[test]
    fn installer_switch_arguments_prefer_manifest_switches() {
        let installer = Installer {
            installer_type: Some("inno".to_owned()),
            switches: InstallerSwitches {
                silent: Some("/mysilent".to_owned()),
                silent_with_progress: Some("/mysilentwithprogress".to_owned()),
                interactive: Some("/myinteractive".to_owned()),
                ..InstallerSwitches::default()
            },
            ..Installer::default()
        };
        let manifest = Manifest {
            id: "Test.Package".to_owned(),
            name: "Test Package".to_owned(),
            version: "1.0.0".to_owned(),
            channel: String::new(),
            publisher: None,
            description: None,
            moniker: None,
            package_url: None,
            publisher_url: None,
            publisher_support_url: None,
            license: None,
            license_url: None,
            privacy_url: None,
            author: None,
            copyright: None,
            copyright_url: None,
            release_notes: None,
            release_notes_url: None,
            tags: Vec::new(),
            agreements: Vec::new(),
            package_dependencies: Vec::new(),
            documentation: Vec::new(),
            icons: Vec::new(),
            installers: Vec::new(),
            homebrew: None,
            require_explicit_upgrade: false,
        };

        let mut silent_request = InstallRequest::new(PackageQuery::default());
        silent_request.mode = InstallerMode::Silent;
        let mut progress_request = InstallRequest::new(PackageQuery::default());
        progress_request.mode = InstallerMode::SilentWithProgress;
        let mut interactive_request = InstallRequest::new(PackageQuery::default());
        interactive_request.mode = InstallerMode::Interactive;
        assert_eq!(
            installer_command_arguments(
                "inno",
                &silent_request,
                &manifest,
                Path::new("installer.exe"),
                &installer
            ),
            vec!["/mysilent".to_owned()]
        );
        assert_eq!(
            installer_command_arguments(
                "inno",
                &progress_request,
                &manifest,
                Path::new("installer.exe"),
                &installer
            ),
            vec!["/mysilentwithprogress".to_owned()]
        );
        assert_eq!(
            installer_command_arguments(
                "inno",
                &interactive_request,
                &manifest,
                Path::new("installer.exe"),
                &installer
            ),
            vec!["/myinteractive".to_owned()]
        );
    }

    #[test]
    fn installer_switch_arguments_use_inno_defaults_without_manifest_switches() {
        let installer = Installer {
            installer_type: Some("inno".to_owned()),
            ..Installer::default()
        };
        let manifest = Manifest {
            id: "Test.Package".to_owned(),
            name: "Test Package".to_owned(),
            version: "1.0.0".to_owned(),
            channel: String::new(),
            publisher: None,
            description: None,
            moniker: None,
            package_url: None,
            publisher_url: None,
            publisher_support_url: None,
            license: None,
            license_url: None,
            privacy_url: None,
            author: None,
            copyright: None,
            copyright_url: None,
            release_notes: None,
            release_notes_url: None,
            tags: Vec::new(),
            agreements: Vec::new(),
            package_dependencies: Vec::new(),
            documentation: Vec::new(),
            icons: Vec::new(),
            installers: Vec::new(),
            homebrew: None,
            require_explicit_upgrade: false,
        };
        let mut progress_request = InstallRequest::new(PackageQuery::default());
        progress_request.mode = InstallerMode::SilentWithProgress;
        let mut silent_request = InstallRequest::new(PackageQuery::default());
        silent_request.mode = InstallerMode::Silent;

        assert_eq!(
            installer_command_arguments(
                "inno",
                &progress_request,
                &manifest,
                Path::new("installer.exe"),
                &installer
            ),
            vec![
                "/SP-".to_owned(),
                "/SILENT".to_owned(),
                "/SUPPRESSMSGBOXES".to_owned(),
                "/NORESTART".to_owned()
            ]
        );
        assert_eq!(
            installer_command_arguments(
                "inno",
                &silent_request,
                &manifest,
                Path::new("installer.exe"),
                &installer
            ),
            vec![
                "/SP-".to_owned(),
                "/VERYSILENT".to_owned(),
                "/SUPPRESSMSGBOXES".to_owned(),
                "/NORESTART".to_owned()
            ]
        );
    }

    #[test]
    fn prepare_installer_for_execution_preserves_verified_nullsoft_bytes() {
        let root = temp_app_root("nullsoft_execution");
        fs::create_dir_all(&root).expect("create fixture directory");
        let payload = b"verified NSIS installer bytes";
        for installer_type in ["nullsoft", "nsis", "NULLSOFT", "NSIS"] {
            for filename in ["download", "download.php", "custom", "setup.exe", "setup.EXE"] {
                let original = root.join(filename);
                fs::write(&original, payload).expect("write verified installer");
                let expected = if filename.to_ascii_lowercase().ends_with(".exe") {
                    original.clone()
                } else {
                    let executable = original.with_extension("exe");
                    fs::write(&executable, b"stale installer").expect("write stale installer");
                    executable
                };
                let prepared =
                    prepare_installer_for_execution(&original, installer_type).expect("prepare NSIS installer");
                assert_eq!(prepared, expected);
                assert_eq!(fs::read(&prepared).expect("read prepared installer"), payload);
                if original != prepared {
                    assert!(!original.exists());
                }
                fs::remove_file(prepared).expect("remove prepared installer");
            }
        }
        fs::remove_dir_all(root).expect("remove fixture directory");
    }

    #[test]
    fn prepare_installer_for_execution_leaves_other_types_unchanged() {
        for installer_type in ["exe", "inno", "burn", "msi", "msix", "zip", "portable"] {
            let path = Path::new("download");
            assert_eq!(
                prepare_installer_for_execution(path, installer_type).expect("other types are unchanged"),
                path
            );
        }
    }

    #[test]
    fn prepare_installer_for_execution_reports_missing_nullsoft_payload() {
        let path = temp_app_root("nullsoft_missing_payload").join("download");
        let error = prepare_installer_for_execution(&path, "nullsoft")
            .expect_err("a missing installer must not be reported as prepared");
        assert!(
            error
                .to_string()
                .contains("failed to prepare NSIS installer for execution")
        );
    }

    #[test]
    fn installer_switch_arguments_use_nullsoft_silent_default() {
        let manifest = sample_manifest("Test.Package", "1.0.0", "Test Package");
        let installer = Installer::default();
        let mut progress_request = InstallRequest::new(PackageQuery::default());
        progress_request.mode = InstallerMode::SilentWithProgress;
        let mut silent_request = InstallRequest::new(PackageQuery::default());
        silent_request.mode = InstallerMode::Silent;

        for installer_type in ["nullsoft", "nsis"] {
            assert_eq!(
                installer_command_arguments(
                    installer_type,
                    &progress_request,
                    &manifest,
                    Path::new("installer.exe"),
                    &installer
                ),
                vec!["/S".to_owned()]
            );
            assert_eq!(
                installer_command_arguments(
                    installer_type,
                    &silent_request,
                    &manifest,
                    Path::new("installer.exe"),
                    &installer
                ),
                vec!["/S".to_owned()]
            );
        }
    }

    #[test]
    fn installer_command_arguments_append_manifest_and_cli_switches() {
        let installer = Installer {
            installer_type: Some("msi".to_owned()),
            switches: InstallerSwitches {
                custom: Some("ADDLOCAL=Core".to_owned()),
                log: Some("/log \"<LOGPATH>\"".to_owned()),
                install_location: Some("TARGETDIR=\"<INSTALLPATH>\"".to_owned()),
                ..InstallerSwitches::default()
            },
            ..Installer::default()
        };
        let manifest = Manifest {
            id: "ShareX.ShareX".to_owned(),
            name: "ShareX".to_owned(),
            version: "19.0.2".to_owned(),
            channel: String::new(),
            publisher: None,
            description: None,
            moniker: None,
            package_url: None,
            publisher_url: None,
            publisher_support_url: None,
            license: None,
            license_url: None,
            privacy_url: None,
            author: None,
            copyright: None,
            copyright_url: None,
            release_notes: None,
            release_notes_url: None,
            tags: Vec::new(),
            agreements: Vec::new(),
            package_dependencies: Vec::new(),
            documentation: Vec::new(),
            icons: Vec::new(),
            installers: Vec::new(),
            homebrew: None,
            require_explicit_upgrade: false,
        };
        let mut request = InstallRequest::new(PackageQuery::default());
        request.mode = InstallerMode::Silent;
        request.log_path = Some(PathBuf::from(r"C:\temp\winget.log"));
        request.custom = Some("REBOOT=ReallySuppress".to_owned());
        request.install_location = Some(r"C:\Apps\ShareX".to_owned());

        assert_eq!(
            installer_command_arguments("msi", &request, &manifest, Path::new(r"C:\temp\ShareX.msi"), &installer),
            vec![
                "/i".to_owned(),
                r"C:\temp\ShareX.msi".to_owned(),
                "/quiet".to_owned(),
                "/norestart".to_owned(),
                "/log".to_owned(),
                r"C:\temp\winget.log".to_owned(),
                "ADDLOCAL=Core".to_owned(),
                "REBOOT=ReallySuppress".to_owned(),
                r"TARGETDIR=C:\Apps\ShareX".to_owned(),
            ]
        );
    }

    #[test]
    fn msi_override_keeps_msiexec_target() {
        let installer = Installer {
            installer_type: Some("msi".to_owned()),
            ..Installer::default()
        };
        let mut request = InstallRequest::new(PackageQuery::default());
        request.override_args = Some("/passive ALLUSERS=1".to_owned());
        let path = Path::new(r"C:\temp\app.msi");

        assert_eq!(
            installer_command_arguments_with_options("msi", &request, path, &installer, true),
            vec![
                "/i".to_owned(),
                path.display().to_string(),
                "/passive".to_owned(),
                "ALLUSERS=1".to_owned()
            ]
        );
        // The direct MsiInstallProduct path takes the package separately: override only.
        assert_eq!(
            installer_command_arguments_with_options("msi", &request, path, &installer, false),
            vec!["/passive".to_owned(), "ALLUSERS=1".to_owned()]
        );
        // Non-MSI installers keep plain override semantics.
        assert_eq!(
            installer_command_arguments_with_options("exe", &request, path, &installer, true),
            vec!["/passive".to_owned(), "ALLUSERS=1".to_owned()]
        );
    }

    #[test]
    fn msi_shell_execute_arguments_include_msiexec_target() {
        let installer = Installer {
            installer_type: Some("wix".to_owned()),
            switches: InstallerSwitches {
                log: Some("/log \"<LOGPATH>\"".to_owned()),
                install_location: Some("INSTALLDIR=\"<INSTALLPATH>\"".to_owned()),
                ..InstallerSwitches::default()
            },
            ..Installer::default()
        };
        let mut request = InstallRequest::new(PackageQuery::default());
        request.mode = InstallerMode::Silent;
        request.log_path = Some(PathBuf::from(r"C:\temp\node.log"));
        request.install_location = Some(r"C:\Program Files\nodejs".to_owned());

        assert_eq!(
            installer_shell_execute_arguments(
                "wix",
                &request,
                &Manifest {
                    id: "OpenJS.NodeJS.22".to_owned(),
                    name: "Node.js".to_owned(),
                    version: "22.22.3".to_owned(),
                    channel: String::new(),
                    publisher: None,
                    description: None,
                    moniker: None,
                    package_url: None,
                    publisher_url: None,
                    publisher_support_url: None,
                    license: None,
                    license_url: None,
                    privacy_url: None,
                    author: None,
                    copyright: None,
                    copyright_url: None,
                    release_notes: None,
                    release_notes_url: None,
                    tags: Vec::new(),
                    agreements: Vec::new(),
                    package_dependencies: Vec::new(),
                    documentation: Vec::new(),
                    icons: Vec::new(),
                    installers: Vec::new(),
                    homebrew: None,
                    require_explicit_upgrade: false,
                },
                Path::new(r"C:\temp\node.msi"),
                &installer
            ),
            r#"/i C:\temp\node.msi /quiet /norestart /log "C:\temp\node.log" INSTALLDIR="C:\Program Files\nodejs""#
        );
    }

    #[test]
    fn msi_direct_arguments_omit_msiexec_target() {
        let installer = Installer::default();
        let mut request = InstallRequest::new(PackageQuery::default());
        request.mode = InstallerMode::Silent;

        assert_eq!(
            installer_direct_msi_arguments(
                "wix",
                &request,
                &Manifest {
                    id: "Test.Package".to_owned(),
                    name: "Test".to_owned(),
                    version: "1.0.0".to_owned(),
                    channel: String::new(),
                    publisher: None,
                    description: None,
                    moniker: None,
                    package_url: None,
                    publisher_url: None,
                    publisher_support_url: None,
                    license: None,
                    license_url: None,
                    privacy_url: None,
                    author: None,
                    copyright: None,
                    copyright_url: None,
                    release_notes: None,
                    release_notes_url: None,
                    tags: Vec::new(),
                    agreements: Vec::new(),
                    package_dependencies: Vec::new(),
                    documentation: Vec::new(),
                    icons: Vec::new(),
                    installers: Vec::new(),
                    homebrew: None,
                    require_explicit_upgrade: false,
                },
                Path::new(r"C:\temp\test.msi"),
                &installer
            ),
            vec!["/quiet".to_owned(), "/norestart".to_owned()]
        );
    }

    #[test]
    fn msi_direct_arguments_enable_uac_only_for_quiet_ui() {
        let args = vec![
            "/quiet".to_owned(),
            "/norestart".to_owned(),
            "/log".to_owned(),
            r"C:\temp\node.log".to_owned(),
            r"INSTALLDIR=C:\Program Files\nodejs".to_owned(),
        ];

        let parsed = parse_msi_direct_arguments(&args).expect("parsed");

        assert_eq!(parsed.ui_level, 0x102);
        assert_eq!(
            parsed.properties,
            r#"REBOOT=ReallySuppress INSTALLDIR="C:\Program Files\nodejs""#
        );
        assert_eq!(parsed.log_path.as_deref(), Some(r"C:\temp\node.log"));
    }

    #[cfg(windows)]
    #[test]
    fn machine_scope_silent_msi_uses_shell_execute_instead_of_direct_msi() {
        let mut request = InstallRequest::new(PackageQuery::default());
        request.mode = InstallerMode::Silent;

        let installer = Installer {
            installer_type: Some("wix".to_owned()),
            scope: Some("machine".to_owned()),
            ..Installer::default()
        };

        assert!(!should_run_msi_direct(&request, &installer));
        assert!(should_elevate_msi_shell_execute(&installer));
    }

    fn write_installer_download_manifest(root: &Path, url: &str, sha256: &str) -> PathBuf {
        let manifest = root.join("installer.yaml");
        fs::write(
            &manifest,
            format!(
                "PackageIdentifier: Test.Package\nPackageVersion: 1.0.0\nPackageName: Test Package\nManifestType: singleton\nManifestVersion: 1.10.0\nInstallers:\n  - InstallerType: exe\n    InstallerUrl: {url}\n    InstallerSha256: {sha256}\n"
            ),
        )
        .expect("write test manifest");
        manifest
    }

    fn download_test_installer(app_root: &Path, manifest_path: &Path) -> Result<DownloadOutput> {
        let mut repository = Repository::open_with_options(RepositoryOptions::new(app_root.to_path_buf()))?;
        repository.set_admin_setting("LocalManifestFiles", true)?;
        let mut request = InstallRequest::new(PackageQuery::default());
        request.manifest_path = Some(manifest_path.to_path_buf());
        repository.download_installer_for_request(&request, &app_root.join("downloads"))
    }

    #[test]
    fn manifest_and_hash_override_require_admin_settings() {
        let root = temp_app_root("admin_setting_gates");
        fs::create_dir_all(&root).expect("create app root");
        let manifest = write_installer_download_manifest(&root, "https://example.invalid/installer.exe", "00");
        let mut repository =
            Repository::open_with_options(RepositoryOptions::new(root.clone())).expect("open repository");

        let mut request = InstallRequest::new(PackageQuery::default());
        request.manifest_path = Some(manifest);
        let error = repository
            .download_installer_for_request(&request, &root.join("downloads"))
            .expect_err("--manifest must be refused without LocalManifestFiles");
        assert!(error.to_string().contains("LocalManifestFiles"), "{error}");

        repository
            .set_admin_setting("LocalManifestFiles", true)
            .expect("enable");
        request.ignore_security_hash = true;
        let error = repository
            .download_installer_for_request(&request, &root.join("downloads"))
            .expect_err("--ignore-security-hash must be refused without InstallerHashOverride");
        assert!(error.to_string().contains("InstallerHashOverride"), "{error}");
    }

    static GATED_AGREEMENT_PROMPTED: AtomicBool = AtomicBool::new(false);

    fn record_gated_agreement_prompt(_manifest: &Manifest) -> Result<bool> {
        GATED_AGREEMENT_PROMPTED.store(true, AtomicOrdering::SeqCst);
        Ok(true)
    }

    #[test]
    fn hash_override_is_refused_before_install_side_effects() {
        let root = temp_app_root("hash_override_install_gate");
        fs::create_dir_all(&root).expect("create app root");
        // An msstore installer never reaches the installer fetch, and the agreement would be
        // prompted for first: the gate must fire before either.
        let manifest = root.join("msstore.yaml");
        fs::write(
            &manifest,
            "PackageIdentifier: Test.Store
PackageVersion: 1.0.0
PackageName: Test Store
ManifestType: singleton
ManifestVersion: 1.10.0
Agreements:
  - AgreementLabel: EULA
    Agreement: Terms
Installers:
  - InstallerType: msstore
    PackageIdentifier: 9NBLGGH4NNS1
",
        )
        .expect("write manifest");
        let options =
            RepositoryOptions::new(root.clone()).with_package_agreements_prompt(record_gated_agreement_prompt);
        let mut repository = Repository::open_with_options(options).expect("open repository");
        repository
            .set_admin_setting("LocalManifestFiles", true)
            .expect("enable manifests");

        let mut request = InstallRequest::new(PackageQuery::default());
        request.manifest_path = Some(manifest.clone());
        request.ignore_security_hash = true;
        for dependencies_only in [false, true] {
            request.dependencies_only = dependencies_only;
            let error = repository
                .install_request(&request)
                .expect_err("--ignore-security-hash must be refused without InstallerHashOverride");
            assert!(error.to_string().contains("InstallerHashOverride"), "{error}");
        }
        assert!(!GATED_AGREEMENT_PROMPTED.load(AtomicOrdering::SeqCst));

        let mut repair = RepairRequest::new(PackageQuery {
            id: Some("Test.Store".to_owned()),
            ..PackageQuery::default()
        });
        repair.ignore_security_hash = true;
        let error = repository
            .repair(&repair)
            .expect_err("repair --ignore-security-hash must be refused without InstallerHashOverride");
        assert!(error.to_string().contains("InstallerHashOverride"), "{error}");

        repair.manifest_path = Some(manifest);
        let error = repository
            .repair(&repair)
            .expect_err("repair --manifest --ignore-security-hash must be refused");
        assert!(error.to_string().contains("InstallerHashOverride"), "{error}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn uninstall_manifest_requires_local_manifest_files() {
        let root = temp_app_root("uninstall_manifest_gate");
        fs::create_dir_all(&root).expect("create app root");
        let manifest = write_installer_download_manifest(&root, "https://example.invalid/installer.exe", "00");
        let mut repository =
            Repository::open_with_options(RepositoryOptions::new(root.clone())).expect("open repository");

        let mut request = UninstallRequest::new(PackageQuery::default());
        request.manifest_path = Some(manifest.clone());
        let error = repository
            .uninstall_request(&request)
            .expect_err("uninstall --manifest must be refused without LocalManifestFiles");
        assert!(error.to_string().contains("LocalManifestFiles"), "{error}");

        let mut repair = RepairRequest::new(PackageQuery::default());
        repair.manifest_path = Some(manifest);
        let error = repository
            .repair(&repair)
            .expect_err("repair --manifest must be refused without LocalManifestFiles");
        assert!(error.to_string().contains("LocalManifestFiles"), "{error}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn download_installer_follows_redirect_and_verifies_final_bytes() {
        let server = TestHttpServer::start();
        let payload = b"valid installer payload".to_vec();
        let final_url = format!("{}/final.exe", server.url());
        server.set_redirect("/installer.exe", &final_url);
        server.set_bytes_without_referer("/final.exe", payload.clone());

        let root = temp_app_root("download_redirect_valid");
        fs::create_dir_all(&root).expect("create app root");
        let manifest =
            write_installer_download_manifest(&root, &format!("{}/installer.exe", server.url()), &sha256_hex(&payload));
        let result = download_test_installer(&root, &manifest).expect("redirected installer should verify");

        assert_eq!(fs::read(&result.installer_path).expect("read installer"), payload);
        assert_eq!(server.request_count("/installer.exe"), 1);
        assert_eq!(server.request_count("/final.exe"), 1);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn default_reqwest_redirect_referer_receives_html_instead_of_installer() {
        let server = TestHttpServer::start();
        let payload = b"valid installer payload".to_vec();
        server.set_redirect("/installer.exe", &format!("{}/final.exe", server.url()));
        server.set_bytes_without_referer("/final.exe", payload.clone());

        let response = Client::builder()
            .user_agent(DEFAULT_USER_AGENT)
            .build()
            .expect("build default HTTP client")
            .get(format!("{}/installer.exe", server.url()))
            .header(ACCEPT_ENCODING, "identity")
            .send()
            .expect("follow redirect");
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.bytes().expect("read landing page");

        assert_eq!(bytes.as_ref(), b"<!doctype html><html><body>landing page</body></html>");
        assert_ne!(sha256_hex(&bytes), sha256_hex(&payload));
        assert_eq!(server.request_count("/installer.exe"), 1);
        assert_eq!(server.request_count("/final.exe"), 1);
    }

    #[test]
    fn download_installer_omits_referer_across_multiple_redirects_and_hosts() {
        let origin = TestHttpServer::start();
        let mirror = TestHttpServer::start();
        let payload = b"valid installer payload".to_vec();
        origin.set_redirect_with_status("/installer.msi", "/installer.msi/", 301);
        origin.set_redirect_with_status("/installer.msi/", "/installer.msi/download", 302);
        origin.set_redirect_with_status("/installer.msi/download", &format!("{}/mirror.msi", mirror.url()), 303);
        mirror.set_redirect_with_status("/mirror.msi", "/temporary.msi", 307);
        mirror.set_redirect_with_status("/temporary.msi", "/final.msi", 308);
        mirror.set_bytes_without_referer("/final.msi", payload.clone());

        let root = temp_app_root("download_redirect_chain");
        fs::create_dir_all(&root).expect("create app root");
        let manifest =
            write_installer_download_manifest(&root, &format!("{}/installer.msi", origin.url()), &sha256_hex(&payload));
        let result = download_test_installer(&root, &manifest).expect("redirected installer should verify");

        assert_eq!(fs::read(&result.installer_path).expect("read installer"), payload);
        // The name comes from the original URL (not the redirect target); the fixture's
        // `exe` installer type adds the matching extension.
        assert_eq!(result.installer_path, root.join("downloads").join("installer.msi.exe"));
        for path in ["/installer.msi", "/installer.msi/", "/installer.msi/download"] {
            assert_eq!(origin.request_count(path), 1, "original URL must not be rewritten");
        }
        for path in ["/mirror.msi", "/temporary.msi", "/final.msi"] {
            assert_eq!(mirror.request_count(path), 1);
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn download_installer_rejects_hash_mismatch_after_redirect() {
        let server = TestHttpServer::start();
        let payload = b"different installer bytes".to_vec();
        let final_url = format!("{}/final.exe", server.url());
        server.set_redirect("/installer.exe", &final_url);
        server.set_bytes_without_referer("/final.exe", payload);

        let root = temp_app_root("download_redirect_hash_mismatch");
        fs::create_dir_all(&root).expect("create app root");
        let manifest = write_installer_download_manifest(
            &root,
            &format!("{}/installer.exe", server.url()),
            &sha256_hex(b"expected installer bytes"),
        );
        let error = download_test_installer(&root, &manifest).expect_err("hash mismatch must fail");

        assert!(format!("{error:#}").contains("Installer hash mismatch"));
        assert!(!root.join("downloads").join("installer.exe").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn installer_download_if_range_prefers_strong_etag_and_rejects_weak_etag() {
        let strong = InstallerDownloadMetadata {
            url: "https://example.test/app.exe".to_owned(),
            etag: Some(r#""abc""#.to_owned()),
            last_modified: Some("Wed, 03 Jun 2026 21:00:00 GMT".to_owned()),
            total_length: Some(100),
            offset: 50,
        };
        let weak = InstallerDownloadMetadata {
            etag: Some(r#"W/"abc""#.to_owned()),
            ..strong.clone()
        };

        assert_eq!(installer_download_if_range(&strong).as_deref(), Some(r#""abc""#));
        assert_eq!(
            installer_download_if_range(&weak).as_deref(),
            Some("Wed, 03 Jun 2026 21:00:00 GMT")
        );
    }

    #[test]
    fn parse_content_range_validates_resume_start_and_total() {
        let value = HeaderValue::from_static("bytes 50-99/100");
        let parsed = parse_content_range(Some(&value), 50).expect("content range");

        assert_eq!(parsed.total_length, Some(100));
        assert!(parse_content_range(Some(&value), 49).is_err());
    }

    #[test]
    fn installer_download_sidecar_paths_append_suffixes() {
        let path = Path::new(r"C:\temp\installer.msi");

        assert_eq!(sidecar_path(path, "part"), PathBuf::from(r"C:\temp\installer.msi.part"));
        assert_eq!(
            sidecar_path(path, "part.json"),
            PathBuf::from(r"C:\temp\installer.msi.part.json")
        );
    }

    #[test]
    fn shell_execute_argument_joining_quotes_spaces() {
        assert_eq!(
            join_windows_arguments(&[
                "/quiet".to_owned(),
                r"INSTALLDIR=C:\Program Files\nodejs".to_owned(),
                r#"VALUE=has "quotes""#.to_owned(),
            ]),
            r#"/quiet "INSTALLDIR=C:\Program Files\nodejs" "VALUE=has \"quotes\"""#
        );
    }

    #[cfg(windows)]
    #[test]
    fn shell_execute_waits_for_installer_process_not_detached_children() {
        use std::fs;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        static LIFECYCLE_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "pinget-process-lifecycle-{}-{}",
            std::process::id(),
            LIFECYCLE_TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        fs::create_dir_all(&directory).expect("create lifecycle fixture directory");
        let child_script = directory.join("child.ps1");
        let launcher_script = directory.join("launcher.cmd");
        let child_pid_file = directory.join("child.pid");
        let quoted_pid_file = child_pid_file.to_string_lossy().replace('\'', "''");

        fs::write(
            &child_script,
            format!(
                "Set-Content -LiteralPath '{quoted_pid_file}' -Value $PID\r\n\
                 Start-Sleep -Seconds 30\r\n"
            ),
        )
        .expect("write child fixture");
        fs::write(
            &launcher_script,
            format!(
                "@echo off\r\nstart \"\" /b powershell.exe -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"{}\"\r\n",
                child_script.display()
            ),
        )
        .expect("write launcher fixture");

        let command_interpreter = std::env::var_os("ComSpec").unwrap_or_else(|| r"C:\Windows\System32\cmd.exe".into());
        let args = vec!["/c".to_owned(), launcher_script.to_string_lossy().into_owned()];
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let result =
                shell_execute_installer(Path::new(&command_interpreter), &join_windows_arguments(&args), false);
            let _ = sender.send(result);
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut child_pid = None;
        let mut completion = None;
        while Instant::now() < deadline {
            if child_pid.is_none() {
                child_pid = fs::read_to_string(&child_pid_file)
                    .ok()
                    .and_then(|value| value.trim().parse::<u32>().ok());
            }
            if let Ok(result) = receiver.try_recv() {
                completion = Some(result);
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }

        // PowerShell cold start can take several seconds on loaded CI runners.
        let marker_deadline = Instant::now() + Duration::from_secs(20);
        while child_pid.is_none() && Instant::now() < marker_deadline {
            child_pid = fs::read_to_string(&child_pid_file)
                .ok()
                .and_then(|value| value.trim().parse::<u32>().ok());
            thread::sleep(Duration::from_millis(25));
        }

        let child_was_alive_after_launcher = child_pid.is_some_and(test_process_is_running);
        if let Some(pid) = child_pid {
            terminate_test_process(pid);
        }

        if completion.is_none() {
            completion = receiver.recv_timeout(Duration::from_secs(2)).ok();
        }
        let _ = fs::remove_dir_all(&directory);

        assert!(
            completion.is_some(),
            "waiting for the launched installer exceeded the ten-second test bound"
        );
        assert!(
            child_was_alive_after_launcher,
            "the detached child should still be running after its launcher exits"
        );
        assert_eq!(completion.expect("completion received").expect("installer exited"), 0);
    }

    #[cfg(windows)]
    fn test_process_is_running(pid: u32) -> bool {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};

        // SAFETY: OpenProcess receives a PID from this test's child marker and requests
        // only synchronization access to that process.
        let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if process.is_null() {
            return false;
        }
        // SAFETY: process is a valid handle returned by OpenProcess.
        let is_running = unsafe { WaitForSingleObject(process, 0) == WAIT_TIMEOUT };
        // SAFETY: process is the owned handle returned by OpenProcess.
        let _ = unsafe { CloseHandle(process) };
        is_running
    }

    #[cfg(windows)]
    fn terminate_test_process(pid: u32) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};

        // SAFETY: OpenProcess receives only the PID written by this test's child.
        let process = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
        if process.is_null() {
            return;
        }
        // SAFETY: process is the owned handle returned by OpenProcess.
        let _ = unsafe { TerminateProcess(process, 1) };
        // SAFETY: process is the owned handle returned by OpenProcess.
        let _ = unsafe { CloseHandle(process) };
    }

    #[test]
    fn decompresses_mszyml_payload() {
        let payload = "sV: 1.0.0\nvD:\n  - v: 1.2.3\n    rP: manifests/test.yaml\n    s256H: ABCD\n";
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(payload.as_bytes()).expect("write payload");
        let compressed = encoder.finish().expect("finish payload");
        let mut mszip = b"CK".to_vec();
        mszip.extend_from_slice(&compressed);

        let decompressed = decompress_mszyml(&mszip).expect("decompress");
        let parsed = serde_yaml::from_str::<PackageVersionDataDocument>(&decompressed).expect("parse");
        assert_eq!(parsed.versions[0].version, "1.2.3");
    }

    /// Native Windows Compression API MSZIP output with three blocks whose later blocks
    /// back-reference the previous block's history.
    const NATIVE_MULTI_BLOCK_MSZIP_HEX: &[&str] = &[
        "0a51e5c018005202b03001000000000000800000000000009f010000434bedd4bb8d10410044419f2808819d9dcf6e40",
        "08e19c30c85fa7f31e1221547bed3dabfefcfef8f5f3eff71f5ffb9673f58c9ebb67f6ac9edd737a9e9e37e76ac1d582",
        "ab05570bae165c2db85a70b5e06ac1d582d182d182d182d182d182d182d182d182d182d182bb05770bee16dc2db85b70",
        "b7e06ec1dd82bb05770b660b660b660b660b660b660b660b660b660b660b560b560b560b560b560b560b560b560b560b",
        "560b760b760b760b760b760b760b760b760b760b760b4e0b4e0b4e0b4e0b4e0b4e0b4e0b4e0b4e0b4e0b9e163c2d785a",
        "f0b4e069c1d382a7054f0b9e163c2d785bf0b6e06dc1db82b7056f0bde7f44821dec60073bd8c10e76b0831dec60073b",
        "d8c10e76b0831dec60073bd8c10e76b0831dec60073bd8c10e76b0831dec60073bd8c10e76b0831dec60073bd8c10e76",
        "b0831dec60073bd8c10e76b0831dec60073bd8c10e76b0831dec60073bd8c10e76b0831dec60073bd8c10e76b0831dec",
        "60073bd8c10e76b0831dec60073bd8c10e76b0831dec60073bd8c10e76b0831dec60073bd8c10e76b0831dec60073bd8",
        "c10e76b0831decfe87dd27c3000000434bedd42101000000c3a0bc37eb2f5f0442203bd9c94e76b2939dec64273bd9c9",
        "4e76b2939dec64273bd9c94e76b2939dec64273bd9c94e76b2939dec64273bd9c94e76b2939dec64273bd9c94e76b293",
        "9dec64273bd9c94e76b2939dec64273bd9c94e76b2939dec64273bd9c94e76b2939dec64273bd9c94e76b2939dec6427",
        "3bd9c94e76b2939dec64273bd9c94e76b2939dec64273bd9c94e76b2939dec64273bd9c94e76b2939dec64273bd9c94e",
        "76b2939dec64273bd9c94e76b2939decd60157000000434bedd6310d00000080a0fead2de1490906ec60073bd8991dec",
        "60073bd8c10e76b0831dec60073bd8c10e76b0831dec60073bd8c10e76b0831dec60073bd8c10e76b0831dec60073bd8",
        "c10e76b0831dec6007bb1bbb00",
    ];

    #[test]
    fn decompresses_native_multi_block_mszyml() {
        let hex: String = NATIVE_MULTI_BLOCK_MSZIP_HEX.concat();
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).expect("valid hex"))
            .collect();
        let expected: String = (0..6000).map(|index| format!("pinget {:05}\n", index % 97)).collect();
        assert_eq!(expected.len(), 78_000);

        let output = decompress_mszyml(&bytes).expect("decompress multi-block payload");
        assert_eq!(output, expected);

        let truncated = &bytes[..bytes.len() - 10];
        assert!(decompress_mszyml(truncated).is_err(), "truncated stream must fail");
        assert!(
            decompress_mszyml(&bytes[..COMPRESSION_API_HEADER_LEN - 4]).is_err(),
            "truncated header must fail"
        );

        let mut wrong_size = bytes.clone();
        wrong_size[8] ^= 1;
        assert!(
            decompress_mszyml(&wrong_size).is_err(),
            "declared size mismatch must fail"
        );

        let mut oversized_block = bytes.clone();
        oversized_block[16..24].copy_from_slice(&(64u64 * 1024).to_le_bytes());
        assert!(
            decompress_mszyml(&oversized_block).is_err(),
            "block size above 32 KiB must fail"
        );

        let mut missing_ck = bytes.clone();
        missing_ck[COMPRESSION_API_HEADER_LEN + 4] = b'X';
        assert!(
            decompress_mszyml(&missing_ck).is_err(),
            "missing CK signature must fail"
        );

        let mut bad_block_length = bytes;
        bad_block_length[COMPRESSION_API_HEADER_LEN..COMPRESSION_API_HEADER_LEN + 4]
            .copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(
            decompress_mszyml(&bad_block_length).is_err(),
            "block length past end must fail"
        );
    }

    #[test]
    fn mszyml_size_limit_rejects_hostile_header_before_allocation() {
        let mut header = [0u8; COMPRESSION_API_HEADER_LEN];
        header[..4].copy_from_slice(&COMPRESSION_API_SIGNATURE);
        header[16..24].copy_from_slice(&(MSZIP_BLOCK_SIZE as u64).to_le_bytes());
        header[8..16].copy_from_slice(&(MAX_MSZYML_SIZE as u64).to_le_bytes());
        let boundary = decompress_mszyml(&header).expect_err("missing blocks");
        assert!(
            !boundary.to_string().contains("64 MiB"),
            "boundary accepted; absent output rejected"
        );
        header[8..16].copy_from_slice(&((MAX_MSZYML_SIZE as u64) + 1).to_le_bytes());
        assert!(
            decompress_mszyml(&header)
                .expect_err("size limit")
                .to_string()
                .contains("64 MiB")
        );
        header[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(decompress_mszyml(&header).is_err(), "hostile size must not allocate");
    }

    #[test]
    fn decompresses_mszyml_payload_with_prefix() {
        let payload = "sV: 1.0.0\nvD:\n  - v: 1.2.3\n    rP: manifests/test.yaml\n    s256H: ABCD\n";
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(payload.as_bytes()).expect("write payload");
        let compressed = encoder.finish().expect("finish payload");
        let mut prefixed = vec![0u8; 28];
        prefixed.extend_from_slice(b"CK");
        prefixed.extend_from_slice(&compressed);

        let decompressed = decompress_mszyml(&prefixed).expect("decompress");
        let parsed = serde_yaml::from_str::<PackageVersionDataDocument>(&decompressed).expect("parse");
        assert_eq!(parsed.versions[0].version, "1.2.3");
    }

    #[test]
    fn compares_versions_naturally() {
        assert_eq!(compare_version("1.10.0", "1.9.9"), Ordering::Greater);
        assert_eq!(compare_version("2.0", "10.0"), Ordering::Less);
        assert_eq!(compare_version("1.0.0-preview2", "1.0.0-preview1"), Ordering::Greater);
        assert_eq!(compare_version("1.0.0", "1.0.0-rc1"), Ordering::Greater);
        assert_eq!(compare_version("2.0.0-beta.1", "2.0.0"), Ordering::Less);
        assert_eq!(compare_version("1.0", "1.0.0-beta"), Ordering::Greater);
        assert_eq!(compare_version("1.2.3a", "1.2.10"), Ordering::Less);
        assert_eq!(compare_version("1.2.3a", "1.2.3"), Ordering::Less);
        assert_eq!(compare_version("1.0b", "1.0.1"), Ordering::Less);
        assert_eq!(compare_version("25.4.1", "< 25.4.1"), Ordering::Greater);
        assert_eq!(compare_version("< 25.4.1", "25.4.1"), Ordering::Less);
        assert_eq!(compare_version("1.0.0-rc10", "1.0.0-rc2"), Ordering::Greater);
        assert_eq!(compare_version("1.0.0-rc2", "1.0.0-rc10"), Ordering::Less);
        assert_eq!(compare_version("1.0.0-preview10", "1.0.0-preview2"), Ordering::Greater);
        assert_eq!(compare_version("1.0.0-RC2", "1.0.0-rc2"), Ordering::Equal);
        assert_eq!(compare_version("1.0.0-alpha", "1.0.0.0alpha"), Ordering::Less);
        assert_eq!(compare_version("1.0.0_1", "1.0.0+1"), Ordering::Equal);
        assert_eq!(compare_version("1.0.007", "1.0.7"), Ordering::Equal);
        assert_eq!(
            compare_version("1.99999999999999999999", "1.18446744073709551615"),
            Ordering::Greater
        );
    }

    #[test]
    fn installer_hash_verification_fails_on_mismatch_without_override() {
        let result = verify_installer_hash(Some("DEADBEEF"), b"pinget", false);
        assert!(result.is_err());
        assert!(
            result
                .expect_err("hash mismatch")
                .to_string()
                .contains("Installer hash mismatch")
        );
    }

    #[test]
    fn installer_hash_verification_allows_mismatch_with_override() {
        verify_installer_hash(Some("DEADBEEF"), b"pinget", true).expect("hash override");
        verify_installer_hash(None, b"pinget", true).expect("missing hash with override");
        // A missing hash is a verification failure unless overridden (WinGet requires InstallerSha256).
        assert!(verify_installer_hash(None, b"pinget", false).is_err());
    }

    #[test]
    fn search_query_many_includes_tag_and_command_conditions() {
        let query = PackageQuery {
            query: Some("terminal".to_owned()),
            ..PackageQuery::default()
        };

        let (where_clause, params) = build_preindexed_where_clause(&query, true, SearchSemantics::Many);

        assert!(where_clause.contains("tags2"));
        assert!(where_clause.contains("commands2"));
        assert_eq!(params.len(), 5);
    }

    #[test]
    fn tag_and_command_conditions_are_non_correlated() {
        // The tag/command map lookups must be emitted as non-correlated
        // `rowid IN (SELECT ...)` subqueries. A correlated `EXISTS (... WHERE
        // map.owner = packages.rowid ...)` re-scans the un-indexed map tables
        // per package row, which is quadratic (~19s on the real winget index
        // under SQLite, and an effective hang under Turso). Guard against a
        // regression back to the correlated form.
        let query = PackageQuery {
            query: Some("terminal".to_owned()),
            ..PackageQuery::default()
        };

        let (where_clause, _params) = build_preindexed_where_clause(&query, true, SearchSemantics::Many);

        assert!(where_clause.contains("packages.rowid IN (SELECT"));
        assert!(!where_clause.contains("EXISTS"));
        assert!(!where_clause.contains("= packages.rowid"));
    }

    #[test]
    fn show_query_single_omits_tag_and_command_conditions() {
        let query = PackageQuery {
            query: Some("terminal".to_owned()),
            ..PackageQuery::default()
        };

        let (where_clause, params) = build_preindexed_where_clause(&query, true, SearchSemantics::Single);

        assert!(!where_clause.contains("tags2"));
        assert!(!where_clause.contains("commands2"));
        assert_eq!(params.len(), 3);
    }

    #[test]
    fn explicit_tag_filter_uses_exact_match() {
        // Without --exact a many-search tag filter is a substring match (wave16_tests).
        let query = PackageQuery {
            tag: Some("terminal".to_owned()),
            exact: true,
            ..PackageQuery::default()
        };

        let (where_clause, params) = build_preindexed_where_clause(&query, true, SearchSemantics::Many);

        assert!(where_clause.contains("tags2"));
        assert_eq!(params, vec!["terminal".to_owned()]);
    }

    #[test]
    fn rest_tag_filter_uses_exact_match() {
        // Without --exact a many-search tag filter is a substring match (wave16_tests).
        let query = PackageQuery {
            tag: Some("terminal".to_owned()),
            exact: true,
            ..PackageQuery::default()
        };
        let info = RestInformation {
            required_package_match_fields: Vec::new(),
            unsupported_package_match_fields: Vec::new(),
            required_query_parameters: Vec::new(),
            ..RestInformation::default()
        };

        let body = build_rest_search_body(&query, &info, SearchSemantics::Many).expect("rest body");
        let filters = body["Filters"].as_array().expect("filters");

        assert_eq!(filters.len(), 1);
        assert_eq!(filters[0]["PackageMatchField"], "Tag");
        assert_eq!(filters[0]["RequestMatch"]["MatchType"], "Exact");
        assert_eq!(filters[0]["RequestMatch"]["KeyWord"], "terminal");
    }

    #[test]
    fn selects_installer_using_requested_filters() {
        let installers = vec![
            Installer {
                architecture: Some("x86".to_owned()),
                installer_type: Some("zip".to_owned()),
                locale: Some("en-US".to_owned()),
                scope: Some("user".to_owned()),
                ..Installer::default()
            },
            Installer {
                architecture: Some("x64".to_owned()),
                installer_type: Some("msix".to_owned()),
                locale: Some("en-US".to_owned()),
                scope: Some("user".to_owned()),
                commands: vec!["demo".to_owned()],
                ..Installer::default()
            },
        ];
        let query = PackageQuery {
            installer_type: Some("msix".to_owned()),
            installer_architecture: Some("x64".to_owned()),
            install_scope: Some("user".to_owned()),
            locale: Some("en-US".to_owned()),
            ..PackageQuery::default()
        };

        let selected = select_installer(&installers, &query).expect("selected installer");
        assert_eq!(selected.installer_type.as_deref(), Some("msix"));
        assert_eq!(selected.architecture.as_deref(), Some("x64"));
    }

    #[test]
    fn local_id_identity_handles_non_ascii_registry_key_names() {
        let sources = SourceStore::default().sources;
        // 29 bytes; the msstore suffix offset (17) lands inside the two-byte 'Ä'.
        assert_eq!(
            winget_package_identity_from_local_id(r"ARP\Machine\X64\Äpfel Editor", &sources),
            None
        );
        let winget = sources
            .iter()
            .find(|source| source.name == "winget")
            .expect("default winget source");
        let local_id = format!(r"ARP\User\X64\Größe.Tool_{}", winget.identifier);
        assert_eq!(
            winget_package_identity_from_local_id(&local_id, &sources),
            Some(("Größe.Tool".to_owned(), "winget".to_owned()))
        );
    }

    #[test]
    fn failed_dependency_install_is_an_error() {
        let result = |success: bool, no_op: bool, exit_code: i32| InstallResult {
            package_id: "Microsoft.VCRedist.2015+.x64".to_owned(),
            version: "14.0".to_owned(),
            installer_path: PathBuf::new(),
            installer_type: "exe".to_owned(),
            exit_code,
            success,
            no_op,
            reboot_required: false,
            warnings: Vec::new(),
        };

        assert!(ensure_dependency_installed("Dep", &result(true, false, 0)).is_ok());
        assert!(ensure_dependency_installed("Dep", &result(true, true, 0)).is_ok());
        let error = ensure_dependency_installed("Dep", &result(false, false, 1603)).expect_err("must fail");
        assert!(error.to_string().contains("1603"));
    }

    #[test]
    fn requested_scope_accepts_installer_without_declared_scope() {
        let installers = vec![
            Installer {
                architecture: Some("x64".to_owned()),
                installer_type: Some("machine-only".to_owned()),
                scope: Some("machine".to_owned()),
                ..Installer::default()
            },
            Installer {
                architecture: Some("x64".to_owned()),
                installer_type: Some("exe".to_owned()),
                ..Installer::default()
            },
        ];
        let query = PackageQuery {
            install_scope: Some("user".to_owned()),
            ..PackageQuery::default()
        };

        let selected = select_installer(&installers, &query).expect("unscoped installer should be applicable");
        assert_eq!(selected.installer_type.as_deref(), Some("exe"));
    }

    #[test]
    fn selects_first_installer_when_rank_ties() {
        // Equal in every respect but the URL. (A user/machine pair is not a tie: WinGet's
        // default scope preference is user, see wave16_tests.)
        let installer = |url: &str| Installer {
            architecture: Some("x64".to_owned()),
            installer_type: Some("exe".to_owned()),
            locale: Some("en-US".to_owned()),
            scope: Some("machine".to_owned()),
            url: Some(url.to_owned()),
            ..Installer::default()
        };
        let installers = vec![
            installer("https://example.test/first.exe"),
            installer("https://example.test/second.exe"),
        ];

        let selected = select_installer(&installers, &PackageQuery::default()).expect("selected installer");
        assert_eq!(selected.url.as_deref(), Some("https://example.test/first.exe"));
    }

    #[test]
    fn selects_installer_using_requested_platform() {
        let installers = vec![
            Installer {
                architecture: Some("x64".to_owned()),
                installer_type: Some("exe".to_owned()),
                locale: Some("en-US".to_owned()),
                scope: Some("user".to_owned()),
                platforms: vec!["Windows.Universal".to_owned()],
                ..Installer::default()
            },
            Installer {
                architecture: Some("x64".to_owned()),
                installer_type: Some("exe".to_owned()),
                locale: Some("en-US".to_owned()),
                scope: Some("user".to_owned()),
                platforms: vec!["Windows.Desktop".to_owned()],
                ..Installer::default()
            },
        ];
        let query = PackageQuery {
            installer_type: Some("exe".to_owned()),
            platform: Some("Windows.Desktop".to_owned()),
            ..PackageQuery::default()
        };

        let selected = select_installer(&installers, &query).expect("selected installer");
        assert_eq!(selected.platforms, vec!["Windows.Desktop".to_owned()]);
    }

    #[test]
    fn selects_installer_using_requested_os_version() {
        let installers = vec![
            Installer {
                architecture: Some("x64".to_owned()),
                installer_type: Some("exe".to_owned()),
                locale: Some("en-US".to_owned()),
                scope: Some("user".to_owned()),
                minimum_os_version: Some("10.0.22621.0".to_owned()),
                ..Installer::default()
            },
            Installer {
                architecture: Some("x64".to_owned()),
                installer_type: Some("exe".to_owned()),
                locale: Some("en-US".to_owned()),
                scope: Some("user".to_owned()),
                minimum_os_version: Some("10.0.19041.0".to_owned()),
                ..Installer::default()
            },
        ];
        let query = PackageQuery {
            installer_type: Some("exe".to_owned()),
            os_version: Some("10.0.19045.0".to_owned()),
            ..PackageQuery::default()
        };

        let selected = select_installer(&installers, &query).expect("selected installer");
        assert_eq!(selected.minimum_os_version.as_deref(), Some("10.0.19041.0"));
    }

    #[test]
    fn derives_correlation_name_candidates() {
        let candidates = correlation_name_candidates("PowerToys (Preview) x64");
        assert!(candidates.contains(&"PowerToys (Preview) x64".to_owned()));
        assert!(candidates.contains(&"PowerToys".to_owned()));
    }

    #[test]
    fn correlates_installed_package_to_available_match() {
        let installed = InstalledPackage {
            name: "PowerToys (Preview) x64".to_owned(),
            local_id: r"ARP\Machine\X64\PowerToys".to_owned(),
            installed_version: "0.98.1".to_owned(),
            publisher: None,
            scope: Some("Machine".to_owned()),
            installer_category: Some("exe".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: None,
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        let candidates = vec![SearchMatch {
            source_name: "winget".to_owned(),
            source_kind: SourceKind::PreIndexed,
            id: "Microsoft.PowerToys".to_owned(),
            name: "PowerToys".to_owned(),
            moniker: None,
            version: Some("0.98.1".to_owned()),
            channel: None,
            match_criteria: None,
        }];

        let correlated = correlate_installed_package(&installed, &candidates, true).expect("correlated");
        assert_eq!(correlated.id, "Microsoft.PowerToys");
    }

    #[test]
    fn list_query_uses_available_lookup_for_tag_filters() {
        let query = ListQuery {
            tag: Some("terminal".to_owned()),
            ..ListQuery::default()
        };

        assert!(list_query_needs_available_lookup(&query));
    }

    #[test]
    fn list_tag_filter_requires_correlated_match() {
        let package = InstalledPackage {
            name: "PowerToys (Preview) x64".to_owned(),
            local_id: r"ARP\Machine\X64\PowerToys".to_owned(),
            installed_version: "0.98.1".to_owned(),
            publisher: None,
            scope: Some("Machine".to_owned()),
            installer_category: Some("exe".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: None,
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        let query = ListQuery {
            tag: Some("powertoys".to_owned()),
            ..ListQuery::default()
        };

        assert!(!list_package_matches(&package, &query));
    }

    #[test]
    fn list_lookup_ignores_display_count() {
        let query = ListQuery {
            query: Some("git".to_owned()),
            count: Some(5),
            ..ListQuery::default()
        };

        let package_query = package_query_from_list_query(&query);
        assert_eq!(package_query.count, Some(LIST_LOOKUP_MAX_RESULTS));
    }

    #[test]
    fn correlation_tiebreaks_on_unnormalized_name_prefix() {
        // `Notepad++` and `Notepad--` both normalize to `notepad` (alphanumeric filter
        // strips the trailing punctuation). Without a tiebreaker, max_by_key returned
        // whichever candidate happened to come last in iteration order. The installed
        // display name's prefix decides the correct one.
        let installed = InstalledPackage {
            name: "Notepad++ (ARM 64-bit)".to_owned(),
            local_id: r"ARP\Machine\X64\Notepad++".to_owned(),
            installed_version: "8.8.9".to_owned(),
            publisher: None,
            scope: Some("Machine".to_owned()),
            installer_category: Some("exe".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: None,
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        let candidates = vec![
            SearchMatch {
                source_name: "winget".to_owned(),
                source_kind: SourceKind::PreIndexed,
                id: "ndd.Notepad--".to_owned(),
                name: "Notepad--".to_owned(),
                moniker: None,
                version: Some("1.0.0".to_owned()),
                channel: None,
                match_criteria: None,
            },
            SearchMatch {
                source_name: "winget".to_owned(),
                source_kind: SourceKind::PreIndexed,
                id: "Notepad++.Notepad++".to_owned(),
                name: "Notepad++".to_owned(),
                moniker: None,
                version: Some("8.9.5".to_owned()),
                channel: None,
                match_criteria: None,
            },
        ];

        let correlated = correlate_installed_package(&installed, &candidates, true).expect("correlated");
        assert_eq!(correlated.id, "Notepad++.Notepad++");
    }

    #[test]
    fn loose_correlation_prefers_anchored_candidate_over_word_fragment() {
        // Without the prefix bonus, the loose substring match picked up `Studio`
        // anywhere in the installed name — so `ZeroBrane.Studio` would outrank the
        // genuinely-related `Microsoft.DotNet.SDK.10` because both scored 700 and
        // sort order favored the alphabetically-later candidate.
        let installed = InstalledPackage {
            name: "Microsoft .NET SDK 10.0.101 (arm64) from Visual Studio".to_owned(),
            local_id: r"ARP\Machine\X64\{7E9F8584-06E7-445E-9165-7486CC1B56C3}".to_owned(),
            installed_version: "40.10.18029".to_owned(),
            publisher: None,
            scope: Some("Machine".to_owned()),
            installer_category: Some("msi".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: None,
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        let candidates = vec![
            SearchMatch {
                source_name: "winget".to_owned(),
                source_kind: SourceKind::PreIndexed,
                id: "ZeroBrane.Studio".to_owned(),
                name: "Studio".to_owned(),
                moniker: None,
                version: Some("1.0".to_owned()),
                channel: None,
                match_criteria: None,
            },
            SearchMatch {
                source_name: "winget".to_owned(),
                source_kind: SourceKind::PreIndexed,
                id: "BrickLink.Studio".to_owned(),
                name: "Studio".to_owned(),
                moniker: None,
                version: Some("1.0".to_owned()),
                channel: None,
                match_criteria: None,
            },
            SearchMatch {
                source_name: "winget".to_owned(),
                source_kind: SourceKind::PreIndexed,
                id: "Microsoft.DotNet.SDK.10".to_owned(),
                name: "Microsoft .NET SDK 10.0".to_owned(),
                moniker: None,
                version: Some("10.0.204".to_owned()),
                channel: None,
                match_criteria: None,
            },
        ];

        let correlated = correlate_installed_package(&installed, &candidates, true).expect("correlated");
        assert_eq!(correlated.id, "Microsoft.DotNet.SDK.10");
    }

    #[test]
    fn msix_packages_do_not_correlate_via_name() {
        // MSIX correlation must go through the v2 index's `pfns2` table — name
        // fallback is wrong because two MSIX packages can legitimately share a
        // display name without sharing identity (`Microsoft Edge Stable` MSIX
        // vs the catalog `Microsoft.Edge` MSI, `Notepad++` Store stub MSIX vs
        // the catalog Inno installer). Even when the names match exactly the
        // catalog `Microsoft.Teams` doesn't represent the same MSIX without a
        // PFN hit; that lookup happens in `correlate_installed_via_index`.
        let installed = InstalledPackage {
            name: "Microsoft Teams".to_owned(),
            local_id: r"MSIX\MSTeams_25290.205.4069.4894_arm64__8wekyb3d8bbwe".to_owned(),
            installed_version: "25290.205.4069.4894".to_owned(),
            publisher: None,
            scope: Some("User".to_owned()),
            installer_category: Some("msix".to_owned()),
            install_location: None,
            package_family_names: vec!["MSTeams_8wekyb3d8bbwe".to_owned()],
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: None,
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        let candidates = vec![SearchMatch {
            source_name: "winget".to_owned(),
            source_kind: SourceKind::PreIndexed,
            id: "Microsoft.Teams".to_owned(),
            name: "Microsoft Teams".to_owned(),
            moniker: None,
            version: Some("26106.1906.4665.7308".to_owned()),
            channel: None,
            match_criteria: None,
        }];

        assert!(correlate_installed_package(&installed, &candidates, true).is_none());
    }

    #[test]
    fn name_fallback_refuses_ambiguous_winners() {
        // The user has Git installed (publisher "The Git Development Community"
        // — but publisher isn't in the scoring function). Two catalog packages
        // both expose name "Git": `Git.Git` and `Microsoft.Git`. Without
        // publisher disambiguation they score identically; winget refuses to
        // correlate (the install lists with empty Source). pinget must do the
        // same to avoid manufacturing an upgrade against the wrong catalog
        // package.
        let installed = InstalledPackage {
            name: "Git".to_owned(),
            local_id: r"ARP\Machine\X64\Git_is1".to_owned(),
            installed_version: "2.53.0".to_owned(),
            publisher: Some("The Git Development Community".to_owned()),
            scope: Some("Machine".to_owned()),
            installer_category: Some("exe".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: None,
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        let candidates = vec![
            SearchMatch {
                source_name: "winget".to_owned(),
                source_kind: SourceKind::PreIndexed,
                id: "Git.Git".to_owned(),
                name: "Git".to_owned(),
                moniker: None,
                version: Some("2.54.0".to_owned()),
                channel: None,
                match_criteria: None,
            },
            SearchMatch {
                source_name: "winget".to_owned(),
                source_kind: SourceKind::PreIndexed,
                id: "Microsoft.Git".to_owned(),
                name: "Git".to_owned(),
                moniker: None,
                version: Some("2.53.0.0.7".to_owned()),
                channel: None,
                match_criteria: None,
            },
        ];

        assert!(correlate_installed_package(&installed, &candidates, true).is_none());
    }

    #[test]
    fn msix_with_resource_string_name_does_not_correlate() {
        // Some MSIX entries have unresolved resource-string display names
        // (e.g. `ms-resource:appDisplayName`). Those shouldn't latch onto an
        // unrelated catalog package via the loose substring rule.
        let installed = InstalledPackage {
            name: "ms-resource:appDisplayName".to_owned(),
            local_id: r"MSIX\Microsoft.DesktopAppInstaller_1.28.239.0_arm64__8wekyb3d8bbwe".to_owned(),
            installed_version: "1.28.239.0".to_owned(),
            publisher: None,
            scope: Some("User".to_owned()),
            installer_category: Some("msix".to_owned()),
            install_location: None,
            package_family_names: vec!["Microsoft.DesktopAppInstaller_8wekyb3d8bbwe".to_owned()],
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: None,
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        let candidates = vec![SearchMatch {
            source_name: "winget".to_owned(),
            source_kind: SourceKind::PreIndexed,
            id: "Microsoft.AppInstaller".to_owned(),
            name: "App Installer".to_owned(),
            moniker: None,
            version: Some("1.28.240.0".to_owned()),
            channel: None,
            match_criteria: None,
        }];

        assert!(correlate_installed_package(&installed, &candidates, true).is_none());
    }

    #[test]
    fn strict_list_correlation_avoids_short_substring_matches() {
        let installed = InstalledPackage {
            name: "GitHub".to_owned(),
            local_id: r"ARP\User\X64\GitHub".to_owned(),
            installed_version: "1.0.0".to_owned(),
            publisher: None,
            scope: Some("User".to_owned()),
            installer_category: Some("exe".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: None,
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        let candidates = vec![SearchMatch {
            source_name: "winget".to_owned(),
            source_kind: SourceKind::PreIndexed,
            id: "Git.Git.PreRelease".to_owned(),
            name: "Git".to_owned(),
            moniker: None,
            version: Some("2.54.0".to_owned()),
            channel: None,
            match_criteria: None,
        }];

        assert!(correlate_installed_package(&installed, &candidates, false).is_none());
    }

    #[test]
    fn detects_available_upgrade_from_correlated_package() {
        let package = InstalledPackage {
            name: "AzCopy v10".to_owned(),
            local_id: r"ARP\Machine\X64\AzCopy".to_owned(),
            installed_version: "10.32.2".to_owned(),
            publisher: None,
            scope: Some("Machine".to_owned()),
            installer_category: Some("exe".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: Some(SearchMatch {
                source_name: "winget".to_owned(),
                source_kind: SourceKind::PreIndexed,
                id: "Microsoft.Azure.AZCopy.10".to_owned(),
                name: "AzCopy v10".to_owned(),
                moniker: None,
                version: Some("10.32.3".to_owned()),
                channel: None,
                match_criteria: None,
            }),
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };

        assert!(installed_package_has_upgrade(&package));
    }

    #[test]
    fn include_unknown_treats_unknown_version_as_upgradable_when_correlated() {
        let package = InstalledPackage {
            name: "Example Tool".to_owned(),
            local_id: r"ARP\User\X64\ExampleTool".to_owned(),
            installed_version: "Unknown".to_owned(),
            publisher: None,
            scope: Some("User".to_owned()),
            installer_category: Some("exe".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: Some(SearchMatch {
                source_name: "winget".to_owned(),
                source_kind: SourceKind::PreIndexed,
                id: "Contoso.ExampleTool".to_owned(),
                name: "Example Tool".to_owned(),
                moniker: None,
                version: Some("2.0.0".to_owned()),
                channel: None,
                match_criteria: None,
            }),
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        let query = ListQuery {
            upgrade_only: true,
            include_unknown: true,
            ..Default::default()
        };

        assert!(installed_package_matches_upgrade_filter(&package, &query));
        assert_eq!(
            list_match_from_installed(package, &[]).available_version.as_deref(),
            Some("2.0.0")
        );
    }

    #[test]
    fn create_repair_list_query_includes_installed_selectors() {
        let request = RepairRequest {
            query: PackageQuery {
                query: Some("powertoys".to_owned()),
                id: Some("Microsoft.PowerToys".to_owned()),
                name: Some("PowerToys".to_owned()),
                moniker: Some("powertoys".to_owned()),
                source: Some("winget".to_owned()),
                exact: true,
                version: Some("0.98.1".to_owned()),
                install_scope: Some("Machine".to_owned()),
                ..PackageQuery::default()
            },
            manifest_path: None,
            product_code: Some("{GUID}".to_owned()),
            mode: InstallerMode::Silent,
            log_path: Some(PathBuf::from("repair.log")),
            accept_package_agreements: true,
            force: true,
            ignore_security_hash: true,
        };

        let query = Repository::create_repair_list_query(&request);
        assert_eq!(query.query.as_deref(), Some("powertoys"));
        assert_eq!(query.id.as_deref(), Some("Microsoft.PowerToys"));
        assert_eq!(query.name.as_deref(), Some("PowerToys"));
        assert_eq!(query.moniker.as_deref(), Some("powertoys"));
        assert_eq!(query.product_code.as_deref(), Some("{GUID}"));
        assert_eq!(query.version.as_deref(), Some("0.98.1"));
        assert_eq!(query.source.as_deref(), Some("winget"));
        assert!(query.exact);
        assert_eq!(query.install_scope.as_deref(), Some("Machine"));
        assert_eq!(query.count, Some(100));
    }

    #[test]
    fn create_repair_install_request_forces_reinstall_of_resolved_installed_package() {
        let request = RepairRequest {
            query: PackageQuery {
                name: Some("PowerToys".to_owned()),
                source: Some("winget".to_owned()),
                locale: Some("en-US".to_owned()),
                installer_architecture: Some("x64".to_owned()),
                install_scope: Some("Machine".to_owned()),
                ..PackageQuery::default()
            },
            manifest_path: None,
            product_code: None,
            mode: InstallerMode::SilentWithProgress,
            log_path: Some(PathBuf::from("repair.log")),
            accept_package_agreements: true,
            force: false,
            ignore_security_hash: true,
        };
        let installed = ListMatch {
            name: "PowerToys".to_owned(),
            id: "Microsoft.PowerToys".to_owned(),
            local_id: r"ARP\Machine\X64\Microsoft.PowerToys".to_owned(),
            installed_version: "0.98.1".to_owned(),
            available_version: Some("0.98.2".to_owned()),
            source_name: Some("winget".to_owned()),
            publisher: None,
            scope: Some("Machine".to_owned()),
            installer_category: Some("exe".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
        };

        let install_request = Repository::create_repair_install_request(&request, Some(&installed));
        assert_eq!(install_request.query.id.as_deref(), Some("Microsoft.PowerToys"));
        assert!(install_request.query.query.is_none());
        assert!(install_request.query.name.is_none());
        assert!(install_request.query.moniker.is_none());
        assert_eq!(install_request.query.source.as_deref(), Some("winget"));
        assert_eq!(install_request.query.version.as_deref(), Some("0.98.1"));
        assert_eq!(install_request.query.locale.as_deref(), Some("en-US"));
        assert_eq!(install_request.query.installer_architecture.as_deref(), Some("x64"));
        assert_eq!(install_request.query.install_scope.as_deref(), Some("Machine"));
        assert!(install_request.query.exact);
        assert_eq!(install_request.mode, InstallerMode::SilentWithProgress);
        assert_eq!(install_request.log_path, Some(PathBuf::from("repair.log")));
        assert!(install_request.accept_package_agreements);
        assert!(install_request.force);
        assert!(install_request.ignore_security_hash);
    }

    #[test]
    fn source_scoped_pin_operations_round_trip() {
        let app_root = temp_app_root("pins");
        let result = (|| -> Result<()> {
            let repository = Repository::open_with_options(RepositoryOptions::new(app_root.clone()))?;
            repository.add_pin("Contoso.Tool", "1.0", "winget", PinType::Pinning)?;
            repository.add_pin("Contoso.Tool", "*", "test", PinType::Blocking)?;
            repository.add_pin("Fabrikam.Tool", "*", "", PinType::Pinning)?;

            assert_eq!(repository.list_pins(None)?.len(), 3);
            assert_eq!(repository.list_pins(Some("winget"))?.len(), 1);
            assert_eq!(repository.list_pins(Some("test"))?.len(), 1);

            assert!(repository.remove_pin("Contoso.Tool", Some("winget"))?);
            assert_eq!(repository.list_pins(None)?.len(), 2);
            assert!(!repository.remove_pin("Contoso.Tool", Some("winget"))?);

            repository.reset_pins(Some("test"))?;
            let remaining = repository.list_pins(None)?;
            assert_eq!(remaining.len(), 1);
            assert_eq!(remaining[0].package_id, "Fabrikam.Tool");

            repository.reset_pins(None)?;
            assert!(repository.list_pins(None)?.is_empty());
            Ok(())
        })();

        let _ = fs::remove_dir_all(&app_root);
        result.expect("pin round trip");
    }

    #[test]
    fn pin_operations_work_with_packaged_pin_schema() {
        let app_root = temp_app_root("pins_packaged_schema");
        let result = (|| -> Result<()> {
            let db_path = pins_db_path(&app_root);
            if let Some(parent) = db_path.parent() {
                fs::create_dir_all(parent)?;
            }

            let conn = Repository::open_sqlite_connection(db_path.clone())?;
            execute_batch_sql(
                &conn,
                "CREATE TABLE pin (
                    package_id TEXT NOT NULL,
                    source_id TEXT NOT NULL,
                    type INTEGER NOT NULL,
                    version TEXT NOT NULL,
                    PRIMARY KEY (package_id, source_id)
                )",
            )?;
            conn.cacheflush().context("failed to flush pin database")?;
            drop(conn);

            let repository = Repository::open_with_options(RepositoryOptions::new(app_root.clone()))?;
            repository.add_pin("Contoso.Tool", "1.2.*", "winget", PinType::Gating)?;

            let pins = repository.list_pins(None)?;
            assert_eq!(pins.len(), 1);
            assert_eq!(pins[0].package_id, "Contoso.Tool");
            assert_eq!(pins[0].version, "1.2.*");
            assert_eq!(pins[0].source_id, "winget");
            assert_eq!(pins[0].pin_type, PinType::Gating);

            let conn = Repository::open_sqlite_connection(db_path)?;
            let stored_pin = query_optional_value(
                &conn,
                "SELECT type, version FROM pin WHERE package_id = ?1 AND source_id = ?2",
                vec![
                    SqlValue::Text("Contoso.Tool".to_owned()),
                    SqlValue::Text("winget".to_owned()),
                ],
                |row| Ok((row_i64(row, 0)?, row_string(row, 1)?)),
            )?
            .ok_or_else(|| anyhow!("expected stored pin"))?;
            assert_eq!(stored_pin.0, 3);
            assert_eq!(stored_pin.1, "1.2.*");

            Ok(())
        })();

        let _ = fs::remove_dir_all(&app_root);
        result.expect("packaged pin schema round trip");
    }

    #[test]
    fn version_pin_patterns_match_exact_and_prefix_values() {
        assert!(version_matches_pin_pattern("1.2.3", "*"));
        assert!(version_matches_pin_pattern("1.2.3", "1.2.3"));
        assert!(version_matches_pin_pattern("1.2.3", "1.2.*"));
        assert!(!version_matches_pin_pattern("1.3.0", "1.2.*"));
        assert!(!version_matches_pin_pattern("1.2.3", "2.0.0"));
    }

    #[test]
    fn source_specific_pins_override_source_agnostic_pins() {
        let item = ListMatch {
            name: "Contoso Tool".to_owned(),
            id: "Contoso.Tool".to_owned(),
            local_id: r"ARP\User\X64\Contoso.Tool".to_owned(),
            installed_version: "1.0.0".to_owned(),
            available_version: Some("2.0.0".to_owned()),
            source_name: Some("winget".to_owned()),
            publisher: None,
            scope: None,
            installer_category: None,
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
        };
        let pins = vec![
            PinRecord {
                package_id: "Contoso.Tool".to_owned(),
                version: "*".to_owned(),
                source_id: String::new(),
                pin_type: PinType::Blocking,
            },
            PinRecord {
                package_id: "Contoso.Tool".to_owned(),
                version: "2.0.*".to_owned(),
                source_id: "winget".to_owned(),
                pin_type: PinType::Gating,
            },
        ];

        assert!(!is_upgrade_blocked_by_pin(&item, &pins));
    }

    #[test]
    fn blocking_pin_blocks_upgrade() {
        let item = ListMatch {
            name: "Contoso Tool".to_owned(),
            id: "Contoso.Tool".to_owned(),
            local_id: r"ARP\User\X64\Contoso.Tool".to_owned(),
            installed_version: "1.0.0".to_owned(),
            available_version: Some("2.0.0".to_owned()),
            source_name: Some("winget".to_owned()),
            publisher: None,
            scope: None,
            installer_category: None,
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
        };
        let pins = vec![PinRecord {
            package_id: "Contoso.Tool".to_owned(),
            version: "*".to_owned(),
            source_id: "winget".to_owned(),
            pin_type: PinType::Blocking,
        }];

        assert!(is_upgrade_blocked_by_pin(&item, &pins));
    }

    #[cfg(windows)]
    #[test]
    fn parses_msix_package_full_name_into_version_and_family() {
        let parsed = parse_msix_package_full_name("Microsoft.PowerToys.SparseApp_0.98.1.0_neutral__8wekyb3d8bbwe")
            .expect("package metadata");

        assert_eq!(parsed.version, "0.98.1.0");
        assert_eq!(parsed.resource_id, "");
        assert_eq!(parsed.family_name, "Microsoft.PowerToys.SparseApp_8wekyb3d8bbwe");
        assert!(!is_msix_split_resource_package(&parsed.resource_id));
    }

    #[cfg(windows)]
    #[test]
    fn classifies_msix_split_resource_package() {
        let parsed = parse_msix_package_full_name(
            "Microsoft.XboxSpeechToTextOverlay_1.97.17002.0_neutral_split.scale-125_8wekyb3d8bbwe",
        )
        .expect("package metadata");

        assert_eq!(parsed.version, "1.97.17002.0");
        assert_eq!(parsed.resource_id, "split.scale-125");
        assert_eq!(parsed.family_name, "Microsoft.XboxSpeechToTextOverlay_8wekyb3d8bbwe");
        assert!(is_msix_split_resource_package(&parsed.resource_id));
    }

    #[cfg(windows)]
    #[test]
    fn recognizes_windows_system_paths() {
        assert!(is_windows_system_path(r"C:\Windows\SystemApps\Contoso"));
        assert!(!is_windows_system_path(
            r"C:\Users\mamoreau\AppData\Local\PowerToys\WinUI3Apps"
        ));
    }

    #[test]
    fn search_ranking_prefers_exact_name_over_tag_match() {
        let query = PackageQuery {
            query: Some("PowerToys".to_owned()),
            ..Default::default()
        };
        let exact_name = SearchMatch {
            source_name: "winget".to_owned(),
            source_kind: SourceKind::PreIndexed,
            id: "Microsoft.PowerToys".to_owned(),
            name: "PowerToys".to_owned(),
            moniker: Some("powertoys".to_owned()),
            version: Some("0.98.1".to_owned()),
            channel: None,
            match_criteria: Some("Moniker: powertoys".to_owned()),
        };
        let tag_match = SearchMatch {
            source_name: "winget".to_owned(),
            source_kind: SourceKind::PreIndexed,
            id: "JiriPolasek.QRCodesforCommandPalette".to_owned(),
            name: "QR Codes for Command Palette".to_owned(),
            moniker: None,
            version: Some("0.4.0.0".to_owned()),
            channel: None,
            match_criteria: Some("Tag: microsoft-powertoys".to_owned()),
        };

        assert!(search_match_sort_score(&exact_name, &query) > search_match_sort_score(&tag_match, &query));
    }

    #[test]
    fn select_best_text_match_prefers_exact_tag_value() {
        let values = vec![
            "microsoft-powertoys".to_owned(),
            "powertoys-run".to_owned(),
            "powertoys".to_owned(),
        ];

        assert_eq!(
            select_best_text_match(values, "PowerToys", false).as_deref(),
            Some("powertoys")
        );
    }

    #[test]
    fn search_match_criteria_is_blank_for_name_match() {
        let query = PackageQuery {
            query: Some("PowerToys".to_owned()),
            ..Default::default()
        };

        let result = infer_match_criteria(
            "Microsoft.PowerToys",
            "PowerToys",
            Some("powertoys"),
            &query,
            SearchSemantics::Many,
            |_| Ok(Some("powertoys".to_owned())),
            |_| Ok(None),
        )
        .expect("match criteria");

        assert_eq!(result, None);
    }

    #[test]
    fn search_ranking_prefers_direct_name_match_even_with_unknown_version() {
        let query = PackageQuery {
            query: Some("PowerToys".to_owned()),
            ..Default::default()
        };
        let unknown_version = SearchMatch {
            source_name: "msstore".to_owned(),
            source_kind: SourceKind::Rest,
            id: "XP89DCGQ3K6VLD".to_owned(),
            name: "Microsoft PowerToys".to_owned(),
            moniker: None,
            version: Some("Unknown".to_owned()),
            channel: None,
            match_criteria: None,
        };
        let tag_match = SearchMatch {
            source_name: "winget".to_owned(),
            source_kind: SourceKind::PreIndexed,
            id: "Riri.QRCodeforCmdPal".to_owned(),
            name: "QR Code for CmdPal".to_owned(),
            moniker: None,
            version: Some("0.0.1.0".to_owned()),
            channel: None,
            match_criteria: Some("Tag: powertoys".to_owned()),
        };

        assert!(search_match_sort_score(&unknown_version, &query) > search_match_sort_score(&tag_match, &query));
    }

    #[test]
    fn search_source_fetch_results_ignore_small_display_count() {
        let query = PackageQuery {
            count: Some(5),
            ..Default::default()
        };

        assert_eq!(source_fetch_results(&query, SearchSemantics::Many), 50);
        assert_eq!(source_fetch_results(&query, SearchSemantics::Single), 5);
    }

    #[test]
    fn search_ranking_prefers_direct_name_prefix_over_tag_only_match() {
        let query = PackageQuery {
            query: Some("PowerToys".to_owned()),
            ..Default::default()
        };
        let prefix_name = SearchMatch {
            source_name: "winget".to_owned(),
            source_kind: SourceKind::PreIndexed,
            id: "advaith.CurrencyConverterPowerToys".to_owned(),
            name: "PowerToys-Run-Currency-Converter".to_owned(),
            moniker: None,
            version: Some("1.5.4".to_owned()),
            channel: None,
            match_criteria: None,
        };
        let exact_tag = SearchMatch {
            source_name: "winget".to_owned(),
            source_kind: SourceKind::PreIndexed,
            id: "Riri.QRCodeforCmdPal".to_owned(),
            name: "QR Code for CmdPal".to_owned(),
            moniker: None,
            version: Some("0.0.1.0".to_owned()),
            channel: None,
            match_criteria: Some("Tag: powertoys".to_owned()),
        };

        assert!(search_match_sort_score(&prefix_name, &query) > search_match_sort_score(&exact_tag, &query));
    }

    #[test]
    fn list_sort_prefers_main_package_then_sparse_app() {
        let main = InstalledPackage {
            name: "PowerToys (Preview) x64".to_owned(),
            local_id: r"ARP\User\X64\PowerToys".to_owned(),
            installed_version: "0.98.1".to_owned(),
            publisher: None,
            scope: Some("User".to_owned()),
            installer_category: Some("exe".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: None,
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        let sparse = InstalledPackage {
            name: "PowerToys.SparseApp".to_owned(),
            local_id: r"MSIX\Microsoft.PowerToys.SparseApp_0.98.1.0_neutral__8wekyb3d8bbwe".to_owned(),
            installed_version: "0.98.1.0".to_owned(),
            publisher: None,
            scope: Some("User".to_owned()),
            installer_category: Some("msix".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: None,
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        let extension = InstalledPackage {
            name: "PowerToys FileLocksmith Context Menu".to_owned(),
            local_id: r"MSIX\Microsoft.PowerToys.FileLocksmithContextMenu_0.98.1.0_neutral__8wekyb3d8bbwe".to_owned(),
            installed_version: "0.98.1.0".to_owned(),
            publisher: None,
            scope: Some("User".to_owned()),
            installer_category: Some("msix".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: None,
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };

        assert!(list_sort_weight(&main) < list_sort_weight(&sparse));
        assert!(list_sort_weight(&sparse) < list_sort_weight(&extension));
    }

    #[test]
    #[cfg(windows)]
    fn arp_subkey_name_extracts_registry_subkey() {
        assert_eq!(Some("ShareX"), arp_subkey_name(r"ARP\Machine\X64\ShareX"));
        assert_eq!(None, arp_subkey_name(r"MSIX\ShareX_19.0.2_x64__name"));
    }

    #[test]
    #[cfg(windows)]
    fn registry_entry_matching_prefers_local_identity_over_correlated_id() {
        let installed = ListMatch {
            name: "ShareX".to_owned(),
            id: "ShareX.ShareX".to_owned(),
            local_id: r"ARP\Machine\X64\ShareX".to_owned(),
            installed_version: "19.0.2".to_owned(),
            available_version: None,
            source_name: Some("winget".to_owned()),
            publisher: Some("ShareX Team".to_owned()),
            scope: Some("Machine".to_owned()),
            installer_category: Some("exe".to_owned()),
            install_location: Some(r"C:\Program Files\ShareX".to_owned()),
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
        };

        assert!(registry_entry_matches_installed_package(
            "ShareX", "ShareX", None, &installed
        ));
        assert!(!registry_entry_matches_installed_package(
            "ShareX.ShareX",
            "ShareX.ShareX",
            None,
            &installed
        ));
    }

    #[test]
    fn msi_arp_dispatch_requires_windows_installer_dword() {
        // A GUID-shaped Burn/EXE key must not be treated as an MSI ProductCode.
        assert!(!is_msi_arp_entry(None));
        assert!(!is_msi_arp_entry(Some(0)));
        assert!(is_msi_arp_entry(Some(1)));
    }

    #[test]
    #[cfg(windows)]
    fn build_uninstall_command_only_appends_silent_flag_when_needed() {
        assert_eq!(
            r#""C:\Program Files\ShareX\unins000.exe" /S"#,
            build_uninstall_command(r#""C:\Program Files\ShareX\unins000.exe""#, true, false)
        );
        assert_eq!(
            r#""C:\Program Files\ShareX\unins000.exe" /VERYSILENT"#,
            build_uninstall_command(r#""C:\Program Files\ShareX\unins000.exe" /VERYSILENT"#, true, false)
        );
        assert_eq!(
            r#""C:\Program Files\ShareX\unins000.exe""#,
            build_uninstall_command(r#""C:\Program Files\ShareX\unins000.exe""#, false, false)
        );
        assert_eq!(
            "winget uninstall --product-code JesseDuffield.lazygit_Microsoft.Winget.Source_8wekyb3d8bbwe",
            build_uninstall_command(
                "winget uninstall --product-code JesseDuffield.lazygit_Microsoft.Winget.Source_8wekyb3d8bbwe",
                true,
                false,
            )
        );
    }

    #[test]
    #[cfg(windows)]
    fn build_winget_uninstall_arguments_prefers_correlated_identity() {
        let installed = ListMatch {
            name: "lazygit".to_owned(),
            id: "JesseDuffield.lazygit".to_owned(),
            local_id: r"ARP\User\X64\JesseDuffield.lazygit".to_owned(),
            installed_version: "0.61.1".to_owned(),
            available_version: None,
            source_name: Some("winget".to_owned()),
            publisher: Some("Jesse Duffield".to_owned()),
            scope: Some("User".to_owned()),
            installer_category: Some("exe".to_owned()),
            install_location: Some(
                r"C:\Users\test\AppData\Local\Microsoft\WinGet\Packages\JesseDuffield.lazygit".to_owned(),
            ),
            package_family_names: Vec::new(),
            product_codes: vec!["JesseDuffield.lazygit_Microsoft.Winget.Source_8wekyb3d8bbwe".to_owned()],
            upgrade_codes: Vec::new(),
        };
        let mut request = UninstallRequest::new(PackageQuery {
            id: Some("JesseDuffield.lazygit".to_owned()),
            install_scope: Some("user".to_owned()),
            ..PackageQuery::default()
        });
        request.mode = InstallerMode::Silent;

        assert_eq!(
            Some(vec![
                "uninstall".to_owned(),
                "--id".to_owned(),
                "JesseDuffield.lazygit".to_owned(),
                "--exact".to_owned(),
                "--disable-interactivity".to_owned(),
                "--source".to_owned(),
                "winget".to_owned(),
                "--scope".to_owned(),
                "user".to_owned(),
                "--silent".to_owned(),
            ]),
            build_winget_uninstall_arguments(&installed, &request)
        );

        assert_eq!(
            Some(vec![
                "uninstall".to_owned(),
                "--id".to_owned(),
                "JesseDuffield.lazygit".to_owned(),
                "--exact".to_owned(),
                "--disable-interactivity".to_owned(),
                "--source".to_owned(),
                "winget".to_owned(),
                "--silent".to_owned(),
            ]),
            build_winget_uninstall_arguments_with_scope(&installed, &request, false)
        );
    }

    fn version_entry(version: &str, arp_min: Option<&str>, arp_max: Option<&str>) -> PackageVersionDataEntry {
        PackageVersionDataEntry {
            version: version.to_owned(),
            manifest_relative_path: format!("manifests/x/{version}"),
            manifest_hash: "00".repeat(32),
            arp_min_version: arp_min.map(str::to_owned),
            arp_max_version: arp_max.map(str::to_owned),
        }
    }

    fn v1_version(version: &str, channel: &str) -> V1VersionRow {
        V1VersionRow {
            version: version.to_owned(),
            channel: channel.to_owned(),
            pathpart_id: 0,
            manifest_hash: None,
        }
    }

    #[derive(Clone)]
    struct TestHttpResponse {
        status: u16,
        body: Vec<u8>,
        source_version: Option<String>,
        etag: Option<String>,
        last_modified: Option<String>,
        location: Option<String>,
        reject_referer: bool,
    }

    struct TestHttpServer {
        addr: SocketAddr,
        routes: Arc<Mutex<HashMap<String, TestHttpResponse>>>,
        counts: Arc<Mutex<HashMap<String, usize>>>,
        running: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl TestHttpServer {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind test HTTP server");
            let addr = listener.local_addr().expect("test HTTP server address");
            let routes = Arc::new(Mutex::new(HashMap::new()));
            let counts = Arc::new(Mutex::new(HashMap::new()));
            let running = Arc::new(AtomicBool::new(true));
            let thread_routes = Arc::clone(&routes);
            let thread_counts = Arc::clone(&counts);
            let thread_running = Arc::clone(&running);
            let handle = thread::spawn(move || {
                while thread_running.load(AtomicOrdering::SeqCst) {
                    let Ok((stream, _)) = listener.accept() else {
                        continue;
                    };
                    handle_test_http_request(stream, &thread_routes, &thread_counts);
                }
            });

            Self {
                addr,
                routes,
                counts,
                running,
                handle: Some(handle),
            }
        }

        fn url(&self) -> String {
            format!("http://{}", self.addr)
        }

        fn set_bytes(&self, path: &str, body: Vec<u8>) {
            self.set_response(
                path,
                TestHttpResponse {
                    status: 200,
                    body,
                    source_version: None,
                    etag: None,
                    last_modified: None,
                    location: None,
                    reject_referer: false,
                },
            );
        }

        fn set_redirect(&self, path: &str, location: &str) {
            self.set_redirect_with_status(path, location, 302);
        }

        fn set_redirect_with_status(&self, path: &str, location: &str, status: u16) {
            self.set_response(
                path,
                TestHttpResponse {
                    status,
                    body: Vec::new(),
                    source_version: None,
                    etag: None,
                    last_modified: None,
                    location: Some(location.to_owned()),
                    reject_referer: false,
                },
            );
        }

        fn set_bytes_without_referer(&self, path: &str, body: Vec<u8>) {
            self.set_response(
                path,
                TestHttpResponse {
                    status: 200,
                    body,
                    source_version: None,
                    etag: None,
                    last_modified: None,
                    location: None,
                    reject_referer: true,
                },
            );
        }

        fn set_source_package(&self, body: Vec<u8>, source_version: &str) {
            self.set_source_package_with_validators(body, source_version, None, None);
        }

        fn set_source_package_with_validators(
            &self,
            body: Vec<u8>,
            source_version: &str,
            etag: Option<&str>,
            last_modified: Option<&str>,
        ) {
            self.set_response(
                "/source.msix",
                TestHttpResponse {
                    status: 200,
                    body,
                    source_version: Some(source_version.to_owned()),
                    etag: etag.map(str::to_owned),
                    last_modified: last_modified.map(str::to_owned),
                    location: None,
                    reject_referer: false,
                },
            );
        }

        fn set_status(&self, path: &str, status: u16) {
            self.set_response(
                path,
                TestHttpResponse {
                    status,
                    body: Vec::new(),
                    source_version: None,
                    etag: None,
                    last_modified: None,
                    location: None,
                    reject_referer: false,
                },
            );
        }

        fn set_response(&self, path: &str, response: TestHttpResponse) {
            self.routes
                .lock()
                .expect("test HTTP routes")
                .insert(path.to_owned(), response);
        }

        fn request_count(&self, path: &str) -> usize {
            self.counts
                .lock()
                .expect("test HTTP counts")
                .get(path)
                .copied()
                .unwrap_or_default()
        }
    }

    impl Drop for TestHttpServer {
        fn drop(&mut self) {
            self.running.store(false, AtomicOrdering::SeqCst);
            let _ = TcpStream::connect(self.addr);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn handle_test_http_request(
        mut stream: TcpStream,
        routes: &Arc<Mutex<HashMap<String, TestHttpResponse>>>,
        counts: &Arc<Mutex<HashMap<String, usize>>>,
    ) {
        let mut buffer = [0u8; 2048];
        let read = stream.read(&mut buffer).unwrap_or(0);
        let request = String::from_utf8_lossy(&buffer[..read]);
        let path = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/");
        *counts
            .lock()
            .expect("test HTTP counts")
            .entry(path.to_owned())
            .or_default() += 1;
        let response = routes.lock().expect("test HTTP routes").get(path).cloned();
        let response = response.unwrap_or(TestHttpResponse {
            status: 404,
            body: Vec::new(),
            source_version: None,
            etag: None,
            last_modified: None,
            location: None,
            reject_referer: false,
        });
        let not_modified = response.status == 200
            && (response.etag.as_deref().is_some_and(|etag| {
                request_header_value(&request, "If-None-Match")
                    .is_some_and(|value| value.split(',').any(|candidate| candidate.trim() == etag))
            }) || response.last_modified.as_deref().is_some_and(|last_modified| {
                request_header_value(&request, "If-Modified-Since")
                    .is_some_and(|value| value.eq_ignore_ascii_case(last_modified))
            }));
        let status = if not_modified { 304 } else { response.status };
        let body = if not_modified {
            &[][..]
        } else if response.reject_referer && request_header_value(&request, "Referer").is_some() {
            b"<!doctype html><html><body>landing page</body></html>".as_slice()
        } else {
            response.body.as_slice()
        };
        let reason = match status {
            200 => "OK",
            301 => "Moved Permanently",
            302 => "Found",
            303 => "See Other",
            304 => "Not Modified",
            307 => "Temporary Redirect",
            308 => "Permanent Redirect",
            _ => "Not Found",
        };
        let mut headers = format!(
            "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
            status,
            reason,
            body.len()
        );
        if let Some(source_version) = response.source_version {
            headers.push_str(&format!("x-ms-meta-sourceversion: {source_version}\r\n"));
        }
        if let Some(etag) = response.etag {
            headers.push_str(&format!("ETag: {etag}\r\n"));
        }
        if let Some(last_modified) = response.last_modified {
            headers.push_str(&format!("Last-Modified: {last_modified}\r\n"));
        }
        if let Some(location) = response.location {
            headers.push_str(&format!("Location: {location}\r\n"));
        }
        headers.push_str("\r\n");
        stream.write_all(headers.as_bytes()).expect("write test HTTP headers");
        stream.write_all(body).expect("write test HTTP body");
    }

    fn request_header_value<'a>(request: &'a str, name: &str) -> Option<&'a str> {
        request.lines().find_map(|line| {
            let (header_name, value) = line.split_once(':')?;
            header_name.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }

    fn test_source_record(source_url: String) -> SourceRecord {
        SourceRecord {
            name: "test-winget".to_owned(),
            kind: SourceKind::PreIndexed,
            arg: source_url,
            identifier: "Test.Source".to_owned(),
            trust_level: "Trusted".to_owned(),
            explicit: false,
            priority: 0,
            last_update: Some(Utc::now()),
            source_version: None,
            etag: None,
            last_modified: None,
            publisher: None,
            trusted_ca: Vec::new(),
            cert_thumbprints: Vec::new(),
            artifact_signing_publisher_ids: Vec::new(),
        }
    }

    fn open_test_preindexed_repository(
        app_root: &Path,
        source: &SourceRecord,
        interval: Option<Duration>,
    ) -> Repository {
        fs::create_dir_all(app_root).expect("create app root");
        save_store(
            app_root,
            &SourceStore {
                sources: vec![source.clone()],
            },
        )
        .expect("save source store");
        Repository::open_with_options(
            RepositoryOptions::new(app_root.to_path_buf()).with_pre_indexed_source_auto_update_interval(interval),
        )
        .expect("open repository")
    }

    fn write_test_preindexed_index(app_root: &Path, source: &SourceRecord, versions: &[&str]) {
        let index_path = preindexed_index_path(app_root, source);
        if let Some(parent) = index_path.parent() {
            fs::create_dir_all(parent).expect("create source state directory");
        }
        fs::write(index_path, make_v1_index_bytes(versions)).expect("write preindexed index");
    }

    #[test]
    fn replace_file_failure_keeps_existing_target() {
        let root = temp_app_root("replace_file_failure");
        fs::create_dir_all(&root).expect("create replace root");
        let target = root.join("index.db");
        let missing_source = root.join("missing.tmp");
        fs::write(&target, b"old-index").expect("write existing target");

        let error = replace_file(&missing_source, &target).expect_err("missing replacement should fail");

        assert!(format!("{error:#}").contains("failed to replace"));
        assert_eq!(fs::read(&target).expect("existing target remains"), b"old-index");
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn replace_file_succeeds_while_target_is_open() {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE — the sharing
        // mode SQLite/Turso uses. An atomic MOVEFILE_REPLACE_EXISTING is denied
        // while this handle is open, so the stage-aside fallback must take over.
        const SHARE_ALL: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0004;

        let root = temp_app_root("replace_file_open_target");
        fs::create_dir_all(&root).expect("create replace root");
        let target = root.join("index.db");
        let source = root.join("index.new.tmp");
        fs::write(&target, b"old-index").expect("write existing target");
        fs::write(&source, b"new-index").expect("write replacement");

        let held = OpenOptions::new()
            .read(true)
            .share_mode(SHARE_ALL)
            .open(&target)
            .expect("open target with share-delete");

        replace_file(&source, &target).expect("stage-aside replace should succeed");

        assert_eq!(fs::read(&target).expect("new index in place"), b"new-index");
        drop(held);
        let _ = fs::remove_dir_all(root);
    }

    fn make_source_package(versions: &[&str]) -> Vec<u8> {
        let cursor = Cursor::new(Vec::new());
        let mut archive = zip::ZipWriter::new(cursor);
        let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        archive
            .start_file("Public/index.db", options)
            .expect("start index entry");
        archive
            .write_all(&make_v1_index_bytes(versions))
            .expect("write index entry");
        archive.finish().expect("finish source package").into_inner()
    }

    fn make_v1_index_bytes(versions: &[&str]) -> Vec<u8> {
        let root = temp_app_root("preindexed_index_bytes");
        fs::create_dir_all(&root).expect("create index temp root");
        let db_path = root.join("index.db");
        let connection = Repository::open_sqlite_connection(db_path.clone()).expect("open index db");
        let mut sql = String::from(
            "CREATE TABLE ids (id TEXT);
             CREATE TABLE names (name TEXT);
             CREATE TABLE monikers (moniker TEXT);
             CREATE TABLE versions (version TEXT);
             CREATE TABLE channels (channel TEXT);
             CREATE TABLE pathparts (parent INT64, pathpart TEXT);
             CREATE TABLE manifest (
                 id INT64,
                 name INT64,
                 moniker INT64,
                 version INT64,
                 channel INT64,
                 pathpart INT64
             );
             INSERT INTO ids(rowid, id) VALUES (1, 'Test.Package');
             INSERT INTO names(rowid, name) VALUES (1, 'Test Package');
             INSERT INTO channels(rowid, channel) VALUES (1, '');
             INSERT INTO pathparts(rowid, parent, pathpart) VALUES (1, NULL, 'manifests');
             INSERT INTO pathparts(rowid, parent, pathpart) VALUES (2, 1, 'Test.Package.yaml');",
        );
        for (index, version) in versions.iter().enumerate() {
            let rowid = index + 1;
            sql.push_str(&format!(
                "INSERT INTO versions(rowid, version) VALUES ({rowid}, '{version}');
                 INSERT INTO manifest(id, name, moniker, version, channel, pathpart) VALUES (1, 1, NULL, {rowid}, 1, 2);"
            ));
        }
        execute_batch_sql(&connection, &sql).expect("seed preindexed V1 database");
        let _ = query_rows(&connection, "PRAGMA wal_checkpoint(TRUNCATE)", Vec::new(), |_| Ok(()))
            .expect("checkpoint preindexed V1 database");
        connection.cacheflush().expect("flush preindexed V1 database");
        drop(connection);
        let bytes = fs::read(&db_path).expect("read index bytes");
        let _ = fs::remove_dir_all(root);
        bytes
    }

    fn test_manifest_yaml(version: &str) -> Vec<u8> {
        format!(
            "PackageIdentifier: Test.Package\nPackageVersion: {version}\nPackageName: Test Package\nPublisher: Test\n"
        )
        .into_bytes()
    }

    fn show_test_package(version: Option<&str>) -> PackageQuery {
        PackageQuery {
            id: Some("Test.Package".to_owned()),
            source: Some("test-winget".to_owned()),
            exact: true,
            version: version.map(str::to_owned),
            ..PackageQuery::default()
        }
    }

    #[test]
    fn preindexed_explicit_missing_version_refreshes_once_and_returns_requested_version() {
        let app_root = temp_app_root("preindexed_explicit_refresh");
        let server = TestHttpServer::start();
        server.set_status("/source2.msix", 404);
        server.set_source_package(make_source_package(&["1.0.0", "2.0.0"]), "2");
        server.set_bytes("/manifests/Test.Package.yaml", test_manifest_yaml("2.0.0"));
        let source = test_source_record(server.url());
        write_test_preindexed_index(&app_root, &source, &["1.0.0"]);
        let mut repository = open_test_preindexed_repository(&app_root, &source, None);

        let result = repository
            .show(&show_test_package(Some("2.0.0")))
            .expect("show after refresh");

        assert_eq!(result.manifest.version, "2.0.0");
        assert_eq!(repository.list_sources()[0].source_version.as_deref(), Some("2"));
        let _ = fs::remove_dir_all(app_root);
    }

    #[test]
    fn preindexed_explicit_missing_version_fails_after_refresh_instead_of_returning_latest() {
        let app_root = temp_app_root("preindexed_explicit_still_missing");
        let server = TestHttpServer::start();
        server.set_status("/source2.msix", 404);
        server.set_source_package(make_source_package(&["1.0.0"]), "same");
        let source = test_source_record(server.url());
        write_test_preindexed_index(&app_root, &source, &["1.0.0"]);
        let mut repository = open_test_preindexed_repository(&app_root, &source, None);

        let error = repository
            .show(&show_test_package(Some("2.0.0")))
            .expect_err("missing explicit version must fail");

        assert!(format!("{error:#}").contains("2.0.0"));
        let _ = fs::remove_dir_all(app_root);
    }

    #[test]
    fn preindexed_stale_index_refreshes_for_latest_requests() {
        let app_root = temp_app_root("preindexed_ttl_refresh");
        let server = TestHttpServer::start();
        server.set_status("/source2.msix", 404);
        server.set_source_package(make_source_package(&["1.0.0", "2.0.0"]), "fresh");
        server.set_bytes("/manifests/Test.Package.yaml", test_manifest_yaml("2.0.0"));
        let mut source = test_source_record(server.url());
        source.last_update = Some(Utc::now() - Duration::days(2));
        write_test_preindexed_index(&app_root, &source, &["1.0.0"]);
        let mut repository = open_test_preindexed_repository(&app_root, &source, Some(Duration::zero()));

        let result = repository
            .show(&show_test_package(None))
            .expect("show latest after TTL refresh");

        assert_eq!(result.manifest.version, "2.0.0");
        assert_eq!(repository.list_sources()[0].source_version.as_deref(), Some("fresh"));
        let _ = fs::remove_dir_all(app_root);
    }

    #[test]
    fn preindexed_stale_index_not_modified_keeps_local_index() {
        let app_root = temp_app_root("preindexed_ttl_not_modified");
        let server = TestHttpServer::start();
        server.set_status("/source2.msix", 404);
        server.set_source_package_with_validators(
            make_source_package(&["1.0.0", "2.0.0"]),
            "fresh",
            Some("\"same-index\""),
            Some("Wed, 03 Jun 2026 12:00:00 GMT"),
        );
        server.set_bytes("/manifests/Test.Package.yaml", test_manifest_yaml("1.0.0"));
        let mut source = test_source_record(server.url());
        source.last_update = Some(Utc::now() - Duration::days(2));
        source.etag = Some("\"same-index\"".to_owned());
        source.last_modified = Some("Wed, 03 Jun 2026 12:00:00 GMT".to_owned());
        write_test_preindexed_index(&app_root, &source, &["1.0.0"]);
        let mut repository = open_test_preindexed_repository(&app_root, &source, Some(Duration::zero()));

        let result = repository
            .show(&show_test_package(None))
            .expect("show latest from not-modified stale index");

        let refreshed_source = &repository.list_sources()[0];
        assert_eq!(result.manifest.version, "1.0.0");
        assert_eq!(server.request_count("/source.msix"), 1);
        assert_eq!(refreshed_source.etag.as_deref(), Some("\"same-index\""));
        assert_eq!(
            refreshed_source.last_modified.as_deref(),
            Some("Wed, 03 Jun 2026 12:00:00 GMT")
        );
        let _ = fs::remove_dir_all(app_root);
    }

    #[test]
    fn preindexed_fresh_index_mtime_skips_refresh_when_metadata_is_stale() {
        let app_root = temp_app_root("preindexed_fresh_mtime");
        let server = TestHttpServer::start();
        server.set_status("/source2.msix", 404);
        server.set_source_package(make_source_package(&["1.0.0", "2.0.0"]), "fresh");
        server.set_bytes("/manifests/Test.Package.yaml", test_manifest_yaml("1.0.0"));
        let mut source = test_source_record(server.url());
        source.last_update = Some(Utc::now() - Duration::days(2));
        write_test_preindexed_index(&app_root, &source, &["1.0.0"]);
        let mut repository = open_test_preindexed_repository(&app_root, &source, Some(Duration::minutes(1)));

        let result = repository
            .show(&show_test_package(None))
            .expect("show latest from fresh index mtime");

        assert_eq!(result.manifest.version, "1.0.0");
        assert_eq!(server.request_count("/source.msix"), 0);
        let _ = fs::remove_dir_all(app_root);
    }

    #[test]
    fn preindexed_stale_refresh_failure_falls_back_for_latest_requests() {
        let app_root = temp_app_root("preindexed_ttl_fallback");
        let server = TestHttpServer::start();
        server.set_status("/source2.msix", 404);
        server.set_status("/source.msix", 404);
        server.set_bytes("/manifests/Test.Package.yaml", test_manifest_yaml("1.0.0"));
        let mut source = test_source_record(server.url());
        source.last_update = Some(Utc::now() - Duration::days(2));
        write_test_preindexed_index(&app_root, &source, &["1.0.0"]);
        let mut repository = open_test_preindexed_repository(&app_root, &source, Some(Duration::zero()));

        let result = repository
            .show(&show_test_package(None))
            .expect("show latest from stale cache after refresh failure");

        assert_eq!(result.manifest.version, "1.0.0");
        let _ = fs::remove_dir_all(app_root);
    }

    #[test]
    fn explicit_source_search_failure_is_not_reported_as_no_match() {
        let app_root = temp_app_root("preindexed_source_search_failure");
        let server = TestHttpServer::start();
        server.set_status("/source2.msix", 404);
        server.set_status("/source.msix", 404);
        let source = test_source_record(server.url());
        let mut repository = open_test_preindexed_repository(&app_root, &source, None);

        let error = repository
            .show(&show_test_package(None))
            .expect_err("source failure must surface");
        let message = format!("{error:#}");

        assert!(message.contains("failed to search source 'test-winget'"));
        assert!(message.contains("source.msix"));
        assert!(!message.contains("no package matched the supplied query"));
        let _ = fs::remove_dir_all(app_root);
    }

    #[test]
    fn preindexed_explicit_missing_version_does_not_refresh_twice_after_stale_refresh() {
        let app_root = temp_app_root("preindexed_no_double_refresh");
        let server = TestHttpServer::start();
        server.set_status("/source2.msix", 404);
        server.set_source_package(make_source_package(&["1.0.0", "2.0.0"]), "fresh");
        let mut source = test_source_record(server.url());
        source.last_update = Some(Utc::now() - Duration::days(2));
        write_test_preindexed_index(&app_root, &source, &["1.0.0"]);
        let mut repository = open_test_preindexed_repository(&app_root, &source, Some(Duration::zero()));

        let error = repository
            .show(&show_test_package(Some("3.0.0")))
            .expect_err("still-missing explicit version must fail after one stale refresh");

        assert!(format!("{error:#}").contains("3.0.0"));
        assert_eq!(server.request_count("/source.msix"), 1);
        let _ = fs::remove_dir_all(app_root);
    }

    #[test]
    fn select_v2_version_without_explicit_filters_returns_latest() {
        let versions = vec![
            version_entry("1.0.0", None, None),
            version_entry("1.2.0", None, None),
            version_entry("1.1.0", None, None),
        ];

        let selected = select_v2_version(&versions, None, None, "Test.Package", "test").expect("latest version");

        assert_eq!(selected.version, "1.2.0");
    }

    #[test]
    fn select_v2_version_with_missing_requested_version_throws() {
        let versions = vec![version_entry("1.2.0", None, None), version_entry("1.1.0", None, None)];

        let error = select_v2_version(&versions, Some("9.9.9"), None, "Test.Package", "test")
            .expect_err("missing requested version");

        assert!(error.downcast_ref::<MissingPackageVersionError>().is_some());
        assert!(error.to_string().contains("9.9.9"));
    }

    #[test]
    fn select_v2_version_with_requested_channel_throws_instead_of_ignoring_channel() {
        let versions = vec![version_entry("1.2.0", None, None)];

        let error = select_v2_version(&versions, Some("1.2.0"), Some("beta"), "Test.Package", "test")
            .expect_err("unsupported channel request");

        assert!(error.to_string().contains("beta"));
        assert!(error.to_string().contains("channel metadata"));
    }

    #[test]
    fn select_v1_version_channel_only_returns_latest_matching_channel() {
        let versions = vec![
            v1_version("1.2.0", "stable"),
            v1_version("1.3.0", "stable"),
            v1_version("2.0.0", "preview"),
        ];

        let selected =
            select_v1_version(&versions, None, Some("stable"), "Test.Package", "test").expect("latest stable version");

        assert_eq!(selected.version, "1.3.0");
    }

    #[test]
    fn select_rest_version_channel_mismatch_throws() {
        let versions = vec![
            VersionKey {
                version: "1.2.0".to_owned(),
                channel: "stable".to_owned(),
            },
            VersionKey {
                version: "1.1.0".to_owned(),
                channel: "beta".to_owned(),
            },
        ];

        let error = select_rest_version(&versions, Some("1.2.0"), Some("beta"), "Test.Package", "test")
            .expect_err("missing version and channel pair");

        assert!(error.downcast_ref::<MissingPackageVersionError>().is_some());
    }

    #[test]
    fn map_arp_version_returns_catalog_version_inside_range() {
        // Real winget data: .NET SDK 10.0.108 declares its ARP DisplayVersion is
        // `10.1.826.23019`. compare_version on that against the catalog Version
        // `10.0.108` claims installed > available, so without this mapping the
        // upgrade was silently dropped.
        let entries = vec![
            version_entry("10.0.300", Some("10.3.26.23102"), Some("10.3.26.23102")),
            version_entry("10.0.108", Some("10.1.826.23019"), Some("10.1.826.23019")),
            version_entry("10.0.107", Some("10.1.726.21808"), Some("10.1.726.21808")),
        ];

        assert_eq!(
            map_arp_version_to_catalog(&entries, "10.1.826.23019").as_deref(),
            Some("10.0.108")
        );
    }

    #[test]
    fn map_arp_version_returns_none_when_no_range_matches() {
        // VS-installed .NET SDK reports ARP DisplayVersion `40.10.18029` which
        // doesn't sit inside any aMiV..aMaV bucket. Caller must keep the
        // original installed version (and accept that no upgrade can be
        // computed) — same as winget's behavior.
        let entries = vec![
            version_entry("10.0.300", Some("10.3.26.23102"), Some("10.3.26.23102")),
            version_entry("10.0.108", Some("10.1.826.23019"), Some("10.1.826.23019")),
        ];

        assert!(map_arp_version_to_catalog(&entries, "40.10.18029").is_none());
    }

    #[test]
    fn map_arp_version_reports_less_than_latest_for_coarse_display_version() {
        // Snagit 2025 reports ARP DisplayVersion `25.4.1`, but the catalog's
        // latest ARP build is `25.4.1.10325`. winget renders this as
        // installed `< 25.4.1` so the latest installer remains applicable.
        let entries = vec![
            version_entry("25.4.1", Some("25.4.1.10325"), Some("25.4.1.10325")),
            version_entry("25.4.0", Some("25.4.0"), Some("25.4.0.8498")),
        ];

        assert!(map_arp_version_to_catalog(&entries, "25.4.1").is_none());
        assert_eq!(
            less_than_latest_arp_anchored_version(&entries, "25.4.1").as_deref(),
            Some("< 25.4.1")
        );
        assert!(less_than_latest_arp_anchored_version(&entries, "25.4.0").is_none());
    }

    #[test]
    fn map_arp_version_reports_greater_than_latest_for_serviced_msix_framework_version() {
        // WindowsAppRuntime packages can be serviced beyond the latest winget
        // catalog versionData range. winget renders those as `> latest` and
        // does not report an available downgrade.
        let entries = vec![
            version_entry("1.5.8", Some("5001.373.1736.0"), Some("5001.373.1736.0")),
            version_entry("1.5.7", Some("5001.337.1906.0"), Some("5001.337.1906.0")),
        ];

        assert!(map_arp_version_to_catalog(&entries, "5001.400.42.0").is_none());
        assert!(less_than_latest_arp_anchored_version(&entries, "5001.400.42.0").is_none());
        assert_eq!(
            greater_than_latest_arp_anchored_version(&entries, "5001.400.42.0", "1.5.8").as_deref(),
            Some("> 1.5.8")
        );
        assert!(greater_than_latest_arp_anchored_version(&entries, "5001.337.1906.0", "1.5.8").is_none());

        let stale_normal_app_entries = vec![version_entry("2024.1.1", Some("2024.1.1.0"), Some("2024.1.1.0"))];
        assert!(
            greater_than_latest_arp_anchored_version(&stale_normal_app_entries, "2026.1.3.0", "2026.2.0.0").is_none()
        );
    }

    #[test]
    fn map_arp_version_skips_entries_missing_arp_bounds() {
        // Older catalog packages predate AppsAndFeaturesEntries and have no
        // aMiV/aMaV. Those entries must be ignored — not silently treated as
        // an unbounded range.
        let entries = vec![
            version_entry("9.0.300", None, None),
            version_entry("9.0.117", Some("9.1.1726.23010"), Some("9.1.1726.23010")),
        ];

        assert_eq!(
            map_arp_version_to_catalog(&entries, "9.1.1726.23010").as_deref(),
            Some("9.0.117")
        );
        assert!(map_arp_version_to_catalog(&entries, "1.0.0").is_none());
    }

    #[test]
    fn map_arp_version_handles_inclusive_range_endpoints() {
        // aMiV/aMaV are inclusive bounds — a version equal to either endpoint
        // must still map.
        let entries = vec![version_entry("3.14.5", Some("3.14.5.0"), Some("3.14.5.999"))];

        assert_eq!(
            map_arp_version_to_catalog(&entries, "3.14.5.0").as_deref(),
            Some("3.14.5")
        );
        assert_eq!(
            map_arp_version_to_catalog(&entries, "3.14.5.999").as_deref(),
            Some("3.14.5")
        );
        assert_eq!(
            map_arp_version_to_catalog(&entries, "3.14.5.500").as_deref(),
            Some("3.14.5")
        );
    }

    #[test]
    fn map_arp_version_ignores_unknown_marker() {
        // collect_installed_packages writes the literal "Unknown" when ARP has
        // no DisplayVersion. Trying to map that would falsely match the first
        // entry whose aMiV..aMaV string-compares to include "Unknown".
        let entries = vec![version_entry("1.0.0", Some("1.0.0"), Some("1.0.0"))];

        assert!(map_arp_version_to_catalog(&entries, "Unknown").is_none());
        assert!(map_arp_version_to_catalog(&entries, "").is_none());
    }

    #[test]
    fn latest_arp_anchored_skips_internal_versions() {
        // Microsoft.WindowsAppRuntime.1.8 publishes both an internal build
        // version (`8000.836.2153.0`, no ARP bounds) and user-facing versions
        // (`1.8.6`, `1.8.5`, …). The internal row shouldn't win — comparing
        // it against an installed canonical of `1.8.6` would falsely report
        // an upgrade. Returns the highest anchored Version instead.
        let entries = vec![
            version_entry("8000.836.2153.0", None, None),
            version_entry("1.8.6", Some("8000.806.2252.0"), Some("8000.806.2252.0")),
            version_entry("1.8.5", Some("8000.770.947.0"), Some("8000.770.947.0")),
            version_entry("1.8.0", Some("8000.616.304.0"), Some("8000.616.304.0")),
        ];

        assert_eq!(latest_arp_anchored_version(&entries).as_deref(), Some("1.8.6"));
    }

    #[test]
    fn latest_arp_anchored_returns_none_without_bounds() {
        // App Installer's versionData has no aMiV/aMaV — every version is a
        // user-facing MSIX Version. Caller must fall back to
        // `packages.latest_version` in this case.
        let entries = vec![
            version_entry("1.28.240.0", None, None),
            version_entry("1.27.470.0", None, None),
        ];

        assert!(latest_arp_anchored_version(&entries).is_none());
    }

    #[test]
    fn list_match_from_installed_prefers_correlated_id_and_source_name() {
        let package = InstalledPackage {
            name: "AzCopy v10".to_owned(),
            local_id: r"ARP\Machine\X64\AzCopy".to_owned(),
            installed_version: "10.32.2".to_owned(),
            publisher: Some("Microsoft".to_owned()),
            scope: Some("Machine".to_owned()),
            installer_category: Some("exe".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: Some(SearchMatch {
                source_name: "winget".to_owned(),
                source_kind: SourceKind::PreIndexed,
                id: "Microsoft.Azure.AZCopy.10".to_owned(),
                name: "AzCopy v10".to_owned(),
                moniker: None,
                version: Some("10.32.3".to_owned()),
                channel: None,
                match_criteria: None,
            }),
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };

        let item = list_match_from_installed(package, &[]);

        assert_eq!(item.id, "Microsoft.Azure.AZCopy.10");
        assert_eq!(item.local_id, r"ARP\Machine\X64\AzCopy");
        assert_eq!(item.source_name.as_deref(), Some("winget"));
        assert_eq!(item.available_version.as_deref(), Some("10.32.3"));
    }

    #[test]
    fn suppress_duplicate_available_versions_keeps_available_only_on_newest_installed_row() {
        let rows = vec![
            ListMatch {
                name: "Example 1.0".to_owned(),
                id: "Example.Tool".to_owned(),
                local_id: r"ARP\Machine\X64\old".to_owned(),
                installed_version: "1.0.0".to_owned(),
                available_version: Some("3.0.0".to_owned()),
                source_name: Some("winget".to_owned()),
                publisher: None,
                scope: None,
                installer_category: None,
                install_location: None,
                package_family_names: Vec::new(),
                product_codes: Vec::new(),
                upgrade_codes: Vec::new(),
            },
            ListMatch {
                name: "Example 2.0".to_owned(),
                id: "Example.Tool".to_owned(),
                local_id: r"ARP\Machine\X64\new".to_owned(),
                installed_version: "2.0.0".to_owned(),
                available_version: Some("3.0.0".to_owned()),
                source_name: Some("winget".to_owned()),
                publisher: None,
                scope: None,
                installer_category: None,
                install_location: None,
                package_family_names: Vec::new(),
                product_codes: Vec::new(),
                upgrade_codes: Vec::new(),
            },
            ListMatch {
                name: "Other".to_owned(),
                id: "Other.Tool".to_owned(),
                local_id: r"ARP\Machine\X64\other".to_owned(),
                installed_version: "1.0.0".to_owned(),
                available_version: Some("2.0.0".to_owned()),
                source_name: Some("winget".to_owned()),
                publisher: None,
                scope: None,
                installer_category: None,
                install_location: None,
                package_family_names: Vec::new(),
                product_codes: Vec::new(),
                upgrade_codes: Vec::new(),
            },
        ];

        let result = suppress_duplicate_available_versions(rows);

        assert_eq!(result[0].available_version, None);
        assert_eq!(result[1].available_version.as_deref(), Some("3.0.0"));
        assert_eq!(result[2].available_version.as_deref(), Some("2.0.0"));
    }

    #[test]
    fn plain_list_keeps_canonical_id_distinct_from_local_id_for_correlated_rows() {
        let package = InstalledPackage {
            name: "Atlassian CLI".to_owned(),
            local_id: r"ARP\User\X64\Atlassian.AtlassianCLI_Microsoft.Winget.Source_8wekyb3d8bbwe".to_owned(),
            installed_version: "1.3.18-stable".to_owned(),
            publisher: Some("Atlassian".to_owned()),
            scope: Some("User".to_owned()),
            installer_category: Some("exe".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: Some(SearchMatch {
                source_name: "winget".to_owned(),
                source_kind: SourceKind::PreIndexed,
                id: "Atlassian.AtlassianCLI".to_owned(),
                name: "Atlassian CLI".to_owned(),
                moniker: None,
                version: Some("1.3.18-stable".to_owned()),
                channel: None,
                match_criteria: Some("ProductCode".to_owned()),
            }),
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };

        let item = list_match_from_installed(package, &[]);

        assert_eq!(item.id, "Atlassian.AtlassianCLI");
        assert_eq!(
            item.local_id,
            r"ARP\User\X64\Atlassian.AtlassianCLI_Microsoft.Winget.Source_8wekyb3d8bbwe"
        );
        assert_ne!(item.id, item.local_id);
        assert_eq!(item.source_name.as_deref(), Some("winget"));
    }

    #[test]
    fn list_match_from_installed_derives_winget_portable_identity_from_local_id() {
        let package = InstalledPackage {
            name: "FFmpeg".to_owned(),
            local_id: r"ARP\User\X64\Gyan.FFmpeg_Microsoft.Winget.Source_8wekyb3d8bbwe".to_owned(),
            installed_version: "8.0".to_owned(),
            publisher: Some("Gyan".to_owned()),
            scope: Some("User".to_owned()),
            installer_category: Some("portable".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: None,
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        let sources = vec![SourceRecord {
            name: "winget".to_owned(),
            kind: SourceKind::PreIndexed,
            arg: "https://cdn.winget.microsoft.com/cache".to_owned(),
            identifier: "Microsoft.Winget.Source_8wekyb3d8bbwe".to_owned(),
            trust_level: "Trusted".to_owned(),
            explicit: false,
            priority: 0,
            last_update: None,
            source_version: None,
            etag: None,
            last_modified: None,
            publisher: None,
            trusted_ca: Vec::new(),
            cert_thumbprints: Vec::new(),
            artifact_signing_publisher_ids: Vec::new(),
        }];

        let item = list_match_from_installed(package, &sources);

        assert_eq!(item.id, "Gyan.FFmpeg");
        assert_eq!(
            item.local_id,
            r"ARP\User\X64\Gyan.FFmpeg_Microsoft.Winget.Source_8wekyb3d8bbwe"
        );
        assert_eq!(item.source_name.as_deref(), Some("winget"));
    }

    #[test]
    fn list_match_from_installed_uses_winget_arp_identity_metadata() {
        let package = InstalledPackage {
            name: "tessl".to_owned(),
            local_id: r"ARP\User\X64\tessl.tessl_api.winget.pro".to_owned(),
            installed_version: "0.77.0".to_owned(),
            publisher: Some("tessl.io".to_owned()),
            scope: Some("User".to_owned()),
            installer_category: Some("portable".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: None,
            winget_package_identifier: Some("tessl.tessl".to_owned()),
            winget_source_identifier: Some("api.winget.pro".to_owned()),
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };

        let item = list_match_from_installed(package, &[]);

        assert_eq!(item.id, "tessl.tessl");
        assert_eq!(item.source_name.as_deref(), Some("api.winget.pro"));
    }

    #[test]
    fn list_match_from_installed_maps_winget_arp_source_identifier_to_configured_name() {
        let package = InstalledPackage {
            name: "tessl".to_owned(),
            local_id: r"ARP\User\X64\tessl.tessl_api.winget.pro".to_owned(),
            installed_version: "0.77.0".to_owned(),
            publisher: Some("tessl.io".to_owned()),
            scope: Some("User".to_owned()),
            installer_category: Some("portable".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: None,
            winget_package_identifier: Some("tessl.tessl".to_owned()),
            winget_source_identifier: Some("api.winget.pro".to_owned()),
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        let sources = vec![SourceRecord {
            name: "winget.pro".to_owned(),
            kind: SourceKind::Rest,
            arg: "https://api.winget.pro/4259fd23-6fcd-46bf-9287-be8833cfbdd5".to_owned(),
            identifier: "api.winget.pro".to_owned(),
            trust_level: "Trusted".to_owned(),
            explicit: false,
            priority: 0,
            last_update: None,
            source_version: None,
            etag: None,
            last_modified: None,
            publisher: None,
            trusted_ca: Vec::new(),
            cert_thumbprints: Vec::new(),
            artifact_signing_publisher_ids: Vec::new(),
        }];

        let item = list_match_from_installed(package, &sources);

        assert_eq!(item.id, "tessl.tessl");
        assert_eq!(item.source_name.as_deref(), Some("winget.pro"));
    }

    #[test]
    fn list_match_from_installed_keeps_scanning_portable_source_identifiers() {
        let package = InstalledPackage {
            name: "Example".to_owned(),
            local_id: r"ARP\User\X64\Vendor.Example_short".to_owned(),
            installed_version: "1.0".to_owned(),
            publisher: Some("Vendor".to_owned()),
            scope: Some("User".to_owned()),
            installer_category: Some("portable".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: None,
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        let sources = vec![
            SourceRecord {
                name: "long".to_owned(),
                kind: SourceKind::PreIndexed,
                arg: "https://example.invalid/long".to_owned(),
                identifier: "identifier-longer-than-local-id".to_owned(),
                trust_level: "Trusted".to_owned(),
                explicit: false,
                priority: 0,
                last_update: None,
                source_version: None,
                etag: None,
                last_modified: None,
                publisher: None,
                trusted_ca: Vec::new(),
                cert_thumbprints: Vec::new(),
                artifact_signing_publisher_ids: Vec::new(),
            },
            SourceRecord {
                name: "short".to_owned(),
                kind: SourceKind::PreIndexed,
                arg: "https://example.invalid/short".to_owned(),
                identifier: "short".to_owned(),
                trust_level: "Trusted".to_owned(),
                explicit: false,
                priority: 1,
                last_update: None,
                source_version: None,
                etag: None,
                last_modified: None,
                publisher: None,
                trusted_ca: Vec::new(),
                cert_thumbprints: Vec::new(),
                artifact_signing_publisher_ids: Vec::new(),
            },
        ];

        let item = list_match_from_installed(package, &sources);

        assert_eq!(item.id, "Vendor.Example");
        assert_eq!(item.source_name.as_deref(), Some("short"));
    }

    #[test]
    fn list_response_serialization_keeps_pascal_case_fields() {
        let response = ListResponse {
            matches: vec![ListMatch {
                name: "PowerToys".to_owned(),
                id: "Microsoft.PowerToys".to_owned(),
                local_id: r"ARP\Machine\X64\PowerToys".to_owned(),
                installed_version: "0.98.1".to_owned(),
                available_version: Some("0.99.0".to_owned()),
                source_name: Some("winget".to_owned()),
                publisher: Some("Microsoft".to_owned()),
                scope: Some("Machine".to_owned()),
                installer_category: Some("msi".to_owned()),
                install_location: None,
                package_family_names: Vec::new(),
                product_codes: Vec::new(),
                upgrade_codes: Vec::new(),
            }],
            warnings: Vec::new(),
            truncated: false,
        };

        let value = serde_json::to_value(&response).expect("serialize list response");
        let match_value = &value["Matches"][0];

        assert_eq!(match_value["LocalId"], r"ARP\Machine\X64\PowerToys");
        assert_eq!(match_value["InstalledVersion"], "0.98.1");
        assert_eq!(match_value["AvailableVersion"], "0.99.0");
        assert_eq!(match_value["SourceName"], "winget");
        assert!(match_value.get("local_id").is_none());
        assert!(match_value.get("installed_version").is_none());
        assert!(match_value.get("available_version").is_none());
        assert!(match_value.get("source_name").is_none());
    }

    #[test]
    fn search_response_serialization_preserves_minimum_pascal_case_shape() {
        let response = SearchResponse {
            matches: vec![SearchMatch {
                source_name: "msstore".to_owned(),
                source_kind: SourceKind::Rest,
                id: "9WZDNCRFJBMP".to_owned(),
                name: "Microsoft To Do".to_owned(),
                moniker: None,
                version: Some("2.123.456.0".to_owned()),
                channel: None,
                match_criteria: None,
            }],
            warnings: Vec::new(),
            truncated: false,
        };

        let value = serde_json::to_value(&response).expect("serialize search response");
        let match_value = &value["Matches"][0];

        assert_eq!(match_value["Name"], "Microsoft To Do");
        assert_eq!(match_value["Id"], "9WZDNCRFJBMP");
        assert_eq!(match_value["Version"], "2.123.456.0");
        assert_eq!(match_value["SourceName"], "msstore");
        assert!(match_value.get("source_name").is_none());
    }

    #[test]
    fn versions_result_serialization_keeps_pascal_case_fields() {
        let result = VersionsResult {
            package: SearchMatch {
                source_name: "winget".to_owned(),
                source_kind: SourceKind::PreIndexed,
                id: "Microsoft.PowerToys".to_owned(),
                name: "PowerToys".to_owned(),
                moniker: None,
                version: Some("0.99.0".to_owned()),
                channel: None,
                match_criteria: None,
            },
            versions: vec![
                VersionKey {
                    version: "0.99.0".to_owned(),
                    channel: "stable".to_owned(),
                },
                VersionKey {
                    version: "0.100.0-preview".to_owned(),
                    channel: "preview".to_owned(),
                },
            ],
            warnings: Vec::new(),
        };

        let value = serde_json::to_value(&result).expect("serialize versions result");

        assert_eq!(value["Versions"][0]["Version"], "0.99.0");
        assert_eq!(value["Versions"][0]["Channel"], "stable");
        assert_eq!(value["Versions"][1]["Version"], "0.100.0-preview");
        assert_eq!(value["Versions"][1]["Channel"], "preview");
        assert!(value.get("versions").is_none());
    }

    #[test]
    fn version_data_parses_arp_bounds_from_winget_payload() {
        // Sanity check that aMiV/aMaV deserialize from a real-world
        // versionData.mszyml payload shape. Without `default`, packages
        // predating AppsAndFeaturesEntries would fail to parse.
        let payload = "sV: 1.0\nvD:\n- v: 10.0.300\n  aMiV: 10.3.26.23102\n  aMaV: 10.3.26.23102\n  rP: manifests/m/Microsoft/DotNet/SDK/10/10.0.300/4f87\n  s256H: 0e633f7fa41d0322ff185d25783951f2ed343f27965b165066d9f75d5689a48b\n- v: 9.0.0\n  rP: manifests/m/Microsoft/DotNet/SDK/10/9.0.0/0000\n  s256H: 0e633f7fa41d0322ff185d25783951f2ed343f27965b165066d9f75d5689a48b\n";

        let document = serde_yaml::from_str::<PackageVersionDataDocument>(payload).expect("parse versionData.mszyml");
        assert_eq!(document.versions.len(), 2);
        assert_eq!(document.versions[0].arp_min_version.as_deref(), Some("10.3.26.23102"));
        assert_eq!(document.versions[0].arp_max_version.as_deref(), Some("10.3.26.23102"));
        assert!(document.versions[1].arp_min_version.is_none());
        assert!(document.versions[1].arp_max_version.is_none());
    }

    #[test]
    fn msix_resource_string_name_resolves_to_catalog_name() {
        // App Installer's MSIX manifest stores DisplayName as
        // `ms-resource:appDisplayName`. Once we correlate it via PFN, we
        // know the catalog calls it `App Installer` — show that instead of
        // the unresolved placeholder, matching winget's output.
        let mut package = InstalledPackage {
            name: "ms-resource:appDisplayName".to_owned(),
            local_id: r"MSIX\Microsoft.DesktopAppInstaller_1.28.239.0_arm64__8wekyb3d8bbwe".to_owned(),
            installed_version: "1.28.239.0".to_owned(),
            publisher: None,
            scope: Some("User".to_owned()),
            installer_category: Some("msix".to_owned()),
            install_location: None,
            package_family_names: vec!["Microsoft.DesktopAppInstaller_8wekyb3d8bbwe".to_owned()],
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: Some(SearchMatch {
                source_name: "winget".to_owned(),
                source_kind: SourceKind::PreIndexed,
                id: "Microsoft.AppInstaller".to_owned(),
                name: "App Installer".to_owned(),
                moniker: None,
                version: Some("1.28.240.0".to_owned()),
                channel: None,
                match_criteria: Some("PackageFamilyName".to_owned()),
            }),
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        apply_msix_resource_string_name_fix(&mut package);
        assert_eq!(package.name, "App Installer");
    }

    #[test]
    fn msix_resource_string_fix_is_a_noop_when_not_msix() {
        // ARP rows can also carry unusual display names; the fix is gated
        // on the local_id prefix so a `ms-resource:` literal that somehow
        // appears in an ARP DisplayName (extremely unlikely, but possible)
        // doesn't get silently rewritten.
        let mut package = InstalledPackage {
            name: "ms-resource:appDisplayName".to_owned(),
            local_id: r"ARP\Machine\X64\{deadbeef}".to_owned(),
            installed_version: "1.0".to_owned(),
            publisher: None,
            scope: Some("Machine".to_owned()),
            installer_category: Some("msi".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: Some(SearchMatch {
                source_name: "winget".to_owned(),
                source_kind: SourceKind::PreIndexed,
                id: "Some.Package".to_owned(),
                name: "Should Not Apply".to_owned(),
                moniker: None,
                version: Some("1.0".to_owned()),
                channel: None,
                match_criteria: None,
            }),
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        apply_msix_resource_string_name_fix(&mut package);
        assert_eq!(package.name, "ms-resource:appDisplayName");
    }

    #[test]
    fn msix_resource_string_fix_skips_resolved_names() {
        // The vast majority of MSIX entries have already-resolved names
        // (`Microsoft Teams`, `Notepad++`, etc.). The fix must not touch
        // those — `meta.name` and the installed name may legitimately
        // differ (`Microsoft Teams` vs `Microsoft Teams (work or school)`).
        let mut package = InstalledPackage {
            name: "Microsoft Teams".to_owned(),
            local_id: r"MSIX\MSTeams_25290.205.4069.4894_arm64__8wekyb3d8bbwe".to_owned(),
            installed_version: "25290.205.4069.4894".to_owned(),
            publisher: None,
            scope: Some("User".to_owned()),
            installer_category: Some("msix".to_owned()),
            install_location: None,
            package_family_names: vec!["MSTeams_8wekyb3d8bbwe".to_owned()],
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: Some(SearchMatch {
                source_name: "winget".to_owned(),
                source_kind: SourceKind::PreIndexed,
                id: "Microsoft.Teams".to_owned(),
                name: "Microsoft Teams Catalog Name".to_owned(),
                moniker: None,
                version: Some("26106.1906.4665.7308".to_owned()),
                channel: None,
                match_criteria: Some("PackageFamilyName".to_owned()),
            }),
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        apply_msix_resource_string_name_fix(&mut package);
        assert_eq!(package.name, "Microsoft Teams");
    }

    #[cfg(windows)]
    #[test]
    fn unflip_packed_guid_reverses_msi_installer_packing() {
        // The MSI Installer hive packs GUIDs by char-reversing each of the 11
        // chunks (8/4/4/2*8). This is the encoding used inside
        // `HKLM\SOFTWARE\Classes\Installer\UpgradeCodes\<key>` subkey names
        // and their value names. Verified against the user's installed
        // Node.js ProductCode `{9292CBD9-...}` whose packed form (from the
        // live registry) is `9DBC2929593B4D2488740C8E00C4F652`.
        assert_eq!(
            unflip_packed_guid("9DBC2929593B4D2488740C8E00C4F652").as_deref(),
            Some("{9292cbd9-b395-42d4-8847-c0e8004c6f25}")
        );
        // And the reverse case — Node.js UpgradeCode `{47c07a3a-...}` packed
        // form `A3A70C74FE2431248AD5F8A59570C782`.
        assert_eq!(
            unflip_packed_guid("A3A70C74FE2431248AD5F8A59570C782").as_deref(),
            Some("{47c07a3a-42ef-4213-a85d-8f5a59077c28}")
        );
        // Reject non-32-char or non-hex inputs.
        assert!(unflip_packed_guid("nothex").is_none());
        assert!(unflip_packed_guid("9DBC2929593B4D2488740C8E00C4F65").is_none()); // 31 chars
        assert!(unflip_packed_guid("ZZZZZZZZ593B4D2488740C8E00C4F652").is_none());
    }

    fn installed_with_correlated(id: &str, installed_version: &str, canonical: bool) -> InstalledPackage {
        InstalledPackage {
            name: format!("{id} install"),
            local_id: format!(r"ARP\Machine\X64\{id}"),
            installed_version: installed_version.to_owned(),
            publisher: None,
            scope: Some("Machine".to_owned()),
            installer_category: Some("msi".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: Some(SearchMatch {
                source_name: "winget".to_owned(),
                source_kind: SourceKind::PreIndexed,
                id: id.to_owned(),
                name: id.to_owned(),
                moniker: None,
                version: Some("99.0.0".to_owned()),
                channel: None,
                match_criteria: None,
            }),
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: canonical,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        }
    }

    #[test]
    fn dedupe_keeps_canonical_row_over_raw_arp_row() {
        // Two installed entries correlate to the same catalog id. One had its
        // ARP version remapped to a catalog Version via aMiV/aMaV (canonical);
        // the other did not (e.g. VS-installed .NET SDK whose ARP
        // `40.10.18029` doesn't fit any bucket). Without the canonical
        // preference, `compare_version` says `40.x.x.x > 10.0.108` so the
        // wrong row wins and the upgrade silently disappears.
        let raw = installed_with_correlated("Microsoft.DotNet.SDK.10", "40.10.18029", false);
        let canonical = installed_with_correlated("Microsoft.DotNet.SDK.10", "10.0.108", true);

        let result = dedupe_correlated_for_upgrade(vec![raw, canonical]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].installed_version, "10.0.108");
        assert!(result[0].installed_version_canonical);
    }

    #[test]
    fn dedupe_keeps_highest_among_canonical_rows() {
        let lower = installed_with_correlated("Microsoft.WindowsAppRuntime.1.7", "1.7.7", true);
        let higher = installed_with_correlated("Microsoft.WindowsAppRuntime.1.7", "1.7.9", true);

        let result = dedupe_correlated_for_upgrade(vec![lower, higher]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].installed_version, "1.7.9");
    }

    #[test]
    fn dedupe_leaves_uncorrelated_rows_alone() {
        // Uncorrelated entries don't reach upgrade output anyway (the
        // upgrade filter requires correlation), but the dedupe pass must not
        // drop them — `pinget list` could share this code path in the future.
        let uncorrelated = InstalledPackage {
            name: "Foo".to_owned(),
            local_id: r"ARP\Machine\X64\Foo".to_owned(),
            installed_version: "1.0".to_owned(),
            publisher: None,
            scope: Some("Machine".to_owned()),
            installer_category: Some("exe".to_owned()),
            install_location: None,
            package_family_names: Vec::new(),
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: None,
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        let result = dedupe_correlated_for_upgrade(vec![uncorrelated]);
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn rest_manifest_query_params_omit_unknown_version_and_append_market() {
        let info = RestInformation {
            source_identifier: "StoreEdgeFD".to_owned(),
            server_supported_versions: vec!["1.6.0".to_owned()],
            required_package_match_fields: vec!["market".to_owned()],
            unsupported_package_match_fields: Vec::new(),
            required_query_parameters: vec!["market".to_owned()],
            unsupported_query_parameters: vec!["Channel".to_owned()],
        };

        let unknown_params = build_rest_manifest_query_params("Unknown", "preview", &info);
        assert_eq!(unknown_params, vec![("Market", default_market())]);

        let known_params = build_rest_manifest_query_params("1.2.3", "preview", &info);
        assert_eq!(
            known_params,
            vec![("Version", "1.2.3".to_owned()), ("Market", default_market())]
        );
    }

    #[test]
    fn parse_rest_manifest_handles_msstore_unknown_version_and_product_identifier() {
        let payload = br#"{
          "Data": {
            "PackageIdentifier": "9WZDNCRFJB3H",
            "Versions": [
              {
                "PackageVersion": "Unknown",
                "DefaultLocale": {
                  "PackageLocale": "en-us",
                  "Publisher": "Katans",
                  "PackageName": "Todo",
                  "Agreements": [
                    {
                      "AgreementLabel": "Terms of Transaction",
                      "AgreementUrl": "https://aka.ms/microsoft-store-terms-of-transaction"
                    }
                  ]
                },
                "Installers": [
                  {
                    "MSStoreProductIdentifier": "9WZDNCRFJB3H",
                    "Architecture": "x64",
                    "InstallerType": "msstore",
                    "PackageFamilyName": "21767Katans.Todo_ey1k83fg9dn8w",
                    "Scope": "user"
                  }
                ]
              }
            ]
          }
        }"#;

        let (manifest, document) = parse_rest_manifest(payload, "9WZDNCRFJB3H", "Unknown", "").expect("parse");
        assert_eq!(manifest.id, "9WZDNCRFJB3H");
        assert_eq!(manifest.name, "Todo");
        assert_eq!(manifest.version, "Unknown");
        assert_eq!(manifest.agreements.len(), 1);
        assert_eq!(manifest.installers.len(), 1);
        assert_eq!(manifest.installers[0].installer_type.as_deref(), Some("msstore"));
        assert_eq!(
            manifest.installers[0].msstore_product_identifier.as_deref(),
            Some("9WZDNCRFJB3H")
        );
        assert_eq!(
            manifest.installers[0].package_family_name.as_deref(),
            Some("21767Katans.Todo_ey1k83fg9dn8w")
        );
        assert_eq!(document["PackageVersion"], "Unknown");
    }

    #[test]
    fn parse_rest_manifest_resolves_concrete_version_when_search_version_was_unknown() {
        let payload = br#"{
          "Data": {
            "PackageIdentifier": "XP9KHM4BK9FZ7Q",
            "Versions": [
              {
                "PackageVersion": "1.113.0",
                "DefaultLocale": {
                  "PackageLocale": "en-us",
                  "Publisher": "Microsoft Corporation",
                  "PackageName": "Visual Studio Code"
                },
                "Installers": [
                  {
                    "Architecture": "x64",
                    "InstallerType": "exe",
                    "InstallerUrl": "https://example.test/vscode.exe",
                    "InstallerSha256": "9490453f2d73eb32f365c631bbad3b9d4837af27ce31ad6cb3dad56c50b0a5fa"
                  }
                ]
              }
            ]
          }
        }"#;

        let (manifest, document) = parse_rest_manifest(payload, "XP9KHM4BK9FZ7Q", "Unknown", "").expect("parse");
        assert_eq!(manifest.version, "1.113.0");
        assert_eq!(manifest.name, "Visual Studio Code");
        assert_eq!(document["PackageVersion"], "1.113.0");

        let missing = parse_rest_manifest(payload, "XP9KHM4BK9FZ7Q", "1.2.3", "");
        assert!(missing.is_err());
    }

    #[test]
    fn create_install_no_op_result_does_not_skip_when_version_is_unknown() {
        let request = InstallRequest::new(PackageQuery::default());
        let unknown_manifest = sample_manifest("9WZDNCRFJB3H", "Unknown", "Todo");
        let installed_real = ListMatch {
            name: "Todo".to_owned(),
            id: "9WZDNCRFJB3H".to_owned(),
            local_id: r"MSIX\21767Katans.Todo_1.3.1.64_x64__ey1k83fg9dn8w".to_owned(),
            installed_version: "1.3.1.64".to_owned(),
            available_version: Some("Unknown".to_owned()),
            source_name: Some("msstore".to_owned()),
            publisher: None,
            scope: Some("User".to_owned()),
            installer_category: Some("msix".to_owned()),
            install_location: None,
            package_family_names: vec!["21767Katans.Todo_ey1k83fg9dn8w".to_owned()],
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
        };
        assert!(Repository::create_install_no_op_result(&request, &unknown_manifest, Some(&installed_real)).is_none());

        let known_manifest = sample_manifest("Test.Package", "1.0.0", "Test");
        let mut installed_unknown = installed_real;
        installed_unknown.installed_version = "Unknown".to_owned();
        assert!(Repository::create_install_no_op_result(&request, &known_manifest, Some(&installed_unknown)).is_none());
    }

    #[test]
    fn compare_version_treats_unknown_as_lowest() {
        assert_eq!(compare_version("Unknown", "Unknown"), Ordering::Equal);
        assert_eq!(compare_version("Unknown", "1.0.0"), Ordering::Less);
        assert_eq!(compare_version("1.0.0", "Unknown"), Ordering::Greater);
    }

    #[test]
    fn build_msstore_install_script_embeds_parameters_and_entitlement_flow() {
        let script = build_msstore_install_script("9WZDNCRFJB3H", false, true, false);
        assert!(script.contains("$productId = '9WZDNCRFJB3H'"));
        assert!(script.contains("$isMachine = $false"));
        assert!(script.contains("$isSilent = $true"));
        assert!(script.contains("StartProductInstallAsync"));
        assert!(script.contains("GetFreeUserEntitlementAsync"));
        assert!(script.contains("GetFreeDeviceEntitlementAsync"));
        assert!(script.contains("exit -1978335205"));
        assert!(script.contains("exit -1978335204"));
        assert!(script.contains("$err.HResult"));
    }

    #[test]
    fn correlate_installed_package_from_located_matches_rest_package_family_name() {
        let installed = InstalledPackage {
            name: "21767Katans.Todo".to_owned(),
            local_id: r"MSIX\21767Katans.Todo_1.3.1.64_x64__ey1k83fg9dn8w".to_owned(),
            installed_version: "1.3.1.64".to_owned(),
            publisher: None,
            scope: Some("User".to_owned()),
            installer_category: Some("msix".to_owned()),
            install_location: None,
            package_family_names: vec!["21767Katans.Todo_ey1k83fg9dn8w".to_owned()],
            product_codes: Vec::new(),
            upgrade_codes: Vec::new(),
            correlated: None,
            winget_package_identifier: None,
            winget_source_identifier: None,
            installed_version_canonical: false,
            correlated_requires_explicit_upgrade: false,
            correlated_lacks_compatible_installer: false,
        };
        let located = vec![LocatedMatch {
            display: SearchMatch {
                source_name: "msstore".to_owned(),
                source_kind: SourceKind::Rest,
                id: "9WZDNCRFJB3H".to_owned(),
                name: "Todo".to_owned(),
                moniker: None,
                version: Some("Unknown".to_owned()),
                channel: None,
                match_criteria: None,
            },
            source_index: 0,
            locator: MatchLocator::Rest {
                package_id: "9WZDNCRFJB3H".to_owned(),
                versions: vec![VersionKey {
                    version: "Unknown".to_owned(),
                    channel: String::new(),
                }],
                package_family_names: vec!["21767Katans.Todo_ey1k83fg9dn8w".to_owned()],
                product_codes: Vec::new(),
                upgrade_codes: Vec::new(),
            },
        }];

        let correlated = correlate_installed_package_from_located(&installed, &located).expect("correlated");
        assert_eq!(correlated.id, "9WZDNCRFJB3H");
        assert_eq!(correlated.source_name, "msstore");
    }
}
