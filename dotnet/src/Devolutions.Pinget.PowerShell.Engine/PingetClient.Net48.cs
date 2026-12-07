#if NET48
using System.Collections;
using System.Globalization;
using System.Runtime.InteropServices;
using System.Text.Json;
using System.Text.Json.Nodes;
using Devolutions.Pinget.ComInterop;
using Devolutions.Pinget.PowerShell.Engine.PSObjects;

namespace Devolutions.Pinget.PowerShell.Engine;

public sealed class PingetClient : IDisposable
{
    private readonly NativePingetComLibrary _library;
    private readonly PingetPackageManager _packageManager;

    private PingetClient(NativePingetComLibrary library, PingetPackageManager packageManager)
    {
        _library = library;
        _packageManager = packageManager;
    }

    public static PingetClient Open(object? options = null)
    {
        if (options is not null)
            throw new NotSupportedException("Windows PowerShell uses the native Pinget COM bridge and does not accept managed repository options.");

        var library = NativePingetComLibrary.LoadFromDefaultLocation();
        try
        {
            return new PingetClient(library, InvokeNative(library.CreatePackageManager));
        }
        catch
        {
            library.Dispose();
            throw;
        }
    }

    public void Dispose()
    {
        _packageManager.Dispose();
        _library.Dispose();
    }

    public string GetVersion() => InvokeNative(_packageManager.GetVersion);

    public CollectionResult<PSSourceResult> GetSources(string? name = null)
    {
        var sourceArray = JsonNode.Parse(InvokeNative(_packageManager.ListSourcesJson)) as JsonArray
            ?? throw new InvalidOperationException("The native Pinget COM bridge returned invalid source data.");

        var sources = sourceArray
            .OfType<JsonObject>()
            .Select(ToSourceResult)
            .Where(source => string.IsNullOrWhiteSpace(name) || string.Equals(source.Name, name, StringComparison.OrdinalIgnoreCase))
            .ToList();

        if (!string.IsNullOrWhiteSpace(name) && sources.Count == 0)
            throw new InvalidOperationException($"Source '{name}' not found.");

        return new CollectionResult<PSSourceResult>(sources, Array.Empty<string>());
    }

    public void AddSource(
        string name,
        string argument,
        string? type,
        PSSourceTrustLevel trustLevel,
        bool explicitSource,
        int priority,
        string? publisher = null,
        IReadOnlyList<string>? trustedCa = null,
        IReadOnlyList<string>? certThumbprints = null,
        IReadOnlyList<string>? artifactSigningPublisherIds = null,
        bool autoPin = false)
    {
        var isHomebrew = string.Equals(type, "Pinget.PreIndexed.Homebrew", StringComparison.OrdinalIgnoreCase) ||
            string.Equals(type, "homebrew", StringComparison.OrdinalIgnoreCase);
        if (isHomebrew)
        {
            if (string.IsNullOrWhiteSpace(publisher) && !autoPin)
                throw new InvalidOperationException("-Publisher or -AutoPin is required for Pinget Homebrew sources.");
            if (trustLevel != PSSourceTrustLevel.Default || explicitSource || priority != 0)
                throw new InvalidOperationException("-TrustLevel, -Explicit, and -Priority are not supported for Pinget Homebrew sources.");
        }

        var request = new JsonObject
        {
            ["name"] = name,
            ["argument"] = argument,
            // Like WinGet, an omitted source type means Microsoft.PreIndexed.Package.
            ["type"] = string.IsNullOrWhiteSpace(type) ? "Microsoft.PreIndexed.Package" : type,
            ["trustLevel"] = trustLevel == PSSourceTrustLevel.Default ? "None" : trustLevel.ToString(),
            ["explicit"] = explicitSource,
            ["priority"] = priority,
            ["autoPin"] = autoPin,
        };
        SetIfNotNull(request, "publisher", Normalize(publisher));
        SetStringArrayIfAny(request, "trustedCa", trustedCa);
        SetStringArrayIfAny(request, "certThumbprints", certThumbprints);
        SetStringArrayIfAny(request, "artifactSigningPublisherIds", artifactSigningPublisherIds);

        InvokeNative(() => _packageManager.AddSourceJson(ToJsonString(request)));
    }

    public void RemoveSource(string name) => InvokeNative(() => _packageManager.RemoveSource(name));

    public void ResetSource(string? name, bool all) => InvokeNative(() => _packageManager.ResetSource(name, all));

    public CollectionResult<PSFoundCatalogPackage> FindPackages(
        string? id,
        string? name,
        string? moniker,
        string? source,
        string[]? query,
        string? tag,
        string? command,
        uint count,
        PSPackageFieldMatchOption matchOption)
    {
        var response = RequiredObject(InvokeNative(() => _packageManager.SearchJson(ToJsonString(BuildPackageQuery(id, name, moniker, source, query, tag, command, count, matchOption)))));
        var items = RequiredArray(response, "Matches")
            .OfType<JsonObject>()
            .Select(match => new PSFoundCatalogPackage(
                RequiredString(match, "Id"),
                RequiredString(match, "Name"),
                RequiredString(match, "SourceName"),
                OptionalString(match, "Moniker"),
                OptionalString(match, "Version"),
                OptionalString(match, "MatchCriteria"),
                OptionalString(match, "Channel")));

        items = PSEnumMapping.FilterByMatchOption(items, matchOption, id, name, moniker);

        return new CollectionResult<PSFoundCatalogPackage>(items.ToList(), WarningsFrom(response), Bool(response, "Truncated"));
    }

    public CollectionResult<PSInstalledCatalogPackage> GetInstalledPackages(
        string? id,
        string? name,
        string? moniker,
        string? source,
        string[]? query,
        string? tag,
        string? command,
        uint count,
        PSPackageFieldMatchOption matchOption)
    {
        var response = RequiredObject(InvokeNative(() => _packageManager.ListJson(ToJsonString(BuildListQuery(id, name, moniker, source, query, tag, command, count, matchOption)))));
        var items = RequiredArray(response, "Matches")
            .OfType<JsonObject>()
            .Select(match => new PSInstalledCatalogPackage(
                RequiredString(match, "Id"),
                RequiredString(match, "Name"),
                OptionalString(match, "SourceName") ?? string.Empty,
                null,
                RequiredString(match, "InstalledVersion"),
                OptionalString(match, "AvailableVersion") is { } availableVersion ? new[] { availableVersion } : Array.Empty<string>(),
                OptionalString(match, "Publisher"),
                OptionalString(match, "Scope"),
                StringArray(match, "PackageFamilyNames"),
                StringArray(match, "ProductCodes")));

        items = PSEnumMapping.FilterByMatchOption(items, matchOption, id, name, null);

        return new CollectionResult<PSInstalledCatalogPackage>(items.ToList(), WarningsFrom(response), Bool(response, "Truncated"));
    }

    public CommandResult<PSDownloadResult> DownloadPackage(
        PSCatalogPackage? inputObject,
        string? version,
        string? id,
        string? name,
        string? moniker,
        string? source,
        string[]? query,
        bool allowHashMismatch,
        bool skipDependencies,
        string? locale,
        PSPackageInstallScope scope,
        PSProcessorArchitecture architecture,
        PSPackageInstallerType installerType,
        string? downloadDirectory,
        bool skipMicrosoftStoreLicense,
        PSWindowsPlatform platform,
        string? targetOsVersion,
        PSPackageFieldMatchOption matchOption = PSPackageFieldMatchOption.EqualsCaseInsensitive)
    {
        var warnings = new List<string>();
        AddDownloadCompatibilityWarnings(warnings, skipDependencies, skipMicrosoftStoreLicense);
        var queryObject = BuildTargetQuery(inputObject, id, name, moniker, source, query, matchOption);
        SetIfNotNull(queryObject, "version", Normalize(version) ?? GetCatalogVersion(inputObject));
        SetIfNotNull(queryObject, "locale", locale);
        SetIfNotNull(queryObject, "installer_architecture", architecture == PSProcessorArchitecture.Default ? null : architecture.ToString());
        SetIfNotNull(queryObject, "installer_type", installerType == PSPackageInstallerType.Default ? null : installerType.ToString());
        SetIfNotNull(queryObject, "install_scope", PSEnumMapping.ToInstallScope(scope));
        SetIfNotNull(queryObject, "platform", ToInstallerPlatform(platform));
        SetIfNotNull(queryObject, "os_version", Normalize(targetOsVersion));

        var request = new JsonObject
        {
            ["query"] = queryObject,
            ["skip_dependencies"] = skipDependencies,
            ["ignore_security_hash"] = allowHashMismatch,
            // WinGet's DownloadOptions accept package agreements by default.
            ["accept_package_agreements"] = true,
        };
        var outputDirectory = string.IsNullOrWhiteSpace(downloadDirectory)
            ? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), "Downloads")
            : downloadDirectory!;

        var response = RequiredObject(InvokeNative(() => _packageManager.DownloadInstallerJson(ToJsonString(request), outputDirectory)));
        var manifest = RequiredObject(response, "manifest");
        var installerPath = RequiredString(response, "installer_path");
        var manifestPath = OptionalString(response, "manifest_path");
        return new CommandResult<PSDownloadResult>(
            new PSDownloadResult
            {
                Id = RequiredString(manifest, "id"),
                Name = RequiredString(manifest, "name"),
                Source = OptionalString(queryObject, "source") ?? inputObject?.Source ?? string.Empty,
                CorrelationData = installerPath,
                Status = "Ok",
                Version = RequiredString(manifest, "version"),
                DownloadDirectory = outputDirectory,
                DownloadedInstallerPath = installerPath,
                DownloadedManifestPath = manifestPath,
            },
            warnings);
    }

    public JsonObject GetUserSettings() => RequiredObject(InvokeNative(_packageManager.GetUserSettingsJson));

    public JsonObject SetUserSettings(JsonObject userSettings, bool merge) =>
        RequiredObject(InvokeNative(() => _packageManager.SetUserSettingsJson(ToJsonString(userSettings), merge)));

    public bool TestUserSettings(JsonObject expected, bool ignoreNotSet) =>
        InvokeNative(() => _packageManager.TestUserSettingsJson(ToJsonString(expected), ignoreNotSet));

    public JsonObject GetAdminSettings() => RequiredObject(InvokeNative(_packageManager.GetAdminSettingsJson));

    public void SetAdminSetting(string name, bool enabled) => InvokeNative(() => _packageManager.SetAdminSetting(name, enabled));

    public void AssertPackageManager(string? version, bool latest, bool includePrerelease)
    {
        var issues = new List<string>();

        if (!string.IsNullOrWhiteSpace(version) &&
            !string.Equals(version, GetVersion(), StringComparison.OrdinalIgnoreCase))
        {
            issues.Add($"Requested version '{version}' does not match Pinget version '{GetVersion()}'.");
        }

        try
        {
            _ = InvokeNative(_packageManager.GetDefaultAppRoot);
            _ = InvokeNative(_packageManager.ListSourcesJson);
            _ = InvokeNative(_packageManager.GetAdminSettingsJson);
            _ = InvokeNative(_packageManager.GetUserSettingsJson);
        }
        catch (Exception ex)
        {
            issues.Add(ex.Message);
        }

        if (issues.Count != 0)
            throw new InvalidOperationException(string.Join(Environment.NewLine, issues));
    }

    public CommandResult<int> RepairPackageManager(string? version, bool latest, bool includePrerelease, bool allUsers, bool force)
    {
        var warnings = new List<string>();
        if (!string.IsNullOrWhiteSpace(version) &&
            !string.Equals(version, GetVersion(), StringComparison.OrdinalIgnoreCase))
            warnings.Add($"Requested version '{version}' is not available; repaired current Pinget version '{GetVersion()}' instead.");
        if (latest)
            warnings.Add("Latest is accepted for compatibility but Pinget repairs the current local build.");
        if (includePrerelease)
            warnings.Add("IncludePrerelease is accepted for compatibility but Pinget repairs the current local build.");
        if (allUsers)
            warnings.Add("AllUsers is accepted for compatibility but Pinget repairs the current user's app root.");
        if (force)
            warnings.Add("Force is accepted for compatibility but Pinget repair does not require process shutdown today.");

        var appRoot = InvokeNative(_packageManager.GetDefaultAppRoot);
        if (!string.IsNullOrWhiteSpace(appRoot))
        {
            Directory.CreateDirectory(appRoot);
            Directory.CreateDirectory(Path.Combine(appRoot, "sources"));
            var sourcesPath = Path.Combine(appRoot, "sources.json");
            if (!File.Exists(sourcesPath))
                InvokeNative(() => _packageManager.ResetSource(null, true));
        }

        InvokeNative(_packageManager.EnsureSettingsFiles);
        AssertPackageManager(null, false, false);
        return new CommandResult<int>(0, warnings);
    }

    public CommandResult<PSInstallResult> InstallPackage(
        PSCatalogPackage? inputObject,
        string? version,
        string? id,
        string? name,
        string? moniker,
        string? source,
        string[]? query,
        bool allowHashMismatch,
        string? overrideArguments,
        string? custom,
        string? location,
        string? log,
        bool force,
        IDictionary? header,
        bool skipDependencies,
        string? locale,
        PSPackageInstallScope scope,
        PSProcessorArchitecture architecture,
        PSPackageInstallMode mode,
        PSPackageInstallerType installerType,
        PSPackageFieldMatchOption matchOption = PSPackageFieldMatchOption.EqualsCaseInsensitive)
    {
        var warnings = HeaderWarnings(header);
        var request = BuildInstallRequest(
            inputObject,
            version,
            id,
            name,
            moniker,
            source,
            query,
            allowHashMismatch,
            overrideArguments,
            custom,
            location,
            log,
            force,
            skipDependencies,
            locale,
            scope,
            architecture,
            mode,
            installerType,
            matchOption);

        var result = RequiredObject(InvokeNative(() => _packageManager.InstallJson(ToJsonString(request))));
        warnings.AddRange(WarningsFrom(result));
        return new CommandResult<PSInstallResult>(ToPsInstallResult(result, request, inputObject), warnings);
    }

    public CommandResult<PSUninstallResult> UninstallPackage(
        PSCatalogPackage? inputObject,
        string? version,
        string? id,
        string? name,
        string? moniker,
        string? source,
        string[]? query,
        bool force,
        string? log,
        PSPackageUninstallMode mode,
        PSPackageFieldMatchOption matchOption = PSPackageFieldMatchOption.EqualsCaseInsensitive)
    {
        var request = new JsonObject
        {
            ["query"] = BuildTargetQuery(inputObject, id, name, moniker, source, query, matchOption),
            ["force"] = force,
            ["mode"] = ToInstallerMode(mode),
        };
        SetIfNotNull(request, "log_path", Normalize(log));
        SetIfNotNull((JsonObject)request["query"]!, "version", Normalize(version) ?? GetInstalledVersion(inputObject));

        var result = RequiredObject(InvokeNative(() => _packageManager.UninstallJson(ToJsonString(request))));
        return new CommandResult<PSUninstallResult>(ToPsUninstallResult(result, request, inputObject), WarningsFrom(result));
    }

    public CollectionResult<PSInstallResult> UpdatePackages(
        PSCatalogPackage? inputObject,
        string? version,
        string? id,
        string? name,
        string? moniker,
        string? source,
        string[]? query,
        bool allowHashMismatch,
        string? overrideArguments,
        string? custom,
        string? location,
        string? log,
        bool force,
        IDictionary? header,
        bool skipDependencies,
        string? locale,
        PSPackageInstallScope scope,
        PSProcessorArchitecture architecture,
        PSPackageInstallMode mode,
        PSPackageInstallerType installerType,
        bool includeUnknown,
        PSPackageFieldMatchOption matchOption = PSPackageFieldMatchOption.EqualsCaseInsensitive)
    {
        var warnings = HeaderWarnings(header);
        var listQuery = new JsonObject
        {
            ["id"] = Normalize(id ?? inputObject?.Id),
            ["name"] = Normalize(name),
            ["moniker"] = Normalize(moniker),
            ["source"] = Normalize(source ?? inputObject?.Source),
            ["query"] = JoinQuery(query),
            // -Version is the upgrade target; a list "version" would filter on the installed version.
            ["upgrade_only"] = true,
            ["include_unknown"] = includeUnknown,
            ["exact"] = PSEnumMapping.UsesExactMatch(matchOption),
        };

        var matches = RequiredObject(InvokeNative(() => _packageManager.ListJson(ToJsonString(listQuery))));
        warnings.AddRange(WarningsFrom(matches));
        var results = UpdateBatch.Run(
            RequiredArray(matches, "Matches").OfType<JsonObject>(),
            match => (RequiredString(match, "Id"), OptionalString(match, "Name"), OptionalString(match, "SourceName")),
            match =>
            {
                var matchSource = OptionalString(match, "SourceName");
                var request = BuildInstallRequest(
                    null,
                    Normalize(version) ?? OptionalString(match, "AvailableVersion"),
                    RequiredString(match, "Id"),
                    null,
                    null,
                    matchSource,
                    null,
                    allowHashMismatch,
                    overrideArguments,
                    custom,
                    location,
                    log,
                    force,
                    skipDependencies,
                    locale,
                    scope,
                    architecture,
                    mode,
                    installerType,
                    // Each upgrade target is installed by its exact package id.
                    PSPackageFieldMatchOption.EqualsCaseInsensitive);
                var result = RequiredObject(InvokeNative(() => _packageManager.InstallJson(ToJsonString(request))));
                warnings.AddRange(WarningsFrom(result));
                return ToPsInstallResult(result, request, new PSInstalledCatalogPackage(
                    RequiredString(match, "Id"),
                    RequiredString(match, "Name"),
                    matchSource ?? string.Empty,
                    null,
                    RequiredString(match, "InstalledVersion"),
                    OptionalString(match, "AvailableVersion") is { } availableVersion ? new[] { availableVersion } : Array.Empty<string>(),
                    OptionalString(match, "Publisher"),
                    OptionalString(match, "Scope")));
            },
            warnings);

        return new CollectionResult<PSInstallResult>(results, warnings, Bool(matches, "Truncated"));
    }

    public CommandResult<PSRepairResult> RepairPackage(
        PSCatalogPackage? inputObject,
        string? version,
        string? id,
        string? name,
        string? moniker,
        string? source,
        string[]? query,
        bool allowHashMismatch,
        bool force,
        string? log,
        PSPackageRepairMode mode,
        PSPackageFieldMatchOption matchOption = PSPackageFieldMatchOption.EqualsCaseInsensitive)
    {
        var request = new JsonObject
        {
            ["query"] = BuildTargetQuery(inputObject, id, name, moniker, source, query, matchOption),
            ["ignore_security_hash"] = allowHashMismatch,
            ["force"] = force,
            ["mode"] = ToInstallerMode(mode),
            // WinGet's RepairOptions accept package agreements by default and the cmdlets have no switch for it.
            ["accept_package_agreements"] = true,
        };
        SetIfNotNull(request, "log_path", Normalize(log));
        SetIfNotNull((JsonObject)request["query"]!, "version", Normalize(version) ?? GetInstalledVersion(inputObject));

        var result = RequiredObject(InvokeNative(() => _packageManager.RepairJson(ToJsonString(request))));
        var repairedVersion = Normalize(version) ?? GetInstalledVersion(inputObject) ?? RequiredString(result, "version");
        return new CommandResult<PSRepairResult>(ToPsRepairResult(result, request, new PSInstalledCatalogPackage(
            RequiredString(result, "package_id"),
            inputObject?.Name ?? RequiredString(result, "package_id"),
            Normalize(source ?? inputObject?.Source) ?? string.Empty,
            null,
            repairedVersion,
            Array.Empty<string>(),
            null,
            (inputObject as PSInstalledCatalogPackage)?.Scope)), WarningsFrom(result));
    }

    private static JsonObject BuildPackageQuery(
        string? id,
        string? name,
        string? moniker,
        string? source,
        string[]? query,
        string? tag,
        string? command,
        uint count,
        PSPackageFieldMatchOption matchOption)
    {
        var result = new JsonObject();
        SetIfNotNull(result, "id", Normalize(id));
        SetIfNotNull(result, "name", Normalize(name));
        SetIfNotNull(result, "moniker", Normalize(moniker));
        SetIfNotNull(result, "source", Normalize(source));
        SetIfNotNull(result, "query", JoinQuery(query));
        SetIfNotNull(result, "tag", Normalize(tag));
        SetIfNotNull(result, "command", Normalize(command));
        if (count != 0)
            result["count"] = count;
        result["exact"] = PSEnumMapping.UsesExactMatch(matchOption);
        return result;
    }

    // A piped package is identified by its id and source, like WinGet acting on the CatalogPackage itself.
    // Its display name and moniker are not filters: uninstall/repair/update match the name exactly against
    // the installed (ARP) name, which rarely equals the catalog name, and a moniker requires correlation.
    private static JsonObject BuildTargetQuery(
        PSCatalogPackage? inputObject,
        string? id,
        string? name,
        string? moniker,
        string? source,
        string[]? query,
        PSPackageFieldMatchOption matchOption) =>
        BuildPackageQuery(id ?? inputObject?.Id, name, moniker, source ?? inputObject?.Source, query, null, null, 0, matchOption);

    private static JsonObject BuildListQuery(
        string? id,
        string? name,
        string? moniker,
        string? source,
        string[]? query,
        string? tag,
        string? command,
        uint count,
        PSPackageFieldMatchOption matchOption)
    {
        var result = new JsonObject();
        SetIfNotNull(result, "id", Normalize(id));
        SetIfNotNull(result, "name", Normalize(name));
        SetIfNotNull(result, "moniker", Normalize(moniker));
        SetIfNotNull(result, "source", Normalize(source));
        SetIfNotNull(result, "query", JoinQuery(query));
        SetIfNotNull(result, "tag", Normalize(tag));
        SetIfNotNull(result, "command", Normalize(command));
        if (count != 0)
            result["count"] = count;
        result["exact"] = PSEnumMapping.UsesExactMatch(matchOption);
        return result;
    }

    private static JsonObject BuildInstallRequest(
        PSCatalogPackage? inputObject,
        string? version,
        string? id,
        string? name,
        string? moniker,
        string? source,
        string[]? query,
        bool allowHashMismatch,
        string? overrideArguments,
        string? custom,
        string? location,
        string? log,
        bool force,
        bool skipDependencies,
        string? locale,
        PSPackageInstallScope scope,
        PSProcessorArchitecture architecture,
        PSPackageInstallMode mode,
        PSPackageInstallerType installerType,
        PSPackageFieldMatchOption matchOption)
    {
        var queryObject = BuildTargetQuery(inputObject, id, name, moniker, source, query, matchOption);
        SetIfNotNull(queryObject, "version", Normalize(version) ?? GetCatalogVersion(inputObject));
        SetIfNotNull(queryObject, "locale", locale);
        SetIfNotNull(queryObject, "installer_architecture", architecture == PSProcessorArchitecture.Default ? null : architecture.ToString());
        SetIfNotNull(queryObject, "installer_type", installerType == PSPackageInstallerType.Default ? null : installerType.ToString());
        SetIfNotNull(queryObject, "install_scope", PSEnumMapping.ToInstallScope(scope));

        var request = new JsonObject
        {
            ["query"] = queryObject,
            ["force"] = force,
            ["skip_dependencies"] = skipDependencies,
            ["ignore_security_hash"] = allowHashMismatch,
            ["mode"] = ToInstallerMode(mode),
            // WinGet's InstallOptions accept package agreements by default and the cmdlets have no switch for it.
            ["accept_package_agreements"] = true,
        };
        SetIfNotNull(request, "override_args", Normalize(overrideArguments));
        SetIfNotNull(request, "custom", Normalize(custom));
        SetIfNotNull(request, "install_location", Normalize(location));
        SetIfNotNull(request, "log_path", Normalize(log));
        return request;
    }

    private static PSInstallResult ToPsInstallResult(JsonObject result, JsonObject request, PSCatalogPackage? inputObject)
    {
        var query = RequiredObject(request, "query");
        var packageId = RequiredString(result, "package_id");
        var identity = ResolveIdentity(packageId, OptionalString(query, "name") ?? inputObject?.Name, OptionalString(query, "source") ?? inputObject?.Source);
        return new PSInstallResult
        {
            Id = packageId,
            Name = identity.Name,
            Source = identity.Source,
            CorrelationData = OptionalString(result, "installer_path") ?? string.Empty,
            InstallerErrorCode = unchecked((uint)Int(result, "exit_code")),
            RebootRequired = Bool(result, "reboot_required"),
            Status = OperationStatus(result),
        };
    }

    private static PSUninstallResult ToPsUninstallResult(JsonObject result, JsonObject request, PSCatalogPackage? inputObject)
    {
        var query = RequiredObject(request, "query");
        var packageId = RequiredString(result, "package_id");
        var identity = ResolveIdentity(packageId, OptionalString(query, "name") ?? inputObject?.Name, OptionalString(query, "source") ?? inputObject?.Source);
        return new PSUninstallResult
        {
            Id = packageId,
            Name = identity.Name,
            Source = identity.Source,
            CorrelationData = OptionalString(result, "installer_path") ?? string.Empty,
            UninstallerErrorCode = unchecked((uint)Int(result, "exit_code")),
            RebootRequired = Bool(result, "reboot_required"),
            Status = OperationStatus(result),
        };
    }

    private static PSRepairResult ToPsRepairResult(JsonObject result, JsonObject request, PSCatalogPackage? inputObject)
    {
        var query = RequiredObject(request, "query");
        var packageId = RequiredString(result, "package_id");
        var identity = ResolveIdentity(packageId, OptionalString(query, "name") ?? inputObject?.Name, OptionalString(query, "source") ?? inputObject?.Source);
        return new PSRepairResult
        {
            Id = packageId,
            Name = identity.Name,
            Source = identity.Source,
            CorrelationData = OptionalString(result, "installer_path") ?? string.Empty,
            RepairErrorCode = unchecked((uint)Int(result, "exit_code")),
            RebootRequired = Bool(result, "reboot_required"),
            Status = OperationStatus(result),
        };
    }

    private static string OperationStatus(JsonObject result) =>
        InstallResultStatus.From(Bool(result, "success"), Bool(result, "no_op"));

    private static (string Name, string? Source) ResolveIdentity(string id, string? name, string? source) =>
        (string.IsNullOrWhiteSpace(name) ? id : name!, Normalize(source));

    private static List<string> HeaderWarnings(IDictionary? headers)
    {
        if (headers is null || headers.Count == 0)
            return new List<string>();

        var hasAnyHeader = false;
        foreach (DictionaryEntry entry in headers)
        {
            if (entry.Key is null)
                continue;

            var name = Normalize(entry.Key.ToString())
                ?? throw new InvalidOperationException("Header name is required.");
            _ = Normalize(entry.Value?.ToString())
                ?? throw new InvalidOperationException($"Header '{name}' requires a value.");
            hasAnyHeader = true;
        }

        if (!hasAnyHeader)
            return new List<string>();

        return new List<string>
        {
            "Header is accepted for compatibility but the Rust COM core does not support per-request headers.",
        };
    }

    private static void AddDownloadCompatibilityWarnings(
        List<string> warnings,
        bool skipDependencies,
        bool skipMicrosoftStoreLicense)
    {
        if (skipDependencies)
            warnings.Add("SkipDependencies does not affect Pinget export and was ignored.");
    }

    private static string? ToInstallerPlatform(PSWindowsPlatform platform)
    {
        switch (platform)
        {
            case PSWindowsPlatform.Universal:
                return "Windows.Universal";
            case PSWindowsPlatform.Desktop:
                return "Windows.Desktop";
            case PSWindowsPlatform.IoT:
                return "Windows.IoT";
            case PSWindowsPlatform.Team:
                return "Windows.Team";
            case PSWindowsPlatform.Holographic:
                return "Windows.Holographic";
            default:
                return null;
        }
    }

    private static string ToInstallerMode(PSPackageInstallMode mode)
    {
        switch (mode)
        {
            case PSPackageInstallMode.Silent:
                return "Silent";
            case PSPackageInstallMode.Interactive:
                return "Interactive";
            default:
                return "SilentWithProgress";
        }
    }

    private static string ToInstallerMode(PSPackageUninstallMode mode)
    {
        switch (mode)
        {
            case PSPackageUninstallMode.Silent:
                return "Silent";
            case PSPackageUninstallMode.Interactive:
                return "Interactive";
            default:
                return "SilentWithProgress";
        }
    }

    private static string ToInstallerMode(PSPackageRepairMode mode)
    {
        switch (mode)
        {
            case PSPackageRepairMode.Silent:
                return "Silent";
            case PSPackageRepairMode.Interactive:
                return "Interactive";
            default:
                return "SilentWithProgress";
        }
    }

    // Uninstall and repair act on what is installed: their query version is matched against the
    // installed version, so a piped package must not contribute an available (catalog) version.
    private static string? GetInstalledVersion(PSCatalogPackage? inputObject)
    {
        if (inputObject is PSInstalledCatalogPackage installed)
            return installed.InstalledVersion;
        return null;
    }

    private static string? GetCatalogVersion(PSCatalogPackage? inputObject)
    {
        if (inputObject is PSFoundCatalogPackage found)
            return found.Version;
        if (inputObject is PSInstalledCatalogPackage installed && installed.AvailableVersions.Count > 0)
            return installed.AvailableVersions[0];
        if (inputObject is PSInstalledCatalogPackage installedPackage)
            return installedPackage.InstalledVersion;
        return null;
    }

    private static string? JoinQuery(string[]? query)
    {
        if (query is null || query.Length == 0)
            return null;

        var values = query.Where(value => !string.IsNullOrWhiteSpace(value)).ToArray();
        return values.Length == 0 ? null : string.Join(" ", values);
    }

    private static string? Normalize(string? value) => string.IsNullOrWhiteSpace(value) ? null : value;

    private static string ToJsonString(JsonObject value) => value.ToJsonString();

    private static void SetIfNotNull(JsonObject target, string name, string? value)
    {
        if (!string.IsNullOrWhiteSpace(value))
            target[name] = value;
    }

    private static void SetStringArrayIfAny(JsonObject target, string name, IReadOnlyList<string>? values)
    {
        if (values is null || values.Count == 0)
            return;

        var array = new JsonArray();
        foreach (var value in values)
        {
            if (!string.IsNullOrWhiteSpace(value))
                array.Add(value);
        }

        if (array.Count > 0)
            target[name] = array;
    }

    private static T InvokeNative<T>(Func<T> action)
    {
        try
        {
            return action();
        }
        catch (COMException ex)
        {
            throw new InvalidOperationException(ex.Message, ex);
        }
    }

    private static void InvokeNative(Action action)
    {
        try
        {
            action();
        }
        catch (COMException ex)
        {
            throw new InvalidOperationException(ex.Message, ex);
        }
    }

    private static JsonObject RequiredObject(string json)
    {
        return JsonNode.Parse(json) as JsonObject
            ?? throw new InvalidOperationException("The native Pinget COM bridge returned invalid JSON object data.");
    }

    private static JsonObject RequiredObject(JsonObject source, string name)
    {
        return source[name] as JsonObject
            ?? throw new InvalidOperationException($"The native Pinget COM bridge returned an object without '{name}'.");
    }

    private static JsonArray RequiredArray(JsonObject source, string name)
    {
        return source[name] as JsonArray
            ?? throw new InvalidOperationException($"The native Pinget COM bridge returned an object without '{name}'.");
    }

    // Search/list responses (SearchResponse, ListResponse) are serialized in PascalCase by the
    // Rust core; install/uninstall/repair results use snake_case. Accept both spellings.
    private static List<string> WarningsFrom(JsonObject source) =>
        StringArray(source, "Warnings").Concat(StringArray(source, "warnings")).ToList();

    private static string[] StringArray(JsonObject source, string name)
    {
        return (source[name] as JsonArray)?
            .Select(item => item?.GetValue<string>())
            .Where(value => !string.IsNullOrWhiteSpace(value))
            .Select(value => value!)
            .ToArray() ?? Array.Empty<string>();
    }

    private static bool Bool(JsonObject source, string name) => source[name]?.GetValue<bool>() ?? false;

    private static int Int(JsonObject source, string name) => source[name]?.GetValue<int>() ?? 0;

    private static PSSourceResult ToSourceResult(JsonObject source)
    {
        return new PSSourceResult
        {
            Name = RequiredString(source, "name"),
            Argument = RequiredString(source, "argument"),
            Type = RequiredString(source, "type"),
            TrustLevel = OptionalString(source, "trustLevel") ?? "None",
            Publisher = OptionalString(source, "publisher"),
            TrustedCa = StringArray(source, "trustedCa"),
            CertThumbprints = StringArray(source, "certThumbprints"),
            ArtifactSigningPublisherIds = StringArray(source, "artifactSigningPublisherIds"),
            Explicit = source["explicit"]?.GetValue<bool>() ?? false,
            Priority = source["priority"]?.GetValue<int>() ?? 0,
            Identifier = RequiredString(source, "identifier"),
            LastUpdate = ParseDateTime(OptionalString(source, "lastUpdate")),
            SourceVersion = OptionalString(source, "sourceVersion"),
        };
    }

    private static string RequiredString(JsonObject source, string name) =>
        OptionalString(source, name) ?? throw new InvalidOperationException($"The native Pinget COM bridge returned an object without '{name}'.");

    private static string? OptionalString(JsonObject source, string name) => source[name]?.GetValue<string>();

    private static DateTime? ParseDateTime(string? value) =>
        DateTime.TryParse(value, CultureInfo.InvariantCulture, DateTimeStyles.RoundtripKind, out var parsed)
            ? parsed
            : null;
}
#endif
