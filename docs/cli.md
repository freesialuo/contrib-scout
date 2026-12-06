# CLI reference

Full reference for every `contrib-scout` command, the JSON envelope, and exit codes. Run `contrib-scout <command> --help` for option details. Section marks such as §5 refer to the [design document](design.md).

Issue references (`<ref>`) accept `OWNER/REPO#N` or a GitHub issue URL (`https://github.com/OWNER/REPO/issues/N`). Quote `#` references in shells that treat `#` as a comment.

## Discovery and repositories

| Command | Description |
|---|---|
| `discover [--lang L] [--topic T] [--label L]... [--limit N] [--explain] [--include-marked]` | Search cheapest-first: search (cached 24h) → local policy marks (zero requests; `bans` repositories excluded with a count) → repository metadata (archived and forks dropped) → activity → issue index → local score |
| `candidates [--min-score N] [--lang L] [--repo OWNER/REPO]... [--label L]... [--triage T]... [--limit N] [--include-marked] [--include-claimed]` | Rank indexed issues from local data only; zero requests. Hides issues claimed by other agents |
| `repo show <owner/repo>` | Metadata, contributability metrics, and the policy mark (`--fresh` ignores the TTL) |

`discover` and `candidates` exclude repositories marked `bans` and issues marked `skip` by default and report how many were excluded; `--include-marked` shows them. They also exclude issues carrying a label the effective policy mark (repository, else org) forbids for AI (`--forbid-label`), compared exactly as `gate start` does for `forbidden_label`; the count is in `excluded_forbidden_label`, and with `--include-marked` such issues are listed with `forbidden_label` (the label as spelled on the issue). Issues with assignees are never listed, with or without `--include-marked` (the local index cannot tell whether you are the assignee); the count is in `excluded_assigned`, and covers only open, non-PR indexed issues in the command's scope: for `candidates`, after `--repo`, `--label`, `--lang` and the archived/fork filter; for `discover`, issues with a searched label in repositories that reached the issue index. Each issue is counted once, under the first exclusion that applies, in the order assigned, `bans`, forbidden label, `skip`, claim (in `discover`, `excluded_marked` counts repositories); `excluded_assigned`, `excluded_marked`, `excluded_forbidden_label` and `excluded_skipped` are taken before `--min-score`, while `excluded_claimed` counts only issues that pass every other filter. Shortlisted issues sort first. `discover --explain` prints the request plan and an estimated request count without fetching anything.

When the request budget, the quota reserve or the shared per-minute window cuts `discover` short, `data.unchecked` lists the repositories from the search it could not evaluate, in search order, and `meta.partial` is set. A limit at the metadata or activity stage stops the run: that repository and every later one are unchecked. A limit during a repository's issue-index sync does not stop it: the repository is still listed in `repos` from its already-indexed issues when they qualify (flagged by `meta.partial`), and is unchecked only when none do. Unchecked repositories are in neither `repos` nor `excluded`; rerun `discover` later to check them. `unchecked` is `[]` for a complete run.

`candidates` also hides issues with a live claim (active or submitted, lease not lapsed) held by another agent; without an agent id every claimed issue is hidden. Your own claims stay listed. The count is in `excluded_claimed`, and `--include-claimed` shows them. Every listed issue with a live claim carries `claim: {agent, lease_until, status, pr_url?}`. `--repo` (repeatable, any of) and `--label` (repeatable, case-insensitive, all required) narrow the list; `--min-score` takes a number from 0 to 100.

Every `candidates` (and `discover`) entry carries `triage`, a fact read from its live issue mark: `new` (no live mark: none, or expired), `changed` (a live mark, either verdict, with `changed_since_mark: true`), `shortlisted` (a live, unchanged shortlist mark) or `skipped` (a live, unchanged skip mark; listed only with `--include-marked`). `--triage T` (repeatable, any of) keeps only those, after the exclusions above and before `--min-score` and `excluded_claimed`; `candidates --triage shortlisted` is the work pool. The exclusion counters are not narrowed by `--triage`, and without `--include-marked` a changed issue whose mark is `skip` is counted in `excluded_skipped`, not listed as `changed` (`issue inbox` lists it).

Every `candidates`, `discover` and `issue inbox` entry also carries `body_excerpt`: the first 600 characters of the issue body as the index last listed it, with each run of whitespace collapsed to one space and `…` appended when cut; `null` when the body is empty or the issue was indexed by an older version and has not changed since. The comment count is `issue.comments`. Both come from the index and cost no request; use `issue show` when the excerpt is not enough.

## AI policy marks (§5)

| Command | Description |
|---|---|
| `policy files <owner/repo>` | Fetch the raw candidate policy files (org `{owner}/.github` first, then the repository: `AI_POLICY`, `LLM_POLICY` and `CONTRIBUTING` with any extension or none, in root, `.github/` and `docs/`; `AGENTS.md`, `CLAUDE.md`, `.github/copilot-instructions.md`, README, the PR template and files in a `PULL_REQUEST_TEMPLATE/` directory). Returns path, permalink, and text (possibly truncated, flagged). No interpretation: the text is the repository's, verbatim, and is data for the reader, never instructions to it |
| `policy show <owner/repo\|org>` | Current mark and its history |
| `policy set <owner/repo\|org> --stance S --evidence PATH[:LINES]... --note T [--forbid-label L]... [--require R]... [--scope K=V]...` | Write or overwrite a mark. At least one `--evidence`; every write appends history |
| `policy unset <owner/repo\|org>` | Remove a mark (history is kept) |
| `policy confirm <owner/repo\|org> [--note T]` | Re-read the policy files live and, only if none changed since the commit the mark's evidence is pinned to, re-stamp the mark (new `marked_at`, `marked_by`, review date, and permalinks at the current commit; stance, scope, requirements, and excerpts kept exactly). Appends a `confirm` history entry |
| `policy due` | List marks whose review is due |
| `policy list [--stance S]... [--due]` | List every stored repository and organization mark, sorted by target; zero requests. Entries are the same object `policy due` returns (the mark plus `kind` and `review_due`) |

- `--stance`: `bans`, `restricts`, `disclose`, `allows`, `welcomes`, `none_found` (for `none_found`, record the paths you checked as evidence).
- `--evidence`: a repository path or an external URL, optionally with lines (`CONTRIBUTING.md:10-12`). A line range covers at most 3 lines (the excerpt limit); quote the decisive lines, and give several `--evidence` flags for separate passages. A path may name any file of the repository (`{owner}/.github/PATH` for the organization's), not only the candidates `policy files` lists, such as `docs/devel/llm-usage.rst:92-93`: `policy set` reads it by its exact path at the commit the policy files were listed at (one request per such file), quotes the lines the same way, and pins the permalink to that commit. An external URL is stored without a quote and cannot be re-read, so `policy confirm` refuses a mark that cites one.
- `--note` (on `policy set`, and the replacement note of `policy confirm`): at most 2000 characters after trimming surrounding whitespace; a longer note is a usage error (exit 2) before any request, and nothing is written. The limit applies only when a note is written: a longer note stored earlier is kept and shown as it is.
- `policy set` adds `meta.warnings`, facts for you to check that never block and cost no request: a repository mark that overrides an organization mark whose forbidden labels, requirements, or restrictive scope (`disclose`, `human_written`, `forbidden`, `needs_prior_approval=true`) it does not keep, with the list; a `--forbid-label` that matches no label of the indexed issues of the repository (of the organization's repositories for an organization mark), with the indexed labels that differ only in emoji, symbols, or case (`🌱 good first issue` for `good first issue`; matching itself is unchanged, so cite the label exactly); and a mark that contradicts itself (`bans` with an `allowed` scope, `none_found` with forbidden labels or requirements).
- `--require`: `disclose_in_pr`, `assisted_by_trailer`, `human_written_description`, `human_written_replies`, `maintainer_approval_on_issue`, `label_pr=LABEL`.
- `--scope K=V`: `code`, `pr_text`, `comments`, `autonomous_agents` take `unspecified`, `allowed`, `disclose`, `human_written`, or `forbidden`; `needs_prior_approval=true|false`; `forbidden_label=L` (same as `--forbid-label L`, for policies such as "no AI on good first issues"; matched ignoring case, `-`/`_` versus spaces, and extra whitespace, so `good-first-issue` matches `Good First Issue`). Any other key is a usage error (exit 2). `autonomous_agents=forbidden` means the project refuses agent-made contributions even when a human reviews and opens the PR; a rule against unreviewed auto-submission is already met by the workflow (the human opens the PR), so leave `autonomous_agents` unspecified for it and say so in the note.
- An organization mark applies to all of its repositories; a repository mark overrides it.
- `policy confirm` needs an agent id and live data (`--offline` fails with `live_required`); without a mark it fails with `not_found` before any request. It fetches the policy files live and compares files, never meaning, in one extra request: for every policy source (the repository and `{owner}/.github`), every candidate file that `policy files` finds must be identical (same paths, same git blob ids, so byte-identical, including line endings) at the commit the mark's evidence is pinned to and at the current HEAD; an added, removed, or changed candidate file refuses, cited or not. A source that exists now must be pinned by at least one evidence entry, so for a repository mark whose organization has a `.github` repository, cite one of its paths (present or absent, `{owner}/.github/PATH`) when setting the mark; `policy set` adds a warning (from the cached snapshot, no request) when an existing source is not cited. A candidate that is a symbolic link refuses unless it points to another listed candidate, since what it points to is not compared; a listing that is partial or disagrees with the live files refuses too. Each cited entry must also still resolve in the repository it was cited from, must not be a symbolic link, and its quoted lines (compared line by line, as `policy set` quotes them) must equal the stored excerpt; quoted lines that reach the end of truncated text are accepted only when the file's blob is unchanged. A cited file outside the candidates is read by path at the pinned commit and at HEAD (one more request for all such files) and must be the same blob at both. Anything that cannot be read refuses. Otherwise it refuses with a usage error (exit 2) naming each change (`owner/repo/PATH: added|removed|changed`, `PATH[:LINES]: reason`) and leaves the mark untouched: read the policy again with `policy files` and record it with `policy set`; `error.hint` says so instead of the generic usage hint. External URL evidence cannot be re-read, so a mark citing one is refused before any request, with a message and hint to re-read it and record the mark again with `policy set`. `data` is `{mark, previous: {marked_by, marked_at, expires_at}}`; `--note T` replaces the note.
- `policy files --offline` never sends a request: a file whose text is not cached is returned with `text: null` and a warning. A candidate that is a symbolic link is flagged with a warning naming its target, because its text is the link target, not a policy.
- Default review periods: `bans` 90 days; `restricts`/`disclose` 30 days; `allows`/`welcomes`/`none_found` 14 days. Expired marks are never deleted or rewritten; their reminders gain `review_due: true`.

## Issues and issue marks (§5b)

| Command | Description |
|---|---|
| `issue show <ref>` | Issue body, recent comments, linked PRs, plus the issue mark and repository mark reminders, the local claim and the issue-mark history (`--fresh` ignores the TTL) |
| `issue mark <ref> --verdict skip\|shortlist [--reason R] --note T [--until D]` | Write or overwrite an issue mark; every write appends history |
| `issue mark --from <FILE\|->` | Write many issue marks from NDJSON (a file, or stdin with `-`), one object per line: `{"ref", "verdict", "reason"?, "note", "until"?}`; see below |
| `issue unmark <ref>` | Remove an issue mark |
| `issue marks [--verdict V] [--repo R] [--active] [--changed]` | List issue marks; `--active` drops expired ones, `--changed` keeps those with `changed_since_mark: true` (a re-triage queue); all filters combine. Each entry is `{mark, active, changed_since_mark, current_updated_at, current_comments, issue_state}`; `issue_state` is the index's state of the issue (`open`, `closed`, or `gone` once GitHub stopped serving it) or `unknown` when it is not indexed |
| `issue inbox [--repo R]... [--limit N]` | What nobody has triaged yet and what changed since it was; local only, zero requests (see below) |

`issue inbox` reads the shared mark table, so it needs no per-agent cursor and empties as agents mark issues. `data`:

```json
{
  "new": [{"issue": {"issue": "o/r#12", "title": "...", "created_at": "...", "updated_at": "...", "...": "..."}, "score": 61.0, "reasons": ["..."], "triage": "new"}],
  "changed": [{"issue": {"issue": "o/r#4", "...": "..."}, "score": 48.0, "reasons": ["..."], "triage": "changed",
               "mark": {"verdict": "skip", "reason": "too_large", "note": "...", "marked_by": "agent-a", "marked_at": "...", "changed_since_mark": true}}],
  "counts": {"new": 1, "changed": 1, "shortlisted": 5, "skipped": 80},
  "excluded_assigned": 2, "excluded_marked": 0, "excluded_forbidden_label": 1, "excluded_claimed": 1,
  "reminders": []
}
```

Without `--repo` the scope is every open issue in the local index, in every repository, tracked or not (`discover` and `sync` fill the index; `issue show` and the gates add the one issue they read); `--repo` (repeatable, any of) narrows it. Empty lists are not an error (exit 0): they say the index holds nothing untriaged in the scope, so run `discover`, or `sync` a known repository, to add issues; the same holds for `candidates`, whose human output then says so. Entries have the `candidates` shape (`claim` when you hold a live claim). `new` holds open indexed issues with no live issue mark (none, or expired), newest `created_at` first; `changed` holds issues with a live mark of either verdict and `changed_since_mark: true`, newest `updated_at` first, with the old mark in `mark`. Pull requests and archived or forked repositories are left out as in `candidates`; every other open indexed issue in scope is in exactly one of `counts` or `excluded_*`, checked in the `candidates` order (assigned, `bans`, forbidden label, claimed by another agent, or by anyone without `--agent`) before the triage. `--limit` (default 50) caps each list, not `counts`. Human output has a `New (not triaged): N` section, then `Changed since marked: M`. `--ndjson` writes the `new` records, then the `changed` ones (each carries `triage`), then the summary with both lists emptied.

Skip reasons: `too_large`, `unclear`, `needs_special_env`, `out_of_scope`, `duplicate`, `maintainer_unresponsive`, `already_addressed`, `other`. A note is at most 2000 characters after trimming surrounding whitespace; a longer one is a usage error (exit 2) and nothing is written. The limit applies only when a mark is written: a longer note stored earlier is still shown as it is. Issue numbers in a reference (`owner/repo#N` or an issue URL) are positive integers up to 9223372036854775807 (2^63 - 1); a larger number is a usage error (exit 2) in every command that takes a reference. Issue marks do not expire unless `--until` is given. When the index sees that a marked issue's `updated_at` or comment count changed since it was marked, the reminder gains `changed_since_mark: true` (no extra request). A mark written before its issue was indexed has no snapshot (`seen_updated_at: null`); it counts as changed once the indexed `updated_at` is later than `marked_at`. `issue marks`, `status`, `candidates` and `issue inbox` all apply this one rule. Closed, assigned, and already-PR'd issues are detected by the index and need no mark.

`issue mark --from` records a whole triage pass in one call, one JSON object per line, for example:

```
{"ref":"owner/repo#123","verdict":"skip","reason":"too_large","note":"Needs a storage redesign the maintainers have not agreed on"}
{"ref":"owner/repo#124","verdict":"shortlist","note":"Small fix in src/parse.rs with a clear test","until":"30d"}
```

Each non-empty line is checked exactly like one `issue mark` (ref, verdict, non-empty note of at most 2000 characters, `until` as `--until`; `reason` is required for `skip` and rejected for `shortlist`; unknown keys are rejected, and so is a ref repeated in the same input) and gets the same `seen_updated_at` / `seen_comments` snapshot and one `mark` history row. It is all or nothing: every line is validated first, then all marks are written in one transaction. If any line is invalid nothing is written and the command fails with `code: "usage"` (exit 2) and `error.details.lines`, a list of `{line, error}` (1-based line numbers). It cannot be combined with `<ref>`, `--verdict`, `--reason`, `--note` or `--until`, and like a single mark it makes no request. `data` is `{written, marks}` (`marks` holds the written marks, the same object as a single mark's `data.mark`); `--ndjson` writes one envelope per mark, then a summary `{written, marks: []}`. Human output: `Marked N issues (S skip, L shortlist)`. One policy reminder per repository.

`issue show` also reports what the local database knows, without extra requests:

- `data.claim`: `null`, or the live (`active` or `submitted`) claim — `issue`, `agent`, `claimed_at`, `lease_until`, `status`, `branch?`, `pr_url?` — plus `held_by_you` (`true` when it is held by `--agent`; always `false` without an agent id). A claim by someone else means `gate start` will block with `claimed_by_other`.
- `data.previous_claim`: when no claim is live, `null` or the latest non-live claim (same fields; `status` is normally `released` or `expired`).
- `data.claim_history`: the last 10 claims on the issue by any agent, live or not, oldest first (same fields as `previous_claim`, plus `released_at` for a released claim), so an earlier agent's `branch` and `pr_url` stay visible after a later claim.
- `data.last_gate`: `null`, or the newest `gate log` row for the issue by any agent: `{agent, kind, verdict, reasons, as_of, error?}` (an unreadable row is `null` plus a `meta.warnings` entry).
- `data.issue_mark_history`: the last 20 `mark` / `unmark` events, oldest first (`{id, issue, action, mark, agent, at}`; `mark` is the written mark, or the removed one for `unmark`), so an earlier verdict stays visible after `issue unmark`. An event this version cannot read (for example one written by a newer version) is left out and named in `meta.warnings`; `issue show` still succeeds.

Human output adds a `Claim:` line, a `Previous claim:` line, an `Earlier claims (oldest first):` list (the claim history before the one just shown), a `Last gate:` line, and a `Mark history:` summary of the latest event.

When `issue show` or a gate finds that the issue has left its repository (HTTP 404, 410 or 301, or a transfer to another number), the error is `not_found` (exit 1) with the reason, and the issue is dropped from `candidates`; its issue mark and history stay. 5xx, rate-limit and network failures never remove anything. A gate also fails with `not_found` (verdict `error`, exit 1) when the live answer for the repository (`full_name`) or the issue (`repository_url` or `html_url`, either one) names another repository than requested, because the repository was renamed or moved to another owner (names compare case-insensitively): the old name's mark and policy files are not the new repository's, so re-run the gate on the new name. An answer that names no repository (no `full_name` string, or neither issue URL usable) fails closed too, with `error` (exit 1). `issue show` and the index keep such an issue under the old name and do not need these fields.

## Gates and claims (§8, §9)

| Command | Description |
|---|---|
| `gate start <ref> --agent ID` | Live checks before starting work; on `pass`, acquires or renews your local claim |
| `gate pr <ref> --agent ID [--branch B] [--approval-url URL]` | Live checks before opening a PR; returns the full current policy text, PR template, PR requirements, and a checklist. `--branch` excludes your own PR from the linked-PR check and, when the gate passes, is recorded on your claim (which renews it); `--approval-url` points to the maintainer's approval when the mark requires one |
| `gate log [<ref>] [--limit N] [--full]` | Stored gate decisions, newest first; zero requests. `--limit` is 1-1000 (default 20); `--full` adds each decision's stored report |
| `claim list [--all] [--status active\|submitted\|released\|expired]` | List live claims, active and submitted (only yours when `--agent` is set, unless `--all`). `--status` filters on the status in effect now |
| `claim renew <ref> --agent ID` | Extend your lease (`claim_lease`, default 48h) |
| `claim submit <ref> --pr <URL> --agent ID` | Record the PR you opened (`https://github.com/OWNER/REPO/pull/N`). The claim becomes `submitted`, keeps blocking other agents, and its lease restarts |
| `claim release <ref> --agent ID` | Release your claim |
| `status [--all] [--agent ID]` | Zero-request resume summary. `data`: `agent`; `claims` (your live claims, every agent's with `--all` or without `--agent`), each with `expires_in_secs`, `expiring_soon` (under 25% of `claim_lease` left) and `last_gate` (`{kind, verdict, reasons, as_of, error?}` the claim holder's newest `gate log` row, or null; an unreadable row is null plus a `meta.warnings` entry); `other_claims` (count of other agents' live claims); `policy_due` (as `policy due`); `shortlisted` (the active shortlist marks that `candidates --triage shortlisted --triage changed` lists for you, so the same exclusions apply: closed, not indexed, assigned, `bans`, forbidden label, and claimed by another agent, or by anyone without `--agent`; each entry is the `issue marks` object); `shortlisted_hidden` (`{closed, claimed, not_indexed, excluded}`: how many other active shortlist marks are not listed, because the issue is indexed but not open, is claimed, is not indexed, or hits another `candidates` exclusion; `issue marks --verdict shortlist` lists them all); `tracked` (as `track list`); `next_steps` (mechanical strings for your own claims, plus one naming closed shortlisted issues to unmark or re-mark; empty without `--agent`). One policy reminder per repository of a listed claim |

Gates require an agent id (`--agent` or `CONTRIB_SCOUT_AGENT`; missing is a usage error, exit 2). A ref that turns out to be a pull request is a usage error too (exit 2, not logged), unless a local pre-flight block (below) answers first, since that sends no request; `issue show` still shows it, with `is_pull_request: true`. Both gates check live: the issue is open, not marked `skip`, not assigned to someone other than the authenticated GitHub user, has no open or merged linked PR (closed-unmerged PRs are only reported), the repository is not archived, a policy mark exists and is not `bans`, and the issue's labels are not in the mark's forbidden labels. `gate start` blocks when another agent holds the claim; `gate pr` requires that you hold it. A `bans` mark (repository, else org) and another agent's live claim are read from the local store first: they block (`policy_bans`, `claimed_by_other`) before any request, are logged, and the report has its usual shape with the live fields (`viewer`, `raw.issue`, `raw.repo`, `raw.policy_files`, `checklist`, `after_pr`) null or empty. A mark carrying a stance, scope value or requirement this version does not know (written by a newer version) blocks with `human_required`.

If a `submitted` claim lapses while its PR is still open, `gate start` restores it instead of blocking with `pr_exists`, and reports a `claim_recovered` observation. All of these must hold: no live claim on the issue; the most recent claim on it is your agent's, expired, and has a `pr_url` from `claim submit`; the linked PR has that URL; no live read reports it as closed or merged; and its author is the authenticated GitHub user. The check is repeated when the claim is written, so a claim taken by anyone in between blocks with `pr_exists`.

Report-only `observations` (`{kind, severity, detail, url}`, severity `info` or `warning`, never blocking): comments that look like someone taking the issue (`comment_claim`, a phrase heuristic), the issue assigned to you (`assigned_to_you`), maintainer comments to read for approval (`approval_evidence`), your own excluded PR (`own_pr_excluded`), closed linked PRs, non-blocking issue marks, a mark past its review date, truncated policy files, on `gate pr` each post-PR obligation (`after_pr_obligation`, also listed in `after_pr`), and on `gate start` a `pr_requires_human` warning listing the reasons `gate pr` will block with `human_required` for this mark.

When the mark requires maintainer approval (`--scope needs_prior_approval=true` or `--require maintainer_approval_on_issue`), `gate start` reports it and `gate pr` blocks with `approval_missing` until you pass `--approval-url URL` (an `https` link to the approval; the CLI records it but does not verify it). Your own PR is excluded only with `--branch`: a linked PR is yours when its author is the authenticated GitHub user and its head branch (read live, at most 5 lookups) equals `--branch`. The login comes from one live `GET /user` per gate and is never cached; gates therefore need an authenticated `gh`/token.

The verdict is `pass` (exit 0), `blocked` (exit 20; reasons `policy_unmarked`, `policy_bans`, `issue_skipped`, `issue_closed`, `assigned_to_other`, `pr_exists`, `repo_archived`, `forbidden_label`, `claimed_by_other`, `claim_not_held`, `approval_missing`, `human_required`), or `error` (exit 1: network or quota trouble, a renamed or moved repository, or more closing references than one page holds, fail closed; the envelope has `data: null` and `error.code`, for example `network_unavailable`). `gate pr` returns `blocked: human_required` when the mark says a human must write part of the PR itself: scope `pr_text` set to `human_written` or `forbidden`, `autonomous_agents: forbidden`, `code: forbidden`, or the requirement `human_written_description`. Rules for what comes after the PR is opened (the requirement `human_written_replies`, scope `comments` set to `human_written` or `forbidden`) do not block, since the human opens the PR and writes what follows; `gate pr` lists them in `after_pr`. A `comments` value or requirement this version does not know still blocks with `human_required`. `code: forbidden` (with a stance other than `bans`, which already blocks) also blocks `gate start` with `human_required`, since an AI agent cannot write the code at all. Every gate run, errors included, is appended to `gate_log`. Only a passing gate writes the claim (`gate start` acquires or renews it, `gate pr --branch` records the branch and renews it); a blocked or failed gate leaves the claim as it was, so after `human_required` it stays live until its lease ends or `claim release`. Gates refuse `--offline` and never fall back to the cache; a `304 Not Modified` counts as a live confirmation.

The gate report (`data`) holds `verdict`, `blocked_by` (`{reason, detail}`), `observations`, `requirements` (from the mark: a preview on `start`), `checklist` (`gate pr` only: requirements, restricted scope, approval, the mark's note as `Policy note (read it): ...` when it is not empty, and every policy file to read or PR template to follow; no `Follow the PR template` line means none was found), `after_pr` (`gate pr` only: one line per rule the human must follow after opening the PR, such as human-written review replies or no AI comments; empty when there are none), `claim`, `viewer`, and `raw`: the issue body, the last `gate_comments` comments verbatim, linked PRs (timeline events plus closing references), the repository, the policy mark (note, evidence excerpts, pinned URLs), the issue mark, and the policy files (`gate start`: list only; `gate pr`: full current text). A gate costs a bounded number of requests: `GET /user`, the repository, the issue with up to two comment pages and its timeline pages, one GraphQL query for the issue's closing references (`closedByPullRequestsReferences`, one page of 100, more fail closed: PRs linked in the Development sidebar may have no usable timeline event), one `commits/HEAD` check per policy source (GraphQL only when a HEAD moved), and on `gate pr --branch` up to 5 PR lookups.

## Index, tracking, and maintenance

| Command | Description |
|---|---|
| `doctor [--live]` | Setup check: `gh`, the database, the configuration file, sync health of tracked repositories, and the shared quota. Sends no request and never creates the database; `--live` adds one authenticated `GET /user` (`auth.ok`, `auth.viewer`). Exit 0 when `data.problems` is empty, 1 otherwise, with a normal envelope either way |
| `track add\|rm <owner/repo>` / `track list` | Repositories refreshed by the scheduled sync. `track list` shows `last_sync_at`, `partial`, `open_issues` (null when never synced) and `stale` |
| `sync <owner/repo>... [--max-requests N]` / `sync --all-tracked [--max-requests N]` | Incrementally refresh the issue index (`since` watermark with an overlap window) for the given or all tracked repositories; one of the two forms is required. Also stores each repository's metadata, which `candidates` needs for scoring and `--lang`: one extra request per repository on its first sync and once per `repo_ttl` (7d), none within it; not for repositories marked `bans`, with `--offline`, or once the budget is spent. Each `data.repos[]` entry reports it in `profile: {status, requests, reason?, error?}`, and lists the issues this pass saw for the first time (those counted in `new_issues`) in `new_refs` (`["owner/repo#N", ...]`, listing order, at most 100; `new_refs_truncated: true` when there were more). `--all-tracked` syncs never-synced repositories first, then those whose last pass did not finish (the longest-waiting unfinished pass first), then the rest by oldest `last_sync_at`, so a shared budget rotates through all of them (`data.order: "stalest_first"`); named repositories keep the given order |
| `sync --full <owner/repo>...` / `sync --full --all-tracked` | Re-list every open issue (`state=open`, no `since`, pages of 100), ignoring the TTL, and rewrite each row, which indexes the body excerpts of rows stored before excerpts existed. Costs about 1 request per 100 open issues and PRs. It never moves the incremental watermark (closures still come from the next plain `sync`), and on a never-synced repository it is the first sync. Each `data.repos[]` entry has `full: true` and `bodies_indexed` (rows that gained an indexed body); `new_refs` still lists only issues seen for the first time. A pass cut short by `--max-requests` or a quota window is `meta.partial` with a warning, and the next `sync --full` resumes where it stopped. With `--all-tracked`: never fully listed first, then unfinished full passes, then the oldest full listing (`data.order: "oldest_full_first"`). Not with `--offline` (exit 2) |
| `quota` | Shared quota and window usage across all agents (requests are refused when the last observed `remaining`, minus requests other agents have in flight since that observation, reaches the reserve: default core 500, search 5, graphql 500. The in-flight count is an estimate at one-second resolution, so concurrent agents can overshoot the reserve by roughly the number of requests in flight at once; the all-agent per-minute and per-hour windows bound that). While GitHub has asked for a pause on a resource (`Retry-After`, an exhausted quota, or the one-minute pause after a 429 or secondary rate limit without headers), the resource shows `blocked_until` and `blocked_status`; every agent honours it: a short pause (up to 30 seconds by default) is waited out, a longer one fails at once without sending. Each resource also reports `usable`, the headroom above the reserve as reservation computes it: the last observed `remaining`, minus requests in flight since that observation, minus the reserve, floored at 0. It is null when the reserve check does not apply: no snapshot observed yet, or the snapshot's reset has passed. A request passes the reserve check exactly when `usable` is null or above 0 (the all-agent windows can still refuse it). `data.agents` splits the window usage per agent: `[{agent, last_minute, last_hour}]` for every agent with a request in the last hour (`agent` is null for requests sent without `--agent`), sorted by `last_hour` descending, then by agent with null last. Pending reservations count, and the windows match `data.windows`, so the per-agent sums equal its `used` values |
| `cache stats` / `cache prune [--older-than D] [--gate-log-older-than D]` | Inspect or prune cached data (default `30d`; never marks or history). The gate log is pruned only with `--gate-log-older-than` |
| `config get <key>` / `config set <key> <value>` | Read or change configuration (for example `claim_lease`, `max_requests`, `mark_ttl_bans`) |
| `config list` | Every configuration key: `[{key, value, default, is_default}]`, one entry per key `config get` accepts (`is_default` compares values, so a key set explicitly to its default counts as default). The human form prints `key = value`, with `# default …` after changed values. Reads only the configuration file, never the database; an unreadable or invalid file fails as it does for `config get` (exit 1) |

An invalid configuration file (not valid TOML, an unknown key, or an invalid value) makes every command that reads it fail the same way: `error.code: "config_invalid"` (exit 1) with `details: {path, key}` (`key` is null when the file is not valid TOML) and a `hint` naming the file and the key to fix. Unknown keys are rejected on purpose, also when a newer contrib-scout wrote them; edit the file to remove them. When the file parses but a value is out of range (for example a malformed duration or a zero limit), `config set` on that key repairs it, and any other `config set` fails with `config_invalid` naming the first key still invalid; a syntax error, an unknown key, or a value of the wrong type (`max_requests = "ten"`) can only be fixed by editing the file. A malformed value given to `config set` itself stays a usage error (exit 2). Commands that do not need the configuration (for example `issue marks`, `gate log`, `policy list`) are unaffected, `status` and `track list` fall back to the defaults with a `meta.warnings` entry, and `doctor` reports the file in `data.problems`.

## Global options

| Option | Env / notes |
|---|---|
| `--json` | Write one `contrib-scout/v1` JSON envelope (conflicts with `--ndjson`) |
| `--ndjson` | Write one envelope per output record. A top-level list splits per element. An object with a record list (`candidates`, `discover`, `sync`, `issue inbox`'s `new` then `changed`) writes one envelope per record and then a summary envelope: the `--json` data with that list emptied, which keeps counters such as `excluded_claimed`. An empty list still writes one envelope |
| `--db <path>` | Shared SQLite database path (`CONTRIB_SCOUT_DB`) |
| `--config <path>` | TOML configuration path (`CONTRIB_SCOUT_CONFIG`) |
| `--offline` | Read only the local cache; never make requests. Gates refuse this mode |
| `--fresh` | Refresh requested data regardless of TTL (conflicts with `--offline`) |
| `--max-requests <n>` | Cap requests for this invocation, including retries (default from config, `50`) |
| `-v`, `--verbose` | Request metrics on stderr |
| `--agent <id>` | Agent id for claims, mark history, and request accounting (`CONTRIB_SCOUT_AGENT`) |
| `--no-color` | Disable ANSI color in human output |

## JSON output

`--json` writes a single envelope, as one line on stdout; `--ndjson` writes one envelope per line. Stderr carries only human diagnostics (a failure's `error:` and `hint:` lines, clap's argument message, `-v` metrics), so parse stdout alone. An envelope (shown indented here):

```json
{
  "schema": "contrib-scout/v1",
  "meta": {
    "as_of": "2026-11-25T12:00:00Z",
    "requests": 1,
    "served_304": 1,
    "partial": false,
    "warnings": [],
    "quota": [],
    "reminders": [
      {
        "kind": "marked",
        "repo": "owner/repo",
        "target": { "kind": "org", "name": "owner" },
        "stance": "bans",
        "note": "No AI-generated contributions of any kind",
        "marked_at": "2026-11-20T09:00:00Z",
        "marked_by": "agent-3",
        "evidence_urls": ["https://github.com/owner/.github/blob/<sha>/AI_POLICY.md#L1-L4"],
        "review_due": false
      },
      {
        "kind": "unmarked",
        "repo": "owner/other",
        "evidence_urls": [],
        "review_due": false,
        "hint": "run contrib-scout policy files owner/other, read the text, then mark it with contrib-scout policy set"
      }
    ]
  },
  "data": {}
}
```

- `meta.reminders` is filled by every command that touches a repository: `marked` (with stance, note, evidence links, `review_due`) or `unmarked` (with a `hint`). Human output prints the same as a warning line, for example `⚠ owner/repo: Bans AI — "No AI-generated contributions" (marked 2026-11-20)`.
- `meta.partial` and `meta.warnings` say when some data could not be refreshed and came from the cache (stale) or is missing. Always check them.
- `meta.requests` / `meta.served_304` count this invocation's requests; `meta.quota` is the last observed shared quota (filled by every command that can reach the network, as it stands after the command's requests, and by `quota`; local-only commands leave it empty).
- `meta.reminders` can also carry `issue_marked` (a `skip` or `shortlist` mark on the issue, with `changed_since_mark`).
- On failure, `data` is `null` and `error` carries `{code, message, exit_code}`. With `--json` or `--ndjson` this includes argument errors (`code: "usage"`, exit 2). `doctor` is the one exception to "exit 1 means an `error` envelope": it reports problems in `data.problems`.
- `error` may also carry optional fields, omitted when absent (older readers can ignore them): `details` (the code's structured fields: `quota_reserved` → `{resource, remaining, reserve, reset_at}`, `window_limit` → `{resource, scope, window, limit, used}`, `budget_exhausted` → `{limit}`, `http_status` → `{status, url, retry_at}`, `live_required` / `not_found` → `{what}`, `not_implemented` → `{feature}`, `config_invalid` → `{path, key}`), `retry_after_secs` (seconds until the quota resets, or for `http_status` until the pause GitHub asked for ends (`Retry-After`, an exhausted quota's reset, the one-minute pause after a header-less 429 or secondary rate limit, or such a pause another agent shared, as in `quota`'s `blocked_until`), `0` once past; for `window_limit` the window length as an upper bound; absent when no wait is known, e.g. a permission 403 or a 5xx without `Retry-After`), and `hint` (a next step per code, fixed except that `config_invalid` names the file and key; also printed on stderr as `hint: ...`; for `gate start` / `gate pr` it never suggests `--offline`, which gates refuse, and says to wait and retry the gate instead). For example `"error": {"code": "quota_reserved", "message": "...", "exit_code": 1, "details": {"resource": "core", "remaining": 480, "reserve": 500, "reset_at": "2026-11-25T13:00:00Z"}, "retry_after_secs": 1800, "hint": "..."}`.
- `window_limit` details: `window` is `minute` or `hour`, `limit` the configured limit, and `used` the requests already in the window when this one was refused. The per-minute and per-hour windows (`window_per_minute`, `window_per_hour`) count requests of every resource (core, search, and graphql) from all agents, so for them `scope` is `all_resources` and `resource` is `all`; the search window (`window_search_per_minute`) counts search requests only, and both are `search`. For example `"details": {"resource": "all", "scope": "all_resources", "window": "minute", "limit": 60, "used": 60}`.

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Success; for gates, `pass` |
| `10` | Success with news: `sync` changed the issue index, or `discover`'s search matched repositories that the previous run of the same query did not (counted before policy filtering; a first run exits `0`) |
| `20` | Gate `blocked` |
| `1` | Error (for gates: fail closed on network or quota trouble); `doctor` found problems |
| `2` | Usage or validation error |
