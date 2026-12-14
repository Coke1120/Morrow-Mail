// Synthetic Playwright Chromium regression checks for R6 Wave 1 renderer fixes (8 bugs).
// Usage: MORROW_PLAYWRIGHT_MODULE=/path/to/playwright MORROW_CHROMIUM=/path/to/chrome node scripts/check-renderer-r6-w1-browser.js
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

async function main() {
  const server = http.createServer((req, res) => {
    const pathname = new URL(req.url, "http://127.0.0.1").pathname;
    if (pathname === "/favicon.ico") {
      res.writeHead(204).end();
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

  try {
    const context = await browser.newContext({
      viewport: { width: 1280, height: 860 },
      reducedMotion: "reduce",
    });
    const page = await context.newPage();
    page.setDefaultTimeout(5000);
    const errors = [];
    const external = [];
    page.on("pageerror", error => errors.push(`pageerror: ${error.message}`));
    page.on("console", msg => {
      if (msg.type() !== "error") return;
      const text = msg.text();
      if (text.startsWith("Executing inline event handler violates") && text.endsWith("The action has been blocked.")) return;
      errors.push(`console.error: ${text}`);
    });
    await page.route("**/*", route => {
      const url = new URL(route.request().url());
      if (url.origin === `http://127.0.0.1:${server.address().port}`) return route.continue();
      external.push(route.request().url());
      return route.abort();
    });

    await page.addInitScript(() => {
      window.__timelineEvents = [];
      window.__resolveGenerate = null;
      window.__resolveCancel = null;
      window.morrow = {
        on(channel, fn) {
          if (channel === "timeline:progress") window.__timelineProgress = fn;
          return () => {};
        },
        invoke: async (channel) => {
          if (channel === "timeline:prepare") {
            return {
              success: true,
              data: {
                manifestToken: "tok",
                optionsDigest: "dig",
                allowed: true,
                accounts: ["alpha@fixture.invalid"],
                threads: 1,
                coverage: { selected_message_count: 1, included_message_count: 1, omitted_message_count: 0 },
                limits: { calls: 1, outputTokens: 100, jobMs: 60000, inputBytes: 1000, sourceBytes: 1000 },
              },
            };
          }
          if (channel === "timeline:check" || channel === "timeline:list") {
            return { success: true, data: channel === "timeline:list" ? [] : {} };
          }
          if (channel === "timeline:generate") {
            return new Promise(resolve => { window.__resolveGenerate = resolve; });
          }
          if (channel === "timeline:cancel") {
            return new Promise(resolve => { window.__resolveCancel = resolve; });
          }
          if (channel === "mail:listSignatures" || channel === "mail:listTemplates" || channel === "mail:listSnoozed") {
            return { success: true, data: channel === "mail:listSnoozed" ? { records: [] } : [] };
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
          return { success: true, data: null };
        },
      };
    });

    await page.goto(`${baseUrl}/renderer/index.html`);
    await page.evaluate(() => {
      state.accounts = [
        { id: "alpha", email: "alpha@fixture.invalid", name: "Alpha", platform: "imap", folders: { primary: [], more: [] } },
      ];
      state.accountId = "alpha";
      state.composeMeta = { accountId: "alpha", fromAddress: "alpha@fixture.invalid", fromDisplayName: "Alpha" };
      state.composeSession = 1;
      state.composeInitializing = false;
      state.composePending = false;
      state.composeQueued = false;
      state.composePartialReceipt = false;
      state.composeIdentityError = null;
      state.composeFileJobs = [];
      state.composeAttachments = [];
      state.composeQuote = null;
      state.signatureText = "";
      state.signatureHtml = "";
      state.thread = [];
      state.view = "mail";
      timelineView = window.morrowTimeline?.mount({ api, openDialog, closeDialog });
      wire();
    });

    // Bugs 1, 2, 3: mail-html-sanitizer in real Chromium CSSOM & <template>
    const sanitizerResult = await page.evaluate(() => {
      const s = window.morrowMailSanitizer;
      const host1 = document.createElement("div");
      s.append(host1, '<div style="background-image: url(https://evil.example/track">a</div>', "received", { remoteImages: false });
      const host2 = document.createElement("div");
      s.append(host2, '<div style="background-image: url(\'https://evil.example/track">b</div>', "received", { remoteImages: true });
      const host3 = document.createElement("div");
      s.append(host3, '<div style="background-image: url(data:image/svg+xml;base64,PHN2Zz4=">c</div>', "received", { remoteImages: true });
      const host4 = document.createElement("div");
      s.append(
        host4,
        '<a href="https://evil.example\\@good.example">b1</a>' +
          '<a href="https:///evil.example">b2</a>' +
          '<a href="https://evil.example/&#x01;x">b3</a>' +
          '<img src="https://evil.example\\@good.example" alt="bad">' +
          '<xmp><span title="x</xmp><p style="color:rgb(1, 2, 3)">kept</p>' +
          '<style foo>x{}</style bar="1"><b style="color:rgb(4, 5, 6)">after</b>',
        "received",
        { remoteImages: true },
      );
      return {
        s1: host1.querySelector("div").getAttribute("style"),
        s2: host2.querySelector("div").getAttribute("style"),
        s3: host3.querySelector("div").getAttribute("style"),
        nullHref: s.href("https://evil.example/\u0000x"),
        links: host4.querySelectorAll("a").length,
        imgs: host4.querySelectorAll("img").length,
        pColor: host4.querySelector("p")?.style.getPropertyValue("color"),
        bColor: host4.querySelector("b")?.style.getPropertyValue("color"),
      };
    });
    assert.deepEqual(sanitizerResult, {
      s1: null,
      s2: null,
      s3: null,
      nullHref: "",
      links: 0,
      imgs: 0,
      pColor: "rgb(1, 2, 3)",
      bColor: "rgb(4, 5, 6)",
    });

    // Bug 4: reader-links & reader-find preserve display:inline overflow:hidden (0 clientWidth/clientHeight in Chromium)
    const readerBoxResult = await page.evaluate(async () => {
      const pane = document.createElement("div");
      const controls = document.createElement("div");
      const box = document.createElement("div");
      window.morrowMailSanitizer.append(
        box,
        '<span style="overflow:hidden"><a href="https://example.com/inline" style="overflow:hidden">Inline Visible Link</a></span>' +
          '<div style="overflow:hidden;height:0px"><a href="https://hidden.invalid/clip">Hidden Clipped Link</a></div>',
        "received",
      );
      pane.append(controls, box);
      document.body.append(pane);

      window.morrowReaderLinks.mount(box, () => true, controls);
      controls.querySelector(".reader-links-trigger").click();
      const listedLinks = [...document.querySelectorAll("#reader-links-dialog li code")].map(n => n.textContent);
      window.morrowReaderLinks.clear();

      window.morrowReaderFind.mount(pane, controls, box, () => true);
      controls.querySelector("button").click();
      const input = pane.querySelector("form.reader-find input");
      input.value = "Inline Visible Link";
      input.dispatchEvent(new Event("input", { bubbles: true }));
      await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
      const visibleMatch = pane.querySelector("form.reader-find [role=status]").textContent;

      input.value = "Hidden Clipped Link";
      input.dispatchEvent(new Event("input", { bubbles: true }));
      await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
      const hiddenMatch = pane.querySelector("form.reader-find [role=status]").textContent;

      window.morrowReaderFind.clear();
      pane.remove();
      return { listedLinks, visibleMatch, hiddenMatch };
    });
    assert.deepEqual(readerBoxResult, {
      listedLinks: ["https://example.com/inline"],
      visibleMatch: "1 of 1",
      hiddenMatch: "No matches",
    });

    // Bug 5: timeline open() while cancelling + late generate resolution in real Chromium
    const timelineResult = await page.evaluate(async () => {
      await timelineView.open({ id: "m1", accountId: "alpha", subject: "First" });
      document.getElementById("timeline-form").requestSubmit();
      await new Promise(r => setTimeout(r, 20));
      document.getElementById("timeline-close").click();
      await timelineView.open({ id: "m2", accountId: "alpha", subject: "Second" });
      const whileBlocked = {
        formHidden: document.getElementById("timeline-form").hidden,
        status: document.getElementById("timeline-status").textContent,
      };
      window.__resolveGenerate({ success: true, data: { jobId: "job-c1" } });
      await new Promise(r => setTimeout(r, 20));
      const afterLateGenerate = {
        formHidden: document.getElementById("timeline-form").hidden,
        status: document.getElementById("timeline-status").textContent,
      };
      window.__resolveCancel({ success: true, data: {} });
      await new Promise(r => setTimeout(r, 20));
      const afterCancel = document.getElementById("timeline-status").textContent;
      await window.__timelineProgress({ jobId: "job-c1", phase: "cancelled", code: "timeline-cancelled", calls: 0 });
      document.getElementById("timeline-close").click();
      return { whileBlocked, afterLateGenerate, afterCancel };
    });
    assert.equal(timelineResult.whileBlocked.formHidden, true);
    assert.match(timelineResult.whileBlocked.status, /Cancelling/i);
    assert.equal(timelineResult.afterLateGenerate.formHidden, true);
    assert.doesNotMatch(timelineResult.afterLateGenerate.status, /Starting timeline extraction/);
    assert.match(timelineResult.afterCancel, /Cancellation requested/);

    // Bug 6 & 7: compose-recipient-paste spreadsheet unwrap + compose-bcc-roster IDN Punycode
    const composeResult = await page.evaluate(() => {
      const pasteRes = window.morrowComposeRecipientPaste.parseBatch('"sheet1@example.com, sheet2@example.com"\n', "", "To");
      $("compose-to").value = "sender@fixture.invalid";
      $("compose-bcc").value = "Hans <user@münchen.de>";
      openDialog("compose");
      openComposePreview(null);
      const rosterPanel = $("compose-preview-bcc-roster");
      rosterPanel.open = true;
      $("compose-preview-bcc-roster-input").value = "user@xn--mnchen-3ya.de";
      $("compose-preview-bcc-roster-check").click();
      const bccStatus = $("compose-preview-bcc-roster-status").textContent;
      closeDialog("compose-preview");
      state.composeBaseline = composeSnapshot();
      closeDialog("compose");
      return {
        pasteEmails: pasteRes.valid.map(row => row.email),
        pasteInvalid: pasteRes.invalid.length,
        bccStatus,
      };
    });
    assert.deepEqual(composeResult, {
      pasteEmails: ["sheet1@example.com", "sheet2@example.com"],
      pasteInvalid: 0,
      bccStatus: "Bcc matches the roster.",
    });

    // Bug 8: compose-draft-tools async <dialog>.close() focus guard in real Chromium
    const draftToolsResult = await page.evaluate(async () => {
      const btn1 = document.createElement("button");
      const btn2 = document.createElement("button");
      document.body.append(btn1, btn2);
      const restored = [];
      window.morrowComposeDraftTools.compare(
        { subject: "A", textBody: "1" },
        { subject: "B", textBody: "2" },
        () => { restored.push("r1"); btn1.focus(); },
      );
      window.morrowComposeDraftTools.compare(
        { subject: "C", textBody: "3" },
        { subject: "D", textBody: "4" },
        () => { restored.push("r2"); btn2.focus(); },
      );
      await new Promise(r => setTimeout(r, 40));
      const activeDuringSecond = document.activeElement?.closest("dialog")?.className || "";
      const beforeSecondClose = [...restored];
      window.morrowComposeDraftTools.close();
      await new Promise(r => setTimeout(r, 40));
      const activeAfterSecondClose = document.activeElement === btn2;
      const afterSecondClose = [...restored];
      btn1.remove();
      btn2.remove();
      return { activeDuringSecond, beforeSecondClose, activeAfterSecondClose, afterSecondClose };
    });
    assert.deepEqual(draftToolsResult, {
      activeDuringSecond: "compose-draft-comparison",
      beforeSecondClose: [],
      activeAfterSecondClose: true,
      afterSecondClose: ["r2"],
    });

    assert.deepEqual(errors, [], `Unexpected browser errors: ${JSON.stringify(errors)}`);
    assert.deepEqual(external, [], `Unexpected external requests: ${JSON.stringify(external)}`);
    console.log("renderer-r6-w1-browser-ok (Chromium sanitizer CSS url/URL/rawtext, reader-links & reader-find inline overflow, timeline open/submit race, spreadsheet paste unwrap, bcc-roster IDN, draft-tools async close focus)");
  } finally {
    await browser.close();
    server.close();
  }
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
