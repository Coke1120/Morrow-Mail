# Windows Package Manager (Winget) Packaging for Morrow Mail

This directory holds the official **Winget 1.6.0** multi-file manifests for `Coke1120.MorrowMail`, aligned with the native Windows x64 NSIS installer produced by `scripts/pack-native-windows.js` and `scripts/prepare-release-assets.js`.

## Installer Metadata Alignment

Every field in `Coke1120.MorrowMail.installer.yaml` and `Coke1120.MorrowMail.locale.en-US.yaml` matches `scripts/pack-native-windows.js`:

| Field | Value | Source |
| --- | --- | --- |
| `PackageIdentifier` | `Coke1120.MorrowMail` | Maintainer namespace + product |
| `InstallerUrl` | `.../releases/download/v<ver>/Morrow-Mail-Setup.exe` | `SETUP_NAME` in `pack-native-windows.js` |
| `Architecture` | `x64` | `WIN_TARGET = x86_64-pc-windows-msvc` |
| `InstallerType` | `nullsoft` | NSIS (`production.nsi`) |
| `Scope` | `user` | `RequestExecutionLevel user` (`$LOCALAPPDATA\Morrow Mail`) |
| `InstallerSwitches.Silent` | `/S` | Standard NSIS silent switch |
| `ProductCode` | `MorrowMail` | `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\MorrowMail` |
| `Publisher` | `Leo Ho` | NSIS `Publisher` & `VIAddVersionKey CompanyName` |
| `Dependencies` | `Microsoft.EdgeWebView2Runtime` | `CheckWebView2Runtime` macro in `pack-native-windows.js` |
| `License` | `LicenseRef-Apache-2.0-NC` | `LICENSE` (`Apache 2.0-NC`) |

The standalone portable executable (`Morrow-Mail.exe`) does not write Uninstall registry keys and remains distributed directly via GitHub Releases.

## Installing with Winget

Once a release manifest is published to `microsoft/winget-pkgs`:

```powershell
winget install --id Coke1120.MorrowMail -e
```

To test a generated local manifest directory on Windows before upstream submission:

```powershell
winget validate --manifest packaging\winget\manifests\c\Coke1120\MorrowMail\<version>
winget settings --enable LocalManifestFiles
winget install --manifest packaging\winget\manifests\c\Coke1120\MorrowMail\<version>
```

## Placeholder Notice & Deterministic Generation

The committed `2.4.7` installer manifest uses an explicit all-zero placeholder `InstallerSha256` (`0000...0000`) until release artifacts are staged. `scripts/generate-package-manifests.js` refuses all-zero placeholders and requires real SHA-256 digests from either `release-provenance-windows.json` or `--win-setup-sha256`:

```bash
node scripts/generate-package-manifests.js \
  --version 2.5.0 \
  --macos-provenance staging/release-macos/release-provenance-macos.json \
  --windows-provenance staging/release-windows/release-provenance-windows.json
```

Or with explicit digests:

```bash
node scripts/generate-package-manifests.js \
  --version 2.5.0 \
  --mac-sha256 <64-hex-sha256> \
  --win-setup-sha256 <64-hex-sha256>
```

Validate offline with:

```bash
node scripts/check-package-manifests.js
```

## Optional Post-Release Automation (Documentation Only)

Repository CI workflows under `.github/workflows/**` are intentionally untouched by this packaging layout. When cutting a release, a maintainer-approved post-release step can run `scripts/generate-package-manifests.js` against the staged `release-provenance-*.json` files and submit the rendered `packaging/winget/manifests/c/Coke1120/MorrowMail/<version>/` folder to `microsoft/winget-pkgs` (e.g. via `wingetcreate submit`).

## License

Morrow Mail is source-available under **Apache 2.0-NC** (`LicenseRef-Apache-2.0-NC`). See [LICENSE](https://github.com/Coke1120/Morrow-Mail/blob/main/LICENSE).
