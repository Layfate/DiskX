# Releases: cutting one, and verifying one

## What a release contains

Each release on GitHub has:

| File | Contents |
| --- | --- |
| `diskora_<v>_amd64.deb`, `diskora-agent_<v>_amd64.deb` | The packages ([upgrade.md](upgrade.md)) |
| `diskora-<v>-x86_64-linux.tar.gz` | Binaries, systemd units, example configs, dashboard, docs and migrations, for other systemd distributions |
| `diskora-<v>-source.tar.gz` | The source at the tag |
| `diskora-<v>-THIRD-PARTY-NOTICES.md` | Every third-party Rust crate and JavaScript package in the binaries and dashboard, with its licence and licence texts |
| `diskora-<v>-*.cdx.json` | CycloneDX SBOMs: one per Rust binary crate, one for the dashboard |
| `SHA256SUMS` | SHA-256 of every file above |
| `SHA256SUMS.sigstore.json` | A Sigstore signature bundle for `SHA256SUMS` |

The build also records SLSA build provenance for every file as a GitHub
artifact attestation.

Pre-releases are `vX.Y.Z-beta.N` and `vX.Y.Z-rc.N`. Their Debian versions
use `~`, so `1.0.0~rc.1` sorts before `1.0.0`.

## Verifying a download

```sh
sha256sum --ignore-missing -c SHA256SUMS

cosign verify-blob --bundle SHA256SUMS.sigstore.json \
  --certificate-identity "https://github.com/Layfate/diskora/.github/workflows/release.yml@refs/tags/v1.0.0" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  SHA256SUMS

gh attestation verify diskora_1.0.0_amd64.deb --repo Layfate/diskora
```

The signature proves that `SHA256SUMS` was produced by this repository's
release workflow, running for that tag. The checksums then cover every
file. Nothing is signed with a long-lived key, so there is no key to leak
or rotate.

## Cutting a release

The release gates ([plan](../Diskora_IMPLEMENTATION_PLAN.md#production-release))
come first. A tag is not a way to skip them.

1. On `main`, with CI green:
   - Set `version` in `[workspace.package]` of `Cargo.toml` (and
     `Cargo.lock`, with `cargo update -w`).
   - Move the `[Unreleased]` entries in `CHANGELOG.md` under a new
     `## [X.Y.Z] - <date>` heading.
   - Update `SECURITY.md`'s supported versions if the major or minor
     version changed.
2. Create a **signed, annotated** tag and push it:

   ```sh
   git tag -s vX.Y.Z -m "Diskora X.Y.Z"
   git push origin vX.Y.Z
   ```

3. `.github/workflows/release.yml` then:
   - checks that the tag matches the workspace version and that GitHub
     verifies its signature,
   - runs fmt, clippy, tests and the dashboard checks,
   - builds and assembles everything with `packaging/release.sh` (which
     CI also runs on every change, unsigned),
   - signs `SHA256SUMS` with Sigstore and attests provenance, and
   - opens a **draft** release with the CHANGELOG section as its text.
4. Check the draft: the files, the checksums, a
   [verification](#verifying-a-download), and an install of the `.deb` on
   a disposable machine. Then publish it.

Keyless signing writes the repository's identity to the public Sigstore
transparency log, and artifact attestations need a public repository on
this plan. The workflow therefore refuses to sign from a private
repository and never publishes an unsigned release. Before the first
public release, review the project name's availability and the
distribution permissions (a stable-gate item), then make the repository
public.

A manual run of the workflow (`workflow_dispatch`) is a dry run. It builds
everything, but does not sign or create a release.
