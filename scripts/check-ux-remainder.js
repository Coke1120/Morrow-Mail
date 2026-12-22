// Real renderer workflow functions with synthetic DOM/IPC; no provider or credentials.
const assert = require('node:assert/strict');
const {renderer} = require('./check-ux-workflows');
async function run() {
  const nodes = new Map();
  const get = id => {
    if (!nodes.has(id)) nodes.set(id,{value:'',type:'text',textContent:'',open:false,hidden:false,checked:false,children:[],options:[],classList:{toggle(){}},focus(){},scrollIntoView(){},setAttribute(){},replaceChildren(...items){this.children=items;this.options=items;},append(...items){this.children.push(...items);this.options=this.children;}});
    return nodes.get(id);
  };
  const ui = renderer({document:{getElementById:get,createElement:()=>({})}});
  ui.run(`state.accounts=[{id:'a',email:'alpha@example.invalid',platform:'imap'},{id:'b',email:'beta@example.invalid',platform:'imap'}];state.accountId='a';state.settingsAccountId='b';`);
  assert.equal(ui.run('settingsAccount().id'),'b');
  get('settings').open=true;
  assert.equal(ui.run('signatureAccount().id'),'b');
  ui.run(`state.composeMeta={accountId:'a'}`);get('compose').open=true;
  assert.equal(ui.run('signatureAccount().id'),'b','Settings signatures retain explicit mailbox even with compose behind Settings');
  ui.run(`oooBaseline=oooSnapshot();askConfirm=async()=>({ok:false});`);
  get('ooo-message').value='Unsaved Beta reply';
  assert.equal(await ui.run(`changeSettingsMailbox('a')`),false);
  assert.equal(ui.run('state.settingsAccountId'),'b');
  assert.equal(get('ooo-message').value,'Unsaved Beta reply');
  ui.run(`globalThis.pending={};call=async(_channel,payload)=>new Promise(resolve=>{pending[payload.accountId]=resolve;});paintVacation=data=>{vacationCache=data;};setOooStatus=()=>{};`);
  const old=ui.run('loadVacation()');ui.run(`state.settingsAccountId='a'`);const current=ui.run('loadVacation()');
  ui.run(`pending.a({accountId:'a',settings:{mode:'disabled'}})`);await current;
  ui.run(`pending.b({accountId:'b',settings:{mode:'always'}})`);await old;
  assert.equal(ui.run('vacationCache.accountId'),'a','stale OOO response cannot retarget the editor');
  assert.match(ui.run(`vacationSummary(null)`),/unknown/);
  assert.match(ui.run(`vacationSummary({supported:true,requiresReconnect:true})`),/permission/);
  assert.match(ui.run(`vacationSummary({supported:true,settings:{mode:'disabled'}})`),/off/);
  assert.match(ui.run(`vacationSummary({provider:'imap',supported:true,settings:{mode:'scheduled',start:'2099-01-02T10:00:00Z',end:'2099-01-03T10:00:00Z'}})`),/2099-01-02 00:00 UTC.*2099-01-04 00:00 UTC/);
  assert.match(ui.run(`runModeLabel({schedule:'interval',everyMinutes:30,nextRunAt:'2099-01-01T08:00:00Z'})`),/Scheduled.*Next run.*open.*relaunch/);
  assert.doesNotMatch(ui.run(`runModeLabel({schedule:'paused',nextRunAt:'2099-01-01T08:00:00Z'})`),/Next run/);
  assert.match(ui.run(`runModeLabel({schedule:'disabled'})`),/On demand/);
  ui.run(`globalThis.calls=[];call=async(channel,params)=>{calls.push({channel,params});return {email:{id:'source',accountId:'b',from:'Sender <sender@example.invalid>',subject:'Original',textBody:'Source'}};};`);
  const description={textContent:''};ui.context.description=description;
  await ui.run(`describeDraftSource(description,{messageId:'source',accountId:'b',to:'wrong@example.invalid'})`);
  assert.match(description.textContent,/beta@example.invalid.*\nSource: Original.*\nAction: Review reply draft.*\nTo: Sender <sender@example.invalid>/);
  assert.doesNotMatch(description.textContent,/wrong@example.invalid/);
  await ui.run(`confirmProposal({id:'p',accountId:'b',messageId:'source',labelName:'Archive'})`);
  assert.equal(ui.run(`calls.filter(row=>row.channel!=='mail:openEmail').length`),0,'canceled proposal confirmation makes no provider call');
  assert.equal(ui.run('updateView({}).status'),'Updates have not been checked yet.');
  assert.equal(ui.run('updateView({}).attention'),false);
  assert.equal(ui.run(`updateView({lastCheckedAt:'2026-10-18T08:00:00Z'}).status`),'Up to date.');
  assert.equal(ui.run(`updateView({lastCheckedAt:'2026-10-18T08:00:00Z'}).attention`),false);
  assert.equal(ui.run('updateView({downloaded:true}).install'),true);
  assert.equal(ui.run('updateView({downloaded:true}).attention'),true);
  assert.equal(ui.run('updateView({available:true,version:"9.9.9"}).attention'),true);
  assert.equal(ui.run('updateView({checking:true}).attention'),false);
  assert.equal(ui.run('updateView({checking:true,downloaded:true}).attention'),true);
  assert.equal(ui.run('updateView({error:"offline",downloaded:true}).attention'),false);
  assert.equal(ui.run('updateView({manualRequired:true}).attention'),true);
  assert.match(ui.run('updateView({downloaded:true,requiresExplicitInstall:true,platform:"darwin"}).status'),/macOS may require manual approval/);
  assert.equal(ui.run('updateView({downloaded:true,requiresExplicitInstall:true,platform:"win32"}).explicitInstall'),true);
  assert.doesNotMatch(ui.run('updateView({downloaded:true,requiresExplicitInstall:true,platform:"win32"}).status'),/macOS/);
  assert.equal(ui.run('updateView({manualRequired:true,manualAvailable:true,downloaded:true}).install'),false);
  assert.equal(ui.run('updateView({manualRequired:true,manualAvailable:true}).manual'),true);
  assert.match(ui.run('updateView({manualRequired:true}).status'),/has not been replaced/);
  const raw='{"password":"private words", "refresh_token":"private-refresh"} bearer private-bearer sk-proj-1234567890_secret';
  ui.context.raw=raw;
  const redacted=ui.run('redactDebugText(raw)');
  assert.doesNotMatch(redacted,/private words|private-refresh|private-bearer|1234567890_secret/);
  ui.run(`globalThis.preference=null;globalThis.localStorage={getItem:()=>preference};`);
  assert.equal(ui.run('readNavCollapsed()'),false);
  ui.run(`preference='1'`);assert.equal(ui.run('readNavCollapsed()'),true);
  ui.run(`preference='0'`);assert.equal(ui.run('readNavCollapsed()'),false);
  ui.run(`renderReader=()=>{};renderList=()=>{};state.prefs.conversation=false;showStatus=text=>{globalThis.receipt=text;};call=async channel=>{if(channel==='mail:markRead')throw new Error('Fixture persistence failed');return {email:{id:'read',accountId:'a',unread:true}};};`);
  await ui.run(`openMessage('read',false)`);
  assert.equal(ui.run('state.email.id'),'read');assert.match(ui.run('receipt'),/opened.*not confirmed.*Fixture persistence failed/);
  ui.run(`globalThis.reopened='';openDialog=id=>{reopened=id;};closeDialog=async()=>{};askConfirm=async()=>({ok:true});loadScheduled=async()=>{};resumeDraft=async()=>{throw new Error('Fixture read failure');};call=async()=>({emailId:'durable-draft',accountId:'a',sendAt:'2099-01-01T08:00:00Z'});`);
  await assert.rejects(ui.run(`editScheduledMail({id:'queued',accountId:'a',status:'pending'})`),/saved in local Drafts.*Resume it from Drafts/);
  assert.equal(ui.run('reopened'),'scheduled-dialog','editor failure must return to the visible queue error surface');
  ui.run(`globalThis.filingCalls=[];globalThis.paintProposals=()=>{};globalThis.showStatus=()=>{};globalThis.loadAgent=async()=>{};globalThis.askConfirm=async()=>({ok:true});state.accounts=[{id:'b',provider:'imap',folders:[{id:'Archive',name:'Archive',path:'Archive'}]}];call=async(ch,p)=>{filingCalls.push({ch,p});if(ch==='emailBrain:confirmProposal'&&p?.phase==='prepare')return{accepted:true,ready:true,accountId:'b',messageId:'source',labelName:'Archive',sourceFolderPath:'INBOX',targetFolderPath:'Archive',proposals:[]};if(ch==='mail:moveToFolder')return{outcomes:[{id:'source',status:'completed',actionId:'act-imap-1'}],pending:[]};if(ch==='emailBrain:confirmProposal')return{accepted:true,pending:false,detail:'Moved to “Archive”.',proposals:[]};return{};};`);
  await ui.run(`globalThis.testProp={id:'p-ok',accountId:'b',messageId:'source',labelName:'Archive',status:'pending'};confirmProposal(testProp)`);
  assert.equal(ui.run(`filingCalls.map(r=>r.ch).join(',')`),'emailBrain:confirmProposal,mail:moveToFolder,emailBrain:confirmProposal');
  assert.equal(ui.run(`filingCalls[2].p.filing.status`),'completed');
  assert.equal(ui.run(`testProp.status`),'confirmed');
  ui.run(`globalThis.filingCalls=[];state.accounts=[{id:'g',platform:'gmail',folders:[{id:'Archive',name:'Archive',path:'Archive'}]},{id:'o',platform:'outlook',folders:[{id:'Archive',name:'Archive',path:'Archive'}]},{id:'b',platform:'imap',folders:[{id:'Archive',name:'Archive',path:'Archive'}]}];call=async(ch,p)=>{filingCalls.push({ch,p});if(ch==='emailBrain:confirmProposal'&&p?.phase==='prepare')return{accepted:true,ready:true,accountId:p.proposalId==='p-o'?'o':p.proposalId==='p-empty'?'b':'g',messageId:'source',labelName:'Archive',sourceFolderPath:'INBOX',targetFolderPath:'Archive',proposals:[]};if(ch==='mail:listProviderFolders')return{api:true,provider:p.accountId==='g'?'google':'outlook',folders:[{id:'PROV_ARC',name:'Archive'}]};if(ch==='mail:modifyMessageLabels')throw new Error('Gmail label write failed');if(ch==='mail:moveProviderMessage')throw new Error('Outlook move write timed out');if(ch==='mail:moveToFolder')return{outcomes:[],pending:[]};if(ch==='emailBrain:confirmProposal')return{accepted:false,pending:false,error:p?.filing?.error||'failed',proposals:[]};return{};};`);
  await assert.rejects(ui.run(`confirmProposal({id:'p-g',accountId:'g',messageId:'source',labelName:'Archive',status:'pending'})`),/Gmail label write failed/);
  assert.equal(ui.run(`filingCalls.map(r=>r.ch).join(',')`),'emailBrain:confirmProposal,mail:listProviderFolders,mail:modifyMessageLabels,emailBrain:confirmProposal','matched Gmail write error must not fall back to mail:moveToFolder');
  assert.equal(ui.run(`filingCalls[3].p.filing.status`),'failed');
  ui.run(`globalThis.filingCalls=[];`);
  await assert.rejects(ui.run(`confirmProposal({id:'p-o',accountId:'o',messageId:'source',labelName:'Archive',status:'pending'})`),/Outlook move write timed out/);
  assert.equal(ui.run(`filingCalls.map(r=>r.ch).join(',')`),'emailBrain:confirmProposal,mail:listProviderFolders,mail:moveProviderMessage,emailBrain:confirmProposal','matched Outlook write error must not fall back to mail:moveToFolder');
  assert.equal(ui.run(`filingCalls[3].p.filing.status`),'unknown');
  ui.run(`globalThis.filingCalls=[];`);
  await assert.rejects(ui.run(`confirmProposal({id:'p-empty',accountId:'b',messageId:'source',labelName:'Archive',status:'pending'})`),/did not confirm/);
  assert.equal(ui.run(`filingCalls.map(r=>r.ch).join(',')`),'emailBrain:confirmProposal,mail:moveToFolder,emailBrain:confirmProposal');
  assert.equal(ui.run(`filingCalls[2].p.filing.status`),'unknown','empty moveToFolder pending array must not be treated as truthy pending');
  await runW23Checks();
  console.log('ux-remainder-ok');
}

async function runW23Checks() {
  const fs = require('node:fs');
  const path = require('node:path');
  const vm = require('node:vm');
  const { JSDOM } = require('jsdom');
  const { readScriptManifest, scriptsForRole } = require('../renderer/window-scripts');
  const root = path.resolve(__dirname, '../renderer');
  const html = fs.readFileSync(path.join(root, 'index.html'), 'utf8');
  const appSource = fs.readFileSync(path.join(root, 'app.js'), 'utf8').replace(/boot\(\)\.catch\([^\n]+\);\s*$/, '');

  function bootDom({ role = 'main', url = 'https://fixture.invalid/', invoke, openReaderWindow } = {}) {
    const dom = new JSDOM(html, { url, runScripts: 'outside-only', pretendToBeVisual: true });
    const { window } = dom;
    const { document } = window;
    const timers = new Map();
    let timerSerial = 0;
    window.setTimeout = (fn, delay) => { const id = ++timerSerial; timers.set(id, { fn, delay }); return { id, unref() {} }; };
    window.clearTimeout = (handle) => { if (handle && handle.id) timers.delete(handle.id); else timers.delete(handle); };
    window.requestAnimationFrame = (fn) => { fn(); return 1; };
    window.cancelAnimationFrame = () => {};
    window.ResizeObserver = class { observe() {} unobserve() {} disconnect() {} };
    window.HTMLElement.prototype.scrollIntoView = () => {};
    if (!window.HTMLElement.prototype.showPopover) {
      const openSet = new Set();
      window.HTMLElement.prototype.showPopover = function () {
        if (!openSet.has(this)) {
          openSet.add(this);
          this.dispatchEvent(new window.Event('toggle'));
        }
      };
      window.HTMLElement.prototype.hidePopover = function () {
        if (openSet.delete(this)) this.dispatchEvent(new window.Event('toggle'));
      };
      const origMatches = window.HTMLElement.prototype.matches;
      window.HTMLElement.prototype.matches = function (selector) {
        if (selector === ':popover-open') return openSet.has(this);
        return origMatches.call(this, selector);
      };
    }
    const protoDialog = window.HTMLDialogElement ? window.HTMLDialogElement.prototype : window.HTMLElement.prototype;
    protoDialog.showModal = function () { this.setAttribute('open', ''); };
    protoDialog.close = function () { this.removeAttribute('open'); this.dispatchEvent(new window.Event('close')); };
    for (const dialog of document.querySelectorAll('dialog')) {
      dialog.showModal = protoDialog.showModal;
      dialog.close = protoDialog.close;
    }
    const clipboardWrites = [];
    Object.defineProperty(window.navigator, 'clipboard', {
      configurable: true,
      value: { writeText: async (text) => { clipboardWrites.push(text); } },
    });
    const listeners = new Map();
    window.morrow = {
      on(channel, fn) {
        if (!listeners.has(channel)) listeners.set(channel, new Set());
        listeners.get(channel).add(fn);
      },
      invoke: invoke || (async () => ({ success: true, data: null })),
      ...(openReaderWindow ? { openReaderWindow } : {}),
    };
    const runScript = (code) => vm.runInContext(code, dom.getInternalVMContext());
    const manifest = readScriptManifest(document);
    const scripts = scriptsForRole(role, manifest);
    for (const file of scripts) {
      if (file === './app.js' || file === './motion.bundle.js') continue;
      runScript(fs.readFileSync(path.resolve(root, file), 'utf8'));
    }
    runScript(appSource);
    const flushTimers = async (delay = 150) => {
      for (const [id, item] of [...timers]) {
        if (item.delay === delay) {
          timers.delete(id);
          await item.fn();
        }
      }
      await new Promise((r) => setImmediate(r));
    };
    return { dom, window, document, run: runScript, scripts, clipboardWrites, flushTimers };
  }

  // 1. Reader script manifest, Thread rendering, Draft action gating, Sender History in-place & Retry accountId
  {
    const invoked = [];
    const readerFixture = bootDom({
      role: 'reader',
      url: 'https://fixture.invalid/?role=reader',
      openReaderWindow: async (seed) => {
        invoked.push({ channel: 'reader:open', payload: seed });
        if (seed.messageId === 'm3') throw new Error('Reader is already open');
        return { ok: true };
      },
      invoke: async (channel, payload) => {
        invoked.push({ channel, payload });
        if (channel === 'config:getTheme') return 'light';
        if (channel === 'morrow:configGetAccent') return '#193C34';
        if (channel === 'morrow:configGetConversationViewEnabled') return true;
        if (channel === 'morrow:configGetSnoozeEffective') return true;
        if (channel === 'mail:listAccounts') return { success: true, data: [{ id: 'a1', email: 'me@example.test', bodyEpoch: 1, folders: { primary: [], more: [] } }] };
        if (channel === 'mail:openEmail') {
          if (payload.emailId === 'fail-id') return { success: false, error: { message: 'Temporary fetch error' } };
          if (payload.emailId === 'd1') {
            return {
              success: true,
              data: {
                email: { id: 'd1', accountId: 'a2', fromAddress: 'me@example.test', isDraft: true, bodyComplete: true, bodyEpoch: 1, subject: 'Draft', textBody: 'Draft body' },
              },
            };
          }
          return {
            success: true,
            data: {
              email: { id: payload.emailId, accountId: payload.accountId, subject: 'Subj ' + payload.emailId, textBody: 'Body ' + payload.emailId, threadId: 'th-1', unread: false, bodyComplete: true, bodyEpoch: 1 },
              threadMessages: [
                { id: 'm1', accountId: 'a1', from: 'Alice <a@example.test>', date: '2026-12-09T08:00:00Z', snippet: 'First' },
                { id: 'm2', accountId: 'a1', from: 'Bob <b@example.test>', date: '2026-12-09T09:00:00Z', snippet: 'Second' },
              ],
            },
          };
        }
        return { success: true, data: [] };
      },
    });
    try {
      assert.ok(readerFixture.scripts.includes('./timeline.js')
        && readerFixture.scripts.includes('./forward-originals.js')
        && readerFixture.scripts.includes('./sent-followup.js')
        && readerFixture.scripts.includes('./reader-navigation.js')
        && readerFixture.scripts.includes('../shared/translate-lang.js'));
      readerFixture.window.morrow.pullReaderSeed = async () => ({ accountId: 'a1', messageId: 'm1', keepUnread: true });
      await readerFixture.run('bootReaderWindow()');
      const openCall = invoked.find((c) => c.channel === 'mail:openEmail');
      assert.equal(openCall.payload.includeThread, true);
      const threadItems = readerFixture.document.querySelectorAll('#reader .thread-item');
      assert.equal(threadItems.length, 2, 'Reader window must render thread strip');
      assert.ok(readerFixture.document.querySelector('#reader .reader-navigation'), 'Reader window renders reader-navigation');
      threadItems[1].click();
      await new Promise((r) => setImmediate(r));
      assert.ok(invoked.some((c) => c.channel === 'reader:open' && c.payload.messageId === 'm2'));
      assert.ok(invoked.some((c) => c.channel === 'mail:openEmail' && c.payload.emailId === 'm2' && c.payload.accountId === 'a1'));

      // ADR 2026-12-08: Reader window hides cross-mailbox "Move / Copy to other mailbox..." in organize menus
      readerFixture.run(`openOrganizeMenu({ id: 'm2', accountId: 'a1', folderId: 'INBOX' }, 10, 10)`);
      const remoteMenuLabels = [...readerFixture.document.querySelectorAll('#organize-menu button')].map((b) => b.textContent);
      assert.ok(remoteMenuLabels.includes('Move to folder…'));
      assert.ok(!remoteMenuLabels.includes('Move / Copy to other mailbox…'));
      readerFixture.run(`openLocalMessageMenu([{ id: 'loc1', accountId: '__morrow_local__', folderId: 'local:inbox' }], 10, 10)`);
      const localMenuLabels = [...readerFixture.document.querySelectorAll('#organize-menu button')].map((b) => b.textContent);
      assert.ok(localMenuLabels.includes('Move to folder…'));
      assert.ok(!localMenuLabels.includes('Move / Copy to other mailbox…'));

      // Standalone Reader keeps the sender visible without offering Sender History.
      invoked.length = 0;
      readerFixture.run(`state.email = { id: 'm1', accountId: 'a1', from: 'Alice <alice@example.test>', subject: 'Subj m1', textBody: 'Body m1', unread: false }; renderReader(false);`);
      assert.equal(readerFixture.document.querySelector('#reader .sender-address'), null, 'standalone Reader must not render .sender-address trigger');
      assert.equal(readerFixture.document.querySelector('#reader .reader-from .meta')?.textContent, 'Alice <alice@example.test>');
      readerFixture.run(`openSenderHistory('alice@example.test')`);
      readerFixture.run(`openSenderAddressMenu('alice@example.test', 10, 10)`);
      assert.equal(readerFixture.document.getElementById('sender-history').open, false);
      assert.equal(readerFixture.run('senderHistoryView'), null);
      const readerMenuLabels = [...readerFixture.document.querySelectorAll('#organize-menu button')].map((button) => button.textContent);
      assert.deepEqual(readerMenuLabels, localMenuLabels, 'Sender History must leave the existing Reader menu alone');
      assert.ok(!invoked.some((c) => c.channel === 'mail:searchSender'), 'standalone Reader must never invoke mail:searchSender');

      // Draft in Reader hides Reply / Reply All / Forward / Summary / Suggest; prepareDraftCompose passes accountId
      readerFixture.run(`state.email = { id: 'd1', accountId: 'a2', isDraft: true, textBody: 'Draft body', unread: false }; renderReader(false);`);
      for (const action of ['reply', 'reply-all', 'forward', 'summary', 'suggest']) {
        assert.equal(readerFixture.document.querySelector(`#reader [data-action="${action}"]`), null, `Draft must omit ${action}`);
      }
      assert.ok(readerFixture.document.querySelector('#reader button')?.textContent);
      invoked.length = 0;
      await readerFixture.run(`openCompose = async () => {}; prepareDraftCompose({ id: 'd1', accountId: 'a2' })`).catch(() => {});
      const draftOpen = invoked.find((c) => c.channel === 'mail:openEmail');
      assert.equal(draftOpen?.payload?.accountId, 'a2');

      // showReaderOpenError passes accountId to retry button
      invoked.length = 0;
      readerFixture.run(`showReaderOpenError('Failed', 'fail-id', 'a9')`);
      readerFixture.document.querySelector('#reader [data-action="retry-body"]').click();
      await new Promise((r) => setImmediate(r));
      const retryOpen = invoked.find((c) => c.channel === 'mail:openEmail');
      assert.deepEqual(JSON.parse(JSON.stringify(retryOpen.payload)), {
        emailId: 'fail-id',
        accountId: 'a9',
        includeThread: true,
        full: true,
        retry: true,
      });

      // Local star/read in Reader does NOT invoke mail:localFolders
      invoked.length = 0;
      await readerFixture.run(`renderList = () => {}; toggleStar({ id: 'loc1', accountId: '__morrow_local__', isStarred: false }, false)`);
      assert.ok(!invoked.some((c) => c.channel === 'mail:localFolders'));
    } finally {
      readerFixture.dom.window.close();
    }
  }

  // 2. Main window: Snoozed tree gating, Local star/read sidebar refresh, onEmailsUpdated badge refresh, #undo-send banner, LookSync, double-click & selection-bar placement
  {
    const calls = [];
    let localUnread = 2;
    let draftCount = 1;
    let pendingOutbox = true;
    const futureSendAt = new Date(Date.now() + 25_000).toISOString();
    const mainFixture = bootDom({
      role: 'main',
      url: 'https://fixture.invalid/',
      invoke: async (channel, payload) => {
        calls.push({ channel, payload });
        if (channel === 'mail:toggleStar' || channel === 'mail:markRead') return { success: true, data: { outcomes: [{ id: payload.emailId, status: 'completed' }] } };
        if (channel === 'mail:localFolders') return { success: true, data: { id: '__morrow_local__', email: 'Local Folders', isLocal: true, folders: { primary: [{ id: 'local:inbox', name: 'Inbox', unreadCount: localUnread }], more: [] } } };
        if (channel === 'mail:listAccounts') return { success: true, data: [{ id: 'a1', email: 'a@example.test', folders: { primary: [{ id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox', unreadCount: 0, totalCount: 1 }, { id: 'Drafts', name: 'Drafts', wellKnownName: 'drafts', unreadCount: draftCount, totalCount: draftCount }], more: [] } }] };
        if (channel === 'mail:listScheduled') {
          if (payload.outbox && payload.includeRows) {
            return { success: true, data: { outboxTotal: pendingOutbox ? 1 : 0, reviewCount: 0, hasMore: false, rows: pendingOutbox ? [{ id: 'ob1', accountId: 'a1', outbox: true, status: 'pending', subject: 'StandaloneQueued', sendAt: futureSendAt }] : [] } };
          }
          return { success: true, data: { outboxTotal: pendingOutbox ? 1 : 0, reviewCount: 0, hasMore: false, rows: [] } };
        }
        if (channel === 'mail:cancelScheduled') {
          pendingOutbox = false;
          return { success: true, data: { emailId: 'draft-ob1', accountId: 'a1' } };
        }
        if (channel === 'mail:searchSender') {
          return {
            success: true,
            data: {
              rows: [{ id: 'hist-1', accountId: 'a1', subject: 'Earlier note', date: '2026-12-08T08:00:00Z', unread: false }],
              accounts: [{ accountId: 'a1', email: 'a@example.test', status: 'ok' }],
              exhausted: true,
              resume: null,
            },
          };
        }
        return { success: true, data: null };
      },
    });
    try {
      mainFixture.run(`wire(); state.view = 'mail'; state.accountId = 'a1'; state.folderId = 'INBOX';`);
      assert.equal(mainFixture.run(`folderIcon('snoozed')`), '⏰');
      const hiddenSnooze = mainFixture.run(`state.prefs.snooze = false; sidebarAccountModel({ id: 'a1', folders: { primary: [{ id: '__morrow_snoozed__', name: 'Snoozed', wellKnownName: 'snoozed', type: 'virtual', totalCount: 0 }], more: [] } }).tree.some(f => f.id === '__morrow_snoozed__')`);
      assert.equal(hiddenSnooze, false);
      const shownSnooze = mainFixture.run(`state.prefs.snooze = true; sidebarAccountModel({ id: 'a1', folders: { primary: [{ id: '__morrow_snoozed__', name: 'Snoozed', wellKnownName: 'snoozed', type: 'virtual', totalCount: 0 }], more: [] } }).tree.some(f => f.id === '__morrow_snoozed__')`);
      assert.equal(shownSnooze, true);

      // Local markRead refreshes localFolders + renders updated unread badge
      localUnread = 1;
      await mainFixture.run(`setRead({ id: 'loc-1', accountId: '__morrow_local__', unread: true }, true)`);
      assert.ok(calls.some((c) => c.channel === 'mail:localFolders'));
      assert.equal(mainFixture.run('state.localAccount.folders.primary[0].unreadCount'), 1);

      // Cross-folder onEmailsUpdated refreshes account counts without triggering listFromCache
      calls.length = 0;
      draftCount = 4;
      mainFixture.run(`onEmailsUpdated({ accountId: 'a1', folderId: 'Drafts' })`);
      await mainFixture.flushTimers(150);
      assert.ok(calls.some((c) => c.channel === 'mail:listAccounts'));
      assert.ok(!calls.some((c) => c.channel === 'mail:listFromCache'));
      assert.equal(mainFixture.run(`state.accounts[0].folders.primary[1].unreadCount`), 4);

      // Main window #undo-send banner countdown + cancel click
      calls.length = 0;
      await mainFixture.run(`loadScheduled({ invalidate: true })`);
      const undoBtn = mainFixture.document.getElementById('undo-send');
      assert.equal(undoBtn.hidden, false);
      assert.match(undoBtn.textContent, /^Undo send \(\d+s\)$/);
      mainFixture.run(`resumeDraft = async () => {};`);
      undoBtn.click();
      await new Promise((r) => setImmediate(r));
      assert.ok(calls.some((c) => c.channel === 'mail:cancelScheduled' && c.payload.id === 'ob1'));
      assert.equal(undoBtn.hidden, true);

      // Layout selection-bar placement + 400ms <12px same-coordinate double-click guard
      mainFixture.run(`
        state.prefs.mailView = { layout: 'window', listHeight: 320 };
        state.emails = [{ id: 'row1', accountId: 'a1', folderId: 'INBOX', subject: 'Hello', from: 'a@example.test', date: '2026-12-09T08:00:00Z' }];
        state.selectedIds = ['row1'];
        applyMailView();
        renderList();
      `);
      const selBar = mainFixture.document.getElementById('selection-bar');
      assert.equal(selBar.parentElement.id, 'messages', 'window layout moves #selection-bar into #messages');
      mainFixture.run(`askConfirm = async () => ({ ok: false });`);
      const archiveBtn = mainFixture.document.getElementById('selection-archive');
      let blockedCount = 0;
      archiveBtn.addEventListener('click', () => { blockedCount += 1; });
      const msgBtn = mainFixture.document.querySelector('#message-list button.message');
      msgBtn.dispatchEvent(new mainFixture.window.MouseEvent('click', { bubbles: true, cancelable: true, clientX: 120, clientY: 180 }));
      archiveBtn.dispatchEvent(new mainFixture.window.MouseEvent('click', { bubbles: true, cancelable: true, clientX: 123, clientY: 182 }));
      assert.equal(blockedCount, 0, '400ms <12px click on #selection-bar must be blocked');
      archiveBtn.dispatchEvent(new mainFixture.window.MouseEvent('click', { bubbles: true, cancelable: true, clientX: 120, clientY: 500 }));
      assert.equal(blockedCount, 1, 'intentional click outside 12px radius proceeds');
      await new Promise((r) => setImmediate(r));
      mainFixture.run(`state.prefs.mailView = { layout: 'right', listHeight: 320 }; applyMailView(); renderList();`);
      assert.equal(selBar.parentElement.id, 'list-head');

      // Cross-window look sync storage event updates theme & accent
      mainFixture.window.dispatchEvent(new mainFixture.window.StorageEvent('storage', {
        key: 'morrow.lookSync',
        newValue: JSON.stringify({ theme: 'dark', accent: '#2867BD', t: Date.now() + 1000 }),
      }));
      assert.equal(mainFixture.document.documentElement.dataset.theme, 'dark');
      assert.equal(mainFixture.document.documentElement.style.getPropertyValue('--accent'), '#2867BD');
      // Main window keeps Sender History button, right-click menu, mail:searchSender, and synchronous close cleanup
      const senderHistoryOpens = [];
      mainFixture.window.morrow.openReaderWindow = async (seed) => { senderHistoryOpens.push(seed); };
      calls.length = 0;
      mainFixture.run(`state.email = { id: 'm1', accountId: 'a1', from: 'Alice <alice@example.test>', subject: 'Subj', textBody: 'Body', unread: false }; renderReader(false);`);
      const mainSenderBtn = mainFixture.document.querySelector('#reader .sender-address');
      assert.ok(mainSenderBtn, 'Main window must render .sender-address button');
      assert.equal(mainSenderBtn.textContent, 'alice@example.test');
      mainSenderBtn.dispatchEvent(new mainFixture.window.MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 20, clientY: 20 }));
      const senderMenuItems = [...mainFixture.document.querySelectorAll('#organize-menu button')].map((b) => b.textContent);
      assert.ok(senderMenuItems.includes('Previous emails…'));
      mainSenderBtn.click();
      await new Promise((r) => setImmediate(r));
      assert.ok(calls.some((c) => c.channel === 'mail:searchSender' && c.payload.address === 'alice@example.test'));
      assert.equal(mainFixture.document.getElementById('sender-history').open, true);
      const senderHistoryRow = mainFixture.document.querySelector('#sender-history-body .sender-history-row');
      assert.match(senderHistoryRow.textContent, /Earlier note/);
      senderHistoryRow.click();
      assert.equal(senderHistoryOpens.length, 1);
      assert.equal(senderHistoryOpens[0].accountId, 'a1');
      assert.equal(senderHistoryOpens[0].messageId, 'hist-1');
      calls.length = 0;
      mainFixture.run(`closeDialog('sender-history')`);
      assert.equal(mainFixture.document.getElementById('sender-history').open, false);
      assert.equal(mainFixture.run('senderHistoryView'), null);
      assert.equal(calls.length, 0, 'closing #sender-history in Main triggers zero IPC calls');
    } finally {
      mainFixture.dom.window.close();
    }
  }

  // 3. Standalone Compose View scheduled dialog stays over #compose without requestComposeClose
  {
    const composeFixture = bootDom({ role: 'compose', url: 'https://fixture.invalid/?role=compose' });
    try {
      composeFixture.run(`
        wire();
        $("compose").showModal();
        let closedCalled = false;
        requestComposeClose = async () => { closedCalled = true; return false; };
        loadScheduled = async () => {};
        globalThis.wasClosed = () => closedCalled;
      `);
      await composeFixture.run('showScheduled()');
      assert.equal(composeFixture.run('wasClosed()'), false);
      assert.equal(composeFixture.document.getElementById('scheduled-dialog').open, true);
      assert.equal(composeFixture.document.getElementById('compose').open, true);
    } finally {
      composeFixture.dom.window.close();
    }
  }

  // 4. Translate window target language switcher + Copy button + manifests
  {
    const trCalls = [];
    const trFixture = bootDom({
      role: 'translate',
      url: 'https://fixture.invalid/?role=translate',
      invoke: async (channel, payload) => {
        trCalls.push({ channel, payload });
        return { success: true, data: { reqId: payload?.reqId } };
      },
    });
    try {
      assert.ok(trFixture.scripts.includes('../shared/translate-lang.js'));
      trFixture.run(`acceptTranslateSnap({ seq: 1, reqId: 'tr-9', subject: 'Subj', language: 'Japanese', original: 'Hi', translated: '', error: '', pending: true, current: 0, total: 1 })`);
      const select = trFixture.document.querySelector('[data-action="translate-language"]');
      const copyBtn = trFixture.document.querySelector('[data-action="translate-copy"]');
      assert.equal(select.value, 'ja');
      assert.equal(copyBtn.disabled, true);
      select.value = 'fr';
      select.dispatchEvent(new trFixture.window.Event('change', { bubbles: true }));
      await new Promise((r) => setImmediate(r));
      assert.ok(trCalls.some((c) => c.channel === 'mail:translateStart' && c.payload.reqId === 'tr-9' && c.payload.targetLanguage === 'fr'));
      trFixture.run(`acceptTranslateSnap({ seq: 2, reqId: 'tr-9', subject: 'Subj', language: 'French', targetLanguage: 'fr', original: 'Hi', translated: 'Bonjour', error: '', pending: false, current: 1, total: 1 })`);
      assert.equal(select.value, 'fr');
      assert.equal(copyBtn.disabled, false);
      copyBtn.click();
      await new Promise((r) => setImmediate(r));
      assert.deepEqual(trFixture.clipboardWrites, ['Bonjour']);
      assert.equal(trFixture.document.querySelector('[data-role="translate-state"]').textContent, 'Copied translation.');
    } finally {
      trFixture.dom.window.close();
    }
  }

  // 5. compact-mail Search popover manual light-dismiss + sent-followup dialog backdrop + CSS checks
  {
    const css = fs.readFileSync(path.join(root, 'app.css'), 'utf8');
    assert.match(css, /#sent-followups-dialog,\s*#about-dialog/);
    assert.match(css, /#shell\[data-mail-layout="window"\] #messages > #selection-bar/);
    const calls = [];
    const mainFixture = bootDom({
      role: 'main',
      url: 'https://fixture.invalid/',
      invoke: async (channel, payload) => {
        calls.push({ channel, payload });
        if (channel === 'mail:sentFollowups') {
          if (payload.action === 'open') return { success: true, data: { accountId: 'a1', emailId: 'm-orig' } };
          if (payload.action === 'inspect') return { success: true, data: { accountId: 'a1', emailId: 'm-orig', messageId: '<orig@x>', subject: 'Orig Subj', recipient: 'you@example.test', dueAt: null } };
          if (payload.action === 'overview') return { success: true, data: { sent: [{ accountId: 'a1', emailId: 'm-orig', messageId: '<orig@x>', subject: 'Orig Subj', recipient: 'you@example.test', mailbox: 'a@example.test', state: 'due', canOpen: true, dueAt: Date.now() - 1000 }], personal: [], history: [], accounts: [] } };
          return { success: true, data: [] };
        }
        if (channel === 'mail:openEmail') {
          return { success: true, data: { email: { id: 'm-orig', accountId: 'a1', subject: 'Orig Subj', from: 'me@example.test', to: ['you@example.test'], textBody: 'Body text' } } };
        }
        return { success: true, data: null };
      },
    });
    try {
      mainFixture.run('morrowCompactMail.mountInbox()');
      const searchPopup = mainFixture.document.getElementById('compact-search');
      const searchOpen = mainFixture.document.getElementById('compact-search-open');
      assert.equal(searchPopup.getAttribute('popover'), 'manual');
      const summary = searchPopup.querySelector('summary');
      assert.equal(summary.tabIndex, 0);
      searchPopup.showPopover();
      assert.equal(searchPopup.matches(':popover-open'), true);
      summary.dispatchEvent(new mainFixture.window.MouseEvent('pointerdown', { bubbles: true, composed: true }));
      assert.equal(searchPopup.matches(':popover-open'), true, 'pointerdown inside <summary> stays open');
      const readerPane = mainFixture.document.getElementById('reader');
      readerPane.dispatchEvent(new mainFixture.window.MouseEvent('pointerdown', { bubbles: true, composed: true }));
      assert.equal(searchPopup.matches(':popover-open'), false, 'outside pointerdown closes search popover');

      // Popover open must close before sent-followup modal dialog.showModal() & openOriginal fallback
      mainFixture.run(`
        sentFollowups = morrowSentFollowups.create({ call, paintOriginal: appendMessageBody });
        state.accounts = [{ id: 'a1', email: 'me@example.test', platform: 'imap', folders: { primary: [{ id: 'Sent', name: 'Sent', wellKnownName: 'sentitems' }], more: [] } }];
        state.email = { id: 'm-orig', accountId: 'a1', folderId: 'Sent', to: ['you@example.test'], subject: 'Orig Subj', textBody: 'Sent body' };
        renderReader(false);
      `);
      const morePopup = mainFixture.document.getElementById('compact-reader-more');
      morePopup.showPopover();
      assert.equal(morePopup.matches(':popover-open'), true);
      const remindBtn = [...morePopup.querySelectorAll('button')].find((b) => b.textContent.includes('Remind me'));
      assert.ok(remindBtn, 'Remind me button rendered inside compact Reader More popover');
      remindBtn.click();
      await new Promise((r) => setImmediate(r));
      assert.equal(morePopup.matches(':popover-open'), false, 'open compact popover closes before follow-up dialog');
      assert.equal(mainFixture.document.getElementById('sent-followups-dialog').open, true);

      // Follow-ups list "Open sent message" uses openOriginal fallback { accountId, emailId } -> mail:openEmail cacheOnly
      const host = mainFixture.document.createElement('div');
      mainFixture.document.body.appendChild(host);
      mainFixture.run(`
        const host = document.body.lastElementChild;
        sentFollowups.installList(host);
        host.querySelector('button').click();
      `);
      await new Promise((r) => setImmediate(r));
      const viewOrig = [...mainFixture.document.querySelectorAll('#sent-followups-dialog button')].find((b) => b.textContent === 'Open sent message');
      assert.ok(viewOrig, 'Open sent message button rendered');
      viewOrig.click();
      await new Promise((r) => setImmediate(r));
      assert.ok(calls.some((c) => c.channel === 'mail:openEmail' && c.payload.emailId === 'm-orig' && c.payload.cacheOnly === true));

      // Switching/starring 20 emails keeps managedPanels bounded with zero detached nodes.
      mainFixture.run(`
        for (let i = 0; i < 20; i += 1) {
          state.email = { id: 'm-' + i, accountId: 'a1', folderId: 'Sent', to: ['you@example.test'], subject: 'Subj ' + i, isStarred: i % 2 === 0, textBody: 'Body ' + i };
          renderReader(false);
        }
      `);
      const panelStats = mainFixture.run('morrowCompactMail.panelStats()');
      assert.ok(panelStats.total <= 4 && panelStats.detached === 0, `Expected bounded panels, got ${JSON.stringify(panelStats)}`);
    } finally {
      mainFixture.dom.window.close();
    }
  }

  // Wave 3 (W3-3) UI/UX, WebKit modal AX shim, compose, layout, OOO, log & status regressions
  {
    const logCalls = [];
    const w3Fixture = bootDom({
      role: 'main',
      url: 'https://fixture.invalid/?role=compose',
      invoke: async (channel, payload) => {
        logCalls.push({ channel, payload });
        if (channel === 'host:getDebugLog' && payload?.action === 'export') {
          if (payload.content?.includes('__CANCELED__')) return { success: true, data: { canceled: true } };
          if (payload.content?.includes('__CANCEL__')) return { success: true, data: { saved: false, cancelled: true } };
          if (payload.content?.includes('__FAIL__')) return { error: 'Export unavailable' };
          return { success: true, data: { saved: true, path: '/tmp/morrow-debug-log.txt' } };
        }
        if (channel === 'mail:vacationGet') {
          return { success: true, data: { accountId: 'live-1', provider: 'imap', supported: true, settings: { mode: 'disabled', subject: '', message: '' } } };
        }
        if (channel === 'emailBrain:refresh') {
          if (payload?.source === 'quota') return { success: true, data: { accepted: false, error: 'Daily AI limit reached.' } };
          return { success: true, data: { accepted: false } };
        }
        return { success: true, data: null };
      },
    });
    try {
      const win = w3Fixture.window;
      const doc = w3Fixture.document;
      if (!win.CSS || !win.CSS.highlights) {
        const hl = new Map();
        win.CSS = { highlights: { set: (k, v) => hl.set(k, v), get: k => hl.get(k), delete: k => hl.delete(k), has: k => hl.has(k), clear: () => hl.clear() } };
      }
      if (typeof win.matchMedia !== 'function') {
        win.matchMedia = () => ({ matches: false, addEventListener() {}, removeEventListener() {} });
      }
      if (!win.morrowMotion) {
        w3Fixture.run(fs.readFileSync(path.join(root, 'motion.bundle.js'), 'utf8'));
      }
      const composeEditor = doc.getElementById('compose-editor');
      if (composeEditor && composeEditor.isContentEditable === undefined) {
        Object.defineProperty(composeEditor, 'isContentEditable', {
          configurable: true,
          get() { return this.getAttribute('contenteditable') === 'true'; },
        });
      }
      w3Fixture.run('wire()');

      // 1. WebKit dialog.showModal() AX shim (non-body inert, nested stack, Escape cancel, JSDOM unaffected)
      assert.equal(Boolean(win.HTMLDialogElement.prototype.__morrowWkModalShim), false);
      const listeners = new Map();
      class MockDialog {
        constructor(id) {
          this.id = id;
          this.tagName = 'DIALOG';
          this.open = false;
          this.hidden = false;
          this.tabIndex = 0;
          this.dataset = {};
          this.attrs = new Map();
          this.children = [];
          this.parentElement = null;
          this.style = {
            setProperty: (k, v) => { this[k] = v; },
            removeProperty: (k) => { delete this[k]; },
          };
          this.isConnected = true;
          this.classList = { contains: () => false };
        }
        get inert() { return this.attrs.has('inert'); }
        set inert(v) { if (v) this.attrs.set('inert', ''); else this.attrs.delete('inert'); }
        hasAttribute(k) { return this.attrs.has(k); }
        getAttribute(k) { return this.attrs.has(k) ? this.attrs.get(k) : null; }
        setAttribute(k, v) { this.attrs.set(k, String(v)); }
        removeAttribute(k) { this.attrs.delete(k); }
        contains(n) { return n === this || this.children.includes(n); }
        closest() { return null; }
        querySelector() { return null; }
        querySelectorAll() { return []; }
        addEventListener(type, fn, opts) {
          if (!listeners.has(this)) listeners.set(this, []);
          listeners.get(this).push({ type, fn, opts });
        }
        dispatchEvent(ev) {
          for (const item of [...(listeners.get(this) || [])]) {
            if (item.type === ev.type) item.fn.call(this, ev);
          }
          return !ev.defaultPrevented;
        }
        focus() { mockDoc.activeElement = this; }
      }
      MockDialog.prototype.show = function () { this.open = true; };
      MockDialog.prototype.showModal = function () { this.open = true; };
      MockDialog.prototype.close = function () {
        this.open = false;
        const list = (listeners.get(this) || []).filter((x) => x.type === 'close');
        for (const x of list) {
          x.fn.call(this, { type: 'close' });
        }
      };
      const mkEl = (tag) => ({
        tagName: tag,
        attrs: new Map(),
        get inert() { return this.attrs.has('inert'); },
        set inert(v) { if (v) this.attrs.set('inert', ''); else this.attrs.delete('inert'); },
        children: [],
        parentElement: null,
        style: {},
        classList: { contains: (c) => c === 'wk-dialog-backdrop' && tag === 'DIV' && mkClass.has(tag) },
        hasAttribute(k) { return this.attrs.has(k); },
        getAttribute(k) { return this.attrs.has(k) ? this.attrs.get(k) : null; },
        setAttribute(k, v) { this.attrs.set(k, String(v)); },
        removeAttribute(k) { this.attrs.delete(k); },
        appendChild(c) { c.parentElement = this; this.children.push(c); return c; },
        removeChild(c) { const i = this.children.indexOf(c); if (i >= 0) this.children.splice(i, 1); },
      });
      const mkClass = new Set();
      const mockDocListeners = [];
      const mockBody = mkEl('BODY');
      mockBody.offsetWidth = 1280;
      const mockApp = mkEl('DIV');
      const mockWorkspace = mkEl('DIV');
      mockApp.appendChild(mockWorkspace);
      const dlgA = new MockDialog('a');
      const dlgB = new MockDialog('b');
      mockApp.appendChild(dlgA);
      mockApp.appendChild(dlgB);
      mockBody.appendChild(mockApp);
      const mockDoc = {
        body: mockBody,
        activeElement: mockWorkspace,
        createElement: (tag) => {
          const el = mkEl(tag.toUpperCase());
          Object.defineProperty(el, 'parentNode', { get() { return this.parentElement; } });
          el.classList = { contains: (c) => String(el.className || '').split(/\s+/).includes(c) };
          return el;
        },
        querySelector: (sel) => (sel === '.app' ? mockApp : null),
        addEventListener: (type, fn, capture) => mockDocListeners.push({ type, fn, capture: !!capture }),
      };
      const mockWin = {
        HTMLDialogElement: MockDialog,
        document: mockDoc,
        navigator: { userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)' },
        Event: class MockEvent {
          constructor(type, init = {}) { this.type = type; this.cancelable = !!init.cancelable; this.defaultPrevented = false; }
          preventDefault() { if (this.cancelable) this.defaultPrevented = true; }
        },
        DOMException: class MockDOMException extends Error {},
      };
      assert.equal(w3Fixture.run('installWebkitDialogModalShim')(mockWin), true);
      dlgA.showModal();
      assert.equal(mockBody.inert, false, 'WebKit shim must never set document.body.inert = true');
      assert.equal(mockWorkspace.inert, true);
      assert.equal(dlgA.inert, false);
      assert.equal(dlgB.inert, true);
      assert.equal(dlgA.getAttribute('aria-modal'), 'true');
      dlgB.showModal();
      assert.equal(mockBody.inert, false);
      assert.equal(dlgA.inert, true);
      assert.equal(dlgB.inert, false);
      assert.equal(dlgB.getAttribute('aria-hidden'), null);
      const esc = { key: 'Escape', defaultPrevented: false, preventDefault() { this.defaultPrevented = true; } };
      for (const l of mockDocListeners) if (l.type === 'keydown' && !l.capture) l.fn(esc);
      assert.equal(dlgB.open, false);
      assert.equal(dlgA.open, true);
      assert.equal(dlgA.inert, false);
      assert.equal(mockWorkspace.inert, true);
      dlgA.close();
      assert.equal(mockWorkspace.inert, false);
      assert.equal(mockBody.children.filter((c) => c.className === 'wk-dialog-backdrop').length, 0);

      // Non-top close (open dlgA -> open dlgB -> close dlgA -> close dlgB) must not overwrite nextTop.hiddenNodes and lock UI
      dlgA.showModal();
      dlgB.showModal();
      assert.equal(mockWorkspace.inert, true);
      assert.equal(mockWorkspace.getAttribute('aria-hidden'), 'true');
      dlgA.close();
      assert.equal(dlgA.open, false);
      assert.equal(dlgB.open, true);
      assert.equal(mockWorkspace.inert, true);
      assert.equal(mockWorkspace.getAttribute('aria-hidden'), 'true');
      dlgB.close();
      assert.equal(dlgB.open, false);
      assert.equal(mockWorkspace.inert, false);
      assert.equal(mockWorkspace.getAttribute('aria-hidden'), null);
      assert.equal(dlgA.inert, false);
      assert.equal(dlgA.getAttribute('aria-hidden'), null);
      assert.equal(mockBody.children.filter((c) => c.className === 'wk-dialog-backdrop').length, 0);

      // 2. afterPaint timer fallback when rAF is throttled & motion-ui document.hidden
      w3Fixture.run('requestAnimationFrame = () => {}');
      const afterPaintDone = w3Fixture.run('new Promise(resolve => afterPaint(resolve))');
      await w3Fixture.flushTimers(64);
      await afterPaintDone;
      Object.defineProperty(doc, 'hidden', { configurable: true, get: () => true });
      const card = doc.createElement('div');
      w3Fixture.window.morrowMotion.prepare(card);
      assert.notEqual(card.style.opacity, '0');
      delete doc.hidden;

      // 3. Compose title sync with Subject + preserving window label + Save draft keeps Use template + macOS Cmd+H / Cmd+Opt+F
      w3Fixture.run(`
        state.accounts = [{ id: 'live-1', email: 'me@example.test', platform: 'imap', folders: { primary: [{ id: 'INBOX', name: 'INBOX' }], more: [] } }];
        state.accountId = 'live-1';
        state.composeMeta = { accountId: 'live-1', kind: 'new', ordinaryDraftResume: false, baseTitle: 'New message' };
        state.composeQueued = false;
        state.composePartialReceipt = false;
      `);
      const subj = doc.getElementById('compose-subject');
      const titleEl = doc.getElementById('compose-title');
      const labelCtrl = doc.getElementById('compose-window-label-control');
      const labelInput = doc.getElementById('compose-window-label');
      doc.getElementById('compose').open = true;
      labelCtrl.hidden = false;
      labelInput.value = 'Finance';
      subj.value = 'Q4\u0007 Close Summary';
      subj.dispatchEvent(new win.Event('input', { bubbles: true }));
      assert.equal(titleEl.textContent, 'Q4 Close Summary');
      assert.equal(doc.title, 'Finance — Q4 Close Summary — Morrow Mail');
      assert.equal(labelCtrl.hidden, false);
      subj.value = '';
      subj.dispatchEvent(new win.Event('change', { bubbles: true }));
      assert.equal(titleEl.textContent, 'New message');

      w3Fixture.run(`
        state.draftId = 'draft-123';
        state.composeMeta.ordinaryDraftResume = false;
        state.composeMeta.kind = 'new';
        state.composeMeta.fromAddress = 'me@example.test';
        state.composeIdentity = { accountId: 'live-1', fromAddress: 'me@example.test' };
        state.composeInitializing = false;
        state.composePending = false;
        state.composeIdentityError = false;
        morrowMailTemplates?.syncComposeButton?.();
      `);
      assert.equal(doc.getElementById('compose-template-open').hidden, false, 'Save draft on new compose keeps Use template visible');
      assert.equal(doc.getElementById('compose-template-open').disabled, false, 'Save draft on new compose keeps Use template enabled');
      w3Fixture.run('state.composeMeta.ordinaryDraftResume = true; morrowMailTemplates?.syncComposeButton?.();');
      assert.equal(doc.getElementById('compose-template-open').hidden, true, 'Resumed ordinary draft hides Use template');
      w3Fixture.run('state.composeMeta.ordinaryDraftResume = false; morrowMailTemplates?.syncComposeButton?.();');

      // macOS Cmd+H passes through, Cmd+F opens Find without Replace, while real Cmd+Opt+F (key: 'ƒ', code: 'KeyF') opens Find & Replace; Windows Ctrl+H opens Find & Replace
      const findPanel = doc.getElementById('compose-find-panel');
      const findReplaceRow = doc.getElementById('compose-find-replace-row');
      findPanel.hidden = true;
      Object.defineProperty(win.navigator, 'platform', { configurable: true, get: () => 'MacIntel' });
      const macHideEv = new win.KeyboardEvent('keydown', { key: 'h', metaKey: true, cancelable: true, bubbles: true });
      doc.getElementById('compose').dispatchEvent(macHideEv);
      assert.equal(macHideEv.defaultPrevented, false, 'macOS Cmd+H stays unbound for native Hide');
      const macFindEv = new win.KeyboardEvent('keydown', { key: 'f', code: 'KeyF', metaKey: true, cancelable: true, bubbles: true });
      doc.getElementById('compose').dispatchEvent(macFindEv);
      assert.equal(macFindEv.defaultPrevented, true);
      assert.equal(findPanel.hidden, false);
      assert.equal(findReplaceRow.hidden, true);
      doc.getElementById('compose-find-close').click();
      assert.equal(findPanel.hidden, true);
      const macReplEv = new win.KeyboardEvent('keydown', { key: 'ƒ', code: 'KeyF', metaKey: true, altKey: true, cancelable: true, bubbles: true });
      doc.getElementById('compose').dispatchEvent(macReplEv);
      assert.equal(macReplEv.defaultPrevented, true);
      assert.equal(findPanel.hidden, false);
      assert.equal(findReplaceRow.hidden, false);
      assert.equal(w3Fixture.run('shortcutCatalog("MacIntel").find(r => /Find and replace/.test(r.action)).keys'), '⌘⌥F');
      assert.equal(w3Fixture.run('shortcutCatalog("Win32").find(r => /Find and replace/.test(r.action)).keys'), 'Ctrl+H');

      // 4. Translate selection toolbar & contextmenu inside compose modal
      const trBtn = doc.getElementById('compose-translate-selection');
      assert.ok(trBtn, '#compose-translate-selection present');
      trBtn.click();
      assert.match(doc.getElementById('compose-status').textContent, /Select authored text within one paragraph/);

      // 5. Desktop Right preview responsive --list (keeps state.prefs.layout.list === 360) + column menu close
      Object.defineProperty(win, 'innerWidth', { configurable: true, writable: true, value: 1440 });
      w3Fixture.run('state.prefs.layout = { folders: 260, list: 360, reading: 0 }; applyLayoutPanes(state.prefs.layout);');
      const computedList = doc.documentElement.style.getPropertyValue('--list');
      assert.equal(w3Fixture.run('state.prefs.layout.list'), 360);
      assert.ok(parseInt(computedList, 10) >= 490 && parseInt(computedList, 10) <= 540, `Expected responsive --list 490..540, got ${computedList}`);
      win.innerWidth = 960;
      w3Fixture.run('applyLayoutPanes(state.prefs.layout);');
      assert.equal(doc.documentElement.style.getPropertyValue('--list'), '360px');

      w3Fixture.run('openMailColumnMenu({ preventDefault(){}, stopPropagation(){} })');
      const colMenu = doc.getElementById('mail-column-menu');
      colMenu.hidden = false;
      win.dispatchEvent(new win.Event('blur'));
      assert.equal(colMenu.hidden, true);
      colMenu.hidden = false;
      doc.dispatchEvent(new win.KeyboardEvent('keydown', { key: 'Escape', cancelable: true, bubbles: true }));
      assert.equal(colMenu.hidden, true);

      // 6. Debug log captures errors, drops blank rows, exports log; OOO Refresh feedback; provider auto-select; Brain & Agent status
      w3Fixture.run('showStatus("Sync timed out cleanly", true);');
      assert.ok(w3Fixture.run('debugLines.some(l => l.source === "status.error" && l.text.includes("Sync timed out cleanly"))'));
      w3Fixture.run('paintLog([{ at: 1, source: "host", text: "   " }, { at: 2, source: "host", text: "Visible line" }]);');
      assert.equal(w3Fixture.run('supportLogLines.length'), 1);

      doc.getElementById('support-preview').value = 'Header\nLine 1';
      await w3Fixture.run('saveSupportLog()');
      assert.equal(doc.getElementById('support-copy-status').textContent, 'Saved debug log.');
      doc.getElementById('support-preview').value = '__CANCEL__';
      await w3Fixture.run('saveSupportLog()');
      assert.equal(doc.getElementById('support-copy-status').textContent, 'Export cancelled.');
      doc.getElementById('support-preview').value = '__CANCELED__';
      await w3Fixture.run('saveSupportLog()');
      assert.equal(doc.getElementById('support-copy-status').textContent, 'Export cancelled.');
      doc.getElementById('support-preview').value = '__FAIL__';
      await w3Fixture.run('saveSupportLog()');
      assert.equal(doc.getElementById('support-copy-status').textContent, 'Use Copy to save from clipboard.');

      w3Fixture.run('state.settingsAccountId = "live-1";');
      const oooBtn = doc.getElementById('ooo-refresh');
      oooBtn.focus();
      await w3Fixture.run('refreshVacation()');
      assert.equal(oooBtn.disabled, false);
      assert.match(doc.getElementById('ooo-status').textContent, /^Status checked · /);

      w3Fixture.run('state.accountId = "__morrow_local__"; showProviderPage();');
      await new Promise((r) => setTimeout(r, 20));
      assert.equal(w3Fixture.run('state.accountId'), 'live-1');

      await w3Fixture.run('requestBrainJob(["emailBrain:refresh"], "refresh", { source: "quota" })');
      assert.equal(w3Fixture.run('brainMessage(brainView).text'), 'Daily AI limit reached.');
      await w3Fixture.run('requestBrainJob(["emailBrain:refresh"], "refresh", { source: "open" })');
      assert.equal(w3Fixture.run('brainMessage(brainView).text'), 'Needs an AI key. Open Settings → AI.');

      assert.equal(
        w3Fixture.run('botListenerStatus({ enabled: true, listen: { listening: false }, mcp: { launcherAvailable: false } })'),
        'Local HTTP listener (127.0.0.1:47831) is disabled in this standalone desktop build.'
      );
      w3Fixture.run('paintBotAccess({ enabled: true, listen: { listening: false }, mcp: { launcherAvailable: false }, grants: [], drafts: [] })');
      assert.equal(doc.getElementById('bot-retry').hidden, true);
    } finally {
      w3Fixture.dom.window.close();
    }

    // R6-W1 regressions: reader-links inline overflow, timeline busy/serial guards, compose-draft-tools async close focus guard
    {
      // 1. reader-links: inline overflow:hidden stays visible; block overflow:hidden with 0 clientHeight stays hidden
      const rlDom = new JSDOM('<!doctype html><html><body><div id="controls"></div><div id="body"><a id="inl" href="https://example.com" target="_blank" style="overflow-x:hidden;overflow-y:hidden">Inline</a><div style="display:block;overflow-x:hidden;overflow-y:hidden"><a id="hid" href="https://hidden.invalid" target="_blank">Hidden</a></div></div></body></html>', { url: 'https://fixture.invalid/', runScripts: 'outside-only' });
      try {
        const rlWin = rlDom.window;
        const rlDoc = rlWin.document;
        rlWin.HTMLDialogElement.prototype.showModal = function () { this.open = true; };
        rlWin.HTMLDialogElement.prototype.close = function () { this.open = false; };
        for (const a of rlDoc.querySelectorAll('a')) a.getClientRects = () => [{ width: 40, height: 14 }];
        const rlCtx = rlDom.getInternalVMContext();
        vm.runInContext(fs.readFileSync(path.join(root, 'reader-links.js'), 'utf8'), rlCtx);
        const body = rlDoc.getElementById('body');
        const controls = rlDoc.getElementById('controls');
        rlWin.morrowReaderLinks.mount(body, () => true, controls);
        controls.querySelector('.reader-links-trigger').click();
        assert.deepEqual([...rlDoc.querySelectorAll('#reader-links-dialog li code')].map(n => n.textContent), ['https://example.com']);
        rlWin.morrowReaderLinks.clear();

        // 1b. reader-links: RFC 6068 multiline mailto body (%0D%0A, %0A, %09) succeeds while other Cc/Cf/U+2028/subject newlines stay blocked
        const mailtoSeeds = [];
        rlWin.morrow = {
          async openComposeWindow(seed) {
            mailtoSeeds.push(JSON.parse(JSON.stringify(seed)));
            return { ok: true };
          },
        };
        vm.runInContext(fs.readFileSync(path.join(root, '..', 'shared', 'compose-policy.js'), 'utf8'), rlCtx);
        body.innerHTML = '';
        for (const href of [
          'mailto:team@example.com?subject=Hello&body=Line1%0D%0ALine2%0A%09Tab',
          'mailto:team@example.com?subject=Bad%0ASubject',
          'mailto:team@example.com?body=Bad%00Null',
          'mailto:team@example.com?body=Bad%E2%80%AERlo',
        ]) {
          const a = rlDoc.createElement('a');
          a.setAttribute('href', href);
          a.target = '_blank';
          a.textContent = 'Mail';
          a.getClientRects = () => [{ width: 40, height: 14 }];
          body.append(a);
        }
        rlWin.morrowReaderLinks.mount(body, () => true, controls);
        controls.querySelector('.reader-links-trigger').click();
        const rlDialog = rlDoc.getElementById('reader-links-dialog');
        const rlStatus = rlDialog.querySelector('[role="status"]');
        rlDialog.querySelector('[aria-label="Open link 1"]').click();
        await new Promise(r => setImmediate(r));
        assert.deepEqual(mailtoSeeds, [{ kind: 'new', to: 'team@example.com', subject: 'Hello', body: 'Line1\nLine2\n\tTab' }]);
        assert.equal(rlStatus.textContent, '');
        for (const idx of [2, 3, 4]) {
          rlDialog.querySelector(`[aria-label="Open link ${idx}"]`).click();
          await new Promise(r => setImmediate(r));
          assert.match(rlStatus.textContent, /Invalid email link/, `mailto link ${idx} must be rejected`);
        }
        assert.equal(mailtoSeeds.length, 1);
        rlWin.morrowReaderLinks.clear();
      } finally {
        rlDom.window.close();
      }

      // 2. timeline.js: open() blocked by active/cancelling job hides residual form and shows status; late generate does not clobber status or leave stale flags
      const tlDom = new JSDOM(html, { url: 'https://fixture.invalid/', runScripts: 'outside-only' });
      try {
        const tlWin = tlDom.window;
        const tlDoc = tlWin.document;
        for (const d of tlDoc.querySelectorAll('dialog')) {
          d.showModal = function () { this.open = true; };
          d.close = function () { this.open = false; this.dispatchEvent(new tlWin.Event('close')); };
        }
        const tlCtx = tlDom.getInternalVMContext();
        vm.runInContext(fs.readFileSync(path.join(root, 'timeline.js'), 'utf8'), tlCtx);
        let resolveGenerate, rejectGenerate, resolveCancel, rejectCancel, rejectNextPrepare, progressCb;
        let failNextGenerate = false, failNextPrepare = false, failNextCancel = false, cancelCalls = 0;
        const prepareCalls = [];
        const tl = tlWin.morrowTimeline.mount({
          document: tlDoc,
          openDialog: id => tlDoc.getElementById(id).showModal(),
          closeDialog: id => tlDoc.getElementById(id).close(),
          api: {
            on(ch, fn) { if (ch === 'timeline:progress') progressCb = fn; },
            invoke(ch, payload) {
              if (ch === 'timeline:prepare') {
                if (failNextPrepare) {
                  failNextPrepare = false;
                  return new Promise((_res, rej) => { rejectNextPrepare = rej; });
                }
                const msg = payload?.selection?.messages?.[0] || {};
                if (!payload?.contextOnly) prepareCalls.push(msg.messageId || '');
                const acc = msg.accountId || 'a1';
                return Promise.resolve({
                  success: true,
                  data: {
                    manifestToken: 'tok', optionsDigest: 'dig', allowed: true, accounts: [acc === 'a1' ? 'a@fixture.invalid' : `${acc}@fixture.invalid`], threads: 1,
                    coverage: { selected_message_count: 1, included_message_count: 1, omitted_message_count: 0 },
                    limits: { calls: 1, outputTokens: 100, jobMs: 60000, inputBytes: 1000, sourceBytes: 1000 },
                  },
                });
              }
              if (ch === 'timeline:source') {
                return Promise.resolve({
                  success: true,
                  data: { subject: 'Account 1 Secret', from: 'a1@fixture.invalid', to: [], cc: [], date: '2026-12-16T00:00:00Z', dateSource: 'Header', complete: true, text: 'Secret body from a1' },
                });
              }
              if (ch === 'timeline:check' || ch === 'timeline:list') return Promise.resolve({ success: true, data: ch === 'timeline:list' ? [] : {} });
              if (ch === 'timeline:generate') {
                return new Promise((res, rej) => {
                  if (failNextGenerate) { failNextGenerate = false; rejectGenerate = rej; }
                  else resolveGenerate = res;
                });
              }
              if (ch === 'timeline:cancel') {
                cancelCalls += 1;
                return new Promise((res, rej) => {
                  if (failNextCancel) { failNextCancel = false; rejectCancel = rej; }
                  else resolveCancel = res;
                });
              }
              return Promise.resolve({ success: true, data: {} });
            },
          },
        });
        await tl.open({ id: 'm1', accountId: 'a1', subject: 'First' });
        tlDoc.getElementById('timeline-form').dispatchEvent(new tlWin.Event('submit', { bubbles: true, cancelable: true }));
        await new Promise(r => setTimeout(r, 5));
        tlDoc.getElementById('timeline-close').click();
        await tl.open({ id: 'm2', accountId: 'a1', subject: 'Second' });
        assert.equal(tlDoc.getElementById('timeline-form').hidden, true);
        assert.match(tlDoc.getElementById('timeline-status').textContent, /Cancelling/i);

        resolveGenerate({ success: true, data: { jobId: 'job-1' } });
        await new Promise(r => setTimeout(r, 5));
        assert.match(tlDoc.getElementById('timeline-status').textContent, /Cancelling/i, 'stale generate must not overwrite cancelling status');
        assert.doesNotMatch(tlDoc.getElementById('timeline-status').textContent, /Starting timeline extraction/);
        resolveCancel({ success: true, data: {} });
        await new Promise(r => setTimeout(r, 5));
        assert.match(tlDoc.getElementById('timeline-status').textContent, /Cancellation requested/);

        // Opening while active job is running (non-cancelling) shows busy state and keeps form hidden
        await progressCb({ jobId: 'job-1', phase: 'cancelled', code: 'timeline-cancelled', calls: 0 });
        assert.equal(tlDoc.getElementById('timeline-form').hidden, false, 'cancelled progress restores hidden form after close+reopen');
        assert.equal(tlDoc.getElementById('timeline-generate').disabled, false, 'cancelled progress initializes reopened m2');
        assert.match(tlDoc.getElementById('timeline-thread-scope').textContent, /a@fixture\.invalid/);
        assert.equal(tlDoc.getElementById('timeline-case-title').value, 'Second');
        assert.equal(tlDoc.getElementById('timeline-source-content').textContent, '');
        assert.match(tlDoc.getElementById('timeline-status').textContent, /Generation cancelled.*No AI request was started/);
        tlDoc.getElementById('timeline-mode').value = 'case';
        tlDoc.getElementById('timeline-mode').dispatchEvent(new tlWin.Event('change'));
        await new Promise(r => setTimeout(r, 5));
        assert.equal(tlDoc.getElementById('timeline-case').hidden, false);
        tlDoc.getElementById('timeline-close').click();
        await tl.open({ id: 'm3', accountId: 'a1', subject: 'Third' });
        assert.equal(tlDoc.getElementById('timeline-form').hidden, false);
        failNextGenerate = true;
        tlDoc.getElementById('timeline-form').dispatchEvent(new tlWin.Event('submit', { bubbles: true, cancelable: true }));
        await new Promise(r => setTimeout(r, 5));
        tlDoc.getElementById('timeline-close').click();
        await tl.open({ id: 'm4', accountId: 'a1', subject: 'Fourth' });
        assert.equal(tlDoc.getElementById('timeline-form').hidden, true);
        rejectGenerate(Object.assign(new Error('Timeline operation failed'), { code: 'timeline-busy' }));
        await new Promise(r => setTimeout(r, 5));
        assert.equal(tlDoc.getElementById('timeline-form').hidden, false, 'rejected generate restores hidden form after close+reopen');
        assert.equal(tlDoc.getElementById('timeline-generate').disabled, false, 'rejected generate initializes reopened m4');
        assert.match(tlDoc.getElementById('timeline-thread-scope').textContent, /a@fixture\.invalid/);
        assert.equal(tlDoc.getElementById('timeline-case-title').value, 'Fourth');
        assert.equal(tlDoc.getElementById('timeline-source-content').textContent, '');
        assert.match(tlDoc.getElementById('timeline-status').textContent, /Generation cancelled.*No AI request was started/);
        tlDoc.getElementById('timeline-mode').value = 'case';
        tlDoc.getElementById('timeline-mode').dispatchEvent(new tlWin.Event('change'));
        await new Promise(r => setTimeout(r, 5));
        assert.equal(tlDoc.getElementById('timeline-case').hidden, false);
        tlDoc.getElementById('timeline-close').click();
        await tl.open({ id: 'm5', accountId: 'a1', subject: 'Fifth' });
        assert.equal(tlDoc.getElementById('timeline-form').hidden, false, 'flags reset cleanly after rejected stale generate');

        // Stale prepare() rejection after close+reopen must not overwrite newer m2 status bar, clobber earlyProgress, or fall through to cancel()
        failNextPrepare = true;
        tlDoc.getElementById('timeline-form').dispatchEvent(new tlWin.Event('submit', { bubbles: true, cancelable: true }));
        await new Promise(r => setTimeout(r, 5));
        tlDoc.getElementById('timeline-close').click();
        await tl.open({ id: 'm6', accountId: 'a1', subject: 'Sixth' });
        assert.match(tlDoc.getElementById('timeline-status').textContent, /^Choose Generate/);
        rejectNextPrepare(Object.assign(new Error('Timeline operation failed'), { code: 'timeline-input' }));
        await new Promise(r => setTimeout(r, 5));
        assert.match(tlDoc.getElementById('timeline-status').textContent, /^Choose Generate/, 'stale prepare reject must not overwrite newly opened dialog status');

        failNextPrepare = true;
        tlDoc.getElementById('timeline-form').dispatchEvent(new tlWin.Event('submit', { bubbles: true, cancelable: true }));
        await new Promise(r => setTimeout(r, 5));
        tlDoc.getElementById('timeline-close').click();
        await tl.open({ id: 'm7', accountId: 'a1', subject: 'Seventh' });
        tlDoc.getElementById('timeline-form').dispatchEvent(new tlWin.Event('submit', { bubbles: true, cancelable: true }));
        await new Promise(r => setTimeout(r, 5));
        await progressCb({ jobId: 'job-7', phase: 'extracting', completed: 1, total: 2, calls: 1 });
        assert.equal(tlDoc.getElementById('timeline-status').textContent, 'Preparing downloaded messages…');
        rejectNextPrepare(Object.assign(new Error('Timeline operation failed'), { code: 'timeline-input' }));
        await new Promise(r => setTimeout(r, 5));
        assert.equal(tlDoc.getElementById('timeline-status').textContent, 'Preparing downloaded messages…', 'stale prepare reject must not overwrite submitting m7 status');
        resolveGenerate({ success: true, data: { jobId: 'job-7' } });
        await new Promise(r => setTimeout(r, 5));
        assert.match(tlDoc.getElementById('timeline-status').textContent, /^Extracting downloaded messages: 1 \/ 2 · 1 calls\./, 'm7 earlyProgress preserved after stale prepare reject');
        await progressCb({ jobId: 'job-7', phase: 'cancelled', code: 'timeline-cancelled', calls: 1 });
        tlDoc.getElementById('timeline-close').click();

        await tl.open({ id: 'm8', accountId: 'a1', subject: 'Eighth' });
        failNextPrepare = true;
        tlDoc.getElementById('timeline-form').dispatchEvent(new tlWin.Event('submit', { bubbles: true, cancelable: true }));
        await new Promise(r => setTimeout(r, 5));
        tlDoc.getElementById('timeline-close').click();
        await tl.open({ id: 'm9', accountId: 'a1', subject: 'Ninth' });
        failNextCancel = true;
        const cancelCountBefore = cancelCalls;
        tlDoc.getElementById('timeline-form').dispatchEvent(new tlWin.Event('submit', { bubbles: true, cancelable: true }));
        await new Promise(r => setTimeout(r, 5));
        tlDoc.getElementById('timeline-close').click();
        resolveGenerate({ success: true, data: { jobId: 'job-9' } });
        await new Promise(r => setTimeout(r, 5));
        assert.equal(cancelCalls, cancelCountBefore + 1);
        rejectCancel(new Error('cancel failed'));
        await new Promise(r => setTimeout(r, 5));
        rejectNextPrepare(Object.assign(new Error('Timeline operation failed'), { code: 'timeline-input' }));
        await new Promise(r => setTimeout(r, 5));
        assert.equal(cancelCalls, cancelCountBefore + 1, 'stale prepare reject must not fall through to duplicate cancel()');
        await progressCb({ jobId: 'job-9', phase: 'cancelled', code: 'timeline-cancelled', calls: 0 });
        assert.equal(tlDoc.getElementById('timeline-form').hidden, false);

        // R14-W3a: failed progress after close+reopen initializes reopened email, wipes #timeline-source-content, and close-before-settlement never triggers open()
        tlDoc.getElementById('timeline-close').click();
        await tl.open({ id: 'm10', accountId: 'a1', subject: 'Tenth' });
        tlDoc.getElementById('timeline-mode').value = 'case';
        tlDoc.getElementById('timeline-mode').dispatchEvent(new tlWin.Event('change'));
        await new Promise(r => setTimeout(r, 5));
        assert.equal(tlDoc.getElementById('timeline-selection').children.length, 1);
        tlDoc.querySelector('#timeline-selection .timeline-source-button').click();
        await new Promise(r => setTimeout(r, 5));
        assert.match(tlDoc.getElementById('timeline-source-content').textContent, /Secret body from a1/);
        tlDoc.getElementById('timeline-mode').value = 'thread';
        tlDoc.getElementById('timeline-mode').dispatchEvent(new tlWin.Event('change'));
        await new Promise(r => setTimeout(r, 5));
        tlDoc.getElementById('timeline-form').dispatchEvent(new tlWin.Event('submit', { bubbles: true, cancelable: true }));
        await new Promise(r => setTimeout(r, 5));
        resolveGenerate({ success: true, data: { jobId: 'job-10' } });
        await new Promise(r => setTimeout(r, 5));
        tlDoc.getElementById('timeline-close').click();
        await tl.open({ id: 'm11', accountId: 'a2', subject: 'Account 2' });
        assert.equal(tlDoc.getElementById('timeline-form').hidden, true);
        assert.equal(tlDoc.getElementById('timeline-selection').children.length, 0);
        assert.equal(tlDoc.getElementById('timeline-source-content').textContent, '');
        resolveCancel({ success: true, data: {} });
        await progressCb({ jobId: 'job-10', phase: 'failed', code: 'timeline-validation', calls: 1 });
        assert.equal(tlDoc.getElementById('timeline-form').hidden, false);
        assert.equal(tlDoc.getElementById('timeline-generate').disabled, false);
        assert.match(tlDoc.getElementById('timeline-thread-scope').textContent, /a2@fixture\.invalid/);
        assert.equal(tlDoc.getElementById('timeline-case-title').value, 'Account 2');
        assert.equal(tlDoc.getElementById('timeline-source-content').textContent, '');
        assert.equal(tlDoc.getElementById('timeline-selection').children.length, 0);
        assert.match(tlDoc.getElementById('timeline-status').textContent, /AI output failed validation.*1 AI request was attempted/);
        tlDoc.getElementById('timeline-mode').value = 'case';
        tlDoc.getElementById('timeline-mode').dispatchEvent(new tlWin.Event('change'));
        await new Promise(r => setTimeout(r, 5));
        assert.equal(tlDoc.getElementById('timeline-case').hidden, false);
        assert.match(tlDoc.getElementById('timeline-case-scope').textContent, /a2@fixture\.invalid/);
        tlDoc.getElementById('timeline-close').click();

        // Closing again before cancellation settles must not trigger open() or expose zombie form
        await tl.open({ id: 'm13', accountId: 'a1', subject: 'Before Cancel Close' });
        tlDoc.getElementById('timeline-form').dispatchEvent(new tlWin.Event('submit', { bubbles: true, cancelable: true }));
        await new Promise(r => setTimeout(r, 5));
        resolveGenerate({ success: true, data: { jobId: 'job-13' } });
        await new Promise(r => setTimeout(r, 5));
        tlDoc.getElementById('timeline-close').click();
        await tl.open({ id: 'm14', accountId: 'a2', subject: 'Closed Before Settlement' });
        tlDoc.getElementById('timeline-close').click();
        resolveCancel({ success: true, data: {} });
        await progressCb({ jobId: 'job-13', phase: 'cancelled', code: 'timeline-cancelled', calls: 0 });
        assert.equal(tlDoc.getElementById('timeline-dialog').open, false);
        assert.equal(tlDoc.getElementById('timeline-form').hidden, true);
        assert.equal(prepareCalls.includes('m14'), false);

        failNextPrepare = true;
        const pOpen12 = tl.open({ id: 'm12', accountId: 'a2', subject: 'Account 2 Failed Open' });
        await new Promise(r => setTimeout(r, 5));
        rejectNextPrepare(Object.assign(new Error('Timeline operation failed'), { code: 'ai-consent-required' }));
        await pOpen12;
        failNextPrepare = true;
        tlDoc.getElementById('timeline-mode').value = 'case';
        tlDoc.getElementById('timeline-mode').dispatchEvent(new tlWin.Event('change'));
        await new Promise(r => setTimeout(r, 5));
        assert.equal(tlDoc.getElementById('timeline-selection').children.length, 0);
        assert.equal(tlDoc.getElementById('timeline-candidates').children.length, 0);
        rejectNextPrepare(Object.assign(new Error('Timeline operation failed'), { code: 'ai-consent-required' }));
        await new Promise(r => setTimeout(r, 5));
        assert.equal(tlDoc.getElementById('timeline-selection').children.length, 0);
        assert.equal(tlDoc.getElementById('timeline-candidates').children.length, 0);
      } finally {
        tlDom.window.close();
      }

      // 3. compose-draft-tools: superseded dialog async close does not steal focus via stale restoreFocus
      const dtDom = new JSDOM('<!doctype html><html><body></body></html>', { url: 'https://fixture.invalid/', runScripts: 'outside-only' });
      try {
        const dtWin = dtDom.window;
        dtWin.HTMLDialogElement.prototype.showModal = function () { this.open = true; };
        dtWin.HTMLDialogElement.prototype.close = function () {
          this.open = false;
          setTimeout(() => this.dispatchEvent(new dtWin.Event('close')), 0);
        };
        const dtCtx = dtDom.getInternalVMContext();
        vm.runInContext(fs.readFileSync(path.join(root, 'compose-draft-tools.js'), 'utf8'), dtCtx);
        const restored = [];
        dtWin.morrowComposeDraftTools.compare({ subject: 'A', textBody: '1' }, { subject: 'B', textBody: '2' }, () => restored.push('r1'));
        dtWin.morrowComposeDraftTools.compare({ subject: 'C', textBody: '3' }, { subject: 'D', textBody: '4' }, () => restored.push('r2'));
        await new Promise(r => setTimeout(r, 20));
        assert.deepEqual(restored, []);
        dtWin.morrowComposeDraftTools.close();
        await new Promise(r => setTimeout(r, 20));
        assert.deepEqual(restored, ['r2']);
      } finally {
        dtDom.window.close();
      }
    }

    // R8-W2 regression: mail-templates catches sanitizer style-budget throws without stale previews or uncaught exceptions
    {
      const oversizedHtml = '<style>p{font-family:"' + 'x'.repeat(10000) + '"}</style>'
        + '<p>Oversized body</p>'.repeat(30);
      const templates = [
        { id: 'tpl-a', name: 'Alpha', subject: 'Sub Alpha', htmlBody: '<p>Valid A</p>' },
        { id: 'tpl-bad', name: 'Beta', subject: 'Sub Beta', htmlBody: oversizedHtml },
        { id: 'tpl-c', name: 'Gamma', subject: 'Sub Gamma', htmlBody: '<p>Valid C</p>' },
      ];
      let presentCalls = 0;
      const tplFixture = bootDom({
        role: 'main',
        url: 'https://fixture.invalid/?role=compose',
        invoke: async (channel) => {
          if (channel === 'mail:listTemplates') return { success: true, data: templates };
          return { success: true, data: null };
        },
      });
      try {
        const win = tplFixture.window;
        const doc = tplFixture.document;
        if (!win.CSS || !win.CSS.highlights) {
          const hl = new Map();
          win.CSS = { highlights: { set: (k, v) => hl.set(k, v), get: k => hl.get(k), delete: k => hl.delete(k), has: k => hl.has(k), clear: () => hl.clear() } };
        }
        if (typeof win.matchMedia !== 'function') {
          win.matchMedia = () => ({ matches: true, addEventListener() {}, removeEventListener() {} });
        }
        const tplComposeEditor = doc.getElementById('compose-editor');
        if (tplComposeEditor && tplComposeEditor.isContentEditable === undefined) {
          Object.defineProperty(tplComposeEditor, 'isContentEditable', {
            configurable: true,
            get() { return this.getAttribute('contenteditable') === 'true'; },
          });
        }
        tplFixture.run(`
          state.accounts = [{ id: 'box-1', email: 'me@example.test', platform: 'imap', bodyEpoch: 0, folders: { primary: [], more: [] } }];
          state.accountId = 'box-1';
          state.composeInputVersions = { to: 0, cc: 0, bcc: 0, subject: 0, body: 0 };
          wire();
          presentCompose = async () => { globalThis.__presentCalls = (globalThis.__presentCalls || 0) + 1; };
        `);
        doc.getElementById('rail-templates').click();
        await new Promise(r => setImmediate(r));
        const buttons = [...doc.querySelectorAll('#templates-list button')];
        assert.equal(buttons.length, 3);

        // 1. selectTemplate clears old preview and catches oversized style throw
        buttons[0].click();
        assert.equal(doc.getElementById('template-title').textContent, 'Alpha');
        assert.equal(doc.getElementById('template-preview').textContent, 'Valid A');
        buttons[1].click();
        assert.equal(doc.getElementById('template-title').textContent, 'Beta');
        assert.equal(doc.getElementById('template-subject').textContent, 'Sub Beta');
        assert.doesNotMatch(doc.getElementById('template-preview').textContent, /Valid A/);
        assert.equal(doc.getElementById('templates-status').classList.contains('error'), true);
        assert.match(doc.getElementById('templates-status').textContent, /Quoted HTML style limit exceeded/);

        // 2. openEditor and writeEmail catch oversized style throw cleanly
        doc.getElementById('template-edit-open').click();
        assert.equal(doc.getElementById('template-edit').open, false);
        assert.equal(doc.getElementById('template-body').innerHTML, '');
        assert.match(doc.getElementById('templates-status').textContent, /Quoted HTML style limit exceeded/);

        await doc.getElementById('template-write').onclick();
        presentCalls = tplFixture.run('globalThis.__presentCalls || 0');
        assert.equal(presentCalls, 0);
        assert.match(doc.getElementById('templates-status').textContent, /Quoted HTML style limit exceeded/);

        // Switching to valid template C clears error status and renders preview
        buttons[2].click();
        assert.equal(doc.getElementById('template-title').textContent, 'Gamma');
        assert.equal(doc.getElementById('template-preview').textContent, 'Valid C');
        assert.equal(doc.getElementById('templates-status').classList.contains('error'), false);

        // 3. applyPicker catches oversized style throw without wiping compose editor or closing picker
        tplFixture.run(`
          state.composeMeta = { kind: 'new', accountId: 'box-1', fromAddress: 'me@example.test', ordinaryDraftResume: false };
          state.composeSession = 1;
          state.composeIdentity = { accountId: 'box-1', fromAddress: 'me@example.test' };
          state.composeInitializing = false;
          state.composePending = false;
          state.composeQueued = false;
          state.composeIdentityError = null;
          state.draftWrite = null;
          state.signatures = [];
          $('compose-subject').value = 'Keep subject';
          $('compose-editor').innerHTML = '<p>Keep existing</p>';
          openDialog('compose');
          morrowMailTemplates.syncComposeButton();
        `);
        doc.getElementById('compose-template-open').click();
        await new Promise(r => setImmediate(r));
        assert.equal(doc.getElementById('compose-template-picker').open, true);
        const tplSelect = doc.getElementById('compose-template-select');
        tplSelect.value = 'tpl-bad';
        tplSelect.onchange();
        doc.getElementById('compose-template-apply').click();
        assert.equal(doc.getElementById('compose-template-picker').open, true);
        assert.equal(doc.getElementById('compose-subject').value, 'Keep subject');
        assert.match(doc.getElementById('compose-editor').textContent, /Keep existing/);
        assert.equal(doc.getElementById('compose-template-status').classList.contains('error'), true);
        assert.match(doc.getElementById('compose-template-status').textContent, /Quoted HTML style limit exceeded/);

        tplSelect.value = 'tpl-a';
        tplSelect.onchange();
        assert.equal(doc.getElementById('compose-template-status').classList.contains('error'), false);
        doc.getElementById('compose-template-apply').click();
        assert.equal(doc.getElementById('compose-template-picker').open, false);
        assert.equal(doc.getElementById('compose-subject').value, 'Sub Alpha');
        assert.match(doc.getElementById('compose-editor').textContent, /Valid A/);
      } finally {
        tplFixture.dom.window.close();
      }
    }

    // R9-W1 regressions: 6 basic-feature fixes (paste image, full-dialog drop, #compose-file cancel, virtual folder badges, searchDateRange/Outbox restore, signature Delete lock)
    {
      const accounts = [
        {
          id: 'a1',
          email: 'alpha@example.test',
          platform: 'imap',
          bodyEpoch: 1,
          folders: {
            primary: [
              { id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox', unreadCount: 2, totalCount: 10 },
              { id: '__morrow_unread__', name: 'Unread', wellKnownName: 'unread', type: 'virtual', view: { unread: true }, unreadCount: 0, totalCount: 7 },
              { id: '__morrow_starred__', name: 'Starred', wellKnownName: 'starred', type: 'virtual', view: { flagged: true }, unreadCount: 0, totalCount: 4 },
              { id: '__morrow_snoozed__', name: 'Snoozed', wellKnownName: 'snoozed', type: 'virtual', view: { snoozed: true }, unreadCount: 0, totalCount: 2 },
            ],
            more: [
              { id: 'Archive', name: 'Archive', wellKnownName: 'archive', unreadCount: 0, totalCount: 3 },
            ],
          },
        },
        {
          id: 'a2',
          email: 'beta@example.test',
          platform: 'imap',
          bodyEpoch: 1,
          folders: {
            primary: [
              { id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox', unreadCount: 1, totalCount: 5 },
            ],
            more: [],
          },
        },
      ];
      let uploadCount = 0;
      const searchCalls = [];
      const listCacheCalls = [];
      let deleteRequests = [];
      let signaturesData = [
        { id: 'sig-1', accountId: 'a1', name: 'Default Sig', text: 'Alpha Sig', html: '<p>Alpha Sig</p>', isDefault: true, domains: [] },
        { id: 'sig-2', accountId: 'a1', name: 'Domain Sig', text: 'Domain Sig', html: '<p>Domain Sig</p>', isDefault: false, domains: ['work.example.test'] },
      ];
      let outboxRows = [
        { id: 'out-1', accountId: 'a1', outbox: true, to: 'bob@example.test', subject: 'Queued message', sendAt: '2026-12-15T10:00:00Z', status: 'pending' },
      ];
      const r9Fixture = bootDom({
        role: 'main',
        url: 'https://fixture.invalid/',
        invoke: async (channel, payload) => {
          if (channel === 'mail:uploadAttachment') {
            uploadCount += 1;
            return {
              success: true,
              data: {
                id: 'blob-' + uploadCount,
                storageUrl: 'local:blob-' + uploadCount,
                filename: payload.filename,
                mimeType: payload.mimeType,
                size: payload.fileBytes?.length || 0,
              },
            };
          }
          if (channel === 'mail:listScheduled') {
            return { success: true, data: { rows: payload.includeRows ? outboxRows : [], outboxTotal: outboxRows.length, reviewCount: 0, hasMore: false } };
          }
          if (channel === 'mail:searchLocal') {
            searchCalls.push(JSON.parse(JSON.stringify(payload)));
            return {
              success: true,
              data: [{ id: 'sr-1', accountId: payload.accountId || 'a1', folderId: 'INBOX', subject: 'Search match: ' + payload.query, from: 'sender@example.test', date: '2026-12-10T09:00:00Z' }],
            };
          }
          if (channel === 'mail:listFromCache') {
            listCacheCalls.push(JSON.parse(JSON.stringify(payload)));
            return {
              success: true,
              data: {
                emails: [{ id: 'msg-' + (payload.folderId || 'all'), accountId: payload.accountId || 'a1', folderId: payload.folderId || 'INBOX', subject: 'Cached ' + (payload.folderId || 'all'), date: '2026-12-10T08:00:00Z' }],
                total: 1,
                hasMoreInCache: false,
              },
            };
          }
          if (channel === 'emailBrain:getComposeSettings') {
            return { success: true, data: { accounts: { a1: { aliases: [{ address: 'alias@work.example.test' }] } } } };
          }
          if (channel === 'mail:listSignatures') {
            return {
              success: true,
              data: {
                signatures: signaturesData.map(row => ({ ...row })),
                defaultSignatureByAccount: { a1: signaturesData.find(s => s.isDefault)?.id || '' },
                signatureByDomainPerAccount: {
                  a1: signaturesData.some(s => s.id === 'sig-2') ? { 'work.example.test': 'sig-2' } : {},
                },
              },
            };
          }
          if (channel === 'mail:deleteSignature') {
            return new Promise((resolve, reject) => {
              deleteRequests.push({ id: payload.id, resolve, reject });
            });
          }
          if (channel === 'mail:listAccounts') return { success: true, data: accounts };
          return { success: true, data: null };
        },
      });
      try {
        const win = r9Fixture.window;
        const doc = r9Fixture.document;
        if (!win.CSS || !win.CSS.highlights) {
          const hl = new Map();
          win.CSS = { highlights: { set: (k, v) => hl.set(k, v), get: k => hl.get(k), delete: k => hl.delete(k), has: k => hl.has(k), clear: () => hl.clear() } };
        }
        if (typeof win.matchMedia !== 'function') {
          win.matchMedia = () => ({ matches: true, addEventListener() {}, removeEventListener() {} });
        }
        const composeEditor = doc.getElementById('compose-editor');
        if (composeEditor && composeEditor.isContentEditable === undefined) {
          Object.defineProperty(composeEditor, 'isContentEditable', {
            configurable: true,
            get() { return this.getAttribute('contenteditable') === 'true'; },
          });
        }
        r9Fixture.run(`
          state.accounts = ${JSON.stringify(accounts)};
          state.accountId = 'a1';
          state.folderId = 'INBOX';
          state.prefs.snooze = true;
          state.composeInputVersions = { to: 0, cc: 0, bcc: 0, subject: 0, body: 0 };
          wire();
          renderAccounts();
        `);

        // Bug 4: virtual folder badges read totalCount (>0 shown, 0 hidden) across initial & cached re-render
        const unreadBadge = doc.querySelector('#folders button.folder[data-account-id="a1"][data-folder-id="__morrow_unread__"] .count');
        const starredBadge = doc.querySelector('#folders button.folder[data-account-id="a1"][data-folder-id="__morrow_starred__"] .count');
        const snoozedBadge = doc.querySelector('#folders button.folder[data-account-id="a1"][data-folder-id="__morrow_snoozed__"] .count');
        assert.equal(unreadBadge?.hidden, false);
        assert.equal(unreadBadge?.textContent, '7');
        assert.equal(starredBadge?.hidden, false);
        assert.equal(starredBadge?.textContent, '4');
        assert.equal(snoozedBadge?.hidden, false);
        assert.equal(snoozedBadge?.textContent, '2');
        r9Fixture.run(`
          state.accounts[0].folders.primary[1].totalCount = 1;
          state.accounts[0].folders.primary[2].totalCount = 0;
          renderAccounts();
        `);
        assert.equal(unreadBadge?.textContent, '1');
        assert.equal(unreadBadge?.hidden, false);
        assert.equal(starredBadge?.textContent, '');
        assert.equal(starredBadge?.hidden, true);

        // Open compose for Bugs 1, 2, 3
        r9Fixture.run(`
          state.composeMeta = { kind: 'new', accountId: 'a1', fromAddress: 'alpha@example.test', ordinaryDraftResume: false };
          state.composeSession = 10;
          state.composeIdentity = { accountId: 'a1', fromAddress: 'alpha@example.test' };
          state.composeInitializing = false;
          state.composePending = false;
          state.composeQueued = false;
          state.composeIdentityError = null;
          state.composeAttachments = [];
          state.composeFileJobs = [];
          state.composeBaseline = composeSnapshot();
          openDialog('compose');
        `);
        const composeDialog = doc.getElementById('compose');
        assert.equal(composeDialog.open, true);

        // Bug 1a: paste screenshot from clipboardData.files attaches image + shows compose status
        const makePasteEvent = ({ html: htmlData = '', text: textData = '', files = [], items = [] } = {}) => {
          const ev = new win.Event('paste', { bubbles: true, cancelable: true });
          ev.clipboardData = {
            getData: (type) => (type === 'text/html' ? htmlData : type === 'text/plain' ? textData : ''),
            files,
            items,
          };
          return ev;
        };
        const shotBytes = new Uint8Array([137, 80, 78, 71]);
        const evShot = makePasteEvent({
          files: [{ name: '', type: 'image/png', size: shotBytes.length, arrayBuffer: async () => shotBytes.buffer }],
        });
        composeEditor.dispatchEvent(evShot);
        assert.equal(evShot.defaultPrevented, true);
        assert.match(doc.getElementById('compose-status').textContent, /Attaching pasted-image\.png/);
        await new Promise(r => setImmediate(r));
        assert.equal(r9Fixture.run('state.composeAttachments.map(a => a.filename).join(",")'), 'pasted-image.png');
        assert.match(doc.getElementById('compose-status').textContent, /Attached pasted-image\.png/);

        // Bug 1b: paste via clipboardData.items + webkit-fake-url wrapper attaches file cleanly
        const jpgBytes = new Uint8Array([255, 216, 255]);
        const evItem = makePasteEvent({
          html: '<img src="webkit-fake-url://shot-2">',
          items: [{ kind: 'file', type: 'image/jpeg', getAsFile: () => ({ name: 'clip.jpg', type: 'image/jpeg', size: jpgBytes.length, arrayBuffer: async () => jpgBytes.buffer }) }],
        });
        composeEditor.dispatchEvent(evItem);
        assert.equal(evItem.defaultPrevented, true);
        await new Promise(r => setImmediate(r));
        assert.equal(r9Fixture.run('state.composeAttachments.map(a => a.filename).join(",")'), 'pasted-image.png,clip.jpg');

        // Bug 1c: unsupported image sources stripped by sanitizer show clear status notice instead of silent disappear
        for (const badSrc of [
          'webkit-fake-url://1234',
          'file:///Users/alice/shot.png',
          'blob:https://fixture.invalid/abc',
          'data:image/svg+xml;base64,PHN2Zz4=',
        ]) {
          doc.getElementById('compose-status').textContent = '';
          const evBad = makePasteEvent({ html: `<img src="${badSrc}">` });
          composeEditor.dispatchEvent(evBad);
          assert.equal(evBad.defaultPrevented, true);
          assert.equal(doc.getElementById('compose-status').classList.contains('error'), true);
          assert.match(doc.getElementById('compose-status').textContent, /Unsupported pasted image was removed/);
        }

        // Bug 1d: mixed text + unsupported image inserts text and still notifies about removed image
        doc.getElementById('compose-status').textContent = '';
        doc.execCommand = (cmd, _ui, val) => {
          if (cmd === 'insertHTML') { composeEditor.innerHTML += val; return true; }
          return false;
        };
        const evMixed = makePasteEvent({
          html: '<p>Keep text</p><img src="file:///Users/alice/shot.png">',
          text: 'Keep text',
        });
        composeEditor.dispatchEvent(evMixed);
        assert.match(composeEditor.textContent, /Keep text/);
        assert.equal(composeEditor.querySelector('img'), null);
        assert.equal(doc.getElementById('compose-status').classList.contains('error'), true);
        assert.match(doc.getElementById('compose-status').textContent, /Unsupported pasted image was removed/);

        // Bug 1e: supported data:image/png inline paste still works when no clipboard files
        doc.getElementById('compose-status').textContent = '';
        const evValidImg = makePasteEvent({ html: '<img src="data:image/png;base64,iVBORw0KGgo=" alt="ok">' });
        composeEditor.dispatchEvent(evValidImg);
        assert.ok(composeEditor.querySelector('img[src^="data:image/png;base64,"]'));
        assert.equal(doc.getElementById('compose-status').classList.contains('error'), false);

        // Bug 2: drag-and-drop covers entire #compose dialog & .compose-files without child-leave flicker
        const cssText = fs.readFileSync(path.join(root, 'app.css'), 'utf8');
        assert.ok(cssText.includes('#compose.drop-target') && cssText.includes('#compose.drop-target .compose-files'));
        const composeFilesZone = composeDialog.querySelector('.compose-files');
        const makeDragEvent = (type, files = []) => {
          const ev = new win.Event(type, { bubbles: true, cancelable: true });
          ev.dataTransfer = { types: ['Files'], files, dropEffect: 'none' };
          return ev;
        };
        composeDialog.dispatchEvent(makeDragEvent('dragenter'));
        assert.equal(composeDialog.classList.contains('drop-target'), true);
        composeFilesZone.dispatchEvent(makeDragEvent('dragenter'));
        composeDialog.dispatchEvent(makeDragEvent('dragleave'));
        assert.equal(composeDialog.classList.contains('drop-target'), true, 'moving between dialog and .compose-files must keep highlight');
        composeFilesZone.dispatchEvent(makeDragEvent('dragleave'));
        assert.equal(composeDialog.classList.contains('drop-target'), false);

        const dropBytes = new Uint8Array([1, 2, 3, 4, 5]);
        composeFilesZone.dispatchEvent(makeDragEvent('dragenter'));
        assert.equal(composeDialog.classList.contains('drop-target'), true);
        composeFilesZone.dispatchEvent(makeDragEvent('drop', [{ name: 'dropped.txt', type: 'text/plain', size: dropBytes.length, arrayBuffer: async () => dropBytes.buffer }]));
        assert.equal(composeDialog.classList.contains('drop-target'), false);
        await new Promise(r => setImmediate(r));
        assert.equal(r9Fixture.run('state.composeAttachments.map(a => a.filename).join(",")'), 'pasted-image.png,clip.jpg,dropped.txt');

        // Bug 3: #compose-file cancel event does not bubble up to close #compose
        const fileInput = doc.getElementById('compose-file');
        const fileCancel = new win.Event('cancel', { bubbles: true, cancelable: true });
        fileInput.dispatchEvent(fileCancel);
        assert.equal(composeDialog.open, true, '#compose-file cancel must not close compose dialog');

        const childCancel = new win.Event('cancel', { bubbles: true, cancelable: true });
        composeFilesZone.dispatchEvent(childCancel);
        assert.equal(composeDialog.open, true, 'non-dialog target cancel must be ignored by dialog listener');

        // Reset compose baseline before direct dialog Escape cancel check
        r9Fixture.run('state.composeAttachments = []; state.composeBaseline = composeSnapshot();');
        composeDialog.dispatchEvent(new win.Event('cancel', { bubbles: false, cancelable: true }));
        await new Promise(r => setImmediate(r));
        assert.equal(composeDialog.open, false);

        // Bug 5a: searchDateRange resets when switching folders or aggregate views
        doc.getElementById('search-query').value = 'invoice';
        doc.getElementById('search-date-from').value = '2026-12-01';
        doc.getElementById('search-date-through').value = '2026-12-10';
        await r9Fixture.run('applySearch()');
        assert.equal(r9Fixture.run('JSON.stringify(state.searchDateRange)'), JSON.stringify({ dateFrom: '2026-12-01', dateThrough: '2026-12-10' }));
        assert.equal(searchCalls.at(-1).dateFrom, '2026-12-01');
        assert.equal(searchCalls.at(-1).dateThrough, '2026-12-10');
        assert.match(doc.getElementById('search-dates-summary').textContent, /2026-12-01 to 2026-12-10/);

        await r9Fixture.run("selectFolder('a1', 'Archive')");
        assert.equal(r9Fixture.run('state.searchDateRange'), null);
        assert.equal(doc.getElementById('search-date-from').value, '');
        assert.equal(doc.getElementById('search-date-through').value, '');
        assert.equal(doc.getElementById('search-dates-summary').textContent, 'Search dates');

        doc.getElementById('search-query').value = 'tax';
        doc.getElementById('search-date-from').value = '2026-11-01';
        await r9Fixture.run('applySearch()');
        assert.equal(r9Fixture.run('JSON.stringify(state.searchDateRange)'), JSON.stringify({ dateFrom: '2026-11-01', dateThrough: '' }));
        await r9Fixture.run("selectAggregateMail('inbox')");
        assert.equal(r9Fixture.run('state.searchDateRange'), null);
        assert.equal(doc.getElementById('search-date-from').value, '');
        assert.equal(doc.getElementById('search-dates-summary').textContent, 'Search dates');

        // Bug 5b: Outbox search clear restores Outbox; folder switch clears return origin
        await r9Fixture.run('selectOutbox()');
        assert.equal(r9Fixture.run('state.outbox'), true);
        assert.equal(r9Fixture.run('state.emails.map(e => e.id).join(",")'), 'out-1');
        doc.getElementById('search-query').value = 'queued';
        await r9Fixture.run('applySearch()');
        assert.equal(r9Fixture.run('state.outbox'), false);
        assert.equal(r9Fixture.run('state.query'), 'queued');
        assert.equal(r9Fixture.run('state.emails.map(e => e.id).join(",")'), 'sr-1');

        doc.getElementById('search-query').value = '';
        doc.getElementById('search-query').dispatchEvent(new win.Event('input', { bubbles: true }));
        await new Promise(r => setImmediate(r));
        assert.equal(r9Fixture.run('state.query'), '');
        assert.equal(r9Fixture.run('state.outbox'), true, 'clearing search started from Outbox must restore Outbox');
        assert.equal(r9Fixture.run('state.emails.map(e => e.id).join(",")'), 'out-1');
        assert.equal(doc.querySelector('#folders button.outbox')?.getAttribute('aria-current'), 'true');

        // Switching to a regular folder while searching from Outbox cancels Outbox return
        doc.getElementById('search-query').value = 'queued';
        await r9Fixture.run('applySearch()');
        await r9Fixture.run("selectFolder('a1', 'INBOX')");
        doc.getElementById('search-query').value = 'follow';
        await r9Fixture.run('applySearch()');
        doc.getElementById('search-query').value = '';
        doc.getElementById('search-query').dispatchEvent(new win.Event('input', { bubbles: true }));
        await new Promise(r => setImmediate(r));
        assert.equal(r9Fixture.run('state.outbox'), false, 'switching folders clears Outbox search return origin');

        // Bug 6: signature Delete button shows "Deleting…" & locks against rapid double clicks
        r9Fixture.run("openSignatures('a1')");
        await new Promise(r => setImmediate(r));
        await new Promise(r => setImmediate(r));
        const delButtons = [...doc.querySelectorAll('#signature-list button[data-action="delete-signature"]')];
        assert.equal(delButtons.length, 2);
        const firstDel = delButtons[0];
        const secondDel = delButtons[1];
        firstDel.click();
        assert.equal(deleteRequests.length, 1);
        assert.equal(firstDel.disabled, true);
        assert.equal(firstDel.textContent, 'Deleting…');
        assert.equal(secondDel.disabled, true);
        assert.equal(doc.getElementById('signatures-status').textContent, 'Deleting…');

        // Rapid second click & direct call must be ignored while delete is in flight
        firstDel.click();
        await r9Fixture.run("removeSignatureIdentity({ key: 'default', kind: 'default', signatureId: 'sig-1' })");
        assert.equal(deleteRequests.length, 1);

        // Failure resets lock & button text so user can retry
        deleteRequests[0].reject(new Error('Delete blocked'));
        await new Promise(r => setImmediate(r));
        await new Promise(r => setImmediate(r));
        assert.equal(firstDel.disabled, false);
        assert.equal(firstDel.textContent, 'Delete');
        assert.equal(secondDel.disabled, false);
        assert.equal(doc.getElementById('signatures-status').classList.contains('error'), true);
        assert.match(doc.getElementById('signatures-status').textContent, /Delete blocked/);

        // Retry succeeds and reloads signature list
        firstDel.click();
        assert.equal(deleteRequests.length, 2);
        assert.equal(firstDel.disabled, true);
        assert.equal(firstDel.textContent, 'Deleting…');
        signaturesData = signaturesData.filter(s => s.id !== 'sig-1');
        deleteRequests[1].resolve({ deleted: true });
        await new Promise(r => setImmediate(r));
        await new Promise(r => setImmediate(r));
        await new Promise(r => setImmediate(r));
        assert.equal(doc.getElementById('signatures-status').textContent, 'Deleted.');
        assert.equal(doc.querySelectorAll('#signature-list button[data-action="delete-signature"]').length, 1);
      } finally {
        r9Fixture.dom.window.close();
      }
    }

    // R17-W2 regressions: Compose "No signature" -> re-pick signature preserves rich-text formatting & quotes
    {
      const sigFixture = bootDom({
        role: 'compose',
        url: 'https://fixture.invalid/?role=compose',
        invoke: async (channel, payload) => {
          if (channel === 'config:getTheme') return 'light';
          if (channel === 'morrow:configGetAccent') return '#193C34';
          if (channel === 'mail:listAccounts') {
            return {
              success: true,
              data: [{ id: 'a1', email: 'ada@example.test', platform: 'imap', bodyEpoch: 1, folders: { primary: [], more: [] } }],
            };
          }
          if (channel === 'mail:getComposeContext') {
            return {
              success: true,
              data: {
                fromAddress: payload?.fromAddress || 'ada@example.test',
                selfAddresses: ['ada@example.test', 'alias@work.example.test'],
                sendAs: [{ email: 'ada@example.test' }, { email: 'alias@work.example.test' }],
                defaultCc: [],
                defaultBcc: [],
                settings: { accounts: {}, ccByDomain: {}, bccByDomain: {} },
              },
            };
          }
          if (channel === 'mail:listSignatures') {
            return {
              success: true,
              data: {
                signatures: [
                  { id: 'sig-a', accountId: 'a1', name: 'Primary', text: 'Best,\nAda', html: '<div>Best,</div><div><b>Ada</b></div>' },
                  { id: 'sig-b', accountId: 'a1', name: 'Secondary', text: 'Cheers, Ada', html: '<p><i>Cheers, Ada</i></p>' },
                  { id: 'sig-work', accountId: 'a1', name: 'Work', text: 'Work Sig', html: '<p><u>Work Sig</u></p>' },
                ],
                defaultSignaturePerAccount: { a1: 'sig-a' },
                signatureByDomainPerAccount: { a1: { 'work.example.test': 'sig-work' } },
              },
            };
          }
          if (channel === 'mail:listThreadMessages') return { success: true, data: [] };
          if (channel === 'nativeAgent:home:replyTarget') return { success: true, data: null };
          return { success: true, data: null };
        },
      });
      try {
        const win = sigFixture.window;
        const doc = sigFixture.document;
        if (!win.CSS || !win.CSS.highlights) {
          const hl = new Map();
          win.CSS = { highlights: { set: (k, v) => hl.set(k, v), get: k => hl.get(k), delete: k => hl.delete(k), has: k => hl.has(k), clear: () => hl.clear() } };
        }
        sigFixture.run(`
          state.accounts = [{ id: 'a1', email: 'ada@example.test', platform: 'imap', bodyEpoch: 1, folders: { primary: [], more: [] } }];
          state.accountId = 'a1';
          state.prefs.images = false;
          state.prefs.aiReply = false;
          state.prefs.scheduleDelay = 0;
          wire();
        `);

        // 1. New compose: rich HTML survives default sig -> No signature -> re-pick -> No signature -> re-pick without <br> buildup
        await sigFixture.run(`openCompose({ accountId: 'a1', kind: 'new' })`);
        const editor = doc.getElementById('compose-editor');
        const sigSelect = doc.getElementById('signature');
        assert.equal(sigSelect.value, 'sig-a');

        const richBlock = doc.createElement('div');
        richBlock.innerHTML = '<p><strong>Bold update</strong> with <a href="https://docs.example.test/spec">spec link</a> and <span style="color:#c0392b">accent</span></p><ul><li>Item one</li></ul>';
        editor.insertBefore(doc.createElement('br'), editor.firstChild);
        editor.insertBefore(doc.createElement('br'), editor.firstChild);
        editor.insertBefore(richBlock, editor.firstChild);
        editor.dispatchEvent(new win.Event('input', { bubbles: true }));

        const pickSig = (value) => {
          sigSelect.value = value;
          sigSelect.dispatchEvent(new win.Event('change', { bubbles: true }));
        };

        pickSig('');
        assert.equal(editor.querySelector('[data-compose-signature]'), null);
        assert.equal(editor.querySelectorAll('br').length, 0, 'removing signature cleans trailing separator breaks');
        assert.ok(editor.querySelector('strong') && editor.querySelector('a[href="https://docs.example.test/spec"]') && editor.querySelector('li'));
        assert.doesNotMatch(doc.getElementById('compose-body').value, /Best,|Ada/);

        pickSig('sig-b');
        assert.ok(editor.querySelector('strong'), 'strong survives re-picking signature after No signature');
        assert.ok(editor.querySelector('a[href="https://docs.example.test/spec"]'), 'link survives re-picking signature');
        assert.ok(editor.querySelector('li'), 'list survives re-picking signature');
        assert.equal(editor.querySelector('[data-compose-signature] i')?.textContent, 'Cheers, Ada');
        assert.equal(editor.querySelectorAll('br').length, 2, 'single separator pair before signature');
        assert.match(doc.getElementById('compose-body').value, /Bold update[\s\S]*Cheers, Ada/);
        const payloadB = JSON.parse(sigFixture.run('JSON.stringify(composePayload(composeAccount()))')).body;
        assert.match(payloadB, /<strong>Bold update<\/strong>/);
        assert.match(payloadB, /href="https:\/\/docs\.example\.test\/spec"/);
        assert.match(payloadB, /Cheers, Ada/);

        pickSig('');
        pickSig('sig-a');
        assert.ok(editor.querySelector('strong') && editor.querySelector('a[href="https://docs.example.test/spec"]'));
        assert.equal(editor.querySelectorAll('br').length, 2, 'repeated toggles do not accumulate <br> nodes');

        // 2. Typing text identical to old signature while "No signature" is active must not strip authored text
        pickSig('');
        const literal = doc.createElement('p');
        literal.textContent = 'Best,\nAda';
        editor.appendChild(literal);
        editor.dispatchEvent(new win.Event('input', { bubbles: true }));
        pickSig('sig-b');
        assert.match(doc.getElementById('compose-body').value, /Best,\s*Ada[\s\S]*Cheers, Ada/);

        // 3. "No signature" still blocks automatic From-change signature overwrite while preserving rich text
        pickSig('');
        const fromSelect = doc.getElementById('compose-from');
        fromSelect.value = 'alias@work.example.test';
        fromSelect.dispatchEvent(new win.Event('change', { bubbles: true }));
        assert.equal(sigSelect.value, '');
        assert.equal(editor.querySelector('[data-compose-signature]'), null);
        assert.ok(editor.querySelector('strong') && editor.querySelector('a[href="https://docs.example.test/spec"]'));

        // 4. Reply compose: edited [data-compose-reply-quote] and rich reply survive No signature -> re-pick
        await sigFixture.run(`closeDialog('compose')`);
        await sigFixture.run(`openCompose(composeSeed({ id: 'src-1', accountId: 'a1', threadId: 't-1', from: 'Sender <sender@example.test>', subject: 'Plan', textBody: 'Original question.' }, 'reply', 'ada@example.test'))`);
        assert.equal(sigSelect.value, 'sig-a');
        const replyRich = doc.createElement('p');
        replyRich.innerHTML = '<strong>Rich reply</strong> with <a href="https://docs.example.test/reply">reply link</a>';
        editor.insertBefore(replyRich, editor.firstChild);
        const quote = editor.querySelector('[data-compose-reply-quote]');
        assert.ok(quote);
        quote.innerHTML = '<b>Edited quote</b>';
        editor.dispatchEvent(new win.Event('input', { bubbles: true }));

        pickSig('');
        assert.equal(editor.querySelector('[data-compose-signature]'), null);
        assert.equal(quote.innerHTML, '<b>Edited quote</b>');
        pickSig('sig-b');
        const replySig = editor.querySelector('[data-compose-signature]');
        assert.ok(replySig);
        assert.ok(editor.querySelector('strong') && editor.querySelector('a[href="https://docs.example.test/reply"]'));
        assert.equal(quote.innerHTML, '<b>Edited quote</b>');
        assert.ok(replySig.compareDocumentPosition(quote) & win.Node.DOCUMENT_POSITION_FOLLOWING, 'signature stays above reply quote');
      } finally {
        sigFixture.dom.window.close();
      }
    }
  }
}
module.exports={run};
if(require.main===module)run().catch(error=>{console.error(error);process.exitCode=1;});
