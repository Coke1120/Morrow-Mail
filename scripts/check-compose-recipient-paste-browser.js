"use strict";

// Headless Chromium QA for Issue #774 (Paste recipients batch review).
// MORROW_PLAYWRIGHT_MODULE=/path/to/playwright MORROW_CHROMIUM=/path/to/chrome node scripts/check-compose-recipient-paste-browser.js
const { chromium } = require(process.env.MORROW_PLAYWRIGHT_MODULE || "playwright");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");
const root = path.resolve(__dirname, "..");

async function run() {
  const server = http.createServer((req, res) => {
    const pathname = new URL(req.url, "http://localhost").pathname;
    const target = path.resolve(root, "." + pathname);
    if (!target.startsWith(root + path.sep)) return res.writeHead(403).end();
    if (pathname === "/favicon.ico") return res.writeHead(204).end();
    try {
      let body = fs.readFileSync(target);
      if (target === path.join(root, "renderer/app.js")) {
        body = body.toString().replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
      }
      res.setHeader(
        "Content-Type",
        target.endsWith(".js") ? "text/javascript" : target.endsWith(".css") ? "text/css" : target.endsWith(".svg") ? "image/svg+xml" : "text/html",
      );
      res.end(body);
    } catch {
      res.writeHead(404).end();
    }
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  let browser;
  try {
    browser = await chromium.launch({
      executablePath: process.env.MORROW_CHROMIUM || "/usr/bin/chromium",
      headless: true,
      args: ["--no-sandbox"],
    });
    const context = await browser.newContext({
      viewport: { width: 1280, height: 860 },
      reducedMotion: "reduce",
    });
    const page = await context.newPage();
    const errors = [];
    const external = [];
    page.on("pageerror", error => errors.push(error.message));
    page.on("console", msg => {
      if (msg.type() !== "error") return;
      const text = msg.text();
      if (text.startsWith("Executing inline event handler violates") && text.endsWith("The action has been blocked.")) return;
      errors.push(text);
    });
    await page.route("**/*", route => {
      const url = new URL(route.request().url());
      if (url.origin === `http://127.0.0.1:${server.address().port}`) return route.continue();
      external.push(route.request().url());
      return route.abort();
    });
    await page.addInitScript(() => {
      window.morrow = { on() { return () => {}; }, invoke() { throw new Error("Live IPC forbidden"); } };
    });

    await page.goto(`http://127.0.0.1:${server.address().port}/renderer/index.html`);
    await page.evaluate(() => {
      state.accounts = [
        { id: "a", email: "sender@fixture.invalid", name: "Synthetic mailbox", platform: "imap", folders: { primary: [], more: [] } },
      ];
      state.accountId = "a";
      state.composeMeta = { accountId: "a", fromAddress: "sender@fixture.invalid", fromDisplayName: "Fixture Sender" };
      state.composeSession = 1;
      state.composePending = false;
      state.composeQueued = false;
      state.composeInitializing = false;
      state.composePartialReceipt = false;
      state.composeIdentityError = null;
      state.composeFileJobs = [];
      state.composeAttachments = [];
      state.composeQuote = null;
      state.signatureText = "";
      state.signatureHtml = "";
      state.thread = [];
      state.view = "mail";
      globalThis.ipcCalls = [];
      call = async (channel, payload) => {
        ipcCalls.push({ channel, payload });
        if (channel === "mail:listScheduled") return [];
        throw new Error("Unexpected IPC " + channel);
      };
      wire();
      $("compose-to").value = "existing@example.com";
      $("compose-subject").value = "Volunteer shift schedule";
      openDialog("compose");
      syncCompose();
    });

    const openBtn = page.locator("#compose-recipient-paste-open");
    const dialog = page.locator("#compose-recipient-paste");
    const target = page.locator("#compose-recipient-paste-target");
    const textarea = page.locator("#compose-recipient-paste-text");
    const status = page.locator("#compose-recipient-paste-status");
    const preview = page.locator("#compose-recipient-paste-preview");
    const cancelBtn = page.locator("#compose-recipient-paste-cancel");
    const confirmBtn = page.locator("#compose-recipient-paste-confirm");

    // Scenario 1: duplicate + invalid/empty + 2 valid addresses into draft with 1 existing recipient
    await openBtn.click();
    await dialog.waitFor({ state: "visible" });
    await textarea.fill([
      "existing@example.com",
      "not-a-valid-email",
      "volunteer1@example.com",
      "volunteer2@example.com",
    ].join("\n"));

    assert.match(await status.innerText(), /2 valid/);
    assert.match(await status.innerText(), /1 duplicate skipped/);
    assert.match(await status.innerText(), /1 invalid or empty/);
    assert.equal(await preview.locator('[data-kind="valid"] li').count(), 2);
    assert.equal(await preview.locator('[data-kind="duplicate"] li').count(), 1);
    assert.equal(await preview.locator('[data-kind="invalid"] li').count(), 1);
    assert.equal(await confirmBtn.isEnabled(), true);

    await confirmBtn.click();
    await dialog.waitFor({ state: "hidden" });
    assert.equal(await page.locator("#compose-to").inputValue(), "existing@example.com, volunteer1@example.com, volunteer2@example.com");

    // Scenario 2: quoted surname with comma stays intact; Cancel leaves fields unchanged & restores focus
    await openBtn.click();
    await dialog.waitFor({ state: "visible" });
    await textarea.fill('"Doe, Jane" <jane@example.com>');
    assert.match(await status.innerText(), /^1 valid$/);
    assert.equal(await preview.locator('[data-kind="valid"] li').count(), 1);
    assert.equal(await preview.locator('[data-kind="valid"] li').nth(0).innerText(), '"Doe, Jane" <jane@example.com>');

    await cancelBtn.click();
    await dialog.waitFor({ state: "hidden" });
    assert.equal(await page.locator("#compose-to").inputValue(), "existing@example.com, volunteer1@example.com, volunteer2@example.com");
    assert.equal(await page.locator("#compose-cc").inputValue(), "");
    assert.equal(await openBtn.evaluate(el => el === document.activeElement), true);

    // Also verify Escape key returns focus and keeps fields unchanged
    await openBtn.click();
    await dialog.waitFor({ state: "visible" });
    await textarea.fill('"Smith, Pat" <pat@example.com>');
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
    assert.equal(await page.locator("#compose-to").inputValue(), "existing@example.com, volunteer1@example.com, volunteer2@example.com");
    assert.equal(await openBtn.evaluate(el => el === document.activeElement), true);

    // Scenario 3: input size cap + add quoted display name to Cc + verify in Preview Send
    await openBtn.click();
    await dialog.waitFor({ state: "visible" });
    await page.evaluate(() => {
      const box = document.getElementById("compose-recipient-paste-text");
      const dt = new DataTransfer();
      dt.setData("text/plain", "a@example.com\n".repeat(5000));
      box.dispatchEvent(new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true }));
    });
    assert.match(await status.innerText(), /64,000/);
    assert.equal(await confirmBtn.isEnabled(), false);

    await target.selectOption("cc");
    await textarea.fill('"Doe, Jane" <jane@example.com>\n\nbad-row');
    assert.match(await status.innerText(), /1 valid/);
    assert.match(await status.innerText(), /2 invalid or empty/);
    await confirmBtn.click();
    await dialog.waitFor({ state: "hidden" });
    assert.equal(await page.locator("#compose-cc-row").isVisible(), true);
    assert.equal(await page.locator("#compose-cc").inputValue(), '"Doe, Jane" <jane@example.com>');

    await page.evaluate(() => openComposePreview(null));
    await page.locator("#compose-preview").waitFor({ state: "visible" });
    assert.match(await page.locator("#compose-preview-to").innerText(), /existing@example\.com/);
    assert.match(await page.locator("#compose-preview-to").innerText(), /volunteer1@example\.com/);
    assert.match(await page.locator("#compose-preview-cc").innerText(), /Doe, Jane/);
    await page.locator("#compose-preview-cancel").click();

    await page.evaluate(() => {
      closeDialog("compose");
      showFeatures();
    });
    assert.match(await page.locator("#features-catalog").innerText(), /Paste recipients with batch review/);
    assert.deepEqual(await page.evaluate(() => ipcCalls), []);

    // Verify Reader window role isolation
    const readerPage = await context.newPage();
    readerPage.on("pageerror", error => errors.push(error.message));
    await readerPage.route("**/*", route => {
      const url = new URL(route.request().url());
      if (url.origin === `http://127.0.0.1:${server.address().port}`) return route.continue();
      external.push(route.request().url());
      return route.abort();
    });
    await readerPage.goto(`http://127.0.0.1:${server.address().port}/renderer/index.html?role=reader`);
    assert.equal(await readerPage.evaluate(() => typeof window.morrowComposeRecipientPaste), "undefined");

    assert.deepEqual(errors, []);
    assert.deepEqual(external, []);
    console.log("compose-recipient-paste-browser-ok (Chromium batch preview, quoted surname, cancel focus return, size cap, Cc reveal, Preview Send, reader isolation)");
  } finally {
    if (browser) await browser.close();
    server.close();
  }
}

run().catch(error => {
  console.error(error);
  process.exit(1);
});
