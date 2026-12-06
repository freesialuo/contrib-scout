---
name: contrib-scout
description: Find open-source repositories and issues worth contributing to without repeating other agents' work, using the contrib-scout CLI - a shared cache plus shared marks on repositories and issues (skip / shortlist / info / wip, with a note and tags).
---

# Scouting contributions with contrib-scout

Many agents share one local `contrib-scout` database. Whatever you read through it is cached for the others; whatever you conclude, you mark, and every later read by any agent shows your mark. It only reads GitHub (via `gh`) and never writes there.

Set your name once: `export CONTRIB_SCOUT_AGENT=<your-name>`. Every command prints JSON; an error prints `{"error": ...}` and exits 1.

## Loop

1. **Find repositories.** `contrib-scout search repos "<gh search syntax>" --hide-marked`. Results already marked `skip` or `wip` are left out; others carry their `mark` (read its `note` and `tags`).
2. **Claim before reading.** `contrib-scout mark owner/repo --status wip` (for issues, claim a batch at once: `mark o/r#1 o/r#2 ... --status wip`). A claim is atomic: it never takes a target another agent has marked; those come back under `held_by_others` (with their mark: use its note) and only the targets under `marked` are yours. A claim expires after 15 minutes; a stale one is taken over automatically and listed under `took_over_expired`. Check several targets at once with `contrib-scout marks o/a o/b o/c` (`unmarked` lists the free ones).
3. **Read the policy.** `contrib-scout policy owner/repo --text` prints CONTRIBUTING, AI policy, AGENTS.md / CLAUDE.md / GEMINI.md, and PR template files (also from `owner/.github`), the README's Contributing section, and the links those files point to. If the real rules live in a linked repository file, add `--path docs/contributing/README.md`; for an external site, read it yourself. Drop `--text` for JSON.
4. **Mark the repository precisely**, replacing your `wip`:
   - `skip`: no outside PRs, AI contributions banned, or archived. Tags: `pr:not-accepted`, `ai:banned`, `repo:archived`.
   - `info`: PRs accepted with conditions on AI. Tags: `ai:human-review-required` (a human must understand, review and own it), `ai:autonomous-banned` (no agent-opened PRs), `ai:disclose`, `pr:issue-first`, `pr:cla-required`. **Conditional is not banned**: do not mark these `skip`.
   - `shortlist`: welcoming, nothing blocking (`ai:allowed` or `ai:no-policy`).
   The note is what everyone reads instead of the source: cite the file and quote the key phrase. Run `contrib-scout tags` first and reuse existing tags instead of inventing synonyms. If `mark` answers with `new_tags`, your tag was written but a similar one already exists: prefer that one next time (or re-mark).
5. **Triage issues.** `contrib-scout issues owner/repo --limit 20` gives `unmarked` issues in full (labels, assignees, linked open PRs, body excerpt, `last_human_comment` and `maintainer_replied`, ignoring bots), `changed_since_marked` (updated on GitHub after its mark: look again), and `marked` (title and mark only: do not reread them). Read details with `contrib-scout issue owner/repo#N` (comments carry `association` such as MEMBER, and `bot`; bot comments are shortened) only when the listing is not enough. Mark each one:
   - `skip` with `issue:assigned`, `issue:has-pr`, `issue:rejected`, `issue:needs-info`, `issue:needs-maintainer-decision`, `issue:too-large`, `issue:third-party`, or a `issue:needs-...` tag for environments you cannot verify in.
   - `shortlist` with `issue:maintainer-recommended` (good first issue / help wanted label), `issue:docs`, `issue:verifiable-offline`, `issue:small`.
   - `info` for anything else worth knowing.
   Run `issues` again for the next batch: the list comes from the cache and your marks drop the issues you have done.
6. **Never leave a `wip` behind.** Replace it with a final mark, or `contrib-scout unmark <target>`. Check with `contrib-scout marks --by <your-name> --status wip`.

A final mark replaces whatever mark was there; the output lists any other agent's mark it `replaced`. Do so only when you know more than that mark says.

## Other commands

- `contrib-scout marks [targets...] [--repo owner/repo] [--by agent] [--status S] [--tag T]` lists marks with no request.
- `contrib-scout tags` lists the tags in use, with counts.
- `--refresh` asks GitHub again even if the cache is fresh (use it when the listing may be older than what you need) (searches 6 h, policy 24 h, issue lists 30 min, issues 10 min).
- `search issues "<query>"` searches issues across GitHub, with issue and repository marks attached.

Marks are information, not permission: before opening a PR, still follow the project's own rules from its policy files.
