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
import os
from pathlib import Path
import socket
import subprocess
import time

MODES = ('build', 'native', 'compute')
QEMU = 1
BOOT_DEADLINE = 30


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
    archive: encodes `entries` into the boot image. write_image(path, entries):
    writes the image itself instead, for a caller with its own byte budgets.
    qemu_argv: the v1 argv builder, `qemu_command` unless a caller keeps its
    own seam on it. channel_endpoint: v1 only, the private AF_UNIX path of a
    stream guest's virtio-serial control port.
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
    write_image: object = None
    channel_endpoint: object = None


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
    if spec.archive is None and spec.write_image is None:
        raise Unavailable('sandbox image encoder is missing')
    private = Path(spec.private_dir)
    image = private / 'initrd.gz'
    if spec.write_image is not None:
        spec.write_image(image, spec.entries)
    else:
        image.write_bytes(spec.archive(spec.entries))
    config = spec.runtime
    argv = (spec.qemu_argv or qemu_command)(config, image, spec.mounts, spec.build_cache)
    if spec.channel_endpoint is not None:
        # The control stream is a private virtio-serial port, never the console.
        argv[argv.index('-serial') + 1] = 'null'
        argv.extend(['-device', 'virtio-serial-pci', '-chardev',
                     f'socket,id=native,path={spec.channel_endpoint},server=on,wait=off', '-device',
                     'virtserialport,chardev=native,name=org.jarvis.native.control'])
    environment = {**spec.environment, 'LD_LIBRARY_PATH': config['library_dir'], 'QEMU_MODULE_DIR': config['module_dir']}
    return Launch(spec=spec, argv=argv, environment=environment, image=image)


def start(launch):
    """Start the guest process tree with the caller's stdio wiring."""
    return subprocess.Popen([*launch.spec.prefix, *launch.argv], env=launch.environment, **launch.spec.stdio)


def channel(launch, process):
    """The (reader, writer) frame pair of a stream guest.

    A v1 guest with a control endpoint is reached over its virtio-serial
    socket within the boot deadline; otherwise the pair is the guest's stdout
    and stdin pipes.
    """
    endpoint = launch.spec.channel_endpoint
    if endpoint is None:
        if process.stdout is None or process.stdin is None:
            raise Unavailable('sandbox guest has no stream channel')
        return process.stdout, process.stdin
    connection = socket.socket(socket.AF_UNIX)
    try:
        deadline = time.monotonic() + BOOT_DEADLINE
        while True:
            if process.poll() is not None:
                raise RuntimeError('native VM could not boot')
            try:
                connection.connect(str(endpoint))
                break
            except (FileNotFoundError, ConnectionRefusedError):
                if time.monotonic() > deadline:
                    raise TimeoutError('native VM channel admission timed out')
                time.sleep(0.02)
        # The socket itself closes when both file objects are closed.
        return connection.makefile('rb'), connection.makefile('wb')
    finally:
        connection.close()


def abort_channel(reader, writer):
    """Unblock a receiver waiting on the guest: shut a socket down, else close the writer."""
    try:
        descriptor = os.dup(reader.fileno())
    except (OSError, ValueError):
        descriptor = None
    if descriptor is not None:
        try:
            connection = socket.socket(fileno=descriptor)
        except OSError:
            os.close(descriptor)
        else:
            with connection:
                try:
                    connection.shutdown(socket.SHUT_RDWR)
                    return
                except OSError:
                    pass
    try:
        writer.close()
    except (OSError, ValueError):
        pass
