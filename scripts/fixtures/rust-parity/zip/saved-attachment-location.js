"use strict";

const fs = require("node:fs/promises");
const path = require("node:path");
const { randomUUID } = require("node:crypto");
const { performance } = require("node:perf_hooks");

const ttlMs = 5 * 60 * 1000;
const unavailable = "This save location is no longer available. The file may have moved or changed.";
const identityFields = ["dev", "ino", "birthtimeNs", "mtimeNs", "ctimeNs", "size"];

function firstPartyReader(owner, frame, readerUrl) {
  const url = frame?.url;
  if (!owner || owner.isDestroyed() || frame !== owner.mainFrame || frame?.detached
      || typeof url !== "string" || url !== owner.getURL?.()) return false;
  const page = url.split("#", 1)[0];
  return page === readerUrl || page === readerUrl + "?role=reader";
}

function createSavedAttachmentLocations({ now = () => performance.now() } = {}) {
  const windows = new WeakMap();

  function capture(owner, frame, readerUrl) {
    if (!firstPartyReader(owner, frame, readerUrl)) return null;
    let view = windows.get(owner);
    if (!view) {
      view = { generation: 0, receipt: null };
      windows.set(owner, view);
      owner.on("did-start-navigation", (_event, _url, inPage, mainFrame) => {
        if (mainFrame && !inPage) { view.generation++; view.receipt = null; }
      });
      owner.once("destroyed", () => windows.delete(owner));
    }
    const generation = ++view.generation;
    view.receipt = null;
    return {
      async write(target, data, exclusive) {
        // Record the identity on the handle that wrote the bytes, before
        // closing it. A path stat after saving could describe a replacement.
        const file = await fs.open(target, exclusive ? "wx" : "w", 0o600);
        try {
          await file.writeFile(data);
          return await file.stat({ bigint: true }).catch(() => null);
        } finally { await file.close(); }
      },
      finish(target, stat) {
        if (view.generation !== generation || !firstPartyReader(owner, frame, readerUrl)) return null;
        if (!path.isAbsolute(target) || !stat?.isFile() || stat.ino === 0n) return null;
        const token = randomUUID();
        const filename = path.basename(target).replace(/[\p{Cc}\p{Cf}\p{Cs}]/gu, "�");
        view.receipt = { token, target, stat, expires: now() + ttlMs };
        return { token, filename, expiresInMs: ttlMs };
      },
    };
  }

  async function reveal(owner, frame, readerUrl, params, showItemInFolder) {
    const reject = () => { throw new Error(unavailable); };
    if (!firstPartyReader(owner, frame, readerUrl) || typeof params?.token !== "string"
        || Object.keys(params).length !== 1) return reject();
    const view = windows.get(owner);
    const receipt = view?.receipt;
    if (!receipt || params.token !== receipt.token) return reject();
    view.receipt = null;
    const generation = view.generation;
    if (receipt.expires <= now()) return reject();

    const stat = await fs.lstat(receipt.target, { bigint: true }).catch(() => null);
    if (!stat?.isFile() || !identityFields.every(field => stat[field] === receipt.stat[field])
        || view.generation !== generation || receipt.expires <= now()
        || !firstPartyReader(owner, frame, readerUrl)) return reject();
    showItemInFolder(receipt.target);
    return { revealed: true };
  }

  return { capture, reveal };
}

module.exports = { createSavedAttachmentLocations };
