"use strict";

// Real Chromium CDP end-to-end verification for In-Window Cursor Companion (Issue #1601).
// Uses scripts/lib/test-chromium.js (zero Playwright dependency) with an explicit hard timeout guard.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");

const {
  resolveChromiumExecutable,
  launchCdpBrowser,
  waitForDevToolsUrl,
} = require("./lib/test-chromium");

const root = path.resolve(__dirname, "..");
const BUILTIN_PETS = ["morrow", "dog", "cat", "lion", "tiger", "elephant", "panda"];
const OVERALL_TIMEOUT_MS = 60000;

function contentTypeFor(filePath) {
  const ext = path.extname(filePath).toLowerCase();
  switch (ext) {
    case ".html": return "text/html; charset=utf-8";
    case ".js": return "text/javascript; charset=utf-8";
    case ".css": return "text/css; charset=utf-8";
    case ".json": return "application/json; charset=utf-8";
    case ".svg": return "image/svg+xml";
    case ".png": return "image/png";
    case ".gif": return "image/gif";
    case ".woff2": return "font/woff2";
    default: return "application/octet-stream";
  }
}

function verifyStaticAssets() {
  const dir = path.join(root, "renderer", "assets", "cursor-pets");
  let totalBytes = 0;
  for (const pet of BUILTIN_PETS) {
    const gifPath = path.join(dir, `${pet}-walk.gif`);
    const pngPath = path.join(dir, `${pet}-rest.png`);
    assert.ok(fs.existsSync(gifPath), `Missing walk GIF: ${gifPath}`);
    assert.ok(fs.existsSync(pngPath), `Missing rest PNG: ${pngPath}`);

    const gifBytes = fs.readFileSync(gifPath);
    const pngBytes = fs.readFileSync(pngPath);
    const gifHeader = gifBytes.subarray(0, 6).toString("ascii");
    assert.ok(gifHeader === "GIF89a" || gifHeader === "GIF87a", `Invalid GIF header for ${pet}: ${gifHeader}`);
    assert.ok(gifBytes.length <= 50 * 1024, `${pet}-walk.gif exceeds 50 KiB (${gifBytes.length} bytes)`);
    assert.ok(
      pngBytes.length >= 8 && pngBytes.subarray(0, 8).equals(Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])),
      `Invalid PNG signature for ${pet}-rest.png`
    );
    assert.ok(pngBytes.length <= 12 * 1024, `${pet}-rest.png exceeds 12 KiB (${pngBytes.length} bytes)`);
    totalBytes += gifBytes.length + pngBytes.length;
  }
  assert.ok(totalBytes <= 420 * 1024, `Total cursor-pets assets exceed 420 KiB (${totalBytes} bytes)`);
  return { count: BUILTIN_PETS.length * 2, totalBytes };
}

function startStaticServer() {
  return new Promise((resolve, reject) => {
    const server = http.createServer((req, res) => {
      const cleanUrl = new URL(req.url || "/", "http://127.0.0.1").pathname;
      if (cleanUrl === "/favicon.ico") return res.writeHead(204).end();
      if (cleanUrl === "/renderer/features-catalog.js" && !fs.existsSync(path.join(root, "renderer", "features-catalog.js"))) {
        res.writeHead(200, { "Content-Type": "text/javascript; charset=utf-8" });
        res.end("");
        return;
      }
      const rel = cleanUrl === "/" ? "renderer/index.html" : cleanUrl.replace(/^\/+/, "");
      const target = path.resolve(root, rel);
      if (!target.startsWith(root + path.sep) && target !== root) {
        return res.writeHead(403).end("Forbidden");
      }
      fs.readFile(target, (err, body) => {
        if (err) return res.writeHead(404).end("Not found");
        let out = body;
        if (target === path.join(root, "renderer", "app.js")) {
          out = Buffer.from(body.toString("utf8").replace(/boot\(\)\.catch\([^\n]+\);\s*$/, ""), "utf8");
        }
        res.writeHead(200, {
          "Content-Type": contentTypeFor(target),
          "X-Content-Type-Options": "nosniff",
        });
        res.end(out);
      });
    });
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({ server, baseUrl: `http://127.0.0.1:${addr.port}` });
    });
  });
}

async function connectCdp(chromePath) {
  const session = launchCdpBrowser({
    executablePath: chromePath,
    args: [
      "--headless=new",
      "--disable-gpu",
      "--no-sandbox",
      "--disable-dev-shm-usage",
      "--window-size=1280,840",
      "--remote-debugging-port=0",
      "about:blank",
    ],
    profilePrefix: "morrow-cdp-cursor-companion-",
    spawnOptions: { stdio: ["ignore", "pipe", "pipe"] },
  });
  let ws = null;
  try {
    const wsUrl = await waitForDevToolsUrl({ child: session.chrome, userDataDir: session.userDataDir, timeoutMs: 15000 });
    const httpBase = wsUrl.replace(/^ws:/, "http:").replace(/\/devtools\/browser\/.*$/, "");
    const targetRes = await fetch(`${httpBase}/json/new?about:blank`, { method: "PUT" });
    const target = await targetRes.json();
    ws = new WebSocket(target.webSocketDebuggerUrl);
    await new Promise((resolve, reject) => {
      ws.addEventListener("open", resolve, { once: true });
      ws.addEventListener("error", reject, { once: true });
    });

    let nextId = 1;
    const pending = new Map();
    const errors = [];
    ws.addEventListener("message", (event) => {
      const msg = JSON.parse(event.data);
      if (msg.id && pending.has(msg.id)) {
        const { resolve, reject } = pending.get(msg.id);
        pending.delete(msg.id);
        if (msg.error) reject(new Error(msg.error.message || JSON.stringify(msg.error)));
        else resolve(msg.result);
      } else if (msg.method === "Runtime.exceptionThrown") {
        errors.push(`exception: ${msg.params?.exceptionDetails?.text || "Runtime.exceptionThrown"}`);
      } else if (msg.method === "Log.entryAdded" && msg.params?.entry?.level === "error") {
        errors.push(`log.error: ${msg.params.entry.text}`);
      } else if (msg.method === "Runtime.consoleAPICalled" && msg.params?.type === "error") {
        const text = (msg.params.args || []).map((a) => a.value ?? a.description ?? "").join(" ");
        errors.push(`console.error: ${text}`);
      }
    });

    const cdp = (method, params = {}) => new Promise((resolve, reject) => {
      const id = nextId++;
      pending.set(id, { resolve, reject });
      ws.send(JSON.stringify({ id, method, params }));
    });
    const evalPage = async (expression) => {
      const res = await cdp("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true });
      if (res.exceptionDetails) {
        throw new Error(`CDP eval error: ${res.exceptionDetails.exception?.description || res.exceptionDetails.text}`);
      }
      return res.result?.value;
    };

    await cdp("Page.enable");
    await cdp("Runtime.enable");
    await cdp("Log.enable");
    await cdp("Emulation.setDeviceMetricsOverride", {
      width: 1280,
      height: 840,
      deviceScaleFactor: 1,
      mobile: false,
    });

    return {
      cdp,
      evalPage,
      errors,
      async close() {
        try { ws?.close(); } catch {}
        await session.close();
      },
    };
  } catch (err) {
    try { ws?.close(); } catch {}
    await session.close();
    throw err;
  }
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function waitFor(fn, { timeoutMs = 4000, intervalMs = 40, label = "condition" } = {}) {
  const deadline = Date.now() + timeoutMs;
  let lastVal;
  while (Date.now() < deadline) {
    lastVal = await fn();
    if (lastVal) return lastVal;
    await sleep(intervalMs);
  }
  throw new Error(`Timed out waiting for ${label} (last=${JSON.stringify(lastVal)})`);
}

async function run() {
  const assetStats = verifyStaticAssets();
  const chromePath = resolveChromiumExecutable({ required: true });
  const { server, baseUrl } = await startStaticServer();
  const browser = await connectCdp(chromePath);

  const checks = [];
  const pass = (name) => checks.push(name);

  try {
    const { cdp, evalPage, errors } = browser;
    await cdp("Page.addScriptToEvaluateOnNewDocument", {
      source: `
        window.morrow = {
          on() { return () => {}; },
          invoke: async () => null,
        };
      `,
    });

    await cdp("Page.navigate", { url: `${baseUrl}/renderer/index.html` });
    await waitFor(
      () => evalPage(`typeof wire === "function" && typeof window.morrowCursorCompanion === "object"`),
      { timeoutMs: 8000, label: "renderer scripts loaded" }
    );

    await evalPage(`
      wire();
      state.prefs.theme = "light";
      state.prefs.accent = "#193c34";
    `);

    // 1. Fresh boot defaults to "off": 0 #cursor-companion DOM nodes, 0 rAF, 0 listeners, even after pointermove.
    const freshBoot = await evalPage(`(() => {
      syncCursorCompanionSettingsUi();
      return {
        debug: window.morrowCursorCompanion.getDebugState(),
        domExists: !!document.getElementById("cursor-companion"),
        selectValue: document.getElementById("pref-cursor-companion")?.value || "",
      };
    })()`);
    assert.equal(freshBoot.debug.pref, "off", "Fresh boot default companion pref must be off");
    assert.equal(freshBoot.debug.active, false, "Fresh boot companion must be inactive");
    assert.equal(freshBoot.debug.state, "off", "Fresh boot companion state must be off");
    assert.equal(freshBoot.debug.rafId, 0, "Fresh boot companion must have rafId === 0");
    assert.equal(freshBoot.debug.frameCount, 0, "Fresh boot companion must have 0 frames");
    assert.equal(freshBoot.debug.listenersBound, false, "Fresh boot companion must bind 0 runtime listeners");
    assert.equal(freshBoot.domExists, false, "Fresh boot must mount 0 #cursor-companion DOM nodes");
    assert.equal(freshBoot.selectValue, "off", "Settings select must reflect default off preference");

    // Moving pointer while default off must keep 0 DOM nodes and 0 rAF timers.
    await cdp("Input.dispatchMouseEvent", { type: "mouseMoved", x: 320, y: 260 });
    await sleep(80);
    const afterOffMove = await evalPage(`(() => ({
      debug: window.morrowCursorCompanion.getDebugState(),
      domExists: !!document.getElementById("cursor-companion"),
    }))()`);
    assert.equal(afterOffMove.debug.active, false);
    assert.equal(afterOffMove.debug.rafId, 0);
    assert.equal(afterOffMove.debug.frameCount, 0);
    assert.equal(afterOffMove.domExists, false, "Pointer movement while off must not mount #cursor-companion");
    pass("fresh-boot-default-off");

    // 1b. Opting into "morrow" via #pref-cursor-companion mounts companion cleanly in resting state with 0 rAF.
    await evalPage(`(() => {
      const sel = document.getElementById("pref-cursor-companion");
      sel.value = "morrow";
      sel.dispatchEvent(new Event("change", { bubbles: true }));
    })()`);
    const morrowState = await waitFor(async () => {
      const info = await evalPage(`(() => {
        const s = window.morrowCursorCompanion.getDebugState();
        const img = document.querySelector("#cursor-companion .cursor-companion-img");
        return img && img.complete && img.naturalWidth > 0 ? {
          ...s,
          naturalWidth: img.naturalWidth,
          status: document.getElementById("pref-save-status-pref-cursor-companion")?.textContent || "",
        } : null;
      })()`);
      return info;
    }, { label: "opt-in morrow rest image loaded" });
    assert.equal(morrowState.pref, "morrow", "Opt-in companion must be morrow");
    assert.equal(morrowState.active, true, "Opt-in companion must be active");
    assert.equal(morrowState.state, "resting", "Opt-in companion must start in resting state");
    assert.equal(morrowState.rafId, 0, "Opt-in resting companion must have rafId === 0");
    assert.equal(morrowState.isWalkSrc, false, "Opt-in resting companion must use static PNG");
    assert.ok(morrowState.src.endsWith("morrow-rest.png"), `Expected morrow-rest.png, got ${morrowState.src}`);
    assert.equal(morrowState.status, "Saved.", "Selecting morrow must report Saved.");
    pass("opt-in-morrow-loaded");

    // 2. All 7 built-in pets load cleanly via Settings select & show Saved.
    for (const pet of BUILTIN_PETS) {
      await evalPage(`(() => {
        const sel = document.getElementById("pref-cursor-companion");
        sel.value = ${JSON.stringify(pet)};
        sel.dispatchEvent(new Event("change", { bubbles: true }));
      })()`);
      const loaded = await waitFor(
        () => evalPage(`(() => {
          const s = window.morrowCursorCompanion.getDebugState();
          const img = document.querySelector("#cursor-companion .cursor-companion-img");
          return s.pref === ${JSON.stringify(pet)} && img && img.complete && img.naturalWidth > 0
            ? { src: s.src, naturalWidth: img.naturalWidth, status: document.getElementById("pref-save-status-pref-cursor-companion")?.textContent || "" }
            : null;
        })()`),
        { label: `pet ${pet} loaded` }
      );
      assert.ok(loaded.src.endsWith(`${pet}-rest.png`), `Expected ${pet}-rest.png, got ${loaded.src}`);
      assert.equal(loaded.status, "Saved.", `Expected Saved. status for ${pet}`);
    }
    pass("all-7-builtin-pets-loaded");

    // Switch back to morrow for motion/flip/sleep checks.
    await evalPage(`window.morrowCursorCompanion.setPreference("morrow")`);

    // 3. Chase, flip across 6px deadzone, and arrive -> rafId === 0, PNG swap, 0 frames over 300ms.
    await cdp("Input.dispatchMouseEvent", { type: "mouseMoved", x: 180, y: 200 });
    const walkingLeft = await waitFor(
      () => evalPage(`(() => {
        const s = window.morrowCursorCompanion.getDebugState();
        return s.state === "walking" && s.isWalkSrc && s.facingLeft ? s : null;
      })()`),
      { label: "walking left toward (180,200)" }
    );
    assert.ok(walkingLeft.src.endsWith("morrow-walk.gif"), `Expected walk GIF, got ${walkingLeft.src}`);

    // Wait until it arrives and rests.
    const rested = await waitFor(
      () => evalPage(`(() => {
        const s = window.morrowCursorCompanion.getDebugState();
        return s.state === "resting" && s.rafId === 0 && !s.isWalkSrc ? s : null;
      })()`),
      { timeoutMs: 5000, label: "companion arrives and rests" }
    );
    assert.ok(rested.src.endsWith("morrow-rest.png"), `Expected rest PNG on arrival, got ${rested.src}`);
    const framesAtRest = rested.frameCount;
    await sleep(320);
    const framesAfterIdle = await evalPage(`window.morrowCursorCompanion.getDebugState().frameCount`);
    assert.equal(framesAfterIdle, framesAtRest, "Idle companion must consume 0 animation frames");

    // Move right far away -> flips back to facingLeft === false.
    await cdp("Input.dispatchMouseEvent", { type: "mouseMoved", x: 960, y: 260 });
    const walkingRight = await waitFor(
      () => evalPage(`(() => {
        const s = window.morrowCursorCompanion.getDebugState();
        return s.state === "walking" && !s.facingLeft ? s : null;
      })()`),
      { label: "walking right with facingLeft=false" }
    );
    assert.equal(walkingRight.facingLeft, false);

    // Wait until resting, then move cursor near companion center to ensure no left/right oscillation.
    const restedBeforeCenter = await waitFor(
      () => evalPage(`(() => {
        const s = window.morrowCursorCompanion.getDebugState();
        return s.state === "resting" && s.rafId === 0 && !s.isWalkSrc ? s : null;
      })()`),
      { timeoutMs: 5000, label: "resting before center-hover check" }
    );
    const centerX = Math.round(restedBeforeCenter.x + 22);
    const centerY = Math.round(restedBeforeCenter.y + 22);
    await cdp("Input.dispatchMouseEvent", { type: "mouseMoved", x: centerX + 8, y: centerY });
    const settledAfterCenter = await waitFor(
      () => evalPage(`(() => {
        const s = window.morrowCursorCompanion.getDebugState();
        return s.state === "resting" && s.rafId === 0 && !s.isWalkSrc ? s : null;
      })()`),
      { timeoutMs: 4000, label: "converge to resting after center-hover" }
    );
    const centerRestFrames = settledAfterCenter.frameCount;
    await sleep(260);
    const centerIdleFrames = await evalPage(`window.morrowCursorCompanion.getDebugState().frameCount`);
    assert.equal(centerIdleFrames, centerRestFrames, "Center-hover must converge to 0 idle frames without oscillation");
    pass("chase-flip-and-zero-cpu-rest");

    // 4. pointerleave / blur / visibilitychange immediate sleep.
    await evalPage(`document.dispatchEvent(new Event("pointerleave"))`);
    const afterLeave = await evalPage(`window.morrowCursorCompanion.getDebugState()`);
    assert.equal(afterLeave.rafId, 0, "pointerleave must cancel rAF immediately");
    assert.equal(afterLeave.isWalkSrc, false, "pointerleave must switch to static PNG");

    await cdp("Input.dispatchMouseEvent", { type: "mouseMoved", x: 140, y: 600 });
    await waitFor(() => evalPage(`window.morrowCursorCompanion.getDebugState().state === "walking"`), { label: "walk before blur" });
    await evalPage(`window.dispatchEvent(new Event("blur"))`);
    const afterBlur = await evalPage(`window.morrowCursorCompanion.getDebugState()`);
    assert.equal(afterBlur.rafId, 0, "blur must cancel rAF immediately");
    assert.equal(afterBlur.isWalkSrc, false, "blur must switch to static PNG");

    await cdp("Input.dispatchMouseEvent", { type: "mouseMoved", x: 1000, y: 180 });
    await waitFor(() => evalPage(`window.morrowCursorCompanion.getDebugState().state === "walking"`), { label: "walk before visibility hidden" });
    await evalPage(`(() => {
      Object.defineProperty(document, "hidden", { configurable: true, get: () => true });
      document.dispatchEvent(new Event("visibilitychange"));
    })()`);
    const afterHidden = await evalPage(`window.morrowCursorCompanion.getDebugState()`);
    assert.equal(afterHidden.rafId, 0, "visibilitychange hidden must cancel rAF");
    assert.equal(afterHidden.hidden, true, "visibilitychange hidden must hide container");
    assert.equal(afterHidden.isWalkSrc, false, "visibilitychange hidden must switch to static PNG");
    await evalPage(`(() => {
      Object.defineProperty(document, "hidden", { configurable: true, get: () => false });
      document.dispatchEvent(new Event("visibilitychange"));
    })()`);
    const afterVisible = await evalPage(`window.morrowCursorCompanion.getDebugState()`);
    assert.equal(afterVisible.hidden, false, "visibilitychange visible must restore container");
    assert.equal(afterVisible.isWalkSrc, false, "visibilitychange visible must stay on static PNG until pointermove");

    // External dragenter without drop -> dragleave (or mouseMoved) must unlock chasing.
    await evalPage(`window.dispatchEvent(new Event("dragenter"))`);
    const duringDrag = await evalPage(`window.morrowCursorCompanion.getDebugState()`);
    assert.equal(duringDrag.isDragging, true, "dragenter must set isDragging=true");
    assert.equal(duringDrag.rafId, 0, "dragenter must stop rAF");
    await evalPage(`window.dispatchEvent(new Event("dragleave"))`);
    const afterDragLeave = await evalPage(`window.morrowCursorCompanion.getDebugState()`);
    assert.equal(afterDragLeave.isDragging, false, "dragleave without relatedTarget must clear isDragging");
    await cdp("Input.dispatchMouseEvent", { type: "mouseMoved", x: 180, y: 640 });
    const resumedAfterDrag = await waitFor(
      () => evalPage(`(() => {
        const s = window.morrowCursorCompanion.getDebugState();
        return s.state === "walking" && !s.isDragging ? s : null;
      })()`),
      { label: "resume chasing after dragenter+dragleave without drop" }
    );
    assert.equal(resumedAfterDrag.state, "walking");
    await evalPage(`document.dispatchEvent(new Event("pointerleave"))`);
    pass("leave-blur-visibility-sleep");

    // 5. Custom GIF import: reject invalid magic bytes, reject >512KiB, accept valid GIF + extract PNG rest frame, then Remove.
    const validGifBase64 = fs.readFileSync(path.join(root, "renderer", "assets", "cursor-pets", "morrow-walk.gif")).toString("base64");
    const invalidRes = await evalPage(`(async () => {
      const input = document.getElementById("pref-cursor-companion-file");
      const dt = new DataTransfer();
      dt.items.add(new File([new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])], "fake.gif", { type: "image/gif" }));
      input.files = dt.files;
      input.dispatchEvent(new Event("change", { bubbles: true }));
      await new Promise((r) => setTimeout(r, 80));
      return {
        pref: window.morrowCursorCompanion.getPreference(),
        err: document.getElementById("pref-cursor-companion-custom-status").textContent,
        errHidden: document.getElementById("pref-cursor-companion-custom-status").hidden,
      };
    })()`);
    assert.equal(invalidRes.pref, "morrow", "Invalid GIF must not overwrite existing preference");
    assert.equal(invalidRes.errHidden, false, "Invalid GIF must show inline error");
    assert.match(invalidRes.err, /GIF87a|GIF89a/i);

    const oversizedRes = await evalPage(`(async () => {
      const bytes = new Uint8Array(513 * 1024);
      bytes.set([0x47, 0x49, 0x46, 0x38, 0x39, 0x61]); // GIF89a header, > 512 KiB
      const input = document.getElementById("pref-cursor-companion-file");
      const dt = new DataTransfer();
      dt.items.add(new File([bytes], "huge.gif", { type: "image/gif" }));
      input.files = dt.files;
      input.dispatchEvent(new Event("change", { bubbles: true }));
      await new Promise((r) => setTimeout(r, 80));
      return {
        pref: window.morrowCursorCompanion.getPreference(),
        err: document.getElementById("pref-cursor-companion-custom-status").textContent,
      };
    })()`);
    assert.equal(oversizedRes.pref, "morrow", "Oversized GIF must not overwrite existing preference");
    assert.match(oversizedRes.err, /512 KiB/i);

    const validImportRes = await evalPage(`(async () => {
      const bin = atob(${JSON.stringify(validGifBase64)});
      const bytes = new Uint8Array(bin.length);
      for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
      const input = document.getElementById("pref-cursor-companion-file");
      const dt = new DataTransfer();
      dt.items.add(new File([bytes], "my-pet.gif", { type: "image/gif" }));
      input.files = dt.files;
      input.dispatchEvent(new Event("change", { bubbles: true }));
      const deadline = Date.now() + 3000;
      while (Date.now() < deadline && window.morrowCursorCompanion.getPreference() !== "custom") {
        await new Promise((r) => setTimeout(r, 40));
      }
      const custom = window.morrowCursorCompanion.getCustomGif();
      const debug = window.morrowCursorCompanion.getDebugState();
      return {
        pref: window.morrowCursorCompanion.getPreference(),
        selectValue: document.getElementById("pref-cursor-companion").value,
        removeHidden: document.getElementById("pref-cursor-companion-remove").hidden,
        previewHidden: document.getElementById("pref-cursor-companion-preview").hidden,
        name: custom?.name,
        walkPrefix: custom?.walkDataUrl?.slice(0, 22),
        restPrefix: custom?.restDataUrl?.slice(0, 22),
        debugSrcPrefix: debug.src.slice(0, 22),
        rafId: debug.rafId,
      };
    })()`);
    assert.equal(validImportRes.pref, "custom");
    assert.equal(validImportRes.selectValue, "custom");
    assert.equal(validImportRes.removeHidden, false);
    assert.equal(validImportRes.previewHidden, false);
    assert.equal(validImportRes.name, "my-pet.gif");
    assert.equal(validImportRes.walkPrefix, "data:image/gif;base64,");
    assert.equal(validImportRes.restPrefix, "data:image/png;base64,");
    assert.equal(validImportRes.debugSrcPrefix, "data:image/png;base64,", "Custom GIF resting state must use extracted PNG first frame");
    assert.equal(validImportRes.rafId, 0);

    // Move mouse to confirm custom GIF walks with data:image/gif and rests back to data:image/png.
    await cdp("Input.dispatchMouseEvent", { type: "mouseMoved", x: 220, y: 500 });
    const customWalk = await waitFor(
      () => evalPage(`(() => {
        const s = window.morrowCursorCompanion.getDebugState();
        return s.state === "walking" && s.src.startsWith("data:image/gif;base64,") ? s : null;
      })()`),
      { label: "custom GIF walking" }
    );
    assert.equal(customWalk.isWalkSrc, true);
    await evalPage(`document.dispatchEvent(new Event("pointerleave"))`);
    const customRest = await evalPage(`window.morrowCursorCompanion.getDebugState()`);
    assert.ok(customRest.src.startsWith("data:image/png;base64,"), "Custom GIF must return to extracted PNG on leave");
    assert.equal(customRest.rafId, 0);

    // Remove custom GIF while active pref is "custom" -> reverts to default "off" and clears custom storage key.
    const afterRemove = await evalPage(`(() => {
      document.getElementById("pref-cursor-companion-remove").click();
      return {
        pref: window.morrowCursorCompanion.getPreference(),
        domExists: !!document.getElementById("cursor-companion"),
        customKey: localStorage.getItem(window.morrowCursorCompanion.CUSTOM_STORAGE_KEY),
        customDisabled: document.querySelector('#pref-cursor-companion option[value="custom"]').disabled,
        removeHidden: document.getElementById("pref-cursor-companion-remove").hidden,
      };
    })()`);
    assert.equal(afterRemove.pref, "off");
    assert.equal(afterRemove.domExists, false);
    assert.equal(afterRemove.customKey, null);
    assert.equal(afterRemove.customDisabled, true);
    assert.equal(afterRemove.removeHidden, true);

    // Small (<88x88) custom GIF must extract exact natural dimensions without transparent padding,
    // and removing it while another pref ("cat") is selected must preserve "cat".
    const smallGifAndPreservePref = await evalPage(`(async () => {
      // Minimal valid 2x2 GIF89a (1x1/2x2)
      const smallGifBytes = new Uint8Array([
        0x47,0x49,0x46,0x38,0x39,0x61, 0x02,0x00, 0x02,0x00, 0x80,0x00,0x00,
        0xff,0x00,0x00, 0x00,0x00,0x00, 0x2c,0x00,0x00,0x00,0x00, 0x02,0x00,0x02,0x00,0x00,
        0x02,0x02,0x4c,0x01,0x00, 0x3b
      ]);
      const file = new File([smallGifBytes], "tiny.gif", { type: "image/gif" });
      const imported = await window.morrowCursorCompanion.importCustomGif(file);
      const dims = await new Promise((resolve, reject) => {
        const im = new Image();
        im.onload = () => resolve({ w: im.naturalWidth, h: im.naturalHeight });
        im.onerror = () => reject(new Error("failed to load extracted rest PNG"));
        im.src = imported.custom.restDataUrl;
      });
      window.morrowCursorCompanion.setPreference("cat");
      window.morrowCursorCompanion.removeCustomGif();
      const preservedPref = window.morrowCursorCompanion.getPreference();
      window.morrowCursorCompanion.setPreference("morrow");
      return { dims, preservedPref };
    })()`);
    assert.equal(smallGifAndPreservePref.dims.w, 2, "Small custom GIF rest PNG width must not pad to 88");
    assert.equal(smallGifAndPreservePref.dims.h, 2, "Small custom GIF rest PNG height must not pad to 88");
    assert.equal(smallGifAndPreservePref.preservedPref, "cat", "Removing custom GIF when another pet is active must preserve current preference");
    pass("custom-gif-import-validation-and-remove");

    // 6. Suggested Prompt copy button.
    const copyRes = await evalPage(`(async () => {
      let copied = "";
      Object.defineProperty(navigator, "clipboard", {
        configurable: true,
        value: { writeText: async (text) => { copied = text; } },
      });
      document.getElementById("pref-cursor-companion-copy-prompt").click();
      await new Promise((r) => setTimeout(r, 40));
      return {
        copied,
        status: document.getElementById("pref-cursor-companion-copy-status").textContent,
        hidden: document.getElementById("pref-cursor-companion-copy-status").hidden,
      };
    })()`);
    assert.ok(copyRes.copied.includes("88x88") && copyRes.copied.includes("GIF"), `Unexpected copied prompt: ${copyRes.copied}`);
    assert.equal(copyRes.status, "Copied.");
    assert.equal(copyRes.hidden, false);
    pass("suggested-prompt-copy");

    // 7. Zero interaction interference + <dialog> Top-Layer visibility.
    const btnRect = await evalPage(`(() => {
      const btn = document.getElementById("settings-open");
      const r = btn.getBoundingClientRect();
      const pet = document.getElementById("cursor-companion");
      pet.style.transform = "translate3d(" + r.left + "px, " + r.top + "px, 0)";
      const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
      return {
        cx: r.left + r.width / 2,
        cy: r.top + r.height / 2,
        hitIsCompanion: !!(hit && hit.closest("#cursor-companion")),
        pointerEvents: getComputedStyle(pet).pointerEvents,
      };
    })()`);
    assert.equal(btnRect.hitIsCompanion, false, "Cursor companion must never intercept hit-testing");
    assert.equal(btnRect.pointerEvents, "none", "Cursor companion must have pointer-events: none");

    // Open Settings <dialog> via real mouse click through the companion's coordinates.
    await cdp("Input.dispatchMouseEvent", { type: "mousePressed", x: btnRect.cx, y: btnRect.cy, button: "left", clickCount: 1 });
    await cdp("Input.dispatchMouseEvent", { type: "mouseReleased", x: btnRect.cx, y: btnRect.cy, button: "left", clickCount: 1 });
    const dialogState = await waitFor(
      () => evalPage(`(() => {
        const dlg = document.getElementById("settings");
        if (!dlg || !dlg.open) return null;
        const s = window.morrowCursorCompanion.getDebugState();
        const pet = document.getElementById("cursor-companion");
        return {
          open: dlg.open,
          petHidden: s.hidden,
          popoverOpen: s.popoverOpen,
          zIndex: getComputedStyle(pet).zIndex,
          activeInCompanion: !!(document.activeElement && document.activeElement.closest("#cursor-companion")),
        };
      })()`),
      { label: "settings dialog opened by real click" }
    );
    assert.equal(dialogState.open, true);
    assert.equal(dialogState.petHidden, false);
    assert.equal(dialogState.popoverOpen, true, "Companion must remain in Top Layer popover above modal <dialog>");
    assert.equal(dialogState.activeInCompanion, false, "Companion must never steal focus");

    // Verify companion actively dodges open <dialog> bounds even when pointer moves inside the dialog.
    const dlgCenter = await evalPage(`(() => {
      const r = document.getElementById("settings").getBoundingClientRect();
      return { cx: Math.round(r.left + r.width / 2), cy: Math.round(r.top + r.height / 2) };
    })()`);
    await cdp("Input.dispatchMouseEvent", { type: "mouseMoved", x: dlgCenter.cx, y: dlgCenter.cy });
    const dialogDodge = await waitFor(
      () => evalPage(`(() => {
        const s = window.morrowCursorCompanion.getDebugState();
        if (s.rafId !== 0) return null;
        const pet = document.getElementById("cursor-companion").getBoundingClientRect();
        const dlg = document.getElementById("settings").getBoundingClientRect();
        const overlaps = pet.left < dlg.right && pet.right > dlg.left && pet.top < dlg.bottom && pet.bottom > dlg.top;
        return { overlaps, pet, dlg, state: s.state, rafId: s.rafId };
      })()`),
      { timeoutMs: 4000, label: "companion dodges open settings dialog" }
    );
    assert.equal(dialogDodge.overlaps, false, `Companion must not overlap open <dialog>: ${JSON.stringify(dialogDodge)}`);

    // Show #notice (Undo send toast) while #settings dialog is open and verify 0 overlap with BOTH.
    await evalPage(`(() => {
      const notice = document.getElementById("notice");
      const status = document.getElementById("status");
      const undoSend = document.getElementById("undo-send");
      notice.classList.remove("is-dismissing");
      status.textContent = "Sending email...";
      undoSend.hidden = false;
    })()`);
    const bothDodge = await waitFor(
      () => evalPage(`(() => {
        const notice = document.getElementById("notice").getBoundingClientRect();
        if (notice.width <= 0 || notice.height <= 0) return null;
        const pet = document.getElementById("cursor-companion").getBoundingClientRect();
        const dlg = document.getElementById("settings").getBoundingClientRect();
        const overlapsNotice = pet.left < notice.right && pet.right > notice.left && pet.top < notice.bottom && pet.bottom > notice.top;
        const overlapsDlg = pet.left < dlg.right && pet.right > dlg.left && pet.top < dlg.bottom && pet.bottom > dlg.top;
        return { overlapsNotice, overlapsDlg, pet, notice, dlg };
      })()`),
      { timeoutMs: 3000, label: "companion dodges simultaneous #notice and open <dialog>" }
    );
    assert.equal(bothDodge.overlapsNotice, false, `Companion must not overlap #notice while dialog open: ${JSON.stringify(bothDodge)}`);
    assert.equal(bothDodge.overlapsDlg, false, `Companion must not overlap <dialog> while #notice visible: ${JSON.stringify(bothDodge)}`);

    // Press Escape to close dialog (verifying popover="manual" does not intercept Escape).
    await cdp("Input.dispatchKeyEvent", { type: "keyDown", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27 });
    await cdp("Input.dispatchKeyEvent", { type: "keyUp", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27 });
    await waitFor(() => evalPage(`!document.getElementById("settings").open`), { label: "settings dialog closed via Escape" });
    pass("passthrough-and-dialog-dodge");

    // 7b. Move pointer directly onto #notice Undo send button and verify companion dodges #notice with 0 overlap and 0 idle rAF.
    const noticeCenter = await evalPage(`(() => {
      const r = document.getElementById("notice").getBoundingClientRect();
      return { cx: Math.round(r.left + r.width / 2), cy: Math.round(r.top + r.height / 2) };
    })()`);
    await cdp("Input.dispatchMouseEvent", { type: "mouseMoved", x: noticeCenter.cx, y: noticeCenter.cy });
    const noticeDodge = await waitFor(
      () => evalPage(`(() => {
        const s = window.morrowCursorCompanion.getDebugState();
        if (s.rafId !== 0) return null;
        const pet = document.getElementById("cursor-companion").getBoundingClientRect();
        const notice = document.getElementById("notice").getBoundingClientRect();
        const overlaps = pet.left < notice.right && pet.right > notice.left && pet.top < notice.bottom && pet.bottom > notice.top;
        return { overlaps, pet, notice, rafId: s.rafId, isWalkSrc: s.isWalkSrc };
      })()`),
      { timeoutMs: 4000, label: "companion dodges #notice Undo send toast" }
    );
    assert.equal(noticeDodge.overlaps, false, `Companion must not overlap #notice: ${JSON.stringify(noticeDodge)}`);
    assert.equal(noticeDodge.rafId, 0);
    assert.equal(noticeDodge.isWalkSrc, false);

    // Clear #notice toast.
    await evalPage(`(() => {
      document.getElementById("status").textContent = "";
      document.getElementById("undo-send").hidden = true;
    })()`);
    pass("notice-undo-send-dodge");

    // 7c. Full occlusion in 960x720 with open <dialog> -> resize to 1280x800 -> close <dialog> -> pointermove resumes walking (never stuck dormant).
    await cdp("Emulation.setDeviceMetricsOverride", {
      width: 960,
      height: 720,
      deviceScaleFactor: 1,
      mobile: false,
    });
    await evalPage(`(() => {
      window.dispatchEvent(new Event("resize"));
      const dlg = document.getElementById("settings");
      if (!dlg.open) dlg.showModal();
    })()`);
    const occludedAt960 = await waitFor(
      () => evalPage(`(() => {
        const s = window.morrowCursorCompanion.getDebugState();
        return s.occludedByObstacles && s.hidden && s.state === "dormant" && s.rafId === 0 ? s : null;
      })()`),
      { timeoutMs: 4000, label: "companion hides cleanly when #settings fully occludes 960x720 viewport" }
    );
    assert.equal(occludedAt960.occludedByObstacles, true);
    assert.equal(occludedAt960.hidden, true);
    assert.equal(occludedAt960.state, "dormant");

    await cdp("Emulation.setDeviceMetricsOverride", {
      width: 1280,
      height: 800,
      deviceScaleFactor: 1,
      mobile: false,
    });
    await evalPage(`window.dispatchEvent(new Event("resize"))`);
    const restoredAt1280 = await waitFor(
      () => evalPage(`(() => {
        const s = window.morrowCursorCompanion.getDebugState();
        return !s.occludedByObstacles && !s.hidden && s.state === "resting" ? s : null;
      })()`),
      { timeoutMs: 4000, label: "companion restores to resting after widening 960x720 -> 1280x800" }
    );
    assert.equal(restoredAt1280.state, "resting", "Widening viewport from occluded state must restore state from dormant to resting");

    await cdp("Input.dispatchKeyEvent", { type: "keyDown", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27 });
    await cdp("Input.dispatchKeyEvent", { type: "keyUp", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27 });
    await waitFor(() => evalPage(`!document.getElementById("settings").open`), { label: "settings dialog closed after resize recovery" });

    // Dispatch pointermove far from current companion coordinates and verify walking resumes cleanly.
    const farTarget = await evalPage(`(() => {
      const s = window.morrowCursorCompanion.getDebugState();
      return { x: s.x > 640 ? 180 : 1060, y: s.y > 400 ? 160 : 620 };
    })()`);
    await cdp("Input.dispatchMouseEvent", { type: "mouseMoved", x: farTarget.x, y: farTarget.y });
    const resumedWalk = await waitFor(
      () => evalPage(`(() => {
        const s = window.morrowCursorCompanion.getDebugState();
        return s.state === "walking" && s.isWalkSrc ? s : null;
      })()`),
      { timeoutMs: 4000, label: "companion resumes walking after resize recovery and dialog close" }
    );
    assert.equal(resumedWalk.state, "walking");
    assert.equal(resumedWalk.isWalkSrc, true);
    await evalPage(`document.dispatchEvent(new Event("pointerleave"))`);
    await cdp("Emulation.setDeviceMetricsOverride", {
      width: 1280,
      height: 840,
      deviceScaleFactor: 1,
      mobile: false,
    });
    await evalPage(`window.dispatchEvent(new Event("resize"))`);
    pass("occlusion-resize-recovery-resumes-walking");

    // 8. Dual Reduced Motion (prefers-reduced-motion: reduce and data-reduced-motion="1"): cleanly hidden + 0 idle CPU/GIF.
    await cdp("Emulation.setEmulatedMedia", {
      features: [{ name: "prefers-reduced-motion", value: "reduce" }],
    });
    await sleep(60);
    await cdp("Input.dispatchMouseEvent", { type: "mouseMoved", x: 100, y: 100 });
    await sleep(80);
    const rmMedia = await evalPage(`(() => {
      const s = window.morrowCursorCompanion.getDebugState();
      const pet = document.getElementById("cursor-companion");
      return { ...s, display: pet ? getComputedStyle(pet).display : "none" };
    })()`);
    assert.equal(rmMedia.reducedMotion, true, "Media prefers-reduced-motion must enable reducedMotion");
    assert.equal(rmMedia.hidden, true, "Media prefers-reduced-motion must hide companion");
    assert.equal(rmMedia.popoverOpen, false, "Media prefers-reduced-motion must close popover");
    assert.equal(rmMedia.display, "none", "Media prefers-reduced-motion must compute display: none");
    assert.equal(rmMedia.rafId, 0, "Media reducedMotion must keep rafId === 0");
    assert.equal(rmMedia.isWalkSrc, false, "Media reducedMotion must use static PNG");

    await cdp("Emulation.setEmulatedMedia", {
      features: [{ name: "prefers-reduced-motion", value: "no-preference" }],
    });
    await waitFor(
      () => evalPage(`(() => {
        const s = window.morrowCursorCompanion.getDebugState();
        return !s.reducedMotion && !s.hidden ? s : null;
      })()`),
      { label: "companion restores after media reduced-motion clears" }
    );

    await evalPage(`document.documentElement.setAttribute("data-reduced-motion", "1")`);
    await sleep(60);
    await cdp("Input.dispatchMouseEvent", { type: "mouseMoved", x: 900, y: 700 });
    await sleep(80);
    const rmAttr = await evalPage(`(() => {
      const s = window.morrowCursorCompanion.getDebugState();
      const pet = document.getElementById("cursor-companion");
      return { ...s, display: pet ? getComputedStyle(pet).display : "none" };
    })()`);
    assert.equal(rmAttr.reducedMotion, true, "data-reduced-motion=1 must enable reducedMotion");
    assert.equal(rmAttr.hidden, true, "data-reduced-motion=1 must hide companion");
    assert.equal(rmAttr.popoverOpen, false, "data-reduced-motion=1 must close popover");
    assert.equal(rmAttr.display, "none", "data-reduced-motion=1 must compute display: none");
    assert.equal(rmAttr.rafId, 0, "data-reduced-motion=1 must keep rafId === 0");
    assert.equal(rmAttr.isWalkSrc, false, "data-reduced-motion=1 must use static PNG");
    await evalPage(`document.documentElement.removeAttribute("data-reduced-motion")`);
    await waitFor(
      () => evalPage(`(() => {
        const s = window.morrowCursorCompanion.getDebugState();
        return !s.reducedMotion && !s.hidden ? s : null;
      })()`),
      { label: "companion restores after data-reduced-motion clears" }
    );
    pass("dual-reduced-motion");

    // 9. Off mode leaves zero footprint.
    await evalPage(`window.morrowCursorCompanion.setPreference("off")`);
    const offState = await evalPage(`(() => ({
      debug: window.morrowCursorCompanion.getDebugState(),
      domExists: !!document.getElementById("cursor-companion"),
    }))()`);
    assert.equal(offState.debug.active, false);
    assert.equal(offState.debug.rafId, 0);
    assert.equal(offState.debug.listenersBound, false);
    assert.equal(offState.domExists, false, "Off mode must remove #cursor-companion from DOM");
    pass("off-zero-footprint");

    assert.deepEqual(errors, [], `Unexpected browser console/page errors: ${errors.join("; ")}`);
    console.log(
      `cursor-companion-browser-ok (${checks.length} checks passed; ${assetStats.count} assets, ${(assetStats.totalBytes / 1024).toFixed(1)} KiB)`
    );
  } finally {
    await browser.close();
    server.close();
  }
}

const guard = setTimeout(() => {
  console.error(`check-cursor-companion-browser timed out after ${OVERALL_TIMEOUT_MS}ms`);
  process.exit(124);
}, OVERALL_TIMEOUT_MS);
guard.unref?.();

run()
  .then(() => clearTimeout(guard))
  .catch((err) => {
    clearTimeout(guard);
    console.error(err);
    process.exit(1);
  });
