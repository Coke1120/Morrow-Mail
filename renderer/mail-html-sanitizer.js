// Rebuilds mail HTML in the renderer through a limited tag/CSS allowlist.
(() => {
  "use strict";

  // Only received mail may opt in to remote resources. Canonical draft and
  // editor readback already use names scoped by this sanitizer.
  const policies = new Map([
    ["received", { allowRemote: true, maxStyleChars: 500000, maxStyleRules: 600, maxStyleSelectorWork: 300000, skipExcessStyles: true }],
    ["editable-quote", { maxStyleChars: 250000, maxStyleRules: 600, maxStyleSelectorWork: 200000, skipExcessStyles: true }],
    ["editor-input", {}],
    ["editor-readback", { scopedNames: true }],
    ["saved-compose", { scopedNames: true }],
    ["send-preview", {}],
    ["mail-template", { scopedNames: true, maxStyleChars: 100000 }],
  ]);

  // Layout attributes and a filtered CSS subset. Handlers, embedded documents, and
  // active URLs stay out. Style attributes are renamed before the HTML parser sees
  // them, then declarations are applied through CSSOM. style-src stays 'self'.
  const MAIL_ALIGN = new Set("left right center justify top middle bottom baseline absbottom absmiddle texttop".split(" "));
  const MAIL_DIR = new Set(["ltr", "rtl", "auto"]);
  function mailDir(value) {
    const token = String(value || "").trim().toLowerCase();
    return MAIL_DIR.has(token) ? token : "";
  }
  const MAIL_CSS_PROPS = new Set(("color background background-color background-image background-repeat background-position background-size " +
    "font font-family font-size font-weight font-style font-variant line-height letter-spacing word-spacing word-break overflow-wrap " +
    "text-align text-decoration text-transform text-indent white-space vertical-align " +
    "margin margin-top margin-right margin-bottom margin-left padding padding-top padding-right padding-bottom padding-left " +
    "border border-width border-style border-color border-collapse border-spacing border-radius " +
    "border-top border-right border-bottom border-left " +
    "border-top-width border-right-width border-bottom-width border-left-width " +
    "border-top-style border-right-style border-bottom-style border-left-style " +
    "border-top-color border-right-color border-bottom-color border-left-color " +
    "width height max-width min-width max-height min-height display float clear table-layout empty-cells " +
    "list-style list-style-type list-style-position overflow overflow-x overflow-y opacity direction box-sizing position").split(/\s+/));
  const MAIL_LAYOUT = {
    table: ["width", "height", "align", "border", "cellpadding", "cellspacing", "bgcolor"],
    thead: ["align", "valign", "bgcolor"],
    tbody: ["align", "valign", "bgcolor"],
    tfoot: ["align", "valign", "bgcolor"],
    tr: ["align", "valign", "bgcolor", "height"],
    td: ["width", "height", "align", "valign", "colspan", "rowspan", "bgcolor", "nowrap"],
    th: ["width", "height", "align", "valign", "colspan", "rowspan", "bgcolor", "nowrap"],
    col: ["width", "span", "align"],
    colgroup: ["width", "span", "align"],
    caption: ["align"],
    img: ["width", "height", "align", "border"],
    font: ["color", "face", "size"],
    p: ["align"], div: ["align"], span: ["align"], hr: ["width", "align"],
    h1: ["align"], h2: ["align"], h3: ["align"], h4: ["align"], h5: ["align"], h6: ["align"],
  };

  function mailMeasure(value) {
    const v = String(value || "").trim();
    if (/^\d{1,4}$/.test(v) || /^\d{1,4}%$/.test(v)) return v;
    const px = v.match(/^(\d{1,4})px$/i);
    return px ? px[1] : "";
  }

  function mailInt(value, max) {
    const v = String(value || "").trim();
    if (!/^\d{1,3}$/.test(v)) return "";
    const n = Number(v);
    return n <= max ? String(n) : "";
  }

  function mailColor(value) {
    const v = String(value || "").trim();
    if (/^#(?:[0-9a-f]{3,4}|[0-9a-f]{6}|[0-9a-f]{8})$/i.test(v)) return v;
    if (/^[a-z]{3,20}$/i.test(v)) return v.toLowerCase();
    if (/^rgba?\(\s*(?:\d{1,3}\s*,\s*){2}\d{1,3}(?:\s*,\s*(?:0|1|0?\.\d+))?\s*\)$/i.test(v)) return v.replace(/\s+/g, "");
    return "";
  }

  function mailTrimAsciiSpaces(value) {
    const raw = String(value || "");
    let start = 0;
    let end = raw.length;
    while (start < end && raw.charCodeAt(start) === 32) start += 1;
    while (end > start && raw.charCodeAt(end - 1) === 32) end -= 1;
    return start === 0 && end === raw.length ? raw : raw.slice(start, end);
  }

  function mailRemoteUrl(value) {
    const v = mailTrimAsciiSpaces(value);
    if (!v || v.length > 2000 || /[\u0000-\u001f\u007f]/.test(v)) return "";
    const match = v.match(/^(https?:\/\/[^/?#\s"'<>\\]+)([/?#][^"'<>]*)?$/i);
    if (!match) return "";
    const tail = match[2] ? match[2].replace(/ /g, "%20") : "";
    if (/\s/.test(tail)) return "";
    const normalized = match[1] + tail;
    if (normalized.length > 2000) return "";
    const UrlCtor = (typeof window === "object" && window.URL) || globalThis.URL;
    if (typeof UrlCtor !== "function") return "";
    try {
      const parsed = new UrlCtor(normalized);
      if ((parsed.protocol === "http:" || parsed.protocol === "https:") && parsed.hostname && !/^\.+$/.test(parsed.hostname)) return normalized;
    } catch {}
    return "";
  }

  function mailHref(value) {
    const v = mailTrimAsciiSpaces(value);
    if (!v || v.length > 2000 || /[\u0000-\u001f\u007f]/.test(v)) return "";
    const remote = mailRemoteUrl(v);
    if (remote) return remote;
    if (v.length <= 500 && /^mailto:[^\s"'<>]+$/i.test(v)) return v;
    return "";
  }

  function mailImageSrc(src, imagesOn) {
    const raw = String(src || "");
    const remote = mailRemoteUrl(raw);
    if (remote) return imagesOn ? remote : "";
    const value = raw.replace(/\s+/g, "");
    if (/^data:image\/(?:png|jpe?g|gif|webp);base64,[a-z0-9+/=]+$/i.test(value) && value.length <= 8000000) return value;
    return "";
  }

  function mailScopeToken(name, scopedNames) {
    const clean = String(name || "").replace(/[^\w-]/g, "");
    if (!/^[_a-zA-Z][\w-]*$/.test(clean)) return "";
    if (scopedNames && clean.startsWith("mmail-")) return clean.slice(0, 86);
    return "mmail-" + clean.slice(0, 80);
  }

  function mailScopeClass(value, scopedNames) {
    return String(value || "").split(/\s+/).map(name => mailScopeToken(name, scopedNames)).filter(Boolean).join(" ");
  }

  function mailSelectorToken(token) {
    if (token === "*") return true;
    return /^(?:[a-z][\w-]*)?(?:[.#][-_a-zA-Z0-9]+)+$/i.test(token) || /^[a-z][\w-]*$/i.test(token);
  }

  function mailSelectorOk(selector) {
    if (!selector || selector.length > 500) return false;
    if (/[{}<>]|url\s*\(|expression\s*\(|javascript\s*:|@|\\|:/i.test(selector)) return false;
    return selector.split(",").every((group) => {
      const tokens = group.trim().split(/\s*[>+~]\s*|\s+/).filter(Boolean);
      return tokens.length > 0 && tokens.length <= 8 && tokens.every(mailSelectorToken);
    });
  }

  function mailScopeSelector(selector, scopedNames) {
    const scopePrefix = (sigil, name) => sigil + (scopedNames && name.startsWith("mmail-") ? name.slice(0, 86) : "mmail-" + name.slice(0, 80));
    return selector.split(",").map((group) => {
      const scoped = group.trim().split(/(\s*[>+~]\s*|\s+)/).map((part) => {
        if (!part || /^[\s>+~]+$/.test(part)) return part;
        const match = part.match(/^([a-z][\w-]*)(.*)$/i);
        const mapped = match && /^(?:body|html)$/i.test(match[1])
          ? "[data-mail-body]" + match[2]
          : part;
        return mapped
          .replace(/\.(-?[_a-zA-Z][\w-]*)/g, (_, name) => scopePrefix(".", name))
          .replace(/#(-?[_a-zA-Z][\w-]*)/g, (_, name) => scopePrefix("#", name));
      }).join("");
      return scoped.replace(/^\[data-mail-body\](?:[.#][^\s>+~]*)*\s*(?:>\s*|\s+)\[data-mail-body\]/i, "[data-mail-body]");
    }).join(", ");
  }

  function mailSplitDecls(css) {
    const out = [];
    let cur = "";
    let quote = "";
    let paren = 0;
    const text = String(css || "");
    for (let i = 0; i < text.length; i++) {
      const ch = text[i];
      if (quote) {
        cur += ch;
        if (ch === quote && text[i - 1] !== "\\") quote = "";
        continue;
      }
      if (ch === '"' || ch === "'") { quote = ch; cur += ch; continue; }
      if (ch === "(") paren++;
      if (ch === ")") paren = Math.max(0, paren - 1);
      if (ch === ";" && paren === 0) { out.push(cur); cur = ""; continue; }
      cur += ch;
    }
    if (cur.trim()) out.push(cur);
    return out;
  }

  function mailBalancedCss(text) {
    let quote = "";
    let paren = 0;
    for (let i = 0; i < text.length; i++) {
      const ch = text[i];
      if (quote) {
        if (ch === quote) quote = "";
        continue;
      }
      if (ch === '"' || ch === "'") { quote = ch; continue; }
      if (ch === "(") paren++;
      else if (ch === ")" && --paren < 0) return false;
    }
    return !quote && paren === 0;
  }

  function mailSplitCssLayers(value) {
    const out = [];
    let cur = "";
    let quote = "";
    let paren = 0;
    for (let i = 0; i < value.length; i++) {
      const ch = value[i];
      if (quote) {
        cur += ch;
        if (ch === quote && value[i - 1] !== "\\") quote = "";
        continue;
      }
      if (ch === '"' || ch === "'") { quote = ch; cur += ch; continue; }
      if (ch === "(") paren++;
      else if (ch === ")") paren = Math.max(0, paren - 1);
      if (ch === "," && paren === 0) { out.push(cur); cur = ""; continue; }
      cur += ch;
    }
    out.push(cur);
    return out;
  }

  const MAIL_CSS_FUNCTIONS = new Set(["url", "rgb", "rgba", "hsl", "hsla", "hwb", "lab", "lch", "oklab", "oklch", "color", "color-mix", "calc", "min", "max", "clamp", "linear-gradient", "radial-gradient", "conic-gradient", "repeating-linear-gradient", "repeating-radial-gradient", "repeating-conic-gradient"]);
  function mailCssValue(prop, raw, imagesOn, onBlockedRemote) {
    let value = String(raw || "").trim();
    if (!value || value.length > 100000) return "";
    if (/\/\*|[\u0000-\u001f\u007f]/.test(value)) return "";
    if (/[{}<>]|expression\s*\(|javascript\s*:|@import|-moz-binding|behavior\s*:|\\/i.test(value)) return "";
    if (!mailBalancedCss(value)) return "";
    const name = String(prop || "").toLowerCase();
    if (value.includes("(")) {
      for (const match of value.matchAll(/([a-z][a-z0-9-]*)\s*\(/gi)) {
        if (!MAIL_CSS_FUNCTIONS.has(match[1].toLowerCase())) return "";
      }
      const urls = [];
      const urlRe = /url\(\s*(?:(['"])([\s\S]*?)\1|([^)'"\s]+))\s*\)/gi;
      const stripped = value.replace(urlRe, (_all, _q, quoted, bare) => {
        urls.push(String(quoted || bare || "").trim());
        return " ";
      }).replace(/\s+/g, " ").trim();
      if (/\burl\s*\(/i.test(stripped) || !mailBalancedCss(stripped)) return "";
      if (urls.length && !imagesOn) {
        if (typeof onBlockedRemote === "function") {
          for (let i = 0; i < urls.length; i++) {
            const remote = mailRemoteUrl(urls[i]);
            if (remote) onBlockedRemote(remote);
          }
        }
        const layers = mailSplitCssLayers(value);
        if (layers.length <= 1) {
          value = stripped;
        } else {
          const kept = [];
          for (const layer of layers) {
            urlRe.lastIndex = 0;
            if (!urlRe.test(layer)) {
              const clean = layer.replace(/\s+/g, " ").trim();
              if (clean) kept.push(clean);
              continue;
            }
            if (name === "background") {
              urlRe.lastIndex = 0;
              const remainder = layer.replace(urlRe, " ").replace(/\s+/g, " ").trim();
              if (remainder && /(?:^|\s)(?:#(?:[0-9a-f]{3,4}|[0-9a-f]{6}|[0-9a-f]{8})|(?:rgba?|hsla?|hwb|lab|lch|oklab|oklch|color|color-mix)\()/i.test(remainder)) {
                kept.push(remainder);
              }
            }
          }
          value = kept.join(", ");
        }
        urls.length = 0;
        if (!value) return "";
      }
      for (const url of urls) {
        const remote = Boolean(mailRemoteUrl(url));
        const raster = /^data:image\/(?:png|jpe?g|gif|webp);base64,[a-z0-9+/=]+$/i.test(url.replace(/\s+/g, "")) && url.length <= 500000;
        if (!remote && !raster) return "";
      }
    }
    if (name === "position" && !/^(static|relative)$/i.test(value)) return "";
    if (name === "display" && !/^(block|inline|inline-block|inline-table|table|table-row|table-cell|table-row-group|table-header-group|table-footer-group|none|flex|inline-flex|list-item)$/i.test(value)) return "";
    if ((name === "overflow" || name === "overflow-x" || name === "overflow-y") && !/^(visible|hidden|auto|scroll)$/i.test(value)) return "";
    if (name === "white-space" && !/^(normal|nowrap|pre-line)$/i.test(value)) return "";
    if (name === "direction" && !/^(ltr|rtl)$/i.test(value)) return "";
    return value;
  }

  function mailParseCssDecls(css, imagesOn, onBlockedRemote) {
    const normal = [];
    const important = [];
    for (const part of mailSplitDecls(css)) {
      const idx = part.indexOf(":");
      if (idx <= 0) continue;
      const prop = part.slice(0, idx).trim().toLowerCase();
      if (!MAIL_CSS_PROPS.has(prop)) continue;
      let raw = part.slice(idx + 1).trim();
      const isImportant = /!important\s*$/i.test(raw);
      if (isImportant) raw = raw.replace(/!important\s*$/i, "").trim();
      const value = mailCssValue(prop, raw, imagesOn, onBlockedRemote);
      if (!value) continue;
      (isImportant ? important : normal).push([prop, value]);
    }
    return { normal, important };
  }

  const MAIL_HEX_COLOR_RE = /^#(?:[0-9a-f]{3}|[0-9a-f]{6})$/i;
  const MAIL_NONNEG_LEN_RE = /^(?:0|\d{1,5}(?:\.\d{1,3})?(?:px|em|rem|%|pt))$/i;
  const MAIL_SIGNED_LEN_RE = /^(?:0|-?\d{1,5}(?:\.\d{1,3})?(?:px|em|rem|%|pt))$/i;
  const MAIL_NONNEG_BOX_RE = /^(?:0|\d{1,5}(?:\.\d{1,3})?(?:px|em|rem|%|pt))(?:\s+(?:0|\d{1,5}(?:\.\d{1,3})?(?:px|em|rem|%|pt))){0,3}$/i;
  const MAIL_SIGNED_BOX_RE = /^(?:0|-?\d{1,5}(?:\.\d{1,3})?(?:px|em|rem|%|pt))(?:\s+(?:0|-?\d{1,5}(?:\.\d{1,3})?(?:px|em|rem|%|pt))){0,3}$/i;
  const MAIL_LINE_HEIGHT_RE = /^(?:\d{1,4}(?:\.\d{1,3})?(?:px|em|rem|%)?|normal)$/i;
  const MAIL_BORDER_RE = /^(?:none|0|\d{1,4}(?:\.\d{1,3})?(?:px|em|rem|pt)\s+(?:solid|dashed|dotted|double|none)\s+#(?:[0-9a-f]{3}|[0-9a-f]{6}))$/i;
  function mailCssKnownValid(prop, val) {
    if (prop === "color" || prop === "background-color" || prop.endsWith("-color")) return MAIL_HEX_COLOR_RE.test(val);
    if (prop === "padding") return MAIL_NONNEG_BOX_RE.test(val);
    if (prop === "margin") return MAIL_SIGNED_BOX_RE.test(val);
    if (prop === "font-size" || prop === "width" || prop === "height" || prop.startsWith("padding-")) return MAIL_NONNEG_LEN_RE.test(val);
    if (prop.startsWith("margin-")) return MAIL_SIGNED_LEN_RE.test(val);
    if (prop === "line-height") return MAIL_LINE_HEIGHT_RE.test(val);
    if (prop === "border" || prop === "border-top" || prop === "border-right" || prop === "border-bottom" || prop === "border-left") return MAIL_BORDER_RE.test(val);
    if (prop === "border-collapse") return val === "collapse" || val === "separate";
    if (prop === "display" || prop === "position" || prop === "white-space" || prop === "direction" || prop === "overflow" || prop === "overflow-x" || prop === "overflow-y") return true;
    return false;
  }

  const MAIL_SHORTHAND_FAMILY = new Set((
    "background background-color background-image background-repeat background-position background-size " +
    "font font-family font-size font-weight font-style font-variant line-height " +
    "margin margin-top margin-right margin-bottom margin-left " +
    "padding padding-top padding-right padding-bottom padding-left " +
    "border border-width border-style border-color " +
    "border-top border-right border-bottom border-left " +
    "border-top-width border-right-width border-bottom-width border-left-width " +
    "border-top-style border-right-style border-bottom-style border-left-style " +
    "border-top-color border-right-color border-bottom-color border-left-color " +
    "list-style list-style-type list-style-position " +
    "overflow overflow-x overflow-y"
  ).split(/\s+/));

  function mailSetParsedCss(el, decls) {
    if (!el || !el.style || typeof el.style.setProperty !== "function") return;
    const style = el.style;
    if (decls && decls.ops) {
      const ops = decls.ops;
      for (let i = 0; i < ops.length; i += 2) {
        const prop = ops[i];
        if (prop === null) continue;
        try { style.setProperty(prop, ops[i + 1], ""); } catch { /* ignore a rejected declaration */ }
      }
      return;
    }
    if (!decls || !decls.length) return;
    for (let i = 0; i < decls.length; i++) {
      const pair = decls[i];
      try { style.setProperty(pair[0], pair[1], ""); } catch { /* ignore a rejected declaration */ }
    }
  }

  function mailApplyCss(el, css, imagesOn) {
    if (!el || !el.style || typeof el.style.setProperty !== "function") return;
    const parsed = mailParseCssDecls(css, imagesOn);
    mailSetParsedCss(el, parsed.normal);
    mailSetParsedCss(el, parsed.important);
  }

  function mailMediaMatches(selector) {
    const query = String(selector || "").replace(/^@media\s+/i, "").trim();
    if (!query || query.length > 240 || /[{};]|url\s*\(|expression|javascript:|@|\\/i.test(query)) return false;
    try { return typeof matchMedia === "function" && matchMedia(query).matches; } catch { return false; }
  }

  function mailStyleRules(css, scopedNames, maxRules = 300, state = null) {
    const cleaned = String(css || "")
      .replace(/\/\*[\s\S]*?\*\//g, "")
      .replace(/<!--|-->/g, "")
      .replace(/@import[^;]*;?/gi, "")
      .replace(/@charset[^;]*;?/gi, "");
    if (state && cleaned.length > 100000) state.truncated = true;
    const text = cleaned.slice(0, 100000);
    const rules = [];
    const cap = Math.max(0, maxRules);
    let stopped = false;
    function walk(body) {
      let i = 0;
      while (i < body.length && !stopped) {
        while (i < body.length && /\s/.test(body[i])) i++;
        const open = body.indexOf("{", i);
        if (open < 0) break;
        const selector = body.slice(i, open).trim();
        let depth = 1;
        let j = open + 1;
        let quote = "";
        for (; j < body.length && depth; j++) {
          const ch = body[j];
          if (quote) { if (ch === quote && body[j - 1] !== "\\") quote = ""; continue; }
          if (ch === '"' || ch === "'") { quote = ch; continue; }
          if (ch === "{") depth++;
          else if (ch === "}") depth--;
        }
        const inner = body.slice(open + 1, j - 1);
        if (/^@media\b/i.test(selector)) { if (mailMediaMatches(selector)) walk(inner); }
        else if (selector && !selector.startsWith("@") && mailSelectorOk(selector)) {
          if (rules.length >= cap) {
            if (state) state.truncated = true;
            stopped = true;
            return;
          }
          rules.push({ selector: mailScopeSelector(selector, scopedNames), body: inner });
        }
        i = j;
      }
    }
    walk(text);
    return rules;
  }

  function mailSet(el, name, value) {
    if (value == null || value === "" || !el || typeof el.setAttribute !== "function") return;
    el.setAttribute(name, value);
  }

  function mailCopyLayout(el, tag, source, imagesOn, scopedNames, onBlockedRemote) {
    const names = MAIL_LAYOUT[tag] || [];
    for (const name of names) {
      if (name === "nowrap") {
        if (source.getAttribute("nowrap") != null) el.setAttribute("nowrap", "");
        continue;
      }
      const raw = source.getAttribute(name);
      if (raw == null || String(raw).trim() === "") continue;
      if (name === "align" || name === "valign") {
        const token = String(raw).trim().toLowerCase();
        if (MAIL_ALIGN.has(token)) mailSet(el, name, token);
      } else if (name === "bgcolor" || name === "color") {
        const color = mailColor(raw);
        if (color) mailSet(el, name, color);
      } else if (name === "face") {
        if (/^[\w\s,"'-]{1,80}$/.test(String(raw).trim())) mailSet(el, "face", String(raw).trim());
      } else if (name === "size") {
        if (/^[1-7]$/.test(String(raw).trim())) mailSet(el, "size", String(raw).trim());
      } else if (name === "colspan" || name === "rowspan" || name === "span") {
        const n = mailInt(raw, 24);
        if (n) mailSet(el, name, n);
      } else if (name === "border" || name === "cellpadding" || name === "cellspacing") {
        const n = mailInt(raw, 40);
        if (n) mailSet(el, name, n);
      } else if (name === "width" || name === "height") {
        const measure = mailMeasure(raw);
        if (measure) mailSet(el, name, measure);
      }
    }
    if (tag === "blockquote" && source.getAttribute("type") === "cite") el.setAttribute("type", "cite");
    const dir = tag !== "br" && tag !== "hr" ? mailDir(source.getAttribute("dir")) : "";
    if (dir) mailSet(el, "dir", dir);
    const klass = mailScopeClass(source.getAttribute("class"), scopedNames);
    if (klass) mailSet(el, "class", klass);
    const id = mailScopeToken(source.getAttribute("id"), scopedNames);
    if (id) mailSet(el, "id", id);
    if (/^(table|thead|tbody|tfoot|tr|td|th)$/.test(tag)) {
      const bg = mailRemoteUrl(source.getAttribute("background"));
      if (bg) {
        if (imagesOn) mailSet(el, "background", bg);
        else if (typeof onBlockedRemote === "function") onBlockedRemote(bg);
      }
    }
  }

  const RAW_TEXT_TAGS = new Set(["style", "script", "textarea", "title", "iframe", "xmp", "noembed", "noframes"]);

  function isAsciiBody(src, start, end) {
    return end - start === 4
      && (src.charCodeAt(start) | 32) === 98
      && (src.charCodeAt(start + 1) | 32) === 111
      && (src.charCodeAt(start + 2) | 32) === 100
      && (src.charCodeAt(start + 3) | 32) === 121;
  }

  function isAsciiStyle(src, start, end) {
    return end - start === 5
      && (src.charCodeAt(start) | 32) === 115
      && (src.charCodeAt(start + 1) | 32) === 116
      && (src.charCodeAt(start + 2) | 32) === 121
      && (src.charCodeAt(start + 3) | 32) === 108
      && (src.charCodeAt(start + 4) | 32) === 101;
  }

  function findRawTextCloseEnd(src, from, lowerTag) {
    const len = src.length;
    const tagLen = lowerTag.length;
    let pos = from;
    while ((pos = src.indexOf("<", pos)) >= 0) {
      if (src.charCodeAt(pos + 1) === 47 && pos + 2 + tagLen < len) {
        let match = true;
        for (let k = 0; k < tagLen; k++) {
          if ((src.charCodeAt(pos + 2 + k) | 32) !== lowerTag.charCodeAt(k)) {
            match = false;
            break;
          }
        }
        if (match) {
          const after = pos + 2 + tagLen;
          const ch = src.charCodeAt(after);
          if (ch === 62) return after + 1;
          if (ch === 32 || ch === 9 || ch === 10 || ch === 11 || ch === 12 || ch === 13 || /\s/.test(src[after])) {
            const gt = src.indexOf(">", after + 1);
            return gt < 0 ? len : gt + 1;
          }
        }
      }
      pos += 1;
    }
    return len;
  }

  // style-src 'self' refuses a style attribute while the parser builds the tree.
  // Rename it first so the console stays quiet, then read the parked value below.
  function parkMailStyleAttributes(html) {
    const src = String(html || "");
    const len = src.length;
    if (!len || src.indexOf("<") < 0 || !/(?:style|body)/i.test(src)) return src;
    const out = [];
    let flushStart = 0;
    let i = 0;
    const emit = (start, end, replacement) => {
      if (start > flushStart) out.push(src.slice(flushStart, start));
      out.push(replacement);
      flushStart = end;
    };
    while (i < len) {
      const lt = src.indexOf("<", i);
      if (lt < 0) break;
      const next = src.charCodeAt(lt + 1);
      if (next === 33) {
        if (src.charCodeAt(lt + 2) === 45 && src.charCodeAt(lt + 3) === 45) {
          const end = src.indexOf("-->", lt + 4);
          i = end < 0 ? len : end + 3;
          continue;
        }
        const end = src.indexOf(">", lt + 2);
        i = end < 0 ? len : end + 1;
        continue;
      }
      if (next === 63) {
        const end = src.indexOf(">", lt + 2);
        i = end < 0 ? len : end + 1;
        continue;
      }
      if (next === 47) {
        const end = src.indexOf(">", lt + 2);
        const stop = end < 0 ? len : end + 1;
        if (end >= lt + 6 && isAsciiBody(src, lt + 2, lt + 6) && (lt + 6 === end || /\s/.test(src[lt + 6]))) {
          emit(lt, stop, "</div>");
        }
        i = stop;
        continue;
      }
      let j = lt + 1;
      const nameStart = j;
      while (j < len) {
        const c = src.charCodeAt(j);
        const ok = (c >= 65 && c <= 90) || (c >= 97 && c <= 122) || (c >= 48 && c <= 57) || c === 45 || c === 58 || c === 95;
        if (!ok) break;
        j += 1;
      }
      if (j === nameStart) { i = lt + 1; continue; }
      const tagLen = j - nameStart;
      if (isAsciiBody(src, nameStart, j)) {
        emit(lt, j, '<div data-mail-body=""');
      }
      const rawLowerTag = tagLen >= 3 && tagLen <= 8 ? src.slice(nameStart, j).toLowerCase() : "";
      const isRawTextTag = rawLowerTag !== "" && RAW_TEXT_TAGS.has(rawLowerTag);
      let closed = false;
      while (j < len && !closed) {
        const c = src.charCodeAt(j);
        if (c === 32 || c === 9 || c === 10 || c === 12 || c === 13) {
          j += 1;
          while (j < len) {
            const w = src.charCodeAt(j);
            if (w !== 32 && w !== 9 && w !== 10 && w !== 12 && w !== 13) break;
            j += 1;
          }
          continue;
        }
        if (c === 62) { j += 1; closed = true; break; }
        if (c === 47 && src.charCodeAt(j + 1) === 62) { j += 2; closed = true; break; }
        const attrStart = j;
        while (j < len) {
          const a = src.charCodeAt(j);
          if (a === 32 || a === 9 || a === 10 || a === 12 || a === 13 || a === 61 || a === 47 || a === 62) break;
          j += 1;
        }
        if (j === attrStart) { j += 1; continue; }
        if (isAsciiStyle(src, attrStart, j)) {
          emit(attrStart, j, "data-mail-style");
        }
        while (j < len) {
          const s = src.charCodeAt(j);
          if (s !== 32 && s !== 9 && s !== 10 && s !== 12 && s !== 13) break;
          j += 1;
        }
        if (src.charCodeAt(j) !== 61) continue;
        j += 1;
        while (j < len) {
          const s = src.charCodeAt(j);
          if (s !== 32 && s !== 9 && s !== 10 && s !== 12 && s !== 13) break;
          j += 1;
        }
        const q = src.charCodeAt(j);
        if (q === 34 || q === 39) {
          const end = src.indexOf(q === 34 ? '"' : "'", j + 1);
          j = end < 0 ? len : end + 1;
        } else {
          while (j < len) {
            const u = src.charCodeAt(j);
            if (u === 32 || u === 9 || u === 10 || u === 12 || u === 13 || u === 62) break;
            j += 1;
          }
        }
      }
      i = j;
      if (isRawTextTag) {
        i = findRawTextCloseEnd(src, i, rawLowerTag);
      }
    }
    if (flushStart === 0) return src;
    if (flushStart < len) out.push(src.slice(flushStart));
    return out.join("");
  }

  function mailInlineStyle(source) {
    if (!source || typeof source.getAttribute !== "function") return "";
    const live = source.getAttribute("style");
    if (live) return live;
    return source.getAttribute("data-mail-style") || "";
  }

  function parse(html) {
    const template = document.createElement("template");
    template.innerHTML = parkMailStyleAttributes(html);
    return template.content || template;
  }

  const MAIL_MATCH_OVER_BUDGET = Symbol("mail-match-over-budget");
  const MAIL_WORK_EXCEEDED = Symbol("mail-work-exceeded");

  function mailHasClass(el, name) {
    if (el.classList && typeof el.classList.contains === "function") return el.classList.contains(name);
    const raw = typeof el.getAttribute === "function" ? el.getAttribute("class") : "";
    if (!raw) return false;
    return raw.split(/\s+/).includes(name);
  }

  function mailParseSimpleToken(token, cache) {
    if (cache) {
      const cached = cache.get(token);
      if (cached !== undefined) return cached;
    }
    const parsed = mailParseSimpleTokenUncached(token);
    if (cache) cache.set(token, parsed);
    return parsed;
  }

  function mailParseSimpleTokenUncached(token) {
    if (!token || /[>+~\s\[]/.test(token) || token === "*") return null;
    let rest = token;
    let tag = "";
    let id = "";
    const tagMatch = rest.match(/^([a-z][\w-]*)/i);
    if (tagMatch) {
      tag = tagMatch[1].toLowerCase();
      rest = rest.slice(tagMatch[0].length);
    }
    let classes = null;
    while (rest.length) {
      if (rest[0] === ".") {
        const m = rest.match(/^\.([^\s>+~.#\[]+)/);
        if (!m) return null;
        if (!classes) classes = [m[1]];
        else classes.push(m[1]);
        rest = rest.slice(m[0].length);
      } else if (rest[0] === "#") {
        const m = rest.match(/^#([^\s>+~.#\[]+)/);
        if (!m || id) return null;
        id = m[1];
        rest = rest.slice(m[0].length);
      } else {
        return null;
      }
    }
    if (!tag && !id && !classes) return null;
    return { tag, id, classes };
  }

  function mailNodeMatchesSpec(el, spec) {
    if (!el || el.nodeType !== 1) return false;
    if (spec.tag && el.localName !== spec.tag) return false;
    if (spec.id && (typeof el.getAttribute !== "function" || el.getAttribute("id") !== spec.id)) return false;
    if (spec.classes) {
      for (let i = 0; i < spec.classes.length; i++) {
        if (!mailHasClass(el, spec.classes[i])) return false;
      }
    }
    return true;
  }

  function mailSimpleSpecMatch(spec, tagNodes, classNodes, idNodes) {
    let base = null;
    let constraintCount = 0;
    if (spec.id) {
      constraintCount += 1;
      const list = idNodes.get(spec.id);
      if (!list || !list.length) return [];
      base = list;
    }
    if (spec.classes) {
      for (let i = 0; i < spec.classes.length; i++) {
        constraintCount += 1;
        const list = classNodes.get(spec.classes[i]);
        if (!list || !list.length) return [];
        if (!base || list.length < base.length) base = list;
      }
    }
    if (spec.tag) {
      constraintCount += 1;
      const list = tagNodes.get(spec.tag);
      if (!list || !list.length) return [];
      if (!base || list.length < base.length) base = list;
    }
    if (!base) return [];
    if (constraintCount === 1) return base;
    const out = [];
    for (let i = 0; i < base.length; i++) {
      if (mailNodeMatchesSpec(base[i], spec)) out.push(base[i]);
    }
    return out;
  }

  function mailSimpleGroupMatch(group, tagNodes, classNodes, idNodes, tokenCache) {
    if (group[0] === "." && !/[>+~\s#[]/.test(group) && group.indexOf(".", 1) < 0) {
      return classNodes.get(group.slice(1)) || [];
    }
    if (group[0] === "#" && !/[>+~\s.[]/.test(group) && group.indexOf("#", 1) < 0) {
      return idNodes.get(group.slice(1)) || [];
    }
    if (/^[a-z][\w-]*$/i.test(group)) {
      return tagNodes.get(group.toLowerCase()) || [];
    }
    const spec = mailParseSimpleToken(group, tokenCache);
    if (!spec) return null;
    return mailSimpleSpecMatch(spec, tagNodes, classNodes, idNodes);
  }

  function mailTwoPartGroupMatch(group, queryRoot, index, maxNodes, work, tokenCache) {
    if (/[>+~\[*]/.test(group)) return null;
    const { tagNodes, classNodes, idNodes, nodeEnter, nodeExit } = index;
    const parts = group.split(/\s+/);
    if (parts.length !== 2) return null;
    const ancestorSpec = mailParseSimpleToken(parts[0], tokenCache);
    const targetSpec = mailParseSimpleToken(parts[1], tokenCache);
    if (!ancestorSpec || !targetSpec) return null;
    const ancestors = mailSimpleSpecMatch(ancestorSpec, tagNodes, classNodes, idNodes);
    if (!ancestors.length) return [];
    const targets = mailSimpleSpecMatch(targetSpec, tagNodes, classNodes, idNodes);
    if (!targets.length) return [];

    const out = [];
    // Two-part descendant selector: pick the smallest candidate set and bound work.
    if (targets.length * 8 < ancestors.length) {
      for (let i = 0; i < targets.length; i++) {
        const b = targets[i];
        let cur = b.parentNode;
        while (cur && cur !== queryRoot && cur.nodeType === 1) {
          if (work) {
            work.used += 1;
            if (work.used > work.limit) return MAIL_WORK_EXCEEDED;
          }
          if (mailNodeMatchesSpec(cur, ancestorSpec)) {
            out.push(b);
            if (maxNodes !== Infinity && out.length > maxNodes) return MAIL_MATCH_OVER_BUDGET;
            break;
          }
          cur = cur.parentNode;
        }
      }
      return out;
    }

    if (ancestors.length * 4 < targets.length) {
      let prevExit = -1;
      let searchStart = 0;
      for (let ai = 0; ai < ancestors.length; ai++) {
        const a = ancestors[ai];
        const aEnter = nodeEnter.get(a);
        if (aEnter <= prevExit) continue;
        const aExit = nodeExit.get(a);
        prevExit = aExit;
        if (aExit === aEnter) continue;
        let lo = searchStart;
        let hi = targets.length;
        while (lo < hi) {
          if (work) {
            work.used += 1;
            if (work.used > work.limit) return MAIL_WORK_EXCEEDED;
          }
          const mid = (lo + hi) >>> 1;
          if (nodeEnter.get(targets[mid]) <= aEnter) lo = mid + 1;
          else hi = mid;
        }
        while (lo < targets.length && nodeEnter.get(targets[lo]) <= aExit) {
          if (work) {
            work.used += 1;
            if (work.used > work.limit) return MAIL_WORK_EXCEEDED;
          }
          out.push(targets[lo]);
          if (maxNodes !== Infinity && out.length > maxNodes) return MAIL_MATCH_OVER_BUDGET;
          lo += 1;
        }
        searchStart = lo;
      }
      return out;
    }

    let ai = 0;
    let bi = 0;
    let prevExit = -1;
    while (ai < ancestors.length && bi < targets.length) {
      const a = ancestors[ai];
      const aEnter = nodeEnter.get(a);
      const aExit = nodeExit.get(a);
      if (aEnter <= prevExit) {
        ai += 1;
        continue;
      }
      prevExit = aExit;
      while (bi < targets.length && nodeEnter.get(targets[bi]) <= aEnter) {
        if (work) {
          work.used += 1;
          if (work.used > work.limit) return MAIL_WORK_EXCEEDED;
        }
        bi += 1;
      }
      while (bi < targets.length && nodeEnter.get(targets[bi]) <= aExit) {
        if (work) {
          work.used += 1;
          if (work.used > work.limit) return MAIL_WORK_EXCEEDED;
        }
        out.push(targets[bi]);
        if (maxNodes !== Infinity && out.length > maxNodes) return MAIL_MATCH_OVER_BUDGET;
        bi += 1;
      }
      ai += 1;
    }
    return out;
  }

  function mailGroupCanMatch(group, tagNodes, classNodes, idNodes) {
    const parts = group.split(/\s*[>+~]\s*|\s+/);
    for (let i = 0; i < parts.length; i++) {
      const token = parts[i];
      if (!token || token === "*" || token.includes("[data-mail-body]")) continue;
      const tagMatch = token.match(/^([a-z][\w-]*)/i);
      if (tagMatch && !tagNodes.has(tagMatch[1].toLowerCase())) return false;
      for (const cls of token.matchAll(/\.([^.#[]+)/g)) {
        if (!classNodes.has(cls[1])) return false;
      }
      for (const id of token.matchAll(/#([^.#[]+)/g)) {
        if (!idNodes.has(id[1])) return false;
      }
    }
    return true;
  }

  function mailMatchRuleNodes(parent, selector, isHtmlRoot, index, maxNodes = Infinity, work = null, tokenCache = null, getQueryRoot = null) {
    const resolveRoot = (needsParentMatch) => (getQueryRoot ? getQueryRoot(needsParentMatch) : parent);
    const chargeFallback = () => {
      if (!work) return true;
      work.used += Math.max(1, index ? index.totalElements : 1);
      return work.used <= work.limit;
    };
    if (isHtmlRoot && selector.includes("[data-mail-body]")) {
      const matched = new Set();
      for (const group of selector.split(",").map((s) => s.trim()).filter(Boolean)) {
        if (group === "[data-mail-body]") {
          matched.add(parent);
          if (maxNodes !== Infinity && matched.size > maxNodes) return MAIL_MATCH_OVER_BUDGET;
          continue;
        }
        if (index && !mailGroupCanMatch(group, index.tagNodes, index.classNodes, index.idNodes)) continue;
        const scopedGroup = group.includes("[data-mail-body]")
          ? group.replace(/\[data-mail-body\]/g, ".body.is-html")
          : group;
        if (!chargeFallback()) return MAIL_WORK_EXCEEDED;
        let nodes = [];
        try { nodes = resolveRoot(true).querySelectorAll(scopedGroup); } catch { continue; }
        for (const node of nodes) {
          matched.add(node);
          if (maxNodes !== Infinity && matched.size > maxNodes) return MAIL_MATCH_OVER_BUDGET;
        }
      }
      return matched;
    }
    if (!index) {
      if (!chargeFallback()) return MAIL_WORK_EXCEEDED;
      try { return parent.querySelectorAll(selector); } catch { return []; }
    }
    const { tagNodes, classNodes, idNodes } = index;
    const baseRoot = resolveRoot(false);
    if (!selector.includes(",")) {
      const trimmed = selector.trim();
      const direct = mailSimpleGroupMatch(trimmed, tagNodes, classNodes, idNodes, tokenCache);
      if (direct !== null) {
        if (maxNodes !== Infinity && direct.length > maxNodes) return MAIL_MATCH_OVER_BUDGET;
        return direct;
      }
      const twoPart = mailTwoPartGroupMatch(trimmed, baseRoot, index, maxNodes, work, tokenCache);
      if (twoPart !== null) return twoPart;
      if (!mailGroupCanMatch(trimmed, tagNodes, classNodes, idNodes)) return [];
      if (!chargeFallback()) return MAIL_WORK_EXCEEDED;
      try { return resolveRoot(true).querySelectorAll(trimmed); } catch { return []; }
    }
    const groups = selector.split(",").map((s) => s.trim()).filter(Boolean);
    const matched = new Set();
    const queryGroups = [];
    for (const group of groups) {
      const direct = mailSimpleGroupMatch(group, tagNodes, classNodes, idNodes, tokenCache);
      if (direct !== null) {
        for (let i = 0; i < direct.length; i++) {
          matched.add(direct[i]);
          if (maxNodes !== Infinity && matched.size > maxNodes) return MAIL_MATCH_OVER_BUDGET;
        }
        continue;
      }
      const twoPart = mailTwoPartGroupMatch(group, baseRoot, index, maxNodes, work, tokenCache);
      if (twoPart === MAIL_MATCH_OVER_BUDGET || twoPart === MAIL_WORK_EXCEEDED) return twoPart;
      if (twoPart !== null) {
        for (let i = 0; i < twoPart.length; i++) {
          matched.add(twoPart[i]);
          if (maxNodes !== Infinity && matched.size > maxNodes) return MAIL_MATCH_OVER_BUDGET;
        }
      } else if (mailGroupCanMatch(group, tagNodes, classNodes, idNodes)) {
        queryGroups.push(group);
      }
    }
    if (!queryGroups.length) return matched;
    if (!chargeFallback()) return MAIL_WORK_EXCEEDED;
    const queryRoot = resolveRoot(true);
    if (!matched.size) {
      try { return queryRoot.querySelectorAll(queryGroups.join(", ")); } catch { return []; }
    }
    try {
      for (const node of queryRoot.querySelectorAll(queryGroups.join(", "))) {
        matched.add(node);
        if (maxNodes !== Infinity && matched.size > maxNodes) return MAIL_MATCH_OVER_BUDGET;
      }
    } catch { /* ignore invalid selector */ }
    return matched;
  }

  const cleanTables = new WeakSet();
  const TABLE_HIDDEN_SELECTOR = '[hidden], [aria-hidden="true" i], [role="presentation" i], [role="none" i]';
  const SURFACE_CONTAINER_TAGS = new Set(["div", "p", "table", "thead", "tbody", "tfoot", "tr", "td", "th", "center"]);
  const SECTIONING_CONTAINER_TAGS = new Set(["header", "footer", "section", "article", "main", "aside", "nav"]);
  const SURFACE_BG_KEYWORDS = new Set([
    "none", "transparent", "inherit", "initial", "unset", "revert", "revert-layer", "auto", "currentcolor",
    "no-repeat", "repeat", "repeat-x", "repeat-y", "space", "round",
    "center", "top", "bottom", "left", "right",
    "scroll", "fixed", "local", "cover", "contain",
    "border-box", "padding-box", "content-box",
    "white", "snow", "ivory",
  ]);

  function parseSurfacePx(raw) {
    const s = String(raw || "").trim();
    const m = s.match(/^(\d{1,4}(?:\.\d+)?)(?:px)?$/i);
    return m ? Number(m[1]) : 0;
  }

  function isNonWhiteRgb(r, g, b, a = 1) {
    if (!Number.isFinite(r) || !Number.isFinite(g) || !Number.isFinite(b) || !Number.isFinite(a)) return false;
    if (a <= 0.05) return false;
    return !(r >= 252 && g >= 252 && b >= 252);
  }

  function isNonWhiteColorToken(raw) {
    const v = String(raw || "").trim().toLowerCase();
    if (!v || SURFACE_BG_KEYWORDS.has(v)) return false;
    if (v[0] === "#") {
      const hex = v.slice(1);
      if (hex.length === 3 || hex.length === 4) {
        const r = parseInt(hex[0] + hex[0], 16);
        const g = parseInt(hex[1] + hex[1], 16);
        const b = parseInt(hex[2] + hex[2], 16);
        const a = hex.length === 4 ? parseInt(hex[3] + hex[3], 16) / 255 : 1;
        return isNonWhiteRgb(r, g, b, a);
      }
      if (hex.length === 6 || hex.length === 8) {
        const r = parseInt(hex.slice(0, 2), 16);
        const g = parseInt(hex.slice(2, 4), 16);
        const b = parseInt(hex.slice(4, 6), 16);
        const a = hex.length === 8 ? parseInt(hex.slice(6, 8), 16) / 255 : 1;
        return isNonWhiteRgb(r, g, b, a);
      }
      return false;
    }
    const rgbMatch = v.match(/^rgba?\(\s*([0-9.]+%?)\s*[,\s]\s*([0-9.]+%?)\s*[,\s]\s*([0-9.]+%?)(?:\s*[,/]\s*([0-9.]+%?))?\s*\)$/);
    if (rgbMatch) {
      const ch = (t) => (t.endsWith("%") ? Math.round((parseFloat(t) / 100) * 255) : parseFloat(t));
      const a = rgbMatch[4] == null ? 1 : (rgbMatch[4].endsWith("%") ? parseFloat(rgbMatch[4]) / 100 : parseFloat(rgbMatch[4]));
      return isNonWhiteRgb(ch(rgbMatch[1]), ch(rgbMatch[2]), ch(rgbMatch[3]), a);
    }
    const hslMatch = v.match(/^hsla?\(\s*[-0-9.a-z]+\s*[,\s]\s*([0-9.]+)%\s*[,\s]\s*([0-9.]+)%(?:\s*[,/]\s*([0-9.]+%?))?\s*\)$/);
    if (hslMatch) {
      const l = parseFloat(hslMatch[2]);
      const a = hslMatch[3] == null ? 1 : (hslMatch[3].endsWith("%") ? parseFloat(hslMatch[3]) / 100 : parseFloat(hslMatch[3]));
      return a > 0.05 && l < 99;
    }
    if (/^(?:hwb|lab|lch|oklab|oklch|color|color-mix)\(/i.test(v)) return true;
    return /^[a-z]{3,20}$/.test(v);
  }

  function splitCssWhitespaceTokens(value) {
    const out = [];
    let cur = "";
    let paren = 0;
    let quote = "";
    for (let i = 0; i < value.length; i++) {
      const ch = value[i];
      if (quote) {
        cur += ch;
        if (ch === quote && value[i - 1] !== "\\") quote = "";
        continue;
      }
      if (ch === '"' || ch === "'") { quote = ch; cur += ch; continue; }
      if (ch === "(") paren += 1;
      else if (ch === ")") paren = Math.max(0, paren - 1);
      if (paren === 0 && /\s/.test(ch)) {
        if (cur) { out.push(cur); cur = ""; }
        continue;
      }
      cur += ch;
    }
    if (cur) out.push(cur);
    return out;
  }

  function isStyledBackgroundProp(prop, val) {
    const raw = String(val || "").trim();
    if (!raw) return false;
    if (prop === "background-color") return isNonWhiteColorToken(raw);
    if (prop === "background-image") {
      const lower = raw.toLowerCase();
      return lower !== "none" && lower !== "initial" && lower !== "inherit" && lower !== "unset";
    }
    if (prop === "background") {
      if (/(?:url|gradient)\s*\(/i.test(raw)) return true;
      const tokens = splitCssWhitespaceTokens(raw);
      for (let i = 0; i < tokens.length; i++) {
        const tok = tokens[i];
        if (tok === "/" || /^[-+]?\d+(?:\.\d+)?(?:px|%|em|rem|pt|vh|vw)?$/.test(tok)) continue;
        if (isNonWhiteColorToken(tok)) return true;
      }
    }
    return false;
  }

  function sourceHasHiddenMarkup(el) {
    if (!el || typeof el.hasAttribute !== "function") return false;
    if (el.hasAttribute("hidden")) return true;
    const ariaHidden = el.getAttribute("aria-hidden");
    if (ariaHidden != null && ariaHidden.trim().toLowerCase() === "true") return true;
    const role = el.getAttribute("role");
    if (role != null) {
      const token = role.trim().toLowerCase();
      if (token === "presentation" || token === "none") return true;
    }
    return false;
  }

  function sourceCellUnsafeForTableColumns(el) {
    if (!el || typeof el.hasAttribute !== "function") return false;
    if (el.hasAttribute("colspan") && !/^0*1$/.test(String(el.getAttribute("colspan") || "").trim())) return true;
    if (el.hasAttribute("rowspan") && !/^0*1$/.test(String(el.getAttribute("rowspan") || "").trim())) return true;
    if (el.hasAttribute("headers")) return true;
    if (el.hasAttribute("scope") && String(el.getAttribute("scope") || "").trim().toLowerCase() !== "col") return true;
    return false;
  }

  function append(parent, source, policy, { remoteImages = false } = {}) {
    const config = policies.get(policy);
    if (!config) throw new Error("Unknown mail HTML policy");
    const {
      scopedNames,
      maxStyleChars = Infinity,
      maxStyleRules = Infinity,
      maxStyleSelectorWork = Infinity,
      skipExcessStyles = false,
    } = config;
    const imagesOn = config.allowRemote === true && remoteImages === true;
    const fragment = typeof source === "string" ? parse(source) : source;
    const allowed = new Set("p div span br hr b strong i em u s small sub sup blockquote pre code ul ol li table tbody thead tfoot tr td th col colgroup caption center font h1 h2 h3 h4 h5 h6 a".split(" "));
    const blocked = new Set("script iframe object embed svg math title template link meta base audio video source input textarea select noscript".split(" "));
    const styles = [];
    const inlines = [];
    const blockedRemoteImageList = [];
    const blockedRemoteSeen = !imagesOn ? new Map() : null;
    const recordBlockedRemote = !imagesOn
      ? (src, alt = "") => {
        if (!src) return;
        const cleanAlt = alt ? String(alt).trim().slice(0, 300) : "";
        const existing = blockedRemoteSeen.get(src);
        if (existing) {
          if (!existing.alt && cleanAlt) existing.alt = cleanAlt;
          return;
        }
        const entry = { src, alt: cleanAlt };
        blockedRemoteSeen.set(src, entry);
        blockedRemoteImageList.push(entry);
      }
      : null;
    let hiddenAncestorDepth = 0;
    const activeTables = [];
    const markActiveTablesDirty = () => {
      for (let k = 0; k < activeTables.length; k++) activeTables[k].dirty = true;
    };
    const trackSurface = policy === "received";
    let isStyledSurface = false;
    const extraSurfaceContainers = trackSurface ? new WeakSet() : null;
    const imageDims = trackSurface ? new WeakMap() : null;
    const isSurfaceContainer = (el) => {
      if (!el) return false;
      if (el === parent) return true;
      if (el.className === "mail-image-hold") return false;
      const tag = String(el.localName || "").toLowerCase();
      if (SURFACE_CONTAINER_TAGS.has(tag)) return true;
      return Boolean(extraSurfaceContainers && extraSurfaceContainers.has(el));
    };
    const noteImageDim = (el, w, h) => {
      if (!trackSurface || isStyledSurface || !el) return;
      let dims = imageDims.get(el);
      if (!dims) { dims = { w: 0, h: 0 }; imageDims.set(el, dims); }
      if (w > dims.w) dims.w = w;
      if (h > dims.h) dims.h = h;
      if (dims.w >= 480 && dims.h >= 100) isStyledSurface = true;
    };
    const noteSurfaceStyle = (el, prop, val) => {
      if (!trackSurface || isStyledSurface || !el) return;
      if (prop === "background-color" || prop === "background-image" || prop === "background") {
        if (isSurfaceContainer(el) && isStyledBackgroundProp(prop, val)) {
          isStyledSurface = true;
        }
        return;
      }
      if ((prop === "width" || prop === "height") && String(el.localName || "").toLowerCase() === "img") {
        const px = parseSurfacePx(val);
        if (px > 0) noteImageDim(el, prop === "width" ? px : 0, prop === "height" ? px : 0);
      }
    };
    const useIndex = !parent.childNodes || parent.childNodes.length === 0;
    const mountRoot = useIndex && typeof document.createDocumentFragment === "function" && typeof parent.appendChild === "function"
      ? document.createDocumentFragment()
      : null;
    const useFragment = Boolean(mountRoot && typeof mountRoot.querySelectorAll === "function");
    const copyRoot = useFragment ? mountRoot : parent;
    let detachedQueryHost = null;
    const getQueryRoot = useFragment
      ? (needsParentMatch) => {
        if (needsParentMatch && !detachedQueryHost && typeof document.createElement === "function") {
          detachedQueryHost = document.createElement(parent.localName || "div");
          if (parent.className) detachedQueryHost.className = parent.className;
          detachedQueryHost.appendChild(mountRoot);
        }
        return detachedQueryHost || mountRoot;
      }
      : null;
    const styleBuffers = new Map();
    const queueStyleEntry = (buf, prop, val) => {
      const { ops, lastIndex } = buf;
      const prevIdx = lastIndex.get(prop);
      if (prevIdx === undefined) {
        lastIndex.set(prop, ops.length);
        ops.push(prop, val);
        return;
      }
      if (mailCssKnownValid(prop, val)) {
        if (!MAIL_SHORTHAND_FAMILY.has(prop) || prevIdx === ops.length - 2) {
          ops[prevIdx + 1] = val;
          return;
        }
        ops[prevIdx] = null;
        lastIndex.set(prop, ops.length);
        ops.push(prop, val);
        return;
      }
      if (ops[prevIdx + 1] === val && (!MAIL_SHORTHAND_FAMILY.has(prop) || prevIdx === ops.length - 2)) return;
      lastIndex.set(prop, ops.length);
      ops.push(prop, val);
    };
    const queueStyleProp = (el, prop, val) => {
      if (!el || !el.style || typeof el.style.setProperty !== "function") return;
      noteSurfaceStyle(el, prop, val);
      let buf = styleBuffers.get(el);
      if (!buf) {
        buf = { ops: [], lastIndex: new Map() };
        styleBuffers.set(el, buf);
      }
      queueStyleEntry(buf, prop, val);
    };
    const queueParsedCss = (el, decls) => {
      if (!decls.length || !el || !el.style || typeof el.style.setProperty !== "function") return;
      let buf = styleBuffers.get(el);
      if (!buf) {
        buf = { ops: [], lastIndex: new Map() };
        styleBuffers.set(el, buf);
      }
      for (let i = 0; i < decls.length; i++) {
        const pair = decls[i];
        noteSurfaceStyle(el, pair[0], pair[1]);
        queueStyleEntry(buf, pair[0], pair[1]);
      }
    };
    const tagNodes = useIndex ? new Map() : null;
    const classNodes = useIndex ? new Map() : null;
    const idNodes = useIndex ? new Map() : null;
    const nodeEnter = useIndex ? new Map() : null;
    const nodeExit = useIndex ? new Map() : null;
    let dfsOrder = 0;
    const indexNode = (el) => {
      if (!useIndex) return 0;
      dfsOrder += 1;
      const enter = dfsOrder;
      nodeEnter.set(el, enter);
      nodeExit.set(el, enter);
      const tag = el.localName;
      let byTag = tagNodes.get(tag);
      if (!byTag) { byTag = []; tagNodes.set(tag, byTag); }
      byTag.push(el);
      const cls = el.getAttribute("class");
      if (cls) {
        const parts = cls.split(/\s+/);
        for (let i = 0; i < parts.length; i++) {
          const token = parts[i];
          if (!token) continue;
          let byClass = classNodes.get(token);
          if (!byClass) { byClass = []; classNodes.set(token, byClass); }
          if (byClass[byClass.length - 1] !== el) byClass.push(el);
        }
      }
      const id = el.getAttribute("id");
      if (id) {
        let byId = idNodes.get(id);
        if (!byId) { byId = []; idNodes.set(id, byId); }
        byId.push(el);
      }
      return enter;
    };
    const finishNode = (el) => {
      if (useIndex) nodeExit.set(el, dfsOrder);
    };
    let styleChars = 0;
    let sheetChars = 0;
    let inlineChars = 0;
    let formattingLimited = false;
    let hasMailBodyNode = false;
    let unsupportedImages = 0;
    let blockedRemoteImages = 0;
    function decorate(dest, tag, source) {
      if (typeof source.hasAttributes === "function" && !source.hasAttributes()) return;
      let blockedLayoutBg = false;
      const layoutRemote = recordBlockedRemote
        ? (url) => { blockedLayoutBg = true; recordBlockedRemote(url); }
        : (trackSurface ? () => { blockedLayoutBg = true; } : null);
      mailCopyLayout(dest, tag, source, imagesOn, scopedNames, layoutRemote);
      if (trackSurface && !isStyledSurface && isSurfaceContainer(dest)) {
        if (blockedLayoutBg || (typeof dest.getAttribute === "function" && dest.getAttribute("background"))) {
          isStyledSurface = true;
        } else if (typeof dest.getAttribute === "function") {
          const bgAttr = dest.getAttribute("bgcolor");
          if (bgAttr && isNonWhiteColorToken(bgAttr)) isStyledSurface = true;
        }
      }
      const inline = mailInlineStyle(source);
      if (inline) inlines.push({ el: dest, css: inline });
    }
    function placeImage(source, target) {
      const alt = String(source.getAttribute("alt") || "").slice(0, 300);
      const rawSrc = source.getAttribute("src");
      const remote = mailRemoteUrl(rawSrc);
      const shown = mailImageSrc(rawSrc, imagesOn);
      const width = mailMeasure(source.getAttribute("width"));
      const height = mailMeasure(source.getAttribute("height"));
      if (trackSurface && !isStyledSurface && (remote || shown)) {
        const wPx = parseSurfacePx(width);
        const hPx = parseSurfacePx(height);
        if (wPx >= 480 && hPx >= 100) isStyledSurface = true;
      }
      if (shown) {
        const image = document.createElement("img");
        image.alt = alt;
        image.referrerPolicy = "no-referrer";
        image.src = shown;
        if (width) image.setAttribute("width", width);
        if (height) image.setAttribute("height", height);
        if (trackSurface && !isStyledSurface && (width || height)) {
          noteImageDim(image, parseSurfacePx(width), parseSurfacePx(height));
        }
        const align = String(source.getAttribute("align") || "").trim().toLowerCase();
        if (MAIL_ALIGN.has(align)) image.setAttribute("align", align);
        const klass = mailScopeClass(source.getAttribute("class"), scopedNames);
        if (klass) image.setAttribute("class", klass);
        const id = mailScopeToken(source.getAttribute("id"), scopedNames);
        if (id) image.setAttribute("id", id);
        const inline = mailInlineStyle(source);
        if (inline) inlines.push({ el: image, css: inline });
        if (typeof image.addEventListener === "function") {
          image.addEventListener("load", () => {
            if (image.naturalWidth > image.clientWidth + 1 && image.style && image.style.setProperty) image.style.setProperty("height", "auto");
          });
        }
        target.appendChild(image);
        indexNode(image);
        return;
      }
      if (remote) {
        blockedRemoteImages += 1;
        if (recordBlockedRemote) recordBlockedRemote(remote, alt);
      } else {
        unsupportedImages += 1;
      }
      if (remote && (width || height)) {
        const hold = document.createElement("span");
        hold.className = "mail-image-hold";
        if (typeof hold.setAttribute === "function") {
          hold.setAttribute("class", "mail-image-hold");
          hold.setAttribute("role", "img");
          if (alt) hold.setAttribute("aria-label", alt);
        }
        const px = (measure) => /^\d+$/.test(measure) ? measure + "px" : measure;
        if (hold.style && hold.style.setProperty) {
          queueStyleProp(hold, "display", "inline-block");
          queueStyleProp(hold, "max-width", "100%");
          queueStyleProp(hold, "vertical-align", "middle");
          queueStyleProp(hold, "background", "#eef1f4");
          if (width) queueStyleProp(hold, "width", px(width));
          if (height) queueStyleProp(hold, "height", px(height));
        }
        target.appendChild(hold);
        indexNode(hold);
        return;
      }
      if (alt) target.appendChild(document.createTextNode(alt));
    }
    function applyBodyAttributes(dest, source) {
      if (!dest || !dest.style || typeof dest.style.setProperty !== "function") return;
      const bg = mailColor(source.getAttribute("bgcolor"));
      if (bg) queueStyleProp(dest, "background-color", bg);
      const text = mailColor(source.getAttribute("text"));
      if (text) queueStyleProp(dest, "color", text);
      const bgUrl = mailRemoteUrl(source.getAttribute("background"));
      if (bgUrl) {
        if (trackSurface) isStyledSurface = true;
        if (imagesOn) queueStyleProp(dest, "background-image", 'url("' + bgUrl.replace(/"/g, "") + '")');
        else if (recordBlockedRemote) recordBlockedRemote(bgUrl, "");
      }
    }
    function copy(source, target) {
      if (!source) return;
      if (source.nodeType === 3) { target.appendChild(document.createTextNode(source.textContent)); return; }
      if (source.nodeType !== 1) return;
      if (policy === "mail-template" && source.matches("img, [data-compose-signature], [data-compose-reply-quote]")) return;
      const tag = String(source.localName || "").toLowerCase();
      if (!tag) return;
      const hasHidden = sourceHasHiddenMarkup(source);
      if (hasHidden && activeTables.length) markActiveTablesDirty();
      if (tag === "style") { styles.push(source.textContent || ""); return; }
      if (tag === "head") {
        if (hasHidden) hiddenAncestorDepth += 1;
        for (const child of source.childNodes) if (child.nodeType === 1) copy(child, target);
        if (hasHidden) hiddenAncestorDepth -= 1;
        return;
      }
      if (tag === "html" || tag === "body" || tag === "form") {
        if (tag === "body") applyBodyAttributes(target === copyRoot ? parent : target, source);
        if (hasHidden) hiddenAncestorDepth += 1;
        for (const child of source.childNodes) copy(child, target);
        if (hasHidden) hiddenAncestorDepth -= 1;
        return;
      }
      if (blocked.has(tag)) {
        if (activeTables.length && typeof source.querySelector === "function" &&
            (source.querySelector(TABLE_HIDDEN_SELECTOR) || source.querySelector("th, td"))) {
          markActiveTablesDirty();
        }
        return;
      }
      if (tag === "img") { placeImage(source, target); return; }
      if (tag === "a") {
        const href = mailHref(source.getAttribute("href"));
        const dest = href ? document.createElement("a") : document.createElement("span");
        if (href) {
          dest.setAttribute("href", href);
          dest.setAttribute("target", "_blank");
          dest.setAttribute("rel", "noopener noreferrer");
          const title = String(source.getAttribute("title") || "").replace(/[\u0000-\u001f]/g, "").trim().slice(0, 200);
          if (title) dest.setAttribute("title", title);
        }
        decorate(dest, href ? "a" : "span", source);
        indexNode(dest);
        if (hasHidden) hiddenAncestorDepth += 1;
        for (const child of source.childNodes) copy(child, dest);
        if (hasHidden) hiddenAncestorDepth -= 1;
        finishNode(dest);
        target.appendChild(dest);
        return;
      }
      if ((tag === "th" || tag === "td") && activeTables.length && sourceCellUnsafeForTableColumns(source)) {
        markActiveTablesDirty();
      }
      const keep = allowed.has(tag);
      const dest = keep ? document.createElement(tag) : document.createElement("span");
      if (extraSurfaceContainers && !keep && SECTIONING_CONTAINER_TAGS.has(tag)) {
        extraSurfaceContainers.add(dest);
      }
      if (tag === "div" && source.getAttribute("data-mail-body") != null) {
        dest.setAttribute("data-mail-body", "");
        hasMailBodyNode = true;
        applyBodyAttributes(dest, source);
      }
      decorate(dest, keep ? tag : "span", source);
      indexNode(dest);
      const tableEntry = tag === "table" ? { dirty: hiddenAncestorDepth > 0 || hasHidden } : null;
      if (tableEntry) activeTables.push(tableEntry);
      if (hasHidden) hiddenAncestorDepth += 1;
      for (const child of source.childNodes) copy(child, dest);
      if (hasHidden) hiddenAncestorDepth -= 1;
      if (tableEntry) {
        activeTables.pop();
        if (!tableEntry.dirty) cleanTables.add(dest);
      }
      finishNode(dest);
      target.appendChild(dest);
    }
    for (const child of fragment.childNodes) copy(child, copyRoot);
    const rules = [];
    const ruleCap = skipExcessStyles && Number.isFinite(maxStyleRules) ? maxStyleRules : Infinity;
    const styleParseState = skipExcessStyles ? { truncated: false } : null;
    for (let i = 0; i < styles.length; i++) {
      const remainingRules = ruleCap === Infinity ? 300 : Math.max(0, ruleCap - rules.length);
      if (ruleCap !== Infinity && remainingRules === 0) {
        // Probe if any further valid rule exists before flagging formattingLimited.
        const probe = mailStyleRules(styles[i], scopedNames, 1, styleParseState);
        if (probe.length || (styleParseState && styleParseState.truncated)) {
          formattingLimited = true;
          break;
        }
        continue;
      }
      const parsedRules = mailStyleRules(styles[i], scopedNames, remainingRules, styleParseState);
      for (let j = 0; j < parsedRules.length; j++) rules.push(parsedRules[j]);
    }
    if (styleParseState && styleParseState.truncated) formattingLimited = true;
    const hasMailBody = useIndex
      ? hasMailBodyNode
      : typeof parent.querySelector === "function" && Boolean(parent.querySelector("[data-mail-body]"));
    const isHtmlRoot = !hasMailBody && (
      typeof parent.matches === "function"
        ? parent.matches(".body.is-html")
        : Boolean(parent.classList && parent.classList.contains("body") && parent.classList.contains("is-html"))
    );
    const domIndex = useIndex ? { tagNodes, classNodes, idNodes, nodeEnter, nodeExit, totalElements: dfsOrder } : null;
    const selectorCache = new Map();
    const tokenCache = new Map();
    const selectorWork = skipExcessStyles && Number.isFinite(maxStyleSelectorWork)
      ? { used: 0, limit: maxStyleSelectorWork }
      : null;
    const chargeBudget = (len, isInline) => {
      if (skipExcessStyles) {
        if (isInline) {
          if (inlineChars + len > maxStyleChars) { formattingLimited = true; return false; }
          inlineChars += len;
        } else {
          if (sheetChars + len > maxStyleChars) { formattingLimited = true; return false; }
          sheetChars += len;
        }
        return true;
      }
      styleChars += len;
      if (styleChars > maxStyleChars) throw new Error("Quoted HTML style limit exceeded");
      return true;
    };
    const applySheet = (important) => {
      if (typeof parent.querySelectorAll !== "function" || !rules.length) return;
      for (const rule of rules) {
        const rawLen = rule.body.length;
        if (!rawLen) continue;
        if (!rule.parsed) {
          let blockedBg = false;
          const onBlocked = recordBlockedRemote
            ? (url) => { blockedBg = true; recordBlockedRemote(url); }
            : (trackSurface ? () => { blockedBg = true; } : null);
          rule.parsed = mailParseCssDecls(rule.body, imagesOn, onBlocked);
          rule.hadBlockedBg = blockedBg;
        }
        const decls = important ? rule.parsed.important : rule.parsed.normal;
        if (!decls.length && !(trackSurface && !important && rule.hadBlockedBg)) continue;
        let maxNodes = Infinity;
        if (skipExcessStyles) {
          if (sheetChars + rawLen > maxStyleChars) {
            formattingLimited = true;
            if (sheetChars >= maxStyleChars) break;
            continue;
          }
          maxNodes = Math.floor((maxStyleChars - sheetChars) / rawLen);
        }
        let nodes;
        const cached = selectorCache.get(rule.selector);
        if (cached && cached.nodes !== undefined) {
          nodes = cached.nodes;
        } else if (cached && cached.minCount > maxNodes) {
          formattingLimited = true;
          continue;
        } else {
          if (selectorWork && selectorWork.used > selectorWork.limit) {
            formattingLimited = true;
            break;
          }
          const matched = mailMatchRuleNodes(parent, rule.selector, isHtmlRoot, domIndex, maxNodes, selectorWork, tokenCache, getQueryRoot);
          if (matched === MAIL_WORK_EXCEEDED) {
            formattingLimited = true;
            break;
          }
          if (matched === MAIL_MATCH_OVER_BUDGET) {
            const nextMin = maxNodes + 1;
            if (!cached || nextMin > cached.minCount) selectorCache.set(rule.selector, { minCount: nextMin });
            formattingLimited = true;
            continue;
          }
          nodes = matched;
          selectorCache.set(rule.selector, { nodes });
        }
        const count = typeof nodes.length === "number" ? nodes.length : nodes.size;
        if (!count) continue;
        if (trackSurface && !isStyledSurface && rule.hadBlockedBg) {
          for (const node of nodes) {
            if (isSurfaceContainer(node)) { isStyledSurface = true; break; }
          }
        }
        if (!decls.length || !chargeBudget(rawLen * count, false)) continue;
        for (const node of nodes) queueParsedCss(node, decls);
      }
    };
    const importantInlines = [];
    const inlineParseCache = new Map();
    applySheet(false);
    for (const item of inlines) {
      const len = item.css.length;
      if (!chargeBudget(len, true)) break;
      let parsed = inlineParseCache.get(item.css);
      if (!parsed) {
        let blockedBg = false;
        const onBlocked = recordBlockedRemote
          ? (url) => { blockedBg = true; recordBlockedRemote(url); }
          : (trackSurface ? () => { blockedBg = true; } : null);
        parsed = mailParseCssDecls(item.css, imagesOn, onBlocked);
        parsed.hadBlockedBg = blockedBg;
        if (inlineParseCache.size < 512) inlineParseCache.set(item.css, parsed);
      }
      if (trackSurface && !isStyledSurface && parsed.hadBlockedBg && isSurfaceContainer(item.el)) {
        isStyledSurface = true;
      }
      if (parsed.normal.length) queueParsedCss(item.el, parsed.normal);
      if (parsed.important.length) importantInlines.push({ el: item.el, decls: parsed.important, len });
    }
    applySheet(true);
    for (const item of importantInlines) {
      if (!chargeBudget(item.len, true)) break;
      queueParsedCss(item.el, item.decls);
    }
    for (const [el, buf] of styleBuffers) mailSetParsedCss(el, buf);
    if (useFragment) {
      if (detachedQueryHost) {
        while (detachedQueryHost.firstChild) mountRoot.appendChild(detachedQueryHost.firstChild);
      }
      parent.appendChild(mountRoot);
    }
    const mailSurface = trackSurface ? (isStyledSurface ? "styled" : "plain-html") : undefined;
    if (mailSurface && parent) {
      if (parent.dataset) parent.dataset.mailSurface = mailSurface;
      else if (typeof parent.setAttribute === "function") parent.setAttribute("data-mail-surface", mailSurface);
    }
    return {
      formattingLimited,
      unsupportedImages,
      blockedRemoteImages,
      blockedRemoteImageList,
      removedImages: unsupportedImages + blockedRemoteImages,
      ...(mailSurface ? { mailSurface } : {}),
    };
  }

  let lastReport = null;

  function serialize(html, policy) {
    lastReport = null;
    const root = document.createElement("div");
    lastReport = append(root, html, policy);
    return root.innerHTML;
  }

  function lastSerializeReport() {
    return lastReport;
  }

  function isCleanTable(table) {
    return Boolean(table && cleanTables.has(table));
  }

  window.morrowMailSanitizer = Object.freeze({
    append, parse, serialize, lastSerializeReport, isCleanTable, parkStyles: parkMailStyleAttributes, inlineStyle: mailInlineStyle,
    color: mailColor, href: mailHref, applyEditorStyle: (element, css) => mailApplyCss(element, css, false),
  });
})();
