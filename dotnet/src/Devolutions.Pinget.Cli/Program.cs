using System.CommandLine;
using System.CommandLine.Builder;
using System.CommandLine.Parsing;
using System.Security.Cryptography;
using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.Json.Serialization.Metadata;
using Devolutions.Pinget.Cli;
using Devolutions.Pinget.Core;

const string Version = "0.15.0";
const string UpgradeUnsupportedWarning = "Upgrading packages is not supported on this platform; no changes were made.";

using var utf8Output = CliConsole.UseUtf8Output();

if (args.Length == 1 && (string.Equals(args[0], "--version", StringComparison.OrdinalIgnoreCase) || string.Equals(args[0], "-v", StringComparison.OrdinalIgnoreCase)))
{
    PrintVersion();
    return 0;
}

var rootCommand = new RootCommand("Pinget: portable winget in pure C#");

var outputOption = new Option<string?>("--output", "Output format: text, json, or yaml");
outputOption.AddAlias("-o");
outputOption.FromAmong("text", "json", "yaml");
rootCommand.AddGlobalOption(outputOption);

var infoOption = new Option<bool>("--info", "Display general info");
rootCommand.AddGlobalOption(infoOption);

var commonOptions = new CliCommonOptions();
commonOptions.AddTo(rootCommand);

// ── Common options ──
Option<string?> QueryArg(string description = "Query")
{
    var o = new Option<string?>("--query", description);
    o.AddAlias("-q");
    return o;
}
Option<string?> IdOpt() => new("--id", "Filter by id");
Option<string?> NameOpt() => new("--name", "Filter by name");
Option<string?> MonikerOpt() => new("--moniker", "Filter by moniker");
Option<string?> SourceOpt() { var o = new Option<string?>("--source", "Source name"); o.AddAlias("-s"); return o; }
Option<bool> ExactOpt() { var o = new Option<bool>("--exact", "Exact match"); o.AddAlias("-e"); return o; }
Option<int?> CountOpt()
{
    var o = new Option<int?>("--count", "Max results"); o.AddAlias("-n");
    o.AddValidator(result =>
    {
        // Non-numeric tokens are already reported by the int parser.
        if (result.Tokens.Count > 0 &&
            int.TryParse(result.Tokens[^1].Value, System.Globalization.NumberStyles.Integer, System.Globalization.CultureInfo.InvariantCulture, out var count) &&
            !CliValidation.IsValidCount(count))
        {
            result.ErrorMessage = CliValidation.CountOutOfBoundsMessage;
        }
    });
    return o;
}
Option<string?> VersionOpt() { var o = new Option<string?>("--version", "Version"); o.AddAlias("-v"); return o; }

// ── Search command ──
var searchCommand = new Command("search", "Search for packages");
var sqArg = new Argument<string?>("query", () => null, "Search query");
var sqOpt = QueryArg(); var sidOpt = IdOpt(); var snOpt = NameOpt(); var smOpt = MonikerOpt();
var ssOpt = SourceOpt(); var seOpt = ExactOpt(); var scOpt = CountOpt();
var sTagOpt = new Option<string?>("--tag", "Filter by tag");
var sCmdOpt = new Option<string?>("--command", "Filter by command"); sCmdOpt.AddAlias("--cmd");
var sVersionsOpt = new Option<bool>("--versions", "Show versions");
var sManifestsOpt = new Option<bool>("--manifests", "Return show-style manifests");
foreach (var o in new Option[] { sqOpt, sidOpt, snOpt, smOpt, ssOpt, seOpt, scOpt, sTagOpt, sCmdOpt, sVersionsOpt, sManifestsOpt })
    searchCommand.AddOption(o);
searchCommand.AddArgument(sqArg);

searchCommand.SetHandler((ctx) =>
{
    var output = GetOutputFormat(ctx.ParseResult.GetValueForOption(outputOption));
    var query = new PackageQuery
    {
        Query = ctx.ParseResult.GetValueForArgument(sqArg) ?? ctx.ParseResult.GetValueForOption(sqOpt),
        Id = ctx.ParseResult.GetValueForOption(sidOpt),
        Name = ctx.ParseResult.GetValueForOption(snOpt),
        Moniker = ctx.ParseResult.GetValueForOption(smOpt),
        Tag = ctx.ParseResult.GetValueForOption(sTagOpt),
        Command = ctx.ParseResult.GetValueForOption(sCmdOpt),
        Source = ctx.ParseResult.GetValueForOption(ssOpt),
        Count = ctx.ParseResult.GetValueForOption(scOpt),
        Exact = ctx.ParseResult.GetValueForOption(seOpt),
    };

    using var repo = Repository.Open();
    if (ctx.ParseResult.GetValueForOption(sManifestsOpt))
    {
        if (output == OutputFormat.Text)
            throw new InvalidOperationException("--manifests requires --output json or yaml");
        if (ctx.ParseResult.GetValueForOption(sVersionsOpt))
            throw new InvalidOperationException("--manifests cannot be combined with --versions");

        WriteDynamicStructuredOutput(repo.SearchManifests(query), output);
    }
    else if (ctx.ParseResult.GetValueForOption(sVersionsOpt))
    {
        var result = repo.SearchVersions(query);
        if (output != OutputFormat.Text) WriteStructuredOutput(result, output, PingetJsonContext.Default.VersionsResult);
        else PrintVersions(result);
    }
    else
    {
        var result = repo.Search(query);
        if (output != OutputFormat.Text) WriteStructuredOutput(result, output, PingetJsonContext.Default.SearchResponse);
        else PrintSearch(result);
    }
});

// ── Show command ──
var showCommand = new Command("show", "Show package info");
var shArg = new Argument<string?>("query", () => null, "Package query");
var shqOpt = QueryArg(); var shidOpt = IdOpt(); var shnOpt = NameOpt(); var shmOpt = MonikerOpt();
var shsOpt = SourceOpt(); var sheOpt = ExactOpt(); var shvOpt = VersionOpt();
var shVerOpt = new Option<bool>("--versions", "Show available versions");
var shLocaleOpt = new Option<string?>("--locale", "Installer locale");
var shTypeOpt = new Option<string?>("--installer-type", "Installer type");
var shArchOpt = new Option<string?>("--architecture", "Architecture"); shArchOpt.AddAlias("-a");
var shScopeOpt = new Option<string?>("--scope", "Install scope");
foreach (var o in new Option[] { shqOpt, shidOpt, shnOpt, shmOpt, shsOpt, sheOpt, shvOpt, shVerOpt, shLocaleOpt, shTypeOpt, shArchOpt, shScopeOpt })
    showCommand.AddOption(o);
showCommand.AddArgument(shArg);

showCommand.SetHandler((ctx) =>
{
    var output = GetOutputFormat(ctx.ParseResult.GetValueForOption(outputOption));
    var query = new PackageQuery
    {
        Query = ctx.ParseResult.GetValueForArgument(shArg) ?? ctx.ParseResult.GetValueForOption(shqOpt),
        Id = ctx.ParseResult.GetValueForOption(shidOpt),
        Name = ctx.ParseResult.GetValueForOption(shnOpt),
        Moniker = ctx.ParseResult.GetValueForOption(shmOpt),
        Source = ctx.ParseResult.GetValueForOption(shsOpt),
        Exact = ctx.ParseResult.GetValueForOption(sheOpt),
        Version = ctx.ParseResult.GetValueForOption(shvOpt),
        Locale = ctx.ParseResult.GetValueForOption(shLocaleOpt),
        InstallerType = ctx.ParseResult.GetValueForOption(shTypeOpt),
        InstallerArchitecture = ctx.ParseResult.GetValueForOption(shArchOpt),
        InstallScope = ctx.ParseResult.GetValueForOption(shScopeOpt),
    };

    using var repo = Repository.Open();
    if (ctx.ParseResult.GetValueForOption(shVerOpt))
    {
        var result = repo.ShowVersions(query);
        if (output != OutputFormat.Text) WriteStructuredOutput(result, output, PingetJsonContext.Default.VersionsResult);
        else PrintVersions(result);
    }
    else
    {
        var result = repo.Show(query);
        if (output != OutputFormat.Text) WriteManifestStructuredOutput(result.ToSerializableManifest(), output);
        else PrintShow(result);
    }
});

// ── List command ──
var listCommand = new Command("list", "List installed packages");
listCommand.AddAlias("ls");
var lArg = new Argument<string?>("query", () => null, "Package query");
var lqOpt = QueryArg(); var lidOpt = IdOpt(); var lnOpt = NameOpt(); var lmOpt = MonikerOpt();
var lsOpt = SourceOpt(); var leOpt = ExactOpt(); var lcOpt = CountOpt();
var lTagOpt = new Option<string?>("--tag", "Filter by tag");
var lCmdOpt = new Option<string?>("--command", "Filter by command"); lCmdOpt.AddAlias("--cmd");
var lScopeOpt = new Option<string?>("--scope", "Install scope");
var lUpgradeOpt = new Option<bool>("--upgrade-available", "Show upgradeable only");
var lUnknownOpt = new Option<bool>("--include-unknown", "Include unknown versions"); lUnknownOpt.AddAlias("-u");
var lPinnedOpt = new Option<bool>("--include-pinned", "Include pinned packages");
var lDetailsOpt = new Option<bool>("--details", "Show details");
foreach (var o in new Option[] { lqOpt, lidOpt, lnOpt, lmOpt, lsOpt, leOpt, lcOpt, lTagOpt, lCmdOpt, lScopeOpt, lUpgradeOpt, lUnknownOpt, lPinnedOpt, lDetailsOpt })
    listCommand.AddOption(o);
listCommand.AddArgument(lArg);
// As in WinGet (ListCommand::ValidateArgumentsInternal), these only apply to --upgrade-available.
listCommand.AddValidator(result =>
{
    if (result.GetValueForOption(lUpgradeOpt))
        return;
    if (result.GetValueForOption(lUnknownOpt))
        result.ErrorMessage = CliValidation.DependencyArgumentMissing("include-unknown", "upgrade-available");
    else if (result.GetValueForOption(lPinnedOpt))
        result.ErrorMessage = CliValidation.DependencyArgumentMissing("include-pinned", "upgrade-available");
});

listCommand.SetHandler((ctx) =>
{
    var output = GetOutputFormat(ctx.ParseResult.GetValueForOption(outputOption));
    var details = ctx.ParseResult.GetValueForOption(lDetailsOpt);
    var upgrade = ctx.ParseResult.GetValueForOption(lUpgradeOpt);
    var query = new ListQuery
    {
        Query = ctx.ParseResult.GetValueForArgument(lArg) ?? ctx.ParseResult.GetValueForOption(lqOpt),
        Id = ctx.ParseResult.GetValueForOption(lidOpt),
        Name = ctx.ParseResult.GetValueForOption(lnOpt),
        Moniker = ctx.ParseResult.GetValueForOption(lmOpt),
        Tag = ctx.ParseResult.GetValueForOption(lTagOpt),
        Command = ctx.ParseResult.GetValueForOption(lCmdOpt),
        Source = ctx.ParseResult.GetValueForOption(lsOpt),
        Count = ctx.ParseResult.GetValueForOption(lcOpt),
        Exact = ctx.ParseResult.GetValueForOption(leOpt),
        InstallScope = ctx.ParseResult.GetValueForOption(lScopeOpt),
        UpgradeOnly = upgrade,
        IncludeUnknown = ctx.ParseResult.GetValueForOption(lUnknownOpt),
        IncludePinned = ctx.ParseResult.GetValueForOption(lPinnedOpt),
    };

    using var repo = Repository.Open();
    var result = repo.List(query);
    if (output != OutputFormat.Text) WriteStructuredOutput(result, output, PingetJsonContext.Default.ListResponse);
    else PrintListResult(result, details, upgrade);
});

// ── Upgrade command ──
var upgradeCommand = new Command("upgrade", "Upgrade packages");
upgradeCommand.AddAlias("update");
var uArg = new Argument<string?>("query", () => null, "Package query");
var uqOpt = QueryArg(); var uidOpt = IdOpt(); var unOpt = NameOpt(); var umOpt = MonikerOpt();
var usOpt = SourceOpt(); var ueOpt = ExactOpt(); var ucOpt = CountOpt(); var uvOpt = VersionOpt();
var uManifestOpt = new Option<string?>("--manifest", "Local manifest file or directory"); uManifestOpt.AddAlias("-m");
var uLocaleOpt = new Option<string?>("--locale", "Installer locale");
var uTypeOpt = new Option<string?>("--installer-type", "Installer type");
var uArchOpt = new Option<string?>("--architecture", "Architecture"); uArchOpt.AddAlias("-a");
var uPlatformOpt = new Option<string?>("--platform", "Target platform");
var uOsVersionOpt = new Option<string?>("--os-version", "Target OS version");
var uScopeOpt = new Option<string?>("--scope", "Install scope");
var uUnknownOpt = new Option<bool>("--include-unknown", "Include unknown"); uUnknownOpt.AddAlias("-u");
var uPinnedOpt = new Option<bool>("--include-pinned", "Include pinned");
var uAllOpt = new Option<bool>("--all", "Upgrade all"); uAllOpt.AddAlias("-r"); uAllOpt.AddAlias("--recurse");
var uLogOpt = new Option<string?>("--log", "Installer log path");
var uCustomOpt = new Option<string?>("--custom", "Additional installer switches");
var uOverrideOpt = new Option<string?>("--override", "Override installer arguments");
var uLocationOpt = new Option<string?>("--location", "Install location"); uLocationOpt.AddAlias("-l");
var uIgnoreSecurityHashOpt = new Option<bool>("--ignore-security-hash", "Ignore installer hash mismatches");
var uGithubMirrorOpt = new Option<string?>("--github-mirror", "Mirror GitHub release downloads using this URL prefix");
var uSkipDependenciesOpt = new Option<bool>("--skip-dependencies", "Skip package dependencies");
var uDependencySourceOpt = new Option<string?>("--dependency-source", "Source to use when resolving dependencies");
var uAcceptPkgAgreementsOpt = new Option<bool>("--accept-package-agreements", "Accept package agreements");
var uForceOpt = new Option<bool>("--force", "Force install behavior");
var uUninstallPreviousOpt = new Option<bool>("--uninstall-previous", "Uninstall previous versions before installing");
var uSilentOpt = new Option<bool>("--silent", "Silent install"); uSilentOpt.AddAlias("-h");
var uInteractiveOpt = new Option<bool>("--interactive", "Interactive install"); uInteractiveOpt.AddAlias("-i");
foreach (var o in new Option[] { uqOpt, uidOpt, unOpt, umOpt, usOpt, ueOpt, ucOpt, uvOpt, uManifestOpt, uLocaleOpt, uTypeOpt, uArchOpt, uPlatformOpt, uOsVersionOpt, uScopeOpt, uUnknownOpt, uPinnedOpt, uAllOpt, uLogOpt, uCustomOpt, uOverrideOpt, uLocationOpt, uIgnoreSecurityHashOpt, uGithubMirrorOpt, uSkipDependenciesOpt, uDependencySourceOpt, uAcceptPkgAgreementsOpt, uForceOpt, uUninstallPreviousOpt, uSilentOpt, uInteractiveOpt })
    upgradeCommand.AddOption(o);
upgradeCommand.AddArgument(uArg);

upgradeCommand.SetHandler((ctx) =>
{
    var output = GetOutputFormat(ctx.ParseResult.GetValueForOption(outputOption));
    var manifestPath = ctx.ParseResult.GetValueForOption(uManifestOpt);
    var interactive = ctx.ParseResult.GetValueForOption(uInteractiveOpt);
    var silent = ctx.ParseResult.GetValueForOption(uSilentOpt);
    var hasExplicitUpgradeSelector =
        ctx.ParseResult.GetValueForArgument(uArg) is not null ||
        ctx.ParseResult.GetValueForOption(uqOpt) is not null ||
        ctx.ParseResult.GetValueForOption(uidOpt) is not null ||
        ctx.ParseResult.GetValueForOption(unOpt) is not null ||
        ctx.ParseResult.GetValueForOption(umOpt) is not null;
    if (silent && interactive)
        throw new InvalidOperationException("--silent and --interactive cannot be used together.");

    var upgradeAll = ctx.ParseResult.GetValueForOption(uAllOpt);
    var doInstall = !string.IsNullOrWhiteSpace(manifestPath)
        || upgradeAll
        || hasExplicitUpgradeSelector;

    var query = new ListQuery
    {
        Query = ctx.ParseResult.GetValueForArgument(uArg) ?? ctx.ParseResult.GetValueForOption(uqOpt),
        Id = ctx.ParseResult.GetValueForOption(uidOpt),
        Name = ctx.ParseResult.GetValueForOption(unOpt),
        Moniker = ctx.ParseResult.GetValueForOption(umOpt),
        Source = ctx.ParseResult.GetValueForOption(usOpt),
        Count = ctx.ParseResult.GetValueForOption(ucOpt),
        Exact = ctx.ParseResult.GetValueForOption(ueOpt),
        // --version is the upgrade target. ListQuery.Version filters on the *installed*
        // version, so it must not be set here; the target goes on the install query below.
        InstallScope = ctx.ParseResult.GetValueForOption(uScopeOpt),
        UpgradeOnly = true,
        IncludeUnknown = ctx.ParseResult.GetValueForOption(uUnknownOpt),
        IncludePinned = ctx.ParseResult.GetValueForOption(uPinnedOpt) || hasExplicitUpgradeSelector,
    };

    var installQuery = new PackageQuery
    {
        Query = query.Query,
        Id = query.Id,
        Name = query.Name,
        Moniker = query.Moniker,
        Source = query.Source,
        Exact = query.Exact,
        Version = ctx.ParseResult.GetValueForOption(uvOpt),
        Locale = ctx.ParseResult.GetValueForOption(uLocaleOpt),
        InstallerType = ctx.ParseResult.GetValueForOption(uTypeOpt),
        InstallerArchitecture = ctx.ParseResult.GetValueForOption(uArchOpt),
        Platform = ctx.ParseResult.GetValueForOption(uPlatformOpt),
        OsVersion = ctx.ParseResult.GetValueForOption(uOsVersionOpt),
        InstallScope = query.InstallScope,
    };

    using var repo = doInstall ? OpenRepositoryForPackageAction() : Repository.Open();
    if (doInstall && !OperatingSystem.IsWindows() && !repo.HasHomebrewPackages)
    {
        PrintWarnings([UpgradeUnsupportedWarning]);
        Console.WriteLine("No changes were made.");
        return;
    }

    // A named upgrade checks pins below against the requested target version and reports a pinned
    // package; the list itself only hides pinned rows for implicit upgrades.
    var result = hasExplicitUpgradeSelector ? repo.ListIgnoringPins(query) : repo.List(query);
    var mode = interactive ? InstallerMode.Interactive : silent ? InstallerMode.Silent : InstallerMode.SilentWithProgress;
    var baseInstallRequest = CreateInstallRequest(
        installQuery,
        manifestPath,
        mode,
        ctx.ParseResult.GetValueForOption(uLogOpt),
        ctx.ParseResult.GetValueForOption(uCustomOpt),
        ctx.ParseResult.GetValueForOption(uOverrideOpt),
        ctx.ParseResult.GetValueForOption(uLocationOpt),
        ctx.ParseResult.GetValueForOption(uSkipDependenciesOpt),
        false,
        ctx.ParseResult.GetValueForOption(uAcceptPkgAgreementsOpt),
        ctx.ParseResult.GetValueForOption(uForceOpt),
        null,
        ctx.ParseResult.GetValueForOption(uUninstallPreviousOpt),
        ctx.ParseResult.GetValueForOption(uIgnoreSecurityHashOpt),
        ctx.ParseResult.GetValueForOption(uDependencySourceOpt),
        false,
        githubMirror: ctx.ParseResult.GetValueForOption(uGithubMirrorOpt));

    if (!doInstall)
    {
        if (output != OutputFormat.Text) WriteStructuredOutput(result, output, PingetJsonContext.Default.ListResponse);
        else PrintListResult(result, false, true);
    }
    else if (!string.IsNullOrWhiteSpace(manifestPath))
    {
        var installResult = repo.Install(baseInstallRequest);
        ctx.ExitCode = PrintPackageActionResult(installResult, "upgrade", "upgraded");
    }
    else
    {
        var upgradeable = UpgradeTargetSelector.Select(
            result.Matches,
            upgradeAll,
            query.Query,
            query.Id,
            query.Name,
            query.Moniker);
        var pins = repo.ListPins();
        var upgradedCount = 0;
        var failureCount = 0;
        if (upgradeable.Count == 0)
        {
            ctx.ExitCode = UpgradeTargetSelector.ReportNoApplicableUpgrade(upgradeAll);
        }
        else
        {
            foreach (var m in upgradeable)
            {
                Console.WriteLine($"Upgrading {m.Id} from {m.InstalledVersion} to {m.AvailableVersion ?? "?"} ...");
                try
                {
                    var pin = FindMatchingPin(m, pins);
                    var targetVersion = installQuery.Version ?? m.AvailableVersion ?? "";
                    if (pin is not null && PinPolicy.UpgradeBlockMessage(pin, targetVersion, query.IncludePinned) is { } pinMessage)
                    {
                        Console.WriteLine($"  {pinMessage}");
                        failureCount++;
                        continue;
                    }

                    var r = repo.Install(baseInstallRequest with
                    {
                        Query = new PackageQuery
                        {
                            Id = m.Id,
                            Source = installQuery.Source ?? m.SourceName,
                            Exact = true,
                            Version = installQuery.Version,
                            Locale = installQuery.Locale,
                            InstallerType = installQuery.InstallerType,
                            InstallerArchitecture = installQuery.InstallerArchitecture,
                            Platform = installQuery.Platform,
                            OsVersion = installQuery.OsVersion,
                            InstallScope = installQuery.InstallScope,
                        },
                        ManifestPath = null,
                    });
                    PrintWarnings(r.Warnings);
                    Console.WriteLine(r.NoOp
                        ? $"  No changes were made for {m.Id}"
                        : r.Success
                            ? $"  Successfully upgraded {m.Id}"
                            : $"  Failed to upgrade {m.Id} (exit code: {r.ExitCode})");
                    if (r.Success && !r.NoOp)
                        upgradedCount++;
                    else if (!r.Success)
                        failureCount++;
                }
                catch (Exception ex)
                {
                    Console.Error.WriteLine($"  Error upgrading {m.Id}: {ex.Message}");
                    failureCount++;
                }
            }
            Console.WriteLine($"{upgradedCount} of {upgradeable.Count} package(s) upgraded.");
            if (failureCount > 0)
            {
                // Surface the failure to the caller (UniGetUI, scripts, etc.) so
                // they don't treat a partial failure as success.
                Console.Error.WriteLine($"{failureCount} package(s) failed to upgrade during upgrade --all");
                ctx.ExitCode = 1;
            }
        }
    }
});

// ── Source commands ──
var sourceCommand = new Command("source", "Manage sources");
var sourceListCmd = new Command("list", "List sources");
var sourceUpdateCmd = new Command("update", "Update sources");
var suSourceArg = new Argument<string?>("source", () => null, "Source name");
sourceUpdateCmd.AddArgument(suSourceArg);
var sourceExportCmd = new Command("export", "Export sources");
var sourceAddCmd = new Command("add", "Add source");
var saNameArg = new Argument<string?>("name", () => null, "Source name");
var saArgArg = new Argument<string?>("arg", () => null, "Source URL");
var saNameOpt = new Option<string?>("--name", "Source name"); saNameOpt.AddAlias("-n");
var saArgOpt = new Option<string?>("--arg", "Source URL"); saArgOpt.AddAlias("-a");
var saTypeOpt = new Option<string?>("--type", "Source type"); saTypeOpt.AddAlias("-t");
var saTrustLevelOpt = new Option<string?>("--trust-level", "Source trust level");
var saPublisherOpt = new Option<string?>("--publisher", "Expected MSIX publisher distinguished name for a pre-indexed source");
var saTrustedCaOpt = new Option<string[]>("--trusted-ca", "Explicit TLS and MSIX signing trust anchor certificate (repeatable)")
{
    ArgumentHelpName = "certificate",
    AllowMultipleArgumentsPerToken = false,
};
var saCertThumbprintOpt = new Option<string[]>("--cert-thumbprint", "Pin MSIX signer certificate thumbprint (SHA-256 or SHA-1 hex; repeatable)")
{
    ArgumentHelpName = "thumbprint",
    AllowMultipleArgumentsPerToken = false,
};
saCertThumbprintOpt.AddAlias("--pin-cert-thumbprint");
var saArtifactSigningPublisherIdOpt = new Option<string[]>("--artifact-signing-publisher-id", "Pin Azure Artifact Signing publisher ID (repeatable)")
{
    ArgumentHelpName = "publisher-id",
    AllowMultipleArgumentsPerToken = false,
};
saArtifactSigningPublisherIdOpt.AddAlias("--pin-publisher-id");
var saAutoPinOpt = new Option<bool>("--auto-pin", "Download and verify the source MSIX now and automatically pin its signer");
saAutoPinOpt.AddAlias("--pin-signing");
var saExplicitOpt = new Option<bool>("--explicit", "Exclude source from discovery unless specified");
sourceAddCmd.AddArgument(saNameArg); sourceAddCmd.AddArgument(saArgArg);
foreach (var o in new Option[]
{
    saNameOpt, saArgOpt, saTypeOpt, saTrustLevelOpt, saPublisherOpt, saTrustedCaOpt,
    saCertThumbprintOpt, saArtifactSigningPublisherIdOpt, saAutoPinOpt, saExplicitOpt,
})
    sourceAddCmd.AddOption(o);
var sourceEditCmd = new Command("edit", "Edit source");
sourceEditCmd.AddAlias("config");
sourceEditCmd.AddAlias("set");
var seNameOpt = new Option<string?>("--name", "Source name"); seNameOpt.AddAlias("-n");
var seExplicitOpt = new Option<bool?>("--explicit", "Excludes a source from discovery (true or false)"); seExplicitOpt.AddAlias("-e");
var seCertThumbprintOpt = new Option<string[]>("--cert-thumbprint", "Set pinned MSIX signer certificate thumbprints (SHA-256 or SHA-1 hex; repeatable)")
{
    ArgumentHelpName = "thumbprint",
    AllowMultipleArgumentsPerToken = false,
};
seCertThumbprintOpt.AddAlias("--pin-cert-thumbprint");
var seArtifactSigningPublisherIdOpt = new Option<string[]>("--artifact-signing-publisher-id", "Set pinned Azure Artifact Signing publisher IDs (repeatable)")
{
    ArgumentHelpName = "publisher-id",
    AllowMultipleArgumentsPerToken = false,
};
seArtifactSigningPublisherIdOpt.AddAlias("--pin-publisher-id");
var sePublisherOpt = new Option<string?>("--publisher", "Set expected MSIX publisher distinguished name");
var seTrustedCaOpt = new Option<string[]>("--trusted-ca", "Set explicit TLS and MSIX signing trust anchor certificates (repeatable)")
{
    ArgumentHelpName = "certificate",
    AllowMultipleArgumentsPerToken = false,
};
var seAutoPinOpt = new Option<bool>("--auto-pin", "Download and verify the source MSIX now and replace its signing pins");
seAutoPinOpt.AddAlias("--pin-signing");
var seClearSigningPinsOpt = new Option<bool>("--clear-signing-pins", "Clear code signing pins from the source");
foreach (var o in new Option[]
{
    seNameOpt, seExplicitOpt, seCertThumbprintOpt, seArtifactSigningPublisherIdOpt,
    sePublisherOpt, seTrustedCaOpt, seAutoPinOpt, seClearSigningPinsOpt,
})
    sourceEditCmd.AddOption(o);
var sourceRemoveCmd = new Command("remove", "Remove source");
var srNameArg = new Argument<string>("name", "Source name");
sourceRemoveCmd.AddArgument(srNameArg);
var sourceResetCmd = new Command("reset", "Reset sources");
var srNameOpt = new Option<string?>("--name", "Source name"); srNameOpt.AddAlias("-n");
var srForceOpt = new Option<bool>("--force", "Force reset");
sourceResetCmd.AddOption(srNameOpt);
sourceResetCmd.AddOption(srForceOpt);
sourceCommand.AddCommand(sourceListCmd);
sourceCommand.AddCommand(sourceUpdateCmd);
sourceCommand.AddCommand(sourceExportCmd);
sourceCommand.AddCommand(sourceAddCmd);
sourceCommand.AddCommand(sourceEditCmd);
sourceCommand.AddCommand(sourceRemoveCmd);
sourceCommand.AddCommand(sourceResetCmd);

sourceListCmd.SetHandler(() =>
{
    using var repo = Repository.Open();
    PrintSources(repo.ListSources());
});

sourceUpdateCmd.SetHandler((ctx) =>
{
    using var repo = Repository.Open();
    var results = repo.UpdateSources(ctx.ParseResult.GetValueForArgument(suSourceArg));
    foreach (var r in results)
        Console.WriteLine(r.Success ? $"{r.Name} [{r.Kind}]: {r.Detail}" : $"{r.Name} [{r.Kind}]: failed: {r.Detail}");

    // Every source is attempted and reported, but the command still fails when any did.
    var failed = results.Where(r => !r.Success).Select(r => r.Name).ToList();
    if (failed.Count > 0)
    {
        Console.Error.WriteLine($"{failed.Count} source(s) failed to update: {string.Join(", ", failed)}");
        ctx.ExitCode = 1;
    }
});

sourceExportCmd.SetHandler(() =>
{
    using var repo = Repository.Open();
    var sources = repo.ListSources().Select(s => new SourceExportEntry(
        Name: s.Name,
        Type: FormatSourceType(s.Kind),
        Arg: s.Arg,
        Data: s.Identifier,
        Identifier: s.Identifier,
        TrustLevel: s.TrustLevel,
        Explicit: s.Explicit,
        Priority: s.Priority,
        Publisher: !string.IsNullOrWhiteSpace(s.Publisher) ? s.Publisher : null,
        TrustedCa: s.TrustedCa.Count > 0 ? s.TrustedCa : (s.Kind == SourceKind.HomebrewPreIndexed ? s.TrustedCa : null),
        CertThumbprints: s.CertThumbprints.Count > 0 ? s.CertThumbprints : null,
        ArtifactSigningPublisherIds: s.ArtifactSigningPublisherIds.Count > 0 ? s.ArtifactSigningPublisherIds : null)).ToList();
    Console.WriteLine(StructuredOutputSerializer.SerializeJson(new SourceExportPayload(sources), CliJsonContext.Default.SourceExportPayload));
});

sourceAddCmd.SetHandler((ctx) =>
{
    var name = ResolveSourceAddValue(
        ctx.ParseResult.GetValueForArgument(saNameArg),
        ctx.ParseResult.GetValueForOption(saNameOpt),
        "name");
    var arg = ResolveSourceAddValue(
        ctx.ParseResult.GetValueForArgument(saArgArg),
        ctx.ParseResult.GetValueForOption(saArgOpt),
        "argument");
    var type = ctx.ParseResult.GetValueForOption(saTypeOpt);
    var trustLevel = ctx.ParseResult.GetValueForOption(saTrustLevelOpt);
    var publisher = ctx.ParseResult.GetValueForOption(saPublisherOpt);
    var trustedCa = ctx.ParseResult.GetValueForOption(saTrustedCaOpt) ?? [];
    var certThumbprints = ctx.ParseResult.GetValueForOption(saCertThumbprintOpt) ?? [];
    var artifactSigningPublisherIds = ctx.ParseResult.GetValueForOption(saArtifactSigningPublisherIdOpt) ?? [];
    var autoPin = ctx.ParseResult.GetValueForOption(saAutoPinOpt);
    var explicitSource = ctx.ParseResult.GetValueForOption(saExplicitOpt);
    using var repo = Repository.Open();
    var kind = ParseSourceKind(type);
    if (kind == SourceKind.HomebrewPreIndexed)
    {
        if (publisher is null && !autoPin)
            throw new InvalidOperationException("--publisher or --auto-pin is required for Pinget Homebrew sources.");
        if (trustLevel is not null || explicitSource)
            throw new InvalidOperationException("--trust-level and --explicit are not supported for Pinget Homebrew sources.");
    }

    var hasSigningPins = publisher is not null || trustedCa.Length > 0 ||
        certThumbprints.Length > 0 || artifactSigningPublisherIds.Length > 0 || autoPin;
    var signingPins = hasSigningPins
        ? new SourceSigningPinOptions
        {
            Publisher = publisher,
            TrustedCa = trustedCa,
            CertThumbprints = certThumbprints,
            ArtifactSigningPublisherIds = artifactSigningPublisherIds,
            AutoPin = autoPin,
        }
        : null;

    var autoPinResult = repo.AddSource(name, arg, kind, trustLevel ?? "None", explicitSource, priority: 0, signingPins);
    if (autoPinResult is not null)
        Console.WriteLine(FormatAutoPinMessage(autoPinResult));
    Console.WriteLine("Done");
});

sourceEditCmd.SetHandler((ctx) =>
{
    var name = ctx.ParseResult.GetValueForOption(seNameOpt);
    var explicitSource = ctx.ParseResult.GetValueForOption(seExplicitOpt);
    var certThumbprints = ctx.ParseResult.GetValueForOption(seCertThumbprintOpt) ?? [];
    var artifactSigningPublisherIds = ctx.ParseResult.GetValueForOption(seArtifactSigningPublisherIdOpt) ?? [];
    var publisher = ctx.ParseResult.GetValueForOption(sePublisherOpt);
    var trustedCa = ctx.ParseResult.GetValueForOption(seTrustedCaOpt) ?? [];
    var autoPin = ctx.ParseResult.GetValueForOption(seAutoPinOpt);
    var clearSigningPins = ctx.ParseResult.GetValueForOption(seClearSigningPinsOpt);

    if (string.IsNullOrWhiteSpace(name))
        throw new InvalidOperationException("source edit requires --name.");

    var hasSigningPins = publisher is not null || trustedCa.Length > 0 ||
        certThumbprints.Length > 0 || artifactSigningPublisherIds.Length > 0 || autoPin;
    if (!explicitSource.HasValue && !hasSigningPins && !clearSigningPins)
        throw new InvalidOperationException("source edit requires --explicit or a signing pin option.");

    var signingPins = hasSigningPins
        ? new SourceSigningPinOptions
        {
            Publisher = publisher,
            TrustedCa = trustedCa,
            CertThumbprints = certThumbprints,
            ArtifactSigningPublisherIds = artifactSigningPublisherIds,
            AutoPin = autoPin,
        }
        : null;

    using var repo = Repository.Open();
    var autoPinResult = repo.EditSource(
        name,
        explicitSource: explicitSource,
        signingPins: signingPins,
        clearSigningPins: clearSigningPins);
    if (autoPinResult is not null)
        Console.WriteLine(FormatAutoPinMessage(autoPinResult));
    Console.WriteLine("Done");
});

static string FormatAutoPinMessage(SourceAutoPinResult result) => result.PinKind switch
{
    SourceSigningPinKind.ArtifactSigningPublisherId => $"Pinned Azure Artifact Signing publisher ID: {result.PinValue}",
    SourceSigningPinKind.CertificateSha256 => $"Pinned certificate thumbprint (SHA-256): {result.PinValue}",
    _ => $"Pinned signer: {result.PinValue}",
};

sourceRemoveCmd.SetHandler((name) =>
{
    using var repo = Repository.Open();
    repo.RemoveSource(name);
    Console.WriteLine("Done");
}, srNameArg);

sourceResetCmd.SetHandler((ctx) =>
{
    var name = ctx.ParseResult.GetValueForOption(srNameOpt);
    var force = ctx.ParseResult.GetValueForOption(srForceOpt);
    using var repo = Repository.Open();
    if (!string.IsNullOrWhiteSpace(name))
        repo.ResetSource(name);
    else
    {
        if (!force) { Console.Error.WriteLine("error: Resetting all sources requires --force"); ctx.ExitCode = 1; return; }
        repo.ResetSources();
    }
    Console.WriteLine("Done");
});

// ── Cache warm ──
var cacheCommand = new Command("cache", "Cache management");
var cacheWarmCmd = new Command("warm", "Warm manifest cache");
var cwArg = new Argument<string?>("query", () => null, "Package query");
var cwqOpt = QueryArg(); var cwidOpt = IdOpt(); var cwsOpt = SourceOpt(); var cweOpt = ExactOpt();
cacheWarmCmd.AddArgument(cwArg);
foreach (var o in new Option[] { cwqOpt, cwidOpt, cwsOpt, cweOpt }) cacheWarmCmd.AddOption(o);
cacheCommand.AddCommand(cacheWarmCmd);

cacheWarmCmd.SetHandler((ctx) =>
{
    var output = GetOutputFormat(ctx.ParseResult.GetValueForOption(outputOption));
    var query = new PackageQuery
    {
        Query = ctx.ParseResult.GetValueForArgument(cwArg) ?? ctx.ParseResult.GetValueForOption(cwqOpt),
        Id = ctx.ParseResult.GetValueForOption(cwidOpt),
        Source = ctx.ParseResult.GetValueForOption(cwsOpt),
        Exact = ctx.ParseResult.GetValueForOption(cweOpt),
    };
    using var repo = Repository.Open();
    var result = repo.WarmCache(query);
    if (output != OutputFormat.Text) WriteStructuredOutput(result, output, PingetJsonContext.Default.CacheWarmResult);
    else
    {
        Console.WriteLine($"Warmed cache for {result.Package.Name} [{result.Package.Id}]");
        foreach (var f in result.CachedFiles) Console.WriteLine($"  {f}");
    }
});

// ── Hash ──
var hashCommand = new Command("hash", "Hash a file");
var hashFileArg = new Argument<string?>("file", () => null, "File path");
// WinGet's file argument is positional but may also be named (--file/-f).
var hashFileOpt = new Option<string?>("--file", "File path"); hashFileOpt.AddAlias("-f");
var hashMsixOpt = new Option<bool>("--msix", "MSIX signature hash"); hashMsixOpt.AddAlias("-m");
hashCommand.AddArgument(hashFileArg); hashCommand.AddOption(hashFileOpt); hashCommand.AddOption(hashMsixOpt);
hashCommand.AddValidator(result =>
    result.ErrorMessage = FileArgumentError(result.GetValueForArgument(hashFileArg), result.GetValueForOption(hashFileOpt), "file"));

hashCommand.SetHandler((ctx) =>
{
    var file = ctx.ParseResult.GetValueForArgument(hashFileArg) ?? ctx.ParseResult.GetValueForOption(hashFileOpt)!;
    try
    {
        // Labelled like WinGet's output (InstallerSha256 is also the manifest field name).
        Console.WriteLine($"InstallerSha256: {FileHasher.Sha256FileHex(file)}");
        if (ctx.ParseResult.GetValueForOption(hashMsixOpt))
            Console.WriteLine($"SignatureSha256: {FileHasher.MsixSignatureSha256Hex(file)}");
    }
    catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or InvalidDataException)
    {
        Console.Error.WriteLine($"error: {ex.Message}");
        ctx.ExitCode = 1;
    }
});

// ── Export ──
var exportCommand = new Command("export", "Export installed packages");
// WinGet's output file argument is positional but may also be named (--output/-o).
var exOutputArg = new Argument<string?>("output", () => null, "Output file");
var exOutputOpt = new Option<string?>("--output", "Output file"); exOutputOpt.AddAlias("-o");
var exSourceOpt = SourceOpt();
var exVersionsOpt = new Option<bool>("--include-versions", "Include versions");
exportCommand.AddArgument(exOutputArg); exportCommand.AddOption(exOutputOpt); exportCommand.AddOption(exSourceOpt); exportCommand.AddOption(exVersionsOpt);
exportCommand.AddValidator(result =>
    result.ErrorMessage = FileArgumentError(result.GetValueForArgument(exOutputArg), result.GetValueForOption(exOutputOpt), "output"));

exportCommand.SetHandler((ctx) =>
{
    var output = ctx.ParseResult.GetValueForArgument(exOutputArg) ?? ctx.ParseResult.GetValueForOption(exOutputOpt)!;
    var source = ctx.ParseResult.GetValueForOption(exSourceOpt);
    var includeVersions = ctx.ParseResult.GetValueForOption(exVersionsOpt);
    using var repo = Repository.Open();
    // List everything (plain `list` already correlates installed packages to their source),
    // then filter by source here: `list --source` needs a text query, and any query filters.
    var listResult = repo.List(new ListQuery());
    var export = ExportPayloadBuilder.Build(listResult.Matches, repo.ListSources(), source, includeVersions, Version);
    File.WriteAllText(output, StructuredOutputSerializer.SerializeJson(export, CliJsonContext.Default.PackagesExportPayload));
    Console.WriteLine($"Exported {export.Sources.Sum(s => s.Packages.Count)} packages to {output}");
});

// ── Error ──
var errorCommand = new Command("error", "Look up error codes");
var errInputArg = new Argument<string>("input", "Error code");
errorCommand.AddArgument(errInputArg);

errorCommand.SetHandler(ctx => { ctx.ExitCode = PrintErrorLookup(ctx.ParseResult.GetValueForArgument(errInputArg)); });

// ── Settings ──
var settingsCommand = new Command("settings", "Settings");
settingsCommand.AddAlias("config");
var settingsEnableOpt = new Option<string?>("--enable", "Enables the specific administrator setting");
var settingsDisableOpt = new Option<string?>("--disable", "Disables the specific administrator setting");
settingsCommand.AddOption(settingsEnableOpt);
settingsCommand.AddOption(settingsDisableOpt);
var settingsExportCmd = new Command("export", "Export settings");
var settingsSetCmd = new Command("set", "Sets the value of an admin setting.");
var settingsSetNameOpt = new Option<string>("--setting", "Name of the setting to modify") { IsRequired = true };
var settingsSetValueOpt = new Option<string>("--value", "Value to set for the setting.") { IsRequired = true };
settingsSetCmd.AddOption(settingsSetNameOpt);
settingsSetCmd.AddOption(settingsSetValueOpt);
var settingsResetCmd = new Command("reset", "Resets an admin setting to its default value.");
var settingsResetNameOpt = new Option<string?>("--setting", "Name of the setting to modify");
var settingsResetAllOpt = new Option<bool>("--recurse", "Resets all admin settings");
settingsResetAllOpt.AddAlias("-r");
settingsResetAllOpt.AddAlias("--all");
settingsResetCmd.AddOption(settingsResetNameOpt);
settingsResetCmd.AddOption(settingsResetAllOpt);
settingsCommand.AddCommand(settingsExportCmd);
settingsCommand.AddCommand(settingsSetCmd);
settingsCommand.AddCommand(settingsResetCmd);

settingsCommand.SetHandler((ctx) =>
{
    var enable = ctx.ParseResult.GetValueForOption(settingsEnableOpt);
    var disable = ctx.ParseResult.GetValueForOption(settingsDisableOpt);
    if (!string.IsNullOrWhiteSpace(enable) && !string.IsNullOrWhiteSpace(disable))
        throw new InvalidOperationException("--enable and --disable cannot be used together.");

    using var repo = Repository.Open();
    if (!string.IsNullOrWhiteSpace(enable))
    {
        repo.SetAdminSetting(enable, true);
        Console.WriteLine($"Enabled admin setting '{enable}'.");
        return;
    }

    if (!string.IsNullOrWhiteSpace(disable))
    {
        repo.SetAdminSetting(disable, false);
        Console.WriteLine($"Disabled admin setting '{disable}'.");
        return;
    }

    WriteJsonNode(repo.GetUserSettings(), GetOutputFormat(ctx.ParseResult.GetValueForOption(outputOption)));
});

settingsExportCmd.SetHandler((ctx) =>
{
    using var repo = Repository.Open();
    WriteJsonNode(repo.GetUserSettings(), GetOutputFormat(ctx.ParseResult.GetValueForOption(outputOption)));
});

settingsSetCmd.SetHandler((ctx) =>
{
    using var repo = Repository.Open();
    var name = ctx.ParseResult.GetValueForOption(settingsSetNameOpt)
        ?? throw new InvalidOperationException("settings set requires --setting.");
    var rawValue = ctx.ParseResult.GetValueForOption(settingsSetValueOpt)
        ?? throw new InvalidOperationException("settings set requires --value.");
    var value = ParseBooleanSettingValue(rawValue);
    repo.SetAdminSetting(name, value);
    var output = GetOutputFormat(ctx.ParseResult.GetValueForOption(outputOption));
    if (output != OutputFormat.Text)
        WriteJsonNode(repo.GetAdminSettings(), output);
    else
        Console.WriteLine($"Set admin setting '{name}' to {value.ToString().ToLowerInvariant()}.");
});

settingsResetCmd.SetHandler((ctx) =>
{
    using var repo = Repository.Open();
    var name = ctx.ParseResult.GetValueForOption(settingsResetNameOpt);
    var resetAll = ctx.ParseResult.GetValueForOption(settingsResetAllOpt);
    if (string.IsNullOrWhiteSpace(name) && !resetAll)
        throw new InvalidOperationException("settings reset requires --setting or --all.");

    repo.ResetAdminSetting(name, resetAll);
    var output = GetOutputFormat(ctx.ParseResult.GetValueForOption(outputOption));
    if (output != OutputFormat.Text)
        WriteJsonNode(repo.GetAdminSettings(), output);
    else if (resetAll)
        Console.WriteLine("Reset all admin settings.");
    else
        Console.WriteLine($"Reset admin setting '{name}'.");
});

// ── Features ──
var featuresCommand = new Command("features", "Show features");
featuresCommand.SetHandler(() =>
{
    Console.WriteLine("Feature                          Status");
    Console.WriteLine("-".PadRight(50, '-'));
    Console.WriteLine("Pure C# implementation           Enabled");
    Console.WriteLine("Preindexed source support        Enabled");
    Console.WriteLine("REST source support              Enabled");
    Console.WriteLine("Installed package discovery       Enabled");
    Console.WriteLine("Install/uninstall                Enabled");
});

// ── Validate ──
var validateCommand = new Command("validate", "Validate manifest");
var valManifestArg = new Argument<string>("manifest", "Manifest file");
validateCommand.AddArgument(valManifestArg);
validateCommand.SetHandler((ctx) =>
{
    var manifest = ctx.ParseResult.GetValueForArgument(valManifestArg);
    ManifestValidationReport report;
    try
    {
        report = ManifestValidator.Validate(manifest);
    }
    catch (Exception ex) when (ex is InvalidOperationException or IOException or UnauthorizedAccessException)
    {
        Console.Error.WriteLine($"error: {ex.Message}");
        ctx.ExitCode = 1;
        return;
    }

    ctx.ExitCode = ManifestValidator.Print(report, CliSession.IgnoreWarnings);
});

// ── Download ──
var downloadCommand = new Command("download", "Download installer");
downloadCommand.AddAlias("dl");
var dlArg = new Argument<string?>("query", () => null, "Package query");
var dlqOpt = QueryArg(); var dlidOpt = IdOpt(); var dlnOpt = NameOpt(); var dlmOpt = MonikerOpt(); var dlsOpt = SourceOpt(); var dleOpt = ExactOpt(); var dlvOpt = VersionOpt();
var dlDirOpt = new Option<string?>("--download-directory", "Download directory"); dlDirOpt.AddAlias("-d");
var dlManifestOpt = new Option<string?>("--manifest", "Local manifest file or directory"); dlManifestOpt.AddAlias("-m");
var dlLocaleOpt = new Option<string?>("--locale", "Installer locale");
var dlTypeOpt = new Option<string?>("--installer-type", "Installer type");
var dlArchOpt = new Option<string?>("--architecture", "Architecture"); dlArchOpt.AddAlias("-a");
var dlPlatformOpt = new Option<string?>("--platform", "Target platform");
var dlOsVersionOpt = new Option<string?>("--os-version", "Target OS version");
var dlScopeOpt = new Option<string?>("--scope", "Install scope");
var dlIgnoreSecurityHashOpt = new Option<bool>("--ignore-security-hash", "Ignore installer hash mismatches");
var dlGithubMirrorOpt = new Option<string?>("--github-mirror", "Mirror GitHub release downloads using this URL prefix");
var dlSkipDependenciesOpt = new Option<bool>("--skip-dependencies", "Skip package dependencies");
var dlAcceptPkgAgreementsOpt = new Option<bool>("--accept-package-agreements", "Accept package agreements");
downloadCommand.AddArgument(dlArg);
foreach (var o in new Option[] { dlqOpt, dlidOpt, dlnOpt, dlmOpt, dlsOpt, dleOpt, dlvOpt, dlDirOpt, dlManifestOpt, dlLocaleOpt, dlTypeOpt, dlArchOpt, dlPlatformOpt, dlOsVersionOpt, dlScopeOpt, dlIgnoreSecurityHashOpt, dlGithubMirrorOpt, dlSkipDependenciesOpt, dlAcceptPkgAgreementsOpt }) downloadCommand.AddOption(o);

downloadCommand.SetHandler((ctx) =>
{
    var query = new PackageQuery
    {
        Query = ctx.ParseResult.GetValueForArgument(dlArg) ?? ctx.ParseResult.GetValueForOption(dlqOpt),
        Id = ctx.ParseResult.GetValueForOption(dlidOpt),
        Name = ctx.ParseResult.GetValueForOption(dlnOpt),
        Moniker = ctx.ParseResult.GetValueForOption(dlmOpt),
        Source = ctx.ParseResult.GetValueForOption(dlsOpt),
        Exact = ctx.ParseResult.GetValueForOption(dleOpt),
        Version = ctx.ParseResult.GetValueForOption(dlvOpt),
        Locale = ctx.ParseResult.GetValueForOption(dlLocaleOpt),
        InstallerType = ctx.ParseResult.GetValueForOption(dlTypeOpt),
        InstallerArchitecture = ctx.ParseResult.GetValueForOption(dlArchOpt),
        Platform = ctx.ParseResult.GetValueForOption(dlPlatformOpt),
        OsVersion = ctx.ParseResult.GetValueForOption(dlOsVersionOpt),
        InstallScope = ctx.ParseResult.GetValueForOption(dlScopeOpt),
    };
    var dir = ctx.ParseResult.GetValueForOption(dlDirOpt)
        ?? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), "Downloads");
    // Download shows the package agreements prompt like install (WinGet DownloadCommand).
    using var repo = OpenRepositoryForPackageAction();
    var request = CreateInstallRequest(
        query,
        ctx.ParseResult.GetValueForOption(dlManifestOpt),
        InstallerMode.SilentWithProgress,
        null,
        null,
        null,
        null,
        ctx.ParseResult.GetValueForOption(dlSkipDependenciesOpt),
        false,
        ctx.ParseResult.GetValueForOption(dlAcceptPkgAgreementsOpt),
        false,
        null,
        false,
        ctx.ParseResult.GetValueForOption(dlIgnoreSecurityHashOpt),
        null,
        false,
        githubMirror: ctx.ParseResult.GetValueForOption(dlGithubMirrorOpt));
    var result = repo.DownloadInstaller(request, dir);
    Console.WriteLine($"Downloaded {result.Manifest.Name} v{result.Manifest.Version}");
    Console.WriteLine($"  Installer: {result.InstallerPath}");
    Console.WriteLine($"  Manifest: {result.ManifestPath}");
});

// ── Pin commands ──
var pinCommand = new Command("pin", "Manage pins");
var pinListCmd = new Command("list", "List pins");
var pinAddCmd = new Command("add", "Add pin");
var plArg = new Argument<string?>("query", () => null, "Package query");
var plqOpt = QueryArg(); var plIdOpt = IdOpt(); var plNameOpt = NameOpt(); var plMonikerOpt = MonikerOpt(); var plSourceOpt = SourceOpt(); var plExactOpt = ExactOpt();
var plTagOpt = new Option<string?>("--tag", "Filter by tag");
var plCmdOpt = new Option<string?>("--command", "Filter by command"); plCmdOpt.AddAlias("--cmd");
pinListCmd.AddArgument(plArg);
foreach (var o in new Option[] { plqOpt, plIdOpt, plNameOpt, plMonikerOpt, plSourceOpt, plExactOpt, plTagOpt, plCmdOpt }) pinListCmd.AddOption(o);

var paArg = new Argument<string?>("query", () => null, "Package query");
var paqOpt = QueryArg(); var paIdOpt = IdOpt(); var paNameOpt = NameOpt(); var paMonikerOpt = MonikerOpt(); var paSourceOpt = SourceOpt(); var paExactOpt = ExactOpt();
var paTagOpt = new Option<string?>("--tag", "Filter by tag");
var paCmdOpt = new Option<string?>("--command", "Filter by command"); paCmdOpt.AddAlias("--cmd");
var paVersionOpt = new Option<string?>("--version", "Pin version"); paVersionOpt.AddAlias("-v");
var paBlockingOpt = new Option<bool>("--blocking", "Blocking pin");
var paInstalledOpt = new Option<bool>("--installed", "Pin a specific installed version");
var paForceOpt = new Option<bool>("--force", "Replace an existing pin");
pinAddCmd.AddArgument(paArg);
foreach (var o in new Option[] { paqOpt, paIdOpt, paNameOpt, paMonikerOpt, paSourceOpt, paExactOpt, paTagOpt, paCmdOpt, paVersionOpt, paBlockingOpt, paInstalledOpt, paForceOpt }) pinAddCmd.AddOption(o);
// WinGet exclusive set PinType: a pin is either gating (--version) or blocking.
pinAddCmd.AddValidator(result =>
{
    if (result.GetValueForOption(paVersionOpt) is not null && result.GetValueForOption(paBlockingOpt))
        result.ErrorMessage = CliValidation.MultipleExclusiveArguments("version", "blocking");
});

var pinRemoveCmd = new Command("remove", "Remove pin");
var prArg = new Argument<string?>("query", () => null, "Package query");
var prqOpt = QueryArg(); var prIdOpt = IdOpt(); var prNameOpt = NameOpt(); var prMonikerOpt = MonikerOpt(); var prSourceOpt = SourceOpt(); var prExactOpt = ExactOpt();
var prTagOpt = new Option<string?>("--tag", "Filter by tag");
var prCmdOpt = new Option<string?>("--command", "Filter by command"); prCmdOpt.AddAlias("--cmd");
var prInstalledOpt = new Option<bool>("--installed", "Remove the pin for a specific installed version");
pinRemoveCmd.AddArgument(prArg);
foreach (var o in new Option[] { prqOpt, prIdOpt, prNameOpt, prMonikerOpt, prSourceOpt, prExactOpt, prTagOpt, prCmdOpt, prInstalledOpt }) pinRemoveCmd.AddOption(o);

var pinResetCmd = new Command("reset", "Reset pins");
var prForceOpt = new Option<bool>("--force", "Force reset");
var prResetSourceOpt = SourceOpt();
pinResetCmd.AddOption(prForceOpt);
pinResetCmd.AddOption(prResetSourceOpt);
pinCommand.AddCommand(pinListCmd); pinCommand.AddCommand(pinAddCmd); pinCommand.AddCommand(pinRemoveCmd); pinCommand.AddCommand(pinResetCmd);

pinListCmd.SetHandler((ctx) =>
{
    using var repo = Repository.Open();
    var query = CreatePinQuery(
        ctx.ParseResult.GetValueForArgument(plArg) ?? ctx.ParseResult.GetValueForOption(plqOpt),
        ctx.ParseResult.GetValueForOption(plIdOpt),
        ctx.ParseResult.GetValueForOption(plNameOpt),
        ctx.ParseResult.GetValueForOption(plMonikerOpt),
        ctx.ParseResult.GetValueForOption(plTagOpt),
        ctx.ParseResult.GetValueForOption(plCmdOpt),
        ctx.ParseResult.GetValueForOption(plSourceOpt),
        ctx.ParseResult.GetValueForOption(plExactOpt));
    var pins = FilterPins(repo, query);
    var output = GetOutputFormat(ctx.ParseResult.GetValueForOption(outputOption));
    if (output != OutputFormat.Text)
    {
        WriteStructuredOutput(PinListEntry.FromPins(pins), output, CliJsonContext.Default.ListPinListEntry);
        return;
    }
    if (pins.Count == 0) { Console.WriteLine("No pins found."); return; }
    Console.WriteLine($"{"Package Id",-40} {"Version",-20} {"Source",-15} Pin Type");
    Console.WriteLine(new string('-', 85));
    foreach (var p in pins) Console.WriteLine($"{p.PackageId,-40} {p.Version,-20} {p.SourceId,-15} {p.PinType}");
});

pinAddCmd.SetHandler((ctx) =>
{
    using var repo = Repository.Open();
    var query = CreatePinQuery(
        ctx.ParseResult.GetValueForArgument(paArg) ?? ctx.ParseResult.GetValueForOption(paqOpt),
        ctx.ParseResult.GetValueForOption(paIdOpt),
        ctx.ParseResult.GetValueForOption(paNameOpt),
        ctx.ParseResult.GetValueForOption(paMonikerOpt),
        ctx.ParseResult.GetValueForOption(paTagOpt),
        ctx.ParseResult.GetValueForOption(paCmdOpt),
        ctx.ParseResult.GetValueForOption(paSourceOpt),
        ctx.ParseResult.GetValueForOption(paExactOpt));
    EnsurePinQueryProvided(query, "pin add");

    var blocking = ctx.ParseResult.GetValueForOption(paBlockingOpt);
    var installed = ctx.ParseResult.GetValueForOption(paInstalledOpt);
    var force = ctx.ParseResult.GetValueForOption(paForceOpt);
    var requestedVersion = ctx.ParseResult.GetValueForOption(paVersionOpt);

    string packageId;
    string sourceId;
    string? resolvedVersion;
    if (installed)
    {
        var target = ResolveSingleInstalledPinTarget(repo, query);
        packageId = target.Id;
        sourceId = target.SourceName ?? query.Source ?? "";
        resolvedVersion = target.InstalledVersion;
    }
    else
    {
        var target = ResolveSingleAvailablePinTarget(repo, query);
        packageId = target.Id;
        sourceId = target.SourceName;
        resolvedVersion = PinPolicy.InstalledVersionForPin(repo, target.Id, target.SourceName);
    }

    if (repo.ListPins(sourceId).Any(pin => pin.PackageId.Equals(packageId, StringComparison.OrdinalIgnoreCase)) && !force)
        throw new InvalidOperationException("A pin for the selected package already exists. Rerun with --force to replace it.");

    var pinVersion = PinPolicy.PinVersionForAdd(requestedVersion, blocking, resolvedVersion);
    repo.AddPin(packageId, pinVersion, sourceId, PinPolicy.PinTypeForAdd(blocking, requestedVersion));
    Console.WriteLine($"Pin added for {packageId}");
});

pinRemoveCmd.SetHandler((ctx) =>
{
    using var repo = Repository.Open();
    var query = CreatePinQuery(
        ctx.ParseResult.GetValueForArgument(prArg) ?? ctx.ParseResult.GetValueForOption(prqOpt),
        ctx.ParseResult.GetValueForOption(prIdOpt),
        ctx.ParseResult.GetValueForOption(prNameOpt),
        ctx.ParseResult.GetValueForOption(prMonikerOpt),
        ctx.ParseResult.GetValueForOption(prTagOpt),
        ctx.ParseResult.GetValueForOption(prCmdOpt),
        ctx.ParseResult.GetValueForOption(prSourceOpt),
        ctx.ParseResult.GetValueForOption(prExactOpt));
    EnsurePinQueryProvided(query, "pin remove");

    PinRecord? pin;
    if (ctx.ParseResult.GetValueForOption(prInstalledOpt))
    {
        var target = ResolveSingleInstalledPinTarget(repo, query);
        // Same key as `pin add --installed`: an installed package with no correlated source is
        // pinned under the empty (source-less) source id.
        pin = repo.ListPins(target.SourceName ?? query.Source ?? "")
            .FirstOrDefault(candidate => candidate.PackageId.Equals(target.Id, StringComparison.OrdinalIgnoreCase));
    }
    else
    {
        var pins = FilterPins(repo, query);
        if (pins.Count == 0)
        {
            Console.WriteLine("No pin found matching the query.");
            return;
        }

        if (pins.Count > 1)
            throw new InvalidOperationException("Multiple pins matched the query; refine the query.");

        pin = pins[0];
    }

    if (pin is null)
    {
        Console.WriteLine("No pin found matching the query.");
        return;
    }

    Console.WriteLine(repo.RemovePin(pin.PackageId, pin.SourceId) ? $"Pin removed for {pin.PackageId}" : $"No pin found for {pin.PackageId}");
});

pinResetCmd.SetHandler((ctx) =>
{
    var force = ctx.ParseResult.GetValueForOption(prForceOpt);
    var source = ctx.ParseResult.GetValueForOption(prResetSourceOpt);
    if (!force) { Console.Error.WriteLine("error: Resetting all pins requires --force"); ctx.ExitCode = 1; return; }
    using var repo = Repository.Open();
    repo.ResetPins(source);
    Console.WriteLine(source is null ? "All pins have been reset." : $"All pins for source '{source}' have been reset.");
});

// ── Install ──
var installCommand = new Command("install", "Install a package");
installCommand.AddAlias("add");
var iArg = new Argument<string?>("query", () => null, "Package query");
var iqOpt = QueryArg(); var iidOpt = IdOpt(); var inameOpt = NameOpt(); var imonikerOpt = MonikerOpt(); var isrcOpt = SourceOpt();
var ieOpt = ExactOpt(); var ivOpt = VersionOpt();
var ichannelOpt = new Option<string?>("--channel", "Channel");
var ilocaleOpt = new Option<string?>("--locale", "Installer locale");
var itypeOpt = new Option<string?>("--installer-type", "Installer type");
var iarchOpt = new Option<string?>("--architecture", "Architecture"); iarchOpt.AddAlias("-a");
var iplatformOpt = new Option<string?>("--platform", "Target platform");
var iosVersionOpt = new Option<string?>("--os-version", "Target OS version");
var iscopeOpt = new Option<string?>("--scope", "Install scope");
var imanifestOpt = new Option<string?>("--manifest", "Local manifest file or directory"); imanifestOpt.AddAlias("-m");
var ilogOpt = new Option<string?>("--log", "Installer log path");
var icustomOpt = new Option<string?>("--custom", "Additional installer switches");
var ioverrideOpt = new Option<string?>("--override", "Override installer arguments");
var ilocationOpt = new Option<string?>("--location", "Install location"); ilocationOpt.AddAlias("-l");
var iignoreSecurityHashOpt = new Option<bool>("--ignore-security-hash", "Ignore installer hash mismatches");
var iGithubMirrorOpt = new Option<string?>("--github-mirror", "Mirror GitHub release downloads using this URL prefix");
var iskipDepsOpt = new Option<bool>("--skip-dependencies", "Skip package dependencies");
var idepsOnlyOpt = new Option<bool>("--dependencies-only", "Install dependencies only"); idepsOnlyOpt.AddAlias("--dependencies");
var idependencySourceOpt = new Option<string?>("--dependency-source", "Source to use when resolving dependencies");
var iacceptPkgAgreementsOpt = new Option<bool>("--accept-package-agreements", "Accept package agreements");
var inoUpgradeOpt = new Option<bool>("--no-upgrade", "Skip upgrade if the package is already installed");
var iforceOpt = new Option<bool>("--force", "Force install behavior");
var irenameOpt = new Option<string?>("--rename", "Rename the installer or target payload"); irenameOpt.AddAlias("-r");
var iuninstallPreviousOpt = new Option<bool>("--uninstall-previous", "Uninstall previous versions before installing");
var iSilentOpt = new Option<bool>("--silent", "Silent install"); iSilentOpt.AddAlias("-h");
var iInteractiveOpt = new Option<bool>("--interactive", "Interactive install"); iInteractiveOpt.AddAlias("-i");
installCommand.AddArgument(iArg);
foreach (var o in new Option[] { iqOpt, iidOpt, inameOpt, imonikerOpt, isrcOpt, ieOpt, ivOpt, ichannelOpt, ilocaleOpt, itypeOpt, iarchOpt, iplatformOpt, iosVersionOpt, iscopeOpt, imanifestOpt, ilogOpt, icustomOpt, ioverrideOpt, ilocationOpt, iignoreSecurityHashOpt, iGithubMirrorOpt, iskipDepsOpt, idepsOnlyOpt, idependencySourceOpt, iacceptPkgAgreementsOpt, inoUpgradeOpt, iforceOpt, irenameOpt, iuninstallPreviousOpt, iSilentOpt, iInteractiveOpt }) installCommand.AddOption(o);
// WinGet exclusive set DependenciesConflict.
installCommand.AddValidator(result =>
{
    if (result.GetValueForOption(iskipDepsOpt) && result.GetValueForOption(idepsOnlyOpt))
        result.ErrorMessage = CliValidation.MultipleExclusiveArguments("skip-dependencies", "dependencies-only");
});

installCommand.SetHandler((ctx) =>
{
    var query = new PackageQuery
    {
        Query = ctx.ParseResult.GetValueForArgument(iArg) ?? ctx.ParseResult.GetValueForOption(iqOpt),
        Id = ctx.ParseResult.GetValueForOption(iidOpt),
        Name = ctx.ParseResult.GetValueForOption(inameOpt),
        Moniker = ctx.ParseResult.GetValueForOption(imonikerOpt),
        Source = ctx.ParseResult.GetValueForOption(isrcOpt),
        Exact = ctx.ParseResult.GetValueForOption(ieOpt),
        Version = ctx.ParseResult.GetValueForOption(ivOpt),
        Channel = ctx.ParseResult.GetValueForOption(ichannelOpt),
        Locale = ctx.ParseResult.GetValueForOption(ilocaleOpt),
        InstallerType = ctx.ParseResult.GetValueForOption(itypeOpt),
        InstallerArchitecture = ctx.ParseResult.GetValueForOption(iarchOpt),
        Platform = ctx.ParseResult.GetValueForOption(iplatformOpt),
        OsVersion = ctx.ParseResult.GetValueForOption(iosVersionOpt),
        InstallScope = ctx.ParseResult.GetValueForOption(iscopeOpt),
    };
    var silent = ctx.ParseResult.GetValueForOption(iSilentOpt);
    var interactive = ctx.ParseResult.GetValueForOption(iInteractiveOpt);
    if (silent && interactive)
        throw new InvalidOperationException("--silent and --interactive cannot be used together.");
    using var repo = OpenRepositoryForPackageAction();
    var mode = interactive ? InstallerMode.Interactive : silent ? InstallerMode.Silent : InstallerMode.SilentWithProgress;
    var result = repo.Install(CreateInstallRequest(
        query,
        ctx.ParseResult.GetValueForOption(imanifestOpt),
        mode,
        ctx.ParseResult.GetValueForOption(ilogOpt),
        ctx.ParseResult.GetValueForOption(icustomOpt),
        ctx.ParseResult.GetValueForOption(ioverrideOpt),
        ctx.ParseResult.GetValueForOption(ilocationOpt),
        ctx.ParseResult.GetValueForOption(iskipDepsOpt),
        ctx.ParseResult.GetValueForOption(idepsOnlyOpt),
        ctx.ParseResult.GetValueForOption(iacceptPkgAgreementsOpt),
        ctx.ParseResult.GetValueForOption(iforceOpt),
        ctx.ParseResult.GetValueForOption(irenameOpt),
        ctx.ParseResult.GetValueForOption(iuninstallPreviousOpt),
        ctx.ParseResult.GetValueForOption(iignoreSecurityHashOpt),
        ctx.ParseResult.GetValueForOption(idependencySourceOpt),
        ctx.ParseResult.GetValueForOption(inoUpgradeOpt),
        githubMirror: ctx.ParseResult.GetValueForOption(iGithubMirrorOpt)));
    ctx.ExitCode = PrintPackageActionResult(result, "install", "installed");
});

// ── Uninstall ──
var uninstallCommand = new Command("uninstall", "Uninstall a package");
uninstallCommand.AddAlias("remove");
uninstallCommand.AddAlias("rm");
var uiArg = new Argument<string?>("query", () => null, "Package query");
var uiqOpt = QueryArg(); var uiidOpt = IdOpt(); var uinameOpt = NameOpt(); var uimonikerOpt = MonikerOpt(); var uisOpt = SourceOpt();
var uieOpt = ExactOpt(); var uivOpt = VersionOpt();
var uiscopeOpt = new Option<string?>("--scope", "Install scope");
var uimanifestOpt = new Option<string?>("--manifest", "Local manifest file or directory"); uimanifestOpt.AddAlias("-m");
var uiproductCodeOpt = new Option<string?>("--product-code", "Installed product code");
var uiallVersionsOpt = new Option<bool>("--all-versions", "Uninstall all matching versions"); uiallVersionsOpt.AddAlias("--all");
var uiInteractiveOpt = new Option<bool>("--interactive", "Interactive uninstall"); uiInteractiveOpt.AddAlias("-i");
var uiForceOpt = new Option<bool>("--force", "Force uninstall behavior");
var uiPurgeOpt = new Option<bool>("--purge", "Purge portable package contents");
var uiPreserveOpt = new Option<bool>("--preserve", "Preserve portable package contents");
var uiLogOpt = new Option<string?>("--log", "Uninstaller log path");
var uiSilentOpt = new Option<bool>("--silent", "Silent uninstall"); uiSilentOpt.AddAlias("-h");
uninstallCommand.AddArgument(uiArg);
foreach (var o in new Option[] { uiqOpt, uiidOpt, uinameOpt, uimonikerOpt, uisOpt, uieOpt, uivOpt, uiscopeOpt, uimanifestOpt, uiproductCodeOpt, uiallVersionsOpt, uiInteractiveOpt, uiForceOpt, uiPurgeOpt, uiPreserveOpt, uiLogOpt, uiSilentOpt }) uninstallCommand.AddOption(o);
// WinGet exclusive sets PurgePreserve and AllAndTargetVersion.
uninstallCommand.AddValidator(result =>
{
    if (result.GetValueForOption(uiPurgeOpt) && result.GetValueForOption(uiPreserveOpt))
        result.ErrorMessage = CliValidation.MultipleExclusiveArguments("purge", "preserve");
    else if (result.GetValueForOption(uiallVersionsOpt) && result.GetValueForOption(uivOpt) is not null)
        result.ErrorMessage = CliValidation.MultipleExclusiveArguments("all-versions", "version");
});

uninstallCommand.SetHandler((ctx) =>
{
    var query = new PackageQuery
    {
        Query = ctx.ParseResult.GetValueForArgument(uiArg) ?? ctx.ParseResult.GetValueForOption(uiqOpt),
        Id = ctx.ParseResult.GetValueForOption(uiidOpt),
        Name = ctx.ParseResult.GetValueForOption(uinameOpt),
        Moniker = ctx.ParseResult.GetValueForOption(uimonikerOpt),
        Source = ctx.ParseResult.GetValueForOption(uisOpt),
        Exact = ctx.ParseResult.GetValueForOption(uieOpt),
        Version = ctx.ParseResult.GetValueForOption(uivOpt),
        InstallScope = ctx.ParseResult.GetValueForOption(uiscopeOpt),
    };
    var silent = ctx.ParseResult.GetValueForOption(uiSilentOpt);
    var interactive = ctx.ParseResult.GetValueForOption(uiInteractiveOpt);
    if (silent && interactive)
        throw new InvalidOperationException("--silent and --interactive cannot be used together.");
    using var repo = Repository.Open();
    InstallResult result;
    try
    {
        result = repo.Uninstall(new UninstallRequest
        {
            Query = query,
            ManifestPath = ctx.ParseResult.GetValueForOption(uimanifestOpt),
            ProductCode = ctx.ParseResult.GetValueForOption(uiproductCodeOpt),
            Mode = interactive ? InstallerMode.Interactive : silent ? InstallerMode.Silent : InstallerMode.SilentWithProgress,
            AllVersions = ctx.ParseResult.GetValueForOption(uiallVersionsOpt),
            Force = ctx.ParseResult.GetValueForOption(uiForceOpt),
            Purge = ctx.ParseResult.GetValueForOption(uiPurgeOpt),
            Preserve = ctx.ParseResult.GetValueForOption(uiPreserveOpt),
            LogPath = ctx.ParseResult.GetValueForOption(uiLogOpt),
        });
    }
    catch (Exception ex) when (ex is InvalidOperationException or IOException or UnauthorizedAccessException)
    {
        Console.Error.WriteLine($"error: {ex.Message}");
        ctx.ExitCode = 1;
        return;
    }
    ctx.ExitCode = PrintPackageActionResult(result, "uninstall", "uninstalled");
});

// ── Repair ──
var repairCommand = new Command("repair", "Repair a package");
repairCommand.AddAlias("fix");
var rArg = new Argument<string?>("query", () => null, "Package query");
var rqOpt = QueryArg(); var ridOpt = IdOpt(); var rnameOpt = NameOpt(); var rmonikerOpt = MonikerOpt(); var rsrcOpt = SourceOpt();
var reOpt = ExactOpt(); var rvOpt = VersionOpt();
var rmanifestOpt = new Option<string?>("--manifest", "Local manifest file or directory"); rmanifestOpt.AddAlias("-m");
var rproductCodeOpt = new Option<string?>("--product-code", "Installed product code");
var rarchOpt = new Option<string?>("--architecture", "Architecture"); rarchOpt.AddAlias("-a");
var rscopeOpt = new Option<string?>("--scope", "Install scope");
var rlocaleOpt = new Option<string?>("--locale", "Installer locale");
var rlogOpt = new Option<string?>("--log", "Installer log path"); rlogOpt.AddAlias("-o");
var racceptPkgAgreementsOpt = new Option<bool>("--accept-package-agreements", "Accept package agreements");
var rignoreSecurityHashOpt = new Option<bool>("--ignore-security-hash", "Ignore installer hash mismatches");
var rforceOpt = new Option<bool>("--force", "Force repair behavior");
var rSilentOpt = new Option<bool>("--silent", "Silent install"); rSilentOpt.AddAlias("-h");
var rInteractiveOpt = new Option<bool>("--interactive", "Interactive install"); rInteractiveOpt.AddAlias("-i");
repairCommand.AddArgument(rArg);
foreach (var o in new Option[] { rqOpt, ridOpt, rnameOpt, rmonikerOpt, rsrcOpt, reOpt, rvOpt, rmanifestOpt, rproductCodeOpt, rarchOpt, rscopeOpt, rlocaleOpt, rlogOpt, racceptPkgAgreementsOpt, rignoreSecurityHashOpt, rforceOpt, rSilentOpt, rInteractiveOpt }) repairCommand.AddOption(o);

repairCommand.SetHandler((ctx) =>
{
    var silent = ctx.ParseResult.GetValueForOption(rSilentOpt);
    var interactive = ctx.ParseResult.GetValueForOption(rInteractiveOpt);
    if (silent && interactive)
        throw new InvalidOperationException("--silent and --interactive cannot be used together.");

    using var repo = OpenRepositoryForPackageAction();
    var mode = interactive ? InstallerMode.Interactive : silent ? InstallerMode.Silent : InstallerMode.SilentWithProgress;
    var result = repo.Repair(CreateRepairRequest(
        new PackageQuery
        {
            Query = ctx.ParseResult.GetValueForArgument(rArg) ?? ctx.ParseResult.GetValueForOption(rqOpt),
            Id = ctx.ParseResult.GetValueForOption(ridOpt),
            Name = ctx.ParseResult.GetValueForOption(rnameOpt),
            Moniker = ctx.ParseResult.GetValueForOption(rmonikerOpt),
            Source = ctx.ParseResult.GetValueForOption(rsrcOpt),
            Exact = ctx.ParseResult.GetValueForOption(reOpt),
            Version = ctx.ParseResult.GetValueForOption(rvOpt),
            Locale = ctx.ParseResult.GetValueForOption(rlocaleOpt),
            InstallerArchitecture = ctx.ParseResult.GetValueForOption(rarchOpt),
            InstallScope = ctx.ParseResult.GetValueForOption(rscopeOpt),
        },
        ctx.ParseResult.GetValueForOption(rmanifestOpt),
        ctx.ParseResult.GetValueForOption(rproductCodeOpt),
        mode,
        ctx.ParseResult.GetValueForOption(rlogOpt),
        ctx.ParseResult.GetValueForOption(racceptPkgAgreementsOpt),
        ctx.ParseResult.GetValueForOption(rforceOpt),
        ctx.ParseResult.GetValueForOption(rignoreSecurityHashOpt)));
    ctx.ExitCode = PrintPackageActionResult(result, "repair", "repaired");
});

// ── Import ──
var importCommand = new Command("import", "Import packages");
// WinGet's import file argument is positional but may also be named (--import-file/-i).
var imFileArg = new Argument<string?>("import-file", () => null, "Import file");
var imFileOpt = new Option<string?>("--import-file", "Import file"); imFileOpt.AddAlias("-i");
var imDryRunOpt = new Option<bool>("--dry-run", "Dry run only");
var imIgnoreUnavailableOpt = new Option<bool>("--ignore-unavailable", "Ignore unavailable packages");
var imIgnoreVersionsOpt = new Option<bool>("--ignore-versions", "Ignore package versions in the import file");
var imNoUpgradeOpt = new Option<bool>("--no-upgrade", "Skip packages that are already installed");
var imAcceptPkgAgreementsOpt = new Option<bool>("--accept-package-agreements", "Accept package agreements");
importCommand.AddArgument(imFileArg);
importCommand.AddValidator(result =>
    result.ErrorMessage = FileArgumentError(result.GetValueForArgument(imFileArg), result.GetValueForOption(imFileOpt), "import-file"));
importCommand.AddOption(imFileOpt); importCommand.AddOption(imDryRunOpt); importCommand.AddOption(imIgnoreUnavailableOpt); importCommand.AddOption(imIgnoreVersionsOpt); importCommand.AddOption(imNoUpgradeOpt); importCommand.AddOption(imAcceptPkgAgreementsOpt);

importCommand.SetHandler((ctx) =>
{
    var file = ctx.ParseResult.GetValueForArgument(imFileArg) ?? ctx.ParseResult.GetValueForOption(imFileOpt)
        ?? throw new InvalidOperationException("import requires --import-file.");
    var dryRun = ctx.ParseResult.GetValueForOption(imDryRunOpt);
    var ignoreUnavailable = ctx.ParseResult.GetValueForOption(imIgnoreUnavailableOpt);
    var ignoreVersions = ctx.ParseResult.GetValueForOption(imIgnoreVersionsOpt);
    var noUpgrade = ctx.ParseResult.GetValueForOption(imNoUpgradeOpt);
    var acceptPackageAgreements = ctx.ParseResult.GetValueForOption(imAcceptPkgAgreementsOpt);

    if (!File.Exists(file)) { Console.Error.WriteLine($"error: File not found: {file}"); ctx.ExitCode = 1; return; }
    List<ImportPackage> importPackages;
    try
    {
        importPackages = ImportCommandHandler.ParseImportFile(File.ReadAllText(file), ignoreVersions);
    }
    catch (InvalidDataException ex)
    {
        Console.Error.WriteLine($"error: {ex.Message}");
        ctx.ExitCode = 1;
        return;
    }

    using var repo = OpenRepositoryForPackageAction();
    ctx.ExitCode = ImportCommandHandler.Run(
        importPackages,
        dryRun,
        ignoreUnavailable,
        noUpgrade,
        pkg => IsInstalledPackagePresent(repo, pkg.Id, pkg.SourceName),
        pkg => repo.Install(ImportInstallRequestFactory.Create(
            new PackageQuery
            {
                Id = pkg.Id,
                Source = pkg.SourceName,
                Exact = true,
                Version = pkg.Version,
            },
            pkg.Entry,
            acceptPackageAgreements,
            noUpgrade)),
        pkg => repo.Search(new PackageQuery
        {
            Id = pkg.Id,
            Source = pkg.SourceName,
            Exact = true,
            Version = pkg.Version,
        }).Matches.Count > 0);
});

// ── Add all commands to root ──
rootCommand.AddCommand(searchCommand);
rootCommand.AddCommand(showCommand);
rootCommand.AddCommand(listCommand);
rootCommand.AddCommand(upgradeCommand);
rootCommand.AddCommand(sourceCommand);
rootCommand.AddCommand(cacheCommand);
rootCommand.AddCommand(hashCommand);
rootCommand.AddCommand(exportCommand);
rootCommand.AddCommand(errorCommand);
rootCommand.AddCommand(settingsCommand);
rootCommand.AddCommand(featuresCommand);
rootCommand.AddCommand(validateCommand);
rootCommand.AddCommand(downloadCommand);
rootCommand.AddCommand(pinCommand);
rootCommand.AddCommand(installCommand);
rootCommand.AddCommand(uninstallCommand);
rootCommand.AddCommand(repairCommand);
rootCommand.AddCommand(importCommand);
rootCommand.AddCommand(PublisherCommands.Create(outputOption));

rootCommand.SetHandler((ctx) =>
{
    if (ctx.ParseResult.GetValueForOption(infoOption))
    {
        PrintInfo();
        return;
    }
});

// A bare RootCommand.Parse(...).Invoke() has no middleware: parse errors (unknown arguments, failed
// validators, missing required options) were ignored and the handler ran anyway, and --help did nothing.
// Report them with exit code 1 and serve help, like WinGet and the Rust CLI. -h stays --silent's alias.
// Disable System.CommandLine's built-in @response-file replacer so ResponseFileExpander owns @file.rsp
// expansion (for `repository` commands only) and @@ escapes / non-repository @ tokens stay literal.
string[] effectiveArgs;
try
{
    effectiveArgs = ResponseFileExpander.ExpandIfRepositoryCommand(args);
}
catch (Exception ex) when (ex is Pinget.Publisher.PublisherException or IOException or UnauthorizedAccessException)
{
    Console.Error.WriteLine($"error: {ex.Message}");
    return 1;
}

var parser = new CommandLineBuilder(rootCommand)
    .UseHelp("--help", "-?", "/?")
    .UseParseErrorReporting()
    .UseTokenReplacer((string _, out IReadOnlyList<string>? replacement, out string? error) =>
    {
        replacement = null;
        error = null;
        return false;
    })
    .Build();
var parseResult = parser.Parse(effectiveArgs);
commonOptions.Apply(parseResult);
return parseResult.Invoke();

// ═══════════════ Output helpers ═══════════════

static void PrintInfo()
{
    PrintVersion();
    Console.WriteLine("Pure C# subset of Pinget (portable winget)");
    Console.WriteLine($"Runtime: {System.Runtime.InteropServices.RuntimeInformation.FrameworkDescription}");
    Console.WriteLine($"OS: {System.Runtime.InteropServices.RuntimeInformation.OSDescription}");
}

static void PrintVersion() => Console.WriteLine($"pinget v{Version}");

static OutputFormat GetOutputFormat(string? value) =>
    value?.ToLowerInvariant() switch
    {
        "json" => OutputFormat.Json,
        "yaml" => OutputFormat.Yaml,
        _ => OutputFormat.Text,
    };

void WriteStructuredOutput<T>(T value, OutputFormat output, JsonTypeInfo<T> typeInfo)
{
    switch (output)
    {
        case OutputFormat.Json:
            Console.WriteLine(StructuredOutputSerializer.SerializeJson(value, typeInfo));
            break;
        case OutputFormat.Yaml:
            Console.Write(StructuredOutputSerializer.SerializeYaml(value, typeInfo));
            break;
        default:
            throw new InvalidOperationException("Text output should be handled separately.");
    }
}

void WriteDynamicStructuredOutput(object value, OutputFormat output)
{
    switch (output)
    {
        case OutputFormat.Json:
            Console.WriteLine(StructuredOutputSerializer.SerializeJson(StructuredOutputSerializer.DynamicToJsonNode(value)));
            break;
        case OutputFormat.Yaml:
            Console.Write(StructuredOutputSerializer.SerializeYaml(value));
            break;
        default:
            throw new InvalidOperationException("Text output should be handled separately.");
    }
}

void WriteManifestStructuredOutput(SerializableShowManifest value, OutputFormat output)
{
    WriteStructuredOutput(value, output, PingetJsonContext.Default.SerializableShowManifest);
}

static void PrintSearch(SearchResponse result)
{
    PrintWarnings(result.Warnings);
    if (result.Matches.Count == 0) { Console.WriteLine("No package matched the supplied query."); return; }

    bool showMatch = result.Matches.Any(m => m.MatchCriteria is not null);
    if (showMatch)
    {
        Console.WriteLine("{0,-32} {1,-40} {2,-18} {3,-24} Source", "Name", "Id", "Version", "Match");
        foreach (var m in result.Matches)
        {
            Console.WriteLine(
                "{0,-32} {1,-40} {2,-18} {3,-24} {4}",
                Trunc(m.Name, 32),
                Trunc(m.Id, 40),
                m.Version ?? "Unknown",
                Trunc(m.MatchCriteria ?? "", 24),
                m.SourceName);
        }
    }
    else
    {
        Console.WriteLine("{0,-36} {1,-42} {2,-18} Source", "Name", "Id", "Version");
        foreach (var m in result.Matches)
        {
            Console.WriteLine(
                "{0,-36} {1,-42} {2,-18} {3}",
                Trunc(m.Name, 36),
                Trunc(m.Id, 42),
                m.Version ?? "Unknown",
                m.SourceName);
        }
    }

    if (result.Truncated) Console.WriteLine($"<additional entries truncated due to result limit>");
}

static void PrintVersions(VersionsResult result)
{
    PrintWarnings(result.Warnings);
    Console.WriteLine($"Found {result.Package.Name} [{result.Package.Id}]");
    Console.WriteLine("Version");
    Console.WriteLine(new string('-', 40));
    foreach (var v in result.Versions)
    {
        Console.Write(v.Version);
        if (!string.IsNullOrEmpty(v.Channel)) Console.Write($" [{v.Channel}]");
        Console.WriteLine();
    }
}

static void PrintShow(ShowResult result)
{
    PrintWarnings(result.Warnings);
    Console.WriteLine($"Found {result.Package.Name} [{result.Package.Id}]");
    var m = result.Manifest;
    Console.WriteLine($"Version: {m.Version}");
    PrintOpt("Channel", m.Channel);
    PrintOpt("Publisher", m.Publisher);
    PrintOpt("Publisher Url", m.PublisherUrl);
    PrintOpt("Publisher Support Url", m.PublisherSupportUrl);
    PrintOpt("Author", m.Author);
    PrintOpt("Moniker", m.Moniker);
    if (m.Description is not null)
    {
        Console.WriteLine("Description:");
        foreach (var line in m.Description.Split('\n'))
            Console.WriteLine($"  {line.TrimEnd()}");
    }
    PrintOpt("Homepage", m.PackageUrl);
    PrintOpt("License", m.License);
    PrintOpt("License Url", m.LicenseUrl);
    PrintOpt("Privacy Url", m.PrivacyUrl);
    PrintOpt("Copyright", m.Copyright);
    PrintOpt("Copyright Url", m.CopyrightUrl);
    if (!string.IsNullOrEmpty(m.ReleaseNotes))
    {
        Console.WriteLine("Release Notes:");
        foreach (var line in m.ReleaseNotes.Split('\n'))
            Console.WriteLine($"  {line.TrimEnd('\r')}");
    }
    PrintOpt("Release Notes Url", m.ReleaseNotesUrl);
    if (m.Documentation.Count > 0)
    {
        Console.WriteLine("Documentation:");
        foreach (var doc in m.Documentation)
            Console.WriteLine(ShowFormatting.DocumentationLine(doc));
    }

    if (result.Manifest.PackageDependencies.Count > 0)
    {
        Console.Write("Dependencies:");
        Console.WriteLine($" {string.Join(", ", result.Manifest.PackageDependencies)}");
    }

    if (m.Tags.Count > 0) { Console.WriteLine("Tags:"); foreach (var t in m.Tags) Console.WriteLine($"  {t}"); }
    PrintAgreements(m.Agreements);

    if (result.SelectedInstaller is Installer inst)
    {
        Console.WriteLine("Installer:");
        PrintOpt("  Type", inst.InstallerType);
        PrintOpt("  Architecture", inst.Architecture);
        PrintOpt("  Locale", inst.Locale);
        PrintOpt("  Scope", inst.Scope);
        if (inst.Platforms.Count > 0)
            Console.WriteLine($"  Platform: {string.Join(", ", inst.Platforms)}");
        PrintOpt("  MinimumOSVersion", inst.MinimumOsVersion);
        PrintOpt("  Url", inst.Url);
        PrintOpt("  Sha256", inst.Sha256);
        PrintOpt("  ProductCode", inst.ProductCode);
        PrintOpt("  Store Product Id", inst.MSStoreProductIdentifier);
        PrintOpt("  PackageFamilyName", inst.PackageFamilyName);
        PrintOpt("  UpgradeCode", inst.UpgradeCode);
        PrintOpt("  ReleaseDate", inst.ReleaseDate);
        if (inst.Commands.Count > 0)
            Console.WriteLine($"  Commands: {string.Join(", ", inst.Commands)}");
        foreach (var line in ShowFormatting.InstallerDependencyLines(inst))
            Console.WriteLine(line);
    }
    else if (m.Installers.Count > 0)
    {
        Console.WriteLine("Installer:");
        Console.WriteLine("  No applicable installer found; see logs for more details.");
    }
}

static Repository OpenRepositoryForPackageAction() =>
    Repository.Open(CliSession.AgreementsPromptAllowed(CliSession.DisableInteractivity, Console.IsInputRedirected, Console.IsErrorRedirected)
        ? new RepositoryOptions { PackageAgreementsPrompt = PromptPackageAgreements }
        : null);

static bool PromptPackageAgreements(Manifest m)
{
    Console.WriteLine($"Agreements for {m.Name} [{m.Id}] Version {m.Version}");
    Console.WriteLine($"Version: {m.Version}");
    PrintOpt("Publisher", m.Publisher);
    PrintOpt("Publisher Url", m.PublisherUrl);
    PrintOpt("Publisher Support Url", m.PublisherSupportUrl);
    PrintOpt("Author", m.Author);
    PrintOpt("Homepage", m.PackageUrl);
    PrintOpt("License", m.License);
    PrintOpt("License Url", m.LicenseUrl);
    PrintOpt("Privacy Url", m.PrivacyUrl);
    PrintOpt("Copyright", m.Copyright);
    PrintOpt("Copyright Url", m.CopyrightUrl);
    PrintAgreements(m.Agreements);
    Console.WriteLine();
    Console.WriteLine("Do you agree to all the application agreements terms?");
    Console.Write("[Y] Yes  [N] No: ");
    var answer = Console.ReadLine()?.Trim();
    return string.Equals(answer, "y", StringComparison.OrdinalIgnoreCase) ||
           string.Equals(answer, "yes", StringComparison.OrdinalIgnoreCase);
}

static void PrintAgreements(IReadOnlyList<PackageAgreement> agreements)
{
    if (agreements.Count == 0)
        return;

    Console.WriteLine("Agreements:");
    foreach (var agreement in agreements)
    {
        var label = string.IsNullOrEmpty(agreement.Label) ? null : agreement.Label;
        var text = string.IsNullOrEmpty(agreement.Text) ? null : agreement.Text;
        var url = string.IsNullOrEmpty(agreement.Url) ? null : agreement.Url;
        if (label is not null && text is not null && url is not null)
        {
            Console.WriteLine($"  {label}: {text}");
            Console.WriteLine($"  {label} Url: {url}");
        }
        else if (label is not null && text is not null)
        {
            Console.WriteLine($"  {label}: {text}");
        }
        else if (label is not null && url is not null)
        {
            Console.WriteLine($"  {label}: {url}");
        }
        else if (text is not null && url is not null)
        {
            Console.WriteLine($"  {text}");
            Console.WriteLine($"  {url}");
        }
        else if (text is not null)
        {
            Console.WriteLine($"  {text}");
        }
        else if (url is not null)
        {
            Console.WriteLine($"  {url}");
        }
        else if (label is not null)
        {
            Console.WriteLine($"  {label}");
        }
    }
}

static void PrintListResult(ListResponse result, bool details, bool upgrade)
{
    PrintWarnings(result.Warnings);
    if (result.Matches.Count == 0) { Console.WriteLine("No installed package found matching input criteria."); return; }

    if (details)
    {
        int total = result.Matches.Count;
        for (int idx = 0; idx < total; idx++)
        {
            var m = result.Matches[idx];
            if (total > 1)
                Console.WriteLine($"({idx + 1}/{total}) {m.Name} [{m.Id}]");
            else
                Console.WriteLine($"{m.Name} [{m.Id}]");
            PrintOpt("Version", m.InstalledVersion);
            PrintOpt("Publisher", m.Publisher);
            if (m.LocalId != m.Id) PrintOpt("Local Identifier", m.LocalId);
            PrintOpt("Source", m.SourceName);
            PrintOpt("Available", m.AvailableVersion);
        }
    }
    else
    {
        bool showAvailable = result.Matches.Any(m => !string.IsNullOrEmpty(m.AvailableVersion));
        string[] headers = showAvailable
            ? ["Name", "Id", "Version", "Available", "Source"]
            : ["Name", "Id", "Version", "Source"];
        var rows = result.Matches.Select(m => showAvailable
            ? new[] { m.Name, m.Id, m.InstalledVersion, m.AvailableVersion ?? "", m.SourceName ?? "" }
            : new[] { m.Name, m.Id, m.InstalledVersion, m.SourceName ?? "" }).ToList();
        PrintTable(headers, rows);
    }

    if (result.Truncated) Console.WriteLine($"<additional entries truncated due to result limit>");
    if (upgrade) Console.WriteLine($"{result.Matches.Count} upgrades available.");
}

static void PrintSources(List<SourceRecord> sources)
{
    Console.WriteLine($"{"Name",-12} {"Trust",-8} {"Explicit",-8} Argument");
    foreach (var s in sources)
        Console.WriteLine($"{s.Name,-12} {s.TrustLevel,-8} {s.Explicit.ToString().ToLowerInvariant(),-8} {s.Arg}");
}

/// Prints the outcome and returns the process exit code: 0 on success or no-op, otherwise the
/// installer's exit code (or 1 if it reported 0 despite failing), matching the Rust CLI.
static int PrintPackageActionResult(InstallResult result, string action, string actionPastTense)
{
    PrintWarnings(result.Warnings);
    var target = string.IsNullOrWhiteSpace(result.Version)
        ? result.PackageId
        : $"{result.PackageId} v{result.Version}";
    if (result.NoOp)
    {
        Console.WriteLine($"No changes were made for {target}.");
        return 0;
    }

    if (result.Success)
    {
        Console.WriteLine($"Successfully {actionPastTense} {target}");
        return 0;
    }

    Console.Error.WriteLine($"Failed to {action} {target} (exit code: {result.ExitCode})");
    return result.ExitCode != 0 ? result.ExitCode : 1;
}

static int PrintErrorLookup(string input)
{
    if (!ErrorCodes.TryParse(input, out var code))
    {
        Console.Error.WriteLine($"error: Could not parse '{input}' as an error code");
        return 1;
    }

    var lookup = ErrorCodes.Lookup(code);
    if (lookup is not null)
    {
        // APPINSTALLER codes (0x8A15xxxx): show symbol on same line
        if ((code & 0xFFFF0000u) == 0x8A150000u)
            Console.WriteLine($"0x{code:x8} : {lookup.Value.Symbol}");
        else
            Console.WriteLine($"0x{code:x8}");
        Console.WriteLine(lookup.Value.Description);
    }
    else
    {
        Console.WriteLine($"0x{code:x8}");
        Console.WriteLine("Unknown error code");
    }

    return 0;
}

static void PrintWarnings(List<string> warnings) { foreach (var w in warnings) CliSession.WriteWarning(w); }
static void PrintOpt(string label, string? value) { if (!string.IsNullOrEmpty(value)) Console.WriteLine($"{label}: {value}"); }
static string Trunc(string s, int max) => TableRenderer.Truncate(s, max);

// A WinGet positional argument may also be given by name (--name), but exactly one way.
static string? FileArgumentError(string? positional, string? named, string name) =>
    positional is null && named is null ? $"Required argument missing: {name}"
    : positional is not null && named is not null ? $"The {name} was provided both as an argument and with --{name}."
    : null;

static string ResolveSourceAddValue(string? positionalValue, string? optionValue, string label)
{
    if (!string.IsNullOrWhiteSpace(positionalValue) &&
        !string.IsNullOrWhiteSpace(optionValue) &&
        !string.Equals(positionalValue, optionValue, StringComparison.Ordinal))
    {
        throw new InvalidOperationException($"Conflicting source {label} values were provided.");
    }

    if (!string.IsNullOrWhiteSpace(optionValue))
        return optionValue;

    if (!string.IsNullOrWhiteSpace(positionalValue))
        return positionalValue;

    throw new InvalidOperationException($"source add requires a {label}.");
}

static SourceKind ParseSourceKind(string? value) => SourceTypes.Parse(value);

static string FormatSourceType(SourceKind kind) => kind switch
{
    SourceKind.Rest => "Microsoft.Rest",
    SourceKind.PreIndexed => "Microsoft.PreIndexed.Package",
    SourceKind.HomebrewPreIndexed => "Pinget.PreIndexed.Homebrew",
    _ => kind.ToString(),
};

static bool ParseBooleanSettingValue(string value) =>
    value.Trim().ToLowerInvariant() switch
    {
        "true" or "1" or "on" or "yes" or "enabled" => true,
        "false" or "0" or "off" or "no" or "disabled" => false,
        _ => throw new InvalidOperationException($"Unsupported admin setting value: {value}")
    };

static PackageQuery CreatePinQuery(
    string? query,
    string? id,
    string? name,
    string? moniker,
    string? tag,
    string? command,
    string? source,
    bool exact) =>
    new()
    {
        Query = query,
        Id = id,
        Name = name,
        Moniker = moniker,
        Tag = tag,
        Command = command,
        Source = source,
        Exact = exact,
        Count = 200,
    };

static void EnsurePinQueryProvided(PackageQuery query, string commandName)
{
    if (string.IsNullOrWhiteSpace(query.Query) &&
        string.IsNullOrWhiteSpace(query.Id) &&
        string.IsNullOrWhiteSpace(query.Name) &&
        string.IsNullOrWhiteSpace(query.Moniker) &&
        string.IsNullOrWhiteSpace(query.Tag) &&
        string.IsNullOrWhiteSpace(query.Command))
    {
        throw new InvalidOperationException($"{commandName} requires a query or explicit filter.");
    }
}

static SearchMatch ResolveSingleAvailablePinTarget(Repository repo, PackageQuery query)
{
    var result = repo.Search(query);
    if (result.Matches.Count == 0)
        throw new InvalidOperationException("No package matched the query.");
    if (result.Matches.Count > 1)
        throw new InvalidOperationException("Multiple packages matched the query; refine the query.");
    return result.Matches[0];
}

static ListMatch ResolveSingleInstalledPinTarget(Repository repo, PackageQuery query)
{
    var result = repo.List(new ListQuery
    {
        Query = query.Query,
        Id = query.Id,
        Name = query.Name,
        Moniker = query.Moniker,
        Tag = query.Tag,
        Command = query.Command,
        Source = query.Source,
        Exact = query.Exact,
        Count = 200,
    });
    if (result.Matches.Count == 0)
        throw new InvalidOperationException("No installed package matched the query.");
    if (result.Matches.Count > 1)
        throw new InvalidOperationException("Multiple installed packages matched the query; refine the query.");
    return result.Matches[0];
}

static List<PinRecord> FilterPins(Repository repo, PackageQuery query)
{
    IEnumerable<PinRecord> pins = repo.ListPins(query.Source);
    if (!string.IsNullOrWhiteSpace(query.Id))
        pins = pins.Where(pin => MatchesText(pin.PackageId, query.Id, query.Exact));

    var needsCatalogResolution =
        !string.IsNullOrWhiteSpace(query.Query) ||
        !string.IsNullOrWhiteSpace(query.Name) ||
        !string.IsNullOrWhiteSpace(query.Moniker) ||
        !string.IsNullOrWhiteSpace(query.Tag) ||
        !string.IsNullOrWhiteSpace(query.Command);
    if (!needsCatalogResolution)
        return pins.ToList();

    var searchResult = repo.Search(query);
    var keys = searchResult.Matches
        .Select(match => $"{match.Id}|{match.SourceName ?? ""}")
        .ToHashSet(StringComparer.OrdinalIgnoreCase);
    var ids = searchResult.Matches
        .Select(match => match.Id)
        .ToHashSet(StringComparer.OrdinalIgnoreCase);

    return pins
        .Where(pin => keys.Contains($"{pin.PackageId}|{pin.SourceId}") ||
            (string.IsNullOrWhiteSpace(pin.SourceId) && ids.Contains(pin.PackageId)))
        .ToList();
}

static bool MatchesText(string value, string query, bool exact) =>
    exact
        ? value.Equals(query, StringComparison.OrdinalIgnoreCase)
        : value.Contains(query, StringComparison.OrdinalIgnoreCase);

static PinRecord? FindMatchingPin(ListMatch match, IReadOnlyList<PinRecord> pins)
{
    PinRecord? sourceSpecific = null;
    PinRecord? sourceAgnostic = null;
    foreach (var pin in pins)
    {
        if (!pin.PackageId.Equals(match.Id, StringComparison.OrdinalIgnoreCase) &&
            !pin.PackageId.Equals(match.LocalId, StringComparison.OrdinalIgnoreCase))
        {
            continue;
        }

        if (!string.IsNullOrWhiteSpace(pin.SourceId))
        {
            if (!string.IsNullOrWhiteSpace(match.SourceName) &&
                pin.SourceId.Equals(match.SourceName, StringComparison.OrdinalIgnoreCase))
            {
                sourceSpecific = pin;
                break;
            }
        }
        else if (sourceAgnostic is null)
        {
            sourceAgnostic = pin;
        }
    }

    return sourceSpecific ?? sourceAgnostic;
}

static InstallRequest CreateInstallRequest(
    PackageQuery query,
    string? manifestPath,
    InstallerMode mode,
    string? logPath,
    string? custom,
    string? overrideArgs,
    string? installLocation,
    bool skipDependencies,
    bool dependenciesOnly,
    bool acceptPackageAgreements,
    bool force,
    string? rename,
    bool uninstallPrevious,
    bool ignoreSecurityHash,
    string? dependencySource,
    bool noUpgrade,
    string? githubMirror = null) =>
    new()
    {
        Query = query,
        ManifestPath = manifestPath,
        Mode = mode,
        LogPath = logPath,
        Custom = custom,
        Override = overrideArgs,
        InstallLocation = installLocation,
        SkipDependencies = skipDependencies,
        DependenciesOnly = dependenciesOnly,
        AcceptPackageAgreements = acceptPackageAgreements,
        Force = force,
        Rename = rename,
        UninstallPrevious = uninstallPrevious,
        IgnoreSecurityHash = ignoreSecurityHash,
        GithubMirror = githubMirror,
        DependencySource = dependencySource,
        NoUpgrade = noUpgrade,
    };

static RepairRequest CreateRepairRequest(
    PackageQuery query,
    string? manifestPath,
    string? productCode,
    InstallerMode mode,
    string? logPath,
    bool acceptPackageAgreements,
    bool force,
    bool ignoreSecurityHash) =>
    new()
    {
        Query = query,
        ManifestPath = manifestPath,
        ProductCode = productCode,
        Mode = mode,
        LogPath = logPath,
        AcceptPackageAgreements = acceptPackageAgreements,
        Force = force,
        IgnoreSecurityHash = ignoreSecurityHash,
    };

static bool IsInstalledPackagePresent(Repository repo, string packageId, string? sourceName) =>
    repo.List(new ListQuery
    {
        Id = packageId,
        Source = sourceName,
        Exact = true,
        Count = 1,
    }).Matches.Count > 0;

void WriteJsonNode(JsonNode value, OutputFormat output)
{
    switch (output)
    {
        case OutputFormat.Yaml:
            Console.Write(StructuredOutputSerializer.SerializeYaml(value));
            break;
        default:
            Console.WriteLine(value.ToJsonString(new JsonSerializerOptions { WriteIndented = true }));
            break;
    }
}

static void PrintTable(string[] headers, List<string[]> rows)
{
    foreach (var line in TableRenderer.Render(headers, rows, TableRenderer.ConsoleWidth()))
        Console.WriteLine(line);
}

enum OutputFormat
{
    Text,
    Json,
    Yaml,
}
