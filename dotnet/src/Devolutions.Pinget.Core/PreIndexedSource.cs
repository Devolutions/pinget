using System.IO.Compression;
using System.Net;
using System.Net.Http.Headers;
using System.Threading;
using Microsoft.Data.Sqlite;
using YamlDotNet.Core;
using YamlDotNet.Core.Events;

namespace Devolutions.Pinget.Core;

internal static class PreIndexedSource
{
    private static readonly string[] MsixCandidates = ["source2.msix", "source.msix"];

    public static string IndexPath(SourceRecord source, string? appRoot = null, bool identifierKeyed = false)
    {
        var stateDir = SourceStoreManager.SourceStateDir(source, appRoot, identifierKeyed);
        return Path.Combine(stateDir, "index.db");
    }

    internal sealed record DownloadedMsix(
        string Candidate,
        byte[] Bytes,
        string? SourceVersion,
        string? ETag,
        string? LastModified);

    public static string Update(HttpClient client, SourceRecord source, string? appRoot = null, bool identifierKeyed = false)
    {
        if (source.HasSigningPins)
            return UpdatePinned(client, source, appRoot, identifierKeyed);

        var stateDir = SourceStoreManager.SourceStateDir(source, appRoot, identifierKeyed);
        Directory.CreateDirectory(stateDir);

        Exception? lastError = null;
        foreach (var candidate in MsixCandidates)
        {
            var url = $"{source.Arg.TrimEnd('/')}/{candidate}";
            var hasLocalIndex = File.Exists(IndexPath(source, appRoot, identifierKeyed));
            try
            {
                if (hasLocalIndex && TrySkipUnchangedBySourceVersion(client, url, source, candidate, out var detail))
                    return detail;

                using var request = new HttpRequestMessage(HttpMethod.Get, url);
                if (hasLocalIndex)
                    AddConditionalHeaders(request, source);

                using var response = client.Send(request, HttpCompletionOption.ResponseHeadersRead);
                if (response.StatusCode == HttpStatusCode.NotModified && hasLocalIndex)
                {
                    UpdateHttpValidators(source, response);
                    source.LastUpdate = DateTime.UtcNow;
                    return $"Already up to date from {candidate}";
                }

                if (!response.IsSuccessStatusCode)
                {
                    lastError = new InvalidOperationException(
                        $"candidate {candidate} returned HTTP {(int)response.StatusCode} ({response.StatusCode})");
                    continue;
                }

                var headerVersion = response.Headers.TryGetValues("x-ms-meta-sourceversion", out var values)
                    ? values.FirstOrDefault() : null;

                var bytes = response.Content.ReadAsByteArrayAsync().GetAwaiter().GetResult();
                var msixPath = Path.Combine(stateDir, candidate);
                File.WriteAllBytes(msixPath, bytes);

                // Extract index.db from MSIX
                using var archive = ZipFile.OpenRead(msixPath);
                var indexEntry = archive.GetEntry("Public/index.db")
                    ?? throw new InvalidOperationException($"No Public/index.db in {candidate}");

                var indexPath = IndexPath(source, appRoot, identifierKeyed);
                var tempIndexPath = Path.Combine(stateDir, $"index.{Guid.NewGuid():N}.tmp");
                try
                {
                    indexEntry.ExtractToFile(tempIndexPath, overwrite: true);
                    ReplaceIndexFile(tempIndexPath, indexPath);
                    // The new index.db is a fresh database; any WAL/SHM sidecars
                    // left from the previous one no longer match it and would make
                    // SQLite recover against the wrong database. Drop them so the
                    // next open starts clean.
                    RemoveSqliteSidecars(indexPath);
                }
                finally
                {
                    if (File.Exists(tempIndexPath))
                        File.Delete(tempIndexPath);
                }

                source.SourceVersion = headerVersion;
                UpdateHttpValidators(source, response);
                source.LastUpdate = DateTime.UtcNow;
                return $"Updated from {candidate}" + (headerVersion != null ? $" (v{headerVersion})" : "");
            }
            catch (Exception ex)
            {
                lastError = ex;
            }
        }

        throw new InvalidOperationException(
            $"Failed to update preindexed source '{source.Name}': {lastError?.Message}");
    }

    private static string UpdatePinned(HttpClient client, SourceRecord source, string? appRoot, bool identifierKeyed)
    {
        using var tlsClient = HomebrewPreIndexedSource.CreateTlsTrustedClient(client, source.TrustedCa, allowAutoRedirect: true);
        var effectiveClient = tlsClient ?? client;

        var stateDir = SourceStoreManager.SourceStateDir(source, appRoot, identifierKeyed);
        Directory.CreateDirectory(stateDir);

        Exception? lastHttpError = null;
        foreach (var candidate in MsixCandidates)
        {
            var url = $"{source.Arg.TrimEnd('/')}/{candidate}";
            var hasLocalIndex = File.Exists(IndexPath(source, appRoot, identifierKeyed));

            HttpResponseMessage response;
            try
            {
                if (hasLocalIndex && TrySkipUnchangedBySourceVersion(effectiveClient, url, source, candidate, out var detail))
                    return detail;

                using var request = new HttpRequestMessage(HttpMethod.Get, url);
                if (hasLocalIndex)
                    AddConditionalHeaders(request, source);

                response = effectiveClient.Send(request, HttpCompletionOption.ResponseHeadersRead);
            }
            catch (Exception ex) when (ex is HttpRequestException or TaskCanceledException)
            {
                lastHttpError = ex;
                continue;
            }

            using (response)
            {
                if (response.StatusCode == HttpStatusCode.NotModified && hasLocalIndex)
                {
                    UpdateHttpValidators(source, response);
                    source.LastUpdate = DateTime.UtcNow;
                    return $"Already up to date from {candidate}";
                }

                if (!response.IsSuccessStatusCode)
                {
                    lastHttpError = new InvalidOperationException(
                        $"candidate {candidate} returned HTTP {(int)response.StatusCode} ({response.StatusCode})");
                    continue;
                }

                if (response.Content.Headers.ContentLength is > MsixSignatureVerification.MaximumPackageBytes)
                    throw new InvalidOperationException($"Source MSIX {candidate} exceeds the 2 GiB size limit.");

                var headerVersion = response.Headers.TryGetValues("x-ms-meta-sourceversion", out var values)
                    ? values.FirstOrDefault()
                    : null;

                byte[] bytes;
                using (var input = response.Content.ReadAsStream())
                using (var buffer = new MemoryStream())
                {
                    MsixSignatureVerification.CopyBounded(input, buffer, MsixSignatureVerification.MaximumPackageBytes, $"Source MSIX {candidate}");
                    bytes = buffer.ToArray();
                }

                // Once a candidate returns HTTP 200 OK, never fall back to an unsigned candidate if
                // signature, pin, or index validation fails.
                var nonce = Guid.NewGuid().ToString("N");
                var stagedPackage = Path.Combine(stateDir, $"{candidate}.{nonce}.tmp.msix");
                var stagedIndex = Path.Combine(stateDir, $"index.{nonce}.tmp");
                try
                {
                    using (var output = new FileStream(stagedPackage, FileMode.CreateNew, FileAccess.Write, FileShare.None))
                    {
                        output.Write(bytes);
                        output.Flush(flushToDisk: true);
                    }

                    var verified = MsixSignatureVerification.VerifySourceMsix(stagedPackage, bytes, source);
                    using (var output = new FileStream(stagedIndex, FileMode.CreateNew, FileAccess.Write, FileShare.None))
                    {
                        output.Write(verified.IndexBytes);
                        output.Flush(flushToDisk: true);
                    }

                    ValidateSqliteIndex(stagedIndex);

                    var indexPath = IndexPath(source, appRoot, identifierKeyed);
                    ReplaceIndexFile(stagedIndex, indexPath);
                    RemoveSqliteSidecars(indexPath);
                    File.Move(stagedPackage, Path.Combine(stateDir, candidate), overwrite: true);
                }
                finally
                {
                    TryDelete(stagedPackage);
                    TryDelete(stagedIndex);
                }

                source.SourceVersion = headerVersion;
                UpdateHttpValidators(source, response);
                source.LastUpdate = DateTime.UtcNow;
                return $"Updated and verified from {candidate}" + (headerVersion != null ? $" (v{headerVersion})" : "");
            }
        }

        throw new InvalidOperationException(
            $"Failed to update preindexed source '{source.Name}': {lastHttpError?.Message}");
    }

    internal static DownloadedMsix DownloadCandidateForAutoPin(
        HttpClient client,
        string sourceArg,
        IReadOnlyList<string> trustedCa)
    {
        using var tlsClient = HomebrewPreIndexedSource.CreateTlsTrustedClient(client, trustedCa, allowAutoRedirect: true);
        var effectiveClient = tlsClient ?? client;

        Exception? lastError = null;
        foreach (var candidate in MsixCandidates)
        {
            var url = $"{sourceArg.TrimEnd('/')}/{candidate}";
            HttpResponseMessage response;
            try
            {
                using var request = new HttpRequestMessage(HttpMethod.Get, url);
                response = effectiveClient.Send(request, HttpCompletionOption.ResponseHeadersRead);
            }
            catch (Exception ex) when (ex is HttpRequestException or TaskCanceledException)
            {
                lastError = ex;
                continue;
            }

            using (response)
            {
                if (!response.IsSuccessStatusCode)
                {
                    lastError = new InvalidOperationException(
                        $"candidate {candidate} returned HTTP {(int)response.StatusCode} ({response.StatusCode})");
                    continue;
                }

                if (response.Content.Headers.ContentLength is > MsixSignatureVerification.MaximumPackageBytes)
                    throw new InvalidOperationException($"Source MSIX {candidate} exceeds the 2 GiB size limit.");

                byte[] bytes;
                using (var input = response.Content.ReadAsStream())
                using (var buffer = new MemoryStream())
                {
                    MsixSignatureVerification.CopyBounded(input, buffer, MsixSignatureVerification.MaximumPackageBytes, $"Source MSIX {candidate}");
                    bytes = buffer.ToArray();
                }

                var headerVersion = response.Headers.TryGetValues("x-ms-meta-sourceversion", out var values)
                    ? values.FirstOrDefault()
                    : null;
                var etag = response.Headers.ETag?.ToString();
                var lastModified = response.Content.Headers.LastModified?.ToString("R");
                return new DownloadedMsix(candidate, bytes, headerVersion, etag, lastModified);
            }
        }

        throw new InvalidOperationException(
            $"Failed to download MSIX for auto-pin from '{sourceArg}': {lastError?.Message}");
    }

    internal static void CommitVerifiedMsix(
        SourceRecord source,
        string candidate,
        byte[] msixBytes,
        byte[] indexBytes,
        string? appRoot,
        bool identifierKeyed)
    {
        var stateDir = SourceStoreManager.SourceStateDir(source, appRoot, identifierKeyed);
        Directory.CreateDirectory(stateDir);
        var nonce = Guid.NewGuid().ToString("N");
        var stagedPackage = Path.Combine(stateDir, $"{candidate}.{nonce}.tmp.msix");
        var stagedIndex = Path.Combine(stateDir, $"index.{nonce}.tmp");
        try
        {
            using (var output = new FileStream(stagedPackage, FileMode.CreateNew, FileAccess.Write, FileShare.None))
            {
                output.Write(msixBytes);
                output.Flush(flushToDisk: true);
            }

            using (var output = new FileStream(stagedIndex, FileMode.CreateNew, FileAccess.Write, FileShare.None))
            {
                output.Write(indexBytes);
                output.Flush(flushToDisk: true);
            }

            ValidateSqliteIndex(stagedIndex);

            var indexPath = IndexPath(source, appRoot, identifierKeyed);
            ReplaceIndexFile(stagedIndex, indexPath);
            RemoveSqliteSidecars(indexPath);
            File.Move(stagedPackage, Path.Combine(stateDir, candidate), overwrite: true);
        }
        finally
        {
            TryDelete(stagedPackage);
            TryDelete(stagedIndex);
        }
    }

    internal static void ValidateSqliteIndex(string indexPath)
    {
        using var connection = new SqliteConnection(
            new SqliteConnectionStringBuilder
            {
                DataSource = indexPath,
                Mode = SqliteOpenMode.ReadOnly,
                Pooling = false,
            }.ToString());
        connection.Open();

        using var cmd = connection.CreateCommand();
        cmd.CommandText = "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN ('packages', 'manifest')";
        var tables = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        using (var reader = cmd.ExecuteReader())
        {
            while (reader.Read())
                tables.Add(reader.GetString(0));
        }

        if (tables.Contains("packages"))
        {
            _ = SearchV2(connection, new PackageQuery(), SearchSemantics.Many);
        }
        else if (tables.Contains("manifest"))
        {
            _ = SearchV1(connection, new PackageQuery(), SearchSemantics.Many);
        }
        else
        {
            throw new InvalidOperationException("Verified MSIX index.db does not contain a WinGet v1 (manifest) or v2 (packages) schema.");
        }
    }

    private const int ReplaceRetryAttempts = 5;

    private static bool TrySkipUnchangedBySourceVersion(
        HttpClient client,
        string url,
        SourceRecord source,
        string candidate,
        out string detail)
    {
        detail = string.Empty;
        if (string.IsNullOrWhiteSpace(source.SourceVersion))
            return false;

        try
        {
            using var request = new HttpRequestMessage(HttpMethod.Head, url);
            using var response = client.Send(request, HttpCompletionOption.ResponseHeadersRead);
            if (!response.IsSuccessStatusCode)
                return false;

            var headerVersion = response.Headers.TryGetValues("x-ms-meta-sourceversion", out var values)
                ? values.FirstOrDefault()
                : null;
            if (string.IsNullOrWhiteSpace(headerVersion) ||
                !string.Equals(headerVersion, source.SourceVersion, StringComparison.OrdinalIgnoreCase))
            {
                return false;
            }

            UpdateHttpValidators(source, response);
            source.LastUpdate = DateTime.UtcNow;
            detail = $"Already up to date from {candidate} (v{headerVersion})";
            return true;
        }
        catch (HttpRequestException)
        {
            return false;
        }
        catch (TaskCanceledException)
        {
            return false;
        }
    }

    private static void AddConditionalHeaders(HttpRequestMessage request, SourceRecord source)
    {
        if (!string.IsNullOrWhiteSpace(source.ETag) &&
            EntityTagHeaderValue.TryParse(source.ETag, out var eTag))
        {
            request.Headers.IfNoneMatch.Add(eTag);
        }

        if (!string.IsNullOrWhiteSpace(source.LastModified) &&
            DateTimeOffset.TryParse(source.LastModified, out var lastModified))
        {
            request.Headers.IfModifiedSince = lastModified;
        }
    }

    private static void UpdateHttpValidators(SourceRecord source, HttpResponseMessage response)
    {
        if (response.Headers.ETag is not null)
            source.ETag = response.Headers.ETag.ToString();

        if (response.Content.Headers.LastModified is DateTimeOffset lastModified)
            source.LastModified = lastModified.ToString("R");
    }

    /// <summary>
    /// Replaces <paramref name="target"/> with <paramref name="source"/>, surviving the
    /// case where another handle holds the target open. A plain overwriting move uses
    /// MOVEFILE_REPLACE_EXISTING, which is denied while an on-access AV scan or a
    /// concurrent reader has the index open; we retry briefly and then stage the existing
    /// file aside (which succeeds because SQLite opens with FILE_SHARE_DELETE), restoring
    /// it if the swap fails so a working index is never lost.
    /// </summary>
    private static void ReplaceIndexFile(string source, string target)
    {
        try
        {
            File.Move(source, target, overwrite: true);
            return;
        }
        catch (Exception ex) when ((ex is IOException or UnauthorizedAccessException)
                                   && File.Exists(source) && File.Exists(target))
        {
            // Fall through to the retry / stage-aside path.
        }

        for (var attempt = 1; attempt <= ReplaceRetryAttempts; attempt++)
        {
            Thread.Sleep(50 * attempt);
            try
            {
                File.Move(source, target, overwrite: true);
                return;
            }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
            {
                // Keep retrying until the holder releases the file.
            }
        }

        var staged = Path.ChangeExtension(target, "old.tmp");
        File.Move(target, staged, overwrite: true);
        try
        {
            File.Move(source, target, overwrite: true);
            TryDelete(staged);
        }
        catch
        {
            File.Move(staged, target, overwrite: true);
            throw;
        }
    }

    internal static void RemoveSqliteSidecars(string dbPath)
    {
        TryDelete(dbPath + "-wal");
        TryDelete(dbPath + "-shm");
    }

    private static void TryDelete(string path)
    {
        try
        {
            if (File.Exists(path))
                File.Delete(path);
        }
        catch
        {
            // Best-effort cleanup; a leftover sidecar is harmless on the next open.
        }
    }

    // V2 search: flat `packages` table with id, name, moniker, latest_version, hash
    public static (List<V2MatchRow> Rows, bool Truncated) SearchV2(
        SqliteConnection conn, PackageQuery query, SearchSemantics semantics)
    {
        int limit = MaxResults(query, semantics);
        var (whereClause, parameters) = BuildV2Where(query, semantics);

        var sql = $"SELECT rowid, id, name, moniker, latest_version, hash FROM packages WHERE {whereClause} LIMIT {limit + 1}";

        using var cmd = conn.CreateCommand();
        cmd.CommandText = sql;
        for (int i = 0; i < parameters.Count; i++)
            cmd.Parameters.AddWithValue($"@p{i + 1}", parameters[i]);

        var rows = new List<V2MatchRow>();
        using var reader = cmd.ExecuteReader();
        while (reader.Read())
        {
            var rowId = reader.GetInt64(0);
            var idVal = reader.GetString(1);
            var nameVal = reader.GetString(2);
            var monikerVal = reader.IsDBNull(3) ? null : reader.GetString(3);
            rows.Add(new V2MatchRow
            {
                PackageRowId = rowId,
                Id = idVal,
                Name = nameVal,
                Moniker = monikerVal,
                Version = reader.IsDBNull(4) ? "" : reader.GetString(4),
                PackageHash = reader.IsDBNull(5) ? "" : HexString(reader, 5),
                MatchCriteria = DetermineMatchCriteriaV2(conn, query, idVal, nameVal, monikerVal, rowId, semantics)
            });
        }

        bool truncated = rows.Count > limit;
        if (truncated) rows.RemoveAt(rows.Count - 1);
        return (rows, truncated);
    }

    // V1 fallback search: manifest JOIN ids/names/monikers/versions/channels
    public static (List<V1MatchRow> Rows, bool Truncated) SearchV1(
        SqliteConnection conn, PackageQuery query, SearchSemantics semantics)
    {
        int limit = MaxResults(query, semantics);
        var (whereClause, parameters) = BuildV1Where(query, semantics);
        const string joins = @"FROM manifest
                     JOIN ids ON manifest.id = ids.rowid
                     JOIN names ON manifest.name = names.rowid
                     LEFT JOIN monikers ON manifest.moniker = monikers.rowid
                     JOIN versions ON manifest.version = versions.rowid
                     JOIN channels ON manifest.channel = channels.rowid";

        // The V1 manifest table has one row per version, so the result limit must apply to
        // distinct packages: limiting manifest rows let a few many-versioned packages crowd
        // out the rest and under-reported truncation.
        var packageRowIds = new List<long>();
        using (var idsCmd = conn.CreateCommand())
        {
            idsCmd.CommandText = $"SELECT DISTINCT manifest.id {joins} WHERE {whereClause} LIMIT {limit + 1}";
            for (int i = 0; i < parameters.Count; i++)
                idsCmd.Parameters.AddWithValue($"@p{i + 1}", parameters[i]);
            using var idsReader = idsCmd.ExecuteReader();
            while (idsReader.Read())
                packageRowIds.Add(idsReader.GetInt64(0));
        }

        bool truncated = packageRowIds.Count > limit;
        if (truncated)
            packageRowIds.RemoveRange(limit, packageRowIds.Count - limit);
        if (packageRowIds.Count == 0)
            return ([], truncated);

        var sql = $@"SELECT manifest.rowid, manifest.id, versions.version, channels.channel,
                            ids.id, names.name, monikers.moniker
                     {joins}
                     WHERE ({whereClause}) AND manifest.id IN ({string.Join(", ", packageRowIds)})";

        using var cmd = conn.CreateCommand();
        cmd.CommandText = sql;
        for (int i = 0; i < parameters.Count; i++)
            cmd.Parameters.AddWithValue($"@p{i + 1}", parameters[i]);

        var rawRows = new List<V1MatchRow>();
        using var reader = cmd.ExecuteReader();
        while (reader.Read())
        {
            var manifestRowId = reader.GetInt64(0);
            var idVal = reader.GetString(4);
            var nameVal = reader.GetString(5);
            var monikerVal = reader.IsDBNull(6) ? null : reader.GetString(6);
            rawRows.Add(new V1MatchRow
            {
                ManifestRowId = manifestRowId,
                PackageRowId = reader.GetInt64(1),
                Version = reader.GetString(2),
                Channel = reader.GetString(3),
                Id = idVal,
                Name = nameVal,
                Moniker = monikerVal,
            });
        }

        // Group by package — keep the row with the highest version for each package_rowid
        var grouped = new Dictionary<long, V1MatchRow>();
        foreach (var row in rawRows)
        {
            if (!grouped.TryGetValue(row.PackageRowId, out var existing) ||
                RestSource.CompareVersionStrings(row.Version, existing.Version) > 0)
            {
                grouped[row.PackageRowId] = row;
            }
        }
        // Match criteria only for the row kept per package (one lookup per package, not per version).
        var rows = grouped.Values
            .Select(row => row with
            {
                MatchCriteria = DetermineMatchCriteriaV1(conn, query, row.Id, row.Name, row.Moniker, row.ManifestRowId, semantics),
            })
            .ToList();
        return (rows, truncated);
    }

    public static List<V1VersionRow> QueryV1Versions(SqliteConnection conn, long packageRowid)
    {
        // `manifest.pathpart` is the rowid of the leaf path part (resolved by ResolveV1RelativePath),
        // and `manifest.hash` is a SHA-256 BLOB that only exists in V1.1+ indexes.
        var hashSql = ColumnExists(conn, "manifest", "hash") ? "m.hash" : "NULL";
        using var cmd = conn.CreateCommand();
        cmd.CommandText = $@"
            SELECT m.rowid, v.version, COALESCE(ch.channel, '') AS channel,
                   m.pathpart, {hashSql} AS hash
            FROM manifest m
            JOIN versions v ON v.rowid = m.version
            LEFT JOIN channels ch ON ch.rowid = m.channel
            WHERE m.id = @id";
        cmd.Parameters.AddWithValue("@id", packageRowid);

        var rows = new List<V1VersionRow>();
        using var reader = cmd.ExecuteReader();
        while (reader.Read())
        {
            rows.Add(new V1VersionRow
            {
                ManifestRowId = reader.GetInt64(0),
                Version = reader.GetString(1),
                Channel = reader.GetString(2),
                PathPart = reader.IsDBNull(3) ? null : reader.GetInt64(3),
                ManifestHash = reader.IsDBNull(4) ? null : HexString(reader, 4)
            });
        }
        // `versions.version` is TEXT, so the SQL ORDER BY is lexical ("9.0.0" > "10.0.0").
        // Callers take the first row as the latest, so re-sort with version semantics.
        return rows
            .OrderByDescending(row => row.Version, Comparer<string>.Create(RestSource.CompareVersionStrings))
            .ToList();
    }

    public static string ResolveV1RelativePath(SqliteConnection conn, long? pathPartId)
    {
        if (pathPartId is null) return "";
        var parts = new List<string>();
        long? current = pathPartId;
        // The index is source data: a parent chain that loops back must not spin forever.
        var visited = new HashSet<long>();
        while (current is not null)
        {
            if (!visited.Add(current.Value))
                throw new InvalidOperationException($"Pathpart {pathPartId} has a parent cycle at pathpart {current.Value}.");

            using var cmd = conn.CreateCommand();
            cmd.CommandText = "SELECT parent, pathpart FROM pathparts WHERE rowid = @id";
            cmd.Parameters.AddWithValue("@id", current.Value);
            using var reader = cmd.ExecuteReader();
            if (!reader.Read()) break;
            current = reader.IsDBNull(0) ? null : reader.GetInt64(0);
            parts.Add(reader.GetString(1));
        }
        parts.Reverse();
        return string.Join("/", parts);
    }

    // V2 version data: fetch versionData.mszyml from CDN, decompress CK+deflate → YAML
    public static (List<V2VersionDataEntry> Entries, string VersionDataFile) LoadV2VersionData(
        HttpClient client, SqliteConnection conn, SourceRecord source, long packageRowid, string packageHash, string? appRoot)
    {
        // Resolve package id from packages table
        using var idCmd = conn.CreateCommand();
        idCmd.CommandText = "SELECT id FROM packages WHERE rowid = @rowid";
        idCmd.Parameters.AddWithValue("@rowid", packageRowid);
        var packageId = idCmd.ExecuteScalar()?.ToString()
            ?? throw new InvalidOperationException($"Package rowid {packageRowid} not found");

        var hashPrefix = packageHash.Length >= 8 ? packageHash[..8].ToLowerInvariant() : packageHash.ToLowerInvariant();
        var relativePath = $"packages/{packageId}/{hashPrefix}/versionData.mszyml";

        var bytes = GetCachedSourceFile(client, "V2_PVD", source, relativePath, packageHash, appRoot);
        var yaml = DecompressMszyml(bytes);

        var doc = ParseV2VersionDataDocument(yaml)
            ?? throw new InvalidOperationException("Failed to parse versionData.mszyml");

        var cacheDir = TempCachePath(appRoot, "V2_PVD", source.Identifier);
        return (doc.Versions, Path.Combine(cacheDir, relativePath.Replace('/', '\\')));
    }

    // Hand-rolled YAML parser for versionData.mszyml. Replaces the
    // reflection-based DeserializerBuilder path, which trips IL3050 under
    // NativeAOT. The schema is fully known (top-level mapping with a single
    // `vD` sequence of entries, each with v/rP/s256H/aMiV/aMaV keys), so we
    // walk it with the low-level Parser. Unknown keys are silently skipped
    // — same behavior as the prior `.IgnoreUnmatchedProperties()` setting.
    internal static V2VersionDataDocument? ParseV2VersionDataDocument(string yaml)
    {
        var parser = new Parser(new StringReader(yaml));
        if (!parser.Accept<StreamStart>(out _))
            return null;
        parser.Consume<StreamStart>();
        if (!parser.Accept<DocumentStart>(out _))
            return null;
        parser.Consume<DocumentStart>();

        var document = new V2VersionDataDocument();
        if (parser.Current is MappingStart)
        {
            parser.MoveNext();
            while (parser.Current is not MappingEnd)
            {
                var key = ConsumeScalar(parser);
                if (string.Equals(key, "vD", StringComparison.Ordinal))
                    document.Versions = ReadV2VersionEntries(parser);
                else
                    SkipNode(parser);
            }
            parser.MoveNext();
        }
        else
        {
            SkipNode(parser);
        }

        return document;
    }

    private static List<V2VersionDataEntry> ReadV2VersionEntries(IParser parser)
    {
        var entries = new List<V2VersionDataEntry>();
        if (parser.Current is not SequenceStart)
        {
            SkipNode(parser);
            return entries;
        }

        parser.MoveNext();
        while (parser.Current is not SequenceEnd)
        {
            if (parser.Current is MappingStart)
                entries.Add(ReadV2VersionEntry(parser));
            else
                SkipNode(parser);
        }
        parser.MoveNext();
        return entries;
    }

    private static V2VersionDataEntry ReadV2VersionEntry(IParser parser)
    {
        var entry = new V2VersionDataEntry();
        parser.Consume<MappingStart>();
        while (parser.Current is not MappingEnd)
        {
            var key = ConsumeScalar(parser);
            var value = parser.Current is Scalar s ? ScalarValueOrNull(s) : null;
            if (parser.Current is Scalar)
            {
                parser.MoveNext();
            }
            else
            {
                SkipNode(parser);
                continue;
            }

            switch (key)
            {
                case "v": entry.Version = value ?? ""; break;
                case "rP": entry.ManifestRelativePath = value ?? ""; break;
                case "s256H": entry.ManifestHash = value ?? ""; break;
                case "aMiV": entry.ArpMinVersion = value; break;
                case "aMaV": entry.ArpMaxVersion = value; break;
                default: break;
            }
        }
        parser.MoveNext();
        return entry;
    }

    private static string ConsumeScalar(IParser parser)
    {
        var scalar = parser.Consume<Scalar>();
        return scalar.Value;
    }

    private static string? ScalarValueOrNull(Scalar scalar)
    {
        if (scalar.Tag.IsEmpty && scalar.Style == ScalarStyle.Plain)
        {
            var v = scalar.Value;
            if (v.Length == 0 || v == "~" ||
                v.Equals("null", StringComparison.OrdinalIgnoreCase) ||
                v.Equals("Null", StringComparison.Ordinal))
            {
                return null;
            }
        }
        return scalar.Value;
    }

    private static void SkipNode(IParser parser)
    {
        switch (parser.Current)
        {
            case Scalar:
                parser.MoveNext();
                return;
            case MappingStart:
                parser.MoveNext();
                while (parser.Current is not MappingEnd)
                {
                    SkipNode(parser); // key
                    SkipNode(parser); // value
                }
                parser.MoveNext();
                return;
            case SequenceStart:
                parser.MoveNext();
                while (parser.Current is not SequenceEnd)
                    SkipNode(parser);
                parser.MoveNext();
                return;
            default:
                parser.MoveNext();
                return;
        }
    }

    public static byte[] GetCachedSourceFile(
        HttpClient client, string bucket, SourceRecord source, string relativePath, string? expectedHash, string? appRoot)
    {
        var segments = ValidatedSourceRelativeSegments(relativePath);
        var normalizedRelative = string.Join('/', segments);
        var cacheDir = TempCachePath(appRoot, bucket, source.Identifier);
        var cachePath = Path.Combine([cacheDir, .. segments]);
        var cacheRoot = Path.GetFullPath(cacheDir).TrimEnd(Path.DirectorySeparatorChar) + Path.DirectorySeparatorChar;
        if (!Path.GetFullPath(cachePath).StartsWith(cacheRoot, StringComparison.OrdinalIgnoreCase))
            throw new InvalidOperationException($"Source file path '{relativePath}' escapes the source cache.");

        // Check cache first
        if (File.Exists(cachePath))
        {
            var cached = File.ReadAllBytes(cachePath);
            if (expectedHash is null || HashMatches(expectedHash, cached))
                return cached;
        }

        // Download from CDN
        var url = $"{source.Arg.TrimEnd('/')}/{normalizedRelative}";
        using var response = client.GetAsync(url).GetAwaiter().GetResult();
        response.EnsureSuccessStatusCode();
        var bytes = response.Content.ReadAsByteArrayAsync().GetAwaiter().GetResult();
        if (!HashMatches(expectedHash, bytes))
            throw new InvalidOperationException(
                $"Hash mismatch for source file '{normalizedRelative}'. Expected: {expectedHash}.");

        // Persist to cache
        Directory.CreateDirectory(Path.GetDirectoryName(cachePath)!);
        File.WriteAllBytes(cachePath, bytes);

        return bytes;
    }

    /// <summary>
    /// Splits a relative path taken from a source index (V1 pathparts, V2 <c>rP</c>, or a
    /// <c>packages/&lt;id&gt;/...</c> path built from an index id) into segments that are safe
    /// to join under the source file cache. The index is source data, so a path that is
    /// rooted, drive- or UNC-qualified, or walks up with <c>..</c> is rejected rather than
    /// allowed to write outside the cache. Each segment must also be a Windows-safe file name (no
    /// trailing dot or space, no reserved device name, no wildcard, quote, redirection or control
    /// character) and must not carry <c>#</c>, which would turn the rest of the source URL into a
    /// fragment.
    /// </summary>
    internal static string[] ValidatedSourceRelativeSegments(string relativePath)
    {
        var normalized = relativePath.Replace('\\', '/');
        if (normalized.Length == 0 || normalized.StartsWith('/'))
            throw UnsafeSourcePath(relativePath);

        var segments = normalized.Split('/');
        foreach (var segment in segments)
        {
            if (!Repository.IsSafeFileName(segment) || segment.Contains('#'))
                throw UnsafeSourcePath(relativePath);
        }

        return segments;
    }

    private static InvalidOperationException UnsafeSourcePath(string relativePath) =>
        new($"Source index path '{relativePath}' is not a safe relative path.");

    public static byte[] GetCachedSourceFileFromMsix(SourceRecord source, string relativePath, string? appRoot = null, bool identifierKeyed = false)
    {
        var stateDir = SourceStoreManager.SourceStateDir(source, appRoot, identifierKeyed);
        foreach (var candidate in MsixCandidates)
        {
            var msixPath = Path.Combine(stateDir, candidate);
            if (!File.Exists(msixPath)) continue;

            try
            {
                using var archive = ZipFile.OpenRead(msixPath);
                var entry = archive.GetEntry($"Public/{relativePath}") ?? archive.GetEntry(relativePath);
                if (entry is null) continue;

                using var stream = entry.Open();
                using var ms = new MemoryStream();
                stream.CopyTo(ms);
                return ms.ToArray();
            }
            catch { /* try next candidate */ }
        }

        throw new InvalidOperationException($"Source file '{relativePath}' not found in MSIX for {source.Name}");
    }

    // Per-identifier source file caches; REST_M is the REST manifest cache older Rust builds wrote.
    private static readonly string[] SourceFileCacheBuckets = ["REST_M", "V1_M", "V2_M", "V2_PVD"];

    /// <summary>Best-effort removal of a source's per-identifier file caches.</summary>
    internal static void RemoveSourceFileCaches(string? appRoot, string sourceIdentifier)
    {
        foreach (var bucket in SourceFileCacheBuckets)
        {
            var cacheDir = TempCachePath(appRoot, bucket, sourceIdentifier);
            try
            {
                if (Directory.Exists(cacheDir))
                    Directory.Delete(cacheDir, recursive: true);
            }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
            {
            }
        }
    }

    internal static string TempCachePath(string? appRoot, string bucket, string sourceIdentifier)
    {
        return Path.Combine(
            SourceStoreManager.GetPackagedFileCacheRoot(appRoot),
            bucket,
            SourceStoreManager.SanitizePathSegment(sourceIdentifier));
    }

    private static bool HashMatches(string? expected, byte[] data)
    {
        if (string.IsNullOrWhiteSpace(expected)) return true;
        using var sha256 = System.Security.Cryptography.SHA256.Create();
        var hash = Convert.ToHexString(sha256.ComputeHash(data)).ToLowerInvariant();
        return hash.Equals(expected, StringComparison.OrdinalIgnoreCase);
    }

    internal static string DecompressMszyml(byte[] bytes)
    {
        // Windows framing carries block boundaries and MSZIP dictionary history.
        if (bytes.AsSpan().StartsWith(new byte[] { 0x0a, 0x51, 0xe5, 0xc0 }))
        {
            var decompressed = NativeMsZip.DecompressManaged(bytes);
            return System.Text.Encoding.UTF8.GetString(decompressed);
        }

        // Preserve support for legacy single-block CK/raw-deflate sources.
        byte[] payload;
        if (bytes.Length >= 2 && bytes[0] == (byte)'C' && bytes[1] == (byte)'K')
            payload = bytes[2..];
        else
        {
            // Try to find CK marker
            int ckPos = -1;
            for (int i = 0; i < bytes.Length - 1; i++)
            {
                if (bytes[i] == (byte)'C' && bytes[i + 1] == (byte)'K')
                {
                    ckPos = i;
                    break;
                }
            }
            payload = ckPos >= 0 ? bytes[(ckPos + 2)..] : bytes;
        }

        // Bounded like the framed path (and the Rust reader): a small payload must not inflate without limit.
        const int maxDecodedSize = 64 * 1024 * 1024;
        using var deflateStream = new DeflateStream(new MemoryStream(payload), CompressionMode.Decompress);
        using var result = new MemoryStream();
        var buffer = new byte[81920];
        int read;
        while ((read = deflateStream.Read(buffer, 0, buffer.Length)) > 0)
        {
            if (result.Length + read > maxDecodedSize)
                throw new InvalidDataException("MSZIP payload exceeds the 64 MiB decoded size limit.");
            result.Write(buffer, 0, read);
        }
        return System.Text.Encoding.UTF8.GetString(result.ToArray());
    }

    // V2 WHERE clause builder — operates on the flat `packages` table
    private static (string WhereClause, List<string> Parameters) BuildV2Where(
        PackageQuery query, SearchSemantics semantics)
        => BuildWhere(query, semantics, v2: true, "id", "name", "moniker", "packages.rowid");

    /// <summary>
    /// Like WinGet's SearchRequest, the query and every filter must all match (AND); each filter uses the
    /// request's match type (substring for a many-search unless --exact). The positional query matches any of
    /// id, name or moniker (and, for a non-exact many-search, a tag or command). Mirrors the Rust
    /// build_preindexed_where_clause.
    /// </summary>
    private static (string WhereClause, List<string> Parameters) BuildWhere(
        PackageQuery query, SearchSemantics semantics, bool v2,
        string idColumn, string nameColumn, string monikerColumn, string rowidColumn)
    {
        var parameters = new List<string>();
        bool exact = query.Exact || semantics == SearchSemantics.Single;
        var conditions = new List<string>();

        if (query.Id is not null)
            conditions.Add(SingleFieldCondition(idColumn, query.Id, exact, parameters));
        if (query.Name is not null)
            conditions.Add(SingleFieldCondition(nameColumn, query.Name, exact, parameters));
        if (query.Moniker is not null)
            conditions.Add(SingleFieldCondition(monikerColumn, query.Moniker, exact, parameters));
        if (query.Tag is not null)
            conditions.Add(MappedFieldCondition(v2, "tag", query.Tag, rowidColumn, exact, parameters));
        if (query.Command is not null)
            conditions.Add(MappedFieldCondition(v2, "command", query.Command, rowidColumn, exact, parameters));

        if (query.Query is not null)
        {
            var queryConditions = new List<string>
            {
                SingleFieldCondition(idColumn, query.Query, exact, parameters),
                SingleFieldCondition(nameColumn, query.Query, exact, parameters),
                SingleFieldCondition(monikerColumn, query.Query, exact, parameters),
            };
            if (!exact && semantics == SearchSemantics.Many)
            {
                queryConditions.Add(MappedFieldCondition(v2, "tag", query.Query, rowidColumn, false, parameters));
                queryConditions.Add(MappedFieldCondition(v2, "command", query.Query, rowidColumn, false, parameters));
            }
            conditions.Add($"({string.Join(" OR ", queryConditions)})");
        }

        return (conditions.Count == 0 ? "1 = 1" : string.Join(" AND ", conditions), parameters);
    }

    // V1 WHERE clause builder — operates on the manifest/ids/names/monikers join
    private static (string WhereClause, List<string> Parameters) BuildV1Where(
        PackageQuery query, SearchSemantics semantics)
        => BuildWhere(query, semantics, v2: false, "ids.id", "names.name", "monikers.moniker", "manifest.rowid");

    private static string SingleFieldCondition(string column, string value, bool exact, List<string> parameters)
    {
        parameters.Add(MatchParameter(value, exact));
        return $"{column} LIKE @p{parameters.Count} ESCAPE '\\'";
    }

    private static string MappedFieldCondition(
        bool v2, string valueName, string value, string rowidColumn, bool exact, List<string> parameters)
    {
        string tableName, mapTableName, mapValueColumn, mapOwnerColumn;
        if (v2)
        {
            tableName = $"{valueName}s2";
            mapTableName = $"{valueName}s2_map";
            mapValueColumn = valueName;
            mapOwnerColumn = "package";
        }
        else
        {
            tableName = $"{valueName}s";
            mapTableName = $"{valueName}s_map";
            mapValueColumn = valueName;
            mapOwnerColumn = "manifest";
        }
        parameters.Add(MatchParameter(value, exact));
        int paramNum = parameters.Count;
        // Use a non-correlated `rowid IN (...)` subquery rather than a correlated
        // `EXISTS (... WHERE map.owner = packages.rowid ...)`. The correlated form
        // re-scans the (un-indexed) map table once per candidate package row, which
        // is quadratic: on the real winget index it takes ~19s under SQLite and
        // effectively hangs under the Turso engine. The `IN` form evaluates the
        // owner-id set a single time, collapsing the search back to milliseconds.
        return $"{rowidColumn} IN (SELECT {mapTableName}.{mapOwnerColumn} FROM {mapTableName} " +
               $"JOIN {tableName} ON {mapTableName}.{valueName} = {tableName}.rowid " +
               $"WHERE {tableName}.{mapValueColumn} LIKE @p{paramNum} ESCAPE '\\')";
    }

    // Builds the LIKE pattern for user input. `%` and `_` in the input are escaped with `\`
    // (every LIKE using this pattern declares `ESCAPE '\'`), so they match literally instead
    // of acting as wildcards; only the substring `%...%` wrapper is a wildcard.
    internal static string MatchParameter(string value, bool exact)
    {
        var escaped = EscapeLikePattern(value);
        return exact ? escaped : $"%{escaped}%";
    }

    private static string EscapeLikePattern(string value)
    {
        var builder = new System.Text.StringBuilder(value.Length);
        foreach (var character in value)
        {
            if (character is '\\' or '%' or '_')
                builder.Append('\\');
            builder.Append(character);
        }
        return builder.ToString();
    }

    private static bool ColumnExists(SqliteConnection conn, string table, string column)
    {
        using var cmd = conn.CreateCommand();
        cmd.CommandText = "SELECT 1 FROM pragma_table_info(@table) WHERE name = @column LIMIT 1";
        cmd.Parameters.AddWithValue("@table", table);
        cmd.Parameters.AddWithValue("@column", column);
        return cmd.ExecuteScalar() is not null;
    }

    private static string HexString(SqliteDataReader reader, int ordinal)
    {
        // The hash column is stored as a blob in SQLite; convert to lowercase hex
        var value = reader.GetValue(ordinal);
        if (value is byte[] blob)
            return Convert.ToHexString(blob).ToLowerInvariant();
        return value?.ToString()?.ToLowerInvariant() ?? "";
    }

    private static string? DetermineMatchCriteria(SqliteConnection conn, PackageQuery query,
        string id, string name, string? moniker, long ownerRowId,
        string tagTable, string tagMapTable, string tagColumn, string ownerColumn,
        string cmdTable, string cmdMapTable, string cmdColumn,
        SearchSemantics semantics)
    {
        if (query.Tag is not null) return $"Tag: {query.Tag}";
        if (query.Command is not null) return $"Command: {query.Command}";
        if (query.Moniker is not null) return $"Moniker: {moniker ?? query.Moniker}";
        if (semantics == SearchSemantics.Single) return null;
        if (query.Query is null) return null;

        var q = query.Query;
        bool exact = query.Exact;
        if (MatchesText(id, q, exact) || MatchesText(name, q, exact))
            return null;

        if (moniker is not null && MatchesText(moniker, q, exact))
            return $"Moniker: {moniker}";

        var tag = FindMappedValue(conn, tagTable, tagMapTable, tagColumn, ownerColumn, ownerRowId, q, exact);
        if (tag is not null) return $"Tag: {tag}";

        var cmd = FindMappedValue(conn, cmdTable, cmdMapTable, cmdColumn, ownerColumn, ownerRowId, q, exact);
        if (cmd is not null) return $"Command: {cmd}";

        return null;
    }

    private static bool MatchesText(string text, string query, bool exact)
    {
        return exact
            ? text.Equals(query, StringComparison.OrdinalIgnoreCase)
            : text.Contains(query, StringComparison.OrdinalIgnoreCase);
    }

    private static string? FindMappedValue(SqliteConnection conn, string table, string mapTable,
        string valueName, string ownerColumn, long ownerRowId, string query, bool exact)
    {
        var likeParam = MatchParameter(query, exact);
        var sql = $"SELECT {table}.{valueName} FROM {mapTable} " +
                  $"JOIN {table} ON {mapTable}.{valueName} = {table}.rowid " +
                  $"WHERE {mapTable}.{ownerColumn} = @owner AND {table}.{valueName} LIKE @q ESCAPE '\\'";
        using var cmd = conn.CreateCommand();
        cmd.CommandText = sql;
        cmd.Parameters.AddWithValue("@owner", ownerRowId);
        cmd.Parameters.AddWithValue("@q", likeParam);
        using var reader = cmd.ExecuteReader();
        string? best = null;
        while (reader.Read())
        {
            var val = reader.GetString(0);
            if (best is null || val.Length < best.Length) best = val;
        }
        return best;
    }

    // Convenience overloads
    internal static string? DetermineMatchCriteriaV2(SqliteConnection conn, PackageQuery query,
        string id, string name, string? moniker, long packageRowId, SearchSemantics semantics) =>
        DetermineMatchCriteria(conn, query, id, name, moniker, packageRowId,
            "tags2", "tags2_map", "tag", "package",
            "commands2", "commands2_map", "command",
            semantics);

    internal static string? DetermineMatchCriteriaV1(SqliteConnection conn, PackageQuery query,
        string id, string name, string? moniker, long manifestRowId, SearchSemantics semantics) =>
        DetermineMatchCriteria(conn, query, id, name, moniker, manifestRowId,
            "tags", "tags_map", "tag", "manifest",
            "commands", "commands_map", "command",
            semantics);

    private static int MaxResults(PackageQuery query, SearchSemantics semantics)
    {
        if (semantics == SearchSemantics.Single) return 2;
        return Math.Max(query.Count ?? 50, 50);
    }

    // Internal row types
    internal record V2MatchRow
    {
        public long PackageRowId { get; init; }
        public required string Id { get; init; }
        public required string Name { get; init; }
        public string? Moniker { get; init; }
        public required string Version { get; init; }
        public required string PackageHash { get; init; }
        public string? MatchCriteria { get; init; }
    }

    internal record V1MatchRow
    {
        public long ManifestRowId { get; init; }
        public long PackageRowId { get; init; }
        public required string Id { get; init; }
        public required string Name { get; init; }
        public string? Moniker { get; init; }
        public required string Version { get; init; }
        public required string Channel { get; init; }
        public string? MatchCriteria { get; init; }
    }

    internal record V1VersionRow
    {
        public long ManifestRowId { get; init; }
        public required string Version { get; init; }
        public required string Channel { get; init; }
        public long? PathPart { get; init; }
        public string? ManifestHash { get; init; }
    }

    internal class V2VersionDataEntry
    {
        [YamlDotNet.Serialization.YamlMember(Alias = "v")]
        public string Version { get; set; } = "";
        [YamlDotNet.Serialization.YamlMember(Alias = "rP")]
        public string ManifestRelativePath { get; set; } = "";
        [YamlDotNet.Serialization.YamlMember(Alias = "s256H")]
        public string ManifestHash { get; set; } = "";
        // ARP version range covered by this catalog version. WinGet writes
        // these into versionData.mszyml so an installed ARP DisplayVersion
        // (which may be an MSI build number unrelated to the catalog
        // Version) can be mapped back to the catalog Version it
        // corresponds to.
        [YamlDotNet.Serialization.YamlMember(Alias = "aMiV")]
        public string? ArpMinVersion { get; set; }
        [YamlDotNet.Serialization.YamlMember(Alias = "aMaV")]
        public string? ArpMaxVersion { get; set; }
    }

    internal class V2VersionDataDocument
    {
        [YamlDotNet.Serialization.YamlMember(Alias = "vD")]
        public List<V2VersionDataEntry> Versions { get; set; } = [];
    }
}
