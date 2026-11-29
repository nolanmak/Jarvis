# Stale PR sweep

The stale PR sweep finishes pull requests nobody is working. It is its own
command, `augmentagent stale-pr-sweep`, on its own timer, every 2 minutes. It does not
use the issue lanes: no workflow lease, no adoption, no issue scheduling. A
busy auto-ship worker cannot delay it, and it cannot delay the worker.

## Which PRs

Every `AUTOSHIP_STALE_PR_DAYS` days (default 2) the sweep scans for open PRs
that are in this repository, written by a trusted author and idle for that
long. It picks up at most 4 at a time, oldest number first. It never touches
forks, untrusted authors, or the issue lane's own `agent-fix/issue-*` branches.

The CI agent's PRs are never swept. A PR that carries the `ci-agent` label or
sits on a `ci-agent/` head branch is not eligible, and a PR that closes an
issue labelled `ci-agent` is neither picked up nor, if it was picked up
earlier, worked any further: no label, comment, push, close or merge. If such
a source issue cannot be read, the PR is left for a later run.

A picked-up PR is labelled `autoship-manual`, which keeps the issue lanes off
it, is converted to a draft if it was ready, and gets a comment saying the sweep
has it. The draft is the hold: other merge automation skips drafts, so nothing
merges the PR before the reviewer approves. The sweep marks it ready only at the
moment it merges. From then on the sweep works
that PR on every run until it is merged, closed or given up.

## What one run does to a PR

Each run takes the single next step for each PR it is working:

| PR state | Step |
| --- | --- |
| No commit that `main` lacks | Close with a comment. The branch is kept. |
| Base branch already on `main` | Retarget to `main`. |
| Stacked on an open PR | Wait for the parent. Not picked up until then. |
| Behind `main` | Update the branch. |
| Conflicts with `main` | Merge `main`; the builder resolves the conflicts; push. |
| Required checks failing | The builder fixes them from the failed CI logs; push. |
| Required checks running | Wait. |
| Required checks cancelled | Re-run the cancelled runs. |
| Required checks green | A reviewer reads the diff. On approve, mark ready and merge. On reject, the builder fixes the finding next run. |

A finding survives a head that moved without a builder touching the change,
such as a merge of `main`, and is dropped by the next builder round, whatever
that round was for. One round is spent on a finding, and then the reviewer reads
what came out of it: a defect that survived the round is raised again.

When a PR that is conflicting or failing is first picked up, a triage reviewer
decides whether it is worth finishing. Only that reviewer can close a PR that
still has work on it, and only an unhealthy one.

The builder edits files in a throwaway checkout and runs no commands. The sweep
makes every commit, push and GitHub change itself, and GitHub's required checks
are the test gate. A merge names the reviewed head, so a push after the review
stops it.

## Why every 2 minutes, and why the review runs early

A run with nothing to work costs one PR listing. Once a PR is being worked the
short interval is what lets it merge: branch protection wants green required
checks on a head that is current with `main`, and when `main` moves about as
often as CI finishes, that window is short. An hourly run kept finding the PR
behind again and restarting its checks.

For the same reason the reviewer reads the diff while the checks are still
running. The approval is tied to the change itself (a fingerprint of the diff),
not to the head commit, so merging `main` into the branch does not need a new
review, and the sweep can merge on the first run after the checks pass. The
fingerprint drops the hunk positions that move when unrelated lines land
around the change, but keeps the blob ids of a binary file, whose diff says
only that it differs: without them any two binaries at one path would look
like the same approved change.

## Limits

- 4 builder rounds per PR. After that the sweep comments with the reason and
  stops working the PR; it stays open and labelled for a person.
- 2 builder calls per run.
- A merged PR triggers a fresh scan on the next run, so its stacked children
  are picked up without waiting two days.

## Running it

| | |
| --- | --- |
| Timer | `augmentagent-stale-prs.timer`, every 2 minutes, installed by `scripts/install-stale-prs.sh` (the updater registers it) |
| By hand | `./scripts/stale-pr-sweep.sh` |
| See what it would do | `./scripts/stale-pr-sweep.sh --dry-run true` |
| One PR, stale or not | `./scripts/stale-pr-sweep.sh --pr 123` |
| Log | `stale-prs.log` in the state directory |
| State | `stale-pr-sweep.json` in the state directory |
| Disable | `AUTOSHIP_STALE_PR_DAYS=0` |
