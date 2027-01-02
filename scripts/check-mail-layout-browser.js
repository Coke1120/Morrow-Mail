// Synthetic renderer/browser verification. Install Playwright and axe outside the checkout if desired.
const { chromium } = require(process.env.MORROW_PLAYWRIGHT_MODULE || 'playwright');
const fs=require('fs'),http=require('http'),path=require('path'),assert=require('assert/strict');
const root=path.join(__dirname,'..'),output=process.env.MORROW_UI_OUTPUT||path.join(require('os').tmpdir(),'morrow-mail-layout');
(async()=>{
 const server=http.createServer((req,res)=>{
  if(req.url==='/favicon.ico'){res.writeHead(204).end();return}
  if(req.url==='/axe.js'){res.setHeader('Content-Type','text/javascript');return res.end(fs.readFileSync(require.resolve(process.env.MORROW_AXE_MODULE||'axe-core/axe.min.js')))}
  const target=path.join(root,decodeURI(req.url.split('?')[0]));if(!target.startsWith(root+path.sep)){res.writeHead(403).end();return}
  try{let data=fs.readFileSync(target);if(target.endsWith('/renderer/app.js'))data=data.toString().replace(/boot\(\)\.catch\([^\n]+\);\s*$/,'');res.setHeader('Content-Type',target.endsWith('.js')?'text/javascript':target.endsWith('.css')?'text/css':target.endsWith('.svg')?'image/svg+xml':target.endsWith('.png')?'image/png':'text/html');res.end(data)}catch{res.writeHead(404).end()}
 });
 await new Promise(r=>server.listen(0,'127.0.0.1',r));
 const browser=await chromium.launch({executablePath:process.env.MORROW_CHROMIUM||'/usr/bin/chromium',headless:true,args:['--no-sandbox']});
 try{
  const page=await browser.newPage({viewport:{width:1440,height:960},hasTouch:true}),errors=[];page.on('pageerror',e=>errors.push(e.message));
  page.on('console',message=>{if(['error','warning'].includes(message.type()))errors.push(message.type()+': '+message.text())});
  await page.addInitScript(()=>{window.popouts=[];window.morrow={on(){},openReaderWindow:async seed=>{window.popouts.push(seed)},invoke:async(channel,value)=>{
   if(channel==='morrow:configGetMailColumnOrder')return JSON.parse(localStorage.getItem('synthetic.columns')||'null');
   if(channel==='morrow:configSetMailColumnOrder'){localStorage.setItem('synthetic.columns',JSON.stringify(value));return value}
   if(channel==='morrow:configGetMailHiddenColumns')return JSON.parse(localStorage.getItem('synthetic.hidden')||'null');
   if(channel==='morrow:configSetMailHiddenColumns'){localStorage.setItem('synthetic.hidden',JSON.stringify(value));return value}
   if(channel==='morrow:configGetMailView')return JSON.parse(localStorage.getItem('synthetic.view')||'null');
   if(channel==='morrow:configSetMailView'){localStorage.setItem('synthetic.view',JSON.stringify(value));return value}return null;
  }}});
  const url=`http://127.0.0.1:${server.address().port}/renderer/index.html`;
  async function initialize(){await page.evaluate(async()=>{
   document.documentElement.style.setProperty('--list','760px');document.documentElement.style.setProperty('--folders','220px');setNavCollapsed(true);
   state.view='mail';state.accountId='a';state.folderId='INBOX';state.listSyncDone=true;document.documentElement.dataset.view='mail';
   globalThis.fixtureRows=Array.from({length:450},(_,n)=>({id:'row-'+n,accountId:n%2?'b':'a',folderId:n%5?'INBOX':'Archive',subject:'Project '+String(n).padStart(3,'0'),from:`Sender ${n}@fixture.invalid`,to:[`team${n%7}@fixture.invalid`],date:new Date(1793577600000-n*3600000).toISOString(),unread:n%3===0,isStarred:n%4===0,snippet:'Synthetic mail for UI verification.',threadId:'thread-'+n}));
   globalThis.publishFixtureAccounts=()=>{
    state.accounts=['a','b'].map(id=>({id,email:id+'@fixture.invalid',name:'Synthetic '+id,platform:'imap',imapSmtpProfile:'custom',folders:{primary:[
     {id:'INBOX',name:'Inbox',wellKnownName:'inbox',unreadCount:fixtureRows.filter(r=>r.accountId===id&&r.folderId==='INBOX'&&r.unread).length},
     {id:'__morrow_starred__',name:'Starred',wellKnownName:'starred',type:'virtual',view:{flagged:true},totalCount:fixtureRows.filter(r=>r.accountId===id&&r.isStarred).length},
     {id:'__morrow_unread__',name:'Unread',wellKnownName:'unread',type:'virtual',view:{unread:true},totalCount:fixtureRows.filter(r=>r.accountId===id&&r.unread).length}],more:[{id:'Archive',name:'Archive'}]}}));
   };publishFixtureAccounts();globalThis.requests=[];
   call=async(channel,p={})=>{
    requests.push({channel,params:p});
    if(channel==='mail:openEmail')return {email:{...fixtureRows.find(row=>row.id===p.emailId),unread:false,textBody:'Synthetic message body for preview layout verification. No real mailbox data.'},threadMessages:[]};
    if(channel==='mail:searchLocal')return fixtureRows.filter(row=>(!p.accountId||row.accountId===p.accountId)&&row.subject.includes(p.query)).slice(0,p.limit||100);
    if(channel==='mail:listAccounts'){publishFixtureAccounts();return state.accounts}
    if(channel==='mail:toggleStar'||channel==='mail:markRead'){
     const row=fixtureRows.find(r=>r.id===p.emailId&&r.accountId===p.accountId);if(!row)throw new Error('Wrong mailbox');
     if(channel==='mail:toggleStar')row.isStarred=p.isStarred;else row.unread=!p.isRead;
     publishFixtureAccounts();queueMicrotask(()=>onAccountsUpdated({accounts:state.accounts}));return {outcomes:[{id:row.id,status:'completed'}]};
    }
    if(channel==='mail:listFromCache'){
     let rows=fixtureRows.filter(r=>p.aggregateView==='starred'?r.isStarred:p.aggregateView==='unread'?r.unread:p.accountId?r.accountId===p.accountId&&r.folderId===p.folderId:r.folderId==='INBOX');
     const key=r=>p.sortBy==='subject'?r.subject:p.sortBy==='sender'?r.from:p.sortBy==='recipient'?r.to[0]:r.date;
     rows.sort((a,b)=>(key(a)<key(b)?-1:key(a)>key(b)?1:a.id.localeCompare(b.id))*(p.sortDirection==='asc'?1:-1));
     return {emails:rows.slice(p.offset||0,(p.offset||0)+(p.limit||200)),total:rows.length,initialSyncDone:true};
    }return [];
   };
   offerChangelog=async()=>{};refreshMailVacation=()=>{document.getElementById("mail-ooo").hidden=true};await loadMailColumnOrder();await loadMailView();wireMailColumns();wireMailView();wireSplits();renderAccounts();await loadList(false,0);document.getElementById('mail-ooo').hidden=true;
  })}
  await page.goto(url);await initialize();
  await page.evaluate(()=>changeMailColumnVisibility('recipient',false));
  await page.locator('[data-sort-key="sender"] button').focus();await page.keyboard.press('Alt+ArrowRight');
  assert.deepEqual(await page.evaluate(()=>mailColumnOrder()),['star','date','recipient','subject','sender']);
  await page.keyboard.press('Alt+ArrowLeft');
  await page.evaluate(()=>changeMailColumnVisibility('recipient',true));
  assert.deepEqual(await page.evaluate(()=>mailColumnOrder()),['star','date','recipient','sender','subject']);
  const outerCorners=await verifyOuterMailCardCorners(page);
  const folderChips=await verifyFolderChipAlignment(page);
  console.log(JSON.stringify({folderChips}));
  await page.reload();await initialize();
  await page.locator('[data-sort-key="star"] button').dragTo(page.locator('[data-sort-key="subject"]'),{targetPosition:{x:150,y:12}});
  await page.waitForFunction(()=>mailColumnOrder()[0]!=='star');
  const dragged=await page.evaluate(()=>mailColumnOrder());assert.equal(dragged.length,5);
  assert.equal(await page.evaluate(()=>state.listSort.sortBy),'date');
  await page.waitForTimeout(350);await page.locator('[data-sort-key="subject"] button').click();
  await page.waitForFunction(()=>state.listSort.sortBy==='subject');assert.deepEqual(await page.evaluate(()=>mailColumnOrder()),dragged);
  await page.reload();await initialize();assert.deepEqual(await page.evaluate(()=>mailColumnOrder()),dragged);
  const beforeKeyboard=await page.evaluate(()=>mailColumnOrder());await page.locator(`[data-sort-key="${beforeKeyboard[1]}"] button`).press('Alt+ArrowLeft');assert.equal(await page.evaluate(()=>mailColumnOrder()[0]),beforeKeyboard[1]);
  assert.equal(await page.locator('#mail-columns, #mail-columns-open').count(),0);
  await page.locator('[data-sort-key="subject"] button').click({button:'right'});await page.locator('#mail-column-menu').waitFor();
  await page.addScriptTag({url:'/axe.js'});
  const violations=await page.evaluate(async()=> (await axe.run(document.getElementById('mail-column-menu'),{runOnly:{type:'tag',values:['wcag2a','wcag2aa']}})).violations.map(v=>v.id));assert.deepEqual(violations,[]);
  await page.getByRole('menuitem',{name:'Reset column order',exact:true}).click();assert.deepEqual(await page.evaluate(()=>mailColumnOrder()),['star','date','recipient','sender','subject']);
  await page.locator('#mail-column-menu').waitFor({state:'hidden'});
  await page.locator('[data-sort-key="date"] button').press('Alt+ArrowLeft');assert.equal(await page.evaluate(()=>mailColumnOrder()[0]),'date');
  const align=await page.evaluate(()=>({head:[...document.querySelectorAll('.mail-list-columns [role="columnheader"]')].map(n=>n.getBoundingClientRect().x),row:[...document.querySelector('.row-main').children].slice(0,5).map(n=>n.getBoundingClientRect().x)}));assert.ok(align.head.every((x,i)=>Math.abs(x-align.row[i])<2),JSON.stringify(align));
  assert.equal(await page.locator('.all-account-inbox .count').count(),1);
  const expectedInboxUnread=await page.evaluate(()=>aggregateFlagCount('inbox'));
  assert.ok(expectedInboxUnread>0);
  assert.equal(await page.locator('.all-account-inbox .count').isVisible(),true);
  assert.equal(Number(await page.locator('.all-account-inbox .count').textContent()),expectedInboxUnread);
  assert.equal(await page.evaluate(()=>{const saved=state.accounts;state.accounts=[];try{const row=allAccountInboxRow();const badge=row.querySelector('.count');return Boolean(badge&&badge.hidden&&badge.textContent==='')}finally{state.accounts=saved}}),true);
  assert.ok(await page.locator('button.folder[data-account-id="a"] .count').count()>0);
  await page.locator('.all-starred').click();await page.waitForFunction(()=>state.allInboxStarredOnly&&state.emails.every(r=>r.isStarred));
  const stars=await page.evaluate(()=>state.listTotal);await page.evaluate(()=>toggleStar(state.emails[0]));await page.waitForFunction(n=>state.listTotal===n-1,stars);
  await page.locator('.all-unread').click();await page.waitForFunction(()=>state.allInboxUnreadOnly&&state.emails.every(r=>r.unread));
  const unread=await page.evaluate(()=>state.listTotal);await page.evaluate(()=>setRead(state.emails[0],true));await page.waitForFunction(n=>state.listTotal===n-1,unread);
  assert.equal(Number(await page.locator('.all-unread .count').textContent()),unread-1);
  assert.equal(await page.locator('.all-unread').getAttribute('aria-current'),'true');assert.equal(await page.locator('.all-inbox').getAttribute('aria-current'),null);
  fs.mkdirSync(output,{recursive:true});await page.mouse.move(1400,920);await page.screenshot({path:path.join(output,'wide.png')});
  await page.setViewportSize({width:900,height:700});await page.evaluate(()=>document.documentElement.style.setProperty('--list','360px'));await page.screenshot({path:path.join(output,'narrow.png')});
  assert.ok(await page.evaluate(()=>{const n=document.getElementById('message-list');return n.scrollWidth>n.clientWidth}));
  await verifyReadingLayouts(page);
  await page.reload();await initialize();assert.equal(await page.evaluate(()=>state.prefs.mailView.layout),'window');
  const columns=await verifyColumnControls(page,initialize);
  const notificationRoute=await page.evaluate(async()=>{
    await saveMailView({layout:'window',listHeight:320});notificationShellReady=true;
    const original=call,beforeReaders=popouts.length,beforeOpens=requests.filter(row=>row.channel==='mail:openEmail'||row.channel==='mail:markRead').length;
    call=async(channel,payload)=>channel==='mail:takeNotificationTarget'?{accountId:'b',folderId:'INBOX',messageId:'row-1'}:original(channel,payload);
    try {await onMailNotificationClick()} finally {call=original}
    return {newReaders:popouts.length-beforeReaders,target:popouts.at(-1),previewReads:requests.filter(row=>row.channel==='mail:openEmail'||row.channel==='mail:markRead').length-beforeOpens};
  });
  assert.deepEqual(notificationRoute,{newReaders:1,target:{accountId:'b',messageId:'row-1'},previewReads:0});
  assert.equal(await page.locator('#reader').isVisible(),false);
  const dateStarChips = await verifyDateStarChips(page);
  const compactHeader = await verifyCompactShellHeader(page, initialize);
  const fetchDropdownAndMotion = await verifyFetchDropdownAndMotion(page, initialize);
  const stickyReader = await verifyStickyReaderActions(page, initialize);
  await page.evaluate(()=>showFeatures());assert.match(await page.locator('#features-catalog').textContent(),/Drag headers to reorder columns independently of sorting/);
  assert.match(await page.locator('#features-catalog').textContent(),/View, beside Search mail in the message list toolbar/);
  assert.match(await page.locator('#features-catalog').textContent(),/stays pinned at the top while scrolling/);
  assert.deepEqual(errors,[]);console.log(JSON.stringify({result:'passed',url,title:await page.title(),checks:'drag, sort, reload persistence, keyboard/dialog/reset, aligned cells, aggregate flags and live counts, shared mailbox chips, whole All Mail card top corners with negative control, right/bottom/window layouts, splitter keyboard and pointer, selection/search/scroll retention, double-click and keyboard popout, narrow/mobile/light/dark/reduced-motion, rendered Features, status flags, visibility menu/restart, Sync stacking with negative control, hidden-column keyboard order, visible notification popout, compact shell header & alignment, fetch dropdown vs view button stacking & mutual exclusion, button/fetching/reduced-motion animation, sticky reader actions + find + popout + horizontal scroll, axe',outerCorners,columns,dateStarChips,compactHeader,fetchDropdownAndMotion,stickyReader,output}));
 }finally{await browser.close();server.close()}
})().catch(e=>{console.error(e);process.exitCode=1});

async function verifyFolderChipAlignment(page) {
 const geometry=[];
 await page.evaluate(()=>{
  state.query='';state.searchAccountId='';state.allInbox=false;state.outbox=false;
  state.allInboxUnreadOnly=false;state.allInboxStarredOnly=false;state.accountId='a';
  state.prefs.chips=true;state.email=null;state.thread=[];state.selectedIds=[];state.selectionAnchor='';
  state.emails=fixtureRows.filter(row=>row.accountId==='a').slice(0,20);state.listTotal=20;
  globalThis.chipFixtureFolders=[
   {id:'All Mail',name:'All Mail',wellKnownName:'all',chip:false},
   {id:'INBOX',name:'Inbox',wellKnownName:'inbox',chip:true},
   {id:'Sent',name:'Sent',wellKnownName:'sentitems',chip:true},
   {id:'Drafts',name:'Drafts',wellKnownName:'drafts',chip:true},
   {id:'Unread',name:'Unread',wellKnownName:'unread',chip:true,view:{unread:true},type:'virtual'},
  ];
  state.accounts[0].folders={primary:chipFixtureFolders,more:[]};
 });
 fs.mkdirSync(output,{recursive:true});
 await page.mouse.move(0,0);
 for(const theme of ['light','dark'])for(const width of [1440,900,440]){
  await page.setViewportSize({width,height:960});
  await page.emulateMedia({reducedMotion:'reduce'});
  let firstLeft;
  for(const folderId of ['INBOX','Sent','All Mail']){
   await page.evaluate(({theme,folderId})=>{applyShellTheme(document.documentElement,theme,'#193C34');state.folderId=folderId;renderAccounts();renderList();},{theme,folderId});
   const row=await folderChipBounds(page);
   geometry.push({theme,width,folderId,...row});
   await page.screenshot({path:path.join(output,`folder-chips-${theme}-${width}-${folderId.replace(/\W+/g,'-').toLowerCase()}.png`)});
   if(firstLeft===undefined)firstLeft=row.buttons[0].left;
   assert.ok(Math.abs(row.buttons[0].left-firstLeft)<1,`${theme}/${width}/${folderId}: first chip must align with Inbox (${JSON.stringify(row)})`);
   assert.ok(row.buttons.every(button=>button.left>=row.hostLeft&&button.right<=row.hostRight),`${theme}/${width}/${folderId}: chips stay inside the list`);
   if(folderId==='All Mail')assert.ok(row.buttons[0].top>=row.titleBottom, 'a visible All Mail title gets its own row');
  }
 }
 await page.setViewportSize({width:900,height:960});
 await page.evaluate(()=>{
  state.accounts[0].folders.primary=[...chipFixtureFolders,
   ...[['Starred','starred'],['Trash','deleteditems'],['Junk','junkemail'],['Archived','archive'],['Important','important']].map(([id,wellKnownName])=>({id,name:id,wellKnownName,chip:true}))];
  renderList();
 });
 const wrapped=await folderChipBounds(page);
 assert.ok(new Set(wrapped.buttons.map(button=>button.top)).size>1,'long chip lists wrap');
 assert.ok(wrapped.buttons.every(button=>button.left>=wrapped.hostLeft&&button.right<=wrapped.hostRight),'wrapped chips stay inside the list');
 assert.ok(wrapped.buttons.every(button=>button.right<=wrapped.syncLeft),'wrapped chips do not overlap Sync');
 await page.locator('#list-chips button').first().focus();
 for(let index=0;index<wrapped.buttons.length;index++){
  assert.equal(await page.locator('#list-chips button').nth(index).evaluate(node=>node===document.activeElement),true,'Tab follows the visible chip order');
  await page.keyboard.press('Tab');
 }
 assert.equal(await page.evaluate(()=>document.activeElement.id),'refresh','Tab reaches Sync after the chips');
 await page.evaluate(()=>{
  globalThis.chipChoices=[];
  selectFolder=async(accountId,folderId)=>{chipChoices.push({accountId,folderId});state.folderId=folderId;renderList()};
  document.addEventListener('keydown',onShellKey);
 });
 await page.locator('#list-chips button').filter({hasText:/^Sent$/}).focus();await page.keyboard.press('Enter');
 await page.locator('#list-chips button').filter({hasText:/^Drafts$/}).focus();await page.keyboard.press('Space');
 assert.deepEqual(await page.evaluate(()=>chipChoices),[{accountId:'a',folderId:'Sent'},{accountId:'a',folderId:'Drafts'}]);
 await page.evaluate(()=>{state.prefs.chips=false;renderList()});
 assert.equal(await page.locator('#list-chips').isVisible(),false);
 const noChips=await page.evaluate(()=>{const title=document.getElementById('list-title').getBoundingClientRect(),sync=document.getElementById('refresh').getBoundingClientRect();return Math.abs((title.top+title.bottom)-(sync.top+sync.bottom))/2});
 assert.ok(noChips<2,'hiding chips keeps the title and Sync on one row');
 await page.evaluate(()=>showFeatures());
 assert.match(await page.locator('#features-catalog').textContent(),/Folder chips stay left aligned below a visible title/);
 fs.writeFileSync(path.join(output,'folder-chip-geometry.json'),JSON.stringify({geometry,wrapped},null,2));
 await page.setViewportSize({width:1440,height:960});
 await page.emulateMedia({reducedMotion:'no-preference'});
 return {comparisons:geometry.length,wrappedRows:new Set(wrapped.buttons.map(button=>button.top)).size,keyboard:'Tab, Enter, Space and Sync passed',output};
}

async function folderChipBounds(page) {
 return page.evaluate(()=>{
  const host=document.getElementById('messages').getBoundingClientRect(),title=document.getElementById('list-title').getBoundingClientRect(),sync=document.getElementById('refresh').getBoundingClientRect();
  return {hostLeft:host.left,hostRight:host.right,titleBottom:title.bottom,syncLeft:sync.left,
   buttons:[...document.querySelectorAll('#list-chips button')].map(node=>{const r=node.getBoundingClientRect();return {text:node.textContent,left:r.left,right:r.right,top:r.top}})};
 });
}

async function verifyOuterMailCardCorners(page) {
 await page.setViewportSize({width:1440,height:960});
 await page.evaluate(()=>{
  applyShellTheme(document.documentElement,'light','#193C34');
  state.allInbox=false;state.allInboxUnreadOnly=false;state.allInboxStarredOnly=false;
  state.query='';state.searchAccountId='';state.accountId='a';state.folderId='All Mail';
  state.email=null;state.thread=[];state.selectedIds=[];state.selectionAnchor='';state.prefs.chips=false;
  state.accounts[0].folders.primary.unshift({id:'All Mail',name:'All Mail',wellKnownName:'all'});
  state.emails=fixtureRows.filter(row=>row.accountId==='a').slice(0,200).map(row=>({...row,folderId:'All Mail'}));
  state.listTotal=225;state.listOffset=0;document.getElementById('list-filter').value='';
  renderAccounts();renderList();renderReader(false);
 });
 assert.equal(await page.locator('#list-title').textContent(),'All Mail');
 const measure=()=>page.evaluate(()=>{
  const card=document.getElementById('messages'),toolbar=document.getElementById('list-head'),reader=document.getElementById('reader');
  const c=card.getBoundingClientRect(),t=toolbar.getBoundingClientRect(),r=reader.getBoundingClientRect(),columns=document.querySelector('.mail-list-columns').getBoundingClientRect();
  const inside=(x,y)=>!!document.elementFromPoint(x,y)?.closest('#messages');
  return {cardTop:c.y,toolbarTop:t.y,toolbarBottom:t.bottom,columnHeaderTop:columns.y,readerTop:r.y,
   toolbarRadii:[getComputedStyle(toolbar).borderTopLeftRadius,getComputedStyle(toolbar).borderTopRightRadius],
   readerRadii:[getComputedStyle(reader).borderTopLeftRadius,getComputedStyle(reader).borderTopRightRadius],
   leftCornerInsideCard:inside(c.x+2,c.y+2),rightCornerInsideCard:inside(c.right-2,c.y+2),
   topCenterInsideCard:inside(c.x+c.width/2,c.y+2)};
 });
 // The negative control removes only the title/filter toolbar's outer radii.
 // It reproduces the parent's observed square card, without changing the table header.
 await page.locator('#list-head').evaluate(node=>{node.style.borderTopLeftRadius='0';node.style.borderTopRightRadius='0'});
 const before=await measure();
 assert.equal(before.toolbarTop,before.cardTop);assert.ok(before.toolbarBottom<=before.columnHeaderTop+1);
 assert.equal(before.cardTop,before.readerTop);assert.ok(before.columnHeaderTop>before.cardTop+50);
 assert.equal(before.leftCornerInsideCard,true);assert.equal(before.rightCornerInsideCard,true);
 fs.mkdirSync(output,{recursive:true});await page.mouse.move(1400,940);
 await page.screenshot({path:path.join(output,'all-mail-outer-corners-before.png')});
 await page.locator('#list-head').evaluate(node=>{node.style.removeProperty('border-top-left-radius');node.style.removeProperty('border-top-right-radius')});
 const after=await measure();
 assert.deepEqual(after.toolbarRadii,after.readerRadii);
 assert.equal(after.leftCornerInsideCard,false);assert.equal(after.rightCornerInsideCard,false);assert.equal(after.topCenterInsideCard,true);
 assert.equal(after.toolbarTop,after.cardTop);assert.equal(after.columnHeaderTop,before.columnHeaderTop);
 await page.screenshot({path:path.join(output,'all-mail-outer-corners-after.png')});
 return {before,after};
}

async function verifyReadingLayouts(page) {
 const choose=async name=>{await page.locator('#mail-view-open').click();await page.getByRole('menuitemradio',{name,exact:true}).click()};
 const dimensions=()=>page.evaluate(()=>{
  const rect=id=>{const b=document.getElementById(id).getBoundingClientRect();return {x:b.x,y:b.y,right:b.right,bottom:b.bottom,width:b.width,height:b.height}};
  return {messages:rect('messages'),reader:rect('reader'),shell:rect('shell')};
 });
 await page.setViewportSize({width:1440,height:960});
 await page.evaluate(()=>{document.documentElement.style.setProperty('--list','740px');state.query='Project';state.searchAccountId='b';document.getElementById('search-query').value='Project';return loadList(false,0)});
 await page.locator('button.message').first().click();await page.waitForFunction(()=>!!state.email);
 await page.locator('.row-check').first().click();
 const snapshot=()=>page.evaluate(()=>JSON.stringify([state.query,state.searchAccountId,state.selectedIds,state.selectionAnchor,state.listSort,mailColumnOrder()]));
 const before=await snapshot();
 await page.evaluate(()=>{document.getElementById('message-list').scrollLeft=60;document.getElementById('message-list').scrollTop=220});
 const scrolling=await page.locator('#message-list').evaluate(node=>({left:node.scrollLeft,top:node.scrollTop}));
 for(const theme of ['light','dark']){
  await page.evaluate(theme=>applyShellTheme(document.documentElement,theme,'#193C34'),theme);
  for(const [layout,label] of [['right','Right preview'],['bottom','Bottom preview'],['window','Separate window']]){
   await choose(label);assert.equal(await page.locator('#shell').getAttribute('data-mail-layout'),layout);assert.equal(await snapshot(),before);
   const d=await dimensions();
   if(layout==='right')assert.ok(d.reader.x>=d.messages.right,JSON.stringify(d));
   if(layout==='bottom')assert.ok(d.reader.y>=d.messages.bottom&&Math.abs(d.reader.width-d.messages.width)<2,JSON.stringify(d));
   if(layout==='window')assert.equal(await page.locator('#reader').isVisible(),false);
   assert.ok(await page.evaluate(()=>{const b=document.getElementById('messages').getBoundingClientRect();return !document.elementFromPoint(b.x+1,b.y+1)?.closest('#messages')}),'table chrome must follow the rounded card');
   await page.mouse.move(1400,940);await page.screenshot({path:path.join(output,`${layout}-${theme}.png`)});
   await page.locator('#mail-view-open').press('ArrowDown');
   await page.waitForFunction(()=>{const menu=document.getElementById('mail-view-menu');if(!menu||menu.hidden||menu.dataset.motion)return false;const anims=typeof menu.getAnimations==='function'?menu.getAnimations({subtree:true}):[];return anims.every(anim=>anim.playState!=='running')&&parseFloat(getComputedStyle(menu).opacity)>=1});
   const violations=await page.evaluate(async()=> (await axe.run({include:[['#mail-view-control'],['.split']]},{runOnly:{type:'tag',values:['wcag2a','wcag2aa']}})).violations.map(v=>v.id));assert.deepEqual(violations,[]);
   if(theme==='light'&&layout==='right')await page.screenshot({path:path.join(output,'view-menu.png')});
   await page.keyboard.press('Escape');assert.equal(await page.locator('#mail-view-open').evaluate(node=>node===document.activeElement),true);
  }
 }
 await choose('Right preview');
 assert.deepEqual(await page.locator('#message-list').evaluate(node=>({left:node.scrollLeft,top:node.scrollTop})),scrolling);
 await choose('Bottom preview');
 const handle=page.locator('[data-split="messages"]'),height=(await dimensions()).messages.height;
 await handle.press('ArrowDown');assert.ok((await dimensions()).messages.height>height);
 const box=await handle.boundingBox();await page.mouse.move(box.x+box.width/2,box.y+box.height/2);await page.mouse.down();await page.mouse.move(box.x+box.width/2,box.y+box.height/2+30);await page.mouse.up();
 assert.ok((await dimensions()).messages.height>height+24);
 await page.locator('#search-scope > summary').click();
 await handle.press('ArrowUp');
 await page.evaluate(()=>setPane('messages',200));
 assert.ok(await page.evaluate(()=>{
  const list=document.getElementById('message-list').getBoundingClientRect(),messages=document.getElementById('messages').getBoundingClientRect();
  return list.height>=96&&list.bottom<=messages.bottom+1;
 }),'expanded controls must leave a usable list inside the card');
 await page.screenshot({path:path.join(output,'bottom-expanded-search.png')});
 await page.locator('#search-scope > summary').click();
 const rightWidth=await page.evaluate(()=>state.prefs.layout.list);assert.equal(rightWidth,360);
 await choose('Separate window');
 const row=page.locator('button.message').first();await row.scrollIntoViewIfNeeded();
 const seed=await row.evaluate(node=>({accountId:node.closest('.message-row').dataset.accountId,messageId:node.closest('.message-row').dataset.emailId}));
 const reads=await page.evaluate(()=>requests.filter(r=>r.channel==='mail:openEmail'||r.channel==='mail:markRead').length);
 await row.click();assert.equal(await page.evaluate(()=>popouts.length),0);assert.equal(await page.evaluate(()=>requests.filter(r=>r.channel==='mail:openEmail'||r.channel==='mail:markRead').length),reads);
 await row.dblclick();assert.deepEqual(await page.evaluate(()=>popouts),[seed]);
 await row.press('Enter');assert.deepEqual(await page.evaluate(()=>popouts),[seed,seed]);
 await row.dblclick({modifiers:['Control']});assert.equal(await page.evaluate(()=>popouts.length),2);
 for(const viewport of [{width:900,height:700},{width:640,height:800},{width:390,height:844}]){
  await page.setViewportSize(viewport);
  for(const [layout,label] of [['right','Right preview'],['bottom','Bottom preview'],['window','Separate window']]){
   await choose(label);const d=await dimensions();assert.ok(d.messages.x>=0&&d.messages.right<=viewport.width,JSON.stringify({viewport,d}));
   if(viewport.width<=800&&layout!=='window')assert.ok(d.reader.y>=d.messages.bottom,JSON.stringify(d));
   const button=await page.locator('#mail-view-open').boundingBox();assert.ok(button.x>=0&&button.x+button.width<=viewport.width);
   assert.ok(await page.locator(viewport.width<=800?'#messages':'#message-list').evaluate(node=>node.scrollHeight>node.clientHeight));
   if(viewport.width<=800){
    const scrolledAway=await page.evaluate(()=>{
     const m=document.getElementById('messages'),h=document.getElementById('list-head'),prev=m.scrollTop;
     m.scrollTop=Math.ceil(h.getBoundingClientRect().height);
     const away=m.scrollTop>0&&h.getBoundingClientRect().bottom<=m.getBoundingClientRect().top+2;
     m.scrollTop=prev;return away;
    });
    assert.equal(scrolledAway,true,JSON.stringify({viewport,layout}));
   }
   if(viewport.width<=900)assert.ok(await page.locator('#message-list').evaluate(node=>node.scrollWidth>node.clientWidth));
   await page.screenshot({path:path.join(output,`${layout}-${viewport.width}.png`)});
  }
 }
 await page.emulateMedia({reducedMotion:'reduce'});await choose('Bottom preview');await choose('Separate window');
}


async function verifyColumnControls(page, initialize) {
 await page.setViewportSize({width:1440,height:960});
 await page.evaluate(()=>{
  state.allInbox=false;state.allInboxUnreadOnly=false;state.allInboxStarredOnly=false;state.query='';state.outbox=false;
  state.prefs.mailView={layout:'right',listHeight:320};applyMailView();
  state.emails=fixtureRows.slice(0,20).map((row,index)=>({...row,replied:index%4===0||index%4===2,forwarded:index%4===1||index%4===2}));
  state.emails[3].replied=null;state.emails[3].forwarded=null;state.listSort={sortBy:'sender',sortDirection:'asc'};state.listTotal=20;renderList();paintSyncControl();paintBodySyncStatus();
 });
 assert.equal(await page.locator('[data-mail-column="subject"]').first().locator('.mail-reply-forward [data-state="replied"]').count(),1);
 assert.equal(await page.locator('[data-mail-column="subject"]').nth(3).locator('.mail-reply-forward').isVisible(),false);
 assert.equal(await page.locator('[data-mail-column="status"], [data-sort-key="status"]').count(),0);
 await page.screenshot({path:path.join(output,'provider-status-icons.png')});
 await page.locator('.message-row button.message').first().focus();
 await page.evaluate(()=>{window.statusFocused=document.activeElement;state.emails[0].replied=false;state.emails[0].forwarded=true;renderList()});
 assert.equal(await page.evaluate(()=>document.activeElement===statusFocused),true,'flag refresh preserves the focused row');
 assert.equal(await page.locator('[data-mail-column="subject"]').first().locator('.mail-reply-forward [data-state="forwarded"]').count(),1);
 const originalSort=await page.evaluate(()=>({...state.listSort}));
 assert.equal(await page.locator('[data-sort-key="status"]').count(),0);
 await page.locator('[data-sort-key="subject"] button').click({button:'right'});
 assert.equal(await page.locator('#mail-column-menu').isVisible(),true);
 await page.screenshot({path:path.join(output,'header-menu.png')});
 await page.addScriptTag({url:'/axe.js'});
 const a11y=await page.evaluate(async()=> (await axe.run(document.getElementById('mail-column-menu'),{runOnly:{type:'tag',values:['wcag2a','wcag2aa']}})).violations.map(row=>row.id));assert.deepEqual(a11y,[]);
 await page.getByRole('menuitemcheckbox',{name:'Sender',exact:true}).click();
 assert.equal(await page.locator('[data-sort-key="sender"]').isVisible(),false);assert.equal(await page.locator('[data-mail-column="sender"]').count(),0);
 assert.deepEqual(await page.evaluate(()=>({...state.listSort})),originalSort,'hiding the sorted column keeps sorting');
 await page.keyboard.press('Escape');assert.equal(await page.locator('[data-sort-key="subject"] button').evaluate(node=>node===document.activeElement),true);
 await page.keyboard.press('Shift+F10');await page.keyboard.press('End');
 assert.equal(await page.locator('#mail-column-menu [data-column-action="reset"]').evaluate(node=>node===document.activeElement),true);
 await page.keyboard.press('ArrowUp');await page.keyboard.press('ArrowUp');
 assert.equal(await page.locator('#mail-column-menu [data-column="sender"]').evaluate(node=>node===document.activeElement),true);
 assert.equal(await page.locator('#mail-column-menu [data-column="status"]').count(),0);
 await page.keyboard.press('Home');await page.keyboard.press('ArrowDown');await page.keyboard.press('Space');assert.equal(await page.locator('[data-sort-key="date"]').isVisible(),false);
 await page.keyboard.press('Escape');
 await page.reload();await initialize();
 assert.equal(await page.locator('[data-sort-key="sender"]').isVisible(),false);assert.equal(await page.locator('[data-sort-key="date"]').isVisible(),false);
 await page.locator('[data-sort-key="subject"] button').click({button:'right'});
 assert.equal(await page.locator('#mail-column-menu [data-column="sender"]').getAttribute('aria-checked'),'false');
 const menuGeometry=await page.locator('#mail-column-menu button:not(:disabled)').evaluateAll(buttons=>buttons.map(button=>{const r=button.getBoundingClientRect();return {left:r.left,right:r.right,top:r.top,bottom:r.bottom,height:r.height}}));
 assert.ok(menuGeometry.every(row=>row.height>=36&&row.left>=0&&row.right<=1440),JSON.stringify(menuGeometry));
 await page.screenshot({path:path.join(output,'columns-menu.png')});
 await page.getByRole('menuitem',{name:'Show all columns',exact:true}).click();
 assert.equal(await page.locator('[data-sort-key="sender"]').isVisible(),true);
 assert.equal(await page.locator('[data-sort-key="date"]').isVisible(),true);
 const stacking=[];
 for(const [layout,width,theme,compact] of [['right',1440,'light',true],['bottom',1440,'dark',false],['window',900,'light',true],['right',760,'dark',false]]) {
  await page.setViewportSize({width,height:800});
  await page.evaluate(({layout,theme,compact})=>{
   state.prefs.mailView={layout,listHeight:320};state.prefs.compactList=compact;applyMailView();applyShellTheme(document.documentElement,theme,'#193C34');
   renderList();paintSyncControl();paintBodySyncStatus();
  },{layout,theme,compact});
  await page.locator('#message-list').evaluate(node=>node.scrollTop=180);
  await page.locator('#refresh').hover();
  const topmost=()=>page.evaluate(()=>{
   const tip=document.querySelector('.body-sync-scroll'),r=tip.getBoundingClientRect(),head=document.querySelector('.mail-list-columns').getBoundingClientRect();
   const y=Math.max(r.top,head.top)+Math.min(8,Math.min(r.bottom,head.bottom)-Math.max(r.top,head.top))/2;
   const x=Math.max(r.left,head.left)+12;return {overlap:Math.min(r.bottom,head.bottom)>Math.max(r.top,head.top),tipOnTop:!!document.elementFromPoint(x,y)?.closest('#body-sync')};
  });
  const result=await topmost();assert.equal(result.overlap,true,JSON.stringify({layout,width,result}));assert.equal(result.tipOnTop,true,JSON.stringify({layout,width,result}));
  if(layout==='right'&&width===1440){
   await page.locator('#list-head').evaluate(node=>{node.style.zIndex='3';node.style.position='static'});
   assert.equal((await topmost()).tipOnTop,false,'negative control reproduces sticky headers covering Sync');
   await page.locator('#list-head').evaluate(node=>{node.style.removeProperty('z-index');node.style.removeProperty('position')});
   assert.equal((await topmost()).tipOnTop,true);
  }
  await page.screenshot({path:path.join(output,`sync-${layout}-${width}-${theme}.png`)});
  await page.locator('.body-sync-scroll').focus();assert.equal((await topmost()).tipOnTop,true,'keyboard focus retains the popup');
  await page.evaluate(()=>document.activeElement.blur());await page.mouse.move(1,1);
  // Narrow layouts can scroll this header into view. Let the resulting scroll
  // event finish before opening a menu that intentionally closes on scrolling.
  await page.locator('[data-sort-key="subject"] button').scrollIntoViewIfNeeded();
  await page.evaluate(()=>new Promise(resolve=>requestAnimationFrame(()=>requestAnimationFrame(resolve))));
  await page.locator('[data-sort-key="subject"] button').click({button:'right'});
  const bounds=await page.locator('#mail-column-menu').boundingBox();assert.ok(bounds.x>=0&&bounds.y>=0&&bounds.x+bounds.width<=width);
  await page.keyboard.press('Escape');stacking.push({layout,width,theme,compact,...result});
 }
 await page.setViewportSize({width:900,height:700});
 await page.locator('[data-sort-key="subject"] button').scrollIntoViewIfNeeded();
 await page.evaluate(()=>new Promise(resolve=>requestAnimationFrame(()=>requestAnimationFrame(resolve))));
 await page.locator('[data-sort-key="subject"] button').click({button:'right'});
 for(const key of ['star','date','recipient','sender'])await page.locator(`#mail-column-menu [data-column="${key}"]`).tap();
 await page.keyboard.press('Escape');
 assert.equal(await page.locator('.mail-list-columns [role="columnheader"]:visible').count(),1);
 const overflow=await page.locator('#message-list').evaluate(node=>node.scrollWidth>node.clientWidth);assert.equal(overflow,false,'hiding columns reduces the grid minimum width');
 await page.screenshot({path:path.join(output,'subject-only-narrow.png')});
 await page.locator('[data-sort-key="subject"] button').scrollIntoViewIfNeeded();
 await page.evaluate(()=>new Promise(resolve=>requestAnimationFrame(()=>requestAnimationFrame(resolve))));
 await page.locator('[data-sort-key="subject"] button').click({button:'right'});await page.getByRole('menuitem',{name:'Show all columns',exact:true}).click();
 await page.setViewportSize({width:1440,height:900});
 await page.evaluate(()=>{
  state.allInbox=true;state.outbox=true;state.prefs.mailView={layout:'window',listHeight:320};state.prefs.compactList=true;
  state.outboxRows=[{id:'outbox-a',accountId:'a',outbox:true,status:'pending',to:'"Team, West" <west@fixture.invalid>, second@fixture.invalid',fromAddress:'a@fixture.invalid',subject:'Multiple recipients',sendAt:'2099-01-01T00:00:00Z'},
   {id:'outbox-b',accountId:'b',outbox:true,status:'pending',to:'b-recipient@fixture.invalid',fromAddress:'b@fixture.invalid',subject:'Second account',sendAt:'2099-01-01T00:00:01Z'},
   {id:'outbox-empty',accountId:'b',outbox:true,status:'pending',to:'',bcc:'hidden@fixture.invalid',fromAddress:'b@fixture.invalid',subject:'BCC only',sendAt:'2099-01-01T00:00:02Z'}];
  state.outboxCount=3;state.emails=outboxEmails(state.outboxRows);state.listTotal=3;renderList();
 });
 assert.deepEqual(await page.locator('[data-mail-column="recipient"]').allTextContents(),['"Team, West" <west@fixture.invalid>, second@fixture.invalid','b-recipient@fixture.invalid','(no recipient)']);
 await page.mouse.move(1,1);await page.screenshot({path:path.join(output,'outbox-recipients.png')});
 const disabledHeader=await page.locator('[data-sort-key="recipient"] button').boundingBox();
 await page.mouse.click(disabledHeader.x+12,disabledHeader.y+12,{button:'right'});
 assert.equal(await page.locator('#mail-column-menu').isVisible(),true,'Outbox disabled sorting header still offers column choices');await page.keyboard.press('Escape');
 return {stacking,menuAxeViolations:a11y,menuGeometry,subjectOnlyOverflow:overflow,outboxRecipients:'formatted multi-account To and empty To passed'};
}


async function verifyDateStarChips(page) {
 await page.setViewportSize({width:1440,height:960});
 await page.evaluate(async () => {
   await saveMailView({layout:'window',listHeight:320});
   await changeMailColumnVisibility('star',true);
   state.prefs.chips=true;
   document.getElementById('search-query').value='';
   state.query='';
   const today = new Date();
   const yesterday = new Date(today); yesterday.setDate(yesterday.getDate() - 1);
   const folders = {a:{sent:'Sent',drafts:'Drafts'},b:{sent:'Sent Items',drafts:'Work Drafts'}};
   globalThis.viewFixtures = ['a','b'].flatMap(accountId => ['inbox','sent','drafts','unread','starred'].map(view => ({
     id:accountId+'-'+view, accountId, folderId:folders[accountId][view] || 'INBOX', subject:accountId+' '+view,
     from:'Synthetic <owner@fixture.invalid>', to:['recipient@fixture.invalid'], snippet:'Synthetic preview',
     date:(accountId==='a'?today:yesterday).toISOString(), unread:view==='unread', isStarred:view==='starred', view,
   })));
   for (const account of state.accounts) {
     account.folders.primary[0].chip = true;
     for (const [role,id] of Object.entries(folders[account.id])) {
       account.folders.primary.push({id,name:id,wellKnownName:role==='sent'?'sentitems':role,chip:true,totalCount:1});
     }
     account.folders.primary.filter(folder=>folder.type==='virtual').forEach(folder=>{folder.chip=true;folder.totalCount=1});
     account.folders.primary.forEach(folder=>{folder.syncs=false});
   }
   const original = call;
   globalThis.fixtureStarCalls = [];
   call = async (channel,p) => {
     if (channel==='mail:toggleStar') {
       fixtureStarCalls.push(p);
       viewFixtures.find(row=>row.id===p.emailId&&row.accountId===p.accountId).isStarred=p.isStarred;
       return {outcomes:[{id:p.emailId,status:'completed'}]};
     }
     if (channel==='mail:listFromCache') {
       const view=p.aggregateView || (p.folderId==='__morrow_unread__'?'unread':p.folderId==='__morrow_starred__'?'starred':'inbox');
       const virtual=view==='unread'||view==='starred';
       const emails=viewFixtures.filter(row=> (!p.accountId || row.accountId===p.accountId) &&
         (view==='starred'?row.isStarred:view==='unread'?row.unread:
           p.folderId && !virtual?row.folderId===p.folderId:row.view===view));
       return {emails:emails.map(row=>({...row})),total:emails.length,initialSyncDone:true};
     }
     return original(channel,p);
   };
   await selectAllInbox(false);
 });
 const chip = label => page.locator('#list-chips').getByRole('button',{name:label,exact:true});
 const labels = ['Inbox','Sent','Drafts','Unread','Starred'];
 assert.deepEqual(await page.locator('#list-chips button').allTextContents(),labels);
 for (const label of labels) {
   await chip(label).press('Space');
   await page.waitForFunction(label=>!state.listLoading && document.querySelector('#list-chips [aria-current="true"]')?.textContent===label,label);
   assert.equal(await page.evaluate(()=>state.listTotal),2);
   assert.deepEqual(await page.evaluate(()=>state.emails.map(row=>row.accountId)),['a','b']);
   assert.equal(await page.locator('.folder.all-'+label.toLowerCase()).getAttribute('aria-current'),'true');
   if (label!=='Inbox') assert.match(await page.locator('#list-title').textContent(),new RegExp(label+'$'));
 }
 await chip('Inbox').click();
 await page.waitForFunction(()=>!state.listLoading && state.emails[0]?.id==='a-inbox');
 assert.equal(await page.locator('.message-row button button').count(),0);
 const star = page.locator('.message-row').first().locator('.row-star-overlay button');
 const before = await page.evaluate(() => ({selection:[...state.selectedIds],reader:state.email?.id ?? null,windows:popouts.length}));
 for (const theme of ['light','dark']) {
   await page.evaluate(theme=>applyShellTheme(document.documentElement,theme,'#193C34'),theme);
   assert.equal(await star.locator('path').getAttribute('fill'),'none');
   await star.click();
   await page.waitForFunction(()=>!state.busy);
   assert.equal(await star.getAttribute('aria-pressed'),'true');
   assert.equal(await star.locator('path').getAttribute('fill'),'currentColor');
   assert.equal(await star.evaluate(node=>node===document.activeElement),true);
   assert.equal(await page.locator('.message-row .from .star').count(),0);
   await page.screenshot({path:path.join(output,'star-filled-'+theme+'.png')});
   await star.press('Space');
   await page.waitForFunction(()=>!state.busy);
   assert.equal(await star.getAttribute('aria-pressed'),'false');
 }
 assert.deepEqual(await page.evaluate(() => ({selection:[...state.selectedIds],reader:state.email?.id ?? null,windows:popouts.length})),before);
 assert.deepEqual(await page.evaluate(()=>fixtureStarCalls.map(row=>[row.emailId,row.accountId,row.isStarred])),
   [['a-inbox','a',true],['a-inbox','a',false],['a-inbox','a',true],['a-inbox','a',false]]);
 await page.addScriptTag({url:'/axe.js'});
 const violations = await page.evaluate(async()=> (await axe.run({include:[['#list-chips'],['.message-row'],['.mail-list-columns']]},{
   runOnly:{type:'tag',values:['wcag2a','wcag2aa']}
 })).violations.map(row=>({id:row.id,nodes:row.nodes.map(node=>node.target)})));
 assert.deepEqual(violations,[]);
 await page.evaluate(()=>selectFolder('a','INBOX'));
 assert.deepEqual(await page.locator('#list-chips button').allTextContents(),labels);
 for (const label of labels) {
   await chip(label).press('Enter');
   await page.waitForFunction(label=>!state.listLoading && document.querySelector('#list-chips [aria-current="true"]')?.textContent===label,label);
   assert.ok(await page.evaluate(()=>state.emails.length && state.emails.every(row=>row.accountId==='a')),label);
 }
 return {aggregate:labels,account:labels,stars:'mouse and keyboard preserve focus and selection',axe:violations};
}

async function verifyCompactShellHeader(page, initialize) {
 await page.reload();
 await initialize();
 await page.evaluate(async () => {
  await saveMailView({ layout: 'right', listHeight: 320 });
  state.prefs.chips = false;
  state.outbox = false;
  window.morrowCompactMail?.mountInbox();
  renderAccounts();
  renderList();
  paintSyncControl();
  document.documentElement.style.setProperty('--folders', '220px');
  document.documentElement.style.setProperty('--list', '360px');
 });
 await page.setViewportSize({ width: 1440, height: 960 });
 const firstId = await page.locator('.message-row').nth(0).getAttribute('data-email-id');
 const secondId = await page.locator('.message-row').nth(1).getAttribute('data-email-id');
 await page.locator('.message-row button.message').nth(0).click();
 await page.waitForFunction(id => state.email?.id === id, firstId);
 await page.locator('.message-row button.message').nth(1).click();
 await page.waitForFunction(id => state.email?.id === id, secondId);
 const checkGeometry = async (listWidth, viewportWidth, viewportHeight, expectSingleRow) => {
  await page.setViewportSize({ width: viewportWidth, height: viewportHeight });
  await page.evaluate(w => { document.documentElement.style.setProperty('--list', w + 'px'); }, listWidth);
  await page.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))));
  return page.evaluate(singleRow => {
   const headerEl = document.querySelector('.workspace > header');
   const headerHidden = getComputedStyle(headerEl).display === 'none';
   const compose = document.getElementById('compose-open');
   const scheduled = document.getElementById('scheduled-open');
   const sideMail = document.getElementById('side-mail');
   const listHead = document.getElementById('list-head');
   const messages = document.getElementById('messages');
   const reader = document.getElementById('reader');
   const readerActions = reader.querySelector(':scope > .reader-actions');
   const back = readerActions.querySelector('[data-action="reader-back"]');
   const forward = readerActions.querySelector('[data-action="reader-forward"]');
   const reply = readerActions.querySelector('[data-action="reply"]');
   const controls = ['#list-title', '#refresh', '#select-visible', '#list-filter', '#compact-filters-open', '#compact-search-open', '#mail-view-open']
    .map(sel => {
     const el = document.querySelector(sel);
     const r = el.getBoundingClientRect();
     return { sel, left: r.left, right: r.right, top: r.top, bottom: r.bottom, width: r.width, height: r.height };
    });
   const headRect = listHead.getBoundingClientRect();
   const sameRow = controls.every(c => Math.abs((c.top + c.bottom) / 2 - (controls[0].top + controls[0].bottom) / 2) <= 4);
   const noControlOverlap = controls.every((a, i) => controls.slice(i + 1).every(b =>
    a.right <= b.left + 0.5 || b.right <= a.left + 0.5 || a.bottom <= b.top + 0.5 || b.bottom <= a.top + 0.5
   ));
   const insideListHead = controls.every(c => c.left >= headRect.left - 0.5 && c.right <= headRect.right + 0.5 && c.bottom <= headRect.bottom + 0.5);
   const readerButtons = [...readerActions.querySelectorAll('button')].filter(b => b.offsetParent !== null).map(b => {
    const r = b.getBoundingClientRect();
    return { action: b.dataset.action || b.id, left: r.left, right: r.right, top: r.top, bottom: r.bottom };
   });
   const readerRect = readerActions.getBoundingClientRect();
   const noReaderOverlap = readerButtons.every((a, i) => readerButtons.slice(i + 1).every(b =>
    a.right <= b.left + 0.5 || b.right <= a.left + 0.5 || a.bottom <= b.top + 0.5 || b.bottom <= a.top + 0.5
   ));
   const readerInsideBar = readerButtons.every(b => b.left >= readerRect.left - 0.5 && b.right <= readerRect.right + 0.5);
   return {
    headerHidden,
    composeInSidebar: sideMail.contains(compose) && compose.getBoundingClientRect().bottom <= scheduled.getBoundingClientRect().top + 1,
    topAligned: Math.abs(compose.getBoundingClientRect().top - messages.getBoundingClientRect().top) <= 2 && Math.abs(messages.getBoundingClientRect().top - reader.getBoundingClientRect().top) <= 2,
    sameRow,
    expectSingleRow: singleRow,
    noControlOverlap,
    insideListHead,
    noSeparateHistoryRow: reader.querySelectorAll(':scope > .reader-navigation[aria-label="Message history"]').length === 0,
    historyInlineBeforeReply: !!back && !!forward && !!reply && back.getBoundingClientRect().right <= forward.getBoundingClientRect().left + 1 && forward.getBoundingClientRect().right <= reply.getBoundingClientRect().left + 1,
    backEnabled: !!back && !back.disabled && back.getAttribute('aria-label') === 'Back' && back.title === 'Back',
    forwardDisabled: !!forward && forward.disabled && forward.getAttribute('aria-label') === 'Forward' && forward.title === 'Forward',
    noReaderOverlap,
    readerInsideBar,
    noPageOverflow: document.documentElement.scrollWidth <= window.innerWidth,
   };
  }, expectSingleRow);
 };
 for (const [listW, vw, vh, single] of [[520, 1440, 960, true], [360, 1440, 960, true], [360, 760, 800, true], [320, 390, 844, true]]) {
  const g = await checkGeometry(listW, vw, vh, single);
  assert.equal(g.headerHidden, true, JSON.stringify({ listW, vw, g }));
  assert.equal(g.composeInSidebar, true, JSON.stringify({ listW, vw, g }));
  if (vw > 800) assert.equal(g.topAligned, true, JSON.stringify({ listW, vw, g }));
  if (single) assert.equal(g.sameRow, true, JSON.stringify({ listW, vw, g }));
  assert.equal(g.noControlOverlap, true, JSON.stringify({ listW, vw, g }));
  assert.equal(g.insideListHead, true, JSON.stringify({ listW, vw, g }));
  assert.equal(g.noSeparateHistoryRow, true, JSON.stringify({ listW, vw, g }));
  assert.equal(g.historyInlineBeforeReply, true, JSON.stringify({ listW, vw, g }));
  assert.equal(g.backEnabled, true, JSON.stringify({ listW, vw, g }));
  assert.equal(g.forwardDisabled, true, JSON.stringify({ listW, vw, g }));
  assert.equal(g.noReaderOverlap, true, JSON.stringify({ listW, vw, g }));
  assert.equal(g.readerInsideBar, true, JSON.stringify({ listW, vw, g }));
  assert.equal(g.noPageOverflow, true, JSON.stringify({ listW, vw, g }));
 }
 await page.setViewportSize({ width: 1440, height: 960 });
 await page.locator('#reader [data-action="reader-back"]').click();
 await page.waitForFunction(id => state.email?.id === id, firstId);
 assert.equal(await page.locator('#reader [data-action="reader-forward"]').isDisabled(), false);
 await page.addScriptTag({ url: '/axe.js' });
 const violations = await page.evaluate(async () => (await axe.run({
  include: [['#side-mail'], ['#list-head'], ['#reader']]
 }, { runOnly: { type: 'tag', values: ['wcag2a', 'wcag2aa'] } })).violations.map(v => ({ id: v.id, nodes: v.nodes.map(n => n.target) })));
 assert.deepEqual(violations, []);
 return { aligned: true, singleRowWidths: [520, 360], narrowChecked: [760, 390], axeViolations: 0 };
}

async function verifyFetchDropdownAndMotion(page, initialize) {
 await page.reload();
 await initialize();
 await page.evaluate(async () => {
  await saveMailView({ layout: 'right', listHeight: 320 });
  state.prefs.chips = true;
  state.outbox = false;
  state.accounts[0].folders.primary.forEach(folder => { folder.chip = true; });
  state.accounts[0].folders.primary.push(
    { id: 'Sent', name: 'Sent', wellKnownName: 'sentitems', chip: true },
    { id: 'Drafts', name: 'Drafts', wellKnownName: 'drafts', chip: true }
  );
  window.morrowCompactMail?.mountInbox();
  renderAccounts();
  renderList();
  paintSyncControl();
  paintBodySyncStatus();
  document.documentElement.style.setProperty('--folders', '220px');
  document.documentElement.style.setProperty('--list', '360px');
 });

 const checkedCases = [];
 for (const [width, height, theme] of [[1440, 960, 'light'], [1440, 960, 'dark'], [390, 844, 'light']]) {
  await page.setViewportSize({ width, height });
  await page.evaluate(t => applyShellTheme(document.documentElement, t, '#193C34'), theme);
  await page.mouse.move(10, 10);
  await page.locator('#refresh').hover();
  await page.waitForTimeout(220);
  const probe = await page.evaluate(() => {
   const card = document.getElementById('messages').getBoundingClientRect();
   const tip = document.querySelector('.body-sync-scroll').getBoundingClientRect();
   const viewBtn = document.getElementById('mail-view-open').getBoundingClientRect();
   const viewCenterHit = document.elementFromPoint(viewBtn.left + viewBtn.width / 2, viewBtn.top + viewBtn.height / 2);
   const tipTopHit = document.elementFromPoint(tip.left + 12, tip.top + 12);
   return {
    tipWidth: tip.width,
    opacity: getComputedStyle(document.querySelector('.body-sync-scroll')).opacity,
    insideCard: tip.left >= card.left - 1 && tip.right <= card.right + 1,
    viewOverlap: Math.min(tip.bottom, viewBtn.bottom) > Math.max(tip.top, viewBtn.top) && Math.min(tip.right, viewBtn.right) > Math.max(tip.left, viewBtn.left),
    viewCenterHitBodySync: !!viewCenterHit?.closest('#body-sync'),
    tipTopHitBodySync: !!tipTopHit?.closest('#body-sync'),
   };
  });
  assert.equal(probe.opacity, '1', JSON.stringify({ width, theme, probe }));
  assert.equal(probe.insideCard, true, JSON.stringify({ width, theme, probe }));
  assert.equal(probe.tipTopHitBodySync, true, JSON.stringify({ width, theme, probe }));
  if (probe.viewOverlap) assert.equal(probe.viewCenterHitBodySync, true, JSON.stringify({ width, theme, probe }));
  checkedCases.push({ width, theme, ...probe });
 }

 // Mutual exclusion: opening #mail-view-menu closes #body-sync, and hovering #refresh closes #mail-view-menu.
 await page.setViewportSize({ width: 1440, height: 960 });
 await page.mouse.move(10, 10);
 await page.locator('#mail-view-open').click();
 await page.waitForTimeout(220);
 assert.equal(await page.evaluate(() => document.getElementById('mail-view-menu').hidden), false);
 assert.equal(await page.evaluate(() => document.getElementById('body-sync').getBoundingClientRect().width), 1);
 await page.locator('#refresh').hover();
 await page.waitForTimeout(220);
 assert.equal(await page.evaluate(() => document.getElementById('mail-view-menu').hidden), true);
 assert.ok(await page.evaluate(() => document.getElementById('body-sync').getBoundingClientRect().width > 100));
 await page.mouse.move(10, 10);

 // Keyboard Escape on #refresh while hovered+focused collapses #body-sync, and alignment modifiers override high-specificity defaults.
 await page.locator('#refresh').focus();
 await page.locator('#refresh').hover();
 await page.waitForTimeout(220);
 assert.ok(await page.evaluate(() => document.getElementById('body-sync').getBoundingClientRect().width > 100));
 const alignCheck = await page.evaluate(() => {
  const panel = document.getElementById('body-sync');
  const scroll = document.getElementById('body-sync-scroll');
  panel.classList.add('body-sync--align-left');
  const leftStyle = getComputedStyle(panel);
  const leftPos = leftStyle.left;
  const rightPos = leftStyle.right;
  const leftOrigin = getComputedStyle(scroll).transformOrigin;
  panel.classList.remove('body-sync--align-left');
  panel.classList.add('body-sync--align-right');
  const rightStyle = getComputedStyle(panel);
  const rightLeft = rightStyle.left;
  const rightRight = rightStyle.right;
  const rightOrigin = getComputedStyle(scroll).transformOrigin;
  panel.classList.remove('body-sync--align-right');
  return { leftPos, rightPos, leftOrigin, rightLeft, rightRight, rightOrigin };
 });
 assert.equal(alignCheck.leftPos, '0px', JSON.stringify(alignCheck));
 assert.equal(alignCheck.leftOrigin, '0px 0px', JSON.stringify(alignCheck));
 assert.equal(alignCheck.rightRight, '0px', JSON.stringify(alignCheck));
 assert.notEqual(alignCheck.rightOrigin, '0px 0px', JSON.stringify(alignCheck));
 await page.keyboard.press('Escape');
 await page.waitForTimeout(60);
 assert.equal(await page.evaluate(() => document.getElementById('sync-control').classList.contains('is-body-sync-suppressed')), true);
 assert.equal(await page.evaluate(() => document.getElementById('body-sync').getBoundingClientRect().width), 1);
 await page.mouse.move(10, 10);

 // Motion & animation verification: click pulse, fetching spin/shimmer, and reduced-motion off switch.
 await page.emulateMedia({ reducedMotion: 'no-preference' });
 await page.evaluate(() => {
  const btn = document.getElementById('mail-view-open');
  window.__btnMotion = {
   transition: getComputedStyle(btn).transitionDuration,
  };
  beginSync({ phase: 'fetching', accountId: 'a', folderId: 'INBOX' });
  paintSyncControl();
 });
 const syncingStyle = await page.evaluate(() => {
  const btn = document.getElementById('refresh');
  const svg = btn.querySelector('svg');
  return {
   hasClass: btn.classList.contains('is-syncing'),
   ariaBusy: btn.getAttribute('aria-busy'),
   svgAnimation: getComputedStyle(svg).animationName,
   afterAnimation: getComputedStyle(btn, '::after').animationName,
   opacity: Number(getComputedStyle(btn).opacity),
  };
 });
 assert.equal(syncingStyle.hasClass, true);
 assert.equal(syncingStyle.ariaBusy, 'true');
 assert.equal(syncingStyle.svgAnimation, 'sync-spin');
 assert.equal(syncingStyle.afterAnimation, 'morrow-busy-shimmer');
 assert.ok(syncingStyle.opacity >= 0.9, JSON.stringify(syncingStyle));

 // Keyboard activation pulse on a visible toolbar button.
 await page.locator('#compact-filters-open').focus();
 await page.keyboard.press('Enter');
 await page.waitForFunction(() => document.getElementById('compact-filters-open').classList.contains('is-btn-activated'));
 const pulsed = true;
 await page.keyboard.press('Escape');

 // Motion JS marker suppresses CSS keyframe replay (morrow-dropdown-in / morrow-popover-up / morrow-btn-tap / morrow-menu-tap) over 350ms.
 assert.equal(await page.evaluate(() => document.documentElement.dataset.motionJs), '1');
 await page.evaluate(() => {
  window.__motionReplayStarts = [];
  window.__onMotionReplay = (event) => {
   window.__motionReplayStarts.push({ name: event.animationName, id: event.target?.id || '', cls: event.target?.className || '' });
  };
  document.addEventListener('animationstart', window.__onMotionReplay, true);
 });
 await page.mouse.move(10, 10);
 await page.locator('#mail-view-open').click();
 await page.waitForTimeout(350);
 const menuClickReplays = await page.evaluate(() => {
  const replayed = window.__motionReplayStarts.filter((e) =>
   ['morrow-dropdown-in', 'morrow-popover-up', 'morrow-btn-tap', 'morrow-menu-tap'].includes(e.name)
  );
  const menu = document.getElementById('mail-view-menu');
  const opener = document.getElementById('mail-view-open');
  return {
   replayed,
   menuHidden: menu.hidden,
   menuOpacity: getComputedStyle(menu).opacity,
   menuMotion: menu.dataset.motion || null,
   openerTransform: getComputedStyle(opener).transform,
   openerMotion: opener.dataset.motion || null,
  };
 });
 assert.deepEqual(menuClickReplays.replayed, [], JSON.stringify(menuClickReplays));
 assert.equal(menuClickReplays.menuHidden, false);
 assert.equal(menuClickReplays.menuOpacity, '1');
 assert.equal(menuClickReplays.menuMotion, null);
 assert.equal(menuClickReplays.openerTransform, 'none');
 assert.equal(menuClickReplays.openerMotion, null);
 await page.keyboard.press('Escape');

 await page.evaluate(() => { window.__motionReplayStarts.length = 0; });
 await page.locator('#refresh').hover();
 await page.waitForTimeout(350);
 const syncReplays = await page.evaluate(() => {
  document.removeEventListener('animationstart', window.__onMotionReplay, true);
  delete window.__onMotionReplay;
  const replayed = window.__motionReplayStarts.filter((e) =>
   ['morrow-dropdown-in', 'morrow-popover-up', 'morrow-btn-tap', 'morrow-menu-tap'].includes(e.name)
  );
  delete window.__motionReplayStarts;
  const scroll = document.getElementById('body-sync-scroll');
  return {
   replayed,
   opacity: getComputedStyle(scroll).opacity,
   motion: scroll.dataset.motion || null,
  };
 });
 assert.deepEqual(syncReplays.replayed, [], JSON.stringify(syncReplays));
 assert.equal(syncReplays.opacity, '1');
 assert.equal(syncReplays.motion, null);
 await page.mouse.move(10, 10);

 // dialogIn runs its full spring (>240ms) without premature 220ms truncation.
 const dialogSpring = await page.evaluate(() => new Promise((resolve) => {
  const dlg = document.getElementById('settings');
  dlg.showModal();
  const t0 = performance.now();
  window.morrowMotion.dialogIn(dlg);
  const obs = new MutationObserver(() => {
   if (!dlg.dataset.motion) {
    obs.disconnect();
    const elapsed = performance.now() - t0;
    const opacity = getComputedStyle(dlg).opacity;
    dlg.close();
    resolve({ elapsed, opacity });
   }
  });
  obs.observe(dlg, { attributes: true, attributeFilter: ['data-motion'] });
  setTimeout(() => {
   obs.disconnect();
   dlg.close();
   resolve({ elapsed: performance.now() - t0, timedOut: true });
  }, 750);
 }));
 assert.ok(!dialogSpring.timedOut && dialogSpring.elapsed >= 230 && dialogSpring.opacity === '1', JSON.stringify(dialogSpring));

 // pointerdown -> pointerup without click (same target, disabled mid-press, and superseded press) restores scale=1 and clears data-motion.
 await page.evaluate(() => {
  const btn = document.getElementById('compact-filters-open');
  btn.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, pointerId: 1, button: 0 }));
  btn.dispatchEvent(new PointerEvent('pointerup', { bubbles: true, pointerId: 1, button: 0 }));
 });
 await page.waitForTimeout(350);
 const pointerNoClick = await page.evaluate(() => {
  const btn = document.getElementById('compact-filters-open');
  return { transform: getComputedStyle(btn).transform, scale: getComputedStyle(btn).scale, motion: btn.dataset.motion || null };
 });
 assert.deepEqual(pointerNoClick, { transform: 'none', scale: 'none', motion: null });

 await page.evaluate(() => {
  const btn = document.getElementById('compact-filters-open');
  btn.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, pointerId: 1, button: 0 }));
  btn.disabled = true;
  btn.dispatchEvent(new PointerEvent('pointerup', { bubbles: true, pointerId: 1, button: 0 }));
 });
 await page.waitForTimeout(350);
 const disabledMidPress = await page.evaluate(() => {
  const btn = document.getElementById('compact-filters-open');
  btn.disabled = false;
  return { transform: getComputedStyle(btn).transform, scale: getComputedStyle(btn).scale, motion: btn.dataset.motion || null };
 });
 assert.deepEqual(disabledMidPress, { transform: 'none', scale: 'none', motion: null });

 await page.evaluate(() => {
  const first = document.getElementById('compact-filters-open');
  const second = document.getElementById('mail-view-open');
  first.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, pointerId: 1, button: 0 }));
  second.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, pointerId: 1, button: 0 }));
  second.dispatchEvent(new PointerEvent('pointerup', { bubbles: true, pointerId: 1, button: 0 }));
 });
 await page.waitForTimeout(350);
 const supersededPress = await page.evaluate(() => {
  const first = document.getElementById('compact-filters-open');
  const second = document.getElementById('mail-view-open');
  return {
   first: { transform: getComputedStyle(first).transform, scale: getComputedStyle(first).scale, motion: first.dataset.motion || null },
   second: { transform: getComputedStyle(second).transform, scale: getComputedStyle(second).scale, motion: second.dataset.motion || null },
  };
 });
 assert.deepEqual(supersededPress.first, { transform: 'none', scale: 'none', motion: null });
 assert.deepEqual(supersededPress.second, { transform: 'none', scale: 'none', motion: null });

 // Slow/new email click shows row opening spinner & reader loading spinner immediately, then clears on resolve.
 const openSpinnerState = await page.evaluate(async () => {
  const realCall = call;
  let releaseOpen;
  state.allInbox = false;
  state.folderId = 'INBOX';
  state.emails = [{
   id: 'new-msg-1',
   accountId: 'a',
   folderId: 'INBOX',
   from: 'Sender <sender@fixture.test>',
   subject: 'Fresh arrival',
   snippet: 'Waiting for body',
   date: '2026-12-14T08:00:00Z',
   unread: true,
   hasBody: false,
  }];
  state.listTotal = 1;
  renderList();
  call = (ch, payload) => {
   if (ch === 'mail:openEmail' && payload?.emailId === 'new-msg-1') {
    return new Promise((resolve) => { releaseOpen = resolve; });
   }
   return realCall(ch, payload);
  };
  const job = openMessage('new-msg-1', false, false, true);
  await Promise.resolve();
  const row = document.querySelector('.message-row[data-email-id="new-msg-1"]');
  const whilePending = {
   readerBusy: document.getElementById('reader').getAttribute('aria-busy'),
   hasReaderSpinner: !!document.querySelector('#reader .body-pending .page-busy-spin'),
   rowOpening: row?.classList.contains('is-opening'),
   hasRowSpinner: !!row?.querySelector('.row-opening-spin'),
  };
  releaseOpen({
   email: {
    id: 'new-msg-1',
    accountId: 'a',
    folderId: 'INBOX',
    from: 'Sender <sender@fixture.test>',
    subject: 'Fresh arrival',
    textBody: 'Delivered body',
    bodyComplete: true,
   },
   threadMessages: [],
  });
  await job;
  call = realCall;
  const afterDone = {
   readerBusy: document.getElementById('reader').getAttribute('aria-busy'),
   hasReaderSpinner: !!document.querySelector('#reader .body-pending'),
   rowOpening: document.querySelector('.message-row[data-email-id="new-msg-1"]')?.classList.contains('is-opening'),
   hasRowSpinner: !!document.querySelector('.message-row[data-email-id="new-msg-1"] .row-opening-spin'),
  };
  return { whilePending, afterDone };
 });
 assert.equal(openSpinnerState.whilePending.readerBusy, 'true');
 assert.equal(openSpinnerState.whilePending.hasReaderSpinner, true);
 assert.equal(openSpinnerState.whilePending.rowOpening, true);
 assert.equal(openSpinnerState.whilePending.hasRowSpinner, true);
 assert.equal(openSpinnerState.afterDone.readerBusy, null);
 assert.equal(openSpinnerState.afterDone.hasReaderSpinner, false);
 assert.equal(openSpinnerState.afterDone.rowOpening, false);
 assert.equal(openSpinnerState.afterDone.hasRowSpinner, false);

 // Reduced motion disables animations cleanly.
 await page.emulateMedia({ reducedMotion: 'reduce' });
 const reducedSync = await page.evaluate(() => {
  const btn = document.getElementById('refresh');
  return {
   reduced: window.morrowMotion.reduced(),
   svgAnimation: getComputedStyle(btn.querySelector('svg')).animationName,
   afterAnimation: getComputedStyle(btn, '::after').animationName,
   btnTransition: getComputedStyle(document.getElementById('mail-view-open')).transitionDuration,
  };
 });
 assert.equal(reducedSync.reduced, true);
 assert.equal(reducedSync.svgAnimation, 'none');
 assert.equal(reducedSync.afterAnimation, 'none');
 assert.equal(reducedSync.btnTransition, '0s');
 await page.emulateMedia({ reducedMotion: 'no-preference' });
 await page.evaluate(() => finishLocalSync('done', null, { accountId: 'a', folderId: 'INBOX' }));

 return { checkedCases, mutualExclusion: true, syncingStyle, pulsed, reducedMotionRespected: true };
}

async function verifyStickyReaderActions(page, initialize) {
  await page.reload();
  await page.setViewportSize({ width: 1280, height: 800 });
  await initialize();
  await page.evaluate(async () => {
    await saveMailView({ layout: 'right', listHeight: 320 });
    state.accounts.push({
      id: 'local', email: 'Local Folders', name: 'Local Folders', platform: 'local', isLocal: true,
      folders: { primary: [{ id: 'local-folder:inbox', name: 'Local Inbox', wellKnownName: 'inbox' }], more: [] },
    });
    const paras = Array.from({ length: 60 }, (_, i) =>
      `<p>Paragraph ${i}: sticky needle-${i} <a href="https://example.test/${i}" target="_blank">Link ${i}</a></p>`
    ).join('');
    globalThis.__stickyFixtures = {
      normal: {
        id: 'sticky-1', accountId: 'a', folderId: 'INBOX', subject: 'Long mail',
        from: 'Alice <alice@fixture.invalid>', to: ['a@fixture.invalid'],
        date: '2026-12-17T00:00:00Z', unread: false, bodyComplete: true,
        htmlBody: `<div>${paras}</div>`, textBody: 'Plain fallback', threadId: 't-s1',
      },
      tallHeaders: {
        id: 'sticky-tall', accountId: 'a', folderId: 'INBOX', subject: 'Long mail with many recipients',
        from: 'Alice <alice@fixture.invalid>',
        to: Array.from({ length: 24 }, (_, i) => `to${i}@fixture.invalid`),
        cc: Array.from({ length: 24 }, (_, i) => `cc${i}@fixture.invalid`),
        date: '2026-12-17T00:00:00Z', unread: false, bodyComplete: true,
        htmlBody: `<div>${paras}</div>`, textBody: 'Plain fallback', threadId: 't-s-tall',
      },
      draft: {
        id: 'sticky-d1', accountId: 'a', folderId: 'Drafts', isDraft: true, subject: 'Long draft',
        from: 'Me <a@fixture.invalid>', to: ['bob@fixture.invalid'],
        date: '2026-12-17T00:00:00Z', unread: false, bodyComplete: true,
        htmlBody: `<div>${paras}</div>`, textBody: 'Plain draft', threadId: 't-s2',
      },
      local: {
        id: 'sticky-l1', accountId: 'local', folderId: 'local-folder:inbox', isLocal: true, subject: 'Long local',
        from: 'Local <local@fixture.invalid>', to: ['a@fixture.invalid'],
        date: '2026-12-17T00:00:00Z', unread: false, bodyComplete: true,
        htmlBody: `<div>${paras}</div>`, textBody: 'Plain local', threadId: 't-s3',
      },
    };
  });
  for (const kind of ['normal', 'draft', 'local']) {
    await page.evaluate(k => {
      state.accountId = __stickyFixtures[k].accountId;
      state.folderId = __stickyFixtures[k].folderId;
      state.email = __stickyFixtures[k];
      renderReader(false);
    }, kind);
    await page.waitForTimeout(30);
    const probe = await page.evaluate(() => {
      const r = $('reader'), bar = r.querySelector(':scope > .reader-actions');
      r.scrollTop = 450;
      const rr = r.getBoundingClientRect(), br = bar.getBoundingClientRect();
      const hit = document.elementFromPoint(br.left + 20, br.top + br.height / 2);
      return {
        pinned: Math.abs(br.top - rr.top) <= 1,
        hitInBar: bar.contains(hit),
        opaque: getComputedStyle(bar).backgroundColor !== 'rgba(0, 0, 0, 0)',
        scrollPad: parseFloat(getComputedStyle(r).scrollPaddingTop),
        barH: br.height,
      };
    });
    assert.equal(probe.pinned, true, `${kind} sticky top`);
    assert.equal(probe.hitInBar, true, `${kind} sticky hit-test`);
    assert.equal(probe.opaque, true, `${kind} opaque bg`);
    assert.ok(probe.scrollPad >= probe.barH, `${kind} scroll-padding-top`);
  }

  // Cmd/Ctrl+F from scrolled short-header & tall-header mails preserves scrollTop and body position (0px jump on open/close)
  const findShortcut = process.platform === 'darwin' ? 'Meta+KeyF' : 'Control+KeyF';
  for (const kind of ['normal', 'tallHeaders']) {
    await page.evaluate(k => {
      state.accountId = 'a';
      state.folderId = 'INBOX';
      state.email = __stickyFixtures[k];
      delete document.getElementById('shell').dataset.mailLayout;
      renderReader(false);
      $('reader').scrollTop = 480;
    }, kind);
    await page.waitForTimeout(220);
    const beforeOpen = await page.evaluate(() => {
      const r = $('reader'), p = r.querySelectorAll('.body p')[20];
      return { scrollTop: r.scrollTop, pTop: p.getBoundingClientRect().top };
    });
    await page.locator('#reader h2').click();
    await page.evaluate(() => { $('reader').scrollTop = 480; });
    await page.keyboard.press(findShortcut);
    await page.waitForTimeout(180);
    const afterOpen = await page.evaluate(() => {
      const r = $('reader'), bar = r.querySelector(':scope > .reader-actions'), find = r.querySelector('form.reader-find');
      const p = r.querySelectorAll('.body p')[20];
      const br = bar.getBoundingClientRect(), fr = find?.getBoundingClientRect();
      return {
        scrollTop: r.scrollTop,
        pTop: p.getBoundingClientRect().top,
        focusedInput: document.activeElement === find?.querySelector('input[type="search"]'),
        barPinned: Math.abs(br.top - r.getBoundingClientRect().top) <= 1,
        findBelowBar: !!fr && fr.top >= br.bottom - 1 && fr.top <= br.bottom + 2,
      };
    });
    assert.equal(afterOpen.focusedInput, true, `${kind} Cmd/Ctrl+F focuses find input`);
    assert.equal(afterOpen.scrollTop, beforeOpen.scrollTop, `${kind} Cmd/Ctrl+F must not jump scrollTop`);
    assert.ok(Math.abs(afterOpen.pTop - beforeOpen.pTop) < 1, `${kind} opening find must not shift body (${beforeOpen.pTop} -> ${afterOpen.pTop})`);
    assert.equal(afterOpen.barPinned && afterOpen.findBelowBar, true, `${kind} find stacks right below sticky bar`);

    await page.keyboard.press('Escape');
    await page.waitForTimeout(40);
    const afterClose = await page.evaluate(() => {
      const r = $('reader'), p = r.querySelectorAll('.body p')[20];
      return { scrollTop: r.scrollTop, pTop: p.getBoundingClientRect().top, open: !!r.querySelector('form.reader-find:not([hidden])') };
    });
    assert.equal(afterClose.open, false, `${kind} Escape closes find`);
    assert.equal(afterClose.scrollTop, beforeOpen.scrollTop, `${kind} closing find preserves scrollTop`);
    assert.ok(Math.abs(afterClose.pTop - beforeOpen.pTop) < 1, `${kind} closing find must not shift body (${beforeOpen.pTop} -> ${afterClose.pTop})`);
  }

  // Bottom layout + Reader Find stacking + horizontal scroll + menus while scrolled
  await page.evaluate(() => {
    state.accountId = 'a';
    state.folderId = 'INBOX';
    state.email = __stickyFixtures.normal;
    document.getElementById('shell').dataset.mailLayout = 'bottom';
    document.documentElement.style.setProperty('--mail-list-height', '340px');
    renderReader(false);
  });
  await page.locator('#compact-reader-view-open').click();
  await page.locator('#compact-reader-view button', { hasText: 'Find in this email' }).click();
  await page.locator('form.reader-find input').fill('needle-55');
  await page.locator('form.reader-find input').press('Enter');
  await page.waitForFunction(() => {
    const form = document.querySelector('form.reader-find');
    return form?.querySelector('[role="status"]')?.textContent === '1 of 1'
      && getComputedStyle(form).transform === 'none';
  });
  const bottomFind = await page.evaluate(() => {
    const r = $('reader'), bar = r.querySelector(':scope > .reader-actions'), find = r.querySelector('form.reader-find');
    const rr = r.getBoundingClientRect(), br = bar.getBoundingClientRect(), fr = find.getBoundingClientRect();
    const match = [...r.querySelectorAll('.body p')].find(p => p.textContent.includes('needle-55')).getBoundingClientRect();
    const hit = document.elementFromPoint(fr.left + 32, fr.top + fr.height / 2);
    return {
      barPinned: Math.abs(br.top - rr.top) <= 1,
      findBelowBar: fr.top >= br.bottom - 1 && fr.top <= br.bottom + 2,
      hitFind: find.contains(hit),
      matchBelowFind: match.top >= fr.bottom - 1 && match.bottom <= rr.bottom + 1,
      rrTop: rr.top, brBottom: br.bottom, frTop: fr.top, scrollTop: r.scrollTop,
    };
  });
  assert.equal(bottomFind.barPinned && bottomFind.findBelowBar && bottomFind.hitFind && bottomFind.matchBelowFind, true, JSON.stringify(bottomFind));

  await page.evaluate(() => {
    delete document.getElementById('shell').dataset.mailLayout;
    const r = $('reader');
    r.querySelector('.body').style.minWidth = '1200px';
    r.scrollTop = 420;
    r.scrollLeft = 200;
  });
  const horiz = await page.evaluate(() => {
    const r = $('reader'), bar = r.querySelector(':scope > .reader-actions'), find = r.querySelector('form.reader-find');
    const rr = r.getBoundingClientRect(), br = bar.getBoundingClientRect(), fr = find.getBoundingClientRect();
    return {
      scrolledX: r.scrollLeft > 0 && r.scrollWidth > r.clientWidth,
      barLeftPinned: Math.abs(br.left - rr.left) <= 1 && br.right <= rr.right + 1,
      findLeftPinned: Math.abs(fr.left - rr.left) <= 1 && fr.right <= rr.right + 1,
    };
  });
  assert.deepEqual(horiz, { scrolledX: true, barLeftPinned: true, findLeftPinned: true });

  await page.locator('#compact-reader-more-open').click();
  await page.locator('#compact-reader-more [data-action="organize"]').click();
  const orgVisible = await page.evaluate(() => {
    const menu = document.getElementById('organize-menu');
    const mr = menu.getBoundingClientRect();
    return !menu.hidden && menu.contains(document.elementFromPoint(mr.left + mr.width / 2, mr.top + 16));
  });
  assert.equal(orgVisible, true);
  await page.keyboard.press('Escape');

  await page.evaluate(() => applyShellTheme(document.documentElement, 'dark', '#193C34'));
  await page.emulateMedia({ forcedColors: 'active' });
  const forcedOpaque = await page.evaluate(() => getComputedStyle(document.querySelector('#reader > .reader-actions')).backgroundColor !== 'rgba(0, 0, 0, 0)');
  assert.equal(forcedOpaque, true);
  await page.emulateMedia({ forcedColors: 'none', media: 'print' });
  assert.equal(await page.evaluate(() => getComputedStyle(document.querySelector('#reader > .reader-actions')).display), 'none');
  await page.emulateMedia({ media: 'screen' });
  await page.evaluate(() => applyShellTheme(document.documentElement, 'light', '#193C34'));

  // Standalone popout reader window (?role=reader)
  const pop = await page.context().browser().newPage({ viewport: { width: 960, height: 720 } });
  let popCheck;
  try {
    await pop.addInitScript(() => { window.morrow = { on() {}, invoke: async () => null }; });
    await pop.goto(page.url().split('?')[0] + '?role=reader');
    await pop.evaluate(() => {
      document.documentElement.dataset.window = 'reader';
      const paras = Array.from({ length: 50 }, (_, i) => `<p>Popout paragraph ${i}</p>`).join('');
      state.accounts = [{ id: 'a', email: 'a@fixture.invalid', platform: 'imap', folders: { primary: [{ id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox' }], more: [] } }];
      state.accountId = 'a';
      state.email = { id: 'pop-1', accountId: 'a', folderId: 'INBOX', subject: 'Popout mail', from: 'Alice <alice@fixture.invalid>', to: ['a@fixture.invalid'], date: '2026-12-17T00:00:00Z', bodyComplete: true, htmlBody: `<div>${paras}</div>`, threadId: 't-pop' };
      renderReader(false);
      const r = $('reader');
      r.scrollTop = 360;
    });
    popCheck = await pop.evaluate(() => {
      const r = $('reader'), bar = r.querySelector(':scope > .reader-actions');
      return {
        hasClose: !!bar.querySelector('[data-action="close-reader"]'),
        pinned: Math.abs(bar.getBoundingClientRect().top - r.getBoundingClientRect().top) <= 1,
      };
    });
    const popBefore = await pop.evaluate(() => ({
      scrollTop: $('reader').scrollTop,
      pTop: $('reader').querySelectorAll('.body p')[20].getBoundingClientRect().top,
    }));
    await pop.locator('#reader h2').click();
    await pop.evaluate(() => { $('reader').scrollTop = 360; });
    await pop.keyboard.press(findShortcut);
    await pop.waitForTimeout(180);
    const popOpen = await pop.evaluate(() => {
      const r = $('reader'), bar = r.querySelector(':scope > .reader-actions'), find = r.querySelector('form.reader-find');
      const br = bar.getBoundingClientRect(), fr = find?.getBoundingClientRect();
      return {
        scrollTop: r.scrollTop,
        pTop: r.querySelectorAll('.body p')[20].getBoundingClientRect().top,
        focusedInput: document.activeElement === find?.querySelector('input[type="search"]'),
        findBelowBar: !!fr && fr.top >= br.bottom - 1 && fr.top <= br.bottom + 2,
      };
    });
    assert.equal(popOpen.focusedInput && popOpen.findBelowBar, true, `popout find open: ${JSON.stringify(popOpen)}`);
    assert.equal(popOpen.scrollTop, popBefore.scrollTop, 'popout Cmd/Ctrl+F preserves scrollTop');
    assert.ok(Math.abs(popOpen.pTop - popBefore.pTop) < 1, 'popout opening find must not shift body');
    await pop.keyboard.press('Escape');
    await pop.waitForTimeout(40);
    const popClose = await pop.evaluate(() => ({
      scrollTop: $('reader').scrollTop,
      pTop: $('reader').querySelectorAll('.body p')[20].getBoundingClientRect().top,
    }));
    assert.equal(popClose.scrollTop, popBefore.scrollTop, 'popout closing find preserves scrollTop');
    assert.ok(Math.abs(popClose.pTop - popBefore.pTop) < 1, 'popout closing find must not shift body');
  } finally {
    await pop.close();
  }
  assert.deepEqual(popCheck, { hasClose: true, pinned: true });
  return { layouts: ['right', 'bottom', 'popout'], kinds: ['normal', 'draft', 'local'], horizScroll: true, printHidden: true };
}
