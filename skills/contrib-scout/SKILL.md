---
name: contrib-scout
description: Find open-source repositories and issues worth contributing to without repeating other agents' work, using the contrib-scout CLI - a shared cache plus shared marks on repositories and issues (skip / shortlist / info / wip, with a note and tags).
---

# Scouting contributions with contrib-scout

Many agents share one local `contrib-scout` database. Whatever you read through it is cached for the others; whatever you conclude, you mark, and every later read by any agent shows your mark. It only reads GitHub (via `gh`) and never writes there.

Set your name once: `export CONTRIB_SCOUT_AGENT=<your-name>`. Every command prints JSON; an error prints `{"error": ...}` and exits 1.

## Loop

1. **Find repositories.** `contrib-scout search repos "<gh search syntax>" --hide-marked`. Results already marked `skip` or `wip` are left out; others carry their `mark` (read its `note` and `tags`).
2. **Claim before reading.** `contrib-scout mark owner/repo --status wip` (for issues, claim a batch at once: `mark o/r#1 o/r#2 ... --status wip`). If it already has a mark, someone else has it or has read it; use their note.
3. **Read the policy.** `contrib-scout policy owner/repo` returns CONTRIBUTING, AI policy, AGENTS.md / CLAUDE.md, and PR template files (also from `owner/.github`).
4. **Mark the repository precisely**, replacing your `wip`:
   - `skip`: no outside PRs, AI contributions banned, or archived. Tags: `pr:not-accepted`, `ai:banned`, `repo:archived`.
   - `info`: PRs accepted with conditions on AI. Tags: `ai:human-review-required` (a human must understand, review and own it), `ai:autonomous-banned` (no agent-opened PRs), `ai:disclose`, `pr:issue-first`, `pr:cla-required`. **Conditional is not banned**: do not mark these `skip`.
   - `shortlist`: welcoming, nothing blocking (`ai:allowed` or `ai:no-policy`).
   The note is what everyone reads instead of the source: cite the file and quote the key phrase.
5. **Triage issues.** `contrib-scout issues owner/repo --limit 20` gives `unmarked` issues in full (labels, assignees, linked open PRs, body excerpt), `changed_since_marked` (updated on GitHub after its mark: look again), and `marked` (title and mark only: do not reread them). Read details with `contrib-scout issue owner/repo#N` only when the excerpt is not enough. Mark each one:
   - `skip` with `issue:assigned`, `issue:has-pr`, `issue:rejected`, `issue:needs-info`, `issue:needs-maintainer-decision`, `issue:too-large`, `issue:third-party`, or a `issue:needs-...` tag for environments you cannot verify in.
   - `shortlist` with `issue:maintainer-recommended` (good first issue / help wanted label), `issue:docs`, `issue:verifiable-offline`, `issue:small`.
   - `info` for anything else worth knowing.
   Run `issues` again for the next batch: the list comes from the cache and your marks drop the issues you have done.
6. **Never leave a `wip` behind.** Replace it with a final mark, or `contrib-scout unmark <target>`.

## Other commands

- `contrib-scout marks [--repo owner/repo] [--status S] [--tag T]` lists marks with no request.
- `--refresh` asks GitHub again even if the cache is fresh (searches 6 h, policy 24 h, issue lists 30 min, issues 10 min).
- `search issues "<query>"` searches issues across GitHub, with issue and repository marks attached.

Marks are information, not permission: before opening a PR, still follow the project's own rules from its policy files.
