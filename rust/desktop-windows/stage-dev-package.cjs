'use strict';

const { execFileSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');
const {
  parseCargoBuild,
  copyCrateLicenses,
  copyRustStandardLibraryNotices,
} = require('../../scripts/rust-crate-licenses');

const [binDir, destination, ...extra] = process.argv.slice(2);
const includeWriter = extra.length === 1 && extra[0] === '--startup-upgrade-fixture';
if (!binDir || !destination || (extra.length && !includeWriter)) {
  throw new Error('Usage: node rust/desktop-windows/stage-dev-package.cjs BIN_DIR NEW_PACKAGE_DIR [--startup-upgrade-fixture]');
}

const root = path.resolve(__dirname, '../..');
const target = 'x86_64-pc-windows-msvc';
const resolvedBinDir = path.resolve(binDir);
const releaseArgs = path.basename(resolvedBinDir) === 'release' ? ['--release'] : [];
const cargoTargetDir = process.env.CARGO_TARGET_DIR
  || (path.basename(path.dirname(resolvedBinDir)) === target
    ? path.resolve(resolvedBinDir, '../..')
    : path.join(root, 'rust/desktop-windows/target'));

const prebuiltBinaries = [
  'morrow-desktop-windows.exe',
  'morrow-template-list.exe',
  'morrow-local-folder-list.exe',
];
if (includeWriter) prebuiltBinaries.push('morrow-startup-upgrade-fixture.exe');
const crates = [
  ['desktop-windows', ['morrow-desktop-windows', 'morrow-template-list']],
  ['local-folder-list', ['morrow-local-folder-list']],
  ['morrow-mcp-native', ['morrow-mcp-native']],
];
if (includeWriter) crates.push(['startup-upgrade-fixture', ['morrow-startup-upgrade-fixture']]);

const theme = 'rust/desktop-fixture/profile/settings.json';
const noticeFiles = ['LICENSE', 'LICENSE-MIT', 'NOTICE', 'THIRD_PARTY_NOTICES.md'];
for (const file of [
  ...prebuiltBinaries.map((name) => path.resolve(resolvedBinDir, name)),
  path.join(root, 'renderer/features-catalog.js'),
  path.join(root, theme),
  ...noticeFiles.map((name) => path.join(root, name)),
]) {
  if (!fs.statSync(file, { throwIfNoEntry: false })?.isFile()) {
    throw new Error(`Missing staging input: ${file}`);
  }
}

if (fs.existsSync(destination)) {
  throw new Error(`Staging destination already exists: ${destination}`);
}

function runCargo(command, ...args) {
  return execFileSync(command, args, {
    cwd: root,
    env: { ...process.env, CARGO_TARGET_DIR: cargoTargetDir },
    encoding: 'utf8',
    maxBuffer: 16 * 1024 * 1024,
    stdio: ['ignore', 'pipe', 'inherit'],
  });
}

// Refuse an existing output directory so its assets cannot mix with this build.
fs.mkdirSync(destination);
const app = path.join(destination, 'app');
const licenses = path.join(destination, 'licenses');
fs.mkdirSync(app);
fs.mkdirSync(licenses);

for (const binary of prebuiltBinaries) {
  fs.copyFileSync(path.join(resolvedBinDir, binary), path.join(destination, binary));
}

let mcpExecutable = null;
for (const [crate] of crates) {
  const manifest = path.join('rust', crate, 'Cargo.toml');
  const shared = ['--locked', '--manifest-path', manifest];
  const output = runCargo('cargo', 'build', ...shared, ...releaseArgs, '--target', target, '--bins', '--message-format=json');
  const { artifacts } = parseCargoBuild(output);
  if (crate === 'morrow-mcp-native') {
    const built = artifacts.find((item) => item.target.name === 'morrow-mcp-native' && item.executable);
    if (!built?.executable) {
      throw new Error('Cargo did not produce morrow-mcp-native.exe');
    }
    mcpExecutable = built.executable;
  }
  copyCrateLicenses(runCargo, shared, target, artifacts, licenses);
}
fs.copyFileSync(mcpExecutable, path.join(destination, 'morrow-mcp-native.exe'));

for (const file of noticeFiles) {
  fs.copyFileSync(path.join(root, file), path.join(licenses, file));
}
copyRustStandardLibraryNotices(root, path.join(licenses, 'rust-standard-library'));
fs.writeFileSync(
  path.join(licenses, 'README.txt'),
  'The repository notices also describe the Electron distribution. The Rust desktop uses native WebView2 and bundles the standalone native Rust morrow-mcp-native adapter with its Cargo crate licenses.\n',
);

// Copy only tracked app assets plus the generated features catalog so gitignored
// Electron build outputs under resources/ never leak into the staged package.
for (const file of runCargo('git', 'ls-files', '-z', '--', 'renderer', 'shared', 'resources', 'host/ai-setup.html', 'host/ai-setup.js').split('\0').filter(Boolean)) {
  const destinationFile = path.join(app, file);
  fs.mkdirSync(path.dirname(destinationFile), { recursive: true });
  fs.copyFileSync(path.join(root, file), destinationFile);
}
fs.copyFileSync(path.join(root, 'renderer/features-catalog.js'), path.join(app, 'renderer/features-catalog.js'));
fs.mkdirSync(path.dirname(path.join(app, theme)), { recursive: true });
fs.copyFileSync(path.join(root, theme), path.join(app, theme));
