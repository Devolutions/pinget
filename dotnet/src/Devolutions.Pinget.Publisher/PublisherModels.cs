namespace Pinget.Publisher;

public sealed record PublisherBuildOptions(string InputDirectory, string StateDirectory);

public sealed record PublisherBuildResult(
    string BuildId,
    string SnapshotDirectory,
    int ManifestCount,
    int PackageCount,
    int ChangedFiles,
    int RemovedFiles);

public sealed record PublisherDiffResult(
    string? LastBuildId,
    bool Published,
    IReadOnlyList<string> Added,
    IReadOnlyList<string> Changed,
    IReadOnlyList<string> Removed);

public sealed record PublisherStatusResult(
    string? LastBuildId,
    string? LastPublishedBuildId,
    int BuildCount,
    string? LastBuildTimestamp);

public sealed record PublisherDoctorResult(
    string OperatingSystem,
    string? PsignToolPath,
    bool NativeMsZipAvailable)
{
    /// <summary>Signature verification is bundled; no external psign-tool installation is needed.</summary>
    public bool SignedPublishAvailable => true;

    public string SignatureVerificationBackend => "Devolutions.Psign.Core 0.10.0";

    public string CodeSigningBackend => "Devolutions.Psign.Signing 0.10.0";

    public bool BuiltInSigningAvailable => true;
}

public sealed record PublisherSigningOptions(
    string? Mode = null,
    string? PfxPath = null,
    string? Password = null,
    string? CertSha1 = null,
    string? CertStoreDir = null,
    bool MachineStore = false,
    string? StoreName = null,
    string? DigestAlgorithm = null,
    string? TimestampUrl = null,
    string? TimestampDigestAlgorithm = null,
    IReadOnlyList<string>? AdditionalCertificates = null,
    string? AzureKeyVaultUrl = null,
    string? AzureKeyVaultCertificate = null,
    string? AzureKeyVaultCertificateVersion = null,
    string? AzureKeyVaultClientId = null,
    string? AzureKeyVaultClientSecret = null,
    string? AzureKeyVaultTenantId = null,
    string? AzureKeyVaultAccessToken = null,
    bool AzureKeyVaultManagedIdentity = false,
    string? AzureKeyVaultCredentialType = null,
    string? AzureAuthority = null,
    string? ArtifactSigningMetadata = null,
    string? ArtifactSigningRegion = null,
    string? ArtifactSigningEndpoint = null,
    string? ArtifactSigningAccountName = null,
    string? ArtifactSigningProfileName = null,
    string? ArtifactSigningSignatureAlgorithm = null,
    string? ArtifactSigningApiVersion = null,
    string? ArtifactSigningCorrelationId = null,
    string? ArtifactSigningAccessToken = null,
    bool ArtifactSigningManagedIdentity = false,
    string? ArtifactSigningManagedIdentityResourceId = null,
    string? ArtifactSigningCredentialType = null,
    string? ArtifactSigningTenantId = null,
    string? ArtifactSigningClientId = null,
    string? ArtifactSigningClientSecret = null,
    string? ArtifactSigningFederatedTokenFile = null,
    string? ArtifactSigningAuthority = null,
    string? ArtifactSigningEndpointBaseUrl = null)
{
    public bool HasAnySigningConfiguration() =>
        Mode is not null
        || PfxPath is not null
        || Password is not null
        || CertSha1 is not null
        || CertStoreDir is not null
        || MachineStore
        || StoreName is not null
        || DigestAlgorithm is not null
        || TimestampUrl is not null
        || TimestampDigestAlgorithm is not null
        || AdditionalCertificates is { Count: > 0 }
        || AzureKeyVaultUrl is not null
        || AzureKeyVaultCertificate is not null
        || AzureKeyVaultCertificateVersion is not null
        || AzureKeyVaultClientId is not null
        || AzureKeyVaultClientSecret is not null
        || AzureKeyVaultTenantId is not null
        || AzureKeyVaultAccessToken is not null
        || AzureKeyVaultManagedIdentity
        || AzureKeyVaultCredentialType is not null
        || AzureAuthority is not null
        || ArtifactSigningMetadata is not null
        || ArtifactSigningRegion is not null
        || ArtifactSigningEndpoint is not null
        || ArtifactSigningAccountName is not null
        || ArtifactSigningProfileName is not null
        || ArtifactSigningSignatureAlgorithm is not null
        || ArtifactSigningApiVersion is not null
        || ArtifactSigningCorrelationId is not null
        || ArtifactSigningAccessToken is not null
        || ArtifactSigningManagedIdentity
        || ArtifactSigningManagedIdentityResourceId is not null
        || ArtifactSigningCredentialType is not null
        || ArtifactSigningTenantId is not null
        || ArtifactSigningClientId is not null
        || ArtifactSigningClientSecret is not null
        || ArtifactSigningFederatedTokenFile is not null
        || ArtifactSigningAuthority is not null
        || ArtifactSigningEndpointBaseUrl is not null;
}

public sealed record PublisherSignResult(
    string MsixPath,
    bool Signed,
    string DigestAlgorithm,
    bool Timestamped,
    string SigningBackend);

public sealed record PublisherPackageOptions(
    string StateDirectory,
    string MsixPath,
    string PackageName,
    string Publisher,
    string PackageVersion,
    string? BuildId = null,
    string? DestinationDirectory = null,
    PublisherSigningOptions? Signing = null);

public sealed record PublisherPackageResult(
    string BuildId,
    string MsixPath,
    string PackageName,
    string Publisher,
    string PackageVersion,
    string IndexHash,
    string PackageHash);

/// <param name="PsignToolPath">Obsolete compatibility parameter; ignored. Signature verification is bundled.</param>
public sealed record PublisherPublishOptions(
    string StateDirectory,
    string DestinationDirectory,
    string? MsixPath = null,
    bool UnsignedDevelopment = false,
    string? PsignToolPath = null,
    string? BuildId = null,
    IReadOnlyList<string>? TrustedCertificateAuthorities = null,
    string? PackageName = null,
    string? Publisher = null,
    string? PackageVersion = null,
    PublisherSigningOptions? Signing = null);

public sealed record PublisherVerifyResult(
    bool Valid,
    string Subject,
    int ArtifactCount,
    string? BuildId);

public sealed class PublisherException(string message, Exception? inner = null)
    : Exception(message, inner);
