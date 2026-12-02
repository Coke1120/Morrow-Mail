"use strict";

// Run with Electron. --baseline PATH measures the same fixtures on unchanged dev.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { app, BrowserWindow, ipcMain, session, shell } = require("electron");
const { createReaderHost, CHANNELS } = require("../host/reader-window");

const baseline = process.argv.indexOf("--baseline");
const root = path.resolve(baseline < 0 ? path.join(__dirname, "..") : process.argv[baseline + 1]);
const html = path.join(root, "renderer/index.html");
const preload = path.join(root, "renderer/preload.js");
const temp = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-quote-fold-"));
app.setPath("userData", temp);
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");

const visibleUrl = "https://club.example.invalid/confirmation";
const quotedUrl = "https://supplier.example.invalid/earlier";
const defaults = { accountId: "office", folderId: "INBOX", bodyEpoch: 0, bodyVersion: 1,
  date: "2026-12-01T05:00:00Z", from: "Coordinator <sender@example.invalid>", unread: false,
  bodyComplete: true, bodyWarning: "", encodingWarning: "", textBody: null, htmlBody: null };
const previousMessages = Array.from({ length: 6 }, (_, n) => "Previous message " + (n + 1) + ". ".repeat(30).trimEnd());
const supplier = { ...defaults, id: "supplier", subject: "Supplier update",
  htmlBody: '<p>New supplier note. <a href="' + visibleUrl + '">Confirmation</a></p>'
    + '<blockquote style="display:none"><p>Invisible preheader</p></blockquote>'
    + '<blockquote><p>Earlier promise: first docket.</p>'
    + previousMessages.map(text => "<p>" + text + "</p>").join("")
    + '<p><a href="' + quotedUrl + '">Earlier details</a></p></blockquote>'
    + '<p>New date agreed for Friday.</p>'
    + '<blockquote><p>Earlier promise: second docket.</p></blockquote><p>Thanks, Supply Desk.</p>' };
const volunteer = { ...defaults, id: "volunteer", subject: "Volunteer inline answers",
  textBody: "New run sheet.\r\n> Earlier promise: open the hall?\r\n>> Bring spare keys?\r\nYes, I have the keys.\r\n"
    + "> Earlier promise: set up the tables?\r\nI can set up at four.\r\n\r\n"
    + "    > This is an indented command example\r\n\r\n>20 chairs available\r\n---------- Forwarded message ----------\r\n"
    + "Unmarked forwarded content.\r\n-- \r\n> Volunteer Desk" };
const fixtures = [supplier, volunteer];
const messages = fixtures.concat(Array.from({ length: 148 }, (_, n) =>
  ({ ...defaults, id: "row-" + n, subject: "List fixture " + n, textBody: "Ordinary email without quotes." })));
const account = { id: "office", email: "office@example.invalid", bodyEpoch: 0, platform: "imap",
  folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } };
const ok = data => ({ success: true, data });
const run = (win, code) => win.webContents.executeJavaScript(code);
const query = selector => "document.querySelector(" + JSON.stringify(selector) + ")";
const body = query("#reader .body");
const detail = n => "#reader .body .reader-quote-fold:nth-of-type(" + n + ")";
const labels = "document.querySelectorAll('#reader .reader-quote-label')";
const findInput = query(".reader-find input");
const findStatus = query(".reader-find [role=status]");
const links = query("#reader-links-dialog");
const linkTrigger = query(".reader-links-trigger");

async function until(win, check, label) {
  const deadline = Date.now() + 7000;
  while (Date.now() < deadline) {
    if (await run(win, "Boolean(" + check + ")")) return;
    await new Promise(resolve => setTimeout(resolve, 25));
  }
  throw new Error("Timed out: " + label);
}

async function driver(win) {
  const client = win.webContents.debugger;
  if (!client.isAttached()) {
    client.attach("1.3");
    await client.sendCommand("Emulation.setFocusEmulationEnabled", { enabled: true });
  }
  return client;
}

async function key(win, name, modifiers = 0) {
  const spec = { Enter: ["Enter", 13, "\r"], Space: [" ", 32, " "], Escape: ["Escape", 27], F10: ["F10", 121] }[name];
  const [key, windowsVirtualKeyCode, text] = spec;
  const client = await driver(win);
  const input = { key, code: name, windowsVirtualKeyCode, modifiers };
  await client.sendCommand("Input.dispatchKeyEvent", { type: "keyDown", ...input, ...(text && { text }) });
  await client.sendCommand("Input.dispatchKeyEvent", { type: "keyUp", ...input });
}

async function expectExpanded(win, index, expanded) {
  const client = await driver(win);
  const { root: dom } = await client.sendCommand("DOM.getDocument");
  const { nodeId } = await client.sendCommand("DOM.querySelector", { nodeId: dom.nodeId, selector: detail(index) + " > summary" });
  const { nodes } = await client.sendCommand("Accessibility.queryAXTree", { nodeId, accessibleName: "Quoted text" });
  assert.equal(nodes[0]?.properties?.find(value => value.name === "expanded")?.value.value, expanded, "Disclosure exposes expanded state");
}

async function fold(win, index, expanded, by) {
  const label = labels + "[" + (index - 1) + "]";
  await run(win, label + ".focus()");
  await key(win, by);
  await until(win, label + ".parentElement.open === " + expanded, "keyboard disclosure");
  assert.equal(await run(win, "document.activeElement === " + label), true, "Disclosure keeps focus");
  await expectExpanded(win, index, expanded);
}

async function inspect(win, addresses, openCalls, checkActions) {
  if (await run(win, '!!document.getElementById("compact-reader-view-open")')) {
    await run(win, 'document.getElementById("compact-reader-view-open").click()');
    await until(win, 'document.getElementById("compact-reader-view-open").getAttribute("aria-expanded") === "true"', "open View");
  }
  await run(win, linkTrigger + ".focus()");
  await key(win, "Enter");
  await until(win, links + "?.open", "open link inspection");
  assert.deepEqual(await run(win, "Array.from(" + links + ".querySelectorAll('li code'), item => item.textContent)"), addresses);
  if (checkActions) {
    await run(win, "window.quoteCopied = []; Object.defineProperty(navigator.clipboard, 'writeText', "
      + "{ configurable: true, value: async address => window.quoteCopied.push(address) });");
    await run(win, links + ".querySelector('[aria-label=\"Copy link 2\"]').focus()");
    await key(win, "Enter");
    await until(win, "window.quoteCopied.length === 1", "copy restored quoted link");
    assert.deepEqual(await run(win, "window.quoteCopied"), [quotedUrl]);
    await run(win, links + ".querySelector('[aria-label=\"Open link 2\"]').focus()");
    await key(win, "Enter");
    const deadline = Date.now() + 1500;
    while (!openCalls.length && Date.now() < deadline) await new Promise(resolve => setTimeout(resolve, 15));
    assert.deepEqual(openCalls.splice(0), [quotedUrl]);
  }
  await key(win, "Escape");
  await until(win, "!" + links + ' && document.activeElement === (document.getElementById("compact-reader-view-open") || '
    + linkTrigger + ")", "link inspection restores focus");
}

async function verifySelectedReply(win, email, composeSeeds, expanded) {
  const { start, end, selected, quote } = email.htmlBody
    ? {
      start: "New supplier note.", end: "New date agreed", selected: "supplier note. Confirmation",
      quote: ["Earlier promise: first docket.", ...previousMessages, "Earlier details"],
    }
    : {
      start: "New run sheet.", end: "Yes, I have", selected: "run sheet.",
      quote: ["> Earlier promise: open the hall?", ">> Bring spare keys?"],
    };
  const expected = [selected, ...(expanded ? quote : []), end].join(" ");
  await run(win, `(() => {
    const root = ${body};
    root.focus({ preventScroll: true });
    const paragraphs = Array.from(root.querySelectorAll(":scope > p"));
    const start = paragraphs.find(node => node.textContent.startsWith(${JSON.stringify(start)})).firstChild;
    const end = paragraphs.find(node => node.textContent.startsWith(${JSON.stringify(end)})).firstChild;
    getSelection().setBaseAndExtent(start, 4, end, ${end.length});
    // Flush queued scroll events before opening a menu that dismisses on scroll.
    return new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  })()`);
  assert.equal(await run(win, `document.activeElement === ${body}`), true, "Message body owns the context-menu shortcut");
  await key(win, "F10", 8); // Shift+F10 opens the Reader's native keyboard context route.
  const item = `Array.from(document.querySelectorAll("#organize-menu [role=menuitem]"))
    .find(node => node.textContent === "Reply quoting selection")`;
  await until(win, `${item} && !document.querySelector("#organize-menu").hidden`, "selected Reply action").catch(async error => {
    const evidence = await run(win, `({ selected: String(getSelection()), active: document.activeElement?.className,
      menu: document.querySelector("#organize-menu")?.textContent, hidden: document.querySelector("#organize-menu")?.hidden,
      focused: document.hasFocus(), dialogs: Array.from(document.querySelectorAll("dialog[open]"), item => item.id) })`);
    throw new Error(error.message + " " + JSON.stringify(evidence));
  });
  await run(win, `${item}.focus()`);
  await key(win, "Enter");
  const deadline = Date.now() + 1500;
  while (!composeSeeds.length && Date.now() < deadline) await new Promise(resolve => setTimeout(resolve, 15));
  assert.equal(composeSeeds.length, 1, "Reply opens exactly one compose window");
  const [seed] = composeSeeds.splice(0);
  assert.equal(seed.sourceMessageId, email.id);
  assert.equal(seed.selectedReplyQuote.replace(/\s+/g, " ").trim(), expected,
    "Reply quotes only the selected visible mail text with the quote " + (expanded ? "expanded" : "folded"));
  assert.equal(seed.quote, seed.selectedReplyQuote);
  await run(win, "getSelection().removeAllRanges()");
}

async function verify(win, email, openCalls, composeSeeds) {
  await until(win, body + " && state.email.id === " + JSON.stringify(email.id) + " && !document.querySelector('dialog[open]')", email.subject);
  assert.equal(await run(win, labels + ".length"), 2);
  assert.equal(await run(win, "Array.from(" + labels + ").every(label => !label.parentElement.open)"), true, "Both quotes start folded");
  await expectExpanded(win, 1, false);
  await expectExpanded(win, 2, false);
  if (email.htmlBody) assert.equal(await run(win, query("blockquote[style*='none']") + ".parentElement.matches('details')"), false);

  await run(win, "Array.from(document.querySelectorAll('#reader button')).find(button => button.textContent === 'Find in this email').click()");
  const search = text => run(win, findInput + ".value = " + JSON.stringify(text) + "; " + findInput + ".dispatchEvent(new Event('input'))");
  await search("Quoted text");
  assert.equal(await run(win, findStatus + ".textContent"), "No matches", "Find skips disclosure labels");
  await search("earlier promise");
  assert.equal(await run(win, findStatus + ".textContent"), "No matches", "Find excludes quotes on first open");
  const afterFold = expected => until(win, findStatus + ".textContent === " + JSON.stringify(expected), "Find shows " + expected);
  const text = await run(win, body + ".innerText");
  for (const reply of email.htmlBody ? ["New supplier note.", "New date agreed for Friday.", "Thanks, Supply Desk."]
    : ["Yes, I have the keys.", "I can set up at four.", ">20 chairs available", "Unmarked forwarded content.",
      "> This is an indented command example", "> Volunteer Desk"]) assert(text.includes(reply), reply);
  assert(!text.includes("Earlier promise"), "Folded quotes are absent from visible text");
  assert.deepEqual(await run(win, "[state.email.textBody, state.email.htmlBody]"), [email.textBody, email.htmlBody]);
  assert.match(await run(win, "replyBody(state.email)"), /Earlier promise: (first docket|open the hall)/);
  assert.match(await run(win, "composeReplyQuoteMessage(state.email).textContent"), /Earlier promise: (second docket|set up the tables)/);
  await verifySelectedReply(win, email, composeSeeds, false);
  if (email.htmlBody) await inspect(win, [visibleUrl], openCalls, false);
  await fold(win, 1, true, "Space");
  await afterFold("1 of 1");
  assert.match(await run(win, "[...CSS.highlights.get('reader-find')][0].startContainer.textContent"), /first docket|open the hall/);
  await verifySelectedReply(win, email, composeSeeds, true);
  if (email.htmlBody) await inspect(win, [visibleUrl, quotedUrl], openCalls, true);
  await fold(win, 2, true, "Enter");
  await afterFold("1 of 2");
  await fold(win, 1, false, "Enter");
  await afterFold("1 of 1");
  assert.match(await run(win, "[...CSS.highlights.get('reader-find')][0].startContainer.textContent"), /second docket|set up the tables/);
  await fold(win, 2, false, "Space");
  await afterFold("No matches");
}

async function measure(win) {
  return run(win, "(async () => {"
    + "const list = [], open = []; for (let i = 0; i < 60; i++) {"
    + "const t = performance.now(); renderList(); document.querySelector('#reader').getBoundingClientRect();"
    + "const listed = performance.now(); await openMessage(i % 3 === 0 ? 'supplier' : i % 3 === 1 ? 'volunteer' : 'row-0', false);"
    + "document.querySelector('#reader').getBoundingClientRect(); if (i >= 12) { list.push(listed - t); open.push(performance.now() - listed); }}"
    + "const summarize = xs => { xs.sort((a,b) => a-b); return { count: xs.length, p50Ms: +xs[23].toFixed(3), p95Ms: +xs[44].toFixed(3) }; };"
    + "return { list: summarize(list), open: summarize(open) }; })()");
}

app.whenReady().then(async () => {
  const requests = [], opened = [], composeSeeds = [];
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*", "ws://*/*", "wss://*/*"] },
    (request, done) => { requests.push(request.url); done({ cancel: true }); });
  shell.openExternal = async address => { opened.push(address); };
  const reader = createReaderHost({ htmlFile: html, preloadFile: preload, mode: "bundled" });
  reader.register();
  const channels = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  for (const channel of channels) {
    if (CHANNELS.includes(channel)) continue;
    ipcMain.handle(channel, (_, data) => {
      switch (channel) {
        case "app:getVersion": return "1.0.0";
        case "compose:open": composeSeeds.push(data); return ok({});
        case "config:getTheme": return "light";
        case "morrow:configGetMailView": return { layout: "right" };
        case "morrow:configGetChangelogSeen": return "1.0.0";
        case "morrow:configGetOnboarding": return { status: "existing" };
        case "mail:listAccounts": return ok([account]);
        case "mail:openEmail": return ok({ email: messages.find(email => email.id === data.emailId) });
        case "mail:listFromCache":
        case "mail:listFromNetwork": return ok({ emails: messages, total: messages.length, initialSyncDone: true });
        case "mail:listSnoozed": return ok({ records: [] });
        default: return ok([]);
      }
    });
  }
  const main = new BrowserWindow({ show: false, width: 1080, height: 800,
    webPreferences: { preload, contextIsolation: true, sandbox: true, backgroundThrottling: false } });
  main.webContents.setWindowOpenHandler(({ url }) => { opened.push(url); return { action: "deny" }; });
  await main.loadFile(html);
  await until(main, "notificationShellReady", "shell boot");
  await run(main, "showMail()");
  await until(main, "state.emails.length === 150", "mailbox list");
  console.log(JSON.stringify({ version: baseline < 0 ? "candidate" : "baseline", ...await measure(main) }));
  if (baseline < 0) {
    for (const email of fixtures) {
      await run(main, "openMessage(" + JSON.stringify(email.id) + ", false)");
      await verify(main, email, opened, composeSeeds);
      const { id } = reader.open({ accountId: email.accountId, messageId: email.id });
      const detached = reader.records.get(id).win;
      await verify(detached, email, opened, composeSeeds);
      detached.destroy();
    }
    await run(main, 'openMessage("row-0", false)');
    assert.equal(await run(main, labels + ".length"), 0);
    await run(main, "showFeatures()");
    const features = await run(main, query("#features-catalog") + ".textContent");
    assert.match(features, /Fold quoted history in the Reader/);
    assert.match(features, /quotes start folded in the main and detached Readers/);
    assert.deepEqual(opened, []);
    console.log("reader-quote-fold-electron-ok: HTML and plain, main and detached, initially folded, keyboard/AX, Find, Links, folded/expanded selected Reply and whole-message Reply");
  }
  assert.deepEqual(requests, []);
}).then(() => finish(0), error => {
  console.error(error.stack || error);
  finish(1);
});

function finish(status) {
  for (const win of BrowserWindow.getAllWindows()) win.destroy();
  fs.rmSync(temp, { recursive: true, force: true });
  app.exit(status);
}
