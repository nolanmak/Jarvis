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
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr

SCRIPTS = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location('jarvis_runsc_launcher', SCRIPTS / 'jarvis-runsc-launcher.py')
launcher = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(launcher)

ID = '0123456789abcdef'
MIB = 1 << 20
UID = os.getuid()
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
        self.config.write_text(json.dumps({'gvisor_dir': str(gvisor), 'memory_mb_max': 4096, 'pids_max': 512}))
        self.state = self.tmp / 'run'
        self.foreign = set()
        self.mounted = set()
        self.umounts = []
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
                               home_of=lambda uid: str(self.home), trusted_uid=UID, uid_of=self.owner,
                               exec_fn=lambda path, a, e: subprocess.call(a, env=e),
                               mounted_fn=lambda p: p in self.mounted, umount_fn=self.umount,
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
        self.assertEqual(cfg['root'], {'path': str(self.bundle / 'rootfs'), 'readonly': False})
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
        self.assertEqual(self.umounts, [netns])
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


class LauncherSchemaTests(Fixture):
    def test_accepts_every_config_oci_bundle_writes(self):
        configs = {'build': self.build_config(), 'native': self.native_config(), 'compute': self.compute_config()}
        backend = SCRIPTS / 'sandbox_backend.py'
        if backend.exists():  # #3000: the real writer, when it has landed
            spec = importlib.util.spec_from_file_location('sandbox_backend', backend)
            module = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(module)
            self.assertTrue(hasattr(module, 'oci_bundle'))
        for mode, cfg in configs.items():
            with self.subTest(mode=mode):
                self.write_bundle(copy.deepcopy(cfg))
                self.assertEqual(self.launch(['run', str(self.bundle), ID]), 0, self.stderr)
                self.assertEqual(self.launch(['delete', ID]), 0, self.stderr)


if __name__ == '__main__':
    unittest.main()
