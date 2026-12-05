"use strict";

const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const { once } = require("node:events");
const { readFileSync } = require("node:fs");
const path = require("node:path");
const { createInterface } = require("node:readline");
const vm = require("node:vm");
const { bindRustIpc, normalizeRustIpcError } = require("../host/ipc-rust-dispatch");

const root = path.join(__dirname, "..");
const read = file => readFileSync(path.join(root, file), "utf8");

function preload(file) {
  const calls = [];
  let api;
  const context = vm.createContext({ require: () => ({
    contextBridge: { exposeInMainWorld: (_name, value) => { api = value; } },
    ipcRenderer: {
      invoke: (channel, ...args) => calls.push(["invoke", channel, structuredClone(args)]),
      send: (channel, ...args) => calls.push(["send", channel, structuredClone(args)]),
    },
  }) });
  vm.runInContext(read(file), context, { filename: file });
  function call(method, ...args) {
    api[method](...args);
    assert.equal(calls.length, 1, method);
    return calls.pop();
  }
  return { api, context, call };
}

async function check(decide) {
  const renderer = preload("renderer/preload.js");
  const ai = preload("host/setup-preload.js");
  const pdf = preload("host/receipt-pdf-preview-preload.js");
  const invokes = Array.from(vm.runInContext("INVOKE", renderer.context));
  const events = Array.from(vm.runInContext("EVENTS", renderer.context));
  assert.equal(invokes.length, 283);
  assert.equal(events.length, 27);
  assert.equal(new Set(invokes).size, 283);
  assert.equal(new Set(events).size, 27);

  const owner = new Map();
  for (const name of ["reader", "compose", "translate"]) {
    for (const channel of require(`../host/${name}-window`).CHANNELS) owner.set(channel, name);
  }
  for (const method of Object.keys(ai.api)) owner.set(ai.call(method, "sample")[1], "aiSetup");
  for (const method of Object.keys(pdf.api)) owner.set(pdf.call(method)[1], "receiptPdf");
  for (const channel of [
    "reader:copyLocalMessageLink", "reader:privateChecklist", "reader:clearLocalMessageLink",
  ]) owner.set(channel, "reader");
  for (const channel of [
    "host:updateGetState", "host:updateCheck", "host:updateInstall", "host:updateManual",
    "host:updateStartupReady", "host:updatePrepared", "app:quitScheduledShown",
    "app:quitScheduledChoice", "mail-list:copyAsTable",
  ]) owner.set(channel, "main");

  const handlers = Object.fromEntries([...new Set(["bus", ...owner.values()])].map(name => [
    name, Object.fromEntries(["invoke", "send"].map(operation => [
      operation, (event, channel, ...args) => ({ name, operation, event, channel, args }),
    ])),
  ]));
  function bind(window, options = {}) {
    const event = { sender: {}, senderFrame: {} };
    return { event, ipc: bindRustIpc({
      window, ownsEvent: input => input?.sender === event.sender && input.senderFrame === event.senderFrame,
      isCurrent: () => true, decide, handlers, ...options,
    }) };
  }
  async function roundTrip({ ipc, event }, [operation, channel, args]) {
    assert.deepEqual(await ipc[operation](event, channel, ...args),
      { name: owner.get(channel) || "bus", operation, event, channel, args }, channel);
  }

  const methodArgs = { nonce: "test", ok: true, choice: "stay" };
  const windows = ["main", "reader", "compose", "translate"];
  const peers = windows.map(window => bind(window));
  for (const peer of peers) {
    for (const channel of invokes) {
      await roundTrip(peer, renderer.call("invoke", channel, channel === "compose:setTitle" ? "Title" : undefined));
    }
    const dedicated = Object.keys(renderer.api).filter(name => name !== "invoke" && name !== "on");
    assert.equal(dedicated.length, 15);
    for (const method of dedicated) await roundTrip(peer, renderer.call(method, methodArgs));
    for (const channel of events) {
      const deliveries = [];
      const first = peer.ipc.subscribe(peer.event, channel, data => deliveries.push(data));
      const second = peer.ipc.subscribe(peer.event, channel, data => deliveries.push(data));
      for (const other of peers.filter(other => other !== peer)) await other.ipc.publish(channel, "other window");
      first();
      const data = { event: channel };
      await peer.ipc.publish(channel, data);
      assert.deepEqual(deliveries, [data], channel);
      second();
      await peer.ipc.publish(channel, "after removal");
      assert.deepEqual(deliveries, [data], channel);
    }
  }

  const setup = bind("aiSetup");
  const receipt = bind("receiptPdf");
  assert.equal(Object.keys(ai.api).length, 15);
  assert.equal(Object.keys(pdf.api).length, 4);
  for (const method of Object.keys(ai.api)) {
    const arg = ["chatgptCallback", "chatgptSelect", "chatgptSignOut"].includes(method) ? "fixture" : {};
    await roundTrip(setup, ai.call(method, arg));
  }
  for (const method of Object.keys(pdf.api)) await roundTrip(receipt, pdf.call(method));

  const { ipc, event } = peers[0];
  for (const channel of ["mail:unknown", "mail:bodyUpdated", "receipt-pdf:save", "host:updatePrepared"]) {
    await assert.rejects(ipc.invoke(event, channel), { message: "Unsupported channel" });
  }
  for (const peer of [setup, receipt]) {
    await assert.rejects(peer.ipc.invoke(peer.event, "mail:send"), { message: "Unsupported channel" });
    peer.ipc.subscribe(peer.event, "mail:bodyUpdated", () => assert.fail("helper event leaked"));
    await peer.ipc.publish("mail:bodyUpdated", {});
  }
  ipc.subscribe(event, "mail:unknown", () => assert.fail("unknown event was delivered"));
  await ipc.publish("mail:unknown", {});
  await assert.rejects(ipc.invoke({ ...event, senderFrame: {} }, "mail:send"), { message: "Unsupported channel" });
  await assert.rejects(ipc.invoke(event, "compose:setTitle", {}), { message: "Invalid payload" });
  await assert.rejects(ipc.invoke(event, "mail:send", {}, {}), { message: "Invalid payload" });
  await assert.rejects(ipc.send(event, "app:quitScheduledChoice", { nonce: "n", choice: "bad" }), { message: "Invalid payload" });
  await assert.rejects(receipt.ipc.invoke(receipt.event, "receipt-pdf:bytes", {}), { message: "Invalid payload" });

  const closing = bind("reader");
  closing.ipc.subscribe(closing.event, "reader:openFailed", () => assert.fail("closed window received event"));
  const pending = closing.ipc.invoke(closing.event, "mail:openEmail", {});
  closing.ipc.dispose();
  await assert.rejects(pending, { message: "Unsupported channel" });
  await closing.ipc.publish("reader:openFailed", {});

  // Load the real host bus with isolated feature endpoints.
  const error = { code: "temporary", message: "Try again", status: 429, retryable: true };
  const failure = { success: false, error };
  const richFailure = { success: false, error: { ...error, retryAfterMs: 1000 }, receipt: "fixture" };
  const transportError = new Error("Host rejected the operation");
  const host = { exports: {} };
  vm.runInNewContext(read("host/ipc.js"), {
    module: host,
    require(name) {
      if (name === "./ipc-diagnostics") return { createDiagnostics: () => ({ ipc() {} }) };
      if (name === "./performance-diagnostics") return { ipc: (_channel, run) => run() };
      if (name === "./mail/engine") return { answer: channel => {
        if (channel === "mail:listFromCache") return failure;
        if (channel === "mail:listFromNetwork") return Promise.resolve(richFailure);
        if (channel === "mail:send") throw transportError;
      } };
      return { answer() {} };
    },
  }, { filename: "host/ipc.js" });
  const bus = host.exports.createIpc();
  const bridge = bind("main", { handlers: { bus: { invoke: bus.handle } } });
  for (const channel of ["mail:listFromCache", "mail:listFromNetwork", "config:getTheme"]) {
    assert.equal(await bridge.ipc.invoke(bridge.event, channel), await bus.handle(bridge.event, channel));
  }
  assert.deepEqual(await normalizeRustIpcError(decide, error), failure);
  assert.deepEqual(await normalizeRustIpcError(decide, "Unreachable"), { success: false, error: {
    code: "ipc-error", message: "Unreachable", status: 0, retryable: false,
  } });
  for (const [input, message] of [[undefined, "Request failed"], [new Error("Try again"), "Try again"]]) {
    assert.deepEqual(await normalizeRustIpcError(decide, input), { success: false, error: {
      code: "ipc-error", message, status: 0, retryable: false,
    } });
  }
  const publicError = Object.assign(new Error(error.message, { cause: new Error("Private cause") }), error);
  assert.deepEqual(await normalizeRustIpcError(request => {
    assert.deepEqual(request.error, error, "only public fields cross the JSONL boundary");
    return decide(request);
  }, publicError), failure);
  await assert.rejects(bridge.ipc.invoke(bridge.event, "mail:send"), value => value === transportError);
  const bytes = Buffer.from("%PDF-fixture");
  const preview = bind("receiptPdf", { handlers: { receiptPdf: { invoke: () => bytes } } });
  assert.equal(await preview.ipc.invoke(preview.event, "receipt-pdf:bytes"), bytes);
  console.log("Rust dispatcher matches 283 invokes, 27 events and 15/15/4 dedicated methods across six window roles.");
}

async function main() {
  const child = spawn("cargo", [
    "run", "--quiet", "--locked", "--manifest-path", "rust/ipc-dispatcher/Cargo.toml",
  ], { cwd: root, stdio: ["pipe", "pipe", "inherit"] });
  const exited = once(child, "close");
  const output = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  try {
    await check(async request => {
      child.stdin.write(JSON.stringify(request) + "\n");
      const { value, done } = await output.next();
      assert.ok(!done, "Rust dispatcher closed before replying");
      return JSON.parse(value);
    });
  } finally {
    child.stdin.end();
    assert.deepEqual(await exited, [0, null], "Rust dispatcher exit");
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
