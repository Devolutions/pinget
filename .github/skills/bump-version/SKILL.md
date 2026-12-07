---
name: bump-version
description: Bump the Pinget release version (Rust crates, .NET packages, PowerShell module, CLI NuGet packages) with scripts/Set-PingetVersion.ps1 while enforcing semantic versioning of the published Rust crates and NuGet libraries against the previous release. Use whenever asked to bump, set, or prepare the version for a release.
---

# Bump the Pinget version

All Pinget packages share one version. Never edit version numbers by hand; `scripts/Set-PingetVersion.ps1` is the only supported way to change them.

## Steps

1. Make sure release tags are present: `git fetch --tags`.
2. Make sure the latest `cargo-semver-checks` release is installed (`cargo install cargo-semver-checks --locked` installs or updates it; `check-semver.ps1` fails on an outdated version) and that the .NET SDK is installed.
3. Pick the version.
   - If the user gave one, use it.
   - Otherwise run `pwsh ./scripts/check-semver.ps1 -Suggest` and use the suggested version. If the user asked for a specific kind of bump (major, minor, patch), apply it to the previous release under Cargo SemVer (for `0.y.z`, a breaking bump is `0.(y+1).0`) and use the larger of that and the suggestion.
4. Run `pwsh ./scripts/Set-PingetVersion.ps1 -Version <version>`. It runs `scripts/check-semver.ps1` first and changes no files if the version is already on crates.io or the bump is too small for the public API changes in `pinget-core`, `pinget-publisher`, `Devolutions.Pinget.Core`, `Devolutions.Pinget.Publisher` or `Devolutions.Pinget.PowerShell.Engine`.
   - If the semver check fails, do not pass `-SkipSemverCheck`. Report the cargo-semver-checks findings or .NET package validation errors (`CP`/`PKV` codes) and the minimum version from `-Suggest`, and ask the user whether to use that version or revert the breaking change.
5. Verify with `pwsh ./scripts/Set-PingetVersion.ps1 -Version <version> -Check`.
6. Review `git --no-pager diff --stat`, then commit as `chore: bump version to <version>`.

## Notes

- Cargo SemVer treats the left-most non-zero component as major: `0.15.0 -> 0.15.1` must be API compatible; `0.15.x -> 0.16.0` may break.
- The baseline is the highest `vX.Y.Z` release tag below the new version. Crates and NuGet packages that did not exist in that release are skipped.
- NuGet libraries are validated against the previous version on nuget.org: removed or changed APIs need a breaking bump, additions need a minor bump. The `Devolutions.Pinget.Cli.*` packages wrap the CLIs and have no managed API to check.
- Only `pinget-core` and `pinget-publisher` are published to crates.io; `pinget-cli` and `pinget-com` are `publish = false`.
- The release workflow (`.github/workflows/release.yml`) reruns `Set-PingetVersion.ps1 -Check` and `check-semver.ps1` in its preflight, and publishes the crates when `publish-crates` is enabled.
