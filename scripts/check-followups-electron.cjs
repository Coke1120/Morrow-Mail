"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const start = Number(process.env.MORROW_FOLLOWUP_FIXTURE_CLOCK) || Math.floor(Date.now() / 60_000) * 60_000;
const hour = 3_600_000;
const rfc = id => `<${id}@example.test>`;
const addr = id => `${id}@example.test`;
const html = path.resolve(__dirname, "../renderer/index.html");
const preload = path.resolve(__dirname, "../renderer/preload.js");
const ok = data => ({ success: true, data });

async function storage() {
  const root = process.env.MORROW_FOLLOWUP_FIXTURE_ROOT;
  Object.assign(process.env, { MORROW_USER_DATA: root, MORROW_MAIL_DIR: root, MORROW_AI_CONFIG_DIR: root, MORROW_MAIL_SECRETS: "memory" });
  const engine = require("../host/mail/engine");
  const db = require("../host/mail/db");
  const remote = require("../host/mail/remote");
  remote.withClient = async () => { throw new Error("Synthetic disconnected mail transport"); };
  remote.sendSmtp = async () => { throw new Error("Sending is disabled in the fixture"); };
  await engine.init();
  let clock = start;
  Date.now = () => clock;
  if (!db.hasAccounts()) {
    for (const [index, id] of ["work", "personal"].entries()) {
      db.insertAccount({ id, email: addr(id), username: addr(id), profile: "custom", createdAt: start + index,
        imapHost: "imap.example.test", imapPort: 993, imapTls: true, smtpHost: "smtp.example.test", smtpPort: 587, smtpTls: true });
      db.replaceFolders(id, [{ path: "INBOX", name: "Inbox", wellKnown: "inbox" },
        { path: "Sent", name: "Sent", wellKnown: "sentitems" }]);
      for (const folder of ["INBOX", "Sent"]) db.applyFolderSync(id, folder, { validity: 77, messages: [] });
      db.insertMessage({ id: "sent-" + id, accountId: id, folderPath: "Sent", uid: 1, uidValidity: 77,
        threadId: "same-subject", rfcMessageId: rfc("sent-" + id), dateSource: "header",
        subject: "Booking confirmation", date: new Date(start - hour).toISOString(), listSortTs: start - hour,
        from: addr(id), to: [addr("booking")], cc: [], bcc: [], bodyComplete: true, textBody: "Please confirm." });
      db.insertMessage({ id: "incoming-" + id, accountId: id, folderPath: "INBOX", uid: 1, uidValidity: 77,
        threadId: "incoming-" + id, rfcMessageId: rfc("incoming-" + id), dateSource: "header", unread: true,
        subject: id === "work" ? "Teammate’s draft" : "Parcel hold expires", date: new Date(start).toISOString(),
        listSortTs: start, from: addr("sender"), to: [addr(id)], bodyComplete: true, textBody: "Exact cached " + id + " message" });
    }
  }

  let uid = 10;
  async function syncReply({ id, accountId, direct = true, automatic = false }) {
    const source = Buffer.from([
      "Message-ID: " + rfc(id), "From: " + addr("booking"), "To: " + addr(accountId),
      "Subject: Booking confirmation", "Content-Type: text/plain",
      ...(direct ? ["In-Reply-To: " + rfc("sent-work")] : []),
      ...(automatic ? ["Auto-Submitted: auto-replied"] : []), "", "Exact reply " + id,
    ].join("\r\n"));
    const imap = { mailbox: { uidValidity: 77 }, getMailboxLock: async () => ({ release() {} }),
      async *fetch() {
        yield { uid, internalDate: new Date(start + 1_000), source,
          envelope: { subject: "Booking confirmation", from: [{ address: addr("booking") }], to: [{ address: addr(accountId) }] },
          bodyStructure: { type: "text/plain" } };
      } };
    const payload = await remote.fetchMessages(imap, "INBOX", [++uid]);
    assert.equal(payload.messages.length, 1);
    db.applyFolderSync(accountId, "INBOX", { ...payload, keepOthers: true,
      messages: payload.messages.map(row => ({ ...row, id })) });
  }
  process.on("message", async ({ id, channel, payload }) => {
    try {
      let result;
      switch (channel) {
        case "fixture:clock": clock = payload; break;
        case "fixture:row": result = db.messageById(payload); break;
        case "fixture:sent": result = db.allSentFollowups(); break;
        case "fixture:personal": result = db.allPersonalFollowups(); break;
        case "fixture:history": result = db.followupHistory(0); break;
        case "fixture:readAndReply": db.updateMessage(payload, { unread: 0, replied: 1 }); break;
        case "fixture:remove": db.removeAccount(payload); break;
        case "fixture:revoke": db.setAuthError(payload, "Synthetic grant revoked"); break;
        case "fixture:sync": await syncReply(payload); break;
        case "fixture:stop": await db.close(); process.exit(0); return;
        default: result = await engine.answer(channel, [payload]);
      }
      process.send({ id, result });
    } catch (error) {
      process.send({ id, error: error.stack });
    }
  });
  process.send({ ready: true });
}

const pause = ms => new Promise(resolve => setTimeout(resolve, ms));

async function electron() {
  const { app, BrowserWindow, ipcMain, session } = require("electron");
  const { fork } = require("node:child_process");
  const { once } = require("node:events");
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-followup-electron-"));
  app.setPath("userData", path.join(root, "ui"));
  app.disableHardwareAcceleration();
  app.commandLine.appendSwitch("disable-background-networking");
  app.on("window-all-closed", () => {});
  let child, win, clock = start;
  const pending = new Map();
  let seq = 0;
  async function launchStore() {
    child = fork(__filename, ["--storage"], { execPath: "node", stdio: ["ignore", "inherit", "inherit", "ipc"],
      env: { ...process.env, MORROW_FOLLOWUP_FIXTURE_ROOT: path.join(root, "mail"), MORROW_FOLLOWUP_FIXTURE_CLOCK: String(start) } });
    const ready = once(child, "message");
    child.on("message", reply => {
      const entry = pending.get(reply.id);
      if (!entry) return;
      pending.delete(reply.id);
      if (reply.error) entry.reject(new Error(reply.error));
      else entry.resolve(reply.result);
    });
    assert.equal((await ready)[0].ready, true);
  }
  const rpc = (channel, payload) => new Promise((resolve, reject) => {
    const id = ++seq;
    pending.set(id, { resolve, reject });
    child.send({ id, channel, payload });
  });
  async function stopStore() {
    if (!child || child.exitCode !== null) return;
    const stopped = once(child, "exit");
    child.send({ channel: "fixture:stop" });
    assert.equal((await stopped)[0], 0);
  }
  const watchdog = setTimeout(() => { child?.kill(); console.error("Follow-ups Electron timeout"); app.exit(1); }, 40_000);
  let result = 1;
  try {
    await launchStore();
    await app.whenReady();
    const denied = [];
    const calls = [];
    session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*"] }, (request, reply) => {
      denied.push(request.url);
      reply({ cancel: true });
    });
    const boot = new Promise(() => {});
    const routes = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
    for (const channel of routes) ipcMain.handle(channel, (_event, payload) => {
      calls.push(channel);
      if (channel === "mail:send" || channel === "mail:scheduleSend") throw new Error("Fixture delivery refused");
      if (["mail:sentFollowups", "mail:listAccounts", "mail:openEmail"].includes(channel)) return rpc(channel, payload);
      if (channel === "app:getVersion") return boot;
      if (channel === "config:getTheme") return "light";
      if (channel === "host:aiGetConfig") return { hasApiKey: false };
      return ok([]);
    });

    const run = code => win.webContents.executeJavaScript(code, true);
    async function until(code) {
      for (let index = 0; index < 220; index++) {
        if (await run(code)) return;
        await pause(25);
      }
      throw new Error("Timed out: " + code + " / " + await run('document.querySelector("#sent-followups-dialog")?.innerText'));
    }
    async function launchWindow() {
      win = new BrowserWindow({ show: false, webPreferences: { preload, contextIsolation: true, backgroundThrottling: false } });
      await win.loadFile(html);
      win.webContents.debugger.attach("1.3");
      await until('!!document.querySelector(".sidebar-mail-actions [aria-controls=sent-followups-dialog]")');
      await run(`void (Date.now = () => ${clock})`);
    }
    const dialog = 'document.getElementById("sent-followups-dialog")';
    const list = name => `document.querySelector('ul[aria-label="${name}"]')`;
    const sent = list("Sent follow-up reminders");
    const incoming = list("Private incoming follow-ups");
    const cleared = list("Cleared by a reply");
    const button = (label, within = dialog) => `[...${within}.querySelectorAll("button")].find(node => node.textContent === ${JSON.stringify(label)})`;
    const click = (label, within) => run(button(label, within) + ".click()");
    async function view(id, accountId) {
      const accounts = (await rpc("mail:listAccounts")).data;
      const { email } = (await rpc("mail:openEmail", { emailId: id, accountId, includeThread: false })).data;
      await run(`state.accounts = ${JSON.stringify(accounts)}; state.accountId = ${JSON.stringify(accountId)};
        state.prefs.images = false; state.email = ${JSON.stringify(email)}; state.thread = []; renderReader(false);`);
    }
    const showList = async () => {
      await run('document.querySelector(".sidebar-mail-actions [aria-controls=sent-followups-dialog]").click()');
      await until(dialog + '.open && !!document.getElementById("followups-mailbox")');
    };
    const fillDate = (instant, caption) => run(`(() => {
      const date = new Date(${instant});
      ${dialog}.querySelector('input[type=datetime-local]').value = new Date(date.getTime() - date.getTimezoneOffset()*60000).toISOString().slice(0,16);
      const label = ${dialog}.querySelector('input:not([type])');
      if (label) label.value = ${JSON.stringify(caption || "")};
    })()`);
    const saveAt = async (label, dueAt, caption) => {
      await fillDate(dueAt, caption);
      await click(label);
      await until("!" + dialog + ".open");
    };
    const changeClock = async next => {
      clock = next;
      await rpc("fixture:clock", next);
      await run(`Date.now = () => ${next}; void sentFollowups.refresh()`);
    };
    const accountsUpdated = async () => {
      const { data: accounts } = await rpc("mail:listAccounts");
      win.webContents.send("mail:accountsUpdated", { accounts });
    };

    await launchWindow();
    for (const [id, due, caption] of [["work", start + 2 * hour, "Review teammate’s draft"], ["personal", start + hour, "Collect parcel"]]) {
      await view("incoming-" + id, id);
      await click("Set private follow-up…", '$("reader")');
      await until(dialog + '.open && !!' + button("Save follow-up"));
      if (id === "personal") {
        await fillDate(due, caption);
        await click("Cancel");
        assert.equal((await rpc("fixture:personal")).length, 1, "cancel creates no private due date");
        await click("Set private follow-up…", '$("reader")');
        await until(dialog + '.open && !!' + button("Save follow-up"));
      }
      await saveAt("Save follow-up", due, caption);
      const cached = await rpc("fixture:row", "incoming-" + id);
      assert.equal(cached.folder_path, "INBOX");
      assert.equal(cached.unread, 1);
      await view("sent-" + id, id);
      await click("Remind me if there’s no reply", '$("reader")');
      await until(dialog + '.open && !!' + button("Save reminder"));
      await saveAt("Save reminder", start + 3 * hour);
    }

    win.destroy();
    await stopStore();
    await launchStore();
    await launchWindow();
    await changeClock(start + 4 * hour);
    await showList();
    await until(`${incoming}?.children.length === 2 && ${sent}?.children.length === 2`);
    assert.deepEqual(await run(`[...${incoming}.children].map(row => row.querySelector("strong").textContent)`), ["Parcel hold expires", "Teammate’s draft"]);
    assert.ok((await run(incoming + ".innerText")).includes("Due"));
    for (const [index, mailbox] of ["personal", "work"].entries()) {
      await click("Open incoming message", `(${incoming}.children[${index}])`);
      await until(dialog + ".innerText.includes(" + JSON.stringify("Exact cached " + mailbox + " message") + ")");
      await click("Back to follow-ups");
      await until(incoming + "?.children.length === 2");
    }
    await rpc("fixture:readAndReply", "incoming-personal");
    assert.equal((await rpc("fixture:personal")).length, 2, "read and reply leave both private follow-ups open");
    await click("Complete follow-up", incoming);
    await until(incoming + "?.children.length === 1");
    await click("Change date", incoming);
    await until('!!' + button("Save follow-up"));
    await saveAt("Save follow-up", start + 5 * hour, "Review at desk");
    assert.deepEqual((await rpc("fixture:personal")).map(row => [row.account_id, row.due_at, row.label]), [["work", start + 5 * hour, "Review at desk"]]);

    await showList();
    await until(sent + "?.children.length === 2");
    assert.equal(await run('document.querySelector(".sidebar-mail-actions [aria-controls=sent-followups-dialog]").textContent'), "Follow-ups (2)");
    await run('$("followups-mailbox").focus()');
    for (const type of ["keyDown", "keyUp"]) {
      await win.webContents.debugger.sendCommand("Input.dispatchKeyEvent", {
        type, key: "w", code: "KeyW", windowsVirtualKeyCode: 87, ...(type === "keyDown" ? { text: "w" } : {}),
      });
    }
    await until('$("followups-mailbox").value === "work"');
    assert.equal(await run(sent + ".children.length"), 1);
    assert.match(await run(sent + ".innerText"), /work@example\.test/);
    assert.doesNotMatch(await run(sent + ".innerText"), /personal@example\.test/);
    assert.equal(await run('document.querySelector(".sidebar-mail-actions [aria-controls=sent-followups-dialog]").textContent'), "Follow-ups (2)");
    const prior = (await rpc("fixture:sent")).find(row => row.account_id === "personal");
    await click("Change date", sent);
    await until("!!" + button("Save reminder"));
    await saveAt("Save reminder", start + 7 * hour);
    assert.deepEqual((await rpc("fixture:sent")).find(row => row.account_id === "personal"), prior);

    for (const sample of [{ id: "auto", accountId: "work", automatic: true },
      { id: "not-direct", accountId: "work", direct: false }, { id: "copy", accountId: "personal" }]) {
      await rpc("fixture:sync", sample);
    }
    await showList();
    await until(sent + "?.children.length === 1");
    assert.equal((await rpc("fixture:sent")).length, 2);
    assert.deepEqual(await rpc("fixture:history"), []);
    await rpc("fixture:sync", { id: "confirmed", accountId: "work" });
    await run("void sentFollowups.refresh()");
    await until(cleared + "?.children.length === 1");
    assert.equal((await rpc("fixture:sent")).length, 1);
    const history = await rpc("fixture:history");
    assert.equal(history[0].subject, "Booking confirmation");
    assert.equal(history[0].cleared_at, clock);
    assert.ok(!JSON.stringify(history[0]).includes("Exact reply confirmed"));
    await click("Open reply", cleared);
    await until(dialog + '.innerText.includes("Exact reply confirmed")');
    await click("Back to follow-ups");
    await until(cleared + "?.children.length === 1");
    await rpc("fixture:revoke", "work");
    await accountsUpdated();
    await until('$("followups-mailbox").value === "" && ' + button("Open reply", cleared) + "?.disabled");
    await until(dialog + '.innerText.includes("exact reply is unavailable")');
    await changeClock(start + 32 * 24 * hour);
    await until("!" + cleared);
    assert.deepEqual((await rpc("mail:sentFollowups", { action: "overview" })).data.history, []);
    assert.deepEqual(await rpc("fixture:history"), [], "expired local receipt is pruned");
    await run('$("followups-mailbox").value = "personal"; $("followups-mailbox").dispatchEvent(new Event("change", { bubbles: true }))');
    await until(sent + "?.children.length === 1");
    await rpc("fixture:remove", "personal");
    await accountsUpdated();
    await until('$("followups-mailbox").value === "" && !' + sent);
    await rpc("fixture:remove", "work");
    await accountsUpdated();
    await until("!" + incoming);
    assert.deepEqual(await rpc("fixture:personal"), []);
    assert.deepEqual(await rpc("fixture:history"), []);
    assert.ok(!calls.some(channel => channel === "mail:send" || channel === "mail:scheduleSend" || channel.startsWith("calendar:")));
    await click("Close");
    await run("void showFeatures()");
    const help = await run('$("features-panel").textContent');
    for (const title of ["Set a private follow-up for incoming mail", "See which reply cleared a Sent reminder", "Reminders for unanswered sent mail"]) {
      assert.ok(help.includes(title), title);
    }
    assert.deepEqual(denied, []);
    console.log("followups-electron-ok: work/personal SQLite restart, due order, exact cache, cancel/edit/complete, native mailbox filter, confirmed reply receipt, ignored false replies, revocation/expiry, zero sends/provider requests");
    result = 0;
  } catch (error) {
    console.error(error.stack);
  } finally {
    clearTimeout(watchdog);
    for (const window of BrowserWindow.getAllWindows()) window.destroy();
    await stopStore();
    fs.rmSync(root, { recursive: true, force: true, maxRetries: 3 });
    app.exit(result);
  }
}

if (process.argv.includes("--storage")) storage().catch(error => { console.error(error); process.exit(1); });
else electron().catch(error => { console.error(error); process.exitCode = 1; });
