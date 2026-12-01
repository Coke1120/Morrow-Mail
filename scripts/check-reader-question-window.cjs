"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const { app, BrowserWindow, ipcMain, session } = require("electron");
const { createReaderHost, CHANNELS: readerChannels } = require("../host/reader-window");
const questions = require("../host/reader-question");
const ai = require("../host/ai-config");

const profile = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-reader-question-"));
app.setPath("userData", profile);
Object.assign(process.env, { MORROW_AI_CONFIG_DIR: profile, MORROW_USER_DATA: profile, MORROW_MAIL_DIR: profile,
  MORROW_MAIL_SECRETS: "memory" });
for (const key of ["MORROW_AI_BASE_URL", "MORROW_AI_MODEL", "MORROW_AI_API_KEY", "XAI_API_KEY"]) delete process.env[key];
app.disableHardwareAcceleration();
app.on("window-all-closed", () => {});

const account = { id: "fixture-office", email: "office@example.invalid", bodyEpoch: 0,
  platform: "imap", folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } };
const deadline = "付款期限是 12 月 18 日下午五時。";
const mail = { id: "invoice", accountId: account.id, bodyEpoch: 0, folderId: "INBOX", bodyComplete: true,
  subject: "Invoice update", from: "Billing <billing@example.invalid>", to: [account.email],
  htmlBody: "<p>修訂條款</p><p>付款期限是 <strong>12 月 18 日</strong>下午五時。</p><blockquote>舊期限是 12 月 15 日。</blockquote>" };
const second = { ...mail, id: "other", htmlBody: "<p>Another message.</p>" };
const incomplete = { ...mail, id: "partial", bodyComplete: false };
const pairs = [
  { id: "concert", question: "Which entrance can I use at 17:45?", answer: "After 17:40 use the Market Lane side entrance.",
    quotes: ["After 17:40 use the Market Lane side entrance."], distractor: "Early arrivals use the main doors." },
  { id: "recital", question: "Where can I enter at 19:50?", answer: "After 19:45 use the Elm Street entrance.",
    quotes: ["After 19:45 use the Elm Street entrance."], distractor: "The east doors welcome early arrivals." },
  { id: "proof", question: "Can an invited guest comment without editing?",
    answer: "After accepting, guests are Reviewers and may comment. Only Owners may edit.",
    quotes: ["Guests become Reviewers after accepting the invitation.", "Reviewers may comment. Only Owners may edit."],
    distractor: "The previous draft had unrestricted editing." },
  { id: "artwork", question: "Can an external guest leave notes without changing the artwork?",
    answer: "After accepting access, guests join as Readers. Readers may leave notes and only Designers may edit.",
    quotes: ["External guests join as Readers after accepting access.", "Readers may leave notes. Only Designers may edit artwork."],
    distractor: "The pilot let external guests edit artwork." },
];
function pairedMail(pair, index) {
  const paragraphs = Array.from({ length: 25 }, (_, i) => "<p>Section " + (i + 1) + ". General information for participants.</p>");
  paragraphs[2] = "<blockquote>" + pair.distractor + "</blockquote>";
  pair.quotes.forEach((text, i) => { paragraphs[i ? 20 - index : 9 + index] = "<p>" + text + "</p>"; });
  return { ...mail, id: pair.id, subject: pair.id, htmlBody: paragraphs.join("") };
}
const messages = [mail, second, incomplete, ...pairs.map(pairedMail)];
const preloadFile = path.resolve(__dirname, "../renderer/preload.js");
const htmlFile = path.resolve(__dirname, "../renderer/index.html");
const ok = data => ({ success: true, data });
const evaluate = (win, expression) => win.webContents.executeJavaScript(expression, true);
const pause = () => new Promise(resolve => setTimeout(resolve, 25));
async function until(win, expression, label) {
  const end = Date.now() + 8000;
  while (Date.now() < end) {
    if (await evaluate(win, `Boolean(${expression})`)) return;
    await pause();
  }
  throw new Error("Timed out waiting for " + label);
}
const button = (label, selector = "#reader") => `Array.from(document.querySelectorAll(${JSON.stringify(selector + " button")})).find(b => b.textContent === ${JSON.stringify(label)})`;
const query = selector => `document.querySelector(${JSON.stringify(selector)})`;
const review = label => `${query(".reader-question")}?.textContent.includes(${JSON.stringify(label)})`;
const calls = [];
let modelReply;
let holdResponse;
const stub = http.createServer(async (req, res) => {
  let text = "";
  for await (const chunk of req) text += chunk;
  calls.push({ path: req.url, payload: JSON.parse(text) });
  if (holdResponse) await holdResponse;
  res.writeHead(200, { "Content-Type": "application/json" });
  res.end(JSON.stringify({ choices: [{ finish_reason: "stop", message: { content: JSON.stringify(modelReply) } }] }));
});

async function run() {
  await new Promise(resolve => stub.listen(0, "127.0.0.1", resolve));
  const baseUrl = "http://127.0.0.1:" + stub.address().port + "/v1";
  ai.saveConfig({ baseUrl, model: "reader-test-model", apiKey: "synthetic-fixture" });
  const outbound = [];
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*"] },
    (request, reply) => { outbound.push(request.url); reply({ cancel: true }); });
  let shell;
  const htmlUrl = require("node:url").pathToFileURL(htmlFile).href;
  const reader = createReaderHost({ mode: "bundled", htmlFile, preloadFile, isShellFrame: event =>
    event.sender === shell?.webContents && event.senderFrame === shell.webContents.mainFrame && event.senderFrame.url === htmlUrl });
  reader.register();
  questions.registerReaderQuestions({ ipcMain, run: work => work(), currentSource: reader.privateReaderSource,
    readMessage: params => messages.find(message => message.accountId === params.accountId && message.id === params.emailId) });
  ipcMain.handle("reader:clearLocalMessageLink", reader.clearShellLocalLink);
  const claimed = new Set([...readerChannels, ...questions.CHANNELS, "reader:clearLocalMessageLink"]);
  const prefs = { "config:getTheme": "light", "morrow:configGetAccent": "#193C34", "morrow:configGetComposeQuoteWidth": 420 };
  for (const [, channel] of fs.readFileSync(preloadFile, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)) {
    if (claimed.has(channel)) continue;
    claimed.add(channel);
    ipcMain.handle(channel, (event, params) => {
      if (channel === "mail:openEmail") {
        const reply = ok({ email: messages.find(message => message.id === params.emailId) });
        reader.observeOpen(event, params)?.(reply);
        return reply;
      }
      if (channel === "mail:listAccounts") return ok([account]);
      if (channel === "app:getVersion") return "1.0.0";
      return prefs[channel] ?? ok([]);
    });
  }
  async function open(message) {
    const { id } = reader.open({ accountId: message.accountId, messageId: message.id });
    const win = reader.records.get(id).win;
    await until(win, button("Ask about this email"), "Reader action");
    return win;
  }
  const win = await open(mail);
  await evaluate(win, `document.querySelector("#reader .body").dispatchEvent(new KeyboardEvent("keydown", {
    key: "f", ctrlKey: true, bubbles: true, cancelable: true }));`);
  await until(win, query(".reader-find input"), "local Find");
  await evaluate(win, `const findInput = document.querySelector(".reader-find input");
    findInput.value = "期限"; findInput.dispatchEvent(new Event("input"));`);
  assert.equal(await evaluate(win, query(".reader-find [role=status]") + ".textContent"), "1 of 2");
  await evaluate(win, `findInput.dispatchEvent(new KeyboardEvent("keydown", {key:"Escape", bubbles:true}));`);
  assert.equal(calls.length, 0);

  async function prepare() {
    await evaluate(win, button("Ask about this email") + ".click()");
    await until(win, review(baseUrl + "/chat/completions"), "saved destination");
    assert.ok(await evaluate(win, review("reader-test-model")));
    assert.ok(await evaluate(win, review(account.email)));
    assert.ok(await evaluate(win, review("Quoted message text")));
  }
  async function ask(reply) {
    modelReply = reply;
    await prepare();
    await evaluate(win, `(() => {
      const input = document.querySelector(".reader-question textarea");
      input.value = "付款期限？"; input.dispatchEvent(new Event("input")); ${button("Get answer")}.click();
    })()`);
    await until(win, query(".reader-question textarea") + "?.readOnly === false", "completed answer");
  }
  const close = () => evaluate(win, `Array.from(document.querySelectorAll(".reader-question button")).find(b => b.textContent === "Close").click()`);
  await ask({ status: "answered", answer: deadline, passages: [deadline] });
  await evaluate(win, button("Show in message") + ".click()");
  await until(win, 'CSS.highlights.has("reader-question-source")', "source highlight");
  assert.deepEqual(await evaluate(win, `(() => { const range = [...CSS.highlights.get("reader-question-source")][0];
    return [range.toString(), range.startContainer.parentElement === document.querySelector("#reader .body p:nth-child(2)")]; })()`), [deadline, true]);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].path, "/v1/chat/completions");
  assert.equal(calls[0].payload.model, "reader-test-model");
  const source = JSON.parse(calls[0].payload.messages[1].content);
  assert.deepEqual(Object.keys(source).sort(), ["question", "sections"]);
  assert.equal(source.question, "付款期限？");
  assert.deepEqual(source.sections, [{ quoted: false, text: "修訂條款 " + deadline }, { quoted: true, text: "舊期限是 12 月 15 日。" }]);
  await close();
  for (const reply of [{ status: "unsupported", answer: "", passages: [] },
    { status: "answered", answer: "Unsupported guess", passages: ["A different month"] }]) {
    await ask(reply);
    assert.ok(await evaluate(win, review("No supported answer in the reviewed text")));
    assert.equal(await evaluate(win, query(".reader-question h4")), null);
    await close();
  }

  for (const [index, pair] of pairs.entries()) {
    const times = {};
    for (const route of index % 2 ? ["ask", "read"] : ["read", "ask"]) {
      const sample = await open(messages.find(item => item.id === pair.id));
      await evaluate(sample, 'document.getElementById("reader").scrollTop = 0');
      const start = performance.now();
      let actions;
      if (route === "read") {
        // Direct reading baseline: inspect the visible page, advancing only when evidence is below it.
        actions = await evaluate(sample, `(() => {
          const pane = document.getElementById("reader");
          const missing = new Set(${JSON.stringify(pair.quotes)});
          for (let scrolls = 0; scrolls < 20; scrolls++) {
            const view = pane.getBoundingClientRect();
            for (const p of pane.querySelectorAll(".body p")) {
              const box = p.getBoundingClientRect();
              if (box.top >= view.top && box.bottom <= view.bottom) missing.delete(p.textContent);
            }
            if (!missing.size) return scrolls;
            pane.scrollTop += pane.clientHeight * 0.8;
          }
          throw new Error("Could not read the supporting text");
        })()`);
      } else {
        modelReply = { status: "answered", answer: pair.answer, passages: pair.quotes };
        await evaluate(sample, button("Ask about this email") + ".click()");
        await until(sample, review(baseUrl), "paired source review");
        await evaluate(sample, `(() => {
          document.querySelector(".reader-question summary").click();
          const input = document.querySelector(".reader-question textarea");
          input.value = ${JSON.stringify(pair.question)}; input.dispatchEvent(new Event("input"));
          ${button("Get answer")}.click();
        })()`);
        await until(sample, query(".reader-question h4"), "paired answer");
        assert.equal(await evaluate(sample, query(".reader-question h4 + p") + ".textContent"), pair.answer);
        for (const [i, quote] of pair.quotes.entries()) {
          await evaluate(sample, `[...document.querySelectorAll(".reader-question button")].filter(b => b.textContent === "Show in message")[${i}].click()`);
          await until(sample, `[...(CSS.highlights.get("reader-question-source") || [])][0]?.toString() === ${JSON.stringify(quote)}`, "paired source jump");
          assert.ok(await evaluate(sample, `(() => {
            const box = [...CSS.highlights.get("reader-question-source")][0].getBoundingClientRect();
            const pane = document.getElementById("reader").getBoundingClientRect();
            return box.top >= pane.top && box.bottom <= pane.bottom;
          })()`));
        }
        actions = 4 + pair.quotes.length; // Open, expand source, type, submit, then each jump.
      }
      times[route] = { ms: Number((performance.now() - start).toFixed(2)), actions };
      sample.destroy();
    }
    console.log("Paired synthetic walkthrough (automation + local stub):", pair.id, JSON.stringify(times));
  }

  await ask({ status: "conflicting", answer: "", passages: [deadline, "舊期限是 12 月 15 日。"] });
  assert.ok(await evaluate(win, review("conflicting instructions")));
  assert.equal(await evaluate(win, query(".reader-question h4")), null);
  assert.equal(await evaluate(win, 'document.querySelectorAll(".reader-question blockquote").length'), 2);
  await close();

  // Cancel a dispatched request, then release a late model result.
  let release;
  holdResponse = new Promise(resolve => { release = resolve; });
  const dispatched = calls.length;
  await prepare();
  await evaluate(win, `(() => {
    const field = document.querySelector(".reader-question textarea");
    field.value = "付款期限？"; field.dispatchEvent(new Event("input")); ${button("Get answer")}.click();
  })()`);
  try {
    const limit = Date.now() + 5000;
    while (calls.length === dispatched && Date.now() < limit) await pause();
    assert.equal(calls.length, dispatched + 1);
    await evaluate(win, button("Cancel", ".reader-question") + ".click()");
  } finally {
    release();
    holdResponse = null;
  }
  assert.equal(await evaluate(win, query(".reader-question")), null);
  assert.equal(await evaluate(win, 'CSS.highlights.has("reader-question-source")'), false);

  const before = calls.length;
  await prepare();
  ai.saveConfig({ baseUrl, model: "changed-model" });
  await until(win, 'document.querySelector(".reader-question") === null', "changed target retires review");
  const other = await open(second);
  assert.equal(await evaluate(other, `api.invoke("reader-question:prepare", { accountId: ${JSON.stringify(mail.accountId)},
    emailId:"invoice", bodyEpoch:0, format:"html", requestId:"cross-window" }).then(reply => reply.success)`), false);
  const partial = await open(incomplete);
  await evaluate(partial, button("Ask about this email") + ".click()");
  await until(partial, review("complete, readable downloaded message"), "incomplete message");
  assert.equal(await evaluate(partial, button("Get answer") + ".disabled"), true);
  assert.equal(calls.length, before);
  shell = new BrowserWindow({ width: 1200, height: 800, show: false, webPreferences: { preload: preloadFile, contextIsolation: true } });
  await shell.loadFile(htmlFile);
  await until(shell, "state.accounts.some(row => row.id === 'fixture-office')", "shell mailbox");
  await evaluate(shell, 'openMessage("invoice", false)');
  await until(shell, button("Ask about this email"), "shell Reader button");
  await evaluate(shell, button("Ask about this email") + ".click()");
  await until(shell, review("changed-model"), "shell source binding");
  await evaluate(shell, 'openMessage("other", false)');
  await until(shell, 'document.querySelector(".reader-question") === null && document.querySelector("#reader .body")?.textContent.includes("Another message")', "switch retires shell review");
  assert.equal(calls.length, before);
  await evaluate(shell, "showFeatures()");
  assert.ok(await evaluate(shell, 'document.querySelector("#features-catalog").textContent.includes("Ask about this email and find original text")'));
  assert.deepEqual(outbound, []);
  console.log("Reader window passed: keyboard Find, saved loopback model, exact payment-deadline jump, no answer, invalid evidence, changed target, window scope, incomplete mail, shell switching and Features.");
}
app.whenReady().then(run).then(() => finish(0), error => { console.error(error.stack || error); finish(1); });
function finish(code) {
  for (const win of BrowserWindow.getAllWindows()) win.destroy();
  stub.closeAllConnections();
  stub.close(() => { fs.rmSync(profile, { recursive: true, force: true }); app.exit(code); });
}
