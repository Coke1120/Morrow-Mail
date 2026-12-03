"use strict";

// Real first-party renderer, preload, Compose host and SQLite engine.
// Both application launches use one isolated profile and synthetic accounts.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { fork, spawn } = require("node:child_process");
const { once } = require("node:events");

const stage = process.argv.find(arg => arg.startsWith("--templates-stage="))?.split("=")[1];
const html = path.resolve(__dirname, "../renderer/index.html");
const preload = path.resolve(__dirname, "../renderer/preload.js");
const mailbox = { id: "office", email: "office@example.test", platform: "imap", profile: "custom",
  folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } };
const accounts = [mailbox, { ...mailbox, id: "club", email: "club@example.test" }];
const title = "Workshop reminder";
const subject = "A reminder about tomorrow’s workshop";
const secondTitle = "Venue booking enquiry";
const theme = process.env.MORROW_TEMPLATE_THEME === "dark" ? "dark" : "light";
const draftId = "unrelated-draft";
const templateChannels = ["mail:listTemplates", "mail:saveTemplate", "mail:deleteTemplate"];
const feature = require("../renderer/features/900-mail-templates.json");
const ok = data => ({ success: true, data });
const pause = ms => new Promise(resolve => setTimeout(resolve, ms));
const run = (win, source) => win.webContents.executeJavaScript(source);
const select = id => `document.getElementById(${JSON.stringify(id)})`;
const click = (win, id) => run(win, `${select(id)}.click()`);
const value = (win, id) => run(win, `${select(id)}.value`);
const fill = (win, id, text, prop = "value") => run(win,
  `${select(id)}.${prop} = ${JSON.stringify(text)};
   ${select(id)}.dispatchEvent(new InputEvent("input", { bubbles: true }));`);
async function until(win, expression) {
  for (let attempt = 0; attempt < 180; attempt++) {
    if (await run(win, `Boolean(${expression})`)) return;
    await pause(25);
  }
  const debug = await run(win, `JSON.stringify({
    focus: document.activeElement?.id, view: state.view, accountId: state.accountId,
    subject: document.getElementById("compose-subject")?.value,
    picker: document.getElementById("compose-template-picker")?.open,
    picked: document.getElementById("compose-template-select")?.selectedOptions[0]?.text,
    status: [...document.querySelectorAll("[role=status]")].filter(node => node.getClientRects().length)
      .map(node => node.textContent.trim()).filter(Boolean).slice(0, 8)
  })`);
  throw new Error("Timed out: " + expression + " " + debug);
}
async function key(win, name, code, modifiers = 0) {
  const driver = win.webContents.debugger;
  if (!driver.isAttached()) driver.attach("1.3");
  const input = { key: name, code: name, windowsVirtualKeyCode: code, modifiers };
  await driver.sendCommand("Input.dispatchKeyEvent", { type: "keyDown", ...input, ...(name === "Enter" && { text: "\r" }) });
  await driver.sendCommand("Input.dispatchKeyEvent", { type: "keyUp", ...input });
}
const settlePaint = win => run(win, "new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))");
async function shot(win, label) {
  const out = process.env.MORROW_TEMPLATE_SCREENSHOTS;
  if (!out) return;
  await settlePaint(win);
  await pause(300);
  const png = await win.webContents.capturePage();
  assert.ok(!png.isEmpty(), label);
  fs.writeFileSync(path.join(out, label + ".png"), png.toPNG());
}

async function serveStorage() {
  const root = process.env.MORROW_TEMPLATE_PROFILE;
  Object.assign(process.env, { MORROW_USER_DATA: root, MORROW_MAIL_DIR: root,
    MORROW_AI_CONFIG_DIR: root, MORROW_MAIL_SECRETS: "memory" });
  const engine = require("../host/mail/engine");
  const db = require("../host/mail/db");
  const remote = require("../host/mail/remote");
  remote.withClient = async () => { throw new Error("Provider access is disabled"); };
  remote.sendSmtp = async () => { throw new Error("Delivery is disabled"); };
  global.fetch = async () => { throw new Error("Network access is disabled"); };
  await engine.init();
  for (const account of accounts) {
    if (db.accountById(account.id)) continue;
    db.insertAccount({ ...account, username: account.email, createdAt: 1,
      imapHost: "imap.example.test", imapPort: 993, imapTls: true,
      smtpHost: "smtp.example.test", smtpPort: 587, smtpTls: true });
  }
  if (!db.messageById(draftId)) {
    db.insertMessage({ id: draftId, accountId: "office", threadId: draftId, folderPath: "Drafts",
      from: mailbox.email, to: ["draft-recipient@example.test"], subject: "Keep my other draft",
      isDraft: true, bodyComplete: true, textBody: "Independent draft", date: "2026-12-01T00:00:00Z",
      listSortTs: 1 });
  }
  process.on("message", async ({ id, channel, params }) => {
    try {
      const result = channel === "fixture:draft" ? db.messageById(draftId) : await engine.answer(channel, [params]);
      process.send({ id, result });
    }
    catch (error) { process.send({ id, error: error.message }); }
  });
  process.send({ ready: true });
}

function storage() {
  const child = fork(__filename, ["--template-storage"], { execPath: "node", stdio: ["ignore", "inherit", "inherit", "ipc"] });
  const ready = once(child, "message");
  const exited = once(child, "exit");
  const pending = new Map();
  let id = 0;
  child.on("message", reply => {
    const request = pending.get(reply.id);
    if (!request) return;
    pending.delete(reply.id);
    if (reply.error) request.reject(new Error(reply.error));
    else request.resolve(reply.result);
  });
  const rpc = (channel, params) => new Promise((resolve, reject) => {
    pending.set(++id, { resolve, reject });
    child.send({ id, channel, params });
  });
  return { child, ready, exited, rpc };
}

async function shell({ app, BrowserWindow, ipcMain, session }, rpc) {
  const { createComposeHost, CHANNELS } = require("../host/compose-window");
  await app.whenReady();
  const unexpected = [];
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*", "ws://*/*", "wss://*/*"] },
    (request, reply) => { unexpected.push(request.url); reply({ cancel: true }); });
  const host = createComposeHost({ htmlFile: html, preloadFile: preload, mode: "bundled" }).register();
  const routes = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  for (const channel of routes) {
    if (CHANNELS.includes(channel)) continue;
    ipcMain.handle(channel, (_event, params) => {
      if (templateChannels.includes(channel)) return rpc(channel, params);
      switch (channel) {
        case "app:getVersion": return "1.0.0";
        case "config:getTheme": return theme;
        case "morrow:configGetChangelogSeen": return "1.0.0";
        case "morrow:configGetOnboarding": return { status: "existing" };
        case "mail:listAccounts": return ok(accounts);
        case "mail:getComposeContext": {
          const account = accounts.find(account => account.id === params?.accountId) || mailbox;
          return ok({ fromAddress: account.email, selfAddresses: [account.email], sendAs: [{ email: account.email }],
            defaultCc: ["coordinator@example.test"], defaultBcc: ["archive@example.test"] });
        }
        case "mail:listSignatures": return ok({ signatures: [{ id: "default", label: "Default", text: "Office signature" }],
          defaultSignaturePerAccount: { office: "default" } });
        case "mail:listFromCache":
        case "mail:listFromNetwork": return ok({ emails: [], total: 0, initialSyncDone: true });
        case "mail:send":
        case "mail:scheduleSend":
        case "mail:upsertDraft":
          unexpected.push(channel);
          throw new Error("Writes to mail are disabled");
        default: return ok([]);
      }
    });
  }
  const win = new BrowserWindow({ show: false, width: 1240, height: 820, webPreferences: { preload,
    contextIsolation: true, sandbox: true, backgroundThrottling: false } });
  await win.loadFile(html);
  win.showInactive();
  await until(win, 'notificationShellReady && state.accounts.some(account => account.id === "office")');
  return { win, host, unexpected };
}

const visible = id => `${select(id)}?.getClientRects().length`;
const row = name => `[...${select("templates-list")}.querySelectorAll("button")]
  .find(button => button.textContent.trim() === ${JSON.stringify(name)})`;
async function activate(win, expression) {
  await run(win, `(${expression}).focus()`);
  await key(win, "Enter", 13);
}
async function openMailbox(win, accountId) {
  await click(win, "rail-mail");
  await run(win, `selectFolder(${JSON.stringify(accountId)}, "INBOX")`);
  await until(win, `state.accountId === ${JSON.stringify(accountId)} && !state.allInbox`);
}
async function makeTemplate(win, name, emailSubject, body) {
  await click(win, "templates-new");
  await until(win, `${select("template-edit")}.open`);
  assert.equal(await run(win, "document.activeElement.id"), "template-name");
  await fill(win, "template-name", name);
  await key(win, "Tab", 9);
  assert.equal(await run(win, "document.activeElement.id"), "template-email-subject");
  await fill(win, "template-email-subject", emailSubject);
  await fill(win, "template-body", body, "innerHTML");
  await click(win, "template-save");
  await until(win, `!${select("template-edit")}.open && (${row(name)})`);
}

async function checkHeadingContrast(win) {
  const ratios = await run(win, `(() => {
    const luminance = rgb => {
      const channels = rgb.match(/[\\d.]+/g).slice(0, 3).map(channel => Number(channel) / 255);
      return channels.reduce((sum, channel, i) => sum + [0.2126, 0.7152, 0.0722][i]
        * (channel <= 0.04045 ? channel / 12.92 : ((channel + 0.055) / 1.055) ** 2.4), 0);
    };
    const panel = ${select("templates-panel")};
    const heading = panel.querySelector(".space-head");
    const background = getComputedStyle(heading).backgroundColor;
    const surface = background === "rgba(0, 0, 0, 0)" ? getComputedStyle(panel).backgroundColor : background;
    return [${select("templates-title")}, ${select("templates-mailbox")}].map(element => {
      const values = [luminance(surface), luminance(getComputedStyle(element).color)];
      return (Math.max(...values) + 0.05) / (Math.min(...values) + 0.05);
    });
  })()`);
  assert.ok(ratios.every(ratio => ratio >= 4.5), `Heading and mailbox contrast in ${theme}: ${ratios.join(", ")}`);
}

async function chooseTemplate(win, id) {
  await run(win, `${select("compose-template-select")}.value = ${JSON.stringify(id)};
    ${select("compose-template-select")}.dispatchEvent(new Event("change", { bubbles: true }));`);
}

async function exercise(stage, { win, host, unexpected }, rpc) {
  const unrelated = await rpc("fixture:draft", {});
  assert.equal(unrelated.subject, "Keep my other draft");
  const originalBody = "<p>Please arrive at <strong>9:00</strong> and bring the printed handout.</p>";
  await openMailbox(win, "office");
  await activate(win, select("rail-templates"));
  await until(win, visible("templates-panel"));
  await until(win, `document.documentElement.dataset.theme === ${JSON.stringify(theme)}
    && ${select("templates-mailbox")}.textContent.includes("office@example.test")`);
  await checkHeadingContrast(win);
  if (stage === "save") {
    await makeTemplate(win, title, subject, originalBody);
    await makeTemplate(win, secondTitle, "Is the hall available on Saturday?", "<p>Please share the hourly rates and step-free access details.</p>");
    assert.equal((await rpc("mail:listTemplates", { accountId: "office" })).data.length, 2);
    assert.deepEqual(unexpected, []);
    return;
  }

  await until(win, row(title));
  await activate(win, row(title));
  await until(win, `(${visible("template-preview")}) && ${select("template-preview")}.querySelector("strong")?.textContent === "9:00"`);
  assert.equal(await run(win, `${select("template-subject")}.textContent`), subject);
  assert.ok(await run(win, visible("templates-list")));
  await shot(win, "templates-wide");

  await click(win, "template-edit-open");
  await until(win, `${select("template-edit")}.open`);
  await fill(win, "template-email-subject", "Workshop time confirmation");
  await fill(win, "template-body", "<p>We start at <strong>9:30</strong>. Please use the side entrance.</p>", "innerHTML");
  await click(win, "template-save");
  await until(win, `!${select("template-edit")}.open && ${select("template-preview")}.querySelector("strong")?.textContent === "9:30"`);
  const [saved] = (await rpc("mail:listTemplates", { accountId: "office" })).data.filter(row => row.name === title);
  assert.deepEqual(Object.keys(saved).sort(), ["htmlBody", "id", "name", "subject"]);
  assert.equal((await rpc("mail:saveTemplate", { ...saved, accountId: "club" })).success, false);
  assert.equal((await rpc("mail:saveTemplate", { ...saved, accountId: "office",
    htmlBody: '<img src="https://example.test/remote-image.png">' })).success, false);

  win.setContentSize(620, 760);
  await until(win, "innerWidth <= 650");
  if (await run(win, visible("templates-back"))) await activate(win, select("templates-back"));
  await until(win, visible("templates-list"));
  await checkHeadingContrast(win);
  assert.ok(await run(win, `(${row(title)})?.getClientRects().length`));
  assert.equal(await run(win, `Boolean(${visible("template-preview")})`), false);
  await shot(win, "templates-narrow-list");
  await activate(win, row(title));
  await until(win, `(${visible("templates-back")}) && (${visible("template-write")})
    && ${select("template-title")}.textContent === ${JSON.stringify(title)}
    && ${select("template-subject")}.textContent === ${JSON.stringify(saved.subject)}
    && ${select("template-preview")}.querySelector("strong")?.textContent === "9:30"`);
  assert.equal(await run(win, `Boolean(${visible("templates-list")})`), false);
  await shot(win, "templates-narrow-preview");
  await activate(win, select("templates-back"));
  await until(win, `document.activeElement === (${row(title)})`);
  await key(win, "Enter", 13);
  await until(win, visible("template-preview"));

  async function composeFrom(control) {
    const before = new Set(host.records.keys());
    await click(win, control);
    for (let attempt = 0; attempt < 180; attempt++) {
      const entry = [...host.records.entries()].find(([id]) => !before.has(id))?.[1];
      if (entry) {
        await until(entry.win, `${select("compose")}.open && !state.composeInitializing`);
        return entry.win;
      }
      await pause(25);
    }
    throw new Error("Did not open a detached Compose window from " + control);
  }

  const copy = await composeFrom("template-write");
  assert.equal(await value(copy, "compose-subject"), saved.subject);
  assert.deepEqual(await run(copy, '[...document.querySelectorAll("#compose-to, #compose-cc, #compose-bcc")].map(node => node.value)'), ["", "", ""]);
  assert.equal(await run(copy, "state.composeAttachments.length"), 0);
  assert.equal(await run(copy, 'document.querySelector("#compose-editor strong")?.textContent'), "9:30");
  assert.equal(await run(copy, `${select("compose-editor")}.textContent.match(/Office signature/g)?.length`), 1);
  await fill(copy, "compose-editor", "Changed in Compose only", "textContent");
  copy.destroy();
  assert.deepEqual((await rpc("mail:listTemplates", { accountId: "office" })).data.find(row => row.id === saved.id), saved);

  await openMailbox(win, "office");
  const fresh = await composeFrom("compose-open");
  await fill(fresh, "compose-subject", "Unsaved headline");
  await fill(fresh, "compose-to", "participant@example.test");
  await fill(fresh, "compose-editor", "Unsaved wording", "textContent");
  await run(fresh, `state.composeAttachments = [{ id: "fixture", filename: "agenda.txt", size: 7, mimeType: "text/plain" }];
    paintComposeAttachments();`);
  await until(fresh, visible("compose-template-open"));
  await activate(fresh, select("compose-template-open"));
  await until(fresh, `${select("compose-template-picker")}.open`);
  assert.match(await run(fresh, `${select("compose-template-explain")}.textContent`), /replaces the subject and body/i);
  await until(fresh, `!${select("compose-template-select")}.disabled`);
  assert.equal(await run(fresh, `${select("compose-template-apply")}.disabled`), true);
  assert.equal(await run(fresh, `${select("compose-template-preview")}.hidden`), true);
  const { id: otherId } = (await rpc("mail:listTemplates", { accountId: "office" })).data.find(row => row.name === secondTitle);
  await chooseTemplate(fresh, otherId);
  assert.equal(await run(fresh, `${select("compose-template-subject")}.textContent`), "Is the hall available on Saturday?");
  assert.match(await run(fresh, `${select("compose-template-excerpt")}.textContent`), /step-free access/);
  await chooseTemplate(fresh, saved.id);
  assert.equal(await run(fresh, `${select("compose-template-subject")}.textContent`), saved.subject);
  assert.match(await run(fresh, `${select("compose-template-excerpt")}.textContent`), /9:30.*side entrance/);
  await shot(fresh, "compose-template-picker");
  await key(fresh, "Escape", 27);
  await until(fresh, `!${select("compose-template-picker")}.open && document.activeElement.id === "compose-template-open"`);
  assert.equal(await value(fresh, "compose-subject"), "Unsaved headline");
  assert.match(await run(fresh, `${select("compose-editor")}.textContent`), /Unsaved wording/);
  await click(fresh, "compose-template-open");
  await until(fresh, `${select("compose-template-picker")}.open && !${select("compose-template-select")}.disabled
    && [...${select("compose-template-select")}.options].some(option => option.value === ${JSON.stringify(saved.id)})`);
  await chooseTemplate(fresh, saved.id);
  assert.equal(await value(fresh, "compose-template-select"), saved.id);
  await click(fresh, "compose-template-apply");
  await until(fresh, `!${select("compose-template-picker")}.open && ${select("compose-subject")}.value === ${JSON.stringify(saved.subject)}`);
  assert.equal(await value(fresh, "compose-to"), "participant@example.test");
  assert.equal(await value(fresh, "compose-cc"), "coordinator@example.test");
  assert.equal(await value(fresh, "compose-bcc"), "archive@example.test");
  assert.equal(await run(fresh, 'state.composeAttachments[0]?.filename'), "agenda.txt");
  assert.equal(await run(fresh, 'document.querySelector("#compose-editor strong")?.textContent'), "9:30");
  assert.equal(await run(fresh, `${select("compose-editor")}.textContent.match(/Office signature/g)?.length`), 1);
  await shot(fresh, "compose-applied-template");
  fresh.destroy();

  await finishManager(win, rpc, saved);
  assert.deepEqual(await rpc("fixture:draft", {}), unrelated);
  assert.deepEqual(unexpected, [], "no outbound mail, uploads or HTTP requests");
}

async function finishManager(win, rpc, saved) {
  await activate(win, select("rail-templates"));
  await until(win, row(title));
  await activate(win, row(title));
  await click(win, "template-edit-open");
  await until(win, `${select("template-edit")}.open`);
  await fill(win, "template-email-subject", "Unsaved template wording");
  await run(win, `${select("rail-mail")}.focus(); (${row(secondTitle)}).focus()`);
  assert.equal(await run(win, `${select("template-edit")}.contains(document.activeElement)`), true);
  await key(win, "Escape", 27);
  await until(win, `${select("confirm")}.open`);
  assert.match(await run(win, `${select("confirm-title")}.textContent`), /Discard template changes/i);
  await click(win, "confirm-cancel");
  await until(win, `!${select("confirm")}.open && ${select("template-edit")}.open`);
  await settlePaint(win);
  assert.equal(await value(win, "template-email-subject"), "Unsaved template wording");
  await click(win, "template-edit-cancel");
  await until(win, `${select("confirm")}.open`);
  await click(win, "confirm-ok");
  await until(win, `!${select("template-edit")}.open`);

  await openMailbox(win, "club");
  await activate(win, select("rail-templates"));
  await until(win, `${select("templates-status")}.textContent.includes("No saved templates")`);
  assert.match(await run(win, `${select("templates-mailbox")}.textContent`), /club@example\.test/);
  assert.deepEqual((await rpc("mail:listTemplates", { accountId: "club" })).data, []);
  await openMailbox(win, "office");
  await activate(win, select("rail-templates"));
  await until(win, row(title));
  await activate(win, row(title));
  assert.equal(await run(win, `${select("template-subject")}.textContent`), saved.subject);
  await click(win, "template-delete");
  await until(win, `${select("confirm")}.open`);
  assert.match(await run(win, `${select("confirm-body")}.textContent`), /Workshop reminder/);
  await click(win, "confirm-cancel");
  await until(win, `!${select("confirm")}.open`);
  await settlePaint(win);
  assert.ok(await run(win, `Boolean(${row(title)})`));
  await click(win, "template-delete");
  await until(win, `${select("confirm")}.open`);
  await click(win, "confirm-ok");
  await until(win, `(${row(secondTitle)}) && !(${row(title)})`);
  assert.deepEqual((await rpc("mail:listTemplates", { accountId: "office" })).data.map(row => row.name), [secondTitle]);
  await click(win, "rail-shortcuts");
  await until(win, `[...${select("features-catalog")}.querySelectorAll(".feature-card")].some(card =>
    card.querySelector("h4")?.textContent === ${JSON.stringify(feature.title)}
    && card.querySelector("p")?.textContent === ${JSON.stringify(feature.blurb)})`);
}

async function launchStage(profile, name) {
  const runner = spawn(process.execPath, [__filename, "--templates-stage=" + name], {
    env: { ...process.env, MORROW_TEMPLATE_PROFILE: profile }, stdio: "inherit",
  });
  assert.deepEqual(await once(runner, "exit"), [0, null], name);
}

async function restartSmoke(app) {
  // Only the two actual Electron processes use this isolated Chromium profile.
  await app.whenReady();
  const profile = fs.mkdtempSync(path.join(process.env.MORROW_TEMPLATE_RUN_DIR || os.tmpdir(), "templates-profile-"));
  try {
    await launchStage(profile, "save");
    await launchStage(profile, "verify");
    console.log("Mail templates Electron restart and interaction smoke passed.");
  } finally {
    fs.rmSync(profile, { recursive: true, force: true });
  }
}

async function main(electron) {
  const { app, BrowserWindow } = electron;
  app.disableHardwareAcceleration();
  app.commandLine.appendSwitch("disable-background-networking");
  app.on("window-all-closed", () => {});
  const scratch = stage ? null :
    fs.mkdtempSync(path.join(process.env.MORROW_TEMPLATE_RUN_DIR || os.tmpdir(), "templates-runner-"));
  app.setPath("userData", scratch || process.env.MORROW_TEMPLATE_PROFILE);
  if (scratch) app.on("quit", () => fs.rmSync(scratch, { recursive: true, force: true }));
  const data = stage ? storage() : null;
  const timeout = setTimeout(() => {
    console.error("Mail templates smoke timed out.");
    data?.child.kill();
    app.exit(1);
  }, stage ? 25000 : 56000);
  let failed = false;
  try {
    if (data) {
      assert.equal((await Promise.race([data.ready, data.exited]))[0]?.ready, true);
      await exercise(stage, await shell(electron, data.rpc), data.rpc);
    } else await restartSmoke(app);
  } catch (error) {
    failed = true;
    console.error(error);
  } finally {
    try {
      if (data?.child.connected) {
        data.child.disconnect();
        assert.deepEqual(await data.exited, [0, null]);
      }
    } catch (error) {
      failed = true;
      console.error(error);
    }
    clearTimeout(timeout);
    for (const win of BrowserWindow.getAllWindows()) win.destroy();
    if (failed) app.exit(1);
    else app.quit();
  }
}

if (process.argv.includes("--template-storage")) {
  serveStorage().catch(error => { console.error(error); process.exit(1); });
} else main(require("electron")).catch(error => { console.error(error); process.exit(1); });
