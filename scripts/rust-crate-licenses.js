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

const RUST_STDLIB_MIT_LICENSE = `MIT License

Copyright (c) The Rust Project Developers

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

const RUST_STDLIB_APACHE_FALLBACK = `Apache License, Version 2.0

The Rust Standard Library is dual-licensed under the Apache License, Version 2.0
(https://www.apache.org/licenses/LICENSE-2.0) and the MIT License, at your option.
`;

function isNonEmptyRegularFile(fsModule, filePath) {
  const stat = fsModule.statSync(filePath, { throwIfNoEntry: false });
  return Boolean(stat?.isFile() && stat.size > 0);
}

function isNonEmptyDirectory(fsModule, dirPath) {
  const stat = fsModule.statSync(dirPath, { throwIfNoEntry: false });
  return Boolean(stat?.isDirectory() && fsModule.readdirSync(dirPath).length > 0);
}

function escapeHtml(text) {
  return String(text)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;");
}

function buildFallbackRustStdlibNoticeHtml(copiedToolchainFiles) {
  const toolchainList = copiedToolchainFiles.length
    ? `<p>Additional toolchain notice files copied to <code>licenses/</code>: ${copiedToolchainFiles.map(name => `<code>${escapeHtml(name)}</code>`).join(", ")}.</p>`
    : "<p>Full toolchain <code>rust-docs</code> notices were not present in the build sysroot; Apache-2.0 and MIT license texts are bundled under <code>licenses/</code>.</p>";
  return `<!DOCTYPE html>
<html>
<head>
  <meta charset="UTF-8">
  <title>Copyright notices for The Rust Standard Library</title>
</head>
<body>
<h1>Copyright notices for The Rust Standard Library</h1>
<p>The Rust Standard Library is dual-licensed under Apache 2.0 and MIT terms.</p>
<p>Copyrights in the Rust Standard Library are retained by The Rust Project Developers and contributors (see <a href="https://thanks.rust-lang.org">https://thanks.rust-lang.org</a>).</p>
<p>Except as otherwise noted, the Rust Standard Library is licensed under the <a href="https://www.apache.org/licenses/LICENSE-2.0">Apache License, Version 2.0</a> (<code>licenses/Apache-2.0.txt</code>) or the <a href="https://opensource.org/licenses/MIT">MIT</a> license (<code>licenses/MIT.txt</code>), at your option.</p>
${toolchainList}
</body>
</html>
`;
}

function findCompleteRustDocDir(fsModule, candidateDirs, noticeName) {
  for (const dir of candidateDirs) {
    if (isNonEmptyRegularFile(fsModule, path.join(dir, noticeName)) && isNonEmptyDirectory(fsModule, path.join(dir, "licenses"))) {
      return dir;
    }
  }
  return null;
}

function copyRustStandardLibraryNotices(cwd, destination, options = {}) {
  const run = options.run ?? execFileSync;
  const fsModule = options.fsModule ?? fs;
  const tryInstallRustDocs = options.tryInstallRustDocs ?? true;
  const sysroot = run("rustc", ["--print", "sysroot"], { cwd, encoding: "utf8" }).trim();
  // Rustup and Homebrew install the notices in different documentation directories.
  const notice = "COPYRIGHT-library.html";
  const candidateDirs = [
    path.join(sysroot, "share", "doc", "rustc"),
    path.join(sysroot, "share", "doc", "rust"),
    path.join(sysroot, "share", "doc", "rust", "html"),
  ];

  let source = findCompleteRustDocDir(fsModule, candidateDirs, notice);
  if (!source && tryInstallRustDocs) {
    try {
      // GitHub's minimal Rustup profile includes the compiler but omits rust-docs.
      run("rustup", ["component", "add", "rust-docs"], { cwd, stdio: "inherit" });
    } catch {
      // Offline, non-rustup, or locked toolchains fall back to local files or deterministic notices.
    }
    source = findCompleteRustDocDir(fsModule, candidateDirs, notice);
  }

  fsModule.mkdirSync(destination, { recursive: true });
  if (source) {
    fsModule.copyFileSync(path.join(source, notice), path.join(destination, notice));
    fsModule.cpSync(path.join(source, "licenses"), path.join(destination, "licenses"), { recursive: true });
    return { mode: "toolchain", source };
  }

  const licensesOut = path.join(destination, "licenses");
  fsModule.mkdirSync(licensesOut, { recursive: true });
  const fallbackSearchDirs = [...candidateDirs, path.join(sysroot, "share", "doc")];
  const copiedToolchainFiles = [];
  let partialNoticePath = null;

  for (const dir of fallbackSearchDirs) {
    if (!partialNoticePath && isNonEmptyRegularFile(fsModule, path.join(dir, notice))) {
      partialNoticePath = path.join(dir, notice);
    }
    const dirLicenses = path.join(dir, "licenses");
    if (isNonEmptyDirectory(fsModule, dirLicenses)) {
      fsModule.cpSync(dirLicenses, licensesOut, { recursive: true });
    }
    for (const candidateFile of ["COPYRIGHT", "COPYRIGHT.html", "LICENSE-APACHE", "LICENSE-MIT"]) {
      const candidatePath = path.join(dir, candidateFile);
      const destFile = path.join(licensesOut, candidateFile);
      if (isNonEmptyRegularFile(fsModule, candidatePath) && !fsModule.existsSync(destFile)) {
        fsModule.copyFileSync(candidatePath, destFile);
        copiedToolchainFiles.push(candidateFile);
      }
    }
  }

  const apacheDest = path.join(licensesOut, "Apache-2.0.txt");
  if (!isNonEmptyRegularFile(fsModule, apacheDest)) {
    const repoApache = path.join(cwd, "LICENSE-APACHE-2.0");
    if (isNonEmptyRegularFile(fsModule, repoApache)) {
      fsModule.copyFileSync(repoApache, apacheDest);
    } else {
      fsModule.writeFileSync(apacheDest, RUST_STDLIB_APACHE_FALLBACK, "utf8");
    }
  }

  const mitDest = path.join(licensesOut, "MIT.txt");
  if (!isNonEmptyRegularFile(fsModule, mitDest)) {
    fsModule.writeFileSync(mitDest, RUST_STDLIB_MIT_LICENSE, "utf8");
  }

  const noticeDest = path.join(destination, notice);
  if (partialNoticePath) {
    fsModule.copyFileSync(partialNoticePath, noticeDest);
  } else {
    fsModule.writeFileSync(noticeDest, buildFallbackRustStdlibNoticeHtml(copiedToolchainFiles), "utf8");
  }
  return { mode: "fallback", source: null, copiedToolchainFiles };
}

module.exports = { parseCargoBuild, copyCrateLicenses, copyRustStandardLibraryNotices };
