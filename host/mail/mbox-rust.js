"use strict";

const { spawn } = require("node:child_process");
const { isAbsolute } = require("node:path");
const { setTimeout, clearTimeout } = require("node:timers");

const MAGIC = Buffer.from("MBX1");
const MAX_CHUNK = 256 * 1024;

function startScanner(executable) {
  if (!executable || !isAbsolute(executable)) return null;
  const child = spawn(executable, [], { stdio: ["pipe", "pipe", "ignore"], windowsHide: true, env: {} });
  child.on("error", error => child.stdout.destroy(error));
  child.stdin.on("error", error => child.stdout.destroy(error));
  const output = child.stdout[Symbol.asyncIterator]();

  function close() {
    child.stdin.destroy();
    child.stdout.destroy();
    child.kill();
  }

  async function newlines(bytes, prefix) {
    const reply = Buffer.alloc(MAGIC.length + Math.ceil(bytes.length / 8));
    const length = Buffer.alloc(4);
    length.writeUInt32LE(bytes.length);
    let timer;
    try {
      const deadline = new Promise((_, reject) => {
        timer = setTimeout(() => reject(new Error("MBOX scanner timed out")), 2000);
      });
      child.stdin.write(Buffer.concat([length, bytes]));
      let received = 0;
      while (received < reply.length) {
        const { value, done } = await Promise.race([output.next(), deadline]);
        if (done || value.length > reply.length - received) throw new Error("Invalid MBOX scanner reply");
        value.copy(reply, received);
        received += value.length;
      }
      if (!reply.subarray(0, MAGIC.length).equals(MAGIC)) throw new Error("Invalid MBOX scanner signature");
      const bitmap = reply.subarray(MAGIC.length);
      const offsets = [];
      for (let group = 0; group < bitmap.length; group++) {
        let mask = bitmap[group];
        while (mask) {
          const bit = 31 - Math.clz32(mask & -mask);
          const offset = group * 8 + bit;
          if (bytes[offset] !== 10) throw new Error("Invalid MBOX scanner offset");
          offsets.push(prefix + offset);
          mask &= mask - 1;
        }
      }
      return offsets;
    } finally {
      clearTimeout(timer);
    }
  }

  return { close, newlines };
}

module.exports = { MAX_CHUNK, startScanner };
