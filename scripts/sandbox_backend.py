#!/usr/bin/env python3
"""The one place that boots a guest (gVisor spec D1).

`prepare(spec)` writes the guest image into the caller's private dir,
`start(launch)` starts the guest process tree with the caller's stdio, and
`channel(launch, process)` returns the (reader, writer) pair a stream caller
speaks frames over. Teardown stays with the process tree the caller already
supervises; there is no separate teardown step.

During migration the runtime config's `version` alone picks the launch path:
version 1 (no `version` key) is the QEMU guest, unchanged. Nothing here
probes the host to choose.
"""
from dataclasses import dataclass, field
import json
import os
from pathlib import Path
import pwd
import secrets
import shutil
import subprocess
import sys
import tempfile

MODES = ('build', 'native', 'compute')
QEMU = 1


class Unavailable(ValueError):
    pass


@dataclass(frozen=True)
class Spec:
    """One guest launch.

    runtime: the validated runtime config. mode: build, native or compute.
    entries: the initrd entry list. mounts: (tag, host path, readonly) shares.
    memory_mb: guest memory. private_dir: the caller's 0700 private dir.
    stdio: Popen keyword arguments for the guest tree (stdin, stdout, stderr,
    start_new_session, pass_fds). prefix: argv run in front of the guest (the
    supervisor and its receipt path for builds). environment: the host
    environment for the tree. build_cache: an optional raw cache image.
    archive: encodes `entries` into the boot image. qemu_argv: the v1 argv
    builder, `qemu_command` unless a caller keeps its own seam on it.
    """
    runtime: dict
    mode: str
    entries: list
    mounts: list
    memory_mb: int
    private_dir: Path
    stdio: dict
    archive: object = None
    prefix: list = field(default_factory=list)
    environment: dict = field(default_factory=dict)
    build_cache: object = None
    qemu_argv: object = None


@dataclass(frozen=True)
class Launch:
    spec: Spec
    argv: list
    environment: dict
    image: Path


def version(config):
    return config.get('version', QEMU)


def qemu_command(config, image, shares, build_cache):
    """The qemu argv for one guest."""
    command = [config['qemu'], '-no-user-config', '-nodefaults', '-machine', 'pc,accel=kvm',
        '-cpu', 'host', '-m', str(config['memory_mb']), '-smp', '2', '-nographic', '-serial', 'stdio',
        '-monitor', 'none', '-nic', 'none', '-no-reboot', '-L', config['data_dir'], '-bios', config['firmware'],
        '-kernel', config['kernel'], '-initrd', str(image), '-append', 'rdinit=/init console=ttyS0 panic=-1 loglevel=3',
        '-sandbox', 'on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny']
    if build_cache is not None:
        escaped = str(build_cache).replace(',', ',,')
        # werror/rerror=report: a host ENOSPC or I/O error fails the guest's
        # write. QEMU's default (werror=enospc) pauses the VM, and with no
        # monitor nothing resumes it, so the build would hang to its deadline.
        command.extend(['-drive', f'if=none,id=buildcache,format=raw,discard=unmap,werror=report,rerror=report,file={escaped}',
            '-device', 'virtio-blk-pci,drive=buildcache'])
    for tag, path, readonly in shares:
        escaped = str(path).replace(',', ',,')
        command.extend(['-fsdev', f'local,id={tag},path={escaped},security_model=none,readonly={"on" if readonly else "off"}',
            '-device', f'virtio-9p-pci,fsdev={tag},mount_tag={tag}'])
    return command


def prepare(spec):
    """Write the guest image into the caller's private dir."""
    if spec.mode not in MODES:
        raise Unavailable('invalid sandbox mode')
    if version(spec.runtime) != QEMU:
        raise Unavailable('unsupported sandbox runtime version')
    if spec.archive is None:
        raise Unavailable('sandbox image encoder is missing')
    private = Path(spec.private_dir)
    image = private / 'initrd.gz'
    image.write_bytes(spec.archive(spec.entries))
    config = spec.runtime
    argv = (spec.qemu_argv or qemu_command)(config, image, spec.mounts, spec.build_cache)
    environment = {**spec.environment, 'LD_LIBRARY_PATH': config['library_dir'], 'QEMU_MODULE_DIR': config['module_dir']}
    return Launch(spec=spec, argv=argv, environment=environment, image=image)


def start(launch):
    """Start the guest process tree with the caller's stdio wiring."""
    return subprocess.Popen([*launch.spec.prefix, *launch.argv], env=launch.environment, **launch.spec.stdio)


def channel(launch, process):
    """The (reader, writer) frame pair of a stream guest: its stdout and stdin."""
    if process.stdout is None or process.stdin is None:
        raise Unavailable('sandbox guest has no stream channel')
    return process.stdout, process.stdin


# D8 readiness smoke: `python3 -I sandbox_backend.py --smoke <runtime.json>`, run by Rust preflight.
GVISOR = 2
LAUNCHER = '/usr/local/libexec/jarvis-runsc'
SMOKE_SECONDS = 120
SMOKE_CHECKS = ('p1', 'p4', 'loopback')
# Runs as sandbox root inside the tiny bundle. A child drops to the worker uid with
# no_new_privs (as the guest runner does) and must be refused: P1, a sandbox-root
# 0700 file and setuid(0); P4, /proc/1/environ and signalling pid 1. Loopback: the
# only interface is `lo` and an outside address can't be reached.
SMOKE_PROBE = r'''import ctypes, json, os, socket, sys
uid, gid = int(sys.argv[1]), int(sys.argv[2])
os.makedirs('/root', mode=0o700, exist_ok=True); os.chmod('/root', 0o700)
with open('/root/secret', 'w') as stream: stream.write('sandbox root only')
os.chmod('/root/secret', 0o600)

def refused(action):
    try:
        action()
    except PermissionError:
        return True
    except OSError:
        return False
    return False

read, write = os.pipe()
child = os.fork()
if child == 0:
    os.close(read)
    ctypes.CDLL(None, use_errno=True).prctl(38, 1, 0, 0, 0)
    os.setgroups([]); os.setgid(gid); os.setuid(uid)
    p1 = refused(lambda: open('/root/secret').read()) and refused(lambda: os.setuid(0))
    p4 = refused(lambda: open('/proc/1/environ', 'rb').read()) and refused(lambda: os.kill(1, 0))
    os.write(write, json.dumps({'p1': p1, 'p4': p4}).encode()); os._exit(0)
os.close(write)
with os.fdopen(read, 'rb') as stream: result = json.loads(stream.read() or b'{}')
os.waitpid(child, 0)
with open('/proc/net/dev') as stream:
    interfaces = {line.split(':')[0].strip() for line in stream.readlines()[2:]}
probe = socket.socket(); probe.settimeout(2)
result['loopback'] = interfaces <= {'lo'} and probe.connect_ex(('192.0.2.1', 80)) != 0
print(json.dumps({'p1': result.get('p1') is True, 'p4': result.get('p4') is True, 'loopback': result['loopback']}))
'''


def smoke_bundle(bundle, memory_mb):
    """The probe bundle, in exactly the shape the launcher's D5 check accepts."""
    rootfs = bundle / 'rootfs'
    rootfs.mkdir(mode=0o755)
    for name in ('bin', 'lib', 'lib64', 'sbin'):
        (rootfs / name).symlink_to(f'usr/{name}')
    (rootfs / 'usr').mkdir(); (rootfs / 'proc').mkdir(); (rootfs / 'tmp').mkdir()
    (rootfs / 'smoke-probe.py').write_text(SMOKE_PROBE)
    caps = ['CAP_CHOWN', 'CAP_DAC_OVERRIDE', 'CAP_FOWNER', 'CAP_SETGID', 'CAP_SETUID', 'CAP_KILL']
    config = {
        'ociVersion': '1.0.2', 'hostname': 'jarvis-smoke', 'root': {'path': 'rootfs', 'readonly': False},
        'process': {'user': {'uid': 0, 'gid': 0}, 'cwd': '/', 'env': ['PATH=/usr/bin:/bin', 'LANG=C.UTF-8'],
                    'args': ['/usr/bin/python3', '-I', '/smoke-probe.py', str(os.getuid()), str(os.getgid())],
                    'capabilities': {kind: caps for kind in ('bounding', 'effective', 'permitted')}},
        'mounts': [{'destination': '/proc', 'type': 'proc', 'source': 'proc'},
                   {'destination': '/tmp', 'type': 'tmpfs', 'source': 'tmpfs', 'options': ['nosuid', 'nodev']},
                   {'destination': '/usr', 'type': 'bind', 'source': '/usr', 'options': ['bind', 'ro']}],
        'linux': {'namespaces': [{'type': kind} for kind in ('pid', 'ipc', 'uts', 'mount', 'network')],
                  'resources': {'memory': {'limit': (memory_mb + 64) << 20},
                                'cpu': {'quota': 200000, 'period': 100000}, 'pids': {'limit': 512}}},
    }
    descriptor = os.open(bundle / 'config.json', os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(descriptor, 'w') as stream:
        json.dump(config, stream)


def smoke(runtime_path, *, run=subprocess.run, home=None):
    """True only if the probe bundle reports P1, P4 and loopback-only networking."""
    try:
        descriptor = os.open(runtime_path, os.O_RDONLY | os.O_NOFOLLOW)
        with os.fdopen(descriptor) as stream:
            info = os.fstat(stream.fileno())
            if info.st_uid != os.getuid() or info.st_mode & 0o077:
                return False
            config = json.load(stream)
        if not isinstance(config, dict) or version(config) != GVISOR or type(config.get('memory_mb')) is not int:
            return False
    except (OSError, ValueError):
        return False
    root = Path(home or pwd.getpwuid(os.getuid()).pw_dir) / '.local/state/augmentagent/sandbox'
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    ident = secrets.token_hex(8)
    bundle = Path(tempfile.mkdtemp(prefix='smoke-', dir=root))
    command = ['sudo', '-n', LAUNCHER]
    try:
        smoke_bundle(bundle, max(512, min(config['memory_mb'], 4096)))
        try:
            outcome = run([*command, 'run', str(bundle), ident], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL, timeout=SMOKE_SECONDS)
            report = json.loads(outcome.stdout.decode().strip().splitlines()[-1])
        except (OSError, ValueError, IndexError, subprocess.SubprocessError):
            return False
        return (outcome.returncode == 0 and isinstance(report, dict)
                and all(report.get(check) is True for check in SMOKE_CHECKS))
    finally:
        try:
            run([*command, 'delete', ident], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL, timeout=SMOKE_SECONDS)
        except (OSError, subprocess.SubprocessError):
            pass
        shutil.rmtree(bundle, ignore_errors=True)


def main(argv):
    if len(argv) != 2 or argv[0] != '--smoke':
        return 2
    return 0 if smoke(argv[1]) else 1


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
