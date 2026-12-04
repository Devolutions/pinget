using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using Devolutions.Psign.Signing.CertStore;
using Microsoft.Data.Sqlite;
using Pinget.Publisher;
using Xunit;

namespace Devolutions.Pinget.Publisher.Tests;

public sealed class BuiltInSigningTests
{
    private const string PackageName = "Pinget.BuiltInSigning.Test";
    private const string PublisherDn = "CN=Pinget BuiltIn Signing Test";

    [Fact]
    public void Publish_SingleStepInlinePackageAndSign_PublishesAndVerifies()
    {
        using var temp = new TempDirectory();
        var (state, buildId) = BuildSampleWorkspace(temp.Path);
        var destination = Path.Combine(temp.Path, "published");
        var (pfxPath, certPath, password) = CreateEphemeralPfx(temp.Path, PublisherDn, codeSigningEku: true);

        var result = PublisherPackaging.Publish(new PublisherPublishOptions(
            state,
            destination,
            MsixPath: null,
            UnsignedDevelopment: false,
            BuildId: buildId,
            TrustedCertificateAuthorities: [certPath],
            PackageName: PackageName,
            Publisher: PublisherDn,
            PackageVersion: "1.0.0.0",
            Signing: new PublisherSigningOptions(PfxPath: pfxPath, Password: password)));

        Assert.True(result.Valid);
        Assert.Equal(buildId, result.BuildId);
        Assert.True(File.Exists(Path.Combine(destination, "source2.msix")));

        var verified = PublisherPackaging.VerifyDestination(destination, trustedCertificateAuthorities: [certPath]);
        Assert.True(verified.Valid);
        Assert.Equal(buildId, verified.BuildId);
    }

    [Fact]
    public void Package_WithSigning_WritesSignedMsixAndRejectsInvalidCerts()
    {
        using var temp = new TempDirectory();
        var (state, buildId) = BuildSampleWorkspace(temp.Path);
        var (validPfx, validCert, password) = CreateEphemeralPfx(temp.Path, PublisherDn, codeSigningEku: true, filePrefix: "valid");
        var (wrongPublisherPfx, _, _) = CreateEphemeralPfx(temp.Path, "CN=Wrong Publisher", codeSigningEku: true, filePrefix: "wrong-pub");
        var (noEkuPfx, _, _) = CreateEphemeralPfx(temp.Path, PublisherDn, codeSigningEku: false, filePrefix: "no-eku");
        var (expiredPfx, _, _) = CreateEphemeralPfx(
            temp.Path,
            PublisherDn,
            codeSigningEku: true,
            notBefore: DateTimeOffset.UtcNow.AddDays(-10),
            notAfter: DateTimeOffset.UtcNow.AddDays(-1),
            filePrefix: "expired");

        // Wrong publisher DN fails at package time without writing output file.
        var wrongPubOut = Path.Combine(temp.Path, "wrong-pub.msix");
        var wrongPubErr = Assert.Throws<PublisherException>(() => PublisherPackaging.Package(
            new PublisherPackageOptions(
                state,
                wrongPubOut,
                PackageName,
                PublisherDn,
                "1.0.0.0",
                BuildId: buildId,
                Signing: new PublisherSigningOptions(PfxPath: wrongPublisherPfx, Password: password))));
        Assert.Contains("--publisher", wrongPubErr.Message, StringComparison.OrdinalIgnoreCase);
        Assert.False(File.Exists(wrongPubOut));

        // Missing Code Signing EKU fails at package time without writing output file.
        var noEkuOut = Path.Combine(temp.Path, "no-eku.msix");
        var noEkuErr = Assert.Throws<PublisherException>(() => PublisherPackaging.Package(
            new PublisherPackageOptions(
                state,
                noEkuOut,
                PackageName,
                PublisherDn,
                "1.0.0.0",
                BuildId: buildId,
                Signing: new PublisherSigningOptions(PfxPath: noEkuPfx, Password: password))));
        Assert.Contains("Code Signing", noEkuErr.Message, StringComparison.OrdinalIgnoreCase);
        Assert.False(File.Exists(noEkuOut));

        // Expired certificate fails at package time without writing output file.
        var expiredOut = Path.Combine(temp.Path, "expired.msix");
        var expiredErr = Assert.Throws<PublisherException>(() => PublisherPackaging.Package(
            new PublisherPackageOptions(
                state,
                expiredOut,
                PackageName,
                PublisherDn,
                "1.0.0.0",
                BuildId: buildId,
                Signing: new PublisherSigningOptions(PfxPath: expiredPfx, Password: password))));
        Assert.Contains("not currently valid", expiredErr.Message, StringComparison.OrdinalIgnoreCase);
        Assert.False(File.Exists(expiredOut));

        // Valid cert succeeds and Publish accepts the signed MSIX.
        var signedMsix = Path.Combine(temp.Path, "signed-source2.msix");
        var packaged = PublisherPackaging.Package(new PublisherPackageOptions(
            state,
            signedMsix,
            PackageName,
            PublisherDn,
            "1.0.0.0",
            BuildId: buildId,
            Signing: new PublisherSigningOptions(PfxPath: validPfx, Password: password)));
        Assert.True(File.Exists(signedMsix));
        Assert.Equal(Convert.ToHexString(SHA256.HashData(File.ReadAllBytes(signedMsix))).ToLowerInvariant(), packaged.PackageHash);

        var destination = Path.Combine(temp.Path, "published");
        var published = PublisherPackaging.Publish(new PublisherPublishOptions(
            state,
            destination,
            signedMsix,
            UnsignedDevelopment: false,
            BuildId: buildId,
            TrustedCertificateAuthorities: [validCert]));
        Assert.True(published.Valid);
        Assert.Equal(buildId, published.BuildId);
    }

    [Fact]
    public void Publish_UnsignedMsixWithInlineSigning_SignsStagedCopyWithoutModifyingOriginal()
    {
        using var temp = new TempDirectory();
        var (state, buildId) = BuildSampleWorkspace(temp.Path);
        var unsignedMsix = Path.Combine(temp.Path, "unsigned.msix");
        _ = PublisherPackaging.Package(new PublisherPackageOptions(
            state,
            unsignedMsix,
            PackageName,
            PublisherDn,
            "1.0.0.0",
            BuildId: buildId));
        var originalBytes = File.ReadAllBytes(unsignedMsix);

        var (pfxPath, certPath, password) = CreateEphemeralPfx(temp.Path, PublisherDn, codeSigningEku: true);
        var destination = Path.Combine(temp.Path, "published");

        var published = PublisherPackaging.Publish(new PublisherPublishOptions(
            state,
            destination,
            unsignedMsix,
            UnsignedDevelopment: false,
            BuildId: buildId,
            TrustedCertificateAuthorities: [certPath],
            Signing: new PublisherSigningOptions(PfxPath: pfxPath, Password: password)));

        Assert.True(published.Valid);
        Assert.Equal(originalBytes, File.ReadAllBytes(unsignedMsix));
        var verified = PublisherPackaging.VerifyDestination(destination, trustedCertificateAuthorities: [certPath]);
        Assert.True(verified.Valid);

        // Passing signing options with an already-signed --msix is rejected.
        var alreadySigned = Path.Combine(destination, "source2.msix");
        var signedCopy = Path.Combine(temp.Path, "already-signed.msix");
        File.Copy(alreadySigned, signedCopy);
        var secondDest = Path.Combine(temp.Path, "published-2");
        var err = Assert.Throws<PublisherException>(() => PublisherPackaging.Publish(new PublisherPublishOptions(
            state,
            secondDest,
            signedCopy,
            UnsignedDevelopment: false,
            BuildId: buildId,
            TrustedCertificateAuthorities: [certPath],
            Signing: new PublisherSigningOptions(PfxPath: pfxPath, Password: password))));
        Assert.Contains("already-signed", err.Message, StringComparison.OrdinalIgnoreCase);
    }

    [Fact]
    public void Sign_SignsAtomicallyAndRejectsInvalidTargetOrConflictingOptions()
    {
        using var temp = new TempDirectory();
        var (state, buildId) = BuildSampleWorkspace(temp.Path);
        var msixPath = Path.Combine(temp.Path, "standalone.msix");
        _ = PublisherPackaging.Package(new PublisherPackageOptions(
            state,
            msixPath,
            PackageName,
            PublisherDn,
            "1.0.0.0",
            BuildId: buildId));
        var (pfxPath, certPath, password) = CreateEphemeralPfx(temp.Path, PublisherDn, codeSigningEku: true);

        // Non-MSIX file rejected.
        var nonMsix = Path.Combine(temp.Path, "payload.exe");
        File.WriteAllBytes(nonMsix, [0x4D, 0x5A, 0x90, 0x00]);
        var extErr = Assert.Throws<PublisherException>(() => PublisherPackaging.Sign(
            nonMsix,
            new PublisherSigningOptions(PfxPath: pfxPath, Password: password)));
        Assert.Contains("MSIX-family", extErr.Message, StringComparison.OrdinalIgnoreCase);

        // --mode windows rejected with clear guidance.
        var windowsModeErr = Assert.Throws<PublisherException>(() => PublisherPackaging.Sign(
            msixPath,
            new PublisherSigningOptions(Mode: "windows", PfxPath: pfxPath, Password: password)));
        Assert.Contains("psign-tool --mode windows", windowsModeErr.Message, StringComparison.OrdinalIgnoreCase);

        // Multiple providers rejected.
        var multiProviderErr = Assert.Throws<PublisherException>(() => PublisherPackaging.Sign(
            msixPath,
            new PublisherSigningOptions(PfxPath: pfxPath, CertSha1: "0123456789abcdef0123456789abcdef01234567")));
        Assert.Contains("Multiple signing providers", multiProviderErr.Message, StringComparison.OrdinalIgnoreCase);

        // Orphan options rejected.
        Assert.Contains("--pfx", Assert.Throws<PublisherException>(() =>
            PublisherPackaging.Sign(msixPath, new PublisherSigningOptions(Password: "secret"))).Message);
        Assert.Contains("--timestamp-url", Assert.Throws<PublisherException>(() =>
            PublisherPackaging.Sign(msixPath, new PublisherSigningOptions(PfxPath: pfxPath, TimestampDigestAlgorithm: "sha256"))).Message);
        Assert.Contains("--cert-sha1", Assert.Throws<PublisherException>(() =>
            PublisherPackaging.Sign(msixPath, new PublisherSigningOptions(MachineStore: true))).Message);
        Assert.Contains("--azure-key-vault-url", Assert.Throws<PublisherException>(() =>
            PublisherPackaging.Sign(msixPath, new PublisherSigningOptions(AzureKeyVaultCertificate: "cert"))).Message);
        Assert.Contains("workload-identity", Assert.Throws<PublisherException>(() =>
            PublisherPackaging.Sign(msixPath, new PublisherSigningOptions(
                AzureKeyVaultUrl: "https://vault.vault.azure.net",
                AzureKeyVaultCertificate: "cert",
                AzureKeyVaultCredentialType: "workload-identity",
                AzureKeyVaultManagedIdentity: true))).Message);
        Assert.Contains("--artifact-signing-api-version", Assert.Throws<PublisherException>(() =>
            PublisherPackaging.Sign(msixPath, new PublisherSigningOptions(
                ArtifactSigningEndpoint: "https://eus.codesigning.azure.net",
                ArtifactSigningAccountName: "acct",
                ArtifactSigningProfileName: "prof",
                ArtifactSigningApiVersion: "   "))).Message);
        // Valid 0.10.0 workload-identity & custom Artifact Signing options pass option validation.
        PsignSigner.ValidateOptions(new PublisherSigningOptions(
            AzureKeyVaultUrl: "https://vault.vault.azure.net",
            AzureKeyVaultCertificate: "cert",
            AzureKeyVaultCredentialType: "workload-identity"));
        PsignSigner.ValidateOptions(new PublisherSigningOptions(
            ArtifactSigningEndpoint: "https://eus.codesigning.azure.net",
            ArtifactSigningAccountName: "acct",
            ArtifactSigningProfileName: "prof",
            ArtifactSigningApiVersion: "2024-06-15",
            ArtifactSigningSignatureAlgorithm: "RS384"));

        // Wrong password does not leak secret into error message.
        const string wrongSecret = "SuperSecretWrongPassword98765";
        var badPasswordErr = Assert.Throws<PublisherException>(() => PublisherPackaging.Sign(
            msixPath,
            new PublisherSigningOptions(PfxPath: pfxPath, Password: wrongSecret)));
        Assert.DoesNotContain(wrongSecret, badPasswordErr.Message, StringComparison.Ordinal);

        // Valid atomic sign succeeds and leaves no leftover temp files.
        var signResult = PublisherPackaging.Sign(
            msixPath,
            new PublisherSigningOptions(PfxPath: pfxPath, Password: password, DigestAlgorithm: "sha512"));
        Assert.True(signResult.Signed);
        Assert.Equal(msixPath, signResult.MsixPath);
        Assert.Equal("sha512", signResult.DigestAlgorithm);
        Assert.False(signResult.Timestamped);
        Assert.Equal("Devolutions.Psign.Signing 0.10.0", signResult.SigningBackend);
        Assert.DoesNotContain(Directory.GetFiles(temp.Path), f => Path.GetFileName(f).StartsWith(".pinget-sign-", StringComparison.Ordinal));

        PsignTool.Verify(msixPath, PublisherDn, [certPath], SignaturePolicy.NewlySigned);
    }

    [Fact]
    public void Sign_PortableCertStore_ResolvesThumbprintAndSigns()
    {
        using var temp = new TempDirectory();
        var (state, buildId) = BuildSampleWorkspace(temp.Path);
        var msixPath = Path.Combine(temp.Path, "certstore.msix");
        _ = PublisherPackaging.Package(new PublisherPackageOptions(
            state,
            msixPath,
            PackageName,
            PublisherDn,
            "1.0.0.0",
            BuildId: buildId));

        var (pfxPath, certPath, password) = CreateEphemeralPfx(temp.Path, PublisherDn, codeSigningEku: true);
        var certStoreDir = Path.Combine(temp.Path, "cert-store");
        var store = new PortableCertStore();
        var imported = store.ImportPfx(new CertStoreSelection(certStoreDir, false, "MY"), pfxPath, password);

        var signResult = PublisherPackaging.Sign(
            msixPath,
            new PublisherSigningOptions(
                CertSha1: imported.ThumbprintSha1,
                CertStoreDir: certStoreDir,
                StoreName: "MY"));
        Assert.True(signResult.Signed);
        Assert.Equal("sha256", signResult.DigestAlgorithm);
        PsignTool.Verify(msixPath, PublisherDn, [certPath], SignaturePolicy.NewlySigned);
    }

    [Fact]
    public void Doctor_ReportsBundledCodeSigningBackend()
    {
        var doctor = PublisherPackaging.Doctor();
        Assert.True(doctor.BuiltInSigningAvailable);
        Assert.Equal("Devolutions.Psign.Signing 0.10.0", doctor.CodeSigningBackend);
    }

    private static (string State, string BuildId) BuildSampleWorkspace(string root)
    {
        var sourceFixture = Path.Combine(AppContext.BaseDirectory, "Fixtures", "multi");
        var input = Path.Combine(root, "manifests");
        Directory.CreateDirectory(input);
        foreach (var file in Directory.GetFiles(sourceFixture))
            File.Copy(file, Path.Combine(input, Path.GetFileName(file)));
        var state = Path.Combine(root, "state");
        var build = new PublisherWorkspace(state).Build(new PublisherBuildOptions(input, state));
        return (state, build.BuildId);
    }

    private static (string PfxPath, string CertPath, string Password) CreateEphemeralPfx(
        string directory,
        string subject,
        bool codeSigningEku,
        DateTimeOffset? notBefore = null,
        DateTimeOffset? notAfter = null,
        string filePrefix = "signer")
    {
        const string password = "test-pfx-password";
        using var rsa = RSA.Create(2048);
        var request = new CertificateRequest(subject, rsa, HashAlgorithmName.SHA256, RSASignaturePadding.Pkcs1);
        request.CertificateExtensions.Add(new X509BasicConstraintsExtension(false, false, 0, true));
        request.CertificateExtensions.Add(new X509KeyUsageExtension(X509KeyUsageFlags.DigitalSignature, true));
        var eku = codeSigningEku ? "1.3.6.1.5.5.7.3.3" : "1.3.6.1.5.5.7.3.1";
        request.CertificateExtensions.Add(new X509EnhancedKeyUsageExtension(new OidCollection { new(eku) }, false));
        using var cert = request.CreateSelfSigned(
            notBefore ?? DateTimeOffset.UtcNow.AddDays(-1),
            notAfter ?? DateTimeOffset.UtcNow.AddDays(30));

        var pfxPath = Path.Combine(directory, $"{filePrefix}.pfx");
        var certPath = Path.Combine(directory, $"{filePrefix}.cer");
        File.WriteAllBytes(pfxPath, cert.Export(X509ContentType.Pfx, password));
        File.WriteAllBytes(certPath, cert.Export(X509ContentType.Cert));
        return (pfxPath, certPath, password);
    }

    private sealed class TempDirectory : IDisposable
    {
        public TempDirectory()
        {
            Path = System.IO.Path.Combine(System.IO.Path.GetTempPath(), "pinget-builtin-signing-tests", Guid.NewGuid().ToString("N"));
            Directory.CreateDirectory(Path);
        }

        public string Path { get; }

        public void Dispose()
        {
            SqliteConnection.ClearAllPools();
            if (Directory.Exists(Path))
                Directory.Delete(Path, recursive: true);
        }
    }
}
