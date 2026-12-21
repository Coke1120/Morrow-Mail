// Offline workflow regressions: real renderer functions, mocked IPC, no credentials.
const assert = require('assert');
const fs = require('fs');
const path = require('path');
const vm = require('vm');
function loadComposeBodyModules(context) {
  for (const script of ['mail-html-sanitizer', 'compose-format']) {
    vm.runInContext(fs.readFileSync(path.join(__dirname, `../renderer/${script}.js`), 'utf8'), context);
  }
}

function renderer(extra = {}) {
  const context = vm.createContext({ window: { morrow: {} }, document: {}, console, URL, setTimeout, clearTimeout, ...extra });
  context.window.morrowComposePolicy = require('../shared/compose-policy');
  context.window.morrowMailContextOwner = require('../shared/mail-context-owner');
  context.window.morrowAgentWorkspace = require('../renderer/agent-workspace');
  context.window.morrowBotAccessUi = require('../renderer/bot-access-ui');
  loadComposeBodyModules(context);
  const source = fs.readFileSync(path.join(__dirname, '../renderer/app.js'), 'utf8').replace(/boot\(\)\.catch\([^\n]+\);\s*$/, '');
  vm.runInContext(source, context);
  return { context, run: (code) => vm.runInContext(code, context) };
}
function createSanitizerDomFixture() {
  function parseAttrs(raw) {
    const attrs = new Map();
    const re = /([^\s=/>]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+)))?/g;
    let m;
    while ((m = re.exec(raw))) attrs.set(m[1].toLowerCase(), m[2] ?? m[3] ?? m[4] ?? "");
    return attrs;
  }
  class MiniStyle {
    constructor(el) { this._el = el; this._map = new Map(); }
    setProperty(prop, value) { this._map.set(String(prop).toLowerCase(), String(value)); }
    getPropertyValue(prop) { return this._map.get(String(prop).toLowerCase()) || ""; }
  }
  class MiniClassList {
    constructor(el) { this._el = el; }
    _tokens() { return String(this._el.getAttribute("class") || "").split(/\s+/).filter(Boolean); }
    contains(name) { return this._tokens().includes(name); }
  }
  class MiniNode {
    constructor(nodeType, localName = "") {
      this.nodeType = nodeType;
      this.localName = localName;
      this.tagName = localName.toUpperCase();
      this.childNodes = [];
      this.parentNode = null;
      this._attrs = new Map();
      this.style = nodeType === 1 ? new MiniStyle(this) : null;
      this.classList = nodeType === 1 ? new MiniClassList(this) : null;
      this.textContent = "";
    }
    setAttribute(k, v) { this._attrs.set(String(k).toLowerCase(), String(v)); }
    getAttribute(k) { const key = String(k).toLowerCase(); return this._attrs.has(key) ? this._attrs.get(key) : null; }
    hasAttribute(k) { return this._attrs.has(String(k).toLowerCase()); }
    get className() { return this.getAttribute("class") || ""; }
    set className(v) { this.setAttribute("class", v); }
    appendChild(child) { child.parentNode = this; this.childNodes.push(child); return child; }
    matches(selector) {
      return selector.split(",").some((group) => matchChain(this, group.trim()));
    }
    querySelectorAll(selector) {
      const out = [];
      const groups = selector.split(",").map((s) => s.trim()).filter(Boolean);
      const walk = (node) => {
        for (const child of node.childNodes) {
          if (child.nodeType === 1) {
            if (groups.some((g) => matchChain(child, g, this))) out.push(child);
            walk(child);
          }
        }
      };
      walk(this);
      return out;
    }
    querySelector(selector) { return this.querySelectorAll(selector)[0] || null; }
  }
  function matchSimple(el, simple) {
    if (!el || el.nodeType !== 1) return false;
    let rest = simple.trim();
    if (!rest) return false;
    if (rest === "*") return true;
    const tagMatch = rest.match(/^([a-z][\w-]*)/i);
    if (tagMatch) {
      if (el.localName !== tagMatch[1].toLowerCase()) return false;
      rest = rest.slice(tagMatch[0].length);
    }
    while (rest.length) {
      if (rest.startsWith("[data-mail-body]")) {
        if (!el.hasAttribute("data-mail-body")) return false;
        rest = rest.slice("[data-mail-body]".length);
      } else if (rest[0] === ".") {
        const m = rest.match(/^\.([^\s>+~.#\[]+)/);
        if (!m || !el.classList.contains(m[1])) return false;
        rest = rest.slice(m[0].length);
      } else if (rest[0] === "#") {
        const m = rest.match(/^#([^\s>+~.#\[]+)/);
        if (!m || el.getAttribute("id") !== m[1]) return false;
        rest = rest.slice(m[0].length);
      } else {
        return false;
      }
    }
    return true;
  }
  function matchChain(el, group, scopeRoot = null) {
    const parts = group.split(/(\s*>\s*|\s+)/).filter(Boolean);
    if (!parts.length) return false;
    let idx = parts.length - 1;
    if (!matchSimple(el, parts[idx])) return false;
    let cur = el;
    idx -= 1;
    while (idx >= 1) {
      const comb = parts[idx].trim();
      const target = parts[idx - 1];
      if (comb === ">") {
        cur = cur.parentNode;
        if (!cur || !matchSimple(cur, target)) return false;
      } else {
        let p = cur.parentNode;
        while (p && !matchSimple(p, target)) p = p === scopeRoot ? null : p.parentNode;
        if (!p) return false;
        cur = p;
      }
      idx -= 2;
    }
    return true;
  }
  function parseHtmlIntoFragment(html) {
    const frag = new MiniNode(11, "");
    const stack = [frag];
    const re = /(<style\b[^>]*>[\s\S]*?<\/style>|<\/?[a-zA-Z][\w:-]*(?:\s+(?:"[^"]*"|'[^']*'|[^>"'])*)?>)/gi;
    let pos = 0;
    let m;
    while ((m = re.exec(html))) {
      if (m.index > pos) {
        const t = new MiniNode(3);
        t.textContent = html.slice(pos, m.index);
        stack[stack.length - 1].appendChild(t);
      }
      const token = m[0];
      if (/^<style\b/i.test(token)) {
        const endOpen = token.indexOf(">");
        const el = new MiniNode(1, "style");
        const txt = new MiniNode(3);
        txt.textContent = token.slice(endOpen + 1, token.toLowerCase().lastIndexOf("</style"));
        el.textContent = txt.textContent;
        el.appendChild(txt);
        stack[stack.length - 1].appendChild(el);
      } else if (token.startsWith("</")) {
        const tag = token.slice(2, -1).trim().toLowerCase();
        // Simulate HTML5 <template> ignoring <html>/<head>/<body> tags.
        if (!/^(?:html|head|body)$/.test(tag) && stack.length > 1) stack.pop();
      } else {
        const tagMatch = token.match(/^<([a-zA-Z][\w:-]*)/);
        const tag = tagMatch[1].toLowerCase();
        // Simulate HTML5 <template> fragment parser stripping <html>/<head>/<body> tags.
        if (!/^(?:html|head|body)$/.test(tag)) {
          const el = new MiniNode(1, tag);
          el._attrs = parseAttrs(token.slice(tagMatch[0].length, token.endsWith("/>") ? -2 : -1));
          stack[stack.length - 1].appendChild(el);
          if (!token.endsWith("/>") && !/^(?:br|hr|img)$/.test(tag)) stack.push(el);
        }
      }
      pos = re.lastIndex;
    }
    if (pos < html.length) {
      const t = new MiniNode(3);
      t.textContent = html.slice(pos);
      stack[stack.length - 1].appendChild(t);
    }
    return frag;
  }
  const document = {
    createElement(tag) {
      const el = new MiniNode(1, String(tag).toLowerCase());
      if (el.localName === "template") {
        Object.defineProperty(el, "innerHTML", {
          set(val) { el.content = parseHtmlIntoFragment(String(val || "")); },
        });
        el.content = new MiniNode(11, "");
      }
      return el;
    },
    createTextNode(text) {
      const t = new MiniNode(3);
      t.textContent = String(text ?? "");
      return t;
    },
  };
  const ctx = vm.createContext({ window: {}, document, console, URL, Set, Map });
  vm.runInContext(fs.readFileSync(path.join(__dirname, "../renderer/mail-html-sanitizer.js"), "utf8"), ctx);
  return { document, sanitizer: ctx.window.morrowMailSanitizer };
}

function runMailHtmlSanitizerChecks() {
  const { document, sanitizer } = createSanitizerDomFixture();
  const bodyEmailHtml =
    '<style><!-- body { font-family: Georgia, serif; color: #223344; } html body .card { border-radius: 4px; } .card { padding: 12px; background-color: #ffffff; } tbody td { padding: 4px; } .body { opacity: 0.9; } --></style>' +
    '<body bgcolor="#f4f6f8" text="#111111" style="margin: 8px;"><div class="card"><div class="body">Hi</div><table><tbody><tr><td>Cell</td></tr></tbody></table></div></body>';
  const parked = sanitizer.parkStyles(bodyEmailHtml);
  assert.match(parked, /<div data-mail-body=""[^>]*bgcolor="#f4f6f8"[^>]*text="#111111"[^>]*data-mail-style="margin: 8px;"/);
  assert.doesNotMatch(parked, /<\/?body\b/i);

  const wrap = document.createElement("div");
  wrap.className = "body is-html";
  sanitizer.append(wrap, bodyEmailHtml, "received");
  assert.equal(wrap.querySelectorAll("style").length, 0);
  const mailBody = wrap.querySelector("[data-mail-body]");
  assert.ok(mailBody, "<body> must survive <template> parsing as <div data-mail-body>");
  assert.equal(mailBody.getAttribute("style"), null, "CSP style-src 'self' keeps inline style out of HTML attributes");
  assert.equal(mailBody.style.getPropertyValue("background-color"), "#f4f6f8");
  assert.equal(mailBody.style.getPropertyValue("font-family"), "Georgia, serif");
  assert.equal(mailBody.style.getPropertyValue("color"), "#223344");
  assert.equal(mailBody.style.getPropertyValue("margin"), "8px");
  const card = wrap.querySelector(".mmail-card");
  assert.ok(card);
  assert.equal(card.style.getPropertyValue("padding"), "12px");
  assert.equal(card.style.getPropertyValue("background-color"), "#ffffff");
  assert.equal(card.style.getPropertyValue("border-radius"), "4px");
  const innerBody = wrap.querySelector(".mmail-body");
  assert.ok(innerBody);
  assert.equal(innerBody.style.getPropertyValue("opacity"), "0.9");
  assert.equal(innerBody.style.getPropertyValue("color"), "", ".body class must not be rewritten to body tag selector");
  const td = wrap.querySelector("tbody td");
  assert.equal(td.style.getPropertyValue("padding"), "4px");

  // Fragment without <body> tag falls back to .body.is-html root only, never a plain container.
  const fragmentHtml = '<style><!-- body { color: #334455; background-color: #fafafa; } body p { font-size: 15px; } --></style><p>Fragment</p>';
  const htmlRoot = document.createElement("div");
  htmlRoot.className = "body is-html";
  sanitizer.append(htmlRoot, fragmentHtml, "received");
  assert.equal(htmlRoot.style.getPropertyValue("color"), "#334455");
  assert.equal(htmlRoot.style.getPropertyValue("background-color"), "#fafafa");
  assert.equal(htmlRoot.querySelector("p").style.getPropertyValue("font-size"), "15px");

  const plainRoot = document.createElement("div");
  sanitizer.append(plainRoot, fragmentHtml, "received");
  assert.equal(plainRoot.style.getPropertyValue("color"), "");
  assert.equal(plainRoot.style.getPropertyValue("background-color"), "");

  // Editable quote skips oversized <style> rules without discarding safe HTML or inline styles.
  const quoteRoot = document.createElement("div");
  const oversizedSheetHtml = '<style>p{font-family:"' + "x".repeat(10000) + '"}</style>'
    + '<p style="color:#193c34"><strong>Kept</strong></p>'.repeat(30)
    + '<script>evil()</script><img src="https://tracker.invalid/px">';
  const quoteMeta = sanitizer.append(quoteRoot, oversizedSheetHtml, "editable-quote", { remoteImages: true });
  assert.equal(quoteMeta.formattingLimited, true);
  assert.equal(quoteRoot.querySelectorAll("p").length, 30);
  assert.equal(quoteRoot.querySelector("p").style.getPropertyValue("color"), "#193c34");
  assert.equal(quoteRoot.querySelector("p").style.getPropertyValue("font-family"), "");
  assert.equal(quoteRoot.querySelectorAll("script").length, 0);
  assert.equal(quoteRoot.querySelectorAll("img").length, 0);

  // Strict mail-template policy still throws when maxStyleChars is exceeded.
  const templateRoot = document.createElement("div");
  assert.throws(() => sanitizer.append(templateRoot, oversizedSheetHtml, "mail-template"), /Quoted HTML style limit exceeded/);

  // R6-W1 regressions: unclosed CSS url() / unbalanced parens or quotes, control chars & URL authority confusion, rawtext parking.
  const cssTrap = document.createElement("div");
  const setCalls = [];
  const trackStyle = (el) => {
    const orig = el.style.setProperty.bind(el.style);
    el.style.setProperty = (prop, val, prio) => {
      setCalls.push([prop, val]);
      return orig(prop, val, prio);
    };
  };
  const origCreate = document.createElement.bind(document);
  document.createElement = (tag) => {
    const el = origCreate(tag);
    if (el.style) trackStyle(el);
    return el;
  };
  try {
    for (const badCss of [
      'background-image:url(https://evil.com/track',
      "background-image:url('https://evil.com/track",
      'background-image:url(data:image/svg+xml;base64,PHN2Zz4=',
      'background-image:url("https://good.example/a.png") url(https://evil.com/b',
      'background-image:url (https://evil.com/c)',
      'color:rgb(1, 2, 3',
      'width:calc(10px))',
    ]) {
      setCalls.length = 0;
      sanitizer.append(cssTrap, `<p style="${badCss.replace(/"/g, "&quot;")}">x</p>`, "received", { remoteImages: true });
      assert.deepEqual(setCalls, [], `Expected rejected CSS for ${badCss}`);
      sanitizer.append(cssTrap, `<p style="${badCss.replace(/"/g, "&quot;")}">x</p>`, "received", { remoteImages: false });
      assert.deepEqual(setCalls, [], `Expected rejected CSS (!imagesOn) for ${badCss}`);
    }
    setCalls.length = 0;
    sanitizer.append(cssTrap, '<p style="background:#ffffff url(https://good.example/a.png) no-repeat">ok</p>', "received", { remoteImages: false });
    assert.deepEqual(setCalls, [["background", "#ffffff no-repeat"]]);
  } finally {
    document.createElement = origCreate;
  }

  for (const badUrl of [
    "https://evil.com/\u0000a",
    "https://evil.com/\u007f",
    "mailto:user@example.com\u0007",
    "https://evil.com\\@good.com",
    "https:///evil.com",
    "https://.",
    "https://..",
  ]) {
    assert.equal(sanitizer.href(badUrl), "", `Expected rejected href: ${JSON.stringify(badUrl)}`);
  }
  assert.equal(sanitizer.href("https://good.example/path?q=1"), "https://good.example/path?q=1");
  assert.equal(sanitizer.href("mailto:user@example.com"), "mailto:user@example.com");

  const urlRoot = document.createElement("div");
  sanitizer.append(
    urlRoot,
    '<img src="https://evil.com\\@good.com" alt="x"><img src="https:///evil.com" alt="y">' +
      '<table background="https://evil.com\\@good.com"><tr><td>T</td></tr></table>' +
      '<div style="background-image:url(https:///evil.com)">D</div>',
    "received",
    { remoteImages: true },
  );
  assert.equal(urlRoot.querySelectorAll("img").length, 0);
  assert.equal(urlRoot.querySelector("table").getAttribute("background"), null);
  assert.equal(urlRoot.querySelector("div").style.getPropertyValue("background-image"), "");

  // R18-W3: Spaces in valid remote image URLs are percent-encoded (not deleted),
  // remote opt-out classifies them as blockedRemoteImages (not unsupportedImages),
  // send-preview keeps remote images blocked, and control chars / unsafe schemes remain rejected.
  const spaceOnRoot = document.createElement("div");
  const spaceOnMeta = sanitizer.append(
    spaceOnRoot,
    '<img src="https://fixture.invalid/Quarter 4.png" alt="Q4" width="120" height="80">' +
      '<img src="https://fixture.invalid/Quarter%204.png" alt="Q4 Encoded">',
    "received",
    { remoteImages: true },
  );
  const spaceOnImgs = spaceOnRoot.querySelectorAll("img");
  assert.equal(spaceOnImgs.length, 2);
  assert.equal(spaceOnImgs[0].src, "https://fixture.invalid/Quarter%204.png");
  assert.equal(spaceOnImgs[1].src, "https://fixture.invalid/Quarter%204.png");
  assert.equal(spaceOnMeta.blockedRemoteImages, 0);
  assert.equal(spaceOnMeta.unsupportedImages, 0);

  const spaceOffRoot = document.createElement("div");
  const spaceOffMeta = sanitizer.append(
    spaceOffRoot,
    '<img src="https://fixture.invalid/Quarter 4.png" alt="Q4" width="120" height="80">' +
      '<img src="https://fixture.invalid/Quarter%204.png" alt="Q4 Encoded">',
    "received",
    { remoteImages: false },
  );
  assert.equal(spaceOffRoot.querySelectorAll("img").length, 0);
  assert.equal(spaceOffMeta.blockedRemoteImages, 2);
  assert.equal(spaceOffMeta.unsupportedImages, 0);
  assert.equal(spaceOffMeta.removedImages, 2);
  assert.equal(spaceOffRoot.querySelectorAll(".mail-image-hold").length, 1);

  const sendPreviewRoot = document.createElement("div");
  const sendPreviewMeta = sanitizer.append(
    sendPreviewRoot,
    '<img src="https://fixture.invalid/Quarter 4.png" alt="Q4">' +
      '<img src="https://fixture.invalid/Quarter%204.png" alt="Q4 Encoded">',
    "send-preview",
    { remoteImages: true },
  );
  assert.equal(sendPreviewRoot.querySelectorAll("img").length, 0);
  assert.equal(sendPreviewMeta.blockedRemoteImages, 2);
  assert.equal(sendPreviewMeta.unsupportedImages, 0);

  for (const unsafeSrc of [
    "javascript:alert(1)",
    "vbscript:msgbox(1)",
    "data:image/svg+xml;base64,PHN2Zz4=",
    "data:text/html;base64,PHNjcmlwdD4=",
    "https://fixture.invalid/Quarter\n4.png",
    "https://fixture.invalid/Quarter\r\n4.png",
    "https://fixture.invalid/Quarter\t4.png",
    "https://fixture.invalid/Quarter\u00004.png",
    "https://fixture.invalid/Quarter\u007f4.png",
    "https://fixture.invalid/Quarter\u00a04.png",
    "https://fixture .invalid/Quarter 4.png",
    "\nhttps://fixture.invalid/Quarter 4.png",
  ]) {
    const unsafeRoot = document.createElement("div");
    const unsafeMeta = sanitizer.append(
      unsafeRoot,
      `<img src="${unsafeSrc}" alt="Bad">`,
      "received",
      { remoteImages: true },
    );
    assert.equal(unsafeRoot.querySelectorAll("img").length, 0, `Expected rejected img src: ${JSON.stringify(unsafeSrc)}`);
    assert.equal(unsafeMeta.blockedRemoteImages, 0, `Unsafe src must not count as blockedRemoteImages: ${JSON.stringify(unsafeSrc)}`);
    assert.equal(unsafeMeta.unsupportedImages, 1, `Unsafe src must count as unsupportedImages: ${JSON.stringify(unsafeSrc)}`);
  }

  // ReDoS regression: linear ASCII space trim + length cap must reject 60k-space src/href in milliseconds
  const hugeSpaceUrl = "https://fixture.invalid/" + " ".repeat(60000) + "x.png";
  const redosStart = performance.now();
  assert.equal(sanitizer.href(hugeSpaceUrl), "");
  assert.equal(sanitizer.href(" ".repeat(60000) + "x"), "");
  const redosRoot = document.createElement("div");
  const redosMeta = sanitizer.append(
    redosRoot,
    `<img src="${hugeSpaceUrl}" alt="Huge"><a href="${hugeSpaceUrl}">Link</a>`,
    "received",
    { remoteImages: true },
  );
  const redosElapsedMs = performance.now() - redosStart;
  assert.ok(redosElapsedMs < 500, `Expected linear-time rejection for 60k-space URL, took ${redosElapsedMs.toFixed(1)}ms`);
  assert.equal(redosRoot.querySelectorAll("img").length, 0);
  assert.equal(redosRoot.querySelectorAll("a").length, 0);
  assert.equal(redosMeta.blockedRemoteImages, 0);
  assert.equal(redosMeta.unsupportedImages, 1);

  assert.match(
    sanitizer.parkStyles('<style foo>a{}</style bar="1"><p style="color:red">hi</p>'),
    /<p data-mail-style="color:red">hi<\/p>/,
  );
  for (const rawTag of ["iframe", "xmp", "noembed", "noframes"]) {
    assert.match(
      sanitizer.parkStyles(`<${rawTag}><span title="unclosed</${rawTag} data-x="1"><p style="color:red">hi</p>`),
      /<p data-mail-style="color:red">hi<\/p>/,
    );
  }

  // PERF-W3: Two-part descendant matching uses indexed candidates without full querySelectorAll scans,
  // preserves nested/duplicate/cascade semantics, retains normal commercial emails, and caps giant received styles.
  const twoPartRoot = document.createElement("div");
  twoPartRoot.className = "body is-html";
  let qsaCalls = 0;
  const origQsa = twoPartRoot.querySelectorAll.bind(twoPartRoot);
  twoPartRoot.querySelectorAll = (sel) => {
    qsaCalls += 1;
    return origQsa(sel);
  };
  const twoPartHtml =
    "<style>" +
      ".row td { color: #112233; padding: 4px; }" +
      ".tbl .lbl { font-weight: 700; }" +
      ".box .box { border-color: #445566; }" +
      "tr.row td.cell { background-color: #fafafa; }" +
      ".row .rare { letter-spacing: 1px; }" +
      ".row td, .row th { font-size: 13px; }" +
      ".row td { color: #aa1122 !important; }" +
      ".row > td { text-transform: uppercase; }" +
    "</style>" +
    '<div class="box"><div class="box" id="inner-box">Inner</div></div>' +
    '<table class="tbl"><tbody>' +
      '<tr class="row row"><th>H</th><td class="cell" style="color:#000000;padding:8px;"><span class="lbl rare">V</span></td></tr>' +
      '<tr><td class="cell">Outside</td></tr>' +
    "</tbody></table>";
  const twoPartMeta = sanitizer.append(twoPartRoot, twoPartHtml, "received");
  assert.equal(twoPartMeta.formattingLimited, false);
  assert.equal(qsaCalls, 0, "two-part descendant rules must resolve via DOM index without querySelectorAll");
  const styledTd = origQsa(".mmail-row td")[0];
  const plainTd = origQsa("td")[1];
  const styledTh = origQsa(".mmail-row th")[0];
  const styledLbl = origQsa(".mmail-lbl")[0];
  const boxes = origQsa(".mmail-box");
  assert.equal(styledTd.style.getPropertyValue("color"), "#aa1122", "!important sheet overrides normal inline");
  assert.equal(styledTd.style.getPropertyValue("padding"), "8px", "normal inline overrides normal sheet");
  assert.equal(styledTd.style.getPropertyValue("background-color"), "#fafafa", "compound two-part tr.row td.cell applied");
  assert.equal(styledTd.style.getPropertyValue("text-transform"), "", "rejected > selector remains blocked by allowlist");
  assert.equal(styledTd.style.getPropertyValue("font-size"), "13px", "comma two-part group applied to td");
  assert.equal(styledTh.style.getPropertyValue("font-size"), "13px", "comma two-part group applied to th");
  assert.equal(plainTd.style.getPropertyValue("color"), "", "td outside .row must not match .row td");
  assert.equal(plainTd.style.getPropertyValue("background-color"), "", "td.cell outside tr.row must not match tr.row td.cell");
  assert.equal(styledLbl.style.getPropertyValue("font-weight"), "700", ".tbl .lbl descendant applied");
  assert.equal(styledLbl.style.getPropertyValue("letter-spacing"), "1px", "small-target reverse walk applied");
  assert.equal(boxes[0].style.getPropertyValue("border-color"), "", ".box .box must not match outer .box");
  assert.equal(boxes[1].style.getPropertyValue("border-color"), "#445566", ".box .box matches nested inner .box");

  // Received policy: normal commercial mail stays unlimited; >600 rules or oversized sheets set formattingLimited.
  const rules600 = Array.from({ length: 600 }, (_, i) => `.k${i} { color: #123456; }`).join("");
  const exact600Root = document.createElement("div");
  const exact600Meta = sanitizer.append(exact600Root, `<style>${rules600}</style><p class="k599">ok</p>`, "received");
  assert.equal(exact600Meta.formattingLimited, false);
  assert.equal(exact600Root.querySelector("p").style.getPropertyValue("color"), "#123456");

  const over600Root = document.createElement("div");
  const over600Meta = sanitizer.append(
    over600Root,
    `<style>${rules600}.k600 { color: #654321; }</style><p class="k599">a</p><p class="k600">b</p>`,
    "received",
  );
  assert.equal(over600Meta.formattingLimited, true);
  assert.equal(over600Root.querySelector(".mmail-k599").style.getPropertyValue("color"), "#123456");
  assert.equal(over600Root.querySelector(".mmail-k600").style.getPropertyValue("color"), "");

  const hugeRecvRoot = document.createElement("div");
  const hugeRecvRules = Array.from({ length: 300 }, (_, i) =>
    i % 2 === 0
      ? ".row td { color: #223344; padding: 4px 8px; font-size: 13px; }"
      : ".tbl .cell { background-color: #fafafa; border-bottom: 1px solid #eeeeee; }",
  ).join("");
  const hugeRecvRows = '<tr class="row"><td class="cell">A</td><td class="cell">B</td><td class="cell">C</td></tr>'.repeat(600);
  const hugeRecvMeta = sanitizer.append(
    hugeRecvRoot,
    `<style>${hugeRecvRules}</style><table class="tbl"><tbody>${hugeRecvRows}</tbody></table><script>evil()</script><a href="javascript:alert(1)">bad</a>`,
    "received",
  );
  assert.equal(hugeRecvMeta.formattingLimited, true);
  assert.equal(hugeRecvRoot.querySelectorAll("tr").length, 600);
  assert.equal(hugeRecvRoot.querySelector("td").style.getPropertyValue("color"), "#223344");
  assert.equal(hugeRecvRoot.querySelectorAll("script").length, 0);
  assert.equal(hugeRecvRoot.querySelectorAll("a").length, 0);
}

async function run() {
  runMailHtmlSanitizerChecks();
  const ui = renderer();
  ui.run(`
    state.accounts = [{id:'alpha',email:'me@alpha.test'}, {id:'beta',email:'me@beta.test'}];
    state.accountId = 'alpha';
    state.email = {id:'one',accountId:'alpha',subject:'Alpha',from:'Ada <ada@example.test>'};
    globalThis.opened = null;
    globalThis.calls = [];
    call = async (channel, payload) => {
      calls.push({channel, payload});
      return {email:{id:payload.emailId,accountId:'beta',subject:'Beta',from:'Ben <ben@example.test>',textBody:'Beta source',messageId:'<beta@test>',threadId:'beta-thread'}};
    };
    openCompose = async seed => { opened = seed; };
  `);
  await ui.run(`reviewDraft({messageId:'two',accountId:'beta',body:'Beta reply'})`);
  assert.equal(ui.run('opened.accountId'), 'beta');
  assert.equal(ui.run('opened.to'), 'Ben <ben@example.test>');
  assert.equal(ui.run('opened.subject'), 'Re: Beta');
  assert.match(ui.run('opened.quote'), /Beta source/);
  assert.equal(ui.run('opened.quoteEmail.id'), 'two');
  assert.equal(ui.run('opened.body'), 'Beta reply');
  await assert.rejects(ui.run(`reviewDraft({body:'Missing source'})`), /no source message/);
  await assert.rejects(ui.run(`reviewDraft({messageId:'two',accountId:'alpha',body:'Wrong account'})`), /source message or account/);
  ui.run(`call = async () => ({email:null})`);
  await assert.rejects(ui.run(`reviewDraft({messageId:'gone',body:'Gone'})`), /source message or account/);
  assert.ok(ui.run(`calls.every(item => item.channel === 'mail:openEmail')`));
  const bulk = renderer();
  bulk.run(`
    globalThis.hits = [];
    call = async (channel, params) => {
      hits.push(params.emailId);
      if (params.emailId === 'two') throw new Error('Second operation failed');
      return {outcomes:[{id:params.emailId,status:'completed',opId:'verified-op'}]};
    };
  `);
  const outcome = await bulk.run(`runBulk(['one','two','three'].map(emailId => ({channel:'mail:archive',params:{emailId}})))`);
  assert.deepEqual(Array.from(outcome.outcomes,row=>row.status), ['completed','unknown','not_attempted']);
  assert.deepEqual(Array.from(outcome.opIds), ['verified-op']);
  assert.equal(bulk.run('hits.length'), 2);
  bulk.context.outcome = outcome;
  assert.match(bulk.run(`receiptText('Archive',outcome)`), /1 completed.*1 unknown.*1 not attempted.*Second operation failed/);
  assert.equal(bulk.run(`receiptRows({opIds:['legacy']}, {params:{items:[{emailId:'one'},{emailId:'two'}]}}).filter(row=>row.status==='completed').length`), 0);
  assert.match(bulk.run(`botListenerStatus({enabled:true,listen:{listening:false,error:'port_in_use'}})`), /Could not start.*not listening/);
  assert.doesNotMatch(bulk.run(`botListenerStatus({enabled:true,listen:{listening:false,error:'port_in_use'}})`), /enabled|Listening on/);
  assert.equal(bulk.run(`botPermissionNames(['accounts.read','mail.headers.read','draft.proposals.create'])`), 'account details, cached mail headers, draft proposals');
  const sendCopy = bulk.run(`botSendConfirmCopy(['me@alpha.test','me@beta.test'])`);
  assert.match(sendCopy.body, /me@alpha\.test, me@beta\.test/);
  assert.match(sendCopy.body, /does not wait for you to press Send/);
  assert.equal(sendCopy.confirm, 'Allow sending');
  assert.match(bulk.run(`botSendConfirmCopy([])`).body, /the mailboxes you select/);
  console.log('ux-workflows-ok');
}
module.exports = { run, renderer, loadComposeBodyModules };
if (require.main === module) run().catch(error => { console.error(error); process.exitCode = 1; });
