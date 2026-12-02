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
import re
import secrets
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import time

MODES = ('build', 'native', 'compute')
QEMU = 1
GVISOR = 2
BOOT_DEADLINE = 30
# D3: the root launcher accepts bundles only under the caller's own sandbox dir,
# and reads its settings (including the B2 sandbox uid) from a root-owned file.
SANDBOX_REL = '.local/state/augmentagent/sandbox'
LAUNCHER_CONFIG = '/etc/jarvis-runsc/config.json'
CONFIG_OWNER = 0
WRAPPER = Path(__file__).with_name('gvisor-wrapper.py')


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
    image: Path = None
    sandbox_dir: Path = None


def sandbox_root():
    """The caller's ~/.local/state/augmentagent/sandbox, from passwd as the launcher sees it."""
    return Path(pwd.getpwuid(os.getuid()).pw_dir) / SANDBOX_REL


def sandbox_uid():
    """The B2 uid sandbox root maps to on the host, from the launcher's root-owned config."""
    try:
        descriptor = os.open(LAUNCHER_CONFIG, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
        with os.fdopen(descriptor, 'rb') as stream:
            info = os.fstat(stream.fileno())
            if not stat.S_ISREG(info.st_mode) or info.st_uid != CONFIG_OWNER or info.st_mode & 0o022:
                raise Unavailable('sandbox launcher config is not trusted')
            value = json.loads(stream.read(1 << 20)).get('sandbox_uid')
    except (OSError, ValueError, AttributeError):
        raise Unavailable('sandbox launcher config is unavailable') from None
    if type(value) is not int or value <= 0 or value == os.getuid():
        raise Unavailable('sandbox launcher config is unavailable')
    return value


def trusted_owners(config):
    """Who may own a file the guest leaves for the host: None keeps v1's owner-only rule.

    Under gVisor (v2) sandbox root writes as the B2 sandbox uid (B11)."""
    if version(config) != GVISOR:
        return None
    return frozenset((os.getuid(), sandbox_uid()))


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
    """Write the guest image or bundle into the caller's private dir.

    The runtime config's version is the only switch: 1 is QEMU, 2 is gVisor.
    """
    if spec.mode not in MODES:
        raise Unavailable('invalid sandbox mode')
    chosen = version(spec.runtime)
    if chosen == QEMU:
        return prepare_qemu(spec)
    if chosen == GVISOR:
        return prepare_gvisor(spec)
    raise Unavailable('build-config-version-unsupported')


def new_private_dir(mode):
    """A fresh 0700 dir under the caller's sandbox dir, the only place the launcher accepts (D3)."""
    root = sandbox_root()
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    info = root.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid():
        raise Unavailable('sandbox directory is not private')
    if info.st_mode & 0o077:
        # Made earlier under a looser umask; it's ours, so tighten it rather than refuse.
        os.chmod(root, 0o700)
    return Path(tempfile.mkdtemp(prefix=mode + '-', dir=root))


def prepare_gvisor(spec):
    """Write the bundle into the caller's private dir, which must sit under its sandbox dir (D3).

    The caller picks the dir so it knows up front where `sandbox-id` and `sandbox-proof` land.
    """
    if spec.build_cache is not None:
        raise Unavailable('gVisor builds take a cache directory, not an image')
    directory = Path(spec.private_dir)
    info = directory.lstat()
    if (directory.parent != sandbox_root() or not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid()
            or stat.S_IMODE(info.st_mode) != 0o700):
        raise Unavailable('sandbox private dir must be a 0700 dir under the caller sandbox dir')
    config_path, _rootfs = oci_bundle(spec.entries, spec.mounts, spec.mode,
                                      private_dir=directory, memory_mb=spec.memory_mb)
    writable = [str(source) for _destination, source, readonly in spec.mounts if not readonly]
    # The wrapper drives the launcher; no runsc argv or flag is built here.
    argv = ['/usr/bin/python3', '-I', str(WRAPPER), str(directory), str(config_path.parent), *writable]
    return Launch(spec=spec, argv=argv, environment=dict(spec.environment), sandbox_dir=directory)


def _wrapper():
    import importlib.util
    spec = importlib.util.spec_from_file_location('jarvis_gvisor_wrapper', WRAPPER)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def recover(launch):
    """Kill path: SUP's killpg reached the wrapper before it could delete (D7, B3).

    Do what the wrapper would have done, by the id it recorded: launcher `delete`, then
    check the launcher state is gone and clear setuid/setgid bits in the writable mounts.
    Only then write the proof. Without an id, or on any failure, cleanup stays unverified.
    """
    if launch.sandbox_dir is None or cleanup_proven(launch):
        return
    wrapper = _wrapper()
    try:
        descriptor = os.open(launch.sandbox_dir / 'sandbox-id', os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
        with os.fdopen(descriptor, 'rb') as stream:
            info = os.fstat(stream.fileno())
            raw = stream.read(18)
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
            return
        sandbox_id = raw.decode('ascii')
    except (OSError, UnicodeDecodeError):
        return
    if not re.fullmatch(r'[0-9a-f]{16}\n', sandbox_id):
        return
    sandbox_id = sandbox_id.strip()
    if wrapper.quiet(wrapper.launcher('delete', sandbox_id)) != 0:
        return
    if os.path.lexists(os.path.join(wrapper.STATE_BASE, str(os.getuid()), sandbox_id)):
        return
    writable = [str(source) for _destination, source, readonly in launch.spec.mounts if not readonly]
    try:
        if not wrapper.strip_privilege_bits(writable):
            return
        wrapper.private_write(launch.sandbox_dir / 'sandbox-proof', b'sandbox-deleted\n')
    except OSError:
        return


def cleanup_proven(launch):
    """v2 also needs the wrapper's exact sandbox-proof; v1 has none."""
    if launch.sandbox_dir is None:
        return True
    try:
        descriptor = os.open(launch.sandbox_dir / 'sandbox-proof', os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
        with os.fdopen(descriptor, 'rb') as stream:
            info = os.fstat(stream.fileno())
            return (stat.S_ISREG(info.st_mode) and info.st_uid == os.getuid() and info.st_nlink == 1
                    and not info.st_mode & 0o077 and stream.read(65) == b'sandbox-deleted\n')
    except OSError:
        return False


def prepare_qemu(spec):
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


# gVisor OCI bundle (spec D5, §6, D6; v7 B10). Pure apart from writing into the private dir.

MIB = 1 << 20
OVERHEAD_MB = 64
OCI_VERSION = '1.0.2'
PROCESS_ENV = ['PATH=/usr/bin:/bin', 'LANG=C.UTF-8']
NAMESPACES = ['pid', 'ipc', 'uts', 'mount', 'network']
# Sandbox root needs these to seed the worker's files, drop to it, stop its
# group and serve the registry gateway on loopback 443.
CAPABILITIES = ['CAP_CHOWN', 'CAP_DAC_OVERRIDE', 'CAP_FOWNER', 'CAP_FSETID', 'CAP_KILL', 'CAP_SETGID',
                'CAP_SETUID', 'CAP_NET_BIND_SERVICE']
PROCESS_ARGS = {'build': ['/usr/bin/python3', '-I', '/guest.py'],
                'native': ['/usr/bin/python3', '-I', '-S', '/root/guest.py'],
                'compute': ['/usr/bin/python3', '-I', '-S', '/guest.py']}
RO, RW, RW_NOEXEC = 'ro', 'rw', 'rw-noexec'
MOUNT_OPTIONS = {RO: ['ro', 'nosuid', 'nodev', 'bind'], RW: ['rw', 'nosuid', 'nodev', 'bind'],
                 RW_NOEXEC: ['rw', 'nosuid', 'nodev', 'noexec', 'bind']}
# §6 bind rows: guest path -> (access, modes that mount it).
BIND_ROWS = {
    '/usr': (RO, MODES), '/etc/alternatives': (RO, ('build',)),
    '/workspace': (RW, ('build',)), '/root/control': (RW_NOEXEC, ('build', 'compute')),
    '/toolchain': (RO, ('build',)), '/cargo/registry': (RO, ('build',)), '/cargo/git': (RO, ('build',)),
    '/ort-cache': (RO, ('build', 'compute')), '/ci-runtime': (RW, ('build',)),
    '/ci-git-objects': (RO, ('build',)), '/build-cache': (RW, ('build',)), '/native': (RO, ('native',)),
    # #3135: compute dependency preparation only, always with /root/control and never with /ort-cache.
    '/cache': (RW, ('compute',)),
}
COMPUTE_PREPARE = {'/cache', '/root/control'}
REQUIRED_BINDS = {'build': {'/usr', '/etc/alternatives', '/workspace', '/root/control'},
                  'native': {'/usr', '/native'}, 'compute': {'/usr'}}
# A workspace segment may hold single inner spaces (#3143): never leading, trailing or doubled.
NODE_MODULES = re.compile(r'/workspace(/[A-Za-z0-9@+_-][A-Za-z0-9@+._-]*( [A-Za-z0-9@+._-]+)*)*/node_modules\Z')
TMPFS_ROWS = {'build': ['/tmp', '/home/worker'], 'native': ['/tmp', '/home/worker', '/workspace'],
              'compute': ['/tmp', '/home/worker', '/work', '/outputs']}
# #3135: compute's tmpfs rows are capped like the KVM compute guest's.
COMPUTE_TMPFS_SIZES = {'/tmp': 'size=128m', '/home/worker': 'size=16m', '/work': 'size=256m', '/outputs': 'size=64m'}
DROPPED_ENTRIES = ('dev/console', 'init')
DROPPED_TREES = ('bootstrap', 'modules')


def d6_resources(memory_mb):
    """D6: guest memory plus the sentry and gofer overhead, 2 CPUs, 512 pids."""
    if type(memory_mb) is not int or not 512 <= memory_mb <= 4096:
        raise Unavailable('invalid sandbox memory')
    return {'memory': {'limit': (memory_mb + OVERHEAD_MB) * MIB},
            'cpu': {'quota': 200000, 'period': 100000}, 'pids': {'limit': 512}}


def _tmpfs(destination, mode=None):
    options = ['nosuid', 'nodev'] + ([COMPUTE_TMPFS_SIZES[destination]] if mode == 'compute' else [])
    options += ['mode=1777'] if destination == '/tmp' else ['mode=0700'] if destination in ('/work', '/outputs') else []
    return {'destination': destination, 'type': 'tmpfs', 'source': 'tmpfs', 'options': options}


def _binds(mounts, mode):
    """§6 bind rows from (guest path, host source, readonly) triples. Anything else refuses."""
    rows, seen, node_modules = [], set(), 0
    for row in mounts:
        if not (isinstance(row, (tuple, list)) and len(row) == 3 and type(row[2]) is bool):
            raise Unavailable('invalid sandbox mount')
        destination, source, readonly = str(row[0]), str(row[1]), row[2]
        if destination in seen or not Path(source).is_absolute():
            raise Unavailable('invalid sandbox mount')
        seen.add(destination)
        if mode == 'build' and NODE_MODULES.match(destination):
            node_modules += 1
            if node_modules > 16:
                raise Unavailable('too many sandbox dependency mounts')
            access = RO
        elif destination in BIND_ROWS and mode in BIND_ROWS[destination][1]:
            access = BIND_ROWS[destination][0]
        else:
            raise Unavailable('sandbox mount is not in the mount table')
        if (access == RO) != readonly:
            raise Unavailable('sandbox mount access differs from the mount table')
        if destination == '/etc/alternatives' or (destination, mode) == ('/usr', 'build'):
            if source != destination:
                raise Unavailable('sandbox system mount must be the host path')
        rows.append({'destination': destination, 'type': 'bind', 'source': source,
                     'options': list(MOUNT_OPTIONS[access])})
    if not REQUIRED_BINDS[mode] <= seen:
        raise Unavailable('sandbox mount table is incomplete')
    if mode == 'compute' and seen & COMPUTE_PREPARE and (not COMPUTE_PREPARE <= seen or '/ort-cache' in seen):
        raise Unavailable('compute preparation takes exactly its cache and control rows')
    return rows


def bundle_config(mounts, mode, memory_mb):
    """The exact config.json for one launch: the launcher's allowlisted shape (B10)."""
    if mode not in MODES:
        raise Unavailable('invalid sandbox mode')
    return {
        'ociVersion': OCI_VERSION,
        'process': {'terminal': False, 'user': {'uid': 0, 'gid': 0}, 'args': list(PROCESS_ARGS[mode]),
                    'env': list(PROCESS_ENV), 'cwd': '/',
                    'capabilities': {key: list(CAPABILITIES) for key in ('bounding', 'effective', 'permitted')},
                    'noNewPrivileges': False},
        'root': {'path': 'rootfs', 'readonly': False},
        'hostname': 'jarvis-sandbox',
        'mounts': [{'destination': '/proc', 'type': 'proc', 'source': 'proc'},
                   *[_tmpfs(path, mode) for path in TMPFS_ROWS[mode]], *_binds(mounts, mode)],
        # B5: the launcher, never the bundle, sets linux.cgroupsPath.
        'linux': {'namespaces': [{'type': name} for name in NAMESPACES], 'resources': d6_resources(memory_mb)},
    }


def check_bundle_config(config, mode, memory_mb):
    """Refuse any config that is not exactly what bundle_config writes for its own mounts."""
    try:
        resources = config['linux']['resources']
        env = config['process']['env']
        binds = [(row['destination'], row['source'], 'ro' in row['options'])
                 for row in config['mounts'] if row['type'] == 'bind']
    except (KeyError, TypeError):
        raise Unavailable('malformed sandbox bundle config') from None
    if env != PROCESS_ENV:
        raise Unavailable('sandbox process environment is PATH and LANG only')
    if resources != d6_resources(memory_mb):
        raise Unavailable('sandbox resources differ from D6')
    if config != bundle_config(binds, mode, memory_mb):
        raise Unavailable('sandbox bundle config differs from the launcher schema')


def _write_rootfs(rootfs, entries):
    """The entry list minus what only a KVM boot needs: console, busybox, modules and /init."""
    for name, mode, data, _major, _minor in entries:
        parts = Path(name).parts
        if not parts or Path(name).is_absolute() or any(part in ('.', '..') for part in parts):
            raise Unavailable('invalid sandbox rootfs entry')
        if name in DROPPED_ENTRIES or parts[0] in DROPPED_TREES:
            continue
        path = rootfs.joinpath(*parts)
        kind = stat.S_IFMT(mode)
        if kind == stat.S_IFDIR:
            path.mkdir()
            path.chmod(stat.S_IMODE(mode))
        elif kind == stat.S_IFREG:
            descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)
            with os.fdopen(descriptor, 'wb') as stream:
                stream.write(data)
            path.chmod(stat.S_IMODE(mode))
        elif kind == stat.S_IFLNK:
            os.symlink(data.decode(), path)
        else:
            raise Unavailable('sandbox rootfs holds no device entries')


def oci_bundle(entries, mounts, mode, *, private_dir, memory_mb):
    """Write <private dir>/bundle/{config.json,rootfs}; return (config_path, rootfs_dir)."""
    config = bundle_config(mounts, mode, memory_mb)
    check_bundle_config(config, mode, memory_mb)
    bundle = Path(private_dir) / 'bundle'
    bundle.mkdir(mode=0o700)
    rootfs = bundle / 'rootfs'
    rootfs.mkdir()
    rootfs.chmod(0o755)
    _write_rootfs(rootfs, entries)
    config_path = bundle / 'config.json'
    descriptor = os.open(config_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)
    with os.fdopen(descriptor, 'w') as stream:
        json.dump(config, stream)
    return config_path, rootfs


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
        'ociVersion': OCI_VERSION, 'hostname': 'jarvis-smoke', 'root': {'path': 'rootfs', 'readonly': False},
        'process': {'user': {'uid': 0, 'gid': 0}, 'cwd': '/', 'env': list(PROCESS_ENV),
                    'args': ['/usr/bin/python3', '-I', '/smoke-probe.py', str(os.getuid()), str(os.getgid())],
                    'capabilities': {kind: caps for kind in ('bounding', 'effective', 'permitted')}},
        'mounts': [{'destination': '/proc', 'type': 'proc', 'source': 'proc'}, _tmpfs('/tmp'),
                   {'destination': '/usr', 'type': 'bind', 'source': '/usr', 'options': list(MOUNT_OPTIONS[RO])}],
        'linux': {'namespaces': [{'type': kind} for kind in NAMESPACES], 'resources': d6_resources(memory_mb)},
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
