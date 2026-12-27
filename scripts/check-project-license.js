const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const crypto = require("node:crypto");
const { JSDOM } = require("jsdom");
const { notices } = require("./bundle-notices");
const root = path.join(__dirname, "..");
const read = name => fs.readFileSync(path.join(root, name), "utf8");
const project = "https://github.com/Coke1120/Morrow-Mail";
const license = "https://github.com/Coke1120/Morrow-Mail/blob/main/LICENSE";

async function run() {
  const pkg = require("../package.json");
  const lock = require("../package-lock.json");
  assert.equal(pkg.license, "SEE LICENSE IN LICENSE");
  assert.equal(lock.packages[""].license, pkg.license);
  assert.match(pkg.description, /Source-available \(Apache 2\.0-NC\)/);
  assert.ok(!/open[- ]source/i.test(pkg.description));

  const rootLicense = read("LICENSE").replace(/\r\n/g, "\n");
  assert.match(rootLicense, /^Apache 2\.0-NC License\nSPDX-License-Identifier: LicenseRef-Apache-2\.0-NC/m);
  assert.match(rootLicense, /Copyright \(c\) 2026 Leo Ho \/ HWL-HK/);
  assert.ok(rootLicense.includes("repo=Coke1120/Morrow-Mail"));
  assert.ok(!rootLicense.includes("repo=try-works/apachenc"));

  const noticeText = read("NOTICE");
  assert.match(noticeText, /Apache 2\.0-NC/);
  assert.match(noticeText, /Copyright \(c\) 2026 Leo Ho \/ HWL-HK/);
  assert.match(noticeText, /LICENSE-MIT/);
  assert.match(noticeText, /LICENSE-APACHE-2\.0/);
  assert.match(noticeText, /does not withdraw rights/);

  const readmeText = read("README.md");
  assert.ok(readmeText.includes("[![License: Apache 2.0-NC](https://img.shields.io/badge/License-Apache_2.0--NC-blue.svg)](LICENSE)"));
  assert.ok(!/License-Apache_2\.0-(?!-NC)/.test(readmeText));
  assert.match(readmeText, /\[Apache 2\.0-NC\]\(LICENSE\)/);
  assert.match(readmeText, /source-available \(Apache 2\.0-NC\)/);
  assert.ok(!/Morrow Mail is an open[- ]source/i.test(readmeText));
  assert.match(readmeText, /Commercial use is welcome/);
  assert.match(readmeText, /mailto:leo@hwl-hk\.com/);
  assert.ok(!readmeText.includes("no-claude.com/pixel.gif"));

  for (const file of ["LICENSE", "LICENSE-APACHE-2.0", "LICENSE-MIT", "NOTICE", "THIRD_PARTY_NOTICES.md"]) {
    assert.ok(read(file).trim());
  }

  // Lock the complete canonical Git texts of earlier grants. A Windows Git
  // checkout may convert LF to CRLF without changing the stored notices.
  const previousMit = read("LICENSE-MIT").replace(/\r\n/g, "\n");
  assert.equal(crypto.createHash("sha256").update(previousMit).digest("hex"),
    "4bb216147ad284417b5c28c5db2c2dbbc937ebdab74da31386cd5ce18078498f");
  const previousApache = read("LICENSE-APACHE-2.0").replace(/\r\n/g, "\n");
  assert.equal(crypto.createHash("sha256").update(previousApache).digest("hex"),
    "cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30");

  assert.equal(read("THIRD_PARTY_NOTICES.md"), notices(root));
  for (const name of ["motion", "framer-motion", "motion-dom", "motion-utils"]) {
    assert.equal(lock.packages["node_modules/" + name].license, "MIT");
  }
  assert.match(read("renderer/vendor/pdfjs/standard_fonts/LICENSE_LIBERATION"), /SIL OPEN FONT LICENSE Version 1\.1/);
  assert.match(read("renderer/vendor/pdfjs/cmaps/LICENSE"), /Adobe Systems Incorporated/);

  const sponsorFeature = JSON.parse(read("renderer/features/058-sponsor-support.json"));
  assert.match(sponsorFeature.blurb, /free and source-available \(Apache 2\.0-NC\)/);
  assert.ok(!/open[- ]source/i.test(sponsorFeature.blurb));
  const expectedSponsorFeature = JSON.parse(read("scripts/check-boot-path/features/058-sponsor-support.json"));
  assert.match(expectedSponsorFeature[3], /free and source-available \(Apache 2\.0-NC\)/);
  assert.ok(!/open[- ]source/i.test(expectedSponsorFeature[3]));

  const indexHtml = read("renderer/index.html");
  assert.ok(!indexHtml.includes("no-claude.com/pixel.gif"));
  const html = new JSDOM(indexHtml);
  const aboutSummaryText = html.window.document.getElementById("about-summary").textContent;
  assert.match(aboutSummaryText, /source-available desktop mail client/);
  assert.ok(!/open[- ]source/i.test(aboutSummaryText));
  const supportText = html.window.document.getElementById("settings-support").textContent;
  assert.match(supportText, /free and source-available \(Apache 2\.0-NC\)/);
  assert.ok(!/open[- ]source/i.test(supportText));
  for (const id of ["about-dialog", "changelog"]) {
    const dialog = html.window.document.getElementById(id);
    const links = [...dialog.querySelectorAll("a")];
    assert.ok(links.some(a => a.href === project && a.textContent === "GitHub"));
    assert.ok(links.some(a => a.href === license && a.textContent === "Apache 2.0-NC"));
    assert.ok(links.some(a => a.href === "mailto:leo@hwl-hk.com"));
    assert.match(dialog.textContent, /Commercial use is welcome/);
    for (const link of links.filter(a => a.target === "_blank")) assert.ok(link.relList.contains("noreferrer"));
  }
  html.window.close();
  console.log("project-license-ok: preserved grants, bundled notices, package inputs, and product/contact surfaces");
}

if (require.main === module) run().catch(error => { console.error(error); process.exitCode = 1; });
module.exports = { run };
