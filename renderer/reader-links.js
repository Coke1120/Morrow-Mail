(function () {
  "use strict";

  let mounted;
  const dialogId = "reader-links-dialog";
  const SVG_NS = "http://www.w3.org/2000/svg";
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

  function makeIcon(doc, familyClass, shapes, size = 14) {
    if (!doc || typeof doc.createElementNS !== "function") return null;
    const svg = doc.createElementNS(SVG_NS, "svg");
    svg.setAttribute("class", `ico ${familyClass}`);
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("width", String(size));
    svg.setAttribute("height", String(size));
    svg.setAttribute("fill", "none");
    svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-width", "2");
    svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("stroke-linejoin", "round");
    svg.setAttribute("aria-hidden", "true");
    for (const shape of shapes) {
      const node = doc.createElementNS(SVG_NS, shape.tag);
      if (shape.part) node.setAttribute("class", `ico-p ${shape.part}`);
      for (const [k, v] of Object.entries(shape.attrs || {})) {
        node.setAttribute(k, String(v));
      }
      if (Array.isArray(shape.children)) {
        for (const child of shape.children) {
          const childNode = doc.createElementNS(SVG_NS, child.tag);
          if (child.part) childNode.setAttribute("class", `ico-p ${child.part}`);
          for (const [ck, cv] of Object.entries(child.attrs || {})) {
            childNode.setAttribute(ck, String(cv));
          }
          node.appendChild(childNode);
        }
      }
      svg.appendChild(node);
    }
    return svg;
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

    function button(label, run, iconSpec) {
      const control = doc.createElement("button");
      control.type = "button";
      control.className = "ghost";
      const svg = iconSpec ? makeIcon(doc, iconSpec.family, iconSpec.shapes, iconSpec.size || 13) : null;
      if (svg && typeof doc.createTextNode === "function") {
        control.replaceChildren(svg, doc.createTextNode(label));
      } else {
        control.textContent = label;
      }
      control.addEventListener("click", run);
      return control;
    }

    const closeIcon = {
      family: "ico-close",
      shapes: [{
        tag: "g",
        part: "ico-cross",
        children: [
          { tag: "line", attrs: { x1: 18, y1: 6, x2: 6, y2: 18 } },
          { tag: "line", attrs: { x1: 6, y1: 6, x2: 18, y2: 18 } },
        ],
      }],
    };
    const copyIcon = {
      family: "ico-copy",
      shapes: [
        { tag: "rect", part: "ico-front", attrs: { x: 9, y: 9, width: 13, height: 13, rx: 2, ry: 2 } },
        { tag: "path", part: "ico-back", attrs: { d: "M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1" } },
      ],
    };
    const externalIcon = {
      family: "ico-external",
      shapes: [
        { tag: "path", part: "ico-frame", attrs: { d: "M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6" } },
        {
          tag: "g",
          part: "ico-arrow",
          children: [
            { tag: "polyline", attrs: { points: "15 3 21 3 21 9" } },
            { tag: "line", attrs: { x1: 10, y1: 14, x2: 21, y2: 3 } },
          ],
        },
      ],
    };
    const linkIcon = {
      family: "ico-link",
      size: 14,
      shapes: [
        { tag: "path", part: "ico-link-a", attrs: { d: "M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71" } },
        { tag: "path", part: "ico-link-b", attrs: { d: "M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71" } },
      ],
    };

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
      const close = button("Close", () => dismiss(true), closeIcon);
      header.append(heading, close);
      const status = element("p", links.length ? "" : "No links in this message.");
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
            status.textContent = "Couldn’t copy link. Select it above.";
          }
        }, copyIcon);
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
        }, externalIcon);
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
    const trigger = button("Links in this email", inspect, linkIcon);
    trigger.classList.add("reader-links-trigger");
    trigger.setAttribute("aria-haspopup", "dialog");
    root.addEventListener("click", onBodyLink);
    mounted = { trigger, dismiss, removeLinkHandler: () => root.removeEventListener("click", onBodyLink) };
    if (controls) controls.append(trigger);
    else root.before(trigger);
  }

  window.morrowReaderLinks = { mount, clear };
})();
