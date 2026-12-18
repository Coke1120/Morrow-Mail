const assert=require('node:assert/strict');
const fs=require('node:fs');
const path=require('node:path');
const vm=require('node:vm');
const {JSDOM}=require('jsdom');
const {renderer}=require('./check-ux-workflows');
async function run(){
 const ui=renderer();
 ui.run(`state.accounts=[{id:'a',email:'alpha@example.test'},{id:'b',email:'beta@example.test'}];state.accountId='a';
   globalThis.requests={};globalThis.calls=[];globalThis.fields={name:'Rule',from:'news@'};
   paintInboxRules=()=>{};inboxRuleFieldsFromForm=()=>fields;setInboxRulesBusy=value=>{inboxRulesBusy=value;};showInboxRuleStatus=()=>{};
   clearInboxRuleForm=()=>{inboxRuleEditId='';};
   call=async(channel,params)=>{calls.push({channel,params});return new Promise(resolve=>{requests[params.accountId]=resolve;});};
 `);
 const first=ui.run('loadInboxRules()');
 ui.run(`inboxRulesAccountId='b'`);const second=ui.run('loadInboxRules()');
 ui.run(`requests.b({accountId:'b',api:true,backend:'imap',rules:[],destinations:[]})`);await second;
 ui.run(`requests.a({accountId:'a',api:true,backend:'gmail',rules:[],destinations:[]})`);await first;
 assert.equal(ui.run('inboxRulesState.accountId'),'b','late account A response must not overwrite account B');
 ui.run(`state.accountId='a';calls=[];inboxRuleEditId='beta-rule';
   call=async(channel,params)=>{calls.push({channel,params});return {accountId:'b',api:true,backend:'imap',rules:[],destinations:[]};};
 `);
 await ui.run('submitInboxRule({preventDefault(){}})');
 assert.equal(ui.run(`calls.find(row=>row.channel==='mail:saveInboxRule').params.accountId`),'b','save uses displayed rules mailbox, not sidebar');
 assert.equal(ui.run(`calls.find(row=>row.channel==='mail:saveInboxRule').params.rule.id`),'beta-rule');
 ui.run(`inboxRuleBaseline=JSON.stringify({name:'Old'});fields={name:'Unsaved',from:'old@'};askConfirm=async()=>({ok:false});$=()=>({value:''});`);
 const count=ui.run('calls.length');await ui.run(`changeInboxRulesAccount('a')`);
 assert.equal(ui.run('inboxRulesAccountId'),'b');assert.equal(ui.run('calls.length'),count,'canceling dirty account change makes no call');
 ui.run(`inboxRulesState.accountId='a';calls=[];`);await ui.run('submitInboxRule({preventDefault(){}})');assert.equal(ui.run('calls.length'),0,'unbound editor cannot save');

 // Verify Gmail hides Move to + its label and clears moveToId while IMAP keeps Move to visible.
 const html=fs.readFileSync(path.join(__dirname,'../renderer/index.html'),'utf8');
 const dom=new JSDOM(html,{runScripts:'outside-only'});
 try{
   dom.window.morrow={on(){},invoke:async()=>({success:true,data:null})};
   const appSource=fs.readFileSync(path.join(__dirname,'../renderer/app.js'),'utf8').replace(/boot\(\)\.catch\([^\n]+\);\s*$/,'');
   vm.runInContext(appSource,dom.getInternalVMContext());
   const doc=dom.window.document;
   const runDom=code=>vm.runInContext(code,dom.getInternalVMContext());
   runDom(`
     state.accounts=[{id:'g1',email:'g@example.test',platform:'gmail'},{id:'i1',email:'i@example.test',platform:'imap'}];
     inboxRulesAccountId='g1';
     inboxRulesState={accountId:'g1',api:true,backend:'gmail',rules:[],destinations:[{id:'Label_1',name:'Receipts'}]};
     paintInboxRules();
     $('inbox-rule-from').value='billing@example.test';
     $('inbox-rule-move').value='Label_1';
     $('inbox-rule-label').value='Label_1';
   `);
   assert.equal(doc.getElementById('inbox-rule-move-field').hidden,true);
   assert.equal(doc.getElementById('inbox-rule-move').hidden,true);
   assert.equal(doc.querySelector('label[for="inbox-rule-move"]').hidden,true);
   assert.equal(doc.getElementById('inbox-rule-label-field').hidden,false);
   const gmailDraft=JSON.parse(runDom('JSON.stringify(readInboxRuleForm(inboxRuleFieldsFromForm(), inboxRulesState.backend))'));
   assert.equal(gmailDraft.actions.moveToId,'');
   assert.deepEqual(gmailDraft.actions.addLabelIds,['Label_1']);
   runDom(`
     inboxRulesAccountId='i1';
     inboxRulesState={accountId:'i1',api:true,backend:'imap',rules:[],destinations:[{id:'Work',name:'Work'}]};
     paintInboxRules();
   `);
   assert.equal(doc.getElementById('inbox-rule-move-field').hidden,false);
   assert.equal(doc.getElementById('inbox-rule-move').hidden,false);
   assert.equal(doc.querySelector('label[for="inbox-rule-move"]').hidden,false);
 }finally{dom.window.close();}
 console.log('rules-context-ok');
}
module.exports={run};
if(require.main===module)run().catch(e=>{console.error(e);process.exitCode=1;});
