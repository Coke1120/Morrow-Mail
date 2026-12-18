// Rebuilds mail HTML in the renderer through a limited tag/CSS allowlist.
(() => {
  "use strict";

  // Only received mail may opt in to remote resources. Canonical draft and
  // editor readback already use names scoped by this sanitizer.
  const policies = new Map([
    ["received", { allowRemote: true }],
    ["editable-quote", { maxStyleChars: 250000, skipExcessStyles: true }],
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
  function mailCssValue(prop, raw, imagesOn) {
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

  function mailParseCssDecls(css, imagesOn) {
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
      const value = mailCssValue(prop, raw, imagesOn);
      if (!value) continue;
      (isImportant ? important : normal).push([prop, value]);
    }
    return { normal, important };
  }

  function mailSetParsedCss(el, decls) {
    if (!decls.length || !el || !el.style || typeof el.style.setProperty !== "function") return;
    for (let i = 0; i < decls.length; i++) {
      const pair = decls[i];
      try { el.style.setProperty(pair[0], pair[1], ""); } catch { /* ignore a rejected declaration */ }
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

  function mailStyleRules(css, scopedNames) {
    const text = String(css || "")
      .replace(/\/\*[\s\S]*?\*\//g, "")
      .replace(/<!--|-->/g, "")
      .replace(/@import[^;]*;?/gi, "")
      .replace(/@charset[^;]*;?/gi, "")
      .slice(0, 100000);
    const rules = [];
    function walk(body) {
      let i = 0;
      while (i < body.length && rules.length < 300) {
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
        else if (selector && !selector.startsWith("@") && mailSelectorOk(selector)) rules.push({ selector: mailScopeSelector(selector, scopedNames), body: inner });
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

  function mailCopyLayout(el, tag, source, imagesOn, scopedNames) {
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
    if (imagesOn && /^(table|thead|tbody|tfoot|tr|td|th)$/.test(tag)) {
      const bg = mailRemoteUrl(source.getAttribute("background"));
      if (bg) mailSet(el, "background", bg);
    }
  }

  // style-src 'self' refuses a style attribute while the parser builds the tree.
  // Rename it first so the console stays quiet, then read the parked value below.
  function parkMailStyleAttributes(html) {
    const src = String(html || "");
    const out = [];
    const len = src.length;
    let i = 0;
    while (i < len) {
      const lt = src.indexOf("<", i);
      if (lt < 0) { out.push(src.slice(i)); break; }
      if (lt > i) out.push(src.slice(i, lt));
      if (src.startsWith("<!--", lt)) {
        const end = src.indexOf("-->", lt + 4);
        const stop = end < 0 ? len : end + 3;
        out.push(src.slice(lt, stop));
        i = stop;
        continue;
      }
      if (src.startsWith("<!", lt) || src.startsWith("<?", lt)) {
        const end = src.indexOf(">", lt + 2);
        const stop = end < 0 ? len : end + 1;
        out.push(src.slice(lt, stop));
        i = stop;
        continue;
      }
      if (src.charCodeAt(lt + 1) === 47) {
        const end = src.indexOf(">", lt + 2);
        const stop = end < 0 ? len : end + 1;
        const rawClose = src.slice(lt, stop);
        out.push(/^<\/body(?:\s[^>]*)?>$/i.test(rawClose) ? "</div>" : rawClose);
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
      if (j === nameStart) { out.push("<"); i = lt + 1; continue; }
      const tag = src.slice(nameStart, j);
      const isBodyTag = /^body$/i.test(tag);
      out.push(isBodyTag ? '<div data-mail-body=""' : src.slice(lt, j));
      let closed = false;
      while (j < len && !closed) {
        const c = src.charCodeAt(j);
        if (c === 32 || c === 9 || c === 10 || c === 12 || c === 13) {
          const wsStart = j;
          j += 1;
          while (j < len) {
            const w = src.charCodeAt(j);
            if (w !== 32 && w !== 9 && w !== 10 && w !== 12 && w !== 13) break;
            j += 1;
          }
          out.push(src.slice(wsStart, j));
          continue;
        }
        if (c === 62) { out.push(">"); j += 1; closed = true; break; }
        if (c === 47 && src.charCodeAt(j + 1) === 62) { out.push("/>"); j += 2; closed = true; break; }
        const attrStart = j;
        while (j < len) {
          const a = src.charCodeAt(j);
          if (a === 32 || a === 9 || a === 10 || a === 12 || a === 13 || a === 61 || a === 47 || a === 62) break;
          j += 1;
        }
        const name = src.slice(attrStart, j);
        if (!name) { out.push(src[j] || ""); j += 1; continue; }
        out.push(/^style$/i.test(name) ? "data-mail-style" : name);
        const eqWsStart = j;
        while (j < len) {
          const s = src.charCodeAt(j);
          if (s !== 32 && s !== 9 && s !== 10 && s !== 12 && s !== 13) break;
          j += 1;
        }
        if (j > eqWsStart) out.push(src.slice(eqWsStart, j));
        if (src.charCodeAt(j) !== 61) continue;
        out.push("=");
        j += 1;
        const valWsStart = j;
        while (j < len) {
          const s = src.charCodeAt(j);
          if (s !== 32 && s !== 9 && s !== 10 && s !== 12 && s !== 13) break;
          j += 1;
        }
        if (j > valWsStart) out.push(src.slice(valWsStart, j));
        const q = src.charCodeAt(j);
        if (q === 34 || q === 39) {
          const end = src.indexOf(src[j], j + 1);
          const stop = end < 0 ? len : end + 1;
          out.push(src.slice(j, stop));
          j = stop;
        } else {
          const start = j;
          while (j < len) {
            const u = src.charCodeAt(j);
            if (u === 32 || u === 9 || u === 10 || u === 12 || u === 13 || u === 62) break;
            j += 1;
          }
          out.push(src.slice(start, j));
        }
      }
      i = j;
      if (/^(style|script|textarea|title|iframe|xmp|noembed|noframes)$/i.test(tag)) {
        const rest = src.slice(i);
        const close = new RegExp("</" + tag.replace(/[^\w:-]/g, "") + "(?:\\s[^>]*)?>", "i");
        const found = close.exec(rest);
        if (!found) { out.push(rest); i = len; }
        else {
          const stop = found.index + found[0].length;
          out.push(rest.slice(0, stop));
          i += stop;
        }
      }
    }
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

  function mailSimpleGroupMatch(group, tagNodes, classNodes, idNodes) {
    if (group[0] === "." && !/[>+~\s#[]/.test(group) && group.indexOf(".", 1) < 0) {
      return classNodes.get(group.slice(1)) || [];
    }
    if (group[0] === "#" && !/[>+~\s.[]/.test(group) && group.indexOf("#", 1) < 0) {
      return idNodes.get(group.slice(1)) || [];
    }
    if (/^[a-z][\w-]*$/i.test(group)) {
      return tagNodes.get(group.toLowerCase()) || [];
    }
    const tagClass = group.match(/^([a-z][\w-]*)\.([^\s>+~.#[]+)$/i);
    if (tagClass) {
      const list = classNodes.get(tagClass[2]);
      if (!list) return [];
      const t = tagClass[1].toLowerCase();
      return list.filter((el) => el.localName === t);
    }
    return null;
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

  function mailMatchRuleNodes(parent, selector, isHtmlRoot, index) {
    if (isHtmlRoot && selector.includes("[data-mail-body]")) {
      const matched = new Set();
      for (const group of selector.split(",").map((s) => s.trim()).filter(Boolean)) {
        if (group === "[data-mail-body]") {
          matched.add(parent);
          continue;
        }
        if (index && !mailGroupCanMatch(group, index.tagNodes, index.classNodes, index.idNodes)) continue;
        const scopedGroup = group.includes("[data-mail-body]")
          ? group.replace(/\[data-mail-body\]/g, ".body.is-html")
          : group;
        let nodes = [];
        try { nodes = parent.querySelectorAll(scopedGroup); } catch { continue; }
        for (const node of nodes) matched.add(node);
      }
      return matched;
    }
    if (!index) {
      try { return parent.querySelectorAll(selector); } catch { return []; }
    }
    const { tagNodes, classNodes, idNodes } = index;
    if (!selector.includes(",")) {
      const trimmed = selector.trim();
      const direct = mailSimpleGroupMatch(trimmed, tagNodes, classNodes, idNodes);
      if (direct !== null) return direct;
      if (!mailGroupCanMatch(trimmed, tagNodes, classNodes, idNodes)) return [];
      try { return parent.querySelectorAll(trimmed); } catch { return []; }
    }
    const groups = selector.split(",").map((s) => s.trim()).filter(Boolean);
    const matched = new Set();
    const queryGroups = [];
    for (const group of groups) {
      const direct = mailSimpleGroupMatch(group, tagNodes, classNodes, idNodes);
      if (direct !== null) {
        for (let i = 0; i < direct.length; i++) matched.add(direct[i]);
      } else if (mailGroupCanMatch(group, tagNodes, classNodes, idNodes)) {
        queryGroups.push(group);
      }
    }
    if (!queryGroups.length) return matched;
    if (!matched.size) {
      try { return parent.querySelectorAll(queryGroups.join(", ")); } catch { return []; }
    }
    try {
      for (const node of parent.querySelectorAll(queryGroups.join(", "))) matched.add(node);
    } catch { /* ignore invalid selector */ }
    return matched;
  }

  function append(parent, source, policy, { remoteImages = false } = {}) {
    const config = policies.get(policy);
    if (!config) throw new Error("Unknown mail HTML policy");
    const { scopedNames, maxStyleChars = Infinity, skipExcessStyles = false } = config;
    const imagesOn = config.allowRemote === true && remoteImages === true;
    const fragment = typeof source === "string" ? parse(source) : source;
    const allowed = new Set("p div span br hr b strong i em u s small sub sup blockquote pre code ul ol li table tbody thead tfoot tr td th col colgroup caption center font h1 h2 h3 h4 h5 h6 a".split(" "));
    const blocked = new Set("script iframe object embed svg math title template link meta base audio video source input textarea select noscript".split(" "));
    const styles = [];
    const inlines = [];
    const useIndex = !parent.childNodes || parent.childNodes.length === 0;
    const tagNodes = useIndex ? new Map() : null;
    const classNodes = useIndex ? new Map() : null;
    const idNodes = useIndex ? new Map() : null;
    const indexNode = (el) => {
      if (!useIndex) return;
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
          byClass.push(el);
        }
      }
      const id = el.getAttribute("id");
      if (id) {
        let byId = idNodes.get(id);
        if (!byId) { byId = []; idNodes.set(id, byId); }
        byId.push(el);
      }
    };
    let styleChars = 0;
    let sheetChars = 0;
    let inlineChars = 0;
    let formattingLimited = false;
    let unsupportedImages = 0;
    let blockedRemoteImages = 0;
    function decorate(dest, tag, source) {
      if (typeof source.hasAttributes === "function" && !source.hasAttributes()) return;
      mailCopyLayout(dest, tag, source, imagesOn, scopedNames);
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
      if (shown) {
        const image = document.createElement("img");
        image.alt = alt;
        image.referrerPolicy = "no-referrer";
        image.src = shown;
        if (width) image.setAttribute("width", width);
        if (height) image.setAttribute("height", height);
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
      if (remote) blockedRemoteImages += 1;
      else unsupportedImages += 1;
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
          hold.style.setProperty("display", "inline-block");
          hold.style.setProperty("max-width", "100%");
          hold.style.setProperty("vertical-align", "middle");
          hold.style.setProperty("background", "#eef1f4");
          if (width) hold.style.setProperty("width", px(width));
          if (height) hold.style.setProperty("height", px(height));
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
      if (bg) dest.style.setProperty("background-color", bg);
      const text = mailColor(source.getAttribute("text"));
      if (text) dest.style.setProperty("color", text);
      if (imagesOn) {
        const bgUrl = mailRemoteUrl(source.getAttribute("background"));
        if (bgUrl) dest.style.setProperty("background-image", 'url("' + bgUrl.replace(/"/g, "") + '")');
      }
    }
    function copy(source, target) {
      if (!source) return;
      if (source.nodeType === 3) { target.appendChild(document.createTextNode(source.textContent)); return; }
      if (source.nodeType !== 1) return;
      if (policy === "mail-template" && source.matches("img, [data-compose-signature], [data-compose-reply-quote]")) return;
      const tag = String(source.localName || "").toLowerCase();
      if (!tag) return;
      if (tag === "style") { styles.push(source.textContent || ""); return; }
      if (tag === "head") {
        for (const child of source.childNodes) if (child.nodeType === 1) copy(child, target);
        return;
      }
      if (tag === "html" || tag === "body" || tag === "form") {
        if (tag === "body") applyBodyAttributes(target, source);
        for (const child of source.childNodes) copy(child, target);
        return;
      }
      if (blocked.has(tag)) return;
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
        for (const child of source.childNodes) copy(child, dest);
        target.appendChild(dest);
        return;
      }
      const keep = allowed.has(tag);
      const dest = keep ? document.createElement(tag) : document.createElement("span");
      if (tag === "div" && source.getAttribute("data-mail-body") != null) {
        dest.setAttribute("data-mail-body", "");
        applyBodyAttributes(dest, source);
      }
      decorate(dest, keep ? tag : "span", source);
      indexNode(dest);
      for (const child of source.childNodes) copy(child, dest);
      target.appendChild(dest);
    }
    for (const child of fragment.childNodes) copy(child, parent);
    let rules = styles.flatMap((css) => mailStyleRules(css, scopedNames));
    if (skipExcessStyles && rules.length > 600) {
      rules = rules.slice(0, 600);
      formattingLimited = true;
    }
    const hasMailBody = useIndex
      ? typeof parent.querySelector === "function" && Boolean(tagNodes.has("div") && parent.querySelector("[data-mail-body]"))
      : typeof parent.querySelector === "function" && Boolean(parent.querySelector("[data-mail-body]"));
    const isHtmlRoot = !hasMailBody && (
      typeof parent.matches === "function"
        ? parent.matches(".body.is-html")
        : Boolean(parent.classList && parent.classList.contains("body") && parent.classList.contains("is-html"))
    );
    const domIndex = useIndex ? { tagNodes, classNodes, idNodes } : null;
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
        if (!rule.parsed) rule.parsed = mailParseCssDecls(rule.body, imagesOn);
        const decls = important ? rule.parsed.important : rule.parsed.normal;
        if (!decls.length) continue;
        if (skipExcessStyles && sheetChars + rawLen > maxStyleChars) {
          formattingLimited = true;
          if (sheetChars >= maxStyleChars) break;
          continue;
        }
        const nodes = rule.matchedNodes !== undefined
          ? rule.matchedNodes
          : mailMatchRuleNodes(parent, rule.selector, isHtmlRoot, domIndex);
        if (rule.parsed.important.length && rule.matchedNodes === undefined) rule.matchedNodes = nodes;
        const count = typeof nodes.length === "number" ? nodes.length : nodes.size;
        if (!count || !chargeBudget(rawLen * count, false)) continue;
        for (const node of nodes) mailSetParsedCss(node, decls);
      }
    };
    const importantInlines = [];
    applySheet(false);
    for (const item of inlines) {
      const len = item.css.length;
      if (!chargeBudget(len, true)) break;
      const parsed = mailParseCssDecls(item.css, imagesOn);
      if (parsed.normal.length) mailSetParsedCss(item.el, parsed.normal);
      if (parsed.important.length) importantInlines.push({ el: item.el, decls: parsed.important, len });
    }
    applySheet(true);
    for (const item of importantInlines) {
      if (!chargeBudget(item.len, true)) break;
      mailSetParsedCss(item.el, item.decls);
    }
    return {
      formattingLimited,
      unsupportedImages,
      blockedRemoteImages,
      removedImages: unsupportedImages + blockedRemoteImages,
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

  window.morrowMailSanitizer = Object.freeze({
    append, parse, serialize, lastSerializeReport, parkStyles: parkMailStyleAttributes, inlineStyle: mailInlineStyle,
    color: mailColor, href: mailHref, applyEditorStyle: (element, css) => mailApplyCss(element, css, false),
  });
})();
