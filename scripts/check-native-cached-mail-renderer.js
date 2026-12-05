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
  const threadScope = { accountId: scope.accountId, threadId: "inbox-message" };
  const invoke = (channel, payload) => morrow.invoke(channel, { ...scope, ...payload });
  const list = params => invoke("mail:listFromCache", params);
  const bodyText = () => document.querySelector('#reader .body.is-plain[aria-label="Message body"]')?.innerText;
  const reject = (channel, payload) => invoke(channel, payload).then(() => "", error => error.message);
  const firstBody = "First archived body — 歸檔 📬";
  const inboxUntil = "2099-01-01T00:00:00.000Z";
  const archiveUntil = "2099-01-02T00:00:00.000Z";
  const exactKeys = (value, keys) => Object.keys(value ?? {}).sort().join() === keys;
  const canonical = value => Array.isArray(value) ? value.map(canonical)
    : value && typeof value === "object"
      ? Object.fromEntries(Object.keys(value).sort().map(key => [key, canonical(value[key])])) : value;
  const checkConversation = async (id, snippets) => {
    await wait(() => {
      const items = [...document.querySelectorAll("#reader .thread-item")];
      return state.email?.id === id && items.length === snippets.length &&
        items.every((item, index) => item.checkVisibility() &&
          item.querySelector(".thread-snippet")?.textContent === snippets[index]);
    }, `Visible conversation mismatch for ${id}`);
  };
  const checkSnoozes = async (payload, expected) => {
    const reply = await morrow.invoke("mail:listSnoozed", payload);
    const records = reply?.data?.records;
    assert(exactKeys(reply, "data,success") && reply.success === true && exactKeys(reply.data, "records") &&
      Array.isArray(records) && records.length === expected.length && records.every((record, index) =>
        exactKeys(record, "accountId,snoozedUntil,state,threadId") && record.accountId === scope.accountId &&
        record.state === "snoozed" && record.threadId === expected[index][0] &&
        record.snoozedUntil === expected[index][1]), "Unexpected mail:listSnoozed payload");
  };
  const savedDate = date => [date.getDate(), date.getMonth() + 1, date.getFullYear()]
    .map(value => String(value).padStart(2, "0")).join("/");
  const timeChannel = "morrow:configGetTimeFormat";
  const timeFormat = nativeCacheElectronCases.find(test => test.channel === timeChannel).reply;
  const layoutChannel = "morrow:configGetMailView";
  const readingLayout = nativeCacheElectronCases.find(test => test.channel === layoutChannel).reply;
  const compactChannel = "morrow:configGetCompactMessageList";
  const compact = nativeCacheElectronCases.find(test => test.channel === compactChannel).reply;
  const chipsChannel = "morrow:configGetShowFolderChips";
  const showChips = nativeCacheElectronCases.find(test => test.channel === chipsChannel).reply;
  const hiddenChannel = "morrow:configGetMailHiddenColumns";
  const senderShown = !nativeCacheElectronCases.find(test => test.channel === hiddenChannel).reply.includes("sender");
  const chipStrip = document.querySelector("#list-chips");
  const chip = label => [...chipStrip.querySelectorAll("button.chip")].find(button => button.textContent === label);
  const checkCurrentChip = label => {
    const current = chipStrip.querySelectorAll('button[aria-current="true"]');
    assert(current.length === 1 && current[0] === chip(label), `Expected only the ${label} chip to be current`);
  };
  const savedTime = date => date.toLocaleTimeString([], {
    hour: "numeric", minute: "2-digit", hour12: timeFormat === "system" ? undefined : timeFormat === "12h",
  });
  const rejectTimeWrite = async () => {
    assert(await reject("morrow:configSetTimeFormat", { value: "24h" }) === "Unsupported channel",
      "Native time format accepted a write");
  };
  const checkReaderStamp = () => {
    const date = document.querySelector("#reader .reader-from time");
    const stamp = new Date(date?.dateTime);
    assert(date?.checkVisibility() && date.textContent === savedDate(stamp) + ", " + savedTime(stamp),
      "Reader did not display the saved date and time formats");
  };
  const checkInlineSnooze = (until) => {
    const menu = document.querySelector('#reader [data-action="snooze"]');
    const label = [...document.querySelectorAll("#reader p.meta")]
      .find(node => node.textContent.startsWith("Snoozed until "));
    assert(snoozedUntilOf(state.email) === until && menu?.options[0]?.textContent === (until ? "Snoozed" : "Snooze") &&
      (until ? label?.textContent === `Snoozed until ${shownWhen(new Date(until))}` : !label),
    `Inline Snooze indicator mismatch for ${state.email?.id}`);
  };
  try {
    if (location.search === "?role=reader") {
      await wait(() => bodyText() === firstBody, "Standalone Reader did not paint the selected SQLite body");
      assert(await morrow.invoke("morrow:configGetDateFormat") === "dd/mm/yyyy",
        "Standalone Reader did not read the saved date format");
      assert(await morrow.invoke(timeChannel) === timeFormat, "Standalone Reader time format differs from Electron");
      checkReaderStamp();
      await rejectTimeWrite();
      assert(await morrow.invoke(compactChannel) === compact, "Standalone Reader density reply differs from Electron");
      assert(await morrow.invoke(chipsChannel) === showChips, "Standalone Reader folder chips reply differs from Electron");
      assert(await reject(layoutChannel) === "Unsupported channel",
        "Standalone Reader accepted the Mail layout channel");
      assert(await reject(hiddenChannel) === "Unsupported channel",
        "Standalone Reader accepted the hidden columns channel");
      const seed = await morrow.pullReaderSeed();
      assert(seed.accountId === scope.accountId && seed.messageId === "a" &&
        document.title === "First — Morrow Mail", "Standalone Reader identity mismatch");
      assert(await reject("mail:openEmail", { emailId: "c" }) === "Unknown fixture message" &&
        await reject("mail:openEmail", { accountId: "Populated", emailId: "a" }) === "Unknown fixture message" &&
        await reject("mail:markRead", { emailId: "a" }) === "Unsupported channel",
      "Standalone Reader allowed another identity or a write");
      const snoozes = await invoke("mail:listSnoozed", {});
      assert(snoozes?.success === true && snoozes.data === null && snoozedUntilOf(state.email) === "",
        "Standalone Reader received account snoozes");
      for (const channel of ["mail:listThreadMessages", "mail:getLocalThreadMembers"]) {
        const error = await morrow.invoke(channel, { accountId: seed.accountId, threadId: "a", emailId: seed.messageId,
          headersOnly: true }).then(() => "", failure => failure.message);
        assert(error === "Unsupported channel", "Standalone Reader accepted a conversation read");
      }
      report.textContent = "Native SQLite Reader PASS: standalone Archive body and seed isolation";
      return;
    }
    await wait(() => notificationShellReady, "Renderer startup timed out");
    for (const { channel, params, reply } of nativeCacheElectronCases) {
      const native = await morrow.invoke(channel, params);
      assert(JSON.stringify(canonical(native)) === JSON.stringify(canonical(reply)),
        `Electron parity mismatch for ${channel} ${JSON.stringify(params)}`);
    }
    for (const { params, ...expected } of nativeCacheSenderCases) {
      const reply = await list(params);
      assert(reply.success === true, `Native Sender page failed for ${JSON.stringify(params)}`);
      const { emails, total, geometry, hasMoreInCache } = reply.data;
      const actual = { ids: emails.map(row => row.id), total, geometry, hasMoreInCache };
      assert(JSON.stringify(canonical(actual)) === JSON.stringify(canonical(expected)),
        `Electron Sender page mismatch for ${JSON.stringify(params)}`);
    }
    assert(await morrow.invoke("morrow:configSetMailHiddenColumns", senderShown ? ["sender"] : [])
      .then(() => "", failure => failure.message) === "Unsupported channel", "Native hidden columns accepted a write");
    const shell = document.querySelector("#shell");
    const layoutMenu = document.querySelector("#mail-view-open");
    await wait(() => shell.dataset.mailLayout === readingLayout.layout &&
      shell.style.getPropertyValue("--mail-list-height") === readingLayout.listHeight + "px",
    "Mail did not restore the saved reading layout and list height");
    layoutMenu.click();
    const checkedLayout = document.querySelector('[data-mail-view][aria-checked="true"]');
    assert(checkedLayout?.checkVisibility() && checkedLayout.dataset.mailView === readingLayout.layout,
      "Reading layout menu did not show the saved selection");
    layoutMenu.click();
    const layoutWrite = await morrow.invoke("morrow:configSetMailView", { layout: "bottom", listHeight: 320 })
      .then(() => "", failure => failure.message);
    assert(layoutWrite === "Unsupported channel", "Native reading layout accepted a write");
    const conversation = nativeCacheConversation !== "false";
    assert(await morrow.invoke("morrow:configGetConversationViewEnabled") === conversation &&
      state.prefs.conversation === conversation, "Native Mail conversation preference mismatch");
    for (const params of [{ threadId: threadScope.threadId }, { ...threadScope, accountId: "Populated" }]) {
      const reply = await morrow.invoke("mail:listThreadMessages", params);
      assert(reply.success === true && reply.data.length === 0, "Conversation escaped its account scope");
    }
    const invalidThread = await morrow.invoke("mail:listThreadMessages", { ...threadScope, headersOnly: "true" })
      .then(() => "", failure => failure.message);
    assert(invalidThread === "Unsupported cached mail conversation", "Invalid conversation request was accepted");
    const privateAlias = await morrow.invoke("mail:getLocalThreadMembers", threadScope).then(() => "", failure => failure.message);
    assert(privateAlias === "Unsupported channel", "Mail exposed the host-only alias");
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
    for (const [column, visible] of [["sender", senderShown], ["date", true], ["recipient", true], ["subject", true]]) {
      const header = document.querySelector(`#message-list .mail-list-columns [data-sort-key="${column}"] button`);
      assert(header?.checkVisibility() === visible && rows.every(row =>
        (row.querySelector(`[data-mail-column="${column}"]`)?.checkVisibility() ?? false) === visible),
      `Unexpected ${column} visibility in the Mail header or rows`);
    }
    assert(typeof showChips === "boolean" && chipStrip.checkVisibility() === showChips,
      "Mail did not restore folder chip visibility");
    if (showChips) {
      assert(chipStrip.querySelectorAll("button").length === 2 &&
        chip("Inbox")?.checkVisibility() && chip("Archived")?.checkVisibility(), "Fixture folder chips did not render");
      checkCurrentChip("Archived");
    }
    const snippet = rows[0].querySelector(".snippet");
    assert(typeof compact === "boolean" && document.querySelector("#messages").classList.contains("compact-list") === compact &&
      snippet?.checkVisibility() === !compact, "Mail rows did not restore the saved list density");
    const rowDate = rows[0].querySelector("time.when");
    assert(rowDate?.checkVisibility() && rowDate.textContent === savedDate(new Date(rowDate.dateTime)),
      "Mail list did not display the saved date format");
    if (readingLayout.layout !== "window") {
      rows[2].click();
      await wait(() => document.querySelector("#reader")?.checkVisibility() && bodyText() === firstBody,
        "Saved inline reading layout did not show the selected message");
    }
    // Give the sortable column headers the full list pane for the remaining cache checks.
    if (readingLayout.layout !== "bottom") {
      state.prefs.mailView.layout = "bottom";
      applyMailView();
    }
    document.querySelector("#settings-open").click();
    document.querySelector("#settings-tab-prefs").click();
    await wait(() => {
      const datePreference = document.querySelector("#pref-date-format");
      return datePreference?.checkVisibility() && datePreference.value === "dd/mm/yyyy";
    }, "Settings did not display the saved date format");
    await wait(() => {
      const timePreference = document.querySelector("#pref-time-format");
      return timePreference?.checkVisibility() && timePreference.value === timeFormat;
    }, "Settings did not display the saved time format");
    await rejectTimeWrite();
    await wait(() => {
      const preference = document.querySelector('#settings-prefs #pref-folder-chips');
      return preference?.checkVisibility() && preference.checked === showChips;
    }, "General did not display the saved folder chips preference");
    const setChips = await morrow.invoke("morrow:configSetShowFolderChips", !showChips)
      .then(() => "", failure => failure.message);
    assert(setChips === "Unsupported channel", "Native folder chips preference accepted a write");
    document.querySelector("#settings-tab-mail").click();
    await wait(() => {
      const preference = document.querySelector("#pref-compact-list");
      return preference?.checkVisibility() && preference.checked === compact;
    }, "Settings did not display the saved list density");
    assert(await reject("morrow:configSetCompactMessageList", !compact) === "Unsupported channel",
      "Native compact list preference accepted a write");
    const setDate = await reject("morrow:configSetDateFormat", { value: "yyyy-mm-dd" });
    assert(setDate === "Unsupported channel", "Native date format accepted a write");
    document.querySelector("#settings-close").click();
    await checkSnoozes({ accountId: scope.accountId }, [["inbox-message", inboxUntil], ["a", archiveUntil]]);
    await checkSnoozes({ accountId: "Populated" }, []);
    await checkSnoozes({}, []);
    await wait(() => state.prefs.snooze === true && snoozedUntilOf({ id: "inbox-message" }) === inboxUntil &&
      snoozedUntilOf({ id: "a" }) === archiveUntil, "Renderer did not load the active snoozes");

    const checkSort = async (column, direction, order) => {
      const header = document.querySelector(`#message-list .mail-list-columns [data-sort-key="${column}"]`);
      const button = header?.querySelector("button");
      assert(button?.checkVisibility(), `${column} sort control unavailable`);
      button.scrollIntoView({ block: "nearest", inline: "nearest" });
      button.click();
      await wait(() => header.getAttribute("aria-sort") === direction &&
        [...document.querySelectorAll("#message-list [data-email-id] button.message")]
          .filter(row => row.checkVisibility()).map(row => row.closest("[data-email-id]").dataset.emailId).join() === order,
      `${column} ${direction} order or aria-sort mismatch`);
    };
    await checkSort("subject", "ascending", "a,c,b");
    await checkSort("subject", "descending", "b,c,a");
    const subjectPage = await list({ limit: 1, offset: 1, sortBy: "subject", sortDirection: "asc" });
    assert(subjectPage.success && subjectPage.data.total === 3 && subjectPage.data.geometry.aboveTop === 1 &&
      subjectPage.data.hasMore && subjectPage.data.emails.map(row => row.id).join() === "c", "Subject page mismatch");
    if (senderShown) {
      const [ascendingSender, descendingSender] = nativeCacheSenderCases;
      await checkSort("sender", "ascending", ascendingSender.ids.join());
      await checkSort("sender", "descending", descendingSender.ids.join());
    }
    await checkSort("date", "descending", "c,b,a");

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

    const inboxRow = {
      id: "inbox-message", accountId: scope.accountId, folderId: "fixture-inbox",
      subject: "收件匣 🌱", from: "Alice Chan <ALICE@example.test>", date: nativeCacheInboxDate, unread: false, hasBody: true,
    };
    const inbox = await list({ folderId: inboxRow.folderId, cacheOnly: false });
    const [listedInbox] = inbox.data.emails;
    assert(inbox.success && inbox.data.total === 1 && inbox.data.emails.length === 1 &&
      Object.keys(listedInbox).length === Object.keys(inboxRow).length &&
      Object.entries(inboxRow).every(([key, value]) => listedInbox[key] === value), "Inbox summary mismatch");
    const pastEnd = await list({ offset: 3 });
    assert(pastEnd.success && pastEnd.data.total === 3 && !pastEnd.data.hasMore &&
      pastEnd.data.emails.length === 0, "Empty page mismatch");

    for (const [channel, payload, expected] of [
      ["mail:listFromCache", { accountId: "Populated" }, "Unknown fixture folder"],
      ["mail:listFromCache", { accountId: 1 }, "Unknown fixture folder"],
      ["mail:listFromCache", { folderId: "Fixture-Archive" }, "Unknown fixture folder"],
      ["mail:listFromCache", { sortBy: "recipient" }, "Unsupported cached mail page"],
      ["mail:listFromCache", { limit: 0 }, "Unsupported cached mail page"],
      ["mail:listFromCache", { filterUnread: true }, "Unsupported cached mail page"],
      ["mail:listFromCache", { cacheOnly: true, filterAttachments: true }, "Unsupported cached mail page"],
      ["mail:listFromCache", { cacheOnly: true, unexpected: true }, "Unsupported cached mail page"],
      ["mail:listFromCache", { cacheOnly: "true" }, "Unsupported cached mail page"],
      ["mail:listFromCache", { cacheOnly: null }, "Unsupported cached mail page"],
      ["mail:listFromNetwork", {}, "Unsupported channel"],
      ["mail:markRead", {}, "Unsupported channel"],
      ["mail:snoozeThread", { threadId: "a", snoozedUntil: archiveUntil }, "Unsupported channel"],
      ["mail:unsnoozeThread", { threadId: "a" }, "Unsupported channel"],
      ["morrow:configSetSnoozeEffective", false, "Unsupported channel"],
      ["mail:openEmail", { emailId: "fixture-message" }, "Unknown fixture message"],
      ["mail:openEmail", { emailId: "foreign" }, "Unknown fixture message"],
      ["mail:openEmail", { emailId: "other-folder" }, "Unknown fixture message"],
      ["mail:openEmail", { emailId: "wrong-inbox-case" }, "Unknown fixture message"],
      ["reader:open", { messageId: "other-folder" }, "Unknown fixture message"],
    ]) {
      const error = await reject(channel, payload);
      assert(error === expected, `Unexpected reply for ${channel}: ${error}`);
    }
    const inboxFolder = await wait(() => document.querySelector(
      '#folders button[data-account-id="populated"][data-folder-id="fixture-inbox"]'
    ), "Inbox did not render");
    (showChips ? chip("Inbox") : inboxFolder).click();
    const inboxButton = await wait(() => document.querySelector(
      '#message-list [data-account-id="populated"][data-folder-id="fixture-inbox"][data-email-id="inbox-message"] button.message'
    ), "Inbox row did not render");
    assert(document.querySelectorAll("#message-list [data-email-id]").length === 1, "Inbox showed rows outside its cache");
    if (showChips) checkCurrentChip("Inbox");
    const rowTime = inboxButton.querySelector("time.when");
    assert(rowTime?.checkVisibility() && rowTime.textContent === savedTime(new Date(inboxRow.date)),
      "Mail list did not display the saved time format for today's message");
    inboxButton.click();
    await wait(() => bodyText() === "Inbox body — 收件匣 🌱", "Inbox body mismatch");
    assert(state.email?.id === inboxRow.id && state.email.accountId === inboxRow.accountId &&
      state.email.folderId === inboxRow.folderId, "Inbox Reader identity mismatch");
    checkInlineSnooze(inboxUntil);
    const snippets = ["Earlier filed reply — 次序 📬", inboxRow.subject];
    if (conversation) {
      await checkConversation(inboxRow.id, snippets);
      document.querySelector("#reader .thread-item").click();
      await wait(() => bodyText() === "Earlier filed body — 次序 📬" && state.email?.folderId === scope.folderId,
        "Earlier archived reply did not open from the Inbox conversation");
    } else {
      assert(state.thread.length === 0 && !document.querySelector("#reader .thread-item"),
        "Disabled Inbox conversation showed an unselected reply");
    }
    (showChips ? chip("Archived") : folder).click();
    await wait(() => [...document.querySelectorAll("#message-list [data-email-id]")]
      .map(row => row.dataset.emailId).join() === "c,b,a", "Returning to Archive did not restore its rows");
    if (showChips) checkCurrentChip("Archived");

    const select = id => document.querySelector(`#message-list [data-email-id="${id}"] button.message`).click();
    select("c");
    await wait(() => bodyText() === "Latest archived body — 最近", "Latest Archive body mismatch");
    checkInlineSnooze("");
    select("b");
    if (conversation) {
      await checkConversation("b", snippets);
      document.querySelector("#reader .thread-item:last-child").click();
      await wait(() => bodyText() === "Inbox body — 收件匣 🌱" && state.email?.folderId === inboxRow.folderId,
        "Inbox reply did not open from the already-filed Archive conversation");
    } else {
      await wait(() => bodyText() === "Earlier filed body — 次序 📬" && state.email?.id === "b",
        "Archive did not show the selected reply by itself");
      assert(state.thread.length === 0 && !document.querySelector("#reader .thread-item"),
        "Disabled Archive conversation showed an unselected reply");
    }
    select("a");
    await wait(() => bodyText() === firstBody, "Selected Archive body mismatch");
    checkReaderStamp();
    checkInlineSnooze(archiveUntil);
    if (readingLayout.layout === "window") {
      layoutMenu.click();
      document.querySelector('[data-mail-view="window"]').click();
      assert(shell.dataset.mailLayout === "window" && !document.querySelector("#reader").checkVisibility(),
        "Separate window layout did not hide the inline Reader");
      document.querySelector('#message-list [data-email-id="a"] button.message')
        .dispatchEvent(new MouseEvent("dblclick", { bubbles: true }));
    } else {
      const openReader = document.querySelector('#reader [data-action="open-in-new-window"]');
      if (!openReader?.checkVisibility()) document.querySelector("#compact-reader-view-open")?.click();
      assert(openReader?.checkVisibility(), "Reader toolbar open control unavailable");
      openReader.click();
    }
    const conversationResult = conversation ? "visible Inbox/Archive replies" : "only the selected Inbox/Archive message";
    report.textContent = "Native SQLite Cache PASS: Sender, Subject and Date sort and paging, Has files cleared, exact scope, read-only. Native SQLite Snooze PASS: exact active records and inline indicators. Native SQLite Conversation PASS: " +
      conversationResult + " and exact Electron parity (" + nativeCacheConversation + ")";
  } catch (error) {
    report.textContent = `Native SQLite Cache FAIL: ${error.message}`;
  }
})();
