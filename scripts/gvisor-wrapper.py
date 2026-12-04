#!/usr/bin/env python3
"""Run one gVisor sandbox through the root launcher and prove it was deleted (spec D7, v7 B3, B12).

    gvisor-wrapper.py <private-dir> <bundle-dir> [<writable-mount> ...]

1. Writes a random 16-hex id to <private-dir>/sandbox-id (0600) before anything starts, so
   a caller that has to kill this tree can still delete the sandbox by id.
2. Forks `sudo -n jarvis-runsc run <bundle> <id>` with the caller's stdio and waits.
   SIGTERM is forwarded as `jarvis-runsc kill <id>`.
3. Runs `jarvis-runsc delete <id>`, which kills everything, unmounts and removes the state.
4. Clears setuid and setgid bits under every writable mount (bounded, no symlinks followed).
5. Writes <private-dir>/sandbox-proof (0600, `sandbox-deleted\\n`) only when delete exited 0,
   /run/jarvis-runsc/<uid>/<id> is gone and step 4 completed.
6. Exits with the run child's status, unchanged.

It never runs runsc itself and passes no runsc flag: the launcher fixes every flag.
"""
import os
from pathlib import Path
import secrets
import signal
import stat
import subprocess
import sys
import time

SUDO = ['sudo', '-n']
LAUNCHER = '/usr/local/libexec/jarvis-runsc'
STATE_BASE = '/run/jarvis-runsc'
MAX_ENTRIES = 2_000_000
MAX_WALK_SECONDS = 30
PRIVILEGE_BITS = stat.S_ISUID | stat.S_ISGID


def launcher(verb, *arguments):
    return [*SUDO, LAUNCHER, verb, *arguments]


def private_write(path, data):
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)
    with os.fdopen(descriptor, 'wb') as stream:
        stream.write(data)
        stream.flush()
        os.fsync(stream.fileno())


def quiet(argv):
    """A launcher call that never writes into the caller's stdout (the native channel)."""
    try:
        return subprocess.call(argv, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                               timeout=60)
    except (OSError, subprocess.SubprocessError):
        return None


def strip_privilege_bits(roots):
    """B12: no setuid or setgid file survives in a writable mount. False if the walk was cut short."""
    deadline = time.monotonic() + MAX_WALK_SECONDS
    entries = 0
    failed = []
    for root in roots:
        if not os.path.isdir(root) or os.path.islink(root):
            return False
        for base, dirs, files in os.walk(root, followlinks=False, onerror=failed.append):
            entries += len(dirs) + len(files)
            if entries > MAX_ENTRIES or time.monotonic() > deadline:
                return False
            for name in files:
                path = os.path.join(base, name)
                info = os.lstat(path)
                if stat.S_ISREG(info.st_mode) and info.st_mode & PRIVILEGE_BITS:
                    # Every sandbox process is gone, so nothing can swap the path now.
                    os.chmod(path, stat.S_IMODE(info.st_mode) & ~PRIVILEGE_BITS)
                    if os.lstat(path).st_mode & PRIVILEGE_BITS:
                        return False
    return not failed


def main(argv):
    if len(argv) < 2 or not all(os.path.isabs(arg) and os.path.normpath(arg) == arg for arg in argv):
        sys.stderr.write('gvisor-wrapper: usage: <private-dir> <bundle-dir> [<writable-mount> ...]\n')
        return 2
    private, bundle, writable = Path(argv[0]), argv[1], argv[2:]
    sandbox_id = secrets.token_hex(8)
    private_write(private / 'sandbox-id', (sandbox_id + '\n').encode())
    terminated = []

    def forward(signum, frame):
        if not terminated:
            terminated.append(signum)
            quiet(launcher('kill', sandbox_id))
    signal.signal(signal.SIGTERM, forward)
    child = subprocess.Popen(launcher('run', bundle, sandbox_id))
    status = child.wait()
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    deleted = quiet(launcher('delete', sandbox_id)) == 0
    gone = not os.path.lexists(os.path.join(STATE_BASE, str(os.getuid()), sandbox_id))
    try:
        stripped = strip_privilege_bits(writable)
    except OSError:
        stripped = False
    if deleted and gone and stripped:
        private_write(private / 'sandbox-proof', b'sandbox-deleted\n')
    return status if status >= 0 else 128 - status


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
