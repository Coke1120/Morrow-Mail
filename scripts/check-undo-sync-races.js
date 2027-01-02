// Production renderer regressions, synthetic DOM/IPC/timers only.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { test } = require('node:test');
const source = fs.readFileSync(process.env.MORROW_RENDERER_SOURCE || path.join(__dirname, '../renderer/app.js'), 'utf8')
  .replace(/boot\(\)\.catch\([^\n]+\);\s*$/, '');

function fixture() {
  const timers = new Map(), nodes = new Map(); let timer = 0;
  const document = { activeElement: null, querySelector() { return null; }, getElementById: id => nodes.get(id) || null };
  for (const id of ['notice', 'status', 'status-chip', 'undo', 'undo-details', 'undo-details-popover', 'undo-schedule', 'scheduled-undo', 'scheduled-status']) {
    const classes = new Set();
    nodes.set(id, { id, hidden: id.startsWith('undo'), disabled: false, textContent: '', attrs: {},
      classList: { toggle(name, on) { on ? classes.add(name) : classes.delete(name); } },
      setAttribute(k, v) { this.attrs[k] = v; }, contains() { return false; },
      focus() { document.activeElement = this; } });
  }
  const context = vm.createContext({ document, window: { morrow: {} }, console, queueMicrotask,
    setTimeout(fn) { timers.set(++timer, fn); return timer; }, clearTimeout(id) { timers.delete(id); } });
  const run = code => vm.runInContext(code, context);
  vm.runInContext(source, context);
  run(`loadList = async () => {}; loadScheduled = async () => {}; renderList = () => {}; renderReader = () => {};
    globalThis.calls = []; call = async (channel, payload) => { calls.push({channel, payload}); return {outcomes:[]}; };
    globalThis.items = ['a','b','c'].map(id => ({opId:'op-'+id,messageId:id,subject:id,accountId:id}));
    startRemovalSession('Archive: 3 completed.', items.map(item=>item.opId), false, items);`);
  return { run, nodes, timers, json: code => JSON.parse(run(`JSON.stringify(${code})`)) };
}

function detailsFixture(context) {
  const { JSDOM } = require('jsdom');
  const rendererRoot = path.join(__dirname, '../renderer');
  const html = fs.readFileSync(path.join(rendererRoot, 'index.html'), 'utf8');
  const dom = new JSDOM(html, { runScripts: 'outside-only', pretendToBeVisual: true });
  context.after(() => dom.window.close());
  let timer = 0;
  dom.window.morrow = { on() {}, invoke: async () => ({ success: true, data: null }) };
  dom.window.setTimeout = () => ++timer;
  dom.window.clearTimeout = () => {};
  const run = code => vm.runInContext(code, dom.getInternalVMContext());
  const { readScriptManifest, scriptsForRole } = require('../renderer/window-scripts');
  for (const file of scriptsForRole('main', readScriptManifest(dom.window.document))) {
    if (file === './app.js' || file === './motion.bundle.js') continue;
    run(fs.readFileSync(path.resolve(rendererRoot, file), 'utf8'));
  }
  run(source);
  run(`wire(); loadList = async () => {}; loadScheduled = async () => {}; renderList = () => {}; renderReader = () => {};
    state.accounts = [{id:'alpha',label:'Work',email:'work@example.test'}, {id:'beta',label:'Personal',email:'home@example.test'}];
    globalThis.items = ['a','b','c'].map((id,index) => ({opId:'op-'+id,messageId:id,accountId:index < 2 ? 'alpha' : 'beta',
      subject:'Report',from:'Ada <ada@example.test>',action:'archive',destinationLabel:'Archive'}));`);
  return { run, document: dom.window.document, settle: batch => run('applyActionSettlement(' + JSON.stringify(batch) + ')'),
    json: code => JSON.parse(run(`JSON.stringify(${code})`)) };
}

function expireScheduleOffer(ui) {
  const timer = ui.run('scheduleUndoTimer');
  const expire = ui.timers.get(timer);
  assert.equal(typeof expire, 'function');
  ui.timers.delete(timer);
  expire();
}

function outboxTodoFixture(agentTodo) {
  const ui = fixture();
  ui.run(`clearUndo();
    state.outbox = true;
    state.outboxRows = [{id:'queued-reply',accountId:'a',status:'pending',outbox:true}];
    state.emails = outboxEmails(state.outboxRows);
    globalThis.recoveredTodo = ${JSON.stringify(agentTodo)};
    globalThis.opened = null;
    globalThis.failSend = false;
    call = async (channel, payload) => {
      calls.push({channel, payload});
      if (channel === 'mail:cancelScheduled') return {emailId:'recovered-reply',accountId:'a',agentTodo:recoveredTodo};
      if (channel === 'mail:openEmail') return {email:{id:'recovered-reply',accountId:'a',isDraft:true,
        fromAddress:'a@example.test',bodyComplete:true,textBody:'Reply',inReplyTo:'<source@example.test>'}};
      if (channel === 'mail:send' && failSend) throw new Error('Synthetic send failure');
      return {};
    };
    presentCompose = async seed => {
      opened = seed;
      state.composeSession += 1;
      state.agentReplyTodo = explicitAgentTodo(seed.agentTodo);
    };
    syncCompose = () => {}; setComposeStatus = () => {}; composeSnapshot = () => '';
    closeDialog = async () => {}; openDialog = () => {}; scheduleComposeLayout = () => {};`);
  return ui;
}

test('Outbox Undo forwards the validated original Agent todo through draft resume and confirmed resend', async () => {
  const ui = outboxTodoFixture({messageId:' original-todo ',accountId:' a ',status:'done'});
  await ui.run('undoOutboxItem(state.emails[0])');
  assert.deepEqual(ui.json('opened').agentTodo, {messageId:'original-todo',accountId:'a'});
  assert.equal(ui.run('opened.draftId'), 'recovered-reply');
  assert.equal(ui.run('opened.inReplyTo'), '<source@example.test>');
  assert.match(ui.run('opened.status'), /nothing sends automatically/);
  assert.deepEqual(ui.json('calls.map(item => item.channel)'), ['mail:cancelScheduled','mail:openEmail']);
  assert.deepEqual(ui.json('calls[0].payload'), {id:'queued-reply',recoverDraft:true});
  assert.deepEqual(ui.json('state.outboxRows'), []);
  await ui.run("deliverMail(withAgentReplyTodo({accountId:'a',to:'recipient@example.test',body:'Reply'}))");
  const sent = ui.json("calls.find(item => item.channel === 'mail:send')");
  assert.deepEqual(sent.payload.agentTodo, {messageId:'original-todo',accountId:'a'});
  const completed = ui.json("calls.filter(item => item.channel === 'nativeAgent:home:todoUpdate')");
  assert.deepEqual(completed, [{channel:'nativeAgent:home:todoUpdate',payload:{messageId:'original-todo',accountId:'a',status:'done'}}]);
  assert.equal(ui.run('state.agentReplyTodo'), null);
});

test('Outbox Undo omits missing or malformed Agent todo metadata', async () => {
  for (const agentTodo of [undefined, null, [], 'original-todo', {}, {accountId:'a'}, {messageId:'  ',accountId:'a'}]) {
    const ui = outboxTodoFixture(agentTodo);
    await ui.run('undoOutboxItem(state.emails[0])');
    assert.equal(ui.run("Object.hasOwn(opened, 'agentTodo')"), false);
    assert.equal(ui.run('state.agentReplyTodo'), null);
    assert.deepEqual(ui.json('calls.map(item => item.channel)'), ['mail:cancelScheduled','mail:openEmail']);
  }
});

test('Outbox Undo keeps the original Agent todo open after a failed resend', async () => {
  const ui = outboxTodoFixture({messageId:'original-todo',accountId:'a'});
  await ui.run('undoOutboxItem(state.emails[0])');
  ui.run('failSend = true');
  await ui.run("deliverMail(withAgentReplyTodo({accountId:'a',to:'recipient@example.test',body:'Reply'}))");
  assert.deepEqual(ui.json('state.agentReplyTodo'), {messageId:'original-todo',accountId:'a'});
  assert.equal(ui.run("calls.some(item => item.channel === 'nativeAgent:home:todoUpdate')"), false);
});

test('failed-first settlement retains unreported rows and their pending ownership', async () => {
  const f = fixture();
  await f.run('undoRemoval()');
  f.run(`applyActionSettlement({outcomes:[{id:'a',kind:'undo',status:'failed',retryOpId:'op-a'}],opIds:['op-a']})`);
  assert.deepEqual(f.json('undoOpIds'), ['op-a','op-b','op-c']);
  assert.deepEqual(f.json('[...undoPending]'), ['op-b','op-c']);
  f.run(`applyActionSettlement({outcomes:[{id:'b',kind:'undo',status:'completed'}],opIds:[]})`);
  assert.deepEqual(f.json('undoOpIds'), ['op-a','op-c']);
  f.run(`applyActionSettlement({outcomes:[{id:'c',kind:'undo',status:'completed'}],opIds:[]})`);
  assert.deepEqual(f.json('undoOpIds'), ['op-a']);
  assert.equal(f.nodes.get('undo').disabled, false);
});

test('separate Archive, Trash and Move batches accumulate without replacing earlier Undo', () => {
  const ui = fixture();
  const epoch = ui.run('undoEpoch');
  ui.run(`beginRemovalRequest([{id:'d',accountId:'alpha',subject:'Fourth'}], 'trash', 'Trash');
    rememberRemovalReceipt({pending:[{id:'d',actionId:'action-d',generation:1,kind:'remove'}]}, undoEpoch);
    applyActionSettlement({outcomes:[{id:'d',actionId:'action-d',generation:1,kind:'remove',status:'completed',opId:'op-d'}],opIds:['op-d']});
    beginRemovalRequest([{id:'e',accountId:'beta',subject:'Fifth'}], 'move', 'Projects');
    rememberRemovalReceipt({pending:[{id:'e',actionId:'action-e',generation:1,kind:'remove'}]}, undoEpoch);
    applyActionSettlement({outcomes:[{id:'e',actionId:'action-e',generation:1,kind:'remove',status:'completed',opId:'op-e'}],opIds:['op-e']});`);
  assert.equal(ui.run('undoEpoch'), epoch);
  assert.deepEqual(ui.json('undoOpIds'), ['op-a','op-b','op-c','op-d','op-e']);
  assert.deepEqual(ui.json('undoItems.slice(3).map(item => [item.subject,item.action,item.destinationLabel])'), [['Fourth','trash','Trash'],['Fifth','move','Projects']]);
  ui.run(`showReadUndo('Read.', [{emailId:'read'}])`);
  assert.equal(ui.run('undoKind'), 'removal');
  assert.equal(ui.run('undoOpIds.length'), 5);
});

test('restoring the completed checklist does not retire another pending batch', async () => {
  const ui = fixture();
  ui.run(`beginRemovalRequest([{id:'d',accountId:'alpha'}], 'trash');
    rememberRemovalReceipt({pending:[{id:'d',actionId:'action-d',kind:'remove',generation:1}]}, undoEpoch);
    call = async () => ({outcomes:items.map(item=>({id:item.messageId,kind:'undo',status:'completed'}))});`);
  const epoch = ui.run('undoEpoch');
  await ui.run('undoRemoval()');
  assert.equal(ui.run('undoEpoch'), epoch);
  assert.equal(ui.run('undoKind'), 'removal');
  assert.deepEqual(ui.json('undoOpIds'), []);
  ui.run(`showReadUndo('Read.', [{emailId:'read'}]);
    applyActionSettlement({outcomes:[{id:'d',actionId:'action-d',kind:'remove',generation:1,status:'completed',opId:'op-d'}],opIds:['op-d']});`);
  assert.deepEqual(ui.json('undoOpIds'), ['op-d']);
});

test('new batch settlements wait for an in-flight restore and preserve both results', async () => {
  const ui = fixture();
  ui.run(`call = () => new Promise(resolve => { globalThis.finishRestore = resolve; });`);
  const restore = ui.run(`undoRemoval(['op-a'])`);
  ui.run(`beginRemovalRequest([{id:'d',accountId:'alpha'}], 'archive');
    rememberRemovalReceipt({pending:[{id:'d',actionId:'action-d',kind:'remove',generation:1}]}, undoEpoch);
    applyActionSettlement({outcomes:[{id:'d',actionId:'action-d',kind:'remove',generation:1,status:'completed',opId:'op-d'}],opIds:['op-d']});
    finishRestore({outcomes:[{id:'a',kind:'undo',status:'completed'}]});`);
  await restore;
  assert.deepEqual(ui.json('undoOpIds'), ['op-b','op-c','op-d']);
});

test('clearing a session rejects its late completion instead of reviving Undo', () => {
  const ui = fixture();
  ui.run(`beginRemovalRequest([{id:'d',accountId:'alpha'}], 'archive');
    rememberRemovalReceipt({pending:[{id:'d',actionId:'action-d',kind:'remove',generation:1}]}, undoEpoch);
    clearUndo();
    applyActionSettlement({outcomes:[{id:'d',actionId:'action-d',kind:'remove',generation:1,status:'completed',opId:'op-d'}],opIds:['op-d']});`);
  assert.equal(ui.run('undoKind'), '');
  assert.equal(ui.run('undoOpIds'), null);
});

for (const response of ['accepted', 'completed']) {
  for (const restore of ['all', 'subset', 'replacement', 'none']) {
    test('delayed bulk ' + response + ' keeps reader ownership after ' + restore + ' Undo', {timeout:5000}, async () => {
      const ui = fixture();
      ui.run(`clearUndo(); state.view = 'mail';
        globalThis.messages = Array.from({length:101}, (_unused,index) => ({id:'m'+index,accountId:'alpha',subject:'Mail '+index}));
        state.emails = messages.slice(); state.email = messages[0]; state.thread = [messages[0]];
        state.selectedIds = messages.map(row => row.id);
        globalThis.settlements = messages.map(row => ({id:row.id,kind:'remove',actionId:'action-'+row.id,generation:1,status:'completed',opId:'op-'+row.id}));
        globalThis.lastBatchStarted = new Promise(resolve => { globalThis.notifyLastBatch = resolve; });
        globalThis.bulkFinished = new Promise((resolve,reject) => {
          const finish = finishBulkRemoval;
          finishBulkRemoval = (...args) => finish(...args).then(resolve,reject);
        });
        afterPaint = work => work();
        call = async (channel,payload) => {
          calls.push({channel,payload});
          if (channel === 'mail:archiveBatch') {
            const outcomes = settlements.filter(row => payload.items.some(item => item.emailId === row.id));
            if (payload.items.some(item => item.emailId === 'm100')) {
              notifyLastBatch();
              await new Promise(resolve => { globalThis.releaseBulk = resolve; });
            }
            return ${JSON.stringify(response)} === 'accepted' ? {pending:outcomes,outcomes:[]} : {outcomes};
          }
          return {outcomes:payload.opIds.map(opId => ({id:opId.slice(3),kind:'undo',generation:2,status:'completed'}))};
        };
        queueBulkRemoval('Archive', [{channel:'mail:archiveBatch',params:{items:messages.map(row => ({emailId:row.id}))}}], messages, 'archive');`);
      await ui.run('lastBatchStarted');
      assert.deepEqual(ui.json("calls.filter(row => row.channel === 'mail:archiveBatch').map(row => row.payload.items.length)"), [100,1]);
      const epoch = ui.run('undoEpoch');
      ui.run('applyActionSettlement({outcomes:settlements,opIds:settlements.map(row => row.opId)})');
      assert.equal(ui.run('undoOpIds.length'), 101);
      if (restore !== 'none') await ui.run(restore === 'subset' ? "undoRemoval(['op-m0'])" : 'undoRemoval()');
      if (restore === 'all' || restore === 'replacement') {
        assert.notEqual(ui.run('undoEpoch'), epoch);
        assert.equal(ui.run('restoredUndoOpIds.size'), 0, 'full Undo retires its per-operation tracking');
      } else assert.equal(ui.run('undoEpoch'), epoch);
      if (restore === 'replacement') ui.run(`beginRemovalRequest([{id:'new',accountId:'beta',subject:'New removal'}], 'trash');
        applyActionSettlement({outcomes:[{id:'new',kind:'remove',actionId:'action-new',generation:1,status:'completed',opId:'op-new'}],opIds:['op-new']});`);
      ui.run(`state.email = messages[0]; state.thread = [messages[0]];
        state.selectedIds = ['m0','m1'];
        globalThis.refreshes = 0; loadList = async () => { refreshes += 1; };
        globalThis.receipt = $('status').textContent;
        releaseBulk();`);
      await ui.run('bulkFinished');
      assert.equal(ui.run('state.email && state.email.id'), restore === 'none' ? null : 'm0');
      assert.deepEqual(ui.json('state.thread.map(row => row.id)'), restore === 'none' ? [] : ['m0']);
      assert.deepEqual(ui.json('state.selectedIds'), restore === 'none' ? [] : restore === 'subset' ? ['m0'] : ['m0','m1']);
      assert.equal(ui.run("state.emails.some(row => row.id === 'm0')"), true);
      if (restore === 'all' || restore === 'replacement') {
        assert.equal(ui.run("$('status').textContent"), ui.run('receipt'));
      }
      assert.equal(ui.run('refreshes'), 1, 'completed changes still reconcile the current list');
      assert.equal(ui.run('undoOpIds && undoOpIds.length'), restore === 'none' ? 101 : restore === 'subset' ? 100 : restore === 'replacement' ? 1 : null);
      if (restore === 'replacement') assert.deepEqual(ui.json('undoOpIds'), ['op-new']);
      assert.equal(ui.run('optimisticRemovals.size'), 0);
    });
  }
}

test('a replayed removal receipt cannot resurrect a restored item in the accumulated session', async () => {
  const ui = fixture();
  ui.run(`call = async () => ({outcomes:[{id:'a',kind:'undo',status:'completed'}]});`);
  await ui.run(`undoRemoval(['op-a'])`);
  ui.run(`applyActionSettlement({outcomes:[{id:'a',kind:'remove',status:'completed',opId:'op-a'}],opIds:['op-a']});`);
  assert.deepEqual(ui.json('undoOpIds'), ['op-b','op-c']);
});

test('pending restore settlements drain queued later batches without losing their Undo', async () => {
  const ui = fixture();
  await ui.run('undoRemoval()');
  ui.run(`beginRemovalRequest([{id:'d',accountId:'alpha'}], 'trash');
    rememberRemovalReceipt({pending:[{id:'d',actionId:'action-d',kind:'remove',generation:1}]}, undoEpoch);
    applyActionSettlement({outcomes:[{id:'d',actionId:'action-d',kind:'remove',generation:1,status:'completed',opId:'op-d'}],opIds:['op-d']});`);
  assert.equal(ui.run('undoSettleQueue.length'), 1);
  ui.run(`applyActionSettlement({outcomes:items.map(item=>({id:item.messageId,kind:'undo',status:'completed'})),opIds:[]});`);
  assert.equal(ui.run('undoSettleQueue.length'), 0);
  assert.deepEqual(ui.json('undoOpIds'), ['op-d']);
});

test('conflicting changes to one message remain distinct and cannot restore together', async () => {
  const ui = fixture();
  ui.run(`startRemovalSession('Two changes.', ['old','latest'], false, [
    {opId:'old',messageId:'a',action:'archive'}, {opId:'latest',messageId:'a',action:'trash'}]);`);
  await ui.run('undoRemoval()');
  assert.equal(ui.run('calls.length'), 0);
  assert.deepEqual(ui.json('undoOpIds'), ['old','latest']);
  assert.match(ui.nodes.get('status').textContent, /one change per message.*latest change first/);
  await ui.run(`undoRemoval(['latest'])`);
  assert.deepEqual(ui.json('calls[0].payload.opIds'), ['latest']);
});

test('later batches preserve an open Details selection until Undo selected', async context => {
  const ui = detailsFixture(context);
  ui.run(`startRemovalSession('First batch.', ['op-a'], false, [items[0]]); openUndoDetails(); setUndoDetailChecks(true);
    beginRemovalRequest([{id:'b',accountId:'alpha',subject:'Second batch'}], 'trash', 'Trash');
    rememberRemovalReceipt({pending:[{id:'b',actionId:'action-b',kind:'remove',generation:1}]}, undoEpoch);
    applyActionSettlement({outcomes:[{id:'b',actionId:'action-b',kind:'remove',generation:1,status:'completed',opId:'op-b'}],opIds:['op-b']});`);
  assert.equal(ui.run('undoPopoverOpen()'), true);
  assert.deepEqual(ui.json('selectedUndoOpIds()'), ['op-a']);
  assert.deepEqual(ui.json('undoOpIds'), ['op-a','op-b']);
  ui.run(`call = async (channel,payload) => ({outcomes:payload.opIds.map(opId=>({id:opId.slice(3),kind:'undo',status:'completed'}))});`);
  await ui.run('undoSelected()');
  assert.deepEqual(ui.json('undoOpIds'), ['op-b']);
});

test('a second subset cannot overwrite a pending Undo tracker', async () => {
  const f = fixture();
  await f.run(`undoRemoval(['op-a'])`);
  await f.run(`undoRemoval(['op-b'])`);
  assert.equal(f.run('calls.length'), 1);
  assert.equal(f.nodes.get('undo-details').disabled, true);
  f.run(`applyActionSettlement({outcomes:[{id:'a',kind:'undo',status:'completed'}],opIds:[]})`);
  assert.deepEqual(f.json('undoOpIds'), ['op-b','op-c']);
  assert.deepEqual(f.json('[...undoPending]'), []);
  await f.run(`undoRemoval(['op-b'])`);
  assert.equal(f.run('calls.length'), 2);
});

test('a repeated completion cannot resolve the last outstanding row', async () => {
  const f = fixture();
  await f.run(`undoRemoval(['op-a','op-b'])`);
  const settled = `applyActionSettlement({outcomes:[{id:'a',kind:'undo',status:'completed'}],opIds:[]})`;
  f.run(settled); f.run(settled);
  assert.deepEqual(f.json('undoOpIds'), ['op-b','op-c']);
  assert.deepEqual(f.json('[...undoPending]'), ['op-b']);
});

test('an old settlement of the same message cannot claim a replacement Undo', async () => {
  const f = fixture();
  await f.run(`undoRemoval(['op-a'])`);
  f.run(`actionGeneration.set('a',3); startRemovalSession('Replacement.', ['new'], false, [{opId:'new',messageId:'a'}]);`);
  await f.run('undoRemoval()');
  f.run(`applyActionSettlement({outcomes:[{id:'a',generation:2,kind:'undo',status:'failed',retryOpId:'op-a'}],opIds:['op-a']});`);
  assert.deepEqual(f.json('[...undoPending]'), ['new']);
  f.run(`applyActionSettlement({outcomes:[{id:'a',generation:2,kind:'undo',status:'completed'}],opIds:[]});`);
  assert.deepEqual(f.json('undoOpIds'), ['new']);
  assert.deepEqual(f.json('[...undoPending]'), ['new']);
  // A later read changes the projection generation but must not hide this restore's receipt.
  f.run(`actionGeneration.set('a',5); applyActionSettlement({outcomes:[{id:'a',generation:4,kind:'undo',status:'completed'}],opIds:[]});`);
  assert.equal(f.run('undoKind'), '');
});

test('settlement before a rejected invoke never resurrects completed Undo rows', async () => {
  const f = fixture();
  f.run(`call = () => new Promise((resolve,reject) => { globalThis.rejectUndo = reject; })`);
  const pending = f.run('undoRemoval()');
  f.run(`applyActionSettlement({outcomes:items.map(item=>({id:item.messageId,kind:'undo',status:'completed'})),opIds:[]}); rejectUndo(new Error('late IPC failure'));`);
  await pending;
  assert.equal(f.run('undoKind'), '');
  assert.equal(f.nodes.get('undo').hidden, true);
  assert.doesNotMatch(f.nodes.get('status').textContent, /outcome is unknown|late IPC/);
});

test('an old rejected Undo cannot overwrite the replacement session receipt', async () => {
  const f = fixture();
  f.run(`call = () => new Promise((resolve,reject) => { globalThis.rejectUndo = reject; })`);
  const pending = f.run('undoRemoval()');
  f.run(`startRemovalSession('New removal.', ['new'], false, [{opId:'new',messageId:'new'}]); rejectUndo(new Error('old failure'));`);
  await pending;
  assert.deepEqual(f.json('undoOpIds'), ['new']);
  assert.equal(f.nodes.get('status').textContent, 'New removal.');
  assert.equal(f.nodes.get('undo').disabled, false);
});

test('a list reload failure does not report a completed restore as unknown', async () => {
  const f = fixture();
  f.run(`call = async () => ({outcomes:items.map(item=>({id:item.messageId,status:'completed'}))}); loadList = async () => { throw Error('list offline'); };`);
  await f.run('undoRemoval()');
  assert.equal(f.run('undoKind'), '');
  assert.match(f.nodes.get('status').textContent, /list could not refresh/);
  assert.doesNotMatch(f.nodes.get('status').textContent, /outcome is unknown/);
});

test('an older scheduled restore leaves the replacement Undo and receipt intact', async () => {
  const f = fixture();
  f.run(`clearUndo(); armScheduleUndo({id:'old'}); call = () => new Promise(resolve => { globalThis.resolveRestore = resolve; });`);
  const pending = f.run('undoCancelScheduled()');
  assert.equal(f.nodes.get('undo-schedule').disabled, true);
  f.run(`armScheduleUndo({id:'new'}); showStatus('New scheduled cancellation.'); resolveRestore({});`);
  await pending;
  assert.equal(f.run('scheduleUndo.id'), 'new');
  assert.equal(f.nodes.get('undo-schedule').hidden, false);
  assert.equal(f.nodes.get('undo-schedule').disabled, false);
  assert.equal(f.nodes.get('status').textContent, 'New scheduled cancellation.');
});

test('Details cancels the notice dwell timer until dismissed', () => {
  const f = fixture();
  f.run('openUndoDetails(); scheduleStatusCollapse()');
  assert.equal(f.run('statusCollapseTimer'), 0);
  f.run('closeUndoDetails(false)');
  assert.notEqual(f.run('statusCollapseTimer'), 0);
});

test('late same-session account completions preserve Details, checks, scroll and checkbox focus', async context => {
  const ui = detailsFixture(context);
  ui.run(`beginRemovalRequest(items.map(item => ({...item,id:item.messageId})), 'archive', 'Archive');
    rememberRemovalReceipt({pending:items.map(item => ({id:item.messageId,actionId:'action-'+item.messageId,kind:'remove'}))}, undoEpoch);`);
  ui.settle({ outcomes: ['a','b'].map(id => ({ id, actionId: 'action-' + id, kind: 'remove', status: 'completed', opId: 'op-' + id })), opIds: ['op-a','op-b'] });
  const epoch = ui.run('undoEpoch');
  ui.document.getElementById('undo-details').click();
  ui.run('setUndoDetailChecks(true)');
  const list = ui.document.getElementById('undo-details-list');
  list.querySelectorAll('input')[1].focus();
  list.scrollTop = 84;
  ui.settle({ outcomes: [{ id: 'c', actionId: 'action-c', kind: 'remove', status: 'completed', opId: 'op-c' }], opIds: ['op-c'] });
  await Promise.resolve();
  assert.equal(ui.run('undoEpoch'), epoch);
  assert.equal(ui.run('undoPopoverOpen()'), true);
  assert.deepEqual(ui.json('selectedUndoOpIds()'), ['op-a','op-b']);
  assert.deepEqual([...list.querySelectorAll('input')].map(box => box.checked), [true,true,false]);
  assert.equal(list.scrollTop, 84);
  assert.equal(ui.document.activeElement.value, 'op-b');
  assert.equal(ui.document.getElementById('undo-details').getAttribute('aria-expanded'), 'true');
  assert.equal(ui.document.getElementById('undo-details-selected').textContent, 'Undo selected (2)');
  assert.equal(ui.run('statusCollapseTimer'), 0);
  assert.match(list.children[0].textContent, /Work.*work@example\.test/);
  assert.match(list.children[2].textContent, /Personal.*home@example\.test/);

  ui.run(`showUndo('Updated rows.', ['op-c','op-b'], false, [items[2],items[1]])`);
  await Promise.resolve();
  assert.equal(ui.run('undoPopoverOpen()'), true);
  assert.deepEqual(ui.json('selectedUndoOpIds()'), ['op-b']);
  assert.equal(ui.document.activeElement.value, 'op-b');
  assert.equal(list.scrollTop, 84);

  ui.run(`startRemovalSession('New removal.', ['op-c','op-b'], false, [items[2],items[1]])`);
  assert.notEqual(ui.run('undoEpoch'), epoch);
  assert.equal(ui.run('undoPopoverOpen()'), false);
  assert.deepEqual(ui.json('selectedUndoOpIds()'), []);
  assert.equal(ui.document.activeElement.id, 'undo-details');
  ui.document.getElementById('undo-details').click();
  assert.deepEqual([...list.querySelectorAll('input')].map(box => box.checked), [false,false]);
});

test('closed Details retain surviving checks when the current session grows', context => {
  const ui = detailsFixture(context);
  ui.run(`startRemovalSession('First completion.', ['op-a'], false, [items[0]]); openUndoDetails();
    setUndoDetailChecks(true); closeUndoDetails(true);
    showUndo('More completions.', ['op-a','op-c'], false, [items[0],items[2]]);`);
  assert.equal(ui.run('undoPopoverOpen()'), false);
  ui.document.getElementById('undo-details').click();
  assert.deepEqual(ui.json('selectedUndoOpIds()'), ['op-a']);
  assert.deepEqual([...ui.document.getElementById('undo-details-list').querySelectorAll('input')].map(box => box.checked), [true,false]);
});

test('duplicate and absent subjects describe sender, action, destination and owning mailbox', context => {
  const ui = detailsFixture(context);
  ui.run(`items = [
    {...items[0]}, {...items[0],opId:'op-b',messageId:'b',accountId:'beta'},
    {...items[0],opId:'op-c',messageId:'c',subject:'',from:'Ben <ben@example.test>',action:'trash',destinationLabel:'Trash'},
    {...items[0],opId:'op-d',messageId:'d',subject:'',from:'Dee <dee@example.test>',action:'move',destinationLabel:'Projects',accountId:'beta'}
  ]; startRemovalSession('Completed.', items.map(item => item.opId), false, items); openUndoDetails();`);
  const rows = [...ui.document.getElementById('undo-details-list').children];
  const descriptions = rows.map((row, index) => {
    const box = row.querySelector('input');
    const item = ui.json('items[' + index + ']');
    assert.equal(box.getAttribute('aria-label'), item.subject || '(No subject)');
    const descriptionId = box.getAttribute('aria-describedby');
    assert.ok(descriptionId);
    const description = ui.document.getElementById(descriptionId);
    assert.equal(description, row.querySelector('.undo-details-meta'));
    assert.equal(description.hidden, false);
    const mailbox = item.accountId === 'alpha' ? 'Work · work@example.test' : 'Personal · home@example.test';
    assert.equal(description.textContent, [mailbox, item.from, item.action + ' → ' + item.destinationLabel].join(' · '));
    box.focus();
    assert.equal(ui.document.activeElement, box);
    box.click();
    return description;
  });
  assert.equal(new Set(descriptions.map(description => description.id)).size, 4);
  assert.equal(new Set(descriptions.map(description => description.textContent)).size, 4);
  assert.equal(ui.document.getElementById('undo-details-selected').textContent, 'Undo selected (4)');
});

test('single-mailbox Details stay compact and unavailable mailboxes never expose opaque account IDs', context => {
  const ui = detailsFixture(context);
  ui.run(`startRemovalSession('One mailbox.', ['op-a','op-b'], false, items.slice(0,2)); openUndoDetails()`);
  const list = ui.document.getElementById('undo-details-list');
  assert.equal(list.querySelector('.undo-details-meta').textContent, 'Ada <ada@example.test> · archive → Archive');
  ui.run(`state.accounts = [{id:'alpha',email:'work@example.test'}, {id:'beta'}];
    showUndo('Multiple mailboxes.', items.map(item => item.opId), false, items)`);
  const meta = list.children[2].querySelector('.undo-details-meta');
  assert.match(meta.textContent, /Unavailable mailbox/);
  assert.doesNotMatch(meta.textContent, /beta/);
  assert.equal(ui.document.getElementById(list.children[2].querySelector('input').getAttribute('aria-describedby')), meta);
});

test('rendered Features describe preserved late Details updates and accepted scheduled restores', context => {
  const ui = detailsFixture(context);
  ui.run(`paintFeatureCatalog(); showFeaturesTab('catalog')`);
  const cards = [...ui.document.querySelectorAll('#features-catalog .feature-card')];
  const undo = cards.find(card => card.querySelector('h4').textContent === 'Undo removal details');
  const scheduled = cards.find(card => card.querySelector('h4').textContent === 'Send later');
  const bodies = cards.find(card => card.querySelector('h4').textContent === 'Full message bodies');
  assert.equal(ui.document.getElementById('features-pane-catalog').hidden, false);
  assert.match(undo.textContent, /mailbox.*multiple accounts/);
  assert.match(undo.textContent, /checkbox.*description.*sender.*action.*destination.*mailbox/i);
  assert.match(undo.textContent, /late completions.*selection.*scroll.*focus/i);
  assert.match(undo.textContent, /reopened message or selection, even after all changes have been restored/);
  assert.match(bodies.textContent, /While the app is awake and open, background fill continuously downloads missing bodies in micro-batches of up to 8 messages/);
  assert.match(bodies.textContent, /scans up to two 200-row pages for eligible candidates.*sleeps quietly once caught up until list sync or sync settings change/);
  assert.match(scheduled.textContent, /eight seconds/);
  assert.match(scheduled.textContent, /started.*feedback.*expires/);
  assert.match(scheduled.textContent, /older restore cannot consume it/);
});

for (const result of ['success','failure']) {
  test('an accepted scheduled restore reports ' + result + ' after its offer expires', async () => {
    const ui = fixture();
    ui.run(`clearUndo(); armScheduleUndo({id:'old'}); showStatus('Scheduled delivery canceled.');
      call = () => new Promise((resolve,reject) => { globalThis.resolveRestore = resolve; globalThis.rejectRestore = reject; });`);
    const pending = ui.run('undoCancelScheduled()');
    assert.equal(ui.run('scheduleUndoBusy'), true);
    expireScheduleOffer(ui);
    assert.equal(ui.run('scheduleUndo'), null);
    assert.equal(ui.nodes.get('undo-schedule').hidden, true);
    ui.run(result === 'success' ? 'resolveRestore({})' : `rejectRestore(new Error('Restore rejected.'))`);
    await pending;
    const expected = result === 'success' ? 'Scheduled send restored.' : 'Restore rejected.';
    assert.equal(ui.nodes.get('scheduled-status').textContent, expected);
    assert.equal(ui.nodes.get('status').textContent, expected);
    assert.equal(ui.run('statusIsError'), result === 'failure');
    assert.equal(ui.run('scheduleUndoBusy'), false);
    assert.equal(ui.nodes.get('scheduled-undo').hidden, true);
  });

  for (const expired of [false,true]) {
    test('an old scheduled restore ' + result + ' cannot overwrite a newer ' + (expired ? 'expired' : 'active') + ' cancellation offer', async () => {
      const ui = fixture();
      ui.run(`clearUndo(); armScheduleUndo({id:'old'});
        call = () => new Promise((resolve,reject) => { globalThis.resolveRestore = resolve; globalThis.rejectRestore = reject; });`);
      const pending = ui.run('undoCancelScheduled()');
      expireScheduleOffer(ui);
      ui.run(`armScheduleUndo({id:'new'}); $('scheduled-status').textContent = 'New cancellation.'; showStatus('New cancellation.');`);
      if (expired) expireScheduleOffer(ui);
      ui.run(result === 'success' ? 'resolveRestore({})' : `rejectRestore(new Error('Old restore failed.'))`);
      await pending;
      assert.equal(ui.run('scheduleUndo && scheduleUndo.id'), expired ? null : 'new');
      assert.equal(ui.nodes.get('undo-schedule').hidden, expired);
      assert.equal(ui.nodes.get('undo-schedule').disabled, false);
      assert.equal(ui.nodes.get('scheduled-status').textContent, 'New cancellation.');
      assert.equal(ui.nodes.get('status').textContent, 'New cancellation.');
    });
  }
}

test('unclaimed scheduled offers still expire and restore failures can retry only before expiry', async () => {
  const ui = fixture();
  ui.run(`clearUndo(); armScheduleUndo({id:'old'}); call = async () => { throw new Error('Try again.'); }`);
  await ui.run('undoCancelScheduled()');
  assert.equal(ui.run('scheduleUndo.id'), 'old');
  assert.equal(ui.nodes.get('undo-schedule').disabled, false);
  expireScheduleOffer(ui);
  ui.run('globalThis.restoreCalls = 0; call = async () => { restoreCalls += 1; }');
  await ui.run('undoCancelScheduled()');
  assert.equal(ui.run('restoreCalls'), 0);
  assert.equal(ui.run('SCHEDULE_UNDO_MS'), 8000);
});

test('rendered Undo buttons require review, cancel without writes and freeze the submitted subset', async context => {
  const ui = detailsFixture(context);
  ui.run(`for (const dialog of document.querySelectorAll('dialog')) {
    dialog.showModal = function () { this.open = true; };
    dialog.close = function () { this.open = false; this.dispatchEvent(new Event('close')); };
  }
  globalThis.reviewCalls = [];
  call = async (channel,payload) => { reviewCalls.push({channel,payload}); return {outcomes:[]}; };
  startRemovalSession('Completed.', items.map(item=>item.opId), false, items);`);
  const click = id => ui.document.getElementById(id).click();
  const settle = () => new Promise(resolve => setImmediate(resolve));
  click('undo-details'); click('undo-details-all'); click('undo-details-selected');
  assert.equal(ui.document.getElementById('confirm').open, true);
  assert.match(ui.document.getElementById('confirm-body').textContent, /3 completed changes/);
  assert.equal(ui.run('reviewCalls.length'), 0);
  click('confirm-cancel'); await settle();
  assert.equal(ui.run('reviewCalls.length'), 0);
  assert.equal(ui.run('undoPopoverOpen()'), true);
  click('undo-details-clear');
  ui.document.querySelector('#undo-details-list input').click();
  click('undo-details-selected');
  click('undo'); // Programmatic repeated activation must not replace the review.
  assert.equal(ui.document.getElementById('confirm-title').textContent, 'Undo 1 change?');
  click('confirm-ok'); click('confirm-ok'); await settle();
  assert.deepEqual(ui.json('reviewCalls'), [{channel:'mail:undoRemoval',payload:{opIds:['op-a'],kind:'move'}}]);
  assert.equal(ui.document.getElementById('undo').disabled, true);
});

test('rendered Undo review refuses a retired session', async context => {
  const ui = detailsFixture(context);
  ui.run(`for (const dialog of document.querySelectorAll('dialog')) {
    dialog.showModal = function () { this.open = true; };
    dialog.close = function () { this.open = false; this.dispatchEvent(new Event('close')); };
  }
  globalThis.reviewCalls = [];
  call = async (...args) => { reviewCalls.push(args); return {outcomes:[]}; };
  startRemovalSession('Completed.', items.map(item=>item.opId), false, items);`);
  ui.document.getElementById('undo').click();
  ui.run(`startRemovalSession('Replacement.', ['op-a'], false, [items[0]])`);
  ui.document.getElementById('confirm-ok').click();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(ui.run('reviewCalls.length'), 0);
  assert.deepEqual(ui.json('undoOpIds'), ['op-a']);
});

test('takeEmails only shields still-pending generations and unknown settlements apply projections', async () => {
  const f = fixture();
  f.run(`
    state.view = 'mail';
    state.accountId = 'acc1';
    state.folderId = 'INBOX';
    state.selectedIds = new Set();
    state.emails = [{ id: 'm1', accountId: 'acc1', folderId: 'INBOX', unread: true, isStarred: false, subject: 'Alpha' }];
    state.selectedId = 'm1';
    renderList = () => {};
    renderReader = () => {};
    refreshMeta = async () => {};
    loadList = async () => {};
    call = async (channel, payload) => {
      if (channel === 'mail:markRead') {
        return { pending: [{ id: payload.emailId, actionId: 'act-1', generation: 1, kind: 'read', phase: 'accepted' }], outcomes: [] };
      }
      return null;
    };
  `);

  await f.run(`setRead(state.emails[0], true)`);
  assert.equal(f.run('pendingActionGeneration.get("m1")'), 1);
  assert.equal(f.run('state.emails[0].unread'), false);

  // While action is still pending, an omit-generation or older-generation reload keeps optimistic state.
  f.run(`state.emails = takeEmails([{ id: 'm1', accountId: 'acc1', folderId: 'INBOX', unread: true, isStarred: false, subject: 'Alpha' }]);`);
  assert.equal(f.run('state.emails[0].unread'), false);
  assert.equal(f.run('state.emails[0].actionGeneration'), 1);
  f.run(`state.emails = takeEmails([{ id: 'm1', accountId: 'acc1', folderId: 'INBOX', unread: true, isStarred: false, subject: 'Alpha', actionGeneration: 0 }]);`);
  assert.equal(f.run('state.emails[0].unread'), false);

  // Stale unknown settlement from an older generation is ignored; current generation applies projection and clears pending.
  f.run(`
    actionGeneration.set('m1', 2);
    pendingActionGeneration.set('m1', 2);
  `);
  f.run(`applyActionSettlement({ outcomes: [{ id: 'm1', actionId: 'act-0', generation: 1, kind: 'read', status: 'unknown', projection: { unread: true, isStarred: true, folderId: 'INBOX' } }], opIds: [] })`);
  assert.equal(f.run('state.emails[0].unread'), false);
  assert.equal(f.run('state.emails[0].isStarred'), false);

  f.run(`applyActionSettlement({ outcomes: [{ id: 'm1', actionId: 'act-1', generation: 2, kind: 'read', status: 'unknown', projection: { unread: true, isStarred: true, folderId: 'INBOX' } }], opIds: [] })`);
  assert.equal(f.run('state.emails[0].unread'), true);
  assert.equal(f.run('state.emails[0].isStarred'), true);
  assert.equal(f.run('pendingActionGeneration.has("m1")'), false);

  // Once settled, incoming rows that omit actionGeneration (or carry generation 0) must accept SQLite's fresh values.
  f.run(`
    state.emails = takeEmails([{ id: 'm1', accountId: 'acc1', folderId: 'INBOX', unread: false, isStarred: false, subject: 'Alpha' }]);
  `);
  assert.equal(f.run('state.emails[0].unread'), false);
  assert.equal(f.run('state.emails[0].isStarred'), false);
  assert.equal(f.run('actionGeneration.get("m1")'), 2);

  // Early settlement before IPC invoke resolves must fence late pending registration.
  await f.run(`
    (async () => {
      call = async () => {
        applyActionSettlement({ outcomes: [{ id: 'm1', actionId: 'act-3', generation: 3, kind: 'read', status: 'completed', projection: { unread: true, isStarred: false, folderId: 'INBOX' } }], opIds: [] });
        return { pending: [{ id: 'm1', actionId: 'act-3', generation: 3, kind: 'read', phase: 'accepted' }], outcomes: [] };
      };
      await setRead(state.emails[0], false);
    })()
  `);
  assert.equal(f.run('pendingActionGeneration.has("m1")'), false);
  assert.equal(f.run('actionGeneration.get("m1")'), 3);
  f.run(`state.emails = takeEmails([{ id: 'm1', accountId: 'acc1', folderId: 'INBOX', unread: false, isStarred: false, subject: 'Alpha' }]);`);
  assert.equal(f.run('state.emails[0].unread'), false);
});

test('async markRead and toggleStar keep pending rows until settlement, clear bulk status, and reload on failed/unknown/not_attempted in Unread/Starred views', async () => {
  const f = fixture();
  f.run(`
    globalThis.loadCalls = [];
    state.view = 'mail';
    state.accountId = 'acc1';
    state.accounts = [{
      id: 'acc1',
      email: 'user@example.com',
      folders: {
        primary: [
          { id: 'INBOX', label: 'Inbox' },
          { id: 'view:unread', label: 'Unread', view: { unread: true } },
          { id: 'view:flagged', label: 'Starred', view: { flagged: true } },
        ],
        more: [],
      },
    }];
    state.folderId = 'view:unread';
    state.emails = [
      { id: 'm1', accountId: 'acc1', folderId: 'INBOX', unread: true, isStarred: false, subject: 'One' },
      { id: 'm2', accountId: 'acc1', folderId: 'INBOX', unread: true, isStarred: false, subject: 'Two' },
    ];
    state.selectedIds = new Set(['m1', 'm2']);
    renderList = () => {};
    renderReader = () => {};
    refreshMeta = async () => {};
    loadList = async (reset) => { globalThis.loadCalls.push([state.view, state.allInbox ? (state.allInboxUnreadOnly ? 'all:unread' : 'all:starred') : state.folderId, !!reset]); };
    let seq = 1;
    call = async (channel, payload) => {
      const gen = seq++;
      if (channel === 'mail:markRead') {
        return { pending: [{ id: payload.emailId, actionId: 'r-' + gen, generation: gen, kind: 'read', phase: 'accepted' }], outcomes: [] };
      }
      if (channel === 'mail:toggleStar') {
        return { pending: [{ id: payload.emailId, actionId: 's-' + gen, generation: gen, kind: 'star', phase: 'accepted' }], outcomes: [] };
      }
      if (channel === 'mail:markReadBatch' || channel === 'mail:toggleStarBatch') {
        return { pending: (payload.items || []).map(item => ({ id: item.emailId, actionId: 'b-' + gen + '-' + item.emailId, generation: gen, kind: channel.includes('Star') ? 'star' : 'read', phase: 'accepted' })), outcomes: [] };
      }
      return null;
    };
  `);

  // 1. Single setRead returning pending in Unread view must NOT immediately reload list.
  await f.run(`setRead(state.emails[0], true)`);
  assert.deepEqual(f.json('loadCalls'), []);
  // When remote settlement returns unknown while row is still in Unread view (or absent), Unread view must reload.
  f.run(`applyActionSettlement({ outcomes: [{ id: 'm1', actionId: 'r-1', generation: 1, kind: 'read', status: 'unknown', projection: { unread: true, isStarred: false, folderId: 'INBOX' } }], opIds: [] })`);
  assert.deepEqual(f.json('loadCalls'), [['mail', 'view:unread', false]]);
  assert.equal(f.run('state.emails[0].unread'), true);

  // 2. bulkSetRead records actionGeneration, defers reload while pending, updates awaiting status until whole batch completes.
  f.run(`
    loadCalls.length = 0;
    state.emails = [
      { id: 'm1', accountId: 'acc1', folderId: 'INBOX', unread: true, isStarred: false, subject: 'One' },
      { id: 'm2', accountId: 'acc1', folderId: 'INBOX', unread: true, isStarred: false, subject: 'Two' },
    ];
  `);
  await f.run(`bulkSetRead(true, state.emails)`);
  assert.equal(f.run('actionGeneration.get("m1")'), 2);
  assert.equal(f.run('actionGeneration.get("m2")'), 2);
  assert.deepEqual(f.json('loadCalls'), []);
  const pendingReadStatus = f.run("document.getElementById('status').textContent");
  assert.match(pendingReadStatus, /awaiting confirmation/);
  assert.match(pendingReadStatus, /2 awaiting confirmation/);

  f.run(`applyActionSettlement({ outcomes: [{ id: 'm1', actionId: 'b-2-m1', generation: 2, kind: 'read', status: 'completed', projection: { unread: false, isStarred: false, folderId: 'INBOX' } }], opIds: [] })`);
  assert.match(f.run("document.getElementById('status').textContent"), /1 completed/);
  assert.match(f.run("document.getElementById('status').textContent"), /1 awaiting confirmation/);
  assert.deepEqual(f.json('loadCalls'), []);

  f.run(`applyActionSettlement({ outcomes: [{ id: 'm2', actionId: 'b-2-m2', generation: 2, kind: 'read', status: 'completed', projection: { unread: false, isStarred: false, folderId: 'INBOX' } }], opIds: [] })`);
  assert.doesNotMatch(f.run("document.getElementById('status').textContent"), /awaiting confirmation/);
  assert.match(f.run("document.getElementById('status').textContent"), /2 completed/);
  assert.deepEqual(f.json('loadCalls'), [['mail', 'view:unread', false]]);

  // 3. Starred view: toggleStar pending keeps list; failed/not_attempted settlement reloads; bulkStar tracks generation and clears status.
  f.run(`
    loadCalls.length = 0;
    state.folderId = 'view:flagged';
    state.emails = [
      { id: 's1', accountId: 'acc1', folderId: 'INBOX', unread: false, isStarred: true, subject: 'Star 1' },
      { id: 's2', accountId: 'acc1', folderId: 'INBOX', unread: false, isStarred: true, subject: 'Star 2' },
    ];
  `);
  await f.run(`toggleStar(state.emails[0])`);
  assert.deepEqual(f.json('loadCalls'), []);
  f.run(`applyActionSettlement({ outcomes: [{ id: 's1', actionId: 's-3', generation: 3, kind: 'star', status: 'not_attempted', projection: { unread: false, isStarred: true, folderId: 'INBOX' } }], opIds: [] })`);
  assert.deepEqual(f.json('loadCalls'), [['mail', 'view:flagged', false]]);

  f.run(`loadCalls.length = 0;`);
  await f.run(`bulkStar(false, state.emails)`);
  assert.equal(f.run('actionGeneration.get("s1")'), 4);
  assert.equal(f.run('actionGeneration.get("s2")'), 4);
  assert.deepEqual(f.json('loadCalls'), []);
  assert.match(f.run("document.getElementById('status').textContent"), /2 awaiting confirmation/);
  f.run(`applyActionSettlement({
    outcomes: [
      { id: 's1', actionId: 'b-4-s1', generation: 4, kind: 'star', status: 'failed', error: 'timeout', projection: { unread: false, isStarred: true, folderId: 'INBOX' } },
      { id: 's2', actionId: 'b-4-s2', generation: 4, kind: 'star', status: 'completed', projection: { unread: false, isStarred: false, folderId: 'INBOX' } },
    ],
    opIds: [],
  })`);
  assert.doesNotMatch(f.run("document.getElementById('status').textContent"), /awaiting confirmation/);
  assert.match(f.run("document.getElementById('status').textContent"), /1 completed/);
  assert.match(f.run("document.getElementById('status').textContent"), /1 failed/);
  assert.deepEqual(f.json('loadCalls'), [['mail', 'view:flagged', false]]);

  // 4. All-Accounts Unread view + outside Mail view (e.g. agent view) sets mailListDirty instead of invoking loadList immediately.
  f.run(`
    loadCalls.length = 0;
    state.allInbox = true;
    state.allInboxUnreadOnly = true;
    state.view = 'agent';
    mailListDirty = false;
    state.emails = [{ id: 'a1', accountId: 'acc1', folderId: 'INBOX', unread: true, isStarred: false, subject: 'Agent view row' }];
  `);
  await f.run(`bulkSetRead(true, state.emails)`);
  f.run(`applyActionSettlement({ outcomes: [{ id: 'a1', actionId: 'b-5-a1', generation: 5, kind: 'read', status: 'failed', error: 'err', projection: { unread: true, isStarred: false, folderId: 'INBOX' } }], opIds: [] })`);
  assert.deepEqual(f.json('loadCalls'), []);
  assert.equal(f.run('mailListDirty'), true);
});

test('cross-kind concurrency settles FIFO pendingFlagBatches without leaking or losing reloads', async () => {
  const f = fixture();
  f.run(`
    clearUndo();
    globalThis.loadCalls = [];
    state.view = 'mail';
    state.accountId = 'acc1';
    state.accounts = [{
      id: 'acc1',
      email: 'user@example.com',
      folders: {
        primary: [
          { id: 'INBOX', label: 'Inbox' },
          { id: 'view:unread', label: 'Unread', view: { unread: true } },
        ],
        more: [],
      },
    }];
    state.folderId = 'view:unread';
    state.emails = [
      { id: 'm1', accountId: 'acc1', folderId: 'INBOX', unread: true, isStarred: false, subject: 'One' },
      { id: 'm2', accountId: 'acc1', folderId: 'INBOX', unread: true, isStarred: false, subject: 'Two' },
    ];
    state.selectedIds = ['m1', 'm2'];
    renderList = () => {};
    renderReader = () => {};
    refreshMeta = async () => {};
    loadList = async (reset) => { globalThis.loadCalls.push([state.folderId, !!reset]); };
    call = async (channel, payload) => {
      if (channel === 'mail:markReadBatch') {
        return {
          pending: payload.items.map((item) => ({
            id: item.emailId,
            actionId: 'read-' + item.emailId,
            generation: 1,
            kind: 'read',
            phase: 'accepted',
          })),
          outcomes: [],
        };
      }
      if (channel === 'mail:toggleStar') {
        return {
          pending: [{ id: payload.emailId, actionId: 'star-' + payload.emailId, generation: 2, kind: 'star', phase: 'accepted' }],
          outcomes: [],
        };
      }
      return { outcomes: [] };
    };
  `);

  // (a1) bulkSetRead([m1, m2]) gen 1 followed by toggleStar(m1) gen 2; gen 1 failure on m1 still clears batch, reports failure, preserves star, and reloads.
  await f.run(`bulkSetRead(true, state.emails)`);
  await f.run(`toggleStar(state.emails[0])`);
  assert.equal(f.run('actionGeneration.get("m1")'), 2);
  assert.equal(f.run('pendingFlagBatches.size'), 2);
  assert.deepEqual(f.json('loadCalls'), []);

  f.run(`applyActionSettlement({ outcomes: [{ id: 'm1', actionId: 'read-m1', generation: 1, kind: 'read', status: 'failed', error: 'read err', projection: { unread: true, isStarred: false, folderId: 'INBOX' } }], opIds: [] })`);
  assert.equal(f.run('state.emails[0].isStarred'), true);
  assert.equal(f.run('statusIsError'), true);
  assert.match(f.run("document.getElementById('status').textContent"), /1 failed/);
  assert.match(f.run("document.getElementById('status').textContent"), /1 awaiting confirmation/);
  assert.deepEqual(f.json('loadCalls'), [['view:unread', false]]);

  f.run(`loadCalls.length = 0;`);
  f.run(`applyActionSettlement({ outcomes: [{ id: 'm2', actionId: 'read-m2', generation: 1, kind: 'read', status: 'completed', projection: { unread: false, isStarred: false, folderId: 'INBOX' } }], opIds: [] })`);
  assert.equal(f.run('pendingFlagBatches.size'), 1);
  assert.doesNotMatch(f.run("document.getElementById('status').textContent"), /awaiting confirmation/);
  assert.match(f.run("document.getElementById('status').textContent"), /1 completed · 1 failed/);

  f.run(`applyActionSettlement({ outcomes: [{ id: 'm1', actionId: 'star-m1', generation: 2, kind: 'star', status: 'completed', projection: { unread: true, isStarred: true, folderId: 'INBOX' } }], opIds: [] })`);
  assert.equal(f.run('pendingFlagBatches.size'), 0);

  // (a2) bulkSetRead([m1, m2]) gen 1 + remove(m1) gen 2: completing m2 then m1 empties batch at gen < memory and triggers reload in Unread view.
  f.run(`
    clearUndo();
    loadCalls.length = 0;
    actionGeneration.clear();
    pendingActionGeneration.clear();
    settledActionGeneration.clear();
    settledFlagOutcomes.clear();
    state.emails = [
      { id: 'm1', accountId: 'acc1', folderId: 'INBOX', unread: true, isStarred: false, subject: 'One' },
      { id: 'm2', accountId: 'acc1', folderId: 'INBOX', unread: true, isStarred: false, subject: 'Two' },
    ];
  `);
  await f.run(`bulkSetRead(true, state.emails)`);
  f.run(`
    beginRemovalRequest([state.emails[0]], 'archive');
    rememberActionGeneration([{ id: 'm1', actionId: 'rm-m1', generation: 2, kind: 'remove', phase: 'accepted' }], true);
    rememberRemovalReceipt({ pending: [{ id: 'm1', actionId: 'rm-m1', generation: 2, kind: 'remove' }] }, undoEpoch);
  `);
  assert.equal(f.run('actionGeneration.get("m1")'), 2);
  f.run(`applyActionSettlement({ outcomes: [{ id: 'm2', actionId: 'read-m2', generation: 1, kind: 'read', status: 'completed', projection: { unread: false, isStarred: false, folderId: 'INBOX' } }], opIds: [] })`);
  assert.equal(f.run('pendingFlagBatches.size'), 1);
  assert.deepEqual(f.json('loadCalls'), []);
  f.run(`applyActionSettlement({ outcomes: [{ id: 'm1', actionId: 'read-m1', generation: 1, kind: 'read', status: 'completed', projection: { unread: false, isStarred: false, folderId: 'INBOX' } }], opIds: [] })`);
  assert.equal(f.run('pendingFlagBatches.size'), 0);
  assert.doesNotMatch(f.run("document.getElementById('status').textContent"), /awaiting confirmation/);
  assert.deepEqual(f.json('loadCalls'), [['view:unread', false]]);

  // (a3) In non-filtered INBOX, gen 1 failure with gen < memory still schedules reload to reconcile SQLite.
  f.run(`
    loadCalls.length = 0;
    state.folderId = 'INBOX';
    actionGeneration.clear();
    pendingActionGeneration.clear();
    settledActionGeneration.clear();
    settledFlagOutcomes.clear();
    state.emails = [
      { id: 'm1', accountId: 'acc1', folderId: 'INBOX', unread: true, isStarred: false, subject: 'Inbox One' },
    ];
  `);
  await f.run(`bulkSetRead(true, state.emails)`);
  await f.run(`toggleStar(state.emails[0])`);
  f.run(`applyActionSettlement({ outcomes: [{ id: 'm1', actionId: 'read-m1', generation: 1, kind: 'read', status: 'unknown', projection: { unread: true, isStarred: false, folderId: 'INBOX' } }], opIds: [] })`);
  assert.deepEqual(f.json('loadCalls'), [['INBOX', false]]);
  f.run(`applyActionSettlement({ outcomes: [{ id: 'm1', actionId: 'star-m1', generation: 2, kind: 'star', status: 'completed', projection: { unread: true, isStarred: true, folderId: 'INBOX' } }], opIds: [] })`);
  assert.equal(f.run('pendingFlagBatches.size'), 0);
});

test('early flag settlement cache isolates read vs star outcomes by kind', async () => {
  const f = fixture();
  f.run(`
    clearUndo();
    globalThis.loadCalls = [];
    state.view = 'mail';
    state.accountId = 'acc1';
    state.folderId = 'INBOX';
    state.emails = [{ id: 'm1', accountId: 'acc1', folderId: 'INBOX', unread: true, isStarred: false, subject: 'Early' }];
    renderList = () => {};
    renderReader = () => {};
    refreshMeta = async () => {};
    loadList = async () => { globalThis.loadCalls.push('reload'); };
    call = (channel) => new Promise((resolve) => {
      if (channel === 'mail:markRead') globalThis.resolveRead = resolve;
      else if (channel === 'mail:toggleStar') globalThis.resolveStar = resolve;
      else resolve({ outcomes: [] });
    });
  `);

  const readPromise = f.run(`setRead(state.emails[0], true)`);
  // Early star settlement (same-gen 1 and newer gen 2) must NOT match pending read batch.
  f.run(`applyActionSettlement({ outcomes: [
    { id: 'm1', actionId: 's-1', generation: 1, kind: 'star', status: 'completed', projection: { unread: false, isStarred: true, folderId: 'INBOX' } },
    { id: 'm1', actionId: 's-2', generation: 2, kind: 'star', status: 'completed', projection: { unread: false, isStarred: true, folderId: 'INBOX' } },
  ], opIds: [] })`);
  f.run(`resolveRead({ pending: [{ id: 'm1', actionId: 'r-1', generation: 1, kind: 'read', phase: 'accepted' }], outcomes: [] })`);
  await readPromise;
  assert.equal(f.run('pendingFlagBatches.size'), 1);

  f.run(`applyActionSettlement({ outcomes: [{ id: 'm1', actionId: 'r-1', generation: 1, kind: 'read', status: 'failed', error: 'late read fail', projection: { unread: true, isStarred: true, folderId: 'INBOX' } }], opIds: [] })`);
  assert.equal(f.run('pendingFlagBatches.size'), 0);
  assert.equal(f.run('statusIsError'), true);
  assert.deepEqual(f.json('loadCalls'), ['reload']);

  // Same-kind early settlement still hits findEarlyFlagSettlement by kind.
  f.run(`
    state.emails[0].unread = true;
    globalThis.resolveRead = null;
  `);
  const earlyReadPromise = f.run(`setRead(state.emails[0], true)`);
  f.run(`applyActionSettlement({ outcomes: [{ id: 'm1', actionId: 'r-4', generation: 4, kind: 'read', status: 'completed', projection: { unread: false, isStarred: true, folderId: 'INBOX' } }], opIds: [] })`);
  f.run(`resolveRead({ pending: [{ id: 'm1', actionId: 'r-3', generation: 3, kind: 'read', phase: 'accepted' }], outcomes: [] })`);
  await earlyReadPromise;
  assert.equal(f.run('pendingFlagBatches.size'), 0);
});

test('superseded flag settlements clear pending batches without red error state or reverting newer UI state', async () => {
  const f = fixture();
  f.run(`
    clearUndo();
    state.view = 'mail';
    state.accountId = 'acc1';
    state.folderId = 'INBOX';
    state.emails = [
      { id: 'm1', accountId: 'acc1', folderId: 'INBOX', unread: true, isStarred: false, subject: 'One' },
      { id: 'm2', accountId: 'acc1', folderId: 'INBOX', unread: true, isStarred: false, subject: 'Two' },
    ];
    renderList = () => {};
    renderReader = () => {};
    refreshMeta = async () => {};
    loadList = async () => {};
    call = async (channel, payload) => {
      if (channel === 'mail:markReadBatch') {
        return {
          pending: payload.items.map((item) => ({ id: item.emailId, actionId: 'br-' + item.emailId, generation: 1, kind: 'read', phase: 'accepted' })),
          outcomes: [],
        };
      }
      if (channel === 'mail:toggleStarBatch') {
        return {
          pending: payload.items.map((item) => ({ id: item.emailId, actionId: 'bs-' + item.emailId, generation: 2, kind: 'star', phase: 'accepted' })),
          outcomes: [],
        };
      }
      if (channel === 'mail:markRead') {
        return { pending: [{ id: payload.emailId, actionId: 'sr-3', generation: 3, kind: 'read', phase: 'accepted' }], outcomes: [] };
      }
      if (channel === 'mail:toggleStar') {
        return { pending: [{ id: payload.emailId, actionId: 'ss-4', generation: 4, kind: 'star', phase: 'accepted' }], outcomes: [] };
      }
      return { outcomes: [] };
    };
  `);

  // 1. Live pendingFlagBatches settling with status === 'superseded'.
  await f.run(`bulkSetRead(true, state.emails)`);
  f.run(`applyActionSettlement({ outcomes: [
    { id: 'm1', actionId: 'br-m1', generation: 1, kind: 'read', status: 'superseded', projection: { unread: true, isStarred: false, folderId: 'INBOX' } },
    { id: 'm2', actionId: 'br-m2', generation: 1, kind: 'read', status: 'completed', projection: { unread: false, isStarred: false, folderId: 'INBOX' } },
  ], opIds: [] })`);
  assert.equal(f.run('pendingFlagBatches.size'), 0);
  assert.equal(f.run('statusIsError'), false);
  assert.doesNotMatch(f.run("document.getElementById('status').textContent"), /awaiting confirmation/);

  // 2. Early superseded for bulkSetRead and bulkStar keeps live optimistic state and sets no error.
  f.run(`
    applyActionSettlement({ outcomes: [{ id: 'm1', actionId: 'br-m1', generation: 1, kind: 'read', status: 'superseded', projection: { unread: true, isStarred: false, folderId: 'INBOX' } }], opIds: [] });
    state.emails[0].unread = true;
    state.emails[1].unread = true;
    call = async (channel, payload) => {
      if (channel === 'mail:markReadBatch') {
        const res = {
          pending: payload.items.map((item) => ({ id: item.emailId, actionId: 'er-' + item.emailId, generation: 5, kind: 'read', phase: 'accepted' })),
          outcomes: [],
        };
        applyActionSettlement({ outcomes: [{ id: 'm1', actionId: 'er-m1', generation: 5, kind: 'read', status: 'superseded', projection: { unread: true, isStarred: false, folderId: 'INBOX' } }], opIds: [] });
        return res;
      }
      if (channel === 'mail:toggleStarBatch') {
        const res = {
          pending: payload.items.map((item) => ({ id: item.emailId, actionId: 'es-' + item.emailId, generation: 6, kind: 'star', phase: 'accepted' })),
          outcomes: [],
        };
        applyActionSettlement({ outcomes: [{ id: 'm1', actionId: 'es-m1', generation: 6, kind: 'star', status: 'superseded', projection: { unread: false, isStarred: false, folderId: 'INBOX' } }], opIds: [] });
        return res;
      }
      if (channel === 'mail:markRead') {
        applyActionSettlement({ outcomes: [{ id: 'm1', actionId: 'sr-7', generation: 7, kind: 'read', status: 'superseded', projection: { unread: true, isStarred: false, folderId: 'INBOX' } }], opIds: [] });
        state.emails[0].unread = true;
        return { pending: [{ id: 'm1', actionId: 'sr-7', generation: 7, kind: 'read', phase: 'accepted' }], outcomes: [] };
      }
      if (channel === 'mail:toggleStar') {
        applyActionSettlement({ outcomes: [{ id: 'm1', actionId: 'ss-8', generation: 8, kind: 'star', status: 'superseded', projection: { unread: false, isStarred: false, folderId: 'INBOX' } }], opIds: [] });
        showStatus('Removed the star.', false);
        return { pending: [{ id: 'm1', actionId: 'ss-8', generation: 8, kind: 'star', phase: 'accepted' }], outcomes: [] };
      }
      return { outcomes: [] };
    };
  `);

  await f.run(`bulkSetRead(true, state.emails)`);
  assert.equal(f.run('statusIsError'), false);
  // m1 kept optimistic (unread false from bulkSetRead or not rolled back to projection), while m2 pending.
  assert.equal(f.run('state.emails[0].unread'), false);

  f.run(`pendingFlagBatches.clear(); state.emails[0].isStarred = false;`);
  await f.run(`bulkStar(true, state.emails)`);
  assert.equal(f.run('statusIsError'), false);
  assert.equal(f.run('state.emails[0].isStarred'), true);

  // 3. Single setRead and toggleStar early superseded settlements must not throw, overwrite newer state, or paint error status.
  f.run(`pendingFlagBatches.clear(); state.emails[0].unread = true;`);
  await f.run(`setRead(state.emails[0], true)`);
  assert.equal(f.run('statusIsError'), false);
  assert.equal(f.run('state.emails[0].unread'), true);

  await f.run(`toggleStar(state.emails[0])`);
  assert.equal(f.run('statusIsError'), false);
  assert.equal(f.run("document.getElementById('status').textContent"), 'Removed the star.');

  // 4. Standalone superseded outcome via applyActionSettlement never raises error status.
  f.run(`applyActionSettlement({ outcomes: [{ id: 'm1', actionId: 'r-alone', generation: 9, kind: 'read', status: 'superseded', projection: { unread: true, isStarred: false, folderId: 'INBOX' } }], opIds: [] })`);
  assert.equal(f.run('statusIsError'), false);
});

test('non-Outbox undo keeps remaining pending Outbox Undo send banner visible and synced', async context => {
  const ui = detailsFixture(context);
  const futureA = new Date(Date.now() + 20_000).toISOString();
  const futureB = new Date(Date.now() + 30_000).toISOString();
  const schedStart = source.indexOf('function loadScheduled(');
  const schedEnd = source.indexOf('async function readScheduled(');
  assert.ok(schedStart > 0 && schedEnd > schedStart);
  ui.run(source.slice(schedStart, schedEnd));
  ui.run(`clearUndo();
    state.view = 'mail';
    state.outbox = false;
    globalThis.calls = [];
    globalThis.pendingRows = [
      { id: 'ob-a', accountId: 'alpha', outbox: true, status: 'pending', subject: 'First queued', sendAt: ${JSON.stringify(futureA)} },
      { id: 'ob-b', accountId: 'alpha', outbox: true, status: 'pending', subject: 'Second queued', sendAt: ${JSON.stringify(futureB)} }
    ];
    resumeDraft = async () => {};
    call = async (channel, payload) => {
      calls.push({ channel, payload });
      if (channel === 'mail:listScheduled') {
        if (payload.outbox && payload.includeRows) {
          return { rows: pendingRows.slice(), outboxTotal: pendingRows.length, reviewCount: 0, hasMore: false };
        }
        return { rows: [], outboxTotal: pendingRows.length, reviewCount: 0, hasMore: false };
      }
      if (channel === 'mail:cancelScheduled') {
        pendingRows = pendingRows.filter(row => row.id !== payload.id);
        return { id: payload.id, emailId: 'draft-' + payload.id, accountId: 'alpha' };
      }
      return {};
    };`);
  await ui.run('loadScheduled({ invalidate: true })');
  assert.equal(ui.json('state.outboxRows').length, 2);
  const undoBtn = ui.document.getElementById('undo-send');
  assert.equal(undoBtn.hidden, false);
  assert.match(undoBtn.getAttribute('aria-label'), /Second queued/);

  await ui.run('cancelUndoSend()');
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(ui.json('state.outboxRows').map(row => row.id).join(','), 'ob-a');
  assert.equal(ui.run('state.outboxCount'), 1);
  assert.equal(undoBtn.hidden, false, 'remaining pending item must keep Undo send banner visible');
  assert.match(undoBtn.getAttribute('aria-label'), /First queued/);
  assert.ok(ui.run("calls.filter(c => c.channel === 'mail:listScheduled').length >= 3"), 'undoOutboxItem must trigger loadScheduled refresh');
  ui.run('hideOutboxUndoBanner()');
});

test('Scheduled reviewCount includes failed status in renderScheduled and readScheduled', async context => {
  const ui = detailsFixture(context);
  ui.run(`
    const open = $('outbox-scheduled-open');
    const attention = $('scheduled-review-count');
    renderScheduled([{ id: 's-fail', accountId: 'alpha', status: 'failed', subject: 'Failed send', to: 'bob@example.test', sendAt: '2026-12-18T10:00:00Z' }]);
  `);
  assert.equal(ui.document.getElementById('scheduled-review-count').hidden, false);
  assert.equal(ui.document.getElementById('scheduled-review-count').textContent, ' (1 need review)');
  assert.match(ui.document.getElementById('outbox-scheduled-open').title, /Check Sent and review/);

  ui.run(`
    call = async (channel) => {
      if (channel === 'mail:listScheduled') return [{ id: 's-fail', accountId: 'alpha', status: 'failed', subject: 'Failed send', sendAt: '2026-12-18T10:00:00Z' }];
      return null;
    };
  `);
  await ui.run('readScheduled({ outbox: false, includeRows: false, offset: 0, selectedId: "" })');
  assert.equal(ui.document.getElementById('scheduled-review-count').hidden, false);
  assert.equal(ui.document.getElementById('scheduled-review-count').textContent, ' (1 need review)');

  ui.run(`
    call = async (channel) => {
      if (channel === 'mail:listScheduled') return { rows: [], outboxTotal: 0, reviewCount: 2, hasMore: false };
      return null;
    };
  `);
  await ui.run('readScheduled({ outbox: false, includeRows: false, offset: 0, selectedId: "" })');
  assert.equal(ui.document.getElementById('scheduled-review-count').hidden, false);
  assert.equal(ui.document.getElementById('scheduled-review-count').textContent, ' (2 need review)');
  assert.match(ui.document.getElementById('outbox-scheduled-open').title, /Check Sent and review/);
});
