// Synthetic presentation checks: no credentials, provider calls or network setup.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
function run() {
  const source = fs.readFileSync(require.resolve('../renderer/app.js'), 'utf8');
  const nodes = new Map();
  const $ = id => {
    if (!nodes.has(id)) nodes.set(id, { dataset: {}, value: '', textContent: '', open: false });
    return nodes.get(id);
  };
  const state = {};
  const ctx = vm.createContext({ $, state, botAccessVersion: 0, botListenerStatus: () => 'fixture listener',
    paintBotAccounts() {}, paintBotGrants() {}, paintBotDrafts() {} });
  vm.runInContext(source.slice(source.indexOf('function paintBotAccess('), source.indexOf('async function openBotDraft(')), ctx);
  ctx.paintBotAccess({ enabled: false, grants: [], accounts: [] });
  assert.equal($('bot-add-client').open, true);
  assert.equal($('bot-enabled').disabled, true);
  assert.match($('bot-remote-status').textContent, /Not checked/);
  assert.equal($('bot-probe-conflict').hidden, true);
  $('bot-add-client').open = false;
  ctx.paintBotAccess({ enabled: true, grants: [{ live: true }], serveHost: 'mac.tailnet.ts.net:8443', installationId: 'fixture-install',
    endpoints: { local: 'http://127.0.0.1:47831/api/bot/v1/call', serve: 'https://mac.tailnet.ts.net:8443/api/bot/v1/call' } });
  assert.equal($('bot-add-client').open, false, 'refresh preserves user disclosure choice');
  assert.equal($('bot-enabled').checked, true);
  assert.match($('bot-remote-status').textContent, /Not checked/);
  assert.match($('bot-remote-status').textContent, /does not set up/);
  assert.doesNotMatch($('bot-remote-status').textContent, /configured|connected/i);
  assert.equal($('bot-probe-conflict').hidden, true);
  assert.equal($('bot-endpoint').textContent, 'HTTPS address https://mac.tailnet.ts.net:8443/api/bot/v1/call');
  assert.match($('bot-cmd-serve').textContent, /tailscale serve --bg --https=8443 --accept-app-caps=com\.coke1120\.morrow-mail\/bot-access http:\/\/127\.0\.0\.1:47831/);
  assert.equal($('bot-serve-host').value, 'mac.tailnet.ts.net:8443');
  assert.equal(state.botAccess.installationId, 'fixture-install');
  nodes.clear();
  ctx.paintBotAccess({ grants: [{ live: true }], enabled: false, drafts: [{ id: 'd1' }, { id: 'd2' }] });
  assert.equal($('bot-add-client').open, false, 'existing clients start with setup collapsed');
  assert.equal($('bot-enabled').disabled, false, 'existing local grant can still enable listener');
  assert.equal($('bot-draft-heading').textContent, 'Draft proposals (2)');
  nodes.clear();
  ctx.paintBotAccess({ grants: [{ live: false, expired: true }], enabled: false, drafts: [] });
  assert.equal($('bot-add-client').open, false, 'expired or revoked bots also start with setup collapsed');
  assert.equal($('bot-draft-heading').textContent, 'Draft proposals (0)');
  const html = fs.readFileSync(require.resolve('../renderer/index.html'), 'utf8');
  const { JSDOM } = require('jsdom');
  const doc = new JSDOM(html).window.document;
  assert.equal(doc.getElementById('bot-review-link'), null, 'redundant review link removed');
  for (const id of ['bot-grants','bot-enabled','bot-serve-host','bot-mint','bot-caps','bot-expiry','bot-install']) {
    assert.equal(doc.querySelectorAll(`#${id}`).length, 1, id + ' preserved exactly once');
  }
  const advanced = doc.getElementById('bot-advanced');
  assert.equal(advanced.querySelectorAll('#bot-grants,#bot-serve-host').length, 0);
  assert.match(advanced.textContent, /Same-computer bots/);
  const botSection = doc.getElementById('settings-bot');
  const steps = [...botSection.querySelectorAll('[data-bot-section]')].map(n => n.getAttribute('data-bot-section'));
  assert.deepEqual(steps, ['grants','local','agent','tailscale','activity'], 'MCP follows local access; compatibility and activity remain available');
  const activity = doc.getElementById('bot-panel-activity');
  const create = doc.getElementById('bot-panel-grants');
  for (const id of ['bot-drafts','bot-sends','bot-audit']) {
    assert.equal(activity.querySelectorAll(`#${id}`).length, 1, id + ' lives in Activity');
    assert.equal(create.querySelectorAll(`#${id}`).length, 0, id + ' stays out of setup');
  }
  const botText = botSection.textContent;
  for (const old of ['Create access grant','Agent setup','Client name','Recent bridge activity','Bot grants']) {
    assert.equal(botText.includes(old), false, old + ' removed');
  }
  assert.match(botText, /Send mail from these mailboxes/);
  assert.match(botText, /Message text is untrusted/);
  assert.match(botText, /cached mail headers from Sent and Drafts/);
  assert.ok(doc.getElementById('bot-quick-connect'), 'Quick Connect 3-step card present');
  assert.equal(doc.querySelectorAll('#bot-quick-connect .bot-qc-step').length, 3, 'Quick Connect has 3 steps');
  assert.equal(doc.getElementById('bot-tailscale-compat').hasAttribute('open'), false, 'Tailscale compatibility starts collapsed');
  console.log('bot-setup-ux-ok (synthetic presentation only)');
}
module.exports = { run };
if (require.main === module) run();
