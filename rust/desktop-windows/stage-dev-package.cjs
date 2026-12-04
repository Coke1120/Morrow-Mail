const fs = require('node:fs');
const path = require('node:path');

const [binDir, destination, ...extra] = process.argv.slice(2);
if (!binDir || !destination || extra.length) {
  throw new Error('Usage: node rust/desktop-windows/stage-dev-package.cjs BIN_DIR NEW_PACKAGE_DIR');
}

const root = path.resolve(__dirname, '../..');
const binaries = ['morrow-desktop-windows.exe', 'morrow-template-list.exe', 'morrow-local-folder-list.exe'];
const theme = 'rust/desktop-fixture/profile/settings.json';
for (const file of [
  ...binaries.map((name) => path.resolve(binDir, name)),
  path.join(root, 'renderer/features-catalog.js'),
  path.join(root, theme),
]) {
  if (!fs.statSync(file, { throwIfNoEntry: false })?.isFile()) {
    throw new Error(`Missing staging input: ${file}`);
  }
}

// Refuse an existing output directory so its assets cannot mix with this build.
fs.mkdirSync(destination);
const app = path.join(destination, 'app');
fs.mkdirSync(app);
for (const binary of binaries) {
  fs.copyFileSync(path.join(binDir, binary), path.join(destination, binary));
}
for (const directory of ['renderer', 'shared', 'resources']) {
  fs.cpSync(path.join(root, directory), path.join(app, directory), { recursive: true });
}
fs.mkdirSync(path.dirname(path.join(app, theme)), { recursive: true });
fs.copyFileSync(path.join(root, theme), path.join(app, theme));
