(function () {
  "use strict";

  let comparison;
  const SVG_NS = "http://www.w3.org/2000/svg";
  const labels = [["subject", "Subject"], ["to", "To"], ["cc", "Cc"], ["bcc", "Bcc"], ["body", "Message"]];

  function createIcon(kind) {
    const svg = document.createElementNS(SVG_NS, "svg");
    const cls = kind === "keep" ? "ico ico-check"
      : kind === "saved" ? "ico ico-download"
      : kind === "close" ? "ico ico-close"
      : "ico ico-copy";
    svg.setAttribute("class", cls);
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("width", "16");
    svg.setAttribute("height", "16");
    svg.setAttribute("fill", "none");
    svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-width", "2");
    svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("stroke-linejoin", "round");
    svg.setAttribute("aria-hidden", "true");
    if (kind === "keep") {
      const path = document.createElementNS(SVG_NS, "path");
      path.setAttribute("class", "ico-p");
      path.setAttribute("d", "M5 13l4 4L19 7");
      svg.append(path);
    } else if (kind === "saved") {
      const tray = document.createElementNS(SVG_NS, "path");
      tray.setAttribute("class", "ico-p");
      tray.setAttribute("d", "M4 17v2a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-2");
      const arrow = document.createElementNS(SVG_NS, "path");
      arrow.setAttribute("class", "ico-p ico-arrow");
      arrow.setAttribute("d", "M12 4v11m0 0l-4-4m4 4l4-4");
      svg.append(tray, arrow);
    } else if (kind === "close") {
      const cross = document.createElementNS(SVG_NS, "path");
      cross.setAttribute("class", "ico-p ico-cross");
      cross.setAttribute("d", "M6 6l12 12M18 6L6 18");
      svg.append(cross);
    } else {
      const back = document.createElementNS(SVG_NS, "rect");
      back.setAttribute("class", "ico-p ico-back");
      back.setAttribute("x", "9");
      back.setAttribute("y", "9");
      back.setAttribute("width", "11");
      back.setAttribute("height", "11");
      back.setAttribute("rx", "2");
      const front = document.createElementNS(SVG_NS, "path");
      front.setAttribute("class", "ico-p ico-front");
      front.setAttribute("d", "M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1");
      svg.append(back, front);
    }
    return svg;
  }

  function formatSavedDraftForCopy(savedView) {
    const parts = [];
    for (const [field, label] of labels) {
      const value = String(savedView[field] || "").trim();
      if (!value) continue;
      parts.push(field === "body" ? `\n${value}` : `${label}: ${value}`);
    }
    return parts.join("\n").trim();
  }

  function reuseSeed(draft) {
    const template = document.createElement("template");
    template.innerHTML = draft.htmlBody || "";
    const html = template.content;
    if (draft.hasEmbeddedContent || html.querySelector("img, picture, svg, audio, video, object, embed, iframe, canvas, [background], [data-compose-reply-quote]")
        || Array.from(html.querySelectorAll("[style]")).some(node => /\burl\s*\(/i.test(node.getAttribute("style")))) {
      throw new Error("This draft has embedded content that cannot be reused. Copy its wording manually.");
    }
    return {
      title: "New message from draft", kind: "new", accountId: draft.accountId,
      subject: draft.subject, body: draft.textBody, htmlBody: draft.htmlBody,
      skipRecipientDefaults: true, preserveDraftWording: true,
    };
  }

  function openModal(dialog) {
    const motion = typeof window !== "undefined" ? window.morrowMotion : null;
    if (motion?.openModal) motion.openModal(dialog);
    else if (!dialog.open) dialog.showModal();
  }

  function closeModal(dialog, immediate = false) {
    const motion = typeof window !== "undefined" ? window.morrowMotion : null;
    if (motion?.closeModal) return motion.closeModal(dialog, immediate ? { immediate: true } : undefined);
    if (dialog.open) dialog.close();
    return Promise.resolve();
  }

  function close(immediate = false) {
    if (!comparison) return Promise.resolve();
    if (immediate) {
      const old = comparison;
      comparison = null;
      void closeModal(old, true);
      if (old.isConnected) old.remove();
      return Promise.resolve();
    }
    if (comparison.open) return closeModal(comparison, false);
    return Promise.resolve();
  }

  function comparisonText({ htmlBody, textBody }) {
    if (!htmlBody) return (textBody || "").replace(/\r\n?/g, "\n");
    // Parse off-document. Compare the same copyable wording on both sides,
    // keeping table cells separate and retaining every explicit line break.
    const template = document.createElement("template");
    template.innerHTML = htmlBody;
    const chunks = [];
    let blockBreak = false;

    function append(text) {
      if (!text) return;
      if (blockBreak && chunks.length && !chunks.at(-1).endsWith("\n")) chunks.push("\n");
      blockBreak = false;
      chunks.push(text);
    }

    function visit(node) {
      if (node.nodeType === 3) {
        append(node.data);
        return;
      }
      if (node.nodeType !== 1 || node.matches("script, style, head, template")) return;
      if (node.matches("br")) {
        append("\n");
        return;
      }
      // Enter can put the next line in a div after an inline text node.
      const block = node.matches("p, div, tr, li, h1, h2, h3, h4, h5, h6, blockquote");
      if (block) blockBreak = true;
      for (const child of node.childNodes) visit(child);
      if (block) blockBreak = true;
      if (node.matches("td, th") && node.nextElementSibling?.matches("td, th")) append(" ");
    }

    for (const child of template.content.childNodes) visit(child);
    return chunks.join("").replace(/\u00a0/g, " ").trim();
  }

  function compare(local, saved, restoreFocus, options = {}) {
    void close(true);
    const rawLocal = local || {};
    const rawSaved = saved || {};
    const localView = { ...rawLocal, body: comparisonText(rawLocal) };
    const savedView = { ...rawSaved, body: comparisonText(rawSaved) };
    const dialog = document.createElement("dialog");
    dialog.className = "compose-draft-comparison";
    dialog.setAttribute("aria-label", "Compare draft versions");

    const head = document.createElement("div");
    head.className = "compose-draft-head";
    const title = document.createElement("h2");
    title.textContent = "Compare draft versions";
    head.append(createIcon("compare"), title);

    const hasUseSaved = typeof options?.onUseSaved === "function";
    const hasKeepLocal = typeof options?.onKeepLocal === "function";
    const hint = document.createElement("p");
    hint.className = "compose-draft-hint";
    hint.textContent = hasUseSaved
      ? "Choose a version below, or copy wording from either column."
      : "Keep your unsaved edits, or copy the newer saved draft below.";

    const columns = document.createElement("div");
    columns.className = "compose-draft-versions";
    for (const [heading, version] of [["Your unsaved edits", localView], ["Newer saved draft", savedView]]) {
      const section = document.createElement("section");
      const name = document.createElement("h3");
      name.textContent = heading;
      section.append(name);
      for (const [field, label] of labels) {
        const changed = localView[field] !== savedView[field];
        const control = document.createElement("label");
        if (changed) control.className = "is-changed";
        control.textContent = label + (changed ? " (changed)" : "");
        const text = document.createElement("textarea");
        text.setAttribute("aria-label", heading + " · " + label);
        text.readOnly = true;
        text.rows = field === "body" ? 8 : 2;
        text.value = version[field] || "";
        control.append(text);
        section.append(control);
      }
      columns.append(section);
    }

    const busyOverlay = document.createElement("div");
    busyOverlay.className = "compose-draft-busy";
    busyOverlay.setAttribute("role", "status");
    busyOverlay.setAttribute("aria-live", "polite");
    busyOverlay.hidden = true;
    const spinner = document.createElement("span");
    spinner.className = "compose-draft-spin";
    spinner.setAttribute("aria-hidden", "true");
    const busyLabel = document.createElement("span");
    busyLabel.textContent = "Applying draft…";
    busyOverlay.append(spinner, busyLabel);

    const actions = document.createElement("div");
    actions.className = "compose-draft-actions row";

    const keepBtn = document.createElement("button");
    keepBtn.type = "button";
    keepBtn.className = "primary compose-draft-keep";
    keepBtn.dataset.action = "keep-local";
    keepBtn.append(createIcon("keep"), "Keep my version");

    const secondaryBtn = document.createElement("button");
    secondaryBtn.type = "button";
    if (hasUseSaved) {
      secondaryBtn.className = "ghost compose-draft-use-saved";
      secondaryBtn.dataset.action = "use-saved";
      secondaryBtn.append(createIcon("saved"), "Use saved draft");
    } else {
      secondaryBtn.className = "ghost compose-draft-copy-saved";
      secondaryBtn.dataset.action = "copy-saved";
      secondaryBtn.append(createIcon("compare"), "Copy saved draft");
    }

    const feedback = document.createElement("span");
    feedback.className = "compose-draft-feedback";
    feedback.setAttribute("role", "status");
    feedback.setAttribute("aria-live", "polite");

    const done = document.createElement("button");
    done.type = "button";
    done.className = "ghost compose-draft-close";
    done.dataset.action = "close";
    done.autofocus = true;
    done.append(createIcon("close"), "Close comparison");

    let resolving = false;
    function setBusy(active, message) {
      resolving = active;
      busyOverlay.hidden = !active;
      if (message) busyLabel.textContent = message;
      keepBtn.disabled = active;
      secondaryBtn.disabled = active;
      done.disabled = active;
      if (active) dialog.setAttribute("aria-busy", "true");
      else dialog.removeAttribute("aria-busy");
    }

    async function runResolution(kind) {
      if (resolving || dialog.dataset.closing === "1") return;
      const customHandler = kind === "saved" ? options?.onUseSaved : options?.onKeepLocal;
      if (typeof customHandler === "function") {
        setBusy(true, kind === "saved" ? "Applying saved draft…" : "Keeping your version…");
        try {
          await customHandler(kind === "saved" ? rawSaved : rawLocal);
          if (comparison === dialog) {
            setBusy(false);
            void close();
          }
        } catch {
          if (comparison === dialog) setBusy(false);
        }
        return;
      }
      if (kind === "keep" && !hasKeepLocal) {
        // Without a revision-aware callback from the caller, keep local edits and
        // preserve the caller's conflict status untouched.
        void close();
      }
    }

    async function copySavedDraft() {
      if (resolving || dialog.dataset.closing === "1") return;
      const text = formatSavedDraftForCopy(savedView);
      const nav = (typeof window !== "undefined" && window.navigator)
        || (typeof navigator !== "undefined" ? navigator : null);
      try {
        if (typeof nav?.clipboard?.writeText === "function") {
          await nav.clipboard.writeText(text);
          if (comparison === dialog) feedback.textContent = "Copied saved draft.";
          return;
        }
      } catch { /* Fall through to manual copy guidance. */ }
      if (comparison === dialog) feedback.textContent = "Select and copy text from the column above.";
    }

    keepBtn.addEventListener("click", () => { void runResolution("keep"); });
    secondaryBtn.addEventListener("click", () => {
      if (hasUseSaved) void runResolution("saved");
      else void copySavedDraft();
    });
    done.addEventListener("click", () => {
      if (!resolving) void close();
    });

    actions.append(keepBtn, secondaryBtn, feedback, done);
    const body = document.createElement("div");
    body.className = "compose-draft-body";
    body.append(head, hint, columns, actions);
    dialog.append(body, busyOverlay);
    dialog.addEventListener("cancel", event => {
      event.preventDefault();
      if (!resolving) void close();
    });
    dialog.addEventListener("close", () => {
      const isCurrent = comparison === dialog;
      if (isCurrent) comparison = null;
      dialog.remove();
      if (isCurrent) restoreFocus?.();
    });
    document.body.append(dialog);
    comparison = dialog;
    openModal(dialog);
  }

  window.morrowComposeDraftTools = { reuseSeed, compare, close: () => close(false) };
})();
