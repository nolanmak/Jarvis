# Autoship production rollout

This is a procedure, not a deployment receipt. Do not infer completion from
transport-only proofs or fixture tests. Record actual evidence in a private copy
of [the receipt template](rollout-receipt.template.json); unknown fields remain
null. Never put credentials, whole environment dumps, or provider payloads in
that receipt or public issue comments.

## Acceptance before rollout

Record final integration head, hosted CI, and independent review. Require actual
fresh issue → scoped acceptance → guarded builder/tools → committed verifier →
three-role review, seeded defect rejection, and source-less adopted-PR recovery
on the intended packaged boundary. Native Codex final adjudication must resolve
contradictions with exact evidence bindings while mandatory CI remains binding.

Direct Codex/Claude and routed-provider inference/continuation proofs establish
only their recorded transport scope. They do not prove full guarded MCP execution
or issue-to-main behavior. At preparation, full-pipeline proof was still pending;
replace that status only with its terminal artifact, never an in-progress handle.
Real credential rotation followed by a fresh, distinct native conversation also
remains required before claiming durable refresh support. See the
[version-pinned Codex refresh protocol](provider-refresh-protocol.md) for request
and optional-response-field semantics; source evidence is not a live proof. Read-only credentials
must remain unchanged. Enabling `--allow-auth-refresh` is an explicit additional
service-token grant and does not waive rotation/serialization/failed-refresh
recovery acceptance. Do not describe read-only continuation as a refresh proof.

## Preserve state and stage artifacts

1. Read the actual daemon/updater unit identities from the installation and
   updater configuration. Record safe service properties, existing drop-in
   hashes, deployed executable hash and build stamp. For the current default:

   ```sh
   systemctl --user show augmentagent.service --no-pager \
     -p MainPID -p ExecStart -p FragmentPath -p DropInPaths -p ControlGroup \
     -p Delegate -p DelegateSubgroup -p MemoryMax -p TasksMax -p CPUQuotaPerSecUSec
   ```

   Do not dump `Environment` or authentication files. Observe resource settings,
   rather than treating the previous 10 GiB/2048-task installation as permanent.
2. Once the managed storage lease is available, use the installed CLI:

   ```sh
   augmentagent deploy snapshot --label autoship-1598-rollout
   ```

   Record its snapshot ID and manifest hash. Use `deploy pin NAME --reason TEXT`
   if retention needs an explicit rollback dependency. Do not make raw database
   copies or unregistered backup directories. This snapshot covers its declared
   database/binary scope, not arbitrary external provider configuration.
3. Provision a stable owner-private production profile outside every repository
   and worker root. The following placeholders must be replaced by reviewed
   paths; none is an inferred credential or destination:

   ```sh
   /usr/bin/python3 scripts/provision-native-vm-probe.py \
     --directory STABLE_PRIVATE_ROOT --runtime-config REVIEWED_RUNTIME_JSON \
     --provider codex --native-executable EXACT_CODEX_EXECUTABLE \
     --auth-file EXPLICIT_AUTH_FILE --gateway-policy REVIEWED_CODEX_ROUTE_JSON
   /usr/bin/python3 scripts/provision-native-vm-probe.py \
     --extend-policy STABLE_PRIVATE_ROOT/policy.json --provider claude \
     --native-executable EXACT_CLAUDE_EXECUTABLE \
     --auth-file EXPLICIT_AUTH_FILE --gateway-policy REVIEWED_CLAUDE_ROUTE_JSON
   ```

   Include only proven intended providers. Routed profiles require explicit
   `--environment-key NAME` entries and exact reviewed routes. Do not copy a
   temporary probe policy with temporary state paths into production. Retain
   the stable `state_root`, prior immutable runtime generations until runs drain,
   profile/runtime/executable hashes and existing grants. Extension refuses
   conflicting runtime bytes; resolve through a separately validated runtime
   upgrade rather than overwriting active artifacts. Do not copy a host home.
4. Once the supported installer revision is in the canonical deployment checkout,
   explicitly select the stable policy for both services:

   ```sh
   AUGMENTAGENT_NATIVE_VM_POLICY=STABLE_PRIVATE_ROOT/policy.json \
     scripts/ensure-autopr-worker.sh
   ```

   Run this from the canonical deployment checkout, never a task worktree (the
   installer binds the worker to its repository). It writes the private shared
   `autoship-native.env` selection, preserves existing daemon environment files
   and resource limits, and installs both service bindings without restarting
   them. A staged selection is not evidence that running processes use it.

## Protection, normal update, and readback

5. Re-read effective main rules and legacy protection. Apply the reviewed
   [protection proposal](main-protection-rollout.md) only after checking it
   against current settings. Preserve existing ruleset25861241 and any newer
   guards. Never replace an existing policy blindly. Required CI must be strict
   and enforced for the actor; no CodeRabbit or comment-only Claude approval is
   required. Record policy readback, including required app/context identities.
6. After the approved commit reaches main, allow the installed updater timer to
   run, or start its existing oneshot unit (default
   `systemctl --user start augmentagent-update.service`). Its normal
   `scripts/check-for-updates.sh` build, `configure-run-resources.sh --install`,
   guarded restart, executable verification and build-stamp write must complete.
   Respect live-work/resource deferrals; never erase the stamp, override
   `ExecStart`, use `--apply`, or force a daemon restart to bypass them.
7. Run `AUGMENTAGENT_RESOURCE_UNIT=ACTUAL_DAEMON_UNIT
   scripts/configure-run-resources.sh --check` after restart. Read back delegation,
   daemon subgroup, unchanged memory/task ceilings and preserved stricter CPU
   quota. Verify the new PID's `/proc/PID/exe` resolves to the canonical checkout
   release executable, its hash matches the built artifact, and `built-commit`
   matches the intended deployed head. A still-old PID/stamp is a pending update,
   not success. Check only boolean presence/value equality for resource/native
   policy keys in the process environment; do not log unrelated values.
8. Retain actual protected per-run admission/limits, model-dispatch accounting,
   audit health and descendant cleanup receipts on the deployed service. Verify
   unavailable capacity stays unpaid before dispatch and resumed workflows keep
   their original bindings. Unit readback alone does not prove a native run.

Record daily issue-to-main consistency, backlog progress and scheduled-email
restart/retry observations separately. These are longer-window acceptance, not
implied by one successful rollout or transport call. If rollback is required,
use owned deployment artifacts and the normal guarded deployment path; retain
pending workflow/runtime evidence and do not introduce an executable override.


## Red-main repair diagnostics

A red-main repair names failed required CI, without assuming that missing Rust
test names mean compilation failed. Its bounded excerpt uses GitHub's failed
steps for each verified job, rather than successful setup/tests or post-job
cleanup. Check names, job identities and links stay with their diagnostic text.
Missing logs remain explicitly unavailable; they never change a failed verdict.
The public excerpt is limited to 2,500 bytes, with shared space for up to eight
failed jobs and an explicit omitted-job count beyond that. Oversized excerpts
retain both ends and mark truncation; inspect the job link for full evidence.

Changing diagnostic wording does not replace an existing marked repair issue
for the same full main SHA. Existing requests, owner holds and accounting remain
attached to that issue. Lines rejected by the public-report privacy check are
replaced with an explicit withholding marker. Full-report validation still gates
issue publication; withholding diagnostics never turns a failed check green.

## Review-held triage

Read the workflow's current state before requesting another attempt:

```sh
augmentagent autopr status --workflow WORKFLOW --json
```

| Recorded reason | Meaning and recovery |
| --- | --- |
| `no-reviewer-capacity` | Reviewer selection found no eligible serving provider. Inspect the declared providers and cooldowns. |
| `review-evidence-budget` | Typed evidence collection or request limits were exceeded. Decompose the evidence within the existing bounds. |
| `review-recovery-required` | A selected review failed to complete. Inspect the protected controller error and repair its recorded cause before retrying. |
| `review-main-advanced` | Main advanced outside the captured candidate. The original workflow queues integration and fresh verification with a five-minute backoff. Automatic selection recognizes this dependency wake within the same day, and the short queue poll notices eligible work without requiring a CLI job. Existing owner holds and unresolved operations still prevent dispatch. |

Initial acceptance-input waits retain their recorded execution context when only
the known environment's `upstream-main` value changes. An unrelated main merge
does not repair the original verifier. Compiler, Cargo.lock, readiness-policy,
owner-request and candidate changes still pass through their existing admission
checks; other readiness dependencies retain their upstream wake. Unknown producer
shapes keep the existing exact-identity handling. Recovery evidence, owner pauses,
charges and prior results are preserved. This does not rewind an already reclaimed
episode or silently restart an administratively paused workflow.

[Initial verifier budget references](initial-verifier-budget-reference.md) also
preserve a spent episode across the crash before its stable hold is saved and a
controller rollout. The primary issue frontend replays the original scoped
decision and checks exhaustion before paid readiness/scoping. Missing custody
remains an evidence-recovery hold; an older accounting reference is not approval.

[Initial verifier correction feedback](initial-verifier-correction-feedback.md)
uses authenticated private predecessor evidence for fresh corrections while
keeping public errors safe. Completed corrections replay before new inspection;
missing custody holds without another paid correction.

Private progress retains the typed review blocker when a worker wrapper finishes.
A resume acknowledgement is still intent, and can wait for native retirement or
another admission guard. If a format correction remains incomplete, inspect the
protected role/group/validation diagnostic before another paid attempt. The
controller can reuse already-captured candidate and pinned source in that same
bounded correction; the two-observation limit remains unchanged. Diagnostics do
not establish failed-result replay or independent approval.

A review hold does not establish whether model work was billed. Inspect the
workflow's resource counters and confirmed-merge allowance separately. Historical
hold reasons remain historical records; a new deployment does not rewrite them.

Hosted APT setup requests IPv4 on hosted runners and retries a confirmed Ubuntu
mirror DNS failure once against
`https://mirrors.edge.kernel.org/ubuntu/`, using the runner's Ubuntu suite and
archive signature keyring. Temporary source options apply only to that retry;
host DNS and source files stay unchanged. Signature, lock, package and subsequent
fallback failures remain failures. The installer is part of the controller's
pinned CI policy, so changing it requires the normal controller rollout.

After repairing an internal execution failure, authenticated `autopr resume
--workflow WORKFLOW` can queue recovery of the preserved attempt. Use the
installation's native/resource policy selection; an unconfigured shell can
report `policy-missing` while the services have a valid selection. An accepted
resume can still require runtime retirement reconciliation before execution.
Acceptance, cleanup, model progress, and a confirmed merge are separate results.
Preserve unrelated owner pauses and inspect the resulting status.

Both fresh-issue selectors consult that same owner control using the canonical
repository/issue identity before triage. They skip paused issues and consider
eligible peers without changing pauses, candidates, history or resource charges.
An all-paused inventory is idle; a supported owner resume restores selection
eligibility. This free read does not admit execution: on the primary route, the productive
claim still checks owner controls atomically, including a pause arriving after
selection. The legacy configured multi-repository route currently has only the
selection filter; #2056 owns its missing durable claim/model-admission integration.
Primary-route claim tests do not prove that configured execution is fenced.

Primary automatic selection also skips authors who fail the existing owner,
write-association or explicit-author allowlist policy. It continues through the
complete inventory to authorized peers without commenting on or labeling those
untrusted issues. They still need explicit owner authorization; neither a bot
identity nor a label grants it. The final execution trust guard remains in place,
and the configured legacy approval policy is unchanged.

The `autoship-manual` issue label routes engineering recovery work outside both
automatic fresh selectors. They skip it before triage and continue to ordinary
peers. This is a routing choice, not a failure, permission, workflow registration
or teardown receipt. Remove the label to restore normal selection eligibility;
all existing authorization, owner controls and execution gates still apply.
Pause already-active repair workflows through `autopr pause`; labeling alone
does not stop them. Keep remaining engineering/acceptance work open and tracked.
Do not use `agent-gave-up` for this routing choice: that label reports failures.

Automatic PR adoption and resume also inspect the PR's labels and its linked
source labels before recording ownership. The same routing check runs again at
automatic workflow admission, parent retargeting, resume publication and
merge-sweep mutations. A late routing denial preserves local work and restores
this turn's ready transition only while the exact remote PR remains owned.
Missing, malformed or saturated PR label/source observations defer that candidate
and leave eligible peers available. Existing pending remote effects still reconcile. Explicit
authorized CLI/Discord targeting retains its own route; a routing label grants
no repository access and cannot clear an owner pause. Labels are remote routing
observations, not a linearizable stop signal for an already-active turn: use the
supported pause command to stop active repair work.

The `ci-agent` label means "owned by another agent": the CI agent files those
issues from CI failures and fixes them through its own pull requests. It goes
through the same routing check as `autoship-manual`, at every point above:
both fresh selectors skip the issue and continue to ordinary peers, and a PR
that carries the label, or whose linked source issue does, is not adopted,
resumed, retargeted, published to or merged automatically. A PR on a
`ci-agent/` head branch counts as the CI agent's even without the label. The
skip is silent: no comment, no label change, no `agent-gave-up`, and the
attempt cap does not close such an issue out. `autopr readopt --issue` refuses
a `ci-agent` issue; other explicit authorized targeting keeps its own route, as
for `autoship-manual`. Removing the label restores normal eligibility.
Unlike an `autoship-manual` PR, which the [stale PR sweep](stale-pr-sweep.md)
picks up and finishes once it sits idle, a CI agent PR is never swept.

Reviewer stand-down and completed-source retirement recheck routing before
dispatching labels or a PR close. A label already dispatched remains observed
state; a later manual/unknown route stops the close. Source retirement also
honors issue/PR owner pauses for explicit commands. Already-closed remote PRs
remain observable without dispatching another close.

At productive admission, a candidate that still equals its trusted adopted PR
head can retain an `adopted_publication_admitted` observation under the fenced
workflow. This is not a Push operation or review/execution approval and changes
no original charges. Retained-head recovery uses it only when no automation
Push exists; any actual Push takes precedence. Alias, identity, due/idle,
pause, pending-effect and Git-ancestry checks still apply. An already-different
local head cannot create this original publication fact retroactively. Missing
historical evidence stays held rather than acquiring a fabricated receipt.

A due `verify` / `verification_infrastructure_retry` / `retry_verification`
checkpoint remains eligible despite a same-day attempt marker. This requires an
idle, unpaused owned candidate, no pending owner input or remote mutation, and
the same published head or an authenticated retained unpublished head. The
existing backoff and all original charges, review/CI requirements and allowance
remain intact. Other input holds do not gain a blanket retry.

The precise `held` / `automatic_pr_routing_held` / `retry_automatic_pr_routing`
checkpoint follows those same due/idle/ownership/input/effect guards. Current
manual labels still exclude it before adoption; after removal, a same-day marker
cannot strand its retained work. An unknown routing read remains an unpaid hold.

A fresh-selection `owner-control-unavailable` hold means the existing protected
control state or canonical identity could not be read reliably. It is unpaid;
inspect the configured state and its access rather than treating unknown state
as permission or clearing owner controls. A missing database for a new
installation is different: free selection may consider new issues without
initializing a database or registering workflows.

## Capacity waits in health readback

After verifying the deployed build and worker, run:

```sh
augmentagent autopr-health --json
```

`resource-capacity-waiting` or `native-capacity-unobserved` is an ALERT for active durable
`resource_capacity` / `await_capacity` checkpoints. A running worker, recent
manual merge or provider-hold warning does not clear it. Owner-paused, held,
terminal and diagnostic-only workflows are excluded. The count describes the
persisted wait; available capacity still needs normal worker reconciliation.

`capacity-state-unavailable` is an ALERT when the running worker's effective
configuration or selected workflow store cannot be verified. Health reads the
worker's private process-bound post-bootstrap receipt and opens that workflow
store read-only, using the same selected database and daily cap for capacity and
merge accounting. Missing or stale evidence does not select or create another
workflow database. Capacity ALERTs make the command exit 1. Native retained-state measurements are descriptive storage observations, not host-memory sizing or execution authority.

Health observation does not claim, wake or prune workflows or spend shipping
allowance. Inspect the worker's selected capacity and ownership evidence through
its configured delegated resource context. A readiness probe from an ordinary
shell may lack delegation without proving the worker lacks it. Restore supported
capacity or complete verified ownership recovery; preserve owner holds, retained
sessions and budgets while the underlying cause is unresolved.


## Observed deployment, 2026-10-26

The normal updater deployed `c17ef74eefea6be6324778fad3522150c356902a`
at 20:32:01 UTC after the active workspace gate ended. Its log records daemon
PID 2377891 replaced by 3004552 and the build stamp written. Readback confirmed
`Delegate=yes`, `DelegateSubgroup=daemon`, CPU quota 4s, MemoryMax 10737418240,
and TasksMax 2048. The running executable resolved to the canonical release
artifact; both SHA256 values were
`ad7831c2a25d1e8aaacdc8a927b98aea7030456691ea005ca3f2f9ff5fad92e6`.

This establishes deployment of PR #1603 and resource-unit configuration only.
The stable native policy remained staged, not selected by the daemon, and
shared local/GitHub CI PR #1616 was still under validation. Protected native
issue-to-PR acceptance and sustained autonomous shipping remain outstanding.

Terminal stand-down checks both issue and PR identities, including their
protected alias, before bookkeeping and before each write. Owner pauses,
follow-up input and uncertain remote effects hold automatic and explicitly
targeted stand-down alike. A reason comment already dispatched does not license
a later terminal label when routing or those controls change. Fresh issue pushes
recheck linked claims before a new intent and again before dispatch. An existing
uncertain push can still observe an already-published matching remote head;
that observation neither sends another push nor starts model work. Retry hints
also retain the workflow's source identity when closing references change.

Automatic inventory is checked against its protected PR alias/source identity
before persisting mutable metadata or selecting an unattempted linked issue.
A changed or removed issue reference cannot redirect an existing issue workflow.
Resume also checks owner/follow-up and remote-effect controls before recording
its same-day attempt marker; a free hold cannot suppress later paid work.

Fresh publication performs its final claim/routing and binding checks before
creating a new Push intent. Known routing denials leave no new pending effect.
The early fresh dedup path and normal publication reconciler can observe an
existing idle Push whose exact head is already on its protected remote ref.
That completion fences generation, active lease, branch, binding and owner
controls without claiming a turn or changing attempts, charges or checkpoints.
A missing/different remote head retains the original uncertain operation. This
observer never creates a PR or pushes. Post-publication review, parked-PR and
source notes each recheck routing and live owner controls before their write.

That same automatic selection boundary also excludes protected owner pauses,
follow-up waits, active leases, future eligibility and pending remote effects.
Such candidates yield to eligible peers without changing the attempt ledger or
rewriting adoption facts. Removing a routing label does not clear those controls.

Linked-resume round, review, QA, verification-failure and exhausted-round notes
also recheck current routing and protected controls at each write. A successful
Push does not authorize its following round note if routing changed during the
Push; the genuine Push observation remains retained.

Free Push recovery binds one effective `origin` push destination to the protected
GitHub repository. It does not infer that identity from the fetch URL. Ambiguous,
foreign or unsupported destinations retain the pending effect. The matching
repository ref is read through the authoritative GitHub API, so applying Git URL
rewrites a second time cannot redirect the observation. A missing ref yields to
peers; service and rate-limit failures retain effects and stop the batch.

The bounded raw Push scan advances a separate derived per-repository cursor even
when rows are paused, malformed or have a different head. Later retained effects
therefore receive observation without claiming a workflow, resetting accounting,
erasing an uncertain operation or clearing owner controls. Receipt completion
still rechecks the original protected workflow facts atomically.

New note dispatches check the protected owner pause and pending-input controls
immediately before the write, after any preceding GitHub read or Push. This is
separate from the lease/binding guard used to retain genuine completion receipts:
a completed Push stays observable after a pause even though its next note is
refused. The fresh CodeRabbit observation uses the same note control boundary.
An unresolved PR number holds for reconciliation without writing by branch
selector. Optional comment timeouts/failures remain advisory after authorization.

A bound Push intent now retains its effective Git destination and original ref
atomically with the operation. Recovery reads that original pair even after
remote configuration or workflow branch metadata changes. It never relabels an
unknown legacy pending Push; completed legacy evidence remains historical.
Destination/ref metadata participates in the immutable operation identity and
is rechecked when recording a positive observation.

The actual Git transport still uses origin. A private pre-push wrapper rejects
any different resolved destination, then executes the original pre-push hook
with unchanged arguments/stdin and the parent's Git configuration. Before
a new Git dispatch, required CCAT validation checks the configured hook before
creating its intent. Network
observations use the verified GitHub Git-data API; local repository observations
read Git metadata directly, avoiding a second URL rewrite. Empty or multiple
push destinations are configuration holds, not uncertain new operations.

A ref404 alone does not establish absence. Within each bounded observation
batch, a successful Git-ref read from the same repository establishes Git-data
access; otherwise the controller requires a valid main-ref observation. An
inaccessible main ref, service error or rate limit stops the batch and preserves
all effects. An authorized absent ref still yields to later observable pushes.

## Pinned controller release (#2468)

The auto-ship worker runs a build of a pinned commit, not main's head. Main
keeps deploying the daemon and everything else every five minutes; the worker's
binary changes only when the pin moves.

- Pin: `~/.config/augmentagent/autoship-pin` (a full SHA, or `main` to unpin).
- Build: `/mnt/build/augmentagent-autoship-pinned/{src,target,bin}`; the worker
  unit runs `scripts/run-autoship-pinned.sh` and reloads on
  `~/.local/state/augmentagent/autoship-pinned-built`, not `built-commit`.
- First deploy with no pin: the updater pins the build that deploy installs and
  copies its binary, so the rollout reloads the worker exactly as before.
- Move it: `scripts/autoship-pin.sh <sha|tag>` (must be on origin/main). It
  records the pin and starts one updater run, which builds, installs, and lets
  the worker reload at its next safe point. `scripts/autoship-pin.sh status`
  shows the pin and how far main is ahead; so does `augmentagent autopr-health`.
- Unpin: `scripts/autoship-pin.sh main`.
