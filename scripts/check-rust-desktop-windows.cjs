"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");
const { resolveTargetDir } = require("./lib/cargo-target-dir");

const root = path.join(__dirname, "..");
const fixture = path.join(root, "rust", "desktop-windows");
const entry = "https://morrow.localhost/renderer/index.html";
const receiptEntry = "https://morrow.localhost/renderer/receipt-pdf-preview.html";
const preload = ["rust/desktop-fixture/events.js", "rust/desktop-windows/src/preload.js"]
  .map(file => fs.readFileSync(path.join(root, file), "utf8")).join("\n");

function load(href, { subframe = false, smoke = false, reply, disableFromBase64 = false, provideAtob = false, forbidTextEncoder = false } = {}) {
  const events = new Map();
  const calls = [];
  const window = {
    ipc: { postMessage(message) {
      const [id, body] = JSON.parse(message);
      assert.equal(typeof body, "object", "Bridge envelope body must be single-serialized JSON object");
      assert.notEqual(body, null, "Bridge envelope body must not be null");
      const request = body;
      calls.push({ id, ...request });
      if (id && reply) window.__morrowFixtureReply(id, reply(request));
    } },
    addEventListener(name, callback) { events.set(name, callback); },
  };
  window.top = subframe ? {} : window;
  const hook = (disableFromBase64 ? "delete Uint8Array.fromBase64;\n" : "")
    + (smoke ? 'async function runTemplatesSmoke() { return "ok"; }\n' : "");
  const GuardedTextEncoder = forbidTextEncoder
    ? class extends TextEncoder {
      encode() { throw new Error("TextEncoder.encode must not be called for bridge byte-length guard"); }
    }
    : TextEncoder;
  const sandbox = { window, location: { href }, TextEncoder: GuardedTextEncoder, reportError: assert.fail };
  if (provideAtob) sandbox.atob = atob;
  vm.runInNewContext(hook + preload, sandbox);
  return { window, events, calls };
}

async function checkPreload() {
  for (const href of [entry, ...["reader", "compose", "translate"].map(role => entry + "?role=" + role)]) {
    const { window, events } = load(href);
    assert.ok(Object.isFrozen(window.morrow), href);
    assert.equal(window.receiptPdf, undefined);
    assert.equal(events.has("load"), false);
  }
  for (const [href, options] of [
    [receiptEntry, { subframe: true }], [entry, { subframe: true }],
    [receiptEntry + "#fragment", {}], [entry + "?role=other", {}],
    [receiptEntry.replace("morrow.localhost", "other.localhost"), {}],
  ]) {
    const { window } = load(href, options);
    assert.equal(window.receiptPdf, undefined);
    assert.equal(window.morrow, undefined);
  }

  const { window, events, calls } = load(entry + "?role=compose", {
    reply: () => ({ value: true }),
    forbidTextEncoder: true,
  });
  assert.equal(window.morrow.allowComposeClose(), undefined);
  assert.deepEqual(calls.pop(), { id: null, operation: "send", channel: "compose:allowClose" });
  assert.equal(await window.morrow.setComposeTitle(null), true);
  assert.deepEqual(calls.pop(), { id: 1, operation: "invoke", channel: "compose:setTitle", payload: "" });
  await assert.rejects(window.morrow.invoke("mail:getSyncStatus", "🌱".repeat(2500)), /Invalid bridge request/);
  assert.equal(calls.length, 0);

  // The compact envelope must still enforce the original string-wrapped limit.
  const legacyWire = payload => JSON.stringify([1, JSON.stringify({
    operation: "invoke", channel: "mail:getSyncStatus", payload,
  })]);
  const budget = 4096 - Buffer.byteLength(legacyWire(""));
  for (const ch of ["a", "é", "中", "🌱", '"', "\\"]) {
    const width = Buffer.byteLength(legacyWire(ch)) - Buffer.byteLength(legacyWire(""));
    const exactFit = ch.repeat(Math.floor(budget / width)) + "a".repeat(budget % width);
    const options = { reply: () => ({ value: true }), forbidTextEncoder: true };
    const fit = load(entry, options);
    assert.equal(await fit.window.morrow.invoke("mail:getSyncStatus", exactFit), true);
    assert.equal(Buffer.byteLength(legacyWire(exactFit)), 4096);
    assert.equal(fit.calls[0].payload, exactFit);
    const over = load(entry, options);
    await assert.rejects(over.window.morrow.invoke("mail:getSyncStatus", exactFit + "a"), /Invalid bridge request/);
    assert.equal(over.calls.length, 0);
  }

  // Uint8Array / ArrayBuffer / DataView serialization to base64 without mutating caller inputs or stack overflow
  const rawBytes = new Uint8Array([72, 101, 108, 108, 111]);
  const uploadPayload = { filename: "hello.txt", mimeType: "text/plain", fileBytes: rawBytes };
  assert.equal(await window.morrow.invoke("mail:uploadAttachment", uploadPayload), true);
  assert.ok(uploadPayload.fileBytes instanceof Uint8Array, "Caller Uint8Array must not be mutated");
  assert.equal(calls.pop().payload.fileBytes, "SGVsbG8=");

  const sliceSource = new Uint8Array([10, 20, 30, 40, 50]);
  assert.equal(await window.morrow.invoke("mail:uploadAttachment", {
    filename: "slice.bin", mimeType: "application/octet-stream", fileBytes: sliceSource.subarray(1, 4),
  }), true);
  assert.equal(calls.pop().payload.fileBytes, "FB4o");

  const abPayload = new Uint8Array([1, 2, 3, 4]).buffer;
  assert.equal(await window.morrow.invoke("mail:uploadAttachment", {
    filename: "ab.bin", mimeType: "application/octet-stream", fileBytes: abPayload,
  }), true);
  assert.equal(calls.pop().payload.fileBytes, "AQIDBA==");

  const dv = new DataView(abPayload, 1, 2);
  assert.equal(await window.morrow.invoke("mail:uploadAttachment", {
    filename: "dv.bin", mimeType: "application/octet-stream", fileBytes: dv,
  }), true);
  assert.equal(calls.pop().payload.fileBytes, "AgM=");

  const emptyBytes = new Uint8Array(0);
  assert.equal(await window.morrow.invoke("mail:uploadAttachment", {
    filename: "empty.bin", mimeType: "application/octet-stream", fileBytes: emptyBytes,
  }), true);
  assert.equal(calls.pop().payload.fileBytes, "");

  const bigLen = 131077;
  const bigBytes = new Uint8Array(bigLen);
  for (let i = 0; i < bigLen; i += 1) bigBytes[i] = (i * 17 + 3) & 255;
  assert.equal(await window.morrow.invoke("mail:uploadAttachment", {
    filename: "big.bin", mimeType: "application/octet-stream", fileBytes: bigBytes,
  }), true);
  const bigEncoded = calls.pop().payload.fileBytes;
  assert.ok(Buffer.from(bigEncoded, "base64").equals(Buffer.from(bigBytes)));

  const max25MiB = new Uint8Array(25 * 1024 * 1024);
  max25MiB[0] = 0xde;
  max25MiB[max25MiB.length - 1] = 0xef;
  assert.equal(await window.morrow.invoke("mail:uploadAttachment", {
    filename: "exact-25mib.bin", mimeType: "application/octet-stream", fileBytes: max25MiB,
  }), true);
  const maxEncoded = calls.pop().payload.fileBytes;
  assert.equal(maxEncoded.length, 34_952_536);
  assert.equal(Buffer.from(maxEncoded, "base64").length, 25 * 1024 * 1024);

  await assert.rejects(
    window.morrow.invoke("mail:uploadAttachment", {
      filename: "too-big.bin", mimeType: "application/octet-stream", fileBytes: "x".repeat(38_000_000),
    }),
    /Invalid bridge request/,
  );

  // Channel-scoped Base64 -> Uint8Array hydration, fail-closed rejection, and non-binary passthrough across all 3 tiers
  const bigB64 = Buffer.from(bigBytes).toString("base64");
  for (const tier of [
    { name: "native", disableFromBase64: false, provideAtob: true },
    { name: "atob", disableFromBase64: true, provideAtob: true },
    { name: "table", disableFromBase64: true, provideAtob: false },
  ]) {
    const decodeWin = load(entry, {
      ...tier,
      reply(request) {
        if (request.channel === "mail:fetchAttachmentBytes") {
          if (request.payload?.mode === "big") {
            return { value: { success: true, data: { type: "Buffer", encoding: "base64", data: bigB64 } } };
          }
          if (request.payload?.mode === "empty") {
            return { value: { success: true, data: { type: "Buffer", encoding: "base64", data: "" } } };
          }
          if (request.payload?.mode === "legacy") {
            return { value: { success: true, data: { type: "Buffer", data: [9, 8] } } };
          }
          if (request.payload?.mode === "bad") {
            return { value: { success: true, data: { type: "Buffer", encoding: "base64", data: "!!!bad!!!" } } };
          }
          if (request.payload?.mode === "midpad") {
            return { value: { success: true, data: { type: "Buffer", encoding: "base64", data: "AA==AA==" } } };
          }
          return { value: { success: true, data: { type: "Buffer", encoding: "base64", data: "SGVsbG8=" } } };
        }
        if (request.channel === "mail:prepareDraft") {
          return {
            value: {
              success: true,
              data: {
                subject: "Re: Hi",
                attachments: [
                  { filename: "a.bin", bytes: { type: "Buffer", encoding: "base64", data: "AQID" } },
                  { filename: "legacy.bin", bytes: { type: "Buffer", data: [4, 5] } },
                ],
              },
            },
          };
        }
        if (request.channel === "mail:openEmail") {
          return { value: { success: true, data: { type: "Buffer", encoding: "base64", data: "SGVsbG8=" } } };
        }
        return { value: { success: true } };
      },
    });
    const hydrated = await decodeWin.window.morrow.invoke("mail:fetchAttachmentBytes", { mode: "small" });
    assert.equal(Object.prototype.toString.call(hydrated.data), "[object Uint8Array]", tier.name);
    assert.deepEqual(Array.from(hydrated.data), [72, 101, 108, 108, 111], tier.name);

    const bigReply = await decodeWin.window.morrow.invoke("mail:fetchAttachmentBytes", { mode: "big" });
    assert.equal(Object.prototype.toString.call(bigReply.data), "[object Uint8Array]", tier.name);
    assert.ok(Buffer.from(bigReply.data).equals(Buffer.from(bigBytes)), `big decode mismatch (${tier.name})`);

    const emptyReply = await decodeWin.window.morrow.invoke("mail:fetchAttachmentBytes", { mode: "empty" });
    assert.equal(Object.prototype.toString.call(emptyReply.data), "[object Uint8Array]", tier.name);
    assert.equal(emptyReply.data.byteLength, 0, tier.name);

    const legacyReply = await decodeWin.window.morrow.invoke("mail:fetchAttachmentBytes", { mode: "legacy" });
    assert.deepEqual(legacyReply, { success: true, data: { type: "Buffer", data: [9, 8] } }, tier.name);

    await assert.rejects(
      decodeWin.window.morrow.invoke("mail:fetchAttachmentBytes", { mode: "bad" }),
      /Invalid base64 attachment payload/,
      tier.name,
    );
    await assert.rejects(
      decodeWin.window.morrow.invoke("mail:fetchAttachmentBytes", { mode: "midpad" }),
      /Invalid base64 attachment payload/,
      tier.name,
    );

    const draftReply = await decodeWin.window.morrow.invoke("mail:prepareDraft", {});
    assert.equal(Object.prototype.toString.call(draftReply.data.attachments[0].bytes), "[object Uint8Array]", tier.name);
    assert.deepEqual(Array.from(draftReply.data.attachments[0].bytes), [1, 2, 3], tier.name);
    assert.deepEqual(draftReply.data.attachments[1].bytes, { type: "Buffer", data: [4, 5] }, tier.name);

    const nonBinary = await decodeWin.window.morrow.invoke("mail:openEmail", {});
    assert.deepEqual(nonBinary, {
      success: true,
      data: { type: "Buffer", encoding: "base64", data: "SGVsbG8=" },
    }, `non-binary channel must pass through untouched (${tier.name})`);
  }

  // Large-payload allowlist alignment with ipc-dispatcher: ghosts rejected as Unsupported channel, all real additions accepted.
  const largePayload = "x".repeat(5000);
  for (const ghost of ["nativeAgent:sendChat", "nativeAgent:saveMemory", "emailBrain:saveRules", "receipt-pdf:prepare"]) {
    await assert.rejects(window.morrow.invoke(ghost, largePayload), /Unsupported channel/, ghost);
  }
  // Helper-only channels must not be callable through generic window.morrow.invoke.
  for (const helperOnly of ["reader:arrangePair", "receipt-pdf:bytes", "receipt-pdf:ready", "receipt-pdf:save", "receipt-pdf:cancel"]) {
    await assert.rejects(window.morrow.invoke(helperOnly), /Unsupported channel/, helperOnly);
  }
  // Zero-arg dedicated invokes must omit payload (Payload::None contract).
  assert.equal(await window.morrow.arrangeReaderPair(), true);
  const arrangeCall = calls.pop();
  assert.equal(arrangeCall.operation, "invoke");
  assert.equal(arrangeCall.channel, "reader:arrangePair");
  assert.equal("payload" in arrangeCall, false, "Zero-arg invoke must omit payload");
  // Native host external-link channel must be accepted on main/reader preloads.
  for (const href of [entry, entry + "?role=reader"]) {
    const extWin = load(href, { reply: () => ({ value: true }) });
    assert.equal(
      await extWin.window.morrow.invoke("reader:openExternalLink", { url: "https://example.com" }),
      true,
      href,
    );
    assert.deepEqual(extWin.calls.pop(), {
      id: 1,
      operation: "invoke",
      channel: "reader:openExternalLink",
      payload: { url: "https://example.com" },
    });
  }
  // Reader/translate secondary windows must route window.close() to host:closeSecondaryWindow; main/compose must not override window.close.
  for (const href of [entry + "?role=reader", entry + "?role=translate"]) {
    const secWin = load(href, { reply: () => ({ value: true }) });
    assert.equal(typeof secWin.window.close, "function", `${href} must define window.close`);
    secWin.window.close();
    assert.deepEqual(secWin.calls.pop(), {
      id: 1,
      operation: "invoke",
      channel: "host:closeSecondaryWindow",
    });
  }
  for (const href of [entry, entry + "?role=compose"]) {
    const nonSecWin = load(href, { reply: () => ({ value: true }) });
    assert.equal(nonSecWin.window.close, undefined, `${href} must not override window.close`);
  }
  // Empty nonce must be dropped in replyUpdatePreparation.
  const callsBeforeNonce = calls.length;
  window.morrow.replyUpdatePreparation({ nonce: "", ok: true });
  assert.equal(calls.length, callsBeforeNonce);
  const dispatcherLib = fs.readFileSync(path.join(root, "rust/ipc-dispatcher/src/lib.rs"), "utf8");
  const preloadSrc = fs.readFileSync(path.join(fixture, "src/preload.js"), "utf8");
  const largeChannels = [...preloadSrc.matchAll(/const LARGE_PAYLOAD_CHANNELS = new Set\(\[([\s\S]*?)\]\);/g)]
    .flatMap(m => [...m[1].matchAll(/"([^"]+)"/g)].map(x => x[1]));
  assert.equal(largeChannels.length, 66, "Expected 66 LARGE_PAYLOAD_CHANNELS matching ipc-dispatcher");
  const mediumChannels = [...preloadSrc.matchAll(/const MEDIUM_PAYLOAD_CHANNELS = new Set\(\[([\s\S]*?)\]\);/g)]
    .flatMap(m => [...m[1].matchAll(/"([^"]+)"/g)].map(x => x[1]));
  assert.deepEqual(
    mediumChannels,
    ["calendar:list", "emailBrain:fixCategory", "emailBrain:fixItem", "mail:listFromCache"],
    "Expected 4 MEDIUM_PAYLOAD_CHANNELS matching ipc-dispatcher",
  );
  const mediumPayload = { pad: "m".repeat(6000) };
  const overMediumPayload = { pad: "m".repeat(262_144 + 128) };
  for (const ch of mediumChannels) {
    await assert.doesNotReject(window.morrow.invoke(ch, mediumPayload), `${ch} must admit >4KB`);
    assert.equal(calls.pop().channel, ch);
    await assert.rejects(
      window.morrow.invoke(ch, overMediumPayload),
      { message: "Invalid bridge request" },
      `${ch} must reject >256KiB`,
    );
  }
  for (const expectedReal of [
    "mail:markReadBatch", "mail:toggleStarBatch", "mail:archiveBatch", "mail:deleteBatch",
    "mail:moveLocalMessage", "mail:moveToFolder", "mail:reviewForwardOriginals", "mail:stageForwardOriginals",
    "mail:attachmentSaveList", "mail:downloadAttachment", "mail:fetchAttachmentBytes", "mail:previewAttachmentData", "mail:openAttachmentExternally",
    "mail:undoRemoval", "mail:restoreScheduled", "mail:importGoogleOauth", "host:getDebugLog", "reader:privateChecklist",
    "emailBrain:saveComposeSettings", "emailBrain:addWritingRule", "emailBrain:setWritingRule", "emailBrain:addCategoryViaPrompt",
    "morrow:configSetSidebarCollapsedFolders", "timeline:prepare",
    "nativeAgent:chat", "nativeAgent:memorySet",
  ]) {
    assert.ok(largeChannels.includes(expectedReal), `Missing real large channel ${expectedReal}`);
    assert.ok(dispatcherLib.includes(`=> "${expectedReal}"`) || dispatcherLib.includes(`"${expectedReal}"`), `Missing dispatcher mapping for ${expectedReal}`);
    await assert.doesNotReject(window.morrow.invoke(expectedReal, largePayload), expectedReal);
    assert.equal(calls.pop().channel, expectedReal);
  }
  const active = [];
  const remove = window.morrow.on("compose:requestClose", value => active.push(value));
  window.__morrowFixtureRequestComposeClose();
  remove();
  window.__morrowFixtureRequestComposeClose();
  window.morrow.on("mail:emailsUpdated", assert.fail);
  window.morrow.on("mail:syncStatus", value => active.push(value));
  window.__morrowFixtureSyncStatus(1);
  window.morrow.on("translate:update", value => active.push(value));
  window.__morrowFixtureTranslateUpdate(2);
  events.get("pagehide")();
  window.__morrowFixtureTranslateUpdate(3);
  assert.deepEqual(active, [undefined, 1, 2]);

  const electron = {};
  vm.runInNewContext(fs.readFileSync(path.join(root, "scripts/fixtures/rust-parity/receipt-pdf-preview-preload.js"), "utf8"), {
    require: () => ({
      contextBridge: { exposeInMainWorld(name, api) { electron[name] = api; } },
      ipcRenderer: { invoke(channel) { return channel; } },
    }),
  });
  const receipt = load(receiptEntry, { smoke: true, reply: request => {
    if (request.channel.endsWith(":bytes")) return { value: [37, 80, 68, 70] };
    if (request.channel.endsWith(":ready")) return { value: true };
    if (request.channel.endsWith(":save")) return { value: { error: "fixture" } };
    return { value: null };
  } });
  assert.equal(receipt.window.morrow, undefined);
  assert.equal(receipt.events.has("load"), false);
  assert.equal(Object.isFrozen(receipt.window.receiptPdf), true);
  assert.deepEqual(Object.keys(receipt.window.receiptPdf), Object.keys(electron.receiptPdf));
  for (const [index, name] of Object.keys(electron.receiptPdf).entries()) {
    const value = await receipt.window.receiptPdf[name]("ignored extra argument");
    assert.deepEqual(receipt.calls[index], {
      id: index + 1, operation: "invoke", channel: electron.receiptPdf[name](),
    });
    if (name === "bytes") {
      assert.equal(Object.prototype.toString.call(value), "[object Uint8Array]");
      assert.deepEqual(Array.from(value), [37, 80, 68, 70]);
    } else {
      assert.deepEqual(value, { ready: true, save: { error: "fixture" }, cancel: null }[name]);
    }
  }
  // receiptPdf.bytes() must decode base64 string (and envelope) instead of zero-filling via Uint8Array.from(string).
  const receiptB64 = load(receiptEntry, { reply: () => ({ value: "JVBERi0=" }) });
  const decodedB64 = await receiptB64.window.receiptPdf.bytes();
  assert.equal(Object.prototype.toString.call(decodedB64), "[object Uint8Array]");
  assert.deepEqual(Array.from(decodedB64), [37, 80, 68, 70, 45]);
  const receiptBad = load(receiptEntry, { reply: () => ({ value: "!!!not-base64!!!" }) });
  await assert.rejects(receiptBad.window.receiptPdf.bytes(), /Invalid base64 attachment payload/);
  const smoke = load(entry, { smoke: true });
  smoke.events.get("load")();
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(smoke.calls, [{ id: 0, Ok: "ok" }]);
  const smokeFile = name => fs.readFileSync(path.join(fixture, "src", name), "utf8");
  new vm.Script(`(async () => { ${smokeFile("receipt-smoke.js")} })`);
  new vm.Script(`(${smokeFile("receipt-smoke-window.js")})`);
  console.log("Windows fixture preload contract passed");
}

function hasWebView2() {
  if (process.env.WEBVIEW2_BROWSER_EXECUTABLE_FOLDER) return true;
  const client = "\\Microsoft\\EdgeUpdate\\Clients\\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
  return ["HKLM\\SOFTWARE\\WOW6432Node", "HKCU\\SOFTWARE"].some(key => {
    const result = spawnSync("reg.exe", ["query", key + client, "/v", "pv"], { encoding: "utf8", timeout: 5_000 });
    assert.ifError(result.error);
    assert.ok(result.status === 0 || result.status === 1, "WebView2 registry query failed");
    const version = result.stdout.match(/\bpv\s+REG_SZ\s+(\d+(?:\.\d+){3})/i)?.[1];
    return result.status === 0 && !!version && version !== "0.0.0.0";
  });
}

function checkWindows() {
  assert.equal(process.platform, "win32", "Native WebView2 validation requires Windows");
  const target = "x86_64-pc-windows-msvc";
  const output = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-rust-windows-"));
  const env = { ...process.env, CARGO_TARGET_DIR: output };
  const manifest = ["--locked", "--target", target, "--manifest-path", path.join(fixture, "Cargo.toml")];
  const run = (command, args, timeout) => {
    const result = spawnSync(command, args, { cwd: root, env, stdio: "inherit", timeout });
    assert.ifError(result.error);
    assert.equal(result.status, 0, [command, ...args].join(" "));
  };
  try {
    run("cargo", ["test", ...manifest], 600_000);
    run("cargo", ["build", ...manifest, "--bins"], 120_000);
    if (hasWebView2()) {
      run(path.join(output, target, "debug", "morrow-desktop-windows.exe"), [root, "--smoke"], 75_000);
    } else {
      console.log("WebView2 smoke skipped: Evergreen Runtime is unavailable");
    }
  } finally {
    fs.rmSync(output, { recursive: true, force: true, maxRetries: 3 });
  }
}

function checkHostUnitTests() {
  const target = resolveTargetDir(root, "rust/desktop-windows");
  const env = { ...process.env, CARGO_TARGET_DIR: target };
  const result = spawnSync(
    "cargo",
    ["test", "--locked", "--manifest-path", path.join(fixture, "Cargo.toml")],
    { cwd: root, env, stdio: "inherit", timeout: 600_000 },
  );
  assert.ifError(result.error);
  assert.equal(result.status, 0, "cargo test rust/desktop-windows failed");
}

checkPreload().then(() => {
  if (process.argv.includes("--windows")) checkWindows();
  else checkHostUnitTests();
}).catch(error => {
  console.error(error);
  process.exitCode = 1;
});
