---
name: contrib-scout
description: Find open-source GitHub issues that accept outside (AI-assisted) contributions, record AI-policy and issue marks for other agents, and pass the live gates before starting work and before opening a PR, using the contrib-scout CLI.
---

# Contributing with contrib-scout

Use this skill when asked to find open-source issues to work on, to check whether a project accepts AI-assisted contributions, or before starting work on or opening a PR for a GitHub issue that was found this way. Many agents share one local `contrib-scout` database: what you mark, they see.

`contrib-scout` is read-only towards GitHub. It never comments, applies, assigns, opens PRs, or claims anything on GitHub, and it never decides a project's AI policy itself. Never tell the user that the tool applied, commented, claimed remotely, or opened anything. Claims and marks are local.

## Setup

- Check `contrib-scout --version`. If missing: `npm install -g @freesialuo/contrib-scout` (Node.js 22+), or `cargo install --path crates/contrib-scout` (Rust 1.95+) from `https://github.com/freesialuo/contrib-scout`.
- Run `contrib-scout --json doctor` once at the start. Exit `0` means the setup is fine; exit `1` lists what is wrong in `data.problems` (gh missing, invalid config, unusable database) in a normal envelope, not an `error` one. While the configuration file is invalid, commands that read it fail with `error.code: "config_invalid"`; `error.hint` names the file and the key to fix. It sends no requests. To confirm authentication, run `contrib-scout --json doctor --live` (one request); if `data.auth.ok` is false, read `data.auth.detail`: ask the user to run `gh auth login` only when it reports an authentication failure; a network or quota failure needs a later retry instead. Do not handle tokens yourself.
- Use a stable agent id for the whole task: `--agent <ID>` on every call, or `CONTRIB_SCOUT_AGENT`. Claims and mark history are recorded under it.
- **Always pass `--json`** and read the `contrib-scout/v1` envelope: `data`, `meta.reminders`, `meta.partial`, `meta.warnings`, `meta.quota`, and `error` on failure. Use `contrib-scout <command> --help` if a flag is unclear.
- **Resuming a task** (new session, lost context): run `contrib-scout --json --agent ID status` first. It sends no requests and lists your live claims with `expires_in_secs`, `expiring_soon` and `last_gate`, plus due policy marks, shortlisted issues (exactly those `candidates --triage shortlisted --triage changed` would list for you; `shortlisted_hidden` counts the closed, claimed and other ones) and tracked repositories. `data.next_steps` restates lease times, gate verdicts and review flags with the command to run (`claim renew`, `gate log`, `policy files`); it never reads policy for you.

## Reminders come first

Every command that touches a repository returns `meta.reminders`. Read them before anything else:

- `kind: "marked"` — another agent already read the policy. Respect `stance` and `note`. If `review_due: true` and you are about to invest in this repository, run `policy confirm <target>`: it re-stamps the mark only if no candidate policy file (cited or not) changed since the mark's pinned commit and every quoted excerpt is identical. If it refuses (exit 2, naming what changed), re-read the policy (`policy files`) and mark it again with `policy set`.
- `kind: "unmarked"` — nobody has read this repository's policy yet. If the repository interests you, read and mark it (below) before doing anything else with it. `gate start` will block with `policy_unmarked` until you do.
- `kind: "issue_marked"` — an agent left a `skip` or `shortlist` mark on this issue; read its note. `changed_since_mark: true` means the issue changed after it was marked.
- Repositories marked `bans`, issues marked `skip`, and issues carrying a label the policy mark forbids for AI (`--forbid-label`) are excluded from `discover` and `candidates` by default; the result says how many. Do not pass `--include-marked` to work around a ban or a forbidden label. Assigned issues are never listed; their count is in `excluded_assigned`, so a short list is not necessarily an incomplete index.

## Workflow

1. **Triage the inbox, then pick from the shortlist (cached).**
   ```sh
   contrib-scout --json --agent ID issue inbox --repo owner/repo          # local only, zero requests
   ```
   The marks are a shared notebook: `data.new` lists open indexed issues nobody has marked (or whose mark expired), `data.changed` marked issues that changed since they were marked (the old verdict and note are in `mark`). Read only those two lists, not the whole repository, and mark every one of them — `skip` with a reason or `shortlist` — in one batch with `issue mark --from FILE` (or one `issue mark` per issue, see step 3). Each entry carries `body_excerpt` (the first 600 characters of the body, from the index, or null) and the comment count in `issue.comments`, at no request: use `issue show` only when the excerpt is not enough to judge. `data.counts` says how many are already shortlisted or skipped; the inbox empties as agents mark. Then pick work from the pool:
   ```sh
   contrib-scout --json --agent ID candidates --triage shortlisted --limit 20   # local only, zero requests
   contrib-scout --json --agent ID discover --lang rust --label "good first issue" --limit 20
   ```
   Every `candidates` entry carries `triage` (`new`, `changed`, `shortlisted`, or `skipped` with `--include-marked`); `--triage` (repeatable) filters on it. After a `sync`, each `data.repos[]` entry lists the issues it saw for the first time in `new_refs`. Use `discover` when the local index has too little. Shortlisted issues sort first and carry their note.
   - Always pass `--agent ID`: issues with a live claim held by another agent are hidden from `candidates` (the count is in `excluded_claimed`), and your own claims stay listed with `claim: {agent, lease_until, status, pr_url?}` (`status` is `active` or `submitted`). Do not use `--include-claimed` to take over another agent's issue.
   - Narrow `candidates` with `--repo owner/repo` (repeatable, any of), `--label L` (repeatable, the issue must have every label) and `--min-score N` (0-100). `discover` also takes `--topic T`; `--explain` prints the request plan and an estimated request count without fetching anything. Repositories a run dropped, with the reason, are in `data.excluded`. A run cut short by the budget or the shared window lists the repositories it never checked in `data.unchecked` (and sets `meta.partial`): they were not rejected, so rerun `discover` later instead of treating them as dropped.

2. **Mark the AI policy of an interesting, unmarked repository.**
   ```sh
   contrib-scout --json --agent ID policy files owner/repo
   ```
   This returns raw files (org `{owner}/.github` first, then the repository) with path, permalink, and text; `truncated: true` means you only see part of it — follow the URL if the cut matters. **Read the text yourself.** Check also README sections and PR templates. Then record what you read:
   ```sh
   contrib-scout --json --agent ID policy set owner/repo --stance restricts \
     --evidence CONTRIBUTING.md:40-42 \
     --forbid-label "good first issue" \
     --scope pr_text=human_written \
     --require disclose_in_pr --require assisted_by_trailer \
     --note "AI code ok if disclosed; PR text must be human-written; no AI on good first issues"
   ```
   - `--stance`: `bans`, `restricts`, `disclose`, `allows`, `welcomes`, `none_found`. Choose from the text, not from keywords alone; prohibitive words that are not about AI do not make a ban.
   - Evidence is mandatory: the file path (or external URL, e.g. a project website) with lines. A range covers at most 3 lines (`PATH:40-42`); longer ranges are rejected, so quote the decisive lines and repeat `--evidence` for separate passages. For `none_found`, list the paths you checked.
   - When `policy files` lists an `owner/.github` source that exists, also cite one of its paths, present or absent (`--evidence owner/.github/AI_POLICY.md`), so a later `policy confirm` can compare it; `policy set` warns when you did not.
   - Capture scope: `--forbid-label L` for "no AI on these issues"; `--scope needs_prior_approval=true` when maintainer approval on the issue is required first; `--scope pr_text=human_written`, `--scope comments=human_written`, `--scope autonomous_agents=forbidden` as stated.
   - `autonomous_agents=forbidden` means the project refuses agent-made contributions even when a human reviews and opens the PR. A rule against unreviewed auto-submission ("PRs or comments auto-submitted by AI without human review are not accepted") is already met by this workflow, since the human opens the PR: leave `autonomous_agents` unspecified and say so in the note (e.g. "the human opens the PR (no unreviewed auto-submission)").
   - Capture PR requirements with `--require`: `disclose_in_pr`, `assisted_by_trailer`, `human_written_description`, `human_written_replies`, `maintainer_approval_on_issue`, `label_pr=LABEL`.
   - If the policy lives in the organization's `.github` repository and covers all its projects, mark the org (`policy set owner ...`). A repository mark overrides an org mark.
   - The note is shown verbatim to every later agent: one precise sentence (notes over 2000 characters are refused).
   - If the stance is `bans`, drop the repository.

3. **Read the issue; leave a mark either way.**
   ```sh
   contrib-scout --json --agent ID issue show 'owner/repo#123'
   ```
   If it is not worth doing, mark it so later agents skip it without re-reading:
   ```sh
   contrib-scout --json --agent ID issue mark 'owner/repo#123' --verdict skip --reason too_large \
     --note "Needs a storage redesign the maintainers have not agreed on"
   ```
   Reasons: `too_large`, `unclear`, `needs_special_env`, `out_of_scope`, `duplicate`, `maintainer_unresponsive`, `already_addressed`, `other`. If it is good but you will not take it now, use `--verdict shortlist` with a note. For a triage pass over many issues, write all marks at once with `issue mark --from marks.ndjson` (or `--from -` for stdin), one `{"ref", "verdict", "reason"?, "note", "until"?}` object per line; any invalid line writes nothing and is listed in `error.details.lines`. A reminder with `changed_since_mark: true` means the issue changed after it was marked; re-read it before relying on the old verdict. With `--agent`, `data.claim` with `held_by_you: false` means another agent is on it (pick another issue); `data.previous_claim` and `data.issue_mark_history` show earlier work and removed verdicts; `data.claim_history` (last 10 claims with their `branch` and `pr_url`) and `data.last_gate` (any agent's newest gate verdict on the issue) show where earlier agents got to.

4. **Gate before starting work.**
   ```sh
   contrib-scout --json --agent ID gate start 'owner/repo#123'
   ```
   Exit `0` / `verdict: "pass"`: you now hold a local claim (lease, renew with `claim renew`). Read the returned raw data (`raw.issue` body, recent comments, linked PRs; `raw.policy_mark`; the policy file list) and `observations` yourself. Observations never block, but act on them: `comment_claim` means a comment looks like someone taking the issue (a phrase heuristic; read it and back off if they are on it), `approval_required` means `gate pr` will need `--approval-url`, `mark_review_due` means re-read the policy and re-mark, `pr_requires_human` means `gate pr` will block with `human_required` for the listed reasons, so plan to hand the work to a human before the PR. `requirements` previews what the PR must do. `claim_recovered` means your claim had lapsed while your PR was under review and was restored to `submitted`; continue with `gate pr --branch`.
   Exit `20` / `verdict: "blocked"`: stop and act on `blocked_by`:
   - `policy_unmarked` → do step 2, then gate again.
   - `policy_bans` → drop the repository.
   - `issue_skipped` → another agent ruled it out; read the mark's reason. Only `issue unmark` if you have a concrete reason the verdict is wrong.
   - `forbidden_label` → the policy forbids AI on this kind of issue; drop it.
   - `claimed_by_other`, `assigned_to_other`, `pr_exists`, `issue_closed`, `repo_archived` → pick another issue.
   A blocked `gate start` does not take a claim.
   Exit `1` (`data: null`, `error.code` such as `network_unavailable` or `quota_reserved`): the live check failed and the gate failed closed (logged as verdict `error`). Do not start; retry later, never with `--offline`. Read `error.details`, `error.hint`, and `error.retry_after_secs` instead of parsing the message: for `quota_reserved` it is the exact time to the quota reset, and for `http_status` (a 429, a rate-limited 403, or a 5xx with `Retry-After`) the time until the pause GitHub asked for ends, so wait that long before one retry; for `window_limit` it is an upper bound (the window length): by then every request that filled the window has aged out, though other agents may fill it again, so wait that long and retry once; without it (e.g. `network_unavailable`), do not retry in a loop.

5. **Gate before opening a PR.**
   ```sh
   contrib-scout --json --agent ID gate pr 'owner/repo#123' --branch my-branch [--approval-url URL]
   ```
   Always pass `--branch` once your PR branch exists: your own linked PR (authored by the authenticated GitHub user, head branch equal to `--branch`) is then excluded from `pr_exists`, and the branch is recorded on your claim.
   - **Read the returned live contribution rules and the PR template in full.** They are the real gate. If they differ from the mark (new ban, new requirement, changed scope), stop, update the mark with `policy set`, and re-evaluate before going on.
   - Work through `checklist` (including the `Policy note (read it):` line, which carries rules the mark's vocabulary cannot express) and obey every item in `requirements`: disclose AI use in the PR description, add `Assisted-by:` trailers to commits, keep the description human-written, get maintainer approval first, apply required labels, follow the PR template.
   - `blocked: human_required` → **stop and hand the work to the human**: the mark says the PR text or the description must be written by a person (`pr_text`: `human_written` or `forbidden`, or the `human_written_description` requirement), autonomous agents are forbidden, `code: forbidden` (an AI agent cannot write the code; this one already blocks `gate start`), or it has a value this version does not know. Give them the branch, a summary, and the requirements; do not draft the PR text for them to paste unless they ask, and never open the PR yourself.
   - `after_pr` non-empty (observations `after_pr_obligation`) → the gate can still pass, but the mark has rules for after the PR is opened: review replies must be human-written (`human_written_replies`), or comments must be human-written or are forbidden (`comments`). Put every `after_pr` line in your hand-off so the human knows them. Never draft review replies or issue or PR comments for that repository, not even for the human to paste; `claim submit` does not lift this.
   - `claim_not_held` → run `gate start` again first.
   - Any reason from step 4 (`issue_skipped`, `pr_exists`, `claimed_by_other`, …) → handle it as in step 4.
   - `approval_missing` → the mark requires maintainer approval. Read the `approval_evidence` comments; if a maintainer clearly approved, gate again with `--approval-url <that comment's URL>` (the CLI records it, it does not verify it). Otherwise, when `after_pr` is non-empty (the mark restricts comments or replies), the human asks for approval in the issue and writes that comment; you neither comment nor draft it. With an empty `after_pr`, ask in the issue only if the human agrees, or stop.
   - Opening the PR is a separate action that the user must approve; `gate pr` only checks.

6. **After the user has opened the PR, record it.**
   ```sh
   contrib-scout --json --agent ID claim submit 'owner/repo#123' --pr https://github.com/owner/repo/pull/456
   ```
   The claim becomes `submitted` and keeps the issue reserved for you while maintainers review; the lease restarts. Renew with `claim renew` before the lease runs out if review takes longer. If a submitted claim lapses anyway while your PR is still open, `gate start` restores it (observation `claim_recovered`); this works only for the PR you recorded here, authored by the authenticated GitHub user, and only while nobody else has claimed the issue since. Exit `1` with `error.code: "not_found"` from `claim submit` means you do not hold a claim on the issue: if you never recorded the PR and it is already linked, `gate start` blocks with `pr_exists`, so tell the user instead of retrying. Exit `2` means the URL is not a github.com pull request URL.

7. **Release what you will not finish:** `contrib-scout --json --agent ID claim release 'owner/repo#123'`, and leave a `skip` or `shortlist` mark with what you learned.

## Request economy

- Prefer the cache. Use `--offline` for reads when the cached data is enough (`candidates` is always local). Never loop `--fresh`; use it once, only when you need data newer than its TTL.
- Do not fetch `policy files` for every discovered repository — only for ones you intend to work on.
- `meta.partial: true` or non-empty `meta.warnings` mean some data is stale or missing; say so instead of presenting results as complete.
- `issue show` or a gate failing with `error.code: "not_found"` and a message that the issue no longer exists means it was deleted, transferred or converted; it is dropped from `candidates`. Pick another issue.
- Watch `meta.quota`. In `quota` output, a non-null `blocked_until` on a resource means GitHub has asked all agents to pause it: do not retry that resource before then. If quota is low or a command reports a quota error, stop making requests and continue from cache or later. Do not raise `--max-requests` repeatedly to push through.
- The scheduled `sync --all-tracked` refreshes the index; agents normally should not run broad syncs themselves. Use `track add owner/repo` to include a repository you care about; `track list` shows each one's `last_sync_at`, `open_issues` and `stale`. `sync` also stores the repository metadata that `candidates` needs for scoring and `--lang` (one extra request per repository on its first sync, none within the 7-day TTL).

## Other commands

All are local and send no requests unless noted.

- `repo show owner/repo [--fresh]` — metadata, activity and the policy mark of one repository (may send requests).
- `policy show <owner/repo|org>` — the current mark and its history. `policy list [--stance S]... [--due]` — every stored mark; `policy due` — marks whose review is due. Both return the same per-mark object (the mark plus `kind` and `review_due`). `policy unset <target>` — remove a mark you can show is wrong.
- `issue inbox [--repo R]... [--limit N]` — untriaged (`new`) and changed-since-marked (`changed`) issues, with `counts`.
- `issue marks [--verdict V] [--repo R]` — list issue marks; each entry has `issue_state` (`open`, `closed`, `gone`, or `unknown` when not indexed), so unmark or re-mark shortlisted issues that closed. `issue mark ... --until <DATE|DURATION>` — let a mark expire (for example `--until 30d`).
- `claim list [--all] [--status active|submitted|released|expired]` — your claims (`--all`: every agent's). Without `--status` it lists live claims (active and submitted).
- `gate log ['owner/repo#123'] [--limit N] [--full]` — past gate decisions, newest first; `--full` adds the stored report.
- `track add|rm|list`, `sync owner/repo...` or `sync --all-tracked` (one of the two is required) — the scheduled refresh set (`sync` sends requests).
- `quota` — shared quota and window usage, `usable` headroom above each reserve, and per-agent usage (`data.agents`). `cache stats`, `cache prune [--older-than D] [--gate-log-older-than D]` — cache size and pruning; never removes marks or history, and the gate log only with its own flag.
- `config get|set <key> [value]` — configuration. `config list` — every key with its value and default.
- Global options: `--json`, `--ndjson`, `--offline`, `--fresh`, `--max-requests N`, `--agent ID`, `--db PATH`, `--config PATH`, `-v`, `--no-color`. With `--json` or `--ndjson` every failure, including a bad argument, is reported as an `error` envelope on stdout.

## Exit codes

`0` success / pass; `10` success with news (`discover`'s search matched repositories that the previous run of the same query did not — counted before policy filtering, so they may not all be in the returned list, and a first run exits `0`; or `sync` changed the issue index); `20` gate blocked; `1` error (gates fail closed) or `doctor` found problems; `2` usage error.
