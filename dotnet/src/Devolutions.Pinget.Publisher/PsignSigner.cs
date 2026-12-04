using System.Security.Cryptography;
using Devolutions.Psign.Core;
using Devolutions.Psign.Signing.ArtifactSigning;
using Devolutions.Psign.Signing.CertStore;
using Devolutions.Psign.Signing.Portable;

namespace Pinget.Publisher;

/// <summary>Signs MSIX-family packages in-process using Devolutions.Psign.Signing 0.10.0.</summary>
internal static class PsignSigner
{
    public const string BackendName = "Devolutions.Psign.Signing 0.10.0";

    private static readonly string[] AllowedMsixExtensions = [".msix", ".appx", ".msixbundle", ".appxbundle"];

    public static void ValidateMsixExtension(string path)
    {
        var extension = Path.GetExtension(path);
        if (!AllowedMsixExtensions.Any(allowed => string.Equals(extension, allowed, StringComparison.OrdinalIgnoreCase)))
            throw new PublisherException(
                $"Built-in signing supports MSIX-family packages (.msix, .appx, .msixbundle, .appxbundle); got '{Path.GetFileName(path)}'.");
    }

    public static void ValidateOptions(PublisherSigningOptions options)
    {
        ArgumentNullException.ThrowIfNull(options);
        _ = BuildRequestMetadata(options, resolveProviders: false);
    }

    public static PublisherSignResult SignFile(string path, PublisherSigningOptions options)
    {
        ArgumentNullException.ThrowIfNull(options);
        if (string.IsNullOrWhiteSpace(path))
            throw new PublisherException("Target MSIX path must not be empty.");

        var fullPath = Path.TrimEndingDirectorySeparator(Path.GetFullPath(path));
        var parentDir = Path.GetDirectoryName(fullPath)
            ?? throw new PublisherException("Target MSIX path must not be a filesystem root.");
        PublisherWorkspace.EnsureSafeExistingPath(fullPath);
        if (Directory.Exists(fullPath) || !File.Exists(fullPath))
            throw new PublisherException($"Target MSIX file does not exist: {fullPath}");
        ValidateMsixExtension(fullPath);

        var (request, normalizedDigest, timestamped) = BuildRequestMetadata(options, resolveProviders: true);
        var extension = Path.GetExtension(fullPath);
        var tempPath = Path.Combine(parentDir, $".pinget-sign-{Guid.NewGuid():N}{extension}");
        request.Path = fullPath;
        request.OutputPath = tempPath;

        try
        {
            var response = PortableCore.PortableSign(request);
            if (response.Signature is null || response.Signature.Status != PortableSignatureStatus.Valid)
            {
                var status = response.Signature?.Status.ToString() ?? "Unknown";
                var statusMessage = response.Signature?.StatusMessage;
                var diagnostics = response.Signature?.Diagnostics;
                var detail = string.IsNullOrWhiteSpace(statusMessage) ? status : $"{status}: {statusMessage}";
                if (diagnostics is { Count: > 0 })
                    detail += $" ({string.Join("; ", diagnostics)})";
                throw new PublisherException($"Code signing produced an invalid signature ({SanitizeMessage(detail, options)}).");
            }

            MoveFileWithRetry(tempPath, fullPath);
            return new PublisherSignResult(fullPath, true, normalizedDigest, timestamped, BackendName);
        }
        catch (PublisherException)
        {
            throw;
        }
        catch (Exception ex) when (ex is PsignException or CryptographicException or IOException or UnauthorizedAccessException or HttpRequestException)
        {
            throw new PublisherException($"Code signing failed: {SanitizeMessage(ex.Message, options)}");
        }
        finally
        {
            if (File.Exists(tempPath))
            {
                try { File.Delete(tempPath); }
                catch (Exception ex) when (ex is IOException or UnauthorizedAccessException) { }
            }
        }
    }

    private static void MoveFileWithRetry(string sourcePath, string destinationPath)
    {
        for (var attempt = 0; ; attempt++)
        {
            try
            {
                File.Move(sourcePath, destinationPath, overwrite: true);
                return;
            }
            catch (Exception ex) when (attempt < 5 && ex is IOException or UnauthorizedAccessException)
            {
                Thread.Sleep(50 * (attempt + 1));
            }
        }
    }

    private static (PortableSignRequest Request, string NormalizedDigest, bool Timestamped) BuildRequestMetadata(
        PublisherSigningOptions options,
        bool resolveProviders)
    {
        ValidateMode(options.Mode);

        var hasPfx = options.PfxPath is not null;
        var hasCertStore = options.CertSha1 is not null;
        var hasAkv = options.AzureKeyVaultUrl is not null;
        var hasArtifactSigning = options.ArtifactSigningMetadata is not null
            || options.ArtifactSigningEndpoint is not null
            || options.ArtifactSigningRegion is not null
            || options.ArtifactSigningAccountName is not null
            || options.ArtifactSigningProfileName is not null;

        var providerCount = (hasPfx ? 1 : 0) + (hasCertStore ? 1 : 0) + (hasAkv ? 1 : 0) + (hasArtifactSigning ? 1 : 0);
        if (providerCount > 1)
            throw new PublisherException(
                "Multiple signing providers were specified. Choose exactly one of --pfx, --cert-sha1, --azure-key-vault-url, or --artifact-signing-*.");

        // Reject orphan options before reporting missing provider so users get actionable errors.
        if (!hasPfx && options.Password is not null)
            throw new PublisherException("--password requires --pfx.");

        if (!hasCertStore && (options.CertStoreDir is not null || options.MachineStore || options.StoreName is not null))
            throw new PublisherException("--cert-store-dir, --machine-store, and --store-name require --cert-sha1.");

        if (!hasAkv && (options.AzureKeyVaultCertificate is not null
                || options.AzureKeyVaultCertificateVersion is not null
                || options.AzureKeyVaultClientId is not null
                || options.AzureKeyVaultClientSecret is not null
                || options.AzureKeyVaultTenantId is not null
                || options.AzureKeyVaultAccessToken is not null
                || options.AzureKeyVaultManagedIdentity
                || options.AzureKeyVaultCredentialType is not null))
            throw new PublisherException("Azure Key Vault options require --azure-key-vault-url.");

        if (!hasAkv && !hasArtifactSigning && options.AzureAuthority is not null)
            throw new PublisherException("--azure-authority requires --azure-key-vault-url or --artifact-signing-*.");

        if (!hasArtifactSigning && (options.ArtifactSigningSignatureAlgorithm is not null
                || options.ArtifactSigningApiVersion is not null
                || options.ArtifactSigningCorrelationId is not null
                || options.ArtifactSigningAccessToken is not null
                || options.ArtifactSigningManagedIdentity
                || options.ArtifactSigningManagedIdentityResourceId is not null
                || options.ArtifactSigningCredentialType is not null
                || options.ArtifactSigningTenantId is not null
                || options.ArtifactSigningClientId is not null
                || options.ArtifactSigningClientSecret is not null
                || options.ArtifactSigningFederatedTokenFile is not null
                || options.ArtifactSigningAuthority is not null
                || options.ArtifactSigningEndpointBaseUrl is not null))
            throw new PublisherException(
                "Azure Artifact Signing options require --artifact-signing-metadata, --artifact-signing-endpoint, --artifact-signing-region, --artifact-signing-account-name, or --artifact-signing-profile-name.");

        if (options.TimestampDigestAlgorithm is not null && options.TimestampUrl is null)
            throw new PublisherException("--timestamp-digest requires --timestamp-url.");

        if (providerCount == 0)
            throw new PublisherException(
                "No signing provider configured. Specify --pfx, --cert-sha1, --azure-key-vault-url, or --artifact-signing-*.");

        var (digestAlgorithm, normalizedDigest) = ParseDigestAlgorithm(options.DigestAlgorithm);
        var request = new PortableSignRequest
        {
            HashAlgorithm = digestAlgorithm,
        };

        var timestamped = false;
        if (options.TimestampUrl is not null)
        {
            ValidateHttpUrl(options.TimestampUrl, "--timestamp-url");
            request.TimestampServer = options.TimestampUrl;
            request.TimestampHashAlgorithm = ParseTimestampDigestAlgorithm(options.TimestampDigestAlgorithm);
            timestamped = true;
        }

        if (options.AdditionalCertificates is { Count: > 0 })
        {
            foreach (var certPath in options.AdditionalCertificates)
            {
                if (string.IsNullOrWhiteSpace(certPath))
                    throw new PublisherException("--additional-certs entry must not be empty.");
                var fullCertPath = Path.TrimEndingDirectorySeparator(Path.GetFullPath(certPath));
                if (resolveProviders)
                {
                    PublisherWorkspace.EnsureSafeExistingPath(fullCertPath);
                    if (Directory.Exists(fullCertPath) || !File.Exists(fullCertPath))
                        throw new PublisherException($"Additional certificate file does not exist: {fullCertPath}");
                }
                request.ChainCertificatePaths.Add(fullCertPath);
            }
        }

        if (hasPfx)
            ConfigurePfx(request, options, resolveProviders);
        else if (hasCertStore)
            ConfigureCertStore(request, options, resolveProviders);
        else if (hasAkv)
            ConfigureAzureKeyVault(request, options);
        else
            ConfigureArtifactSigning(request, options, resolveProviders);

        return (request, normalizedDigest, timestamped);
    }

    private static void ValidateMode(string? explicitMode)
    {
        if (explicitMode is not null && string.IsNullOrWhiteSpace(explicitMode))
            throw new PublisherException("--mode must not be empty.");

        var rawMode = explicitMode?.Trim();
        if (string.IsNullOrEmpty(rawMode))
            rawMode = Environment.GetEnvironmentVariable("PSIGN_TOOL_MODE")?.Trim();
        if (string.IsNullOrEmpty(rawMode))
            rawMode = "auto";

        switch (rawMode.ToLowerInvariant())
        {
            case "auto":
            case "portable":
                return;
            case "windows":
            case "win32":
                throw new PublisherException(
                    "Built-in code signing uses portable mode only; Windows native signing requires external 'psign-tool --mode windows sign'.");
            default:
                throw new PublisherException(
                    $"Unsupported signing mode '{rawMode}'. Expected 'auto' or 'portable' (use external psign-tool for 'windows').");
        }
    }

    private static (PortableDigestAlgorithm Algorithm, string Normalized) ParseDigestAlgorithm(string? value)
    {
        if (value is null)
            return (PortableDigestAlgorithm.Sha256, "sha256");
        if (string.IsNullOrWhiteSpace(value))
            throw new PublisherException("--digest must not be empty.");

        return value.Trim().ToLowerInvariant() switch
        {
            "sha256" => (PortableDigestAlgorithm.Sha256, "sha256"),
            "sha384" => (PortableDigestAlgorithm.Sha384, "sha384"),
            "sha512" => (PortableDigestAlgorithm.Sha512, "sha512"),
            _ => throw new PublisherException($"Unsupported digest algorithm '{value}'. Expected sha256, sha384, or sha512."),
        };
    }

    private static PortableTimestampDigestAlgorithm ParseTimestampDigestAlgorithm(string? value)
    {
        if (value is null)
            return PortableTimestampDigestAlgorithm.Sha256;
        if (string.IsNullOrWhiteSpace(value))
            throw new PublisherException("--timestamp-digest must not be empty.");

        return value.Trim().ToLowerInvariant() switch
        {
            "sha1" => PortableTimestampDigestAlgorithm.Sha1,
            "sha256" => PortableTimestampDigestAlgorithm.Sha256,
            "sha384" => PortableTimestampDigestAlgorithm.Sha384,
            "sha512" => PortableTimestampDigestAlgorithm.Sha512,
            _ => throw new PublisherException(
                $"Unsupported timestamp digest algorithm '{value}'. Expected sha1, sha256, sha384, or sha512."),
        };
    }

    private static void ConfigurePfx(PortableSignRequest request, PublisherSigningOptions options, bool resolveProviders)
    {
        if (string.IsNullOrWhiteSpace(options.PfxPath))
            throw new PublisherException("--pfx must not be empty.");
        var pfxFullPath = Path.TrimEndingDirectorySeparator(Path.GetFullPath(options.PfxPath));
        if (resolveProviders)
        {
            PublisherWorkspace.EnsureSafeExistingPath(pfxFullPath);
            if (Directory.Exists(pfxFullPath) || !File.Exists(pfxFullPath))
                throw new PublisherException($"PFX certificate file does not exist: {pfxFullPath}");
        }
        request.PfxPath = pfxFullPath;
        request.PfxPassword = options.Password;
    }

    private static void ConfigureCertStore(PortableSignRequest request, PublisherSigningOptions options, bool resolveProviders)
    {
        if (string.IsNullOrWhiteSpace(options.CertSha1))
            throw new PublisherException("--cert-sha1 must not be empty.");
        if (options.CertStoreDir is not null && string.IsNullOrWhiteSpace(options.CertStoreDir))
            throw new PublisherException("--cert-store-dir must not be empty.");
        if (options.StoreName is not null && string.IsNullOrWhiteSpace(options.StoreName))
            throw new PublisherException("--store-name must not be empty.");

        string? storeDir = null;
        if (options.CertStoreDir is not null)
        {
            storeDir = Path.TrimEndingDirectorySeparator(Path.GetFullPath(options.CertStoreDir));
            if (resolveProviders)
                PublisherWorkspace.EnsureSafeExistingPath(storeDir);
        }

        var storeName = options.StoreName ?? "MY";
        if (!resolveProviders)
            return;

        try
        {
            var identity = new PortableCertStore().ResolveSigningIdentity(
                storeDir,
                options.MachineStore,
                storeName,
                options.CertSha1.Trim());
            request.CertificatePath = identity.CertPath;
            request.PrivateKeyPath = identity.KeyPath;
        }
        catch (Exception ex) when (ex is PsignException or IOException or UnauthorizedAccessException or CryptographicException)
        {
            throw new PublisherException($"Failed to resolve certificate from portable certificate store: {ex.Message}", ex);
        }
    }

    private static void ConfigureAzureKeyVault(PortableSignRequest request, PublisherSigningOptions options)
    {
        ValidateHttpUrl(options.AzureKeyVaultUrl!, "--azure-key-vault-url");
        if (string.IsNullOrWhiteSpace(options.AzureKeyVaultCertificate))
            throw new PublisherException("--azure-key-vault-certificate is required when --azure-key-vault-url is set.");
        if (options.AzureKeyVaultCertificateVersion is not null && string.IsNullOrWhiteSpace(options.AzureKeyVaultCertificateVersion))
            throw new PublisherException("--azure-key-vault-certificate-version must not be empty.");
        if (options.AzureAuthority is not null)
            ValidateHttpUrl(options.AzureAuthority, "--azure-authority");

        request.AzureKeyVaultUrl = options.AzureKeyVaultUrl;
        request.AzureKeyVaultCertificate = options.AzureKeyVaultCertificate;
        request.AzureKeyVaultCertificateVersion = options.AzureKeyVaultCertificateVersion;
        request.AzureAuthority = options.AzureAuthority;

        var credentialType = options.AzureKeyVaultCredentialType?.Trim().ToLowerInvariant();
        if (options.AzureKeyVaultCredentialType is not null && string.IsNullOrEmpty(credentialType))
            throw new PublisherException("--azure-key-vault-credential-type must not be empty.");

        switch (credentialType)
        {
            case "workload-identity":
                if (options.AzureKeyVaultManagedIdentity || options.AzureKeyVaultAccessToken is not null || options.AzureKeyVaultClientSecret is not null)
                    throw new PublisherException(
                        "--azure-key-vault-credential-type workload-identity cannot be combined with managed-identity, access-token, or client-secret options.");
                request.AzureKeyVaultTenantId = NonEmpty(options.AzureKeyVaultTenantId) ?? NonEmptyEnv("AZURE_TENANT_ID");
                request.AzureKeyVaultClientId = NonEmpty(options.AzureKeyVaultClientId) ?? NonEmptyEnv("AZURE_CLIENT_ID");
                break;

            case "managed-identity":
                if (options.AzureKeyVaultAccessToken is not null || options.AzureKeyVaultClientSecret is not null)
                    throw new PublisherException(
                        "--azure-key-vault-credential-type managed-identity cannot be combined with --azure-key-vault-accesstoken or --azure-key-vault-client-secret.");
                request.AzureKeyVaultManagedIdentity = true;
                request.AzureKeyVaultClientId = options.AzureKeyVaultClientId;
                request.AzureKeyVaultTenantId = options.AzureKeyVaultTenantId;
                break;

            case "access-token":
                if (string.IsNullOrWhiteSpace(options.AzureKeyVaultAccessToken))
                    throw new PublisherException(
                        "--azure-key-vault-credential-type access-token requires --azure-key-vault-accesstoken.");
                if (options.AzureKeyVaultManagedIdentity)
                    throw new PublisherException(
                        "--azure-key-vault-credential-type access-token cannot be combined with --azure-key-vault-managed-identity.");
                request.AzureKeyVaultAccessToken = options.AzureKeyVaultAccessToken;
                break;

            case "client-secret":
                if (options.AzureKeyVaultManagedIdentity || options.AzureKeyVaultAccessToken is not null)
                    throw new PublisherException(
                        "--azure-key-vault-credential-type client-secret cannot be combined with managed-identity or access-token options.");
                request.AzureKeyVaultTenantId = NonEmpty(options.AzureKeyVaultTenantId) ?? NonEmptyEnv("AZURE_TENANT_ID");
                request.AzureKeyVaultClientId = NonEmpty(options.AzureKeyVaultClientId) ?? NonEmptyEnv("AZURE_CLIENT_ID");
                request.AzureKeyVaultClientSecret = NonEmpty(options.AzureKeyVaultClientSecret) ?? NonEmptyEnv("AZURE_CLIENT_SECRET");
                if (request.AzureKeyVaultTenantId is null
                    || request.AzureKeyVaultClientId is null
                    || request.AzureKeyVaultClientSecret is null)
                    throw new PublisherException(
                        "Azure Key Vault client-secret authentication requires tenant ID, client ID, and client secret (via flags or AZURE_TENANT_ID / AZURE_CLIENT_ID / AZURE_CLIENT_SECRET).");
                break;

            case null:
            case "default":
                if (options.AzureKeyVaultAccessToken is not null)
                {
                    if (string.IsNullOrWhiteSpace(options.AzureKeyVaultAccessToken))
                        throw new PublisherException("--azure-key-vault-accesstoken must not be empty.");
                    if (options.AzureKeyVaultManagedIdentity)
                        throw new PublisherException(
                            "Do not combine --azure-key-vault-accesstoken with --azure-key-vault-managed-identity.");
                    request.AzureKeyVaultAccessToken = options.AzureKeyVaultAccessToken;
                }
                else if (options.AzureKeyVaultManagedIdentity)
                {
                    request.AzureKeyVaultManagedIdentity = true;
                    request.AzureKeyVaultClientId = options.AzureKeyVaultClientId;
                    request.AzureKeyVaultTenantId = options.AzureKeyVaultTenantId;
                }
                else
                {
                    request.AzureKeyVaultTenantId = NonEmpty(options.AzureKeyVaultTenantId) ?? NonEmptyEnv("AZURE_TENANT_ID");
                    request.AzureKeyVaultClientId = NonEmpty(options.AzureKeyVaultClientId) ?? NonEmptyEnv("AZURE_CLIENT_ID");
                    request.AzureKeyVaultClientSecret = NonEmpty(options.AzureKeyVaultClientSecret) ?? NonEmptyEnv("AZURE_CLIENT_SECRET");
                }
                break;

            default:
                throw new PublisherException(
                    $"Unsupported --azure-key-vault-credential-type '{options.AzureKeyVaultCredentialType}'. Expected default, managed-identity, access-token, client-secret, or workload-identity.");
        }
    }

    private static void ConfigureArtifactSigning(
        PortableSignRequest request,
        PublisherSigningOptions options,
        bool resolveProviders)
    {
        if (options.AzureAuthority is not null && options.ArtifactSigningAuthority is not null)
            throw new PublisherException("Do not combine --azure-authority with --artifact-signing-authority.");

        var authority = options.ArtifactSigningAuthority ?? options.AzureAuthority;
        if (authority is not null)
            ValidateHttpUrl(authority, options.ArtifactSigningAuthority is not null ? "--artifact-signing-authority" : "--azure-authority");

        if (options.ArtifactSigningSignatureAlgorithm is not null && string.IsNullOrWhiteSpace(options.ArtifactSigningSignatureAlgorithm))
            throw new PublisherException("--artifact-signing-signature-algorithm must not be empty.");

        if (options.ArtifactSigningApiVersion is not null && string.IsNullOrWhiteSpace(options.ArtifactSigningApiVersion))
            throw new PublisherException("--artifact-signing-api-version must not be empty.");

        if (options.ArtifactSigningEndpointBaseUrl is not null)
            ValidateHttpUrl(options.ArtifactSigningEndpointBaseUrl, "--artifact-signing-endpoint-base-url");

        ArtifactSigningMetadata? metadata = null;
        if (options.ArtifactSigningMetadata is not null)
        {
            if (string.IsNullOrWhiteSpace(options.ArtifactSigningMetadata))
                throw new PublisherException("--artifact-signing-metadata must not be empty.");
            var metadataPath = Path.TrimEndingDirectorySeparator(Path.GetFullPath(options.ArtifactSigningMetadata));
            if (resolveProviders)
            {
                PublisherWorkspace.EnsureSafeExistingPath(metadataPath);
                if (Directory.Exists(metadataPath) || !File.Exists(metadataPath))
                    throw new PublisherException($"Artifact Signing metadata file does not exist: {metadataPath}");
                try
                {
                    metadata = ArtifactSigningMetadata.Load(metadataPath);
                }
                catch (Exception ex) when (ex is PsignException or IOException or UnauthorizedAccessException)
                {
                    throw new PublisherException($"Failed to load Artifact Signing metadata '{metadataPath}': {ex.Message}", ex);
                }
            }
        }

        var endpoint = NonEmpty(options.ArtifactSigningEndpoint) ?? NonEmpty(metadata?.Endpoint);
        if (endpoint is null && options.ArtifactSigningRegion is not null)
        {
            var region = options.ArtifactSigningRegion.Trim();
            if (string.IsNullOrEmpty(region) || !region.All(c => char.IsAsciiLetterOrDigit(c) || c == '-'))
                throw new PublisherException($"Invalid --artifact-signing-region '{options.ArtifactSigningRegion}'.");
            if (options.ArtifactSigningEndpointBaseUrl is not null)
            {
                var baseUrl = options.ArtifactSigningEndpointBaseUrl.TrimEnd('/');
                endpoint = baseUrl.Contains("{region}", StringComparison.Ordinal)
                    ? baseUrl.Replace("{region}", region, StringComparison.Ordinal)
                    : baseUrl;
            }
            else
            {
                endpoint = $"https://{region}.codesigning.azure.net";
            }
        }

        var accountName = NonEmpty(options.ArtifactSigningAccountName) ?? NonEmpty(metadata?.CodeSigningAccountName);
        var profileName = NonEmpty(options.ArtifactSigningProfileName) ?? NonEmpty(metadata?.CertificateProfileName);
        var correlationId = NonEmpty(options.ArtifactSigningCorrelationId) ?? NonEmpty(metadata?.CorrelationId);

        if (resolveProviders || options.ArtifactSigningMetadata is null)
        {
            if (endpoint is null)
                throw new PublisherException(
                    "Azure Artifact Signing requires --artifact-signing-endpoint, --artifact-signing-region, or --artifact-signing-metadata.");
            ValidateHttpUrl(endpoint, "--artifact-signing-endpoint");
            if (accountName is null)
                throw new PublisherException(
                    "Azure Artifact Signing requires --artifact-signing-account-name or --artifact-signing-metadata.");
            if (profileName is null)
                throw new PublisherException(
                    "Azure Artifact Signing requires --artifact-signing-profile-name or --artifact-signing-metadata.");
        }
        else if (endpoint is not null)
        {
            ValidateHttpUrl(endpoint, "--artifact-signing-endpoint");
        }

        request.ArtifactSigningEndpoint = endpoint;
        request.ArtifactSigningAccountName = accountName;
        request.ArtifactSigningProfileName = profileName;
        request.ArtifactSigningCorrelationId = correlationId;
        request.ArtifactSigningAccessToken = options.ArtifactSigningAccessToken;
        if (options.ArtifactSigningManagedIdentity)
            request.ArtifactSigningManagedIdentity = true;
        request.ArtifactSigningManagedIdentityResourceId = options.ArtifactSigningManagedIdentityResourceId;
        request.ArtifactSigningCredentialType = options.ArtifactSigningCredentialType;
        request.ArtifactSigningTenantId = options.ArtifactSigningTenantId;
        request.ArtifactSigningClientId = options.ArtifactSigningClientId;
        request.ArtifactSigningClientSecret = options.ArtifactSigningClientSecret;
        request.ArtifactSigningFederatedTokenFile = options.ArtifactSigningFederatedTokenFile;
        request.ArtifactSigningAuthority = options.ArtifactSigningAuthority;
        request.ArtifactSigningApiVersion = options.ArtifactSigningApiVersion;
        request.ArtifactSigningSignatureAlgorithm = options.ArtifactSigningSignatureAlgorithm;
        request.AzureAuthority = options.AzureAuthority;

        if (metadata?.ExcludeCredentials is { Count: > 0 })
            request.ArtifactSigningExcludeCredentials.AddRange(metadata.ExcludeCredentials);
    }

    private static void ValidateHttpUrl(string value, string flagName)
    {
        if (string.IsNullOrWhiteSpace(value) || value.Any(char.IsWhiteSpace)
            || !Uri.TryCreate(value, UriKind.Absolute, out var uri)
            || uri.Scheme is not ("http" or "https"))
            throw new PublisherException($"{flagName} must be a valid http or https URL without whitespace.");
    }

    private static string? NonEmpty(string? value) =>
        string.IsNullOrWhiteSpace(value) ? null : value.Trim();

    private static string? NonEmptyEnv(string name) =>
        NonEmpty(Environment.GetEnvironmentVariable(name));

    private static string SanitizeMessage(string message, PublisherSigningOptions options)
    {
        var sanitized = message;
        foreach (var secret in new[]
                 {
                     options.Password,
                     options.AzureKeyVaultClientSecret,
                     options.AzureKeyVaultAccessToken,
                     options.ArtifactSigningClientSecret,
                     options.ArtifactSigningAccessToken,
                 })
        {
            if (!string.IsNullOrEmpty(secret) && sanitized.Contains(secret, StringComparison.Ordinal))
                sanitized = sanitized.Replace(secret, "[REDACTED]", StringComparison.Ordinal);
        }
        return sanitized;
    }
}
