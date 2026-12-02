"use strict";

const assert = require("node:assert/strict");

module.exports = async function checkMailTriage({ accounts, routes, calls, ok, run: evaluate, waitFor, key, baseline }) {
  const run = async source => {
    const code = /(^|; )await loadList/.test(source) ? "(async () => {" + source + "})()" : source;
    try { return await evaluate(code); }
    catch (error) { throw new Error("Renderer call failed: " + code, { cause: error }); }
  };
  const cache = "mail:listFromCache";
  const network = "mail:listFromNetwork";
  const mark = "mail:markRead";
  const move = "mail:moveToFolder";
  const emails = [];
  const archivedFolder = "[Gmail]/All Mail";
  for (const account of accounts) {
    account.folders.more = ["Reconciled", "Events", "Events/Done", "Uncertain"].map(id => ({ id, name: id }));
    if (account.id === "box-0") account.folders.more.push({ id: archivedFolder, name: "All Mail", wellKnownName: "all" });
    for (let index = 0; index < (account.id === "box-0" ? 405 : 8); index++) {
      const subject = (index < 204 || index >= 206 ? "Shift " : "Other ") + String(index).padStart(3, "0");
      emails.push({ id: account.id + "-" + index, subject, accountId: account.id, folderId: "Inbox",
        unread: [0, 204, 206].includes(index) || account.id === "box-1", from: "Coordinator <shift@example.test>",
        date: "2026-11-22T12:00:00Z", textBody: "Synthetic handover " + index });
    }
  }
  let holdPage = null;
  const list = params => {
    const filtered = emails.filter(row => {
      if (params.accountId && row.accountId !== params.accountId) return false;
      if (params.folderId && row.folderId !== params.folderId) return false;
      if (params.folderKey === "primary" && !params.mailboxes.some(mailbox =>
        mailbox.accountId === row.accountId && mailbox.path === row.folderId)) return false;
      if (params.aggregateView === "unread" && !row.unread) return false;
      return !params.listFilter || row.subject.toLowerCase().includes(params.listFilter.toLowerCase());
    });
    if (params.sortBy === "subject") filtered.sort((left, right) => left.subject.localeCompare(right.subject));
    const offset = params.offset || 0;
    const page = ok({ emails: filtered.slice(offset, offset + (params.limit || 200)), total: filtered.length });
    if (offset === 200 && holdPage) return new Promise(resolve => { holdPage = () => resolve(page); });
    return page;
  };
  routes.set(cache, list);
  routes.set(network, list);
  routes.set("mail:openEmail", ({ emailId }) => ok({ email: emails.find(row => row.id === emailId) }));
  routes.set(mark, ({ emailId, isRead }) => {
    emails.find(row => row.id === emailId).unread = !isRead;
    return ok({ outcomes: [{ id: emailId, status: "completed" }] });
  });
  routes.set(move, ({ emailId, targetFolderId, rememberMoveDestination }) => {
    assert.equal(rememberMoveDestination, true);
    return ok({ pending: [{ id: emailId, actionId: "synthetic-" + targetFolderId, generation: 1 }], outcomes: [] });
  });
  await run(`state.accounts = ${JSON.stringify(accounts)}; state.accountId = 'box-0'; state.folderId = 'Inbox';
    showMail(); renderAccounts();`);
  const reader = id => `state.email?.id === ${JSON.stringify(id)}`;
  const focused = id => `document.activeElement.closest('.message-row')?.mailMessage?.id === ${JSON.stringify(id)}`;
  const click = id => run(`$(${JSON.stringify(id)}).click()`);
  const activate = expression => run(`{${expression}.focus();}`).then(() => key("RETURN"));
  const counts = (...channels) => calls.filter(row => channels.includes(row.channel)).length;
  const setFilter = async value => {
    await run(`$('list-filter').value = ${JSON.stringify(value)};
      $('list-filter').dispatchEvent(new Event('input', { bubbles: true }));`);
    await waitFor(`!state.listLoading && state.loadedListFilter === ${JSON.stringify(value)}`);
  };

  // Compare the identical existing hydrated 200-row page refresh, before and after.
  const timings = await run(`(async () => {
    await loadList(false, 0);
    const times = [];
    for (let iteration = 0; iteration < 21; iteration++) {
      const start = performance.now();
      await loadList(false, iteration % 2 === 0 ? 200 : 0);
      if (iteration > 0) times.push(performance.now() - start);
    }
    return times.sort((a, b) => a - b);
  })()`);
  console.log(JSON.stringify({ benchmark: baseline ? "baseline" : "candidate", operation: "200-row alternating page",
    samples: timings.length, p50Ms: timings[9], p95Ms: timings[18], cacheCalls: counts(cache), networkCalls: counts(network) }));
  if (baseline) return;

  await run("await loadList(false, 0)");
  const first = "document.querySelector('button.message')";
  const clearReader = () => run("invalidateReaderOpen(); state.email = null; state.thread = []; renderReader(false)");
  await click("settings-open");
  await click("settings-tab-mail");
  await waitFor("$('settings').open && !$('settings-mail').hidden");
  assert.equal(await run("$('pref-keep-inbox-unread').checked"), false);
  await click("pref-keep-inbox-unread");
  await click("settings-close");
  await waitFor("!$('settings').open");
  await run(first + ".dispatchEvent(new MouseEvent('click', { bubbles: true, detail: 1 }))");
  await waitFor(reader("box-0-0"));
  assert.equal(counts(mark), 0, "mouse opens Inbox without marking the handover read");
  assert.equal(await run("state.emails[0].unread"), true);
  await run("state.allInbox = true; state.allInboxUnreadOnly = true; await loadList(false, 0)");
  const unreadCount = await run("state.listTotal");
  await clearReader();
  await activate(first);
  await waitFor(reader("box-0-0"));
  assert.equal(counts(mark), 0, "Enter opens the Unread row without a write");
  assert.equal(await run("state.email.unread"), true);
  assert.equal(await run("state.listTotal"), unreadCount);
  await run("document.querySelector('.message-row button[data-action=read]').click()");
  await waitFor("!listedMessage('box-0-0')?.unread");
  assert.equal(counts(mark), 1, "the explicit Mark read action remains available");
  const handover = emails[0];
  const mouseOpen = () => run(first + ".dispatchEvent(new MouseEvent('click', { bubbles: true, detail: 1 }))");
  for (const open of [mouseOpen, () => activate(first)]) {
    handover.folderId = archivedFolder;
    handover.unread = true;
    await clearReader();
    await run("(async () => { await selectAggregateMail('inbox'); await loadList(false, 0); })()");
    assert.equal(await run("shownEmails()[0]?.folderId"), archivedFolder);
    const before = counts(mark);
    await open();
    await waitFor(reader(handover.id));
    assert.equal(await run("state.email.unread"), false,
      "opening the same archived unread message from ordinary All Account Mail marks it read");
    assert.equal(counts(mark), before + 1);
    assert.equal(calls.filter(row => row.channel === mark).at(-1).payload.emailId, handover.id);
  }
  await click("pref-keep-inbox-unread");
  handover.folderId = "Inbox";
  handover.unread = true;
  await clearReader();
  await run("state.allInbox = false; state.allInboxUnreadOnly = false; await loadList(false, 0)");
  await activate(first);
  await waitFor("state.email?.id === 'box-0-0' && !state.email.unread");
  assert.equal(counts(mark), 4, "default open still marks the same unread Inbox row read");

  await run("(async () => { await changeMailListSort('subject'); })()");
  await setFilter("Shift");
  await run(first + ".focus()");
  const beforeJump = counts(cache);
  const beforeWritesOrOpens = counts(mark, "mail:openEmail", network);
  await activate('$("next-unread")');
  await waitFor(focused("box-0-206"));
  assert.equal(counts(cache) - beforeJump, 1, "one cached page read, with no duplicate read to display it");
  assert.equal(await run("state.loadedListFilter"), "Shift");
  const pageRequest = calls.filter(row => row.channel === cache).at(-1).payload;
  assert.deepEqual([pageRequest.listFilter, pageRequest.sortBy, pageRequest.sortDirection, pageRequest.cacheOnly], ["Shift", "subject", "asc", true]);
  assert.equal(counts(mark, "mail:openEmail", network), beforeWritesOrOpens, "focus never opens, marks read or syncs mail");
  await activate('$("next-unread")');
  await waitFor("$('next-unread-status').textContent.includes('No next unread')");
  assert.equal(await run("state.listOffset"), 200, "does not jump or wrap on no match");

  await run("await loadList(false, 0)");
  holdPage = true;
  await activate('$("next-unread")');
  assert.equal(typeof holdPage, "function");
  await run("state.accountId = 'box-1'; await loadList(false, 0)");
  holdPage();
  holdPage = null;
  await waitFor("!state.listLoading && state.emails[0]?.accountId === 'box-1'");
  assert.equal(await run("state.listOffset"), 0);
  assert.equal(await run("$('next-unread-status').textContent"), "");
  assert.equal(counts(mark, "mail:openEmail", network), beforeWritesOrOpens);

  await run("state.accountId = 'box-0'; await loadList(false, 0);");
  const openPicker = async () => {
    await run("openMessageMovePicker(state.emails[0], 'imap')");
    await waitFor("$('move-picker').open");
  };
  const pick = id => run(`{const session = moveSession; const id = ${JSON.stringify(id)};
    if (id.includes('/')) session.expanded.add(id.split('/')[0]);
    paintMoveTree();
    [...document.querySelectorAll('#move-picker-tree .move-node')].find(node => node.dataset.key === moveRowKey(id)).click();
    $('move-picker-form').requestSubmit();}`);
  const recent = () => run("[...$('move-picker-recent').querySelectorAll('button')].map(b => b.textContent)");
  const review = () => waitFor("$('confirm').open");
  const settle = (status, id) => run(`applyActionSettlement({ outcomes: [{ id: 'box-0-0', actionId: 'synthetic-' + ${JSON.stringify(id)},
    kind: 'remove', generation: 1, status: ${JSON.stringify(status)},
    moveDestination: { accountId: 'box-0', id: ${JSON.stringify(id)} } }] });`);
  for (const [id, outcome] of [["Events/Done", "completed"], ["Reconciled", "completed"], ["Uncertain", "unknown"], ["Events", "cancel"]]) {
    await openPicker();
    await pick(id);
    await review();
    const before = counts(move);
    await click(outcome === "cancel" ? "confirm-cancel" : "confirm-ok");
    await waitFor("!$('confirm').open");
    if (outcome === "cancel") {
      assert.equal(counts(move), before);
      continue;
    }
    for (let retry = 0; counts(move) === before && retry < 30; retry++) await new Promise(resolve => setTimeout(resolve, 20));
    assert.equal(counts(move), before + 1);
    await settle(outcome, id);
    await waitFor("!state.listLoading");
  }
  await openPicker();
  assert.deepEqual(await recent(), ["Reconciled", "Events/Done"]);
  const beforeRecent = counts(move);
  await activate("$('move-picker-recent').querySelector('button')");
  assert.equal(counts(move), beforeRecent, "a recent entry selects without writing");
  assert.match(await run("$('move-picker-preview').textContent"), /Reconciled/);
  await run("$('move-picker-form').requestSubmit()");
  await review();
  await run("state.accounts[0].folders.more.find(folder => folder.id === 'Reconciled').readOnly = true");
  await click("confirm-ok");
  await waitFor("!$('confirm').open && $('status').textContent.includes('destination changed')");
  assert.equal(counts(move), beforeRecent, "a folder that becomes read-only during review cannot be written");
  await run("state.accountId = 'box-1'; await loadList(false, 0)");
  await openPicker();
  assert.deepEqual(await recent(), [], "same-named folder in another account does not inherit recents");
  await click("move-picker-cancel");
  await waitFor("!$('move-picker').open");
  await run("state.accountId = 'box-0'; state.accounts[0].folders.more = state.accounts[0].folders.more.filter(row => row.id !== 'Reconciled'); await loadList(false, 0)");
  await openPicker();
  assert.deepEqual(await recent(), ["Events/Done"], "a deleted destination is omitted and the tree stays usable");
  assert.ok(await run("$('move-picker-tree').querySelectorAll('.move-node').length > 0"));
  await run("closeMovePicker(); showFeatures();");
  await waitFor("['Recent Move to folder destinations', 'Keep Inbox messages unread when opened', 'Focus the next downloaded unread message'].every(label => $('features-catalog').textContent.includes(label))");
  console.log("Mail triage Electron acceptance passed: keep unread, cached jump, and verified move destinations.");
};
