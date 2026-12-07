[CmdletBinding()]
param(
    [string]$ModulePath,
    [string]$SourceArgument
)

BeforeAll {
    $script:previousLocalAppData = $env:LOCALAPPDATA
    $script:previousPingetAppRoot = $env:PINGET_APPROOT
    $script:testRoot = Join-Path $env:TEMP "PingetPwshTests-$([guid]::NewGuid())"
    $script:appRoot = Join-Path $script:testRoot 'app-root'
    $script:sourceName = 'PingetParitySource'
    $script:downloadDirectory = Join-Path $script:testRoot 'downloads'
    $script:supportsPackageOperationTests = $true
    $script:skipPackageOperationReason = 'The package source did not return the expected test package.'

    New-Item -ItemType Directory -Force -Path $script:testRoot, $script:appRoot, $script:downloadDirectory | Out-Null
    $env:LOCALAPPDATA = $script:testRoot
    $env:PINGET_APPROOT = $script:appRoot

    Import-Module $ModulePath -Force

    function Add-PingetParitySource {
        try
        {
            Get-PingetSource -Name $script:sourceName -ErrorAction Stop | Out-Null
        }
        catch
        {
            Add-PingetSource -Name $script:sourceName -Argument $SourceArgument -Type 'Microsoft.Rest' -TrustLevel Trusted -Explicit -Priority 42
        }
    }
}

AfterAll {
    try
    {
        Remove-PingetSource -Name $script:sourceName -ErrorAction SilentlyContinue
    }
    catch
    {
    }

    Remove-Module Devolutions.Pinget.Client -Force -ErrorAction SilentlyContinue
    $env:LOCALAPPDATA = $script:previousLocalAppData
    $env:PINGET_APPROOT = $script:previousPingetAppRoot

    if (Test-Path $script:testRoot)
    {
        Remove-Item -Path $script:testRoot -Recurse -Force
    }
}

Describe 'Pinget module exports' {
    It 'exports the renamed client cmdlets' {
        $commands = Get-Command -Module Devolutions.Pinget.Client | Select-Object -ExpandProperty Name

        @(
            'Get-PingetVersion'
            'Find-PingetPackage'
            'Get-PingetPackage'
            'Get-PingetSource'
            'Install-PingetPackage'
            'Uninstall-PingetPackage'
            'Update-PingetPackage'
            'Repair-PingetPackage'
            'Get-PingetUserSetting'
            'Set-PingetUserSetting'
            'Test-PingetUserSetting'
            'Get-PingetSetting'
            'Enable-PingetSetting'
            'Disable-PingetSetting'
            'Assert-PingetPackageManager'
            'Repair-PingetPackageManager'
            'Add-PingetSource'
            'Remove-PingetSource'
            'Reset-PingetSource'
            'Export-PingetPackage'
        ) | ForEach-Object {
            $commands | Should -Contain $_
        }
    }

    It 'does not export aliases' {
        $aliases = (Get-Module Devolutions.Pinget.Client).ExportedAliases.Keys

        $aliases | Should -BeNullOrEmpty
    }

    It 'does not bundle System.Management.Automation.dll' {
        $moduleRoot = Split-Path -Path $ModulePath -Parent
        $bundled = @(Get-ChildItem -Path $moduleRoot -Filter 'System.Management.Automation.dll' -Recurse -ErrorAction SilentlyContinue)

        $bundled | Should -BeNullOrEmpty
    }
}

Describe 'Pinget command metadata' {
    It 'keeps Add-PingetSource compatibility parameters' {
        $command = Get-Command Add-PingetSource -Module Devolutions.Pinget.Client
        $command.Parameters.Keys | Should -Contain 'TrustLevel'
        $command.Parameters.Keys | Should -Contain 'Explicit'
        $command.Parameters.Keys | Should -Contain 'Priority'
    }

    It 'keeps export installer selection parameters' {
        $command = Get-Command Export-PingetPackage -Module Devolutions.Pinget.Client
        $command.Parameters.Keys | Should -Contain 'AllowHashMismatch'
        $command.Parameters.Keys | Should -Contain 'Platform'
        $command.Parameters.Keys | Should -Contain 'TargetOSVersion'
    }

    It 'keeps install compatibility headers as a hashtable' {
        $command = Get-Command Install-PingetPackage -Module Devolutions.Pinget.Client
        $command.Parameters['Header'].ParameterType.FullName | Should -Be 'System.Collections.Hashtable'
    }

    It 'keeps Reset-PingetSource parameter sets' {
        $command = Get-Command Reset-PingetSource -Module Devolutions.Pinget.Client

        $command.DefaultParameterSet | Should -Be 'DefaultSet'
        ($command.ParameterSets | Select-Object -ExpandProperty Name) | Should -Contain 'DefaultSet'
        ($command.ParameterSets | Select-Object -ExpandProperty Name) | Should -Contain 'OptionalSet'
    }

    It 'declares upstream-like output types for key commands' {
        (Get-Command Get-PingetSource -Module Devolutions.Pinget.Client).OutputType.Type.FullName | Should -Contain 'Devolutions.Pinget.PowerShell.Engine.PSObjects.PSSourceResult'
        (Get-Command Find-PingetPackage -Module Devolutions.Pinget.Client).OutputType.Type.FullName | Should -Contain 'Devolutions.Pinget.PowerShell.Engine.PSObjects.PSFoundCatalogPackage'
        (Get-Command Export-PingetPackage -Module Devolutions.Pinget.Client).OutputType.Type.FullName | Should -Contain 'Devolutions.Pinget.PowerShell.Engine.PSObjects.PSDownloadResult'
    }
}

Describe 'Pinget source compatibility' {
    BeforeAll {
        Add-PingetParitySource
    }

    It 'round-trips source metadata' {
        $source = Get-PingetSource -Name $script:sourceName

        $source.Name | Should -Be $script:sourceName
        $source.Argument | Should -Be $SourceArgument
        $source.Type | Should -Be 'Microsoft.Rest'
        $source.TrustLevel | Should -Be 'Trusted'
        $source.Explicit | Should -BeTrue
        $source.Priority | Should -Be 42
    }

    It 'throws for a missing named source' {
        { Get-PingetSource -Name 'Pinget.Missing.Source' } | Should -Throw -ExceptionType ([System.InvalidOperationException])
    }

    It 'round-trips code-signing pins on pre-indexed sources' {
        $pinnedName = 'PingetPinnedSource'
        $thumbprint = '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'
        try
        {
            Add-PingetSource `
                -Name $pinnedName `
                -Argument 'https://packages.example.test/pinned' `
                -Type 'Microsoft.PreIndexed.Package' `
                -TrustLevel Trusted `
                -Explicit `
                -Priority 17 `
                -Publisher 'CN=Devolutions' `
                -CertThumbprint @("sha256:$($thumbprint.ToUpperInvariant())") `
                -ArtifactSigningPublisherId @('1.2.3.4')

            $source = Get-PingetSource -Name $pinnedName
            $source.Publisher | Should -Be 'CN=Devolutions'
            @($source.CertThumbprints) | Should -Be @($thumbprint)
            @($source.ArtifactSigningPublisherIds) | Should -Be @('1.2.3.4')
            $source.Explicit | Should -BeTrue
            $source.Priority | Should -Be 17
        }
        finally
        {
            Remove-PingetSource -Name $pinnedName -ErrorAction SilentlyContinue
        }
    }

    It 'throws InvalidOperationException when removing a missing source' {
        { Remove-PingetSource -Name 'Pinget.Missing.Source' } | Should -Throw -ExceptionType ([System.InvalidOperationException])
    }
}

Describe 'Pinget settings and package manager parity' {
    It 'round-trips user settings with numeric types preserved' {
        $result = Set-PingetUserSetting -UserSettings @{
            telemetry = @{ disable = $true }
            numeric = @{
                count = 42
                ratio = [decimal]1.5
                values = @(1, 'two', $true)
            }
        }

        $result['telemetry']['disable'] | Should -BeTrue
        $result['numeric']['count'] | Should -Be 42
        ($result['numeric']['count'] -is [ValueType]) | Should -BeTrue
        $result['numeric']['ratio'] | Should -Be 1.5
        ($result['numeric']['ratio'] -is [ValueType]) | Should -BeTrue
        $result['numeric']['values'][0] | Should -Be 1
        ($result['numeric']['values'][0] -is [ValueType]) | Should -BeTrue

        Test-PingetUserSetting -UserSettings @{ telemetry = @{ disable = $true } } -IgnoreNotSet | Should -BeTrue
        Test-PingetUserSetting -UserSettings @{ telemetry = @{ disable = $true } } | Should -BeFalse

        $merged = Set-PingetUserSetting -UserSettings @{ visual = @{ progressBar = 'accent' } } -Merge
        $merged['telemetry']['disable'] | Should -BeTrue
        $merged['visual']['progressBar'] | Should -Be 'accent'
    }

    It 'toggles administrator settings and supports plain text output' {
        Enable-PingetSetting -Name LocalManifestFiles
        (Get-PingetSetting)['LocalManifestFiles'] | Should -BeTrue

        Disable-PingetSetting -Name LocalManifestFiles
        (Get-PingetSetting)['LocalManifestFiles'] | Should -BeFalse

        $plain = Get-PingetSetting -AsPlainText
        $plain | Should -BeOfType [string]
        ($plain | ConvertFrom-Json).LocalManifestFiles | Should -BeFalse
    }

    It 'asserts and repairs package manager state' {
        { Assert-PingetPackageManager } | Should -Not -Throw
        { Assert-PingetPackageManager -Version '99.99.99' } | Should -Throw -ExceptionType ([System.InvalidOperationException])

        $repairWarnings = @()
        $exitCode = Repair-PingetPackageManager -Latest -WarningVariable repairWarnings -WarningAction SilentlyContinue
        $exitCode | Should -Be 0
        $repairWarnings.Count | Should -BeGreaterThan 0
    }

    It 'validates header entries consistently' {
        { Install-PingetPackage -Id 'Pinget.Missing.Pkg' -Source $script:sourceName -Header @{ 'X-Empty' = '' } -Confirm:$false } |
            Should -Throw -ExceptionType ([System.InvalidOperationException])
    }
}

Describe 'Pinget package object parity' -Tag 'PackageQueries' {
    BeforeAll {
        Add-PingetParitySource
        $script:foundPackage = Find-PingetPackage -Id 'WinMerge.WinMerge' -Source $script:sourceName -ErrorAction Stop -WarningAction Stop | Select-Object -First 1
        if ($null -eq $script:foundPackage)
        {
            $script:supportsPackageOperationTests = $false
        }
    }

    It 'returns no results for an unmatched installed package query' {
        $packages = @(Get-PingetPackage -Id 'Pinget.Compatibility.Missing' -Source $script:sourceName -MatchOption EqualsCaseInsensitive -ErrorAction Stop -WarningAction Stop)

        $packages.Count | Should -Be 0
    }

    It 'returns no results when no installed package matches the update query' {
        $results = @(Update-PingetPackage -Id 'Pinget.Compatibility.Missing' -Source $script:sourceName -MatchOption EqualsCaseInsensitive -Confirm:$false -ErrorAction Stop -WarningAction Stop)

        $results.Count | Should -Be 0
    }

    It 'exposes upstream-like package members' {
        $script:foundPackage | Should -Not -BeNullOrEmpty
        $script:foundPackage.Id | Should -Be 'WinMerge.WinMerge'
        ($script:foundPackage | Get-Member -Name 'AvailableVersions').MemberType | Should -Be 'Property'
        ($script:foundPackage | Get-Member -Name 'CheckInstalledStatus').MemberType | Should -Be 'Method'
        ($script:foundPackage | Get-Member -Name 'GetPackageVersionInfo').MemberType | Should -Be 'Method'
    }

    It 'returns package version info objects' {
        if (-not $script:supportsPackageOperationTests)
        {
            Set-ItResult -Skipped -Because $script:skipPackageOperationReason
            return
        }

        $script:foundPackage.AvailableVersions.Count | Should -BeGreaterThan 0

        $version = $script:foundPackage.AvailableVersions[0]
        $packageVersionInfo = $script:foundPackage.GetPackageVersionInfo($version)

        $packageVersionInfo.Id | Should -Be $script:foundPackage.Id
        $packageVersionInfo.DisplayName | Should -Be $script:foundPackage.Name
        $packageVersionInfo.CompareToVersion($version).ToString() | Should -Be 'Equal'
    }
}

Describe 'Pinget format data and result objects' {
    BeforeAll {
        Add-PingetParitySource
    }

    It 'registers format data for package version info' {
        $typeData = Get-FormatData -TypeName 'Devolutions.Pinget.PowerShell.Engine.PSObjects.PSPackageVersionInfo'
        $typeData | Should -Not -BeNullOrEmpty
    }

    It 'returns download results with common operation members' {
        if (-not $script:supportsPackageOperationTests)
        {
            Set-ItResult -Skipped -Because $script:skipPackageOperationReason
            return
        }

        # -AllowHashMismatch is gated by the InstallerHashOverride admin setting (as in WinGet);
        # the test app root is isolated, so enabling it here does not touch the machine.
        Enable-PingetSetting -Name InstallerHashOverride

        $warnings = @()
        $result = Export-PingetPackage `
            -Id 'WinMerge.WinMerge' `
            -Source $script:sourceName `
            -DownloadDirectory $script:downloadDirectory `
            -AllowHashMismatch `
            -SkipMicrosoftStoreLicense `
            -Platform Desktop `
            -TargetOSVersion ([System.Environment]::OSVersion.Version.ToString()) `
            -WarningVariable warnings

        $result.Status | Should -Be 'Ok'
        $result.CorrelationData | Should -Not -BeNullOrEmpty
        $result.ExtendedErrorCode | Should -Not -BeNullOrEmpty
        $result.Succeeded() | Should -BeTrue
        (Test-Path $result.DownloadedInstallerPath) | Should -BeTrue
        $warnings | Should -BeNullOrEmpty
    }
}
