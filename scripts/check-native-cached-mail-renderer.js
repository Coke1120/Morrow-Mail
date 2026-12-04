// Staged only for acceptance. Use the regular renderer, preload and folder click.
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
  const scope = { accountId: "populated", folderId: "fixture-archive" };
  const invoke = (channel, payload) => morrow.invoke(channel, { ...scope, ...payload });
  const list = params => invoke("mail:listFromCache", params);
  try {
    await wait(() => notificationShellReady, "Renderer startup timed out");
    const folder = await wait(() => document.querySelector(
      '#folders button[data-account-id="populated"][data-folder-id="fixture-archive"]'
    ), "Archive did not render");
    folder.click();
    const rows = await wait(() => {
      const rows = [...document.querySelectorAll('#message-list [data-email-id] button.message')];
      return rows.length && rows;
    }, "SQLite rows did not render");
    assert(rows.map(row => row.closest("[data-email-id]").dataset.emailId).join() === "c,b,a" &&
      rows[1].textContent.includes("次序 📬") &&
      rows.every(row => row.getBoundingClientRect().width > 0), "Visible order or Unicode did not match");

    const files = document.querySelector("#list-has-files");
    const pageStatus = document.querySelector("#list-page-status");
    assert(!files.hidden && files.getAttribute("aria-pressed") === "false", "Archive filter unavailable");
    files.click();
    await wait(() => files.getAttribute("aria-pressed") === "true" &&
      pageStatus.textContent === "Filter results unavailable", "Unsupported attachment filter did not finish");
    files.click();
    await wait(() => files.getAttribute("aria-pressed") === "false" &&
      pageStatus.textContent === "1–3 / 3 downloaded" &&
      [...document.querySelectorAll("#message-list [data-email-id]")].map(row => row.dataset.emailId).join() === "c,b,a",
    "Clearing Has files did not restore the three Archive messages and page total");

    const first = await list({ cacheOnly: true, limit: 1 });
    const second = await list({ cacheOnly: true, limit: 1, offset: 1 });
    const last = await list({ cacheOnly: true, limit: 1, offset: 2 });
    const ascending = await list({ limit: 2, sortBy: "date", sortDirection: "asc" });
    assert(first.success && first.data.total === 3 && first.data.hasMoreInCache &&
      first.data.emails[0].id === "c" && second.data.emails[0].id === "b" &&
      second.data.geometry.aboveTop === 1 && last.data.emails[0].id === "a" &&
      last.data.total === 3 && !last.data.hasMoreInCache &&
      second.data.emails[0].unread && second.data.emails[0].hasBody &&
      !("textBody" in second.data.emails[0]) && !("htmlBody" in second.data.emails[0]) &&
      ascending.data.emails.map(row => row.id).join() === "a,b", "Offset, total, sort or message summary mismatch");

    const empty = await list({ folderId: "fixture-inbox", cacheOnly: false });
    const pastEnd = await list({ offset: 3 });
    assert(empty.success && empty.data.total === 0 && empty.data.emails.length === 0 &&
      pastEnd.data.total === 3 && !pastEnd.data.hasMore && pastEnd.data.emails.length === 0, "Empty page mismatch");

    for (const [channel, payload, expected] of [
      ["mail:listFromCache", { accountId: "Populated" }, "Unknown fixture folder"],
      ["mail:listFromCache", { accountId: 1 }, "Unknown fixture folder"],
      ["mail:listFromCache", { folderId: "Fixture-Archive" }, "Unknown fixture folder"],
      ["mail:listFromCache", { sortBy: "subject" }, "Unsupported cached mail page"],
      ["mail:listFromCache", { limit: 0 }, "Unsupported cached mail page"],
      ["mail:listFromCache", { filterUnread: true }, "Unsupported cached mail page"],
      ["mail:listFromCache", { cacheOnly: true, filterAttachments: true }, "Unsupported cached mail page"],
      ["mail:listFromCache", { cacheOnly: true, unexpected: true }, "Unsupported cached mail page"],
      ["mail:listFromCache", { cacheOnly: "true" }, "Unsupported cached mail page"],
      ["mail:listFromCache", { cacheOnly: null }, "Unsupported cached mail page"],
      ["mail:listFromNetwork", {}, "Unsupported channel"],
      ["mail:markRead", {}, "Unsupported channel"],
    ]) {
      const error = await invoke(channel, payload).then(() => "", failure => failure.message);
      assert(error === expected, `Unexpected reply for ${channel}: ${error}`);
    }
    report.textContent = "Native SQLite Cache PASS: Has files cleared, 3 Archive messages restored, date paging, exact scope, read-only";
  } catch (error) {
    report.textContent = `Native SQLite Cache FAIL: ${error.message}`;
  }
})();
