"""The one launch module (spec D1): every guest boots through sandbox_backend."""
import importlib.util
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


if __name__ == '__main__':
    unittest.main()
