'use strict';

const assert = require('node:assert/strict');
const { spawn, spawnSync } = require('node:child_process');
const fs = require('node:fs');
const httpLib = require('node:http');
const Module = require('node:module');
const path = require('node:path');
const gmail = require('../host/mail/gmail-error');
const pace = require('../host/mail/gmail-pace');
const { isGmail } = require('../host/mail/gmail-policy');
const checkpoint = require('../host/mail/checkpoint-policy');
const { errorJson } = require('../host/mail/provider-error-body');
const http = require('../host/mail/provider-http');
const { createStore, accountKey } = require('../host/mail/imap-dispositions');
const { fromFlags } = require('../host/mail/reply-forward-state');
const { persistentSelection } = require('../host/mail/copy-imap-selection');
const { dateBounds } = require('../host/mail/search-date-range');

function requireInternals(filename, names) {
  const resolved = require.resolve(filename);
  const oracle = new Module(resolved, module);
  oracle.filename = resolved;
  oracle.paths = module.paths;
  oracle._compile(fs.readFileSync(resolved, 'utf8') + `\nObject.assign(module.exports, { ${names} });\n`, resolved);
  return oracle.exports;
}
const remote = requireInternals('../host/mail/remote', 'throwRate, classifyImapSearchError');
const cases = [];
function add(label, entry, expected) {
  cases.push({ label, entry, expected });
}
function fakeResponse(body, status = 403, retry = {}) {
  let cancelled = 0;
  const response = {
    status, ok: false,
    retryAfterMs: retry.explicitMs,
    retryAfter: retry.fallback,
    headers: { get: key => key === 'content-length' ? body.length : retry.header },
  };
  if (body.mode === 'provider-text') {
    response.text = async () => body.chunks[0] == null ? null : Buffer.from(body.chunks[0]).toString('utf8');
  } else {
    let index = 0;
    response.body = { getReader: () => ({
      async read() {
        if (index === body.chunks.length) return { done: true };
        const bytes = body.chunks[index++];
        return { done: false, value: bytes == null ? 'not bytes' : Uint8Array.from(bytes) };
      },
      async cancel() { cancelled++; },
      releaseLock() {},
    }) };
    response.text = () => assert.fail('stream must have no text fallback');
  }
  return { response, cancelled: () => cancelled };
}

const bytes = text => [...Buffer.from(text)];
const payload = (detail, mode = 'gmail-stream') => ({ mode, chunks: [bytes(JSON.stringify({ error: detail }))] });
const signal = body => body.aborted ? AbortSignal.abort() : undefined;
const nowMs = Date.parse('2026-01-01T00:00:00Z');

async function bodyCases() {
  for (const [label, input] of [
    ['empty body', { chunks: [] }],
    ['JSON null', { chunks: [bytes('null')] }],
    ['JSON primitive', { chunks: [bytes('false')] }],
    ['broken JSON', { chunks: [bytes('{"a":')] }],
    ['byte splitting UTF-8', { chunks: [bytes('{"text":"').concat(0xe7), [0x95, 0x8c], bytes('"}')] }],
    ['invalid UTF-8 replacement', { chunks: [bytes('["').concat(0xff), bytes('"]')] }],
    ['exact byte limit', { chunks: [bytes('"' + 'x'.repeat(16382) + '"')] }],
    ['byte limit across parts', { chunks: [bytes('"' + 'x'.repeat(16382) + '"'), [0x20]] }],
    ['declared byte limit', { length: 16385, chunks: [bytes('{}')] }],
    ['declared exact limit', { length: 16384, chunks: [bytes('{}')] }],
    ['zero-length stream chunk', { chunks: [[], bytes('{}')] }],
    ['invalid stream chunk', { chunks: [null, bytes('{}')] }],
    ['already aborted', { aborted: true, chunks: [bytes('{}')] }],
    ['text fixture', { mode: 'provider-text', chunks: [bytes('{"hello":"世界"}')] }],
    ['text fixture oversize', { mode: 'provider-text', chunks: [bytes('"' + '界'.repeat(5461) + '"')] }],
    ['non-string fallback', { mode: 'provider-text', chunks: [null] }],
  ]) {
    const body = { mode: 'provider-stream', ...input };
    const stub = fakeResponse(body);
    add(label, { kind: 'body', body }, await errorJson(stub.response, signal(body)));
    if (body.mode === 'provider-stream' && !body.aborted && !(body.length > 16384)) assert.equal(stub.cancelled(), 1, label);
  }

  const reason = value => ({ reason: value });
  const info = (value, extra) => ({
    '@type': 'type.googleapis.com/google.rpc.ErrorInfo', domain: 'googleapis.com', reason: value, ...extra,
  });
  const quotaDetail = { errors: [reason('rateLimitExceeded')] };
  for (const [label, detail, status = 403, operation = 'messages.get', method = 'GET', bodyOptions = {}] of [
    ['duplicate agreeing quota', { ...quotaDetail, details: [info('rateLimitExceeded')] }],
    ['different agreeing quota reasons', { ...quotaDetail, details: [info('RESOURCE_QUOTA_EXCEEDED')] }],
    ['conflicting categories win over status hint', { ...quotaDetail, status: 'RESOURCE_EXHAUSTED', details: [info('ACCESS_TOKEN_SCOPE_INSUFFICIENT')] }],
    ['unknown recognized reason plus permission', { errors: [reason('forbidden'), reason('insufficientPermissions')] }],
    ['resource exhaustion fallback', { status: 'RESOURCE_EXHAUSTED', errors: [reason('forbidden')] }],
    ['permission status alone', { status: 'PERMISSION_DENIED' }],
    ['recognized permission', { details: [info('ACCESS_TOKEN_SCOPE_INSUFFICIENT')] }],
    ['forged details domain', { details: [info('ACCESS_TOKEN_SCOPE_INSUFFICIENT', { domain: 'evil.test' })] }],
    ['forged details type', { details: [info('ACCESS_TOKEN_SCOPE_INSUFFICIENT', { '@type': '' })] }],
    ['disabled Gmail API', { errors: [reason('accessNotConfigured')] }],
    ['domain policy', { errors: [reason('domainPolicy')] }],
    ['401 overrides diagnostics', quotaDetail, 401],
    ['429 overrides diagnostics', { errors: [reason('insufficientPermissions')] }, 429],
    ['408 write may be issued', {}, 408, 'messages.send', 'POST'],
    ['500 write with unknown operation', quotaDetail, 500, 'messages.send\nsecret', 'POST'],
    ['nonerror status normalized', quotaDetail, 200],
    ['invalid detail shape', [quotaDetail]],
    ['hostile provider strings', { status: 'secret\r\n', errors: [null, reason(['authError']), reason('rateLimitExceeded\0')], message: 'secret\r\nhttps://fake.test/' }],
    ['Gmail rejects empty chunk', quotaDetail, 403, 'messages.get', 'GET', { empty: true }],
    ['Gmail rejects oversized body', { ...quotaDetail, message: 'x'.repeat(16384) }],
    ['Gmail rejects fallback', quotaDetail, 403, 'messages.get', 'GET', { mode: 'provider-text' }],
    ['Gmail rejects aborted body', quotaDetail, 403, 'messages.get', 'GET', { aborted: true }],
  ]) {
    const body = { ...payload(detail), ...bodyOptions };
    if (body.empty) body.chunks.unshift([]);
    if (body.mode === 'provider-text') body.chunks = [];
    const retry = { header: '0.125', nowMs };
    const stub = fakeResponse(body, status, retry);
    const error = await gmail.gmailError(stub.response, operation, { method, signal: signal(body) });
    const message = error.message;
    error.message = 'added private host context';
    assert.equal(gmail.diagnosticMessage(error), message, label);
    add(label, { kind: 'gmail', body, status, operation, method, retry }, { ...error, message });
  }
}

async function httpCases() {
  const calendar = 'https://www.googleapis.com/calendar/v3/calendars';
  const graph = 'https://graph.microsoft.com/v1.0/me/messages';
  for (const [label, status, url, detail, method = 'GET', header] of [
    ['Calendar quota', 403, calendar, { errors: [{ reason: 'rateLimitExceeded' }, { reason: 'quotaExceeded' }] }],
    ['Calendar duplicate permission', 403, calendar, { errors: Array(2).fill({ reason: 'insufficientPermissions' }) }],
    ['Calendar conflicting evidence', 403, calendar, { errors: [{ reason: 'rateLimitExceeded' }, { reason: 'insufficientPermissions' }] }],
    ['Calendar malformed evidence', 403, calendar, { errors: [{ reason: 'quotaExceeded' }, null] }],
    ['Calendar empty evidence', 403, calendar, { errors: [] }],
    ['Graph quota defaults', 429, graph, {}],
    ['Graph honors Retry-After', 429, graph, {}, 'POST', '1.125'],
    ['Graph query code', 400, graph, { code: 'InefficientFilter', message: 'secret' }],
    ['Graph query text', 400, graph, { message: 'SERVER DOES NOT SUPPORT THIS' }],
    ['Graph query matches across fields', 400, graph, { code: 'too', message: 'complex' }],
    ['Graph query from an array', 400, graph, { code: ['ErrorInvalidUrl'] }],
    ['Graph lookalike origin', 400, 'https://graph.microsoft.com.example/', { message: 'unsupported' }],
    ['Graph marker requires HTTP 400', 403, graph, { message: 'unsupported', errors: [{ reason: 'quotaExceeded' }] }],
    ['provider unauthorized', 401, graph, {}],
    ['provider uncertain write', 500, graph, {}, 'PUT'],
  ]) {
    const body = payload(detail, 'provider-stream');
    const retry = { header, nowMs };
    const { response } = fakeResponse(body, status, retry);
    let paused;
    const supplier = Object.assign(async () => 'synthetic', { rateLimited: delay => { paused = delay; } });
    const error = await http.apiJson(url, supplier, { method, fetchImpl: async () => response }).catch(error => error);
    assert.equal(paused, method === 'GET' ? error.retryAfterMs : undefined, label);
    add(label, { kind: 'http', status, url, method, body, retry }, { ...error, message: error.message });
  }

  for (const retry of [
    {}, { explicitMs: 800, header: '9' }, { explicitMs: 9e6 }, { explicitMs: -1, header: '2' },
    { header: '' , fallback: '0' }, { header: '\uFEFF0.0015\u00A0' }, { header: ' ', fallback: '20' },
    { header: '9'.repeat(400) }, { header: '١٢' }, { header: 'NaN\r\nsecret' },
    { header: 'Thu, 01 Jan 2026 00:00:03 GMT' }, { header: 'Wed, 31 Dec 2025 23:59:59 GMT' },
    { header: 'Thu, 01 Jan 2026 01:00:03 GMT' }, { header: '2026-01-01T03:00:00.125+03:00' },
  ]) {
    const original = Date.now;
    try {
      Date.now = () => nowMs;
      const { response } = fakeResponse({ chunks: [] }, 429, retry);
      add(`retry ${JSON.stringify(retry).slice(0, 100)}`, { kind: 'retry', retry: { nowMs, ...retry } }, http.retryAfterMs(response));
    } finally {
      Date.now = original;
    }
  }
  for (const [strikes, hint] of [[-1, null], [1, -1], [2, 50], [3, 1], [3.9, 140000], [4, 1234567], [999, null]]) {
    add(`quota ${strikes}/${hint}`, { kind: 'quota', strikes, hint }, http.quotaPauseMs(strikes, hint));
  }
}

function localPolicies() {
  for (const [profile, host, alias] of [['', '', ''], ['Gmail', '', ''], ['', '', 'IMAP.GOOGLEMAIL.COM'], ['', 'other', 'imap.gmail.com'], [' gmail', 'imap.gmail.com ', '']]) {
    add('Gmail account policy', { kind: 'gmail-policy', profile, host, alias }, isGmail({ profile, imap_host: host, imapHost: alias }));
  }
  for (const operation of ['messages.get', 'drafts.get', 'attachments.get', 'messages.list', 'drafts.list', 'history.list', 'threads.get', 'threads.list', 'profile.get', 'labels.get', 'labels.list', 'unknown']) {
    for (const format of [null, '', 'full', 'html', 'raw', 'minimal', 'Full']) {
      add(`pace cost ${operation}/${format}`, { kind: 'units', operation, format }, pace.readUnits(operation, { format }));
    }
  }
  for (const rate of [0, -2, 4500, 6000, 1234.5]) {
    const reservations = [[-5, 1], [0, 2], [0, 0], [1, 0.1], [-2, -1], [250, 20], [1300, 60]];
    let now;
    const reserve = pace.createReadPacer({ now: () => now, unitsPerMin: rate });
    add(`pace burst ${rate}`, { kind: 'pace', rate, reservations },
      reservations.map(([timestamp, units]) => { now = timestamp; return [pace.gapMs(units, rate), reserve(units)]; }));
  }
  const mib = 1048576;
  for (const input of [
    {}, { databaseBytes: 256 * mib }, { pending: true }, { pending: true, startup: true },
    { journalBytes: 8 * mib - 1 }, { journalBytes: 8 * mib, sinceCheckpointMs: 10 },
    { startup: true, journalBytes: 32 * mib - 1 }, { startup: true, journalBytes: 32 * mib },
    { journalBytes: 256 * mib, checkpointMs: 60000, startup: true },
    { databaseBytes: 16 * 1024 * mib, journalBytes: 1024 * mib - 1, startup: true },
    { databaseBytes: 16 * 1024 * mib, journalBytes: 1024 * mib, startup: true },
    { transactions: 255 }, { transactions: 256 }, { transactions: 4096, startup: true },
    { transactions: 1, ageMs: 3599999, checkpointMs: 90000 },
    { transactions: 20, checkpointMs: 450000, sinceCheckpointMs: 310000 },
    { transactions: 20, ageMs: 3600000 },
  ]) add(`checkpoint ${JSON.stringify(input)}`, { kind: 'checkpoint', input }, checkpoint.checkpointDelay(input));
  for (const [database, available] of [[0, null], [0, -1], [0, 0], [mib, 65 * mib], [mib, 65 * mib - 1],
    [2048 * mib + 1, 2147483648 + 1 + Math.ceil((2048 * mib + 1) / 20)], [20 * 1024 * mib, 20992 * mib]]) {
    add(`headroom ${database}/${available}`, { kind: 'headroom', database, available }, checkpoint.checkpointHeadroom(database, available));
  }
  for (const low of [false, true]) for (const failures of [-1, 0, 1, 2, 2.5, 4, 5, 100]) {
    add(`checkpoint retry ${failures}/${low}`, { kind: 'checkpoint-retry', failures, low }, checkpoint.checkpointRetry(failures, low));
  }
}
// Observe real Gmail session checkpoints with an isolated state store and no provider traffic.
async function compareSync(compare) {
  const db = require("../host/mail/db");
  const { createSession } = require("../host/mail/gmail-session");
  const account = { id: "fixture", profile: "gmail", auth_kind: "oauth2", mail_transport: "gmail_api", gmail_generation: 1 };
  let saved;
  let rejectCommit;
  const stub = {
    accountById: () => account,
    folderByPath: () => ({ provider_id: "INBOX" }),
    gmailSyncState: (_account, _path, state) => {
      if (rejectCommit && state?.pending?.offset === 1) throw new Error("fixture write failed");
      if (state) saved = structuredClone(state);
      return structuredClone(saved);
    },
    gmailMap: () => null,
    gmailVerifyPage: () => [{ uid: 1, gmail_id: "cache" }],
    pruneGmailCopies: () => {},
    transaction: fn => fn(),
  };
  const original = Object.fromEntries(Object.keys(stub).map(key => [key, db[key]]));
  Object.assign(db, stub);
  try {
    for (const [label, page, nextPageToken, pageHistoryId, fail] of [
      ["history after failed offset save", "history", "", "101", true],
      ["history with continuation", "history", "next", "101", false],
      ["history final commit", "history", "", "101", false],
      ["history final page lacks new ID", "history", "", "", false],
      ["bootstrap with continuation", "bootstrap", "next", "", false],
      ["bootstrap final commit", "bootstrap", "", "", false],
    ]) {
      rejectCommit = fail;
      saved = {
        horizonDays: null, historyId: "100", complete: page === "history",
        pending: { kind: page, ids: ["missing"], offset: 0, nextPageToken, historyId: pageHistoryId },
      };
      const session = createSession(account, null, { api: {
        getMessage: async () => { throw Object.assign(new Error("fixture missing"), { status: 404 }); },
      } });
      const run = session.sync("INBOX");
      if (fail) await assert.rejects(run, /fixture write failed/);
      else await run;
      const expected = saved.pending ? null : page === "history"
        ? { pageToken: saved.historyPageToken, historyId: saved.historyId }
        : { pageToken: saved.pageToken, complete: saved.complete };
      compare(label, { kind: "sync-page", history: page === "history", committed: saved.pending?.offset ?? 1,
        total: 1, nextPageToken, priorHistoryId: "100", pageHistoryId }, expected);
    }

    rejectCommit = false;
    for (const [label, stored, horizonDays, expired] of [
      ["no recorded horizon", {}, null, false],
      ["same unlimited horizon", { horizonDays: null }, null, false],
      ["horizon change", { horizonDays: 30 }, 15, false],
      ["expired history", { horizonDays: null }, null, true],
    ]) {
      saved = { historyId: "100", complete: true, ...stored };
      const session = createSession(account, null, { api: {
        history: async () => {
          if (expired) throw Object.assign(new Error("fixture expired"), { code: "history_expired" });
          return { history: [], historyId: "101" };
        },
        profile: async () => ({ historyId: "200" }),
        listMessages: async () => ({ messages: [], nextPageToken: "next" }),
      } });
      await session.sync("INBOX", { horizonDays, shouldYield: () => true });
      compare(label, { kind: "sync-rebootstrap", stored, horizonDays, expired }, saved.historyId === "200");
    }
  } finally { Object.assign(db, original); }
}

async function imapCases() {
  for (const [evidence, secret = '', yahoo = false] of [
    [{}], [{ message: 'throttled', responseStatus: 'NO', responseText: 'Unknown Mailbox' }],
    [{ message: 'mailbox does not exist and search unsupported', responseStatus: 'BAD' }],
    [{ responseText: 'NONEXISTENT' }], [{ response: 'TRYCREATE' }], [{ responseStatus: 'BAD' }],
    [{ responseStatus: 'no', code: 'original' }], [{ message: 'Unknown command' }],
    [{ responseCode: 'OVerQuota' }], [{ serverResponseCode: 'NO', responseCode: 'LIMIT' }],
    [{ message: 'x429y' }], [{ message: '界429界' }], [{ message: 'rate🔥limit' }],
    [{ message: 'rate\nlimit' }], [{ message: 'rate界limit' }], [{ code: 'rate_limit' }],
    [{ gmailDiagnostic: { category: 'unknown' }, status: 429, message: 'rate limit' }],
    [{ gmailDiagnostic: { category: 'quota' } }], [{ gmailDiagnostic: [], responseCode: 'LIMIT' }],
    [{ message: 'LOGIN failed and timeout' }, '', true], [{ authenticationFailed: true, message: 'test' }],
    [{ message: 'getaddrinfo certificate' }], [{ responseText: 'self signed certificate' }],
    [{ message: 'Greeting timed out' }], [{ message: 'connect ETIMEDOUT 192.0.2.1:993' }], [{ message: '   ' }],
    [{ code: 'needs_auth', message: 'before SYNTHETIC\r\n\uFEFFafter' }, 'SYNTHETIC'],
    [{ message: '界'.repeat(281) }], [{ code: 'oauth_not_ready' }],
  ]) {
    const error = Object.assign(new Error(evidence.message), evidence);
    const message = remote.explain(error, secret, yahoo ? { profile: 'Yahoo' } : {});
    const rate = http.isRateLimit(error);
    if (rate) assert.throws(() => remote.throwRate(error), err => err === error);
    else remote.classifyImapSearchError(error);
    add(`IMAP error ${JSON.stringify(evidence).slice(0, 85)}`, { kind: 'imap-error', evidence, secret, yahoo },
      { rate, searchCode: error.code || '', message });
  }

  const defaults = { kindName: 'forwarded', writable: true, permanent: ['\\*'],
    current: [], present: true, readOnly: false, changed: true, unusable: false,
    after: ['$Forwarded'], afterPresent: true };
  for (const [label, overrides] of [
    ['forward wildcard', {}], ['spelling from advertised flags', { permanent: ['$fOrWaRdEd'] }],
    ['reply wildcard refused', { kindName: 'replied' }],
    ['reply system flag advertised', { kindName: 'replied', permanent: ['\\ANSwERED'], after: ['\\answered'] }],
    ['missing PERMANENTFLAGS', { permanent: null }], ['empty PERMANENTFLAGS', { permanent: [] }],
    ['wrong mailbox mode', { writable: false }], ['unrecognized disposition kind', { kindName: null }],
    ['message already flagged', { current: ['$forwarded'] }], ['current message missing', { present: false }],
    ['read-only flip before write', { readOnly: true, current: ['$Forwarded'] }],
    ['current flags omitted', { current: null }], ['STORE false on live transport', { changed: false }],
    ['STORE false on unusable transport', { changed: false, unusable: true }],
    ['readback missing', { afterPresent: false }], ['readback ignored flag', { after: ['$Forwarded extra'] }],
    ['readback flags omitted', { after: null }],
  ]) {
    const fixture = { ...defaults, ...overrides };
    let sent, reads = 0, released = 0;
    const client = {
      usable: !fixture.unusable,
      mailbox: { path: 'Archive', uidValidity: 12, uidNotSticky: !fixture.writable,
        permanentFlags: fixture.permanent && new Set(fixture.permanent) },
      async getMailboxLock() { return { release() { released++; } }; },
      async *fetch(range, query, options) {
        assert.equal(range, '13', label);
        assert.equal(options.uid, true, label);
        const initial = reads++ === 0;
        const flags = initial ? fixture.current : fixture.after;
        if (initial && fixture.readOnly) this.mailbox.readOnly = true;
        if (initial ? fixture.present : fixture.afterPresent) yield { uid: 13, flags: flags && new Set(flags) };
        yield { uid: 14, flags: new Set(['\\Answered', '$Forwarded']) };
      },
      async messageFlagsAdd(uid, flags) { sent = flags[0]; return fixture.changed; },
    };
    const state = await remote.setDisposition(client, { folderPath: 'Archive', uidValidity: 12, uid: 13, kind: fixture.kindName });
    assert.equal(released, 1, label);
    add(label, { kind: 'disposition', ...fixture }, { state, ...(sent ? { flag: sent } : {}) });
  }
  for (const flags of [null, [], ['\\ANSWERED'], ['$forwarded', '\\answered', '$broken'], ['\\Answered ', '$FORWARDED\0']]) {
    add('observed disposition flags', { kind: 'flags', flags }, fromFlags(flags && new Set(flags)));
  }
  const account = { id: 'a', email: 'synthetic@example.test', mail_transport: 'imap' };
  const proof = { transport: 'imap', accountId: account.id, accountKey: accountKey(account), folderPath: 'Archive',
    uidValidity: 12, uid: 13, kind: 'replied' };
  let call;
  const store = createStore({
    accountById: () => account, folderByPath: () => ({ uid_validity: 12 }), get: () => ({ id: 'row' }),
    transaction: fn => fn(), run: (sql, params) => { call = params; },
  });
  for (const observed of [null, false, true]) for (const local of [false, true]) {
    const projection = createStore({
      accountById: () => account,
      messageById: () => ({ account_id: account.id, folder_path: 'Archive', uid: 13, uid_validity: 12 }),
      all: () => local ? [{ kind: 'replied' }] : [],
      updateChanged: (_table, patch) => { call = patch; },
    });
    projection.refresh('row', { replied: observed });
    add(`visible disposition ${observed}/${local}`, { kind: 'visible', observed, local }, call.replied);
  }
  for (const state of ['', 'pending', 'stored', 'unsupported', 'missing', 'STORED']) {
    const original = Date.now;
    try {
      Date.now = () => nowMs;
      store.settle(proof, state);
      add(`settle ${state}`, { kind: 'settle', state, nowMs }, call.slice(0, 2));
    } finally {
      Date.now = original;
    }
  }
}

async function selectionCases() {
  const command = (name, ...responses) => ({ name, responses });
  for (const [label, commands, mailboxNotSticky = false, exec = true] of [
    ['SELECT ok', [command('SELECT', ['OK', 'UIDVALIDITY'], [null, 'READ-WRITE'])]],
    ['EXAMINE lowercase', [command('examine', [null, 'READ-ONLY'])]],
    ['tagged UIDNOTSTICKY', [command('SELECT', [null, 'uidnotsticky'])]],
    ['Unicode case folding for selection markers', [command('ſelect', ['OK', 'uidnotſticky'])]],
    ['untagged OK UIDNOTSTICKY', [command('SELECT', ['OK', 'UIDNOTSTICKY'])]],
    ['untagged NO UIDNOTSTICKY', [command('SELECT', ['NO', 'UIDNOTSTICKY'])]],
    ['untagged BAD UIDNOTSTICKY', [command('SELECT', ['BAD', 'UIDNOTSTICKY'])]],
    ['other untagged responses ignored', [command('SELECT', ['PREAUTH', 'UIDNOTSTICKY'])]],
    ['exact marker only', [command('SELECT', ['OK', ' UIDNOTSTICKY'], [null, 'UIDNOTSTICKY\r\n'])]],
    ['unobserved selection', [command('STATUS', [null, 'UIDNOTSTICKY'])]],
    ['unrelated command marker ignored', [command('STATUS', [null, 'UIDNOTSTICKY']), command('EXAMINE')]],
    ['later SELECT does not erase marker', [command('SELECT', ['OK', 'UIDNOTSTICKY']), command('EXAMINE')]],
    ['mailbox reports nonpersistent UIDs', [command('SELECT')], true],
    ['exec unavailable', [], false, false],
  ]) {
    const response = marker => ({ attributes: marker == null ? [] : [{ section: [{ value: marker }] }] });
    const transport = { mailbox: { uidNotSticky: mailboxNotSticky } };
    const original = exec ? async (_name, responses, options) => {
      let value;
      for (const [status, marker] of responses) {
        if (status == null) value = response(marker);
        else await options?.untagged?.[status]?.(response(marker));
      }
      return { response: value };
    } : undefined;
    transport.exec = original;
    let released = 0;
    const result = { release() { released++; } };
    const expected = await persistentSelection(transport, async () => {
      for (const { name, responses } of commands) await transport.exec(name, responses);
      return result;
    }).then(() => ({ persistent: true }), error => ({ ...error, message: error.message }));
    assert.equal(transport.exec, original, label);
    assert.equal(released, Number(exec && !expected.persistent), label);
    add(label, { kind: 'selection', exec, commands, mailboxNotSticky }, expected);
  }
}

async function searchCases() {
  const prior = process.env.TZ;
  try {
    for (const [zone, from, through] of [
      ['UTC', null, null], ['UTC', '', ''], ['UTC', '0000-02-29', null],
      ['UTC', '2024-02-29', '2024-02-29'], ['UTC', null, '2026-12-31'], ['UTC', null, '9999-12-31'],
      ['UTC', '2026-02-29', null], ['UTC', null, '2026-04-31'], ['UTC', '2026-2-01', null],
      ['UTC', '2026-01-02', '2026-01-01'], ['UTC', '2026-01-01\n', null],
      ['Asia/Hong_Kong', '2026-01-01', '2026-12-31'],
      ['America/New_York', '2026-03-08', '2026-03-08'],
      ['America/New_York', '2026-11-01', '2026-11-01'],
      ['America/Sao_Paulo', '2018-11-04', '2018-11-04'],
      ['America/Sao_Paulo', '2018-11-03', '2018-11-03'],
      ['Pacific/Apia', '2011-12-30', null], ['Pacific/Apia', '2011-12-29', '2011-12-29'],
    ]) {
      process.env.TZ = zone;
      let expected;
      try { expected = dateBounds({ dateFrom: from, dateThrough: through }); }
      catch (error) { expected = { error: error.message }; }
      add(`dates ${zone} ${from}/${through}`, { kind: 'dates', from, through, zone },
        JSON.parse(JSON.stringify(expected)));
    }
  } finally {
    if (prior === undefined) delete process.env.TZ;
    else process.env.TZ = prior;
  }
  for (const values of [[], [1], [12, 2, 12, 4294967295]]) {
    let expected = null;
    await remote.fetchMessages({
      mailbox: { uidValidity: 12 }, async getMailboxLock() { return { release() {} }; },
      async *fetch(range, fields, options) {
        assert.equal(options.uid, true);
        expected = range;
      },
    }, 'Archive', values);
    add(`UID list ${values}`, { kind: 'uids', values }, expected);
  }
  // engine.js initializes Electron-facing modules on require. Load only the
  // exact warmFolder function and stop its remote call before any sync writes.
  const vm = require('node:vm');
  const source = fs.readFileSync(require.resolve('../host/mail/engine'), 'utf8');
  const warm = source.match(/^async function warmFolder\([\s\S]+?^}/m)?.[0];
  assert.ok(warm);
  const stop = new Error('Captured UID search range');
  for (const cursor of [0, 24, 4294967294]) {
    let expected;
    const warmFolder = vm.runInNewContext(`(${warm})`, {
      windowStart: () => null, assertAccountCurrent() {},
      remote: { async searchUids(_client, _path, query) {
        expected = query.uid;
        throw stop;
      } },
    });
    await assert.rejects(warmFolder({}, {}, { uid_cursor: cursor }, 0, 0, { oneBatch: true, deadline: 1 }), error => error === stop);
    add(`UID search cursor ${cursor}`, { kind: 'uid-after', cursor }, expected);
  }
  add('UID cursor overflow fails closed', { kind: 'uid-after', cursor: 4294967295 }, null);
}

async function sec07LoopbackCase(manifest) {
  let tokenCalls = 0;
  const server = httpLib.createServer((req, res) => {
    const chunks = [];
    req.on('data', chunk => chunks.push(chunk));
    req.on('end', () => {
      const form = new URLSearchParams(Buffer.concat(chunks).toString('utf8'));
      tokenCalls += 1;
      res.setHeader('Content-Type', 'application/json');
      if (tokenCalls === 1) {
        assert.equal(form.get('grant_type'), 'authorization_code');
        assert.equal(form.get('code'), 'code-ok-99');
        assert.equal(form.get('code_verifier'), 'dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk');
        res.end(JSON.stringify({ access_token: 'access-1', refresh_token: 'refresh-keep-me', expires_in: 3600 }));
        return;
      }
      if (tokenCalls === 2) {
        assert.equal(form.get('grant_type'), 'refresh_token');
        assert.equal(form.get('refresh_token'), 'refresh-keep-me');
        res.end(JSON.stringify({ access_token: 'access-2', expires_in: 3600 }));
        return;
      }
      res.statusCode = 400;
      res.end(JSON.stringify({
        error: 'invalid_grant',
        error_description: 'Bearer ya29.fake-secret-leak client_secret=secret-xyz',
      }));
    });
  });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  const tokenPort = server.address().port;
  try {
    const child = spawn('cargo', ['run', '--quiet', '--locked', '--offline', '--manifest-path', manifest, '--example', 'parity', '--', '--sec07-loopback'], {
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    child.stdin.end(JSON.stringify({ tokenPort }));
    let stdout = '';
    let stderr = '';
    let triggered = false;
    child.stderr.on('data', chunk => { stderr += chunk; });
    const hitCallback = pathAndQuery => new Promise((resolve, reject) => {
      const req = httpLib.get(`http://127.0.0.1:${triggered}${pathAndQuery}`, res => {
        res.resume();
        res.on('end', resolve);
      });
      req.on('error', reject);
    });
    const output = await new Promise((resolve, reject) => {
      child.stdout.on('data', async chunk => {
        stdout += chunk;
        const match = stdout.match(/^READY (\d+)\r?\n/);
        if (match && !triggered) {
          triggered = Number(match[1]);
          try {
            await hitCallback('/favicon.ico');
            await hitCallback('/api/oauth/google/callback?state=wrong-state&code=bad');
            await hitCallback('/api/oauth/google/callback?state=noise-2&code=bad2');
            await hitCallback('/api/oauth/google/callback?state=expected-state-42-sec07-valid-state&code=code-ok-99');
          } catch (err) {
            reject(err);
          }
        }
      });
      child.on('error', reject);
      child.on('close', code => {
        if (code !== 0) reject(new Error(stderr || `exit ${code}`));
        else resolve(stdout.replace(/^READY \d+\r?\n/, ''));
      });
    });
    const result = JSON.parse(output);
    assert.equal(result.callbackCode, 'code-ok-99');
    assert.equal(result.ignoredNoiseCount, 2);
    assert.equal(result.exchangedAccess, 'access-1');
    assert.equal(result.exchangedRefresh, 'refresh-keep-me');
    assert.equal(result.retainedRefresh, 'refresh-keep-me');
    assert.equal(result.refreshedAccess, 'access-2');
    assert.equal(result.needsRefreshEarly, true);
    assert.equal(result.needsRefreshFresh, false);
    assert.equal(result.redactedErrCode, 'needs_auth');
    assert.equal(result.redactedProviderCode, 'invalid_grant');
    assert.equal(result.redactedHasSecret, false);
    assert.deepEqual(result.imapRetrySequence, [true, false]);
  } finally {
    await new Promise(resolve => server.close(resolve));
  }
}

async function main() {
  await bodyCases();
  await httpCases();
  localPolicies();
  await compareSync(add);
  await imapCases();
  await selectionCases();
  await searchCases();
  const manifest = path.join(__dirname, '../rust/mail-client/Cargo.toml');
  const rust = spawnSync('cargo', ['run', '--quiet', '--locked', '--offline', '--manifest-path', manifest, '--example', 'parity'], {
    input: JSON.stringify(cases.map(({ entry }) => entry)),
    encoding: 'utf8', timeout: 120_000,
  });
  assert.ifError(rust.error);
  assert.equal(rust.status, 0, rust.stderr);
  const actual = JSON.parse(rust.stdout);
  assert.equal(actual.length, cases.length);
  cases.forEach(({ label, expected }, i) => assert.deepEqual(actual[i], expected, label));
  await sec07LoopbackCase(manifest);
  console.log(`Mail client Rust/Node parity passed (${cases.length} synthetic cases + SEC-07 127.0.0.1:0 loopback).`);
}

main().catch(error => { console.error(error); process.exitCode = 1; });
