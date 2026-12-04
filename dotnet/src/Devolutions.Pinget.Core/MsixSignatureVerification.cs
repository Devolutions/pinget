using System.Globalization;
using System.IO.Compression;
using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using System.Text;
using System.Xml;
using System.Xml.Linq;
using Devolutions.Psign.Core;
using Devolutions.Psign.Core.Asn1;
using Devolutions.Psign.Core.Authenticode;
using Devolutions.Psign.Core.Msix;
using Devolutions.Psign.Core.X509;
using Devolutions.Psign.Verification;

namespace Devolutions.Pinget.Core;

/// <summary>In-process MSIX digest, CMS signature and trust verification shared by source consumers and publishers.</summary>
internal static class MsixSignatureVerification
{
    internal const string CodeSigningEkuOid = "1.3.6.1.5.5.7.3.3";
    internal const string ExpectedHomebrewIdentityName = "Pinget.HomebrewSource";
    internal const long MaximumPackageBytes = 2L * 1024 * 1024 * 1024;
    internal const long MaximumManifestBytes = 1024 * 1024;
    internal const long MaximumSignatureBytes = 16L * 1024 * 1024;
    internal const long MaximumIndexBytes = 512L * 1024 * 1024;

    private const string ArtifactSigningPublicTrustMarkerOid = "1.3.6.1.4.1.311.97.1.0";
    private const string ArtifactSigningCiPolicyOid = "1.3.6.1.4.1.311.97.1.4.1";
    private const string ArtifactSigningCiPolicyOidPrefix = "1.3.6.1.4.1.311.97.1.4.1.";
    private static readonly string[] ArtifactSigningOidPrefixes =
    [
        "1.3.6.1.4.1.311.97.1.3.1.",
        "1.3.6.1.4.1.311.97.1.2.",
        "1.3.6.1.4.1.311.97.",
    ];

    internal sealed record VerifiedSignature(byte[] Pkcs7, byte[] Digest, byte[] SignerCertificate);

    internal sealed record MsixVerifiedSourcePackage(
        byte[] IndexBytes,
        string PackageName,
        string ManifestPublisher,
        string SignerSubject,
        string SignerSha256Hex,
        string SignerSha1Hex,
        ArtifactSigningIdentity? ArtifactSigning);

    public static string NormalizeCertThumbprint(string raw)
    {
        if (string.IsNullOrWhiteSpace(raw))
            throw new InvalidOperationException("Certificate thumbprint must not be empty.");

        var span = raw.AsSpan().Trim();
        int? expectedLength = null;
        if (span.StartsWith("sha256:", StringComparison.OrdinalIgnoreCase))
        {
            expectedLength = 64;
            span = span[7..];
        }
        else if (span.StartsWith("sha1:", StringComparison.OrdinalIgnoreCase))
        {
            expectedLength = 40;
            span = span[5..];
        }

        var builder = new StringBuilder(span.Length);
        foreach (var ch in span)
        {
            if (ch is ':' or '-' || (ch <= 0x7f && char.IsWhiteSpace(ch)))
                continue;

            if (ch is >= '0' and <= '9')
            {
                builder.Append(ch);
            }
            else if (ch is >= 'a' and <= 'f')
            {
                builder.Append(ch);
            }
            else if (ch is >= 'A' and <= 'F')
            {
                builder.Append((char)(ch - 'A' + 'a'));
            }
            else
            {
                throw new InvalidOperationException(
                    $"Invalid certificate thumbprint '{raw}': expected hexadecimal characters (optionally separated by ':', '-', or spaces).");
            }
        }

        var normalized = builder.ToString();
        if (expectedLength.HasValue)
        {
            if (normalized.Length != expectedLength.Value)
            {
                var alg = expectedLength.Value == 64 ? "SHA-256" : "SHA-1";
                throw new InvalidOperationException(
                    $"Invalid {alg} certificate thumbprint '{raw}': expected {expectedLength.Value} hex characters, found {normalized.Length}.");
            }
        }
        else if (normalized.Length is not (64 or 40))
        {
            throw new InvalidOperationException(
                $"Invalid certificate thumbprint '{raw}': expected 64 hex characters (SHA-256) or 40 hex characters (SHA-1), found {normalized.Length}.");
        }

        return normalized;
    }

    public static List<string> NormalizeCertThumbprints(IReadOnlyList<string> rawValues)
    {
        var result = new List<string>(rawValues.Count);
        var seen = new HashSet<string>(StringComparer.Ordinal);
        foreach (var raw in rawValues)
        {
            var normalized = NormalizeCertThumbprint(raw);
            if (seen.Add(normalized))
                result.Add(normalized);
        }
        return result;
    }

    public static string NormalizeArtifactSigningPublisherId(string raw)
    {
        if (string.IsNullOrWhiteSpace(raw))
            throw new InvalidOperationException("Azure Artifact Signing publisher ID must not be empty.");

        var trimmed = raw.Trim();
        if (string.Equals(trimmed, ArtifactSigningPublicTrustMarkerOid, StringComparison.Ordinal))
        {
            throw new InvalidOperationException(
                $"'{raw}' is the Azure Artifact Signing Public Trust marker OID ({ArtifactSigningPublicTrustMarkerOid}), not a publisher ID.");
        }

        if (string.Equals(trimmed, ArtifactSigningCiPolicyOid, StringComparison.Ordinal) ||
            trimmed.StartsWith(ArtifactSigningCiPolicyOidPrefix, StringComparison.Ordinal))
        {
            throw new InvalidOperationException(
                $"'{raw}' is an Azure Artifact Signing CI Policy OID ({ArtifactSigningCiPolicyOidPrefix}*) and cannot be pinned for code signing.");
        }

        foreach (var prefix in ArtifactSigningOidPrefixes)
        {
            if (trimmed.StartsWith(prefix, StringComparison.Ordinal))
            {
                trimmed = trimmed[prefix.Length..];
                break;
            }
        }

        if (trimmed.Length is < 1 or > 256)
        {
            throw new InvalidOperationException(
                $"Invalid Azure Artifact Signing publisher ID '{raw}': must be 1 to 256 characters.");
        }

        var segments = trimmed.Split('.');
        var canonical = new string[segments.Length];
        for (var i = 0; i < segments.Length; i++)
        {
            var segment = segments[i];
            if (segment.Length == 0)
            {
                throw new InvalidOperationException(
                    $"Invalid Azure Artifact Signing publisher ID '{raw}': contains an empty OID segment.");
            }

            foreach (var ch in segment)
            {
                if (ch is < '0' or > '9')
                {
                    throw new InvalidOperationException(
                        $"Invalid Azure Artifact Signing publisher ID '{raw}': segments must be unsigned decimal integers.");
                }
            }

            if (!ulong.TryParse(segment, NumberStyles.None, CultureInfo.InvariantCulture, out var parsed))
            {
                throw new InvalidOperationException(
                    $"Invalid Azure Artifact Signing publisher ID '{raw}': segment '{segment}' exceeds 64-bit unsigned integer range.");
            }

            canonical[i] = parsed.ToString(CultureInfo.InvariantCulture);
        }

        var normalized = string.Join('.', canonical);
        if (normalized.Length > 256)
        {
            throw new InvalidOperationException(
                $"Invalid Azure Artifact Signing publisher ID '{raw}': exceeds 256 characters.");
        }

        return normalized;
    }

    public static List<string> NormalizeArtifactSigningPublisherIds(IReadOnlyList<string> rawValues)
    {
        var result = new List<string>(rawValues.Count);
        var seen = new HashSet<string>(StringComparer.Ordinal);
        foreach (var raw in rawValues)
        {
            var normalized = NormalizeArtifactSigningPublisherId(raw);
            if (seen.Add(normalized))
                result.Add(normalized);
        }
        return result;
    }

    public static List<string> NormalizeTrustedCaPaths(IReadOnlyList<string> rawPaths)
    {
        var comparer = OperatingSystem.IsWindows() ? StringComparer.OrdinalIgnoreCase : StringComparer.Ordinal;
        var result = new List<string>(rawPaths.Count);
        var seen = new HashSet<string>(comparer);
        foreach (var raw in rawPaths)
        {
            if (string.IsNullOrWhiteSpace(raw))
                throw new InvalidOperationException("Trusted CA path must not be empty.");

            var fullPath = Path.GetFullPath(raw.Trim());
            if (!File.Exists(fullPath))
                throw new InvalidOperationException($"Trusted CA does not exist: {fullPath}");

            if (seen.Add(fullPath))
                result.Add(fullPath);
        }
        return result;
    }

    public static string ValidatePublisher(string raw)
    {
        if (string.IsNullOrWhiteSpace(raw) || raw.Length > 1024 || raw.Any(char.IsControl))
            throw new InvalidOperationException("Expected MSIX publisher must be a nonempty distinguished name of at most 1024 characters.");

        return raw;
    }

    public static VerifiedSignature VerifyDigestsAndSignature(string path) =>
        VerifyDigestsAndSignature(File.ReadAllBytes(path));

    public static VerifiedSignature VerifyDigestsAndSignature(byte[] bytes)
    {
        var (pkcs7, digest) = MsixDigest.MsixVerifiedSignature(bytes, "msix");
        var signature = AuthenticodeSignature.Parse(pkcs7);
        var data = signature.SignedData;
        if (data.SignerInfos.Count != 1)
            throw new PsignException($"MSIX CMS signature must contain exactly one SignerInfo (found {data.SignerInfos.Count})");

        var signer = signature.SignerInfo;
        var certificate = data.CertificateForSigner(signer);
        var hash = AuthenticodeHashKinds.FromOid(signer.DigestAlgorithm.Oid)
            ?? throw new PsignException("unsupported MSIX signature digest algorithm");
        var messageDigests = signer.SignedAttributes!.Where(attribute => attribute.Oid == Oids.Pkcs9MessageDigest).ToArray();
        var messageDigest = messageDigests.Length == 1 && messageDigests[0].Values.Count == 1
            ? messageDigests[0].Values[0] : [];
        var value = Der.First(messageDigest);
        if (!signature.Digest.AsSpan().SequenceEqual(digest) || value is not { Tag: 0x04 }
            || !value.Value.Value(messageDigest).SequenceEqual(hash.Hash(data.EncapContentDigestInput())))
            throw new PsignException("MSIX CMS message digest mismatch");
        var contentTypes = signer.SignedAttributes!.Where(attribute => attribute.Oid == Oids.Pkcs9ContentType).ToArray();
        if (contentTypes.Length != 1 || contentTypes[0].Values.Count != 1
            || Der.DecodeOid(contentTypes[0].Values[0]) != Oids.SpcIndirectData)
            throw new PsignException("invalid MSIX CMS content type");
        var attributes = Der.EncodeTlv(0x31, signer.SignedAttributes!.Select(attribute => attribute.Encode()).ToArray());
        if (!SignatureVerifier.Verify(certificate.SubjectPublicKeyInfo, signer.SignatureAlgorithm, attributes, signer.Signature, hash))
            throw new PsignException("MSIX CMS cryptographic signature verification failed");
        return new VerifiedSignature(pkcs7, digest, certificate.RawData);
    }

    public static MsixVerifiedSourcePackage VerifySourceMsix(
        string path,
        byte[] bytes,
        SourceRecord source,
        bool requireExpectedIdentityName = false)
    {
        var (packageName, manifestPublisher) = ReadValidatedManifestIdentity(
            bytes,
            requireHomebrewIdentity: source.Kind == SourceKind.HomebrewPreIndexed || requireExpectedIdentityName);

        if (source.Kind == SourceKind.HomebrewPreIndexed && string.IsNullOrWhiteSpace(source.Publisher))
            throw new InvalidOperationException("Homebrew source has no expected publisher configured.");

        if (!string.IsNullOrWhiteSpace(source.Publisher) &&
            !string.Equals(manifestPublisher, source.Publisher, StringComparison.OrdinalIgnoreCase))
        {
            throw new InvalidOperationException("MSIX publisher does not match the configured publisher.");
        }

        var normalizedPublisherIds = source.ArtifactSigningPublisherIds.Count > 0
            ? NormalizeArtifactSigningPublisherIds(source.ArtifactSigningPublisherIds)
            : [];
        var normalizedThumbprints = source.CertThumbprints.Count > 0
            ? NormalizeCertThumbprints(source.CertThumbprints)
            : [];

        VerifiedSignature signature;
        try
        {
            signature = VerifyDigestsAndSignature(bytes);
        }
        catch (Exception ex) when (ex is PsignException or CryptographicException)
        {
            throw new InvalidOperationException($"MSIX signature verification failed: {ex.Message}", ex);
        }

        var (signerSubject, signerSha256Hex, signerSha1Hex, artifactSigning) = InspectSignerCertificate(
            signature.SignerCertificate,
            manifestPublisher,
            source.Publisher);

        var trustVerified = false;

        // Case A: Azure Artifact Signing publisher ID pins
        if (normalizedPublisherIds.Count > 0)
        {
            if (artifactSigning is null)
            {
                throw new InvalidOperationException(
                    "MSIX signer certificate is not an Azure Artifact Signing certificate, but this source pins Azure Artifact Signing publisher IDs.");
            }

            if (artifactSigning.Kind == ArtifactSigningCertificateKind.PrivateTrustCiPolicy)
            {
                throw new InvalidOperationException(
                    "MSIX signer certificate is an Azure Artifact Signing CI Policy certificate and is not valid for code signing.");
            }

            if (!normalizedPublisherIds.Contains(artifactSigning.PublisherId, StringComparer.Ordinal))
            {
                throw new InvalidOperationException(
                    $"MSIX signer Azure Artifact Signing publisher ID '{artifactSigning.PublisherId}' does not match any pinned publisher ID.");
            }

            try
            {
                VerifyArtifactSigningTrust(bytes, signature, normalizedPublisherIds, source.TrustedCa);
            }
            catch (Exception ex) when (ex is PsignException or CryptographicException)
            {
                throw new InvalidOperationException($"MSIX signature verification failed: {ex.Message}", ex);
            }

            trustVerified = true;
        }

        // Case B: Certificate thumbprint pins (SHA-256 and/or SHA-1)
        if (normalizedThumbprints.Count > 0)
        {
            var matched = normalizedThumbprints.Any(pin =>
                (pin.Length == 64 && string.Equals(pin, signerSha256Hex, StringComparison.OrdinalIgnoreCase)) ||
                (pin.Length == 40 && string.Equals(pin, signerSha1Hex, StringComparison.OrdinalIgnoreCase)));
            if (!matched)
            {
                throw new InvalidOperationException(
                    $"MSIX signer certificate thumbprint (SHA-256: {signerSha256Hex}, SHA-1: {signerSha1Hex}) does not match any pinned certificate thumbprint.");
            }

            if (!trustVerified)
            {
                try
                {
                    if (source.TrustedCa.Count > 0)
                    {
                        VerifyTrust(path, signature, source.TrustedCa, allowTimestamp: true);
                    }
                    else if (artifactSigning?.Kind == ArtifactSigningCertificateKind.PublicTrust)
                    {
                        VerifyArtifactSigningTrust(bytes, signature, [], []);
                    }
                    else
                    {
                        try
                        {
                            VerifyTrust(path, signature, [], allowTimestamp: true);
                        }
                        catch (Exception standardTrustFailure) when (standardTrustFailure is PsignException or CryptographicException)
                        {
                            VerifyPinnedLeafFallback(signature, standardTrustFailure);
                        }
                    }
                }
                catch (Exception ex) when (ex is PsignException or CryptographicException)
                {
                    throw new InvalidOperationException($"MSIX signature verification failed: {ex.Message}", ex);
                }

                trustVerified = true;
            }
        }

        // Case C: Publisher and/or TrustedCa only (no explicit pin lists)
        if (!trustVerified)
        {
            try
            {
                if (source.TrustedCa.Count == 0 && artifactSigning?.Kind == ArtifactSigningCertificateKind.PublicTrust)
                {
                    VerifyArtifactSigningTrust(bytes, signature, [], []);
                }
                else
                {
                    VerifyTrust(path, signature, source.TrustedCa, allowTimestamp: true);
                }
            }
            catch (Exception ex) when (ex is PsignException or CryptographicException)
            {
                throw new InvalidOperationException($"MSIX signature verification failed: {ex.Message}", ex);
            }
        }

        var indexBytes = ExtractIndexFromVerifiedBytes(bytes);
        return new MsixVerifiedSourcePackage(
            IndexBytes: indexBytes,
            PackageName: packageName,
            ManifestPublisher: manifestPublisher,
            SignerSubject: signerSubject,
            SignerSha256Hex: signerSha256Hex,
            SignerSha1Hex: signerSha1Hex,
            ArtifactSigning: artifactSigning);
    }

    public static (SourceAutoPinResult PinResult, MsixVerifiedSourcePackage VerifiedPackage) InspectAndVerifyForAutoPin(
        string path,
        byte[] bytes,
        SourceKind kind,
        string? expectedPublisher,
        IReadOnlyList<string> trustedCa)
    {
        if (expectedPublisher is not null)
            expectedPublisher = ValidatePublisher(expectedPublisher);

        var (packageName, manifestPublisher) = ReadValidatedManifestIdentity(
            bytes,
            requireHomebrewIdentity: kind == SourceKind.HomebrewPreIndexed);

        if (!string.IsNullOrWhiteSpace(expectedPublisher) &&
            !string.Equals(manifestPublisher, expectedPublisher, StringComparison.OrdinalIgnoreCase))
        {
            throw new InvalidOperationException("MSIX publisher does not match the configured publisher.");
        }

        VerifiedSignature signature;
        try
        {
            signature = VerifyDigestsAndSignature(bytes);
        }
        catch (Exception ex) when (ex is PsignException or CryptographicException)
        {
            throw new InvalidOperationException($"MSIX signature verification failed: {ex.Message}", ex);
        }

        var (signerSubject, signerSha256Hex, signerSha1Hex, artifactSigning) = InspectSignerCertificate(
            signature.SignerCertificate,
            manifestPublisher,
            expectedPublisher);

        SourceSigningPinKind pinKind;
        string pinValue;

        if (artifactSigning is not null)
        {
            if (artifactSigning.Kind == ArtifactSigningCertificateKind.PrivateTrustCiPolicy)
            {
                throw new InvalidOperationException(
                    "Cannot auto-pin MSIX signer: Azure Artifact Signing CI Policy certificates are not valid for code signing.");
            }

            if (artifactSigning.Kind == ArtifactSigningCertificateKind.PublicTrust && trustedCa.Count == 0)
            {
                try
                {
                    VerifyArtifactSigningTrust(bytes, signature, [artifactSigning.PublisherId], []);
                }
                catch (Exception ex) when (ex is PsignException or CryptographicException)
                {
                    throw new InvalidOperationException(
                        $"Cannot auto-pin Azure Artifact Signing Public Trust signer because trust verification failed: {ex.Message}",
                        ex);
                }

                pinKind = SourceSigningPinKind.ArtifactSigningPublisherId;
                pinValue = artifactSigning.PublisherId;
            }
            else if (artifactSigning.Kind is ArtifactSigningCertificateKind.PrivateTrust or ArtifactSigningCertificateKind.PublicTrustTest
                && trustedCa.Count > 0)
            {
                try
                {
                    VerifyArtifactSigningTrust(bytes, signature, [artifactSigning.PublisherId], trustedCa);
                }
                catch (Exception ex) when (ex is PsignException or CryptographicException)
                {
                    throw new InvalidOperationException(
                        $"Cannot auto-pin Azure Artifact Signing signer because trust verification failed: {ex.Message}",
                        ex);
                }

                pinKind = SourceSigningPinKind.ArtifactSigningPublisherId;
                pinValue = artifactSigning.PublisherId;
            }
            else if (artifactSigning.Kind == ArtifactSigningCertificateKind.PublicTrust && trustedCa.Count > 0)
            {
                throw new InvalidOperationException(
                    "Cannot auto-pin Azure Artifact Signing Public Trust signer with --trusted-ca: Public Trust certificates are verified against Microsoft Identity Verification Root CA 2020 without --trusted-ca.");
            }
            else
            {
                throw new InvalidOperationException(
                    $"Cannot auto-pin Azure Artifact Signing {artifactSigning.Kind} signer without --trusted-ca. Supply --trusted-ca <root-cert> for the private trust root.");
            }
        }
        else
        {
            try
            {
                VerifyTrust(path, signature, trustedCa, allowTimestamp: true);
            }
            catch (Exception ex) when (ex is PsignException or CryptographicException)
            {
                throw new InvalidOperationException(
                    $"Cannot auto-pin MSIX signer certificate because trust verification failed: {ex.Message}. Supply --trusted-ca <root-cert> to trust the signing CA, or pin explicitly with --cert-thumbprint {signerSha256Hex}.",
                    ex);
            }

            pinKind = SourceSigningPinKind.CertificateSha256;
            pinValue = signerSha256Hex;
        }

        var indexBytes = ExtractIndexFromVerifiedBytes(bytes);
        var verifiedPackage = new MsixVerifiedSourcePackage(
            IndexBytes: indexBytes,
            PackageName: packageName,
            ManifestPublisher: manifestPublisher,
            SignerSubject: signerSubject,
            SignerSha256Hex: signerSha256Hex,
            SignerSha1Hex: signerSha1Hex,
            ArtifactSigning: artifactSigning);
        var pinResult = new SourceAutoPinResult(
            PinKind: pinKind,
            PinValue: pinValue,
            SignerSubject: signerSubject,
            SignerSha256Thumbprint: signerSha256Hex,
            SignerSha1Thumbprint: signerSha1Hex,
            ArtifactSigningPublisherId: artifactSigning?.PublisherId);
        return (pinResult, verifiedPackage);
    }

    public static void VerifyTrust(
        string path, VerifiedSignature signature, IReadOnlyList<string> trustedCertificateAuthorities, bool allowTimestamp)
    {
        if (OperatingSystem.IsWindows() && trustedCertificateAuthorities.Count == 0)
        {
            WindowsAuthenticodeTrust.Verify(path);
            return;
        }

        var (anchors, certificates) = trustedCertificateAuthorities.Count != 0
            ? AnchorStore.LoadFiles(trustedCertificateAuthorities)
            : SystemTrustMaterial();
        var (pkcs7, digest, _) = signature;
        var signedData = AuthenticodeSignature.Parse(pkcs7).SignedData;
        var leaf = signedData.CertificateForSigner(signedData.SignerInfos[0]);
        var options = new TrustVerifyPeOptions();
        void Verify(AuthenticodeTrustPolicy policy)
        {
            var instant = VerificationInstant.ResolveVerificationInstantForPkcs7WithTrust(
                pkcs7, policy, null, anchors, certificates, options.Online, false);
            if (instant < leaf.NotBefore || instant > leaf.NotAfter)
                throw new PsignException("MSIX signer certificate is not valid at the verified signing time");
            TrustPkcs7.VerifyAuthenticodePkcs7Trust(pkcs7, 0, digest, anchors, certificates,
                policy, options.Online, instant, false);
        }
        try
        {
            Verify(options.Policy);
        }
        catch (PsignException currentFailure) when (allowTimestamp)
        {
            // Never use an unauthenticated signingTime or an unverified timestamp to backdate trust.
            try
            {
                Verify(options.Policy with { PreferTimestampSigningTime = true, RequireValidTimestamp = true });
            }
            catch (PsignException timestampFailure)
            {
                throw new PsignException($"{currentFailure.Message}; trusted timestamp verification also failed: {timestampFailure.Message}", timestampFailure);
            }
        }
    }

    private static void VerifyArtifactSigningTrust(
        byte[] bytes,
        VerifiedSignature signature,
        IReadOnlyList<string> expectedPublisherIds,
        IReadOnlyList<string> trustedCa)
    {
        if (trustedCa.Count == 0)
        {
            var publicPolicy = new ArtifactSigningPolicy
            {
                ExpectedPublisherIds = expectedPublisherIds,
                PrivateTrustRootFiles = [],
                RequireTimestamp = true,
            };
            TrustVerifyMsix.TrustVerifyMsixBytes(bytes, "msix", new TrustVerifyPeOptions { ArtifactSigning = publicPolicy });
            return;
        }

        var timestampedPolicy = new ArtifactSigningPolicy
        {
            ExpectedPublisherIds = expectedPublisherIds,
            PrivateTrustRootFiles = trustedCa,
            RequireTimestamp = true,
        };
        try
        {
            TrustVerifyMsix.TrustVerifyMsixBytes(bytes, "msix", new TrustVerifyPeOptions { ArtifactSigning = timestampedPolicy });
        }
        catch (PsignException timestampFailure)
        {
            var leaf = CertificateInfo.Parse(signature.SignerCertificate);
            var now = DateTimeOffset.UtcNow;
            if (now < leaf.NotBefore || now > leaf.NotAfter)
            {
                throw new PsignException(
                    $"Azure Artifact Signing certificate is not currently valid and timestamp verification failed: {timestampFailure.Message}",
                    timestampFailure);
            }

            var untimestampedPolicy = new ArtifactSigningPolicy
            {
                ExpectedPublisherIds = expectedPublisherIds,
                PrivateTrustRootFiles = trustedCa,
                RequireTimestamp = false,
            };
            TrustVerifyMsix.TrustVerifyMsixBytes(bytes, "msix", new TrustVerifyPeOptions { ArtifactSigning = untimestampedPolicy });
        }
    }

    private static void VerifyPinnedLeafFallback(VerifiedSignature signature, Exception standardTrustFailure)
    {
        var (pkcs7, digest, signerCertDer) = signature;
        var leaf = CertificateInfo.Parse(signerCertDer);
        var now = DateTimeOffset.UtcNow;

        var anchorCerts = new List<CertificateInfo> { leaf };
        var hasTerminalRoot = leaf.IsSelfIssued;
        if (!hasTerminalRoot)
        {
            try
            {
                var terminalRoot = TrustVerifyPe.Pkcs7SignedDataDerTerminalRoot(pkcs7);
                if (terminalRoot is not null && terminalRoot.IsSelfIssued)
                {
                    if (!string.Equals(terminalRoot.Sha256ThumbprintHex, leaf.Sha256ThumbprintHex, StringComparison.OrdinalIgnoreCase))
                        anchorCerts.Add(terminalRoot);
                    hasTerminalRoot = true;
                }
            }
            catch (PsignException)
            {
                hasTerminalRoot = false;
            }
        }

        if (hasTerminalRoot)
        {
            var anchors = AnchorStore.Empty();
            anchors.MergeCertThumbprints(anchorCerts);
            var options = new TrustVerifyPeOptions();
            void Verify(AuthenticodeTrustPolicy policy)
            {
                var instant = VerificationInstant.ResolveVerificationInstantForPkcs7WithTrust(
                    pkcs7, policy, null, anchors, anchorCerts, options.Online, false);
                if (instant < leaf.NotBefore || instant > leaf.NotAfter)
                    throw new PsignException("MSIX signer certificate is not valid at the verified signing time");
                TrustPkcs7.VerifyAuthenticodePkcs7Trust(
                    pkcs7, 0, digest, anchors, anchorCerts, policy, options.Online, instant, false);
            }

            try
            {
                Verify(options.Policy);
                return;
            }
            catch (PsignException currentFailure)
            {
                // If an explicitly pinned self-signed leaf is expired, only accept a timestamp anchored
                // in OS trust roots (never in an unverified embedded root).
                if (leaf.IsSelfIssued)
                {
                    try
                    {
                        var (osAnchors, osCerts) = SystemTrustMaterial();
                        osAnchors.MergeCertThumbprints([leaf]);
                        osCerts.Add(leaf);
                        var tsPolicy = options.Policy with { PreferTimestampSigningTime = true, RequireValidTimestamp = true };
                        var instant = VerificationInstant.ResolveVerificationInstantForPkcs7WithTrust(
                            pkcs7, tsPolicy, null, osAnchors, osCerts, options.Online, false);
                        if (instant < leaf.NotBefore || instant > leaf.NotAfter)
                            throw new PsignException("MSIX signer certificate is not valid at the verified signing time");
                        TrustPkcs7.VerifyAuthenticodePkcs7Trust(
                            pkcs7, 0, digest, osAnchors, osCerts, tsPolicy, options.Online, instant, false);
                        return;
                    }
                    catch (PsignException timestampFailure)
                    {
                        throw new PsignException(
                            $"{currentFailure.Message}; trusted timestamp verification also failed: {timestampFailure.Message}",
                            timestampFailure);
                    }
                }

                throw new PsignException(
                    $"{currentFailure.Message} (standard OS trust also failed: {standardTrustFailure.Message})",
                    currentFailure);
            }
        }

        // Leaf is issued by a private CA whose root is not embedded in the PKCS#7, and its exact
        // thumbprint matched the user's explicit pin. CMS signature and Code Signing EKU were already
        // verified; enforce current validity window so expired untimestamped certs are still rejected.
        if (now < leaf.NotBefore || now > leaf.NotAfter)
        {
            throw new PsignException(
                $"pinned MSIX signer certificate is not currently valid (not before {leaf.NotBefore:O}, not after {leaf.NotAfter:O}); standard trust failed: {standardTrustFailure.Message}",
                standardTrustFailure);
        }
    }

    private static (string Name, string Publisher) ReadValidatedManifestIdentity(byte[] bytes, bool requireHomebrewIdentity)
    {
        byte[] manifestBytes;
        using (var stream = new MemoryStream(bytes, writable: false))
        using (var archive = new ZipArchive(stream, ZipArchiveMode.Read, leaveOpen: false))
        {
            manifestBytes = ReadArchiveEntry(archive, "AppxManifest.xml", MaximumManifestBytes);
            _ = ReadArchiveEntry(archive, "AppxSignature.p7x", MaximumSignatureBytes);
        }

        using var manifestStream = new MemoryStream(manifestBytes, writable: false);
        using var reader = XmlReader.Create(manifestStream, new XmlReaderSettings
        {
            DtdProcessing = DtdProcessing.Prohibit,
            XmlResolver = null,
            MaxCharactersInDocument = MaximumManifestBytes,
        });
        var document = XDocument.Load(reader);
        var identity = document.Root?.Elements()
            .FirstOrDefault(element => element.Name.LocalName == "Identity")
            ?? throw new InvalidOperationException("Source AppxManifest.xml has no Identity element.");
        var name = (string?)identity.Attribute("Name")
            ?? throw new InvalidOperationException("Source MSIX identity has no Name.");
        var publisher = (string?)identity.Attribute("Publisher")
            ?? throw new InvalidOperationException("Source MSIX identity has no Publisher.");

        if (requireHomebrewIdentity && !string.Equals(name, ExpectedHomebrewIdentityName, StringComparison.Ordinal))
        {
            throw new InvalidOperationException(
                $"Homebrew source MSIX identity mismatch (expected {ExpectedHomebrewIdentityName}, found {name}).");
        }

        return (name, publisher);
    }

    private static (string SignerSubject, string SignerSha256Hex, string SignerSha1Hex, ArtifactSigningIdentity? ArtifactSigning)
        InspectSignerCertificate(byte[] der, string manifestPublisher, string? configuredPublisher)
    {
        X509Certificate2 certificate;
        try
        {
            certificate = LoadX509Certificate(der);
        }
        catch (CryptographicException ex)
        {
            throw new InvalidOperationException("MSIX signer certificate could not be parsed.", ex);
        }

        using (certificate)
        {
            var codeSigning = certificate.Extensions.OfType<X509EnhancedKeyUsageExtension>()
                .Any(extension => extension.EnhancedKeyUsages.Cast<Oid>().Any(oid => oid.Value == CodeSigningEkuOid));
            if (!codeSigning)
                throw new InvalidOperationException("MSIX signer lacks the Code Signing enhanced key usage.");

            var subject = certificate.Subject;
            if (!string.Equals(subject, manifestPublisher, StringComparison.OrdinalIgnoreCase))
                throw new InvalidOperationException("MSIX signer does not match the AppxManifest.xml publisher.");

            if (!string.IsNullOrWhiteSpace(configuredPublisher) &&
                !string.Equals(subject, configuredPublisher, StringComparison.OrdinalIgnoreCase))
            {
                throw new InvalidOperationException("MSIX signer does not match the configured publisher.");
            }

            var sha256Hex = Convert.ToHexString(SHA256.HashData(der)).ToLowerInvariant();
            var sha1Hex = Convert.ToHexString(SHA1.HashData(der)).ToLowerInvariant();
            var artifactSigning = ArtifactSigning.IdentityFromCertBytes(der);
            return (subject, sha256Hex, sha1Hex, artifactSigning);
        }
    }

    private static byte[] ExtractIndexFromVerifiedBytes(byte[] bytes)
    {
        using var stream = new MemoryStream(bytes, writable: false);
        using var archive = new ZipArchive(stream, ZipArchiveMode.Read, leaveOpen: false);
        return ReadArchiveEntry(archive, "Public/index.db", MaximumIndexBytes);
    }

    private static byte[] ReadArchiveEntry(ZipArchive archive, string name, long limit)
    {
        var entry = archive.GetEntry(name)
            ?? throw new InvalidOperationException($"MSIX signature verification failed: package is missing {name}.");
        if (entry.Length > limit)
            throw new InvalidOperationException($"Source MSIX member {name} exceeds the {limit}-byte limit.");
        using var input = entry.Open();
        using var output = new MemoryStream((int)Math.Min(entry.Length, int.MaxValue));
        CopyBounded(input, output, limit, $"Source MSIX member {name}");
        return output.ToArray();
    }

    internal static void CopyBounded(Stream input, Stream output, long limit, string description)
    {
        var buffer = new byte[64 * 1024];
        long total = 0;
        int read;
        while ((read = input.Read(buffer, 0, buffer.Length)) > 0)
        {
            total += read;
            if (total > limit)
                throw new InvalidOperationException($"{description} exceeds the {limit}-byte limit.");
            output.Write(buffer, 0, read);
        }
    }

    private static X509Certificate2 LoadX509Certificate(byte[] der)
    {
#if NET9_0_OR_GREATER
        return X509CertificateLoader.LoadCertificate(der);
#else
        return new X509Certificate2(der);
#endif
    }

    private static (AnchorStore Store, List<CertificateInfo> Certs) SystemTrustMaterial()
    {
        var certificates = new List<CertificateInfo>();
        foreach (var location in new[] { StoreLocation.LocalMachine, StoreLocation.CurrentUser })
        {
            using var store = new X509Store(StoreName.Root, location);
            try { store.Open(OpenFlags.ReadOnly | OpenFlags.OpenExistingOnly); }
            catch (CryptographicException) { continue; }
            foreach (var certificate in store.Certificates)
            {
                using (certificate)
                    certificates.Add(CertificateInfo.Parse(certificate.RawData));
            }
        }
        if (certificates.Count == 0)
            throw new PsignException("the operating-system root store is empty; supply --trusted-ca");
        var anchors = AnchorStore.Empty();
        anchors.MergeCertThumbprints(certificates);
        return (anchors, certificates);
    }
}
