'use strict';
const assert = require('node:assert/strict');

// Run with electron scripts/check-page-navigation.cjs --folder-reselect.
module.exports = async function checkFolderReselect({ accounts, routes, calls, ok, run, waitFor }) {
  const cache = 'mail:listFromCache', network = 'mail:listFromNetwork';
  const listCounts = () => [cache, network].map(channel => calls.filter(c => c.channel === channel).length);
  const mail = [];
  for (const account of accounts) {
    account.folders.more = [{ id: 'Tickets', name: 'Tickets' }];
    account.folders.primary[0].chip = true;
    for (const folderId of ['Inbox', 'Tickets']) {
      for (let i = 0; i < 45; ++i) {
        const id = account.id + '-' + folderId + '-' + i;
        mail.push({ id, accountId: account.id, folderId, subject: 'Subject ' + id, textBody: 'Body ' + id,
          from: 'Sender <sender@example.test>', date: '2026-11-28T12:00:00Z', threadId: i < 2 ? account.id + folderId : id });
      }
    }
  }
  let failNext = false;
  for (const channel of [cache, network]) routes.set(channel, ({ accountId, folderId }) => {
    if (failNext) { failNext = false; return { success: false, error: { message: 'Fixture list unavailable' } }; }
    const emails = mail.filter(row => row.accountId === accountId && row.folderId === folderId);
    const sync = channel === network ? { accountId, folderId, state: 'idle', updatedAt: Date.now() } : null;
    return ok({ emails, total: emails.length, sync });
  });
  routes.set('mail:openEmail', ({ emailId }) => {
    const email = mail.find(row => row.id === emailId);
    return ok({ email, threadMessages: mail.filter(row => row.threadId === email.threadId) });
  });
  routes.set('mail:localFolders', () => ok(null));
  routes.set('mail:searchLocal', () => ok([]));
  await run(`state.accounts = ${JSON.stringify(accounts)}; state.prefs.outlookOpen = true; renderAccounts();`);

  const folder = (accountId, folderId) => `document.querySelector('button.folder[data-account-id="${accountId}"][data-folder-id="${folderId}"]')`;
  const click = target => run(`{const button = ${target}; button.focus(); button.click();}`);
  const switchTo = async (accountId, folderId) => {
    const before = listCounts();
    await click(folder(accountId, folderId));
    await waitFor(`!state.listLoading && state.emails[0]?.id === '${accountId}-${folderId}-0'`);
    assert.deepEqual(listCounts(), before.map(n => n + 1), 'folder navigation reads the cache and requests a sync');
    assert.deepEqual(await run('[state.email, state.thread, state.selectedIds]'), [null, [], []]);
  };

  const results = [];
  for (const folderId of ['Inbox', 'Tickets']) {
    await switchTo('box-0', folderId);
    await click("document.querySelector('button.message')");
    const id = 'box-0-' + folderId + '-0';
    await waitFor(`state.email?.id === '${id}' && $('reader').textContent.includes('Body ${id}')`);
    await run(`for (const box of [...document.querySelectorAll('.row-check')].slice(1, 3)) box.click();
      $('message-list').scrollTop = 140;`);
    const snapshot = () => run(`({reader:state.email?.id || null, thread:state.thread.map(m => m.id),
      selected:state.selectedIds, anchor:state.selectionAnchor, scroll:$('message-list').scrollTop,
      bodyVisible:$('reader').textContent.includes('Body ${id}')})`);
    const before = await snapshot();
    assert.equal(before.selected.length, 2);
    assert.equal(before.thread.length, 2);
    assert.ok(before.scroll > 0);
    const counts = listCounts();
    const target = folder('box-0', folderId);
    await click(target);
    await waitFor('!state.listLoading');
    const after = await snapshot();
    const reads = listCounts().map((n, index) => n - counts[index]);
    results.push({ folderId, before, after, reads, focus: await run(`document.activeElement === ${target}`) });
  }
  console.log(JSON.stringify(results));
  for (const { folderId, before, after, reads, focus } of results) {
    assert.deepEqual(after, before, folderId + ' repeat preserves reader, thread, selection, anchor and scroll');
    assert.deepEqual(reads, [0, 0], folderId + ' repeat makes no list requests');
    assert.equal(focus, true);
  }

  await switchTo('box-1', 'Tickets');
  await run(`$('search-query').value = 'needle'; $('search-form').requestSubmit();`);
  await waitFor("state.query === 'needle' && !state.listLoading");
  await switchTo('box-1', 'Tickets');
  assert.equal(await run("$('search-query').value"), '');
  await run(`$('list-filter').value = 'Subject'; $('list-filter').dispatchEvent(new Event('input', { bubbles:true }));`);
  await waitFor("state.loadedListFilter === 'Subject' && !state.listLoading");
  await switchTo('box-1', 'Tickets');
  assert.equal(await run("$('list-filter').value"), '');

  failNext = true;
  await click(folder('box-1', 'Inbox'));
  await waitFor("!state.listLoading && $('status').textContent.includes('Fixture list unavailable')");
  await switchTo('box-1', 'Inbox');
  failNext = true;
  await click("$('refresh')");
  await waitFor("!state.busy && currentFolderSync()?.state === 'error'");
  await switchTo('box-1', 'Inbox');
  const counts = listCounts();
  await click("$('refresh')");
  await waitFor('!state.busy && !state.listLoading');
  assert.equal(listCounts()[1], counts[1] + 1, 'explicit refresh still requests the network');
  const programmatic = listCounts();
  await run("selectFolder('box-1', 'Inbox')");
  await waitFor('!state.listLoading');
  assert.deepEqual(listCounts(), programmatic.map(n => n + 1), 'deliberate same-folder navigation still runs');

  await click("$('rail-shortcuts')");
  await click("$('features-tab-catalog')");
  assert.equal(await run("$('features-pane-catalog').hidden"), false);
  assert.match(await run("$('features-catalog').textContent"), /Selecting the active mailbox folder again/);
  console.log('FOLDER_RESELECT_OK');
};
