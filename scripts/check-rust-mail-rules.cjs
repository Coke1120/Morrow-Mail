"use strict";

const assert = require("node:assert/strict");
const { spawn, spawnSync } = require("node:child_process");
const fs = require("node:fs");
const http = require("node:http");
const net = require("node:net");
const path = require("node:path");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");
const { loadParityFixture } = require("./fixtures/rust-parity/load-fixture");
const { requests, expected } = loadParityFixture("mail-rules.json.gz");

const root = path.resolve(__dirname, "..");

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
  const expectedData = Array.isArray(expected) ? expected : expected.data;
  const result = JSON.parse(run(binary, [], JSON.stringify(requests)));
  assert.equal(result.success, true);
  assert.equal(result.data.length, expectedData.length);
  expectedData.forEach((exp, index) => assert.deepEqual(result.data[index], exp, `mail-rules case ${index + 1} (${requests[index].op})`));
  await checkSec07Loopback(binary);
  const blockSenderCases = JSON.parse(run(binary, [], JSON.stringify([
    {
      op: "imap",
      rules: [
        {
          id: "blk-hr",
          kind: "block_sender",
          enabled: true,
          position: 1,
          sinceUid: 10,
          match: { from: "hr@example.com" },
          actions: { markRead: true, moveToId: "Junk", stopProcessing: true },
        },
        {
          id: "gen-hr",
          kind: "general",
          enabled: true,
          position: 2,
          sinceUid: 10,
          match: { from: "hr@example.com" },
          actions: { markRead: false, moveToId: "Review", stopProcessing: true },
        },
      ],
      messages: [
        { uid: 11, from: "HR Dept <HR@example.com>" },
        { uid: 12, from: "Recruiting <no-hr@example.com>" },
        { uid: 13, from: "Display Only", fromAddress: "HR@Example.COM" },
      ],
    },
  ])));
  assert.equal(blockSenderCases.success, true);
  assert.equal(blockSenderCases.data[0].success, true);
  assert.deepEqual(
    blockSenderCases.data[0].data.map(step => [step.uid, step.ruleId, step.moveToId]),
    [
      [11, "blk-hr", "Junk"],
      [12, "gen-hr", "Review"],
      [13, "blk-hr", "Junk"],
    ],
  );
  const rulesManifest = path.join(root, "rust/mail-rules/Cargo.toml");
  const libTest = spawnCargo(["test", "--locked", "--manifest-path", rulesManifest, "--lib"], { encoding: "utf8", timeout: 120_000 });
  assert.ifError(libTest.error);
  assert.equal(libTest.status, 0, libTest.stderr || libTest.stdout);
  const rulesIpcSrc = fs.readFileSync(path.join(root, "rust/mail-rules/src/ipc.rs"), "utf8");
  for (const ch of [
    "mail:vacationGet", "mail:vacationPut", "mail:listInboxRules",
    "mail:saveInboxRule", "mail:deleteInboxRule",
  ]) {
    assert.ok(rulesIpcSrc.includes(`"${ch}"`), `mail-rules ipc.rs missing channel ${ch}`);
  }
  assert.ok(rulesIpcSrc.includes("matches_borrowed("), "mail-rules ipc.rs must use zero-alloc matches_borrowed()");
  assert.ok(!rulesIpcSrc.includes("to_matcher_value("), "mail-rules ipc.rs must not allocate per-row to_matcher_value() in hot scans");
  const rulesStoreSrc = fs.readFileSync(path.join(root, "rust/mail-rules/src/rules_store.rs"), "utf8");
  assert.ok(rulesStoreSrc.includes("blocked_sender_rules"), "rules_store.rs missing blocked_sender_rules");
  assert.ok(rulesStoreSrc.includes("prepare_cached("), "rules_store.rs missing prepare_cached() for hot queries");
  console.log(`rust-mail-rules-ok (${requests.length} synthetic cases + block_sender exact IMAP + SEC-07 127.0.0.1:0 loopback + 5 B4-2 IPC channels)`);
}

main().catch(error => { console.error(error); process.exitCode = 1; });
