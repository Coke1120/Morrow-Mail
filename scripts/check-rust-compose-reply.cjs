"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");
const { simpleParser } = require("mailparser");
const addressParser = require("nodemailer/lib/addressparser");
const MailComposer = require("nodemailer/lib/mail-composer");
const Database = require("better-sqlite3");
const policy = require("../shared/compose-policy");
const { recipientHeaders, replyToAddresses } = require("../host/mail/recipient-headers");
const sender = require("../host/mail/sender-header");
const state = require("../host/mail/reply-forward-state");
const list = require("../host/mail/list-filter");
const toMe = require("../host/mail/to-me");
const textEncoding = require("../host/mail/text-encoding");
const local = require("../host/mail/local-folders");
const forward = require("../host/mail/forward-originals");

const root = path.resolve(__dirname, "..");
const cases = [];
function add(op, request, expected, wire) {
  cases.push({ request: { op, ...request }, expected: JSON.parse(JSON.stringify(expected)), wire });
}
function outcome(work) {
  try { return { ok: work() }; }
  catch (error) { return { error: error.message }; }
}

function functions(file, names, scope = {}) {
  const source = fs.readFileSync(path.join(root, file), "utf8");
  const declarations = names.map(name => {
    const found = source.match(new RegExp(`^(?:async )?function ${name}\\([^\\n]*\\n[\\s\\S]*?^}`, "m"));
    assert.ok(found, `${file} must still define ${name}`);
    return found[0];
  });
  return vm.runInNewContext(`${declarations.join("\n")}\n({ ${names.join(", ")} })`, scope, { filename: file });
}

let preferences;
const identityModule = { exports: {} };
const identitySource = "host/mail/compose-identity.js";
vm.runInNewContext(fs.readFileSync(path.join(root, identitySource), "utf8"), {
  module: identityModule,
  require(name) {
    switch (name) {
      case "../../shared/compose-policy": return policy;
      case "./sender-header": return sender;
      case "../settings": return { answer: () => preferences };
      case "./db": case "./sidecar": case "./provider-api": case "./secrets": case "./oauth-config": return {};
      default: throw new Error(`Unexpected compose dependency ${name}`);
    }
  },
}, { filename: identitySource });
const identity = identityModule.exports;
const { mimeOptions } = functions("host/mail/engine.js", ["addrList", "plainFromHtml", "mimeOptions"],
  { composeIdentity: identity, textEncoding });
const { buildRaw } = functions("host/mail/remote.js", ["buildRaw"], { MailComposer });

const compose = { composeMeta: {}, composeAttachments: [] };
const inputs = {};
const renderer = functions("renderer/app.js", [
  "addressRows", "replyParties", "prefixedSubject", "quoteBlock", "readable", "replyBody",
  "attachmentNote", "people", "forwardBody", "quoteShownDefault", "quoteSource", "composeSeed",
  "composePayload", "outgoingBody", "toHtml",
], {
  state: compose,
  $: id => ({ value: inputs[id] || "" }),
  readComposeEditorHtml: () => "",
  attachmentPayload: () => [], // No new outgoing attachments in these compose fixtures.
});

const owner = "primary@example.invalid";
const alias = "alias@work.invalid";
const fromAddress = "author@example.invalid";
const account = { id: "a", email: owner, senderName: "Local name", sendAs: [
  { sendAsEmail: owner.toUpperCase(), source: "gmail", name: "Provider primary" },
  { email: alias, source: "gmail", isDefault: true, verified: true, sourceNote: "kept" },
  { email: "pending@work.invalid", verificationStatus: "pending" },
  { email: "unverified@work.invalid", verified: false },
  { email: "remote@work.invalid", name: "Remote" },
] };
const accountRow = { id: account.id, email: owner, display_name: "Local name",
  send_as_json: JSON.stringify({ email: owner, identities: account.sendAs }) };
const settingsInput = {
  ccByDomain: { "@WORK.invalid": ["TEAM@work.invalid", "team@work.invalid"], "default.invalid": ["project@work.invalid"] },
  bccByDomain: { "work.invalid": ["audit@work.invalid"], "example.invalid": ["primary-bcc@work.invalid"] },
  accounts: { a: { aliases: [{ address: "Relay@relay.invalid", domain: "WORK.invalid" }],
    defaultDomain: "default.invalid", senderNames: { [alias]: "", [owner]: " Local override " } } },
};
preferences = policy.normalizeSettings(settingsInput);

function checkIdentity(message) {
  for (const input of [settingsInput, null, [], { accounts: { constructor: {} } },
    { bccByDomain: ["archive@example.invalid"] }, { accounts: [{ aliases: [{ address: alias }] }] },
    { ccByDomain: { "bad_domain": [] } }, { ccByDomain: { "a.invalid": [], "A.INVALID": [] } },
    { bccByDomain: { "b.invalid": ["bad"] } }, { accounts: { a: { aliases: [{ address: "bad" }] } } },
    { accounts: { a: { senderNames: { [owner]: "😀".repeat(101) } } } },
    { accounts: { a: { senderNames: { [owner]: 1 } } } },
    { accounts: { a: { senderNames: { [owner]: "\tcontrol" } } } }]) {
    add("settings", { input }, outcome(() => policy.normalizeSettings(input)));
  }
  for (const input of ["\ufeff A@Example.Invalid\u00a0", "Name <Î@Work.Invalid>", "A@bad", "A@.x.y", "a@x.",
    "n\r\n<one@x.invalid>", "name <> <a@x.invalid>", "a@b\u0085.c", "a@b\u2009.c", "a@K.test",
    " bad <é@x.invalid> hint <other@x.invalid>"]) {
    add("address", { input }, policy.address(input));
  }
  for (const input of ['"Comma, Name" <a@b.invalid>, z@b.invalid; A@B.INVALID',
    'One <name,fragment@b.invalid>, B@B.invalid', 'a@b.invalid, "unclosed <b@b.invalid>',
    ['A@B.invalid', [{ address: 'c@b.invalid' }, { email: 'a@b.invalid' }], { value: 'd@b.invalid; c@b.invalid' }],
    'a@b.invalid, stray> b@b.invalid; c@b.invalid']) {
    add("addresses", { input }, policy.addresses(input));
  }
  for (const row of [accountRow, { ...accountRow, email: "different@example.invalid" },
    { ...accountRow, send_as_json: "broken" }, { ...accountRow, send_as_json: "{}" }]) {
    add("account", { account: row, settings: preferences }, identity.accountIdentity(row, preferences));
  }
  for (const [explicit, name] of [[undefined], [owner], [alias], [alias, ""], [owner, "  Frozen  "],
    ["relay@relay.invalid", 'Display "Label"'], [owner, null], [owner, "Line\nBreak"], [owner, "😀".repeat(100)],
    ["pending@work.invalid"], ["spoof@example.invalid"], ["invalid"]]) {
    add("outgoing", { account: accountRow, settings: preferences, explicit, name },
      outcome(() => ({ identity: identity.outgoingIdentity(accountRow, explicit, name), mime: identity.mimeFrom(accountRow, explicit, name) })));
  }
  for (const [source, kind, explicit, settings = preferences] of [
    [message, "all"], [message, "reply", owner], [{ fromAddress: alias, from: fromAddress }, "reply"],
    [{ fromAddress: "invalid", from: alias }, "reply"], [{ to: ["relay@relay.invalid"] }, "forward"],
    [{ to: ["pending@work.invalid"] }, "reply"],
    [{ recipientHeaders: { deliveredTo: alias } }, "reply"], [{}, "reply", "invalid"], [null, "new"],
    [null, "new", owner], [null, "new", owner, policy.normalizeSettings({
      ...settingsInput, ccByDomain: { "example.invalid": [] },
    })], [null, "reply", "future@example.invalid"],
  ]) {
    add("resolve", { account, message: source, kind, explicit, settings }, policy.resolve(account, source, settings, kind, explicit));
  }
  for (const kind of ["new", "reply", "all", "forward"]) {
    add("defaults", { from: owner, account, settings: preferences, kind }, policy.recipientDefaults(owner, account, preferences, kind));
  }
  const own = [owner, alias];
  const fields = { to: "target@work.invalid", cc: "Edited <edited@work.invalid>", bcc: "Saved <saved@work.invalid>" };
  const defaults = {
    cc: ["target@work.invalid", owner, "saved@work.invalid", "new@work.invalid", "base@work.invalid"],
    bcc: ["new@work.invalid", alias, "new-bcc@work.invalid", "edited@work.invalid", "base@work.invalid"],
  };
  for (const [locked, cc, bcc] of [[false, fields.cc, fields.bcc], [true, null, ""]]) {
    add("open_seeds", { locked, cc, bcc }, policy.openRecipientSeeds(locked, cc, bcc));
  }
  for (const seed of [policy.openRecipientSeeds(false, " Base <base@work.invalid> ", "saved@work.invalid"),
    policy.openRecipientSeeds(true, "base@work.invalid", "saved@work.invalid"),
    { cc: { base: "", locked: false }, bcc: { base: "", locked: true } },
    { cc: { base: "", locked: true }, bcc: { base: "", locked: false } }]) {
    add("seeds", { seeds: seed, defaults, fields, own }, policy.applyRecipientSeeds(seed, defaults, fields, own));
  }
}

const mimeFields = ["to", "cc", "bcc", "inReplyTo", "references"];
const seedFields = ["kind", "sourceMessageId", "accountId", "to", "cc", "subject", "inReplyTo", "threadId"];
const project = (object, keys) => Object.fromEntries(keys.filter(key => object[key] !== undefined).map(key => [key, object[key]]));
async function wireFields(options) {
  const raw = await buildRaw({ from: owner, messageId: "<fixture@example.invalid>", ...options });
  const parsed = await simpleParser(raw);
  return project({
    to: parsed.to?.value, cc: parsed.cc?.value, inReplyTo: parsed.headers.get("in-reply-to"),
    references: parsed.headers.get("references"),
  }, ["to", "cc", "inReplyTo", "references"]);
}

async function checkReply(message) {
  const own = [owner, alias, "relay@relay.invalid"];
  for (const [source, kind] of [
    [message, "reply"], [message, "all"], [message, "forward"],
    [{ ...message, replyTo: [] }, "reply"],
    [{ ...message, messageId: null }, "reply"], [{ ...message, messageId: "" }, "all"],
    [{ ...message, replyTo: [{ address: alias }], subject: "Re: Aw[2]：答覆：議題" }, "all"],
    [{ ...message, replyTo: [{ address: alias }], subject: "Fw: Re: 議題" }, "reply"],
    [{ ...message, replyTo: [], from: [alias, fromAddress], to: [owner, "A@work.invalid"],
      cc: ["a@work.invalid", "C@work.invalid"] }, "reply"],
    [{ ...message, replyTo: [], from: [alias, fromAddress], to: [owner, "A@work.invalid"],
      cc: ["a@work.invalid", "C@work.invalid"] }, "all"],
    [{ ...message, from: "Outsider <without-tld@local>", replyTo: [], subject: "FW:\u2009subject" }, "forward"],
    [{ ...message, subject: "轉寄（2）：Fw: 転送 [ 30 ]：Re: 會議" }, "forward"],
    [{ ...message, subject: "轉寄(2)：Fw: 転送 [ 30 ]：Re: 會議" }, "forward"],
    [{ ...message, subject: "rE :  spaced" }, "reply"], [null, "reply"],
  ]) {
    const seed = renderer.composeSeed(source, kind, own);
    add("seed", { message: source, kind, own }, project(seed, seedFields));
    compose.composeMeta = seed;
    Object.assign(inputs, { "compose-to": seed.to, "compose-cc": seed.cc, "compose-subject": seed.subject });
    const payload = renderer.composePayload(account);
    const options = mimeOptions(accountRow, payload, []);
    const wire = await wireFields(options);
    assert.equal(wire.inReplyTo, kind !== "forward" && source?.messageId || undefined);
    assert.equal(wire.references, undefined, "Compose does not copy References from its source");
    add("mime", { input: payload }, project(options, mimeFields), wire);
  }
  const source = { ...message, replyTo: [{ address: "stale@work.invalid" }] };
  for (const replyTo of [message.replyTo, [], undefined]) {
    const context = { selfAddresses: own, replyTo };
    const resolved = { ...source, ...(Array.isArray(replyTo) ? { replyTo } : {}) };
    add("context", { message: source, context, kind: "all" }, renderer.replyParties(resolved, own, true));
  }
  for (const input of [
    { to: ["To <one@work.invalid>", { email: "two@work.invalid", name: "Two" }],
      cc: "cc@work.invalid", bcc: ["secret@work.invalid"], inReplyTo: "bare@id.invalid",
      references: ["<root@id.invalid>", "parent@id.invalid"] },
    { kind: "forward", references: [" <root @ id.invalid>\r\n parent@id.invalid"] },
    { inReplyTo: "", references: "ignored@id.invalid" },
    { references: [] },
  ]) {
    const options = mimeOptions(accountRow, input, []);
    const wire = await wireFields(options);
    if (input.inReplyTo === "bare@id.invalid") {
      assert.equal(wire.inReplyTo, "<bare@id.invalid>");
      assert.deepEqual(wire.references, ["<root@id.invalid>", "<parent@id.invalid>"]);
    }
    add("mime", { input }, project(options, mimeFields), wire);
  }
  for (const input of [null, [], ["\\ANSWERED"], ["$FORWARDED"], ["\\AnSwErEd", "other", "$Forwarded"], [1, "Seen"]]) {
    add("flags", { input }, state.fromFlags(input === null ? null : new Set(input)));
  }
  for (const input of [{}, { replied: false, forwarded: true }, { replied: null, forwarded: null },
    { replied: 0, forwarded: "true" }, { forwarded: false }]) {
    add("patch", { input }, state.patch(input));
  }
}

const encoded = text => "=?UTF-8?B?" + Buffer.from(text).toString("base64") + "?=";
const senderHeader = `${encoded("作者, Example")} <${fromAddress}>`;
const replyHeader = `Support: ${encoded("支援, Team")} <support@work.invalid>, ${alias};, Desk <desk@work.invalid>`;
function rawFixture(second = false) {
  const headers = [
    `From: ${second ? '"Owner, backup" <backup@work.invalid>' : senderHeader}`,
    `To: Owner <${owner}>, "Peer, One" <peer@work.invalid>`,
    `Cc: Alias <${alias}>, PEER@work.invalid, Desk <desk@work.invalid>, extra@work.invalid`,
    `Reply-To: ${replyHeader}`,
    `Subject: ${encoded(second ? "⚓".repeat(57) : 'Project / < review >\u200e 🧪')}`,
    "Date: Sat, 05 Dec 2026 03:14:00 +0000",
    "In-Reply-To: parent@example.invalid",
    "References: <root@example.invalid> <parent@example.invalid>",
    `Delivered-To: <${owner}>`,
    `X-Original-To: <${alias}>`,
    "X-Original-To: other@work.invalid,",
    "  OTHER@WORK.INVALID; first@example.invalid",
    "Received: from relay; ",
    "  FOR <relay@relay.invalid> ; Sat, 05 Dec 2026 03:14:00 +0000",
    "X-Envelope-To: <explicit@work.invalid>",
    "MIME-Version: 1.0",
    ...(second ? [] : ["Message-ID: <source@example.invalid>"]),
  ];
  return Buffer.from([...headers,
    'Content-Type: multipart/mixed; boundary="fixture"', "",
    "--fixture", "Content-Type: text/plain; charset=utf-8", "", "Body text — not header evidence.",
    "--fixture", "Content-Type: application/octet-stream",
    'Content-Disposition: attachment; filename="fixture.bin"', "Content-Transfer-Encoding: base64", "", "AAECAwQ=",
    "--fixture--", "",
  ].join(second ? "\n" : "\r\n"));
}

const parsedRows = (headers, flatten = true) =>
  Object.fromEntries(headers.map(raw => [raw, addressParser(raw, { flatten })]));

async function checkHeaders(raw, from) {
  const parsed = await simpleParser(raw);
  assert.equal(parsed.replyTo.value[0].group[0].name, "支援, Team");
  const replyTo = parsed.replyTo;
  for (const input of [replyTo, replyTo.value, null,
    [{ group: [{ address: "First@work.invalid, second@work.invalid", name: " A\tB\u007f " }] }],
    Array.from({ length: 103 }, (_, i) => ({ address: `member${i}@work.invalid` }))]) {
    add("reply_to", { input }, replyToAddresses(input));
  }
  const head = raw.toString("utf8");
  const parserRows = parsedRows([from, `Group: ${from}, other@example.invalid;`]);
  for (const raw of [head, head.replace("In-Reply-To:", "Auto-Submitted: auto-replied\r\nIn-Reply-To:"),
    head.replace("In-Reply-To:", "Auto-Submitted: no; reason\r\nIn-Reply-To:"),
    head.replace("parent@example.invalid", "<parent_id@example.invalid>"),
    head.replace("In-Reply-To:", "X-Auto-Response: yes\r\nIn-Reply-To:"),
    head.replace("In-Reply-To:", "In-Reply-To: <another@example.invalid>\r\nIn-Reply-To:"),
    head.replace(from, `Group: ${from}, other@example.invalid;`),
    head.replace("In-Reply-To:", "invalid-line\r\nIn-Reply-To:"),
    head.replace("Date:", `X-Filler: ${"x".repeat(65537)}\r\nDate:`),
    "Delivered-To: a@b.invalid\n\nX-Original-To: ignored@b.invalid",
    [...Array.from({ length: 103 }, (_, i) => `Delivered-To: user${i}@work.invalid`), "", "body"].join("\n"),
    "From: a@b.invalid\nIn-Reply-To: <partial@id.invalid>",
  ]) {
    const received = 1796440440000;
    add("headers", { raw, replyTo, received, parserRows }, recipientHeaders(Buffer.from(raw), replyTo, received));
  }
}

async function checkSender(info) {
  const name = "作者, Example";
  const outgoing = await buildRaw({ from: { address: fromAddress, name }, to: owner, text: "Fixture" });
  const formatted = outgoing.toString().match(/^From: (.*(?:\r\n[ \t].*)*)/m)[1].replace(/\r\n[ \t]+/g, " ");
  const fixtures = [
    { from_addr: formatted, from_address: fromAddress, from_display_name: name },
    { from_addr: info.from, from_address: fromAddress, from_display_name: name },
    { from_addr: info.from, from_address: fromAddress, from_display_name: "Wrong name" },
    { from_addr: '"Real, Name" <author@example.invalid>', from_display_name: "Real, Name" },
    { from_addr: 'Self <hidden@work.invalid> and punctuation, "Name" <a@b.invalid>',
      from_address: "A@B.INVALID", from_display_name: 'Self <hidden@work.invalid> and punctuation, "Name"' },
    { from_addr: '"Old Name" <a@b.invalid>', from_address: "different@b.invalid", from_display_name: "Old Name" },
    { from_addr: '"Old Name" <a@b.invalid>', from_display_name: "" },
    { from_addr: '"Old Name" <a@b.invalid>', from_display_name: "\ninvalid" },
    { from_addr: '"Legacy" <a@b.invalid>', from_address: "not a mailbox" },
    { from_addr: "a@b.invalid, b@b.invalid" },
    { from_addr: "Group: inside@b.invalid;" },
    { from_addr: "Group: inside@b.invalid;, Outside <outside@b.invalid>" },
    { from_addr: "invalid, valid@b.invalid" },
    { from_addr: "\ufeffA@B.INVALID\u00a0", from_display_name: "" },
  ];
  for (const input of fixtures) {
    add("sender", { input, parsed: addressParser(input.from_addr) }, {
      parts: sender.headerParts(input.from_addr), bare: sender.bareAddress(input.from_addr),
      address: sender.savedAddress(input), name: identity.savedName(input), matches: sender.cachedNameMatches(input),
    });
  }
  for (const [value, email = owner] of [
    [info.to], [[{ address: owner.toUpperCase() }]], [[{ email: owner }]],
    [[`Literal ${owner} <other@example.invalid>`]], [[`Literal <other@example.invalid> <${owner}>`]],
    [[`Literal <${owner}> broken`]], [[`Group: ${owner}, other@work.invalid;`]],
    [[`other@work.invalid, ${owner}`]], [[`=${owner} (display)`]], [[`other@work.invalid (${owner})`]],
    [[owner], `Display <${owner}>`], [{ address: owner }], [null], [[false, true, 2]], [undefined],
  ]) {
    const input = value === undefined ? "invalid" : JSON.stringify(value);
    const parserRows = parsedRows(Array.isArray(value) ? value.filter(row => typeof row === "string") : []);
    add("to_me", { input, owner: email, parserRows }, toMe.matches(input, email));
  }
}

function checkList() {
  for (const [input, needle, subject, snippet, from, name, address, uid, pending, repair] of [
    [JSON.stringify([{ name: '  A, "quoted" \\ name ', email: ' ONE@Work.invalid ' }, "two@work.invalid"]),
      "%_ À", "İSTANBUL À", "百分比 %_ ÀΣ", "Old name", "Display %_ À", owner, 1, false],
    [JSON.stringify(['"Α, Β" <a@b.invalid>, Other <b@b.invalid>']), "ος", "ΟΣ", "À", owner, "ΟΣ", "", 0, false],
    [JSON.stringify("a@b.invalid; c@b.invalid"), " C@", "cafÃ©", "FranÃ§ais", owner, "", "", 4, true, true],
    [JSON.stringify("a@b.invalid; c@b.invalid"), " C@", "cafÃ©", "FranÃ§ais", owner, "", "", 4, false],
    [JSON.stringify(["invalid, second@b.invalid"]), "second", "cafÃ©", "FranÃ§ais", "Old <a@b.invalid>", "Display", "invalid", -1, false, true],
    [JSON.stringify([{ name: "東京", address: " ", email: "alias@work.invalid" }]), "東京", "日本", "é", "Sender", "", "", 1, false],
    [JSON.stringify(['"A\\\" B, C" <first@b.invalid>; second@b.invalid']), "FIRST", "", "", "", "", "", 1, false],
    [JSON.stringify([{ address: 0, email: "fallback@b.invalid" }, null, "", false]), "fallback", "", "", "", "", "", 0, false],
    ["invalid", "%", "", "", "", "", "", 1, false],
    ["null", "", "", "", "", "", "", 1, false],
  ]) {
    const display = repair ? textEncoding.repairMojibake : value => value;
    const literal = list.normalize(needle);
    add("list", { input, needle, subject, snippet, from, name, address, displaySubject: display(subject), displaySnippet: display(snippet) }, {
      normalize: literal, text: list.text(subject, from, snippet),
      connected: list.connectedText(subject, from, snippet, name, address, uid, pending),
      savedTo: list.savedTo(input), first: list.firstDraftTo(input), matches: list.matchesDraftTo(input, literal),
    });
  }
}

function attachmentResult(attachments) {
  return attachments.map(({ filename, mimeType, fileBytes }) => ({ filename, mimeType, fileBytes: [...fileBytes] }));
}

function checkForward(archive, sources) {
  const [first, second] = sources;
  const metadata = Object.fromEntries(sources.map(source => [source.id, archive.originalMetadata(source.id)]));
  const raw = Object.fromEntries(sources.map(source => [source.id, archive.raw(source.id)]));
  const rawBytes = Object.fromEntries(Object.entries(raw).map(([id, bytes]) => [id, [...bytes]]));
  const limit = 25 * 1024 * 1024;
  const total = raw[first.id].length + raw[second.id].length;
  const reversed = [second, first];
  const review = forward.reviewOriginals(archive, sources, limit);
  const maxSources = Array.from({ length: 200 }, (_, i) => ({ ...first, id: `local-message:${i}` }));
  const maxMetadata = Object.fromEntries(maxSources.map(({ id }) => [id, metadata[first.id]]));
  assert.equal(review.totalBytes, total);
  for (const [selection, useMeta, cap] of [
    [sources, metadata, limit], [reversed, metadata, total], [sources, metadata, total - 1],
    [maxSources, maxMetadata, limit],
    [[first], { ...metadata, [first.id]: { ...metadata[first.id], subject: "\u0001\u200f/**|" } }, limit],
    [[first], { ...metadata, [first.id]: { ...metadata[first.id], subject: "🐈".repeat(60) } }, limit],
    [[first], { ...metadata, [first.id]: { ...metadata[first.id], subject: "", from: "", date: null } }, limit],
    [[first], { ...metadata, [first.id]: { ...metadata[first.id], size: Number.MAX_SAFE_INTEGER } }, limit],
    [sources, { ...metadata, [first.id]: { ...metadata[first.id], size: Number.MAX_SAFE_INTEGER },
      [second.id]: { ...metadata[second.id], size: Number.MAX_SAFE_INTEGER } }, limit],
    [[first], { ...metadata, [first.id]: { ...metadata[first.id], size: 1.1 } }, limit],
    [[first], { ...metadata, [first.id]: { ...metadata[first.id], size: 0 } }, limit],
    [[first], { ...metadata, [first.id]: { ...metadata[first.id], size: "12" } }, limit],
    [[first], { ...metadata, [first.id]: { ...metadata[first.id], size: 2 ** 53 } }, limit],
    [[first], { ...metadata, [first.id]: { ...metadata[first.id], rawSha: "A".repeat(64) } }, limit],
    [[first], {}, limit], [[{ ...first, folderId: local.TRASH_ID }], metadata, limit],
    [[first, first], metadata, limit], [[{ id: "other-source" }], metadata, limit],
    [null, metadata, limit], [[], metadata, limit],
    [Array.from({ length: 201 }, (_, i) => ({ ...first, id: `local-message:${i}` })), metadata, limit],
  ]) {
    const snapshot = useMeta === metadata ? archive : { originalMetadata: id => useMeta[id] };
    add("review", { sources: selection, metadata: useMeta, limit: cap },
      outcome(() => forward.reviewOriginals(snapshot, selection, cap)));
  }

  const badBytes = Buffer.from(raw[first.id]);
  badBytes[badBytes.length - 1] ^= 1;
  for (const [selection, proof, cap, bytes, useMeta = metadata] of [
    [sources, review.proof, total, raw],
    [reversed, forward.reviewOriginals(archive, reversed, limit).proof, total, raw],
    [reversed, review.proof, total, raw], [sources, "edited", total - 1, raw],
    [sources, review.proof, total - 1, raw],
    [sources, review.proof, limit, { ...raw, [first.id]: badBytes }],
    [sources, review.proof, limit, { ...raw, [first.id]: badBytes.subarray(1) }],
    [sources, review.proof, limit, { [second.id]: raw[second.id] }],
    ...[
      { subject: "New subject" }, { from: "New From" }, { date: "2026-12-05" },
      { rawSha: "1".repeat(64) }, { size: raw[first.id].length + 1 },
    ].map(patch => [sources, review.proof, limit, raw, { ...metadata, [first.id]: { ...metadata[first.id], ...patch } }]),
  ]) {
    const reads = [];
    const fixture = { originalMetadata: id => useMeta[id], raw: id => { reads.push(id); return bytes[id]; } };
    const expected = outcome(() => attachmentResult(forward.readOriginals(fixture, selection, proof, cap)));
    if (expected.ok) assert.deepEqual(reads, selection.map(source => source.id));
    if (selection === reversed && proof === review.proof || cap < total) assert.equal(reads.length, 0);
    add("read", { sources: selection, metadata: useMeta, proof, limit: cap, rawBytes: bytes === raw ? rawBytes :
      Object.fromEntries(Object.entries(bytes).map(([id, data]) => [id, [...data]])) }, expected);
  }
}

async function main() {
  const raw = [rawFixture(), rawFixture(true)];
  const parsed = await Promise.all(raw.map(bytes => local.parseArchive(bytes)));
  const message = { ...parsed[0].info, id: "source", accountId: account.id, threadId: "cached-thread",
    references: ["<source-references@example.invalid>"] };
  assert.ok(message.replyTo.length > 1);
  assert.equal(parsed[1].info.messageId, null);
  checkIdentity(message);
  await checkReply(message);
  await checkHeaders(raw[0], senderHeader);
  await checkSender(parsed[0].info);
  checkList();

  let store;
  let directory;
  try {
    // npm ci --ignore-scripts can leave the Electron binding unusable in Node.
    let native = true;
    try { new Database(":memory:").close(); }
    catch (error) {
      if (error.code !== "ERR_DLOPEN_FAILED" && !/Could not locate the bindings file/.test(error.message)) throw error;
      native = false;
    }
    if (native) {
      directory = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-rust-compose-"));
      store = local.createLocalStore(path.join(directory, "fixture.sqlite"));
    }
    const fixture = {};
    const sources = parsed.map(({ raw, info }, i) => {
      const id = store ? store.save(local.digest(raw), local.ARCHIVE_ID, parsed[i]).message_id : `local-message:fixture-${i}`;
      fixture[id] = { raw, meta: { from: info.from, subject: info.subject, date: info.date, folderId: local.ARCHIVE_ID,
        size: raw.length, rawSha: local.digest(raw) } };
      return { id, folderId: local.ARCHIVE_ID };
    });
    checkForward(store || { originalMetadata: id => fixture[id]?.meta, raw: id => fixture[id]?.raw }, sources);
    const result = spawnSync("cargo", ["run", "--quiet", "--locked", "--manifest-path",
      "rust/compose-reply/Cargo.toml", "--example", "parity"], {
      cwd: root, input: JSON.stringify(cases.map(row => row.request)), encoding: "utf8", maxBuffer: 8 * 1024 * 1024,
    });
    if (result.error) throw result.error;
    assert.equal(result.status, 0, result.stderr);
    const actual = JSON.parse(result.stdout);
    assert.equal(actual.length, cases.length);
    for (const [i, { request, expected, wire }] of cases.entries()) {
      assert.deepEqual(actual[i], expected, `case ${i + 1} (${request.op})`);
      if (wire) assert.deepEqual(await wireFields(actual[i]), wire, `case ${i + 1} (emitted MIME)`);
    }
    console.log(`Rust compose/reply parity passed (${cases.length} cases, ${store ? "SQLite archive" : "parsed MIME fixture archive"}).`);
  } finally {
    store?.close();
    if (directory) fs.rmSync(directory, { recursive: true, force: true });
  }
}
main().catch(error => { console.error(error); process.exitCode = 1; });
