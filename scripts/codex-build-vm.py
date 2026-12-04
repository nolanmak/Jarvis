#!/usr/bin/env python3
"""Disposable KVM builds. Callers supply a source snapshot, never a checkout.

Runtime configuration is owner-private operator state. No network device, host
home, daemon environment or host process namespace is made available to jobs.
"""
import gzip
from contextlib import ExitStack, contextmanager
import importlib.util
import json
import os
from pathlib import Path
import signal
import shutil
import shlex
import stat
import subprocess
import sys
import tempfile
import time

PROXY_SPEC = importlib.util.spec_from_file_location('jarvis_dependency_proxy',
    Path(__file__).with_name('build-dependency-proxy.py'))
dependency_proxy = importlib.util.module_from_spec(PROXY_SPEC)
PROXY_SPEC.loader.exec_module(dependency_proxy)
SANDBOX_SPEC = importlib.util.spec_from_file_location('jarvis_sandbox_backend',
    Path(__file__).with_name('sandbox_backend.py'))
sandbox = importlib.util.module_from_spec(SANDBOX_SPEC)
SANDBOX_SPEC.loader.exec_module(sandbox)

MAX_OUTPUT = 8 * 1024 * 1024
# #3259: the supervisor log tail kept as private evidence when it fails.
FAILURE_LOG_TAIL = 4096
FAILURE_EVIDENCE_KEEP = 16


# One failure type across BVM and the launch module it boots guests through.
Unavailable = sandbox.Unavailable


class CommandTimedOut(Unavailable):
    """Controller deadline, distinct from guest-supplied failure text."""


class ExecutionFailed(Unavailable):
    """Controller observed a failed supervisor after verified cleanup."""
    evidence = None  # Private log-tail path; never part of the public text.


class CleanupUnverified(Unavailable):
    """Controller could not prove descendant cleanup after execution."""


@contextmanager
def command_directory(*, prefix, dir):
    # No implicit finalizer: a missing cleanup proof must retain the resources
    # a detached VM may still be using, including on exception unwinding.
    with command_paths(tempfile.mkdtemp(prefix=prefix, dir=dir)) as directory:
        yield directory


@contextmanager
def command_paths(directory):
    retained = False
    try:
        yield directory
    except CleanupUnverified:
        retained = True
        raise
    finally:
        if not retained:
            shutil.rmtree(directory)


def keep_failure_evidence(log, directory, status):
    """Keep the supervisor log tail in an owner-only file; return its path.

    #3259: the log held the only record of why the sandbox supervisor
    failed, and it was discarded. The tail may contain guest output, so it
    goes only to a private file. The worker log gets the path and status.
    Evidence is best effort: it never replaces the execution failure.
    """
    kept = None
    if directory is not None:
        try:
            directory = Path(directory)
            directory.mkdir(mode=0o700, exist_ok=True)
            info = directory.lstat()
            if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
                raise OSError('failure evidence directory is not private')
            log.seek(0, os.SEEK_END)
            log.seek(max(0, log.tell() - FAILURE_LOG_TAIL))
            tail = log.read(FAILURE_LOG_TAIL)
            path = directory / f'supervisor-{time.time_ns():020d}-{os.getpid()}.log'
            descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)
            with os.fdopen(descriptor, 'wb') as stream:
                stream.write(tail)
            kept = path
            old = sorted(entry for entry in directory.iterdir()
                         if entry.name.startswith('supervisor-') and entry.name.endswith('.log'))
            for entry in old[:-FAILURE_EVIDENCE_KEEP]:
                entry.unlink(missing_ok=True)
        except (OSError, ValueError):
            pass
    print(f'WARN jarvis build VM supervisor exited with status {status}; '
          f'private log tail: {kept if kept is not None else "not kept"}', file=sys.stderr, flush=True)
    return kept


def cleanup_verified(path):
    try:
        descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
        with os.fdopen(descriptor, 'rb') as stream:
            info = os.fstat(stream.fileno())
            return (stat.S_ISREG(info.st_mode) and info.st_uid == os.getuid() and info.st_nlink == 1
                    and not info.st_mode & 0o077 and info.st_size <= 64
                    and stream.read(65) == b'all-descendants-reaped\n')
    except OSError:
        return False


def private_json(path, owners=None):
    """Owner-private JSON. `owners` (gVisor only) also admits the B2 sandbox uid's 0644 files (B11)."""
    descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(descriptor) as stream:
        info = os.fstat(stream.fileno())
        if not dependency_proxy.request_trusted(info, owners) or info.st_size > MAX_OUTPUT:
            raise Unavailable('VM configuration or receipt is not owner-private')
        return json.load(stream)


# runtime.json v2 (spec D9): every pinned gVisor file and the root launcher are
# root-owned, never group or other writable, and hashed on every load.
PINNED_OWNER = 0
LAUNCHER = Path('/usr/local/libexec/jarvis-runsc')
V2_REQUIRED = {'version', 'gvisor_dir', 'gvisor_manifest', 'launcher_sha256', 'memory_mb'}


def _sha256(path):
    import hashlib
    descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
    with os.fdopen(descriptor, 'rb') as stream:
        info = os.fstat(stream.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_uid != PINNED_OWNER or info.st_mode & 0o022:
            raise OSError('pinned file is not a trusted regular file')
        digest = hashlib.sha256()
        for chunk in iter(lambda: stream.read(1 << 20), b''):
            digest.update(chunk)
        return digest.hexdigest()


def verify_gvisor_dir(directory, manifest):
    """Every file under the dir, no more and no less, matches the manifest; no link, no loose mode."""
    status = 'build-config-gvisor-mismatch'
    try:
        if not isinstance(directory, str) or not isinstance(manifest, dict) or not manifest:
            raise Unavailable(status)
        root = Path(directory)
        if not root.is_absolute() or os.path.normpath(directory) != directory:
            raise Unavailable(status)
        seen = {}
        for base, dirs, files in os.walk(root, followlinks=False):
            info = os.lstat(base)
            if not stat.S_ISDIR(info.st_mode) or info.st_uid != PINNED_OWNER or info.st_mode & 0o022:
                raise Unavailable(status)
            for name in sorted(files + [d for d in dirs if os.path.islink(os.path.join(base, d))]):
                path = Path(base) / name
                seen[path.relative_to(root).as_posix()] = _sha256(path)
        if seen != manifest:
            raise Unavailable(status)
    except OSError:
        raise Unavailable(status) from None


def verify_launcher(expected):
    try:
        if not isinstance(expected, str) or _sha256(LAUNCHER) != expected:
            raise Unavailable('build-config-launcher-mismatch')
    except OSError:
        raise Unavailable('build-config-launcher-mismatch') from None


class Runtime:
    @classmethod
    def load(cls, path):
        config = private_json(path)
        version = config.get('version', 1)
        if type(version) is not int or version not in (1, 2):
            raise Unavailable('build-config-version-unsupported')
        optional = {'toolchain', 'registry', 'cargo_git', 'ort_cache'}
        if version == 2:
            # The version alone picks the launch path; the QEMU keys are forbidden here.
            if (set(config) - optional != V2_REQUIRED or type(config['memory_mb']) is not int
                    or not 512 <= config['memory_mb'] <= 4096):
                raise Unavailable('invalid VM runtime configuration')
            verify_gvisor_dir(config['gvisor_dir'], config['gvisor_manifest'])
            verify_launcher(config['launcher_sha256'])
            cls.check_dependencies(config, optional)
            instance = cls()
            instance.config = config
            return instance
        expected = {'qemu', 'kernel', 'busybox', 'firmware', 'data_dir', 'library_dir', 'module_dir', 'modules', 'memory_mb'}
        if not expected <= set(config) or set(config) - expected - optional or type(config['memory_mb']) is not int or not 512 <= config['memory_mb'] <= 4096:
            raise Unavailable('invalid VM runtime configuration')
        if not isinstance(config['modules'], list) or not 1 <= len(config['modules']) <= 32:
            raise Unavailable('invalid VM kernel modules')
        cls.check_dependencies(config, optional)
        for raw in [config[key] for key in expected - {'modules', 'memory_mb'}] + config['modules']:
            candidate = Path(raw)
            info = candidate.stat()
            if not candidate.is_absolute() or info.st_uid not in (0, os.getuid()) or info.st_mode & 0o022:
                raise Unavailable('VM runtime artifact is not trusted')
        instance = cls()
        instance.config = config
        return instance

    @staticmethod
    def check_dependencies(config, optional):
        for key in optional & set(config):
            # Dependency trees are untrusted guest inputs, not host executables.
            # Cargo commonly creates them group-writable; export them read-only.
            if not isinstance(config[key], str):
                raise Unavailable('invalid read-only dependency directory')
            candidate = Path(config[key])
            if not candidate.is_absolute() or not candidate.is_dir():
                raise Unavailable('invalid read-only dependency directory')
            if key == 'ort_cache' and candidate.resolve() != candidate:
                raise Unavailable('ONNX dependency cache must be a literal directory')
            if key == 'toolchain':
                info = candidate.stat()
                if info.st_uid not in (0, os.getuid()) or info.st_mode & 0o022:
                    raise Unavailable('VM executable toolchain is not trusted')


def initrd(entries, max_bytes=None, max_image_bytes=None):
    """Build newc directly: no root-owned device nodes needed on the host.

    The optional ceilings bound the uncompressed archive and the compressed
    image at their actual encoded sizes, so a caller that boots untrusted-sized
    inputs never relies on its own pre-read accounting.
    """
    for budget in (max_bytes, max_image_bytes):
        if budget is not None and (type(budget) is not int or budget <= 0):
            raise Unavailable('invalid VM initrd byte budget')
    archive = bytearray()
    for inode, (name, mode, data, major, minor) in enumerate([*entries, ('TRAILER!!!', 0, b'', 0, 0)], 1):
        encoded = name.encode() + b'\0'
        fields = [inode, mode, 0, 0, 1, 0, len(data), 0, 0, major, minor, len(encoded), 0]
        header = b'070701' + ''.join(f'{value:08x}' for value in fields).encode() + encoded
        next_size = (len(archive) + len(header) + 3) // 4 * 4
        next_size = (next_size + len(data) + 3) // 4 * 4
        if max_bytes is not None and next_size > max_bytes:
            raise Unavailable('VM initrd exceeds byte budget')
        archive.extend(header)
        archive.extend(b'\0' * (-len(archive) % 4))
        archive.extend(data)
        archive.extend(b'\0' * (-len(archive) % 4))
    image = gzip.compress(bytes(archive), mtime=0)
    if max_image_bytes is not None and len(image) > max_image_bytes:
        raise Unavailable('VM compressed initrd exceeds byte budget')
    return image


GUEST_RUNNER = dependency_proxy.GUEST_PROXY + r'''
import ctypes,json,os,re,selectors,signal,subprocess
from pathlib import Path
job=json.loads(Path('/job.json').read_text())
uid=job['uid'];gid=job['gid']
GVISOR=job.get('sandbox')=='gvisor'
os.makedirs('/home/worker',mode=0o700,exist_ok=True)
os.chown('/home/worker',uid,gid)
os.chown('/cargo',uid,gid)
Path('/etc/passwd').write_text(f'root:x:0:0:root:/root:/bin/sh\nworker:x:{uid}:{gid}:worker:/home/worker:/bin/sh\n')
Path('/etc/group').write_text(f'root:x:0:\nworker:x:{gid}:\n')
Path('/etc/hosts').write_text('127.0.0.1 localhost registry.npmjs.org index.crates.io static.crates.io\n::1 localhost\n')
environment={'PATH':'/toolchain/bin:/usr/bin:/bin','HOME':'/home/worker','USER':'worker','LOGNAME':'worker',
    'LANG':'C.UTF-8','TMPDIR':'/tmp','CARGO_HOME':'/cargo','CARGO_NET_OFFLINE':'true','CARGO_TARGET_DIR':'/workspace/target'}
def seed_build_cache():
    # Session build cache (#1036): persistent target and Cargo home. Seed the
    # Cargo home once per image from the read-only operator caches.
    import shutil
    cache=Path('/build-cache')
    for name in ('target','cargo-home'):
        (cache/name).mkdir(exist_ok=True)
        if not GVISOR: os.chown(cache/name,uid,gid)
    home=cache/'cargo-home'
    if not (home/'.jarvis-seeded').exists():
        for source,destination in (('/cargo/registry/cache','registry/cache'),('/cargo/registry/index','registry/index'),('/cargo/git','git')):
            if Path(source).is_dir() and any(Path(source).iterdir()):
                shutil.copytree(source,home/destination,symlinks=True,dirs_exist_ok=True)
        if not GVISOR:
            # Under gVisor the cache is host-backed and already the worker's (D3).
            for base,dirs,files in os.walk(home):
                for name in [*dirs,*files]:
                    os.lchown(os.path.join(base,name),uid,gid)
        (home/'.jarvis-seeded').touch()
        if not GVISOR: os.chown(home/'.jarvis-seeded',uid,gid)
if job.get('build_cache'):
    environment.update({'CARGO_HOME':'/build-cache/cargo-home','CARGO_TARGET_DIR':'/build-cache/target'})
environment.update(job['environment'])
if job.get('ort_cache'):
    # ort-sys uses its target/distribution hash beneath this cache. Export only
    # the explicit operator dependency tree; never the host's cache or HOME.
    environment['ORT_CACHE_DIR']='/ort-cache'
if job.get('ci_context'):
    environment.update({'GIT_ALTERNATE_OBJECT_DIRECTORIES':'/ci-git-objects','GIT_CONFIG_NOSYSTEM':'1','RUSTUP_TOOLCHAIN':'/toolchain','CARGO_NET_OFFLINE':'false',
        'CARGO_BUILD_JOBS':'1','CARGO_PROFILE_DEV_DEBUG':'0','CARGO_PROFILE_TEST_DEBUG':'0'})
# B11: under gVisor the host reads what sandbox root writes here as another uid.
HOST_READ=0o644 if GVISOR else 0o600
registry=make_proxy('/root/control',mode=HOST_READ)
environment.update({'NODE_EXTRA_CA_CERTS':'/etc/jarvis-registry-ca.pem',
    'CARGO_HTTP_CAINFO':'/etc/jarvis-registry-ca.pem', 'NPM_CONFIG_AUDIT':'false',
    'NPM_CONFIG_UPDATE_NOTIFIER':'false'})
# Use the matching, read-only system headers for native addons. No package code
# runs here: this probes only the trusted runtime's Node executable and headers.
headers=Path('/usr/include/node/node_version.h')
if headers.is_file() and Path('/usr/bin/node').is_file():
    try:
        text=headers.read_text()
        version='v'+'.'.join(re.search(r'^#define NODE_'+part+r'_VERSION\s+(\d+)',text,re.M).group(1)
            for part in ('MAJOR','MINOR','PATCH'))
        installed=subprocess.check_output(['/usr/bin/node','--version'],env={'PATH':'/usr/bin:/bin'},
            stderr=subprocess.DEVNULL,timeout=5,text=True).strip()
        if version==installed:
            environment.update({'npm_config_nodedir':'/usr','npm_config_build_from_source':'true'})
    except (OSError,AttributeError,subprocess.SubprocessError):
        pass
libc=ctypes.CDLL(None)
def own_rootfs():
    # B1: the service user wrote the rootfs, so inside the sandbox the worker would own
    # it. Hand it to sandbox root before the drop; tmpfs and overlay chowns apply.
    for path in ('/','/etc','/root'): os.chown(path,0,0)
    for path in ('/root','/root/control'): os.chmod(path,0o700)
    for path in ('/etc/passwd','/etc/group'): os.chown(path,0,0); os.chmod(path,0o644)
def worker():
    if libc.prctl(38,1,0,0,0)!=0: raise OSError('cannot enforce no-new-privileges')
    if GVISOR:
        # B4: a fork error below the sandbox's pids.max 512, not a killed sandbox.
        import resource
        resource.setrlimit(resource.RLIMIT_NPROC,(448,448))
    os.setgroups([]); os.setgid(gid); os.setuid(uid)
    os.umask(0o022)
if GVISOR: own_rootfs()
try:
    if job.get('build_cache') and GVISOR:
        # The cache is host-backed: only the worker writes it, so the host
        # sees the service user's files, never the sandbox uid's (D3, D10).
        import errno
        seeder=os.fork()
        if seeder==0:
            try: worker(); seed_build_cache(); os._exit(0)
            except OSError as error:
                full=error.errno in (errno.ENOSPC,errno.EDQUOT) or 'No space left on device' in str(error)
                os._exit(28 if full else 1)
            except BaseException: os._exit(1)
        code=os.waitstatus_to_exitcode(os.waitpid(seeder,0)[1])
        if code: raise OSError(errno.ENOSPC if code==28 else errno.EIO,'build cache seeding failed')
    elif job.get('build_cache'):
        seed_build_cache()
    process=subprocess.Popen(job['argv'],cwd='/workspace',env=environment,
        stdin=subprocess.DEVNULL,stdout=subprocess.PIPE,stderr=subprocess.PIPE,
        start_new_session=True,preexec_fn=worker)
    threading.Thread(target=registry.serve_forever,daemon=True).start()
    outputs={'stdout':bytearray(),'stderr':bytearray()}
    size=0; exceeded=False
    with selectors.DefaultSelector() as streams:
        streams.register(process.stdout,selectors.EVENT_READ,'stdout')
        streams.register(process.stderr,selectors.EVENT_READ,'stderr')
        while streams.get_map() and not exceeded:
            for key,_ in streams.select():
                chunk=os.read(key.fileobj.fileno(),65536)
                if not chunk:
                    streams.unregister(key.fileobj); key.fileobj.close(); continue
                size+=len(chunk)
                if size>8*1024*1024:
                    exceeded=True; break
                outputs[key.data].extend(chunk)
    if exceeded:
        # The entire guest is shut down after this receipt, including detached
        # descendants. Kill the foreground group promptly to stop its output.
        try: os.killpg(process.pid,signal.SIGKILL)
        except ProcessLookupError: pass
        process.wait()
        result={'error':'VM command exceeded output limit'}
    else:
        result={'exit_code':process.wait(),**{key:value.decode('utf-8','replace') for key,value in outputs.items()}}
        if len(result['stdout'].encode())+len(result['stderr'].encode())>8*1024*1024:
            result={'error':'VM command exceeded output limit'}
except OSError as error:
    import errno
    # copytree aggregates per-file failures into shutil.Error without an errno.
    full=error.errno in (errno.ENOSPC,errno.EDQUOT) or 'No space left on device' in str(error)
    result={'error':'VM build cache is full' if full else 'VM command could not start'}
path=Path('/root/control/outcome.json')
with path.open('w') as receipt:
    os.chmod(path,HOST_READ);json.dump(result,receipt);receipt.flush();os.fsync(receipt.fileno())

'''


# #1036: a session build cache is a raw ext4 image attached as a virtio disk
# and mounted here. It holds the Cargo target directory and Cargo home. It is
# not a 9p share: the guest's 9p client stores timestamps to the second, which
# makes Cargo rebuild every dependency. The host never mounts the image.
BUILD_CACHE_MOUNT = '/build-cache'


# The launch module owns the guest argv (spec D1); kept here for existing callers.
qemu_command = sandbox.qemu_command


def validate_snapshot_links(workspace):
    # Native package builds may link their own artifacts inside the disposable
    # snapshot. Account for every alias by inode; an unaccounted link may expose
    # a host file and must refuse. Directory symlinks never expand the census.
    groups = {}
    for base, dirs, files in os.walk(workspace, followlinks=False):
        for name in files:
            path = Path(base) / name
            info = path.lstat()
            if not stat.S_ISREG(info.st_mode):
                continue
            key = (info.st_dev, info.st_ino)
            expected, paths = groups.setdefault(key, (info.st_nlink, []))
            if info.st_nlink != expected:
                raise Unavailable('VM snapshot hard links changed during validation')
            paths.append(path)
    for identity, (expected, paths) in groups.items():
        if len(paths) != expected:
            raise Unavailable('VM snapshot must not contain host hard links')
        for path in paths:
            info = path.lstat()
            if not stat.S_ISREG(info.st_mode) or (info.st_dev, info.st_ino, info.st_nlink) != (*identity, expected):
                raise Unavailable('VM snapshot hard links changed during validation')


def run(runtime, workspace, argv, environment, timeout=120, node_modules=None, node_workspaces=(), download_info=None,
        scratch_dir=None, build_cache=None, storage_lease=None, ci_context=None, cleanup_receipt=None,
        failure_evidence=None):
    """Execute argv in a disposable source snapshot; return after verified VM exit.

    `failure_evidence` is an owner-only directory that keeps the supervisor
    log tail when the supervisor exits non-zero (#3259).

    `scratch_dir` holds the VM's private control files (default temp dir when
    omitted). `build_cache` outlives this command, owned by the caller: its
    target directory and Cargo home make later builds incremental. Under KVM
    (v1) it is an ext4 image; under gVisor (v2) a private directory (D10).
    """
    workspace = Path(workspace)
    if os.getuid() == 0:
        raise Unavailable('VM builds require an unprivileged host account')
    if not workspace.is_absolute() or workspace.is_symlink() or not workspace.is_dir():
        raise Unavailable('VM workspace must be a disposable absolute directory')
    if not argv or not all(isinstance(arg, str) and '\0' not in arg for arg in argv):
        raise Unavailable('invalid VM command arguments')
    allowed_environment = {'PATH', 'HOME', 'LANG', 'LC_ALL', 'TERM', 'CARGO_HOME', 'RUSTUP_HOME',
        'RUSTUP_TOOLCHAIN', 'CARGO_TARGET_DIR', 'CARGO_NET_OFFLINE', 'NPM_CONFIG_CACHE',
        'NPM_CONFIG_USERCONFIG', 'NPM_CONFIG_GLOBALCONFIG'}
    if set(environment) - allowed_environment:
        raise Unavailable('unexpected VM environment variable')
    if scratch_dir is not None:
        scratch = Path(scratch_dir)
        if not scratch.is_absolute() or scratch.is_symlink() or not scratch.is_dir():
            raise Unavailable('VM scratch directory must be an absolute directory')
    cache_directory = sandbox.version(getattr(runtime, 'config', None) or {}) == sandbox.GVISOR
    if build_cache is not None:
        cache = Path(build_cache)
        try:
            info = cache.lstat()
        except OSError:
            info = None
        if cache_directory:
            if (not cache.is_absolute() or info is None or not stat.S_ISDIR(info.st_mode)
                    or info.st_uid != os.getuid() or info.st_mode & 0o077):
                raise Unavailable('invalid build cache directory')
        elif (not cache.is_absolute() or info is None or not stat.S_ISREG(info.st_mode) or info.st_nlink != 1
                or info.st_uid != os.getuid() or info.st_mode & 0o077):
            raise Unavailable('invalid build cache image')
    validate_snapshot_links(workspace)
    node_mounts = list(node_workspaces)
    if node_modules is not None:
        node_mounts.append(('node_modules', node_modules))
    if len(node_mounts) > 16:
        raise Unavailable('too many npm workspace dependency roots')
    seen = set()
    for relative, source in node_mounts:
        relative, source = Path(relative), Path(source)
        if (relative.is_absolute() or '..' in relative.parts or relative.name != 'node_modules'
                or 'node_modules' in relative.parts[:-1] or relative in seen):
            raise Unavailable('invalid npm dependency mount destination')
        seen.add(relative)
        for index in range(1, len(relative.parts) + 1):
            target = workspace.joinpath(*relative.parts[:index])
            if target.is_symlink() or (target.exists() and not target.is_dir()):
                raise Unavailable('npm dependency mount traverses a non-directory or symlink')
        if not source.is_absolute() or source.resolve() != source or not source.is_dir():
            raise Unavailable('invalid read-only npm dependency directory')
    if ci_context is not None:
        if set(ci_context)!={'state','git_objects','runner','contract'}:
            raise Unavailable('invalid controller CI context')
        for key in ('state','git_objects'):
            path=Path(ci_context[key]);info=path.lstat()
            if (not path.is_absolute() or path.resolve()!=path or not stat.S_ISDIR(info.st_mode)
                    or info.st_uid!=os.getuid() or info.st_mode&0o002 or (key=='state' and info.st_mode&0o022) or path.is_relative_to(workspace)
                    or workspace.is_relative_to(path)):
                raise Unavailable('CI state and Git objects require separate owned directories')
            if key=='state' and info.st_mode&0o077:raise Unavailable('CI state is not private')
        for key in ('runner','contract'):
            if not isinstance(ci_context[key],bytes) or not 0<len(ci_context[key])<=2*1024*1024:
                raise Unavailable('invalid controller CI bundle')
    if cleanup_receipt is not None:
        cleanup_receipt = Path(cleanup_receipt)
        parent = cleanup_receipt.parent
        info = parent.lstat()
        if (not cleanup_receipt.is_absolute() or cleanup_receipt.name != 'cleanup-complete'
                or parent.resolve() != parent or not stat.S_ISDIR(info.st_mode)
                or info.st_uid != os.getuid() or info.st_mode & 0o077
                or parent == workspace or parent.is_relative_to(workspace)
                or os.path.lexists(cleanup_receipt)):
            raise Unavailable('cleanup receipt requires a fresh controller-private path')
    config = runtime.config
    gvisor = sandbox.version(config) == sandbox.GVISOR
    with command_directory(prefix='jarvis-build-vm-', dir=scratch_dir) as temporary:
        private = Path(temporary)
        control = private / 'control'; control.mkdir(mode=0o700)
        openssl = shutil.which('openssl', path=os.defpath)
        if not openssl:
            raise Unavailable('registry gateway requires the trusted OpenSSL executable')
        info = Path(openssl).stat()
        if info.st_uid not in (0, os.getuid()) or info.st_mode & 0o022:
            raise Unavailable('registry gateway OpenSSL executable is untrusted')
        certificate, key = private / 'registry-ca.pem', private / 'registry-key.pem'
        try:
            subprocess.run([openssl, 'req', '-x509', '-newkey', 'rsa:2048', '-nodes',
                '-keyout', str(key), '-out', str(certificate), '-days', '1',
                '-subj', '/CN=Jarvis build registry gateway', '-addext',
                'subjectAltName=DNS:registry.npmjs.org,DNS:index.crates.io,DNS:static.crates.io'],
                env={'PATH': os.defpath}, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL, timeout=10, check=True)
        except (OSError, subprocess.SubprocessError) as error:
            raise Unavailable('registry gateway certificate setup failed') from error
        entries = []
        for name in ('bootstrap', 'dev', 'proc', 'sys', 'tmp', 'modules', 'usr', 'workspace', 'etc', 'home',
                     'cargo', 'cargo/registry', 'cargo/git', 'toolchain', 'ort-cache', 'etc/alternatives'):
            entries.append((name, stat.S_IFDIR | (0o1777 if name == 'tmp' else 0o755), b'', 0, 0))
        entries.extend([('root', stat.S_IFDIR | 0o700, b'', 0, 0), ('root/control', stat.S_IFDIR | 0o700, b'', 0, 0)])
        entries.extend([('etc/jarvis-registry-ca.pem', stat.S_IFREG | 0o444, certificate.read_bytes(), 0, 0),
                        ('root/registry-key.pem', stat.S_IFREG | 0o400, key.read_bytes(), 0, 0)])
        entries.append(('dev/console', stat.S_IFCHR | 0o600, b'', 5, 1))
        if not gvisor:  # A KVM boot needs busybox and modules; a gVisor bundle drops them (D5).
            entries.append(('bootstrap/busybox', stat.S_IFREG | 0o755, Path(config['busybox']).read_bytes(), 0, 0))
        for name in ('sh', 'mount', 'ip', 'insmod', 'poweroff'):
            entries.append(('bootstrap/' + name, stat.S_IFLNK | 0o777, b'busybox', 0, 0))
        for name in ('bin', 'sbin', 'lib', 'lib64'):
            entries.append((name, stat.S_IFLNK | 0o777, ('usr/' + name).encode(), 0, 0))
        for name, target in [('cc', '/usr/bin/gcc'), ('c++', '/usr/bin/g++'), ('cpp', '/usr/bin/cpp')]:
            entries.append(('etc/alternatives/' + name, stat.S_IFLNK | 0o777, target.encode(), 0, 0))
        module_commands = []
        for index, path in enumerate([] if gvisor else config['modules']):
            name = f'modules/{index}.ko'
            entries.append((name, stat.S_IFREG | 0o600, Path(path).read_bytes(), 0, 0))
            module_commands.append(f'insmod /{name} || poweroff -f')
        dependency_mounts = []
        shares = [('runtime', Path('/usr'), True), ('workspace', workspace, False), ('control', control, False)]
        if ci_context is not None:
            entries.extend((name,stat.S_IFDIR|0o755,b'',0,0) for name in ('ci-runtime','ci-git-objects','ci-tools'))
            entries.extend([('ci-tools/runner.py',stat.S_IFREG|0o444,ci_context['runner'],0,0),
                            ('ci-tools/contract.json',stat.S_IFREG|0o444,ci_context['contract'],0,0)])
            shares.extend([('ci_runtime',Path(ci_context['state']),False),('ci_objects',Path(ci_context['git_objects']),True)])
            dependency_mounts.extend([
                'mount -t 9p -o trans=virtio,version=9p2000.L,nosuid,nodev ci_runtime /ci-runtime || poweroff -f',
                'mount -t 9p -o trans=virtio,version=9p2000.L,ro,nosuid,nodev ci_objects /ci-git-objects || poweroff -f'])
        if build_cache is not None:
            dependency_mounts.append(f'/bootstrap/busybox mkdir -p {BUILD_CACHE_MOUNT} || poweroff -f')
            dependency_mounts.append(f'mount -t ext4 -o nosuid,nodev,discard /dev/vda {BUILD_CACHE_MOUNT} || poweroff -f')
        for key, destination in [('toolchain', '/toolchain'), ('registry', '/cargo/registry'), ('cargo_git', '/cargo/git'), ('ort_cache', '/ort-cache')]:
            if key in config:
                shares.append((key, Path(config[key]), True))
                dependency_mounts.append(f'mount -t 9p -o trans=virtio,version=9p2000.L,ro,nosuid,nodev {key} {destination} || poweroff -f')
        for index, (relative, source) in enumerate(node_mounts):
            tag = f'node_{index}'
            destination = shlex.quote(str(Path('/workspace') / relative))
            shares.append((tag, Path(source), True))
            dependency_mounts.append(f'/bootstrap/busybox mkdir -p {destination} || poweroff -f')
            dependency_mounts.append(f'mount -t 9p -o trans=virtio,version=9p2000.L,ro,nosuid,nodev {tag} {destination} || poweroff -f')
        boot = '''#!/bootstrap/sh
export PATH=/bootstrap
mount -t devtmpfs devtmpfs /dev
mount -t proc proc /proc
mount -t sysfs sysfs /sys
ip link set lo up
''' + '\n'.join(module_commands) + '''
mount -t 9p -o trans=virtio,version=9p2000.L,ro,nosuid,nodev runtime /usr || poweroff -f
mount -t 9p -o trans=virtio,version=9p2000.L,nosuid,nodev workspace /workspace || poweroff -f
mount -t 9p -o trans=virtio,version=9p2000.L,nosuid,nodev,noexec control /root/control || poweroff -f
''' + '\n'.join(dependency_mounts) + '''
/usr/bin/python3 -I /guest.py
/bootstrap/busybox sync
/bootstrap/busybox umount /build-cache 2>/dev/null
poweroff -f
'''
        job = {'argv': argv, 'environment': environment, 'uid': os.getuid(), 'gid': os.getgid(),
               'build_cache': build_cache is not None, 'ci_context': ci_context is not None, 'ort_cache': 'ort_cache' in config}
        if gvisor:
            job['sandbox'] = 'gvisor'
        entries.extend([('init', stat.S_IFREG | 0o755, boot.encode(), 0, 0),
            ('guest.py', stat.S_IFREG | 0o400, GUEST_RUNNER.encode(), 0, 0),
            ('job.json', stat.S_IFREG | 0o400, json.dumps(job).encode(), 0, 0)])
        # §6 rows for gVisor: the same sources the QEMU shares export, at their guest paths.
        destinations = {'runtime': '/usr', 'workspace': '/workspace', 'control': '/root/control',
                        'ci_runtime': '/ci-runtime', 'ci_objects': '/ci-git-objects', 'toolchain': '/toolchain',
                        'registry': '/cargo/registry', 'cargo_git': '/cargo/git', 'ort_cache': '/ort-cache'}
        destinations.update({f'node_{index}': str(Path('/workspace') / relative) for index, (relative, _) in enumerate(node_mounts)})
        guest_mounts = [(destinations[tag], str(path), readonly) for tag, path, readonly in shares]
        guest_mounts.insert(1, ('/etc/alternatives', '/etc/alternatives', True))
        if gvisor and build_cache is not None:
            guest_mounts.append(('/build-cache', str(build_cache), False))
        owners = sandbox.trusted_owners(config)
        host_environment = {'PATH': os.defpath}
        supervisor = Path(__file__).with_name('provider-supervisor.py')
        cleanup = private / 'cleanup-complete' if cleanup_receipt is None else cleanup_receipt
        broker = dependency_proxy.Broker(control) if owners is None else dependency_proxy.Broker(control, owners=owners)
        if storage_lease is not None:
            storage_lease.check()
            host_environment["JARVIS_STORAGE_LEASE_FD"] = str(storage_lease.fd)
            host_environment["JARVIS_STORAGE_LEASE_FDS"] = ','.join(str(fd) for fd in getattr(storage_lease,'fds',[storage_lease.fd]))
        with tempfile.TemporaryFile(dir=private) as log, ExitStack() as owned:
            if gvisor:
                # The bundle dir outlives an unverified cleanup, like the private dir.
                bundle_dir = owned.enter_context(command_paths(sandbox.new_private_dir('build')))
            launch = sandbox.prepare(sandbox.Spec(runtime=config, mode='build', entries=entries,
                mounts=guest_mounts if gvisor else shares,
                memory_mb=config['memory_mb'], private_dir=bundle_dir if gvisor else private, archive=initrd, qemu_argv=qemu_command,
                build_cache=None if gvisor else build_cache,
                prefix=[sys.executable, '-I', str(supervisor), str(cleanup)], environment=host_environment,
                stdio={'stdin': subprocess.DEVNULL, 'stdout': log, 'stderr': log, 'start_new_session': True,
                       'pass_fds': () if storage_lease is None else tuple(getattr(storage_lease,'fds',[storage_lease.fd]))}))
            process = sandbox.start(launch)
            try:
                deadline = None if timeout is None else time.monotonic() + min(max(timeout, 1), 900)
                while True:
                    if storage_lease is not None:
                        storage_lease.check()
                    remaining = 1 if deadline is None else deadline - time.monotonic()
                    if remaining <= 0:
                        raise CommandTimedOut('VM command timed out')
                    broker.poll(remaining)
                    try:
                        status = process.wait(timeout=min(0.05, max(0.001, remaining)))
                        break
                    except subprocess.TimeoutExpired:
                        continue
                sandbox.recover(launch)
                if not (cleanup_verified(cleanup) and sandbox.cleanup_proven(launch)):
                    raise CleanupUnverified('VM command cleanup could not be verified')
                if status:
                    failure = ExecutionFailed('VM execution failed')
                    failure.evidence = keep_failure_evidence(log, failure_evidence, status)
                    raise failure
                try:
                    result = private_json(control / 'outcome.json', owners)
                except (OSError, ValueError) as exc:
                    raise Unavailable('VM did not produce a trusted command result') from exc
                if 'error' in result:
                    raise Unavailable(result['error'])
                if download_info is not None:
                    download_info.update(requests=broker.requests, bytes=broker.bytes)
                if set(result) != {'exit_code', 'stdout', 'stderr'} or type(result['exit_code']) is not int:
                    raise Unavailable('invalid VM result')
                return result
            finally:
                try:
                    if process.poll() is None:
                        try:
                            process.terminate()
                        except ProcessLookupError:
                            pass  # Exit raced the signal; still wait and require proof.
                        # The subreaper owns detached descendants even without
                        # an optional storage lease. Never skip its cleanup by
                        # killing it on an arbitrary controller timeout.
                        process.wait()
                finally:
                    # Signal/wait errors cannot bypass proof or delete live
                    # resources. Valid proof retains the original error type.
                    try:
                        sandbox.recover(launch)
                    except Exception:
                        pass  # Recovery never replaces the original error; the proof check decides.
                    if not (cleanup_verified(cleanup) and sandbox.cleanup_proven(launch)):
                        raise CleanupUnverified('VM command cleanup could not be verified')
