using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;

namespace Devolutions.Pinget.Core;

internal static class HomebrewPreIndexedSource
{
    public static string Update(HttpClient client, SourceRecord source, string? appRoot = null, string? psignToolPath = null)
    {
        _ = psignToolPath; // Retained as an ignored compatibility parameter.
        if (OperatingSystem.IsWindows())
            throw new InvalidOperationException("Homebrew static sources are only supported on native macOS and Linux clients.");
        if (string.IsNullOrWhiteSpace(source.Publisher))
            throw new InvalidOperationException("Homebrew source has no expected publisher configured.");

        using var sourceClient = CreateTlsTrustedClient(client, source);
        client = sourceClient ?? client;
        var stateDir = SourceStoreManager.SourceStateDir(source, appRoot);
        Directory.CreateDirectory(stateDir);
        var url = $"{Repository.ValidateHomebrewSourceBaseUrl(source.Arg)}/brew.msix";
        using var request = new HttpRequestMessage(HttpMethod.Get, url);
        using var response = client.Send(request, HttpCompletionOption.ResponseHeadersRead);
        response.EnsureSuccessStatusCode();
        if (response.Content.Headers.ContentLength is > MsixSignatureVerification.MaximumPackageBytes)
            throw new InvalidOperationException("Homebrew source MSIX exceeds the 2 GiB size limit.");

        var nonce = Guid.NewGuid().ToString("N");
        var stagedPackage = Path.Combine(stateDir, $"brew.{nonce}.tmp.msix");
        var stagedIndex = Path.Combine(stateDir, $"index.{nonce}.tmp");
        try
        {
            byte[] packageBytes;
            using (var input = response.Content.ReadAsStream())
            using (var buffer = new MemoryStream())
            {
                MsixSignatureVerification.CopyBounded(input, buffer, MsixSignatureVerification.MaximumPackageBytes, "Homebrew source MSIX");
                packageBytes = buffer.ToArray();
            }

            using (var output = new FileStream(stagedPackage, FileMode.CreateNew, FileAccess.Write, FileShare.None))
            {
                output.Write(packageBytes);
                output.Flush(flushToDisk: true);
            }

            var verified = MsixSignatureVerification.VerifySourceMsix(stagedPackage, packageBytes, source, requireExpectedIdentityName: true);
            using (var output = new FileStream(stagedIndex, FileMode.CreateNew, FileAccess.Write, FileShare.None))
            {
                output.Write(verified.IndexBytes);
                output.Flush(flushToDisk: true);
            }

            using (var connection = new Microsoft.Data.Sqlite.SqliteConnection(
                new Microsoft.Data.Sqlite.SqliteConnectionStringBuilder
                {
                    DataSource = stagedIndex,
                    Mode = Microsoft.Data.Sqlite.SqliteOpenMode.ReadOnly,
                    Pooling = false,
                }.ToString()))
            {
                connection.Open();
                _ = PreIndexedSource.SearchV2(connection, new PackageQuery(), SearchSemantics.Many);
            }

            var indexPath = PreIndexedSource.IndexPath(source, appRoot);
            File.Move(stagedIndex, indexPath, overwrite: true);
            PreIndexedSource.RemoveSqliteSidecars(indexPath);
            File.Move(stagedPackage, Path.Combine(stateDir, "brew.msix"), overwrite: true);

            source.SourceVersion = response.Headers.TryGetValues("x-ms-meta-sourceversion", out var versions)
                ? versions.FirstOrDefault()
                : null;
            if (response.Headers.ETag is not null)
                source.ETag = response.Headers.ETag.ToString();
            if (response.Content.Headers.LastModified is DateTimeOffset lastModified)
                source.LastModified = lastModified.ToString("R");
            source.LastUpdate = DateTime.UtcNow;
            return "downloaded and verified brew.msix";
        }
        finally
        {
            TryDelete(stagedPackage);
            TryDelete(stagedIndex);
        }
    }

    internal static PreIndexedSource.DownloadedMsix DownloadForAutoPin(
        HttpClient baseline,
        string sourceArg,
        IReadOnlyList<string> trustedCa)
    {
        using var tlsClient = CreateTlsTrustedClient(baseline, trustedCa, allowAutoRedirect: false);
        var client = tlsClient ?? baseline;
        var url = $"{sourceArg.TrimEnd('/')}/brew.msix";
        using var request = new HttpRequestMessage(HttpMethod.Get, url);
        using var response = client.Send(request, HttpCompletionOption.ResponseHeadersRead);
        response.EnsureSuccessStatusCode();
        if (response.Content.Headers.ContentLength is > MsixSignatureVerification.MaximumPackageBytes)
            throw new InvalidOperationException("Homebrew source MSIX exceeds the 2 GiB size limit.");

        byte[] bytes;
        using (var input = response.Content.ReadAsStream())
        using (var buffer = new MemoryStream())
        {
            MsixSignatureVerification.CopyBounded(input, buffer, MsixSignatureVerification.MaximumPackageBytes, "Homebrew source MSIX");
            bytes = buffer.ToArray();
        }

        var headerVersion = response.Headers.TryGetValues("x-ms-meta-sourceversion", out var versions)
            ? versions.FirstOrDefault()
            : null;
        var etag = response.Headers.ETag?.ToString();
        var lastModified = response.Content.Headers.LastModified?.ToString("R");
        return new PreIndexedSource.DownloadedMsix("brew.msix", bytes, headerVersion, etag, lastModified);
    }

    public static HttpClient? CreateTlsTrustedClient(HttpClient baseline, SourceRecord source) =>
        CreateTlsTrustedClient(baseline, source.TrustedCa, allowAutoRedirect: false);

    public static HttpClient? CreateTlsTrustedClient(
        HttpClient baseline,
        IReadOnlyList<string> trustedCa,
        bool allowAutoRedirect = false)
    {
        if (trustedCa.Count == 0)
            return null;

        var handler = new SocketsHttpHandler
        {
            AutomaticDecompression = System.Net.DecompressionMethods.None,
            ConnectTimeout = TimeSpan.FromSeconds(30),
            AllowAutoRedirect = allowAutoRedirect,
        };
        var anchors = trustedCa.ToArray();
        handler.SslOptions.RemoteCertificateValidationCallback =
            (_, certificate, presentedChain, errors) => VerifyTlsCertificate(certificate, presentedChain, errors, anchors);

        var client = new HttpClient(handler) { Timeout = baseline.Timeout };
        foreach (var header in baseline.DefaultRequestHeaders)
            client.DefaultRequestHeaders.TryAddWithoutValidation(header.Key, header.Value);
        return client;
    }

    private static bool VerifyTlsCertificate(
        X509Certificate? certificate,
        X509Chain? presentedChain,
        System.Net.Security.SslPolicyErrors errors,
        IReadOnlyList<string> anchorPaths)
    {
        if (errors == System.Net.Security.SslPolicyErrors.None)
            return true;
        if (errors != System.Net.Security.SslPolicyErrors.RemoteCertificateChainErrors || certificate is null)
            return false;

        using var leaf = LoadCertificate(certificate);
        using var chain = new X509Chain();
        chain.ChainPolicy.TrustMode = X509ChainTrustMode.CustomRootTrust;
        chain.ChainPolicy.RevocationMode = X509RevocationMode.NoCheck;
        chain.ChainPolicy.ApplicationPolicy.Add(new Oid("1.3.6.1.5.5.7.3.1"));
        var roots = anchorPaths.Select(LoadCertificateFromFile).ToArray();
        try
        {
            foreach (var root in roots)
                chain.ChainPolicy.CustomTrustStore.Add(root);
            if (presentedChain is not null)
                foreach (var element in presentedChain.ChainElements.Cast<X509ChainElement>().Skip(1))
                    chain.ChainPolicy.ExtraStore.Add(element.Certificate);
            return chain.Build(leaf);
        }
        finally
        {
            foreach (var root in roots)
                root.Dispose();
        }
    }

    private static X509Certificate2 LoadCertificateFromFile(string path)
    {
#if NET9_0_OR_GREATER
        return X509CertificateLoader.LoadCertificateFromFile(path);
#else
        return new X509Certificate2(path);
#endif
    }

    private static X509Certificate2 LoadCertificate(X509Certificate certificate)
    {
#if NET9_0_OR_GREATER
        return X509CertificateLoader.LoadCertificate(certificate.GetRawCertData());
#else
        return new X509Certificate2(certificate);
#endif
    }

    internal static byte[] VerifyMsix(string path, SourceRecord source)
    {
        var bytes = File.ReadAllBytes(path);
        return MsixSignatureVerification.VerifySourceMsix(path, bytes, source, requireExpectedIdentityName: true).IndexBytes;
    }

    private static void TryDelete(string path)
    {
        try
        {
            if (File.Exists(path))
                File.Delete(path);
        }
        catch (IOException) { }
        catch (UnauthorizedAccessException) { }
    }
}
