"use strict";

const { lstatSync, promises: fs, unlinkSync } = require("node:fs");
const { randomUUID } = require("node:crypto");
const path = require("node:path");
const { isPromise } = require("node:util").types;
const { LIMITS } = require("./attachment-cache");

const NAME_BYTES = 120;
const MAX_FILES = 65535; // Also the existing ZIP file-count limit.
const DEVICE_NAME = /^(?:con|prn|aux|nul|conin\$|conout\$|com[1-9¹²³]|lpt[1-9¹²³]) *(?:\.|$)/i;
const issue = (code, message) => Object.assign(new Error(message), { code });
const nameKey = name => name.normalize("NFC").toUpperCase();

function trimToBytes(text, available) {
  let output = "", remaining = available;
  for (const char of text) {
    remaining -= Buffer.byteLength(char);
    if (remaining < 0) break;
    output += char;
  }
  return output;
}

function outputName(rawName, taken, cursors) {
  let name = path.win32.basename(String(rawName || "").replace(/[\p{Cc}\p{Cf}\p{Cs}]/gu, ""))
    .replace(/[<>:"|?*]/g, "_").trim().replace(/[. ]+$/g, "").normalize("NFC");
  if (!name) name = "attachment";
  if (DEVICE_NAME.test(name)) name = "_" + name;
  const extension = path.extname(name);
  const ext = Buffer.byteLength(extension) <= 16 ? extension : "";
  const stem = ext ? name.slice(0, -ext.length) : name;
  function fit(suffix) {
    const room = NAME_BYTES - Buffer.byteLength(suffix + ext);
    const clipped = limit => trimToBytes(stem, limit).replace(/[. ]+$/g, "");
    const candidate = clipped(room) + suffix + ext;
    // Clipping followed by trimming can expose a device name that was not
    // reserved when it still had its full suffix.
    return DEVICE_NAME.test(candidate) ? "_" + clipped(room - 1) + suffix + ext : candidate;
  }
  const base = fit("") || "attachment";
  const key = nameKey(base);
  let candidate = base;
  let next = cursors.get(key) || 2;
  while (taken.has(nameKey(candidate))) candidate = fit("-" + next++);
  taken.add(nameKey(candidate));
  cursors.set(key, next);
  return candidate;
}

async function directoryIdentity(directory) {
  const real = await fs.realpath(directory);
  const stat = await fs.stat(real, { bigint: true });
  if (!stat.isDirectory()) throw issue("destination-changed", "Choose an available folder.");
  return { real, dev: stat.dev, ino: stat.ino, birthtimeNs: stat.birthtimeNs };
}

function sameEntry(left, right) {
  return left.dev === right.dev && left.ino === right.ino && left.birthtimeNs === right.birthtimeNs;
}

async function checkDirectory(destination) {
  let current;
  try { current = await directoryIdentity(destination.real); } catch { /* unavailable */ }
  if (!current || current.real !== destination.real || !sameEntry(current, destination)) {
    throw issue("destination-changed", "The reviewed folder is no longer available.");
  }
}

async function checkTarget(target, created) {
  const current = await fs.lstat(target, { bigint: true }).catch(() => null);
  if (!current?.isFile() || !sameEntry(current, created)) {
    throw issue("destination-changed", "The reviewed file path changed.");
  }
}

async function writeReviewed(destination, filename, data, check) {
  const target = path.join(destination.real, filename);
  let file, created, writeCompleted = false;
  try {
    await checkDirectory(destination);
    check();
    // Exclusive creation claims the reviewed name on every supported volume.
    // All bytes are written through that handle, never through a reopened path.
    file = await fs.open(target, "wx", 0o600);
    created = await file.stat({ bigint: true });
    await checkTarget(target, created);
    await checkDirectory(destination);
    check();
    await file.writeFile(data);
    writeCompleted = true;
    await file.close();
  } catch (error) {
    let cleanupFailed = !!file;
    if (created && (created.ino !== 0n || created.birthtimeNs !== 0n)) {
      try {
        const current = lstatSync(target, { bigint: true });
        if (current.isFile() && sameEntry(current, created)) {
          unlinkSync(target);
          cleanupFailed = false;
        }
      } catch { /* the output may already have moved or been replaced */ }
    }
    if (file) await file.close().catch(() => {});
    return { failure: error || issue("write-failed", "The reviewed file could not be saved."), cleanupFailed, writeCompleted };
  }
  // A completed write still counts if the source changes or the user cancels
  // while the write finishes. Preserve the result and report the failed check.
  try {
    await checkDirectory(destination);
    await checkTarget(target, created);
    check();
    return { cleanupFailed: false };
  } catch (verificationFailure) {
    return { cleanupFailed: false, verificationFailure };
  }
}

function failureStatus(error, stage, signal) {
  const code = error?.code;
  if (code === "EEXIST" && stage === "write") return "collision";
  if (["destination-changed", "too-large", "source-unavailable"].includes(code)) return code;
  if ((signal?.aborted && error === signal.reason) || code === "cancelled" || error?.name === "AbortError") return "cancelled";
  return stage === "source" ? "source-unavailable" : "write-failed";
}

function checkCancellation(signal) {
  if (signal?.aborted) throw issue("cancelled", "Cancelled.");
}

function assertCurrentSource(source) {
  try {
    const current = source.assertCurrent();
    if (isPromise(current)) {
      current.catch(() => {});
      throw new Error("The attachment check must be synchronous.");
    }
    if (current === false) throw new Error("Attachment changed.");
  } catch {
    throw issue("source-unavailable", "The source attachment changed or is unavailable.");
  }
}

function createAttachmentSaveList({ readBytes }) {
  if (typeof readBytes !== "function") throw new TypeError("An attachment reader is required.");
  const prepared = new WeakMap();

  // The engine supplies one synchronous live check per captured attachment.
  // Keep those closures private; confirmation must use the reviewed object.
  async function prepare(directory, sources) {
    if (typeof directory !== "string" || !path.isAbsolute(directory) || !Array.isArray(sources) ||
        !sources.length || sources.length > MAX_FILES) throw issue("invalid-review", "Choose a folder and at least one attachment.");
    const seen = new Set();
    const selections = sources.map(source => {
      const { accountId, emailId, attachmentId, filename, size, assertCurrent } = source || {};
      if ([accountId, emailId, attachmentId].some(id => typeof id !== "string" || !id || id.length > 512) ||
          typeof assertCurrent !== "function") throw issue("invalid-review", "An attachment selection is no longer valid.");
      const key = JSON.stringify([accountId, emailId, attachmentId]);
      if (seen.has(key)) throw issue("invalid-review", "Review the duplicate attachment selection.");
      seen.add(key);
      return { accountId, emailId, attachmentId, filename, size, assertCurrent };
    });
    const destination = await directoryIdentity(directory);
    const taken = new Set((await fs.readdir(destination.real)).map(nameKey));
    await checkDirectory(destination);
    const cursors = new Map();
    const rows = selections.map(({ accountId, emailId, attachmentId, filename }) =>
      Object.freeze({ accountId, emailId, attachmentId, filename: outputName(filename, taken, cursors) }));
    const review = Object.freeze({ directory: destination.real, files: Object.freeze(rows) });
    prepared.set(review, { destination, selections });
    return review;
  }

  async function save(review, { signal } = {}) {
    const plan = prepared.get(review);
    if (!plan) throw issue("invalid-review", "Review the selected attachments and folder again.");
    prepared.delete(review);
    const outcomes = [];
    let transferred = 0;
    for (const [index, source] of plan.selections.entries()) {
      const row = review.files[index];
      let stage = "destination", failure, cleanupFailed = false, data, verificationFailure, writeCompleted;
      const checkSource = () => {
        checkCancellation(signal);
        assertCurrentSource(source);
      };
      try {
        checkCancellation(signal);
        await checkDirectory(plan.destination);
        stage = "source";
        checkSource();
        const maxBytes = Math.min(LIMITS.fileBytes, LIMITS.zipBytes - transferred);
        if ((maxBytes === 0 && source.size !== 0) || (Number.isSafeInteger(source.size) && source.size > maxBytes)) {
          throw issue("too-large", "This file exceeds the remaining download limit.");
        }
        data = await readBytes({ accountId: source.accountId, emailId: source.emailId, attachmentId: source.attachmentId },
          { signal, maxBytes });
        if (!Buffer.isBuffer(data)) throw issue("source-unavailable", "No complete attachment was returned.");
        transferred = Math.min(LIMITS.zipBytes, transferred + data.length);
        if (data.length > maxBytes) throw issue("too-large", "This file exceeds the remaining download limit.");
        checkSource();
        stage = "write";
        ({ failure, cleanupFailed, verificationFailure, writeCompleted } = await writeReviewed(plan.destination, row.filename, data, checkSource));
      } catch (error) {
        failure = error || (signal?.aborted && error === signal.reason
          ? issue("cancelled", "Cancelled.") : issue("source-unavailable", "The attachment could not be read."));
      }
      if (failure) {
        const result = { ...row, status: failureStatus(failure, stage, signal), cleanupFailed };
        if (writeCompleted) result.verification = "write-unconfirmed";
        outcomes.push(result);
      }
      else {
        const result = { ...row, status: "saved", bytes: data.length, cleanupFailed };
        if (verificationFailure) result.verification = failureStatus(verificationFailure, "write", signal);
        outcomes.push(result);
      }
    }
    return outcomes;
  }

  return { prepare, save };
}

function selectionKey({ accountId, emailId, attachmentId }) {
  return JSON.stringify([accountId, emailId, attachmentId]);
}

function createAttachmentSaveSessions({ capture, chooseFolder, requests }) {
  const sessions = new WeakMap();
  const retryable = new Set(["collision", "cancelled", "source-unavailable", "destination-changed", "too-large", "write-failed"]);

  function open(owner) {
    const entries = new Map();
    const state = { entries, review: null, request: null, retryStage: null };
    state.saver = createAttachmentSaveList({ readBytes: (source, options) =>
      entries.get(selectionKey(source)).read(options) });
    const clear = () => {
      if (sessions.get(owner) === state) sessions.delete(owner);
      owner.removeListener("did-start-navigation", navigate);
      owner.removeListener("destroyed", clear);
      state.request?.controller.abort(issue("cancelled", "Cancelled."));
    };
    const navigate = (_event, _url, inPage, mainFrame) => { if (mainFrame && !inPage) clear(); };
    owner.on("did-start-navigation", navigate);
    owner.once("destroyed", clear);
    state.clear = clear;
    sessions.set(owner, state);
    return state;
  }

  async function handle(owner, params) {
    const { action } = params || {};
    const found = sessions.get(owner);
    if (action === "clear" && !found) return { items: [] };
    if (!found && action !== "add") throw issue("invalid-review", "Add attachments to the save list first.");
    const state = found || open(owner);
    if (state.request) throw issue("busy", "Wait for the current attachment save to finish.");
    const list = () => Array.from(state.entries.values(), source => source.display);
    const revalidateRetry = () => {
      let unavailable = 0;
      for (const [id, source] of state.entries) {
        try { assertCurrentSource(source); }
        catch { state.entries.delete(id); unavailable++; }
      }
      return { items: list(), unavailable };
    };
    if ((state.retryStage === "results" && !["retry", "clear"].includes(action))
        || (state.retryStage && action === "add")) throw issue("invalid-review", "Review the previous save results first.");
    switch (action) {
      case "add": {
        const source = capture(params);
        const id = selectionKey(source);
        if (!state.entries.has(id) && state.entries.size >= MAX_FILES) throw issue("invalid-review", "The save list is full.");
        source.display = { id, filename: source.filename, ...source.message };
        state.entries.set(id, source);
        state.review = null;
        return { items: list() };
      }
      case "retry":
        if (state.retryStage !== "results") throw issue("invalid-review", "There are no failed files to review.");
        state.retryStage = "review";
        return revalidateRetry();
      case "remove":
        state.entries.delete(params.id);
        state.review = null;
        return { items: list() };
      case "revise":
        state.review = null;
        return { items: list() };
      case "clear":
        state.clear();
        return { items: [] };
      case "prepare":
      case "save":
        break;
      default:
        throw issue("invalid-review", "This attachment save action is unavailable.");
    }
    if (!state.entries.size) throw issue("invalid-review", "Add attachments to the save list first.");
    if (action === "save" && (!state.review || state.review.id !== params.reviewId)) {
      throw issue("invalid-review", "Review the selected attachments and folder again.");
    }
    const request = requests.begin(params, owner);
    state.request = request;
    try {
      if (action === "prepare") {
        state.review = null;
        if (state.retryStage === "review") {
          const ready = revalidateRetry();
          if (ready.unavailable) return ready;
        }
        const directory = await chooseFolder(owner);
        request.signal.throwIfAborted();
        if (!directory) return { cancelled: true };
        if (state.retryStage === "review") {
          const ready = revalidateRetry();
          if (ready.unavailable) return ready;
        }
        const plan = await state.saver.prepare(directory, Array.from(state.entries.values()));
        request.signal.throwIfAborted();
        const id = randomUUID();
        state.review = { id, plan };
        const files = plan.files.map(row => {
          const display = state.entries.get(selectionKey(row)).display;
          return { ...display, filename: row.filename, originalName: display.filename };
        });
        return { reviewId: id, directory: plan.directory, files };
      }
      const { plan } = state.review;
      state.review = null;
      const outcomes = await state.saver.save(plan, { signal: request.signal });
      const files = outcomes.map(row => {
        const id = selectionKey(row);
        const eligible = retryable.has(row.status) && !row.cleanupFailed && !row.verification;
        const file = { ...state.entries.get(id).display, filename: row.filename,
          status: row.status, verification: row.verification, cleanupFailed: row.cleanupFailed, retryable: eligible };
        if (!eligible) state.entries.delete(id);
        return file;
      });
      state.request = null;
      if (state.entries.size) state.retryStage = "results";
      else state.clear();
      return { files };
    } finally {
      state.request = null;
      request.finish();
    }
  }

  return { handle };
}

module.exports = { createAttachmentSaveList, createAttachmentSaveSessions };
