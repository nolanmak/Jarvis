"""The one launch module (spec D1): every guest boots through sandbox_backend."""
import importlib.util
import json
import os
import shutil
import subprocess
from pathlib import Path
import stat
import tempfile
import unittest
from unittest.mock import Mock, patch

SCRIPTS = Path(__file__).parents[1]


def load(name, filename):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / filename)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main_qemu_command(config, image, shares, build_cache):
    """Frozen copy of `qemu_command` from codex-build-vm.py on main @ 807b4bd7."""
    command = [config['qemu'], '-no-user-config', '-nodefaults', '-machine', 'pc,accel=kvm',
        '-cpu', 'host', '-m', str(config['memory_mb']), '-smp', '2', '-nographic', '-serial', 'stdio',
        '-monitor', 'none', '-nic', 'none', '-no-reboot', '-L', config['data_dir'], '-bios', config['firmware'],
        '-kernel', config['kernel'], '-initrd', str(image), '-append', 'rdinit=/init console=ttyS0 panic=-1 loglevel=3',
        '-sandbox', 'on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny']
    if build_cache is not None:
        escaped = str(build_cache).replace(',', ',,')
        command.extend(['-drive', f'if=none,id=buildcache,format=raw,discard=unmap,werror=report,rerror=report,file={escaped}',
            '-device', 'virtio-blk-pci,drive=buildcache'])
    for tag, path, readonly in shares:
        escaped = str(path).replace(',', ',,')
        command.extend(['-fsdev', f'local,id={tag},path={escaped},security_model=none,readonly={"on" if readonly else "off"}',
            '-device', f'virtio-9p-pci,fsdev={tag},mount_tag={tag}'])
    return command


def v1_config(root):
    config = {name: str(root / name) for name in ('qemu', 'kernel', 'busybox', 'firmware', 'data_dir',
                                                  'library_dir', 'module_dir')}
    config.update(modules=[str(root / 'module')], memory_mb=1024)
    return config


def certificate(command, **kwargs):
    Path(command[command.index('-keyout') + 1]).write_bytes(b'fixture key')
    Path(command[command.index('-out') + 1]).write_bytes(b'fixture certificate')


class SandboxBackendTests(unittest.TestCase):
    def test_kvm_argv_is_byte_identical_to_qemu_command(self):
        sandbox = load('sandbox_backend_fixture', 'sandbox_backend.py')
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary); private = root / 'private'; private.mkdir(mode=0o700)
            config = v1_config(root)
            shares = [('runtime', Path('/usr'), True), ('workspace', root / 'work,space', False),
                      ('control', private / 'control', False), ('node_0', root / 'node_modules', True)]
            for build_cache in (None, root / 'session,cache.img'):
                with self.subTest(build_cache=build_cache):
                    seen = []
                    launch = sandbox.prepare(sandbox.Spec(
                        runtime=config, mode='build', entries=[('tmp', stat.S_IFDIR | 0o1777, b'', 0, 0)],
                        mounts=shares, memory_mb=config['memory_mb'], private_dir=private,
                        stdio={'stdin': None, 'stdout': None, 'stderr': None}, build_cache=build_cache,
                        prefix=['/usr/bin/python3', '-I', '/sup.py', str(private / 'cleanup-complete')],
                        environment={'PATH': '/usr/bin:/bin'}, archive=lambda entries: b'image'))
                    self.assertEqual((private / 'initrd.gz').read_bytes(), b'image')
                    with patch.object(sandbox.subprocess, 'Popen', side_effect=lambda argv, **kw: seen.append((argv, kw)) or Mock()):
                        sandbox.start(launch)
                    self.assertEqual(len(seen), 1)
                    argv, kwargs = seen[0]
                    self.assertEqual(argv[:4], ['/usr/bin/python3', '-I', '/sup.py', str(private / 'cleanup-complete')])
                    self.assertEqual(argv[4:], main_qemu_command(config, private / 'initrd.gz', shares, build_cache))
                    self.assertEqual(kwargs['env'], {'PATH': '/usr/bin:/bin', 'LD_LIBRARY_PATH': config['library_dir'],
                                                     'QEMU_MODULE_DIR': config['module_dir']})
                    self.assertEqual(sandbox.qemu_command(config, private / 'initrd.gz', shares, build_cache),
                                     main_qemu_command(config, private / 'initrd.gz', shares, build_cache))

    def test_spec_refuses_unknown_mode_and_unsupported_version(self):
        sandbox = load('sandbox_backend_refusals', 'sandbox_backend.py')
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            def spec(**changes):
                values = dict(runtime=v1_config(root), mode='build', entries=[], mounts=[], memory_mb=1024,
                              private_dir=root, stdio={}, archive=lambda entries: b'image')
                values.update(changes)
                return sandbox.Spec(**values)
            with self.assertRaises(sandbox.Unavailable):
                sandbox.prepare(spec(mode='desktop'))
            with self.assertRaises(sandbox.Unavailable):
                sandbox.prepare(spec(runtime={**v1_config(root), 'version': 7}))

    def test_bvm_run_launches_through_sandbox_prepare_and_start(self):
        vm = load('build_vm_through_sandbox', 'codex-build-vm.py')
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary); workspace = root / 'workspace'; workspace.mkdir()
            artifact = root / 'artifact'; artifact.write_bytes(b'synthetic'); artifact.chmod(0o600)
            runtime = vm.Runtime()
            runtime.config = {name: str(artifact) for name in ('qemu', 'kernel', 'busybox', 'firmware',
                              'data_dir', 'library_dir', 'module_dir')}
            runtime.config.update(modules=[str(artifact)], memory_mb=512)
            calls = []
            prepare, start = vm.sandbox.prepare, vm.sandbox.start
            process = Mock(); process.poll.return_value = 0; process.wait.return_value = 0
            def recording_prepare(spec):
                calls.append(('prepare', spec))
                return prepare(spec)
            def recording_start(launch):
                calls.append(('start', launch))
                with patch.object(vm.sandbox.subprocess, 'Popen', side_effect=lambda argv, **kw: calls.append(('popen', argv)) or process):
                    return start(launch)
            with patch.object(vm.subprocess, 'run', side_effect=certificate), \
                    patch.object(vm.dependency_proxy, 'Broker'), \
                    patch.object(vm.sandbox, 'prepare', side_effect=recording_prepare), \
                    patch.object(vm.sandbox, 'start', side_effect=recording_start), \
                    patch.object(vm.subprocess, 'Popen', side_effect=AssertionError('BVM launched outside the sandbox module')):
                with self.assertRaises(vm.CleanupUnverified):
                    vm.run(runtime, workspace, ['true'], {}, scratch_dir=str(root))
            self.assertEqual([name for name, _ in calls], ['prepare', 'start', 'popen'])
            spec = calls[0][1]
            self.assertEqual(spec.mode, 'build')
            self.assertEqual(spec.memory_mb, 512)
            self.assertIn(('workspace', workspace, False), spec.mounts)
            self.assertIn('job.json', [entry[0] for entry in spec.entries])
            self.assertIs(calls[1][1].spec, spec)
            self.assertEqual(calls[2][1][4:], vm.qemu_command(runtime.config, spec.private_dir / 'initrd.gz', spec.mounts, None))

    def test_gvisor_prepare_uses_only_a_private_dir_under_the_sandbox_dir(self):
        import os
        sandbox = load('sandbox_backend_gvisor', 'sandbox_backend.py')
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(os.path.realpath(temporary)); home = root / 'home/.local/state/augmentagent/sandbox'
            work = root / 'work'; work.mkdir(); control = root / 'control'; control.mkdir(mode=0o700)
            mounts = [('/usr', '/usr', True), ('/etc/alternatives', '/etc/alternatives', True),
                      ('/workspace', str(work), False), ('/root/control', str(control), False)]
            def spec(private):
                return sandbox.Spec(runtime={'version': 2, 'memory_mb': 1024}, mode='build', entries=[], mounts=mounts,
                                    memory_mb=1024, private_dir=private, stdio={}, environment={'PATH': '/usr/bin:/bin'})
            with patch.object(sandbox, 'sandbox_root', lambda: home):
                home.mkdir(parents=True, mode=0o775); home.chmod(0o775)
                private = sandbox.new_private_dir('build')
                self.assertEqual(stat.S_IMODE(home.stat().st_mode), 0o700, 'a loose sandbox dir was not tightened')
                self.assertEqual((private.parent, stat.S_IMODE(private.stat().st_mode)), (home, 0o700))
                launch = sandbox.prepare(spec(private))
                self.assertEqual(launch.argv, ['/usr/bin/python3', '-I', str(sandbox.WRAPPER), str(private),
                                               str(private / 'bundle'), str(work), str(control)])
                self.assertEqual(launch.environment, {'PATH': '/usr/bin:/bin'})
                self.assertEqual(launch.sandbox_dir, private)
                outside = root / 'outside'; outside.mkdir(mode=0o700)
                loose = sandbox.new_private_dir('build'); loose.chmod(0o750)
                for refused in (outside, loose, home / 'missing'):
                    with self.subTest(private=refused), self.assertRaises((sandbox.Unavailable, OSError)):
                        sandbox.prepare(spec(refused))

    def test_sandbox_uid_comes_only_from_the_trusted_launcher_config(self):
        import json, os
        sandbox = load('sandbox_backend_uid', 'sandbox_backend.py')
        with tempfile.TemporaryDirectory() as temporary:
            config = Path(os.path.realpath(temporary)) / 'config.json'
            with patch.object(sandbox, 'LAUNCHER_CONFIG', str(config)), patch.object(sandbox, 'CONFIG_OWNER', os.getuid()):
                with self.assertRaises(sandbox.Unavailable):
                    sandbox.sandbox_uid()
                for value in (994, 0, -1, '994', None, os.getuid()):
                    with self.subTest(sandbox_uid=value):
                        config.write_text(json.dumps({'sandbox_uid': value})); config.chmod(0o644)
                        if value == 994:
                            self.assertEqual(sandbox.sandbox_uid(), 994)
                            self.assertEqual(sandbox.trusted_owners({'version': 2}), {os.getuid(), 994})
                        else:
                            with self.assertRaises(sandbox.Unavailable):
                                sandbox.sandbox_uid()
                config.write_text(json.dumps({'sandbox_uid': 994})); config.chmod(0o664)
                with self.assertRaises(sandbox.Unavailable):
                    sandbox.sandbox_uid()
            with patch.object(sandbox, 'LAUNCHER_CONFIG', str(config)):
                config.chmod(0o644)
                with self.assertRaises(sandbox.Unavailable):
                    sandbox.sandbox_uid()  # not root-owned
            self.assertIsNone(sandbox.trusted_owners({'memory_mb': 512}), 'v1 must not read the launcher config')


class SmokeTests(unittest.TestCase):
    """D8 readiness smoke: one tiny bundle through the root launcher (fake runsc here)."""
    PASS = {'p1': True, 'p4': True, 'loopback': True}

    def setUp(self):
        self.sandbox = load('sandbox_backend_smoke', 'sandbox_backend.py')
        self.launcher = load('jarvis_runsc_launcher_smoke', 'jarvis-runsc-launcher.py')
        # The launcher refuses any symlinked path component, so resolve the temp root.
        self.home = Path(os.path.realpath(tempfile.mkdtemp()))
        self.addCleanup(shutil.rmtree, self.home, True)
        self.runtime = self.home / 'runtime.json'
        self.write_runtime({'version': 2, 'gvisor_dir': '/opt/gvisor', 'gvisor_manifest': {'runsc': '0' * 64},
                            'launcher_sha256': '1' * 64, 'memory_mb': 1024})

    def write_runtime(self, config):
        self.runtime.write_text(json.dumps(config))
        self.runtime.chmod(0o600)

    def fake_runsc(self, stdout, code=0):
        """Stands in for `sudo -n jarvis-runsc`: checks the bundle with the real launcher's schema."""
        calls, seen = [], {}

        def run(argv, **kwargs):
            calls.append(list(argv))
            if argv[3] == 'run':
                bundle = Path(argv[4])
                config = json.loads((bundle / 'config.json').read_text())
                self.assertEqual(stat.S_IMODE((bundle / 'config.json').stat().st_mode), 0o600)
                seen['config'] = self.launcher.build_config(str(bundle), config, os.getuid(), argv[5], 4096, 512,
                                                            lambda info: info.st_uid)
                seen['probe'] = (bundle / 'rootfs' / 'smoke-probe.py').read_text()
                return subprocess.CompletedProcess(argv, code, stdout=stdout)
            return subprocess.CompletedProcess(argv, 0, stdout=b'')
        return run, calls, seen

    def test_smoke_mode_checks_p1_p4_and_loopback(self):
        prefix = ['sudo', '-n', '/usr/local/libexec/jarvis-runsc']
        run, calls, seen = self.fake_runsc(json.dumps(self.PASS).encode() + b'\n')
        self.assertTrue(self.sandbox.smoke(self.runtime, run=run, home=self.home))
        self.assertEqual(calls[0][:4], prefix + ['run'])
        bundle, ident = calls[0][4], calls[0][5]
        self.assertRegex(ident, r'\A[0-9a-f]{16}\Z')
        self.assertTrue(bundle.startswith(str(self.home / '.local/state/augmentagent/sandbox') + '/'))
        self.assertEqual(calls[-1], prefix + ['delete', ident])
        self.assertFalse(Path(bundle).exists(), 'smoke bundle left behind')
        self.assertEqual(seen['probe'], self.sandbox.SMOKE_PROBE)
        process = seen['config']['process']
        self.assertEqual(process['args'], ['/usr/bin/python3', '-I', '/smoke-probe.py', str(os.getuid()), str(os.getgid())])
        self.assertIn({'destination': '/usr', 'type': 'bind', 'source': '/usr', 'options': ['ro', 'nosuid', 'nodev', 'bind']},
                      seen['config']['mounts'])
        for check in ('p1', 'p4', 'loopback'):
            self.assertIn(check, self.sandbox.SMOKE_PROBE)
            with self.subTest(failing=check):
                run, calls, _ = self.fake_runsc(json.dumps({**self.PASS, check: False}).encode())
                self.assertFalse(self.sandbox.smoke(self.runtime, run=run, home=self.home))
                self.assertEqual(calls[-1][3], 'delete')
        for stdout, code in ((json.dumps(self.PASS).encode(), 1), (b'not json', 0), (b'{"p1": true}', 0),
                             (json.dumps({**self.PASS, 'p1': 1}).encode(), 0)):
            with self.subTest(stdout=stdout, code=code):
                run, calls, _ = self.fake_runsc(stdout, code)
                self.assertFalse(self.sandbox.smoke(self.runtime, run=run, home=self.home))
                self.assertEqual(calls[-1][3], 'delete')
        # The smoke never runs for a v1 (QEMU) config: version alone selects the path.
        self.write_runtime({'qemu': '/usr/bin/qemu', 'memory_mb': 1024})
        run, calls, _ = self.fake_runsc(json.dumps(self.PASS).encode())
        self.assertFalse(self.sandbox.smoke(self.runtime, run=run, home=self.home))
        self.assertEqual(calls, [])
        self.assertEqual(self.sandbox.main(['--smoke']), 2)


if __name__ == '__main__':
    unittest.main()
