((root, factory) => {
  const preview = factory();
  if (typeof module === "object" && module.exports) module.exports = preview;
  else root.morrowAttachedMessage = preview;
})(globalThis, () => {
  "use strict";

  function matches(file) {
    const mime = String(file?.mimeType || file?.contentType || "").split(";", 1)[0].trim().toLowerCase();
    return mime === "message/rfc822" || /\.eml$/i.test(file?.filename || file?.name || "");
  }

  function render(panel, message, formatDate) {
    const element = (tag, text) => {
      const node = document.createElement(tag);
      if (text !== undefined) node.textContent = text;
      return node;
    };
    const headings = element("dl");
    for (const [label, value] of [
      ["From", message.from || "Unknown sender"],
      ["Subject", message.subject || "(no subject)"],
      ["Date", message.date ? formatDate(message.date) : "Unknown date"],
    ]) headings.append(element("dt", label), element("dd", value));

    const body = element("div");
    body.className = "body is-html";
    if (message.htmlBody) {
      try {
        window.morrowMailSanitizer.append(body, message.htmlBody, "editable-quote");
        for (const link of body.querySelectorAll("a[href]")) {
          link.removeAttribute("href");
          link.removeAttribute("target");
        }
      } catch { body.replaceChildren(); }
    }
    if (!body.hasChildNodes()) {
      body.className = "body is-plain";
      body.textContent = message.textBody || (message.truncated ? "No message text is available within the preview limit." : "(empty message)");
    }

    panel.replaceChildren(element("h3", "Attached message"), headings, body);
    if (message.files.length) {
      const files = element("ul");
      for (const name of message.files) files.appendChild(element("li", name));
      panel.append(element("h4", "Attachments in this message"), files);
    }
    if (message.truncated) panel.appendChild(element("p", "Preview shortened because this message is large."));
    panel.hidden = false;
  }

  return Object.freeze({ matches, render });
});
