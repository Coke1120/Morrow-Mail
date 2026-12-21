# ADR: Agent Workspace UX & Modular Shell (Slice 1)

- **Date**: 2026-12-21
- **Status**: Accepted (Slice 1 of Agent Page redesign)

## Context

The Agent page (`#agent-panel`) had grown dense and fragmented: every todo list item displayed 8–11 flat action buttons, a 168-word inline footer note sat at the bottom of Todos, `Safety review` required manually typing an exact mailbox/sender/subject tuple to preview cleanup scope, standing instructions (`#agent-memory`) were buried at the bottom of the Skills tab, and clicking `Manage Skills` navigated away from Agent into Email Brain. All Agent workspace UI logic also lived inline inside `renderer/app.js`.

## Decision

1. **Scope & visual language**: Redesign `#agent-panel` only (leaving Mail, Reader, Compose, Calendar, Email Brain, and Settings untouched) with a focused email-client aesthetic: generous whitespace, hairline row dividers, pill buttons and status badges, clear typographic hierarchy, WCAG 2.1 AA contrast in light and dark themes, and subtle keyboard shortcut hints (`R` Reply, `E` Done, `Space` Peek).
2. **Modular extraction (`0` external frameworks, `0` Rust changes)**: Extract Agent workspace shell helpers (Status Strip, collapsible Instructions drawer, 2-action todo bar, contextmenu/`⋯` popover menu, keyboard bindings) into `renderer/agent-workspace.js` and `renderer/agent-workspace.css`.
3. **Top Agent Status Strip & Instructions drawer**: Surface AI readiness, Background Auto/Manual mode, MCP Bridge active status (read via `Window::Main`'s existing `bot:getAccess` IPC, clicking opens Settings → Agent access / MCP), and a collapsible `Instructions` drawer housing `#agent-memory` across all Agent tabs. Keep `#agent-manage-skills` inside Agent by switching directly to the `Skills` tab.
4. **Inbox Triage de-noising & one-click Safety review preview**:
   - Limit each list todo row to **2 primary actions** (`Reply` or active dynamic follow-up + `Done`) plus an accessible `⋯` popover and right-click `contextmenu` containing `Reply All`, `Mark as read`, `Mark read & done`, category moves (`Move to FYI` / `Move to Other`), `Dismiss`, and `Open in Mail`. Clicking row whitespace or pressing `Space` opens `Peek`.
   - Remove the 168-word `#agent-todo-note` wall.
   - Replace the manual `Safety review` typing form with a one-click `Preview matching` button next to each `Possible cleanup` item calling `previewExact` (read-only advisory preview; never approves, saves, or executes rules).

## Guardrails

- Pure DOM rendering (`createElement` / `createElementNS` + `textContent` + `setAttribute("class", ...)`, `0` `innerHTML`).
- Zero relaxation of `agent-policy` consent or `bot-server` `Window::Main` IPC boundaries.
- Motion aligned with `renderer/icon-motion.css`, `@media (prefers-reduced-motion: reduce)`, and `:root[data-reduced-motion="1"]`.
- Zero horizontal overflow at `1280px`, `640px`, and `390px`.
