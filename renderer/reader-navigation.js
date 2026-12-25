"use strict";

(() => {
  const sameSource = (a, b) => !!a && !!b && a.accountId === b.accountId && String(a.id) === String(b.id);

  function conversation(email, rows) {
    if (!email || !email.threadId) return email ? [email] : [];
    const members = (rows || []).filter(row => row.accountId === email.accountId
      && row.threadId === email.threadId && !row.isDraft && !sameSource(row, email));
    return [...members, email];
  }

  function attachments(email, rows) {
    let incomplete = false;
    const files = [];
    for (const source of conversation(email, rows)) {
      const parts = source.attachments;
      // Incomplete bodies may already have MIME metadata. Show known files
      // while keeping the coverage claim conservative.
      if (!source.bodyComplete || source.bodyWarning || !Array.isArray(parts)) incomplete = true;
      const regular = (Array.isArray(parts) ? parts : []).filter(file => file
        && !file.isInlineFromApi && !file.inline
        && !(file.contentId && typeof file.storageUrl === "string" && file.storageUrl.startsWith("local:")));
      if (source.hasAttachments && !parts?.length) incomplete = true;
      for (const file of regular) {
        if (file.id == null || file.id === "") { incomplete = true; continue; }
        files.push({ source, file, key: JSON.stringify([source.accountId, source.id, file.id]) });
      }
    }
    files.sort((a, b) => (Date.parse(a.source.date) || 0) - (Date.parse(b.source.date) || 0));
    return { files, incomplete };
  }

  function history(limit = 24) {
    let entries = [], cursor = -1;
    return {
      reset() { entries = []; cursor = -1; },
      current: () => entries[cursor],
      record(entry) {
        if (sameSource(entries[cursor], entry)) { entries[cursor] = entry; return; }
        entries.splice(cursor + 1);
        entries.push(entry);
        if (entries.length > limit) entries.shift();
        cursor = entries.length - 1;
      },
      checkpoint(email, nav, position) {
        const entry = entries[cursor];
        if (sameSource(entry, email) && entry.navigation === nav) Object.assign(entry, position);
      },
      target: direction => entries[cursor + direction],
      arrive(entry) {
        const index = entries.indexOf(entry);
        if (index >= 0) cursor = index;
      },
      remove(entry) {
        const index = entries.indexOf(entry);
        if (index < 0) return;
        entries.splice(index, 1);
        if (!entries.length) cursor = -1;
        else if (index <= cursor) cursor = Math.max(-1, cursor - 1);
        if (cursor >= entries.length) cursor = entries.length - 1;
      },
    };
  }

  function button(action, label, activate) {
    const node = document.createElement("button");
    node.type = "button";
    node.className = "ghost";
    node.dataset.action = action;
    node.textContent = label;
    node.addEventListener("click", activate);
    return node;
  }

  function historyIcon(direction) {
    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("width", "14");
    svg.setAttribute("height", "14");
    svg.setAttribute("fill", "none");
    svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-width", "2");
    svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("stroke-linejoin", "round");
    svg.setAttribute("aria-hidden", "true");
    svg.setAttribute("class", direction < 0 ? "ico ico-arrow-l" : "ico ico-arrow-r");
    const line = document.createElementNS("http://www.w3.org/2000/svg", "path");
    line.setAttribute("class", "ico-p ico-shaft");
    line.setAttribute("d", direction < 0 ? "M19 12H5" : "M5 12h14");
    const arrow = document.createElementNS("http://www.w3.org/2000/svg", "polyline");
    arrow.setAttribute("class", "ico-p ico-head");
    arrow.setAttribute("points", direction < 0 ? "12 19 5 12 12 5" : "12 5 19 12 12 19");
    svg.append(line, arrow);
    return svg;
  }

  function renderHistory(pane, history, go) {
    if (!history.target(-1) && !history.target(1)) return;
    const bar = pane.querySelector(":scope > .reader-actions");
    const nav = document.createElement("div");
    nav.className = bar ? "reader-history-nav" : "reader-navigation";
    nav.setAttribute("role", "navigation");
    nav.setAttribute("aria-label", "Message history");
    for (const [direction, action, label] of [[-1, "reader-back", "Back"], [1, "reader-forward", "Forward"]]) {
      const control = button(action, "", () => go(direction));
      control.classList.add("reader-history-btn");
      control.setAttribute("aria-label", label);
      control.title = label;
      control.appendChild(historyIcon(direction));
      control.disabled = !history.target(direction);
      nav.appendChild(control);
    }
    if (bar) bar.prepend(nav);
    else pane.appendChild(nav);
  }

  function renderConversation(pane, { email, rows, lookup, jump, current, returning, shownDate }) {
    const nav = document.createElement("section");
    nav.className = "reader-navigation";
    nav.setAttribute("aria-label", "Conversation navigation");
    const status = document.createElement("p");
    status.className = "hint";
    status.setAttribute("role", "status");
    const run = async action => {
      try { await action(); }
      catch (error) {
        if (!current() || !nav.isConnected) return;
        nav.hidden = false;
        status.textContent = error.message;
      }
    };
    const parent = email.replyParent;
    if (parent?.accountId === email.accountId && !sameSource(parent, email)) {
      nav.appendChild(button("reader-parent", "Open parent message", () => {
        if (current()) run(() => jump(parent));
      }));
    }
    const hasParent = nav.childElementCount > 0;
    nav.hidden = !hasParent;

    let known = rows ? attachments(email, rows) : null;
    if (known && !known.incomplete && !known.files.length) {
      if (hasParent) {
        nav.appendChild(status);
        pane.appendChild(nav);
      }
      return;
    }
    const panel = document.createElement("div");
    panel.id = "reader-conversation-files";
    panel.hidden = true;
    let loading = false;
    function close() {
      panel.hidden = true;
      nav.hidden = !hasParent;
      toggle.setAttribute("aria-expanded", "false");
      const opener = window.morrowCompactMail?.focusTarget(toggle) || toggle;
      (opener.hidden ? pane.querySelector(".reader-actions button:not([hidden]):not(:disabled)") : opener)
        ?.focus({ preventScroll: true });
    }
    const label = document.createElement("span");
    function updateLabel() {
      label.textContent = "Attachments in this conversation";
      if (known && !known.incomplete) {
        if (known.files.length) label.textContent += ` (${known.files.length})`;
        else toggle.hidden = true;
      }
    }
    const toggle = button("reader-conversation-files", "", () => run(async () => {
      if (!current()) return;
      if (!panel.hidden) {
        close();
        return;
      }
      if (loading) return;
      loading = true;
      status.textContent = "";
      try {
        // Let View close before moving focus into the list.
        const result = await (known || lookup().then(members => attachments(email, members)));
        if (!current() || !nav.isConnected) return;
        known = result;
        updateLabel();
        const coverage = document.createElement("p");
        coverage.className = "hint";
        coverage.tabIndex = -1;
        coverage.textContent = result.incomplete ? "Attachment metadata is incomplete for some downloaded messages."
          : result.files.length ? "Attachments in downloaded messages" : "No attachments in this downloaded conversation.";
        const list = document.createElement("ul");
        let selected;
        for (const { source, file, key } of result.files) {
          const item = document.createElement("li");
          const stamp = new Date(source.date);
          const date = source.date && !Number.isNaN(stamp.getTime()) ? shownDate(stamp) : "Unknown date";
          const label = [file.filename || "Attachment", source.from || "Unknown sender", date].join(" · ");
          const open = button("reader-attachment-source", label, () => {
            if (current()) run(() => jump(source, file));
          });
          open.dataset.attachmentKey = key;
          if (key === returning) selected = open;
          item.appendChild(open);
          list.appendChild(item);
        }
        panel.replaceChildren(coverage, list, button("reader-close-conversation-files", "Close attachment list", close));
        nav.hidden = false;
        panel.hidden = false;
        toggle.setAttribute("aria-expanded", "true");
        (selected || list.querySelector("button") || coverage).focus();
      } finally { loading = false; }
    }));
    panel.addEventListener("keydown", event => {
      if (event.key !== "Escape" || event.isComposing || event.keyCode === 229 || event.defaultPrevented) return;
      event.preventDefault();
      event.stopPropagation();
      close();
    });
    toggle.classList.add("icon-btn");
    toggle.appendChild(label);
    updateLabel();
    toggle.setAttribute("aria-controls", panel.id);
    toggle.setAttribute("aria-expanded", "false");
    pane.querySelector(":scope > .reader-actions").appendChild(toggle);
    nav.append(panel, status);
    pane.appendChild(nav);
    return toggle;
  }

  const api = { sameSource, history, attachments, renderHistory, renderConversation };
  if (typeof module === "object" && module.exports) module.exports = api;
  if (typeof window === "object") window.morrowReaderNavigation = api;
})();
