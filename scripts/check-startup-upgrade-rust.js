"use strict";

const assert = require("node:assert/strict");
const { execFileSync, spawn, spawnSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const { once } = require("node:events");
const fs = require("node:fs");
const path = require("node:path");
const readline = require("node:readline");
const Database = require("better-sqlite3");
const { account } = require("./mail-performance-fixture");

const repo = fs.realpathSync(path.join(__dirname, ".."));
const crate = path.join(repo, "rust", "startup-upgrade-fixture");
const target = path.join(crate, "target");
const writerName = "morrow-startup-upgrade-fixture";
const binary = path.join(target, "debug", writerName);
const desktopCrate = path.join(repo, "rust", "desktop-macos");
const desktopTarget = path.join(desktopCrate, "target");
const desktop = path.join(desktopTarget, "debug", "morrow-desktop-macos");
const legacyRef = "e0fb332a750af5a41fd1edc2373dd1e79fc1fb1b";
const markerName = ".morrow-startup-upgrade-fixture";
const packagedPrefix = "morrow-startup-upgrade-";
const invalidDirectory = /private canonical startup-upgrade fixture directory/;
const journalMagic = Buffer.from("d9d505f920a163d7", "hex");
const accountId = "synthetic";
const count = 300;
const timeout = 30000;
const whitespace = [null, "", " \t\r\n\u00a0\u200a\u202f\ufeff", "\u200b", "bodyneedle"];
const large = "largebodyneedle " + "large ".repeat(180000);
const messages = Array.from({ length: count }, (_, index) => ({
  id: "legacy-" + String(index).padStart(4, "0"),
  html_body: index === 0 ? `<p>${large}</p>` : null,
  text_body: index === 0 ? large : whitespace[index % whitespace.length],
}));
const expected = messages.map(({ id, html_body, text_body }) => ({ id, has_body: hasBody(html_body, text_body) }));

function hasBody(html, text) {
  return Number(!!(html?.trim() || text?.trim()));
}

function sql(file, work, readonly = true) {
  const db = new Database(file, { readonly, fileMustExist: true });
  try { return work(db); } finally { db.close(); }
}

function digest(file) {
  return createHash("sha256").update(fs.readFileSync(file)).digest("hex");
}

function copy(source, destination) {
  fs.copyFileSync(source, destination, fs.constants.COPYFILE_EXCL);
  fs.chmodSync(destination, 0o600);
}

function bodyColumn(raw) {
  return raw.prepare("PRAGMA table_info(messages)").all().find(row => row.name === "has_body");
}

function checkContents(raw) {
  assert.deepEqual(raw.pragma("integrity_check"), [{ integrity_check: "ok" }]);
  assert.deepEqual(raw.prepare("SELECT id, html_body, text_body FROM messages ORDER BY id").all(), messages);
}

function searchState(raw) {
  return [
    raw.prepare("SELECT * FROM message_fts_meta ORDER BY meta_key").all(),
    raw.prepare("SELECT * FROM message_fts_doc ORDER BY message_id").all(),
    raw.prepare("SELECT * FROM message_fts ORDER BY term, message_id, field").all(),
  ];
}

function bodySchema(raw) {
  const { name, type, notnull, dflt_value, pk } = bodyColumn(raw);
  const objects = raw.prepare(`SELECT name, type, sql FROM sqlite_master WHERE name IN
    ('messages_body_metadata_pending', 'message_body_metadata_insert', 'message_body_metadata_update') ORDER BY name`).all();
  assert.equal(objects.length, 3);
  return [{ name, type, notnull, dflt_value, pk }, ...objects.map(row => ({ ...row, sql: row.sql.replace(/\s+/g, " ") }))];
}

function loadLegacy(directory, installed, windows) {
  const source = path.join(directory, "legacy-source");
  for (const name of ["host/mail/db.js", "host/mail/persistence.js", "host/mail/sender-header.js", "host/performance-diagnostics.js",
    "host/debug-log.js", "shared/compose-policy.js", "shared/mailbox-roles.js", "shared/primary-mailboxes.js"]) {
    const destination = path.join(source, name);
    fs.mkdirSync(path.dirname(destination), { recursive: true });
    const content = execFileSync("git", ["show", `${legacyRef}:${name}`], { cwd: repo, timeout });
    fs.writeFileSync(destination, content, { flag: "wx" });
  }
  if (installed) fs.symlinkSync(path.join(repo, "node_modules"), path.join(source, "node_modules"), windows ? "junction" : "dir");
  return require(path.join(source, "host/mail/db.js"));
}

async function seedLegacy(legacy, file) {
  try {
    await legacy.open(file);
    legacy.transaction(() => {
      legacy.insertAccount({ ...account, id: accountId });
      legacy.replaceFolders(accountId, [{ path: "INBOX", name: "Inbox", wellKnown: "inbox" }]);
      for (const [index, row] of messages.entries()) {
        legacy.insertMessage({ id: row.id, accountId, folderPath: "INBOX", uid: index + 1, uidValidity: 1,
          threadId: row.id, date: "2026-11-01", listSortTs: index, htmlBody: row.html_body, textBody: row.text_body });
      }
    });
    await legacy.checkpoint();
  } finally { await legacy.close(); }

  sql(file, raw => {
    raw.transaction(() => {
      // The legacy insert API maps the fixture's empty strings to NULL.
      const preserveEmpty = raw.prepare("UPDATE messages SET text_body = '' WHERE id = ?");
      for (const row of messages) if (row.text_body === "") preserveEmpty.run(row.id);
      raw.prepare("UPDATE message_fts_meta SET meta_value = 'legacy' WHERE meta_key = 'version'").run();
    })();
  }, false);
  fs.chmodSync(file, 0o400);
}

function checkReaderBodies(reader) {
  for (const row of messages) {
    const { id, html_body, text_body } = reader.messageById(row.id);
    assert.deepEqual({ id, html_body, text_body }, row);
  }
}

async function currentJsReference(file) {
  const current = require("../host/mail/db");
  const events = [];
  const unsubscribe = current.subscribeStartupProgress(event => events.push(event));
  try {
    await current.open(file);
    assert.equal(current.isReady(), true);
    checkReaderBodies(current);
    assert.deepEqual(expected.map(({ id }) => {
      const { has_body, ...header } = current.messageById(id, { headersOnly: true });
      assert.equal(Object.hasOwn(header, "html_body") || Object.hasOwn(header, "text_body"), false);
      return { id: header.id, has_body };
    }), expected);
    const progress = events.filter(event => event.phase === "body-backfill" && Number.isSafeInteger(event.completed));
    assert.deepEqual([...new Set(events.map(event => event.phase))],
      ["idle", "copy", "journal", "migrate", "body-backfill", "summaries", "search", "admit", "ready"]);
    assert.equal(progress[0].completed, 0);
    assert.equal(progress.at(-1).completed, count);
    assert.ok(progress.every(event => event.total === count));
    assert.ok(current.searchMessages({ query: "largebodyneedle" }).some(row => row.id === messages[0].id));
    await current.checkpoint();
  } finally { unsubscribe(); await current.close(); }
  return sql(file, raw => {
    checkContents(raw);
    const [meta, docs, terms] = searchState(raw);
    assert.ok(meta.some(row => row.meta_key === "version" && row.meta_value !== "legacy"));
    assert.ok(!meta.some(row => row.meta_key === "rebuild"));
    assert.deepEqual(docs.map(row => row.message_id), messages.map(row => row.id));
    assert.ok(terms.some(row => row.message_id === messages[0].id && row.term === "largebodyneedle"));
    return bodySchema(raw);
  });
}

function markCopy(file, launch) {
  if (launch?.windows) {
    for (const suffix of ["journal", "wal", "shm"]) fs.writeFileSync(`${file}-${suffix}`, "", { flag: "wx" });
    const sealed = runSync({ command: launch.writer, args: ["--seal"], cwd: path.dirname(file) });
    assert.equal(sealed.status, 0, sealed.stderr);
    return;
  }
  const { dev, ino } = fs.statSync(file, { bigint: true });
  fs.writeFileSync(path.join(path.dirname(file), markerName),
    `morrow-startup-upgrade-fixture-v1\n${dev}:${ino}\n`, { flag: "wx" });
}

function runSync({ command, args, cwd, env }, input = "") {
  const child = spawnSync(command, args, { cwd, env, input, encoding: "utf8", timeout });
  assert.ifError(child.error);
  return child;
}

function rejected(launch, reason, preflight = false) {
  const child = runSync(launch);
  assert.equal(child.status, 1, child.stderr);
  assert.equal(child.stdout, "");
  assert.doesNotMatch(child.stderr, /WKWebView/);
  if (launch.windows) assert.doesNotMatch(child.stderr, /WebView2/);
  assert.match(child.stderr, reason);
  if (preflight) assert.doesNotMatch(child.stderr, /Startup-upgrade fixture writer did not complete/);
}

function checkGuards(launch, directory, file) {
  const refused = reason => rejected(launch, reason);
  const untouched = digest(file);
  refused(/fixture marker/);
  markCopy(file, launch);
  if (!launch.windows) {
    fs.chmodSync(directory, 0o755);
    try { refused(invalidDirectory); } finally { fs.chmodSync(directory, 0o700); }
  }
  const links = launch.windows
    ? [(_source, name) => fs.symlinkSync(directory, name, "junction"), fs.linkSync]
    : [fs.symlinkSync, fs.linkSync];
  const original = path.join(directory, "linked-source.sqlite");
  const marker = path.join(directory, markerName);
  fs.renameSync(marker, original);
  for (const link of links) {
    link(original, marker);
    refused(/regular, single-link fixture file/);
    fs.unlinkSync(marker);
  }
  if (launch.windows) {
    fs.copyFileSync(original, marker, fs.constants.COPYFILE_EXCL);
    refused(/marker does not match this copy/);
    fs.unlinkSync(marker);
  }
  fs.renameSync(original, marker);
  fs.renameSync(file, original);
  for (const link of links) {
    link(original, file);
    refused(/regular, single-link fixture file/);
    fs.unlinkSync(file);
  }
  copy(original, file);
  refused(/marker does not match this copy/);
  fs.unlinkSync(file);
  fs.renameSync(original, file);

  const journal = file + "-journal";
  const saved = journal + ".saved";
  if (launch.windows) fs.renameSync(journal, saved);
  const linked = Buffer.from("synthetic journal target");
  fs.writeFileSync(original, linked, { flag: "wx" });
  for (const link of links) {
    link(original, journal);
    refused(/regular, single-link fixture file/);
    assert.deepEqual(fs.readFileSync(original), linked);
    fs.unlinkSync(journal);
  }
  if (launch.windows) {
    fs.writeFileSync(journal, "", { flag: "wx" });
    refused(/marker does not match this copy/);
    fs.unlinkSync(journal);
    fs.renameSync(saved, journal);
  }
  fs.writeFileSync(journal, Buffer.concat([Buffer.alloc(8), journalMagic]), { flag: launch.windows ? "r+" : "wx" });
  refused(/super-journal trailer/);
  if (launch.windows) fs.truncateSync(journal, 0);
  else fs.unlinkSync(journal);
  for (const suffix of ["wal", "shm"]) {
    const sidecar = file + "-" + suffix;
    if (launch.windows) {
      fs.writeFileSync(sidecar, "unexpected", { flag: "r+" });
      refused(/fixture without WAL or SHM contents/);
      fs.truncateSync(sidecar, 0);
    } else {
      fs.writeFileSync(sidecar, "", { flag: "wx" });
      refused(/fixture without WAL or SHM sidecars/);
      fs.unlinkSync(sidecar);
    }
  }
  assert.equal(digest(file), untouched);
}

function checkNativeSmoke(stderr, closed) {
  assert.match(stderr, /^WKWebView Saved theme applied; sync status delivered and unsubscribed; Templates rows/m);
  assert.match(closed, /^WKWebView closed; fixture replies=[1-9]\d*, Rust Templates replies=4$/);
}

function checkWindowsSmoke(lines) {
  assert.match(lines.shift(), /^WebView2 fixture profile: /);
  assert.match(lines.shift(), /^WebView2 Runtime: /);
  assert.match(lines.shift(), /^WebView2 Saved theme applied; sync status delivered and unsubscribed; Templates rows/);
  assert.match(lines.shift(), /^WebView2 closed; fixture replies=[1-9]\d*, Rust Templates replies=4$/);
  assert.deepEqual(lines, []);
}

function checkBackupGuard(launch, backup, fixture) {
  const original = digest(fixture);
  const hidden = backup + ".saved";
  const invalidBackup = launch.windows ? /Fixture backup|read-only legacy-backup\.sqlite/ : /legacy-backup\.sqlite.*0400/;
  const links = launch.windows
    ? [(_source, name) => fs.symlinkSync(path.dirname(backup), name, "junction"), fs.linkSync]
    : [fs.symlinkSync, fs.linkSync];
  fs.renameSync(backup, hidden);
  try {
    rejected(launch, /Fixture backup/, !launch.windows);
    for (const link of links) {
      link(hidden, backup);
      try { rejected(launch, invalidBackup, !launch.windows); } finally { fs.unlinkSync(backup); }
    }
    if (launch.windows) {
      fs.copyFileSync(hidden, backup, fs.constants.COPYFILE_EXCL);
      fs.chmodSync(backup, 0o400);
      try { rejected(launch, /marker does not match this copy/); } finally { fs.unlinkSync(backup); }
    }
  } finally { fs.renameSync(hidden, backup); }
  fs.chmodSync(backup, 0o600);
  try { rejected(launch, invalidBackup, !launch.windows); } finally { fs.chmodSync(backup, 0o400); }
  assert.equal(digest(fixture), original);
}

function installDevBundle(directory) {
  const zip = path.join(directory, "Morrow-Mail-Rust-Dev-macos-arm64.zip");
  const applications = path.join(directory, "Applications");
  const app = path.join(applications, "Morrow Mail Rust Dev.app", "Contents");
  const cwd = path.join(directory, "launch-cwd");
  execFileSync(process.execPath, [path.join(desktopCrate, "package-dev.js"), zip], { cwd: repo, stdio: "inherit" });
  fs.mkdirSync(applications, { mode: 0o700 });
  fs.mkdirSync(cwd, { mode: 0o700 });
  execFileSync("/usr/bin/ditto", ["-x", "-k", zip, applications], { cwd, timeout });
  const command = path.join(app, "MacOS", "morrow-desktop-macos");
  const writer = path.join(app, "MacOS", writerName);
  for (const file of [command, writer]) {
    assert.equal(execFileSync("/usr/bin/lipo", ["-archs", file], { cwd, encoding: "utf8", timeout }).trim(), "arm64");
  }
  const licenses = path.join(app, "Resources", "licenses");
  for (const crate of ["rusqlite-", "libsqlite3-sys-", "icu_collator-", "icu_collator_data-"]) {
    const name = fs.readdirSync(licenses).find(name => name.startsWith(crate));
    assert.ok(name, `missing packaged license for ${crate}`);
    assert.ok(fs.statSync(path.join(licenses, name, "package-license.txt")).size > 0);
  }
  return { command, args: [], cwd, native: true, writer };
}

function checkInstalledPaths(launchFor, launch, directory, backup) {
  const rejectPath = launch => rejected(launch, invalidDirectory, true);
  const { dir: parent, base: name } = path.parse(directory);
  rejectPath(launchFor(name));
  rejectPath(launchFor(`${parent}/./${name}`));
  for (const prefix of ["startup-upgrade-", packagedPrefix + "_"]) {
    const wrongName = fs.mkdtempSync(path.join(parent, prefix));
    try { rejectPath(launchFor(wrongName)); } finally { fs.rmdirSync(wrongName); }
  }
  const alias = fs.mkdtempSync(path.join(parent, packagedPrefix));
  fs.rmdirSync(alias);
  fs.symlinkSync(directory, alias, "dir");
  try { rejectPath(launchFor(alias)); } finally { fs.unlinkSync(alias); }

  const nested = fs.mkdtempSync(path.join(launch.cwd, packagedPrefix));
  const decoy = path.join(nested, "fixture.sqlite");
  const decoyBackup = path.join(nested, "legacy-backup.sqlite");
  copy(backup, decoy);
  copy(backup, decoyBackup);
  fs.chmodSync(decoyBackup, 0o400);
  markCopy(decoy);
  rejectPath({ ...launchFor(nested), env: { ...process.env, TMPDIR: launch.cwd } });
  assert.equal(digest(decoy), digest(backup));
}

function windowsPowerShell(script, vars) {
  const shell = path.join(process.env.SystemRoot, "System32", "WindowsPowerShell", "v1.0", "powershell.exe");
  return execFileSync(shell, ["-NoProfile", "-NonInteractive", "-Command",
    `$ErrorActionPreference = 'Stop'; [Console]::OutputEncoding = [Text.Encoding]::UTF8; ${script}`],
  { env: { ...process.env, ...vars }, encoding: "utf8", timeout }).trim();
}

function windowsTempParent() {
  const temp = windowsPowerShell(`
    $temp = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'Temp'
    $drive = [IO.DriveInfo]::new([IO.Path]::GetPathRoot($temp))
    if ($drive.DriveType -ne 'Fixed' -or $drive.DriveFormat -ne 'NTFS') { throw 'The fixture requires local NTFS' }
    $temp
  `);
  return fs.realpathSync.native(temp);
}

function windowsApp(file, directory) {
  const command = fs.realpathSync.native(path.resolve(file));
  assert.equal(path.basename(command).toLowerCase(), "morrow-desktop-windows.exe");
  const installed = path.dirname(command);
  assert.ok(fs.statSync(path.join(installed, "Uninstall.exe")).isFile());
  const cwd = path.join(directory, "launch-cwd");
  fs.mkdirSync(cwd);
  return { command, args: [], cwd, native: true, windows: true, writer: path.join(installed, writerName + ".exe") };
}

function checkWindowsPaths(launchFor, launch, directory) {
  const { dir: parent, base: name } = path.parse(directory);
  rejected(launchFor(name), invalidDirectory, true);
  rejected(launchFor(`${parent}\\.\\${name}`), invalidDirectory, true);
  const nested = fs.mkdtempSync(path.join(launch.cwd, packagedPrefix));
  rejected({ ...launchFor(nested), env: { ...process.env, TEMP: launch.cwd, TMP: launch.cwd } }, invalidDirectory, true);
  const alias = fs.mkdtempSync(path.join(parent, packagedPrefix));
  fs.rmdirSync(alias);
  fs.symlinkSync(directory, alias, "junction");
  try { rejected(launchFor(alias), invalidDirectory, true); } finally { fs.unlinkSync(alias); }
  rejected({ ...launch, args: [path.join(path.dirname(launch.command), "app"), ...launch.args] }, /usage:/);
}

function checkOrdinarySmoke(app, launch, directory) {
  const smoke = () => {
    const child = runSync({ ...app, args: [...app.args, "--smoke"], cwd: directory });
    assert.equal(child.status, 0, child.stderr);
    if (app.windows) {
      checkWindowsSmoke(child.stdout.trimEnd().split(/\r?\n/));
      return;
    }
    checkNativeSmoke(child.stderr, child.stdout.trimEnd());
    if (app.writer) console.log(`startup-upgrade-macos-installed ordinary: ${child.stdout.trimEnd()}`);
  };
  if (!app.writer) {
    smoke();
    return;
  }
  const saved = app.writer + ".saved";
  const missingWriter = /canonical startup-upgrade fixture writer/;
  fs.renameSync(app.writer, saved);
  try {
    smoke();
    rejected(launch, missingWriter, true);
    if (app.windows) fs.linkSync(saved, app.writer);
    else fs.symlinkSync(saved, app.writer);
    try { rejected(launch, missingWriter, true); } finally { fs.unlinkSync(app.writer); }
  } finally { fs.renameSync(saved, app.writer); }
}

function batchSize(line, marker) {
  assert.match(line, new RegExp(`^${marker} [1-9]\\d*$`));
  const size = Number(line.slice(marker.length + 1));
  assert.ok(size <= 64, `batch exceeded 64 IDs: ${size}`);
  return size;
}

function runFixture(launch, pending) {
  const child = runSync(launch, launch.native ? "" : "continue\n".repeat(pending));
  assert.equal(child.status, 0, child.stderr);
  const [start, ...batches] = child.stdout.trimEnd().split(/\r?\n/);
  if (launch.windows) {
    const webview = batches.findIndex(line => line.startsWith("WebView2"));
    assert.ok(webview >= 0, "expected the installed WebView2 smoke after the writer");
    checkWindowsSmoke(batches.splice(webview));
  }
  else if (launch.native) checkNativeSmoke(child.stderr, batches.pop());
  assert.equal(start, `pending ${pending}`);
  assert.equal(batches.reduce((sum, line) => sum + batchSize(line, "batch"), 0), pending);
  return batches.length;
}

function windowsWriter(parent, writer) {
  const child = JSON.parse(windowsPowerShell(`
    $children = @(Get-CimInstance Win32_Process -Filter ('ParentProcessId = ' + $env:MORROW_FIXTURE_PARENT))
    if ($children.Count -ne 1) { throw 'Expected one fixture writer' }
    $children[0] | Select-Object ProcessId,ExecutablePath,CommandLine | ConvertTo-Json -Compress
  `, { MORROW_FIXTURE_PARENT: String(parent) }));
  assert.equal(fs.realpathSync.native(child.ExecutablePath), fs.realpathSync.native(writer));
  assert.match(child.CommandLine, /^(?:"[^"]+"|[^\s"]+)$/, "expected the installed writer with zero arguments");
  return child.ProcessId;
}

function checkWindowsPins(directory) {
  for (const name of ["fixture.sqlite", "fixture.sqlite-journal", markerName]) {
    const file = path.join(directory, name);
    const moved = file + ".moved";
    try { fs.renameSync(file, moved); } catch (error) {
      assert.match(error.code, /^(EACCES|EPERM|EBUSY)$/);
      continue;
    }
    fs.renameSync(moved, file);
    assert.fail(`The running writer did not pin ${name}`);
  }
}

async function killAtBatch(launch, marker, beforeKill) {
  const { command, args, cwd, native, windows } = launch;
  const env = native || marker === "precommit"
    ? { ...process.env, MORROW_STARTUP_FIXTURE_PRECOMMIT: "1" } : process.env;
  const child = spawn(command, args, { cwd, env, detached: !windows, stdio: ["pipe", "pipe", "pipe"] });
  let reaped = false;
  const closed = once(child, "close").catch(error => [error, null]).finally(() => { reaped = true; });
  let stderr = "";
  child.stderr.setEncoding("utf8").on("data", chunk => { stderr += chunk; });
  let inputError;
  child.stdin.on("error", error => { inputError = error; });
  const stop = () => {
    if (!reaped && child.pid) {
      if (windows) {
        const taskkill = path.join(process.env.SystemRoot, "System32", "taskkill.exe");
        const stopped = spawnSync(taskkill, ["/pid", String(child.pid), "/t", "/f"], { timeout: 5000 });
        if (stopped.status !== 0) child.kill();
      } else {
        try { process.kill(-child.pid, "SIGKILL"); } catch (error) { if (error.code !== "ESRCH") throw error; }
      }
    }
  };
  const timer = setTimeout(stop, timeout);
  try {
    let started = false;
    let announced;
    let size;
    let writer;
    for await (const line of readline.createInterface({ input: child.stdout })) {
      if (!started) {
        assert.equal(line, `pending ${count}`);
        started = true;
        continue;
      }
      assert.equal(size, undefined, "unexpected output after the crash marker");
      if (native && marker === "batch" && announced === undefined) {
        announced = batchSize(line, "precommit");
        child.stdin.write("continue\n");
        continue;
      }
      size = batchSize(line, marker);
      if (announced !== undefined) assert.equal(size, announced);
      rejected(launch, /startup-upgrade fixture already has a writer/);
      beforeKill?.(size);
      // The launcher has exactly one child while this record is awaiting acknowledgement.
      writer = windows ? windowsWriter(child.pid, launch.writer) : native ? Number(execFileSync("/usr/bin/pgrep", ["-P", String(child.pid)],
        { encoding: "utf8", timeout }).trim()) : child.pid;
      assert.ok(Number.isSafeInteger(writer) && writer > 0);
      if (launch.writer && !windows) {
        const image = execFileSync("/bin/ps", ["-ww", "-p", String(writer), "-o", "command="],
          { encoding: "utf8", timeout }).trim();
        assert.equal(image, launch.writer, "expected the installed writer with zero arguments");
      }
      assert.equal(process.kill(writer, "SIGKILL"), true);
    }
    assert.notEqual(size, undefined, `Rust stopped before the first ${marker} marker: ${stderr}`);
    assert.deepEqual(await closed, native ? [1, null] : [null, "SIGKILL"], stderr);
    assert.ifError(inputError);
    assert.throws(() => process.kill(writer, 0), { code: "ESRCH" });
    if (windows) {
      assert.match(stderr, /Startup-upgrade fixture writer did not complete \(exit code: 1\)/);
      assert.doesNotMatch(stderr, /WebView2/);
    } else if (native) {
      assert.match(stderr, /Startup-upgrade fixture writer did not complete \(signal: 9/);
      assert.doesNotMatch(stderr, /WKWebView/);
    }
    return size;
  } finally {
    clearTimeout(timer);
    stop();
    await closed;
  }
}

function checkTriggers(file) {
  sql(file, raw => {
    raw.exec("BEGIN");
    try {
      const insert = raw.prepare(`INSERT INTO messages(id, account_id, folder_path, uid, uid_validity, thread_id,
        date_iso, list_sort_ts, html_body, text_body) VALUES ('trigger', ?, 'INBOX', 301, 1, 'trigger', '2026-11-01', 301, ?, ?)`);
      const stored = () => raw.prepare("SELECT has_body FROM messages WHERE id = 'trigger'").get().has_body;
      const updateHtml = raw.prepare("UPDATE messages SET html_body = ? WHERE id = 'trigger'");
      const updateText = raw.prepare("UPDATE messages SET text_body = ? WHERE id = 'trigger'");
      const trimSet = "\t\n\v\f\r \u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000\ufeff";
      for (const body of [...whitespace, trimSet, "\u0085", "\u180e"]) {
        insert.run(accountId, null, body);
        assert.equal(stored(), hasBody(null, body));
        updateHtml.run(trimSet);
        updateText.run(null);
        assert.equal(stored(), 0);
        updateHtml.run(body);
        assert.equal(stored(), hasBody(body, null));
        updateHtml.run(null);
        assert.equal(stored(), 0);
        raw.exec("DELETE FROM messages WHERE id = 'trigger'");
      }
    } finally { raw.exec("ROLLBACK"); }
  }, false);
}

async function main() {
  const [mode, ...extra] = process.argv.slice(2);
  const windows = mode === "--windows-installed";
  assert.ok(windows ? extra.length === 1 : extra.length === 0 && [undefined, "--macos-native", "--macos-installed"].includes(mode),
    "usage: node scripts/check-startup-upgrade-rust.js [--macos-native | --macos-installed | --windows-installed INSTALLED_EXE]");
  const installed = windows || mode === "--macos-installed";
  const native = mode !== undefined;
  if (windows) assert.equal(`${process.platform}/${process.arch}`, "win32/x64");
  else {
    assert.notEqual(process.platform, "win32", "the fixture requires Unix file identity checks");
    if (native) assert.equal(`${process.platform}/${process.arch}`, "darwin/arm64");
  }
  if (native && !installed) {
    execFileSync(process.execPath, ["scripts/check-boot-path/feature-catalog.js"], { cwd: repo, stdio: "inherit" });
    execFileSync("cargo", ["build", "--locked", "--manifest-path", path.join(desktopCrate, "Cargo.toml"),
      "--target-dir", desktopTarget, "--bins"], { cwd: repo, stdio: "inherit" });
  }
  if (!installed) {
    assert.equal(fs.realpathSync(crate), crate);
    fs.mkdirSync(target, { recursive: true, mode: 0o700 });
    assert.equal(fs.realpathSync(target), target);
    execFileSync("cargo", ["build", "--locked", "--manifest-path", path.join(crate, "Cargo.toml"), "--target-dir", target],
      { cwd: repo, stdio: "inherit" });
  }
  const parent = windows ? windowsTempParent() : installed ? fs.realpathSync(execFileSync("/usr/bin/getconf", ["DARWIN_USER_TEMP_DIR"],
    { env: {}, encoding: "utf8", timeout }).trim()) : target;
  const directory = fs.mkdtempSync(path.join(parent, installed ? packagedPrefix : "startup-upgrade-"));
  try {
    process.env.SQLITE_TMPDIR = directory;
    process.env.TMPDIR = directory;
    delete process.env.MORROW_STARTUP_FIXTURE_PRECOMMIT;
    const app = windows ? windowsApp(extra[0], directory) : installed ? installDevBundle(directory)
      : { command: desktop, args: [repo], cwd: repo, native: true };
    const launchFor = directory => native
      ? { ...app, args: [...app.args, "--startup-upgrade-fixture", directory, "--smoke"] }
      : { command: binary, args: [], cwd: directory };
    const launch = launchFor(directory);
    const legacy = loadLegacy(directory, installed, windows);
    const backup = path.join(directory, "legacy-backup.sqlite");
    await seedLegacy(legacy, backup);
    const backupHash = digest(backup);
    const backupIdentity = fs.lstatSync(backup, { bigint: true });
    const verifyBackup = () => {
      if (windows) {
        const info = fs.lstatSync(backup, { bigint: true });
        assert.ok(info.isFile());
        assert.equal(info.mode & 0o222n, 0n);
        assert.deepEqual([info.dev, info.ino, info.nlink], [backupIdentity.dev, backupIdentity.ino, 1n]);
      } else assert.equal(fs.lstatSync(backup).mode & 0o7777, 0o400);
      assert.equal(digest(backup), backupHash);
    };
    const legacySearch = sql(backup, raw => {
      checkContents(raw);
      assert.equal(bodyColumn(raw), undefined);
      return searchState(raw);
    });

    let jsSchema;
    if (!windows) {
      const js = path.join(directory, "current-js.sqlite");
      copy(backup, js);
      jsSchema = await currentJsReference(js);
      console.log("startup-upgrade-js-ok: current reader, 300 bodies and flags, startup phases and search repair on a legacy copy");
    }

    const fixture = path.join(directory, "fixture.sqlite");
    const marker = path.join(directory, markerName);
    const journal = fixture + "-journal";
    const checkClearedJournal = state => {
      if (windows) assert.equal(fs.statSync(journal).size, 0, `SQLite should truncate the ${state} rollback journal`);
      else assert.equal(fs.existsSync(journal), false, `SQLite should clear the ${state} rollback journal`);
    };
    const inspect = committed => sql(fixture, raw => {
      checkContents(raw);
      const schema = bodySchema(raw);
      if (windows) {
        assert.deepEqual(schema[0], { name: "has_body", type: "INTEGER", notnull: 0, dflt_value: null, pk: 0 });
        assert.deepEqual(schema.slice(1).map(({ name, type }) => [name, type]), [
          ["message_body_metadata_insert", "trigger"], ["message_body_metadata_update", "trigger"],
          ["messages_body_metadata_pending", "index"],
        ]);
        const index = raw.pragma("index_list(messages)").find(({ name }) => name === "messages_body_metadata_pending");
        assert.equal(index.partial, 1);
        assert.deepEqual(raw.pragma("index_info(messages_body_metadata_pending)").map(row => row.name), ["id"]);
      } else assert.deepEqual(schema, jsSchema);
      assert.deepEqual(raw.prepare("SELECT id, has_body FROM messages ORDER BY id").all(),
        expected.map((row, index) => index < committed ? row : { ...row, has_body: null }));
      assert.deepEqual(searchState(raw), legacySearch, "the Rust slice leaves the three search tables alone");
    });
    const resetFixture = () => {
      fs.unlinkSync(marker);
      fs.unlinkSync(fixture);
      if (windows) for (const suffix of ["journal", "wal", "shm"]) fs.unlinkSync(`${fixture}-${suffix}`);
      copy(backup, fixture);
      markCopy(fixture, launch);
    };

    copy(backup, fixture);
    checkGuards(launch, directory, fixture);
    if (native) {
      checkBackupGuard(launch, backup, fixture);
      rejected(launchFor(target), invalidDirectory);
      rejected({ ...launch, args: [...launch.args.slice(0, -1), "--dev-profile", directory] }, /usage:/);
      rejected({ ...launch, args: [...launch.args, fixture] }, /usage:/);
      if (windows) checkWindowsPaths(launchFor, launch, directory);
      else if (installed) checkInstalledPaths(launchFor, launch, directory, backup);
      checkOrdinarySmoke(app, launch, installed ? directory : repo);
      assert.equal(digest(fixture), backupHash);
    } else {
      rejected({ ...launch, args: [fixture] }, /accepts no arguments/);
      rejected(launchFor(crate), invalidDirectory);
    }
    verifyBackup();
    if (!windows) fs.writeFileSync(journal, "", { flag: "wx" });
    const completeBatches = runFixture(launch, count);
    checkClearedJournal("empty");
    inspect(count);
    if (windows) {
      // The independent JS connection uses DELETE mode, so exercise writes on its own copy.
      const triggers = path.join(directory, "triggers.sqlite");
      copy(fixture, triggers);
      checkTriggers(triggers);
    } else checkTriggers(fixture);
    const completeHash = digest(fixture);
    assert.equal(runFixture(launch, 0), 0);
    assert.equal(digest(fixture), completeHash, "warm Rust startup must be byte-identical");

    resetFixture();
    const spilled = await killAtBatch(launch, "precommit", windows ? () => checkWindowsPins(directory) : undefined);
    const header = Buffer.alloc(28);
    const journalFd = fs.openSync(journal, "r");
    try { assert.equal(fs.readSync(journalFd, header), header.length); } finally { fs.closeSync(journalFd); }
    assert.deepEqual(header.subarray(0, 8), journalMagic);
    const syncedPages = header.readUInt32BE(8);
    assert.ok(syncedPages > 0 && syncedPages < 0xffffffff, "expected a positive synced rollback journal page count");
    const recoveredBatches = runFixture(launch, count);
    checkClearedJournal("hot");
    inspect(count);

    resetFixture();
    fs.writeFileSync(journal, journalMagic, { flag: windows ? "r+" : "wx" });
    const interrupted = await killAtBatch(launch, "batch", committed => {
      checkClearedJournal("partial");
      inspect(committed);
    });
    sql(fixture, raw => {
      if (windows) assert.equal(raw.pragma("journal_mode = TRUNCATE", { simple: true }), "truncate");
      raw.exec(`CREATE TRIGGER fixture_pending_only BEFORE UPDATE OF has_body ON messages
        WHEN OLD.has_body IS NOT NULL BEGIN SELECT RAISE(ABORT, 'completed row was written again'); END`);
    }, false);
    const resumeBatches = runFixture(launch, count - interrupted);
    inspect(count);

    verifyBackup();
    const restore = path.join(directory, "restore.sqlite");
    copy(backup, restore);
    fs.unlinkSync(marker);
    fs.renameSync(restore, fixture);
    rejected(launch, /fixture marker/);
    assert.equal(digest(fixture), backupHash);
    sql(fixture, raw => {
      checkContents(raw);
      assert.equal(bodyColumn(raw), undefined);
    });
    try {
      await legacy.open(fixture);
      assert.equal(legacy.isReady(), true);
      checkReaderBodies(legacy);
      assert.deepEqual(expected.map(({ id }) => {
        const [header] = legacy.messagesByThread(accountId, id, { headersOnly: true });
        return { id: header.id, has_body: header.has_body };
      }), expected);
    } finally { await legacy.close(); }
    verifyBackup();
    const termination = windows ? "forced termination" : "SIGKILL";
    console.log(`startup-upgrade-${mode?.slice(2) ?? "rust"}-ok: ` +
      `complete=${count} (${completeBatches} batches), warm=0, ` +
      `${termination} before COMMIT of ${spilled} (${syncedPages} synced pages), recovered=${count} (${recoveredBatches} batches), ${termination} after ${interrupted}, ` +
      `resumed=${count - interrupted} (${resumeBatches} batches), ${count} legacy-restored bodies, backup SHA-256 ${backupHash}`);
  } finally { fs.rmSync(directory, { recursive: true, force: true }); }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
