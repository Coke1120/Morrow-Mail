"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const electronSmoke = require("./run-electron-mail-smoke.cjs");
const prefix = "morrow-dev-profile-search-";
const root = path.resolve(__dirname, "..");

if (!process.versions.electron) {
  assert.equal(process.platform + "/" + process.arch, "darwin/arm64");
  electronSmoke(__filename, prefix);
  return;
}

const profile = electronSmoke.fixturePath(prefix);
const { app, session } = require("electron");
const { account } = require("./mail-performance-fixture");
Object.assign(process.env, { MORROW_MAIL_DIR: profile, MORROW_USER_DATA: profile,
  MORROW_AI_CONFIG_DIR: profile, MORROW_MAIL_SECRETS: "memory" });
delete process.env.MORROW_CACHED_MAIL_PAGE_RUST;
app.setPath("userData", profile);
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");

const remote = require("../host/mail/remote");
global.fetch = remote.withClient = async () => assert.fail("Unexpected provider request");
const db = require("../host/mail/db");
const engine = require("../host/mail/engine");
const accountId = "selected";
const archive = { accountId, folderId: "Archive" };

function rows(emails) {
  return emails.map(({ id, accountId, folderId, subject, from, date, unread, hasBody }) =>
    ({ id, accountId, folderId, subject, from, date, unread, hasBody }));
}

function page({ emails, total, geometry, hasMoreInCache }) {
  const { total: geometryTotal, aboveTop, pageSize } = geometry;
  return { emails: rows(emails), total, geometry: { total: geometryTotal, aboveTop, pageSize }, hasMoreInCache };
}

function fingerprint() {
  return fs.readdirSync(profile).filter(name => name.startsWith("mail.sqlite")).sort().map(name =>
    [name, createHash("sha256").update(fs.readFileSync(path.join(profile, name))).digest("hex")]);
}

async function baseline() {
  await engine.init();
  try {
    for (const id of [accountId, "other", "excluded"]) {
      db.insertAccount({ ...account, id, email: id + (id === "excluded" ? "@example.test" : "@example.invalid") });
      db.replaceFolders(id, [
        { path: "INBOX", name: "Inbox", wellKnown: "inbox" },
        { path: "Archive", name: "Archive", wellKnown: "archive" },
        { path: "Sent", name: "Sent", wellKnown: "sent" },
      ]);
    }
    for (const [index, [id, owner, folderPath, subject, textBody]] of [
      ["subject", accountId, "Archive", "東京 Update Café ʕς ΑΣ\u{1171E}Α", "Plain"],
      ["body", accountId, "Archive", "Other", "東京 updates"],
      ["sent", accountId, "Sent", "東京 updates", "Sent body"],
      ["inbox", accountId, "INBOX", "東京 alone", "Inbox body"],
      ["other", "other", "Archive", "東京 update", "Other account"],
      ["excluded", "excluded", "Archive", "東京 update", "Nonfixture account"],
    ].entries()) {
      const listSortTs = Date.UTC(2026, 0, index + 1);
      const sender = {
        subject: { from: "Jóseﬁne <old@example.invalid>", fromAddress: "sender@example.invalid", fromDisplayName: "Fixturé Sender" },
        body: { from: "Original <old@example.invalid>", fromDisplayName: "Ignored Name" },
        sent: { from: "SENDER@example.invalid", fromDisplayName: "Sent Sender" },
      }[id] ?? { from: "sender@example.invalid" };
      db.insertMessage({ id, accountId: owner, folderPath, subject, textBody, listSortTs,
        ...sender, date: new Date(listSortTs).toISOString(),
        uid: index + 1, unread: index % 2 === 0, bodyComplete: true });
    }

    // Mimic an older row that only stored the original bare address.
    db.updateMessage("sent", { from_address: null });

    const cases = [];
    for (const [params, ids, from] of [
      [{ ...archive, cacheOnly: true, limit: 1, offset: 1 }, ["subject"], "Fixturé Sender <sender@example.invalid>"],
      [{ accountId, folderId: "Sent", cacheOnly: true }, ["sent"], "Sent Sender <sender@example.invalid>"],
    ]) {
      const { success, data } = await engine.answer("mail:listFromCache", [params]);
      assert.equal(success, true);
      const expected = page(data);
      assert.deepEqual(expected.emails.map(row => row.id), ids);
      assert.equal(expected.emails[0].from, from);
      cases.push({ channel: "mail:listFromCache", params, expected, project: "page" });
    }
    for (const [params, ids] of [
      [{ ...archive, query: "東京 UPD" }, ["subject", "body"]],
      [{ accountId, query: "東京 upd" }, ["sent", "subject", "body"]],
      [{ accountId, folderId: "Sent", query: "東京" }, ["sent"]],
      [{ ...archive, query: "update 東京 update", sortBy: "date", sortDirection: "asc", limit: 1 }, ["subject"]],
      [{ ...archive, query: " \t🌱 " }, []],
      [{ ...archive, query: "東京 missing" }, []],
      [{ ...archive, query: "CAFE" }, ["subject"]],
      [{ ...archive, query: "ＣＡＦÉ" }, ["subject"]],
      [{ ...archive, query: "Cafe\u0301" }, ["subject"]],
      [{ ...archive, query: "Ca\u0903fé\uA7CB🅰" }, ["subject"]],
      [{ ...archive, query: "JOSEﬁNE" }, ["subject"]],
      [{ ...archive, query: "ʕΣ ΑΣ\u{1171E}Α" }, ["subject"]],
    ]) {
      const { success, data } = await engine.answer("mail:searchLocal", [params]);
      assert.equal(success, true);
      const expected = rows(data);
      assert.deepEqual(expected.map(row => row.id), ids);
      if (ids.includes("subject")) assert.equal(expected.find(row => row.id === "subject").from, "Fixturé Sender <sender@example.invalid>");
      if (ids.includes("body")) assert.equal(expected.find(row => row.id === "body").from, "Original <old@example.invalid>");
      cases.push({ channel: "mail:searchLocal", params, expected, project: "rows" });
    }
    const globalQuery = { query: "東京 upd" };
    const global = await engine.answer("mail:searchLocal", [globalQuery]);
    assert.equal(global.success, true);
    const expected = rows(global.data.filter(row => row.accountId !== "excluded"));
    assert.deepEqual(expected.map(row => row.id), ["other", "sent", "subject", "body"]);
    cases.push({ channel: "mail:search", params: globalQuery, expected, project: "rows" });
    await db.checkpoint();
    return cases;
  } finally {
    await db.close();
  }
}

async function run() {
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*"] },
    (_details, done) => done({ cancel: true }));
  const cases = await baseline();
  const before = fingerprint();
  assert.ok(before.some(([name]) => name === "mail.sqlite"));
  const staged = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-search-renderer-"));
  try {
    for (const file of ["rust/desktop-fixture/events.js", "rust/desktop-macos/src/preload.js"]) {
      fs.mkdirSync(path.join(staged, path.dirname(file)), { recursive: true });
      fs.copyFileSync(path.join(root, file), path.join(staged, file));
    }
    fs.mkdirSync(path.join(staged, "renderer"));
    fs.writeFileSync(path.join(staged, "renderer/index.html"),
      '<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src \'none\'">');
    fs.writeFileSync(path.join(staged, "rust/desktop-fixture/smoke.js"), `
      const rows = ${rows.toString()};
      const page = ${page.toString()};
      const cases = ${JSON.stringify(cases)};
      for (const { channel, params, expected, project } of cases) {
        const { success, data } = await morrow.invoke(channel, params);
        const actual = project === "page" ? page(data) : rows(data);
        if (!success || JSON.stringify(actual) !== JSON.stringify(expected)) {
          throw Error(channel + " " + JSON.stringify(params) + ": " + JSON.stringify({ actual, expected }));
        }
      }
      const rejected = (channel, params) => morrow.invoke(channel, params).then(() => false, () => true);
      const accounts = (await morrow.invoke("mail:listAccounts")).data;
      if (accounts.some(a => a.id === "excluded") ||
          JSON.stringify(accounts.find(a => a.id === "selected").folders.primary.map(f => f.id)) !==
            JSON.stringify(["INBOX", "Archive", "Sent"])) throw Error("Invalid synthetic folder catalog");
      if (!await rejected("mail:listFromCache", { accountId: "selected", folderId: "archive" }) ||
          !await rejected("mail:search", { accountId: "excluded", query: "東京" }) ||
          !await rejected("mail:search", { folderId: "Archive", query: "東京" }) ||
          !await rejected("mail:markRead", { accountId: "selected", emailId: "subject", read: true }) ||
          !await rejected("mail:delete", { accountId: "selected", emailId: "subject" })) {
        throw Error("Invalid scope or write was admitted");
      }
      return cases.length + " Electron/Rust comparisons and scope/write rejection passed";
    `);
    const result = spawnSync("cargo", ["test", "--locked", "--manifest-path", "rust/desktop-macos/Cargo.toml",
      "--bin", "morrow-desktop-macos", "templates::native_mail_search_smoke", "--", "--ignored", "--nocapture"], {
      cwd: root,
      env: { ...process.env, MORROW_NATIVE_SEARCH_PROFILE: profile, MORROW_NATIVE_SEARCH_ROOT: staged,
        CARGO_NET_OFFLINE: "true" },
      encoding: "utf8", timeout: 65000,
    });
    process.stdout.write(result.stdout ?? "");
    process.stderr.write(result.stderr ?? "");
    assert.deepEqual(fingerprint(), before, "Source SHA-256 or sidecars changed");
    if (result.error) throw result.error;
    assert.equal(result.status, 0);
    assert.match(result.stderr, /WKWebView \d+ Electron\/Rust comparisons/);
    console.log("Checkpoint SHA-256 and sidecars unchanged.");
  } finally {
    fs.rmSync(staged, { recursive: true, force: true });
  }
}

app.whenReady().then(run).then(() => app.exit(), error => {
  console.error(error);
  app.exit(1);
});
