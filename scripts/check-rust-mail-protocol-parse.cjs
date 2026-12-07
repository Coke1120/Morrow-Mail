'use strict';

const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const Module = require('node:module');
const path = require('node:path');
const { fromReport } = require('../host/mail/dsn-report');
const { parseHeaders } = require('../host/mail/list-unsubscribe');

// Expose the actual private parsers without changing production exports or using a socket.
function privateParsers(filename, names) {
  const resolved = require.resolve(filename);
  const oracle = new Module(resolved, module);
  oracle.filename = resolved;
  oracle.paths = module.paths;
  oracle._compile(fs.readFileSync(resolved, 'utf8') + `\nObject.assign(module.exports, { ${names} });\n`, resolved);
  return oracle.exports;
}

const { buildVacation, parseVacation, readResponse, scriptsFrom } =
  privateParsers('../host/mail/sieve-vacation', 'readResponse, scriptsFrom');
const { oneClickHeaders } = privateParsers('../host/mail/unsubscribe-dkim', 'oneClickHeaders');
const cases = [];

function compare(label, entry, expected) {
  cases.push({ label, entry, expected });
}

function compareBytes(kind, label, input, oracle, extra = {}) {
  const bytes = Buffer.from(input);
  compare(label, { kind, bytes: [...bytes], ...extra }, oracle(bytes));
}

const statusFields = 'Reporting-MTA: dns; mx.example.com\r\n\r\nFinal-Recipient: rfc822; gone@example.com\r\nAction: failed\r\nStatus: 5.1.1';
function report({ status = statusFields, to = 'Sender <author@example.com>', original = 'Message-ID: <original@example.com>', returned = true } = {}) {
  return `To: ${to}\r\nContent-Type: multipart/report; report-type=delivery-status; boundary="b=1"\r\n\r\n` +
    '--b=1\r\nContent-Type: text/plain\r\n\r\nDelivery report\r\n' +
    `--b=1\r\nContent-Type: message/delivery-status\r\n\r\n${status}\r\n` +
    (returned ? `--b=1\r\nContent-Type: text/rfc822-headers\r\n\r\n${original}\r\n` : '') +
    '--b=1--\r\n';
}

async function main() {
  for (const [label, input, complete = true] of [
    ['permanent failure', report()],
    ['LF line endings', report().replaceAll('\r\n', '\n')],
    ['display name with quoted comma', report({ to: '"Author, A" <author@example.com>' })],
    ['bare notification address', report({ to: 'author@example.com' })],
    ['commented notification address', report({ to: 'author@example.com (Sender)' })],
    ['folded notification address', report({ to: 'Sender\r\n <author@example.com>' })],
    ['returned header payload contains body', report({ original: 'Message-ID: <original@example.com>\r\n\r\nbody' })],
    ['returned entire original message', report({ original: 'Message-ID: <original@example.com>\r\n\r\nbody' }).replace('text/rfc822-headers', 'message/rfc822')],
    ['incomplete report', report().slice(0, 30), false],
    ['delayed report without returned headers', report({ status: statusFields.replace('failed', 'delayed').replace('5.1.1', '4.2.0'), returned: false })],
    ['failure without returned headers', report({ returned: false })],
    ['duplicate message ID', report({ original: 'Message-ID: <a@example.com>\r\nMessage-ID: <b@example.com>' })],
    ['different original recipient', report({ status: statusFields + '\r\nOriginal-Recipient: rfc822; other@example.com' })],
    ['duplicate To', 'To: other@example.com\r\n' + report()],
    ['recipient group', report({ to: 'Group: author@example.com;' })],
    ['two recipients', report({ to: 'author@example.com, other@example.com' })],
    ['encoded status part', report().replace('message/delivery-status\r\n', 'message/delivery-status\r\nContent-Transfer-Encoding: base64\r\n')],
    ['missing closing delimiter', report().replace('--b=1--\r\n', '')],
    ['oversized header', 'X: ' + 'a'.repeat(65_536) + '\r\n' + report()],
  ]) compareBytes('dsn', label, input, bytes => fromReport(bytes, complete), { complete });

  const vacation = [
    ['plain quoted script', buildVacation({ subject: 'Away "today"', message: 'Back \\ soon' })],
    ['dot-stuffed Unicode', buildVacation({ message: '外出\n.\n..\n謝謝\n' })],
    ['CRLF scheduled script', buildVacation({ start: '2026-12-05T00:00:00.000Z', end: '2026-12-06T08:00:00.000Z', useDate: true, message: 'Away' }).replaceAll('\n', '\r\n')],
    ['end only', buildVacation({ end: '2026-12-06T00:00:00.000Z', useDate: true, message: 'Away' })],
    ['empty multiline reply with immediate terminator', 'require ["vacation"];\nvacation :days 1 text:\n.\n;\n'],
    ['unterminated quote', 'require ["vacation"];\nvacation :days 1 "away;\n'],
    ['unrecognized extra command', buildVacation({ message: 'Away' }) + 'discard;\n'],
    ['unknown server timezone', buildVacation({ start: '2026-12-05', useDate: true, message: 'Away' }).replace(' :zone "+0000"', '')],
  ];
  const emptyVacation = buildVacation({ message: '' });
  const limit = 32768 - emptyVacation.length;
  vacation.push(['vacation length limit', buildVacation({ message: 'a'.repeat(limit) })],
    ['vacation over length limit', buildVacation({ message: 'a'.repeat(limit + 1) })]);
  for (const [label, script] of vacation) compare(label, { kind: 'vacation', script }, parseVacation(script));

  for (const [label, wire] of [
    ['status and trailing response', '"SIEVE" "vacation date"\r\nOK "ready"\r\nNO\r\n'],
    ['literal measured in bytes', '{3+}\r\n外\r\nok\r\n'],
    ['zero-length literal', '{0}\r\n\r\nNO\r\n'],
    ['literal length boundary', '{32768}\r\n' + 'x'.repeat(32768) + '\r\nOK\r\n'],
    ['oversize literal', '{32769}\r\n'],
    ['truncated literal', '{3}\r\nx'],
    ['truncated status', 'OK'],
    ['overlong unterminated line', 'x'.repeat(8193)],
    ['receive buffer limit', 'x'.repeat(65_537)],
    ['response line-count limit', 'capability\r\n'.repeat(80) + 'OK\r\n'],
  ]) {
    const bytes = Buffer.from(wire);
    let consumed = 0;
    let expected;
    try {
      if (bytes.length > 65536) throw new Error('oversized-response');
      const lines = await readResponse({
        async readLine() {
          const end = bytes.indexOf('\r\n', consumed);
          if (end < 0) throw new Error(bytes.length - consumed > 8192 ? 'invalid-response' : 'incomplete');
          const line = bytes.subarray(consumed, end).toString('utf8');
          consumed = end + 2;
          return line;
        },
        async readBytes(length) {
          if (consumed + length > bytes.length) throw new Error('incomplete');
          const result = bytes.subarray(consumed, consumed + length);
          consumed += length;
          return result;
        },
      });
      expected = { lines, consumed };
    } catch (error) {
      expected = { error: ({
        'The mail server returned an oversized vacation script.': 'oversized-script',
        'The mail server returned an invalid vacation response.': 'invalid-response',
      })[error.message] ?? error.message };
    }
    compare(label, { kind: 'sieve-response', bytes: [...bytes] }, expected);
  }
  for (const [label, lines] of [
    ['script escapes and active state', ['"other\\\"script"', '"morrow-vacation" ACTIVE', 'OK']],
    ['malformed script row', ['"morrow-vacation" active', 'OK']],
  ]) {
    let expected = null;
    try { expected = scriptsFrom(lines); } catch (error) { assert.equal(error.status, 502); }
    compare(label, { kind: 'sieve-scripts', lines }, expected);
  }

  const headers = (uris, extra = '') => 'From: list@example.com\r\n' +
    `List-Unsubscribe: ${uris}\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n` +
    'DKIM-Signature: v=1; d=example.com; s=demo; h=from:list-unsubscribe:list-unsubscribe-post\r\n' + extra + '\r\n';
  for (const [label, input] of [
    ['folding, nesting, and a literal comma', headers('(list (opt-out))\r\n <https://EXAMPLE.COM/a/../leave?q=a,b>,\r\n <mailto:list+leave@EXAMPLE.COM?body=x+y&subject=%E9%80%80>')],
    ['single HTTPS and default port', headers('<https://example.com:443>')],
    ['WHATWG Unicode hostname', headers('<https://bücher.de/café>')],
    ['canonical URL deduplication', headers('<https://example.com:443>, <https://example.com/>')],
    ['duplicate headers', headers('<https://example.com/>', 'List-Unsubscribe: <mailto:x@example.com>\r\n')],
    ['malformed and trailing comma', headers('<https://example.com/>,')],
    ['too many URI entries', headers(Array(9).fill('<https://example.com/>').join(', '))],
    ['unsupported candidate alongside HTTPS', headers('<https://example.com/>, <ftp://example.com/>')],
    ['HTTP disqualifies one-click', headers('<https://example.com/>, <http://example.com/>')],
    ['nonpublic destinations', headers('<https://127.0.0.1/>, <https://[::1]/>, <https://name.internal/>')],
    ['invalid URL input', headers('<https://example.com/%ZZ>, <mailto:list@example.com?subject=a&subject=b>')],
    ['LF accepted only for display metadata', headers('<https://example.com/>').replaceAll('\r\n', '\n')],
    ['mixed header separator', headers('<https://example.com/>').slice(0, -2) + '\n'],
    ['maximum accepted signatures', headers('<https://example.com/>', 'DKIM-Signature: v=1\r\n'.repeat(7))],
    ['header exceeds 64 KiB', headers('<https://example.com/>', 'X: ' + 'x'.repeat(65_536) + '\r\n')],
    ['incomplete header block', headers('<https://example.com/>').slice(0, -2)],
    ['DKIM signature count limit', headers('<https://example.com/>', 'DKIM-Signature: v=1\r\n'.repeat(8))],
    ['duplicate From is ambiguous for DKIM', headers('<https://example.com/>', 'From: other@example.com\r\n')],
    ['authentication claims provide no DKIM header', headers('<https://example.com/>').replace(/^DKIM-Signature:.*\r\n/m, 'Authentication-Results: mx.example.com; dkim=pass\r\n')],
  ]) {
    compareBytes('list', 'List ' + label, input, parseHeaders);
    compareBytes('dkim', 'DKIM ' + label, input, oneClickHeaders);
  }

  const manifest = path.join(__dirname, '../rust/mail-protocol-parse/Cargo.toml');
  const rust = spawnSync('cargo', ['run', '--quiet', '--locked', '--offline', '--manifest-path', manifest, '--example', 'parity'], {
    input: JSON.stringify(cases.map(({ entry }) => entry)),
    encoding: 'utf8',
    timeout: 120_000,
  });
  assert.ifError(rust.error);
  assert.equal(rust.status, 0, rust.stderr);
  const actual = JSON.parse(rust.stdout);
  assert.equal(actual.length, cases.length);
  cases.forEach(({ label, expected }, i) => assert.deepEqual(actual[i], expected, label));
  const unit = spawnSync('cargo', ['test', '--locked', '--offline', '--manifest-path', manifest, '--lib', 'ipc::tests'], {
    encoding: 'utf8',
    timeout: 120_000,
  });
  assert.ifError(unit.error);
  assert.equal(unit.status, 0, unit.stderr || unit.stdout);
  console.log(`Mail protocol Rust/Node parity passed (${cases.length} synthetic cases).`);
}

main().catch(error => { console.error(error); process.exitCode = 1; });
