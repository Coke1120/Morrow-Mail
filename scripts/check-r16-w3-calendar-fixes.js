// Offline and optional Chromium CDP regressions for R16-W3 calendar fixes:
// 1. Account switch clears stale detail/create/pick and blocks cross-account openCalendarEditor
// 2. Non-UTC monthRange boundary events stay out of calendarView, grid, and Agenda
// 3. Cancel during pending write surfaces calendarWritePending errors on Save and Delete
// 4. Cross-day timed events show both start and end dates in formatEventDetailWhen
"use strict";

const assert = require("node:assert/strict");
const { spawn, spawnSync } = require("node:child_process");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");
const { renderer } = require("./check-ux-workflows");

const root = path.resolve(__dirname, "..");

function makeDomFixture() {
  const nodes = new Map();
  const rootEl = createElem("body", "");

  function matches(el, sel) {
    if (sel === ".calendar-grid") return el.classList.contains("calendar-grid");
    if (sel === ".calendar-day-events") return el.classList.contains("calendar-day-events");
    if (sel === ".calendar-num") return el.classList.contains("calendar-num");
    if (sel === ".mini-day") return el.classList.contains("mini-day");
    if (sel === ".agenda-item") return el.classList.contains("agenda-item");
    if (sel === "[data-day]") return el.dataset.day !== undefined;
    if (sel === "[data-event-key]") return el.dataset.eventKey !== undefined;
    if (sel === "input") return el.tagName === "INPUT";
    if (sel === "dialog[open]") return el.tagName === "DIALOG" && el.open;
    return false;
  }

  function createElem(tag, id = "") {
    const classes = new Set();
    const el = {
      tagName: tag.toUpperCase(),
      id,
      children: [],
      parentNode: null,
      dataset: {},
      style: { setProperty() {}, removeProperty() {} },
      attrs: new Map(),
      listeners: new Map(),
      hidden: false,
      disabled: false,
      open: false,
      checked: false,
      readOnly: false,
      value: "",
      textContent: "",
      title: "",
      type: "",
      tabIndex: 0,
      classList: {
        add: (...names) => names.forEach((n) => classes.add(n)),
        remove: (...names) => names.forEach((n) => classes.delete(n)),
        toggle: (name, force) => {
          const on = force === undefined ? !classes.has(name) : !!force;
          if (on) classes.add(name);
          else classes.delete(name);
          return on;
        },
        contains: (name) => classes.has(name),
      },
      get className() { return [...classes].join(" "); },
      set className(v) {
        classes.clear();
        for (const token of String(v || "").split(/\s+/).filter(Boolean)) classes.add(token);
      },
      get options() { return this.children.filter((c) => c.tagName === "OPTION"); },
      setAttribute(k, v) { this.attrs.set(k, String(v)); },
      getAttribute(k) { return this.attrs.has(k) ? this.attrs.get(k) : null; },
      removeAttribute(k) { this.attrs.delete(k); },
      appendChild(child) {
        if (child.parentNode) {
          const idx = child.parentNode.children.indexOf(child);
          if (idx >= 0) child.parentNode.children.splice(idx, 1);
        }
        child.parentNode = this;
        this.children.push(child);
        return child;
      },
      append(...items) { items.forEach((item) => this.appendChild(item)); },
      insertBefore(node, ref) {
        if (!ref) return this.appendChild(node);
        if (node.parentNode) {
          const old = node.parentNode.children.indexOf(node);
          if (old >= 0) node.parentNode.children.splice(old, 1);
        }
        const idx = this.children.indexOf(ref);
        node.parentNode = this;
        if (idx >= 0) this.children.splice(idx, 0, node);
        else this.children.push(node);
        return node;
      },
      remove() {
        if (!this.parentNode) return;
        const idx = this.parentNode.children.indexOf(this);
        if (idx >= 0) this.parentNode.children.splice(idx, 1);
        this.parentNode = null;
      },
      replaceChildren(...items) {
        this.children.forEach((c) => { c.parentNode = null; });
        this.children = [];
        items.forEach((item) => this.appendChild(item));
      },
      addEventListener(type, fn) {
        if (!this.listeners.has(type)) this.listeners.set(type, []);
        this.listeners.get(type).push(fn);
      },
      dispatchEvent(ev) {
        const event = ev || {};
        event.target = event.target || this;
        for (const fn of this.listeners.get(event.type) || []) fn(event);
      },
      click() { this.dispatchEvent({ type: "click" }); },
      focus() { document.activeElement = this; },
      select() {},
      scrollIntoView() {},
      closest() { return null; },
      cloneNode(deep) {
        const copy = createElem(this.tagName.toLowerCase(), "");
        copy.className = this.className;
        for (const [k, v] of this.attrs.entries()) copy.attrs.set(k, v);
        if (deep) {
          for (const child of this.children) copy.appendChild(child.cloneNode(true));
        }
        return copy;
      },
      showModal() { this.open = true; },
      close() {
        this.open = false;
        this.dispatchEvent({ type: "close" });
      },
      querySelector(sel) { return this.querySelectorAll(sel)[0] || null; },
      querySelectorAll(sel) {
        const out = [];
        const walk = (cur) => {
          for (const child of cur.children) {
            if (matches(child, sel)) out.push(child);
            walk(child);
          }
        };
        walk(this);
        return out;
      },
    };
    return el;
  }

  function node(id) {
    if (!nodes.has(id)) {
      const tag = id.includes("dialog") || id === "confirm" ? "dialog"
        : id === "calendar-pick" || id === "calendar-account" ? "select"
        : "div";
      const el = createElem(tag, id);
      nodes.set(id, el);
      rootEl.appendChild(el);
    }
    return nodes.get(id);
  }

  const document = {
    activeElement: null,
    documentElement: createElem("html", ""),
    createElement: (tag) => createElem(tag, ""),
    createElementNS: (_ns, tag) => createElem(tag, ""),
    getElementById: node,
    querySelector: (sel) => {
      if (sel === "dialog[open]") return [...nodes.values()].find((n) => n.tagName === "DIALOG" && n.open) || null;
      if (sel === "label[for='calendar-end']") return node("__end-label");
      return rootEl.querySelector(sel);
    },
    querySelectorAll: (sel) => rootEl.querySelectorAll(sel),
    addEventListener() {},
  };

  for (const id of [
    "calendar-panel", "calendar-heading", "calendar-status", "calendar-layout",
    "calendar-side", "calendar-mini", "calendar-list", "calendar-agenda",
    "calendar-main", "calendar-search", "calendar-search-input", "calendar-search-clear",
    "calendar-search-results", "calendar-body", "calendar-detail",
    "calendar-account", "calendar-grant", "calendar-add", "calendar-prev", "calendar-next", "calendar-today",
    "calendar-event-dialog", "calendar-create", "calendar-dialog-title",
    "calendar-reader-source", "calendar-reader-mailbox", "calendar-reader-excerpt", "calendar-reader-timing",
    "calendar-event-title", "calendar-title-note", "calendar-pick", "calendar-location",
    "calendar-description", "calendar-description-note", "calendar-all-day", "calendar-start", "calendar-end",
    "calendar-overlap-status", "calendar-form-status", "calendar-save", "calendar-delete", "calendar-cancel",
    "confirm", "status",
  ]) {
    node(id);
  }

  const storage = new Map();
  const ui = renderer({
    document,
    localStorage: {
      getItem: (k) => (storage.has(String(k)) ? storage.get(String(k)) : null),
      setItem: (k, v) => storage.set(String(k), String(v)),
      removeItem: (k) => storage.delete(String(k)),
    },
  });
  vm.runInContext(fs.readFileSync(path.join(root, "shared/display-format.js"), "utf8"), ui.context);
  vm.runInContext(fs.readFileSync(path.join(root, "renderer/calendar-search.js"), "utf8"), ui.context);
  ui.run(`
    globalThis.morrowDisplayFormat = window.morrowDisplayFormat;
    globalThis.morrowCalendarSearch = window.morrowCalendarSearch;
  `);

  const source = fs.readFileSync(path.join(root, "renderer/app.js"), "utf8");
  for (const pattern of [
    /\$\("calendar-create"\)\.addEventListener\("submit", submitCalendarForm\);/,
    /\$\("calendar-delete"\)\.addEventListener\("click", \(\) => runGuardedCalendarDelete\(calendarEditingIdentity\)\);/,
    /\$\("calendar-cancel"\)\.addEventListener\("click", \(\) => \{[\s\S]*?\r?\n  \}\);/,
    /\$\("calendar-event-dialog"\)\.addEventListener\("close", \(\) => \{[\s\S]*?\r?\n  \}\);/,
    /\$\("calendar-account"\)\.addEventListener\("change", \(\) => \{[\s\S]*?\r?\n  \}\);/,
  ]) {
    const match = source.match(pattern);
    assert.ok(match, `Expected listener in renderer/app.js matching ${pattern}`);
    ui.run(match[0]);
  }

  ui.run(`
    setPageBusy = () => {};
    afterPaint = (fn) => fn();
    openDialog = (id) => $(id).showModal();
    closeDialog = (id) => $(id).close();
    globalThis.notices = [];
    showStatus = (msg, error) => notices.push({ msg, error: !!error });
    state.accounts = [
      { id: "acctA", email: "alice@example.invalid", platform: "imap", authKind: "oauth2", imapSmtpProfile: "gmail", folders: { primary: [], more: [] } },
      { id: "acctB", email: "bob@example.invalid", platform: "imap", authKind: "oauth2", imapSmtpProfile: "gmail", folders: { primary: [], more: [] } },
    ];
    state.accountId = state.calendarAccountId = "acctA";
    state.calendarCursor = new Date(2026, 11, 18);
    state.calendarFocusDay = "2026-12-18";
    state.view = "calendar";
    state.prefs = { timeFormat: "12h", dateFormat: "us" };
  `);

  return { ui, node, document };
}

async function testAccountSwitchClearsDetailAndBlocksCrossAccountCreate() {
  const { ui, node } = makeDomFixture();
  ui.run(`
    globalThis.ipcCalls = [];
    globalThis.resolveB = null;
    call = async (ch, payload) => {
      ipcCalls.push({ ch, payload });
      if (ch === "calendar:status") return { accounts: [{ id: "acctA", calendar: true }, { id: "acctB", calendar: true }] };
      if (ch === "calendar:list" && payload.accountId === "acctA") {
        return {
          api: true,
          accountId: "acctA",
          calendars: [{ id: "cal-alpha-only", name: "Alpha Work" }],
          calendarIds: ["cal-alpha-only"],
          events: [{
            id: "evA1",
            calendarId: "cal-alpha-only",
            title: "Alpha Event",
            start: "2026-12-18T09:00:00Z",
            end: "2026-12-18T10:00:00Z",
            allDay: false,
          }],
          truncated: false,
          timeMin: payload.timeMin,
          timeMax: payload.timeMax,
        };
      }
      if (ch === "calendar:list" && payload.accountId === "acctB") {
        return new Promise((resolve) => { globalThis.resolveB = resolve; });
      }
      if (ch === "calendar:createEvent") return { id: "created-1" };
      return {};
    };
  `);

  await ui.run("loadCalendar()");
  ui.run(`selectCalendarEvent({
    id: "evA1",
    calendarId: "cal-alpha-only",
    title: "Alpha Event",
    start: "2026-12-18T09:00:00Z",
    end: "2026-12-18T10:00:00Z",
    allDay: false,
  })`);
  assert.equal(node("calendar-detail").hidden, false);
  assert.equal(node("calendar-add").disabled, false);
  assert.equal(node("calendar-pick").value, "cal-alpha-only");
  assert.equal(ui.run(`calendarKeepsMonth(null, { id: "acctB" })`), false);

  const accountSel = node("calendar-account");
  accountSel.value = "acctB";
  accountSel.dispatchEvent({ type: "change" });
  await Promise.resolve();

  assert.equal(node("calendar-detail").hidden, true, "switching account must hide prior account details immediately");
  assert.equal(node("calendar-add").disabled, true, "switching account must lock Create while loading");
  assert.equal(node("calendar-pick").value, "", "switching account must clear prior calendar options");
  assert.equal(node("calendar-pick").options.length, 0);
  assert.equal(node("calendar-body").querySelectorAll("[data-event-key]").length, 0, "grid must not keep prior account events");
  assert.equal(node("calendar-agenda").querySelectorAll(".agenda-item").length, 0, "agenda must not keep prior account events");

  ui.run("notices.length = 0");
  ui.run(`openCalendarEditor(null, "2026-12-18")`);
  assert.equal(node("calendar-event-dialog").open, false, "create mode must stay blocked until target account payload loads");
  assert.equal(ui.run("notices.some((n) => n.error && n.msg.includes('finish loading'))"), true);
  assert.equal(ui.run(`ipcCalls.filter((c) => c.ch === "calendar:createEvent").length`), 0);

  ui.run(`resolveB({
    api: true,
    accountId: "acctB",
    calendars: [{ id: "cal-beta-only", name: "Beta Work" }],
    calendarIds: ["cal-beta-only"],
    events: [],
    truncated: false,
  })`);
  await new Promise((r) => setTimeout(r, 15));

  assert.equal(node("calendar-add").disabled, false);
  assert.equal(node("calendar-pick").value, "cal-beta-only");
  ui.run(`openCalendarEditor(null, "2026-12-18")`);
  assert.equal(node("calendar-event-dialog").open, true);
  assert.equal(node("calendar-pick").value, "cal-beta-only");
}

function testNonUtcBoundaryEventsExcludedFromAgendaAndView() {
  for (const withSearchModule of [true, false]) {
    const { ui, node } = makeDomFixture();
    if (!withSearchModule) {
      ui.run("morrowCalendarSearch = undefined");
    }
    ui.run(`
      state.calendarIds = ["primary"];
      state.calendarCursor = new Date(2026, 11, 18);
      paintCalendar({
        api: true,
        accountId: "acctA",
        calendars: [{ id: "primary", name: "Primary" }],
        calendarIds: ["primary"],
        events: [
          { id: "nov30", calendarId: "primary", title: "Nov 30 AllDay", start: "2026-11-30", end: "2026-12-01", allDay: true },
          { id: "jan1", calendarId: "primary", title: "Jan 1 AllDay", start: "2027-01-01", end: "2027-01-02", allDay: true },
        ],
        truncated: false,
        timeMin: "2026-11-30T16:00:00.000Z",
        timeMax: "2026-12-31T16:00:00.000Z",
      });
    `);
    assert.equal(node("calendar-body").querySelectorAll("[data-event-key]").length, 0);
    assert.equal(node("calendar-agenda").querySelectorAll(".agenda-item").length, 0);
    assert.equal(node("calendar-status").textContent, "No events this month.");
    assert.match(node("calendar-agenda").children[0].textContent, /No events this month/);

    ui.run(`
      paintCalendar({
        api: true,
        accountId: "acctA",
        calendars: [{ id: "primary", name: "Primary" }],
        calendarIds: ["primary"],
        events: [
          { id: "nov30", calendarId: "primary", title: "Nov 30 AllDay", start: "2026-11-30", end: "2026-12-01", allDay: true },
          { id: "span-nov-dec", calendarId: "primary", title: "Spanning Event", start: "2026-11-30", end: "2026-12-02", allDay: true },
          { id: "dec15", calendarId: "primary", title: "Mid Month", start: "2026-12-15T09:00:00Z", end: "2026-12-15T10:00:00Z", allDay: false },
          { id: "jan1", calendarId: "primary", title: "Jan 1 AllDay", start: "2027-01-01", end: "2027-01-02", allDay: true },
        ],
        truncated: false,
      });
    `);
    const agendaIds = node("calendar-agenda").querySelectorAll(".agenda-item").map((el) => el.dataset.eventId);
    assert.deepEqual(agendaIds, ["span-nov-dec", "dec15"]);
    assert.equal(node("calendar-status").textContent, "");
  }
}

async function testCancelDuringPendingWriteSurfacesPendingStatusOnSaveAndDelete() {
  const { ui, node, document } = makeDomFixture();
  ui.run(`
    globalThis.ipcCalls = [];
    globalThis.resolveSlowCreate = null;
    call = async (ch, payload) => {
      ipcCalls.push({ ch, payload });
      if (ch === "calendar:status") return { accounts: [{ id: "acctA", calendar: true }] };
      if (ch === "calendar:list") {
        return {
          api: true,
          accountId: "acctA",
          calendars: [{ id: "primary", name: "Primary" }],
          calendarIds: ["primary"],
          events: [{
            id: "ev1",
            calendarId: "primary",
            title: "Existing",
            start: "2026-12-18T09:00:00Z",
            end: "2026-12-18T10:00:00Z",
            allDay: false,
          }],
          truncated: false,
        };
      }
      if (ch === "calendar:createEvent") {
        return new Promise((resolve) => { globalThis.resolveSlowCreate = resolve; });
      }
      return {};
    };
  `);
  await ui.run("loadCalendar()");

  ui.run(`openCalendarEditor(null, "2026-12-18"); $("calendar-event-title").value = "First Slow Save";`);
  const firstSave = ui.run(`submitCalendarForm({ preventDefault() {} })`);
  node("calendar-cancel").click();
  assert.equal(node("calendar-event-dialog").open, false);
  assert.equal(ui.run("calendarWritePending"), true);
  assert.equal(ui.run("state.busy"), true);

  // Reopen editor and submit while first write is still pending
  ui.run(`notices.length = 0; openCalendarEditor(null, "2026-12-19"); $("calendar-event-title").value = "Second Save";`);
  await ui.run(`submitCalendarForm({ preventDefault() {} })`);
  assert.match(node("calendar-form-status").textContent, /still being confirmed/);
  assert.equal(node("calendar-form-status").classList.contains("error"), true);
  assert.equal(document.activeElement, node("calendar-form-status"));
  assert.equal(ui.run("notices.some((n) => n.error && n.msg.includes('still being confirmed'))"), true);

  // Click Delete inside editor while write is still pending
  node("calendar-cancel").click();
  ui.run(`notices.length = 0; openCalendarEditor({
    id: "ev1", calendarId: "primary", title: "Existing",
    start: "2026-12-18T09:00:00Z", end: "2026-12-18T10:00:00Z", allDay: false,
  });`);
  node("calendar-delete").click();
  assert.match(node("calendar-form-status").textContent, /still being confirmed/);
  assert.equal(ui.run("notices.some((n) => n.error && n.msg.includes('still being confirmed'))"), true);

  // Click Delete from detail pane while write is still pending
  node("calendar-cancel").click();
  ui.run(`notices.length = 0; selectCalendarEvent({
    id: "ev1", calendarId: "primary", title: "Existing",
    start: "2026-12-18T09:00:00Z", end: "2026-12-18T10:00:00Z", allDay: false,
  });`);
  const detailDeleteBtn = node("calendar-detail").children
    .flatMap((c) => c.children)
    .find((c) => c.tagName === "BUTTON" && c.textContent === "Delete");
  assert.ok(detailDeleteBtn, "Expected Delete button in calendar-detail");
  detailDeleteBtn.click();
  assert.equal(ui.run("notices.some((n) => n.error && n.msg.includes('still being confirmed'))"), true);
  assert.equal(ui.run(`ipcCalls.filter((c) => c.ch === "calendar:createEvent").length`), 1);
  assert.equal(ui.run(`ipcCalls.filter((c) => c.ch === "calendar:deleteEvent").length`), 0);

  ui.run(`resolveSlowCreate({ id: "slow-1" })`);
  await firstSave;
  assert.equal(ui.run("calendarWritePending"), false);
  assert.equal(ui.run("state.busy"), false);
}

function testCrossDayTimedEventDetailIncludesEndDate() {
  const { ui, node } = makeDomFixture();
  const sameDay = ui.run(`formatEventDetailWhen({
    id: "same-day",
    calendarId: "primary",
    title: "Standup",
    start: "2026-12-18T09:00:00.000Z",
    end: "2026-12-18T10:00:00.000Z",
    allDay: false,
  })`);
  const crossDay = ui.run(`formatEventDetailWhen({
    id: "cross-day",
    calendarId: "primary",
    title: "Overnight Conference",
    start: "2026-12-18T22:00:00.000Z",
    end: "2026-12-20T02:00:00.000Z",
    allDay: false,
  })`);
  if (process.env.TZ === "Asia/Hong_Kong") {
    assert.equal(sameDay, "Fri, Dec 18, 2026 · 5:00 PM–6:00 PM");
    assert.equal(crossDay, "Sat, Dec 19, 2026 · 6:00 AM – Sun, Dec 20, 2026 · 10:00 AM");
    ui.run(`
      state.prefs = { timeFormat: "24h", dateFormat: "yyyy-mm-dd" };
      paintCalendarDetail({
        id: "cross-day",
        calendarId: "primary",
        title: "Overnight Conference",
        start: "2026-12-18T22:00:00.000Z",
        end: "2026-12-20T02:00:00.000Z",
        allDay: false,
      }, "Primary");
    `);
    const textOf = (el) => [el.textContent, ...el.children.map(textOf)].filter(Boolean).join(" ");
    const renderedWhen = textOf(node("calendar-detail"));
    assert.match(renderedWhen, /2026-12-19 · 06:00 – 2026-12-20 · 10:00/);
  } else {
    assert.ok(crossDay.includes("–"), "cross-day detail must include range separator");
    assert.notEqual(
      ui.run(`localDateStamp(new Date("2026-12-18T22:00:00.000Z"))`),
      ui.run(`localDateStamp(new Date("2026-12-20T02:00:00.000Z"))`),
    );
    assert.equal(crossDay.split("·").length >= 3, true, "cross-day timed event includes both dates and times");
  }
}

async function runTimezoneSuite() {
  testNonUtcBoundaryEventsExcludedFromAgendaAndView();
  testCrossDayTimedEventDetailIncludesEndDate();
}

async function runCdpVerification() {
  const chromePath = process.env.MORROW_CHROMIUM || process.env.CHROMIUM || "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
  if (!fs.existsSync(chromePath)) throw new Error(`Chrome binary not found at ${chromePath}`);
  const appSource = fs.readFileSync(path.join(root, "renderer/app.js"), "utf8").replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
  const server = http.createServer((req, res) => {
    const pathname = new URL(req.url, "http://127.0.0.1").pathname;
    if (pathname === "/favicon.ico") { res.writeHead(204).end(); return; }
    const target = path.resolve(root, "." + decodeURI(pathname));
    if (!target.startsWith(path.join(root, "renderer") + path.sep) && !target.startsWith(path.join(root, "shared") + path.sep)) {
      res.writeHead(403).end();
      return;
    }
    try {
      let data = fs.readFileSync(target);
      if (target === path.join(root, "renderer", "app.js")) data = Buffer.from(appSource, "utf8");
      const ext = path.extname(target);
      const mime = ext === ".js" ? "text/javascript; charset=utf-8"
        : ext === ".css" ? "text/css; charset=utf-8"
        : ext === ".html" ? "text/html; charset=utf-8"
        : ext === ".svg" ? "image/svg+xml"
        : "application/octet-stream";
      res.setHeader("Content-Type", mime);
      res.end(data);
    } catch {
      res.writeHead(404).end();
    }
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const baseUrl = `http://127.0.0.1:${server.address().port}`;
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-r16-w3-cdp-"));
  const chrome = spawn(
    chromePath,
    ["--headless=new", "--no-sandbox", "--disable-gpu", "--remote-debugging-port=0", `--user-data-dir=${userDataDir}`, "about:blank"],
    { stdio: ["ignore", "pipe", "pipe"] },
  );
  let ws = null;
  try {
    const wsUrl = await new Promise((resolve, reject) => {
      const timeout = setTimeout(() => reject(new Error("Timed out waiting for Chrome DevTools WS URL")), 10000);
      let stderr = "";
      chrome.stderr.on("data", (chunk) => {
        stderr += chunk.toString("utf8");
        const match = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/);
        if (match) { clearTimeout(timeout); resolve(match[1]); }
      });
      chrome.once("exit", (code) => { clearTimeout(timeout); reject(new Error(`Chrome exited early (${code})`)); });
    });
    const targets = await (await fetch(wsUrl.replace(/^ws:/, "http:").replace(/\/devtools\/browser\/.*$/, "/json/list"))).json();
    const pageTarget = targets.find((t) => t.type === "page");
    assert.ok(pageTarget && pageTarget.webSocketDebuggerUrl);
    ws = new WebSocket(pageTarget.webSocketDebuggerUrl);
    await new Promise((resolve, reject) => {
      ws.addEventListener("open", resolve, { once: true });
      ws.addEventListener("error", reject, { once: true });
    });
    let msgId = 0;
    const pending = new Map();
    ws.addEventListener("message", (event) => {
      const msg = JSON.parse(event.data);
      if (msg.id && pending.has(msg.id)) {
        const { resolve, reject } = pending.get(msg.id);
        pending.delete(msg.id);
        if (msg.error) reject(new Error(msg.error.message));
        else resolve(msg.result);
      }
    });
    const cdp = (method, params = {}) => new Promise((resolve, reject) => {
      const id = ++msgId;
      pending.set(id, { resolve, reject });
      ws.send(JSON.stringify({ id, method, params }));
    });
    const evalPage = async (expression) => {
      const res = await cdp("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true });
      if (res.exceptionDetails) throw new Error(res.exceptionDetails.exception?.description || res.exceptionDetails.text);
      return res.result?.value;
    };
    await cdp("Runtime.enable");
    await cdp("Page.enable");
    await cdp("Emulation.setTimezoneOverride", { timezoneId: "Asia/Hong_Kong" });
    await cdp("Page.addScriptToEvaluateOnNewDocument", {
      source: `(() => {
        window.__cdpIpc = [];
        window.__cdpResolveB = null;
        window.__cdpResolveWrite = null;
        window.morrow = {
          on() {},
          invoke: async (ch, p = {}) => {
            window.__cdpIpc.push({ ch, p });
            if (ch === "mail:listAccounts") {
              return { success: true, data: [
                { id: "acctA", email: "alice@fixture.invalid", platform: "imap", authKind: "oauth2", imapSmtpProfile: "gmail", folders: { primary: [], more: [] } },
                { id: "acctB", email: "bob@fixture.invalid", platform: "imap", authKind: "oauth2", imapSmtpProfile: "gmail", folders: { primary: [], more: [] } },
              ] };
            }
            if (ch === "mail:localFolders") return { success: true, data: null };
            if (ch === "calendar:status") return { success: true, data: { accounts: [{ id: "acctA", calendar: true }, { id: "acctB", calendar: true }] } };
            if (ch === "calendar:list" && p.accountId === "acctA") {
              return { success: true, data: {
                api: true, accountId: "acctA",
                calendars: [{ id: "cal-alpha", name: "Alpha" }],
                calendarIds: ["cal-alpha"],
                events: [
                  { id: "nov30", calendarId: "cal-alpha", title: "Nov 30 AllDay", start: "2026-11-30", end: "2026-12-01", allDay: true },
                  { id: "cross-day", calendarId: "cal-alpha", title: "Overnight Conference", start: "2026-12-18T22:00:00.000Z", end: "2026-12-20T02:00:00.000Z", allDay: false },
                ],
                truncated: false,
              } };
            }
            if (ch === "calendar:list" && p.accountId === "acctB") {
              return new Promise((resolve) => { window.__cdpResolveB = resolve; });
            }
            if (ch === "calendar:createEvent") {
              return new Promise((resolve) => { window.__cdpResolveWrite = resolve; });
            }
            if (ch === "config:getTheme") return "light";
            if (ch === "morrow:configGetAccent") return "#193C34";
            if (ch === "morrow:configGetTimeFormat") return "12h";
            if (ch === "morrow:configGetDateFormat") return "us";
            return { success: true, data: {} };
          },
        };
      })();`,
    });
    await cdp("Page.navigate", { url: `${baseUrl}/renderer/index.html` });
    await new Promise((r) => setTimeout(r, 500));
    const result = await evalPage(`(async () => {
      await boot();
      state.calendarCursor = new Date(2026, 11, 18);
      showCalendar();
      await loadCalendar();
      const agendaTitles = [...document.querySelectorAll("#calendar-agenda .agenda-item")].map((el) => el.dataset.eventId);
      document.querySelector("#calendar-agenda .agenda-item")?.click();
      const detailText = document.getElementById("calendar-detail").textContent;

      // Switch to acctB (pending)
      const sel = document.getElementById("calendar-account");
      sel.value = "acctB";
      sel.dispatchEvent(new Event("change", { bubbles: true }));
      await Promise.resolve();
      const detailHiddenOnSwitch = document.getElementById("calendar-detail").hidden;
      const addDisabledOnSwitch = document.getElementById("calendar-add").disabled;
      const pickValueOnSwitch = document.getElementById("calendar-pick").value;
      openCalendarEditor(null, "2026-12-18");
      const editorOpenDuringSwitch = document.getElementById("calendar-event-dialog").open;

      window.__cdpResolveB({ success: true, data: {
        api: true, accountId: "acctB",
        calendars: [{ id: "cal-beta", name: "Beta" }],
        calendarIds: ["cal-beta"],
        events: [{ id: "evB", calendarId: "cal-beta", title: "Beta Event", start: "2026-12-18T10:00:00Z", end: "2026-12-18T11:00:00Z", allDay: false }],
        truncated: false,
      } });
      await new Promise((r) => setTimeout(r, 50));

      // Cancel during pending write, then submit again
      openCalendarEditor(null, "2026-12-18");
      document.getElementById("calendar-event-title").value = "Slow CDP Save";
      const slowSave = submitCalendarForm(new Event("submit", { cancelable: true }));
      document.getElementById("calendar-cancel").click();
      openCalendarEditor(null, "2026-12-19");
      document.getElementById("calendar-event-title").value = "Blocked Second Save";
      await submitCalendarForm(new Event("submit", { cancelable: true }));
      const pendingStatus = document.getElementById("calendar-form-status").textContent;
      window.__cdpResolveWrite({ success: true, data: { id: "cdp-saved" } });
      await slowSave;
      await new Promise((r) => setTimeout(r, 30));

      return {
        agendaTitles,
        detailText,
        detailHiddenOnSwitch,
        addDisabledOnSwitch,
        pickValueOnSwitch,
        editorOpenDuringSwitch,
        pendingStatus,
      };
    })()`);
    assert.deepEqual(result.agendaTitles, ["cross-day"]);
    assert.match(result.detailText, /Sat, Dec 19, 2026 · 6:00 AM – Sun, Dec 20, 2026 · 10:00 AM/);
    assert.equal(result.detailHiddenOnSwitch, true);
    assert.equal(result.addDisabledOnSwitch, true);
    assert.equal(result.pickValueOnSwitch, "");
    assert.equal(result.editorOpenDuringSwitch, false);
    assert.match(result.pendingStatus, /still being confirmed/);
    console.log("cdp-r16-w3-calendar-fixes-ok");
  } finally {
    if (ws) ws.close();
    chrome.kill("SIGKILL");
    server.close();
    fs.rmSync(userDataDir, { recursive: true, force: true, maxRetries: 3 });
  }
}

async function run() {
  await testAccountSwitchClearsDetailAndBlocksCrossAccountCreate();
  await testCancelDuringPendingWriteSurfacesPendingStatusOnSaveAndDelete();
  for (const tz of ["UTC", "Asia/Hong_Kong", "America/New_York"]) {
    const res = spawnSync(process.execPath, [__filename, "--tz"], {
      env: { ...process.env, TZ: tz },
      encoding: "utf8",
      timeout: 5000,
    });
    assert.equal(res.status, 0, `${tz} failed: ${res.stderr || res.stdout}`);
  }
  console.log("r16-w3-calendar-fixes-ok (account switch fence, month-boundary agenda, cancel pending error, cross-day detail)");
}

module.exports = { run };
if (require.main === module) {
  const timer = setTimeout(() => { console.error("Unresolved r16-w3 calendar fixture"); process.exit(1); }, 30000);
  Promise.resolve()
    .then(() => {
      if (process.argv.includes("--tz")) return runTimezoneSuite();
      if (process.argv.includes("--cdp")) return runCdpVerification();
      return run();
    })
    .catch((error) => { console.error(error?.stack || error?.message || String(error)); process.exitCode = 1; })
    .finally(() => clearTimeout(timer));
}
