# Homebrew Cask Packaging for Morrow Mail

This directory holds the in-repository Homebrew Cask definition for **Morrow Mail** (`packaging/homebrew/Casks/morrow-mail.rb`), aligned with the native macOS ARM64 bundle produced by `scripts/pack-native-macos.js` and `scripts/prepare-release-assets.js`.

## Day-1 Install via First-Party Tap (`Coke1120/tap`)

macOS builds of Morrow Mail are currently ad-hoc signed (`codesign --sign -`) rather than Apple Developer ID notarized (see [CODE_SIGNING_POLICY.md](../../CODE_SIGNING_POLICY.md)). Because upstream `Homebrew/homebrew-cask` requires notarized Apple Silicon apps, this Cask is designed for Day-1 distribution through a first-party tap (`Coke1120/homebrew-tap`):

```bash
brew tap Coke1120/tap
brew install --cask morrow-mail
```

If macOS Gatekeeper quarantines the ad-hoc signed bundle on first launch, either install with `--no-quarantine`:

```bash
brew install --cask --no-quarantine Coke1120/tap/morrow-mail
```

or clear the quarantine attribute after installation:

```bash
xattr -dr com.apple.quarantine "/Applications/Morrow Mail.app"
```

Once Apple Developer ID notarization is enabled for release builds, this same Cask structure (with the ad-hoc Gatekeeper caveats removed) is ready for submission to upstream `Homebrew/homebrew-cask`.

## What the Cask Installs

- **Artifact**: `Morrow-Mail-arm64-mac.zip` from GitHub Releases (`depends_on arch: :arm64`, `depends_on macos: ">= :ventura"` matching `LSMinimumSystemVersion = 13.0`)
- **Application**: `/Applications/Morrow Mail.app` (`CFBundleIdentifier`: `com.coke1120.morrow-mail`)
- **CLI Binary**: links `#{appdir}/Morrow Mail.app/Contents/MacOS/morrow-mcp-native` onto `PATH` for zero-Node local MCP integration
- **Zap Cleanup**: removes `~/Library/Application Support/Morrow Mail`, legacy `~/Library/Application Support/morrow-mail`, caches, preferences, and saved application state on `brew uninstall --cask --zap morrow-mail`

## Regenerating from Release Provenance

The committed `2.4.7` Cask contains an explicit `0000...0000` placeholder `sha256` until a release is cut. Before publishing to `Coke1120/homebrew-tap`, regenerate the manifest deterministically from the staged provenance files emitted by `scripts/prepare-release-assets.js`:

```bash
node scripts/generate-package-manifests.js \
  --version 2.5.0 \
  --macos-provenance staging/release-macos/release-provenance-macos.json \
  --windows-provenance staging/release-windows/release-provenance-windows.json
```

Or pass explicit SHA-256 digests directly:

```bash
node scripts/generate-package-manifests.js \
  --version 2.5.0 \
  --mac-sha256 <64-hex-sha256> \
  --win-setup-sha256 <64-hex-sha256>
```

Verify the generated manifests offline:

```bash
node scripts/check-package-manifests.js
```

## Optional Post-Release Automation (Documentation Only)

Repository CI workflows under `.github/workflows/**` are intentionally untouched by this packaging layout. After an official GitHub Release completes, a maintainer-approved post-release step can run `scripts/generate-package-manifests.js` against the staged `release-provenance-*.json` files and open a PR against `Coke1120/homebrew-tap` with the updated `Casks/morrow-mail.rb`.

## License

Morrow Mail is source-available under **Apache 2.0-NC** (`LicenseRef-Apache-2.0-NC`). See [LICENSE](https://github.com/Coke1120/Morrow-Mail/blob/main/LICENSE).
