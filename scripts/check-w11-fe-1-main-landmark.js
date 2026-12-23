#!/usr/bin/env node
"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");

const root = path.resolve(__dirname, "..");
const indexPath = path.join(root, "renderer", "index.html");
const html = fs.readFileSync(indexPath, "utf8").replace(/\r\n/g, "\n");

const VOID_TAGS = new Set([
  "area", "base", "br", "col", "embed", "hr", "img", "input",
  "link", "meta", "param", "source", "track", "wbr",
]);
const FORBIDDEN_ANCESTORS = new Set(["article", "aside", "header", "footer", "nav"]);

function stripNonMarkup(source) {
  return source
    .replace(/<!--[\s\S]*?-->/g, "")
    .replace(/<(script|style)\b[^>]*>[\s\S]*?<\/\1>/gi, "");
}

function getAttr(attrText, name) {
  const re = new RegExp(`(?:^|\\s)${name}\\s*=\\s*(?:"([^"]*)"|'([^']*)'|([^\\s"'=<>` + "`" + `]+))`, "i");
  const m = attrText.match(re);
  if (!m) return null;
  return m[1] ?? m[2] ?? m[3] ?? "";
}

function hasBoolAttr(attrText, name) {
  const re = new RegExp(`(?:^|\\s)${name}(?:\\s*=\\s*(?:"[^"]*"|'[^']*'|[^\\s>]+))?(?=\\s|$)`, "i");
  return re.test(attrText);
}

function hasClass(attrText, className) {
  const cls = getAttr(attrText, "class");
  if (!cls) return false;
  return cls.split(/\s+/).includes(className);
}

function parseLandmarks(source) {
  const clean = stripNonMarkup(source);
  const tagRe = /<(\/)?([a-zA-Z][a-zA-Z0-9:-]*)([^>]*?)(\/)?>/g;
  const stack = [];
  const mainLandmarks = [];
  let divOpens = 0;
  let divCloses = 0;
  let mainOpens = 0;
  let mainCloses = 0;

  for (const match of clean.matchAll(tagRe)) {
    const isClose = Boolean(match[1]);
    const tag = match[2].toLowerCase();
    const attrs = match[3] || "";
    const isSelfClosing = Boolean(match[4]) || VOID_TAGS.has(tag);

    if (isClose) {
      if (tag === "div") divCloses++;
      if (tag === "main") mainCloses++;
      const top = stack.pop();
      assert.ok(top, `Unexpected closing tag </${tag}> with empty stack`);
      assert.equal(
        top.tag,
        tag,
        `Mismatched closing tag </${tag}>; expected </${top.tag}>`
      );
      if (top.landmark) {
        top.landmark.closed = true;
      }
      continue;
    }

    if (tag === "div") divOpens++;
    if (tag === "main") mainOpens++;

    const role = (getAttr(attrs, "role") || "").trim().toLowerCase();
    const isMain = tag === "main" || role === "main";
    let landmark = null;
    if (isMain) {
      landmark = {
        tag,
        role: role || null,
        hasStageMain: hasClass(attrs, "stage-main"),
        hidden: hasBoolAttr(attrs, "hidden"),
        ariaHidden: (getAttr(attrs, "aria-hidden") || "").trim().toLowerCase() === "true",
        ancestors: stack.map(item => item.tag),
        closed: isSelfClosing,
      };
      mainLandmarks.push(landmark);
    }

    if (!isSelfClosing) {
      stack.push({ tag, landmark });
    }
  }

  return { stack, mainLandmarks, divOpens, divCloses, mainOpens, mainCloses };
}

const failures = [];
function check(name, fn) {
  try {
    fn();
    console.log(`PASS: ${name}`);
  } catch (err) {
    failures.push({ name, message: err.message });
    console.error(`FAIL: ${name} -> ${err.message}`);
  }
}

const parsed = parseLandmarks(html);

check("renderer/index.html has balanced tags (including <main> and <div>)", () => {
  assert.equal(parsed.stack.length, 0, `Unclosed tags remaining: ${parsed.stack.map(s => s.tag).join(", ")}`);
  assert.equal(parsed.divOpens, parsed.divCloses, `Unbalanced <div> count: ${parsed.divOpens} open vs ${parsed.divCloses} close`);
  assert.equal(parsed.mainOpens, parsed.mainCloses, `Unbalanced <main> count: ${parsed.mainOpens} open vs ${parsed.mainCloses} close`);
});

check("renderer/index.html exposes exactly one visible main landmark on .stage-main", () => {
  assert.equal(
    parsed.mainLandmarks.length,
    1,
    `Expected exactly 1 main landmark (<main> or role="main"), found ${parsed.mainLandmarks.length}`
  );
  const [lm] = parsed.mainLandmarks;
  assert.equal(lm.tag, "main", `Expected native <main> landmark, got <${lm.tag}>`);
  assert.equal(lm.hasStageMain, true, "Expected main landmark to carry class .stage-main");
  assert.equal(lm.hidden, false, "Main landmark must not have hidden attribute");
  assert.equal(lm.ariaHidden, false, "Main landmark must not have aria-hidden=\"true\"");
  assert.equal(lm.closed, true, "Main landmark must have a matching </main> closing tag");
});

check("main landmark is not nested inside article, aside, header, footer, or nav", () => {
  const [lm] = parsed.mainLandmarks;
  assert.ok(lm, "Missing main landmark");
  const badAncestors = lm.ancestors.filter(t => FORBIDDEN_ANCESTORS.has(t));
  assert.deepEqual(
    badAncestors,
    [],
    `Main landmark must not be nested inside ${[...FORBIDDEN_ANCESTORS].join("/")}; found: ${badAncestors.join(", ")}`
  );
});

check("renderer CSS does not couple .stage-main to div.stage-main", () => {
  const rendererDir = path.join(root, "renderer");
  const cssFiles = fs.readdirSync(rendererDir).filter(f => f.endsWith(".css"));
  for (const file of cssFiles) {
    const css = fs.readFileSync(path.join(rendererDir, file), "utf8");
    assert.ok(
      !/\bdiv\.stage-main\b/i.test(css),
      `${file} must not use tag-coupled div.stage-main selector`
    );
  }
});

if (failures.length > 0) {
  console.error(`\nFAILED: ${failures.length} check(s) failed.`);
  process.exit(1);
}
console.log("\nALL W11-FE-1 MAIN LANDMARK A11Y CHECKS PASSED.");
