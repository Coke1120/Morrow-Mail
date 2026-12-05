"use strict";

const fs = require("node:fs");
const path = require("node:path");

function parseCargoBuild(output) {
  const messages = output.trim().split("\n").map(line => JSON.parse(line));
  const artifacts = messages.filter(item => item.reason === "compiler-artifact");
  return { messages, artifacts };
}

function copyCrateLicenses(run, shared, target, artifacts, licenses) {
  const { packages } = JSON.parse(run("cargo", "metadata", ...shared, "--format-version", "1", "--filter-platform", target));
  const built = new Set(artifacts.map(item => item.package_id));
  for (const item of packages.filter(pkg => pkg.source && built.has(pkg.id))) {
    const source = path.dirname(item.manifest_path);
    const destination = path.join(licenses, `${item.name}-${item.version}`);
    const files = new Set(fs.readdirSync(source).filter(name => /^(license|copying|copyright|notice)/i.test(name)));
    if (item.license_file) files.add(item.license_file);
    if (!files.size || (!item.license && !item.license_file)) throw new Error(`Missing license for ${item.name}`);
    fs.mkdirSync(destination, { recursive: true });
    for (const file of files) fs.copyFileSync(path.join(source, file), path.join(destination, path.basename(file)));
    fs.writeFileSync(path.join(destination, "package-license.txt"), `${item.name} ${item.version}: ${item.license ?? item.license_file}\n`);
    if (item.name === "libsqlite3-sys") {
      fs.appendFileSync(path.join(destination, "package-license.txt"), "Bundled SQLite core: public domain (https://sqlite.org/copyright.html).\n");
    }
  }
}

module.exports = { parseCargoBuild, copyCrateLicenses };
