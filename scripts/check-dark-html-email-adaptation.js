"use strict";

// Regression + Real Chromium CDP verification for V25-W2-B (#7):
// Dark-mode auto-adaptation of unstyled HTML emails + 1-click Light/Dark email reader toggle.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const {
  resolveChromiumExecutable,
  launchCdpBrowser,
  waitForDevToolsUrl,
} = require("./lib/test-chromium");

const root = path.resolve(__dirname, "..");
const OVERALL_TIMEOUT_MS = 60000;
const TINY_PNG_DATA_URI =
  "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO7+8b8AAAAASUVORK5CYII=";

function contentTypeFor(filePath) {
  const ext = path.extname(filePath).toLowerCase();
  switch (ext) {
    case ".html": return "text/html; charset=utf-8";
    case ".js": return "text/javascript; charset=utf-8";
    case ".css": return "text/css; charset=utf-8";
    case ".json": return "application/json; charset=utf-8";
    case ".svg": return "image/svg+xml";
    case ".png": return "image/png";
    case ".gif": return "image/gif";
    default: return "application/octet-stream";
  }
}

function parseRgbString(str) {
  const m = String(str || "").match(/rgba?\(\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)(?:\s*,\s*([0-9.]+))?\s*\)/i);
  if (!m) return null;
  return [Number(m[1]), Number(m[2]), Number(m[3]), m[4] == null ? 1 : Number(m[4])];
}

function relLum(rgb) {
  const lin = c => {
    const s = c / 255;
    return s <= 0.04045 ? s / 12.92 : Math.pow((s + 0.055) / 1.055, 2.4);
  };
  return 0.2126 * lin(rgb[0]) + 0.7152 * lin(rgb[1]) + 0.0722 * lin(rgb[2]);
}

function contrastRatio(fg, bg) {
  const l1 = relLum(fg);
  const l2 = relLum(bg);
  return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
}

function runSanitizerUnitChecks() {
  const dom = new JSDOM("<!doctype html><html><body></body></html>", {
    url: "https://fixture.invalid/",
    runScripts: "outside-only",
  });
  try {
    const { window } = dom;
    const { document } = window;
    const ctx = dom.getInternalVMContext();
    vm.runInContext(fs.readFileSync(path.join(root, "renderer", "mail-html-sanitizer.js"), "utf8"), ctx);
    const s = window.morrowMailSanitizer;

    const classify = (html, opts = { remoteImages: false }) => {
      const host = document.createElement("div");
      host.className = "body is-html";
      const report = s.append(host, html, "received", opts);
      return { host, report, surface: host.dataset.mailSurface };
    };

    // 1. Plain business HTML emails -> "plain-html"
    const plainCases = [
      '<p>Hi team,</p><p style="color:#222222">Please review the Q4 draft.</p><ul><li>Item A</li></ul><blockquote>Quoted reply</blockquote>',
      '<body bgcolor="#ffffff" text="#000000"><div style="background-color: #ffffff; color: #111"><p>Hello <a href="https://example.com">link</a></p></div></body>',
      '<div style="background: transparent"><p style="color: rgb(51, 51, 51)">Note with <span style="background-color: #fef08a; color: #111">highlight</span></p><img src="' + TINY_PNG_DATA_URI + '" width="140" height="40" alt="Sig"><img src="https://track.invalid/px.gif" width="1" height="1" alt=""></div>',
      '<table><tr><th>Metric</th><th>Value</th></tr><tr><td>RAM</td><td>108 MiB</td></tr></table>',
    ];
    for (let i = 0; i < plainCases.length; i += 1) {
      const res = classify(plainCases[i], { remoteImages: false });
      assert.equal(res.surface, "plain-html", `plain case #${i} must classify as plain-html`);
      assert.equal(res.report.mailSurface, "plain-html");
    }

    // 2. Styled newsletters & hero banners -> "styled" (deterministic whether remoteImages is false or true)
    const styledCases = [
      '<body bgcolor="#f4f5f7"><table width="600" bgcolor="#ffffff"><tr><td bgcolor="#193c34" style="color:#fff">Header</td></tr></table></body>',
      '<style>.wrap { background-color: #eef2f7; }</style><div class="wrap"><p>Styled via sheet</p></div>',
      '<section style="background-color: #0f172a; color: #fff"><p>Section banner</p></section>',
      '<div style="background-image: linear-gradient(90deg, #193c34, #2c4a42); color: #fff">Gradient hero</div>',
      '<div style="background-image: url(https://cdn.invalid/hero-bg.png)"><p>Remote CSS bg</p></div>',
      '<table width="600" background="https://cdn.invalid/table-bg.png"><tr><td>Cell 1</td><td>Cell 2</td></tr></table>',
      '<table width="600"><tr><td><img src="https://cdn.invalid/hero.jpg" width="600" height="240" alt="Launch Hero"></td></tr></table>',
      '<div><img src="' + TINY_PNG_DATA_URI + '" width="560" height="180" alt="Inline Hero"></div>',
    ];
    for (let i = 0; i < styledCases.length; i += 1) {
      const offRes = classify(styledCases[i], { remoteImages: false });
      const onRes = classify(styledCases[i], { remoteImages: true });
      assert.equal(offRes.surface, "styled", `styled case #${i} (remoteImages=false) must classify as styled`);
      assert.equal(onRes.surface, "styled", `styled case #${i} (remoteImages=true) must classify as styled`);
    }

    // 3. Security invariants untouched (XSS, blocked remote images, rel=noopener, style rule cap)
    const sec = classify(
      '<p><a href="https://example.com/doc">Safe</a><a href="javascript:alert(1)">Bad</a></p>' +
        '<script>window.__evil = 1;</script>' +
        '<img src="https://tracker.invalid/banner.png" width="120" height="40" onerror="window.__evil=2" alt="Tracked">',
      { remoteImages: false },
    );
    assert.equal(sec.surface, "plain-html");
    assert.equal(sec.host.querySelectorAll("script").length, 0);
    assert.equal(sec.host.querySelectorAll("img").length, 0);
    assert.equal(sec.report.blockedRemoteImages, 1);
    const links = sec.host.querySelectorAll("a");
    assert.equal(links.length, 1);
    assert.equal(links[0].getAttribute("target"), "_blank");
    assert.equal(links[0].getAttribute("rel"), "noopener noreferrer");

    return { plainCases: plainCases.length, styledCases: styledCases.length };
  } finally {
    dom.window.close();
  }
}

function startStaticServer() {
  return new Promise((resolve, reject) => {
    const server = http.createServer((req, res) => {
      const cleanUrl = new URL(req.url || "/", "http://127.0.0.1").pathname;
      if (cleanUrl === "/favicon.ico") return res.writeHead(204).end();
      if (cleanUrl === "/renderer/features-catalog.js" && !fs.existsSync(path.join(root, "renderer", "features-catalog.js"))) {
        res.writeHead(200, { "Content-Type": "text/javascript; charset=utf-8" });
        res.end("");
        return;
      }
      const rel = cleanUrl === "/" ? "renderer/index.html" : cleanUrl.replace(/^\/+/, "");
      const target = path.resolve(root, rel);
      if (!target.startsWith(root + path.sep) && target !== root) {
        return res.writeHead(403).end("Forbidden");
      }
      fs.readFile(target, (err, body) => {
        if (err) return res.writeHead(404).end("Not found");
        let out = body;
        if (target === path.join(root, "renderer", "app.js")) {
          out = Buffer.from(body.toString("utf8").replace(/boot\(\)\.catch\([^\n]+\);\s*$/, ""), "utf8");
        }
        res.writeHead(200, {
          "Content-Type": contentTypeFor(target),
          "X-Content-Type-Options": "nosniff",
        });
        res.end(out);
      });
    });
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({ server, baseUrl: `http://127.0.0.1:${addr.port}` });
    });
  });
}

async function connectCdp(chromePath) {
  const session = launchCdpBrowser({
    executablePath: chromePath,
    args: [
      "--headless=new",
      "--disable-gpu",
      "--no-sandbox",
      "--disable-dev-shm-usage",
      "--no-first-run",
      "--no-default-browser-check",
      "--no-proxy-server",
      "--use-mock-keychain",
      "--password-store=basic",
      "--window-size=1280,840",
      "--remote-debugging-port=0",
      "about:blank",
    ],
    profilePrefix: "morrow-cdp-dark-html-",
    spawnOptions: { stdio: ["ignore", "pipe", "pipe"] },
  });
  let ws = null;
  try {
    const wsUrl = await waitForDevToolsUrl({ child: session.chrome, userDataDir: session.userDataDir, timeoutMs: 15000 });
    const httpBase = wsUrl.replace(/^ws:/, "http:").replace(/\/devtools\/browser\/.*$/, "");
    const listRes = await fetch(`${httpBase}/json/list`);
    const list = await listRes.json();
    let target = Array.isArray(list) ? list.find(x => x && x.type === "page" && x.webSocketDebuggerUrl) : null;
    if (!target) {
      const targetRes = await fetch(`${httpBase}/json/new?about:blank`, { method: "PUT" });
      target = await targetRes.json();
    }
    ws = new WebSocket(target.webSocketDebuggerUrl);
    await new Promise((resolve, reject) => {
      ws.addEventListener("open", resolve, { once: true });
      ws.addEventListener("error", reject, { once: true });
    });

    let nextId = 0;
    const pending = new Map();
    const listeners = new Map();
    ws.addEventListener("message", event => {
      const msg = JSON.parse(String(event.data));
      if (msg.id && pending.has(msg.id)) {
        const { resolve, reject } = pending.get(msg.id);
        pending.delete(msg.id);
        if (msg.error) reject(new Error(msg.error.message || JSON.stringify(msg.error)));
        else resolve(msg.result);
      } else if (msg.method && listeners.has(msg.method)) {
        for (const fn of listeners.get(msg.method)) fn(msg.params);
      }
    });

    const send = (method, params = {}) => new Promise((resolve, reject) => {
      const id = ++nextId;
      pending.set(id, { resolve, reject });
      ws.send(JSON.stringify({ id, method, params }));
    });
    const on = (method, fn) => {
      if (!listeners.has(method)) listeners.set(method, []);
      listeners.get(method).push(fn);
    };
    const evaluate = async expression => {
      const res = await send("Runtime.evaluate", {
        expression,
        awaitPromise: true,
        returnByValue: true,
      });
      if (res.exceptionDetails) {
        const detail = res.exceptionDetails.exception?.description || res.exceptionDetails.text || "Evaluation failed";
        throw new Error(detail);
      }
      return res.result ? res.result.value : undefined;
    };
    const close = async () => {
      try { ws.close(); } catch {}
      await session.close();
    };
    return { send, on, evaluate, close };
  } catch (err) {
    try { ws?.close(); } catch {}
    await session.close();
    throw err;
  }
}

async function runRealChromiumChecks() {
  const chromePath = resolveChromiumExecutable({ required: true });
  assert.ok(chromePath, "Real Chromium/Chrome binary required for CDP verification");
  const { server, baseUrl } = await startStaticServer();
  const cdp = await connectCdp(chromePath);
  const pageErrors = [];
  const consoleErrors = [];
  const externalRequests = [];
  try {
    await cdp.send("Page.enable");
    await cdp.send("Runtime.enable");
    await cdp.send("Network.enable");
    await cdp.send("Log.enable");
    await cdp.send("Emulation.setDeviceMetricsOverride", {
      width: 1280,
      height: 840,
      deviceScaleFactor: 1,
      mobile: false,
    });
    cdp.on("Runtime.exceptionThrown", params => {
      pageErrors.push(params.exceptionDetails?.exception?.description || params.exceptionDetails?.text || "exception");
    });
    cdp.on("Log.entryAdded", params => {
      if (params.entry?.level === "error") consoleErrors.push(`log.error: ${params.entry.text}`);
    });
    cdp.on("Runtime.consoleAPICalled", params => {
      if (params.type === "error") {
        consoleErrors.push((params.args || []).map(a => a.value ?? a.description ?? "").join(" "));
      }
    });
    cdp.on("Network.requestWillBeSent", params => {
      const url = params.request?.url || "";
      if (url && !url.startsWith(baseUrl) && !url.startsWith("data:") && !url.startsWith("about:")) {
        externalRequests.push(url);
      }
    });

    await cdp.send("Page.addScriptToEvaluateOnNewDocument", {
      source: `
        window.morrow = {
          on() { return () => {}; },
          invoke: async () => null,
        };
      `,
    });

    await cdp.send("Page.navigate", { url: `${baseUrl}/renderer/index.html` });
    const deadline = Date.now() + 15000;
    let ready = false;
    while (Date.now() < deadline) {
      ready = await cdp.evaluate(`document.readyState === "complete" && typeof renderReader === "function" && Boolean(window.morrowMailSanitizer) && Boolean(window.morrowReaderPresentation)`);
      if (ready) break;
      await new Promise(r => setTimeout(r, 50));
    }
    assert.equal(ready, true, `Renderer did not become ready (pageErrors=${JSON.stringify(pageErrors)}, consoleErrors=${JSON.stringify(consoleErrors)})`);

    // Seed synthetic reader state and helper in real page
    await cdp.evaluate(`(() => {
      document.documentElement.dataset.theme = "dark";
      document.documentElement.dataset.view = "mail";
      state.view = "mail";
      state.accounts = [{ id: "acc-1", email: "alex@fixture.invalid", name: "Alex", platform: "imap", folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } }];
      state.accountId = "acc-1";
      state.folderId = "INBOX";
      state.prefs.images = false;
      window.__renderTestEmail = (email) => {
        state.email = email;
        renderReader(false);
      };
      return true;
    })()`);

    const plainHtml = [
      '<div style="background-color: #ffffff; color: #222222">',
      '  <p id="p-black" style="color: #000000">Executive summary paragraph with selectable text for toggle check.</p>',
      '  <p id="p-charcoal" style="color: #333333">Secondary details in dark charcoal.</p>',
      '  <p id="p-muted" style="color: #666666">Muted footnote text.</p>',
      '  <p><font id="f-legacy" color="#111111">Legacy font element text.</font></p>',
      '  <p><a id="a-plain" href="https://example.invalid/report">Plain link</a> and <a id="a-inline" href="https://example.invalid/spec" style="color: #1a56c4">Styled blue link</a></p>',
      '  <p><span id="s-danger" style="color: #991b1b">Critical deadline</span> and <span id="s-ok" style="color: #166534">Approved status</span></p>',
      '  <p><span id="s-hl" style="background-color: #fef08a; color: #111111">Yellow highlighted callout</span></p>',
      '  <p><span id="s-hl-plain" style="background-color: #fef08a">Yellow highlight without inline color</span> <code id="c-pill" style="background-color: #e5e7eb">git status</code> <span id="s-tint" style="background-color: rgba(254, 240, 138, 0.15)">Subtle tint</span></p>',
      '  <p><img id="img-inline" src="' + TINY_PNG_DATA_URI + '" width="48" height="24" alt="Logo"></p>',
      '  <p><img src="https://blocked.invalid/tracker.png" width="120" height="40" alt="Blocked Sig"></p>',
      '</div>',
    ].join("\n");

    const styledHtml = [
      '<table width="600" bgcolor="#f4f5f7" cellpadding="0" cellspacing="0">',
      '  <tr><td id="nl-hdr" bgcolor="#193c34" style="color: #ffffff; padding: 16px">Morrow Weekly Dispatch</td></tr>',
      '  <tr><td id="nl-card" bgcolor="#ffffff" style="color: #222222; padding: 16px"><p id="nl-copy" style="color: #222222">Newsletter article copy.</p><div id="nl-callout" style="background-color: #dbeafe; padding: 8px">Blue callout without inline color <a id="nl-callout-link" href="https://example.invalid/callout">Callout link</a><div id="nl-nested-elev" style="background-color: #e5e7eb; padding: 6px">Nested elevated card</div></div><img id="nl-img" src="' + TINY_PNG_DATA_URI + '" width="80" height="40" alt="Badge"><img src="https://blocked.invalid/hero.jpg" width="600" height="240" alt="Hero"></td></tr>',
      '</table>',
    ].join("\n");

    // --- Test A: Dark Mode + Plain Business HTML Email ---
    const plainDark = await cdp.evaluate(`(() => {
      window.__renderTestEmail({
        id: "m-plain-1",
        accountId: "acc-1",
        folderId: "INBOX",
        subject: "Q4 Architecture Review",
        from: "Jordan <jordan@fixture.invalid>",
        to: ["alex@fixture.invalid"],
        date: "2027-01-02T10:00:00Z",
        htmlBody: ${JSON.stringify(plainHtml)},
        textBody: "Executive summary paragraph.",
        bodyComplete: true,
        bodyEpoch: 1,
      });
      const body = document.querySelector("#reader .body.is-html");
      const btn = document.querySelector("#reader .reader-paper-theme");
      const viewTrigger = document.querySelector("#compact-reader-view-open");
      const cs = el => el ? getComputedStyle(el) : null;
      return {
        surface: body?.dataset.mailSurface,
        override: body?.dataset.mailPaperOverride ?? null,
        bodyBg: cs(body)?.backgroundColor,
        bodyColor: cs(body)?.color,
        bodyColorScheme: cs(body)?.colorScheme,
        pBlackColor: cs(document.getElementById("mmail-p-black"))?.color,
        pBlackOrig: document.getElementById("mmail-p-black")?.dataset.morrowOrigColor ?? null,
        pCharcoalColor: cs(document.getElementById("mmail-p-charcoal"))?.color,
        pMutedColor: cs(document.getElementById("mmail-p-muted"))?.color,
        fLegacyColor: cs(document.getElementById("mmail-f-legacy"))?.color,
        aPlainColor: cs(document.getElementById("mmail-a-plain"))?.color,
        aInlineColor: cs(document.getElementById("mmail-a-inline"))?.color,
        sDangerColor: cs(document.getElementById("mmail-s-danger"))?.color,
        sOkColor: cs(document.getElementById("mmail-s-ok"))?.color,
        sHlBg: cs(document.getElementById("mmail-s-hl"))?.backgroundColor,
        sHlColor: cs(document.getElementById("mmail-s-hl"))?.color,
        sHlPlainBg: cs(document.getElementById("mmail-s-hl-plain"))?.backgroundColor,
        sHlPlainColor: cs(document.getElementById("mmail-s-hl-plain"))?.color,
        sHlPlainOrig: document.getElementById("mmail-s-hl-plain")?.dataset.morrowOrigColor ?? null,
        cPillBg: cs(document.getElementById("mmail-c-pill"))?.backgroundColor,
        cPillColor: cs(document.getElementById("mmail-c-pill"))?.color,
        cPillOrig: document.getElementById("mmail-c-pill")?.dataset.morrowOrigColor ?? null,
        sTintColor: cs(document.getElementById("mmail-s-tint"))?.color,
        sTintOrig: document.getElementById("mmail-s-tint")?.dataset.morrowOrigColor ?? null,
        imgFilter: cs(document.getElementById("mmail-img-inline"))?.filter,
        imgCount: body?.querySelectorAll("img").length,
        hasRemoteGate: Boolean(document.querySelector("#reader .remote-gate")),
        btnHidden: btn?.hidden,
        btnPressed: btn?.getAttribute("aria-pressed"),
        btnText: btn?.textContent.trim(),
        viewText: viewTrigger?.textContent.trim() ?? null,
        viewActiveCount: viewTrigger?.getAttribute("data-active-count") ?? null,
      };
    })()`);

    assert.equal(plainDark.surface, "plain-html", "plain business email tagged plain-html");
    assert.equal(plainDark.override, null, "no paper override initially");
    const darkBgRgb = parseRgbString(plainDark.bodyBg);
    assert.ok(darkBgRgb && relLum(darkBgRgb) < 0.05, `plain-html body must render dark surface, got ${plainDark.bodyBg}`);
    assert.equal(plainDark.bodyColorScheme, "dark");
    assert.equal(plainDark.btnHidden, false);
    assert.equal(plainDark.btnPressed, "false");
    assert.equal(plainDark.btnText, "Light email");
    assert.equal(plainDark.viewActiveCount, null, "default auto-dark must not show active override badge on View");
    assert.equal(plainDark.imgFilter, "none", "img must never use filter: invert()");
    assert.equal(plainDark.imgCount, 1, "only inline data-URI img renders; remote img stays blocked");
    assert.equal(plainDark.hasRemoteGate, true, "remote-gate banner remains intact");
    assert.ok(plainDark.pBlackOrig !== null, "reversible data-morrow-orig-color recorded");

    for (const [name, colorStr] of [
      ["#000 paragraph", plainDark.pBlackColor],
      ["#333 paragraph", plainDark.pCharcoalColor],
      ["#666 muted", plainDark.pMutedColor],
      ["legacy <font>", plainDark.fLegacyColor],
      ["plain <a>", plainDark.aPlainColor],
      ["styled blue <a>", plainDark.aInlineColor],
      ["danger accent", plainDark.sDangerColor],
      ["ok accent", plainDark.sOkColor],
    ]) {
      const rgb = parseRgbString(colorStr);
      assert.ok(rgb, `${name} color must parse: ${colorStr}`);
      const cr = contrastRatio(rgb, darkBgRgb);
      assert.ok(cr >= 7.0, `${name} contrast on dark surface must be >= 7:1, got ${cr.toFixed(2)}:1 (${colorStr} on ${plainDark.bodyBg})`);
    }
    // Preserve semantic hue distinction (red > blue for danger; green > red for ok; blue > red for blue link)
    const dangerRgb = parseRgbString(plainDark.sDangerColor);
    const okRgb = parseRgbString(plainDark.sOkColor);
    const blueLinkRgb = parseRgbString(plainDark.aInlineColor);
    assert.ok(dangerRgb[0] > dangerRgb[2], `danger accent preserves red hue: ${plainDark.sDangerColor}`);
    assert.ok(okRgb[1] > okRgb[0], `ok accent preserves green hue: ${plainDark.sOkColor}`);
    assert.ok(blueLinkRgb[2] > blueLinkRgb[0], `blue link preserves blue hue: ${plainDark.aInlineColor}`);

    // Preserved yellow highlight keeps dark readable text (with or without inline color)
    const hlBgRgb = parseRgbString(plainDark.sHlBg);
    const hlFgRgb = parseRgbString(plainDark.sHlColor);
    assert.ok(contrastRatio(hlFgRgb, hlBgRgb) >= 7.0, "yellow highlight keeps dark text contrast >= 7:1");

    const hlPlainBgRgb = parseRgbString(plainDark.sHlPlainBg);
    const hlPlainFgRgb = parseRgbString(plainDark.sHlPlainColor);
    assert.ok(
      contrastRatio(hlPlainFgRgb, hlPlainBgRgb) >= 7.0,
      `no-inline-color yellow highlight contrast must be >= 7:1, got ${contrastRatio(hlPlainFgRgb, hlPlainBgRgb).toFixed(2)}:1 (${plainDark.sHlPlainColor} on ${plainDark.sHlPlainBg})`,
    );
    assert.equal(plainDark.sHlPlainOrig, "", "no-inline-color yellow highlight records reversible orig color");

    const cPillBgRgb = parseRgbString(plainDark.cPillBg);
    const cPillFgRgb = parseRgbString(plainDark.cPillColor);
    assert.ok(
      contrastRatio(cPillFgRgb, cPillBgRgb) >= 7.0,
      `no-inline-color <code> pill contrast must be >= 7:1, got ${contrastRatio(cPillFgRgb, cPillBgRgb).toFixed(2)}:1 (${plainDark.cPillColor} on ${plainDark.cPillBg})`,
    );
    assert.equal(plainDark.cPillOrig, "", "no-inline-color <code> pill records reversible orig color");

    const sTintFgRgb = parseRgbString(plainDark.sTintColor);
    assert.ok(
      contrastRatio(sTintFgRgb, darkBgRgb) >= 7.0,
      `low-alpha tint must not be treated as opaque light bg; text contrast on dark surface >= 7:1, got ${plainDark.sTintColor}`,
    );
    assert.equal(plainDark.sTintOrig, null, "low-alpha tint must not receive dark ink override");

    // --- Test B: 1-Click Light/Dark Toggle Preserves Selection & Zero Blocked Remote Requests ---
    const toggleRoundTrip = await cdp.evaluate(`(() => {
      const p = document.getElementById("mmail-p-black");
      const range = document.createRange();
      range.setStart(p.firstChild, 10);
      range.setEnd(p.firstChild, 36);
      const sel = window.getSelection();
      sel.removeAllRanges();
      sel.addRange(range);
      const beforeSel = sel.toString();

      const btn = document.querySelector("#reader .reader-paper-theme");
      btn.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, cancelable: true }));
      btn.click();

      const body = document.querySelector("#reader .body.is-html");
      const hlPlain = document.getElementById("mmail-s-hl-plain");
      const cPill = document.getElementById("mmail-c-pill");
      const afterLight = {
        override: body.dataset.mailPaperOverride,
        bodyBg: getComputedStyle(body).backgroundColor,
        pBlackColor: getComputedStyle(p).color,
        pBlackOrig: p.dataset.morrowOrigColor ?? null,
        hlPlainInlineColor: hlPlain.style.getPropertyValue("color"),
        hlPlainOrig: hlPlain.dataset.morrowOrigColor ?? null,
        cPillInlineColor: cPill.style.getPropertyValue("color"),
        cPillOrig: cPill.dataset.morrowOrigColor ?? null,
        btnText: btn.textContent.trim(),
        btnPressed: btn.getAttribute("aria-pressed"),
        selection: window.getSelection().toString(),
        imgCount: body.querySelectorAll("img").length,
      };

      btn.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, cancelable: true }));
      btn.click();

      const afterDark = {
        override: body.dataset.mailPaperOverride,
        bodyBg: getComputedStyle(body).backgroundColor,
        pBlackColor: getComputedStyle(p).color,
        pBlackOrig: p.dataset.morrowOrigColor ?? null,
        btnText: btn.textContent.trim(),
        btnPressed: btn.getAttribute("aria-pressed"),
        selection: window.getSelection().toString(),
        imgCount: body.querySelectorAll("img").length,
      };
      return { beforeSel, afterLight, afterDark };
    })()`);

    assert.equal(toggleRoundTrip.beforeSel, "summary paragraph with sel");
    assert.equal(toggleRoundTrip.afterLight.override, "light");
    assert.equal(toggleRoundTrip.afterLight.bodyBg, "rgb(255, 255, 255)");
    assert.equal(toggleRoundTrip.afterLight.pBlackColor, "rgb(0, 0, 0)");
    assert.equal(toggleRoundTrip.afterLight.pBlackOrig, null, "data-morrow-orig-color cleaned up on restore");
    assert.equal(toggleRoundTrip.afterLight.hlPlainInlineColor, "", "yellow highlight inline color removed on restore");
    assert.equal(toggleRoundTrip.afterLight.hlPlainOrig, null, "yellow highlight orig marker cleaned up on restore");
    assert.equal(toggleRoundTrip.afterLight.cPillInlineColor, "", "<code> pill inline color removed on restore");
    assert.equal(toggleRoundTrip.afterLight.cPillOrig, null, "<code> pill orig marker cleaned up on restore");
    assert.equal(toggleRoundTrip.afterLight.btnText, "Dark email");
    assert.equal(toggleRoundTrip.afterLight.btnPressed, "true");
    assert.equal(toggleRoundTrip.afterLight.selection, toggleRoundTrip.beforeSel, "selection preserved when toggling to Light email");
    assert.equal(toggleRoundTrip.afterLight.imgCount, 1);

    assert.equal(toggleRoundTrip.afterDark.override, "dark");
    assert.ok(relLum(parseRgbString(toggleRoundTrip.afterDark.bodyBg)) < 0.05);
    assert.ok(contrastRatio(parseRgbString(toggleRoundTrip.afterDark.pBlackColor), parseRgbString(toggleRoundTrip.afterDark.bodyBg)) >= 7.0);
    assert.equal(toggleRoundTrip.afterDark.btnText, "Light email");
    assert.equal(toggleRoundTrip.afterDark.btnPressed, "false");
    assert.equal(toggleRoundTrip.afterDark.selection, toggleRoundTrip.beforeSel, "selection preserved when toggling back to Dark email");
    assert.equal(toggleRoundTrip.afterDark.imgCount, 1);

    // --- Test C: Dark Mode + Styled Newsletter (Default White Paper + 1-Click Dark Flip) ---
    const styledCheck = await cdp.evaluate(`(() => {
      window.__renderTestEmail({
        id: "m-styled-1",
        accountId: "acc-1",
        folderId: "INBOX",
        subject: "Morrow Weekly Newsletter",
        from: "Digest <digest@fixture.invalid>",
        to: ["alex@fixture.invalid"],
        date: "2027-01-02T11:00:00Z",
        htmlBody: ${JSON.stringify(styledHtml)},
        textBody: "Newsletter article copy.",
        bodyComplete: true,
        bodyEpoch: 1,
      });
      const body = document.querySelector("#reader .body.is-html");
      const btn = document.querySelector("#reader .reader-paper-theme");
      const copy = document.getElementById("mmail-nl-copy");
      const hdr = document.getElementById("mmail-nl-hdr");
      const callout = document.getElementById("mmail-nl-callout");
      const calloutLink = document.getElementById("mmail-nl-callout-link");
      const nestedElev = document.getElementById("mmail-nl-nested-elev");
      const img = document.getElementById("mmail-nl-img");
      const initial = {
        surface: body.dataset.mailSurface,
        bodyBg: getComputedStyle(body).backgroundColor,
        copyColor: getComputedStyle(copy).color,
        btnText: btn.textContent.trim(),
        btnPressed: btn.getAttribute("aria-pressed"),
        imgCount: body.querySelectorAll("img").length,
      };
      btn.click();
      const darkFlipped = {
        override: body.dataset.mailPaperOverride,
        bodyBg: getComputedStyle(body).backgroundColor,
        copyColor: getComputedStyle(copy).color,
        hdrBg: getComputedStyle(hdr).backgroundColor,
        hdrColor: getComputedStyle(hdr).color,
        calloutBg: getComputedStyle(callout).backgroundColor,
        calloutColor: getComputedStyle(callout).color,
        calloutLinkColor: getComputedStyle(calloutLink).color,
        nestedElevBg: getComputedStyle(nestedElev).backgroundColor,
        nestedElevColor: getComputedStyle(nestedElev).color,
        imgFilter: getComputedStyle(img).filter,
        btnText: btn.textContent.trim(),
        btnPressed: btn.getAttribute("aria-pressed"),
        imgCount: body.querySelectorAll("img").length,
      };
      btn.click();
      const restored = {
        override: body.dataset.mailPaperOverride,
        bodyBg: getComputedStyle(body).backgroundColor,
        copyColor: getComputedStyle(copy).color,
        calloutInlineColor: callout.style.getPropertyValue("color"),
        calloutOrig: callout.dataset.morrowOrigColor ?? null,
        nestedElevInlineColor: nestedElev.style.getPropertyValue("color"),
        nestedElevOrig: nestedElev.dataset.morrowOrigColor ?? null,
        btnText: btn.textContent.trim(),
        btnPressed: btn.getAttribute("aria-pressed"),
      };
      return { initial, darkFlipped, restored };
    })()`);

    assert.equal(styledCheck.initial.surface, "styled");
    assert.equal(styledCheck.initial.bodyBg, "rgb(255, 255, 255)", "styled newsletter defaults to white paper in Dark Mode");
    assert.equal(styledCheck.initial.copyColor, "rgb(34, 34, 34)");
    assert.equal(styledCheck.initial.btnText, "Dark email");
    assert.equal(styledCheck.initial.btnPressed, "false");
    assert.equal(styledCheck.initial.imgCount, 1);

    assert.equal(styledCheck.darkFlipped.override, "dark");
    assert.ok(relLum(parseRgbString(styledCheck.darkFlipped.bodyBg)) < 0.05);
    assert.ok(contrastRatio(parseRgbString(styledCheck.darkFlipped.copyColor), parseRgbString(styledCheck.darkFlipped.bodyBg)) >= 7.0);
    assert.equal(styledCheck.darkFlipped.hdrBg, "rgb(25, 60, 52)", "brand dark-green header preserved");
    assert.equal(styledCheck.darkFlipped.hdrColor, "rgb(255, 255, 255)");
    assert.equal(styledCheck.darkFlipped.calloutBg, "rgb(219, 234, 254)", "styled light-blue callout bg preserved");
    assert.ok(
      contrastRatio(parseRgbString(styledCheck.darkFlipped.calloutColor), parseRgbString(styledCheck.darkFlipped.calloutBg)) >= 7.0,
      `styled Dark-flip light-blue callout contrast must be >= 7:1, got ${styledCheck.darkFlipped.calloutColor} on ${styledCheck.darkFlipped.calloutBg}`,
    );
    assert.equal(styledCheck.darkFlipped.calloutLinkColor, "rgb(26, 86, 196)", "callout link uses readable dark blue on preserved light bg");
    assert.equal(styledCheck.darkFlipped.nestedElevBg, "rgb(40, 42, 46)", "nested neutral-light card elevated to dark card bg");
    assert.ok(
      contrastRatio(parseRgbString(styledCheck.darkFlipped.nestedElevColor), parseRgbString(styledCheck.darkFlipped.nestedElevBg)) >= 7.0,
      `nested elevated dark card inside preserved light callout must have light ink >= 7:1, got ${styledCheck.darkFlipped.nestedElevColor} on ${styledCheck.darkFlipped.nestedElevBg}`,
    );
    assert.equal(styledCheck.darkFlipped.imgFilter, "none");
    assert.equal(styledCheck.darkFlipped.btnText, "Light email");
    assert.equal(styledCheck.darkFlipped.btnPressed, "true");
    assert.equal(styledCheck.darkFlipped.imgCount, 1);

    assert.equal(styledCheck.restored.override, "light");
    assert.equal(styledCheck.restored.bodyBg, "rgb(255, 255, 255)");
    assert.equal(styledCheck.restored.copyColor, "rgb(34, 34, 34)");
    assert.equal(styledCheck.restored.calloutInlineColor, "", "callout inline color removed on Light restore");
    assert.equal(styledCheck.restored.calloutOrig, null, "callout orig marker cleaned up on Light restore");
    assert.equal(styledCheck.restored.nestedElevInlineColor, "", "nested elevated card inline color removed on Light restore");
    assert.equal(styledCheck.restored.nestedElevOrig, null, "nested elevated card orig marker cleaned up on Light restore");
    assert.equal(styledCheck.restored.btnText, "Dark email");
    assert.equal(styledCheck.restored.btnPressed, "false");

    // --- Test D: Light Mode Non-Regression, Live Theme Switch, High Contrast Interop, Plain-Text Hidden ---
    const lightAndInterop = await cdp.evaluate(`(async () => {
      window.__renderTestEmail({
        id: "m-plain-2",
        accountId: "acc-1",
        folderId: "INBOX",
        subject: "Light Mode Check",
        from: "Jordan <jordan@fixture.invalid>",
        to: ["alex@fixture.invalid"],
        date: "2027-01-02T12:00:00Z",
        htmlBody: ${JSON.stringify(plainHtml)},
        textBody: "Plain fallback.",
        bodyComplete: true,
        bodyEpoch: 1,
      });
      document.documentElement.dataset.theme = "light";
      await new Promise(r => setTimeout(r, 30));
      const body = document.querySelector("#reader .body.is-html");
      const btn = document.querySelector("#reader .reader-paper-theme");
      const contrastBtn = document.querySelector("#reader .reader-contrast");
      const pBlack = document.getElementById("mmail-p-black");
      const inLight = {
        bodyBg: getComputedStyle(body).backgroundColor,
        pBlackColor: getComputedStyle(pBlack).color,
        pBlackOrig: pBlack.dataset.morrowOrigColor ?? null,
        btnHidden: btn.hidden,
        btnDisplay: getComputedStyle(btn).display,
      };

      document.documentElement.dataset.theme = "dark";
      await new Promise(r => setTimeout(r, 30));
      const backToDark = {
        bodyBg: getComputedStyle(body).backgroundColor,
        pBlackColor: getComputedStyle(pBlack).color,
        btnHidden: btn.hidden,
        btnText: btn.textContent.trim(),
      };

      // High contrast ON -> OFF -> Light email restores true original #000
      contrastBtn.click();
      const hcOn = body.classList.contains("reader-high-contrast");
      contrastBtn.click();
      const hcOffColor = getComputedStyle(pBlack).color;
      btn.click();
      const afterHcLightColor = getComputedStyle(pBlack).color;

      // Plain-text email hides toggle pill
      window.__renderTestEmail({
        id: "m-text-only",
        accountId: "acc-1",
        folderId: "INBOX",
        subject: "Plain Text Only",
        from: "Sam <sam@fixture.invalid>",
        to: ["alex@fixture.invalid"],
        date: "2027-01-02T12:30:00Z",
        htmlBody: null,
        textBody: "Simple plain text message.",
        bodyComplete: true,
        bodyEpoch: 1,
      });
      const plainTextBtnHidden = document.querySelector("#reader .reader-paper-theme")?.hidden;
      return { inLight, backToDark, hcOn, hcOffColor, afterHcLightColor, plainTextBtnHidden };
    })()`);

    assert.equal(lightAndInterop.inLight.bodyBg, "rgb(255, 255, 255)", "Light mode renders white paper");
    assert.equal(lightAndInterop.inLight.pBlackColor, "rgb(0, 0, 0)", "Light mode keeps original black ink");
    assert.equal(lightAndInterop.inLight.pBlackOrig, null);
    assert.equal(lightAndInterop.inLight.btnHidden, true, "Light mode hides paper-theme toggle");
    assert.equal(lightAndInterop.inLight.btnDisplay, "none");

    assert.ok(relLum(parseRgbString(lightAndInterop.backToDark.bodyBg)) < 0.05, "live dark switch adapts open plain-html email");
    assert.ok(contrastRatio(parseRgbString(lightAndInterop.backToDark.pBlackColor), parseRgbString(lightAndInterop.backToDark.bodyBg)) >= 7.0);
    assert.equal(lightAndInterop.backToDark.btnHidden, false);
    assert.equal(lightAndInterop.backToDark.btnText, "Light email");

    assert.equal(lightAndInterop.hcOn, true);
    assert.ok(contrastRatio(parseRgbString(lightAndInterop.hcOffColor), darkBgRgb) >= 7.0, "turning off high contrast restores dark adaptation");
    assert.equal(lightAndInterop.afterHcLightColor, "rgb(0, 0, 0)", "original #000 preserved through high-contrast toggle");
    assert.equal(lightAndInterop.plainTextBtnHidden, true, "plain-text email hides Light/Dark email toggle");

    // --- Test E: Missing data-mail-surface stays aligned with CSS (white paper + dark ink, never white-on-white) ---
    const missingSurfaceCheck = await cdp.evaluate(`(() => {
      document.documentElement.dataset.theme = "dark";
      const reader = document.getElementById("reader");
      const controls = document.createElement("div");
      const body = document.createElement("div");
      body.className = "body is-html";
      const p = document.createElement("p");
      p.style.color = "#111111";
      p.textContent = "Fallback HTML without data-mail-surface attribute.";
      body.appendChild(p);
      reader.append(controls, body);
      try {
        const update = window.morrowReaderPresentation.mount(controls, () => "");
        update(body);
        const btn = controls.querySelector(".reader-paper-theme");
        const initial = {
          hasSurfaceAttr: body.hasAttribute("data-mail-surface"),
          bodyBg: getComputedStyle(body).backgroundColor,
          pColor: getComputedStyle(p).color,
          pOrig: p.dataset.morrowOrigColor ?? null,
          btnHidden: btn.hidden,
          btnText: btn.textContent.trim(),
          btnPressed: btn.getAttribute("aria-pressed"),
        };
        btn.click();
        const toggledDark = {
          override: body.dataset.mailPaperOverride ?? null,
          bodyBg: getComputedStyle(body).backgroundColor,
          pColor: getComputedStyle(p).color,
          btnText: btn.textContent.trim(),
          btnPressed: btn.getAttribute("aria-pressed"),
        };
        btn.click();
        const toggledBack = {
          override: body.dataset.mailPaperOverride ?? null,
          bodyBg: getComputedStyle(body).backgroundColor,
          pColor: getComputedStyle(p).color,
          pOrig: p.dataset.morrowOrigColor ?? null,
          btnText: btn.textContent.trim(),
          btnPressed: btn.getAttribute("aria-pressed"),
        };
        return { initial, toggledDark, toggledBack };
      } finally {
        controls.remove();
        body.remove();
      }
    })()`);

    assert.equal(missingSurfaceCheck.initial.hasSurfaceAttr, false);
    assert.equal(missingSurfaceCheck.initial.bodyBg, "rgb(255, 255, 255)", "missing data-mail-surface defaults to white paper matching CSS");
    assert.equal(missingSurfaceCheck.initial.pColor, "rgb(17, 17, 17)", "missing data-mail-surface keeps dark ink (no white-on-white)");
    assert.equal(missingSurfaceCheck.initial.pOrig, null, "missing data-mail-surface must not run dark adaptation by default");
    assert.equal(missingSurfaceCheck.initial.btnHidden, false);
    assert.equal(missingSurfaceCheck.initial.btnText, "Dark email");
    assert.equal(missingSurfaceCheck.initial.btnPressed, "false");

    assert.equal(missingSurfaceCheck.toggledDark.override, "dark");
    assert.ok(relLum(parseRgbString(missingSurfaceCheck.toggledDark.bodyBg)) < 0.05);
    assert.ok(
      contrastRatio(parseRgbString(missingSurfaceCheck.toggledDark.pColor), parseRgbString(missingSurfaceCheck.toggledDark.bodyBg)) >= 7.0,
      "clicking Dark email on untagged surface adapts text contrast >= 7:1",
    );
    assert.equal(missingSurfaceCheck.toggledDark.btnText, "Light email");
    assert.equal(missingSurfaceCheck.toggledDark.btnPressed, "true");

    assert.equal(missingSurfaceCheck.toggledBack.override, "light");
    assert.equal(missingSurfaceCheck.toggledBack.bodyBg, "rgb(255, 255, 255)");
    assert.equal(missingSurfaceCheck.toggledBack.pColor, "rgb(17, 17, 17)");
    assert.equal(missingSurfaceCheck.toggledBack.pOrig, null);
    assert.equal(missingSurfaceCheck.toggledBack.btnText, "Dark email");
    assert.equal(missingSurfaceCheck.toggledBack.btnPressed, "false");

    assert.deepEqual(externalRequests, [], `zero external network requests allowed (blocked remote images): ${JSON.stringify(externalRequests)}`);
    assert.deepEqual(pageErrors, [], `zero page errors expected: ${JSON.stringify(pageErrors)}`);
    assert.deepEqual(consoleErrors, [], `zero console errors expected: ${JSON.stringify(consoleErrors)}`);

    return {
      chromePath,
      darkBg: plainDark.bodyBg,
      plainContrastBlack: Number(contrastRatio(parseRgbString(plainDark.pBlackColor), darkBgRgb).toFixed(2)),
      plainContrastMuted: Number(contrastRatio(parseRgbString(plainDark.pMutedColor), darkBgRgb).toFixed(2)),
      externalRequests: externalRequests.length,
    };
  } finally {
    await cdp.close();
    server.close();
    server.closeAllConnections?.();
  }
}

async function main() {
  const timer = setTimeout(() => {
    console.error(`TIMEOUT: check-dark-html-email-adaptation.js exceeded ${OVERALL_TIMEOUT_MS}ms`);
    process.exit(1);
  }, OVERALL_TIMEOUT_MS);
  timer.unref();

  const unit = runSanitizerUnitChecks();
  const cdp = await runRealChromiumChecks();
  clearTimeout(timer);
  console.log(JSON.stringify({ ok: true, unit, cdp }));
}

main().catch(err => {
  console.error(err);
  process.exit(1);
});
