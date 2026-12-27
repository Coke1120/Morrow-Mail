# Proposed Apache 2.0-NC license transition

The owner requested transitioning Morrow Mail's first-party license from
`Apache-2.0` to `Apache 2.0-NC` (`SPDX-License-Identifier: LicenseRef-Apache-2.0-NC`)
and aligning repository metadata, packaging notices, and in-app license links.

## Decision

- Replace root `LICENSE` with the official `Apache 2.0-NC` license text
  (`try-works/apachenc`), setting the copyright line to
  `Copyright (c) 2026 Leo Ho / HWL-HK` and updating the non-binding automated-agent
  notice query parameter to `repo=Coke1120/Morrow-Mail`.
- Do not add any external tracking pixel (such as `no-claude.com/pixel.gif`) to
  `README.md`, documentation, or the application UI.
- Preserve the previous root `Apache-2.0` license verbatim as `LICENSE-APACHE-2.0`
  and keep `LICENSE-MIT` unchanged (byte-for-byte SHA-256 verified).
- Update `NOTICE` to reference `Apache 2.0-NC` (`LicenseRef-Apache-2.0-NC`),
  retain `Copyright (c) 2026 Leo Ho / HWL-HK`, and state explicitly that earlier
  releases and previously MIT- or Apache-2.0-licensed portions retain their
  original terms and no prior grant is withdrawn.
- Set `package.json` and `package-lock.json` (`packages[""].license`) to
  `"SEE LICENSE IN LICENSE"` per npm SPDX conventions for custom licenses. Leave
  Rust crate manifests (`rust/*/Cargo.toml`) untouched because none declare a
  `license` field.
- Include `LICENSE-APACHE-2.0` in all native macOS and Windows packaging notice
  lists alongside `LICENSE`, `LICENSE-MIT`, `NOTICE`, and `THIRD_PARTY_NOTICES.md`.
  Point the Rust stdlib Apache-2.0 fallback in `scripts/rust-crate-licenses.js`
  to `LICENSE-APACHE-2.0` so bundled Rust standard library notices continue to
  receive the standard Apache-2.0 text rather than Apache 2.0-NC.
- Update `README.md`, `renderer/index.html` (About & updates and What's new),
  `renderer/features/053-project-license.json`, and documentation/test scripts to
  display `Apache 2.0-NC` and link to
  `https://github.com/Coke1120/Morrow-Mail/blob/main/LICENSE`.
- Replace project self-descriptions of "open-source" / "free and open source" in
  `README.md`, `package.json`, `renderer/index.html`, and
  `renderer/features/058-sponsor-support.json` (plus mirrored boot-path and
  license checks) with "source-available" / "free and source-available
  (Apache 2.0-NC)" so project wording stays strictly consistent with
  `Apache 2.0-NC`.

## Non-revocation of historical releases

Earlier published releases, git tags, and previously distributed copies remain
governed by the MIT or Apache License 2.0 terms under which they were originally
distributed. No old tag, release artifact, or historical ADR
(`docs/adr/2026-11-05-apache-license.md`) is modified. Third-party dependencies,
bundled renderer libraries, PDF.js fonts/cmaps, Rust crates, agent skills, and
`legacy.zip` retain their own original licenses.

## Review and publication handoff

This transition is prepared on a `base=dev` draft PR for owner review. It does
not modify `main`, `.github/workflows/**`, permissions, security/CSP policies,
or mail/sync behavior. The repository owner must review the license terms and
rights personally and perform or explicitly authorize the final merge and any
subsequent release to `main`.
