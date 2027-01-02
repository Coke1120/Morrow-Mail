(function (root, factory) {
  "use strict";
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowAgentWorkspace = api;
})(globalThis, function () {
  "use strict";

  const SVG_NS = "http://www.w3.org/2000/svg";
  let activeMenu = null;
  let activeMenuAnchor = null;
  let activeMenuCleanup = null;
  let suppressClickForAnchor = null;
  let activeSuppressCleanup = null;

  function clearActiveSuppress() {
    if (activeSuppressCleanup) {
      const cleanup = activeSuppressCleanup;
      activeSuppressCleanup = null;
      try { cleanup(); } catch { /* noop */ }
    }
    suppressClickForAnchor = null;
  }

  function createSvg(doc, className, size, shapes) {
    const svg = doc.createElementNS(SVG_NS, "svg");
    svg.setAttribute("class", className);
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("width", String(size));
    svg.setAttribute("height", String(size));
    svg.setAttribute("fill", "none");
    svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-width", "2");
    svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("stroke-linejoin", "round");
    svg.setAttribute("aria-hidden", "true");
    for (const [tag, attrs] of shapes) {
      const el = doc.createElementNS(SVG_NS, tag);
      for (const [k, v] of Object.entries(attrs)) el.setAttribute(k, String(v));
      svg.appendChild(el);
    }
    return svg;
  }

  function moreIcon(doc) {
    return createSvg(doc, "ico ico-more", 16, [
      ["circle", { class: "ico-p", cx: 5, cy: 12, r: 1.5, fill: "currentColor", stroke: "none" }],
      ["circle", { class: "ico-p", cx: 12, cy: 12, r: 1.5, fill: "currentColor", stroke: "none" }],
      ["circle", { class: "ico-p", cx: 19, cy: 12, r: 1.5, fill: "currentColor", stroke: "none" }],
    ]);
  }

  function folderIcon(doc) {
    return createSvg(doc, "ico ico-folder", 16, [
      ["path", { class: "ico-p ico-tab", d: "M4 20h16a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.93a2 2 0 0 1-1.66-.9l-.82-1.2A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13c0 1.1.9 2 2 2Z" }],
    ]);
  }

  function botDraftIcon(doc) {
    return createSvg(doc, "ico ico-pen", 16, [
      ["path", { class: "ico-p ico-line", d: "M12 20h9" }],
      ["path", { class: "ico-p ico-nib", d: "M16.5 3.5a2.12 2.12 0 0 1 3 3L7 19l-4 1 1-4Z" }],
    ]);
  }

  function shieldIcon(doc) {
    return createSvg(doc, "ico ico-alert", 16, [
      ["circle", { cx: 12, cy: 12, r: 10 }],
      ["line", { class: "ico-p ico-stem", x1: 12, y1: 8, x2: 12, y2: 12 }],
      ["line", { class: "ico-p ico-dot", x1: 12, y1: 16, x2: 12.01, y2: 16 }],
    ]);
  }

  function checkCircleIcon(doc) {
    return createSvg(doc, "ico ico-check", 15, [
      ["circle", { cx: 12, cy: 12, r: 9.5 }],
      ["path", { class: "ico-p ico-tick", d: "M8.5 12.5 11 15l4.5-5" }],
    ]);
  }

  function clockIcon(doc) {
    return createSvg(doc, "ico ico-clock", 15, [
      ["circle", { cx: 12, cy: 12, r: 9.5 }],
      ["line", { class: "ico-p ico-hand-min", x1: 12, y1: 12, x2: 12, y2: 7 }],
      ["line", { class: "ico-p ico-hand-hr", x1: 12, y1: 12, x2: 15, y2: 14 }],
    ]);
  }

  function sparkIcon(doc) {
    return createSvg(doc, "ico ico-sparkles", 16, [
      ["path", { class: "ico-p ico-spark-main", d: "M12 3l1.8 5.2L19 10l-5.2 1.8L12 17l-1.8-5.2L5 10l5.2-1.8L12 3Z" }],
      ["path", { class: "ico-p ico-spark-a", d: "M19 3v3M17.5 4.5h3" }],
    ]);
  }

  function historyStatusIcon(doc, outcome) {
    if (!doc) return null;
    const text = String(outcome || "").toLowerCase();
    const wrap = doc.createElement("span");
    wrap.setAttribute("aria-hidden", "true");
    if (text === "failed") {
      wrap.setAttribute("class", "agent-history-icon is-failed");
      wrap.appendChild(shieldIcon(doc));
    } else if (text === "not started") {
      wrap.setAttribute("class", "agent-history-icon is-skipped");
      wrap.appendChild(clockIcon(doc));
    } else {
      wrap.setAttribute("class", "agent-history-icon is-completed");
      wrap.appendChild(checkCircleIcon(doc));
    }
    return wrap;
  }

  function actionCardIcon(doc, kind) {
    if (kind === "filing") return folderIcon(doc);
    if (kind === "bot-draft") return botDraftIcon(doc);
    if (kind === "decision") return shieldIcon(doc);
    return sparkIcon(doc);
  }

  function buildActionCard(doc, spec) {
    if (!doc || !spec) return null;
    const card = doc.createElement("article");
    const extraClass = spec.className ? " " + String(spec.className).trim() : "";
    card.setAttribute("class", "agent-action-card" + extraClass);
    if (spec.kind) card.dataset.cardKind = String(spec.kind);
    if (spec.testId) card.setAttribute("data-testid", String(spec.testId));

    const head = doc.createElement("div");
    head.setAttribute("class", "agent-action-card-head");

    const iconWrap = doc.createElement("span");
    iconWrap.setAttribute("class", "agent-action-card-icon is-" + String(spec.tone || spec.kind || "neutral"));
    iconWrap.setAttribute("aria-hidden", "true");
    iconWrap.appendChild(actionCardIcon(doc, spec.kind));
    head.appendChild(iconWrap);

    const headCopy = doc.createElement("div");
    headCopy.setAttribute("class", "agent-action-card-copy");

    if (spec.eyebrow) {
      const eyebrow = doc.createElement("p");
      eyebrow.setAttribute("class", "agent-action-card-eyebrow hint");
      eyebrow.textContent = String(spec.eyebrow);
      headCopy.appendChild(eyebrow);
    }

    const titleRow = doc.createElement("div");
    titleRow.setAttribute("class", "agent-action-card-title-row");
    const title = doc.createElement("h4");
    title.setAttribute("class", "agent-action-card-title");
    title.textContent = String(spec.title || "(no subject)");
    titleRow.appendChild(title);

    if (spec.targetBadge) {
      const badge = doc.createElement("span");
      badge.setAttribute("class", "agent-target-badge");
      badge.textContent = "→ " + String(spec.targetBadge);
      titleRow.appendChild(badge);
    }
    headCopy.appendChild(titleRow);
    head.appendChild(headCopy);
    card.appendChild(head);

    const body = doc.createElement("div");
    body.setAttribute("class", "agent-action-card-body");
    let hasBody = false;

    if (Array.isArray(spec.metaLines)) {
      for (const lineText of spec.metaLines) {
        if (!lineText) continue;
        const p = doc.createElement("p");
        p.setAttribute("class", "agent-action-card-meta");
        p.textContent = String(lineText);
        body.appendChild(p);
        hasBody = true;
      }
    }

    if (spec.summary) {
      const summary = doc.createElement("p");
      summary.setAttribute("class", "agent-action-card-summary");
      summary.textContent = String(spec.summary);
      body.appendChild(summary);
      hasBody = true;
    }

    if (typeof spec.previewText === "string" && spec.previewText.trim()) {
      const rawPreview = spec.previewText.trim();
      const previewWrap = doc.createElement("div");
      previewWrap.setAttribute("class", "agent-draft-preview-wrap");
      const pre = doc.createElement("pre");
      pre.setAttribute("class", "agent-draft-preview");
      pre.textContent = rawPreview;
      const isLong = rawPreview.length > 180 || rawPreview.split(/\r?\n/).length > 3;
      if (isLong) {
        pre.setAttribute("class", "agent-draft-preview is-clamped");
        const toggle = doc.createElement("button");
        toggle.type = "button";
        toggle.setAttribute("class", "ghost agent-preview-toggle");
        toggle.setAttribute("aria-expanded", "false");
        toggle.textContent = "Full preview";
        toggle.addEventListener("click", () => {
          const expanded = toggle.getAttribute("aria-expanded") === "true";
          toggle.setAttribute("aria-expanded", expanded ? "false" : "true");
          toggle.textContent = expanded ? "Full preview" : "Hide preview";
          pre.setAttribute("class", expanded ? "agent-draft-preview is-clamped" : "agent-draft-preview");
        });
        previewWrap.append(pre, toggle);
      } else {
        previewWrap.appendChild(pre);
      }
      body.appendChild(previewWrap);
      hasBody = true;
    }

    if (spec.statusNote) {
      const note = doc.createElement("p");
      note.setAttribute("class", "agent-action-card-status hint");
      note.setAttribute("role", "status");
      note.textContent = String(spec.statusNote);
      body.appendChild(note);
      hasBody = true;
    }

    if (hasBody) card.appendChild(body);

    const actions = Array.isArray(spec.actions) ? spec.actions.filter(Boolean) : [];
    if (actions.length || spec.footerNote) {
      const footer = doc.createElement("div");
      footer.setAttribute("class", "agent-action-card-foot");
      if (spec.footerNote) {
        const footNote = doc.createElement("span");
        footNote.setAttribute("class", "agent-action-card-foot-note");
        footNote.textContent = String(spec.footerNote);
        footer.appendChild(footNote);
      }
      if (actions.length) {
        const btnRow = doc.createElement("div");
        btnRow.setAttribute("class", "row agent-action-card-buttons");
        for (const item of actions) {
          const btn = doc.createElement("button");
          btn.type = "button";
          btn.setAttribute("class", item.primary ? "primary agent-card-btn-primary" : "ghost agent-card-btn-secondary");
          btn.textContent = String(item.label || "");
          if (item.disabled) btn.disabled = true;
          if (item.action) btn.dataset.cardAction = String(item.action);
          if (typeof item.onClick === "function") {
            btn.addEventListener("click", item.onClick);
          }
          btnRow.appendChild(btn);
        }
        footer.appendChild(btnRow);
      }
      card.appendChild(footer);
    }

    return card;
  }

  function updateConversationScopePill(doc, info) {
    if (!doc) return;
    const pill = doc.getElementById("agent-scope-pill");
    if (!pill) return;
    const email = info && info.email && info.email.id ? info.email : null;
    const accountCount = Number.isFinite(Number(info && info.accountCount)) ? Number(info.accountCount) : 0;
    if (email) {
      const subject = String(email.subject || "").trim() || "(no subject)";
      const shortSubject = subject.length > 56 ? subject.slice(0, 55) + "…" : subject;
      pill.textContent = "Scope: Selected mail · " + shortSubject;
      if (pill.dataset) pill.dataset.scope = "email";
    } else {
      pill.textContent = accountCount === 1 ? "Scope: Connected mailbox" : "Scope: All connected mailboxes";
      if (pill.dataset) pill.dataset.scope = "all";
    }
  }

  function buildConversationEmptyState(doc, handlers) {
    const wrap = doc.createElement("div");
    wrap.setAttribute("class", "agent-empty-state");
    wrap.setAttribute("data-testid", "agent-conversation-empty");

    const head = doc.createElement("div");
    head.setAttribute("class", "agent-empty-head");
    const title = doc.createElement("h3");
    title.setAttribute("class", "agent-empty-title");
    title.textContent = "Ask about your mail";
    const sub = doc.createElement("p");
    sub.setAttribute("class", "hint agent-empty-sub");
    sub.textContent = "Drafts and moves wait for your approval.";
    head.append(title, sub);
    wrap.appendChild(head);

    const grid = doc.createElement("div");
    grid.setAttribute("class", "agent-starter-grid");
    grid.setAttribute("role", "group");
    grid.setAttribute("aria-label", "Quick email starters");

    const starters = [
      {
        id: "morning-brief",
        title: "Morning Brief",
        caption: "Inbox highlights and action items.",
        onSelect: handlers && handlers.onMorningBrief,
      },
      {
        id: "needs-reply",
        title: "Needs reply today",
        caption: "Messages waiting on your reply.",
        onSelect: handlers && handlers.onNeedsReply,
      },
      {
        id: "summarize-fyi",
        title: "Summarize unread FYI",
        caption: "Unread newsletters, receipts, and updates.",
        onSelect: handlers && handlers.onSummarizeFyi,
      },
      {
        id: "organize-dry-run",
        title: "Organize Inbox test preview",
        caption: "Preview folder moves; no mail changed.",
        onSelect: handlers && handlers.onOrganizePreview,
      },
    ];

    for (const starter of starters) {
      const btn = doc.createElement("button");
      btn.type = "button";
      btn.setAttribute("class", "agent-starter-card");
      btn.dataset.starterId = starter.id;

      const labelRow = doc.createElement("span");
      labelRow.setAttribute("class", "agent-starter-title-row");
      labelRow.appendChild(sparkIcon(doc));
      const label = doc.createElement("span");
      label.setAttribute("class", "agent-starter-title");
      label.textContent = starter.title;
      labelRow.appendChild(label);

      const caption = doc.createElement("span");
      caption.setAttribute("class", "agent-starter-caption");
      caption.textContent = starter.caption;

      btn.append(labelRow, caption);
      if (typeof starter.onSelect === "function") {
        btn.addEventListener("click", () => starter.onSelect());
      }
      grid.appendChild(btn);
    }

    wrap.appendChild(grid);
    return wrap;
  }

  function createProgressController(doc, container) {
    let timer = null;
    let startedAt = 0;
    let stageText = "";
    let labelEl = null;

    function renderText() {
      if (!labelEl) return;
      const elapsedSec = Math.floor((Date.now() - startedAt) / 1000);
      labelEl.textContent = elapsedSec >= 5 ? `${stageText} · ${elapsedSec}s` : stageText;
    }

    function stop() {
      if (timer) {
        clearInterval(timer);
        timer = null;
      }
      startedAt = 0;
      stageText = "";
      labelEl = null;
      if (container) {
        container.hidden = true;
        container.replaceChildren();
      }
    }

    function start(text) {
      stop();
      if (!doc || !container) return;
      stageText = String(text || "Working…");
      startedAt = Date.now();
      const spin = doc.createElement("span");
      spin.setAttribute("class", "agent-inline-spinner");
      spin.setAttribute("aria-hidden", "true");
      labelEl = doc.createElement("span");
      labelEl.setAttribute("class", "agent-progress-text");
      renderText();
      container.replaceChildren(spin, labelEl);
      container.hidden = false;
      timer = setInterval(renderText, 1000);
    }

    function update(text) {
      stageText = String(text || stageText || "Working…");
      renderText();
    }

    return { start, update, stop };
  }

  const pageBusyTimers = new WeakMap();

  function syncPageBusyElapsed(panel, on, baseLabel) {
    if (!panel) return;
    const prev = pageBusyTimers.get(panel);
    if (prev) {
      clearInterval(prev);
      pageBusyTimers.delete(panel);
    }
    if (!on) return;
    const startedAt = Date.now();
    const labelText = String(baseLabel || "Working…");
    const timer = setInterval(() => {
      const overlay = panel.querySelector ? panel.querySelector(":scope > .page-busy") : null;
      if (!overlay) {
        clearInterval(timer);
        pageBusyTimers.delete(panel);
        return;
      }
      const textEl = overlay.querySelector(".page-busy-label");
      if (!textEl) return;
      const elapsedSec = Math.floor((Date.now() - startedAt) / 1000);
      if (elapsedSec >= 5) textEl.textContent = `${labelText} · ${elapsedSec}s`;
    }, 1000);
    pageBusyTimers.set(panel, timer);
  }

  function isEditableTarget(target) {
    if (!target || typeof target !== "object") return false;
    const tag = String(target.tagName || "").toUpperCase();
    if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return true;
    return target.isContentEditable === true;
  }

  function isInteractiveTarget(target, stopAt) {
    let node = target;
    while (node && node !== stopAt) {
      const tag = String(node.tagName || "").toUpperCase();
      if (tag === "BUTTON" || tag === "A" || tag === "INPUT" || tag === "SELECT" || tag === "TEXTAREA" || tag === "LABEL") {
        return true;
      }
      if (typeof node.getAttribute === "function") {
        const role = node.getAttribute("role");
        if (role === "button" || role === "menuitem" || role === "menu" || role === "checkbox") return true;
      }
      node = node.parentNode;
    }
    return false;
  }

  function computeStatusStrip(info) {
    const data = info && typeof info === "object" ? info : {};
    const payload = data.payload && typeof data.payload === "object" ? data.payload : null;
    const reason = String(payload?.reason || "");
    const errorCode = String(payload?.errorCode || "");
    const aiNeedsKey = reason === "needs_key" || errorCode === "ai-unconfigured" || data.aiConfigured === false;
    const aiNeedsConsent = reason === "consent_required" || errorCode === "ai-consent-required";
    const providerLabel = String(data.providerLabel || "").trim();

    let aiText = providerLabel ? `${providerLabel} · Ready` : "AI · Ready";
    let aiTone = "ok";
    if (aiNeedsKey) {
      aiText = "AI · Set up AI";
      aiTone = "warn";
    } else if (aiNeedsConsent) {
      aiText = "AI · Consent needed";
      aiTone = "warn";
    } else if (reason === "needs_mailbox") {
      aiText = "AI · Connect mailbox";
      aiTone = "neutral";
    } else if (reason === "error") {
      aiText = "AI · Check status";
      aiTone = "warn";
    }

    const bgAuto = data.backgroundAuto === true && !aiNeedsConsent;
    const bgText = bgAuto ? "Background · Auto" : "Background · Manual";
    const bgTone = bgAuto ? "ok" : "neutral";

    const mcpEnabled = data.mcpEnabled === true;
    const mcpListening = data.mcpListening === true;
    const activeBots = Number.isFinite(Number(data.activeBots)) ? Math.max(0, Math.floor(Number(data.activeBots))) : 0;
    let mcpText = "MCP · Off";
    let mcpTone = "neutral";
    if (mcpEnabled && mcpListening) {
      mcpText = activeBots === 1 ? "MCP · 1 active bot" : activeBots > 1 ? `MCP · ${activeBots} active bots` : "MCP · Ready";
      mcpTone = "ok";
    } else if (mcpEnabled && !mcpListening) {
      mcpText = "MCP · Not listening";
      mcpTone = "warn";
    }

    const hasNotes = Boolean(String(data.notes || "").trim());
    return {
      ai: { text: aiText, tone: aiTone, needsSetup: aiNeedsKey, needsConsent: aiNeedsConsent },
      background: { text: bgText, tone: bgTone },
      mcp: { text: mcpText, tone: mcpTone },
      instructions: { hasNotes },
    };
  }

  function applyPill(button, text, tone) {
    if (!button) return;
    const label = button.querySelector ? button.querySelector("[data-strip-label]") : null;
    if (label) label.textContent = text;
    else button.textContent = text;
    if (button.dataset) button.dataset.tone = tone || "neutral";
  }

  function paintStatusStrip(doc, info) {
    if (!doc) return;
    const state = computeStatusStrip(info);
    applyPill(doc.getElementById("agent-strip-ai"), state.ai.text, state.ai.tone);
    applyPill(doc.getElementById("agent-strip-background"), state.background.text, state.background.tone);
    applyPill(doc.getElementById("agent-strip-mcp"), state.mcp.text, state.mcp.tone);
    const notesBtn = doc.getElementById("agent-instructions-toggle");
    if (notesBtn && notesBtn.dataset) {
      notesBtn.dataset.hasNotes = state.instructions.hasNotes ? "1" : "0";
    }
    return state;
  }

  function syncInstructionsDrawer(doc, open, options) {
    if (!doc) return;
    const drawer = doc.getElementById("agent-instructions-drawer");
    const toggle = doc.getElementById("agent-instructions-toggle");
    if (!drawer || !toggle) return;
    const next = Boolean(open);
    drawer.hidden = !next;
    toggle.setAttribute("aria-expanded", next ? "true" : "false");
    if (next && options && options.focusInput) {
      const input = doc.getElementById("agent-memory");
      if (input && typeof input.focus === "function") input.focus({ preventScroll: true });
    } else if (!next && options && options.returnFocus) {
      if (typeof toggle.focus === "function") toggle.focus({ preventScroll: true });
    }
  }

  function wireInstructionsDrawer(doc) {
    if (!doc) return;
    const toggle = doc.getElementById("agent-instructions-toggle");
    const drawer = doc.getElementById("agent-instructions-drawer");
    const closeBtn = doc.getElementById("agent-instructions-close");
    if (!toggle || !drawer) return;
    if (toggle.dataset && toggle.dataset.wired === "1") return;
    if (toggle.dataset) toggle.dataset.wired = "1";
    toggle.addEventListener("click", () => {
      const opening = drawer.hidden;
      syncInstructionsDrawer(doc, opening, { focusInput: opening });
    });
    if (closeBtn) {
      closeBtn.addEventListener("click", () => {
        syncInstructionsDrawer(doc, false, { returnFocus: true });
      });
    }
    drawer.addEventListener("keydown", (event) => {
      if (event.key !== "Escape" || event.isComposing || event.keyCode === 229) return;
      event.preventDefault();
      event.stopPropagation();
      syncInstructionsDrawer(doc, false, { returnFocus: true });
    });
  }

  function closeRowMenu(options) {
    const returnFocus = Boolean(options && options.returnFocus);
    const anchor = activeMenuAnchor;
    clearActiveSuppress();
    if (activeMenuCleanup) {
      try { activeMenuCleanup(); } catch { /* noop */ }
      activeMenuCleanup = null;
    }
    if (activeMenu && activeMenu.parentNode) {
      activeMenu.parentNode.removeChild(activeMenu);
    }
    if (anchor && typeof anchor.setAttribute === "function" && anchor.getAttribute("aria-haspopup") === "menu") {
      anchor.setAttribute("aria-expanded", "false");
    }
    activeMenu = null;
    activeMenuAnchor = null;
    if (returnFocus && anchor && anchor.isConnected && typeof anchor.focus === "function") {
      anchor.focus({ preventScroll: true });
    }
  }

  function positionMenu(menu, win, anchor, point) {
    const vw = (win && win.innerWidth) || 1280;
    const vh = (win && win.innerHeight) || 800;
    const pad = 12;
    const rect = menu.getBoundingClientRect ? menu.getBoundingClientRect() : { width: 220, height: 240 };
    const menuW = Math.min(rect.width || 220, Math.max(160, vw - pad * 2));
    const menuH = rect.height || 240;
    let left = pad;
    let top = pad;
    if (point && Number.isFinite(point.x) && Number.isFinite(point.y)) {
      left = point.x;
      top = point.y;
    } else if (anchor && typeof anchor.getBoundingClientRect === "function") {
      const a = anchor.getBoundingClientRect();
      left = a.right - menuW;
      top = a.bottom + 6;
      if (top + menuH > vh - pad && a.top - menuH - 6 >= pad) {
        top = a.top - menuH - 6;
      }
    }
    if (left + menuW > vw - pad) left = vw - menuW - pad;
    if (left < pad) left = pad;
    if (top + menuH > vh - pad) top = Math.max(pad, vh - menuH - pad);
    menu.style.left = Math.round(left) + "px";
    menu.style.top = Math.round(top) + "px";
  }

  function openRowMenu(doc, anchor, items, options) {
    if (!doc || !Array.isArray(items) || !items.length) return null;
    const opts = options && typeof options === "object" ? options : {};
    if (activeMenu && activeMenuAnchor === anchor && !opts.point) {
      closeRowMenu({ returnFocus: true });
      return null;
    }
    closeRowMenu({ returnFocus: false });

    const menu = doc.createElement("div");
    menu.setAttribute("class", "agent-row-menu");
    menu.setAttribute("role", "menu");
    menu.setAttribute("aria-label", opts.label || "Message actions");
    menu.setAttribute("data-testid", "agent-row-menu");

    const buttons = [];
    for (const entry of items) {
      if (!entry) continue;
      if (entry.separator) {
        const sep = doc.createElement("div");
        sep.setAttribute("class", "agent-row-menu-sep");
        sep.setAttribute("role", "separator");
        menu.appendChild(sep);
        continue;
      }
      const btn = doc.createElement("button");
      btn.type = "button";
      btn.setAttribute("class", "agent-row-menu-item" + (entry.danger ? " is-danger" : ""));
      btn.setAttribute("role", "menuitem");
      btn.setAttribute("tabindex", "-1");
      if (entry.action) btn.dataset.action = String(entry.action);
      btn.textContent = String(entry.label || "");
      btn.addEventListener("click", (event) => {
        event.stopPropagation();
        closeRowMenu({ returnFocus: false });
        if (typeof entry.onSelect === "function") entry.onSelect();
      });
      menu.appendChild(btn);
      buttons.push(btn);
    }

    if (!buttons.length) return null;

    const host = doc.getElementById("agent-panel") || doc.body;
    host.appendChild(menu);
    activeMenu = menu;
    activeMenuAnchor = anchor || null;
    if (anchor && typeof anchor.setAttribute === "function" && anchor.getAttribute("aria-haspopup") === "menu") {
      anchor.setAttribute("aria-expanded", "true");
    }

    positionMenu(menu, doc.defaultView, anchor, opts.point);

    const focusIndex = (idx) => {
      const clamped = ((idx % buttons.length) + buttons.length) % buttons.length;
      if (typeof buttons[clamped].focus === "function") buttons[clamped].focus({ preventScroll: true });
    };

    menu.addEventListener("keydown", (event) => {
      if (event.isComposing || event.keyCode === 229) return;
      const current = buttons.indexOf(doc.activeElement);
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        closeRowMenu({ returnFocus: true });
      } else if (event.key === "ArrowDown") {
        event.preventDefault();
        focusIndex(current < 0 ? 0 : current + 1);
      } else if (event.key === "ArrowUp") {
        event.preventDefault();
        focusIndex(current < 0 ? buttons.length - 1 : current - 1);
      } else if (event.key === "Home") {
        event.preventDefault();
        focusIndex(0);
      } else if (event.key === "End") {
        event.preventDefault();
        focusIndex(buttons.length - 1);
      } else if (event.key === "Tab") {
        closeRowMenu({ returnFocus: false });
      }
    });

    const onOutsidePointer = (event) => {
      if (menu.contains(event.target)) return;
      const isMenuTriggerAnchor = Boolean(
        anchor && typeof anchor.getAttribute === "function" && anchor.getAttribute("aria-haspopup") === "menu"
      );
      if (isMenuTriggerAnchor && anchor.contains && anchor.contains(event.target) && event.type === "pointerdown") return;
      const clickedSameRow = Boolean(
        !isMenuTriggerAnchor && anchor && anchor.contains && anchor.contains(event.target)
      );
      closeRowMenu({ returnFocus: false });
      if (clickedSameRow) {
        clearActiveSuppress();
        suppressClickForAnchor = anchor;
        let pointerUpTimer = null;
        let cleaned = false;
        const cleanupSuppress = () => {
          if (cleaned) return;
          cleaned = true;
          if (pointerUpTimer !== null) {
            clearTimeout(pointerUpTimer);
            pointerUpTimer = null;
          }
          doc.removeEventListener("click", onSuppressClick, true);
          doc.removeEventListener("pointerdown", onNextPointerDown, true);
          doc.removeEventListener("pointerup", onPointerUp, true);
          doc.removeEventListener("pointercancel", onPointerCancel, true);
          doc.removeEventListener("keydown", onKeyDown, true);
          if (activeSuppressCleanup === cleanupSuppress) activeSuppressCleanup = null;
          if (suppressClickForAnchor === anchor) suppressClickForAnchor = null;
        };
        const onSuppressClick = (clickEvent) => {
          const shouldSuppress = suppressClickForAnchor === anchor && anchor.contains && anchor.contains(clickEvent.target);
          cleanupSuppress();
          if (shouldSuppress) {
            clickEvent.preventDefault();
            clickEvent.stopPropagation();
          }
        };
        const onNextPointerDown = () => {
          cleanupSuppress();
        };
        const onPointerUp = (upEvent) => {
          if (!anchor.contains || !anchor.contains(upEvent.target)) {
            cleanupSuppress();
            return;
          }
          if (pointerUpTimer === null) {
            pointerUpTimer = setTimeout(cleanupSuppress, 0);
          }
        };
        const onPointerCancel = () => {
          cleanupSuppress();
        };
        const onKeyDown = () => {
          cleanupSuppress();
        };
        activeSuppressCleanup = cleanupSuppress;
        doc.addEventListener("click", onSuppressClick, true);
        doc.addEventListener("pointerup", onPointerUp, true);
        doc.addEventListener("pointercancel", onPointerCancel, true);
        doc.addEventListener("keydown", onKeyDown, true);
        Promise.resolve().then(() => {
          if (!cleaned && suppressClickForAnchor === anchor) {
            doc.addEventListener("pointerdown", onNextPointerDown, true);
          }
        });
      }
    };
    const onResize = () => closeRowMenu({ returnFocus: false });
    const onScroll = () => closeRowMenu({ returnFocus: false });
    doc.addEventListener("pointerdown", onOutsidePointer, true);
    const win = doc.defaultView;
    if (win) win.addEventListener("resize", onResize);
    if (host) host.addEventListener("scroll", onScroll, { passive: true, capture: true });
    activeMenuCleanup = () => {
      doc.removeEventListener("pointerdown", onOutsidePointer, true);
      if (win) win.removeEventListener("resize", onResize);
      if (host) host.removeEventListener("scroll", onScroll, true);
    };

    if (opts.focusFirst !== false) focusIndex(0);
    return menu;
  }

  function appendKbd(doc, button, keyLabel) {
    if (!keyLabel) return;
    const kbd = doc.createElement("kbd");
    kbd.setAttribute("class", "agent-kbd");
    kbd.setAttribute("aria-hidden", "true");
    kbd.textContent = keyLabel;
    button.appendChild(kbd);
  }

  function buildTodoActions(doc, spec) {
    if (!doc || !spec) return null;
    const actions = doc.createElement("div");
    actions.setAttribute("class", "agent-actions agent-triage-actions");
    actions.setAttribute("data-testid", "agent-todo-actions");

    if (spec.learnedNode) actions.appendChild(spec.learnedNode);

    const primaryBar = doc.createElement("div");
    primaryBar.setAttribute("class", "agent-primary-actions");

    if (spec.primaryButton) {
      const btn = spec.primaryButton;
      btn.setAttribute("class", (btn.getAttribute("class") || "ghost") + " agent-pill-primary");
      if (spec.primaryShortcut) appendKbd(doc, btn, spec.primaryShortcut);
      primaryBar.appendChild(btn);
    }

    if (spec.doneButton) {
      const doneBtn = spec.doneButton;
      doneBtn.setAttribute("class", (doneBtn.getAttribute("class") || "ghost") + " agent-pill-done");
      appendKbd(doc, doneBtn, "E");
      primaryBar.appendChild(doneBtn);
    }

    const menuItems = Array.isArray(spec.menuItems) ? spec.menuItems.filter(Boolean) : [];
    if (menuItems.length) {
      const moreBtn = doc.createElement("button");
      moreBtn.type = "button";
      moreBtn.setAttribute("class", "ghost agent-more-btn");
      moreBtn.dataset.action = "more";
      moreBtn.setAttribute("aria-haspopup", "menu");
      moreBtn.setAttribute("aria-expanded", "false");
      moreBtn.setAttribute("aria-label", spec.moreLabel || "More actions");
      moreBtn.title = spec.moreLabel || "More actions";
      moreBtn.appendChild(moreIcon(doc));
      moreBtn.addEventListener("click", (event) => {
        event.stopPropagation();
        openRowMenu(doc, moreBtn, menuItems, { label: spec.menuLabel || "Message actions" });
      });
      primaryBar.appendChild(moreBtn);
    }

    actions.appendChild(primaryBar);
    return actions;
  }

  function bindTodoRowInteractions(card, handlers) {
    if (!card || !handlers) return;
    const doc = card.ownerDocument;
    card.setAttribute("tabindex", "0");
    card.classList.add("agent-row-interactive");

    card.addEventListener("click", (event) => {
      if (activeMenu && activeMenuAnchor === card) {
        closeRowMenu({ returnFocus: false });
        return;
      }
      if (isInteractiveTarget(event.target, card)) return;
      if (typeof handlers.onPeek === "function") handlers.onPeek();
    });

    card.addEventListener("contextmenu", (event) => {
      if (!Array.isArray(handlers.menuItems) || !handlers.menuItems.length) return;
      event.preventDefault();
      event.stopPropagation();
      openRowMenu(doc, card, handlers.menuItems, {
        label: handlers.menuLabel || "Message actions",
        point: { x: event.clientX, y: event.clientY },
      });
    });

    card.addEventListener("keydown", (event) => {
      if (event.metaKey || event.ctrlKey || event.altKey) return;
      if (isEditableTarget(event.target)) return;
      const key = String(event.key || "");
      const lower = key.toLowerCase();
      if (key === " " && event.target === card) {
        event.preventDefault();
        if (typeof handlers.onPeek === "function") handlers.onPeek();
      } else if (lower === "r" && typeof handlers.onPrimary === "function") {
        event.preventDefault();
        handlers.onPrimary();
      } else if (lower === "e" && typeof handlers.onDone === "function") {
        event.preventDefault();
        handlers.onDone();
      }
    });
  }

  function buildShortcutLegend(doc) {
    const bar = doc.createElement("div");
    bar.setAttribute("class", "agent-shortcut-legend");
    bar.setAttribute("aria-label", "Keyboard shortcuts");
    const pairs = [
      ["R", "Reply"],
      ["E", "Done"],
      ["Space", "Peek"],
    ];
    for (const [key, label] of pairs) {
      const item = doc.createElement("span");
      item.setAttribute("class", "agent-shortcut-item");
      const kbd = doc.createElement("kbd");
      kbd.setAttribute("class", "agent-kbd");
      kbd.textContent = key;
      const text = doc.createElement("span");
      text.textContent = label;
      item.append(kbd, text);
      bar.appendChild(item);
    }
    return bar;
  }

  return {
    computeStatusStrip,
    paintStatusStrip,
    syncInstructionsDrawer,
    wireInstructionsDrawer,
    openRowMenu,
    closeRowMenu,
    buildTodoActions,
    bindTodoRowInteractions,
    buildShortcutLegend,
    buildActionCard,
    historyStatusIcon,
    updateConversationScopePill,
    buildConversationEmptyState,
    createProgressController,
    syncPageBusyElapsed,
  };
});
