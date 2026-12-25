(function () {
  "use strict";

  let mounted;
  const dialogId = "reader-links-dialog";
  const clipped = /^(hidden|clip)$/;
  const asciiEdgeSpace = /^[ \t\r\n\f]+|[ \t\r\n\f]+$/g;
  const idnDomainChars = /^[a-z0-9.\-\u0080-\u{10ffff}]+$/iu;
  const unsafeLinkText = /[\p{Cc}\p{Cf}\u2028\u2029]/u;
  const unsafeBodyText = /(?![\t\n\r])[\p{Cc}\p{Cf}\u2028\u2029]/u;
  const trimAscii = value => String(value || "").replace(asciiEdgeSpace, "");

  function mailtoSeed(rawAddress) {
    const invalid = new Error("Invalid email link.");
    const address = trimAscii(rawAddress);
    if (!/^mailto:/i.test(address) || address.length > 4096 || /[\s#]/u.test(address)) throw invalid;
    const decode = (text, allowBodyWhitespace = false) => {
      let decoded;
      try { decoded = decodeURIComponent(text); } catch { throw invalid; }
      if (allowBodyWhitespace) {
        if (unsafeBodyText.test(decoded)) throw invalid;
        return decoded.replace(/\r\n?/g, "\n");
      }
      if (unsafeLinkText.test(decoded)) throw invalid;
      return decoded;
    };
    const recipients = text => text.split(",").map(part => {
      const mailbox = decode(part).trim();
      const policy = window.morrowComposePolicy;
      const at = mailbox.lastIndexOf("@");
      if (mailbox.startsWith("//") || at < 1) throw invalid;
      const local = mailbox.slice(0, at);
      const rawDomain = mailbox.slice(at + 1);
      let asciiDomain = rawDomain;
      if (/[^\x00-\x7f]/.test(rawDomain)) {
        if (!idnDomainChars.test(rawDomain)) throw invalid;
        try { asciiDomain = new URL("https://" + rawDomain).hostname; } catch { throw invalid; }
      }
      const normalized = local + "@" + asciiDomain;
      if (!policy.domain(asciiDomain) || policy.address(normalized) !== normalized.toLowerCase()) throw invalid;
      return normalized;
    }).join(", ");
    const target = address.slice("mailto:".length);
    const queryStart = target.indexOf("?");
    const path = queryStart < 0 ? target : target.slice(0, queryStart);
    const query = queryStart < 0 ? "" : target.slice(queryStart + 1);
    const params = query ? query.split("&") : [];
    const fields = { kind: "new", to: path ? recipients(path) : "" };
    const seen = new Set();
    for (const param of params) {
      const separator = param.indexOf("=");
      if (separator < 1) throw invalid;
      const name = decode(param.slice(0, separator)).toLowerCase();
      if (!["to", "cc", "bcc", "subject", "body"].includes(name) || seen.has(name)) throw invalid;
      seen.add(name);
      const value = param.slice(separator + 1);
      if (name === "to") fields.to = [fields.to, recipients(value)].filter(Boolean).join(", ");
      else if (name === "cc" || name === "bcc") fields[name] = recipients(value);
      else fields[name] = decode(value, name === "body");
    }
    if (!fields.to && !fields.cc && !fields.bcc) throw invalid;
    return fields;
  }

  function visibleLinks(root) {
    if (!root || !root.isConnected) return [];
    const doc = root.ownerDocument;
    const styles = new Map();
    const hiddenBoxes = new Map();
    function styleOf(node) {
      if (!styles.has(node)) styles.set(node, doc.defaultView.getComputedStyle(node));
      return styles.get(node);
    }

    function hasHiddenAncestorAttr(link) {
      for (let node = link; node; node = node.parentElement) {
        if (node.hidden) return true;
        if (node === root) break;
      }
      return false;
    }

    function isStyleHidden(node) {
      const style = styleOf(node);
      return node.hidden || style.display === "none" || style.opacity === "0"
        || style.contentVisibility === "hidden";
    }

    function isClippedZeroBox(node) {
      const style = styleOf(node);
      return style.display !== "" && style.display !== "inline" && (
        (clipped.test(style.overflowX || style.overflow) && node.clientWidth === 0)
        || (clipped.test(style.overflowY || style.overflow) && node.clientHeight === 0)
      );
    }

    function hiddenBox(node) {
      if (hiddenBoxes.has(node)) return hiddenBoxes.get(node);
      const hidden = isStyleHidden(node) || isClippedZeroBox(node);
      hiddenBoxes.set(node, hidden);
      return hidden;
    }

    function isHiddenInTree(link) {
      for (let node = link; node; node = node.parentElement) {
        if (isStyleHidden(node)) return true;
        if (node === root) break;
      }
      for (let node = link; node; node = node.parentElement) {
        if (hiddenBox(node)) return true;
        if (node === root) break;
      }
      return false;
    }

    function labelOf(node) {
      const style = styleOf(node);
      if (hiddenBox(node) || style.visibility !== "visible") return "";
      if (node.matches('img, [role="img"]')) return node.getAttribute("alt") || node.getAttribute("aria-label") || "Image link";
      if (node.tagName === "BR") return " ";
      return Array.from(node.childNodes, child => child.nodeType === 3 ? child.textContent
        : child.nodeType === 1 ? labelOf(child) : "").join("");
    }

    const links = [];
    // Read only the already-sanitized, rendered body, in its original DOM order.
    for (const link of root.querySelectorAll('a[href][target="_blank"]')) {
      if (!link.isConnected) continue;
      const address = trimAscii(link.getAttribute("href"));
      if (!address) continue;
      let target;
      try { target = new URL(address); } catch { continue; }
      if (hasHiddenAncestorAttr(link)) continue;
      if (styleOf(link).visibility !== "visible") continue;
      if (isHiddenInTree(link)) continue;
      if (!Array.from(link.getClientRects()).some(rect => rect.width > 0 && rect.height > 0)) continue;
      const label = labelOf(link).replace(/\s+/g, " ").trim();
      links.push({ link, label: label || "Unlabelled link", address,
        host: target.protocol === "mailto:" ? "Email address" : target.hostname });
    }
    return links;
  }

  function clear() {
    mounted?.dismiss(false, true);
    mounted?.removeLinkHandler();
    mounted?.trigger.remove();
    mounted = undefined;
  }

  function mount(root, current, controls) {
    clear();
    const doc = root.ownerDocument;
    function element(tag, text) {
      const node = doc.createElement(tag);
      node.textContent = text;
      return node;
    }

    function button(label, run) {
      const control = element("button", label);
      control.type = "button";
      control.className = "ghost";
      control.addEventListener("click", run);
      return control;
    }

    let dialog;
    function showOpenError(status, error) {
      status.textContent = "Could not open link. " + (error?.message || "The mail host rejected the request.");
    }

    async function openEmailLink(address) {
      const seed = mailtoSeed(address);
      const result = await doc.defaultView.morrow.openComposeWindow(seed);
      if (result?.ok !== true) throw new Error("Compose could not be opened.");
    }

    async function openLink(link, rawAddress) {
      const address = trimAscii(rawAddress);
      if (/^mailto:/i.test(address)) {
        await openEmailLink(address);
        return;
      }
      if (!/^https?:\/\//i.test(address) || unsafeLinkText.test(address)) {
        throw new Error("Unsupported link address.");
      }
      const invoke = doc.defaultView.morrow?.invoke;
      if (typeof invoke === "function") {
        try {
          await invoke("reader:openExternalLink", { url: address });
          return;
        } catch (error) {
          if (error?.message !== "Unsupported channel") throw error;
        }
      }
      link.click();
    }

    async function onBodyLink(event) {
      const link = event.target.closest?.('a[href][target="_blank"]');
      const address = trimAscii(link?.getAttribute("href"));
      if (!address || !/^mailto:/i.test(address) || !root.contains(link) || !isCurrent()
        || event.defaultPrevented) return;
      event.preventDefault();
      try {
        await openEmailLink(address);
      } catch (error) {
        inspect();
        const status = dialog?.querySelector('[role="status"]');
        if (status && isCurrent()) showOpenError(status, error);
      }
    }

    function dismiss(restore, immediate = false) {
      if (!dialog) return;
      const modal = dialog;
      const motion = !immediate ? doc.defaultView?.morrowMotion : null;
      if (motion?.closeModal && modal.open) {
        void motion.closeModal(modal).then(() => {
          if (modal.open) return;
          if (dialog === modal) dialog = undefined;
          modal.remove();
          if (restore && !dialog && trigger.isConnected && current()) {
            (doc.defaultView.morrowCompactMail?.focusTarget(trigger) || trigger).focus({ preventScroll: true });
          }
        });
        return;
      }
      dialog = undefined;
      const immediateMotion = doc.defaultView?.morrowMotion;
      if (immediateMotion?.closeModal && modal.open) void immediateMotion.closeModal(modal, { immediate: true });
      else if (modal.open) modal.close();
      modal.remove();
      if (restore && trigger.isConnected && current()) {
        (doc.defaultView.morrowCompactMail?.focusTarget(trigger) || trigger).focus({ preventScroll: true });
      }
    }

    function inspect() {
      if (dialog && (!dialog.open || dialog.dataset.closing === "1")) {
        const stale = dialog;
        dialog = undefined;
        const motion = doc.defaultView?.morrowMotion;
        if (motion?.closeModal && stale.open) void motion.closeModal(stale, { immediate: true });
        else if (stale.open) stale.close();
        stale.remove();
      }
      if (dialog || !isCurrent()) return;
      const links = visibleLinks(root);
      dialog = doc.createElement("dialog");
      dialog.id = dialogId;
      dialog.className = "reader-links-dialog";
      dialog.setAttribute("aria-labelledby", "reader-links-heading");
      const heading = element("h2", "Links in this email");
      heading.id = "reader-links-heading";
      const header = doc.createElement("header");
      const close = button("Close", () => dismiss(true));
      header.append(heading, close);
      const status = element("p", links.length ? "" : "No links in the displayed message.");
      status.setAttribute("role", "status");
      const list = doc.createElement("ol");
      for (const [index, { link, label, address, host }] of links.entries()) {
        const row = doc.createElement("li");
        const description = doc.createElement("div");
        description.id = "reader-links-info-" + (index + 1);
        description.dir = "auto";
        const value = element("code", address);
        value.dir = "ltr";
        description.append(element("strong", label), element("span", host), value);
        const copy = button("Copy", async () => {
          if (!isCurrent() || !root.contains(link)) return;
          try {
            await doc.defaultView.navigator.clipboard.writeText(address);
            status.textContent = "Copied link " + (index + 1) + ".";
          } catch {
            status.textContent = "Could not copy the address. You can select it above.";
          }
        });
        const open = button("Open", async () => {
          if (!isCurrent() || !root.contains(link)) return;
          status.textContent = "";
          open.disabled = true;
          try {
            await openLink(link, address);
          } catch (error) {
            if (dialog === modal && modal.open && isCurrent()) showOpenError(status, error);
          } finally {
            open.disabled = false;
          }
        });
        for (const control of [copy, open]) {
          control.setAttribute("aria-label", control.textContent + " link " + (index + 1));
          control.setAttribute("aria-describedby", description.id);
        }
        row.append(description, copy, open);
        list.append(row);
      }
      const modal = dialog;
      modal.append(header, list, status);
      modal.addEventListener("cancel", event => { event.preventDefault(); dismiss(true); });
      modal.addEventListener("close", () => {
        modal.remove();
        if (dialog === modal) dialog = undefined;
      });
      doc.body.append(modal);
      const motion = doc.defaultView?.morrowMotion;
      if (motion?.openModal) motion.openModal(modal);
      else modal.showModal();
      close.focus();
    }

    function isCurrent() {
      return mounted?.trigger === trigger && root.isConnected && current();
    }
    const trigger = button("Links in this email", inspect);
    trigger.classList.add("reader-links-trigger");
    trigger.setAttribute("aria-haspopup", "dialog");
    root.addEventListener("click", onBodyLink);
    mounted = { trigger, dismiss, removeLinkHandler: () => root.removeEventListener("click", onBodyLink) };
    if (controls) controls.append(trigger);
    else root.before(trigger);
  }

  window.morrowReaderLinks = { mount, clear };
})();
