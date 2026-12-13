// Synthetic Playwright Chromium regression checks for R4 Wave 3 renderer UX fixes.
// Usage: CHROMIUM=/path/to/chromium node scripts/check-renderer-ux-r4-browser.js
"use strict";

const { chromium } = require(process.env.MORROW_PLAYWRIGHT_MODULE || "playwright");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");

const root = path.resolve(__dirname, "..");

function contentTypeFor(filePath) {
  if (filePath.endsWith(".js") || filePath.endsWith(".mjs")) return "text/javascript; charset=utf-8";
  if (filePath.endsWith(".css")) return "text/css; charset=utf-8";
  if (filePath.endsWith(".html")) return "text/html; charset=utf-8";
  if (filePath.endsWith(".json")) return "application/json; charset=utf-8";
  if (filePath.endsWith(".svg")) return "image/svg+xml";
  if (filePath.endsWith(".png")) return "image/png";
  if (filePath.endsWith(".ttf")) return "font/ttf";
  return "application/octet-stream";
}

function syntheticPdfBytes(text = "Synthetic Receipt PDF Page 1") {
  const escaped = String(text).replace(/[()\\]/g, "\\$&");
  const stream = `BT /F1 12 Tf 40 740 Td (${escaped}) Tj ET`;
  const objects = [
    "<< /Type /Catalog /Pages 2 0 R >>",
    "<< /Type /Pages /Count 1 /Kids [5 0 R] >>",
    `<< /Length ${stream.length} >>\nstream\n${stream}\nendstream`,
    "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 4 0 R >> >> /Contents 3 0 R >>",
  ];
  let pdf = "%PDF-1.7\n";
  const offsets = [0];
  objects.forEach((body, index) => {
    offsets.push(pdf.length);
    pdf += `${index + 1} 0 obj\n${body}\nendobj\n`;
  });
  const xref = pdf.length;
  pdf += `xref\n0 ${offsets.length}\n0000000000 65535 f \n`;
  pdf += offsets.slice(1).map(offset => `${String(offset).padStart(10, "0")} 00000 n \n`).join("");
  pdf += `trailer\n<< /Size ${offsets.length} /Root 1 0 R >>\nstartxref\n${xref}\n%%EOF\n`;
  return Array.from(Buffer.from(pdf, "ascii"));
}

async function main() {
  const server = http.createServer((req, res) => {
    const pathname = new URL(req.url, "http://127.0.0.1").pathname;
    if (pathname === "/favicon.ico") {
      res.writeHead(204).end();
      return;
    }
    if (pathname === "/axe.js") {
      res.setHeader("Content-Type", "text/javascript; charset=utf-8");
      res.end(fs.readFileSync(require.resolve(process.env.MORROW_AXE_MODULE || "axe-core/axe.min.js")));
      return;
    }
    const target = path.resolve(root, "." + decodeURI(pathname));
    const allowedRenderer = target.startsWith(path.join(root, "renderer") + path.sep);
    const allowedShared = target.startsWith(path.join(root, "shared") + path.sep);
    if (!allowedRenderer && !allowedShared) {
      res.writeHead(403).end();
      return;
    }
    try {
      let data = fs.readFileSync(target);
      if (target === path.join(root, "renderer", "app.js")) {
        data = data.toString("utf8").replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
      }
      res.setHeader("Content-Type", contentTypeFor(target));
      res.end(data);
    } catch {
      res.writeHead(404).end();
    }
  });

  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  const baseUrl = `http://127.0.0.1:${server.address().port}`;
  const executablePath = process.env.MORROW_CHROMIUM || process.env.CHROMIUM || "/usr/bin/chromium";
  const browser = await chromium.launch({ executablePath, headless: true, args: ["--no-sandbox"] });

  const only = process.argv.find(arg => arg.startsWith("--case="))?.split("=")[1] || "all";
  const want = name => only === "all" || only === name;

  try {
    const context = await browser.newContext({
      viewport: { width: 1440, height: 960 },
      reducedMotion: "no-preference",
    });
    const page = await context.newPage();
    page.setDefaultTimeout(5000);
    const errors = [];
    page.on("pageerror", error => errors.push(`pageerror: ${error.message}`));
    page.on("console", message => {
      if (["error", "warning"].includes(message.type())) {
        errors.push(`console.${message.type()}: ${message.text()}`);
      }
    });

    await page.addInitScript(() => {
      window.ipcCalls = [];
      window.morrow = {
        on() {},
        invoke: async (channel, payload = {}) => {
          window.ipcCalls.push({ channel, payload });
          if (channel === "mail:listAccounts") return { success: true, data: window.fixtureAccounts || [] };
          if (channel === "mail:listFromCache" || channel === "mail:listFromNetwork") {
            return { success: true, data: { emails: window.fixtureEmails || [], total: (window.fixtureEmails || []).length, initialSyncDone: true } };
          }
          if (channel === "mail:openEmail" || channel === "mail:getEmail") {
            const found = (window.fixtureEmails || []).find(row => row.id === payload.emailId) || window.fixtureEmails?.[0];
            return { success: true, data: { email: found ? { ...found, unread: false, bodyComplete: true } : null, threadMessages: [] } };
          }
          if (channel === "mail:toggleStar") {
            const found = (window.fixtureEmails || []).find(row => row.id === payload.emailId && row.accountId === payload.accountId);
            if (found) found.isStarred = !!payload.isStarred;
            return { success: true, data: { outcomes: [{ id: payload.emailId, status: "completed" }] } };
          }
          if (channel === "mail:getComposeContext") {
            return {
              success: true,
              data: {
                fromAddress: "alpha@fixture.invalid",
                fromDisplayName: "Alpha",
                selfAddresses: ["alpha@fixture.invalid"],
                identities: [{ address: "alpha@fixture.invalid", displayName: "Alpha" }],
              },
            };
          }
          if (channel === "mail:listSignatures" || channel === "mail:listTemplates" || channel === "mail:listSnoozed") {
            return { success: true, data: channel === "mail:listSnoozed" ? { records: [] } : [] };
          }
          if (channel === "config:getTheme") return "light";
          if (channel === "morrow:configGetAccent") return "#193C34";
          if (channel === "morrow:configGetMailView") return { layout: "right", listHeight: 320 };
          return { success: true, data: null };
        },
      };
    });

    await page.goto(`${baseUrl}/renderer/index.html`);
    await page.evaluate(async () => {
      window.fixtureAccounts = [
        {
          id: "alpha",
          email: "alpha@fixture.invalid",
          name: "Alpha",
          platform: "imap",
          imapSmtpProfile: "custom",
          bodyEpoch: 1,
          folders: {
            primary: [
              { id: "INBOX", name: "Inbox", wellKnownName: "inbox", unreadCount: 25 },
              { id: "Sent", name: "Sent", wellKnownName: "sentitems", unreadCount: 0 },
            ],
            more: [],
          },
        },
      ];
      window.fixtureEmails = Array.from({ length: 25 }, (_, i) => ({
        id: `msg-${i}`,
        accountId: "alpha",
        folderId: "INBOX",
        from: `Sender ${i} <sender${i}@fixture.invalid>`,
        to: ["alpha@fixture.invalid"],
        subject: `Synthetic Subject ${i}`,
        snippet: `Synthetic snippet ${i}`,
        date: new Date(1793577600000 - i * 3600000).toISOString(),
        unread: i % 2 === 0,
        isStarred: false,
        bodyComplete: true,
        bodyEpoch: 1,
        textBody: `Synthetic body for message ${i}.`,
      }));
      state.accounts = window.fixtureAccounts;
      state.accountId = "alpha";
      state.folderId = "INBOX";
      state.emails = window.fixtureEmails.slice();
      state.listTotal = state.emails.length;
      state.listSyncDone = true;
      state.email = state.emails[0];
      state.prefs.mailView = { layout: "right", listHeight: 320 };
      offerChangelog = async () => {};
      wire();
      renderAccounts();
      renderList();
      renderReader(false);
      paintSyncControl();
    });

    // Verify non-reduced-motion mode is active for Bug 1 test.
    const motionState = await page.evaluate(() => ({
      reduced: window.morrowMotion?.reduced?.(),
      wantsClose: window.morrowMotion?.wantsCloseMotion?.(),
    }));
    assert.deepEqual(motionState, { reduced: false, wantsClose: true }, "Browser must run in non-reduced-motion mode");

    if (want("1")) {
      // ---------------------------------------------------------------------
      // Bug 1: Dialog mid-close animation race + re-entrant closeDialog promise
      // ---------------------------------------------------------------------
      // 1a. Open compose, press Escape, reopen New message within 50ms, verify open & state intact after 300ms.
      await page.locator("#compose-open").click();
      await page.waitForFunction(() => $("compose").open === true && !state.composeInitializing);
      await page.keyboard.press("Escape");
      await page.waitForTimeout(20);
      await page.locator("#compose-open").click();
      await page.waitForTimeout(300);
      const composeRace = await page.evaluate(() => ({
        open: $("compose").open,
        closing: $("compose").dataset.closing || "",
        initializing: !!state.composeInitializing,
        opacity: getComputedStyle($("compose")).opacity,
      }));
      assert.deepEqual(composeRace, { open: true, closing: "", initializing: false, opacity: "1" }, "Compose reopened mid-close stays open after 300ms");
      await page.locator("#compose-subject").fill("Reopened Within 50ms");
      assert.equal(await page.locator("#compose-subject").inputValue(), "Reopened Within 50ms");
      await page.evaluate(() => { state.composeBaseline = composeSnapshot(); });
      await page.locator("#compose-close").click();
      await page.waitForFunction(() => $("compose").open === false);

      // 1b. Direct openDialog mid-close in-place cancel on #settings (also verifies state/subject preservation on #compose).
      await page.locator("#compose-open").click();
      await page.waitForFunction(() => $("compose").open === true && !state.composeInitializing);
      await page.locator("#compose-subject").fill("Draft Preserved In Place");
      await page.evaluate(() => {
        closeDialog("compose");
        setTimeout(() => openDialog("compose"), 20);
      });
      await page.waitForTimeout(300);
      const directComposeRace = await page.evaluate(() => ({
        open: $("compose").open,
        closing: $("compose").dataset.closing || "",
        subject: $("compose-subject").value,
        opacity: getComputedStyle($("compose")).opacity,
      }));
      assert.deepEqual(directComposeRace, { open: true, closing: "", subject: "Draft Preserved In Place", opacity: "1" }, "Direct openDialog cancels mid-close in place and preserves state");
      await page.evaluate(() => { state.composeBaseline = composeSnapshot(); });
      await page.locator("#compose-close").click();
      await page.waitForFunction(() => $("compose").open === false);

      await page.locator("#settings-open").click();
      await page.waitForFunction(() => $("settings").open === true);
      await page.keyboard.press("Escape");
      await page.waitForFunction(() => $("settings").open === true && $("settings").dataset.closing === "1");
      await page.waitForTimeout(20);
      await page.locator("#settings-open").click();
      const immediateSettings = await page.evaluate(() => ({
        open: $("settings").open,
        closing: $("settings").dataset.closing || "",
      }));
      assert.deepEqual(immediateSettings, { open: true, closing: "" }, "openDialog cancels mid-close animation immediately in-place");
      await page.waitForTimeout(300);
      const settledSettings = await page.evaluate(() => ({
        open: $("settings").open,
        closing: $("settings").dataset.closing || "",
        opacity: getComputedStyle($("settings")).opacity,
      }));
      assert.deepEqual(settledSettings, { open: true, closing: "", opacity: "1" }, "Settings stays open and visible after 300ms");

      // 1c. Re-entrant closeDialog returns identical in-flight promise.
      const reentrantClose = await page.evaluate(async () => {
        const p1 = closeDialog("settings");
        const p2 = closeDialog("settings");
        const same = !!p1 && typeof p1.then === "function" && p1 === p2;
        await p1;
        return { same, openAfter: $("settings").open, closingAfter: $("settings").dataset.closing || "" };
      });
      assert.deepEqual(reentrantClose, { same: true, openAfter: false, closingAfter: "" }, "Re-entrant closeDialog returns the same in-flight promise");
    }

    if (want("2")) {
      // ---------------------------------------------------------------------
      // Bug 2: managedPanels bounded across 20 message switches / stars
      // ---------------------------------------------------------------------
      await page.evaluate(() => window.morrowCompactMail?.mountInbox());
      for (let i = 0; i < 20; i += 1) {
        await page.locator(`.message-row[data-email-id="msg-${i}"] button.message`).click();
        await page.waitForFunction(id => state.email?.id === id, `msg-${i}`);
        await page.locator(`.message-row[data-email-id="msg-${i}"] [data-action="star"]`).first().click();
        await page.waitForFunction(id => state.emails.find(e => e.id === id)?.isStarred === true, `msg-${i}`);
      }
      const panelCheck = await page.evaluate(() => {
        const origMatches = HTMLElement.prototype.matches;
        let popoverChecks = 0;
        HTMLElement.prototype.matches = function patchedMatches(selector) {
          if (selector === ":popover-open") popoverChecks += 1;
          return origMatches.call(this, selector);
        };
        try {
          $("message-list").dispatchEvent(new MouseEvent("pointerdown", { bubbles: true, composed: true }));
        } finally {
          HTMLElement.prototype.matches = origMatches;
        }
        const stats = window.morrowCompactMail?.panelStats?.() || null;
        return { popoverChecks, stats };
      });
      assert.ok(panelCheck.popoverChecks <= 4, `Expected <= 4 managedPanels checks on pointerdown, got ${panelCheck.popoverChecks}`);
      assert.ok(panelCheck.stats && panelCheck.stats.total <= 4 && panelCheck.stats.detached === 0, `Expected bounded connected managedPanels, got ${JSON.stringify(panelCheck.stats)}`);
    }

    if (want("4")) {
      // ---------------------------------------------------------------------
      // Bug 4: refresh() uses "features" key when #rail-shortcuts is active
      // ---------------------------------------------------------------------
      await page.locator("#rail-shortcuts").click();
      await page.waitForFunction(() => state.view === "features" && !$("features-panel").hidden);
      await page.evaluate(() => {
        window.ipcCalls.length = 0;
        $("features-catalog").replaceChildren();
        $("shortcuts-list").replaceChildren();
        $("cli-list").replaceChildren();
      });
      assert.equal(await page.locator("#refresh").isDisabled(), false, "#refresh must be enabled on Features view");
      await page.locator("#refresh").click();
      await page.waitForTimeout(100);
      const featureRefresh = await page.evaluate(() => ({
        view: state.view,
        catalogCount: $("features-catalog").children.length,
        shortcutsCount: $("shortcuts-list").children.length,
        cliCount: $("cli-list").children.length,
        status: $("status").textContent,
        networkCalls: window.ipcCalls.filter(c => c.channel === "mail:listFromNetwork").length,
      }));
      assert.equal(featureRefresh.networkCalls, 0, "Refreshing Features never fires mail:listFromNetwork");
      assert.equal(featureRefresh.view, "features");
      assert.ok(featureRefresh.catalogCount > 0 && featureRefresh.shortcutsCount > 0 && featureRefresh.cliCount > 0, "Features tabs repainted on refresh");
      assert.equal(featureRefresh.status, "Features refreshed.");

      // Accessibility check on Features view
      await page.addScriptTag({ url: "/axe.js" });
      const featuresAxe = await page.evaluate(async () => (
        await axe.run(document.getElementById("features-panel"), { runOnly: { type: "tag", values: ["wcag2a", "wcag2aa"] } })
      ).violations.map(v => v.id));
      assert.deepEqual(featuresAxe, [], "Features panel must have 0 axe violations");
    }

    if (want("3")) {
      // Positive control for Bug 3 inside <dialog id="attachment-preview">
      const pdfBytes = syntheticPdfBytes("Dialog Positive Control");
      await page.evaluate(async bytes => {
        showAttachmentPreviewShell({ filename: "fixture.pdf" }, "pdf", state.email);
        const pages = $("attachment-preview-pages");
        const stage = $("attachment-preview-stage");
        pages.hidden = false;
        const apiPdf = await loadPdfPreview();
        await apiPdf.render({
          data: Uint8Array.from(bytes),
          pages,
          stage,
        });
      }, pdfBytes);
      await page.locator('#attachment-preview .pdf-preview-controls input[type="search"]').focus();
      await page.keyboard.press("Escape");
      await page.waitForFunction(() => $("attachment-preview").open === false);

      // ---------------------------------------------------------------------
      // Bug 3: receipt-pdf-preview.html Escape triggers api.cancel()
      // ---------------------------------------------------------------------
      const receiptPage = await context.newPage();
      receiptPage.setDefaultTimeout(5000);
      receiptPage.on("pageerror", error => errors.push(`receipt pageerror: ${error.message}`));
      receiptPage.on("console", message => {
        if (["error", "warning"].includes(message.type())) {
          errors.push(`receipt console.${message.type()}: ${message.text()}`);
        }
      });
      await receiptPage.addInitScript(bytes => {
        window.__cancelCalls = 0;
        window.receiptPdf = {
          bytes: async () => Uint8Array.from(bytes),
          ready: async () => true,
          save: async () => ({}),
          cancel: async () => { window.__cancelCalls += 1; },
        };
      }, syntheticPdfBytes("Receipt Window PDF"));
      await receiptPage.goto(`${baseUrl}/renderer/receipt-pdf-preview.html`);
      await receiptPage.waitForFunction(() => {
        const save = document.getElementById("save");
        return save && !save.disabled && !!document.querySelector('.pdf-preview-controls input[type="search"]');
      });
      await receiptPage.locator('.pdf-preview-controls input[type="search"]').focus();
      await receiptPage.keyboard.press("Escape");
      assert.equal(await receiptPage.evaluate(() => window.__cancelCalls), 1, "Escape in receipt PDF search box triggers api.cancel()");
      await receiptPage.locator('.pdf-preview-controls button[aria-label="Go to PDF page"]').focus();
      await receiptPage.keyboard.press("Escape");
      assert.equal(await receiptPage.evaluate(() => window.__cancelCalls), 2, "Escape on receipt PDF toolbar button triggers api.cancel()");
    }

    assert.deepEqual(errors, [], `Unexpected browser errors/warnings: ${JSON.stringify(errors)}`);
    console.log("renderer-ux-r4-browser-ok: dialog mid-close race + reentrant close, managedPanels bounded across 20 switches/stars, receipt-pdf-preview Esc cancel, features refresh zero IPC, axe=0");
  } finally {
    await browser.close();
    server.close();
  }
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
