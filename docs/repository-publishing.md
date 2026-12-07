# Publishing a static WinGet source

Pinget's repository publisher converts Windows WinGet YAML manifests into a v2
`Microsoft.PreIndexed.Package` source. The Rust `pinget-publisher` crate and
the .NET `Devolutions.Pinget.Publisher` library expose the same workflow through
their respective `pinget repository` commands.

For embedding, use the `Pinget.Publisher` namespace in .NET. The publisher
library is separate from the client `Devolutions.Pinget.Core` package.

This is publishing tooling, not a server. Clients need an ordinary static HTTPS
host, not a REST service, Git checkout or access to the build-state database.
Installer binaries can remain at their immutable vendor or internal storage
URLs; the build does not download or execute them.

## Requirements

- Standard Windows WinGet manifests, either singleton or complete multifile
  sets (version, installer, default locale and optional additional locales).
- Separate directories for inputs, publisher state and published files.
  Do not put one inside another or use symlinks/reparse points in them.
- Built-in code signing and verification are bundled in-process — no external
  tool installation is required for portable signing (PFX, portable certificate
  store, Azure Key Vault, or Azure Artifact Signing) or verification:
  - C# uses `Devolutions.Psign.Signing` `0.10.0` for signing (in
    `Devolutions.Pinget.Publisher`) and `Devolutions.Psign.Core` `0.10.0` for
    verification.
  - Rust uses `psign-signing` `0.10.0` for signing (in `pinget-publisher`) and
    `psign-core` `0.10.0` for verification.
  - `repository doctor` reports both built-in signing and signature
    verification as available without installing `psign-tool`. The legacy
    `--psign-tool` option is accepted but ignored.
- External signing in a separate step remains fully supported via
  [`psign-tool`](https://github.com/Devolutions/psign) **0.8.2 or later**
  (`dotnet tool install -g Devolutions.Psign.Tool`) or another Authenticode
  MSIX signer — for example when signing in an isolated job or using Windows
  native CryptoAPI (`psign-tool --mode windows sign`) or HSM/PKCS#11. The
  Windows SDK (`makeappx.exe`, `signtool.exe`) is not used.
- A code-signing certificate or cloud signing profile (PFX, portable cert
  store, Azure Artifact Signing, Azure Key Vault, or HSM), and a publisher
  distinguished name matching that certificate's subject.

Build, package, verify, status, diff and publish run on Windows, macOS and
Linux. Windows uses the native Windows Compression API for MSZIP output;
macOS and Linux use a portable raw-deflate encoder with the same WinGet v2
MSZIP framing. The resulting sidecars are readable by the existing client
decoder, and both publishers' portable outputs have also been decoded by the
Windows Compression API across Linux and macOS x64/arm64. The encoders reject
empty input and payloads over 64 MiB. A missing verification tool or unsigned
MSIX fails `publish` unless `--unsigned-development` is explicitly passed.

## Build, package, sign and publish

Use the Rust or .NET CLI, not both at once against the same state directory.
The directories below are siblings, outside the input manifest tree:

```powershell
pinget repository doctor
pinget repository build --input .\manifests --state .\publisher-state
pinget repository diff --input .\manifests --state .\publisher-state --output json
pinget repository status --state .\publisher-state --output json
pinget repository verify --state .\publisher-state
```

`--manifests` is an alias for `--input`. `--output` retains its existing meaning
of `text`, `json` or `yaml`; it is not a directory option. `diff` compares raw
input content with the last successful build. Publication is a separate state
transition. Inspection commands do not create missing state.

Builds produce immutable snapshots, not a mutable directory that publication
rescans later. The build identifier is derived from the sorted input inventory
and publisher-format version. A failed build must not replace the previous
successful snapshot. The build-state database is private publisher bookkeeping:
never host it or substitute it for `Public/index.db`.

Each package version produces one merged manifest and one version-data record.
The default locale remains the main manifest; additional locales are retained
under `Localization`, not exposed as duplicate package versions.

The state and snapshots record `artifactFormatVersion=2`. Older publisher
state is rejected without automatic migration; use a new state directory
rather than editing its schema markers. Existing version-1 destination
ownership records can still be verified and updated through normal publication.

Earlier portable MSZIP writers could produce sidecars with invalid Windows
headers or oversized blocks. A snapshot containing those sidecars is rejected
without modification; rebuild from the same inputs with a fresh `--state`
directory. Build IDs are based on inputs, so a rebuilt index can have the same
build ID but different bytes. If its index differs from the published index,
use a higher four-part source package version; same-version reuse requires the
same build ID, index hash, and signing mode. Retain the old published
hash-addressed files for clients with cached indexes.

State lives in `publisher.db`. Each snapshot is under `builds\<buildId>`,
with `snapshot.json`, `Public\index.db` and hosted files under
`feed\manifests` and `feed\packages`. Use `--build <buildId>` with `package`,
`publish` or state verification to select a snapshot other than the latest.

You can package, sign and publish either **in one built-in step** (no external
`psign-tool` required) or **with a separate external signing step** (for
isolated signing jobs, HSM/PKCS#11, or Windows native CryptoAPI). All built-in
signing options, aliases, environment variables (`PSIGN_TOOL_MODE`,
`PSIGN_CERT_STORE`, `AZURE_TENANT_ID`, `AZURE_CLIENT_ID`,
`AZURE_CLIENT_SECRET`, `AZURE_FEDERATED_TOKEN_FILE`,
`AZURE_MANAGED_IDENTITY_CLIENT_ID`, `PSIGN_CODESIGNING_IMDS_ENDPOINT`), and
`@response.rsp` response files match `psign-tool sign`.

### Option 1: Built-in single-step signing and publishing (no `psign-tool` needed)

Pass `--name`, `--publisher`, `--version` and your `psign-tool`-compatible
signing options directly to `pinget repository publish` (without `--msix`):

```powershell
# Azure Artifact Signing (managed identity, workload identity, or service principal)
pinget repository publish --state .\publisher-state --destination .\public `
    --name Pinget.InternalSource --publisher 'CN=Example Source Publisher' --version 1.0.0.0 `
    --artifact-signing-endpoint https://wus2.codesigning.azure.net `
    --artifact-signing-account-name <account> `
    --artifact-signing-profile-name <profile> `
    --artifact-signing-managed-identity `
    --digest sha256 `
    --timestamp-url http://timestamp.acs.microsoft.com --timestamp-digest sha256

# Azure Key Vault (flags or AZURE_TENANT_ID / AZURE_CLIENT_ID / AZURE_CLIENT_SECRET)
pinget repository publish --state .\publisher-state --destination .\public `
    --name Pinget.InternalSource --publisher 'CN=Example Source Publisher' --version 1.0.0.0 `
    --azure-key-vault-url https://<vault>.vault.azure.net `
    --azure-key-vault-certificate <cert-name> `
    --azure-key-vault-managed-identity `
    --digest sha256 `
    --timestamp-url <tsa-url> --timestamp-digest sha256

# Local/CI PFX via a private @response.rsp file so the password stays off the command line
pinget repository publish --state .\publisher-state --destination .\public `
    --name Pinget.InternalSource --publisher 'CN=Example Source Publisher' --version 1.0.0.0 `
    @.\secrets\sign.rsp
```

You can also pass the same signing options to `pinget repository package` to
emit a signed MSIX directly, or run `pinget repository sign [options] <file>`
as a standalone in-process equivalent to `psign-tool sign`, or pass an unsigned
`--msix` together with signing options to `pinget repository publish` (the
staged copy is signed without modifying the input `--msix`).

### Option 2: Separate external signing step (`psign-tool` or another signer)

First, emit an unsigned `source2.msix` outside both `--state` and
`--destination`. Passing `--destination` to `package` pre-validates destination
ownership and version ordering before you invoke an external signer:

```powershell
pinget repository package --state .\publisher-state --destination .\public `
    --name Pinget.InternalSource --publisher 'CN=Example Source Publisher' `
    --version 1.0.0.0 --msix .\staged\source2.msix
```

The source package version is an explicit **four-component MSIX version**,
separate from any application version. Keep the source identity and publisher
stable, and increase the source version on each changed publication.

Next, sign `.\staged\source2.msix` externally with `psign-tool`:

```powershell
# Option A: Azure Artifact Signing (managed identity, workload identity, or service principal)
psign-tool --mode portable sign `
    --artifact-signing-endpoint https://wus2.codesigning.azure.net `
    --artifact-signing-account-name <account> `
    --artifact-signing-profile-name <profile> `
    --artifact-signing-managed-identity `
    --digest sha256 `
    --timestamp-url http://timestamp.acs.microsoft.com --timestamp-digest sha256 `
    .\staged\source2.msix

# Option B: Azure Key Vault
psign-tool --mode portable sign `
    --azure-key-vault-url https://<vault>.vault.azure.net `
    --azure-key-vault-certificate <cert-name> `
    --azure-key-vault-managed-identity `
    --digest sha256 `
    --timestamp-url <tsa-url> --timestamp-digest sha256 `
    .\staged\source2.msix

# Option C: Local/CI PFX via a private @response.rsp file so the password stays off the command line
psign-tool @.\secrets\sign.rsp
```

Finally, promote the signed MSIX and snapshot artifacts:

```powershell
pinget repository publish --state .\publisher-state --destination .\public `
    --msix .\staged\source2.msix

pinget repository verify --destination .\public
```

For local format development only, skip signing and pass
`--unsigned-development` to `publish` (with either `--msix` or
`--name`/`--publisher`/`--version`; `publish` rejects signed packages and
signing options when `--unsigned-development` is set). This is not a production
trust configuration. The publisher does not install certificates, configure
WinGet source trust or change the caller's sources.

Before promoting `source2.msix`, `publish` stages a private copy of `--msix`,
verifies that `Public/index.db` matches the snapshot, validates the canonical
`AppxManifest.xml` identity and version, and (unless `--unsigned-development`
is passed) runs read-only psign library checks on the package digests, signer
certificate subject (`Identity/@Publisher`), Code Signing usage and root trust.
On Windows the root must be trusted by the machine, like `signtool verify /pa`;
on Linux and macOS the operating-system CA roots are used with psign's portable
chain policy (not Windows Authenticode policy). Pinget does not bootstrap trust
by downloading an unauthenticated AuthRoot list. For a private
or self-signed root, pass its certificate with `--trusted-ca` (repeatable) to
`publish` and `verify --destination`.

## Host the result

Copy the **entire published directory**, maintaining relative paths:

| Published file | Purpose |
| --- | --- |
| `source2.msix` / `brew.msix` | Signed source package containing `Public/index.db` |
| `manifests/<sha256>.yaml` | Merged manifest bytes referenced by version data |
| `packages/<id>/<hash-prefix>/versionData.mszyml` | Compressed version metadata referenced by the index |
| `bottles/<sha256>.tar.gz` | Unchanged Homebrew bottle bytes, present only in Homebrew snapshots |

The builder records a `windows` or `homebrew` profile in each immutable
snapshot. A snapshot is Homebrew-only when its manifests use the
`Pinget.Homebrew.*` ID namespace, `Pinget.Homebrew` extension, or
`homebrew-bottle` installer type; mixing Homebrew and ordinary Windows
packages in one snapshot is rejected. For the Homebrew profile, `repository
package --msix` and the signed input to `repository publish --msix` must be
named `brew.msix`; the publisher selects that root name from the snapshot
profile. The ownership marker records the profile and root name, and recovery
verifies both. Older snapshots and ownership markers without a profile field
continue to mean `windows` / `source2.msix`. The `Pinget.PreIndexed.Homebrew`
client source consumes only `brew.msix` and verifies it before cache
activation. Both clients have consumed a signed real-bottle source on Linux;
platform acceptance and the native compatibility limits are documented in
[Homebrew static source](homebrew-static-source.md).

A static website, reverse proxy, object-storage HTTPS endpoint or CDN can serve
these files. Enable `GET` and `HEAD`; retain `ETag`/`Last-Modified` metadata and
conditional requests. Ensure the host serves `.msix`, `.mszyml` and `.yaml`
rather than rejecting unknown extensions or rewriting them to a website page.
Use `application/octet-stream` when no more specific type is configured.
Range requests for large source packages are useful. Apply the same cache
policy to whichever root package name is selected.

Use a short cache lifetime or revalidation for the selected root MSIX.
Hash-addressed manifests, sidecars, and bottle archives may be cached for a
long time. A CDN must not serve a new root package before its referenced
objects are readable through that CDN.

The local publisher promotes new immutable metadata **before** replacing
`source2.msix`. A later cloud upload is a separate operation: upload new
manifests and sidecars first, verify availability, then replace the root MSIX
last. A recursive sync does not inherently preserve that ordering.

Keep old hash-addressed metadata for clients holding cached indexes. There is
no automatic garbage collection. Do not overwrite an existing content path
with different bytes, delete a destination marker, or mix unrelated website
content into a publisher-owned destination.

## Configure clients and trust

Distribute the public certificate/chain through your normal endpoint-management
process before registering the source. Never distribute the PFX/private key.
A source-signing certificate and the HTTPS server certificate have different
jobs: MSIX signing authenticates source metadata; HTTPS authenticates transport.
Installer hashes and installer Authenticode checks remain separate.

Use a certificate chain trusted by your endpoints. A self-signed development
certificate requires an explicit trust decision in an isolated test machine;
do not add a test root certificate to production machines as a shortcut.

Register the **base URL**, not the build-state directory or a direct MSIX URL:

```powershell
winget source add --name InternalApps --arg https://packages.example.com/apps `
    --type Microsoft.PreIndexed.Package
winget source update --name InternalApps
winget search --source InternalApps
winget show --id Example.App --exact --source InternalApps
```

### Pinning static source code-signing certificates in Pinget

Pinget static MSIX sources (`Microsoft.PreIndexed.Package` and
`Pinget.PreIndexed.Homebrew`) support pinning the MSIX code-signing identity
either by **certificate thumbprint** (SHA-256 or SHA-1) or by **Azure Artifact
Signing publisher ID** (durable across 72-hour Artifact Signing certificate
rotations). You can also auto-pin on `source add`:

```powershell
# Automatically download, trust-verify, and pin the source MSIX signer
# (pins the Azure Artifact Signing publisher ID when present, otherwise leaf SHA-256 thumbprint)
pinget source add InternalApps https://packages.example.com/apps --auto-pin

# Pin explicitly by Azure Artifact Signing publisher ID (Public Trust uses embedded Microsoft Identity Verification Root CA 2020 + timestamp)
pinget source add InternalApps https://packages.example.com/apps `
    --artifact-signing-publisher-id 285218949.549339218.252840042.443064405

# Pin explicitly by leaf certificate SHA-256 (or SHA-1) thumbprint (repeatable for rotation)
pinget source add InternalApps https://packages.example.com/apps `
    --cert-thumbprint 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef

# Private CA / isolated test feed: supply --trusted-ca for both HTTPS TLS and MSIX signing chain
pinget source add InternalApps https://packages.example.com/apps `
    --trusted-ca .\root-ca.cer --auto-pin

# Update or clear signing pins on an existing source (clears cached ETag/LastModified/SourceVersion)
pinget source edit --name InternalApps --auto-pin
pinget source edit --name InternalApps --clear-signing-pins
```

In PowerShell, `Add-PingetSource` exposes `-CertThumbprint`,
`-ArtifactSigningPublisherId`, `-AutoPin`, `-Publisher`, and `-TrustedCa`, and
`Get-PingetSource` reports `CertThumbprints` and `ArtifactSigningPublisherIds`.
`pinget source export` includes configured pin fields on pinned sources.

The publishing commands never run these client commands automatically.
Hosting authentication and endpoint credentials are the host/client's concern:
this publisher does not add a secret store, token broker or authenticated
REST-source protocol.

## Vendor static feed workflow (`pinget` + `psign`)

To publish a vendor-owned static WinGet source alongside `microsoft/winget-pkgs`
(including open pull requests that have not merged upstream yet), use the
PowerShell 7.4+ helper scripts under `scripts\`:

1. **Sync merged + pending manifests** (`scripts\Sync-WinGetManifests.ps1`):
   sparse-clones a manifest subtree (default `manifests/d/Devolutions`) from
   `microsoft/winget-pkgs` and applies open pull requests authored by the
   vendor bot (`devolutionsbot` by default) via 3-way git merge (`git apply
   --index --3way`), preserving renames and refusing stale/conflicting hunks.
2. **Build, package, sign and publish the static site** (`scripts\Build-DevolutionsStaticFeed.ps1`):
   runs `pinget repository build`, `pinget repository verify`, `pinget
   repository package`, external `psign-tool` signing (either from PFX /
   `-GenerateTestPki` or custom `-PsignSignArguments` for Azure Artifact Signing,
   Azure Key Vault or `@sign.rsp`), and `pinget repository publish --msix`.
   When `-PackageVersion` is omitted, it starts at `1.0.0.0`, reuses the
   existing version for unchanged snapshots, and increments the 4-part AppX
   version automatically when build content changes. In isolated test
   environments, pass `-GenerateTestPki` to mint a disposable 2-tier PKI
   (`root-ca.cer`, `codesign.pfx`, and `tls-server.pfx`) via `psign-tool
   portable generate-root-ca`, `issue-code-signing-cert` and
   `issue-tls-server-cert` (`root-ca.pfx` is deleted immediately), then verify
   `source2.msix` against `--trusted-ca root-ca.cer` without altering the build
   machine's certificate store. Never export or trust `-GenerateTestPki`
   material outside an isolated test machine.
3. **Serve over HTTPS in a test environment** (`scripts\Serve-StaticFeed.ps1`):
   serves the published directory concurrently over TLS (default unprivileged
   port `8443`; pass `-Port 443` when elevated) with `GET`/`HEAD`, `ETag` (`304
   Not Modified`), single-range `206 Partial Content` / `416 Range Not
   Satisfiable`, `Cache-Control` (`no-cache` for `source2.msix`, immutable
   caching for hashed manifests/sidecars), dotfile blocking, and transient TLS
   key cleanup on exit. In an isolated test VM, import only `root-ca.cer` into
   `Cert:\LocalMachine\Root` to trust both HTTPS transport and `source2.msix`
   `AppxSip` / `WinVerifyTrust` verification. In production, upload new
   `manifests/` and `packages/` objects to static HTTPS storage/CDN first, then
   promote `source2.msix` signed with the vendor's publicly trusted code-signing
   certificate.

```powershell
$env:STATIC_FEED_TLS_PASSWORD = '<random-test-secret>'
pwsh -NoLogo -NoProfile -File .\scripts\Build-DevolutionsStaticFeed.ps1 `
    -WorkspaceDirectory .\artifacts\devolutions-feed `
    -GenerateTestPki `
    -TlsPasswordEnvironmentVariable STATIC_FEED_TLS_PASSWORD `
    -TlsDnsNames @('winget.devolutions.test', 'localhost') `
    -TlsIpAddresses @('127.0.0.1')

pwsh -NoLogo -NoProfile -File .\scripts\Serve-StaticFeed.ps1 `
    -Root .\artifacts\devolutions-feed\site `
    -CertificatePath .\artifacts\devolutions-feed\pki\tls-server.pfx `
    -CertificatePasswordEnvironmentVariable STATIC_FEED_TLS_PASSWORD `
    -BindAddress 127.0.0.1 `
    -Port 8443
```

## CI and compatibility

In CI, persist the publisher state between runs if you want meaningful diffs,
but keep it separate from deployment output. Run `build`, inspect `diff`, run
`verify`, emit the unsigned MSIX with `package` using the next source version,
sign it with `psign-tool` in your protected signing step, and run `publish
--msix`. Upload to a staging location before index-last promotion. Restrict
signing credentials to trusted branches and protected deployment jobs; do not
expose them to pull-request code.

The manual [source-build workflow](../.github/workflows/repository-build.yml)
is a minimal unsigned build example: give it a repository-relative manifest
directory, and it uploads a verified snapshot for inspection. It does not sign,
register a source or deploy a feed. Add signing and index-last deployment only
in a protected job appropriate for your hosting environment.

The shared [format contract](../tests/publisher/contract.md) and independently
generated fixtures under `tests\publisher` record the compatibility baseline.
The initial full-index fixture was accepted by stock WinGet **1.29.380** in
Windows Sandbox for source add/update, search, show and hash-verified download.
That fixture result alone does not certify every publisher code path, older
client version, package manifest field, or signing toolchain.

Current production conformance also covers matching Rust/.NET build identities,
canonical manifest and sidecar bytes, logical SQLite records, reciprocal
state reopening and unsigned destination verification. Before the
artifact-format-v2 review hardening, signed output from both publishers
passed stock WinGet 1.29.380 acceptance, including source
add/update, search/show, hash-verified download, version bumps, package
addition/removal and retention of metadata for cached indexes. Both Pinget
readers consumed both publishers' 500-version feeds and selected `1.0.499`,
exercising multi-block MSZIP sidecars end to end. These results establish the
tested client/toolchain baseline, not universal compatibility with older
clients or every manifest field. Current artifact-format-v2 outputs passed
the local exact-byte comparison and independent SQLite/MSZIP checks.
Hardened signed outputs from both publishers also passed stock WinGet
**1.11.510** (App Installer **1.26.510.0**) on a disposable GitHub-hosted
Windows runner. That gate covers source add/update, search/show, multi-block
version data, hash-verified download, version bumps, package additions/removals
and cached-index metadata retention. It generates short-lived signing and TLS
credentials under runner temporary storage, then verifies temporary source and
certificate cleanup. No Sandbox or developer-host trust changes are needed.

Failure tests cover packaging/signing errors, update promotion rollback and
destination locking. The .NET publisher also has an end-to-end regression
for initial publication failure after metadata copying: a controlled MSIX
identity mismatch leaves the destination empty and no publication recorded,
then a valid retry succeeds. The Rust regression uses a private deterministic
post-copy callback to verify the copied artifact hashes, inject a failure,
assert complete cleanup and unchanged publication state, then verify a normal
retry. Rust still verifies the staged MSIX before copying metadata; the
public API adds no failure-injection option.

Stock-client acceptance and signature trust checks belong in a fresh Windows
Sandbox or an ephemeral Windows CI runner. They must not register test sources
or trust certificates in a developer's usual profile.

This feature does not define a cross-platform manifest format, macOS package
installation, managed script bundles, assignment policy, a REST source,
background enforcement or new PowerShell cmdlets.

Manifest ingestion accepts an explicit set of `ManifestVersion` values (`1.0.0`
through `1.12.0`, `1.28.0` and `1.31.0`) and checks required fields, document
roles and merged structure. These checks are not a replacement for full upstream
JSON-schema validation of every manifest property. Search normalization reuses
Pinget's existing normalizers; compatibility evidence covers the tested
fixtures, not every possible name or publisher string.

## Building and distributing the libraries

The reusable Rust crate is `rust\crates\pinget-publisher`; the .NET project is
`dotnet\src\Devolutions.Pinget.Publisher`. Both existing CLI packages include
the repository commands. The .NET library targets .NET 8 and .NET 10.

The Rust publisher depends on the matching core's normalization APIs. When
publishing crates, release the updated `pinget-core` before
`pinget-publisher`; building a packaged publisher against an older registry
core with the same version will not find those new APIs. The release workflow
publishes both crates in one `cargo publish` invocation, which orders
dependencies first. Use `scripts\Set-PingetVersion.ps1` to keep package
versions and dependency requirements synchronized; see
`.github\skills\bump-version\SKILL.md`.
