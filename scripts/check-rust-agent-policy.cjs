"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const crypto = require("node:crypto");
const persona = require("../host/brain-persona");
const refresh = require("../host/brain-refresh-policy");
const { providerError } = require("../host/chatgpt-errors");

const root = path.join(__dirname, "..");
const directory = "/synthetic-agent-policy";
const nonce = "synthetic-policy-nonce";
const saved = { authMode: "api_key", baseUrl: "https://policy.example.invalid/v1", model: "synthetic-model", apiKey: "synthetic-keyABCDE" };
const account = { activeId: "fixture", connected: true, planEnabled: true, connectionRevision: 5, accounts: [{ id: "fixture", label: "Synthetic account" }] };
const chat = { ...saved, authMode: "chatgpt", chatgptModel: "fixture-chat" };
const units = text => Array.from({ length: text.length }, (_, index) => text.charCodeAt(index));
const fields = (row, keys) => {
  for (const key of keys) if (typeof row[key] === "string") row[key] = units(row[key]);
  return row;
};
const errorOf = error => ({ code: error.code || null, message: error.message });
const diagnostic = error => ({ ...errorOf(error), status: error.status, requestId: error.requestId, param: error.param, bodyShape: error.bodyShape });
const outcome = run => {
  try { return run(); } catch (error) { return { error: errorOf(error) }; }
};

const sources = new Map();
function load(file, modules = {}, globals = {}) {
  const filename = path.join(root, "host", file + ".js");
  if (!sources.has(file)) sources.set(file, fs.readFileSync(filename, "utf8"));
  const module = { exports: {} };
  vm.runInNewContext(sources.get(file), { module, exports: module.exports, URL, AbortController, AbortSignal, TextDecoder, Buffer,
    require(name) {
      if (Object.hasOwn(modules, name)) return modules[name];
      if (["node:path", "path", "os", "async_hooks"].includes(name)) return require(name);
      if (name === "node:crypto" || name === "crypto") return { ...crypto, randomUUID: () => nonce };
      throw new Error(`Unexpected fixture dependency ${name} in ${file}`);
    }, ...globals,
  }, { filename });
  return module.exports;
}

function memoryProfile(entries) {
  const data = new Map();
  const set = (name, value) => data.set(path.join(directory, name), JSON.stringify(value));
  for (const [name, value] of Object.entries(entries)) if (value !== undefined) set(name, value);
  const profile = {
    set, data, failWrite: false,
    fs: {
      readFileSync(name) {
        if (!data.has(name)) throw Object.assign(new Error("No synthetic file"), { code: "ENOENT" });
        return data.get(name);
      },
      writeFileSync(name, value) {
        assert.ok(name.startsWith(directory + "/"));
        if (profile.failWrite) throw new Error("Synthetic write failed");
        data.set(name, value);
      },
      renameSync(from, to) { assert.ok(data.has(from)); data.set(to, data.get(from)); data.delete(from); },
      mkdirSync() {}, chmodSync() {},
    },
  };
  return profile;
}

function configHost(row, configRead, accountRead) {
  const profile = memoryProfile({ "ai.json": row.file, "ai-consent.json": row.record });
  if (row.rawFile !== undefined) profile.data.set(path.join(directory, "ai.json"), row.rawFile);
  let invalidations = 0;
  const consentModule = { getConsent: () => permission };
  const auth = { getAuth: () => ({ invalidateRequests() { invalidations++; } }) };
  const config = load("ai-config", { fs: profile.fs, "./ai-consent": consentModule, "./chatgpt-auth": auth },
    { process: { env: { ...row.env, MORROW_AI_CONFIG_DIR: directory } } });
  const consent = load("ai-consent", { "node:fs": profile.fs, "./ai-config": config });
  const options = { directory: () => directory, config: configRead || config.loadConfig,
    account: accountRead || (() => Object.hasOwn(row, "account") ? row.account : account), background() {}, scopeVersions: row.versions };
  const permission = consent.createConsent(options);
  const client = load("openai-client", { "./ai-config": config });
  return { profile, config, permission, client, invalidations: () => invalidations };
}

function redacted(config) {
  const { keyHint, ...fields } = config.publicConfig();
  assert.equal(Object.hasOwn(fields, "apiKey"), false);
  return { ...fields, keyHint: units(keyHint) };
}

function configResult(row) {
  const host = configHost(row);
  if (row.op === "loadConfig") return { public: redacted(host.config), configured: outcome(() => !!host.client.requireConfig()) };
  return outcome(() => {
    host.config.saveConfig(row.input);
    const file = JSON.parse(host.profile.fs.readFileSync(path.join(directory, "ai.json")));
    return { public: redacted(host.config), saved: redacted(configHost({ file }).config), invalidations: host.invalidations() };
  });
}

function consentResult(row) {
  return outcome(() => {
    let reads = 0;
    const host = configHost(row, () => reads++ && Object.hasOwn(row, "legacySaved") ? row.legacySaved : row.saved);
    const permission = host.permission;
    if (row.op === "target") {
      const { fingerprint, connectionRevision: revision, ...destination } = permission.validate(row.saved, row.version);
      const publicText = JSON.stringify(destination);
      for (const secret of ["synthetic-keyABCDE", "do-not-expose-query", "do-not-expose-login"]) {
        assert.equal(publicText.includes(secret), false);
      }
      return { destination, fingerprint, revision };
    }
    if (row.op === "grant") {
      permission.grant(row.input);
      return true;
    }
    if (row.op === "configurationChanged") {
      const filename = path.join(directory, "ai-consent.json");
      const before = host.profile.data.get(filename);
      permission.configurationChanged(row.before, row.saved);
      return host.profile.data.get(filename) !== before;
    }
    if (row.blocked) {
      host.profile.failWrite = true;
      assert.throws(() => permission.revoke(), /Synthetic write failed/);
    }
    const { background: automatic, token: stamp } = permission.status();
    return { automatic, stamp };
  });
}

function acquireResult(row) {
  let reads = 0, active = {}, late = false, selected = false;
  const host = configHost(row, () => {
    active = late ? row.late : reads ? row.current || {} : {};
    if (!selected && reads) throw new Error("Expected the selected target before rechecking");
    if (active.record !== undefined) host.profile.set("ai-consent.json", active.record);
    reads++;
    return Object.hasOwn(active, "saved") ? active.saved : row.saved;
  }, () => Object.hasOwn(active, "account") ? active.account : row.account);
  const result = outcome(() => {
    const initial = new AbortController();
    if (row.aborted) initial.abort();
    // Reading authMode proves the draft target is evaluated in the normal acquire order.
    const wanted = { ...(row.wanted ?? row.saved) };
    const mode = wanted.authMode;
    Object.defineProperty(wanted, "authMode", { get() { selected = true; return mode; } });
    const lease = host.permission.acquire(wanted, { stamp: row.stamp, scope: row.scope, background: row.background, signal: initial.signal });
    try {
      if (row.late) {
        late = true;
        if (row.late.aborted) initial.abort();
        lease.check();
      }
      return true;
    } finally { lease.release(); }
  });
  return { result, reads };
}

function agentHost(db, complete, events) {
  const profile = memoryProfile({});
  return load("agent", {
    fs: profile.fs, "./mail/db": db,
    "./ai-config": { userDataDir: () => directory, loadConfig: () => saved },
    "./ai-context": { stamp: () => "fixture", operation: work => work() },
    "./update-quiescence": { gate: { run: work => work() } },
    "./brain": { writingBrief: () => "", taxonomy: () => [] },
    "./brain-persona": persona,
    "./cron": {},
    "./openai-client": { complete, extractJson: JSON.parse },
    "./mail/sidecar": { answer: async () => ({ data: { api: true, events } }) },
  });
}

function profileResult(row) {
  const limits = {};
  const agent = agentHost({
    hasAccounts: () => true,
    recentInWellKnown(folder, limit) { assert.equal(folder, "sentitems"); limits.sent = limit; return row.sent; },
    recentInbox(limit) { limits.inbox = limit; return row.inbox; },
    recentForAi(limit) { assert.equal(limit, limits.inbox); return row.fallback; },
  });
  const sample = agent.profileSample(row.mode);
  sample.messages.forEach(message => fields(message, ["snippet"]));
  return { sample, limits };
}

async function agentPrompt(row) {
  let prompt, limit;
  const host = agentHost({
    hasAccounts: () => true,
    listAccountRows: () => [{ id: "mailbox" }],
    recentInbox(requested) { limit = requested; return row.mail ?? row.value; },
  }, async messages => {
    prompt = JSON.parse(messages[1].content);
    return "{}";
  }, row.op === "events" ? row.value : []);
  if (row.op === "events") {
    await host.runSkill({ skillId: "plan-my-week" });
    assert.ok(prompt, "real calendar context reached the synthetic provider");
    return prompt.events.map(event => fields(event, ["title", "start", "end", "location"]));
  }
  await host.answer("nativeAgent:chat", [{ text: row.draft ? "Draft a reply" : "Explain the implications of these project notes" }]);
  assert.ok(prompt, "real mail context reached the synthetic provider");
  return { messages: prompt.messages.map(message => fields(message, ["from", "subject", "snippet", "date"])), limit };
}

const observation = load("agent-learning", { fs: {}, "./ai-config": {} });
function observationResult(value) {
  return outcome(() => {
    const result = observation.sanitize(value);
    for (const item of result?.items ?? []) fields(item, ["messageId", "accountId", "from", "threadId"]);
    return result;
  });
}

function personaRows(identity, names = ["displayNames", "nicknames", "orgs", "emails"]) {
  fields(identity, ["ownerName"]);
  for (const name of names) identity[name].forEach(row => fields(row, ["id", "value"]));
  return identity;
}

function rewriteResult(row) {
  const result = persona.rewriteIdentityItem(row.identity, row.itemId, row.value);
  if (!result.wrote) {
    assert.equal(result.identity, row.identity);
    return { error: result.error };
  }
  const field = Object.keys(result.identity).find(name => result.identity[name] !== row.identity[name]);
  const index = row.identity[field].findIndex(item => item.id === row.itemId);
  assert.ok(index >= 0);
  return { field, index, row: fields(result.identity[field][index], ["id", "value"]) };
}

function apiHost(consent, fetch) {
  const context = load("ai-context", { "./ai-consent": consent });
  const host = load("openai-client", {
    "./ai-config": configHost({ file: saved }).config,
    "./ai-context": context, "./ai-consent": consent,
  }, { fetch });
  return { host, context };
}

async function clientOptionsResult(row) {
  let captures = 0, forwarded, stamp = row.initialStamp;
  const consent = { getConsent: () => ({
    stamp() { captures++; return stamp; },
    acquire(_cfg, { scope, stamp, background }) {
      forwarded = { scope: typeof scope === "string" ? scope : null, stamp: typeof stamp === "string" ? stamp : null, automatic: background };
      return { check() {}, release() {} };
    },
  }) };
  const { host, context } = apiHost(consent, async () => ({ status: 200, ok: true, json: async () => ({ choices: [] }) }));
  const work = () => host.complete([], row.options);
  const run = () => row.backgroundContext ? context.background(work) : work();
  await (row.operation ? context.operation(() => { stamp = row.secondStamp; return context.operation(run); }) : run());
  return { ...forwarded, captures };
}

async function apiResult(row) {
  const trace = [];
  let checks = 0;
  const consent = { getConsent: () => ({
    acquire() {
      return { check() {
        trace.push("check");
        if (++checks === row.staleAt) throw Object.assign(new Error("Synthetic settings changed"), { code: "ai-consent-required" });
      }, release() {} };
    },
  }) };
  const read = () => {
    trace.push("json");
    if (row.jsonError) throw new Error(row.jsonError);
    return row.payload ?? null;
  };
  const { host } = apiHost(consent, async () => {
    trace.push("fetch");
    if (row.fetchError) throw new Error(row.fetchError);
    return {
      status: row.status,
      ok: row.status >= 200 && row.status < 300,
      json: async () => read(),
      text: async () => {
        trace.push("text");
        if (row.text === undefined) throw new Error("Synthetic unreadable body");
        return row.text;
      },
      body: {
        cancel: async () => {},
        getReader() {
          const bytes = Buffer.from(JSON.stringify(read()));
          let done = false;
          return { async read() { if (done) return { done }; done = true; return { value: bytes }; },
            async cancel() {}, releaseLock() {} };
        },
      },
    };
  });
  let result;
  try { await host.complete([], { detailed: row.detailed, requireComplete: row.requireComplete }); result = true; }
  catch (error) { result = { error: fields(errorOf(error), ["message"]) }; }
  return { result, trace };
}

async function chatgptResult(row) {
  let paused = false;
  const lease = { id: "fixture", token: "synthetic-no-provider-token", signal: new AbortController().signal,
    check() {}, pause() { paused = true; }, release() {} };
  const resource = "https://chatgpt.example.invalid";
  const responses = load("chatgpt-responses", {
    "./chatgpt-errors": { providerError }, "./chatgpt-auth": { RESOURCE: resource },
  }).createResponses({ auth: { lease: async () => lease }, fetcher: async url => {
    if (url === resource + "/models") return Response.json({ models: [{ visibility: "list", slug: "model" }] });
    assert.equal(url, resource + "/responses");
    const headers = {};
    if (row.openaiId !== undefined) headers["openai-request-id"] = row.openaiId;
    if (row.fallbackId !== undefined) headers["x-request-id"] = row.fallbackId;
    if (row.contentType) headers["content-type"] = row.contentType;
    const ok = row.status >= 200 && row.status < 300;
    const body = ok ? row.frames.map(data => `data: ${data}\n\n`).join("") : Object.hasOwn(row, "payload") ? JSON.stringify(row.payload) : "{bad";
    return new Response(row.hasBody === false ? null : body, { status: row.status, headers });
  } });
  try { return { text: await responses.complete([], { model: "model", maxOutputBytes: row.maxBytes }), paused }; }
  catch (error) { return { error: error.status ? diagnostic(error) : errorOf(error), paused }; }
}

async function main() {
  const requests = [], expected = [], names = [];
  const compare = (name, request, value) => { names.push(name); requests.push(request); expected.push(value); };
  const configCase = (op, input) => {
    const row = { op, account, ...input };
    compare(op, row, configResult(row));
  };
  for (const file of [undefined, null, false, [], "bad shape", 5, {},
    { baseUrl: 50, model: [], apiKey: true, authMode: "ChatGPT", chatgptModel: false },
    { baseUrl: " \uFEFFhttps://old.example.invalid/v1 ", model: " old-model ", apiKey: " a ", chatgptModel: " legacy " },
    { ...chat, apiKey: "a🌙漢" }, { ...saved, apiKey: " a🌙xyz " }, { ...saved, apiKey: "\u0085" },
  ]) configCase("loadConfig", { file });
  for (const rawFile of ["{invalid", "", "null", '{"model":"old-model","apiKey":" legacy-key "}']) configCase("loadConfig", { rawFile });
  for (const env of [
    { XAI_API_KEY: " vendor-key " },
    { MORROW_AI_API_KEY: "", XAI_API_KEY: " migration-key " },
    { MORROW_AI_API_KEY: "\uFEFF ", XAI_API_KEY: " ignored-key " },
    { MORROW_AI_API_KEY: " override-key ", MORROW_AI_MODEL: " \u0085 ", MORROW_AI_BASE_URL: " https://override.invalid/v1 " },
  ]) configCase("loadConfig", { file: chat, env });
  for (const input of [undefined, null, 2, [], {},
    { authMode: null }, { authMode: "" }, { authMode: "ChatGPT" }, { authMode: [] },
    { authMode: "chatgpt", chatgptModel: " fixture-new ", apiKey: "" },
    { authMode: "api_key", chatgptModel: "\uFEFF ", apiKey: " " },
    { chatgptModel: {}, model: true, apiKey: 2 },
    { model: [1, null, ["x"]], baseUrl: false },
    { model: {}, baseUrl: 0 },
    { model: 1e21 }, { model: { toString: 5 } },
    { model: " \u3000 " }, { baseUrl: " " }, { baseUrl: "javascript:private" }, { baseUrl: "/" },
  ]) configCase("saveConfig", { file: saved, input, env: { MORROW_AI_API_KEY: " synthetic-env-key " } });
  configCase("saveConfig", { file: { ...chat, baseUrl: "bad url" }, input: { authMode: "api_key", baseUrl: saved.baseUrl } });
  const cfg = configHost({}).config;
  for (const value of [undefined, null, false, 20, [], ["a", "b"], {}, { toString: null }, "",
    "https://example.invalid/v1////", "https://example.invalid/chat/completions/", "/models/", "/models\n", "/chat/completions?x=y",
  ]) compare("URL endings", { op: "urls", value }, outcome(() => ({ completions: cfg.completionsUrl(value), models: cfg.modelsUrl(value) })));

  const consentCase = (name, op, data) => {
    const row = { op, saved, account, ...data };
    compare(name, row, consentResult(row));
  };
  for (const baseUrl of [
    " HTTPS://POLICY.Example.Invalid:443/a/../v1/ ", "https://bücher.invalid:8443/v1",
    "http://127.1:999/v1", "http://[::1]/v1", "http://localhost/v1", "https://localhost./v1",
    "https://policy.invalid/v1?token=do-not-expose-query", "https://do-not-expose-login:secret@policy.invalid/v1",
    "https://policy.invalid/path#fragment", "ftp://policy.invalid/v1", "file:///synthetic", "://nope", "", null,
  ]) consentCase("target URL", "target", { saved: { ...saved, baseUrl } });
  for (const [config, status] of [
    [{ ...saved, apiKey: "", model: "" }, account], [{ ...saved, model: "" }, account],
    [{ ...saved, authMode: "" }, account], [chat, account],
    [null, account], [chat, null],
    [{ ...chat, chatgptModel: "" }, { ...account, pending: true }],
    [{ ...chat, chatgptModel: "" }, { ...account, connected: false }],
    [chat, { ...account, planEnabled: false }], [chat, { ...account, activeId: "missing", connectionRevision: null }],
    [chat, { ...account, accounts: {} }], [chat, { ...account, accounts: [null] }],
  ]) consentCase("target readiness", "target", { saved: config, account: status });

  const fingerprint = configHost({}, () => saved).permission.validate(saved).fingerprint;
  const scopes = { core: 1, timeline: 1, case: 1, background: 1 };
  const grant = { id: "fixture-grant", format: "ai-background-v1", background: true, fingerprint, scopes };
  for (const record of [undefined, "broken record shape", null, {},
    grant, { ...grant, background: 1 }, { ...grant, fingerprint: "other" },
    { ...grant, scopes: { ...scopes, background: "1" } },
    { ...grant, format: "scoped-ai-use-v1", manual: true }, { ...grant, format: "scoped-ai-use-v1" },
  ]) consentCase("saved grant", "snapshot", { record });
  consentCase("failed revoke leaves consent blocked", "snapshot", { record: grant, blocked: true, epoch: 1, legacySaved: null });
  for (const version of [1, 2, 3, 4, 5, "4", null]) {
    const legacy = configHost({}, () => saved).permission.validate(saved, version).fingerprint;
    const record = { id: "legacy", manual: true, background: true, version, fingerprint: legacy };
    consentCase("legacy grant", "snapshot", { record });
    consentCase("legacy grant scope bump", "snapshot", { record, versions: { ...scopes, core: 2 } });
    if (version === 4) {
      consentCase("legacy rechecks the saved target", "snapshot", { record, legacySaved: { ...saved, apiKey: "changed" } });
      consentCase("legacy recheck reports an invalid saved target", "snapshot", { record, legacySaved: null });
      consentCase("legacy scope bump skips the saved-target recheck", "snapshot", { record, versions: { ...scopes, core: 2 }, legacySaved: null });
    }
  }
  for (const versions of [{ ...scopes, timeline: 2 }, { ...scopes, case: 2 }, { ...scopes, background: 2 },
    { ...scopes, core: 2 }, { ...scopes, core: 0 }, { ...scopes, case: "1" }, { ...scopes, extra: 1 }, null]) {
    consentCase("scope versions", "snapshot", { record: grant, versions });
  }
  const stampFor = input => configHost(input, () => input.saved).permission.stamp();
  for (const input of [null, {}, { background: true }, { token: stampFor({ saved }), background: 1 }, { token: stampFor({ saved }), background: true }]) {
    consentCase("grant confirmation", "grant", { input });
  }
  const bad = { ...saved, baseUrl: "https://secret:secret@policy.invalid/v1" };
  for (const [before, after] of [
    [saved, saved], [saved, { ...saved, baseUrl: "https://POLICY.example.invalid:443/v1/" }],
    [saved, { ...saved, baseUrl: "https://policy.example.invalid/v1?new=destination" }],
    [saved, { ...saved, model: "other" }], [bad, saved], [saved, bad], [chat, { ...chat, apiKey: "other" }],
  ]) consentCase("configuration change retires background consent", "configurationChanged", { before, saved: after, record: grant });
  for (const input of [
    {}, { scope: "timeline" }, { scope: "case" }, { scope: "CORE" }, { scope: "unregistered" }, { scope: null }, { scope: {} },
    { background: true }, { background: true, record: grant }, { background: true, record: grant, scope: "timeline", wanted: bad },
    { background: 1, record: grant }, { background: "false" }, { background: [] },
    { background: true, scope: "unknown", wanted: bad }, { scope: "unknown", wanted: bad },
    { saved: { ...saved, apiKey: "" }, background: true, scope: "unknown", wanted: bad },
    { wanted: bad }, { wanted: { ...saved, model: "other" } }, { wanted: { ...saved, apiKey: "other" } },
    { wanted: { ...saved, baseUrl: "https://POLICY.example.invalid:443/v1/" } },
    { stamp: "stale" }, { stamp: undefined }, { aborted: true, wanted: bad }, { aborted: true, current: { saved: bad } },
    { current: { saved: bad } }, { current: { saved: null } }, { current: { saved: { ...saved, model: "other" } } },
    { current: { record: { ...grant, id: "another-record" } }, record: grant },
    { saved: chat, current: { account: { ...account, connectionRevision: 6 } } },
    { saved: chat, late: { account: { ...account, activeId: "another" } } },
    { late: {} }, { late: { aborted: true, saved: bad } }, { late: { saved: { ...saved, apiKey: "replaced" } } },
  ]) {
    const row = { op: "acquire", saved, account, ...input };
    if (!Object.hasOwn(row, "stamp")) row.stamp = stampFor(row);
    compare("admission and recheck", row, acquireResult(row));
  }
  for (const input of [
    {}, { operation: false }, { initialStamp: "" }, { backgroundContext: true, options: { background: false } },
    { options: { background: true, consentScope: "case" } }, { options: { background: "true", consentScope: "" } },
    { options: { consentScope: {}, consentStamp: null } }, { options: { consentStamp: 4, consentScope: "unknown" } },
    { options: { consentStamp: "", consentScope: 0 } }, { options: { consentStamp: "explicit", consentScope: "timeline" } },
  ]) {
    const row = { op: "clientOptions", operation: true, options: {}, initialStamp: "outer", secondStamp: "inner", ...input };
    compare("operation and client options", row, await clientOptionsResult(row));
  }

  const long = n => "x".repeat(n - 1) + "🌙Z";
  const mail = Array.from({ length: 31 }, (_, i) => ({ id: i ? `mail-${i}` : 0, from: " \uFEFF" + long(120),
    subject: i ? true : long(160), snippet: i ? long(280) : " " + long(180), date: long(40), extra: "do not include in prompts" }));
  for (const [mode, sent, inbox, fallback] of [
    ["refresh", mail.slice(0, 8), mail.slice(8, 15), []],
    ["rebuild", mail.slice(0, 16), mail.slice(16), []],
    ["other", [], [], mail.slice(0, 4)],
    [null, [null, { snippet: [1, null, ["漢"]] }, { from: false, subject: 5 }], [], mail],
    ["refresh", [], [], []], ["rebuild", mail, mail, []],
    ["refresh", mail, [{ snippet: { toString: 2 } }], []],
    ["refresh", [], [], [{ snippet: { toString: 2 } }]],
  ]) {
    const row = { op: "profile", mode, sent, inbox, fallback };
    compare("profile context", row, profileResult(row));
  }
  for (const draft of [false, true]) {
    const row = { op: "prompt", value: mail.slice(0, draft ? 4 : 8), draft };
    compare("Agent prompt mail", row, await agentPrompt(row));
  }
  for (const value of [null, {}, [
    null, { end: "end-only" }, { title: long(160), start: long(40), end: " \uFEFF now ", location: ["room", "L"] },
    ...Array.from({ length: 22 }, (_, n) => ({ title: "", start: n + 1, location: long(160) })),
  ]]) {
    const row = { op: "events", value, mail: mail.slice(0, 2) };
    compare("calendar trimming", row, await agentPrompt(row));
  }
  const observationInput = { kind: "action", action: "reply-all", begunAt: "0x10", items: [
    0, null, {}, { messageId: false }, { messageId: " " }, { messageId: " " + long(120), accountId: 7, from: long(200), threadId: ["topic", 2] },
    ...mail.map(row => ({ messageId: row.id })), ...mail.map(row => ({ messageId: row.id, accountId: "extra" })),
  ] };
  for (const value of [null, [], 2, observationInput, { ...observationInput, automatic: true },
    { ...observationInput, source: ["learned"] }, { ...observationInput, action: "mark-read" },
    ...[undefined, null, false, [], "0b11", "0x", "\uFEFF", "NaN", "Infinity", {}, { toString: false }]
      .map(begunAt => ({ ...observationInput, begunAt })),
  ]) compare("reply observation", { op: "observation", value }, observationResult(value));

  const facts = [" ＡＴ＆Ｔ ", "at and t", "Orange Lemon Blue Navy Red", "Orange Lemon Red Navy Blue", false,
    "Alpha Beta Gamma Delta", "Alpha Beta Gamma Delta Plus", "short", "short of house",
    { value: "  漢字🌙 " }, { value: null }, [], {}, true, 50, " ! "];
  for (const [op, normalize] of [["writing", persona.normalizeWriting], ["quotes", persona.normalizeQuotes]]) {
    for (const value of [null, {}, facts, [long(200), long(200) + "more", " ! ", " ? ", "\u3000", "\u0085a"], [{ value: { toString: false }, toString: false }]]) {
      compare("persona text", { op, value }, outcome(() => normalize(value).map(units)));
    }
  }
  const sections = [
    null, { id: " communication-style ", title: long(80), rows: [
      null, { label: " Tone ", text: " Ｆｏｒｍａｌ  " }, { label: "Tone", value: "formal" },
      { id: long(80), label: long(80), value: long(400) },
      ...Array.from({ length: 55 }, (_, n) => n < 48 ? { label: n, value: ` \uFEFF 🗂  ${n} ` } : { value: "past scan cap" }),
    ] },
    { id: "custom", title: "Older" }, { id: "custom", title: "Newest" }, { id: long(40), title: "Oversized ID" },
    { id: 4, title: true, rows: [{ label: [], value: {}, text: "not used" }] }, { id: "extra" }, { id: "past cap" },
  ];
  for (const value of [null, {}, sections, [{ id: "work-patterns", rows: [...Array(48).fill(null), { value: "late" }] }],
    [{ id: "work-patterns", rows: [{ label: { toString: 42 } }] }],
  ]) compare("persona sections", { op: "sections", value }, outcome(() => persona.normalizeSections(value).map(section => {
    section.rows.forEach(row => fields(row, ["id", "label", "value"]));
    return fields(section, ["id", "title"]);
  })));
  for (const value of [undefined, null, " hi. ", "F.W.D", "Åß", "𐐀𐐁", "𐐀𐐁𐐂", "\u0085hey", "阿 明", "阿明同學", "a😀", ["mr"], { toString: 2 }]) {
    compare("weak nicknames", { op: "weakNickname", value }, outcome(() => persona.isWeakNickname(value)));
  }
  const identity = { ownerName: "Prior", displayNames: [{ id: "identity:displayNames:old", value: "Old" }],
    nicknames: [{ id: "identity:nicknames:alpha", value: "Alpha" }, { id: "identity:nicknames:beta", value: "Beta" }],
    orgs: [], emails: [{ address: "prior@example.invalid", accountId: "prior", kind: "primary" }],
  };
  const model = { ownerName: "Top", identity: { ownerName: " " + long(80), displayNames: facts,
    nicknames: ["Hey!", "𐐀𐐁", "𐐀𐐁𐐂", "阿明同學", true, { value: "Alpha" }, "ALPHA", { value: "Alpha Two" }, "🌙🌙🌙"],
    orgs: [long(80), "\uFEFF Org ", "ORG"], emails: [{ address: "fabricated@example.invalid" }] } };
  const emails = [
    { address: "Fixture <SAME@example.invalid>", kind: "alias", accountId: "early" },
    { address: "valid@example.invalid", kind: "sendAs", accountId: "second" },
    { address: "same@example.invalid", kind: "primary", accountId: "winning" },
    { address: "same@example.invalid", kind: "primary", accountId: "losing" },
    { address: "a@example.invalid\nignored" }, { address: "bad" }, { address: "尾@例.測試" },
  ];
  for (const [prior, value, rows] of [[{ identity }, model, emails], [{ identity }, model, []], [{ identity }, model, null],
    [{ ownerName: " Prior ", identity }, { identity: { ownerName: "Ignored", displayNames: [] } }, null],
    [null, null, {}], [{ identity }, { ...model, identity: { ...model.identity, ownerName: "" } }, emails],
  ]) compare("persona identity", { op: "identity", prior, value, emails: rows },
    outcome(() => personaRows(persona.mergeIdentity(prior, value, rows))));
  for (const [itemId, value] of [["identity:nicknames:alpha", "Alpha"], ["identity:nicknames:alpha", "Beta"],
    ["identity:nicknames:alpha", "Fwd!"], ["identity:nicknames:alpha", "🌙"], ["identity:nicknames:absent", "New"],
    ["identity:displayNames:old", long(80)], ["identity:emails:prior@example.invalid", "New"], [null, 7], [[], "new"],
  ]) {
    const row = { op: "rewrite", identity, itemId, value };
    compare("persona rewrite", row, outcome(() => rewriteResult(row)));
  }

  for (const value of [undefined, null, "daily", "weekly", "manual", "Daily", " daily ", "toString", true, 1, []]) {
    for (const loose of [false, true]) compare("refresh cadence", { op: "cadence", value, loose }, outcome(() => refresh.cadence(value, loose)));
  }
  for (const [store, value] of [
    [{}, undefined], [null, "manual"], [null, "daily"], [undefined, "daily"], [{}, null], [false, "weekly"],
    [{ generated: { updatedAt: "2026-12-05T10:00:00+08:00" }, refreshAttemptAt: "2026-12-05T02:00:01Z" }, "daily"],
    [{ generated: { updatedAt: "1969-12-25T00:00:00Z" }, refreshAttemptAt: "bad date" }, "weekly"],
    [{ generated: { updatedAt: "+275760-09-13T00:00:00.000Z" }, refreshAttemptAt: "2030-01-01" }, "daily"],
    [{ generated: { updatedAt: "-271821-04-20T00:00:00.000Z" }, refreshAttemptAt: false }, "daily"],
    [{ generated: { updatedAt: 0 }, refreshAttemptAt: "2026-02-30" }, "weekly"],
    [{ generated: { updatedAt: "2026-01-01 05:00:00" }, refreshAttemptAt: "1" }, "daily"],
    [{ generated: { updatedAt: "2026-12-06T10:00:00+08:00" }, refreshAttemptAt: "2026-12-05T02:00:01Z" }, "daily"],
  ]) {
    const parsed = Object.fromEntries([store?.generated?.updatedAt, store?.refreshAttemptAt]
      .filter(date => typeof date === "string").map(date => [date, Date.parse(date)]));
    compare("refresh cooldown", { op: "cooldown", store, value, parsed }, outcome(() => refresh.nextDueAt(store, value)));
  }

  const quota = "subscription_sharing_usage_limit_exceeded";
  const privateText = "synthetic-provider-text-do-not-echo";
  const errorPayloads = [
    undefined, null, false, 7, ["x", "y"], quota, { error: quota }, { code: quota, param: "model" },
    { error: { code: quota, param: "endpoint", message: privateText }, code: "top-level" },
    { error: { message: privateText }, code: quota }, { error: false, code: quota }, { error: [], code: quota },
    { error: { code: quota.toUpperCase(), param: "bad param", message: privateText } },
    ...["subscription_sharing_usage_unavailable", "subscription_sharing_user_unavailable",
      "subscription_sharing_user_not_eligible", "subscription_sharing_unsupported_capability",
      "subscription_sharing_route_not_supported", "subscription_sharing_invalid_user",
      "chatpass_v2_scope_not_authorized", "chatpass_v2_invalid_authorization_context"].map(code => ({ error: { code } })),
    ...["toString", "constructor", "__proto__", "x.y-z_2", "a".repeat(100), "a".repeat(101), "word\n", "π", 5]
      .map(code => ({ error: { code, param: "safe_param", message: privateText } })),
    { b: "ignore", 100: "ignore", 2: "ignore", "02": "ignore", "4294967295": "ignore",
      "bad field": privateText, ...Object.fromEntries(Array.from({ length: 22 }, (_, i) => [`extra_${i}`, privateText])) },
  ];
  for (const [i, payload] of errorPayloads.entries()) {
    for (const status of [undefined, 0, 200, 401, 403, 429, 500, 503]) {
      const requestId = i % 2 ? "safe.request-id_01" : "invalid request";
      const error = providerError(payload, status, requestId);
      assert.equal(error.message.includes(privateText), false);
      compare("provider diagnostics", { op: "providerError", payload, status, requestId }, { error: diagnostic(error), paused: error.code === quota });
    }
  }
  const complete = { type: "response.completed", response: { status: "completed" } };
  const delta = { type: "response.output_text.delta", delta: "漢🌙" };
  for (const input of [
    { status: 503, payload: { error: quota }, openaiId: "openai", fallbackId: "fallback" },
    { status: 429, payload: { error: { code: "other", message: privateText } }, openaiId: "unsafe id", fallbackId: "fallback" },
    { status: 401, fallbackId: "fixture-fallback" },
    { contentType: "application/json" }, { hasBody: false },
    { events: [delta, { type: "response.failed", code: quota, response: { error: { code: "nested", message: privateText } } }, complete] },
    { events: [{ type: "response.failed", response: "", error: quota }] },
    { events: [{ type: "error", code: quota, response: { error: "" } }] },
    { events: [{ type: "error", code: quota, param: "model", message: privateText }] },
    { events: [{ type: "response.incomplete", response: { error: quota } }] },
    { events: [{ type: "response.refusal.delta", delta: privateText }] },
    { events: [{ ...complete, response: { status: "failed", error: quota } }] },
    { events: [delta, complete, { type: "error", code: quota }] },
    { events: [delta, complete], maxBytes: 7 }, { events: [delta, complete], maxBytes: 6 },
    { events: [delta, delta, complete], maxBytes: 13 }, { events: [delta, complete], maxBytes: 0 },
    { events: [delta] }, { frames: ["[DONE]"] }, { frames: ["{broken", JSON.stringify(complete)] },
    { events: [null] }, { events: [true, { type: "response.output_text.delta", delta: 123 }, complete] },
  ]) {
    const { events = [complete], ...options } = input;
    const row = { op: "chatgpt", status: 200, contentType: "text/event-stream", frames: events.map(event => JSON.stringify(event)), ...options };
    const result = await chatgptResult(row);
    assert.equal(JSON.stringify(result).includes(privateText), false);
    compare("ChatGPT response classification", row, result);
  }

  for (const input of [
    {}, { requireComplete: true, payload: { choices: [{ finish_reason: "length" }] } },
    { requireComplete: true, payload: { choices: { 0: { finish_reason: "content_filter" } } } },
    { requireComplete: true, payload: { choices: [{ finish_reason: false }] } },
    { detailed: true, payload: null }, { requireComplete: true, detailed: true, payload: { choices: [{ finish_reason: "length" }] } },
    { status: 418 }, { status: 429, text: " \uFEFF  Too\r\n many\u3000 requests " },
    { status: 404, text: "\u0085" + long(280) }, { status: 500, text: "  " }, { status: 429, text: privateText, detailed: true },
    { status: 500, staleAt: 3, detailed: true, jsonError: "Synthetic parsing failure" },
    { fetchError: "Synthetic transport failure", staleAt: 3 },
    { jsonError: "Synthetic parsing failure", staleAt: 4 }, { jsonError: "Synthetic decoding failure", detailed: true },
    ...[1, 2, 3, 4, 5].map(staleAt => ({ staleAt })),
    { staleAt: 4, requireComplete: true, payload: { choices: [{ finish_reason: "length" }] } },
    { staleAt: 5, requireComplete: true, payload: { choices: [{ finish_reason: "length" }] } },
  ]) {
    const row = { op: "api", status: 200, payload: { choices: [{ message: { content: "synthetic" }, finish_reason: "stop" }] }, ...input };
    compare("API response and recheck precedence", row, await apiResult(row));
  }
  const manifest = path.join(root, "rust/agent-policy/Cargo.toml");
  const args = ["run", "--locked", "--quiet", "--manifest-path", manifest, "--example", "parity"];
  const options = { input: JSON.stringify(requests), encoding: "utf8", maxBuffer: 16 * 1024 * 1024, timeout: 120_000 };
  let rust = spawnSync(process.env.CARGO || "cargo", [...args, "--offline"], options);
  if (/using offline mode|attempting to make an HTTP request, but --offline/.test(rust.stderr ?? "")) {
    rust = spawnSync(process.env.CARGO || "cargo", args, options);
  }
  if (rust.error) throw rust.error;
  assert.equal(rust.status, 0, rust.stderr);
  const actual = JSON.parse(rust.stdout);
  assert.equal(actual.length, expected.length);
  for (const [index, value] of expected.entries()) assert.deepEqual(actual[index], JSON.parse(JSON.stringify(value)), `${names[index]} (fixture ${index + 1})`);

  verifyAiSetupPreloadContracts();
  await verifyNodeLoopbackConsentParity();
  verifyRustIpcSpoke(manifest);
  console.log(`Matched ${expected.length} synthetic Node/Rust agent-policy fixtures, 15 aiSetup contracts, and 16 IPC spoke channels.`);
}

function verifyAiSetupPreloadContracts() {
  const expectedMethods = [
    ["get", "host:aiGetConfig"],
    ["save", "host:aiSaveConfig"],
    ["test", "host:aiTest"],
    ["listModels", "host:aiListModels"],
    ["consentStatus", "host:aiConsentStatus"],
    ["consentGrant", "host:aiConsentGrant"],
    ["consentRevoke", "host:aiConsentRevoke"],
    ["chatgptStatus", "host:chatgptStatus"],
    ["chatgptStart", "host:chatgptStart"],
    ["chatgptCallback", "host:chatgptCallback"],
    ["chatgptCancel", "host:chatgptCancel"],
    ["chatgptSignOut", "host:chatgptSignOut"],
    ["chatgptSelect", "host:chatgptSelect"],
    ["chatgptPreferences", "host:chatgptPreferences"],
    ["chatgptResumeUsage", "host:chatgptResumeUsage"],
  ];
  for (const rel of ["host/setup-preload.js", "rust/desktop-macos/src/preload.js", "rust/desktop-windows/src/preload.js"]) {
    const text = fs.readFileSync(path.join(root, rel), "utf8");
    for (const [method, channel] of expectedMethods) {
      assert.ok(text.includes(method) && text.includes(channel), `Missing aiSetup mapping ${method} -> ${channel} in ${rel}`);
    }
  }
}

async function verifyNodeLoopbackConsentParity() {
  const http = require("node:http");
  const server = http.createServer((req, res) => {
    let body = "";
    req.on("data", chunk => { body += chunk; });
    req.on("end", () => {
      if (req.headers.authorization !== "Bearer sk-node-loopback-9999") {
        res.writeHead(401, { "content-type": "application/json" }).end(JSON.stringify({ error: { message: "bad auth" } }));
        return;
      }
      if (req.url === "/v1/models") {
        res.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify({ data: [{ id: "mock-gpt-mini" }] }));
        return;
      }
      if (req.url === "/v1/chat/completions") {
        const content = body.includes("Suggest three short reply prompts")
          ? JSON.stringify({ suggestions: ["Confirm schedule", "Ask for details", "Thanks, received"] })
          : "Hello from Node loopback endpoint.";
        res.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify({ choices: [{ message: { content }, finish_reason: "stop" }] }));
        return;
      }
      res.writeHead(404).end();
    });
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  try {
    const baseUrl = `http://127.0.0.1:${server.address().port}/v1`;
    const host = configHost({
      file: { authMode: "api_key", baseUrl, model: "mock-gpt-mini", apiKey: "sk-node-loopback-9999" },
      account,
    });
    const statusBefore = host.permission.status();
    assert.equal(statusBefore.ready, true);
    assert.equal(statusBefore.local, true);
    assert.equal(statusBefore.background, false);
    const cfg = host.config.loadConfig();
    assert.throws(() => host.permission.acquire(cfg, { background: true, stamp: statusBefore.token }), /Background AI is off/);
    const granted = host.permission.grant({ token: statusBefore.token, background: true });
    assert.equal(granted.background, true);
    const lease = host.permission.acquire(cfg, { background: true, stamp: granted.token });
    lease.release();
    const client = load("openai-client", { "./ai-config": host.config }, { fetch });
    const models = await client.listModels({});
    assert.equal(models.ok, true);
    assert.deepEqual(Array.from(models.models), ["mock-gpt-mini"]);
  } finally {
    await new Promise(resolve => server.close(resolve));
  }
}

function verifyRustIpcSpoke(manifest) {
  const cargo = process.env.CARGO || "cargo";
  const targetDir = path.join(root, "rust/agent-policy/target");
  const testRes = spawnSync(cargo, ["test", "--offline", "--locked", "--manifest-path", manifest, "--target-dir", targetDir], { encoding: "utf8", timeout: 120_000 });
  assert.equal(testRes.status, 0, testRes.stdout + testRes.stderr);
  const clippyRes = spawnSync(cargo, ["clippy", "--offline", "--locked", "--manifest-path", manifest, "--target-dir", targetDir, "--all-targets", "--", "-D", "warnings"], { encoding: "utf8", timeout: 120_000 });
  assert.equal(clippyRes.status, 0, clippyRes.stdout + clippyRes.stderr);
  const runtimeCheck = spawnSync(cargo, ["check", "--offline", "--locked", "--manifest-path", path.join(root, "rust/desktop-runtime/Cargo.toml"), "--target-dir", targetDir], { encoding: "utf8", timeout: 120_000 });
  assert.equal(runtimeCheck.status, 0, runtimeCheck.stdout + runtimeCheck.stderr);
}

main().catch(error => { console.error(error); process.exitCode = 1; });
