# jarvis-runsc root launcher

`scripts/jarvis-runsc-launcher.py` is the only privileged part of the gVisor
sandbox (spec D3, D6, R4). The service user runs gVisor `runsc` rootful through
it, and through nothing else. It:

- accepts exactly `run <bundle-dir> <id>`, `kill <id>` and `delete <id>`, where
  `<id>` is 16 lowercase hex characters;
- reads its own settings only from the root-owned `/etc/jarvis-runsc/config.json`;
- accepts a bundle only under `~<caller>/.local/state/augmentagent/sandbox/`, with
  no symlinked component, owned by the calling uid (`SUDO_UID`). Its `config.json`
  must also be owned by that uid and not group or other writable (write it 0600);
- re-validates `config.json` against the §6 mount table and the D5 process shape,
  then runs a root-owned copy that it writes itself. That copy has the D6 limits
  (memory clamped to `512..memory_mb_max` plus 64 MiB overhead, no swap, cpu
  200000/100000, `pids_max`), `nosuid,nodev` on every mount and the cgroup
  `/jarvis-sandbox.slice/jarvis-runsc-<uid>-<id>`;
- runs `<gvisor_dir>/runsc --root /run/jarvis-runsc/<uid>/<id> --network=none
  --platform=systrap --overlay2=root:memory run --bundle /run/jarvis-runsc/<uid>/<id>/bundle <id>`,
  with `PATH` as the only environment variable and no shell. runsc gets
  `PR_SET_PDEATHSIG=SIGKILL`: the caller can't signal a root process, so if a
  `killpg(SIGKILL)` takes `sudo` down, runsc dies with it instead of running on
  as an orphan. Its state stays until `delete`;
- on `delete`, kills everything, runs `runsc delete --force`, unmounts and removes
  `null-netns`, and removes `/run/jarvis-runsc/<uid>/<id>`. It exits 0 only when
  that directory is gone.

Every refusal prints one `jarvis-runsc: refused: <reason>` line and exits 2
without running runsc.

## Install (root, once per host)

1. Put the pinned gVisor release in a root-owned directory: `runsc` plus its
   `gvisor-bin/` sidecars, every file `root:root` with no group or other write bit.

   ```sh
   install -d -o root -g root -m 0755 /usr/local/lib/gvisor /usr/local/lib/gvisor/gvisor-bin
   install -o root -g root -m 0755 runsc /usr/local/lib/gvisor/runsc
   install -o root -g root -m 0755 gvisor-bin/* /usr/local/lib/gvisor/gvisor-bin/
   ```

2. Install the launcher and its config:

   ```sh
   install -o root -g root -m 0755 scripts/jarvis-runsc-launcher.py /usr/local/libexec/jarvis-runsc
   install -d -o root -g root -m 0755 /etc/jarvis-runsc
   printf '%s\n' '{"gvisor_dir": "/usr/local/lib/gvisor", "memory_mb_max": 4096, "pids_max": 512}' \
     > /etc/jarvis-runsc/config.json
   chown root:root /etc/jarvis-runsc/config.json && chmod 0644 /etc/jarvis-runsc/config.json
   ```

3. Add the single sudoers line for the service user (here `jarvis`), and check it:

   ```sh
   echo 'jarvis ALL=(root) NOPASSWD: /usr/local/libexec/jarvis-runsc' > /etc/sudoers.d/jarvis-runsc
   chmod 0440 /etc/sudoers.d/jarvis-runsc
   visudo -cf /etc/sudoers.d/jarvis-runsc
   sudo -u jarvis sudo -n -l /usr/local/libexec/jarvis-runsc
   ```

   The rule must stay exactly this line: no arguments, no wildcards, no `SETENV`.

4. Record the launcher hash for `runtime.json` v2 (D9):

   ```sh
   sha256sum /usr/local/libexec/jarvis-runsc   # -> "launcher_sha256"
   ```

   Re-run this after every launcher upgrade, or readiness reports
   `build-config-launcher-mismatch`.

## Test

```sh
python3 scripts/tests/jarvis_runsc_launcher_test.py
```

The tests run unprivileged with a fake runsc. Root, the trusted owner and the
passwd lookup are injected through `main()`'s keyword arguments, which only a
Python import can reach.
