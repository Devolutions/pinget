using System.Management.Automation;
using Devolutions.Pinget.PowerShell.Cmdlets.Common;
using Devolutions.Pinget.PowerShell.Engine;
using Devolutions.Pinget.PowerShell.Engine.PSObjects;

namespace Devolutions.Pinget.PowerShell.Cmdlets.Cmdlets;

[Cmdlet(VerbsLifecycle.Uninstall, Constants.PingetNouns.Package, DefaultParameterSetName = Constants.FoundSet, SupportsShouldProcess = true)]
[OutputType(typeof(PSUninstallResult))]
public sealed class UninstallPackageCmdlet : PackageCmdlet
{
    private string? _log;

    [Parameter(ValueFromPipelineByPropertyName = true)]
    public PSPackageUninstallMode Mode { get; set; } = PSPackageUninstallMode.Default;

    [Parameter(ValueFromPipelineByPropertyName = true)]
    public SwitchParameter Force { get; set; }

    [Parameter(ValueFromPipelineByPropertyName = true)]
    public string? Log
    {
        get => _log;
        set => _log = ResolvePowerShellPath(value);
    }

    protected override void ProcessRecord()
    {
        var target = PSCatalogPackage?.Id ?? Id ?? Name ?? string.Join(" ", Query ?? []);
        if (!ShouldProcess(target, "Uninstall package"))
            return;

        using var client = PingetClient.Open();
        var result = client.UninstallPackage(PSCatalogPackage, Version, Id, Name, Moniker, Source, Query, Force, Log, Mode, MatchOption);
        foreach (var warning in result.Warnings)
            WriteWarning(warning);
        WriteObject(result.Value);
    }
}
