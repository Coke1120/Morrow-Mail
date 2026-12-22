#!/usr/bin/env node
"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");

const root = path.resolve(__dirname, "..");
const appCss = fs.readFileSync(path.join(root, "renderer/app.css"), "utf8").replace(/\r\n/g, "\n");
const timelineCss = fs.readFileSync(path.join(root, "renderer/timeline.css"), "utf8").replace(/\r\n/g, "\n");

function hexToRgb(hex) {
  const clean = hex.trim().replace(/^#/, "");
  const full = clean.length === 3 ? clean.split("").map(c => c + c).join("") : clean;
  assert.match(full, /^[0-9a-fA-F]{6}$/, `Invalid hex color: ${hex}`);
  const num = parseInt(full, 16);
  return [(num >> 16) & 255, (num >> 8) & 255, num & 255];
}

function parseColor(value, backdropRgb) {
  const v = value.trim();
  if (v.startsWith("#")) return hexToRgb(v);
  const m = v.match(/^rgba?\(\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)(?:\s*,\s*([0-9.]+))?\s*\)$/i);
  assert.ok(m, `Unsupported CSS color value: ${value}`);
  const fg = [Number(m[1]), Number(m[2]), Number(m[3])];
  const alpha = m[4] === undefined ? 1 : Number(m[4]);
  if (alpha >= 1 || !backdropRgb) return fg;
  return [0, 1, 2].map(i => Math.round(fg[i] * alpha + backdropRgb[i] * (1 - alpha)));
}

function relativeLuminance([r, g, b]) {
  const [rs, gs, bs] = [r, g, b].map(v => {
    const s = v / 255;
    return s <= 0.03928 ? s / 12.92 : Math.pow((s + 0.055) / 1.055, 2.4);
  });
  return 0.2126 * rs + 0.7152 * gs + 0.0722 * bs;
}

function contrastRatio(c1, c2) {
  const l1 = relativeLuminance(c1);
  const l2 = relativeLuminance(c2);
  return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
}

function extractBlock(css, headerPattern) {
  const m = css.match(headerPattern);
  assert.ok(m, `Missing CSS block matching ${headerPattern}`);
  const start = m.index + m[0].length;
  let depth = 1;
  let i = start;
  while (i < css.length && depth > 0) {
    if (css[i] === "{") depth++;
    else if (css[i] === "}") depth--;
    i++;
  }
  return css.slice(start, i - 1);
}

function parseVars(block) {
  const vars = {};
  for (const m of block.matchAll(/(--[a-z0-9-]+)\s*:\s*([^;]+);/gi)) {
    vars[m[1]] = m[2].trim();
  }
  return vars;
}

function resolveVar(vars, name, fallbackVars = {}) {
  let val = vars[name] ?? fallbackVars[name];
  for (let i = 0; i < 6 && val && val.startsWith("var("); i++) {
    const ref = val.match(/^var\(\s*(--[a-z0-9-]+)/i);
    if (!ref) break;
    val = vars[ref[1]] ?? fallbackVars[ref[1]];
  }
  assert.ok(val, `Missing CSS variable ${name}`);
  return val;
}

function extractRuleBody(css, selectorRegex) {
  const m = css.match(selectorRegex);
  assert.ok(m, `Missing CSS rule matching ${selectorRegex}`);
  return m[1];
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

const lightVars = parseVars(extractBlock(appCss, /:root\s*\{/));
const darkVars = parseVars(extractBlock(appCss, /:root\[data-theme="dark"\]\s*\{/));

// 1. F-01: Dark Mode & Light Mode spinner contrast
check("F-01 spinner uses theme-aware --line and --accent-ink with >=3.0:1 contrast", () => {
  const appSpin = extractRuleBody(appCss, /\.page-busy-spin\s*\{([^}]*)\}/);
  const tlSpin = extractRuleBody(timelineCss, /#timeline-dialog\s+\.body-pending\s+\.page-busy-spin\s*\{([^}]*)\}/);

  for (const [label, body] of [["app.css", appSpin], ["timeline.css", tlSpin]]) {
    assert.ok(!/rgba\(\s*25\s*,\s*60\s*,\s*52/i.test(body), `${label} .page-busy-spin must not hardcode rgba(25, 60, 52, ...)`);
    assert.ok(!/var\(--brand\b/i.test(body), `${label} .page-busy-spin must not use var(--brand)`);
    assert.match(body, /var\(--line\b/, `${label} .page-busy-spin must use var(--line)`);
    assert.match(body, /var\(--accent-ink\b/, `${label} .page-busy-spin must use var(--accent-ink)`);
  }

  const lightPaper = parseColor(resolveVar(lightVars, "--paper"));
  const lightAccent = parseColor(resolveVar(lightVars, "--accent-ink"));
  const darkPaper = parseColor(resolveVar(darkVars, "--paper"));
  const darkAccent = parseColor(resolveVar(darkVars, "--accent-ink", lightVars));

  assert.ok(contrastRatio(lightAccent, lightPaper) >= 3.0, "Light spinner contrast < 3.0:1");
  assert.ok(contrastRatio(darkAccent, darkPaper) >= 3.0, "Dark spinner contrast < 3.0:1");
});

// 2. F-05: Narrow viewport (801px-1020px) three-column .shell layout
check("F-05 narrow viewport (801px-1020px) .shell avoids horizontal overflow and preserves <=800px single-column", () => {
  const idx800 = appCss.indexOf("@media (max-width: 800px)");
  assert.ok(idx800 !== -1, "Missing @media (max-width: 800px) single-column breakpoint");
  const block800 = extractBlock(appCss, /@media\s*\(\s*max-width\s*:\s*800px\s*\)\s*\{/);
  assert.match(
    block800,
    /\.shell\s*\{[^}]*grid-template-columns\s*:\s*1fr\s*;/,
    "Expected .shell { grid-template-columns: 1fr; } inside @media (max-width: 800px)"
  );

  const re1020 = /@media\s*\(\s*min-width\s*:\s*801px\s*\)\s*and\s*\(\s*max-width\s*:\s*1020px\s*\)\s*\{/;
  const m1020 = appCss.match(re1020);
  assert.ok(m1020, "Missing @media (min-width: 801px) and (max-width: 1020px) rule for narrow .shell");
  assert.ok(m1020.index < idx800, "@media (min-width: 801px) and (max-width: 1020px) must appear before @media (max-width: 800px)");

  const block1020 = extractBlock(appCss, re1020);
  const shell1020 = block1020.match(/\.shell\s*\{[^}]*grid-template-columns\s*:\s*([^;]+);/);
  assert.ok(shell1020, "Missing .shell grid-template-columns inside @media (min-width: 801px) and (max-width: 1020px)");
  const mins1020 = [...shell1020[1].matchAll(/minmax\(\s*(\d+)px/g)].map(m => Number(m[1]));
  assert.equal(mins1020.length, 3, "Expected 3 minmax() columns in 1020px .shell");
  const totalCollapsed = mins1020.reduce((a, b) => a + b, 0) + 16 + 12 + 52;
  assert.ok(totalCollapsed <= 800, `Collapsed rail min width (${totalCollapsed}px) overflows 801px viewport`);

  const re980 = /@media\s*\(\s*min-width\s*:\s*801px\s*\)\s*and\s*\(\s*max-width\s*:\s*980px\s*\)\s*\{/;
  const m980 = appCss.match(re980);
  assert.ok(m980, "Missing @media (min-width: 801px) and (max-width: 980px) rule for expanded rail");
  assert.ok(m980.index < idx800, "@media (min-width: 801px) and (max-width: 980px) must appear before @media (max-width: 800px)");
  const block980 = extractBlock(appCss, re980);
  const shell980 = block980.match(/html\[data-nav="expanded"\]\s+\.shell\s*\{[^}]*grid-template-columns\s*:\s*([^;]+);/);
  assert.ok(shell980, "Missing html[data-nav=\"expanded\"] .shell grid-template-columns inside @media (min-width: 801px) and (max-width: 980px)");
  const mins980 = [...shell980[1].matchAll(/minmax\(\s*(\d+)px/g)].map(m => Number(m[1]));
  assert.equal(mins980.length, 3, "Expected 3 minmax() columns in 980px expanded .shell");
  const totalExpanded = mins980.reduce((a, b) => a + b, 0) + 16 + 12 + 196;
  assert.ok(totalExpanded <= 800, `Expanded rail min width (${totalExpanded}px) overflows 801px viewport`);

  // Ensure no unscoped html[data-nav="expanded"] .shell grid-template-columns rule can override <=800px single-column layout
  const expandedShellMatches = [...appCss.matchAll(/html\[data-nav="expanded"\]\s+\.shell\s*\{[^}]*grid-template-columns\s*:/g)];
  assert.equal(
    expandedShellMatches.length,
    1,
    `Expected exactly 1 html[data-nav="expanded"] .shell grid-template-columns rule (scoped to min-width: 801px), found ${expandedShellMatches.length}`
  );
  assert.ok(
    !/@media\s*\(\s*max-width\s*:\s*980px\s*\)\s*\{[^}]*html\[data-nav="expanded"\]\s+\.shell/.test(appCss),
    "html[data-nav=\"expanded\"] .shell must not live in an unscoped @media (max-width: 980px) block that overrides <=800px"
  );
});

// 3. F-06: Mail List hover/focus does not hide .when or reflow .row-main padding-right
check("F-06 mail list hover/focus uses gradient overlay without .row-main reflow or hiding .when", () => {
  assert.ok(
    !/\.message-row:hover\s+\.when[\s\S]{0,120}display\s*:\s*none/i.test(appCss),
    ".message-row:hover .when must not set display: none"
  );
  assert.ok(
    !/\.message-row:hover\s+\.row-main[\s\S]{0,120}padding-right\s*:\s*1(?:40|52)px/i.test(appCss),
    ".message-row:hover .row-main must not add 140px/152px padding-right"
  );
  const actionsBody = extractRuleBody(appCss, /\n\.row-actions\s*\{([^}]*)\}/);
  assert.match(actionsBody, /linear-gradient\(/i, ".row-actions must use linear-gradient overlay background");
  assert.match(appCss, /\.message-row\.selected\s+\.row-actions/, "Missing selected row gradient background for .row-actions");
  assert.match(appCss, /:root\[data-theme="dark"\]\s+\.row-actions/, "Missing dark mode gradient background for .row-actions");
});

// 4. F-07: Compose header field keyboard focus indicator + forced-colors
check("F-07 compose .field-row provides visible :focus-visible ring and forced-colors Highlight", () => {
  const focusBody = extractRuleBody(appCss, /\.field-row:has\(:focus-visible\)\s*\{([^}]*)\}/);
  assert.match(focusBody, /outline\s*:\s*2px\s+solid\s+var\(--accent-ink\)/i, "Missing 2px solid var(--accent-ink) outline on .field-row:has(:focus-visible)");
  assert.match(focusBody, /box-shadow\s*:\s*inset\s+3px/i, "Missing inset 3px accent bar on .field-row:has(:focus-visible)");
  assert.match(
    appCss,
    /@media\s*\(\s*forced-colors\s*:\s*active\s*\)\s*\{[^}]*\.field-row:has\(:focus-visible\)[^}]*Highlight/i,
    "Missing forced-colors: active Highlight outline for .field-row:has(:focus-visible)"
  );
});

// 5. F-08: Light mode --muted (>=4.5:1) and --star (>=3.0:1) contrast
check("F-08 light mode --muted (>=4.5:1) and --star (>=3.0:1) meet WCAG 2.1 AA", () => {
  const paper = parseColor(resolveVar(lightVars, "--paper"));
  const hover = parseColor(resolveVar(lightVars, "--hover"));
  const selected = parseColor(resolveVar(lightVars, "--selected"));
  const muted = parseColor(resolveVar(lightVars, "--muted"));
  const star = parseColor(resolveVar(lightVars, "--star"));

  for (const [bgName, bg] of [["paper", paper], ["hover", hover], ["selected", selected]]) {
    const mCr = contrastRatio(muted, bg);
    assert.ok(mCr >= 4.5, `Light --muted on ${bgName} contrast ${mCr.toFixed(2)} < 4.5`);
    const sCr = contrastRatio(star, bg);
    assert.ok(sCr >= 3.0, `Light --star on ${bgName} contrast ${sCr.toFixed(2)} < 3.0`);
  }
});

// 6. F-09: Tap targets >= 24x24px (WCAG 2.2 SC 2.5.8)
check("F-09 high-frequency icon buttons meet >=24x24px minimum target size", () => {
  const targets = [
    [".folder-filter-clear", /\.folder-filter-clear\s*\{([^}]*)\}/],
    ["button.favorite-unpin", /button\.favorite-unpin\s*\{([^}]*)\}/],
    ["#messages.compact-list .row-action", /#messages\.compact-list\s+\.row-action\s*\{([^}]*)\}/],
    [".recipient-chip-remove", /\.recipient-chip-remove\s*\{([^}]*)\}/],
  ];
  for (const [label, regex] of targets) {
    const body = extractRuleBody(appCss, regex);
    const w = body.match(/(?:^|[\s;])width\s*:\s*(\d+)px/i);
    const h = body.match(/(?:^|[\s;])height\s*:\s*(\d+)px/i);
    assert.ok(w && Number(w[1]) >= 24, `${label} width (${w ? w[1] : "unset"}) < 24px`);
    assert.ok(h && Number(h[1]) >= 24, `${label} height (${h ? h[1] : "unset"}) < 24px`);
  }
});

// 7. F-12: Reduced motion in chatgpt-settings.js & timeline.css :focus-visible
check("F-12 chatgpt-settings.js respects reduced motion and timeline.css has :focus-visible", () => {
  assert.match(
    timelineCss,
    /#timeline-dialog\s+summary:focus-visible[\s\S]*?outline\s*:\s*2px\s+solid\s+var\(--accent-ink\)/i,
    "Missing #timeline-dialog summary:focus-visible outline"
  );
  assert.match(
    timelineCss,
    /\.timeline-filters\s+button:focus-visible[\s\S]*?outline\s*:\s*2px\s+solid\s+var\(--accent-ink\)/i,
    "Missing .timeline-filters button:focus-visible outline"
  );

  // Minimal DOM stub for renderer/chatgpt-settings.js
  const mount = require(path.join(root, "renderer/chatgpt-settings.js"));
  function makeStubEl(id) {
    const classes = new Set();
    const attrs = new Map();
    const listeners = new Map();
    return {
      id,
      value: "",
      textContent: "",
      hidden: false,
      disabled: false,
      open: false,
      dataset: {},
      classList: {
        add: c => classes.add(c),
        remove: c => classes.delete(c),
        toggle: (c, force) => (force ? classes.add(c) : classes.delete(c)),
        contains: c => classes.has(c),
      },
      setAttribute: (k, v) => attrs.set(k, String(v)),
      getAttribute: k => attrs.get(k) ?? null,
      removeAttribute: k => attrs.delete(k),
      addEventListener: (t, fn) => {
        if (!listeners.has(t)) listeners.set(t, []);
        listeners.get(t).push(fn);
      },
      replaceChildren: () => {},
      append: () => {},
      focus: () => {},
      scrollIntoView: null,
      querySelector: () => makeStubEl(`${id}-child`),
    };
  }

  const els = new Map();
  const getEl = id => {
    if (!els.has(id)) els.set(id, makeStubEl(id));
    return els.get(id);
  };
  const scrollCalls = [];
  getEl("ai-automatic-card").scrollIntoView = opts => scrollCalls.push(opts);

  const prevDoc = global.document;
  const prevMatchMedia = global.matchMedia;
  const docStub = {
    documentElement: { dataset: { reducedMotion: "1" } },
    createElement: tag => makeStubEl(tag),
  };
  const container = {
    innerHTML: "",
    insertAdjacentHTML: () => {},
    querySelector: sel => getEl(sel.replace(/^#/, "")),
  };

  try {
    global.document = docStub;
    global.matchMedia = () => ({ matches: false });
    const api = mount({
      container,
      consentContainer: container,
      invoke: async () => ({ ok: true }),
    });

    // Case 1: dataset.reducedMotion === "1" -> behavior: "auto"
    api.focusAutomaticProcessing();
    assert.equal(scrollCalls.length, 1);
    assert.equal(scrollCalls[0].behavior, "auto", "Expected behavior='auto' when dataset.reducedMotion==='1'");

    // Case 2: matchMedia prefers-reduced-motion: reduce -> behavior: "auto"
    docStub.documentElement.dataset.reducedMotion = "0";
    global.matchMedia = q => ({ matches: q.includes("prefers-reduced-motion") });
    api.focusAutomaticProcessing();
    assert.equal(scrollCalls.length, 2);
    assert.equal(scrollCalls[1].behavior, "auto", "Expected behavior='auto' when prefers-reduced-motion matches");

    // Case 3: normal motion -> behavior: "smooth"
    global.matchMedia = () => ({ matches: false });
    api.focusAutomaticProcessing();
    assert.equal(scrollCalls.length, 3);
    assert.equal(scrollCalls[2].behavior, "smooth", "Expected behavior='smooth' when reduced motion is off");

    api.dispose();
  } finally {
    if (prevDoc === undefined) delete global.document;
    else global.document = prevDoc;
    if (prevMatchMedia === undefined) delete global.matchMedia;
    else global.matchMedia = prevMatchMedia;
  }
});

// 8. Leo requirement: Mail List Unread vs Read color contrast & 3-tier hierarchy
check("Mail List unread vs read color contrast & hierarchy (Light + Dark, WCAG AA)", () => {
  const fromRule = extractRuleBody(appCss, /button\.message\s+\.from\s*\{([^}]*)\}/);
  const unreadFromRule = extractRuleBody(appCss, /button\.message\.unread\s+\.from\s*\{([^}]*)\}/);
  const subjectRule = extractRuleBody(appCss, /button\.message\s+\.subject\s*\{([^}]*)\}/);
  const unreadSubjectRule = extractRuleBody(appCss, /button\.message\.unread\s+\.subject\s*\{([^}]*)\}/);

  assert.match(fromRule, /color\s*:\s*var\(--mail-read-ink\)/i, "Read .from must use var(--mail-read-ink)");
  assert.match(fromRule, /font-weight\s*:\s*400\b/i, "Read .from must be non-bold (font-weight: 400)");
  assert.match(unreadFromRule, /color\s*:\s*var\(--mail-unread-ink\)/i, "Unread .from must use var(--mail-unread-ink)");
  assert.match(unreadFromRule, /font-weight\s*:\s*700\b/i, "Unread .from must stay bold (font-weight: 700)");

  assert.match(subjectRule, /color\s*:\s*var\(--mail-read-ink\)/i, "Read .subject must use var(--mail-read-ink)");
  assert.match(subjectRule, /font-weight\s*:\s*400\b/i, "Read .subject must be non-bold (font-weight: 400)");
  assert.match(unreadSubjectRule, /color\s*:\s*var\(--mail-unread-ink\)/i, "Unread .subject must use var(--mail-unread-ink)");
  assert.match(unreadSubjectRule, /font-weight\s*:\s*(?:600|700)\b/i, "Unread .subject must stay bold (600/700)");

  // Light mode contrast & hierarchy: unread > read > muted, all >= 4.5:1
  const lPaper = parseColor(resolveVar(lightVars, "--paper"));
  const lHover = parseColor(resolveVar(lightVars, "--hover"));
  const lSel = parseColor(resolveVar(lightVars, "--selected"));
  const lUnread = parseColor(resolveVar(lightVars, "--mail-unread-ink"));
  const lRead = parseColor(resolveVar(lightVars, "--mail-read-ink"));
  const lMuted = parseColor(resolveVar(lightVars, "--muted"));

  for (const [bgName, bg] of [["paper", lPaper], ["hover", lHover], ["selected", lSel]]) {
    const uCr = contrastRatio(lUnread, bg);
    const rCr = contrastRatio(lRead, bg);
    const mCr = contrastRatio(lMuted, bg);
    assert.ok(uCr >= 12.0, `Light unread on ${bgName} contrast ${uCr.toFixed(2)} < 12.0`);
    assert.ok(rCr >= 4.5, `Light read on ${bgName} contrast ${rCr.toFixed(2)} < 4.5`);
    assert.ok(uCr - rCr >= 4.0, `Light unread vs read gap on ${bgName} (${(uCr - rCr).toFixed(2)}) < 4.0`);
    assert.ok(rCr > mCr, `Light read (${rCr.toFixed(2)}) must remain stronger than muted (${mCr.toFixed(2)}) on ${bgName}`);
  }

  // Dark mode contrast & hierarchy: unread > read > muted, all >= 4.5:1
  const dPaper = parseColor(resolveVar(darkVars, "--paper"));
  const dHover = parseColor(resolveVar(darkVars, "--hover"), dPaper);
  const dSel = parseColor(resolveVar(darkVars, "--selected"), dPaper);
  const dUnread = parseColor(resolveVar(darkVars, "--mail-unread-ink"));
  const dRead = parseColor(resolveVar(darkVars, "--mail-read-ink"));
  const dMuted = parseColor(resolveVar(darkVars, "--muted"));

  for (const [bgName, bg] of [["paper", dPaper], ["hover", dHover], ["selected", dSel]]) {
    const uCr = contrastRatio(dUnread, bg);
    const rCr = contrastRatio(dRead, bg);
    const mCr = contrastRatio(dMuted, bg);
    assert.ok(uCr >= 10.0, `Dark unread on ${bgName} contrast ${uCr.toFixed(2)} < 10.0`);
    assert.ok(rCr >= 4.5, `Dark read on ${bgName} contrast ${rCr.toFixed(2)} < 4.5`);
    assert.ok(mCr >= 4.5, `Dark muted on ${bgName} contrast ${mCr.toFixed(2)} < 4.5`);
    assert.ok(uCr - rCr >= 3.0, `Dark unread vs read gap on ${bgName} (${(uCr - rCr).toFixed(2)}) < 3.0`);
    assert.ok(rCr > mCr, `Dark read (${rCr.toFixed(2)}) must remain stronger than muted (${mCr.toFixed(2)}) on ${bgName}`);
  }
});

if (failures.length > 0) {
  console.error(`\nFAILED: ${failures.length} check(s) failed.`);
  process.exit(1);
}
console.log("\nALL W1-UI-A CSS/A11Y CHECKS PASSED.");
