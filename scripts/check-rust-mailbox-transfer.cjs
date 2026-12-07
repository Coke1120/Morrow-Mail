"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { createAccess, permission } = require("../host/mail/cross-mailbox-access");
const { createService: copyService } = require("../host/mail/cross-mailbox-copy");
const { createService: moveService } = require("../host/mail/cross-mailbox-move");
const movePolicy = require("../host/mail/cross-mailbox-move-policy");
const copyJournal = require("../host/mail/copy-recovery");
const moveJournal = require("../host/mail/move-recovery");
const folderJournal = require("../host/mail/folder-recovery");
const { createManager, protectedFolder } = require("../host/mail/folder-management");
const { ACCOUNT_ID: localId, ARCHIVE_ID, createLocalStore, digest, parseArchive } = require("../host/mail/local-folders");
const publicOwner = require("../shared/mail-context-owner");

const cases = [];
const add = (request, expected) => cases.push({ request, expected });
const ok = (value = null) => ({ ok: value });
async function outcome(work) {
  try { return ok(await work()); }
  catch (error) { assert.equal(typeof error.code, "string", error.stack); return { code: error.code }; }
}

async function accessChecks(directory) {
  const owner = () => ({ binding: "binding", generation: 1, revision: 1 });
  const account = { id: "dest", bodyEpoch: 1, username: "owner", imap_host: "imap.fixture.invalid", imap_port: 993, imap_tls: true };
  const source = { ...account, id: "source", username: "sender" };
  const valid = { id: "m", account_id: "source", folder_path: "INBOX", uid: 1, uid_validity: 1 };
  const check = (value, hint) => ({ accountId: value.id, emailId: "m", folderId: "INBOX", bodyEpoch: 1,
    connection: publicOwner.connection(value), ...hint });
  const items = [{ emailId: "m", accountId: "source" }];
  for (const [op, params, row, accountChange, request] of [
    ["destination", { destinationAccountId: localId }, valid, {}, { local: true, ownerMatches: true }],
    ["destination", { destinationOwner: check(account, { bodyEpoch: 2 }) }, valid, {}, { ownerMatches: false }],
    ["source", { items: [{ ...items[0], accountId: "dest" }] }, valid, {}, { account: "dest", ownerMatches: false }],
    ["source", {}, { ...valid, account_id: "other", is_draft: true }, {}, { ownerMatches: false }],
    ...[0, -1, 1.5, true, null, "01", "+1", "4294967296", "", 1, "4294967295"].map(uid => [
      "source", {}, { ...valid, uid }, {}, { ownerMatches: true },
    ]),
    ["source", {}, valid, { username: "owner" }, { ownerMatches: true, sameServerMailbox: true }],
    ["source", {}, { ...valid, is_draft: true }, {}, { ownerMatches: true }],
  ]) {
    const sending = { ...source, ...accountChange };
    const db = { accountById: id => id === "dest" ? account : sending, messageById: () => row, folderByPath: () => ({ path: "INBOX" }) };
    const access = createAccess({ db, owner, bindAccount: value => value, publicAccount: value => value,
      assertAccountCurrent() {}, identityReady() {} });
    const expected = await outcome(() => {
      access.capture({ destinationAccountId: "dest", destinationOwner: check(account), items,
        contextOwners: [check(sending)], ...params });
    });
    add({ op, destination: "dest", account: "source", uid: row.uid, uidValidity: row.uid_validity, draft: !!row.is_draft, ...request }, expected);
  }

  const store = createLocalStore(path.join(directory, "local-folders.sqlite"));
  try {
    const raw = Buffer.from("From: sender@fixture.invalid\r\nSubject: Archived fixture\r\n\r\nBody");
    const saved = store.save(digest(raw), ARCHIVE_ID, await parseArchive(raw));
    const emailId = saved.message_id;
    for (const [patch, code] of [[{}, null], [{ isDraft: true }, "copy_conflict"],
      [{ accountId: "other" }, "copy_conflict"]]) {
      const access = createAccess({
        db: { accountById: () => account }, owner, bindAccount: value => value,
        publicAccount: value => value, assertAccountCurrent() {},
        localArchive: () => ({ file: store.file, message: store.message,
          verify: id => ({ ...store.verify(id), ...patch }) }),
      });
      const expected = await outcome(() => {
        access.capture({ destinationAccountId: "dest", destinationOwner: check(account),
          items: [{ emailId, accountId: localId }] });
      });
      assert.deepEqual(expected, code ? { code } : ok());
      add({ op: "source", account: localId, destination: "dest", local: true,
        ownerMatches: !patch.accountId, draft: !!patch.isDraft }, expected);
    }
  } finally { store.close(); }

  assert.equal(movePolicy.enabled, true);
  const principal = { check() {} };
  for (const local of [false, true]) {
    for (const [profile, auth, transport] of [["gmail", "oauth2", "gmail_api"], ["gmail", "password", "gmail_api"],
      ["gmail", "oauth2", "imap"], ["custom", "oauth2", "gmail_api"]]) {
      const service = moveService({
        access: { capture: () => ({ sources: [{ local, owner: { account: { profile, auth_kind: auth, mail_transport: transport } } }] }) },
        journal: { assertIntegrity() {} }, copies: {},
      });
      const enabled = await service.answer({ action: "capabilities", items }, principal);
      if (!enabled.moveEnabled) assert.match(enabled.moveReason, /only for reviewed Gmail API sources/);
      add({ op: "move_source", local, profile, auth, transport }, enabled.moveEnabled ? ok() : { code: "move_unsupported" });
    }
  }

  for (const transfer of ["copy", "move"]) {
    const admitted = Object.assign(new Error("review admitted"), { code: "admitted" });
    const service = (transfer === "copy" ? copyService : moveService)({ access: { capture() { throw admitted; } } });
    const many = Array.from({ length: 51 }, (_, i) => ({ emailId: String(i), accountId: "source" }));
    for (const [input, mode] of [[null], [[]], [many], [many.slice(1)], [items], [[...items, ...items]],
      [[null]], [[{ ...items[0], accountId: "" }]], [[{ ...items[0], emailId: "🦀".repeat(101) }]], [items, "other"], [items, ""]]) {
      const result = await outcome(() => service.answer({ action: "review", items: input, mode }, principal));
      add({ op: "review", transfer, items: input, mode }, result.code === "admitted" ? ok() : result);
    }
  }
}

const userFolder = (id, name = id) => ({ id, name, type: "user", selectable: true, editable: true });

async function folderChecks() {
  for (const backend of ["gmail", "imap"]) {
    for (const folder of [userFolder("label"), { ...userFolder("label"), selectable: false },
      { ...userFolder("label"), selectable: undefined }, { ...userFolder("label"), readOnly: true },
      { ...userFolder("label"), wellKnown: "TrAsH" }, { ...userFolder("label"), type: "system" },
      { ...userFolder("INBOX"), type: "system", readOnly: true }, { ...userFolder("ınbox"), type: "ordinary" }]) {
      add({ op: "permission", backend, folder }, permission(folder, backend));
      add({ op: "protected", folder }, protectedFolder(folder));
    }
    for (const [patch, active, busy, gmailImap] of [
      [{}, false, false, false], [{}, true, true, false], [{}, false, true, false],
      [{ editable: false }, false, false, false], [{ flags: ["\\nOiNfErIoRs"] }, false, false, false],
      [{ readOnly: true }, false, false, false], [{ delimiter: null }, false, false, false],
      [{}, false, false, true],
    ]) {
      const folder = { ...userFolder("label"), delimiter: "/", ...patch };
      const journal = { recover() {}, list: () => active ? [{ id: "op", owner: "owner", phase: "uncertain",
        accountId: "a", sourceId: folder.id }] : [] };
      const client = { backend, gmailImap, accountId: "a", check() {}, blocked: () => busy,
        list: () => ({ delimiter: "/", folders: [folder] }) };
      const manager = createManager({ owner: () => ({ binding: "owner" }), journal: () => journal,
        withAccount: (_id, work) => work(client) });
      const { folders: [result] } = await manager.answer({ accountId: "a", action: "list" });
      add({ op: "folder_policy", backend, folder, delimiter: folder.delimiter, noInferiors: !!folder.flags, active, busy, gmailImap },
        { create: result.canCreate, deleteBlock: result.deletion.enabled ? null : result.deletion.reason });
    }
    const parent = { ...userFolder("Parent-id", "Parent-name"), delimiter: "/" };
    const longParent = { ...userFolder("Q".repeat(4095)), delimiter: "/" };
    const cases = [
      ...["", "\uFEFF\u00A0草稿\u3000", "\u0085inside\u0085", "inbox", "ınbox", "a/b", "a\0b", "a\u007fb",
        "a\tb", "🦀".repeat(100), "🦀".repeat(101), null].map(input => ({ input, delimiter: "/" })),
      { input: " Name ", delimiter: "::", parent: { ...parent, delimiter: "::" } },
      { input: "Name::child", delimiter: "::" }, { input: "Name", delimiter: "" },
      { input: "Child", delimiter: "/", parent },
      { input: "Σ", delimiter: "/", existing: [userFolder("σ")] },
      { input: "ΟΣ", delimiter: "/", existing: [userFolder("ος")] },
      { input: "é", delimiter: "/", existing: [userFolder("e\u0301")] },
      { input: "x", delimiter: "/", parent: longParent },
    ];
    for (const { input, delimiter, parent, existing = [] } of cases) {
      const resolved = delimiter || null;
      const folders = parent ? [parent, ...existing] : [...existing];
      const journal = { recover() {}, list: () => [], insert: row => row, update: (id, _before, patch) => ({ id, ...patch }) };
      let target, writes = 0;
      const client = { backend, accountId: "a", check() {}, refreshCache() {},
        list: () => ({ delimiter: resolved, folders }),
        create(value) { writes++; target = value; folders.push(userFolder(value)); } };
      const manager = createManager({ journal: () => journal, withAccount: (_id, work) => work(client) });
      const result = await outcome(async () => {
        const review = await manager.answer({ accountId: "a", action: "review", intent: "create", folderId: parent?.id });
        await manager.answer({ accountId: "a", action: "create", reviewId: review.reviewId, name: input });
        return target;
      });
      assert.equal(writes, result.code ? 0 : 1);
      add({ op: "folder", backend, input, delimiter, parent, existing: parent ? [parent, ...existing] : existing }, result);
    }
  }
  for (const owner of ["other", null]) {
    const journal = { recover() {}, read: () => owner && { accountId: owner } };
    const manager = createManager({ owner: () => ({}), journal: () => journal });
    add({ op: "receipt_owner", account: "a", owner },
      await outcome(() => manager.answer({ accountId: "a", action: "undo", operationId: "receipt" })));
  }
}

async function recoveryChecks(directory) {
  const sha = copyJournal.digest;
  const moveRecord = (id, phase, attempt) => ({
    id, phase, attempt, updatedAt: 1, sourceKey: sha(id),
    copy: { id: "verified-copy", proof: sha("copy") },
    source: { accountId: "a", providerId: "e", rawSha: sha("message"), binding: sha("binding") },
    destination: { accountId: "b", folderId: "inbox" },
  });
  const recover = (name, module, phases, record, result) => {
    const file = path.join(directory, name + ".sqlite");
    let journal = module.createJournal(file);
    try {
      for (const phase of phases) journal.insert(record(phase));
    } finally { journal.close(); }
    journal = module.createJournal(file);
    try {
      journal.recover(2);
      for (const phase of phases) add({ op: name + "_restart", phase }, result(journal.read(phase)));
    } finally { journal.close(); }
  };
  recover("copy", copyJournal, copyJournal.PHASES, phase => ({
    id: phase, phase, updatedAt: 1, key: sha(phase), sourceKey: sha("source"), destinationKey: sha("destination"),
  }), row => row.phase);
  recover("move", moveJournal, moveJournal.PHASES, phase => moveRecord(phase, phase, 1), row => row.phase);
  recover("folder", folderJournal, ["pending", "paused", "running", "recoverable", "uncertain", "cancelled", "deleted", "restored", "created"],
    phase => ({ id: phase, accountId: "a", owner: sha("a"), sourceId: phase, phase, updatedAt: 1 }),
    row => row.updatedAt === 2 ? [row.phase, row.reason] : null);

  for (const attempt of [1, 999, 1000]) {
    const journal = moveJournal.createJournal(path.join(directory, `move-${attempt}.sqlite`));
    try {
      journal.insert(moveRecord("test", "not_trashed", attempt));
      add({ op: "attempt", phase: "not_trashed", attempt }, await outcome(() => {
        return journal.update("test", ["not_trashed", "source_trashed"], { phase: "prepared", attempt: attempt + 1 }).attempt;
      }));
    } finally { journal.close(); }
  }
}

async function copyFailures(directory) {
  const raw = Buffer.from("From: sender@fixture.invalid\r\nSubject: Test\r\n\r\nBody");
  for (const [submitted, issued, rejected, backend, badReadback] of [
    [false, false, false, "imap", false], [true, undefined, false, "imap", false],
    [true, false, false, "imap", false], [true, false, true, "gmail", false],
    [true, undefined, false, "imap", true],
  ]) {
    const journal = copyJournal.createJournal(path.join(directory, `copy-${cases.length}.sqlite`));
    const key = copyJournal.digest;
    const session = {
      backend, check() {}, readSource: () => ({ raw }), expected: () => ({}),
      sourceKey: () => key("source"), destinationKey: () => key("dest"),
      async upload(_snapshot, _expected, before) {
        if (submitted) before();
        if (badReadback) return { accountId: "b", folderId: "folder" };
        throw Object.assign(new Error("fixture"), { operationIssued: issued, status: 403,
          gmailDiagnostic: rejected ? { status: 403 } : undefined });
      },
      readDestination() { throw new Error("partial readback"); },
    };
    const access = {
      capture: () => ({ sources: [{ id: "m", accountId: "a" }], destination: { accountId: "b" } }),
      review: () => ({ id: "folder" }), withCopy: (_t, _s, _d, work) => work(session),
    };
    try {
      const service = copyService({ access, journal });
      const { reviewId } = await service.answer({ action: "review", items: [{ emailId: "m", accountId: "a" }] });
      const work = service.answer({ action: "copy", reviewId, emailId: "m", accountId: "a" });
      if (!submitted || rejected) await assert.rejects(work, /fixture/);
      else assert.equal((await work).status, "unknown");
      add({ op: "copy_failure", submitted, issued, rejected }, journal.list()[0].phase);
    } finally { journal.close(); }
  }
}

async function copyProofChecks() {
  const raw = Buffer.from("From: sender@fixture.invalid\r\nSubject: Verified\r\n\r\nBody");
  const sha = copyJournal.digest;
  const proof = require("../host/mail/copy-message").inspect(raw);
  const session = {
    backend: "imap", check() {}, readSource: () => ({ raw }), expected: () => ({}),
    sourceKey: () => sha("source"), destinationKey: () => sha("dest"),
    sourceBinding: sha("source-binding"), destinationBinding: sha("dest-binding"), folderProof: sha("folder"),
    readDestination: () => ({ raw }), verifyState() {},
  };
  for (const phase of [null, ...copyJournal.PHASES]) {
    for (const receiptMatches of [true, false]) {
      const record = phase && {
        id: "verified-copy", phase, rawSha: proof.rawSha, sourceKey: session.sourceKey(),
        destinationKey: session.destinationKey(), sourceBinding: session.sourceBinding,
        destinationBinding: session.destinationBinding, folderProof: receiptMatches ? session.folderProof : sha("old-folder"),
        expected: {}, destination: { accountId: "b", folderId: "folder" },
      };
      const service = copyService({
        access: { withCopy: (_t, _s, _d, work) => work(session) },
        journal: { find: () => record, read: () => record },
      });
      const expected = await outcome(() => service.verifyExistingOnly({}, {}, {}, () => undefined));
      add({ op: "verified_copy", phase, receiptMatches }, expected);
    }
  }
}

async function moveFailures(directory) {
  const sha = moveJournal.digest;
  const sourceProof = { accountId: "a", providerId: "message", rawSha: sha("raw"), proof: sha("source") };
  const principal = { check() {} };
  const items = [{ emailId: "m", accountId: "a" }];
  const verified = {
    receipt: { id: "copy", sourceKey: sha("source"), destination: { accountId: "b", folderId: "folder" } },
    receiptProof: sha("verified"), proof: { size: 1 }, assertReceipt() {}, verifiedAt: 0,
  };
  for (const [submitted, acknowledged, issued] of [
    [false, false, undefined], [false, false, false], [true, false, false], [true, false, undefined],
    [true, true, false],
  ]) {
    const journal = moveJournal.createJournal(path.join(directory, `move-failure-${cases.length}.sqlite`));
    const failure = Object.assign(new Error("fixture"), { operationIssued: issued });
    const update = journal.update.bind(journal);
    journal.update = (id, before, patch) => {
      if (acknowledged && patch.phase === "source_trashed") throw failure;
      return update(id, before, patch);
    };
    const session = {
      sourceBackend: "gmail", sourceBinding: sha("binding"), destinationBinding: sha("recipient"),
      reviewSourceMove: () => sourceProof,
      async trashSource(_snapshot, _proof, before) {
        if (submitted) before();
        if (!acknowledged) throw failure;
        return { providerId: "message" };
      },
    };
    const access = {
      capture: () => ({ sources: [{ id: "m", accountId: "a", owner: {
        account: { profile: "gmail", auth_kind: "oauth2", mail_transport: "gmail_api" },
      } }], destination: { accountId: "b" } }),
      review: () => ({ id: "folder" }),
    };
    const copies = { verifyExistingOnly: (_t, _s, _d, work) => work({ ...verified, session }) };
    try {
      const service = moveService({ access, journal, copies, clock: () => 0 });
      const { reviewId } = await service.answer({ action: "review", items }, principal);
      const work = service.answer({ action: "move", reviewId, emailId: "m", accountId: "a", confirmed: true }, principal);
      if (!submitted && issued !== false) await assert.rejects(work, /fixture/);
      else assert.equal((await work).status, !acknowledged && issued === false ? "source_retained" : "unknown");
      const phase = journal.list()[0].phase;
      add({ op: "move_failure", submitted, acknowledged, issued }, phase === "prepared" ? null : phase);
    } finally { journal.close(); }
  }
}

function run(command, args, input) {
  const result = spawnSync(command, args, { encoding: "utf8", input, timeout: 90_000, maxBuffer: 8 * 1024 * 1024 });
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stderr || result.stdout);
  return result.stdout;
}

async function main() {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-rust-mailbox-transfer-"));
  try {
    await accessChecks(directory);
    await folderChecks();
    await recoveryChecks(directory);
    await copyFailures(directory);
    await copyProofChecks();
    await moveFailures(directory);
    const manifest = path.resolve(__dirname, "../rust/mailbox-transfer/Cargo.toml");
    const build = run("cargo", ["build", "--locked", "--manifest-path", manifest, "--example", "parity",
      "--message-format=json-render-diagnostics"]);
    const artifact = build.trim().split("\n").map(line => JSON.parse(line))
      .find(row => row.reason === "compiler-artifact" && row.target.name === "parity" && row.executable);
    assert.ok(artifact, "Cargo did not report the parity executable");
    const results = JSON.parse(run(artifact.executable, [], JSON.stringify(cases.map(row => row.request))));
    assert.equal(results.length, cases.length);
    for (const [index, { request, expected }] of cases.entries()) {
      assert.deepEqual(results[index], expected, `Case ${index}: ${JSON.stringify(request).slice(0, 120)}`);
    }
    run("cargo", ["test", "--locked", "--offline", "--manifest-path", manifest, "--lib", "ipc::tests"]);
    console.log(`Mailbox transfer parity passed (${cases.length} cases)`);
  } finally { fs.rmSync(directory, { recursive: true, force: true }); }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
