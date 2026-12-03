# macOS run batching

Hosted macOS runners are the scarce resource in this repository's CI. The
account has a small concurrency limit for them (five jobs at a time), and
every repository of the account shares it. This document describes how the
workflows ration macOS work, what each mechanism guarantees, what it gives
up, and how to tune or undo it.

The rules are enforced by `scripts/ci-contract-sync.py`
(`validate_concurrency`) and tested in `scripts/tests/ci_contract_test.py`.
A workflow that breaks them fails the contract sync and the test.

## The problem

Measured over 24 hours before this change:

- 2,443 workflow runs, about 44,900 run-minutes. Most runs were on pull
  requests, many of them opened by autoship.
- 101 runs were waiting to start at the time of measurement, the longest for
  more than two hours. By workflow: Dashboard sessions 16, Model router 15,
  Rust suites 12, macOS suites 9. Every one of these has a macOS job.
- macOS suites: 102 runs and 9,622 run-minutes. The 90th percentile duration
  was about 4.9 hours, although its jobs time out at 60 and 90 minutes. The
  difference is time spent waiting for a runner. Runs on pushes to main took
  up to 5.7 hours.
- Other repositories of the account wait behind this one for the same
  runners.

Until now each push to main started its own macOS run in every workflow, and
all of them stayed queued. Main had 40 pushes in the 24 hours up to commit
`3ddcd1b` (counted from `git log --first-parent`), often in bursts: four
landed within one minute. Each burst queued a full set of macOS jobs per
commit, and they ran hours later, one after another, on commits that newer
runs already covered.

## The policy

macOS work is batched and deduplicated. Linux work is not: it keeps one run
per commit, because Linux runners are not the bottleneck.

1. **Main.** For each macOS job, one run is in progress and at most one
   waits. A newer push replaces the waiting run. Nothing cancels the run in
   progress.
2. **Pull requests.** A newer push to a pull request cancels that pull
   request's older run (unchanged). Where a workflow has a Linux leg, the
   macOS leg starts only after the Linux leg passed for the same commit.
3. **Paths.** Path filters decide whether a macOS job runs at all on a pull
   request. `dashboard-sessions.yml` gained one later (see "Path filters").
4. **Scheduled coverage.** The nightly macOS suites stay. Workflows whose
   macOS leg waits for Linux also run nightly.
5. **Autoship.** Its pull requests follow the same rules. Nothing is
   special-cased.

## The macOS jobs

| Workflow | Job (check name) | Timeout | Runs on | Batching group | Waits for |
| --- | --- | --- | --- | --- | --- |
| `macos.yml` | `channels-macos` (`channels (macos-latest)`) | 90 min | PR (macOS-sensitive paths), main, nightly 08:53 UTC, dispatch | workflow | nothing |
| `macos.yml` | `platform-macos` (`platform (macos-latest)`) | 60 min | same | workflow | nothing |
| `rust.yml` | `macos-check` (`check (macos-latest)`) | 45 min | PR (full-suite paths), main, dispatch | job | nothing |
| `dashboard-sessions.yml` | `sessions-macos` (`sessions (macos-latest)`) | 20 min | PR (paths), main, nightly 09:13 UTC | job | `sessions` |
| `model-router.yml` | `installer-macos` (`installer (macos-latest)`) | 5 min | PR (installer paths, see `mac-paths`) and main (paths), nightly 09:23 UTC | job | `installer`, `mac-paths` |
| `browser-sidecar.yml` | `synthetic-page-macos` (`synthetic-page (macos-latest)`) | 30 min | PR and main (paths), nightly 09:33 UTC | job | `synthetic-page` |
| `computer-use.yml` | `browser-macos` (`browser (macos-latest)`) | 15 min | PR (paths) only | job | `browser` |
| `rust-cache.yml` | `warm (macos-latest)` | 90 min | main, nightly 07:23 UTC, dispatch | workflow (already batched) | nothing |

Before this change the last four validation jobs were the `macos-latest`
entry of a matrix shared with Linux, every job started as soon as its run
did, and outside pull requests every run had a concurrency group of its own.

## Mechanisms

### The batching group

GitHub's `concurrency` setting is the whole mechanism. Its documented
behaviour ("Control the concurrency of workflows and jobs", read on
2026-11-28):

- "There can be at most one running job or workflow in a concurrency group
  at any time."
- With the default `queue: single`, at most one job or run can be pending in
  the group. When another is queued, the existing pending one "will be
  canceled and the new queued job or workflow will take its place."
- A running job or run is cancelled only with `cancel-in-progress: true`.
- `queue: max` would keep up to 100 pending. That is the opposite of
  batching, and the test refuses it.

So a group that is the same for every run on main gives exactly "one in
progress, the newest one waiting".

There are two forms.

**A workflow with only macOS jobs** (`macos.yml`) batches as a whole:

```yaml
concurrency:
  group: "${{ github.workflow }}-${{ github.event.pull_request.number || github.ref }}"
  cancel-in-progress: "${{ github.event_name == 'pull_request' }}"
```

On a pull request the group is per pull request and a newer run cancels the
older one. Everywhere else the group is per ref, so pushes to main, the
nightly run and a dispatch on main share one group. A dispatch on another
branch has its own group and does not disturb main.

**A workflow with Linux and macOS jobs** keeps the previous workflow-level
policy, which gives every non-PR run its own group, so Linux still runs per
commit. Each macOS job batches on its own:

```yaml
concurrency:
  group: "${{ github.workflow }}-<job id>-${{ github.event.pull_request.number || github.ref }}"
  cancel-in-progress: false
```

On pull requests the workflow-level policy still cancels the whole
superseded run, including its macOS job.

Each macOS job has its own group. Two different jobs never share one, so one
job's waiting run is never replaced by a different job.

### One static job per macOS leg

A macOS leg in a mixed workflow must be its own job with a literal
`runs-on: macos-…` and a literal name. The four matrix jobs were split: the
Linux job keeps a one-entry matrix so its check name and its controller
check ids are unchanged (`sessions (ubuntu-latest)`), and the macOS job is
named so its check name is unchanged too (`sessions (macos-latest)`).

A matrix entry cannot wait for another entry of the same matrix, and a
skipped matrix or expression-named job reports under its raw template name.
A static job avoids both.

The macOS job repeats its Linux twin's steps. `MIRRORS` in
`scripts/tests/ci_contract_test.py` fails when the two drift, as it already
did for `channels` and `platform`.

### Waiting for Linux

`needs: [<linux twin>]` on the macOS job. When the Linux leg fails or is
cancelled the macOS job is skipped and no macOS runner is requested.

### Path filters

`macos.yml` runs on pull requests only when macOS-sensitive paths change.
`model-router.yml`, `browser-sidecar.yml` and `computer-use.yml` have path
filters. `rust.yml` skips crate-only changes.

`model-router.yml`'s workflow filter covers all of `README.md`, `docs/`,
`scripts/` and `crates/`, because `model_router_retirement_test.py` scans
them, so its Linux checks run on most pull requests. Its macOS leg has a
narrower gate: the Linux job `mac-paths` diffs the pull request against its
base, as GitHub path filters do, and `installer-macos` runs only when a file
its steps exercise changed: `scripts/*omniroute*`, `scripts/*runpod-adapter*`
(the adapter directory and its tests included), `scripts/*model-router*`,
`scripts/tests/model_router*`, `scripts/lib/install-launchd-plist.sh`, the
macOS parity inventory script, test and manifest, the workflow itself and the
CI contract files. Otherwise `installer (macos-latest)` reports as skipped
and requests no runner. Pushes to main and the nightly run have no base and
always run it. When an installer step starts reading a new file, add it to
the list in `mac-paths` and to
`test_model_router_macos_leg_runs_on_prs_only_for_macos_paths` in
`scripts/tests/ci_contract_test.py`.

`dashboard-sessions.yml` runs on pull requests only when the Node app or a
file its tests read changes: `src/`, `test/`, `views/`, `public/`, the npm,
TypeScript and Tailwind configuration, the `scripts/*.mjs` files the tests
and `src/` load, the one Rust file `test/webApprovals.test.js` reads, any
`node_modules` path (`test/repoHygiene.test.js`) and the workflow itself. Its
pushes to main and its nightly run are not filtered. On Linux the same
`npm run build` and `npm test` also run on every pull request in
`privacy.yml` (`node-release`, a required check), so the filter gives up only
the duplicate Linux run and the macOS run. When a test starts reading a new
file outside these paths, add the path to the filter.

### Scheduled runs

`macos.yml` keeps its nightly run. `dashboard-sessions.yml`,
`model-router.yml` and `browser-sidecar.yml` gain one. See "Where the goals
are not met" for why they need it.

## Which run covered a commit

A main commit is covered by the first successful run of that job on the
commit itself or on a later main commit. Main only moves forward, so every
later main commit contains it.

For the macOS suites:

```sh
gh run list --workflow macos.yml --branch main --status success \
  --json headSha,createdAt,url --limit 30
# Take the oldest run whose headSha contains the commit:
git merge-base --is-ancestor <commit> <headSha> && echo covered
```

For a macOS job in a mixed workflow, the run's overall result also reflects
Linux. Read the job instead:

```sh
gh run view <run id> --json jobs \
  --jq '.jobs[] | select(.name == "sessions (macos-latest)") | .conclusion'
```

A run on main that shows as cancelled was the waiting run and was replaced
by a newer push. That is the mechanism working, not a failure.

When a batched run fails, any commit since the last successful run of that
job may be the cause. To test one commit, push a branch at it and run
`gh workflow run macos.yml --ref <branch>` (also available for `rust.yml`).

## What this gives up

- **A macOS verdict per main commit.** The earlier policy was deliberate: a
  run per main commit, enforced by a test, so that a merge burst left no
  commit without its own verdict. The owner has decided to batch instead.
  A failure is now attributed to a range of commits, not one.
- **Clean history on main.** Replaced waiting runs appear as cancelled. In
  mixed workflows the run shows as cancelled although its Linux jobs passed.
  The tools that read CI results were checked: `scripts/autoship-hosted-ci.py`
  and `scripts/ci-targeted.py` evaluate Linux jobs by name and skip macOS,
  and `scripts/lib/autoship-pin.sh` reads only the required check names.
- **Earlier macOS feedback on four pull request jobs.** They now start after
  their Linux twin, so their result arrives later by the Linux job's
  duration (minutes for these jobs).
- **Leftover steps.** The Linux `browser` and `installer` jobs still list
  their macOS-only steps, which never run there. Removing them would
  renumber the controller's command ids.

## Required checks

Nothing that protects main changes. The required checks on main, read from
branch protection on 2026-11-28, are `privacy`, `node-release`, `targeted`
and `gitleaks`. None runs on macOS. `targeted` waits for the Linux
validation jobs by name and ignores macOS. No check name changed: the Linux
jobs keep their names through the one-entry matrix and the macOS jobs carry
their old names explicitly.

Because no macOS job is required, no aggregate job was added. If a macOS
job is ever made required, do not require a job that can be skipped through
`needs`; add one static job per workflow that runs with `if: always()` and
fails unless the jobs it depends on succeeded, and require that.

## Where the goals are not met

- **`macos.yml` and `check (macos-latest)` do not wait for Linux.**
  `macos.yml` has no Linux job, and a job cannot wait for a job in another
  workflow. `rust.yml` has only 60 to 90 minute Linux suites; waiting for
  them would move the one macOS compile signal on a pull request to after
  most merges. The exception is named in `MACOS_UNGATED` in
  `scripts/ci-contract-sync.py`. To gate it, add `needs` to the job and
  remove the entry.
- **Order on main for the three gated jobs.** A gated macOS job joins its
  group when its Linux twin finishes, not when the push happens. If two
  pushes land close together and the older commit's Linux job finishes
  last, the older commit takes the waiting slot and the newest commit gets
  no macOS run for that job until the next push or the nightly run. The
  nightly run on those three workflows bounds this to a day, and the sync
  script refuses a gated main job without one. `macos.yml`, which carries
  the heavy suites, is not affected: its runs join the group in push order.
  GitHub itself says ordering "is not guaranteed" when start times vary.
- **Pull request demand is not capped.** Each open pull request can still
  hold one run per macOS job. Most runs are on pull requests, so this is
  the larger share of demand. See "Tuning".
- **A job waiting for a runner holds its group.** This follows from the
  documented model (the group is taken when the job is queued for a
  runner), but it was not observed here before merge.

## Expected effect

Runner-minutes cannot be read from the measurements above: the 9,622
run-minutes include the wait. So the estimate is in runs.

On main, replaying the 40 push times of the measured day through "one
running, one waiting, newest wins":

| Time one run holds the group | Runs started | Pushes absorbed |
| --- | --- | --- |
| 10 min | 35 | 5 |
| 20 min | 28 | 12 |
| 45 min | 23 | 17 |
| 60 min | 21 | 19 |
| 90 min | 15 | 25 |
| 5 hours (today's p90) | at most 6 | at least 34 |

The last row is the bound 24 h / 5 h + 1. The macOS suites hold their group
for 60 to 90 minutes when a runner is free, so on a day like the measured
one they start 15 to 21 runs on main instead of 40: 47 to 62 percent fewer,
which is 19 to 25 of the 102 macOS suites runs. Each run is two jobs of up
to 60 and 90 minutes, so the upper bound on what that saves is 25 x 150 =
3,750 macOS runner-minutes a day. The short jobs (5 to 20 minutes) save up
to 5 to 12 runs each; fewer where a path filter already skips pushes.

The effect grows when the queue is long. The longer a run waits for a
runner, the more pushes it absorbs, which is the reverse of today, where a
longer queue makes every push wait behind more runs.

The number of macOS jobs main can have in progress or waiting for a runner
is now fixed: two from `macos.yml` and one each from `macos-check`,
`sessions-macos`, `installer-macos`, `synthetic-page-macos` and the cache
warmer, seven at most. Before, it was every job of every push not yet run (the
cache warmer aside): a burst of ten pushes queued up to 60.

Wait for a macOS run on main: with a free runner, at most one run length
(the replay gives a worst case of 57 minutes at 90 minutes per run), against
5.7 hours measured.

On pull requests the saving is the share of pushes whose Linux twin fails,
for the four gated jobs. That share was not measured.

## What to watch after merge

- Queue time of `macOS suites` runs on main: `createdAt` to the first job's
  `startedAt`. It should fall from hours to under one run length.
- The number of queued runs across the four workflows listed under "The
  problem". If it stays high, the demand is pull requests; see "Tuning".
- That a main push while a run is in progress leaves exactly one waiting
  run, and that a third push cancels the waiting one and not the running
  one.
- Gaps: the newest main commit should have a `sessions (macos-latest)` job
  within a day.
- Wait times in the other repositories of the account.

## Tuning

- **Fewer macOS runs on main.** Remove `push` from `macos.yml` and rely on
  the nightly run and dispatch. Coverage then lags by up to a day.
- **Fewer macOS runs on pull requests.** Narrow the `paths` of `macos.yml`,
  narrow the path filter of `dashboard-sessions.yml`, or gate `macos-check`
  (above).
- **Keep every waiting run.** `queue: max`. Not recommended: it restores the
  backlog. The test refuses it.
- **More capacity.** A larger hosted plan or a self-hosted macOS runner
  changes the limit itself. Batching still applies.

## Rolling back

Revert the commit that introduced this document. It carries the workflow
changes, the regenerated `scripts/ci-contract.json` and the tests together,
so the revert is consistent. No repository setting was changed, so there is
nothing to undo outside the tree.

After any later edit to a workflow, run `python3 scripts/ci-contract-sync.py`
(needs PyYAML) and `python3 scripts/tests/ci_contract_test.py`.
