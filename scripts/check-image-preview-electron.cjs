"use strict";

// Run with Electron. Use the production renderer and preload with synthetic mail IPC.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { app, BrowserWindow, ipcMain, session } = require("electron");

app.setPath("userData", fs.mkdtempSync(path.join(os.tmpdir(), "morrow-image-preview-")));
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");

const preload = path.resolve(__dirname, "../renderer/preload.js");
const html = path.resolve(__dirname, "../renderer/index.html");
const ok = data => ({ success: true, data });
const pendingBoot = new Promise(() => {});
const pause = milliseconds => new Promise(resolve => setTimeout(resolve, milliseconds));
const image = '$("attachment-preview-image")';
const stage = '$("attachment-preview-stage")';
const status = '$("attachment-preview-status")';
const dialog = '$("attachment-preview")';
const control = name => 'document.querySelector("[data-image-' + name + ']")';
const parts = [
  { id: "west", filename: "room.jpg", mimeType: "image/jpeg" },
  { id: "plan", filename: "plan.pdf", mimeType: "application/pdf" },
  { id: "access", filename: "room.jpg", mimeType: "image/jpeg" },
  { id: "east", filename: "east.jpg", mimeType: "image/jpeg" },
  { id: "exit", filename: "exit.jpg", mimeType: "image/jpeg" },
];
const prototype = [
  { id: "front", filename: "front.png", mimeType: "image/png" },
  { id: "back", filename: "back.png", mimeType: "image/png" },
  { id: "detail", filename: "detail.png", mimeType: "image/png" },
];
const fixtures = {
  venue: { subject: "Venue access photos", files: parts, accountId: "office" },
  maker: { subject: "Prototype inspection screenshots", files: prototype, accountId: "studio" },
};

app.whenReady().then(async () => {
  const outbound = [], requests = [], saves = [], cancelled = [];
  const bytes = new Map();
  let releaseEast, releaseDetail, holdDetail = false;
  session.defaultSession.webRequest.onBeforeRequest({
    urls: ["http://*/*", "https://*/*", "ws://*/*", "wss://*/*"],
  }, (request, done) => { outbound.push(request.url); done({ cancel: true }); });
  const channels = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  for (const channel of channels) {
    ipcMain.handle(channel, (_event, params) => {
      if (channel === "app:getVersion") return pendingBoot;
      if (channel === "mail:cancelAttachmentRequest") {
        cancelled.push(params.requestId);
        return ok(true);
      }
      if (channel === "mail:fetchAttachmentBytes" || channel === "mail:downloadAttachment") {
        const { accountId, emailId, attachmentId, filename } = params;
        const fixture = fixtures[emailId];
        assert.equal(accountId || fixture.accountId, fixture.accountId);
        assert.equal(filename, fixture.files.find(file => file.id === attachmentId).filename);
        const original = bytes.get(attachmentId);
        if (channel === "mail:downloadAttachment") {
          saves.push({ emailId, attachmentId, filename, original });
          return ok(true);
        }
        requests.push({ emailId, attachmentId, accountId, requestId: params.requestId });
        if (attachmentId === "west") return { success: false, error: { message: "Synthetic photo unavailable." } };
        // Let these completions arrive after cancellation to exercise the renderer fence.
        if (attachmentId === "east") return new Promise(resolve => { releaseEast = () => resolve(ok(original)); });
        if (attachmentId === "detail" && holdDetail) {
          return new Promise(resolve => { releaseDetail = () => resolve(ok(original)); });
        }
        return ok(original);
      }
      return ok([]);
    });
  }

  const win = new BrowserWindow({ show: false, webPreferences: { preload, sandbox: true, backgroundThrottling: false } });
  await win.loadFile(html);
  win.webContents.debugger.attach("1.3");
  const run = code => win.webContents.executeJavaScript(code);
  const cdp = (method, params) => win.webContents.debugger.sendCommand(method, params);
  const viewport = (width, height, deviceScaleFactor = 1) =>
    cdp("Emulation.setDeviceMetricsOverride", { width, height, deviceScaleFactor, mobile: false });
  await cdp("Emulation.setEmulatedMedia", { features: [{ name: "prefers-reduced-motion", value: "reduce" }] });
  await viewport(920, 740);

  const cases = { access: [1800, 1100, "image/jpeg", "ACCESS 27"], east: [900, 800, "image/jpeg", "EAST"],
    exit: [700, 550, "image/jpeg", "EXIT"], front: [1200, 900, "image/png", "FRONT"],
    back: [1400, 1000, "image/png", "BACK"], detail: [1100, 850, "image/png", "DETAIL"] };
  for (const [id, spec] of Object.entries(cases)) {
    const encoded = await run(`(([width, height, type, label]) => {
      const canvas = document.createElement("canvas");
      canvas.width = width; canvas.height = height;
      const ctx = canvas.getContext("2d");
      if (type === "image/jpeg") { ctx.fillStyle = "#ddd"; ctx.fillRect(0, 0, width, height); }
      ctx.fillStyle = "#142e86"; ctx.fillRect(width - 140, height - 80, 136, 76);
      ctx.fillStyle = "white"; ctx.font = "20px sans-serif";
      ctx.fillText(label, width - 130, height - 40);
      return canvas.toDataURL(type).split(",")[1];
    })(${JSON.stringify(spec)})`);
    bytes.set(id, Buffer.from(encoded, "base64"));
  }
  const key = async (name, code) => {
    await cdp("Input.dispatchKeyEvent", { type: "rawKeyDown", key: name, windowsVirtualKeyCode: code });
    await cdp("Input.dispatchKeyEvent", { type: "keyUp", key: name, windowsVirtualKeyCode: code });
  };
  const mouse = (type, x, y, pressed = false) => cdp("Input.dispatchMouseEvent", {
    type, x, y, button: type === "mouseMoved" ? "none" : "left", buttons: pressed ? 1 : 0, clickCount: 1,
  });
  async function click(expression) {
    const [x, y] = await run(`(() => {
      const el = ${expression};
      el.scrollIntoView({ block: "nearest" });
      const box = el.getBoundingClientRect();
      return [Math.round(box.x + box.width / 2), Math.round(box.y + box.height / 2)];
    })()`);
    await mouse("mousePressed", x, y, true);
    await mouse("mouseReleased", x, y);
  }
  async function until(expression) {
    for (let i = 0; i < 200; i++) {
      if (await run(expression)) return;
      await pause(20);
    }
    throw new Error("Timed out: " + expression + " / " + await run(status + ".textContent"));
  }
  const readerAction = (action, index) =>
    `[...document.querySelectorAll("#reader .attachment-actions > button")]
      .filter(button => button.textContent.trim() === ${JSON.stringify(action)})[${index}]`;
  const openImage = index => click(readerAction("Preview", index));
  const measure = () => run(`(() => {
    const img = ${image}, view = ${stage}, box = img.getBoundingClientRect();
    return { width: box.width, height: box.height, left: view.scrollLeft, top: view.scrollTop,
      widthLimit: view.scrollWidth - view.clientWidth, heightLimit: view.scrollHeight - view.clientHeight };
  })()`);
  const ready = width => until(`!${image}.hidden && ${image}.naturalWidth === ${width}`);
  async function showMail(id) {
    const { subject, files, accountId } = fixtures[id];
    await run(`
      state.accounts = ["office", "studio"].map(id => ({ id, email:id + "@example.invalid", platform:"imap", folders:{primary:[],more:[]} }));
      state.accountId = ${JSON.stringify(accountId)};
      state.email = { id: ${JSON.stringify(id)}, accountId: state.accountId, subject: ${JSON.stringify(subject)}, from:"sender@example.invalid",
        bodyComplete:true, textBody:"Synthetic attachments", attachments:${JSON.stringify(files)} };
      state.thread = [state.email];
      renderReader(false);
      if (document.querySelector("#reader .attachment-toggle").getAttribute("aria-expanded") === "false") {
        document.querySelector("#reader .attachment-toggle").click();
      }
    `);
  }

  await showMail("venue");
  await openImage(2);
  await ready(1800);
  assert.deepEqual(requests.map(row => row.attachmentId), ["access"], "only the selected image is retrieved");
  assert.equal(await run(control("count") + ".textContent"), "Image 2 of 4 · room.jpg");
  const bigFit = await measure();
  assert.ok(bigFit.width < 1800 && bigFit.widthLimit === 0 && bigFit.heightLimit === 0, JSON.stringify(bigFit));

  await viewport(540, 620);
  await until(`${image}.clientWidth < ${bigFit.width - 100}`);
  await run(stage + ".focus()");
  await key("1", 49);
  await until(control("zoom") + '.textContent === "100%"');
  const actual = await measure();
  assert.deepEqual([actual.width, actual.height], [1800, 1100]);
  await key("ArrowRight", 39);
  await key("ArrowDown", 40);
  await until(`${stage}.scrollLeft > ${actual.left} && ${stage}.scrollTop > ${actual.top}`);
  const beforeDrag = await measure();
  const [x, y] = await run(`(() => { const r = ${stage}.getBoundingClientRect(); return [r.left + 185, r.top + 160]; })()`);
  await mouse("mousePressed", x, y, true);
  await mouse("mouseMoved", x - 112, y - 87, true);
  await mouse("mouseReleased", x - 112, y - 87);
  const moved = await measure();
  assert.ok(moved.left >= beforeDrag.left + 100 && moved.top >= beforeDrag.top + 75);
  await run(stage + ".scrollTo(99999, 99999)");
  const edge = await measure();
  assert.deepEqual([edge.left, edge.top], [edge.widthLimit, edge.heightLimit]);
  assert.equal(await run(`(() => {
    const photo = ${image}.getBoundingClientRect(), bounds = ${stage}.getBoundingClientRect();
    return photo.right - 34 < bounds.right && photo.bottom - 32 < bounds.bottom;
  })()`), true, "the original bottom-right detail is reachable");
  await click(control("zoom-in"));
  await until(control("zoom") + '.textContent === "125%"');
  await click(control("fit"));
  await until(control("zoom") + '.textContent.startsWith("Fit")');
  const fitted = await measure();
  assert.deepEqual([fitted.left, fitted.top, fitted.widthLimit, fitted.heightLimit], [0, 0, 0, 0]);
  await viewport(541, 620, 2);
  await click(control("actual"));
  const retina = await measure();
  assert.deepEqual([retina.width, retina.height], [900, 550], "100% maps image pixels to display pixels at 2×");
  await viewport(540, 620);
  await click(control("fit"));

  await key("PageUp", 33);
  await until(status + '.textContent === "Synthetic photo unavailable."');
  assert.equal(await run(control("count") + ".textContent"), "Image 1 of 4 · room.jpg");
  assert.equal(await run(control("previous") + '.getAttribute("aria-disabled")'), "true");
  assert.equal(await run("document.activeElement === " + control("fit")), true);
  await key("PageUp", 33);
  await key("PageDown", 34);
  await ready(1800);
  await key("PageDown", 34);
  for (let i = 0; i < 100 && !releaseEast; i++) await pause(20);
  assert.ok(releaseEast);
  await click(control("next"));
  await ready(700);
  releaseEast();
  await pause(75);
  assert.equal(await run(control("count") + ".textContent"), "Image 4 of 4 · exit.jpg");
  assert.equal(await run(image + ".naturalWidth"), 700);
  assert.deepEqual(requests.map(row => row.attachmentId), ["access", "west", "access", "east", "exit"]);
  assert.ok(cancelled.includes(requests.find(row => row.attachmentId === "east").requestId));
  assert.equal(await run("document.activeElement === " + control("next")), true);
  await key("Escape", 27);
  await until(`!${dialog}.open && !${image}.hasAttribute("src")`);
  assert.equal(await run("document.activeElement === " + readerAction("Preview", 2)), true);
  await click(readerAction("Save", 2));
  for (let i = 0; i < 100 && !saves.length; i++) await pause(20);
  assert.deepEqual(saves, [{ emailId: "venue", attachmentId: "access", filename: "room.jpg", original: bytes.get("access") }]);

  await showMail("maker");
  await run(`(() => {
    const decode = ${image}.decode.bind(${image});
    ${image}.decode = () => decode().then(() => {
      if (${image}.alt !== "back.png") return;
      return new Promise(resolve => { window.releaseOldDecode = () => { ${image}.decode = decode; resolve(); }; });
    });
  })()`);
  await openImage(1);
  await until('typeof window.releaseOldDecode === "function"');
  assert.equal(await run(image + ".hidden"), true);
  await key("PageUp", 33);
  await ready(1200);
  await run("window.releaseOldDecode()");
  assert.equal(await run(image + ".alt"), "front.png");
  await run(stage + ".focus()");
  const pngFit = await measure();
  await key("=", 187);
  await until(`${image}.clientWidth > ${pngFit.width}`);
  await key("-", 189);
  await until(`${image}.clientWidth <= ${pngFit.width + 1}`);
  await key("0", 48);
  await until(control("zoom") + '.textContent.startsWith("Fit")');
  assert.equal(await run(`(() => {
    const canvas = document.createElement("canvas");
    const ctx = canvas.getContext("2d"); ctx.drawImage(${image}, 0, 0);
    return ctx.getImageData(0, 0, 1, 1).data[3];
  })()`), 0, "the PNG preserves its transparent pixels");
  await key("PageDown", 34);
  await ready(1400);
  await key("PageDown", 34);
  await ready(1100);
  assert.equal(await run(control("count") + ".textContent"), "Image 3 of 3 · detail.png");
  await key("PageUp", 33);
  await ready(1400);
  holdDetail = true;
  await key("PageDown", 34);
  for (let i = 0; i < 100 && !releaseDetail; i++) await pause(20);
  assert.ok(releaseDetail);
  assert.equal(await run(control("next") + '.getAttribute("aria-disabled")'), "true");
  await showMail("venue");
  await until(`!${dialog}.open`);
  const detailRequest = requests.findLast(row => row.attachmentId === "detail").requestId;
  for (let i = 0; i < 100 && !cancelled.includes(detailRequest); i++) await pause(20);
  assert.ok(cancelled.includes(detailRequest));
  releaseDetail();
  await pause(75);
  assert.equal(await run(image + ".hidden"), true);
  assert.deepEqual(requests.slice(5).map(row => [row.attachmentId, row.accountId]),
    ["back", "front", "back", "detail", "back", "detail"].map(id => [id, "studio"]));

  await run("paintFeatureCatalog()");
  assert.match(await run('$("features-catalog").textContent'), /Image attachment preview.*Page Up and Page Down/);
  assert.deepEqual(outbound, []);
  console.log(`Electron ${process.versions.electron}, ${process.platform}/${process.arch}: JPEG and transparent PNG, fit/actual/zoom, pointer and keyboard pan, 540 px bounds, gallery/identity, late decode and fetch, failure, focus, Save identity and Features passed. Zero outbound requests.`);
  win.destroy();
  app.exit(0);
}).catch(error => {
  console.error(error);
  app.exit(1);
});
