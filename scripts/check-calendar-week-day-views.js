"use strict";

// Offline & real Chromium CDP verification for V25-W4-A:
// 1. #10b Calendar Month | Week | Day | Agenda segmented switcher + localStorage persistence
// 2. Week & Day 24h time-grid layout, sticky all-day strip, live local now-line, overlap packing
// 3. Click hour slot -> #calendar-event-dialog prefill (e.g. 10:00 -> 10:00-11:00); click event -> #calendar-detail
// 4. Prev / Today / Next stepping (month / 7 days / 1 day) & cross-month week parallel calendar:list merge
// 5. W7-A #features-pane-cli end-user cleanup (preserving #cli-operations & #cli-json-examples contracts)
// 6. W7-A #features-catalog 6 collapsible <details class="feature-category"> groups, #features-expand-all,
//    auto-expand on #features-search, and >75% default visual height compression.

const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");
const { generateFeatureCatalog } = require("./check-boot-path/feature-catalog");
const { resolveChromiumExecutable } = require("./lib/test-chromium");

const root = path.resolve(__dirname, "..");

function ensureCatalogFile() {
  const catalogPath = path.join(root, "renderer/features-catalog.js");
  if (!fs.existsSync(catalogPath)) generateFeatureCatalog();
  return catalogPath;
}

function makeJsdomFixture() {
  const html = fs.readFileSync(path.join(root, "renderer/index.html"), "utf8");
  const dom = new JSDOM(html, { url: "http://127.0.0.1/renderer/index.html" });
  const { window } = dom;
  const { document } = window;
  window.morrow = { on() {}, invoke() { throw new Error("Live IPC forbidden"); } };
  if (window.HTMLDialogElement) {
    window.HTMLDialogElement.prototype.showModal = function showModal() { this.open = true; };
    window.HTMLDialogElement.prototype.show = function show() { this.open = true; };
    window.HTMLDialogElement.prototype.close = function close() {
      this.open = false;
      this.dispatchEvent(new window.Event("close"));
    };
  }
  const storage = new Map();
  const localStorage = {
    getItem: (k) => (storage.has(String(k)) ? storage.get(String(k)) : null),
    setItem: (k, v) => storage.set(String(k), String(v)),
    removeItem: (k) => storage.delete(String(k)),
    clear: () => storage.clear(),
  };
  Object.defineProperty(window, "localStorage", { value: localStorage, configurable: true });
  const catalogPath = ensureCatalogFile();
  window.morrowFeaturesCatalog = require(catalogPath);
  const ui = renderer({ document, window, localStorage });
  vm.runInContext(fs.readFileSync(path.join(root, "shared/display-format.js"), "utf8"), ui.context);
  vm.runInContext(fs.readFileSync(path.join(root, "renderer/calendar-search.js"), "utf8"), ui.context);
  ui.run(`
    globalThis.morrowDisplayFormat = window.morrowDisplayFormat;
    globalThis.morrowCalendarSearch = window.morrowCalendarSearch;
    setPageBusy = () => {};
    afterPaint = (fn) => fn();
    openDialog = (id) => $(id).showModal();
    closeDialog = (id) => $(id).close();
    globalThis.notices = [];
    showStatus = (msg, error) => notices.push({ msg, error: !!error });
    state.accounts = [{
      id: "acct1",
      email: "alex@example.invalid",
      platform: "imap",
      authKind: "oauth2",
      imapSmtpProfile: "gmail",
      folders: { primary: [], more: [] },
    }];
    state.accountId = state.calendarAccountId = "acct1";
    state.prefs = { timeFormat: "24h", dateFormat: "iso" };
    state.view = "calendar";
  `);
  return { dom, window, document, ui, localStorage, storage };
}

async function testOfflineCalendarViewsAndCrossMonth() {
  const { dom, document, ui, localStorage } = makeJsdomFixture();
  try {
    ui.run(`
      globalThis.ipcCalls = [];
      call = async (channel, payload) => {
        ipcCalls.push({ channel, payload });
        if (channel === "calendar:status") return { accounts: [{ id: "acct1", calendar: true }] };
        if (channel === "calendar:list") {
          const isSep = payload.timeMin === monthRange(2026, 8).timeMin;
          const isOct = payload.timeMin === monthRange(2026, 9).timeMin;
          const events = [];
          if (isSep) {
            events.push(
              { id: "ev-sep-29", calendarId: "work", title: "September Planning", start: "2026-09-29T14:00:00", end: "2026-09-29T15:00:00", allDay: false },
              { id: "ev-span-allday", calendarId: "personal", title: "Quarter Close", start: "2026-09-30", end: "2026-10-02", allDay: true }
            );
          }
          if (isOct) {
            events.push(
              { id: "ev-span-allday", calendarId: "personal", title: "Quarter Close", start: "2026-09-30", end: "2026-10-02", allDay: true },
              { id: "ev-oct-01-a", calendarId: "work", title: "Standup A", location: "Room 1", start: "2026-10-01T10:00:00", end: "2026-10-01T11:00:00", allDay: false },
              { id: "ev-oct-01-b", calendarId: "personal", title: "Standup B", location: "Room 2", start: "2026-10-01T10:30:00", end: "2026-10-01T11:30:00", allDay: false },
              { id: "ev-oct-01-c", calendarId: "work", title: "Sync C", start: "2026-10-01T10:15:00", end: "2026-10-01T10:45:00", allDay: false }
            );
          }
          return {
            api: true,
            accountId: payload.accountId,
            calendars: [
              { id: "work", name: "Work" },
              { id: "personal", name: "Personal" },
            ],
            calendarIds: ["work", "personal"],
            events,
            truncated: false,
            timeMin: payload.timeMin,
            timeMax: payload.timeMax,
          };
        }
        throw new Error("Unexpected IPC " + channel);
      };
      state.calendarCursor = new Date(2026, 9, 1);
      state.calendarFocusDay = "2026-10-01";
      wireCalendarViewSwitch();
      $("calendar-prev").addEventListener("click", () => shiftCalendarRange(-1));
      $("calendar-next").addEventListener("click", () => shiftCalendarRange(1));
      $("calendar-today").addEventListener("click", showCalendarToday);
    `);

    // Default fresh boot must be Month
    assert.equal(ui.run("currentCalendarViewMode()"), "month");
    assert.equal(document.getElementById("calendar-view-month").getAttribute("aria-pressed"), "true");
    await ui.run("loadCalendar()");
    assert.ok(document.querySelector("#calendar-body .calendar-grid"), "default view renders Month grid");
    assert.equal(ui.run(`ipcCalls.filter(c => c.channel === "calendar:list").length`), 1);

    // Switch to Week on 2026-10-01 (week Sun Sep 27 - Sat Oct 3 spans Sep & Oct!)
    ui.run("ipcCalls.length = 0");
    document.getElementById("calendar-view-week").click();
    await new Promise((r) => setTimeout(r, 20));
    assert.equal(ui.run("currentCalendarViewMode()"), "week");
    assert.equal(localStorage.getItem("morrow.calendarViewMode"), "week");
    assert.equal(document.getElementById("calendar-prev").getAttribute("aria-label"), "Previous week");
    assert.equal(document.getElementById("calendar-next").getAttribute("aria-label"), "Next week");

    // Cross-month fetch: October was cached, September was fetched (or both fetched) and merged cleanly!
    assert.ok(document.querySelector("#calendar-body .calendar-timegrid.is-week"), "Week time-grid rendered");
    assert.equal(document.querySelectorAll("#calendar-body .calendar-tg-day-head").length, 7);
    assert.equal(document.querySelectorAll("#calendar-body .calendar-tg-col").length, 7);
    assert.equal(document.querySelectorAll("#calendar-body .calendar-tg-hour").length, 24);
    assert.ok(document.querySelector('[data-event-id="ev-sep-29"]'), "September event merged into cross-month week");
    assert.ok(document.querySelector('[data-event-id="ev-oct-01-a"]'), "October event rendered in cross-month week");
    assert.equal(document.querySelectorAll('.calendar-tg-allday [data-event-id="ev-span-allday"]').length, 2,
      "All-day event spanning Sep 30..Oct 2 appears in Sep 30 and Oct 1 all-day cells (deduplicated per day)");

    // Overlapping timed events layout on 2026-10-01: 3 overlapping events pack into 3 non-overlapping columns
    const layout = JSON.parse(ui.run(`JSON.stringify(layoutCalendarTimeGridEvents(state.calendarPayload.events, "2026-10-01"))`));
    assert.equal(layout.length, 3);
    assert.ok(layout.every((item) => item.colCount === 3), "3 overlapping events get 3 columns");
    assert.deepEqual(layout.map((item) => item.col).sort(), [0, 1, 2], "each overlapping event has a distinct column");
    for (const item of layout) {
      assert.ok(item.leftPct >= 0 && item.leftPct + item.widthPct <= 100.01, "no horizontal clipping");
    }

    // Click 10:00 slot on 2026-10-01 -> opens #calendar-event-dialog prefilled 10:00-11:00
    const slot10 = document.querySelector('.calendar-tg-slot[data-day-key="2026-10-01"][data-hour="10"]');
    assert.ok(slot10, "10:00 slot exists");
    slot10.click();
    assert.equal(document.getElementById("calendar-event-dialog").open, true);
    assert.equal(document.getElementById("calendar-start").value, "2026-10-01T10:00");
    assert.equal(document.getElementById("calendar-end").value, "2026-10-01T11:00");
    document.getElementById("calendar-event-dialog").close();

    // Click 23:00 slot -> 23:00 to next day 00:00
    const slot23 = document.querySelector('.calendar-tg-slot[data-day-key="2026-10-01"][data-hour="23"]');
    slot23.click();
    assert.equal(document.getElementById("calendar-start").value, "2026-10-01T23:00");
    assert.equal(document.getElementById("calendar-end").value, "2026-10-02T00:00");
    document.getElementById("calendar-event-dialog").close();

    // Click event -> opens #calendar-detail
    document.querySelector('[data-event-id="ev-oct-01-a"]').click();
    assert.equal(document.getElementById("calendar-detail").hidden, false);
    assert.match(document.getElementById("calendar-detail").textContent, /Standup A/);

    // Next in Week view advances 7 days (2026-10-01 -> 2026-10-08)
    document.getElementById("calendar-next").click();
    await new Promise((r) => setTimeout(r, 15));
    assert.equal(ui.run("state.calendarFocusDay"), "2026-10-08");
    document.getElementById("calendar-prev").click();
    await new Promise((r) => setTimeout(r, 15));
    assert.equal(ui.run("state.calendarFocusDay"), "2026-10-01");

    // Switch to Day view -> 1 column, Prev/Next step by 1 day
    document.getElementById("calendar-view-day").click();
    await new Promise((r) => setTimeout(r, 15));
    assert.equal(ui.run("currentCalendarViewMode()"), "day");
    assert.equal(localStorage.getItem("morrow.calendarViewMode"), "day");
    assert.equal(document.getElementById("calendar-prev").getAttribute("aria-label"), "Previous day");
    assert.ok(document.querySelector("#calendar-body .calendar-timegrid.is-day"));
    assert.equal(document.querySelectorAll("#calendar-body .calendar-tg-col").length, 1);
    document.getElementById("calendar-next").click();
    await new Promise((r) => setTimeout(r, 15));
    assert.equal(ui.run("state.calendarFocusDay"), "2026-10-02");
    document.getElementById("calendar-prev").click();
    await new Promise((r) => setTimeout(r, 15));
    assert.equal(ui.run("state.calendarFocusDay"), "2026-10-01");

    // Switch to Agenda view
    document.getElementById("calendar-view-agenda").click();
    await new Promise((r) => setTimeout(r, 15));
    assert.equal(ui.run("currentCalendarViewMode()"), "agenda");
    assert.equal(localStorage.getItem("morrow.calendarViewMode"), "agenda");
    assert.ok(document.querySelector("#calendar-body .calendar-agenda-view"));

    // Today jumps to local today & renders now-line in Day/Week view
    document.getElementById("calendar-view-day").click();
    document.getElementById("calendar-today").click();
    await new Promise((r) => setTimeout(r, 15));
    assert.ok(document.querySelector("#calendar-body .calendar-tg-now-line"), "live local current-time line rendered on today");
    ui.run("stopCalendarNowTimer()");
  } finally {
    dom.window.close();
  }
}

function testOfflineCliCleanupAndCatalogFolding() {
  const { dom, document, ui } = makeJsdomFixture();
  try {
    ui.run(`
      wireFeaturesTabs();
      paintCli();
      paintFeatureCatalog();
    `);

    // W7-A #features-pane-cli cleanup + preserved contracts
    const cliPane = document.getElementById("features-pane-cli");
    const cliText = cliPane.textContent;
    assert.doesNotMatch(cliText, /npm run test:mcp/i);
    assert.doesNotMatch(cliText, /node scripts\/check-/i);
    assert.doesNotMatch(cliText, /MORROW_PERF=1/i);
    assert.doesNotMatch(cliText, /There is no morrow command/i);
    assert.doesNotMatch(cliText, /\bElectron\b/);
    assert.match(cliText, /morrow-mcp-native/);
    assert.match(cliText, /morrow-bot-call/);

    const contract = JSON.parse(fs.readFileSync(path.join(root, "shared/bot-contract-v1.json"), "utf8"));
    const ops = [...document.querySelectorAll("#cli-operations [data-bot-operation]")].map((n) => n.textContent).sort();
    assert.deepEqual(ops, Object.keys(contract.operations).sort(), "#cli-operations matches shared/bot-contract-v1.json");
    const jsonBlocks = [...document.querySelectorAll("#cli-json-examples [data-cli-json]")];
    assert.ok(jsonBlocks.length >= 5, "#cli-json-examples preserved");
    for (const block of jsonBlocks) assert.doesNotThrow(() => JSON.parse(block.textContent), block.dataset.cliJson);

    // W7-A #features-catalog 6 collapsible categories
    const categories = [...document.querySelectorAll("#features-catalog details.feature-category")];
    assert.equal(categories.length, 6, "6 collapsible feature categories");
    assert.deepEqual(categories.map((d) => d.dataset.category), [
      "Core Mail & Triage",
      "Reading & Attachments",
      "Compose & Safety",
      "Calendar",
      "Agent & MCP",
      "Privacy, Security & Archives",
    ]);
    assert.equal(categories[0].open, true, "Core Mail & Triage open by default");
    for (let i = 1; i < categories.length; i += 1) {
      assert.equal(categories[i].open, false, `${categories[i].dataset.category} collapsed by default`);
    }

    // #features-expand-all expands & collapses all
    const expandBtn = document.getElementById("features-expand-all");
    assert.equal(expandBtn.getAttribute("aria-expanded"), "false");
    expandBtn.click();
    assert.equal(categories.every((d) => d.open), true);
    assert.equal(expandBtn.getAttribute("aria-expanded"), "true");
    assert.equal(expandBtn.textContent, "Collapse all");
    expandBtn.click();
    assert.equal(categories.every((d) => !d.open), true);
    assert.equal(expandBtn.getAttribute("aria-expanded"), "false");
    assert.equal(expandBtn.textContent, "Expand all");

    // #features-search auto-expands matching groups & restores on clear
    const searchInput = document.getElementById("features-search");
    searchInput.value = "calendar";
    searchInput.dispatchEvent(new dom.window.Event("input", { bubbles: true }));
    const matched = [...document.querySelectorAll("#features-catalog details.feature-category")];
    assert.ok(matched.length >= 1);
    assert.equal(matched.every((d) => d.open), true, "search auto-expands matching groups");
    assert.ok(matched.some((d) => d.dataset.category === "Calendar"));
    searchInput.value = "";
    searchInput.dispatchEvent(new dom.window.Event("input", { bubbles: true }));
  } finally {
    dom.window.close();
  }
}

async function runRealChromiumCdpMatrix() {
  let playwright;
  try {
    playwright = require(process.env.MORROW_PLAYWRIGHT_MODULE || "playwright");
  } catch {
    throw new Error("Playwright module not found; set MORROW_PLAYWRIGHT_MODULE to run --cdp.");
  }
  const executablePath = resolveChromiumExecutable({ env: process.env });
  ensureCatalogFile();
  const server = http.createServer((req, res) => {
    const clean = new URL(req.url, "http://127.0.0.1").pathname;
    if (clean === "/favicon.ico") return res.writeHead(204).end();
    const target = path.resolve(root, "." + clean);
    if (!target.startsWith(root + path.sep)) return res.writeHead(403).end();
    try {
      let body = fs.readFileSync(target);
      if (target === path.join(root, "renderer/app.js")) {
        body = body.toString().replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
      }
      const ext = path.extname(target);
      const type = ext === ".js" ? "text/javascript"
        : ext === ".css" ? "text/css"
          : ext === ".svg" ? "image/svg+xml"
            : ext === ".html" ? "text/html" : "application/octet-stream";
      res.setHeader("Content-Type", type);
      res.end(body);
    } catch {
      res.writeHead(404).end();
    }
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  let browser;
  try {
    browser = await playwright.chromium.launch({
      executablePath,
      args: ["--no-sandbox"],
    });
    const viewports = [
      { width: 1440, height: 900 },
      { width: 1280, height: 800 },
      { width: 960, height: 720 },
    ];
    const themes = ["light", "dark"];
    for (const viewport of viewports) {
      for (const theme of themes) {
        const page = await browser.newPage({
          viewport,
          timezoneId: "Asia/Hong_Kong",
          reducedMotion: "reduce",
        });
        const consoleErrors = [];
        const pageErrors = [];
        page.on("pageerror", (err) => pageErrors.push(err.message));
        page.on("console", (msg) => {
          if (msg.type() === "error") consoleErrors.push(msg.text());
        });
        await page.route("**/*", (route) => {
          const url = new URL(route.request().url());
          if (url.origin === `http://127.0.0.1:${server.address().port}`) return route.continue();
          return route.abort();
        });
        await page.addInitScript(() => {
          window.morrow = { on() {}, invoke() { throw new Error("Live IPC forbidden"); } };
        });
        await page.goto(`http://127.0.0.1:${server.address().port}/renderer/index.html`);
        await page.evaluate(async (activeTheme) => {
          document.documentElement.dataset.theme = activeTheme;
          localStorage.clear();
          state.accounts = [{
            id: "acct1",
            email: "alex@example.invalid",
            platform: "imap",
            authKind: "oauth2",
            imapSmtpProfile: "gmail",
            folders: { primary: [], more: [] },
          }];
          state.accountId = state.calendarAccountId = "acct1";
          const today = new Date();
          const todayStamp = localDateStamp(today);
          state.calendarCursor = new Date(today.getFullYear(), today.getMonth(), today.getDate());
          state.calendarFocusDay = todayStamp;
          state.view = "calendar";
          call = async (channel, payload) => {
            if (channel === "calendar:status") return { accounts: [{ id: "acct1", calendar: true }] };
            if (channel === "calendar:list") {
              return {
                api: true,
                accountId: payload.accountId,
                calendars: [
                  { id: "work", name: "Work" },
                  { id: "personal", name: "Personal" },
                ],
                calendarIds: ["work", "personal"],
                events: [
                  { id: "ev-allday", calendarId: "personal", title: "Release Freeze", start: todayStamp, end: plusDays(todayStamp, 1), allDay: true },
                  { id: "ev-ov-1", calendarId: "work", title: "Architecture Sync", location: "Room A", start: todayStamp + "T10:00:00", end: todayStamp + "T11:00:00", allDay: false },
                  { id: "ev-ov-2", calendarId: "personal", title: "Design Review", location: "Room B", start: todayStamp + "T10:30:00", end: todayStamp + "T11:30:00", allDay: false },
                  { id: "ev-afternoon", calendarId: "work", title: "Client Call", start: todayStamp + "T14:00:00", end: todayStamp + "T15:00:00", allDay: false },
                ],
                truncated: false,
                timeMin: payload.timeMin,
                timeMax: payload.timeMax,
              };
            }
            return {};
          };
          wire();
          showPrimary("calendar", "calendar-panel");
          await loadCalendar();
        }, theme);

        // Verify Month -> Week -> Day -> Agenda + overlap rects + 10:00 slot click + zero overflow
        for (const mode of ["month", "week", "day", "agenda"]) {
          await page.locator(`#calendar-view-${mode}`).click();
          const metrics = await page.evaluate((m) => {
            const panel = document.getElementById("calendar-panel");
            const body = document.getElementById("calendar-body");
            const overflow = panel.scrollWidth > panel.clientWidth + 2 || body.scrollWidth > body.clientWidth + 2;
            const out = { mode: m, overflow, pressed: document.getElementById(`calendar-view-${m}`).getAttribute("aria-pressed") };
            if (m === "week" || m === "day") {
              const ev1 = body.querySelector('[data-event-id="ev-ov-1"]')?.getBoundingClientRect();
              const ev2 = body.querySelector('[data-event-id="ev-ov-2"]')?.getBoundingClientRect();
              const nowLine = body.querySelector(".calendar-tg-now-line");
              out.sideBySide = Boolean(ev1 && ev2 && Math.abs(ev1.left - ev2.left) >= 10 && ev1.right <= ev2.left + 2 || ev2.right <= ev1.left + 2);
              out.hasNowLine = Boolean(nowLine);
            }
            return out;
          }, mode);
          assert.equal(metrics.pressed, "true", `${viewport.width}x${viewport.height} ${theme} ${mode} aria-pressed`);
          assert.equal(metrics.overflow, false, `${viewport.width}x${viewport.height} ${theme} ${mode} horizontal overflow`);
          if (mode === "week" || mode === "day") {
            assert.equal(metrics.sideBySide, true, `${viewport.width}x${viewport.height} ${theme} ${mode} overlapping events side-by-side`);
            assert.equal(metrics.hasNowLine, true, `${viewport.width}x${viewport.height} ${theme} ${mode} live now-line`);
          }
        }

        // Click 10:00 slot in Day view -> prefill 10:00-11:00
        await page.locator("#calendar-view-day").click();
        await page.locator('.calendar-tg-slot[data-hour="10"]').first().click();
        const slotCheck = await page.evaluate(() => ({
          open: document.getElementById("calendar-event-dialog").open,
          start: document.getElementById("calendar-start").value,
          end: document.getElementById("calendar-end").value,
        }));
        assert.equal(slotCheck.open, true);
        assert.match(slotCheck.start, /T10:00$/);
        assert.match(slotCheck.end, /T11:00$/);
        await page.locator("#calendar-cancel").click();

        // Click event -> #calendar-detail opens
        await page.locator('[data-event-id="ev-afternoon"]').first().click();
        await page.locator("#calendar-detail").waitFor({ state: "visible" });
        assert.match(await page.locator("#calendar-detail").innerText(), /Client Call/);

        // Switch to Features tab: check default >75% height compression, search auto-expand, and #features-pane-cli cleanup
        await page.evaluate(() => showFeatures());
        const foldedHeight = await page.locator("#features-catalog").evaluate((el) => el.getBoundingClientRect().height);
        await page.locator("#features-expand-all").click();
        const expandedHeight = await page.locator("#features-catalog").evaluate((el) => el.getBoundingClientRect().height);
        const compression = 1 - (foldedHeight / Math.max(1, expandedHeight));
        assert.ok(compression > 0.75, `${viewport.width}x${viewport.height} ${theme} compression ${(compression * 100).toFixed(1)}% must be >75%`);
        // Collapse back to default & test search auto-expand
        await page.locator("#features-expand-all").click();
        await page.locator("#features-search").fill("calendar");
        const searchOpen = await page.evaluate(() => {
          const cats = [...document.querySelectorAll("#features-catalog details.feature-category")];
          return cats.length > 0 && cats.every((d) => d.open);
        });
        assert.equal(searchOpen, true, "search auto-expands matching categories");
        await page.locator("#features-search-clear").click();

        // Switch to CLI tab and verify zero dev/test commands & zero horizontal overflow
        await page.locator("#features-tab-cli").click();
        const cliAudit = await page.evaluate(() => {
          const pane = document.getElementById("features-pane-cli");
          const text = pane.innerText;
          return {
            hasDevCmds: /npm run test:mcp|node scripts\/check-|MORROW_PERF=1|There is no morrow command|\bElectron\b/i.test(text),
            hasNativeMcp: text.includes("morrow-mcp-native"),
            hasBotCall: text.includes("morrow-bot-call"),
            overflow: document.getElementById("features-panel").scrollWidth > document.getElementById("features-panel").clientWidth + 2,
          };
        });
        assert.equal(cliAudit.hasDevCmds, false, "CLI pane has zero internal dev/test commands");
        assert.equal(cliAudit.hasNativeMcp, true);
        assert.equal(cliAudit.hasBotCall, true);
        assert.equal(cliAudit.overflow, false, `${viewport.width}x${viewport.height} ${theme} features panel overflow`);

        assert.deepEqual(consoleErrors, [], `${viewport.width}x${viewport.height} ${theme} console/CSP errors: ${consoleErrors.join("; ")}`);
        assert.deepEqual(pageErrors, [], `${viewport.width}x${viewport.height} ${theme} page errors: ${pageErrors.join("; ")}`);
        await page.close();
      }
    }
    console.log("calendar-week-day-views-cdp-ok (3 viewports x Light/Dark, 0 console/CSP/overflow errors, >75% catalog compression)");
  } finally {
    if (browser) await browser.close();
    server.close();
  }
}

async function main() {
  await testOfflineCalendarViewsAndCrossMonth();
  testOfflineCliCleanupAndCatalogFolding();
  if (process.argv.includes("--cdp") || process.env.MORROW_CDP_BROWSER === "1") {
    await runRealChromiumCdpMatrix();
  }
  console.log("calendar-week-day-views-ok (Month/Week/Day/Agenda, cross-month merge, overlap packing, CLI cleanup, 6-category folding)");
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
