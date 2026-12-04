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
return "WKWebView Templates: visible rows, Unicode/HTML preview, empty list, mailbox error, invalid mailbox and rejected unsupported channels";
