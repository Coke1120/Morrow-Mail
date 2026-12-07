"use strict";

// Runs the production main, preload, IPC and renderer on isolated profiles.
const assert = require("node:assert/strict");
const childProcess = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { setTimeout: delay } = require("node:timers/promises");

const channel = "mail:listTemplates";
const suffix = process.platform === "win32" ? ".exe" : "";
const binary = path.resolve(__dirname, "../rust/template-list/target/release/morrow-template-list" + suffix);
const mailboxError = "Choose a connected mailbox for templates.";
const readinessError = "Local mail is still opening. Try again when the mailbox is ready.";
const fail = (code, message) => ({ success: false, error: { code, message, status: 0, retryable: false } });

async function until(read) {
  const deadline = Date.now() + 8000;
  while (Date.now() < deadline) {
    const value = await read();
    if (value) return value;
    await delay(40);
  }
  throw new Error("Timed out waiting for the Templates renderer");
}

async function exercise() {
  const { app, BrowserWindow } = require("electron");
  app.setPath("userData", process.env.MORROW_USER_DATA);
  app.commandLine.appendSwitch("disable-background-networking");
  const executions = [];
  let omitData = false;
  const execFile = childProcess.execFile;
  childProcess.execFile = (file, args, options, callback) => execFile(file, args, options, (error, stdout, stderr) => {
    if (file === binary) {
      if (omitData && !error) {
        const reply = JSON.parse(stdout);
        delete reply.data;
        stdout = JSON.stringify(reply);
      }
      executions.push({ error: error?.code ?? null, data: error ? null : JSON.parse(stdout) });
    }
    callback(error, stdout, stderr);
  });
  require("../host/main");
  const db = require("../host/mail/db");
  const win = await until(() => BrowserWindow.getAllWindows().find(w =>
    w.webContents.getURL().endsWith("/renderer/index.html") && !w.webContents.isLoading()));
  const evalRenderer = source => win.webContents.executeJavaScript(source);
  await until(() => evalRenderer('typeof notificationShellReady !== "undefined" && notificationShellReady'));
  for (const id of ["populated", "empty"]) {
    db.insertAccount({ id, email: id + "@example.test", username: id, profile: "custom",
      imapHost: "imap.example.test", imapPort: 993, imapTls: true,
      smtpHost: "smtp.example.test", smtpPort: 587, smtpTls: true, createdAt: 1 });
  }
  const seed = (name, subject, htmlBody) => {
    const { id } = db.saveMailTemplate("populated", { name, subject, htmlBody });
    return { id, name, subject, htmlBody };
  };
  const zulu = seed("Zulu", "Plain", "<p>One</p>");
  const alpha = seed("alpha", "多語 🌱", "<p><strong>Two &amp; 三</strong></p>");
  const invoke = params => evalRenderer(`window.morrow.invoke(${JSON.stringify(channel)}, ${JSON.stringify(params)})`);
  const cases = [
    [{ accountId: "populated" }, { success: true, data: [alpha, zulu] }],
    [{ accountId: "empty" }, { success: true, data: [] }],
    [{ accountId: "unknown" }, fail("template_mailbox", mailboxError)],
    [{ accountId: 7 }, fail("template_mailbox", mailboxError)],
    [undefined, fail("template_mailbox", mailboxError)],
    [{ accountId: "🌱".repeat(129) }, fail("template_mailbox", mailboxError)],
  ];
  for (const [params, expected] of cases) assert.deepEqual(await invoke(params), expected);

  // The real host normally attaches this renderer after storage opens.
  // Force the readiness predicate to exercise the earlier failure through IPC.
  const isReady = db.isReady;
  db.isReady = () => false;
  try {
    assert.deepEqual(await invoke({ accountId: "unknown" }), fail("mail_not_ready", readinessError));
  } finally {
    db.isReady = isReady;
  }

  await evalRenderer(`(async () => {
    state.accounts = (await window.morrow.invoke("mail:listAccounts")).data;
    state.accountId = "populated";
    state.allInbox = state.outbox = false;
    document.getElementById("rail-templates").click();
  })()`);
  const rows = '[...document.querySelectorAll("#templates-list button")]';
  await until(() => evalRenderer(`${rows}.length === 2`));
  assert.deepEqual(await evalRenderer(`${rows}.map(row => row.textContent)`), [alpha.name, zulu.name]);
  await evalRenderer(`${rows}[0].click()`);
  assert.equal(await evalRenderer('document.querySelector("#template-preview strong")?.textContent'), "Two & 三");
  db.isReady = () => false;
  try {
    await evalRenderer('document.getElementById("rail-templates").click()');
    await until(() => evalRenderer('document.getElementById("templates-status").classList.contains("error")'));
    assert.equal(await evalRenderer('document.getElementById("templates-status").textContent'), readinessError);
  } finally {
    db.isReady = isReady;
  }

  if (process.env.MORROW_TEMPLATE_LIST_RUST) {
    assert.deepEqual(executions, [...cases.map(([, data]) => data), fail("mail_not_ready", readinessError),
      cases[0][1], fail("mail_not_ready", readinessError)].map(data => ({ error: null, data })));
    omitData = true;
    await evalRenderer('document.getElementById("rail-templates").click()');
    await until(() => evalRenderer(`${rows}.length === 2`));
    assert.deepEqual(await evalRenderer(`${rows}.map(row => row.textContent)`), [alpha.name, zulu.name]);
    assert.deepEqual(executions.slice(9), [{ error: null, data: { success: true } }]);
    process.env.MORROW_TEMPLATE_LIST_RUST = binary + ".missing";
    assert.deepEqual(await invoke(cases[0][0]), cases[0][1]);
  } else {
    assert.deepEqual(executions, []);
  }
  assert.deepEqual(db.mailTemplates("populated"), [alpha, zulu]);
  console.log(`Templates Electron ${executions.length ? "Rust" : "JS"}: 7 IPC replies and 2 UI cases passed${executions.length ? ", missing helper and incomplete reply fallbacks passed" : ""}`);
  app.quit();
}

function checkTemplateValidation() {
  for (const [candidate, expected] of [
    [{ name: "Valid", subject: "Subj", htmlBody: "<p><strong>Hi</strong> <a href=\"https://example.test\">Link</a></p>" }, { success: true, data: true }],
    [{ name: "Bad", subject: "Subj", htmlBody: "<p onclick=\"alert(1)\">X</p>" }, { success: false, error: { code: "template_markup", status: 0, retryable: false } }],
    [{ name: "XSS", subject: "Subj", htmlBody: "<script>alert(1)</script>" }, { success: false, error: { code: "template_markup", status: 0, retryable: false } }],
    [{ name: "Line\nBreak", subject: "Subj", htmlBody: "<p>Ok</p>" }, { success: false, error: { code: "template_fields", status: 0, retryable: false } }],
  ]) {
    const out = childProcess.spawnSync(binary, ["--validate-template-stdin"], {
      input: JSON.stringify(candidate),
      encoding: "utf8",
      timeout: 15000,
    });
    assert.ifError(out.error);
    assert.equal(out.status, 0, out.stderr);
    assert.deepEqual(JSON.parse(out.stdout), expected);
  }
}

function main() {
  if (process.versions.electron) {
    exercise().catch(error => { console.error(error); require("electron").app.exit(1); });
    return;
  }
  fs.accessSync(binary, fs.constants.X_OK);
  checkTemplateValidation();
  for (const executable of ["", binary]) {
    const profile = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-template-parity-"));
    try {
      const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !/^(MORROW_|ELECTRON_|NODE_OPTIONS$)/.test(key)));
      Object.assign(env, { HOME: profile, USERPROFILE: profile, APPDATA: profile, LOCALAPPDATA: profile,
        XDG_CONFIG_HOME: profile, XDG_DATA_HOME: profile, XDG_CACHE_HOME: profile, MORROW_USER_DATA: profile,
        MORROW_MAIL_DIR: profile, MORROW_AI_CONFIG_DIR: profile, MORROW_MAIL_SECRETS: "memory",
        MORROW_TEMPLATE_LIST_RUST: executable });
      const result = childProcess.spawnSync(require("electron"), [__filename], {
        env, stdio: "inherit", timeout: 24000, killSignal: "SIGKILL",
      });
      if (result.error) throw result.error;
      assert.equal(result.status, 0);
    } finally {
      fs.rmSync(profile, { recursive: true, force: true, maxRetries: 3 });
    }
  }
}

main();
