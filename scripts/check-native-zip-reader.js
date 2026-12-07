"use strict";

(async () => {
  const assert = (value, message) => { if (!value) throw new Error(message); };
  const wait = async (read, message) => {
    const deadline = performance.now() + 10_000;
    do {
      const found = read();
      if (found) return found;
      await new Promise(resolve => setTimeout(resolve, 50));
    } while (performance.now() < deadline);
    throw new Error(message);
  };
  const seed = { accountId: "populated", messageId: "catalog-message", keepUnread: true };
  const args = { ...seed, emailId: seed.messageId, attachmentId: "catalog", filename: "catalog.zip" };
  delete args.keepUnread;
  const preview = payload => morrow.invoke("mail:previewAttachmentData", payload);
  if (location.search !== "?role=reader") {
    await wait(() => typeof notificationShellReady !== "undefined" && notificationShellReady, "Shell did not boot");
    const error = await preview(args).then(() => "", error => error.message);
    assert(error.includes("Unsupported channel"), "Main window admitted ZIP preview");
    assert((await morrow.openReaderWindow(seed)).ok, "Could not open native Reader");
    return;
  }

  const button = await wait(() => document.querySelector('button[aria-label="Preview catalog.zip"]'),
    "No catalog.zip Preview action");
  button.click();
  const cells = await wait(() => {
    const panel = document.querySelector("#attachment-preview-data");
    return !panel.hidden && panel.querySelectorAll("tbody td");
  }, "ZIP directory did not render");
  assert(document.querySelector("#attachment-preview").open && cells.length === 2 &&
    cells[0].textContent === "docs/聯絡表.csv" && cells[1].textContent === "4", "Wrong ZIP row");
  document.querySelector("#attachment-preview-close").click();
  assert(!document.querySelector("#attachment-preview").open, "Preview did not close");

  for (const change of [
    { accountId: "Populated", attachmentId: "foreign-account", filename: "foreign.zip" },
    { emailId: "other-message", messageId: "other-message", attachmentId: "foreign-message", filename: "foreign.zip" },
    { messageId: "other-message" },
    { attachmentId: "Catalog" },
    { filename: "CATALOG.ZIP" },
    { attachmentId: "foreign-account", filename: "foreign.zip" },
  ]) {
    const reply = await preview({ ...args, ...change });
    assert(reply.success === false && reply.error.code === "not-found", "Mismatched scope admitted");
  }
  const path = await preview({ ...args, path: "catalog.zip" });
  assert(path.success === false && path.error.code === "invalid", "Renderer path admitted");
  for (const [attachmentId, message] of [
    ["broken", "This ZIP directory is missing or malformed."],
    ["encrypted", "Encrypted, split and ZIP64 archives cannot be previewed."],
    ["entry-limit", "This ZIP exceeds the preview limit of 250 entries or 1 MiB of directory metadata."],
  ]) {
    const reply = await preview({ ...args, attachmentId, filename: attachmentId + ".zip" });
    assert(reply.success === false && reply.error.code === "invalid-data-preview" &&
      reply.error.message === message, "Wrong ZIP error for " + attachmentId);
  }
  document.title = "ZIP Reader PASS (1 row, 4 bytes; scope, path and limits)";
})().catch(error => {
  document.title = "ZIP Reader FAIL: " + error.message;
  const status = document.createElement("p");
  status.textContent = document.title;
  status.setAttribute("role", "alert");
  document.body.prepend(status);
  console.error(error);
});
