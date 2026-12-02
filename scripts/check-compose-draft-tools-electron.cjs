"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const originalId = "ordinary-draft";
const embedId = "embedded-draft";
const accountId = "synth-draft-account";
const accountEmail = "author@example.test";
const htmlBody = '<p><strong>Stock-count wording</strong></p><div data-compose-signature="1">Saved signature</div>';
const html = path.resolve(__dirname, "../renderer/index.html");
const preload = path.resolve(__dirname, "../renderer/preload.js");
const ok = data => ({ success: true, data });

async function storage() {
  const { MORROW_FIXTURE_ROOT: root } = process.env;
  Object.assign(process.env, { MORROW_USER_DATA: root, MORROW_MAIL_DIR: root, MORROW_AI_CONFIG_DIR: root, MORROW_MAIL_SECRETS: "memory" });
  const engine = require("../host/mail/engine");
  const db = require("../host/mail/db");
  const remote = require("../host/mail/remote");
  remote.withClient = async () => { throw new Error("Synthetic offline mailbox"); };
  remote.sendSmtp = async () => { throw new Error("Delivery is disabled in this fixture"); };
  await engine.init();
  db.insertAccount({ id: accountId, email: accountEmail, username: accountEmail, profile: "custom", createdAt: 1,
    imapHost: "imap.example.test", imapPort: 993, imapTls: true, smtpHost: "smtp.example.test", smtpPort: 587, smtpTls: true });
  db.replaceFolders(accountId, [{ path: "Drafts", name: "Drafts", wellKnown: "drafts" }]);
  for (const [id, body] of [[originalId, htmlBody], [embedId, '<p>Embedded image <img src="https://example.test/image.png"></p>']]) {
    db.insertMessage({ id, accountId, threadId: id === originalId ? "thr:ordinary-draft@example.test" : id,
      folderPath: "Drafts", from: accountEmail, rfcMessageId: "<" + id + "@example.test>",
      subject: "Stock count", to: ["old@example.test"], bcc: ["private@example.test"], bodyComplete: true,
      isDraft: true, htmlBody: body, textBody: "Stock-count wording\nSaved signature",
      attachments: [{ id: "file", filename: "original.txt", size: 1, mimeType: "text/plain" }],
      date: "2026-10-01T00:00:00Z", listSortTs: 1 });
  }
  process.on("message", async ({ id, channel, params }) => {
    try {
      const value = channel === "fixture:row" ? db.messageById(params.id) : await engine.answer(channel, [params]);
      process.send({ id, value });
    } catch (error) {
      process.send({ id, error: error.stack });
    }
  });
  process.send({ ready: true });
}

const pause = ms => new Promise(resolve => setTimeout(resolve, ms));
const run = (win, code) => win.webContents.executeJavaScript(code, true).catch(error => {
  throw new Error("Renderer script failed: " + code.slice(0, 160), { cause: error });
});
const click = (win, selector) => run(win, `document.querySelector(${JSON.stringify(selector)}).click()`);
const value = (win, selector) => run(win, `document.querySelector(${JSON.stringify(selector)}).value`);
const text = (win, selector) => run(win, `document.querySelector(${JSON.stringify(selector)}).textContent`);
async function until(win, expression) {
  for (let attempt = 0; attempt < 240; attempt++) {
    if (await run(win, expression)) return;
    await pause(25);
  }
  throw new Error("Timed out: " + expression + " / " + await text(win, "#compose-status"));
}

async function electron() {
  const { app, BrowserWindow, session, ipcMain } = require("electron");
  const { fork } = require("node:child_process");
  const { once } = require("node:events");
  const { createComposeHost, CHANNELS } = require("../host/compose-window");
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-draft-tools-"));
  app.setPath("userData", root);
  app.disableHardwareAcceleration();
  app.commandLine.appendSwitch("disable-background-networking");
  app.on("window-all-closed", () => {});
  const child = fork(__filename, ["--storage"], { execPath: "node", env: { ...process.env, MORROW_FIXTURE_ROOT: root }, stdio: ["ignore", "inherit", "inherit", "ipc"] });
  const watchdog = setTimeout(() => { console.error("Draft tools acceptance timed out."); child.kill(); app.exit(1); }, 35_000);
  const ready = once(child, "message");
  let id = 0;
  const pending = new Map();
  child.on("message", reply => {
    if (!pending.has(reply.id)) return;
    const { resolve, reject } = pending.get(reply.id);
    pending.delete(reply.id);
    if (reply.error) reject(new Error(reply.error));
    else resolve(reply.value);
  });
  const rpc = (channel, params = {}) => new Promise((resolve, reject) => {
    pending.set(++id, { resolve, reject });
    child.send({ id, channel, params });
  });
  let exit = 1;
  try {
    assert.equal((await ready)[0].ready, true);
    await app.whenReady();
    const outbound = [];
    const writes = [];
    session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*"] }, (request, reply) => {
      outbound.push(request.url);
      reply({ cancel: true });
    });
    const host = createComposeHost({ htmlFile: html, preloadFile: preload, mode: "bundled" }).register();
    const routes = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
    const pendingShellBoot = new Promise(() => {});
    const real = new Set(["mail:listAccounts", "mail:openEmail", "mail:readDraftWording", "mail:upsertDraft", "mail:scheduleSend", "mail:listScheduled"]);
    for (const channel of routes) {
      if (CHANNELS.includes(channel)) continue;
      ipcMain.handle(channel, (event, params) => {
        assert.notEqual(channel, "mail:send", "never call real delivery");
        if (channel === "mail:upsertDraft" || channel === "mail:scheduleSend") writes.push({ channel, params });
        if (real.has(channel)) return rpc(channel, params);
        if (channel === "app:getVersion") return host.records.has(event.sender.id) ? "1.0.0" : pendingShellBoot;
        if (channel === "config:getTheme") return "light";
        if (channel === "host:aiGetConfig") return { hasApiKey: false };
        if (channel === "mail:getComposeContext") return ok({
          fromAddress: accountEmail, selfAddresses: [accountEmail], sendAs: [{ email: accountEmail }],
          defaultCc: ["default-cc@example.test"], defaultBcc: ["default-bcc@example.test"],
        });
        if (channel === "mail:listSignatures") return ok({ signatures: [{ id: "default", label: "Default", text: "Different signature" }],
          defaultSignaturePerAccount: { [accountId]: "default" } });
        return ok([]);
      });
    }
    const shell = new BrowserWindow({ show: false, webPreferences: { preload, contextIsolation: true, backgroundThrottling: false } });
    await shell.loadFile(html);
    const accounts = (await rpc("mail:listAccounts")).data;
    async function showDraft(id) {
      const opened = await rpc("mail:openEmail", { emailId: id, accountId });
      assert.equal(opened.success, true, JSON.stringify(opened));
      await run(shell, `state.accounts = ${JSON.stringify(accounts)}; state.accountId = ${JSON.stringify(accountId)};
        state.prefs.images = false; state.email = ${JSON.stringify(opened.data.email)}; state.thread = []; renderReader(false);`);
      return opened.data.email;
    }
    const readyCompose = win => until(win, '$("compose").open && !state.composeInitializing && !$("compose-save").disabled');
    const open = async seed => {
      const win = host.records.get(host.open(seed).id).win;
      await readyCompose(win);
      return win;
    };
    const reuse = async () => {
      const before = new Set(host.records.keys());
      await run(shell, '[...document.querySelectorAll("#reader button")].find(b => b.textContent === "New message from draft…").click()');
      for (let i = 0; i < 240; i++) {
        const record = [...host.records.entries()].find(([id]) => !before.has(id))?.[1];
        if (record) { await readyCompose(record.win); return record.win; }
        await pause(25);
      }
      throw new Error("Reuse did not open a new Compose window: " + await text(shell, "#status"));
    };
    const edit = (win, subject, to, body) => run(win, `$("compose-subject").value = ${JSON.stringify(subject)};
      $("compose-to").value = ${JSON.stringify(to)}; $("compose-editor").textContent = ${JSON.stringify(body)};
      $("compose-editor").dispatchEvent(new InputEvent("input", { bubbles: true }));`);
    const save = async win => {
      await click(win, "#compose-save");
      await until(win, '!state.composePending && /Draft saved/.test($("compose-status").textContent)');
      return run(win, "state.draftId");
    };

    const original = await rpc("fixture:row", { id: originalId });
    const displayed = await showDraft(originalId);
    let manualSteps = 0;
    let copied;
    const manual = await open({ accountId });
    manualSteps++;
    for (const [field, displayedValue] of [["subject", displayed.subject], ["body", displayed.textBody]]) {
      copied = displayedValue; // Fixture clipboard for the manual copy.
      manualSteps++;
      if (field === "body") {
        await run(manual, `$("compose-editor").textContent = ${JSON.stringify(copied)};
          $("compose-editor").dispatchEvent(new InputEvent("input", { bubbles: true }));`);
      } else {
        await run(manual, `$("compose-subject").value = ${JSON.stringify(copied)}`);
      }
      manualSteps++;
    }
    assert.equal(await value(manual, "#compose-subject"), displayed.subject);
    assert.equal(await text(manual, "#compose-editor"), displayed.textBody);
    manual.destroy();
    await showDraft(originalId);
    let copy = await reuse();
    const reuseSteps = 1;
    assert.ok(reuseSteps < manualSteps);
    assert.deepEqual(await run(copy, '["to","cc","bcc"].map(field => $("compose-" + field).value)'), ["", "", ""]);
    assert.equal(await run(copy, "state.draftId"), null);
    assert.equal(await run(copy, "state.composeAttachments.length"), 0);
    assert.equal(await value(copy, "#compose-subject"), "Stock count");
    assert.match(await run(copy, '$("compose-editor").innerHTML'), /<strong>Stock-count wording<\/strong>/);
    assert.equal(await run(copy, '$("compose-editor").textContent.match(/Saved signature/g).length'), 1);
    assert.doesNotMatch(await text(copy, "#compose-editor"), /Different signature/);
    await click(copy, "#compose-close");
    await until(copy, '$("compose-close-review").open');
    await click(copy, "#draft-close-discard");
    assert.deepEqual(await rpc("fixture:row", { id: originalId }), original, "discard changes neither draft nor byte fields");
    await showDraft(originalId);
    copy = await reuse();
    const copyId = await save(copy);
    assert.notEqual(copyId, originalId);
    const savedCopy = await rpc("fixture:row", { id: copyId });
    assert.equal(savedCopy.thread_id, copyId);
    assert.deepEqual([savedCopy.to_json, savedCopy.cc_json, savedCopy.bcc_json, savedCopy.attachments_json].map(JSON.parse), [[], [], [], []]);
    const reopened = await open({ accountId, draftId: copyId, draftRevision: await run(copy, "state.draftRevision"),
      subject: savedCopy.subject, body: savedCopy.text_body, htmlBody: savedCopy.html_body });
    assert.equal(await value(reopened, "#compose-subject"), "Stock count");
    assert.match(await text(reopened, "#compose-editor"), /Stock-count wording.*Saved signature/s);
    assert.deepEqual(await rpc("fixture:row", { id: originalId }), original, "copy and reopen leave source byte-for-byte");
    await showDraft(embedId);
    await run(shell, '[...document.querySelectorAll("#reader button")].find(b => b.textContent === "New message from draft…").click()');
    await until(shell, 'document.body.textContent.includes("embedded content")');
    assert.equal((await rpc("mail:readDraftWording", { emailId: originalId, accountId: "other", bodyEpoch: 0, purpose: "reuse" })).success, false);

    const seed = { accountId, draftId: originalId, draftRevision: displayed.draftRevision, subject: displayed.subject, body: displayed.textBody, htmlBody: displayed.htmlBody };
    const stale = await open(seed);
    const winner = await open(seed);
    await edit(stale, "Old headline", "old@example.test", "Keep this unsaved final paragraph");
    await edit(winner, "New headline", "correct@example.test", "Keep the newer draft on disk");
    await save(winner);
    const latest = await rpc("fixture:row", { id: originalId });
    await click(stale, "#compose-save");
    await until(stale, 'document.querySelector(".compose-draft-comparison")?.open');
    assert.equal(await value(stale, 'textarea[aria-label="Your unsaved edits · Subject"]'), "Old headline");
    assert.equal(await value(stale, 'textarea[aria-label="Newer saved draft · Subject"]'), "New headline");
    assert.equal(await value(stale, 'textarea[aria-label="Your unsaved edits · To"]'), "old@example.test");
    assert.equal(await value(stale, 'textarea[aria-label="Newer saved draft · To"]'), "correct@example.test");
    assert.equal(await run(stale, `document.querySelector('textarea[aria-label="Your unsaved edits · Message"]').parentElement.firstChild.textContent`), "Message (changed)");
    const selected = await run(stale, `(() => {
      const field = document.querySelector('textarea[aria-label="Your unsaved edits · Message"]');
      field.focus(); field.setSelectionRange(5, 9); return field.value.slice(field.selectionStart, field.selectionEnd);
    })()`);
    assert.equal(selected, "this");
    await run(stale, `document.addEventListener("copy", event => {
      const field = document.activeElement;
      window.fixtureCopy = field.value.slice(field.selectionStart, field.selectionEnd);
      event.preventDefault();
    }, { once: true })`);
    stale.webContents.copy();
    await until(stale, 'window.fixtureCopy === "this"');
    assert.match(await value(stale, 'textarea[aria-label="Newer saved draft · Message"]'), /Keep the newer draft/);
    await click(stale, ".compose-draft-comparison button");
    await until(stale, '!document.querySelector(".compose-draft-comparison")');
    assert.equal(await value(stale, "#compose-subject"), "Old headline");
    assert.deepEqual(await rpc("fixture:row", { id: originalId }), latest);

    const rich = "<table><tbody><tr><td>Gate 7</td><td>09:00</td></tr></tbody></table><span>Before break<br><br><br>After break</span>";
    const richDraft = await open({ accountId, subject: "Operations note", htmlBody: rich });
    const richId = await save(richDraft);
    const richSaved = await rpc("fixture:row", { id: richId });
    const shared = { accountId, draftId: richId, draftRevision: await run(richDraft, "state.draftRevision"),
      subject: richSaved.subject, body: richSaved.text_body, htmlBody: richSaved.html_body };
    const richLocal = await open(shared);
    const richNewer = await open(shared);
    await run(richNewer, '$("compose-subject").value = "Operations note refreshed"');
    await save(richNewer);
    const exactNewer = await rpc("fixture:row", { id: richId });
    await click(richLocal, "#compose-save");
    await until(richLocal, 'document.querySelector(".compose-draft-comparison")?.open');
    assert.equal(await value(richLocal, 'textarea[aria-label="Your unsaved edits · Subject"]'), "Operations note");
    assert.equal(await value(richLocal, 'textarea[aria-label="Newer saved draft · Subject"]'), "Operations note refreshed");
    const expectedWording = "Gate 7 09:00\nBefore break\n\n\nAfter break\n\nDifferent signature";
    async function assertCopiedWording(win, heading, label, expected) {
      const selector = 'textarea[aria-label="' + heading + ' · Message"]';
      assert.equal(await run(win, `document.querySelector(${JSON.stringify(selector)}).parentElement.firstChild.textContent`), label);
      assert.equal(await value(win, selector), expected);
      await run(win, `(() => {
        const area = document.querySelector(${JSON.stringify(selector)});
        area.focus(); area.select(); window.fixtureCopy = "";
        document.addEventListener("copy", event => {
          window.fixtureCopy = area.value.slice(area.selectionStart, area.selectionEnd);
          event.preventDefault();
        }, { once: true });
      })()`);
      win.webContents.copy();
      await until(win, 'window.fixtureCopy === ' + JSON.stringify(expected));
    }
    for (const heading of ["Your unsaved edits", "Newer saved draft"]) {
      await assertCopiedWording(richLocal, heading, "Message", expectedWording);
    }
    assert.deepEqual(await rpc("fixture:row", { id: richId }), exactNewer);
    await click(richLocal, ".compose-draft-comparison button");
    await until(richLocal, '!document.querySelector(".compose-draft-comparison")');
    for (const win of [richDraft, richLocal, richNewer]) win.destroy();

    const lineDraft = await open({ accountId, subject: "Gate notice", body: "Temporary wording" });
    const lineId = await save(lineDraft);
    const lineSaved = await rpc("fixture:row", { id: lineId });
    const lineSeed = { accountId, draftId: lineId, draftRevision: await run(lineDraft, "state.draftRevision"),
      subject: lineSaved.subject, body: lineSaved.text_body, htmlBody: lineSaved.html_body };
    const split = await open(lineSeed);
    const joined = await open(lineSeed);
    async function replaceWithNativeInput(win, first, second) {
      win.webContents.debugger.attach("1.3");
      const command = (method, params) => win.webContents.debugger.sendCommand(method, params);
      await run(win, `(() => {
        const editor = $("compose-editor");
        editor.focus();
        const range = document.createRange();
        range.selectNodeContents(editor);
        getSelection().removeAllRanges();
        getSelection().addRange(range);
      })()`);
      await command("Input.insertText", { text: first });
      if (second === undefined) return;
      const enter = { key: "Enter", code: "Enter", windowsVirtualKeyCode: 13 };
      await command("Input.dispatchKeyEvent", { ...enter, type: "keyDown", text: "\r" });
      await command("Input.dispatchKeyEvent", { ...enter, type: "keyUp" });
      await command("Input.insertText", { text: second });
    }
    await replaceWithNativeInput(split, "Gate 7", "09:00");
    assert.match(await run(split, '$("compose-editor").innerHTML'), /Gate 7<[^>]+>09:00/, "Native Enter creates a block boundary");
    await replaceWithNativeInput(joined, "Gate 709:00");
    await save(joined);
    const exactJoined = await rpc("fixture:row", { id: lineId });
    await click(split, "#compose-save");
    await until(split, 'document.querySelector(".compose-draft-comparison")?.open');
    await assertCopiedWording(split, "Your unsaved edits", "Message (changed)", "Gate 7\n09:00");
    await assertCopiedWording(split, "Newer saved draft", "Message (changed)", "Gate 709:00");
    assert.deepEqual(await rpc("fixture:row", { id: lineId }), exactJoined);
    await click(split, ".compose-draft-comparison button");
    await until(split, '!document.querySelector(".compose-draft-comparison")');
    for (const win of [lineDraft, split, joined]) win.destroy();

    const scheduled = await open({ accountId, title: "London reminder", kind: "new", to: "interview@example.test", subject: "London reminder", body: "Interview" });
    scheduled.webContents.debugger.attach("1.3");
    const zone = timezoneId => scheduled.webContents.debugger.sendCommand("Emulation.setTimezoneOverride", { timezoneId });
    await zone("Asia/Hong_Kong");
    const setTime = when => run(scheduled, `$("compose-schedule-tools").open = true; $("schedule-preset").value = "custom";
      $("schedule-zone").value = "Europe/London"; $("schedule-at").value = ${JSON.stringify(when)}; void syncScheduleFields();`);
    await setTime("2030-03-31T01:30");
    await click(scheduled, "#compose-schedule");
    assert.match(await text(scheduled, "#compose-status"), /does not exist/);
    await setTime("2030-10-27T01:30");
    await click(scheduled, "#compose-schedule");
    assert.match(await text(scheduled, "#compose-status"), /occurs twice/);
    const choices = await run(scheduled, 'Array.from($("schedule-offset").options).slice(1).map(option => new Date(Number(option.value)).toISOString())');
    assert.deepEqual(choices, ["2030-10-27T00:30:00.000Z", "2030-10-27T01:30:00.000Z"]);
    await run(scheduled, '$("schedule-offset").selectedIndex = 2; void syncScheduleFields()');
    await click(scheduled, "#compose-schedule");
    await until(scheduled, '$("compose-preview").open');
    assert.equal(await run(scheduled, "previewDraftState.sendAt"), choices[1]);
    await click(scheduled, "#compose-preview-cancel");
    await until(scheduled, '!$("compose-preview").open');
    await setTime("2030-07-10T09:00");
    await click(scheduled, "#compose-schedule");
    await until(scheduled, '$("compose-preview").open');
    assert.match(await text(scheduled, "#compose-preview-when"), /Europe\/London.*GMT\+01:00.*Asia\/Hong_Kong.*GMT\+08:00/);
    assert.equal(await run(scheduled, "previewDraftState.sendAt"), "2030-07-10T08:00:00.000Z");
    await click(scheduled, "#compose-preview-confirm");
    await until(scheduled, 'state.composeQueued');
    assert.equal(writes.filter(write => write.channel === "mail:scheduleSend").length, 1);
    assert.equal(writes.find(write => write.channel === "mail:scheduleSend").params.sendAt, "2030-07-10T08:00:00.000Z");
    await zone("America/New_York");
    await run(scheduled, '$("compose").close(); showScheduled()');
    await until(scheduled, '$("scheduled").textContent.includes("London reminder")');
    assert.match(await text(scheduled, "#scheduled"), /(?:04:00|4:00(?::00)?\s*AM)/i);
    const queue = await rpc("mail:listScheduled", { summary: true, includeRows: true });
    assert.equal(new Date(queue.data.rows[0].sendAt).toISOString(), "2030-07-10T08:00:00.000Z");
    await run(shell, "showFeatures()");
    for (const name of ["Reuse a saved draft", "Compare a newer saved draft", "Schedule in a named time zone"]) {
      assert.ok((await text(shell, "#features-panel")).includes(name));
    }
    assert.deepEqual(outbound, []);
    console.log(`compose-draft-tools-electron-ok: reuse ${reuseSteps} action vs manual subject/body copy ${manualSteps} (new + two copy/paste pairs); real SQLite conflicts/copy, identical rich wording, native Enter difference and exact copy; London/DST/queue; zero outbound`);
    exit = 0;
  } catch (error) {
    console.error(error.stack);
    if (error.cause) console.error(error.cause);
  } finally {
    clearTimeout(watchdog);
    for (const win of BrowserWindow.getAllWindows()) win.destroy();
    const stopped = once(child, "exit");
    child.kill();
    await stopped.catch(() => {});
    fs.rmSync(root, { recursive: true, force: true, maxRetries: 3 });
    app.exit(exit);
  }
}

if (process.argv.includes("--storage")) {
  storage().catch(error => { console.error(error.stack); process.exit(1); });
} else {
  electron().catch(error => { console.error(error.stack); process.exitCode = 1; });
}
