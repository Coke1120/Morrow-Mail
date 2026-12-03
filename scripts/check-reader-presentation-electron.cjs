"use strict";

// Run with Electron against an isolated synthetic mailbox. --baseline PATH only times the unchanged renderer.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { app, BrowserWindow, ipcMain, session } = require("electron");
const { createReaderHost, CHANNELS } = require("../host/reader-window");

const baseline = process.argv.indexOf("--baseline");
const root = baseline < 0 ? path.join(__dirname, "..") : path.resolve(process.argv[baseline + 1]);
const html = path.join(root, "renderer/index.html");
const preload = path.join(root, "renderer/preload.js");
const temp = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-reader-presentation-"));
app.setPath("userData", temp);
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");

const account = {
  id: "test", email: "reader@example.invalid", bodyEpoch: 0, platform: "imap",
  folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] },
};
const message = {
  accountId: account.id, folderId: "INBOX", bodyEpoch: 0, bodyVersion: 1, bodyComplete: true,
  date: "2026-12-01T05:00:00Z", from: "Coordinator <sender@example.invalid>", unread: false,
};
const prose = "Read the cancellation terms carefully before the deadline. ".repeat(14).trimEnd();
const command = "configure --package " + "package-with-very-long-machine-specific-identifier-".repeat(31);
const htmlMail = {
  ...message, id: "receipt", subject: "Ticket receipt and change link",
  htmlBody: `<div style="background:#fafafa !important"><p class="terms">${prose}
    <span style="color:#ddd !important;opacity:.12 !important"><small style="color:#eee;opacity:.5">Cancellation fee applies</small></span>
    <a href="https://tickets.example.invalid/change" style="color:#eee !important"><span style="color:#eee !important">Change ticket</span></a>
    </p></div><table width="1300" bgcolor="#eee"><thead><tr><th>Status</th><th>Seats</th></tr></thead>
    <tbody><tr><td>Confirmed</td><td>Two</td></tr></tbody></table>
    <pre>${command}</pre><blockquote><p>Previous booking terms</p></blockquote>
    <span style="opacity:.4">Ticket logo
    <img style="opacity:.5" src="data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jHioAAAAASUVORK5CYII=" alt="Ticket logo"></span>
    <span class="transparent" style="opacity:0 !important"><span style="opacity:.12">Hidden preheader</span></span>
    <span class="display-hidden" style="display:none !important;opacity:.12">Hidden routing note</span>
    <img src="https://tickets.example.invalid/pixel.png" alt="Remote logo">`,
};
const plainMail = {
  ...message, id: "guide", subject: "Installation guide",
  textBody: `Install the club calendar plugin. ${prose}\n\n    ${command}\n    echo "Installation finished"`,
};
const directMail = {
  ...message, id: "direct", subject: "Volunteer meeting notes",
  htmlBody: `Direct text <span class="direct-line">${prose}</span><br><span>Bring your badge.</span>
    <div class="mixed-body"><div><span class="direct-line">${prose}</span><br>
    <pre>    ${command}\n    echo "Done"</pre><span class="direct-line">${prose}</span><br></div>
    <span class="direct-line">${prose}</span><br>See you there.</div>`,
};
const messages = [htmlMail, plainMail, directMail, ...Array.from({ length: 97 }, (_, i) => ({
  ...message, id: "row-" + i, subject: "List row " + i, textBody: "Ordinary message",
}))];
const ok = data => ({ success: true, data });
const run = (win, source) => win.webContents.executeJavaScript(source);
const select = selector => `document.querySelector(${JSON.stringify(selector)})`;
const width = select("#reader .reader-width");
const contrast = select("#reader .reader-contrast");
const body = select("#reader .body");
const terms = select("#reader .mmail-terms");
const link = select("#reader .body a");
const ink = select("#reader .body small");

async function until(win, condition) {
  const expires = Date.now() + 7000;
  while (Date.now() < expires) {
    if (await run(win, `Boolean(${condition})`)) return;
    await new Promise(resolve => setTimeout(resolve, 25));
  }
  throw new Error("Timed out: " + condition);
}

async function driver(win) {
  const client = win.webContents.debugger;
  if (!client.isAttached()) {
    client.attach("1.3");
    await client.sendCommand("Emulation.setFocusEmulationEnabled", { enabled: true });
  }
  return client;
}

async function key(win, target, name) {
  const codes = { Enter: 13, Space: 32, Tab: 9 };
  const key = name === "Space" ? " " : name;
  if (target) {
    const opener = await run(win, `(() => {
      const panel = (${target}).closest(".compact-menu");
      if (!panel || panel.matches(":popover-open")) return null;
      panel.compactOpener.click();
      return panel.compactOpener.id;
    })()`);
    if (opener) await until(win, `document.getElementById(${JSON.stringify(opener)}).getAttribute("aria-expanded") === "true"`);
    await run(win, target + ".focus()");
  }
  const client = await driver(win);
  const input = { key, code: name, windowsVirtualKeyCode: codes[name] };
  const text = name === "Enter" ? "\r" : name === "Space" ? " " : "";
  await client.sendCommand("Input.dispatchKeyEvent", { type: "keyDown", ...input, ...(text && { text }) });
  await client.sendCommand("Input.dispatchKeyEvent", { type: "keyUp", ...input });
}

function ratio(a, b) {
  const luminance = color => color.match(/\d+/g).slice(0, 3).map(x => {
    const v = Number(x) / 255;
    return v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4;
  }).reduce((sum, part, i) => sum + part * [0.2126, 0.7152, 0.0722][i], 0);
  const values = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (values[0] + 0.05) / (values[1] + 0.05);
}

const opacity = `node => {
  let factor = 1;
  for (; node && node !== ${body}.parentElement; node = node.parentElement) {
    factor *= Number(getComputedStyle(node).opacity);
  }
  return factor;
}`;

function composite(ink, background, alpha) {
  const channels = color => color.match(/\d+/g).slice(0, 3).map(Number);
  const paper = channels(background);
  return "rgb(" + channels(ink).map((part, i) => Math.round(part * alpha + paper[i] * (1 - alpha))).join(", ") + ")";
}

async function checkWidth(win, email) {
  await until(win, `state.email?.id === "${email.id}" && ${body} && ${width}`);
  const paragraph = email.htmlBody ? terms : select("#reader .body p");
  const size = () => run(win, `${paragraph}.getBoundingClientRect().width`);
  const original = await size();
  assert(original > 650, `Fixture must give wide prose room, got ${original}`);
  await key(win, width, "Enter");
  await until(win, `${width}.textContent === "Original width"`);
  const comfortableSize = await size();
  assert(comfortableSize < original * 0.85);
  assert.equal(await run(win, `document.activeElement === (document.getElementById("compact-reader-view-open") || ${width})`), true);
  const blocks = email.htmlBody ? "table,pre" : ".reader-command";
  const content = await run(win, `Array.from(${body}.querySelectorAll("${blocks}"), node => node.textContent)`);
  assert(content.some(text => text.includes(command)));
  if (email.htmlBody) assert.equal(content[0].replace(/\s+/g, ""), "StatusSeatsConfirmedTwo");

  const client = await driver(win);
  const viewport = await run(win, "({ width: innerWidth, height: innerHeight })");
  await client.sendCommand("Emulation.setDeviceMetricsOverride", { width: 390, height: 720, deviceScaleFactor: 1, mobile: false });
  await until(win, "innerWidth === 390");
  const narrow = await size();
  assert(narrow > 0 && narrow <= 390);
  assert(await run(win, `(() => { const node = ${body}; node.scrollLeft = 300; return node.scrollLeft >= 300; })()`),
    "Wide content is reachable by horizontal scrolling");
  const match = email.htmlBody ? "Cancellation fee applies" : "Installation finished";
  await run(win, `(() => {
    const walker = document.createTreeWalker(${body}, NodeFilter.SHOW_TEXT);
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      const offset = node.data.indexOf(${JSON.stringify(match)});
      if (offset >= 0) { getSelection().setBaseAndExtent(node, offset, node, offset + ${match.length}); break; }
    }
  })()`);
  assert.equal(await run(win, "String(getSelection())"), match);
  const find = `Array.from(document.querySelectorAll('#reader button')).find(button => button.textContent === 'Find in this email')`;
  await key(win, find, "Enter");
  const input = select(".reader-find input");
  await run(win, `${input}.value = ${JSON.stringify(match)}; ${input}.dispatchEvent(new Event("input"))`);
  await until(win, `${select(".reader-find [role=status]")}.textContent === "1 of 1"`);
  assert.match(await run(win, "[...CSS.highlights.get('reader-find')][0].toString()"), new RegExp(match));
  await client.sendCommand("Emulation.setDeviceMetricsOverride", { ...viewport, deviceScaleFactor: 1, mobile: false });
  await until(win, "innerWidth === " + viewport.width);
  await key(win, width, "Space");
  await until(win, `${width}.textContent === "Comfortable width"`);
  assert(Math.abs(await size() - original) < 2);
  return { originalPx: Math.round(original), comfortablePx: Math.round(comfortableSize), narrowPx: Math.round(narrow) };
}

async function checkContrast(win, theme) {
  await until(win, `state.email?.id === "receipt" && ${contrast}`);
  await run(win, `applyShellTheme(document.documentElement, "${theme}")`);
  await until(win, `document.documentElement.dataset.theme === "${theme}"`);
  const before = () => run(win, `[getComputedStyle(${ink}).color, getComputedStyle(${link}).color,
    ${body}.innerHTML, ${body}.querySelector("img").getAttribute("src"), state.email.htmlBody]`);
  const original = await before();
  const originalOpacity = await run(win, `(${opacity})(${ink})`);
  const imageOpacity = await run(win, `(${opacity})(${body}.querySelector("img"))`);
  assert.equal(originalOpacity, 0.06, "Fixture starts with faint nested text");
  assert.equal(imageOpacity, 0.2, "Fixture image inherits sender opacity");
  assert.equal(original[0], "rgb(238, 238, 238)");
  assert.equal(original[1], "rgb(238, 238, 238)");
  assert.equal(await run(win, `${contrast}.getAttribute("aria-pressed")`), "false");
  await key(win, contrast, "Space");
  await until(win, `${contrast}.getAttribute("aria-pressed") === "true"`);
  assert.equal(await run(win, `document.activeElement === (document.getElementById("compact-reader-view-open") || ${contrast})`), true);
  const [inkColor, background, linkInk, inkOpacity] = await run(win, `[getComputedStyle(${ink}).color,
    getComputedStyle(${body}).backgroundColor, getComputedStyle(${link}.firstElementChild).color, (${opacity})(${ink})]`);
  const foreground = composite(inkColor, background, inkOpacity);
  assert.equal(background, theme === "dark" ? "rgb(17, 17, 17)" : "rgb(255, 255, 255)");
  assert(ratio(foreground, background) >= 7, "Body palette passes 7:1 contrast");
  assert(ratio(linkInk, background) >= 4.5, "Link palette passes 4.5:1 contrast");
  assert.notEqual(linkInk, foreground);
  assert.equal(await run(win, `(${opacity})(${body}.querySelector("img"))`), imageOpacity);
  assert.equal(await run(win, `(${opacity})(${select(".mmail-transparent span")})`), 0);
  assert.equal(await run(win, `${select(".mmail-display-hidden")}.getClientRects().length`), 0);
  const after = await before();
  assert.deepEqual(after.slice(3), original.slice(3), "Image source and original email remain intact");
  assert.equal(await run(win, `${body}.querySelector("table").textContent.replace(/\\s+/g, "")`), "StatusSeatsConfirmedTwo");
  assert.equal(await run(win, `${link}.textContent`), "Change ticket");
  await key(win, body, "Tab");
  await until(win, `document.activeElement === ${link}`);
  assert.equal(await run(win, `getComputedStyle(${link}).outlineWidth`), "2px");
  assert.equal(await run(win, `getComputedStyle(${link}).textDecorationLine`), "underline");
  await key(win, contrast, "Enter");
  await until(win, `${contrast}.getAttribute("aria-pressed") === "false"`);
  assert.deepEqual(await before(), original, "One action restores the full authored body");
  assert.equal(await run(win, `(${opacity})(${ink})`), originalOpacity);
  return { theme, textRatio: Math.round(ratio(foreground, background) * 100) / 100,
    linkRatio: Math.round(ratio(linkInk, background) * 100) / 100 };
}

async function checkDirectWidth(win, { detached = false } = {}) {
  if (!detached) await run(win, 'openMessage("direct", false)');
  await until(win, `state.email?.id === "direct" && ${select(".mmail-direct-line")}`);
  const lines = `${body}.querySelectorAll(".mmail-direct-line")`;
  const lineWidths = () => run(win, `Array.from(${body}.querySelectorAll(".mmail-direct-line"), node => {
    const range = document.createRange();
    range.selectNodeContents(node);
    return Math.max(...Array.from(range.getClientRects(), rect => rect.width));
  })`);
  const original = await lineWidths();
  assert(original.every(px => px > 650), `Direct text fixture has wide lines: ${original}`);
  const selection = () => run(win, `(() => {
    const selection = getSelection();
    const range = selection.getRangeAt(0);
    const forward = selection.anchorNode === range.startContainer && selection.anchorOffset === range.startOffset;
    return [String(selection), forward ? "forward" : "backward"];
  })()`);
  await run(win, `(() => {
    const lines = ${lines};
    if (${detached}) {
      const first = lines[1];
      const parent = first.parentNode;
      const offset = Array.from(parent.childNodes).indexOf(first);
      getSelection().setBaseAndExtent(parent, offset, parent, offset + 1);
    } else {
      const text = lines[0].firstChild;
      getSelection().setBaseAndExtent(text, 29, text, 4);
    }
  })()`);
  const selected = await selection();
  assert(selected[0].trim().length > 0);
  assert.equal(selected[1], detached ? "forward" : "backward");
  const pre = `${body}.querySelector("pre")`;
  const format = () => run(win, `[${pre}.textContent, getComputedStyle(${pre}).whiteSpace]`);
  const originalFormat = await format();
  assert.deepEqual(originalFormat, ["    " + command + '\n    echo "Done"', "pre"]);
  await key(win, width, "Enter");
  assert.deepEqual(await selection(), selected, "First width toggle preserves the selected text and direction");
  const comfortable = await lineWidths();
  assert(comfortable.every((px, index) => px > 0 && px < original[index] * 0.85),
    `Direct inline text must wrap before and after the wide block: ${comfortable}`);
  assert.deepEqual(await format(), originalFormat, "Wide command keeps indentation, newlines and pre formatting");
  const client = await driver(win);
  const viewport = await run(win, "({ width: innerWidth, height: innerHeight })");
  await client.sendCommand("Emulation.setDeviceMetricsOverride", { width: 390, height: 720, deviceScaleFactor: 1, mobile: false });
  await until(win, "innerWidth === 390");
  assert((await lineWidths()).every(px => px > 0 && px <= 390));
  assert(await run(win, `(() => { const node = ${body}; node.scrollLeft = 300; return node.scrollLeft >= 300; })()`),
    "Wide mixed-body command remains horizontally reachable");
  await client.sendCommand("Emulation.setDeviceMetricsOverride", { ...viewport, deviceScaleFactor: 1, mobile: false });
  await until(win, "innerWidth === " + viewport.width);
  await key(win, width, "Space");
  assert.deepEqual(await lineWidths(), original, "Original direct text layout is restored");
  assert.deepEqual(await selection(), selected, "Restoring the width keeps the selection");
  return { originalPx: original.map(Math.round), comfortablePx: comfortable.map(Math.round) };
}

async function measure(win) {
  return run(win, `(async () => {
    const samples = [];
    for (let i = 0; i < 56; i++) {
      const start = performance.now();
      await openMessage(i % 2 ? "receipt" : "guide", false);
      document.querySelector("#reader .body").getBoundingClientRect();
      if (i >= 12) samples.push(performance.now() - start);
    }
    samples.sort((a, b) => a - b);
    return { samples: samples.length, p50Ms: +samples[21].toFixed(1), p95Ms: +samples[41].toFixed(1) };
  })()`);
}

app.whenReady().then(async () => {
  const requests = [];
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*", "ws://*/*", "wss://*/*"] },
    (request, done) => { requests.push(request.url); done({ cancel: true }); });
  const reader = createReaderHost({ htmlFile: html, preloadFile: preload, mode: "bundled" });
  reader.register();
  const channels = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  for (const channel of channels) {
    if (CHANNELS.includes(channel)) continue;
    ipcMain.handle(channel, (_, data) => {
      switch (channel) {
        case "app:getVersion": return "1.0.0";
        case "config:getTheme": return "light";
        case "morrow:configGetMailView": return { layout: "right" };
        case "morrow:configGetChangelogSeen": return "1.0.0";
        case "morrow:configGetOnboarding": return { status: "existing" };
        case "mail:listAccounts": return ok([account]);
        case "mail:openEmail": return ok({ email: messages.find(email => email.id === data.emailId) });
        case "mail:listFromCache":
        case "mail:listFromNetwork": return ok({ emails: messages, total: messages.length, initialSyncDone: true });
        default: return ok([]);
      }
    });
  }
  const main = new BrowserWindow({ show: false, width: 1720, height: 960, enableLargerThanScreen: true,
    webPreferences: { preload, contextIsolation: true, sandbox: true, backgroundThrottling: false } });
  await main.loadFile(html);
  await until(main, "notificationShellReady");
  await run(main, "showMail()");
  await until(main, "state.emails.length === 100");
  if (baseline >= 0 || process.argv.includes("--measure")) {
    console.log(JSON.stringify({ version: baseline < 0 ? "candidate" : "baseline", open: await measure(main) }));
  }

  if (baseline < 0 && !process.argv.includes("--measure")) {
    await run(main, 'openMessage("receipt", false)');
    const mainClient = await driver(main);
    await mainClient.sendCommand("Emulation.setDeviceMetricsOverride", { width: 1800, height: 960, deviceScaleFactor: 1, mobile: false });
    console.log("HTML width main", await checkWidth(main, htmlMail));
    console.log("HTML contrast main", await checkContrast(main, "light"));
    const detached = email => reader.records.get(reader.open({ accountId: email.accountId, messageId: email.id }).id).win;
    const guide = detached(plainMail);
    await (await driver(guide)).sendCommand("Emulation.setDeviceMetricsOverride", { width: 1250, height: 800, deviceScaleFactor: 1, mobile: false });
    console.log("Plain width detached", await checkWidth(guide, plainMail));
    guide.destroy();
    const receipt = detached(htmlMail);
    await until(receipt, `${contrast}`);
    await key(main, contrast, "Enter");
    await until(main, `${contrast}.getAttribute("aria-pressed") === "true"`);
    assert.equal(await run(receipt, `${contrast}.getAttribute("aria-pressed")`), "false", "Contrast is local to its window");
    console.log("HTML contrast detached", await checkContrast(receipt, "dark"));
    console.log("Mixed HTML width and selection main", await checkDirectWidth(main));
    const mixed = detached(directMail);
    await (await driver(mixed)).sendCommand("Emulation.setDeviceMetricsOverride", { width: 1250, height: 800, deviceScaleFactor: 1, mobile: false });
    console.log("Mixed HTML width and selection detached", await checkDirectWidth(mixed, { detached: true }));
    await run(main, "showFeatures()");
    assert.match(await run(main, `${select("#features-catalog")}.textContent`), /Reading width and high contrast/);
    console.log("reader-presentation-electron-ok");
  }
  assert.deepEqual(requests, [], "No network requests");
}).then(() => finish(0), error => {
  console.error(error.stack || error);
  finish(1);
});

function finish(status) {
  for (const win of BrowserWindow.getAllWindows()) win.destroy();
  fs.rmSync(temp, { recursive: true, force: true });
  app.exit(status);
}
