"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const translate = require("../host/translate");
const language = require("../shared/translate-lang");
const { applyTranslateEvent } = require("../host/translate-window");
const { createComposeTranslation } = require("../host/compose-translation");
const { installComposeEditingMenu } = require("../host/compose-editing-menu");
const { summaryInput, validateSummary } = require("../host/message-summary");
const { htmlToPlain } = require("../host/mail/text-encoding");

const root = path.join(__dirname, "..");
const source = file => fs.readFileSync(path.join(root, file), "utf8");
const units = text => Array.from({ length: text.length }, (_, index) => text.charCodeAt(index));
const encodedPiece = piece => ({ ...piece, text: units(piece.text) });
const outcome = run => {
  try { return run(); } catch (error) { return { error: error.code || error.message }; }
};
const result = row => row.ok ? null : { error: row.message };

function draftHost(rules) {
  const module = { exports: {} };
  vm.runInNewContext(source("host/draft-write.js"), {
    module,
    require(name) {
      if (name === "./brain") return { writingBrief: () => rules };
      if (name === "electron" || name === "./openai-client") return {};
      throw new Error(`Unexpected draft dependency ${name}`);
    },
  });
  return module.exports;
}

async function selectionHost(params, output) {
  let messages;
  const service = createComposeTranslation({
    status: () => ({ ready: true, token: "synthetic" }),
    complete(request) { messages = request; return output; },
  });
  const owner = {};
  const prepare = await service.answer(owner, { action: "prepare", ...params });
  if (!prepare.ok) return { selection: result(prepare) };
  const translated = await service.answer(owner, { action: "translate", token: prepare.token }, () => true);
  assert.equal(messages[1].content, params.text);
  // The actual system prompt identifies how the host resolved both aliases.
  const available = language.CODES.filter(code => messages[0].content.includes(`into ${language.instruction(code)}.`));
  assert.equal(available.length, 1);
  const source = messages[0].content.includes("from the source language into") ? "auto"
    : language.CODES.find(code => messages[0].content.includes(`from ${language.instruction(code)} into`));
  assert.ok(source);
  return { selection: { source, target: available[0] }, output: result(translated) };
}

const methods = ["undo", "redo", "cut", "copy", "paste", "pasteAndMatchStyle", "selectAll"];
const menuLabels = ["Undo", "Redo", "Cut", "Copy", "Paste", "Paste and match style", "Select all"];
async function nativeMenu({ context, target, freshness, options, aliveAfterCapture, mouse, editFlags }) {
  const htmlFile = path.join(root, "renderer/index.html");
  const composeURL = "morrow://local/index.html?role=compose";
  let url = context.composePage ? composeURL : "https://fixture.invalid/index.html?role=compose";
  const node = {
    id: target.field, disabled: target.disabled, readOnly: target.readOnly,
    isContentEditable: target.contentEditable, isConnected: true, value: "Wrod", innerHTML: "Wrod",
    closest(selector) { return selector === "#compose" ? { open: target.composeOpen } : this; },
  };
  const compose = { draftWrite: { pending: target.busy }, composeSession: 1 };
  const clicks = [], handlers = {};
  const renderer = vm.createContext({
    state: compose,
    document: { activeElement: target.focused ? node : {}, elementFromPoint: () => node },
    window: { morrowComposeTranslation: {
      capture: () => options.translation,
      open: () => clicks.push(["translate"]),
    } },
    setTimeout: () => 1, clearTimeout() {},
  });
  const frame = {};
  const contents = {
    mainFrame: frame,
    getURL: () => url,
    isDestroyed: () => false,
    on: (name, callback) => { handlers[name] = callback; },
    async executeJavaScript(code) {
      const value = vm.runInContext(code, renderer);
      if ((code.startsWith("(function captureTarget") && !aliveAfterCapture)
          || (code.startsWith("(function targetCurrent") && !freshness.aliveAfter)) url += "&changed";
      return value;
    },
  };
  if (options.replaceMisspelling) contents.replaceMisspelling = word => clicks.push(["suggestion", word]);
  for (const method of options.methods) contents[method] = () => clicks.push(["edit", method]);
  const win = { webContents: contents, isDestroyed: () => false };
  let prevented = false, menu;
  installComposeEditingMenu(win, {
    htmlFile,
    Menu: { buildFromTemplate(items) { return { popup() { menu = items; } }; } },
  });
  await handlers["context-menu"]({ preventDefault() { prevented = true; } }, {
    isEditable: context.editable, formControlType: context.password ? "input-password" : "input-text",
    frame: context.mainFrame ? frame : {}, menuSourceType: mouse ? "mouse" : "keyboard", x: 5, y: 5,
    spellcheckEnabled: options.spellcheck, misspelledWord: options.misspelled ? "Wrod" : "",
    dictionarySuggestions: options.suggestions, editFlags,
  });
  if (!menu) return { prevented, opened: false, current: false, items: [] };
  const items = menu.map(({ label, type, enabled, accelerator }) => {
    if (type === "separator") return { type };
    if (label === "No spelling suggestions") {
      assert.equal(enabled, false);
      return { type: "noSuggestions" };
    }
    if (label === "Translate selection…") return { type: "translate" };
    const index = menuLabels.indexOf(label);
    if (index !== -1) return { type: "edit", label, method: methods[index], accelerator: accelerator ?? null, enabled };
    return { type: "suggestion", label, word: label.replace(/&&/g, "&") };
  });
  if (!freshness.aliveBefore) handlers["did-start-navigation"]();
  if (!freshness.sameSequence) vm.runInContext("globalThis[Symbol.for('morrow.compose.editing-target')].sequence++", renderer);
  node.isConnected = freshness.connected;
  if (!freshness.sameContext) compose.composeSession++;
  if (!freshness.sameText) node.value = node.innerHTML = "new typing";
  const index = menu.findIndex(item => item.click && item.enabled !== false);
  assert.ok(index >= 0, "opened menu fixture requires a clickable item");
  await menu[index].click();
  const selected = items[index];
  if (clicks.length) assert.deepEqual(clicks, [[selected.type, ...[selected.word ?? selected.method].filter(Boolean)]]);
  return { prevented, opened: true, current: clicks.length > 0, items };
}

async function main() {
  const requests = [], expected = [];
  const compare = (request, value) => { requests.push(request); expected.push(value); };
  for (const value of [
    ...language.CODES, "zh-tw", "zh-hk", "ZH-HK", "zh-hans", "zh-CN", "繁体中文", "繁體中文", "Chinese",
    "\uFEFF TRADITIONAL\u3000 \u00A0CHINESE\u2028", "\u2003Simplified\tChinese", "English", "SPANISH", "French",
    "German", "JaPaNeSe", "İnglish", "ＪＡ", "\u0085EN", "", "true", "false", "null", "undefined", "auto", null, 123, {},
  ]) {
    for (const loose of [false, true]) {
      compare({ op: "language", value, loose }, outcome(() => ({
        code: language.cast(value, loose), label: language.label(value), instruction: language.instruction(value),
      })));
    }
  }

  for (const [text, limit] of [
    ["", 1], ["🌔", 1], ["\n\nX", 1], ["\n\nX", 1.9], ["a🌔z", -4], ["A🌔", 0],
    ["ab cdef\ngh ijk", 10], ["abcdefgh\n\nijk lmnop", 15], ["a\nbcdefghijk", 8],
    ["x".repeat(1599) + "🌔字", undefined], ["🌔\n \uD800!", 2],
  ]) {
    compare({ op: "split", text: units(text), limit }, translate.splitSegment(text, limit).map(units));
  }
  for (const nodes of [[], [
    { node_id: "x#odd", text: "x".repeat(1599) + "🌔" },
    { node_id: "", text: "ignored" }, { node_id: "empty", text: "" },
    { node_id: "漢", text: "y".repeat(1599) },
    { node_id: "second", text: "z".repeat(1600) },
    { node_id: "x#odd", text: "last" },
  ]]) {
    const { pieces, batches } = translate.planTranslate(nodes);
    compare({ op: "plan", nodes }, { pieces: pieces.map(encodedPiece), batches: batches.map(batch => batch.map(encodedPiece)) });
  }

  const reqId = "current";
  const events = [
    { reqId, nodeId: "10", translatedText: "ten", status: "success" },
    { reqId, nodeId: "b", translatedText: "字🌔", status: "success" },
    { reqId, nodeId: "2", translatedText: "two", status: "success" },
    { reqId: "older", nodeId: "2", translatedText: "ignored", status: "success" },
    { reqId, nodeId: "10", translatedText: "wrong", status: "error" },
    { reqId, nodeId: "other", translatedText: "", status: "success" },
    { reqId, nodeId: "b", translatedText: "updated", status: "success" },
    { reqId, nodeId: "01", translatedText: "leading zero", status: "success" },
  ].map(event => ({ ...event, type: "node" }));
  // The renderer emits n-prefixed IDs. Also test Object.keys order for integer IDs.
  for (const ids of [["b", "missing", "10", "2", "other"], []]) {
    const windowRecord = { reqId, nodeIds: ids };
    compare({ op: "assemble", reqId, ids, events: [] }, "");
    for (const [index, event] of events.entries()) {
      applyTranslateEvent(windowRecord, event);
      compare({ op: "assemble", reqId, ids, events: events.slice(0, index + 1) }, windowRecord.translated);
    }
  }

  for (const [text, source = "auto", target = "de"] of [
    ["", "auto"], ["\uFEFF\u3000 "], [44], [null], [[65]], ["\x00a"], ["x\x7f"], ["x\v"], ["a\n\t\rb"],
    ["🌔".repeat(1500)], ["🌔".repeat(1500) + "x"], ["x", "AUTO"], ["x", "auto "],
    ["x", "German"], ["x", "English"], ["x", "en", "not supported"], ["x", "繁体中文", "zh-HK"],
    ["x", 1, "ja"], ["x", "auto", "繁體中文"], ["\u0085"],
  ]) {
    const params = { text, source, target };
    compare({ op: "selection", ...params }, (await selectionHost(params, "ok")).selection);
  }
  for (const text of ["", "\uFEFF ", 1, [65], null, " translated ", "x\x00", "🌔".repeat(4000), "🌔".repeat(4000) + "x"]) {
    compare({ op: "output", text }, (await selectionHost({ text: "synthetic", source: "auto", target: "ja" }, text)).output);
  }

  const context = { editable: true, password: false, mainFrame: true, composePage: true };
  const target = { field: "compose-subject", composeOpen: true, focused: true, disabled: false, readOnly: false,
    contentEditable: false, busy: false };
  const freshness = { aliveBefore: true, aliveAfter: true, sameSequence: true, connected: true, sameContext: true, sameText: true };
  const menuOptions = { translation: false, spellcheck: true, misspelled: true, replaceMisspelling: true,
    methods, suggestions: ["A&B", "A&B", "", 1, null, "\x00bad", "bad\x7f", "x\n", "🌔".repeat(61), "🌔".repeat(60),
      ...Array.from({ length: 10 }, (_, index) => `word${index}`)] };
  const editFlags = { canUndo: true, canRedo: false, canCut: true, canCopy: 1, canPaste: true, canSelectAll: "true" };
  for (const change of [
    {}, { mouse: true },
    ...Object.keys(context).map(key => ({ context: { [key]: !context[key] } })),
    ...["composeOpen", "focused", "disabled", "readOnly", "busy"].map(key => ({ target: { [key]: !target[key] } })),
    ...["compose-to", "compose-cc", "compose-bcc", "ai-prompt", "ai-key", "compose-editor"].map(field => ({ target: { field } })),
    ...Object.keys(freshness).map(key => ({ freshness: { [key]: false } })),
    { aliveAfterCapture: false }, { options: { suggestions: [] } }, { options: { misspelled: false } },
    { options: { spellcheck: false } }, { options: { replaceMisspelling: false, methods: ["undo", "pasteAndMatchStyle"] } },
    { target: { field: "compose-editor", contentEditable: true }, options: { translation: true, spellcheck: false } },
  ]) {
    const params = {
      op: "menu", context: { ...context, ...change.context }, target: { ...target, ...change.target },
      freshness: { ...freshness, ...change.freshness }, aliveAfterCapture: change.aliveAfterCapture ?? true,
      options: { ...menuOptions, ...change.options, enabledFlags: Object.keys(editFlags).filter(flag => editFlags[flag] === true) },
    };
    const observed = await nativeMenu({ ...params, mouse: change.mouse, editFlags });
    params.options.suggestions = params.options.suggestions.map(word => typeof word === "string" ? word : null);
    compare(params, observed);
  }

  const baseMail = { from: "fixture@example.invalid", subject: "Fixture", date: "2026-12-05", bodyComplete: true };
  for (const extra of [
    { textBody: "", snippet: "Header only" },
    { textBody: "\uFEFF字🌔 Notes\n", htmlBody: "<p>Unused</p>" },
    { textBody: " \n", htmlBody: "<script>omit</script><p>HTML &amp; text</p>", bodyWarning: "partial" },
    { textBody: ('🌔 a\\ "字"\n' + "x".repeat(410)).repeat(83), subject: "x".repeat(999) + "🌔" },
    { textBody: "🌔".repeat(32_000) }, { textBody: "🌔".repeat(32_001) },
    { textBody: "\\".repeat(120_000), from: '"'.repeat(1000), subject: "\\".repeat(1000) },
  ]) {
    const mail = { ...baseMail, ...extra };
    compare({ op: "summaryInput", mail: { ...mail, plainHtmlBody: htmlToPlain(mail.htmlBody) } }, outcome(() => summaryInput(mail)));
  }

  const exact = { mainPoint: "🌔".repeat(250), bullets: Array(5).fill("🌔".repeat(247)) };
  const pad = 6000 - Buffer.byteLength(JSON.stringify(exact));
  exact.bullets[0] += "x".repeat(pad);
  assert.equal(Buffer.byteLength(JSON.stringify(exact)), 6000);
  for (const [value, final = true] of [
    [exact], [{ ...exact, mainPoint: exact.mainPoint + "x" }], [null], [[]], [{ mainPoint: "", bullets: [] }],
    [{ mainPoint: " \u3000Actual 🌔 ", bullets: [" a\tb "] }], [{ mainPoint: "x", bullets: [3] }],
    [{ mainPoint: "🌔".repeat(361), bullets: [] }], [{ mainPoint: "x", bullets: ["bad\ncontrol"] }],
    [{ mainPoint: "x", bullets: Array(7).fill("part") }], [{ mainPoint: "x", bullets: Array(8).fill("part") }, false],
    [{ mainPoint: "x", bullets: [], extra: null }],
  ]) {
    compare({ op: "summaryValidate", value, final }, outcome(() => validateSummary(value, final)));
  }

  const app = source("renderer/app.js");
  const gate = vm.runInNewContext(`(${app.slice(app.indexOf("function draftBlockReason("), app.indexOf("function draftInstruction("))})`);
  const history = [{ role: "assistant", content: "字 🌔\t", nested: JSON.parse('{"z":0,"10":true,"2":null,"01":"x","a":1}') },
    [0, -0, 1.01, 1e-6, -1e-7, 1e20, 1e21, 1.7976931348623157e308, 5e-324, 1000000000000000100]];
  for (const body of [
    {}, { user_prompt: "synthetic" }, { mode: "rewrite", user_prompt: "shorter", subject: "Hi", existing_draft_content: "Hi 🌔" },
    { mode: "continue", user_selection_text: "選", text_before_cursor: "Before", text_after_cursor: "After", chat_history: history },
    { mode: "custom", chat_history: [{ emoji: "a" + "🌔".repeat(1200) }], original_email: { from: "fixture", snippet: "hello" } },
    { mode: "reply", email: { subject: "s", from: "fixture", text_body: "snake", textBody: "camel", snippet: "last" },
      originalEmail: { subject: "wrong" }, original_email: { subject: "also wrong" } },
    { mode: "reply", email: null, originalEmail: { text_body: "", textBody: "camel", snippet: "last" } },
    { mode: "reply", original_email: { snippet: "fallback" } },
    { mode: "reply", user_prompt: "Requires a source" },
    { mode: "custom", user_prompt: "\uFEFF ", existing_draft_content: "Needs a prompt" },
    { mode: "continue", existing_draft_content: "\u3000 " },
    { mode: "custom", email: {}, originalEmail: { text_body: "ignored" } },
    { mode: "rewrite", email: { textBody: "not used", snippet: "", text_body: "fallback", subject: '"𠮷"' } },
    { mode: "reply", email: { text_body: "🌔".repeat(10_000) } },
    { mode: "rewrite", email: { snippet: "🌔".repeat(1100) } },
    { mode: "reply", user_prompt: "a".repeat(13_974) + "🌔", email: {} },
    { mode: "custom", user_prompt: "a".repeat(7973) + "🌔z" },
    { existing_draft_content: "a".repeat(3999) + "🌔", text_before_cursor: "b".repeat(1999) + "🌔" },
    { text_after_cursor: "c".repeat(1999) + "🌔" }, { mode: null, user_prompt: "", email: null, chat_history: [] },
  ]) {
    const rules = body.mode === "reply" ? "Use plain prose.\nKeep names." : "";
    const old = draftHost(rules).draftRequest(body);
    compare({ op: "draft", reqId: "dw-fixture", body, rules }, { system: old.system, user: units(old.user) });
    compare({ op: "draftBlock", body }, gate(body.mode, body.user_prompt, body.existing_draft_content,
      body.email || body.originalEmail || body.original_email));
  }

  for (const text of ["", 'Hi <Ada> &\n\r🌔 "quote"', "\uD83C<&\n", "\uDF14"]) {
    compare({ op: "escape", text: units(text) }, units(draftHost("").escapeHtml(text).replace(/\n/g, "<br>")));
  }

  const parityCount = requests.length;
  // New input validation. The old draft host coerces these payloads.
  for (const body of [
    null, "", [], { mode: "unknown" }, { mode: 1 }, { user_prompt: 4 }, { text_after_cursor: {} },
    { email: [] }, { email: { from: {} } }, { chat_history: {} }, { unknown: true },
  ]) {
    compare({ op: "draft", reqId: "dw-fixture", body, rules: "" }, { error: "invalid-draft-body" });
  }
  compare({ op: "draft", reqId: 19, body: {}, rules: "" }, { error: "invalid-draft-request" });
  compare({ op: "draft", reqId: "", body: {}, rules: "" }, { error: "Missing reqId" });

  const manifest = path.join(root, "rust/compose-assist/Cargo.toml");
  const args = ["run", "--locked", "--quiet", "--manifest-path", manifest, "--example", "parity"];
  const options = { input: JSON.stringify(requests), encoding: "utf8", maxBuffer: 16 * 1024 * 1024, timeout: 120_000 };
  let rust = spawnSync(process.env.CARGO || "cargo", [...args, "--offline"], options);
  if (/using offline mode|attempting to make an HTTP request, but --offline/.test(rust.stderr ?? "")) {
    rust = spawnSync(process.env.CARGO || "cargo", args, options);
  }
  if (rust.error) throw rust.error;
  assert.equal(rust.status, 0, rust.stderr);
  const outputs = JSON.parse(rust.stdout);
  assert.equal(outputs.length, expected.length);
  for (const [index, actual] of outputs.entries()) {
    assert.deepEqual(actual, expected[index], `${requests[index].op} fixture ${index + 1}`);
  }
  console.log(`Matched ${parityCount} host/renderer fixtures and ${outputs.length - parityCount} draft boundary checks.`);
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
