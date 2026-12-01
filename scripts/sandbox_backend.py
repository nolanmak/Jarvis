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
from pathlib import Path
import subprocess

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
