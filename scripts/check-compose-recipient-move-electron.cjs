"use strict";

// Real Compose windows and preload. The mailbox and all IPC responses are synthetic.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { app, BrowserWindow, ipcMain, session } = require("electron");
const { createComposeHost, CHANNELS } = require("../host/compose-window");
const parseAddress = require("nodemailer/lib/addressparser");
const { simpleParser } = require("mailparser");
const { buildRaw } = require("../host/mail/remote");

const temp = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-compose-move-"));
app.setPath("userData", temp);
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");
app.on("window-all-closed", () => {});

const account = { id: "fixture", email: "writer@example.test", platform: "imap",
  folders: { primary: [], more: [] } };
const ipc = [];
const network = [];
const fields = ["to", "cc", "bcc"];
const move = field => "compose-recipient-move-" + field;
const get = id => `document.getElementById(${JSON.stringify(id)})`;
const run = (win, code) => win.webContents.executeJavaScript(code, true);
const pause = ms => new Promise(resolve => setTimeout(resolve, ms));

async function until(win, expression) {
  for (let attempt = 0; attempt < 160; attempt++) {
    try { if (await run(win, expression)) return; } catch { /* waiting for renderer */ }
    await pause(25);
  }
  throw new Error("Timed out waiting for " + expression);
}

async function key(win, code) {
  const letter = /^[A-Z]$/.test(code);
  const key = letter ? code.toLowerCase() : code === "Space" ? " " : code;
  const windowsVirtualKeyCode = key.length === 1 ? key.toUpperCase().charCodeAt(0) : 27;
  const data = { key, code: letter ? "Key" + code : code, windowsVirtualKeyCode };
  const send = type => win.webContents.debugger.sendCommand("Input.dispatchKeyEvent",
    { ...data, type, ...(type === "keyDown" && key.length === 1 ? { text: key } : {}) });
  await send("keyDown");
  await send("keyUp");
}

async function focus(win, id) {
  await run(win, `${get(id)}.focus()`);
  assert.equal(await run(win, "document.activeElement.id"), id);
}

async function activate(win, id) {
  await focus(win, id);
  await key(win, "Space");
}

async function choose(win, id, letter, expected) {
  await focus(win, id);
  await key(win, letter);
  assert.equal(await run(win, `${get(id)}.value`), expected, id);
}

async function values(win, preview = false) {
  const result = await run(win, `[${fields.map(id => get("compose-" + (preview ? "preview-" : "") + id))
    .map(el => el + (preview ? ".textContent" : ".value")).join(",")}]`);
  return result;
}

async function receipt(win, expected) {
  await activate(win, "compose-send");
  await until(win, 'document.getElementById("compose-preview").open');
  assert.deepEqual(await values(win, true), expected);
  const payload = await run(win, "previewDraftState.payload");
  assert.deepEqual(fields.map(id => payload[id] || ""), expected);
  await activate(win, "compose-preview-cancel");
  await until(win, '!document.getElementById("compose-preview").open');
  return payload;
}

async function mimeRecipients(payload) {
  const message = await simpleParser(await buildRaw({ ...payload, keepBcc: true }));
  return fields.map(field => (message[field]?.value || []).map(row => row.address));
}

async function main() {
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*"] }, (request, reply) => {
    network.push(request.url);
    reply({ cancel: true });
  });
  const htmlFile = path.resolve(__dirname, "../renderer/index.html");
  const preloadFile = path.resolve(__dirname, "../renderer/preload.js");
  const host = createComposeHost({ htmlFile, preloadFile, mode: "bundled" }).register();
  const ok = data => ({ success: true, data });
  const channels = new Set([...fs.readFileSync(preloadFile, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  for (const channel of channels) {
    if (CHANNELS.includes(channel)) continue;
    ipcMain.handle(channel, () => {
      ipc.push(channel);
      if (channel === "app:getVersion") return "1.0.0";
      if (channel === "config:getTheme") return "light";
      if (channel === "host:aiGetConfig") return { hasApiKey: false };
      if (channel === "mail:listAccounts") return ok([account]);
      if (channel === "mail:listSignatures") return ok({ signatures: [], defaultSignaturePerAccount: {} });
      if (channel === "mail:getComposeContext") return ok({
        fromAddress: account.email, sendAs: [{ email: account.email }], selfAddresses: [account.email],
        defaultCc: [], defaultBcc: [], settings: { ccByDomain: {}, bccByDomain: {}, accounts: {} },
      });
      return ok([]);
    });
  }
  async function draft(subject, original) {
    const { id } = host.open({ accountId: account.id, kind: "new", subject, body: "Synthetic draft for " + subject });
    const win = host.records.get(id).win;
    await until(win, '$("compose").open && !$("compose-send").disabled && !state.composeInitializing');
    await run(win, `(() => {
      const original = ${JSON.stringify(original)};
      ${JSON.stringify(fields)}.forEach((field, index) => {
        const input = document.getElementById("compose-" + field);
        input.value = original[index];
        input.dispatchEvent(new Event("input", { bubbles: true }));
      });
      syncComposeRecipientRows();
    })()`);
    win.webContents.debugger.attach("1.3");
    return win;
  }
  async function start(win, sourceKey, sourceField, addressKey, index, targetKey, targetField) {
    await activate(win, move("open"));
    await until(win, `${get("compose-recipient-move")}.open`);
    assert.equal(await run(win, "document.activeElement.id"), move("source"));
    assert.equal(await run(win, `${get(move("address"))}.options.length`), 1, "no addresses before choosing a field");
    await choose(win, move("source"), sourceKey, sourceField);
    await choose(win, move("address"), addressKey, index);
    await choose(win, move("destination"), targetKey, targetField);
  }

  const alex = '"Lee, Alex" <alex@example.test>';
  const project = ["owner@example.test", "first@example.test, " + alex + ", last@example.test", ""];
  const first = await draft("Project decision", project);
  await start(first, "C", "cc", "L", "1", "T", "to");
  assert.deepEqual(await values(first), project, "choosing a destination never changes recipients");
  await activate(first, move("confirm"));
  await receipt(first, ["owner@example.test, " + alex, "first@example.test, last@example.test", ""]);
  assert.deepEqual(parseAddress((await values(first))[0])[1], { address: "alex@example.test", name: "Lee, Alex" });
  await activate(first, move("undo"));
  await receipt(first, project);
  first.destroy();

  const guest = "Guest Name <guest@example.test>";
  const group = ["lead@example.test, " + guest + ", helpers@example.test", "", "Earlier Guest <GUEST@example.test>, private@example.test"];
  const second = await draft("Volunteer update", group);
  await start(second, "T", "to", "G", "1", "B", "bcc");
  assert.equal(await run(second, `${get(move("confirm"))}.textContent`), "Replace in Bcc");
  assert.match(await run(second, `${get(move("status"))}.textContent`), /already contains this address/);
  await key(second, "Escape");
  await until(second, `!${get("compose-recipient-move")}.open`);
  assert.deepEqual(await values(second), group);
  await start(second, "T", "to", "G", "1", "B", "bcc");
  await activate(second, move("confirm"));
  await receipt(second, ["lead@example.test, helpers@example.test", "", guest + ", private@example.test"]);
  assert.deepEqual(parseAddress((await values(second))[2])[0], { address: "guest@example.test", name: "Guest Name" });
  await activate(second, move("undo"));
  await receipt(second, group);
  second.destroy();

  const prefixComment = "(Sales)alex@example.test";
  const namedComment = "Alex (Sales) <alex@example.test>";
  const neighbor = "next@example.test (Sales, Q2)";
  const unicode = "alex@bücher.test";
  const punycode = "alex@xn--bcher-kva.test";
  for (const [destination, source, mailbox] of [
    [prefixComment, "alex@example.test", "alex@example.test"],
    ["alex@example.test", namedComment, "alex@example.test"],
    [punycode, unicode, unicode],
    [unicode, "Alex <" + punycode + ">", unicode],
  ]) {
    const original = [destination + ", keep@example.test", source + ", " + neighbor, ""];
    const win = await draft("Equivalent recipients", original);
    assert.deepEqual(await mimeRecipients({ to: original[0], cc: original[1] }),
      [[mailbox, "keep@example.test"], [mailbox, "next@example.test"], []]);
    await start(win, "C", "cc", "A", "0", "T", "to");
    assert.equal(await run(win, `${get(move("confirm"))}.textContent`), "Replace in To");
    assert.match(await run(win, `${get(move("status"))}.textContent`), /already contains this address/);
    await key(win, "Escape");
    await until(win, `!${get("compose-recipient-move")}.open`);
    assert.deepEqual(await values(win), original);
    await start(win, "C", "cc", "A", "0", "T", "to");
    await activate(win, move("confirm"));
    const moved = [source + ", keep@example.test", neighbor, ""];
    assert.deepEqual(await values(win), moved, "retain the selected recipient spelling and adjacent addresses");
    const payload = await receipt(win, moved);
    assert.deepEqual(await mimeRecipients(payload),
      [[mailbox, "keep@example.test"], ["next@example.test"], []]);
    await activate(win, move("undo"));
    assert.deepEqual(await values(win), original, "undo restores the exact original address spelling, comments, and spacing");
    await receipt(win, original);
    await run(win, '$("compose").close(); showFeatures()');
    assert.match(await run(win, '$("features-panel").textContent'), /Move recipients between fields/);
    win.destroy();
  }
  assert.deepEqual(ipc.filter(channel => channel !== "host:aiGetConfig"
    && /^(mail:.*(send|draft|schedule)|host:ai|aiDraftWrite:)/i.test(channel)), []);
  assert.deepEqual(network, []);
  console.log("compose-recipient-move-electron-ok", process.platform, process.versions.electron,
    "keyboard Cc→To and To→Bcc, named and commented addresses, Unicode/Punycode MIME identity, neighbors, duplicate cancel/replace, undo, Preview Send, Features, zero sends/outbound");
}

const deadline = setTimeout(() => { console.error("Electron acceptance test timed out."); finish(1); }, 20000);

app.whenReady().then(main).then(() => finish(0)).catch(error => {
  console.error(error.stack || error);
  finish(1);
});

function finish(code) {
  clearTimeout(deadline);
  for (const win of BrowserWindow.getAllWindows()) win.destroy();
  fs.rmSync(temp, { recursive: true, force: true });
  app.exit(code);
}
