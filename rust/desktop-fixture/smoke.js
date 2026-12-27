const assert = (condition, message) => { if (!condition) throw new Error(message); };
const wait = async (predicate, message) => {
  for (let i = 0; i < 160; i++) {
    const value = await predicate();
    if (value) return value;
    await new Promise(resolve => setTimeout(resolve, 50));
  }
  throw new Error(message + " / " + document.querySelector("#status")?.textContent);
};
const visible = element => element?.checkVisibility() && element.getBoundingClientRect().width > 0;
const rejection = (channel, payload) => morrow.invoke(channel, payload).then(
  () => "", error => error.message,
);

const readerBody = '#reader .body.is-plain[aria-label="Message body"]';
const expectedBody = "Synthetic Reader body — 多語 🌱";
const openPayload = { accountId: "populated", emailId: "fixture-message" };
const readerSeed = { accountId: openPayload.accountId, messageId: openPayload.emailId };

const translateSeed = label => ({
  reqId: "translate-" + label,
  subject: "  Translate\n " + label + " 🌱  ",
  language: "  中文  ",
  original: "Original " + label + "\u0000\n" + "測".repeat(5000),
  nodeIds: [" n1 ", "n2", "n1", null],
});

if (location.search === "?role=translate") {
  const snap = await morrow.pullTranslateSeed();
  const label = snap.reqId === "translate-first" ? "first" : "second";
  const original = "Original " + label + "\n" + "測".repeat(5000);
  assert(snap.reqId === "translate-" + label && snap.subject === "Translate " + label + " 🌱" &&
    snap.language === "中文" && snap.original === original && snap.seq === 1 && snap.total === 2,
    "Translate seed or origin did not match");
  await wait(() => document.documentElement.dataset.window === "translate" &&
    document.querySelector("[data-role='original']")?.textContent === original, "Translate role did not render the seed");
  assert(await rejection("compose:pullSeed") === "Unsupported channel" &&
    await rejection("reader:pullSeed") === "Unsupported channel" &&
    await rejection("mail:listTemplates", {}) === "Unsupported channel" &&
    await rejection("translate:open", translateSeed(label)) === "Unsupported channel" &&
    await rejection("translate:report", { reqId: snap.reqId, type: "done" }) === "Unsupported channel",
    "Translate admitted another role's channels");
  const updates = [];
  const off = morrow.on("translate:update", update => updates.push(update));
  const unsubscribe = morrow.on("translate:update", () => updates.push(null));
  unsubscribe();
  await morrow.invoke("translate:smokeWindow");
  await wait(() => updates.at(-1)?.pending === false, "Translate update did not reach its window");
  off();
  assert(updates.every((value, i) => value?.reqId === snap.reqId && value.seq === i + 2),
    "Translate updates leaked between windows, arrived out of order, or ignored unsubscribe");
  const latest = await morrow.pullTranslateSeed();
  if (label === "first") {
    assert(updates.length === 4 && latest.current === 1 && latest.translated === "一\n\n二",
      "Translate progress or seed node ordering changed");
    assert(document.querySelector("[data-role='translated']").textContent === latest.translated,
      "Translate result did not render");
  } else {
    assert(updates.length === 1 && latest.error === "Synthetic translation error" &&
      document.querySelector("[data-role='translate-error']").textContent === latest.error,
      "Translate error did not render");
  }
  return "Standalone Translate passed";
}

if (location.search === "?role=reader") {
  const body = await wait(() => {
    const element = document.querySelector(readerBody);
    return visible(element) && element;
  }, "Standalone Reader body did not render");
  assert(window === window.top && document.documentElement.dataset.window === "reader" &&
    !location.hash, "Expected the standalone Reader document");
  assert(body.innerText.trim() === expectedBody, "Standalone Reader Unicode body mismatch");
  const seed = await morrow.pullReaderSeed();
  assert(seed.accountId === readerSeed.accountId && seed.messageId === readerSeed.messageId,
    "Standalone Reader seed mismatch");
  assert(document.title === "Native fixture message — Morrow Mail", "Standalone Reader title mismatch");
  assert(!document.querySelector('#reader [data-action="open-in-new-window"]'), "Reader exposed its own open control");
  assert(await rejection("mail:openEmail", { ...openPayload, accountId: "other" }) === "Unknown fixture message" &&
    await rejection("mail:openEmail", { ...openPayload, emailId: "other" }) === "Unknown fixture message",
    "Reader admitted a mismatched account or message");
  assert(await rejection("mail:markRead", { ...openPayload, isRead: true }) === "Unsupported channel",
    "Reader admitted a write");
  assert(await rejection("mail:listFromCache", { accountId: "populated", folderId: "fixture-archive" }) === "Unsupported channel" &&
    await rejection("mail:listTemplates", { accountId: "populated" }) === "Unsupported channel" &&
    await rejection("mail:listImapSmtpPresets") === "Unsupported channel" &&
    await rejection("mail:getSyncStatus") === "Unsupported channel", "Reader admitted shell-only reads");
  assert(await morrow.openReaderWindow(readerSeed).then(() => "", error => error.message) === "Unsupported channel",
    "Reader opened another window");
  assert(await morrow.pullComposeSeed() === null && await morrow.setComposeTitle("Cannot rename") === false,
    "Reader received Compose-only state");
  assert(await morrow.pullTranslateSeed() === null, "Reader received Translate state");
  return "Standalone Reader passed";
}

if (location.search === "?role=compose") {
  const seed = await morrow.pullComposeSeed();
  const first = seed.subject === "Compose one 🌱";
  const label = first ? "one" : "two";
  assert(first || seed.subject === "Compose two 🌱", "Compose received the wrong seed");
  assert(seed.custom.value === label && seed.custom.detail.length === 5000 && seed.draftBodyEpoch === undefined, "Compose seed copy or draft authority mismatch");
  seed.custom.value = "changed in child";
  assert((await morrow.pullComposeSeed()).custom.value === label, "Compose pull exposed a mutable seed");
  await wait(() => document.documentElement.dataset.window === "compose" &&
    document.querySelector("#compose").open && !state.composeInitializing,
    "Standalone Compose dialog did not open");
  assert(window === window.top && document.querySelector("#compose-subject").value === seed.subject &&
    document.querySelector("#compose-body").value === "Synthetic draft " + label, "Compose did not render its own seed");
  assert(await morrow.pullReaderSeed().then(() => "", error => error.message) === "Unsupported channel" &&
    await rejection("mail:listTemplates", { accountId: "populated" }) === "Unsupported channel" &&
    await rejection("mail:saveTemplate", {}) === "Unsupported channel", "Compose admitted unrelated channels");
  assert(await morrow.setComposeTitle({ title: "ignored" }), "Compose title update was refused");
  assert(await morrow.invoke("compose:smokeWindow") === "New message — Morrow Mail",
    "Non-string title reached the native caption");
  let deliveries = 0;
  const off = morrow.on("compose:requestClose", (...args) => { if (args.length === 1 && args[0] === undefined) deliveries++; });
  const unsubscribe = morrow.on("compose:requestClose", () => { deliveries += 100; });
  unsubscribe();
  await morrow.setComposeTitle("  Ready " + label + "  ");
  const review = document.querySelector("#compose-close-review");
  await wait(() => review.open && deliveries === 1, "Native close did not request renderer review exactly once");
  if (first) {
    document.querySelector("#draft-close-keep").click();
    await wait(() => !review.open && !composeWindowClosing, "Keep editing did not settle");
    assert(document.querySelector("#compose").open, "Keep editing closed Compose");
    await morrow.setComposeTitle("Kept one");
    await wait(() => review.open && deliveries === 2, "Second native close did not request review");
  }
  off();
  document.querySelector("#draft-close-discard").click();
  assert(await morrow.pullTranslateSeed() === null &&
    await rejection("translate:report", { reqId: "translate-first" }) === "Unsupported channel",
    "Compose received Translate state or admitted a report");
  return "Standalone Compose passed";
}

assert(document.title === "Morrow Mail" && typeof boot === "function", "Expected the real renderer");
await wait(() => typeof notificationShellReady !== "undefined" && notificationShellReady, "Renderer did not boot");
assert(!document.querySelector("dialog[open]"), "A dialog is covering the renderer");
await wait(() => document.documentElement.dataset.theme === "dark", "Saved theme did not reach the renderer");
assert(await morrow.invoke("config:getTheme", { theme: "light" }) === "dark", "Theme read did not use the profile");
assert(await rejection("config:setTheme", "light") === "Unsupported channel", "Theme write admitted");

const expectedPresets = [
  ["gmail", "Gmail"],
  ["outlook", "Outlook"],
  ["icloud", "iCloud"],
  ["yahoo", "Yahoo"],
  ["yahoo_jp", "Yahoo! Japan"],
  ["fastmail", "Fastmail"],
  ["qq", "QQ Mail"],
  ["naver", "Naver"],
  ["daum", "Daum"],
  ["hanmail", "Hanmail"],
  ["kakao", "Kakao"],
  ["aol", "AOL"],
  ["zoho", "Zoho"],
];
const presets = await morrow.invoke("mail:listImapSmtpPresets");
assert(presets.success === true && Array.isArray(presets.data) &&
  presets.data.length === expectedPresets.length &&
  presets.data.every((card, i) => Object.keys(card).length === 3 && card.profile === expectedPresets[i][0] &&
    card.displayName === expectedPresets[i][1] && card.credentialKind === "password"),
  "IMAP/SMTP preset metadata differs from the Electron catalog");

document.querySelector("#settings-open").click();
assert(document.querySelector("#settings").open, "Settings did not open");
document.querySelector("#settings-tab-mailbox").click();
const addMailbox = await wait(() => {
  const button = document.querySelector("#connect-open");
  return visible(button) && button;
}, "Add mailbox control is hidden");
addMailbox.click();
const connect = document.querySelector("#connect");
const otherProvider = document.querySelector("#connect-imap");
otherProvider.querySelector("summary").click();
const profile = document.querySelector("#profile");
assert(connect.open && otherProvider.open && visible(profile), "Other email provider controls did not open");
await wait(() => profile.options.length > 0, "IMAP/SMTP preset choices did not render");
assert(JSON.stringify(Array.from(profile.options, option => [option.value, option.textContent])) ===
  JSON.stringify([...expectedPresets, ["custom", "Custom IMAP / SMTP"]]), "Rendered preset choices differ from Electron");

const customFields = document.querySelector("#custom-fields");
const passwordHint = document.querySelector("#password-hint");
assert(profile.value === "custom", "Add mailbox did not default to Custom");
profile.value = "yahoo_jp";
profile.dispatchEvent(new Event("change", { bubbles: true }));
assert(profile.value === "yahoo_jp" && !visible(customFields) && visible(passwordHint) &&
  passwordHint.textContent.includes("Yahoo needs an app password"), "Yahoo! Japan selection controls mismatch");
profile.value = "custom";
profile.dispatchEvent(new Event("change", { bubbles: true }));
assert(profile.value === "custom" && visible(document.querySelector("#imap-host")) &&
  visible(document.querySelector("#smtp-host")) && !visible(passwordHint), "Custom selection controls mismatch");

document.querySelector("#connect-close").click();
await wait(() => !connect.open, "Add mailbox dialog did not close");
document.querySelector("#settings-close").click();
await wait(() => !document.querySelector("dialog[open]"), "Settings dialog did not close");
const mailTab = document.querySelector("#rail-mail");
if (mailTab.getAttribute("aria-current") !== "page") mailTab.click();
assert(mailTab.getAttribute("aria-current") === "page" && visible(document.querySelector("#shell")),
  "Mail tab was not restored");

const delivered = [];
const listener = data => delivered.push(data);
const unsubscribe = morrow.on("mail:syncStatus", listener);
const unsubscribeOther = morrow.on("mail:syncStatus", listener);
let unsupportedEvents = 0;
const unsubscribeUnsupported = morrow.on("mail:emailsUpdated", () => unsupportedEvents++);
const syncRead = () => morrow.invoke("mail:getSyncStatus");
const previousSync = state.sync;
const syncReply = await syncRead();
assert(syncReply.success && syncReply.data === null, "Sync status read reply changed");
await wait(() => state.sync !== previousSync && delivered.length > 0, "Sync event did not reach the renderer");
assert(delivered.length === 2 && delivered.every(data => data.accountId === "populated" &&
  data.state === "done" && data.message === "Fixture folder checked"), "Sync event delivery mismatch");
assert(state.sync !== previousSync && state.sync.message === "Fixture folder checked",
  "Renderer did not apply the sync event");
unsubscribe();
unsubscribe();
const firstSync = state.sync;
await syncRead();
await wait(() => state.sync !== firstSync, "Sync event stopped after one unsubscribe");
assert(delivered.length === 3 && unsupportedEvents === 0, "Unsubscribe or event allowlist mismatch");
unsubscribeOther();
unsubscribeUnsupported();
const secondSync = state.sync;
await syncRead();
await wait(() => state.sync !== secondSync, "Renderer's listener was removed");
assert(delivered.length === 3, "Removed listener received a sync event");

const mailRow = '#message-list [data-account-id="populated"][data-folder-id="fixture-archive"][data-email-id="fixture-message"] button.message';
const folder = document.querySelector('#folders button[data-account-id="populated"][data-folder-id="fixture-archive"]');
assert(visible(folder) && !folder.hasAttribute("aria-current") && !document.querySelector(mailRow),
  "Expected the fixture Archive to be visible and unopened");
folder.click();
const row = await wait(() => {
  const button = document.querySelector(mailRow);
  return visible(button) && button;
}, "Fixture mail row did not render");
assert(!row.classList.contains("unread"), "Fixture mail row is unread");
assert(!document.querySelector('#reader [aria-label="Message body"]'), "Reader opened before the row click");
row.click();
const body = await wait(() => {
  const element = document.querySelector(readerBody);
  return visible(element) && element;
}, "Fixture Reader body did not render");
if (body.innerText.trim() !== expectedBody) {
  const companion = window.morrowCursorCompanion?.getDebugState?.();
  assert(
    false,
    `Fixture Reader body mismatch (innerText=${JSON.stringify(body.innerText)}, ` +
    `textContent=${JSON.stringify(body.textContent)}, ` +
    `viewport=${window.innerWidth}x${window.innerHeight}, ` +
    `popoverOpen=${companion ? companion.popoverOpen : "n/a"})`,
  );
}

assert(document.querySelector('#folders button[aria-current="true"]')?.dataset.folderId === "fixture-archive",
  "Fixture Archive was not selected");
const listPayload = { accountId: "populated", folderId: "fixture-archive" };
const page = await morrow.invoke("mail:listFromCache", listPayload);
const summary = page.data?.emails?.[0];
assert(page.success && summary?.id === openPayload.emailId && summary.unread === false &&
  !("textBody" in summary) && !("htmlBody" in summary), "Fixture list summary mismatch");
assert(await rejection("mail:listFromCache", { ...listPayload, accountId: "other" }) === "Unknown fixture folder" &&
  await rejection("mail:listFromCache", { ...listPayload, folderId: "other" }) === "Unknown fixture folder",
  "Unexpected fixture folder admitted");
assert(await rejection("mail:openEmail", { ...openPayload, accountId: "other" }) === "Unknown fixture message" &&
  await rejection("mail:openEmail", { ...openPayload, emailId: "other" }) === "Unknown fixture message",
  "Unexpected fixture message admitted");
assert(await rejection("mail:listFromNetwork", listPayload) === "Unsupported channel", "Network list admitted");
assert(await rejection("mail:markRead", { ...openPayload, isRead: true }) === "Unsupported channel", "Read-state write admitted");

assert(await rejection("reader:pullSeed") === "Unsupported channel", "Shell received a Reader seed");
assert(await rejection("reader:open", { ...readerSeed, accountId: "other" }) === "Unknown fixture message" &&
  await rejection("reader:open", { ...readerSeed, messageId: "other" }) === "Unknown fixture message",
  "Shell admitted an invalid Reader seed");
const waitForReaderClose = async count => {
  for (let i = 0; i < 160; i++) {
    if (await morrow.invoke("reader:smokeStatus") === count) return;
    await new Promise(resolve => setTimeout(resolve, 50));
  }
  throw new Error("Native Reader did not close after smoke " + count);
};
const openReader = document.querySelector('#reader [data-action="open-in-new-window"]');
if (!visible(openReader)) document.querySelector("#compact-reader-view-open")?.click();
assert(visible(openReader), "Reader toolbar open control is hidden");
openReader.click();
await waitForReaderClose(1);
assert(location.search === "" && document.title === "Morrow Mail" &&
  document.querySelector(readerBody)?.innerText.trim() === expectedBody, "Main window changed after closing the Reader");

const previousMailView = state.prefs.mailView;
state.prefs.mailView = { ...previousMailView, layout: "window" };
document.querySelector(mailRow).dispatchEvent(new MouseEvent("dblclick", { bubbles: true, detail: 2 }));
await waitForReaderClose(2);
state.prefs.mailView = previousMailView;

const rail = document.querySelector("#rail-templates");
assert(visible(rail), "Templates control is hidden");
rail.click();
const rows = await wait(() => {
  const status = document.querySelector("#templates-status")?.textContent;
  assert(status !== "Templates helper failed", status);
  const buttons = [...document.querySelectorAll("#templates-list button")];
  return buttons.length === 2 && buttons.every(visible) && buttons;
}, "Templates rows did not render");
assert(rows.map(row => row.textContent).join(",") === "alpha,Zulu", "Unexpected template rows");
rows[0].click();
const preview = await wait(() => document.querySelector("#template-preview strong"), "Preview missing");
assert(visible(preview) && preview.textContent === "Two & 三", "Formatted preview mismatch");
assert(document.querySelector("#template-subject").textContent === "多語 🌱", "Unicode subject mismatch");

const empty = await morrow.invoke("mail:listTemplates", { accountId: "empty" });
assert(empty.success && Array.isArray(empty.data) && empty.data.length === 0, "Empty list mismatch");
const unknown = await morrow.invoke("mail:listTemplates", { accountId: "unknown" });
assert(unknown.success === false && unknown.error?.code === "template_mailbox" &&
  unknown.error.status === 0 && unknown.error.retryable === false &&
  unknown.error.message === "Choose a connected mailbox for templates.", "Mailbox error mismatch");
const malformed = await morrow.invoke("mail:listTemplates", { accountId: 1 });
assert(malformed.success === false && Object.keys(unknown.error).every(key =>
  malformed.error?.[key] === unknown.error[key]), "Malformed mailbox error mismatch");
assert(await rejection("mail:listTemplates", { accountId: "x".repeat(4096) }) === "Invalid bridge request",
  "Oversized bridge request admitted");
assert(await rejection("mail:saveTemplate", {}) === "Unsupported channel", "Write admitted");
assert(await rejection("morrow:configGetUnknown", {}) === "Unsupported channel", "Unknown read admitted");
assert(await morrow.pullComposeSeed() === null && await morrow.setComposeTitle("Cannot rename") === false,
  "Main window received Compose-only state");
assert(morrow.allowComposeClose() === undefined, "Close acknowledgement changed the preload ABI");
assert(await morrow.openComposeWindow([]).then(() => "", error => error.message) === "Compose could not be opened.",
  "Invalid Compose seed was admitted");
const composeSeed = label => ({
  title: "Initial " + label,
  subject: "Compose " + label + " 🌱",
  body: "Synthetic draft " + label,
  custom: { value: label, detail: "測".repeat(5000) },
  draftBodyEpoch: 123,
});
const original = composeSeed("one");
const first = await morrow.openComposeWindow(original);
original.custom.value = "changed in opener";
const second = await morrow.openComposeWindow(composeSeed("two"));
assert(first.ok && second.ok && Number.isSafeInteger(first.id) && first.id !== second.id,
  "Compose open did not return two live window IDs");
const caption = (id, close = false) => morrow.invoke("compose:smokeWindow", { id, close });
await wait(async () => (await caption(first.id)) === "Ready one — Morrow Mail" &&
  (await caption(second.id)) === "Ready two — Morrow Mail", "Both native Compose windows did not become ready");
await caption(first.id, true);
await wait(async () => (await caption(first.id)) === "Kept one — Morrow Mail", "Native close ignored Keep editing");
assert(await caption(second.id) === "Ready two — Morrow Mail", "First Compose close affected the second window");
await caption(first.id, true);
await caption(second.id, true);
await wait(async () => (await caption(first.id)) === null && (await caption(second.id)) === null,
  "Renderer close acknowledgements did not close both native Compose windows");
assert(await morrow.invoke("config:getTheme") === "dark", "Main window stopped responding after Compose closed");
assert(await morrow.pullTranslateSeed() === null, "Main received Translate state");
assert(await rejection("translate:open", { ...translateSeed("first"), reqId: "bad\u0000id" }) ===
  "That translation could not be opened.", "Translate accepted a malformed seed");
const firstTranslate = await morrow.openTranslateWindow(translateSeed("first"));
const secondTranslate = await morrow.openTranslateWindow(translateSeed("second"));
assert(firstTranslate.ok && secondTranslate.ok && firstTranslate.id !== secondTranslate.id,
  "Translate did not open two windows");
const translateStatus = (id, close = false) => morrow.invoke("translate:smokeWindow", { id, close });
await wait(async () => (await translateStatus(firstTranslate.id)) === "ready" &&
  (await translateStatus(secondTranslate.id)) === "ready", "Translate windows did not become ready");
const report = async (label, event) => {
  const reply = await morrow.reportTranslate({ reqId: "translate-" + label, ...event });
  assert(reply.success === true && reply.data === true, "Translate report acknowledgement changed");
};
await report("first", { type: "progress", current: 1, total: 2 });
await report("first", { type: "node", status: "success", nodeId: "n2", translatedText: "二" });
await report("first", { type: "node", status: "success", nodeId: "n1", translatedText: "一" });
await report("first", { type: "done" });
await wait(async () => (await translateStatus(firstTranslate.id)) === "passed", "First Translate smoke did not finish");
const replacement = await morrow.openTranslateWindow(translateSeed("first"));
assert(replacement.id !== firstTranslate.id, "Translate reused the replaced window ID");
await wait(async () => (await translateStatus(replacement.id)) === "ready" &&
  await translateStatus(firstTranslate.id) === null, "Translate did not replace the old request window");
await translateStatus(replacement.id, true);
await wait(async () => await translateStatus(replacement.id) === null, "Translate did not close");
await report("first", { type: "done" });
assert(await translateStatus(secondTranslate.id) === "ready", "First Translate close affected the second window");
await report("second", { type: "error", message: "Synthetic translation error" });
await wait(async () => (await translateStatus(secondTranslate.id)) === "passed", "Second Translate smoke did not finish");
await translateStatus(secondTranslate.id, true);
await wait(async () => await translateStatus(secondTranslate.id) === null, "Second Translate window did not close");
assert(await morrow.invoke("config:getTheme") === "dark", "Main window stopped responding after Translate closed");
return "Saved theme applied; sync status delivered and unsubscribed; Templates rows, Unicode/HTML preview, empty list, mailbox errors and rejected unsupported channels; Reader fixture passed (inline and two native windows, exact Unicode body, rejected child requests, main remained interactive); IMAP/SMTP presets, and Compose passed (two native windows, copied seeds, titles, role isolation, Keep editing and Discard); Translate passed (scoped seeds and updates, replacement, independent close)";
