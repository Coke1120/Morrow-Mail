// Synthetic renderer/preload/settings and real paged database; no provider traffic.
const assert = require('node:assert/strict');
const { test } = require('node:test');
const fs = require('node:fs'), vm = require('node:vm');
const { JSDOM } = require('jsdom');
const { renderer } = require('./check-ux-workflows');
const columns = require('../shared/mail-columns');
const settle = async () => { for (let i = 0; i < 5; i++) await new Promise(r => setTimeout(r, 0)); };
function uiFixture(t) {
  const dom = new JSDOM(fs.readFileSync(require.resolve('../renderer/index.html'),'utf8'),{url:'https://fixture.invalid'});
  const window = dom.window, document = window.document; t.after(()=>window.close());
  window.morrowMailColumns=columns;
  const frames = new Map();
  let nextFrame = 0;
  window.requestAnimationFrame = callback => { frames.set(++nextFrame, callback); return nextFrame; };
  window.cancelAnimationFrame = id => frames.delete(id);
  const paintFrame = () => {
    const callbacks = [...frames.values()];
    frames.clear();
    for (const callback of callbacks) callback();
  };
  const saved=[]; window.morrow={invoke:async(channel,payload)=>{saved.push({channel,payload});return payload},on(){}};
  for(const d of document.querySelectorAll('dialog')) { d.showModal=()=>{d.open=true};d.close=()=>{d.open=false;d.dispatchEvent(new window.Event('close'))}; }
  const ui=renderer({window,document,localStorage:window.localStorage,Event:window.Event,Node:window.Node});
  ui.run("globalThis.productionRenderList=renderList;renderList=()=>paintMailListColumns($('message-list'));globalThis.sortCalls=[];changeMailListSort=async key=>sortCalls.push(key);paintMailListColumns($('message-list'));wireMailColumns();");
  return {ui,window,document,saved,frames,paintFrame,get:id=>document.getElementById(id)};
}
test('column normalization upgrades missing/new columns and rejects unknown/duplicate entries',()=>{
  assert.deepEqual(columns.normalize(['subject','subject','obsolete','date']),['star','subject','date','recipient','sender']);
  assert.deepEqual(columns.normalize(null),columns.defaults);
  assert.deepEqual(columns.move(columns.defaults,'date','subject',true),['star','recipient','sender','subject','date']);
  assert.deepEqual(columns.move(columns.defaults,'unknown','subject'),columns.defaults);
  assert.deepEqual(columns.normalize(['status','subject','date','status']),['star','subject','date','recipient','sender']);
  assert.deepEqual(columns.normalize(['sender','date','subject','recipient']),['star','sender','date','subject','recipient']);
  assert.deepEqual(columns.normalize(['time','subject','date','recipient','sender']),['star','subject','date','recipient','sender']);
  assert.deepEqual(columns.normalizeHidden(['time','time','subject','status']),[]);
  assert.deepEqual(columns.normalizeHidden(['status','sender']),['sender']);
});
test('keyboard movement reorders headers and cells without sorting; header menu reset restores defaults',async t=>{
  const f=uiFixture(t);
  assert.equal(f.get('mail-columns-open'),null);assert.equal(f.get('mail-columns'),null);
  const subject=f.document.querySelector('[data-sort-key="subject"] button');
  subject.dispatchEvent(new f.window.KeyboardEvent('keydown',{key:'ArrowLeft',altKey:true,bubbles:true,cancelable:true}));await settle();
  assert.deepEqual(Array.from(f.ui.run('mailColumnOrder()')),['star','date','recipient','subject','sender']);
  assert.equal(f.ui.run('sortCalls.length'),0);
  const row=f.ui.run("messageRow({id:'one',subject:'Hello',from:'a@fixture.invalid',to:['b@fixture.invalid']})");
  assert.deepEqual([...row.querySelector('.row-main').children].slice(0,5).map(n=>n.dataset.mailColumn),['star','date','recipient','subject','sender']);
  subject.dispatchEvent(new f.window.MouseEvent('contextmenu',{clientX:100,clientY:120,bubbles:true,cancelable:true}));
  f.get('mail-column-menu').querySelector('[data-column-action="reset"]').click();await settle();
  assert.deepEqual(Array.from(f.ui.run('mailColumnOrder()')),columns.defaults);
  assert.equal(f.get('mail-column-menu').hidden,true);
  assert.equal(f.saved.filter(r=>r.channel==='morrow:configSetMailColumnOrder').length,2);
});
test('drag cancellation, foreign drops and Escape do not save or sort; successful drop saves once',async t=>{
  const f=uiFixture(t),source=f.document.querySelector('[data-sort-key="date"] button'),target=f.document.querySelector('[data-sort-key="subject"]');
  const data=new Map(),transfer={setData:(k,v)=>data.set(k,v),getData:k=>data.get(k)||''};
  const event=(type,extra={})=>{const e=new f.window.Event(type,{bubbles:true,cancelable:true});Object.assign(e,{dataTransfer:transfer,clientX:50,...extra});return e};
  source.dispatchEvent(event('dragstart'));source.dispatchEvent(event('dragend'));source.click();await settle();
  assert.equal(f.saved.length,0);assert.equal(f.ui.run('sortCalls.length'),0);
  target.dispatchEvent(event('drop'));assert.equal(f.saved.length,0);
  source.dispatchEvent(event('dragstart'));f.document.dispatchEvent(new f.window.KeyboardEvent('keydown',{key:'Escape',bubbles:true}));target.dispatchEvent(event('drop'));assert.equal(f.saved.length,0);
  source.dispatchEvent(event('dragstart'));target.dispatchEvent(event('drop'));source.click();await settle();
  assert.deepEqual(Array.from(f.ui.run('mailColumnOrder()')),['star','recipient','sender','subject','date']);
  assert.equal(f.saved.filter(r=>r.channel==='morrow:configSetMailColumnOrder').length,1);assert.equal(f.ui.run('sortCalls.length'),0);
});
test('sidebar flag rows replace Inbox chip; counts, selection and invalidation use aggregate scope',async t=>{
  const f=uiFixture(t);
  f.ui.run(`state.accounts=[{id:'a',folders:{primary:[{id:'__morrow_unread__',type:'virtual',view:{unread:true},totalCount:3},{id:'__morrow_starred__',type:'virtual',view:{flagged:true},totalCount:2}],more:[]}},{id:'b',folders:{primary:[{id:'__morrow_unread__',type:'virtual',view:{unread:true},totalCount:4},{id:'__morrow_starred__',type:'virtual',view:{flagged:true},totalCount:5}],more:[]}}];
    globalThis.nav=document.createElement('div');nav.append(allAccountInboxRow(),allAccountFlagRow('starred'),allAccountFlagRow('unread'),allAccountFlagRow('sent'));document.body.append(nav);
    globalThis.selected=null;selectAllInbox=async (unread,starred)=>{selected={unread,starred}};globalThis.reloads=0;scheduleReload=()=>{reloads++};`);
  assert.equal(f.document.querySelector('.all-account-inbox .count').hidden,true);
  assert.equal(f.document.querySelector('.all-account-inbox .count').textContent,'');
  assert.equal(f.document.querySelector('.all-unread .count').textContent,'7');assert.equal(f.document.querySelector('.all-starred .count').textContent,'7');
  assert.equal(f.document.querySelector('.all-sent .count').hidden,true);
  assert.equal(f.document.querySelector('.all-sent .count').classList.contains('count-muted'),true);
  f.ui.run("state.accounts[0].folders.primary.push({id:'INBOX',wellKnownName:'inbox',unreadCount:5});state.accounts[1].folders.primary.push({id:'INBOX',wellKnownName:'inbox',unreadCount:4});applyAllAccountMailChrome(nav)");
  assert.equal(f.document.querySelector('.all-account-inbox .count').hidden,false);
  assert.equal(f.document.querySelector('.all-account-inbox .count').textContent,'9');
  assert.equal(f.document.querySelector('.all-unread .count').textContent,'9');
  f.ui.run("state.accounts[0].folders.more.push({id:'Projects',name:'Projects',unreadCount:5});applyAllAccountMailChrome(nav)");
  assert.equal(f.document.querySelector('.all-unread .count').textContent,'9');
  f.document.querySelector('.all-starred').click();assert.equal(f.ui.run('selected.starred'),true);
  f.ui.run("state.allInbox=true;state.allInboxStarredOnly=true;state.view='mail';onEmailsUpdated({accountId:'b',folderId:'Archive'})");assert.equal(f.ui.run('reloads'),1);
  f.ui.run("state.accounts[1].folders.primary[1].totalCount=0;applyAllAccountMailChrome(nav)");assert.equal(f.document.querySelector('.all-starred .count').textContent,'2');
  f.ui.run("state.accounts[0].folders.primary[1].totalCount=0;applyAllAccountMailChrome(nav)");
  assert.equal(f.document.querySelector('.all-starred .count').hidden,true);assert.equal(f.document.querySelector('.all-starred .count').textContent,'');
  f.ui.run("state.emails=[{id:'a1',accountId:'a',isStarred:true},{id:'b1',accountId:'b',isStarred:false}]");assert.deepEqual(Array.from(f.ui.run('shownEmails().map(row=>row.id)')),['a1']);
  f.ui.run("state.emails[0].isStarred=false");assert.equal(f.ui.run('shownEmails().length'),0);
});
test('sidebar provider identity maps microsoft/ms365 to Outlook and Sender cell strips email when display name exists', t => {
  const f = uiFixture(t);
  assert.match(f.ui.run("sidebarAccountIdentity({id:'m1',email:'alex@outlook.com',platform:'microsoft'}).textContent"), /Outlook/);
  assert.match(f.ui.run("sidebarAccountIdentity({id:'m2',email:'alex@corp.com',profile:'ms365'}).textContent"), /Outlook/);
  const row = f.ui.run("messageRow({id:'sender-1',subject:'Deck',from:'Sarah Lin <sarah.lin@northstar.vc>',to:['alex@corp.com']})");
  const senderCell = row.querySelector('[data-mail-column="sender"]');
  assert.equal(senderCell.textContent, 'Sarah Lin');
  assert.equal(senderCell.title, 'Sarah Lin <sarah.lin@northstar.vc>');
  const bareRow = f.ui.run("messageRow({id:'sender-2',subject:'Plain',from:'ops@northstar.vc',to:['alex@corp.com']})");
  assert.equal(bareRow.querySelector('[data-mail-column="sender"]').textContent, 'ops@northstar.vc');
  for (const icon of f.ui.run("[allAccountInboxRow(), allAccountFlagRow('unread'), allAccountFlagRow('sent')].map(el => el.querySelector('.folder-icon svg'))")) {
    assert.ok(icon && icon.getAttribute('class').includes('ico'), 'sidebar folder icon must be an .ico SVG');
  }
});
test('Sent and Drafts invalidations resolve paths in the changed account', t => {
  const f = uiFixture(t);
  f.ui.run(`
    state.view = 'mail'; state.allInbox = true;
    state.accounts = [
      {id:'a',folders:{primary:[{id:'Shared',wellKnownName:'sentitems'},{id:'Drafts',wellKnownName:'drafts'}]}},
      {id:'b',folders:{primary:[{id:'Shared',wellKnownName:'drafts'},{id:'Sent Items',wellKnownName:'sentitems'}]}},
    ];
    globalThis.refreshes = 0;
    scheduleReload = () => { refreshes++; };
    state.allInboxFolder = 'sent';
    onEmailsUpdated({accountId:'b',folderId:'Shared'});
    onEmailsUpdated({accountId:'a',folderId:'Shared'});
    state.allInboxFolder = 'drafts';
    onEmailsUpdated({accountId:'a',folderId:'Shared'});
    onEmailsUpdated({accountId:'b',folderId:'Shared'});
  `);
  assert.equal(f.ui.run('refreshes'), 2);
});

test('repainting an unchanged header preserves keyboard focus and pending load cannot overwrite an edit',async t=>{
  const f=uiFixture(t),button=f.document.querySelector('[data-sort-key="subject"] button');button.focus();f.ui.run("paintMailListColumns($('message-list'))");assert.equal(f.document.activeElement,button);
  let finish;f.window.morrow.invoke=async channel=>channel==='morrow:configGetMailColumnOrder'?new Promise(resolve=>{finish=resolve}):null;
  const read=f.ui.run('loadMailColumnOrder()');await f.ui.run("changeMailColumnOrder(['subject','sender','date','recipient'])");finish(['date','recipient','sender','subject']);await read;
  assert.deepEqual(Array.from(f.ui.run('mailColumnOrder()')),['star','subject','sender','date','recipient']);
});
test('header menu shares visibility, show-all, and reset without changing sorting; keyboard closes and restores focus',async t=>{
  const f=uiFixture(t),subject=f.document.querySelector('[data-sort-key="subject"] button');
  const before=JSON.stringify(f.ui.run('state.listSort'));
  subject.dispatchEvent(new f.window.MouseEvent('contextmenu',{clientX:100,clientY:120,bubbles:true,cancelable:true}));
  const menu=f.get('mail-column-menu');assert.equal(menu.hidden,false);
  assert.equal(menu.getAttribute('role'),'menu');assert.equal(menu.querySelector('[data-column="date"]').getAttribute('aria-checked'),'true');
  assert.equal(menu.querySelector('[data-column="subject"]').disabled,true);
  menu.querySelector('[data-column="date"]').click();await settle();
  assert.equal(f.document.querySelector('[data-sort-key="date"]').hidden,true);
  assert.equal(menu.querySelector('[data-column="date"]').getAttribute('aria-checked'),'false');
  menu.querySelector('[data-column="star"]').click();await settle();
  assert.equal(f.document.querySelector('[data-sort-key="star"]').hidden,true);
  assert.equal(menu.querySelector('[data-column="star"]').getAttribute('aria-checked'),'false');
  assert.equal(f.saved.at(-1).channel,'morrow:configSetMailHiddenColumns');
  assert.deepEqual(Array.from(f.saved.at(-1).payload),['star','date']);
  assert.equal(JSON.stringify(f.ui.run('state.listSort')),before);assert.deepEqual(Array.from(f.ui.run('mailColumnOrder()')),columns.defaults);
  const rendered=f.ui.run("messageRow({id:'hidden',subject:'Subject'})");assert.equal(rendered.querySelector('[data-mail-column="date"]'),null);
  menu.dispatchEvent(new f.window.KeyboardEvent('keydown',{key:'Escape',bubbles:true,cancelable:true}));
  assert.equal(menu.hidden,true);assert.equal(f.document.activeElement,subject);
  subject.dispatchEvent(new f.window.KeyboardEvent('keydown',{key:'F10',shiftKey:true,bubbles:true,cancelable:true}));assert.equal(menu.hidden,false);
  f.document.dispatchEvent(new f.window.Event('pointerdown',{bubbles:true}));assert.equal(menu.hidden,true);
  await f.ui.run("changeMailColumnOrder(['subject','date','recipient','sender'])");
  subject.dispatchEvent(new f.window.MouseEvent('contextmenu',{clientX:100,clientY:120,bubbles:true,cancelable:true}));
  menu.querySelector('[data-column-action="reset"]').click();await settle();
  assert.equal(f.document.querySelector('[data-sort-key="date"]').hidden,true,'reset order keeps hidden choices');
  assert.deepEqual(Array.from(f.ui.run('mailColumnOrder()')),columns.defaults);
  subject.dispatchEvent(new f.window.MouseEvent('contextmenu',{clientX:100,clientY:120,bubbles:true,cancelable:true}));
  menu.querySelector('[data-column-action="show-all"]').click();await settle();
  assert.deepEqual(Array.from(f.ui.run('visibleMailColumns()')),columns.defaults);
  assert.equal(f.ui.run('sortCalls.length'),0);
});
test('subject prefix icons only describe explicit positive flags, with no status column or visibility control',async t=>{
  const f=uiFixture(t);
  for(const [replied,forwarded,count] of [[true,false,1],[false,true,1],[true,true,2],[false,false,0],[null,null,0]]){
    f.ui.context.email={id:'status',subject:'Re: Fwd: subject',inReplyTo:'parent',replied,forwarded};
    const cell=f.ui.run('mailReplyForwardCell(email)');assert.equal(cell.querySelectorAll('svg').length,count);
    assert.equal(cell.hidden,count===0);
    if(count)assert.match(cell.textContent,/saved evidence/);
    const row=f.ui.run('messageRow(email)');
    if(count)assert.equal(row.querySelector('[data-mail-column="subject"]').firstElementChild.className,'mail-reply-forward');
    else assert.equal(row.querySelector('[data-mail-column="subject"] .mail-reply-forward'),null);
    assert.equal(row.querySelector('[data-mail-column="status"]'),null);
    for(const icon of cell.querySelectorAll('svg'))assert.equal(icon.getAttribute('aria-hidden'),'true');
  }
  assert.equal(f.document.querySelector('[data-sort-key="status"]'),null);
  f.document.querySelector('[data-sort-key="subject"] button').dispatchEvent(new f.window.MouseEvent('contextmenu',{clientX:100,clientY:120,bubbles:true,cancelable:true}));
  assert.equal(f.get('mail-column-menu').querySelector('[data-column="status"]'),null);
  assert.equal(f.ui.run('sortCalls.length'),0);
});
test('a failed visibility save is visible and queued later writes can recover; a late settings read cannot undo visibility edits',async t=>{
  const f=uiFixture(t);let finish;
  f.window.morrow.invoke=async channel=>channel==='morrow:configGetMailHiddenColumns'?new Promise(resolve=>{finish=resolve}):null;
  const read=f.ui.run('loadMailColumnOrder()');await f.ui.run("changeMailColumnVisibility('sender',false)");finish([]);await read;
  assert.equal(f.ui.run("visibleMailColumns().includes('sender')"),false);
  f.window.morrow.invoke=async()=>{throw new Error('synthetic settings failure')};
  await assert.rejects(f.ui.run("changeMailColumnVisibility('date',false)"));await settle();assert.match(f.get('status').textContent,/Could not save/);
  f.window.morrow.invoke=async()=>null;await f.ui.run("changeMailColumnVisibility('date',true)");assert.equal(f.ui.run("visibleMailColumns().includes('date')"),true);
});
test('switching aggregate filters fences a late sent page and keeps unread selection',async t=>{
  const f=uiFixture(t);
  f.ui.run(`state.accounts=[{id:'a',email:'a@fixture.invalid',folders:{primary:[{id:'INBOX',wellKnownName:'inbox'}],more:[]}}];state.accountId='a';state.folderId='INBOX';state.view='mail';
    renderAccounts=()=>{};syncRemove=()=>{};renderReader=()=>{};noteMailListLoaded=()=>{};globalThis.requests=[];
    call=(channel,params)=>new Promise(resolve=>requests.push({channel,params,resolve}));`);
  const star=f.ui.run('selectAggregateMail("sent")');const unread=f.ui.run('selectAllInbox(true,false)');
  assert.equal(f.ui.run('requests[0].params.aggregateView'),'sent');assert.equal(f.ui.run('requests[1].params.aggregateView'),'unread');
  f.ui.run("requests[1].resolve({emails:[{id:'unread',accountId:'a',unread:true}],total:1})");await unread;
  f.ui.run("requests[0].resolve({emails:[{id:'starred',accountId:'a',isStarred:true}],total:1})");await star;
  assert.equal(f.ui.run('state.emails[0].id'),'unread');assert.equal(f.ui.run('state.allInboxUnreadOnly'),true);
});
test('failed star/read writes restore aggregate membership without clearing another selection',async t=>{
  const f=uiFixture(t);f.ui.run(`state.allInbox=true;state.allInboxStarredOnly=true;state.selectedIds=['other'];
    state.emails=[{id:'one',accountId:'a',isStarred:true,unread:true}];call=async()=>{throw new Error('synthetic refusal')};`);
  await assert.rejects(f.ui.run('toggleStar(state.emails[0])'),/synthetic refusal/);
  assert.equal(f.ui.run('shownEmails().length'),1);assert.deepEqual(Array.from(f.ui.run('state.selectedIds')),['other']);
  f.ui.run('state.allInboxStarredOnly=false;state.allInboxUnreadOnly=true');
  await assert.rejects(f.ui.run('setRead(state.emails[0],true)'),/synthetic refusal/);
  assert.equal(f.ui.run('shownEmails().length'),1);
});


test('keyboard moves choose visible neighbors while retaining hidden-column order', async t => {
  const f=uiFixture(t);
  f.ui.run("state.mailColumnOrder=['date','recipient','sender','subject'];state.mailHiddenColumns=['recipient'];renderList()");
  f.document.querySelector('[data-sort-key="sender"] button').dispatchEvent(new f.window.KeyboardEvent('keydown',{key:'ArrowRight',altKey:true,bubbles:true,cancelable:true}));
  await settle();
  assert.deepEqual(Array.from(f.ui.run('mailColumnOrder()')),['star','date','recipient','subject','sender']);
  assert.deepEqual(Array.from(f.ui.run('state.mailHiddenColumns')),['recipient']);
  f.document.querySelector('[data-sort-key="sender"] button').dispatchEvent(new f.window.KeyboardEvent('keydown',{key:'ArrowLeft',altKey:true,bubbles:true,cancelable:true}));
  await settle();
  assert.deepEqual(Array.from(f.ui.run('mailColumnOrder()')),columns.defaults);
  await f.ui.run("changeMailColumnVisibility('recipient',true)");
  assert.deepEqual(Array.from(f.ui.run('visibleMailColumns()')),columns.defaults);
  assert.equal(f.ui.run('sortCalls.length'),0);
});

function pointer(f, target, type, values = {}) {
  const event = new f.window.MouseEvent(type, { bubbles: true, cancelable: true, button: 0, clientX: 100, ...values });
  Object.defineProperties(event, {
    pointerId: { value: values.pointerId ?? 1 },
    isPrimary: { value: values.isPrimary ?? true },
  });
  target.dispatchEvent(event); return event;
}
function widthHandle(f, key, measured = 180) {
  const cell = f.document.querySelector('[data-sort-key="' + key + '"]');
  cell.getBoundingClientRect = () => ({ width: measured, left: 0, right: measured, top: 0, bottom: 30, height: 30 });
  return cell.querySelector('[data-resize-column="' + key + '"]');
}
function widthSaves(f) { return f.saved.filter(row => row.channel === 'morrow:configSetMailColumnWidths'); }

test('column width normalization accepts only finite own per-ID pixels, clamps bounds and retains responsive defaults', () => {
  assert.deepEqual(columns.normalizeWidths(null), {});
  assert.deepEqual(columns.normalizeWidths([200, 300]), {});
  assert.deepEqual(columns.normalizeWidths('200'), {});
  assert.deepEqual(columns.normalizeWidths({ unknown: 200, sender: '240', recipient: NaN, date: Infinity, time: true, subject: {} }), {});
  assert.deepEqual(columns.normalizeWidths({ date: -1, time: 9999, star: 9999, recipient: 75, sender: 250.6, subject: 9999 }),
    { star: 120, date: 80, recipient: 100, sender: 251, subject: 1200 });
  const inherited = Object.create({ sender: 300 }); inherited.subject = 420;
  assert.deepEqual(columns.normalizeWidths(inherited), { subject: 420 });
  assert.deepEqual(columns.normalizeWidths({ date: 360, star: 2, recipient: 640, sender: 100, subject: 140 }),
    { star: 32, date: 360, recipient: 640, sender: 100, subject: 140 });
});

test('per-ID widths follow hide, reorder, reload and reset without changing order or other preferences', async t => {
  const f = uiFixture(t);
  await f.ui.run("changeMailColumnWidth('sender', 280)");
  await f.ui.run("changeMailColumnWidth('subject', 520)");
  const beforeSort = JSON.stringify(f.ui.run('state.listSort'));
  await f.ui.run("changeMailColumnVisibility('sender', false)");
  await f.ui.run("changeMailColumnOrder(['subject','recipient','date','sender','time'])");
  assert.equal(f.ui.run('state.mailColumnWidths.sender'), 280);
  assert.equal(f.get('message-list').style.getPropertyValue('--mail-columns').includes('280px'), false);
  await f.ui.run("changeMailColumnVisibility('sender', true)");
  const order = Array.from(f.ui.run('visibleMailColumns()'));
  const grid = f.get('message-list').style.getPropertyValue('--mail-columns');
  assert.ok(grid.startsWith('40px 520px')); assert.match(grid, /280px/);
  assert.deepEqual(order, ['star','subject','recipient','date','sender']);
  const row = f.ui.run("messageRow({id:'widths',subject:'Synthetic'})");
  assert.deepEqual([...row.querySelectorAll('[data-mail-column]')].map(node => node.dataset.mailColumn), order);
  f.window.morrow.invoke = async channel => channel === 'morrow:configGetMailColumnWidths' ? { sender: 280, subject: 520 } : null;
  f.ui.run('state.mailColumnWidths={}'); await f.ui.run('loadMailColumnWidths()'); f.ui.run("applyMailColumnWidths($('message-list'))");
  assert.equal(f.ui.run('state.mailColumnWidths.sender'), 280); assert.match(f.get('message-list').style.getPropertyValue('--mail-columns'), /520px/);
  await f.ui.run("changeMailColumnWidth('sender', null)");
  assert.equal(f.ui.run("Object.hasOwn(state.mailColumnWidths,'sender')"), false);
  assert.equal(f.ui.run('state.mailColumnWidths.subject'), 520);
  assert.equal(JSON.stringify(f.ui.run('state.listSort')), beforeSort);
  assert.equal(f.ui.run('sortCalls.length'), 0);
});

test('pointer resizing previews live, saves only release, and never sorts or reorders', async t => {
  const f = uiFixture(t), handle = widthHandle(f, 'sender', 180);
  assert.ok(handle); assert.equal(handle.getAttribute('role'), 'separator');
  assert.equal(handle.getAttribute('aria-orientation'), 'vertical');
  assert.equal(handle.tabIndex, 0);
  const order = Array.from(f.ui.run('mailColumnOrder()'));
  pointer(f, handle, 'pointerdown', { clientX: 100 });
  pointer(f, f.document, 'pointermove', { clientX: 120 });
  pointer(f, f.document, 'pointermove', { clientX: 140 });
  assert.equal(f.ui.run('state.mailColumnWidths.sender'), 220);
  assert.equal(f.frames.size, 1);
  assert.doesNotMatch(f.get('message-list').style.getPropertyValue('--mail-columns'), /220px/);
  f.paintFrame();
  assert.match(f.get('message-list').style.getPropertyValue('--mail-columns'), /220px/);
  assert.equal(handle.getAttribute('aria-valuenow'), '220');
  f.paintFrame(); // Automatic column measurements run after the preview frame.
  await settle(); assert.equal(widthSaves(f).length, 0);
  pointer(f, f.document, 'pointermove', { pointerId: 2, clientX: 500 });
  assert.equal(f.ui.run('state.mailColumnWidths.sender'), 220);
  pointer(f, f.document, 'pointermove', { clientX: 145 });
  pointer(f, f.document, 'pointerup', { clientX: 145 }); await settle();
  assert.equal(widthSaves(f).length, 1);
  assert.equal(widthSaves(f)[0].payload.sender, 225);
  assert.match(f.get('message-list').style.getPropertyValue('--mail-columns'), /225px/);
  assert.equal(handle.getAttribute('aria-valuenow'), '225');
  handle.click(); await settle();
  assert.equal(f.ui.run('sortCalls.length'), 0);
  assert.deepEqual(Array.from(f.ui.run('mailColumnOrder()')), order);
});

test('pointer cancellation, capture loss, Escape, blur and resize restore exact auto or saved width without persisting', async t => {
  for (const reason of ['pointercancel','lostpointercapture','Escape','blur','resize']) {
    for (const saved of [false, true]) {
      const f = uiFixture(t);
      if (saved) f.ui.run("state.mailColumnWidths={date:150};applyMailColumnWidths($('message-list'))");
      const handle = widthHandle(f, 'date', saved ? 150 : 110);
      pointer(f, handle, 'pointerdown', { clientX: 100 });
      pointer(f, f.document, 'pointermove', { clientX: 130 });
      if (reason === 'Escape') f.document.dispatchEvent(new f.window.KeyboardEvent('keydown', {key:'Escape',bubbles:true,cancelable:true}));
      else if (['blur','resize'].includes(reason)) f.window.dispatchEvent(new f.window.Event(reason));
      else pointer(f, reason === 'lostpointercapture' ? handle : f.document, reason, {clientX:130});
      assert.equal(f.frames.size, 0, reason + ' canceled frame');
      await settle();
      assert.equal(f.ui.run("Object.hasOwn(state.mailColumnWidths,'date')"), saved, reason);
      if (saved) assert.equal(f.ui.run('state.mailColumnWidths.date'), 150, reason);
      assert.equal(widthSaves(f).length, 0, reason);
      pointer(f, f.document, 'pointerup', {clientX:130}); await settle();
      assert.equal(widthSaves(f).length, 0, reason + ' late release');
    }
  }
});

test('secondary/nonprimary pointers do nothing and hide/reorder retires an in-progress resize', async t => {
  for (const values of [{button:2}, {isPrimary:false}]) {
    const f = uiFixture(t), handle = widthHandle(f,'sender');
    pointer(f,handle,'pointerdown',values);pointer(f,f.document,'pointermove',{clientX:200});pointer(f,f.document,'pointerup',{clientX:200});await settle();
    assert.equal(widthSaves(f).length,0);assert.equal(f.ui.run("Object.hasOwn(state.mailColumnWidths,'sender')"),false);
  }
  for (const action of ["changeMailColumnVisibility('sender',false)", "changeMailColumnOrder(['subject','sender','recipient','date','time'])"]) {
    const f = uiFixture(t), handle = widthHandle(f,'sender');
    pointer(f,handle,'pointerdown');pointer(f,f.document,'pointermove',{clientX:160});
    await f.ui.run(action);pointer(f,f.document,'pointerup',{clientX:160});await settle();
    assert.equal(widthSaves(f).length,0);
    assert.equal(f.ui.run("Object.hasOwn(state.mailColumnWidths,'sender')"),false);
  }
});

test('separator keyboard clamps, preserves focus, saves per-ID widths and resets to responsive without sorting', async t => {
  const f = uiFixture(t), handle = widthHandle(f,'date',110);
  const key = async (name, options={}) => { handle.dispatchEvent(new f.window.KeyboardEvent('keydown',{key:name,bubbles:true,cancelable:true,...options})); await settle(); };
  handle.focus(); await key('ArrowRight'); assert.equal(f.ui.run('state.mailColumnWidths.date'),120);assert.equal(f.document.activeElement,handle);
  await key('ArrowLeft',{shiftKey:true});assert.equal(f.ui.run('state.mailColumnWidths.date'),80);
  await key('End');assert.equal(f.ui.run('state.mailColumnWidths.date'),360);
  await key('ArrowRight');assert.equal(f.ui.run('state.mailColumnWidths.date'),360);
  await key('Home');assert.equal(f.ui.run('state.mailColumnWidths.date'),80);
  await key('Delete');assert.equal(f.ui.run("Object.hasOwn(state.mailColumnWidths,'date')"),false);
  await key('ArrowRight');assert.equal(f.ui.run('state.mailColumnWidths.date'),120);
  await key('Backspace');assert.equal(f.ui.run("Object.hasOwn(state.mailColumnWidths,'date')"),false);
  await key('End');handle.dispatchEvent(new f.window.MouseEvent('dblclick',{bubbles:true,cancelable:true}));await settle();
  assert.equal(f.ui.run("Object.hasOwn(state.mailColumnWidths,'date')"),false);
  assert.equal(f.ui.run('sortCalls.length'),0);
  assert.deepEqual(Array.from(f.ui.run('mailColumnOrder()')),columns.defaults);
});

test('a late width load cannot overwrite local edits and failed saves remain visible until a successful retry', async t => {
  const f=uiFixture(t);let resolveLoad;
  f.window.morrow.invoke=async channel=>channel==='morrow:configGetMailColumnWidths'?new Promise(resolve=>{resolveLoad=resolve}):null;
  const loading=f.ui.run('loadMailColumnWidths()');
  await f.ui.run("changeMailColumnWidth('sender',250)");resolveLoad({sender:400});await loading;
  assert.equal(f.ui.run('state.mailColumnWidths.sender'),250);
  f.window.morrow.invoke=async()=>{throw new Error('Synthetic width save failure')};
  await assert.rejects(f.ui.run("changeMailColumnWidth('sender',260)"));await settle();
  assert.equal(f.ui.run('state.mailColumnWidths.sender'),260);assert.match(f.get('status').textContent,/Could not save/i);
  f.window.morrow.invoke=async()=>null;await f.ui.run("changeMailColumnWidth('sender',270)");
  assert.equal(f.ui.run('state.mailColumnWidths.sender'),270);assert.doesNotMatch(f.get('status').textContent,/Could not save/i);
});

test('queued width saves retain their own snapshots and stale failures do not replace newer feedback', async t => {
  const f=uiFixture(t),calls=[];let rejectFirst;
  f.window.morrow.invoke=(channel,payload)=>{
    if(channel==='morrow:configSetMailColumnWidths'){
      calls.push(JSON.parse(JSON.stringify(payload)));
      if(calls.length===1)return new Promise((_resolve,reject)=>{rejectFirst=reject});
    }
    return Promise.resolve(payload);
  };
  const first=f.ui.run("changeMailColumnWidth('sender',210)");const handled=first.catch(()=>{});
  await settle();const second=f.ui.run("changeMailColumnWidth('sender',290)");
  assert.deepEqual(calls,[{sender:210}]);
  rejectFirst(new Error('old synthetic save failure'));await handled;await second;await settle();
  assert.deepEqual(calls,[{sender:210},{sender:290}]);
  assert.equal(f.ui.run('state.mailColumnWidths.sender'),290);
  assert.doesNotMatch(f.get('status').textContent,/Could not save/i);
});

test('a canceled drag does not hide a delayed keyboard resize save failure', async t => {
  const f = uiFixture(t), handle = widthHandle(f, 'subject', 310);
  f.ui.run('state.mailColumnWidths = { subject: 300 }');
  let rejectWrite;
  f.window.morrow.invoke = (channel, payload) => {
    f.saved.push({ channel, payload });
    return new Promise((_resolve, reject) => { rejectWrite = reject; });
  };
  handle.dispatchEvent(new f.window.KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true, cancelable: true }));
  await settle();
  assert.equal(widthSaves(f)[0].payload.subject, 310);
  pointer(f, handle, 'pointerdown');
  pointer(f, f.document, 'pointermove', { clientX: 120 });
  pointer(f, f.document, 'pointercancel');
  rejectWrite(new Error('Synthetic width save failure'));
  await assert.rejects(f.ui.run('mailColumnWidthSave'));
  assert.equal(widthSaves(f).length, 1);
  assert.equal(f.ui.run('state.mailColumnWidths.subject'), 310);
  assert.match(f.get('status').textContent, /Could not save column widths/);
});


test('actual list repaint cancels uncommitted pointer preview and keeps selection', async t => {
  const f = uiFixture(t), handle = widthHandle(f, 'sender');
  f.ui.run("state.selectedIds=['keep'];state.emails=[{id:'keep',accountId:'a',subject:'Synthetic'}]");
  pointer(f, handle, 'pointerdown'); pointer(f, f.document, 'pointermove', {clientX:160});
  assert.equal(f.ui.run('state.mailColumnWidths.sender'),240);
  f.ui.run('productionRenderList()'); pointer(f, f.document, 'pointerup', {clientX:160});await settle();
  assert.equal(f.ui.run("Object.hasOwn(state.mailColumnWidths,'sender')"),false);
  assert.equal(widthSaves(f).length,0);assert.deepEqual(Array.from(f.ui.run('state.selectedIds')),['keep']);
});

test('width load failures retain the current layout and an older read cannot replace an active drag', async t => {
  const f = uiFixture(t);f.ui.run("state.mailColumnWidths={sender:230};applyMailColumnWidths()");
  f.window.morrow.invoke=async()=>{throw new Error('Synthetic read failure')};await f.ui.run('loadMailColumnWidths()');
  assert.equal(f.ui.run('state.mailColumnWidths.sender'),230);
  let finish;f.window.morrow.invoke=async channel=>channel==='morrow:configGetMailColumnWidths'?new Promise(resolve=>{finish=resolve}):null;
  const loading=f.ui.run('loadMailColumnWidths()'),handle=widthHandle(f,'sender',230);
  pointer(f,handle,'pointerdown');pointer(f,f.document,'pointermove',{clientX:120});
  finish({sender:400});await loading;assert.equal(f.ui.run('state.mailColumnWidths.sender'),250);
  pointer(f,f.document,'pointercancel');await settle();assert.equal(f.ui.run('state.mailColumnWidths.sender'),230);
  assert.equal(widthSaves(f).length,0);
});


test('main-shell startup overlaps independent reads and presents the first list with saved preferences', async t => {
  const f = uiFixture(t);
  const pending = new Map();
  const events = [];
  const version = 'app:getVersion';
  const updater = 'host:updateGetState';
  const theme = 'config:getTheme';
  const accent = 'morrow:configGetAccent';
  const body = 'mail:getBodySyncStatus';
  const sync = 'mail:getSyncStatus';
  const delay = channel => {
    events.push(channel);
    return new Promise(resolve => pending.set(channel, resolve));
  };
  f.window.morrow.invoke = (channel) => [version, updater, theme, accent].includes(channel) ? delay(channel) : Promise.resolve(null);
  f.ui.context.delayBoot = delay;
  f.ui.context.bootEvents = events;
  f.ui.run(`
    wire = () => {};
    watchMailListDates = () => {};
    setNavCollapsed = () => {};
    watchNetwork = () => {};
    call = delayBoot;
    loadPresets = loadOauthStatus = async () => {};
    loadShellPrefs = async () => { bootEvents.push('preferences'); state.prefs.compactList = true; };
    loadMailView = async () => { bootEvents.push('reading-layout'); };
    loadMailColumnOrder = async () => { bootEvents.push('columns'); };
    loadAccounts = async () => { bootEvents.push(state.prefs.compactList ? 'configured-list' : 'default-list'); };
    onMailNotificationClick = applyFeaturesHash = startSetupGuide = async () => {};
    loadScheduled = async () => {};
  `);
  const booted = f.ui.run('boot()');
  assert.deepEqual(events, [version, theme, accent, body, sync, 'preferences', 'reading-layout', 'columns']);
  pending.get(version)('1.0.0');
  await settle();
  assert.equal(events.at(-1), updater);
  assert.equal(f.ui.run('appVersion'), '1.0.0');
  assert.equal(events.includes('configured-list'), false);
  f.ui.run("rememberSyncStatus({state:'syncing', accountId:'current'})");
  for (const channel of [theme, accent, body, updater]) pending.get(channel)(null);
  pending.get(sync)({ state: 'done', accountId: 'older' });
  await booted;
  assert.equal(events.at(-1), 'configured-list');
  assert.equal(f.ui.run('state.sync.accountId'), 'current');
});

test('boot isolates non-critical loader failures with Promise.allSettled so the mailbox list still opens', async t => {
  const f = uiFixture(t);
  const events = [];
  f.window.morrow.invoke = async (channel) => {
    if (channel === 'morrow:configGetCompactMessageList') return true;
    if (channel === 'morrow:configGetAccent') throw new Error('Synthetic accent failure');
    return null;
  };
  f.ui.context.bootEvents = events;
  f.ui.run(`
    wire = () => {};
    watchMailListDates = () => {};
    setNavCollapsed = () => {};
    watchNetwork = () => {};
    call = async () => null;
    loadPresets = async () => { throw new Error('Synthetic preset failure'); };
    loadOauthStatus = async () => {};
    loadMailView = async () => { bootEvents.push('reading-layout'); };
    loadMailColumnOrder = async () => { bootEvents.push('columns'); };
    loadAccounts = async () => { bootEvents.push(state.prefs.compactList ? 'configured-list' : 'default-list'); };
    onMailNotificationClick = applyFeaturesHash = startSetupGuide = async () => {};
    loadScheduled = async () => {};
  `);
  await f.ui.run('boot()');
  assert.equal(f.ui.run('state.prefs.compactList'), true);
  assert.equal(events.at(-1), 'configured-list');
});

test('delegated row actions lazily mount only on hover/focus/current, protect busy/focused rows, and route actions cleanly', async t => {
  const f = uiFixture(t);
  f.ui.run(`
    renderList = productionRenderList;
    state.accounts = [{ id: 'a', email: 'a@fixture.invalid', folders: { primary: [{ id: 'INBOX', name: 'Inbox' }], more: [] } }];
    state.accountId = 'a'; state.folderId = 'INBOX'; state.view = 'mail';
    state.emails = ['m1', 'm2', 'm3'].map((id, i) => ({
      id, accountId: 'a', folderId: 'INBOX', from: 'sender@fixture.invalid', to: ['a@fixture.invalid'],
      subject: 'Sub ' + id, snippet: 'Body ' + id, date: '2026-12-07T08:00:00Z', unread: i === 0, isStarred: false,
    }));
    globalThis.delegatedActions = [];
    setRead = async (email, isRead) => delegatedActions.push(['read', email.id, isRead]);
    replyFromList = async (email, kind) => delegatedActions.push(['reply', email.id, kind]);
    deleteFromList = async (email) => delegatedActions.push(['delete', email.id]);
    renderList();
  `);
  const list = f.get('message-list');
  const rows = [...list.querySelectorAll('.message-row')];
  assert.equal(rows.length, 3);
  for (const row of rows) {
    assert.equal(row.querySelector('.row-check').childElementCount, 0);
    assert.equal(row.querySelectorAll('.row-actions').length, 0);
    assert.equal(row.querySelectorAll('.row-actions button').length, 0);
    assert.equal(row.querySelectorAll('.row-actions svg').length, 0);
    assert.equal(row.querySelector('.mail-reply-forward'), null);
  }

  // Hover mounts .row-actions with 5 buttons + 5 SVGs and accessible labels; mouseleave unmounts to 0.
  rows[0].dispatchEvent(new f.window.MouseEvent('mouseover', { bubbles: true }));
  assert.equal(rows[0].querySelectorAll('[data-testid="mail-row-actions"]').length, 1);
  assert.equal(rows[0].querySelectorAll('.row-actions button').length, 5);
  assert.equal(rows[0].querySelectorAll('.row-actions svg').length, 5);
  assert.ok([...rows[0].querySelectorAll('.row-actions button')].every(b => b.getAttribute('aria-label') && b.title));
  assert.equal(rows[1].querySelectorAll('.row-actions').length, 0);
  rows[0].querySelector('[data-action="read"]').click();
  await settle();
  rows[0].querySelector('[data-action="forward"]').click();
  await settle();
  list.dispatchEvent(new f.window.MouseEvent('mouseleave', { bubbles: false }));
  assert.equal(rows[0].querySelectorAll('.row-actions').length, 0);

  // Keyboard focusin synchronously mounts .row-actions; activeElement inside row survives mouseleave; focusout unmounts.
  const msgBtn1 = rows[1].querySelector('button.message');
  msgBtn1.focus();
  msgBtn1.dispatchEvent(new f.window.FocusEvent('focusin', { bubbles: true }));
  assert.equal(rows[1].querySelectorAll('.row-actions button').length, 5);
  assert.equal(rows[1].querySelectorAll('.row-actions svg').length, 5);
  const delBtn1 = rows[1].querySelector('[data-action="delete"]');
  delBtn1.focus();
  list.dispatchEvent(new f.window.MouseEvent('mouseleave', { bubbles: false }));
  assert.equal(rows[1].querySelectorAll('.row-actions').length, 1, 'focused row-action must not unmount on mouseleave');
  assert.equal(f.document.activeElement, delBtn1, 'activeElement must not drop to document.body');
  delBtn1.click();
  await settle();
  delBtn1.dispatchEvent(new f.window.FocusEvent('focusout', { bubbles: true, relatedTarget: null }));
  assert.equal(rows[1].querySelectorAll('.row-actions').length, 0);

  // Busy/disabled action button keeps .row-actions mounted through mouseleave/focusout until resolved.
  rows[2].dispatchEvent(new f.window.MouseEvent('mouseover', { bubbles: true }));
  const busyBtn = rows[2].querySelector('[data-action="read"]');
  busyBtn.disabled = true;
  busyBtn.setAttribute('aria-busy', 'true');
  list.dispatchEvent(new f.window.MouseEvent('mouseleave', { bubbles: false }));
  assert.equal(rows[2].querySelectorAll('.row-actions').length, 1, 'disabled/aria-busy row-action must stay mounted');
  busyBtn.disabled = false;
  busyBtn.removeAttribute('aria-busy');
  rows[2].dispatchEvent(new f.window.MouseEvent('mouseover', { bubbles: true }));
  list.dispatchEvent(new f.window.MouseEvent('mouseleave', { bubbles: false }));
  assert.equal(rows[2].querySelectorAll('.row-actions').length, 0);

  // Current open reader row pre-mounts .row-actions (at most 1 row) and survives mouseleave.
  f.window.HTMLElement.prototype.scrollIntoView = () => {};
  f.ui.run("state.email = { id: 'm3' }; renderList();");
  assert.equal(list.querySelectorAll('.row-actions').length, 1);
  assert.equal(rows[2].querySelectorAll('.row-actions button').length, 5);
  rows[2].dispatchEvent(new f.window.MouseEvent('mouseover', { bubbles: true }));
  list.dispatchEvent(new f.window.MouseEvent('mouseleave', { bubbles: false }));
  assert.equal(rows[2].querySelectorAll('.row-actions').length, 1, 'current reader row keeps .row-actions on mouseleave');
  f.ui.run("state.email = null; renderList();");
  assert.equal(list.querySelectorAll('.row-actions').length, 0, 'clearing current reader row unmounts .row-actions');

  assert.deepEqual(JSON.parse(f.ui.run('JSON.stringify(delegatedActions)')), [
    ['read', 'm1', true],
    ['reply', 'm1', 'forward'],
    ['delete', 'm2'],
  ]);
});

test('replacing a hovered or focused row during renderList keeps row actions mounted and unmounts cleanly on leave', t => {
  const f = uiFixture(t);
  f.ui.run(`
    renderList = productionRenderList;
    state.accounts = [{ id: 'a', email: 'a@fixture.invalid', folders: { primary: [{ id: 'INBOX', name: 'Inbox' }], more: [] } }];
    state.accountId = 'a'; state.folderId = 'INBOX'; state.view = 'mail';
    state.emails = [{
      id: 'm1', accountId: 'a', folderId: 'INBOX', from: 'sender@fixture.invalid', to: ['a@fixture.invalid'],
      subject: 'Sub m1', snippet: 'Body m1', date: '2026-12-07T08:00:00Z', unread: true, isStarred: false,
    }];
    renderList();
  `);
  const list = f.get('message-list');
  const oldRow = list.querySelector('.message-row[data-email-id="m1"]');
  assert.equal(oldRow.querySelectorAll('.row-actions').length, 0);
  oldRow.dispatchEvent(new f.window.MouseEvent('mouseover', { bubbles: true }));
  assert.equal(oldRow.querySelectorAll('.row-actions svg').length, 5);

  f.ui.run('state.emails[0].unread = false; renderList();');
  const newRow = list.querySelector('.message-row[data-email-id="m1"]');
  assert.notEqual(newRow, oldRow);
  assert.equal(newRow.querySelectorAll('.row-actions button').length, 5);
  assert.equal(newRow.querySelectorAll('.row-actions svg').length, 5);
  assert.equal(newRow.querySelector('[data-action="read"]').getAttribute('aria-label'), 'Mark unread');

  // Dynamic reply/forward badge mounts when true and removes when back to false.
  assert.equal(newRow.querySelector('.mail-reply-forward'), null);
  f.ui.run('state.emails[0].replied = true; renderList();');
  assert.ok(newRow.querySelector('[data-mail-column="subject"] .mail-reply-forward'), 'replied=true mounts .mail-reply-forward');
  f.ui.run('state.emails[0].replied = false; renderList();');
  assert.equal(newRow.querySelector('[data-mail-column="subject"] .mail-reply-forward'), null, 'replied=false removes .mail-reply-forward');

  list.dispatchEvent(new f.window.MouseEvent('mouseleave', { bubbles: false }));
  assert.equal(newRow.querySelectorAll('.row-actions').length, 0);
});

test('collapsed thread and compose quote blocks declare content-visibility: auto with intrinsic sizes', () => {
  const css = fs.readFileSync(require.resolve('../renderer/app.css'), 'utf8');
  assert.match(css, /button\.thread-item\s*\{[^}]*content-visibility:\s*auto;[^}]*contain-intrinsic-size:\s*auto\s+30px;/s);
  assert.match(css, /\.compose-quote-message\s*\{[^}]*content-visibility:\s*auto;[^}]*contain-intrinsic-size:\s*auto\s+180px;/s);
  assert.doesNotMatch(css, /\.reader-quote-fold/);
});

test('paintMailListColumns defers automatic column width measurement to requestAnimationFrame', t => {
  const f = uiFixture(t);
  const queuedFrames = [];
  let frameSeq = 0;
  f.window.requestAnimationFrame = cb => {
    const id = ++frameSeq;
    queuedFrames.push({ id, cb });
    return id;
  };
  f.window.cancelAnimationFrame = id => {
    const idx = queuedFrames.findIndex(item => item.id === id);
    if (idx >= 0) queuedFrames.splice(idx, 1);
  };
  let rectReads = 0;
  const senderCell = f.document.querySelector('[data-sort-key="sender"]');
  const subjectCell = f.document.querySelector('[data-sort-key="subject"]');
  senderCell.getBoundingClientRect = () => { rectReads++; return { width: 215 }; };
  subjectCell.getBoundingClientRect = () => { rectReads++; return { width: 420 }; };

  f.ui.run("state.mailColumnWidths = { sender: 240 }; paintMailListColumns($('message-list'));");
  assert.equal(rectReads, 0, 'synchronous paintMailListColumns must not force layout via getBoundingClientRect');
  assert.equal(senderCell.querySelector('[data-resize-column]').getAttribute('aria-valuenow'), '240');
  assert.equal(queuedFrames.length, 1, 'automatic column measurements queue in requestAnimationFrame');

  // Re-painting before the frame fires cancels the stale frame and coalesces to 1 rAF.
  f.ui.run("paintMailListColumns($('message-list'));");
  assert.equal(rectReads, 0);
  assert.equal(queuedFrames.length, 1);

  const [{ cb }] = queuedFrames.splice(0, 1);
  cb(16);
  assert.ok(rectReads > 0, 'rAF callback measures automatic columns');
  assert.equal(subjectCell.querySelector('[data-resize-column]').getAttribute('aria-valuenow'), '420');
  assert.equal(senderCell.querySelector('[data-resize-column]').getAttribute('aria-valuenow'), '240');
});

test('main-shell boot deduplicates theme/accent/layoutPanes reads and defers presets/oauthStatus after loadAccounts', async t => {
  const f = uiFixture(t);
  const invokeCounts = new Map();
  const order = [];
  f.window.morrow.invoke = async channel => {
    invokeCounts.set(channel, (invokeCounts.get(channel) || 0) + 1);
    if (channel === 'config:getTheme') return 'dark';
    if (channel === 'morrow:configGetAccent') return '#193C34';
    if (channel === 'morrow:configGetLayoutPanes') return { sidebar: 240, list: 360 };
    return null;
  };
  f.ui.context.bootOrder = order;
  f.ui.run(`
    wire = () => {};
    watchMailListDates = () => {};
    setNavCollapsed = () => {};
    watchNetwork = () => {};
    call = async channel => { bootOrder.push('call:' + channel); return null; };
    loadPresets = async () => { bootOrder.push('presets'); };
    loadOauthStatus = async () => { bootOrder.push('oauth'); };
    loadMailView = async () => {};
    loadMailColumnOrder = async () => {};
    loadAccounts = async () => { bootOrder.push('accounts'); };
    onMailNotificationClick = applyFeaturesHash = startSetupGuide = async () => {};
    loadScheduled = async () => { bootOrder.push('scheduled'); };
  `);
  await f.ui.run('boot()');
  await settle();
  assert.equal(invokeCounts.get('config:getTheme'), 1, 'config:getTheme must be read once during boot');
  assert.equal(invokeCounts.get('morrow:configGetAccent'), 1, 'morrow:configGetAccent must be read once during boot');
  assert.equal(invokeCounts.get('morrow:configGetLayoutPanes'), 1, 'morrow:configGetLayoutPanes must be read once during boot');
  const accountsIdx = order.indexOf('accounts');
  assert.ok(accountsIdx >= 0, 'loadAccounts must run');
  assert.ok(order.indexOf('presets') > accountsIdx, 'loadPresets must run after loadAccounts');
  assert.ok(order.indexOf('oauth') > accountsIdx, 'loadOauthStatus must run after loadAccounts');
});

test('applyMailColumnWidths falls back synchronously without throwing when requestAnimationFrame is unavailable', t => {
  const f = uiFixture(t);
  delete f.window.requestAnimationFrame;
  delete f.window.cancelAnimationFrame;
  const senderCell = f.document.querySelector('[data-sort-key="sender"]');
  const subjectCell = f.document.querySelector('[data-sort-key="subject"]');
  senderCell.getBoundingClientRect = () => ({ width: 215 });
  subjectCell.getBoundingClientRect = () => ({ width: 420 });

  f.ui.run("state.mailColumnWidths = { sender: 240 }; paintMailListColumns($('message-list'));");
  assert.equal(senderCell.querySelector('[data-resize-column]').getAttribute('aria-valuenow'), '240');
  assert.equal(subjectCell.querySelector('[data-resize-column]').getAttribute('aria-valuenow'), '420');
});

test('opening Connect or Reconnect before deferred loadPresets resolves preserves selected profile and custom-fields visibility', t => {
  const f = uiFixture(t);
  const cards = [
    { profile: 'icloud', displayName: 'iCloud Mail' },
    { profile: 'yahoo', displayName: 'Yahoo Mail' },
  ];

  // Case 1: New Connect opened while #profile still has no options.
  f.ui.run("openConnectFor(null);");
  assert.equal(f.get('custom-fields').hidden, false, 'custom fields stay visible before presets finish loading');
  f.ui.run(`fillPresets(${JSON.stringify(cards)});`);
  assert.equal(f.get('profile').value, 'custom', 'late fillPresets must keep custom selection');
  assert.equal(f.get('custom-fields').hidden, false, 'late fillPresets must keep custom fields visible');

  // Case 2: Reconnect for a preset account opened before #profile is populated.
  f.get('profile').replaceChildren();
  f.ui.run("openConnectFor({ id: 'acc-y', email: 'user@yahoo.com', imapSmtpProfile: 'yahoo' });");
  assert.equal(f.get('custom-fields').hidden, true, 'preset reconnect keeps custom fields hidden before presets load');
  f.ui.run(`fillPresets(${JSON.stringify(cards)});`);
  assert.equal(f.get('profile').value, 'yahoo', 'late fillPresets must restore target reconnect preset');
  assert.equal(f.get('custom-fields').hidden, true, 'custom fields remain hidden for yahoo preset');
});

test('applyMailColumnWidths memoizes unchanged column tuples for zero sync reflow and loadMailColumnWidths defers measurements', async t => {
  const f = uiFixture(t);
  const queuedFrames = [];
  let frameSeq = 0;
  f.window.requestAnimationFrame = cb => {
    const id = ++frameSeq;
    queuedFrames.push({ id, cb });
    return id;
  };
  f.window.cancelAnimationFrame = id => {
    const idx = queuedFrames.findIndex(item => item.id === id);
    if (idx >= 0) queuedFrames.splice(idx, 1);
  };
  const list = f.get('message-list');
  let rectReads = 0;
  for (const cell of list.querySelectorAll('[data-sort-key]')) {
    cell.getBoundingClientRect = () => { rectReads += 1; return { width: 220 }; };
  }

  // Initial change measures once in rAF, then repeated unchanged calls perform zero layout reads or style writes.
  f.ui.run("state.mailColumnWidths = { sender: 240 }; applyMailColumnWidths($('message-list'), true);");
  assert.equal(rectReads, 0);
  assert.equal(queuedFrames.length, 1);
  queuedFrames.splice(0, 1)[0].cb(16);
  const readsAfterFirstMeasure = rectReads;
  assert.ok(readsAfterFirstMeasure > 0);

  let styleWrites = 0;
  const origSetProp = list.style.setProperty.bind(list.style);
  list.style.setProperty = (...args) => { styleWrites += 1; return origSetProp(...args); };
  f.ui.run("applyMailColumnWidths($('message-list'));");
  assert.equal(rectReads, readsAfterFirstMeasure, 'unchanged applyMailColumnWidths must perform zero getBoundingClientRect calls');
  assert.equal(styleWrites, 0, 'unchanged applyMailColumnWidths must skip redundant CSS property writes');

  // loadMailColumnWidths defers automatic column measurement to rAF when widths change.
  f.window.morrow.invoke = async channel => channel === 'morrow:configGetMailColumnWidths' ? { sender: 260 } : null;
  await f.ui.run('loadMailColumnWidths()');
  assert.equal(rectReads, readsAfterFirstMeasure, 'loadMailColumnWidths must not force sync layout reads');
  assert.equal(queuedFrames.length, 1, 'loadMailColumnWidths queues automatic column measurement in rAF');
  assert.equal(list.querySelector('[data-resize-column="sender"]').getAttribute('aria-valuenow'), '260');
});

test('renderer/app.js registers #message-list and document capture scroll listeners as passive', () => {
  const src = fs.readFileSync(require.resolve('../renderer/app.js'), 'utf8');
  assert.match(src, /\$\("message-list"\)\.addEventListener\("scroll",[\s\S]*?,\s*\{\s*passive:\s*true\s*\}\);/);
  assert.match(src, /document\.addEventListener\("scroll",[\s\S]*?closeOrganizeMenu\(\);[\s\S]*?\},\s*\{\s*capture:\s*true,\s*passive:\s*true\s*\}\);/);
});

test('applyMailColumnWidths re-measures automatic columns on resize, ResizeObserver width change, hidden-to-visible transition, and handle focus without redundant style writes', t => {
  const f = uiFixture(t);
  const queuedFrames = [];
  let frameSeq = 0;
  f.window.requestAnimationFrame = cb => {
    const id = ++frameSeq;
    queuedFrames.push({ id, cb });
    return id;
  };
  f.window.cancelAnimationFrame = id => {
    const idx = queuedFrames.findIndex(item => item.id === id);
    if (idx >= 0) queuedFrames.splice(idx, 1);
  };
  const flushFrames = () => {
    while (queuedFrames.length) queuedFrames.shift().cb(16);
  };

  let roCallback = null;
  f.window.ResizeObserver = class FakeResizeObserver {
    constructor(cb) { roCallback = cb; }
    observe() {}
    disconnect() {}
  };
  f.ui.run("wireMailView();");
  assert.equal(typeof roCallback, "function", "wireMailView registers ResizeObserver");

  const list = f.get('message-list');
  const subjectCell = list.querySelector('[data-sort-key="subject"]');
  const subjectHandle = subjectCell.querySelector('[data-resize-column="subject"]');
  let visibleWidth = 520;
  let rectReads = 0;
  for (const cell of list.querySelectorAll('[data-sort-key]')) {
    const key = cell.dataset.sortKey;
    cell.getBoundingClientRect = () => {
      rectReads += 1;
      if (visibleWidth === 0) return { width: 0 };
      if (key === 'subject') return { width: visibleWidth };
      return { width: key === 'star' ? 40 : 120 };
    };
  }

  Object.defineProperty(f.window, 'innerWidth', { configurable: true, writable: true, value: 1400 });
  f.ui.run("state.mailColumnWidths = {}; applyMailColumnWidths($('message-list'), true);");
  flushFrames();
  assert.equal(subjectHandle.getAttribute('aria-valuenow'), '520');
  assert.equal(subjectHandle.getAttribute('aria-valuetext'), '520 pixels, automatic width');

  let styleWrites = 0;
  const origSetProp = list.style.setProperty.bind(list.style);
  list.style.setProperty = (...args) => { styleWrites += 1; return origSetProp(...args); };

  // 1) Same-breakpoint window resize (1400 -> 1100, CSS vars unchanged) defers re-measurement via rAF without style writes.
  f.window.innerWidth = 1100;
  visibleWidth = 360;
  const readsBeforeResize = rectReads;
  f.ui.run("applyMailColumnWidths($('message-list'), true);");
  assert.equal(styleWrites, 0, 'same-breakpoint resize skips redundant CSS property writes');
  assert.equal(rectReads, readsBeforeResize, 'same-breakpoint resize defers measurement to rAF');
  assert.equal(queuedFrames.length, 1);
  flushFrames();
  assert.equal(subjectHandle.getAttribute('aria-valuenow'), '360');
  assert.equal(subjectHandle.getAttribute('aria-valuetext'), '360 pixels, automatic width');

  // 2) ResizeObserver #messages width change (splitter drag with same innerWidth) re-measures via rAF; unchanged width stays memoized.
  visibleWidth = 310;
  const readsBeforeRo = rectReads;
  roCallback([{ target: f.get('messages'), contentRect: { width: 780 } }]);
  assert.equal(styleWrites, 0, 'ResizeObserver width change skips redundant CSS property writes');
  assert.equal(rectReads, readsBeforeRo, 'ResizeObserver width change performs zero sync column reflow');
  assert.equal(queuedFrames.length, 1);
  flushFrames();
  assert.equal(subjectHandle.getAttribute('aria-valuenow'), '310');

  const readsAfterRo = rectReads;
  roCallback([{ target: f.get('messages'), contentRect: { width: 780 } }]);
  assert.equal(queuedFrames.length, 0, 'unchanged ResizeObserver width remains memoized');
  assert.equal(rectReads, readsAfterRo);

  // 3) Hidden (0px) measurement must not lock cached.measured=true, so hidden->visible always re-measures.
  visibleWidth = 0;
  roCallback([{ target: f.get('messages'), contentRect: { width: 0 } }]);
  flushFrames();
  assert.equal(subjectHandle.getAttribute('aria-valuenow'), '140');
  visibleWidth = 480;
  // Even without another ResizeObserver width change, cached.measured=false ensures re-measurement once visible.
  f.ui.run("applyMailColumnWidths($('message-list'), true);");
  assert.equal(queuedFrames.length, 1, 'hidden 0px measurement must not mark entry measured');
  flushFrames();
  assert.equal(subjectHandle.getAttribute('aria-valuenow'), '480');
  assert.equal(subjectHandle.getAttribute('aria-valuetext'), '480 pixels, automatic width');

  // 4) handle.focus explicitly forces fresh automatic measurement without redundant style writes.
  visibleWidth = 415;
  subjectHandle.dispatchEvent(new f.window.Event('focus'));
  assert.equal(styleWrites, 0, 'handle.focus skips redundant CSS property writes');
  assert.equal(subjectHandle.getAttribute('aria-valuenow'), '415');
  assert.equal(subjectHandle.getAttribute('aria-valuetext'), '415 pixels, automatic width');
});

test('applyMailColumnWidths updates aria-valuetext when toggling between automatic and default-pixel saved widths (date/star)', t => {
  const f = uiFixture(t);
  const queuedFrames = [];
  let frameSeq = 0;
  f.window.requestAnimationFrame = cb => {
    const id = ++frameSeq;
    queuedFrames.push({ id, cb });
    return id;
  };
  f.window.cancelAnimationFrame = id => {
    const idx = queuedFrames.findIndex(item => item.id === id);
    if (idx >= 0) queuedFrames.splice(idx, 1);
  };
  const flushFrames = () => {
    while (queuedFrames.length) queuedFrames.shift().cb(16);
  };

  const list = f.get('message-list');
  const dateHandle = list.querySelector('[data-resize-column="date"]');
  const starHandle = list.querySelector('[data-resize-column="star"]');
  for (const cell of list.querySelectorAll('[data-sort-key]')) {
    const key = cell.dataset.sortKey;
    cell.getBoundingClientRect = () => ({ width: key === 'star' ? 40 : key === 'date' ? (f.window.innerWidth <= 960 ? 100 : 80) : 220 });
  }

  Object.defineProperty(f.window, 'innerWidth', { configurable: true, writable: true, value: 1280 });
  f.ui.run("state.mailColumnWidths = {}; applyMailColumnWidths($('message-list'));");
  assert.equal(dateHandle.getAttribute('aria-valuenow'), '80');
  assert.equal(dateHandle.getAttribute('aria-valuetext'), '80 pixels, automatic width');
  assert.equal(starHandle.getAttribute('aria-valuenow'), '40');
  assert.equal(starHandle.getAttribute('aria-valuetext'), '40 pixels, automatic width');

  let styleWrites = 0;
  const origSetProp = list.style.setProperty.bind(list.style);
  list.style.setProperty = (...args) => { styleWrites += 1; return origSetProp(...args); };

  // {} -> { date: 80 } (matches default 80px) must remove ", automatic width" without rewriting CSS vars.
  f.ui.run("state.mailColumnWidths = { date: 80 }; applyMailColumnWidths($('message-list'));");
  assert.equal(styleWrites, 0, 'default-pixel saved width skips redundant CSS property writes');
  assert.equal(dateHandle.getAttribute('aria-valuenow'), '80');
  assert.equal(dateHandle.getAttribute('aria-valuetext'), '80 pixels');

  // { date: 80 } -> {} must restore ", automatic width".
  f.ui.run("state.mailColumnWidths = {}; applyMailColumnWidths($('message-list'));");
  assert.equal(dateHandle.getAttribute('aria-valuenow'), '80');
  assert.equal(dateHandle.getAttribute('aria-valuetext'), '80 pixels, automatic width');

  // {} <-> { star: 40 } in deferred mode must also toggle ", automatic width".
  f.ui.run("state.mailColumnWidths = { star: 40 }; applyMailColumnWidths($('message-list'), true);");
  assert.equal(starHandle.getAttribute('aria-valuetext'), '40 pixels');
  flushFrames();
  f.ui.run("state.mailColumnWidths = {}; applyMailColumnWidths($('message-list'), true);");
  flushFrames();
  assert.equal(starHandle.getAttribute('aria-valuetext'), '40 pixels, automatic width');

  // Narrow viewport (<=960px, default date 100px): {} <-> { date: 100 }.
  f.window.innerWidth = 900;
  f.ui.run("state.mailColumnWidths = {}; applyMailColumnWidths($('message-list'));");
  assert.equal(dateHandle.getAttribute('aria-valuenow'), '100');
  assert.equal(dateHandle.getAttribute('aria-valuetext'), '100 pixels, automatic width');
  f.ui.run("state.mailColumnWidths = { date: 100 }; applyMailColumnWidths($('message-list'));");
  assert.equal(dateHandle.getAttribute('aria-valuenow'), '100');
  assert.equal(dateHandle.getAttribute('aria-valuetext'), '100 pixels');
  f.ui.run("state.mailColumnWidths = {}; applyMailColumnWidths($('message-list'));");
  assert.equal(dateHandle.getAttribute('aria-valuetext'), '100 pixels, automatic width');
});

test('V25-W2-A default 2-line Inbox Cards, compactList=false, folder recipient gating, and 1-click Table columns toggle', async t => {
  const f = uiFixture(t);
  assert.equal(f.ui.run('state.prefs.compactList'), false);
  assert.equal(f.get('pref-compact-list').checked, false);
  assert.equal(f.ui.run('mailViewPref(state.prefs.mailView).listStyle'), 'cards');
  f.ui.run(`
    state.accounts = [{ id: 'a', email: 'me@fixture.invalid', folders: { primary: [
      { id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox' },
      { id: 'SENT', name: 'Sent', wellKnownName: 'sentitems' },
      { id: 'DRAFTS', name: 'Drafts', wellKnownName: 'drafts' },
    ], more: [] } }];
    state.accountId = 'a'; state.folderId = 'INBOX';
    wireMailView();
    applyMailView();
  `);
  assert.equal(f.get('messages').dataset.listStyle, 'cards');
  assert.equal(f.get('messages').dataset.showRecipientCard, 'false');
  assert.equal(f.get('mail-view-style-cards').getAttribute('aria-checked'), 'true');
  assert.equal(f.get('mail-view-style-table').getAttribute('aria-checked'), 'false');

  // Sent, Drafts, and Outbox enable recipient display in Cards mode
  f.ui.run("state.folderId = 'SENT'; applyMailView();");
  assert.equal(f.get('messages').dataset.showRecipientCard, 'true');
  f.ui.run("state.folderId = 'DRAFTS'; applyMailView();");
  assert.equal(f.get('messages').dataset.showRecipientCard, 'true');
  f.ui.run("state.folderId = 'INBOX'; state.outbox = true; applyMailView();");
  assert.equal(f.get('messages').dataset.showRecipientCard, 'true');
  f.ui.run("state.outbox = false; applyMailView();");
  assert.equal(f.get('messages').dataset.showRecipientCard, 'false');

  // 1-click toggle to Table columns and back to Cards
  f.get('mail-view-open').click();
  assert.equal(f.get('mail-view-menu').hidden, false);
  f.get('mail-view-style-table').click();
  await settle();
  assert.equal(f.get('messages').dataset.listStyle, 'table');
  assert.equal(f.get('mail-view-style-table').getAttribute('aria-checked'), 'true');
  assert.equal(f.window.localStorage.getItem('morrow.mailListStyle'), 'table');
  f.get('mail-view-open').click();
  f.get('mail-view-style-cards').click();
  await settle();
  assert.equal(f.get('messages').dataset.listStyle, 'cards');
  assert.equal(f.window.localStorage.getItem('morrow.mailListStyle'), 'cards');

  // WCAG 2.2 AA (>= 24x24px) guard: cards star overlay action must stay >= 24px and date keeps clearance
  const appCss = fs.readFileSync(require.resolve('../renderer/app.css'), 'utf8');
  const starRule = appCss.match(/#messages\[data-list-style="cards"\]\s+#message-list\s+\.row-star-overlay\s+\.row-action\s*\{([^}]*)\}/);
  assert.ok(starRule, 'cards .row-star-overlay .row-action rule must exist');
  assert.match(starRule[1], /width:\s*24px\s*;/);
  assert.match(starRule[1], /height:\s*24px\s*;/);
});
