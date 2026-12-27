# contrib-scout

A shared notebook for AI agents looking for open-source work. Agents search GitHub, read each project's contribution policy and its issues, and write down what they concluded. Every later read, by any agent on the machine, comes back with those notes attached, and repeated reads come from one shared cache, so no two agents fetch or analyse the same thing twice.

> [!NOTE]
> `contrib-scout` is not affiliated with GitHub. It only reads from GitHub (through the [GitHub CLI](https://cli.github.com)) and never writes there. Marks are local and decide nothing: they are information one agent leaves for the next.

## What it does

- **One cache.** Searches, issue lists, issues and policy files are cached in one SQLite file. If two agents ask for the same thing at once, one sends the request and the other waits for its answer.
- **Marks.** Any agent can mark a repository or an issue:

  | status | meaning | hides it from later lists? |
  |---|---|---|
  | `skip` | not worth anyone's time (no outside PRs, AI PRs banned, issue taken or rejected, ...) | yes |
  | `shortlist` | recommended | no |
  | `info` | a fact worth knowing, no verdict (for example "AI is fine, but a human must review and own the PR") | no |
  | `wip` | an agent is reading it right now | yes |

  Each mark has a one-line note (what was found, with a citation) and free-form tags such as `ai:banned`, `ai:human-review-required`, or `issue:assigned`. A `wip` mark is an atomic claim: it never replaces a mark that is already there. Another agent's mark comes back under `held_by_others`; your own conclusion stays as it is and comes back under `already_marked_by_you`. A claim expires after 15 minutes, so a crashed agent cannot hold a target forever: from then on it is shown with `expired: true`, counts as unmarked, and the next claim takes it over and says whose it was (`took_over_expired`). A final mark may replace another agent's mark, and says so (`replaced`); `unmark` says what it removed and leaves another agent's live claim alone. Tags are lowercased; a new tag is always written, and when a tag already in use looks like the same idea the answer names it (`new_tags`).
- **Annotated reads.** `search`, `policy`, `issues` and `issue` return their data with the marks attached. `issues` splits a repository's open issues into *unmarked*, *changed since marked* (GitHub updated the issue after the copy the marking agent read), and *marked* (compact rows with the title and mark). This way, an agent reads only what nobody has read yet.
- **It says what it could not see.** `policy` says how many matching lines of each file it shows, names the files it did not read (`not_read`) and passes on what GitHub itself says (the description, pull requests or issues turned off), `issues` says when a repository has more open issues than it listed (`capped`) or has issues turned off (`issues_enabled`), and partial GitHub replies never replace complete cache entries. A missing supplemental read leaves the base issue or list available.

`policy` is a quick summary, not a verdict. It opens what a human contributor would: CONTRIBUTING, pull request templates, AI policy and agent files, and the README, found by file name in the root, `.github/` and `docs/`, and in `owner/.github`. They are cached whole (up to 100,000 characters each; a longer one is marked `truncated`). Other documents in the root and `.github/` are only named. The answer shows the lines about AI and contributing with the lines around them, exactly as written, whatever the format. The agent then searches the cached files with its own words or reads one whole. Whether a project takes AI contributions is for the agent to read and mark.

The tool assists and never decides: there are no gates, quotas or enforced policies. The only thing it arbitrates is a `wip` claim, for 15 minutes.

## Install

Requires an authenticated `gh` (`gh auth login`). On Windows 11 on Arm, the npm launcher runs the bundled Windows x64 binary under emulation.

```sh
npm install -g @freesialuo/contrib-scout     # prebuilt binaries
# or
cargo install --path crates/contrib-scout     # Rust 1.95+
```

This page and the [agent skill](skills/contrib-scout/SKILL.md) describe `main`, which can be ahead of the npm package. For an installed version, read both at its tag, for example [v0.5.0](https://github.com/freesialuo/contrib-scout/tree/v0.5.0). A skill from another version may name options that your version does not have.

The prebuilt binaries support macOS (x64 and arm64), Windows (x64), and Linux (x64 and arm64). The Linux binaries require glibc 2.34 or later. The Windows binary needs `VCRUNTIME140.dll` from the Microsoft Visual C++ Redistributable. For an older glibc or a musl distribution such as Alpine, build from source with the Cargo command above.

## Use

```sh
export CONTRIB_SCOUT_AGENT=agent-7            # name written on your marks: needed to mark, one per running agent

contrib-scout search repos "language:rust good-first-issues:>10 stars:>3000" --hide-marked
contrib-scout policy owner/repo --text        # quick summary of the contribution documents, with line numbers
contrib-scout policy owner/repo --grep "changelog|sign-?off"   # search the cached files (no new request)
contrib-scout policy owner/repo --path CONTRIBUTING.md         # one file, whole
contrib-scout mark owner/repo --status info --tag ai:human-review-required \
  --note 'CONTRIBUTING.md: AI welcome, but you must understand and explain every change; no unreviewed AI PRs'

contrib-scout maintainers owner/repo          # recent PR and review activity, paths and CODEOWNERS
contrib-scout issues owner/repo               # 20 unmarked issues in full (--limit), with PR history counts
contrib-scout issue owner/repo#123            # body, comments, linked PRs, mentions and PR history
contrib-scout mark owner/repo#123 owner/repo#130 --status skip --tag issue:assigned --note 'assigned to @x, PR #140 open'
contrib-scout mark owner/repo#151 --status shortlist --tag issue:docs --note 'docs typo, maintainers asked for a PR'

contrib-scout marks --repo owner/repo         # everything known about a repository (no request)
contrib-scout marks o/a o/b o/c               # batch lookup; `unmarked` lists the free ones
contrib-scout marks --tag ai:banned
contrib-scout tags                            # tags in use, to reuse rather than invent synonyms
```

Everything prints JSON (`policy --text` prints plain text); an error prints `{"error": ...}` and exits 1, or 2 when the command line itself could not be read. Global options: `--agent`, `--db` (or `CONTRIB_SCOUT_DB`), and `--refresh` (ask GitHub again even if the cache is fresh). Cache lifetimes: searches 6 h, policy files 24 h, issue lists 30 min, single issues 10 min.

`search repos` and `search issues` fetch one page at a time. If `--hide-marked` hides results and more are available, repeat the query with `--page N` using the returned `next_page` and the same `--limit`. Each page is cached separately. GitHub exposes the first 1,000 results. An answer with `incomplete: true` is shown once and never cached.

An update brings a skipped issue back into view. A live `wip` claim stays under `marked` in `issues` and hidden by `search --hide-marked` even when someone comments.

In `issue` details, `linked_prs` holds GitHub's open closing links. Other open PRs with a current link to the issue in their body or title appear in `mentioned_in_prs`. Check the PR before assuming someone is working on it. `closed_unmerged_prs` and `merged_prs` give historical leads with titles and URLs.

`cross_referenced_prs` keeps weaker timeline evidence in any state, including comments and references removed by edits. Follow `event_url` for context. If `pr_references_truncated` is true, check GitHub for additional links or earlier events.

### Reading the evidence

- `issues` adds `closed_unmerged_prs_count` to all three groups. Only explicit links and current body or title links count, once per repository and PR number. When `closed_unmerged_prs_count_complete` is false, a number is a lower bound and `null` means unknown. `closed_unmerged_prs_count_truncated` flags a query or row limit. If a count batch fails, the top-level `counts_errors` array lists the distinct error messages. At most four extra requests cover the first 100 displayed rows across unmarked, changed and marked, in that order.
- `issue` adds `history` to historical PRs. It reads up to five, starting with closed unmerged PRs. When `history.unavailable` is `read_failed`, `history.error` gives the reason. Follow `entries[].url` for reviews, inline comments, discussion and closing events. `closure.status` is `stated` for a recognized explanation from the final closer (see `evidence_urls`), `discussion_only` for other human discussion, or `unknown`. A close alone says nothing about rejection.
- `issue.maintainer_opinions.entries` preserves individual quotes, sources, times and GitHub associations. Compare `scope` (request, implementation or unknown) and `stance` (support, opposition or discussion) across authors and dates. Only a few explicit English and Chinese statements and formal review signals are recognized. Check the original words for qualifications and changes of mind.
- `maintainers` samples the 30 most recently updated PRs for human PR authors and reviewers with OWNER, MEMBER or COLLABORATOR associations in the last 30 days. Check `since`, `until` and `coverage`. `inferred_paths` are files touched by the PR. Only the separate `codeowners` text shows declared ownership patterns.

Check `complete`, `truncated` and any `unavailable` fields before relying on coverage. Supplemental reads have separate caches (PR history 10 minutes, counts and activity 30 minutes). A cached base result can still need a supplemental request. Missing evidence never changes marks, grouping or order.

`issue` and the first page of `issues` also fetch the names of contribution documents. With that listing cached, `policy` usually needs just one more request for the files. Without it, `policy` lists the directories first. Both parts are cached for 24 hours, and `--refresh` reads both again.

Files are read at HEAD. A file that fits 3,000 characters is shown whole in the summary; of a longer one, `shown` and `matches` say how many matching lines are in the answer. `--path` takes a path as printed, including `owner/.github:FILE`, or any other path in the repository.

## Upgrading from 0.5

Search now rejects `--limit` values outside 1–100 with exit code 2. The default is still 30. Use `--page` to request more results.

`policy` no longer parses documents, so its output changed:

- `files` holds `excerpts` (matching lines with their line numbers) for long files, and `text` for short ones. Use `--path` for a whole file.
- `section`, `readme_headings`, `links`, `other_docs`, `same_as`, `source`, `from_url` and `ref_ignored` are gone. Files of `owner/.github` are printed as `owner/.github:FILE`.
- `--path` takes a path, not a URL.

## Upgrading from 0.4

Existing marks and the database are kept, and 0.4 and 0.5 can use the same database.

- `--note` and `--agent` must be one line without control characters. 0.4 accepted a tab.
- Cached answers older than seven days are removed on the first cache write and once a day after that. Marks are not affected.
- `policy` answers are fetched again once, because their cache entries changed.
- Tags are lowercased beyond ASCII (`École:x` becomes `école:x`). 0.4 does not find such a tag when it is asked for with a capital, so run one version, or write these tags in lowercase, while both are in use.

## Upgrading from 0.2

0.3 is a different tool with the same name: the 0.2 commands (`sync`, `discover`, `candidates`, `gate`, `claim`, `track`, `doctor`, `quota`, `config`, `cache`, `repo`) are gone, and so are gates, leases and quotas. It keeps a new notebook in `state.db` in the user data directory and does not read or migrate the 0.2 database (`contrib-scout.db`, left untouched beside it), so policy and issue marks made with 0.2 have to be made again. If `CONTRIB_SCOUT_DB` still points at a 0.2 file, point it at a new one or unset it. Agents need the new [skill](skills/contrib-scout/SKILL.md).

## Documentation

- [Design](docs/design.md) (Chinese): why the tool is this small, and what it leaves to agents.
- [Roadmap](docs/roadmap.md) (Chinese): what comes next, and what will not be added.
- [Agent skill](skills/contrib-scout/SKILL.md): how agents should use it.
- [Releasing](docs/releasing.md).

## Development

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps
cargo +1.95 check --locked --workspace --all-targets  # rust-version in Cargo.toml
cargo deny --locked check
node --test scripts/*.test.mjs
```
