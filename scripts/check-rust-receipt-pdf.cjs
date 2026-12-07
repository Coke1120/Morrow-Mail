"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const crypto = require("node:crypto");
const { EventEmitter } = require("node:events");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { createRequire } = require("node:module");
const vm = require("node:vm");
const { Parser } = require("htmlparser2");
const { receiptHtml, ReceiptError } = require("../host/receipt-pdf-document");
const { createLocalMessageLinks, parseLocalMessageLink } = require("../host/local-message-link");

const root = path.join(__dirname, "..");
const requests = [], expected = [];
function compare(request, outcome) {
  requests.push(request);
  expected.push(JSON.parse(JSON.stringify(outcome)));
}

function htmlEvents(html) {
  const events = [];
  new Parser({
    onopentag(tag, attrs) {
      const { style, colspan, rowspan } = attrs;
      events.push({ kind: "open", tag, hidden: Object.hasOwn(attrs, "hidden"), style, colspan, rowspan });
    },
    onclosetag(tag) { events.push({ kind: "close", tag }); },
    ontext(text) { events.push({ kind: "text", text }); },
  }, { decodeEntities: true }).end(html);
  return events;
}

function documents() {
  const base = { subject: "收據 😃 (\"A&B\")", fromAddress: "供應商 <x@example.test>",
    date: "2026-12-05T09:14:02.001+0800", hasBody: true, bodyComplete: true,
    textBody: "香港 付款 & <script> ' \" ( ) \\ \x00\x01\r\n第二行\u202e\r最後一行" };
  const htmlBody = '<h1>已付款 &amp; &#x1f603;</h1><table><tr><th rowspan="0" colspan=" 003 ">港幣<td>30.00</table>'
    + '<span style="color:red;\ufeffDISPLAY : none !important;">hidden</span><span hidden>hidden</span>'
    + '<script>bad()</script><svg><text>hidden</text></svg><a href="https://example.test">備註</a>'
    + '<img src="cid:private"><pre>首行\r\n次行&#x0A;尾行</pre><p>未閉合';
  const samples = [
    [{}, "plain"], [base, "plain"], [{ ...base, htmlBody }, "html"], [{ ...base, htmlBody }, "plain"],
    [{ ...base, htmlBody: "<img alt='金額'><p>&nbsp;\u200d</p>" }, "html"],
    [{ ...base, htmlBody: "<td colspan='33'>金額" }, "html"],
    [{ ...base, htmlBody: "<div>".repeat(97) + "深" }, "html"],
    [{ ...base, htmlBody: "<b>&amp;</b>".repeat(10_001) }, "html"],
    [{ ...base, htmlBody: "<pre>" + "字\r\n".repeat(3001) + "</pre>" }, "html"],
    [{ ...base, htmlBody: "<span style='diſplay:none'>可見</span>" }, "html"],
    [{ ...base, htmlBody: "<p>\u0000 &lt;\x01</p>" }, "html"],
    [{ ...base, textBody: "字".repeat(174_763) }, "plain"],
    [{ ...base, subject: "s".repeat(512 * 1024), hasBody: false }, "plain"],
    [{ ...base, textBody: "a\r\n".repeat(3000) }, "plain"],
    [{ ...base, textBody: "a\r\n".repeat(3001) }, "plain"],
    [{ ...base, textBody: "\ufeff\u200b\u0000\u0085\ufffd" }, "plain"],
    [{ ...base, subject: null, fromAddress: "", date: null }, "plain"],
    [{ ...base, encodingWarning: "partial" }, "plain"],
    [{ ...base, bodyWarning: "partial" }, "plain"], [{ ...base, textBody: null }, "plain"],
    [base, "html"], [base, "unknown"],
    ...["2024-02-30T24:00:00Z", "9999-12-31T24:00:00Z", "0000-01-01T00:00:00Z",
      "2026-01-01T00:00:00.12Z", "2026-01-01T00:00:00.1234-0000", "2026-01-01T01:00:00.01",
      "2026-01-01T24:00:00.0001Z", "2026-01-01T00:00:00+2400", "bad date"].map(date => [{ ...base, date }, "plain"]),
  ];
  for (const [email, presentation] of samples) {
    let outcome;
    try { outcome = { html: receiptHtml(email, presentation) }; }
    catch (error) {
      assert.ok(error instanceof ReceiptError);
      outcome = { error: error.message };
    }
    compare({ op: "document", email, presentation, events: presentation === "html" ? htmlEvents(email.htmlBody || "") : [] }, outcome);
  }
}

function links() {
  const dir = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-rust-receipt-")));
  const prefix = "morrow-message://open/v1/";
  const key = crypto.randomBytes(32);
  const proof = "a1".repeat(32);
  let current, proofRequest;
  try {
    fs.writeFileSync(path.join(dir, "local-message-link.key"), key, { mode: 0o600 });
    const local = createLocalMessageLinks({ profileDir: dir, readProof(target, options) {
      assert.equal(options.verify, true);
      proofRequest = [target.accountId, target.messageId, options.metadataProof];
      return current;
    } });
    const token = length => Buffer.alloc(length).toString("base64url");
    for (const url of [null, "", prefix, prefix + "A", prefix + token(28), prefix + token(29),
      prefix + token(600), prefix + token(601), prefix + token(29) + "=", prefix + token(29) + "\n",
      prefix + token(29).slice(0, -1) + "B", prefix + token(29) + "?x=1", prefix + token(29) + "#x",
      prefix + token(29).replace(/^AA/, "A/"), prefix.replace("/v1/", "/v2/") + token(29),
      prefix.toUpperCase() + token(29)]) {
      const bytes = parseLocalMessageLink(url);
      compare({ op: "link", url }, bytes && [[...bytes.subarray(0, 12)], [...bytes.subarray(12, 28)], [...bytes.subarray(28)]]);
    }
    for (const [fields, live] of [
      [["郵箱", "訊息🔒", proof], proof], [["郵箱", "訊息", proof, "metadata"], proof],
      [["a", "m", proof], "b".repeat(64)], [["a", "m", proof], null],
      [["é".repeat(100), "m", proof], proof], [["é".repeat(101), "m", proof], proof],
      [["", "m", proof], proof], [["a\u200e", "m", proof], proof], [["a", "m\x01", proof], proof],
      [["a\ud800", "m", proof], proof], [["a", "m", proof.toUpperCase()], proof],
      [["a", "m", proof + "\n"], proof], [["a", "m", proof, "other"], proof], [["a", "m"], proof],
      [{ account: "a", message: "m", proof }, proof], [null, proof],
    ]) {
      const plaintext = Buffer.from(JSON.stringify(fields));
      const nonce = crypto.randomBytes(12);
      const cipher = crypto.createCipheriv("aes-256-gcm", key, nonce);
      cipher.setAAD(Buffer.from(prefix + dir));
      const ciphertext = Buffer.concat([cipher.update(plaintext), cipher.final()]);
      const url = prefix + Buffer.concat([nonce, cipher.getAuthTag(), ciphertext]).toString("base64url");
      current = live;
      proofRequest = null;
      const target = local.resolve(url);
      compare({ op: "linkPayload", plaintext: [...plaintext], current: live }, { target, proofRequest });
    }
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

function loadHost(file, extra = "", resolve = createRequire(file)) {
  const module = { exports: {} };
  vm.runInNewContext(fs.readFileSync(file, "utf8") + extra, {
    module, require: resolve, __dirname: path.dirname(file), process, Response, setTimeout, clearTimeout,
  }, { filename: file });
  return module.exports;
}

async function preview() {
  const hostFile = path.join(root, "host", "receipt-pdf.js");
  const { previewAsset, showPreview, printPdf } = loadHost(hostFile, "\nmodule.exports = { previewAsset, showPreview, printPdf };");
  const methods = {};
  loadHost(path.join(root, "host", "receipt-pdf-preview-preload.js"), "", () => ({
    contextBridge: { exposeInMainWorld(name, api) {
      assert.equal(name, "receiptPdf");
      for (const [method, invoke] of Object.entries(api)) methods[method] = invoke();
    } },
    ipcRenderer: { invoke(channel, ...args) { assert.deepEqual(args, []); return channel; } },
  }));
  let serve, beforeRequest, printedBytes, verification;
  const session = Object.assign(new EventEmitter(), {
    protocol: { handle(_, handler) { serve = handler; }, unhandle() {} },
    setPermissionRequestHandler() {}, setPermissionCheckHandler() {},
    webRequest: { onBeforeRequest(handler) { beforeRequest = handler; } },
  });
  class BrowserWindow extends EventEmitter {
    constructor({ parent, webPreferences: { session: isolated, ...prefs }, ...options }) {
      super();
      assert.equal(isolated, session);
      this.options = { ...options, webPreferences: { ...prefs, preload: path.basename(prefs.preload || "") } };
      const ipc = new Map();
      this.webContents = Object.assign(new EventEmitter(), {
        ipc: { handle: (name, handler) => ipc.set(name, handler) },
        setWindowOpenHandler() {}, printToPDF: async () => printedBytes,
      });
      this.bytes = event => ipc.get("receipt-pdf:bytes")(event);
      this.ready = event => ipc.get("receipt-pdf:ready")(event);
      this.removeMenu = () => {};
    }
    async loadURL(url) { this.url = url; this.webContents.mainFrame = { url }; }
    isDestroyed() { return this.destroyed === true; }
    destroy() { this.destroyed = true; this.emit("closed"); }
    show() {
      verification = this.checkPreview().finally(() => this.destroy());
      verification.catch(() => {});
    }
    async checkPreview() {
      compare({ op: "previewContract" }, { url: this.url, options: this.options, methods });
      const prefix = "morrow://receipt-preview/";
      for (const [url, resourceType, method = "GET"] of [
        [this.url, "mainFrame"], [this.url, "script"], [this.url, "subFrame"], [this.url, "mainFrame", "POST"],
        [prefix + "receipt-pdf-preview.css", "stylesheet"], [prefix + "pdf-preview.bundle.js", "script"],
        [prefix + "receipt-pdf-preview.js", "script"], [prefix + "vendor/pdfjs/cmaps/UniCNS-X.bcmap", "xhr"],
        [prefix + "vendor/pdfjs/standard_fonts/FoxitFixed.pfb", "xhr"],
        [prefix + "vendor/pdfjs/standard_fonts/LiberationSans.ttf", "xhr"],
        [prefix + "vendor/pdfjs/standard_fonts/é.ttf", "xhr"], [prefix + "vendor/pdfjs/cmaps/../x.bcmap", "xhr"],
        [prefix + "receipt-pdf-preview.css?x=1", "stylesheet"], [prefix + "pdf-preview.bundle.js", "subFrame"],
        ["https://example.test/receipt-pdf-preview.css", "stylesheet"],
      ]) compare({ op: "previewRequest", method, url, resourceType, allowDocument: true },
        { asset: previewAsset(url), allowed: !blocked({ method, url, resourceType }) });
      assert.equal((await serve({ url: this.url, method: "GET" })).status, 200);
      compare({ op: "previewRequest", method: "GET", url: this.url, resourceType: "mainFrame", allowDocument: false },
        { asset: previewAsset(this.url), allowed: !blocked({ method: "GET", url: this.url, resourceType: "mainFrame" }) });
      const contents = this.webContents;
      const frame = contents.mainFrame;
      assert.equal(this.ready({ sender: contents, senderFrame: frame }), false);
      for (const [active, sameSender, sameMainFrame, url] of [
        [true, false, true, this.url], [true, true, false, this.url],
        [true, true, true, this.url + "?other"], [true, true, true, this.url],
        [false, true, true, this.url],
      ]) {
        frame.url = url;
        if (!active) this.destroy();
        const event = { sender: sameSender ? contents : {}, senderFrame: sameMainFrame ? frame : { url } };
        // Ready still checks the sender after byte delivery and can be called repeatedly.
        const trusted = this.bytes(event) !== null || this.ready(event);
        compare({ op: "previewFrame", active, sameSender, sameMainFrame, url }, trusted);
      }
    }
  }
  function blocked(details) { let cancel; beforeRequest(details, decision => { cancel = decision.cancel; }); return cancel; }
  const electron = { BrowserWindow, session: { fromPartition: () => session } };
  const signal = new AbortController().signal;
  await showPreview(electron, {}, Buffer.from("fixture"), signal, async () => {});
  await verification;
  for (const len of [0, 1, 32 * 1024 * 1024, 32 * 1024 * 1024 + 1]) {
    printedBytes = Buffer.alloc(len);
    const allowed = await printPdf(electron, "<p>fixture</p>", signal).then(() => true, error => {
      assert.match(error.message, /empty or too large/);
      return false;
    });
    compare({ op: "previewSize", len }, allowed);
  }
}

function runParity(items) {
  const result = spawnSync(process.env.CARGO || "cargo", ["run", "--locked", "--quiet", "--manifest-path",
    path.join(root, "rust/receipt-pdf/Cargo.toml"), "--example", "parity"], {
    input: JSON.stringify(items), encoding: "utf8", maxBuffer: 8 * 1024 * 1024, timeout: 90_000,
  });
  assert.equal(result.status, 0, result.stderr || result.error?.message);
  if (result.error) throw result.error;
  return JSON.parse(result.stdout);
}

function flipEnvelopeBit(link, offsetFromStart) {
  const prefix = "morrow-message://open/v1/";
  const buf = Buffer.from(link.slice(prefix.length), "base64url");
  const idx = offsetFromStart >= 0 ? offsetFromStart : buf.length + offsetFromStart;
  buf[idx] ^= 0x01;
  return prefix + buf.toString("base64url");
}

function crossInteropLinks() {
  const proof = "a1".repeat(32);
  const metaProof = "b2".repeat(32);
  const nodeDir = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-node-seal-")));
  const rustDir = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-rust-seal-")));
  const otherDir = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-other-key-")));
  const copiedDir = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-copied-key-")));
  const badKeyDir = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-bad-key-")));

  try {
    // 1. Node seals -> Rust resolves
    let nodeCurrent = proof;
    const nodeLinks = createLocalMessageLinks({
      profileDir: nodeDir,
      readProof(_target, options) {
        return options?.metadataProof ? metaProof : nodeCurrent;
      },
    });
    const nodeSealed = nodeLinks.mint({ accountId: "郵箱", messageId: "訊息🔒" });
    const nodeSealedMeta = nodeLinks.mint({ accountId: "acct@example.test", messageId: "msg-meta" }, { metadataProof: true });
    assert.ok(nodeSealed && nodeSealedMeta);

    const [rNode, rNodeMeta, rRustSeal] = runParity([
      { op: "linkResolve", profileDir: nodeDir, link: nodeSealed, current: proof },
      { op: "linkResolve", profileDir: nodeDir, link: nodeSealedMeta, current: metaProof },
      { op: "linkSeal", profileDir: rustDir, accountId: "郵箱-rust", messageId: "訊息-rust", proof, metadataProof: false },
    ]);
    assert.deepEqual(rNode, { target: { accountId: "郵箱", messageId: "訊息🔒" }, proofRequest: ["郵箱", "訊息🔒", false] });
    assert.deepEqual(rNodeMeta, { target: { accountId: "acct@example.test", messageId: "msg-meta" }, proofRequest: ["acct@example.test", "msg-meta", true] });
    assert.ok(rRustSeal.link && rRustSeal.link.startsWith("morrow-message://open/v1/"), JSON.stringify(rRustSeal));

    // 2. Rust seals -> Node resolves (and verify 0o600 key mode on Unix)
    if (process.platform !== "win32") {
      const rustKeyStat = fs.statSync(path.join(rustDir, "local-message-link.key"));
      assert.equal(rustKeyStat.mode & 0o777, 0o600);
    }
    const rustLinks = createLocalMessageLinks({
      profileDir: rustDir,
      readProof(target, options) {
        assert.equal(target.accountId, "郵箱-rust");
        assert.equal(target.messageId, "訊息-rust");
        assert.equal(options.metadataProof, false);
        return proof;
      },
    });
    assert.deepEqual(rustLinks.resolve(rRustSeal.link), { accountId: "郵箱-rust", messageId: "訊息-rust" });

    // 3. Negative tests: 1-bit ciphertext/tag tamper, wrong key, copied key (AAD), traversal, malformed URI, proof mismatch
    const otherLinks = createLocalMessageLinks({ profileDir: otherDir, readProof: () => proof });
    assert.ok(otherLinks.mint({ accountId: "a", messageId: "m" }));
    fs.copyFileSync(path.join(nodeDir, "local-message-link.key"), path.join(copiedDir, "local-message-link.key"));
    if (process.platform !== "win32") {
      fs.chmodSync(path.join(copiedDir, "local-message-link.key"), 0o600);
    }

    const tamperedCt = flipEnvelopeBit(nodeSealed, -1);
    const tamperedTag = flipEnvelopeBit(nodeSealed, 12);
    assert.equal(nodeLinks.resolve(tamperedCt), null);
    assert.equal(nodeLinks.resolve(tamperedTag), null);

    const traversalDir = `${nodeDir}${path.sep}..${path.sep}${path.basename(nodeDir)}`;
    const negativeCases = [
      { op: "linkResolve", profileDir: nodeDir, link: tamperedCt, current: proof },
      { op: "linkResolve", profileDir: nodeDir, link: tamperedTag, current: proof },
      { op: "linkResolve", profileDir: otherDir, link: nodeSealed, current: proof },
      { op: "linkResolve", profileDir: copiedDir, link: nodeSealed, current: proof },
      { op: "linkResolve", profileDir: traversalDir, link: nodeSealed, current: proof },
      { op: "linkResolve", profileDir: nodeDir, link: "morrow-message://open/v2/bad", current: proof },
      { op: "linkResolve", profileDir: nodeDir, link: `${nodeSealed}?x=1`, current: proof },
      { op: "linkResolve", profileDir: nodeDir, link: nodeSealed, current: "c".repeat(64) },
    ];
    const negativeResults = runParity(negativeCases);
    for (const [idx, res] of negativeResults.entries()) {
      assert.ok(res.error && !res.target, `Negative case ${idx} unexpectedly succeeded: ${JSON.stringify(res)}`);
    }
    assert.equal(negativeResults[0].proofRequest, null);
    assert.equal(negativeResults[1].proofRequest, null);
    assert.equal(negativeResults[2].proofRequest, null);
    assert.equal(negativeResults[3].proofRequest, null);
    assert.equal(negativeResults[7].error, "Local message link proof mismatch");

    // 4. Key file security guards: directory (non-regular), permissive 0o644, symlink (Unix)
    const badKeyPath = path.join(badKeyDir, "local-message-link.key");
    fs.mkdirSync(badKeyPath);
    const [dirKeyRes] = runParity([{ op: "linkResolve", profileDir: badKeyDir, link: nodeSealed, current: proof }]);
    assert.equal(dirKeyRes.error, "Invalid local message link key");
    fs.rmdirSync(badKeyPath);

    if (process.platform !== "win32") {
      fs.copyFileSync(path.join(nodeDir, "local-message-link.key"), badKeyPath);
      fs.chmodSync(badKeyPath, 0o644);
      const [modeRes] = runParity([{ op: "linkResolve", profileDir: badKeyDir, link: nodeSealed, current: proof }]);
      assert.equal(modeRes.error, "Invalid local message link key");

      fs.rmSync(badKeyPath);
      fs.symlinkSync(path.join(nodeDir, "local-message-link.key"), badKeyPath);
      const [symRes] = runParity([{ op: "linkResolve", profileDir: badKeyDir, link: nodeSealed, current: proof }]);
      assert.equal(symRes.error, "Invalid local message link key");
    }
  } finally {
    for (const d of [nodeDir, rustDir, otherDir, copiedDir, badKeyDir]) {
      fs.rmSync(d, { recursive: true, force: true });
    }
  }
}

async function main() {
  documents();
  links();
  await preview();
  const actual = runParity(requests);
  assert.equal(actual.length, expected.length);
  for (const [index, value] of actual.entries()) {
    assert.deepEqual(value, expected[index], `${requests[index].op} fixture ${index + 1}`);
  }
  crossInteropLinks();
  console.log(`Matched ${actual.length} Node receipt document, preview and local message link fixtures (including bidirectional AEAD interop).`);
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
