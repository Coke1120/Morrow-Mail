"use strict";

const { spawnSync } = require("node:child_process");
const { isAbsolute } = require("node:path");

const MAX_PAIRS = 10_000;
const MAX_INPUT = 512 * 1024;

function matchBatch(rules, messages, encodeRule, encodeMessage) {
  const executable = process.env.MORROW_RUST_INBOX_RULE_MATCH;
  const pairs = rules.length * messages.length;
  if (!executable || !isAbsolute(executable) || executable.includes("\0") || !pairs || pairs > MAX_PAIRS) return;

  try {
    // Keep JavaScript's field coercion and Unicode casing before Rust evaluates the conditions.
    let bytes = 0;
    const encode = (row) => {
      const json = JSON.stringify(row);
      bytes += Buffer.byteLength(json) + 1;
      if (bytes > MAX_INPUT) throw new RangeError("Inbox rule batch is too large");
      return json;
    };
    const fields = new Set();
    const ruleRows = rules.map((row) => {
      const rule = encodeRule(row);
      rule[0].forEach((needle, index) => {
        if (needle) fields.add(index);
      });
      return encode(rule);
    });
    const messageRows = Array.from(messages, (row) => encode(encodeMessage(row, fields)));
    const input = `[[${ruleRows.join(",")}],[${messageRows.join(",")}]]`;
    if (Buffer.byteLength(input) > MAX_INPUT) return;

    const response = spawnSync(executable, [], {
      input: Buffer.from(input), encoding: "latin1", env: {}, stdio: ["pipe", "pipe", "ignore"],
      timeout: 100, killSignal: "SIGKILL", maxBuffer: MAX_PAIRS + 16, windowsHide: true,
    });
    if (response.error || response.status !== 0 || response.stdout.length !== pairs + 6) return;
    const output = /^IRM1:([01]+)\n$/.exec(response.stdout);
    if (output && output[1].length === pairs) return output[1];
  } catch {
    // An unavailable helper or unrepresentable fixture uses the JavaScript matcher.
  }
}

module.exports = { matchBatch };
