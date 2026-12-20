"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const { test } = require("node:test");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");

test("Activity filters only the supplied audit window without IPC", async t => {
  const { window } = new JSDOM(fs.readFileSync(require.resolve("../renderer/index.html"), "utf8"));
  t.after(() => window.close());
  const { document } = window;
  const a = "bot-aaaa-1", b = "bot-bbbb-2", deleted = "bot-gone-3";
  const at = "2026-12-19T02:00:00Z";
  const row = (auditId, clientId, operation, code) => ({ auditId, clientId, operation, code, at, accountId: "shared" });
  const access = {
    grants: [
      { clientId: a, label: " Triage ", platform: "hermes_agent", live: true },
      { clientId: b, label: "Triage", platform: "hermes_agent", revokedAt: at },
      { clientId: "no-calls", label: "Idle", platform: "mcp_agent" },
    ],
    accounts: [{ accountId: "shared", email: "work@example.test" }],
    audit: [
      row("ack-202", a, "proactive.mail_digest", "HERMES_HTTP_202"),
      row("limited", deleted, "mail.search_cached", "RATE_LIMITED"),
      row("pending", b, "mail.mark_read", "WRITE_OUTCOME_UNCONFIRMED"),
      row("list", a, "mail.list_cached", "OK"),
      row("batch", b, "mail.archive_batch", "OK"),
      row("send", a, "mail.send", "OK"),
      row("ack-200", undefined, "proactive.mail_digest", "HERMES_HTTP_200"),
      row("legacy-202", "", "<img src=x>", "WEBHOOK_HTTP_202"),
    ],
    sends: [{ auditId: "receipt-outside-window", accountId: "shared" }],
  };
  const calls = [];
  window.morrow = { async invoke(channel) {
    calls.push(channel);
    assert.equal(channel, "bot:getAccess");
    return { success: true, data: access };
  } };
  const ui = renderer({ window, document, navigator: window.navigator, access });
  await ui.run("wireBot(); loadBotAccess()");
  assert.deepEqual(calls.splice(0), ["bot:getAccess"]);

  const get = id => document.getElementById(id);
  const bot = get("bot-audit-filter-bot"), outcome = get("bot-audit-filter-outcome");
  const list = get("bot-audit"), caption = get("bot-audit-window");
  const change = (select, value) => {
    select.value = value;
    assert.equal(select.value, value);
    select.dispatchEvent(new window.Event("change", { bubbles: true }));
  };
  const ids = nodes => Array.from(nodes, item => item.textContent.split(" · ")[0]);
  get("bot-tab-activity").click();
  assert.equal(get("bot-panel-activity").hidden, false);
  assert.deepEqual(Array.from(bot.options, option => [option.value, option.textContent]), [
    ["", "All bots"],
    [a, "Triage · Hermes Agent (active · bot-aaaa)"],
    [b, "Triage · Hermes Agent (revoked · bot-bbbb)"],
    ["no-calls", "Idle · MCP agent"],
    [deleted, "Deleted bot (bot-gone)"],
    ["__unattributed__", "Unattributed (legacy entries)"],
  ]);
  assert.equal(caption.textContent, "8 matching of 8 recent calls (window: latest 8 entries).");
  const fold = get("bot-audit-routine-fold");
  assert.equal(fold.open, false);
  assert.match(fold.querySelector("summary").textContent, /^Routine completed calls \(3\) · latest /);
  assert.deepEqual(ids(fold.querySelectorAll("li")), ["list", "batch", "send"]);
  assert.deepEqual(ids(Array.from(list.children).slice(0, -1)), ["ack-202", "limited", "pending", "ack-200", "legacy-202"]);
  assert.match(list.textContent, /Hermes HTTP 202 accepted for handling \(queued or buffered\); agent completion unverified/);
  assert.match(list.textContent, /Outcome unverified — check receipts above \(WRITE_OUTCOME_UNCONFIRMED\)/);
  assert.match(list.textContent, /<img src=x> · HTTP 202 accepted for handling; agent completion unverified/);
  assert.equal(list.querySelector("img"), null);
  assert.doesNotMatch(list.textContent, /receipt-outside-window/);

  change(bot, b);
  change(outcome, "routine");
  assert.deepEqual(ids(list.children), ["batch"]);
  assert.match(list.textContent, /Archive messages \(mail.archive_batch\) · Accepted locally — check receipts above for mailbox confirmation \(OK\) · work@example.test \(shared\)/);
  assert.ok(list.textContent.includes(ui.run(`shownWhen(new Date("${at}"))`)));
  change(bot, a);
  assert.deepEqual(ids(list.children), ["list", "send"]);
  assert.equal(get("bot-audit-routine-fold"), null);
  change(outcome, "failed");
  assert.equal(list.textContent, "No matches in current window (latest 8 recent calls).");
  change(bot, deleted);
  assert.deepEqual(ids(list.children), ["limited"]);
  assert.match(list.textContent, /Deleted bot \(bot-gone\).*Rate limit reached \(RATE_LIMITED\)/);
  ui.run("paintBotAccess(access)");
  assert.equal(bot.value, deleted);
  assert.equal(outcome.value, "failed");
  change(bot, "__unattributed__");
  change(outcome, "attention");
  assert.deepEqual(ids(list.children), ["ack-200", "legacy-202"]);
  assert.match(list.textContent, /Unattributed \(legacy entry\).*200 acknowledged.*duplicate, ignored or direct delivery.*agent completion unverified/);

  change(bot, deleted);
  ui.run("paintBotAccess({ ...access, audit: access.audit.slice(0, 1) })");
  assert.equal(bot.value, "");
  assert.equal(caption.textContent, "1 matching of 1 recent calls (window: latest 8 entries).");
  ui.run('paintBotAudit([{ operation: "proactive.mail_digest", code: "HERMES_HTTP_200" }])');
  assert.match(list.textContent, /Time not recorded · Unattributed \(legacy entry\).*200 acknowledged.*agent completion unverified · no mailbox/);
  change(bot, "__unattributed__");
  ui.run("paintBotAccess({ ...access, audit: [] })");
  assert.equal(bot.value, "__unattributed__");
  assert.equal(list.textContent, "No recent bot calls.");
  assert.equal(caption.textContent, "Showing up to the latest 8 recent calls on this computer.");
  assert.deepEqual(calls, []);
});
