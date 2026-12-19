// Runs inside the real WKWebView with an isolated SQLite mailbox and native IPC.
return (async () => {
  const wait = async (predicate, message) => {
    for (let i = 0; i < 130; i++) {
      if (predicate()) return;
      await new Promise(resolve => setTimeout(resolve, 30));
    }
    throw new Error(message);
  };
  const assert = (condition, message) => { if (!condition) throw new Error(message); };
  const rows = () => [...$("message-list").querySelectorAll(".message-row")].map(row => row.mailMessage);
  const rowIds = () => rows().map(row => row.id).join(",");
  const change = (id, value) => {
    $(id).value = value;
    $(id).dispatchEvent(new Event("change", { bubbles: true }));
  };
  const nativeCall = call;
  function holdReply(matches) {
    let resolveReceived;
    let release;
    const received = new Promise(resolve => { resolveReceived = resolve; });
    const gate = new Promise(resolve => { release = resolve; });
    call = async (channel, params) => {
      const data = await nativeCall(channel, params);
      if (matches(channel, params)) {
        call = nativeCall;
        resolveReceived(data);
        await gate;
      }
      return data;
    };
    return { received, release };
  }

  await wait(() => notificationShellReady && state.accounts.some(row => row.id === "syn-live")
    && !state.listLoading && rows().length, "Synthetic Inbox did not render");
  for (const id of ["changelog", "setup-guide"]) if ($(id)?.open) $(id).close();

  const outboxReply = holdReply((channel, params) => channel === "mail:listScheduled" && params.outbox && params.includeRows);
  document.querySelector('[data-testid="outbox"]').click();
  assert($("list-title").textContent === "Outbox" && !rows().length
    && $("message-list").querySelector(".list-pending"), "Outbox must immediately replace the Inbox rows with a loader");
  const outboxData = await outboxReply.received;
  assert(outboxData.rows.length === 0, "Synthetic Outbox must be empty");
  outboxReply.release();
  await wait(() => !state.listLoading && $("list-title").textContent === "Outbox", "Outbox did not finish loading");
  assert(!rows().length && !$("message-list").querySelector(".list-pending"), "Outbox showed stale rows or a loader");

  await selectFolder("syn-live", "INBOX", { offset: 0 });
  change("search-account", "syn-live");
  $("search-query").value = "invoice";
  const invoiceReply = () => holdReply((channel, params) => channel === "mail:searchLocal" && params.accountId === "syn-live");
  const firstReply = invoiceReply();
  const firstSearch = applySearch();
  const invoiceRows = await firstReply.received;
  assert(invoiceRows.length === 1 && invoiceRows[0].id === "msg-1", "Expected a single invoice in the first account");
  $("search-date-from").value = "2026-08-01";
  $("search-date-through").value = "2026-07-01";
  change("search-account", "syn-other");
  assert($("search-dates-error").textContent && state.searchAccountId === "syn-live", "Invalid dates committed an account change");
  firstReply.release();
  await firstSearch;
  assert(rowIds() === "msg-1" && $("list-coverage").textContent.includes("Synthetic Live")
    && !$("list-coverage").textContent.includes("Other Account"), "A delayed invoice was attributed to the wrong account");
  assert($("search-account").value === "syn-other" && $("saved-search-add").hidden, "Unapplied scope can be saved");
  $("saved-search-name").value = "Invalid scope fixture";
  $("saved-search-form").requestSubmit();
  assert(!window.morrowMailRetrieval.read().some(entry => entry.name === "Invalid scope fixture"), "An invalid scope was saved");

  $("search-date-from").value = "";
  $("search-date-through").value = "";
  change("search-folder", "INBOX");
  await applySearch();
  assert(!rows().length && $("list-coverage").textContent.includes("Other Account"), "Valid search used the previous account");
  $("saved-search-add").click();
  $("saved-search-name").value = "Other mailbox invoices";
  $("saved-search-form").requestSubmit();
  const saved = window.morrowMailRetrieval.read().find(entry => entry.name === "Other mailbox invoices");
  assert(saved?.accountId === "syn-other" && saved.query === "invoice"
    && saved.folderId === "INBOX", "Saved search lost the completed request scope");

  await selectFolder("syn-live", "INBOX", { offset: 0 });
  const lateReply = invoiceReply();
  change("search-account", "syn-live");
  $("search-query").value = "invoice";
  const lateSearch = applySearch();
  await lateReply.received;
  await selectFolder("syn-other", "INBOX", { offset: 0 });
  lateReply.release();
  await lateSearch;
  assert(!$("list-title").textContent.startsWith("Search:") && !rows().length && $("saved-search-add").hidden,
    "A late search reply overwrote the newly selected account");

  await selectAggregateMail("unread");
  assert(state.allInboxUnreadOnly && rows().length && rows().every(row => row.unread), "Unread view must filter before search");
  change("search-account", "syn-live");
  $("search-query").value = "followup";
  await applySearch();
  assert(rowIds() === "msg-2" && !rows()[0].unread, "Unread view hid a read search match");
  $("list-filter").value = "absent";
  $("list-filter").dispatchEvent(new Event("input"));
  assert(!rows().length, "An explicit filter must still narrow search results");

  const archiveReply = holdReply((channel, params) => channel === "mail:listFromCache"
    && params.accountId === "syn-live" && params.folderId === "Archive");
  const slowArchive = selectFolder("syn-live", "Archive", { offset: 0 });
  assert(!rows().length && $("message-list").querySelector(".list-pending"), "Archive must clear old rows while loading");
  await archiveReply.received;
  await selectFolder("syn-live", "INBOX", { offset: 0 });
  const inbox = rowIds();
  assert(inbox && inbox.includes("msg-1"), "Inbox must have rendered before the Archive reply");
  archiveReply.release();
  await slowArchive;
  assert($("list-title").textContent === "Inbox" && rowIds() === inbox, "Late Archive reply overwrote the Inbox");

  return "Search scope, unread results, Outbox navigation and late replies passed";
})();
