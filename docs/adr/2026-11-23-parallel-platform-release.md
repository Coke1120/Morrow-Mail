# Parallel platform release builds

## Decision

Windows and macOS build and stage in parallel on their native runners with
`contents: read`. Only the Ubuntu `publish` job has `contents: write`. It starts
after both builds succeed. All three jobs check out `github.sha` with credential
persistence disabled. The publisher uses Node 20 and installs dependencies from
the lockfile with `npm ci --ignore-scripts`.

The builds upload `release-windows-${{ github.run_attempt }}` and
`release-macos-${{ github.run_attempt }}` and export their `artifact_name` and
`run_attempt` job outputs. The publisher downloads
`needs.windows.outputs.artifact_name` and `needs.macos.outputs.artifact_name`
from the current workflow run into their respective staging directories. It
verifies both sets of provenance against the current commit, version, and
workflow run ID, and against each platform's reported `needs.<platform>.outputs.run_attempt`
(bounded at or below the current run attempt), checks the asset digests, update
feeds, and signed macOS manifest, then creates one draft. It promotes the draft
after verifying the uploaded assets. Release downloads use the
[stable filenames](2026-10-22-stable-release-asset-names.md).

## Recovery

An incomplete pair (missing platform artifact or mismatched run/commit/job-attempt
provenance) blocks publication. After a failed job, **Re-run failed jobs** preserves
the previously succeeded build job's `artifact_name` and `run_attempt` outputs
and re-runs only the failed job(s), while **Re-run all jobs** regenerates both
artifacts in the new attempt. An existing draft or published release for the tag
blocks publication and requires operator review.
