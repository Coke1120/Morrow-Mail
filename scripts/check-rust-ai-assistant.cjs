"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { randomUUID } = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { createConsent } = require("../host/ai-consent");
const { nextDueAt } = require("../host/brain-refresh-policy");
const { createGate } = require("../host/update-quiescence");
const { createService } = require("../host/timeline/service");
const { loadAgent } = require("./check-agent-learning-followups");

const now = Date.parse("2026-12-05T09:00:00Z");
const iso = value => new Date(value).toISOString();
const owner = 1;
const timelineElapsedMs = 350_000;
const skillId = "morning-brief";
const configuration = { authMode: "api_key", baseUrl: "https://ai.example.test/v1", model: "synthetic", apiKey: "fixture" };
const model = {
  title: " Planning mail ", sections: [{ items: ["  Review notes ", " "] }],
  drafts: [{ messageId: "mail-1", accountId: "forged", body: "Please review." }, { messageId: "missing", body: "Ignore." }],
  followUps: [{ kind: "open", messageId: "mail-1" }, { kind: "send", messageId: "mail-1" }],
  moves: [{ messageId: "mail-1", labelName: "Planning" }, { messageId: "missing", labelName: "Unrelated" }],
};

function scopeFixture(directory) {
  const config = () => configuration;
  const factory = () => createConsent({ directory: () => directory, config });
  const consent = factory();
  const token = consent.stamp();
  function allows(scope, background = false, stamp = consent.stamp()) {
    try {
      const lease = consent.acquire(config(), { scope, background, stamp });
      lease.check();
      lease.release();
      return true;
    } catch (error) {
      assert.equal(error.code, "ai-consent-required");
      return false;
    }
  }
  const before = allows("core", true);
  consent.grant({ token, background: true });
  const scopes = {
    before, core: allows("core"), timeline: allows("timeline"), case: allows("case"),
    background: allows("core", true), timelineBackground: allows("timeline", true),
    caseBackground: allows("case", true), stale: allows("core", false, token),
  };
  const persisted = factory().status().background;
  consent.revoke();
  const revoked = !factory().status().background;
  consent.grant({ token: consent.stamp(), background: true });
  const stale = consent.stamp();
  const original = configuration.model;
  configuration.model = "other";
  consent.configurationChanged({ ...configuration, model: original }, configuration);
  configuration.model = original;
  consent.configurationChanged({ ...configuration, model: "other" }, configuration);
  return { consent, scopes, persisted, revoked, switched: !consent.status().background && !allows("core", false, stale) };
}

async function jobsFixture() {
  const gate = createGate();
  let finish;
  let drained;
  const pendingJob = gate.run(() => new Promise(resolve => { finish = resolve; }));
  const pending = gate.pending;
  const drain = gate.prepare().then(() => { drained = gate.pending; });
  assert.throws(() => gate.run(() => {}), /preparing to restart/);
  const canDrain = gate.pending === 1;
  finish();
  await Promise.all([pendingJob, drain]);
  gate.resume();
  assert.equal(gate.run(() => "resumed"), "resumed");
  return { pending, blocked: true, canDrain, drained };
}

async function timelineFixture(consent) {
  const mail = {
    id: "mail-1", account_id: "mailbox-1", thread_id: "thread-1", uid: 1, uid_validity: 1, folder_path: "INBOX",
    rfc_message_id: "<fixture@example.test>", subject: "Planning notes", from_addr: "ada@example.test",
    from_address: "ada@example.test", to_json: '["owner@example.test"]', cc_json: "[]",
    date_iso: iso(now), date_source: "header", text_body: "Review the fictional planning notes.",
    body_complete: 1, attachments_json: "[]", recipient_headers_json: "{}",
  };
  const account = { id: mail.account_id, created_at: 1, email: "owner@example.test" };
  const ids = new Map();
  const namespace = randomUUID();
  let document;
  const suggestions = {};
  let revision = "initial";
  let clock = now;
  let failGeneration = false;
  const db = {
    transaction: work => work(), timelineMessage: () => mail, messageById: () => mail,
    accountById: () => account, timelineThread: () => [mail],
    timeline: {
      identity(_account, kind, id) {
        const key = JSON.stringify([kind, id]);
        if (!ids.has(key)) ids.set(key, randomUUID());
        return ids.get(key);
      },
      namespace: () => namespace, startJob() {}, finishJob() {},
      save(value) { document = value; },
    },
  };
  const service = createService({
    db, consent, config: () => configuration, now: () => clock, stamp: () => revision,
    identities: () => [account.email],
    complete: async messages => {
      if (failGeneration) throw new Error("synthetic completion failure");
      const sources = JSON.parse(messages[1].content);
      const events = sources.map(source => {
        const semantic = { summary: "Planning notes shared.", open_actions: [], unclear: [] };
        suggestions[source.source_token.split(":")[0]] = semantic;
        return { source_token: source.source_token, ...semantic };
      });
      return { text: JSON.stringify({ events }), finishReason: "stop", usage: { inputTokens: 100, outputTokens: 20 } };
    },
  });
  const selection = { messages: [{ accountId: account.id, messageId: mail.id }], expandThreads: false };
  const options = { title: "Planning correspondence", language: "en", displayTimezone: "UTC" };
  const prepare = (value = {}) => service.invoke(owner, "timeline:prepare", { selection, options, ...value });
  const context = await prepare({ contextOnly: true });
  const caseReady = await prepare({
    selection: { ...selection, messages: [{ ...selection.messages[0], phase: "main" }] },
    options: { ...options, mode: "case" }, manifestToken: context.manifestToken,
  });
  const input = value => ({ manifestToken: value.manifestToken, optionsDigest: value.optionsDigest, acceptPartial: true });
  await assert.rejects(service.invoke(owner, "timeline:generate", input(caseReady)), { code: "timeline-input" });
  const prepared = await prepare();
  await assert.rejects(service.invoke(2, "timeline:generate", input(prepared)), { code: "timeline-manifest" });
  let done;
  const terminal = new Promise(resolve => { done = resolve; });
  const start = await service.invoke(owner, "timeline:generate", input(prepared), event => {
    if (["completed", "failed", "cancelled"].includes(event.phase)) done(event);
  });
  await assert.rejects(service.invoke(owner, "timeline:generate", input(prepared)), { code: "timeline-manifest" });
  const { jobId, ...receipt } = await terminal;
  assert.equal(jobId, start.jobId);
  assert.equal(receipt.phase, "completed");
  assert.equal(receipt.timelineId, document.timeline_id);
  const check = () => service.invoke(owner, "timeline:check", { manifestToken: prepared.manifestToken });
  const { valid: unchanged } = await check();
  assert.equal(unchanged, true);
  await assert.rejects(service.invoke(owner, "timeline:generate", input(prepared)), { code: "timeline-manifest" });
  revision = "changed";
  await assert.rejects(check(), { code: "timeline-source-changed" });
  revision = "initial";
  failGeneration = true;
  const settledProofs = {};
  for (const phase of ["failed", "cancelled"]) {
    clock = now;
    const prepared = await prepare();
    let settle;
    const terminal = new Promise(resolve => { settle = resolve; });
    const { jobId } = await service.invoke(owner, "timeline:generate", input(prepared), event => {
      if (["completed", "failed", "cancelled"].includes(event.phase)) settle(event);
    });
    clock = now + timelineElapsedMs;
    if (phase === "cancelled") await service.invoke(owner, "timeline:cancel", { jobId });
    assert.equal((await terminal).phase, phase);
    const check = () => service.invoke(owner, "timeline:check", { manifestToken: prepared.manifestToken });
    clock += 300_000;
    const { valid } = await check();
    assert.equal(valid, true);
    clock++;
    const expired = await check().then(() => null, error => error.code);
    assert.equal(expired, "timeline-manifest");
    settledProofs[phase] = { valid, expired };
  }
  return { document, receipt, suggestions, unchanged, settledProofs };
}

async function run() {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-ai-parity-"));
  const previous = process.env.MORROW_AI_CONFIG_DIR;
  process.env.MORROW_AI_CONFIG_DIR = directory;
  try {
    const { consent, scopes, persisted, revoked, switched } = scopeFixture(directory);
    const { document, receipt, suggestions, unchanged, settledProofs } = await timelineFixture(consent);
    const jobs = await jobsFixture();
    const agent = loadAgent({});
    const schedule = agent.setSkillSchedule({ skillId, kind: "interval", everyMinutes: 5 });
    assert.equal(schedule.success, true);
    // Pass a synthetic due clock, then ask the existing store to read the saved next slot.
    const due = new Date(schedule.data.schedule.nextRunAt);
    assert.equal(agent.pumpDueSkills(due).queued, 1);
    assert.equal(agent.pumpDueSkills(due).queued, 0);
    const stored = JSON.parse(fs.readFileSync(path.join(directory, "agent.json"), "utf8")).schedules.find(item => item.skillId === skillId);
    assert.equal(Date.parse(stored.nextRunAt), due.getTime() + 300_000);
    await new Promise(resolve => setImmediate(resolve));
    const accounts = { "mail-1": "mailbox-1" };
    const fixture = { now: due.getTime(), model, accounts, schedule: { everyMinutes: 5, paused: false, nextRunAt: due.getTime() }, document, suggestions, calls: receipt.calls, timeline_elapsed_ms: timelineElapsedMs };
    const processResult = spawnSync("cargo", ["run", "--quiet", "--locked", "--manifest-path", path.join(__dirname, "../rust/ai-assistant/Cargo.toml"), "--example", "paired_fixture"], {
      input: JSON.stringify(fixture), encoding: "utf8", timeout: 120_000,
    });
    assert.ifError(processResult.error);
    assert.equal(processResult.status, 0, processResult.stderr);
    const output = JSON.parse(processResult.stdout);
    assert.deepEqual(output.scopes, scopes);
    assert.equal(output.revoked, revoked);
    assert.equal(output.switched, switched);
    const brainDue = nextDueAt({ refreshAttemptAt: iso(fixture.now) }, "weekly");
    assert.deepEqual(output.settings, {
      background: persisted, nextBrainDue: brainDue, brainRetried: fixture.now >= brainDue,
      schedule: { everyMinutes: stored.everyMinutes, paused: stored.paused, nextRunAt: Date.parse(stored.nextRunAt) },
    });
    const messages = Object.entries(accounts).map(([id, accountId]) => ({ id, accountId }));
    assert.deepEqual(output.result, agent.normalizeSkillResult(agent.CATALOG.find(skill => skill.id === "organize-inbox"), model, { messages }));
    assert.deepEqual(output.jobs, { ...jobs, duplicate: true });
    assert.deepEqual(output.timeline, { wrongOwner: "timeline-manifest", replay: "timeline-manifest", unchanged, changed: "timeline-source-changed", unreviewed: "timeline-input", receipt, document, settledProofs });

    const cleanEnv = { ...process.env };
    delete cleanEnv.MORROW_AI_CONFIG_DIR;
    delete cleanEnv.MORROW_AI_BASE_URL;
    delete cleanEnv.MORROW_AI_MODEL;
    delete cleanEnv.MORROW_AI_API_KEY;
    delete cleanEnv.XAI_API_KEY;
    const ipcResult = spawnSync("cargo", [
      "test", "--offline", "--locked", "--manifest-path",
      path.join(__dirname, "../rust/ai-assistant/Cargo.toml"),
      "--lib", "ipc::tests::all_43_channels_consent_block_loopback_and_learning",
    ], { encoding: "utf8", env: cleanEnv, timeout: 120_000 });
    assert.ifError(ipcResult.error);
    assert.equal(ipcResult.status, 0, ipcResult.stderr || ipcResult.stdout);

    console.log("rust-ai-assistant-ok: consent and scopes, persisted settings and cadence, Agent output, suspension and background work, Timeline receipt, 43-channel loopback IPC");
  } finally {
    if (previous === undefined) delete process.env.MORROW_AI_CONFIG_DIR;
    else process.env.MORROW_AI_CONFIG_DIR = previous;
    fs.rmSync(directory, { recursive: true, force: true });
  }
}

run().catch(error => { console.error(error); process.exitCode = 1; });
