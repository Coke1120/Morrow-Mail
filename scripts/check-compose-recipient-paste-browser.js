"use strict";

// Headless Chromium QA for CRP-S1: 3-tier auto-adapt recipient paste + inline chips + Drag & Drop + keyboard moves.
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
        if (channel === "mail:suggestRecipients") {
          const all = [
            { email: "existing@example.com", name: "Existing Contact" },
            { email: "alice.wong@example.com", name: "Alice Wong" },
            { email: "ops@example.com", name: "Ops: Team (HQ) @ 1" },
          ];
          return {
            suggestions: all.filter(item =>
              item.email.includes(payload.query) || item.name.toLowerCase().includes(payload.query)),
          };
        }
        throw new Error("Unexpected IPC " + channel);
      };
      wire();
      $("compose-to").value = "existing@example.com";
      $("compose-subject").value = "Volunteer shift schedule";
      openDialog("compose");
      syncCompose();
    });

    const toEntry = page.locator("#compose-to-entry");
    const ccEntry = page.locator("#compose-cc-entry");
    const dialog = page.locator("#compose-recipient-paste");
    const target = page.locator("#compose-recipient-paste-target");
    const textarea = page.locator("#compose-recipient-paste-text");
    const status = page.locator("#compose-recipient-paste-status");
    const preview = page.locator("#compose-recipient-paste-preview");
    const cancelBtn = page.locator("#compose-recipient-paste-cancel");
    const confirmBtn = page.locator("#compose-recipient-paste-confirm");
    const composeStatus = page.locator("#compose-status");
    const undoBtn = page.locator("#compose-recipient-move-undo");

    const pasteInto = async (selector, text) => {
      await page.evaluate(({ selector, text }) => {
        const el = document.querySelector(selector);
        el.focus();
        const dt = new DataTransfer();
        dt.setData("text/plain", text);
        const ev = new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true });
        el.dispatchEvent(ev);
        if (!ev.defaultPrevented && "value" in el) {
          const start = el.selectionStart ?? el.value.length;
          const end = el.selectionEnd ?? el.value.length;
          el.setRangeText(text, start, end, "end");
          el.dispatchEvent(new Event("input", { bubbles: true }));
        }
      }, { selector, text });
    };

    // Initial external value synced into chip + native .inputValue() intact
    assert.equal(await page.locator("#compose-to-chips .recipient-chip").count(), 1);
    assert.equal(await page.locator("#compose-to").inputValue(), "existing@example.com");
    assert.equal(await page.locator("#compose-recipient-paste-open").count(), 0);
    assert.equal(await page.locator("#compose-recipient-move-open").count(), 0);
    assert.equal(await page.locator("#compose-recipient-move").count(), 0);

    // Tier 1: Plain name paste triggers #recipient-suggest autocomplete (and excludes existing@example.com chip)
    await pasteInto("#compose-to-entry", "Alice Wong");
    assert.equal(await dialog.isVisible(), false);
    await page.locator("#recipient-suggest").waitFor({ state: "visible" });
    assert.equal(await page.locator("#recipient-suggest-0").innerText(), "Alice Wong\nalice.wong@example.com");
    await page.locator("#recipient-suggest-0").click();
    assert.equal(await page.locator("#compose-to-chips .recipient-chip").count(), 2);
    assert.equal(await toEntry.inputValue(), "");
    assert.equal(await page.locator("#compose-to").inputValue(), "existing@example.com, Alice Wong <alice.wong@example.com>");
    assert.equal(await toEntry.evaluate(el => el === document.activeElement), true);

    // Confirm existing chip email is excluded when typing "existing"
    await toEntry.fill("existing");
    await page.waitForTimeout(140);
    assert.equal(await page.locator("#recipient-suggest").isVisible(), false);
    await toEntry.fill("");

    // Tier 2: Clean batch paste with trailing blank lines converts to chips silently or with light duplicate notice
    await pasteInto("#compose-to-entry", "existing@example.com\nvolunteer1@example.com\nvolunteer2@example.com\n\n");
    assert.equal(await dialog.isVisible(), false);
    assert.equal(await page.locator("#compose-to-chips .recipient-chip").count(), 4);
    assert.match(await composeStatus.innerText(), /Added 2 recipients to To \(1 duplicate skipped\)\./);
    assert.equal(
      await page.locator("#compose-to").inputValue(),
      "existing@example.com, Alice Wong <alice.wong@example.com>, volunteer1@example.com, volunteer2@example.com",
    );

    // Duplicate-only paste notifies without duplicating
    await pasteInto("#compose-to-entry", "VOLUNTEER1@example.com");
    assert.equal(await page.locator("#compose-to-chips .recipient-chip").count(), 4);
    assert.equal(await composeStatus.innerText(), "Already in To.");

    // Tier 2 spreadsheet-quoted multi-recipient cell without doubled inner quotes unwraps cleanly
    await pasteInto("#compose-to-entry", '"sheet1@example.com, sheet2@example.com"');
    assert.equal(await dialog.isVisible(), false);
    assert.equal(await page.locator("#compose-to-chips .recipient-chip").count(), 6);
    await page.locator("#compose-to-chips .recipient-chip").nth(5).locator(".recipient-chip-remove").click();
    await page.locator("#compose-to-chips .recipient-chip").nth(4).locator(".recipient-chip-remove").click();
    assert.equal(await page.locator("#compose-to-chips .recipient-chip").count(), 4);

    // Tier 3: Invalid row opens preview modal pre-targeted to To; Cancel & Escape restore focus to #compose-to-entry
    await pasteInto("#compose-to-entry", 'existing@example.com\nnot-a-valid-email\n"Doe, Jane" <jane@example.com>');
    await dialog.waitFor({ state: "visible" });
    assert.equal(await target.inputValue(), "to");
    assert.match(await status.innerText(), /1 valid/);
    assert.match(await status.innerText(), /1 duplicate skipped/);
    assert.match(await status.innerText(), /1 invalid or empty/);
    assert.equal(await preview.locator('[data-kind="valid"] li').innerText(), '"Doe, Jane" <jane@example.com>');

    await cancelBtn.click();
    await dialog.waitFor({ state: "hidden" });
    assert.equal(await toEntry.evaluate(el => el === document.activeElement), true);
    assert.equal(await page.locator("#compose-to-chips .recipient-chip").count(), 4);

    // Escape key restores focus and keeps fields unchanged
    await pasteInto("#compose-to-entry", "bad\tcol");
    await dialog.waitFor({ state: "visible" });
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
    assert.equal(await toEntry.evaluate(el => el === document.activeElement), true);

    // >64,000 chars intercepts immediately and disables confirm; switching target to Cc & confirming reveals Cc
    await pasteInto("#compose-to-entry", "a@example.com\n".repeat(5000));
    await dialog.waitFor({ state: "visible" });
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
    assert.equal(await ccEntry.evaluate(el => el === document.activeElement), true);

    // Drag & Drop from Cc chip directly onto #compose-show-bcc toggle reveals Bcc and moves recipient
    await page.locator("#compose-cc-chips .recipient-chip").nth(0).dragTo(page.locator("#compose-show-bcc"));
    assert.equal(await page.locator("#compose-bcc-row").isVisible(), true);
    assert.equal(await page.locator("#compose-bcc").inputValue(), '"Doe, Jane" <jane@example.com>');
    assert.equal(await page.locator("#compose-cc").inputValue(), "");
    assert.equal(await undoBtn.isVisible(), true);

    // Undo restores Cc & clears Bcc
    await undoBtn.click();
    assert.equal(await page.locator("#compose-cc").inputValue(), '"Doe, Jane" <jane@example.com>');
    assert.equal(await page.locator("#compose-bcc").inputValue(), "");
    assert.equal(await undoBtn.isVisible(), false);

    // Keyboard Alt+ArrowDown moves chip from Cc -> Bcc and preserves focus on moved chip
    await page.locator("#compose-cc-chips .recipient-chip").nth(0).focus();
    await page.keyboard.press("Alt+ArrowDown");
    assert.equal(await page.locator("#compose-bcc").inputValue(), '"Doe, Jane" <jane@example.com>');
    assert.equal(
      await page.locator("#compose-bcc-chips .recipient-chip").nth(0).evaluate(el => el === document.activeElement),
      true,
    );

    // Drag & Drop from To -> Cc visible row + IDN replacement
    await page.evaluate(() => {
      $("compose-cc").value = "hans@xn--mnchen-3ya.de";
      syncComposeRecipientRows();
    });
    await toEntry.fill("Hans <hans@münchen.de>");
    await toEntry.press("Enter");
    assert.equal(await page.locator("#compose-to-chips .recipient-chip").count(), 5);
    await page.locator("#compose-to-chips .recipient-chip").nth(4).dragTo(page.locator("#compose-cc-row"));
    assert.equal(await page.locator("#compose-cc-chips .recipient-chip").count(), 1);
    assert.equal(await page.locator("#compose-cc").inputValue(), "Hans <hans@münchen.de>");

    // Trailing incomplete text in entry remains in canonical .inputValue() for send preview/validation
    await toEntry.fill("partial@");
    assert.match(await page.locator("#compose-to").inputValue(), /, partial@$/);
    await toEntry.fill("");

    // Dark theme + layout overflow check
    await page.evaluate(() => { document.documentElement.dataset.theme = "dark"; });
    const overflow = await page.evaluate(() => {
      const compose = $("compose");
      return compose.scrollWidth > compose.clientWidth + 2;
    });
    assert.equal(overflow, false);
    await page.evaluate(() => { document.documentElement.dataset.theme = "light"; });

    // Preview Send displays To, Cc, and Bcc accurately
    await page.evaluate(() => openComposePreview(null));
    await page.locator("#compose-preview").waitFor({ state: "visible" });
    assert.match(await page.locator("#compose-preview-to").innerText(), /existing@example\.com/);
    assert.match(await page.locator("#compose-preview-to").innerText(), /Alice Wong/);
    assert.match(await page.locator("#compose-preview-cc").innerText(), /Hans/);
    assert.match(await page.locator("#compose-preview-bcc").innerText(), /Doe, Jane/);
    await page.locator("#compose-preview-cancel").click();

    // Autocomplete pick with RFC 5322 specials (: ( ) @) quotes display name cleanly into a chip
    await toEntry.fill("ops");
    await page.locator("#recipient-suggest").waitFor({ state: "visible" });
    await page.locator("#recipient-suggest-0").click();
    assert.equal(await page.locator("#compose-to-chips .recipient-chip").count(), 5);
    assert.equal(await toEntry.inputValue(), "");
    assert.match(await page.locator("#compose-to").inputValue(), /"Ops: Team \(HQ\) @ 1" <ops@example\.com>/);

    await page.evaluate(() => {
      closeDialog("compose");
      showFeatures();
    });
    await page.locator("#features-expand-all").click();
    const featuresText = await page.locator("#features-catalog").innerText();
    assert.match(featuresText, /Paste recipients with auto-chips and batch review/);
    assert.match(featuresText, /Move recipient chips between fields/);
    assert.equal(await page.evaluate(() => ipcCalls.every(c => c.channel === "mail:suggestRecipients")), true);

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
    assert.equal(await readerPage.evaluate(() => typeof window.morrowComposeRecipientMove), "undefined");

    assert.deepEqual(errors, []);
    assert.deepEqual(external, []);
    console.log("compose-recipient-paste-browser-ok (Chromium 3-tier paste, autocomplete, chips, Drag & Drop, keyboard moves, undo, IDN, Preview Send, reader isolation)");
  } finally {
    if (browser) await browser.close();
    server.close();
  }
}

run().catch(error => {
  console.error(error);
  process.exit(1);
});
