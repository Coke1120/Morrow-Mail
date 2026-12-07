"use strict";

const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

function parseCargoBuild(output) {
  const messages = output.trim().split("\n").map(line => JSON.parse(line));
  const artifacts = messages.filter(item => item.reason === "compiler-artifact");
  return { messages, artifacts };
}

// Published wravery/webview2-rs workspace sub-crates declare workspace MIT license
// without bundling the root LICENSE file in the crate archive.
const AUDITED_WORKSPACE_MIT_CRATES = new Set([
  "webview2-com",
  "webview2-com-macros",
  "webview2-com-sys",
]);
const WEBVIEW2_RS_REPO = "https://github.com/wravery/webview2-rs";
const WEBVIEW2_RS_MIT_LICENSE = `MIT License

Copyright (c) 2021 Bill Avery

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
`;

function copyCrateLicenses(run, shared, target, artifacts, licenses) {
  const { packages } = JSON.parse(run("cargo", "metadata", ...shared, "--format-version", "1", "--filter-platform", target));
  const built = new Set(artifacts.map(item => item.package_id));
  for (const item of packages.filter(pkg => pkg.source && built.has(pkg.id))) {
    const source = path.dirname(item.manifest_path);
    const destination = path.join(licenses, `${item.name}-${item.version}`);
    const files = new Set(fs.readdirSync(source).filter(name => /^(license|copying|copyright|notice)/i.test(name)));
    if (item.license_file) files.add(item.license_file);
    const auditedWorkspaceMit = !files.size
      && AUDITED_WORKSPACE_MIT_CRATES.has(item.name)
      && item.license === "MIT"
      && item.repository === WEBVIEW2_RS_REPO;
    if ((!files.size && !auditedWorkspaceMit) || (!item.license && !item.license_file)) {
      throw new Error(`Missing license for ${item.name}`);
    }
    fs.mkdirSync(destination, { recursive: true });
    for (const file of files) fs.copyFileSync(path.join(source, file), path.join(destination, path.basename(file)));
    if (auditedWorkspaceMit) {
      fs.writeFileSync(path.join(destination, "LICENSE"), WEBVIEW2_RS_MIT_LICENSE);
    }
    fs.writeFileSync(path.join(destination, "package-license.txt"), `${item.name} ${item.version}: ${item.license ?? item.license_file}\n`);
    if (auditedWorkspaceMit) {
      fs.appendFileSync(path.join(destination, "package-license.txt"), `Upstream workspace license (${WEBVIEW2_RS_REPO}/blob/main/LICENSE): MIT.\n`);
    }
    if (item.name === "libsqlite3-sys") {
      fs.appendFileSync(path.join(destination, "package-license.txt"), "Bundled SQLite core: public domain (https://sqlite.org/copyright.html).\n");
    }
  }
}

function copyRustStandardLibraryNotices(cwd, destination) {
  const sysroot = execFileSync("rustc", ["--print", "sysroot"], { cwd, encoding: "utf8" }).trim();
  // Rustup and Homebrew install the notices in different documentation directories.
  const notice = "COPYRIGHT-library.html";
  const docs = path.join(sysroot, "share", "doc", "rust");
  const brewDocs = path.join(sysroot, "share", "doc", "rustc");
  const source = fs.existsSync(path.join(brewDocs, notice)) ? brewDocs : docs;
  if (!fs.existsSync(path.join(source, notice))) {
    // GitHub's minimal Rustup profile includes the compiler but omits rust-docs.
    execFileSync("rustup", ["component", "add", "rust-docs"], { cwd, stdio: "inherit" });
  }
  fs.mkdirSync(destination, { recursive: true });
  fs.copyFileSync(path.join(source, notice), path.join(destination, notice));
  fs.cpSync(path.join(source, "licenses"), path.join(destination, "licenses"), { recursive: true });
}

module.exports = { parseCargoBuild, copyCrateLicenses, copyRustStandardLibraryNotices };
