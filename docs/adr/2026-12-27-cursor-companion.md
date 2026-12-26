# ADR 2026-12-27: In-Window Cursor Companion, `.gif` Asset MIME & Zero-CPU Idle Contract

## Status
Accepted

## Context
Morrow Mail adds an optional in-window cursor companion (`renderer/cursor-companion.js` + `renderer/cursor-companion.css`) with seven built-in chibi assets (`morrow`, `dog`, `cat`, `lion`, `tiger`, `elephant`, `panda` under `renderer/assets/cursor-pets/`) plus user-imported custom GIFs (up to 512 KiB).

Two platform constraints had to be addressed:
1. **Native WebView `.gif` MIME allowlist**: Both macOS (`rust/desktop-macos/src/webview.m`) and Windows (`rust/desktop-windows/src/webview_policy.rs`) serve local renderer assets over custom URL schemes with an explicit extension-to-MIME allowlist. Neither included `.gif`, which caused local `.gif` assets to fail with 404.
2. **Zero-CPU idle guarantee**: Keeping an animated `.gif` mounted in a visible `<img>` causes WebKit/Chromium image decoders to wake 8-12 times per second even when JavaScript has called `cancelAnimationFrame`.

## Decision
1. **Strict `.gif` MIME allowlist on both platforms**:
   - macOS `webview.m` (`startURLSchemeTask`): add `@"gif": @"image/gif"` inside the existing symlink-resolved `/renderer/`, `/shared/`, `/resources/` boundary check.
   - Windows `webview_policy.rs` (`read_asset_bytes`): add `"gif" => "image/gif"` inside the existing `Component::Normal` + `canonicalize()` + `starts_with` boundary check with `X-Content-Type-Options: nosniff`.
2. **Dual-asset (`*-walk.gif` + `*-rest.png`) on-demand `rAF` state machine**:
   - Built-in companions pair an `88x88` walking GIF with a static `*-rest.png`. Custom GIF imports validate `GIF87a`/`GIF89a` magic bytes and `<= 512 KiB` size, and extract a static `88x88` PNG first frame via offscreen `<canvas>` stored alongside the GIF in `localStorage` (`morrow.cursorCompanion.custom.v1`).
   - `requestAnimationFrame` runs only while chasing the pointer beyond the `36px` wake radius and stops immediately (`rafId === 0`) while swapping to the static PNG whenever within `28px` of the safe trailing offset, on `pointerleave`, `mouseout(null)`, `window.blur`, `visibilitychange (hidden)`, `dragenter`, or under `prefers-reduced-motion` / `data-reduced-motion="1"`.
3. **Zero interaction interference and Top-Layer visibility**:
   - `#cursor-companion` uses `pointer-events: none !important`, `popover="manual"` + `z-index: 10090`, and is skipped by `applyOutsideInert` so it remains visible over `<dialog>` modals without stealing focus or intercepting input.
   - Preferences persist in `localStorage` (`morrow.cursorCompanion.v1`, default `"morrow"`) with `storage` event cross-window sync across Main, Reader, and Compose windows, while excluding the mini Translate window (`?role=translate`).

## Consequences
- Idle CPU usage is strictly 0% with zero background timers or extra runtime dependencies.
- CSP remains unchanged (`default-src 'none'; style-src 'self'; script-src 'self'; img-src 'self' data: blob: https: http:`).
- Automated verification in `scripts/check-cursor-companion-browser.js` and `webview_policy` unit tests enforce MIME allowlisting, asset budgets, custom GIF validation, zero-CPU idle transitions, reduced motion, and hit-test passthrough.
