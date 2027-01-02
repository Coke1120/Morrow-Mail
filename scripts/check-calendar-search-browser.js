"use strict";

// Optional headless Chromium QA for Issue #807 (Calendar loaded-month search).
// MORROW_PLAYWRIGHT_MODULE=/path/to/playwright MORROW_CHROMIUM=/path/to/chrome node scripts/check-calendar-search-browser.js
const { chromium } = require(process.env.MORROW_PLAYWRIGHT_MODULE || "playwright");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");
const root = path.resolve(__dirname, "..");

async function run() {
  const server = http.createServer((req, res) => {
    const target = path.resolve(root, "." + new URL(req.url, "http://localhost").pathname);
    if (!target.startsWith(root + path.sep)) return res.writeHead(403).end();
    if (req.url === "/favicon.ico") return res.writeHead(204).end();
    try {
      let body = fs.readFileSync(target);
      if (target === path.join(root, "renderer/app.js")) {
        body = body.toString().replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
      }
      res.setHeader(
        "Content-Type",
        target.endsWith(".js") ? "text/javascript" : target.endsWith(".css") ? "text/css" : "text/html"
      );
      res.end(body);
    } catch {
      res.writeHead(404).end();
    }
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  let browser;
  try {
    browser = await chromium.launch({
      executablePath: process.env.MORROW_CHROMIUM || "/usr/bin/chromium",
      args: ["--no-sandbox"],
    });
    const page = await browser.newPage({
      timezoneId: "Asia/Hong_Kong",
      viewport: { width: 1024, height: 720 },
      reducedMotion: "reduce",
    });
    const errors = [];
    const external = [];
    page.on("pageerror", (error) => errors.push(error.message));
    await page.route("**/*", (route) => {
      if (new URL(route.request().url()).origin === `http://127.0.0.1:${server.address().port}`) {
        return route.continue();
      }
      external.push(route.request().url());
      return route.abort();
    });
    await page.addInitScript(() => {
      window.morrow = { on() {}, invoke() { throw new Error("Live IPC forbidden"); } };
    });
    await page.goto(`http://127.0.0.1:${server.address().port}/renderer/index.html`);

    await page.evaluate(async () => {
      localStorage.setItem("morrow.calendarChecks", JSON.stringify({ box: ["personal", "work"] }));
      state.accounts = [
        { id: "box", email: "box@example.invalid", platform: "imap", imapSmtpProfile: "gmail", folders: { primary: [], more: [] } },
      ];
      state.accountId = state.calendarAccountId = "box";
      state.calendarCursor = new Date(2026, 9, 1);
      state.view = "calendar";
      globalThis.calendarCalls = [];
      call = async (channel, payload) => {
        calendarCalls.push({ channel, payload });
        if (channel === "calendar:status") return { accounts: [{ id: "box", calendar: true }] };
        if (channel === "calendar:list") {
          const isOctober = payload.timeMin === monthRange(2026, 9).timeMin;
          return {
            api: true,
            accountId: payload.accountId,
            calendars: [
              { id: "personal", name: "Personal" },
              { id: "work", name: "Work" },
              { id: "holidays", name: "Holidays" },
            ],
            calendarIds: ["personal", "work"],
            events: isOctober
              ? [
                  {
                    id: "ev-unchecked",
                    calendarId: "holidays",
                    title: "Evening Pottery",
                    location: "Community Hall",
                    start: "2026-10-08T18:00:00",
                    end: "2026-10-08T19:00:00",
                    allDay: false,
                  },
                  {
                    id: "ev-late-work",
                    calendarId: "work",
                    title: "Evening Pottery",
                    location: "Room 204",
                    description: "secret-only-description",
                    start: "2026-10-29T18:00:00",
                    end: "2026-10-29T19:00:00",
                    allDay: false,
                  },
                  {
                    id: "ev-early-personal",
                    calendarId: "personal",
                    title: "Evening Pottery",
                    location: "Studio A",
                    start: "2026-10-27T18:00:00",
                    end: "2026-10-27T19:00:00",
                    allDay: false,
                  },
                  {
                    id: "ev-venue",
                    calendarId: "work",
                    title: "Equipment Demo",
                    location: "Loading Dock East",
                    meetingLink: "https://meet.example.invalid/pottery-hidden",
                    start: "2026-10-20T10:00:00",
                    end: "2026-10-20T11:00:00",
                    allDay: false,
                  },
                ]
              : [],
          };
        }
        throw new Error("Unexpected IPC " + channel);
      };
      wire();
      showPrimary("calendar", "calendar-panel");
      await loadCalendar();
      calendarCalls.length = 0;
    });

    const input = page.locator("#calendar-search-input");
    const scope = page.locator("#calendar-search-scope");
    const results = page.locator("#calendar-search-results");
    const detail = page.locator("#calendar-detail");

    assert.equal(await scope.isVisible(), true);
    assert.match(await scope.innerText(), /Current mailbox · Loaded month only/);

    await input.focus();
    await page.keyboard.type("pottery");
    await results.waitFor({ state: "visible" });
    const resultButtons = results.locator("button.calendar-search-result");
    assert.equal(await resultButtons.count(), 2);
    assert.equal(await resultButtons.nth(0).getAttribute("data-event-id"), "ev-early-personal");
    assert.equal(await resultButtons.nth(1).getAttribute("data-event-id"), "ev-late-work");
    assert.match(await resultButtons.nth(0).innerText(), /Personal/);
    assert.match(await resultButtons.nth(1).innerText(), /Work/);

    await page.keyboard.press("ArrowDown");
    await page.keyboard.press("ArrowDown");
    await page.keyboard.press("Enter");
    await detail.waitFor({ state: "visible" });
    assert.match(await detail.innerText(), /Evening Pottery/);
    assert.match(await detail.innerText(), /Room 204/);
    assert.match(await detail.innerText(), /Work/);
    assert.equal(await detail.evaluate((el) => el === document.activeElement), true);

    await page.locator("#calendar-next").click();
    await page.waitForFunction(() => document.querySelector("#calendar-heading")?.textContent?.includes("November"));
    assert.equal(await input.inputValue(), "");
    assert.equal(await results.isVisible(), false);

    await page.locator("#calendar-prev").click();
    await page.waitForFunction(() => document.querySelector("#calendar-heading")?.textContent?.includes("October"));
    await page.evaluate(() => { calendarCalls.length = 0; });
    await input.focus();
    await page.keyboard.type("loading dock");
    await results.waitFor({ state: "visible" });
    assert.equal(await resultButtons.count(), 1);
    assert.equal(await resultButtons.nth(0).getAttribute("data-event-id"), "ev-venue");

    await input.fill("no-match-anywhere");
    await results.locator(".calendar-search-empty").waitFor({ state: "visible" });
    assert.match(await results.innerText(), /No matching events in the loaded month/);
    assert.deepEqual(await page.evaluate(() => calendarCalls), []);

    await page.keyboard.press("Escape");
    assert.equal(await input.inputValue(), "");
    assert.equal(await results.isVisible(), false);

    await page.evaluate(() => showFeatures());
    await page.locator("#features-expand-all").click();
    assert.match(await page.locator("#features-catalog").innerText(), /Search loaded month in Calendar/);

    assert.deepEqual(errors, []);
    assert.deepEqual(external, []);
    console.log("calendar-search-browser-ok (Chromium keyboard search, scope, sort order, detail focus, month clear, zero-IPC no-result)");
  } finally {
    if (browser) await browser.close();
    server.close();
  }
}

run().catch((error) => {
  console.error(error);
  process.exit(1);
});
