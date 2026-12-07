# Packaging & in-app updater

## UI

The packaged app boots the first-party renderer shipped in `renderer/` (see [INDEPENDENT_UI.md](INDEPENDENT_UI.md)). On the `rust` branch, the default desktop packagers (`npm run dist:mac` → `scripts/pack-native-macos.js` and `npm run dist:win` → `scripts/pack-native-windows.js`) output native Rust bundles directly to `dist/` with zero Node.js or Electron runtime dependencies and bundle `morrow-mcp-native`. The Electron packaging scripts (`pack:electron`, `dist:electron`, `dist:electron:mac`, `predist:electron:win`, `dist:electron:win`) and `build` configuration remain preserved in `package.json` as an explicit fallback (where `electron-builder` includes `renderer/` via `build.files`). An external `app.asar` is not required.

`build.files` includes the Apache 2.0 `LICENSE`, the unchanged earlier
`LICENSE-MIT`, `NOTICE`, and `THIRD_PARTY_NOTICES.md` inside `app.asar` on all
platforms. `npm ci` regenerates the bundled Motion/PDF.js license text from the
locked installed packages. Keep runtime dependency licenses in `node_modules`,
PDF font/character-map license files in `renderer/vendor/pdfjs`, and Electron's
own license and Chromium notices. `extraResources` copies those two files from
the installed native Electron distribution into `resources/licenses` (macOS:
`Contents/Resources/licenses`), because electron-builder removes the original
top-level copies on macOS. Use the native release runner for each platform so
the copied notices match its Electron build. Packaging must retain these files;
project metadata does not relicense those components. Validate an archive with
`node scripts/check-packaged-licenses.js /path/to/resources/app.asar`.

`MORROW_ASAR` is an optional override that loads an external `app.asar` instead. The app does not look for `resources/ui.asar` on its own. Do not commit an external asar.

## Windows packaging

The signed-updater workflow distributes ad hoc macOS artifacts with Ed25519 source authentication, without requiring Apple Developer Program membership. The legacy public root is bundled; `MORROW_UPDATE_SIGNING_KEY` must match it. Archive and strict bundle integrity failures block publication. Build-host Gatekeeper rejection is reported as requiring manual review, not converted into an execution approval or a publication blocker. Destination-Mac trust checks and user prompts still apply. See [signed update gates](SIGNED_UPDATES.md#release-workflow-gate).

Workflow: `.github/workflows/release.yml` (Actions tab → **release**). It runs on **Run workflow** and on a `v*` tag push. One run publishes Windows and an ad hoc signed macOS zip to the same GitHub release. Pull requests run the `ci` checks. Changes to the release workflow also run `macos-release-check`: a secret-free native ARM64 build and extracted-ZIP verification, with no publication or app launch.

1. For an authorized release, use a new stable `major.minor.patch` package version and reviewed source on `main`. The GitHub tag is `v` plus that version.
2. Actions → **release** → **Run workflow**, branch `main`.
3. The job runs `npm run check`, then unsigned Windows x64:

```bash
CSC_IDENTITY_AUTO_DISCOVERY=false npm run dist:win -- --publish never
```

`dist:win` is `node scripts/pack-native-windows.js` (outputting `Morrow-Mail-Setup.exe`, `Morrow-Mail-Setup.exe.blockmap`, `Morrow-Mail.exe`, and `latest.yml` to `dist/` by default; use `npm run dist:electron:win` for the Electron fallback `electron-builder --win nsis portable --x64`). `build.win.signAndEditExecutable` is `false`. Authenticode is not configured. SignPath Foundation signing is pending approval and is not in this workflow. See [Code signing policy](../CODE_SIGNING_POLICY.md) and [SIGNPATH.md](SIGNPATH.md).

That flag also skips electron-builder's own resource edit, which would leave the installed `Morrow Mail.exe` as Electron's icon and product name. `build.afterPack` (`scripts/windows-icon.js`) writes `build/icon.ico` and the Morrow Mail version strings into that exe after the pack, and does not sign it. The hook reopens the edited executable and verifies every icon image and product version, plus preservation of unrelated resources (including Electron's ASAR integrity record). The NSIS installer and uninstaller icons are the same `build/icon.ico`. The taskbar, desktop shortcut, and installed exe use the icon inside `Morrow Mail.exe`.

4. After both builds succeed, the final publisher uploads the NSIS setup exe, its `.blockmap`, the portable exe, `latest.yml`, the macOS ZIP/feed/blockmap, signed manifest pair and provenance records to a draft release. It verifies downloaded bytes before promotion. `latest.yml` remains the Windows electron-updater feed and names the NSIS setup; the portable exe is a no-install download.

Download filenames omit the package version. The GitHub release tag (`v` plus that version) isolates each copy, so a release does not also publish a versioned twin of the same bytes:

- Windows NSIS: `Morrow-Mail-Setup.exe`
- NSIS differential blockmap: `Morrow-Mail-Setup.exe.blockmap`
- Windows portable (manual download, not the in-app update): `Morrow-Mail.exe`
- macOS zip: `Morrow-Mail-arm64-mac.zip`
- macOS zip blockmap: `Morrow-Mail-arm64-mac.zip.blockmap`

`latest.yml` `path` and `files[0].url` are `Morrow-Mail-Setup.exe`. `latest-mac.yml` uses `Morrow-Mail-arm64-mac.zip`. Staging checks that those feed fields, the sha512, and the size match the staged file. electron-updater loads the blockmap by appending `.blockmap` to that filename. The version remains in the tag path (`/releases/download/vX.Y.Z/`). That path is what electron-updater rewrites when it asks the previous release for a blockmap, so differential updates keep working once both releases use these names. The first Windows update from a release that still published `Morrow-Mail-Setup-X.Y.Z.exe` falls back to a full download when the older blockmap name is absent. The installed Windows program is still `Morrow Mail.exe`; only the downloadable setup and portable names are stable.

The signed macOS manifest URL is `https://github.com/Coke1120/Morrow-Mail/releases/download/vX.Y.Z/Morrow-Mail-arm64-mac.zip`. A Mac build whose verifier still requires `Morrow-Mail-X.Y.Z-arm64-mac.zip` rejects that manifest. Those installs need one manual download of the first stable-name release. Later macOS updates use the stable zip. Windows reads the setup name from `latest.yml` and does not need that manual step.

The final publisher binds a new release tag to the exact workflow source SHA, after both platform artifacts pass validation.

The release body includes the matching `shared/changelog.js` entry and, when present, `docs/releases/v<version>.md`. Keep version-specific rollout prerequisites and validation limits in that file so they reach GitHub Releases as well as the source docs. See [v0.4.4 Compact Local Folders actions](releases/v0.4.4.md), [v0.4.3 Local Folders, MBOX import and Case Timeline](releases/v0.4.3.md), [v0.4.2 Mail review, Brain refresh and reading fixes](releases/v0.4.2.md), [v0.4.1 Settings, Timeline and mail indicators](releases/v0.4.1.md), [v0.4 Maintenance rebuild](releases/v0.4.0.md), [v0.3.25 Accounts, folder chips and sidebar icons](releases/v0.3.25.md), [v0.3.24 Timeline sheet and subject reply/forward icons](releases/v0.3.24.md), [v0.3.23 Timeline and Gmail/Outlook connection recovery](releases/v0.3.23.md), [v0.3.22 Mail layouts, columns, Summary and shortcut targeting](releases/v0.3.22.md), [v0.3.21 New-mail notifications, connection renewal, Hermes webhooks and updater fixes](releases/v0.3.21.md), [v0.3.20 Setup guide, mail layout and scoped Bot actions](releases/v0.3.20.md), [v0.3.19 Undo confirmation and first-use startup sequencing](releases/v0.3.19.md), [v0.3.18 Mail columns and Google first-use setup](releases/v0.3.18.md), [v0.3.17 Responsive attachment ZIP preparation and folder refresh](releases/v0.3.17.md), [v0.3.16 Bounded residual mail work, bot delete/halt, and category read feedback](releases/v0.3.16.md), [v0.3.15 All Account OOO, startup phases, and runtime >10k search/paging](releases/v0.3.15.md), [v0.3.14 Hermes Agent, proactive halt, and Undo/overnight retain](releases/v0.3.14.md), [v0.3.13 Sponsor links, P2 Undo/signature/Outbox/overnight, and Learned recoveries](releases/v0.3.13.md), [v0.3.12 Bounded mail work, folders/labels, unread chip and bulk Undo](releases/v0.3.12.md), [v0.3.11 Signatures by identity, status Undo session, Outbox and Outlook fixes](releases/v0.3.11.md), [v0.3.10 Learned follow-ups, Undo details, and Astra page fixes](releases/v0.3.10.md), [v0.3.9 All Account Mail section, reader date, Agent cards, and Learned triage](releases/v0.3.9.md), [v0.3.8 Unread hold, recipient suggestions, and Agent todos](releases/v0.3.8.md), [v0.3.7 Outbox, Sync tooltip, and mail read fixes](releases/v0.3.7.md), [v0.3.6 Compose settings and From switch](releases/v0.3.6.md), [v0.3.5 AI permission and Gmail read pacing](releases/v0.3.5.md), [v0.3.4 Gmail sync error diagnostics](releases/v0.3.4.md), [v0.3.3 Google sign-in and mail responsiveness](releases/v0.3.3.md), [v0.3.2 Settings AI permission controls](releases/v0.3.2.md), [v0.3.1 draft, send, reply, charset and calendar fixes](releases/v0.3.1.md), [v0.3.0 sender identities and attachment transfers](releases/v0.3.0.md) and [v0.2.39 Gmail/consent rollout](releases/v0.2.39.md). The unpublished v0.2.40 preparation was superseded by v0.3.0; publication does not verify the real Google project's API/Console/verification state.

A version tag must match the stable package version and exact source commit. Existing releases are rejected without overwriting assets.

Same unsigned build on a dev machine, without uploading:

On Windows, install the official Rust toolchain (including the `x86_64-pc-windows-msvc` target), the MSVC build tools, and NSIS. `npm run dist:win` (`scripts/pack-native-windows.js`) compiles the native Windows Rust desktop launcher (`morrow-desktop-windows.exe` packaged as `Morrow Mail.exe`), helper binaries, and `morrow-mcp-native.exe`, embedding Crate and Rust standard library notices under `licenses/`. For the Electron fallback (`npm run dist:electron:win`), `predist:electron:win` (`scripts/stage-rust-helpers-windows.js`) builds the EML header, MBOX line scanner, mboxrd export framing, Outlook Calendar date and MIME decode helpers with their Cargo lockfiles and stages them with Rust standard library notices under `resources/morrow-rust/`.
The original license and notice files for each compiled third-party crate, together with its `package-license.txt`, are under `resources/morrow-rust/crate-licenses/<name>-<version>/`.

In packaged Windows Electron, Local Folders uses the bundled scanner for MBOX import and export verification, and the framing helper for export. Set `MORROW_MBOX_SCAN` or `MORROW_RUST_MBOXRD_FRAME` to an absolute path to select an explicit helper. An empty or relative value, an absent helper or a helper failure uses the JavaScript path.

Outlook Calendar uses JavaScript by default. To try the bundled date helper, set `MORROW_RUST_CALENDAR_DATES` to the absolute path of `resources/morrow-rust/morrow-calendar-dates.exe` inside the installation before starting Morrow Mail. A missing or failed helper falls back to JavaScript.

```powershell
npm ci
$env:CSC_IDENTITY_AUTO_DISCOVERY = "false"
npm run dist:win -- --publish never
```

Artifacts land in `dist/` (`latest.yml`, `Morrow-Mail-Setup.exe`, `Morrow-Mail-Setup.exe.blockmap`, `Morrow-Mail.exe`).

On Linux, the NSIS uninstaller step needs Wine, including `wine32:i386`. The release job runs on `windows-2022` and does not use Wine.

The publisher stages a draft, uploads both platform sets and verifies downloaded bytes before promotion. Failed drafts require review; automatic reruns do not overwrite them.

## macOS

The same **release** workflow runs on the standard GitHub-hosted ARM64 `macos-15` runner after Windows and publishes an ad hoc signed zip plus `latest-mac.yml`. Both the release and its PR packaging check use Node 20, assert a native ARM64 toolchain, and install setuptools for the existing node-gyp dependency. The [standard hosted runner documentation](https://docs.github.com/en/actions/reference/runners/github-hosted-runners) lists this label as ARM64 and makes standard public-repository compute free and unlimited. This does not cover paid larger runners or separately billed storage. See the [runner decision](adr/2026-11-02-release-macos-github-hosted.md).

The PR packaging step alone sets `CSC_FOR_PULL_REQUEST=true` so electron-builder invokes the existing ad hoc signer instead of skipping it for a PR. Identity discovery stays disabled; the job receives no signing credentials. Its extracted ZIP must pass the same integrity checks as the release.

`build.mac.sign` invokes `scripts/sign-macos.js` after bundle/resource edits and before ZIP creation. The existing `@electron/osx-sign` dependency signs nested code inside-out with identity `-`, then seals the outer app. A failing `codesign --verify --deep --strict` aborts packaging before upload. No Apple certificate or provisioning profile is used; notarization is explicitly disabled. The separate Ed25519 manifest requires the approved release signing secret and does not establish Gatekeeper trust.

Previously `mac.identity: null` made electron-builder 25.1.8 return before signing, leaving the modified Electron bundle without a fresh resource seal. The official v0.2.3 ARM64 ZIP was reported to fail verification with `code has no resources but signature indicates they must be present` on macOS. A GitHub-matching ZIP hash does not establish signature validity.

Ad hoc signing provides local integrity only. It is **not Developer ID signing or notarization**, and does not establish Gatekeeper trust. Do not remove quarantine or disable protections to validate this change.

The macOS pack hook builds `morrow-mime-decode` for the bundle architecture with Cargo and includes it and the Rust standard library notices under `Contents/Resources/morrow-rust/` before signing. Install Cargo and the Rust target for the architecture you package. If the Rustup toolchain omits the standard library documentation, packaging installs its `rust-docs` component to collect the notices.

Packaged Windows and macOS Electron prefer the bundled MIME helper for supported MIME bodies and encoded headers. Set `MORROW_RUST_MIME_DECODE` to an absolute executable path to override it, or to an empty value to use JavaScript. Missing helpers, unsuccessful or invalid responses, and unsupported inputs use the existing JavaScript decoder. Source runs use JavaScript unless an absolute helper path is set.

Both `npm run dist:mac` and `npm run dist:unsigned` invoke `node scripts/pack-native-macos.js`, building the native ARM64 `Morrow Mail.app` (with `morrow-webview` and `morrow-mcp-native`, zero Node/Electron runtime), ad-hoc `codesign --verify --deep --strict`, `Morrow-Mail-arm64-mac.zip`, `.blockmap`, and `latest-mac.yml` into `dist/`. Use `npm run dist:electron:mac` for the Electron fallback (`electron-builder --mac dir zip`). Local ARM64 build without publishing (on macOS, with dependencies already available):

```bash
CSC_IDENTITY_AUTO_DISCOVERY=false npm run dist:mac -- --arm64 --publish never
codesign --verify --deep --strict --verbose=2 "dist/mac-arm64/Morrow Mail.app"
codesign -dv --verbose=4 "dist/mac-arm64/Morrow Mail.app"
```

Before approving the fix, also extract the generated ZIP into a fresh temporary directory using `ditto -x -k`, and run both commands on that extracted `.app`. Require successful strict verification for both copies and `Signature=adhoc` with no Developer ID/TeamIdentifier. Compare the extracted app's files and symlinks with the packaged app. `spctl --assess --type execute --verbose=4` may still reject an ad hoc app; this is not the integrity test. Linux hook tests mock signing and cannot establish native signature validity. Do not launch the app as part of this check.

To check MIME parity, fallback and synchronous helper overhead in the packaged ARM64 app, extract the ZIP and run with Node 22 or newer:

```bash
node scripts/check-mime-decode-rust.js "/path/to/extracted/Morrow Mail.app"
```

The check uses synthetic headers and bodies and reports median elapsed times over three runs for 20, 100 and 250 messages. It measures decoding in the main process.

To smoke-test startup separately on a graphical macOS session, launch the locally
built application against a temporary profile. The check restarts with synthetic
data, invokes Copy as Table through the production preload and checks the text
sent to the clipboard API while preserving the system pasteboard.

```bash
node --experimental-websocket scripts/check-electron-startup.cjs "dist/mac-arm64/Morrow Mail.app"
```

This uses Node 20+. With Node 22+ the flag is optional.

### Local Rust calendar helper package

From the checkout root on macOS, use native arm64 Node on Apple Silicon or
native x64 Node on Intel, with Cargo and the matching Rust target installed.
The developer pack takes no arguments and produces an unsigned app directory
under `dist/calendar-rust` without publishing.

```bash
npm ci
npm run pack:calendar-rust
```

To opt in on Apple Silicon, run this from the checkout root before launching
the packaged app from the same shell.

```bash
export MORROW_RUST_CALENDAR_DATES="$PWD/dist/calendar-rust/mac-arm64/Morrow Mail.app/Contents/Resources/morrow-rust/morrow-calendar-dates"
```

On Intel, set the helper path from the checkout root as follows.

```bash
export MORROW_RUST_CALENDAR_DATES="$PWD/dist/calendar-rust/mac/Morrow Mail.app/Contents/Resources/morrow-rust/morrow-calendar-dates"
```

The developer pack retains the exact bundled Electron distribution's notices
in the app's `Contents/Resources/licenses`.

## Updater reads

The current macOS source uses the authenticated manifest/installer described in
[SIGNED_UPDATES.md](SIGNED_UPDATES.md). Its legacy production public key is bundled. Release signing must match that root,
and native transition tests are still required before shipping this migration. Electron
0.2.4/0.2.5 installations require a one-time manual bridge installation; a future
release cannot retroactively change their updater. The feed behavior below remains
applicable to Windows and describes the historical macOS Squirrel path.

`build.publish` is GitHub `Coke1120/Morrow-Mail`, `private: false`, `releaseType: release`. The packaged app writes that into `resources/app-update.yml`. With `allowPrerelease` on, electron-updater reads the public prerelease feed (`https://github.com/Coke1120/Morrow-Mail/releases.atom`, then `alpha.yml` or `alpha-mac.yml` for an alpha tag, and `latest.yml` or `latest-mac.yml` when that channel file is absent).

A packaged install checks and downloads that feed with no GitHub token. `npm start` runs the native Rust desktop launcher (`node scripts/start-rust.js`) and `npm run start:electron` runs the Electron fallback (`electron .`); both leave the updater off.

The updater ignores `GH_TOKEN`, `GITHUB_TOKEN`, and legacy `github-update.json`. It always uses the public provider without a token. HTTP 401/403 indicates a blocked request; rate limiting asks you to retry later. Neither implies that this public repository needs credentials. CI publishing still uses its build token.

## Product name, icon, and app id

`productName` is `Morrow Mail`. The macOS bundle display name (`CFBundleDisplayName` and `CFBundleName`) matches. The window title, the application menu, and About use that name.

The app id is `com.coke1120.morrow-mail`. Install Morrow Mail as its own app. This id is not the Swift Morrow Mail id `org.morrowmail.desktop` from [Coke1120/Morrow-Mail](https://github.com/Coke1120/Morrow-Mail).

The GitHub publish repo is `Coke1120/Morrow-Mail`. The npm package name is `morrow-mail`.

Icons are the Morrow Mail mark (forest green rounded square, pale envelope, rising sun):

- `build/icon.png` is the 1024 source. Linux uses it. The pack copies it to `resources/icon.png` for the running app.
- `build/icon.icns` is the macOS `.app` icon (`mac.icon`, `CFBundleIconFile`).
- `build/icon.ico` is the Windows exe, taskbar, shortcut, and NSIS installer icon. It includes 16, 20, 24, 32, 40, 48, 64, 128, and 256 px images from `build/icon.png`. The pack also copies it to `resources/icon.ico` for Windows BrowserWindow icons.
- `build/morrow-icon.svg` matches `renderer/morrow-icon.svg`, which the rail uses.

`host/main.js` points the window and About at `resources/icon.ico` on Windows, with a PNG fallback. Other platforms use `resources/icon.png`; a dev checkout uses the corresponding file in `build/`. On macOS it calls `app.dock.setIcon` so the Dock shows that mark. `npm start` is the Electron binary, so without that call the Dock shows Electron's icon.

On Windows, verify the installed executable (not only the NSIS wrapper) with `node scripts/check-windows-icon.js "path/to/Morrow Mail.exe"`. An existing taskbar pin may still refer to another installation or cache older artwork: quit all copies, launch the installed executable, then unpin and repin that running app. The app does not clear the system icon cache or change the stable AppUserModelID.

A fresh install of the next release should show this mark on the `.app`, in the Dock, and on the Windows exe. If an older copy is already in `/Applications` or pinned in the Dock, macOS can keep the previous artwork until the icon cache is cleared:

```bash
touch "/Applications/Morrow Mail.app"
rm -rf "$HOME/Library/Caches/com.apple.iconservices.store"
killall Dock
```

Quit and reopen Morrow Mail after that. Launching the app also sets the Dock tile from `resources/icon.png`.

Mail, settings, and `ai.json` follow Electron's userData path for Morrow Mail once the app is ready. Custom Brain skills use that same directory (`custom-skills.json`, beside `agent.json` and `brain.json`). NSIS does not delete app data on uninstall, and the macOS in-app update replaces the app bundle only. This build does not copy files from an older application-support folder. Keychain storage is described in [OAUTH.md](OAUTH.md).

## Version

`package.json` version drives the app and the release tag `v${version}`. Read the current stable Semver from `package.json`.
