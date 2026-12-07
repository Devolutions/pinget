using System.Collections;
using System.Management.Automation;
using Devolutions.Pinget.PowerShell.Engine.PSObjects;

namespace Devolutions.Pinget.PowerShell.Cmdlets.Common;

public abstract class InstallCmdlet : InstallerSelectionCmdlet
{
    private string? _location;
    private string? _log;

    [Parameter(ValueFromPipelineByPropertyName = true)]
    public PSPackageInstallMode Mode { get; set; } = PSPackageInstallMode.Default;

    [Parameter(ValueFromPipelineByPropertyName = true)]
    public string? Override { get; set; }

    [Parameter(ValueFromPipelineByPropertyName = true)]
    public string? Custom { get; set; }

    [Parameter(ValueFromPipelineByPropertyName = true)]
    public string? Location
    {
        get => _location;
        set => _location = ResolvePowerShellPath(value);
    }

    [Parameter(ValueFromPipelineByPropertyName = true)]
    public string? Log
    {
        get => _log;
        set => _log = ResolvePowerShellPath(value);
    }

    [Parameter(ValueFromPipelineByPropertyName = true)]
    public SwitchParameter Force { get; set; }

    [Parameter(ValueFromPipelineByPropertyName = true)]
    public Hashtable? Header { get; set; }
}
