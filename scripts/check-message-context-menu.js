// Synthetic renderer/IPC regressions. Never connect to a mailbox.
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");
const tick = () => new Promise(resolve => setTimeout(resolve, 10));

function fixture(t) {
  const window = new JSDOM(fs.readFileSync(require.resolve("../renderer/index.html"), "utf8"), { url: "https://fixture.invalid" }).window;
  t.after(() => window.close());
  window.HTMLDialogElement.prototype.showModal = function () { this.setAttribute("open", ""); };
  window.HTMLDialogElement.prototype.close = function () { this.removeAttribute("open"); this.dispatchEvent(new window.Event("close")); };
  window.HTMLElement.prototype.scrollIntoView = function () {};
  window.morrow = {};
  const vm = require("node:vm");
  const ui = renderer({ window, document: window.document, localStorage: window.localStorage, Event: window.Event, Node: window.Node });
  vm.runInContext(fs.readFileSync(require.resolve("../renderer/spam-block.js"), "utf8"), ui.context);
  ui.run(`
    state.accounts=['a','b'].map(id=>({id,email:id+'@fixture.invalid',platform:'imap',imapSmtpProfile:'custom',
      imapUsername:id+'@fixture.invalid',authKind:'password',mailTransport:'imap',bodyEpoch:1,bodyVersion:0,
      imapSmtpCustom:{imap:{host:'imap.fixture.invalid',port:993,tls:true},smtp:{host:'smtp.fixture.invalid',port:465,tls:true}},
      folders:{primary:[{id:'INBOX',name:'Inbox',wellKnownName:'inbox'},{id:'Archive',name:'Archive',wellKnownName:'archive'},{id:'Trash',name:'Trash',wellKnownName:'deleteditems'}],more:[]}}));
    state.localAccount={id:LOCAL_ACCOUNT_ID,folders:{primary:[{id:'local-folder:archive',name:'Archive'}],more:[]}};
    state.emails=[{id:'clicked',accountId:'a',folderId:'INBOX',from:'Sender <sender@fixture.invalid>',fromAddress:'sender@fixture.invalid',subject:'Synthetic clicked row',unread:true},
      {id:'selected',accountId:'b',folderId:'INBOX',from:'Preview <preview@fixture.invalid>',fromAddress:'preview@fixture.invalid',subject:'Synthetic preview',unread:false,isStarred:true},
      {id:'second',accountId:'b',folderId:'INBOX',from:'Second <second@fixture.invalid>',fromAddress:'second@fixture.invalid',subject:'Synthetic second selection',unread:true}];
    state.email=state.emails[1]; state.accountId='b'; state.folderId='INBOX'; state.selectedIds=['selected'];
    globalThis.hits=[]; showStatus=(text,error)=>hits.push({status:text,error});
    bulkSetRead=async(isRead,rows)=>hits.push({action:'read',isRead,items:rows.map(row=>[row.id,row.accountId])});
    bulkStar=async(isStarred,rows)=>hits.push({action:'star',isStarred,items:rows.map(row=>[row.id,row.accountId])});
    queueBulkRemoval=(label,calls,rows)=>hits.push({action:'remove',label,calls,ids:rows.map(row=>row.id)});
    askConfirm=async()=>({ok:true});
    loadLocalFolders=async()=>{};
    window.morrowSpamBlock?.wire?.({
      call, state, foldersOf, canonicalFolderRole, accountLabel, isLocalMail, isReaderWindow,
      contextAccountProof, openDialog, closeDialog, openBrain, showBrainPane, showStatus, loadList,
      beginRemovalRequest, finishRemoval, renderReader, invalidateReaderOpen, stampLabelIds,
      providerPayloadFor, providerLabelTree, showGmailSpamUndo: () => {},
    });
    wireOrganize();
  `);
  for (const [id, accountId] of [["clicked", "a"], ["selected", "b"], ["second", "b"]]) {
    const row = window.document.createElement("div"); row.className = "message-row";
    Object.assign(row.dataset, { emailId: id, accountId, folderId: "INBOX" });
    const button = window.document.createElement("button"); button.className = "message"; button.textContent = id;
    row.append(button); window.document.getElementById("messages").append(row);
  }
  return { ui, window, document: window.document,
    open(id = "clicked") { window.document.querySelector(`[data-email-id="${id}"] button`).dispatchEvent(new window.MouseEvent("contextmenu", { bubbles: true, cancelable: true, button: 2, clientX: 25, clientY: 25 })); },
    action(label) { return [...window.document.querySelectorAll('#organize-menu [role="menuitem"]')].find(button => button.textContent === label); } };
}

test("row menu captures the clicked account/message, has ordered capabilities and restores keyboard focus", async t => {
  const f = fixture(t); f.open(); await tick();
  assert.deepEqual([...f.document.querySelectorAll('#organize-menu [role="menuitem"]')].map(node => node.textContent),
    ['Move to folder…','Move / Copy to other mailbox…','Labels…','Mark as read','Star','Move to trash','Archive','Save original EML…','More from this sender','Mark as spam…','Block sender…']);
  assert.equal(f.action('More from this sender').disabled, false);
  assert.equal(f.action('Labels…').disabled, true);
  assert.match(f.action('Labels…').title, /uses folders/);
  assert.deepEqual(Array.from(f.ui.run('state.selectedIds')), ['selected']);
  assert.equal(f.ui.run('state.email.id'), 'selected', 'context click does not open or mark another message read');
  f.action('Move to folder…').dispatchEvent(new f.window.KeyboardEvent('keydown', {key:'ArrowDown',bubbles:true}));
  assert.equal(f.document.activeElement, f.action('Move / Copy to other mailbox…'));
  f.document.activeElement.dispatchEvent(new f.window.KeyboardEvent('keydown', {key:'ArrowDown',bubbles:true}));
  assert.equal(f.document.activeElement, f.action('Mark as read'), 'disabled labels is skipped');
  f.document.activeElement.dispatchEvent(new f.window.KeyboardEvent('keydown', {key:'End',bubbles:true}));
  assert.equal(f.document.activeElement, f.action('Block sender…'));
  f.document.activeElement.dispatchEvent(new f.window.KeyboardEvent('keydown', {key:'Home',bubbles:true}));
  assert.equal(f.document.activeElement, f.action('Move to folder…'));
  f.document.activeElement.dispatchEvent(new f.window.KeyboardEvent('keydown', {key:'Escape',bubbles:true}));
  const clicked = f.document.querySelector('[data-email-id="clicked"] button');
  assert.equal(f.document.activeElement, clicked);
  clicked.dispatchEvent(new f.window.KeyboardEvent('keydown', {key:'F10',shiftKey:true,bubbles:true,cancelable:true}));
  await tick(); f.action('Mark as read').click(); await tick();
  assert.equal(f.ui.run('hits[0].action'), 'read');
  assert.deepEqual(Array.from(f.ui.run('hits[0].items[0]')), ['clicked', 'a']);
  f.open(); f.ui.run("state.accountId='b'; state.selectedIds=['second']; state.email=state.emails[2]");
  f.action('Star').click(); await tick();
  assert.deepEqual(Array.from(f.ui.run('hits[1].items[0]')), ['clicked', 'a']);
  f.open(); f.ui.run("state.accounts[0].bodyEpoch=2"); f.action('Star').click(); await tick();
  assert.match(f.ui.run('hits.at(-1).status'), /mailbox changed/);
  assert.equal(f.ui.run("hits.filter(row=>row.action==='star').length"), 1);
});

test("selection callbacks keep reviewed IDs and Trash never uses permanent batch deletion or thread expansion", async t => {
  const f = fixture(t);
  f.ui.run("state.selectedIds=['selected','second']; state.prefs.conversation=true; state.emails[1].threadId='conversation'");
  f.open('selected'); f.ui.run("state.selectedIds=['clicked']; state.email=state.emails[0]");
  f.action('Mark as read').click(); await tick();
  assert.deepEqual(Array.from(f.ui.run('hits[0].items'), row => Array.from(row)), [['selected','b'],['second','b']]);
  f.open(); f.action('Move to trash').click(); await tick();
  assert.equal(f.ui.run('hits[1].calls.length'), 1);
  assert.equal(f.ui.run('hits[1].calls[0].channel'), 'mail:delete');
  assert.equal(f.ui.run('hits[1].calls[0].params.moveToTrashOnly'), true);
  assert.equal(f.ui.run('hits[1].calls[0].params.emailId'), 'clicked');
  assert.equal(f.ui.run('hits[1].calls[0].params.accountId'), 'a');
  assert.equal(f.ui.run('hits[1].calls[0].params.threadId'), undefined);
  f.ui.run("state.emails[0].folderId='Trash'"); f.open();
  assert.equal(f.action('Move to trash').disabled, true);
  assert.match(f.action('Move to trash').title, /never deletes permanently/);
});

test("confirmation and Local transfer survive navigation but reject replaced sources and an unreviewed remote destination", async t => {
  const f = fixture(t);
  f.ui.run("askConfirm=()=>new Promise(resolve=>globalThis.confirmLater=resolve)");
  f.open(); f.action('Move to trash').click(); await tick();
  f.ui.run("state.accounts[0].bodyEpoch=7; confirmLater({ok:true})"); await tick();
  assert.equal(f.ui.run("hits.filter(row=>row.action==='remove').length"), 0);
  assert.match(f.ui.run('hits.at(-1).status'), /mailbox changed while confirmation/);
  await f.ui.run("openLocalTransfer([state.emails[0]],'copy')");
  const accounts = f.document.getElementById('local-transfer-account');
  assert.equal(accounts.value, f.ui.run('LOCAL_ACCOUNT_ID'));
  assert.equal(accounts.options.length, 3);
  assert.equal(accounts.options[1].disabled, false);
  assert.equal(accounts.options[2].disabled, false);
  assert.match(f.document.getElementById('local-transfer-capability').textContent, /Local Folders is available/);
  f.ui.run("call=async(channel,params)=>{hits.push({channel,params});return {status:'copied'}}; renderAccounts=async()=>{}; loadList=async()=>{};");
  accounts.value='b'; await f.ui.run('commitLocalTransfer()');
  assert.equal(f.ui.run('hits.some(row=>row.channel)'), false);
  assert.match(f.document.getElementById('local-transfer-status').textContent, /Choose an enabled destination/);
  accounts.value = f.ui.run('LOCAL_ACCOUNT_ID');
  f.ui.run("state.accountId='b'; state.selectedIds=['selected']; state.email=state.emails[1]");
  await f.ui.run('commitLocalTransfer()');
  assert.equal(f.ui.run('hits.at(-2).channel'), 'mail:transferToLocal');
  assert.equal(f.ui.run('hits.at(-2).params.emailId'), 'clicked');
  assert.equal(f.ui.run('hits.at(-2).params.accountId'), 'a');
  assert.equal(f.ui.run('hits.at(-2).params.mode'), 'copy');
  assert.equal(f.ui.run('hits.at(-2).params.contextOwners[0].bodyEpoch'), 7);
  assert.equal(f.ui.run('hits.at(-2).params.contextOwners[0].emailId'), 'clicked');
});

test("transfer keeps the captured production owner across login, server, TLS and generation changes", async t => {
  for (const mutation of ["account.imapUsername='different@fixture.invalid'", "account.imapSmtpCustom.imap.host='other.fixture.invalid'",
    "account.imapSmtpCustom.imap.port=1993", "account.imapSmtpCustom.imap.tls=false", "account.authKind='oauth2'", "account.bodyEpoch++"]) {
    const f=fixture(t);
    await f.ui.run("openLocalTransfer([state.emails[0]],'copy')");
    f.ui.run(`call=async()=>{throw new Error('Stale transfer reached IPC')}; {const account=state.accounts[0]; ${mutation};}`);
    await f.ui.run('commitLocalTransfer()');
    assert.match(f.document.getElementById('local-transfer-status').textContent,/source mailbox changed/,mutation);
    assert.equal(f.ui.run('localTransfer.messages[0].contextOwner.bodyEpoch'),1,'review cannot recapture a newer epoch');
  }
});

test("folder and label confirmation preserve captured owner proofs", async t => {
  for (const action of [
    "applyPickedMove(review.rows,'imap','Archive','Archive',review.current)",
    "applyLabelPlans({bulk:true,messages:review.rows,contextCurrent:review.current,labels:[{id:'synthetic-label',name:'Label'}],plans:[{email:review.rows[0],addLabelIds:['synthetic-label'],removeLabelIds:[]}]})",
  ]) {
    const f=fixture(t);
    f.ui.run("globalThis.review=contextMessages([state.emails[0]]); state.selectedIds=[]; askConfirm=()=>new Promise(resolve=>globalThis.confirmLater=resolve); call=async()=>{throw new Error('Stale review reached IPC')}");
    const pending=f.ui.run(action);
    f.ui.run("state.accounts[0].imapSmtpCustom.imap.port=1993; confirmLater({ok:true})");
    await assert.rejects(pending,/mailbox changed while confirmation/);
    assert.equal(f.ui.run('review.rows[0].contextOwner.bodyEpoch'),1);
  }
});

test("More from this sender captures clicked address, disables when missing, and stays absent in Local Folders", async t => {
  const f = fixture(t);
  f.ui.run("loadList=async(net,off,opt)=>{hits.push({action:'loadList',senderFilter:state.senderFilter,cacheOnly:!!opt?.cacheOnly})}");
  f.open('clicked'); await tick();
  assert.equal(f.ui.run('state.email.id'), 'selected');
  f.action('More from this sender').click(); await tick();
  assert.equal(f.ui.run('state.senderFilter'), 'sender@fixture.invalid');
  assert.equal(f.ui.run('state.email.id'), 'selected', 'filtering does not mutate open message');
  assert.equal(f.ui.run('hits.at(-1).cacheOnly'), true);

  f.ui.run("state.emails[0].from='No Address'; state.emails[0].fromAddress=''");
  f.open('clicked'); await tick();
  assert.equal(f.action('More from this sender').disabled, true);
  assert.match(f.action('More from this sender').title, /no sender email address/i);

  f.ui.run("state.emails.push({id:'loc-1',accountId:LOCAL_ACCOUNT_ID,folderId:'local-folder:archive',from:'Sender <sender@fixture.invalid>',fromAddress:'sender@fixture.invalid',subject:'Local copy'})");
  const row = f.document.createElement('div'); row.className = 'message-row';
  Object.assign(row.dataset, { emailId: 'loc-1', accountId: f.ui.run('LOCAL_ACCOUNT_ID'), folderId: 'local-folder:archive' });
  const btn = f.document.createElement('button'); btn.className = 'message'; btn.textContent = 'loc-1';
  row.append(btn); f.document.getElementById('messages').append(row);
  f.open('loc-1'); await tick();
  assert.equal(f.action('More from this sender'), undefined, 'Local Folders omits More from this sender');
});

test("sender filter works in All Inboxes after visiting Local Folders and stays blocked in Local Folders", async t => {
  const f = fixture(t);
  f.ui.run(`
    loadList=async(net,off,opt)=>{hits.push({action:'loadList',senderFilter:state.senderFilter,allInbox:state.allInbox,accountId:state.accountId,cacheOnly:!!opt?.cacheOnly})};
    renderAccounts=()=>{}; renderReader=()=>{}; syncRemove=()=>{}; loadSnoozed=async()=>{};
    state.accountId=LOCAL_ACCOUNT_ID; state.folderId='local-folder:archive'; state.allInbox=false; state.outbox=false; state.query='';
  `);
  // Real Local Folders background stays isolated (including cross-account connected message row).
  assert.equal(f.ui.run('senderFilterAvailable()'), false);
  const localReq = f.ui.run(`mailListRequest({allInbox:false,accountId:LOCAL_ACCOUNT_ID,folderId:'local-folder:archive',senderFilter:'sender@fixture.invalid'})`);
  assert.equal(localReq.params.exactSender, undefined);
  f.open('clicked'); await tick();
  assert.equal(f.action('More from this sender').disabled, true);
  assert.match(f.action('More from this sender').title, /All Account Mail|account folder/i);
  await f.ui.run(`applySenderFilter('sender@fixture.invalid')`);
  assert.equal(f.ui.run('state.senderFilter'), '');
  assert.equal(f.ui.run('hits.length'), 0);

  // Switching to All Inboxes while state.accountId is still LOCAL_ACCOUNT_ID enables exactSender.
  f.ui.run(`state.allInbox=true; state.allInboxFolder='inbox'; state.allInboxUnreadOnly=false; state.allInboxStarredOnly=false;`);
  assert.equal(f.ui.run('senderFilterAvailable()'), true);
  const aggReq = f.ui.run(`mailListRequest({allInbox:true,accountId:LOCAL_ACCOUNT_ID,senderFilter:'sender@fixture.invalid'})`);
  assert.equal(aggReq.params.exactSender, 'sender@fixture.invalid');
  assert.equal(aggReq.params.cacheOnly, true);
  f.open('clicked'); await tick();
  assert.equal(f.action('More from this sender').disabled, false);
  f.action('More from this sender').click(); await tick();
  assert.equal(f.ui.run('state.senderFilter'), 'sender@fixture.invalid');
  assert.equal(f.ui.run('hits.at(-1).cacheOnly'), true);

  // Re-clicking All Inboxes clears active senderFilter and reloads full list.
  const aggCallsBefore = f.ui.run(`hits.filter(h=>h.action==='loadList').length`);
  f.ui.run(`loadedFolderListGen=listGen; state.listScope=currentMailListScope(); state.searchAccountId='';`);
  await f.ui.run(`selectAggregateMail('inbox')`);
  assert.equal(f.ui.run('state.senderFilter'), '');
  assert.equal(f.ui.run(`hits.filter(h=>h.action==='loadList').length`), aggCallsBefore + 1);

  // Re-clicking the same account folder clears active senderFilter and reloads full list.
  f.ui.run(`state.allInbox=false; state.accountId='a'; state.folderId='INBOX'; state.senderFilter='sender@fixture.invalid'; state.listScope=currentMailListScope(); loadedFolderListGen=listGen; state.loadedListFilter='';`);
  const folderCallsBefore = f.ui.run(`hits.filter(h=>h.action==='loadList').length`);
  await f.ui.run(`selectFolderFromControl('a', 'INBOX')`);
  assert.equal(f.ui.run('state.senderFilter'), '');
  assert.ok(f.ui.run(`hits.filter(h=>h.action==='loadList').length`) > folderCallsBefore);
  assert.equal(f.ui.run(`hits.filter(h=>h.action==='loadList').at(-1).senderFilter`), '');
});
