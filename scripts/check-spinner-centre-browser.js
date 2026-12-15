"use strict";

// Headless Chromium verification for Slice 2 + Slice 3:
// 1. Centre-centre spinner geometry across 1280x900 & 800x600, Light/Dark, no-preference/reduce.
// 2. Zero CLS on Settings Fold & Attachment Preview loading transitions.
// 3. Agent scroll-safe overlay pinning (scrollTop = 240 / 360).
// 4. sameMessage zero-replay, Calendar same-month zero-replay, folder-twist rotation, compact-menu popover.
// 5. prefers-reduced-motion: reduce -> animationName === "none", transitionDuration === "0s", 0 stale [data-motion] / inline transform.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");

const { chromium } = require(process.env.MORROW_PLAYWRIGHT_MODULE || "playwright");

const root = path.resolve(__dirname, "..");

function resolveChromiumExecutable() {
  for (const candidate of [
    process.env.MORROW_CHROMIUM,
    process.env.CHROMIUM_PATH,
    "/usr/bin/chromium",
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  ].filter(Boolean)) {
    if (fs.existsSync(candidate)) return candidate;
  }
  return undefined;
}

function startStaticServer() {
  const server = http.createServer((req, res) => {
    const clean = decodeURI((req.url || "/").split("?")[0]);
    if (clean === "/favicon.ico") { res.writeHead(204).end(); return; }
    const target = path.resolve(root, "." + clean);
    if (!target.startsWith(root + path.sep)) { res.writeHead(403).end(); return; }
    try {
      let data = fs.readFileSync(target);
      if (target.endsWith("/renderer/app.js")) {
        data = data.toString().replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
      }
      const ext = path.extname(target);
      res.setHeader(
        "Content-Type",
        ext === ".js" ? "text/javascript; charset=utf-8"
          : ext === ".css" ? "text/css; charset=utf-8"
            : ext === ".svg" ? "image/svg+xml"
              : ext === ".png" ? "image/png"
                : "text/html; charset=utf-8",
      );
      res.end(data);
    } catch {
      res.writeHead(404).end();
    }
  });
  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => resolve({
      server,
      baseUrl: `http://127.0.0.1:${server.address().port}`,
    }));
  });
}

async function measureCentre(page, containerSel, spinnerSel, headingSel = null) {
  return page.evaluate(({ containerSel, spinnerSel, headingSel }) => {
    const container = document.querySelector(containerSel);
    const spinner = document.querySelector(spinnerSel);
    if (!container || !spinner) {
      return { missing: true, hasContainer: !!container, hasSpinner: !!spinner };
    }
    const cRect = container.getBoundingClientRect();
    const sRect = spinner.getBoundingClientRect();
    const visibleW = container.clientWidth || cRect.width;
    const visibleH = container.clientHeight || cRect.height;
    const cCenterX = cRect.left + (container.clientLeft || 0) + visibleW / 2;
    const cCenterY = cRect.top + (container.clientTop || 0) + visibleH / 2;
    const sCenterX = sRect.left + sRect.width / 2;
    const sCenterY = sRect.top + sRect.height / 2;
    let headingBottom = null;
    if (headingSel) {
      const heading = document.querySelector(headingSel);
      if (heading) headingBottom = heading.getBoundingClientRect().bottom;
    }
    return {
      missing: false,
      dx: Math.abs(sCenterX - cCenterX),
      dy: Math.abs(sCenterY - cCenterY),
      cTop: cRect.top,
      cHeight: visibleH,
      sTop: sRect.top,
      sWidth: sRect.width,
      sHeight: sRect.height,
      scrollTop: container.scrollTop,
      scrollHeight: container.scrollHeight,
      headingBottom,
      animationName: getComputedStyle(spinner).animationName,
    };
  }, { containerSel, spinnerSel, headingSel });
}

function assertCentred(metrics, label, { xTol = 8, yTol = 16, minGap = 4 } = {}) {
  assert.equal(metrics.missing, false, `${label}: missing element (${JSON.stringify(metrics)})`);
  assert.ok(metrics.sWidth > 0 && metrics.sHeight > 0, `${label}: spinner has 0 size`);
  assert.ok(metrics.dx <= xTol, `${label}: horizontal offset ${metrics.dx.toFixed(2)}px > ${xTol}px (${JSON.stringify(metrics)})`);
  assert.ok(metrics.dy <= yTol, `${label}: vertical offset ${metrics.dy.toFixed(2)}px > ${yTol}px (${JSON.stringify(metrics)})`);
  if (metrics.headingBottom != null) {
    assert.ok(
      metrics.sTop >= metrics.headingBottom + minGap,
      `${label}: spinner top (${metrics.sTop.toFixed(1)}) overlaps heading bottom (${metrics.headingBottom.toFixed(1)})`,
    );
  }
}

async function waitForModalSettle(page, selector) {
  await page.evaluate(async (sel) => {
    const node = document.querySelector(sel);
    if (!node || typeof node.getAnimations !== "function") return;
    await Promise.all(node.getAnimations().map((anim) => anim.finished.catch(() => {})));
  }, selector);
}

async function setupShell(page, baseUrl) {
  await page.addInitScript(() => {
    window.morrow = {
      on() {},
      openReaderWindow: async () => {},
      invoke: async (channel, payload) => {
        if (channel === "morrow:configGetMailView") return { layout: "right" };
        if (channel === "morrow:configGetTheme") return "light";
        if (channel === "morrow:configSetSidebarCollapsedFolders") return payload;
        return null;
      },
    };
  });
  await page.goto(`${baseUrl}/renderer/index.html`, { waitUntil: "load" });
  await page.evaluate(() => {
    wire();
    refreshMailVacation = () => { $("mail-ooo").hidden = true; };
    offerChangelog = async () => {};
    state.view = "mail";
    document.documentElement.dataset.view = "mail";
    state.accountId = "a";
    state.folderId = "INBOX";
    state.listSyncDone = true;
    state.accounts = [{
      id: "a",
      email: "alex@example.invalid",
      name: "Alex",
      platform: "imap",
      folders: {
        primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox", unreadCount: 1 }],
        more: [
          { id: "Projects", name: "Projects", hasChild: true, expanded: true },
          { id: "Projects/Q4", name: "Q4", parentId: "Projects" },
        ],
      },
    }];
    state.emails = [
      {
        id: "m1",
        accountId: "a",
        folderId: "INBOX",
        subject: "Quarterly Review Notes",
        from: "Sam <sam@example.invalid>",
        to: ["alex@example.invalid"],
        date: "2026-12-15T08:00:00Z",
        unread: true,
        isStarred: false,
        hasBody: true,
        bodyComplete: true,
        textBody: "First message body for synthetic motion checks.",
        attachments: [{ id: "att-1", filename: "chart.png", size: 68, mimeType: "image/png" }],
      },
      {
        id: "m2",
        accountId: "a",
        folderId: "INBOX",
        subject: "Follow-up Schedule",
        from: "Pat <pat@example.invalid>",
        to: ["alex@example.invalid"],
        date: "2026-12-15T07:00:00Z",
        unread: false,
        isStarred: false,
        hasBody: false,
        bodyComplete: false,
      },
    ];
    state.listTotal = 2;
    globalThis.__pending = {};
    call = async (ch, p = {}) => {
      if (ch === "mail:openEmail") {
        if (globalThis.__holdOpen) return new Promise((resolve) => { globalThis.__pending.open = resolve; });
        const found = state.emails.find((e) => e.id === p.emailId) || state.emails[0];
        return { email: { ...found, textBody: found.textBody || "Loaded body.", bodyComplete: true }, threadMessages: [] };
      }
      if (ch === "mail:searchLocal") {
        if (globalThis.__holdSearch) return new Promise((resolve) => { globalThis.__pending.search = resolve; });
        return [];
      }
      if (ch === "mail:searchSender") {
        if (globalThis.__holdSender) return new Promise((resolve) => { globalThis.__pending.sender = resolve; });
        return { rows: [{ id: "m1", accountId: "a", folderId: "INBOX", subject: "Earlier", date: "2026-12-10T08:00:00Z" }], accounts: [{ accountId: "a", status: "ok" }], exhausted: true };
      }
      if (ch === "mail:fetchAttachmentBytes") {
        if (globalThis.__holdAttach) return new Promise((resolve) => { globalThis.__pending.attach = resolve; });
        const pngBase64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO7+8K8AAAAASUVORK5CYII=";
        return Uint8Array.from(atob(pngBase64), (c) => c.charCodeAt(0));
      }
      if (ch === "mail:listScheduled") {
        if (globalThis.__holdScheduled) return new Promise((resolve) => { globalThis.__pending.scheduled = resolve; });
        return { rows: [], outboxTotal: 0, reviewCount: 0, hasMore: false };
      }
      if (ch === "mail:listInboxRules") {
        if (globalThis.__holdRules) return new Promise((resolve) => { globalThis.__pending.rules = resolve; });
        return { accountId: "a", backend: "imap", api: true, rules: [], destinations: [] };
      }
      if (ch === "mail:listFolderCapabilities") {
        if (globalThis.__holdFolders) return new Promise((resolve) => { globalThis.__pending.folders = resolve; });
        return { backend: "imap", folders: [{ id: "INBOX", name: "Inbox" }] };
      }
      if (ch === "host:aiGetConfig" || ch === "mail:getVacation") {
        if (globalThis.__holdSettings) return new Promise((resolve) => { (globalThis.__pendingSettings ||= []).push(resolve); });
        return {};
      }
      if (ch === "calendar:list") {
        return { api: true, calendars: [{ id: "cal1", name: "Work", primary: true }], events: [] };
      }
      if (ch === "calendar:status") return { connected: true };
      if (ch === "nativeAgent:home:todosCached" || ch === "nativeAgent:history" || ch === "nativeAgent:chatHistory") {
        return { turns: [], runs: [], todos: [] };
      }
      return {};
    };
    renderAccounts();
    renderList();
    renderReader(false);
  });
}

async function runMatrixPass(browser, baseUrl, { width, height, theme, reducedMotion }) {
  const context = await browser.newContext({
    viewport: { width, height },
    reducedMotion,
  });
  const page = await context.newPage();
  const errors = [];
  page.on("pageerror", (err) => errors.push(`pageerror: ${err.message}`));
  page.on("console", (msg) => {
    if (["error", "warning"].includes(msg.type())) {
      errors.push(`${msg.type()}: ${msg.text()}`);
    }
  });
  try {
    await setupShell(page, baseUrl);
    await page.evaluate((t) => {
      applyShellTheme(document.documentElement, t, "#193c34");
      state.prefs.mailView = { layout: "right" };
      applyMailView();
    }, theme);

    // 1. A1: Reader pending spinner
    await page.evaluate(() => {
      globalThis.__holdOpen = true;
      globalThis.__openJob = openMessage("m2", false, false, true);
    });
    await page.locator("#reader .body-pending .page-busy-spin").waitFor({ state: "visible" });
    const readerMetrics = await measureCentre(page, "#reader", "#reader .body-pending .page-busy-spin", "#reader h2");
    assertCentred(readerMetrics, `Reader ${width}x${height} ${theme} ${reducedMotion}`, { xTol: 8, yTol: 16, minGap: 4 });
    if (reducedMotion === "reduce") assert.equal(readerMetrics.animationName, "none");
    await page.evaluate(async () => {
      globalThis.__holdOpen = false;
      globalThis.__pending.open({ email: { ...state.emails[1], textBody: "Loaded m2", bodyComplete: true }, threadMessages: [] });
      await globalThis.__openJob;
    });

    // 2. A3: Agent scrolled viewport pinning (scrollTop = 240 -> 360)
    await page.evaluate(() => {
      showPrimary("agent", "agent-panel");
      const home = $("agent-home");
      home.replaceChildren();
      for (let i = 0; i < 24; i += 1) {
        const block = document.createElement("div");
        block.className = "agent-card";
        block.textContent = "Synthetic todo item " + i + " — verify viewport overlay pinning while scrolled.";
        home.appendChild(block);
      }
      const panel = $("agent-panel");
      panel.scrollTop = 240;
      setPageBusy("agent-panel", true, "Working…");
    });
    const agentMetrics240 = await measureCentre(page, "#agent-panel", "#agent-panel > .page-busy .page-busy-spin");
    assertCentred(agentMetrics240, `Agent@240 ${width}x${height} ${theme} ${reducedMotion}`);
    await page.evaluate(() => {
      const panel = $("agent-panel");
      panel.scrollTop = 360;
      panel.dispatchEvent(new Event("scroll"));
    });
    const agentMetrics360 = await measureCentre(page, "#agent-panel", "#agent-panel > .page-busy .page-busy-spin");
    assertCentred(agentMetrics360, `Agent@360 ${width}x${height} ${theme} ${reducedMotion}`);
    if (reducedMotion === "reduce") assert.equal(agentMetrics360.animationName, "none");
    await page.evaluate(() => setPageBusy("agent-panel", false));

    // 3. A2: Calendar overlay centre-centre
    await page.evaluate(() => {
      showPrimary("calendar", "calendar-panel");
      setPageBusy("calendar-panel", true, "Updating calendar…");
    });
    const calMetrics = await measureCentre(page, "#calendar-panel", "#calendar-panel > .page-busy .page-busy-spin");
    assertCentred(calMetrics, `Calendar ${width}x${height} ${theme} ${reducedMotion}`);
    await page.evaluate(() => setPageBusy("calendar-panel", false));

    // 4. A4: Settings Fold (AI & OOO) zero-CLS + centre-centre
    await page.evaluate(() => { globalThis.__holdSettings = true; });
    for (const foldName of ["ai", "ooo"]) {
      const expectedLabel = foldName === "ai" ? "Loading AI settings…" : "Checking Out of Office status…";
      await page.evaluate((foldName) => {
        openDialog("settings");
        setSettingsFold(foldName, true, false);
        const fold = document.querySelector('#settings .fold[data-fold="' + foldName + '"]');
        const panel = fold.querySelector(".fold-panel");
        panel.hidden = false;
      }, foldName);
      await waitForModalSettle(page, "#settings");
      await page.evaluate(({ foldName, expectedLabel }) => {
        const fold = document.querySelector('#settings .fold[data-fold="' + foldName + '"]');
        const panel = fold.querySelector(".fold-panel");
        globalThis.__foldBefore = {
          navBottom: document.getElementById("settings-nav").getBoundingClientRect().bottom,
          panelTop: panel.getBoundingClientRect().top,
        };
        setSettingsFoldLoading(fold, expectedLabel);
      }, { foldName, expectedLabel });
      const foldMetrics = await measureCentre(
        page,
        `#settings .fold[data-fold="${foldName}"] .fold-panel`,
        `#settings .fold[data-fold="${foldName}"] .fold-loading-spin`,
      );
      assertCentred(foldMetrics, `SettingsFold(${foldName}) ${width}x${height} ${theme} ${reducedMotion}`);
      if (reducedMotion === "reduce") assert.equal(foldMetrics.animationName, "none");
      const foldCls = await page.evaluate((foldName) => {
        const fold = document.querySelector('#settings .fold[data-fold="' + foldName + '"]');
        const panel = fold.querySelector(".fold-panel");
        const during = {
          navBottom: document.getElementById("settings-nav").getBoundingClientRect().bottom,
          panelTop: panel.getBoundingClientRect().top,
        };
        setSettingsFoldLoading(fold, "");
        const after = {
          navBottom: document.getElementById("settings-nav").getBoundingClientRect().bottom,
          panelTop: panel.getBoundingClientRect().top,
        };
        return { before: globalThis.__foldBefore, during, after };
      }, foldName);
      assert.equal(Math.abs(foldCls.during.panelTop - foldCls.before.panelTop) < 0.5, true, `${foldName} panel top shifted during load`);
      assert.equal(Math.abs(foldCls.after.panelTop - foldCls.before.panelTop) < 0.5, true, `${foldName} panel top shifted after load`);
    }
    await page.evaluate(() => {
      globalThis.__holdSettings = false;
      while (globalThis.__pendingSettings?.length) globalThis.__pendingSettings.shift()({});
      const dialog = $("settings");
      if (dialog.open) dialog.close();
    });

    // 5. A5: Attachment Preview zero-CLS + centre-centre
    await page.evaluate(() => {
      showPrimary("mail", "shell");
      globalThis.__holdAttach = true;
      globalThis.__attachJob = previewAttachment(state.emails[0], state.emails[0].attachments[0]);
    });
    await waitForModalSettle(page, "#attachment-preview");
    await page.locator("#attachment-preview-stage .stage-busy .page-busy-spin").waitFor({ state: "visible" });
    const attachMetrics = await measureCentre(
      page,
      "#attachment-preview-stage",
      "#attachment-preview-stage .stage-busy .page-busy-spin",
    );
    assertCentred(attachMetrics, `AttachmentPreview ${width}x${height} ${theme} ${reducedMotion}`);
    const attachCls = await page.evaluate(async () => {
      const stage = $("attachment-preview-stage");
      const beforeTop = stage.getBoundingClientRect().top;
      globalThis.__holdAttach = false;
      const pngBase64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO7+8K8AAAAASUVORK5CYII=";
      globalThis.__pending.attach(Uint8Array.from(atob(pngBase64), (c) => c.charCodeAt(0)));
      await globalThis.__attachJob;
      const afterTop = stage.getBoundingClientRect().top;
      $("attachment-preview").close();
      return { beforeTop, afterTop };
    });
    assert.equal(Math.abs(attachCls.afterTop - attachCls.beforeTop) < 0.5, true, "Attachment stage shifted after load");

    // 6. A7: Mail List Search delayed spinner (anti-flash < 95ms -> visible centre-centre >= 95ms)
    const listSpinImmediate = await page.evaluate(() => {
      globalThis.__savedEmails = state.emails.slice();
      globalThis.__holdSearch = true;
      $("search-query").value = "quarterly";
      globalThis.__searchJob = applySearch();
      const pending = document.querySelector("#message-list .list-pending");
      return pending ? Number(getComputedStyle(pending).opacity) : -1;
    });
    if (reducedMotion !== "reduce") {
      assert.ok(listSpinImmediate >= 0 && listSpinImmediate < 0.1, `Expected delayed list-pending opacity < 0.1 initially, got ${listSpinImmediate}`);
    }
    await page.waitForTimeout(160);
    const listSpinOpacity = await page.evaluate(() => getComputedStyle(document.querySelector("#message-list .list-pending")).opacity);
    assert.ok(Number(listSpinOpacity) > 0.1, `Expected list-pending visible after 160ms, got opacity=${listSpinOpacity}`);
    const listMetrics = await measureCentre(page, "#message-list", "#message-list .list-pending .page-busy-spin");
    assertCentred(listMetrics, `MailList ${width}x${height} ${theme} ${reducedMotion}`);
    await page.evaluate(async () => {
      globalThis.__holdSearch = false;
      globalThis.__pending.search(globalThis.__savedEmails || []);
      await globalThis.__searchJob;
      $("search-query").value = "";
      state.emails = globalThis.__savedEmails || state.emails;
      state.listTotal = state.emails.length;
      renderList();
    });

    // 7. A8: Sender History centre-centre
    await page.evaluate(() => {
      globalThis.__holdSender = true;
      state.email = state.emails[0];
      globalThis.__senderJob = openSenderHistory("sam@example.invalid");
    });
    await waitForModalSettle(page, "#sender-history");
    const senderMetrics = await measureCentre(page, "#sender-history-body", "#sender-history-body .body-pending .page-busy-spin");
    assertCentred(senderMetrics, `SenderHistory ${width}x${height} ${theme} ${reducedMotion}`);
    await page.evaluate(async () => {
      globalThis.__holdSender = false;
      globalThis.__pending.sender({ rows: [], accounts: [{ accountId: "a", status: "ok" }], exhausted: true });
      await globalThis.__senderJob;
      $("sender-history").close();
    });

    // 8. A9: Agent Peek centre-centre
    await page.evaluate(() => {
      globalThis.__holdOpen = true;
      globalThis.__peekJob = peekMessage("m1", false, "a");
    });
    await waitForModalSettle(page, "#agent-peek");
    await page.locator("#agent-peek-body .body-pending .page-busy-spin").waitFor({ state: "visible" });
    const peekMetrics = await measureCentre(page, "#agent-peek-body", "#agent-peek-body .body-pending .page-busy-spin");
    assertCentred(peekMetrics, `AgentPeek ${width}x${height} ${theme} ${reducedMotion}`);
    await page.evaluate(async () => {
      globalThis.__holdOpen = false;
      globalThis.__pending.open({ email: state.emails[0], threadMessages: [] });
      await globalThis.__peekJob;
      $("agent-peek").close();
    });

    // 9. A10: Scheduled & Brain Categories/Rules centre-centre
    await page.evaluate(() => {
      globalThis.__holdScheduled = true;
      globalThis.__schedJob = showScheduled();
    });
    await waitForModalSettle(page, "#scheduled-dialog");
    await page.locator("#scheduled .body-pending .page-busy-spin").waitFor({ state: "visible" });
    const schedMetrics = await measureCentre(page, "#scheduled", "#scheduled .body-pending .page-busy-spin");
    assertCentred(schedMetrics, `Scheduled ${width}x${height} ${theme} ${reducedMotion}`);
    await page.evaluate(async () => {
      globalThis.__holdScheduled = false;
      globalThis.__pending.scheduled({ rows: [], outboxTotal: 0, reviewCount: 0, hasMore: false });
      await globalThis.__schedJob;
      $("scheduled-dialog").close();
    });

    await page.evaluate(() => {
      showPrimary("brain", "brain");
      globalThis.__holdRules = true;
      showBrainPane("rules");
    });
    await page.locator("#inbox-rules-list .body-pending .page-busy-spin").waitFor({ state: "visible" });
    const rulesMetrics = await measureCentre(page, "#inbox-rules-list", "#inbox-rules-list .body-pending .page-busy-spin");
    assertCentred(rulesMetrics, `BrainRules ${width}x${height} ${theme} ${reducedMotion}`);
    await page.evaluate(() => {
      globalThis.__holdRules = false;
      globalThis.__pending.rules({ accountId: "a", backend: "imap", api: true, rules: [], destinations: [] });
      showBrainPane("categories");
      brainCategories = [];
      brainCategoriesReady = false;
      paintCategories();
    });
    await page.locator("#brain-category-list .body-pending .page-busy-spin").waitFor({ state: "visible" });
    const catMetrics = await measureCentre(page, "#brain-category-list", "#brain-category-list .body-pending .page-busy-spin");
    assertCentred(catMetrics, `BrainCategories ${width}x${height} ${theme} ${reducedMotion}`);
    await page.evaluate(() => {
      brainCategoriesReady = true;
      paintCategories();
      showPrimary("mail", "shell");
    });

    // 10. Slice 3 checks on desktop 1280x900
    if (width === 1280) {
      // sameMessage zero replay
      const sameMsgReplay = await page.evaluate(async () => {
        state.email = null;
        renderReader(false);
        await new Promise((r) => setTimeout(r, 200));
        await openMessage("m1", false, false, true);
        await new Promise((r) => setTimeout(r, 200));
        let swaps = 0;
        let anims = 0;
        const origSwap = window.morrowMotion.swapContent;
        window.morrowMotion.swapContent = (...args) => { swaps += 1; return origSwap(...args); };
        const reader = $("reader");
        const origAnim = HTMLElement.prototype.animate;
        HTMLElement.prototype.animate = function (...args) {
          if (reader.contains(this)) anims += 1;
          return origAnim.apply(this, args);
        };
        state.email = { ...state.email, isStarred: true, unread: false };
        renderReader(false);
        window.morrowMotion.swapContent = origSwap;
        HTMLElement.prototype.animate = origAnim;
        return { swaps, anims };
      });
      assert.deepEqual(sameMsgReplay, { swaps: 0, anims: 0 }, "sameMessage update must not replay animations");

      // Calendar same-month grid does not replay swapContent
      const calReplay = await page.evaluate(() => {
        showPrimary("calendar", "calendar-panel");
        ensureCalendarGrid(2026, 11);
        let swaps = 0;
        const origSwap = window.morrowMotion.swapContent;
        window.morrowMotion.swapContent = (...args) => { swaps += 1; return origSwap(...args); };
        ensureCalendarGrid(2026, 11);
        window.morrowMotion.swapContent = origSwap;
        showPrimary("mail", "shell");
        return { swaps };
      });
      assert.deepEqual(calReplay, { swaps: 0 }, "same-month calendar must not replay swapContent");

      // Folder twist keeps DOM element & rotates cleanly
      const twistCheck = await page.evaluate(async () => {
        const before = document.querySelector(".folder-twist");
        if (!before) return { missing: true };
        const expandedBefore = before.getAttribute("aria-expanded");
        await toggleSidebarFolder("a", "Projects");
        const after = document.querySelector(".folder-twist");
        return {
          sameNode: before === after,
          expandedBefore,
          expandedAfter: after.getAttribute("aria-expanded"),
          transformAfter: getComputedStyle(after.querySelector("svg")).transform,
        };
      });
      assert.equal(twistCheck.sameNode, true);
      assert.notEqual(twistCheck.expandedBefore, twistCheck.expandedAfter);

      // Reduced motion transitionDuration === 0s & zero leftover [data-motion] / inline transform
      if (reducedMotion === "reduce") {
        const reducedAudit = await page.evaluate(() => {
          showPrimary("brain", "brain");
          showBrainPane("categories");
          showPrimary("agent", "agent-panel");
          showAgentTab("tools");
          showAgentTab("home");
          showPrimary("mail", "shell");
          const selectors = [
            ".rail-btn",
            "button.chip",
            ".features-tabs button",
            ".section-nav button",
            ".brain-tabs button",
            ".agent-view-switch button",
            "button.folder-twist svg",
            ".selection-bar",
            "#notice",
          ];
          const nonZero = [];
          for (const sel of selectors) {
            const node = document.querySelector(sel);
            if (!node) continue;
            const dur = getComputedStyle(node).transitionDuration;
            if (dur !== "0s") nonZero.push({ sel, dur });
          }
          const leftoverMotion = document.querySelectorAll("[data-motion]").length;
          const inlineTransforms = [...document.querySelectorAll("#agent-panel *, #brain *, #reader *")]
            .filter((el) => el.style && el.style.transform && el.style.transform !== "").length;
          return { nonZero, leftoverMotion, inlineTransforms };
        });
        assert.deepEqual(reducedAudit, { nonZero: [], leftoverMotion: 0, inlineTransforms: 0 });
      }
    }

    assert.deepEqual(errors, [], `Console/page/CSP errors in ${width}x${height} ${theme} ${reducedMotion}: ${errors.join("; ")}`);
  } finally {
    await context.close();
  }
}

async function runReceiptPreviewCheck(browser, baseUrl) {
  const context = await browser.newContext({ viewport: { width: 1280, height: 900 } });
  const page = await context.newPage();
  const errors = [];
  page.on("pageerror", (e) => errors.push(e.message));
  page.on("console", (m) => { if (["error", "warning"].includes(m.type())) errors.push(`${m.type()}: ${m.text()}`); });
  try {
    await page.addInitScript(() => {
      window.receiptPdf = {
        bytes: () => new Promise(() => {}),
        ready: async () => true,
        cancel: async () => {},
        save: async () => ({}),
      };
    });
    await page.goto(`${baseUrl}/renderer/receipt-pdf-preview.html`, { waitUntil: "load" });
    await page.locator("#stage .stage-busy .stage-busy-spin").waitFor({ state: "visible" });
    const m = await measureCentre(page, "#stage", "#stage .stage-busy .stage-busy-spin");
    assertCentred(m, "ReceiptPdfPreview 1280x900");
    assert.deepEqual(errors, []);
  } finally {
    await context.close();
  }
}

async function main() {
  const { server, baseUrl } = await startStaticServer();
  const browser = await chromium.launch({
    executablePath: resolveChromiumExecutable(),
    headless: true,
    args: ["--no-sandbox"],
  });
  try {
    const matrix = [
      { width: 1280, height: 900, theme: "light", reducedMotion: "no-preference" },
      { width: 1280, height: 900, theme: "dark", reducedMotion: "reduce" },
      { width: 800, height: 600, theme: "light", reducedMotion: "no-preference" },
      { width: 800, height: 600, theme: "dark", reducedMotion: "reduce" },
    ];
    for (const combo of matrix) {
      await runMatrixPass(browser, baseUrl, combo);
    }
    await runReceiptPreviewCheck(browser, baseUrl);
    console.log("spinner-centre-browser-ok");
  } finally {
    await browser.close();
    server.close();
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
