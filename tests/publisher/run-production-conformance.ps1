param(
    [string] $RustCli = (Join-Path $PSScriptRoot '..\..\rust\target\release\pinget.exe'),
    [string] $DotnetAssembly = (Join-Path $PSScriptRoot '..\..\dotnet\src\Devolutions.Pinget.Cli\bin\Release\net10.0\pinget.dll'),
    [string] $DotnetExecutable = '',
    [string] $DotnetHost = 'dotnet',
    [string] $InputDirectory = (Join-Path $PSScriptRoot 'fixtures\multi'),
    [string] $WorkDirectory = (Join-Path $env:TEMP ('PingetPublisherConformance-' + [Guid]::NewGuid().ToString('N'))),
    [string] $ExpectedPackageId = 'Pinget.Test.Matrix',
    [string] $SqliteLibraryPath = '',
    [string] $YamlDotNetPath = '',
    [string] $PackageName = 'Pinget.Publisher.Conformance',
    [string] $Publisher = 'CN=Pinget Publisher Conformance Test'
)

$ErrorActionPreference = 'Stop'
$repositoryRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))
$inputPath = [System.IO.Path]::GetFullPath($InputDirectory)
$workPath = [System.IO.Path]::GetFullPath($WorkDirectory)
$rustPath = [System.IO.Path]::GetFullPath($RustCli)
$dotnetPath = [System.IO.Path]::GetFullPath($DotnetAssembly)
$dotnetExecutablePath = if ([string]::IsNullOrWhiteSpace($DotnetExecutable)) {
    ''
} else {
    [System.IO.Path]::GetFullPath($DotnetExecutable)
}
$validator = Join-Path $PSScriptRoot 'validate_production_snapshot.ps1'
$comparer = Join-Path $PSScriptRoot 'compare_production_snapshots.ps1'

function Resolve-PublisherDependency {
    param([string] $ExplicitPath, [string] $FileName, [string[]] $SearchRoots)
    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        $resolved = [System.IO.Path]::GetFullPath($ExplicitPath)
        if (-not (Test-Path -LiteralPath $resolved -PathType Leaf)) {
            throw "Required validation dependency does not exist: $resolved"
        }
        return $resolved
    }
    foreach ($root in $SearchRoots | Where-Object { -not [string]::IsNullOrWhiteSpace($_) -and (Test-Path -LiteralPath $_ -PathType Container) }) {
        $candidate = Join-Path $root $FileName
        if (Test-Path -LiteralPath $candidate -PathType Leaf) { return $candidate }
        $nestedFiles = @(Get-ChildItem -LiteralPath $root -Filter $FileName -File -Recurse -ErrorAction SilentlyContinue)
        if ($FileName -eq 'e_sqlite3.dll') {
            $runtime = switch ([System.Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture) {
                'X64' { 'win-x64' }
                'Arm64' { 'win-arm64' }
                'X86' { 'win-x86' }
                default { throw "Unsupported architecture for native SQLite inspection: $([System.Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture)" }
            }
            $preferred = $nestedFiles | Where-Object {
                $_.FullName -match ([regex]::Escape("\runtimes\$runtime\native\e_sqlite3.dll") + '$')
            } | Select-Object -First 1
            if ($null -ne $preferred) { return $preferred.FullName }
        }
        $nested = $nestedFiles | Select-Object -First 1
        if ($null -ne $nested) { return $nested.FullName }
    }
    throw "Could not locate $FileName in the existing .NET CLI build outputs. Pass its path explicitly."
}

$dotnetOutputDirectory = if (-not [string]::IsNullOrWhiteSpace($dotnetExecutablePath)) {
    Split-Path -Parent $dotnetExecutablePath
} else {
    Split-Path -Parent $dotnetPath
}
$managedCliDependencies = Join-Path $repositoryRoot 'dotnet\src\Devolutions.Pinget.Cli\bin\Release\net10.0'
$validationRoots = @($dotnetOutputDirectory, $managedCliDependencies) |
    Select-Object -Unique
$sqlitePath = Resolve-PublisherDependency $SqliteLibraryPath 'e_sqlite3.dll' $validationRoots
$yamlPath = Resolve-PublisherDependency $YamlDotNetPath 'YamlDotNet.dll' $validationRoots
. (Join-Path $PSScriptRoot 'publisher-validation.ps1')
Initialize-PublisherValidation -SqliteLibraryPath $sqlitePath -YamlDotNetPath $yamlPath

foreach ($required in @($inputPath, $rustPath, $validator, $comparer)) {
    if (-not (Test-Path -LiteralPath $required)) {
        throw "Required publisher conformance input does not exist: $required"
    }
}
if ([string]::IsNullOrWhiteSpace($dotnetExecutablePath) -and -not (Test-Path -LiteralPath $dotnetPath)) {
    throw "Required publisher conformance input does not exist: $dotnetPath"
}
if (-not [string]::IsNullOrWhiteSpace($dotnetExecutablePath) -and
    -not (Test-Path -LiteralPath $dotnetExecutablePath)) {
    throw "Required publisher conformance input does not exist: $dotnetExecutablePath"
}
New-Item -ItemType Directory -Force -Path $workPath | Out-Null
$rustState = Join-Path $workPath 'rust-state'
$dotnetState = Join-Path $workPath 'dotnet-state'

function Invoke-Pinget {
    param(
        [ValidateSet('Rust', 'Dotnet')]
        [string] $Implementation,
        [string[]] $Arguments
    )
    Write-Host ("RUN {0}: {1}" -f $Implementation, ($Arguments -join ' '))
    if ($Implementation -eq 'Rust') {
        $result = & $script:rustPath @Arguments 2>&1
    }
    elseif (-not [string]::IsNullOrWhiteSpace($script:dotnetExecutablePath)) {
        $result = & $script:dotnetExecutablePath @Arguments 2>&1
    }
    else {
        $result = & $script:DotnetHost $script:dotnetPath @Arguments 2>&1
    }
    $code = $LASTEXITCODE
    $text = ($result | ForEach-Object { $_.ToString() }) -join "`n"
    if ($code -ne 0) {
        throw "$Implementation CLI exited with $code for '$($Arguments -join ' ')':`n$text"
    }
    return $text
}

function Invoke-PingetRaw {
    param(
        [ValidateSet('Rust', 'Dotnet')]
        [string] $Implementation,
        [string[]] $Arguments
    )
    if ($Implementation -eq 'Rust') {
        $result = & $script:rustPath @Arguments 2>&1
    }
    elseif (-not [string]::IsNullOrWhiteSpace($script:dotnetExecutablePath)) {
        $result = & $script:dotnetExecutablePath @Arguments 2>&1
    }
    else {
        $result = & $script:DotnetHost $script:dotnetPath @Arguments 2>&1
    }
    return [pscustomobject]@{
        ExitCode = $LASTEXITCODE
        Text = ($result | ForEach-Object { $_.ToString() }) -join "`n"
    }
}

function ConvertFrom-PingetJson {
    param([string] $Text, [string] $Context)
    try {
        return $Text | ConvertFrom-Json
    }
    catch {
        throw "$Context did not return valid JSON: $Text"
    }
}

function Assert-ReportFields {
    param([object] $Report, [string[]] $ExpectedFields, [string] $Context)
    $actual = @($Report.PSObject.Properties.Name | Sort-Object)
    $expected = @($ExpectedFields | Sort-Object)
    if (($actual -join "`n") -ne ($expected -join "`n")) {
        throw "$Context JSON fields differ. Expected [$($expected -join ', ')], got [$($actual -join ', ')]."
    }
}

function Assert-VerifiedReport {
    param([object] $Report, [string] $BuildId, [string] $Context)
    Assert-ReportFields $Report @('valid', 'subject', 'artifactCount', 'buildId') $Context
    if (-not $Report.valid -or $Report.buildId -ne $BuildId -or $Report.artifactCount -le 0) {
        throw "$Context did not verify build ${BuildId}: $($Report | ConvertTo-Json -Compress)"
    }
}

function Get-BuildId {
    param([string] $StateDirectory)
    $builds = Join-Path $StateDirectory 'builds'
    if (-not (Test-Path -LiteralPath $builds)) {
        throw "Publisher state did not create its builds directory: $builds"
    }
    $ids = @(Get-ChildItem -LiteralPath $builds -Directory |
        Where-Object { $_.Name -match '^[0-9a-f]{64}$' } |
        Select-Object -ExpandProperty Name)
    if ($ids.Count -ne 1) {
        throw "Expected one build snapshot under $builds; found $($ids.Count)."
    }
    return $ids[0]
}

$common = @('--output', 'json', 'repository')
$rustBuildOutput = Invoke-Pinget 'Rust' ($common + @('build', '--input', $inputPath, '--state', $rustState))
$dotnetBuildOutput = Invoke-Pinget 'Dotnet' ($common + @('build', '--input', $inputPath, '--state', $dotnetState))
$rustBuildReport = ConvertFrom-PingetJson $rustBuildOutput 'Rust build'
$dotnetBuildReport = ConvertFrom-PingetJson $dotnetBuildOutput '.NET build'
Assert-ReportFields $rustBuildReport @('buildId', 'snapshotDirectory', 'manifestCount', 'packageCount', 'changedFiles', 'removedFiles') 'Rust build'
Assert-ReportFields $dotnetBuildReport @('buildId', 'snapshotDirectory', 'manifestCount', 'packageCount', 'changedFiles', 'removedFiles') '.NET build'
$rustBuildId = Get-BuildId $rustState
$dotnetBuildId = Get-BuildId $dotnetState
if ($rustBuildId -ne $dotnetBuildId) {
    throw "Cross-language build IDs differ: Rust=$rustBuildId .NET=$dotnetBuildId"
}
if ($rustBuildReport.buildId -ne $rustBuildId -or $dotnetBuildReport.buildId -ne $dotnetBuildId) {
    throw 'Build JSON identifiers did not match the created snapshots.'
}
foreach ($buildReport in @($rustBuildReport, $dotnetBuildReport)) {
    if ($buildReport.packageCount -ne 1 -or $buildReport.manifestCount -ne 2 -or
        $buildReport.changedFiles -ne 0 -or $buildReport.removedFiles -ne 0) {
        throw "Unexpected first-build summary: $($buildReport | ConvertTo-Json -Compress)"
    }
}

foreach ($implementation in @('Rust', 'Dotnet')) {
    $statePath = if ($implementation -eq 'Rust') { $rustState } else { $dotnetState }
    foreach ($format in @('json', 'yaml', 'text')) {
        $formatted = Invoke-PingetRaw $implementation @(
            '--output', $format, 'repository', 'status', '--state', $statePath
        )
        if ($formatted.ExitCode -ne 0) {
            throw "$implementation status --output $format failed ($($formatted.ExitCode)): $($formatted.Text)"
        }
        switch ($format) {
            'json' {
                $formattedStatus = ConvertFrom-PingetJson $formatted.Text "$implementation JSON status"
                if ($formattedStatus.lastBuildId -ne $rustBuildId) {
                    throw "$implementation JSON status omitted the current build id."
                }
            }
            'yaml' {
                $yamlDocuments = ConvertFrom-YamlDocuments $formatted.Text
                if ($yamlDocuments.Count -ne 1 -or
                    $yamlDocuments[0] -isnot [System.Collections.IDictionary]) {
                    throw "$implementation YAML status is not one mapping document: $($formatted.Text)"
                }
                $yamlStatus = $yamlDocuments[0]
                $expectedYamlFields = @('buildCount', 'lastBuildId', 'lastBuildTimestamp', 'lastPublishedBuildId')
                if ((@($yamlStatus.Keys | Sort-Object) -join "`n") -cne
                    (@($expectedYamlFields | Sort-Object) -join "`n") -or
                    $yamlStatus.lastBuildId -cne $rustBuildId -or
                    $null -ne $yamlStatus.lastPublishedBuildId -or
                    $yamlStatus.buildCount -cne '1' -or
                    [string]::IsNullOrWhiteSpace([string]$yamlStatus.lastBuildTimestamp)) {
                    throw "$implementation YAML status has unexpected fields or values: $($formatted.Text)"
                }
            }
            'text' {
                if ($formatted.Text -notmatch [regex]::Escape($rustBuildId)) {
                    throw "$implementation text status omitted the current build id: $($formatted.Text)"
                }
            }
        }
    }
    $invalidFormat = Invoke-PingetRaw $implementation @(
        '--output', 'xml', 'repository', 'status', '--state', $statePath
    )
    if ($invalidFormat.ExitCode -eq 0) {
        throw "$implementation accepted unsupported --output xml."
    }
    Write-Output "PASS Test_PublisherCli_$($implementation)_OutputFormatParity"
}

$dotnetStatusOnRust = ConvertFrom-PingetJson `
    (Invoke-Pinget 'Dotnet' ($common + @('status', '--state', $rustState))) '.NET status on Rust state'
$rustStatusOnDotnet = ConvertFrom-PingetJson `
    (Invoke-Pinget 'Rust' ($common + @('status', '--state', $dotnetState))) 'Rust status on .NET state'
foreach ($statusReport in @($dotnetStatusOnRust, $rustStatusOnDotnet)) {
    Assert-ReportFields $statusReport @('lastBuildId', 'lastPublishedBuildId', 'buildCount', 'lastBuildTimestamp') 'status'
    if ($statusReport.lastBuildId -ne $rustBuildId -or $statusReport.lastPublishedBuildId -ne $null -or
        $statusReport.buildCount -ne 1 -or [string]::IsNullOrWhiteSpace($statusReport.lastBuildTimestamp)) {
        throw "Unexpected cross-open status report: $($statusReport | ConvertTo-Json -Compress)"
    }
}
$dotnetVerifyRust = ConvertFrom-PingetJson `
    (Invoke-Pinget 'Dotnet' ($common + @('verify', '--state', $rustState, '--build', $rustBuildId))) '.NET verify of Rust snapshot'
$rustVerifyDotnet = ConvertFrom-PingetJson `
    (Invoke-Pinget 'Rust' ($common + @('verify', '--state', $dotnetState, '--build', $dotnetBuildId))) 'Rust verify of .NET snapshot'
Assert-VerifiedReport $dotnetVerifyRust $rustBuildId '.NET verify of Rust snapshot'
Assert-VerifiedReport $rustVerifyDotnet $dotnetBuildId 'Rust verify of .NET snapshot'

$rustDoctor = ConvertFrom-PingetJson (Invoke-Pinget 'Rust' ($common + @('doctor'))) 'Rust doctor'
$dotnetDoctor = ConvertFrom-PingetJson (Invoke-Pinget 'Dotnet' ($common + @('doctor'))) '.NET doctor'
foreach ($doctorReport in @($rustDoctor, $dotnetDoctor)) {
    Assert-ReportFields $doctorReport @(
        'operatingSystem', 'psignToolPath', 'signatureVerificationBackend', 'codeSigningBackend',
        'signedPublishAvailable', 'builtInSigningAvailable', 'nativeMsZipAvailable'
    ) 'doctor'
    if ([string]::IsNullOrWhiteSpace($doctorReport.operatingSystem) -or
        $null -ne $doctorReport.psignToolPath -or
        [string]::IsNullOrWhiteSpace($doctorReport.signatureVerificationBackend) -or
        [string]::IsNullOrWhiteSpace($doctorReport.codeSigningBackend) -or
        -not $doctorReport.signedPublishAvailable -or
        -not $doctorReport.builtInSigningAvailable -or
        -not $doctorReport.nativeMsZipAvailable) {
        throw "Unexpected doctor report: $($doctorReport | ConvertTo-Json -Compress)"
    }
}

$rustSnapshot = Join-Path (Join-Path $rustState 'builds') $rustBuildId
$dotnetSnapshot = Join-Path (Join-Path $dotnetState 'builds') $dotnetBuildId
foreach ($snapshot in @($rustSnapshot, $dotnetSnapshot)) {
    & $validator -Snapshot $snapshot -ExpectPackage $ExpectedPackageId `
        -SqliteLibraryPath $sqlitePath -YamlDotNetPath $yamlPath
}
& $comparer -RustSnapshot $rustSnapshot -DotnetSnapshot $dotnetSnapshot `
    -SqliteLibraryPath $sqlitePath -YamlDotNetPath $yamlPath

$rustDiff = ConvertFrom-PingetJson `
    (Invoke-Pinget 'Rust' ($common + @('diff', '--input', $inputPath, '--state', $rustState))) 'Rust diff'
$dotnetDiff = ConvertFrom-PingetJson `
    (Invoke-Pinget 'Dotnet' ($common + @('diff', '--input', $inputPath, '--state', $dotnetState))) '.NET diff'
foreach ($diffReport in @($rustDiff, $dotnetDiff)) {
    Assert-ReportFields $diffReport @('lastBuildId', 'published', 'added', 'changed', 'removed') 'diff'
    if ($diffReport.lastBuildId -ne $rustBuildId -or $diffReport.published -or
        @($diffReport.added).Count -ne 0 -or @($diffReport.changed).Count -ne 0 -or
        @($diffReport.removed).Count -ne 0) {
        throw "Unexpected unchanged diff report: $($diffReport | ConvertTo-Json -Compress)"
    }
}

$rustDestination = Join-Path $workPath 'rust-unsigned-feed'
$dotnetDestination = Join-Path $workPath 'dotnet-unsigned-feed'
$rustStagedMsix = Join-Path (Join-Path $workPath 'rust-staged') 'source2.msix'
$dotnetStagedMsix = Join-Path (Join-Path $workPath 'dotnet-staged') 'source2.msix'
$rustPackage = ConvertFrom-PingetJson (Invoke-Pinget 'Rust' ($common + @(
    'package', '--state', $rustState, '--name', $PackageName,
    '--publisher', $Publisher, '--version', '1.0.0.0',
    '--msix', $rustStagedMsix, '--destination', $rustDestination
))) 'Rust package'
$dotnetPackage = ConvertFrom-PingetJson (Invoke-Pinget 'Dotnet' ($common + @(
    'package', '--state', $dotnetState, '--name', $PackageName,
    '--publisher', $Publisher, '--version', '1.0.0.0',
    '--msix', $dotnetStagedMsix, '--destination', $dotnetDestination
))) '.NET package'
$expectedPackageFields = @('buildId', 'msixPath', 'packageName', 'publisher', 'packageVersion', 'indexHash', 'packageHash')
Assert-ReportFields $rustPackage $expectedPackageFields 'Rust package'
Assert-ReportFields $dotnetPackage $expectedPackageFields '.NET package'
if ($rustPackage.buildId -ne $rustBuildId -or $dotnetPackage.buildId -ne $dotnetBuildId -or
    $rustPackage.packageName -cne $PackageName -or $dotnetPackage.packageName -cne $PackageName -or
    $rustPackage.publisher -cne $Publisher -or $dotnetPackage.publisher -cne $Publisher -or
    $rustPackage.packageVersion -cne '1.0.0.0' -or $dotnetPackage.packageVersion -cne '1.0.0.0') {
    throw "Rust and .NET package reports did not match expected identity metadata."
}

$rustPublish = ConvertFrom-PingetJson (Invoke-Pinget 'Rust' ($common + @(
    'publish', '--state', $rustState, '--destination', $rustDestination,
    '--msix', $rustStagedMsix, '--unsigned-development'
))) 'Rust publish'
$dotnetPublish = ConvertFrom-PingetJson (Invoke-Pinget 'Dotnet' ($common + @(
    'publish', '--state', $dotnetState, '--destination', $dotnetDestination,
    '--msix', $dotnetStagedMsix, '--unsigned-development'
))) '.NET publish'
Assert-VerifiedReport $rustPublish $rustBuildId 'Rust publish'
Assert-VerifiedReport $dotnetPublish $dotnetBuildId '.NET publish'
if ($rustPublish.subject -ne $dotnetPublish.subject -or
    $rustPublish.artifactCount -ne $dotnetPublish.artifactCount) {
    throw 'Rust and .NET publish reports differ in verified subject or artifact count.'
}

# Cross-language package -> publish interoperability: publish Rust-packaged MSIX with .NET and vice versa.
$dotnetFromRustPkgFeed = Join-Path $workPath 'dotnet-publish-from-rust-package'
$rustFromDotnetPkgFeed = Join-Path $workPath 'rust-publish-from-dotnet-package'
$dotnetCrossPublish = ConvertFrom-PingetJson (Invoke-Pinget 'Dotnet' ($common + @(
    'publish', '--state', $rustState, '--destination', $dotnetFromRustPkgFeed,
    '--msix', $rustStagedMsix, '--unsigned-development'
))) '.NET publish of Rust-packaged MSIX'
$rustCrossPublish = ConvertFrom-PingetJson (Invoke-Pinget 'Rust' ($common + @(
    'publish', '--state', $dotnetState, '--destination', $rustFromDotnetPkgFeed,
    '--msix', $dotnetStagedMsix, '--unsigned-development'
))) 'Rust publish of .NET-packaged MSIX'
Assert-VerifiedReport $dotnetCrossPublish $rustBuildId '.NET publish of Rust-packaged MSIX'
Assert-VerifiedReport $rustCrossPublish $dotnetBuildId 'Rust publish of .NET-packaged MSIX'
# index.db records its build time, and the block map hashes it; every other part must match.
function Get-PackagePartHashes([string] $Package) {
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $archive = [IO.Compression.ZipFile]::OpenRead($Package)
    try {
        foreach ($entry in $archive.Entries) {
            if ($entry.FullName -in @('Public/index.db', 'AppxBlockMap.xml')) { continue }
            $stream = $entry.Open()
            try {
                $hash = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($stream))
            } finally {
                $stream.Dispose()
            }
            "$($entry.FullName)=$hash"
        }
    } finally {
        $archive.Dispose()
    }
}
$rustParts = @(Get-PackagePartHashes (Join-Path $rustDestination 'source2.msix')) -join "`n"
$dotnetParts = @(Get-PackagePartHashes (Join-Path $dotnetDestination 'source2.msix')) -join "`n"
if ($rustParts -cne $dotnetParts) {
    throw "Rust and .NET source2.msix packages differ outside the index:`n$rustParts`nvs`n$dotnetParts"
}
$dotnetVerifyRustDestination = ConvertFrom-PingetJson (Invoke-Pinget 'Dotnet' ($common + @(
    'verify', '--destination', $rustDestination
))) '.NET destination verify of Rust output'
$rustVerifyDotnetDestination = ConvertFrom-PingetJson (Invoke-Pinget 'Rust' ($common + @(
    'verify', '--destination', $dotnetDestination
))) 'Rust destination verify of .NET output'
Assert-VerifiedReport $dotnetVerifyRustDestination $rustBuildId '.NET destination verify of Rust output'
Assert-VerifiedReport $rustVerifyDotnetDestination $dotnetBuildId 'Rust destination verify of .NET output'

[pscustomobject]@{
    Result = 'PASS'
    BuildId = $rustBuildId
    RustSnapshot = $rustSnapshot
    DotnetSnapshot = $dotnetSnapshot
    RustDestination = $rustDestination
    DotnetDestination = $dotnetDestination
    WorkDirectory = $workPath
    RequiredArtifacts = @(
        'Rust and .NET status/verify can reopen each other''s state'
        'Independent native SQLite and Windows MSZIP validation passed for both snapshots'
        'Canonicalized package, correlation, manifest and input-inventory data matched'
        'Rust and .NET reciprocal destination verification passed for unsigned MSIX outputs'
    )
} | ConvertTo-Json -Depth 4
