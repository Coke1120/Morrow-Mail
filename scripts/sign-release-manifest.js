'use strict';

// Invoked only by an authorized release workflow; no credential discovery.
// The approved trust root is committed source, never an environment override.
const { createManifest } = require('./create-update-manifest');
const { preflight } = require('./release-preflight');
const { macZipName, WINDOWS_SETUP_NAME } = require('./lib/update-manifest');
const path = require('node:path');

async function signRelease({ artifact, outputDir, privateKey, publicKey, version, ref, sha, platform = 'darwin', arch }) {
  const signingKeyPresent = Buffer.isBuffer(privateKey)
    ? privateKey.length > 0
    : typeof privateKey === 'string' && privateKey.trim().length > 0;
  preflight({ publicKey, signingKeyPresent, version, ref, sha });
  return createManifest({ artifact, outputDir, privateKey, publicKey, version, platform, arch });
}
if (require.main === module) {
  const args = process.argv.slice(2);
  let target = 'macos';
  if (args.length === 2 && args[0] === '--platform' && (args[1] === 'macos' || args[1] === 'windows')) {
    target = args[1];
  } else if (args.length !== 0) {
    console.error('Expected optional --platform macos|windows');
    process.exit(1);
  }
  const privateKey = Buffer.from(process.env.MORROW_UPDATE_SIGNING_KEY || '', 'utf8');
  delete process.env.MORROW_UPDATE_SIGNING_KEY;
  const version = require('../package.json').version;
  const artifact = target === 'windows'
    ? path.join('dist', WINDOWS_SETUP_NAME)
    : path.join('dist', macZipName('arm64'));
  signRelease({ artifact, outputDir: path.join('dist', 'signed-update-manifest'), privateKey,
    publicKey: require('./lib/update-trust').publicKey, version,
    platform: target === 'windows' ? 'win32' : 'darwin',
    arch: target === 'windows' ? 'x64' : 'arm64',
    ref: process.env.GITHUB_REF, sha: process.env.GITHUB_SHA
  }).then(() => console.log(`Release manifest (${target}) signed and verified against committed public key.`))
    .catch(() => { console.error('Release signing failed; no manifest may be published. Check approved key pairing, artifact and release version.'); process.exitCode = 1; })
    .finally(() => privateKey.fill(0));
}
module.exports = { signRelease };
