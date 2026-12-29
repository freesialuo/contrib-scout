// npm's current latest may include build metadata even though our release tags cannot.
const semver = /^(?<core>(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*))(?:-(?<prerelease>[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+(?<build>[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$/;

function matchVersion(version) {
  const match = semver.exec(version);
  if (!match || match[0] !== version || match.groups.prerelease?.split('.').some(id => /^0\d+$/.test(id))) return null;
  return match.groups;
}

export function parseRelease(tag, expectedVersion) {
  const version = tag?.slice(1);
  const match = matchVersion(version);
  if (!tag?.startsWith('v') || !match || match.build) {
    throw new Error(`Expected a v-prefixed SemVer release tag without build metadata, got ${tag}`);
  }
  if (version !== expectedVersion) {
    throw new Error(`Tag ${tag} does not match npm package version ${expectedVersion}`);
  }
  return { version, prerelease: Boolean(match.prerelease) };
}

export function distTag({ version, prerelease }, latest) {
  if (prerelease) return 'next';
  if (latest === null) return 'latest';

  const current = matchVersion(latest);
  if (!current) throw new Error(`Invalid npm latest version: ${latest}`);
  const parts = version.split('.');
  const latestParts = current.core.split('.').map(BigInt);
  for (const [i, part] of parts.map(BigInt).entries()) {
    if (part < latestParts[i]) return `release-${parts[0]}.${parts[1]}`;
    if (part > latestParts[i]) return 'latest';
  }
  // A stable release is at least as recent as any prerelease of the same version.
  return 'latest';
}

function differentTarball(packageVersion) {
  return new Error(
    `${packageVersion} already exists with a different tarball. ` +
    'Follow manual recovery in docs/releasing.md with the original SHA256SUMS or its digest, or release a new patch version.',
  );
}

export async function assertNotDiverged({ packageVersion, integrity, lookup }) {
  const existing = await lookup();
  if (existing !== null && existing !== integrity) {
    throw differentTarball(packageVersion);
  }
  return existing === null ? 'unpublished' : 'already-published';
}

export async function publishOnce({ packageVersion, integrity, lookup, publish }) {
  let { integrity: existing, latest } = await lookup();
  if (existing === null) {
    const result = await publish(latest);
    if (result.error) throw result.error;
    if (result.status === 0) return 'published';

    // A failed command can race with another publisher or lose the success response.
    existing = (await lookup()).integrity;
    if (existing === null) {
      throw new Error(`npm publish failed for ${packageVersion} (exit ${result.status ?? result.signal})`);
    }
  }

  if (existing !== integrity) throw differentTarball(packageVersion);
  return 'already-published';
}
