const assert = (condition, message) => { if (!condition) throw new Error(message); };
const wait = async (predicate, message) => {
  for (let i = 0; i < 160; i++) {
    const value = predicate();
    if (value) return value;
    await new Promise(resolve => setTimeout(resolve, 50));
  }
  throw new Error(message + " / " + document.querySelector("#status")?.textContent);
};
const visible = element => element?.checkVisibility() && element.getBoundingClientRect().width > 0;
const rejection = (channel, payload) => morrow.invoke(channel, payload).then(
  () => "", error => error.message,
);

assert(document.title === "Morrow Mail" && typeof boot === "function", "Expected the real renderer");
await wait(() => typeof notificationShellReady !== "undefined" && notificationShellReady, "Renderer did not boot");
assert(!document.querySelector("dialog[open]"), "A dialog is covering the renderer");
await wait(() => document.documentElement.dataset.theme === "dark", "Saved theme did not reach the renderer");
assert(await morrow.invoke("config:getTheme", { theme: "light" }) === "dark", "Theme read did not use the profile");
assert(await rejection("config:setTheme", "light") === "Unsupported channel", "Theme write admitted");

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
  const element = document.querySelector('#reader .body.is-plain[aria-label="Message body"]');
  return visible(element) && element;
}, "Fixture Reader body did not render");
assert(body.innerText === "Synthetic Reader body — 多語 🌱", "Fixture Reader body mismatch");

assert(document.querySelector('#folders button[aria-current="true"]')?.dataset.folderId === "fixture-archive",
  "Fixture Archive was not selected");
const listPayload = { accountId: "populated", folderId: "fixture-archive" };
const openPayload = { accountId: "populated", emailId: "fixture-message" };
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
return "Saved theme applied; sync status delivered and unsubscribed; Templates rows, Unicode/HTML preview, empty list, mailbox errors and rejected unsupported channels; Reader fixture passed (sidebar folder, selected mail, exact body)";
