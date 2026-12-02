// Real Preview Send, Compose IPC and API serialization with synthetic data.
const assert = require("node:assert/strict");
const { EventEmitter } = require("node:events");
const fs = require("node:fs");
const Module = require("node:module");
const os = require("node:os");
const path = require("node:path");
const { test } = require("node:test");
const vm = require("node:vm");
const { pathToFileURL } = require("node:url");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");
const { authoredText, compare } = require("../renderer/compose-attachment-promises");
const { createComposeHost } = require("../host/compose-window");
const aiConfig = require("../host/ai-config");
const aiConsent = require("../host/ai-consent");

const files = (...names) => names.map(filename => ({ filename }));
const row = (intent, evidence, filename = null) => ({ intent, evidence, filename });
const inspect = (text, staged, ...claims) => compare(text, files(...staged), JSON.stringify(claims));

test("distinguishes missing final from staged old and photos promised for later", () => {
  const missing = "I'm attaching final.pdf now.";
  const later = "I'll send photos.zip next week.";
  const result = inspect(missing + " " + later, ["old.pdf"], row("included", missing, "final.pdf"), row("later", later, "photos.zip"));
  assert.deepEqual(result, { ok: true, findings: [{ ...row("included", missing, "final.pdf"), offset: 0, kind: "missing" }] });
});

test("finds a staged exclusion and leaves the included guide clear", () => {
  const source = "I'm attaching guide.pdf, but I'm leaving rubric.pdf out.";
  const claims = [row("included", source, "guide.pdf"), row("excluded", source, "rubric.pdf")];
  assert.deepEqual(inspect(source, ["guide.pdf", "rubric.pdf"], ...claims).findings,
    [{ ...claims[1], offset: 0, kind: "excluded-staged" }]);
  assert.deepEqual(inspect(source, ["guide.pdf"], ...claims), { ok: true, findings: [] });
});

test("checks whole evidence and filenames, and sends uncertain or qualified references to manual review", () => {
  const clean = 'I am attaching "Final Form.pdf".';
  assert.deepEqual(inspect(clean, ["Final Form.pdf"], row("included", clean, "Final Form.pdf")), { ok: true, findings: [] });
  for (const [evidence, filename, intent = "included"] of [
    ["I’m attaching the signed form.pdf.", "form.pdf"],
    ["I’m attaching form.pdf (the signed one).", "form.pdf"],
    ["I’m attaching updated-form.pdf.", "form.pdf"],
    ["I’m attaching form.pdf.bak.", "form.pdf"],
    ["I’m attaching form.pdf:old.", "form.pdf"],
    ['I’m attaching "final form.pdf".', "form.pdf"],
    ["I’m attaching the payment form.", null],
    ["I may attach form.pdf.", "form.pdf", "ambiguous"],
  ]) {
    const result = inspect(evidence, [], row(intent, evidence, filename));
    assert.deepEqual(result.findings.map(finding => finding.kind), ["manual"], evidence);
  }
  assert.equal(inspect("The old draft said: Attach final.pdf.", [], row("included", "Attach final.pdf.", "final.pdf")).ok, false);
  assert.equal(inspect(clean, [], row("included", "<img src=x onerror=alert(1)>", "form.pdf")).ok, false);
  assert.equal(compare(clean, [], "{}").ok, false);
  for (const history of ["> Old mail", "From: A Person\nOld mail", "On Tuesday\nAda wrote:\nOld mail", "-- \nA signature"]) {
    assert.equal(authoredText(clean + "\n\n" + history), clean);
  }
});

const htmlFile = require.resolve("../renderer/index.html");
const source = "Attached: final.pdf.";
const sentinels = /fixture-recipient|private subject|old\.pdf|private markup|private plaintext|private signature|local:file|private brain|account-a/;
const tick = () => new Promise(resolve => setImmediate(resolve));
async function until(predicate) {
  for (let i = 0; i < 30 && !predicate(); i++) await tick();
  assert.ok(predicate(), "Expected synthetic workflow to settle");
}

function fixture(t) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-attachment-promises-"));
  const dom = new JSDOM(fs.readFileSync(htmlFile, "utf8"), { url: pathToFileURL(htmlFile).href + "?role=compose" });
  const client = require.resolve("../host/openai-client");
  delete require.cache[client];

  const handlers = new Map();
  const ipc = [];
  const requests = [];
  let ui, owner, scheduledCheck;
  let cfg = { authMode: "api_key", baseUrl: "https://fixture.invalid/v1", model: "fixture-model", apiKey: "synthetic-placeholder" };
  const consent = aiConsent.createConsent({ directory: () => directory, config: () => cfg });
  t.mock.method(aiConfig, "loadConfig", () => cfg);
  t.mock.method(aiConsent, "getConsent", () => consent);
  t.mock.method(globalThis, "fetch", (url, options) => new Promise(resolve => {
    requests.push({ url, packet: JSON.parse(options.body), signal: options.signal, finish(output) {
      resolve(new Response(JSON.stringify({ choices: [{ finish_reason: "stop", message: { content: output } }] })));
    } });
  }));

  const frame = { url: dom.window.location.href, executeJavaScript: async code => ui.run(code) };
  class BrowserWindow extends EventEmitter {
    constructor() {
      super();
      owner = this.webContents = Object.assign(new EventEmitter(), {
        id: 1, mainFrame: frame, setWindowOpenHandler() {}, getURL: () => frame.url,
      });
    }
    isDestroyed() { return false; }
    loadFile() { return Promise.resolve(); }
  }
  const electron = {
    BrowserWindow, screen: {},
    ipcMain: { handle: (channel, handler) => handlers.set(channel, handler), on() {} },
    contextBridge: { exposeInMainWorld: (name, api) => { dom.window[name] = api; } },
    ipcRenderer: { on() {}, removeListener() {}, invoke: async (channel, payload) => {
      ipc.push({ channel, payload });
      assert.ok(handlers.has(channel), "Unexpected IPC " + channel);
      return handlers.get(channel)({ sender: owner, senderFrame: frame }, payload);
    } },
  };
  const load = Module._load;
  let host;
  {
    const mock = t.mock.method(Module, "_load", function (id, ...args) {
      return id === "electron" ? electron : load.call(this, id, ...args);
    });
    try { host = createComposeHost({ htmlFile }).register(); }
    finally { mock.mock.restore(); }
  }
  host.open({});
  vm.runInNewContext(fs.readFileSync(require.resolve("../renderer/preload.js"), "utf8"), { require: id => {
    assert.equal(id, "electron");
    return electron;
  } });
  const { document } = dom.window;
  for (const dialog of document.querySelectorAll("dialog")) {
    dialog.showModal = () => { dialog.open = true; };
    dialog.close = () => { dialog.open = false; };
  }
  dom.window.morrowComposeAttachmentReview = require("../renderer/compose-attachment-review");
  dom.window.morrowFeaturesCatalog = require("../renderer/features-catalog");
  ui = renderer({ window: dom.window, document, URLSearchParams, setTimeout: (callback, interval, ...args) => {
    if (interval === 1000) { scheduledCheck = callback; return undefined; }
    return setTimeout(callback, interval, ...args);
  } });
  ui.run(fs.readFileSync(require.resolve("../renderer/compose-attachment-promises"), "utf8"));
  ui.run(`
    state.accounts = [{ id: "account-a", platform: "imap", email: "fixture-sender@invalid.test", bodyEpoch: 1 }];
    state.accountId = "account-a";
    state.composeMeta = { accountId: "account-a" };
    state.composeSession = 1;
    state.composeFileJobs = [];
    state.composeAttachments = [{ id: "one", storageUrl: "local:file", filename: "old.pdf", size: 12345 }];
    state.composeQuote = { text: "private plaintext outside the editor" };
    window.morrowBrainCompose = { wire() {}, data: "private brain" };
    $("compose-to").value = "fixture-recipient@invalid.test";
    $("compose-subject").value = "private subject";
    $("compose-editor").innerHTML = '<p>Attached: final.pdf.</p><blockquote>private markup</blockquote>' +
      '<div class="mmail-gmail_quote">private markup from pasted mail</div>' +
      '<div data-compose-signature>private signature</div><p>From: Someone</p><p>private plaintext history</p>';
    wire();
  `);
  const get = suffix => document.getElementById("compose-preview-" + suffix);
  const panel = get("attachment-ai");
  async function prepare() {
    ui.run("openComposePreview(null)");
    assert.equal(panel.hidden, false);
    panel.open = true;
    // Drive the real wired handler without relying on JSDOM toggle timing.
    panel.dispatchEvent(new dom.window.Event("toggle"));
    await until(() => !!get("attachment-ai-source").value);
  }
  t.after(() => {
    owner.emit("destroyed");
    dom.window.close();
    delete require.cache[client];
    fs.rmSync(directory, { recursive: true, force: true });
  });
  return { ...ui, get, prepare, ipc, requests, handlers, owner, frame,
    switchModel: () => { const before = cfg; cfg = { ...cfg, model: cfg.model === "fixture-model" ? "other-model" : "fixture-model" }; consent.configurationChanged(before, cfg); },
    clock: () => scheduledCheck(),
  };
}

test("Preview Send shows reviewed source and saved target, then emits the exact scoped API packet on click", async t => {
  const f = fixture(t);
  await f.prepare();
  assert.equal(f.get("attachment-ai-source").value, source);
  assert.equal(f.get("attachment-ai-destination").textContent, "API / custom endpoint · fixture.invalid · https://fixture.invalid/v1/chat/completions");
  assert.equal(f.get("attachment-ai-model").textContent, "fixture-model");
  assert.match(f.get("attachment-review-items").textContent, /final\.pdf/);
  assert.equal(f.get("confirm").disabled, false);
  assert.equal(f.requests.length, 0);
  assert.equal((await f.handlers.get("compose:translateSelection")({ sender: f.owner, senderFrame: { url: f.frame.url } },
    { attachmentPromise: { action: "prepare", text: source } })).ok, false);

  f.get("attachment-ai-run").click();
  f.get("attachment-ai-run").click();
  await until(() => f.requests.length === 1);
  const { url, packet } = f.requests[0];
  assert.equal(url, "https://fixture.invalid/v1/chat/completions");
  assert.equal(packet.model, "fixture-model");
  assert.deepEqual(packet.messages.map(message => message.role), ["system", "user"]);
  assert.match(packet.messages[0].content, /included.*excluded.*later.*ambiguous/);
  assert.equal(packet.messages[1].content, f.get("attachment-ai-source").value);
  assert.doesNotMatch(JSON.stringify(packet), sentinels);
  assert.doesNotMatch(JSON.stringify(f.ipc), sentinels);
  f.requests[0].finish(JSON.stringify([row("included", source, "final.pdf")]));
  await until(() => f.get("attachment-ai-findings").children.length === 1);
  const finding = f.get("attachment-ai-findings");
  assert.match(finding.textContent, /Missing from Files · final\.pdf/);
  finding.querySelector("button").click();
  const text = f.get("attachment-ai-source");
  assert.equal(text.value.slice(text.selectionStart, text.selectionEnd), source);
  assert.equal(f.requests.length, 1);
  f.run("paintFeatureCatalog(); showFeaturesTab('catalog')");
  assert.match(f.run('$("features-catalog").textContent'), /Check attachments with AI/);
});

test("prevents stale submissions and retires late, invalid and previously displayed results", async t => {
  const f = fixture(t);
  const answer = JSON.stringify([row("included", source, "final.pdf")]);
  const status = () => f.get("attachment-ai-status").textContent;
  const findings = () => f.get("attachment-ai-findings").children.length;
  const run = () => f.get("attachment-ai-run").click();
  const close = () => f.get("cancel").click();

  await f.prepare();
  f.switchModel();
  run();
  await until(() => /changed/.test(status()));
  assert.equal(f.requests.length, 0);
  close();

  await f.prepare();
  run();
  await until(() => f.requests.length === 1);
  close();
  assert.equal(f.requests[0].signal.aborted, true);
  await f.prepare();
  f.requests[0].finish(answer);
  await tick();
  assert.equal(findings(), 0);
  assert.equal(status(), "");

  run();
  await until(() => f.requests.length === 2);
  f.run("state.accounts[0].bodyEpoch++");
  f.requests[1].finish(answer);
  await until(() => /changed/.test(status()));
  assert.equal(findings(), 0);
  close();

  await f.prepare();
  run();
  await until(() => f.requests.length === 3);
  f.requests[2].finish(JSON.stringify([row("included", "<img src=x>", "fake.pdf")]));
  await until(() => /could not be verified/.test(status()));
  assert.equal(findings(), 0);
  assert.equal(f.get("attachment-ai-findings").querySelector("img"), null);
  close();

  await f.prepare();
  run();
  await until(() => f.requests.length === 4);
  f.requests[3].finish(answer);
  await until(() => findings() === 1);
  f.run("openComposePreview(null)");
  assert.equal(findings(), 0);
  close();

  await f.prepare();
  run();
  await until(() => f.requests.length === 5);
  f.requests[4].finish(answer);
  await until(() => findings() === 1);
  f.switchModel();
  await f.clock();
  assert.equal(findings(), 0);
  assert.match(status(), /changed/);
  close();

  f.run("state.composeMeta.attachmentReviewUnverified = true; openComposePreview(null)");
  assert.equal(f.get("attachment-ai").hidden, true);
  assert.equal(f.get("attachment-review").hidden, true);
  assert.equal(f.requests.length, 5);
});
