"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { EventEmitter } = require("node:events");
const path = require("node:path");
const { messagePreview } = require("../host/timeline/sources");
const { mergeParts, splitText } = require("../host/timeline/extract");
const { evidenceRows } = require("../host/timeline/case");
const { htmlToPlain } = require("../host/mail/text-encoding");
const { createSummaryService, summaryInput, validateSummary } = require("../host/message-summary");
const context = require("../host/ai-context");

const outcome = run => {
  try { return run(); }
  catch (error) {
    if (!error.code) throw error;
    return { error: error.budget?.kind || error.code };
  }
};

async function main() {
  const requests = [], expected = [];
  const compare = (request, value) => { requests.push(request); expected.push(value); };

  for (const [date, source] of [
    ["2026-12-05T00:02:03.004+08:00", "header"],
    ["2026-12-05T01:02:03.456789Z", "received"],
    ["2026-12-05T01:02:03Z", null],
    ["2026-12-05T01:02:03Z", "unknown"],
    ["2026-12-05T00:02:03", "header"],
    ["invalidZ", "received"],
    [null, "received"],
  ]) {
    const { date: normalized, dateSource } = messagePreview({ date_iso: date, date_source: source });
    compare({ op: "date", date, source }, { date: normalized, dateSource });
  }

  const base = { from: { address: "fixture@example.invalid" }, date_source: "header",
    phase: "main", summary: "Reported a date in the body.", open_actions: ["Review"], unclear: ["Unconfirmed"] };
  const events = [
    { ...base, source_message_id: "c", occurred_at: null, date_source: "unknown" },
    { ...base, source_message_id: "b", occurred_at: "2026-12-05T00:00:00Z" },
    { ...base, source_message_id: "a", occurred_at: "2026-12-05T08:00:00+08:00", phase: "background" },
    { ...base, source_message_id: "d", occurred_at: "2026-12-04T23:59:59Z", from: null },
  ];
  const ordered = [...events].sort((a, b) => (a.occurred_at === null) - (b.occurred_at === null)
    || Date.parse(a.occurred_at) - Date.parse(b.occurred_at) || a.source_message_id.localeCompare(b.source_message_id));
  const dated = ordered.filter(event => event.occurred_at !== null);
  const period = [dated[0], dated.at(-1)].map(event => new Date(event.occurred_at).toISOString());
  compare({ op: "events", events }, { events: ordered, evidence: evidenceRows(ordered), period });
  compare({ op: "events", events: [events[0]] }, { events: [events[0]], evidence: evidenceRows([events[0]]), period: null });

  const candidates = [
    { source_token: "a:10", summary: "Later", open_actions: ["Review", "Reply"], unclear: ["Date"] },
    { source_token: "b:0", summary: "Other account", open_actions: [], unclear: [] },
    { source_token: "a:2", summary: "Earlier", open_actions: ["Review"], unclear: [] },
    { source_token: "a:3", summary: "Earlier", open_actions: [], unclear: ["Date"] },
  ];
  for (const source of ["a", "missing"]) {
    compare({ op: "merge", source, candidates }, outcome(() => {
      const [{ source: _source, ...merged }] = mergeParts([{ source_message_id: source }], candidates);
      return merged;
    }));
  }
  for (const [text, limit] of [["", 2], ["🌔", 5], ["字 🌔\n\"quoted\"\\\t end", 16], ["a\u0000b", 8]]) {
    compare({ op: "split", text, limit }, outcome(() => splitText(text, limit)));
  }

  const consentPath = require.resolve("../host/ai-consent");
  const clientPath = require.resolve("../host/openai-client");
  const previous = [require.cache[consentPath], require.cache[clientPath]];
  let stamp = "first";
  require.cache[consentPath] = { exports: { getConsent: () => ({
    stamp: () => stamp,
    acquire: (_config, options) => {
      assert.equal(options.stamp, stamp);
      assert.equal(options.background, false);
      return { check() {}, release() {} };
    },
    status: () => ({ destination: "synthetic" }),
  }) } };
  require.cache[clientPath] = { exports: { requireConfig: () => ({}) } };
  try {
    const state = () => [context.stamp() ?? null, context.isBackground()];
    let release;
    const pending = new Promise(resolve => { release = resolve; });
    const foreground = context.operation(async () => {
      const before = state();
      const nested = await context.background(() => context.operation(async () => {
        await pending;
        return state();
      }));
      return [before, nested, state()];
    });
    stamp = "second";
    const sibling = await context.background(() => context.operation(async () => state()));
    release();
    const [before, nested, after] = await foreground;
    compare({ op: "context", first: "first", second: "second" },
      [before, nested, sibling, after, state(), [stamp, nested[1]]]);

    const email = { accountId: "mailbox-a", from: "fixture@example.invalid", subject: "Fixture",
      date: "2026-12-05", bodyComplete: true };
    for (const extra of [
      { textBody: "\uFEFFExample 🌔 and 字. ", htmlBody: "<p>Unused</p>" },
      { textBody: " \n", htmlBody: "<script>omit</script><p>HTML &amp; text</p>", bodyWarning: "partial" },
      { textBody: ('🌔 a\\ "字"\n' + "x".repeat(410)).repeat(83), subject: "x".repeat(999) + "🌔" },
      { textBody: "🌔".repeat(34_000) },
      { textBody: " ", snippet: "Header-only text" },
      { textBody: "one", subject: "\u0000".repeat(1000), from: "\u0000".repeat(1000) },
    ]) {
      const mail = { ...email, ...extra };
      const plan = outcome(() => summaryInput(mail));
      const request = { op: "summary", mail: { ...mail, plainHtmlBody: htmlToPlain(mail.htmlBody) } };
      if (plan.error) {
        compare(request, plan);
        continue;
      }

      // Capture the actual host prompt in an injected local callback. The same
      // fixed response serves every part and no real provider client is loaded.
      const actual = [];
      const service = createSummaryService({ readMessage: () => mail, complete: async messages => {
        actual.push(messages);
        return { finishReason: "stop", text: '{"mainPoint":"Fixture","bullets":[]}' };
      } });
      const sender = new EventEmitter(), stranger = new EventEmitter();
      const params = { reqId: "fixture-request", emailId: "mail", accountId: email.accountId, bodyEpoch: 1 };
      const prepared = service.prepare(params, sender);
      assert.equal(prepared.success, true);
      const reviewed = { ...params, planId: prepared.data.planId, scope: "excerpt", accepted: true };
      const wrongWindow = await service.summarize(reviewed, stranger);
      assert.equal(wrongWindow.error.code, "summary-review-expired");
      stamp = "changed";
      const stale = await service.summarize(reviewed, sender);
      assert.equal(stale.error.code, "ai-consent-required");
      assert.equal(actual.length, 0);
      stamp = "second";
      const summarized = await service.summarize(reviewed, sender);
      assert.equal(summarized.success, true);
      assert.equal(actual.length, 1);
      const user = JSON.parse(actual[0][1].content);
      assert.equal(user.text, plan.excerpt);
      assert.deepEqual(user.coverage.slice(0, plan.warnings.length), plan.warnings);
      assert.equal([...user.text].length, plan.excerptCharacters);
      assert.equal(prepared.data.excerpt.omitted, plan.totalCharacters - plan.excerptCharacters);
      if (plan.excerptCharacters < plan.totalCharacters) {
        assert.equal(user.coverage.length, plan.warnings.length + 1);
        assert.equal(user.coverage.at(-1),
          `Excerpt only: ${plan.excerptCharacters.toLocaleString("en-US")} of ${plan.totalCharacters.toLocaleString("en-US")} downloaded characters. Later text is not included.`);
      } else {
        assert.deepEqual(user.coverage, plan.warnings);
      }
      compare(request, { plan, request: actual[0] });
    }
  } finally {
    [consentPath, clientPath].forEach((key, index) => {
      if (previous[index]) require.cache[key] = previous[index];
      else delete require.cache[key];
    });
  }

  for (const [summary, final_part] of [
    [{ mainPoint: "  Check details ", bullets: [" Next step "] }, true],
    [{ mainPoint: "one\ntwo", bullets: [] }, true],
    [{ mainPoint: "x".repeat(361), bullets: [] }, true],
    [{ mainPoint: "x", bullets: Array(7).fill("review") }, true],
    [{ mainPoint: "x", bullets: Array(7).fill("review") }, false],
    [{ mainPoint: "x", bullets: [], extra: true }, false],
  ]) {
    compare({ op: "validate", summary, final_part }, outcome(() => validateSummary(summary, final_part)));
  }

  const manifest = path.join(__dirname, "../rust/timeline-ai-core/Cargo.toml");
  const run = spawnSync(process.env.CARGO || "cargo", ["run", "--quiet", "--locked", "--offline",
    "--manifest-path", manifest, "--example", "parity"], {
    input: JSON.stringify(requests), encoding: "utf8", maxBuffer: 2 * 1024 * 1024, timeout: 120_000,
  });
  if (run.error) throw run.error;
  assert.equal(run.status, 0, run.stderr);
  const outputs = JSON.parse(run.stdout);
  assert.equal(outputs.length, expected.length);
  for (let index = 0; index < outputs.length; index++) {
    assert.deepEqual(outputs[index], expected[index], `${requests[index].op} fixture ${index + 1}`);
  }
  const unit = spawnSync(process.env.CARGO || "cargo", ["test", "--locked", "--offline",
    "--manifest-path", manifest, "ipc::tests"], {
    encoding: "utf8", timeout: 120_000,
  });
  if (unit.error) throw unit.error;
  assert.equal(unit.status, 0, unit.stderr || unit.stdout);
  console.log(`Rust timeline and AI preprocessing matched ${outputs.length} Node fixtures and verified 11 timeline:* IPC channels.`);
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
