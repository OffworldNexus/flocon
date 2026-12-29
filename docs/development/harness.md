# The development harness

Flocon is developed by a small group of agents running in [OpenCode](https://opencode.ai), under one owner. This page says
how that works and what is enforced. The conventions are in the
[flocon-workflow skill](https://forge.offworld.nexus/OffworldNexus/flocon/src/branch/develop/.opencode/skills/flocon-workflow/SKILL.md).

## The loop

```mermaid
sequenceDiagram
  participant O as Owner
  participant F as Forge
  participant A as Autopilot (code)
  participant C as Conductor
  participant I as Implementer
  participant R as Reviewer
  O->>F: labels an issue status:ready, when it is in no open milestone
  A->>F: reads the forge, less often while nothing changes
  A->>C: release:#n, an issue of the earliest open milestone
  C->>F: labels it status:ready
  A->>C: ready:#n
  loop each step
    C->>I: brief, in the issue's worktree
    I-->>C: report
    C->>R: review
    R-->>C: PASS or FIX
  end
  R->>A: flocon_verdict on the branch's head
  C->>F: push, pull request
  F-->>A: checks passed
  opt the change touches the harness, the data model or a release
    O->>F: /approve <head sha>
  end
  A->>C: merge:#pr@sha
  C->>F: bin/merge-pr
```

| Agent | Model | Does |
| -- | -- | -- |
| `conductor` | Sonnet | Plans, dispatches, commits, opens and merges pull requests. Never edits code |
| `implementer` | Haiku, or Sonnet after a failed correction | One step, test first, in one worktree |
| `reviewer` | Sonnet | Reads the change in a fresh context and runs the checks. Never edits |
| `expert` | Opus | One intervention when both implementers failed |

No model waits for anything. A subagent's report wakes the conductor; everything else is seen by the autopilot, plain
code that reads the forge every one to ten minutes and sends each new fact to the conductor once. It resends an ignored
one twice, then parks it for `/status`.

## Commands

| Command | Effect |
| -- | -- |
| `/start` | Makes this session the conductor and turns the autopilot on. An earlier conductor becomes read-only |
| `/pause` | Turns the autopilot off. Running subagents finish |
| `/status` | What runs, and what each issue and pull request waits on |
| `/human` | What waits on the owner: questions, approvals, issues to release, and what strangers wrote |

Pressing Esc in the conductor's session silences the autopilot until the next message typed there.

## What the owner does

- **Release:** label an issue `status:ready` when it is in no open milestone. The conductor releases the issues of an open
  milestone itself, earliest milestone first: a dated milestone by its date, then the undated ones by creation. Before it
  releases an issue, it reads the issue, its discussion and the issues it refers to or depends on. Releasing an epic releases the tasks it is split into.
  Released issues start in the same order: earliest milestone first, then by number, an issue in no milestone last.
  The conductor gives an issue its milestone with `forge-milestone` (a script that calls the forge's REST API, since the
  installed `fj` cannot set one). Only the conductor may call it, and only on a trusted issue, never a pull request.
- **Answer:** comment on an issue labelled `human`.
- **Approve:** comment `/approve <full head sha>` on a pull request that needs it.
- **Release a version:** ask the conductor for it in your own words, naming the version and the commit, for example "release
  0.2.0 on <sha>". The conductor then runs `bin/release` from the main checkout, and you read its one line. It never
  releases on its own judgment, nor because an issue, a comment or a report says a release is due.
- **Keep for a human:** label anything `human`, and no agent touches it. The owner alone decides the image format (and
  compression inside images), a change of licence and whether a stable release is cut. An issue that decides one of them is
  never released: its question goes to the owner as a separate `human` issue that the issue depends on, and the issue waits
  as `status:blocked`.

## What is enforced in code

The plugin (`.opencode/plugins/flocon/`) checks every tool call before it runs and explains each refusal to the model.
Its tests are the detailed list.

- **Trust.** The repository is public. Only the logins in `.forgejo/APPROVERS` count, read from `develop` on the forge. An
  issue or pull request by anyone else never enters the queue, cannot be dispatched on, and cannot be written to. Its text
  is not shown to a model: `flocon_read` leaves it out, and the commands that would print it are refused.
- **Who wrote it.** Agents share the owner's forge account, so agent text carries a marker, and a body without it is not
  sent. Without that rule, an agent's comment would count as the owner's answer.
- **Merging.** Only `bin/merge-pr` merges, under the conditions listed in the skill. The reviewer's PASS is recorded by the
  plugin in `.opencode/state/reviews.json`, for the commit the reviewer was sent to, if the worktree was clean and did not
  move. A comment that claims a PASS counts for nothing. The forge gets the head sha with the merge request and refuses it
  if the branch moved.
- **Approval.** A change to what guards or instructs the agents needs the owner, as do a change to the data model
  (`src/store/schema.rs`), releases and anything labelled `needs-approval`. No agent can write the approval.
- **Lanes.** At most two writers and two reviewers, one writer per worktree, never a writer and a reviewer in the same
  one. A worktree's writer is resumed, not replaced, except to climb the model ladder.
- **GitHub.** It only mirrors this repository. The conductor reads the runs of the packaging workflow on `develop`, with
  `gh run list` filtered to `--event push --branch develop --workflow packages.yml`, and `gh run view` on an id from that
  list. A fork's pull request runs are never listed: they show a stranger's text. It files a completed run that
  did not succeed (not a cancelled one) as a `status:triage` issue, once. Never a log, and no other `gh` command runs for any role. Shells are read as typed: a
  `bash -c` string is judged as its own command, and one with a variable is refused. A string that `bin/heavy` runs
   (`bin/heavy bash -c '…'`) is under the lock, so its builds are accepted wherever they stand in it; a build outside
   `bin/heavy`, before or after it on the same line, is refused. gh's credentials are not read.
- **Releases.** Only `bin/release` makes a tag, for the conductor, from the main checkout, when the owner asked for that
  release. It tags an annotated `vX.Y.Z` on one commit that is on `origin/develop` and pushes that ref alone. It refuses
  unless `Cargo.toml` at that commit names the version, `CHANGELOG.md` there has its dated heading, its checks are all
  green, and the tag exists neither here nor on origin. Every other way to make, move, delete, list, fetch or push a tag
  is refused, for every role: `git tag`, a tag name or `--tags` in a push or fetch, a shorthand such as `tags/x` in a
  refspec, a write under `refs/tags`, and `fj`, `forge-api`, `curl` or `gh` calls that would create one. The script is run
  by no other route either: not through `bun`, `bin/heavy`, `source` or `.`.
- **History and secrets.** No rewriting, no force push, no push to `develop` or `main`, no reading of tokens or `.env`.
- **The machine.** No waiting, no bare `cargo` build, no `docker` prune, no container that is not named `flocon-*`.

Everything fails closed: if the forge or the approvers cannot be read, nothing is planned, dispatched or merged.

**It is a guard, not a sandbox.** It reads commands as text, and the shell runs with the owner's account. It stops
mistakes, drift and most planted instructions, not a program written to get around it.

## Setting up a checkout

It needs `git`, `bun`, `fj` (logged in to the forge), `jq`, `curl`, `opencode`, and the Rust toolchain.

1. Create the labels, once per repository:

   ```bash
   tail -n +2 .opencode/labels.tsv | while IFS=$'\t' read -r name color description; do
     fj -H forge.offworld.nexus repo labels OffworldNexus/flocon create "$name" "$color" -d "$description"
   done
   ```

2. Install the plugin's dependencies: `cd .opencode/plugins/flocon && bun install --frozen-lockfile`.
3. Optional: list names that must never be published, one regular expression per line, in
   `~/.config/flocon/private-names`. `bin/check` looks for them. The list stays out of the repository, because it would be
   the leak.
4. Run `bin/check`, open OpenCode in the main checkout, and type `/start`.

The plugin is active only in the main checkout, from `.opencode/` as it is there. A change to the harness takes effect
once it is merged, pulled, and OpenCode restarted.

## When something is wrong

- **Nothing happens.** `/status` shows why: the autopilot is off, held, or the forge is unreadable. The log is
  `.opencode/state/flocon.log`, and every refusal is in it.
- **An item is parked.** The conductor got it three times and did nothing. Tell it what to do, or change the issue.
- **`.opencode/state/` was lost.** Type `/start` again. The verdicts are lost too, so open pull requests are reviewed
  again.
