// Load after app.js only in the disposable renderer copy used for native acceptance.
(async () => {
  const report = document.createElement("output");
  report.role = "status";
  Object.assign(report.style, {
    position: "fixed", top: "0", left: "0", zIndex: "99999", padding: "8px",
    background: "white", color: "black",
  });
  document.body.append(report);
  try {
    const accountId = "__morrow_local__";
    const expected = [
      ["Archive", 0, 0], ["Trash", 0, 0], ["alpha", 0, 0], ["Zulu", 2, 1], ["香港 🌱 e\u0301", 0, 0],
    ];
    const assert = (ok, message) => { if (!ok) throw new Error(message); };
    for (let attempt = 0; attempt < 160 && !notificationShellReady; attempt++) {
      await new Promise(resolve => setTimeout(resolve, 50));
    }
    assert(notificationShellReady, "Morrow Mail startup did not complete");
    assert(state.localAccount?.id === accountId, "Startup did not load Local Folders");
    const rows = state.localAccount.folders.primary.map(folder =>
      [folder.name, folder.totalCount, folder.unreadCount]);
    assert(JSON.stringify(rows) === JSON.stringify(expected), "Startup folder order or counts differ");
    const heading = document.querySelector(".local-account-heading button.mailbox-account");
    assert(heading?.getAttribute("aria-expanded") === "true", "Sidebar Local Folders did not expand");
    const buttons = [...document.querySelectorAll(`#folders button.folder[data-account-id="${accountId}"]`)];
    for (const [name, , unread] of expected.slice(2)) {
      const button = buttons.find(row => row.querySelector(".name")?.textContent === name);
      assert(button?.getBoundingClientRect().width > 0, `Sidebar folder missing: ${name}`);
      assert(Number(button.querySelector(".count")?.textContent || 0) === unread,
        `Sidebar unread count differs: ${name}`);
    }
    const wrong = await morrow.invoke("mail:localFolders", { accountId: "foreign" });
    assert(wrong.success === false && wrong.error?.code === "email-gone", "Wrong mailbox accepted");
    const error = await morrow.invoke("mail:manageLocalFolder", { action: "create", name: "Denied" })
      .then(() => "", failure => failure.message);
    assert(error === "Unsupported channel", "Folder write accepted");
    report.textContent = "Native Local Folders PASS: startup ordering, counts, sidebar and read-only bridge";
  } catch (error) {
    report.textContent = `Native Local Folders FAIL: ${error.message}`;
  }
})();
