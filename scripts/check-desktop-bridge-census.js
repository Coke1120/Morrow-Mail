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
  const main = section(development, "#### Main window", "\n#### ");
  const reader = section(development, "#### Standalone Reader window", "\n#### ");
  const compose = section(development, "#### Standalone Compose window", "\n#### ");
  const windowBootReads = quoted(section(native, "fn window_boot_read(", "\n    }"));
  const mainInvokes = [
    ...extract(section(native, "fn reply_from(", "pub fn close_reader("),
      new RegExp(`request.channel == "(${channel})"`, "g")),
    ...quoted(section(section(native, "fn invoke(", "\n    }"),
      "match request.channel.as_str() {", '_ => return Err("Unsupported channel")')),
  ];
  const readerInvokes = [
    ...quoted(section(section(native, "fn reader_reply(", "\n    }"),
      "match request.channel.as_str() {", '_ => Err("Unsupported channel")')),
    ...windowBootReads,
  ];
  const composeChannels = ticked(section(compose, "| Compose channel |", "\n\n"));
  const nativeCompose = section(read("rust/desktop-fixture/compose.rs"), "pub fn reply(", "\n    }");
  const composeCount = equalNames("Native Compose channels", quoted(nativeCompose), composeChannels);
  for (const platform of ["macos", "windows"]) {
    const nativePreload = read(`rust/desktop-${platform}/src/preload.js`);
    equalNames(`Native Compose preload (${platform})`,
      quoted(nativePreload).filter(channel => channel.startsWith("compose:")), composeChannels);
  }
  const mainCount = equalNames("Native main invokes", mainInvokes,
    ticked(section(main, "| Channel |", "\n\n")));
  const readerCount = equalNames("Native Reader invokes", readerInvokes,
    ticked(section(reader, "| Reader channel |", "\n\n")));
  const translate = read("docs/adr/2026-12-05-rust-translate-window.md");
  const translateChannels = ticked(section(translate, "| Translate channel |", "\n\n"));
  const nativeTranslate = section(read("rust/desktop-fixture/translate.rs"), "pub fn reply(", "\n    }");
  const translateCount = equalNames("Native Translate channels", quoted(nativeTranslate), translateChannels);
  for (const platform of ["macos", "windows"]) {
    equalNames(`Native Translate preload (${platform})`,
      quoted(read(`rust/desktop-${platform}/src/preload.js`)).filter(name => name.startsWith("translate:")),
      translateChannels);
  }
  const nativeEvents = quoted(read("rust/desktop-fixture/events.js"));
  const nativeEventCount = equalNames("Native events", nativeEvents,
    [...ticked(section(development, "| Event |", "\n\n")), ...ticked(section(translate, "| Event |", "\n\n"))]);
  assert.ok(nativeEvents.every(name => events.includes(name)), "Native event outside bundled ABI");
  const bundledChannels = new Set([...invokes, ...shellHelpers.map(helper => helper.split("=")[2])]);
  assert.ok([...mainInvokes, ...readerInvokes, ...composeChannels, ...translateChannels].every(name => bundledChannels.has(name)),
    "Native invoke outside bundled ABI");

  return `Desktop bridge census matches: ${invokeCount} invokes, ${eventCount} events, ` +
    `${helperCount}/${childCounts.join("/")} dedicated methods (shell/setup/PDF), ` +
    `${mainCount}/${readerCount} native invokes (main/Reader), ${composeCount} Compose channels, ${translateCount} Translate channels, ${nativeEventCount} native events.`;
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
const nativePath = "rust/desktop-fixture/templates.rs";
const withNative = mutate => file => file === nativePath ? mutate(readFile(file)) : readFile(file);
assert.throws(() => checkCensus(withNative(text =>
  text.replace('request.channel == "reader:open"', 'request.channel == "reader:pullSeed"'))),
/Native main invokes: missing from ADR \[reader:pullSeed\], absent in source \[reader:open\]/);
assert.throws(() => checkCensus(withNative(text =>
  text.replace('"reader:pullSeed" =>', '"mail:listFromCache" =>'))),
/Native Reader invokes: missing from ADR \[mail:listFromCache\], absent in source \[reader:pullSeed\]/);
console.log(result);
