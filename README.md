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

  Each mark has a one-line note (what was found, with a citation) and free-form tags such as `ai:banned`, `ai:human-review-required`, or `issue:assigned`. A `wip` mark is an atomic claim: it never takes a target another agent has marked. It expires after 15 minutes, so a crashed agent cannot hold a target forever; the next claim takes it over and says whose it was (`took_over_expired`). A final mark may replace another agent's mark, and says so. A tag nobody has used before is written as given, but the answer lists similar tags already in use (`new_tags`).
- **Annotated reads.** `search`, `policy`, `issues` and `issue` return their data with the marks attached. `issues` splits a repository's open issues into *unmarked*, *changed since marked* (GitHub updated the issue after the mark), and *marked* (title and mark only). This way, an agent reads only what nobody has read yet.

There are no gates, claims, quotas or policies enforced by the tool.

## Install

Requires an authenticated `gh` (`gh auth login`).

```sh
npm install -g @freesialuo/contrib-scout     # prebuilt binaries
# or
cargo install --path crates/contrib-scout     # Rust 1.95+
```

## Use

```sh
export CONTRIB_SCOUT_AGENT=agent-7            # name written on your marks

contrib-scout search repos "language:rust good-first-issues:>10 stars:>3000" --hide-marked
contrib-scout policy owner/repo --text        # CONTRIBUTING, AI_POLICY, AGENTS.md, PR template (+ owner/.github),
                                              # README "Contributing" section, outbound links; --path for more files
contrib-scout mark owner/repo --status info --tag ai:human-review-required \
  --note 'CONTRIBUTING.md: AI welcome, but you must understand and explain every change; no unreviewed AI PRs'

contrib-scout issues owner/repo --limit 20    # unmarked issues first; marked ones as title + mark
contrib-scout issue owner/repo#123            # body, comments, linked PRs
contrib-scout mark owner/repo#123 owner/repo#130 --status skip --tag issue:assigned --note 'assigned to @x, PR #140 open'
contrib-scout mark owner/repo#151 --status shortlist --tag issue:docs --note 'docs typo, maintainers asked for a PR'

contrib-scout marks --repo owner/repo         # everything known about a repository (no request)
contrib-scout marks o/a o/b o/c               # batch lookup; `unmarked` lists the free ones
contrib-scout marks --tag ai:banned
contrib-scout tags                            # tags in use, to reuse rather than invent synonyms
```

Everything prints JSON. Global options: `--agent`, `--db` (or `CONTRIB_SCOUT_DB`), and `--refresh` (ask GitHub again even if the cache is fresh). Cache lifetimes: searches 6 h, policy files 24 h, issue lists 30 min, single issues 10 min.

## Documentation

- [Design](docs/design.md) (Chinese): why the tool is this small.
- [Agent skill](skills/contrib-scout/SKILL.md): how agents should use it.
- [Releasing](docs/releasing.md).

## Development

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
node --test scripts/*.test.mjs
```
