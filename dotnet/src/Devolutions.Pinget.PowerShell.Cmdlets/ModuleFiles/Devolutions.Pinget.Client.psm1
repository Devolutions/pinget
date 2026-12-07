Set-StrictMode -Version Latest

$edition = $PSVersionTable.PSEdition
if ([string]::IsNullOrWhiteSpace($edition)) {
    $edition = 'Desktop'
}

if ($edition -eq 'Desktop') {
    $implementationRoot = [System.IO.Path]::Combine($PSScriptRoot, 'Desktop', 'net48')
}
elseif ($edition -eq 'Core') {
    $coreRoot = [System.IO.Path]::Combine($PSScriptRoot, 'Core')
    $preferredFrameworks = @('net10.0', 'net8.0')
    $implementationRoot = $null
    foreach ($framework in $preferredFrameworks) {
        $candidate = [System.IO.Path]::Combine($coreRoot, $framework)
        if ([System.IO.File]::Exists([System.IO.Path]::Combine($candidate, 'Devolutions.Pinget.PowerShell.Cmdlets.dll'))) {
            $implementationRoot = $candidate
            break
        }
    }

    if ($null -eq $implementationRoot -and [System.IO.Directory]::Exists($coreRoot)) {
        $candidates = [System.IO.Directory]::GetDirectories($coreRoot)
        if ($candidates.Length -gt 0) {
            [System.Array]::Sort($candidates, [System.StringComparer]::OrdinalIgnoreCase)
            [System.Array]::Reverse($candidates)
            $implementationRoot = $candidates[0]
        }
    }
}
else {
    throw "Unsupported PowerShell edition '$edition'."
}

if ([string]::IsNullOrWhiteSpace($implementationRoot)) {
    throw "No Pinget implementation folder was found for PowerShell edition '$edition'."
}

$binaryModule = [System.IO.Path]::Combine($implementationRoot, 'Devolutions.Pinget.PowerShell.Cmdlets.dll')
if (-not [System.IO.File]::Exists($binaryModule)) {
    throw "Pinget binary module not found: $binaryModule"
}

Import-Module -Name $binaryModule -ErrorAction Stop
Export-ModuleMember -Cmdlet * -Function * -Alias *
