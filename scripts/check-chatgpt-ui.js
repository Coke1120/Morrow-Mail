// Synthetic DOM/VM QA. This does not navigate a browser or exercise native UI.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");

function documentFor(html) {
  const dom = new JSDOM(html, { url: "https://fixture.invalid" });
  const { window } = dom;
  const { document } = window;
  const listeners = new WeakMap();
  const origAdd = window.Element.prototype.addEventListener;
  window.Element.prototype.addEventListener = function (name, cb, opts) {
    if (!listeners.has(this)) listeners.set(this, new Map());
    listeners.get(this).set(name, cb);
    return origAdd.call(this, name, cb, opts);
  };
  window.Element.prototype.fire = async function (name, event = {}) {
    if (name === "click" && this.disabled) return;
    await listeners.get(this)?.get(name)?.({ target: this, preventDefault() {}, ...event });
  };
  Object.defineProperty(window.HTMLSelectElement.prototype, "options", {
    get() { return [...this.querySelectorAll("option")]; },
  });
  return document;
}
async function run() {
  const html = fs.readFileSync(require.resolve("../renderer/index.html"), "utf8");
  const setup = fs.readFileSync(require.resolve("../renderer/ai-setup.html"), "utf8");
  const component = fs.readFileSync(require.resolve("../renderer/chatgpt-settings.js"), "utf8");
  const document = documentFor(html);
  const $ = id => document.getElementById(id);
  const calls = [];
  let callbackWait;
  let config = { authMode: "api_key", baseUrl: "https://synthetic.invalid/v1", model: "original-model", hasKey: true, keyHint: "••••test", chatgptModel: "" };
  let snapshot = { available: true, connected: false, pending: false, accounts: [], activeId: "", backgroundConsent: false };
  let permission = { ready: true, token: "fixture-permission", destination: "https://synthetic.invalid/v1/chat/completions", label: "Synthetic provider", model: "fixture-model", manual: false, background: false,
    disclosure: "Synthetic mail and calendar context", backgroundDisclosure: "Synthetic background tasks" };
  const invoke = async (channel, input) => {
    calls.push({ channel, input });
    if (channel === "host:aiConsentStatus") return { ...permission };
    if (channel === "host:aiConsentGrant") { permission = { ...permission, ...input, token: permission.token + "1" }; return { ...permission }; }
    if (channel === "host:aiConsentRevoke") { permission = { ...permission, manual: false, background: false, token: permission.token + "1" }; return { ...permission }; }
    if (channel === "host:aiGetConfig") return { ...config };
    if (channel === "host:aiSaveConfig") {
      const targetChanged = input.authMode !== config.authMode || input.baseUrl !== config.baseUrl || input.model !== config.model || !!input.apiKey;
      if (targetChanged) permission = { ...permission, manual: false, background: false, token: permission.token + "1" };
      config = { ...config, ...input };
      delete config.apiKey;
      return { ...config };
    }
    if (channel === "host:aiListModels") return { ok: true, models: ["synthetic-sol"], choices: [{ id: "synthetic-sol", name: "Synthetic Sol" }] };
    if (channel === "host:aiTest") return { ok: true, preview: "Synthetic response" };
    if (channel === "host:chatgptStart") snapshot = { ...snapshot, pending: true, phase: "waiting", message: "Waiting in browser" };
    if (channel === "host:chatgptCancel") snapshot = { ...snapshot, pending: false, phase: "cancelled", message: "Sign-in cancelled" };
    if (channel === "host:chatgptCallback") { assert.equal($("chatgpt-callback").value, ""); if (callbackWait) await callbackWait; throw new Error("Synthetic invalid callback"); }
    if (channel === "host:chatgptPreferences") snapshot = { ...snapshot, ...input };
    if (channel === "host:chatgptSignOut") snapshot = { ...snapshot, connected: false, backgroundConsent: false, message: "Signed out locally; remote revocation not confirmed" };
    return structuredClone(snapshot);
  };
  const ui = renderer({ document, window: { morrow: { invoke } }, Event: class { constructor(type) { this.type = type; } },
    setTimeout: () => 1, clearTimeout() {},
  });
  ui.run(component);
  await ui.run("loadAiSettings()");
  assert.deepEqual($("ai-auth-mode").options.map(option => [option.value, option.textContent]),
    [["api_key", "API key / custom endpoint"], ["chatgpt", "Sign in with ChatGPT"]]);
  assert.equal($("ai-auth-mode").getAttribute("aria-describedby"), "ai-auth-mode-help");
  assert.match($("ai-auth-mode-help").textContent, /eligible ChatGPT plan without an API key/);
  assert.equal($("ai-auth-mode").value, "api_key");
  assert.equal($("chatgpt-panel").hidden, true);
  assert.equal($("ai-base").value, config.baseUrl);
  assert.equal(ui.run("aiDirty()"), false);
  assert.ok($("ai-automatic-card"));
  assert.equal($("ai-automatic-card").dataset.state, "off");
  assert.equal($("ai-automatic-badge").textContent, "Off");
  assert.equal($("ai-automatic-badge").dataset.state, "off");
  assert.equal($("ai-automatic-manual").getAttribute("aria-pressed"), "true");
  assert.equal($("ai-automatic-manual").classList.contains("is-active"), true);
  assert.equal($("ai-automatic-manual").disabled, false);
  assert.equal($("ai-automatic-background").getAttribute("aria-pressed"), "false");
  assert.equal($("ai-automatic-background").classList.contains("is-active"), false);
  assert.equal($("ai-automatic-background").disabled, false);
  assert.equal($("ai-automatic-processing").hidden, true);
  assert.equal($("ai-automatic-status").textContent, "");
  $("ai-auth-mode").value = "chatgpt"; await $("ai-auth-mode").fire("change");
  assert.equal($("chatgpt-panel").hidden, false);
  assert.equal($("chatgpt-login").textContent, "Continue with ChatGPT");
  assert.equal(calls.filter(row => row.channel === "host:chatgptStart").length, 0, "selecting the option never opens the browser");
  assert.equal($("ai-api-key-field").hidden, true);
  assert.equal($("ai-automatic-processing").value, "manual");
  assert.equal($("ai-automatic-manual").disabled, true);
  assert.equal($("ai-automatic-background").disabled, true);
  assert.match($("ai-automatic-status").textContent, /Save your AI connection changes before turning on Run background AI/);
  ui.run("chatgptSettings.focusAutomaticProcessing()");
  assert.equal($("ai-automatic-card").classList.contains("is-highlighted"), true);
  assert.equal(document.activeElement, $("ai-automatic-card"));
  $("ai-automatic-manual").focus();
  await $("ai-automatic-segmented").fire("keydown", { target: $("ai-automatic-manual"), key: "ArrowRight" });
  assert.notEqual(document.activeElement, $("ai-automatic-background"));
  assert.equal(ui.run("aiDirty()"), true);
  snapshot = { ...snapshot, available: false, message: "Synthetic secure storage locked" };
  await $("chatgpt-refresh").fire("click");
  assert.equal($("chatgpt-login").disabled, true);
  assert.match($("chatgpt-status").textContent, /storage locked/);
  snapshot = { ...snapshot, available: true };
  await $("chatgpt-refresh").fire("click");
  assert.equal($("chatgpt-login").disabled, false, "refresh permits retry after secure storage is unlocked");
  await $("chatgpt-login").fire("click");
  assert.equal($("chatgpt-cancel").hidden, false);
  assert.equal($("chatgpt-login").disabled, true);
  await $("chatgpt-cancel").fire("click");
  assert.equal($("chatgpt-login").disabled, false, "cancel enables a new attempt");
  await $("chatgpt-login").fire("click");
  $("chatgpt-callback").value = "http://127.0.0.1:12345/auth/callback?code=synthetic-sensitive&state=synthetic";
  await $("chatgpt-submit").fire("click");
  await new Promise(done => setImmediate(done));
  assert.equal($("chatgpt-callback").value, "");
  assert.match($("chatgpt-status").textContent, /invalid callback/);
  let releaseCallback;
  callbackWait = new Promise(resolve => { releaseCallback = resolve; });
  $("chatgpt-callback").value = "http://127.0.0.1:12345/auth/callback?code=synthetic&state=synthetic";
  await $("chatgpt-submit").fire("click");
  assert.equal($("chatgpt-login").disabled, true);
  await $("chatgpt-cancel").fire("click");
  assert.equal(calls.at(-1).channel, "host:chatgptCancel", "cancel remains usable while exchange awaits IPC");
  releaseCallback();
  await new Promise(done => setImmediate(done));
  callbackWait = null;
  assert.equal($("chatgpt-login").disabled, false);
  snapshot = { ...snapshot, pending: false, connected: true, planEnabled: true, activeId: "synthetic-account", accounts: [{ id: "synthetic-account", label: "Synthetic account · 123456", connected: true }], message: "Connected", welcome: true };
  await ui.run("chatgptSettings.refresh()");
  assert.equal($("chatgpt-signout").disabled, false);
  assert.equal($("chatgpt-welcome"), null);
  assert.equal($("ai-automatic-processing").disabled, true, "save the selected mode before enabling background AI");
  await ui.run("fetchAiModels()");
  assert.deepEqual($("chatgpt-model").options.map(row => row.textContent), ["Choose an available ChatGPT model", "Synthetic Sol"]);
  $("chatgpt-model").value = "synthetic-sol"; await $("chatgpt-model").fire("change");
  await ui.run("saveAiSettings()");
  assert.equal(config.authMode, "chatgpt"); assert.equal(config.chatgptModel, "synthetic-sol");
  assert.equal(config.baseUrl, "https://synthetic.invalid/v1"); assert.equal(config.model, "original-model");
  await new Promise(done => setImmediate(done));
  assert.equal($("ai-automatic-manual").disabled, false);
  assert.equal($("ai-automatic-background").disabled, false);
  assert.equal($("ai-automatic-status").textContent, "");
  $("ai-automatic-processing").value = "automatic";
  await $("ai-automatic-processing").fire("change");
  assert.equal(calls.at(-1).input.background, true);
  assert.equal($("ai-automatic-processing").value, "automatic");
  assert.equal($("ai-automatic-badge").textContent, "On");
  assert.equal($("ai-automatic-badge").dataset.state, "on");
  assert.equal($("ai-automatic-card").dataset.state, "on");
  assert.equal($("ai-automatic-manual").getAttribute("aria-pressed"), "false");
  assert.equal($("ai-automatic-background").getAttribute("aria-pressed"), "true");
  await ui.run("testAiConnection()");
  assert.equal(calls.at(-1).input.authMode, "chatgpt");
  assert.equal(calls.at(-1).input.chatgptModel, "synthetic-sol");
  await $("chatgpt-signout").fire("click");
  assert.match($("chatgpt-status").textContent, /revocation not confirmed/);
  $("ai-automatic-processing").value = "manual";
  await $("ai-automatic-processing").fire("change");
  assert.equal($("ai-automatic-processing").value, "manual");
  assert.equal($("ai-automatic-badge").textContent, "Off");
  assert.equal($("ai-automatic-badge").dataset.state, "off");
  assert.equal($("ai-automatic-card").dataset.state, "off");
  assert.equal($("ai-automatic-manual").getAttribute("aria-pressed"), "true");
  assert.equal($("ai-automatic-background").getAttribute("aria-pressed"), "false");
  $("ai-auth-mode").value = "api_key"; await $("ai-auth-mode").fire("change");
  await ui.run("saveAiSettings()");
  assert.equal($("chatgpt-panel").hidden, true);
  assert.equal($("ai-api-key-field").hidden, false);
  assert.equal(config.model, "original-model");
  assert.equal(config.authMode, "api_key");
  // Editing Model / URL / Key while Run background AI is active must keep Automatic processing on Run background AI.
  $("ai-automatic-processing").value = "automatic";
  await $("ai-automatic-processing").fire("change");
  assert.equal($("ai-automatic-processing").value, "automatic");
  $("ai-model").value = "grok-updated";
  $("ai-base").value = "https://custom.invalid/v1";
  $("ai-key").value = "updated-key-1";
  await ui.run("saveAiSettings()");
  assert.equal(config.model, "grok-updated");
  assert.equal(config.baseUrl, "https://custom.invalid/v1");
  assert.equal(permission.background, true, "Save AI must re-grant Run background AI when Model/URL/Key change on the same auth mode");
  assert.equal($("ai-automatic-processing").value, "automatic");
  assert.match($("ai-status").textContent, /Run background AI/);
  // Dirty connection while background=true must lock controls and show save-first hint.
  $("ai-model").value = "grok-dirty-check";
  ui.run("paintAiDirty()");
  assert.equal($("ai-automatic-badge").textContent, "On");
  assert.equal($("ai-automatic-processing").value, "automatic");
  assert.equal($("ai-automatic-processing").disabled, true);
  assert.equal($("ai-automatic-manual").disabled, true);
  assert.equal($("ai-automatic-background").disabled, true);
  assert.match($("ai-automatic-status").textContent, /Save your AI connection changes before changing Automatic processing/);
  const callsBeforeBlockedRevoke = calls.length;
  $("ai-automatic-processing").value = "manual";
  await $("ai-automatic-processing").fire("change");
  assert.equal(calls.length, callsBeforeBlockedRevoke, "dirty connection blocks revoking background AI");
  assert.equal($("ai-automatic-processing").value, "automatic");
  await ui.run("saveAiSettings()");
  assert.equal(config.model, "grok-dirty-check");
  assert.equal(permission.background, true);
  assert.equal($("ai-automatic-manual").disabled, false);
  assert.equal($("ai-automatic-background").disabled, false);
  assert.equal($("ai-automatic-status").textContent, "");
  $("ai-automatic-processing").value = "manual";
  await $("ai-automatic-processing").fire("change");
  assert.equal($("ai-automatic-processing").value, "manual");
  // Direct segmented button clicks, keyboard navigation, and focusAutomaticProcessing() highlight lifecycle.
  await $("ai-automatic-background").fire("click");
  assert.equal(calls.at(-1).channel, "host:aiConsentGrant");
  assert.equal(calls.at(-1).input.background, true);
  assert.equal($("ai-automatic-processing").value, "automatic");
  assert.equal($("ai-automatic-badge").textContent, "On");
  assert.equal($("ai-automatic-badge").dataset.state, "on");
  assert.equal($("ai-automatic-card").dataset.state, "on");
  assert.equal($("ai-automatic-background").getAttribute("aria-pressed"), "true");
  assert.equal($("ai-automatic-background").classList.contains("is-active"), true);
  assert.equal($("ai-automatic-manual").getAttribute("aria-pressed"), "false");
  assert.equal($("ai-automatic-status").textContent, "");
  ui.run("chatgptSettings.focusAutomaticProcessing()");
  assert.equal($("ai-automatic-card").classList.contains("is-highlighted"), true);
  assert.equal(document.activeElement, $("ai-automatic-manual"));
  await $("ai-automatic-manual").fire("click");
  assert.equal(calls.at(-1).channel, "host:aiConsentRevoke");
  assert.equal($("ai-automatic-processing").value, "manual");
  assert.equal($("ai-automatic-badge").textContent, "Off");
  assert.equal($("ai-automatic-badge").dataset.state, "off");
  assert.equal($("ai-automatic-card").dataset.state, "off");
  assert.equal($("ai-automatic-manual").getAttribute("aria-pressed"), "true");
  assert.equal($("ai-automatic-manual").classList.contains("is-active"), true);
  assert.equal($("ai-automatic-background").getAttribute("aria-pressed"), "false");
  let scrollArgs = null;
  $("ai-automatic-card").scrollIntoView = opts => { scrollArgs = opts; };
  ui.run("chatgptSettings.focusAutomaticProcessing()");
  assert.equal(scrollArgs?.block, "center");
  assert.equal(scrollArgs?.behavior, "smooth");
  assert.equal($("ai-automatic-card").classList.contains("is-highlighted"), true);
  assert.equal(document.activeElement, $("ai-automatic-background"));
  await $("ai-automatic-segmented").fire("keydown", { target: $("ai-automatic-background"), key: "ArrowLeft" });
  assert.equal(document.activeElement, $("ai-automatic-manual"));
  await $("ai-automatic-segmented").fire("keydown", { target: $("ai-automatic-manual"), key: "ArrowRight" });
  assert.equal(document.activeElement, $("ai-automatic-background"));
  await $("ai-automatic-segmented").fire("keydown", { target: $("ai-automatic-background"), key: "Home" });
  assert.equal(document.activeElement, $("ai-automatic-manual"));
  await $("ai-automatic-segmented").fire("keydown", { target: $("ai-automatic-manual"), key: "End" });
  assert.equal(document.activeElement, $("ai-automatic-background"));
  ui.run("chatgptSettings.dispose()");
  assert.equal($("ai-automatic-card").classList.contains("is-highlighted"), false);
  // Verify 1800ms highlight timer auto-clears and dispose() cancels pending timers cleanly.
  const timerDoc = documentFor(setup);
  const timers = new Map();
  let nextTimerId = 10;
  const clearedIds = [];
  const timerCtx = vm.createContext({
    document: timerDoc,
    window: {},
    setTimeout(fn, ms) { const id = ++nextTimerId; timers.set(id, { fn, ms }); return id; },
    clearTimeout(id) { clearedIds.push(id); timers.delete(id); },
  });
  vm.runInContext(component, timerCtx);
  const timerMount = timerCtx.window.morrowChatgptSettings.mount({
    container: timerDoc.getElementById("ai-account-settings"),
    consentContainer: timerDoc.getElementById("ai-data-settings"),
    invoke: async ch => ch === "host:aiConsentStatus" ? { ready: true, background: false, token: "t" } : { accounts: [], activeId: "" },
  });
  await timerMount.load({ authMode: "api_key" });
  timerMount.focusAutomaticProcessing();
  const cardEl = timerDoc.getElementById("ai-automatic-card");
  assert.equal(cardEl.classList.contains("is-highlighted"), true);
  const firstTimer = [...timers.entries()].find(([, entry]) => entry.ms === 1800);
  assert.ok(firstTimer);
  timers.delete(firstTimer[0]);
  firstTimer[1].fn();
  assert.equal(cardEl.classList.contains("is-highlighted"), false);
  timerMount.focusAutomaticProcessing();
  assert.equal(cardEl.classList.contains("is-highlighted"), true);
  const secondId = [...timers.entries()].find(([, entry]) => entry.ms === 1800)?.[0];
  assert.ok(secondId);
  timerMount.dispose();
  assert.ok(clearedIds.includes(secondId));
  assert.equal(cardEl.classList.contains("is-highlighted"), false);
  const feature = require("../renderer/features-catalog").items.find(row => row.id === "ai-connection");
  assert.ok(feature);
  for (const claim of ["Sign in with ChatGPT", "Run background AI", "Timeline and Case", "one-time callback"]) assert.ok(feature.blurb.includes(claim), claim);
  assert.match($("cli-ai-connection").textContent, /saved connection.*start an AI action/);
  ui.context.window.morrowFeaturesCatalog = require("../renderer/features-catalog");
  ui.run("paintFeatureCatalog()");
  assert.match($("features-catalog").textContent, /ChatGPT or API key/);
  assert.match($("features-catalog").textContent, /Run background AI/);
  assert.match($("chatgpt-manual").textContent, /fresh attempt immediately/);
  assert.equal($("ai-connection-details"), null);
  for (const source of [html, setup]) assert.ok(source.includes("chatgpt-settings.js"));
  assert.ok(setup.includes('id="ai-account-settings"'));
  assert.ok(setup.includes("Save the connection before testing it."));
  assert.ok(!/localStorage|sessionStorage|console\./.test(component));
  assert.ok(!/type\s*=\s*["']checkbox["']|\sstyle\s*=/.test(component));
  // Execute the actual native Setup controller with the same shared component.
  // This checks its renderer logic; it does not instantiate an Electron window.
  const setupDoc = documentFor(setup);
  const bridge = {
    get: () => invoke("host:aiGetConfig"), save: input => invoke("host:aiSaveConfig", input),
    test: input => invoke("host:aiTest", input), listModels: input => invoke("host:aiListModels", input),
  };
  for (const name of ["Status", "Grant", "Revoke"]) bridge[`consent${name}`] = input => invoke(`host:aiConsent${name}`, input);
  for (const name of ["Status", "Start", "Callback", "Cancel", "SignOut", "Select", "Preferences", "ResumeUsage"]) bridge[`chatgpt${name}`] = input => invoke(`host:chatgpt${name}`, input);
  const setupContext = vm.createContext({ document: setupDoc, window: { aiSetup: bridge, addEventListener() {} }, setTimeout: () => 1, clearTimeout() {} });
  vm.runInContext(component, setupContext);
  vm.runInContext(fs.readFileSync(require.resolve("../renderer/ai-setup.js"), "utf8"), setupContext);
  await new Promise(done => setImmediate(done));
  assert.ok(setupDoc.getElementById("ai-automatic-card"));
  assert.equal(setupDoc.getElementById("ai-automatic-badge").textContent, "Off");
  assert.equal(setupDoc.getElementById("ai-automatic-manual").getAttribute("aria-pressed"), "true");
  assert.equal(setupDoc.getElementById("ai-automatic-background").getAttribute("aria-pressed"), "false");
  assert.equal(setupDoc.getElementById("ai-automatic-processing").hidden, true);
  assert.equal(setupDoc.getElementById("ai-auth-mode").value, "api_key");
  assert.equal(setupDoc.getElementById("ai-auth-mode").options.find(row => row.value === "chatgpt").textContent, "Sign in with ChatGPT");
  setupDoc.getElementById("ai-auth-mode").value = "chatgpt";
  await setupDoc.getElementById("ai-auth-mode").fire("change");
  assert.equal(setupDoc.getElementById("api-fields").hidden, true);
  assert.equal(setupDoc.getElementById("ai-automatic-background").disabled, true);
  await setupDoc.getElementById("fetch").onclick();
  setupDoc.getElementById("chatgpt-model").value = "synthetic-sol";
  await setupDoc.getElementById("save").onclick();
  assert.equal(config.authMode, "chatgpt");
  await new Promise(done => setImmediate(done));
  assert.equal(setupDoc.getElementById("ai-automatic-background").disabled, false);
  await setupDoc.getElementById("ai-automatic-background").fire("click");
  assert.equal(setupDoc.getElementById("ai-automatic-badge").textContent, "On");
  assert.equal(setupDoc.getElementById("ai-automatic-background").getAttribute("aria-pressed"), "true");
  await setupDoc.getElementById("ai-automatic-manual").fire("click");
  assert.equal(setupDoc.getElementById("ai-automatic-badge").textContent, "Off");
  assert.equal(setupDoc.getElementById("ai-automatic-manual").getAttribute("aria-pressed"), "true");
  await setupDoc.getElementById("test").onclick();
  assert.equal(calls.at(-1).input.authMode, "chatgpt");
  assert.equal(calls.at(-1).input.chatgptModel, "synthetic-sol");

  // Regression: slow initial load() must not overwrite user edits or newly saved settings in ai-setup.js.
  for (const scenario of ["edit-only", "edit-and-save", "auth-mode-switch", "late-reject-after-save"]) {
    let releaseGet;
    const getGate = new Promise((resolve, reject) => { releaseGet = { resolve, reject }; });
    let savedRecord = null;
    const raceDoc = documentFor(setup);
    const raceBridge = {
      get: () => getGate,
      save: async (input) => { savedRecord = { authMode: input.authMode || "api_key", baseUrl: input.baseUrl, model: input.model, hasKey: !!input.apiKey, keyHint: input.apiKey ? "••••new" : "", chatgptModel: input.chatgptModel || "" }; return { ...savedRecord }; },
      test: async () => ({ ok: true, preview: "ok" }),
      listModels: async () => ({ ok: true, models: [] }),
    };
    for (const name of ["Status", "Grant", "Revoke"]) raceBridge[`consent${name}`] = async () => ({ ready: !!savedRecord, manual: false, background: false, token: "t" });
    for (const name of ["Status", "Start", "Callback", "Cancel", "SignOut", "Select", "Preferences", "ResumeUsage"]) raceBridge[`chatgpt${name}`] = async () => ({ available: true, connected: false, pending: false, accounts: [], activeId: "" });
    const raceCtx = vm.createContext({ document: raceDoc, window: { aiSetup: raceBridge, addEventListener() {} }, setTimeout: () => 1, clearTimeout() {} });
    vm.runInContext(component, raceCtx);
    vm.runInContext(fs.readFileSync(require.resolve("../renderer/ai-setup.js"), "utf8"), raceCtx);
    if (scenario === "auth-mode-switch") {
      raceDoc.getElementById("ai-auth-mode").value = "chatgpt";
      await raceDoc.getElementById("ai-auth-mode").fire("change");
      releaseGet.resolve({ authMode: "api_key", baseUrl: "https://stale.invalid/v1", model: "stale-model", hasKey: false, chatgptModel: "" });
      await new Promise(done => setImmediate(done));
      assert.equal(raceDoc.getElementById("ai-auth-mode").value, "chatgpt");
      assert.equal(raceDoc.getElementById("api-fields").hidden, true);
      assert.match(raceDoc.getElementById("status").textContent, /Unsaved changes/);
    } else {
      raceDoc.getElementById("baseUrl").value = "https://user-new.invalid/v1";
      await raceDoc.getElementById("baseUrl").fire("input");
      raceDoc.getElementById("model").value = "user-new-model";
      await raceDoc.getElementById("model").fire("input");
      if (scenario !== "edit-only") {
        await raceDoc.getElementById("save").onclick();
        assert.equal(raceDoc.getElementById("status").textContent, "Saved.");
      }
      if (scenario === "late-reject-after-save") releaseGet.reject(new Error("Stale load failed"));
      else releaseGet.resolve({ authMode: "api_key", baseUrl: "https://stale.invalid/v1", model: "stale-model", hasKey: true, keyHint: "••••old", chatgptModel: "" });
      await new Promise(done => setImmediate(done));
      assert.equal(raceDoc.getElementById("baseUrl").value, "https://user-new.invalid/v1");
      assert.equal(raceDoc.getElementById("model").value, "user-new-model");
      assert.equal(raceDoc.getElementById("status").textContent, scenario === "edit-only" ? "Unsaved changes. Save to apply them." : "Saved.");
    }
  }

  // Regression: refreshConsent() while consentBusy awaits toggle + trailing refresh without deadlock on resume/dispose.
  {
    const raceDoc = documentFor(setup);
    let releaseToggle;
    let releaseRefresh;
    let consentStatusCount = 0;
    let consentState = { ready: true, background: true, token: "t1" };
    const raceCtx = vm.createContext({ document: raceDoc, window: {}, setTimeout: () => 1, clearTimeout() {} });
    vm.runInContext(component, raceCtx);
    const raceMount = raceCtx.window.morrowChatgptSettings.mount({
      container: raceDoc.getElementById("ai-account-settings"),
      consentContainer: raceDoc.getElementById("ai-data-settings"),
      invoke: async (ch) => {
        if (ch === "host:chatgptStatus") return { connected: false, accounts: [], activeId: "" };
        if (ch === "host:aiConsentStatus") {
          consentStatusCount++;
          if (releaseRefresh) {
            const p = releaseRefresh.promise;
            releaseRefresh = null;
            return await p;
          }
          return { ...consentState };
        }
        if (ch === "host:aiConsentRevoke" || ch === "host:aiConsentGrant") {
          return await new Promise(resolve => {
            releaseToggle = (nextBg) => {
              consentState = { ready: true, background: nextBg, token: nextBg ? "t3" : "t2" };
              resolve({ ...consentState });
            };
          });
        }
        return {};
      },
    });
    await raceMount.load({ authMode: "api_key" });
    consentStatusCount = 0;
    const flush = () => new Promise(done => setImmediate(done));
    // Start revoke so consentBusy === true, then call refreshConsent() twice.
    const revokePromise = raceDoc.getElementById("ai-automatic-manual").fire("click");
    let p1Done = false, p2Done = false;
    let resolveTrailing;
    releaseRefresh = { promise: new Promise(resolve => { resolveTrailing = resolve; }) };
    const p1 = raceMount.refreshConsent().then(() => { p1Done = true; });
    const p2 = raceMount.refreshConsent().then(() => { p2Done = true; });
    await flush();
    assert.equal(p1Done, false, "refreshConsent() must wait while consent toggle is in flight");
    assert.equal(p2Done, false);
    releaseToggle(false);
    await flush();
    assert.equal(consentStatusCount, 1, "trailing consent status refresh starts once after toggle settles");
    assert.equal(p1Done, false, "refreshConsent() must still wait until trailing status refresh finishes");
    assert.equal(p2Done, false);
    resolveTrailing({ ready: true, background: false, token: "t2-refreshed" });
    await Promise.all([revokePromise, p1, p2]);
    assert.equal(p1Done, true);
    assert.equal(p2Done, true);
    assert.equal(raceDoc.getElementById("ai-automatic-badge").textContent, "Off");
    assert.equal(raceDoc.getElementById("ai-automatic-background").disabled, false);

    // Dirty connection while background === true locks controls via ai-setup bridge too, and unlock restores cleanly.
    const grantPromise = raceDoc.getElementById("ai-automatic-background").fire("click");
    releaseToggle(true);
    await grantPromise;
    assert.equal(raceDoc.getElementById("ai-automatic-badge").textContent, "On");
    raceMount.setConnectionState({ dirty: true, saving: false });
    assert.equal(raceDoc.getElementById("ai-automatic-manual").disabled, true);
    assert.equal(raceDoc.getElementById("ai-automatic-background").disabled, true);
    assert.match(raceDoc.getElementById("ai-automatic-status").textContent, /Save your AI connection changes before changing Automatic processing/);
    raceMount.setConnectionState({ dirty: false, saving: false });
    assert.equal(raceDoc.getElementById("ai-automatic-manual").disabled, false);
    assert.equal(raceDoc.getElementById("ai-automatic-status").textContent, "");

    // Interrupting consentBusy via resume() or dispose() must settle waiting refreshConsent() without deadlock.
    const interruptedRevoke = raceDoc.getElementById("ai-automatic-manual").fire("click");
    let resumeWaiterDone = false;
    const resumeWaiter = raceMount.refreshConsent().then(() => { resumeWaiterDone = true; });
    await flush();
    assert.equal(resumeWaiterDone, false);
    const resumePromise = raceMount.resume();
    await resumeWaiter;
    assert.equal(resumeWaiterDone, true, "resume() must settle superseded refreshConsent() waiter");
    releaseToggle(false);
    await Promise.all([interruptedRevoke, resumePromise]);

    // Stale toggle settling after resume() must not prematurely resolve a newer toggle's refreshConsent() waiter.
    const staleGrant = raceDoc.getElementById("ai-automatic-background").fire("click");
    const releaseStaleGrant = releaseToggle;
    let staleWaiterDone = false;
    const staleWaiter = raceMount.refreshConsent().then(() => { staleWaiterDone = true; });
    await flush();
    assert.equal(staleWaiterDone, false);
    const resumeSupersede = raceMount.resume();
    await staleWaiter;
    assert.equal(staleWaiterDone, true);
    await resumeSupersede;
    consentStatusCount = 0;
    const secondGrant = raceDoc.getElementById("ai-automatic-background").fire("click");
    const releaseSecondGrant = releaseToggle;
    let resolveSecondTrailing;
    releaseRefresh = { promise: new Promise(resolve => { resolveSecondTrailing = resolve; }) };
    let secondWaiterDone = false;
    const secondWaiter = raceMount.refreshConsent().then(() => { secondWaiterDone = true; });
    await flush();
    assert.equal(secondWaiterDone, false);
    releaseStaleGrant(true);
    await staleGrant;
    await flush();
    assert.equal(secondWaiterDone, false, "delayed stale toggle must not unlock newer toggle waiter");
    assert.equal(consentStatusCount, 0);
    releaseSecondGrant(true);
    await flush();
    assert.equal(consentStatusCount, 1);
    assert.equal(secondWaiterDone, false, "newer toggle waiter must wait for trailing refresh");
    resolveSecondTrailing({ ready: true, background: true, token: "t3-refreshed" });
    await Promise.all([secondGrant, secondWaiter]);
    assert.equal(secondWaiterDone, true);
    assert.equal(raceDoc.getElementById("ai-automatic-badge").textContent, "On");
    const resetManual = raceDoc.getElementById("ai-automatic-manual").fire("click");
    releaseToggle(false);
    await resetManual;

    const disposedGrant = raceDoc.getElementById("ai-automatic-background").fire("click");
    let disposeWaiterDone = false;
    const disposeWaiter = raceMount.refreshConsent().then(() => { disposeWaiterDone = true; });
    await flush();
    assert.equal(disposeWaiterDone, false);
    raceMount.dispose();
    await disposeWaiter;
    assert.equal(disposeWaiterDone, true, "dispose() must settle waiting refreshConsent() without deadlock");
    releaseToggle(true);
    await disposedGrant;
  }

  ui.context.window.addEventListener = () => {};
  document.addEventListener = () => {};
  ui.run(fs.readFileSync(require.resolve("../renderer/ai-provider-indicator.js"), "utf8"));
  await new Promise(done => setImmediate(done));
  assert.ok([...document.querySelectorAll("[data-ai-provider]")].every(node => !node.hidden));
  ui.context.window.morrowAiIndicator.paint({ authMode: "api_key" });
  assert.ok([...document.querySelectorAll("[data-ai-provider]")].every(node => node.hidden));
  console.log("chatgpt-ui-ok: settings mode/login/cancel/manual callback/consent/models/save/test/logout and Features/CLI using synthetic DOM; no browser/native/live validation");
}
if (require.main === module) run().catch(error => { console.error(error); process.exitCode = 1; });
module.exports = { run, documentFor };
