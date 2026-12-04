"use strict";

const assert = require("node:assert/strict");
const childProcess = require("node:child_process");
const { isAbsolute, join } = require("node:path");
const { performance } = require("node:perf_hooks");
const { spawnSync } = childProcess;
const setting = "MORROW_RUST_INBOX_RULE_MATCH";
const binary = process.argv[2];
assert.ok(binary && isAbsolute(binary), "Pass an absolute release binary path");

// A freshly linked executable can incur a one-time macOS launch delay.
const warmup = spawnSync(binary, [], {
  input: '[[[["","","",""],null]],[[["","","",""],false]]]',
  encoding: "utf8", env: {}, timeout: 2000, killSignal: "SIGKILL",
});
assert.equal(warmup.stdout, "IRM1:1\n", String(warmup.error || warmup.stderr));

let lastRun;
childProcess.spawnSync = (...args) => {
  const result = spawnSync(...args);
  lastRun = { input: args[2].input.toString("utf8"), output: result.stdout, error: result.error };
  return result;
};
const { matches, planImap } = require("../host/mail/inbox-rules");
childProcess.spawnSync = spawnSync;

const makeRule = (id, match, options = {}) => ({
  id, match, enabled: true, position: id, actions: { markRead: true }, ...options,
});
const rules = [
  makeRule(2, { subject: "σ", hasAttachment: true }),
  makeRule(3, { text: "café" }),
  makeRule(1, { from: "αρία", to: "備份", text: "İSTANBUL 📨", hasAttachment: false }, {
    sinceUid: 5,
    actions: { star: true, stopProcessing: false },
  }),
  makeRule(0, {}, { enabled: false }),
  makeRule(4, { subject: "ΟΣ" }),
];
const legacy = {
  from_addr: "ΑΡΊΑ",
  to_json: '["Team"]',
  cc_json: '["備份 <archive@example.test>"]',
  text_body: "İstanbul 📨",
};
const messages = [
  { uid: 13, ...legacy, subject: "CAFÉ" },
  { uid: 5, ...legacy },
  { uid: 15, subject: "Σ", has_attachments: 1 },
  { uid: 16, subject: "ΟΣ", hasAttachments: true },
  { uid: 17, subject: "CAFE\u0301", from: "different@example.test" },
  { uid: 18, ...legacy, cc: [], hasAttachments: 1 },
  { uid: 0, subject: "CAFÉ" },
];

delete process.env[setting];
const expected = planImap(rules, messages);
assert.deepEqual(expected.map(({ uid, ruleId }) => [uid, ruleId]), [
  [13, 1], [13, 3], [15, 2], [16, 4],
]);
assert.equal(lastRun, undefined);

process.env[setting] = binary;
assert.deepEqual(planImap(rules, messages), expected);
const ordered = [rules[2], rules[0], rules[1], rules[4]];
const bits = messages.flatMap((message) => ordered.map((rule) => Number(matches(rule, message)))).join("");
assert.equal(lastRun.output, `IRM1:${bits}\n`);
assert.ok(!lastRun.input.includes("markRead") && !lastRun.input.includes("stopProcessing"));

lastRun = undefined;
process.env[setting] = join(binary, "absent");
assert.deepEqual(planImap(rules, messages), expected);
assert.ok(["ENOTDIR", "ENOENT"].includes(lastRun.error?.code));

process.env[setting] = process.execPath;
assert.deepEqual(planImap(rules, messages), expected);
assert.equal(lastRun.output, "");

process.env[setting] = binary;
const surrogateRules = [makeRule(1, { subject: "\uD83D" })];
assert.equal(planImap(surrogateRules, [{ uid: 1, subject: "📨" }]).length, 1);
assert.equal(lastRun.output, "");

lastRun = undefined;
assert.deepEqual(planImap([makeRule(1, { text: "end" })], [
  { uid: 1, textBody: "x".repeat(512 * 1024) + "end" },
]).map(({ uid }) => uid), [1]);
assert.equal(lastRun, undefined);
assert.deepEqual(planImap(Array.from({ length: 101 }, (_, id) => makeRule(id, { subject: "absent" })),
  Array.from({ length: 100 }, (_, index) => ({ uid: index + 1 }))), []);
assert.equal(lastRun, undefined);
assert.equal(planImap([makeRule(1, { subject: "visible" })], [
  { uid: 1, subject: "VISIBLE", textBody: "should not be sent to the helper" },
]).length, 1);
assert.equal(lastRun.output, "IRM1:1\n");
assert.ok(!lastRun.input.includes("should not be sent"));
console.log("IMAP planner parity passed for match, skip, legacy aliases, Unicode and helper fallback.");

function median(rules, messages, executable) {
  if (executable) process.env[setting] = executable;
  else delete process.env[setting];
  const samples = [];
  for (let sample = 0; sample < 24; sample += 1) {
    const started = performance.now();
    planImap(rules, messages);
    if (sample >= 4) samples.push(performance.now() - started);
  }
  samples.sort((a, b) => a - b);
  return (samples[9] + samples[10]) / 2;
}

for (const [messageCount, ruleCount] of [[1, 1], [20, 24], [30, 100], [100, 100]]) {
  const sampleRules = Array.from({ length: ruleCount }, (_, id) =>
    makeRule(id, { from: "example.test", text: "獨立條件 " + id + " 📬" }));
  const sampleMail = Array.from({ length: messageCount }, (_, index) => ({
    uid: index + 1,
    from: "sender@example.test",
    textBody: "Synthetic message. ".repeat(25) + "獨立條件 " + index + " 📬",
  }));
  const jsMs = median(sampleRules, sampleMail);
  lastRun = undefined;
  const rustMs = median(sampleRules, sampleMail, binary);
  assert.match(lastRun.output, /^IRM1:[01]+\n$/);
  console.log(`${messageCount} messages × ${ruleCount} rules, median JS ${jsMs.toFixed(3)} ms, Rust path ${rustMs.toFixed(3)} ms`);
}
