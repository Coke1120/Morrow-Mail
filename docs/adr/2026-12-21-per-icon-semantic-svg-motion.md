# Per-icon semantic SVG part-level motion

## Decision

Upgrade interactive icons across the navigation rail, header, mail sidebar, toolbars, selection bar, reader actions, compose dialog, settings, and bot controls from uniform whole-SVG hover zoom to semantic part-level SVG animations in a dedicated stylesheet:

- **Dedicated module boundary**: Place all semantic icon keyframes, stateful part transitions, focus-visible parity, popup holdover postures, and reduced-motion kill switches in `renderer/icon-motion.css` (loaded after `./spam-block.css` in `renderer/index.html`). Narrow `renderer/app.css`'s legacy blanket hover/holdover zoom selector to `svg:not(.ico)` while preserving stationary button containers, pill holdover, and press physics.
- **`.ico` / `.ico-<kind>` / `.ico-p` class contract**: Tag upgraded `viewBox="0 0 24 24"` `aria-hidden="true"` SVGs with `ico ico-<kind>` and animated child elements with `ico-p ico-<part>` (26 semantic families: mail, trash, archive, star, send, pen, gear, search, refresh, sparkles, clock, agent, calendar, brain, folder, doc, keyboard, info/alert, briefcase, copy, reply/reply-all/forward, arrows/chevrons/collapse-all, external, download/upload, paperclip, and utility/format icons).
- **Cross-engine origin invariant**: Default `svg.ico .ico-p` to `transform-box: view-box; transform-origin: 12px 12px` with explicit `px` coordinates aligned to `viewBox="0 0 24 24"` for parity between macOS WKWebView and Windows WebView2. Reserve `transform-box: fill-box; transform-origin: center` strictly for self-centered micro-parts (sparkles, eyes, brain lobes, keyboard dots, grid tiles, pupil, indicator dots).
- **Exact rest-state subpath splits**: Split compound paths (`#rail-agent`, `#rail-mail`, `#rail-calendar`, `#rail-brain`, `#rail-templates`, `#rail-about`, `#compose-open`, `READER_ICON.trash`, `READER_ICON.archive`, `READER_ICON["reply-all"]`, `ROW_ICON`, format tools) along existing `M...Z` boundaries, keeping negative cutouts grouped with their host contour so rest-state rendering stays pixel-identical.
- **`setAttribute("class", ...)` JS builder contract**: Keep all JS SVG builders (`strokeIcon`, `readerIcon`, `rowIcon`, `starIcon`, `translateIcon`, `attachmentIcon`, `cliCopyIcon`, `botIcon`, `compact-mail.js:iconSvg`, `reader-navigation.js:historyIcon`, `spam-block.js`) using `setAttribute("class", ...)` instead of `classList.add` so `scripts/check-boot-path.js`'s minimal synthetic `iconDom` stub continues to execute cleanly. Key `strokeIconCache` by size, icon class, part classes, and path data.
- **Compose send paper plane**: Add a 15×15 `aria-hidden="true"` `.ico-send` paper-plane SVG to `#compose-send` with a `.compose-send-label` span updated by `syncComposeActions()` so dynamic labels (`Send`, `Send later…`) never strip the SVG.
- **Safety and isolation invariants**:
  - Exclude state-orientation chevrons (`button.folder-twist svg`, `.folder-twist-mark svg`, `.quote-chevron`, `.fold-toggle svg`, `#brain-identity > summary svg`, `attachmentIcon("chevron")`) so collapsed `-90deg` / `180deg` transforms remain untouched.
  - Guard idle refresh hover rules with `:not(.is-syncing):not(.is-fetching):not([aria-busy="true"])` so active `sync-spin` is never preempted.
  - Isolate `#reader .body` and `#compose-editor` from all `.ico` rules.
  - Enforce dual reduced-motion kill switches (`@media (prefers-reduced-motion: reduce)` and `:root[data-reduced-motion="1"]`), zero `transition: all`, zero layout property transitions, zero persistent `will-change`, and zero `infinite` animation loops.
- **Sidebar emoji preservation**: Keep `.folder-icon` rows as Unicode emojis with their existing slide/scale micro-motion (`translate: 1px 0; scale: 1.05`) in this phase to preserve existing folder-chip rendering and test contracts.
- **No unrequested controls**: Do not invent a bell icon button; schedule and status cues use `.ico-clock` and `.ico-info`/`.ico-alert`.

## Consequences

- Zero new runtime dependencies, zero `motion.bundle.js` churn, zero inline styles (`style-src 'self'` CSP compliant), and `CLS = 0`.
- `scripts/check-boot-path.js` validates structured multi-part `READER_ICON` entries directly.
- `scripts/check-ui-motion-and-sync-overlap.js` verifies per-part `.ico-p` transforms/animations, `#refresh.is-syncing` `sync-spin`, `CLS = 0`, content isolation, and dual reduced-motion reset via safe Chromium.
- No Features catalog changes are required because user-facing workflows, commands, shortcuts, and permissions are unchanged.
