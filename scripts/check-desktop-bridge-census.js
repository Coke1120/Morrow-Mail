"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");

const readFile = file => fs.readFileSync(path.join(__dirname, "..", file), "utf8");
const channel = "[a-zA-Z][\\w-]*(?::[a-zA-Z][\\w-]*)+";

function extract(text, pattern) {
  return Array.from(text.matchAll(pattern), match => match[1]);
}

function section(text, heading, end) {
  const start = text.indexOf(heading);
  assert.ok(start >= 0, `Missing section: ${heading}`);
  const body = text.slice(start + heading.length);
  return body.split(end)[0];
}

function equalNames(label, actual, documented) {
  const missing = [...new Set(actual)].filter(name => !documented.includes(name));
  const extra = [...new Set(documented)].filter(name => !actual.includes(name));
  assert.ok(!missing.length && !extra.length,
    `${label}: missing from ADR [${missing}], absent in source [${extra}]`);
  return new Set(actual).size;
}

const quoted = text => extract(text, new RegExp(`"(${channel})"`, "g"));
const ticked = text => extract(text, new RegExp(`\`(${channel})\``, "g"));
const normalize = text => text.replace(/\r\n/g, "\n");

function listItems(source, name) {
  const uncommented = source.replace(
    /("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*')|\/\*[\s\S]*?\*\/|\/\/[^\n]*/g,
    (_, literal) => literal ?? " ",
  );
  const item = new RegExp(`^(["'])(${channel})\\1$`);
  return section(uncommented, `const ${name} = [`, "];").split(",")
    .map(value => value.trim()).filter(Boolean).map(value => {
      const match = value.match(item);
      assert.ok(match, `Invalid ${name} list item: ${value}`);
      return match[2];
    });
}

function checkCensus(load) {
  const read = file => normalize(load(file));
  const preload = read("renderer/preload.js");
  const adr = read("docs/adr/2026-12-04-rust-desktop-bridge.md");
  const invokes = listItems(preload, "INVOKE");
  const events = listItems(preload, "EVENTS");
  const census = section(adr, "## Generic invoke census", "\n## ");
  const eventTable = section(adr, "## Event cross-reference", "\n## ");
  const dedicated = section(adr, "## Dedicated transports and windows", "\n## ");

  const invokeCount = equalNames("Bundled invokes", invokes,
    Array.from(census.matchAll(/```text\n([\s\S]*?)```/g)).flatMap(block =>
      extract(block[1], new RegExp(`(${channel})`, "g"))));
  const eventCount = equalNames("Bundled events", events, ticked(eventTable));

  const rows = dedicated.split("\n").filter(line => line.startsWith("| ")).map(line => line.split("|"));
  const childRows = rows.filter(row => ["AI Setup", "Receipt PDF"].includes(row[1].trim()));
  assert.equal(childRows.length, 2);
  const shellHelpers = section(preload, 'exposeInMainWorld("morrow", {', "\n});")
    .split(/^  (?=\w+\([^\n]*\) \{)/m)
    .flatMap(body => {
      const name = body.match(/^(\w+)\(/)?.[1];
      return Array.from(body.matchAll(new RegExp(`ipcRenderer\\.(invoke|send)\\("(${channel})"`, "g")),
        ([, transport, target]) => `${name}=${transport}=${target}`);
    });
  const helperCount = equalNames("Dedicated shell transports", shellHelpers,
    rows.filter(row => !childRows.includes(row)).flatMap(row =>
      Array.from(row[2].matchAll(/`(\w+)\([^`]*` → (?:(invoke|send) )?`([^`]+)`/g),
        ([, name, transport = "invoke", target]) => `${name}=${transport}=${target}`)));
  const childCounts = childRows.map((row, i) => {
    const child = read(["host/setup-preload.js", "host/receipt-pdf-preview-preload.js"][i]);
    const actual = Array.from(child.matchAll(/\b([\w]+):[^\n]+ipcRenderer\.invoke\("([^"]+)"/g),
      ([, method, name]) => `${method}=${name}`);
    const documented = Array.from(row[2].matchAll(/`(\w+)` → (?:invoke )?`([^`]+)`/g),
      ([, method, name]) => `${method}=${name}`);
    return equalNames(row[1].trim(), actual, documented);
  });

  const native = read("rust/desktop-fixture/templates.rs");
  const development = section(adr, "### Native development bridge", "\n### ");
  const nativeInvokes = quoted(section(native, "match request.channel.as_str() {", '_ => return Err("Unsupported channel")'));
  const nativeCount = equalNames("Native invokes", nativeInvokes,
    ticked(section(development, "| Channel |", "\n\n")));
  const nativeEventCount = equalNames("Native events", quoted(read("rust/desktop-fixture/events.js")),
    ticked(section(development, "| Event |", "\n\n")));
  assert.ok(nativeInvokes.every(name => invokes.includes(name)), "Native invoke outside bundled ABI");

  return `Desktop bridge census matches: ${invokeCount} invokes, ${eventCount} events, ` +
    `${helperCount}/${childCounts.join("/")} dedicated methods (shell/setup/PDF), ` +
    `${nativeCount} native invokes, ${nativeEventCount} native event.`;
}

// Feed mutations in memory so the source and ADR are never edited by the check.
const preloadPath = "renderer/preload.js";
const withPreload = mutate => file => file === preloadPath ? mutate(readFile(file)) : readFile(file);
const notification = /(["'])mail:getNotificationSettings\1\s*,/;
const invokeCount = listItems(normalize(readFile(preloadPath)), "INVOKE").length;
const result = checkCensus(readFile);
assert.equal(checkCensus(file => normalize(readFile(file)).replace(/\n/g, "\r\n")), result);
assert.equal(checkCensus(withPreload(text => text.replace(notification, "'mail:getNotificationSettings',"))), result);
for (const comment of ['// "mail:getNotificationSettings",\n', '/* "mail:getNotificationSettings", ]; */']) {
  const removed = withPreload(text => text.replace(notification, comment));
  assert.equal(listItems(normalize(removed(preloadPath)), "INVOKE").length, invokeCount - 1);
  assert.throws(() => checkCensus(removed),
    /Bundled invokes: missing from ADR \[\], absent in source \[mail:getNotificationSettings\]/);
}
const extra = withPreload(text => text.replace(notification, "$& 'mail:undocumented-fixture',"));
assert.equal(listItems(normalize(extra(preloadPath)), "INVOKE").length, invokeCount + 1);
assert.throws(() => checkCensus(extra),
  /Bundled invokes: missing from ADR \[mail:undocumented-fixture\], absent in source \[\]/);
console.log(result);
