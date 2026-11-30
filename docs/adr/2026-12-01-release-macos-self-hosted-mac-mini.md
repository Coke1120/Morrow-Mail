# Mac mini for macOS releases

Supersedes [Standard GitHub-hosted macOS release runner](2026-11-02-release-macos-github-hosted.md).

## Decision

The `v1.0.4` macOS job was cancelled twice after 15 minutes in the `macos-15`
queue without an assigned runner. Select the repository's Apple Silicon Mac mini
for the macOS release job using `[self-hosted, macOS, ARM64, mac-mini]`.
[Release run and attempts](https://github.com/Coke1120/Morrow-Mail/actions/runs/46448646160)

The job uses Node 20 and validates the native ARM64 architecture. It reuses an
importable copy of setuptools and installs it only when the import fails. The
macOS and Windows builds run independently, and publication still waits for
both verified artifact sets. The existing ad hoc signer, strict ZIP verification,
signed update manifest and artifact names remain in use.

## Public repository boundary

The release workflow accepts `v*` tag pushes and manual dispatch. Release
preflight checks that the selected ref is `main` or the matching version tag
before dependency installation and signing. Pull requests run the regular CI
and the secret-free `macos-release-check` on GitHub-hosted runners. The preflight
test checks the release event list and runner labels and guards both hosted
workflows from using the Mac mini.

Runner labels route jobs. A persistent runner relies on maintainers controlling
which workflow code may run on it. Review changes to workflow triggers, runner
selection and fork approvals with that trust boundary in mind.
[GitHub guidance on self-hosted runner security](https://docs.github.com/en/actions/reference/security/secure-use#hardening-for-self-hosted-runners)

## Validation

Run the release preflight and publication tests and the startup shard. On Apple
Silicon, build with Node 20 and `CSC_IDENTITY_AUTO_DISCOVERY=false`
`CSC_FOR_PULL_REQUEST=true` using `npm run dist:mac -- --arm64 --publish never`.
Verify the extracted archive with `node scripts/verify-release-macos.js`. This
local build exercises packaging and integrity with the keyless ad hoc signer.
