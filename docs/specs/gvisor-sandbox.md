# Spec: gVisor sandbox backend for Jarvis (no nested virtualization)

Status: **v7**, 2026-12-01 (see §15 for the Stage 0b amendments). **Stage 0 results:** `stage0.md`. **Owner decision (v6): runsc runs rootful through a single root launcher (D3).** **Owner decision (v4): gVisor replaces KVM entirely, with no second backend.**
- **What changed:** v2 resolves audits A and C (`audit-A.md`, `audit-C.md`), and v3 resolves audit A2 (`audit-A2.md`). See §14.
- **Sources:**
  - facts: `~/lanes/gvisor-sandbox/facts.md` (origin/main `dbac425a`);
  - repo: `Ship-Systems/Jarvis`;
  - glossary: §13.
- **Citation abbreviations:**

| Short | File |
|---|---|
| BVM | `scripts/codex-build-vm.py` |
| NVM | `scripts/native-provider-vm.py` |
| SUP | `scripts/provider-supervisor.py` |
| GUEST | the NVM guest runner |
| GW | the native gateway |
| PROXY | `scripts/build-dependency-proxy.py` |

## 1. Problem

Jarvis runs model-written code in disposable KVM guests. Two launchers start them with `qemu -machine
pc,accel=kvm` (BVM:259-277, NVM:956):
- **BVM** for builds and tool commands, used by the bridge, the CI VM and NVM's sibling builds;
- **NVM** for native Codex and Claude sessions.

A Linux host without `/dev/kvm` can't run any protected autoship workflow. That includes the
GalaxyGate "jarvis" box, which is itself a KVM guest with no nested virtualization (facts §6).

## 2. Goal

**Replace** the KVM guest with **gVisor** (`runsc`, systrap platform) as the **only** sandbox, on every
Linux host, the Legion included. It must preserve the invariants in §4. Every existing BVM, NVM,
compute and CI-VM caller keeps its Python and Rust contract: the same results, exceptions, exit codes
and diagnostics.
- **Done means:** QEMU, the kernel, busybox, the initrd and `/dev/kvm` are gone from the code and from
  every host's config.
- **Why gVisor only (owner decision):** one sandbox, the same on every host, with no nested-virtualization
  dependency, so a cloud VM or the GalaxyGate box runs exactly what the Legion runs.
- **Cost:** the whole fleet moves to software isolation (R1). It is no longer a fallback.
- **Why the cost is small:** the sandbox matters only where autoship runs model-written code.
  - Autoship is moving off the Legion to a host that never had KVM (N6, a separate epic), so gVisor is
    a gain there.
  - On the Legion, after that move, only compute uses the sandbox (Stage 6).
  - The remaining exposure is the window where the Legion runs autoship under gVisor before the move.
    The service-user blast radius is the same on either host (R1).

## 3. Non-goals

- **N1.** Keeping KVM as a second backend or fallback. It's removed (Stage 9). There's no `backend`
  setting and no automatic detection, because there's nothing to choose between.
- **N2.** Docker, Podman, containerd or any container daemon. Only the pinned `runsc` binary is used.
- **N3.** Any sandbox network beyond loopback.
  - `--network=host`, slirp4netns and pasta are forbidden.
  - The host-loopback gateway authority (for example `127.0.0.1:20128`, facts §0.4) is reached by the
    **host** side of the gateway, never by the sandbox.
- **N4.** A macOS sandbox. gVisor is Linux-only.
  - **On macOS:**
    - the Jarvis daemon and its test suite run (the separate macOS-portability epic);
    - the D11 conformance suite skips itself;
    - protected autoship workflows and compute refuse at readiness with `sandbox:unsupported-os`.
  - **The host runner isn't a macOS sandbox:** it uses Landlock and seccomp, which are Linux-only.
  - **Trigger to revisit:** the owner wants autoship itself to run on a Mac. Options then are a Linux VM
    (Lima or OrbStack) running gVisor, or a remote Linux worker (F1).
- **N5.** Remote, cloud or auto-scaling execution (deferral F1).
- **N6.** Moving the autoship worker to another host. That's a separate epic (coupling-map blockers 2–5).
- **N7.** Pinning the build guest's userland. BVM keeps host `/usr` read-only (R2).
- **N8.** Changing native session persistence, the gateway policy, refresh checkpointing or credential scope.
- **N9.** *(Removed in v4.)* Compute is ported to gVisor in Stage 6, not left on KVM.
- **N10.** Fixing NVM's lack of a total stdout cap. It's pre-existing and backend-independent; tracked
  separately.

## 4. Invariants (what the gVisor sandbox must hold; proved by the D11 conformance suite)

| # | Invariant | gVisor mechanism | Kind |
|---|---|---|---|
| I1 | No network except the declared channel | The `command()` argv always contains `--network=none`. Builds reach packages through the same PROXY file mailbox; native reaches the network only through the same GW frames over the control channel (D4). | structural: argv test plus a conformance probe |
| I2 | No host secrets visible | Only §6 mounts exist. The worker env is built by the guest runner exactly as today. The OCI `process.env` holds only `PATH` and `LANG` (D5). No host `$HOME`. Sentry `/proc` and `/dev` are synthetic. The worker is a non-root sandbox uid and can't read sandbox-root-only paths (D3). | structural: bundle tests plus a conformance probe |
| I3 | Source isolation | BVM: the same snapshot copy, read-write at `/workspace`, with the same `snapshot.sync()`. Dependencies read-only. NVM: no source. Its `/workspace` is an empty tmpfs, as in its initrd today. | same |
| I4 | Resource limits | OCI `linux.resources` (memory, cpu, pids) enforced by rootful runsc cgroups (D6). Guest RLIMITs are set by the same GUEST code and enforced by the sentry (Stage 0 PASS). | structural: launcher-written config, plus a conformance probe |
| I5 | Disposal plus cleanup proof | SUP stays the subreaper and writes its receipt. The sentry and gofer run in their **own sessions** (A7), so SUP's `killpg` doesn't reach them directly, but they die when their runsc parent dies (Stage 0, T5). The launcher's `delete` also kills the whole sandbox cgroup. The wrapper's `sandbox-proof` (D7) needs `--root` empty **except the known `null-netns` file**, which `delete` unmounts and removes (A6). Rust checks both proofs, as in D7. | structural |
| I6 | Output caps | Builds keep the live 8 MiB cap in BVM `GUEST_RUNNER` plus the host checks. Native keeps its 2 MiB frames and 64 MiB export. | same code |
| I7 | No model dispatch before verified ready; no fallback | Same ready, admit, start handshake. Any gVisor failure maps to the existing failure paths. There's never a host fallback (D2). | structural |
| I8 | Credential refresh integrity | Unchanged: NVM host code. | same |

## 5. Decisions

- **D1. One launch module, `scripts/sandbox_backend.py` ("sandbox" below), embedded like the other
  helpers. It's the single place that boots a guest.**
  - **Interface:**
    - `prepare(spec) -> Launch`: writes the image or bundle into the caller's private dir.
    - `start(launch) -> subprocess.Popen`: starts the guest process tree. It starts the D7 wrapper. The wrapper **forks** `runsc` with the caller's
      stdio file descriptors inherited, so no copying loop is involved, and waits for it.
    - `channel(launch, process) -> (reader, writer)`: a pair of binary file objects for NVM's JSON-line
      frames. It returns the process's stdout and stdin pipes.
  - **No separate `teardown()`:** teardown is inside the gVisor wrapper (D7). `spec` is a dataclass naming:
    - the runtime config;
    - mode (`build` | `native` | `compute`);
    - entries (the existing initrd entry list);
    - mounts (§6 rows);
    - memory_mb;
    - the private dir;
    - the stdio wiring (BVM: stdout to the log; NVM: pipes).
  - **Callers:**
    - BVM `run()`, refactored once so it builds its entry list and mount list before choosing the
      sandbox. This is Stage 1's refactor.
    - NVM's launch, at NVM:956-986 today.
    - CI VM and the bridge reach it through BVM `run()`.
    - Compute, ported in Stage 6.
  - **NVM `Channel`** (NVM:390-413) is changed to wrap a `(reader, writer)` pair instead of a socket,
    since the virtio-serial socket is gone.
  - **Embedding:** `sandbox_backend.py` and `gvisor-wrapper.py` are added to **all three** embedded helper
    lists, because each one embeds BVM, which imports them:
    - `codex_tools.rs:496-500`;
    - `native_vm.rs` `HELPERS` (native_vm.rs:525-531), plus its inventory test (native_vm.rs:1075);
    - `code_mode/compute/service.rs:338`, because compute embeds BVM and uses the sandbox (D12).

    The CI-VM helper digests (`self_improve_ci_vm.rs:239-241`) are updated too.
  - **Why:** one chokepoint for booting any guest, and the stdio wiring stays the caller's own.
- **D2. gVisor is the only sandbox. No selection, no detection.**
  - There is no `backend` value anywhere.
  - Readiness doesn't probe `/dev/kvm`; it probes runsc instead (D8).
  - The v1–v3 "explicit selection versus automatic detection" question is moot: the owner chose
    gVisor-only.
  - **Why:** KISS. One isolation mechanism, one test suite, one config schema, and no fleet drift.

- **D3. Identity: rootful `runsc` through one fixed root launcher; the worker is the host service uid.**
  - **Why not rootless:** Stage 0 showed rootless single-uid runsc can't give a non-root worker write
    access to host mounts (P2 fails with EINVAL) and ignores every resource limit (A1, A4).
  - **The launcher, `scripts/jarvis-runsc-launcher.py`:** installed root-owned, mode 0755, at
    `/usr/local/libexec/jarvis-runsc`, and runnable through **one** sudoers rule:
    `<service user> ALL=(root) NOPASSWD: /usr/local/libexec/jarvis-runsc`.
  - **It accepts exactly three verbs:**
    - `run <bundle-dir> <id>`;
    - `kill <id>`;
    - `delete <id>`.
  - **It refuses:**
    - any bundle dir that isn't a non-symlink path under the caller's
      `~/.local/state/augmentagent/sandbox/` and owned by the calling uid (from `SUDO_UID`);
    - any `config.json` that fails the D5 schema check, which it re-validates itself, so it never
      trusts the caller;
    - any id that isn't 16 hex characters.
  - **Its own config:** it never trusts the caller's `runtime.json`. It reads the root-owned
    `/etc/jarvis-runsc/config.json`, mode 0644, which holds `gvisor_dir` (it runs
    `<gvisor_dir>/runsc`), `memory_mb_max` (default 4096) and `pids_max` (512). It clamps the bundle's
    memory to `512..memory_mb_max`.
  - **Mount sources:** it refuses any mount source that isn't owned by the calling uid, except the
    fixed read-only system paths `/usr` and `/etc/alternatives`. Every writable mount gets
    `nosuid,nodev`.
  - **Root writes:** sandbox root is real host root on writable host mounts, because rootful has no
    user namespace. The guest runner therefore never writes to a host-backed mount as root: it drops to
    the worker before touching `/workspace`, `/build-cache` or `/ci-runtime`. A conformance check
    asserts that no root-owned or setuid file appears in any writable mount after a run.
  - **Fixed state:** it sets every runsc flag itself (§4 I1, D6, D9). It uses `--root /run/jarvis-runsc/<uid>/`, never a caller path, and has no shell, no env passthrough and no other verbs.
  - **Identities:**
    - The worker is **the host service uid** (the same as today's KVM guest, BVM:150-155). Files it
      creates on host mounts are owned by the service user, so `snapshot.sync`, `rmtree` and the cache
      work unchanged.
    - Sandbox root is root inside the sandbox only.
    - The guest runner drops to the worker with `no_new_privs`, as today.
  - **Stage 0 rootful results:** P1, P2 and P4 pass (`stage0.md`). P5 is reworded: the guest runner's
    chown on host-backed mounts is **not needed** (files are already worker-owned), so it's skipped.
  - **Writable host mounts:** the v5 `a+rwX` and umask-000 workaround is removed. Modes stay as today.

- **D4. The native control channel is the gVisor init's stdin and stdout.**
  - The OCI process is the native guest runner, running as sandbox root. Its stdin and stdout carry the
    existing JSON-line frames.
  - **stderr goes to `DEVNULL`,** matching today's QEMU stderr. The guest may hold credentials, so its
    diagnostics travel only as the existing allowlisted frames.
  - **Exit:** the guest runner exits **0** after it sends its `exit` frame. The command's own exit code
    travels in that frame, as today. That keeps NVM's "nonzero QEMU exit means shutdown failed" rule
    valid.
  - **Boot deadline:** NVM's existing 30 s connect-or-boot deadline applies to the first frame arriving
    on stdout.
  - The runner gives the worker fresh pipes, never the init's stdio. So the channel is root-only by
    construction, replacing the root-owned `/dev/vport*` check (GUEST:90-100). The guest runner selects
    stdio, the only transport under gVisor.
  - BVM has no stream channel. It keeps the file mailbox and `outcome.json`. Its gVisor stdout goes to
    the same log file SUP gives QEMU today.
- **D5. The image is an OCI bundle built from the existing entry list.**
  - `oci_bundle(entries, mounts, mode) -> (config_path, rootfs_dir)` is pure apart from writing into the
    private dir.
  - **Rootfs:** a dir with mode 0755 inside the 0700 private dir. It holds the initrd entries except
    those dropped below. It sets OCI `root.readonly=false` with a gVisor in-memory overlay (`--overlay2=root:memory`). Stage 0 showed `readonly=true` turns the overlay off (A3), and the overlay never writes back to the host copy,
    so the guest runner's writes to `/etc/passwd`, `/etc/group`, `/etc/hosts` and `chown('/cargo')`
    succeed in memory and vanish at exit.
  - **Dropped entries:** `dev/console`, busybox and its applets, kernel modules, `/init`.
  - **OCI process:** `["/usr/bin/python3","-I","/guest.py"]` (build) or the native runner path (native),
    run as uid 0. `process.env` is `PATH=/usr/bin:/bin` and `LANG=C.UTF-8` only; the runner builds the
    worker env exactly as today.
  - **Mounts:** exactly §6. Read-only shares use `["ro","nosuid","nodev","bind"]`.
- **D6. Limits: OCI `linux.resources`, enforced by rootful runsc through cgroups.**
  - `memory.limit = (memory_mb + 64) MiB`. The 64 is the sentry and gofer overhead, about 61 MiB
    measured in Stage 0, T3.
  - `cpu.quota = 200000`, `cpu.period = 100000` (2 CPUs, matching KVM `-smp 2`).
  - `pids.limit = 512`.
  - The launcher writes these. They aren't caller-controlled beyond `memory_mb` from the validated
    `runtime.json`.
  - At the cap, the guest is OOM-killed inside its own cgroup, with the same effect as a KVM guest
    running out of `-m`.
  - **Still to verify (T8):** whether `runsc --cgroup-parent` can sit under the caller's run-resource
    scope; if not, under a fixed `jarvis-sandbox.slice`.

- **D7. Cleanup: the wrapper deletes the sandbox and writes a proof. Rust checks it next to SUP's receipt.**
  - **Process trees:**
    - build and compute: `caller → SUP → wrapper → runsc (+ sentry, gofer)`;
    - native: `SUP → NVM → wrapper → runsc (+ sentry, gofer)`.
  - **The wrapper (`scripts/gvisor-wrapper.py`):**
    1. Forks `sudo -n /usr/local/libexec/jarvis-runsc run <b> <id>`, where `<id>` is a random 16-hex per launch.
    2. Forwards SIGTERM as `jarvis-runsc kill <id>`, and waits.
    3. Runs `jarvis-runsc delete <id>`, which kills everything, unmounts the namespace mount and removes the state.
    4. Asks the launcher (`delete` exit 0) and checks `/run/jarvis-runsc/<uid>/<id>` is gone, then writes `<private dir>/sandbox-proof`, mode 0600,
       holding exactly `sandbox-deleted
`.
    5. Exits with runsc's exit status, unchanged.
  - **Kill paths** (SUP's `killpg(SIGKILL)`, or NVM's terminate-then-3 s-kill):
    - SUP's subreaper still reaps every host descendant, sentry and gofer included, so SUP's receipt
      stays true. But the wrapper can't write the proof, and `runsc-root/` may hold stale state.
    - The **Rust caller** treats a missing proof as `CleanupUnverified` and keeps the private dir. Its
      existing retention and cleanup path removes it later; `runsc-root/` is plain files once no
      process is alive. No caller tries to "reap" from inside a killed tree.
  - **Who checks:** the Rust side, which already validates SUP's receipt after SUP exits
    (process_tree.rs supervisor-receipt check), also validates `sandbox-proof`.
    - BVM's Python check is the same: after SUP exits, it requires both files.
    - NVM can't see SUP's receipt, so Rust does that check for native sessions.
    - `cleanup_unverified` is added to NVM `entry()`'s allowlist of failure classes.

- **D8. Readiness probes the gVisor sandbox.** This fixes the gap that only `doctor` checks KVM
  (facts §3).
  - `runtime::preflight` (native_runtime_readiness.rs) gains `sandbox:<status>`, also shown in
    `autopr readiness --json` and `doctor`.
    - The statuses, in order, are:
      - `unsupported-os`, on non-Linux;
      - `config-invalid`, wrapping any D9 `build-config-*` status;
      - `launcher-unavailable`: `sudo -n /usr/local/libexec/jarvis-runsc` isn't permitted, or isn't root-owned;
      - `smoke-failed`;
      - `ready`.
    - **Smoke test:** `python3 -I <embedded sandbox_backend.py> --smoke <runtime.json>`.
      - It runs a tiny bundle and checks P1, P4 and loopback-only networking.
      - It's cached in `~/.local/state/augmentagent/sandbox-smoke.json`, keyed by `gvisor_manifest`, `launcher_sha256`, the
        kernel release, the `runtime.json` digest, the digests of the embedded `sandbox_backend.py` and
        `gvisor-wrapper.py`, `unprivileged_userns_clone` and `apparmor_restrict_unprivileged_userns`. The cache expires after 24 h.
  - Any non-ready status blocks dispatch with `native-runtime:sandbox-<status>`.
  - **Scope:** the probe runs only where `runtime::preflight` already runs, which is protected workflows
    with a native VM policy. Hosts without that policy, such as the host-runner setups, are unaffected.
    On macOS, `unsupported-os` is reported **only** where preflight runs, which is where a native policy
    exists. Otherwise nothing changes on macOS (N4).
  - **`doctor`:** its KVM check (`check_build_vm`, doctor.rs:1409-1664) is replaced by this probe.
- **D9. `runtime.json` schema v2: the gVisor keys replace the QEMU keys, the same in both validators.**
  The validators are `Runtime.load` (BVM:83-114) and Rust `verify_build_config`
  (native_runtime_readiness.rs:128-182).
  - **Required:** `"version": 2`, `gvisor_dir` (absolute; holds `runsc` plus `gvisor-bin/`),
    `gvisor_manifest` (a JSON map of relative path → sha256 for **every** file in `gvisor_dir`, because the sentry runs from
    `gvisor-bin/gvisor_sentry`, A5), `launcher_sha256` (of `/usr/local/libexec/jarvis-runsc`), and
    `memory_mb`.
  - Every pinned file must be owned by root, with no group or other write bit (the same rule
    as QEMU's artifacts today, BVM:107-111). It's hashed at readiness and by `Runtime.load` on every
    launch.
  - **Dropped:** `data_dir`, which was QEMU firmware-only.
  - **Optional:** `toolchain registry cargo_git ort_cache`.
  - **Forbidden:** `qemu kernel busybox firmware library_dir module_dir modules`.
  - **Version 1 (QEMU) is rejected** with `build-config-version-unsupported` after Stage 9. During
    migration (Stages 1–8) both versions load.
  - **New status strings:** `build-config-gvisor-mismatch`, `build-config-launcher-mismatch`,
    `build-config-version-unsupported`. D8
    reports them as `config-invalid`.
  - **Rollout:** deploy the code that accepts v2, then switch each host's config, then delete v1
    support (Stage 9).
  - **During migration (Stages 1–8):** the config `version` alone picks the launch path. `1` is today's
    QEMU code, untouched; `2` is gVisor. That's the only switch, and Stage 9b deletes it along with v1.
    It's not run-time detection: a host runs exactly what its config says.

- **D10. The build cache on gVisor: a per-session directory owned by the bridge, as the image is today.**
  - Today the bridge's per-session scratch owns one ext4 image per session (`codex-tool-bridge.py`
    ~225-260, ~2480), with a 12 GiB per-session budget, 20 GiB headroom and 24 GiB total. Under
    gVisor the same scratch owns a **directory**, `<scratch>/build-cache/`, with the same budgets.
  - **Checks:** before launch, a bounded walk. It follows no symlinks and stops at 2 M entries or 30 s,
    and treats either stop as over budget. Over budget raises the existing
    `JARVIS_READINESS:build_cache_full`.
  - **Reset:** a session over budget after a run has **its own** directory reset with `rmtree`. Other
    sessions are never touched.
  - **CI adapter:** `ci-build-vm.py` directory mode runs `rmtree` instead of `mke2fs`, and discard is a
    no-op.
  - **R3:** no hard cap is enforced *during* a single run.

- **D11. One conformance suite: `scripts/tests/sandbox_conformance_test.py`.**
  - It selects with `JARVIS_TEST_SANDBOX_CONFIG=<runtime.json v2>`. It replaces `JARVIS_TEST_VM_CONFIG`,
    and the existing KVM-gated `BuildVmTests` cases move here.
  - **Core cases** use only `/usr/bin/python3` and `sh`, so they run on any provisioned host: I1, I2,
    P1–P4, I5, I6 (output cap), exit status and deadline, and post-timeout writes.
  - **Cargo cases** are skipped unless the config declares `toolchain`.
  - Skipped when the variable is unset, so normal CI stays green without runsc.

- **D12. Compute is ported to gVisor (Stage 6).**
  - **Today:** compute's launcher (`code-mode-compute.py:357-380`) boots its own guest program
    (`code-mode-compute-guest.py`) over a virtio console, with a read-only cache drive.
  - **Under gVisor:**
    - It calls `sandbox.prepare(mode="compute")`, `start` and `channel`, with stdio as the channel,
      the same as NVM under D4.
    - Its guest program is the OCI process, and its read-only cache becomes the `/ort-cache` bind
      mount (§6).
    - Its guest exits 0 after its result frame, and its stderr goes to DEVNULL.
    - Its wire format and output cap are unchanged.
  - **Process tree:** `compute → SUP → wrapper → runsc`. Its limits come from OCI `linux.resources`, like every other
    launch (D6).
  - **D12a. Dependency preparation on gVisor (#3135).**
    - **Cache format:** a 0700 per-session cache dir, as in D10, made by the compute helper as the service user. Each
      environment is `<cache dir>/envs/<id>/site`, and no ext4 image is used. The same bounded walk and budget apply
      before a preparation, and the dir is reset if it ends over budget.
    - **Isolation:** the sandbox never sees the cache dir. The host makes a per-run staging dir holding only
      `envs/<id>`, owned by the service user and 0700, and binds it rw at `/cache`. The proxy mailbox is bound
      rw,noexec at `/root/control`. Sandbox root creates and chowns nothing on either mount; the worker installs.
    - **Sealing is host-side.** Once SUP's receipt and `sandbox-proof` both hold, the helper does a bounded walk as
      the service user. It refuses links, special files and foreign owners, and it holds the byte budget. It sets
      dirs and executables to 0555 and other files to 0444, reads `lock.json` with the old bounds, then renames the
      tree into `<cache dir>/envs/<id>`.
    - **Execution** still sees the whole cache dir read-only at `/ort-cache`.
    - **Tmpfs:** compute's `/tmp` (128m), `/home/worker` (16m), `/work` (256m, 0700) and `/outputs` (64m, 0700) are
      sized like the KVM guest's, in both phases.

## 6. Mount table (gVisor bundle)

| Guest path | Source | Access | Used by |
|---|---|---|---|
| `/` | rootfs dir (D5) + in-memory overlay | ro base | build, native |
| `/usr` | BVM: host `/usr`; NVM: manifest-pinned `guest_runtime` | ro, nosuid, nodev | build, native |
| `/etc/alternatives` | host `/etc/alternatives` | ro | build (A2: without it `cc` isn't found) |
| `/workspace` | BVM snapshot copy, worker-owned (D3) / NVM: tmpfs | rw, nosuid, nodev | build / native |
| `/root/control` | private control dir, 0700 | rw, noexec | build |
| `/toolchain`, `/cargo/registry`, `/cargo/git`, `/ort-cache` | `runtime.json` paths | ro | build |
| `/workspace/<rel>/node_modules` | dependency roots (≤16) | ro | build |
| `/ci-runtime` / `/ci-git-objects` | CI state / CI objects | rw, nosuid, nodev / ro | build (CI) |
| `/build-cache` | the per-session `<scratch>/build-cache/` (D10) | rw | build |
| `/native` | `<launch>/provider/` | ro, nosuid, nodev | native |
| `/ort-cache`, compute cache | compute's cache dir | ro | compute (execution) |
| `/cache` | per-run staging holding only `envs/<id>` (D12a) | rw, nosuid, nodev | compute (preparation only) |
| `/root/control` | private proxy mailbox, 0700 | rw, noexec | compute (preparation only) |
| `/tmp`, `/home/worker` | tmpfs (`/home/worker` seeded by GUEST:213 code) | rw | build, native |
| `/tmp`, `/home/worker`, `/work`, `/outputs` | tmpfs: 128m, 16m, 256m (0700), 64m (0700) | rw | compute |

Compute's preparation rows come together, only in compute, and never with `/ort-cache`. The launcher
accepts a compute-only row (`/work`, `/outputs`, `/cache`) only in that compute shape.

No other mounts. `oci_bundle` rejects any other mount, a writable `/usr`, and a writable rootfs base.

## 7. Accepted risks

- **R1. Software isolation (gVisor), weaker than KVM hardware isolation.**
  - **The risk:** a sentry escape runs as the **service user**. That user holds every provider
    credential, the GitHub credentials and all session state. It's the same blast radius as a QEMU
    escape on the KVM path it replaces.
  - **Compensating controls:**
    - `--network=none`;
    - read-only system mounts;
    - a non-root worker inside the sandbox (D3);
    - a pinned `runsc` (D9);
    - the sentry's own seccomp;
    - the per-launch scope limits (D6).
  - **Ends when:** never by default. This is the owner's accepted trade (v4). Revisit by amendment if a
    sandbox escape or a CVE in pinned runsc makes it unacceptable.
- **R4. One privileged component (the root launcher, D3).**
  - **Compensating controls:**
    - fixed verbs;
    - its own validation of path, owner and schema;
    - fixed flags and `--root`;
    - no shell or env;
    - a single sudoers line;
    - hash pinned in `runtime.json` (D9);
    - unit tests for every refusal.
  - **Ends when:** gVisor supports multi-uid rootless gofer mounts.
- **R2. Unpinned build userland:** host `/usr`, the same as today (N7).
- **R3. No in-run disk cap on the gVisor build cache.** One build can fill the disk until it ends.
  - **Compensating controls:** the pre-launch budget plus the free-space rule, the post-run reset,
    and the host disk guard.
  - **Ends when:** a quota or size-capped overlay is available (F2).

## 8. Deferrals

- **F1. Remote, cloud or auto-scaling execution.**
  - **Trigger:** the owner picks a platform.
  - **Carrying cost:** D1's `prepare`/`start`/`channel` assume a shared filesystem, a local cgroup and a
    local process tree. A remote backend also needs file staging, remote limits and a remote cleanup
    proof. That's a new interface, not just a new backend. Nothing is recorded now, by choice.
- **F2. An in-run cache cap and a pinned build rootfs.** **Trigger:** R3 or R2 causes an incident.

## 9. Open threads

| # | Question | Blocks | Resolved by |
|---|---|---|---|
| T1 | **Closed (v6):** rootless failed P2; rootful passes P1, P2 and P4. The owner chose the root launcher. Formerly: do P1–P4 hold with rootless single-uid runsc? If **not**, the fallback is rootful runsc through a fixed root-owned launcher with one sudoers rule. That's a spec amendment, owned by the owner. | Stage 2 onward | Stage 0 |
| T2 ★ | systrap speed. Measure `cargo build` of a medium crate under gVisor against host-native on the **same host**. Acceptance is ≤ 2.5×. Worse results are recorded, and the owner decides whether gVisor is usable for builds there. | Stage 9a cutover of **each** host. If it fails, that host stays on its v1 KVM config and 9b waits, and the owner decides by amendment. | Stage 0, plus Stage 9a on the Legion |
| T3 | The sentry and gofer memory overhead behind D6's 256 MiB. | D6 value | Stage 0 |
| T4 | Do sub-second mtimes survive on bind-mounted dirs (directfs/gofer)? If not, the cache dir lives on the in-memory overlay per session, which is slower but correct. | D10 | Stage 0 |
| T5 | The exact pinned runsc version; whether `kill --all`/`delete --force` behave as D7 needs under `--rootless`; and **whether the sentry and gofer stay descendants of the wrapper**, with no double-fork daemonizing. I5 depends on this. | D7, D9, I5 | Stage 0 |
| T6 | *(Closed in v5: there's no per-launch cgroup.)* | — | — |
| T7 | *(Closed in v5: there's no per-launch `pids.max`.)* | — | — |
| T8 | Rootful re-check of D6: the memory, cpu and pids limits are enforced, and `--cgroup-parent` placement works. Formerly: the flag that pins guest CPUs to 2 (`--cpu-num-from-quota` under a quota, or another flag), and whether the sentry enforces guest RLIMITs. | D6, I4 | Stage 0 |

## 10. Build order (each stage has a testable exit)

0. **Spike host provisioning plus feasibility.** Owner and manual, `autoship-manual`, on the GalaxyGate box.
   - **Provisioning:**
     - the pinned `runsc`;
     - for the `jarvis` user: a Rust toolchain dir and a v2 `runtime.json` (D9);
     - the native `guest_runtime`, made with the existing `provision-native-vm-probe.py`;
     - a native policy and the provider executables.
   - **The spike script** writes PASS or FAIL for each check to `~/lanes/gvisor-sandbox/stage0.md`:
     - P1–P4 (T1);
     - only `lo` exists (I1);
     - read-only mounts refuse writes;
     - mtimes (T4);
     - `kill --all`/`delete --force` leave no process or state (T5);
     - the in-memory overlay on a read-only rootfs base works;
     - the guest CPU flag and RLIMITs (T8);
     - the sentry and gofer remaining descendants of the wrapper (T5);
     - P5;
     - the full runsc argv used (recorded for D9 pinning).
     - memory overhead (T3);
     - `cargo build` time against host-native (T2).
   - **Exit:** the file exists, and every load-bearing check is PASS or has an owner decision written in it.
0b. **Stage 0 rootful re-run, owner-run.** Install the launcher by hand from Stage 3's code, or a
    prototype, plus the sudoers rule. Then re-run P1–P5, I1, D6 limits (T8) and T5 rootful cleanup,
    with the namespace mount removed. **Exit:** `stage0.md` has a rootful section with all PASS.
1. **Sandbox module plus the launch refactor, with QEMU still behind it during migration.** The
   wrapper isn't embedded yet; Stage 3 adds it to the embed lists. BVM `run()` is split into building entries and mounts,
   then `sandbox.prepare`/`start`; NVM uses `sandbox.start`/`channel`; `Channel` wraps a reader/writer
   pair; both embed lists and the digests are updated.
   - **Exit:** every existing BVM, NVM, CI-VM and bridge test passes, with only `Channel`-construction
     test changes. A new test proves the KVM argv is byte-identical to before.
2. **`oci_bundle` (pure).** **Exit:** unit tests assert the exact `config.json` per mode, plus refusals:
   - an extra mount;
   - a writable `/usr`;
   - a writable rootfs base;
   - a `process.env` key beyond `PATH` and `LANG`;
   - the dropped entries absent.
3. **`Runtime.load` v2 plus the version switch (the Python half of D9), then `gvisor-wrapper.py` (D7)
   plus the gVisor `start` for builds.**
   - **Exit:** wrapper unit tests with a fake `runsc` cover each D7 path, including the `sandbox-proof` checks, BVM's
     `CleanupUnverified` mapping and the launcher argv containing `--network=none`,
     `--platform=systrap` and `--overlay2=root:memory`, and no `--rootless`.
   - On the spike host, the D11 core cases pass with a gVisor config.
4. **Build cache directory mode (D10).** **Exit:** tests cover the budget walk with its bounds, the reset,
   CI-adapter directory mode, and mtimes (gated).
5. **NVM over gVisor:** the stdio channel (D4), and the guest runner's stdio selection.
   - **Exit:** the native suites (`test-native-provider-vm.py`, `-io`, `-gateway`) pass with a fake runsc
     that speaks frames over stdio.
   - On the spike host, the D11 native core cases pass.
6. **Compute on gVisor (D12).** **Exit:** compute's existing tests pass with a fake runsc over stdio, and
   the D11 compute cases pass on the spike host.
7. **Readiness and schema v2 (D8, D9).** **Exit:** Rust tests cover:
   - each `sandbox:` status;
   - v1 and v2 loading side by side;
   - the required and forbidden keys in both validators;
   - doctor's runsc check replacing its KVM check;
   - preflight blocking dispatch on each failure.
8. **CI job, owner-only (workflow change).** On `ubuntu-latest` it:
   - installs the launcher and its sudoers line for the runner user (rootful, so the userns sysctl isn't needed);
   - installs pinned runsc;
   - runs the D11 core suite with a gVisor config on `main` and nightly.
   - **Exit:** green on main.
9. **Fleet migration and KVM removal (owner-run cutover, then one code child).**
   - **9a, owner:**
     1. Install pinned runsc on the Legion and the GalaxyGate box.
     2. Switch each host's `runtime.json` to v2, Legion in quiet hours.
     3. Confirm `doctor` reports `sandbox:ready` and the D11 suite passes on each host.
     4. Watch a day of autoship builds on the Legion, and record T2 numbers.
   - **9b, code:** delete:
     - the QEMU argv;
     - the cpio/initrd writer;
     - busybox, `/init` and the module entries;
     - virtio-serial;
     - v1 config support;
     - the KVM doctor check;
     - the probes that boot QEMU (facts §3 row 6), plus their tests.

     The **entry list builders stay**, because D5's rootfs uses them. `/init`'s jobs (`lo` up, `/proc`,
     tmpfs) are done by gVisor itself and the OCI mounts.
   - **9c, owner:** remove `qemu`, the kernel and the firmware from each host's
     `~/.local/share/augmentagent/build-vm/`.
   - 9b starts only after 9a passes on **every** host.
     **Exit:** `git grep -nE "qemu|accel=kvm|/dev/kvm|virtio" origin/main -- scripts crates` returns no
     matches outside `docs/` and `CHANGELOG`.

## 11. TDD rules for every child

- **Tests first:** each child lands failing tests first, and the PR's TEST-PROOF names them red on base
  and green on head.
- **Gating:** real-sandbox cases are gated by `JARVIS_TEST_SANDBOX_CONFIG`.
- **Hard limits:** no child changes CI workflows, the lockfile or dependencies. Stages 0, 8 and 9 are
  owner-only.

## 12. Changed files by stage (for scoping)

| Stage | Files |
|---|---|
| 1 | `scripts/codex-build-vm.py`, `scripts/native-provider-vm.py`, new `scripts/sandbox_backend.py`, `crates/augmentagent-channel-core/src/codex_tools.rs`, `crates/augmentagent-channel-core/src/native_vm.rs`, `crates/augmentagent-channel-core/src/code_mode/compute/service.rs` (embed list), `crates/augmentagent-cli/src/self_improve_ci_vm.rs`, tests |
| 2 | `scripts/sandbox_backend.py`, new test |
| 3 | new `scripts/jarvis-runsc-launcher.py` (plus its tests and an install doc), new `scripts/gvisor-wrapper.py`, `scripts/sandbox_backend.py`, `scripts/codex-build-vm.py`, new `scripts/tests/sandbox_conformance_test.py` |
| 4 | `scripts/codex-tool-bridge.py`, `scripts/codex-build-vm.py`, `scripts/ci-build-vm.py`, tests |
| 5 | `scripts/native-provider-vm.py` (including the guest runner), `scripts/sandbox_backend.py`, native test scripts |
| 6 | `scripts/code-mode-compute.py`, `scripts/code-mode-compute-guest.py`, tests |
| 7 | `crates/augmentagent-channel-core/src/native_runtime_readiness.rs`, `crates/augmentagent-cli/src/doctor.rs`, `scripts/codex-build-vm.py` (`Runtime.load`), tests |
| 9b | QEMU, initrd and probe code across `scripts/` and `crates/` (deletion) |

## 13. Glossary

- **Guest:** whatever runs inside the sandbox: a KVM VM or a gVisor sandbox.
- **Sandbox root:** uid 0 inside the sandbox. Under v6 rootful gVisor it acts as host root on writable mounts (D3 forbids it from writing there); in v1–v5 rootless designs it was the service user,
  never host root.
- **Worker:** the non-root sandbox uid the guest runner drops to before running the command or the
  provider.
- **Runner:** the bridge's `vm` or `host` prefix. Under gVisor the bridge still says `runner: vm`,
  meaning "isolated guest", and callers parse that value. There is no "backend" term in v4.
- **Cleanup proof:** under gVisor this means **both** SUP's exact `all-descendants-reaped
` receipt
  (BVM:62-71) **and** the wrapper's `sandbox-proof` file (`sandbox-deleted
`, D7).
- **Spike host:** the GalaxyGate box after Stage 0 provisioning.

## 14. Changes from v1 (audit resolutions)

- **Identity model** (A1, A11, C S4/S45): D3 is rewritten as single-uid rootless with worker
  separation enforced by the sentry, 0777 mounts in a 0700 parent, and P1–P4.
- **Cleanup** (A2, A3, C S3): it moved into the D7 wrapper under an unchanged SUP (v3: a proof file, not an exit code).
  Per-launch scope verification replaces the "only SUP in `cgroup.procs`" check.
- **Compute:** cut (N9), where it had been claimed to work for free.
- **Rootfs** (A5, C S5-3/S45-b): an in-memory overlay plus the list of dropped entries.
- **Limits** (A6, C overhead): per-launch scope limits (D6). The existing 1 GiB composed overhead is
  kept.
- **Rust changes** (A7, A8, C S44): D1 and D9 list every Rust touch point, `backend` lives only in
  `runtime.json`, and each backend has its own schema.
- **Cache** (A9, C cache owner): the cache is a directory with a bounded walk, a reset, CI-adapter
  directory mode and R3.
- **Wording and test corrections:** the D3 rationale (A10); CI apparmor (A12); spike provisioning moved
  to Stage 0 (A13, C S36); T2 now uses a host-native baseline (A14); the smoke-cache owner and key
  (A16); the ACL-only kvm state (A17); D1's interface and channel types (A18, C S1/S2); the network test
  targets `command()` argv (A19); R1's wording (A20); I4's RLIMIT wording (A21); the conformance-suite
  variable named.

### v3 (audit A2)
- **Limits:** they now live in a child of the delegated run cgroup, and systemd user scopes are
  dropped (A2-1). `--cpu-num-from-quota` is added, and `pids.max` is measured (T7).
- **Cleanup:** proof is a private `sandbox-proof` file, with kill paths handled by `reap()`. Exit codes
  are no longer overloaded, and `cleanup_unverified` joins the allowlist (A2-2/3/4).
- **Process trees and native exits:** both trees are drawn; the native runner exits 0 and its stderr
  goes to DEVNULL (A2-3/9); NVM's boot deadline is mapped.
- **Cache:** owned per session by the bridge (A2-5).
- **Permissions:** writable mounts get `a+rwX` from BVM (A2-6), and host-backed chowns are skipped
  (A2-7, P5).
- **Embedding:** the compute embed list is included (A2-8).
- **Schema and statuses:** `backend` is optional, and the status names are unified (A2-10/11).
- **Readiness scope:** the compute refusal lives in the service, not preflight (A2-12). The kvm probe is
  scoped to native-policy preflight (A2-19).
- **Stage 0:** it covers the overlay, the native runtime, the child cgroup and the thread count
  (A2-15/17).
- **CI and wording:** CI gets a delegated cgroup (A2-18), the smoke cache is keyed and expires (A2-20),
  "go-live" is reworded (A2-21), and fds are inherited (A2-22).

### v4 (owner decision: gVisor only)
- **KVM removed:** gVisor is the only sandbox (Goal, N1, D2), so there's no `backend` key or detection.
- **Compute:** ported (D12, Stage 6) instead of refused.
- **Config:** `runtime.json` v2 replaces the QEMU keys (D9).
- **Fleet:** migration plus deletion of the QEMU code is Stage 9. R1 is now the permanent trade.

### v5 (audit A4)
- **Limits:** no per-launch cgroups. Limits come from runsc flags, because guest processes live inside
  the sentry (D6, I4). That removes the cgroup v2 conflict, the name collisions and the dependency on
  `run-*` (A4-2/3/4).
- **Cleanup:** the wrapper forks rather than execs (A4-1). Rust checks `sandbox-proof` next to SUP's
  receipt, and kill paths leave cleanup to the existing retention (D7, A4-3).
- **Compute:** D12 is written out (A4-5).
- **Worker:** it's sandbox uid 1000 with umask 000, and P2 is extended (A4-6).
- **Stages and open threads:** stage ordering is fixed. 9b keeps the entry builders and is gated on
  every host passing 9a; 9c removes host artifacts; the grep exit is fixed. T2, T4 and T5 have
  fallbacks or extensions; T8 is added; T6 and T7 are closed.
- **Readiness and schema:** D8 gets `unsupported-os` and a better smoke-cache key. D9 drops `data_dir`
  and adds the hash timing and ownership rule. The glossary and stale v1–v3 text are fixed.

### v6 (Stage 0 results, owner decision: root launcher)
- **Identity (D3):** rootless runsc failed P2 and ignores limits, so runsc now runs rootful through one
  fixed root launcher (R4). The worker is the host service uid, as on KVM, and the v5 `a+rwX`/umask
  workaround is removed.
- **Limits (D6):** set through OCI `linux.resources` cgroups, with 64 MiB measured overhead.
- **Spike corrections:**
  - A2: an `/etc/alternatives` mount;
  - A3: an overlay with `readonly=false`;
  - A5: pin the whole gVisor dir plus the launcher;
  - A6: the `null-netns` file;
  - A7: sessions and descendants;
  - A8: P5 reworded.
- **Stage 0b** added for the rootful re-run. T1 closed; T8 retargeted.

### v6.1 (consistency pass after the issue update)
- **Launcher (D3):**
  - it gets its own root-owned config, with the memory clamp and `gvisor_dir`;
  - it refuses mount sources not owned by the caller, and writable mounts get `nosuid,nodev`;
  - the guest runner never writes host mounts as root, and a conformance check enforces it.
- **Leftovers removed:** the D7 steps are renumbered, and the v5 `a+rwX`/0777/rootless traces are gone
  from D10, §6, Stage 3 and Stage 8. The smoke-cache key and D12's limits are fixed, and the manifest
  format is defined.

## 15. v7 amendments (Stage 0b results, `stage0.md` "Rootful (0b)")

These take precedence over the earlier sections they amend.

- **B1, amends D5 and the guest runner.** The rootfs and control files are written by the service user,
  so inside the sandbox the worker owns them. Before dropping privileges, the guest runner `chown`s the
  in-memory rootfs (`/`, `/etc`, `/root`) to sandbox root, sets `/root` and `/root/control` to 0700, and
  makes `/etc/passwd` and `/etc/group` 0644 root-owned. Conformance: P1 must PASS with this; it was
  measured to PASS.
- **B2, amends D3 and R1.** The launcher adds an OCI user namespace that maps **sandbox root to a
  dedicated unprivileged host uid** (`jarvis-sandbox`, created by the install doc). The **worker** stays
  the service uid, mapped 1:1.
  - That stops sandbox root from making host-root-owned or setuid files on writable mounts (measured).
  - P2, P4, I1 and the limits still PASS with it.
  - **To verify (T9):** that the sentry itself runs inside that user namespace, so it isn't host root.
- **B3, amends D7.** The wrapper writes the sandbox id to `<private dir>/sandbox-id` before `run`. On kill
  paths, Rust retention calls `sudo -n jarvis-runsc delete <id>` from that file, since the state dir is
  root-owned and holds a namespace mount.
- **B4, amends D6.** The guest runner sets the worker's `RLIMIT_NPROC` to 448, below `pids.max` 512, so
  runaway builds fail with a fork error instead of the whole sandbox being killed.
- **B5, closes T8.** Limits use the fixed `jarvis-sandbox.slice/jarvis-runsc-<uid>-<id>` cgroup, which
  the launcher writes into `linux.cgroupsPath`. runsc has no `--cgroup-parent` flag.
- **B6, amends D3.** `--root` is one directory per sandbox: `/run/jarvis-runsc/<uid>/<id>`.
- **B7, amends R4 and needs an owner action.** On the GalaxyGate box, `/etc/sudoers.d/jarvis` grants the
  service user `NOPASSWD: ALL`. That voids the launcher's single-sudoers-line control. Before any
  cutover (#3044), the service user's sudo is reduced to the launcher line only.
- **B8, amends R1.** In rootful mode the sentry and gofer start as host root, with reduced capabilities,
  seccomp and `no_new_privs`. Unless T9 shows that B2's user namespace covers the sentry, an escape
  lands as reduced-capability host root, not as the service user.
- **B9, amends R4.** There is a residual time-of-check/time-of-use race: the launcher checks mount
  sources, and the caller could swap them before runsc opens them.
  - **Mitigation:** the launcher bind-mounts each validated source into a private launcher-owned
    staging dir under `/run/jarvis-runsc/<uid>/<id>/mounts/` and points the bundle at those.
  - **Fallback if that proves too complex:** accept the race, because the caller can only swap in paths
    it already owns.
- **B10, amends D5.** `oci_bundle` writes `config.json` with mode 0600, in exactly the launcher's
  allowlisted shape. The launcher test "accepts every config `oci_bundle` writes" is repointed at the
  real writer once #3000 lands.
- **Measured:** a cargo build as the worker uid takes 1.16× native (T2 PASS).
- **New thread T9 ★:** does the sentry run inside B2's user namespace? It decides whether R1 is
  "service user" or "reduced-capability root". It blocks the cutover (#3047), not code.
