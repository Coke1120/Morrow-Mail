const statusNode = document.getElementById("status");
const baseUrl = document.getElementById("baseUrl");
const model = document.getElementById("model");
const modelOptions = document.getElementById("model-options");
const apiKey = document.getElementById("apiKey");
const saveBtn = document.getElementById("save");
const fetchBtn = document.getElementById("fetch");
const testBtn = document.getElementById("test");
const bridge = window.aiSetup;

const LOOK_SYNC_KEY = "morrow.lookSync";
const REDUCED_MOTION_KEY = "morrow.reducedMotion";
let lastLookSyncStamp = 0;
const appearanceSyncController = typeof AbortController === "function" ? new AbortController() : null;

function readStorageItem(key) {
  try {
    const storage = typeof window !== "undefined" && window && "localStorage" in window
      ? window.localStorage
      : (typeof localStorage !== "undefined" ? localStorage : null);
    if (!storage || typeof storage.getItem !== "function") return null;
    return storage.getItem(key);
  } catch {
    return null;
  }
}

function parseLookSync(raw) {
  if (!raw) return null;
  try {
    const parsed = typeof raw === "string" ? JSON.parse(raw) : raw;
    return parsed && typeof parsed === "object" ? parsed : null;
  } catch {
    return null;
  }
}

function normalizeTheme(value) {
  if (typeof value !== "string") return null;
  const mode = value.trim().toLowerCase();
  if (mode === "dark") return "dark";
  if (mode === "light") return "light";
  return null;
}

function parseReducedMotionValue(value) {
  if (value === true || value === 1) return true;
  if (value === false || value === 0) return false;
  if (typeof value === "string") {
    const normalized = value.trim().toLowerCase();
    if (normalized === "1" || normalized === "true" || normalized === "reduce" || normalized === "on") return true;
    if (normalized === "0" || normalized === "false" || normalized === "no-preference" || normalized === "off") return false;
  }
  return null;
}

function applyTheme(theme) {
  const root = document.documentElement;
  if (!root?.dataset) return;
  if (theme === "dark" || theme === "light") root.dataset.theme = theme;
  else delete root.dataset.theme;
}

function applyReducedMotion(enabled) {
  const root = document.documentElement;
  if (!root?.dataset) return;
  if (enabled) root.dataset.reducedMotion = "1";
  else delete root.dataset.reducedMotion;
}

function applyLookSyncPayload(raw, { allowMissingClear = false } = {}) {
  if (raw == null) {
    if (allowMissingClear) {
      lastLookSyncStamp = 0;
      applyTheme(null);
      if (parseReducedMotionValue(readStorageItem(REDUCED_MOTION_KEY)) === null) {
        applyReducedMotion(false);
      }
    }
    return;
  }
  const parsed = parseLookSync(raw);
  if (!parsed) return;
  if (typeof parsed.t === "number" && parsed.t < lastLookSyncStamp) return;
  if (typeof parsed.t === "number") lastLookSyncStamp = parsed.t;
  if ("theme" in parsed) applyTheme(normalizeTheme(parsed.theme));
  if ("reducedMotion" in parsed && readStorageItem(REDUCED_MOTION_KEY) === null) {
    const flag = parseReducedMotionValue(parsed.reducedMotion);
    if (flag !== null) applyReducedMotion(flag);
  }
}

function syncReducedMotionFromStorage({ allowMissingClear = false } = {}) {
  const raw = readStorageItem(REDUCED_MOTION_KEY);
  if (raw !== null) {
    const flag = parseReducedMotionValue(raw);
    if (flag !== null) {
      applyReducedMotion(flag);
      return;
    }
  }
  const look = parseLookSync(readStorageItem(LOOK_SYNC_KEY));
  if (look && "reducedMotion" in look) {
    const flag = parseReducedMotionValue(look.reducedMotion);
    if (flag !== null) {
      applyReducedMotion(flag);
      return;
    }
  }
  if (allowMissingClear) applyReducedMotion(false);
}

function syncAppearanceFromStorage({ allowMissingClear = false } = {}) {
  applyLookSyncPayload(readStorageItem(LOOK_SYNC_KEY), { allowMissingClear });
  syncReducedMotionFromStorage({ allowMissingClear });
}

function onStorageSync(event) {
  if (!event || event.key === null) {
    lastLookSyncStamp = 0;
    applyTheme(null);
    applyReducedMotion(false);
    syncAppearanceFromStorage({ allowMissingClear: true });
    return;
  }
  if (event.key === LOOK_SYNC_KEY) {
    applyLookSyncPayload(event.newValue, { allowMissingClear: true });
    return;
  }
  if (event.key === REDUCED_MOTION_KEY) {
    if (event.newValue !== null) {
      const flag = parseReducedMotionValue(event.newValue);
      if (flag !== null) {
        applyReducedMotion(flag);
        return;
      }
    }
    const look = parseLookSync(readStorageItem(LOOK_SYNC_KEY));
    const fallback = look && "reducedMotion" in look ? parseReducedMotionValue(look.reducedMotion) : null;
    applyReducedMotion(fallback === true);
  }
}

function onWindowFocus() {
  syncAppearanceFromStorage({ allowMissingClear: false });
}

syncAppearanceFromStorage({ allowMissingClear: false });
if (typeof window !== "undefined" && typeof window.addEventListener === "function") {
  const listenerOptions = appearanceSyncController ? { signal: appearanceSyncController.signal } : undefined;
  window.addEventListener("storage", onStorageSync, listenerOptions);
  window.addEventListener("focus", onWindowFocus, listenerOptions);
}
let operation = 0;
let viewRevision = 0;
let editRevision = 0;
let saveBusy = false;
let fetchBusy = false;
let testBusy = false;
let savedBaseline = null;
function setStatus(text, tone = "") {
  statusNode.textContent = text || "";
  if (typeof statusNode.setAttribute === "function" && typeof statusNode.removeAttribute === "function") {
    if (tone) statusNode.setAttribute("data-tone", tone);
    else statusNode.removeAttribute("data-tone");
  }
}

const changed = () => {
  editRevision++;
  setStatus("Unsaved changes. Save to apply them.");
  syncConnectionState();
};
const authActions = {
  "host:chatgptStatus": bridge.chatgptStatus, "host:chatgptStart": bridge.chatgptStart,
  "host:chatgptCallback": bridge.chatgptCallback, "host:chatgptCancel": bridge.chatgptCancel,
  "host:chatgptSignOut": bridge.chatgptSignOut, "host:chatgptSelect": bridge.chatgptSelect,
  "host:chatgptPreferences": bridge.chatgptPreferences, "host:chatgptResumeUsage": bridge.chatgptResumeUsage,
  "host:aiListModels": bridge.listModels,
  "host:aiConsentStatus": bridge.consentStatus, "host:aiConsentGrant": bridge.consentGrant, "host:aiConsentRevoke": bridge.consentRevoke,
};
const accountSettings = window.morrowChatgptSettings.mount({
  container: document.getElementById("ai-account-settings"),
  consentContainer: document.getElementById("ai-data-settings"),
  compact: true,
  invoke: (channel, input) => authActions[channel](input),
  onChange: changed,
  onContext: () => { operation++; setStatus(""); },
  onMode: chatgpt => { document.getElementById("api-fields").hidden = chatgpt; },
});
const draft = () => ({ baseUrl: baseUrl.value, model: model.value, apiKey: apiKey.value, ...accountSettings.draft() });
const formState = input => JSON.stringify([String(input.baseUrl || "").trim(), String(input.model || "").trim(), !!input.apiKey,
  input.authMode || "api_key", String(input.chatgptModel || "").trim()]);
function syncConnectionState() {
  accountSettings.setConnectionState({ dirty: !!savedBaseline && formState(draft()) !== formState(savedBaseline), saving: saveBusy });
}
const current = (owner, view, input, context) => owner === operation && view === viewRevision
  && JSON.stringify(input) === JSON.stringify(draft()) && context === accountSettings.context();
function keyHint(config) { apiKey.placeholder = config.hasKey ? `Saved ${config.keyHint}. Leave blank to keep it.` : "sk-…"; }
async function load() {
  const view = ++viewRevision;
  const owner = ++operation;
  const edit = editRevision;
  const currentLoad = () => owner === operation && view === viewRevision && edit === editRevision;
  try {
    const config = await bridge.get();
    if (!currentLoad()) return;
    baseUrl.value = config.baseUrl || "";
    model.value = config.model || "";
    keyHint(config);
    // Establish the saved snapshot before reads that can outlive a newer Save.
    savedBaseline = config;
    await accountSettings.load(config);
    if (view !== viewRevision || edit !== editRevision) return;
    syncConnectionState();
  } catch (error) {
    if (currentLoad()) setStatus(error.message || "AI setup failed.", "error");
  }
}
load();
for (const field of [baseUrl, model, apiKey]) {
  field.addEventListener("input", changed);
  field.addEventListener("change", changed);
}
function populateModelOptions(rawModels) {
  const seen = new Set();
  const nodes = [];
  for (const raw of Array.isArray(rawModels) ? rawModels : []) {
    const id = typeof raw === "string" ? raw.trim() : "";
    if (!id || seen.has(id)) continue;
    seen.add(id);
    const option = document.createElement("option");
    option.value = id;
    nodes.push(option);
  }
  if (modelOptions) modelOptions.replaceChildren(...nodes);
  return nodes.length;
}
async function saveConnection() {
  if (saveBusy) return;
  const input = draft(), owner = ++operation, view = viewRevision;
  const payload = window.morrowChatgptSettings.connectionSaveInput(input, savedBaseline);
  saveBusy = true;
  syncConnectionState();
  saveBtn.disabled = true;
  saveBtn.setAttribute("aria-busy", "true");
  setStatus("Saving…", "busy");
  try {
    const saved = await bridge.save(payload);
    if (view !== viewRevision) return;
    const modelUnchanged = model.value === input.model;
    const keyUnchanged = apiKey.value === input.apiKey;
    if (baseUrl.value === input.baseUrl && (saved.baseUrl === input.baseUrl.trim() || (modelUnchanged && keyUnchanged))) {
      baseUrl.value = saved.baseUrl;
      if (modelUnchanged) model.value = saved.model;
    }
    if (keyUnchanged) apiKey.value = "";
    keyHint(saved);
    savedBaseline = saved;
    accountSettings.refreshConsent();
    if (owner === operation) {
      const clean = formState(draft()) === formState(saved);
      setStatus(clean ? "Saved." : "Earlier settings saved. Your newer changes are not saved.", clean ? "ok" : "");
    }
  } catch (error) {
    if (owner === operation && view === viewRevision) setStatus(error.message || "Could not save AI settings.", "error");
  } finally {
    saveBusy = false;
    saveBtn.disabled = false;
    saveBtn.removeAttribute("aria-busy");
    syncConnectionState();
  }
}
saveBtn.onclick = saveConnection;
fetchBtn.onclick = async () => {
  if (fetchBusy || saveBusy) return;
  const input = draft(), owner = ++operation, view = viewRevision, context = accountSettings.context();
  fetchBusy = true;
  fetchBtn.disabled = true;
  fetchBtn.setAttribute("aria-busy", "true");
  setStatus("Fetching models…", "busy");
  try {
    if (input.authMode === "chatgpt") {
      const count = await accountSettings.fetchModels();
      if (owner === operation && view === viewRevision && draft().authMode === "chatgpt" && context === accountSettings.context()) {
        setStatus(
          count ? `Fetched ${count} ChatGPT models. Choose one, then Save.` : "No ChatGPT models are available for this account.",
          count ? "ok" : "",
        );
      }
    } else {
      const result = await bridge.listModels(input);
      if (current(owner, view, input, context)) {
        if (result.ok) {
          const count = populateModelOptions(result.models);
          setStatus(
            count
              ? `Fetched ${count} ${count === 1 ? "model" : "models"}. Choose one or type a model id.`
              : "No models were returned for this endpoint. Type a model id.",
            count ? "ok" : "",
          );
        } else {
          setStatus(result.message || "Could not fetch models.", "error");
        }
      }
    }
  } catch (error) {
    if (current(owner, view, input, context)) setStatus(error.message || "Could not fetch models.", "error");
  } finally {
    fetchBusy = false;
    fetchBtn.disabled = false;
    fetchBtn.removeAttribute("aria-busy");
  }
};
testBtn.onclick = async () => {
  if (testBusy || saveBusy) return;
  const input = draft(), owner = ++operation, view = viewRevision, context = accountSettings.context();
  testBusy = true;
  testBtn.disabled = true;
  testBtn.setAttribute("aria-busy", "true");
  setStatus("Testing connection…", "busy");
  try {
    const result = await bridge.test({ ...input, ...(input.authMode === "chatgpt" ? { accountId: accountSettings.accountId() } : {}) });
    if (current(owner, view, input, context)) {
      setStatus(result.ok ? `Connected. ${result.preview}` : (result.message || "Connection test failed."), result.ok ? "ok" : "error");
    } else if (owner === operation && view === viewRevision) {
      setStatus("Settings changed. Test the current settings again.");
    }
  } catch (error) {
    if (current(owner, view, input, context)) setStatus(error.message || "AI setup failed.", "error");
    else if (owner === operation && view === viewRevision) setStatus("Settings changed. Test the current settings again.");
  } finally {
    testBusy = false;
    testBtn.disabled = false;
    testBtn.removeAttribute("aria-busy");
  }
};
window.addEventListener("pagehide", () => {
  appearanceSyncController?.abort();
  if (typeof window.removeEventListener === "function") {
    window.removeEventListener("storage", onStorageSync);
    window.removeEventListener("focus", onWindowFocus);
  }
  viewRevision++; operation++;
  accountSettings.dispose();
});
