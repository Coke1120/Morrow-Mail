"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { execFile, execFileSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const { once } = require("node:events");
const { createServer } = require("node:http");
const { promisify } = require("node:util");
const { JSDOM } = require("jsdom");
const { resolveTargetDir } = require("./lib/cargo-target-dir");
const { generateFeatureCatalog } = require("./check-boot-path/feature-catalog");

const root = path.resolve(__dirname, "..");
const renderer = path.join(root, "renderer");
const modulePath = path.join(renderer, "sent-followup.js");
const fixtureMarkup = `<!doctype html><html lang="en"><head><title>Follow-ups fixture</title></head><body>
<main><div id="launch"></div></main>
<dialog id="settings" aria-label="Settings"><div id="settings-mail-panel" hidden><div id="mail-notifications"></div></div></dialog>
</body></html>`;

function installFixture() {
  const now = Date.now();
  let settings = { version: 1, proactiveEnabled: true, awaitingReplyHours: 24, waitingOnOthersDays: 7,
    hideHandledAndCc: true, semanticCheckEnabled: false, proactiveNotifications: { dailyCap: 4 } };
  const calls = [];
  const closed = new Set();
  const rows = Array.from({ length: 7 }, (_, i) => ({
    accountId: i === 6 ? "b" : "a", emailId: "msg-" + i, folderId: "INBOX",
    threadKey: "thread-" + i, closedMessageId: "msg-" + i, closedLastTs: now - i,
    subject: i === 0 ? '<img src=x onerror="bad()">' : "Synthetic " + i,
    mailbox: i === 6 ? "Mailbox B" : "Mailbox A", participant: "sender@fixture.invalid",
    receivedAt: now - 26 * 3_600_000, overdueMs: 7_200_000, canOpen: true,
    ownershipReason: "direct_to", bucket: "awaiting_reply", verificationMode: "rule_only", pushEligible: true,
  }));
  const call = async (channel, payload) => {
    calls.push({ channel, ...payload });
    switch (payload.action) {
      case "list": return [];
      case "getSettings": return { ...settings };
      case "saveSettings": settings = { ...settings, ...payload.settings }; return { ...settings };
      case "overview": return {
        accounts: [{ id: "a", label: "Mailbox A" }, { id: "b", label: "Mailbox B" }],
        sent: [], personal: [], history: [], settings, semanticStatus: { enabled: settings.semanticCheckEnabled },
        awaitingReply: settings.awaitingReplyHours < 48 ? rows.filter(row => !closed.has(row.threadKey)) : [],
        waitingOnOthers: [],
        handledByOthers: [{ ...rows[0], threadKey: "handled", subject: "Colleague replied",
          bucket: "handled_by_others", ownershipReason: "participant_replied", pushEligible: false }],
      };
      case "closeThread": closed.add(payload.threadKey); return { closed: true };
      default: throw new Error("Unexpected fixture action " + payload.action);
    }
  };
  window.followupFixture = { calls, rows, close: closed };
  window.morrowSentFollowups.create({ call, paintOriginal() {} }).installList(document.getElementById("launch"));
}

async function nodeFixture() {
  const dom = new JSDOM(fixtureMarkup, { runScripts: "outside-only", url: "https://fixture.invalid" });
  const { window } = dom;
  try {
    window.HTMLDialogElement.prototype.showModal = function () { this.open = true; };
    window.HTMLDialogElement.prototype.close = function () {
      this.open = false;
      this.dispatchEvent(new window.Event("close"));
    };
    window.eval(fs.readFileSync(modulePath, "utf8"));
    window.eval(`(${installFixture})()`);
    const doc = window.document;
    const fixture = window.followupFixture;
    const tick = () => new Promise(resolve => setImmediate(resolve));
    await tick();
    assert.deepEqual(Array.from(fixture.calls, row => row.action), ["list"]);
    assert.equal(doc.querySelector("#mail-notifications + div").id, "mail-followup-settings");
    doc.querySelector("#launch button").click();
    await tick();
    assert.equal(doc.querySelectorAll("#followups-items-awaiting-your-reply > li").length, 5);
    assert.equal(doc.querySelector("#followups-items-awaiting-your-reply-toggle").textContent, "+2 more");
    assert.equal(doc.querySelector("#followups-handled-drawer").open, false);
    assert.match(doc.querySelector("#followups-handled-drawer").textContent, /Another participant replied/);
    assert.equal(doc.querySelector("#sent-followups-dialog img"), null);
    assert.match(doc.querySelector("#sent-followups-dialog").textContent, /<img src=x/);
    const more = doc.querySelector("#followups-items-awaiting-your-reply-toggle");
    more.click();
    assert.equal(more.getAttribute("aria-expanded"), "true");
    assert.equal(doc.querySelectorAll("#followups-items-awaiting-your-reply-more li").length, 2);
    const filter = doc.querySelector("#followups-mailbox");
    filter.value = "b";
    filter.dispatchEvent(new window.Event("change"));
    assert.equal(doc.querySelectorAll("#followups-items-awaiting-your-reply > li").length, 1);
    assert.match(doc.querySelector("#followups-items-awaiting-your-reply").textContent, /Synthetic 6/);
    doc.querySelector("#followups-items-awaiting-your-reply li button:nth-last-child(2)").click();
    await tick();
    const closed = fixture.calls.find(call => call.action === "closeThread");
    assert.equal(closed.closedReason, "done");
    assert.equal(closed.closedMessageId, "msg-6");
    assert.equal(closed.closedLastTs, fixture.rows[6].closedLastTs);
    assert.equal(doc.querySelector("#followups-items-awaiting-your-reply"), null);
    assert.equal(fixture.calls.filter(call => call.action === "overview" && call.semanticCheck).length, 1);
    doc.querySelector("#sent-followups-close").click();
    doc.querySelector("#settings").showModal();
    doc.querySelector("#settings-mail-panel").hidden = false;
    await tick();
    const fields = doc.querySelectorAll("#mail-followup-settings input, #mail-followup-settings select");
    const slot = doc.querySelector("#mail-followup-notification-slot");
    assert.equal(Array.from(fields).filter(field => !slot.contains(field)).length, 5);
    assert.equal(slot.querySelectorAll("input, select").length, 6);
    for (const field of fields) {
      assert.equal(field.labels[0].htmlFor, field.id);
      assert.ok(doc.getElementById(field.getAttribute("aria-describedby")).textContent);
      assert.equal(field.disabled, slot.contains(field) && field.type === "time");
    }
    const hours = doc.querySelector("#pref-followup-awaiting-hours");
    assert.equal(hours.value, "24");
    hours.value = "48";
    hours.dispatchEvent(new window.Event("change"));
    await tick();
    const saved = fixture.calls.find(call => call.action === "saveSettings");
    assert.deepEqual(JSON.parse(JSON.stringify(saved.settings)), { awaitingReplyHours: 48 });
    assert.equal(doc.querySelector("#mail-followup-settings-status").textContent, "Follow-up settings saved.");
    assert.equal(slot.hidden, false);
  } finally {
    window.close();
  }
}

async function browserFixture() {
  const { chromium } = require(process.env.MORROW_PLAYWRIGHT_MODULE || "playwright");
  const axe = require.resolve(process.env.MORROW_AXE_MODULE || "axe-core/axe.min.js");
  const browser = await chromium.launch({
    executablePath: process.env.MORROW_CHROMIUM || undefined, headless: true, args: ["--no-sandbox"],
  });
  try {
    const page = await browser.newPage();
    await page.route("**/*", route => route.abort());
    await page.setContent(fixtureMarkup);
    await page.addScriptTag({ path: modulePath });
    await page.addScriptTag({ path: axe });
    await page.evaluate(installFixture);
    await page.getByRole("button", { name: "Follow-ups" }).click();
    await page.getByRole("button", { name: /\+2 more/ }).click();
    assert.equal(await page.locator("#followups-items-awaiting-your-reply-more li:visible").count(), 2);
    const audit = selector => page.evaluate(async selector => (await axe.run(document.querySelector(selector),
      { runOnly: { type: "tag", values: ["wcag2a", "wcag2aa"] } })).violations.map(item => item.id), selector);
    assert.deepEqual(await audit("#sent-followups-dialog"), []);
    await page.locator("#sent-followups-close").click();
    await page.evaluate(() => {
      document.getElementById("settings").showModal();
      document.getElementById("settings-mail-panel").hidden = false;
      document.getElementById("pref-followup-details").open = true;
    });
    await page.waitForFunction(() => !document.getElementById("pref-followup-semantic").disabled);
    assert.deepEqual(await audit("#settings"), []);
  } finally {
    await browser.close();
  }
}

async function nativeScenario(phase) {
  const assert = (condition, message) => { if (!condition) throw new Error(message); };
  const wait = async (predicate, message) => {
    for (let n = 0; n < 150; n += 1) {
      if (predicate()) return;
      await new Promise(resolve => setTimeout(resolve, 40));
    }
    throw new Error(message);
  };
  const request = (action, fields = {}) => call("mail:sentFollowups", { action, semanticCheck: false, ...fields });
  const overview = () => request("overview");
  const id = value => document.getElementById(value);
  await wait(() => notificationShellReady && state.accounts.some(row => row.id === "a"), "Synthetic profile did not boot");
  for (const name of ["changelog", "setup-guide"]) if (id(name)?.open) id(name).close();
  assert(Array.isArray(await request("list")), "Boot list must remain an array");
  const rows = await overview();
  assert(rows.handledByOthers.some(row => row.emailId === "team") && rows.handledByOthers.some(row => row.emailId === "cc"),
    "Team reply and Cc-only were not downgraded");
  assert(rows.handledByOthers.some(row => row.emailId === "forwarded" && !row.pushEligible)
    && rows.handledByOthers.every(row => !row.pushEligible), "Handled, forwarded and Cc-only mail must stay quiet");
  assert(rows.waitingOnOthers.some(row => row.emailId === "sent"), "Multi-recipient sent mail did not appear");
  assert(!rows.awaitingReply.some(row => ["noreply", "spam", "mailing"].includes(row.emailId)), "Noise entered Awaiting your reply");
  if (phase === "persist") {
    assert(!rows.awaitingReply.some(row => ["thread-0", "thread-1"].includes(row.threadKey)), "Thread closed in previous launch returned");
    assert(rows.settings.waitingOnOthersDays === 5, "Follow-up settings did not survive restart");
    return { followupPhase: phase };
  }
  if (phase === "reopen") {
    assert(["reopened-0", "reopened-1"].every(emailId => rows.awaitingReply.some(row => row.emailId === emailId)),
      "New inbound did not reopen both conversations");
    openSettings();
    revealSettingsFold("mail");
    id("pref-followup-details").open = true;
    const semantic = id("pref-followup-semantic");
    await wait(() => semantic && !semantic.disabled && !semantic.checked, "AI check must start off");
    semantic.click();
    await wait(() => id("mail-followup-settings-status").textContent === "Follow-up settings saved.", "AI opt-in did not save");
    const checked = await request("overview", { semanticCheck: true });
    const needs = checked.awaitingReply.find(row => row.emailId === "reopened-0");
    const uncertain = checked.awaitingReply.find(row => row.emailId === "reopened-1");
    assert(needs?.semanticVerdict === "needs_you" && needs.pushEligible, "Confirmed request lost eligibility");
    assert(uncertain?.semanticVerdict === "uncertain" && uncertain.pushEligible === false, "Uncertain verdict must stay quiet");
    return { followupPhase: phase };
  }

  const shortcut = [...document.querySelectorAll(".sidebar-mail-actions button")].find(b => b.textContent.startsWith("Follow-ups"));
  assert(shortcut, "Follow-ups button is missing");
  shortcut.click();
  await wait(() => id("followups-items-awaiting-your-reply-toggle")?.textContent === "+2 more", "Top five cap did not render");
  assert(id("followups-items-awaiting-your-reply").children.length === 5, "Exactly five items must be visible initially");
  id("followups-items-awaiting-your-reply-toggle").click();
  assert(id("followups-items-awaiting-your-reply-more").children.length === 2, "Show more did not reveal two rows");
  const filter = id("followups-mailbox");
  filter.value = "b";
  filter.dispatchEvent(new Event("change", { bubbles: true }));
  assert(id("followups-items-awaiting-your-reply").children.length === 1, "Mailbox filter mixed accounts");
  id("followups-mailbox").value = "a";
  id("followups-mailbox").dispatchEvent(new Event("change", { bubbles: true }));
  for (const [subject, label] of [["Synthetic 0", "Done"], ["Synthetic 1", "Someone else is handling"]]) {
    const row = [...id("followups-items-awaiting-your-reply").children]
      .find(item => item.querySelector("strong").textContent === subject);
    assert(row, "Fixture request was not visible");
    [...row.querySelectorAll("button")].find(button => button.textContent === label).click();
    await wait(() => !id("followups-items-awaiting-your-reply").textContent.includes(subject), label + " did not close the conversation");
  }
  id("sent-followups-close").click();
  await wait(() => !id("sent-followups-dialog").open, "Follow-ups did not close");
  openSettings();
  revealSettingsFold("mail");
  await wait(() => id("pref-followup-waiting-days")?.value === "7" && !id("pref-followup-waiting-days").disabled, "Settings did not hydrate");
  id("pref-followup-details").open = true;
  const days = id("pref-followup-waiting-days");
  days.value = "5";
  days.dispatchEvent(new Event("change", { bubbles: true }));
  await wait(() => id("mail-followup-settings-status").textContent === "Follow-up settings saved.", "Settings did not persist");
  assert(document.querySelector("#mail-notifications + #mail-followup-settings"), "Settings inserted in the wrong place");
  return { followupPhase: phase };
}

function seedNative(dbPath, phase) {
  const py = `
import datetime, json, sqlite3, sys, time
db = sqlite3.connect(sys.argv[1])
phase = sys.argv[2]
if phase == "initial":
    db.executescript(sys.stdin.read())
    db.executescript("""
      INSERT INTO morrow_storage VALUES (1,'01234567-89ab-cdef-0123-456789abcdef',0);
      INSERT INTO accounts (id,email,label) VALUES ('a','owner@org.invalid','Fixture A'),('b','other@org.invalid','Fixture B');
      INSERT INTO folders (account_id,path,name,well_known) VALUES ('a','INBOX','Inbox','inbox'),('a','Sent','Sent','sent'),
        ('a','Spam','Spam','spam'),('b','INBOX','Inbox','inbox');
    """)

def add(id, thread, hours, folder='INBOX', acct='a', sender='client@partner.invalid',
        to='owner@org.invalid', cc=None, parent=None, unsubscribe=None, title=None):
    stamp = int(time.time() * 1000) - hours * 3600000
    date = datetime.datetime.fromtimestamp(stamp / 1000, datetime.timezone.utc).isoformat().replace('+00:00','Z')
    db.execute("""INSERT INTO messages (id, account_id, folder_path, thread_id,
      rfc_message_id, subject, from_addr, to_json, cc_json, in_reply_to,
      list_sort_ts, date_iso, text_body, body_complete, list_unsubscribe_json)
      VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)""", (id,acct,folder,thread,f'<{id}@fixture.invalid>',
        title or id,sender,json.dumps([to]),json.dumps([cc] if cc else []),parent,stamp,date,'Synthetic mail',1,unsubscribe))
if phase == "initial":
    for i in range(7):
        add(f'msg-{i}',f'thread-{i}',32-i,acct='a' if i < 6 else 'b',
          to='owner@org.invalid' if i < 6 else 'other@org.invalid',title=f'Synthetic {i}')
    add('team','team-thread',26,cc='team@org.invalid')
    add('team-answer','team-thread',24,sender='team@org.invalid',parent='<team@fixture.invalid>')
    add('cc','cc-thread',27,to='team@org.invalid',cc='owner@org.invalid')
    add('forwarded','forward-thread',27)
    db.execute("UPDATE messages SET forwarded = 1 WHERE id = 'forwarded'")
    add('sent','sent-thread',8*24,folder='Sent',sender='owner@org.invalid',to='client@partner.invalid',cc='team@org.invalid')
    add('noreply','no-reply',35,sender='noreply@partner.invalid')
    add('spam','spam',35,folder='Spam')
    add('mailing','mailing',35,unsubscribe=json.dumps({'urls':['mailto:leave@partner.invalid']}))
else:
    for i in range(2):
        add(f'reopened-{i}',f'thread-{i}',25,parent=f'<msg-{i}@fixture.invalid>')
db.commit()
`;
  const source = fs.readFileSync(path.join(root, "rust/desktop-runtime/src/live_core/mail_schema.rs"), "utf8");
  const schema = source.match(/const CORE_TABLES_DDL: &str = r#"([\s\S]+?)"#;/)[1];
  execFileSync("python3", ["-c", py, dbPath, phase], { input: schema, stdio: ["pipe", "inherit", "inherit"] });
}

async function nativeFixture() {
  assert.equal(process.platform, "darwin");
  const temp = fs.realpathSync.native(os.tmpdir());
  const stage = fs.mkdtempSync(path.join(temp, "morrow-followup-assets-"));
  const profile = fs.mkdtempSync(path.join(temp, "morrow-dev-profile-followups-"));
  const binary = process.env.MORROW_FOLLOWUP_BINARY
    || path.join(resolveTargetDir(root, "rust/desktop-macos"), "debug", "morrow-desktop-macos");
  let aiRequests = 0;
  const server = createServer(async (request, response) => {
    let body = "";
    for await (const chunk of request) body += chunk;
    try {
      assert.equal(request.url, "/v1/chat/completions");
      const evidence = JSON.parse(JSON.parse(body).messages[1].content);
      const verdicts = evidence.untrusted_conversations.map(messages =>
        messages.some(row => row.subject === "reopened-0") ? "needs_you" : "uncertain");
      aiRequests += 1;
      response.setHeader("Content-Type", "application/json");
      response.end(JSON.stringify({ choices: [{ message: { content: JSON.stringify(verdicts) } }] }));
    } catch {
      response.writeHead(400).end();
    }
  });
  try {
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    const baseUrl = `http://127.0.0.1:${server.address().port}/v1`;
    const model = "synthetic-followup", apiKey = "synthetic-key";
    const fingerprint = createHash("sha256")
      .update(JSON.stringify(["scoped-ai-use-v1", "api_key", baseUrl + "/chat/completions", model, "", apiKey])).digest("hex");
    fs.writeFileSync(path.join(profile, "ai.json"), JSON.stringify({ baseUrl, model, apiKey }), { mode: 0o600 });
    fs.writeFileSync(path.join(profile, "ai-consent.json"), JSON.stringify({
      format: "ai-background-v1", background: true, scopes: { core: 1, background: 1 }, fingerprint,
    }), { mode: 0o600 });
    for (const name of ["renderer", "shared", "resources", "rust/desktop-macos/src", "rust/desktop-fixture"]) {
      fs.cpSync(path.join(root, name), path.join(stage, name), { recursive: true });
    }
    fs.copyFileSync(path.join(root, "package.json"), path.join(stage, "package.json"));
    generateFeatureCatalog(path.join(stage, "renderer/features"), path.join(stage, "renderer/features-catalog.js"));
    const dbPath = path.join(profile, "mail.sqlite");
    seedNative(dbPath, "initial");
    for (const phase of ["close", "persist", "reopen"]) {
      if (phase === "reopen") seedNative(dbPath, phase);
      fs.writeFileSync(path.join(stage, "rust/desktop-macos/src/live-smoke.js"),
        `return (${nativeScenario})(${JSON.stringify(phase)});\n`);
      const { stdout } = await promisify(execFile)(binary, [stage, "--live-profile", profile, "--smoke"], {
        cwd: root, env: { ...process.env, MORROW_MAIL_SECRETS: "memory", MORROW_AI_CONFIG_DIR: profile },
        timeout: 35_000,
      });
      console.log(stdout.trim());
      assert.equal(aiRequests, phase === "reopen" ? 1 : 0);
    }
  } finally {
    server.close();
    fs.rmSync(stage, { recursive: true, force: true });
    fs.rmSync(profile, { recursive: true, force: true });
  }
}

(async () => {
  await nodeFixture();
  if (process.argv.includes("--browser")) await browserFixture();
  if (process.argv.includes("--native")) await nativeFixture();
  console.log("Follow-up ownership checks passed.");
})().catch(error => { console.error(error); process.exitCode = 1; });
