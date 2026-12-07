// Real preload + first-party Settings + production preference validation. No OS UI.
const assert = require("node:assert/strict"), fs = require("node:fs"), os = require("node:os"), path = require("node:path"), vm = require("node:vm");
const { test } = require("node:test");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");
const dir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-notification-ui-"));
const root = path.join(__dirname, "..");
const { after } = require("node:test");
after(() => { fs.rmSync(dir, { recursive: true, force: true }); });
const state = { mailNotificationsEnabled: true, mailNotificationPreview: "hidden" };
const settings = {
  notificationPreferences: () => ({ enabled: state.mailNotificationsEnabled, preview: state.mailNotificationPreview }),
  answer(channel, args = []) {
    if (channel === "morrow:configGetMailNotificationsEnabled") return state.mailNotificationsEnabled;
    if (channel === "morrow:configGetMailNotificationPreview") return state.mailNotificationPreview;
    if (channel === "morrow:configSetMailNotificationsEnabled") {
      if (typeof args[0] !== "boolean") throw new Error("Choose on or off for notifications");
      state.mailNotificationsEnabled = args[0];
      fs.writeFileSync(path.join(dir, "settings.json"), JSON.stringify(state));
      return state.mailNotificationsEnabled;
    }
    if (channel === "morrow:configSetMailNotificationPreview") {
      if (!["hidden", "sender"].includes(args[0])) throw new Error("Choose a valid notification preview");
      state.mailNotificationPreview = args[0];
      fs.writeFileSync(path.join(dir, "settings.json"), JSON.stringify(state));
      return state.mailNotificationPreview;
    }
    return null;
  },
};
const notifications = {
  status: () => ({
    state: state.mailNotificationsEnabled ? "unsupported" : "disabled",
    enabled: state.mailNotificationsEnabled,
    preview: state.mailNotificationPreview,
  }),
};
function fixture() {
  const dom = new JSDOM(fs.readFileSync(path.join(root, "renderer/index.html"), "utf8")), document = dom.window.document;
  let bridge, notificationTarget = null;
  const calls = [], events = new Map();
  vm.runInNewContext(fs.readFileSync(path.join(root, "renderer/preload.js"), "utf8"), { require(name) {
    assert.equal(name, "electron");
    return { contextBridge: { exposeInMainWorld(key, value) { if (key === "morrow") bridge = value; } },
      ipcRenderer: { async invoke(channel, ...args) {
        calls.push([channel, ...args]);
        if (channel === "mail:getNotificationSettings") return { success: true, data: notifications.status() };
        if (channel === "mail:takeNotificationTarget") { const value = notificationTarget; notificationTarget = null; return { success: true, data: value }; }
        if (channel === "reader:open") return {};
        const result = settings.answer(channel, args); assert.notEqual(result, undefined, channel); return result;
      }, on(channel, callback) { events.set(channel, callback); }, removeListener() {} } };
  } });
  const ui = renderer({ document, window: { morrow: bridge }, setTimeout: () => 1, clearTimeout() {} });
  ui.run("paintPrefs = () => {}; syncAccentPicker = () => {}; applyShellTheme = () => {}; ");
  return { dom, document, bridge, ui, calls, events, get: id => document.getElementById(id), target(value) { notificationTarget = value; } };
}

test("Settings uses the real allowlisted preload, strict values, durable defaults and save/error feedback", async () => {
  const f = fixture();
  await f.ui.run("loadSettings()");
  assert.equal(f.get("pref-mail-notifications").checked, true); assert.equal(f.get("pref-mail-notification-preview").value, "hidden");
  f.get("pref-mail-notifications").checked = false;
  await f.ui.run("savePref(prefRows().find(row => row[0] === 'pref-mail-notifications'))");
  assert.equal(settings.notificationPreferences().enabled, false);
  assert.match(f.get("mail-notification-status").textContent, /off/);
  f.get("pref-mail-notification-preview").value = "sender";
  await f.ui.run("savePref(prefRows().find(row => row[0] === 'pref-mail-notification-preview'))");
  assert.equal(settings.notificationPreferences().preview, "sender");
  const persisted = JSON.parse(fs.readFileSync(path.join(dir, "settings.json"), "utf8"));
  assert.equal(persisted.mailNotificationPreview, "sender"); assert.equal(persisted.mailNotificationsEnabled, false);
  for (const value of ["true", 1, {}, null]) await assert.rejects(f.bridge.invoke("morrow:configSetMailNotificationsEnabled", value), /on or off/);
  for (const value of ["html", "sender-and-body", true, null, {}]) await assert.rejects(f.bridge.invoke("morrow:configSetMailNotificationPreview", value), /preview/);
  await assert.rejects(f.bridge.invoke("mail:showNotification", "untrusted content"));
  f.get("pref-mail-notification-preview").value = "";
  await f.ui.run("savePref(prefRows().find(row => row[0] === 'pref-mail-notification-preview'))");
  assert.equal(f.get("pref-mail-notification-preview").value, "sender"); assert.match(f.get("settings-status").textContent, /preview/);
  assert.equal(f.get("pref-save-status-pref-mail-notification-preview").getAttribute("role"), "status");
  await f.bridge.invoke("morrow:configSetMailNotificationsEnabled", true);
  await f.ui.run("refreshMailNotificationStatus()"); assert.match(f.get("mail-notification-status").textContent, /unavailable/);
  for (const id of ["pref-mail-notifications", "pref-mail-notification-preview"]) {
    const control = f.get(id); assert.ok(f.document.querySelector(`label[for='${id}']`));
    for (const described of control.getAttribute("aria-describedby").split(/\s+/)) assert.ok(f.get(described));
  }
  assert.match(f.get("mail-notifications-help").textContent, /running.*syncing.*Do Not Disturb/);
  f.dom.window.close();
});

test("click routing waits for shell/account readiness and opens the validated account/message; invalid/missing targets stay safe", async () => {
  const f = fixture(), navigation = [];
  f.ui.context.navigation = navigation;
  f.ui.run(`
    state.accounts = [{ id: 'a' }, { id: 'b' }];
    showMail = () => navigation.push('mail');
    selectFolder = async (accountId, folderId) => { state.accountId = accountId; state.folderId = folderId; navigation.push([accountId, folderId]); };
    openMessage = async id => navigation.push(id);
    showStatus = text => navigation.push(text);
  `);
  f.target({ accountId: "b", folderId: "INBOX", messageId: "b-new" });
  await f.ui.run("onMailNotificationClick()"); assert.equal(navigation.length, 0);
  f.ui.run("notificationShellReady = true");
  await f.ui.run("onMailNotificationClick()");
  assert.deepEqual(JSON.parse(JSON.stringify(navigation)), ["mail", ["b", "INBOX"], "b-new"]);
  f.target({ accountId: "a", folderId: "INBOX", messageId: null });
  await f.ui.run("onMailNotificationClick()"); assert.match(navigation.at(-1), /no longer available/);
  const count = navigation.length;
  f.target({ accountId: "\0bad", folderId: "INBOX", messageId: "x" });
  await f.ui.run("onMailNotificationClick()"); assert.equal(navigation.length, count);
  await f.ui.run("onMailNotificationClick()"); assert.equal(navigation.length, count);
  assert.ok(f.calls.every(([name]) => name === "mail:takeNotificationTarget"));
  f.bridge.on("mail:notificationClicked", () => {}); assert.ok(f.events.has("mail:notificationClicked"));
  f.dom.window.close();
});

for (const layout of ['right','bottom','window']) test(`notification uses a visible ${layout} destination without opening a hidden preview`, async () => {
  const f=fixture();
  try {
    f.ui.run(`state.accounts=[{id:'a'},{id:'b'}]; state.prefs.mailView={layout:${JSON.stringify(layout)}};
      notificationShellReady=true; globalThis.previewOpens=[];
      showMail=()=>{}; showStatus=()=>{};
      selectFolder=async(accountId,folderId)=>{state.accountId=accountId;state.folderId=folderId;state.outbox=false};
      openMessage=async id=>{previewOpens.push(id)};
    `);
    f.target({accountId:'b',folderId:'INBOX',messageId:'new-b'});
    await f.ui.run('onMailNotificationClick()');
    const readers=f.calls.filter(([channel])=>channel==='reader:open');
    assert.equal(readers.length,layout==='window'?1:0);
    assert.deepEqual(JSON.parse(JSON.stringify(f.ui.run('previewOpens'))),layout==='window'?[]:['new-b']);
    if(layout==='window') assert.deepEqual(JSON.parse(JSON.stringify(readers[0][1])),{accountId:'b',messageId:'new-b'});
    assert.equal(f.calls.some(([channel])=>channel==='mail:markRead'),false);
  } finally {f.dom.window.close()}
});
