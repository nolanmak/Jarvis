#!/usr/bin/python3 -I
"""jarvis-runsc: the only privileged piece of the gVisor sandbox (spec D3, D6, R4).

Installed root-owned 0755 at /usr/local/libexec/jarvis-runsc and run only as
`sudo -n /usr/local/libexec/jarvis-runsc <verb> ...` (docs/RUNSC-LAUNCHER.md).

  run <bundle-dir> <id>   validate the caller's bundle, write a root-owned copy of its
                          config with the D6 limits, then exec rootful runsc on it
  kill <id>               runsc kill <id> TERM
  delete <id>             kill everything, delete --force, drop null-netns and the state

It trusts nothing from the caller beyond SUDO_UID: its own settings come from the
root-owned /etc/jarvis-runsc/config.json, every runsc flag is fixed, the child env
is a fixed PATH and no shell is used. Any refusal prints one fixed line and exits 2.
Stdlib only; it imports nothing from scripts/.
"""
import ctypes
import json
import os
import pwd
import re
import shutil
import signal
import stat
import subprocess
import sys

CONFIG_PATH = '/etc/jarvis-runsc/config.json'
STATE_BASE = '/run/jarvis-runsc'
SANDBOX_REL = '.local/state/augmentagent/sandbox'
CHILD_ENV = {'PATH': '/usr/sbin:/usr/bin:/sbin:/bin'}
RUNSC_FLAGS = ['--network=none', '--platform=systrap', '--overlay2=root:memory']
CGROUP_PARENT = '/jarvis-sandbox.slice'
MIB = 1 << 20
OVERHEAD_MB = 64
CPU = {'quota': 200000, 'period': 100000}
PIDS = 512
PROCESS_ENV = {'PATH=/usr/bin:/bin', 'LANG=C.UTF-8'}
NAMESPACES = {'pid', 'ipc', 'uts', 'mount', 'network'}
CAPS = {'CAP_CHOWN', 'CAP_DAC_OVERRIDE', 'CAP_FOWNER', 'CAP_FSETID', 'CAP_KILL', 'CAP_SETGID', 'CAP_SETUID',
        'CAP_SETPCAP', 'CAP_NET_BIND_SERVICE', 'CAP_SYS_PTRACE'}
# §6: destination -> may it be writable. /usr and /etc/alternatives may also come from the host.
BIND_RW = {'/workspace': True, '/root/control': True, '/ci-runtime': True, '/build-cache': True,
           '/usr': False, '/etc/alternatives': False, '/toolchain': False, '/cargo/registry': False,
           '/cargo/git': False, '/ort-cache': False, '/ci-git-objects': False, '/native': False}
SYSTEM_RO = {'/usr', '/etc/alternatives'}
NODE_MODULES = re.compile(r'/workspace(/[A-Za-z0-9@+_-][A-Za-z0-9@+._-]*)*/node_modules\Z')
TMPFS = {'/tmp', '/home/worker', '/workspace'}
TMPFS_OPT = re.compile(r'(nosuid|nodev|noexec|rw|mode=[0-7]{3,4}|size=[0-9]+[kmg]?)\Z')
ID_RE = re.compile(r'[0-9a-f]{16}\Z')
NAME_RE = re.compile(r'[A-Za-z0-9][A-Za-z0-9.-]{0,62}\Z')


class Refused(Exception):
    pass


def check(ok, reason):
    if not ok:
        raise Refused(reason)


def is_int(v, lo=0):
    return type(v) is int and v >= lo


def keys(obj, allowed, required=(), reason='schema'):
    check(isinstance(obj, dict) and set(obj) <= set(allowed) and set(required) <= set(obj), reason)


def clean_abs(path, reason):
    check(isinstance(path, str) and path.startswith('/') and '\0' not in path
          and os.path.normpath(path) == path and not path.startswith('//'), reason)
    return path


def walk(path, reason):
    """lstat every component; none may be a symlink. Returns the final stat."""
    clean_abs(path, reason)
    cur, st = '/', os.lstat('/')
    for part in path.strip('/').split('/'):
        cur = os.path.join(cur, part)
        try:
            st = os.lstat(cur)
        except OSError:
            raise Refused(reason) from None
        check(not stat.S_ISLNK(st.st_mode), reason)
    return st


def read_json(path, trusted_uid, uid_of, reason, owner=True):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError:
        raise Refused(reason) from None
    try:
        st = os.fstat(fd)
        check(stat.S_ISREG(st.st_mode) and st.st_size <= MIB, reason)
        check(not owner or (uid_of(st) == trusted_uid and not st.st_mode & 0o022), reason)
        with os.fdopen(os.dup(fd), 'rb') as f:
            data = f.read(MIB + 1)
    finally:
        os.close(fd)

    def no_dupes(pairs):
        check(len({k for k, _ in pairs}) == len(pairs), reason)
        return dict(pairs)
    try:
        return json.loads(data, object_pairs_hook=no_dupes)
    except ValueError:
        raise Refused(reason) from None


def load_settings(config_path, trusted_uid, uid_of):
    walk(config_path, 'launcher config')
    cfg = read_json(config_path, trusted_uid, uid_of, 'launcher config')
    keys(cfg, ('gvisor_dir', 'memory_mb_max', 'pids_max'), ('gvisor_dir', 'memory_mb_max', 'pids_max'),
         'launcher config')
    check(is_int(cfg['memory_mb_max'], 512) and is_int(cfg['pids_max'], 1), 'launcher config')
    runsc = os.path.join(clean_abs(cfg['gvisor_dir'], 'launcher config'), 'runsc')
    for path, kind in ((cfg['gvisor_dir'], stat.S_ISDIR), (runsc, stat.S_ISREG)):
        st = walk(path, 'gvisor dir')
        check(kind(st.st_mode) and uid_of(st) == trusted_uid and not st.st_mode & 0o022, 'gvisor dir')
    return runsc, cfg['memory_mb_max'], cfg['pids_max']


def check_source(src, uid, uid_of):
    st = walk(src, 'mount source')
    check(stat.S_ISDIR(st.st_mode) and uid_of(st) == uid, 'mount source')


def validate_mounts(mounts, uid, uid_of):
    check(isinstance(mounts, list) and len(mounts) <= 48, 'mounts')
    out, seen, node_modules = [], set(), 0
    for m in mounts:
        keys(m, ('destination', 'type', 'source', 'options'), ('destination', 'type', 'source'), 'mounts')
        dst, kind, src, opts = m['destination'], m['type'], m['source'], m.get('options', [])
        clean_abs(dst, 'mount destination')
        check(dst not in seen and isinstance(opts, list) and all(isinstance(o, str) for o in opts), 'mounts')
        seen.add(dst)
        if kind == 'proc':
            check(dst == '/proc' and src == 'proc' and set(opts) <= {'nosuid', 'nodev', 'noexec'}, 'proc mount')
            out.append({'destination': dst, 'type': 'proc', 'source': 'proc', 'options': ['nosuid', 'nodev', 'noexec']})
            continue
        if kind == 'tmpfs':
            check(dst in TMPFS and src == 'tmpfs' and all(TMPFS_OPT.match(o) for o in opts), 'tmpfs mount')
            extra = [o for o in opts if o not in ('nosuid', 'nodev', 'rw')]
            out.append({'destination': dst, 'type': 'tmpfs', 'source': 'tmpfs', 'options': ['nosuid', 'nodev'] + extra})
            continue
        check(kind == 'bind' and 'bind' in opts and set(opts) <= {'bind', 'ro', 'rw', 'nosuid', 'nodev', 'noexec'}
              and not {'ro', 'rw'} <= set(opts), 'bind mount')
        writable = 'ro' not in opts
        if NODE_MODULES.match(dst):
            node_modules += 1
            check(node_modules <= 16 and not writable, 'bind mount')
        else:
            check(dst in BIND_RW and (BIND_RW[dst] or not writable), 'bind mount')
        clean_abs(src, 'mount source')
        if src in SYSTEM_RO:
            check(src == dst and not writable, 'mount source')
        else:
            check_source(src, uid, uid_of)
        opts_out = ['rw' if writable else 'ro', 'nosuid', 'nodev'] + (['noexec'] if 'noexec' in opts else []) + ['bind']
        out.append({'destination': dst, 'type': 'bind', 'source': src, 'options': opts_out})
    return out


def validate_process(p):
    keys(p, ('terminal', 'user', 'args', 'env', 'cwd', 'capabilities', 'rlimits', 'noNewPrivileges'),
         ('user', 'args', 'env', 'cwd'), 'process')
    check(p.get('terminal', False) is False and p['user'] == {'uid': 0, 'gid': 0}, 'process user')
    check(isinstance(p['args'], list) and p['args'] and all(isinstance(a, str) and '\0' not in a for a in p['args'])
          and p['args'][0].startswith('/'), 'process args')
    check(isinstance(p['env'], list) and set(p['env']) <= PROCESS_ENV and len(p['env']) == len(set(p['env'])),
          'process env')
    clean_abs(p['cwd'], 'process cwd')
    caps = p.get('capabilities', {})
    keys(caps, ('bounding', 'effective', 'permitted', 'inheritable', 'ambient'), reason='capabilities')
    check(all(isinstance(v, list) and set(v) <= CAPS for v in caps.values()), 'capabilities')
    rlimits = p.get('rlimits', [])
    check(isinstance(rlimits, list), 'rlimits')
    for r in rlimits:
        keys(r, ('type', 'hard', 'soft'), ('type', 'hard', 'soft'), 'rlimits')
        check(isinstance(r['type'], str) and re.match(r'RLIMIT_[A-Z]+\Z', r['type'])
              and is_int(r['hard']) and is_int(r['soft']), 'rlimits')
    check(type(p.get('noNewPrivileges', False)) is bool, 'process')
    out = {k: p[k] for k in ('args', 'env', 'cwd')}
    out.update(terminal=False, user={'uid': 0, 'gid': 0}, capabilities=caps, rlimits=rlimits,
               noNewPrivileges=p.get('noNewPrivileges', False))
    return out


def validate_resources(res, memory_mb_max, pids_max):
    keys(res, ('memory', 'cpu', 'pids'), ('memory', 'cpu', 'pids'), 'resources')
    mem = res['memory']
    keys(mem, ('limit', 'swap'), ('limit',), 'resources')
    check(is_int(mem['limit'], 1) and mem.get('swap', mem['limit']) == mem['limit'], 'resources')
    check(res['cpu'] == CPU and res['pids'] == {'limit': PIDS}, 'resources')
    memory_mb = min(max(mem['limit'] // MIB - OVERHEAD_MB, 512), memory_mb_max)
    limit = (memory_mb + OVERHEAD_MB) * MIB
    return {'memory': {'limit': limit, 'swap': limit}, 'cpu': dict(CPU), 'pids': {'limit': pids_max}}


def build_config(bundle, cfg, uid, cid, memory_mb_max, pids_max, uid_of):
    """The D5/§6 schema check. Returns a fresh config built only from validated values."""
    keys(cfg, ('ociVersion', 'process', 'root', 'hostname', 'mounts', 'linux'),
         ('ociVersion', 'process', 'root', 'mounts', 'linux'), 'config keys')
    check(isinstance(cfg['ociVersion'], str) and re.match(r'1\.[0-9]+\.[0-9]+\Z', cfg['ociVersion']), 'config keys')
    root = cfg['root']
    keys(root, ('path', 'readonly'), ('path', 'readonly'), 'root')
    check(root['readonly'] is False and isinstance(root['path'], str), 'root')
    rootfs = os.path.normpath(os.path.join(bundle, root['path']))
    check(rootfs.startswith(bundle + '/'), 'root path')
    st = walk(rootfs, 'root path')
    check(stat.S_ISDIR(st.st_mode) and uid_of(st) == uid, 'root path')
    hostname = cfg.get('hostname', 'jarvis-sandbox')
    check(isinstance(hostname, str) and NAME_RE.match(hostname), 'hostname')
    linux = cfg['linux']
    keys(linux, ('namespaces', 'resources'), ('namespaces', 'resources'), 'linux')
    ns = linux['namespaces']
    check(isinstance(ns, list) and all(isinstance(n, dict) and set(n) == {'type'} for n in ns)
          and sorted(n['type'] for n in ns) == sorted(NAMESPACES), 'namespaces')
    return {
        'ociVersion': cfg['ociVersion'], 'process': validate_process(cfg['process']),
        'root': {'path': rootfs, 'readonly': False}, 'hostname': hostname,
        'mounts': validate_mounts(cfg['mounts'], uid, uid_of),
        'linux': {'namespaces': [{'type': t} for t in sorted(NAMESPACES)],
                  'resources': validate_resources(linux['resources'], memory_mb_max, pids_max),
                  'cgroupsPath': f'{CGROUP_PARENT}/jarvis-runsc-{uid}-{cid}'},
    }


def mounted(path):
    try:
        with open('/proc/self/mountinfo', 'rb') as f:
            points = [line.split()[4] for line in f]
    except OSError:
        return False
    return any(re.sub(rb'\\([0-7]{3})', lambda m: bytes([int(m.group(1), 8)]), p) == os.fsencode(path)
               for p in points)


def umount(path):
    libc = ctypes.CDLL(None, use_errno=True)
    return libc.umount2(os.fsencode(path), 2) == 0  # MNT_DETACH


def die_with_parent():
    """runsc runs as root, so the caller can't signal it. Tie it to sudo: if the caller's killpg
    takes sudo down, runsc gets SIGKILL and its sentry and gofer follow (their own Pdeathsig)."""
    parent = os.getppid()
    libc = ctypes.CDLL(None, use_errno=True)
    check(libc.prctl(1, signal.SIGKILL, 0, 0, 0) == 0 and os.getppid() == parent, 'parent gone')  # PR_SET_PDEATHSIG


def call(argv, env):
    return subprocess.call(argv, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                           stderr=subprocess.DEVNULL, close_fds=True)


def main(argv, environ, *, euid=None, config_path=CONFIG_PATH, state_base=STATE_BASE, home_of=None,
         trusted_uid=0, uid_of=lambda st: st.st_uid, exec_fn=os.execve, call_fn=call,
         mounted_fn=mounted, umount_fn=umount, pdeathsig_fn=die_with_parent):
    """Test seams are keyword arguments only; argv and environ never reach them."""
    try:
        verb = argv[0] if argv else None
        check(verb in ('run', 'kill', 'delete') and len(argv) == (3 if verb == 'run' else 2), 'usage')
        check((os.geteuid() if euid is None else euid) == 0, 'not root')
        sudo_uid = environ.get('SUDO_UID', '')
        check(sudo_uid.isascii() and sudo_uid.isdigit() and int(sudo_uid) > 0, 'SUDO_UID')
        uid, cid = int(sudo_uid), argv[-1]
        check(ID_RE.match(cid), 'id')
        os.umask(0o022)
        runsc, memory_mb_max, pids_max = load_settings(config_path, trusted_uid, uid_of)
        user_root = os.path.join(state_base, str(uid))
        root = os.path.join(user_root, cid)
        base = ['--root', root]
        if verb == 'kill':
            check(os.path.isdir(root), 'no such sandbox')
            return call_fn([runsc, *base, 'kill', cid, 'TERM'], dict(CHILD_ENV))
        if verb == 'delete':
            if not os.path.lexists(root):
                return 0
            call_fn([runsc, *base, 'kill', '--all', cid, 'KILL'], dict(CHILD_ENV))
            call_fn([runsc, *base, 'delete', '--force', cid], dict(CHILD_ENV))
            netns = os.path.join(root, 'null-netns')
            check(not mounted_fn(netns) or umount_fn(netns), 'null-netns busy')
            if os.path.lexists(netns):
                os.unlink(netns)
            shutil.rmtree(root, ignore_errors=True)
            check(not os.path.lexists(root), 'state remains')
            return 0
        home = (home_of or (lambda u: pwd.getpwuid(u).pw_dir))(uid)
        sandbox = os.path.join(clean_abs(home, 'home'), SANDBOX_REL)
        bundle = clean_abs(argv[1], 'bundle')
        check(bundle.startswith(sandbox + '/'), 'bundle')
        st = walk(bundle, 'bundle')
        check(stat.S_ISDIR(st.st_mode) and uid_of(st) == uid, 'bundle')
        cfg = read_json(os.path.join(bundle, 'config.json'), uid, uid_of, 'bundle config')
        out = build_config(bundle, cfg, uid, cid, memory_mb_max, pids_max, uid_of)
        for d, mode in ((state_base, 0o711), (user_root, 0o755)):
            if not os.path.isdir(d):
                os.mkdir(d, mode)
            check(not os.path.islink(d), 'state dir')
        try:
            os.mkdir(root, 0o700)
        except FileExistsError:
            raise Refused('id in use') from None
        os.mkdir(os.path.join(root, 'bundle'), 0o700)
        fd = os.open(os.path.join(root, 'bundle', 'config.json'), os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                     0o600)
        with os.fdopen(fd, 'w') as f:
            json.dump(out, f)
        pdeathsig_fn()
        return exec_fn(runsc, [runsc, *base, *RUNSC_FLAGS, 'run', '--bundle', os.path.join(root, 'bundle'), cid],
                       dict(CHILD_ENV))
    except Refused as e:
        sys.stderr.write(f'jarvis-runsc: refused: {e}\n')
    except OSError:
        sys.stderr.write('jarvis-runsc: refused: os error\n')
    return 2


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:], dict(os.environ)))
