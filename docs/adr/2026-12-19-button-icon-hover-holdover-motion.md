# Button and icon hover/holdover micro-motion

## Decision

Adopt stationary pill hover and holdover micro-motion for interactive buttons and icons across the navigation rail, mail sidebar, toolbars, reader actions, and composer controls:

- **Stationary containers**: Buttons never translate vertically or scale their outer box on hover (`transform: none`, `translate: none`), preventing layout jitter and preserving opener transform invariants.
- **Asymmetric enter/holdover timing**: Interactive surfaces enter hover or `:focus-visible` in `140ms` (`--motion-fast`, `cubic-bezier(0.22, 1, 0.36, 1)`) and settle back to rest in `180ms` (`--motion-holdover`) using pure CSS transitions without JS hover timers or floating overlay nodes.
- **Popup holdover vs. tree expansion isolation**: Keep `--control-pill-holdover` / `--sidebar-pill-holdover` active while a popup or popover trigger is open via `button:is([aria-haspopup], [popovertarget], #compose-find-open, #status-chip)[aria-expanded="true"]`, explicitly excluding tree items (`button.folder`, `button.account`, `button.folder-twist`, `button.favorite-folder`) so expanded mailbox trees do not hold a hover highlight.
- **Restrained inner icon motion**: Apply GPU-only `scale` (`1.045`–`1.06`) and directional `translate` (`1px`–`1.5px`) / `rotate` (`24deg` on idle refresh) solely to inner `svg` and `.folder-icon` elements under `@media (hover: hover) and (pointer: fine)`, using `--ease-icon-spring: cubic-bezier(0.22, 1.18, 0.36, 1)`. *(Inner SVG part-level motion was subsequently upgraded in [2026-12-21-per-icon-semantic-svg-motion.md](./2026-12-21-per-icon-semantic-svg-motion.md); stationary containers, holdover, and press rules remain unchanged.)*
- **GPU/paint-only invariants**: Never use `transition: all`, never transition layout properties (`width`, `height`, `padding`, `margin`, `border-width`, `top`, `left`), and never apply persistent `will-change` to button lists.
- **Scope exclusions**: Exclude disabled/busy controls, plain `<a>` links, large list/calendar rows, active drag states, `#reader .body *`, and `#compose-editor *`.
- **Tactile press and bundle sync**: Tune `renderer/motion-ui.js` press scale to `0.965` (`0.982` for menu items) with spring settle (`bounce: 0.12`–`0.14`), and regenerate `renderer/motion.bundle.js` via `npm run motion:bundle` on every edit to `motion-ui.js`.
- **Reduced-motion contract**: Support both `@media (prefers-reduced-motion: reduce)` and `:root[data-reduced-motion="1"]` in CSS and `window.morrowMotion.reduced()`, disabling transitions, animations, and icon motion while retaining instant (`0ms`) pill highlights, focus rings, and static collapsed chevron orientation (`rotate(-90deg)`).

## Consequences

- Zero layout shift (`CLS = 0`) and zero synchronous layout reads during hover, press, scroll, or popup open/close.
- No new dependencies, no inline styles (CSP `style-src 'self'` compliant), and no Features catalog changes because user-facing workflows remain unchanged.
