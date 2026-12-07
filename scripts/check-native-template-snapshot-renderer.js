// Staged only for acceptance. The app uses its regular renderer and preload.
(async () => {
  const report = document.createElement("output");
  report.role = "status";
  Object.assign(report.style, {
    position: "fixed", top: "0", left: "0", zIndex: "99999", padding: "8px",
    background: "white", color: "black",
  });
  document.body.append(report);
  const assert = (ok, message) => { if (!ok) throw new Error(message); };
  const wait = async (read, message) => {
    for (let attempt = 0; attempt < 160; attempt++) {
      const value = read();
      if (value) return value;
      await new Promise(resolve => setTimeout(resolve, 50));
    }
    throw new Error(message);
  };
  const list = accountId => morrow.invoke("mail:listTemplates", { accountId });
  try {
    await wait(() => notificationShellReady, "Renderer startup timed out");
    document.querySelector("#rail-templates").click();
    const rows = await wait(() => {
      const buttons = [...document.querySelectorAll("#templates-list button")];
      const status = document.querySelector("#templates-status");
      assert(!status.classList.contains("error"), status.textContent);
      return buttons.length && buttons;
    }, "Templates did not render");
    assert(rows.map(row => row.textContent).join("|") === "Brief|brief|Weekly follow-up" &&
      rows.every(row => row.getBoundingClientRect().width > 0), "Wrong visible SQLite templates or sort order");
    rows[0].click();
    assert(document.querySelector("#template-subject").textContent === "核對資料 📬" &&
      document.querySelector("#template-preview strong")?.textContent === "攞齊 & 核對", "Unicode or formatting lost");
    const empty = await list("empty");
    assert(empty.success && Array.isArray(empty.data) && !empty.data.length, "Empty mailbox exposed rows");
    for (const id of ["foreign", "Populated", 1]) {
      const reply = await list(id);
      assert(!reply.success && reply.error?.code === "template_mailbox" && !("data" in reply), "Wrong mailbox admitted");
    }
    for (const channel of ["mail:saveTemplate", "mail:deleteTemplate", "mail:listFromNetwork"]) {
      const error = await morrow.invoke(channel, { accountId: "populated" }).then(() => "", failure => failure.message);
      assert(error === "Unsupported channel", `Unexpected admission of ${channel}`);
    }
    report.textContent = "Native SQLite Templates PASS: visible ordering, Unicode, empty and rejected mailboxes, read-only bridge";
  } catch (error) {
    report.textContent = `Native SQLite Templates FAIL: ${error.message}`;
  }
})();
