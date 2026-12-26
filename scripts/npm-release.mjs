import { execFileSync, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { appendFileSync, createReadStream, readFileSync } from 'node:fs';
import { basename } from 'node:path';
import { assertNotDiverged, distTag, parseRelease, publishOnce } from './npm-release-decisions.mjs';

const root = new URL('../', import.meta.url);
const manifest = JSON.parse(readFileSync(new URL('npm/package.json', root), 'utf8'));
const targets = JSON.parse(readFileSync(new URL('npm/targets.json', root), 'utf8'));
const registry = 'https://registry.npmjs.org';
const command = 'contrib-scout';
const launcher = `bin/${command}.cjs`;

function validateCargoVersion(version) {
  const metadata = JSON.parse(execFileSync('cargo', [
    'metadata', '--locked', '--offline', '--no-deps', '--format-version', '1',
  ], { cwd: root, encoding: 'utf8' }));
  for (const pkg of metadata.packages) {
    if (pkg.version !== version) {
      throw new Error(`Cargo package ${pkg.name} is ${pkg.version}, expected ${version}`);
    }
  }
  if (!metadata.packages.some(pkg => pkg.targets.some(target => target.name === command && target.kind.includes('bin')))) {
    throw new Error(`Cargo metadata is missing the ${command} binary target`);
  }
}

function output(values) {
  console.log(JSON.stringify(values));
  if (process.env.GITHUB_OUTPUT) {
    for (const [key, value] of Object.entries(values)) {
      appendFileSync(process.env.GITHUB_OUTPUT, `${key}=${value}\n`);
    }
  }
}

async function verifyPackage(archive, { version, tarball }) {
  if (basename(archive) !== tarball) {
    throw new Error(`Unexpected release archive filename: ${archive}`);
  }

  const files = execFileSync('tar', ['-tf', archive], { encoding: 'utf8' }).trim().split(/\r?\n/);
  const expected = [
    'package/package.json', 'package/README.md', 'package/LICENSE-MIT', 'package/LICENSE-APACHE', 'package/THIRD-PARTY-LICENSES.txt',
    `package/${launcher}`, 'package/targets.json',
    ...Object.entries(targets).map(([target, executable]) => `package/native/${target}/${executable}`),
  ];
  if (JSON.stringify(files.sort()) !== JSON.stringify(expected.sort())) {
    throw new Error(`Unexpected files in release package: ${files.join(', ')}`);
  }

  const packed = JSON.parse(execFileSync('tar', ['-xOf', archive, 'package/package.json'], { encoding: 'utf8' }));
  if (packed.name !== manifest.name || packed.version !== version || packed.bin?.[command] !== launcher) {
    throw new Error('Packed name, version, or executable do not match the release');
  }
  const repository = process.env.GITHUB_REPOSITORY;
  if (repository && packed.repository?.url !== `git+https://github.com/${repository}.git`) {
    throw new Error(`Packed repository URL must match ${repository} for npm provenance`);
  }

  const hash = createHash('sha512');
  for await (const chunk of createReadStream(archive)) hash.update(chunk);
  return `sha512-${hash.digest('base64')}`;
}

async function publishedState(version) {
  const registryName = manifest.name.replace('/', '%2f');
  const response = await fetch(`${registry}/${registryName}`, {
    headers: { 'Cache-Control': 'no-cache' }, signal: AbortSignal.timeout(15_000),
  });
  if (response.status === 404) return { integrity: null, latest: null };
  if (!response.ok) throw new Error(`npm registry returned HTTP ${response.status} loading ${manifest.name}@${version}`);

  const { versions, 'dist-tags': tags } = await response.json();
  if (!tags || typeof tags !== 'object' || Array.isArray(tags)) throw new Error(`Missing npm dist-tags for ${manifest.name}`);
  const published = versions[version];
  if (published && !published.dist?.integrity) throw new Error(`Missing npm integrity for published ${manifest.name}@${version}`);
  return { integrity: published?.dist.integrity ?? null, latest: tags.latest ?? null };
}

async function publish(archive, release, integrity) {
  const packageVersion = `${manifest.name}@${release.version}`;
  const result = await publishOnce({
    packageVersion,
    integrity,
    lookup: () => publishedState(release.version),
    publish: latest => {
      const tag = distTag(release, latest);
      console.log(`Publishing ${packageVersion} with npm dist-tag ${tag}.`);
      return spawnSync('npm', [
        'publish', archive, '--registry', registry, '--access', 'public', '--tag', tag,
      ], { stdio: 'inherit' });
    },
  });
  if (result === 'already-published') {
    console.log(`${packageVersion} already published with the same integrity.`);
  }
}

const [operation, tag, archive, expectedIntegrity] = process.argv.slice(2);
const release = parseRelease(tag, manifest.version);
release.tarball = `${manifest.name.replace(/^@/, '').replace('/', '-')}-${release.version}.tgz`;

if (operation === 'validate') {
  validateCargoVersion(release.version);
  output(release);
} else if (operation === 'verify' && archive) {
  const integrity = await verifyPackage(archive, release);
  output({ integrity });
} else if (operation === 'check' && archive) {
  // `archive` holds the expected integrity here: check TAG INTEGRITY.
  const state = await assertNotDiverged({
    packageVersion: `${manifest.name}@${release.version}`, integrity: archive,
    lookup: async () => (await publishedState(release.version)).integrity,
  });
  console.log(`${manifest.name}@${release.version} is ${state} on npm.`);
} else if (operation === 'publish' && archive && expectedIntegrity) {
  if (!process.env.GITHUB_REPOSITORY) throw new Error('Publishing requires the GitHub repository context');
  const integrity = await verifyPackage(archive, release);
  if (integrity !== expectedIntegrity) throw new Error('Release tarball differs from the verified tarball');
  await publish(archive, release, integrity);
} else {
  throw new Error('Usage: node scripts/npm-release.mjs validate TAG | verify TAG TARBALL | check TAG INTEGRITY | publish TAG TARBALL INTEGRITY');
}
