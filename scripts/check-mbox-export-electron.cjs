"use strict";

// Run with Electron and its matching better-sqlite3 binding, or pass "resolver"
// to Node for the synthetic host check. Native picker responses are injected.
const assert = require("node:assert/strict");
const childProcess = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const { createRequire } = require("node:module");
const os = require("node:os");
const path = require("node:path");
const { runInNewContext } = require("node:vm");

if (process.argv[2] === "resolver") {
  checkResolver().catch(error => { console.error(error); process.exitCode = 1; });
  return;
}

const { app, BrowserWindow, dialog, ipcMain, session } = require("electron");
const { simpleParser } = require("mailparser");

const mode = process.argv[2] ?? (process.env.MORROW_RUST_MBOXRD_FRAME ? "native" : "default");
assert(["default", "native", "missing", "malformed"].includes(mode));
if (mode === "native" || mode === "malformed") {
  assert(path.isAbsolute(process.env.MORROW_RUST_MBOXRD_FRAME ?? ""), "set MORROW_RUST_MBOXRD_FRAME to the absolute binary path");
}
const temp = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-mbox-export-"));
process.env.MORROW_MAIL_DIR = temp;
process.env.MORROW_MAIL_SECRETS = "memory";
if (mode === "default") delete process.env.MORROW_RUST_MBOXRD_FRAME;
if (mode === "missing") process.env.MORROW_RUST_MBOXRD_FRAME = path.join(temp, "missing-helper");

const executions = [];
const executable = process.env.MORROW_RUST_MBOXRD_FRAME;
const execFile = childProcess.execFile;
childProcess.execFile = (file, ...parameters) => {
  if (file !== executable) return execFile(file, ...parameters);
  const [args, options, callback] = parameters;
  const attempt = { args, options };
  const first = executions.length === 0;
  executions.push(attempt);
  const child = execFile(file, args, options, (error, stdout, stderr) => {
    attempt.error = error?.code ?? null;
    attempt.stdout = stdout;
    if (!error && mode === "malformed") {
      // Both corruptions keep MFR1. The bare line passes inverse decoding;
      // the altered octet passes the bare-line guard.
      stdout = first
        ? Buffer.from(stdout.toString("latin1").replace(/^MFR1>From /, "MFR1From "), "latin1")
        : Buffer.concat([stdout.subarray(0, -1), Buffer.from("!")]);
      attempt.corrupt = stdout;
    }
    callback(error, stdout, stderr);
  });
  attempt.pid = child.pid;
  return child;
};
app.setPath("userData", path.join(temp, "profile"));
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");
app.on("window-all-closed", () => {});
const engine = require("../host/mail/engine");
const local = require("../host/mail/local-folders");
const { createImporter } = require("../host/mail/mbox-import");

let destination, pickerCalls = 0;
const calls = [], network = [];
dialog.showSaveDialog = async (_window, options) => {
  pickerCalls++;
  assert.equal(options.defaultPath, "selected-messages.mbox");
  return { canceled: !destination, filePath: destination };
};

function message(subject, eol = "\n", mime = false) {
  const lines = ["From: Fixtures <sender@fixture.invalid>", "To: archive@fixture.invalid", "Subject: " + subject,
    "Date: Thu, 5 Nov 2026 12:00:00 +0800", "Message-ID: <" + subject.replace(/ /g, "-") + "@fixture.invalid>",
    "X-Fixture-Original: preserve this header"];
  if (mime) lines.push("MIME-Version: 1.0", 'Content-Type: multipart/mixed; boundary="fixture"', "",
    "--fixture", "Content-Type: text/plain", "");
  else lines.push("");
  lines.push("From - Thu Nov  5 10:00:00 2026", ">From already quoted", ">>From twice quoted");
  if (mime) lines.push("--fixture", 'Content-Type: application/octet-stream; name="file.bin"', "Content-Disposition: attachment",
    "Content-Transfer-Encoding: base64", "", "AP8qDQo=", "--fixture", 'Content-Type: image/png; name="inline.png"',
    "Content-ID: <fixture-inline>", "Content-Disposition: inline", "Content-Transfer-Encoding: base64", "", "iVBORw0KGgo=", "--fixture--");
  return Buffer.from(lines.join(eol) + eol);
}

// Independent mboxrd decoder. Split only at unescaped separators and decode
// body quoting without using the production reader or exporter.
function independentRead(file) {
  return fs.readFileSync(file).toString("latin1").split(/^From [^\n]+\n/gm).slice(1).map(entry => {
    const head = /\r?\n\r?\n/.exec(entry);
    assert(head);
    const body = head.index + head[0].length;
    return Buffer.from(entry.slice(0, body) + entry.slice(body).replace(/^>(>*From )/gm, "$1"), "latin1");
  });
}

async function checkResolver() {
  const resources = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-mbox-resolver-"));
  const filename = require.resolve("../host/mail/mbox-export");
  const requireHost = createRequire(filename);
  const fixture = { env: {}, versions: { electron: "fixture" }, platform: process.platform, resourcesPath: resources };
  const fixtureApp = { isPackaged: true };
  const helperName = process.platform === "win32" ? "morrow-mboxrd-frame.exe" : "morrow-mboxrd-frame";
  const bundled = path.join(resources, "morrow-rust", helperName);
  const lookups = [], launches = [];
  const sandbox = {
    module: { exports: {} }, Buffer, process: fixture,
    require(name) {
      if (name === "electron") return { app: fixtureApp };
      if (name === "node:fs") return { statSync(file, options) {
        lookups.push(file);
        return fs.statSync(file, options);
      } };
      if (name === "node:child_process") return { execFile(file, _args, _options, callback) {
        launches.push(file);
        callback(new Error("Simulated helper launch failure"));
      } };
      return requireHost(name);
    },
  };
  try {
    runInNewContext(fs.readFileSync(filename, "utf8"), sandbox, { filename });
    const { review, save } = sandbox.module.exports;
    const raw = message("Resolver fixture");
    const folderId = "local-folder:archive";
    const original = { folderId, size: raw.length, rawSha: createHash("sha256").update(raw).digest("hex") };
    const archive = { originalMetadata: () => original, raw: () => raw };
    const sources = [{ id: "local-message:resolver", folderId }];
    const { proof } = review(archive, sources);
    let fallbackBytes;
    async function check(name, stats, attempts) {
      const destination = path.join(resources, name + ".mbox");
      await save(archive, sources, proof, () => destination);
      assert.deepEqual(lookups.splice(0), stats, name);
      assert.deepEqual(launches.splice(0), attempts, name);
      const bytes = fs.readFileSync(destination);
      if (fallbackBytes) assert.deepEqual(bytes, fallbackBytes, name);
      else {
        assert.deepEqual(independentRead(destination), [raw], name);
        fallbackBytes = bytes;
      }
    }
    fs.mkdirSync(path.dirname(bundled));
    await check("unstaged", [bundled], []);
    fs.mkdirSync(bundled);
    await check("directory", [bundled], []);
    fs.rmdirSync(bundled);
    fs.writeFileSync(bundled, "");
    await check("packaged", [bundled], [bundled]);
    fixture.env.MORROW_RUST_MBOXRD_FRAME = "";
    await check("empty-override", [], []);
    delete fixture.env.MORROW_RUST_MBOXRD_FRAME;
    fixtureApp.isPackaged = false;
    await check("unpackaged", [], []);
    console.log("mbox-export-resolver-ok");
  } finally {
    fs.rmSync(resources, { recursive: true, force: true });
  }
}

async function wait(evaluate, expression) {
  for (let tries = 0; tries < 240; tries++) {
    if (await evaluate(`Boolean(${expression})`)) return;
    await new Promise(resolve => setTimeout(resolve, 25));
  }
  throw new Error("Timed out waiting for " + expression);
}

app.whenReady().then(async () => {
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*"] },
    (request, reply) => { network.push(request.url); reply({ cancel: true }); });
  await engine.init();
  const store = local.createLocalStore(path.join(temp, "local-folders.sqlite"));
  const subjects = ["Competition confirmation", "Event schedule", "Offline correspondence", "Archived attachment", "Keep on this computer"];
  const originals = subjects.map((subject, index) => message(subject, index % 2 ? "\r\n" : "\n", index === 0 || index === 3));
  const rows = [];
  for (const [index, raw] of originals.entries()) {
    const { message_id } = store.save("fixture:" + index, local.ARCHIVE_ID, await local.parseArchive(raw), { unread: true, isStarred: true });
    rows.push(message_id);
  }
  const { message_id: unsupportedId } = store.save("fixture:incompatible", local.ARCHIVE_ID,
    await local.parseArchive(message("No terminal newline").subarray(0, -1)));
  const html = path.resolve(__dirname, "../renderer/index.html");
  const preload = path.resolve(__dirname, "../renderer/preload.js");
  const channels = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  for (const channel of channels) ipcMain.handle(channel, async (event, params) => {
    switch (channel) {
      case "morrow:configGetOnboarding": return { status: "existing" };
      case "morrow:configGetChangelogSeen":
      case "app:getVersion": return "1.0.0";
      case "morrow:configGetMailView": return { layout: "right" };
      case "mail:exportLocalMbox": {
        const result = await engine.answer(channel, [params], event);
        calls.push({ action: params.action, result });
        return result;
      }
      case "mail:localFolders":
      case "mail:listFromCache":
      case "mail:listWindowRead":
        return engine.answer(channel, [params], event);
      default: return { success: true, data: [] };
    }
  });

  const win = new BrowserWindow({ show: false, width: 1120, height: 850, webPreferences: {
    preload, sandbox: true, contextIsolation: true, backgroundThrottling: false,
  } });
  const evaluate = expression => win.webContents.executeJavaScript(expression);
  await win.loadFile(html);
  await wait(evaluate, "notificationShellReady");
  const messages = [...rows, unsupportedId].map(id => store.message(id));
  // Fixture setup sets the currently loaded local list. Selection and export
  // still run through the real renderer context menu, preload and engine.
  async function begin(selected, subjects) {
    await wait(evaluate, "!state.busy");
    const clicked = await evaluate(`(() => {
      state.accountId = ${JSON.stringify(local.ACCOUNT_ID)};
      state.folderId = ${JSON.stringify(local.ARCHIVE_ID)};
      state.emails = ${JSON.stringify(messages)};
      commitSelection({ ids: ${JSON.stringify(selected)}, anchor: "" });
      openSelectionMenu(100, 100);
      const item = [...document.querySelectorAll("#organize-menu [role=menuitem]")]
        .find(button => button.textContent === "Export selected as MBOX…");
      if (!item || item.disabled) return false;
      item.click();
      return true;
    })()`);
    assert(clicked, "the selected local rows have an enabled export action");
    await wait(evaluate, 'document.getElementById("confirm").open');
    const review = await evaluate('document.getElementById("confirm-body").textContent');
    assert.match(review, new RegExp(`^${selected.length} selected`));
    for (const title of subjects) assert(review.includes(title));
    assert(!review.includes("Keep on this computer"));
  }
  async function finish() {
    const count = calls.length;
    await evaluate('document.getElementById("confirm-ok").click(); true');
    await wait(evaluate, '!document.getElementById("confirm").open');
    for (let tries = 0; tries < 240 && calls.length === count; tries++) await new Promise(resolve => setTimeout(resolve, 25));
    assert.equal(calls.length, count + 1);
    return calls.at(-1).result;
  }

  const importer = createImporter({ store });
  const hashes = {};
  const archivePids = {};
  try {
    if (mode === "default") await checkResolver();
    for (const [name, indices] of [["volunteer", [1, 0]], ["consultant", [2, 3]]]) {
      destination = path.join(temp, name + ".mbox");
      await begin(indices.map(index => rows[index]), indices.map(index => subjects[index]));
      const start = executions.length;
      assert.deepEqual((await finish()).data, { saved: true, count: 2 });
      const expected = indices.map(index => originals[index]);
      const attempts = executions.slice(start);
      assert.equal(attempts.length, { default: 0, native: 2, missing: 1, malformed: 1 }[mode]);
      for (const [index, attempt] of attempts.entries()) {
        assert.deepEqual(attempt.args, []);
        assert.deepEqual(attempt.options.env, {});
        if (mode === "missing") {
          assert.equal(attempt.error, "ENOENT");
          continue;
        }
        assert(Number.isInteger(attempt.pid) && attempt.pid > 0);
        assert.equal(attempt.error, null);
        const original = expected[index].toString("latin1");
        const divider = /\r?\n\r?\n/.exec(original);
        assert(divider);
        const lines = original.slice(divider.index + divider[0].length).split("\n");
        const framed = lines.map(line => /^>*From /.test(line) ? ">" + line : line).join("\n");
        assert.deepEqual(attempt.stdout, Buffer.from("MFR1" + framed, "latin1"));
        if (mode === "malformed") assert.notDeepEqual(attempt.corrupt, attempt.stdout);
      }
      archivePids[name] = attempts.flatMap(({ pid }) => pid ? [pid] : []);
      hashes[name] = createHash("sha256").update(fs.readFileSync(destination)).digest("hex");
      const bytes = independentRead(destination);
      assert.deepEqual(bytes, expected);
      const decoded = await simpleParser(bytes[1]);
      assert.equal(decoded.headers.get("x-fixture-original"), "preserve this header");
      assert.match(decoded.text, /\n>From already quoted\n/);
      assert.deepEqual(decoded.attachments.map(part => [part.content, part.contentId || ""]),
        [[Buffer.from([0, 255, 42, 13, 10]), ""], [Buffer.from("iVBORw0KGgo=", "base64"), "<fixture-inline>"]]);
      const folder = store.manageFolder({ action: "create", name }).id;
      const job = await importer.select([destination]);
      importer.start(job.id, { destination: folder, variant: "mboxrd" });
      await importer.idle();
      assert.equal(importer.status(job.id).imported, 2);
      const imported = store.list({ folderId: folder }).emails;
      for (const index of indices) {
        const row = imported.find(item => item.subject === subjects[index]);
        assert.deepEqual(store.raw(row.id), originals[index]);
        assert(!row.unread && !row.isStarred, "separately stored local flags are excluded");
      }
    }
    await begin([rows[0]], [subjects[0]]);
    await evaluate('document.getElementById("confirm-cancel").click(); true');
    await wait(evaluate, '!document.getElementById("confirm").open');
    assert.equal(pickerCalls, 2, "cancel review never opens the save picker");

    destination = null;
    await begin([rows[0]], [subjects[0]]);
    assert.deepEqual((await finish()).data, { cancelled: true });

    destination = path.join(temp, "existing.mbox");
    fs.writeFileSync(destination, "unchanged");
    await begin([rows[0]], [subjects[0]]);
    assert.match((await finish()).error.message, /already exists/);
    assert.equal(fs.readFileSync(destination, "utf8"), "unchanged");

    destination = path.join(temp, "incompatible.mbox");
    await begin([rows[0], unsupportedId], [subjects[0], "No terminal newline"]);
    assert.match((await finish()).error.message, /Message 2 cannot round-trip/);
    assert(!fs.existsSync(destination));
    assert(!fs.readdirSync(temp).some(name => name.startsWith(".morrow-mbox-")));
    for (const [index, id] of rows.entries()) {
      assert.deepEqual(store.raw(id), originals[index]);
      assert.equal(store.message(id).folderId, local.ARCHIVE_ID);
      assert(store.message(id).unread && store.message(id).isStarred);
    }
    assert.deepEqual(network, []);
    console.log("mbox-export-sha256", JSON.stringify(hashes));
    console.log("mbox-export-helper", mode, JSON.stringify(archivePids));
    console.log("mbox-export-electron-ok: two selected archives, independent original/MIME byte checks and reimport; cancel, no overwrite, incompatible original, source unchanged, zero network");
  } finally {
    await importer.stop();
    store.close();
    win.destroy();
  }
}).then(async () => {
  await engine.stopLocalImports();
  engine.closeLocalArchiveForTest();
  await require("../host/mail/db").close();
  fs.rmSync(temp, { recursive: true, force: true });
  app.exit(0);
}).catch(error => { console.error(error); app.exit(1); });
