// Actual first-party shell with synthetic IPC and deterministic timers. No mail/network/credentials.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs'), path = require('node:path'), vm = require('node:vm');
const { JSDOM } = require('jsdom');
const tick = () => new Promise(resolve => setImmediate(resolve));
function fixture(t) {
  const root = path.resolve(__dirname, '../renderer');
  const dom = new JSDOM(fs.readFileSync(path.join(root, 'index.html'), 'utf8'), {
    url: 'https://fixture.invalid', runScripts: 'outside-only', pretendToBeVisual: true,
  });
  t.after(() => dom.window.close());
  const { window } = dom, { document } = window, timers = new Map(), frames = new Map(); let serial = 0, frameSerial = 0;
  window.morrow = { on() {}, invoke: async () => ({ success: true, data: null }) };
  window.HTMLElement.prototype.scrollIntoView = () => {};
  window.setTimeout = (fn, delay) => { const id = ++serial; timers.set(id, { fn, delay }); return id; };
  window.clearTimeout = id => timers.delete(id);
  window.requestAnimationFrame = fn => { const id = ++frameSerial; frames.set(id, fn); return id; };
  window.cancelAnimationFrame = id => frames.delete(id);
  for (const dialog of document.querySelectorAll('dialog')) {
    dialog.showModal = () => dialog.setAttribute('open', '');
    dialog.close = () => { dialog.removeAttribute('open'); dialog.dispatchEvent(new window.Event('close')); };
  }
  const run = code => vm.runInContext(code, dom.getInternalVMContext());
  const json = code => JSON.parse(run(`JSON.stringify(${code})`));
  const { readScriptManifest, scriptsForRole } = require('../renderer/window-scripts');
  for (const file of scriptsForRole('main', readScriptManifest(document))) {
    if (file === './app.js' || file === './motion.bundle.js') continue;
    run(fs.readFileSync(path.resolve(root, file), 'utf8'));
  }
  run(fs.readFileSync(path.join(root, 'app.js'), 'utf8').replace(/boot\(\)\.catch\([^\n]+\);\s*$/, ''));
  run(`wire(); state.view='mail'; state.accounts=['alpha','beta'].map(id=>({id,email:id+'@fixture.invalid',folders:{primary:[{id:'INBOX',name:'Inbox',wellKnownName:'inbox'},{id:'Archive',name:'Archive'}],more:[]}}));
    state.accountId='alpha'; state.folderId='INBOX'; state.allInbox=false; state.prefs.conversation=false;
    state.listSort={sortBy:'subject',sortDirection:'asc'}; offerChangelog=async()=>{};
    globalThis.calls=[]; globalThis.pending=[]; globalThis.deferCalls=false;
    globalThis.storeRows=Array.from({length:650},(_,n)=>({id:'m'+n,accountId:'alpha',folderId:'INBOX',
      subject:String(n).padStart(3,'0')+(n>=400?' needle':''),from:'sender@fixture.invalid',snippet:n===649?'ÉCOLE literal %_':'',
      date:'2026-11-05T00:00:00Z',hasBody:true,unread:n%2===0,isStarred:true}));
    globalThis.answer=(channel,p)=>{let rows=storeRows.filter(row=>(!p.accountId||row.accountId===p.accountId)&&(!p.folderId||row.folderId===p.folderId));
      if(p.filterUnread)rows=rows.filter(row=>row.unread); if(p.listFilter) rows=filteredEmails(rows,p.listFilter);
      rows.sort((a,b)=>a.subject.localeCompare(b.subject)*(p.sortDirection==='desc'?-1:1));
      if(channel==='mail:searchLocal')return rows.slice(0,100);
      return {emails:rows.slice(p.offset||0,(p.offset||0)+(p.limit||200)),total:rows.length,initialSyncDone:true};};
    call=async(channel,params)=>{calls.push({channel,params});const result=answer(channel,params);
      if(deferCalls)return new Promise(resolve=>pending.push(()=>resolve(result)));return result;};
    renderAccounts();`);
  const input = value => { document.getElementById('list-filter').value = value; document.getElementById('list-filter').dispatchEvent(new window.Event('input')); };
  const flush = async (delay = 180) => { for (const [id, item] of [...timers]) if (item.delay === delay) { timers.delete(id); item.fn(); } await tick(); };
  const flushFrames = async () => { for (const [id, fn] of [...frames]) { frames.delete(id); fn(); } await tick(); };
  return { run, json, document, input, flush, flushFrames, timers, frames };
}
test('whole selected view: beyond first page, exact totals, paging, sort, zero, literal Unicode and clear', async t => {
  const f = fixture(t); await f.run('loadList(false,0)');
  assert.equal(f.run('state.emails.length'),200); assert.equal(f.run('state.listTotal'),650);
  f.input('needle'); await f.flush();
  assert.equal(f.run('state.listTotal'),250); assert.equal(f.run('state.emails[0].id'),'m400');
  assert.equal(f.run('calls.at(-1).params.listFilter'),'needle');
  await f.run('changeListPage(1)'); assert.equal(f.run('state.listOffset'),200); assert.equal(f.run('state.emails.length'),50);
  await f.run('changeListPage(-1)'); assert.equal(f.run('state.emails[0].id'),'m400');
  await f.run("state.listSort.sortDirection='desc'; loadList(false,0)"); assert.equal(f.run('state.emails[0].id'),'m649');
  f.input('école literal %_'); await f.flush(); assert.equal(f.run('state.listTotal'),1); assert.equal(f.run('state.emails[0].id'),'m649');
  f.input('absent'); await f.flush(); assert.equal(f.run('state.listTotal'),0);
  assert.match(f.document.querySelector('#message-list .empty').textContent,/No downloaded messages.*match/);
  f.document.getElementById('filter-chip').click(); await f.flush(); assert.equal(f.run('state.listTotal'),650); assert.equal(f.run('state.listOffset'),0);
});
test('erasing a toolbar search restores the filtered Inbox even when a search reply arrives late', async t => {
  const f = fixture(t);
  f.run("state.searchAccountId='alpha'; storeRows=storeRows.slice(-2)");
  f.input('649');
  await f.flush();
  const search = f.document.getElementById('search-query');
  const edit = value => {
    search.value = value;
    search.dispatchEvent(new f.document.defaultView.Event('input', { bubbles: true }));
  };
  search.focus();
  edit('needle');
  f.run("calls.length=0; deferCalls=true; $('search-form').requestSubmit()");
  edit('need');
  assert.equal(f.run('state.query'), 'needle', 'nonempty revisions wait for Enter');
  f.run('deferCalls=false');
  edit('');
  assert.equal(f.run('state.query'), '', 'erasing the field alone leaves search');
  search.dispatchEvent(new f.document.defaultView.Event('search'));
  await tick();
  assert.deepEqual(f.json('calls.map(call => call.channel)'), ['mail:searchLocal', 'mail:listFromCache']);
  assert.equal(f.run('state.searchAccountId'), 'alpha');
  assert.equal(f.document.getElementById('list-filter').value, '649');
  assert.equal(f.document.activeElement, search);
  f.run('pending.shift()()');
  await tick();
  assert.equal(f.document.getElementById('list-title').textContent, 'Inbox');
  assert.deepEqual(f.json('state.emails.map(row => row.id)'), ['m649']);
});

function localFilterFixture(t) {
  const f = fixture(t);
  f.run(`state.localAccount={id:LOCAL_ACCOUNT_ID,isLocal:true,name:'Local Folders',folders:{primary:[
    {id:'saved',name:'Saved',type:'local'}, {id:'other',name:'Other',type:'local'}
  ]}};
  storeRows=[
    {...storeRows[0],id:'saved-1',accountId:LOCAL_ACCOUNT_ID,folderId:'saved',subject:'Receipt',textBody:'Serial %_42',toMe:true},
    {...storeRows[1],id:'saved-2',accountId:LOCAL_ACCOUNT_ID,folderId:'saved',subject:'Venue details',textBody:'Serial %_42',toMe:false}
  ];
  const baseAnswer=answer;
  answer=(channel,p)=>{
    if(channel==='mail:searchLocal') return storeRows.filter(row=>row.accountId===p.accountId
      && (!p.filterToMe||row.toMe) && row.textBody.toLowerCase().includes(p.query.toLowerCase()))
      .map(({textBody,...row})=>row);
    return baseAnswer(channel,p);
  };`);
  const element = id => f.document.getElementById(id);
  const search = element('search-query');
  return { ...f, search, filter: element('list-filter'), scope: element('search-account'),
    widen: element('local-filter-search'), back: element('local-filter-return'),
    dispatch: (target, name) => target.dispatchEvent(new f.document.defaultView.Event(name, { bubbles: true })),
  };
}

test('zero local matches offer explicit body search and both exits restore the literal filter and focus', async t => {
  const f = localFilterFixture(t);
  await f.run("selectFolder(LOCAL_ACCOUNT_ID,'saved')");
  f.run("state.searchAccountId='beta'; state.toMeOnly=true; calls.length=0");
  f.input('  Serial %_42  ');
  await f.flush();
  assert.deepEqual(f.json('calls.map(call=>call.channel)'), ['mail:listFromCache']);
  assert.equal(f.widen.hidden, false);
  f.widen.focus();
  assert.equal(f.document.activeElement, f.widen);
  f.widen.click();
  await tick();
  assert.deepEqual(f.json('calls.at(-1)'), { channel:'mail:searchLocal', params:{
    query:'Serial %_42',limit:100,sortBy:'subject',sortDirection:'asc',accountId:'__morrow_local__',filterToMe:true,
  } });
  assert.equal(f.search.value, 'Serial %_42');
  assert.equal(f.filter.value, '');
  assert.equal(f.document.activeElement, f.search);
  assert.equal(f.scope.value, '__morrow_local__');
  assert.deepEqual(f.json('shownEmails().map(row=>row.id)'), ['saved-1']);
  assert.equal(f.back.hidden, false);
  f.back.click();
  await tick();
  assert.equal(f.filter.value, '  Serial %_42  ');
  assert.equal(f.run('state.searchAccountId'), 'beta');
  assert.equal(f.document.activeElement, f.filter);
  assert.deepEqual(f.json('calls.at(-1).params'), {
    accountId:'__morrow_local__',folderId:'saved',limit:200,offset:0,listFilter:'Serial %_42',
    sortBy:'subject',sortDirection:'asc',filterToMe:true,
  });
  assert.equal(f.back.hidden, true);

  f.widen.click();
  f.scope.value = 'alpha';
  f.dispatch(f.scope, 'change');
  await tick();
  assert.equal(f.run('calls.at(-1).params.accountId'), 'alpha');
  f.search.value = '';
  f.dispatch(f.search, 'input');
  await tick();
  assert.equal(f.run('state.searchAccountId'), 'alpha');
  assert.equal(f.run('state.folderId'), 'saved');
  assert.equal(f.filter.value, '  Serial %_42  ');
  assert.equal(f.document.activeElement, f.filter);
});

test('folder navigation abandons the return and ignores a pending local search reply', async t => {
  const f = localFilterFixture(t);
  await f.run("selectFolder(LOCAL_ACCOUNT_ID,'saved')");
  f.run("state.searchAccountId='beta'");
  f.input('Serial %_42');
  await f.flush();
  f.run('deferCalls=true');
  f.widen.click();
  assert.equal(f.run('pending.length'), 1);
  f.run('deferCalls=false');
  await f.run("selectFolder('alpha','INBOX')");
  f.run('pending.shift()()');
  await tick();
  assert.equal(f.run('state.searchAccountId'), 'beta');
  assert.equal(f.document.getElementById('list-title').textContent, 'Inbox');
  assert.equal(f.search.value, '');
  assert.equal(f.filter.value, '');
  f.input('Serial %_42');
  await f.flush();
  assert.equal(f.widen.hidden, true);
  assert.equal(f.back.hidden, true);
});

test('local search offer waits for a successful zero after IME, debounce and refresh', async t => {
  const f = localFilterFixture(t);
  await f.run("selectFolder(LOCAL_ACCOUNT_ID,'saved')");
  f.input('missing');
  await f.flush();
  assert.equal(f.widen.hidden, false);
  f.dispatch(f.filter, 'compositionstart');
  f.input('Serial %_42');
  assert.equal(f.widen.hidden, true);
  f.widen.click();
  assert.equal(f.run('state.query'), '');
  f.dispatch(f.filter, 'compositionend');
  assert.equal(f.widen.hidden, true);
  f.run('deferCalls=true');
  await f.flush();
  assert.equal(f.widen.hidden, true);
  f.run('pending.shift()()');
  await tick();
  assert.equal(f.widen.hidden, false);
  f.run(`deferCalls=false;
    const listCall=call;
    call=async()=>{throw new Error('Synthetic filter failure')};
    globalThis.failedRefresh=loadList(false,0).catch(()=>{})`);
  assert.equal(f.widen.hidden, true);
  await f.run('failedRefresh');
  assert.equal(f.widen.hidden, true);
  await f.run('call=listCall; loadList(false,0)');
  assert.equal(f.widen.hidden, false);
  f.widen.click();
  f.dispatch(f.search, 'compositionstart');
  f.search.value = '';
  f.dispatch(f.search, 'search');
  assert.equal(f.run('state.query'), 'Serial %_42');
  f.search.value = 'revised';
  f.dispatch(f.search, 'compositionend');
  assert.equal(f.run('state.query'), 'Serial %_42');
});

test('filtered All Account Mail Unread pages retain the open reader and show each match once', async t => {
  const f = fixture(t);
  f.run(`state.allInbox=true; state.allInboxUnreadOnly=true;
    storeRows=storeRows.slice(0,401).map(row=>({...row,subject:'Weekly update '+row.subject,unread:true}));
    const originalAnswer=answer;
    answer=(channel,p)=>{
      if(channel==='mail:openEmail') return {email:{...storeRows.find(row=>row.id===p.emailId),textBody:'Weekly body'}};
      if(channel==='mail:markRead') { storeRows.find(row=>row.id===p.emailId).unread=!p.isRead; return {}; }
      if(p?.aggregateView!=='unread') return originalAnswer(channel,p);
      const held=p.retainIds?.[0];
      const rows=filteredEmails(storeRows,p.listFilter).filter(row=>row.unread||row.id===held);
      const page=rows.slice(p.offset,p.offset+p.limit);
      const extra=rows.find(row=>row.id===held&&!page.includes(row));
      const emails=(extra?[...page,extra]:page).map(row=>({...row}));
      return {emails,total:rows.length,geometry:{pageSize:page.length}};
    };`);
  f.input('Weekly update'); await f.flush();
  await f.run("openMessage('m0',false)");
  assert.equal(f.run('state.email.unread'),false);
  const visibleIds = () => Array.from(f.document.querySelectorAll('#message-list .message-row'), row => row.dataset.emailId);
  const first = visibleIds();
  assert.equal(first.length,200); assert.equal(first[0],'m0');
  await f.run('changeListPage(1)');
  const second = visibleIds();
  assert.equal(second.length,200);
  assert.equal(f.document.getElementById('list-page-status').textContent,'201–400 / 401 downloaded');
  assert.equal(f.document.getElementById('list-next').disabled,false);
  await f.run('loadList(false)');
  assert.deepEqual(visibleIds(),second);
  assert.equal(f.run('state.unreadHold.id'),'m0');
  await f.run('changeListPage(1)');
  const third = visibleIds();
  assert.deepEqual(third,['m400']);
  assert.equal(new Set([...first,...second,...third]).size,401);
  assert.equal(f.document.getElementById('list-next').disabled,true);
  assert.equal(f.run('state.email.id'),'m0');
  assert.match(f.document.querySelector('#reader h2').textContent,/Weekly update 000/);
  await f.run('changeListPage(-1)'); await f.run('changeListPage(-1)');
  assert.deepEqual(visibleIds(),first);
  f.input('Weekly update 001'); await f.flush();
  assert.equal(f.run('state.unreadHold'),null);
});
test('physical draft notifications reload same-account Starred without widening other views', async t => {
  const f = fixture(t);
  await f.run(`state.folderId='__morrow_starred__';
    state.accounts[0].folders.primary.push({id:state.folderId,name:'Starred',type:'virtual',view:{flagged:true},syncs:false});
    storeRows=[{...storeRows[0],folderId:'Drafts',subject:'Budget review',isDraft:true}];
    const originalAnswer=answer;
    answer=(channel,p)=>originalAnswer(channel,p.folderId==='__morrow_starred__'?{...p,folderId:null}:p);
    loadList(false);`);
  f.input('Budget review'); await f.flush();
  assert.equal(f.run('state.listTotal'),1);
  const loads = () => f.run("calls.filter(({channel})=>channel==='mail:listFromCache'||channel==='mail:searchLocal').length");
  const before = loads();
  f.run("storeRows[0].subject='Planning notes'; onEmailsUpdated({accountId:'beta',folderId:'Drafts'})");
  await f.flush(150);
  assert.equal(loads(),before);
  f.run("onEmailsUpdated({accountId:'alpha',folderId:'Drafts'}); onEmailsUpdated({accountId:'alpha',folderIds:['Drafts']})");
  await f.flush(150);
  assert.equal(loads(),before+1);
  assert.equal(f.run('state.listTotal'),0);
  assert.match(f.document.querySelector('#message-list .empty').textContent,/No downloaded messages.*match/);

  f.run("state.folderId='INBOX'; onEmailsUpdated({accountId:'alpha',folderId:'Drafts'})");
  await f.flush(150);
  assert.equal(loads(),before+1);
  f.run("state.folderId='__morrow_starred__'; state.allInbox=true; onEmailsUpdated({accountId:'beta',folderId:'Drafts'})");
  await f.flush(150);
  assert.equal(loads(),before+1);
  f.run("onEmailsUpdated({accountId:'beta',folderId:'INBOX'})"); await f.flush(150);
  assert.equal(loads(),before+2);
  f.run("state.query='Planning'; state.searchAccountId='beta'; onEmailsUpdated({accountId:'alpha',folderId:'Drafts'})");
  await f.flush(150);
  assert.equal(loads(),before+2);
  f.run("onEmailsUpdated({accountId:'beta',folderId:'Drafts'})"); await f.flush(150);
  assert.equal(loads(),before+3);
  assert.equal(f.run('calls.at(-1).params.accountId'),'beta');
});
test('request contract preserves scope and flags and suppresses filtered cursors without changing toolbar search', t => {
  const f=fixture(t);
  for(const source of [
    {accountId:'alpha',folderId:'INBOX'}, {accountId:'local',folderId:'saved'},
    {allInbox:true,accounts:[]}, {allInbox:true,aggregateView:'unread'}, {allInbox:true,aggregateView:'starred'}
  ]) {
    const request=f.json(`mailListRequest(${JSON.stringify({...source,listFilter:' needle ',offset:200,toMeOnly:true,pageCursor:{offset:200},listSort:{sortBy:'subject',sortDirection:'desc'}})})`);
    assert.equal(request.params.listFilter,'needle'); assert.equal(request.params.offset,200); assert.equal(request.params.filterToMe,true);
    assert.equal(request.params.sortBy,'subject'); assert.equal(request.params.pageCursor,undefined);
    if(source.folderId) assert.equal(request.params.folderId,source.folderId);
    if(source.aggregateView)assert.equal(request.params.aggregateView,source.aggregateView);
  }
  const search=f.json("mailListRequest({query:'hello',listFilter:'needle'})");
  assert.equal(search.channel,'mail:searchLocal'); assert.equal(search.params.listFilter,undefined); assert.equal(search.params.limit,100);
});
test('stale response cannot replace typed query during debounce; clear and navigation discard earlier responses', async t => {
  const f=fixture(t); await f.run('loadList(false,0)');
  f.document.querySelector('[data-email-id="m1"] .row-check').click();
  f.run('deferCalls=true; globalThis.oldLoad=loadList(false,200)');
  f.input('needle'); f.run('pending.shift()()'); await f.run('oldLoad');
  assert.equal(f.run('state.listOffset'),0); assert.equal(f.run('state.emails[0].id'),'m0');
  await f.flush(); assert.equal(f.run('pending.length'),1);
  f.input(''); await f.flush(); assert.equal(f.run('pending.length'),2);
  f.run('pending.pop()()'); await tick(); assert.equal(f.run('state.listTotal'),650);
  f.run('pending.shift()()'); await tick(); assert.equal(f.run('state.listTotal'),650);
  assert.deepEqual(f.json('state.selectedIds'), ['m1']);
  f.input('needle'); await f.flush();
  f.run("state.folderId='Archive'; document.getElementById('list-filter').value=''; globalThis.nav=loadList(false,0)");
  f.run('pending.pop()()'); await f.run('nav');
  f.run('pending.shift()()'); await tick(); assert.equal(f.run('state.folderId'),'Archive'); assert.equal(f.run('state.emails.length'),0);
  assert.deepEqual(f.json('state.selectedIds'), [], 'filter selection stays in its original folder');
});
test('Drafts renders a later To match with Recipient hidden and ignores an obsolete filter after clear', async t => {
  const f = fixture(t);
  f.run(`state.accounts[0].folders.primary.push({id:'provider-drafts',name:'Unsent',wellKnownName:'drafts'});
    state.folderId='provider-drafts'; state.mailHiddenColumns=['recipient'];
    storeRows=storeRows.slice(0,206).map(row=>({...row,folderId:state.folderId,isDraft:true}));
    storeRows[0].to=['supplier@fixture.invalid'];
    storeRows[205].to=['supplier@fixture.invalid',{name:'Approvals',address:'approve@fixture.invalid'}];
    const baseAnswer=answer;
    answer=(channel,p)=>channel==='mail:listFromCache' && p.accountId==='alpha'
      && p.folderId==='provider-drafts' && p.listFilter==='approve@fixture.invalid'
      ? {emails:[storeRows[205]],total:1,initialSyncDone:true} : baseAnswer(channel,p);`);
  await f.run('loadList(false,0)');
  assert.equal(f.run('state.listTotal'),206);
  assert.equal(f.document.getElementById('list-filter').placeholder,'Filter drafts by To or text');
  assert.equal(f.run("shownEmails().some(row=>row.id==='m205')"),false);
  f.run("commitSelection({ids:['m0'],anchor:'m0'})");
  f.input('approve@fixture.invalid'); await f.flush();
  assert.deepEqual([...f.document.querySelectorAll('.message-row')].map(row=>row.dataset.emailId),['m205']);
  assert.equal(f.document.querySelectorAll('.draft-recipient-preview, [data-mail-column="recipient"]').length,0);
  assert.deepEqual(f.json('state.selectedIds'),['m0']);
  f.run('deferCalls=true');
  f.input('approve@fixture.invalid'); await f.flush();
  f.document.getElementById('filter-chip').click(); await f.flush();
  f.run('pending.pop()()'); await tick();
  f.run('pending.shift()()'); await tick();
  assert.equal(f.run('state.listTotal'),206);
  assert.equal(f.run('shownEmails().length'),200);
  assert.equal(f.run('state.listOffset'),0);
  assert.deepEqual(f.json('state.selectedIds'),['m0']);
  f.run("state.query='toolbar search'; state.emails=[storeRows[205]]");
  f.input('approve@fixture.invalid');
  assert.equal(f.run('shownEmails().length'),0,'bounded toolbar results still filter by text');
});
test('typing keeps the displayed page and its selection targets until one result paints', async t => {
  const f = fixture(t);
  await f.run('loadList(false,0)');
  const list = f.document.getElementById('message-list');
  const original = list.querySelector('.message-row');
  f.run("commitSelection({ids:['m2'],anchor:'m2'})");
  f.run('globalThis.paints=0; const paint=renderList; renderList=()=>{ paints++; paint(); }; calls.length=0;');
  for (const term of ['n', 'ne', 'needle']) f.input(term);
  assert.equal(f.run('paints'), 0);
  assert.equal(f.run('calls.length'), 0);
  assert.equal(list.querySelector('.message-row'), original);
  assert.equal(f.run('shownEmails()[0].id'), original.dataset.emailId);
  assert.equal(f.document.getElementById('list-next').disabled, true);
  f.run("deferCalls=true");
  await f.flush();
  f.run("commitSelection({ids:['m1'],anchor:'m1'})");
  assert.equal(f.run('shownEmails()[0].id'), original.dataset.emailId);
  f.run('paints=0; pending.shift()()');
  await tick();
  assert.equal(f.run('paints'), 1);
  assert.deepEqual(f.json('calls.map(call => call.params.listFilter)'), ['needle']);
  assert.equal(list.querySelector('.message-row').dataset.emailId, 'm400');
  assert.deepEqual(f.json('selectedMessages().map(row => row.id)'), ['m1']);
});

test('composition submits the committed phrase once and refreshes never query provisional text', async t => {
  const f = fixture(t);
  f.run("storeRows[649].subject='發票'");
  f.input('needle');
  await f.flush();
  const field = f.document.getElementById('list-filter');
  const event = name => new f.document.defaultView.Event(name);
  field.dispatchEvent(event('compositionstart'));
  f.run('calls.length=0');
  f.input('fa');
  await f.flush();
  assert.equal(f.run('calls.length'), 0);
  await f.run('loadList(false,0)');
  assert.equal(f.run('calls.at(-1).params.listFilter'), 'needle');
  f.input('發票');
  field.dispatchEvent(event('compositionend'));
  f.input('發票'); // Some platforms emit a final input after compositionend.
  await f.flush();
  assert.deepEqual(f.json('calls.map(call => call.params.listFilter)'), ['needle','發票']);
  assert.deepEqual(f.json('shownEmails().map(row => row.id)'), ['m649']);
});

test('hidden selection survives host filtering and stays part of reviewed Delete targets', async t => {
  const f=fixture(t); await f.run('loadList(false,0)');
  f.run("state.selectedIds=['m1','m2']; state.selectionAnchor='m1'; renderList()");
  f.input('needle'); await f.flush();
  assert.deepEqual(f.json('state.selectedIds'),['m1','m2']);
  assert.deepEqual(f.json('shellDeleteSelection().map(row=>row.id)'),['m1','m2']);
  assert.equal(f.run('shownEmails().some(row=>state.selectedIds.includes(row.id))'),false);
  f.input(''); await f.flush(); assert.deepEqual(f.json('shellDeleteSelection().map(row=>row.id)'),['m1','m2']);
});

async function checkedSecondPage(t) {
  const f = fixture(t);
  await f.run('loadList(false,0)');
  // Observe which action the reader resolves without performing either removal.
  f.run(`state.email=state.emails[0];
    trashOpen=row=>[row.id]; bulkTrash=rows=>rows.map(row=>row.id);`);
  await f.run('changeListPage(1)');
  f.document.querySelector('[data-email-id="m201"] .row-check').click();
  assert.equal(f.run('state.email.id'), 'm0');
  assert.deepEqual(f.json('deleteFromReader(state.email)'), ['m201']);
  return f;
}

test('clearing before the debounce keeps the checked second-page message as the Delete target', async t => {
  const f = await checkedSecondPage(t);
  f.run('calls.length=0');
  f.input('n');
  f.input('');
  assert.equal(f.run('calls.length'), 0);
  await f.flush();
  assert.deepEqual(f.json("calls.map(({params})=>[params.listFilter||'',params.offset])"), [['',0]]);
  assert.equal(f.run('state.emails[0].id'), 'm0');
  assert.deepEqual(f.json('state.selectedIds'), ['m201']);
  assert.deepEqual(f.json('deleteFromReader(state.email)'), ['m201']);

  await f.run('changeListPage(1)');
  assert.deepEqual(f.json('state.selectedIds'), []);
  f.document.querySelector('[data-email-id="m201"] .row-check').click();
  await f.run("changeMailListSort('subject')");
  assert.deepEqual(f.json('state.selectedIds'), [], 'ordinary sorting prunes an off-page selection');
  assert.deepEqual(f.json('deleteFromReader(state.email)'), ['m0']);
});

test('a failed filter keeps the checked message when a refresh retries the same phrase', async t => {
  const f = await checkedSecondPage(t);
  f.run("const workingCall=call; call=async()=>{throw new Error('Synthetic filter failure')}");
  f.input('needle');
  await f.flush();
  assert.equal(f.run('state.listFilterError'), true);
  assert.deepEqual(f.json('deleteFromReader(state.email)'), ['m201']);
  // Let a background refresh supersede the retry without another input event.
  f.run(`call=workingCall;
    deferCalls=true;
    globalThis.retry=loadList(false,0);
    globalThis.refresh=loadList(false,0);`);
  assert.equal(f.run('pending.length'), 2);
  f.run('pending.shift()()');
  assert.equal(await f.run('retry'), null);
  f.run('pending.shift()()');
  await f.run('refresh');
  assert.equal(f.run('state.listFilterError'), false);
  assert.equal(f.run('state.emails[0].id'), 'm400');
  assert.deepEqual(f.json('state.selectedIds'), ['m201']);
  assert.deepEqual(f.json('deleteFromReader(state.email)'), ['m201']);
});

test('actual sorting retains filter-hidden Delete targets but prunes ordinary off-page selection', async t => {
  const f=fixture(t); await f.run('loadList(false,0)');
  f.run("state.selectedIds=['m1','m2']; state.selectionAnchor='m1'; renderList()");
  f.input('needle'); await f.flush();
  // This newly selected matching row is not in the filter-retained snapshot.
  f.run("state.selectedIds.push('m400'); renderList()");
  assert.deepEqual(f.json('shellDeleteSelection().map(row=>row.id)'),['m1','m2','m400']);
  await f.run("changeMailListSort('subject')");
  assert.equal(f.run('state.listSort.sortDirection'),'desc');
  assert.equal(f.run('state.listOffset'),0);
  assert.equal(f.run('state.emails[0].id'),'m649');
  assert.equal(f.run("state.emails.some(row=>['m1','m2','m400'].includes(row.id))"),false);
  assert.deepEqual(f.json('state.selectedIds'),['m1','m2']);
  assert.deepEqual(f.json('shellDeleteSelection().map(row=>({id:row.id,accountId:row.accountId}))'),[
    {id:'m1',accountId:'alpha'}, {id:'m2',accountId:'alpha'},
  ]);
  assert.equal(f.run('shownEmails().some(row=>state.selectedIds.includes(row.id))'),false);
  f.input(''); await f.flush();
  await f.run("changeMailListSort('subject')");
  await f.run("changeMailListSort('subject')");
  assert.equal(f.run('state.listSort.sortDirection'),'desc');
  assert.equal(f.run('shownEmails().some(row=>state.selectedIds.includes(row.id))'),false);
  assert.deepEqual(f.json('state.selectedIds'),['m1','m2']);
  assert.deepEqual(f.json('shellDeleteSelection().map(row=>row.id)'),['m1','m2']);
});
test('Search and Outbox filter their explicitly bounded loaded rows with honest labels', async t => {
  const f=fixture(t); await f.run("state.query='some search'; loadList(false,0)");
  const before=f.run('calls.length'); f.input('needle'); await f.flush();
  assert.equal(f.run('calls.length'),before); assert.equal(f.document.getElementById('list-filter').placeholder,'Filter returned results');
  assert.match(f.document.getElementById('list-coverage').textContent,/up to 100/);
  f.run("state.query=''; state.outbox=true; state.emails=storeRows.slice(0,10)");
  f.input('mismatch'); await f.flush(); assert.equal(f.run('calls.length'),before);
  assert.equal(f.document.getElementById('list-filter').placeholder,'Filter loaded Outbox');
  assert.match(f.document.getElementById('list-coverage').textContent,/loaded Outbox/);
});
test('typing the bounded filter does not discard an in-flight toolbar search or Outbox load', async t => {
  const f=fixture(t); await f.run('loadList(false,0)');
  f.run("state.query='query'; deferCalls=true; globalThis.searchLoad=loadList(false,0)");
  f.input('049'); await f.flush(); assert.equal(f.run('state.listLoading'),true); f.run('pending.shift()()'); await f.run('searchLoad');
  assert.equal(f.run('state.emails.length'),100);
  assert.deepEqual(f.json('shownEmails().map(row=>row.id)'),['m49']);
  f.run(`state.query=''; state.outbox=true;
    loadScheduled=async()=>{await new Promise(resolve=>{globalThis.finishScheduled=resolve});
      state.outboxRows=[{id:'send1',accountId:'alpha',subject:'Scheduled needle',sendAt:'2026-12-01T00:00:00Z'}];state.outboxCount=1;};
    globalThis.outboxLoad=loadList(false,0)`);
  f.input('needle'); await f.flush(); assert.equal(f.run('state.listLoading'),true); f.run('finishScheduled()'); await f.run('outboxLoad');
  assert.deepEqual(f.json('shownEmails().map(row=>row.id)'),['send1']);
});

test('rendered Features and filter help describe downloaded-view and bounded-mode coverage', t => {
  const f=fixture(t); f.run('paintFeatureCatalog()');
  const catalog=f.document.getElementById('features-catalog').textContent;
  assert.match(catalog,/Filter downloaded view matches all saved messages in the selected local folder before paging/);
  assert.match(catalog,/Filter downloaded view matches a case-insensitive literal phrase/);
  assert.match(catalog,/Search all Local Folders for this text.*across Local Folders/);
  assert.match(catalog,/it also matches any saved To address or name, even when Recipient is hidden/);
  assert.match(catalog,/Ordinary selections remain only for rows on that page; selections retained when filtering also stay selected across later sorts, even when outside that page/);
  assert.doesNotMatch(catalog,/selection remains only for rows on that page/);
  assert.match(catalog,/Search filters only its returned results \(up to 100\); Outbox filters its loaded rows/);
  assert.match(catalog,/A read message held open in Unread appears only on its ordered page/);
  assert.match(catalog,/Per-account Starred and Unread refresh when downloaded mail changes in that account’s folders/);
  assert.match(f.document.getElementById('list-filter-help').textContent,/across all downloaded messages in the selected folder or view/);
  assert.match(f.document.getElementById('list-filter-help').textContent,/Back to filtered folder or clear the toolbar search/);
  assert.match(f.document.getElementById('list-filter-help').textContent,/matches any saved To name or address/);
  assert.match(f.document.getElementById('list-filter-help').textContent,/Settings → Mail & Sync controls sync history/);
});

test('a failed filter reports unavailable results without stale totals or a stuck loading label, then retries', async t => {
  const f=fixture(t); await f.run('loadList(false,0)');
  f.run("globalThis.workingCall=call; call=async()=>{throw new Error('Synthetic filter failure')}");
  f.input('needle'); await f.flush();
  assert.equal(f.run('state.listLoading'),false);
  assert.equal(f.run('state.listFilterError'),true);
  assert.match(f.document.getElementById('list-coverage').textContent,/Could not filter/);
  assert.doesNotMatch(f.document.getElementById('list-coverage').textContent,/650 matches|Filtering/);
  assert.match(f.document.querySelector('#message-list .empty').textContent,/Could not filter/);
  assert.equal(f.document.getElementById('list-next').disabled,true);
  assert.equal(f.document.getElementById('list-page-status').textContent,'Filter results unavailable');
  f.run('call=workingCall'); f.input('needle'); await f.flush();
  assert.equal(f.run('state.listFilterError'),false);
  assert.equal(f.run('state.listTotal'),250);
  assert.equal(f.document.getElementById('list-next').disabled,false);
  assert.match(f.document.getElementById('list-coverage').textContent,/250 matches/);
});

test('knownTotal is sent only on explicit pagination, omitted on refreshes, and recounts on shrunk empty page', async t => {
  const f = fixture(t);
  await f.run('loadList(false,0)');
  assert.equal(f.run('calls.at(-1).params.offset'), 0);
  assert.equal(f.run('calls.at(-1).params.knownTotal'), undefined);

  await f.run('changeListPage(1)');
  assert.equal(f.run('calls.at(-1).params.offset'), 200);
  assert.equal(f.run('calls.at(-1).params.knownTotal'), 650);

  // Non-paging refreshes at offset > 0 must omit knownTotal.
  await f.run('loadList(false)');
  assert.equal(f.run('calls.at(-1).params.offset'), 200);
  assert.equal(f.run('calls.at(-1).params.knownTotal'), undefined);
  await f.run('loadList()');
  assert.equal(f.run('calls.at(-1).params.offset'), 200);
  assert.equal(f.run('calls.at(-1).params.knownTotal'), undefined);

  // Default downloadedListRequest (useKnownTotal=false) omits knownTotal.
  assert.equal(f.run('downloadedListRequest("", 200, undefined, false, true).params.knownTotal'), undefined);
  // Changed listFilter must omit knownTotal even if useKnownTotal=true and offset > 0.
  assert.equal(f.run('downloadedListRequest("needle", 200, undefined, false, true, true).params.knownTotal'), undefined);
  // Changed scope must omit knownTotal even if useKnownTotal=true and offset > 0.
  f.run("state.folderId='Archive'");
  assert.equal(f.run('downloadedListRequest("", 200, undefined, false, true, true).params.knownTotal'), undefined);
  // Live network refresh must omit knownTotal even if useKnownTotal=true.
  f.run("state.folderId='INBOX'");
  assert.equal(f.run('downloadedListRequest("", 200, undefined, true, false, true).params.knownTotal'), undefined);

  // When knownTotal echoes a stale total for an empty page after cache shrink, recount without knownTotal and fall back.
  f.run(`
    const baseAnswer = answer;
    storeRows = storeRows.slice(0, 150);
    answer = (channel, p) => {
      const res = baseAnswer(channel, p);
      if (channel === 'mail:listFromCache' && p.knownTotal !== undefined) {
        return { ...res, total: p.knownTotal };
      }
      return res;
    };
    state.listOffset = 0;
    state.listTotal = 650;
    calls.length = 0;
  `);
  await f.run('changeListPage(1)');
  assert.deepEqual(
    f.json('calls.map(c => [c.params.offset, c.params.knownTotal ?? null])'),
    [[200, 650], [200, null], [0, null]],
  );
  assert.equal(f.run('state.listOffset'), 0);
  assert.equal(f.run('state.listTotal'), 150);
  assert.equal(f.run('state.emails.length'), 150);
});

test('SF-4: 500 nested folders/labels decouple #folder-filter from account side-effects and coalesce picker/provider filters with sync flush', async t => {
  const f = fixture(t);
  const { window } = f.document.defaultView ? { window: f.document.defaultView } : { window: null };
  const EventCtor = f.document.defaultView.Event;
  const KeyCtor = f.document.defaultView.KeyboardEvent;

  const imapMore = [];
  const gmailLabels = [];
  for (let g = 0; g < 20; g++) {
    const group = `Dept${String(g).padStart(2, '0')}`;
    imapMore.push({ id: group, name: group });
    gmailLabels.push({ id: `L_${group}`, name: group, editable: true });
    for (let c = 0; c < 4; c++) {
      const sub = `${group}/Team${c}`;
      imapMore.push({ id: sub, name: sub });
      gmailLabels.push({ id: `L_${sub}`, name: sub, parentId: `L_${group}`, editable: true });
      for (let k = 0; k < 5; k++) {
        const tag = g === 17 && c === 2 && k === 3 ? 'ZenithQuarterlyAudit' : `Box_${g}_${c}_${k}`;
        const leaf = `${sub}/${tag}`;
        imapMore.push({ id: leaf, name: leaf });
        gmailLabels.push({ id: `L_${leaf}`, name: leaf, parentId: `L_${sub}`, editable: true });
      }
    }
  }
  assert.equal(imapMore.length, 500);
  assert.equal(gmailLabels.length, 500);

  f.run(`
    state.accounts = [{
      id: 'alpha',
      email: 'alpha@fixture.invalid',
      platform: 'imap',
      imapSmtpProfile: 'gmail',
      delimiter: '/',
      folders: {
        primary: [{ id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox' }],
        more: ${JSON.stringify(imapMore)},
      },
    }];
    state.accountId = 'alpha';
    state.folderId = 'INBOX';
    state.providerFolders = { accountId: 'alpha', api: true, folders: ${JSON.stringify(gmailLabels)} };
    globalThis.sf4Counts = { vacation: 0, settings: 0, recipients: 0 };
    refreshMailVacation = async () => { sf4Counts.vacation++; };
    renderSettingsAccounts = () => { sf4Counts.settings++; };
    paintDraftRecipients = () => { sf4Counts.recipients++; };
    renderAccounts();
    sf4Counts = { vacation: 0, settings: 0, recipients: 0 };
  `);

  // 1. #folder-filter: 10-char typing must trigger 0 account side-effects and keep DOM updates fast.
  const folderFilter = f.document.getElementById('folder-filter');
  const folderTimings = [];
  for (const ch of 'zenithquar') {
    folderFilter.value += ch;
    const t0 = performance.now();
    folderFilter.dispatchEvent(new EventCtor('input', { bubbles: true }));
    folderTimings.push(performance.now() - t0);
  }
  assert.deepEqual(f.json('sf4Counts'), { vacation: 0, settings: 0, recipients: 0 });
  const visibleFolderNames = [...f.document.querySelectorAll('#folders button.folder .name')].map(n => n.textContent);
  assert.deepEqual(visibleFolderNames, ['Dept17', 'Team2', 'ZenithQuarterlyAudit']);
  assert.equal(f.document.querySelector('#folders button.folder.is-filter-match .name').textContent, 'ZenithQuarterlyAudit');
  // After initial filter tree transition on first char, subsequent cached keystrokes stay < 3 ms (ignoring at most 1 GC/VM jitter outlier).
  const sortedSteady = folderTimings.slice(1).sort((a, b) => a - b);
  const steadyMedianMs = sortedSteady[Math.floor(sortedSteady.length / 2)];
  const steadyP89Ms = sortedSteady[sortedSteady.length - 2];
  assert.ok(steadyMedianMs < 3 && steadyP89Ms < 3, `expected steady #folder-filter DOM update < 3 ms (median=${steadyMedianMs.toFixed(3)} ms, p89=${steadyP89Ms.toFixed(3)} ms, timings=${folderTimings.map(n => n.toFixed(3)).join(', ')})`);

  // Escape clears non-empty #folder-filter and restores full tree synchronously.
  folderFilter.focus();
  folderFilter.dispatchEvent(new KeyCtor('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
  assert.equal(folderFilter.value, '');
  assert.equal(f.document.querySelectorAll('#folders button.folder').length, 507);
  assert.deepEqual(f.json('sf4Counts'), { vacation: 0, settings: 0, recipients: 0 });

  // 2. #move-picker-filter: coalesces multiple inputs into 1 rAF and flushes synchronously on ArrowDown + Enter.
  f.run("openRelocatePicker('gmail', { id: 'L_Dept00', name: 'Dept00' }, state.accounts[0], state.providerFolders.folders, '/');");
  const moveFilter = f.document.getElementById('move-picker-filter');
  f.frames.clear();
  for (const ch of 'zenithquar') {
    moveFilter.value += ch;
    moveFilter.dispatchEvent(new EventCtor('input', { bubbles: true }));
  }
  assert.equal(f.frames.size, 1, 'multiple inputs within a frame coalesce to 1 rAF');
  assert.equal(f.run('moveSession.query'), '', 'rAF has not fired before flush');
  moveFilter.dispatchEvent(new KeyCtor('keydown', { key: 'ArrowDown', bubbles: true, cancelable: true }));
  assert.equal(f.frames.size, 0, 'ArrowDown synchronously flushes pending rAF');
  assert.equal(f.run('moveSession.query'), 'zenithquar');
  const moveNames = [...f.document.querySelectorAll('#move-picker-tree .move-node')].map(n => n.textContent);
  assert.ok(moveNames.includes('ZenithQuarterlyAudit'), JSON.stringify(moveNames));

  // Rapid re-type + immediate ArrowDown/Enter without waiting for rAF must target latest query.
  moveFilter.value = '';
  for (const ch of 'box_18_3_4') {
    moveFilter.value += ch;
    moveFilter.dispatchEvent(new EventCtor('input', { bubbles: true }));
  }
  assert.equal(f.frames.size, 1);
  moveFilter.dispatchEvent(new KeyCtor('keydown', { key: 'Enter', bubbles: true, cancelable: true }));
  assert.equal(f.frames.size, 0);
  assert.equal(f.run('moveSession.query'), 'box_18_3_4');
  assert.equal(f.run('activeMoveTarget(moveSession)?.id'), 'L_Dept18');
  moveFilter.dispatchEvent(new KeyCtor('keydown', { key: 'ArrowDown', bubbles: true, cancelable: true }));
  moveFilter.dispatchEvent(new KeyCtor('keydown', { key: 'ArrowDown', bubbles: true, cancelable: true }));
  assert.equal(f.run('activeMoveTarget(moveSession)?.id'), 'L_Dept18/Team3/Box_18_3_4');
  f.run('closeMovePicker()');

  // 3. #label-picker-filter: coalesces multiple inputs into 1 rAF and flushes on search / Enter / Escape.
  f.run("openLabelPicker([{ id: 'm1', accountId: 'alpha', subject: 'Hello', labelIds: [] }], false);");
  const labelFilter = f.document.getElementById('label-picker-filter');
  f.frames.clear();
  for (const ch of 'zenithquar') {
    labelFilter.value += ch;
    labelFilter.dispatchEvent(new EventCtor('input', { bubbles: true }));
  }
  assert.equal(f.frames.size, 1);
  assert.equal(f.run('labelSession.query'), '');
  labelFilter.dispatchEvent(new KeyCtor('keydown', { key: 'Enter', bubbles: true, cancelable: true }));
  assert.equal(f.frames.size, 0, 'Enter flushes pending #label-picker-filter rAF');
  assert.equal(f.run('labelSession.query'), 'zenithquar');
  assert.deepEqual(
    [...f.document.querySelectorAll('#label-picker-list .label-row input')].map(i => i.value),
    ['L_Dept17/Team2/ZenithQuarterlyAudit'],
  );
  labelFilter.value = '';
  labelFilter.dispatchEvent(new EventCtor('search', { bubbles: true }));
  assert.equal(f.document.querySelectorAll('#label-picker-list .label-row').length, 500);
  f.run('closeLabelPicker()');

  // 4. #provider-filter: coalesces multiple inputs into 1 rAF and flushes on Enter / clear / Escape.
  f.run('loadProviderFolders = async () => {}; showProviderPage();');
  const provFilter = f.document.getElementById('provider-filter');
  const provClear = f.document.getElementById('provider-filter-clear');
  f.frames.clear();
  for (const ch of 'zenithquar') {
    provFilter.value += ch;
    provFilter.dispatchEvent(new EventCtor('input', { bubbles: true }));
  }
  assert.equal(provClear.hidden, false);
  assert.equal(f.frames.size, 1);
  provFilter.dispatchEvent(new KeyCtor('keydown', { key: 'Enter', bubbles: true, cancelable: true }));
  assert.equal(f.frames.size, 0);
  assert.deepEqual(f.json('state.providerColumnPath'), [
    'L_Dept17',
    'L_Dept17/Team2',
    'L_Dept17/Team2/ZenithQuarterlyAudit',
  ]);
  provClear.click();
  assert.equal(provFilter.value, '');
  assert.equal(provClear.hidden, true);
});

test('SF-4 sidebar fast-path syncs rowCache current/unread across filter cycles and initializes undefined unreadCount rows', async t => {
  const f = fixture(t);
  const EventCtor = f.document.defaultView.Event;
  f.run(`
    state.accounts = [{
      id: 'alpha',
      email: 'alpha@fixture.invalid',
      folders: {
        primary: [
          { id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox', unreadCount: 0 },
          { id: 'Archive', name: 'Archive', unreadCount: 0 },
          { id: '__morrow_starred__', name: 'Starred', type: 'virtual', title: 'Starred mail', ariaLabel: 'Starred mail' },
        ],
        more: [],
      },
    }];
    state.localAccount = {
      id: LOCAL_ACCOUNT_ID,
      isLocal: true,
      name: 'Local Folders',
      folders: {
        primary: [{ id: 'saved', name: 'Saved', type: 'local' }],
        more: [],
      },
    };
    state.accountId = 'alpha';
    state.folderId = 'INBOX';
    renderAccounts();
  `);

  // 1. Local Folders & Virtual Mailboxes with unreadCount === undefined must set .count, title, and aria-label on first render.
  const localBtn = f.document.querySelector('#folders button.folder[data-account-id="__morrow_local__"][data-folder-id="saved"]');
  assert.ok(localBtn);
  assert.equal(localBtn.title, 'Saved. Stored on this computer. Right-click to manage.');
  assert.equal(localBtn.getAttribute('aria-label'), 'Saved. Local folder');
  assert.equal(localBtn.querySelector('.count').hidden, true);
  assert.equal(localBtn.querySelector('.count').textContent, '');

  const virtualBtn = f.document.querySelector('#folders button.folder[data-account-id="alpha"][data-folder-id="__morrow_starred__"]');
  assert.ok(virtualBtn);
  assert.equal(virtualBtn.title, 'Starred mail');
  assert.equal(virtualBtn.getAttribute('aria-label'), 'Starred mail');
  assert.equal(virtualBtn.querySelector('.count').hidden, true);
  assert.equal(virtualBtn.querySelector('.count').textContent, '');

  // 2. Fast-path folder switch + unread update, followed by #folder-filter detach & clear, must not leave double aria-current or stale badge.
  f.run(`
    state.folderId = 'Archive';
    state.accounts[0].folders.primary[1].unreadCount = 4;
    paintSidebarFolderTree();
  `);
  const inboxBtn = f.document.querySelector('#folders button.folder[data-account-id="alpha"][data-folder-id="INBOX"]');
  const archiveBtn = f.document.querySelector('#folders button.folder[data-account-id="alpha"][data-folder-id="Archive"]');
  assert.equal(inboxBtn.hasAttribute('aria-current'), false);
  assert.equal(archiveBtn.getAttribute('aria-current'), 'true');
  assert.equal(archiveBtn.querySelector('.count').hidden, false);
  assert.equal(archiveBtn.querySelector('.count').textContent, '4');

  // Detach Archive via #folder-filter, switch back to INBOX (fast-path while Archive is detached), then clear #folder-filter.
  const folderFilter = f.document.getElementById('folder-filter');
  folderFilter.value = 'inbox';
  folderFilter.dispatchEvent(new EventCtor('input', { bubbles: true }));
  assert.equal(f.document.querySelector('#folders button.folder[data-folder-id="Archive"]'), null);

  f.run(`
    state.folderId = 'INBOX';
    state.accounts[0].folders.primary[0].unreadCount = 2;
    paintSidebarFolderTree();
  `);

  folderFilter.value = '';
  folderFilter.dispatchEvent(new EventCtor('input', { bubbles: true }));

  const currentButtons = [...f.document.querySelectorAll('#folders button.folder[aria-current="true"]')];
  assert.deepEqual(currentButtons.map(btn => btn.dataset.folderId), ['INBOX']);
  const restoredArchive = f.document.querySelector('#folders button.folder[data-account-id="alpha"][data-folder-id="Archive"]');
  assert.equal(restoredArchive.hasAttribute('aria-current'), false);
  assert.equal(restoredArchive.querySelector('.count').hidden, false);
  assert.equal(restoredArchive.querySelector('.count').textContent, '4');
  assert.match(restoredArchive.getAttribute('aria-label'), /Archive, 4 unread/);
  const restoredInbox = f.document.querySelector('#folders button.folder[data-account-id="alpha"][data-folder-id="INBOX"]');
  assert.equal(restoredInbox.querySelector('.count').hidden, false);
  assert.equal(restoredInbox.querySelector('.count').textContent, '2');
});

test('loadList guards interrupted mail:listFromCache envelopes without painting 0 matches or clearing selection', async t => {
  const f = fixture(t);
  await f.run('loadList(false,0)');
  f.run("state.selectedIds=['m1','m2']; state.selectionAnchor='m1'; renderList()");

  // 1. Single interrupted envelope on the active listGen retries once and lands the real filtered page.
  f.run(`globalThis.realAnswer = answer; globalThis.interruptedLeft = 1; calls.length = 0;
    answer = (channel, p) => {
      if (channel === 'mail:listFromCache' && interruptedLeft > 0) {
        interruptedLeft -= 1;
        return { emails: [], total: 0, interrupted: true };
      }
      return realAnswer(channel, p);
    };`);
  f.input('needle');
  await f.flush();
  assert.equal(f.run("calls.filter(c => c.channel === 'mail:listFromCache').length"), 2);
  assert.equal(f.run('state.listTotal'), 250);
  assert.equal(f.run('state.emails[0].id'), 'm400');
  assert.deepEqual(f.json('state.selectedIds'), ['m1', 'm2']);
  assert.equal(f.document.querySelector('#message-list .empty'), null);

  // 2. Repeated interrupted envelopes stop after 1 retry and keep existing rows/total/selection intact.
  f.run(`calls.length = 0;
    answer = (channel, p) => channel === 'mail:listFromCache'
      ? { emails: [], total: 0, interrupted: true }
      : realAnswer(channel, p);`);
  const repeated = await f.run('loadList(false,0)');
  assert.equal(repeated, null);
  assert.equal(f.run("calls.filter(c => c.channel === 'mail:listFromCache').length"), 2);
  assert.equal(f.run('state.loadedListFilter'), 'needle');
  assert.equal(f.run('state.listFilterError'), false);
  assert.notEqual(f.document.getElementById('list-coverage').textContent, 'Filtering downloaded mail…');
  assert.equal(f.run('state.listTotal'), 250);
  assert.equal(f.run('state.emails[0].id'), 'm400');
  assert.deepEqual(f.json('state.selectedIds'), ['m1', 'm2']);
  assert.equal(f.document.querySelector('#message-list .empty'), null);

  // 3. Filter change encountering repeated interrupted restores pre-written filter state and updates #list-coverage.
  f.run('calls.length = 0;');
  f.input('other');
  await f.flush();
  assert.equal(f.run("calls.filter(c => c.channel === 'mail:listFromCache').length"), 2);
  assert.equal(f.run('state.loadedListFilter'), 'needle');
  assert.equal(f.run("downloadedListRequest('other', 100, undefined, false, false, true).params.knownTotal"), undefined);
  assert.equal(f.run('state.listFilterError'), true);
  assert.notEqual(f.document.getElementById('list-coverage').textContent, 'Filtering downloaded mail…');
  assert.equal(f.run('state.listTotal'), 250);
  assert.equal(f.run('state.emails[0].id'), 'm400');
  assert.deepEqual(f.json('state.selectedIds'), ['m1', 'm2']);
  assert.equal(f.document.querySelector('#message-list .empty'), null);

  // 4. A superseded listGen returning interrupted exits null immediately without issuing a retry.
  f.document.getElementById('list-filter').value = 'needle';
  f.run(`calls.length = 0; deferCalls = true; globalThis.firstDone = false;
    answer = (channel, p) => {
      if (channel === 'mail:listFromCache' && !firstDone) {
        firstDone = true;
        return { emails: [], total: 0, interrupted: true };
      }
      return realAnswer(channel, p);
    };
    globalThis.staleLoad = loadList(false,0);
    globalThis.freshLoad = loadList(false,0);`);
  assert.equal(f.run('pending.length'), 2);
  f.run('pending.shift()()');
  assert.equal(await f.run('staleLoad'), null);
  assert.equal(f.run("calls.filter(c => c.channel === 'mail:listFromCache').length"), 2);
  f.run('pending.shift()()');
  await f.run('freshLoad');
  assert.equal(f.run('state.listTotal'), 250);
  assert.equal(f.run('state.emails[0].id'), 'm400');
  assert.deepEqual(f.json('state.selectedIds'), ['m1', 'm2']);
});
