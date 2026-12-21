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
      if (event.key !== "Escape") return;
      event.preventDefault();
      event.stopPropagation();
      syncInstructionsDrawer(doc, false, { returnFocus: true });
    });
  }

  function closeRowMenu(options) {
    const returnFocus = Boolean(options && options.returnFocus);
    const anchor = activeMenuAnchor;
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
        suppressClickForAnchor = anchor;
        const clearSuppress = () => {
          if (suppressClickForAnchor === anchor) suppressClickForAnchor = null;
        };
        const onSuppressClick = (clickEvent) => {
          doc.removeEventListener("click", onSuppressClick, true);
          doc.removeEventListener("pointerdown", onNextPointerDown, true);
          if (suppressClickForAnchor === anchor && anchor.contains && anchor.contains(clickEvent.target)) {
            clickEvent.preventDefault();
            clickEvent.stopPropagation();
          }
          clearSuppress();
        };
        const onNextPointerDown = () => {
          doc.removeEventListener("click", onSuppressClick, true);
          doc.removeEventListener("pointerdown", onNextPointerDown, true);
          clearSuppress();
        };
        doc.addEventListener("click", onSuppressClick, true);
        Promise.resolve().then(() => {
          if (suppressClickForAnchor === anchor) {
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
    if (host) host.addEventListener("scroll", onScroll, { passive: true });
    activeMenuCleanup = () => {
      doc.removeEventListener("pointerdown", onOutsidePointer, true);
      if (win) win.removeEventListener("resize", onResize);
      if (host) host.removeEventListener("scroll", onScroll);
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
  };
});
