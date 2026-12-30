# Releasing

Tag pushes matching `vX.Y.Z` or `vX.Y.Z-<prerelease>` (no build metadata) trigger the **Release** workflow, [`.github/workflows/release.yml`](../.github/workflows/release.yml). It ships the GitHub Release and the npm package together, from the same tested bytes.

## Pipeline

1. **version** fails unless the tagged commit is on `main` and the tag, `npm/package.json`, and every Cargo workspace package agree.
2. **checks** runs actionlint, rustfmt, clippy, rustdoc, the MSRV check, the license notices, and the Node script tests. **deny** requires both cargo-deny checks to pass, including advisories. In parallel, **native** builds and tests release binaries for all five targets with the pinned toolchain from [`.github/rust-toolchain/rust-toolchain.toml`](../.github/rust-toolchain/rust-toolchain.toml). It checks both Linux binaries for newer glibc symbols and runs them on glibc 2.34.
3. Once all three jobs pass, **pack** stages and packs `@freesialuo/contrib-scout`, verifies its contents and SHA-512 integrity, smoke-installs it offline, then builds the GitHub Release assets from the same binaries: `contrib-scout-vX.Y.Z-<target>.tar.gz` (`.zip` for `win32-x64`, each holding the binary, README, and licenses), the exact npm tarball, and `SHA256SUMS`.
4. **draft** refuses to continue if npm already holds this version with a different tarball, then creates the GitHub Release as a **draft** with those assets and generated notes (marked prerelease when the tag has a `-` suffix).
5. **publish** publishes the tarball through npm trusted publishing (OIDC, with provenance). Prereleases go to `next`. A stable version goes to `latest` if that tag is absent or the version is at least as recent as the current `latest`. An older stable version goes to `release-<major>.<minor>` (for example, `0.4.1` goes to `release-0.4` when `latest` is `0.5.0`). If `next` or the selected `release-<major>.<minor>` already points to a newer version, the tarball is published under `version-<full-version>` so installs from the channel keep getting the newer build. The `npm` environment requires a maintainer's approval under **Review deployments**.
6. **release** re-checks the draft's assets and compares the tarball's SHA-512 integrity with the exact version on npm before making the draft public. If npm has yet to list the version, the job retries the lookup every 30 seconds up to 10 times, then checks the draft again once the version appears. It never repeats `npm publish`. A different tarball or a registry error stops the job immediately. The release is marked **Latest** only when it is a stable version at least as recent as the release GitHub currently shows as latest, so a backport such as `0.4.1` after `0.5.0` does not take the badge.

Different tags can build in parallel. The **publish** and **release** jobs each have a separate queue shared across tags so only one job at a time reads and updates each destination's latest version.

During step 3, `cargo-about` generates `THIRD-PARTY-LICENSES.txt` from the locked dependency graph for all five release targets. The npm tarball and each native archive include a copy alongside the project licenses.

If the repository variable `NPM_TRUSTED_PUBLISHING_ENABLED` is not `true`, the run stops after **draft**. Nothing becomes public, so GitHub and npm cannot diverge. The run summary notes this, and the verified tarball stays available in the `npm-package` artifact.

Every step can be re-run. An existing npm version passes only if its tarball is byte-identical. An existing draft is repaired to match the run's assets; it is private, and it is only made public after npm matches. A published GitHub Release is never changed: re-running against it passes only if its assets are identical, and fails otherwise.

After a partial failure, use **Re-run failed jobs** while the run still holds its original artifacts. **Re-run all jobs** replaces them with a rebuild, and the binaries are not byte-reproducible. If npm already holds different bytes, retrying the failed jobs will reuse the mismatched rebuild. Follow manual recovery instead.

### Manual recovery

If the rebuild differs from npm or the 30-day window for artifacts and re-runs has expired, first check whether npm holds the version. If it does not, release a new patch version. If npm holds it and the GitHub Release is still a draft, do by hand what the **release** job does before publishing the draft: confirm the draft still holds every asset (the five native archives, the npm tarball, and `SHA256SUMS`), that the tarball has the same SHA-512 integrity as the published package (`npm view @freesialuo/contrib-scout@X.Y.Z dist.integrity`), and that each archive and the tarball match their lines in `SHA256SUMS` (the file has no line for itself). The draft's own `SHA256SUMS` only shows that the assets agree with each other, not that they are the tested ones, so it must also be byte-identical to an original copy of `SHA256SUMS` (or its SHA-256 digest) that you kept from the run outside the draft. Only then publish the draft; if an asset is missing or differs, or you kept no original `SHA256SUMS`, do not publish it and release a new patch version instead.

During manual recovery, also check that every native archive contains a `THIRD-PARTY-LICENSES.txt` byte-identical to the copy in the verified npm tarball.

## Cutting a release

`main` accepts changes only through pull requests, so the release commit is merged first and tagged afterwards.

1. On a branch, set `[workspace.package].version` in `Cargo.toml` and `"version"` in `npm/package.json` to the same SemVer string. Refresh `Cargo.lock` (`cargo check --workspace`), run the [development checks](../README.md#development), and run `node scripts/npm-release.mjs validate vX.Y.Z`. Open a pull request and merge it once CI passes.
2. Tag the merged commit on `main` and push only the tag:

   ```sh
   git switch main
   git pull --ff-only
   git tag -s vX.Y.Z -m "vX.Y.Z"
   git push origin vX.Y.Z
   ```

   A tag on a commit that is not on `main` fails at **version**.
3. Approve the `npm` deployment when the run asks for it.

If the run fails before **draft**, neither GitHub nor npm has a release yet. Re-run the failed jobs if the cause was temporary. Otherwise merge a fix and release the next patch version, or delete the tag and create it again on the fixed commit.

Only commits on `main` can be released, so releasing a fix for an older minor version is not supported ([#94](https://github.com/freesialuo/contrib-scout/issues/94) describes what it would take).

## Repository and npm setup

The release needs, once per repository:

- An npm trusted publisher for `@freesialuo/contrib-scout`: GitHub Actions, this repository, workflow `release.yml`, environment `npm`, with direct `npm publish` allowed. Configurations created after Sep 3, 2026 allow only `npm stage publish` by default, and the **publish** job runs `npm publish`.
- A GitHub environment named `npm` with required reviewers and a deployment rule allowing only tags matching `v*`. If you are the only maintainer, leave self-review allowed so you can approve your own release.
- The repository variable `NPM_TRUSTED_PUBLISHING_ENABLED` set to `true`.
- The default workflow permissions left read-only. Only the **draft** and **release** jobs request `contents: write`, and only **publish** requests `id-token: write`.

The repository also requires full commit SHAs for actions and enforces immutable releases. GitHub locks the tag and attachments when a new release is published. Drafts can still be repaired.

The steps below are only needed again for a new package name, or if the trusted publisher is revoked.

## The short name on npm

`npm-alias/` is the package `contrib-scout`, the short name of `@freesialuo/contrib-scout`. It keeps others from taking the name and only starts the real program.

- It follows the `latest` tag of the real package, so it is not published with a release. It is published by hand, and only when a file in `npm-alias/` changes (raise its version first): `npm publish ./npm-alias`.
- It loads `bin/contrib-scout.cjs` of the real package. When that file moves, change and publish the short name too.

## First release of a new package

npm only accepts a trusted publisher for a package that already exists, so publish the first tarball by hand. Use a clean clone, Bash, Git, Node.js 22 or later with a compatible npm CLI 11.15.0 or later, `tar`, and GNU `sha256sum`. Sign in to `gh` with access to read Actions artifacts and write releases. The setup in step 5 also needs repository administration access. Your npm account needs permission to publish the package and complete 2FA.

1. Leave `NPM_TRUSTED_PUBLISHING_ENABLED` unset and push the first tag (see [Cutting a release](#cutting-a-release)). The run builds everything and stops at a private draft release.
2. In the **Release** workflow, find the successful run that staged the draft for this tag. Set `run_id` to its numeric Actions run ID and `tag` to the exact tag. From the root of the clone, check out the tagged scripts and confirm the run used that commit. Use a fresh Bash session for the remaining steps. The first line stops that session if a command or pipeline fails.

   ```sh
   set -eo pipefail
   export GH_REPO=freesialuo/contrib-scout
   run_id=123456789
   tag=vX.Y.Z
   git fetch origin "refs/tags/$tag:refs/tags/$tag"
   git switch --detach "refs/tags/$tag"
   test "$(git rev-parse HEAD)" = "$(gh run view "$run_id" --json headSha --jq .headSha)"

   assets=$(mktemp -d)
   gh run download "$run_id" -n release-assets -D "$assets"
   (cd "$assets" && sha256sum --check --strict SHA256SUMS)
   tarball="$assets/freesialuo-contrib-scout-${tag#v}.tgz"
   GITHUB_REPOSITORY="$GH_REPO" node scripts/npm-release.mjs verify "$tag" "$tarball"
   ```

   For a renamed package, use its packed filename for `tarball`. Keep this original `release-assets` directory through step 6. It contains the tested npm tarball, all five native archives and their checksum list.
3. Log in and publish that exact file. npm asks for 2FA in the browser:

   ```sh
   npm login
   npm publish "$tarball" --access public
   ```

   For a prerelease version (`X.Y.Z-rc.1`), npm requires an explicit dist-tag: add `--tag next`, which is what the workflow uses for prereleases.

   A new package can take a few minutes to appear. npm may first show a `0.0.0-stage` placeholder version; it is harmless once `latest` points to the real version. A version published by hand carries no provenance.
4. Add the trusted publisher (from the CLI, or under the package's **Settings → Trusted publishing** on npmjs.com):

   ```sh
   npm trust github @freesialuo/contrib-scout --repo freesialuo/contrib-scout --file release.yml --env npm --allow-publish
   ```

5. If the `npm` environment does not exist, create it and its tag rule. Then set the variable.

   ```sh
   echo "{\"reviewers\":[{\"type\":\"User\",\"id\":$(gh api user --jq .id)}],\"prevent_self_review\":false,
     \"deployment_branch_policy\":{\"protected_branches\":false,\"custom_branch_policies\":true}}" \
     | gh api -X PUT repos/freesialuo/contrib-scout/environments/npm --input -
   gh api -X POST repos/freesialuo/contrib-scout/environments/npm/deployment-branch-policies -f type=tag -f 'name=v*'
   gh variable set NPM_TRUSTED_PUBLISHING_ENABLED --body true
   ```

   Or create the environment under the repository's **Settings → Environments**.
6. From the same tagged checkout, run the **release** job's publication command against the original Actions artifact.

   ```sh
   node scripts/github-release.mjs publish "$tag" "$assets"
   ```

   The command checks the local files against `SHA256SUMS`, compares every expected asset and digest with the draft on GitHub, and verifies this version's npm integrity against the downloaded tarball before it publishes the draft. If the version is still missing after the automatic retries, run the same command again once it is available. For differing assets or integrity, keep the draft private and follow [Manual recovery](#manual-recovery).

From the next version on, pushing a tag releases to both GitHub and npm.

The trusted publisher from step 4 expires if no trusted publish uses it within 2 days of its creation; the manual publish in step 3 does not count. Push the next release tag within those 2 days, or, if it has expired, recreate it before the next tag:

```sh
npm trust list @freesialuo/contrib-scout
npm trust revoke @freesialuo/contrib-scout --id <id>
npm trust github @freesialuo/contrib-scout --repo freesialuo/contrib-scout --file release.yml --env npm --allow-publish
```

and push the next tag within 2 days of recreating it.
