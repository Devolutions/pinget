using System.Diagnostics;
using System.IO.Compression;
using System.Net;
using System.Net.Sockets;
using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using System.Text;
using System.Text.Json;
using Devolutions.Pinget.Core;
using Devolutions.Pinget.PowerShell.Engine;
using Devolutions.Pinget.PowerShell.Engine.PSObjects;
using Microsoft.Data.Sqlite;
using Pinget.Publisher;
using Xunit;

namespace Devolutions.Pinget.Core.Tests;

public sealed class SourcePinningTests
{
    private const string SamplePublisherId = "285218949.549339218.252840042.443064405";
    private const string PrivateTrustPrefix = "1.3.6.1.4.1.311.97.1.3.1.";
    private const string PublicTrustMarkerOid = "1.3.6.1.4.1.311.97.1.0";
    private const string PublicTrustPrefix = "1.3.6.1.4.1.311.97.";
    private const string PrivateTrustCiPolicyPrefix = "1.3.6.1.4.1.311.97.1.4.1.";

    // ── Normalization & validation ──

    [Fact]
    public void NormalizeCertThumbprint_AcceptsSha256AndSha1FormatsAndRejectsInvalid()
    {
        var sha256Upper = "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF";
        var sha256Lower = sha256Upper.ToLowerInvariant();
        var sha256Colons = string.Join(':', Enumerable.Range(0, 32).Select(i => sha256Upper.Substring(i * 2, 2)));
        Assert.Equal(sha256Lower, MsixSignatureVerification.NormalizeCertThumbprint($"  SHA256:{sha256Colons}  "));
        Assert.Equal(sha256Lower, MsixSignatureVerification.NormalizeCertThumbprint(sha256Upper.Insert(8, "-").Insert(17, " ")));

        var sha1Upper = "ABCDEF0123456789ABCDEF0123456789ABCDEF01";
        var sha1Lower = sha1Upper.ToLowerInvariant();
        Assert.Equal(sha1Lower, MsixSignatureVerification.NormalizeCertThumbprint($"sha1:{sha1Upper}"));
        Assert.Equal(sha1Lower, MsixSignatureVerification.NormalizeCertThumbprint(sha1Upper));

        // Algorithm prefix length mismatch
        Assert.Throws<InvalidOperationException>(() => MsixSignatureVerification.NormalizeCertThumbprint($"sha256:{sha1Upper}"));
        Assert.Throws<InvalidOperationException>(() => MsixSignatureVerification.NormalizeCertThumbprint($"sha1:{sha256Upper}"));

        // Wrong lengths, invalid characters, empty
        Assert.Throws<InvalidOperationException>(() => MsixSignatureVerification.NormalizeCertThumbprint(""));
        Assert.Throws<InvalidOperationException>(() => MsixSignatureVerification.NormalizeCertThumbprint("abcd"));
        Assert.Throws<InvalidOperationException>(() => MsixSignatureVerification.NormalizeCertThumbprint(new string('g', 64)));
    }

    [Fact]
    public void NormalizeArtifactSigningPublisherId_StripsPrefixesAndRejectsInvalidOids()
    {
        Assert.Equal(SamplePublisherId, MsixSignatureVerification.NormalizeArtifactSigningPublisherId(SamplePublisherId));
        Assert.Equal(SamplePublisherId, MsixSignatureVerification.NormalizeArtifactSigningPublisherId($"  1.3.6.1.4.1.311.97.{SamplePublisherId} "));
        Assert.Equal(SamplePublisherId, MsixSignatureVerification.NormalizeArtifactSigningPublisherId($"1.3.6.1.4.1.311.97.1.2.{SamplePublisherId}"));
        Assert.Equal(SamplePublisherId, MsixSignatureVerification.NormalizeArtifactSigningPublisherId($"1.3.6.1.4.1.311.97.1.3.1.{SamplePublisherId}"));

        // Reject public trust marker and CI policy OIDs
        Assert.Throws<InvalidOperationException>(() => MsixSignatureVerification.NormalizeArtifactSigningPublisherId(PublicTrustMarkerOid));
        Assert.Throws<InvalidOperationException>(() => MsixSignatureVerification.NormalizeArtifactSigningPublisherId($"{PrivateTrustCiPolicyPrefix}{SamplePublisherId}"));

        // Reject malformed segments
        Assert.Throws<InvalidOperationException>(() => MsixSignatureVerification.NormalizeArtifactSigningPublisherId(""));
        Assert.Throws<InvalidOperationException>(() => MsixSignatureVerification.NormalizeArtifactSigningPublisherId("123..456"));
        Assert.Throws<InvalidOperationException>(() => MsixSignatureVerification.NormalizeArtifactSigningPublisherId("+123.456"));
        Assert.Throws<InvalidOperationException>(() => MsixSignatureVerification.NormalizeArtifactSigningPublisherId("-123.456"));
        Assert.Throws<InvalidOperationException>(() => MsixSignatureVerification.NormalizeArtifactSigningPublisherId("123.abc"));
        Assert.Throws<InvalidOperationException>(() => MsixSignatureVerification.NormalizeArtifactSigningPublisherId(new string('1', 257)));
    }

    // ── SourceStore serialization & mirror metadata merge ──

    [Fact]
    public void SourceStore_RoundTripsSigningPinsAndDeserializesLegacyJson()
    {
        using var temp = new TempDirectory();
        var legacyJson = """
            {
              "sources": [
                {
                  "name": "legacy",
                  "kind": "PreIndexed",
                  "arg": "https://packages.example.test/cache",
                  "identifier": "legacy",
                  "trustLevel": "None",
                  "explicit": false,
                  "priority": 0
                }
              ]
            }
            """;
        File.WriteAllText(Path.Combine(temp.Path, "sources.json"), legacyJson);
        var loaded = SourceStoreManager.Load(temp.Path);
        var legacy = Assert.Single(loaded.Sources);
        Assert.Empty(legacy.CertThumbprints);
        Assert.Empty(legacy.ArtifactSigningPublisherIds);
        Assert.False(legacy.HasSigningPins);

        var thumb = new string('a', 64);
        legacy.CertThumbprints = [thumb];
        legacy.ArtifactSigningPublisherIds = [SamplePublisherId];
        Assert.True(legacy.HasSigningPins);
        SourceStoreManager.Save(loaded, temp.Path);

        var reloaded = SourceStoreManager.Load(temp.Path);
        var pinned = Assert.Single(reloaded.Sources);
        Assert.Equal([thumb], pinned.CertThumbprints);
        Assert.Equal([SamplePublisherId], pinned.ArtifactSigningPublisherIds);
        Assert.True(pinned.HasSigningPins);
    }

    [Fact]
    public void MergeSourceCacheMetadata_PreservesSigningPinsAcrossMirrorRefreshes()
    {
        var thumb = new string('b', 64);
        var prior = new SourceStore
        {
            Sources =
            [
                new SourceRecord
                {
                    Name = "corp",
                    Kind = SourceKind.PreIndexed,
                    Arg = "https://packages.example.test/cache/",
                    Identifier = "Corp.Id",
                    Publisher = "CN=Corp",
                    TrustedCa = ["C:\\certs\\root.cer"],
                    CertThumbprints = [thumb],
                    ArtifactSigningPublisherIds = [SamplePublisherId],
                    ETag = "\"etag-1\"",
                },
                new SourceRecord
                {
                    Name = "renamed-id",
                    Kind = SourceKind.PreIndexed,
                    Arg = "https://other.example.test/cache",
                    Identifier = "Old.Id",
                    CertThumbprints = [new string('c', 40)],
                },
            ],
        };

        var target = new SourceStore
        {
            Sources =
            [
                new SourceRecord
                {
                    Name = "corp",
                    Kind = SourceKind.PreIndexed,
                    Arg = "https://packages.example.test/cache",
                    Identifier = "Corp.Id",
                },
                new SourceRecord
                {
                    Name = "renamed-id",
                    Kind = SourceKind.PreIndexed,
                    Arg = "https://other.example.test/cache/",
                    Identifier = "New.Id",
                },
                new SourceRecord
                {
                    Name = "corp",
                    Kind = SourceKind.PreIndexed,
                    Arg = "https://different-url.example.test/cache",
                    Identifier = "Corp.Id",
                },
            ],
        };

        SourceStoreManager.MergeSourceCacheMetadata(target, prior);

        // Matched by Identifier + Arg
        Assert.Equal("CN=Corp", target.Sources[0].Publisher);
        Assert.Equal(["C:\\certs\\root.cer"], target.Sources[0].TrustedCa);
        Assert.Equal([thumb], target.Sources[0].CertThumbprints);
        Assert.Equal([SamplePublisherId], target.Sources[0].ArtifactSigningPublisherIds);

        // Matched by Name + Arg
        Assert.Equal([new string('c', 40)], target.Sources[1].CertThumbprints);

        // Different Arg must NOT inherit pins
        Assert.False(target.Sources[2].HasSigningPins);
    }

    // ── PreIndexed certificate thumbprint pinning ──

    [Fact]
    public void PreIndexedSource_CertThumbprintPin_AcceptsMatchingAndRejectsMismatchUnsignedTamperedExpired()
    {
        using var temp = new TempDirectory();

        // 1) Self-signed MSIX works WITHOUT --trusted-ca for both SHA-256 and SHA-1 (formatted with prefix/colons/uppercase)
        var (selfPfx, selfCert, selfPassword, selfSha256, selfSha1) = CreateSelfSignedCodeSigningCert(temp.Path, "CN=Self Signed Source");
        var selfMsixPath = BuildSignedMsix(temp.Path, "self-signed.msix", "Pinget.TestSource", "CN=Self Signed Source", selfPfx, selfPassword);
        var selfMsixBytes = File.ReadAllBytes(selfMsixPath);

        var formattedSha256 = "SHA256:" + string.Join(':', Enumerable.Range(0, 32).Select(i => selfSha256.ToUpperInvariant().Substring(i * 2, 2)));
        var formattedSha1 = "sha1:" + selfSha1.ToUpperInvariant().Insert(20, "-");

        using (var server = new StubBinaryServer(path => path == "/source2.msix" ? (200, selfMsixBytes) : (404, [])))
        {
            var sha256Source = new SourceRecord
            {
                Name = "pinned-sha256",
                Kind = SourceKind.PreIndexed,
                Arg = server.Url,
                Identifier = "pinned-sha256",
                CertThumbprints = [MsixSignatureVerification.NormalizeCertThumbprint(formattedSha256)],
            };
            using var client = new HttpClient();
            var detail = PreIndexedSource.Update(client, sha256Source, temp.Path);
            Assert.Contains("verified", detail, StringComparison.OrdinalIgnoreCase);
            Assert.True(File.Exists(PreIndexedSource.IndexPath(sha256Source, temp.Path)));

            var sha1Source = new SourceRecord
            {
                Name = "pinned-sha1",
                Kind = SourceKind.PreIndexed,
                Arg = server.Url,
                Identifier = "pinned-sha1",
                CertThumbprints = [MsixSignatureVerification.NormalizeCertThumbprint(formattedSha1)],
            };
            _ = PreIndexedSource.Update(client, sha1Source, temp.Path);
            Assert.True(File.Exists(PreIndexedSource.IndexPath(sha1Source, temp.Path)));

            // Also works with explicit --trusted-ca
            var withCaSource = new SourceRecord
            {
                Name = "pinned-with-ca",
                Kind = SourceKind.PreIndexed,
                Arg = server.Url,
                Identifier = "pinned-with-ca",
                CertThumbprints = [selfSha256],
                TrustedCa = [selfCert],
            };
            _ = PreIndexedSource.Update(client, withCaSource, temp.Path);
            Assert.True(File.Exists(PreIndexedSource.IndexPath(withCaSource, temp.Path)));

            // Rejects wrong thumbprint
            var wrongThumbSource = new SourceRecord
            {
                Name = "wrong-thumb",
                Kind = SourceKind.PreIndexed,
                Arg = server.Url,
                Identifier = "wrong-thumb",
                CertThumbprints = [new string('f', 64)],
            };
            var mismatchErr = Assert.Throws<InvalidOperationException>(() => PreIndexedSource.Update(client, wrongThumbSource, temp.Path));
            Assert.Contains("thumbprint", mismatchErr.Message, StringComparison.OrdinalIgnoreCase);
            Assert.False(File.Exists(PreIndexedSource.IndexPath(wrongThumbSource, temp.Path)));
        }

        // 2) Unsigned source2.msix returning 200 OK fails immediately and does NOT fall back to source.msix
        var unsignedMsixPath = BuildUnsignedMsix(temp.Path, "unsigned.msix", "Pinget.TestSource", "CN=Self Signed Source");
        var unsignedBytes = File.ReadAllBytes(unsignedMsixPath);
        var requestedPaths = new List<string>();
        using (var server = new StubBinaryServer(path =>
        {
            requestedPaths.Add(path);
            return path switch
            {
                "/source2.msix" => (200, unsignedBytes),
                "/source.msix" => (200, selfMsixBytes),
                _ => (404, []),
            };
        }))
        {
            var source = new SourceRecord
            {
                Name = "no-fallback",
                Kind = SourceKind.PreIndexed,
                Arg = server.Url,
                Identifier = "no-fallback",
                CertThumbprints = [selfSha256],
            };
            using var client = new HttpClient();
            Assert.Throws<InvalidOperationException>(() => PreIndexedSource.Update(client, source, temp.Path));
            Assert.Equal(["/source2.msix"], requestedPaths);
        }

        // 3) Tampered MSIX rejected
        var tamperedPath = Path.Combine(temp.Path, "tampered.msix");
        File.Copy(selfMsixPath, tamperedPath);
        using (var archive = ZipFile.Open(tamperedPath, ZipArchiveMode.Update))
        {
            archive.GetEntry("Public/index.db")!.Delete();
            using var entryStream = archive.CreateEntry("Public/index.db").Open();
            entryStream.Write("tampered"u8);
        }
        var tamperedSource = new SourceRecord
        {
            Name = "tampered",
            Kind = SourceKind.PreIndexed,
            Arg = "https://example.test",
            Identifier = "tampered",
            CertThumbprints = [selfSha256],
        };
        Assert.Throws<InvalidOperationException>(() =>
            MsixSignatureVerification.VerifySourceMsix(tamperedPath, File.ReadAllBytes(tamperedPath), tamperedSource));

        // 4) Expired untimestamped cert rejected even when thumbprint matches
        var expiredPath = SignatureFixture("expired.msix");
        var expiredBytes = File.ReadAllBytes(expiredPath);
        var expiredSig = MsixSignatureVerification.VerifyDigestsAndSignature(expiredBytes);
        var expiredSha256 = Convert.ToHexString(SHA256.HashData(expiredSig.SignerCertificate)).ToLowerInvariant();
        var expiredSource = new SourceRecord
        {
            Name = "expired-pinned",
            Kind = SourceKind.PreIndexed,
            Arg = "https://example.test",
            Identifier = "expired-pinned",
            CertThumbprints = [expiredSha256],
        };
        Assert.Throws<InvalidOperationException>(() =>
            MsixSignatureVerification.VerifySourceMsix(expiredPath, expiredBytes, expiredSource));
    }

    // ── PreIndexed Azure Artifact Signing publisher ID pinning ──

    [Fact]
    public void PreIndexedSource_ArtifactSigningPublisherIdPin_EnforcesPublisherEkuAndTrust()
    {
        using var temp = new TempDirectory();

        var (caCertPath, leafPfxPath, leafPassword) = CreatePrivateTrustArtifactSigningChain(
            temp.Path,
            "CN=Pinget Private Trust Root",
            "CN=Pinget Private Trust Signer",
            $"{PrivateTrustPrefix}{SamplePublisherId}",
            filePrefix: "as-valid");
        var validMsixPath = BuildSignedMsix(temp.Path, "as-valid.msix", "Pinget.TestSource", "CN=Pinget Private Trust Signer", leafPfxPath, leafPassword);
        var validBytes = File.ReadAllBytes(validMsixPath);

        // Accepts matching Private Trust Artifact Signing cert with --trusted-ca
        var matchingSource = new SourceRecord
        {
            Name = "as-source",
            Kind = SourceKind.PreIndexed,
            Arg = "https://example.test",
            Identifier = "as-source",
            ArtifactSigningPublisherIds = [SamplePublisherId],
            TrustedCa = [caCertPath],
        };
        var verified = MsixSignatureVerification.VerifySourceMsix(validMsixPath, validBytes, matchingSource);
        Assert.NotNull(verified.ArtifactSigning);
        Assert.Equal(SamplePublisherId, verified.ArtifactSigning!.PublisherId);
        Assert.True(verified.IndexBytes.AsSpan().StartsWith("SQLite format 3"u8));

        // Rejects wrong publisher ID
        var wrongIdSource = matchingSource with { ArtifactSigningPublisherIds = ["999.888.777.666"] };
        var wrongIdErr = Assert.Throws<InvalidOperationException>(() =>
            MsixSignatureVerification.VerifySourceMsix(validMsixPath, validBytes, wrongIdSource));
        Assert.Contains("does not match any pinned publisher ID", wrongIdErr.Message, StringComparison.OrdinalIgnoreCase);

        // Rejects Private Trust without --trusted-ca
        var noCaSource = matchingSource with { TrustedCa = [] };
        Assert.Throws<InvalidOperationException>(() =>
            MsixSignatureVerification.VerifySourceMsix(validMsixPath, validBytes, noCaSource));

        // Rejects Private Trust CI Policy EKU
        var (ciCaPath, ciLeafPfx, ciPassword) = CreatePrivateTrustArtifactSigningChain(
            temp.Path,
            "CN=Pinget CI Root",
            "CN=Pinget CI Signer",
            $"{PrivateTrustCiPolicyPrefix}{SamplePublisherId}",
            filePrefix: "as-ci");
        var ciMsixPath = BuildSignedMsix(temp.Path, "as-ci.msix", "Pinget.TestSource", "CN=Pinget CI Signer", ciLeafPfx, ciPassword);
        var ciSource = matchingSource with { TrustedCa = [ciCaPath] };
        var ciErr = Assert.Throws<InvalidOperationException>(() =>
            MsixSignatureVerification.VerifySourceMsix(ciMsixPath, File.ReadAllBytes(ciMsixPath), ciSource));
        Assert.Contains("CI Policy", ciErr.Message, StringComparison.OrdinalIgnoreCase);

        // Rejects non-Artifact-Signing cert
        var regularPath = SignatureFixture("signed.msix");
        var regularSource = matchingSource with { TrustedCa = [SignatureFixture("root.cer")] };
        var regularErr = Assert.Throws<InvalidOperationException>(() =>
            MsixSignatureVerification.VerifySourceMsix(regularPath, File.ReadAllBytes(regularPath), regularSource));
        Assert.Contains("not an Azure Artifact Signing certificate", regularErr.Message, StringComparison.OrdinalIgnoreCase);

        // Rejects Public Trust Artifact Signing cert not chained to Microsoft Identity Verification Root CA 2020
        var (_, fakePublicPfx, fakePublicPassword) = CreatePrivateTrustArtifactSigningChain(
            temp.Path,
            "CN=Fake Public Trust Root",
            "CN=Fake Public Trust Signer",
            $"{PublicTrustPrefix}{SamplePublisherId}",
            extraEkus: [PublicTrustMarkerOid],
            filePrefix: "as-fake-pub");
        var fakePublicMsix = BuildSignedMsix(temp.Path, "as-fake-pub.msix", "Pinget.TestSource", "CN=Fake Public Trust Signer", fakePublicPfx, fakePublicPassword);
        var fakePublicSource = matchingSource with { TrustedCa = [] };
        Assert.Throws<InvalidOperationException>(() =>
            MsixSignatureVerification.VerifySourceMsix(fakePublicMsix, File.ReadAllBytes(fakePublicMsix), fakePublicSource));

        // Rejects wrong CA root in --trusted-ca
        var wrongCaSource = matchingSource with { TrustedCa = [SignatureFixture("unrelated-root.cer")] };
        Assert.Throws<InvalidOperationException>(() =>
            MsixSignatureVerification.VerifySourceMsix(validMsixPath, validBytes, wrongCaSource));
    }

    // ── source add --auto-pin ──

    [Fact]
    public void AddSourceAutoPin_RegularTrustedCert_PinsSha256AndCachesVerifiedIndex()
    {
        using var temp = new TempDirectory();
        var signedPath = SignatureFixture("signed.msix");
        var signedBytes = File.ReadAllBytes(signedPath);
        var rootCer = SignatureFixture("root.cer");
        var expectedSha256 = Convert.ToHexString(SHA256.HashData(
            MsixSignatureVerification.VerifyDigestsAndSignature(signedBytes).SignerCertificate)).ToLowerInvariant();

        using var server = new StubBinaryServer(path => path == "/source2.msix" ? (200, signedBytes) : (404, []));
        var appRoot = Path.Combine(temp.Path, "app");
        using var repo = Repository.Open(new RepositoryOptions { AppRoot = appRoot, SourceMode = SourceMode.Private });

        var result = repo.AddSourceUnvalidated(
            "auto-regular",
            server.Url,
            SourceKind.PreIndexed,
            "None",
            explicitSource: false,
            priority: 0,
            new SourceSigningPinOptions
            {
                AutoPin = true,
                TrustedCa = [rootCer],
            });

        Assert.NotNull(result);
        Assert.Equal(SourceSigningPinKind.CertificateSha256, result!.PinKind);
        Assert.Equal(expectedSha256, result.PinValue);
        Assert.Null(result.ArtifactSigningPublisherId);

        var source = Assert.Single(repo.ListSources(), s => s.Name == "auto-regular");
        Assert.Equal([expectedSha256], source.CertThumbprints);
        Assert.Empty(source.ArtifactSigningPublisherIds);
        Assert.True(File.Exists(PreIndexedSource.IndexPath(source, appRoot)));
    }

    [Fact]
    public void AddSourceAutoPin_ArtifactSigningPrivateTrust_PinsPublisherIdAndCachesIndex()
    {
        using var temp = new TempDirectory();
        var (caCertPath, leafPfxPath, leafPassword) = CreatePrivateTrustArtifactSigningChain(
            temp.Path,
            "CN=Pinget AutoPin Root",
            "CN=Pinget AutoPin Signer",
            $"{PrivateTrustPrefix}{SamplePublisherId}",
            filePrefix: "autopin-as");
        var msixPath = BuildSignedMsix(temp.Path, "autopin-as.msix", "Pinget.TestSource", "CN=Pinget AutoPin Signer", leafPfxPath, leafPassword);
        var msixBytes = File.ReadAllBytes(msixPath);

        using var server = new StubBinaryServer(path => path == "/source2.msix" ? (200, msixBytes) : (404, []));
        var appRoot = Path.Combine(temp.Path, "app");
        using var repo = Repository.Open(new RepositoryOptions { AppRoot = appRoot, SourceMode = SourceMode.Private });

        var result = repo.AddSourceUnvalidated(
            "auto-as",
            server.Url,
            SourceKind.PreIndexed,
            "None",
            explicitSource: false,
            priority: 0,
            new SourceSigningPinOptions
            {
                AutoPin = true,
                TrustedCa = [caCertPath],
            });

        Assert.NotNull(result);
        Assert.Equal(SourceSigningPinKind.ArtifactSigningPublisherId, result!.PinKind);
        Assert.Equal(SamplePublisherId, result.PinValue);
        Assert.Equal(SamplePublisherId, result.ArtifactSigningPublisherId);

        var source = Assert.Single(repo.ListSources(), s => s.Name == "auto-as");
        Assert.Equal([SamplePublisherId], source.ArtifactSigningPublisherIds);
        Assert.Empty(source.CertThumbprints);
        Assert.True(File.Exists(PreIndexedSource.IndexPath(source, appRoot)));
    }

    [Fact]
    public void AddSourceAutoPin_UntrustedCertWithoutTrustedCa_FailsClosedWithoutAddingSource()
    {
        using var temp = new TempDirectory();
        var (selfPfx, _, selfPassword, selfSha256, _) = CreateSelfSignedCodeSigningCert(temp.Path, "CN=Untrusted Self Signed");
        var msixPath = BuildSignedMsix(temp.Path, "untrusted.msix", "Pinget.TestSource", "CN=Untrusted Self Signed", selfPfx, selfPassword);
        var msixBytes = File.ReadAllBytes(msixPath);

        using var server = new StubBinaryServer(path => path == "/source2.msix" ? (200, msixBytes) : (404, []));
        var appRoot = Path.Combine(temp.Path, "app");
        using var repo = Repository.Open(new RepositoryOptions { AppRoot = appRoot, SourceMode = SourceMode.Private });

        var error = Assert.Throws<InvalidOperationException>(() => repo.AddSourceUnvalidated(
            "untrusted-auto",
            server.Url,
            SourceKind.PreIndexed,
            "None",
            explicitSource: false,
            priority: 0,
            new SourceSigningPinOptions { AutoPin = true }));

        Assert.Contains("--trusted-ca", error.Message, StringComparison.Ordinal);
        Assert.Contains(selfSha256, error.Message, StringComparison.Ordinal);
        Assert.DoesNotContain(repo.ListSources(), s => s.Name == "untrusted-auto");
    }

    [Fact]
    public void AddSource_RejectsAutoPinOnRestAndConflictingPinFlags()
    {
        using var temp = new TempDirectory();
        using var repo = Repository.Open(new RepositoryOptions { AppRoot = temp.Path, SourceMode = SourceMode.Private });

        Assert.Throws<InvalidOperationException>(() => repo.AddSource(
            "rest-pinned",
            "https://rest.example.test/api",
            SourceKind.Rest,
            "None",
            explicitSource: false,
            priority: 0,
            new SourceSigningPinOptions { AutoPin = true }));

        Assert.Throws<InvalidOperationException>(() => repo.AddSource(
            "conflict",
            "https://preindexed.example.test/cache",
            SourceKind.PreIndexed,
            "None",
            explicitSource: false,
            priority: 0,
            new SourceSigningPinOptions
            {
                AutoPin = true,
                CertThumbprints = [new string('a', 64)],
            }));

        Assert.Throws<InvalidOperationException>(() => repo.AddSource(
            "conflict-as",
            "https://preindexed.example.test/cache",
            SourceKind.PreIndexed,
            "None",
            explicitSource: false,
            priority: 0,
            new SourceSigningPinOptions
            {
                AutoPin = true,
                ArtifactSigningPublisherIds = [SamplePublisherId],
            }));
    }

    // ── source edit & CLI source export & PowerShell ──

    [Fact]
    public void EditSource_SettingUpdatingAutoPinningAndClearingPins_ClearsCachedValidators()
    {
        using var temp = new TempDirectory();
        var signedBytes = File.ReadAllBytes(SignatureFixture("signed.msix"));
        var rootCer = SignatureFixture("root.cer");
        using var server = new StubBinaryServer(path => path == "/source2.msix" ? (200, signedBytes) : (404, []));
        var appRoot = Path.Combine(temp.Path, "app");

        using var repo = Repository.Open(new RepositoryOptions { AppRoot = appRoot, SourceMode = SourceMode.Private });
        repo.AddSourceUnvalidated("editable", server.Url, SourceKind.PreIndexed);

        // Seed cached HTTP validators on disk
        var store = SourceStoreManager.Load(appRoot);
        var seeded = Assert.Single(store.Sources, s => s.Name == "editable");
        seeded.ETag = "\"etag-1\"";
        seeded.LastModified = "Wed, 21 Oct 2015 07:28:00 GMT";
        seeded.SourceVersion = "1.0.0";
        SourceStoreManager.Save(store, appRoot);

        using var reopened = Repository.Open(new RepositoryOptions { AppRoot = appRoot, SourceMode = SourceMode.Private });

        // Setting explicit pins clears cached validators
        _ = reopened.EditSource("editable", signingPins: new SourceSigningPinOptions
        {
            CertThumbprints = [new string('a', 64)],
        });
        var afterSet = Assert.Single(reopened.ListSources(), s => s.Name == "editable");
        Assert.Equal([new string('a', 64)], afterSet.CertThumbprints);
        Assert.Null(afterSet.ETag);
        Assert.Null(afterSet.LastModified);
        Assert.Null(afterSet.SourceVersion);

        // Auto-pin on edit replaces pins and clears validators
        afterSet.ETag = "\"etag-2\"";
        afterSet.SourceVersion = "2.0.0";
        var pinResult = reopened.EditSource("editable", signingPins: new SourceSigningPinOptions
        {
            AutoPin = true,
            TrustedCa = [rootCer],
        });
        Assert.NotNull(pinResult);
        Assert.Equal(SourceSigningPinKind.CertificateSha256, pinResult!.PinKind);
        var afterAutoPin = Assert.Single(reopened.ListSources(), s => s.Name == "editable");
        Assert.Equal([pinResult.PinValue], afterAutoPin.CertThumbprints);
        Assert.Null(afterAutoPin.ETag);
        Assert.Null(afterAutoPin.SourceVersion);

        // Clear pins clears CertThumbprints, ArtifactSigningPublisherIds, Publisher, TrustedCa, and validators
        afterAutoPin.ETag = "\"etag-3\"";
        _ = reopened.EditSource("editable", clearSigningPins: true);
        var afterClear = Assert.Single(reopened.ListSources(), s => s.Name == "editable");
        Assert.False(afterClear.HasSigningPins);
        Assert.Null(afterClear.ETag);

        // Reject combining clearSigningPins with pin options
        Assert.Throws<InvalidOperationException>(() => reopened.EditSource(
            "editable",
            signingPins: new SourceSigningPinOptions { CertThumbprints = [new string('b', 64)] },
            clearSigningPins: true));

        // Reject pin edits on Rest source
        Assert.Throws<InvalidOperationException>(() => reopened.EditSource(
            "msstore",
            signingPins: new SourceSigningPinOptions { CertThumbprints = [new string('b', 64)] }));
    }

    [Fact]
    public void Cli_SourceAddEditExport_IncludesAndOmitsSigningPinsCleanly()
    {
        using var temp = new TempDirectory();
        var appRoot = Path.Combine(temp.Path, "cli-app");
        var thumb = new string('d', 64);

        var addRun = RunCli(
            appRoot,
            "source", "add",
            "--name", "corp",
            "--arg", "https://packages.example.test/cache",
            "--type", "Microsoft.PreIndexed.Package",
            "--cert-thumbprint", $"SHA256:{thumb.ToUpperInvariant()}",
            "--artifact-signing-publisher-id", $"1.3.6.1.4.1.311.97.{SamplePublisherId}");
        Assert.True(addRun.ExitCode == 0, addRun.Stderr);

        var exportRun = RunCli(appRoot, "source", "export");
        Assert.True(exportRun.ExitCode == 0, exportRun.Stderr);
        using (var doc = JsonDocument.Parse(exportRun.Stdout))
        {
            var sources = doc.RootElement.GetProperty("Sources").EnumerateArray().ToList();
            var corp = Assert.Single(sources, s => s.GetProperty("Name").GetString() == "corp");
            Assert.Equal(thumb, Assert.Single(corp.GetProperty("CertThumbprints").EnumerateArray()).GetString());
            Assert.Equal(SamplePublisherId, Assert.Single(corp.GetProperty("ArtifactSigningPublisherIds").EnumerateArray()).GetString());

            // Unpinned default source omits pinning keys
            var winget = Assert.Single(sources, s => s.GetProperty("Name").GetString() == "winget");
            Assert.False(winget.TryGetProperty("CertThumbprints", out _));
            Assert.False(winget.TryGetProperty("ArtifactSigningPublisherIds", out _));
            Assert.False(winget.TryGetProperty("Publisher", out _));
            Assert.False(winget.TryGetProperty("TrustedCa", out _));
        }

        var clearRun = RunCli(appRoot, "source", "edit", "--name", "corp", "--clear-signing-pins");
        Assert.True(clearRun.ExitCode == 0, clearRun.Stderr);

        var exportAfterClear = RunCli(appRoot, "source", "export");
        Assert.True(exportAfterClear.ExitCode == 0, exportAfterClear.Stderr);
        using (var doc = JsonDocument.Parse(exportAfterClear.Stdout))
        {
            var corp = Assert.Single(doc.RootElement.GetProperty("Sources").EnumerateArray(), s => s.GetProperty("Name").GetString() == "corp");
            Assert.False(corp.TryGetProperty("CertThumbprints", out _));
            Assert.False(corp.TryGetProperty("ArtifactSigningPublisherIds", out _));
        }

        // Alias flags on source edit
        var aliasThumb = new string('e', 64);
        var aliasEditRun = RunCli(
            appRoot,
            "source", "edit",
            "--name", "corp",
            "--pin-cert-thumbprint", aliasThumb,
            "--pin-publisher-id", SamplePublisherId);
        Assert.True(aliasEditRun.ExitCode == 0, aliasEditRun.Stderr);
        var exportAfterAlias = RunCli(appRoot, "source", "export");
        Assert.True(exportAfterAlias.ExitCode == 0, exportAfterAlias.Stderr);
        using (var doc = JsonDocument.Parse(exportAfterAlias.Stdout))
        {
            var corp = Assert.Single(doc.RootElement.GetProperty("Sources").EnumerateArray(), s => s.GetProperty("Name").GetString() == "corp");
            Assert.Equal(aliasThumb, Assert.Single(corp.GetProperty("CertThumbprints").EnumerateArray()).GetString());
            Assert.Equal(SamplePublisherId, Assert.Single(corp.GetProperty("ArtifactSigningPublisherIds").EnumerateArray()).GetString());
        }

        // source edit without any edit flag fails
        var emptyEditRun = RunCli(appRoot, "source", "edit", "--name", "corp");
        Assert.NotEqual(0, emptyEditRun.ExitCode);
    }

    [Fact]
    public void PowerShellEngine_AddSourceWithPins_RoundTripsOnPSSourceResult()
    {
        using var temp = new TempDirectory();
        var thumb = new string('e', 64);
        using var client = PingetClient.Open(new RepositoryOptions
        {
            AppRoot = Path.Combine(temp.Path, "ps-app"),
            SourceMode = SourceMode.Private,
        });

        client.AddSource(
            "corp-ps",
            "https://packages.example.test/cache",
            "Microsoft.PreIndexed.Package",
            PSSourceTrustLevel.Default,
            explicitSource: false,
            priority: 0,
            certThumbprints: [$"sha256:{thumb.ToUpperInvariant()}"],
            artifactSigningPublisherIds: [SamplePublisherId]);

        var listed = Assert.Single(client.GetSources("corp-ps").Items);
        Assert.Equal([thumb], listed.CertThumbprints);
        Assert.Equal([SamplePublisherId], listed.ArtifactSigningPublisherIds);
    }

    // ── HomebrewPreIndexed with thumbprint & Artifact Signing publisher ID pins ──

    [Fact]
    public void HomebrewVerifyMsix_EnforcesThumbprintAndArtifactSigningPublisherIdPins()
    {
        using var temp = new TempDirectory();

        // 1) Thumbprint pin on signed.msix fixture (identity = Pinget.HomebrewSource)
        var signedPath = SignatureFixture("signed.msix");
        var rootCer = SignatureFixture("root.cer");
        var sig = MsixSignatureVerification.VerifyDigestsAndSignature(signedPath);
        var sha256 = Convert.ToHexString(SHA256.HashData(sig.SignerCertificate)).ToLowerInvariant();

        var thumbSource = new SourceRecord
        {
            Name = "homebrew",
            Kind = SourceKind.HomebrewPreIndexed,
            Arg = "https://packages.example.test/brew",
            Identifier = "homebrew",
            Publisher = "CN=Pinget Signer",
            TrustedCa = [rootCer],
            CertThumbprints = [sha256],
        };
        var index = HomebrewPreIndexedSource.VerifyMsix(signedPath, thumbSource);
        Assert.True(index.AsSpan().StartsWith("SQLite format 3"u8));

        var badThumbSource = thumbSource with { CertThumbprints = [new string('0', 64)] };
        Assert.Throws<InvalidOperationException>(() => HomebrewPreIndexedSource.VerifyMsix(signedPath, badThumbSource));

        // 2) Artifact Signing publisher ID pin on Homebrew MSIX (identity = Pinget.HomebrewSource)
        var (caCertPath, leafPfxPath, leafPassword) = CreatePrivateTrustArtifactSigningChain(
            temp.Path,
            "CN=Homebrew AS Root",
            "CN=Homebrew AS Signer",
            $"{PrivateTrustPrefix}{SamplePublisherId}",
            filePrefix: "hb-as");
        var brewMsix = BuildSignedMsix(temp.Path, "brew.msix", "Pinget.HomebrewSource", "CN=Homebrew AS Signer", leafPfxPath, leafPassword);

        var brewAsSource = new SourceRecord
        {
            Name = "homebrew-as",
            Kind = SourceKind.HomebrewPreIndexed,
            Arg = "https://packages.example.test/brew",
            Identifier = "homebrew-as",
            Publisher = "CN=Homebrew AS Signer",
            TrustedCa = [caCertPath],
            ArtifactSigningPublisherIds = [SamplePublisherId],
        };
        var brewIndex = HomebrewPreIndexedSource.VerifyMsix(brewMsix, brewAsSource);
        Assert.True(brewIndex.AsSpan().StartsWith("SQLite format 3"u8));

        var wrongBrewAsSource = brewAsSource with { ArtifactSigningPublisherIds = ["1.2.3.4"] };
        Assert.Throws<InvalidOperationException>(() => HomebrewPreIndexedSource.VerifyMsix(brewMsix, wrongBrewAsSource));
    }

    // ── Helpers ──

    private static string SignatureFixture(string name) =>
        Path.Combine(AppContext.BaseDirectory, "Fixtures", "Signatures", name);

    private static (string PfxPath, string CertPath, string Password, string Sha256Hex, string Sha1Hex)
        CreateSelfSignedCodeSigningCert(string directory, string subject, string filePrefix = "self")
    {
        const string password = "test-pfx-password";
        using var rsa = RSA.Create(2048);
        var request = new CertificateRequest(subject, rsa, HashAlgorithmName.SHA256, RSASignaturePadding.Pkcs1);
        request.CertificateExtensions.Add(new X509BasicConstraintsExtension(false, false, 0, true));
        request.CertificateExtensions.Add(new X509KeyUsageExtension(X509KeyUsageFlags.DigitalSignature, true));
        request.CertificateExtensions.Add(new X509EnhancedKeyUsageExtension(new OidCollection { new("1.3.6.1.5.5.7.3.3") }, false));
        using var cert = request.CreateSelfSigned(DateTimeOffset.UtcNow.AddDays(-1), DateTimeOffset.UtcNow.AddDays(30));

        var pfxPath = Path.Combine(directory, $"{filePrefix}.pfx");
        var certPath = Path.Combine(directory, $"{filePrefix}.cer");
        var raw = cert.Export(X509ContentType.Cert);
        File.WriteAllBytes(pfxPath, cert.Export(X509ContentType.Pfx, password));
        File.WriteAllBytes(certPath, raw);
        var sha256 = Convert.ToHexString(SHA256.HashData(raw)).ToLowerInvariant();
        var sha1 = Convert.ToHexString(SHA1.HashData(raw)).ToLowerInvariant();
        return (pfxPath, certPath, password, sha256, sha1);
    }

    private static (string CaCertPath, string LeafPfxPath, string Password) CreatePrivateTrustArtifactSigningChain(
        string directory,
        string caSubject,
        string leafSubject,
        string artifactSigningEkuOid,
        IReadOnlyList<string>? extraEkus = null,
        string filePrefix = "as")
    {
        const string password = "test-pfx-password";
        var now = DateTimeOffset.UtcNow;

        using var caKey = RSA.Create(2048);
        var caReq = new CertificateRequest(caSubject, caKey, HashAlgorithmName.SHA256, RSASignaturePadding.Pkcs1);
        caReq.CertificateExtensions.Add(new X509BasicConstraintsExtension(true, false, 0, true));
        caReq.CertificateExtensions.Add(new X509KeyUsageExtension(X509KeyUsageFlags.KeyCertSign | X509KeyUsageFlags.CrlSign, true));
        caReq.CertificateExtensions.Add(new X509SubjectKeyIdentifierExtension(caReq.PublicKey, false));
        using var caCert = caReq.CreateSelfSigned(now.AddDays(-2), now.AddDays(60));

        using var leafKey = RSA.Create(2048);
        var leafReq = new CertificateRequest(leafSubject, leafKey, HashAlgorithmName.SHA256, RSASignaturePadding.Pkcs1);
        leafReq.CertificateExtensions.Add(new X509BasicConstraintsExtension(false, false, 0, true));
        leafReq.CertificateExtensions.Add(new X509KeyUsageExtension(X509KeyUsageFlags.DigitalSignature, true));
        var ekus = new OidCollection { new("1.3.6.1.5.5.7.3.3"), new(artifactSigningEkuOid) };
        if (extraEkus is not null)
        {
            foreach (var extra in extraEkus)
                ekus.Add(new Oid(extra));
        }
        leafReq.CertificateExtensions.Add(new X509EnhancedKeyUsageExtension(ekus, false));
        leafReq.CertificateExtensions.Add(new X509SubjectKeyIdentifierExtension(leafReq.PublicKey, false));
        leafReq.CertificateExtensions.Add(X509AuthorityKeyIdentifierExtension.CreateFromCertificate(caCert, includeKeyIdentifier: true, includeIssuerAndSerial: false));

        var serial = new byte[16];
        RandomNumberGenerator.Fill(serial);
        serial[0] &= 0x7F;
        serial[0] |= 0x01;
        using var leafCertWithoutKey = leafReq.Create(caCert, now.AddDays(-1), now.AddDays(30), serial);
        using var leafCert = leafCertWithoutKey.CopyWithPrivateKey(leafKey);

        var caCertPath = Path.Combine(directory, $"{filePrefix}-ca.cer");
        var leafPfxPath = Path.Combine(directory, $"{filePrefix}-leaf.pfx");
        var caCertBytes = caCert.Export(X509ContentType.Cert);
        File.WriteAllBytes(caCertPath, caCertBytes);

        using var caCertPublicOnly = X509CertificateLoader.LoadCertificate(caCertBytes);
        var collection = new X509Certificate2Collection { leafCert, caCertPublicOnly };
        File.WriteAllBytes(leafPfxPath, collection.Export(X509ContentType.Pfx, password)!);
        return (caCertPath, leafPfxPath, password);
    }

    private static string BuildSignedMsix(
        string directory,
        string fileName,
        string packageName,
        string publisherDn,
        string pfxPath,
        string password)
    {
        var (state, buildId) = BuildSamplePublisherWorkspace(Path.Combine(directory, $"ws-{Guid.NewGuid():N}"));
        var msixPath = Path.Combine(directory, fileName);
        _ = PublisherPackaging.Package(new PublisherPackageOptions(
            state,
            msixPath,
            packageName,
            publisherDn,
            "1.0.0.0",
            BuildId: buildId,
            Signing: new PublisherSigningOptions(PfxPath: pfxPath, Password: password)));
        return msixPath;
    }

    private static string BuildUnsignedMsix(string directory, string fileName, string packageName, string publisherDn)
    {
        var (state, buildId) = BuildSamplePublisherWorkspace(Path.Combine(directory, $"ws-{Guid.NewGuid():N}"));
        var msixPath = Path.Combine(directory, fileName);
        _ = PublisherPackaging.Package(new PublisherPackageOptions(
            state,
            msixPath,
            packageName,
            publisherDn,
            "1.0.0.0",
            BuildId: buildId));
        return msixPath;
    }

    private static (string State, string BuildId) BuildSamplePublisherWorkspace(string root)
    {
        var input = Path.Combine(root, "manifests");
        Directory.CreateDirectory(input);
        File.WriteAllText(
            Path.Combine(input, "Contoso.Tool.yaml"),
            """
            PackageIdentifier: Contoso.Tool
            PackageVersion: 1.0.0
            PackageLocale: en-US
            Publisher: Contoso
            PackageName: Contoso Tool
            License: MIT
            ShortDescription: Test package for signing pin verification
            InstallerType: zip
            Installers:
              - Architecture: x64
                InstallerUrl: https://packages.example.test/contoso-1.0.0.zip
                InstallerSha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
            ManifestType: singleton
            ManifestVersion: 1.6.0
            """);
        var state = Path.Combine(root, "state");
        var build = new PublisherWorkspace(state).Build(new PublisherBuildOptions(input, state));
        return (state, build.BuildId);
    }

    private static (int ExitCode, string Stdout, string Stderr) RunCli(string appRoot, params string[] arguments)
    {
        var cliDll = Path.Combine(AppContext.BaseDirectory, "pinget.dll");
        Assert.True(File.Exists(cliDll), $"Missing CLI next to the tests: {cliDll}");

        var psi = new ProcessStartInfo("dotnet")
        {
            UseShellExecute = false,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            StandardOutputEncoding = new UTF8Encoding(false),
            StandardErrorEncoding = new UTF8Encoding(false),
        };
        psi.Environment["PINGET_APPROOT"] = appRoot;
        psi.Environment["PINGET_SOURCE_MODE"] = "private";
        psi.ArgumentList.Add(cliDll);
        foreach (var argument in arguments)
            psi.ArgumentList.Add(argument);

        using var process = Process.Start(psi) ?? throw new InvalidOperationException("Failed to start the CLI.");
        var stdout = process.StandardOutput.ReadToEndAsync();
        var stderr = process.StandardError.ReadToEndAsync();
        Assert.True(process.WaitForExit(120_000), "CLI did not exit in time.");
        return (process.ExitCode, stdout.GetAwaiter().GetResult(), stderr.GetAwaiter().GetResult());
    }

    private sealed class StubBinaryServer : IDisposable
    {
        private readonly TcpListener _listener;
        private readonly Func<string, (int StatusCode, byte[] Body)> _handler;
        private readonly CancellationTokenSource _cts = new();
        private readonly Task _acceptLoop;

        public StubBinaryServer(Func<string, (int StatusCode, byte[] Body)> handler)
        {
            _handler = handler;
            _listener = new TcpListener(IPAddress.Loopback, 0);
            _listener.Start();
            var port = ((IPEndPoint)_listener.LocalEndpoint).Port;
            Url = $"http://127.0.0.1:{port}";
            _acceptLoop = Task.Run(AcceptAsync);
        }

        public string Url { get; }

        private async Task AcceptAsync()
        {
            while (!_cts.IsCancellationRequested)
            {
                TcpClient client;
                try
                {
                    client = await _listener.AcceptTcpClientAsync(_cts.Token);
                }
                catch
                {
                    break;
                }

                _ = Task.Run(() => HandleClientAsync(client));
            }
        }

        private async Task HandleClientAsync(TcpClient client)
        {
            using (client)
            {
                try
                {
                    using var stream = client.GetStream();
                    using var reader = new StreamReader(stream, Encoding.ASCII, detectEncodingFromByteOrderMarks: false, leaveOpen: true);
                    var requestLine = await reader.ReadLineAsync();
                    if (string.IsNullOrWhiteSpace(requestLine))
                        return;

                    while (!string.IsNullOrEmpty(await reader.ReadLineAsync()))
                    {
                    }

                    var parts = requestLine.Split(' ');
                    var path = parts.Length >= 2 ? parts[1] : "/";
                    var (statusCode, body) = _handler(path);
                    var reason = statusCode == 200 ? "OK" : "Not Found";
                    var headers =
                        $"HTTP/1.1 {statusCode} {reason}\r\n" +
                        $"Content-Length: {body.Length}\r\n" +
                        "Content-Type: application/octet-stream\r\n" +
                        "Connection: close\r\n\r\n";
                    var headerBytes = Encoding.ASCII.GetBytes(headers);
                    await stream.WriteAsync(headerBytes);
                    if (body.Length > 0)
                        await stream.WriteAsync(body);
                    await stream.FlushAsync();
                }
                catch
                {
                }
            }
        }

        public void Dispose()
        {
            _cts.Cancel();
            _listener.Stop();
            try { _acceptLoop.Wait(TimeSpan.FromSeconds(2)); }
            catch { }
            _cts.Dispose();
        }
    }

    private sealed class TempDirectory : IDisposable
    {
        public TempDirectory()
        {
            Path = System.IO.Path.Combine(System.IO.Path.GetTempPath(), $"pinget-source-pinning-{Guid.NewGuid():N}");
            Directory.CreateDirectory(Path);
        }

        public string Path { get; }

        public void Dispose()
        {
            SqliteConnection.ClearAllPools();
            try
            {
                if (Directory.Exists(Path))
                    Directory.Delete(Path, recursive: true);
            }
            catch (IOException) { }
            catch (UnauthorizedAccessException) { }
        }
    }
}
