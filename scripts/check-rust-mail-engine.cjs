"use strict";

const assert = require("node:assert/strict");
const { spawn, spawnSync } = require("node:child_process");
const { readFileSync } = require("node:fs");
const http = require("node:http");
const path = require("node:path");
const vm = require("node:vm");
const { discover } = require("../host/mail/discovery");
const { createIdleController } = require("../host/mail/idle");
const { apiJson } = require("../host/mail/provider-http");
const { planBackgroundFolders } = require("../host/mail/background-jobs");

const cases = [];
const add = (op, input, expected) => cases.push({ request: { ...input, op }, expected });
const flush = async () => { for (let i = 0; i < 40; i++) await Promise.resolve(); };

async function discoveryCases() {
  const example = "example.test";
  const email = "Y+tag@EXAMPLE.TEST";
  const first = `https://autoconfig.${example}/mail/config-v1.1.xml?emailaddress=Y%2Btag%40EXAMPLE.TEST`;
  const second = `https://${example}/.well-known/autoconfig/mail/config-v1.1.xml?emailaddress=Y%2Btag%40EXAMPLE.TEST`;
  const xml = '<clientConfig><incomingServer type="imap"><hostname>localhost</hostname></incomingServer>'
    + '<incomingServer type="imap"><hostname>oauth.example.test</hostname><authentication>OAuth2</authentication></incomingServer>'
    + '<incomingServer type="IMAP"><hostname> IMAP.Example.Test. </hostname><socketType>SSL</socketType></incomingServer>'
    + '<outgoingServer type="smtp"><hostname>smtp.example.test</hostname><port>0x24b</port><socketType>STARTTLS</socketType></outgoingServer></clientConfig>';
  const bomXml = '<clientConfig><incomingServer type="imap"><hostname>\uFEFFimap.example.test.\u00A0</hostname>'
    + '<socketType>\uFEFFSSL</socketType></incomingServer></clientConfig>';
  const mx = [{ priority: 20, exchange: "mx.messagingengine.com" }, { priority: 1, exchange: "mx.example.test" }];
  const srv = {
    "_imaps._tcp.example.test": [
      { priority: 10, weight: 1, name: "imap.example.test", port: 993 },
      { priority: 10, weight: 5, name: "10.0.0.5", port: 993 },
      { priority: 20, weight: 20, name: "other.example.test", port: 993 },
    ],
    "_imap._tcp.example.test": [{ priority: 0, weight: 0, name: "Start.Example.Test.", port: 143 }],
    "_submissions._tcp.example.test": [
      { priority: 0, weight: 3, name: "first.example.test", port: 465 },
      { priority: 0, weight: 3, name: "second.example.test", port: 465 },
    ],
  };
  for (const [address, lookup, expected] of [
    ["invalid@@gmail.com", {}],
    [" Ada@GOOGLEMAIL.COM ", {}],
    ["\u00A0Ada@gmail.com\uFEFF", {}, "gmail"],
    ["Ada@fastmail.com\uFEFF", {}, "fastmail"],
    ["Ada@gmail.com\u0085", {}],
    [`\uFEFF${email}\u2028`, { xml: { [first]: { url: first, body: bomXml } } },
      { host: "imap.example.test", port: 993, tls: true }],
    [email, { mx: [{ priority: 8, exchange: "mx.example.test" }, { priority: 3, exchange: "MX.MESSAGINGENGINE.COM." }] }],
    [email, { mx, xml: { [first]: { url: "http://localhost/", body: xml }, [second]: { url: second, body: xml } }, srv }],
    [email, { mx, srv }],
    [email, {}],
  ]) {
    const calls = [];
    const result = await discover(address, {
      async resolveMx(domain) { calls.push(["mx", domain, 2000]); return (lookup.mx || []).slice(); },
      async fetch(url, options) {
        assert.deepEqual(options.headers, { accept: "application/xml, text/xml" });
        assert.equal(options.redirect, "follow");
        calls.push(["xml", url, 3000]);
        const item = lookup.xml?.[url];
        return { ok: !!item, url: item?.url, text: async () => item?.body };
      },
      async resolveSrv(name) { calls.push(["srv", name, 2000]); return (lookup.srv?.[name] || []).slice(); },
    });
    if (typeof expected === "string") assert.equal(result?.profile, expected);
    else if (expected) assert.deepEqual(result?.imap, expected);
    add("discovery", { email: address, lookup }, {
      calls,
      result: result && { [result.source]: result.profile || { imap: result.imap, smtp: result.smtp } },
    });
  }
}

async function idleCase() {
  let now = 0, mode = "disconnect", finish, heartbeat;
  const disconnects = 11, delays = [];
  const timers = new Set();
  const controller = createIdleController({
    now: () => now,
    listAccounts: () => [{ id: "a", imap_host: "imap.example.test" }],
    secretFor: async () => "",
    openClient: async () => ({
      capabilities: ["IDLE"],
      async select() {},
      idle() { return mode === "disconnect" ? Promise.resolve("closed") : new Promise(resolve => { finish = resolve; }); },
      done() { mode = "disconnect"; finish("done"); },
    }),
    setTimer(fn, ms) { const timer = { fn, ms }; timers.add(timer); return timer; },
    clearTimer(timer) { timers.delete(timer); },
  });
  const fire = async () => {
    const [timer] = timers;
    assert.ok(timer, "Node should schedule an IDLE timer");
    timers.delete(timer);
    now += timer.ms;
    timer.fn();
    await flush();
    return timer.ms;
  };
  await controller.start();
  await flush();
  for (let i = 0; i < disconnects; i++) {
    if (i === disconnects - 1) mode = "hold";
    delays.push(await fire());
  }
  heartbeat = await fire();
  const after = [...timers][0].ms;
  add("idle", { disconnects }, { delays, heartbeat, after });
  const stopped = controller.stop();
  await flush();
  // The injected clock also owns the close deadline.
  while (timers.size) await fire();
  await stopped;
}

async function providerCases() {
  for (const [method, statuses, body, redirect] of [
    ["", [401, 401, 200], undefined, ""],
    ["GET", [401, 200], undefined, "error"],
    ["POST", [401, 200], { z: ["Label_1"], a: true }, "manual"],
    ["PATCH", [200], false, ""],
  ]) {
    const headers = { accept: "application/example", authorization: "stale", "content-type": "text/plain" };
    const requests = [];
    const token = async options => options.forceRefresh ? "synthetic-v2" : "synthetic-v1";
    token.check = () => {};
    const timeout = AbortSignal.timeout;
    let deadline;
    AbortSignal.timeout = ms => { deadline = ms; return timeout(ms); };
    try {
      await apiJson("https://gmail.googleapis.com/gmail/v1/users/me", token, {
        method, redirect, headers, body,
        fetchImpl: async (_url, options) => {
          const status = statuses[requests.length];
          requests.push({
            method: options.method, redirect: options.redirect, timeout: deadline,
            headers: options.headers, body: options.body ?? null,
          });
          return { status, ok: status === 200, text: async () => "{}" };
        },
      });
    } catch (error) {
      assert.equal(error.status, 401);
    } finally {
      AbortSignal.timeout = timeout;
    }
    add("provider", { method, redirect, headers, body: JSON.stringify(body), statuses }, requests);
  }
}

function foldersCases() {
  for (const [paths, active, cursor, visited, find] of [
    [["", "INBOX", "Sent", "Drafts"], "Drafts", 0, ["INBOX", "Drafts", "Drafts"], "Sent"],
    [["INBOX", "Sent", "Drafts"], "Drafts", -1, ["INBOX", "Sent", "Drafts"], "missing"],
    [[""], "INBOX", 3, [], "missing"],
  ]) {
    const plan = planBackgroundFolders(paths.map(path => ({ path })), active, cursor);
    add("folders", { paths, active, cursor, visited, find }, {
      jobs: plan.jobs.map(folder => folder.path), nextCursor: plan.nextCursor(visited), cursorFor: plan.cursorFor(find),
    });
  }
}

function hostSlice(file, start, end, globals, exports) {
  const source = readFileSync(path.join(__dirname, "../host/mail", file), "utf8");
  const from = source.indexOf(start), to = source.indexOf(end, from);
  assert.ok(from >= 0 && to > from);
  return vm.runInNewContext(`${source.slice(from, to)}\n(${exports})`, globals);
}

async function queueCase() {
  const epochs = new Map([["a", 1]]);
  const { exclusive } = hostSlice("engine.js", "function laneFor(", "function broadcast(", {
    accountEpochs: epochs, lanes: new Map(), pumpBodyFills() {}, removedAccountError: () => new Error("stale"),
  }, "{ exclusive }");
  let release;
  const seen = [];
  const hold = new Promise(resolve => { release = resolve; });
  const job = (id, options) => exclusive("a", () => { seen.push(id); return id === 1 ? hold : id; }, options);
  const blocker = job(1);
  const shared = job(2, { background: true, readKey: "folder" });
  const controller = new AbortController();
  const cancelled = job(3, { background: true, queueSignal: controller.signal });
  controller.abort(new Error("cancelled"));
  await assert.rejects(cancelled, /cancelled/);
  const independent = job(4, { background: true, readKey: "folder" });
  assert.notEqual(independent, shared, "unshared admission increments the read revision");
  assert.equal(job(5, { readKey: "folder", queueSignal: controller.signal }), independent);
  release(1);
  await Promise.all([blocker, shared, independent]);
  const begin = { op: "reserve" }, finish = id => ({ op: "finish", id });
  const start = id => ({ op: "start", id, epoch: 1 });
  const enqueue = (background, key = null, aborted = false) => ({ op: "enqueue", epoch: 1, background, key, aborted });
  add("queue", { steps: [
    enqueue(false), begin, start(1), enqueue(true, "folder"), enqueue(true),
    { op: "cancel", id: 3 }, enqueue(true, "folder"), enqueue(false, "folder", true),
    finish(1), begin, start(4), finish(4), begin, start(2), finish(2), begin,
  ] }, [
    { queued: 1 }, 1, "run", { queued: 2 }, { queued: 3 }, true, { queued: 4 },
    { shared: await independent }, true, seen[1], "run", true, seen[2], "run", true, null,
  ]);

  const beforeStart = new AbortController();
  const reserved = job(6, { queueSignal: beforeStart.signal });
  beforeStart.abort(new Error("cancelled before callback"));
  await assert.rejects(reserved, /cancelled before callback/);
  await flush();
  let entered;
  const started = new AbortController();
  const running = exclusive("a", () => { entered = true; }, { queueSignal: started.signal });
  await flush();
  started.abort();
  await running;
  const stale = job(7);
  epochs.set("a", 2);
  await assert.rejects(stale, /stale/);
  assert.ok(entered && !seen.includes(6) && !seen.includes(7));
  add("queue", { steps: [
    enqueue(false), begin, { op: "cancel", id: 1 }, start(1), finish(1),
    enqueue(false), begin, start(2), { op: "cancel", id: 2 }, finish(2),
    enqueue(false), begin, { op: "start", id: 3, epoch: 2 }, finish(3),
  ] }, [
    { queued: 1 }, 1, true, "cancelled", true,
    { queued: 2 }, 2, "run", false, true,
    { queued: 3 }, 3, "staleAccount", true,
  ]);
}

async function actionCases() {
  for (const [exists, newer, issued, failed] of [
    [true, false, true, false], [true, false, true, true], [true, false, false, true],
    [false, false, true, false], [true, true, true, true],
  ]) {
    const row = { id: "action", intent_json: "{}", batch_id: "batch" };
    let reads = 0, pending = 0;
    const publish = hostSlice("actions.js", "async function publishOneAdmitted(", "async function runRemote(", {
      batchStopped: new Set(), botAuthorizers: new Map(), parse: JSON.parse, HINTS: { remove: "review" },
      newerPending: () => ++pending > 1 && newer, applyClose: (_row, receipt) => receipt,
      runRemote: async () => ({ issued, error: failed ? "refused" : null }),
      db: { updateMailAction() {}, mailActionById: () => ++reads === 1 || exists ? row : null },
    }, "publishOneAdmitted");
    add("action", { exists, newer, issued, failed }, await publish(row));
  }
}

async function sec07LoopbackCase(manifest) {
  let tokenCalls = 0;
  let apiCalls = 0;
  const tokenServer = http.createServer((req, res) => {
    const chunks = [];
    req.on("data", chunk => chunks.push(chunk));
    req.on("end", () => {
      tokenCalls += 1;
      const form = new URLSearchParams(Buffer.concat(chunks).toString("utf8"));
      assert.equal(form.get("grant_type"), "refresh_token");
      assert.equal(form.get("refresh_token"), "rt-1");
      res.setHeader("Content-Type", "application/json");
      res.end(JSON.stringify({ access_token: "access-refreshed", expires_in: 3600 }));
    });
  });
  const apiServer = http.createServer((req, res) => {
    const chunks = [];
    req.on("data", chunk => chunks.push(chunk));
    req.on("end", () => {
      apiCalls += 1;
      res.setHeader("Content-Type", "application/json");
      if (apiCalls === 1) {
        assert.equal(req.method, "GET");
        assert.equal(req.headers.authorization, "Bearer access-stale");
        res.statusCode = 401;
        res.end(JSON.stringify({ error: "expired" }));
        return;
      }
      if (apiCalls === 2) {
        assert.equal(req.method, "GET");
        assert.equal(req.headers.authorization, "Bearer access-refreshed");
        res.end(JSON.stringify({ ok: true }));
        return;
      }
      if (apiCalls === 3) {
        assert.equal(req.method, "POST");
        assert.equal(req.headers.authorization, "Bearer access-refreshed");
        res.statusCode = 401;
        res.end(JSON.stringify({ error: "insufficient_scope" }));
        return;
      }
      assert.equal(req.method, "POST");
      res.statusCode = 503;
      res.end(JSON.stringify({ error: "unavailable" }));
    });
  });
  await new Promise(resolve => tokenServer.listen(0, "127.0.0.1", resolve));
  await new Promise(resolve => apiServer.listen(0, "127.0.0.1", resolve));
  try {
    const child = spawn("cargo", ["run", "--quiet", "--locked", "--manifest-path", manifest, "--example", "parity", "--", "--sec07-loopback"], {
      stdio: ["pipe", "pipe", "pipe"],
    });
    child.stdin.end(JSON.stringify({ tokenPort: tokenServer.address().port, apiPort: apiServer.address().port }));
    const stdout = await new Promise((resolve, reject) => {
      let out = "";
      let err = "";
      child.stdout.on("data", chunk => { out += chunk; });
      child.stderr.on("data", chunk => { err += chunk; });
      child.on("error", reject);
      child.on("close", code => (code === 0 ? resolve(out) : reject(new Error(err || `exit ${code}`))));
    });
    const result = JSON.parse(stdout);
    assert.equal(result.compensatedOk, true);
    assert.equal(result.uncertainOk, true);
    assert.equal(result.getStatus, 200);
    assert.equal(result.getBody, "{\"ok\":true}");
    assert.equal(result.persistedAccessToken, "access-refreshed");
    assert.equal(result.post401Code, "scope_missing");
    assert.equal(result.post503Code, "unknown_mutation");
    assert.equal(result.staleIncarnationCode, "account_removed");
    assert.equal(tokenCalls, 1);
    assert.equal(apiCalls, 4);
  } finally {
    await new Promise(resolve => tokenServer.close(resolve));
    await new Promise(resolve => apiServer.close(resolve));
  }
}

async function main() {
  await discoveryCases();
  await idleCase();
  await providerCases();
  foldersCases();
  await queueCase();
  await actionCases();
  const manifest = path.join(__dirname, "../rust/mail-engine/Cargo.toml");
  const rust = spawnSync("cargo", ["run", "--quiet", "--locked", "--manifest-path",
    manifest, "--example", "parity"], {
    input: JSON.stringify(cases.map(item => item.request)), encoding: "utf8",
  });
  if (rust.error) throw rust.error;
  assert.equal(rust.status, 0, rust.stderr);
  const results = JSON.parse(rust.stdout);
  assert.equal(results.length, cases.length);
  for (const [i, { request, expected }] of cases.entries()) {
    assert.deepEqual(results[i], expected, `${request.op} fixture ${i + 1}`);
  }
  await sec07LoopbackCase(manifest);
  const ipcTests = spawnSync("cargo", [
    "test", "--offline", "--locked", "--manifest-path", manifest, "--lib", "ipc::tests",
  ], { encoding: "utf8" });
  if (ipcTests.error) throw ipcTests.error;
  assert.equal(ipcTests.status, 0, ipcTests.stderr || ipcTests.stdout);
  const ipcSource = readFileSync(path.join(__dirname, "../rust/mail-engine/src/ipc.rs"), "utf8");
  for (const ch of [
    "mail:discoverMail", "mail:connectImapSmtp", "mail:addAccount", "mail:migrateGmail",
    "mail:cancelOAuth", "mail:oauthStatus", "mail:googleOauthStatus", "mail:importGoogleOauth",
    "mail:clearGoogleOauth", "mail:removeAccount", "mail:setAccountLabel", "mail:setOnline",
    "mail:listFromNetwork", "mail:send", "mail:grantOrganize", "mail:grantVacation", "mail:grantRules",
  ]) {
    assert.ok(ipcSource.includes(`"${ch}"`), `mail-engine ipc.rs missing channel ${ch}`);
  }
  console.log(`rust-mail-engine parity ok (${cases.length} fixtures + SEC-07 127.0.0.1:0 loopback + 17 B4-2 IPC channels)`);
}

main().catch(error => { console.error(error); process.exitCode = 1; });
