"use strict";

// Offline desktop regression: ./node_modules/.bin/electron scripts/check-pdf-preview-size.cjs
const { app, BrowserWindow, ipcMain, session } = require("electron");
const assert = require("node:assert/strict");
const fs = require("node:fs"), os = require("node:os"), path = require("node:path");
app.setPath("userData", fs.mkdtempSync(path.join(os.tmpdir(), "morrow-pdf-size-")));
app.disableHardwareAcceleration();

function a4Fixture() {
  const objects = [
    "<< /Type /Catalog /Pages 2 0 R >>",
    "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595.28 841.89] /Resources << >> /Contents 4 0 R >>",
    "<< /Length 0 >>\nstream\nendstream",
  ];
  let pdf = "%PDF-1.4\n";
  const offsets = objects.map((object, i) => {
    const offset = pdf.length;
    pdf += (i + 1) + " 0 obj\n" + object + "\nendobj\n";
    return offset;
  });
  return Buffer.from(pdf + "xref\n0 5\n0000000000 65535 f \n" +
    offsets.map(offset => String(offset).padStart(10, "0") + " 00000 n \n").join("") +
    "trailer\n<< /Root 1 0 R /Size 5 >>\nstartxref\n" + pdf.length + "\n%%EOF\n");
}

function controlsFixture(label, count) {
  const image = "<</Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /ASCIIHexDecode /Length 9>>\nstream\n00FFFF00>\nendstream";
  const stream = content => "<< /Length " + content.length + " >>\nstream\n" + content + "\nendstream";
  const children = Array.from({ length: count }, (_, index) => 5 + index * 2);
  const objects = [
    "<< /Type /Catalog /Pages 2 0 R >>",
    "<< /Type /Pages /Kids [" + children.map(id => id + " 0 R").join(" ") + "] /Count " + count + " >>",
    "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>",
    image,
  ];
  children.forEach((id, index) => {
    const number = index + 1;
    const rotate = number === 2 ? " /Rotate 90" : "";
    const mediaBox = number === 3 ? "0 0 842 595" : "0 0 595 842";
    objects.push("<< /Type /Page /Parent 2 0 R /MediaBox [" + mediaBox + "]" + rotate
      + " /Resources << /Font << /F1 3 0 R >> /XObject << /Im1 4 0 R >> >> /Contents " + (id + 1) + " 0 R >>");
    const text = number === 2 || number === count
      ? "Reference TR-008217, caf\\351 " + label
      : "Page " + number + " only, reference TR-008271";
    objects.push(stream(number === 3 ? "q 210 0 0 210 30 400 cm /Im1 Do Q" : "BT /F1 24 Tf 36 430 Td (" + text + ") Tj ET"));
  });
  let pdf = "%PDF-1.4\n";
  const offsets = objects.map((object, index) => {
    const offset = pdf.length;
    pdf += (index + 1) + " 0 obj\n" + object + "\nendobj\n";
    return offset;
  });
  return Buffer.from(pdf + "xref\n0 " + (offsets.length + 1) + "\n0000000000 65535 f \n"
    + offsets.map(offset => String(offset).padStart(10, "0") + " 00000 n \n").join("")
    + "trailer\n<< /Root 1 0 R /Size " + (offsets.length + 1) + " >>\nstartxref\n" + pdf.length + "\n%%EOF\n");
}

app.whenReady().then(async () => {
  const external = [];
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*"] }, (request, done) => {
    external.push(request.url);
    done({ cancel: true });
  });
  const preload = path.join(app.getPath("userData"), "fixture.cjs");
  fs.writeFileSync(preload, `const {contextBridge,ipcRenderer}=require("electron");
    contextBridge.exposeInMainWorld("morrow",{invoke:(channel,payload)=>ipcRenderer.invoke("fixture",channel,payload),on:()=>{}});`);
  const image = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aNb8AAAAASUVORK5CYII=", "base64");
  const requests = [];
  const guide = controlsFixture("venue", 34);
  const packet = controlsFixture("board", 18);
  const saves = [];
  const startupBarrier = new Promise(() => {});
  ipcMain.handle("fixture", (_event, channel, payload) => {
    if (channel === "app:getVersion") return startupBarrier;
    if (channel === "mail:fetchAttachmentBytes") {
      const id = payload.attachmentId;
      requests.push(id);
      const originals = { image, guide, packet };
      return { success: true, data: originals[id] || a4Fixture() };
    }
    if (channel === "mail:downloadAttachment") {
      saves.push(payload.attachmentId);
      return { success: true, data: true };
    }
    return { success: true, data: [] };
  });
  const win = new BrowserWindow({ show: false, webPreferences: { preload, sandbox: true, backgroundThrottling: false } });
  await win.loadFile(path.resolve(__dirname, "../renderer/index.html"));
  const run = code => win.webContents.executeJavaScript(code);
  win.webContents.debugger.attach("1.3");
  const cdp = (method, params) => win.webContents.debugger.sendCommand(method, params);
  await cdp("Emulation.setEmulatedMedia", { features: [{ name: "prefers-reduced-motion", value: "reduce" }] });
  const viewport = (width, height) => cdp("Emulation.setDeviceMetricsOverride", { width, height, deviceScaleFactor: 1, mobile: false });
  await viewport(1280, 1380);
  await run(`
    state.accounts = [{ id:"fixture", email:"reader@example.invalid", platform:"imap", folders:{primary:[],more:[]} }];
    state.accountId = "fixture";
    state.email = { id:"mail", accountId:"fixture", subject:"Fixture", from:"sender@example.invalid", to:"reader@example.invalid",
      bodyComplete:true, textBody:"Two attachments", attachments:[{id:"pdf",filename:"a4.pdf",size:500},{id:"image",filename:"pixel.png",size:68}] };
    state.thread = [state.email];
    renderReader(false);
    document.querySelector("#reader .attachment-toggle").click();
    document.querySelector('#reader .attachment-actions [aria-label="Preview a4.pdf"]').click();
  `);
  const until = async code => {
    for (let i = 0; i < 200; i++) {
      if (await run(code)) return;
      await new Promise(resolve => setTimeout(resolve, 25));
    }
    throw Error("Timed out: " + code + "; " + await run(`$("attachment-preview-status").textContent`));
  };
  await until(`$("attachment-preview").open && !$("attachment-preview-pages").hidden && $("attachment-preview-status").hidden`);
  const measure = () => run(`(() => {
    const {width,height,top,left,bottom,right} = $("attachment-preview").getBoundingClientRect();
    const stage = $("attachment-preview-stage"), page = stage.querySelector("canvas");
    const close = $("attachment-preview-close").getBoundingClientRect();
    return {width,height,top,left,bottom,right,innerWidth,innerHeight,
      closeInside:close.right<=right && close.bottom<=bottom, clientHeight:stage.clientHeight, scrollHeight:stage.scrollHeight,
      page:page && {width:page.clientWidth,height:page.clientHeight}};
  })()`);
  const large = await measure();
  assert.ok(Math.abs(large.width - (210 * 96 / 25.4 + 84)) < 1, JSON.stringify(large));
  assert.ok(Math.abs(large.height - (297 * 96 / 25.4 + 184)) < 1, JSON.stringify(large));
  assert.ok(Math.abs(large.page.width - 210 * 96 / 25.4) < 20 && large.scrollHeight <= large.clientHeight + 2, JSON.stringify(large));
  await viewport(540, 620);
  const small = await measure();
  assert.ok(small.left >= 11 && small.right <= small.innerWidth - 11 && small.top >= 15 && small.bottom <= small.innerHeight - 15, JSON.stringify(small));
  assert.ok(small.closeInside && small.clientHeight > 100 && small.scrollHeight > small.clientHeight, JSON.stringify(small));
  await run(`$("attachment-preview-close").click()`);
  await until(`!$("attachment-preview").open && !$("attachment-preview-stage").classList.contains("is-pdf")`);
  await viewport(1280, 1380);
  await run(`document.querySelector('#reader .attachment-actions [aria-label="Preview pixel.png"]').click()`);
  await until(`$("attachment-preview").open && !$("attachment-preview-image").hidden`);
  const picture = await measure();
  assert.deepEqual([picture.width, picture.height], [960, 760]);
  await run('$("attachment-preview-close").click()');
  await until('!$("attachment-preview").open');
  assert.equal(await run('!!document.querySelector(".pdf-preview-controls")'), false);
  await run(`
    state.email.attachments.push({id:"guide",filename:"guide.pdf",size:${guide.length}},{id:"packet",filename:"packet.pdf",size:${packet.length}});
    renderReader(false);
  `);
  const select = label => 'document.querySelector(' + JSON.stringify('[aria-label="' + label + '"]') + ')';
  const click = label => run(select(label) + '.click()');
  const key = async (name, code) => {
    const key = { key: name, code: name, windowsVirtualKeyCode: code };
    await cdp("Input.dispatchKeyEvent", name === "Enter"
      ? { ...key, type: "keyDown", text: "\r" }
      : { ...key, type: "rawKeyDown" });
    await cdp("Input.dispatchKeyEvent", { ...key, type: "keyUp" });
  };
  const enter = async (label, text) => {
    await run(select(label) + '.focus();' + select(label) + '.select()');
    await cdp("Input.insertText", { text });
    assert.equal(await run(select(label) + '.value'), text);
    await key("Enter", 13);
  };
  const page = select("PDF page number");
  const notice = 'document.querySelector(".pdf-preview-controls .sr").textContent';
  const results = 'document.querySelector(".pdf-preview-controls [role=status]:not(.sr)").textContent';
  const canvas = n => 'document.querySelector(' + JSON.stringify('[aria-label="Page ' + n + ' of 34"] canvas') + ')';
  await click("Preview guide.pdf");
  await until('!!' + page);
  for (const bad of ["0", "35", "nope"]) {
    await enter("PDF page number", bad);
    await until(page + '.getAttribute("aria-invalid") === "true"');
  }
  await enter("PDF page number", "27");
  await until(notice + '.includes("Page 27 of 34.")');
  assert.equal(await run(page + ' === document.activeElement'), true);
  assert.equal(await run(page + '.value'), "27");
  await enter("PDF page number", "2");
  await until(notice + '.includes("Page 2 of 34.")');
  const before = await run(canvas(2) + '.width / ' + canvas(2) + '.height');
  assert.ok(before > 1);
  await click("Rotate current PDF page counterclockwise");
  await until(canvas(2) + '.width < ' + canvas(2) + '.height');
  await click("Rotate current PDF page clockwise");
  await until(canvas(2) + '.width > ' + canvas(2) + '.height');
  await until(canvas(3) + '.width > ' + canvas(3) + '.height');

  await enter("Find embedded PDF text", "TR-008217");
  await until(results + '.includes("Match 1 of 2 on page 2. Checked 34 of 34 pages. No embedded text on 1 page")');
  assert.equal(await run('document.activeElement === ' + select("Find embedded PDF text")), true);
  await click("Next PDF match");
  await until(notice + '.includes("Page 34 of 34.")');
  await until(results + '.includes("Match 2 of 2 on page 34")');
  await click("Previous PDF match");
  await until(notice + '.includes("Page 2 of 34.")');
  await enter("Find embedded PDF text", "café");
  await until(results + '.includes("Match 1 of 2 on page 2")');
  assert.equal(await run('document.querySelector(".pdf-preview-result mark").textContent'), "café");
  await viewport(540, 620);
  const controlsFit = await run(`document.querySelector(".pdf-preview-controls").scrollWidth
    <= document.querySelector(".pdf-preview-controls").clientWidth + 1 && $("attachment-preview-stage").clientHeight > 100`);
  assert.ok(controlsFit, "controls and reading space fit the narrow dialog");
  await click("Rotate current PDF page clockwise");
  await until(canvas(2) + '.width < ' + canvas(2) + '.height');
  await run('$("attachment-preview-save").click()');
  await until('!$("attachment-preview").open');
  assert.deepEqual(saves, ["guide"]);

  await click("Preview guide.pdf");
  await until('!!' + page);
  await enter("PDF page number", "2");
  await until(notice + '.includes("Page 2 of 34.")');
  assert.ok(await run(canvas(2) + '.width > ' + canvas(2) + '.height'), "rotation is session-only");
  await enter("Find embedded PDF text", "TR-008217");
  await key("Escape", 27);
  await until('!$("attachment-preview").open && !document.querySelector(".pdf-preview-controls")');
  await click("Preview packet.pdf");
  await until('!!' + page);
  assert.equal(await run(select("Find embedded PDF text") + '.value'), "");
  await enter("PDF page number", "18");
  await until(notice + '.includes("Page 18 of 18.")');
  await enter("PDF page number", "3");
  await until(notice + '.includes("Page 3 of 18.")');
  assert.deepEqual(requests, ["pdf", "image", "guide", "guide", "packet"]);
  assert.deepEqual(external, []);
  await run('$("attachment-preview-close").click()');
  await run('paintFeatureCatalog(); showFeaturesTab("catalog")');
  assert.match(await run('$("features-catalog").textContent'), /Navigate, find and rotate pages in attachment PDFs/);
  console.log("PDF_PREVIEW_SIZE_OK", JSON.stringify({large, small, image: [picture.width, picture.height]}));
  console.log("PDF_PREVIEW_CONTROLS_OK keyboard jumps, embedded Unicode Find, scanned-page count, per-page rotation, focus, close/reopen and original Save identity. External requests 0.");
  app.exit(0);
}).catch(error => { console.error(error.stack || error); app.exit(1); });
