"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { JSDOM } = require("jsdom");
const root = path.resolve(__dirname, "..");
const script = path.join(root, "renderer/sent-followup.js");

function installSyntheticFollowups() {
  const now = Date.now();
  const row = {
    accountId: "b", emailId: "b-new", mailbox: "Synthetic B", subject: "Synthetic bill",
    label: "", dueAt: now - 60_000, canEdit: true, canOpen: true,
  };
  const personal = [row, { ...row, emailId: "b-later", dueAt: now + 60_000 }];
  const calls = [];
  const defaults = {
    proactiveEnabled: true, awaitingReplyHours: 24, waitingOnOthersDays: 7,
    hideHandledAndCc: true, semanticCheckEnabled: false,
    proactiveNotifications: {
      dueRemindersEnabled: true, unownedThreadsEnabled: true, dailyCap: 2,
      quietHoursEnabled: false, quietHoursStart: "22:00", quietHoursEnd: "08:00",
    },
  };
  const key = "synthetic.followup.settings";
  let settings = JSON.parse(localStorage.getItem(key)) ?? defaults;
  const fixture = window.dueReminderFixture = { calls, legacy: false, now };
  const prior = window.morrow.invoke.bind(window.morrow);
  const ok = data => ({ success: true, data });
  window.morrow.invoke = async (channel, payload) => {
    if (channel !== "mail:sentFollowups") return prior(channel, payload);
    calls.push(payload);
    const incoming = personal.map(item => ({ ...item, state: item.dueAt <= Date.now() ? "due" : "waiting" }));
    const sent = [{ ...row, messageId: "<sent@fixture.invalid>", dueAt: now + 90_000, state: "waiting" }];
    switch (payload.action) {
      case "list":
        return ok(payload.includePersonal && !fixture.legacy ? { sent, personal: incoming } : sent);
      case "overview":
        return ok({ sent, personal: incoming, accounts: [], history: [], settings, semanticStatus: {} });
      case "getSettings":
        return ok(settings);
      case "saveSettings": {
        const notice = { ...settings.proactiveNotifications, ...payload.settings.proactiveNotifications };
        const time = /^(?:[01]\d|2[0-3]):[0-5]\d$/;
        if (!Number.isInteger(notice.dailyCap) || notice.dailyCap < 0 || notice.dailyCap > 5 ||
            !time.test(notice.quietHoursStart) || !time.test(notice.quietHoursEnd) ||
            (notice.quietHoursEnabled && notice.quietHoursStart === notice.quietHoursEnd)) {
          return { success: false, error: { message: "Choose valid follow-up settings." } };
        }
        settings = { ...settings, ...payload.settings, proactiveNotifications: notice };
        localStorage.setItem(key, JSON.stringify(settings));
        return ok(settings);
      }
      case "completePersonal": {
        const index = personal.findIndex(item => item.emailId === payload.emailId && item.dueAt === payload.expectedDueAt);
        if (index < 0) throw new Error("Unexpected synthetic follow-up");
        personal.splice(index, 1);
        return ok(true);
      }
      default:
        throw new Error("Unexpected fixture action " + payload.action);
    }
  };
}

async function checkDom() {
  const dom = new JSDOM(`<!doctype html><html lang="en"><head><title>Reminder fixture</title></head><body>
    <main id="launch"></main><dialog id="settings" aria-label="Settings">
      <div id="settings-mail-panel"><div id="mail-notifications"></div></div>
    </dialog></body></html>`, { runScripts: "outside-only", url: "https://fixture.invalid" });
  const { window } = dom;
  const id = name => window.document.getElementById(name);
  const settle = () => new Promise(resolve => setImmediate(resolve));
  try {
    window.HTMLDialogElement.prototype.showModal = function () { this.open = true; };
    window.HTMLDialogElement.prototype.close = function () {
      this.open = false;
      this.dispatchEvent(new window.Event("close"));
    };
    let now = Date.now(), deadline, runTimer;
    window.Date.now = () => now;
    window.setTimeout = (run, delay) => { runTimer = run; deadline = now + delay; return 1; };
    window.clearTimeout = () => { runTimer = undefined; deadline = undefined; };
    window.morrow = { invoke() { throw new Error("Unexpected synthetic IPC"); } };
    window.eval(`(${installSyntheticFollowups})()`);
    window.eval(fs.readFileSync(script, "utf8"));
    window.morrowSentFollowups.create({
      call: async (...args) => {
        const reply = await window.morrow.invoke(...args);
        if (!reply.success) throw new Error(reply.error.message);
        return reply.data;
      },
      paintOriginal() {},
    }).installList(id("launch"));
    await settle();
    const fixture = window.dueReminderFixture;
    const shortcut = id("launch").querySelector("button");
    assert.equal(shortcut.textContent, "Follow-ups (1)");
    assert.equal(fixture.calls[0].action, "list");
    assert.equal(fixture.calls[0].includePersonal, true);
    assert.equal(deadline, now + 60_020);
    now = deadline;
    runTimer();
    await settle();
    assert.equal(shortcut.textContent, "Follow-ups (2)");
    assert.ok(fixture.calls.every(call => call.action === "list"));
    fixture.legacy = true;
    window.dispatchEvent(new window.Event("focus"));
    await settle();
    assert.equal(shortcut.textContent, "Follow-ups");
    fixture.legacy = false;
    shortcut.click();
    await settle();
    id("followups-items-private-incoming-follow-ups").querySelector("li button:last-child").click();
    await settle();
    assert.equal(shortcut.textContent, "Follow-ups (1)");
    id("sent-followups-close").click();

    id("settings").showModal();
    await settle();
    const slot = id("mail-followup-notification-slot");
    assert.equal(slot.hidden, false);
    assert.equal(slot.closest("#mail-followup-settings").id, "mail-followup-settings");
    const inputs = [...slot.querySelectorAll("input, select")];
    assert.equal(inputs.length, 6);
    for (const field of inputs) {
      assert.equal(field.labels[0].htmlFor, field.id);
      assert.ok(id(field.getAttribute("aria-describedby"))?.textContent);
    }
    const cap = id("pref-proactive-notif-cap");
    assert.deepEqual(Array.from(cap.options, option => option.value), ["0", "1", "2", "3", "4", "5"]);
    assert.equal(cap.value, "2");
    const update = async (field, value) => {
      field.value = value;
      field.dispatchEvent(new window.Event("change"));
      await settle();
    };
    await update(cap, "0");
    const saved = () => JSON.parse(window.localStorage.getItem("synthetic.followup.settings")).proactiveNotifications;
    assert.equal(saved().dailyCap, 0);
    const start = id("pref-proactive-quiet-start"), end = id("pref-proactive-quiet-end");
    assert.equal(start.disabled, true);
    assert.equal(end.disabled, true);
    id("pref-proactive-quiet-enabled").click();
    await settle();
    assert.equal(end.disabled, false);
    assert.equal(start.value, "22:00");
    assert.equal(end.value, "08:00");
    await update(end, "22:00");
    assert.match(id("mail-followup-settings-status").textContent, /different start and end/);
    assert.equal(end.value, "08:00");
    await update(end, "09:00");
    assert.equal(saved().quietHoursEnd, "09:00");
    id("settings").close();
    id("settings").showModal();
    await settle();
    assert.equal(end.value, "09:00");
    assert.equal(cap.value, "0");
  } finally {
    window.close();
  }
}

async function checkBrowser() {
  const { chromium } = require(process.env.MORROW_PLAYWRIGHT_MODULE || "playwright");
  const axe = require.resolve(process.env.MORROW_AXE_MODULE || "axe-core/axe.min.js");
  const { createServer } = require("node:http");
  const { once } = require("node:events");
  const fixtures = ["google-onboarding-startup.js", "mail-notifications-startup.js"];
  const assets = ["renderer", "shared", "resources"].map(directory => path.join(root, directory) + path.sep);
  const server = createServer((request, response) => {
    const url = new URL(request.url, "http://localhost");
    const filename = path.join(root, url.pathname);
    try {
      if (url.pathname === "/axe.min.js") {
        response.setHeader("content-type", "application/javascript");
        return response.end(fs.readFileSync(axe));
      }
      if (url.pathname === "/due-reminder-fixture.js") {
        response.setHeader("content-type", "application/javascript");
        return response.end(`(${installSyntheticFollowups})()`);
      }
      if (!assets.some(directory => filename.startsWith(directory)) &&
          !fixtures.some(name => filename === path.join(root, "scripts/fixtures", name))) {
        response.writeHead(404).end();
        return;
      }
      const type = { ".html": "text/html", ".js": "application/javascript", ".css": "text/css" }[path.extname(filename)];
      if (type) response.setHeader("content-type", type);
      if (url.pathname === "/renderer/index.html") {
        const scripts = fixtures.map(name => `<script src="/scripts/fixtures/${name}"></script>`).join("");
        const html = fs.readFileSync(filename, "utf8").replace('<script src="./window-scripts.js">',
          scripts + '<script src="/due-reminder-fixture.js"></script><script src="./window-scripts.js">');
        response.end(html);
      } else {
        response.end(fs.readFileSync(filename));
      }
    } catch {
      response.writeHead(404).end();
    }
  });
  let browser;
  try {
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    const origin = `http://127.0.0.1:${server.address().port}`;
    browser = await chromium.launch({
      executablePath: process.env.MORROW_CHROMIUM || undefined, headless: true, args: ["--no-sandbox"],
    });
    const page = await browser.newPage({ viewport: { width: 860, height: 700 }, reducedMotion: "reduce" });
    await page.route("**/*", route => new URL(route.request().url()).origin === origin ? route.continue() : route.abort());
    await page.goto(`${origin}/renderer/index.html?version=${require("../package.json").version}`);
    const settings = async () => {
      await page.waitForFunction(() => window.syntheticStartup?.ready);
      await page.evaluate(() => { openSettings(); revealSettingsFold("mail"); });
      await page.waitForFunction(() => !document.getElementById("pref-proactive-notif-cap")?.disabled &&
        document.getElementById("mail-followup-notification-slot")?.hidden === false);
    };
    await page.getByRole("button", { name: "Follow-ups (1)", exact: true }).waitFor();
    await settings();
    const slot = page.locator("#mail-followup-notification-slot");
    const cap = page.getByLabel("Daily proactive notification limit");
    await cap.selectOption("1");
    await page.waitForFunction(() => JSON.parse(localStorage.getItem("synthetic.followup.settings"))?.proactiveNotifications.dailyCap === 1);
    await page.reload();
    await settings();
    assert.equal(await cap.inputValue(), "1");
    await page.addScriptTag({ url: origin + "/axe.min.js" });
    assert.deepEqual(await slot.evaluate(async node => (await axe.run(node,
      { runOnly: { type: "tag", values: ["wcag2a", "wcag2aa"] } })).violations.map(item => item.id)), []);
    for (const selector of ["#settings", "#mail-followup-notification-slot"]) {
      assert.equal(await page.locator(selector).evaluate(node => node.scrollWidth <= node.clientWidth), true, selector);
    }
    await page.keyboard.press("Escape");
    await page.evaluate(() => {
      notificationFixture.target = { accountId: "b", folderId: "INBOX", messageId: "b-new" };
      notificationFixture.emit("mail:notificationClicked", {});
    });
    await page.waitForFunction(() => state.accountId === "b" && state.email?.id === "b-new");
    assert.match(await page.locator("#reader").textContent(), /Synthetic B arrival/);
  } finally {
    await browser?.close();
    server.close();
  }
}

(async () => {
  await checkDom();
  if (process.argv.includes("--browser")) await checkBrowser();
  console.log("Due reminder notification checks passed.");
})().catch(error => { console.error(error); process.exitCode = 1; });
