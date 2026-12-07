"use strict";

const fs = require("node:fs/promises");
const { statSync } = require("node:fs");
const path = require("node:path");
const { execFile } = require("node:child_process");
const { pipeline } = require("node:stream/promises");
const { digest } = require("./local-folders");
const { reviewOriginals } = require("./forward-originals");
const { entries, LIMITS, metadata } = require("./mbox-reader");

const MAX_MESSAGES = 50;
const MAX_BYTES = 64 * 1024 * 1024;
const ENVELOPE = Buffer.from("From - Thu Jan  1 00:00:00 1970\n");
const FRAME_MAGIC = Buffer.from("MFR1");
const unsupported = index => new Error(`Message ${index + 1} cannot round-trip through mboxrd. Save its original EML separately or select other messages.`);

function review(archive, sources) {
  if (!Array.isArray(sources) || sources.length < 1 || sources.length > MAX_MESSAGES) {
    throw new Error("Select 1–50 messages from Local Folders.");
  }
  const result = reviewOriginals(archive, sources, MAX_BYTES);
  if (result.overLimit || result.items.some(item => item.size > LIMITS.message)) {
    throw new Error("Export supports up to 32 MiB per message and 64 MiB of originals per archive.");
  }
  return result;
}

function mboxFrameExecutable() {
  const configured = process.env.MORROW_RUST_MBOXRD_FRAME;
  if (configured !== undefined) return path.isAbsolute(configured) ? configured : undefined;
  if (!process.versions.electron || !path.isAbsolute(process.resourcesPath || "") || !require("electron").app.isPackaged) return;

  const name = process.platform === "win32" ? "morrow-mboxrd-frame.exe" : "morrow-mboxrd-frame";
  const bundled = path.join(process.resourcesPath, "morrow-rust", name);
  try {
    if (statSync(bundled, { throwIfNoEntry: false })?.isFile()) return bundled;
  } catch {
    // An inaccessible bundled helper leaves the JavaScript fallback in charge.
  }
}

async function frameWithRust(executable, body, original) {
  let child;
  const response = new Promise((resolve, reject) => {
    child = execFile(executable, [], {
      encoding: "buffer", env: {}, timeout: 2000, killSignal: "SIGKILL", windowsHide: true,
      // Each added quote takes five bytes of input and, except at EOF, an LF.
      maxBuffer: FRAME_MAGIC.length + body.length + Math.ceil(body.length / 6),
    }, (error, stdout) => error ? reject(error) : resolve(stdout));
  });
  const [written, read] = await Promise.allSettled([child ? pipeline([body], child.stdin) : null, response]);
  if (written.status !== "fulfilled" || read.status !== "fulfilled" ||
      !read.value.subarray(0, FRAME_MAGIC.length).equals(FRAME_MAGIC)) return;
  const candidate = read.value.subarray(FRAME_MAGIC.length);
  const bytes = candidate.toString("latin1");
  // Reversibility plus no bare From line proves the quoting is canonical.
  if (!/(^|\n)From /.test(bytes) && bytes.replace(/(^|\n)>(>*From )/g, "$1$2") === original) return candidate;
}

async function frame(raw, index, helper) {
  // latin1 maps each octet to one code unit, including binary MIME. Match
  // physical LF-delimited lines and leave every original line ending intact.
  const bytes = raw.toString("latin1");
  const divider = /\r?\n\r?\n/.exec(bytes);
  if (!divider || !bytes.endsWith("\n")) throw unsupported(index);
  const bodyStart = divider.index + divider[0].length;
  const body = bytes.slice(bodyStart);
  if (helper.executable && body.length <= LIMITS.message) {
    const candidate = await frameWithRust(helper.executable, raw.subarray(bodyStart), body);
    if (candidate) return [ENVELOPE, raw.subarray(0, bodyStart), candidate];
    helper.executable = undefined;
  }
  const escaped = body.replace(/(^|\n)(>*From )/g, "$1>$2");
  return [ENVELOPE, raw.subarray(0, bodyStart), Buffer.from(escaped, "latin1")];
}

async function save(archive, sources, proof, pick) {
  const reviewed = review(archive, sources);
  if (reviewed.proof !== proof) throw new Error("The selected originals changed. Review your selection again.");
  const destination = await pick();
  if (!destination) return { cancelled: true };
  if (review(archive, sources).proof !== proof) throw new Error("The selected originals changed. Review your selection again.");

  const hashes = reviewed.items.map(item => archive.originalMetadata(item.id).rawSha);
  const helper = { executable: mboxFrameExecutable() };
  const staged = await fs.mkdtemp(path.join(path.dirname(destination), ".morrow-mbox-"));
  const temporary = path.join(staged, "archive");
  try {
    const file = await fs.open(temporary, "wx+", 0o600);
    try {
      for (const [index, item] of reviewed.items.entries()) {
        const original = archive.originalMetadata(item.id);
        if (!original || original.folderId !== sources[index].folderId || original.rawSha !== hashes[index] || original.size !== item.size) {
          throw new Error("A selected original is unavailable. Review your selection again.");
        }
        const raw = archive.raw(item.id);
        if (digest(raw) !== hashes[index]) throw new Error("A selected original changed. Review your selection again.");
        for (const bytes of await frame(raw, index, helper)) await file.writeFile(bytes);
      }
      let index = 0;
      try {
        for await (const entry of entries(file, 0, { variant: "mboxrd" })) {
          if (entry.failure || !entry.raw || digest(entry.raw) !== hashes[index]) throw unsupported(index);
          const flags = metadata(entry.raw);
          if (flags.partial || flags.expunged) throw unsupported(index);
          index++;
        }
      } catch {
        throw unsupported(index);
      }
      if (index !== hashes.length) throw unsupported(index);
      await file.sync();
    } finally {
      await file.close();
    }
    // A same-directory hard link publishes only a fully verified archive and
    // cannot replace any file, including an existing symlink or a racing save.
    try {
      await fs.link(temporary, destination);
    } catch (error) {
      if (error.code === "EEXIST") throw new Error("That destination already exists. Choose a new filename.");
      throw new Error("The archive could not be saved safely. Choose a different local destination.");
    }
    return { saved: true, count: reviewed.items.length };
  } finally {
    await fs.rm(staged, { recursive: true, force: true });
  }
}

module.exports = { review, save };
