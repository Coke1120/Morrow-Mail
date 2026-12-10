"use strict";

const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

const root = path.resolve(__dirname, "..");
const read = file => fs.readFileSync(path.join(root, file), "utf8").replace(/\r\n/g, "\n");
const run = (program, args) => execFileSync(program, args, { cwd: root, encoding: "utf8" });
const matrix = "docs/adr/ADR-rust-migration-matrix.md";

function checkInventory(files, document) {
  const manifests = files.filter(file => file.endsWith("/Cargo.toml")).sort();
  const rows = Array.from(document.matchAll(/^\| `(rust\/[\w/-]+)` \|/gm), ([, crate]) => `${crate}/Cargo.toml`);
  assert.ok(manifests.length, "No Rust manifests discovered");
  assert.deepEqual(rows.sort(), manifests, "Rust manifests and migration matrix disagree");
  const owners = new Set([...manifests.map(file => path.posix.dirname(file)), "rust/desktop-fixture"]);
  for (const file of files.filter(file => /(?:\.rs|\/Cargo\.lock)$/.test(file))) {
    let dir = path.posix.dirname(file);
    while (dir !== "rust" && !owners.has(dir)) dir = path.posix.dirname(dir);
    assert.ok(owners.has(dir), `Orphan Rust source or lockfile: ${file}`);
  }
  return manifests;
}

function checkManifests(files, manifests) {
  const source = new Set(files.map(file => path.resolve(root, file)));
  const inventory = new Set(manifests.map(file => path.resolve(root, file)));
  const members = new Set();
  const binaries = new Map();
  for (const manifest of manifests) {
    const metadata = JSON.parse(run("cargo", [
      "metadata", "--no-deps", "--locked", "--offline", "--format-version=1",
      "--manifest-path", manifest,
    ]));
    for (const pkg of metadata.packages) {
      assert.ok(metadata.workspace_members.includes(pkg.id), `Unexpected Cargo package: ${pkg.id}`);
      const manifestPath = path.resolve(pkg.manifest_path);
      assert.ok(inventory.has(manifestPath), `Undocumented Cargo member: ${manifestPath}`);
      members.add(manifestPath);
      for (const dependency of pkg.dependencies.filter(dep => dep.path)) {
        assert.ok(inventory.has(path.resolve(dependency.path, "Cargo.toml")),
          `${manifest} has an out-of-inventory path dependency: ${dependency.path}`);
      }
      for (const target of pkg.targets) {
        const targetPath = path.resolve(target.src_path);
        assert.ok(source.has(targetPath) && fs.statSync(targetPath).isFile(),
          `${manifest} has a missing or out-of-inventory target: ${target.src_path}`);
      }
      binaries.set(manifestPath, pkg.targets.filter(target => target.kind.includes("bin")).map(target => target.name));
    }
  }
  assert.deepEqual([...members].sort(), [...inventory].sort(), "Orphan Cargo manifests");
  return binaries;
}

function checkDesktop(load, binaries, files) {
  const mac = "rust/desktop-macos";
  const win = "rust/desktop-windows";
  const nsis = load(`${win}/installer/native-dev.nsi`);
  const macPack = load(`${mac}/package-dev.js`);
  const winStage = load(`${win}/stage-dev-package.cjs`);
  const assertIncludes = (text, fragment) => assert.ok(text.includes(fragment), `Missing native packaging path: ${fragment}`);

  for (const [crate, names] of [
    ["desktop-macos", ["morrow-desktop-macos", "morrow-template-list"]],
    ["desktop-windows", ["morrow-desktop-windows", "morrow-template-list"]],
    ["local-folder-list", ["morrow-local-folder-list"]],
    ["startup-upgrade-fixture", ["morrow-startup-upgrade-fixture"]],
    ["morrow-mcp-native", ["morrow-mcp-native"]],
    ["mcp-initialize", ["morrow-mcp-initialize"]],
  ]) {
    for (const name of names) {
      assert.ok(binaries.get(path.join(root, "rust", crate, "Cargo.toml"))?.includes(name),
        `Missing native Cargo binary: ${crate}/${name}`);
      if (crate !== "desktop-windows" && crate !== "mcp-initialize") assertIncludes(macPack, `"${name}"`);
      if (crate !== "desktop-macos" && crate !== "mcp-initialize") {
        assertIncludes(winStage, `'${name}.exe'`);
        const installed = {
          "morrow-desktop-windows": "${LAUNCHER}",
          "morrow-startup-upgrade-fixture": "${UPGRADE_WRITER}",
        }[name] ?? `${name}.exe`;
        assertIncludes(nsis, `File "\${STAGE_DIR}\\${installed}"`);
      }
    }
  }

  assert.doesNotMatch(macPack, /\b(?:morrow-mcp\.cjs|morrow-mcp-initialize|bundle-mcp)\b/,
    "macOS dev packager must bundle morrow-mcp-native without Node morrow-mcp.cjs or morrow-mcp-initialize");
  assert.doesNotMatch(winStage, /\b(?:morrow-mcp\.cjs|morrow-mcp-initialize|bundle-mcp)\b/,
    "Windows dev packager must bundle morrow-mcp-native without Node morrow-mcp.cjs or morrow-mcp-initialize");
  assert.doesNotMatch(nsis, /\b(?:morrow-mcp\.cjs|morrow-mcp-initialize)\b/,
    "Windows dev installer must bundle morrow-mcp-native without Node morrow-mcp.cjs or morrow-mcp-initialize");
  assertIncludes(macPack, "copyCrateLicenses");
  assertIncludes(macPack, "copyRustStandardLibraryNotices");
  assert.doesNotMatch(macPack, /share\/doc\/rustc/, "macOS dev packager must delegate stdlib notices to copyRustStandardLibraryNotices");
  assertIncludes(winStage, "copyCrateLicenses");
  assertIncludes(winStage, "copyRustStandardLibraryNotices");
  assertIncludes(nsis, 'File /r "${STAGE_DIR}\\licenses"');

  assertIncludes(macPack, "<key>CFBundleExecutable</key><string>morrow-desktop-macos</string>");
  assertIncludes(macPack, 'copy(path.join(host.out_dir, "morrow-webview"), path.join(macos, "morrow-webview"))');
  assertIncludes(load(`${mac}/build.rs`), '"src/webview.m"');
  assertIncludes(nsis, '!define LAUNCHER "morrow-desktop-windows.exe"');
  assertIncludes(nsis, '!define UPGRADE_WRITER "morrow-startup-upgrade-fixture.exe"');
  assertIncludes(nsis, 'File /r "${STAGE_DIR}\\app"');
  assert.doesNotMatch(nsis, /^\s*(?:Exec(?:Wait|Shell(?:Wait)?)?|nsExec::\w+|CreateShortCut)\b/im,
    "Review new installer startup commands or shortcuts");
  for (const stage of [macPack, winStage, nsis]) {
    assert.doesNotMatch(stage, /["'][^"'\n]*(?:node\.exe|electron\.exe|app\.asar|Electron\.framework)["']/i,
      "Node/Electron artifact in native package staging");
  }

  const macReleasePack = load("scripts/pack-native-macos.js");
  const winReleasePack = load("scripts/pack-native-windows.js");
  const pkg = JSON.parse(load("package.json"));
  assert.equal(fs.existsSync(path.join(root, "host")), false, "Legacy host/ directory must not exist");
  assert.equal(Object.hasOwn(pkg, "main"), false, "package.json must not retain legacy host main entrypoint");
  assert.equal(Object.hasOwn(pkg, "build"), false, "package.json must not retain electron-builder build configuration");
  assert.equal(pkg.scripts.start, "node scripts/start-rust.js", "package.json start must point to native Rust launcher");
  assert.equal(pkg.scripts["dist:mac"], "node scripts/pack-native-macos.js", "package.json dist:mac must point to native Rust packager");
  assert.equal(pkg.scripts["dist:win"], "node scripts/pack-native-windows.js", "package.json dist:win must point to native Rust packager");
  assert.equal(pkg.scripts["dist:unsigned"], "node scripts/pack-native-macos.js", "package.json dist:unsigned must point to native Rust packager");
  for (const retiredScript of ["start:electron", "pack:electron", "dist:electron", "dist:electron:mac", "predist:electron:win", "dist:electron:win"]) {
    assert.equal(Object.hasOwn(pkg.scripts, retiredScript), false, `package.json must not retain retired script ${retiredScript}`);
  }
  for (const retiredDep of ["electron", "electron-builder", "electron-updater", "better-sqlite3"]) {
    assert.equal(Boolean(pkg.dependencies?.[retiredDep] || pkg.devDependencies?.[retiredDep]), false,
      `package.json must not declare retired dependency ${retiredDep}`);
  }
  assertIncludes(macReleasePack, 'path.join(ROOT, "dist")');
  assertIncludes(winReleasePack, 'path.join(ROOT, "dist")');
  for (const prodPack of [macReleasePack, winReleasePack]) {
    assertIncludes(prodPack, "morrow-mcp-native");
    assert.doesNotMatch(prodPack, /\b(?:morrow-mcp\.cjs|morrow-mcp-initialize|bundle-mcp)\b/,
      "Native release packagers must bundle morrow-mcp-native without Node morrow-mcp.cjs or morrow-mcp-initialize");
  }

  // shortcut: review the current process call sites and target expressions, use binary inspection
  // and a clean-machine launch to check dynamic loading and arbitrary future process APIs.
  const launches = new Map([
    [`${mac}/src/main.rs`, ['"/usr/bin/plutil"', '"/usr/bin/codesign"', '"/usr/bin/open"', "update_helper", "binary", "adapter"], [
      'dir.join("morrow-webview")', 'with_file_name("morrow-template-list")', 'macos.join(UPGRADE_WRITER)', '"morrow-startup-upgrade-fixture"', '"--apply-staged-macos-update"',
    ]],
    [`${win}/src/webview.rs`, ["verified_installer", "package.join(WRITER)"], [
      'with_file_name("morrow-template-list.exe")', 'with_file_name("morrow-local-folder-list.exe")',
      '"morrow-startup-upgrade-fixture.exe"', '"/LAUNCH"',
    ]],
    ["rust/desktop-fixture/templates.rs", ["&self.templates", 'concat!(env!("OUT_DIR"), "/morrow-webview")'], ['"morrow-local-folder-list"']],
    ["rust/desktop-fixture/local_folders.rs", ["helper"], []],
    ["rust/desktop-fixture/dev_profile.rs", ['"powershell.exe"'], ["#[cfg(test)]"]],
  ].map(([file, commands, paths]) => [file, { commands, paths }]));
  for (const file of launches.keys()) assert.ok(files.includes(file), `Missing launch source: ${file}`);
  for (const file of files.filter(file => /^rust\/desktop-(?:fixture\/|(?:macos|windows)\/src\/)/.test(file)
      && /\.(?:rs|m|js)$/.test(file))) {
    const { commands = [], paths = [] } = launches.get(file) ?? {};
    const text = load(file);
    const calls = Array.from(text.matchAll(/\bCommand\s*::\s*new\s*\((.+)\)/g), ([, argument]) => argument);
    assert.deepEqual(calls, commands, `Review changed process targets in ${file}`);
    assert.equal((text.match(/\bCommand\s*::\s*new\s*\(/g) ?? []).length, commands.length,
      `Review changed process count in ${file}`);
    assert.doesNotMatch(text, /\b(?:NSTask|posix_spawnp?|execve|CreateProcess[AW]?|ShellExecute[AW]?)\b/,
      `Review new process API in ${file}`);
    const runtime = file.endsWith(".js")
      ? /\b(?:require\s*\(|import\s*\(?|from\s+)\s*["'](?:node:|electron["'/])/
      : /["'](?:[^"'\n]*[/\\](?:node|electron)|(?:node|electron)\.exe|morrow-mcp\.cjs)["']/i;
    assert.ok(!runtime.test(text), `Node/Electron runtime reference in ${file}`);
    for (const fragment of paths) assertIncludes(text, fragment);
  }
}

const files = [...new Set(run("git", ["ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", "rust/"])
  .split("\0").filter(Boolean))];
const document = read(matrix);
const manifests = checkInventory(files, document);
for (const file of files.filter(file => /(?:\.rs|\/Cargo\.(?:toml|lock))$/.test(file))) {
  assert.ok(fs.statSync(path.join(root, file), { throwIfNoEntry: false })?.isFile(), `Missing Rust file: ${file}`);
}
const binaries = checkManifests(files, manifests);
checkDesktop(read, binaries, files);

assert.throws(() => checkInventory([...files, "rust/orphan/src/main.rs"], document), /Orphan Rust source/);
assert.throws(() => checkDesktop(file => {
  const text = read(file);
  return file === "rust/desktop-macos/src/main.rs" ? text.replace("Command::new(adapter)", 'Command::new("node")') : text;
}, binaries, files), /changed process targets/);

console.log(`Rust packaging audit passed: ${manifests.length} manifests, native Rust production packagers, and zero legacy host/Electron dependencies.`);
console.log("dev default cutover verified; external Developer ID/SignPath signing and real-account live OAuth remain post-cutover tracked limits.");
