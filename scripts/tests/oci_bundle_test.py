"""oci_bundle (spec D5, §6, D6; v7 B10): the exact config.json per mode, its refusals and the rootfs."""
import copy
import importlib.util
import json
import os
from pathlib import Path
import stat
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location('sandbox_backend_oci', Path(__file__).parents[1] / 'sandbox_backend.py')
sandbox = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(sandbox)

MIB = 1 << 20
CAPS = ['CAP_CHOWN', 'CAP_DAC_OVERRIDE', 'CAP_FOWNER', 'CAP_FSETID', 'CAP_KILL', 'CAP_SETGID', 'CAP_SETUID',
        'CAP_NET_BIND_SERVICE']
D6 = {'memory': {'limit': (1024 + 64) * MIB}, 'cpu': {'quota': 200000, 'period': 100000}, 'pids': {'limit': 512}}
RO = ['ro', 'nosuid', 'nodev', 'bind']
RW = ['rw', 'nosuid', 'nodev', 'bind']


def entries():
    directory, regular, link = stat.S_IFDIR, stat.S_IFREG, stat.S_IFLNK
    return [('bootstrap', directory | 0o755, b'', 0, 0), ('dev', directory | 0o755, b'', 0, 0),
            ('modules', directory | 0o755, b'', 0, 0), ('tmp', directory | 0o1777, b'', 0, 0),
            ('etc', directory | 0o755, b'', 0, 0), ('root', directory | 0o700, b'', 0, 0),
            ('root/control', directory | 0o700, b'', 0, 0), ('usr', directory | 0o755, b'', 0, 0),
            ('dev/console', stat.S_IFCHR | 0o600, b'', 5, 1),
            ('bootstrap/busybox', regular | 0o755, b'busybox', 0, 0),
            ('bootstrap/sh', link | 0o777, b'busybox', 0, 0),
            ('modules/0.ko', regular | 0o600, b'module', 0, 0),
            ('bin', link | 0o777, b'usr/bin', 0, 0),
            ('etc/jarvis-registry-ca.pem', regular | 0o444, b'certificate', 0, 0),
            ('init', regular | 0o755, b'#!/bootstrap/sh\n', 0, 0),
            ('guest.py', regular | 0o400, b'runner', 0, 0)]


class OciBundleTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(os.path.realpath(temporary.name))
        self.private = self.root / 'private'
        self.private.mkdir(mode=0o700)

    def source(self, name):
        path = self.root / name
        path.mkdir(exist_ok=True)
        return str(path)

    def mounts(self, mode):
        if mode == 'build':
            return [('/usr', '/usr', True), ('/etc/alternatives', '/etc/alternatives', True),
                    ('/workspace', self.source('workspace'), False), ('/root/control', self.source('control'), False),
                    ('/toolchain', self.source('toolchain'), True), ('/cargo/registry', self.source('registry'), True),
                    ('/cargo/git', self.source('git'), True), ('/ort-cache', self.source('ort'), True),
                    ('/workspace/web/node_modules', self.source('node'), True),
                    ('/ci-runtime', self.source('ci'), False), ('/ci-git-objects', self.source('objects'), True),
                    ('/build-cache', self.source('cache'), False)]
        if mode == 'native':
            return [('/usr', self.source('guest-runtime'), True), ('/native', self.source('provider'), True)]
        return [('/usr', '/usr', True), ('/ort-cache', self.source('ort'), True)]

    def expected(self, mode):
        tmp = [{'destination': '/tmp', 'type': 'tmpfs', 'source': 'tmpfs', 'options': ['nosuid', 'nodev', 'mode=1777']},
               {'destination': '/home/worker', 'type': 'tmpfs', 'source': 'tmpfs', 'options': ['nosuid', 'nodev']}]
        bind = lambda destination, source, options: {'destination': destination, 'type': 'bind', 'source': source,
                                                     'options': options}
        if mode == 'build':
            args = ['/usr/bin/python3', '-I', '/guest.py']
            mounts = tmp + [bind('/usr', '/usr', RO), bind('/etc/alternatives', '/etc/alternatives', RO),
                            bind('/workspace', str(self.root / 'workspace'), RW),
                            bind('/root/control', str(self.root / 'control'), ['rw', 'nosuid', 'nodev', 'noexec', 'bind']),
                            bind('/toolchain', str(self.root / 'toolchain'), RO),
                            bind('/cargo/registry', str(self.root / 'registry'), RO),
                            bind('/cargo/git', str(self.root / 'git'), RO), bind('/ort-cache', str(self.root / 'ort'), RO),
                            bind('/workspace/web/node_modules', str(self.root / 'node'), RO),
                            bind('/ci-runtime', str(self.root / 'ci'), RW),
                            bind('/ci-git-objects', str(self.root / 'objects'), RO),
                            bind('/build-cache', str(self.root / 'cache'), RW)]
        elif mode == 'native':
            args = ['/usr/bin/python3', '-I', '-S', '/root/guest.py']
            mounts = tmp + [{'destination': '/workspace', 'type': 'tmpfs', 'source': 'tmpfs', 'options': ['nosuid', 'nodev']},
                            bind('/usr', str(self.root / 'guest-runtime'), RO),
                            bind('/native', str(self.root / 'provider'), RO)]
        else:
            args = ['/usr/bin/python3', '-I', '-S', '/guest.py']
            mounts = self.compute_tmpfs() + [bind('/usr', '/usr', RO), bind('/ort-cache', str(self.root / 'ort'), RO)]
        return {'ociVersion': '1.0.2',
                'process': {'terminal': False, 'user': {'uid': 0, 'gid': 0}, 'args': args,
                            'env': ['PATH=/usr/bin:/bin', 'LANG=C.UTF-8'], 'cwd': '/',
                            'capabilities': {key: CAPS for key in ('bounding', 'effective', 'permitted')},
                            'noNewPrivileges': False},
                'root': {'path': 'rootfs', 'readonly': False}, 'hostname': 'jarvis-sandbox',
                'mounts': [{'destination': '/proc', 'type': 'proc', 'source': 'proc'}] + mounts,
                'linux': {'namespaces': [{'type': name} for name in ('pid', 'ipc', 'uts', 'mount', 'network')],
                          'resources': D6}}

    @staticmethod
    def compute_tmpfs():
        """#3135: the KVM compute guest's tmpfs sizes."""
        tmpfs = lambda destination, *options: {'destination': destination, 'type': 'tmpfs', 'source': 'tmpfs',
                                               'options': ['nosuid', 'nodev', *options]}
        return [tmpfs('/tmp', 'size=128m', 'mode=1777'), tmpfs('/home/worker', 'size=16m'),
                tmpfs('/work', 'size=256m', 'mode=0700'), tmpfs('/outputs', 'size=64m', 'mode=0700')]

    def test_compute_tmpfs_rows_are_sized_like_kvm(self):
        config = sandbox.bundle_config(self.mounts('compute'), 'compute', 1024)
        self.assertEqual([m for m in config['mounts'] if m['type'] == 'tmpfs'], self.compute_tmpfs())
        for mode in ('build', 'native'):
            with self.subTest(mode=mode):
                tmpfs = [m for m in sandbox.bundle_config(self.mounts(mode), mode, 1024)['mounts'] if m['type'] == 'tmpfs']
                self.assertFalse({'/work', '/outputs'} & {m['destination'] for m in tmpfs})
                self.assertFalse(any(o.startswith('size=') for m in tmpfs for o in m['options']))

    def test_compute_prepare_rows_only_in_compute_mode(self):
        """#3135: preparation adds a writable /cache and a noexec /root/control, together and only in compute."""
        prepare = [('/usr', '/usr', True), ('/cache', self.source('staging'), False),
                   ('/root/control', self.source('control'), False)]
        config = sandbox.bundle_config(prepare, 'compute', 1024)
        sandbox.check_bundle_config(config, 'compute', 1024)
        binds = {m['destination']: m['options'] for m in config['mounts'] if m['type'] == 'bind'}
        self.assertEqual(binds, {'/usr': RO, '/cache': RW, '/root/control': ['rw', 'nosuid', 'nodev', 'noexec', 'bind']})
        refused = {
            'writable cache in execution': [('/usr', '/usr', True), ('/cache', self.source('staging'), False)],
            'control without a cache': [('/usr', '/usr', True), ('/root/control', self.source('control'), False)],
            'read-only cache': [prepare[0], ('/cache', self.source('staging'), True), prepare[2]],
            'cache next to the execution cache': prepare + [('/ort-cache', self.source('ort'), True)],
            'writable execution cache': [('/usr', '/usr', True), ('/ort-cache', self.source('ort'), False)],
            'cache in build': self.mounts('build') + [('/cache', self.source('staging'), False)],
            'cache in native': self.mounts('native') + [('/cache', self.source('staging'), False)],
            'control in native': self.mounts('native') + [('/root/control', self.source('control'), False)],
        }
        for name, mounts in refused.items():
            mode = 'build' if 'build' in name else 'native' if 'native' in name else 'compute'
            with self.subTest(name), self.assertRaises(sandbox.Unavailable):
                sandbox.bundle_config(mounts, mode, 1024)

    def test_config_json_is_exact_per_mode(self):
        for mode in ('build', 'native', 'compute'):
            with self.subTest(mode=mode):
                private = self.private / mode; private.mkdir(mode=0o700)
                config_path, rootfs = sandbox.oci_bundle(entries(), self.mounts(mode), mode,
                                                         private_dir=private, memory_mb=1024)
                self.assertEqual((config_path, rootfs), (private / 'bundle/config.json', private / 'bundle/rootfs'))
                config = json.loads(config_path.read_text())
                self.assertEqual(config, self.expected(mode))
                self.assertNotIn('cgroupsPath', config['linux'])
                self.assertEqual(config['root']['readonly'], False)
                alternatives = [m for m in config['mounts'] if m['destination'] == '/etc/alternatives']
                self.assertEqual(len(alternatives), 1 if mode == 'build' else 0)

    def test_refuses_extra_mount_writable_system_mounts_extra_env_and_resources(self):
        build = self.mounts('build')
        refused = {
            'extra mount': build + [('/home/owner', self.source('home'), True)],
            'native-only mount in build': build + [('/native', self.source('provider'), True)],
            'writable /usr': [('/usr', '/usr', False)] + build[1:],
            'writable /etc/alternatives': build[:1] + [('/etc/alternatives', '/etc/alternatives', False)] + build[2:],
            'read-only workspace': build[:2] + [('/workspace', self.source('workspace'), True)] + build[3:],
            'host /usr elsewhere': [('/usr', self.source('fake-usr'), True)] + build[1:],
            'duplicate mount': build + [build[-1]],
            'missing control': [row for row in build if row[0] != '/root/control'],
            'relative source': build + [('/cargo/git', 'relative', True)],
        }
        for name, mounts in refused.items():
            with self.subTest(name), self.assertRaises(sandbox.Unavailable):
                sandbox.oci_bundle(entries(), mounts, 'build', private_dir=self.private, memory_mb=1024)
        self.assertEqual(list(self.private.iterdir()), [], 'a refused bundle wrote into the private dir')
        with self.assertRaises(sandbox.Unavailable):
            sandbox.oci_bundle(entries(), self.mounts('compute') + [('/etc/alternatives', '/etc/alternatives', True)],
                               'compute', private_dir=self.private, memory_mb=1024)
        with self.assertRaises(sandbox.Unavailable):
            sandbox.oci_bundle(entries(), build, 'build', private_dir=self.private, memory_mb=8192)
        good = sandbox.bundle_config(build, 'build', 1024)
        sandbox.check_bundle_config(good, 'build', 1024)
        mutations = {
            'extra env': lambda c: c['process']['env'].append('HOME=/root'),
            'replaced env': lambda c: c['process'].__setitem__('env', ['PATH=/usr/bin:/bin', 'LD_PRELOAD=/x.so']),
            'cpu': lambda c: c['linux']['resources']['cpu'].__setitem__('quota', 400000),
            'pids': lambda c: c['linux']['resources']['pids'].__setitem__('limit', 4096),
            'memory overhead': lambda c: c['linux']['resources']['memory'].__setitem__('limit', 1024 * MIB),
            'extra resources key': lambda c: c['linux']['resources'].__setitem__('devices', []),
            'cgroups path': lambda c: c['linux'].__setitem__('cgroupsPath', '/elsewhere'),
            'readonly root': lambda c: c['root'].__setitem__('readonly', True),
            'extra mount': lambda c: c['mounts'].append({'destination': '/home/owner', 'type': 'bind',
                                                         'source': '/home/owner', 'options': RO}),
            'writable /usr': lambda c: c['mounts'][3].__setitem__('options', RW),
        }
        for name, mutate in mutations.items():
            with self.subTest(name):
                config = copy.deepcopy(good); mutate(config)
                with self.assertRaises(sandbox.Unavailable):
                    sandbox.check_bundle_config(config, 'build', 1024)

    def test_npm_workspace_path_with_inner_spaces(self):
        """#3143: the same widened pattern as the launcher, which stays the only authority."""
        launcher_spec = importlib.util.spec_from_file_location(
            'jarvis_runsc_launcher_oci', Path(__file__).parents[1] / 'jarvis-runsc-launcher.py')
        launcher = importlib.util.module_from_spec(launcher_spec)
        launcher_spec.loader.exec_module(launcher)
        self.assertEqual(sandbox.NODE_MODULES.pattern, launcher.NODE_MODULES.pattern)
        spaced = '/workspace/packages/worker space/node_modules'
        config_path, _ = sandbox.oci_bundle(entries(), self.mounts('build') + [(spaced, self.source('spaced'), True)],
                                            'build', private_dir=self.private, memory_mb=1024)
        written = json.loads(config_path.read_text())
        self.assertIn({'destination': spaced, 'type': 'bind', 'source': str(self.root / 'spaced'), 'options': RO},
                      written['mounts'])
        launcher.validate_mounts(written['mounts'], os.getuid(), lambda st: st.st_uid)
        for destination in ('/workspace/../node_modules', '/workspace/ worker/node_modules',
                            '/workspace/worker /node_modules', '/workspace/worker  space/node_modules',
                            '/workspace/worker\tspace/node_modules', '/workspace/worker\nspace/node_modules',
                            '/workspace/worker\x00space/node_modules'):
            with self.subTest(destination=destination), self.assertRaises(sandbox.Unavailable):
                rows = self.mounts('build') + [(destination, self.source('spaced'), True)]
                sandbox.bundle_config(rows, 'build', 1024)

    def test_dropped_entries_absent_from_rootfs(self):
        config_path, rootfs = sandbox.oci_bundle(entries(), self.mounts('build'), 'build',
                                                 private_dir=self.private, memory_mb=1024)
        present = sorted(str(path.relative_to(rootfs)) for path in rootfs.rglob('*'))
        self.assertEqual(present, ['bin', 'dev', 'etc', 'etc/jarvis-registry-ca.pem', 'guest.py', 'root',
                                   'root/control', 'tmp', 'usr'])
        self.assertEqual(stat.S_IMODE(rootfs.stat().st_mode), 0o755)
        self.assertEqual(stat.S_IMODE(config_path.stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE((rootfs / 'tmp').stat().st_mode), 0o1777)
        self.assertEqual(stat.S_IMODE((rootfs / 'guest.py').stat().st_mode), 0o400)
        self.assertEqual(os.readlink(rootfs / 'bin'), 'usr/bin')
        self.assertEqual((rootfs / 'guest.py').read_bytes(), b'runner')
        (self.private / 'device').mkdir(mode=0o700)
        with self.assertRaises(sandbox.Unavailable):
            sandbox.oci_bundle([('dev/null', stat.S_IFCHR | 0o666, b'', 1, 3)], self.mounts('build'), 'build',
                               private_dir=self.private / 'device', memory_mb=1024)


if __name__ == '__main__':
    unittest.main()
