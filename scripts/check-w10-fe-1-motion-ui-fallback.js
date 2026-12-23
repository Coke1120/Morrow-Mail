#!/usr/bin/env node
"use strict";

const assert = require("assert");
const fs = require("fs");
const path = require("path");
const vm = require("vm");
const esbuild = require("esbuild");
const { JSDOM } = require("jsdom");

const root = path.join(__dirname, "..");
const motionUiPath = path.join(root, "renderer", "motion-ui.js");

function buildWithCustomMotion(src) {
  const transformed = esbuild.transformSync(src, {
    loader: "js",
    format: "cjs",
    target: "es2022",
  });
  return transformed.code;
}

function createHarness({ reducedMotion = false, animateImpl } = {}) {
  const dom = new JSDOM("<!doctype html><html><body></body></html>", {
    url: "http://127.0.0.1/",
    runScripts: "outside-only",
  });
  const { window } = dom;
  const { document } = window;
  Object.defineProperty(document, "hidden", { value: false, configurable: true });
  let reduced = !!reducedMotion;
  const listeners = new Set();

  window.matchMedia = () => ({
    get matches() { return reduced; },
    addEventListener(type, fn) { if (type === "change") listeners.add(fn); },
    removeEventListener(type, fn) { if (type === "change") listeners.delete(fn); },
  });
  window.requestAnimationFrame = (cb) => setTimeout(() => cb(Date.now()), 0);
  window.cancelAnimationFrame = (id) => clearTimeout(id);

  window.Element.prototype.getAnimations = function () {
    return this._anims || [];
  };
  window.HTMLDialogElement = window.HTMLDialogElement || window.HTMLElement;
  window.HTMLDialogElement.prototype.showModal = function () {
    this.open = true;
    this.setAttribute("open", "");
  };
  window.HTMLDialogElement.prototype.close = function () {
    this.open = false;
    this.removeAttribute("open");
    this.dispatchEvent(new window.Event("close"));
  };

  const calls = [];
  const motionStub = {
    animate(el, keyframes, options) {
      calls.push({ el, keyframes, options });
      if (typeof animateImpl === "function") {
        return animateImpl(el, keyframes, options);
      }
      return { finished: Promise.resolve(), cancel() {} };
    },
    stagger(step) {
      return (i) => i * step;
    },
    spring: "spring",
  };

  const cjsCode = buildWithCustomMotion(fs.readFileSync(motionUiPath, "utf8"));
  const ctx = dom.getInternalVMContext();
  ctx.require = (id) => {
    if (id === "motion") return motionStub;
    throw new Error(`Unexpected require: ${id}`);
  };
  ctx.module = { exports: {} };
  ctx.exports = ctx.module.exports;
  vm.runInContext(cjsCode, ctx, { filename: "renderer/motion-ui.js" });

  return {
    dom,
    window,
    document,
    calls,
    setReducedMotion(next) {
      reduced = !!next;
      for (const fn of listeners) fn({ matches: reduced });
    },
    close: () => dom.window.close(),
  };
}

async function runChecks() {
  const unhandled = [];
  const onUnhandled = (reason) => unhandled.push(reason);
  process.on("unhandledRejection", onUnhandled);

  try {
    // 1. Synchronous throw from animate(): openModal / dialogIn / enter / fadePane must not throw or leave opacity: 0.
    {
      const f = createHarness({
        animateImpl() {
          throw new Error("WAAPI animate failed synchronously");
        },
      });
      try {
        const dialog = f.document.createElement("dialog");
        f.document.body.appendChild(dialog);
        assert.doesNotThrow(() => f.window.morrowMotion.openModal(dialog), "openModal must not throw when animate() throws");
        assert.equal(dialog.open, true, "dialog must remain open after openModal");
        assert.equal(dialog.style.opacity, "", "dialog must not stay stuck at opacity: 0 after sync animate() throw");
        assert.equal(dialog.dataset.motion, undefined, "dialog must clear data-motion after sync animate() throw");

        const panel = f.document.createElement("div");
        f.document.body.appendChild(panel);
        f.window.morrowMotion.prepare(panel);
        assert.equal(panel.style.opacity, "0", "prepare sets initial opacity: 0");
        assert.doesNotThrow(() => f.window.morrowMotion.enter(panel), "enter must not throw when animate() throws");
        assert.equal(panel.style.opacity, "", "enter must reset opacity after sync animate() throw");
        assert.equal(panel.dataset.motion, undefined, "enter must clear data-motion after sync animate() throw");

        const pane = f.document.createElement("section");
        f.document.body.appendChild(pane);
        pane.style.opacity = "0";
        assert.doesNotThrow(() => f.window.morrowMotion.fadePane(pane, "y"), "fadePane(y) must not throw when animate() throws");
        assert.equal(pane.style.opacity, "", "fadePane(y) must reset opacity after sync animate() throw");
        assert.equal(pane.dataset.motion, undefined, "fadePane(y) must clear data-motion after sync animate() throw");

        pane.style.opacity = "0";
        assert.doesNotThrow(() => f.window.morrowMotion.fadePane(pane, "x"), "fadePane(x) must not throw when animate() throws");
        assert.equal(pane.style.opacity, "", "fadePane(x) must reset opacity after sync animate() throw");
        assert.equal(pane.dataset.motion, undefined, "fadePane(x) must clear data-motion after sync animate() throw");
      } finally {
        f.close();
      }
    }

    // 2. Rejected animation.finished promise: must recover cleanly with zero unhandledRejection.
    {
      const f = createHarness({
        animateImpl() {
          return {
            finished: Promise.reject(new Error("WAAPI animation aborted")),
            cancel() {},
          };
        },
      });
      try {
        const dialog = f.document.createElement("dialog");
        f.document.body.appendChild(dialog);
        f.window.morrowMotion.openModal(dialog);

        const panel = f.document.createElement("div");
        f.document.body.appendChild(panel);
        f.window.morrowMotion.prepare(panel);
        const pEnter = f.window.morrowMotion.enter(panel);

        const pane = f.document.createElement("section");
        f.document.body.appendChild(pane);
        pane.style.opacity = "0";
        const pFade = f.window.morrowMotion.fadePane(pane, "y");

        await Promise.all([pEnter, pFade]);
        await new Promise((r) => setTimeout(r, 20));

        assert.equal(dialog.style.opacity, "", "dialog clears opacity after rejected finished");
        assert.equal(dialog.dataset.motion, undefined, "dialog clears data-motion after rejected finished");
        assert.equal(panel.style.opacity, "", "enter clears opacity after rejected finished");
        assert.equal(panel.dataset.motion, undefined, "enter clears data-motion after rejected finished");
        assert.equal(pane.style.opacity, "", "fadePane clears opacity after rejected finished");
        assert.equal(pane.dataset.motion, undefined, "fadePane clears data-motion after rejected finished");
        assert.equal(unhandled.length, 0, `expected 0 unhandled rejections, got ${unhandled.length}`);
      } finally {
        f.close();
      }
    }

    // 3. Throwing animation.finished getter: must recover cleanly with zero unhandledRejection.
    {
      const f = createHarness({
        animateImpl() {
          return {
            get finished() {
              throw new Error("finished getter failed");
            },
            cancel() {},
          };
        },
      });
      try {
        const dialog = f.document.createElement("dialog");
        f.document.body.appendChild(dialog);
        f.window.morrowMotion.openModal(dialog);
        await new Promise((r) => setTimeout(r, 20));
        assert.equal(dialog.style.opacity, "", "dialog clears opacity when finished getter throws");
        assert.equal(dialog.dataset.motion, undefined, "dialog clears data-motion when finished getter throws");
        assert.equal(unhandled.length, 0, `expected 0 unhandled rejections after throwing getter, got ${unhandled.length}`);
      } finally {
        f.close();
      }
    }

    // 4. Normal animation & reduced-motion paths remain intact.
    {
      const f = createHarness({ reducedMotion: false });
      try {
        const dialog = f.document.createElement("dialog");
        f.document.body.appendChild(dialog);
        f.window.morrowMotion.openModal(dialog);
        assert.equal(f.calls.length, 1, "normal openModal invokes animate once");
        await new Promise((r) => setTimeout(r, 20));
        assert.equal(dialog.style.opacity, "", "normal openModal clears inline opacity on finish");
        assert.equal(dialog.dataset.motion, undefined, "normal openModal clears data-motion on finish");

        f.setReducedMotion(true);
        const callsBefore = f.calls.length;
        const panel = f.document.createElement("div");
        panel.style.opacity = "0";
        f.document.body.appendChild(panel);
        f.window.morrowMotion.enter(panel);
        assert.equal(f.calls.length, callsBefore, "reduced-motion enter skips animate");
        assert.equal(panel.style.opacity, "", "reduced-motion enter clears inline opacity");
      } finally {
        f.close();
      }
    }

    // 5. Real renderer/motion.bundle.js in JSDOM when Element.prototype.animate throws synchronously.
    {
      const bundlePath = path.join(root, "renderer", "motion.bundle.js");
      const dom = new JSDOM("<!doctype html><html><body></body></html>", {
        url: "http://127.0.0.1/",
        runScripts: "outside-only",
      });
      try {
        const { window } = dom;
        const { document } = window;
        Object.defineProperty(document, "hidden", { value: false, configurable: true });
        window.matchMedia = () => ({ matches: false, addEventListener() {}, removeEventListener() {} });
        window.requestAnimationFrame = (cb) => setTimeout(() => cb(Date.now()), 0);
        window.cancelAnimationFrame = (id) => clearTimeout(id);
        window.Element.prototype.getAnimations = () => [];
        window.Element.prototype.animate = () => {
          throw new Error("Simulated WAAPI Element.animate throw");
        };
        window.HTMLDialogElement = window.HTMLDialogElement || window.HTMLElement;
        window.HTMLDialogElement.prototype.showModal = function () {
          this.open = true;
          this.setAttribute("open", "");
        };
        window.HTMLDialogElement.prototype.close = function () {
          this.open = false;
          this.removeAttribute("open");
          this.dispatchEvent(new window.Event("close"));
        };
        vm.runInContext(fs.readFileSync(bundlePath, "utf8"), dom.getInternalVMContext(), {
          filename: "renderer/motion.bundle.js",
        });

        const dialog = document.createElement("dialog");
        document.body.appendChild(dialog);
        assert.doesNotThrow(() => window.morrowMotion.openModal(dialog), "bundle openModal must not throw when Element.animate throws");
        assert.equal(dialog.open, true, "bundle dialog must remain open");
        await new Promise((r) => setTimeout(r, 700));
        assert.equal(dialog.style.opacity, "", "bundle dialog must not stay stuck at opacity: 0");
        assert.equal(dialog.dataset.motion, undefined, "bundle dialog must clear data-motion");
        assert.equal(unhandled.length, 0, `expected 0 unhandled rejections from bundle, got ${unhandled.length}`);
      } finally {
        dom.window.close();
      }
    }

    console.log("PASS check-w10-fe-1-motion-ui-fallback: all 5 suites passed");
  } finally {
    process.off("unhandledRejection", onUnhandled);
  }
}

runChecks().catch((err) => {
  console.error("FAIL check-w10-fe-1-motion-ui-fallback:", err && err.stack ? err.stack : err);
  process.exit(1);
});
