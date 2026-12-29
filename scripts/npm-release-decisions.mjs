// An existing npm version may include build metadata even though our release tags cannot.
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

// SemVer compares numeric identifiers by magnitude, then non-numeric ones by ASCII.
function compareParts(left, right) {
  const a = left.split('.');
  const b = right.split('.');
  for (let i = 0; i < Math.min(a.length, b.length); i++) {
    if (a[i] === b[i]) continue;
    const aNumeric = /^\d+$/.test(a[i]);
    const bNumeric = /^\d+$/.test(b[i]);
    if (aNumeric !== bNumeric) return aNumeric ? -1 : 1;
    if (aNumeric) return BigInt(a[i]) < BigInt(b[i]) ? -1 : 1;
    return a[i] < b[i] ? -1 : 1;
  }
  return a.length - b.length;
}

function channelIsNewer(tags, channel, candidate) {
  if (!Object.hasOwn(tags, channel)) return false;
  const current = matchVersion(tags[channel]);
  if (!current) throw new Error(`Invalid npm ${channel} version: ${tags[channel]}`);
  const core = compareParts(current.core, candidate.core);
  if (core !== 0) return core > 0;
  if (!candidate.prerelease) return false;
  return !current.prerelease || compareParts(current.prerelease, candidate.prerelease) > 0;
}

export function distTag({ version, prerelease }, tags) {
  const candidate = matchVersion(version);
  let channel = 'next';
  if (!prerelease) {
    if (!channelIsNewer(tags, 'latest', candidate)) return 'latest';
    const [major, minor] = candidate.core.split('.');
    channel = `release-${major}.${minor}`;
  }
  // npm publish requires a tag. A version-specific tag leaves the shared channel in place.
  return channelIsNewer(tags, channel, candidate) ? `version-${version}` : channel;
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
  let { integrity: existing, tags } = await lookup();
  if (existing === null) {
    const result = await publish(tags);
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
