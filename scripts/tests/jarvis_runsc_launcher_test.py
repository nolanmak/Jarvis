"""Refusals, argv and cleanup of the jarvis-runsc root launcher (spec D3, D6, R4).

Runs unprivileged: euid, the trusted owner and the passwd lookup are injected
through main()'s keyword seams, and runsc is a fake that logs argv and env.
"""
import copy
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import types
import unittest
from contextlib import redirect_stderr

SCRIPTS = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location('jarvis_runsc_launcher', SCRIPTS / 'jarvis-runsc-launcher.py')
launcher = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(launcher)

ID = '0123456789abcdef'
MIB = 1 << 20
UID = os.getuid()
GID = os.getgid()
SANDBOX_UID, SANDBOX_GID = 1500000, 1500001
FLAGS = ['--network=none', '--platform=systrap', '--overlay2=root:memory']
CAPS = ['CAP_CHOWN', 'CAP_DAC_OVERRIDE', 'CAP_FOWNER', 'CAP_SETUID', 'CAP_SETGID', 'CAP_KILL']


def bind(dst, src, ro=True):
    return {'destination': dst, 'type': 'bind', 'source': src,
            'options': ['ro' if ro else 'rw', 'nosuid', 'nodev', 'bind']}


class Fixture(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(os.path.realpath(tmp.name))
        self.home = self.tmp / 'home'
        self.bundle = self.home / '.local/state/augmentagent/sandbox/launch-1/bundle'
        (self.bundle / 'rootfs').mkdir(parents=True)
        self.src = {}
        for name in ('ws', 'control', 'toolchain', 'registry', 'cache', 'native', 'guest-usr', 'nm'):
            (self.tmp / 'src' / name).mkdir(parents=True)
            self.src[name] = str(self.tmp / 'src' / name)
        self.log = self.tmp / 'runsc.log'
        gvisor = self.tmp / 'gvisor'
        gvisor.mkdir()
        self.runsc = gvisor / 'runsc'
        self.runsc.write_text(
            f'#!{sys.executable}\nimport json, os, sys\n'
            f'with open({str(self.log)!r}, "a") as f:\n'
            '    f.write(json.dumps({"argv": sys.argv, "env": dict(os.environ)}) + "\\n")\n')
        self.runsc.chmod(0o755)
        self.config = self.tmp / 'etc/config.json'
        self.config.parent.mkdir()
        self.settings = {'gvisor_dir': str(gvisor), 'memory_mb_max': 4096, 'pids_max': 512, 'sandbox_uid': SANDBOX_UID}
        self.write_settings()
        self.state = self.tmp / 'run'
        self.foreign = set()
        self.mounted = set()
        self.umounts = []
        self.binds = []
        self.chowns = {}
        self.on_bind = None
        self.users = {UID: (str(self.home), GID), SANDBOX_UID: ('/nonexistent', SANDBOX_GID)}
        self.umount_ok = True
        self.events = []
        self.write_bundle(self.build_config())

    def build_config(self):
        return {
            'ociVersion': '1.0.2',
            'process': {'terminal': False, 'user': {'uid': 0, 'gid': 0},
                        'args': ['/usr/bin/python3', '-I', '/guest.py'],
                        'env': ['PATH=/usr/bin:/bin', 'LANG=C.UTF-8'], 'cwd': '/',
                        'capabilities': {k: list(CAPS) for k in ('bounding', 'effective', 'permitted')},
                        'noNewPrivileges': False},
            'root': {'path': 'rootfs', 'readonly': False},
            'hostname': 'jarvis-sandbox',
            'mounts': [
                {'destination': '/proc', 'type': 'proc', 'source': 'proc'},
                {'destination': '/tmp', 'type': 'tmpfs', 'source': 'tmpfs', 'options': ['nosuid', 'nodev', 'mode=1777']},
                {'destination': '/home/worker', 'type': 'tmpfs', 'source': 'tmpfs', 'options': ['nosuid', 'nodev']},
                bind('/usr', '/usr'), bind('/etc/alternatives', '/etc/alternatives'),
                bind('/workspace', self.src['ws'], ro=False),
                {**bind('/root/control', self.src['control'], ro=False),
                 'options': ['rw', 'noexec', 'nosuid', 'nodev', 'bind']},
                bind('/toolchain', self.src['toolchain']), bind('/cargo/registry', self.src['registry']),
                bind('/workspace/web/node_modules', self.src['nm']),
                bind('/build-cache', self.src['cache'], ro=False),
            ],
            'linux': {'namespaces': [{'type': t} for t in ('pid', 'ipc', 'uts', 'mount', 'network')],
                      'resources': {'memory': {'limit': (2048 + 64) * MIB}, 'cpu': {'quota': 200000, 'period': 100000},
                                    'pids': {'limit': 512}}},
        }

    def native_config(self):
        cfg = self.build_config()
        cfg['process']['args'] = ['/usr/bin/python3', '-I', '/native-runner.py']
        cfg['mounts'] = cfg['mounts'][:3] + [
            bind('/usr', self.src['guest-usr']),
            {'destination': '/workspace', 'type': 'tmpfs', 'source': 'tmpfs', 'options': ['nosuid', 'nodev']},
            bind('/native', self.src['native'])]
        return cfg

    def compute_config(self):
        cfg = self.build_config()
        cfg['process']['args'] = ['/usr/bin/python3', '-I', '/compute-guest.py']
        cfg['mounts'] = cfg['mounts'][:5] + [bind('/ort-cache', self.src['cache'])]
        return cfg

    def write_settings(self):
        self.config.write_text(json.dumps(self.settings))

    def passwd(self, uid):
        home, gid = self.users[uid]
        return types.SimpleNamespace(pw_dir=home, pw_gid=gid)

    def bind(self, fd, target, flags):
        st = os.fstat(fd)
        self.binds.append({'object': (st.st_dev, st.st_ino), 'target': target, 'flags': flags})
        self.mounted.add(target)
        if self.on_bind:
            self.on_bind(target)

    def ident(self, path):
        st = os.lstat(path)
        return (st.st_dev, st.st_ino)

    def write_bundle(self, cfg):
        (self.bundle / 'config.json').write_text(json.dumps(cfg))

    def owner(self, st):
        return UID + 1 if (st.st_dev, st.st_ino) in self.foreign else st.st_uid

    def mark_foreign(self, path):
        st = os.lstat(path)
        self.foreign.add((st.st_dev, st.st_ino))

    def umount(self, path):
        self.umounts.append(path)
        if self.umount_ok:
            self.mounted.discard(path)
        return self.umount_ok

    def launch(self, argv, sudo_uid=str(UID), euid=0, extra_env=None):
        environ = {'PATH': '/tmp/evil', 'LD_PRELOAD': '/tmp/evil.so', 'PYTHONPATH': '/tmp', 'HOME': '/tmp',
                   **(extra_env or {})}
        if sudo_uid is not None:
            environ['SUDO_UID'] = sudo_uid
        err = io.StringIO()
        with redirect_stderr(err):
            rc = launcher.main(argv, environ, euid=euid, config_path=str(self.config), state_base=str(self.state),
                               passwd=self.passwd, trusted_uid=UID, uid_of=self.owner,
                               exec_fn=lambda path, a, e: subprocess.call(a, env=e),
                               mounted_fn=lambda p: p in self.mounted, umount_fn=self.umount, bind_fn=self.bind,
                               chown_fn=lambda p, u, g: self.chowns.__setitem__(p, (u, g)),
                               pdeathsig_fn=lambda: self.events.append('pdeathsig'))
        self.stderr = err.getvalue()
        return rc

    def calls(self):
        if not self.log.exists():
            return []
        return [json.loads(line) for line in self.log.read_text().splitlines()]

    def root(self):
        return str(self.state / str(UID) / ID)

    def written(self):
        return json.loads((Path(self.root()) / 'bundle/config.json').read_text())


class LauncherRefusalTests(Fixture):
    def assertRefused(self, argv, **kw):
        rc = self.launch(argv, **kw)
        self.assertNotEqual(rc, 0)
        self.assertEqual(self.calls(), [], 'runsc must never run on a refusal')
        self.assertRegex(self.stderr, r'\Ajarvis-runsc: refused: [^\n]+\n\Z')
        self.assertFalse((self.state / str(UID) / ID).exists())

    def run_refused(self, mutate):
        cfg = self.build_config()
        mutate(cfg)
        self.write_bundle(cfg)
        self.assertRefused(['run', str(self.bundle), ID])

    def test_unknown_verb_or_extra_argument(self):
        for argv in ([], ['exec', ID], ['run', str(self.bundle)], ['run', str(self.bundle), ID, 'x'],
                     ['kill', ID, 'KILL'], ['delete'], ['delete', ID, ID], ['--root', '/', 'run']):
            self.assertRefused(argv)

    def test_missing_or_root_sudo_uid(self):
        self.assertRefused(['run', str(self.bundle), ID], sudo_uid=None)
        self.assertRefused(['run', str(self.bundle), ID], sudo_uid='0')
        self.assertRefused(['run', str(self.bundle), ID], sudo_uid='1000x')

    def test_not_euid_root(self):
        self.assertRefused(['run', str(self.bundle), ID], euid=UID or 1000)

    def test_bad_id(self):
        for bad in ('0123456789ABCDEF', '0123456789abcde', '0123456789abcdef0', '0123456789abcdeg', '../../etc/x'):
            self.assertRefused(['run', str(self.bundle), bad])
            self.assertRefused(['kill', bad])
            self.assertRefused(['delete', bad])

    def test_bundle_outside_caller_sandbox_dir(self):
        outside = self.tmp / 'elsewhere/bundle'
        outside.mkdir(parents=True)
        (outside / 'config.json').write_text(json.dumps(self.build_config()))
        for path in (str(outside), str(self.home / '.local/state/augmentagent/sandbox'),
                     str(self.bundle) + '/../../../../../../elsewhere/bundle', 'relative/bundle'):
            self.assertRefused(['run', path, ID])

    def test_symlinked_bundle(self):
        link = self.home / '.local/state/augmentagent/sandbox/link'
        link.symlink_to(self.bundle.parent)
        self.assertRefused(['run', str(link / 'bundle'), ID])

    def test_bundle_not_owned_by_sudo_uid(self):
        self.mark_foreign(self.bundle)
        self.assertRefused(['run', str(self.bundle), ID])

    def test_config_json_not_owned_by_sudo_uid(self):
        self.mark_foreign(self.bundle / 'config.json')
        self.assertRefused(['run', str(self.bundle), ID])

    def test_config_json_symlink(self):
        (self.bundle / 'real.json').write_text(json.dumps(self.build_config()))
        (self.bundle / 'config.json').unlink()
        (self.bundle / 'config.json').symlink_to('real.json')
        self.assertRefused(['run', str(self.bundle), ID])

    def test_untrusted_launcher_config(self):
        self.mark_foreign(self.config)
        self.assertRefused(['run', str(self.bundle), ID])

    def test_extra_mount(self):
        self.run_refused(lambda c: c['mounts'].append(bind('/etc/shadow-dir', self.src['ws'])))

    def test_duplicate_mount(self):
        self.run_refused(lambda c: c['mounts'].append(bind('/toolchain', self.src['registry'])))

    def test_writable_usr(self):
        self.run_refused(lambda c: c['mounts'].__setitem__(3, bind('/usr', '/usr', ro=False)))

    def test_writable_etc_alternatives(self):
        self.run_refused(lambda c: c['mounts'].__setitem__(4, bind('/etc/alternatives', '/etc/alternatives', ro=False)))

    def test_system_source_elsewhere(self):
        self.run_refused(lambda c: c['mounts'].__setitem__(7, bind('/toolchain', '/usr')))

    def test_env_beyond_path_and_lang(self):
        self.run_refused(lambda c: c['process']['env'].append('HOME=/root'))
        self.run_refused(lambda c: c['process'].__setitem__('env', ['PATH=/tmp:/usr/bin', 'LANG=C.UTF-8']))

    def test_root_path_outside_bundle(self):
        for path in ('/', '../rootfs', str(self.tmp)):
            self.run_refused(lambda c, path=path: c['root'].__setitem__('path', path))

    def test_readonly_root(self):
        self.run_refused(lambda c: c['root'].__setitem__('readonly', True))

    def test_resources_other_than_d6(self):
        self.run_refused(lambda c: c['linux']['resources']['cpu'].__setitem__('quota', 800000))
        self.run_refused(lambda c: c['linux']['resources']['pids'].__setitem__('limit', 100000))
        self.run_refused(lambda c: c['linux']['resources'].__setitem__('devices', [{'allow': True}]))
        self.run_refused(lambda c: c['linux'].pop('resources'))

    def test_bind_source_not_owned_by_caller(self):
        self.mark_foreign(self.src['toolchain'])
        self.assertRefused(['run', str(self.bundle), ID])

    def test_symlinked_bind_source(self):
        link = self.tmp / 'src/link'
        link.symlink_to(self.src['ws'])
        self.run_refused(lambda c: c['mounts'].__setitem__(5, bind('/workspace', str(link), ro=False)))

    def test_runner_not_uid_0(self):
        self.run_refused(lambda c: c['process'].__setitem__('user', {'uid': 1000, 'gid': 1000}))

    def test_host_escapes_in_schema(self):
        self.run_refused(lambda c: c.__setitem__('hooks', {'prestart': [{'path': '/bin/sh'}]}))
        self.run_refused(lambda c: c.__setitem__('annotations', {'dev.gvisor.flag.network': 'host'}))
        self.run_refused(lambda c: c['linux']['namespaces'][4].__setitem__('path', '/proc/1/ns/net'))
        self.run_refused(lambda c: c['linux'].__setitem__('cgroupsPath', '/'))
        self.run_refused(lambda c: c['process']['capabilities']['bounding'].append('CAP_SYS_ADMIN'))
        self.run_refused(lambda c: c['mounts'][5]['options'].__setitem__(3, 'rbind'))


class LauncherComputeShapeTests(Fixture):
    """#3135: compute's sized tmpfs rows and its preparation rows, accepted only in a compute shape."""
    def tmpfs(self, destination, *options):
        return {'destination': destination, 'type': 'tmpfs', 'source': 'tmpfs', 'options': ['nosuid', 'nodev', *options]}

    def compute(self, *binds):
        cfg = self.build_config()
        cfg['process']['args'] = ['/usr/bin/python3', '-I', '-S', '/guest.py']
        cfg['mounts'] = [cfg['mounts'][0], self.tmpfs('/tmp', 'size=128m', 'mode=1777'),
                         self.tmpfs('/home/worker', 'size=16m'), self.tmpfs('/work', 'size=256m', 'mode=0700'),
                         self.tmpfs('/outputs', 'size=64m', 'mode=0700'), bind('/usr', '/usr'), *binds]
        return cfg

    def prepare(self):
        return self.compute(bind('/cache', self.src['cache'], ro=False),
                            {**bind('/root/control', self.src['control'], ro=False),
                             'options': ['rw', 'nosuid', 'nodev', 'noexec', 'bind']})

    def run_config(self, cfg):
        self.write_bundle(cfg)
        rc = self.launch(['run', str(self.bundle), ID])
        written = self.written() if rc == 0 else None
        stderr = self.stderr
        self.assertEqual(self.launch(['delete', ID]), 0, self.stderr)
        self.stderr = stderr
        return rc, written

    def test_accepts_both_compute_phases_with_sized_tmpfs(self):
        for name, cfg in (('execution', self.compute(bind('/ort-cache', self.src['cache']))), ('prepare', self.prepare())):
            with self.subTest(phase=name):
                rc, written = self.run_config(cfg)
                self.assertEqual(rc, 0, self.stderr)
                tmpfs = {m['destination']: m['options'] for m in written['mounts'] if m['type'] == 'tmpfs'}
                self.assertEqual(tmpfs['/work'], ['nosuid', 'nodev', 'size=256m', 'mode=0700'])
                self.assertEqual(tmpfs['/outputs'], ['nosuid', 'nodev', 'size=64m', 'mode=0700'])

    def test_refuses_a_writable_cache_in_execution(self):
        for cfg in (self.compute(bind('/ort-cache', self.src['cache'], ro=False)),
                    self.compute(bind('/cache', self.src['cache'], ro=False)),
                    self.compute(bind('/root/control', self.src['control'], ro=False))):
            with self.subTest(mounts=[m['destination'] for m in cfg['mounts']]):
                self.assertEqual(self.run_config(cfg)[0], 2)

    def test_refuses_preparation_rows_outside_the_compute_shape(self):
        cases = {
            'cache next to the execution cache': lambda c: c['mounts'].append(bind('/ort-cache', self.src['toolchain'])),
            'workspace in prepare': lambda c: c['mounts'].append(bind('/workspace', self.src['ws'], ro=False)),
        }
        for name, mutate in cases.items():
            with self.subTest(name):
                cfg = self.prepare(); mutate(cfg)
                self.assertEqual(self.run_config(cfg)[0], 2)
        build = self.build_config()
        build['mounts'].append(bind('/cache', self.src['registry'], ro=False))
        self.assertEqual(self.run_config(build)[0], 2)
        build = self.build_config()
        build['mounts'].append(self.tmpfs('/work', 'size=256m', 'mode=0700'))
        self.assertEqual(self.run_config(build)[0], 2)
        native = self.native_config()
        native['mounts'].append(bind('/cache', self.src['registry'], ro=False))
        self.assertEqual(self.run_config(native)[0], 2)

    def test_compute_tmpfs_sizes_are_exact(self):
        for index, options in ((3, ['size=1g', 'mode=0700']), (3, ['mode=0700']), (4, ['size=64m', 'mode=0777']),
                               (4, ['size=64m', 'mode=0700', 'noexec', 'size=1g'])):
            with self.subTest(destination=index, options=options):
                cfg = self.compute()
                cfg['mounts'][index]['options'] = ['nosuid', 'nodev', *options]
                self.assertEqual(self.run_config(cfg)[0], 2)
        self.assertEqual(self.calls(), [], 'runsc ran for a refused compute shape')


class LauncherWorkspacePathTests(Fixture):
    """#3143: an npm workspace path may hold single inner spaces; nothing else is widened."""
    def run_with_node_modules(self, destination, ro=True):
        """Launch with the node_modules row at destination; returns (rc, written mount destinations)."""
        cfg = self.build_config()
        cfg['mounts'][9] = bind(destination, self.src['nm'], ro=ro)
        self.write_bundle(cfg)
        rc = self.launch(['run', str(self.bundle), ID])
        written = [m['destination'] for m in self.written()['mounts']] if rc == 0 else []
        stderr = self.stderr
        self.assertEqual(self.launch(['delete', ID]), 0, self.stderr)
        self.stderr = stderr
        return rc, written

    def test_accepts_inner_spaces_in_a_workspace_segment(self):
        for destination in ('/workspace/packages/worker space/node_modules',
                            '/workspace/my app/packages/a b c/node_modules'):
            with self.subTest(destination=destination):
                rc, written = self.run_with_node_modules(destination)
                self.assertEqual(rc, 0, self.stderr)
                self.assertIn(destination, written)

    def test_refuses_traversal_edge_spaces_and_control_characters(self):
        for destination in ('/workspace/../node_modules', '/workspace/packages/../node_modules',
                            '/workspace/ worker/node_modules', '/workspace/worker /node_modules',
                            '/workspace/worker  space/node_modules', '/workspace/ /node_modules',
                            '/workspace/worker\tspace/node_modules', '/workspace/worker\nspace/node_modules',
                            '/workspace/worker\x00space/node_modules', '/workspace/worker\u00a0space/node_modules',
                            '/workspace/worker\rspace/node_modules', '/workspace/worker space/node_modules\n',
                            'workspace/worker space/node_modules', '/workspace/worker$space/node_modules'):
            with self.subTest(destination=destination):
                self.assertEqual(self.run_with_node_modules(destination)[0], 2)
                self.assertIn('refused', self.stderr)
        self.assertEqual(self.calls(), [], 'runsc ran for a refused workspace path')

    def test_spaced_workspace_mount_stays_read_only(self):
        self.assertEqual(self.run_with_node_modules('/workspace/worker space/node_modules', ro=False)[0], 2)

    def test_symlinked_source_for_a_spaced_workspace_is_refused(self):
        link = self.tmp / 'src/link nm'
        link.symlink_to(self.src['nm'])
        cfg = self.build_config()
        cfg['mounts'][9] = bind('/workspace/worker space/node_modules', str(link))
        self.write_bundle(cfg)
        self.assertEqual(self.launch(['run', str(self.bundle), ID]), 2)


class LauncherArgvTests(Fixture):
    def test_run_uses_fixed_flags_root_and_empty_env(self):
        self.assertEqual(self.launch(['run', str(self.bundle), ID]), 0, self.stderr)
        self.assertEqual(self.launch(['kill', ID]), 0, self.stderr)
        self.assertEqual(self.launch(['delete', ID]), 0, self.stderr)
        root = self.root()
        runsc = str(self.runsc)
        self.assertEqual([c['argv'] for c in self.calls()], [
            [runsc, '--root', root, *FLAGS, 'run', '--bundle', root + '/bundle', ID],
            [runsc, '--root', root, 'kill', ID, 'TERM'],
            [runsc, '--root', root, 'kill', '--all', ID, 'KILL'],
            [runsc, '--root', root, 'delete', '--force', ID]])
        for call in self.calls():
            self.assertNotIn('--rootless', call['argv'])
            self.assertEqual({k: v for k, v in call['env'].items() if k not in ('LC_CTYPE', '__CF_USER_TEXT_ENCODING')},
                             {'PATH': launcher.CHILD_ENV['PATH']})

    def test_run_writes_limits_cgroup_and_hardened_mounts(self):
        self.assertEqual(self.launch(['run', str(self.bundle), ID]), 0, self.stderr)
        cfg = self.written()
        self.assertEqual(cfg['root'], {'path': self.root() + '/mounts/rootfs', 'readonly': False})
        self.assertEqual(cfg['linux']['resources'], {
            'memory': {'limit': (2048 + 64) * MIB, 'swap': (2048 + 64) * MIB},
            'cpu': {'quota': 200000, 'period': 100000}, 'pids': {'limit': 512}})
        self.assertEqual(cfg['linux']['cgroupsPath'], f'/jarvis-sandbox.slice/jarvis-runsc-{UID}-{ID}')
        for m in cfg['mounts']:
            if m['type'] != 'proc':
                self.assertTrue({'nosuid', 'nodev'} <= set(m['options']), m)
        self.assertIn('noexec', next(m for m in cfg['mounts'] if m['destination'] == '/root/control')['options'])

    def test_memory_is_clamped(self):
        for asked, want in ((100, 512), (9000, 4096), (1024, 1024)):
            cfg = self.build_config()
            cfg['linux']['resources']['memory'] = {'limit': (asked + 64) * MIB}
            self.write_bundle(cfg)
            self.assertEqual(self.launch(['run', str(self.bundle), ID]), 0, self.stderr)
            self.assertEqual(self.written()['linux']['resources']['memory']['limit'], (want + 64) * MIB)
            self.assertEqual(self.launch(['delete', ID]), 0, self.stderr)

    def test_run_dies_with_its_caller(self):
        self.assertEqual(self.launch(['run', str(self.bundle), ID]), 0, self.stderr)
        self.assertEqual(self.events, ['pdeathsig'])
        self.assertEqual(self.launch(['kill', ID]), 0, self.stderr)
        self.assertEqual(self.events, ['pdeathsig'], 'only run execs runsc')

    def test_reused_id_is_refused(self):
        self.assertEqual(self.launch(['run', str(self.bundle), ID]), 0, self.stderr)
        self.assertNotEqual(self.launch(['run', str(self.bundle), ID]), 0)
        self.assertEqual(len(self.calls()), 1)


class LauncherDeleteTests(Fixture):
    def test_delete_removes_null_netns_and_id_root(self):
        self.assertEqual(self.launch(['run', str(self.bundle), ID]), 0, self.stderr)
        netns = os.path.join(self.root(), 'null-netns')
        Path(netns).write_text('')
        self.mounted.add(netns)
        self.assertEqual(self.launch(['delete', ID]), 0, self.stderr)
        self.assertEqual(self.umounts[0], netns)
        self.assertFalse(os.path.lexists(self.root()))
        self.assertEqual(self.launch(['delete', ID]), 0, 'deleting a gone sandbox is a no-op')

    def test_delete_fails_while_null_netns_or_root_remains(self):
        self.assertEqual(self.launch(['run', str(self.bundle), ID]), 0, self.stderr)
        netns = os.path.join(self.root(), 'null-netns')
        Path(netns).write_text('')
        self.mounted.add(netns)
        self.umount_ok = False
        self.assertNotEqual(self.launch(['delete', ID]), 0)
        self.assertTrue(os.path.lexists(netns))
        self.assertTrue(os.path.isdir(self.root()))


class LauncherUserNamespaceTests(Fixture):
    """B2: sandbox root is the dedicated jarvis-sandbox uid on the host; the worker stays 1:1."""

    def test_run_maps_sandbox_root_to_the_sandbox_uid_and_the_worker_one_to_one(self):
        self.assertEqual(self.launch(['run', str(self.bundle), ID]), 0, self.stderr)
        linux = self.written()['linux']
        self.assertEqual(sorted(n['type'] for n in linux['namespaces']),
                         ['ipc', 'mount', 'network', 'pid', 'user', 'uts'])
        self.assertEqual(linux['uidMappings'], [{'containerID': 0, 'hostID': SANDBOX_UID, 'size': 1},
                                                {'containerID': UID, 'hostID': UID, 'size': 1}])
        self.assertEqual(linux['gidMappings'], [{'containerID': 0, 'hostID': SANDBOX_GID, 'size': 1},
                                                {'containerID': GID, 'hostID': GID, 'size': 1}])

    def assertRefused(self, argv):
        self.assertNotEqual(self.launch(argv), 0)
        self.assertRegex(self.stderr, r'\Ajarvis-runsc: refused: [^\n]+\n\Z')
        self.assertEqual(self.calls(), [])
        self.assertFalse(os.path.lexists(self.root()))

    def test_launcher_config_needs_a_sandbox_uid(self):
        for bad in (None, 0, -1, '1500000', True):
            with self.subTest(sandbox_uid=bad):
                if bad is None:
                    self.settings.pop('sandbox_uid')
                else:
                    self.settings['sandbox_uid'] = bad
                self.write_settings()
                self.assertRefused(['run', str(self.bundle), ID])

    def test_sandbox_uid_must_not_be_the_caller_or_share_its_group(self):
        self.settings['sandbox_uid'] = UID
        self.write_settings()
        self.assertRefused(['run', str(self.bundle), ID])
        self.settings['sandbox_uid'] = SANDBOX_UID
        self.write_settings()
        for gid in (0, GID):
            self.users[SANDBOX_UID] = ('/nonexistent', gid)
            self.assertRefused(['run', str(self.bundle), ID])
        del self.users[SANDBOX_UID]  # the configured user was removed from the host
        self.assertRefused(['run', str(self.bundle), ID])

    def test_caller_cannot_supply_a_user_namespace_or_mappings(self):
        cfg = self.build_config()
        cfg['linux']['namespaces'].append({'type': 'user'})
        self.write_bundle(cfg)
        self.assertRefused(['run', str(self.bundle), ID])
        cfg = self.build_config()
        cfg['linux']['uidMappings'] = [{'containerID': 0, 'hostID': 0, 'size': 1}]
        self.write_bundle(cfg)
        self.assertRefused(['run', str(self.bundle), ID])


class LauncherStagingTests(Fixture):
    """B9: runsc only ever sees root-owned bind mounts of the directories that were validated."""

    def test_rootfs_and_caller_sources_are_staged_under_the_state_dir(self):
        cfg_in = self.build_config()
        self.assertEqual(self.launch(['run', str(self.bundle), ID]), 0, self.stderr)
        cfg, staged = self.written(), self.root() + '/mounts'
        for d in (self.root(), staged):
            self.assertEqual(oct(os.stat(d).st_mode & 0o777), '0o710', d)
            self.assertEqual(self.chowns[d], (0, SANDBOX_GID), 'only the sandbox group may traverse')
        self.assertEqual(cfg['root']['path'], staged + '/rootfs')
        sources = [m['source'] for m in cfg_in['mounts'] if m['type'] == 'bind' and m['source'] not in ('/usr', '/etc/alternatives')]
        want = {staged + '/rootfs': self.ident(self.bundle / 'rootfs')}
        want.update({f'{staged}/{n}': self.ident(src) for n, src in enumerate(sources)})
        self.assertEqual({b['target']: b['object'] for b in self.binds}, want)
        by_dst = {m['destination']: m for m in cfg['mounts']}
        self.assertEqual(by_dst['/usr']['source'], '/usr')
        self.assertEqual(by_dst['/etc/alternatives']['source'], '/etc/alternatives')
        for m in cfg['mounts']:
            if m['type'] == 'bind' and m['destination'] not in ('/usr', '/etc/alternatives'):
                self.assertRegex(m['source'], '^' + staged + r'/[0-9]+\Z')
        flags = {b['target']: b['flags'] for b in self.binds}
        nosuid_nodev = launcher.MS_NOSUID | launcher.MS_NODEV
        self.assertEqual(flags[by_dst['/toolchain']['source']], nosuid_nodev | launcher.MS_RDONLY)
        self.assertEqual(flags[by_dst['/workspace']['source']], nosuid_nodev)
        self.assertEqual(flags[by_dst['/root/control']['source']], nosuid_nodev | launcher.MS_NOEXEC)
        self.assertEqual(flags[staged + '/rootfs'], nosuid_nodev)

    def test_source_swapped_for_a_symlink_after_validation_is_refused_and_unwound(self):
        victim = self.tmp / 'victim'
        victim.mkdir()
        self.mark_foreign(victim)

        def swap(target):
            if target.endswith('/rootfs'):  # after validation, before /toolchain is opened for staging
                os.rename(self.src['toolchain'], self.src['toolchain'] + '.old')
                os.symlink(victim, self.src['toolchain'])
        self.on_bind = swap
        self.assertNotEqual(self.launch(['run', str(self.bundle), ID]), 0)
        self.assertEqual(self.stderr, 'jarvis-runsc: refused: mount source\n')
        self.assertEqual(self.calls(), [])
        self.assertNotIn(self.ident(victim), [b['object'] for b in self.binds])
        self.assertEqual(self.mounted, set(), 'every staged mount is unmounted on refusal')
        self.assertFalse(os.path.lexists(self.root()))

    def test_delete_unmounts_and_removes_every_staged_mount(self):
        self.assertEqual(self.launch(['run', str(self.bundle), ID]), 0, self.stderr)
        targets = {b['target'] for b in self.binds}
        self.assertEqual(len(targets), 7)
        self.assertEqual(self.launch(['delete', ID]), 0, self.stderr)
        self.assertEqual(set(self.umounts), targets)
        self.assertEqual(self.mounted, set())
        self.assertFalse(os.path.lexists(self.root()))
        self.assertTrue(os.path.isdir(self.src['ws']) and os.path.isdir(self.bundle / 'rootfs'))

    def test_delete_keeps_state_and_sources_while_a_staged_mount_is_busy(self):
        self.assertEqual(self.launch(['run', str(self.bundle), ID]), 0, self.stderr)
        (Path(self.src['ws']) / 'keep').write_text('x')
        ws_target = next(m['source'] for m in self.written()['mounts'] if m['destination'] == '/workspace')
        os.symlink(Path(self.src['ws']) / 'keep', Path(ws_target) / 'keep')  # stands in for the mounted content
        self.umount_ok = False
        self.assertNotEqual(self.launch(['delete', ID]), 0)
        self.assertEqual(self.stderr, 'jarvis-runsc: refused: mount busy\n')
        self.assertTrue(os.path.isdir(ws_target))
        self.assertEqual((Path(self.src['ws']) / 'keep').read_text(), 'x')


class LauncherIdempotentDeleteTests(Fixture):
    """B3: Rust retention deletes by id after the caller is gone; repeats must be harmless."""

    def test_delete_twice_and_after_the_caller_bundle_is_gone(self):
        self.assertEqual(self.launch(['run', str(self.bundle), ID]), 0, self.stderr)
        for path in (self.bundle, self.home):  # the dead caller's private dir has been cleaned up
            shutil.rmtree(path)
        self.assertEqual(self.launch(['delete', ID]), 0, self.stderr)
        self.assertEqual(self.launch(['delete', ID]), 0, self.stderr)
        self.assertFalse(os.path.lexists(self.root()))
        self.assertEqual(self.mounted, set())

    def test_delete_finishes_a_half_done_delete(self):
        self.assertEqual(self.launch(['run', str(self.bundle), ID]), 0, self.stderr)
        root = Path(self.root())
        first = sorted((root / 'mounts').iterdir())[0]
        self.mounted.discard(str(first))
        first.rmdir()  # an earlier delete got this far before it was killed
        (root / 'bundle/config.json').unlink()
        self.assertEqual(self.launch(['delete', ID]), 0, self.stderr)
        self.assertFalse(os.path.lexists(root))
        self.assertEqual(self.mounted, set())

    def test_delete_cleans_up_a_run_that_never_reached_runsc(self):
        root = Path(self.root())
        (root / 'mounts/0').mkdir(parents=True)
        self.mounted.add(str(root / 'mounts/0'))
        self.assertEqual(self.launch(['delete', ID]), 0, self.stderr)
        self.assertFalse(os.path.lexists(root))
        self.assertEqual(self.mounted, set())


class LauncherSchemaTests(Fixture):
    def test_accepts_every_config_oci_bundle_writes(self):
        """B10: the real writer, not hand-written fixtures, must pass the launcher's own schema check."""
        spec = importlib.util.spec_from_file_location('sandbox_backend', SCRIPTS / 'sandbox_backend.py')
        sandbox = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(sandbox)
        src = self.src
        mounts = {
            'build': [('/usr', '/usr', True), ('/etc/alternatives', '/etc/alternatives', True),
                      ('/workspace', src['ws'], False), ('/root/control', src['control'], False),
                      ('/toolchain', src['toolchain'], True), ('/cargo/registry', src['registry'], True),
                      ('/workspace/web/node_modules', src['nm'], True), ('/build-cache', src['cache'], False),
                      ('/workspace/packages/worker space/node_modules', src['registry'], True)],
            'native': [('/usr', src['guest-usr'], True), ('/native', src['native'], True)],
            'compute': [('/usr', '/usr', True), ('/ort-cache', src['cache'], True)],
            # #3135: dependency preparation, a writable cache plus the proxy mailbox.
            'compute-prepare': [('/usr', '/usr', True), ('/cache', src['cache'], False),
                                ('/root/control', src['control'], False)],
        }
        entries = [('etc', 0o040755, b'', 0, 0), ('etc/hosts', 0o100644, b'127.0.0.1 localhost\n', 0, 0),
                   ('guest.py', 0o100400, b'pass\n', 0, 0)]
        for mode, rows in mounts.items():
            with self.subTest(mode=mode):
                shutil.rmtree(self.bundle)
                config_path, _ = sandbox.oci_bundle(entries, rows, mode.split('-')[0], private_dir=self.bundle.parent,
                                                    memory_mb=2048)
                self.assertEqual(config_path, self.bundle / 'config.json')
                self.assertEqual(self.launch(['run', str(self.bundle), ID]), 0, self.stderr)
                self.assertEqual(self.written()['process']['args'], json.loads(config_path.read_text())['process']['args'])
                self.assertEqual(self.launch(['delete', ID]), 0, self.stderr)


if __name__ == '__main__':
    unittest.main()
