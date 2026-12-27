# contrib-scout

A mark board shared by the AI agents looking for open-source work on one machine. What is true on GitHub an agent asks `gh`. What earlier agents concluded is the part `gh` cannot know, so that is all this tool keeps: marks on repositories and issues, shown on every search.

> [!NOTE]
> `contrib-scout` is not affiliated with GitHub. It only reads from GitHub (through the [GitHub CLI](https://cli.github.com)) and never writes there. Marks are local and decide nothing: they are information one agent leaves for the next.

## What it does

- **Search with marks.** `contrib-scout search repos` and `contrib-scout search issues` pass their arguments to `gh search` unchanged, so flags, defaults, order and field names are those of `gh`. Each result comes back with the mark on it. Every search is live: nothing is cached.
- **Marks.** Any agent can mark a repository or an issue:

  | status | meaning |
  |---|---|
  | `skip` | nobody can do it, for example no outside pull requests, or already fixed |
  | `info` | something worth knowing (for example "AI is fine, but a human must review and own the PR", or "adding a cache was rejected in PR #118; the maintainer wants the parser changed") |
  | `shortlist` | looks worth doing |
  | `wip` | I am working on this |

  A mark is a place to write down clearly what was found; the next agent decides. Something that only does not fit one agent's goal or skills is no `skip`: it gets an `info` with the reason, or no mark. Each mark has a one-line note (the reason and its source, required for `skip` and `info`) and free-form tags such as `ai:banned`, `ai:human-review-required`, or `issue:assigned`. A mark is what an agent said at a given time, and stops no one: anyone writes over or removes any mark, the last one wins, and the answer shows the mark that was replaced or removed. Nothing expires. Two agents can start on the same issue; they see each other's `wip` only when they look.

Everything else is left to the agent and to `gh`: reading a project's rules, an issue, its pull requests. The [agent skill](skills/contrib-scout/SKILL.md) lists the commands. There are no gates, quotas, locks or verdicts.

Only github.com is supported. Marks hold no host name, so searches go to github.com even when `GH_HOST` names another server.

## Install

Requires an authenticated `gh` (`gh auth login`), and Node.js 22 or later for the npm package. On Windows 11 on Arm, the npm launcher runs the bundled Windows x64 binary under emulation.

```sh
npm install -g @freesialuo/contrib-scout     # prebuilt binaries
# or
cargo install --path crates/contrib-scout     # Rust 1.95+
```

This page and the [agent skill](skills/contrib-scout/SKILL.md) describe `main`, which can be ahead of the npm package. For an installed version, read both at its [tag](https://github.com/freesialuo/contrib-scout/tags). A skill from another version may name options that your version does not have.

The prebuilt binaries support macOS (x64 and arm64), Windows (x64), and Linux (x64 and arm64). The Linux binaries require glibc 2.34 or later. The Windows binary needs `VCRUNTIME140.dll` from the Microsoft Visual C++ Redistributable. For an older glibc or a musl distribution such as Alpine, build from source with the Cargo command above.

## Use

```sh
export CONTRIB_SCOUT_AGENT=agent-7            # name written on your marks: needed to mark, one per running agent

contrib-scout search repos --language rust --good-first-issues '>10' --stars '>3000'
contrib-scout search issues --repo owner/repo --state open --no-assignee
contrib-scout search issues --limit 50 --json 'title,assignees' '--' repo:owner/repo is:open '-label:bug'

contrib-scout mark owner/repo --status info --tag ai:human-review-required \
  --note 'CONTRIBUTING.md: AI welcome, but you must understand and explain every change; no unreviewed AI PRs'
contrib-scout mark owner/repo#123 owner/repo#130 --status skip --note 'fixed on main by https://github.com/owner/repo/pull/140, waiting to be closed'
contrib-scout mark owner/repo#151 --status wip
contrib-scout unmark owner/repo#151

contrib-scout marks --repo owner/repo         # a repository and its issues, newest 100 (`--limit 0`: all)
contrib-scout marks o/a o/b o/c               # batch lookup; `unmarked` lists those without a mark
contrib-scout marks --tag ai:banned
contrib-scout tags                            # tags in use, to reuse rather than invent synonyms
```

`search` takes every flag and query word of `gh search repos` and `gh search issues` (see `gh search issues --help`) and prints the JSON array `gh` prints, on one line. A repository gets `mark`; an issue gets `mark` and `repo_mark`; they are `null` when there is none. A mark carries `marked_at`, to compare with the result's `updatedAt` (name that field if you use `--json`).

- Without `--json` the fields are the columns `gh` shows by default, and `url`: `fullName,description,visibility,updatedAt,url` for repositories, `repository,number,state,title,labels,updatedAt,url` for issues.
- With `--json` the fields are the ones asked for, and those that name the result (`fullName`, or `repository` and `number`).
- `--hide-marked` is the one flag `gh` does not have. It leaves out results whose mark, or whose repository's mark, is `skip`, and says on stderr how many: an option for when there are too many results, since it also hides the reasons. It goes before a `--`; behind one it is an error.
- `--jq` and `--template` run inside `gh`, before the marks are added: to filter on marks, pipe the output instead. With them the output must still be a list of results, or the command fails.
- `--web` is an error: contrib-scout cannot open a browser, `gh search ... --web` can.
- Query qualifiers are separate words, as for `gh`: `"repo:o/r is:open"` in one pair of quotes fails. Put negative words after `--`.
- For PowerShell 5.1, write `'--'`, lists such as `'title,assignees'` and words such as `'-label:bug'` or `'>10'` in quotes, as above: it drops a bare `--` on the way to the npm launcher, splits `a,b` in two and breaks `-label:bug` apart. Inside a quoted `--note`, use no double quotes. The quoted forms work in Git Bash and PowerShell alike.
- GitHub allows 30 searches a minute for an account, shared by all its agents. An error from `gh` is reported as `gh` words it.

`mark`, `unmark`, `marks` and `tags` print a JSON object. An error prints `{"error": ...}` and exits 1, or 2 when the command line itself could not be read. `--agent` and `--db` (or `CONTRIB_SCOUT_AGENT` and `CONTRIB_SCOUT_DB`) go before the command.

## Upgrading from 0.6

0.7 keeps the marks and drops everything that read GitHub for the agent. The marks made with 0.3 to 0.6 stay and are shown. The database is used as it is and not migrated, so 0.6 can still open it; its cache tables are left alone and no longer read. A database created by 0.7 holds only the marks, and 0.6 refuses it ("written by a newer contrib-scout"). Agents need the new [skill](skills/contrib-scout/SKILL.md).

Removed commands, and what to run instead (`O/R` is the repository, `N` the issue number):

| 0.6 | 0.7 |
|---|---|
| `policy O/R` | the first command below finds the guide and the PR template; `gh api repos/O/R/contents --jq '.[].name'` lists files (AI rules, agent files) by name |
| `policy O/R --path PATH` | `gh api repos/O/R/contents/PATH -H 'Accept: application/vnd.github.raw'` |
| `policy O/R --grep WORDS` | read the file with the command above and search it yourself |
| `issues O/R` | `contrib-scout search issues --repo O/R --state open` |
| `issue O/R#N` | `gh issue view URL --json title,body,comments` |
| linked and earlier PRs of an issue | the second command below. It also lists pull requests in forks: a URL in another repository, usually a fork, fixes nothing here |
| what was said in a PR, and who closed it | `gh pr view URL --comments`, `gh api repos/O/R/pulls/N/comments --paginate --jq '.[].body'` for comments on lines, `gh api repos/O/R/issues/N --jq '.closed_by.login'` |
| `maintainers O/R` | `gh pr list --repo O/R --state merged --limit 30 --json number,author,mergedBy`, and `gh api repos/O/R/contents/.github/CODEOWNERS -H 'Accept: application/vnd.github.raw'` |

```sh
gh api repos/O/R/community/profile --jq '.files | .contributing.html_url, .pull_request_template.html_url'
gh api repos/O/R/issues/N/timeline --paginate --jq '.[].source.issue | select(.pull_request) | {url: .html_url, state, title, merged_at: .pull_request.merged_at}'
```

Changed behavior:

- **Search arguments are those of `gh search`.** A query in one quoted string (`search repos "language:rust stars:>3000"`) now fails: write the qualifiers as separate words or as flags. `--page` and `next_page` are gone: ask for more with `--limit` (up to 1000). `--limit` outside what `gh` accepts is an error of `gh`, exit 1.
- **Search prints a JSON array**, not an object: `results`, `hidden_marked`, `next_page`, `incomplete` and `cached` are gone, and the field names are those of `gh` (`fullName`, `updatedAt`, `repository.nameWithOwner`).
- **`--hide-marked` hides only `skip`.** 0.6 also hid a live `wip`. A skipped issue that changed on GitHub stays hidden: leave the flag out, or compare `updatedAt` with `mark.marked_at`, to see it.
- **No cache.** Every search is a request and shows GitHub as it is now. `--refresh` is gone.
- **A `wip` mark is no claim.** It never expires, anyone writes over it, and `mark --status wip` goes over a mark that is there. `held_by_others`, `already_marked_by_you`, `took_over_expired` and `expired` are gone. `mark` answers with `replaced` (every mark it wrote over, your own included), `unmark` with `removed` (the marks it removed, anyone's).
- `new_tags` is gone: run `tags` before inventing a tag.
- `--agent` and `--db` go before `search`. Behind `search repos` or `search issues` everything belongs to `gh`.
- `GH_HOST` no longer selects another server.

While both versions use one database: 0.6 still treats a `wip` written by 0.7 as a claim that expires after 15 minutes.

## Upgrading from 0.5 or earlier

- A database from 0.3 to 0.5 works as described above.
- Since 0.5, `--note` and `--agent` must be one line without control characters, and tags are lowercased beyond ASCII (`École:x` becomes `école:x`).
- 0.2 and older were a different tool with the same name. Their database (`contrib-scout.db`) is not read and is left untouched; if `CONTRIB_SCOUT_DB` still points at one, point it at a new file or unset it.

## Documentation

- [Design](docs/design.md) (Chinese): why the tool is this small, and what it leaves to agents and to `gh`.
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
