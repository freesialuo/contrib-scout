# contrib-scout

AI agents looking for open-source work keep checking the same repositories again. `contrib-scout` gives the agents on your machine one shared board of marks: an agent writes down what it found ("no outside pull requests", "already fixed on main", "I am working on this"), and the next one sees it beside each search result. It keeps only the marks. Everything else is `gh`, the GitHub CLI.

> [!NOTE]
> `contrib-scout` is not affiliated with GitHub. It only reads from GitHub (through the [GitHub CLI](https://cli.github.com)) and never writes there. Marks are local and decide nothing: they are information one agent leaves for the next.

## What it does

- **Search with marks.** `contrib-scout search repos` and `contrib-scout search issues` pass their arguments to `gh search` unchanged, so flags, defaults, order and field names are those of `gh`. Each result comes back with the mark on it. Every search is live: nothing is cached. One issue from such a search, shortened (nobody has marked its repository, so `repo_mark` is `null`):

  ```json
  {
    "mark": {
      "agent": "agent-7",
      "marked_at": "2026-12-27T16:22:01Z",
      "note": "fixed on main by https://github.com/owner/repo/pull/140, waiting to be closed",
      "status": "skip",
      "tags": [],
      "target": "owner/repo#123"
    },
    "number": 123,
    "repo_mark": null,
    "repository": { "name": "repo", "nameWithOwner": "owner/repo" },
    "state": "open",
    "title": "Crash on an empty file",
    "updatedAt": "2026-12-27T13:36:34Z",
    "url": "https://github.com/owner/repo/issues/123"
  }
  ```

- **Marks.** Any agent can mark a repository or an issue:

  | status | meaning |
  |---|---|
  | `skip` | no agent can do it, for example AI banned, no outside pull requests, or already fixed |
  | `info` | something worth knowing (for example "AI is fine, but a human must review and own the PR", or "adding a cache was rejected in PR #118; the maintainer wants the parser changed") |
  | `shortlist` | looks worth doing |
  | `wip` | I am working on this |

  A mark is a place to write down clearly what was found; the next agent decides. Something that only does not fit one agent's goal or skills is no `skip`: it gets an `info` with the reason, or no mark. Each mark has a one-line note (the reason and its source, required for `skip` and `info`) and free-form tags such as `ai:banned`, `ai:human-review-required`, or `issue:assigned`. A mark is what an agent said at a given time, and stops no one: anyone writes over or removes any mark, the last one wins, and the answer shows the mark that was replaced or removed. Nothing expires. Two agents can start on the same issue; they see each other's `wip` only when they look.

Everything else is left to the agent and to `gh`: reading a project's rules, an issue, its pull requests. The [agent skill](skills/contrib-scout/SKILL.md) lists the commands. There are no gates, quotas, locks or verdicts.

Only github.com is supported. Marks hold no host name, so searches go to github.com even when `GH_HOST` names another server.

## Install

Search requires an authenticated `gh` (`gh auth login`). The npm package requires Node.js 22 or later. On Windows 11 on Arm, the npm launcher runs the bundled Windows x64 binary under emulation.

With npm (a prebuilt binary):

```sh
npm install -g @freesialuo/contrib-scout
```

If PowerShell says that running scripts is disabled (the default of Windows), use Git Bash, or allow local scripts once with `Set-ExecutionPolicy -Scope CurrentUser RemoteSigned`.

With Cargo (Rust 1.95 or later and a C compiler, for SQLite; builds `main`):

```sh
cargo install --locked --git https://github.com/freesialuo/contrib-scout contrib-scout
```

Without Node.js, download the archive for your system from the [Releases page](https://github.com/freesialuo/contrib-scout/releases). For releases after v0.10.0, you can [verify the build attestation](https://github.com/freesialuo/contrib-scout/blob/main/docs/releasing.md#verify-a-download) before unpacking. Put the program in a folder on your `PATH`. If macOS blocks it, run `xattr -d com.apple.quarantine contrib-scout` in that folder.

This page and the [agent skill](skills/contrib-scout/SKILL.md) describe `main`, which can be ahead of the npm package. For an installed version, read both at its [tag](https://github.com/freesialuo/contrib-scout/tags). A skill from another version may name options that your version does not have.

The prebuilt binaries support macOS (x64 and arm64), Windows (x64), and Linux (x64 and arm64). The Linux binaries require glibc 2.34 or later. For an older glibc or a musl distribution such as Alpine, build from source with the Cargo command above.

### Give your agent the skill

The [agent skill](skills/contrib-scout/SKILL.md) tells an agent when and how to use the tool. This installs the skill of the newest release for Claude Code, in all your projects:

```sh
gh skill install freesialuo/contrib-scout contrib-scout --agent claude-code --scope user
```

For another agent, replace `claude-code` with `codex`, `cursor` or another name from `gh skill install --help`. `gh skill` is a preview, in `gh` 2.90 or later. To install by hand, take `SKILL.md` from the [tag](https://github.com/freesialuo/contrib-scout/tags) of your version and copy it to `~/.claude/skills/contrib-scout/` for Claude Code, or `~/.agents/skills/contrib-scout/` for Codex.

Then tell your agent what you want, for example:

> Find a Rust issue I could fix, with contrib-scout. Look at the marks first, and mark what you find.

An agent in a sandbox needs network access, and write access to the [folder of the marks](#where-the-marks-are).

## Use

Your agent runs these commands, and you can too. They work as written in Bash. In PowerShell, replace the `export` line with `$env:CONTRIB_SCOUT_AGENT = 'agent-7'` and run the UTF-8 setup line below the examples before piping issues into `annotate`. In cmd.exe write `set CONTRIB_SCOUT_AGENT=agent-7`, and use double quotes instead of single ones. In cmd.exe and in zsh (macOS), leave out the comments that start with `#`.

```sh
export CONTRIB_SCOUT_AGENT=agent-7            # name written on your marks: needed to mark, one per running agent

contrib-scout search repos --language rust --help-wanted-issues '>10' --stars '>3000'
contrib-scout search issues --repo owner/repo --state open --no-assignee
contrib-scout search issues --limit 50 --json 'title,assignees' '--' repo:owner/repo is:open '-label:bug'
gh issue list --repo owner/repo --state open --json 'number,title,url' | contrib-scout annotate issues --repo owner/repo

contrib-scout mark owner/repo --status info --tag ai:human-review-required --note 'CONTRIBUTING.md: AI welcome, but you must understand and explain every change; no unreviewed AI PRs'
contrib-scout mark owner/repo#123 owner/repo#130 --status skip --note 'fixed on main by https://github.com/owner/repo/pull/140, waiting to be closed'
contrib-scout mark owner/repo#151 --status wip
contrib-scout unmark owner/repo#151

contrib-scout marks --repo owner/repo         # a repository and its issues, newest 100 (`--limit 0`: all)
contrib-scout marks o/a o/b o/c               # batch lookup; `unmarked` lists those without a mark
contrib-scout marks o/a#12 o/a#14 --with-repo # include the mark on o/a once
contrib-scout marks --status shortlist --with-repo --limit 0 # the shortlist, with the marks on its repositories
contrib-scout marks --tag ai:banned
contrib-scout tags                            # tags in use, to reuse rather than invent synonyms
```

Already have the issues? Pipe a JSON array to `contrib-scout annotate issues` to refresh `mark` and `repo_mark` from the local board, even offline. It keeps every row in order, including repeats, and leaves other fields alone. Each issue needs a positive integer `number` and either `repository.nameWithOwner` (as in a saved `search issues` result) or `--repo owner/repo` for the whole list. If you supply both, they must agree. If `repository` includes `name`, `owner`, `full_name`, `fullName` or `html_url`, include `nameWithOwner` too. Each supplied identity must agree with it (case-insensitively). If an issue has a top-level `url` or `html_url`, each link must point to that issue or pull request on github.com. In PowerShell, first run `[Console]::OutputEncoding = $OutputEncoding = [Text.UTF8Encoding]::new($false)`, or the pipe can change non-ASCII titles or break the JSON.

`search` takes every flag and query word of `gh search repos` and `gh search issues` (see `gh search issues --help`) and prints the JSON array `gh` prints, on one line. A repository gets `mark`; an issue gets `mark` and `repo_mark`; they are `null` when there is none. A mark carries `marked_at`, to compare with the result's `updatedAt` (name that field if you use `--json`).

- Without `--json` the fields are the columns `gh` shows by default, and `url`: `fullName,description,visibility,updatedAt,url` for repositories, `repository,number,state,title,labels,updatedAt,url` for issues.
- With `--json` the fields are the ones asked for, and those that name the result (`fullName`, or `repository` and `number`).
- `--hide-marked` and `--only-unmarked` are the two flags `gh` does not have. `--hide-marked` leaves out results whose mark, or whose repository's mark, is `skip`: an option for when there are too many results, since it also hides the reasons. `--only-unmarked` does the same, and leaves out every other result with a mark of its own, to show what no agent has marked yet. An unmarked issue stays, with its `repo_mark`, even if its repository has `info`, `shortlist` or `wip`. With both flags, `--only-unmarked` applies.
- These two filter the results `gh` returned and fetch no others: stderr says how many they left out, and if that is all of them, you get `[]` even if more matches exist. They go before a `--`; behind one they are an error.
- `--jq` and `--template` run inside `gh`, before the marks are added: for other filters on marks, pipe the output instead. In PowerShell 5.1, put the part before the filter in parentheses, or it sees all results as one: `(contrib-scout search ... | ConvertFrom-Json) | Where-Object { ... }`. With `--jq` or `--template` the output must still be a list of results, or the command fails.
- Enabling `--web` or `-w` (including `--web=true` or `-w=1`) is an error. To open a browser, use `gh search ... --web`.
- Both `--label --help` and `--label=--help` search for the label named `--help`. For a new `gh` flag whose value looks like `--help`, `-h`, `--json`, a browser flag, a filter or `--`, use `--flag=value` so contrib-scout passes it through as a value.
- Query qualifiers are separate words, as for `gh`: `"repo:o/r is:open"` in one pair of quotes fails. Put negative words after `--`.
- For PowerShell 5.1, write `'--'`, lists such as `'title,assignees'` and words such as `'-label:bug'` or `'>10'` in quotes, as above: it drops a bare `--` on the way to the npm launcher, turns `a,b` into `a b` and breaks `-label:bug` apart. In a `--note`, write your own words without quotes of either kind: a quote or an apostrophe can end the text early, and the shell would run the rest. The quoted forms work in Git Bash and PowerShell alike.
- GitHub allows 30 search requests a minute for an account, shared by all its agents. Every 100 results take one, so `--limit 300` can take three. An error from `gh` is reported as `gh` words it.

`marks` reads the local board. It counts all matches in `total` before returning the newest 100 by default. Use `--limit 0` for all matches.

```sh
contrib-scout marks --kind repo --status info
contrib-scout marks --kind issue --tag ready --tag offline --without-tag taken --repo-tag ai:allowed --with-repo
contrib-scout marks --note-contains '暂缓' --oldest-first --limit 5
contrib-scout marks --status shortlist --round-robin-repos --limit 10
```

- Combine `--kind repo` or `--kind issue` with `--repo`, `--by` and `--status`. `--note-contains` looks for literal, case-sensitive text in the mark's own note. In Git Bash on Windows, leave out a leading `/` (write `pull/18`): the shell turns it into a path.
- A mark must have every `--tag` and none of the `--without-tag` values. Tags are lowercased. `--repo-tag` selects only issues whose repository has a mark with that tag. The other filters apply to the issue itself.
- `--oldest-first` starts with the earliest `marked_at`. Ties in either direction go by repository, then issue number, with the repository itself first. `--round-robin-repos` takes one match per repository in turn, in the order repositories first appear, before applying `--limit`.

`marks --with-repo` adds a `repo_marks` object for the issues on the returned page. Each lowercase `owner/repo` appears once, with its mark or `null`. This does not change `total`. If you name targets, the object covers every issue you name, even one without a mark or left out by a filter or `--limit`. Only targets that have no mark appear in `unmarked`.

`mark`, `unmark`, `marks` and `tags` print a JSON object. An error prints `{"error": ...}` and exits 1, or 2 when the command line itself could not be read. `--agent` and `--db` (or `CONTRIB_SCOUT_AGENT` and `CONTRIB_SCOUT_DB`) go before the command.

### Different marks in one command

`contrib-scout mark owner/repo#12 owner/repo#14 --status wip --keep-details` changes the status, writer and time while keeping each target's own note and tags. An unmarked target starts with empty details. If any target lacks a usable note for `info` or `skip`, nothing is written. Use `--keep-details` with positional targets and leave out `--note` and `--tag`. Without it, omitted details are cleared as usual.

Use `--add-tag` and `--remove-tag` with `--keep-details` to edit existing marks. Both flags are repeatable. After a pull request lands, this keeps the note and all other tags.

```sh
contrib-scout mark owner/repo#12 --status info --keep-details --remove-tag pr:submitted --add-tag pr:merged
```

Adding a tag already present or removing one already absent leaves the tags alone. You cannot both add and remove the same tag after trimming and lowercasing. If any target is unmarked, the whole edit fails. On a missing plain database path, a tag edit leaves the file and its parent directories absent. For a single target you can also use `--if-unchanged`.

`contrib-scout mark --file marks.json` reads a nonempty UTF-8 JSON array. To pipe the same array in, use `contrib-scout mark --stdin`. (`--file -` reads a file named `-`.) Give the targets and their details in the array. The whole batch has one writer (`--agent` or `CONTRIB_SCOUT_AGENT`) and one timestamp.

```json
[
  {"target":"owner/repo#12","status":"info","note":"Covered by https://github.com/owner/repo/pull/18","tags":["issue:has-pr"]},
  {"target":"owner/repo#14","status":"wip","keep_details":true,"if_unchanged":{"target":"owner/repo#14","status":"shortlist","note":"Test the empty list.","tags":[],"agent":"agent-7","marked_at":"2026-12-24T02:00:00Z"}},
  {"target":"owner/repo#15","status":"shortlist","if_unmarked":true}
]
```

Each entry needs `target` and `status`. The example replaces the details on #12, keeps them on #14 if its mark still matches, and marks #15 only if it still has no mark.

- Omitted notes and tags default to `""` and `[]`. To keep the target's own note and tags at write time, set `keep_details` to `true` and leave out both `note` and `tags`, even if empty. An unmarked target starts empty. The resulting mark needs a one-line note for `info` and `skip`.
- For `if_unchanged`, supply the complete mark you read from `marks` or `search`. For an unmarked target, use `"if_unmarked":true` instead. A repository mark alone leaves its issues unmarked. Without either check, the entry can replace any mark. The two boolean fields default to `false`. `null` is invalid.

An invalid entry, a repeated target (even under a different spelling) or a failed check leaves the whole batch unwritten. Errors include the entry number in `entry` (starting at 1) and the normalized `target` when known. On success, the answer lists the targets in `marked`, the writer in `agent` and the previous marks in `replaced`, in input order.

To see what would change, run `contrib-scout mark --file marks.json --dry-run` or pipe the array to `contrib-scout mark --stdin --dry-run`. Each item in `preview` shows the entry number, normalized target, `previous` mark (or `null`) and `proposed` status, note, tags and agent. Check for notes and tags you would clear. The preview reads one snapshot and leaves the marks and schema unchanged. It gives no new timestamp or mark to use for cleanup. Run again without `--dry-run` to write. The checks run again because another agent may have changed a mark.

With a plain path like `--db state.db`, the preview treats a missing file as an empty board without creating it. With a SQLite URI like `--db 'file:state.db?mode=rwc'`, the preview opens the board read-only and reports an error if the file is missing. For boards in write-ahead logging (WAL) mode, SQLite may create `-wal` and `-shm` files even when reading.

Add `--with-written` to any `mark` write to get the complete marks it committed, including `marked_at`, in `written`. There is one per target in `marked` order, even for batches over 100. Use an element as `if_unchanged` in a later batch or as shown below, or save the whole array for `unmark --file`. You cannot combine `--with-written` with `--dry-run`.

### Check a mark before replacing it

For one target, pass the complete JSON mark you read from `marks` or `search` to `mark --if-unchanged`. For example, in Bash with `jq`, save the mark before you start reviewing the issue.

```sh
before=$(contrib-scout marks owner/repo#12 | jq -ec '.marks[0]')
# After reviewing the issue, update mine only if both mark and jq succeed. Otherwise print the answer
result=$(contrib-scout mark owner/repo#12 --status wip --keep-details --if-unchanged "$before" --with-written) &&
  written=$(printf '%s\n' "$result" | jq -ec '.written[0]') &&
  mine=$written || { printf '%s\n' "$result"; false; }
```

Use `--if-unchanged -` to read the object from standard input. The check works with `--keep-details` or new details. With `--file` or `--stdin`, put the check in the entry instead.

`unmark` takes the same option for one target, so that cleaning up does not remove what someone else wrote in the meantime. Use the mark saved in `mine` from the successful write above. A separate lookup could already show another agent's mark.

```sh
# When you stop working on the issue
contrib-scout unmark owner/repo#12 --if-unchanged "$mine"
```

If the target had no mark when you read it, `contrib-scout mark owner/repo#12 --status wip --if-unmarked` writes yours only if there is still none. A mark on the repository does not count as one on its issue. The option is for one target, without `--if-unchanged`, `--file` or `--stdin`. For a repository name ending in `.git`, first check the [0.9.0 upgrade notes](#upgrading-from-090).

In PowerShell, pipe the mark in. Version 5.1 takes the quotes out of a JSON argument, and the pipes can change non-ASCII text unless both encodings are UTF-8. PowerShell 7 also turns a note that looks like a date, such as `2026-12-24T02:00:00+03:00`, into one and writes it back in another form, which is then a false conflict. `-DateKind String` prevents that from 7.5 on. PowerShell 5.1 leaves the note alone. In 7.0 to 7.4, which lack the option, the example stops with an error: update, or use 5.1 or Bash.

The example needs one shell from reading to writing. Otherwise keep `$before` in a UTF-8 file outside the checkout you work in, as the [skill](skills/contrib-scout/SKILL.md#in-powershell) does.

```powershell
[Console]::OutputEncoding = $OutputEncoding = [Text.UTF8Encoding]::new($false)
$asText = if ($PSVersionTable.PSVersion.Major -gt 5) { @{ DateKind = 'String' } } else { @{} }
$read = contrib-scout marks owner/repo#12 | ConvertFrom-Json @asText
if (!$read.marks) { throw "No mark to compare. $($read.error)" }
$before = $read.marks[0] | ConvertTo-Json -Compress
# After reviewing the issue
$before | contrib-scout mark owner/repo#12 --status wip --keep-details --if-unchanged -
```

All these checks run in the write transaction and compare every field, so even a note edited in the same second counts as a change. A match gives the usual answer. Otherwise the command changes nothing and exits 1. The JSON error includes `"code":"mark_conflict"`, the normalized `target` and `current`, the mark at the time of the check or `null` if it was removed. Only a batch has an `entry` number. Without a check, writes and removals remain unconditional. A saved-mark check on a missing plain database path returns a conflict without creating the file or its parent directories. For a missing SQLite URI, SQLite reports an open error.

### Remove a group of marks together

To withdraw a handoff only while both marks still match, save the `.marks` array when you review them. In Bash with `jq`, this replaces the saved pair only after both marks have been found and written successfully.

```sh
(
  set -o pipefail
  tmp=$(mktemp ~/agent-7-handoff.XXXXXX) || exit 1
  trap 'rm -f "$tmp"' EXIT
  contrib-scout marks owner/repo#12 owner/repo#14 | jq -e '.marks | select(length == 2)' > "$tmp" &&
    mv -f "$tmp" ~/agent-7-handoff.json
)
```

Later, if you cancel the handoff, check the targets and writers in the saved file before removing the marks.

```sh
contrib-scout unmark --file ~/agent-7-handoff.json
```

Give `unmark --file` a nonempty UTF-8 JSON array of complete marks, each with its original `target`, `status`, `note`, `tags`, `agent` and `marked_at`. Each target can appear once. Leave out positional targets and `--if-unchanged`.

Only the listed marks are removed. The answer lists them in `removed` in file order. If any mark changed or disappeared, nothing is removed. The `mark_conflict` error identifies the first mismatch by `entry` (starting at 1) and `target`, with the current mark or `null` in `current`.

### Where the marks are

By default, all marks are in one SQLite file:

- Linux: `~/.local/share/contrib-scout/state.db`
- macOS: `~/Library/Application Support/contrib-scout/state.db`
- Windows: `%APPDATA%\contrib-scout\data\state.db`

Uninstalling the program leaves it there.

## Documentation

- [Design](docs/design.md) (Chinese): why the tool is this small, and what it leaves to agents and to `gh`.
- [Roadmap](docs/roadmap.md) (Chinese): what comes next, and what will not be added. In short: no judging or pre-marking of repositories, no limits or locks on agents, nothing `gh` already does, no writing to GitHub.
- [Agent skill](skills/contrib-scout/SKILL.md): how agents should use it.
- [Releasing](docs/releasing.md).

## Development

Bugs, pull requests and security problems: see [CONTRIBUTING.md](CONTRIBUTING.md).

Run the checks in Bash or zsh (on Windows, in Git Bash). `cargo deny` comes from `cargo install --locked cargo-deny`, and 1.95 is the oldest supported Rust.

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps
cargo +1.95 check --locked --workspace --all-targets
cargo deny --locked check
node --test scripts/*.test.mjs
```

## Backward compatibility

**Database compatibility starts with boards used by contrib-scout 0.7.0.** Keep the same database path when upgrading from 0.7.x, 0.8.0 or 0.9.0. Version 0.10.0 reads and updates those marks in place. New boards still use SQLite schema 11. The CLI and JSON output also use 0.7.0 as their compatibility baseline.

An older board may contain a note with a Unicode line separator. `marks` displays the stored note. If a `--keep-details` edit reports that the note must be one line, resubmit it using `--note` with the line separator replaced by a space, and include the tags you want to keep.

### Upgrading from 0.9.0

Version 0.10.0 adds three ways to work with an existing board.

- Pipe saved issue JSON into `contrib-scout annotate issues --repo owner/repo` to refresh its marks offline.
- Use `marks --round-robin-repos` to spread a shortlist across repositories. For example, `contrib-scout marks --status shortlist --without-tag taken --round-robin-repos --limit 10` returns up to ten shortlisted marks, drawing from each repository in turn.
- [Preview a batch](#different-marks-in-one-command) with `mark --stdin --dry-run`. On the actual write, use `--with-written` to capture the committed marks for a later [conditional removal](#remove-a-group-of-marks-together). When updating a mark, combine `--keep-details` with `--add-tag` or `--remove-tag` to preserve its note and other tags.

Update the CLI and the [agent skill](#give-your-agent-the-skill) together before using these new commands and flags.

If a script passes a bare repository name ending in `.git`, check the target saved on the board before using the script again. For example, 0.9.0 stored `owner/repo.git#12` as `owner/repo#12`. The new CLI preserves the suffix in bare names. Use the new CLI to inspect both keys.

```sh
contrib-scout marks 'owner/repo#12' 'owner/repo.git#12'
```

Read the `target` in each returned mark. To keep working on the mark that 0.9.0 wrote, use its stored spelling, such as `owner/repo#12`, in scripts and handoffs. Upgrade every agent sharing the board before introducing a literal `.git` name. Older writers still strip the suffix.

When the literal target is absent and the 0.9.0 spelling already has a mark, `--if-unmarked` refuses the claim and identifies both keys. The same guard applies to `if_unmarked` in batch previews and writes. A batch that tries to create the guarded claim and write its older spelling together is rejected. Existing marks under the two keys can be inspected and updated separately.

### Upgrading from 0.6

0.7.0 kept the marks from 0.3 to 0.6. It used the existing database without migrating it or touching its cache tables, so 0.6 could still open it. A new database created by 0.7.0 held only the marks, and 0.6 refused it ("written by a newer contrib-scout"). Agents needed the [0.7.0 skill](https://github.com/freesialuo/contrib-scout/blob/v0.7.0/skills/contrib-scout/SKILL.md).

Removed commands, and what to run instead (`O/R` is the repository, `N` the issue number):

| 0.6 | 0.7 |
|---|---|
| `policy O/R` | the first command below finds the guide and the PR template; `gh api repos/O/R/contents --jq '.[].name'` lists files (AI rules, agent files) by name |
| `policy O/R --path PATH` | `gh api repos/O/R/contents/PATH -H 'Accept: application/vnd.github.raw'` |
| `policy O/R --grep WORDS` | read the file with the command above and search it yourself |
| `issues O/R` | `contrib-scout search issues --repo O/R --state open` |
| `issue O/R#N` | `gh issue view URL --json title,body,comments` |
| linked and earlier PRs of an issue | the second command below. It also lists pull requests in forks: a URL in another repository, usually a fork, fixes nothing here |
| what was said in a PR, and who closed it | `gh pr view URL --json title,body,comments,reviews`, `gh api repos/O/R/pulls/N/comments --paginate --jq '.[].body'` for comments on lines, `gh api repos/O/R/issues/N --jq '.closed_by.login'` |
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

When both versions shared a database, 0.6 still treated a `wip` written by 0.7.0 as a claim that expired after 15 minutes.

### Upgrading from 0.5 or earlier

- 0.7.0 used databases from 0.3 to 0.5 as described above.
- Since 0.5, `--note` and `--agent` must be one line without control characters, and tags are lowercased beyond ASCII (`École:x` becomes `école:x`).
- 0.2 and older were a different tool with the same name. 0.7.0 left their database (`contrib-scout.db`) untouched. If `CONTRIB_SCOUT_DB` still points at one, point it at a new file or unset it.

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
