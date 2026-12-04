using System.Runtime.InteropServices;
using System.Security.Principal;
using System.Text.Json;
using System.Text.Json.Serialization;

namespace Devolutions.Pinget.Core;

internal record SourceStore
{
    public List<SourceRecord> Sources { get; set; } = [];

    public static SourceStore Default() => new()
    {
        Sources =
        [
            new SourceRecord
            {
                Name = "winget",
                Kind = SourceKind.PreIndexed,
                Arg = "https://cdn.winget.microsoft.com/cache",
                Identifier = "Microsoft.Winget.Source_8wekyb3d8bbwe",
                TrustLevel = "Trusted",
            },
            new SourceRecord
            {
                Name = "msstore",
                Kind = SourceKind.Rest,
                Arg = "https://storeedgefd.dsx.mp.microsoft.com/v9.0",
                Identifier = "StoreEdgeFD",
                TrustLevel = "Trusted",
            }
        ]
    };
}

internal enum EffectiveSourceMode
{
    Private,
    SystemWingetDirect,
    SystemWingetMirror
}

[JsonSerializable(typeof(SourceStore))]
[JsonSourceGenerationOptions(PropertyNamingPolicy = JsonKnownNamingPolicy.CamelCase, WriteIndented = true)]
internal partial class SourceStoreContext : JsonSerializerContext;

internal static class SourceStoreManager
{
    internal const string PackagedFamilyName = "Microsoft.DesktopAppInstaller_8wekyb3d8bbwe";
    internal const string PackagedName = "Microsoft.DesktopAppInstaller";

    private const string LegacyStoreFileName = "sources.json";
    private const string SystemWingetMirrorStoreFileName = "system-sources.json";
    private const string SystemWingetMirrorExportStampFileName = "system-sources.stamp";
    private const string PackagedSourcesFileName = "user_sources";
    private const string PackagedMetadataFileName = "sources_metadata";
    private const string LegacyPinsFileName = "pins.db";
    private const string PackagedPinsFileName = "pinning.db";

    public static string NormalizeAppRoot(string? appRoot)
    {
        if (!string.IsNullOrWhiteSpace(appRoot))
            return Path.GetFullPath(appRoot);

        var localAppData = Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData);
        if (!OperatingSystem.IsWindows())
            return Path.Combine(localAppData, "pinget");

        if (HasCurrentPackageIdentity())
            return Path.Combine(localAppData, "Packages", PackagedFamilyName, "LocalState");

        return Path.Combine(localAppData, "Devolutions", "Pinget");
    }

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = false)]
    private static extern int GetCurrentPackageFullName(ref uint packageFullNameLength, IntPtr packageFullName);

    private static bool HasCurrentPackageIdentity()
    {
        if (!OperatingSystem.IsWindows())
            return false;

        // APPMODEL_ERROR_NO_PACKAGE; documented Win32 error returned when the
        // calling process has no AppX package identity.
        const int AppModelErrorNoPackage = 15700;

        uint length = 0;
        var rc = GetCurrentPackageFullName(ref length, IntPtr.Zero);
        return rc != AppModelErrorNoPackage;
    }

    public static void EnsureAppDirs(string? appRoot = null)
    {
        var root = NormalizeAppRoot(appRoot);
        Directory.CreateDirectory(root);

        if (UsesPackagedLayout(root))
        {
            Directory.CreateDirectory(GetPackagedSourceCacheRoot(root));

            var userSourcesDirectory = Path.GetDirectoryName(GetPackagedUserSourcesPath(root));
            if (!string.IsNullOrWhiteSpace(userSourcesDirectory))
                Directory.CreateDirectory(userSourcesDirectory);
        }
        else
        {
            Directory.CreateDirectory(Path.Combine(root, "sources"));
        }
    }

    public static string SourceStateDir(SourceRecord source, string? appRoot = null, bool identifierKeyed = false)
    {
        var root = NormalizeAppRoot(appRoot);
        if (UsesPackagedLayout(root))
        {
            return Path.Combine(
                root,
                ToPackagedSourceType(source.Kind),
                SanitizePathSegment(source.Identifier));
        }

        if (identifierKeyed)
            return Path.Combine(root, "sources", SanitizePathSegment(source.Identifier));

        return Path.Combine(root, "sources", SanitizePathSegment(source.Name));
    }

    public static string SourceInstalledDbPath(SourceRecord source, string? appRoot = null, bool identifierKeyed = false)
    {
        var root = NormalizeAppRoot(appRoot);
        if (UsesPackagedLayout(root))
            return Path.Combine(root, SanitizePathSegment(source.Identifier), "installed.db");

        return Path.Combine(SourceStateDir(source, root, identifierKeyed), "installed.db");
    }

    public static string PinsDbPath(string? appRoot = null)
    {
        var root = NormalizeAppRoot(appRoot);
        return Path.Combine(root, UsesPackagedLayout(root) ? PackagedPinsFileName : LegacyPinsFileName);
    }

    public static SourceStore Load(string? appRoot = null)
    {
        var root = NormalizeAppRoot(appRoot);
        if (UsesPackagedLayout(root))
        {
            var store = LoadPackagedStore(root);
            if (store is not null)
                return store;
        }

        var legacyPath = Path.Combine(root, LegacyStoreFileName);
        if (!File.Exists(legacyPath))
            return SourceStore.Default();

        var json = File.ReadAllText(legacyPath);
        return JsonSerializer.Deserialize(json, SourceStoreContext.Default.SourceStore) ?? SourceStore.Default();
    }

    internal static (EffectiveSourceMode Mode, SourceStore Store) LoadEffective(string appRoot, SourceMode sourceMode)
    {
        if (UsesSystemWingetSourceCommands(appRoot))
            return (EffectiveSourceMode.SystemWingetDirect, SystemWingetSourceStore.Load());

        return sourceMode switch
        {
            SourceMode.Private => (EffectiveSourceMode.Private, Load(appRoot)),
            SourceMode.SystemWingetMirror => (EffectiveSourceMode.SystemWingetMirror, LoadOrRefreshSystemWingetMirrorStore(appRoot, forceRefresh: false)),
            _ => TryLoadAutoSystemWingetMirror(appRoot),
        };
    }

    private static (EffectiveSourceMode Mode, SourceStore Store) TryLoadAutoSystemWingetMirror(string appRoot)
    {
        try
        {
            return (EffectiveSourceMode.SystemWingetMirror, LoadOrRefreshSystemWingetMirrorStore(appRoot, forceRefresh: false));
        }
        catch
        {
            return (EffectiveSourceMode.Private, Load(appRoot));
        }
    }

    /// <summary>
    /// Freshness follows a stamp that only a successful <c>winget source export</c> writes. The
    /// mirror store file itself is rewritten by ordinary pre-indexed metadata saves, so its
    /// timestamp would let index activity keep a stale source list looking fresh forever.
    /// </summary>
    internal static bool SystemWingetMirrorIsFresh(string appRoot, TimeSpan maxAge)
    {
        if (!File.Exists(SystemWingetMirrorStorePath(appRoot)))
            return false;

        var stamp = SystemWingetMirrorExportStampPath(appRoot);
        if (!File.Exists(stamp))
            return false;

        var age = DateTime.UtcNow - File.GetLastWriteTimeUtc(stamp);
        return age >= TimeSpan.Zero && age < maxAge;
    }

    private static string SystemWingetMirrorExportStampPath(string appRoot) =>
        Path.Combine(NormalizeAppRoot(appRoot), SystemWingetMirrorExportStampFileName);

    /// <summary>
    /// A stamp that cannot be written only costs the export gate, so it must not fail the export
    /// that just succeeded.
    /// </summary>
    internal static void StampSystemWingetMirrorExport(string appRoot)
    {
        try
        {
            File.WriteAllText(SystemWingetMirrorExportStampPath(appRoot), DateTime.UtcNow.ToString("O"));
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or System.Security.SecurityException)
        {
        }
    }

    internal static SourceStore RefreshSystemWingetMirrorStore(string appRoot)
    {
        // The prior mirror only contributes cached refresh metadata, so an unreadable one is dropped.
        var prior = TryLoadSystemWingetMirrorStore(appRoot) ?? SourceStore.Default();
        var exported = SystemWingetSourceStore.Load();
        MergeSourceCacheMetadata(exported, prior);
        SaveSystemWingetMirrorStore(appRoot, exported);
        StampSystemWingetMirrorExport(appRoot);
        return exported;
    }

    internal static void SaveSystemWingetMirrorStore(string appRoot, SourceStore store)
    {
        Directory.CreateDirectory(NormalizeAppRoot(appRoot));
        var json = JsonSerializer.Serialize(store, SourceStoreContext.Default.SourceStore);
        File.WriteAllText(SystemWingetMirrorStorePath(appRoot), json);
    }

    private static SourceStore LoadOrRefreshSystemWingetMirrorStore(string appRoot, bool forceRefresh)
    {
        // The mirror is only a cache of `winget source export`: an unreadable one (say, cut short
        // by an interrupted write) is re-exported rather than failing every open from then on.
        if (!forceRefresh && TryLoadSystemWingetMirrorStore(appRoot) is { } cached)
            return cached;

        return RefreshSystemWingetMirrorStore(appRoot);
    }

    private static SourceStore? TryLoadSystemWingetMirrorStore(string appRoot)
    {
        try
        {
            return LoadSystemWingetMirrorStore(appRoot);
        }
        catch (Exception ex) when (ex is JsonException or InvalidOperationException or IOException or UnauthorizedAccessException)
        {
            return null;
        }
    }

    private static SourceStore? LoadSystemWingetMirrorStore(string appRoot)
    {
        var path = SystemWingetMirrorStorePath(appRoot);
        if (!File.Exists(path))
            return null;

        var json = File.ReadAllText(path);
        return JsonSerializer.Deserialize(json, SourceStoreContext.Default.SourceStore)
            ?? throw new InvalidOperationException("Failed to parse system WinGet mirror source store.");
    }

    private static string SystemWingetMirrorStorePath(string appRoot) =>
        Path.Combine(NormalizeAppRoot(appRoot), SystemWingetMirrorStoreFileName);

    internal static void MergeSourceCacheMetadata(SourceStore target, SourceStore prior)
    {
        foreach (var source in target.Sources)
        {
            // Sources may share an identifier (a mirror of the winget CDN carries the same package
            // family name), so match on the argument too: ETag, Last-Modified, the source version,
            // and signing pins describe what was configured/fetched for that URL, and a source
            // re-added elsewhere must not inherit them.
            var previous = prior.Sources.FirstOrDefault(candidate =>
                    string.Equals(candidate.Identifier, source.Identifier, StringComparison.OrdinalIgnoreCase) &&
                    SameSourceArgument(candidate.Arg, source.Arg))
                ?? prior.Sources.FirstOrDefault(candidate =>
                    string.Equals(candidate.Name, source.Name, StringComparison.OrdinalIgnoreCase) &&
                    SameSourceArgument(candidate.Arg, source.Arg));
            if (previous is null)
                continue;

            source.LastUpdate = previous.LastUpdate;
            source.SourceVersion = previous.SourceVersion;
            source.ETag = previous.ETag;
            source.LastModified = previous.LastModified;
            if (!string.IsNullOrWhiteSpace(previous.Publisher))
                source.Publisher = previous.Publisher;
            if (previous.TrustedCa.Count > 0)
                source.TrustedCa = [.. previous.TrustedCa];
            if (previous.CertThumbprints.Count > 0)
                source.CertThumbprints = [.. previous.CertThumbprints];
            if (previous.ArtifactSigningPublisherIds.Count > 0)
                source.ArtifactSigningPublisherIds = [.. previous.ArtifactSigningPublisherIds];
        }
    }

    private static bool SameSourceArgument(string left, string right) =>
        string.Equals(left.Trim().TrimEnd('/'), right.Trim().TrimEnd('/'), StringComparison.OrdinalIgnoreCase);

    internal static bool UsesSystemWingetSourceCommands(string? appRoot)
    {
        if (!OperatingSystem.IsWindows())
            return false;

        var root = NormalizeAppRoot(appRoot);
        if (!UsesPackagedLayout(root))
            return false;

        var userSourcesPath = GetPackagedUserSourcesPath(root);
        var userSourcesYaml = File.Exists(userSourcesPath) ? File.ReadAllText(userSourcesPath) : null;
        return SystemWingetSourceStore.IsSecureSettingsStub(userSourcesYaml);
    }

    public static void Save(SourceStore store, string? appRoot = null)
    {
        var root = NormalizeAppRoot(appRoot);
        if (UsesSystemWingetSourceCommands(root))
            throw new InvalidOperationException("System WinGet source settings must be modified through winget.");

        if (UsesPackagedLayout(root))
        {
            SavePackagedStore(root, store);
            return;
        }

        var path = Path.Combine(root, LegacyStoreFileName);
        var json = JsonSerializer.Serialize(store, SourceStoreContext.Default.SourceStore);
        File.WriteAllText(path, json);
    }

    internal static bool UsesPackagedLayout(string? appRoot)
    {
        if (!OperatingSystem.IsWindows())
            return false;

        if (!TryGetPackagedLocalStateRoot(NormalizeAppRoot(appRoot), out _))
            return false;

        return true;
    }

    internal static string GetPackagedUserSourcesPath(string? appRoot)
    {
        var root = NormalizeAppRoot(appRoot);
        TryGetPackagedLocalStateRoot(root, out _);
        return Path.Combine(GetPackagedSecureSettingsRoot(), PackagedSourcesFileName);
    }

    internal static string GetPackagedUserSettingsPath(string? appRoot) =>
        Path.Combine(NormalizeAppRoot(appRoot), "settings.json");

    internal static string GetPackagedFileCacheRoot(string? appRoot) =>
        Path.Combine(NormalizeAppRoot(appRoot), "Microsoft", "Windows Package Manager");

    internal static SourceStore? ParsePackagedSourceStore(string? userSourcesYaml, string? metadataYaml)
    {
        if (string.IsNullOrWhiteSpace(userSourcesYaml) && string.IsNullOrWhiteSpace(metadataYaml))
            return null;

        var store = SourceStore.Default();
        var sources = store.Sources.ToDictionary(source => source.Name, StringComparer.OrdinalIgnoreCase);

        foreach (var sourceNode in EnumerateYamlSources(userSourcesYaml))
        {
            var name = GetYamlScalar(sourceNode, "Name");
            if (string.IsNullOrWhiteSpace(name))
                continue;

            if (GetYamlBool(sourceNode, "IsTombstone"))
            {
                sources.Remove(name);
                continue;
            }

            if (!TryMapSourceRecord(sourceNode, out var mapped))
                continue;

            sources[name] = mapped;
        }

        foreach (var sourceNode in EnumerateYamlSources(metadataYaml))
        {
            var name = GetYamlScalar(sourceNode, "Name");
            if (string.IsNullOrWhiteSpace(name) || !sources.TryGetValue(name, out var source))
                continue;

            if (TryGetYamlDateTime(sourceNode, "LastUpdate", out var lastUpdate))
                source.LastUpdate = lastUpdate;

            var sourceVersion = GetYamlScalar(sourceNode, "SourceVersion");
            if (!string.IsNullOrWhiteSpace(sourceVersion))
                source.SourceVersion = sourceVersion;

            var eTag = GetYamlScalar(sourceNode, "ETag");
            if (!string.IsNullOrWhiteSpace(eTag))
                source.ETag = eTag;

            var lastModified = GetYamlScalar(sourceNode, "LastModified");
            if (!string.IsNullOrWhiteSpace(lastModified))
                source.LastModified = lastModified;
        }

        // Like WinGet's SourceList (a stable sort on Priority), higher priorities come first and
        // sources of equal priority keep their listed order.
        store.Sources = sources.Values
            .OrderByDescending(source => source.Priority)
            .ToList();
        return store;
    }

    internal static SourceStore? LoadPackagedStoreFromStreams(string? userSourcesYaml, string? metadataYaml)
    {
        if (SystemWingetSourceStore.IsSecureSettingsStub(userSourcesYaml))
            return SystemWingetSourceStore.Load();

        return ParsePackagedSourceStore(userSourcesYaml, metadataYaml);
    }

    private static SourceStore? LoadPackagedStore(string root)
    {
        var userSourcesPath = GetPackagedUserSourcesPath(root);
        var metadataPath = Path.Combine(root, PackagedMetadataFileName);

        var userSourcesYaml = File.Exists(userSourcesPath) ? File.ReadAllText(userSourcesPath) : null;
        var metadataYaml = File.Exists(metadataPath) ? File.ReadAllText(metadataPath) : null;
        return LoadPackagedStoreFromStreams(userSourcesYaml, metadataYaml);
    }

    private static void SavePackagedStore(string root, SourceStore store)
    {
        var userSourcesPath = GetPackagedUserSourcesPath(root);
        var userSourcesDirectory = Path.GetDirectoryName(userSourcesPath);
        if (!string.IsNullOrWhiteSpace(userSourcesDirectory))
            Directory.CreateDirectory(userSourcesDirectory);
        File.WriteAllText(userSourcesPath, RenderPackagedUserSourcesYaml(store));

        File.WriteAllText(Path.Combine(root, PackagedMetadataFileName), RenderPackagedMetadataYaml(store));
    }

    internal static string RenderPackagedUserSourcesYaml(SourceStore store)
    {
        // A removed default source is only remembered as a tombstone; without one the
        // defaults come back on the next load (WinGet SourceList::RemoveSource).
        var tombstones = SourceStore.Default().Sources
            .Where(defaultSource => !store.Sources.Any(source =>
                string.Equals(source.Name, defaultSource.Name, StringComparison.OrdinalIgnoreCase)))
            .Select(defaultSource => new Dictionary<string, object?>
            {
                ["Name"] = defaultSource.Name,
                ["Type"] = "",
                ["Arg"] = "",
                ["Data"] = "",
                ["IsTombstone"] = true,
            });

        var sourceDocument = new Dictionary<string, object?>
        {
            ["Sources"] = store.Sources.Select(source => new Dictionary<string, object?>
            {
                ["Name"] = source.Name,
                ["Type"] = ToPackagedSourceType(source.Kind),
                ["Arg"] = source.Arg,
                ["Data"] = source.Identifier,
                // WinGet's SourceList reads the identifier from `Identifier`, never from `Data`.
                ["Identifier"] = source.Identifier,
                ["TrustLevel"] = ToPackagedTrustLevel(source.TrustLevel),
                ["Explicit"] = source.Explicit,
                ["Priority"] = source.Priority,
                ["IsTombstone"] = false,
            }).Concat(tombstones).ToList(),
        };

        return YamlEmitter.EmitDocument(sourceDocument);
    }

    internal static string RenderPackagedMetadataYaml(SourceStore store)
    {
        var metadataDocument = new Dictionary<string, object?>
        {
            ["Sources"] = store.Sources.Select(source => new Dictionary<string, object?>
            {
                ["Name"] = source.Name,
                ["LastUpdate"] = source.LastUpdate.HasValue
                    ? new DateTimeOffset(source.LastUpdate.Value).ToUnixTimeSeconds()
                    : null,
                ["SourceVersion"] = source.SourceVersion,
                ["ETag"] = source.ETag,
                ["LastModified"] = source.LastModified,
            }).Where(entry => entry["LastUpdate"] is not null ||
                              entry["SourceVersion"] is not null ||
                              entry["ETag"] is not null ||
                              entry["LastModified"] is not null).ToList(),
        };

        return YamlEmitter.EmitDocument(metadataDocument);
    }

    private static bool TryGetPackagedLocalStateRoot(string root, out string localStateRoot)
    {
        var directory = new DirectoryInfo(Path.GetFullPath(root));
        if (!directory.Name.Equals("LocalState", StringComparison.OrdinalIgnoreCase) ||
            directory.Parent?.Name is null ||
            !directory.Parent.Name.Equals(PackagedFamilyName, StringComparison.OrdinalIgnoreCase) ||
            directory.Parent.Parent?.Name is null ||
            !directory.Parent.Parent.Name.Equals("Packages", StringComparison.OrdinalIgnoreCase) ||
            directory.Parent.Parent.Parent?.FullName is null)
        {
            localStateRoot = string.Empty;
            return false;
        }

        localStateRoot = directory.FullName;
        return true;
    }

    private static string GetPackagedSecureSettingsRoot()
    {
        var programData = Environment.GetFolderPath(Environment.SpecialFolder.CommonApplicationData);
        var sid = OperatingSystem.IsWindows()
            ? WindowsIdentity.GetCurrent().User?.Value ?? "UnknownSid"
            : "UnknownSid";
        return Path.Combine(programData, "Microsoft", "WinGet", sid, "settings", "pkg", PackagedName);
    }

    private static string GetPackagedSourceCacheRoot(string root) =>
        Path.Combine(root, "Microsoft", "Windows Package Manager");

    private static IEnumerable<Dictionary<string, string?>> EnumerateYamlSources(string? yaml)
    {
        if (string.IsNullOrWhiteSpace(yaml))
            yield break;

        Dictionary<string, string?>? current = null;
        foreach (var rawLine in yaml.Replace("\r\n", "\n").Split('\n'))
        {
            var line = rawLine.TrimEnd();
            var trimmed = line.Trim();
            if (string.IsNullOrWhiteSpace(trimmed) || trimmed.StartsWith('#') ||
                string.Equals(trimmed, "Sources:", StringComparison.OrdinalIgnoreCase))
            {
                continue;
            }

            if (trimmed.StartsWith("- ", StringComparison.Ordinal))
            {
                if (current is not null)
                    yield return current;

                current = new Dictionary<string, string?>(StringComparer.OrdinalIgnoreCase);
                AddYamlKeyValue(current, trimmed[2..]);
                continue;
            }

            if (current is not null)
                AddYamlKeyValue(current, trimmed);
        }

        if (current is not null)
            yield return current;
    }

    private static bool TryMapSourceRecord(Dictionary<string, string?> yamlSource, out SourceRecord source)
    {
        source = null!;
        var name = GetYamlScalar(yamlSource, "Name");
        var type = GetYamlScalar(yamlSource, "Type");
        var arg = GetYamlScalar(yamlSource, "Arg");
        if (string.IsNullOrWhiteSpace(name) || string.IsNullOrWhiteSpace(type) || string.IsNullOrWhiteSpace(arg))
            return false;

        if (!TryMapSourceKind(type, out var kind))
            return false;

        source = new SourceRecord
        {
            Name = name,
            Kind = kind,
            Arg = arg,
            Identifier = GetYamlScalar(yamlSource, "Identifier") ?? GetYamlScalar(yamlSource, "Data") ?? name,
            TrustLevel = MapYamlTrustLevel(yamlSource),
            Explicit = GetYamlBool(yamlSource, "Explicit"),
            Priority = GetYamlInt(yamlSource, "Priority") ?? 0,
        };

        return true;
    }

    private static bool TryMapSourceKind(string type, out SourceKind kind)
    {
        if (string.Equals(type, "Microsoft.PreIndexed.Package", StringComparison.OrdinalIgnoreCase))
        {
            kind = SourceKind.PreIndexed;
            return true;
        }

        if (string.Equals(type, "Pinget.PreIndexed.Homebrew", StringComparison.OrdinalIgnoreCase))
        {
            kind = SourceKind.HomebrewPreIndexed;
            return true;
        }

        if (string.Equals(type, "Microsoft.Rest", StringComparison.OrdinalIgnoreCase))
        {
            kind = SourceKind.Rest;
            return true;
        }

        kind = default;
        return false;
    }

    private static string ToPackagedSourceType(SourceKind kind) => kind switch
    {
        SourceKind.PreIndexed => "Microsoft.PreIndexed.Package",
        SourceKind.HomebrewPreIndexed => "Pinget.PreIndexed.Homebrew",
        SourceKind.Rest => "Microsoft.Rest",
        _ => throw new InvalidOperationException($"Unsupported source kind: {kind}"),
    };

    private static int ToPackagedTrustLevel(string trustLevel) =>
        string.Equals(trustLevel, "Trusted", StringComparison.OrdinalIgnoreCase) ? 1 : 0;

    private static string MapYamlTrustLevel(Dictionary<string, string?> yamlSource)
    {
        var raw = GetYamlValue(yamlSource, "TrustLevel");
        return raw switch
        {
            string trust when int.TryParse(trust, out var numericTrustLevel) && numericTrustLevel > 0 => "Trusted",
            string trust when trust.Equals("Trusted", StringComparison.OrdinalIgnoreCase) => "Trusted",
            _ => "None",
        };
    }

    private static string? GetYamlValue(Dictionary<string, string?> yamlSource, string key) =>
        yamlSource.TryGetValue(key, out var value) ? value : null;

    private static string? GetYamlScalar(Dictionary<string, string?> yamlSource, string key) =>
        GetYamlValue(yamlSource, key);

    private static bool GetYamlBool(Dictionary<string, string?> yamlSource, string key)
    {
        var value = GetYamlValue(yamlSource, key);
        return value switch
        {
            string text when bool.TryParse(text, out var parsed) => parsed,
            _ => false,
        };
    }

    private static int? GetYamlInt(Dictionary<string, string?> yamlSource, string key)
    {
        var value = GetYamlValue(yamlSource, key);
        return value switch
        {
            string text when int.TryParse(text, out var parsed) => parsed,
            _ => null,
        };
    }

    private static bool TryGetYamlDateTime(Dictionary<string, string?> yamlSource, string key, out DateTime value)
    {
        var raw = GetYamlValue(yamlSource, key);
        switch (raw)
        {
            case string text when long.TryParse(text, out var parsedUnixSeconds):
                value = DateTimeOffset.FromUnixTimeSeconds(parsedUnixSeconds).UtcDateTime;
                return true;
            case string text when DateTime.TryParse(text, out var parsedDateTime):
                value = parsedDateTime.ToUniversalTime();
                return true;
            default:
                value = default;
                return false;
        }
    }

    private static void AddYamlKeyValue(Dictionary<string, string?> yamlSource, string line)
    {
        var separatorIndex = line.IndexOf(':');
        if (separatorIndex <= 0)
            return;

        var key = line[..separatorIndex].Trim();
        var value = line[(separatorIndex + 1)..].Trim();
        yamlSource[key] = UnquoteYamlScalar(value);
    }

    /// <summary>
    /// Reads a flow scalar: single-quoted (<c>''</c> is a literal <c>'</c>), double-quoted
    /// (backslash escapes), or plain.
    /// </summary>
    internal static string UnquoteYamlScalar(string value)
    {
        if (string.IsNullOrEmpty(value))
            return string.Empty;

        if (value.Length >= 2 && value.StartsWith('\'') && value.EndsWith('\''))
            return value[1..^1].Replace("''", "'");

        if (value.Length >= 2 && value.StartsWith('"') && value.EndsWith('"'))
            return UnescapeYamlDoubleQuoted(value[1..^1]);

        return value;
    }

    private static string UnescapeYamlDoubleQuoted(string value)
    {
        var result = new System.Text.StringBuilder(value.Length);
        for (var i = 0; i < value.Length; i++)
        {
            var ch = value[i];
            if (ch != '\\')
            {
                result.Append(ch);
                continue;
            }

            if (i + 1 >= value.Length)
            {
                result.Append('\\');
                break;
            }

            var escape = value[++i];
            var hexDigits = escape switch { 'x' => 2, 'u' => 4, 'U' => 8, _ => 0 };
            if (hexDigits > 0)
            {
                var digits = i + hexDigits < value.Length ? value.Substring(i + 1, hexDigits) : null;
                if (digits is not null &&
                    uint.TryParse(digits, System.Globalization.NumberStyles.AllowHexSpecifier, System.Globalization.CultureInfo.InvariantCulture, out var code) &&
                    code <= 0x10FFFF && (code < 0xD800 || code > 0xDFFF))
                {
                    result.Append(char.ConvertFromUtf32((int)code));
                    i += hexDigits;
                }
                else
                {
                    result.Append('\\').Append(escape);
                }

                continue;
            }

            switch (escape)
            {
                case '0': result.Append('\0'); break;
                case 'a': result.Append('\a'); break;
                case 'b': result.Append('\b'); break;
                case 't' or '\t': result.Append('\t'); break;
                case 'n': result.Append('\n'); break;
                case 'v': result.Append('\v'); break;
                case 'f': result.Append('\f'); break;
                case 'r': result.Append('\r'); break;
                case 'e': result.Append('\u001b'); break;
                case ' ': result.Append(' '); break;
                case '"': result.Append('"'); break;
                case '/': result.Append('/'); break;
                case '\\': result.Append('\\'); break;
                case 'N': result.Append('\u0085'); break;
                case '_': result.Append((char)0x00A0); break;
                case 'L': result.Append((char)0x2028); break;
                case 'P': result.Append((char)0x2029); break;
                default: result.Append('\\').Append(escape); break;
            }
        }

        return result.ToString();
    }

    /// <summary>
    /// Turns a source name or identifier (a REST server picks its SourceIdentifier) into a single
    /// Windows-safe directory name: path and wildcard characters and control characters become
    /// <c>_</c>, and trailing dots and spaces (which Windows drops) are trimmed. A name that is still
    /// unsafe — empty or dot-only (it would name the parent directory), a reserved device name, a
    /// leading space, or too long — is prefixed with <c>_</c>, falling back to <c>_</c> alone.
    /// </summary>
    internal static string SanitizePathSegment(string value)
    {
        var replaced = string.Concat(value.Select(c => char.IsControl(c) || @"\/:*?""<>|".Contains(c) ? '_' : c));
        var trimmed = replaced.TrimEnd('.', ' ');
        if (Repository.IsSafeFileName(trimmed))
            return trimmed;
        var prefixed = "_" + trimmed;
        return Repository.IsSafeFileName(prefixed) ? prefixed : "_";
    }
}
