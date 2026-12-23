(() => {
  "use strict";

  const protectedContent = "[data-compose-signature], [data-compose-reply-quote], blockquote, [contenteditable=false], [hidden]";
  const blocks = "div, p, ul, ol, li, table, thead, tbody, tfoot, tr, td, th, colgroup, caption, pre, h1, h2, h3, h4, h5, h6, center";
  const textBlocks = "div, p, li, td, th, pre, h1, h2, h3, h4, h5, h6, center";
  const appearance = ["font-family", "font-size", "color", "background-color", "background-image",
    "background-repeat", "background-position", "background-size", "background-attachment", "background-origin", "background-clip"];
  const legacyAppearance = ["face", "size", "color", "bgcolor"];
  const elementAt = node => node.nodeType === Node.ELEMENT_NODE ? node : node.parentElement;

  function authored(editor, range) {
    return range && editor.contains(range.commonAncestorContainer)
      && !elementAt(range.startContainer)?.closest(protectedContent)
      && !elementAt(range.endContainer)?.closest(protectedContent)
      && !Array.from(editor.querySelectorAll(protectedContent)).some(node => range.intersectsNode(node));
  }

  function restoreQuoteStyles(editor) {
    const apply = window.morrowMailSanitizer?.applyEditorStyle;
    if (!apply || typeof editor.querySelectorAll !== "function") return;
    for (const node of editor.querySelectorAll("[data-compose-reply-quote][data-mail-style], [data-compose-reply-quote] [data-mail-style]")) {
      if (node.hasAttribute("style")) continue;
      const css = node.getAttribute("data-mail-style");
      if (css) apply(node, css);
    }
  }

  function insertHTML(editor, range, holder) {
    editor.focus();
    const selection = document.getSelection();
    selection.removeAllRanges();
    selection.addRange(range);
    for (const element of holder.querySelectorAll("[style][data-mail-style]")) {
      element.removeAttribute("data-mail-style");
    }
    const applied = document.execCommand("insertHTML", false, window.morrowMailSanitizer.parkStyles(holder.innerHTML));
    if (applied) restoreQuoteStyles(editor);
    return applied;
  }

  function appearanceWrapper(copy) {
    const wrapper = document.createElement(copy.localName === "font" ? "font" : "span");
    const style = copy.getAttribute("style") ?? window.morrowMailSanitizer.inlineStyle(copy);
    if (style && !copy.hasAttribute("style")) window.morrowMailSanitizer.applyEditorStyle(copy, style);
    for (const property of appearance) {
      const value = copy.style.getPropertyValue(property);
      if (!value) continue;
      wrapper.style.setProperty(property, value, copy.style.getPropertyPriority(property));
      copy.style.removeProperty(property);
    }
    for (const attribute of legacyAppearance) {
      if (!copy.hasAttribute(attribute)) continue;
      wrapper.setAttribute(attribute, copy.getAttribute(attribute));
      copy.removeAttribute(attribute);
    }
    if (!wrapper.attributes.length) return null;
    copy.removeAttribute("data-mail-style");
    return wrapper;
  }

  function wrap(node, styles) {
    for (const style of styles.slice().reverse()) {
      const parent = style.cloneNode(false);
      parent.appendChild(node);
      node = parent;
    }
    return node;
  }

  function trimEmptyRangeEdges(editor, range) {
    if (!range || range.collapsed) return range;
    // A caret inside the start of the next paragraph intersects that
    // paragraph's node even when the range selects none of its content.
    while (range.endContainer !== editor && range.endOffset === 0) {
      range.setEndBefore(range.endContainer);
    }
    while (range.startContainer !== editor) {
      const node = range.startContainer;
      const length = node.nodeType === Node.TEXT_NODE ? node.length : node.childNodes.length;
      if (range.startOffset !== length) break;
      range.setStartAfter(node);
    }
    return range;
  }

  function clearAppearance(source, range, inherited) {
    const selected = range.intersectsNode(source);
    if (source.nodeType === Node.TEXT_NODE) {
      if (!selected) return wrap(source.cloneNode(), inherited);
      const from = range.startContainer === source ? range.startOffset : 0;
      const to = range.endContainer === source ? range.endOffset : source.length;
      const parts = document.createDocumentFragment();
      if (from) parts.append(wrap(document.createTextNode(source.data.slice(0, from)), inherited));
      parts.append(source.data.slice(from, to));
      if (to < source.length) parts.append(wrap(document.createTextNode(source.data.slice(to)), inherited));
      return parts;
    }
    if (source.nodeType !== Node.ELEMENT_NODE) return source.cloneNode(true);
    if (!selected && (!inherited.length || !source.matches(blocks))) return wrap(source.cloneNode(true), inherited);

    const copy = source.cloneNode(false);
    let outside = inherited;
    if (selected) {
      const appearance = appearanceWrapper(copy);
      if (appearance && (range.comparePoint(source, 0) < 0
          || range.comparePoint(source, source.childNodes.length) > 0)) {
        outside = [...inherited, appearance];
      }
    }
    for (const child of source.childNodes) copy.append(clearAppearance(child, range, outside));
    return copy;
  }

  function cloneRange(container, copy, range) {
    function find(node) {
      if (node === container) return copy;
      const parent = node.parentNode;
      return find(parent).childNodes[Array.prototype.indexOf.call(parent.childNodes, node)];
    }
    const clone = document.createRange();
    clone.setStart(find(range.startContainer), range.startOffset);
    clone.setEnd(find(range.endContainer), range.endOffset);
    return clone;
  }

  function linkTarget(editor, range) {
    const start = elementAt(range.startContainer).closest("a");
    const end = elementAt(range.endContainer).closest("a");
    let anchor = start && start === end ? start : null;
    if (!anchor && range.startContainer === range.endContainer && range.endOffset === range.startOffset + 1) {
      const selected = range.startContainer.childNodes[range.startOffset];
      if (selected?.localName === "a") anchor = selected;
    }
    const blockAt = node => elementAt(node).closest(textBlocks);
    const block = blockAt(anchor || range.startContainer) || editor;
    if (anchor ? anchor.querySelector(blocks) : (
      [...editor.querySelectorAll("a")].some(link => range.intersectsNode(link))
      || blockAt(range.startContainer) !== blockAt(range.endContainer)
      || range.cloneContents().querySelector(blocks + ", br, hr, img")
    )) return null;
    return { anchor, block };
  }

  function changeLabel(anchor, label) {
    if (label === anchor.textContent) return;
    const walker = document.createTreeWalker(anchor, NodeFilter.SHOW_TEXT);
    const first = walker.nextNode();
    if (!first) {
      anchor.append(label);
      return;
    }
    first.data = label;
    while (walker.nextNode()) walker.currentNode.data = "";
  }

  function applyLink(editor, range, target, label, href) {
    const anchor = document.createElement("a");
    const holder = document.createElement("div");
    if (href) anchor.setAttribute("href", href);
    if (!target.anchor && range.collapsed) {
      anchor.textContent = label;
      holder.append(anchor);
      return insertHTML(editor, range, holder);
    }
    const { block } = target;
    const copy = block.cloneNode(true);
    const affected = range.cloneRange();
    if (target.anchor) affected.selectNode(target.anchor);
    const edit = cloneRange(block, copy, affected);
    if (target.anchor) {
      const existing = edit.startContainer.childNodes[edit.startOffset];
      if (!href) existing.replaceWith(...existing.childNodes);
      else {
        existing.setAttribute("href", href);
        changeLabel(existing, label);
      }
    } else {
      anchor.append(edit.extractContents());
      changeLabel(anchor, label);
      edit.insertNode(anchor);
    }
    const replacement = document.createRange();
    replacement.selectNodeContents(block);
    holder.append(...copy.childNodes);
    return insertHTML(editor, replacement, holder);
  }

  function safeHref(value) {
    if (/[\u0000-\u001f\u007f]/.test(value)) return "";
    const href = window.morrowMailSanitizer.href(value);
    if (!href) return "";
    try {
      const url = new URL(href);
      if (url.protocol === "mailto:") return url.pathname ? href : "";
      return /^https?:\/\/[^/\\]/i.test(href) && url.hostname ? href : "";
    } catch { return ""; }
  }

  function mount({ compose, editor, bar, available, session, notify }) {
    const $ = id => document.getElementById(id);
    const dialog = $("compose-link");
    const form = $("compose-link-form");
    const label = $("compose-link-label");
    const address = $("compose-link-address");
    const error = $("compose-link-error");
    const remove = $("compose-link-remove");
    let remembered = null, editing = null;

    function selection() {
      const current = document.getSelection();
      const range = current?.rangeCount ? current.getRangeAt(0) : null;
      return range && editor.contains(range.commonAncestorContainer) ? range.cloneRange() : null;
    }

    editor.addEventListener("focusout", () => {
      remembered = { range: selection(), session: session() };
    });
    compose.addEventListener("focusin", event => {
      if (event.target !== editor && !bar.contains(event.target)) remembered = null;
    });

    function currentRange() {
      return document.activeElement === editor ? selection()
        : remembered?.session === session() ? remembered.range : selection();
    }

    function close(options = {}) {
      const currentEditing = editing;
      const restore = options.restoreFocus !== false;
      const finalize = () => {
        if (editing !== currentEditing) return;
        if (restore && currentEditing?.session === session() && compose.open && editor.isContentEditable && editor.innerHTML === currentEditing.html) {
          editor.focus();
          const current = document.getSelection();
          current.removeAllRanges();
          current.addRange(currentEditing.range);
        }
        editing = null;
      };
      if (!dialog.open) {
        finalize();
        return Promise.resolve();
      }
      const motion = typeof window !== "undefined" ? window.morrowMotion : null;
      const closing = motion?.closeModal
        ? motion.closeModal(dialog, options.immediate ? { immediate: true } : undefined)
        : (dialog.close(), Promise.resolve());
      if (!dialog.open) {
        finalize();
        return closing;
      }
      return closing.then(() => {
        if (!dialog.open) finalize();
      });
    }

    function report(message, invalid) {
      error.textContent = message;
      (invalid === label ? address : label).removeAttribute("aria-invalid");
      if (invalid) {
        invalid.setAttribute("aria-invalid", "true");
        invalid.focus();
      }
    }

    $("compose-link-open").addEventListener("click", () => {
      if (!available()) return;
      if (dialog.open && dialog.dataset.closing !== "1") return;
      const range = currentRange();
      const target = authored(editor, range) && linkTarget(editor, range);
      if (!target) {
        notify("Place the cursor in your message or select text within one paragraph.");
        return;
      }
      editing = { range, target, session: session(), html: editor.innerHTML };
      label.value = target.anchor?.textContent ?? range.toString();
      address.value = target.anchor?.getAttribute("href") || "";
      remove.hidden = !target.anchor;
      address.removeAttribute("aria-invalid");
      report("");
      const motion = typeof window !== "undefined" ? window.morrowMotion : null;
      if (motion?.openModal) motion.openModal(dialog);
      else if (!dialog.open) dialog.showModal();
      (label.value ? address : label).focus();
    });

    function commitLink(unlink) {
      if (dialog.dataset.closing === "1") return;
      if (!editing || !available() || editing.session !== session() || editing.html !== editor.innerHTML
          || !authored(editor, editing.range)) {
        report("The draft changed. Cancel and choose the link again.");
        return;
      }
      const href = unlink ? "" : safeHref(address.value);
      if (!unlink && !label.value.trim()) return report("Enter the text to display.", label);
      if (!unlink && !href) return report("Enter a valid https://, http://, or mailto: address.", address);
      const { range, target } = editing;
      const expectedSession = editing.session;
      const expectedHtml = editing.html;
      const labelText = label.value;
      const afterClose = close({ restoreFocus: false });
      const finishApply = () => {
        if (dialog.open || !available() || session() !== expectedSession || editor.innerHTML !== expectedHtml
            || !authored(editor, range)) {
          notify("The draft changed. Choose the link again.");
          return;
        }
        if (!applyLink(editor, range, target, labelText, href)) notify("Could not change the link.");
      };
      if (!dialog.open) finishApply();
      else void afterClose.then(finishApply);
    }

    form.addEventListener("submit", event => {
      event.preventDefault();
      commitLink(false);
    });
    form.addEventListener("keydown", event => {
      if (event.key !== "Enter" || event.isComposing || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey
          || (event.target !== label && event.target !== address)) return;
      event.preventDefault();
      form.requestSubmit();
    });
    remove.addEventListener("click", () => commitLink(true));
    $("compose-link-cancel").addEventListener("click", () => { void close(); });
    dialog.addEventListener("cancel", event => {
      event.preventDefault();
      void close();
    });
    dialog.addEventListener("close", () => {
      if (!dialog.open && editing) editing = null;
    });
    compose.addEventListener("close", () => {
      if (compose.open) return;
      remembered = null;
      if (dialog.open) void close({ immediate: true, restoreFocus: false });
    });

    $("compose-clear-format").addEventListener("click", () => {
      if (!available()) return;
      const range = trimEmptyRangeEdges(editor, currentRange());
      if (!authored(editor, range) || range.collapsed || !range.toString().trim()) {
        notify("Select the text you want to clear in the message body.");
        return;
      }
      const holder = document.createElement("div");
      for (const node of editor.childNodes) holder.append(clearAppearance(node, range, []));
      if (holder.innerHTML === editor.innerHTML) return;
      // Inserting a list fragment inside a partially selected list causes
      // Chromium to merge it with the destination list. Replace the body in
      // one native operation to keep its paragraph and list boundaries.
      const replacement = document.createRange();
      replacement.selectNodeContents(editor);
      if (!insertHTML(editor, replacement, holder)) notify("Could not clear the selected formatting.");
    });
  }

  window.morrowComposeSelectionFormat = Object.freeze({ mount, authored });
})();
