const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const crypto = require("node:crypto");
const { JSDOM } = require("jsdom");
const { notices } = require("./bundle-notices");
const root = path.join(__dirname, "..");
const read = name => fs.readFileSync(path.join(root, name), "utf8");
const project = "https://github.com/Coke1120/Morrow-Mail";
const license = "https://www.apache.org/licenses/LICENSE-2.0";

async function run() {
  const pkg = require("../package.json");
  const lock = require("../package-lock.json");
  assert.equal(pkg.license, "Apache-2.0");
  assert.equal(lock.packages[""].license, pkg.license);
  assert.match(read("LICENSE"), /Apache License\s+Version 2\.0, January 2004/);
  assert.match(read("NOTICE"), /Copyright \(c\) 2026 Leo Ho \/ HWL-HK/);
  assert.match(read("NOTICE"), /does not withdraw rights/);
  assert.match(read("README.md"), /Commercial use is welcome/);
  assert.match(read("README.md"), /mailto:leo@hwl-hk\.com/);
  for (const file of ["LICENSE", "LICENSE-MIT", "NOTICE", "THIRD_PARTY_NOTICES.md"]) {
    assert.ok(read(file).trim());
  }
  // Lock the complete canonical Git text, including its grant. A Windows Git
  // checkout may convert LF to CRLF without changing the stored notice.
  const previousMit = read("LICENSE-MIT").replace(/\r\n/g, "\n");
  assert.equal(crypto.createHash("sha256").update(previousMit).digest("hex"),
    "4bb216147ad284417b5c28c5db2c2dbbc937ebdab74da31386cd5ce18078498f");
  assert.equal(read("THIRD_PARTY_NOTICES.md"), notices(root));
  for (const name of ["motion", "framer-motion", "motion-dom", "motion-utils"]) {
    assert.equal(lock.packages["node_modules/" + name].license, "MIT");
  }
  assert.match(read("renderer/vendor/pdfjs/standard_fonts/LICENSE_LIBERATION"), /SIL OPEN FONT LICENSE Version 1\.1/);
  assert.match(read("renderer/vendor/pdfjs/cmaps/LICENSE"), /Adobe Systems Incorporated/);

  const html = new JSDOM(read("renderer/index.html"));
  for (const id of ["about-dialog", "changelog"]) {
    const dialog = html.window.document.getElementById(id);
    const links = [...dialog.querySelectorAll("a")];
    assert.ok(links.some(a => a.href === project && a.textContent === "GitHub"));
    assert.ok(links.some(a => a.href === license && a.textContent === "Apache License 2.0"));
    assert.ok(links.some(a => a.href === "mailto:leo@hwl-hk.com"));
    assert.match(dialog.textContent, /Commercial use is welcome/);
    for (const link of links.filter(a => a.target === "_blank")) assert.ok(link.relList.contains("noreferrer"));
  }
  html.window.close();
  console.log("project-license-ok: preserved grants, bundled notices, package inputs, and product/contact surfaces");
}

if (require.main === module) run().catch(error => { console.error(error); process.exitCode = 1; });
module.exports = { run };
