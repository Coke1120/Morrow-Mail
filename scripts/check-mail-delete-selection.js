// Production shell/reader, confirmation, bulk receipts and Undo with synthetic
// DOM/mail/IPC only. No credentials, provider connections or real mail.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { JSDOM } = require('jsdom');
const tick = () => new Promise(resolve => setImmediate(resolve));

function fixture(t, layout = 'right', role = '') {
  const root = path.resolve(__dirname, '../renderer');
  const dom = new JSDOM(fs.readFileSync(path.join(root, 'index.html'), 'utf8'), {
    url: 'https://fixture.invalid', runScripts: 'outside-only', pretendToBeVisual: true,
  });
  t.after(() => dom.window.close());
  const { window } = dom, { document } = window;
  window.document.documentElement.dataset.window = role;
  window.morrow = { on() {}, invoke: async () => ({ success: true, data: null }) };
  window.HTMLElement.prototype.scrollIntoView = () => {};
  let timer = 0;
  window.setTimeout = () => ++timer;
  window.clearTimeout = () => {};
  for (const dialog of document.querySelectorAll('dialog')) {
    dialog.showModal = () => dialog.setAttribute('open', '');
    dialog.close = () => {
      dialog.removeAttribute('open');
      dialog.dispatchEvent(new window.Event('close'));
    };
  }
  const run = code => vm.runInContext(code, dom.getInternalVMContext());
  const json = code => JSON.parse(run(`JSON.stringify(${code})`));
  const { readScriptManifest, scriptsForRole } = require('../renderer/window-scripts');
  for (const file of scriptsForRole(role, readScriptManifest(document))) {
    if (file === './app.js' || file === './motion.bundle.js') continue;
    run(fs.readFileSync(path.resolve(root, file), 'utf8'));
  }
  run(fs.readFileSync(process.env.MORROW_RENDERER_SOURCE || path.join(root, 'app.js'), 'utf8').replace(/boot\(\)\.catch\([^\n]+\);\s*$/, ''));
  run(`
    wire();
    state.accounts = ['alpha', 'beta'].map(id => ({ id, email: id+'@fixture.invalid',
      folders: {primary: [{id:'INBOX',name:'Inbox',wellKnownName:'inbox'}],more:[]} }));
    state.accountId='alpha'; state.folderId='INBOX'; state.allInbox=true;
    state.prefs.conversation=false; state.prefs.mailView={layout:${JSON.stringify(layout)}};
    globalThis.storeRows = ['a','b','c'].map((id,index) => ({id,accountId:index===1?'beta':'alpha',
      folderId:'INBOX',subject:'Fixture '+id,from:'sender@fixture.invalid',date:'2026-11-05T00:00:00Z',
      textBody:'Synthetic body '+id,bodyComplete:true,hasBody:true,unread:false}));
    state.emails=storeRows.map(row=>({...row})); state.email={...state.emails[0]}; state.thread=[];
    state.listTotal=3; state.listSyncDone=true;
    globalThis.calls=[]; globalThis.jobs=[]; globalThis.frames=[]; globalThis.delivery='completed';
    globalThis.originalGuard=guard;
    guard=fn=>{const job=originalGuard(fn);jobs.push(job);return job};
    afterPaint=fn=>frames.push(fn);
    globalThis.origLoadList=loadList;
    loadList=async()=>{state.emails=storeRows.filter(row=>row.folderId==='INBOX').map(row=>({...row}));renderList()};
    call=async(channel,params)=>{
      calls.push({channel,params});
      if(channel==='mail:listThreadMessages') return storeRows.filter(row=>row.accountId===params.accountId&&row.threadId===params.threadId).map(row=>({...row}));
      if(channel==='mail:undoRemoval') {
        for(const opId of params.opIds){const id=opId.slice(3);storeRows.find(row=>row.id===id).folderId='INBOX'}
        return {outcomes:params.opIds.map(opId=>({id:opId.slice(3),kind:'undo',status:'completed',generation:2})),opIds:[]};
      }
      if(channel!=='mail:delete'&&channel!=='mail:deleteBatch') throw new Error('Unexpected fixture IPC '+channel);
      const items=params.items||[params];
      if(delivery==='lost') throw new Error('Synthetic IPC lost');
      if(delivery==='accepted') return {pending:items.map(item=>({id:item.emailId,kind:'remove',actionId:'action-'+item.emailId,generation:1})),outcomes:[]};
      for(const item of items){const row=storeRows.find(row=>row.id===item.emailId&&row.accountId===item.accountId);if(!row)throw new Error('Wrong synthetic identity');row.folderId='Trash'}
      return {outcomes:items.map(item=>({id:item.emailId,kind:'remove',status:'completed',generation:1,opId:'op-'+item.emailId})),opIds:items.map(item=>'op-'+item.emailId)};
    };
    renderAccounts();renderList();renderReader(false);
  `);
  const press = (key = 'Delete', extra = {}, target = document.body) => target.dispatchEvent(
    new window.KeyboardEvent('keydown', { key, bubbles: true, cancelable: true, ...extra }));
  const select = (...ids) => ids.forEach(id => document.querySelector(`[data-email-id="${id}"] .row-check`).click());
  const settle = async () => {
    let complete = false;
    const pending = run('Promise.all(jobs)').then(() => { complete = true; });
    for (let round = 0; round < 20; round++) {
      const frames = run('frames.splice(0)');
      for (const frame of frames) frame();
      await tick();
      if (complete && !run('frames.length')) break;
    }
    assert.equal(complete, true, 'UI action settled after queued paint boundaries');
    await pending;
  };
  const confirm = async (ok = true) => {
    await tick();
    assert.equal(document.getElementById('confirm').open, true);
    const body = document.getElementById('confirm-body').textContent;
    document.getElementById(ok ? 'confirm-ok' : 'confirm-cancel').click();
    await settle();
    return body;
  };
  return { window, document, run, json, press, select, settle, confirm,
    writes: () => json("calls.filter(row=>['mail:delete','mail:deleteBatch'].includes(row.channel))") };
}

for (const layout of ['right','bottom','window']) for (const key of ['Delete','Backspace']) {
  test(`${layout}: ${key} reviews and trashes the selection across accounts, excluding the old preview`, async t => {
    const f=fixture(t,layout); f.select('b','c'); f.press(key);
    const body=await f.confirm();
    assert.match(body,/Move 2 messages to Trash/); assert.match(body,/beta@fixture.invalid, alpha@fixture.invalid/);
    assert.deepEqual(f.writes(),[{channel:'mail:deleteBatch',params:{items:[{emailId:'b',accountId:'beta'},{emailId:'c',accountId:'alpha'}]}}]);
    assert.deepEqual(f.json('storeRows.map(row=>[row.id,row.folderId])'),[['a','INBOX'],['b','Trash'],['c','Trash']]);
    assert.equal(f.run('state.email.id'),'a'); assert.deepEqual(f.json('state.selectedIds'),[]);
    assert.deepEqual(f.json('undoItems.map(row=>row.messageId)'),['b','c']);
    f.document.getElementById('undo').click(); await f.confirm();
    assert.deepEqual(f.json('storeRows.map(row=>row.folderId)'),['INBOX','INBOX','INBOX']);
  });
}

test('reader Delete follows one or multiple selected rows and updates its accessible count', async t => {
  const f=fixture(t); const button=()=>f.document.querySelector('#reader [data-action="trash"]');
  assert.equal(button().getAttribute('aria-label'),'Delete');
  f.select('b'); assert.equal(button().getAttribute('aria-label'),'Delete 1 selected message');
  f.select('c'); assert.equal(button().getAttribute('aria-label'),'Delete 2 selected messages');
  button().click(); await f.confirm(); assert.equal(f.writes()[0].params.items.length,2);
  assert.equal(f.run('state.email.id'),'a');assert.equal(button().getAttribute('aria-label'),'Delete');
});

test('Ctrl, Cmd and Shift row selection feed the same reviewed Delete action', async t => {
  for (const modifier of ['ctrlKey','metaKey','shiftKey']) {
    const f=fixture(t);
    if (modifier==='shiftKey') f.select('b');
    else f.document.querySelector('[data-email-id="b"] button.message').dispatchEvent(new f.window.MouseEvent('click',{bubbles:true,[modifier]:true}));
    f.document.querySelector('[data-email-id="c"] button.message').dispatchEvent(new f.window.MouseEvent('click',{bubbles:true,[modifier]:true}));
    assert.deepEqual(f.json('state.selectedIds'),['b','c']);
    f.press();await f.confirm();assert.deepEqual(f.writes()[0].params.items.map(row=>row.emailId),['b','c']);
  }
});

test('Separate-window multiple selection enables Delete while R/A/F retain single-message eligibility', async t => {
  const f=fixture(t,'window');f.select('b','c');
  f.run('globalThis.composes=[];presentCompose=async seed=>composes.push(seed)');
  for (const key of ['r','a','f']) f.press(key);
  await f.settle();assert.deepEqual(f.json('composes'),[]);assert.deepEqual(f.writes(),[]);
  f.press();await f.confirm();assert.equal(f.writes()[0].params.items.length,2);
});

test('one selected message beats an unrelated or absent preview, even during a failed body open', async t => {
  for (const preview of ["state.email=null", "pendingOpenId='failed-open';state.email.bodyError='Unavailable'"]) {
    const f=fixture(t); f.select('b'); f.run(preview); f.press(); await f.confirm();
    assert.deepEqual(f.writes(),[{channel:'mail:delete',params:{emailId:'b',accountId:'beta'}}]);
  }
});

test('row Delete and independent-reader Delete retain their own single-message targets', async t => {
  const row=fixture(t); row.select('b','c');
  row.document.querySelector('[data-email-id="b"]').dispatchEvent(new row.window.MouseEvent('mouseover',{bubbles:true}));
  row.document.querySelector('[data-email-id="b"] [data-action="delete"]').click(); await row.confirm();
  assert.equal(row.writes()[0].params.emailId,'b'); assert.equal(row.run('storeRows[2].folderId'),'INBOX');
  for (const action of ['button','key']) {
    const f=fixture(t,'window','reader'); f.run("state.selectedIds=['b','c'];renderReader(false)");
    if (action==='button') f.document.querySelector('#reader [data-action="trash"]').click(); else f.press();
    await f.confirm(); assert.equal(f.writes()[0].params.emailId,'a');assert.equal(f.writes()[0].channel,'mail:delete');
  }
});

test('no-selection preview fallback and Separate-window no-selection behavior remain scoped', async t => {
  for (const layout of ['right','bottom','window']) {
    const f=fixture(t,layout); f.press();
    if(layout==='window'){await tick();assert.deepEqual(f.writes(),[]);assert.equal(f.document.getElementById('confirm').open,false)}
    else {await f.confirm();assert.equal(f.writes()[0].params.emailId,'a')}
  }
});

test('Cancel and Escape send no deletion; pending confirmation does not retarget a changed selection', async t => {
  for (const cancel of ['button','escape']) {
    const f=fixture(t); f.select('b','c');f.press();await tick();
    if(cancel==='button')await f.confirm(false);
    else {const dialog=f.document.getElementById('confirm');if(dialog.dispatchEvent(new f.window.Event('cancel',{cancelable:true})))dialog.close();await f.settle()}
    assert.deepEqual(f.writes(),[]);assert.deepEqual(f.json('state.selectedIds'),['b','c']);
  }
  const f=fixture(t);f.select('b','c');f.press();await tick();
  f.run("state.selectedIds=['a'];state.selectionAnchor='a'");
  await f.confirm(); assert.deepEqual(f.writes()[0].params.items.map(row=>row.emailId),['b','c']);
});

test('stale, disconnected and already pending selections fail closed without a preview fallback', async t => {
  for (const setup of ["state.selectedIds=['missing']", "state.selectedIds=['b','missing']", "state.selectedIds=['b'];state.accounts=state.accounts.slice(0,1)", "state.selectedIds=['b'];optimisticRemovals.set('b',{})"]) {
    const f=fixture(t);f.run(setup);f.press();await tick();assert.deepEqual(f.writes(),[]);
    assert.equal(f.document.getElementById('confirm').open,false);
    f.document.querySelector('#reader [data-action="trash"]').click(); await f.settle();
    assert.deepEqual(f.writes(),[]);assert.match(f.document.getElementById('status').textContent,/selected messages are no longer available/);
  }
});

test('typing, selected text, menus, modal, repeat, busy and non-Mail/Outbox guards still block bulk keys', async t => {
  const f=fixture(t);f.select('b','c');
  for (const extra of [{repeat:true},{isComposing:true},{ctrlKey:true},{altKey:true},{shiftKey:true}])f.press('Delete',extra);
  f.press('Backspace',{},f.document.getElementById('list-filter'));
  const editable=f.document.createElement('div');editable.contentEditable='true';editable.setAttribute('contenteditable','true');Object.defineProperty(editable,'isContentEditable',{value:true});f.document.body.append(editable);f.press('Delete',{},editable);
  for (const setup of ["state.busy=true", "state.view='features'", "state.outbox=true", "document.getElementById('mail-view-menu').hidden=false", "document.getElementById('settings').showModal()", "window.getSelection=()=>({isCollapsed:false,toString:()=> 'selected body text'})"]) {
    f.run(setup);f.press();await tick();
    f.run("state.busy=false;state.view='mail';state.outbox=false;document.getElementById('mail-view-menu').hidden=true;document.getElementById('settings').removeAttribute('open');window.getSelection=()=>null;mailShortcutStamp=0");
  }
  await f.settle();assert.deepEqual(f.writes(),[]);assert.equal(f.document.getElementById('confirm').open,false);
});

test('filter-hidden selections stay in the reviewed count; Select All includes only visible loaded rows', async t => {
  const f=fixture(t);f.select('b','c');f.document.getElementById('list-filter').value='Fixture b';f.run('renderList()');
  assert.match(f.document.getElementById('selection-count').textContent,/2 selected · 1 hidden by this filter/);
  f.press();await f.confirm();assert.equal(f.writes()[0].params.items.length,2);
  const g=fixture(t);g.document.getElementById('list-filter').value='Fixture b';g.run('renderList()');g.press('a',{ctrlKey:true});g.press();await g.confirm();
  assert.equal(g.writes()[0].params.emailId,'b');
});

test('conversation review preserves account/folder expansion and freezes IDs before newer members arrive', async t => {
  const f=fixture(t);f.run(`state.prefs.conversation=true;storeRows[1].threadId='same';state.emails[1].threadId='same';
    storeRows.push({id:'earlier',accountId:'beta',folderId:'Sent',threadId:'same'});state.thread=[{...storeRows[1]},{...storeRows[3]}];state.email={...storeRows[1]}`);
  f.select('b');f.press();await tick();
  assert.match(f.document.getElementById('confirm-body').textContent,/Move 2 messages to Trash.*including unselected members in other folders/);
  f.run("storeRows.push({id:'new-arrival',accountId:'beta',folderId:'INBOX',threadId:'same'})");
  await f.confirm();assert.deepEqual(f.writes()[0].params.items.map(row=>row.emailId),['b','earlier']);
  assert.equal(f.run("storeRows.find(row=>row.id==='new-arrival').folderId"),'INBOX');
  assert.equal(f.writes()[0].params.folderWellKnownName,undefined);
});

test('accepted bulk deletion keeps confirmed-only Undo and restores failed rows after settlement', async t => {
  const f=fixture(t);f.select('b','c');f.run("delivery='accepted'");f.press();await f.confirm();
  assert.equal(f.run('undoOpIds'),null);assert.match(f.document.getElementById('status').textContent,/2 awaiting confirmation/);
  f.run(`storeRows[1].folderId='Trash';applyActionSettlement({outcomes:[
    {id:'b',kind:'remove',generation:1,status:'completed',opId:'op-b'},
    {id:'c',kind:'remove',generation:1,status:'failed',error:'Synthetic rejection',projection:{folderId:'INBOX',unread:false,isStarred:false}}
  ],opIds:['op-b']})`);await tick();
  assert.deepEqual(f.json('undoOpIds'),['op-b']);assert.deepEqual(f.json('shownEmails().map(row=>row.id)'),['a','c']);
  assert.match(f.document.getElementById('status').textContent,/1 completed.*1 failed/);
  const lost=fixture(t);lost.select('b','c');lost.run("delivery='lost'");lost.press();await lost.confirm();
  assert.equal(lost.run('undoOpIds'),null);assert.equal(lost.writes().length,1);assert.match(lost.document.getElementById('status').textContent,/2 unknown.*Refresh before retrying/);
});

test('rendered Features, Shortcuts and list help describe selection Delete and separate reader scope', t => {
  const f=fixture(t);f.run('paintFeatureCatalog();paintShortcuts()');
  assert.match(f.document.getElementById('features-catalog').textContent,/Delete and Backspace.*selected messages to Trash/);
  assert.match(f.document.getElementById('shortcuts-note').textContent,/including selected rows hidden by a filter/);
  assert.match(f.document.getElementById('shortcuts-note').textContent,/Independent readers keep their own message/);
  assert.match(f.document.getElementById('shortcuts-note').textContent,/exactly one visible message/);
  assert.match(f.document.getElementById('mail-view-help').textContent,/Delete.*selected messages/);
});

test('UI-RD-1: accountFolderKey ignores unreadCount but keeps totalCount; localBadgeOnly skips list reload on totalCount delta', async t => {
  const f = fixture(t);
  f.run(`
    const before = { id: 'alpha', email: 'alpha@fixture.invalid',
      folders: { primary: [{ id: 'INBOX', path: 'INBOX', name: 'Inbox', wellKnownName: 'inbox', unreadCount: 5, totalCount: 20 }], more: [] } };
    const unreadOnly = { id: 'alpha', email: 'alpha@fixture.invalid',
      folders: { primary: [{ id: 'INBOX', path: 'INBOX', name: 'Inbox', wellKnownName: 'inbox', unreadCount: 4, totalCount: 20 }], more: [] } };
    const totalChanged = { id: 'alpha', email: 'alpha@fixture.invalid',
      folders: { primary: [{ id: 'INBOX', path: 'INBOX', name: 'Inbox', wellKnownName: 'inbox', unreadCount: 4, totalCount: 21 }], more: [] } };
    const renamed = { id: 'alpha', email: 'alpha@fixture.invalid',
      folders: { primary: [{ id: 'INBOX', path: 'INBOX', name: 'Primary', wellKnownName: 'inbox', unreadCount: 4, totalCount: 20 }], more: [] } };
    globalThis.__keySame = accountFolderKey(before) === accountFolderKey(unreadOnly);
    globalThis.__keyTotalChanged = accountFolderKey(before) !== accountFolderKey(totalChanged);
    globalThis.__structSameOnTotal = accountFolderStructureKey(before) === accountFolderStructureKey(totalChanged);
    globalThis.__keyChanged = accountFolderKey(before) !== accountFolderKey(renamed);
    state.allInbox = false;
    state.accountId = 'alpha';
    state.folderId = 'INBOX';
    state.accounts = [before];
    mailAccountKey = accountFolderKey(before);
    mailAllAccountsKey = JSON.stringify(state.accounts.map(accountFolderKey));
    mailAccountStructureKey = accountFolderStructureKey(before);
    mailAllAccountsStructureKey = JSON.stringify(state.accounts.map(accountFolderStructureKey));
    globalThis.__listReloads = 0;
    loadList = async () => { globalThis.__listReloads += 1; };
    loadSnoozed = async () => {};
    renderAccounts();
  `);
  assert.equal(f.run('__keySame'), true, 'unreadCount delta must not change accountFolderKey');
  assert.equal(f.run('__keyTotalChanged'), true, 'totalCount delta must change accountFolderKey');
  assert.equal(f.run('__structSameOnTotal'), true, 'totalCount delta must not change accountFolderStructureKey');
  assert.equal(f.run('__keyChanged'), true, 'folder structure rename must change accountFolderKey');
  await f.run(`loadAccounts(undefined, [{ id: 'alpha', email: 'alpha@fixture.invalid',
    folders: { primary: [{ id: 'INBOX', path: 'INBOX', name: 'Inbox', wellKnownName: 'inbox', unreadCount: 4, totalCount: 20 }], more: [] } }])`);
  assert.equal(f.run('__listReloads'), 0, 'normal INBOX skips mail:listFromCache on unreadCount-only update');
  assert.equal(f.document.querySelector('[data-folder-id="INBOX"] .count, .folder-btn .count')?.textContent, '4');
  // Local remove (localBadgeOnly: true) with totalCount delta skips redundant list reload
  await f.run(`loadAccounts(undefined, [{ id: 'alpha', email: 'alpha@fixture.invalid',
    folders: { primary: [{ id: 'INBOX', path: 'INBOX', name: 'Inbox', wellKnownName: 'inbox', unreadCount: 3, totalCount: 19 }], more: [] } }], { localBadgeOnly: true })`);
  assert.equal(f.run('__listReloads'), 0, 'localBadgeOnly skips redundant list reload when only totalCount changes');
  // Server totalCount delta (not localBadgeOnly) must reload list
  await f.run(`loadAccounts(undefined, [{ id: 'alpha', email: 'alpha@fixture.invalid',
    folders: { primary: [{ id: 'INBOX', path: 'INBOX', name: 'Inbox', wellKnownName: 'inbox', unreadCount: 4, totalCount: 21 }], more: [] } }])`);
  assert.equal(f.run('__listReloads'), 1, 'server totalCount delta must reload list');
  await f.run(`(async () => {
    state.allInbox = true;
    state.allInboxUnreadOnly = true;
    await loadAccounts(undefined, [{ id: 'alpha', email: 'alpha@fixture.invalid',
      folders: { primary: [{ id: 'INBOX', path: 'INBOX', name: 'Inbox', wellKnownName: 'inbox', unreadCount: 3, totalCount: 21 }], more: [] } }]);
  })()`);
  assert.equal(f.run('__listReloads'), 2, 'Unread view must still reload list on accountsUpdated');
});

test('UI-RD-1: onAccountsUpdated coalesces via scheduleReload, resets stale snapshot, and skips sentFollowups on local read/star', async t => {
  const f = fixture(t);
  f.run(`
    globalThis.__timers = [];
    window.setTimeout = (fn, ms) => { if (ms === 150) __timers.push({ fn, ms }); return __timers.length + 1; };
    globalThis.__loadCalls = [];
    globalThis.__releaseFirst = null;
    loadAccounts = async (preferred, supplied, opts) => {
      __loadCalls.push({ preferred, supplied, localBadgeOnly: !!opts?.localBadgeOnly });
      if (__loadCalls.length === 1) await new Promise(resolve => { __releaseFirst = resolve; });
      return true;
    };
    const staleSnap = [{ id: 'alpha', email: 'alpha@fixture.invalid', folders: { primary: [{ id: 'INBOX', name: 'Inbox', unreadCount: 1, totalCount: 1 }], more: [] } }];
    onAccountsUpdated({ source: 'local', reason: 'read', accountIds: ['alpha'], accounts: staleSnap });
    onAccountsUpdated({ source: 'local', reason: 'star', accountIds: ['alpha'] });
    onAccountsUpdated({ source: 'local', reason: 'read', accountIds: ['alpha'] });
  `);
  assert.equal(f.run('__timers.length'), 1);
  assert.equal(f.run('__timers[0].ms'), 150);
  assert.equal(f.run('shouldRefreshSentFollowupsOnAccountsUpdated({ source: "local", reason: "read" })'), false);
  assert.equal(f.run('shouldRefreshSentFollowupsOnAccountsUpdated({ source: "local", reason: "star" })'), false);
  assert.equal(f.run('shouldRefreshSentFollowupsOnAccountsUpdated({ source: "local", reason: "remove" })'), true);
  assert.equal(f.run('shouldRefreshSentFollowupsOnAccountsUpdated({ source: "server", reason: "read" })'), true);
  f.run('globalThis.__firstFlush = __timers.shift().fn()');
  await tick();
  assert.equal(f.run('__loadCalls.length'), 1);
  assert.equal(f.run('__loadCalls[0].supplied'), null, 'newer event without accounts must clear stale snapshot');
  assert.equal(f.run('__loadCalls[0].localBadgeOnly'), true);
  assert.equal(f.run('reloadRunning'), true);
  // While first flush is in-flight, burst two more updates (one server) -> deduped into 1 trailing flush
  f.run(`
    onAccountsUpdated({ source: 'local', reason: 'read', accountIds: ['alpha'] });
    onAccountsUpdated({ source: 'server', accountIds: ['alpha'] });
  `);
  assert.equal(f.run('__timers.length'), 0, 'in-flight dedup waits for active flush to finish before scheduling trailing timer');
  f.run('__releaseFirst()');
  await f.run('__firstFlush');
  assert.equal(f.run('__timers.length'), 1, 'trailing coalesce schedules exactly one follow-up flush');
  assert.equal(f.run('__timers[0].ms'), 150);
  await f.run('__timers.shift().fn()');
  assert.equal(f.run('__loadCalls.length'), 2);
  assert.equal(f.run('__loadCalls[1].localBadgeOnly'), false, 'mixed local+server batch preserves full reload');
});

test('UI-RD-1: queueBulkRemoval sends 50 items in 1 batch and finishBulkRemoval respects pagination & conversation threads', async t => {
  const f = fixture(t);
  f.run(`
    const fifty = Array.from({ length: 50 }, (_, i) => ({
      id: 'm' + i, accountId: 'alpha', folderId: 'INBOX', subject: 'M ' + i,
      from: 'sender@fixture.invalid', date: '2026-11-05T00:00:00Z', unread: false
    }));
    storeRows = fifty.concat(Array.from({ length: 30 }, (_, i) => ({
      id: 'keep' + i, accountId: 'alpha', folderId: 'INBOX', subject: 'Keep ' + i,
      from: 'sender@fixture.invalid', date: '2026-11-05T00:00:00Z', unread: false
    })));
    state.emails = storeRows.map(row => ({ ...row }));
    state.listOffset = 0;
    state.listTotal = storeRows.length;
    globalThis.__reloads = 0;
    loadList = async () => { globalThis.__reloads += 1; };
    queueBulkRemoval('Move to Trash', [{ channel: 'mail:deleteBatch', params: { items: fifty.map(r => ({ emailId: r.id, accountId: r.accountId })) } }], fifty, 'trash');
  `);
  await f.settle();
  const batchSizes = f.json("calls.filter(c => c.channel === 'mail:deleteBatch').map(c => c.params.items.length)");
  assert.deepEqual(batchSizes, [50], '50-message bulk delete must coalesce into 1 IPC batch');
  assert.equal(f.run('__reloads'), 0, 'no next page so finishBulkRemoval deducts locally without loadList');
  assert.equal(f.run('state.emails.length'), 30);
  assert.equal(f.run('state.listTotal'), 30);

  // Multi-page mailbox (state.listTotal > state.listOffset + beforeCount): must call loadList() to avoid pagination hole
  f.run(`{
    __reloads = 0;
    state.listOffset = 0;
    state.listTotal = 500;
    const target = state.emails[0];
    const ep = beginRemovalRequest([target], 'trash');
    globalThis.__multiPage = finishBulkRemoval('Move to Trash', {
      outcomes: [{ id: target.id, kind: 'remove', status: 'completed', generation: 1, opId: 'op-mp' }],
      opIds: ['op-mp'], error: '', removalEpoch: ep,
    }, [target.id], { messages: [target], action: 'trash' });
  }`);
  await f.run('__multiPage');
  assert.equal(f.run('__reloads'), 1, 'multi-page list must reload instead of shrinking current page below page size');

  // Conversation mode deleting 1 message from a thread with threadCount > 1: must call loadList()
  f.run(`{
    __reloads = 0;
    state.prefs.conversation = true;
    state.listOffset = 0;
    state.listTotal = state.emails.length;
    state.emails[0].threadCount = 3;
    const target = state.emails[0];
    const ep = beginRemovalRequest([target], 'trash');
    globalThis.__threadSingle = finishBulkRemoval('Move to Trash', {
      outcomes: [{ id: target.id, kind: 'remove', status: 'completed', generation: 1, opId: 'op-th' }],
      opIds: ['op-th'], error: '', removalEpoch: ep,
    }, [target.id], { messages: [target], action: 'trash' });
  }`);
  await f.run('__threadSingle');
  assert.equal(f.run('__reloads'), 1, 'conversation mode with threadCount > 1 must reload to reveal remaining thread messages');
});

test('UI-RD-1: single-message delete optimistically hides row, cleans pendingRemovalMessages on throw, and restores reader on failed outcomes', async t => {
  const f = fixture(t);
  f.run(`
    globalThis.__releaseDelete = null;
    globalThis.__failDelete = false;
    const origCall = call;
    call = async (channel, params) => {
      if (channel === 'mail:delete') {
        calls.push({ channel, params });
        await new Promise((resolve, reject) => {
          globalThis.__releaseDelete = () => __failDelete ? reject(new Error('Synthetic delete error')) : resolve();
        });
        return origCall(channel, params);
      }
      return origCall(channel, params);
    };
  `);
  // Trigger row Delete on 'a' (which is currently open in reader) and confirm
  assert.equal(f.run('state.email.id'), 'a');
  f.document.querySelector('[data-email-id="a"] [data-action="delete"]').click();
  await tick();
  assert.equal(f.document.getElementById('confirm').open, true);
  f.document.getElementById('confirm-ok').click();
  await tick();
  // Before mail:delete resolves, 'a' is already optimistically hidden, reader cleared, focus moved to 'b'
  assert.deepEqual(f.json('shownEmails().map(r => r.id)'), ['b', 'c']);
  assert.equal(f.run('state.email'), null);
  assert.equal(f.document.activeElement?.closest('[data-email-id]')?.dataset?.emailId, 'b');
  assert.equal(f.run('undoOpIds'), null, 'Undo remains confirmed-only before IPC settles');
  // Now fail the IPC with a throw -> row 'a', reader state, and pendingRemovalMessages must all roll back
  f.run('__failDelete = true; __releaseDelete();');
  await f.settle();
  assert.deepEqual(f.json('shownEmails().map(r => r.id)'), ['a', 'b', 'c']);
  assert.equal(f.run('state.email?.id'), 'a', 'reader must restore after deleteFromList throw');
  assert.equal(f.run('optimisticRemovals.size'), 0);
  assert.equal(f.run('pendingRemovalMessages.size'), 0, 'rollback must clear pendingRemovalMessages');
  assert.equal(f.run('undoOpIds'), null);

  // Now test removeOpen when runBulk catches an IPC error (never rejects) -> finishBulkRemoval must restore reader
  const g = fixture(t);
  g.run(`
    delivery = 'lost';
    state.thread = [{ ...state.emails[0] }];
  `);
  assert.equal(g.run('state.email.id'), 'a');
  g.document.querySelector('#reader [data-action="trash"]').click();
  await g.confirm();
  assert.deepEqual(g.json('shownEmails().map(r => r.id)'), ['a', 'b', 'c']);
  assert.equal(g.run('state.email?.id'), 'a', 'removeOpen failed/unknown outcome must restore state.email');
  assert.equal(g.run('state.thread.length'), 1, 'removeOpen failed/unknown outcome must restore state.thread');
  // Test deleteFromList when mail:delete resolves with a failed outcome -> finishBulkRemoval must restore reader
  const h = fixture(t);
  h.run(`
    state.thread = [{ ...state.emails[0] }];
    const origCall = call;
    call = async (channel, params) => {
      if (channel === 'mail:delete') {
        calls.push({ channel, params });
        return { outcomes: [{ id: params.emailId, kind: 'remove', status: 'failed', error: 'Synthetic failure', generation: 1 }], opIds: [] };
      }
      return origCall(channel, params);
    };
  `);
  assert.equal(h.run('state.email.id'), 'a');
  h.document.querySelector('[data-email-id="a"] [data-action="delete"]').click();
  await h.confirm();
  assert.deepEqual(h.json('shownEmails().map(r => r.id)'), ['a', 'b', 'c']);
  assert.equal(h.run('state.email?.id'), 'a', 'deleteFromList failed outcome must restore state.email');
  assert.equal(h.run('state.thread.length'), 1, 'deleteFromList failed outcome must restore state.thread');
  assert.equal(h.run('pendingRemovalMessages.size'), 0);
});

test('UI-RD-1: setRead skips redundant second renderList when listGen and unread are unchanged', async t => {
  const f = fixture(t);
  f.run(`
    state.emails[0].unread = true;
    state.email = { ...state.emails[0] };
    globalThis.__renderCount = 0;
    const origRenderList = renderList;
    renderList = (...args) => { __renderCount += 1; return origRenderList(...args); };
    const origCall = call;
    call = async (channel, params) => {
      if (channel === 'mail:markRead') return { outcomes: [{ id: params.emailId, status: 'completed', generation: 1 }] };
      return origCall(channel, params);
    };
  `);
  await f.run('setRead(state.emails[0], true)');
  assert.equal(f.run('__renderCount'), 1, 'setRead must paint once when listGen and unread stay unchanged');
  // If listGen bumps during the async write, setRead must still repaint once more
  f.run(`
    __renderCount = 0;
    state.emails[0].unread = true;
    call = async (channel, params) => {
      if (channel === 'mail:markRead') {
        listGen += 1;
        return { outcomes: [{ id: params.emailId, status: 'completed', generation: 2 }] };
      }
      return null;
    };
  `);
  await f.run('setRead(state.emails[0], true)');
  assert.equal(f.run('__renderCount'), 2, 'setRead repaints when listGen changed during IPC wait');
});

test('UI-RD-1: mail:emailsUpdated arriving during loadAccounts->loadList after withinBurst runs a 2nd mail:listFromCache', async t => {
  const f = fixture(t);
  f.run(`
    loadList = origLoadList;
    loadSnoozed = async () => {};
    state.view = 'mail';
    state.allInbox = false;
    state.accountId = 'alpha';
    state.folderId = 'INBOX';
    const initialAccount = { id: 'alpha', email: 'alpha@fixture.invalid',
      folders: { primary: [{ id: 'INBOX', path: 'INBOX', name: 'Inbox', wellKnownName: 'inbox', unreadCount: 1, totalCount: 3 }], more: [] } };
    const updatedAccount = { id: 'alpha', email: 'alpha@fixture.invalid',
      folders: { primary: [{ id: 'INBOX', path: 'INBOX', name: 'Inbox', wellKnownName: 'inbox', unreadCount: 2, totalCount: 4 }], more: [] } };
    state.accounts = [initialAccount];
    mailAccountKey = accountFolderKey(initialAccount);
    mailAllAccountsKey = JSON.stringify(state.accounts.map(accountFolderKey));
    mailAccountStructureKey = accountFolderStructureKey(initialAccount);
    mailAllAccountsStructureKey = JSON.stringify(state.accounts.map(accountFolderStructureKey));
    globalThis.__timers = [];
    window.setTimeout = (fn, ms) => { if (ms === 150) __timers.push({ fn, ms }); return __timers.length + 1; };
    globalThis.__listFromCacheCalls = 0;
    globalThis.__releaseFirstList = null;
    globalThis.__firstListStarted = new Promise(resolve => { globalThis.__notifyFirstList = resolve; });
    call = async (channel, params) => {
      calls.push({ channel, params });
      if (channel === 'mail:listFromCache') {
        __listFromCacheCalls += 1;
        if (__listFromCacheCalls === 1) {
          __notifyFirstList();
          await new Promise(resolve => { __releaseFirstList = resolve; });
        }
        return { emails: storeRows.slice(), total: storeRows.length, syncDone: true };
      }
      return null;
    };
    onAccountsUpdated({ source: 'server', accountIds: ['alpha'], accounts: [updatedAccount] });
  `);
  assert.equal(f.run('__timers.length'), 1, 'initial accountsUpdated schedules reload timer');
  f.run('globalThis.__firstFlush = __timers.shift().fn()');
  await f.run('__firstListStarted');
  assert.equal(f.run('__listFromCacheCalls'), 1);
  assert.equal(f.run('reloadListStarted'), true);
  // Arrive mail:emailsUpdated after the 16ms withinBurst window while loadAccounts->loadList is still in-flight
  f.run(`
    reloadStartedAt = Date.now() - 50;
    onEmailsUpdated({ accountId: 'alpha' });
  `);
  assert.equal(f.run('reloadAgain'), true);
  f.run('__releaseFirstList()');
  await f.run('__firstFlush');
  assert.equal(f.run('__timers.length'), 1, 'trailing reload timer must be scheduled for mid-loadList emailsUpdated');
  await f.run('__timers.shift().fn()');
  assert.equal(f.run('__listFromCacheCalls'), 2, 'trailing flush must execute the 2nd mail:listFromCache without dropping the update');
});
