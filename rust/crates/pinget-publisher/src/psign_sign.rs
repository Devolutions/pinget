//! Signs MSIX-family packages in-process using `psign-signing`.

use std::path::{Path, PathBuf};
use std::{env, fs};

use psign_signing::{
    PortableDigestAlgorithm, PortableSignRequest, PortableTimestampDigestAlgorithm, portable_sign_file_verified,
};

use crate::{PublisherError, Result, SignReport, SigningOptions, display_path, reject_reparse_components};

pub(crate) const SIGNING_BACKEND_NAME: &str = "psign-signing";
pub(crate) const VERIFICATION_BACKEND_NAME: &str = "psign-core";

const ALLOWED_MSIX_EXTENSIONS: &[&str] = &["msix", "appx", "msixbundle", "appxbundle"];

/// Ensures `path` has an MSIX-family extension supported by built-in signing.
pub(crate) fn validate_msix_extension(path: &Path) -> Result<()> {
    let extension = path.extension().and_then(|value| value.to_str()).unwrap_or_default();
    if !ALLOWED_MSIX_EXTENSIONS
        .iter()
        .any(|allowed| extension.eq_ignore_ascii_case(allowed))
    {
        let name = path
            .file_name()
            .map(|value| value.to_string_lossy())
            .unwrap_or_default();
        return Err(PublisherError::Invalid(format!(
            "Built-in signing supports MSIX-family packages (.msix, .appx, .msixbundle, .appxbundle); got '{name}'."
        )));
    }
    Ok(())
}

/// Validates signing options without performing I/O or contacting remote services.
pub(crate) fn validate_options(options: &SigningOptions) -> Result<()> {
    let _ = build_request(Path::new("package.msix"), options, false)?;
    Ok(())
}

/// Signs `path` atomically in-process using `psign-signing` and verifies signature validity.
pub(crate) fn sign_file(path: &Path, options: &SigningOptions) -> Result<SignReport> {
    if path.as_os_str().is_empty() {
        return Err(PublisherError::Invalid(
            "Target MSIX path must not be empty.".to_owned(),
        ));
    }
    reject_reparse_components(path)?;
    if !path.exists() || path.is_dir() {
        return Err(PublisherError::Invalid(format!(
            "Target MSIX file does not exist: {}",
            path.display()
        )));
    }
    let canonical = fs::canonicalize(path)?;
    validate_msix_extension(&canonical)?;

    let (request, normalized_digest, timestamped) = build_request(&canonical, options, true)?;
    portable_sign_file_verified(request).map_err(|error| {
        PublisherError::Invalid(format!(
            "Code signing failed: {}",
            sanitize_message(&format!("{error:#}"), options)
        ))
    })?;

    Ok(SignReport {
        msix_path: display_path(&canonical),
        signed: true,
        digest_algorithm: normalized_digest,
        timestamped,
        signing_backend: SIGNING_BACKEND_NAME.to_owned(),
    })
}

fn build_request(
    target_path: &Path,
    options: &SigningOptions,
    check_files: bool,
) -> Result<(PortableSignRequest, String, bool)> {
    validate_mode(options.mode.as_deref())?;

    let has_pfx = options.pfx.is_some();
    let has_cert_store = options.cert_sha1.is_some();
    let has_akv = options.azure_key_vault_url.is_some();
    let has_artifact_signing = options.artifact_signing_metadata.is_some()
        || options.artifact_signing_endpoint.is_some()
        || options.artifact_signing_region.is_some()
        || options.artifact_signing_account_name.is_some()
        || options.artifact_signing_profile_name.is_some();

    let provider_count =
        usize::from(has_pfx) + usize::from(has_cert_store) + usize::from(has_akv) + usize::from(has_artifact_signing);
    if provider_count > 1 {
        return Err(PublisherError::Invalid(
            "Multiple signing providers were specified. Choose exactly one of --pfx, --cert-sha1, --azure-key-vault-url, or --artifact-signing-*."
                .to_owned(),
        ));
    }

    if !has_pfx && options.password.is_some() {
        return Err(PublisherError::Invalid("--password requires --pfx.".to_owned()));
    }
    if !has_cert_store && (options.cert_store_dir.is_some() || options.machine_store || options.store_name.is_some()) {
        return Err(PublisherError::Invalid(
            "--cert-store-dir, --machine-store, and --store-name require --cert-sha1.".to_owned(),
        ));
    }
    if !has_akv
        && (options.azure_key_vault_certificate.is_some()
            || options.azure_key_vault_certificate_version.is_some()
            || options.azure_key_vault_client_id.is_some()
            || options.azure_key_vault_client_secret.is_some()
            || options.azure_key_vault_tenant_id.is_some()
            || options.azure_key_vault_accesstoken.is_some()
            || options.azure_key_vault_managed_identity
            || options.azure_key_vault_credential_type.is_some())
    {
        return Err(PublisherError::Invalid(
            "Azure Key Vault options require --azure-key-vault-url.".to_owned(),
        ));
    }
    if !has_akv && !has_artifact_signing && options.azure_authority.is_some() {
        return Err(PublisherError::Invalid(
            "--azure-authority requires --azure-key-vault-url or --artifact-signing-*.".to_owned(),
        ));
    }
    if !has_artifact_signing
        && (options.artifact_signing_signature_algorithm.is_some()
            || options.artifact_signing_api_version.is_some()
            || options.artifact_signing_correlation_id.is_some()
            || options.artifact_signing_access_token.is_some()
            || options.artifact_signing_managed_identity
            || options.artifact_signing_managed_identity_resource_id.is_some()
            || options.artifact_signing_credential_type.is_some()
            || options.artifact_signing_tenant_id.is_some()
            || options.artifact_signing_client_id.is_some()
            || options.artifact_signing_client_secret.is_some()
            || options.artifact_signing_federated_token_file.is_some()
            || options.artifact_signing_authority.is_some()
            || options.artifact_signing_endpoint_base_url.is_some())
    {
        return Err(PublisherError::Invalid(
            "Azure Artifact Signing options require --artifact-signing-metadata, --artifact-signing-endpoint, --artifact-signing-region, --artifact-signing-account-name, or --artifact-signing-profile-name."
                .to_owned(),
        ));
    }
    if options.timestamp_digest.is_some() && options.timestamp_url.is_none() {
        return Err(PublisherError::Invalid(
            "--timestamp-digest requires --timestamp-url.".to_owned(),
        ));
    }
    if provider_count == 0 {
        return Err(PublisherError::Invalid(
            "No signing provider configured. Specify --pfx, --cert-sha1, --azure-key-vault-url, or --artifact-signing-*."
                .to_owned(),
        ));
    }

    let (hash_algorithm, normalized_digest) = parse_digest_algorithm(options.digest.as_deref())?;
    let (timestamp_server, timestamp_hash_algorithm, timestamped) = match options.timestamp_url.as_deref() {
        Some(url) => {
            validate_http_url(url, "--timestamp-url")?;
            (
                Some(url.to_owned()),
                Some(parse_timestamp_digest_algorithm(options.timestamp_digest.as_deref())?),
                true,
            )
        }
        None => (None, None, false),
    };

    let mut chain_certificate_paths = Vec::with_capacity(options.additional_certs.len());
    for cert_path in &options.additional_certs {
        if cert_path.as_os_str().is_empty() {
            return Err(PublisherError::Invalid(
                "--additional-certs entry must not be empty.".to_owned(),
            ));
        }
        if check_files {
            reject_reparse_components(cert_path)?;
            if !cert_path.exists() || cert_path.is_dir() {
                return Err(PublisherError::Invalid(format!(
                    "Additional certificate file does not exist: {}",
                    cert_path.display()
                )));
            }
            chain_certificate_paths.push(fs::canonicalize(cert_path)?);
        } else {
            chain_certificate_paths.push(cert_path.clone());
        }
    }

    let mut request = PortableSignRequest {
        path: target_path.to_path_buf(),
        append_signature: false,
        skip_signed: false,
        output_path: None,
        hash_algorithm,
        certificate_path: None,
        private_key_path: None,
        certificate_der_base64: None,
        private_key_der_base64: None,
        pfx_path: None,
        pfx_password: None,
        chain_certificate_paths,
        chain_certificates_der_base64: Vec::new(),
        timestamp_server,
        timestamp_hash_algorithm,
        azure_key_vault_url: None,
        azure_key_vault_certificate: None,
        azure_key_vault_certificate_version: None,
        azure_key_vault_access_token: None,
        azure_key_vault_client_id: None,
        azure_key_vault_client_secret: None,
        azure_key_vault_tenant_id: None,
        azure_key_vault_managed_identity: None,
        azure_authority: None,
        artifact_signing_endpoint: None,
        artifact_signing_account_name: None,
        artifact_signing_profile_name: None,
        artifact_signing_access_token: None,
        artifact_signing_managed_identity: None,
        artifact_signing_managed_identity_resource_id: None,
        artifact_signing_credential_type: None,
        artifact_signing_tenant_id: None,
        artifact_signing_client_id: None,
        artifact_signing_client_secret: None,
        artifact_signing_federated_token_file: None,
        artifact_signing_exclude_credentials: Vec::new(),
        artifact_signing_correlation_id: None,
        cert_sha1: None,
        cert_store_dir: None,
        machine_store: false,
        store_name: None,
        artifact_signing_metadata: None,
        artifact_signing_region: None,
        artifact_signing_authority: None,
        artifact_signing_api_version: None,
        artifact_signing_signature_algorithm: None,
    };

    if has_pfx {
        configure_pfx(&mut request, options, check_files)?;
    } else if has_cert_store {
        configure_cert_store(&mut request, options, check_files)?;
    } else if has_akv {
        configure_azure_key_vault(&mut request, options)?;
    } else {
        configure_artifact_signing(&mut request, options, check_files)?;
    }

    Ok((request, normalized_digest, timestamped))
}

fn validate_mode(explicit_mode: Option<&str>) -> Result<()> {
    if let Some(value) = explicit_mode
        && value.trim().is_empty()
    {
        return Err(PublisherError::Invalid("--mode must not be empty.".to_owned()));
    }
    let env_mode = env::var("PSIGN_TOOL_MODE").ok();
    let raw = explicit_mode
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| env_mode.as_deref().map(str::trim).filter(|value| !value.is_empty()))
        .unwrap_or("auto");
    match raw.to_ascii_lowercase().as_str() {
        "auto" | "portable" => Ok(()),
        "windows" | "win32" => Err(PublisherError::Invalid(
            "Built-in signing uses psign's portable mode; Windows native signing requires running external `psign-tool --mode windows sign`."
                .to_owned(),
        )),
        other => Err(PublisherError::Invalid(format!(
            "Unsupported signing --mode '{other}'. Expected 'auto' or 'portable'."
        ))),
    }
}

fn configure_pfx(request: &mut PortableSignRequest, options: &SigningOptions, check_files: bool) -> Result<()> {
    let pfx = options
        .pfx
        .as_deref()
        .ok_or_else(|| PublisherError::Invalid("--pfx must not be empty.".to_owned()))?;
    if pfx.as_os_str().is_empty() {
        return Err(PublisherError::Invalid("--pfx must not be empty.".to_owned()));
    }
    if check_files {
        reject_reparse_components(pfx)?;
        if !pfx.exists() || pfx.is_dir() {
            return Err(PublisherError::Invalid(format!(
                "PFX file does not exist: {}",
                pfx.display()
            )));
        }
        request.pfx_path = Some(fs::canonicalize(pfx)?);
    } else {
        request.pfx_path = Some(pfx.to_path_buf());
    }
    request.pfx_password = options.password.clone();
    Ok(())
}

fn configure_cert_store(request: &mut PortableSignRequest, options: &SigningOptions, check_files: bool) -> Result<()> {
    let sha1 = options
        .cert_sha1
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| PublisherError::Invalid("--cert-sha1 must not be empty.".to_owned()))?;
    if let Some(store_name) = options.store_name.as_deref()
        && store_name.trim().is_empty()
    {
        return Err(PublisherError::Invalid("--store-name must not be empty.".to_owned()));
    }
    if let Some(dir) = options.cert_store_dir.as_deref() {
        if dir.as_os_str().is_empty() {
            return Err(PublisherError::Invalid(
                "--cert-store-dir must not be empty.".to_owned(),
            ));
        }
        if check_files {
            reject_reparse_components(dir)?;
        }
        request.cert_store_dir = Some(dir.to_path_buf());
    }
    request.cert_sha1 = Some(sha1.to_owned());
    request.machine_store = options.machine_store;
    request.store_name = options.store_name.clone();
    Ok(())
}

fn configure_azure_key_vault(request: &mut PortableSignRequest, options: &SigningOptions) -> Result<()> {
    let url = options
        .azure_key_vault_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| PublisherError::Invalid("--azure-key-vault-url must not be empty.".to_owned()))?;
    validate_http_url(url, "--azure-key-vault-url")?;
    let cert = options
        .azure_key_vault_certificate
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            PublisherError::Invalid("--azure-key-vault-certificate is required with --azure-key-vault-url.".to_owned())
        })?;

    request.azure_key_vault_url = Some(url.to_owned());
    request.azure_key_vault_certificate = Some(cert.to_owned());
    request.azure_key_vault_certificate_version = options.azure_key_vault_certificate_version.clone();
    request.azure_authority = options.azure_authority.clone();

    let cred_type = options
        .azure_key_vault_credential_type
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);

    match cred_type.as_deref() {
        None | Some("default") => {
            request.azure_key_vault_access_token = options.azure_key_vault_accesstoken.clone();
            request.azure_key_vault_managed_identity = options.azure_key_vault_managed_identity.then_some(true);
            request.azure_key_vault_client_id = options.azure_key_vault_client_id.clone();
            request.azure_key_vault_client_secret = options.azure_key_vault_client_secret.clone();
            request.azure_key_vault_tenant_id = options.azure_key_vault_tenant_id.clone();
        }
        Some("managed-identity") => {
            request.azure_key_vault_managed_identity = Some(true);
            request.azure_key_vault_client_id = options.azure_key_vault_client_id.clone();
        }
        Some("access-token") => {
            let token = options
                .azure_key_vault_accesstoken
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| {
                    PublisherError::Invalid(
                        "--azure-key-vault-accesstoken is required when --azure-key-vault-credential-type is access-token."
                            .to_owned(),
                    )
                })?;
            request.azure_key_vault_access_token = Some(token.to_owned());
        }
        Some("client-secret") => {
            let tenant = options
                .azure_key_vault_tenant_id
                .clone()
                .or_else(|| env::var("AZURE_TENANT_ID").ok())
                .filter(|value| !value.trim().is_empty());
            let client_id = options
                .azure_key_vault_client_id
                .clone()
                .or_else(|| env::var("AZURE_CLIENT_ID").ok())
                .filter(|value| !value.trim().is_empty());
            let secret = options
                .azure_key_vault_client_secret
                .clone()
                .or_else(|| env::var("AZURE_CLIENT_SECRET").ok())
                .filter(|value| !value.trim().is_empty());
            if tenant.is_none() || client_id.is_none() || secret.is_none() {
                return Err(PublisherError::Invalid(
                    "Azure Key Vault client-secret credential requires tenant ID, client ID, and client secret (flags or AZURE_TENANT_ID/AZURE_CLIENT_ID/AZURE_CLIENT_SECRET)."
                        .to_owned(),
                ));
            }
            request.azure_key_vault_tenant_id = tenant;
            request.azure_key_vault_client_id = client_id;
            request.azure_key_vault_client_secret = secret;
        }
        Some("workload-identity") => {
            // psign-signing uses AZURE_TENANT_ID + AZURE_CLIENT_ID + AZURE_FEDERATED_TOKEN_FILE fallback.
            request.azure_key_vault_tenant_id = options.azure_key_vault_tenant_id.clone();
            request.azure_key_vault_client_id = options.azure_key_vault_client_id.clone();
        }
        Some(other) => {
            return Err(PublisherError::Invalid(format!(
                "Unsupported --azure-key-vault-credential-type '{other}'."
            )));
        }
    }
    Ok(())
}

fn configure_artifact_signing(
    request: &mut PortableSignRequest,
    options: &SigningOptions,
    check_files: bool,
) -> Result<()> {
    if let (Some(az_auth), Some(as_auth)) = (
        options.azure_authority.as_deref(),
        options.artifact_signing_authority.as_deref(),
    ) && !az_auth.eq_ignore_ascii_case(as_auth)
    {
        return Err(PublisherError::Invalid(
            "Conflicting --azure-authority and --artifact-signing-authority values were specified.".to_owned(),
        ));
    }

    if let Some(metadata) = options.artifact_signing_metadata.as_deref() {
        if metadata.as_os_str().is_empty() {
            return Err(PublisherError::Invalid(
                "--artifact-signing-metadata must not be empty.".to_owned(),
            ));
        }
        if check_files {
            reject_reparse_components(metadata)?;
            if !metadata.exists() || metadata.is_dir() {
                return Err(PublisherError::Invalid(format!(
                    "Artifact Signing metadata file does not exist: {}",
                    metadata.display()
                )));
            }
            request.artifact_signing_metadata = Some(fs::canonicalize(metadata)?);
        } else {
            request.artifact_signing_metadata = Some(metadata.to_path_buf());
        }
    }

    if let Some(endpoint) = options.artifact_signing_endpoint.as_deref() {
        validate_http_url(endpoint, "--artifact-signing-endpoint")?;
        request.artifact_signing_endpoint = Some(endpoint.to_owned());
    } else if let Some(base_url) = options.artifact_signing_endpoint_base_url.as_deref() {
        validate_http_url(base_url, "--artifact-signing-endpoint-base-url")?;
        request.artifact_signing_endpoint = Some(base_url.to_owned());
    }

    request.artifact_signing_region = options.artifact_signing_region.clone();
    request.artifact_signing_account_name = options.artifact_signing_account_name.clone();
    request.artifact_signing_profile_name = options.artifact_signing_profile_name.clone();
    request.artifact_signing_signature_algorithm = options.artifact_signing_signature_algorithm.clone();
    request.artifact_signing_api_version = options.artifact_signing_api_version.clone();
    request.artifact_signing_correlation_id = options.artifact_signing_correlation_id.clone();
    request.artifact_signing_access_token = options.artifact_signing_access_token.clone();
    request.artifact_signing_managed_identity = options.artifact_signing_managed_identity.then_some(true);
    request.artifact_signing_managed_identity_resource_id =
        options.artifact_signing_managed_identity_resource_id.clone();
    request.artifact_signing_credential_type = options.artifact_signing_credential_type.clone();
    request.artifact_signing_tenant_id = options.artifact_signing_tenant_id.clone();
    request.artifact_signing_client_id = options.artifact_signing_client_id.clone();
    request.artifact_signing_client_secret = options.artifact_signing_client_secret.clone();
    request.artifact_signing_federated_token_file = options
        .artifact_signing_federated_token_file
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned());
    request.artifact_signing_authority = options.artifact_signing_authority.clone();
    request.azure_authority = options.azure_authority.clone();
    Ok(())
}

fn parse_digest_algorithm(value: Option<&str>) -> Result<(PortableDigestAlgorithm, String)> {
    let raw = value.map(str::trim).filter(|v| !v.is_empty()).unwrap_or("sha256");
    match raw.to_ascii_lowercase().as_str() {
        "sha256" | "sha-256" => Ok((PortableDigestAlgorithm::Sha256, "sha256".to_owned())),
        "sha384" | "sha-384" => Ok((PortableDigestAlgorithm::Sha384, "sha384".to_owned())),
        "sha512" | "sha-512" => Ok((PortableDigestAlgorithm::Sha512, "sha512".to_owned())),
        other => Err(PublisherError::Invalid(format!(
            "Unsupported digest algorithm '{other}'. Portable signing supports sha256, sha384, or sha512."
        ))),
    }
}

fn parse_timestamp_digest_algorithm(value: Option<&str>) -> Result<PortableTimestampDigestAlgorithm> {
    let raw = value.map(str::trim).filter(|v| !v.is_empty()).unwrap_or("sha256");
    match raw.to_ascii_lowercase().as_str() {
        "sha1" | "sha-1" => Ok(PortableTimestampDigestAlgorithm::Sha1),
        "sha256" | "sha-256" => Ok(PortableTimestampDigestAlgorithm::Sha256),
        "sha384" | "sha-384" => Ok(PortableTimestampDigestAlgorithm::Sha384),
        "sha512" | "sha-512" => Ok(PortableTimestampDigestAlgorithm::Sha512),
        other => Err(PublisherError::Invalid(format!(
            "Unsupported timestamp digest algorithm '{other}'. Supported values: sha1, sha256, sha384, sha512."
        ))),
    }
}

fn validate_http_url(url: &str, option_name: &str) -> Result<()> {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.is_empty()
        || trimmed.chars().any(char::is_whitespace)
        || !(lower.starts_with("http://") || lower.starts_with("https://"))
    {
        return Err(PublisherError::Invalid(format!(
            "{option_name} must be an absolute HTTP or HTTPS URL without whitespace."
        )));
    }
    Ok(())
}

fn sanitize_message(message: &str, options: &SigningOptions) -> String {
    let mut sanitized = message.to_owned();
    for secret in [
        options.password.as_deref(),
        options.azure_key_vault_client_secret.as_deref(),
        options.azure_key_vault_accesstoken.as_deref(),
        options.artifact_signing_client_secret.as_deref(),
        options.artifact_signing_access_token.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if !secret.is_empty() {
            sanitized = sanitized.replace(secret, "<redacted>");
        }
    }
    sanitized
}

/// Returns a sibling temporary path preserving the target MSIX extension so portable signing
/// infers the MSIX format from the filename.
pub(crate) fn sibling_temp_msix_path(parent: &Path, target: &Path, suffix: &str) -> PathBuf {
    let extension = target
        .extension()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("msix");
    parent.join(format!(".pinget-pkg-{suffix}.{extension}"))
}
