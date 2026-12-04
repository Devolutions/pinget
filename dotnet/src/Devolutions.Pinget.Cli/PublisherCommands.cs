using System.CommandLine;
using System.Text.Json;
using System.Text.Json.Nodes;
using Pinget.Publisher;

namespace Devolutions.Pinget.Cli;

internal static class PublisherCommands
{
    public static Command Create(Option<string?> outputOption)
    {
        var root = new Command("repository", "Build and publish WinGet v2 preindexed sources");
        var importHomebrew = new Command("import-homebrew",
            "Import one pinned local formula/bottle offline; no downloads or dependency resolution. Only arm64_sonoma/macOS/arm64 is supported.");
        var importOptions = new[] { "formula-json", "bottle-archive", "manifest-output", "bottle-mirror", "tag", "target-os", "architecture", "base-url" }
            .ToDictionary(name => name, name => new Option<string>($"--{name}",
                name == "base-url" ? "Public HTTPS mirror URL without credentials, query, fragment or escapes" : $"Explicit {name} input")
            { IsRequired = true });
        foreach (var option in importOptions.Values)
            importHomebrew.AddOption(option);
        importHomebrew.SetHandler(context => Run(context, outputOption, () =>
        {
            string Value(string name) => context.ParseResult.GetValueForOption(importOptions[name])!;
            var result = HomebrewImporter.Import(new HomebrewImportOptions(
                Value("formula-json"), Value("bottle-archive"), Value("manifest-output"), Value("bottle-mirror"),
                Value("tag"), Value("target-os"), Value("architecture"), Value("base-url")));
            return (result, $"Imported {result["packageIdentifier"]} {result["packageVersion"]} ({result["bottleTag"]}); report: {result["manifestFile"]}.import.json");
        }));
        root.AddCommand(importHomebrew);

        var stateBuild = new Option<string>("--state", "Publisher working directory") { IsRequired = true };
        var inputBuild = InputOption();
        var build = new Command("build", "Build an immutable source snapshot");
        build.AddOption(stateBuild);
        build.AddOption(inputBuild);
        build.SetHandler(context => Run(context, outputOption, () =>
        {
            var result = new PublisherWorkspace(context.ParseResult.GetValueForOption(stateBuild)!).Build(
                new PublisherBuildOptions(
                    context.ParseResult.GetValueForOption(inputBuild)!,
                    context.ParseResult.GetValueForOption(stateBuild)!));
            return (Object(
                ("buildId", JsonValue.Create(result.BuildId)),
                ("snapshotDirectory", JsonValue.Create(result.SnapshotDirectory)),
                ("manifestCount", JsonValue.Create(result.ManifestCount)),
                ("packageCount", JsonValue.Create(result.PackageCount)),
                ("changedFiles", JsonValue.Create(result.ChangedFiles)),
                ("removedFiles", JsonValue.Create(result.RemovedFiles))),
                $"Built {result.PackageCount} package(s), {result.ManifestCount} manifest(s). Build: {result.BuildId}");
        }));

        var stateDiff = new Option<string>("--state", "Publisher working directory") { IsRequired = true };
        var inputDiff = InputOption();
        var diff = new Command("diff", "Compare manifests with the last successful build");
        diff.AddOption(stateDiff);
        diff.AddOption(inputDiff);
        diff.SetHandler(context => Run(context, outputOption, () =>
        {
            var result = new PublisherWorkspace(context.ParseResult.GetValueForOption(stateDiff)!)
                .Diff(context.ParseResult.GetValueForOption(inputDiff)!);
            return (Object(
                ("lastBuildId", JsonValue.Create(result.LastBuildId)),
                ("published", JsonValue.Create(result.Published)),
                ("added", Array(result.Added)),
                ("changed", Array(result.Changed)),
                ("removed", Array(result.Removed))),
                $"Added {result.Added.Count}, changed {result.Changed.Count}, removed {result.Removed.Count}; last build published: {result.Published}");
        }));

        var stateStatus = new Option<string>("--state", "Publisher working directory") { IsRequired = true };
        var status = new Command("status", "Show publisher state without rescanning manifests");
        status.AddOption(stateStatus);
        status.SetHandler(context => Run(context, outputOption, () =>
        {
            var result = new PublisherWorkspace(context.ParseResult.GetValueForOption(stateStatus)!).Status();
            return (Object(
                ("lastBuildId", JsonValue.Create(result.LastBuildId)),
                ("lastPublishedBuildId", JsonValue.Create(result.LastPublishedBuildId)),
                ("buildCount", JsonValue.Create(result.BuildCount)),
                ("lastBuildTimestamp", JsonValue.Create(result.LastBuildTimestamp))),
                result.LastBuildId is null ? "No publisher builds have been recorded." : $"Builds: {result.BuildCount}; latest: {result.LastBuildId}; published: {result.LastPublishedBuildId ?? "never"}");
        }));

        var stateVerify = new Option<string?>("--state", "Publisher working directory");
        var buildVerify = new Option<string?>("--build", "Build snapshot ID");
        var destinationVerify = new Option<string?>("--destination", "Published static source directory");
        var psignToolVerify = PsignToolOption();
        var trustedCaVerify = TrustedCaOption();
        var verify = new Command("verify", "Verify a build snapshot or published directory");
        verify.AddOption(stateVerify);
        verify.AddOption(buildVerify);
        verify.AddOption(destinationVerify);
        verify.AddOption(psignToolVerify);
        verify.AddOption(trustedCaVerify);
        verify.SetHandler(context => Run(context, outputOption, () =>
        {
            var state = context.ParseResult.GetValueForOption(stateVerify);
            var destination = context.ParseResult.GetValueForOption(destinationVerify);
            if ((state is null) == (destination is null))
                throw new PublisherException("Provide exactly one of --state or --destination.");
            if (destination is not null && context.ParseResult.GetValueForOption(buildVerify) is not null)
                throw new PublisherException("--build cannot be combined with --destination.");
            var psignTool = context.ParseResult.GetValueForOption(psignToolVerify);
            var trustedCa = context.ParseResult.GetValueForOption(trustedCaVerify) ?? [];
            if (destination is null && trustedCa.Length > 0)
                throw new PublisherException("--trusted-ca requires --destination.");
            var result = destination is not null
                ? PublisherPackaging.VerifyDestination(destination, psignTool, trustedCa)
                : new PublisherWorkspace(state!).Verify(context.ParseResult.GetValueForOption(buildVerify));
            return (Object(
                ("valid", JsonValue.Create(result.Valid)),
                ("subject", JsonValue.Create(result.Subject)),
                ("artifactCount", JsonValue.Create(result.ArtifactCount)),
                ("buildId", JsonValue.Create(result.BuildId))),
                $"Verified {result.Subject}; artifacts: {result.ArtifactCount}.");
        }));

        var psignToolDoctor = PsignToolOption();
        var doctor = new Command("doctor", "Check local publisher, bundled code signing, and signature verification capabilities");
        doctor.AddOption(psignToolDoctor);
        doctor.SetHandler(context => Run(context, outputOption, () =>
        {
            var result = PublisherPackaging.Doctor(context.ParseResult.GetValueForOption(psignToolDoctor));
            return (Object(
                ("operatingSystem", JsonValue.Create(result.OperatingSystem)),
                ("psignToolPath", JsonValue.Create(result.PsignToolPath)),
                ("signatureVerificationBackend", JsonValue.Create(result.SignatureVerificationBackend)),
                ("codeSigningBackend", JsonValue.Create(result.CodeSigningBackend)),
                ("signedPublishAvailable", JsonValue.Create(result.SignedPublishAvailable)),
                ("builtInSigningAvailable", JsonValue.Create(result.BuiltInSigningAvailable)),
                ("nativeMsZipAvailable", JsonValue.Create(result.NativeMsZipAvailable))),
                $"MSZIP: {(result.NativeMsZipAvailable ? "available" : "unavailable")}; signature verification: {result.SignatureVerificationBackend} (in-process); code signing: {result.CodeSigningBackend} (in-process); signed publishing available: yes.");
        }));

        var statePackage = new Option<string>("--state", "Publisher working directory") { IsRequired = true };
        var buildPackage = new Option<string?>("--build", "Build snapshot ID (defaults to latest)");
        var namePackage = new Option<string>("--name", "MSIX package identity name") { IsRequired = true };
        var publisherPackage = new Option<string>("--publisher", "MSIX publisher distinguished name") { IsRequired = true };
        var versionPackage = new Option<string>("--version", "Four-part MSIX package version") { IsRequired = true };
        var msixPackage = new Option<string>("--msix", "Output path for the source MSIX") { IsRequired = true };
        var destinationPackage = new Option<string?>("--destination", "Optional published directory for pre-flight ownership and version validation");
        var packageSigning = new SigningCommandOptions();
        var package = new Command("package", "Package an unsigned or signed source MSIX from a build snapshot");
        foreach (var option in new Option[]
                 {
                     statePackage, buildPackage, namePackage, publisherPackage, versionPackage, msixPackage, destinationPackage,
                 })
            package.AddOption(option);
        packageSigning.AddTo(package);
        package.SetHandler(context => Run(context, outputOption, () =>
        {
            var signing = packageSigning.Read(context.ParseResult);
            var result = PublisherPackaging.Package(new PublisherPackageOptions(
                context.ParseResult.GetValueForOption(statePackage)!,
                context.ParseResult.GetValueForOption(msixPackage)!,
                context.ParseResult.GetValueForOption(namePackage)!,
                context.ParseResult.GetValueForOption(publisherPackage)!,
                context.ParseResult.GetValueForOption(versionPackage)!,
                context.ParseResult.GetValueForOption(buildPackage),
                context.ParseResult.GetValueForOption(destinationPackage),
                signing));
            var text = signing is not null
                ? $"Packaged and signed source MSIX for build {result.BuildId} at {result.MsixPath}."
                : $"Packaged unsigned source MSIX for build {result.BuildId} at {result.MsixPath}.";
            return (Object(
                ("buildId", JsonValue.Create(result.BuildId)),
                ("msixPath", JsonValue.Create(result.MsixPath)),
                ("packageName", JsonValue.Create(result.PackageName)),
                ("publisher", JsonValue.Create(result.Publisher)),
                ("packageVersion", JsonValue.Create(result.PackageVersion)),
                ("indexHash", JsonValue.Create(result.IndexHash)),
                ("packageHash", JsonValue.Create(result.PackageHash))),
                text);
        }));

        var statePublish = new Option<string>("--state", "Publisher working directory") { IsRequired = true };
        var destinationPublish = new Option<string>("--destination", "Static source output directory") { IsRequired = true };
        var msixPublish = new Option<string?>("--msix", "Pre-packaged source MSIX file (omit to package inline with --name, --publisher, and --version)");
        var namePublish = new Option<string?>("--name", "MSIX package identity name (for single-step package + publish)");
        var publisherPublish = new Option<string?>("--publisher", "MSIX publisher distinguished name (for single-step package + publish)");
        var versionPublish = new Option<string?>("--version", "Four-part MSIX package version (for single-step package + publish)");
        var unsignedPublish = new Option<bool>("--unsigned-development", "Allow explicitly unsigned development publishing");
        var psignToolPublish = PsignToolOption();
        var trustedCaPublish = TrustedCaOption();
        var buildPublish = new Option<string?>("--build", "Build snapshot ID (defaults to latest)");
        var publishSigning = new SigningCommandOptions();
        var publish = new Command("publish", "Publish a source2.msix and immutable artifacts");
        foreach (var option in new Option[]
                 {
                     statePublish, destinationPublish, msixPublish, namePublish, publisherPublish, versionPublish,
                     unsignedPublish, psignToolPublish, trustedCaPublish, buildPublish,
                 })
            publish.AddOption(option);
        publishSigning.AddTo(publish);
        publish.SetHandler(context => Run(context, outputOption, () =>
        {
            var result = PublisherPackaging.Publish(new PublisherPublishOptions(
                context.ParseResult.GetValueForOption(statePublish)!,
                context.ParseResult.GetValueForOption(destinationPublish)!,
                context.ParseResult.GetValueForOption(msixPublish),
                context.ParseResult.GetValueForOption(unsignedPublish),
                context.ParseResult.GetValueForOption(psignToolPublish),
                context.ParseResult.GetValueForOption(buildPublish),
                context.ParseResult.GetValueForOption(trustedCaPublish),
                context.ParseResult.GetValueForOption(namePublish),
                context.ParseResult.GetValueForOption(publisherPublish),
                context.ParseResult.GetValueForOption(versionPublish),
                publishSigning.Read(context.ParseResult)));
            return (Object(
                ("valid", JsonValue.Create(result.Valid)),
                ("subject", JsonValue.Create(result.Subject)),
                ("artifactCount", JsonValue.Create(result.ArtifactCount)),
                ("buildId", JsonValue.Create(result.BuildId))),
                $"Published and verified source for build {result.BuildId}; artifacts: {result.ArtifactCount}.");
        }));

        var signFileArg = new Argument<string?>("file", () => null, "Path to the MSIX package to sign");
        var signMsixOpt = new Option<string?>("--msix", "Path to the MSIX package to sign");
        var signOptions = new SigningCommandOptions();
        var sign = new Command("sign", "Sign an MSIX package in-process using bundled Devolutions.Psign.Signing");
        sign.AddArgument(signFileArg);
        sign.AddOption(signMsixOpt);
        signOptions.AddTo(sign);
        sign.SetHandler(context => Run(context, outputOption, () =>
        {
            var positional = context.ParseResult.GetValueForArgument(signFileArg);
            var flagged = context.ParseResult.GetValueForOption(signMsixOpt);
            if (positional is not null && flagged is not null)
                throw new PublisherException("Provide either a positional file path or --msix, not both.");
            var target = positional ?? flagged
                ?? throw new PublisherException("Provide a positional file path or --msix to sign.");
            var signing = signOptions.Read(context.ParseResult) ?? new PublisherSigningOptions();
            var result = PublisherPackaging.Sign(target, signing);
            return (Object(
                ("msixPath", JsonValue.Create(result.MsixPath)),
                ("signed", JsonValue.Create(result.Signed)),
                ("digestAlgorithm", JsonValue.Create(result.DigestAlgorithm)),
                ("timestamped", JsonValue.Create(result.Timestamped)),
                ("signingBackend", JsonValue.Create(result.SigningBackend))),
                $"Signed {result.MsixPath} ({result.DigestAlgorithm}{(result.Timestamped ? ", timestamped" : string.Empty)}) using {result.SigningBackend}.");
        }));

        root.AddCommand(build);
        root.AddCommand(diff);
        root.AddCommand(status);
        root.AddCommand(verify);
        root.AddCommand(doctor);
        root.AddCommand(package);
        root.AddCommand(publish);
        root.AddCommand(sign);
        return root;
    }

    private sealed class SigningCommandOptions
    {
        public Option<string?> Mode { get; } = new("--mode", "Signing mode: auto or portable (falls back to PSIGN_TOOL_MODE)");

        public Option<string?> Pfx { get; } = new(["--pfx", "--f"], "PFX/PKCS#12 signing certificate file");

        public Option<string?> Password { get; } = new(["--password", "--p"], "Password for --pfx");

        public Option<string?> CertSha1 { get; } = new(["--cert-sha1", "--sha1"], "SHA-1 thumbprint in the portable certificate store");

        public Option<string?> CertStoreDir { get; } = new("--cert-store-dir", "Portable certificate store directory (defaults to PSIGN_CERT_STORE)");

        public Option<bool> MachineStore { get; } = new(["--machine-store", "--sm"], "Use machine scope in the portable certificate store");

        public Option<string?> StoreName { get; } = new(["--store-name", "--s"], "Portable certificate store name (default MY)");

        public Option<string?> Digest { get; } = new(["--digest", "--fd"], "File digest algorithm: sha256, sha384, or sha512");

        public Option<string?> TimestampUrl { get; } = new(["--timestamp-url", "--tr"], "RFC 3161 timestamp server URL");

        public Option<string?> TimestampDigest { get; } = new(["--timestamp-digest", "--td"], "Timestamp digest algorithm: sha1, sha256, sha384, or sha512");

        public Option<string[]> AdditionalCertificates { get; } = new(["--additional-certs", "--ac"], "Additional intermediate/chain certificate file (repeatable)")
        {
            ArgumentHelpName = "certificate",
            AllowMultipleArgumentsPerToken = false,
        };

        public Option<string?> AzureKeyVaultUrl { get; } = new(["--azure-key-vault-url", "--kvu"], "Azure Key Vault URL");

        public Option<string?> AzureKeyVaultCertificate { get; } = new(["--azure-key-vault-certificate", "--kvc"], "Azure Key Vault certificate name");

        public Option<string?> AzureKeyVaultCertificateVersion { get; } = new(["--azure-key-vault-certificate-version", "--kvcv"], "Azure Key Vault certificate version");

        public Option<string?> AzureKeyVaultClientId { get; } = new(["--azure-key-vault-client-id", "--kvi"], "Azure Key Vault client ID");

        public Option<string?> AzureKeyVaultClientSecret { get; } = new(["--azure-key-vault-client-secret", "--kvs"], "Azure Key Vault client secret");

        public Option<string?> AzureKeyVaultTenantId { get; } = new(["--azure-key-vault-tenant-id", "--kvt"], "Azure Key Vault tenant ID");

        public Option<string?> AzureKeyVaultAccessToken { get; } = new(["--azure-key-vault-accesstoken", "--kva"], "Azure Key Vault bearer access token");

        public Option<bool> AzureKeyVaultManagedIdentity { get; } = new(["--azure-key-vault-managed-identity", "--kvm"], "Authenticate to Azure Key Vault with managed identity");

        public Option<string?> AzureKeyVaultCredentialType { get; } = new("--azure-key-vault-credential-type", "Azure Key Vault credential type: default, managed-identity, access-token, client-secret");

        public Option<string?> AzureAuthority { get; } = new(["--azure-authority", "--au"], "Azure AD / Entra ID authority URL");

        public Option<string?> ArtifactSigningMetadata { get; } = new(["--artifact-signing-metadata", "--dmdf"], "Azure Artifact Signing metadata JSON file");

        public Option<string?> ArtifactSigningRegion { get; } = new("--artifact-signing-region", "Azure Artifact Signing region");

        public Option<string?> ArtifactSigningEndpoint { get; } = new("--artifact-signing-endpoint", "Azure Artifact Signing endpoint URL");

        public Option<string?> ArtifactSigningAccountName { get; } = new("--artifact-signing-account-name", "Azure Artifact Signing account name");

        public Option<string?> ArtifactSigningProfileName { get; } = new("--artifact-signing-profile-name", "Azure Artifact Signing certificate profile name");

        public Option<string?> ArtifactSigningSignatureAlgorithm { get; } = new("--artifact-signing-signature-algorithm", "Azure Artifact Signing signature algorithm");

        public Option<string?> ArtifactSigningApiVersion { get; } = new("--artifact-signing-api-version", "Azure Artifact Signing API version");

        public Option<string?> ArtifactSigningCorrelationId { get; } = new("--artifact-signing-correlation-id", "Azure Artifact Signing correlation ID");

        public Option<string?> ArtifactSigningAccessToken { get; } = new("--artifact-signing-access-token", "Azure Artifact Signing bearer access token");

        public Option<bool> ArtifactSigningManagedIdentity { get; } = new("--artifact-signing-managed-identity", "Authenticate to Azure Artifact Signing with managed identity");

        public Option<string?> ArtifactSigningManagedIdentityResourceId { get; } = new("--artifact-signing-managed-identity-resource-id", "Azure Artifact Signing managed identity resource ID");

        public Option<string?> ArtifactSigningCredentialType { get; } = new("--artifact-signing-credential-type", "Azure Artifact Signing credential type");

        public Option<string?> ArtifactSigningTenantId { get; } = new("--artifact-signing-tenant-id", "Azure Artifact Signing tenant ID");

        public Option<string?> ArtifactSigningClientId { get; } = new("--artifact-signing-client-id", "Azure Artifact Signing client ID");

        public Option<string?> ArtifactSigningClientSecret { get; } = new("--artifact-signing-client-secret", "Azure Artifact Signing client secret");

        public Option<string?> ArtifactSigningFederatedTokenFile { get; } = new("--artifact-signing-federated-token-file", "Azure Artifact Signing federated token file");

        public Option<string?> ArtifactSigningAuthority { get; } = new("--artifact-signing-authority", "Azure Artifact Signing authority URL");

        public Option<string?> ArtifactSigningEndpointBaseUrl { get; } = new("--artifact-signing-endpoint-base-url", "Override Artifact Signing endpoint base URL for testing")
        {
            IsHidden = true,
        };

        public void AddTo(Command command)
        {
            foreach (var option in new Option[]
                     {
                         Mode,
                         Pfx,
                         Password,
                         CertSha1,
                         CertStoreDir,
                         MachineStore,
                         StoreName,
                         Digest,
                         TimestampUrl,
                         TimestampDigest,
                         AdditionalCertificates,
                         AzureKeyVaultUrl,
                         AzureKeyVaultCertificate,
                         AzureKeyVaultCertificateVersion,
                         AzureKeyVaultClientId,
                         AzureKeyVaultClientSecret,
                         AzureKeyVaultTenantId,
                         AzureKeyVaultAccessToken,
                         AzureKeyVaultManagedIdentity,
                         AzureKeyVaultCredentialType,
                         AzureAuthority,
                         ArtifactSigningMetadata,
                         ArtifactSigningRegion,
                         ArtifactSigningEndpoint,
                         ArtifactSigningAccountName,
                         ArtifactSigningProfileName,
                         ArtifactSigningSignatureAlgorithm,
                         ArtifactSigningApiVersion,
                         ArtifactSigningCorrelationId,
                         ArtifactSigningAccessToken,
                         ArtifactSigningManagedIdentity,
                         ArtifactSigningManagedIdentityResourceId,
                         ArtifactSigningCredentialType,
                         ArtifactSigningTenantId,
                         ArtifactSigningClientId,
                         ArtifactSigningClientSecret,
                         ArtifactSigningFederatedTokenFile,
                         ArtifactSigningAuthority,
                         ArtifactSigningEndpointBaseUrl,
                     })
            {
                command.AddOption(option);
            }
        }

        public PublisherSigningOptions? Read(System.CommandLine.Parsing.ParseResult parseResult)
        {
            var additionalCerts = parseResult.GetValueForOption(AdditionalCertificates);
            var options = new PublisherSigningOptions(
                Mode: parseResult.GetValueForOption(Mode),
                PfxPath: parseResult.GetValueForOption(Pfx),
                Password: parseResult.GetValueForOption(Password),
                CertSha1: parseResult.GetValueForOption(CertSha1),
                CertStoreDir: parseResult.GetValueForOption(CertStoreDir),
                MachineStore: parseResult.GetValueForOption(MachineStore),
                StoreName: parseResult.GetValueForOption(StoreName),
                DigestAlgorithm: parseResult.GetValueForOption(Digest),
                TimestampUrl: parseResult.GetValueForOption(TimestampUrl),
                TimestampDigestAlgorithm: parseResult.GetValueForOption(TimestampDigest),
                AdditionalCertificates: additionalCerts is { Length: > 0 } ? additionalCerts : null,
                AzureKeyVaultUrl: parseResult.GetValueForOption(AzureKeyVaultUrl),
                AzureKeyVaultCertificate: parseResult.GetValueForOption(AzureKeyVaultCertificate),
                AzureKeyVaultCertificateVersion: parseResult.GetValueForOption(AzureKeyVaultCertificateVersion),
                AzureKeyVaultClientId: parseResult.GetValueForOption(AzureKeyVaultClientId),
                AzureKeyVaultClientSecret: parseResult.GetValueForOption(AzureKeyVaultClientSecret),
                AzureKeyVaultTenantId: parseResult.GetValueForOption(AzureKeyVaultTenantId),
                AzureKeyVaultAccessToken: parseResult.GetValueForOption(AzureKeyVaultAccessToken),
                AzureKeyVaultManagedIdentity: parseResult.GetValueForOption(AzureKeyVaultManagedIdentity),
                AzureKeyVaultCredentialType: parseResult.GetValueForOption(AzureKeyVaultCredentialType),
                AzureAuthority: parseResult.GetValueForOption(AzureAuthority),
                ArtifactSigningMetadata: parseResult.GetValueForOption(ArtifactSigningMetadata),
                ArtifactSigningRegion: parseResult.GetValueForOption(ArtifactSigningRegion),
                ArtifactSigningEndpoint: parseResult.GetValueForOption(ArtifactSigningEndpoint),
                ArtifactSigningAccountName: parseResult.GetValueForOption(ArtifactSigningAccountName),
                ArtifactSigningProfileName: parseResult.GetValueForOption(ArtifactSigningProfileName),
                ArtifactSigningSignatureAlgorithm: parseResult.GetValueForOption(ArtifactSigningSignatureAlgorithm),
                ArtifactSigningApiVersion: parseResult.GetValueForOption(ArtifactSigningApiVersion),
                ArtifactSigningCorrelationId: parseResult.GetValueForOption(ArtifactSigningCorrelationId),
                ArtifactSigningAccessToken: parseResult.GetValueForOption(ArtifactSigningAccessToken),
                ArtifactSigningManagedIdentity: parseResult.GetValueForOption(ArtifactSigningManagedIdentity),
                ArtifactSigningManagedIdentityResourceId: parseResult.GetValueForOption(ArtifactSigningManagedIdentityResourceId),
                ArtifactSigningCredentialType: parseResult.GetValueForOption(ArtifactSigningCredentialType),
                ArtifactSigningTenantId: parseResult.GetValueForOption(ArtifactSigningTenantId),
                ArtifactSigningClientId: parseResult.GetValueForOption(ArtifactSigningClientId),
                ArtifactSigningClientSecret: parseResult.GetValueForOption(ArtifactSigningClientSecret),
                ArtifactSigningFederatedTokenFile: parseResult.GetValueForOption(ArtifactSigningFederatedTokenFile),
                ArtifactSigningAuthority: parseResult.GetValueForOption(ArtifactSigningAuthority),
                ArtifactSigningEndpointBaseUrl: parseResult.GetValueForOption(ArtifactSigningEndpointBaseUrl));

            return options.HasAnySigningConfiguration() ? options : null;
        }
    }

    private static Option<string?> PsignToolOption() =>
        new("--psign-tool", "Obsolete compatibility option; ignored because signature verification is bundled");

    private static Option<string[]> TrustedCaOption() =>
        new("--trusted-ca", "Certificate trusted as a signature anchor instead of the platform default (repeatable)")
        {
            ArgumentHelpName = "certificate",
            AllowMultipleArgumentsPerToken = false,
        };

    private static Option<string> InputOption()
    {
        var option = new Option<string>("--input", "Root directory containing WinGet YAML manifests") { IsRequired = true };
        option.AddAlias("--manifests");
        return option;
    }

    private static void Run(System.CommandLine.Invocation.InvocationContext context, Option<string?> outputOption, Func<(JsonObject Result, string Text)> action)
    {
        try
        {
            var output = context.ParseResult.GetValueForOption(outputOption);
            if (output is not null && output.ToLowerInvariant() is not ("text" or "json" or "yaml"))
                throw new PublisherException("--output must be text, json, or yaml.");
            var (result, text) = action();
            if (string.Equals(output, "json", StringComparison.OrdinalIgnoreCase))
                Console.WriteLine(result.ToJsonString(new JsonSerializerOptions { WriteIndented = true }));
            else if (string.Equals(output, "yaml", StringComparison.OrdinalIgnoreCase))
                Console.WriteLine(Devolutions.Pinget.Core.YamlEmitter.EmitDocument(result));
            else
                Console.WriteLine(text);
        }
        catch (Exception ex)
        {
            var diagnostics = Environment.GetEnvironmentVariable("PINGET_PUBLISHER_DIAGNOSTICS");
            Console.Error.WriteLine(diagnostics == "1" ? ex : $"error: {ex.Message}");
            context.ExitCode = 1;
        }
    }

    private static JsonObject Object(params (string Name, JsonNode? Value)[] values)
    {
        var result = new JsonObject();
        foreach (var (name, value) in values)
            result[name] = value;
        return result;
    }

    private static JsonArray Array(IEnumerable<string> values) =>
        new(values.Select(value => (JsonNode?)JsonValue.Create(value)).ToArray());
}
