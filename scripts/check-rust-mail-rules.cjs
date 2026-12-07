// Synthetic fixtures against the production JS planners, SQLite queue and bot draft store.
const assert = require("node:assert/strict");
const { spawn, spawnSync } = require("node:child_process");
const fs = require("node:fs");
const http = require("node:http");
const net = require("node:net");
const os = require("node:os");
const path = require("node:path");

const root = path.resolve(__dirname, "..");
const now = Date.UTC(2036, 1, 27);
const accountId = "fixture-mailbox";
const cases = [];

function run(command, args, input) {
  const result = spawnSync(command, args, { encoding: "utf8", input, timeout: 90_000, maxBuffer: 8 * 1024 * 1024 });
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stderr || result.stdout);
  return result.stdout;
}

function rustBinary() {
  const report = run("cargo", [
    "build", "--locked", "--manifest-path", path.join(root, "rust/mail-rules/Cargo.toml"),
    "--example", "parity", "--message-format=json-render-diagnostics",
  ]);
  const artifact = report.trim().split("\n").map(line => JSON.parse(line))
    .find(row => row.reason === "compiler-artifact" && row.target.name === "parity" && row.executable);
  assert.ok(artifact, "Cargo did not report the parity executable");
  return artifact.executable;
}

function fromSource(file, name) {
  const source = fs.readFileSync(path.join(root, file), "utf8");
  const start = source.indexOf(`\nfunction ${name}(`);
  const end = source.indexOf("\n}", start);
  assert.ok(start >= 0 && end > start, `Cannot find production ${name}`);
  return source.slice(start, end + 2);
}

const engineSource = name => fromSource("host/mail/engine.js", name);
const { ok, fail, scheduledSnapshot } = new Function(
  `${["ok", "fail", "scheduledSnapshot"].map(engineSource).join("\n")}\nreturn { ok, fail, scheduledSnapshot };`
)();

function compare(label, request, expected) {
  cases.push({ label, request, expected: JSON.parse(JSON.stringify(expected)) });
}

function checkImap() {
  const rulesJs = require("../host/mail/inbox-rules");
  const rules = [
    { id: "watermark", enabled: true, position: "-5", sinceUid: "0x0a", match: { from: "ΟΣ" }, actions: { star: true, stopProcessing: false } },
    { id: "alias", enabled: 1, position: [2], sinceUid: "0b11", match: { to: "adam@example.invalid I\u0307PEK", hasAttachment: true },
      actions: { markRead: true, moveToId: "客戶", stopProcessing: false } },
    { id: "stable-tie", enabled: true, position: "2", match: { subject: "𐐨", text: "short full" },
      actions: { star: true, trash: true, archive: true, moveToId: "ignored" } },
    { id: "disabled", enabled: "1", position: -100 },
    { id: "last", enabled: true, position: "Infinity", match: { hasAttachment: false }, actions: { archive: true } },
    { id: null, enabled: 1, position: "Infinity", match: { subject: "[malformed" }, actions: { moveToId: "Box" } },
    { enabled: true, position: "Infinity", match: { from: "[object Object]" }, actions: { archive: "truthy", moveToId: "ignored" } },
  ];
  const messages = [
    null, { uid: 0 }, { uid: "-2" },
    { uid: "0o13", from: "", from_addr: "ΟΣ", to_json: '["adam@example.invalid"]', cc: null,
      cc_json: '["İpek"]', subject: "𐐀", snippet: "short", text_body: "full", has_attachments: 1 },
    { uid: " 10 ", from: "ΟΣ", to: ["adam@example.invalid", "İpek"], cc_json: '["ignore"]', hasAttachments: true },
    { uid: 10.5, from: "ΟΣΑ", to: [], to_json: '["adam@example.invalid"]', cc: "İpek", has_attachments: true },
    { uid: 15, subject: "[malformed", hasAttachments: 1 },
    { uid: "0x10", from: { address: "unused@example.invalid" }, textBody: "Renée", hasAttachments: 1 },
  ];
  for (const [idx, pair] of [[rules, messages], [null, messages], [rules, {}]].entries()) {
    compare(`IMAP plan ${idx}`, { op: "imap", rules: pair[0], messages: pair[1] }, ok(rulesJs.planImap(...pair)));
  }
  for (const [ri, rule] of rules.entries()) {
    for (const [mi, message] of messages.entries()) {
      compare(`matches ${ri}/${mi}`, { op: "matches", rule, message }, ok(rulesJs.matches(rule, message)));
    }
  }
}

function checkVacation() {
  const vacation = require("../host/mail/vacation-api");
  const sieve = require("../host/mail/sieve-vacation");
  const sidecar = name => fromSource("host/mail/sidecar.js", name);
  const sieveChange = new Function("vacationApi", "sieve",
    `${sidecar("plainField")}\n${sidecar("sieveChange")}\nreturn sieveChange;`)({
    scheduleOf: (body, both) => vacation.scheduleOf(body, both, now),
  }, sieve);
  const base = { confirmed: true, action: "save", mode: "always", audience: "all", restrictToDomain: false,
    subject: 'Away "now" \\', message: "訊息\r\n.'<&>\"", externalMessage: "Back soon\r." };
  const schedule = { mode: "scheduled", start: "2036-02-28T22:23:59.1Z", end: "2036-02-29T00:00:00.001Z" };
  const fixtures = [
    {}, { action: "disable", message: null, audience: "bad" }, { mode: "disabled", message: "" }, { confirmed: 1 },
    { mode: "other" }, { audience: "contacts", restrictToDomain: true }, { audience: "none", externalMessage: "" },
    { restrictToDomain: 0 }, { message: "\uFEFF  " }, { subject: "line\rbreak" },
    { subject: "🦀".repeat(200) }, { subject: "🦀".repeat(201) }, { message: "oops\u0000" }, { externalMessage: [] },
    schedule, { ...schedule, end: "" }, { ...schedule, start: "" }, { mode: "scheduled" },
    { ...schedule, end: "2036-02-29T00:00:00Z" }, { ...schedule, end: "2099-12-31T23:59:59Z" },
    { ...schedule, end: "2036-02-30T00:00:00Z" }, { ...schedule, end: "2036-02-29T24:00:00Z" },
    { ...schedule, end: "2036-02-29T01:00:00+01:00" }, { ...schedule, end: "2036-02-28T22:23:59.100Z" },
    { ...schedule, start: "", end: new Date(now).toISOString() },
  ];
  const wrapped = action => {
    try { return ok(action()); }
    catch (error) { return fail(error.code || "invalid", error.message); }
  };
  for (const provider of ["google", "microsoft"]) {
    fixtures.forEach((change, index) => {
      const body = { ...base, ...change };
      compare(`vacation ${provider} ${index}`, { op: "vacation", provider, body, now }, wrapped(() => vacation.buildPayload(provider, body, now)));
    });
  }
  for (const [index, change] of [...fixtures, { message: 'Quote "and" \\' }].entries()) {
    const body = { ...base, ...change };
    for (const extensions of [[], ["vacation", "date", "relational"]]) {
      compare(`Sieve ${index}/${extensions.length}`, { op: "sieve", body, extensions, now }, wrapped(() => sieveChange(body, extensions)));
    }
  }
  compare("unknown provider", { op: "vacation", provider: "unexpected", body: base, now },
    fail("invalid", "Choose a supported automatic reply provider."));
  compare("bad request", { op: "missing" }, fail("invalid", "That mail-rules request is not valid."));
}

async function checkQueue(profile) {
  const db = require("../host/mail/db");
  const scheduledDelivering = new Set();
  const cancel = new Function("ok", "fail", "scheduledSnapshot", "db", "scheduledDelivering", "clearOutboxWake",
    `${engineSource("cancelScheduled")}\nreturn cancelScheduled;`)(ok, fail, scheduledSnapshot, db, scheduledDelivering, () => {});
  const receiptFromSmtp = require("../host/mail/delivery-receipt").fromSmtp;
  const commands = [];
  const expected = [];
  const step = (command, outcome) => { commands.push(command); expected.push(outcome); };
  const active = row => row && { ...scheduledSnapshot(row), status: row.status };
  const dbFile = path.join(profile, "mail.sqlite");
  try {
    await db.open(dbFile);
    db.insertAccount({ id: accountId, email: "fixture@example.invalid", username: "fixture", profile: "custom",
      imapHost: "imap.example.invalid", imapPort: 993, imapTls: true, smtpHost: "smtp.example.invalid", smtpPort: 587,
      smtpTls: true, createdAt: 1 });
    const insert = (id, sendAt, createdAt, extra = {}) => {
      const row = { id, accountId, sendAt, createdAt, payloadJson: JSON.stringify({ to: "fixture@example.invalid", body: "Keep 🦀", fromDisplayName: "" }), ...extra };
      step({ op: "insert", row }, ok(scheduledSnapshot(db.insertScheduled(row))));
    };
    const due = now => step({ op: "due", now }, ok(db.dueScheduled(now).map(scheduledSnapshot)));
    const get = id => step({ op: "get", id }, ok(active(db.scheduledById(id))));
    const claim = (id, messageId, attempt) => {
      assert.ok(db.dueScheduled(10).some(row => row.id === id));
      const row = db.claimScheduled(id, messageId);
      step({ op: "claim", id, now: 10, messageId }, ok({ snapshot: active(row), attempt }));
    };
    const accept = (id, attempt, receipt) => step({ op: "accept", id, attempt, messageId: receipt.messageId, receipt },
      ok(db.acceptScheduled(id, receipt.messageId, receipt)));
    const failure = (id, attempt, uncertain, message, receipt) => {
      db.failScheduled(id, message, uncertain, receipt);
      step({ op: "fail", id, attempt, failure: uncertain ? "uncertain" : "knownUnsent", message, receipt }, ok(null));
      get(id);
    };
    const reschedule = (id, sendAt) => {
      db.setScheduledSendAt(id, sendAt);
      step({ op: "setSendAt", id, sendAt }, ok(db.scheduledById(id).send_at === sendAt));
    };
    const cancelRow = id => step({ op: "cancel", id }, cancel({ id }));
    insert("refused", 8, 2);
    insert("partial", 8, 1);
    insert("future", 11, 4);
    insert("interrupted", 9, 3);
    insert("uncertain", 10, 3);
    insert("legacy", 5, 3, { status: "unknown" });
    due(10);
    claim("refused", "<stable@example.invalid>", 1);
    scheduledDelivering.add("refused");
    cancelRow("refused");
    scheduledDelivering.delete("refused");
    failure("refused", 1, false, "SMTP refused");
    due(10);
    reschedule("refused", 10);
    claim("refused", "<replacement@example.invalid>", 2);
    const full = receiptFromSmtp({ accepted: ["fixture@example.invalid"] }, "<stable@example.invalid>");
    accept("refused", 2, full);
    accept("refused", 2, full);
    get("refused");
    claim("partial", "<partial@example.invalid>", 3);
    const partial = receiptFromSmtp({ accepted: ["good@example.invalid"], rejected: ["denied@example.invalid"],
      rejectedErrors: [{ recipient: "denied@example.invalid", responseCode: 550 }] }, "<partial@example.invalid>");
    accept("partial", 3, partial);
    reschedule("partial", 0);
    claim("interrupted", "<uncertain@example.invalid>", 4);
    claim("uncertain", "<timeout@example.invalid>", 5);
    failure("uncertain", 5, true, "synthetic timeout");
    await db.close();
    await db.open(dbFile);
    db.recoverScheduled();
    step({ op: "recover" }, ok(null));
    due(10);
    for (const id of ["refused", "partial", "interrupted", "uncertain", "legacy", "future", "missing"]) cancelRow(id);
    due(999);
  } finally {
    await db.close();
  }
  compare("SQLite scheduled lifecycle", { op: "queue", commands }, ok(expected));
}

function checkDrafts() {
  const drafts = require("../host/bot/drafts");
  const base = { idempotencyKey: "draft.key-:1", to: [" \uFEFFα@example.invalid "], cc: ["Cc@example.invalid"], bcc: null,
    subject: '你好 🦀 \u2028 "', bodyText: "Raw\r\n\\<text>\u0000", inReplyToMessageId: "mail:1" };
  const check = (label, submission) => {
    const normalized = drafts.normalizeSubmission(submission);
    const expected = normalized ? ok({ submission: normalized, contentHash: drafts.contentHash({ ...normalized, accountId }) })
      : fail("INVALID_REQUEST", "That draft submission is not valid.");
    compare(label, { op: "draft", accountId, submission }, expected);
  };
  [base, { ...base, cc: false, inReplyToMessageId: null }, { ...base, to: [] }, { ...base, idempotencyKey: "short" },
    { ...base, to: ["bad address@example.invalid"] }, { ...base, idempotencyKey: "draft.key-:1\n" },
    { ...base, to: Array(50).fill("t@example.invalid") }, { ...base, subject: "🦀".repeat(128) },
    { ...base, subject: "🦀".repeat(129) }, { ...base, bodyText: "你".repeat(10_923) },
  ].forEach((item, index) => check(`bot normalization ${index}`, item));

  const commands = [];
  const expected = [];
  const write = (caller, id, submission) => {
    const input = { ...drafts.normalizeSubmission(submission), clientId: caller, accountId };
    const payloadJson = JSON.stringify({ to: input.to, cc: input.cc, bcc: input.bcc, subject: input.subject,
      body: input.bodyText, inReplyTo: input.inReplyToMessageId });
    const request = { caller, id, accountId, idempotencyKey: input.idempotencyKey, payloadJson, sendAt: 10, createdAt: 1 };
    commands.push({ op: "enqueue", request });
    try {
      const { proposal, replay } = drafts.submit(input);
      // New requests use the generated JS ID in Rust's caller-supplied slot.
      if (!replay) request.id = proposal.proposalId;
      expected.push(ok({ id: proposal.proposalId, replay }));
      return proposal.proposalId;
    } catch (error) {
      assert.equal(error.code, "INVALID_REQUEST");
      expected.push(fail(error.code, "That idempotency key already has different scheduled content."));
    }
  };
  const first = write("fixture-a", "candidate", base);
  write("fixture-a", "ignored-on-replay", { ...base, to: ["α@example.invalid"] });
  write("fixture-a", "ignored-on-conflict", { ...base, bodyText: "changed" });
  write("fixture-b", "candidate-b", base);
  drafts.dismiss(first);
  write("fixture-a", "ignored-after-dismissal", base);
  compare("bot draft store replay and scope", { op: "queue", commands }, ok(expected));
}

async function listenHttp(handler) {
  const server = http.createServer(handler);
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  return server;
}

async function listenTcp(onConn) {
  const server = net.createServer(onConn);
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  return server;
}

function handleSmtp(socket, dropAfterDot) {
  socket.on("error", () => {});
  socket.write("220 loopback.local ESMTP\r\n");
  let buf = "";
  let inData = false;
  socket.on("data", chunk => {
    buf += chunk.toString("utf8");
    while (buf.includes("\r\n")) {
      if (inData) {
        const end = buf.indexOf("\r\n.\r\n");
        if (end < 0) break;
        buf = buf.slice(end + 5);
        inData = false;
        if (dropAfterDot) socket.destroy();
        else socket.write("250 2.0.0 Ok: queued as Q-SEC07\r\n");
        continue;
      }
      const idx = buf.indexOf("\r\n");
      const line = buf.slice(0, idx);
      buf = buf.slice(idx + 2);
      if (line.startsWith("EHLO")) socket.write("250-loopback.local\r\n250 AUTH PLAIN\r\n");
      else if (line.startsWith("AUTH PLAIN")) socket.write("235 2.7.0 Auth ok\r\n");
      else if (line.startsWith("MAIL FROM") || line.startsWith("RCPT TO")) socket.write("250 2.1.0 Ok\r\n");
      else if (line === "DATA") {
        inData = true;
        socket.write("354 End data with <CR><LF>.<CR><LF>\r\n");
      } else if (line === "QUIT") socket.end("221 2.0.0 Bye\r\n");
    }
  });
}

function handleImap(socket, dropAfterLiteral) {
  socket.on("error", () => {});
  socket.write("* OK loopback IMAP4rev1 ready\r\n");
  let buf = Buffer.alloc(0);
  let needLiteral = 0;
  socket.on("data", chunk => {
    buf = Buffer.concat([buf, chunk]);
    while (buf.length > 0) {
      if (needLiteral > 0) {
        if (buf.length < needLiteral + 2) break;
        buf = buf.subarray(needLiteral + 2);
        needLiteral = 0;
        if (dropAfterLiteral) socket.destroy();
        else socket.write("A002 OK [APPENDUID 12 88] APPEND completed\r\n");
        continue;
      }
      const nl = buf.indexOf("\r\n");
      if (nl < 0) break;
      const line = buf.subarray(0, nl).toString("utf8");
      buf = buf.subarray(nl + 2);
      if (line.startsWith("A001 LOGIN ")) socket.write("A001 OK LOGIN completed\r\n");
      else if (line.startsWith("A002 ") && line.endsWith("}")) {
        needLiteral = Number(line.slice(line.lastIndexOf("{") + 1, -1));
        socket.write("+ Ready for literal data\r\n");
      } else if (line === "A003 LOGOUT") {
        socket.write("* BYE logging out\r\nA003 OK LOGOUT completed\r\n");
        socket.end();
      }
    }
  });
}

function handleManageSieve(socket, conflict) {
  socket.on("error", () => {});
  socket.write("\"IMPLEMENTATION\" \"MorrowLoopback\"\r\n\"STARTTLS\"\r\nOK\r\n");
  let buf = Buffer.alloc(0);
  let needLiteral = 0;
  let stored = "";
  let conflictMutated = false;
  socket.on("data", chunk => {
    buf = Buffer.concat([buf, chunk]);
    while (buf.length > 0) {
      if (needLiteral > 0) {
        if (buf.length < needLiteral + 2) break;
        stored = buf.subarray(0, needLiteral).toString("utf8");
        buf = buf.subarray(needLiteral + 2);
        needLiteral = 0;
        socket.write("OK\r\n");
        continue;
      }
      const nl = buf.indexOf("\r\n");
      if (nl < 0) break;
      const line = buf.subarray(0, nl).toString("utf8");
      buf = buf.subarray(nl + 2);
      if (line === "STARTTLS") {
        socket.write("OK \"Begin TLS\"\r\n\"SIEVE\" \"fileinto vacation\"\r\n\"SASL\" \"PLAIN\"\r\nOK\r\n");
      } else if (line.startsWith("AUTHENTICATE ")) {
        socket.write("OK\r\n");
      } else if (line === "LISTSCRIPTS") {
        if (conflict) socket.write("\"foreign-script\" ACTIVE\r\nOK\r\n");
        else socket.write("\"morrow-vacation\" ACTIVE\r\nOK\r\n");
      } else if (line.startsWith("PUTSCRIPT ")) {
        if (conflict) conflictMutated = true;
        needLiteral = Number(line.slice(line.lastIndexOf("{") + 1, line.lastIndexOf("+")));
      } else if (line.startsWith("SETACTIVE ")) {
        if (conflict) conflictMutated = true;
        socket.write("OK\r\n");
      } else if (line.startsWith("GETSCRIPT ")) {
        socket.write(`{${Buffer.byteLength(stored)}}\r\n${stored}\r\nOK\r\n`);
      } else if (line === "LOGOUT") {
        assert.equal(conflictMutated, false);
        socket.end("OK\r\n");
      }
    }
  });
}

async function checkSec07Loopback(binary) {
  const servers = await Promise.all([
    listenHttp((req, res) => { req.resume(); req.on("end", () => { res.setHeader("Content-Type", "application/json"); res.end(JSON.stringify({ id: "gmail-msg-1" })); }); }),
    listenHttp((req, _res) => { req.resume(); req.on("end", () => req.socket.destroy()); }),
    listenHttp((req, res) => { req.resume(); req.on("end", () => { res.statusCode = 202; res.end(); }); }),
    listenTcp(s => handleSmtp(s, false)),
    listenTcp(s => handleSmtp(s, true)),
    listenTcp(s => handleImap(s, false)),
    listenTcp(s => handleImap(s, true)),
    listenTcp(s => handleManageSieve(s, false)),
    listenTcp(s => handleManageSieve(s, true)),
  ]);
  try {
    const child = spawn(binary, ["--sec07-loopback"], { stdio: ["pipe", "pipe", "pipe"] });
    child.stdin.end(JSON.stringify({
      gmailOkPort: servers[0].address().port,
      gmailDropPort: servers[1].address().port,
      graph202Port: servers[2].address().port,
      smtpOkPort: servers[3].address().port,
      smtpDropPort: servers[4].address().port,
      imapOkPort: servers[5].address().port,
      imapDropPort: servers[6].address().port,
      sieveOkPort: servers[7].address().port,
      sieveConflictPort: servers[8].address().port,
    }));
    const stdout = await new Promise((resolve, reject) => {
      let out = "";
      let err = "";
      child.stdout.on("data", c => { out += c; });
      child.stderr.on("data", c => { err += c; });
      child.on("error", reject);
      child.on("close", code => (code === 0 ? resolve(out) : reject(new Error(err || `exit ${code}`))));
    });
    const r = JSON.parse(stdout);
    assert.equal(r.gmailOk.state, "confirmed");
    assert.equal(r.gmailOk.receiptId, "gmail-msg-1");
    assert.equal(r.gmailDrop.state, "unknown");
    assert.equal(r.gmailDrop.quarantineRequired, true);
    assert.equal(r.quarantineCode, "unknown_mutation_quarantined");
    assert.equal(r.graphOk.state, "confirmed");
    assert.equal(r.smtpOk.state, "confirmed");
    assert.match(r.smtpOk.receiptId, /queued as Q-SEC07/);
    assert.equal(r.smtpDrop.state, "unknown");
    assert.equal(r.imapOk.state, "confirmed");
    assert.equal(r.imapOk.receiptId, "APPENDUID 12 88");
    assert.equal(r.imapDrop.state, "unknown");
    assert.equal(r.sieveOk.state, "confirmed");
    assert.equal(r.sieveOk.receiptId, "morrow-vacation");
    assert.equal(r.sieveConflictCode, "sieve_active_conflict");
    assert.equal(r.sieveConflictStatus, 409);
  } finally {
    await Promise.all(servers.map(s => new Promise(resolve => s.close(resolve))));
  }
}

async function main() {
  const binary = rustBinary();
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-mail-rules-"));
  try {
    for (const key of ["MORROW_USER_DATA", "MORROW_MAIL_DIR", "MORROW_AI_CONFIG_DIR"]) process.env[key] = profile;
    process.env.MORROW_MAIL_SECRETS = "memory";
    delete process.env.MORROW_RUST_INBOX_RULE_MATCH;
    checkImap();
    checkVacation();
    await checkQueue(profile);
    checkDrafts();
    const result = JSON.parse(run(binary, [], JSON.stringify(cases.map(test => test.request))));
    assert.equal(result.success, true);
    assert.equal(result.data.length, cases.length);
    cases.forEach(({ label, expected }, index) => assert.deepEqual(result.data[index], expected, label));
    await checkSec07Loopback(binary);
    const rulesManifest = path.join(root, "rust/mail-rules/Cargo.toml");
    run("cargo", ["test", "--offline", "--locked", "--manifest-path", rulesManifest, "--lib"]);
    const rulesIpcSrc = fs.readFileSync(path.join(root, "rust/mail-rules/src/ipc.rs"), "utf8");
    for (const ch of [
      "mail:vacationGet", "mail:vacationPut", "mail:listInboxRules",
      "mail:saveInboxRule", "mail:deleteInboxRule",
    ]) {
      assert.ok(rulesIpcSrc.includes(`"${ch}"`), `mail-rules ipc.rs missing channel ${ch}`);
    }
    console.log(`rust-mail-rules-ok (${cases.length} synthetic cases + SEC-07 127.0.0.1:0 loopback + 5 B4-2 IPC channels)`);
  } finally {
    fs.rmSync(profile, { recursive: true, force: true });
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
