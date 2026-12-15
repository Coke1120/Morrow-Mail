(function () {
  "use strict";

  let comparison;
  const labels = [["subject", "Subject"], ["to", "To"], ["cc", "Cc"], ["bcc", "Bcc"], ["body", "Message"]];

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

  function compare(local, saved, restoreFocus) {
    void close(true);
    local = { ...local, body: comparisonText(local) };
    saved = { ...saved, body: comparisonText(saved) };
    const dialog = document.createElement("dialog");
    dialog.className = "compose-draft-comparison";
    dialog.setAttribute("aria-label", "Compare draft versions");
    const title = document.createElement("h2");
    title.textContent = "Compare draft versions";
    const hint = document.createElement("p");
    hint.textContent = "Select and copy any wording you want to keep. Close to return to your unsaved edits.";
    const columns = document.createElement("div");
    columns.className = "compose-draft-versions";
    for (const [heading, version] of [["Your unsaved edits", local], ["Newer saved draft", saved]]) {
      const section = document.createElement("section");
      const name = document.createElement("h3");
      name.textContent = heading;
      section.append(name);
      for (const [field, label] of labels) {
        const control = document.createElement("label");
        control.textContent = label + (local[field] === saved[field] ? "" : " (changed)");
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
    const done = document.createElement("button");
    done.type = "button";
    done.textContent = "Close comparison";
    done.autofocus = true;
    done.addEventListener("click", () => { void close(); });
    dialog.append(title, hint, columns, done);
    dialog.addEventListener("cancel", event => {
      event.preventDefault();
      void close();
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
