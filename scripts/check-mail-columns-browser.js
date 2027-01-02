const { chromium } = require(process.env.MORROW_PLAYWRIGHT_MODULE || 'playwright');
const fs = require('fs'), http = require('http'), path = require('path'), assert = require('assert/strict');
const root = path.join(__dirname, '..');
const output = process.env.MORROW_UI_OUTPUT || path.join(require('os').tmpdir(), 'morrow-mail-columns');
(async () => {
 const server = http.createServer((req,res) => {
  const target = path.join(root, decodeURI(req.url.split('?')[0]));
  try { let data = fs.readFileSync(target); if(target.endsWith('/renderer/app.js')) data = data.toString().replace(/boot\(\)\.catch\([^\n]+\);\s*$/, '');
   res.setHeader('content-type',target.endsWith('.css')?'text/css':target.endsWith('.js')?'text/javascript':target.endsWith('.png')?'image/png':target.endsWith('.svg')?'image/svg+xml':'text/html');res.end(data);
  } catch { res.statusCode=404;res.end(); }
 });
 await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));
 const browser=await chromium.launch({executablePath:process.env.CHROMIUM_PATH || '/usr/bin/chromium',headless:true,args:['--no-sandbox']});
 try {
  const page=await browser.newPage({viewport:{width:1440,height:900},locale:'en-US',timezoneId:'America/New_York'});
  await page.clock.setFixedTime(new Date('2026-11-04T16:00:00.000Z'));
  const errors=[];page.on('pageerror',error=>errors.push(error.message));
  await page.addInitScript(()=>{
   if(!localStorage.getItem('fixture.mailColumnOrder'))localStorage.setItem('fixture.mailColumnOrder',JSON.stringify(['date','recipient','sender','subject']));
   window.morrow={invoke:async(channel,payload)=>{
    const keys={'morrow:configGetMailColumnOrder':'fixture.mailColumnOrder','morrow:configSetMailColumnOrder':'fixture.mailColumnOrder','morrow:configGetMailHiddenColumns':'fixture.mailHiddenColumns','morrow:configSetMailHiddenColumns':'fixture.mailHiddenColumns','morrow:configGetMailView':'fixture.mailView','morrow:configSetMailView':'fixture.mailView'};
    if(!keys[channel])throw new Error('Unsupported synthetic invoke');
    if(channel.includes('Set'))localStorage.setItem(keys[channel],JSON.stringify(payload));
    return JSON.parse(localStorage.getItem(keys[channel])||'null');
   }};
  });
  await page.goto(`http://127.0.0.1:${server.address().port}/renderer/index.html`);
  const initialize=()=>page.evaluate(async()=>{
   document.documentElement.style.setProperty('--list','740px');document.documentElement.style.setProperty('--folders','180px');setNavCollapsed(true);state.view='mail';state.accountId='fixture';state.folderId='INBOX';state.listSyncDone=true;
   state.accounts=[{id:'fixture',email:'owner@fixture.invalid',name:'Synthetic mailbox',folders:[{id:'INBOX',name:'Inbox',wellKnownName:'inbox'},{id:'Drafts',name:'Drafts',wellKnownName:'drafts'},{id:'Sent',name:'Sent',wellKnownName:'sentitems'}]}];
   state.prefs.timeFormat='24h';state.prefs.dateFormat='yyyy-mm-dd';
   globalThis.listRequests=[];
   globalThis.fixtureRows=Array.from({length:450},(_,n)=>({id:`fixture-${String(n).padStart(3,'0')}`,accountId:'fixture',folderId:'INBOX',subject:n%11===0?'':`Project ${String((n*13)%101).padStart(3,'0')} — Quarterly review and next steps`,from:n%17===0?'':`${['Ada Chen','Ben Wong','Carla Smith'][n%3]} <sender${n}@fixture.invalid>`,to:n%13===0?[]:[`team${n%19}@fixture.invalid`,'second@fixture.invalid'],date:new Date(1793577600000-n*3600000).toISOString(),listSortTs:1793577600000-n*3600000,unread:n%3===0,snippet:'Synthetic preview for layout checks. No real mailbox data.',threadId:'thread-'+n}));
   fixtureRows.forEach((row,index)=>{row.replied=index%4===3?null:index%4===0||index%4===2;row.forwarded=index%4===3?null:index%4===1||index%4===2;});
   call=async(channel,p)=>{
    if(channel==='mail:listFromCache'){
     listRequests.push(p);
     const rows=fixtureRows.slice(); const key=r=>p.sortBy==='subject'?r.subject:p.sortBy==='sender'?r.from:p.sortBy==='recipient'?(r.to[0]||''):r.date;
     rows.sort((a,b)=>{const x=key(a),y=key(b);return (x<y?-1:x>y?1:a.id<b.id?-1:1)*(p.sortDirection==='asc'?1:-1)});
     return {emails:rows.slice(p.offset||0,(p.offset||0)+(p.limit||200)),total:rows.length,initialSyncDone:true};
    }
    return null;
   };
   offerChangelog=async()=>{};
   document.documentElement.dataset.view='mail';
   await loadMailColumnOrder();
   wireMailView();
   renderAccounts();document.getElementById('mail-ooo').hidden=true;
  });
  await initialize();
  await page.evaluate(()=>loadList(false,0));
  // Verify v2.5 default 2-line Inbox Cards mode before switching to Table columns.
  assert.equal(await page.locator('#messages').getAttribute('data-list-style'),'cards','fresh Inbox defaults to Cards (2-line)');
  assert.equal(await page.locator('#messages').getAttribute('data-show-recipient-card'),'false','Inbox hides Recipient in Cards mode');
  assert.equal(await page.locator('.mail-list-columns').isVisible(),false,'column header bar is hidden in Cards mode');
  assert.equal(await page.locator('.message-row [data-mail-column="recipient"]').first().isVisible(),false,'Recipient cell is hidden in Inbox Cards mode');
  assert.equal(await page.locator('.message-row [data-mail-column="sender"]').first().isVisible(),true,'Sender is visible in Inbox Cards mode');
  assert.equal(await page.locator('.message-row [data-mail-column="subject"]').first().isVisible(),true,'Subject is visible in Inbox Cards mode');
  assert.equal(await page.locator('.message-row .snippet').first().isVisible(),true,'Snippet is visible in Inbox Cards mode');
  assert.equal(await page.evaluate(()=>{const e=document.getElementById('message-list');return e.scrollWidth<=e.clientWidth+1;}),true,'Cards mode has no horizontal overflow');
  await page.locator('#mail-view-open').click();
  await page.locator('#mail-view-style-table').click();
  assert.equal(await page.locator('#messages').getAttribute('data-list-style'),'table','1-click Table columns switches list style');
  assert.equal(await page.locator('.mail-list-columns').isVisible(),true,'column header bar appears in Table columns mode');
  assert.equal(await page.locator('.mail-list-columns [role="columnheader"]').count(),5);
  assert.equal(await page.locator('[data-sort-key="status"], [data-mail-column="status"]').count(),0);
  assert.equal(await page.locator('[data-mail-column="subject"]').first().locator('.mail-reply-forward [data-state="replied"]').count(),1);
  assert.equal(await page.locator('[data-mail-column="subject"]').nth(3).locator('.mail-reply-forward').isVisible(),false);
  assert.equal(await page.locator('[data-mail-column="subject"]').first().evaluate(cell=>cell.firstElementChild.className==='mail-reply-forward'&&cell.firstElementChild.nextElementSibling.className==='subject'),true);
  assert.deepEqual(await page.evaluate(()=>mailColumnOrder()),['star','date','recipient','sender','subject'],'an old saved layout gains Star without moving Date');
  const stamps=await page.evaluate(()=>['2026-11-01T05:30:00.000Z','2026-11-01T06:30:00.000Z','2026-11-02T00:30:00.000Z'].map((date,index)=>{
   const cell=messageRow({id:'zone-'+index,date}).querySelector('[data-mail-column="date"]');
   return {date:cell.textContent,title:cell.title,label:cell.getAttribute('aria-label'),datetime:cell.dateTime};
  }));
  assert.deepEqual(stamps.map(row=>row.date),['2026-11-01','2026-11-01','2026-11-01']);
  for(const row of stamps){assert.match(row.title,/America\/New_York/);assert.ok(row.title.includes(row.datetime));assert.equal(row.label,row.title);}
  assert.notEqual(stamps[0].title,stamps[1].title,'repeated DST times retain distinct exact UTC tooltips');
  assert.match(await page.evaluate(()=>{state.prefs.timeFormat='12h';const text=mailListDateText(new Date('2026-11-01T05:30:00.000Z'),new Date('2026-11-01T10:00:00.000Z'));state.prefs.timeFormat='24h';return text;}),/1:30 AM/);
  const relative = await page.evaluate(() => {
   const local = new Date('2026-11-02T04:59:00.000Z');
   const values = ['2026-11-02T03:30:00.000Z','2026-11-01T03:30:00.000Z','2026-10-31T03:30:00.000Z','2026-11-02T05:00:00.000Z','bad'];
   return values.map(value => mailListDateText(new Date(value), local));
  });
  assert.deepEqual(relative,['22:30','2026-10-31','2026-10-30','2026-11-02','']);
  await page.clock.setFixedTime(new Date('2026-11-02T04:59:00.000Z'));
  await page.evaluate(() => {
   watchMailListDates();
   globalThis.focusedDateRow = document.querySelector('.message-row button.message');
   focusedDateRow.focus();
  });
  const firstDate = page.locator('.message-row [data-mail-column="date"]').first();
  assert.match(await firstDate.textContent(),/^\d{2}:\d{2}$/);
  const exactStamp = await firstDate.getAttribute('datetime');
  assert.ok((await firstDate.getAttribute('title')).includes(exactStamp));
  const scheduled = await page.evaluate(() => {
   const row = messageRow({id:'outbox-date',outbox:true,date:'2026-11-02T03:30:00.000Z'});
   return {label:row.querySelector('[data-mail-column="date"]').textContent, star:!!row.querySelector('.row-star-overlay')};
  });
  assert.deepEqual(scheduled,{label:'22:30',star:false});
  await page.clock.setFixedTime(new Date('2026-11-02T05:00:00.000Z'));
  await page.evaluate(() => window.dispatchEvent(new Event('focus')));
  assert.equal(await firstDate.textContent(),'2026-11-01');
  assert.equal(await firstDate.getAttribute('datetime'),exactStamp);
  assert.equal(await page.evaluate(() => focusedDateRow === document.activeElement),true,'midnight rollover keeps row focus');

  await page.locator('[data-sort-key="date"] button').press('Space');
  await page.waitForFunction(()=>document.querySelector('[data-sort-key="date"]').getAttribute('aria-sort')==='ascending');
  const sorted=await page.evaluate(()=>({first:state.emails[0].date,expected:fixtureRows.map(row=>row.date).sort()[0],sort:{...state.listSort},saved:readMailListSort().sortBy,requests:listRequests.map(row=>row.sortBy)}));
  assert.equal(sorted.first,sorted.expected,'Date sorts all dates before paging rather than grouping by time of day');
  assert.deepEqual(sorted.sort,{sortBy:'date',sortDirection:'asc'});assert.equal(sorted.saved,'date');assert.ok(sorted.requests.every(key=>key!=='time'));
  await page.locator('[data-sort-key="subject"] button').click({button:'right'});
  await page.getByRole('menuitemcheckbox',{name:'Star',exact:true}).click();
  await page.evaluate(()=>mailColumnSave);
  assert.equal(await page.locator('[data-sort-key="star"]').isVisible(),false);
  assert.equal(await page.locator('[data-mail-column="star"]').count(),0);
  assert.deepEqual(await page.evaluate(()=>state.listSort),{sortBy:'date',sortDirection:'asc'});
  await page.keyboard.press('Escape');
  assert.equal(await page.locator('[data-sort-key="subject"] button').evaluate(node=>node===document.activeElement),true);
  await page.reload();await initialize();await page.evaluate(()=>loadList(false,0));
  assert.equal(await page.locator('[data-sort-key="star"]').isVisible(),false,'Star visibility survives restart');
  assert.equal(await page.evaluate(()=>state.listSort.sortBy),'date');
  await page.locator('[data-sort-key="subject"] button').press('Shift+F10');
  assert.equal(await page.getByRole('menuitemcheckbox',{name:'Star',exact:true}).evaluate(node=>node===document.activeElement),true);
  await page.keyboard.press('Space');await page.evaluate(()=>mailColumnSave);
  assert.equal(await page.locator('[data-sort-key="star"]').isVisible(),true);
  await page.keyboard.press('Escape');
  await page.locator('[data-sort-key="star"] button').press('Alt+ArrowRight');await page.evaluate(()=>mailColumnSave);
  assert.deepEqual(await page.evaluate(()=>mailColumnOrder()),['date','star','recipient','sender','subject']);
  await page.reload();await initialize();await page.evaluate(()=>loadList(false,0));
  assert.deepEqual(await page.evaluate(()=>mailColumnOrder()),['date','star','recipient','sender','subject'],'Star position survives restart');
  await page.locator('[data-sort-key="subject"] button').click();
  await page.waitForFunction(()=>document.querySelector('[data-sort-key="subject"]').getAttribute('aria-sort')==='ascending');
  await page.locator('[data-sort-key="subject"] button').press('Enter');
  await page.waitForFunction(()=>document.querySelector('[data-sort-key="subject"]').getAttribute('aria-sort')==='descending');
  assert.equal(await page.evaluate(()=>state.emails[0].subject), 'Project 100 — Quarterly review and next steps');
  await page.locator('[data-sort-key="date"] button').click();
  await page.evaluate(()=>{document.activeElement.blur();document.getElementById('message-list').scrollLeft=0;});
  await page.mouse.move(1300,850);
  fs.mkdirSync(output,{recursive:true});
  await page.screenshot({path:path.join(output,'wide.png')});
  const align=await page.evaluate(()=>{
   const head=[...document.querySelectorAll('.mail-list-columns [role="columnheader"]')].map(e=>e.getBoundingClientRect().x);
   const row=[...document.querySelector('.message-row .row-main').children].slice(0,5).map(e=>e.getBoundingClientRect().x);
   return {head,row};
  });
  assert.ok(align.head.every((x,n)=>Math.abs(x-align.row[n])<2),JSON.stringify(align));
  await page.setViewportSize({width:860,height:700});await page.evaluate(()=>document.documentElement.style.setProperty('--list','360px'));
  await page.screenshot({path:path.join(output,'narrow.png')});
  assert.ok(await page.evaluate(()=>{const e=document.getElementById('message-list');return e.scrollWidth>e.clientWidth;}));
  await page.evaluate(()=>document.getElementById('message-list').scrollLeft=1000);
  await page.locator('[data-sort-key="subject"] button').press('Space');
  await page.waitForFunction(()=>document.querySelector('[data-sort-key="subject"]').getAttribute('aria-sort')==='ascending');
  await page.setViewportSize({width:1440,height:900});
  await page.evaluate(()=>{document.documentElement.style.setProperty('--list','740px');state.prefs.compactList=false;renderList();document.getElementById('message-list').scrollLeft=0;});
  await page.screenshot({path:path.join(output,'comfortable.png')});

  const setupDrafts = () => page.evaluate(async () => {
   const folders = {primary: [
    {id:'INBOX',name:'Inbox',wellKnownName:'inbox'},
    {id:'provider-drafts',name:'Unsent',wellKnown:'drafts'},
    {id:'custom-drafts',name:'Drafts'},
   ]};
   state.accounts[0].folders = folders;
   state.accounts.push({id:'other',email:'other@fixture.invalid',folders});
   state.localAccount = {id:LOCAL_ACCOUNT_ID,isLocal:true,folders:{primary:[{id:'custom-drafts',name:'Drafts'}]}};
   globalThis.draftReads = [];
   globalThis.draftRows = [
    {id:'supplier',to:['supplier@fixture.invalid']},
    {id:'approval',to:[{name:'Approval Team',address:'approval@fixture.invalid'},'another-approval-recipient@fixture.invalid']},
    {id:'empty',subject:'Approval without a recipient',to:[]},
   ].map(row => ({
    accountId:'fixture',folderId:'provider-drafts',subject:'Approval',from:'owner@fixture.invalid',
    cc:['cc@fixture.invalid'],bcc:['bcc@fixture.invalid'],isDraft:true,textBody:'Synthetic draft.',
    ...row,
   }));
   call = async (channel, params) => {
    if (channel === 'mail:listFromCache') {
     const scoped = draftRows.filter(row => row.accountId === params.accountId && row.folderId === params.folderId);
     const term = (params.listFilter || '').trim().toLowerCase();
     const textHits = new Set(filteredEmails(scoped, term));
     const emails = scoped.filter(row => textHits.has(row) || row.to.some(to => {
      const address = typeof to === 'string' ? to : to.address;
      return address.toLowerCase().includes(term);
     }));
     return {emails,total:emails.length,initialSyncDone:true};
    }
    if (channel === 'mail:openEmail') {
     draftReads.push(params.emailId);
     return {email:draftRows.find(row => row.id === params.emailId)};
    }
    if (channel === 'mail:searchLocal') return draftRows;
    if (channel === 'mail:listScheduled') return new Promise(resolve => { globalThis.finishOutbox = resolve; });
    return null;
   };
   wireMailColumns();
   await selectFolder('fixture','provider-drafts');
  });
  const draftsToggle = page.getByRole('button',{name:'Show draft recipients',exact:true});
  const draftPreviews = page.locator('.draft-recipient-preview');
  const draftSnapshot = () => page.evaluate(() => ({
   hidden:state.mailHiddenColumns, sort:state.listSort, filter:$('list-filter').value,
   offset:state.listOffset, total:state.listTotal, selected:state.selectedIds,
   reader:readerCurrentId(), generation:listGen,
  }));

  // Opt in at the leftmost position, then open exactly the intended draft.
  await setupDrafts();
  assert.equal(await draftsToggle.count(),0,'visible global Recipient needs no Drafts toggle');
  await page.evaluate(() => changeMailColumnVisibility('recipient', false));
  await page.setViewportSize({width:1200,height:800});
  await page.evaluate(async () => {
   document.documentElement.style.setProperty('--list','360px');
   $('list-filter').value = 'approval@fixture.invalid';
   await loadList(false,0);
  });
  assert.deepEqual(await page.locator('.message-row').evaluateAll(rows => rows.map(row => row.dataset.emailId)),['approval']);
  assert.equal(await draftPreviews.count(),0);
  await page.evaluate(async () => {
   $('list-filter').value = 'cc@fixture.invalid';
   await loadList(false,0);
  });
  assert.equal(await page.locator('.message-row').count(),0,'the downloaded view filter excludes Cc');
  await page.evaluate(async () => {
   $('list-filter').value = 'Approval';
   await loadList(false,0);
   commitSelection({ids:['supplier'],anchor:'supplier'});
   $('message-list').scrollLeft = 0;
   globalThis.approvalButton = document.querySelector('[data-email-id="approval"] button.message');
  });
  assert.equal(await draftPreviews.count(),0);
  assert.equal(await page.locator('[data-mail-column="recipient"]').count(),0);
  assert.equal(await page.getByRole('button',{name:/approval@fixture\.invalid/}).count(),0);
  const beforeReveal = await draftSnapshot();
  await draftsToggle.press('Space');
  assert.equal(await draftsToggle.getAttribute('aria-pressed'),'true');
  assert.equal(await draftsToggle.evaluate(node => node === document.activeElement),true);
  assert.deepEqual(await draftSnapshot(),beforeReveal);
  assert.deepEqual(await draftPreviews.allTextContents(),[
   'To: supplier@fixture.invalid',
   'To: Approval Team <approval@fixture.invalid>, another-approval-recipient@fixture.invalid',
   'To: (no recipient)',
  ]);
  for (const compact of [true,false]) {
   const fits = await page.evaluate(compact => {
    state.prefs.compactList = compact;
    renderList();
    const list = $('message-list');
    const left = list.getBoundingClientRect().left;
    const right = left + list.clientWidth;
    const listHead = $('list-head').getBoundingClientRect();
    const toggle = $('draft-recipients').getBoundingClientRect();
    const textFits = [...list.querySelectorAll('.draft-recipient-preview')].every(node => {
     const range = document.createRange();
     range.selectNodeContents(node);
     const row = node.closest('button.message').getBoundingClientRect();
     const lines = [...range.getClientRects()];
     return lines.length > 0 && lines.every(line => line.left >= left && line.right <= right && line.bottom <= row.bottom);
    });
    return list.scrollLeft === 0 && textFits && toggle.left >= listHead.left && toggle.right <= listHead.right;
   }, compact);
   assert.ok(fits,`Draft To text and toggle fit the narrow list with compact=${compact}`);
  }
  assert.equal(await page.evaluate(() => approvalButton === document.querySelector('[data-email-id="approval"] button.message')),true);
  assert.deepEqual(await page.evaluate(() => draftReads),[]);
  await page.getByRole('button',{name:/To: Approval Team/}).click();
  await page.waitForFunction(() => state.email?.id === 'approval');
  assert.deepEqual(await page.evaluate(() => draftReads),['approval']);
  const afterReading = await draftSnapshot();
  await draftsToggle.press('Space');
  assert.equal(await draftPreviews.count(),0);
  assert.deepEqual(await draftSnapshot(),afterReading);

  // Refresh cached rows and clear the reveal across scopes and layout changes.
  await draftsToggle.click();
  await page.evaluate(() => {
   state.emails = state.emails.map(row => row.id === 'approval' ? {...row,to:['updated@fixture.invalid']} : row);
   state.emails.push({...draftRows[0],id:'stale',accountId:'other'});
   renderList();
  });
  assert.equal(await page.locator('[data-email-id="approval"] .draft-recipient-preview').textContent(),'To: updated@fixture.invalid');
  assert.equal(await page.locator('[data-email-id="stale"] .draft-recipient-preview').count(),0);
  await page.evaluate(() => { state.prefs.mailView = {layout:'bottom'}; applyMailView(); });
  assert.equal(await draftsToggle.getAttribute('aria-pressed'),'false');
  assert.equal(await draftPreviews.count(),0);
  await draftsToggle.click();
  await page.evaluate(() => { $('search-query').value = 'Approval'; return applySearch(); });
  assert.equal(await draftsToggle.count(),0);
  assert.equal(await draftPreviews.count(),0);
  assert.equal(await page.locator('[data-email-id="approval"]').count(),1,'the same draft can appear in search without its preview');
  await page.evaluate(() => selectFolder('fixture','provider-drafts'));
  assert.equal(await draftsToggle.getAttribute('aria-pressed'),'false');
  await draftsToggle.click();
  await page.evaluate(() => selectFolder('other','provider-drafts'));
  assert.equal(await draftsToggle.getAttribute('aria-pressed'),'false');
  for (const [accountId,folderId] of [['fixture','INBOX'],['fixture','custom-drafts'],['local','custom-drafts']]) {
   await page.evaluate(([accountId,folderId]) => selectFolder(accountId === 'local' ? LOCAL_ACCOUNT_ID : accountId,folderId),[accountId,folderId]);
   assert.equal(await draftsToggle.count(),0);
   assert.equal(await draftPreviews.count(),0);
  }
  await page.evaluate(() => selectFolder('fixture','provider-drafts'));
  await draftsToggle.click();
  await page.evaluate(() => { globalThis.outboxNavigation = selectOutbox(); });
  assert.equal(await draftsToggle.count(),0);
  assert.equal(await draftPreviews.count(),0,'the preview clears before Outbox rows arrive');
  await page.evaluate(() => { finishOutbox({rows:[],outboxTotal:0}); return outboxNavigation; });
  await page.evaluate(() => selectFolder('fixture','provider-drafts'));
  await draftsToggle.click();
  await page.evaluate(() => showFeatures());
  assert.equal(await draftPreviews.count(),0);
  await page.evaluate(() => showMail());
  assert.equal(await draftsToggle.getAttribute('aria-pressed'),'false');

  // Restoring the column and restarting both clear the temporary choice.
  await draftsToggle.click();
  await page.evaluate(() => changeMailColumnVisibility('recipient', true));
  assert.equal(await draftsToggle.count(),0);
  assert.equal(await draftPreviews.count(),0);
  assert.equal(await page.locator('[data-mail-column="recipient"]').count(),3);
  await page.evaluate(() => changeMailColumnVisibility('recipient', false));
  assert.equal(await draftsToggle.getAttribute('aria-pressed'),'false');
  await draftsToggle.click();
  await page.reload();
  await initialize();
  await setupDrafts();
  assert.equal(await draftsToggle.getAttribute('aria-pressed'),'false');
  assert.equal(await draftPreviews.count(),0);
  assert.equal(await page.locator('[data-mail-column="recipient"]').count(),0,'the global hidden preference survives restart');

  await page.locator('[data-sort-key="subject"] button').click({button:'right'});
  await page.getByRole('menuitem',{name:'Show all columns',exact:true}).click();
  await page.evaluate(()=>mailColumnSave);
  assert.equal(await page.locator('[data-sort-key="recipient"]').isVisible(),true,'Show all columns in header menu restores hidden columns');
  await page.locator('[data-sort-key="subject"] button').press('Alt+ArrowLeft');
  await page.evaluate(()=>mailColumnSave);
  await page.locator('[data-sort-key="subject"] button').click({button:'right'});
  await page.getByRole('menuitem',{name:'Reset column order',exact:true}).click();
  await page.evaluate(()=>mailColumnSave);
  assert.deepEqual(await page.evaluate(()=>mailColumnOrder()),['star','date','recipient','sender','subject'],'Reset column order in header menu restores default order');
  assert.equal(await page.locator('#mail-columns, #mail-columns-open, #mail-columns-help, #mail-columns-provider-help').count(),0);
  await page.setViewportSize({width:1440,height:900});
  await page.evaluate(()=>showFeatures());
  const columnHelp=page.locator('.feature-card').filter({has:page.getByRole('heading',{name:'Mail columns and sorting',exact:true})});
  assert.match(await columnHelp.textContent(),/Show draft recipients/);
  assert.match(await columnHelp.textContent(),/Date shows the time for today/);
  assert.match(await columnHelp.textContent(),/Date, Recipient, Sender and Subject headers sort/);
  assert.match(await columnHelp.textContent(),/Obsolete Time entries are ignored/);
  const replyHelp=page.locator('.feature-card').filter({has:page.getByRole('heading',{name:'Reply / forward indicators',exact:true})});
  await replyHelp.scrollIntoViewIfNeeded();
  assert.match(await replyHelp.textContent(),/verified original Gmail identity even when its Message-ID is missing/);
  assert.match(await replyHelp.textContent(),/at most two already cached, uninspected Sent reply candidates per pass/);
  assert.match(await replyHelp.textContent(),/Completed MIME checks survive restart/);
  assert.match(await replyHelp.textContent(),/Outlook OAuth, Yahoo app-password and other IMAP accounts/);
  assert.match(await replyHelp.textContent(),/at most two identities per ordinary folder sync after five minutes/);
  assert.match(await replyHelp.textContent(),/flag errors never resubmit mail/);
  await page.screenshot({path:path.join(output,'reply-features.png')});
  await page.setViewportSize({width:860,height:700});await replyHelp.scrollIntoViewIfNeeded();
  await page.screenshot({path:path.join(output,'reply-features-narrow.png')});
  assert.deepEqual(errors,[]);
  console.log('browser-ok: five columns, Star show/hide and saved order migration, keyboard visibility/reorder and restart persistence, full-timestamp sort, DST/timezone and date/time preferences, subject-prefix provider icons, real renderer sorting, aligned columns, narrow scroll, compact/comfortable layouts and current Gmail/IMAP Reply Features/help');
 } finally {await browser.close();server.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
