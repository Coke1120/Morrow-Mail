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

  function dispatchFieldEvents(el, events) {
    if (!el || typeof el.dispatchEvent !== "function") return;
    const EventCtor = (typeof window !== "undefined" && window.Event) || globalThis.Event;
    for (const type of events) {
      el.dispatchEvent(new EventCtor(type, { bubbles: true }));
    }
  }

  function setComposeNotice(text) {
    const status = document.getElementById("compose-status");
    if (!status) return;
    status.textContent = text;
    status.classList.remove("error");
  }

  function fillEditorPlain(editor, text) {
    editor.replaceChildren();
    const lines = String(text || "").replace(/\r\n?/g, "\n").split("\n");
    for (const line of lines) {
      const p = document.createElement("p");
      if (line) p.append(document.createTextNode(line));
      else p.append(document.createElement("br"));
      editor.append(p);
    }
  }

  function applySavedDraftToCompose(rawSaved, savedView) {
    const compose = document.getElementById("compose");
    if (!compose || !compose.open) return false;

    const fieldMap = [
      ["compose-subject", savedView.subject || "", ["input", "change"]],
      ["compose-to", savedView.to || "", ["input", "change"]],
      ["compose-cc", savedView.cc || "", ["input", "change"]],
      ["compose-bcc", savedView.bcc || "", ["input", "change"]],
    ];
    for (const [id, value, events] of fieldMap) {
      const input = document.getElementById(id);
      if (!input || input.disabled || input.readOnly) continue;
      input.value = value;
      dispatchFieldEvents(input, events);
    }

    for (const [field, value] of [["cc", savedView.cc], ["bcc", savedView.bcc]]) {
      const hasValue = Boolean(String(value || "").trim());
      if (!hasValue) continue;
      const row = document.getElementById("compose-" + field + "-row");
      const toggle = document.getElementById("compose-show-" + field);
      if (row) row.hidden = false;
      if (toggle) {
        toggle.hidden = true;
        toggle.setAttribute("aria-expanded", "true");
      }
    }

    if (typeof window !== "undefined") {
      window.morrowComposeRecipientMove?.refresh?.();
      window.morrowComposeRecipientPaste?.refresh?.();
    }

    const editor = document.getElementById("compose-editor");
    if (editor && editor.isContentEditable !== false) {
      const format = typeof window !== "undefined" ? window.morrowComposeFormat : null;
      if (rawSaved?.htmlBody && typeof format?.hydrate === "function") {
        format.hydrate(editor, rawSaved.htmlBody);
      } else {
        fillEditorPlain(editor, savedView.body || "");
      }
      dispatchFieldEvents(editor, ["input"]);
    }

    const bodyInput = document.getElementById("compose-body");
    if (bodyInput && !bodyInput.disabled && !bodyInput.readOnly) {
      bodyInput.value = savedView.body || "";
      dispatchFieldEvents(bodyInput, ["input", "change"]);
    }

    setComposeNotice("Loaded saved draft.");
    return true;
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

    const hint = document.createElement("p");
    hint.className = "compose-draft-hint";
    hint.textContent = "Choose a version below, or copy wording from either column.";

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

    const useSavedBtn = document.createElement("button");
    useSavedBtn.type = "button";
    useSavedBtn.className = "ghost compose-draft-use-saved";
    useSavedBtn.dataset.action = "use-saved";
    useSavedBtn.append(createIcon("saved"), "Use saved draft");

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
      useSavedBtn.disabled = active;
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
      if (kind === "saved") {
        applySavedDraftToCompose(rawSaved, savedView);
      } else {
        setComposeNotice("Kept your version.");
      }
      void close();
    }

    keepBtn.addEventListener("click", () => { void runResolution("keep"); });
    useSavedBtn.addEventListener("click", () => { void runResolution("saved"); });
    done.addEventListener("click", () => {
      if (!resolving) void close();
    });

    actions.append(keepBtn, useSavedBtn, done);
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
