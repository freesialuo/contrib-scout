import { createHash } from 'node:crypto';
import { createReadStream } from 'node:fs';
import { assertNotDiverged } from './npm-release-decisions.mjs';

export const registry = 'https://registry.npmjs.org';

export async function tarballIntegrity(archive) {
  const hash = createHash('sha512');
  for await (const chunk of createReadStream(archive)) hash.update(chunk);
  return `sha512-${hash.digest('base64')}`;
}

export async function publishedState(name, version) {
  const registryName = name.replace('/', '%2f');
  const response = await fetch(`${registry}/${registryName}`, {
    headers: { 'Cache-Control': 'no-cache' }, signal: AbortSignal.timeout(15_000),
  });
  if (response.status === 404) return { integrity: null, latest: null };
  if (!response.ok) throw new Error(`npm registry returned HTTP ${response.status} loading ${name}@${version}`);

  const { versions, 'dist-tags': tags } = await response.json();
  if (!tags || typeof tags !== 'object' || Array.isArray(tags)) throw new Error(`Missing npm dist-tags for ${name}`);
  const published = versions[version];
  if (published && !published.dist?.integrity) throw new Error(`Missing npm integrity for published ${name}@${version}`);
  return { integrity: published?.dist.integrity ?? null, latest: tags.latest ?? null };
}

export function checkTarball({ name, version }, integrity) {
  return assertNotDiverged({
    packageVersion: `${name}@${version}`, integrity,
    lookup: async () => (await publishedState(name, version)).integrity,
  });
}
