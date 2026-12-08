"use strict";

const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const { readFileSync } = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const baselineDigests = require("./fixtures/rust-parity/baseline-digests.json");

const root = path.join(__dirname, "..");
const read = file => readFileSync(path.join(root, file), "utf8");

function preload(file, globalName) {
  const calls = [];
  const exposed = new Map();
  const context = vm.createContext({
    require(name) {
      assert.equal(name, "electron");
      return {
        contextBridge: { exposeInMainWorld: (name, api) => exposed.set(name, api) },
        ipcRenderer: {
          invoke: channel => { calls.push(["invoke", channel]); },
          send: channel => { calls.push(["send", channel]); },
          on: channel => { calls.push(["on", channel]); },
          removeListener: channel => { calls.push(["removeListener", channel]); },
        },
      };
    },
  });
  vm.runInContext(read(file), context, { filename: file, timeout: 1000 });
  assert.deepEqual([...exposed.keys()], [globalName]);
  return { api: exposed.get(globalName), calls, context };
}

function onlyCall(calls, label) {
  assert.equal(calls.length, 1, label);
  return calls.pop();
}

function methods({ api, calls }, excluded = []) {
  return Object.keys(api).filter(name => !excluded.includes(name)).map(name => {
    // Supply valid values for the preload's guarded acknowledgements.
    api[name]({ nonce: "fixture", ok: true, choice: "stay" });
    return [name, ...onlyCall(calls, name)];
  });
}

function equalEntries(label, rust, electron) {
  const keys = values => values.map(entry => JSON.stringify(entry)).sort();
  assert.equal(new Set(keys(rust)).size, rust.length, `${label}: duplicate in Rust`);
  assert.equal(new Set(keys(electron)).size, electron.length, `${label}: duplicate in preload`);
  assert.deepEqual(keys(rust), keys(electron), label);
}

async function main() {
  const rust = JSON.parse(execFileSync("cargo", [
    "run", "--quiet", "--locked", "--manifest-path", "rust/ipc-bridge/Cargo.toml",
    "--example", "inventory",
  ], { cwd: root, encoding: "utf8" }));
  const renderer = preload("renderer/preload.js", "morrow");
  const { api, calls, context } = renderer;
  const invokes = Array.from(vm.runInContext("INVOKE", context), channel => {
    api.invoke(channel, {});
    assert.deepEqual(onlyCall(calls, channel), ["invoke", channel]);
    return channel;
  });
  const events = Array.from(vm.runInContext("EVENTS", context), channel => {
    const dispose = api.on(channel, () => {});
    assert.deepEqual(onlyCall(calls, channel), ["on", channel]);
    dispose();
    assert.deepEqual(onlyCall(calls, channel), ["removeListener", channel]);
    return channel;
  });

  const morrow = methods(renderer, ["invoke", "on"]);
  const aiSetup = methods(preload("scripts/fixtures/rust-parity/setup-preload.js", "aiSetup"));
  const receiptPdf = methods(preload("scripts/fixtures/rust-parity/receipt-pdf-preview-preload.js", "receiptPdf"));
  for (const [label, entries] of Object.entries({ invoke: invokes, events, morrow, aiSetup, receiptPdf })) {
    equalEntries(label, rust[label], entries);
  }

  const dedicated = [...morrow, ...aiSetup, ...receiptPdf];
  const dedicatedChannels = transport =>
    dedicated.filter(([, kind]) => kind === transport).map(([, , channel]) => channel);
  equalEntries("all invoke channels", rust.allInvokes, [...new Set([...invokes, ...dedicatedChannels("invoke")])]);
  equalEntries("send channels", rust.sends, [...new Set(dedicatedChannels("send"))]);

  for (const channel of [
    "mail:unregistered-fixture", ...events,
    ...morrow.map(([, , channel]) => channel).filter(channel => !invokes.includes(channel)),
    ...receiptPdf.map(([, , channel]) => channel),
  ]) {
    await assert.rejects(async () => api.invoke(channel), { message: "Unsupported channel" });
    assert.deepEqual(calls, []);
  }
  for (const channel of ["mail:unregistered-fixture", ...invokes]) {
    api.on(channel, () => {})();
    assert.deepEqual(calls, []);
  }

  const ipcDigest = createHash("sha256")
    .update(Buffer.from(JSON.stringify({ invoke: rust.invoke, events: rust.events })))
    .digest("hex");
  assert.equal(ipcDigest, baselineDigests.smoke.ipc, "ipc output differs from baseline-digests.json smoke.ipc");
  assert.equal(ipcDigest, baselineDigests.full.ipc, "ipc output differs from baseline-digests.json full.ipc");

  console.log(`Rust IPC ABI matches ${invokes.length} invokes, ${events.length} events and ` +
    `${morrow.length}/${aiSetup.length}/${receiptPdf.length} renderer/AI Setup/Receipt PDF methods.`);
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
