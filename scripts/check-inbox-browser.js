// Offline Chromium QA of the real renderer. No Electron host, network mail or credentials.
// CHROMIUM=/path/to/chromium node scripts/check-inbox-browser.js [source-root] [output-dir]
const fs = require('node:fs');
const path = require('node:path');
const http = require('node:http');
const { launchCdpBrowser, waitForDevToolsUrl } = require('./lib/test-chromium');
const assert = require('node:assert/strict');
const root = path.resolve(process.argv[2] || path.join(__dirname, '..'));
const output = path.resolve(process.argv[3] || '/tmp/morrow-inbox-qa');
fs.mkdirSync(output, { recursive: true });
const fixture = `
const fixtureAccounts = ['alpha','beta'].map(id => ({id,email:id+'@example.invalid',platform:'imap',profile:'custom',folders:{primary:[{id:'inbox',name:'Inbox',wellKnownName:'inbox',chip:true},{id:'sent',name:'Sent',wellKnownName:'sent',chip:true},{id:'drafts',name:'Drafts',wellKnownName:'drafts',chip:true}],more:[]}}));
function fixtureRows(offset=0, accountId='alpha', folderId='inbox') { return Array.from({length:Math.min(200,4479-offset)},(_,i)=>({id:accountId+':'+folderId+':'+(offset+i),accountId,folderId,from:['Alex Morgan <alex@example.invalid>','Design team <design@example.invalid>','Sam Rivera <sam@example.invalid>'][i%3],subject:['Project notes for Monday','Updated design review','Planning our next milestone'][i%3]+' '+(offset+i+1),snippet:'Synthetic message for offline layout and keyboard checks.',date:'2026-10-19T09:00:00Z',unread:i%4===0,isDraft:folderId==='drafts',fromAddress:accountId+'@example.invalid',bodyComplete:true,textBody:Array(50).fill('Synthetic review notes. This fixture contains no private mail.').join('\\n\\n')})); }
window.fixtureCalls=[];
window.morrow={on(){},invoke:async(channel,p={})=>{fixtureCalls.push({channel,p});let data={};if(channel==='mail:listAccounts')data=fixtureAccounts;else if(channel==='mail:listFromCache'||channel==='mail:listFromNetwork')data={emails:fixtureRows(p.offset,p.accountId,p.folderId),total:4479,initialSyncDone:false};else if(channel==='mail:getEmail'||channel==='mail:openEmail')data={email:state.emails.find(e=>e.id===p.emailId)||fixtureRows(0,p.accountId||'alpha',(p.emailId||'').split(':')[1]||'inbox').find(e=>e.id===p.emailId)};else if(channel==='mail:getComposeContext')data={fromAddress:(p.accountId||'alpha')+'@example.invalid',fromDisplayName:'',selfAddresses:[(p.accountId||'alpha')+'@example.invalid'],identities:[{address:(p.accountId||'alpha')+'@example.invalid',displayName:''}]};else if(channel==='mail:listSnoozed')data={records:[]};return {data};}};
`;
const setup = `
Object.assign(state,{accounts:fixtureAccounts,accountId:'alpha',folderId:'inbox',emails:fixtureRows(),listTotal:4479,listSyncDone:false});
state.email=state.emails[0]; wire(); renderAccounts(); renderList(); renderReader();
window.fixture={state,paint:()=>{renderList();renderReader();},sync:kind=>{state.syncScopes.set(JSON.stringify([state.accountId,state.folderId]),{state:kind,phase:'headers',message:kind,updatedAt:1});renderList();}};
window.fixtureReady=true;
`;
let browserSession, browser, socket;
const trackingRequests = [];
const server = http.createServer((req,res)=>{
  const pathname = new URL(req.url,'http://localhost').pathname;
  if (pathname.startsWith('/wave1-tracker/')) {
    trackingRequests.push(pathname);
    res.setHeader('Content-Type','image/png');
    res.end(Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRZkAAAAASUVORK5CYII=','base64'));
    return;
  }
  if (!/^\/(renderer|shared)\/[\w./-]+$/.test(pathname) || pathname.includes('..')) {res.writeHead(404);res.end();return;}
  try { let data=fs.readFileSync(path.join(root,pathname));
    if(pathname==='/renderer/app.js')data=fixture+data.toString().replace(/boot\(\)\.catch\([^\n]+\);\s*$/,'')+setup;
    res.setHeader('Content-Type',pathname.endsWith('.js')?'text/javascript':pathname.endsWith('.css')?'text/css':pathname.endsWith('.html')?'text/html':'image/svg+xml');res.end(data);
  }catch{res.writeHead(404);res.end();}
});
const delay=ms=>new Promise(r=>setTimeout(r,ms));
(async()=>{
 await new Promise(r=>server.listen(0,'127.0.0.1',r));
 browserSession=launchCdpBrowser({args:['--headless','--no-sandbox','--disable-dev-shm-usage','--disable-background-networking','--remote-debugging-port=0','about:blank'],profilePrefix:'morrow-cdp-inbox-',spawnOptions:{stdio:['ignore','ignore','pipe']}});
 browser=browserSession.chrome;
 const endpoint=await waitForDevToolsUrl({child:browser,userDataDir:browserSession.userDataDir,timeoutMs:10000});
 assert(endpoint,'Chromium started');
 const origin=endpoint.replace(/^ws:/,'http:').split('/devtools')[0];
 const target=await (await fetch(origin+'/json/new?about:blank',{method:'PUT'})).json();
 socket=new WebSocket(target.webSocketDebuggerUrl);await new Promise(r=>socket.addEventListener('open',r,{once:true}));
 let seq=0;const pending=new Map(),errors=[];
 socket.addEventListener('message',e=>{const m=JSON.parse(e.data);if(m.id){const p=pending.get(m.id);pending.delete(m.id);m.error?p.reject(Error(JSON.stringify(m.error))):p.resolve(m.result);}else if(m.method==='Runtime.exceptionThrown')errors.push(m.params.exceptionDetails.text+': '+m.params.exceptionDetails.exception?.description);});
 const cdp=(method,params={})=>new Promise((resolve,reject)=>{const id=++seq;pending.set(id,{resolve,reject});socket.send(JSON.stringify({id,method,params}));});
 const evaluate=async expression=>{const r=await cdp('Runtime.evaluate',{expression,returnByValue:true,awaitPromise:true});if(r.exceptionDetails)throw Error(r.exceptionDetails.exception?.description);return r.result.value;};
 const shot=async name=>{await delay(200);fs.writeFileSync(path.join(output,name+'.png'),Buffer.from((await cdp('Page.captureScreenshot',{format:'png',captureBeyondViewport:false})).data,'base64'));};
 await cdp('Runtime.enable');await cdp('Page.enable');
 await cdp('Emulation.setDeviceMetricsOverride',{width:1440,height:1000,deviceScaleFactor:1,mobile:false});
 await cdp('Page.navigate',{url:'http://127.0.0.1:'+server.address().port+'/renderer/index.html'});
 for(let i=0;i<100;i++){if(await evaluate('window.fixtureReady===true'))break;await delay(100);}
 assert(await evaluate('window.fixtureReady===true'),JSON.stringify(errors));await shot('wide');
 const revised=await evaluate('!!document.getElementById("message-list")');
 if(revised){
  const trackerOrigin='http://127.0.0.1:'+server.address().port;
  await evaluate(`globalThis.wave1Original=state.email; globalThis.wave1OriginalImages=state.prefs.images; state.prefs.images=false; state.remoteAllowed={};
    state.email={...state.email,id:'wave1-privacy',htmlBody:${JSON.stringify('<img src="'+trackerOrigin+'/wave1-tracker/img" width="20" height="20"><table background="'+trackerOrigin+'/wave1-tracker/table"><tr><td style="width:30px;height:30px;background-image:url('+trackerOrigin+'/wave1-tracker/css)">Synthetic</td></tr></table><div style=\'width:30px;height:30px;background-image:image-set("'+trackerOrigin+'/wave1-tracker/image-set" 1x)\'>Blocked image function</div>')}}; renderReader();`);
  await delay(300);
  assert.deepEqual(trackingRequests,[], 'remote opt-out blocks img, CSS URL, table background and image-set');
  assert(await evaluate(`!!$('reader').querySelector('[data-action="remote"]')`));
  await evaluate(`$('reader').querySelector('[data-action="remote"]').click()`);
  for(let attempt=0;attempt<30&&trackingRequests.length<3;attempt++)await delay(50);
  assert.deepEqual([...new Set(trackingRequests)].sort(),['/wave1-tracker/css','/wave1-tracker/img','/wave1-tracker/table']);
  assert(!trackingRequests.includes('/wave1-tracker/image-set'),'unsupported image functions remain discarded after opt-in');
  await evaluate(`state.email=wave1Original;state.prefs.images=wave1OriginalImages;state.remoteAllowed={};renderReader();`);
  assert.equal(await evaluate('document.getElementById("list-page-status").textContent'),'1–200 / 4,479 downloaded');
  assert(await evaluate('document.getElementById("list-coverage").hidden'));
  // Real hit testing across the Sync gap, wheel containment, and keyboard scrolling.
  await evaluate(`state.accounts=Array.from({length:18},(_,i)=>({id:'body-'+i,email:'body-'+i+'@example.invalid'}));
    state.bodySync={session:'browser-fixture',startedAt:1,sequence:1,horizonDays:0,accounts:state.accounts.map(a=>({accountId:a.id,state:'limited',reason:'source-limit'}))};paintBodySyncStatus();`);
  const syncPoint = await evaluate(`(()=>{const r=$('refresh').getBoundingClientRect();return {x:r.left+r.width/2,y:r.top+r.height/2,bottom:r.bottom};})()`);
  await cdp('Input.dispatchMouseEvent',{type:'mouseMoved',x:syncPoint.x,y:syncPoint.y});await delay(80);
  await cdp('Input.dispatchMouseEvent',{type:'mouseMoved',x:syncPoint.x,y:syncPoint.bottom+3});await delay(80);
  assert(await evaluate(`$('body-sync').getBoundingClientRect().width>100`),'the hover bridge keeps the activity panel open');
  const tipPoint=await evaluate(`(()=>{const r=document.querySelector('.body-sync-scroll').getBoundingClientRect();return {x:r.left+r.width/2,y:r.top+60};})()`);
  await cdp('Input.dispatchMouseEvent',{type:'mouseMoved',...tipPoint});await delay(80);
  assert(await evaluate(`!!document.elementFromPoint(${tipPoint.x},${tipPoint.y}).closest('#body-sync')`),'the tooltip is not clipped by its parent');
  await cdp('Input.dispatchMouseEvent',{type:'mouseWheel',...tipPoint,deltaX:0,deltaY:180});await delay(200);
  assert(await evaluate(`document.querySelector('.body-sync-scroll').scrollTop>0`),'wheel scrolls the body activity');
  const bodyScroll=await evaluate(`document.querySelector('.body-sync-scroll').scrollTop`);
  await evaluate(`paintBodySyncStatus()`);
  assert.equal(await evaluate(`document.querySelector('.body-sync-scroll').scrollTop`),bodyScroll,'activity updates preserve scroll position');
  assert.equal(await evaluate(`getComputedStyle(document.querySelector('.body-sync-scroll')).overscrollBehaviorY`),'contain');
  await evaluate(`document.querySelector('.body-sync-scroll').scrollTop=100000;`);
  const listScroll=await evaluate(`$('message-list').scrollTop`);
  await cdp('Input.dispatchMouseEvent',{type:'mouseWheel',...tipPoint,deltaX:0,deltaY:500});await delay(200);
  assert.equal(await evaluate(`$('message-list').scrollTop`),listScroll,'wheel at the panel boundary leaves the message list still');
  await shot('body-sync-scrolled');
  await cdp('Input.dispatchMouseEvent',{type:'mouseMoved',x:2,y:2});
  await evaluate(`$('refresh').focus()`);
  const key=async(key,code,windowsVirtualKeyCode,text)=>{const extra=text?{text}:{};await cdp('Input.dispatchKeyEvent',{type:'keyDown',key,code,windowsVirtualKeyCode,...extra});await cdp('Input.dispatchKeyEvent',{type:'keyUp',key,code,windowsVirtualKeyCode,...extra});};
  await key('Tab','Tab',9);
  assert(await evaluate(`document.activeElement.classList.contains('body-sync-scroll')`),'Tab enters the scroll area');
  await evaluate(`document.activeElement.scrollTop=0`);await key('ArrowDown','ArrowDown',40);await delay(200);
  assert(await evaluate(`document.activeElement.classList.contains('body-sync-scroll') && document.activeElement.scrollTop>0`),'arrow keys scroll without moving the mailbox cursor');
  await key('Tab','Tab',9);
  assert.equal(await evaluate(`$('body-sync').getBoundingClientRect().width`),1,'description is visually clipped after focus and hover leave');
  assert.equal(await evaluate(`$('refresh').getAttribute('aria-describedby')`),'body-sync-label');
  await evaluate(`state.bodySync.accounts[0]={accountId:'body-0',state:'error',reason:'incomplete',canOpenIncomplete:true};paintBodySyncStatus();
    globalThis.savedBodyCall=call;globalThis.savedBodyReader=openSenderReader;globalThis.bodyOpened=null;
    call=async()=>({accountId:'body-0',messageId:'synthetic-body'});openSenderReader=async row=>{globalThis.bodyOpened=row;};$('refresh').focus();`);
  await key('Tab','Tab',9); await key('Tab','Tab',9);
  assert.equal(await evaluate(`document.activeElement.textContent`),'View incomplete message');
  await key('Enter','Enter',13,'\r');
  for(let attempt=0;attempt<30&&!(await evaluate(`bodyOpened`));attempt++)await delay(50);
  assert.deepEqual(await evaluate(`bodyOpened`),{id:'synthetic-body',accountId:'body-0'});
  await evaluate(`call=savedBodyCall;openSenderReader=savedBodyReader;`);
  await evaluate(`state.accounts=fixtureAccounts;state.bodySync=null;paintBodySyncStatus();
    globalThis.undoFixture=Array.from({length:20},(_,i)=>({opId:'browser-'+i,messageId:'m-'+i,subject:'Synthetic change '+i,from:'Sender',action:'archive'}));
    startRemovalSession('Archive: 20 completed.',undoFixture.map(i=>i.opId),false,undoFixture);openUndoDetails();setUndoDetailChecks(true);
    $('undo-details-list').querySelector('input').focus();paintUndoControls();`);
  assert.equal(await evaluate(`document.activeElement.value`),'browser-0');
  assert.equal(await evaluate(`$('undo-details-selected').textContent`),'Undo selected (20)');
  assert.equal(await evaluate(`statusCollapseTimer`),0);
  await key('Escape','Escape',27);
  assert.equal(await evaluate(`document.activeElement.id`),'undo-details');
  assert(await evaluate(`$('undo-details-popover').hidden`));
  await evaluate(`openUndoDetails()`);
  await cdp('Emulation.setDeviceMetricsOverride',{width:720,height:500,deviceScaleFactor:1,mobile:false});
  assert(await evaluate(`(()=>{const r=$('undo-details-popover').getBoundingClientRect();return r.top>=0 && r.bottom<=innerHeight;})()`),'Details fits a short window');
  await shot('undo-details-short');
  await evaluate(`closeUndoDetails(false);clearUndo();showStatus('');paintFeatureCatalog();showFeatures();`);
  assert.match(await evaluate(`$('features-catalog').textContent`),/Limited.*No action needed/);
  assert.match(await evaluate(`$('features-catalog').textContent`),/Escape.*focus.*pending/);
  await shot('features-undo-body-sync');
  await evaluate(`showMail();renderList();`);
  await cdp('Emulation.setDeviceMetricsOverride',{width:1440,height:1000,deviceScaleFactor:1,mobile:false});
  const track=await evaluate('(()=>{const r=document.getElementById("message-list").getBoundingClientRect();return {x:r.right-6,y:r.top+12};})()');
  await cdp('Input.dispatchMouseEvent',{type:'mousePressed',...track,button:'left',clickCount:1});await delay(100);
  await cdp('Input.dispatchMouseEvent',{type:'mouseMoved',x:track.x,y:track.y+100,button:'left',buttons:1});await delay(100);
  await cdp('Input.dispatchMouseEvent',{type:'mouseReleased',x:track.x,y:track.y+100,button:'left',clickCount:1});
  await delay(100);assert(await evaluate('document.getElementById("message-list").scrollTop>0'),'scrollbar thumb is draggable');
  await evaluate('document.getElementById("message-list").scrollTop=0');
  await evaluate('document.getElementById("select-visible").focus()');
  await cdp('Input.dispatchKeyEvent',{type:'keyDown',key:' ',code:'Space',windowsVirtualKeyCode:32});await cdp('Input.dispatchKeyEvent',{type:'keyUp',key:' ',code:'Space',windowsVirtualKeyCode:32});
  assert.equal(await evaluate('fixture.state.selectedIds.length'),200);await shot('selection');
  await evaluate('document.getElementById("select-visible").click()');assert.equal(await evaluate('fixture.state.selectedIds.length'),0);
  await evaluate('document.querySelector(".row-check").click()');assert(await evaluate('document.getElementById("select-visible").indeterminate'));
  await evaluate('document.getElementById("list-filter").value="Project";document.getElementById("list-filter").dispatchEvent(new Event("input"))');
  for(let attempt=0;attempt<30&&await evaluate('state.listLoading||!!listFilterTimer');attempt++)await delay(50);
  await evaluate('document.getElementById("select-visible").click()');
  assert.equal(await evaluate('fixture.state.selectedIds.length'),67);
  await evaluate('document.getElementById("filter-chip").click()');
  for(let attempt=0;attempt<30&&await evaluate('state.listLoading||!!listFilterTimer');attempt++)await delay(50);
  await evaluate('document.getElementById("list-next").click()');
  for(let attempt=0;attempt<30&&await evaluate('state.listLoading||fixture.state.listOffset!==200');attempt++)await delay(50);
  assert.equal(await evaluate('fixture.state.listOffset'),200);assert.equal(await evaluate('fixture.state.selectedIds.length'),0);
  assert.equal(await evaluate('document.getElementById("list-page-status").textContent'),'201–400 / 4,479 downloaded');await shot('page-two');
  await evaluate('document.getElementById("list-sync-more").click()');await delay(100);assert(await evaluate('fixtureCalls.some(c=>c.channel==="mail:listFromNetwork"&&c.p.offset===200)'));
  await evaluate('fixture.sync("syncing")');assert(await evaluate('document.getElementById("refresh").disabled && document.getElementById("list-sync-more").disabled'));await shot('syncing');
  await evaluate('fixture.sync("paused")');assert(!(await evaluate('document.getElementById("refresh").disabled')));
  await evaluate('fixture.state.listSyncDone=true;fixture.paint()');assert(await evaluate('document.getElementById("list-sync-more").hidden'));
  await evaluate('fixture.state.query="sample";fixture.paint()');assert(await evaluate('document.getElementById("list-paging").hidden'));
  await evaluate('fixture.state.query="";fixture.state.view="log";fixture.paint()');assert(await evaluate('document.getElementById("sync-control").parentElement.id==="page-refresh-slot"'));
  await evaluate('fixture.state.view="mail";fixture.state.listSyncDone=false;fixture.sync("done")');
  await cdp('Emulation.setEmulatedMedia',{features:[{name:'forced-colors',value:'active'},{name:'prefers-reduced-motion',value:'reduce'}]});await shot('high-contrast');
  assert.equal(await evaluate('getComputedStyle(document.getElementById("message-list")).scrollbarColor'),'auto');
  await cdp('Emulation.setEmulatedMedia',{features:[]});
  await evaluate('document.querySelectorAll("#list-chips button")[1].click()');await delay(200);
  assert.equal(await evaluate('fixture.state.folderId'),'sent');assert.equal(await evaluate('fixture.state.listOffset'),0);
  await evaluate('document.querySelector(`button.folder[data-account-id="beta"][data-folder-id="inbox"]`).click()');await delay(200);
  assert.equal(await evaluate('fixture.state.accountId'),'beta');
  assert(await evaluate('fixture.state.emails.every(e=>e.accountId==="beta" && e.folderId==="inbox")'));

  await evaluate('document.querySelector(`button.folder[data-account-id="alpha"][data-folder-id="drafts"]`).click()');
  for(let attempt=0;attempt<30&&!(await evaluate(`fixture.state.accountId==='alpha'&&fixture.state.folderId==='drafts'&&!!document.querySelector('.message-row button.message')`));attempt++)await delay(50);
  await evaluate(`document.querySelector('.message-row button.message').click()`);
  for(let attempt=0;attempt<30&&!(await evaluate(`fixture.state.email?.isDraft===true&&!!document.querySelector('#reader .compact-reader')`));attempt++)await delay(50);
  for(const width of [1440,720]){
    await cdp('Emulation.setDeviceMetricsOverride',{width,height:1000,deviceScaleFactor:1,mobile:false});
    await delay(100);
    const draftBar=await evaluate(`(()=>{
      const bar=document.querySelector('#reader > .reader-actions.compact-reader');
      const resume=bar?.querySelector(':scope > button[data-action="resume-draft"]');
      const viewOpen=bar?.querySelector('#compact-reader-view-open');
      const moreOpen=bar?.querySelector('#compact-reader-more-open');
      const morePopup=document.getElementById('compact-reader-more');
      const reuse=[...(morePopup?.querySelectorAll('button')||[])].find(b=>b.textContent.includes('New message from draft'));
      if(!bar||!resume||!viewOpen||!moreOpen||!reuse)return null;
      const r=resume.getBoundingClientRect(),vr=viewOpen.getBoundingClientRect(),mr=moreOpen.getBoundingClientRect(),br=bar.getBoundingClientRect();
      const hit=document.elementFromPoint(r.left+r.width/2,r.top+r.height/2);
      return {
        text:resume.textContent,
        visible:resume.checkVisibility(),
        inMore:morePopup.contains(resume),
        reuseInMore:morePopup.contains(reuse),
        reuseHiddenBeforeOpen:!reuse.checkVisibility(),
        beforeViewMore:r.right<=vr.left+1&&vr.right<=mr.left+1,
        insideBar:r.left>=br.left-0.5&&r.right<=br.right+0.5&&r.height>0&&r.width>0,
        hitSelf:hit===resume||resume.contains(hit),
      };
    })()`);
    assert(draftBar,`Drafts reader toolbar check failed at width ${width}`);
    assert.equal(draftBar.text,'Resume draft');
    assert.equal(draftBar.visible,true);
    assert.equal(draftBar.inMore,false);
    assert.equal(draftBar.reuseInMore,true);
    assert.equal(draftBar.reuseHiddenBeforeOpen,true);
    assert.equal(draftBar.beforeViewMore,true);
    assert.equal(draftBar.insideBar,true);
    assert.equal(draftBar.hitSelf,true);
  }
  await cdp('Emulation.setDeviceMetricsOverride',{width:1440,height:1000,deviceScaleFactor:1,mobile:false});
  await delay(100);
  const resumePoint=await evaluate(`(()=>{const r=document.querySelector('#reader > .reader-actions > button[data-action="resume-draft"]').getBoundingClientRect();return {x:r.left+r.width/2,y:r.top+r.height/2};})()`);
  await cdp('Input.dispatchMouseEvent',{type:'mousePressed',...resumePoint,button:'left',clickCount:1});
  await cdp('Input.dispatchMouseEvent',{type:'mouseReleased',...resumePoint,button:'left',clickCount:1});
  for(let attempt=0;attempt<40&&!(await evaluate(`document.getElementById('compose')?.open&&!state.composeInitializing`));attempt++)await delay(50);
  assert.equal(await evaluate(`document.getElementById('compose')?.open`),true);
  assert.equal(await evaluate(`state.composeMeta?.ordinaryDraftResume`),true);
  assert.equal(await evaluate(`state.draftId`),'alpha:drafts:0');
  await evaluate(`document.getElementById('compose').close()`);

 }
 await cdp('Emulation.setDeviceMetricsOverride',{width:720,height:1000,deviceScaleFactor:1,mobile:false});await shot('narrow');
 if(revised){assert(await evaluate('document.documentElement.scrollWidth<=innerWidth'));assert(await evaluate('document.getElementById("message-list").clientHeight>=64'));}
 assert.deepEqual(errors,[]);fs.writeFileSync(path.join(output,'results.json'),JSON.stringify({source:root,revised,errors,checks:revised?'Sync hover bridge, wheel/keyboard scrolling and containment, description clipping, Undo focus/selection/short window, rendered Features; keyboard Space selection, tri-state, filter, pagination, history loading, busy/paused/completed sync, search, refresh relocation, high contrast, narrow overflow':'baseline screenshots'},null,2));
 console.log('Inbox browser QA passed: '+output);
})().catch(e=>{console.error(e);process.exitCode=1;}).finally(async()=>{socket?.close();await browserSession?.close();server.close();});
