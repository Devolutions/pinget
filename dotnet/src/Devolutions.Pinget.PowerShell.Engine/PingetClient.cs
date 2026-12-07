using System.Collections;
using System.Text.Json;
using System.Text.Json.Nodes;
using Devolutions.Pinget.Core;
using Devolutions.Pinget.PowerShell.Engine.PSObjects;

namespace Devolutions.Pinget.PowerShell.Engine;

public sealed class PingetClient : IDisposable
{
    private readonly Repository _repository;

    private PingetClient(Repository repository)
    {
        _repository = repository;
    }

    public static PingetClient Open(RepositoryOptions? options = null) => new(Repository.Open(options));

    public void Dispose() => _repository.Dispose();

    public string GetVersion() => PowerShellEngineVersion.Current;

    public CollectionResult<PSSourceResult> GetSources(string? name = null)
    {
        var sources = _repository.ListSources();
        if (!string.IsNullOrWhiteSpace(name))
        {
            sources = sources
                .Where(source => string.Equals(source.Name, name, StringComparison.OrdinalIgnoreCase))
                .ToList();

            if (sources.Count == 0)
                throw new InvalidOperationException($"Source '{name}' not found.");
        }

        return new CollectionResult<PSSourceResult>(
            sources.Select(source => new PSSourceResult
            {
                Name = source.Name,
                Argument = source.Arg,
                Type = source.Kind switch
                {
                    SourceKind.Rest => "Microsoft.Rest",
                    SourceKind.PreIndexed => "Microsoft.PreIndexed.Package",
                    SourceKind.HomebrewPreIndexed => "Pinget.PreIndexed.Homebrew",
                    _ => source.Kind.ToString(),
                },
                TrustLevel = string.IsNullOrWhiteSpace(source.TrustLevel) ? "None" : source.TrustLevel,
                Publisher = source.Publisher,
                TrustedCa = source.TrustedCa.ToArray(),
                CertThumbprints = source.CertThumbprints.ToArray(),
                ArtifactSigningPublisherIds = source.ArtifactSigningPublisherIds.ToArray(),
                Explicit = source.Explicit,
                Priority = source.Priority,
                Identifier = source.Identifier,
                LastUpdate = source.LastUpdate,
                SourceVersion = source.SourceVersion,
            }).ToList(),
            []);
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
        var kind = ParseSourceKind(type);
        if (kind == SourceKind.HomebrewPreIndexed)
        {
            if (string.IsNullOrWhiteSpace(publisher) && !autoPin)
                throw new InvalidOperationException("-Publisher or -AutoPin is required for Pinget Homebrew sources.");
            if (trustLevel != PSSourceTrustLevel.Default || explicitSource || priority != 0)
                throw new InvalidOperationException("-TrustLevel, -Explicit, and -Priority are not supported for Pinget Homebrew sources.");
        }

        var hasSigningPins = publisher is not null ||
            trustedCa is { Count: > 0 } ||
            certThumbprints is { Count: > 0 } ||
            artifactSigningPublisherIds is { Count: > 0 } ||
            autoPin;
        var signingPins = hasSigningPins
            ? new SourceSigningPinOptions
            {
                Publisher = publisher,
                TrustedCa = trustedCa ?? [],
                CertThumbprints = certThumbprints ?? [],
                ArtifactSigningPublisherIds = artifactSigningPublisherIds ?? [],
                AutoPin = autoPin,
            }
            : null;

        _ = _repository.AddSource(
            name,
            argument,
            kind,
            trustLevel == PSSourceTrustLevel.Default ? "None" : trustLevel.ToString(),
            explicitSource,
            priority,
            signingPins);
    }

    public void RemoveSource(string name) => _repository.RemoveSource(name);

    public void ResetSource(string? name, bool all)
    {
        if (!string.IsNullOrWhiteSpace(name))
        {
            _repository.ResetSource(name);
            return;
        }

        if (!all)
            throw new InvalidOperationException("Resetting all sources requires -All.");

        _repository.ResetSources();
    }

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
        var response = _repository.Search(BuildPackageQuery(id, name, moniker, source, query, tag, command, count, matchOption));
        var items = response.Matches.Select(ToPsFoundPackage);
        return new CollectionResult<PSFoundCatalogPackage>(
            PSEnumMapping.FilterByMatchOption(items, matchOption, id, name, moniker).ToList(),
            response.Warnings,
            response.Truncated);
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
        var response = _repository.List(BuildListQuery(id, name, moniker, source, query, tag, command, count, matchOption));
        return new CollectionResult<PSInstalledCatalogPackage>(
            PSEnumMapping.FilterByMatchOption(response.Matches.Select(ToPsInstalledPackage), matchOption, id, name, null)
                .ToList(),
            response.Warnings,
            response.Truncated);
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

        var request = BuildDownloadRequest(
            BuildTargetQuery(inputObject, id, name, moniker, source, query, matchOption) with
            {
                Version = Normalize(version) ?? GetCatalogVersion(inputObject),
                Locale = locale,
                InstallerArchitecture = architecture == PSProcessorArchitecture.Default ? null : architecture.ToString(),
                InstallerType = installerType == PSPackageInstallerType.Default ? null : installerType.ToString(),
                InstallScope = PSEnumMapping.ToInstallScope(scope),
                Platform = ToInstallerPlatform(platform),
                OsVersion = Normalize(targetOsVersion),
            },
            skipDependencies,
            allowHashMismatch);

        var outputDirectory = string.IsNullOrWhiteSpace(downloadDirectory)
            ? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), "Downloads")
            : downloadDirectory;

        var downloadResult = _repository.DownloadInstaller(request, outputDirectory);
        return new CommandResult<PSDownloadResult>(
            new PSDownloadResult
            {
                Id = downloadResult.Manifest.Id,
                Name = downloadResult.Manifest.Name,
                Source = request.Query.Source ?? inputObject?.Source ?? string.Empty,
                CorrelationData = downloadResult.InstallerPath,
                Status = "Ok",
                Version = downloadResult.Manifest.Version,
                DownloadDirectory = outputDirectory,
                DownloadedInstallerPath = downloadResult.InstallerPath,
                DownloadedManifestPath = downloadResult.ManifestPath,
            },
            warnings);
    }

    public JsonObject GetUserSettings() => _repository.GetUserSettings();

    public JsonObject SetUserSettings(JsonObject userSettings, bool merge) => _repository.SetUserSettings(userSettings, merge);

    public bool TestUserSettings(JsonObject expected, bool ignoreNotSet) => _repository.TestUserSettings(expected, ignoreNotSet);

    public JsonObject GetAdminSettings() => _repository.GetAdminSettings();

    public void SetAdminSetting(string name, bool enabled) => _repository.SetAdminSetting(name, enabled);

    public void AssertPackageManager(string? version, bool latest, bool includePrerelease)
    {
        var issues = new List<string>();

        if (!string.IsNullOrWhiteSpace(version) &&
            !string.Equals(version, GetVersion(), StringComparison.OrdinalIgnoreCase))
        {
            issues.Add($"Requested version '{version}' does not match Pinget version '{GetVersion()}'.");
        }

        if (latest && !includePrerelease)
        {
            // Pinget is self-hosted in this workspace, so the current build is the only version we can assert.
        }

        try
        {
            _ = _repository.ListSources();
            _ = GetAdminSettings();
            _ = GetUserSettings();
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
        {
            warnings.Add($"Requested version '{version}' is not available; repaired current Pinget version '{GetVersion()}' instead.");
        }
        if (latest)
            warnings.Add("Latest is accepted for compatibility but Pinget repairs the current local build.");
        if (includePrerelease)
            warnings.Add("IncludePrerelease is accepted for compatibility but Pinget repairs the current local build.");
        if (allUsers)
            warnings.Add("AllUsers is accepted for compatibility but Pinget repairs the current user's app root.");
        if (force)
            warnings.Add("Force is accepted for compatibility but Pinget repair does not require process shutdown today.");

        Directory.CreateDirectory(_repository.AppRoot);
        Directory.CreateDirectory(Path.Combine(_repository.AppRoot, "sources"));
        var sourcesPath = Path.Combine(_repository.AppRoot, "sources.json");
        if (!File.Exists(sourcesPath))
            _repository.ResetSources();
        _repository.EnsureSettingsFiles();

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
        var warnings = new List<string>();
        ApplyRequestHeaders(header);

        var request = BuildInstallRequest(
            BuildTargetQuery(inputObject, id, name, moniker, source, query, matchOption) with
            {
                Version = Normalize(version) ?? GetCatalogVersion(inputObject),
                Locale = locale,
                InstallerArchitecture = architecture == PSProcessorArchitecture.Default ? null : architecture.ToString(),
                InstallerType = installerType == PSPackageInstallerType.Default ? null : installerType.ToString(),
                InstallScope = PSEnumMapping.ToInstallScope(scope),
            },
            overrideArguments,
            custom,
            location,
            log,
            force,
            skipDependencies,
            allowHashMismatch,
            mode);

        var result = _repository.Install(request);
        return new CommandResult<PSInstallResult>(ToPsInstallResult(result, request, inputObject), warnings.Concat(result.Warnings).ToList());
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
        var request = new UninstallRequest
        {
            Query = BuildTargetQuery(inputObject, id, name, moniker, source, query, matchOption) with
            {
                Version = Normalize(version) ?? GetInstalledVersion(inputObject),
            },
            Force = force,
            LogPath = Normalize(log),
            Mode = ToInstallerMode(mode),
        };

        var result = _repository.Uninstall(request);
        return new CommandResult<PSUninstallResult>(ToPsUninstallResult(result, request, inputObject), result.Warnings);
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
        var warnings = new List<string>();
        ApplyRequestHeaders(header);

        var listQuery = BuildUpdateListQuery(inputObject, id, name, moniker, source, query, includeUnknown, matchOption);

        var matches = _repository.List(listQuery);
        warnings.AddRange(matches.Warnings);

        var results = UpdateBatch.Run(
            matches.Matches,
            match => (match.Id, match.Name, match.SourceName),
            match =>
            {
                var request = BuildInstallRequest(
                    new PackageQuery
                    {
                        Id = match.Id,
                        Source = match.SourceName,
                        Exact = true,
                        Version = Normalize(version) ?? match.AvailableVersion,
                        Locale = locale,
                        InstallerArchitecture = architecture == PSProcessorArchitecture.Default ? null : architecture.ToString(),
                        InstallerType = installerType == PSPackageInstallerType.Default ? null : installerType.ToString(),
                        InstallScope = PSEnumMapping.ToInstallScope(scope),
                    },
                    overrideArguments,
                    custom,
                    location,
                    log,
                    force,
                    skipDependencies,
                    allowHashMismatch,
                    mode);

                var result = _repository.Install(request);
                warnings.AddRange(result.Warnings);
                return ToPsInstallResult(result, request, ToPsInstalledPackage(match));
            },
            warnings);

        return new CollectionResult<PSInstallResult>(results, warnings, matches.Truncated);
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
        var warnings = new List<string>();
        var request = BuildRepairRequest(
            BuildTargetQuery(inputObject, id, name, moniker, source, query, matchOption) with
            {
                Version = Normalize(version) ?? GetInstalledVersion(inputObject),
            },
            allowHashMismatch,
            force,
            log,
            mode);

        var result = _repository.Repair(request);
        var repairedVersion = Normalize(version) ?? GetInstalledVersion(inputObject) ?? result.Version;
        warnings.AddRange(result.Warnings);
        return new CommandResult<PSRepairResult>(ToPsRepairResult(result, request, new PSInstalledCatalogPackage(
            result.PackageId,
            inputObject?.Name ?? result.PackageId,
            Normalize(source ?? inputObject?.Source) ?? string.Empty,
            null,
            repairedVersion,
            [],
            null,
            (inputObject as PSInstalledCatalogPackage)?.Scope)), warnings);
    }

    internal static PackageQuery BuildPackageQuery(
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
        return new PackageQuery
        {
            Id = Normalize(id),
            Name = Normalize(name),
            Moniker = Normalize(moniker),
            Source = Normalize(source),
            Query = JoinQuery(query),
            Tag = Normalize(tag),
            Command = Normalize(command),
            Count = count == 0 ? null : (int)count,
            Exact = PSEnumMapping.UsesExactMatch(matchOption),
        };
    }

    private static ListQuery BuildListQuery(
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
        return new ListQuery
        {
            Id = Normalize(id),
            Name = Normalize(name),
            Moniker = Normalize(moniker),
            Source = Normalize(source),
            Query = JoinQuery(query),
            Tag = Normalize(tag),
            Command = Normalize(command),
            Count = count == 0 ? null : (int)count,
            Exact = PSEnumMapping.UsesExactMatch(matchOption),
        };
    }

    // A piped package is identified by its id and source, like WinGet acting on the CatalogPackage itself.
    // Its display name and moniker are not filters: uninstall/repair/update match the name exactly against
    // the installed (ARP) name, which rarely equals the catalog name, and a moniker requires correlation.
    internal static PackageQuery BuildTargetQuery(
        PSCatalogPackage? inputObject,
        string? id,
        string? name,
        string? moniker,
        string? source,
        string[]? query,
        PSPackageFieldMatchOption matchOption) =>
        BuildPackageQuery(
            id ?? inputObject?.Id,
            name,
            moniker,
            source ?? inputObject?.Source,
            query,
            null,
            null,
            0,
            matchOption);

    internal static ListQuery BuildUpdateListQuery(
        PSCatalogPackage? inputObject,
        string? id,
        string? name,
        string? moniker,
        string? source,
        string[]? query,
        bool includeUnknown,
        PSPackageFieldMatchOption matchOption) => new()
        {
            Id = Normalize(id ?? inputObject?.Id),
            Name = Normalize(name),
            Moniker = Normalize(moniker),
            Source = Normalize(source ?? inputObject?.Source),
            Query = JoinQuery(query),
            // -Version is the upgrade target; ListQuery.Version would filter on the installed version.
            UpgradeOnly = true,
            IncludeUnknown = includeUnknown,
            Exact = PSEnumMapping.UsesExactMatch(matchOption),
        };

    internal static InstallRequest BuildInstallRequest(
        PackageQuery query,
        string? overrideArguments,
        string? custom,
        string? location,
        string? log,
        bool force,
        bool skipDependencies,
        bool allowHashMismatch,
        PSPackageInstallMode mode) => new()
        {
            Query = query,
            Override = Normalize(overrideArguments),
            Custom = Normalize(custom),
            InstallLocation = Normalize(location),
            LogPath = Normalize(log),
            Force = force,
            SkipDependencies = skipDependencies,
            IgnoreSecurityHash = allowHashMismatch,
            Mode = ToInstallerMode(mode),
            // WinGet's InstallOptions accept package agreements by default and the cmdlets have no switch for it.
            AcceptPackageAgreements = true,
        };

    internal static InstallRequest BuildDownloadRequest(PackageQuery query, bool skipDependencies, bool allowHashMismatch) => new()
    {
        Query = query,
        SkipDependencies = skipDependencies,
        IgnoreSecurityHash = allowHashMismatch,
        // WinGet's DownloadOptions accept package agreements by default.
        AcceptPackageAgreements = true,
    };

    internal static RepairRequest BuildRepairRequest(
        PackageQuery query,
        bool allowHashMismatch,
        bool force,
        string? log,
        PSPackageRepairMode mode) => new()
        {
            Query = query,
            IgnoreSecurityHash = allowHashMismatch,
            Force = force,
            LogPath = Normalize(log),
            Mode = ToInstallerMode(mode),
            // WinGet's RepairOptions accept package agreements by default and the cmdlets have no switch for it.
            AcceptPackageAgreements = true,
        };

    internal static PSFoundCatalogPackage ToPsFoundPackage(SearchMatch match) => new(
        match.Id,
        match.Name,
        match.SourceName,
        match.Moniker,
        match.Version,
        match.MatchCriteria,
        match.Channel);

    internal static PSInstalledCatalogPackage ToPsInstalledPackage(ListMatch match) => new(
        match.Id,
        match.Name,
        match.SourceName ?? string.Empty,
        null,
        match.InstalledVersion,
        string.IsNullOrWhiteSpace(match.AvailableVersion) ? [] : [match.AvailableVersion],
        match.Publisher,
        match.Scope,
        match.PackageFamilyNames,
        match.ProductCodes);

    private static void AddDownloadCompatibilityWarnings(
        List<string> warnings,
        bool skipDependencies,
        bool skipMicrosoftStoreLicense)
    {
        if (skipDependencies)
            warnings.Add("SkipDependencies does not affect Pinget export and was ignored.");
    }

    private void ApplyRequestHeaders(IDictionary? headers)
    {
        if (headers is null)
            return;

        foreach (DictionaryEntry entry in headers)
        {
            if (entry.Key is null)
                continue;

            var name = Normalize(entry.Key.ToString())
                ?? throw new InvalidOperationException("Header name is required.");
            var value = Normalize(entry.Value?.ToString())
                ?? throw new InvalidOperationException($"Header '{name}' requires a value.");
            _repository.SetRequestHeader(name, value);
        }
    }

    private static string? ToInstallerPlatform(PSWindowsPlatform platform) => platform switch
    {
        PSWindowsPlatform.Default => null,
        PSWindowsPlatform.Universal => "Windows.Universal",
        PSWindowsPlatform.Desktop => "Windows.Desktop",
        PSWindowsPlatform.IoT => "Windows.IoT",
        PSWindowsPlatform.Team => "Windows.Team",
        PSWindowsPlatform.Holographic => "Windows.Holographic",
        _ => null,
    };

    private static string? GetCatalogVersion(PSCatalogPackage? inputObject) => inputObject switch
    {
        PSFoundCatalogPackage found => found.Version,
        PSInstalledCatalogPackage installed when installed.AvailableVersions.Count > 0 => installed.AvailableVersions[0],
        PSInstalledCatalogPackage installed => installed.InstalledVersion,
        _ => null,
    };

    // Uninstall and repair act on what is installed: their query version is matched against the
    // installed version, so a piped package must not contribute an available (catalog) version.
    internal static string? GetInstalledVersion(PSCatalogPackage? inputObject) => inputObject switch
    {
        PSInstalledCatalogPackage installed => installed.InstalledVersion,
        _ => null,
    };

    private static InstallerMode ToInstallerMode(PSPackageInstallMode mode) => mode switch
    {
        PSPackageInstallMode.Silent => InstallerMode.Silent,
        PSPackageInstallMode.Interactive => InstallerMode.Interactive,
        _ => InstallerMode.SilentWithProgress,
    };

    private static InstallerMode ToInstallerMode(PSPackageUninstallMode mode) => mode switch
    {
        PSPackageUninstallMode.Silent => InstallerMode.Silent,
        PSPackageUninstallMode.Interactive => InstallerMode.Interactive,
        _ => InstallerMode.SilentWithProgress,
    };

    private static InstallerMode ToInstallerMode(PSPackageRepairMode mode) => mode switch
    {
        PSPackageRepairMode.Silent => InstallerMode.Silent,
        PSPackageRepairMode.Interactive => InstallerMode.Interactive,
        _ => InstallerMode.SilentWithProgress,
    };

    internal static PSInstallResult ToPsInstallResult(InstallResult result, InstallRequest request, PSCatalogPackage? inputObject)
    {
        var identity = ResolveIdentity(result.PackageId, request.Query.Name ?? inputObject?.Name, request.Query.Source ?? inputObject?.Source);
        return new PSInstallResult
        {
            Id = result.PackageId,
            Name = identity.Name,
            Source = identity.Source,
            CorrelationData = result.InstallerPath,
            InstallerErrorCode = unchecked((uint)result.ExitCode),
            RebootRequired = result.RebootRequired,
            Status = InstallResultStatus.From(result.Success, result.NoOp),
        };
    }

    private static PSUninstallResult ToPsUninstallResult(InstallResult result, UninstallRequest request, PSCatalogPackage? inputObject)
    {
        var identity = ResolveIdentity(result.PackageId, request.Query.Name ?? inputObject?.Name, request.Query.Source ?? inputObject?.Source);
        return new PSUninstallResult
        {
            Id = result.PackageId,
            Name = identity.Name,
            Source = identity.Source,
            CorrelationData = result.InstallerPath,
            UninstallerErrorCode = unchecked((uint)result.ExitCode),
            RebootRequired = result.RebootRequired,
            Status = InstallResultStatus.From(result.Success, result.NoOp),
        };
    }

    private static PSRepairResult ToPsRepairResult(InstallResult result, RepairRequest request, PSCatalogPackage? inputObject)
    {
        var identity = ResolveIdentity(result.PackageId, request.Query.Name ?? inputObject?.Name, request.Query.Source ?? inputObject?.Source);
        return new PSRepairResult
        {
            Id = result.PackageId,
            Name = identity.Name,
            Source = identity.Source,
            CorrelationData = result.InstallerPath,
            RepairErrorCode = unchecked((uint)result.ExitCode),
            RebootRequired = result.RebootRequired,
            Status = InstallResultStatus.From(result.Success, result.NoOp),
        };
    }

    private static (string Name, string? Source) ResolveIdentity(string id, string? name, string? source) =>
        (string.IsNullOrWhiteSpace(name) ? id : name, Normalize(source));

    private static string? JoinQuery(string[]? query)
    {
        if (query is null || query.Length == 0)
            return null;

        var values = query.Where(value => !string.IsNullOrWhiteSpace(value)).ToArray();
        return values.Length == 0 ? null : string.Join(' ', values);
    }

    private static string? Normalize(string? value) => string.IsNullOrWhiteSpace(value) ? null : value;

    // Like WinGet, an omitted source type means Microsoft.PreIndexed.Package.
    internal static SourceKind ParseSourceKind(string? value)
    {
        if (string.Equals(value, "rest", StringComparison.OrdinalIgnoreCase) ||
            string.Equals(value, "Microsoft.Rest", StringComparison.OrdinalIgnoreCase))
        {
            return SourceKind.Rest;
        }

        if (string.Equals(value, "homebrew", StringComparison.OrdinalIgnoreCase) ||
            string.Equals(value, "Pinget.PreIndexed.Homebrew", StringComparison.OrdinalIgnoreCase))
        {
            return SourceKind.HomebrewPreIndexed;
        }

        if (string.IsNullOrWhiteSpace(value) ||
            string.Equals(value, "preindexed", StringComparison.OrdinalIgnoreCase) ||
            string.Equals(value, "Microsoft.PreIndexed.Package", StringComparison.OrdinalIgnoreCase))
        {
            return SourceKind.PreIndexed;
        }

        throw new InvalidOperationException($"Unsupported source type: {value}");
    }
}
