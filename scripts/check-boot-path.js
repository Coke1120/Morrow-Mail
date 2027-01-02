const assert = require("assert");
const fs = require("fs");
const path = require("path");
const { spawnSync } = require("child_process");

const { generateFeatureCatalog, readExpectedFeatures } = require("./check-boot-path/feature-catalog");

const root = path.join(__dirname, "..");
generateFeatureCatalog();

// The inline checks share VM state and host mocks. Run them in their original
// order in one child, whether the caller selected a CI shard or the full suite.
if (process.argv[2] !== "--inline-checks") {
  require("./check-boot-path/runner").runShards(process.argv.slice(2));
  return;
}

const catalogTests = spawnSync(process.execPath, ["--test", path.join(__dirname, "check-boot-path/feature-catalog.test.js")], { stdio: "inherit" });
if (catalogTests.status !== 0) process.exit(catalogTests.status || 1);

const syntax = [
  "scripts/check-brain-settings-browser.js",
  "renderer/ai-setup.js",
  "renderer/chatgpt-settings.js",
  "renderer/ai-provider-indicator.js",
  "scripts/check-unsubscribe-browser.js",
  "shared/sync-retry.js",
  "shared/recipient-suggest.js",
  "shared/primary-mailboxes.js",
  "shared/display-format.js",
  "shared/changelog.js",
  "scripts/check-changelog.js",
  "scripts/check-project-license.js",
  "scripts/bundle-notices.js",
  "scripts/check-attachment-accordion-browser.js",
  "scripts/check-account-settings.js",
  "scripts/check-account-settings-browser.js",
  "scripts/check-mail-selection.js",
  "scripts/check-mail-selection-browser.js",
  "scripts/check-folder-chips.js",
  "shared/favorite-folders.js",
  "scripts/check-favorite-folders.js",
  "scripts/check-send-previews.js",
  "scripts/check-send-previews-browser.js",
  "scripts/check-reply-history.js",
  "scripts/check-reply-history-browser.js",
  "scripts/check-agent-safety-review.js",
  "scripts/check-agent-actions.js",
  "renderer/agent-actions.js",
  "renderer/agent-workspace.js",
  "scripts/check-agent-card-view.js",
  "scripts/check-agent-run-history.js",
  "shared/translate-lang.js",
  "scripts/morrow-mcp.js",
  "scripts/bundle-mcp.js",
  "scripts/check-mcp-browser.js",
  "scripts/morrow-bot-call.js",
  "scripts/windows-icon.js",
  "renderer/preload.js",
  "renderer/window-scripts.js",
  "renderer/compose-attachments.js",
  "renderer/app.js",
  "renderer/mail-html-sanitizer.js",
  "renderer/compose-format.js",
  "renderer/compose-recipient-paste.js",
  "renderer/compose-recipient-move.js",
  "renderer/mail-templates.js",
  "renderer/compose-selection-format.js",
  "renderer/pdf-preview.js",
  "renderer/compose-find.js",
  "renderer/reader-find.js",
  "renderer/image-preview.js",
  "shared/attached-message-preview.js",
  "shared/attachment-data-kind.js",
  "renderer/attachment-data-preview.js",
  "scripts/check-pdf-preview.js",
  "scripts/check-find-smoothness.js",
  "scripts/bundle-pdf.js",
  "scripts/check-sponsor-ui.js",
  "scripts/check-ui-editor-feedback.js",
  "scripts/check-google-oauth-default-ui.js",
  "scripts/check-google-onboarding.js",
  "scripts/check-google-onboarding-startup.js",
  "scripts/fixtures/google-onboarding-startup.js",
  "scripts/check-calendar-keyboard-followup.js",
  "renderer/calendar-search.js",
  "scripts/check-calendar-search.js",
  "scripts/check-calendar-search-browser.js",
  "scripts/check-compose-recipient-paste.js",
  "scripts/check-compose-recipient-paste-browser.js",
  "renderer/motion-ui.js",
  "renderer/cursor-companion.js",
  "scripts/check-cursor-companion-browser.js",
  "scripts/bake-google-desktop-oauth.js",
  "scripts/check-bake-google-oauth.js",
  "scripts/start-rust.js",
  "scripts/pack-native-macos.js",
  "scripts/pack-native-windows.js",
  "scripts/rust-crate-licenses.js",
  "scripts/verify-release-macos.js",
  "scripts/release-preflight.js",
  "scripts/check-release-gate.js",
  "scripts/prepare-release-assets.js",
  "scripts/publish-release.js",
  "scripts/create-update-manifest.js",
  "scripts/sign-release-manifest.js",
  "scripts/lib/google-oauth-config.js",
  "scripts/lib/update-installer.js",
  "scripts/lib/update-manifest.js",
  "scripts/lib/update-trust.js",
  "scripts/lib/windows-live-seed.js",
  "scripts/check-local-paths.js",
  "scripts/check-boot-path.js",
  "scripts/check-boot-path/fixtures.js",
  "scripts/check-boot-path/runner.js",
  "scripts/check-bot-call-rust.cjs",
  "scripts/check-mcp-rust.js",
  "scripts/check-mcp-initialize-rust.js",
  "scripts/check-mime-decode-rust.js",
  "scripts/check-rust-cutover-readiness.cjs",
  "scripts/check-rust-desktop-windows-live.cjs",
  "scripts/check-rust-installed-default.cjs",
  "scripts/check-rust-packaging-audit.cjs",
  "scripts/check-rust-security-invariants.cjs",
  "scripts/check-ux-workflows.js",
  "scripts/check-ux-remainder.js",
  "scripts/check-renderer-ux-r4-browser.js",
  "scripts/check-compose-recovery.js",
  "scripts/check-dialog-feedback.js",
  "scripts/check-search-scope.js",
  "scripts/check-sync-and-reader-ux.js",
  "scripts/check-ui-motion-and-sync-overlap.js",
  "scripts/check-rules-context.js",
  "scripts/check-r10-w1-s2-ui-fixes.js",
  "scripts/check-r15-w1a-attachment-preview-ux.js",
  "scripts/check-r16-w3-calendar-fixes.js",
  "scripts/check-r20-w1-renderer-ux-perf.js",
];
for (const file of syntax) {
  const result = spawnSync(process.execPath, ["--check", path.join(root, file)], { stdio: "inherit" });
  if (result.status !== 0) process.exit(result.status || 1);
}

const sponsorUi = spawnSync(process.execPath, [path.join(__dirname, "check-sponsor-ui.js")], { stdio: "inherit", timeout: 15000 });
if (sponsorUi.status !== 0) process.exit(sponsorUi.status || 1);

const preload = fs.readFileSync(path.join(root, "renderer/preload.js"), "utf8");
const registered = new Set();
for (const match of preload.matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)) {
  registered.add(match[1]);
}
const appJs = fs.readFileSync(path.join(root, "renderer/app.js"), "utf8");
const used = new Set();
for (const match of appJs.matchAll(/"((?:mail|app|host|morrow|config|aiDraftWrite|emailBrain|nativeAgent|calendar|bot):[^"]+)"/g)) used.add(match[1]);
assert.ok(used.size >= 8, "renderer stopped calling mail IPC");
for (const channel of used) {
  assert.ok(registered.has(channel), `preload does not register ${channel}`);
}
for (const channel of ["mail:accountsUpdated", "mail:emailsUpdated"]) {
  assert.ok(registered.has(channel), `preload does not listen for ${channel}`);
}
{
  const vm = require("node:vm");
  const preloadSent = [];
  const preloadInvoked = [];
  let exposedApi;
  vm.runInNewContext(preload, {
    require: () => ({
      contextBridge: { exposeInMainWorld: (_name, value) => { exposedApi = value; } },
      ipcRenderer: {
        send: (channel, ...args) => preloadSent.push([channel, ...structuredClone(args)]),
        invoke: (channel, ...args) => { preloadInvoked.push([channel, ...structuredClone(args)]); return Promise.resolve(); },
        on: () => {},
        removeListener: () => {},
      },
    }),
  }, { filename: "renderer/preload.js" });
  assert.ok(exposedApi, "preload must expose morrow API");
  exposedApi.replyUpdatePreparation({ nonce: "", ok: true });
  exposedApi.replyQuitScheduledShown({ nonce: "" });
  exposedApi.replyQuitScheduled({ nonce: "", choice: "quit" });
  assert.deepStrictEqual(preloadSent, [], "empty nonce must not send handshake IPC");
  exposedApi.replyUpdatePreparation({ nonce: "n-1", ok: true });
  exposedApi.replyQuitScheduledShown({ nonce: "q-1" });
  exposedApi.replyQuitScheduled({ nonce: "q-1", choice: "stay" });
  assert.deepStrictEqual(preloadSent, [
    ["host:updatePrepared", { nonce: "n-1", ok: true }],
    ["app:quitScheduledShown", { nonce: "q-1" }],
    ["app:quitScheduledChoice", { nonce: "q-1", choice: "stay" }],
  ]);
  exposedApi.openEmailForReader(["a", "b"]);
  exposedApi.openEmailForReader("abc");
  exposedApi.openEmailForReader(null);
  exposedApi.openEmailForReader({ accountId: "a1", emailId: "m1" });
  assert.deepStrictEqual(preloadInvoked, [
    ["mail:openEmail", { bindReaderLocalLink: true }],
    ["mail:openEmail", { bindReaderLocalLink: true }],
    ["mail:openEmail", { bindReaderLocalLink: true }],
    ["mail:openEmail", { accountId: "a1", emailId: "m1", bindReaderLocalLink: true }],
  ]);
}

const pkg = require("../package.json");
assert.strictEqual(Object.hasOwn(pkg, "build"), false, "Electron build config must be retired");
assert.strictEqual(Object.hasOwn(pkg, "main"), false, "Legacy host main entrypoint must be retired");
const windowsIcon = fs.readFileSync(path.join(root, "scripts/windows-icon.js"), "utf8");
assert.ok(windowsIcon.includes('path.join(__dirname, "..", "build", "icon.ico")'));
assert.ok(windowsIcon.includes("ProductName") && windowsIcon.includes("ignoreCert: true"));
assert.ok(!windowsIcon.includes("signtool") && !windowsIcon.includes("generateExecutableWithSign"));
const { windowsFileVersion } = require("./windows-icon");
assert.deepStrictEqual(windowsFileVersion("0.2.4"), [0, 2, 4, 0]);
assert.deepStrictEqual(windowsFileVersion("1.2.3.4"), [1, 2, 3, 4]);
assert.throws(() => windowsFileVersion("alpha"), /numeric version/);

function functionSource(source, name) {
  const start = source.indexOf(`function ${name}(`);
  assert.ok(start >= 0, `missing ${name}`);
  let paren = 0;
  let pos = source.indexOf("(", start);
  for (; pos < source.length; pos++) {
    if (source[pos] === "(") paren += 1;
    else if (source[pos] === ")") {
      paren -= 1;
      if (paren === 0) break;
    }
  }
  let depth = 0;
  for (let i = source.indexOf("{", pos); i < source.length; i++) {
    const ch = source[i];
    if (ch === "{") depth += 1;
    else if (ch === "}") {
      depth -= 1;
      if (depth === 0) return source.slice(start, i + 1);
    }
  }
  throw new Error(`unclosed ${name}`);
}

function extractFunction(source, name) {
  return new Function(`${functionSource(source, name)}; return ${name};`)();
}

function loadFunctions(source, names) {
  const body = names.map((name) => functionSource(source, name)).join("\n");
  return new Function(`${body}; return { ${names.join(", ")} };`)();
}

const senderName = extractFunction(appJs, "senderName");
assert.strictEqual(senderName(""), "(unknown sender)");
assert.strictEqual(senderName("charles@example.com"), "charles@example.com");
assert.strictEqual(senderName("Charles Babbage <charles@example.com>"), "Charles Babbage");
assert.strictEqual(senderName('"Ada Lovelace" <ada@example.com>'), "Ada Lovelace");
const accountLabel = extractFunction(appJs, "accountLabel");
const preferredAccountId = extractFunction(appJs, "preferredAccountId");
assert.strictEqual(accountLabel({ name: "Grace Hopper", email: "grace@example.com" }), "Grace Hopper · grace@example.com");
assert.strictEqual(accountLabel({ email: "grace@example.com" }), "grace@example.com");
assert.strictEqual(accountLabel({ name: "Grace", email: "Grace" }), "Grace");
assert.strictEqual(accountLabel({ label: "Leo Ho", name: "Provider", email: "howailok1120@hotmail.com" }), "Leo Ho · howailok1120@hotmail.com");
assert.strictEqual(accountLabel({ label: "  ", name: "Provider", email: "howailok1120@hotmail.com" }), "Provider · howailok1120@hotmail.com");
assert.strictEqual(accountLabel({ label: "", name: "", email: "howailoklineage@gmail.com" }), "howailoklineage@gmail.com");
assert.strictEqual(accountLabel({ label: "howailoklineage@gmail.com", name: "Gmail", email: "howailoklineage@gmail.com" }), "howailoklineage@gmail.com");
assert.strictEqual(accountLabel({ label: "Desk", email: "howailoklineage@gmail.com" }), "Desk · howailoklineage@gmail.com");
global.morrowMailboxRoles = require("../shared/mailbox-roles");
global.morrowPrimaryMailboxes = require("../shared/primary-mailboxes");
const mailListUi = loadFunctions(appJs, ["foldersOf", "allInboxUnread", "mailListRequest"]);
const allInboxUnread = mailListUi.allInboxUnread;
const mailListRequest = mailListUi.mailListRequest;
assert.strictEqual(allInboxUnread([{ unreadCount: 2 }, { unreadCount: 3 }]), 5);
assert.strictEqual(allInboxUnread([{ unreadCount: 0 }, { unreadCount: -1 }, {}]), 0);
assert.strictEqual(allInboxUnread(null), 0);
assert.strictEqual(allInboxUnread([
  {
    unreadCount: 9,
    platform: "imap",
    imapSmtpProfile: "gmail",
    folders: { primary: [
      { id: "[Gmail]/All Mail", wellKnownName: "all", unreadCount: 4 },
      { id: "INBOX", wellKnownName: "inbox", unreadCount: 9 },
    ] },
  },
  {
    unreadCount: 2,
    platform: "imap",
    profile: "outlook",
    folders: { primary: [
      { id: "INBOX", wellKnownName: "inbox", unreadCount: 2 },
      { id: "Everything", wellKnownName: "all", unreadCount: 8 },
    ] },
  },
  {
    unreadCount: 7,
    profile: "gmail",
    folders: { primary: [{ id: "INBOX", wellKnownName: "inbox", unreadCount: 7 }] },
  },
]), 13);
assert.strictEqual(allInboxUnread([{
  unreadCount: 9,
  profile: "gmail",
  folders: { primary: [
    { id: "[Gmail]/All Mail", wellKnownName: "all", unreadCount: 0 },
    { id: "INBOX", wellKnownName: "inbox", unreadCount: 9 },
  ] },
}]), 0);
assert.deepStrictEqual(
  mailListRequest({ allInbox: true, fromNetwork: true, accountId: "a", folderId: "INBOX", limit: 200, offset: 0 }),
  { channel: "mail:listFromCache", params: { folderKey: "primary", limit: 200, offset: 0 } },
);
assert.deepStrictEqual(
  mailListRequest({ accountId: "beta", folderId: "inbox", fromNetwork: true, limit: 200, offset: 40 }),
  { channel: "mail:listFromNetwork", params: { accountId: "beta", folderId: "inbox", limit: 200, offset: 40 } },
);
assert.strictEqual(mailListRequest({ query: "rent", searchAccountId: "", allInbox: true }).channel, "mail:searchLocal");
assert.deepStrictEqual(
  mailListRequest({ allInbox: true, unreadOnly: true, fromNetwork: true, limit: 200, offset: 200 }),
  { channel: "mail:listFromCache", params: { folderKey: "primary", filterUnread: true, limit: 200, offset: 200 } },
);
const mixedPrimaryAccounts = [
  {
    id: "g",
    platform: "imap",
    imapSmtpProfile: "gmail",
    folders: { primary: [
      { id: "INBOX", wellKnownName: "inbox" },
      { id: "[Gmail]/All Mail", wellKnownName: "all" },
    ] },
  },
  {
    id: "o",
    platform: "imap",
    profile: "outlook",
    folders: { primary: [
      { id: "INBOX", wellKnownName: "inbox" },
      { id: "Everything", wellKnownName: "all" },
    ] },
  },
  {
    id: "g-missing",
    platform: "gmail",
    folders: { primary: [
      { id: "INBOX", wellKnownName: "inbox" },
      { id: "[Gmail]/Sent Mail", wellKnownName: "sentitems" },
    ] },
  },
  {
    id: "g-path",
    profile: "gmail",
    folders: { primary: [
      { id: "[Gmail]/All Mail", name: "[Gmail]/All Mail" },
      { id: "INBOX", wellKnownName: "inbox" },
    ] },
  },
];
const mixedPrimaryRequest = mailListRequest({
  allInbox: true,
  accounts: mixedPrimaryAccounts,
  fromNetwork: true,
  limit: 200,
  offset: 0,
});
assert.strictEqual(mixedPrimaryRequest.channel, "mail:listFromCache");
assert.strictEqual(mixedPrimaryRequest.params.folderKey, "primary");
assert.notStrictEqual(mixedPrimaryRequest.params.folderKey, "inbox");
assert.deepStrictEqual(mixedPrimaryRequest.params.mailboxes, [
  { accountId: "g", path: "[Gmail]/All Mail", role: "all" },
  { accountId: "o", path: "INBOX", role: "inbox" },
  { accountId: "g-missing", path: "INBOX", role: "inbox" },
  { accountId: "g-path", path: "[Gmail]/All Mail", role: "all" },
]);
assert.ok(!mixedPrimaryRequest.params.mailboxes.every((row) => row.role === "inbox"), "mixed All Account Mail request is still inbox-only");
assert.deepStrictEqual(
  global.morrowPrimaryMailboxes.primaryMailboxes(mixedPrimaryAccounts, (account) => [
    ...((account.folders && account.folders.primary) || []),
    ...((account.folders && account.folders.more) || []),
  ]),
  mixedPrimaryRequest.params.mailboxes,
);
assert.deepStrictEqual(
  global.morrowPrimaryMailboxes.primaryMailboxes([{
    id: "google-mail",
    imapSmtpProfile: "gmail",
    folders: { primary: [
      { id: "[Google Mail]/All Mail" },
      { id: "INBOX", wellKnownName: "inbox" },
    ] },
  }], (account) => account.folders.primary),
  [{ accountId: "google-mail", path: "[Google Mail]/All Mail", role: "all" }],
);
assert.deepStrictEqual(
  global.morrowPrimaryMailboxes.primaryMailboxes([{
    id: "both",
    profile: "gmail",
    folders: { primary: [
      { id: "[Gmail]/All Mail", name: "All Mail" },
      { id: "Everything", wellKnownName: "all" },
    ] },
  }], (account) => account.folders.primary)[0].path,
  "Everything",
);
assert.strictEqual(mailListRequest({ allInbox: true, unreadOnly: false, limit: 200, offset: 0 }).params.filterUnread, undefined);
assert.strictEqual(mailListRequest({ allInbox: false, unreadOnly: true, accountId: "a", folderId: "INBOX", limit: 200, offset: 0 }).params.filterUnread, undefined);
const allAccountMailLabel = extractFunction(appJs, "allAccountMailLabel");
const allAccountMailTitle = extractFunction(appJs, "allAccountMailTitle");
const allAccountMailMatches = extractFunction(appJs, "allAccountMailMatches");
const allAccountUnreadChip = extractFunction(appJs, "allAccountUnreadChip");
const allAccountMailChoice = extractFunction(appJs, "allAccountMailChoice");
const allAccountMailEmptyCopy = extractFunction(appJs, "allAccountMailEmptyCopy");
const allAccountMailSyncCopy = extractFunction(appJs, "allAccountMailSyncCopy");
assert.strictEqual(allAccountMailLabel(), "All Account Mail");
assert.strictEqual(allAccountMailTitle(false), "All Account Mail");
assert.strictEqual(allAccountMailTitle(true), "All Account Mail · Unread");
assert.strictEqual(allAccountMailMatches(""), true);
assert.strictEqual(allAccountMailMatches("  Account "), true);
assert.strictEqual(allAccountMailMatches("inbox"), false);
assert.strictEqual(allAccountMailMatches("unread"), false);
assert.deepStrictEqual(allAccountUnreadChip(204, false), {
  text: "Unread 204",
  pressed: false,
  label: "Unread, 204. Show only unread messages in All Account Mail.",
});
assert.deepStrictEqual(allAccountUnreadChip(0, true), {
  text: "Unread",
  pressed: true,
  label: "Unread. Showing unread messages in All Account Mail. Show every message.",
});
assert.strictEqual(allAccountUnreadChip(-3, false).text, "Unread");
assert.strictEqual(allAccountUnreadChip(1.9, false).text, "Unread 1");
assert.deepStrictEqual(allAccountMailChoice({ allInbox: false, unreadOnly: false }, "mail"), { allInbox: true, unreadOnly: false });
assert.deepStrictEqual(allAccountMailChoice({ allInbox: true, unreadOnly: true }, "mail"), { allInbox: true, unreadOnly: false });
assert.deepStrictEqual(allAccountMailChoice({ allInbox: false, unreadOnly: false }, "unread"), { allInbox: true, unreadOnly: true });
assert.deepStrictEqual(allAccountMailChoice({ allInbox: true, unreadOnly: false }, "unread"), { allInbox: true, unreadOnly: true });
assert.deepStrictEqual(allAccountMailChoice({ allInbox: true, unreadOnly: true }, "unread"), { allInbox: true, unreadOnly: false });
assert.deepStrictEqual(allAccountMailChoice(null, "unread"), { allInbox: true, unreadOnly: true });
assert.strictEqual(allAccountMailEmptyCopy(false), "No downloaded messages in All Account Mail. Open Gmail All Mail, or Inbox for another account, and use Sync to download recent mail.");
assert.strictEqual(allAccountMailEmptyCopy(true), "No unread messages in All Account Mail.");
assert.strictEqual(allAccountMailSyncCopy(), "All Account Mail shows mail already downloaded. Open Gmail All Mail, or Inbox for another account, to sync that account.");
assert.ok(functionSource(appJs, "mailListRequest").includes('folderKey: "primary"'));
assert.ok(!functionSource(appJs, "mailListRequest").includes('folderKey: "inbox"'));
assert.ok(functionSource(appJs, "loadList").includes("downloadedListRequest("), "Mail list does not use the shared downloaded-page request");
const downloadedRequest = functionSource(appJs, "downloadedListRequest");
assert.ok(downloadedRequest.includes("accounts: state.accounts"), "All Account Mail list does not pass connected accounts");
assert.ok(!appJs.includes("All Inbox"), "sidebar still says All Inbox");
const allAccountRow = functionSource(appJs, "allAccountMailRow");
const allAccountInbox = functionSource(appJs, "allAccountInboxRow");
assert.ok(!allAccountRow.includes("selectAllInbox"), "All Account Mail header still opens the list");
assert.ok(allAccountRow.includes("toggleAllAccountSection"), "All Account Mail header does not collapse");
assert.ok(!allAccountInbox.includes("all-account-unread"), "Inbox should not contain an unread chip");
assert.ok(functionSource(appJs, "allAccountFlagRow").includes("selectAllInbox"), "Aggregate flag rows must open the unified filter");
assert.ok(functionSource(appJs, "onFolderNavKey").includes('navKind === "all"'), "All Account Mail caret ignores Left and Right");
const inboxMatches = extractFunction(appJs, "inboxMatches");
assert.strictEqual(inboxMatches(""), true);
assert.strictEqual(inboxMatches("in"), true);
assert.strictEqual(inboxMatches("outbox"), false);
assert.ok(functionSource(appJs, "selectFolder").includes("allInboxUnreadOnly = false"), "leaving All Account Mail keeps the unread filter");
assert.ok(downloadedRequest.includes("unreadOnly: state.allInbox && state.allInboxUnreadOnly"), "All Account Mail unread filter is not sent to the cache");
assert.deepStrictEqual(mailListRequest({ query: "rent", searchAccountId: "a" }).params, { query: "rent", limit: 100, accountId: "a" });
assert.strictEqual(preferredAccountId({ activeAccountId: "oauth-1", accountId: "other" }), "oauth-1");
assert.strictEqual(preferredAccountId({ accountId: "other" }), "");
assert.strictEqual(preferredAccountId(null), "");
assert.ok(appJs.includes("mail:cancelOAuth"));
assert.ok(appJs.includes("activeAccountId"));

const senderInitial = extractFunction(appJs, "senderInitial");
assert.strictEqual(senderInitial("Charles Babbage"), "C");
assert.strictEqual(senderInitial("charles@example.com"), "C");
assert.strictEqual(senderInitial("(unknown sender)"), "U");
assert.strictEqual(senderInitial(""), "?");
assert.strictEqual(senderInitial("樂天Kobo"), "樂");

const applyShellTheme = extractFunction(appJs, "applyShellTheme");
const themeRoot = {
  dataset: {},
  style: {
    props: {},
    setProperty(key, value) { this.props[key] = value; },
    removeProperty(key) { delete this.props[key]; },
  },
};
assert.strictEqual(applyShellTheme(themeRoot, "dark", "#112233"), "dark");
assert.strictEqual(themeRoot.dataset.theme, "dark");
assert.strictEqual(themeRoot.style.props["--accent"], "#112233");
assert.strictEqual(applyShellTheme(themeRoot, "neon", "nope"), "light");
assert.strictEqual(themeRoot.dataset.theme, "light");
assert.strictEqual(themeRoot.style.props["--accent"], undefined);
assert.strictEqual(applyShellTheme(null, "dark", "#112233"), "light");

const nextRow = extractFunction(appJs, "nextRow");
assert.strictEqual(nextRow(0, -1, 1), -1);
assert.strictEqual(nextRow(3, -1, 1), 0);
assert.strictEqual(nextRow(3, -1, -1), 2);
assert.strictEqual(nextRow(3, 0, -1), 0);
assert.strictEqual(nextRow(3, 2, 1), 2);
assert.strictEqual(nextRow(3, 1, 1), 2);

assert.ok(appJs.includes('className = "when"'), "message list does not render a date");
assert.ok(appJs.includes("ArrowDown") && appJs.includes("moveCursor"), "message list has no arrow-key cursor");
const css = fs.readFileSync(path.join(root, "renderer/app.css"), "utf8");
assert.ok(css.includes(".list-title") && css.includes(".when"), "shell css missing dense list styles");
assert.ok(/button\.message \{\s*display:\s*flex;[^}]*min-height:\s*60px/.test(css), "message rows are 60px");
const quotingAt = css.indexOf("#compose[open].is-quoting {");
assert.ok(quotingAt >= 0, "quoting compose keeps a layout rule");
const quotingRule = css.slice(quotingAt, css.indexOf("}", quotingAt));
assert.match(quotingRule, /height:\s*max-content/, "quoting dialog sizes to its content");
assert.match(quotingRule, /max-height:\s*calc\(100vh - 32px\)/, "quoting dialog keeps a viewport ceiling");
assert.ok(!/(^|[^-])height:\s*calc\(100vh - 32px\)/.test(quotingRule), "quoting dialog does not force the viewport height");
assert.match(css, /#about-dialog,\s*#confirm,\s*#compose-close-review,\s*#quit-scheduled,\s*#bot-secret,\s*#move-picker,\s*#changelog\s*\{[^}]*height:\s*max-content/, "compact dialogs hug their content");
assert.match(css, /#about-dialog,\s*#confirm,\s*#compose-close-review,\s*#quit-scheduled,\s*#bot-secret,\s*#move-picker,\s*#changelog\s*\{[^}]*bottom:\s*auto/, "compact dialogs do not stretch between block insets");
assert.match(css, /#about-dialog,\s*#confirm,\s*#compose-close-review,\s*#quit-scheduled,\s*#bot-secret,\s*#move-picker,\s*#changelog\s*\{[^}]*margin:\s*auto/, "compact dialogs stay centered without a transform");
assert.match(css, /#about-dialog,\s*#confirm,\s*#compose-close-review,\s*#quit-scheduled,\s*#bot-secret,\s*#move-picker,\s*#changelog\s*\{[^}]*translate:\s*0 -50%/, "compact dialogs center with translate, not transform");
assert.ok(!css.includes("min(820px"), "quoting dialog no longer stops at 820px");
assert.ok(css.includes('#compose[data-quote-collapsed="true"] .compose-quote-body'), "collapse hides the quote body");
assert.ok(css.includes("#193c34") && css.includes("#102822") && css.includes("#b9d5ad") && css.includes("[data-theme=\"dark\"]"), "shell css missing logo green tokens");
assert.ok(!css.includes("#410c42") && !css.includes("#572658") && !css.includes("#7c3aed"), "shell css still uses the plum palette");
assert.ok(appJs.includes("applyShellTheme(document.documentElement"), "shell does not paint theme or accent");
assert.ok(css.includes(".thread") && css.includes(".attachments"), "shell css missing thread or attachment styles");
const html = fs.readFileSync(path.join(root, "renderer/index.html"), "utf8");
assert.ok(html.includes('id="connect-yahoo"') && html.includes(">Yahoo Mail<"), "Yahoo Mail is a provider button beside Google and Microsoft");
assert.ok(html.includes('id="password-hint"') && appJs.includes("Generate app password"), "Yahoo password hint names Generate app password");
assert.ok(appJs.includes("mail:discoverMail") && preload.includes('"mail:discoverMail"'), "discovery IPC is registered");
assert.strictEqual(pkg.name, "morrow-mail");
assert.match(pkg.version, /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/, "package version must be stable");
const lock = require("../package-lock.json");
assert.strictEqual(lock.version, pkg.version);
assert.strictEqual(lock.packages[""].version, pkg.version);
assert.ok(preload.includes('"compose:open"') && preload.includes('"compose:pullSeed"') && preload.includes('"compose:allowClose"') && preload.includes('"compose:setTitle"') && preload.includes('"compose:requestClose"'));
assert.ok(functionSource(appJs, "presentCompose").includes("openComposeWindow"));
assert.ok(functionSource(appJs, "presentCompose").includes("openCompose(fields"));
assert.ok(functionSource(appJs, "presentCompose").includes("prepareForwardCompose(seed).then(open)"));
assert.ok(functionSource(appJs, "bootComposeWindow").includes("compose:requestClose"));
assert.ok(functionSource(appJs, "bootComposeWindow").includes("openCompose(seed"));
assert.ok(!functionSource(appJs, "bootComposeWindow").includes("presentCompose"));
assert.ok(!functionSource(appJs, "bootComposeWindow").includes("mail:emailsUpdated"));
assert.ok(!functionSource(appJs, "bootComposeWindow").includes("watchNetwork"));
assert.ok(!functionSource(appJs, "bootComposeWindow").includes("reportUpdateReady"));
assert.ok(functionSource(appJs, "boot").includes("isComposeWindow"));
assert.ok(functionSource(appJs, "boot").includes("bootComposeWindow"));
assert.ok(functionSource(appJs, "requestComposeWindowClose").includes("allowComposeClose"));
assert.ok(functionSource(appJs, "requestComposeWindowClose").includes("hideUndoSend"));
assert.ok(functionSource(appJs, "deliverMail").includes("allowComposeClose"));
assert.ok(functionSource(appJs, "editScheduledMail").includes("schedulePreset"));
assert.ok(functionSource(appJs, "editScheduledMail").includes("openComposeWindow"));
assert.ok(appJs.includes("presentCompose(newMailSeed())"));
assert.ok(html.includes("compose-role.js"));
assert.ok(css.includes('html[data-window="compose"]'));
assert.ok(fs.existsSync(path.join(root, "docs/adr/2026-10-21-compose-window.md")));
const senderHistory = require("../shared/sender-history");
assert.deepEqual(senderHistory.parseSenderAddresses("Ada Lovelace <Ada@Example.com>"), ["Ada@Example.com"]);
assert.deepEqual(senderHistory.parseSenderAddresses("Ada@Example.com"), ["Ada@Example.com"]);
assert.deepEqual(senderHistory.parseSenderAddresses("Ada@Lovelace"), []);
assert.deepEqual(senderHistory.parseSenderAddresses('"PayPal <support@paypal.com>" <phish@attacker.com>'), ["phish@attacker.com"]);
assert.deepEqual(senderHistory.senderHeader('"PayPal <support@paypal.com>" <phish@attacker.com>'), {
  address: "phish@attacker.com",
  displayName: "PayPal <support@paypal.com>",
  addresses: ["phish@attacker.com"],
});
assert.deepEqual(senderHistory.senderHeader("PayPal <support@paypal.com> <phish@attacker.com>"), {
  address: "phish@attacker.com",
  displayName: "PayPal <support@paypal.com>",
  addresses: ["phish@attacker.com"],
});
assert.deepEqual(senderHistory.senderHeader('"PayPal <support@paypal.com>"'), {
  address: "",
  displayName: "",
  addresses: [],
});
assert.deepEqual(senderHistory.senderHeader('Ada <ada@example.com> (Team) <real@example.com>'), {
  address: "real@example.com",
  displayName: "Ada <ada@example.com> (Team)",
  addresses: ["real@example.com"],
});
assert.deepEqual(senderHistory.senderHeader('"Doe, Jane" <jane@example.com>, Bob <bob@example.com>'), {
  address: "jane@example.com",
  displayName: "Doe, Jane",
  addresses: ["jane@example.com", "bob@example.com"],
});
assert.strictEqual(senderHistory.headerMatches('"PayPal <support@paypal.com>" <phish@attacker.com>', "support@paypal.com"), false);
assert.strictEqual(senderHistory.headerMatches('"PayPal <support@paypal.com>" <phish@attacker.com>', "phish@attacker.com"), true);
assert.strictEqual(senderHistory.isAddrSpec('"ada"@example.com'), false);
assert.strictEqual(senderHistory.isAddrSpec("ada @example.com"), false);
assert.strictEqual(senderHistory.isAddrSpec("ada@example"), false);
assert.strictEqual(senderHistory.isAddrSpec("Ada@Example.com"), true);
assert.strictEqual(senderHistory.isAddrSpec("o'hara@example.com"), false);
assert.strictEqual(senderHistory.gmailFromQuery("Ada@Example.com"), 'from:"ada@example.com"');
assert.strictEqual(senderHistory.graphFromFilter("Ada@Example.com"), "from/emailAddress/address eq 'ada@example.com'");
assert.strictEqual(senderHistory.imapFromNeedle("Ada@Example.com"), "from:ada@example.com");
assert.strictEqual(senderHistory.gmailFromQuery("o'hara@example.com"), "");
const senderMerged = senderHistory.pageSenderHistory({
  preferAccountId: "a",
  accounts: [
    { accountId: "a", order: 0, exhausted: true, hits: [
      { id: "a1", subject: "older", date: "2026-10-01T00:00:00Z", listSortTs: Date.parse("2026-10-01T00:00:00Z"), messageId: "<a1@t>" },
      { id: "a2", subject: "newer", date: "2026-10-20T00:00:00Z", listSortTs: Date.parse("2026-10-20T00:00:00Z"), messageId: "<a2@t>" },
    ] },
    { accountId: "b", order: 1, exhausted: true, hits: [
      { id: "b1", subject: "mid", date: "2026-10-10T00:00:00Z", listSortTs: Date.parse("2026-10-10T00:00:00Z"), messageId: "<b1@t>" },
    ] },
  ],
});
assert.deepEqual(senderMerged.rows.map((row) => row.id), ["a2", "b1", "a1"]);
const senderMany = [];
for (let senderIndex = 0; senderIndex < 60; senderIndex += 1) {
  senderMany.push({ id: "m" + senderIndex, listSortTs: 1000 - senderIndex, messageId: "<m" + senderIndex + "@t>", subject: "s" });
}
const senderCapped = senderHistory.pageSenderHistory({
  accounts: [{ accountId: "a", order: 0, exhausted: true, hits: senderMany }],
});
assert.strictEqual(senderCapped.rows.length, 50);
assert.strictEqual(senderCapped.rows[0].id, "m0");
const senderPrefer = senderHistory.pageSenderHistory({
  preferAccountId: "b",
  accounts: [
    { accountId: "a", order: 0, exhausted: true, hits: [{ id: "lose", listSortTs: 2, messageId: "<same@t>" }] },
    { accountId: "b", order: 1, exhausted: true, hits: [{ id: "win", listSortTs: 2, messageId: "<same@t>" }] },
  ],
});
assert.strictEqual(senderPrefer.rows.length, 1);
assert.strictEqual(senderPrefer.rows[0].id, "win");
assert.ok(senderPrefer.resume.seenIds.includes("lose"));
const senderOrdered = senderHistory.pageSenderHistory({
  accounts: [
    { accountId: "b", order: 1, exhausted: true, hits: [{ id: "later", listSortTs: 2, messageId: "<same@t>" }] },
    { accountId: "a", order: 0, exhausted: true, hits: [{ id: "earlier", listSortTs: 2, messageId: "<Same@t>" }] },
  ],
});
assert.strictEqual(senderOrdered.rows[0].id, "earlier");
assert.ok(senderOrdered.resume.seenIds.includes("later"));
const senderBlanks = senderHistory.pageSenderHistory({
  accounts: [{ accountId: "a", order: 0, exhausted: true, hits: [
    { id: "e1", listSortTs: 2, messageId: "" },
    { id: "e2", listSortTs: 1, messageId: "" },
  ] }],
});
assert.strictEqual(senderBlanks.rows.length, 2);
const senderCurrent = senderHistory.pageSenderHistory({
  currentId: "local",
  currentMessageId: "<Open@T>",
  accounts: [{ accountId: "a", order: 0, exhausted: true, hits: [
    { id: "other", listSortTs: 3, messageId: "<open@t>" },
    { id: "local", listSortTs: 2, messageId: "<nope@t>" },
  ] }],
});
assert.strictEqual(senderCurrent.rows.find((row) => row.id === "other").current, true);
assert.strictEqual(senderCurrent.rows.find((row) => row.id === "local").current, true);
const senderFirstHits = [];
for (let senderIndex = 0; senderIndex < 51; senderIndex += 1) {
  senderFirstHits.push({ id: "h" + senderIndex, listSortTs: 1000 - senderIndex, messageId: "<h" + senderIndex + "@t>" });
}
const senderFirstPage = senderHistory.pageSenderHistory({
  accounts: [{ accountId: "a", order: 0, exhausted: true, hits: senderFirstHits }],
});
assert.strictEqual(senderFirstPage.rows.length, 50);
assert.ok(!senderFirstPage.resume.seenIds.includes("h50"));
const senderSecond = senderHistory.pageSenderHistory({
  accounts: [{ accountId: "a", order: 0, exhausted: true, hits: [] }],
  resume: senderFirstPage.resume,
});
assert.strictEqual(senderSecond.rows[0].id, "h50");
const senderPartial = senderHistory.pageSenderHistory({
  accounts: [
    { accountId: "a", order: 0, status: "error", message: "Mailbox refused", exhausted: false, hits: [] },
    { accountId: "b", order: 1, status: "ok", exhausted: true, hits: [{ id: "b-row", listSortTs: 1, messageId: "<b@t>" }] },
  ],
});
assert.strictEqual(senderPartial.rows.length, 1);
assert.strictEqual(senderPartial.rows[0].id, "b-row");
assert.strictEqual(senderPartial.accounts[0].status, "error");
assert.strictEqual(senderPartial.accounts[0].message, "Mailbox refused");
const senderUnavailable = senderHistory.pageSenderHistory({
  accounts: [{ accountId: "a", order: 0, status: "unavailable", message: "Unavailable", exhausted: true, hits: [] }],
});
assert.strictEqual(senderUnavailable.accounts[0].status, "unavailable");
assert.deepEqual(senderUnavailable.rows, []);
assert.ok(preload.includes('"reader:open"') && preload.includes('"reader:pullSeed"') && preload.includes('"mail:searchSender"'));
assert.ok(functionSource(appJs, "boot").includes("bootReaderWindow"));
const readerBoot = functionSource(appJs, "bootReaderWindow");
assert.ok(!readerBoot.includes("mail:setOnline"));
assert.ok(!readerBoot.includes("mail:emailsUpdated"));
assert.ok(!readerBoot.includes("host:updateGetState"));
assert.ok(html.includes('id="sender-history"'));
assert.ok(html.includes("sender-history.js"));
assert.ok(css.includes('html[data-window="reader"]'));
assert.ok(css.includes('html[data-window="translate"]'));
assert.ok(css.includes(".translate-columns"));
assert.ok(fs.readFileSync(path.join(root, "renderer/compose-role.js"), "utf8").includes('dataset.window = "translate"'));
assert.ok(functionSource(appJs, "startTranslate").indexOf("openTranslationWindow") < functionSource(appJs, "startTranslate").indexOf("mail:translateStart"));
assert.ok(functionSource(appJs, "renderActions").includes("renderTranslate"));
assert.ok(functionSource(appJs, "boot").includes("bootTranslateWindow"));
assert.ok(!appJs.includes('"translate-lang"'));
assert.ok(!appJs.includes("'translate-lang'"));
assert.ok(html.includes('id="pref-translate-language"'));
assert.ok(html.includes("Traditional Chinese"));
assert.ok(html.includes("繁體中文"));
assert.ok(fs.readFileSync(path.join(root, "renderer/compose-role.js"), "utf8").includes('dataset.window = "reader"'));
assert.ok(functionSource(appJs, "onReaderContext").includes("sender-address"));
assert.ok(!functionSource(appJs, "onReaderContext").includes("isReaderWindow"));
const readerRender = functionSource(appJs, "renderReader");
assert.ok(readerRender.includes("renderActions(pane, email)"));
assert.ok(readerRender.includes("renderSuggestions(pane, email)"));
assert.ok(readerRender.includes("appendReaderClose(pane)"));
assert.ok(readerRender.includes("if (!isReaderWindow()) renderThread(pane, email)"));
assert.ok(!readerRender.includes("renderReaderWindowBar"));
assert.ok(!appJs.includes("reader-window-bar"));
assert.ok(functionSource(appJs, "readerCloseButton").includes("window.close()"));
assert.ok(!functionSource(appJs, "readerCloseButton").includes("confirm"));
assert.ok(!functionSource(appJs, "readerCloseButton").includes("discard"));
const readerShortcuts = loadFunctions(appJs, ["readerWindowShortcut"]);
assert.strictEqual(readerShortcuts.readerWindowShortcut("reply"), true);
assert.strictEqual(readerShortcuts.readerWindowShortcut("reply-all"), true);
assert.strictEqual(readerShortcuts.readerWindowShortcut("forward"), true);
assert.strictEqual(readerShortcuts.readerWindowShortcut("delete"), true);
assert.strictEqual(readerShortcuts.readerWindowShortcut("search"), false);
assert.strictEqual(readerShortcuts.readerWindowShortcut("new-mail"), false);
assert.strictEqual(readerShortcuts.readerWindowShortcut("settings"), false);
const readerShortcutSrc = functionSource(appJs, "onMailShortcut");
assert.ok(!/if\s*\(\s*isReaderWindow\(\)\s*\)\s*return\s*;/.test(readerShortcutSrc));
assert.ok(readerShortcutSrc.includes("readerWindowShortcut(action)"));
assert.ok(functionSource(appJs, "bootReaderWindow").includes('api.on("mail:translate:event"'));
assert.ok(functionSource(appJs, "bootReaderWindow").includes("loadReaderPrefs"));
assert.ok(functionSource(appJs, "bootReaderWindow").includes("loadReaderAccounts"));
assert.ok(!functionSource(appJs, "bootReaderWindow").includes("loadShellPrefs"));
assert.ok(!functionSource(appJs, "bootReaderWindow").includes("loadLocalFolders"));
assert.ok(!functionSource(appJs, "bootReaderWindow").includes("loadSnoozed"));
assert.ok(!functionSource(appJs, "bootReaderWindow").includes("loadProviderFolders"));
const readerCss = css.slice(css.indexOf('html[data-window="reader"] #reader'));
assert.ok(readerCss.startsWith('html[data-window="reader"] #reader'));
assert.ok(readerCss.slice(0, 280).includes("border-radius: 0"));
assert.ok(readerCss.slice(0, 280).includes("box-shadow: none"));
assert.ok(html.includes("<title>Morrow Mail</title>"));
assert.ok(html.includes('src="./morrow-icon.svg"') && html.includes('class="rail-logo"') && html.includes('title="Morrow Mail"'));
assert.ok(html.includes('class="rail-name"') && html.includes(">Morrow Mail</span>"));
assert.ok(html.includes('aria-label="Settings sections"'));
assert.ok(html.includes('id="product-name"') && html.includes('class="product-name"') && html.includes(">Morrow Mail</p>"));
const aboutSummary = html.match(/id="about-summary">([^<]+)</);
assert.ok(aboutSummary, "About dialog needs a product summary");
assert.match(aboutSummary[1], /source-available desktop mail client/);
assert.match(aboutSummary[1], /IMAP or OAuth/);
assert.match(aboutSummary[1], /GitHub Releases/);
assert.match(aboutSummary[1], /Apache 2\.0-NC/);
assert.ok(!/SwiftUI|WinUI|native app/i.test(aboutSummary[1]));
const copyright = "Copyright (c) 2026 Leo Ho / HWL-HK";
assert.ok(html.includes(`id="about-copyright" class="hint">${copyright}</p>`));
assert.ok(fs.readFileSync(path.join(root, "NOTICE"), "utf8").includes(copyright));
assert.ok(fs.readFileSync(path.join(root, "LICENSE-MIT"), "utf8").includes(copyright));
assert.ok(fs.readFileSync(path.join(root, "LICENSE"), "utf8").includes(copyright));
assert.ok(!fs.readFileSync(path.join(root, "LICENSE-APACHE-2.0"), "utf8").includes("Coke1120"));
assert.ok(css.includes("#about-summary"));
assert.ok(css.includes(".about-links"));
assert.ok(html.includes('class="about-links"') && html.includes('aria-label="Morrow Mail links"'));
assert.ok(html.includes('href="https://hwl-hk.com/en/morrow-mail/privacy" target="_blank" rel="noreferrer">Privacy Policy</a>'));
assert.ok(html.includes('href="https://hwl-hk.com/en/morrow-mail/terms" target="_blank" rel="noreferrer">Terms of Service</a>'));
assert.ok(html.includes('href="https://github.com/Coke1120/Morrow-Mail/blob/main/LICENSE" target="_blank" rel="noreferrer">Apache 2.0-NC</a>'));
assert.ok(html.includes('href="https://github.com/Coke1120/Morrow-Mail" target="_blank" rel="noreferrer">GitHub</a>'));
assert.ok(html.includes('aria-label="Support"'));
assert.ok(html.includes('href="https://github.com/sponsors/Coke1120" target="_blank" rel="noreferrer">GitHub Sponsors</a>'));
assert.ok(html.includes('href="https://buymeacoffee.com/coke1120" target="_blank" rel="noreferrer">Buy Me a Coffee</a>'));
{
  const readme = fs.readFileSync(path.join(root, "README.md"), "utf8");
  assert.ok(readme.includes("https://hwl-hk.com/en/morrow-mail"));
  assert.ok(readme.includes(copyright));
  assert.ok(readme.includes("## Screenshots"));
  assert.ok(readme.includes("(docs/images/01-mailbox.png)"));
  assert.ok(readme.includes("(docs/images/02-reader.png)"));
  assert.ok(readme.includes("(docs/images/03-about.png)"));
  assert.ok(!readme.includes("-raw.png"));
  for (const name of ["01-mailbox.png", "02-reader.png", "03-about.png"]) {
    const bytes = fs.readFileSync(path.join(root, "docs/images", name));
    assert.ok(bytes.slice(0, 8).equals(Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])), name);
  }
  assert.ok(readme.includes("https://github.com/sponsors/Coke1120"));
  assert.ok(readme.includes("https://buymeacoffee.com/coke1120"));
  assert.ok(readme.includes("Support: [GitHub Sponsors](https://github.com/sponsors/Coke1120)"));
}
assert.ok(html.includes('id="list-chips"') && html.includes('aria-label="Mail views"') && html.includes('"./mail-chips.js"'));
assert.ok(html.includes('aria-label="Email Brain"') && html.includes('id="agent-tab-brain"') && !html.includes('id="rail-brain"'));
assert.ok(!html.includes('id="agent-open"') && !html.includes('id="brain-open"'));
assert.ok(!html.includes(">G</div>"));
const iconPng = fs.readFileSync(path.join(root, "build/icon.png"));
assert.ok(iconPng.slice(0, 8).equals(Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])));
assert.strictEqual(iconPng.readUInt32BE(16), 1024);
assert.strictEqual(iconPng.readUInt32BE(20), 1024);
assert.strictEqual(fs.readFileSync(path.join(root, "build/icon.icns")).slice(0, 4).toString(), "icns");
const iconIco = fs.readFileSync(path.join(root, "build/icon.ico"));
assert.strictEqual(iconIco.readUInt16LE(0), 0);
assert.strictEqual(iconIco.readUInt16LE(2), 1);
const iconSizes = Array.from({ length: iconIco.readUInt16LE(4) }, (_, i) => iconIco[6 + i * 16] || 256);
for (const size of [16, 20, 24, 32, 40, 48, 64, 128, 256]) assert.ok(iconSizes.includes(size), `Windows ICO missing ${size}px`);
const railSvg = fs.readFileSync(path.join(root, "renderer/morrow-icon.svg"), "utf8");
assert.ok(railSvg.includes("#193c34") && railSvg.includes("Morrow Mail"));
assert.strictEqual(fs.readFileSync(path.join(root, "build/morrow-icon.svg"), "utf8"), railSvg);
assert.ok(html.includes('id="search-query"'), "toolbar has no search box");
assert.ok(html.includes('src="./window-scripts.js"') && html.includes('"./motion.bundle.js"'), "renderer does not load the Motion bundle");
assert.ok(pkg.dependencies && pkg.dependencies.motion, "motion is not a dependency");
const motionSrc = fs.readFileSync(path.join(root, "renderer/motion-ui.js"), "utf8");
assert.ok(motionSrc.includes('from "motion"'), "Motion UI does not import motion");
assert.ok(motionSrc.includes("prefers-reduced-motion: reduce"), "Motion UI ignores reduced motion");
assert.ok(fs.existsSync(path.join(root, "renderer/motion.bundle.js")), "Motion bundle was not built");
const motionBundle = fs.readFileSync(path.join(root, "renderer/motion.bundle.js"), "utf8");
assert.ok(motionBundle.includes("morrowMotion"), "Motion bundle missing morrowMotion");
assert.ok(motionSrc.includes("function sections(") && motionSrc.includes("function fold("), "Motion UI missing section or fold motion");
assert.ok(motionBundle.includes("sections") && motionBundle.includes("fold"), "Motion bundle missing section or fold motion");
assert.ok(appJs.includes("morrowMotion") && appJs.includes("wantsCloseMotion"), "shell does not call Motion");
assert.ok(appJs.includes("playPageSections") && appJs.includes("revealSettingsFold"));
assert.ok(css.includes("margin: 0 auto"), "dialog is not centered without a transform");
assert.ok(css.includes(".dialog-body") && css.includes(".row-actions"), "shell css missing dialog scroll or row actions");
assert.ok(html.includes('id="list-filter"') && html.includes("Does not search the server or download older mail"), "message list must describe downloaded-view filter coverage");
const rowActionSrc = functionSource(appJs, "rowAction");
assert.ok(!rowActionSrc.includes("textContent"), "row actions still render text labels");
assert.ok(rowActionSrc.includes('setAttribute("aria-label", label)') && rowActionSrc.includes("button.title = label"), "row actions missing accessible names");
assert.ok(appJs.includes('className = "row-actions"') && appJs.includes("Mark unread"), "message rows have no hover actions");
assert.ok(css.includes(".row-action svg"), "row actions are not icon buttons");
assert.ok(html.includes('id="folder-filter"') && html.includes("Filter folders and labels"), "mailbox list has no folder filter");
assert.ok(css.includes(".all-account-mail") && functionSource(appJs, "allAccountFlagRow").includes('className = "count"'), "Aggregate rows must retain folder count styling");
assert.ok(css.includes(".folder-filter") && css.includes(".folder-indent"), "folder filter or indent layout missing");
assert.match(css, /#folders \{\s*flex: 1 1 auto;\s*min-width: 0;\s*overflow-x: hidden;\s*overflow-y: auto;/, "folder list still scrolls horizontally");
const messageRowSrc = functionSource(appJs, "messageRow");
const buildRowActionsSrc = functionSource(appJs, "buildRowActions");
assert.ok(messageRowSrc.includes("buildRowActions("), "messageRow does not wire buildRowActions for current row");
assert.ok(functionSource(appJs, "syncRowActionIcons").includes("buildRowActions("), "syncRowActionIcons does not lazily mount buildRowActions");
const rowOrder = ['"star"', '"read"', '"reply"', '"reply-all"', '"forward"', '"delete"'];
let rowAt = -1;
for (const token of rowOrder) {
  const next = buildRowActionsSrc.indexOf("rowAction(" + token);
  assert.ok(next > rowAt, "row action order missing " + token);
  rowAt = next;
}
assert.ok(buildRowActionsSrc.includes("toggleStar(row.mailMessage, false)"), "row star does not use toggleStar");
assert.ok(messageRowSrc.includes("toggleStar(row.mailMessage, false)"), "star column overlay does not use toggleStar");
assert.ok(buildRowActionsSrc.includes('replyFromList(row.mailMessage, "forward")'), "row forward does not open forward compose");
assert.ok(functionSource(appJs, "paintRowStar").includes("starIcon(starred, 16)"), "row star does not use the shared star icon");
const filteredEmails = extractFunction(appJs, "filteredEmails");
assert.deepStrictEqual(filteredEmails([
  { subject: "Engine", from: "Charles", snippet: "table" },
  { subject: "Hello", from: "Ada", snippet: "notes" },
], "engine").map((row) => row.subject), ["Engine"]);
assert.strictEqual(filteredEmails([{ subject: "Engine", from: "Charles", snippet: "" }], "charles").length, 1);
assert.strictEqual(filteredEmails([{ subject: "Engine", from: "A", snippet: "snippet" }], "SNIPPET").length, 1);
assert.strictEqual(filteredEmails([{ subject: "Engine", from: "A", snippet: "B" }], "  ").length, 1);
assert.strictEqual(filteredEmails(null, "x").length, 0);

const threadMembers = extractFunction(appJs, "threadMembers");
assert.deepStrictEqual(threadMembers([{ id: "a" }, { id: "b" }], [{ id: "c" }]).map((row) => row.id), ["a", "b"]);
assert.deepStrictEqual(threadMembers([], [{ id: "a" }, { id: "b" }]).map((row) => row.id), ["a", "b"]);
assert.deepStrictEqual(threadMembers([{ id: "" }], null), []);
assert.deepStrictEqual(threadMembers(null, null), []);

const threadStrip = loadFunctions(appJs, [
  "threadCalendarTime",
  "threadRelativeTime",
  "threadSnippetLine",
  "threadEarlierLabel",
  "threadEarlierAnnouncement",
  "threadListLabel",
  "threadStripPlan",
]);
const threadNow = new Date("2026-10-22T12:00:00Z");
assert.strictEqual(threadStrip.threadRelativeTime("2026-10-22T11:59:40Z", threadNow), "just now");
assert.strictEqual(threadStrip.threadRelativeTime("2026-10-22T11:59:00Z", threadNow), "1 minute ago");
assert.strictEqual(threadStrip.threadRelativeTime("2026-10-22T11:30:00Z", threadNow), "30 minutes ago");
assert.strictEqual(threadStrip.threadRelativeTime("2026-10-22T10:00:00Z", threadNow), "2 hours ago");
assert.strictEqual(threadStrip.threadRelativeTime("2026-10-22T11:00:00Z", threadNow), "1 hour ago");
assert.strictEqual(threadStrip.threadRelativeTime("2026-10-21T12:00:00Z", threadNow), "yesterday");
assert.strictEqual(threadStrip.threadRelativeTime("2026-10-18T12:00:00Z", threadNow), "4 days ago");
assert.strictEqual(threadStrip.threadRelativeTime("", threadNow), "");
assert.ok(threadStrip.threadRelativeTime("2026-09-01T12:00:00Z", threadNow));
assert.ok(!threadStrip.threadRelativeTime("2026-09-01T12:00:00Z", threadNow).includes("ago"));
assert.ok(!String(threadStrip.threadRelativeTime("2026-10-23T12:00:00Z", threadNow)).includes("ago"));
assert.strictEqual(threadStrip.threadSnippetLine({ snippet: "  hello\nthere  ", subject: "RE: Secret" }), "hello there");
assert.strictEqual(threadStrip.threadSnippetLine({ snippet: "", subject: "RE: Secret" }), "");
assert.strictEqual(threadStrip.threadSnippetLine(null), "");
assert.strictEqual(threadStrip.threadEarlierLabel(18), "Earlier in this conversation (18)");
assert.strictEqual(threadStrip.threadEarlierLabel(1), "Earlier in this conversation (1)");
assert.strictEqual(threadStrip.threadEarlierAnnouncement(6, false), "6 earlier messages collapsed");
assert.strictEqual(threadStrip.threadEarlierAnnouncement(1, true), "Showing 1 earlier message");
assert.strictEqual(threadStrip.threadListLabel(20, 18, false), "20 messages in this conversation, 18 earlier messages collapsed");
assert.strictEqual(threadStrip.threadListLabel(20, 18, true), "20 messages in this conversation");
function threadStripRow(id, date) {
  return { id, date, subject: "RE: Same subject", snippet: "Snippet " + id };
}
const threadStripRows = ["a", "b", "c", "d", "e"].map((id, index) => threadStripRow(id, "2026-10-1" + index));
assert.deepStrictEqual(threadStrip.threadStripPlan(threadStripRows, "e", false).visibleIds, ["d", "e"]);
assert.strictEqual(threadStrip.threadStripPlan(threadStripRows, "e", false).count, 3);
assert.strictEqual(threadStrip.threadStripPlan(threadStripRows, "e", false).showControl, true);
assert.deepStrictEqual(threadStrip.threadStripPlan(threadStripRows, "b", false).visibleIds, ["b", "d", "e"]);
assert.strictEqual(threadStrip.threadStripPlan(threadStripRows, "b", false).count, 2);
assert.deepStrictEqual(threadStrip.threadStripPlan(threadStripRows, "b", true).visibleIds, ["a", "b", "c", "d", "e"]);
assert.strictEqual(threadStrip.threadStripPlan(threadStripRows, "b", true).count, 2);
assert.strictEqual(threadStrip.threadStripPlan(threadStripRows, "b", true).expanded, true);
const threadStripPair = threadStrip.threadStripPlan([threadStripRow("a", "1"), threadStripRow("b", "2")], "b", false);
assert.strictEqual(threadStripPair.showControl, false);
assert.deepStrictEqual(threadStripPair.visibleIds, ["a", "b"]);
const threadStripOldest = threadStrip.threadStripPlan([
  threadStripRow("a", "1"),
  threadStripRow("b", "2"),
  threadStripRow("c", "3"),
], "a", false);
assert.strictEqual(threadStripOldest.showControl, false);
assert.deepStrictEqual(threadStripOldest.visibleIds, ["a", "b", "c"]);
assert.deepStrictEqual(threadStrip.threadStripPlan([
  threadStripRow("b", "2"),
  threadStripRow("a", "1"),
  threadStripRow("c", "3"),
], "c", false).visibleIds, ["b", "c"]);
const threadRowSource = functionSource(appJs, "threadMessageButton");
assert.ok(!threadRowSource.includes("subject"), "conversation rows repeat the subject");
assert.ok(threadRowSource.includes("openMessage(member.id)"));
assert.ok(threadRowSource.includes("threadSnippetLine"));
assert.ok(threadRowSource.includes("threadRelativeTime"));
assert.ok(functionSource(appJs, "buildThreadStrip").includes('aria-expanded'));
assert.ok(functionSource(appJs, "buildThreadStrip").includes("thread-earlier"));
assert.ok(functionSource(appJs, "toggleThreadEarlier").includes("paintThreadStrip(true)"));
assert.ok(css.includes("button.thread-earlier"));
assert.ok(css.includes(".thread-snippet"));

const paneWidth = extractFunction(appJs, "paneWidth");
assert.strictEqual(paneWidth(200, -80, 140, 400), 140);
assert.strictEqual(paneWidth(200, 300, 140, 400), 400);
assert.strictEqual(paneWidth(200, 20, 140, 400), 220);

const folderIcon = loadFunctions(appJs, ["canonicalFolderRole", "folderIcon"]).folderIcon;
assert.strictEqual(folderIcon("all"), "📨");
assert.strictEqual(folderIcon("inbox"), "📥");
assert.strictEqual(folderIcon("starred"), "⭐");
assert.strictEqual(folderIcon("unread"), "✉️");
assert.strictEqual(folderIcon("archive"), "📦");
assert.strictEqual(folderIcon("deleteditems"), "🗑️");
assert.strictEqual(folderIcon(" Sent Items "), "📤");
assert.strictEqual(folderIcon("ARCHIVED"), "📦");
assert.strictEqual(folderIcon("junk_email"), "🚫");
assert.strictEqual(folderIcon(null), "📁");

const chipFolders = loadFunctions(appJs, ["canonicalFolderRole", "chipFolders"]).chipFolders;
const folderProvider = extractFunction(appJs, "folderProvider");
const providerExpanded = extractFunction(appJs, "providerExpanded");
const opensAiWrite = extractFunction(appJs, "opensAiWrite");
const gmailAccount = {
  platform: "gmail",
  folders: {
    primary: [
      { id: "in", wellKnownName: "inbox", chip: true },
      { id: "sent", wellKnownName: "sentitems", chip: true },
      { id: "drafts", wellKnownName: "drafts", chip: true },
      { id: "arch", wellKnownName: "archive" },
    ],
    more: [],
  },
};
const outlookAccount = {
  platform: "outlook",
  folders: {
    primary: [
      { id: "in", wellKnownName: "inbox", chip: true },
      { id: "drafts", wellKnownName: "drafts", chip: true },
      { id: "sent", wellKnownName: "sentitems", chip: true },
    ],
    more: [],
  },
};
assert.deepStrictEqual(chipFolders(gmailAccount).map((folder) => folder.wellKnownName), ["inbox", "sentitems", "drafts"]);
assert.deepStrictEqual(chipFolders(outlookAccount).map((folder) => folder.wellKnownName), ["inbox", "sentitems", "drafts"]);
assert.deepStrictEqual(chipFolders(null), []);
assert.deepStrictEqual(chipFolders({ folders: { primary: [], more: [{ id: "in", wellKnownName: "inbox", chip: true }] } }).map((folder) => folder.id), ["in"]);
assert.deepStrictEqual(chipFolders({ folders: { primary: [{ id: "x", wellKnownName: "archive" }] } }), []);
assert.deepStrictEqual(chipFolders({
  folders: {
    primary: [
      { id: "in", wellKnownName: "inbox", chip: true },
      { id: "sent", wellKnownName: "sentitems", chip: true },
      { id: "star", wellKnownName: "starred", chip: false, type: "virtual" },
      { id: "drafts", wellKnownName: "drafts", chip: true },
      { id: "un", wellKnownName: "unread", chip: true, type: "virtual" },
    ],
  },
}).map((folder) => folder.wellKnownName), ["inbox", "sentitems", "drafts", "unread"]);
const chipLabel = extractFunction(appJs, "chipLabel");
assert.strictEqual(chipLabel({ name: "INBOX" }), "Inbox");
assert.strictEqual(chipLabel({ name: "inbox" }), "Inbox");
assert.strictEqual(chipLabel({ label: "INBOX", name: "Inbox" }), "Inbox");
assert.strictEqual(chipLabel({ name: "Sent Mail" }), "Sent Mail");
assert.strictEqual(chipLabel({ id: "drafts", name: "Drafts" }), "Drafts");
assert.strictEqual(chipLabel(null), "");
assert.strictEqual(chipLabel(undefined), "");
assert.strictEqual(folderProvider({ platform: "gmail" }), "gmail");
assert.strictEqual(folderProvider({ platform: "IMAP", imapSmtpProfile: "outlook" }), "outlook");
assert.strictEqual(folderProvider({ platform: "imap", profile: "gmail" }), "gmail");
assert.strictEqual(folderProvider({ platform: "imap", imapSmtpProfile: "icloud" }), "");
assert.strictEqual(folderProvider(null), "");
assert.strictEqual(providerExpanded("gmail", {}), true);
assert.strictEqual(providerExpanded("gmail", { gmailOpen: false }), false);
assert.strictEqual(providerExpanded("outlook", {}), false);
assert.strictEqual(providerExpanded("outlook", { outlookOpen: true }), true);
assert.strictEqual(providerExpanded("", { gmailOpen: false, outlookOpen: false }), true);
assert.strictEqual(providerExpanded("gmail", null), true);
assert.strictEqual(opensAiWrite({ aiWrite: true }, { aiReply: true }), true);
assert.strictEqual(opensAiWrite({ aiWrite: true }, { aiReply: false }), false);
assert.strictEqual(opensAiWrite({ aiWrite: true }, null), false);
assert.strictEqual(opensAiWrite({}, { aiReply: true }), false);

const shellLook = extractFunction(appJs, "shellLook");
const shouldListThread = extractFunction(appJs, "shouldListThread");
const remoteImageSrcs = extractFunction(appJs, "remoteImageSrcs");
const sendDelayMs = extractFunction(appJs, "sendDelayMs");
assert.deepStrictEqual(shellLook(null), { theme: "light", accent: "#193C34" });
assert.deepStrictEqual(shellLook({ theme: "dark", accent: "#abcdef" }), { theme: "dark", accent: "#ABCDEF" });
assert.deepStrictEqual(shellLook({ theme: "DARK", accent: "purple" }), { theme: "dark", accent: "#193C34" });
assert.strictEqual(shouldListThread(false, [], "t-compiler"), false);
assert.strictEqual(shouldListThread(false, [{ id: "a" }, { id: "b" }], "t"), false);
assert.strictEqual(shouldListThread(true, [{ id: "a" }], "t"), false);
assert.strictEqual(shouldListThread(true, [], "t-compiler"), true);
assert.strictEqual(shouldListThread(true, [], ""), false);
assert.deepStrictEqual(remoteImageSrcs(""), []);
assert.deepStrictEqual(remoteImageSrcs('<img alt="x">'), []);
assert.deepStrictEqual(remoteImageSrcs('<img src="https://cdn.example/a.png">'), [{ src: "https://cdn.example/a.png", alt: "" }]);
assert.deepStrictEqual(remoteImageSrcs("<img alt='Ada' src='http://cdn.example/b.jpg'>"), [{ src: "http://cdn.example/b.jpg", alt: "Ada" }]);
assert.deepStrictEqual(remoteImageSrcs('<img src="data:image/png;base64,aaaa">'), []);
assert.deepStrictEqual(remoteImageSrcs('<img src="javascript:alert(1)">'), []);
assert.deepStrictEqual(remoteImageSrcs("<img src=https://cdn.example/c.gif>"), [{ src: "https://cdn.example/c.gif", alt: "" }]);
const babbage = "https://upload.wikimedia.org/wikipedia/commons/thumb/a/af/Charles_Babbage.jpg/330px-Charles_Babbage.jpg";
assert.deepStrictEqual(remoteImageSrcs(`<p>Ready.</p><img alt="Charles Babbage" src="${babbage}">`), [{ src: babbage, alt: "Charles Babbage" }]);
assert.strictEqual(sendDelayMs(0), 0);
assert.strictEqual(sendDelayMs(5), 5000);
assert.strictEqual(sendDelayMs(30), 30000);
assert.strictEqual(sendDelayMs(31), 5000);
assert.strictEqual(sendDelayMs(-1), 5000);
assert.strictEqual(sendDelayMs("5"), 5000);
assert.strictEqual(sendDelayMs(null), 5000);
assert.ok(html.includes("img-src 'self' data: blob: https: http:"));
assert.ok(html.includes("frame-src blob: data:") && html.includes("object-src blob: data:"));
assert.ok(html.includes("script-src 'self'") && html.includes("default-src 'none'"));
assert.ok(html.includes("style-src 'self'"));
assert.ok(html.includes("connect-src 'self'"), "PDF preview cannot load local font and CMap files");
assert.ok(!html.includes("unsafe-eval") && !html.includes("unsafe-inline") && !html.includes("unsafe-hashes"));
assert.ok(!html.includes("img-src *"));
assert.ok(html.includes('id="attachment-preview"') && html.includes('id="attachment-preview-pages"'));
assert.ok(html.includes('href="./image-preview.css"'));
assert.ok(html.indexOf('"./image-preview.js"') >= 0 &&
  html.indexOf('"./image-preview.js"') < html.indexOf('"./app.js"'));
assert.ok(html.includes('id="attachment-preview-message"') &&
  html.indexOf('"../shared/attached-message-preview.js"') >= 0 &&
  html.indexOf('"../shared/attached-message-preview.js"') < html.indexOf('"./app.js"'));
assert.ok(!html.includes("attachment-preview-frame"), "PDF preview still embeds the Chromium viewer");
assert.ok(css.includes(".attachment-preview-page") && css.includes("#attachment-preview-stage.is-pdf"));
assert.ok(css.includes("#attachment-preview-stage.is-pdf::-webkit-scrollbar { width: 12px;"));
const pdfPreviewSrc = fs.readFileSync(path.join(root, "renderer/pdf-preview.js"), "utf8");
const pdfPreviewBitmap = extractFunction(pdfPreviewSrc, "pdfPreviewBitmap");
const a4Width = 595 * 96 / 72;
const a4Height = 842 * 96 / 72;
const fitted = pdfPreviewBitmap(a4Width, a4Height, 880, 1);
assert.strictEqual(fitted.bitmapWidth, 880);
assert.ok(Math.abs(fitted.bitmapHeight / fitted.bitmapWidth - 842 / 595) < 0.02);
const sharp = pdfPreviewBitmap(a4Width, a4Height, 880, 3);
assert.strictEqual(sharp.bitmapWidth, 1760);
assert.ok(sharp.bitmapHeight > fitted.bitmapHeight);
const capped = pdfPreviewBitmap(100, 100, 10000, 2);
assert.ok(capped.bitmapWidth <= 4096 && capped.bitmapHeight <= 4096);
assert.strictEqual(pdfPreviewBitmap(0, 0, 0, Number.NaN).bitmapWidth, 1);
assert.ok(pdfPreviewSrc.includes("disableFontFace: true") && pdfPreviewSrc.includes("isEvalSupported: false"));
assert.ok(pdfPreviewSrc.includes("vendor/pdfjs/cmaps/") && pdfPreviewSrc.includes("vendor/pdfjs/standard_fonts/"));
assert.ok(pdfPreviewSrc.includes("pdfjsWorker"));
assert.ok(fs.existsSync(path.join(root, "renderer/pdf-preview.bundle.js")), "PDF preview bundle was not built");
assert.ok(fs.readFileSync(path.join(root, "renderer/pdf-preview.bundle.js"), "utf8").includes("morrowPdf"));
assert.ok(fs.existsSync(path.join(root, "renderer/vendor/pdfjs/cmaps/Adobe-CNS1-UCS2.bcmap")));
assert.ok(fs.existsSync(path.join(root, "renderer/vendor/pdfjs/standard_fonts/LiberationSans-Regular.ttf")));
const pdfPreviewError = extractFunction(appJs, "pdfPreviewError");
assert.strictEqual(pdfPreviewError({ name: "PasswordException" }), "This PDF is password-protected. Save or Open it instead.");
assert.strictEqual(pdfPreviewError(new Error("nope")), "This PDF could not be previewed. Save or Open it instead.");
assert.strictEqual(pdfPreviewError({ name: "AbortError" }), "");
assert.ok(functionSource(appJs, "loadPdfPreview").includes("./pdf-preview.bundle.js"));
assert.ok(functionSource(appJs, "clearAttachmentPreview").includes("attachmentPreviewAbort"));
assert.ok(!appJs.includes("attachment-preview-frame"));
const attachmentPreviewKind = new Function("window",
  `${functionSource(appJs, "attachmentPreviewKind")}; return attachmentPreviewKind;`)({
  morrowAttachmentDataKind: require("../shared/attachment-data-kind"),
});
assert.strictEqual(attachmentPreviewKind({ mimeType: "image/png", filename: "a.png" }), "image");
assert.strictEqual(attachmentPreviewKind({ mimeType: "image/jpeg", filename: "a.jpg" }), "image");
assert.strictEqual(attachmentPreviewKind({ mimeType: "application/pdf", filename: "a.pdf" }), "pdf");
assert.strictEqual(attachmentPreviewKind({ mimeType: "application/octet-stream", filename: "scan.PDF" }), "pdf");
assert.strictEqual(attachmentPreviewKind({ filename: "photo.jpeg" }), "image");
assert.strictEqual(attachmentPreviewKind({ mimeType: "text/plain", filename: "notes.pdf" }), "");
assert.strictEqual(attachmentPreviewKind({ mimeType: "image/svg+xml", filename: "mark.svg" }), "");
assert.strictEqual(attachmentPreviewKind({ mimeType: "application/zip", filename: "files.zip" }), "zip");
assert.strictEqual(attachmentPreviewKind({ mimeType: "text/csv", filename: "rows.csv" }), "csv");
assert.strictEqual(attachmentPreviewKind({ mimeType: "application/octet-stream", filename: "rows.tsv" }), "tsv");
const attachmentBytes = extractFunction(appJs, "attachmentBytes");
assert.deepStrictEqual(Array.from(attachmentBytes(null)), []);
const directBytes = Uint8Array.from([1, 2]);
assert.strictEqual(attachmentBytes(directBytes), directBytes, "attachmentBytes must return Uint8Array zero-copy");
assert.deepStrictEqual(Array.from(attachmentBytes(Uint8Array.from([3, 4, 5]).buffer)), [3, 4, 5]);
assert.deepStrictEqual(Array.from(attachmentBytes(new DataView(Uint8Array.from([6, 7, 8, 9]).buffer, 1, 2))), [7, 8]);
assert.deepStrictEqual(Array.from(attachmentBytes({ type: "Buffer", data: [9, 8] })), [9, 8]);
assert.deepStrictEqual(Array.from(attachmentBytes({ type: "Buffer", encoding: "base64", data: "SGVsbG8=" })), [72, 101, 108, 108, 111]);
assert.deepStrictEqual(Array.from(attachmentBytes({ encoding: "base64", data: "AQIDBA==" })), [1, 2, 3, 4]);
assert.deepStrictEqual(Array.from(attachmentBytes({ type: "Buffer", encoding: "base64", data: "" })), []);
assert.deepStrictEqual(Array.from(attachmentBytes({ type: "Buffer", encoding: "base64", data: "!!!invalid!!!" })), []);
assert.deepStrictEqual(Array.from(attachmentBytes({ type: "Buffer", encoding: "base64", data: "AA==AA==" })), []);
assert.deepStrictEqual(Array.from(attachmentBytes({ type: "Buffer", encoding: "base64", data: "A" })), []);
{
  const vmMod = require("node:vm");
  const attachSrc = functionSource(appJs, "attachmentBytes");
  for (const tier of ["atob", "table"]) {
    const ctx = tier === "atob" ? { atob } : {};
    const fn = vmMod.runInNewContext(`delete Uint8Array.fromBase64; ${attachSrc}; attachmentBytes`, ctx);
    assert.deepStrictEqual(Array.from(fn({ type: "Buffer", encoding: "base64", data: "SGVsbG8=" })), [72, 101, 108, 108, 111], tier);
    assert.deepStrictEqual(Array.from(fn({ type: "Buffer", encoding: "base64", data: "!!!bad!!!" })), [], tier);
    assert.deepStrictEqual(Array.from(fn({ type: "Buffer", encoding: "base64", data: "AA==AA==" })), [], tier);
  }
}
const attachmentUi = functionSource(appJs, "renderAttachments");
assert.ok(attachmentUi.includes("attachment-card"), "attachments stay in a card");
assert.ok(attachmentUi.includes("Save as ZIP") && attachmentUi.includes("saveAttachmentsZip"));
assert.ok(functionSource(appJs, "saveAttachmentsZip").includes("mail:downloadAttachmentsZip"));
assert.ok(attachmentUi.includes("Preview") && attachmentUi.includes("mail:fetchAttachmentBytes") === false);
assert.ok(functionSource(appJs, "previewAttachment").includes("mail:fetchAttachmentBytes"));
assert.ok(attachmentUi.includes("mail:downloadAttachment") && attachmentUi.includes("mail:openAttachmentExternally"));
assert.strictEqual((appJs.match(/function readerIcon\(/g) || []).length, 1, "toolbar readerIcon stays the only readerIcon");
assert.ok(appJs.includes("function attachmentIcon("), "attachment glyphs use attachmentIcon");
assert.ok(functionSource(appJs, "readerIcon").includes("READER_ICON[name]"));
assert.ok(attachmentUi.includes('attachmentIcon("paperclip")') && attachmentUi.includes('attachmentIcon("download")'));
assert.equal(attachmentUi.includes("readerIcon("), false);
{
  const mapStart = appJs.indexOf("const READER_ICON = {");
  const readerIconMap = appJs.slice(mapStart, appJs.indexOf("\n};", mapStart) + 3);
  const iconDom = {
    createElementNS(_ns, tag) {
      return {
        tag,
        attrs: {},
        children: [],
        setAttribute(key, value) { this.attrs[key] = String(value); },
        appendChild(child) { this.children.push(child); return child; },
      };
    },
  };
  const drawn = new Function("document", `${readerIconMap}\n${functionSource(appJs, "readerIcon")}\n${functionSource(appJs, "attachmentIcon")}\nreturn { READER_ICON, readerIcon, attachmentIcon };`)(iconDom);
  for (const name of ["reply", "reply-all", "forward", "archive", "trash", "move", "organize"]) {
    const node = drawn.readerIcon(name);
    const spec = drawn.READER_ICON[name];
    assert.ok(node && spec && Array.isArray(spec.parts) && spec.parts.length > 0, name);
    assert.strictEqual(node.attrs.class, `ico ico-${spec.icon}`, name);
    assert.strictEqual(node.children.length, spec.parts.length, name);
    spec.parts.forEach((part, index) => {
      assert.strictEqual(node.children[index].attrs.d, part.d, `${name}[${index}].d`);
      assert.strictEqual(node.children[index].attrs.class, `ico-p ${part.cls}`, `${name}[${index}].class`);
    });
  }
  assert.strictEqual(drawn.readerIcon("paperclip"), null);
  assert.strictEqual(drawn.readerIcon("download"), null);
  const paperclip = drawn.attachmentIcon("paperclip");
  const download = drawn.attachmentIcon("download");
  assert.strictEqual(paperclip.children[0].attrs.d, "M21.44 11.05l-9.19 9.19a6 6 0 0 1-8.49-8.49l9.19-9.19a4 4 0 0 1 5.66 5.66l-9.2 9.19a2 2 0 0 1-2.83-2.83l8.49-8.48");
  assert.strictEqual(download.children[0].attrs.d, "M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4");
  assert.strictEqual(download.children[1].attrs.points, "7 10 12 15 17 10");
}
const readerUi = functionSource(appJs, "renderReader");
assert.ok(readerUi.indexOf("renderAttachments") < readerUi.indexOf("renderBody"), "attachments stay above the body");
assert.ok(html.includes('id="undo-send"'));
assert.ok(css.includes('[data-theme="dark"]') && css.includes("--current") && css.includes("--ghost"));
assert.ok(appJs.includes("dataset.theme") && appJs.includes('setProperty("--accent"'));

const snoozeUntil = extractFunction(appJs, "snoozeUntil");
const afternoon = new Date("2026-10-16T15:00:00");
assert.strictEqual(snoozeUntil("1h", afternoon).getTime() - afternoon.getTime(), 60 * 60 * 1000);
assert.strictEqual(snoozeUntil("tonight", afternoon).getHours(), 18);
assert.strictEqual(snoozeUntil("tonight", new Date("2026-10-16T19:00:00")).getHours(), 22);
const pastTonight = snoozeUntil("tonight", new Date("2026-10-16T23:00:00"));
assert.strictEqual(pastTonight.getDate(), 17);
assert.strictEqual(pastTonight.getHours(), 18);
const morning = snoozeUntil("morning", afternoon);
assert.strictEqual(morning.getDate(), 17);
assert.strictEqual(morning.getHours(), 8);

const removalPayload = extractFunction(appJs, "removalPayload");
assert.deepStrictEqual(removalPayload({ accountId: "a", id: "e", threadId: "t" }, false), {
  accountId: "a",
  emailId: "e",
});
assert.deepStrictEqual(removalPayload({ accountId: "a", id: "e", threadId: "t" }, true), {
  accountId: "a",
  emailId: "e",
  threadId: "t",
});
const usesThread = extractFunction(appJs, "usesThread");
assert.strictEqual(usesThread({ id: "e" }, [{ id: "e" }]), false);
assert.strictEqual(usesThread({ id: "e" }, [{ id: "e" }, { id: "f" }]), true);

for (const channel of [
  "mail:toggleStar",
  "mail:archive",
  "mail:threadArchive",
  "mail:delete",
  "mail:threadTrash",
  "mail:moveToFolder",
  "mail:undoRemoval",
  "mail:snoozeThread",
  "mail:unsnoozeThread",
  "mail:listSnoozed",
]) {
  assert.ok(registered.has(channel), `preload does not register ${channel}`);
  assert.ok(used.has(channel), `renderer does not call ${channel}`);
}
assert.ok(appJs.includes('"Unstar"') && appJs.includes('"Archive"') && appJs.includes('"Trash"') && appJs.includes('"Unsnooze"'));
assert.ok(html.includes('id="undo"') && html.includes('class="split"'), "shell is missing undo or resize handles");
assert.ok(html.includes('id="undo-details"') && html.includes('id="undo-details-popover"') && html.includes('role="dialog"') && html.includes('aria-label="Undo details"'), "undo details popover is missing");
assert.ok(html.includes('id="undo-details-all"') && html.includes('id="undo-details-clear"') && html.includes("Undo selected (0)"), "undo details actions are missing");
assert.ok(css.includes("#undo-details-list") && css.includes("max-height: 22rem"), "undo details list does not scroll");
assert.ok(appJs.includes("function openUndoDetails(") && appJs.includes("function retainedUndoOpIds(") && appJs.includes('kind: "move"'), "undo details runtime is missing");
assert.ok(html.includes('id="status-chip"') && html.includes('aria-controls="status"'), "status chip is missing");
assert.ok(css.includes("#notice.collapsed") && css.includes("#status-chip"), "status chip styles are missing");
assert.ok(appJs.includes("STATUS_SUCCESS_DWELL_MS") && appJs.includes("STATUS_ERROR_DWELL_MS") && appJs.includes("function wireStatusNotice("), "status collapse lifecycle is missing");
assert.ok(css.includes("--folders") && css.includes("--list") && css.includes(".split") && css.includes(".folder-icon") && css.includes(".reader-actions"));

const bodyNodes = extractFunction(appJs, "bodyNodes");
assert.deepStrictEqual(bodyNodes("One\n\nTwo"), [
  { node_id: "n0", text: "One" },
  { node_id: "n1", text: "Two" },
]);
assert.deepStrictEqual(bodyNodes("  "), []);
assert.deepStrictEqual(bodyNodes("Line"), [{ node_id: "n0", text: "Line" }]);
const translateFns = loadFunctions(appJs, ["plainFromMailHtml", "translateSource", "translateNodes"]);
const quoted = translateFns.translateSource({
  textBody: "Latest",
  htmlBody: "<p>Latest</p><blockquote>History tail</blockquote>",
});
assert.ok(quoted.includes("History tail"));
assert.ok(quoted.includes("Latest"));
const longThread = "line\n".repeat(3000) + "TAIL";
const longNodes = translateFns.translateNodes(longThread);
assert.strictEqual(longNodes.length, 1);
assert.ok(longNodes[0].text.length > 2000);
assert.ok(longNodes[0].text.endsWith("TAIL"));

const applyTranslate = extractFunction(appJs, "applyTranslate");
const translationText = extractFunction(appJs, "translationText");
const view = {
  reqId: "t",
  nodes: [{ node_id: "n0", text: "Hi" }],
  texts: {},
  error: "",
  pending: true,
};
applyTranslate(view, { reqId: "other", type: "error", message: "nope" });
applyTranslate(view, { reqId: "t", type: "progress", current: 0, total: 1 });
applyTranslate(view, { reqId: "t", type: "node", nodeId: "n0", translatedText: "Hola", status: "success" });
applyTranslate(view, { reqId: "t", type: "done" });
assert.strictEqual(translationText(view), "Hola");
assert.strictEqual(view.pending, false);
assert.strictEqual(view.current, 0);
applyTranslate(view, { reqId: "t", type: "error", message: "late" });
assert.strictEqual(view.error, "");
const missingKey = {
  reqId: "t",
  nodes: [{ node_id: "n0", text: "Hi" }],
  texts: {},
  error: "",
  pending: true,
};
applyTranslate(missingKey, { reqId: "t", type: "error", message: "Add an API key in Morrow Mail → AI Setup." });
assert.strictEqual(missingKey.pending, false);
assert.strictEqual(missingKey.error, "Add an API key in Morrow Mail → AI Setup.");
assert.strictEqual(translationText(missingKey), "");

const signatureRows = extractFunction(appJs, "signatureRows");
const chosenSignatureId = extractFunction(appJs, "chosenSignatureId");
const signaturePlain = extractFunction(appJs, "signaturePlain");
const applySignature = extractFunction(appJs, "applySignature");
const pack = {
  signatures: [
    { id: "s1", name: "Work", html: "<p>Thanks,<br>Ada</p>" },
    { id: "s2", name: "Short", text: "— Ada" },
  ],
  defaultSignatureId: "s2",
  defaultSignaturePerAccount: { "gmail-ada": "s1" },
};
assert.strictEqual(chosenSignatureId(pack, "gmail-ada"), "s1");
assert.strictEqual(chosenSignatureId(pack, "other"), "s2");
assert.strictEqual(chosenSignatureId({ signatures: [] }, "a"), "");
const domainPack = {
  ...pack,
  signatureByDomainPerAccount: { "gmail-ada": { "northstar.example": "s2", "gmail.com": "missing", "mail.northstar.example": "s1" } },
};
assert.strictEqual(chosenSignatureId(domainPack, "gmail-ada", "northstar.example"), "s2");
assert.strictEqual(chosenSignatureId(domainPack, "gmail-ada", "gmail.com"), "s1");
assert.strictEqual(chosenSignatureId(domainPack, "gmail-ada", "mail.northstar.example"), "s1");
assert.strictEqual(chosenSignatureId(domainPack, "gmail-ada"), "s1");
assert.strictEqual(chosenSignatureId(domainPack, "other", "northstar.example"), "s2");
assert.strictEqual(chosenSignatureId({ signatures: [{ id: "only", accountId: "gmail-ada", text: "Hi" }] }, "gmail-ada"), "only");
assert.strictEqual(chosenSignatureId({
  signatures: [{ id: "only", accountId: "gmail-ada", text: "Hi" }],
  signatureByDomainPerAccount: { "gmail-ada": { "northstar.example": "only" } },
}, "gmail-ada"), "");
assert.strictEqual(chosenSignatureId({
  signatures: [{ id: "only", accountId: "gmail-ada", text: "Hi" }],
  signatureByDomainPerAccount: { "gmail-ada": { "northstar.example": "only" } },
}, "gmail-ada", "northstar.example"), "only");
const signatureDomainField = extractFunction(appJs, "signatureDomainField");
assert.strictEqual(signatureDomainField(domainPack, "gmail-ada", "s2"), "northstar.example");
assert.strictEqual(signatureDomainField(domainPack, "gmail-ada", "s1"), "mail.northstar.example");
assert.strictEqual(signatureDomainField(domainPack, "other", "s2"), "");
const signatureIdentity = loadFunctions(appJs, [
  "signatureRows", "chosenSignatureId", "signatureName", "signatureBareAddress", "signaturePolicyDomain",
  "signatureDomainField", "signatureDomainList", "signatureRecordPayload", "signatureDraft",
  "signatureIdentityRows", "signatureSavePlan", "signatureDeletePlan", "signatureFocusRow",
]);
const plainAccount = { id: "gmail-ada", email: "leo@gmail.com" };
const sendAsAccount = {
  id: "gmail-ada",
  email: "leo@gmail.com",
  sendAs: [
    { email: "leo@gmail.com", verified: true },
    { email: "leo@northstar.example", verified: true },
    { email: "pending@northstar.example", verificationStatus: "pending" },
    { email: "nope@northstar.example", verified: false },
  ],
};
const emptySettings = { accounts: {} };
const identityRows = signatureIdentity.signatureIdentityRows({ signatures: [], signatureByDomainPerAccount: {} }, sendAsAccount, emptySettings);
assert.deepStrictEqual(identityRows.map((row) => row.key), ["default", "domain:northstar.example"]);
assert.equal(identityRows[1].detail.includes("pending@"), false);
assert.equal(identityRows[1].detail.includes("nope@"), false);
assert.match(identityRows[1].detail, /leo@northstar.example/);
const primaryOnly = signatureIdentity.signatureIdentityRows(
  { signatures: [{ id: "s1", accountId: "gmail-ada", name: "Work", text: "Hi" }], defaultSignaturePerAccount: { "gmail-ada": "s1" } },
  plainAccount,
  emptySettings,
);
assert.deepStrictEqual(primaryOnly.map((row) => row.key), ["default"]);
assert.equal(primaryOnly[0].signatureId, "s1");
assert.match(primaryOnly[0].detail, /Work/);
const boundHost = signatureIdentity.signatureIdentityRows(
  { signatures: [{ id: "s2", accountId: "gmail-ada", name: "G", text: "G" }], signatureByDomainPerAccount: { "gmail-ada": { "gmail.com": "s2" } } },
  plainAccount,
  emptySettings,
);
assert.ok(boundHost.some((row) => row.key === "domain:gmail.com" && row.signatureId === "s2"));
const sharedHost = signatureIdentity.signatureIdentityRows(
  { signatures: [] },
  { id: "gmail-ada", email: "leo@gmail.com", sendAs: [{ email: "ada@gmail.com", verified: true }] },
  emptySettings,
);
assert.ok(sharedHost.some((row) => row.domain === "gmail.com"));
const aliasAccount = plainAccount;
const aliasSettings = { accounts: { "gmail-ada": { aliases: [{ address: "leo@gmail.com", domain: "northstar.example" }] } } };
const composePolicy = require("../shared/compose-policy");
assert.strictEqual(
  signatureIdentity.signaturePolicyDomain("Leo <leo@gmail.com>", aliasAccount, aliasSettings),
  composePolicy.policyDomain("Leo <leo@gmail.com>", aliasAccount, aliasSettings),
);
assert.strictEqual(
  composePolicy.address('"PayPal <support@paypal.com>" <phish@attacker.com>'),
  "phish@attacker.com",
);
assert.strictEqual(
  composePolicy.address("PayPal <support@paypal.com> <phish@attacker.com>"),
  "phish@attacker.com",
);
assert.strictEqual(composePolicy.address('"PayPal <support@paypal.com>"'), "");
assert.strictEqual(composePolicy.address("Alice <alice@example.com> trailing"), "");
assert.deepStrictEqual(
  composePolicy.addresses('bob@example.com, "Team > Ops" <ops@example.com>; Team > Dev <dev@example.com>, "Doe, \\"J\\" <inner@wrong.test>" <jane@example.com>'),
  ["bob@example.com", "ops@example.com", "dev@example.com", "jane@example.com"],
);
const spoofPolicySettings = {
  ccByDomain: {
    "alias.example": ["team-cc@alias.example"],
    "main.example": ["main-cc@main.example"],
  },
  bccByDomain: {},
  accounts: {
    "acc-spoof": {
      aliases: [{ address: "sales@alias.example", domain: "alias.example" }],
      preferredFromAddress: "me@main.example",
    },
  },
};
const spoofResolved = composePolicy.resolve(
  { id: "acc-spoof", email: "me@main.example" },
  {
    to: '"Sales <sales@alias.example>" <other@external.example>, "Team > Ops" <ops@external.example>',
    from: '"Sales <sales@alias.example>" <sender@external.example>',
  },
  spoofPolicySettings,
  "reply",
);
assert.strictEqual(spoofResolved.fromAddress, "me@main.example");
assert.deepStrictEqual(spoofResolved.defaultCc, ["main-cc@main.example"]);
assert.strictEqual(
  composePolicy.seedRecipients(
    'team-cc@alias.example, "Team > Ops" <ops@example.com>',
    ["team-cc@alias.example", "extra@alias.example"],
    ['"Alice <extra@alias.example>" <real@example.com>'],
    [],
  ),
  'team-cc@alias.example, "Team > Ops" <ops@example.com>, extra@alias.example',
);
const recipientSuggest = require("../shared/recipient-suggest");
assert.deepStrictEqual(
  Array.from(recipientSuggest.usedAddresses('"PayPal <support@paypal.com>" <phish@attacker.com>, bob@example.com, "Team > Ops" <ops@example.com>, alice@example.com (work, team), typing')).sort(),
  ["alice@example.com", "bob@example.com", "ops@example.com", "phish@attacker.com"],
);
{
  const brainDom = {
    getElementById: () => null,
    window: null,
  };
  brainDom.window = { morrowComposePolicy: composePolicy };
  const nodeVm = require("node:vm");
  const brainCtx = nodeVm.createContext({ window: brainDom.window, document: brainDom });
  nodeVm.runInContext(fs.readFileSync(path.join(root, "renderer/brain-compose.js"), "utf8"), brainCtx);
  assert.deepStrictEqual(
    JSON.parse(JSON.stringify(brainDom.window.morrowBrainCompose.parseDomainLines(
      '@example.com = bob@example.com, "Team > Ops" <ops@example.com>, "Spoof <spoof@evil.com>" <real@example.com>',
      "CC",
    ))),
    {
      "example.com": [
        "bob@example.com",
        '"Team > Ops" <ops@example.com>',
        '"Spoof <spoof@evil.com>" <real@example.com>',
      ],
    },
  );
}
const aliasRows = signatureIdentity.signatureIdentityRows(
  { signatures: [{ id: "s1", accountId: "gmail-ada", name: "Work", text: "Hi" }], defaultSignaturePerAccount: { "gmail-ada": "s1" } },
  aliasAccount,
  aliasSettings,
);
assert.ok(aliasRows.some((row) => row.key === "domain:northstar.example"));
const domainOnly = signatureIdentity.signatureIdentityRows(
  {
    signatures: [{ id: "only", accountId: "gmail-ada", name: "Only", text: "Hi" }],
    signatureByDomainPerAccount: { "gmail-ada": { "northstar.example": "only" } },
  },
  sendAsAccount,
  emptySettings,
);
assert.equal(domainOnly[0].signatureId, "");
assert.equal(domainOnly.find((row) => row.domain === "northstar.example").signatureId, "only");
const domainAccount = { id: "gmail-ada", email: "leo@gmail.com", sendAs: [{ email: "leo@northstar.example", verified: true }] };
const exclusivePack = {
  signatures: [
    { id: "s1", accountId: "gmail-ada", name: "Account", text: "Account" },
    { id: "s2", accountId: "gmail-ada", name: "Domain", text: "Old" },
  ],
  defaultSignaturePerAccount: { "gmail-ada": "s1" },
  signatureByDomainPerAccount: { "gmail-ada": { "northstar.example": "s2" } },
};
const exclusive = signatureIdentity.signatureSavePlan(exclusivePack, domainAccount, emptySettings, { key: "domain:northstar.example" }, { name: "northstar.example", body: "Domain only", html: false });
assert.equal(exclusive.length, 1);
assert.equal(exclusive[0].id, "s2");
assert.equal(exclusive[0].isDefault, false);
assert.deepStrictEqual(exclusive[0].domains, ["northstar.example"]);
assert.equal(exclusive[0].text, "Domain only");
const sharedPack = {
  signatures: [{ id: "s1", accountId: "gmail-ada", name: "Shared", text: "Shared" }],
  defaultSignaturePerAccount: { "gmail-ada": "s1" },
  signatureByDomainPerAccount: { "gmail-ada": { "northstar.example": "s1" } },
};
const split = signatureIdentity.signatureSavePlan(sharedPack, domainAccount, emptySettings, { key: "domain:northstar.example" }, { name: "northstar.example", body: "New", html: false });
assert.equal(split.length, 2);
assert.equal(split[0].id, "s1");
assert.equal(split[0].text, "Shared");
assert.deepStrictEqual(split[0].domains, []);
assert.equal(Object.hasOwn(split[0], "isDefault"), false);
assert.equal(split[1].id, undefined);
assert.equal(split[1].isDefault, false);
assert.deepStrictEqual(split[1].domains, ["northstar.example"]);
assert.equal(split[1].text, "New");
const defaultSplit = signatureIdentity.signatureSavePlan(sharedPack, domainAccount, emptySettings, { key: "default" }, { name: "Account default", body: "Only default", html: false });
assert.equal(defaultSplit.length, 1);
assert.equal(defaultSplit[0].id, undefined);
assert.equal(defaultSplit[0].isDefault, true);
assert.equal(defaultSplit[0].text, "Only default");
assert.equal(defaultSplit[0].domains, undefined);
const unbound = signatureIdentity.signatureDeletePlan(sharedPack, domainAccount, emptySettings, { key: "domain:northstar.example" });
assert.deepStrictEqual(unbound[0].domains, []);
assert.equal(unbound[0].text, "Shared");
assert.equal(Object.hasOwn(unbound[0], "isDefault"), false);
const clearDefault = signatureIdentity.signatureDeletePlan(sharedPack, domainAccount, emptySettings, { key: "default" });
assert.equal(clearDefault[0].isDefault, false);
assert.equal(clearDefault[0].domains, undefined);
assert.equal(clearDefault[0].id, "s1");
const soleDelete = signatureIdentity.signatureDeletePlan(
  { signatures: [{ id: "s1", accountId: "gmail-ada", name: "Account", text: "Account" }], defaultSignaturePerAccount: { "gmail-ada": "s1" } },
  plainAccount,
  emptySettings,
  { key: "default" },
);
assert.deepStrictEqual(soleDelete, [{ delete: true, id: "s1" }]);
assert.equal(signatureIdentity.signatureFocusRow(aliasRows, { email: "Leo <leo@gmail.com>" }, aliasAccount, aliasSettings).key, "domain:northstar.example");
assert.equal(signatureIdentity.signatureFocusRow(aliasRows, { key: "default" }, aliasAccount, aliasSettings).key, "default");
assert.strictEqual(signaturePlain(pack.signatures[0]), "Thanks,\nAda");
assert.strictEqual(signaturePlain(pack.signatures[1]), "— Ada");
assert.strictEqual(applySignature("Hello", "", "— Ada"), "Hello\n\n— Ada");
assert.strictEqual(applySignature("Hello\n\n— Ada", "— Ada", "Thanks,\nAda"), "Hello\n\nThanks,\nAda");
assert.strictEqual(applySignature("— Ada", "— Ada", ""), "");
assert.strictEqual(applySignature("Hello\n\n— Ada\n\nps", "— Ada", "Thanks"), "Hello\n\n— Ada\n\nps\n\nThanks");
const signatureSwap = loadFunctions(appJs, [
  "toHtml", "signatureMarkup", "signatureRows", "chosenSignatureId", "signaturePlain", "applySignature",
  "signatureUntouched", "replaceSignature", "commitPickerSignature", "applyFromSignature",
]);
const replaceSignature = signatureSwap.replaceSignature;
const commitPickerSignature = signatureSwap.commitPickerSignature;
const applyFromSignature = signatureSwap.applyFromSignature;
const swapped = replaceSignature("Hello\n\n— Ada", "— Ada", "Thanks,\nAda");
assert.strictEqual(swapped.applied, true);
assert.strictEqual(swapped.body, "Hello\n\nThanks,\nAda");
const dirty = replaceSignature("Hello\n\n— Ada\n\nps", "— Ada", "Thanks");
assert.strictEqual(dirty.applied, false);
assert.strictEqual(dirty.body, "Hello\n\n— Ada\n\nps");
const clearedPick = commitPickerSignature("Hello\n\n— Ada", "— Ada", "");
assert.strictEqual(clearedPick.body, "Hello");
assert.strictEqual(clearedPick.previous, "— Ada");
const afterClear = replaceSignature(clearedPick.body, clearedPick.previous, "Thanks");
assert.strictEqual(afterClear.applied, false);
assert.strictEqual(afterClear.body, "Hello");
const fromDomain = applyFromSignature({
  follows: true, body: "Hello\n\n— Ada", previous: "— Ada", pack: domainPack,
  accountId: "gmail-ada", policyDomain: "gmail.com", rows: domainPack.signatures,
});
assert.strictEqual(fromDomain.applied, true);
assert.strictEqual(fromDomain.pickerId, "s1");
assert.strictEqual(fromDomain.body, "Hello\n\nThanks,\nAda");
assert.strictEqual(fromDomain.previous, "Thanks,\nAda");
assert.strictEqual(fromDomain.html, "<p>Thanks,<br>Ada</p>");
const textPick = applyFromSignature({
  follows: true, body: "", previous: "", pack: domainPack,
  accountId: "gmail-ada", policyDomain: "northstar.example", rows: domainPack.signatures,
});
assert.strictEqual(textPick.applied, true);
assert.strictEqual(textPick.pickerId, "s2");
assert.strictEqual(textPick.html, "— Ada");
const coloredRow = { id: "s3", name: "Color", html: '<p><font color="#c0392b"><span style="background-color:#fff3a0">Ada</span></font></p>' };
assert.strictEqual(signatureSwap.signatureMarkup(coloredRow), coloredRow.html);
assert.strictEqual(signatureSwap.signatureMarkup({ text: "Thanks,\nAda" }), "Thanks,<br>Ada");
assert.strictEqual(signatureSwap.signatureMarkup({ html: "  <p>Hi</p>  ", text: "nope" }), "<p>Hi</p>");
assert.strictEqual(signatureSwap.signatureMarkup(null), "");
const draftBody = applyFromSignature({
  follows: false, body: "Draft", previous: "", pack: domainPack,
  accountId: "gmail-ada", policyDomain: "northstar.example", rows: domainPack.signatures,
});
assert.strictEqual(draftBody.applied, false);
assert.strictEqual(draftBody.body, "Draft");
assert.strictEqual(draftBody.pickerId, null);
assert.deepStrictEqual(signatureRows({ signatures: [] }), []);
assert.deepStrictEqual(signatureRows(null), []);
const signatureDraft = extractFunction(appJs, "signatureDraft");
const signatureFields = extractFunction(appJs, "signatureFields");
assert.deepStrictEqual(signatureDraft({ name: " Work ", body: "Hi", html: false, isDefault: true }), {
  name: "Work",
  text: "Hi",
  isDefault: true,
});
assert.deepStrictEqual(signatureDraft({ id: "s1", name: "Work", body: "<p>Hi</p>", html: true, isDefault: false }), {
  id: "s1",
  name: "Work",
  html: "<p>Hi</p>",
  isDefault: false,
});
assert.deepStrictEqual(signatureDraft({ name: "Work", body: "Hi", domains: ["@NORTHSTAR.example", " Gmail.com "] }), {
  name: "Work",
  text: "Hi",
  isDefault: false,
  domains: ["@NORTHSTAR.example", " Gmail.com "],
});
assert.deepStrictEqual(signatureFields(null, true), { id: "", name: "", body: "", html: false, isDefault: false });
assert.deepStrictEqual(signatureFields({ id: "s1", name: "Work", html: "<p>Hi</p>", text: "nope" }, true), {
  id: "s1",
  name: "Work",
  body: "<p>Hi</p>",
  html: true,
  isDefault: true,
});
assert.deepStrictEqual(signatureFields({ id: "s2", name: "Short", text: "— Ada" }, false), {
  id: "s2",
  name: "Short",
  body: "— Ada",
  html: false,
  isDefault: false,
});
for (const channel of [
  "mail:listSignatures",
  "mail:translateStart",
  "mail:translateCancel",
  "mail:translate:event",
]) {
  assert.ok(registered.has(channel), `preload does not register ${channel}`);
  assert.ok(used.has(channel), `renderer does not call ${channel}`);
}
assert.ok(appJs.includes('"Translate"') && appJs.includes('"Cancel"') && appJs.includes('"No signatures."'));
assert.ok(html.includes('id="signature"') && html.includes("No signatures."));
assert.ok(css.includes(".translate") && css.includes(".translation") && css.includes(".body p"));
for (const channel of ["mail:upsertSignature", "mail:deleteSignature"]) {
  assert.ok(registered.has(channel), `preload does not register ${channel}`);
  assert.ok(used.has(channel), `renderer does not call ${channel}`);
}
assert.ok(html.includes('id="signatures"') && html.includes('id="signature-name"') && html.includes('id="signature-body"'));
assert.ok(html.includes('id="signature-html" type="checkbox" checked') && html.includes('id="signature-identity-help"') && html.includes('id="signatures-open"'));
assert.ok(html.includes('id="signature-editor"') && html.includes('id="signature-format"') && html.includes('class="compose-editor"'));
assert.ok(html.includes('data-command="foreColor"') && html.includes('data-command="hiliteColor"'));
assert.ok(html.split('aria-label="Text color"').length - 1 >= 2);
assert.ok(html.split('aria-label="Highlight"').length - 1 >= 2);
assert.ok(functionSource(appJs, "clearSignatureForm").includes('signature-html").checked = true'));
assert.ok(functionSource(appJs, "wireComposeFormat").includes('$("signature-format")'));
assert.ok(functionSource(appJs, "wireComposeFormat").includes('$("signature-editor")') && functionSource(appJs, "wireComposeFormat").includes('$("compose-editor")'));
const richEditorSource = functionSource(appJs, "bindRichEditor");
assert.ok(richEditorSource.includes('pastePolicy = "editor-input"') && richEditorSource.includes("serialize(html, pastePolicy)"));
assert.ok(functionSource(appJs, "revealEditorStyles").includes("background-color"));
assert.ok(css.includes(".compose-color") && css.includes("#signature-form .compose-editor") && css.includes("#signature-form textarea"));
assert.ok(html.includes('id="brain-compose-bcc"') && html.includes("Account default is used when From has no domain signature"));
assert.ok(html.includes('id="signatures-from-compose"'));
assert.ok(html.includes("Saved on this computer for the selected account"));
assert.ok(html.includes("does not replace the account default"));
assert.ok(fs.readFileSync(path.join(root, "renderer/brain-compose.js"), "utf8").includes("Edit signature"));
assert.ok(html.includes("Sends while the app is open"));
assert.ok(!html.includes("Sample signatures"));
assert.ok(!appJs.includes("Sample mailbox"));
assert.ok(appJs.includes("No mailbox yet"));
assert.ok(appJs.includes("Connect a mailbox to download messages here."));
assert.ok(appJs.includes("mail:cancelScheduled"));
assert.ok(functionSource(appJs, "connectButton").includes("Connect account"));
assert.ok(functionSource(appJs, "renderReader").includes("connectButton()"));
assert.ok(functionSource(appJs, "renderAccounts").includes("connectButton()"));
assert.ok(!html.includes('id="banner"'));
assert.ok(appJs.includes('"Add a name."') && appJs.includes('"Add signature text."'));
assert.ok(css.includes(".signature-row") && css.includes("#signatures-status") && css.includes("#signature-form textarea"));

const updateView = extractFunction(appJs, "updateView");
const idle = updateView({}, "0.1.0");
assert.strictEqual(idle.version, "0.1.0");
assert.strictEqual(idle.status, "Updates have not been checked yet.");
assert.strictEqual(idle.error, "");
assert.strictEqual(idle.install, false);
assert.strictEqual(idle.busy, false);
assert.strictEqual(idle.attention, false);
assert.strictEqual(updateView({ enabled: false }, "0.1.0").status, "Updater is off until the app is packaged.");
const failed = updateView({ error: "network", downloaded: true }, "");
assert.strictEqual(failed.status, "Downloaded update retained.");
assert.strictEqual(failed.error, "network");
assert.strictEqual(failed.install, true, "a revalidated retained download keeps its explicit retry action");
assert.strictEqual(failed.attention, false, "a failed check stays quiet even if a download flag is still set");
assert.strictEqual(updateView({ downloaded: true, version: "0.2.0" }, "0.1.0").status, "Update 0.2.0 ready.");
assert.strictEqual(updateView({ downloaded: true, version: "0.2.0" }, "0.1.0").install, true);
assert.strictEqual(updateView({ downloaded: true, version: "0.2.0" }, "0.1.0").attention, true);
assert.strictEqual(updateView({ downloaded: true }, "").status, "Update ready.");
const downloading = updateView({ downloading: true, progress: 42.2 }, "");
assert.strictEqual(downloading.status, "Downloading 42%…");
assert.strictEqual(downloading.busy, true);
assert.strictEqual(downloading.install, false);
assert.strictEqual(downloading.attention, true);
assert.strictEqual(updateView({ checking: true }, "").status, "Checking for updates…");
assert.strictEqual(updateView({ checking: true }, "").busy, true);
assert.strictEqual(updateView({ checking: true }, "").attention, false);
assert.strictEqual(updateView({ checking: true, available: true }, "").attention, true);
const installing = updateView({ installing: true, downloaded: true, version: "0.2.0" }, "");
assert.strictEqual(installing.status, "Installing…");
assert.strictEqual(installing.install, false);
assert.strictEqual(installing.busy, true);
assert.strictEqual(installing.attention, true);
assert.strictEqual(updateView({ available: true, version: "0.2.0" }, "").status, "Update 0.2.0 available.");
assert.strictEqual(updateView({ available: true }, "").status, "Update available.");
assert.strictEqual(updateView({ available: true }, "").attention, true);
assert.strictEqual(updateView({ manualRequired: true }, "").attention, true);
assert.strictEqual(updateView({ lastCheckedAt: "2026-10-18T08:00:00Z" }, "").attention, false);
const needsToken = updateView({
  needsToken: true,
  available: true,
  error: "404 releases.atom",
}, "0.1.0");
assert.strictEqual(needsToken.status, "Update failed.");
assert.ok(!needsToken.status.includes("available"));
assert.ok(!needsToken.status.includes("Private"));
assert.strictEqual(needsToken.attention, false);
const rejectedToken = updateView({
  needsToken: true,
  available: true,
  error: "The GitHub token configured for Coke1120/Morrow-Mail was rejected.",
}, "0.1.0");
assert.strictEqual(rejectedToken.status, "Update failed.");
assert.ok(!rejectedToken.status.includes("available"));
assert.ok(!appJs.includes("Private updates"));
assert.ok(!appJs.includes("private repo"));
assert.strictEqual(updateView(null, 12).version, "");
assert.strictEqual(updateView(null, 12).status, "Updates have not been checked yet.");
assert.strictEqual(updateView({ downloading: true, progress: "nope" }, "").status, "Downloading 0%…");

const prefRows = extractFunction(appJs, "prefRows");
const readPref = extractFunction(appJs, "readPref");
const applyPref = extractFunction(appJs, "applyPref");
const control = { checked: false, value: "" };
applyPref("bool", control, true);
assert.strictEqual(readPref("bool", control), true);
applyPref("bool", control, false);
assert.strictEqual(readPref("bool", control), false);
applyPref("seconds", control, 0);
assert.strictEqual(readPref("seconds", control), 0);
applyPref("seconds", control, 30);
assert.strictEqual(readPref("seconds", control), 30);
control.value = "nope";
assert.strictEqual(readPref("seconds", control), "nope");
applyPref("text", control, "#7C3AED");
assert.strictEqual(readPref("text", control), "#7C3AED");
applyPref("select", control, "dark");
assert.strictEqual(readPref("select", control), "dark");
applyPref("bool-select", control, true);
assert.strictEqual(control.value, "true");
assert.strictEqual(readPref("bool-select", control), true);
applyPref("bool-select", control, false);
assert.strictEqual(control.value, "false");
assert.strictEqual(readPref("bool-select", control), false);
applyPref("text", control, null);
assert.strictEqual(control.value, "");
const prefs = prefRows();
assert.strictEqual(prefs.length, 18);
const prefKinds = new Set();
for (const [id, getChannel, setChannel, kind] of prefs) {
  assert.ok(html.includes('id="' + id + '"'), `settings control missing ${id}`);
  assert.ok(registered.has(getChannel), `preload does not register ${getChannel}`);
  assert.ok(registered.has(setChannel), `preload does not register ${setChannel}`);
  assert.ok(used.has(getChannel) && used.has(setChannel), `renderer does not call ${setChannel}`);
  assert.ok(kind === "select" || kind === "text" || kind === "bool" || kind === "bool-select" || kind === "seconds" || kind === "days");
  prefKinds.add(kind);
}
assert.ok(prefKinds.has("select") && prefKinds.has("text") && prefKinds.has("bool") && prefKinds.has("seconds"));
const settingsHtml = html.slice(html.indexOf('id="settings"'), html.indexOf("</dialog>", html.indexOf('id="settings"')));
assert.ok(settingsHtml.includes("<select") && settingsHtml.includes('type="checkbox"') && settingsHtml.includes('type="number"'));
assert.ok(settingsHtml.includes('id="ai-base"') && settingsHtml.includes('id="ai-model"') && settingsHtml.includes('id="ai-key"'));
assert.ok(settingsHtml.includes('type="password"') && settingsHtml.includes('id="ai-model"') && settingsHtml.includes('id="ai-model-select"'));
assert.ok(settingsHtml.includes('id="ai-model-chooser"') && !settingsHtml.includes("<datalist") && !settingsHtml.includes('list="ai-model-list"'));
assert.match(settingsHtml, /id="pref-accent-help"/);
assert.match(settingsHtml, /Theme sets the light or dark shell/);
assert.ok(html.includes('"../shared/display-format.js"'), "renderer does not load the display format helper");
assert.ok(settingsHtml.includes('id="pref-time-format"') && settingsHtml.includes('id="pref-date-format"'));
assert.ok(settingsHtml.includes(">System<") && settingsHtml.includes(">12-hour<") && settingsHtml.includes(">24-hour<"));
assert.ok(settingsHtml.includes("22/10/2026") && settingsHtml.includes("22 October 2026"));
assert.ok(settingsHtml.includes("10/22/2026") && settingsHtml.includes("2026-10-22") && settingsHtml.includes("22 Oct 2026"));
assert.ok(settingsHtml.indexOf('id="pref-accent"') < settingsHtml.indexOf('id="pref-time-format"'));
assert.ok(settingsHtml.indexOf('id="pref-time-format"') < settingsHtml.indexOf('id="pref-date-format"'));
assert.ok(functionSource(appJs, "listWhen").includes("displayStamp"));
assert.ok(functionSource(appJs, "threadCalendarTime").includes('displayStamp(date, "list"'));
assert.ok(functionSource(appJs, "threadAbsoluteTime").includes("shownWhen"));
assert.ok(functionSource(appJs, "clockLabel").includes("displayStamp"));
assert.ok(functionSource(appJs, "takePref").includes("morrow:configGetTimeFormat"));
assert.ok(functionSource(appJs, "paintPrefs").includes("repaintClockSurfaces"));
assert.ok(!html.includes("NORTHSTAR"));
assert.ok(html.includes("@example.com = colleague@example.com, team@example.org"));
assert.ok(html.includes("ada@example.org = example.com"));
assert.ok(html.includes("A domain row applies only to that From domain"));
assert.ok(!fs.readFileSync(path.join(root, "docs/BRAIN_AGENT.md"), "utf8").includes("NORTHSTAR"));
assert.ok(functionSource(appJs, "chooseFetchedModel").includes("paintAiDirty"));
assert.ok(functionSource(appJs, "chooseFetchedModel").includes('new Event("input"'));
assert.ok(functionSource(appJs, "fetchAiModels").includes("applyFetchedModels"));
assert.ok(functionSource(appJs, "fetchAiModels").includes("host:aiListModels"));
assert.ok(!appJs.includes("ai-model-list"));
assert.ok(settingsHtml.includes("Save AI") && settingsHtml.includes("Fetch models") && settingsHtml.includes("Test connection"));
const aiSettingsHtml = settingsHtml.slice(settingsHtml.indexOf('id="settings-ai"'), settingsHtml.indexOf('id="settings-mailbox"'));
assert.doesNotMatch(aiSettingsHtml, /type="checkbox"|id="ai-connection-details"/);
assert.match(functionSource(appJs, "fetchAiModels"), /host:aiListModels/);
// #158: remote-image privacy, visible fold loading, and field-level errors.
assert.match(settingsHtml, /id="pref-images"[^>]*aria-describedby="pref-images-help"/);
const remoteImagesHelp = settingsHtml.slice(settingsHtml.indexOf('id="pref-images-help"')).split("</p>")[0];
assert.match(remoteImagesHelp, /tracking|report when/i);
assert.ok(css.includes(".fold-loading") && css.includes(".fold-loading-spin"));
assert.ok(functionSource(appJs, "loadSettingsFold").includes("setSettingsFoldLoading"));
const fieldErrorSource = functionSource(appJs, "setFieldError");
assert.ok(fieldErrorSource.includes("aria-invalid") && fieldErrorSource.includes("aria-describedby"));
for (const statusName of ["setAiStatus", "setOooStatus", "setBotStatus"]) {
  assert.ok(functionSource(appJs, statusName).includes("setFieldError"), `${statusName} must attach field errors`);
}
for (const channel of ["host:aiGetConfig", "host:aiSaveConfig", "host:aiTest", "host:aiListModels"]) {
  assert.ok(appJs.includes('"' + channel + '"'), channel);
  assert.ok(registered.has(channel), `preload does not register ${channel}`);
}

checkDisplayFormats();
function checkDisplayFormats() {
  const display = require("../shared/display-format");
  const afternoon = new Date(2026, 9, 22, 15, 4, 7);
  const morning = new Date(2026, 9, 5, 9, 5, 0);
  const en = { locale: "en-US" };
  const gb = { locale: "en-GB" };
  const prefs = (timeFormat, dateFormat) => ({ timeFormat, dateFormat });
  assert.strictEqual(display.castTimeFormat("12H", false), null);
  assert.strictEqual(display.castTimeFormat("12H", true), "system");
  assert.strictEqual(display.castTimeFormat(" 24h ", false), "24h");
  assert.strictEqual(display.castTimeFormat(12, true), "system");
  assert.strictEqual(display.castDateFormat("dd-mm-yyyy", false), null);
  assert.strictEqual(display.castDateFormat("DD/MM/YYYY", false), null);
  assert.strictEqual(display.castDateFormat("  d mmm yyyy  ", false), "d mmm yyyy");
  assert.strictEqual(display.castDateFormat(null, true), "system");
  assert.deepStrictEqual(display.TIME_FORMATS, ["system", "12h", "24h"]);
  assert.deepStrictEqual(display.DATE_FORMATS, ["system", "dd/mm/yyyy", "dd/mmmm/yyyy", "mm/dd/yyyy", "yyyy-mm-dd", "d mmm yyyy"]);
  assert.strictEqual(display.formatDate(afternoon, prefs("system", "dd/mm/yyyy"), en), "22/10/2026");
  assert.strictEqual(display.formatDate(afternoon, prefs("system", "dd/mmmm/yyyy"), en), "22 October 2026");
  assert.strictEqual(display.formatDate(afternoon, prefs("system", "mm/dd/yyyy"), en), "10/22/2026");
  assert.strictEqual(display.formatDate(afternoon, prefs("system", "yyyy-mm-dd"), en), "2026-10-22");
  assert.strictEqual(display.formatDate(afternoon, prefs("system", "d mmm yyyy"), en), "22 Oct 2026");
  assert.strictEqual(display.formatDate(morning, prefs("system", "dd/mm/yyyy"), en), "05/10/2026");
  assert.strictEqual(display.formatDate(morning, prefs("system", "dd/mmmm/yyyy"), en), "05 October 2026");
  assert.strictEqual(display.formatDate(morning, prefs("system", "mm/dd/yyyy"), en), "10/05/2026");
  assert.strictEqual(display.formatDate(morning, prefs("system", "yyyy-mm-dd"), en), "2026-10-05");
  assert.strictEqual(display.formatDate(morning, prefs("system", "d mmm yyyy"), en), "5 Oct 2026");
  assert.strictEqual(display.formatDate(afternoon, prefs("system", "system"), en), afternoon.toLocaleDateString("en-US"));
  assert.strictEqual(display.formatDate(afternoon, prefs("system", "system"), gb), afternoon.toLocaleDateString("en-GB"));
  assert.strictEqual(display.formatTime(afternoon, prefs("12h", "system"), en), "3:04 PM");
  assert.strictEqual(display.formatTime(morning, prefs("12h", "system"), en), "9:05 AM");
  assert.strictEqual(display.formatTime(afternoon, prefs("24h", "system"), en), "15:04");
  assert.strictEqual(display.formatTime(morning, prefs("24h", "system"), en), "09:05");
  assert.strictEqual(display.formatTime(afternoon, prefs("12h", "system"), gb), "3:04 pm");
  assert.strictEqual(display.formatTime(morning, prefs("12h", "system"), gb), "9:05 am");
  assert.strictEqual(display.formatTime(afternoon, prefs("24h", "system"), gb), "15:04");
  assert.strictEqual(
    display.formatTime(afternoon, prefs("system", "system"), gb),
    afternoon.toLocaleTimeString("en-GB", { hour: "numeric", minute: "2-digit" }),
  );
  assert.strictEqual(
    display.formatTime(afternoon, prefs("system", "system"), en),
    afternoon.toLocaleTimeString("en-US", { hour: "numeric", minute: "2-digit" }),
  );
  assert.strictEqual(display.formatDateTime(afternoon, prefs("24h", "yyyy-mm-dd"), en), "2026-10-22, 15:04");
  assert.strictEqual(display.formatDateTime(afternoon, prefs("12h", "d mmm yyyy"), en), "22 Oct 2026, 3:04 PM");
  assert.strictEqual(
    display.formatDateTime(afternoon, prefs("system", "system"), en),
    afternoon.toLocaleString("en-US"),
  );
  assert.ok(!display.formatDateTime(afternoon, prefs("24h", "yyyy-mm-dd"), en).includes(":07"));
  const sameDay = new Date(2026, 9, 22, 8, 0, 0);
  assert.strictEqual(display.formatListWhen(afternoon, sameDay, prefs("12h", "yyyy-mm-dd"), en), "3:04 PM");
  assert.strictEqual(display.formatListWhen(morning, afternoon, prefs("system", "dd/mm/yyyy"), en), "05/10/2026");
  assert.strictEqual(
    display.formatListWhen(new Date(2026, 0, 2, 15, 4), afternoon, prefs("system", "system"), en),
    new Date(2026, 0, 2, 15, 4).toLocaleDateString("en-US", { month: "short", day: "numeric" }),
  );
  assert.strictEqual(
    display.formatListWhen(new Date(2025, 0, 2, 15, 4), afternoon, prefs("system", "system"), en),
    new Date(2025, 0, 2, 15, 4).toLocaleDateString("en-US"),
  );
  assert.strictEqual(display.formatMonthLabel(afternoon, prefs("system", "system"), en), "October 2026");
  assert.strictEqual(display.formatMonthLabel(afternoon, prefs("system", "dd/mmmm/yyyy"), en), "October 2026");
  assert.strictEqual(display.formatMonthLabel(afternoon, prefs("system", "d mmm yyyy"), en), "Oct 2026");
  assert.strictEqual(display.formatMonthLabel(afternoon, prefs("system", "yyyy-mm-dd"), en), "2026-10");
  assert.strictEqual(display.formatMonthLabel(afternoon, prefs("system", "dd/mm/yyyy"), en), "10/2026");
  assert.strictEqual(display.formatMonthLabel(afternoon, prefs("system", "mm/dd/yyyy"), en), "10/2026");
  const weekdays = display.weekdayLabels(en);
  assert.strictEqual(weekdays.length, 7);
  assert.strictEqual(weekdays[0], "Sun");
  assert.deepStrictEqual(display.weekdayLabels({ locale: "en-US", narrow: true })[0], "S");
  assert.strictEqual(display.formatTime(new Date("nope"), prefs("12h", "system"), en), "");
  assert.strictEqual(display.formatDate(null, prefs("system", "yyyy-mm-dd"), en), "");
}

for (const channel of ["host:updateGetState", "host:updateCheck", "host:updateInstall"]) {
  assert.ok(registered.has(channel), `preload does not register ${channel}`);
  assert.ok(used.has(channel), `renderer does not call ${channel}`);
}
for (const doc of ["docs/PACKAGING.md", "docs/UPDATER_TEST.md"]) {
  const text = fs.readFileSync(path.join(root, doc), "utf8");
  assert.ok(text.includes("github-update.json"), doc);
  assert.ok(text.includes("private: false"), doc);
  assert.ok(!text.includes("private: true"), doc);
  assert.ok(!text.includes("private repo"), doc);
  assert.ok(!text.includes("returns 404"), doc);
}
assert.ok(!html.includes('id="updates"') && !html.includes('id="update-check"'));
assert.ok(html.includes('id="rail-about"') && html.includes('id="about-update-install"') && html.includes('id="update-attention"'));
assert.ok(html.includes('id="rail-folders"') && html.includes('id="provider-panel"'));
assert.ok(html.includes("Check for updates") && html.includes("Restart and install"));
assert.ok(html.includes('id="settings"') && html.includes('id="prefs"') && html.includes("Settings → AI"));
assert.ok(css.includes("#about-version") && css.includes("#prefs") && css.includes("#settings-status") && css.includes(".update-attention"));

const timing = loadFunctions(appJs, ["snoozeUntil", "scheduleAt"]);
const laterAfternoon = new Date("2026-10-16T15:00:00");
assert.strictEqual(timing.scheduleAt("1h", "", laterAfternoon).getTime(), snoozeUntil("1h", laterAfternoon).getTime());
assert.strictEqual(timing.scheduleAt("tonight", "", laterAfternoon).getHours(), 18);
assert.strictEqual(timing.scheduleAt("morning", "", laterAfternoon).getHours(), 8);
const picked = timing.scheduleAt("custom", "2026-10-17T09:30", laterAfternoon);
assert.strictEqual(picked.getFullYear(), 2026);
assert.strictEqual(picked.getMonth(), 9);
assert.strictEqual(picked.getDate(), 17);
assert.strictEqual(picked.getHours(), 9);
assert.strictEqual(picked.getMinutes(), 30);
assert.strictEqual(timing.scheduleAt("custom", "2026-10-16T14:00", laterAfternoon), null);
assert.strictEqual(timing.scheduleAt("custom", "", laterAfternoon), null);
assert.strictEqual(timing.scheduleAt("custom", "nope", laterAfternoon), null);
assert.strictEqual(timing.scheduleAt("nope", "", laterAfternoon), null);

const scheduledRows = extractFunction(appJs, "scheduledRows");
const scheduledLine = extractFunction(appJs, "scheduledLine");
assert.deepStrictEqual(scheduledRows(null), []);
assert.deepStrictEqual(scheduledRows({ records: [] }), []);
assert.deepStrictEqual(scheduledRows([{ id: "a" }, null, { subject: "no id" }]).map((row) => row.id), ["a"]);
const line = scheduledLine({ subject: "Hi", to: "ada@example.com", sendAt: "2026-10-17T09:30:00" });
assert.ok(line.includes("Hi") && line.includes("ada@example.com"));
assert.strictEqual(scheduledLine({ subject: "  ", to: "" }), "(no subject) · Unknown time · Pending");
assert.strictEqual(scheduledLine({ subject: "Hi", to: ["ada@example.com", "grace@example.com"] }).includes("ada@example.com, grace@example.com"), true);

assert.ok(html.includes('id="settings-accounts"'));
assert.ok(appJs.includes("Push connected") && appJs.includes("Checking periodically"));
assert.ok(appJs.includes("mail:setOnline"));
const pushStatusLabel = extractFunction(appJs, "pushStatusLabel");
assert.strictEqual(pushStatusLabel({ push: "push", platform: "imap" }), "Push connected");
assert.strictEqual(pushStatusLabel({ push: "polling", platform: "imap" }), "Checking periodically");
assert.strictEqual(pushStatusLabel({ platform: "imap" }), "Checking periodically");
assert.strictEqual(pushStatusLabel(null), "Checking periodically");
assert.ok(appJs.includes("mail:searchLocal"));
assert.ok(!functionSource(appJs, "filteredEmails").includes("mail:search"));
assert.ok(!functionSource(appJs, "filteredEmails").includes("textBody"));
const independentDoc = fs.readFileSync(path.join(root, "docs/INDEPENDENT_UI.md"), "utf8");
const parityDoc = fs.readFileSync(path.join(root, "docs/PARITY_SHELL.md"), "utf8");
assert.ok(independentDoc.includes("compose window"));
assert.ok(parityDoc.includes("compose window"));
assert.ok(!independentDoc.includes("then the compose dialog"));
assert.ok(!parityDoc.includes("same compose dialog"));
assert.ok(!independentDoc.includes("85% of the window width"));
assert.ok(!parityDoc.includes("85% of the window width"));
assert.ok(fs.readFileSync(path.join(root, "docs/BRAIN_AGENT.md"), "utf8").includes("Drafts open in a compose window."));
assert.ok(fs.readFileSync(path.join(root, "docs/adr/2026-10-21-macos-close-hides.md"), "utf8").includes("compose window"));
assert.ok(independentDoc.includes("All Account Mail"));
assert.ok(parityDoc.includes("All Account Mail"));
assert.ok(independentDoc.includes("Starred and Unread sit beside Inbox"));
assert.ok(parityDoc.includes("Starred and Unread are separate aggregate rows"));
assert.ok(independentDoc.includes("Gmail uses All Mail"));
assert.ok(parityDoc.includes("Gmail uses All Mail"));
assert.ok(!parityDoc.includes("filters this view to unread Inbox messages"));
assert.ok(!independentDoc.includes("All Inbox") && !parityDoc.includes("All Inbox"));
assert.ok(independentDoc.includes("All removes the date bound"));
assert.ok(independentDoc.includes("already downloaded"));
assert.ok(independentDoc.includes("last 180 days"));
assert.ok(independentDoc.includes("advertises IDLE"));
assert.ok(parityDoc.includes("Push: on"));
assert.ok(parityDoc.includes("Push: polling"));
assert.ok(parityDoc.includes("about every 25 minutes"));
assert.ok(!independentDoc.includes("last 30 days"));
assert.ok(parityDoc.includes("All by default, or 365 days, or 180 days"));
assert.ok(parityDoc.includes("Shortening the horizon keeps mail already stored."));
assert.ok(!parityDoc.includes("30-day window"));
assert.ok(!parityDoc.includes("Older than 30 days"));
assert.ok(parityDoc.includes("does not call `mail:search`"));
assert.ok(appJs.includes("Searching downloaded mail"));
assert.ok(html.includes("Search downloaded mail"));
assert.ok(registered.has("mail:syncStatus"));
const syncStatusLabel = loadFunctions(appJs, ["redactDebugText", "syncStatusLabel"]).syncStatusLabel;
assert.strictEqual(syncStatusLabel({ state: "paused", message: "Paused for rate limit" }), "Paused for rate limit");
assert.strictEqual(syncStatusLabel({ state: "done" }), "Not synced yet");
assert.strictEqual(syncStatusLabel(null), "");
assert.strictEqual(syncStatusLabel({ state: "error", message: "password: hunter2" }), "password [redacted]");
const syncUi = loadFunctions(appJs, ["redactDebugText", "phaseWord", "syncClock", "syncDetail", "syncButtonLabel"]);
assert.strictEqual(syncUi.phaseWord("listing"), "Listing folders");
assert.strictEqual(syncUi.phaseWord("fetching"), "Fetching mail");
assert.strictEqual(syncUi.syncClock(0), "");
assert.ok(syncUi.syncClock(Date.UTC(2026, 0, 2, 15, 4)));
assert.strictEqual(syncUi.syncDetail(null), "");
assert.ok(syncUi.syncDetail({
  state: "syncing",
  phase: "fetching",
  accountLabel: "ada@example.com",
  folderLabel: "Inbox",
  lastSuccessAt: Date.UTC(2026, 0, 2, 15, 4),
}).includes("ada@example.com") && syncUi.syncDetail({
  state: "syncing",
  phase: "fetching",
  accountLabel: "ada@example.com",
  folderLabel: "Inbox",
}).includes("Fetching mail"));
assert.ok(syncUi.syncDetail({ state: "error", accountLabel: "ada@example.com", folderLabel: "Inbox", lastError: "Sync failed" }).includes("Sync failed"));
assert.ok(!syncUi.syncDetail({ state: "error", lastError: "password: hunter2 ya29.secrettoken" }).includes("hunter2"));
assert.strictEqual(syncUi.syncDetail({ state: "paused", message: "Paused for rate limit" }), "Paused for rate limit · Waiting before retrying");
assert.ok(syncUi.syncDetail({ state: "done", accountId: "a", folderId: "inbox", accountLabel: "Ada", folderLabel: "Inbox", lastSuccessAt: Date.UTC(2026, 0, 2, 15, 4) }).startsWith("Ada · Inbox · Last checked "));
assert.strictEqual(syncUi.syncButtonLabel({ state: "syncing" }), "Syncing");
assert.strictEqual(syncUi.syncButtonLabel({ state: "error" }), "Sync failed");
assert.strictEqual(syncUi.redactDebugText("bearer ya29.secretvalue password: hunter2"), "bearer [redacted] password [redacted]");
assert.strictEqual(syncUi.redactDebugText("api_key=sk-abcdefghij1234567890"), "api_key [redacted]");
assert.ok(syncUi.redactDebugText("synced ada@example.com").includes("ada@example.com"));
assert.ok(html.includes('id="sync-detail"') && html.includes('id="log-panel"') && html.includes('id="nav-collapse"') && html.includes('id="settings-support-log"') && !html.includes('id="rail-log"'));
assert.ok(html.includes('id="rail-shortcuts"') && html.includes('id="features-panel"'));
assert.ok(!html.includes('id="shortcuts-panel"'));
assert.ok(html.indexOf('id="rail-shortcuts"') < html.indexOf('id="rail-about"'));
assert.ok(html.indexOf('id="settings-support"') < html.indexOf('id="settings-support-log"'));
assert.ok(html.includes('data-label="Calendar"') && html.includes('data-label="Settings"') && html.includes('id="agent-tab-brain"'));
assert.ok(html.indexOf('id="settings-open"') < html.indexOf('id="refresh"'));
assert.ok(html.indexOf('id="rail-mail"') < html.indexOf('id="settings-open"'));
assert.ok(registered.has("host:getDebugLog") && registered.has("mail:getSyncStatus"));
assert.ok(appJs.includes("host:getDebugLog") && appJs.includes("mail:getSyncStatus"));
assert.ok(css.includes('html[data-nav="collapsed"]') && css.includes(".sync-detail"));
assert.ok(html.indexOf('id="side-mail"') < html.indexOf('id="compose-open"') && !html.includes('id="scheduled-open"') && !html.includes('id="mail-ooo-open"') && html.includes('id="outbox-scheduled-open"'));
assert.ok(html.indexOf('id="list-head"') < html.indexOf('id="mail-view-control"') && html.indexOf('id="mail-view-control"') < html.indexOf('id="message-list"'));
assert.ok(css.includes('.workspace[data-view="mail"] > header'));
assert.ok(!fs.readFileSync(path.join(root, "renderer/compact-mail.js"), "utf8").includes("innerHTML"));
assert.ok(!fs.readFileSync(path.join(root, "renderer/reader-navigation.js"), "utf8").includes("innerHTML"));
{
  const navDom = new (require("jsdom").JSDOM)('<article id="reader"><div class="reader-actions"><button type="button" data-action="reply">Reply</button></div></article>');
  const navCtx = { window: navDom.window, document: navDom.window.document, module: { exports: {} } };
  require("node:vm").runInNewContext(fs.readFileSync(path.join(root, "renderer/reader-navigation.js"), "utf8"), navCtx);
  const navApi = navCtx.module.exports;
  const hist = navApi.history();
  hist.record({ accountId: "a", id: "1" });
  hist.record({ accountId: "a", id: "2" });
  const pane = navDom.window.document.getElementById("reader");
  navApi.renderHistory(pane, hist, () => {});
  const bar = pane.querySelector(":scope > .reader-actions");
  assert.strictEqual(pane.querySelector(":scope > .reader-navigation"), null);
  assert.strictEqual(bar.firstElementChild.className, "reader-history-nav");
  const backBtn = bar.querySelector('[data-action="reader-back"]');
  const fwdBtn = bar.querySelector('[data-action="reader-forward"]');
  assert.strictEqual(backBtn.getAttribute("aria-label"), "Back");
  assert.strictEqual(backBtn.title, "Back");
  assert.strictEqual(backBtn.disabled, false);
  assert.strictEqual(fwdBtn.getAttribute("aria-label"), "Forward");
  assert.strictEqual(fwdBtn.title, "Forward");
  assert.strictEqual(fwdBtn.disabled, true);
}
{
  const stickyBlock = css.slice(css.indexOf(".reader-actions {"), css.indexOf(".reader-history-nav {"));
  assert.ok(stickyBlock.includes("position: sticky") && stickyBlock.includes("top: 0") && stickyBlock.includes("left: 0"), "reader-actions must stick to top/left");
  assert.ok(stickyBlock.includes("background: var(--paper)"), "reader-actions must use opaque paper background");
  assert.ok(css.includes("scroll-padding-top: var(--reader-scroll-padding-top"), "#reader must expose scroll-padding-top");
  assert.ok(/\.reader-actions,\r?\n  \.reader-find \{\r?\n    background: Canvas;/.test(css), "forced-colors must keep opaque Canvas sticky headers");
  const findCss = fs.readFileSync(path.join(root, "renderer/reader-find.css"), "utf8");
  assert.ok(findCss.includes("top: var(--reader-actions-height, 0px)") && findCss.includes("left: 0"), "reader-find must stack below sticky reader-actions");
  const posDom = new (require("jsdom").JSDOM)('<article id="reader"><div class="reader-actions"></div><div><div class="body" aria-label="Message body"><p>Hello</p></div></div></article>', { pretendToBeVisual: true });
  const posCtx = { window: posDom.window, document: posDom.window.document };
  require("node:vm").runInNewContext(fs.readFileSync(path.join(root, "renderer/reader-position.js"), "utf8"), posCtx);
  const posReader = posDom.window.document.getElementById("reader");
  const posBar = posReader.querySelector(":scope > .reader-actions");
  posCtx.window.morrowReaderPosition.restore(posReader, { text: "Missing text", offset: 0 });
  assert.strictEqual(posReader.firstElementChild, posBar, "reader-position status notice must not precede sticky .reader-actions");
  assert.strictEqual(posBar.nextElementSibling?.className, "hint reader-position-status");
  const syncFn = loadFunctions(appJs, ["measureStickyHeight", "syncReaderStickyMetrics"], { readerStickyObservers: new WeakMap() });
  posBar.getBoundingClientRect = () => ({ height: 47 });
  syncFn.syncReaderStickyMetrics(posReader);
  assert.strictEqual(posReader.style.getPropertyValue("--reader-actions-height"), "47px");
  assert.strictEqual(posReader.style.getPropertyValue("--reader-scroll-padding-top"), "55px");
  posBar.remove();
  syncFn.syncReaderStickyMetrics(posReader);
  assert.strictEqual(posReader.style.getPropertyValue("--reader-actions-height"), "");
  assert.strictEqual(posReader.style.getPropertyValue("--reader-scroll-padding-top"), "");
  posDom.window.close();
}
assert.ok(parityDoc.includes("host:getDebugLog") && independentDoc.includes("mail:getSyncStatus"));
for (const name of ["mail:deleteScheduled", "mail:unschedule", "mail:cancelScheduleSend"]) {
  assert.ok(!appJs.includes(name), `renderer calls ${name}`);
}
for (const channel of ["mail:scheduleSend", "mail:listScheduled", "mail:cancelScheduled", "mail:restoreScheduled"]) {
  assert.ok(registered.has(channel), `preload does not register ${channel}`);
  assert.ok(used.has(channel), `renderer does not call ${channel}`);
}
assert.ok(appJs.includes("No scheduled mail or delivery records on this computer."));
assert.ok(html.includes('id="schedule-preset"') && html.includes('id="schedule-at"') && html.includes('id="compose-schedule"') && html.includes('id="scheduled"'));
assert.ok(html.includes("Schedule send") && html.includes("In 1 hour") && html.includes("Pick a time") && html.includes("Tomorrow morning"));
assert.ok(css.includes("#scheduled") && css.includes("#compose textarea") && css.includes("max-height: calc(100vh - 32px)"));
assert.ok(css.includes("[hidden] { display: none !important; }"));

const compose = loadFunctions(appJs, [
  "people",
  "readable",
  "addressRows",
  "replyParties",
  "remoteVisible",
  "prefixedSubject",
  "quoteBlock",
  "replyBody",
  "attachmentNote",
  "forwardBody",
  "quoteShownDefault",
  "quoteSource",
  "outgoingBody",
  "quoteWidthPref",
  "paneWidth",
  "quotePaneWidth",
  "composeLayoutMode",
  "composeFrame",
  "composeDismisses",
  "composeOutcome",
  "composeSession",
  "dismissCompose",
  "quoteStateFromSeed",
  "composeSeed",
]);
const ada = "ada.lovelace@example.com";
const engineMail = {
  id: "m-engine",
  threadId: "m-engine",
  from: "Charles Babbage <charles@example.com>",
  to: ["Ada Lovelace <ada.lovelace@example.com>"],
  cc: ["Mary Somerville <mary@example.com>"],
  subject: "Notes on the Analytical Engine",
  htmlBody: "<p>The table of operations is ready for a second reading.</p>",
  textBody: "The table of operations is ready for a second reading.",
};
assert.deepStrictEqual(engineMail.cc, ["Mary Somerville <mary@example.com>"]);
const reply = compose.composeSeed(engineMail, "reply", ada);
assert.strictEqual(reply.title, "Reply");
assert.strictEqual(reply.aiWrite, true);
assert.strictEqual(reply.to, "Charles Babbage <charles@example.com>");
assert.strictEqual(reply.subject, "Re: Notes on the Analytical Engine");
assert.strictEqual(reply.kind, "reply");
assert.strictEqual(reply.body, "");
assert.strictEqual(reply.quoteShown, true);
assert.ok(reply.quote.includes("Charles Babbage <charles@example.com> wrote:"));
assert.ok(reply.quote.includes("> The table of operations is ready for a second reading."));
assert.ok(!reply.quote.includes("<p>"));
assert.ok(!reply.quote.includes("mary@example.com"));
assert.strictEqual(reply.quoteEmail.htmlBody.includes("table of operations"), true);
assert.ok(compose.outgoingBody("Thanks.", reply.quote).startsWith("Thanks.\n\n"));
assert.ok(compose.outgoingBody("Thanks.", reply.quote).includes("> The table of operations is ready for a second reading."));
assert.strictEqual(reply.threadId, "m-engine");
assert.strictEqual(reply.inReplyTo, undefined);
const replyAll = compose.composeSeed(engineMail, "all", ada);
assert.strictEqual(replyAll.title, "Reply All");
assert.strictEqual(replyAll.aiWrite, true);
assert.strictEqual(opensAiWrite(replyAll, { aiReply: true }), true);
assert.strictEqual(opensAiWrite(reply, { aiReply: false }), false);
assert.strictEqual(reply.cc, "");
assert.strictEqual(replyAll.to, "Charles Babbage <charles@example.com>");
assert.strictEqual(replyAll.cc, "Mary Somerville <mary@example.com>");
assert.ok(!`${replyAll.to} ${replyAll.cc}`.toLowerCase().includes(ada));
const namedReply = compose.replyParties(engineMail, "Ada Lovelace <ada.lovelace@example.com>", true);
assert.ok(!`${namedReply.to} ${namedReply.cc}`.toLowerCase().includes(ada));
const own = {
  from: "Ada Lovelace <ada.lovelace@example.com>",
  to: ["Grace Hopper <grace.hopper@example.com>"],
  subject: "Re: A compiler is just another program",
  textBody: "I sketched the first pass as a table of substitutions.",
};
assert.strictEqual(compose.composeSeed(own, "reply", ada).to, "Grace Hopper <grace.hopper@example.com>");
assert.strictEqual(compose.composeSeed(own, "reply", ada).subject, "Re: A compiler is just another program");
assert.deepStrictEqual(compose.replyParties(own, ada, true), compose.replyParties(own, ada, false));
assert.deepStrictEqual(compose.replyParties(own, ada, false), {
  to: "Grace Hopper <grace.hopper@example.com>",
  cc: "",
});
const sentAll = compose.replyParties({
  from: "Ada Lovelace <ada.lovelace@example.com>",
  to: ["Grace Hopper <grace.hopper@example.com>", "Mary Somerville <mary@example.com>"],
  cc: ["Charles Babbage <charles@example.com>", "Ada Lovelace <ada.lovelace@example.com>"],
}, ada, true);
assert.strictEqual(sentAll.to, "Grace Hopper <grace.hopper@example.com>, Mary Somerville <mary@example.com>");
assert.strictEqual(sentAll.cc, "Charles Babbage <charles@example.com>");
assert.strictEqual(compose.replyParties({
  from: "Ada Lovelace <ada.lovelace@example.com>",
  to: ["Grace Hopper <grace.hopper@example.com>", "Mary Somerville <mary@example.com>"],
  cc: ["Charles Babbage <charles@example.com>"],
}, ada, false).cc, "");
assert.strictEqual(compose.remoteVisible(false, false), false);
assert.strictEqual(compose.remoteVisible(false, true), true);
assert.strictEqual(compose.remoteVisible(true, false), true);
const compiler = {
  from: "Grace Hopper <grace.hopper@example.com>",
  to: ["Ada Lovelace <ada.lovelace@example.com>"],
  subject: "A compiler is just another program",
  textBody: "Once the machine can read its own instructions, the rest follows.",
  htmlBody: "<p>Once the machine can read its own instructions, the rest follows.</p>",
  attachments: [{ id: "a-notes", filename: "notes.txt" }],
};
const forwarded = compose.composeSeed(compiler, "forward", ada);
assert.strictEqual(forwarded.to, "");
assert.strictEqual(forwarded.aiWrite, undefined);
assert.strictEqual(opensAiWrite(forwarded, { aiReply: true }), false);
assert.strictEqual(forwarded.subject, "Fwd: A compiler is just another program");
assert.strictEqual(forwarded.kind, "forward");
assert.strictEqual(forwarded.body, "");
assert.strictEqual(forwarded.quoteShown, false);
assert.ok(forwarded.quote.includes("---------- Forwarded message ----------"));
assert.ok(forwarded.quote.includes("From: Grace Hopper <grace.hopper@example.com>"));
assert.ok(forwarded.quote.includes("Once the machine can read its own instructions, the rest follows."));
assert.ok(forwarded.quote.includes("Original attachment names: notes.txt"));
assert.ok(compose.outgoingBody("Please see this.", forwarded.quote).startsWith("Please see this.\n\n"));
assert.ok(compose.outgoingBody("", forwarded.quote).includes("Forwarded message"));
assert.strictEqual(forwarded.inReplyTo, undefined);
assert.strictEqual(forwarded.threadId, undefined);
assert.ok(!Object.hasOwn(forwarded, "attachments"));
assert.strictEqual(compose.prefixedSubject("Re: Already", "Re:"), "Re: Already");
assert.strictEqual(compose.prefixedSubject("FW: Already", "Fwd:"), "FW: Already");
assert.strictEqual(compose.prefixedSubject("Re: Keep", "Fwd:"), "Fwd: Re: Keep");
assert.strictEqual(compose.prefixedSubject("", "Re:"), "Re:");
assert.strictEqual(compose.prefixedSubject("Regarding this", "Re:"), "Re: Regarding this");
const htmlReply = compose.composeSeed({
  from: "Charles Babbage <charles@example.com>",
  subject: "Notes",
  htmlBody: "<p>Ready &amp; waiting.</p><p>Second line</p>",
  messageId: "<abc@example.com>",
  threadId: "t-notes",
}, "reply", ada);
assert.ok(htmlReply.quote.includes("> Ready & waiting."));
assert.ok(htmlReply.quote.includes("> Second line"));
assert.ok(!htmlReply.quote.includes("<p>"));
assert.strictEqual(htmlReply.quoteShown, true);
assert.strictEqual(htmlReply.inReplyTo, "<abc@example.com>");
assert.strictEqual(htmlReply.threadId, "t-notes");
assert.strictEqual(compose.composeSeed({
  from: "Lovelace, Ada <ada.lovelace@example.com>",
  to: ["Grace Hopper <grace.hopper@example.com>"],
  subject: "Sent",
  textBody: "See you",
}, "reply", ada).to, "Grace Hopper <grace.hopper@example.com>");
const namedOnly = compose.composeSeed({
  from: "A <a@b.c>",
  subject: "File",
  textBody: "See attached",
  hasAttachments: true,
}, "forward", "");
assert.ok(namedOnly.quote.includes("The original message has attachments."));
assert.ok(!namedOnly.quote.includes("Attachments:"));
assert.strictEqual(compose.attachmentNote({ attachments: [{ id: "x" }] }), "Original attachment names: attachment.");
assert.strictEqual(compose.composeSeed({ subject: "Hi" }, "reply", ada).to, "");
assert.strictEqual(compose.composeSeed({ subject: "Hi" }, "forward", ada).quote.includes("Forwarded message"), true);
assert.strictEqual(compose.quoteShownDefault("reply"), true);
assert.strictEqual(compose.quoteShownDefault("all"), true);
assert.strictEqual(compose.quoteShownDefault("forward"), false);
assert.strictEqual(compose.composeLayoutMode(900, 0, 0), "wide");
assert.strictEqual(compose.composeLayoutMode(899, 800, 1400), "narrow");
assert.strictEqual(compose.composeLayoutMode(0, 640, 1280), "wide");
assert.strictEqual(compose.composeLayoutMode(0, 700, 700), "narrow");
assert.strictEqual(compose.composeLayoutMode(0, 100, 1400), "wide");
assert.deepStrictEqual(compose.composeFrame(1100, 200, 1400, true, false), {
  layout: "wide",
  quote: "shown",
  direction: "row",
  divider: true,
  collapsed: false,
});
assert.deepStrictEqual(compose.composeFrame(720, 200, 800, true, false), {
  layout: "narrow",
  quote: "shown",
  direction: "column",
  divider: false,
  collapsed: false,
});
assert.strictEqual(compose.composeFrame(720, 200, 800, true, true).collapsed, true);
assert.strictEqual(compose.composeFrame(1100, 200, 1400, true, true).collapsed, false);
assert.strictEqual(compose.composeFrame(1100, 200, 1400, false, false).divider, false);
assert.strictEqual(compose.composeFrame(1100, 200, 1400, false, false).direction, "column");
assert.strictEqual(compose.quoteWidthPref(420), 420);
assert.strictEqual(compose.quoteWidthPref("480"), 480);
assert.strictEqual(compose.quoteWidthPref(219), 420);
assert.strictEqual(compose.quoteWidthPref(721), 420);
assert.strictEqual(compose.quotePaneWidth(480, 0), 480);
assert.strictEqual(compose.quotePaneWidth(200, 1100), 220);
assert.strictEqual(compose.quotePaneWidth(800, 1100), 720);
assert.strictEqual(compose.quotePaneWidth(700, 900), 580);
assert.deepStrictEqual(compose.composeSession(["close"]), []);
assert.deepStrictEqual(compose.composeSession(["cancel"]), []);
assert.deepStrictEqual(compose.composeSession(["cancel", "close"]), []);
assert.deepStrictEqual(compose.composeSession(["save", "close"]), ["mail:upsertDraft"]);
assert.deepStrictEqual(compose.composeSession(["send"]), ["mail:send"]);
assert.strictEqual(compose.dismissCompose("close"), true);
assert.strictEqual(compose.dismissCompose("cancel"), true);
assert.strictEqual(compose.dismissCompose("send"), false);
assert.strictEqual(compose.composeOutcome("close"), "");
assert.strictEqual(compose.composeOutcome("cancel"), "");
const hostile = compose.composeSeed({
  from: "Eve <eve@example.com>",
  subject: "Hi",
  htmlBody: '<p>Hello</p><script>alert(1)</script><img src="javascript:alert(2)" alt="x"><img src="https://example.com/a.png" alt="Gear">',
}, "reply", ada);
assert.ok(hostile.quote.includes("> Hello"));
assert.ok(!hostile.quote.includes("<script>"));
assert.ok(!hostile.quote.includes("javascript:"));
assert.ok(hostile.quoteEmail.htmlBody.includes("<script>"));
const remoteImages = extractFunction(appJs, "remoteImageSrcs");
assert.deepStrictEqual(remoteImages(hostile.quoteEmail.htmlBody).map((image) => image.src), ["https://example.com/a.png"]);
const quotePaint = functionSource(appJs, "paintQuoteBody");
const bodyPaint = functionSource(appJs, "appendMessageBody");
assert.ok(quotePaint.includes("appendMessageBody"));
assert.ok(bodyPaint.includes("textContent"));
assert.ok(bodyPaint.includes("readable("));
assert.ok(!bodyPaint.includes("innerHTML"));
assert.ok(functionSource(appJs, "renderBody").includes("appendMessageBody"));
assert.ok(functionSource(appJs, "composePayload").includes("outgoingBody"));
assert.ok(functionSource(appJs, "requestComposeClose").includes("saveDraft"));
assert.ok(functionSource(appJs, "requestComposeClose").includes("draft-close-save"));
assert.ok(html.includes('id="draft-close-save"') && html.includes('id="draft-close-discard"') && html.includes('id="draft-close-keep"'));
assert.ok(html.includes('id="compose-editor"') && html.includes('aria-label="Bold"') && html.includes('aria-label="Underline"'));
assert.ok(html.includes('aria-label="Italic"') && html.includes('aria-label="Bulleted list"') && html.includes('aria-label="Numbered list"'));
assert.ok(css.includes("min(85vw, calc(100vw - 24px))"));
const htmlCompose = loadFunctions(appJs, ["plainFromComposeHtml", "splitComposeSignature"]);
const composeFormatWindow = {};
require("node:vm").runInNewContext(fs.readFileSync(path.join(root, "renderer/compose-format.js"), "utf8"), { window: composeFormatWindow });
assert.strictEqual(htmlCompose.plainFromComposeHtml("<p>Hi <strong>there</strong></p><ul><li>One</li></ul>"), "Hi there\nOne");
assert.ok(!htmlCompose.plainFromComposeHtml("<script>alert(1)</script><p>Safe</p>").includes("alert"));
assert.strictEqual(composeFormatWindow.morrowComposeFormat.isBlank("<br>"), true);
assert.strictEqual(composeFormatWindow.morrowComposeFormat.isBlank("<div><br></div>"), true);
assert.strictEqual(composeFormatWindow.morrowComposeFormat.isBlank("<p>Hi</p>"), false);
assert.deepStrictEqual(htmlCompose.splitComposeSignature("Hello\n\nAda", "Ada"), { message: "Hello", signature: "Ada" });
assert.deepStrictEqual(htmlCompose.splitComposeSignature("Hello\n\nAda\n\nps", "Ada"), { message: "Hello\n\nAda\n\nps", signature: "" });
assert.ok(!functionSource(appJs, "dismissCompose").includes("mail:send"));
assert.ok(appJs.includes("requestComposeClose()") && html.includes('id="compose-close-review"'));
assert.ok(html.includes('id="compose-quote"') && html.includes('id="compose-split-handle"') && html.includes('id="compose-quote-toggle"'));
assert.ok(html.includes('id="compose-quote-collapse"') && html.includes("Hide quoted message") === false);
assert.ok(html.includes("Show original preview") && html.includes("The quoted original is still included when you save, send, or schedule."));
assert.ok(html.includes("M1 12s4-8 11-8") && html.includes("M17.94 17.94A10.07") && html.includes('points="6 9 12 15 18 9"'));
assert.ok(css.includes('#compose[data-layout="wide"][data-quote="shown"] .compose-split'));
assert.ok(css.includes('#compose[data-layout="narrow"][data-quote="shown"] .compose-quote'));
const wideRule = css.slice(css.indexOf('#compose[data-layout="wide"][data-quote="shown"] .compose-split'));
assert.ok(wideRule.slice(0, 240).includes("flex-direction: row"));
assert.ok(css.includes("--compose-quote") && css.includes("prefers-reduced-motion: reduce"));
assert.ok(appJs.includes("fadePane") && motionSrc.includes("function fadePane"));
assert.ok(appJs.includes("morrow:configGetComposeQuoteWidth") && appJs.includes("morrow:configSetComposeQuoteWidth"));
assert.strictEqual(compose.quoteStateFromSeed({}), null);
assert.strictEqual(compose.quoteStateFromSeed(null), null);
assert.ok(appJs.includes("Hide original preview"));
assert.strictEqual(replyAll.quoteShown, true);
assert.strictEqual(compose.quoteStateFromSeed(reply).shown, true);
assert.strictEqual(compose.quoteStateFromSeed(forwarded).shown, false);
assert.ok(appJs.includes('readerButton("reply"') && appJs.includes('readerButton("reply-all"') && appJs.includes('readerButton("forward"'));
const readerActions = functionSource(appJs, "renderActions");
assert.ok(readerActions.includes('readerButton("suggest", "Suggest"'));
assert.ok(readerActions.includes("reply, replyAll, suggest, forward"));
assert.equal(functionSource(appJs, "renderSuggestions").includes("loadSuggestions"), false);
assert.equal(functionSource(appJs, "renderReader").includes("loadSuggestions"), false);
assert.equal(functionSource(appJs, "renderReader").includes("requestReplySuggestions"), false);
assert.equal(functionSource(appJs, "openMessage").includes("replySuggestions"), false);
assert.ok(functionSource(appJs, "requestReplySuggestions").includes("loadSuggestions(email)"));
assert.ok(functionSource(appJs, "loadSuggestions").includes("aiDraftWrite:replySuggestions"));
assert.ok(appJs.includes("No reply suggestions."));
assert.ok(appJs.includes("Load remote content") && appJs.includes("remote-gate"));
assert.ok(html.includes('id="compose-cc"') && html.includes('id="compose-bcc"') && html.includes('id="compose-to-entry"') && html.includes('class="compose-fields"'));
assert.ok(!html.includes('id="compose-recipient-paste-open"') && !html.includes('id="compose-recipient-move-open"') && !html.includes('id="compose-recipient-move"'));
assert.ok(css.includes(".icon-btn") && css.includes(".remote-gate") && css.includes(".compose-fields") && css.includes(".field-row"));
assert.ok(appJs.includes("inReplyTo") && appJs.includes("threadId"));
for (const channel of ["mail:reply", "mail:forward"]) {
  assert.ok(!appJs.includes(channel), `renderer invented ${channel}`);
  assert.ok(!preload.includes(channel), `preload registers ${channel}`);
}

const ai = loadFunctions(appJs, [
  "readable",
  "withSuggestion",
  "suggestionItems",
  "suggestionEmail",
  "replyThreadEmail",
  "defaultAiMode",
  "replyThreadPrompt",
  "draftBlockReason",
  "draftInstruction",
  "draftBase",
  "shownDraft",
  "htmlChunkToText",
  "applyDraftEvent",
]);
assert.strictEqual(ai.draftBlockReason("custom", "  ", "Hello"), "Add a prompt.");
assert.strictEqual(ai.draftBlockReason("rewrite", "", "  "), "Add some text, or a prompt.");
assert.strictEqual(ai.draftBlockReason("continue", "go on", ""), "");
assert.strictEqual(ai.draftBlockReason("rewrite", "", "Hello"), "");
assert.strictEqual(ai.draftBlockReason("custom", "", "", { subject: "Hi" }), "");
assert.strictEqual(ai.draftBlockReason("reply", "", "", null), "Reply from thread needs the original message.");
assert.strictEqual(ai.draftBlockReason("reply", "", "", { subject: "Hi" }), "");
assert.strictEqual(ai.draftBase("reply", "Hello"), "");
const replySource = { subject: "Notes", from: "Ada" };
assert.strictEqual(ai.replyThreadEmail({ kind: "reply", quoteEmail: replySource }), replySource);
assert.strictEqual(ai.replyThreadEmail({ kind: "forward", quoteEmail: replySource }), null);
assert.strictEqual(ai.replyThreadEmail({ kind: "reply", quote: "  " }), null);
assert.strictEqual(ai.replyThreadEmail({ kind: "all", quote: "See you", subject: "Re: Notes" }).subject, "Notes");
assert.strictEqual(ai.defaultAiMode({ kind: "reply", quoteEmail: replySource }), "reply");
assert.strictEqual(ai.defaultAiMode({ kind: "forward", quoteEmail: replySource }), "rewrite");
assert.strictEqual(ai.defaultAiMode({}), "rewrite");
assert.strictEqual(ai.replyThreadPrompt("  keep it warm  "), "keep it warm");
assert.match(ai.replyThreadPrompt(""), /comprehensive reply/);
assert.strictEqual(ai.draftInstruction("reply", "keep it warm", "Hello", "Re: Hi", { subject: "Hi", from: "Ada", textBody: "See you" }).user_prompt, "keep it warm");
assert.match(ai.draftInstruction("reply", "", "Hello", "Re: Hi", { subject: "Hi", from: "Ada", textBody: "The brass gears mesh." }).user_prompt, /comprehensive reply/);
assert.match(ai.draftInstruction("reply", "", "", "Re: Hi", { subject: "Hi", from: "Ada", textBody: "The brass gears mesh." }).email.text_body, /brass gears/);
assert.strictEqual(ai.shownDraft({ pending: true, text: "Hello", base: "", previous: "Old\n\nSig", signatureTail: "Sig" }), "Hello\n\nSig");
assert.strictEqual(ai.shownDraft({ pending: true, text: "", base: "", previous: "Old\n\nSig", signatureTail: "Sig" }), "Old\n\nSig");
assert.strictEqual(ai.draftInstruction("custom", "", "", "Re: Hi", { subject: "Hi", from: "Ada", textBody: "See you" }).user_prompt, "Write a reply.");
assert.deepStrictEqual(ai.draftInstruction("rewrite", " shorter ", "Hello", "Hi"), {
  mode: "rewrite",
  user_prompt: "shorter",
  existing_draft_content: "Hello",
  subject: "Hi",
});
assert.strictEqual(ai.draftBase("continue", "Hello"), "Hello");
assert.strictEqual(ai.draftBase("rewrite", "Hello"), "");
assert.strictEqual(ai.draftBase("custom", "Hello"), "");
assert.strictEqual(ai.shownDraft({ pending: true, text: "", base: "", previous: "Hello" }), "Hello");
assert.strictEqual(ai.shownDraft({ pending: true, text: "Hi", base: "", previous: "Hello" }), "Hi");
assert.strictEqual(ai.shownDraft({ pending: false, text: "", base: "", previous: "Hello", error: "no key" }), "Hello");
assert.strictEqual(ai.shownDraft({ pending: true, text: " more", base: "Hello", previous: "Hello" }), "Hello more");
assert.strictEqual(ai.shownDraft(null), "");
assert.strictEqual(ai.htmlChunkToText("Hi<br>there"), "Hi\nthere");
assert.strictEqual(ai.htmlChunkToText("A &amp; B &lt;tag&gt;"), "A & B <tag>");
const streamed = { reqId: "d", pending: true, error: "", text: "", base: "Keep\n" };
ai.applyDraftEvent(streamed, { reqId: "other", type: "chunk", data: "nope" });
ai.applyDraftEvent(streamed, { reqId: "d", type: "chunk", data: "Hi &amp; you<br>" });
ai.applyDraftEvent(streamed, { reqId: "d", type: "chunk", data: "Next" });
assert.strictEqual(streamed.base + streamed.text, "Keep\nHi & you\nNext");
assert.strictEqual(streamed.pending, true);
ai.applyDraftEvent(streamed, { reqId: "d", type: "done" });
assert.strictEqual(streamed.pending, false);
ai.applyDraftEvent(streamed, { reqId: "d", type: "chunk", data: "late" });
assert.strictEqual(streamed.text.endsWith("Next"), true);
const failedDraft = { reqId: "d", pending: true, error: "", text: "Hi", base: "" };
ai.applyDraftEvent(failedDraft, { reqId: "d", type: "error", message: "Add an API key in Morrow Mail → AI Setup." });
assert.strictEqual(failedDraft.pending, false);
assert.strictEqual(failedDraft.error, "Add an API key in Morrow Mail → AI Setup.");
assert.strictEqual(failedDraft.text, "Hi");
ai.applyDraftEvent(failedDraft, { reqId: "d", type: "chunk", data: "more" });
assert.strictEqual(failedDraft.text, "Hi");
assert.deepStrictEqual(ai.suggestionItems({ suggestions: [" Thanks ", "", "Ask"] }), ["Thanks", "Ask"]);
assert.deepStrictEqual(ai.suggestionItems(null), []);
assert.deepStrictEqual(ai.suggestionItems({ suggestions: "nope" }), []);
const suggestMail = ai.suggestionEmail({
  subject: "Notes",
  from: "Ada <ada@example.com>",
  snippet: "short",
  textBody: "longer",
  htmlBody: "<p>Ready &amp; waiting.</p>",
});
assert.strictEqual(suggestMail.subject, "Notes");
assert.strictEqual(suggestMail.snippet, "short");
assert.strictEqual(suggestMail.text_body, "longer"); // Prefer MIME plain text for AI/quotes.
const suggested = ai.withSuggestion(compose.composeSeed({
  from: "Charles Babbage <charles@example.com>",
  subject: "Notes",
  textBody: "See you",
}, "reply", "ada.lovelace@example.com"), "Thanks, I'll read it.");
assert.strictEqual(suggested.title, "Reply");
assert.strictEqual(suggested.to, "Charles Babbage <charles@example.com>");
assert.strictEqual(suggested.body, "Thanks, I'll read it.");
assert.ok(suggested.quote.includes("> See you"));
assert.ok(compose.outgoingBody(suggested.body, suggested.quote).startsWith("Thanks, I'll read it.\n\n"));
assert.ok(compose.outgoingBody(suggested.body, suggested.quote).includes("> See you"));
assert.strictEqual(ai.withSuggestion(suggested, "  "), suggested);
for (const channel of [
  "aiDraftWrite:start",
  "aiDraftWrite:cancel",
  "aiDraftWrite:replySuggestions",
  "aiDraftWrite:event",
]) {
  assert.ok(registered.has(channel), `preload does not register ${channel}`);
  assert.ok(used.has(channel), `renderer does not call ${channel}`);
}
assert.ok(html.includes('id="ai-mode"') && html.includes('id="ai-prompt"') && html.includes('id="ai-generate"') && html.includes('id="ai-cancel"'));
assert.ok(html.includes('id="compose-ai-open"') && html.includes('aria-label="Write with AI"') && html.includes('id="compose-ai-popover"'));
assert.ok(html.includes("Reply from thread") && html.includes('id="compose-schedule-tools"'));
assert.ok(!html.includes('id="compose-ai-tools"') && !html.includes("compose-tools-grid"));
assert.ok(appJs.includes("function openComposeAi(") && appJs.includes("function replyThreadEmail("));
assert.ok(appJs.includes("cancel.hidden = false"));
assert.ok(!appJs.includes("compose-ai-tools"));
assert.ok(css.includes(".compose-ai-popover") && css.includes("#compose-ai-open") && css.includes(".ai-write.open"));
assert.ok(html.includes('id="compose-attach"') && html.includes('id="compose-file"') && html.includes("multiple") && html.includes('id="compose-attachments"'));
assert.ok(html.includes('id="compose-suggestions"') && html.includes('id="compose-suggest-list"') && html.includes('id="compose-preview-files"'));
assert.ok(html.includes("Attach files") && html.includes("Suggested replies"));
assert.ok(appJs.includes("mail:uploadAttachment") && preload.includes("mail:uploadAttachment"));
const attachUi = loadFunctions(appJs, [
  "composeFileMeta",
  "composeAttachmentList",
  "attachmentPayload",
  "attachmentKey",
  "attachmentLimitCopy",
  "attachmentCapCopy",
  "fileSize",
  "reviewComposeFiles",
  "composeDragFiles",
  "outgoingBody",
  "previewDraft",
  "replySuggestionSource",
  "splitComposeSignature",
  "suggestedReplyBody",
]);
const localFile = { id: "blob-1", storageUrl: "local:blob-1", filename: "notes.txt", mimeType: "text/plain", size: 12 };
assert.deepStrictEqual(attachUi.composeAttachmentList([localFile, { filename: "remote.txt" }, localFile]), [localFile]);
assert.deepStrictEqual(attachUi.attachmentPayload([localFile]), [{
  storageUrl: "local:blob-1",
  filename: "notes.txt",
  mimeType: "text/plain",
  size: 12,
  id: "blob-1",
}]);
assert.strictEqual(attachUi.attachmentKey([localFile, { storageUrl: "imap:1" }]), "local:blob-1");
const cap = 25 * 1024 * 1024;
assert.strictEqual(attachUi.reviewComposeFiles([], [{ name: "empty.txt", size: 0 }], "gmail").errors[0], "empty.txt is empty.");
assert.match(attachUi.reviewComposeFiles([], [{ name: "big.bin", size: cap + 1 }], "gmail").errors[0], /big\.bin is 25\.0 MB\. Gmail rejects messages larger than 25 MB\./);
assert.match(attachUi.reviewComposeFiles(
  [{ storageUrl: "local:a", filename: "a.txt", size: cap - 10 }],
  [{ name: "b.txt", size: 20 }],
  "outlook",
).errors[0], /together\. Outlook rejects/);
assert.deepStrictEqual(attachUi.reviewComposeFiles([], [{ name: "ok.txt", size: 4 }, { name: "ok.txt", size: 4 }], "").accepted, [
  { index: 0, filename: "ok.txt", size: 4 },
  { index: 1, filename: "ok.txt", size: 4 },
]);
assert.strictEqual(attachUi.composeDragFiles(null), null);
assert.strictEqual(attachUi.composeDragFiles({ types: ["text/plain"], files: [{ name: "note.txt" }] }), null);
assert.deepStrictEqual(attachUi.composeDragFiles({ types: ["Files"], files: [] }), []);
assert.deepStrictEqual(attachUi.composeDragFiles({ types: ["text/plain", "Files"], files: [{ name: "a.txt" }, { name: "b.txt" }] }).map((file) => file.name), ["a.txt", "b.txt"]);
assert.ok(functionSource(appJs, "onComposeDrop").includes("addComposeFiles"));
assert.ok(functionSource(appJs, "wireComposeFileDrop").includes('addEventListener("drop"'));
assert.ok(css.includes("#compose-editor.drop-target"));
assert.ok(parityDoc.includes("Dropping files on the message field") && independentDoc.includes("Dropping files on the message field"));
const preview = attachUi.previewDraft({ to: "ada@example.com", subject: "Notes", body: "See file" }, "", null, [localFile]);
assert.deepStrictEqual(preview.attachments, [{ filename: "notes.txt", size: 12 }]);
assert.strictEqual(preview.kind, "send");
assert.strictEqual(attachUi.replySuggestionSource({ kind: "forward", quoteEmail: { subject: "Hi" } }), null);
assert.strictEqual(attachUi.replySuggestionSource({ kind: "reply", quoteEmail: { subject: "Hi" } }).subject, "Hi");
assert.strictEqual(attachUi.suggestedReplyBody("Hello\n\nThanks, Ada", "Thanks, Ada", "I can review it."), "I can review it.\n\nThanks, Ada");
assert.ok(parityDoc.includes("mail:uploadAttachment") && parityDoc.includes("That preference defaults to on."));
assert.ok(independentDoc.includes("AI write on reply defaults to on"));
assert.ok(html.includes(">Generate<") && html.includes(">Cancel<") && html.includes(">Rewrite<") && html.includes(">Continue<") && html.includes(">Custom<"));
assert.ok(appJs.includes("Suggesting replies…") && appJs.includes('"Add a prompt."'));
assert.ok(css.includes(".ai-write") && css.includes(".suggestions") && css.includes(".suggest-list"));
assert.ok(fs.readFileSync(path.join(root, "docs/PARITY_SHELL.md"), "utf8").includes("aiDraftWrite:replySuggestions"));

const brainUi = loadFunctions(appJs, [
  "brainSections",
  "brainUserRules",
  "brainRowText",
  "brainMessage",
  "brainProfileMeta",
  "brainLearnedRow",
  "brainPaneIds",
  "brainRefreshChannels",
  "blankCategory",
  "categoryLine",
  "readCategoryPayload",
  "upsertCategory",
  "removeCategory",
  "categoryFromCommand",
  "categoryFromFix",
  "defaultCategoryHint",
  "brainSkillLists",
  "skillIdOf",
  "skillResultMessage",
]);
assert.deepStrictEqual(brainUi.brainSections(null), []);
assert.deepStrictEqual(brainUi.brainSections({ persona: {} }), []);
assert.deepStrictEqual(brainUi.brainUserRules(null), []);
assert.deepStrictEqual(brainUi.brainUserRules([{
  rows: [
    { id: "how-you-write:user:1", value: "Short", source: "user" },
    { id: "how-you-write:0", value: "Auto", source: "auto" },
    { value: "No id", source: "user" },
  ],
}]).map((row) => row.id), ["how-you-write:user:1"]);
assert.strictEqual(brainUi.brainRowText({ label: "Tone", value: "Warm" }), "Tone — Warm");
assert.strictEqual(brainUi.brainRowText({ value: "Short" }), "Short");
assert.strictEqual(brainUi.brainRowText(null), "");
assert.strictEqual(brainUi.brainMessage(null).text, "");
assert.strictEqual(brainUi.brainMessage({ accepted: false }).text, "Needs an AI key. Open Settings → AI.");
assert.strictEqual(brainUi.brainMessage({ accepted: false }).error, true);
assert.strictEqual(brainUi.brainMessage({ fixing: true }).text, "Fixing…");
assert.deepStrictEqual(brainUi.brainProfileMeta(null), []);
assert.deepStrictEqual(brainUi.brainProfileMeta({
  persona: { profile: { meta: { ownerName: " Ada ", emailsAnalyzed: 3, factsLearned: 2, updatedAt: "2026-01-01T00:00:00.000Z" } } },
}).map((row) => row.key), ["ownerName", "emailsAnalyzed", "factsLearned", "updatedAt"]);
assert.strictEqual(brainUi.brainProfileMeta({ persona: { profile: { meta: { ownerName: "Ada", emailsAnalyzed: "3" } } } })[0].key, "ownerName");
assert.strictEqual(brainUi.brainLearnedRow({ id: "how-you-write" }, { id: "how-you-write:0", source: "auto" }), true);
assert.strictEqual(brainUi.brainLearnedRow({ id: "priorities" }, { id: "priorities:0", source: "learned" }), true);
assert.strictEqual(brainUi.brainLearnedRow({ id: "ai-setup" }, { id: "ai-setup:0", source: "auto" }), false);
assert.strictEqual(brainUi.brainLearnedRow({ id: "recent-mail" }, { id: "recent-mail:0", source: "auto" }), false);
assert.strictEqual(brainUi.brainLearnedRow({ id: "how-you-write" }, { id: "how-you-write:user:1", source: "user" }), false);
assert.deepStrictEqual(brainUi.brainPaneIds().map((row) => row[0]), ["profile", "categories", "skills", "rules", "blocked"]);
assert.strictEqual(brainUi.brainMessage({ error: "host down", accepted: false }).text, "host down");
assert.strictEqual(brainUi.brainMessage({ refreshing: true }).text, "Refreshing…");
assert.strictEqual(brainUi.brainMessage({ rebuilding: true, percent: 15, refreshing: true }).text, "Rebuilding 15%…");
assert.strictEqual(brainUi.brainMessage({ accepted: true }).text, "");
assert.deepStrictEqual(brainUi.brainRefreshChannels(), ["emailBrain:refresh", "emailBrain:rebuild"]);
assert.strictEqual(brainUi.blankCategory({ name: "  News ", description: "  d".repeat(250), collapseView: "yes" }, 3).name, "News");
assert.strictEqual(brainUi.blankCategory({ name: "n".repeat(90), description: "d".repeat(500), collapseView: true }, 0).name.length, 80);
assert.strictEqual(brainUi.blankCategory({ description: "d".repeat(500) }, 0).description.length, 400);
assert.strictEqual(brainUi.blankCategory({ description: "d".repeat(500) }, 0).collapseView, false);
assert.strictEqual(brainUi.blankCategory({ id: "cat-news", name: "News", collapseView: true }, 0).collapseView, true);
assert.strictEqual(brainUi.blankCategory(null, 0).id, "cat-1");
assert.strictEqual(brainUi.categoryLine({ id: "cat-primary", name: "Primary", description: "People", collapseView: false }), "cat-primary — Primary — People — shown");
assert.strictEqual(brainUi.categoryLine({ id: "cat-updates", name: "Updates", description: "Receipts", collapseView: true }), "cat-updates — Updates — Receipts — collapsed");
const categoryPayload = brainUi.readCategoryPayload({
  categories: [{ id: "cat-a", name: "A", description: "", collapseView: false }],
  defaultCategories: [{ id: "cat-primary", name: "Primary", description: "People", collapseView: false }],
});
assert.strictEqual(categoryPayload.categories[0].id, "cat-a");
assert.strictEqual(brainUi.defaultCategoryHint(categoryPayload.defaults), "Defaults: Primary.");
assert.strictEqual(brainUi.defaultCategoryHint([]), "");
assert.deepStrictEqual(brainUi.readCategoryPayload(null), { categories: [], defaults: [] });
assert.strictEqual(brainUi.readCategoryPayload([{ id: "cat-b", name: "B" }]).categories[0].name, "B");
const categoryAdded = brainUi.upsertCategory([], { id: "cat-news", name: "News", description: "Headlines", collapseView: true }, -1);
assert.strictEqual(categoryAdded.error, "");
assert.strictEqual(categoryAdded.categories[0].collapseView, true);
assert.strictEqual(brainUi.upsertCategory([], { name: "  " }, -1).error, "A category needs a name.");
const categoryEdited = brainUi.upsertCategory(categoryAdded.categories, { name: "Briefs", description: "Short", collapseView: false }, 0);
assert.strictEqual(categoryEdited.categories[0].id, "cat-news");
assert.strictEqual(categoryEdited.categories[0].name, "Briefs");
assert.strictEqual(categoryEdited.categories[0].collapseView, false);
assert.deepStrictEqual(brainUi.removeCategory(categoryEdited.categories, 0), []);
assert.strictEqual(brainUi.removeCategory(categoryEdited.categories, 4).length, 1);
assert.strictEqual(brainUi.categoryFromCommand({ command: { kind: "add_category", name: "Social", description: "Notes", collapseView: true } }).name, "Social");
assert.strictEqual(brainUi.categoryFromCommand({ command: { kind: "add_category", name: "  " } }), null);
assert.strictEqual(brainUi.categoryFromCommand({ command: { kind: "nope", name: "Social" } }), null);
assert.strictEqual(brainUi.categoryFromCommand(null), null);
assert.strictEqual(brainUi.categoryFromFix(null), null);
assert.strictEqual(brainUi.categoryFromFix({ category: { name: "  " } }), null);
assert.strictEqual(brainUi.categoryFromFix({ category: { id: "needs-you", name: "Needs you", description: "Reply", collapseView: true } }).collapseView, true);
for (const channel of [
  "emailBrain:getCached",
  "emailBrain:refresh",
  "emailBrain:rebuild",
  "emailBrain:addWritingRule",
  "emailBrain:setWritingRule",
  "emailBrain:deleteWritingRule",
  "emailBrain:fixItem",
  "emailBrain:forgetItem",
  "emailBrain:getCategories",
  "emailBrain:saveCategories",
  "emailBrain:addCategoryViaPrompt",
  "emailBrain:fixCategory",
  "emailBrain:getSkills",
  "emailBrain:getLibrarySkills",
  "emailBrain:runSkill",
  "emailBrain:updated",
  "emailBrain:refreshState",
  "emailBrain:rebuildState",
]) {
  assert.ok(registered.has(channel), `preload does not register ${channel}`);
  assert.ok(used.has(channel), `renderer does not call ${channel}`);
}
assert.ok(html.includes('id="brain"') && html.includes('id="brain-rule"') && html.includes('id="brain-add"') && html.includes('id="brain-refresh"') && html.includes('id="brain-rebuild"'));
assert.ok(html.includes('id="brain-tab-profile"') && html.includes('id="brain-tab-categories"') && html.includes('id="brain-tab-skills"') && html.includes('id="brain-tab-rules"') && html.includes('id="brain-tab-blocked"') && html.includes('id="brain-meta"'));
assert.ok(html.includes('class="brain-summary"') && html.includes('id="brain-persona-hint"') && html.includes("Refresh distills the living profile."));
assert.ok(css.includes(".brain-summary") && css.includes(".brain-meta[hidden]"));
{
  const profileStart = html.indexOf('id="brain-profile"');
  const profileEnd = html.indexOf('id="brain-categories"');
  const profileHtml = html.slice(profileStart, profileEnd);
  assert.ok(profileHtml.indexOf('class="brain-summary"') < profileHtml.indexOf('id="brain-meta"'));
  assert.ok(profileHtml.indexOf('id="brain-meta"') < profileHtml.indexOf('id="brain-status"'));
  assert.ok(profileHtml.indexOf('id="brain-status"') < profileHtml.indexOf('id="brain-refresh"'));
  assert.ok(profileHtml.indexOf('id="brain-refresh"') < profileHtml.indexOf('id="brain-rebuild"'));
  assert.ok(profileHtml.indexOf('id="brain-rebuild"') < profileHtml.indexOf('id="brain-sections"'));
  assert.ok(profileHtml.indexOf('id="brain-sections"') < profileHtml.indexOf('id="brain-rule-form"'));
  assert.ok(!profileHtml.slice(profileHtml.indexOf('id="brain-rule-form"')).includes("brain-refresh"));
  assert.ok(!profileHtml.slice(profileHtml.indexOf('id="brain-rule-form"')).includes("brain-rebuild"));
}
assert.ok(html.includes(">Profile<") && html.includes(">Categories<") && html.includes(">Skills<"));
assert.ok(html.includes(">Brain<") && html.includes(">Add<") && html.includes("Writing rule"));
assert.ok(html.includes('id="brain-category-list"') && html.includes('id="brain-category-name"') && html.includes('id="brain-category-description"'));
assert.ok(html.includes('id="brain-category-collapse"') && html.includes('id="brain-category-save"') && html.includes('id="brain-category-ai"'));
assert.ok(html.includes('id="brain-skills"') && html.includes('id="brain-home-skills"') && html.includes('id="brain-library-skills"') && html.includes('id="brain-skill-status"'));
assert.ok(html.includes('id="brain-skill-dialog"') && html.includes('id="brain-skill-dialog-title"') && html.includes('id="settings-tab-compose"') && html.includes('id="settings-compose"'));
assert.ok(html.includes('id="brain-skill-new"') && html.includes('id="agent-skill-new"') && html.includes('id="custom-skill-form"'));
assert.ok(html.includes('id="custom-skill-name"') && html.includes('id="custom-skill-instruction"') && html.includes('id="custom-skill-save"'));
assert.ok(appJs.includes("emailBrain:saveCustomSkill") && appJs.includes("emailBrain:deleteCustomSkill"));
assert.ok(functionSource(appJs, "paintBrainSkillDialog").includes("setCustomSkillEditor"));
assert.ok(html.includes("Compose defaults live in") && html.includes('id="brain-open-compose-settings"'));
const brainProfileHtml = html.slice(html.indexOf('id="brain-profile"'), html.indexOf('id="brain-categories"'));
assert.ok(!brainProfileHtml.includes('id="brain-compose-form"') && !brainProfileHtml.includes("<summary>Compose defaults and aliases</summary>"), "compose form leaves Brain profile");
assert.ok(brainProfileHtml.includes('id="brain-open-compose-settings"'));
const composePanelHtml = html.slice(html.indexOf('id="settings-compose"'), html.indexOf('id="settings-ooo"'));
assert.ok(composePanelHtml.includes('id="brain-compose-form"') && composePanelHtml.includes('id="brain-compose-bcc"') && composePanelHtml.includes('id="brain-compose-from"') && composePanelHtml.includes('id="brain-compose-aliases"'));
assert.ok(composePanelHtml.includes('id="brain-compose-basic"') && composePanelHtml.includes("Most people only need a display name."));
assert.ok(composePanelHtml.includes('id="brain-compose-signatures"') && composePanelHtml.includes('id="brain-compose-how"') && composePanelHtml.includes(">How this works<"));
assert.ok(composePanelHtml.indexOf('id="brain-compose-from"') < composePanelHtml.indexOf('id="brain-compose-advanced"'));
assert.ok(composePanelHtml.indexOf('id="brain-compose-advanced"') < composePanelHtml.indexOf('id="brain-compose-aliases"'));
assert.doesNotMatch(composePanelHtml, /id="brain-compose-advanced"[^>]*\sopen\b/);
assert.ok(html.indexOf('id="settings-tab-mailbox"') < html.indexOf('id="settings-tab-compose"') && html.indexOf('id="settings-tab-compose"') < html.indexOf('id="settings-tab-ai"'));
assert.ok(!functionSource(appJs, "paintBrainSkillList").includes("appendSkillSchedule"), "Brain skill cards do not inline the schedule editor");
assert.ok(functionSource(appJs, "paintBrainSkillDialog").includes("appendSkillSchedule"));
assert.ok(functionSource(appJs, "paintBrainSkillList").includes('textContent = "Manage"') && functionSource(appJs, "paintBrainSkillList").includes("brain-skill-chip"));
assert.ok(appJs.includes('revealSettingsFold("compose")') && appJs.includes("Loading compose defaults"));
assert.deepStrictEqual(brainUi.brainSkillLists().map((row) => row[1]), [
  "emailBrain:getSkills",
  "emailBrain:getLibrarySkills",
]);
assert.deepStrictEqual(brainUi.brainSkillLists().map((row) => row[2]), [
  "No home skills.",
  "No library skills.",
]);
assert.strictEqual(brainUi.skillIdOf({ id: " morning-brief " }), "morning-brief");
assert.strictEqual(brainUi.skillIdOf("Match my tone"), "");
assert.strictEqual(brainUi.skillIdOf(null), "");
assert.deepStrictEqual(brainUi.skillResultMessage({ accepted: true, text: " Hi " }), { text: "Hi", error: false });
assert.deepStrictEqual(
  brainUi.skillResultMessage({ accepted: false, error: "Add an API key in Morrow Mail → AI Setup." }),
  { text: "Add an API key in Morrow Mail → AI Setup.", error: true },
);
assert.strictEqual(brainUi.skillResultMessage(null).error, true);
assert.strictEqual(brainUi.skillResultMessage({ accepted: true, text: "  " }).text, "Done.");
assert.strictEqual(brainUi.skillResultMessage({ accepted: true, summary: " Two notes " }).text, "Two notes");
const agentUi = loadFunctions(appJs, [
  "skillBlocks",
  "agentSections",
  "agentItemLine",
  "agentStatusCopy",
  "sectionEmptyCopy",
  "historyLine",
  "historyTriggerLabel",
  "historyOutcomeLabel",
  "historyRunMeta",
  "proposalLine",
  "runModeLabel",
  "skillStatusChip",
  "scheduleFormValue",
]);
assert.deepStrictEqual(agentUi.skillBlocks(null), []);
assert.deepStrictEqual(agentUi.skillBlocks({ accepted: false, summary: "nope" }), []);
assert.strictEqual(agentUi.skillBlocks({ accepted: true, summary: "Hi", note: "Mail only", sections: [{ title: "Today", items: ["Ada"] }] })[2].title, "Today");
assert.deepStrictEqual(agentUi.agentSections(null), []);
assert.strictEqual(agentUi.agentItemLine({ from: "Ada", subject: "Hi", summary: "Reply" }), "Ada — Hi — Reply");
assert.strictEqual(agentUi.agentStatusCopy({ reason: "needs_key", error: "Add an API key in Morrow Mail → AI Setup." }).error, true);
assert.match(agentUi.agentStatusCopy({ reason: "needs_mailbox" }).text, /Connect a mailbox/);
assert.strictEqual(agentUi.agentStatusCopy({ reason: "empty" }).error, false);
assert.strictEqual(agentUi.agentStatusCopy({ reason: "idle" }).text, "");
assert.strictEqual(agentUi.agentStatusCopy({ reason: "idle", stale: true }).text, "Updating suggested todos…");
assert.strictEqual(agentUi.sectionEmptyCopy("ready"), "Nothing in this section.");
assert.strictEqual(agentUi.sectionEmptyCopy("needs_key"), "");
assert.strictEqual(agentUi.sectionEmptyCopy("idle"), "Nothing suggested yet.");
assert.strictEqual(agentUi.historyLine({ name: "Morning Brief", summary: "Two notes" }), "Morning Brief — Two notes");
assert.strictEqual(agentUi.historyTriggerLabel({}), "Unknown source");
assert.strictEqual(agentUi.historyTriggerLabel({ source: "schedule" }), "Scheduled");
assert.strictEqual(agentUi.historyTriggerLabel({ runMode: "on_demand" }), "Manual");
assert.strictEqual(agentUi.historyOutcomeLabel({ accepted: false, reason: "consent_required" }), "Not started");
assert.strictEqual(agentUi.historyOutcomeLabel({ accepted: false }), "Failed");
assert.deepStrictEqual(agentUi.historyRunMeta({ triggerSource: "scheduled", status: "completed", at: "2026-12-19T14:25:00.000Z", collapsedCount: 3 }), {
  at: "2026-12-19T14:25:00.000Z", trigger: "Scheduled", outcome: "Completed", repeated: "Repeated ×3",
});
assert.strictEqual(agentUi.proposalLine({ subject: "Hello", labelName: "FYI" }), "Hello → FYI");
assert.match(agentUi.runModeLabel({ schedule: "disabled", runMode: "on_demand" }), /Auto-run is off/);
assert.match(agentUi.runModeLabel({ schedule: "interval", everyMinutes: 30 }), /Every 30 min/);
assert.match(agentUi.runModeLabel({ schedule: "paused", paused: true, kind: "cron", cron: "0 8 * * 1" }), /Paused/);
assert.match(agentUi.runModeLabel({ schedule: "cron", cron: "0 8 * * 1-5" }), /0 8 \* \* 1-5/);
assert.deepStrictEqual(agentUi.skillStatusChip({ schedule: "disabled", runMode: "on_demand" }, "run"), { label: "On demand", tone: "demand" });
assert.deepStrictEqual(agentUi.skillStatusChip({ schedule: "paused", paused: true, kind: "interval", everyMinutes: 30 }, "run"), { label: "Paused", tone: "paused" });
assert.deepStrictEqual(agentUi.skillStatusChip({ schedule: "interval", kind: "interval", everyMinutes: 30 }, "run"), { label: "Every 30 min", tone: "scheduled" });
assert.deepStrictEqual(agentUi.skillStatusChip({ schedule: "cron", kind: "cron", cron: "0 8 * * 1-5" }, "run"), { label: "Cron", tone: "scheduled" });
assert.deepStrictEqual(agentUi.skillStatusChip({ schedule: "disabled" }, "install"), { label: "Not installed", tone: "library" });
assert.strictEqual(agentUi.scheduleFormValue({ kind: "off" }).action, "delete");
assert.strictEqual(agentUi.scheduleFormValue({ kind: "interval", everyMinutes: 15 }).everyMinutes, 15);
assert.strictEqual(agentUi.scheduleFormValue({ kind: "interval", everyMinutes: 0 }).error.includes("10080"), true);
assert.strictEqual(agentUi.scheduleFormValue({ kind: "cron", cron: "  0   8 * * 1-5  " }).cron, "0 8 * * 1-5");
assert.ok(agentUi.scheduleFormValue({ kind: "cron", cron: "   " }).error);
const draftUi = loadFunctions(appJs, ["customSkillDraft"]);
assert.strictEqual(draftUi.customSkillDraft({ name: "  ", instruction: "Hi" }).error, "A skill needs a name.");
assert.strictEqual(draftUi.customSkillDraft({ name: "Desk", instruction: "  " }).error, "A skill needs an instruction.");
assert.strictEqual(draftUi.customSkillDraft({ name: "n".repeat(81), instruction: "Hi" }).error.includes("80"), true);
assert.strictEqual(draftUi.customSkillDraft({ name: "Desk", description: "d".repeat(241), instruction: "Hi" }).error.includes("240"), true);
assert.strictEqual(draftUi.customSkillDraft({ name: "Desk", instruction: "i".repeat(4001) }).error.includes("4000"), true);
const draftedSkill = draftUi.customSkillDraft({
  skillId: " user:abc ",
  name: " Desk ",
  description: " Overnight ",
  instruction: " Summarize.\n",
  calendar: true,
  person: false,
  moves: true,
});
assert.strictEqual(draftedSkill.name, "Desk");
assert.strictEqual(draftedSkill.description, "Overnight");
assert.strictEqual(draftedSkill.instruction, "Summarize.");
assert.strictEqual(draftedSkill.calendar, true);
assert.strictEqual(draftedSkill.person, false);
assert.strictEqual(draftedSkill.moves, true);
assert.strictEqual(draftedSkill.skillId, "user:abc");
assert.ok(!draftUi.customSkillDraft({ name: "Desk", instruction: "Hi" }).skillId);
assert.ok(appJs.includes("emailBrain:setSkillSchedule") && appJs.includes("emailBrain:deleteSkillSchedule"));
assert.ok(appJs.includes("emailBrain:scheduleFired") && appJs.includes('textContent = paused ? "Resume" : "Pause"'));
assert.ok(appJs.includes('textContent = "Save schedule"'));
const requestUi = loadFunctions(appJs, [
  "skillIdOf",
  "isLive",
  "agentContact",
  "agentContextCopy",
  "agentMessageContext",
  "agentReadIntent",
  "agentPileRole",
  "agentMoveTargets",
  "agentSelectionLabels",
  "explicitAgentTodo",
  "freshReplyTodoSeed",
  "readUndoRows",
  "agentTodoActionNames",
  "agentFollowUps",
  "agentWhen",
  "skillName",
  "skillDetail",
  "skillRequest",
  "historyRunView",
  "sectionItemsAreMail",
]);
assert.strictEqual(requestUi.agentContact("Ada <ada@example.com>"), "ada@example.com");
assert.strictEqual(requestUi.agentContact("not an email"), "");
assert.deepStrictEqual(requestUi.skillRequest({ id: "brief-this-person" }, {
  account: { id: "acct", platform: "imap" },
  email: { id: "m1", subject: "Hi", from: "Ada", snippet: "Yo" },
  contact: "Ada <ada@example.com>",
}), {
  skillId: "brief-this-person",
  accountId: "acct",
  email: { id: "m1", subject: "Hi", from: "Ada", snippet: "Yo" },
  contactEmail: "ada@example.com",
});
assert.ok(!requestUi.skillRequest({ id: "morning-brief" }, { contact: "ada@example.com" }).contactEmail);
assert.strictEqual(requestUi.skillRequest({ id: "user:1", person: true }, { contact: "ada@example.com" }).contactEmail, "ada@example.com");
assert.ok(!requestUi.skillRequest({ id: "user:1" }, { contact: "ada@example.com" }).contactEmail);
assert.match(requestUi.agentContextCopy(null), /No message is open/);
assert.match(requestUi.agentContextCopy({ id: "m1", from: "Ada", subject: "Hi" }), /Ada — Hi/);
assert.strictEqual(requestUi.agentMessageContext(null), null);
assert.strictEqual(requestUi.agentMessageContext({ summary: "No mail" }), null);
assert.deepStrictEqual(requestUi.agentMessageContext({ messageId: " m1 ", accountId: "acct" }), {
  messageId: "m1",
  accountId: "acct",
});
assert.strictEqual(requestUi.agentReadIntent({ summary: "No mail" }), "skip");
assert.strictEqual(requestUi.agentReadIntent({ messageId: "m1", unread: false }), "already");
assert.strictEqual(requestUi.agentReadIntent({ messageId: "m1", unread: true }), "mark");
assert.deepStrictEqual(requestUi.agentTodoActionNames({ summary: "Note" }), []);
assert.deepStrictEqual(requestUi.agentTodoActionNames({ messageId: "m1" }), [
  "Open", "Reply", "Reply All", "Mark as read", "Mark todo done", "Dismiss",
]);
assert.deepStrictEqual(requestUi.agentTodoActionNames({ messageId: "m1" }, { id: "needs-you", name: "Needs You" }), [
  "Open", "Reply", "Reply All", "Mark as read", "Mark read & done", "Mark todo done", "Dismiss", "Move to FYI", "Move to Other",
]);
assert.strictEqual(requestUi.agentPileRole({ id: "fyi", name: "News" }), "fyi");
assert.strictEqual(requestUi.agentPileRole({ id: "custom", name: "Other" }), "other");
assert.strictEqual(requestUi.agentPileRole({ id: "worth-a-look", name: "Worth a look" }), "");
assert.deepStrictEqual(requestUi.agentSelectionLabels(2, 4), { read: "Mark selected as read", done: "Complete selected" });
assert.deepStrictEqual(requestUi.agentSelectionLabels(4, 4), { read: "Mark all as read", done: "Complete all" });
assert.strictEqual(requestUi.explicitAgentTodo({ messageId: " m1 ", accountId: " ada " }).messageId, "m1");
assert.strictEqual(requestUi.explicitAgentTodo(null), null);
assert.deepStrictEqual(requestUi.freshReplyTodoSeed({ kind: "reply", sourceMessageId: "m1", accountId: "ada" }), { messageId: "m1", accountId: "ada" });
assert.strictEqual(requestUi.freshReplyTodoSeed({ kind: "forward", sourceMessageId: "m1" }), null);
assert.strictEqual(requestUi.freshReplyTodoSeed({ kind: "reply", sourceMessageId: "m1", draftId: "d1" }), null);
assert.deepStrictEqual(requestUi.readUndoRows(
  [{ messageId: "m1", accountId: "ada" }],
  { outcomes: [{ id: "m1", status: "completed", generation: 4, readUndoable: true }, { id: "m2", status: "completed", generation: 5, readUndoable: true }], pending: [] },
), [{ emailId: "m1", accountId: "ada", generation: 4 }]);
assert.deepStrictEqual(requestUi.readUndoRows(
  [{ messageId: "m1", accountId: "ada" }],
  { outcomes: [{ id: "m1", status: "completed", generation: 4, readUndoable: false }], pending: [] },
), []);
assert.strictEqual(requestUi.agentFollowUps({ messageId: "m1", followUps: [] }).length, 1);
assert.strictEqual(requestUi.agentFollowUps({
  messageId: "m1",
  followUps: [{ kind: "open", messageId: "m1", label: "Open" }],
}).length, 1);
assert.strictEqual(requestUi.agentFollowUps({ followUps: [{ kind: "open", messageId: "m1" }] }).length, 1);
assert.strictEqual(requestUi.agentWhen(""), "");
assert.ok(requestUi.agentWhen("2026-10-17T08:00:00.000Z"));
assert.strictEqual(requestUi.skillName({ name: "Morning Brief" }), "Morning Brief");
assert.strictEqual(requestUi.skillDetail({ description: "Today" }), "Today");
assert.strictEqual(requestUi.sectionItemsAreMail({ items: [{ messageId: "m1" }] }), true);
assert.strictEqual(requestUi.sectionItemsAreMail({ items: ["Ada"] }), false);
const viewed = requestUi.historyRunView({
  name: "Morning Brief",
  summary: "Two notes",
  accepted: true,
  sections: [{ title: "Today", items: ["Ada"] }],
  drafts: [{ body: "Hi" }],
});
assert.strictEqual(viewed.summary, "Two notes");
assert.strictEqual(viewed.sections[0].items[0], "Ada");
assert.strictEqual(requestUi.historyRunView(null), null);
assert.strictEqual(requestUi.historyRunView({ accepted: false, summary: "nope" }).accepted, false);
assert.ok(html.includes("Categories") && html.includes("Collapse view") && html.includes("Save categories") && html.includes("Use defaults"));
assert.ok(appJs.includes("No writing rules yet.") && appJs.includes("Needs an AI key."));
assert.ok(appJs.includes("emailBrain:fixItem") && appJs.includes("emailBrain:forgetItem") && appJs.includes("emailBrain:fixCategory"));
assert.ok(appJs.includes(">Fix<") || appJs.includes('textContent = "Fix"'));
assert.ok(appJs.includes('textContent = "Forget"') && appJs.includes('textContent = "Install"') && appJs.includes('textContent = "Run"'));
assert.ok(appJs.includes("No categories.") && appJs.includes("A category needs a name.") && appJs.includes("Describe a category."));
assert.ok(css.includes(".brain-row") && css.includes("#brain-status") && css.includes("#brain-category-status") && css.includes("#brain-categories"));
assert.ok(css.includes("#brain-skill-status") && css.includes("#brain-skills") && css.includes(".brain-skill"));
const parity = fs.readFileSync(path.join(root, "docs/PARITY_SHELL.md"), "utf8");
const studioUi = loadFunctions(appJs, ["skillRows", "skillLine", "studioLists", "envelopeError"]);
assert.deepStrictEqual(studioUi.studioLists().map((row) => row[1]), [
  "nativeAgent:home:skills",
  "nativeAgent:home:librarySkills",
]);
assert.deepStrictEqual(studioUi.skillRows(null), []);
assert.deepStrictEqual(studioUi.skillRows(undefined), []);
assert.deepStrictEqual(studioUi.skillRows({ nope: true }), []);
assert.deepStrictEqual(studioUi.skillRows({ skills: null }), []);
assert.deepStrictEqual(studioUi.skillRows([]), []);
assert.deepStrictEqual(studioUi.skillRows(["", "  ", null, "Catch Me Up"]).map(studioUi.skillLine), ["Catch Me Up"]);
assert.deepStrictEqual(studioUi.skillRows({
  items: [{ name: "Morning Brief", description: "Today" }, [], { id: "s1", summary: "Later" }],
}).map(studioUi.skillLine), ["Morning Brief — Today", "s1 — Later"]);
assert.strictEqual(studioUi.skillLine({ title: "Plan" }), "Plan");
assert.strictEqual(studioUi.skillLine("  Catch Me Up  "), "Catch Me Up");
assert.strictEqual(studioUi.skillLine(null), "");
assert.strictEqual(studioUi.envelopeError({ success: true, data: null }), null);
assert.strictEqual(studioUi.envelopeError(null), "No response from the mail host.");
assert.strictEqual(
  studioUi.envelopeError({ success: false, error: { message: "Add an API key in Morrow Mail → AI Setup." } }),
  "Add an API key in Morrow Mail → AI Setup.",
);
for (const channel of studioUi.studioLists().map((row) => row[1])) {
  assert.ok(registered.has(channel), `preload does not register ${channel}`);
  assert.ok(used.has(channel), `renderer does not call ${channel}`);
}
assert.ok(!html.includes('id="tidy"') && !html.includes("One-click tidy") && !html.includes('id="pref-tidy"'));
assert.ok(!registered.has("mail:tidyInbox") && !used.has("mail:tidyInbox"));
assert.ok(!registered.has("morrow:configGetShowOneClickTidy") && !registered.has("morrow:configSetShowOneClickTidy"));
assert.ok(!registered.has("morrow:configGetShowOneClickTidyEffective") && !used.has("morrow:configGetShowOneClickTidyEffective"));
assert.ok(!appJs.includes("function showTidy") && !appJs.includes("function tidyInbox") && !appJs.includes("mail:tidyInbox"));
assert.ok(html.includes('id="agent-panel"') && !html.includes('id="agent-open"') && html.includes('id="studio-home"') && html.includes('id="studio-library"'));
assert.ok(html.includes('id="agent-peek"') && !html.includes('id="agent-open"') && !html.includes('id="agent-mail"'));
assert.ok(!functionSource(appJs, "peekMessage").includes("showMail"));
assert.ok(functionSource(appJs, "openPeekInMail").includes("openAccountMessageFromSurface"));
assert.ok(functionSource(appJs, "openAccountMessageFromSurface").includes("showMail"));
assert.ok(!appJs.includes("Done and Dismiss only update this local Agent list. They do not archive, delete, or reply."));
assert.ok(!appJs.includes("Mark todo done and Dismiss only update this local Agent list. They do not archive, delete, mark read, or reply."));
assert.ok(!appJs.includes('note.id = "agent-todo-note"'));
assert.ok(html.includes('./agent-workspace.css') && html.includes('./agent-workspace.js'));
assert.ok(html.includes('id="agent-status-strip"') && html.includes('id="agent-instructions-drawer"'));
assert.ok(html.includes('id="agent-scope-pill"') && html.includes('id="agent-review-activity"') && html.includes('id="agent-bot-drafts"') && html.includes('id="agent-skill-progress"'));
assert.ok(appJs.includes('isPersonScopedRequest(') && appJs.includes('paintAgentBotDrafts('));
assert.ok(appJs.includes('agentActionButton("reply", "Reply"') && appJs.includes('agentActionButton("done", "Done"'));
assert.ok(appJs.includes('label: "Reply All"') && appJs.includes('label: "Mark as read"') && appJs.includes('label: "Dismiss"') && appJs.includes('label: "Open in Mail"'));
assert.ok(appJs.includes('$("agent-manage-skills").addEventListener("click", () => { showAgentTab("tools"); })'));
assert.ok(functionSource(appJs, "replyToAgentItem").includes("presentCompose"));
assert.ok(functionSource(appJs, "presentCompose").includes("openComposeWindow"));
assert.ok(preload.includes('"compose:open"') && preload.includes("compose:requestClose"));
assert.ok(html.includes("compose-role.js") && css.includes('html[data-window="compose"]') && css.includes("button.agent-action"));
assert.ok(!appJs.includes("host:openComposeWindow") && !html.includes("surface.js"));
assert.ok(html.includes('id="agent-composer"') && html.includes('id="agent-send"') && html.includes('id="agent-input"'));
assert.ok(html.includes('id="agent-memory"') && html.includes('id="agent-tab-brain"') && html.includes('id="agent-home"') && html.includes('id="side-mail"'));
assert.ok(!html.includes('id="side-agent"') && !html.includes('id="side-brain"') && !html.includes("side-switch"));
assert.ok(!html.includes('id="chrome-panel"') && !html.includes('id="agent-mail"') && !html.includes("Triage inbox"));
assert.ok(html.includes("Ask Morrow Mail") && html.includes("Manage Skills") && html.includes("Refresh todos"));
assert.ok(html.indexOf('id="rail-mail"') < html.indexOf('id="rail-agent"'));
assert.ok(html.indexOf('id="rail-agent"') < html.indexOf('id="rail-calendar"'));
assert.ok(html.indexOf('id="shell"') < html.indexOf('id="agent-panel"'));
assert.ok(html.indexOf('id="agent-panel"') < html.indexOf('id="brain"'));
assert.ok(appJs.includes('["shell", "calendar-panel", "agent-panel", "provider-panel", "log-panel", "features-panel", "templates-panel"]') && appJs.includes("nativeAgent:home:todosCached"));
assert.ok(!appJs.includes('["shell", "calendar-panel", "agent-panel", "brain", "provider-panel", "log-panel", "shortcuts-panel"]'));
assert.ok(appJs.includes("nativeAgent:home:refreshTaxonomy") && appJs.includes("nativeAgent:home:todoUpdate"));
assert.ok(appJs.includes('source: "manual"') && appJs.includes('source: "open"'));
assert.ok(appJs.includes("nativeAgent:chat") && appJs.includes("nativeAgent:memorySet") && appJs.includes("nativeAgent:chatHistory"));
assert.ok(html.includes('id="rail-agent"') && html.includes('id="agent-sections"') && html.includes('id="agent-triage"'));
assert.ok(html.includes(">Agent<") && html.includes("Home skills") && html.includes("Library skills") && html.includes("Skills run on demand"));
assert.ok(!html.includes("no agent loop"));
assert.ok(!html.includes("Sample mail runs"));
assert.ok(appJs.includes("No home skills.") && appJs.includes("No library skills."));
assert.ok(css.includes("#studio-status") && css.includes(".studio-row"));
assert.ok(parity.includes("emailBrain:getCached") && parity.includes("emailBrain:addWritingRule"));
assert.ok(parity.includes("emailBrain:getCategories") && parity.includes("emailBrain:saveCategories") && parity.includes("emailBrain:addCategoryViaPrompt"));
assert.ok(parity.includes("nativeAgent:home:skills") && parity.includes("nativeAgent:home:librarySkills"));
assert.ok(parity.includes("emailBrain:getSkills") && parity.includes("emailBrain:getLibrarySkills"));
assert.ok(parity.includes("emailBrain:runSkill"));
assert.ok(parity.includes("calendar") && parity.includes("nativeAgent:triage") && parity.includes("Needs You"));
assert.ok(!parity.includes("full agent skill runner"));
const brainDoc = fs.readFileSync(path.join(root, "docs/BRAIN_AGENT.md"), "utf8");
assert.ok(brainDoc.includes("Morning Brief") && brainDoc.includes("Meeting Prep") && brainDoc.includes("Organize Inbox"));
assert.ok(brainDoc.includes("custom-skills.json") && brainDoc.includes("emailBrain:saveCustomSkill") && brainDoc.includes("emailBrain:deleteCustomSkill"));
assert.ok(parity.includes("emailBrain:saveCustomSkill") && parity.includes("custom-skills.json"));
assert.ok(independentDoc.includes("emailBrain:saveCustomSkill") && independentDoc.includes("custom-skills.json"));
assert.ok(brainDoc.includes("on_demand") && /never send|Nothing is sent/i.test(brainDoc));
assert.ok(brainDoc.includes("Brief This Person") && brainDoc.includes("Plan My Week") && brainDoc.includes("Newsletter Digest"));
assert.ok(brainDoc.includes("Catch Me Up"));
assert.ok(brainDoc.includes("emailBrain:fixItem") && brainDoc.includes("emailBrain:forgetItem") && brainDoc.includes("emailBrain:fixCategory"));
assert.ok(parity.includes("emailBrain:fixItem") && parity.includes("emailBrain:forgetItem") && parity.includes("emailBrain:fixCategory"));
assert.ok(parity.includes("ownerName") && parity.includes("emailsAnalyzed") && parity.includes("factsLearned"));
assert.ok(parity.includes("morrow:configSetAiWriteAutoOpenOnReply") && parity.includes("morrow:configSetShowFolderChips"));
assert.ok(parity.includes("morrow:configSetSidebarGmailFoldersExpanded"));
assert.ok(parity.includes("morrow:configSetSidebarOutlookFoldersExpanded"));
assert.ok(parity.includes("above the message list") && parity.includes("open the compose AI write controls"));
assert.ok(parity.includes("Brain → Organize Inbox") && independentDoc.includes("Brain → Organize Inbox"));
assert.ok(!parity.includes("mail:tidyInbox") && !parity.includes("morrow:configSetShowOneClickTidy"));
assert.ok(!parity.includes("morrow:configGetShowOneClickTidyEffective") && !independentDoc.includes("one-click tidy"));
assert.ok(!parity.includes("does not add a button"));
assert.ok(css.includes(".chips") && css.includes("button.account") && css.includes(".ai-write.open"));
assert.ok(parity.includes("morrow:configGetDogfoodPrefs") && parity.includes("morrow:configGetShowJevClassification"));
assert.ok(parity.includes("morrow:configGetCalendarSidebarOrder"));
assert.ok(!parity.includes("Other host preferences, calendar"));
assert.ok(!parity.includes("full skills library"));
assert.ok(!parity.includes("AI Studio, calendar"));
assert.ok(parity.includes("skills library"));
assert.ok(parity.includes("Settings → Compose") && parity.includes("Manage opens a dialog"));
assert.ok(independentDoc.includes("Settings → Compose") && independentDoc.includes("Manage opens a dialog"));
assert.ok(brainDoc.includes("Settings → **Compose**") || brainDoc.includes("Settings → Compose"));
assert.ok(parity.includes("config:setTheme") && parity.includes("morrow:configSetSnoozeEffective"));
assert.ok(!parity.includes("the list is read-only"));
assert.ok(!parity.includes("full Brain category/skills UI"));
assert.ok(parity.includes("mail:upsertSignature") && parity.includes("defaultSignaturePerAccount"));
assert.ok(parity.includes("Opening the dialog checks HTML") && parity.includes("text color and highlight when compose inserts it"));
assert.ok(independentDoc.includes("Opening Signatures checks HTML"));
assert.ok(parity.includes("mail:cancelScheduled"));
assert.ok(parity.includes("while the app is open"));
assert.ok(!parity.includes("Skills stay on demand"));
assert.ok(parity.includes("Closed-app or OS-daemon skill schedules."));
assert.ok(parity.includes("mail.sqlite"));
assert.ok(!parity.includes("imap_signatures_unsupported"));
assert.ok(!parity.includes("imap_schedule_send_unsupported"));
assert.ok(!parity.includes("host/mailbox.js"));
assert.ok(independentDoc.includes("while the app is open"));
assert.ok(independentDoc.includes("mail.sqlite"));
assert.ok(independentDoc.includes("mail:cancelScheduled"));
assert.ok(!independentDoc.includes("host/mailbox.js"));
assert.ok(brainDoc.includes("no sample mailbox"));
assert.ok(!parity.includes("signatures editor"));

const providerUi = loadFunctions(appJs, [
  "oauthButtonState",
  "googleOauthClientCopy",
  "calendarGrantState",
  "providerFolderState",
  "providerCopy",
  "showOrganizeGrant",
  "grantApiOutcome",
  "calendarMode",
  "calendarCopy",
  "calendarConnection",
  "calendarView",
  "monthRange",
  "monthCells",
  "dayKey",
  "eventDay",
  "eventCoversDay",
  "eventCoversMonth",
  "eventsOnDay",
  "clockLabel",
  "formatEventWhen",
  "eventChip",
  "agendaEvents",
  "compareCalendarStarts",
  "toDateTimeLocal",
  "localDateStamp",
  "agendaLine",
  "sameDay",
  "calendarDraft",
  "providerColumns",
  "providerFilterReveal",
  "vacationProvider",
  "vacationLink",
  "vacationDraft",
  "vacationView",
  "vacationConfirm",
]);
assert.deepStrictEqual(providerUi.oauthButtonState(null, "google"), { disabled: false, reason: "" });
assert.deepStrictEqual(providerUi.oauthButtonState({ google: true }, "google"), { disabled: false, reason: "" });
assert.deepStrictEqual(providerUi.oauthButtonState({ google: false }, "google"), {
  disabled: true,
  reason: "Google sign-in is unavailable in this installation. Review Google OAuth status in Settings → Accounts.",
});
assert.equal(providerUi.googleOauthClientCopy(null), "Google OAuth is not ready. Review this installation's Google sign-in configuration. Personal client import is optional.");
assert.equal(providerUi.googleOauthClientCopy({ ready: true, source: "imported", imported: true }), "Google OAuth is ready. This installation is using your imported Desktop client.");
assert.equal(providerUi.googleOauthClientCopy({ ready: true, source: "bundled", imported: false }), "Google OAuth is ready. This installation is using the bundled Desktop client.");
assert.equal(providerUi.googleOauthClientCopy({ ready: true, source: "env", imported: true }), "Google OAuth is ready. This installation is using a developer environment variable. An imported client is also saved on this computer.");
assert.equal(providerUi.googleOauthClientCopy({ ready: false, source: "invalid", imported: true }), "The imported Google OAuth file could not be read. Import a Desktop client JSON again, or clear the imported client.");
assert.equal(JSON.stringify([
  providerUi.googleOauthClientCopy({ ready: true, source: "imported", imported: true, client_secret: "hidden-secret" }),
]).includes("hidden-secret"), false);
assert.deepStrictEqual(providerUi.oauthButtonState({ google: false }, "microsoft"), { disabled: false, reason: "" });
assert.deepStrictEqual(providerUi.calendarGrantState(null, { platform: "gmail" }), {
  disabled: true,
  reason: "Connect a Google or Microsoft mailbox first.",
});
assert.deepStrictEqual(providerUi.calendarGrantState({ google: false }, {
  platform: "imap",
  imapSmtpProfile: "gmail",
}), {
  disabled: true,
  reason: "Google sign-in is unavailable in this installation. Review Google OAuth status in Settings → Accounts.",
});
assert.deepStrictEqual(providerUi.calendarGrantState({ google: false }, {
  platform: "imap",
  profile: "outlook",
}), { disabled: false, reason: "" });
assert.deepStrictEqual(providerUi.calendarGrantState({}, {
  platform: "imap",
  profile: "icloud",
}), {
  disabled: true,
  reason: "Calendar needs a Google or Microsoft account.",
});
assert.deepStrictEqual(providerUi.providerFolderState(null), {
  mode: "degraded",
  reason: "scope_missing",
  folders: [],
});
assert.deepStrictEqual(providerUi.providerFolderState({ api: false, reason: "oauth_not_ready" }), {
  mode: "degraded",
  reason: "oauth_not_ready",
  folders: [],
});
assert.deepStrictEqual(providerUi.providerFolderState({
  api: true,
  folders: [{ id: "Label_9", name: "Travel" }, { id: "blank" }, null],
}), {
  mode: "live",
  reason: "",
  folders: [{ id: "Label_9", name: "Travel" }],
});
const organizeUi = loadFunctions(appJs, [
  "providerFolderState",
  "providerCopy",
  "folderDelimiter",
  "nestRows",
  "isAllMailFolder",
  "imapParent",
  "folderTree",
  "providerParent",
  "providerLabelText",
  "providerLabelTree",
  "messageDragPayload",
  "isVirtualMailbox",
  "storableFolders",
  "organizeDrop",
  "organizeMenu",
]);
assert.deepStrictEqual(organizeUi.folderTree([
  { id: "INBOX", name: "Inbox" },
  { id: "INBOX/Work", name: "Work" },
  { id: "INBOX/Work/2024", name: "2024" },
  { id: "Notes", name: "Notes" },
  { id: "Archive/Old", name: "Old" },
]).map((folder) => [folder.id, folder.depth, folder.label, folder.parentId]), [
  ["INBOX", 0, "Inbox", ""],
  ["INBOX/Work", 1, "Work", "INBOX"],
  ["INBOX/Work/2024", 2, "2024", "INBOX/Work"],
  ["Notes", 0, "Notes", ""],
  ["Archive/Old", 0, "Old", ""],
]);
assert.strictEqual(organizeUi.folderDelimiter([
  { id: "INBOX", name: "Inbox" },
  { id: "INBOX.Work", name: "Work" },
]), ".");
assert.deepStrictEqual(organizeUi.folderTree([
  { id: "INBOX", name: "Inbox" },
  { id: "INBOX.Work", name: "Work" },
]).map((folder) => [folder.id, folder.depth, folder.parentId]), [
  ["INBOX", 0, ""],
  ["INBOX.Work", 1, "INBOX"],
]);
global.morrowMailboxRoles = require("../shared/mailbox-roles");
const folderCollapse = require("../shared/folder-collapse");
assert.strictEqual(global.morrowMailboxRoles.allMailLabel({ path: "[Gmail]/All Mail", name: "[Gmail]/All Mail" }), "All Mail");
assert.strictEqual(global.morrowMailboxRoles.allMailLabel({ path: "[Gmail]/All Mail", name: "All Mail", wellKnownName: "all" }), "All Mail");
assert.strictEqual(global.morrowMailboxRoles.allMailLabel({ path: "[Gmail]/All Mail", name: "Tous les messages", well_known: "all" }), "Tous les messages");
assert.strictEqual(global.morrowMailboxRoles.allMailLabel({ path: "Everything", name: "Everything", well_known: "all" }), "Everything");
assert.strictEqual(organizeUi.isAllMailFolder({ id: "[Gmail]/All Mail", name: "All Mail" }), true);
assert.strictEqual(organizeUi.isAllMailFolder({ id: "All Mail", name: "All Mail" }), false);
assert.deepStrictEqual(organizeUi.folderTree([
  { id: "[Gmail]/All Mail", name: "All Mail", wellKnownName: "all" },
  { id: "INBOX", name: "Inbox", wellKnownName: "inbox" },
  { id: "[Gmail]", name: "[Gmail]" },
  { id: "[Gmail]/Sent Mail", name: "Sent Mail" },
  { id: "All Mail", name: "All Mail" },
]).map((folder) => [folder.id, folder.depth, folder.parentId]), [
  ["[Gmail]/All Mail", 0, ""],
  ["INBOX", 0, ""],
  ["[Gmail]", 0, ""],
  ["[Gmail]/Sent Mail", 1, "[Gmail]"],
  ["All Mail", 0, ""],
]);
const ariesTree = [
  { id: "AriesCPA.com", parentId: "", unreadCount: 84, depth: 0 },
  { id: "AriesCPA.com/1 Internal", parentId: "AriesCPA.com", unreadCount: 1, depth: 1 },
  { id: "AriesCPA.com/AsiaBs", parentId: "AriesCPA.com", unreadCount: 2, depth: 1 },
  { id: "AriesCPA.com/AsiaBs/Q1", parentId: "AriesCPA.com/AsiaBs", unreadCount: 3, depth: 2 },
  { id: "AriesCPA.com/1 Archive", parentId: "AriesCPA.com", unreadCount: 0, depth: 1 },
  { id: "INBOX", parentId: "", unreadCount: 4, depth: 0 },
];
const ariesOpen = folderCollapse.visibleRows(ariesTree, {}, "leo");
assert.strictEqual(ariesOpen.length, 6);
assert.strictEqual(ariesOpen[0].hasChild, true);
assert.strictEqual(ariesOpen[0].expanded, true);
assert.strictEqual(ariesOpen[0].unreadCount, 84);
const ariesShut = folderCollapse.visibleRows(ariesTree, { leo: ["AriesCPA.com"] }, "leo");
assert.deepStrictEqual(ariesShut.map((folder) => folder.id), ["AriesCPA.com", "INBOX"]);
assert.strictEqual(ariesShut[0].expanded, false);
assert.strictEqual(ariesShut[0].unreadCount, 84);
assert.deepStrictEqual(folderCollapse.visibleRows(ariesTree, { leo: ["AriesCPA.com/AsiaBs"] }, "leo").map((folder) => folder.id), [
  "AriesCPA.com",
  "AriesCPA.com/1 Internal",
  "AriesCPA.com/AsiaBs",
  "AriesCPA.com/1 Archive",
  "INBOX",
]);
const sidebarFilter = loadFunctions(appJs, ["chipLabel", "filterSidebarTree", "sidebarRowsFor"]);
const filterTree = [
  { id: "AriesCPA.com", name: "AriesCPA.com", parentId: "", depth: 0 },
  { id: "AriesCPA.com/1 Internal", name: "1 Internal", parentId: "AriesCPA.com", depth: 1 },
  { id: "AriesCPA.com/AsiaBs", name: "AsiaBs", parentId: "AriesCPA.com", depth: 1 },
  { id: "AriesCPA.com/AsiaBs/Q1", name: "Q1", parentId: "AriesCPA.com/AsiaBs", depth: 2 },
  { id: "INBOX", name: "INBOX", parentId: "", depth: 0 },
  { id: "NORTHSTAR.example", name: "NORTHSTAR.example", parentId: "", depth: 0 },
];
assert.deepStrictEqual(sidebarFilter.filterSidebarTree(filterTree, "  ").map((folder) => folder.id), filterTree.map((folder) => folder.id));
assert.deepStrictEqual(sidebarFilter.filterSidebarTree(filterTree, "asia").map((folder) => folder.id), [
  "AriesCPA.com",
  "AriesCPA.com/AsiaBs",
]);
assert.deepStrictEqual(sidebarFilter.filterSidebarTree(filterTree, "ASIA").map((folder) => [folder.id, folder.filterMatch]), [
  ["AriesCPA.com", false],
  ["AriesCPA.com/AsiaBs", true],
]);
assert.deepStrictEqual(sidebarFilter.filterSidebarTree(filterTree, "q1").map((folder) => folder.id), [
  "AriesCPA.com",
  "AriesCPA.com/AsiaBs",
  "AriesCPA.com/AsiaBs/Q1",
]);
assert.deepStrictEqual(sidebarFilter.filterSidebarTree(filterTree, "nomatch"), []);
assert.ok(sidebarFilter.filterSidebarTree(filterTree, "inbox").some((folder) => folder.id === "INBOX" && folder.filterMatch === true));
assert.deepStrictEqual(sidebarFilter.sidebarRowsFor(filterTree, "leo", { leo: ["AriesCPA.com"] }, "q1", folderCollapse).map((folder) => [folder.id, folder.hasChild, folder.expanded, folder.filtering]), [
  ["AriesCPA.com", true, true, true],
  ["AriesCPA.com/AsiaBs", true, true, true],
  ["AriesCPA.com/AsiaBs/Q1", false, false, true],
]);
assert.deepStrictEqual(sidebarFilter.sidebarRowsFor(filterTree, "leo", { leo: ["AriesCPA.com"] }, "", folderCollapse).map((folder) => folder.id), [
  "AriesCPA.com",
  "INBOX",
  "NORTHSTAR.example",
]);
assert.deepStrictEqual(sidebarFilter.sidebarRowsFor(filterTree, "leo", {}, "Aries", null).map((folder) => folder.id), [
  "AriesCPA.com",
]);
assert.strictEqual(folderCollapse.ALL_ACCOUNT_MAIL_ACCOUNT, "*");
assert.strictEqual(folderCollapse.ALL_ACCOUNT_MAIL_ID, "all-account-mail");
assert.strictEqual(folderCollapse.allAccountMailCollapsed({}), false);
assert.strictEqual(folderCollapse.allAccountMailCollapsed({ "*": ["all-account-mail"] }), true);
assert.deepStrictEqual(folderCollapse.toggle({}, "*", "all-account-mail"), { "*": ["all-account-mail"] });
assert.strictEqual(folderCollapse.allAccountMailCollapsed(folderCollapse.toggle({ "*": ["all-account-mail"] }, "*", "all-account-mail")), false);
assert.deepStrictEqual(folderCollapse.toggle(folderCollapse.toggle({}, "leo", "AriesCPA.com"), "leo", "AriesCPA.com"), {});
assert.deepStrictEqual(folderCollapse.collapseIds({ leo: ["AriesCPA.com"] }, "leo", ["AriesCPA.com", "AriesCPA.com/AsiaBs"]), {
  leo: ["AriesCPA.com", "AriesCPA.com/AsiaBs"],
});
assert.deepStrictEqual(folderCollapse.collapseIds({}, "leo", []), {});
assert.deepStrictEqual(folderCollapse.collapseIds({}, "", ["INBOX"]), {});
const treeRows = [
  { id: "account:leo", parentId: "", hasChild: true, expanded: true },
  { id: "folder:leo:INBOX", parentId: "account:leo", hasChild: false, expanded: false },
  { id: "folder:leo:A", parentId: "account:leo", hasChild: true, expanded: true },
  { id: "folder:leo:A/1", parentId: "folder:leo:A", hasChild: false, expanded: false },
  { id: "folder:leo:B", parentId: "account:leo", hasChild: true, expanded: false },
];
const treeKey = folderCollapse.folderTreeKey;
assert.deepStrictEqual(treeKey(treeRows, 2, "ArrowDown"), { type: "move", index: 3 });
assert.deepStrictEqual(treeKey(treeRows, 2, "ArrowUp"), { type: "move", index: 1 });
assert.deepStrictEqual(treeKey(treeRows, 0, "ArrowUp"), { type: "none" });
assert.deepStrictEqual(treeKey(treeRows, 4, "ArrowDown"), { type: "none" });
assert.deepStrictEqual(treeKey(treeRows, 2, "ArrowLeft"), { type: "collapse", index: 2, id: "folder:leo:A" });
assert.deepStrictEqual(treeKey(treeRows, 4, "ArrowLeft"), { type: "move", index: 0 });
assert.deepStrictEqual(treeKey(treeRows, 1, "ArrowLeft"), { type: "move", index: 0 });
assert.deepStrictEqual(treeKey(treeRows, 0, "ArrowLeft"), { type: "collapse", index: 0, id: "account:leo" });
assert.deepStrictEqual(treeKey([{ id: "account:leo", parentId: "", hasChild: true, expanded: false }], 0, "ArrowLeft"), {
  type: "parent", index: 0, id: "account:leo",
});
assert.deepStrictEqual(treeKey(treeRows, 4, "ArrowRight"), { type: "expand", index: 4, id: "folder:leo:B" });
assert.deepStrictEqual(treeKey(treeRows, 2, "ArrowRight"), { type: "move", index: 3 });
assert.deepStrictEqual(treeKey(treeRows, 1, "ArrowRight"), { type: "none" });
assert.deepStrictEqual(treeKey(treeRows, 2, "Enter"), { type: "none" });
assert.deepStrictEqual(treeKey([], 0, "ArrowDown"), { type: "none" });
const lockedTree = [
  { id: "A", parentId: "", hasChild: true, expanded: true, collapsible: false },
  { id: "A/1", parentId: "A", hasChild: false, expanded: false },
];
assert.deepStrictEqual(treeKey(lockedTree, 0, "ArrowLeft"), { type: "parent", index: 0, id: "A" });
assert.deepStrictEqual(treeKey(lockedTree, 0, "ArrowRight"), { type: "move", index: 1 });
assert.deepStrictEqual(treeKey([{ id: "L1", parentId: "", hasChild: true, expanded: true }], 0, "ArrowLeft"), {
  type: "collapse", index: 0, id: "L1",
});
assert.deepStrictEqual(treeKey([{ id: "L1", parentId: "", hasChild: true, expanded: true }], 0, "ArrowRight"), {
  type: "child", index: 0, id: "L1",
});
assert.deepStrictEqual(treeKey([{ id: "L1", parentId: "", hasChild: true, expanded: false }], 0, "ArrowRight"), {
  type: "expand", index: 0, id: "L1",
});
assert.deepStrictEqual(treeKey([{ id: "L1", parentId: "", hasChild: true, expanded: false }], 0, "ArrowLeft"), {
  type: "parent", index: 0, id: "L1",
});
assert.ok(html.includes('id="folder-collapse-all"') && html.includes("Collapse all folders"));
assert.ok(css.includes(".folder-collapse-all") && css.includes("#folders [data-nav-key]:focus-visible"));
assert.ok(functionSource(appJs, "onFolderNavKey").includes("folderTreeKey"));
assert.ok(functionSource(appJs, "onProviderColumnKey").includes("folderTreeKey"));
assert.ok(functionSource(appJs, "onProviderColumnKey").includes("shellBlocked"));
assert.ok(functionSource(appJs, "folderNavNode").includes("shellBlocked"));
assert.ok(functionSource(appJs, "collapseAllFolders").includes("collapseIds"));
assert.ok(parity.includes("Collapse All"));
assert.deepStrictEqual(organizeUi.providerLabelTree([
  { id: "INBOX", name: "INBOX", editable: false },
  { id: "L1", name: "Work", editable: true },
  { id: "L2", name: "Work/Travel", editable: true },
  { id: "L3", name: "Work/Travel/2024", editable: true },
  { id: "L4", name: "Solo/Missing", editable: true },
]).map((folder) => [folder.id, folder.depth, folder.label, folder.parentId]), [
  ["INBOX", 0, "INBOX", ""],
  ["L1", 0, "Work", ""],
  ["L2", 1, "Travel", "L1"],
  ["L3", 2, "2024", "L2"],
  ["L4", 0, "Solo/Missing", ""],
]);
assert.deepStrictEqual(organizeUi.providerLabelTree([
  { id: "in", name: "Inbox", parentId: "msgfolderroot", editable: false },
  { id: "c1", name: "Receipts", parentId: "in", editable: true },
]).map((folder) => [folder.id, folder.depth, folder.label, folder.parentId]), [
  ["in", 0, "Inbox", ""],
  ["c1", 1, "Receipts", "in"],
]);
assert.deepStrictEqual(organizeUi.providerLabelTree([
  { id: "a", name: "A", parentId: "b" },
  { id: "b", name: "B", parentId: "a" },
]).map((folder) => [folder.id, folder.depth]), [
  ["a", 0],
  ["b", 1],
]);
const dragMessage = { id: "m1", accountId: "a1", folderId: "INBOX" };
assert.deepStrictEqual(organizeUi.messageDragPayload(dragMessage), {
  id: "m1",
  accountId: "a1",
  folderId: "INBOX",
});
assert.strictEqual(organizeUi.messageDragPayload({ id: "m1" }), null);
assert.deepStrictEqual(organizeUi.organizeDrop({ kind: "imap", id: "Notes", accountId: "a1" }, dragMessage), {
  ok: true,
  channel: "mail:moveToFolder",
  params: {
    emailId: "m1",
    accountId: "a1",
    targetFolderId: "Notes",
    folderId: "INBOX",
  },
});
assert.strictEqual(organizeUi.organizeDrop({ kind: "imap", id: "INBOX", accountId: "a1" }, dragMessage).reason, "same_folder");
assert.strictEqual(organizeUi.organizeDrop({ kind: "imap", id: "Notes", accountId: "other" }, dragMessage).reason, "other_account");
assert.deepStrictEqual(organizeUi.organizeDrop({ kind: "gmail", id: "Label_9", api: true }, dragMessage), {
  ok: true,
  channel: "mail:modifyMessageLabels",
  params: {
    accountId: "a1",
    emailId: "m1",
    addLabelIds: ["Label_9"],
    removeLabelIds: [],
  },
});
const blockedDrop = organizeUi.organizeDrop({
  kind: "gmail",
  id: "Label_9",
  api: false,
  reason: "scope_missing",
}, dragMessage);
assert.strictEqual(blockedDrop.ok, false);
assert.strictEqual(blockedDrop.reason, "scope_missing");
assert.strictEqual(
  blockedDrop.message,
  "Gmail labels need the gmail.modify grant. This mailbox stays on IMAP until then.",
);
assert.deepStrictEqual(organizeUi.organizeDrop({ kind: "outlook", id: "folder-1", api: true }, dragMessage), {
  ok: true,
  channel: "mail:moveProviderMessage",
  params: {
    accountId: "a1",
    emailId: "m1",
    destinationId: "folder-1",
  },
});
const blockedOutlook = organizeUi.organizeDrop({
  kind: "outlook",
  id: "folder-1",
  api: false,
  reason: "scope_missing",
  gate: "Outlook folders need the Mail.ReadWrite grant. This mailbox stays on IMAP until then.",
}, dragMessage);
assert.strictEqual(blockedOutlook.ok, false);
assert.strictEqual(blockedOutlook.message, "Outlook folders need the Mail.ReadWrite grant. This mailbox stays on IMAP until then.");
const grantMenu = organizeUi.organizeMenu(
  dragMessage,
  [{ id: "INBOX", name: "Inbox" }, { id: "Notes", name: "Notes" }, { id: "INBOX/Work", name: "Work" }],
  { api: false, reason: "scope_missing", accountId: "a1", folders: [] },
  "gmail",
);
assert.deepStrictEqual(grantMenu.move.map((folder) => [folder.id, folder.depth]), [
  ["INBOX/Work", 1],
  ["Notes", 0],
]);
assert.deepStrictEqual(grantMenu.add, []);
assert.deepStrictEqual(grantMenu.remove, []);
assert.strictEqual(
  grantMenu.note,
  "Gmail labels need the gmail.modify grant. This mailbox stays on IMAP until then.",
);
const gmailMenu = organizeUi.organizeMenu(dragMessage, [{ id: "INBOX", name: "Inbox" }], {
  api: true,
  accountId: "a1",
  source: "gmail",
  folders: [
    { id: "L1", name: "Work", editable: true },
    { id: "L2", name: "Work/Travel", editable: true },
    { id: "INBOX", name: "INBOX", editable: false },
  ],
}, "gmail");
assert.deepStrictEqual(gmailMenu.add.map((folder) => [folder.id, folder.depth, folder.label]), [
  ["L1", 0, "Work"],
  ["L2", 1, "Travel"],
]);
assert.strictEqual(gmailMenu.remove.length, 2);
const labelPicker = loadFunctions(appJs, [
  "messageLabelKeys",
  "appliedEditableLabels",
  "labelCheckedState",
  "labelChangeForMessages",
  "filterEditableLabels",
  "labelEditCalls",
  "labelApplyConfirm",
]);
const editableLabels = [
  { id: "L1", name: "Work", label: "Work", editable: true },
  { id: "L2", name: "Work/Travel", label: "Travel", editable: true, depth: 1 },
];
assert.deepStrictEqual(labelPicker.messageLabelKeys({ folderId: "Work", folders: ["Work"] }), ["Work", "Work"]);
assert.deepStrictEqual(labelPicker.appliedEditableLabels({ id: "m1", folderId: "Work", folders: ["Work"] }, editableLabels), ["L1"]);
assert.deepStrictEqual(labelPicker.appliedEditableLabels({ id: "m1", labelIds: ["L2"], folderId: "Work" }, editableLabels), ["L2"]);
assert.deepStrictEqual(labelPicker.appliedEditableLabels({ id: "m1", labelIds: [], folderId: "Work" }, editableLabels), []);
assert.deepStrictEqual(labelPicker.appliedEditableLabels({ id: "m1", folderId: "work/travel" }, editableLabels), ["L2"]);
assert.deepStrictEqual(labelPicker.appliedEditableLabels({ id: "m1", folderId: "Travel" }, editableLabels), []);
const labelMessages = [
  { id: "m1", accountId: "a", labelIds: ["L1"] },
  { id: "m2", accountId: "a", labelIds: ["L1", "L2"] },
];
const labelMarks = labelPicker.labelCheckedState(labelMessages, editableLabels);
assert.strictEqual(labelMarks.get("L1"), "on");
assert.strictEqual(labelMarks.get("L2"), "mixed");
assert.deepStrictEqual(labelPicker.labelChangeForMessages(labelMessages, editableLabels, labelMarks, new Map(labelMarks)), []);
const labelNext = new Map(labelMarks);
labelNext.set("L1", "off");
labelNext.set("L2", "on");
const labelPlans = labelPicker.labelChangeForMessages(labelMessages, editableLabels, labelMarks, labelNext);
assert.deepStrictEqual(labelPlans.map((plan) => [plan.email.id, plan.addLabelIds, plan.removeLabelIds]), [
  ["m1", ["L2"], ["L1"]],
  ["m2", [], ["L1"]],
]);
assert.deepStrictEqual(labelPicker.filterEditableLabels(editableLabels, "  ").map((row) => row.id), ["L1", "L2"]);
assert.deepStrictEqual(labelPicker.filterEditableLabels(editableLabels, "trav").map((row) => row.id), ["L2"]);
assert.deepStrictEqual(labelPicker.filterEditableLabels(editableLabels, "nomatch"), []);
assert.deepStrictEqual(labelPicker.labelEditCalls(labelPlans), [
  {
    channel: "mail:modifyMessageLabels",
    params: { accountId: "a", emailId: "m1", addLabelIds: ["L2"], removeLabelIds: ["L1"] },
  },
  {
    channel: "mail:modifyMessageLabels",
    params: { accountId: "a", emailId: "m2", addLabelIds: [], removeLabelIds: ["L1"] },
  },
]);
const labelCopy = labelPicker.labelApplyConfirm(labelPlans, editableLabels, "2 messages from Desk.");
assert.strictEqual(labelCopy.title, "Labels");
assert.strictEqual(labelCopy.confirm, "Apply");
assert.match(labelCopy.body, /Add “Work\/Travel”/);
assert.match(labelCopy.body, /Remove “Work”/);
assert.match(labelCopy.body, /2 messages from Desk/);
assert.ok(!appJs.includes("function labelSelect("));
assert.ok(!appJs.includes("selection-add-label"));
assert.ok(!appJs.includes("selection-remove-label"));
assert.ok(appJs.includes('id="selection-labels"') || appJs.includes("selection-labels"));
assert.ok(functionSource(appJs, "renderActions").includes("besideStar.append(star)"));
assert.ok(functionSource(appJs, "renderActions").includes("renderTranslate(besideStar, email)"));
assert.ok(!functionSource(appJs, "renderReader").includes("renderTranslate("));
assert.ok(functionSource(appJs, "renderActions").includes('dataset.action = "snooze"'));
assert.strictEqual(gmailMenu.outlook.length, 0);
assert.strictEqual(gmailMenu.note, "");
const outlookMenu = organizeUi.organizeMenu(dragMessage, [], {
  api: true,
  accountId: "a1",
  source: "graph",
  folders: [
    { id: "in", name: "Inbox", parentId: "root", editable: false },
    { id: "c1", name: "Receipts", parentId: "in", editable: true },
  ],
}, "outlook");
assert.deepStrictEqual(outlookMenu.outlook.map((folder) => [folder.id, folder.depth, folder.label]), [
  ["in", 0, "Inbox"],
  ["c1", 1, "Receipts"],
]);
assert.strictEqual(outlookMenu.add.length, 0);
assert.strictEqual(organizeUi.organizeMenu(dragMessage, [{ id: "Notes", name: "Notes" }], {
  api: false,
  reason: "error",
  message: "Outlook did not return a folder list.",
  accountId: "a1",
}, "outlook").note, "Outlook did not return a folder list.");
assert.strictEqual(organizeUi.organizeMenu(null, [], null, "gmail").note, "Choose a message first.");
assert.ok(appJs.includes("contextmenu"));
assert.ok(appJs.includes("application/x-morrow-message"));
assert.ok(appJs.includes("dropKind"));
assert.ok(css.includes(".organize-menu") && css.includes(".drop-target"));
assert.ok(parity.includes("right-click"));
assert.ok(parity.includes("Dragging a message row"));
assert.ok(parity.includes("Multi-select"));
assert.ok(parity.includes("one message"));
assert.ok(parity.includes("morrow:configSetSidebarCollapsedFolders"));
assert.ok(parity.includes("[Gmail]/All Mail"));
assert.ok(appJs.includes("folder-twist"));
assert.ok(appJs.includes("morrow:configGetSidebarCollapsedFolders"));
assert.ok(css.includes("button.folder-twist"));
assert.ok(html.includes("shared/mailbox-roles.js"));
assert.ok(html.includes("shared/primary-mailboxes.js"));
assert.ok(html.indexOf('"../shared/mailbox-roles.js"') < html.indexOf('"../shared/primary-mailboxes.js"'));
assert.ok(html.indexOf('"../shared/primary-mailboxes.js"') < html.indexOf('"./app.js"'));
assert.ok(html.includes("shared/folder-collapse.js"));
assert.ok(independentDoc.includes("Right-click"));
assert.ok(independentDoc.includes("Drag a message row"));
const folderChrome = loadFunctions(appJs, [
  "folderDelimiter",
  "nestRows",
  "isAllMailFolder",
  "imapParent",
  "folderTree",
  "providerParent",
  "providerLabelText",
  "providerLabelTree",
  "joinedPath",
  "moveNodesFromFolders",
  "descendantIds",
  "moveTargetFlags",
  "messageTargetFlags",
  "filterMoveNodes",
  "showMoveRoot",
  "visibleMoveNodes",
  "movePathPreview",
  "movePreviewLine",
  "moveRequestAfterConfirm",
  "relocatedFolderId",
  "moveMenuItem",
  "imapFolderMenu",
  "folderActionMenu",
  "isVirtualMailbox",
  "folderCanNest",
  "nestDropPlan",
  "actionConfirm",
  "confirmsBefore",
]);
const travelMenu = folderChrome.folderActionMenu({ id: "Label_9", name: "Work/Travel", editable: true }, "gmail");
assert.deepStrictEqual(travelMenu.items.map((item) => item.id), ["rename", "move", "delete", "create"]);
assert.deepStrictEqual(travelMenu.items.map((item) => item.label), ["Rename", "Move…", "Delete", "Add label"]);
assert.strictEqual(travelMenu.items[1].disabled, false);
assert.strictEqual(travelMenu.note, "");
const systemMenu = folderChrome.folderActionMenu({ id: "INBOX", name: "Inbox", editable: false }, "gmail");
assert.deepStrictEqual(systemMenu.items.map((item) => item.id), ["move", "create"]);
assert.strictEqual(systemMenu.items[0].disabled, true);
assert.match(systemMenu.items[0].reason, /cannot be moved/);
assert.match(systemMenu.note, /cannot be renamed or deleted/);
const outlookSystem = folderChrome.folderActionMenu({ id: "in", name: "Inbox", editable: false }, "outlook");
assert.strictEqual(outlookSystem.items[0].disabled, true);
assert.match(outlookSystem.items[0].reason, /Outlook folder cannot be moved/);
const inboxMenu = folderChrome.imapFolderMenu({ id: "INBOX", name: "Inbox", wellKnownName: "inbox", type: "system" });
assert.strictEqual(inboxMenu.items[0].disabled, true);
assert.match(inboxMenu.items[0].reason, /cannot be moved/);
const notesMenu = folderChrome.imapFolderMenu({ id: "Notes", name: "Notes", type: "user" });
assert.strictEqual(notesMenu.items[0].disabled, false);
assert.strictEqual(notesMenu.items[0].label, "Move…");
const outlookMenuRow = folderChrome.folderActionMenu({ id: "f1", name: "Receipts", editable: true }, "outlook");
assert.strictEqual(outlookMenuRow.items.find((item) => item.id === "create").label, "Add folder");
const gmailFolders = [
  { id: "L1", name: "Work", editable: true },
  { id: "L2", name: "Work/Travel", editable: true },
  { id: "L3", name: "Work/Travel/Hotels", editable: true },
  { id: "L4", name: "Personal", editable: true },
  { id: "INBOX", name: "INBOX", editable: false },
];
const gmailNodes = folderChrome.moveNodesFromFolders("gmail", gmailFolders, "/");
const travelFlags = folderChrome.moveTargetFlags(gmailNodes, "L2", "gmail", "/");
const travelById = Object.fromEntries(travelFlags.nodes.map((node) => [node.id, node]));
assert.strictEqual(travelById.L2.disabled, true);
assert.match(travelById.L2.reason, /itself/);
assert.strictEqual(travelById.L3.disabled, true);
assert.match(travelById.L3.reason, /sub-label/);
assert.strictEqual(travelById.L1.disabled, true);
assert.match(travelById.L1.reason, /already there/);
assert.strictEqual(travelById.L4.disabled, false);
assert.strictEqual(travelFlags.root.disabled, false);
const workFlags = folderChrome.moveTargetFlags(gmailNodes, "L1", "gmail", "/");
assert.strictEqual(folderChrome.folderCanNest("imap", { id: "INBOX", name: "Inbox", wellKnownName: "inbox", type: "system" }).ok, false);
assert.strictEqual(folderChrome.folderCanNest("imap", { id: "Notes", name: "Notes", type: "user" }).ok, true);
assert.strictEqual(folderChrome.folderCanNest("gmail", { id: "L4", name: "Personal", editable: true }).ok, true);
assert.strictEqual(folderChrome.folderCanNest("gmail", { id: "INBOX", name: "INBOX", editable: false }).ok, false);
assert.strictEqual(folderChrome.folderCanNest("local", { id: "x", name: "x" }).ok, false);
const unreadNest = folderChrome.folderCanNest("imap", {
  name: "Unread",
  type: "virtual",
  filterCopy: "Unread is a filter, not a folder.",
});
assert.strictEqual(unreadNest.ok, false);
assert.match(unreadNest.reason, /Unread/);
const nestSource = { kind: "gmail", accountId: "a1", folderId: "L2" };
const nestUnder = folderChrome.nestDropPlan(nestSource, { kind: "gmail", accountId: "a1", id: "L4" }, travelFlags);
assert.strictEqual(nestUnder.ok, true);
assert.strictEqual(nestUnder.channel, "mail:moveProviderFolder");
assert.strictEqual(nestUnder.params.destinationId, "L4");
const unnest = folderChrome.nestDropPlan(nestSource, { kind: "gmail", accountId: "a1", id: "", isRoot: true }, travelFlags);
assert.strictEqual(unnest.ok, true);
assert.strictEqual(unnest.params.destinationId, "");
assert.strictEqual(folderChrome.nestDropPlan(nestSource, { kind: "gmail", accountId: "a1", id: "L2" }, travelFlags).ok, false);
assert.strictEqual(folderChrome.nestDropPlan(nestSource, { kind: "gmail", accountId: "a1", id: "L3" }, travelFlags).ok, false);
assert.strictEqual(folderChrome.nestDropPlan(nestSource, { kind: "imap", accountId: "a1", id: "Notes" }, travelFlags).ok, false);
assert.strictEqual(folderChrome.nestDropPlan(nestSource, { kind: "gmail", accountId: "a2", id: "L4" }, travelFlags).ok, false);
assert.strictEqual(folderChrome.nestDropPlan(
  { kind: "gmail", accountId: "a1", folderId: "L1" },
  { kind: "gmail", accountId: "a1", isRoot: true },
  workFlags,
).ok, false);
assert.strictEqual(workFlags.root.disabled, true);
assert.strictEqual(workFlags.nodes.find((node) => node.id === "L2").disabled, true);
assert.strictEqual(workFlags.nodes.find((node) => node.id === "L4").disabled, false);
const hotelMatches = folderChrome.filterMoveNodes(gmailNodes, "HoTeL");
assert.deepStrictEqual(hotelMatches.map((node) => node.id), ["L1", "L2", "L3"]);
assert.strictEqual(hotelMatches.find((node) => node.id === "L3").match, true);
assert.strictEqual(hotelMatches.find((node) => node.id === "L1").match, false);
assert.strictEqual(folderChrome.showMoveRoot("hotel"), false);
assert.strictEqual(folderChrome.showMoveRoot("top"), true);
assert.strictEqual(folderChrome.showMoveRoot(""), true);
const collapsed = folderChrome.visibleMoveNodes(gmailNodes, [], false).map((node) => node.id);
assert.deepStrictEqual(collapsed, ["L1", "L4", "INBOX"]);
const travelNode = gmailNodes.find((node) => node.id === "L2");
const personalNode = gmailNodes.find((node) => node.id === "L4");
assert.strictEqual(folderChrome.movePathPreview(travelNode, personalNode, "gmail", "/"), "Personal/Travel");
assert.strictEqual(folderChrome.movePathPreview(travelNode, { isRoot: true }, "gmail", "/"), "Travel");
assert.strictEqual(folderChrome.movePreviewLine({
  purpose: "relocate",
  kind: "gmail",
  delimiter: "/",
  source: travelNode,
}, personalNode), "New path: Personal/Travel");
assert.match(folderChrome.movePreviewLine({
  purpose: "relocate",
  kind: "gmail",
  source: travelNode,
}, travelById.L2), /itself/);
assert.strictEqual(folderChrome.movePreviewLine({
  purpose: "message",
  emails: [{ id: "m1" }, { id: "m2" }, { id: "m3" }],
}, { path: "Sent" }), "Move 3 messages to “Sent”.");
assert.strictEqual(folderChrome.movePreviewLine({
  purpose: "message",
}, { path: "Sent" }), "Move the message to “Sent”.");
const imapNodes = folderChrome.moveNodesFromFolders("imap", [
  { id: "INBOX", name: "Inbox", wellKnownName: "inbox" },
  { id: "Work", name: "Work" },
  { id: "Work/Travel", name: "Travel" },
  { id: "Work/Travel/Hotels", name: "Hotels" },
  { id: "Personal", name: "Personal" },
], "/");
const imapFlags = folderChrome.moveTargetFlags(imapNodes, "Work/Travel", "imap", "/");
const imapById = Object.fromEntries(imapFlags.nodes.map((node) => [node.id, node]));
assert.strictEqual(imapById["Work/Travel"].disabled, true);
assert.strictEqual(imapById["Work/Travel/Hotels"].disabled, true);
assert.strictEqual(imapById.Work.disabled, true);
assert.strictEqual(imapById.Personal.disabled, false);
assert.strictEqual(imapFlags.root.disabled, false);
assert.strictEqual(folderChrome.movePathPreview(
  { id: "Work.Travel", name: "Travel", label: "Travel" },
  { id: "Archive" },
  "imap",
  ".",
), "Archive.Travel");
assert.strictEqual(folderChrome.moveRequestAfterConfirm("mail:moveProviderFolder", { ok: false, name: "" }, {
  folderId: "L2",
  destinationId: "L4",
}), null);
assert.strictEqual(folderChrome.moveRequestAfterConfirm("mail:moveFolder", null, { folderId: "Work" }), null);
assert.deepStrictEqual(folderChrome.moveRequestAfterConfirm("mail:moveProviderFolder", { ok: true }, {
  accountId: "a1",
  folderId: "L2",
  destinationId: "L4",
}), { accountId: "a1", folderId: "L2", destinationId: "L4" });
assert.strictEqual(folderChrome.relocatedFolderId("Work/Travel", [
  { from: "Work", to: "Personal/Work" },
  { from: "Work/Travel", to: "Personal/Work/Travel" },
]), "Personal/Work/Travel");
assert.strictEqual(folderChrome.relocatedFolderId("INBOX", [{ from: "Work", to: "Personal/Work" }]), "INBOX");
const commitMove = functionSource(appJs, "commitFolderMove");
assert.ok(commitMove.indexOf("moveRequestAfterConfirm") < commitMove.indexOf('call("mail:moveProviderFolder"'));
assert.ok(commitMove.indexOf("moveRequestAfterConfirm") < commitMove.indexOf('call("mail:moveFolder"'));
assert.ok(commitMove.indexOf("if (!request) return") < commitMove.indexOf('call("mail:moveProviderFolder"'));
assert.ok(commitMove.indexOf("if (!request) return") < commitMove.indexOf('call("mail:moveFolder"'));
const renameCopy = folderChrome.actionConfirm("rename", { provider: "gmail", name: "Work/Travel" });
assert.strictEqual(renameCopy.title, "Rename label");
assert.strictEqual(renameCopy.confirm, "Confirm");
assert.strictEqual(renameCopy.cancel, "Cancel");
assert.strictEqual(renameCopy.needsName, true);
assert.strictEqual(renameCopy.name, "Work/Travel");
assert.match(renameCopy.body, /Work\/Travel/);
assert.match(renameCopy.body, /Gmail/);
const deleteCopy = folderChrome.actionConfirm("delete", { provider: "outlook", name: "Receipts" });
assert.strictEqual(deleteCopy.title, "Delete folder");
assert.match(deleteCopy.body, /Receipts/);
assert.match(deleteCopy.body, /including the messages/);
assert.strictEqual(deleteCopy.confirm, "Confirm");
const gmailDelete = folderChrome.actionConfirm("delete", { provider: "gmail", name: "Work/Travel" });
assert.match(gmailDelete.body, /removes the label/);
assert.match(gmailDelete.body, /stay in the mailbox/);
const labelMoveCopy = folderChrome.actionConfirm("move-label", {
  provider: "gmail",
  name: "Work/Travel",
  destination: "Personal",
});
assert.strictEqual(labelMoveCopy.title, "Move label");
assert.strictEqual(labelMoveCopy.confirm, "Confirm");
assert.strictEqual(labelMoveCopy.cancel, "Cancel");
assert.strictEqual(labelMoveCopy.needsName, false);
assert.match(labelMoveCopy.body, /Work\/Travel/);
assert.match(labelMoveCopy.body, /Personal/);
assert.match(labelMoveCopy.body, /Nested labels/);
const outlookFolderMove = folderChrome.actionConfirm("move-label", {
  provider: "outlook",
  name: "Receipts",
  destination: "(Top level / root)",
});
assert.strictEqual(outlookFolderMove.title, "Move folder");
assert.match(outlookFolderMove.body, /Receipts/);
assert.match(outlookFolderMove.body, /Top level/);
assert.match(outlookFolderMove.body, /Outlook/);
const imapFolderMove = folderChrome.actionConfirm("move-label", {
  provider: "imap",
  name: "Work/Travel",
  destination: "Archive",
});
assert.match(imapFolderMove.body, /Work\/Travel/);
assert.match(imapFolderMove.body, /Archive/);
assert.match(imapFolderMove.body, /mail server/);
const moveCopy = folderChrome.actionConfirm("move", { subject: "Travel plans", target: "Notes", channel: "imap" });
assert.strictEqual(moveCopy.title, "Move message");
assert.match(moveCopy.body, /Travel plans/);
assert.match(moveCopy.body, /Notes/);
assert.match(moveCopy.body, /into that folder/);
assert.strictEqual(moveCopy.confirm, "Confirm");
const outlookMoveCopy = folderChrome.actionConfirm("move", {
  subject: "Travel plans",
  target: "Receipts",
  channel: "mail:moveProviderMessage",
});
assert.match(outlookMoveCopy.body, /Outlook/);
assert.match(outlookMoveCopy.body, /Receipts/);
assert.strictEqual(folderChrome.actionConfirm("label", { name: "Travel" }), null);
assert.strictEqual(folderChrome.confirmsBefore("mail:moveToFolder"), true);
assert.strictEqual(folderChrome.confirmsBefore("mail:moveProviderMessage"), true);
assert.strictEqual(folderChrome.confirmsBefore("mail:renameProviderFolder"), true);
assert.strictEqual(folderChrome.confirmsBefore("mail:deleteProviderFolder"), true);
assert.strictEqual(folderChrome.confirmsBefore("mail:moveProviderFolder"), true);
assert.strictEqual(folderChrome.confirmsBefore("mail:moveFolder"), true);
assert.strictEqual(folderChrome.confirmsBefore("mail:modifyMessageLabels"), false);
assert.strictEqual(folderChrome.confirmsBefore("mail:createProviderFolder"), false);
const selection = loadFunctions(appJs, [
  "filteredEmails",
  "providerCopy",
  "messageDragPayload",
  "organizeDrop",
  "usesThread",
  "selectionIds",
  "listClickSelection",
  "toggleSelectionId",
  "selectAllVisible",
  "clearListSelection",
  "pruneSelection",
  "selectionShortcut",
  "modifierBlocksDrag",
  "selectionDragPayload",
  "dragMessagesFrom",
  "coalesceProviderCalls",
  "bulkMoveCalls",
  "bulkMoveFailure",
  "bulkRemovalCalls",
  "conversationRemoval",
  "bulkFlagCalls",
  "bulkLabelCalls",
  "bulkNeedsConfirm",
  "bulkConfirmCopy",
  "confirmedCalls",
  "labelRemovesFromView",
  "bulkBlockedByPause",
  "selectionPaused",
  "collectBulkOutcome",
  "callCount",
  "bulkDropAction",
]);
const visibleIds = ["a", "b", "c", "d"];
let selectedClick = selection.listClickSelection(["a", "c"], "a", visibleIds, "b", {});
assert.deepStrictEqual(selectedClick, { ids: [], anchor: "b" });
assert.deepStrictEqual(selection.listClickSelection([], "", visibleIds, "b", {}), { ids: [], anchor: "b" });
selectedClick = selection.listClickSelection(["b"], "b", visibleIds, "d", { meta: true });
assert.deepStrictEqual(selectedClick.ids, ["b", "d"]);
assert.strictEqual(selectedClick.anchor, "d");
selectedClick = selection.listClickSelection(["b"], "b", visibleIds, "d", { shift: true });
assert.deepStrictEqual(selectedClick, { ids: ["b", "c", "d"], anchor: "b" });
selectedClick = selection.listClickSelection(["b", "c", "d"], "b", visibleIds, "c", { ctrl: true });
assert.deepStrictEqual(selectedClick.ids, ["b", "d"]);
selectedClick = selection.listClickSelection(["a"], "a", visibleIds, "c", { shift: true, meta: true });
assert.deepStrictEqual(selectedClick.ids, ["a", "b", "c"]);
assert.deepStrictEqual(selection.listClickSelection(["a"], "a", visibleIds, "missing", {}), { ids: ["a"], anchor: "a" });
assert.deepStrictEqual(selection.toggleSelectionId(["a"], "b").ids, ["a", "b"]);
assert.deepStrictEqual(selection.toggleSelectionId(["a", "b"], "a").ids, ["b"]);
const loaded = [
  { id: "a", subject: "Alpha trip", from: "Ada", snippet: "notes" },
  { id: "b", subject: "Beta", from: "Grace", snippet: "lab" },
];
const filtered = selection.filteredEmails(loaded, "alp");
const allVisible = selection.selectAllVisible(filtered.map((email) => email.id));
assert.deepStrictEqual(allVisible.ids, ["a"]);
assert.ok(!allVisible.ids.includes("b"));
assert.ok(!allVisible.ids.includes("remote-only"));
assert.ok(!functionSource(appJs, "selectAllVisible").includes("mail:search"));
assert.deepStrictEqual(selection.clearListSelection(["a", "b"]), { ids: [], anchor: "" });
assert.deepStrictEqual(selection.pruneSelection(["a", "gone"], ["a", "b"], "gone"), { ids: ["a"], anchor: "" });
assert.deepStrictEqual(selection.pruneSelection([], visibleIds, "b"), { ids: [], anchor: "b" });
assert.deepStrictEqual(selection.pruneSelection(["a"], visibleIds, "b"), { ids: ["a"], anchor: "b" });
assert.strictEqual(selection.selectionShortcut({ key: "Escape" }, false), "clear");
assert.strictEqual(selection.selectionShortcut({ key: "a", meta: true }, false), "all");
assert.strictEqual(selection.selectionShortcut({ key: "a", ctrl: true }, false), "all");
assert.strictEqual(selection.selectionShortcut({ key: "a", ctrl: true, shift: true }, false), "");
assert.strictEqual(selection.selectionShortcut({ key: "a", meta: true }, true), "");
assert.strictEqual(selection.selectionShortcut({ key: "Escape" }, true), "");
const shortcuts = loadFunctions(appJs, [
  "shortcutPlatform",
  "shortcutMod",
  "shortcutChord",
  "shortcutNote",
  "shortcutCatalog",
  "mailShortcut",
]);
assert.strictEqual(shortcuts.shortcutPlatform("MacIntel"), "mac");
assert.strictEqual(shortcuts.shortcutPlatform("Linux x86_64"), "other");
assert.strictEqual(shortcuts.shortcutPlatform("Win32"), "other");
const macKeys = shortcuts.shortcutCatalog("MacIntel").map((row) => row.keys);
const winKeys = shortcuts.shortcutCatalog("Win32").map((row) => row.keys);
for (const key of ["⌘N", "R", "A", "F", "⌘Enter", "⌘S", "⌘F", "⌘⌥F", "⌘F or /", "⌘,", "Delete or Backspace", "Esc"]) {
  assert.ok(macKeys.includes(key), key);
}
for (const key of ["Ctrl+N", "Ctrl+Enter", "Ctrl+S", "Ctrl+F", "Ctrl+H", "Ctrl+F or /", "Ctrl+,", "Ctrl+0", "Ctrl++ or Ctrl+−"]) {
  assert.ok(winKeys.includes(key), key);
}
assert.ok(!macKeys.some((key) => key === "⌘R" || key === "Ctrl+R" || (key.includes("Shift") && key !== "Shift-click")));
assert.ok(!winKeys.some((key) => key === "Ctrl+R" || key === "⌘R"));
assert.ok(macKeys.includes("Shift-click") && winKeys.includes("Shift-click"));
assert.match(shortcuts.shortcutNote("MacIntel"), /⌘R stays View/);
assert.match(shortcuts.shortcutNote("Win32"), /Ctrl\+R stays View/);
assert.match(shortcuts.shortcutNote("Linux x86_64"), /Zoom stays on the View menu/);
assert.strictEqual(shortcuts.shortcutCatalog("Win32").length, 19);
for (const [platform, find, replace] of [["MacIntel", "⌘F", "⌘⌥F"], ["Win32", "Ctrl+F", "Ctrl+H"]]) {
  const rows = shortcuts.shortcutCatalog(platform);
  assert.ok(rows.some(row => row.group === "Reading" && row.keys === find && row.action === "Find text in the open email"));
  const compose = rows.filter(row => row.group === "Compose");
  assert.ok(compose.some(row => row.keys === find && /Find text in the message body/.test(row.action)));
  assert.ok(compose.some(row => row.keys === replace && /Find and replace text in the message body/.test(row.action)));
}
const cli = loadFunctions(appJs, ["cliNote", "cliCatalog"]);
assert.doesNotMatch(cli.cliNote(), /checkout of this repo/i);
assert.doesNotMatch(cli.cliNote(), /no morrow command/i);
assert.match(cli.cliNote(), /Copy does not run the command/);
const cliRows = cli.cliCatalog();
assert.deepStrictEqual([...new Set(cliRows.map((row) => row.group))], ["MCP", "Bot bridge", "Tailscale Serve"]);
for (const row of cliRows) {
  assert.equal(typeof row.command, "string");
  assert.ok(row.command.length > 0, row.group);
  assert.ok(row.action.length > 0, row.command);
  assert.ok(!/(^|\s)--help(\s|$)/.test(row.command), row.command);
  assert.ok(!/(^|\s)--token(\s|$)/.test(row.command), row.command);
  assert.ok(!/^morrow(\s|$)/.test(row.command), row.command);
  assert.ok(!/npm\s+(install|start|ci|run\b)|node\s+scripts\/check-|MORROW_PERF=|codesign\b|electron/i.test(row.command),
    `Internal dev/test command must not appear in end-user CLI catalog: ${row.command}`);
}
function squashCliDoc(text) {
  return text.replace(/\\\r?\n/g, " ").replace(/\s+/g, " ").trim();
}
const cliDocs = squashCliDoc([
  fs.readFileSync(path.join(root, "README.md"), "utf8"),
  fs.readFileSync(path.join(root, "docs/INDEPENDENT_UI.md"), "utf8"),
  fs.readFileSync(path.join(root, "docs/PACKAGING.md"), "utf8"),
  fs.readFileSync(path.join(root, "docs/UPDATER_TEST.md"), "utf8"),
  fs.readFileSync(path.join(root, "docs/BOT_BRIDGE.md"), "utf8"),
  fs.readFileSync(path.join(root, "scripts/morrow-bot-call.js"), "utf8"),
].join("\n"));
for (const row of cliRows) {
  const command = row.command;
  assert.ok(!command.includes("electron") && !command.startsWith("MORROW_ASAR=") && command !== "npm run publish:github", `Retired Electron/ASAR CLI command must be removed: ${command}`);
  if (cliDocs.includes(command) || command.includes("morrow-mcp-native")) continue;
  assert.fail(`CLI command undocumented: ${command}`);
}
assert.strictEqual(pkg.scripts.start, "node scripts/start-rust.js");
assert.strictEqual(pkg.scripts["dist:mac"], "node scripts/pack-native-macos.js");
assert.strictEqual(pkg.scripts["dist:win"], "node scripts/pack-native-windows.js");
assert.strictEqual(pkg.scripts["dist:unsigned"], "node scripts/pack-native-macos.js");
assert.strictEqual(pkg.scripts["bot:call"], "node scripts/morrow-bot-call.js");
for (const legacyScript of ["start:electron", "pack:electron", "pack:calendar-rust", "dist:electron", "dist:electron:mac", "predist:electron:win", "dist:electron:win", "publish:github", "test:timeline", "test:mcp"]) {
  assert.strictEqual(Object.hasOwn(pkg.scripts, legacyScript), false, `Legacy script must be removed: ${legacyScript}`);
}
assert.ok(cliRows.some((row) => row.command.includes("morrow-mcp-native") && row.group === "MCP"));
assert.ok(cliRows.some((row) => row.command.includes("--operation bridge.describe")));
assert.ok(cliRows.some((row) => row.command.includes("--operation mail.send") && row.command.includes("--request-id '<uuid>'")));
assert.ok(cliRows.some((row) => row.command === "tailscale serve status --json"));
const cliPaneHtml = html.slice(html.indexOf('id="features-pane-cli"'), html.indexOf('id="log-panel"'));
assert.doesNotMatch(cliPaneHtml, /npm run test:mcp|node scripts\/check-|MORROW_PERF=1|There is no morrow command/i);
assert.doesNotMatch(functionSource(appJs, "paintShortcuts"), /paintCli\(\)/);
const showFeaturesSource = functionSource(appJs, "showFeatures");
assert.match(showFeaturesSource, /paintFeatureCatalog\(\)/);
assert.match(showFeaturesSource, /paintShortcuts\(\)/);
assert.match(showFeaturesSource, /paintCli\(\)/);
assert.match(showFeaturesSource, /showFeaturesTab\("catalog"\)/);
const showPrimarySource = functionSource(appJs, "showPrimary");
assert.match(showPrimarySource, /view === "shortcuts"/);
assert.match(showPrimarySource, /id === "shortcuts-panel"/);
assert.match(showPrimarySource, /"features-panel"/);
assert.match(functionSource(appJs, "onShellKey"), /state\.view !== "mail"/);
assert.ok(html.includes('id="cli-list"') && html.includes('id="cli-note"') && html.includes('id="cli-title"') && html.includes('id="cli-copy-status"'));
assert.ok(html.indexOf('id="shortcuts-list"') < html.indexOf('id="cli-list"'));
assert.ok(html.indexOf('id="cli-list"') < html.indexOf('id="log-panel"'));
assert.ok(html.includes('aria-labelledby="shortcuts-title"') && html.includes('aria-labelledby="cli-title"'));
assert.ok(css.includes(".cli-head") && css.includes(".cli-row") && css.includes(".cli-command"));
assert.ok(css.includes(".features-tabs") && css.includes(".feature-card"));
assert.match(independentDoc, /The CLI tab lists the checkout commands/);
assert.match(parityDoc, /CLI tab for the checkout/);
const railFeatures = html.slice(html.indexOf('id="rail-shortcuts"'), html.indexOf('id="rail-about"'));
assert.ok(railFeatures.includes('aria-label="Features"') && railFeatures.includes('data-label="Features"') && railFeatures.includes('title="Features"'));
assert.ok(railFeatures.includes(">Features</span>") && railFeatures.includes('viewBox="0 0 24 24"') && railFeatures.includes("M7 16h10"));
assert.ok(html.includes('id="features-tabs"') && html.includes('id="features-tab-catalog"') && html.includes('id="features-tab-shortcuts"') && html.includes('id="features-tab-cli"'));
assert.ok(html.includes('id="features-title"') && html.includes('id="features-catalog"') && html.includes('id="features-empty"') && html.includes("No features listed"));
const activeHtml = html.replace(/<!--[^]*?-->/g, "");
const manifestMatch = activeHtml.match(/<script\s+type="application\/json"\s+id="renderer-script-manifest">([\s\S]*?)<\/script>/);
assert.ok(manifestMatch, "renderer/index.html must define #renderer-script-manifest");
const windowScriptsLoaderAt = activeHtml.indexOf('<script src="./window-scripts.js"></script>');
assert.ok(windowScriptsLoaderAt > manifestMatch.index, "window-scripts.js must follow #renderer-script-manifest");
const scriptManifest = JSON.parse(manifestMatch[1]);
const windowScripts = require("../renderer/window-scripts.js");
assert.ok(Array.isArray(scriptManifest.scripts) && scriptManifest.scripts.length > 0, "renderer script manifest must list scripts");
const seenScriptSrcs = new Set();
for (const entry of scriptManifest.scripts) {
  assert.ok(entry && typeof entry.src === "string" && entry.src.endsWith(".js"), `Invalid manifest script entry: ${JSON.stringify(entry)}`);
  assert.ok(!seenScriptSrcs.has(entry.src), `Duplicate manifest script entry: ${entry.src}`);
  seenScriptSrcs.add(entry.src);
  assert.ok(fs.existsSync(path.resolve(root, "renderer", entry.src)), `Missing manifest script file: ${entry.src}`);
  if (entry.roles !== undefined) {
    assert.ok(Array.isArray(entry.roles), `Invalid roles array for ${entry.src}`);
    for (const role of entry.roles) assert.ok(windowScripts.SUBWINDOW_ROLES.has(role), `Unexpected role ${role} for ${entry.src}`);
  }
}
const mainScripts = windowScripts.scriptsForRole("main", scriptManifest);
const readerScripts = windowScripts.scriptsForRole("reader", scriptManifest);
const composeScripts = windowScripts.scriptsForRole("compose", scriptManifest);
const translateScripts = windowScripts.scriptsForRole("translate", scriptManifest);
for (const roleList of [mainScripts, readerScripts, composeScripts, translateScripts]) {
  assert.strictEqual(roleList[roleList.length - 1], "./app.js", "Each window role must load ./app.js last");
}
const catalogScript = mainScripts.indexOf("./features-catalog.js");
const appScript = mainScripts.indexOf("./app.js");
const mailSanitizerScript = mainScripts.indexOf("./mail-html-sanitizer.js");
const composeFormatScript = mainScripts.indexOf("./compose-format.js");
assert.ok(mailSanitizerScript >= 0 && mailSanitizerScript < composeFormatScript && composeFormatScript < appScript,
  "The renderer loads the sanitizer and Compose body format before boot");
assert.ok(catalogScript >= 0 && appScript >= 0 && catalogScript < appScript,
  "Features catalog and app scripts must both be present, with the catalog first");
const composeAttachmentsScript = mainScripts.indexOf("./compose-attachments.js");
assert.ok(composeAttachmentsScript >= 0 && appScript >= 0 && composeAttachmentsScript < appScript,
  "Compose attachments and app scripts must both be present, with compose attachments first");
assert.ok(mainScripts.indexOf("./motion.bundle.js") >= 0 && mainScripts.indexOf("./motion.bundle.js") < appScript,
  "Main window must load ./motion.bundle.js before ./app.js");
assert.ok(composeScripts.includes("./mail-html-sanitizer.js")
  && composeScripts.indexOf("./mail-html-sanitizer.js") < composeScripts.indexOf("./compose-format.js")
  && composeScripts.indexOf("./compose-format.js") < composeScripts.indexOf("./app.js")
  && composeScripts.includes("./compose-attachments.js")
  && composeScripts.includes("./compose-recipient-paste.js")
  && composeScripts.includes("./compose-recipient-move.js")
  && composeScripts.includes("./compose-translation.js"),
  "Compose role must keep compose and sanitizer scripts before app.js");
assert.ok(readerScripts.includes("./mail-html-sanitizer.js")
  && readerScripts.includes("./reader-attachment-save-list.js")
  && readerScripts.includes("./reader-find.js")
  && readerScripts.includes("./reader-links.js")
  && readerScripts.includes("./spam-block.js"),
  "Reader role must keep reader, attachment, and spam-block scripts before app.js");
assert.ok(!readerScripts.includes("./compose-recipient-paste.js"), "Reader role must skip compose-only ./compose-recipient-paste.js");
assert.ok(!readerScripts.includes("./compose-recipient-move.js"), "Reader role must skip compose-only ./compose-recipient-move.js");
assert.ok(!composeScripts.includes("./spam-block.js"), "Compose role must skip ./spam-block.js");
assert.ok(!translateScripts.includes("./compose-recipient-paste.js"), "Translate role must skip compose-only ./compose-recipient-paste.js");
assert.ok(!translateScripts.includes("./compose-recipient-move.js"), "Translate role must skip compose-only ./compose-recipient-move.js");
assert.ok(
  readerScripts.includes("./timeline.js")
  && readerScripts.includes("./forward-originals.js")
  && readerScripts.includes("./sent-followup.js")
  && readerScripts.indexOf("./eml-export.js") >= 0
  && readerScripts.indexOf("./eml-export.js") < readerScripts.indexOf("./app.js"),
  "Reader role must load timeline, forward-originals, sent-followup and EML export scripts before app.js",
);
for (const readerOnly of ["./timeline.js", "./forward-originals.js", "./sent-followup.js", "./eml-export.js"]) {
  assert.ok(!composeScripts.includes(readerOnly), `Compose role must skip ${readerOnly}`);
}
for (const mainOnly of ["./features-catalog.js", "../shared/changelog.js", "./chatgpt-settings.js", "./motion.bundle.js", "./calendar-overlaps.js", "./calendar-search.js", "./selection-digest.js"]) {
  assert.ok(!readerScripts.includes(mainOnly), `Reader role must skip main-only script ${mainOnly}`);
  assert.ok(!composeScripts.includes(mainOnly), `Compose role must skip main-only script ${mainOnly}`);
}
assert.ok(
  mainScripts.indexOf("./selection-digest.js") >= 0
  && mainScripts.indexOf("./selection-digest.js") < mainScripts.indexOf("./app.js"),
  "Main role must load ./selection-digest.js before ./app.js",
);
assert.deepStrictEqual(translateScripts, ["../shared/translate-lang.js", "./app.js"], "Translate role must load translate-lang and ./app.js beyond the role/loader scripts");
assert.strictEqual(windowScripts.detectWindowRole({ documentElement: { dataset: { window: "reader" } } }, null), "reader");
assert.strictEqual(windowScripts.detectWindowRole({ documentElement: { dataset: {} } }, { location: { search: "?role=compose" } }), "compose");
assert.strictEqual(windowScripts.detectWindowRole({ documentElement: { dataset: {} } }, { location: { search: "?role=unknown" } }), "main");
const featureCatalog = require("../renderer/features-catalog.js");
const featureSeed = readExpectedFeatures();
assert.deepStrictEqual(featureCatalog.items.map((row) => [row.id, row.title, row.category, row.blurb]), featureSeed);
const featureUi = loadFunctions(appJs, ["normalizeFeatureCatalog", "groupFeatureCatalog"]);
assert.deepStrictEqual(featureUi.normalizeFeatureCatalog(null), []);
assert.deepStrictEqual(featureUi.normalizeFeatureCatalog(4), []);
assert.deepStrictEqual(featureUi.normalizeFeatureCatalog({ items: [] }), []);
assert.deepStrictEqual(featureUi.normalizeFeatureCatalog([
  null,
  1,
  [],
  { id: "Bad Id", title: "Nope", blurb: "x" },
  { id: "ok-row", title: "  Kept  ", blurb: 12, category: "  Mail  " },
  { id: "ok-row", title: "Second", blurb: "nope" },
  { id: "blank", title: "   ", blurb: "x" },
  { id: "plain", title: "Plain" },
]), [
  { id: "ok-row", title: "Kept", blurb: "", category: "Mail" },
  { id: "plain", title: "Plain", blurb: "", category: "" },
]);
assert.deepStrictEqual(featureUi.groupFeatureCatalog([
  { id: "b", title: "B", blurb: "", category: "Beta" },
  { id: "a", title: "A", blurb: "", category: "Alpha" },
  { id: "b2", title: "B2", blurb: "", category: "Beta" },
]).map((group) => [group.heading, group.items.map((row) => row.id)]), [["Beta", ["b", "b2"]], ["Alpha", ["a"]]]);
assert.deepStrictEqual(featureUi.groupFeatureCatalog([
  { id: "m", title: "M", blurb: "", category: "Mail" },
  { id: "x", title: "X", blurb: "", category: "" },
]).map((group) => [group.heading, group.items.map((row) => row.id)]), [["Mail", ["m"]], ["Other", ["x"]]]);
assert.deepStrictEqual(featureUi.groupFeatureCatalog([
  { id: "o", title: "O", blurb: "", category: "Other" },
  { id: "m", title: "M", blurb: "", category: "Mail" },
  { id: "u", title: "U", blurb: "", category: "" },
]).map((group) => [group.heading, group.items.map((row) => row.id)]), [["Mail", ["m"]], ["Other", ["o", "u"]]]);
assert.deepStrictEqual(featureUi.groupFeatureCatalog([
  { id: "a", title: "A", blurb: "", category: "" },
  { id: "b", title: "B", blurb: "", category: "" },
]), [{ heading: "", items: [
  { id: "a", title: "A", blurb: "", category: "" },
  { id: "b", title: "B", blurb: "", category: "" },
] }]);
assert.deepStrictEqual(featureUi.groupFeatureCatalog(null), []);
assert.deepStrictEqual(featureUi.normalizeFeatureCatalog([null, { title: "missing" }, { id: "ok", title: "Ok", extra: true }]), [
  { id: "ok", title: "Ok", blurb: "", category: "" },
]);
const openMail = { view: "mail", mailOpen: true, typing: false, dialog: false, menu: false, textSelected: false, topDialog: "" };
assert.strictEqual(shortcuts.mailShortcut({ key: "Delete" }, openMail), "delete");
assert.strictEqual(shortcuts.mailShortcut({ key: "Backspace" }, openMail), "delete");
assert.strictEqual(shortcuts.mailShortcut({ key: "Delete" }, { ...openMail, mailOpen: false, deleteAvailable: true }), "delete");
assert.strictEqual(shortcuts.mailShortcut({ key: "Delete" }, { ...openMail, deleteAvailable: false }), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "r" }, { ...openMail, mailOpen: false, deleteAvailable: true }), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "Backspace" }, { ...openMail, typing: true }), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "Delete" }, { ...openMail, dialog: true }), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "Backspace" }, { ...openMail, textSelected: true }), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "Delete", metaKey: true }, openMail), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "r" }, openMail), "reply");
assert.strictEqual(shortcuts.mailShortcut({ key: "R" }, openMail), "reply");
assert.strictEqual(shortcuts.mailShortcut({ key: "a" }, openMail), "reply-all");
assert.strictEqual(shortcuts.mailShortcut({ key: "f" }, openMail), "forward");
assert.strictEqual(shortcuts.mailShortcut({ key: "r", metaKey: true }, openMail), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "r", ctrlKey: true }, openMail), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "R", ctrlKey: true, shiftKey: true }, openMail), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "r", shiftKey: true }, openMail), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "r" }, { ...openMail, typing: true }), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "r" }, { ...openMail, mailOpen: false }), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "f" }, { ...openMail, view: "features" }), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "f", metaKey: true, shiftKey: true }, openMail), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "n", metaKey: true }, { ...openMail, typing: true }), "new-mail");
assert.strictEqual(shortcuts.mailShortcut({ key: "n", ctrlKey: true }, openMail), "new-mail");
assert.strictEqual(shortcuts.mailShortcut({ key: "n", ctrlKey: true, shiftKey: true }, openMail), "");
assert.strictEqual(shortcuts.mailShortcut({ key: ",", metaKey: true }, { typing: true }), "settings");
assert.strictEqual(shortcuts.mailShortcut({ key: ",", ctrlKey: true }, {}), "settings");
assert.strictEqual(shortcuts.mailShortcut({ key: "Enter", metaKey: true }, { topDialog: "compose" }), "send");
assert.strictEqual(shortcuts.mailShortcut({ key: "Enter", ctrlKey: true }, { topDialog: "compose", typing: true }), "send");
assert.strictEqual(shortcuts.mailShortcut({ key: "Enter", metaKey: true }, { topDialog: "" }), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "Enter", metaKey: true }, { topDialog: "compose-preview" }), "send-confirm");
assert.strictEqual(shortcuts.mailShortcut({ key: "s", metaKey: true }, { topDialog: "compose", typing: true }), "save-draft");
assert.strictEqual(shortcuts.mailShortcut({ key: "s", ctrlKey: true }, { topDialog: "settings", typing: true }), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "s", metaKey: true }, { typing: true }), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "f", metaKey: true }, openMail), "search");
assert.strictEqual(shortcuts.mailShortcut({ key: "f", ctrlKey: true }, { ...openMail, typing: true }), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "f", ctrlKey: true }, { ...openMail, dialog: true }), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "/" }, openMail), "search");
assert.strictEqual(shortcuts.mailShortcut({ key: "/" }, { ...openMail, typing: true }), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "/" }, { ...openMail, dialog: true }), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "Escape" }, openMail), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "=", metaKey: true }, openMail), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "+", metaKey: true }, openMail), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "-", ctrlKey: true }, openMail), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "0", metaKey: true }, openMail), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "r", repeat: true }, openMail), "");
assert.strictEqual(shortcuts.mailShortcut({ key: "a", metaKey: true }, openMail), "");
assert.ok(appJs.includes('readerButton("trash", readerDeleteLabel(), () => deleteFromReader(current()))'));
assert.strictEqual(selection.modifierBlocksDrag(null), false);
assert.strictEqual(selection.modifierBlocksDrag({}), false);
assert.strictEqual(selection.modifierBlocksDrag({ altKey: true }), false);
assert.strictEqual(selection.modifierBlocksDrag({ shiftKey: true }), true);
assert.strictEqual(selection.modifierBlocksDrag({ metaKey: true }), true);
assert.strictEqual(selection.modifierBlocksDrag({ ctrlKey: true }), true);
assert.ok(functionSource(appJs, "onMessageDragStart").includes("modifierBlocksDrag"));
assert.ok(functionSource(appJs, "onMessageDragStart").includes("is-mail-drag"));
assert.ok(functionSource(appJs, "onMessageDragStart").includes("setOffsetDragGhost"));
assert.ok(functionSource(appJs, "listClickSelection").includes("return { ids: [], anchor: id }"));
assert.ok(functionSource(appJs, "paintSelectionBar").includes("has-selection"));
const hotspot = extractFunction(appJs, "dragGhostHotspot")();
assert.ok(hotspot.y < hotspot.offset && hotspot.offset >= 28);
assert.ok(appJs.includes("application/x-morrow-folder"));
assert.ok(functionSource(appJs, "onFolderDrop").includes("dropFolderNest"));
assert.ok(functionSource(appJs, "onFolderDrop").includes("dropOrganized"));
assert.ok(functionSource(appJs, "onFolderDrop").includes("applyBulkMove"));
const pageBusy = functionSource(appJs, "setPageBusy");
assert.ok(pageBusy.includes("page-busy") && pageBusy.includes("aria-busy"));
assert.ok(!pageBusy.includes("document.body") && !pageBusy.includes("showModal"));
assert.ok(functionSource(appJs, "setAgentBusy").includes("syncAgentPageBusy"));
assert.ok(functionSource(appJs, "loadAgent").includes("agentLoadOverlay"));
assert.ok(css.includes(".drag-ghost") && css.includes(".folder-root") && css.includes(".page-busy"));
assert.ok(css.includes("#agent-panel.primary-space") && css.includes("position: relative"));
assert.ok(css.includes(".body-pending") && appJs.includes("Loading message") && functionSource(appJs, "openMessage").includes("bodyComplete"));
assert.ok(functionSource(appJs, "showAgentTab").includes("agentPane") && css.includes('[data-agent-pane="conversation"]'));
assert.ok(functionSource(appJs, "onMessagePointerDown").includes("modifierBlocksDrag"));
assert.ok(functionSource(appJs, "clearMailDragChrome").includes("is-mail-drag"));
const dragRows = [
  { id: "m1", accountId: "a1", folderId: "INBOX" },
  { id: "m2", accountId: "a1", folderId: "INBOX" },
];
const dragged = selection.selectionDragPayload(dragRows);
assert.strictEqual(dragged.id, "m1");
assert.deepStrictEqual(dragged.messages.map((row) => row.id), ["m1", "m2"]);
assert.deepStrictEqual(
  selection.dragMessagesFrom(JSON.stringify(dragged), null).map((row) => row.id),
  ["m1", "m2"],
);
assert.deepStrictEqual(selection.dragMessagesFrom("", dragged).map((row) => row.id), ["m1", "m2"]);
const moveTarget = { kind: "imap", id: "Notes", accountId: "a1" };
const singleMove = selection.organizeDrop(moveTarget, dragRows[0]);
const bulkMove = selection.bulkMoveCalls(dragRows, moveTarget);
assert.strictEqual(bulkMove.length, 1);
assert.strictEqual(bulkMove[0].channel, singleMove.channel);
assert.strictEqual(bulkMove[0].channel, "mail:moveToFolder");
assert.strictEqual(bulkMove[0].params.targetFolderId, singleMove.params.targetFolderId);
assert.deepStrictEqual(bulkMove[0].params.items.map((item) => item.emailId), ["m1", "m2"]);
assert.deepStrictEqual(bulkMove[0].params.items[0].folderId, singleMove.params.folderId);
const oneMove = selection.bulkMoveCalls([dragRows[0]], moveTarget);
assert.deepStrictEqual(oneMove[0].params, singleMove.params);
assert.strictEqual(oneMove[0].channel, "mail:moveToFolder");
const skippedSame = selection.bulkMoveCalls([
  dragRows[0],
  { id: "m2", accountId: "a1", folderId: "Notes" },
], moveTarget);
assert.deepStrictEqual(skippedSame[0].params, singleMove.params);
assert.strictEqual(selection.bulkMoveFailure([], moveTarget), "Choose a message first.");
assert.strictEqual(selection.bulkMoveCalls(dragRows, moveTarget).length > 0 ? selection.bulkMoveFailure(dragRows, moveTarget) : "x", "");
const cancelledMove = selection.confirmedCalls("move", { ok: false, name: "" }, bulkMove, {});
assert.deepStrictEqual(cancelledMove, []);
const acceptedMove = selection.confirmedCalls("move", { ok: true, name: "" }, bulkMove, {});
assert.strictEqual(acceptedMove.length, 1);
assert.strictEqual(acceptedMove[0].channel, "mail:moveToFolder");
const moveCopyBulk = selection.bulkConfirmCopy("move", 2, { target: "Notes" });
assert.strictEqual(moveCopyBulk.confirm, "Move");
assert.strictEqual(moveCopyBulk.cancel, "Cancel");
assert.match(moveCopyBulk.body, /2/);
assert.match(moveCopyBulk.body, /Notes/);
const archiveCalls = selection.bulkRemovalCalls(dragRows, "archive", false);
assert.strictEqual(archiveCalls[0].channel, "mail:archiveBatch");
assert.deepStrictEqual(archiveCalls[0].params.items.map((item) => item.emailId), ["m1", "m2"]);
assert.deepStrictEqual(selection.confirmedCalls("archive", { ok: false, name: "" }, archiveCalls, {}), []);
assert.strictEqual(selection.confirmedCalls("archive", { ok: true, name: "" }, archiveCalls, {}).length, 1);
const trashCopy = selection.bulkConfirmCopy("trash", 2, {});
assert.match(trashCopy.body, /2/);
assert.match(trashCopy.body, /Trash/);
const alone = selection.bulkRemovalCalls([dragRows[0]], "trash", false);
assert.strictEqual(alone[0].channel, "mail:delete");
assert.strictEqual(alone[0].params.emailId, "m1");
const threaded = selection.bulkRemovalCalls([
  { id: "m1", accountId: "a1", threadId: "t1", members: [{ id: "m1" }, { id: "m9" }] },
  { id: "m2", accountId: "a1", threadId: "t1", members: [{ id: "m2" }, { id: "m9" }] },
], "archive", true);
assert.strictEqual(threaded.length, 1);
assert.strictEqual(threaded[0].channel, "mail:threadArchive");
assert.strictEqual(threaded[0].params.threadId, "t1");
const selectionState = {
  prefs: { conversation: true },
  emails: [
    { id: "account-one-mail", accountId: "a1", threadId: "shared-thread" },
    { id: "account-two-mail", accountId: "a2", threadId: "shared-thread" },
  ],
  email: { id: "account-two-mail", accountId: "a2", threadId: "shared-thread" },
  thread: [{ id: "another-account-two-mail", accountId: "a2", threadId: "shared-thread" }],
};
const selectionMembers = new Function("state", `${functionSource(appJs, "withSelectionMembers")}; return withSelectionMembers;`)(selectionState);
const crossAccountRemoval = selection.bulkRemovalCalls([selectionMembers(selectionState.emails[0])], "trash", true);
assert.strictEqual(crossAccountRemoval[0].channel, "mail:delete", "a thread in another mailbox must not expand the selection");
selectionState.emails.push({ id: "another-account-one-mail", accountId: "a1", threadId: "shared-thread" });
assert.strictEqual(selection.bulkRemovalCalls([selectionMembers(selectionState.emails[0])], "trash", true)[0].channel, "mail:threadTrash");
const messageUnit = selection.conversationRemoval(
  { id: "m1", threadId: "t1" },
  false,
  [{ id: "m1" }, { id: "m9" }],
);
assert.strictEqual(messageUnit.unit, "message");
assert.strictEqual(messageUnit.channelArchive, "mail:archive");
assert.strictEqual(messageUnit.channelTrash, "mail:delete");
const threadUnit = selection.conversationRemoval(
  { id: "m1", threadId: "t1" },
  true,
  [{ id: "m1" }, { id: "m9" }],
);
assert.strictEqual(threadUnit.unit, "thread");
assert.strictEqual(threadUnit.channelTrash, "mail:threadTrash");
const loneThread = selection.conversationRemoval({ id: "m1", threadId: "t1" }, true, [{ id: "m1" }]);
assert.strictEqual(loneThread.unit, "message");
const readCalls = selection.bulkFlagCalls(dragRows, "read");
assert.strictEqual(readCalls[0].channel, "mail:markReadBatch");
assert.strictEqual(readCalls[0].params.isRead, true);
assert.strictEqual(selection.bulkFlagCalls(dragRows, "unread")[0].params.isRead, false);
assert.strictEqual(selection.bulkFlagCalls(dragRows, "star")[0].channel, "mail:toggleStarBatch");
assert.strictEqual(selection.bulkFlagCalls(dragRows, "star")[0].params.isStarred, true);
const labelCalls = selection.bulkLabelCalls(dragRows, "Label_9", "add");
assert.strictEqual(labelCalls.length, 2);
assert.strictEqual(labelCalls[0].channel, "mail:modifyMessageLabels");
assert.deepStrictEqual(labelCalls[0].params.addLabelIds, ["Label_9"]);
assert.deepStrictEqual(labelCalls[0].params.removeLabelIds, []);
assert.deepStrictEqual(selection.bulkLabelCalls(dragRows, "Label_9", "remove")[0].params.removeLabelIds, ["Label_9"]);
assert.strictEqual(selection.bulkNeedsConfirm("add-label", {}), false);
assert.strictEqual(selection.confirmedCalls("add-label", { ok: false }, labelCalls, {}).length, 2);
assert.strictEqual(selection.bulkNeedsConfirm("remove-label", { removesFromView: false }), false);
assert.strictEqual(selection.bulkNeedsConfirm("remove-label", { removesFromView: true }), true);
assert.deepStrictEqual(
  selection.confirmedCalls("remove-label", { ok: false, name: "" }, labelCalls, { removesFromView: true }),
  [],
);
assert.strictEqual(selection.labelRemovesFromView("Label_9", "Label_9"), true);
assert.strictEqual(selection.labelRemovesFromView("INBOX", "Label_9"), false);
const removeCopy = selection.bulkConfirmCopy("remove-label", 2, { label: "Travel" });
assert.match(removeCopy.body, /2/);
assert.match(removeCopy.body, /Travel/);
assert.strictEqual(selection.bulkDropAction({ kind: "gmail", id: "Label_9" }), "add-label");
assert.strictEqual(selection.bulkDropAction({ kind: "imap", id: "Notes" }), "move");
assert.strictEqual(selection.bulkDropAction({ kind: "outlook", id: "folder-1" }), "move");
const gmailDrop = selection.bulkMoveCalls(dragRows, { kind: "gmail", id: "Label_9", api: true });
assert.strictEqual(gmailDrop.length, 2);
assert.strictEqual(gmailDrop[0].channel, "mail:modifyMessageLabels");
assert.deepStrictEqual(gmailDrop[0].params, selection.organizeDrop({ kind: "gmail", id: "Label_9", api: true }, dragRows[0]).params);
assert.strictEqual(selection.bulkBlockedByPause({ state: "paused", accountId: "other" }, "a1"), false);
assert.strictEqual(selection.bulkBlockedByPause({ state: "paused", accountId: "a1" }, "a1"), true);
assert.strictEqual(selection.selectionPaused({ state: "paused" }, dragRows), true);
assert.strictEqual(selection.selectionPaused({ state: "syncing", accountId: "a1" }, dragRows), false);
let outcome = selection.collectBulkOutcome(null, { opIds: ["op-1"] }, null);
assert.deepStrictEqual(outcome.opIds, ["op-1"]);
assert.strictEqual(outcome.paused, false);
outcome = selection.collectBulkOutcome(outcome, null, new Error("Paused for rate limit"));
assert.strictEqual(outcome.paused, true);
assert.strictEqual(outcome.error, "Paused for rate limit");
assert.deepStrictEqual(outcome.opIds, ["op-1"]);
assert.strictEqual(selection.callCount(bulkMove), 2);
assert.strictEqual(selection.callCount(oneMove), 1);
assert.ok(html.includes('id="selection-bar"'));
assert.ok(html.includes('id="select-visible"'));
assert.ok(appJs.includes("mail:archiveBatch"));
assert.ok(appJs.includes("mail:deleteBatch"));
assert.ok(appJs.includes("mail:markReadBatch"));
assert.ok(appJs.includes("mail:toggleStarBatch"));
assert.ok(preload.includes("mail:archiveBatch"));
assert.ok(preload.includes("mail:deleteBatch"));
assert.ok(preload.includes("mail:markReadBatch"));
assert.ok(preload.includes("mail:toggleStarBatch"));
const starUi = loadFunctions(appJs, [
  "filteredEmails",
  "isVirtualMailbox",
  "storableFolders",
  "visibleList",
  "messageDragPayload",
  "providerCopy",
  "organizeDrop",
]);
assert.strictEqual(starUi.isVirtualMailbox({ type: "virtual" }), true);
assert.strictEqual(starUi.isVirtualMailbox("INBOX"), false);
assert.strictEqual(starUi.isVirtualMailbox({ id: "INBOX", wellKnownName: "inbox" }), false);
assert.deepStrictEqual(starUi.storableFolders([
  { id: "INBOX", name: "Inbox" },
  { id: "starred-view", name: "Starred", type: "virtual" },
]).map((folder) => folder.id), ["INBOX"]);
const starRows = [
  { id: "a", subject: "Hello", from: "Ada", snippet: "x", isStarred: true, unread: true },
  { id: "b", subject: "Other", from: "Bea", snippet: "y", isStarred: false, unread: false },
];
assert.deepStrictEqual(starUi.visibleList(starRows, "", { id: "INBOX" }).map((row) => row.id), ["a", "b"]);
assert.deepStrictEqual(starUi.visibleList(starRows, "", { view: { flagged: true } }).map((row) => row.id), ["a"]);
assert.deepStrictEqual(starUi.visibleList(starRows, "other", { view: { flagged: true } }), []);
assert.deepStrictEqual(starUi.visibleList(starRows, "", { view: { unread: true } }).map((row) => row.id), ["a"]);
assert.ok(functionSource(appJs, "renderList").includes("shownEmails()"));
const refusedStarDrop = starUi.organizeDrop(
  {
    kind: "virtual",
    id: "starred-view",
    accountId: "a1",
    dropCopy: "Starred is a filter. Use the star control to flag a message.",
  },
  { id: "m1", accountId: "a1", folderId: "INBOX" },
);
assert.strictEqual(refusedStarDrop.ok, false);
assert.strictEqual(refusedStarDrop.reason, "virtual");
assert.match(refusedStarDrop.message, /Starred is a filter/);
const toggleStarSource = functionSource(appJs, "toggleStar");
assert.ok(toggleStarSource.indexOf("paintStars") < toggleStarSource.indexOf("await call"));
assert.ok(toggleStarSource.includes("paintStars([email], previous, focus)"));
assert.ok(!appJs.includes("__morrow_starred__"));
assert.ok(!appJs.includes("__morrow_unread__"));
assert.ok(appJs.includes("starIcon(starredOn)"));
assert.ok(appJs.includes("Still finishing the last change."));
assert.ok(css.includes("--star:"));
assert.ok(css.includes('#reader .reader-actions button[data-action="star"].is-starred'));
assert.ok(css.includes(".row-check"));
assert.ok(css.includes("#messages.has-selection .row-check"));
assert.ok(css.includes("body.is-mail-drag"));
assert.ok(css.includes("cursor: grabbing"));
assert.ok(!/button\.message\[draggable="true"\]\s*\{[^}]*cursor:\s*grab/.test(css));
assert.ok(css.includes(".selection-bar"));
assert.ok(!parity.includes("Multi-select stays a follow-up"));
assert.ok(!parity.includes("Multi-select is a follow-up"));
assert.ok(parity.includes("Select all"));
assert.ok(parity.includes("mail:threadArchive"));
assert.ok(!independentDoc.includes("Multi-select is not in this slice"));
assert.ok(appJs.includes('confirmRelocation("mail:moveToFolder"'));
assert.ok(appJs.includes('confirmRelocation("mail:moveProviderMessage"'));
assert.ok(appJs.includes('confirmsBefore("mail:renameProviderFolder")'));
assert.ok(appJs.includes('confirmsBefore("mail:deleteProviderFolder")'));
assert.ok(appJs.includes('confirmsBefore("mail:moveProviderFolder")') || appJs.includes('channel === "mail:moveProviderFolder"'));
assert.ok(appJs.includes("moveRequestAfterConfirm"));
assert.ok(appJs.includes("Move…"));
assert.ok(html.includes('id="move-picker"'));
assert.ok(html.includes('id="move-picker-filter"'));
assert.ok(html.includes('id="label-picker"'));
assert.ok(html.includes('id="label-picker-filter"'));
assert.ok(html.includes('placeholder="Filter labels"'));
assert.ok(css.includes("#label-picker-list"));
assert.ok(css.includes(".reader-actions .translate"));
assert.ok(css.includes(".reader-star-group"));
assert.ok(css.includes("#move-picker-tree"));
assert.ok(css.includes(".move-node"));
assert.ok(!appJs.includes('confirmsBefore("mail:modifyMessageLabels")'));
assert.ok(!appJs.includes("state.providerRename"));
assert.ok(!appJs.includes('rename.textContent = "Rename"'));
assert.ok(appJs.includes("openFolderMenu"));
assert.ok(appJs.includes("focusProviderCreate"));
assert.ok(html.includes('id="confirm"'));
assert.ok(html.includes('id="confirm-ok">Confirm'));
assert.ok(html.includes('id="confirm-cancel">Cancel'));
assert.ok(css.includes("#confirm-body"));
assert.strictEqual(
  providerUi.providerCopy("scope_missing", "gmail"),
  "Gmail labels need the gmail.modify grant. This mailbox stays on IMAP until then.",
);
assert.strictEqual(
  providerUi.providerCopy("scope_missing", "outlook"),
  "Outlook folders need the Mail.ReadWrite grant. This mailbox stays on IMAP until then.",
);
assert.strictEqual(
  providerUi.providerCopy("password_account", "gmail"),
  "This mailbox uses a password. Grant the provider API to manage labels, or keep using IMAP folders.",
);
assert.strictEqual(providerUi.showOrganizeGrant("scope_missing"), true);
assert.strictEqual(providerUi.showOrganizeGrant("password_account"), true);
assert.strictEqual(providerUi.showOrganizeGrant("oauth_not_ready"), false);
assert.strictEqual(providerUi.showOrganizeGrant("imap_only"), false);
assert.deepStrictEqual(
  providerUi.grantApiOutcome({ api: true }, "Mail API connected.", "fallback"),
  { ok: true, message: "Mail API connected." },
);
assert.deepStrictEqual(
  providerUi.grantApiOutcome(
    { api: false, message: "Microsoft did not return the Mail.ReadWrite grant. This mailbox stays on IMAP until then." },
    "Mail API connected.",
    "fallback",
  ),
  {
    ok: false,
    message: "Microsoft did not return the Mail.ReadWrite grant. This mailbox stays on IMAP until then.",
  },
);
assert.strictEqual(
  providerUi.grantApiOutcome({ api: false }, "Mail API connected.", providerUi.providerCopy("scope_missing", "outlook")).ok,
  false,
);
assert.match(
  providerUi.grantApiOutcome({ api: false }, "Mail API connected.", providerUi.providerCopy("scope_missing", "outlook")).message,
  /Mail\.ReadWrite/,
);
const needsAuth = providerUi.calendarView({ api: false, reason: "needs_auth" });
assert.strictEqual(needsAuth.showGrid, false);
assert.strictEqual(needsAuth.showForm, false);
assert.strictEqual(needsAuth.error, false);
assert.deepStrictEqual(needsAuth.events, []);
assert.strictEqual(providerUi.calendarView({
  api: false,
  reason: "error",
  message: "Outlook did not return events.",
}).status, "Outlook did not return events.");
assert.strictEqual(providerUi.calendarView({ api: false, reason: "error" }).error, true);
assert.strictEqual(providerUi.calendarView({ api: false, reason: "no_account" }).showGrid, false);
assert.strictEqual(
  needsAuth.status,
  "Enable calendar and mailbox features. Google requests Calendar separately from mail; Microsoft connects mail first, then checks feature permissions for the same account.",
);
assert.strictEqual(providerUi.calendarCopy("oauth_not_ready"), "Google sign-in is unavailable in this installation, so calendar stays offline. Review Google OAuth status in Settings → Accounts; personal client import is optional.");
assert.strictEqual(providerUi.providerCopy("oauth_not_ready", "gmail"), "Google sign-in is unavailable in this installation, so Gmail labels stay on IMAP. Review Google OAuth status in Settings → Accounts; personal client import is optional.");
assert.strictEqual(providerUi.calendarCopy("no_account"), "Connect a Google or Microsoft mailbox. Calendar does not keep events of its own.");
assert.strictEqual(
  providerUi.calendarCopy("needs_auth", "ada@example.com"),
  "Enable calendar and mailbox features for ada@example.com. Google requests Calendar separately from mail; Microsoft connects mail first, then checks feature permissions for the same account.",
);
assert.deepStrictEqual(providerUi.calendarConnection(null, null), {
  connected: false,
  canGrant: false,
  reason: "Connect a Google or Microsoft mailbox first.",
  label: "Enable mailbox features",
});
assert.deepStrictEqual(providerUi.calendarConnection({
  accounts: [{ id: "a", calendar: true }],
}, { id: "a", platform: "imap", profile: "outlook" }, null), {
  connected: true,
  canGrant: true,
  reason: "",
  label: "Refresh calendar",
});
assert.strictEqual(providerUi.calendarConnection({
  accounts: [{ id: "a", calendar: false, calendarReason: "needs_auth" }],
}, { id: "a", platform: "imap", profile: "outlook" }).label, "Enable mailbox features");
assert.strictEqual(providerUi.calendarConnection(null, {
  id: "a",
  platform: "imap",
  profile: "gmail",
}, { api: true }).connected, true);
assert.strictEqual(providerUi.calendarConnection({ google: false }, {
  id: "a",
  platform: "imap",
  imapSmtpProfile: "gmail",
}, { api: true }).canGrant, false);
assert.strictEqual(providerUi.calendarView({
  api: true,
  calendars: [],
  events: [{ id: "fake", start: "2026-10-01", title: "Team sync" }],
}).status, "No calendars on this account.");
assert.strictEqual(providerUi.calendarView({
  api: true,
  calendars: [],
  events: [{ id: "fake", start: "2026-10-01" }],
}).showGrid, false);
const emptyMonth = providerUi.calendarView({
  api: true,
  calendars: [{ id: "cal-1", name: "Ada" }],
  events: [{ title: "Sample meeting", start: "2026-10-02" }],
});
assert.strictEqual(emptyMonth.showGrid, true);
assert.strictEqual(emptyMonth.showForm, true);
assert.strictEqual(emptyMonth.status, "No events this month.");
assert.deepStrictEqual(emptyMonth.events, []);
const partialMonth = providerUi.calendarView({
  api: true,
  truncated: true,
  calendars: [{ id: "cal-1" }],
  events: [{ id: "evt", start: "2026-10-02T15:00:00Z", title: "Design review" }],
});
assert.strictEqual(partialMonth.events.length, 1);
assert.strictEqual(partialMonth.events[0].id, "evt");
assert.ok(partialMonth.status.includes("The provider returned a partial list."));
const october = providerUi.monthRange(2026, 9);
assert.strictEqual(october.label.includes("2026"), true);
assert.strictEqual(october.timeMin, new Date(2026, 9, 1).toISOString());
assert.strictEqual(october.timeMax, new Date(2026, 10, 1).toISOString());
const cells = providerUi.monthCells(2026, 9);
assert.strictEqual(cells.length, 35);
assert.strictEqual(cells[3], 0);
assert.strictEqual(cells[4], 1);
assert.strictEqual(cells[34], 31);
assert.strictEqual(providerUi.eventDay({ start: "2026-10-03", allDay: true }), "2026-10-03");
assert.strictEqual(providerUi.eventDay({ start: "" }), "");
const midday = new Date(2026, 9, 5, 15, 0, 0);
assert.strictEqual(providerUi.eventDay({ start: midday.toISOString() }), providerUi.dayKey(2026, 9, 5));
assert.deepStrictEqual(providerUi.eventsOnDay([
  { id: "a", start: "2026-10-03", allDay: true },
  { id: "b", start: "2026-10-04", allDay: true },
], "2026-10-03").map((event) => event.id), ["a"]);
assert.deepStrictEqual(providerUi.eventsOnDay([
  { id: "span", start: "2026-10-03", end: "2026-10-05", allDay: true },
], "2026-10-04").map((event) => event.id), ["span"]);
assert.deepStrictEqual(providerUi.eventsOnDay([
  { id: "span", start: "2026-10-03", end: "2026-10-05", allDay: true },
], "2026-10-05"), []);
const timedDay = { start: new Date(2026, 9, 3, 15, 0).toISOString() };
assert.strictEqual(providerUi.eventCoversDay(timedDay, providerUi.dayKey(2026, 9, 3)), true);
assert.strictEqual(providerUi.eventCoversDay(timedDay, providerUi.dayKey(2026, 9, 4)), false);
assert.deepStrictEqual(providerUi.eventsOnDay(null, "2026-10-03"), []);
assert.strictEqual(providerUi.formatEventWhen({ allDay: true, start: "2026-10-03" }), "All day");
assert.strictEqual(providerUi.formatEventWhen(null), "");
assert.strictEqual(providerUi.formatEventWhen({
  start: new Date(2026, 9, 5, 15, 0).toISOString(),
  end: new Date(2026, 9, 5, 16, 30).toISOString(),
}), "3:00 PM–4:30 PM");
assert.strictEqual(providerUi.eventChip({ allDay: true, title: "Offsite", start: "2026-10-03" }), "Offsite");
assert.deepStrictEqual(providerUi.agendaEvents([
  { id: "b", start: "2026-10-04T10:00:00Z" },
  { id: "a", start: "2026-10-03", allDay: true },
]).map((event) => event.id), ["a", "b"]);
assert.strictEqual(providerUi.calendarView({
  api: true,
  calendars: [{ id: "cal-1" }],
  events: [{ id: "nov30", start: "2026-11-30", end: "2026-12-01", allDay: true }],
}, 2026, 11).status, "No events this month.");
assert.deepStrictEqual(providerUi.agendaEvents([
  { id: "nov30", start: "2026-11-30", end: "2026-12-01", allDay: true },
  { id: "dec1", start: "2026-12-01", allDay: true },
], 2026, 11).map((event) => event.id), ["dec1"]);
assert.match(providerUi.agendaLine({
  title: "Offsite",
  start: "2026-10-03",
  allDay: true,
  location: "HQ",
}), /All day/);
assert.strictEqual(providerUi.sameDay(2026, 9, 17, new Date(2026, 9, 17, 12)), true);
assert.strictEqual(providerUi.sameDay(2026, 9, 16, new Date(2026, 9, 17, 12)), false);
assert.strictEqual(providerUi.calendarDraft({}).error, "Connect a Google or Microsoft mailbox first.");
assert.strictEqual(providerUi.calendarDraft({ accountId: "a" }).error, "Choose a calendar.");
assert.strictEqual(providerUi.calendarDraft({ accountId: "a", calendarId: "c" }).error, "Add a title.");
assert.strictEqual(providerUi.calendarDraft({
  accountId: "a",
  calendarId: "c",
  title: "Hi",
  start: "2026-10-17T11:00",
  end: "2026-10-17T10:00",
}).error, "Pick a start and a later end.");
const drafted = providerUi.calendarDraft({
  accountId: "a",
  calendarId: "c",
  title: " Hi ",
  start: "2026-10-17T10:00",
  end: "2026-10-17T11:00",
});
assert.strictEqual(drafted.error, "");
assert.strictEqual(drafted.title, "Hi");
assert.strictEqual(drafted.location, "");
assert.ok(drafted.start < drafted.end);
assert.strictEqual(providerUi.calendarDraft({
  accountId: "a",
  calendarId: "c",
  title: "Hi",
  location: " Room 2 ",
  start: "2026-10-17T10:00",
  end: "2026-10-17T11:00",
}).location, "Room 2");
assert.strictEqual(providerUi.calendarDraft({
  accountId: "a",
  calendarId: "c",
  title: "Day",
  allDay: true,
  start: "2026-10-03",
  end: "2026-10-03",
}).error, "Pick a start date and a later end date.");
const allDayDraft = providerUi.calendarDraft({
  accountId: "a",
  calendarId: "c",
  title: "Day",
  allDay: true,
  start: "2026-10-03",
  end: "2026-10-04",
  description: " Bring notes ",
});
assert.strictEqual(allDayDraft.error, "");
assert.strictEqual(allDayDraft.allDay, true);
assert.strictEqual(allDayDraft.start, "2026-10-03");
assert.strictEqual(allDayDraft.description, "Bring notes");
const columnTree = [
  { id: "L1", name: "Work", label: "Work", parentId: "" },
  { id: "L2", name: "Travel", label: "Travel", parentId: "L1" },
  { id: "L3", name: "2024", label: "2024", parentId: "L2" },
  { id: "L4", name: "Solo", label: "Solo", parentId: "" },
];
const columnIds = (result) => result.columns.map((column) => column.map((folder) => folder.id));
assert.deepStrictEqual(columnIds(providerUi.providerColumns(columnTree, [], "")), [["L1", "L4"]]);
assert.deepStrictEqual(providerUi.providerColumns(columnTree, [], "").path, []);
const drilled = providerUi.providerColumns(columnTree, ["L1", "L2"], "");
assert.deepStrictEqual(columnIds(drilled), [["L1", "L4"], ["L2"], ["L3"]]);
assert.deepStrictEqual(drilled.path, ["L1", "L2"]);
const found = providerUi.providerColumns(columnTree, ["L1", "L2", "L3"], "2024");
assert.deepStrictEqual(columnIds(found), [["L1"], ["L2"], ["L3"]]);
assert.deepStrictEqual(found.path, ["L1", "L2", "L3"]);
assert.deepStrictEqual(providerUi.providerFilterReveal(columnTree, "2024"), ["L1", "L2", "L3"]);
assert.strictEqual(providerUi.providerFilterReveal(columnTree, ""), null);
assert.deepStrictEqual(providerUi.providerFilterReveal(columnTree, "missing"), []);
const invalidColumn = providerUi.providerColumns(columnTree, ["missing"], "");
assert.deepStrictEqual(invalidColumn.path, []);
assert.deepStrictEqual(columnIds(invalidColumn), [["L1", "L4"]]);
assert.strictEqual(providerUi.vacationProvider({ imapSmtpProfile: "gmail" }), "google");
assert.strictEqual(providerUi.vacationProvider({ profile: "outlook" }), "microsoft");
assert.strictEqual(providerUi.vacationProvider({ imapSmtpProfile: "custom" }), "imap");
assert.strictEqual(providerUi.vacationLink("https://mail.yahoo.com/"), "https://mail.yahoo.com/");
assert.strictEqual(providerUi.vacationLink("https://evil.example/settings"), "");
assert.strictEqual(providerUi.vacationDraft({ provider: "imap", mode: "always", audience: "contacts", message: "Hi", restrictToDomain: false }).error, "IMAP vacation replies go to every sender.");
assert.strictEqual(providerUi.vacationDraft({ provider: "google", mode: "always", audience: "all", message: "  ", subject: "Away", restrictToDomain: false }).error, "Enter a reply message.");
const vacationSaved = providerUi.vacationDraft({
  provider: "microsoft",
  mode: "scheduled",
  audience: "none",
  message: "Inside",
  externalMessage: "",
  subject: "",
  start: "2090-10-01T00:00:00.000Z",
  end: "2090-10-02T00:00:00.000Z",
  restrictToDomain: false,
});
assert.strictEqual(vacationSaved.error, "");
assert.strictEqual(vacationSaved.audience, "none");
assert.strictEqual(providerUi.vacationView(null).showForm, false);
assert.strictEqual(providerUi.vacationView({
  provider: "google",
  supported: true,
  requiresReconnect: true,
  canWrite: false,
  detail: "Automatic replies need the gmail.settings.basic grant. The existing mailbox stays connected.",
}).showGrant, true);
assert.strictEqual(providerUi.vacationView({
  provider: "imap",
  supported: true,
  canWrite: false,
  settings: { mode: "always" },
  scheduleWarning: "",
}).canDisable, true);
assert.match(providerUi.vacationConfirm("save", "ada@example.com", { provider: "imap", mode: "always" }).body, /Your mail server will send these automatic replies/);
assert.strictEqual(providerUi.vacationConfirm("disable", "ada@example.com", { provider: "google" }).needsName, false);
const oooReview = providerUi.vacationConfirm("save", "ada@example.com", { provider: "imap", mode: "scheduled", start: "2090-03-10T10:30:00.000Z", end: "2090-03-11T12:00:00.000Z", message: "Away today" }).body;
assert.match(oooReview, /2090-03-10 00:00 UTC/);
assert.match(oooReview, /2090-03-12 00:00 UTC \(exclusive\)/);
assert.match(oooReview, /All senders.*[\s\S]*Away today/);
assert.match(providerUi.vacationConfirm("disable", "ada@example.com", { provider: "google" }).body, /New automatic replies will stop/);
assert.doesNotMatch(providerUi.vacationConfirm("disable", "ada@example.com", { provider: "google" }).body, /continue while Morrow/);

for (const channel of [
  "mail:oauthStatus",
  "mail:googleOauthStatus",
  "mail:importGoogleOauth",
  "mail:clearGoogleOauth",
  "mail:grantOrganize",
  "mail:grantVacation",
  "mail:vacationGet",
  "mail:vacationPut",
  "mail:listProviderFolders",
  "mail:createProviderFolder",
  "mail:renameProviderFolder",
  "mail:deleteProviderFolder",
  "mail:moveProviderFolder",
  "mail:moveFolder",
  "mail:modifyMessageLabels",
  "mail:moveProviderMessage",
  "mail:listInboxRules",
  "mail:saveInboxRule",
  "mail:deleteInboxRule",
  "mail:grantRules",
  "calendar:status",
  "calendar:connect",
  "calendar:list",
  "calendar:createEvent",
  "calendar:updateEvent",
  "calendar:deleteEvent",
]) {
  assert.ok(registered.has(channel), `preload does not register ${channel}`);
}
for (const channel of [
  "mail:oauthStatus",
  "mail:googleOauthStatus",
  "mail:importGoogleOauth",
  "mail:clearGoogleOauth",
  "mail:grantOrganize",
  "mail:grantVacation",
  "mail:vacationGet",
  "mail:vacationPut",
  "mail:listProviderFolders",
  "mail:createProviderFolder",
  "mail:renameProviderFolder",
  "mail:deleteProviderFolder",
  "mail:moveProviderFolder",
  "mail:moveFolder",
  "mail:modifyMessageLabels",
  "mail:moveProviderMessage",
  "mail:listInboxRules",
  "mail:saveInboxRule",
  "mail:deleteInboxRule",
  "mail:grantRules",
  "calendar:status",
  "calendar:connect",
  "calendar:list",
  "calendar:createEvent",
  "calendar:updateEvent",
  "calendar:deleteEvent",
]) {
  assert.ok(used.has(channel), `renderer does not call ${channel}`);
}
assert.ok(html.includes('id="rail-calendar"') && html.includes('id="calendar-panel"'));
assert.ok(html.includes('id="calendar-grant"') && html.includes("Enable mailbox features"));
assert.ok(html.includes('id="settings-ooo"') && html.includes("Allow Out of Office settings"));
assert.ok(html.includes('id="google-oauth-import"') && html.includes('id="google-oauth-clear"') && html.includes('id="google-oauth-client-status"'));
assert.ok(html.includes("bring-your-own-google-oauth.md") && html.includes("Clear imported client"));
assert.ok(appJs.includes("mail:importGoogleOauth") && appJs.includes("mail:clearGoogleOauth") && appJs.includes("mail:googleOauthStatus"));
assert.ok(appJs.includes("mail:vacationGet") && appJs.includes("mail:vacationPut") && appJs.includes("mail:grantVacation"));
assert.ok(appJs.includes("morrow-vacation") && appJs.includes("will not replace a different active Sieve script"));
assert.ok(html.includes('id="calendar-create"') && html.includes('id="calendar-pick"'));
assert.ok(html.includes('id="calendar-today"') && html.includes('id="calendar-agenda"') && html.includes('id="calendar-location"'));
assert.ok(html.includes('id="agent-contact"') && html.includes('id="agent-context"'));
assert.ok(appJs.includes("Grant Gmail labels") && appJs.includes("Grant Outlook folders"));
assert.ok(css.includes("#calendar-panel") && css.includes(".calendar-grid") && css.includes(".provider-block"));
const calendarLoad = appJs.slice(appJs.indexOf("async function loadCalendar"), appJs.indexOf("\nfunction showMail"));
const calendarShow = functionSource(appJs, "showCalendar");
const calendarPrepare = functionSource(appJs, "prepareCalendarLoad");
const calendarBusyLabel = functionSource(appJs, "calendarBusyLabel");
assert.ok(calendarLoad.includes('setPageBusy("calendar-panel"') && calendarPrepare.includes("paintCalendarShell"));
assert.ok(calendarPrepare.includes('setPageBusy("calendar-panel"'));
assert.ok(calendarBusyLabel.includes("Loading…") && calendarBusyLabel.includes("Updating calendar…"));
assert.ok(!calendarLoad.includes('reason: "loading"') && !calendarLoad.includes("Loading calendar"));
assert.ok(!calendarShow.includes("Loading calendar") && !calendarShow.includes("calendar-layout"));
const busyRule = css.slice(css.indexOf(".page-busy {"), css.indexOf(".page-busy {") + 700);
assert.ok(busyRule.includes("pointer-events: none") && busyRule.includes("position: absolute"));
assert.ok(independentDoc.includes("Updating calendar…") && parity.includes("Updating calendar…"));
assert.ok(!appJs.includes("Team sync") && !html.includes("Team sync"));
assert.ok(!appJs.includes("Sample meeting") && !html.includes("Sample meeting"));
const oauthDoc = fs.readFileSync(path.join(root, "docs/OAUTH.md"), "utf8");
for (const phrase of [
  "IMAP",
  "https://www.googleapis.com/auth/gmail.modify",
  "https://www.googleapis.com/auth/calendar.events",
  "Calendars.ReadWrite",
  "Mail.ReadWrite",
  "/api/calendar-oauth/google/callback",
  "/api/calendar-oauth/microsoft/callback",
  "Testing",
  "verification",
  "admin consent",
  "grantedScopes",
  "https://outlook.office.com/api/v2.0/me",
  "does not call Microsoft Graph",
  "Updating calendar…",
]) {
  assert.ok(oauthDoc.includes(phrase), `OAUTH.md missing ${phrase}`);
}
assert.ok(!/"client_secret"\s*:/.test(oauthDoc));
assert.ok(!oauthDoc.includes("ya29."));
assert.ok(fs.readFileSync(path.join(root, ".gitignore"), "utf8").includes("resources/google-oauth.json"));

function checkGoogleOauthDocs() {
  const guide = fs.readFileSync(path.join(root, "docs/bring-your-own-google-oauth.md"), "utf8");
  assert.match(guide, /Testing/);
  assert.match(guide, /Test users/);
  assert.match(guide, /Desktop/);
  assert.match(guide, /seven days/);
  assert.match(guide, /Gmail API/);
  assert.match(guide, /Calendar API/);
  assert.doesNotMatch(guide, /Publish the app|go to Production/i);
  assert.equal(guide.includes("ya29."), false);
  assert.doesNotMatch(guide, /"client_secret"\s*:/);
  const adr = fs.readFileSync(path.join(root, "docs/adr/2026-10-27-bring-your-own-google-desktop-oauth.md"), "utf8");
  assert.match(adr, /Testing/);
  assert.match(adr, /userData/);
  assert.match(fs.readFileSync(path.join(root, "README.md"), "utf8"), /bring-your-own-google-oauth\.md/);
  const oauthDoc = fs.readFileSync(path.join(root, "docs/OAUTH.md"), "utf8");
  assert.ok(oauthDoc.includes("https://www.googleapis.com/auth/gmail.settings.basic"));
  assert.ok(oauthDoc.includes("MailboxSettings.ReadWrite"));
}

function checkInboxRulesUi() {
  const ruleUi = loadFunctions(appJs, ["inboxRuleSummary", "inboxRuleFormMode", "readInboxRuleForm"]);
  assert.deepStrictEqual(ruleUi.inboxRuleFormMode("gmail"), {
    backend: "gmail",
    name: false,
    enabled: false,
    star: true,
    move: false,
    label: true,
    stop: false,
  });
  assert.strictEqual(ruleUi.inboxRuleFormMode("microsoft").star, false);
  assert.strictEqual(ruleUi.inboxRuleFormMode("microsoft").move, true);
  assert.strictEqual(ruleUi.inboxRuleFormMode("imap").stop, true);
  assert.strictEqual(ruleUi.inboxRuleFormMode("imap").move, true);
  const uiDraft = ruleUi.readInboxRuleForm({
    name: " News ",
    from: " news@ ",
    attachment: "yes",
    markRead: true,
    star: true,
    moveToId: "Work",
    stopProcessing: false,
  }, "microsoft");
  assert.strictEqual(uiDraft.name, "News");
  assert.strictEqual(uiDraft.actions.star, false);
  assert.strictEqual(uiDraft.actions.moveToId, "Work");
  assert.strictEqual(uiDraft.match.hasAttachment, true);
  assert.strictEqual(uiDraft.actions.stopProcessing, false);
  const gmailDraft = ruleUi.readInboxRuleForm({
    from: " news@ ",
    moveToId: "Work",
    labelId: "Label_1",
  }, "gmail");
  assert.strictEqual(gmailDraft.actions.moveToId, "");
  assert.deepStrictEqual(gmailDraft.actions.addLabelIds, ["Label_1"]);
  assert.strictEqual(
    ruleUi.inboxRuleSummary({ name: "News", enabled: false, match: { from: "news@" }, actions: { archive: true } }),
    "Off. News — From news@ → Archive",
  );
    assert.ok(html.includes('id="inbox-rules-open"') && html.includes(">Inbox Automation</span>"));
    assert.ok(html.includes('id="brain-tab-rules"') && html.includes(">Automation</button>") && html.includes('id="brain-rules-title">Inbox Automation Rules</h3>'));
    assert.ok(html.includes("Each row is one rule.") && html.includes('placeholder="File invoices"') && html.includes('placeholder="newsletter@example.com"') && html.includes('placeholder="billing@example.com"') && html.includes('placeholder="invoice"') && html.includes('placeholder="amount due"'));
    assert.ok(appJs.includes("Pick a folder, or leave mail where it is") && appJs.includes("Pick a label, or add none"));
    assert.ok(html.includes('id="brain-tab-rules"') && appJs.includes("Grant Gmail filters"));
}

async function checkFetchedModelChooser() {
  const { renderer } = require("./check-ux-workflows");
  const elements = new Map();
  const calls = [];
  const queue = [];
  function FakeEl(id) {
    const listeners = {};
    const attrs = {};
    const classes = new Set();
    const el = {
      value: "",
      hidden: false,
      textContent: "",
      className: "",
      size: 0,
      placeholder: "",
      options: [],
      children: [],
      parentNode: null,
      addEventListener(type, fn) {
        (listeners[type] || (listeners[type] = [])).push(fn);
      },
      dispatchEvent(event) {
        for (const fn of listeners[event.type] || []) fn(event);
        return true;
      },
      getAttribute(name) {
        return Object.prototype.hasOwnProperty.call(attrs, name) ? attrs[name] : null;
      },
      setAttribute(name, value) {
        attrs[name] = String(value);
      },
      removeAttribute(name) {
        delete attrs[name];
      },
      remove() {
        if (el.parentNode && Array.isArray(el.parentNode.children)) {
          el.parentNode.children = el.parentNode.children.filter((child) => child !== el);
        }
        el.parentNode = null;
      },
      closest() { return null; },
      querySelector() { return null; },
      contains() { return false; },
      replaceChildren() {
        el.options = [];
        el.children = [];
      },
      appendChild(child) {
        child.parentNode = el;
        el.children.push(child);
        el.options.push(child);
        return child;
      },
      insertBefore(node, before) {
        node.parentNode = el;
        const index = before ? el.children.indexOf(before) : -1;
        el.children.splice(index < 0 ? el.children.length : index, 0, node);
        return node;
      },
    };
    el.classList = {
      toggle(name, force) {
        const on = force === undefined ? !classes.has(name) : !!force;
        if (on) classes.add(name);
        else classes.delete(name);
        el.className = [...classes].join(" ");
        return on;
      },
      add(name) {
        classes.add(name);
        el.className = [...classes].join(" ");
      },
      remove(name) {
        classes.delete(name);
        el.className = [...classes].join(" ");
      },
      contains(name) {
        return classes.has(name);
      },
    };
    let currentId = id || "";
    Object.defineProperty(el, "id", {
      get() { return currentId; },
      set(next) {
        if (currentId && elements.get(currentId) === el) elements.delete(currentId);
        currentId = String(next || "");
        if (currentId) elements.set(currentId, el);
      },
    });
    if (currentId) elements.set(currentId, el);
    return el;
  }
  for (const id of ["ai-base", "ai-model", "ai-key", "ai-status", "ai-dirty", "ai-model-select"]) FakeEl(id);
  const chooser = FakeEl("ai-model-chooser");
  chooser.hidden = true;
  const ui = renderer({
    Event,
    document: {
      getElementById(id) { return elements.get(id) || null; },
      createElement() { return FakeEl(""); },
    },
    window: {
      morrow: {
        invoke(channel, payload) {
          calls.push({ channel, payload: payload ? { ...payload } : payload });
          if (!queue.length) return Promise.reject(new Error("no queued AI result"));
          return Promise.resolve(queue.shift());
        },
      },
    },
  });
  ui.run(`
    $("ai-base").value = "https://example.test/v1";
    $("ai-model").value = "typed-model";
    $("ai-key").value = "";
    aiBaseline = aiSettingsDraft();
    globalThis.modelInputs = 0;
    $("ai-model").addEventListener("input", () => { globalThis.modelInputs += 1; });
  `);
  queue.push({ ok: true, models: [" alpha ", "beta", "alpha", "", 3] });
  await ui.run("fetchAiModels()");
  assert.strictEqual(calls.length, 1);
  assert.strictEqual(calls[0].channel, "host:aiListModels");
  assert.strictEqual(calls[0].payload.baseUrl, "https://example.test/v1");
  assert.strictEqual(calls[0].payload.apiKey, "");
  assert.strictEqual(ui.run('$("ai-model").value'), "typed-model");
  assert.strictEqual(ui.run('$("ai-model-chooser").hidden'), false);
  assert.deepStrictEqual(ui.run('$("ai-model-select").options.map((option) => option.value)'), ["", "alpha", "beta"]);
  assert.strictEqual(ui.run('$("ai-model-select").options[0].textContent'), "Choose a model");
  assert.strictEqual(ui.run('$("ai-model-select").size'), 3);
  assert.strictEqual(ui.run('$("ai-model-select").value'), "");
  assert.match(ui.run('$("ai-status").textContent'), /Fetched 2 models/);
  ui.run('chooseFetchedModel()');
  assert.strictEqual(ui.run('$("ai-model").value'), "typed-model");
  assert.strictEqual(ui.run("modelInputs"), 0);
  ui.run('$("ai-model-select").value = "beta"; chooseFetchedModel();');
  assert.strictEqual(ui.run('$("ai-model").value'), "beta");
  assert.strictEqual(ui.run("modelInputs"), 1);
  assert.strictEqual(ui.run('$("ai-dirty").hidden'), false);
  assert.match(ui.run('$("ai-dirty").textContent'), /Unsaved changes/);
  ui.run('$("ai-model-select").value = "beta"; chooseFetchedModel();');
  assert.strictEqual(ui.run("modelInputs"), 1);
  queue.push({ ok: false, message: "Could not list models." });
  await ui.run("fetchAiModels()");
  assert.strictEqual(ui.run('$("ai-model-chooser").hidden'), false);
  assert.strictEqual(ui.run('$("ai-status").textContent'), "Could not list models.");
  assert.strictEqual(ui.run('$("ai-status").classList.contains("error")'), true);
  assert.strictEqual(ui.run('$("ai-model").value'), "beta");
  queue.push({ ok: true, models: [] });
  await ui.run("fetchAiModels()");
  assert.strictEqual(ui.run('$("ai-model-chooser").hidden'), true);
  assert.match(ui.run('$("ai-status").textContent'), /No models returned/);
  assert.strictEqual(ui.run('$("ai-status").classList.contains("error")'), false);
  assert.strictEqual(ui.run('$("ai-model").value'), "beta");
}

const domTick = () => new Promise((resolve) => setImmediate(resolve));

function createBootDomFixture({ role = "main", url = "https://fixture.invalid", invoke } = {}) {
  const vm = require("node:vm");
  const { JSDOM } = require("jsdom");
  const { readScriptManifest, scriptsForRole } = require("../renderer/window-scripts");
  const dom = new JSDOM(html, { url, runScripts: "outside-only", pretendToBeVisual: true });
  const { window } = dom;
  const { document } = window;
  const timers = new Map();
  let serial = 0;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  window.Element.prototype.scrollTo = () => {};
  window.matchMedia = () => ({ matches: false, addEventListener() {}, removeEventListener() {} });
  window.setTimeout = (fn, delay) => {
    const id = ++serial;
    timers.set(id, { fn, delay });
    return id;
  };
  window.clearTimeout = (id) => timers.delete(id);
  for (const dialog of document.querySelectorAll("dialog")) {
    dialog.showModal = () => {
      dialog.open = true;
      dialog.setAttribute("open", "");
    };
    dialog.close = () => {
      dialog.open = false;
      dialog.removeAttribute("open");
      dialog.dispatchEvent(new window.Event("close"));
    };
  }
  window.morrow = {
    on() {},
    invoke: invoke || (async () => null),
    pullComposeSeed: async () => ({}),
    setComposeTitle: async () => {},
  };
  const context = dom.getInternalVMContext();
  const run = (code) => vm.runInContext(code, context);
  for (const file of scriptsForRole(role, readScriptManifest(document))) {
    if (file === "./app.js" || file === "./motion.bundle.js") continue;
    run(fs.readFileSync(path.resolve(root, "renderer", file), "utf8"));
  }
  run(appJs.replace(/boot\(\)\.catch\([^\n]+\);\s*$/, ""));
  const flush = async (delay) => {
    for (const [id, item] of [...timers]) {
      if (delay === undefined || item.delay === delay) {
        timers.delete(id);
        item.fn();
      }
    }
    await domTick();
  };
  return { dom, window, document, run, flush, timers, close: () => dom.window.close() };
}

async function checkRfS4Regressions() {
  const tick = domTick;
  const createDomFixture = createBootDomFixture;

  // 1. B2-1: WKWebView color palette + highlight range preservation across focusout + revealEditorStyles for useCss.
  assert.ok(functionSource(appJs, "applyComposeCommand").includes("useCss || colored"));
  {
    const f = createDomFixture({ role: "main" });
    try {
      const { window, document } = f;
      const execCalls = [];
      let styleWithCss = false;
      let revealedFontSize = 0;
      document.execCommand = (command, _ui, value) => {
        if (command === "styleWithCSS") {
          styleWithCss = !!value;
          return true;
        }
        const sel = document.getSelection();
        const text = sel && sel.rangeCount ? sel.getRangeAt(0).toString() : "";
        execCalls.push({ command, value, text, styleWithCss });
        if (command === "fontSize" && sel && sel.rangeCount) {
          const span = document.createElement("span");
          span.setAttribute("style", "font-size: 24px");
          sel.getRangeAt(0).surroundContents(span);
        }
        return true;
      };
      document.queryCommandValue = () => "rgb(16, 40, 34)";
      document.queryCommandState = () => false;

      f.run(`
        const origReveal = revealEditorStyles;
        globalThis.revealCount = 0;
        revealEditorStyles = (root) => { globalThis.revealCount += 1; return origReveal(root); };
        bindRichEditor($("compose-format"), $("compose-editor"), () => {});
      `);
      const editor = document.getElementById("compose-editor");
      editor.innerHTML = "<p>Hello world</p>";
      const textNode = editor.firstChild.firstChild;
      const selectWorld = () => {
        const range = document.createRange();
        range.setStart(textNode, 6);
        range.setEnd(textNode, 11);
        const sel = document.getSelection();
        sel.removeAllRanges();
        sel.addRange(range);
      };

      // 1a. Text color palette: mousedown + click + focusout clears DOM selection -> preset click still restores Range.
      editor.focus();
      selectWorld();
      const trigger = document.getElementById("compose-text-color");
      const palette = document.getElementById("compose-color-palette");
      trigger.dispatchEvent(new window.MouseEvent("mousedown", { bubbles: true, cancelable: true }));
      trigger.click();
      assert.strictEqual(palette.hidden, false);
      document.getSelection().removeAllRanges();
      palette.querySelector("[data-text-color]").focus();
      editor.dispatchEvent(new window.Event("focusout"));
      palette.querySelector('button[value="#2867bd"]').click();
      assert.strictEqual(execCalls.at(-1).command, "foreColor");
      assert.strictEqual(execCalls.at(-1).value, "#2867bd");
      assert.strictEqual(execCalls.at(-1).text, "world");
      assert.strictEqual(execCalls.at(-1).styleWithCss, true);

      // 1b. Custom text color picker after focusout retains Range.
      editor.focus();
      selectWorld();
      trigger.dispatchEvent(new window.MouseEvent("mousedown", { bubbles: true, cancelable: true }));
      trigger.click();
      document.getSelection().removeAllRanges();
      palette.querySelector("[data-text-color]").focus();
      editor.dispatchEvent(new window.Event("focusout"));
      document.getElementById("compose-color-custom").click();
      const picker = document.getElementById("compose-color-picker");
      picker.value = "#123456";
      picker.dispatchEvent(new window.Event("change", { bubbles: true }));
      assert.strictEqual(execCalls.at(-1).command, "foreColor");
      assert.strictEqual(execCalls.at(-1).value, "#123456");
      assert.strictEqual(execCalls.at(-1).text, "world");

      // 1c. Highlight <input type="color"> never calls preventDefault() and retains Range after focusout.
      editor.focus();
      selectWorld();
      const hiliteInput = document.querySelector('#compose-format input[data-command="hiliteColor"]');
      hiliteInput.dispatchEvent(new window.Event("pointerdown", { bubbles: true }));
      const md = new window.MouseEvent("mousedown", { bubbles: true, cancelable: true });
      hiliteInput.dispatchEvent(md);
      assert.strictEqual(md.defaultPrevented, false, "color input mousedown must not preventDefault()");
      document.getSelection().removeAllRanges();
      hiliteInput.focus();
      editor.dispatchEvent(new window.Event("focusout"));
      hiliteInput.value = "#fff3a0";
      hiliteInput.dispatchEvent(new window.Event("input", { bubbles: true }));
      assert.strictEqual(execCalls.at(-1).command, "hiliteColor");
      assert.strictEqual(execCalls.at(-1).value, "#fff3a0");
      assert.strictEqual(execCalls.at(-1).text, "world");

      // 1d. CSS-mode fontSize also invokes revealEditorStyles.
      editor.focus();
      selectWorld();
      revealedFontSize = f.run("revealCount");
      f.run('applyComposeCommand("fontSize", $("compose-editor"), "5")');
      assert.ok(f.run("revealCount") > revealedFontSize, "useCss command must invoke revealEditorStyles");
    } finally {
      f.close();
    }
  }

  // 2. A-3: initializeComposeIdentity single mail:openEmail retry on error.code === "read".
  {
    const invokeCalls = [];
    let contextAttempts = 0;
    let alwaysFailRead = false;
    const f = createDomFixture({
      role: "main",
      invoke: async (channel, payload) => {
        invokeCalls.push({ channel, payload });
        if (channel === "mail:getComposeContext") {
          contextAttempts += 1;
          if (alwaysFailRead || contextAttempts === 1) {
            return { success: false, error: { code: "read", message: "Reply headers could not be downloaded.", status: 0, retryable: false } };
          }
          return {
            success: true,
            data: {
              fromAddress: "alias@example.test",
              fromDisplayName: "Alias Sender",
              sendAs: [{ email: "alias@example.test", displayName: "Alias Sender" }],
              selfAddresses: ["me@example.test", "alias@example.test"],
              replyTo: [],
            },
          };
        }
        if (channel === "mail:openEmail") {
          return { success: true, data: { email: { id: payload.emailId, accountId: payload.accountId } } };
        }
        if (channel === "mail:listSignatures" || channel === "mail:listThreadMessages" || channel === "aiDraftWrite:replySuggestions") {
          return { success: true, data: [] };
        }
        if (channel === "nativeAgent:home:replyTarget") return { success: true, data: null };
        return { success: true, data: null };
      },
    });
    try {
      f.run(`
        state.accounts = [{ id: "acc-1", email: "me@example.test", platform: "imap", bodyEpoch: 1 }];
        state.accountId = "acc-1";
      `);
      await f.run(`openCompose({
        kind: "reply",
        accountId: "acc-1",
        sourceMessageId: "msg-1",
        to: "sender@example.test",
        subject: "Re: Hello",
        quoteEmail: { id: "msg-1", accountId: "acc-1", from: "Sender <sender@example.test>", subject: "Hello", bodyEpoch: 1 },
      })`);
      const openCalls = invokeCalls.filter((c) => c.channel === "mail:openEmail");
      const ctxCalls = invokeCalls.filter((c) => c.channel === "mail:getComposeContext");
      assert.strictEqual(openCalls.length, 1);
      assert.deepStrictEqual(JSON.parse(JSON.stringify(openCalls[0].payload)), {
        emailId: "msg-1",
        accountId: "acc-1",
        full: true,
        retry: true,
        includeThread: false,
      });
      assert.strictEqual(ctxCalls.length, 2);
      assert.strictEqual(f.run("state.composeIdentityError"), false);
      assert.strictEqual(f.run("state.composeMeta.fromAddress"), "alias@example.test");
      assert.strictEqual(f.document.getElementById("compose-send").disabled, false);
      assert.strictEqual(f.document.getElementById("compose-save").disabled, false);

      // When the single retry still fails, stop retrying and show the error.
      invokeCalls.length = 0;
      alwaysFailRead = true;
      await f.run(`openCompose({
        kind: "all",
        accountId: "acc-1",
        sourceMessageId: "msg-2",
        quoteEmail: { id: "msg-2", accountId: "acc-1", from: "Sender <sender@example.test>", subject: "Hello", bodyEpoch: 1 },
      })`);
      assert.strictEqual(invokeCalls.filter((c) => c.channel === "mail:openEmail").length, 1);
      assert.strictEqual(invokeCalls.filter((c) => c.channel === "mail:getComposeContext").length, 2);
      assert.strictEqual(f.run("state.composeIdentityError"), true);
      assert.match(f.document.getElementById("compose-status").textContent, /From address could not be loaded/);
    } finally {
      f.close();
    }
  }

  // 3. C-4: onAccountsUpdated + onEmailsUpdated coalesce into a single mail:listFromCache reload (including in-flight burst).
  {
    const invokeCalls = [];
    let releaseCache = null;
    const f = createDomFixture({
      role: "main",
      invoke: (channel, payload) => {
        invokeCalls.push({ channel, payload });
        if (channel === "mail:listFromCache") {
          if (releaseCache) return new Promise((resolve) => { releaseCache = () => resolve({ success: true, data: { emails: [], total: 0, initialSyncDone: true } }); });
          return Promise.resolve({ success: true, data: { emails: [], total: 0, initialSyncDone: true } });
        }
        if (channel === "mail:listSnoozed" || channel === "mail:listProviderFolders") {
          return Promise.resolve({ success: true, data: channel === "mail:listProviderFolders" ? { api: true, folders: [] } : [] });
        }
        return Promise.resolve({ success: true, data: [] });
      },
    });
    try {
      f.run(`
        state.view = "mail";
        state.accountId = "acc-1";
        state.folderId = "INBOX";
        state.accounts = [{ id: "acc-1", email: "me@example.test", folders: { primary: [{ id: "INBOX", name: "Inbox", unreadCount: 0, totalCount: 0 }], more: [] } }];
      `);
      // 3a. Synchronous pair of accountsUpdated + emailsUpdated -> 1 mail:listFromCache.
      f.run(`
        onAccountsUpdated({ accounts: [{ id: "acc-1", email: "me@example.test", folders: { primary: [{ id: "INBOX", name: "Inbox", unreadCount: 1, totalCount: 1 }], more: [] } }] });
        onEmailsUpdated({ accountId: "acc-1", folderId: "INBOX" });
      `);
      await f.flush(150);
      assert.strictEqual(invokeCalls.filter((c) => c.channel === "mail:listFromCache").length, 1);

      // 3b. emailsUpdated arriving while reloadRunning is in-flight within 16ms burst does NOT schedule a second reload.
      invokeCalls.length = 0;
      releaseCache = true;
      f.run(`onAccountsUpdated({ accounts: [{ id: "acc-1", email: "me@example.test", folders: { primary: [{ id: "INBOX", name: "Inbox", unreadCount: 2, totalCount: 2 }], more: [] } }] });`);
      for (const [id, item] of [...f.timers]) {
        if (item.delay === 150) { f.timers.delete(id); item.fn(); }
      }
      await tick();
      f.run(`onEmailsUpdated({ accountId: "acc-1", folderId: "INBOX" });`);
      if (typeof releaseCache === "function") releaseCache();
      await tick();
      await f.flush(150);
      assert.strictEqual(invokeCalls.filter((c) => c.channel === "mail:listFromCache").length, 1);
    } finally {
      f.close();
    }
  }

  // 4. Window::Compose boot calls only Compose-allowed config channels (zero Unsupported channel) in parallel.
  {
    const ALLOWED_COMPOSE_BOOT_READS = new Set([
      "mail:listAccounts",
      "config:getTheme",
      "morrow:configGetAccent",
      "morrow:configGetAiWriteAutoOpenOnReply",
      "morrow:configGetAutoLoadRemoteImages",
      "morrow:configGetCompactMessageList",
      "morrow:configGetComposeQuoteWidth",
      "morrow:configGetDateFormat",
      "morrow:configGetDefaultScheduleDelayMinutes",
      "morrow:configGetLayoutPanes",
      "morrow:configGetMailNotificationPreview",
      "morrow:configGetMailNotificationsEnabled",
      "morrow:configGetMarkReadCompletesAgentTodos",
      "morrow:configGetShowFolderChips",
      "morrow:configGetSidebarAccountFoldersExpanded",
      "morrow:configGetSidebarCollapsedFolders",
      "morrow:configGetSidebarGmailFoldersExpanded",
      "morrow:configGetSidebarOutlookFoldersExpanded",
      "morrow:configGetSyncHorizonDays",
      "morrow:configGetTimeFormat",
      "morrow:configGetTranslateTargetLanguage",
      "morrow:configGetUndoSendDelaySeconds",
    ]);
    const FORBIDDEN_MAIN_CHANNELS = new Set([
      "morrow:configGetConversationViewEnabled",
      "morrow:configGetSnoozeEffective",
      "morrow:configGetLayoutPanes",
      "morrow:configGetCompactMessageList",
      "morrow:configGetSidebarCollapsedFolders",
      "morrow:configGetSidebarAccountFoldersExpanded",
      "morrow:configGetMailNotificationsEnabled",
      "morrow:configGetMailNotificationPreview",
      "morrow:configGetSyncHorizonDays",
      "morrow:configGetShowFolderChips",
    ]);
    const invoked = [];
    const gates = {};
    const f = createDomFixture({
      role: "compose",
      url: "https://fixture.invalid/?role=compose",
      invoke: (channel) => {
        invoked.push(channel);
        if (FORBIDDEN_MAIN_CHANNELS.has(channel) || (channel.includes("configGet") && !ALLOWED_COMPOSE_BOOT_READS.has(channel))) {
          return Promise.reject(new Error("Unsupported channel"));
        }
        if (channel === "mail:listAccounts") {
          return new Promise((resolve) => {
            gates.accounts = () => resolve({ success: true, data: [{ id: "acc-1", email: "me@example.test", bodyEpoch: 1 }] });
          });
        }
        if (channel === "mail:getComposeContext") {
          return Promise.resolve({
            success: true,
            data: {
              fromAddress: "me@example.test",
              fromDisplayName: "Me",
              sendAs: [{ email: "me@example.test", displayName: "Me" }],
              selfAddresses: ["me@example.test"],
            },
          });
        }
        if (channel === "mail:listSignatures") return Promise.resolve({ success: true, data: [] });
        if (channel === "config:getTheme") return Promise.resolve("light");
        if (channel === "morrow:configGetAccent") return Promise.resolve("#193C34");
        if (channel === "morrow:configGetComposeQuoteWidth") return Promise.resolve(460);
        if (channel === "morrow:configGetUndoSendDelaySeconds") return Promise.resolve(5);
        if (channel === "morrow:configGetDefaultScheduleDelayMinutes") return Promise.resolve(60);
        if (channel === "morrow:configGetAutoLoadRemoteImages") return Promise.resolve(true);
        if (channel === "morrow:configGetAiWriteAutoOpenOnReply") return Promise.resolve(false);
        return Promise.resolve(null);
      },
    });
    try {
      f.window.morrow.pullComposeSeed = () => new Promise((resolve) => {
        invoked.push("compose:pullSeed");
        gates.seed = () => resolve({ kind: "new", accountId: "acc-1", title: "New message" });
      });
      const bootPromise = f.run("bootComposeWindow()");
      await tick();
      // Verify pullComposeSeed, loadLook, loadComposePrefs, and loadComposeAccounts all started in parallel.
      assert.ok(invoked.includes("compose:pullSeed"));
      assert.ok(invoked.includes("config:getTheme"));
      assert.ok(invoked.includes("morrow:configGetComposeQuoteWidth"));
      assert.ok(invoked.includes("mail:listAccounts"));
      gates.seed();
      gates.accounts();
      await bootPromise;
      for (const ch of invoked) {
        assert.ok(!FORBIDDEN_MAIN_CHANNELS.has(ch), `Compose boot must not invoke Main-only channel ${ch}`);
      }
      assert.strictEqual(f.document.getElementById("compose").open, true);
      assert.strictEqual(f.document.getElementById("status").classList.contains("error"), false);
      assert.ok(!f.document.getElementById("status").textContent.includes("Unsupported channel"));
    } finally {
      f.close();
    }
  }
}

async function checkSecondaryWindowBootAllowlists() {
  const ALLOWED_READER_BOOT_CHANNELS = new Set([
    "reader:pullSeed",
    "reader:privateChecklist",
    "config:getTheme",
    "morrow:configGetAccent",
    "morrow:configGetAutoLoadRemoteImages",
    "morrow:configGetTranslateTargetLanguage",
    "morrow:configGetTimeFormat",
    "morrow:configGetDateFormat",
    "morrow:configGetConversationViewEnabled",
    "morrow:configGetSnoozeEffective",
    "mail:listAccounts",
    "mail:listProviderFolders",
    "mail:openEmail",
    "mail:markRead",
  ]);
  const FORBIDDEN_READER_CHANNELS = new Set([
    "morrow:configGetLayoutPanes",
    "morrow:configGetCompactMessageList",
    "morrow:configGetShowFolderChips",
    "morrow:configGetMailNotificationsEnabled",
    "morrow:configGetMailNotificationPreview",
    "morrow:configGetSyncHorizonDays",
    "morrow:configGetSidebarCollapsedFolders",
    "morrow:configGetSidebarAccountFoldersExpanded",
    "morrow:configGetSidebarGmailFoldersExpanded",
    "morrow:configGetSidebarOutlookFoldersExpanded",
    "morrow:configGetUndoSendDelaySeconds",
    "morrow:configGetComposeQuoteWidth",
    "morrow:configGetDefaultScheduleDelayMinutes",
    "morrow:configGetAiWriteAutoOpenOnReply",
    "morrow:configGetMarkReadCompletesAgentTodos",
    "mail:localFolders",
    "mail:listSnoozed",
  ]);

  // 1. Window::Reader live boot: parallel seed/look/prefs/accounts, immediate pending UI, zero Unsupported channel.
  {
    const invoked = [];
    const gates = {};
    const f = createBootDomFixture({
      role: "reader",
      url: "https://fixture.invalid/?role=reader",
      invoke: (channel, payload) => {
        invoked.push({ channel, payload });
        if (FORBIDDEN_READER_CHANNELS.has(channel) || !ALLOWED_READER_BOOT_CHANNELS.has(channel)) {
          return Promise.reject(new Error("Unsupported channel"));
        }
        if (channel === "mail:listAccounts") {
          return new Promise((resolve) => {
            gates.accounts = () => resolve({
              success: true,
              data: [{ id: "acc-1", email: "me@example.test", platform: "imap", bodyEpoch: 1, folders: { primary: [], more: [] } }],
            });
          });
        }
        if (channel === "config:getTheme") return Promise.resolve("dark");
        if (channel === "morrow:configGetAccent") return Promise.resolve("#2867BD");
        if (channel === "morrow:configGetAutoLoadRemoteImages") return Promise.resolve(false);
        if (channel === "morrow:configGetTranslateTargetLanguage") return Promise.resolve("ja");
        if (channel === "morrow:configGetTimeFormat") return Promise.resolve("24h");
        if (channel === "morrow:configGetDateFormat") return Promise.resolve("yyyy-mm-dd");
        if (channel === "morrow:configGetConversationViewEnabled") return Promise.resolve(true);
        if (channel === "morrow:configGetSnoozeEffective") return Promise.resolve(true);
        if (channel === "mail:openEmail") {
          return Promise.resolve({
            success: true,
            data: {
              email: {
                id: payload.emailId,
                accountId: payload.accountId,
                folderId: "INBOX",
                subject: "Quarterly Invoice",
                from: "Sender <sender@example.test>",
                to: ["me@example.test"],
                date: "2026-12-09T08:00:00Z",
                textBody: "Invoice body",
                unread: true,
                bodyComplete: true,
                bodyEpoch: 1,
                bodyVersion: 1,
              },
            },
          });
        }
        if (channel === "mail:markRead") {
          return Promise.resolve({
            success: true,
            data: { outcomes: [{ id: payload.emailId, status: "completed" }] },
          });
        }
        return Promise.resolve(null);
      },
    });
    try {
      f.window.morrow.pullReaderSeed = () => new Promise((resolve) => {
        invoked.push({ channel: "reader:pullSeed", payload: undefined });
        gates.seed = () => resolve({ accountId: "acc-1", messageId: "msg-1", keepUnread: false });
      });
      const bootPromise = f.run("bootReaderWindow()");
      await domTick();
      // Pending placeholder renders immediately while seed/prefs/accounts load in parallel.
      assert.match(f.document.getElementById("reader").textContent, /Loading message/);
      const initialChannels = invoked.map((item) => item.channel);
      for (const expected of [
        "reader:pullSeed",
        "config:getTheme",
        "morrow:configGetAccent",
        "morrow:configGetAutoLoadRemoteImages",
        "morrow:configGetTranslateTargetLanguage",
        "morrow:configGetTimeFormat",
        "morrow:configGetDateFormat",
        "morrow:configGetConversationViewEnabled",
        "morrow:configGetSnoozeEffective",
        "mail:listAccounts",
      ]) {
        assert.ok(initialChannels.includes(expected), `Reader boot must start ${expected} in parallel`);
      }
      gates.seed();
      gates.accounts();
      await bootPromise;
      for (const { channel } of invoked) {
        assert.ok(!FORBIDDEN_READER_CHANNELS.has(channel), `Reader boot must not invoke forbidden channel ${channel}`);
        assert.ok(ALLOWED_READER_BOOT_CHANNELS.has(channel), `Reader boot invoked unexpected channel ${channel}`);
      }
      const openCall = invoked.find((item) => item.channel === "mail:openEmail");
      assert.ok(openCall);
      const openPayload = JSON.parse(JSON.stringify(openCall.payload));
      assert.strictEqual(openPayload.emailId, "msg-1");
      assert.strictEqual(openPayload.accountId, "acc-1");
      assert.strictEqual(openPayload.includeThread, true);
      assert.strictEqual(openPayload.cancel?.surface, "message_body");
      assert.ok(Number.isInteger(openPayload.cancel?.epoch) && openPayload.cancel.epoch >= 1);
      assert.ok(typeof openPayload.cancel?.requestId === "string" && openPayload.cancel.requestId.length > 0);
      assert.ok(invoked.some((item) => item.channel === "mail:markRead"));
      assert.strictEqual(f.document.title, "Quarterly Invoice — Morrow Mail");
      assert.match(f.document.getElementById("reader").textContent, /Invoice body/);
      assert.strictEqual(f.run("state.prefs.theme"), "dark");
      assert.strictEqual(f.run("state.prefs.accent"), "#2867BD");
      assert.strictEqual(f.run("state.prefs.images"), false);
      assert.strictEqual(f.run("state.prefs.translateLang"), "ja");
      assert.strictEqual(f.run("state.prefs.timeFormat"), "24h");
      assert.strictEqual(f.run("state.prefs.dateFormat"), "yyyy-mm-dd");
      assert.strictEqual(f.document.getElementById("status").classList.contains("error"), false);
      assert.ok(!f.document.getElementById("status").textContent.includes("Unsupported channel"));
    } finally {
      f.close();
    }
  }

  // 2. Window::Reader opens local archive message (__morrow_local__) without calling mail:localFolders.
  {
    const invoked = [];
    const f = createBootDomFixture({
      role: "reader",
      url: "https://fixture.invalid/?role=reader",
      invoke: (channel, payload) => {
        invoked.push(channel);
        if (FORBIDDEN_READER_CHANNELS.has(channel) || !ALLOWED_READER_BOOT_CHANNELS.has(channel)) {
          return Promise.reject(new Error("Unsupported channel"));
        }
        if (channel === "mail:listAccounts") return Promise.resolve({ success: true, data: [] });
        if (channel === "config:getTheme") return Promise.resolve("light");
        if (channel === "morrow:configGetAccent") return Promise.resolve("#193C34");
        if (channel === "mail:openEmail") {
          return Promise.resolve({
            success: true,
            data: {
              email: {
                id: payload.emailId,
                accountId: "__morrow_local__",
                folderId: "local-folder:archive",
                subject: "Archived Local Receipt",
                from: "Archive <archive@example.test>",
                date: "2026-12-09T08:00:00Z",
                textBody: "Local copy body",
                unread: false,
                bodyComplete: true,
                bodyEpoch: 0,
                bodyVersion: 0,
              },
            },
          });
        }
        return Promise.resolve(null);
      },
    });
    try {
      f.window.morrow.pullReaderSeed = async () => {
        invoked.push("reader:pullSeed");
        return { accountId: "__morrow_local__", messageId: "loc-1", keepUnread: true };
      };
      await f.run("bootReaderWindow()");
      assert.ok(!invoked.includes("mail:localFolders"));
      assert.match(f.document.getElementById("reader").textContent, /Local copy body/);
      assert.strictEqual(f.document.getElementById("status").classList.contains("error"), false);
    } finally {
      f.close();
    }
  }

  // 3. Window::Translate boot calls only config:getTheme, morrow:configGetAccent, and translate:pullSeed.
  {
    const invoked = [];
    const gates = {};
    const f = createBootDomFixture({
      role: "translate",
      url: "https://fixture.invalid/?role=translate",
      invoke: (channel) => {
        invoked.push(channel);
        if (channel === "config:getTheme") return Promise.resolve("light");
        if (channel === "morrow:configGetAccent") return Promise.resolve("#193C34");
        return Promise.reject(new Error("Unsupported channel"));
      },
    });
    try {
      f.window.morrow.pullTranslateSeed = () => new Promise((resolve) => {
        invoked.push("translate:pullSeed");
        gates.seed = () => resolve({
          seq: 1,
          reqId: "tr-1",
          subject: "Hello",
          language: "Japanese",
          original: "Original text",
          translated: "Translated text",
          error: "",
          pending: false,
          current: 1,
          total: 1,
        });
      });
      const bootPromise = f.run("bootTranslateWindow()");
      await domTick();
      assert.ok(invoked.includes("config:getTheme"));
      assert.ok(invoked.includes("morrow:configGetAccent"));
      assert.ok(invoked.includes("translate:pullSeed"));
      gates.seed();
      await bootPromise;
      assert.deepStrictEqual(new Set(invoked), new Set(["config:getTheme", "morrow:configGetAccent", "translate:pullSeed"]));
      assert.match(f.document.getElementById("reader").textContent, /Translated text/);
      assert.strictEqual(f.document.getElementById("status").classList.contains("error"), false);
    } finally {
      f.close();
    }
  }
}

checkGoogleOauthDocs();
checkInboxRulesUi();
require("./check-bake-google-oauth").run();
require("./check-bot-setup-ux").run();
require("./check-local-paths").run();

checkFetchedModelChooser()
  .then(() => checkRfS4Regressions())
  .then(() => checkSecondaryWindowBootAllowlists())
  .then(() => require("./check-project-license").run())
  .then(() => require("./check-ux-workflows").run())
  .then(() => require("./check-agent-run-history").run())
  .then(() => require("./check-compose-recovery").run())
  .then(() => require("./check-dialog-feedback").run())
  .then(() => require("./check-search-scope").run())
  .then(() => require("./check-sync-and-reader-ux").run())
  .then(() => require("./check-ui-motion-and-sync-overlap").run())
  .then(() => require("./check-rules-context").run())
  .then(() => require("./check-ux-remainder").run())
  .then(() => require("./check-r20-w1-renderer-ux-perf").run())
  .catch((error) => {
    console.error(error);
    process.exit(1);
  });
