"use strict";

// Real headless Chromium regression test for Compose Find & Replace under
// production CSP (`style-src 'self'`): verifies inline styles survive, stale
// `data-mail-style` does not resurrect (including after Clear Formatting),
// Undo restores cleanly, and zero CSP/console errors occur.
// Usage: MORROW_PLAYWRIGHT_MODULE=/path/to/playwright MORROW_CHROMIUM=/path/to/chrome node scripts/check-compose-find-browser.js
const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");

function resolvePlaywright() {
  const candidates = [
    process.env.MORROW_PLAYWRIGHT_MODULE,
    "playwright",
    "/Users/leoho/hermes3d/node_modules/playwright",
  ].filter(Boolean);
  for (const id of candidates) {
    try {
      return require(id);
    } catch { /* try next candidate */ }
  }
  throw new Error("Playwright not found. Set MORROW_PLAYWRIGHT_MODULE.");
}

function resolveChromiumExecutable() {
  const candidates = [
    process.env.MORROW_CHROMIUM,
    process.env.CHROMIUM_PATH,
    "/usr/bin/chromium",
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Users/leoho/Library/Caches/ms-playwright/chromium-1255/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
  ].filter(Boolean);
  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) return candidate;
  }
  return undefined;
}

const { chromium } = resolvePlaywright();
const root = path.resolve(__dirname, "..");

const MIME = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".svg": "image/svg+xml",
  ".json": "application/json",
};

async function run() {
  const server = http.createServer((req, res) => {
    const pathname = new URL(req.url, "http://127.0.0.1").pathname;
    if (pathname === "/favicon.ico") return res.writeHead(204).end();
    const rel = pathname === "/" ? "renderer/index.html" : pathname.replace(/^\/+/, "");
    const file = path.resolve(root, rel);
    if (!file.startsWith(root + path.sep) || !fs.existsSync(file)) {
      return res.writeHead(404).end();
    }
    let body = fs.readFileSync(file);
    if (rel === "renderer/app.js") {
      body = body.toString("utf8").replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
    }
    res.setHeader("Content-Type", MIME[path.extname(file)] || "application/octet-stream");
    res.end(body);
  });

  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  const executablePath = resolveChromiumExecutable();
  const browser = await chromium.launch({
    ...(executablePath ? { executablePath } : {}),
    headless: true,
    args: ["--no-sandbox", "--disable-dev-shm-usage"],
  });

  const errors = [];
  const externalRequests = [];
  try {
    const page = await browser.newPage({ viewport: { width: 1280, height: 860 }, reducedMotion: "reduce" });
    page.setDefaultTimeout(10000);
    page.on("pageerror", err => errors.push(`pageerror: ${err.message}`));
    page.on("console", msg => {
      if (msg.type() === "error") errors.push(`console.error: ${msg.text()}`);
    });
    await page.route("**/*", route => {
      const url = new URL(route.request().url());
      if (url.origin === `http://127.0.0.1:${server.address().port}`) return route.continue();
      externalRequests.push(route.request().url());
      return route.abort();
    });
    await page.addInitScript(() => {
      window.morrow = { on() { return () => {}; }, invoke: async () => ({}) };
    });

    await page.goto(`http://127.0.0.1:${server.address().port}/renderer/index.html?role=compose`);
    const hasStrictCsp = await page.evaluate(() => {
      const meta = document.querySelector('meta[http-equiv="Content-Security-Policy"]');
      return Boolean(meta && meta.content.includes("style-src 'self'"));
    });
    assert.equal(hasStrictCsp, true, "Expected production style-src 'self' CSP meta tag");

    // 1. Seed styled spans, stale data-mail-style, empty style + stale data-mail-style, and a styled reply quote.
    const defaultColor = await page.evaluate(() => {
      wire();
      state.accounts = [{ id: "fixture", email: "owner@fixture.invalid", platform: "imap", folders: { primary: [], more: [] } }];
      state.accountId = "fixture";
      state.composeMeta = { accountId: "fixture", kind: "new", fromAddress: "owner@fixture.invalid" };
      document.querySelector("#compose").showModal();
      paintComposeEditor(
        "",
        '<p><span style="color: #0000ff;">alpha</span> '
          + '<span style="color: #008000;">beta</span> '
          + '<span style="color: #b91c1c;">cleared</span> '
          + '<span style="color: #7c3aed;">wipe</span></p>',
      );
      const editor = document.getElementById("compose-editor");
      state.composeQuote = {
        kind: "reply",
        email: { from: "sender@fixture.invalid", subject: "Hello", htmlBody: '<p style="margin: 12px 0;">quoted alpha</p>' },
        text: "quoted alpha",
      };
      seedComposeReplyQuote({ kind: "reply" });
      revealEditorStyles(editor);
      // Simulate prior parked data-mail-style that later changed or was cleared to style="".
      const spans = editor.querySelectorAll("span");
      spans[0].setAttribute("data-mail-style", "color: #ff0000;");
      spans[2].setAttribute("data-mail-style", "color: #ff0000;");
      spans[2].style.removeProperty("color");
      // Select "wipe" and trigger real Clear Formatting before Find & Replace.
      const wipeText = spans[3].firstChild;
      const sel = document.getSelection();
      const range = document.createRange();
      range.setStart(wipeText, 0);
      range.setEnd(wipeText, wipeText.length);
      sel.removeAllRanges();
      sel.addRange(range);
      return getComputedStyle(editor).color;
    });

    await page.click("#compose-clear-format");
    await page.click("#compose-find-open");
    await page.fill("#compose-find-query", "alpha");
    await page.fill("#compose-find-replacement", "ALPHA");
    await page.click("#compose-find-replace-next");

    const afterSingle = await page.evaluate(() => {
      const editor = document.getElementById("compose-editor");
      const spans = Array.from(editor.querySelectorAll("span"));
      const quote = editor.querySelector("[data-compose-reply-quote] blockquote");
      return {
        text: editor.textContent,
        spans: spans.map(el => ({ text: el.textContent, color: getComputedStyle(el).color })),
        quoteText: quote?.textContent || "",
        quoteMarginTop: quote ? getComputedStyle(quote).marginTop : "",
      };
    });

    const styledAfterSingle = afterSingle.spans.filter(s => s.color !== defaultColor && !s.text.includes("quoted alpha"));
    assert.deepEqual(styledAfterSingle, [
      { text: "ALPHA", color: "rgb(0, 0, 255)" },
      { text: "beta", color: "rgb(0, 128, 0)" },
    ]);
    assert.equal(afterSingle.quoteText, "quoted alpha", "reply quote must remain excluded from find/replace");
    assert.equal(afterSingle.quoteMarginTop, "8px", "reply quote inline margin (0.5em) must survive");
    assert.ok(afterSingle.text.includes("cleared") && afterSingle.text.includes("wipe"));

    // Verify cleared spans did not resurrect red/purple color on any text node.
    const clearedColors = await page.evaluate(() => {
      const p = document.querySelector("#compose-editor p");
      return Array.from(p.childNodes).map(n => ({
        text: n.textContent,
        color: n.nodeType === 1 ? getComputedStyle(n).color : getComputedStyle(p).color,
      }));
    });
    for (const part of clearedColors) {
      if (part.text.includes("cleared") || part.text.includes("wipe")) {
        assert.equal(part.color, defaultColor, `cleared text resurrected old color: ${JSON.stringify(part)}`);
      }
    }

    // 2. Also verify Replace All keeps remaining styled span and supports single-step Undo.
    await page.fill("#compose-find-query", "beta");
    await page.fill("#compose-find-replacement", "BETA");
    await page.click("#compose-find-replace-all");

    const afterAll = await page.evaluate((baseColor) => {
      const spans = Array.from(document.querySelectorAll("#compose-editor span"));
      return spans
        .filter(el => !el.closest("[data-compose-reply-quote]"))
        .map(el => ({ text: el.textContent, color: getComputedStyle(el).color }))
        .filter(s => s.color !== baseColor);
    }, defaultColor);
    assert.deepEqual(afterAll, [
      { text: "ALPHA", color: "rgb(0, 0, 255)" },
      { text: "BETA", color: "rgb(0, 128, 0)" },
    ]);

    await page.evaluate(() => {
      document.getElementById("compose-editor").focus();
      document.execCommand("undo");
    });
    const afterUndo = await page.evaluate((baseColor) => {
      const spans = Array.from(document.querySelectorAll("#compose-editor span"));
      return spans
        .filter(el => !el.closest("[data-compose-reply-quote]"))
        .map(el => ({ text: el.textContent, color: getComputedStyle(el).color }))
        .filter(s => s.color !== baseColor);
    }, defaultColor);
    assert.deepEqual(afterUndo, [
      { text: "ALPHA", color: "rgb(0, 0, 255)" },
      { text: "beta", color: "rgb(0, 128, 0)" },
    ]);

    assert.deepEqual(externalRequests, [], "Unexpected external network requests");
    assert.deepEqual(errors, [], "Unexpected CSP or runtime console/page errors");
    console.log("compose-find-browser-ok: style-src 'self' CSP preserved inline styles, prevented stale data-mail-style resurrection, and emitted 0 CSP errors");
  } finally {
    await browser.close();
    await new Promise(resolve => server.close(resolve));
  }
}

run().catch(err => {
  console.error(err);
  process.exitCode = 1;
});
