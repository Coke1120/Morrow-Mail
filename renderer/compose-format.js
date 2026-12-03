// Converts between editable Compose DOM and the stored/sent HTML body.
(() => {
  "use strict";

  // Fixed outgoing equivalents of the renderer's mail body typography tokens.
  const sendBodyStyle = { "font-size": "medium", "line-height": "1.45" };
  const sendBodyStyleText = Object.entries(sendBodyStyle)
    .map(([name, value]) => `${name}: ${value};`).join(" ");

  function isBlank(html) {
    const value = String(html || "").replace(/\s+/g, "").toLowerCase();
    return !value || value === "<br>" || value === "<br/>" || value === "<div><br></div>" || value === "<div><br/></div>" || value === "<p><br></p>" || value === "<p><br/></p>";
  }

  function preserveComposeWhitespace(root) {
    const edits = [];
    let startsLine = true;
    let spaces = [];

    function flushSpaces(endsLine) {
      const length = spaces.reduce((sum, { parts, index }) => sum + parts[index].length, 0);
      let offset = 0;
      for (const { parts, index } of spaces) {
        parts[index] = parts[index].replace(/ /g, () => {
          const nonbreaking = offset % 2 === (startsLine ? 0 : 1) || (endsLine && offset === length - 1);
          offset++;
          return nonbreaking ? "\u00a0" : " ";
        });
      }
      spaces = [];
    }

    function lineBoundary() {
      flushSpaces(true);
      startsLine = true;
    }

    function visit(node) {
      if (node.nodeType === 3) {
        if (node.parentElement?.matches("table, thead, tbody, tfoot, tr, colgroup")) return;
        const parts = node.data.split(/( +|\n)/);
        edits.push({ node, parts });
        for (let index = 0; index < parts.length; index++) {
          const part = parts[index];
          if (part === "\n") lineBoundary();
          else if (part.startsWith(" ")) spaces.push({ parts, index });
          else if (part) {
            flushSpaces(false);
            startsLine = false;
          }
        }
        return;
      }
      if (node.nodeType !== 1) return;
      if (node.matches("br, hr, pre, [data-compose-reply-html], blockquote[type=cite]")) {
        lineBoundary();
        return;
      }
      const block = node.matches("div, p, ul, ol, li, blockquote, table, thead, tbody, tfoot, tr, td, th, caption, h1, h2, h3, h4, h5, h6, center");
      if (block) lineBoundary();
      for (const child of node.childNodes) visit(child);
      if (block) lineBoundary();
      if (node.matches("img")) {
        flushSpaces(false);
        startsLine = false;
      }
    }

    for (const child of root.childNodes) visit(child);
    lineBoundary();
    for (const { node, parts } of edits) {
      if (!parts.includes("\n") && parts.join("") === node.data) continue;
      const replacement = document.createDocumentFragment();
      for (const part of parts) {
        if (part) replacement.appendChild(part === "\n" ? document.createElement("br") : document.createTextNode(part));
      }
      node.replaceWith(replacement);
    }
  }

  function applyComposeSendLayout(root) {
    const quoteSelector = "[data-compose-reply-html], blockquote[type=cite]";
    for (const quote of root.querySelectorAll(quoteSelector)) {
      quote.setAttribute("type", "cite");
      quote.style.whiteSpace ||= "normal";
      quote.style.backgroundColor ||= "#fff";
      quote.style.color ||= "#1c1c1c";
    }
    for (const quote of root.querySelectorAll("[data-compose-reply-quote]")) {
      quote.style.marginTop ||= "1em";
      quote.style.paddingLeft ||= "10px";
      quote.style.borderLeft ||= "2px solid #83938b";
    }
    for (const node of root.querySelectorAll("p, ul, ol")) {
      const quoted = !!node.closest(quoteSelector);
      if (node.localName === "p") {
        node.style.marginTop ||= "0";
        node.style.marginBottom ||= quoted ? "0.75em" : "0.45em";
      } else if (!quoted) {
        node.style.marginTop ||= "0.35em";
        node.style.marginBottom ||= "0.35em";
        node.style.paddingLeft ||= "1.4em";
      }
    }
  }

  function capture(editor, policy = "editor-readback") {
    if (!editor || editor.nodeType !== 1 || isBlank(editor.innerHTML)) return "";
    try {
      // The clone keeps the live editor, caret, and Chromium Undo history intact.
      const copy = editor.cloneNode(true);
      for (const node of copy.querySelectorAll("[data-mail-style]")) node.removeAttribute("data-mail-style");
      preserveComposeWhitespace(copy);
      applyComposeSendLayout(copy);
      return window.morrowMailSanitizer.serialize(copy.innerHTML, policy);
    } catch (error) {
      if (policy !== "editor-readback") throw error;
      return "";
    }
  }

  function serialize(rich, plainQuote) {
    let content = rich.trim();
    if (plainQuote) {
      const quote = document.createElement("div");
      quote.textContent = plainQuote;
      preserveComposeWhitespace(quote);
      content = [content, quote.innerHTML].filter(Boolean).join("<br><br>");
    }
    return `<div data-compose-send-body="" style="${sendBodyStyleText}">${content}</div>`;
  }

  function savedWrapper(fragment) {
    const roots = Array.from(fragment.childNodes).filter(node =>
      node.nodeType !== 8 && !(node.nodeType === 3 && /^[\t\n\f\r ]*$/.test(node.data)));
    if (roots.length !== 1) return null;
    const [root] = roots;
    if (root.nodeType !== 1 || root.namespaceURI !== "http://www.w3.org/1999/xhtml"
        || root.localName !== "div" || root.getAttribute("data-compose-send-body") !== "") return null;
    // A provider may reorder or remove the wrapper's base style. Preserve any
    // other root attributes or authored styles as part of the message instead.
    if (Array.from(root.attributes).some(({ name }) => name !== "data-compose-send-body" && name !== "data-mail-style")) return null;
    const css = window.morrowMailSanitizer.inlineStyle(root);
    const baseStyle = css.split(";").filter(part => part.trim()).every(part => {
      const [key, value, extra] = part.toLowerCase().split(":").map(field => field.trim());
      return extra === undefined && Object.hasOwn(sendBodyStyle, key) && sendBodyStyle[key] === value;
    });
    return baseStyle ? root : null;
  }

  function hydrate(editor, html) {
    const fragment = window.morrowMailSanitizer.parse(html);
    const wrapper = savedWrapper(fragment);
    editor.replaceChildren();
    window.morrowMailSanitizer.append(editor, wrapper || fragment, wrapper ? "saved-compose" : "editor-input");
  }

  window.morrowComposeFormat = Object.freeze({ capture, serialize, hydrate, isBlank });
})();
