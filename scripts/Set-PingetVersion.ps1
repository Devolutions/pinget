[CmdletBinding()]
param(
    [Parameter(Mandatory = $true, Position = 0)]
    [ValidatePattern('^v?\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$')]
    [string]$Version,

    # Verify that every version target already matches -Version without changing files.
    [switch]$Check,

    # Skip the semantic versioning gate against the previous release (scripts\check-semver.ps1).
    [switch]$SkipSemverCheck
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path

if ($Version.StartsWith('v')) {
    $Version = $Version.Substring(1)
}

if (-not $Check -and -not $SkipSemverCheck) {
    & (Join-Path $PSScriptRoot 'check-semver.ps1') -Version $Version
}

function Set-VersionInFile {
    param(
        [Parameter(Mandatory = $true)]
        [string]$RelativePath,
        [Parameter(Mandatory = $true)]
        [string]$Pattern,
        [Parameter(Mandatory = $true)]
        [scriptblock]$Replacement,
        [int]$ExpectedMatches = 1
    )

    $path = Join-Path $repoRoot ($RelativePath -replace '[\\/]', [System.IO.Path]::DirectorySeparatorChar)
    if (-not (Test-Path -Path $path)) {
        throw "Version target not found: $RelativePath"
    }

    $content = [System.IO.File]::ReadAllText($path)
    $matches = [regex]::Matches($content, $Pattern, [System.Text.RegularExpressions.RegexOptions]::Multiline)
    if ($matches.Count -ne $ExpectedMatches) {
        throw "Expected $ExpectedMatches version match(es) in $RelativePath but found $($matches.Count)."
    }

    $updated = [regex]::Replace(
        $content,
        $Pattern,
        {
            param($match)
            & $Replacement $match
        },
        [System.Text.RegularExpressions.RegexOptions]::Multiline)

    if ($Check) {
        if ($updated -ne $content) {
            throw "Version in $RelativePath does not match $Version."
        }
        Write-Host "Verified $RelativePath"
        return
    }

    if ($updated -ne $content) {
        [System.IO.File]::WriteAllText($path, $updated, [System.Text.UTF8Encoding]::new($false))
        Write-Host "Updated $RelativePath"
    }
    else {
        Write-Host "Already set in $RelativePath"
    }
}

Set-VersionInFile `
    -RelativePath 'rust\crates\pinget-core\Cargo.toml' `
    -Pattern '^(version\s*=\s*")[^"]+(")' `
    -Replacement { param($match) "$($match.Groups[1].Value)$Version$($match.Groups[2].Value)" }

Set-VersionInFile `
    -RelativePath 'rust\crates\pinget-cli\Cargo.toml' `
    -Pattern '^(version\s*=\s*")[^"]+(")' `
    -Replacement { param($match) "$($match.Groups[1].Value)$Version$($match.Groups[2].Value)" }

Set-VersionInFile `
    -RelativePath 'rust\crates\pinget-cli\Cargo.toml' `
    -Pattern '(pinget-core\s*=\s*\{\s*version\s*=\s*")[^"]+(")' `
    -Replacement { param($match) "$($match.Groups[1].Value)$Version$($match.Groups[2].Value)" }

Set-VersionInFile `
    -RelativePath 'rust\crates\pinget-publisher\Cargo.toml' `
    -Pattern '^(version\s*=\s*")[^"]+(")' `
    -Replacement { param($match) "$($match.Groups[1].Value)$Version$($match.Groups[2].Value)" }

Set-VersionInFile `
    -RelativePath 'rust\crates\pinget-publisher\Cargo.toml' `
    -Pattern '(pinget-core\s*=\s*\{\s*version\s*=\s*")[^"]+(")' `
    -Replacement { param($match) "$($match.Groups[1].Value)$Version$($match.Groups[2].Value)" }

Set-VersionInFile `
    -RelativePath 'rust\crates\pinget-cli\Cargo.toml' `
    -Pattern '(pinget-publisher\s*=\s*\{\s*version\s*=\s*")[^"]+(")' `
    -Replacement { param($match) "$($match.Groups[1].Value)$Version$($match.Groups[2].Value)" }

Set-VersionInFile `
    -RelativePath 'rust\crates\pinget-com\Cargo.toml' `
    -Pattern '^(version\s*=\s*")[^"]+(")' `
    -Replacement { param($match) "$($match.Groups[1].Value)$Version$($match.Groups[2].Value)" }

$cargoLockPath = Join-Path $repoRoot 'rust\Cargo.lock'
if (Test-Path -Path $cargoLockPath) {
    foreach ($crateName in @('pinget-core', 'pinget-cli', 'pinget-com', 'pinget-publisher')) {
        Set-VersionInFile `
            -RelativePath 'rust\Cargo.lock' `
            -Pattern "(\[\[package\]\]\r?\nname = `"$crateName`"\r?\nversion = `")[^`"]+(`")" `
            -Replacement { param($match) "$($match.Groups[1].Value)$Version$($match.Groups[2].Value)" }
    }
}
else {
    Write-Host 'Skipping rust\Cargo.lock because it is not present.'
}

Set-VersionInFile `
    -RelativePath 'dotnet\src\Devolutions.Pinget.Cli\Program.cs' `
    -Pattern '^(const string Version\s*=\s*")[^"]+(";)' `
    -Replacement { param($match) "$($match.Groups[1].Value)$Version$($match.Groups[2].Value)" }

Set-VersionInFile `
    -RelativePath 'dotnet\src\Devolutions.Pinget.PowerShell.Engine\PowerShellEngineVersion.cs' `
    -Pattern '^(    public const string Current\s*=\s*")[^"]+(";)' `
    -Replacement { param($match) "$($match.Groups[1].Value)$Version$($match.Groups[2].Value)" }

$moduleVersion = if ($Version -match '^(\d+\.\d+\.\d+(?:\.\d+)?)') { $Matches[1] } else { $Version }
Set-VersionInFile `
    -RelativePath 'dotnet\src\Devolutions.Pinget.PowerShell.Cmdlets\ModuleFiles\Devolutions.Pinget.Client.psd1' `
    -Pattern "^(    ModuleVersion\s*=\s*')[^']+(')" `
    -Replacement { param($match) "$($match.Groups[1].Value)$moduleVersion$($match.Groups[2].Value)" }

Set-VersionInFile `
    -RelativePath 'nuget\Devolutions.Pinget.Cli.Rust\Devolutions.Pinget.Cli.Rust.csproj' `
    -Pattern '^(    <Version>)[^<]+(</Version>)' `
    -Replacement { param($match) "$($match.Groups[1].Value)$Version$($match.Groups[2].Value)" }

Set-VersionInFile `
    -RelativePath 'nuget\Devolutions.Pinget.Cli.DotNet\Devolutions.Pinget.Cli.DotNet.csproj' `
    -Pattern '^(    <Version>)[^<]+(</Version>)' `
    -Replacement { param($match) "$($match.Groups[1].Value)$Version$($match.Groups[2].Value)" }

if ($Check) {
    Write-Host "Version $Version is consistent"
}
else {
    Write-Host "Version set to $Version"
}
