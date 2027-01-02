// Real Chromium E2E test against production HTML/CSS/handlers with synthetic loopback state.
// Supply MORROW_PLAYWRIGHT_MODULE and MORROW_CHROMIUM when installed outside this checkout.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");

const { resolveChromiumExecutable } = require("./lib/test-chromium");

function resolvePlaywright() {
  const candidates = [
    process.env.MORROW_PLAYWRIGHT_MODULE,
    "playwright",
  ].filter(Boolean);
  for (const id of candidates) {
    try {
      return require(id);
    } catch { /* try next candidate */ }
  }
  throw new Error("Playwright not found. Set MORROW_PLAYWRIGHT_MODULE.");
}

const pw = resolvePlaywright();
const { chromium } = pw;
const root = path.resolve(__dirname, "..");

const MIME = {
  ".html": "text/html; charset=utf-8",
  ".js": "application/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".svg": "image/svg+xml",
  ".json": "application/json",
};

(async () => {
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, "http://127.0.0.1");
    const rel = url.pathname === "/" ? "renderer/index.html" : url.pathname.replace(/^\/+/, "");
    const file = path.resolve(root, rel);
    if (!file.startsWith(root + path.sep) || !fs.existsSync(file)) {
      res.writeHead(404).end();
      return;
    }
    let body = fs.readFileSync(file);
    if (rel === "renderer/app.js") {
      body = body.toString("utf8").replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
    }
    res.setHeader("Content-Type", MIME[path.extname(file)] || "application/octet-stream");
    res.end(body);
  });

  const executablePath = resolveChromiumExecutable({ playwrightModule: pw });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));

  let browser;
  const errors = [];
  const externalRequests = [];
  try {
    browser = await chromium.launch({
      ...(executablePath ? { executablePath } : {}),
      headless: true,
      args: ["--no-sandbox", "--disable-dev-shm-usage"],
    });
    const page = await browser.newPage({ viewport: { width: 1360, height: 900 }, reducedMotion: "reduce" });
    page.on("pageerror", err => errors.push(err.message));
    page.on("console", msg => {
      if (msg.type() === "error") errors.push(msg.text());
    });
    await page.route("**/*", route => {
      const url = new URL(route.request().url());
      if (url.hostname === "127.0.0.1" && url.port === String(server.address().port)) return route.continue();
      externalRequests.push(route.request().url());
      return route.abort();
    });

    await page.addInitScript(() => {
      window.morrow = {
        on() { return () => {}; },
        invoke: async () => ({ success: true, data: null }),
      };
    });

    const baseUrl = `http://127.0.0.1:${server.address().port}/renderer/index.html`;
    await page.goto(baseUrl);
    await page.waitForFunction(() => typeof wire === "function" && typeof window.morrowSpamBlock === "object");

    await page.evaluate(() => {
      wire();
      window.__ipcCalls = [];
      window.__ruleStore = {
        gm: [
          { id: "gm-gen-1", kind: "general", name: "", match: { from: "receipts@vendor.example" }, actions: { trash: true } },
        ],
        ol: [
          { id: "ol-blk-1", kind: "block_sender", name: "Blocked sender: partner@mistake.example", blockedSender: "partner@mistake.example", match: { from: "partner@mistake.example" }, actions: { moveToId: "ol-junk", markRead: true } },
        ],
        "im-junk": [],
        "im-nojunk": [],
      };
      window.__outlookGranted = false;

      state.accounts = [
        {
          id: "gm", email: "user@gmail.example", platform: "imap", imapSmtpProfile: "gmail", authKind: "oauth2", mailTransport: "gmail_api",
          folders: { primary: [
            { id: "INBOX", name: "Inbox", wellKnownName: "inbox", providerId: "INBOX" },
            { id: "[Gmail]/All Mail", name: "All Mail", wellKnownName: "all", providerId: "__gmail_all__" },
            { id: "Label_Deals", name: "Deals", providerId: "Label_Deals" },
            { id: "SPAM", name: "Spam", wellKnownName: "junkemail", providerId: "SPAM" },
            { id: "SENT", name: "Sent", wellKnownName: "sentitems", providerId: "SENT" },
          ], more: [] },
        },
        {
          id: "ol", email: "user@outlook.example", platform: "imap", imapSmtpProfile: "outlook", authKind: "oauth2", mailTransport: "imap",
          folders: { primary: [
            { id: "INBOX", name: "Inbox", wellKnownName: "inbox" },
            { id: "Junk Email", name: "Junk Email", wellKnownName: "junkemail" },
          ], more: [] },
        },
        {
          id: "im-junk", email: "user@custom.example", platform: "imap", imapSmtpProfile: "custom", authKind: "password", mailTransport: "imap",
          folders: { primary: [
            { id: "INBOX", name: "Inbox", wellKnownName: "inbox" },
            { id: "Junk", name: "Junk", wellKnownName: "junkemail" },
            { id: "Trash", name: "Trash", wellKnownName: "deleteditems" },
          ], more: [] },
        },
        {
          id: "im-nojunk", email: "user@nojunk.example", platform: "imap", imapSmtpProfile: "custom", authKind: "password", mailTransport: "imap",
          folders: { primary: [
            { id: "INBOX", name: "Inbox", wellKnownName: "inbox" },
            { id: "Trash", name: "Trash", wellKnownName: "deleteditems" },
          ], more: [] },
        },
      ];

      window.__fixtureEmails = [
        { id: "msg-gm-1", accountId: "gm", folderId: "Label_Deals", subject: "Cold Pitch", from: "Cold Leads <Promo@ColdLeads.Example>", fromAddress: "Promo@ColdLeads.Example", textBody: "Buy now", unread: true },
        { id: "msg-ol-junk", accountId: "ol", folderId: "Junk Email", folderWellKnownName: "junkemail", subject: "Invoice", from: "partner@mistake.example", fromAddress: "partner@mistake.example", textBody: "Invoice", unread: false },
        { id: "msg-im-nojunk", accountId: "im-nojunk", folderId: "INBOX", subject: "No Junk Test", from: "spam@elsewhere.example", fromAddress: "spam@elsewhere.example", textBody: "Test", unread: false },
      ];
      state.emails = window.__fixtureEmails.slice();

      loadList = async () => { renderList(); };
      state.accountId = "gm";
      state.folderId = "Label_Deals";
      state.email = window.__fixtureEmails[0];
      renderReader(false);

      call = async (channel, payload) => {
        window.__ipcCalls.push({ channel, payload });
        if (channel === "mail:modifyMessageLabels") {
          return { id: payload.emailId, labelIds: payload.addLabelIds || [] };
        }
        if (channel === "mail:moveToFolder") {
          if (payload.accountId === "im-nojunk" && payload.targetWellKnown === "junkemail") {
            const err = new Error(window.morrowSpamBlock.NO_JUNK_FOLDER_MESSAGE);
            err.code = "no_junk_folder";
            throw err;
          }
          return {
            pending: [{ actionId: "act-" + payload.emailId }],
            outcomes: [{ id: payload.emailId, status: "completed", opId: "op-" + payload.emailId }],
            opIds: ["op-" + payload.emailId],
          };
        }
        if (channel === "mail:undoRemoval") {
          const ids = [...(payload.actionIds || []), ...(payload.opIds || [])];
          return { outcomes: ids.map(id => ({ id, kind: "undo", status: "completed" })) };
        }
        if (channel === "mail:listInboxRules") {
          if (payload.accountId === "ol" && !window.__outlookGranted) {
            return { api: false, backend: "microsoft", reason: "scope_missing", message: "Outlook rules need MailboxSettings.ReadWrite.", rules: [], destinations: [], accountId: "ol" };
          }
          const backend = payload.accountId === "gm" ? "gmail" : payload.accountId === "ol" ? "microsoft" : "imap";
          return { api: true, backend, accountId: payload.accountId, rules: window.__ruleStore[payload.accountId] || [], destinations: [] };
        }
        if (channel === "mail:grantRules") {
          if (payload.accountId === "ol") window.__outlookGranted = true;
          return { api: true };
        }
        if (channel === "mail:saveInboxRule") {
          const from = String(payload.rule?.match?.from || "").toLowerCase();
          if (from === "alias-backend@gmail.example") {
            const err = new Error("You cannot block your own email address.");
            err.code = "self_block";
            throw err;
          }
          const id = "rule-" + payload.accountId + "-" + from;
          const list = window.__ruleStore[payload.accountId] || (window.__ruleStore[payload.accountId] = []);
          const existing = list.find(r => r.kind === "block_sender" && r.blockedSender === from);
          if (existing) return { ...existing, deduplicated: true };
          const row = { id, kind: "block_sender", name: "Blocked sender: " + from, blockedSender: from, match: { from }, actions: { trash: true, markRead: true } };
          list.push(row);
          return { ...row, deduplicated: false };
        }
        if (channel === "mail:deleteInboxRule") {
          const list = window.__ruleStore[payload.accountId] || [];
          window.__ruleStore[payload.accountId] = list.filter(r => r.id !== payload.ruleId);
          return { id: payload.ruleId, deleted: true };
        }
        if (channel === "mail:oauthStatus") return { accounts: [] };
        if (channel === "mail:googleOauthStatus") return { ready: true, source: "bundled" };
        return {};
      };
    });

    async function clickReaderAction(action) {
      const btn = page.locator(`#reader button[data-action="${action}"]`);
      if (!(await btn.isVisible())) {
        await page.locator("#compact-reader-more-open").click();
      }
      await btn.click();
    }

    // 1. Reader toolbar 1-click Mark as spam (Gmail): no modal, shows 8s Undo toast, 1-click Undo restores labels
    await clickReaderAction("mark-spam");
    await page.locator("#spam-undo-toast:not([hidden])").waitFor();
    assert.equal(await page.locator("#spam-block-dialog").evaluate(d => d.open), false, "1-click Mark as spam must not open modal");
    assert.equal(await page.locator("#spam-undo-toast [style]").count(), 0, "Undo toast must have 0 inline styles");
    assert.match(await page.locator("#spam-undo-text").textContent(), /Marked as spam/);
    assert.match(await page.locator("#spam-undo-btn").textContent(), /^Undo \([78]s\)$/);

    const gmailCalls = await page.evaluate(() => window.__ipcCalls.slice());
    const labelReq = gmailCalls.find(c => c.channel === "mail:modifyMessageLabels");
    assert.deepEqual(labelReq.payload.addLabelIds, ["SPAM"]);
    assert.deepEqual(labelReq.payload.removeLabelIds, ["INBOX", "Label_Deals"]);

    // Click Undo within 8s -> directly restores Gmail labels without opening #confirm modal
    await page.locator("#spam-undo-btn").click();
    await page.waitForFunction(() => window.__ipcCalls.filter(c => c.channel === "mail:modifyMessageLabels").length === 2);
    assert.equal(await page.locator("#confirm").evaluate(d => d.open), false, "1-click Undo must not open #confirm dialog");
    assert.equal(await page.locator("#spam-undo-toast").isHidden(), true, "Undo toast must hide after Undo completes");
    const undoLabelReq = await page.evaluate(() => window.__ipcCalls.filter(c => c.channel === "mail:modifyMessageLabels")[1]);
    assert.deepEqual(undoLabelReq.payload.addLabelIds, ["INBOX", "Label_Deals"]);
    assert.deepEqual(undoLabelReq.payload.removeLabelIds, ["SPAM"]);

    // 1b. IMAP (with Junk folder) 1-click Mark as spam -> moves to Junk, 1-click Undo uses mail:undoRemoval fast-path;
    // also verify .spam-undo-toast lifts to bottom: 72px when #notice (#undo-send) is visible
    await page.evaluate(() => {
      state.accountId = "im-junk";
      state.folderId = "INBOX";
      state.email = { id: "msg-im-junk-1", accountId: "im-junk", folderId: "INBOX", subject: "Junk Promo", from: "bulk@promo.example", fromAddress: "bulk@promo.example", textBody: "Promo", unread: false };
      renderReader(false);
    });
    await clickReaderAction("mark-spam");
    await page.locator("#spam-undo-toast:not([hidden])").waitFor();
    assert.equal(await page.locator("#spam-block-dialog").evaluate(d => d.open), false);

    const toastBottomWhenNoticeVisible = await page.evaluate(() => {
      const notice = document.getElementById("notice");
      const undoSend = document.getElementById("undo-send");
      notice.classList.remove("is-dismissing");
      undoSend.hidden = false;
      const lifted = getComputedStyle(document.getElementById("spam-undo-toast")).bottom;
      undoSend.hidden = true;
      document.getElementById("status").textContent = "";
      const base = getComputedStyle(document.getElementById("spam-undo-toast")).bottom;
      return { lifted, base };
    });
    assert.equal(toastBottomWhenNoticeVisible.lifted, "72px", ".spam-undo-toast must lift to 72px when #notice is visible");
    assert.equal(toastBottomWhenNoticeVisible.base, "16px", ".spam-undo-toast must sit at 16px when #notice is hidden");

    await page.locator("#spam-undo-btn").click();
    await page.waitForFunction(() => window.__ipcCalls.some(c => c.channel === "mail:undoRemoval"));
    const imJunkMoves = await page.evaluate(() => window.__ipcCalls.filter(c => c.channel === "mail:moveToFolder" && c.payload.accountId === "im-junk"));
    assert.equal(imJunkMoves.length, 1);
    assert.equal(imJunkMoves[0].payload.targetFolderId, "Junk");
    assert.equal(imJunkMoves[0].payload.targetWellKnown, "junkemail");
    const imJunkUndo = await page.evaluate(() => window.__ipcCalls.find(c => c.channel === "mail:undoRemoval"));
    assert.deepEqual(imJunkUndo.payload.actionIds, ["act-msg-im-junk-1"]);
    assert.equal(await page.locator("#spam-undo-toast").isHidden(), true);

    // 1c. Undo toast timeout expiry auto-hides toast and prevents late restore
    const callsBeforeExpire = await page.evaluate(() => window.__ipcCalls.length);
    await page.evaluate(() => window.morrowSpamBlock.markAsSpamImmediate(
      { id: "msg-gm-expire", accountId: "gm", folderId: "INBOX", fromAddress: "expire@cold.example" },
      { undoTimeoutMs: 120 }
    ));
    await page.locator("#spam-undo-toast:not([hidden])").waitFor();
    await page.waitForFunction(() => document.getElementById("spam-undo-toast").hidden === true, null, { timeout: 2000 });
    assert.equal(await page.evaluate(() => window.morrowSpamBlock.getSpamUndoState().active), false);
    assert.equal(await page.evaluate(() => window.__ipcCalls.length), callsBeforeExpire + 1);

    // 1d. Block sender… remains an explicit dialog (saving Gmail server filter for promo@coldleads.example)
    await page.evaluate(() => {
      state.accountId = "gm";
      state.folderId = "Label_Deals";
      state.email = window.__fixtureEmails[0];
      window.morrowSpamBlock.openBlockSenderFromMessage(state.email);
    });
    await page.locator("#spam-block-dialog[open]").waitFor();
    assert.match(await page.locator("#spam-block-preview-address").textContent(), /promo@coldleads\.example/);
    assert.match(await page.locator("#spam-block-preview-scope").textContent(), /Server filter · Moves to Trash/);
    await page.locator("#spam-block-confirm").click();
    await page.waitForFunction(() => !document.getElementById("spam-block-dialog").open);
    const saveReq = await page.evaluate(() => window.__ipcCalls.find(c => c.channel === "mail:saveInboxRule"));
    assert.equal(saveReq.payload.rule.kind, "block_sender");
    assert.equal(saveReq.payload.rule.match.from, "promo@coldleads.example");

    // 2. Outlook Not spam from Junk Email folder
    await page.evaluate(() => {
      state.accountId = "ol";
      state.folderId = "Junk Email";
      state.email = window.__fixtureEmails[1];
      renderReader(false);
    });
    await clickReaderAction("not-spam");
    await page.waitForFunction(() => window.__ipcCalls.some(c => c.channel === "mail:moveToFolder" && c.payload.accountId === "ol"));
    const olMove = await page.evaluate(() => window.__ipcCalls.find(c => c.channel === "mail:moveToFolder" && c.payload.accountId === "ol"));
    assert.equal(olMove.payload.targetFolderId, "INBOX");
    assert.equal(olMove.payload.targetWellKnown, "inbox");

    // 3. IMAP missing Junk folder non-destructive error notice (1-click, no modal, no Undo toast, never deletes)
    await page.evaluate(() => {
      state.accountId = "im-nojunk";
      state.folderId = "INBOX";
      state.email = window.__fixtureEmails[2];
      renderReader(false);
    });
    await clickReaderAction("mark-spam");
    await page.waitForFunction(() => /no Spam or Junk folder/.test(document.getElementById("status").textContent || ""));
    assert.equal(await page.locator("#spam-block-dialog").evaluate(d => d.open), false);
    assert.equal(await page.locator("#spam-undo-toast").isHidden(), true);
    assert.equal(await page.evaluate(() => window.__ipcCalls.some(c => c.channel === "mail:delete")), false);

    // 3b. Explicit spam dialog moveError with Also block checked must surface moveError and never claim missing Junk folder
    await page.evaluate(() => {
      state.accountId = "gm";
      state.folderId = "Label_Deals";
      state.email = { ...window.__fixtureEmails[0], id: "msg-gm-err", fromAddress: "err@coldleads.example" };
      const origCall = call;
      window.__failNextGmailMove = true;
      call = async (channel, payload) => {
        if (window.__failNextGmailMove && channel === "mail:modifyMessageLabels") {
          window.__failNextGmailMove = false;
          throw new Error("Transient Gmail move failure");
        }
        return origCall(channel, payload);
      };
      renderReader(false);
      window.morrowSpamBlock.openMarkAsSpamDialog(state.email);
    });
    await page.locator("#spam-block-dialog[open]").waitFor();
    await page.locator("#spam-block-also").check();
    await page.locator("#spam-block-confirm").click();
    await page.waitForFunction(() => /Transient Gmail move failure/.test(document.getElementById("spam-block-status").textContent || ""));
    assert.equal(await page.locator("#spam-block-dialog").evaluate(d => d.open), true);
    assert.equal(/no Spam or Junk folder/.test(await page.locator("#spam-block-status").textContent()), false);
    await page.locator("#spam-block-cancel").click();
    await page.evaluate(() => {
      window.__ruleStore.gm = window.__ruleStore.gm.filter(r => r.blockedSender !== "err@coldleads.example");
    });

    // 3c. Normal motion: busy Escape does not bypass lock, and stale async resolve does not close reopened session
    const motionPage = await browser.newPage({ viewport: { width: 1360, height: 900 }, reducedMotion: "no-preference" });
    motionPage.on("pageerror", err => errors.push(err.message));
    motionPage.on("console", msg => { if (msg.type() === "error") errors.push(msg.text()); });
    await motionPage.route("**/*", route => {
      const url = new URL(route.request().url());
      if (url.hostname === "127.0.0.1" && url.port === String(server.address().port)) return route.continue();
      externalRequests.push(route.request().url());
      return route.abort();
    });
    await motionPage.addInitScript(() => {
      window.morrow = { on() { return () => {}; }, invoke: async () => ({ success: true, data: null }) };
    });
    await motionPage.goto(baseUrl);
    await motionPage.waitForFunction(() => typeof wire === "function" && typeof window.morrowSpamBlock === "object");
    await motionPage.evaluate(() => {
      wire();
      state.accounts = [{
        id: "gm", email: "user@gmail.example", platform: "imap", imapSmtpProfile: "gmail", authKind: "oauth2", mailTransport: "gmail_api",
        folders: { primary: [
          { id: "INBOX", name: "Inbox", wellKnownName: "inbox", providerId: "INBOX" },
          { id: "SPAM", name: "Spam", wellKnownName: "junkemail", providerId: "SPAM" },
        ], more: [] },
      }];
      state.accountId = "gm";
      state.folderId = "INBOX";
      loadList = async () => {};
      renderReader = () => {};
      window.__resolveSlowMove = null;
      call = (channel, payload) => {
        if (channel === "mail:modifyMessageLabels") {
          return new Promise(resolve => { window.__resolveSlowMove = () => resolve({ id: payload.emailId, labelIds: ["SPAM"] }); });
        }
        return Promise.resolve({});
      };
      window.morrowSpamBlock.openMarkAsSpamDialog({ id: "slow-1", accountId: "gm", folderId: "INBOX", fromAddress: "slow1@cold.example" });
    });
    await motionPage.locator("#spam-block-dialog[open]").waitFor();
    await motionPage.locator("#spam-block-confirm").click();
    await motionPage.waitForFunction(() => document.getElementById("spam-block-confirm").disabled === true);
    await motionPage.keyboard.press("Escape");
    await motionPage.waitForTimeout(260);
    assert.equal(await motionPage.locator("#spam-block-dialog").evaluate(d => d.open), true, "busy Escape must not close dialog even with motion enabled");
    await motionPage.evaluate(() => {
      document.getElementById("spam-block-dialog").close();
      window.morrowSpamBlock.openMarkAsSpamDialog({ id: "slow-2", accountId: "gm", folderId: "INBOX", fromAddress: "slow2@cold.example" });
    });
    await motionPage.locator("#spam-block-dialog[open]").waitFor();
    await motionPage.evaluate(() => { window.__resolveSlowMove(); });
    await motionPage.waitForTimeout(80);
    assert.equal(await motionPage.locator("#spam-block-dialog").evaluate(d => d.open), true, "stale s1 completion must not close s2");
    assert.match(await motionPage.locator("#spam-block-also-label").textContent(), /slow2@cold\.example/);
    await motionPage.close();

    // 4. Settings -> Accounts -> Blocked Senders (non-blocking grant, search, manual add, self_block, Unblock, Automation isolation)
    await page.evaluate(() => { openSettings(); revealSettingsFold("mailbox"); });
    await page.locator("#blocked-senders-open").click();
    await page.locator("#brain-blocked:not([hidden])").waitFor();
    await page.waitForFunction(() => document.querySelectorAll("#blocked-senders-list .blocked-sender-row").length === 1);

    // Outlook grant prompt is non-blocking and clicking it reveals Outlook blocked sender
    assert.equal(await page.locator("#blocked-senders-grants").isVisible(), true);
    await page.locator('#blocked-senders-grants button').click();
    await page.waitForFunction(() => document.querySelectorAll("#blocked-senders-list .blocked-sender-row").length === 2);
    assert.equal(await page.locator("#blocked-senders-list").textContent().then(t => t.includes("receipts@vendor.example")), false);

    // Search filters rows
    await page.locator("#blocked-senders-search").fill("partner");
    assert.equal(await page.locator("#blocked-senders-list .blocked-sender-row").count(), 1);
    await page.locator("#blocked-senders-search").fill("");
    assert.equal(await page.locator("#blocked-senders-list .blocked-sender-row").count(), 2);

    // Client self-block guard
    await page.locator("#blocked-sender-add-account").selectOption("im-junk");
    await page.locator("#blocked-sender-add-email").fill("USER@GMAIL.EXAMPLE");
    await page.locator("#blocked-sender-add-submit").click();
    assert.match(await page.locator("#blocked-senders-status").textContent(), /cannot block your own email address/);

    // Backend self_block error surfaced cleanly
    await page.locator("#blocked-sender-add-account").selectOption("gm");
    await page.locator("#blocked-sender-add-email").fill("alias-backend@gmail.example");
    await page.locator("#blocked-sender-add-submit").click();
    await page.locator("#spam-block-dialog[open]").waitFor();
    await page.locator("#spam-block-confirm").click();
    await page.waitForFunction(() => /cannot block your own email address/.test(document.getElementById("spam-block-status").textContent || ""));
    await page.locator("#spam-block-cancel").click();

    // Valid manual add on IMAP (shows Local on-sync rule preview) -> appears in list
    await page.locator("#blocked-sender-add-account").selectOption("im-junk");
    await page.locator("#blocked-sender-add-email").fill("Noisy@Dir.Example");
    await page.locator("#blocked-sender-add-submit").click();
    await page.locator("#spam-block-dialog[open]").waitFor();
    assert.match(await page.locator("#spam-block-preview-address").textContent(), /noisy@dir\.example/);
    assert.match(await page.locator("#spam-block-preview-scope").textContent(), /Local on-sync rule · Moves to Junk & marks read/);
    await page.locator("#spam-block-confirm").click();
    await page.waitForFunction(() => document.querySelectorAll("#blocked-senders-list .blocked-sender-row").length === 3);

    // One-click Unblock removes only target rule
    const partnerRow = page.locator('#blocked-senders-list .blocked-sender-row', { hasText: 'partner@mistake.example' });
    await partnerRow.locator('button[data-action="unblock"]').click();
    await page.waitForFunction(() => document.querySelectorAll("#blocked-senders-list .blocked-sender-row").length === 2);
    assert.equal(await page.evaluate(() => window.__ruleStore.gm.some(r => r.id === "gm-gen-1")), true, "general rule must survive");

    // Automation tab shows Blocked sender badge & Manage in Blocked Senders without Edit
    await page.locator("#brain-tab-rules").click();
    await page.locator("#inbox-rules-account").selectOption("gm");
    await page.waitForFunction(() => document.querySelectorAll("#inbox-rules-list .inbox-rule-row").length === 2);
    const blockedAutomationRow = page.locator("#inbox-rules-list .inbox-rule-row", { hasText: "promo@coldleads.example" });
    assert.equal(await blockedAutomationRow.locator(".rule-kind-badge").textContent(), "Blocked sender");
    assert.equal(await blockedAutomationRow.locator('button:text-is("Edit")').count(), 0);
    await blockedAutomationRow.locator('button:text-is("Manage in Blocked Senders")').click();
    await page.locator("#brain-blocked:not([hidden])").waitFor();

    assert.deepEqual(errors, [], `Browser errors: ${errors.join("; ")}`);
    assert.deepEqual(externalRequests, [], `External network blocked: ${externalRequests.join(", ")}`);
    console.log("spam-block-browser-ok");
  } finally {
    if (browser) await browser.close();
    server.close();
  }
})();
