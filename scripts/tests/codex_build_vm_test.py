"""Real guest isolation contracts. Runtime paths come only from private test configuration."""
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import time
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location('build_vm', Path(__file__).parents[1] / 'codex-build-vm.py')
vm = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(vm)


class SnapshotValidationTests(unittest.TestCase):
    def test_internal_build_hard_links_can_reach_the_vm_boundary_unchanged(self):
        class BoundaryReached(Exception): pass
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary);workspace=root/'workspace';workspace.mkdir()
            (workspace/'build').mkdir();artifact=workspace/'build/addon.node';artifact.write_bytes(b'synthetic compiled addon')
            alias=workspace/'addon.node';os.link(artifact,alias)
            runtime=vm.Runtime();runtime.config={}
            with patch.object(vm.tempfile,'mkdtemp',side_effect=BoundaryReached),self.assertRaises(BoundaryReached):
                vm.run(runtime,workspace,['true'],{})
            self.assertEqual(artifact.stat().st_ino,alias.stat().st_ino)
            self.assertEqual(alias.read_bytes(),b'synthetic compiled addon')

    def test_internal_aliases_cannot_hide_an_external_link_or_symlinked_directory(self):
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary);workspace=root/'workspace';workspace.mkdir()
            outside=root/'outside';outside.mkdir();secret=outside/'private';secret.write_bytes(b'SYNTHETIC_PRIVATE')
            os.link(secret,workspace/'first');os.link(secret,workspace/'second')
            (workspace/'outside-directory').symlink_to(outside,target_is_directory=True)
            with self.assertRaisesRegex(vm.Unavailable,'hard links'):
                vm.run(None,workspace,['true'],{})
            self.assertEqual(secret.read_bytes(),b'SYNTHETIC_PRIVATE')

    def test_snapshot_link_set_is_rechecked_after_census_before_exposure(self):
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary);workspace=root/'workspace';workspace.mkdir()
            artifact=workspace/'addon.node';artifact.write_bytes(b'synthetic addon');os.link(artifact,workspace/'alias.node')
            outside=root/'escaped';walk=vm.os.walk
            def changed_walk(*args,**kwargs):
                yield from walk(*args,**kwargs)
                os.link(artifact,outside)
            with patch.object(vm.os,'walk',side_effect=changed_walk),self.assertRaisesRegex(vm.Unavailable,'hard links'):
                vm.run(None,workspace,['true'],{})
            self.assertTrue(outside.is_file(),'fixture never reached the post-census mutation')

    def test_executable_toolchain_requires_trusted_ownership_and_permissions(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            artifact = root / 'artifact'; artifact.write_text('synthetic-runtime'); artifact.chmod(0o600)
            toolchain = root / 'toolchain'; toolchain.mkdir(mode=0o700); toolchain.chmod(0o777)
            registry = root / 'registry'; registry.mkdir(mode=0o700); registry.chmod(0o777)
            config = {name: str(artifact) for name in ('qemu', 'kernel', 'busybox', 'firmware',
                'data_dir', 'library_dir', 'module_dir')}
            config.update(modules=[str(artifact)], memory_mb=512, toolchain=str(toolchain), registry=str(registry))
            path = root / 'runtime.json'; path.write_text(json.dumps(config)); path.chmod(0o600)
            with self.assertRaisesRegex(vm.Unavailable, 'toolchain'):
                vm.Runtime.load(path)
            toolchain.chmod(0o700)
            self.assertEqual(vm.Runtime.load(path).config['registry'], str(registry))

    def test_dependency_mounts_reject_escape_overlap_and_symlink_destinations(self):
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary);workspace=root/'workspace';workspace.mkdir()
            dependency=root/'dependency';dependency.mkdir()
            (workspace/'escape').symlink_to(root)
            for mappings in [
                [('../node_modules',dependency)],
                [('/node_modules',dependency)],
                [('node_modules/pkg/node_modules',dependency)],
                [('node_modules',dependency),('node_modules',dependency)],
                [('escape/node_modules',dependency)],
            ]:
                with self.subTest(mappings=mappings), self.assertRaises(vm.Unavailable):
                    vm.run(None,workspace,['true'],{},node_workspaces=mappings)

    def test_host_hard_links_are_rejected_before_a_vm_starts(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary); workspace = root / 'workspace'; workspace.mkdir()
            secret = root / 'private.txt'; secret.write_text('SYNTHETIC_PRIVATE')
            os.link(secret, workspace / 'alias.txt')
            with self.assertRaisesRegex(vm.Unavailable, 'hard links'):
                vm.run(None, workspace, ['true'], {})
            self.assertEqual(secret.read_text(), 'SYNTHETIC_PRIVATE')


class BuildScratchPlacementTests(unittest.TestCase):
    """#1036: the VM's private control files live under the caller's scratch."""

    class Stop(Exception):
        pass

    def runtime(self, root):
        artifact = root / 'artifact'; artifact.write_bytes(b'synthetic')
        artifact.chmod(0o600)
        runtime = vm.Runtime()
        runtime.config = {name: str(artifact) for name in ('qemu', 'kernel', 'busybox', 'firmware',
                          'data_dir', 'library_dir', 'module_dir')}
        runtime.config.update(modules=[str(artifact)], memory_mb=512)
        return runtime

    def deadline_fixture(self, receipt, status, expired=True, with_storage=True):
        from unittest.mock import Mock
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary); workspace = root / 'workspace'; workspace.mkdir()
            runtime = self.runtime(root)
            process = Mock()
            process.poll.return_value = None
            storage = Mock(fd=123, fds=(123,)) if with_storage else None
            seen = {}
            def launch(command, **kwargs):
                seen['cleanup'] = Path(command[3])
                self.assertEqual(kwargs['pass_fds'], (123,) if with_storage else ())
                self.assertEqual(kwargs['env'].get('JARVIS_STORAGE_LEASE_FDS'), '123' if with_storage else None)
                return process
            def wait(**kwargs):
                if receipt is not None:
                    seen['cleanup'].write_bytes(receipt.encode())
                    seen['cleanup'].chmod(0o600)
                process.poll.return_value = status
                return status
            process.wait.side_effect = wait
            def certificate(command, **kwargs):
                Path(command[command.index('-keyout') + 1]).write_bytes(b'fixture key')
                Path(command[command.index('-out') + 1]).write_bytes(b'fixture certificate')
            with patch.object(vm.subprocess, 'run', side_effect=certificate), \
                    patch.object(vm, 'initrd', return_value=b'fixture'), \
                    patch.object(vm, 'qemu_command', return_value=['synthetic-qemu']), \
                    patch.object(vm.dependency_proxy, 'Broker'), \
                    patch.object(vm.subprocess, 'Popen', side_effect=launch), \
                    patch.object(vm.time, 'monotonic', side_effect=[0.0, 2.0 if expired else 0.0]):
                with self.assertRaises(vm.Unavailable) as raised:
                    vm.run(runtime, workspace, ['true'], {}, timeout=1, storage_lease=storage, scratch_dir=str(root))
            if expired:
                process.terminate.assert_called_once_with()
                process.wait.assert_called_once_with()
            else:
                process.terminate.assert_not_called()
                self.assertEqual(process.wait.call_count, 1)
            if with_storage:self.assertEqual(storage.check.call_count, 2)
            return raised.exception

    def test_termination_or_wait_error_cannot_skip_cleanup_proof(self):
        from unittest.mock import Mock
        for fault in ['permission','gone','wait']:
            with self.subTest(fault=fault),tempfile.TemporaryDirectory() as temporary:
                root=Path(temporary);workspace=root/'workspace';workspace.mkdir();runtime=self.runtime(root)
                seen={};process=Mock();process.poll.return_value=None;process.wait.return_value=143
                if fault=='permission':process.terminate.side_effect=PermissionError('synthetic termination failure')
                if fault=='gone':process.terminate.side_effect=ProcessLookupError('synthetic signal race')
                if fault=='wait':process.wait.side_effect=OSError('synthetic wait failure')
                def launch(command,**kwargs):
                    seen['control']=Path(command[3]).parent
                    return process
                def certificate(command,**kwargs):
                    Path(command[command.index('-keyout')+1]).write_bytes(b'fixture key')
                    Path(command[command.index('-out')+1]).write_bytes(b'fixture certificate')
                error=None
                with patch.object(vm.subprocess,'run',side_effect=certificate),patch.object(vm,'initrd',return_value=b'fixture'), \
                        patch.object(vm,'qemu_command',return_value=['synthetic-qemu']),patch.object(vm.dependency_proxy,'Broker'), \
                        patch.object(vm.subprocess,'Popen',side_effect=launch),patch.object(vm.time,'monotonic',side_effect=[0.0,2.0]):
                    try:vm.run(runtime,workspace,['true'],{},timeout=1,scratch_dir=str(root))
                    except BaseException as caught:error=caught
                self.assertTrue(seen['control'].is_dir(),'termination/wait error erased control without cleanup proof')
                self.assertIsInstance(error,vm.CleanupUnverified,'cleanup error bypassed the controller-owned category')

    def test_cleanup_receipt_rejects_public_files_and_links(self):
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary);receipt=root/'cleanup-complete'
            receipt.write_bytes(b'all-descendants-reaped\n');receipt.chmod(0o600)
            self.assertTrue(vm.cleanup_verified(receipt))
            receipt.chmod(0o644);self.assertFalse(vm.cleanup_verified(receipt),'public receipt accepted')
            receipt.chmod(0o600);alias=root/'alias';os.link(receipt,alias)
            self.assertFalse(vm.cleanup_verified(receipt),'multiply linked receipt accepted')
            alias.unlink();receipt.rename(alias);receipt.symlink_to(alias)
            self.assertFalse(vm.cleanup_verified(receipt),'symlink receipt accepted')

    def test_unverified_cleanup_retains_control_directory(self):
        from unittest.mock import Mock
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary);workspace=root/'workspace';workspace.mkdir();scratch=root/'scratch';scratch.mkdir()
            runtime=self.runtime(root);seen={};process=Mock();process.poll.return_value=0;process.wait.return_value=0
            def launch(command, **kwargs):
                seen['control']=Path(command[3]).parent
                return process
            def certificate(command, **kwargs):
                Path(command[command.index('-keyout')+1]).write_bytes(b'fixture key')
                Path(command[command.index('-out')+1]).write_bytes(b'fixture certificate')
            with patch.object(vm.subprocess,'run',side_effect=certificate),patch.object(vm,'initrd',return_value=b'fixture'), \
                    patch.object(vm,'qemu_command',return_value=['synthetic-qemu']),patch.object(vm.dependency_proxy,'Broker'), \
                    patch.object(vm.subprocess,'Popen',side_effect=launch):
                with self.assertRaises(vm.CleanupUnverified):vm.run(runtime,workspace,['true'],{},scratch_dir=str(scratch))
            self.assertTrue(seen['control'].is_dir(),'unverified cleanup deleted private VM control state')
            self.assertTrue((seen['control']/'initrd.gz').is_file(),'retained directory lost its running VM resources')

    def test_optional_storage_does_not_skip_subreaper_cleanup(self):
        error=self.deadline_fixture('all-descendants-reaped\n',143,with_storage=False)
        self.assertIsInstance(error,vm.CommandTimedOut)

    def test_controller_deadline_has_a_distinct_type_after_process_cleanup(self):
        error = self.deadline_fixture('all-descendants-reaped\n', 143)
        self.assertIsInstance(error, vm.CommandTimedOut,
                              'verified cleanup after SIGTERM must retain the deadline category')

    def test_controller_deadline_without_cleanup_proof_is_not_a_verified_timeout(self):
        for receipt, status in [(None, 143), ('incomplete\n', 143), (None, 125), (None, 0),
                                ('all-descendants-reaped\r\n', 143), ('all-descendants-reaped\r', 143)]:
            with self.subTest(receipt=receipt, supervisor_status=status):
                error = self.deadline_fixture(receipt, status)
                self.assertNotIsInstance(error, vm.CommandTimedOut,
                                         'unverified descendant cleanup was reported as a timeout')
                self.assertEqual(type(error).__name__, 'CleanupUnverified',
                                 'cleanup failure needs a controller-owned category through the bridge')

    def test_cleanup_failure_without_a_deadline_keeps_its_controller_category(self):
        for receipt, status in [(None, 125), (None, 0), ('incomplete\n', 0),
                                ('all-descendants-reaped\r\n', 125), ('all-descendants-reaped\r', 0)]:
            with self.subTest(receipt=receipt, supervisor_status=status):
                error = self.deadline_fixture(receipt, status, expired=False)
                self.assertIsInstance(error, vm.CleanupUnverified)
        error = self.deadline_fixture('all-descendants-reaped\n', 125, expired=False)
        self.assertEqual(type(error).__name__, 'ExecutionFailed',
                         'verified supervisor failure must survive bridge dispatch as execution failure')

    def test_explicit_ort_cache_is_read_only_and_pinned_in_guest_environment(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary); workspace = root / 'workspace'; workspace.mkdir()
            cache = root / 'ort'; cache.mkdir()
            runtime = self.runtime(root); runtime.config['ort_cache'] = str(cache)
            seen = {}
            def capture(entries):
                seen.update({entry[0]: entry[2] for entry in entries})
                raise self.Stop()
            def certificate(command, **kwargs):
                Path(command[command.index('-keyout')+1]).write_bytes(b'fixture key')
                Path(command[command.index('-out')+1]).write_bytes(b'fixture certificate')
            with patch.object(vm.subprocess, 'run', side_effect=certificate), patch.object(vm, 'initrd', side_effect=capture):
                with self.assertRaisesRegex(vm.Unavailable, 'unexpected VM environment'):
                    vm.run(runtime, workspace, ['true'], {'ORT_CACHE_DIR': '/workspace/forged'})
                with self.assertRaises(self.Stop):
                    vm.run(runtime, workspace, ['true'], {})
            self.assertIn(b'ro,nosuid,nodev ort_cache /ort-cache', seen['init'])
            self.assertTrue(json.loads(seen['job.json'])['ort_cache'])

    def test_ort_cache_requires_an_explicit_literal_directory(self):
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary); cache=root/'ort'; cache.mkdir()
            runtime=self.runtime(root); config=root/'runtime.json'
            alias=root/'alias'; alias.symlink_to(cache, target_is_directory=True)
            for path, accepted in [(str(cache), True), (str(alias), False), ('relative', False), (None, False)]:
                with self.subTest(path=path):
                    runtime.config['ort_cache']=path
                    config.write_text(json.dumps(runtime.config)); config.chmod(0o600)
                    if accepted:
                        self.assertEqual(vm.Runtime.load(config).config['ort_cache'], str(cache))
                    else:
                        with self.assertRaises(vm.Unavailable): vm.Runtime.load(config)

    def test_private_directory_is_created_under_the_scratch_dir(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary); workspace = root / 'workspace'; workspace.mkdir()
            scratch = root / 'scratch'; scratch.mkdir()
            seen = []
            original = vm.tempfile.mkdtemp
            def record(*args, **kwargs):
                seen.append(kwargs.get('dir'))
                raise self.Stop()
            vm.tempfile.mkdtemp = record
            try:
                with self.assertRaises(self.Stop):
                    vm.run(self.runtime(root), workspace, ['true'], {}, scratch_dir=str(scratch))
            finally:
                vm.tempfile.mkdtemp = original
            self.assertEqual(seen, [str(scratch)])

    def test_scratch_dir_and_build_cache_are_validated_before_a_vm_starts(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary); workspace = root / 'workspace'; workspace.mkdir()
            image = root / 'cache.img'; image.write_bytes(b''); image.chmod(0o600)
            runtime = self.runtime(root)
            with self.assertRaisesRegex(vm.Unavailable, 'scratch'):
                vm.run(runtime, workspace, ['true'], {}, scratch_dir='relative')
            with self.assertRaisesRegex(vm.Unavailable, 'scratch'):
                vm.run(runtime, workspace, ['true'], {}, scratch_dir=str(root / 'absent'))
            link = root / 'link.img'; link.symlink_to(image)
            shared = root / 'shared.img'; shared.write_bytes(b''); shared.chmod(0o644)
            alias = root / 'alias.img'; os.link(image, alias)
            for cache in ['relative.img', str(root / 'absent.img'), str(link), str(shared), str(alias), str(workspace)]:
                with self.subTest(cache=cache), self.assertRaisesRegex(vm.Unavailable, 'build cache'):
                    vm.run(runtime, workspace, ['true'], {}, scratch_dir=str(root), build_cache=cache)


class QemuCommandTests(unittest.TestCase):
    def test_build_cache_drive_reports_io_errors_instead_of_pausing_the_guest(self):
        config = {name: '/synthetic/' + name for name in ('qemu', 'kernel', 'firmware', 'data_dir')}
        config['memory_mb'] = 512
        command = vm.qemu_command(config, Path('/synthetic/initrd.gz'), [], '/synthetic/session/build-cache.img')
        drive = command[command.index('-drive') + 1]
        self.assertIn('werror=report', drive.split(','))
        self.assertIn('rerror=report', drive.split(','))
        self.assertIn('file=/synthetic/session/build-cache.img', drive)
        self.assertNotIn('-drive', vm.qemu_command(config, Path('/synthetic/initrd.gz'), [], None))


class RuntimeV2Tests(unittest.TestCase):
    """Spec D9 (Python half): runtime.json v2 pins the whole gVisor dir and the root launcher."""

    def setUp(self):
        import hashlib
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(os.path.realpath(temporary.name))
        self.gvisor = self.root / 'gvisor'; (self.gvisor / 'gvisor-bin').mkdir(parents=True)
        self.files = {'runsc': b'runsc', 'gvisor-bin/gvisor_sentry': b'sentry', 'gvisor-bin/runsc-gofer': b'gofer'}
        for name, data in self.files.items():
            (self.gvisor / name).write_bytes(data); (self.gvisor / name).chmod(0o755)
        self.launcher = self.root / 'jarvis-runsc'; self.launcher.write_bytes(b'launcher'); self.launcher.chmod(0o755)
        digest = lambda data: hashlib.sha256(data).hexdigest()
        self.config = {'version': 2, 'gvisor_dir': str(self.gvisor), 'memory_mb': 2048,
                       'gvisor_manifest': {name: digest(data) for name, data in self.files.items()},
                       'launcher_sha256': digest(b'launcher')}
        self.path = self.root / 'runtime.json'
        for name, value in [('PINNED_OWNER', os.getuid()), ('LAUNCHER', self.launcher)]:
            patcher = patch.object(vm, name, value); patcher.start(); self.addCleanup(patcher.stop)

    def load(self, config=None):
        self.path.write_text(json.dumps(self.config if config is None else config)); self.path.chmod(0o600)
        return vm.Runtime.load(self.path)

    def assertStatus(self, status, config=None):
        with self.assertRaises(vm.Unavailable) as raised:
            self.load(config)
        self.assertEqual(str(raised.exception), status)

    def test_v2_required_optional_and_forbidden_keys(self):
        self.assertEqual(self.load().config['gvisor_dir'], str(self.gvisor))
        toolchain = self.root / 'toolchain'; toolchain.mkdir(mode=0o755)
        self.assertEqual(self.load({**self.config, 'toolchain': str(toolchain)}).config['toolchain'], str(toolchain))
        for key in ('gvisor_dir', 'gvisor_manifest', 'launcher_sha256', 'memory_mb'):
            with self.subTest(missing=key):
                self.assertStatus('invalid VM runtime configuration', {k: v for k, v in self.config.items() if k != key})
        for key in ('qemu', 'kernel', 'busybox', 'firmware', 'library_dir', 'module_dir', 'modules', 'data_dir', 'backend'):
            with self.subTest(forbidden=key):
                self.assertStatus('invalid VM runtime configuration', {**self.config, key: '/usr/bin/true'})
        for memory in (256, 8192, '2048', True):
            with self.subTest(memory=memory):
                self.assertStatus('invalid VM runtime configuration', {**self.config, 'memory_mb': memory})
        self.assertStatus('build-config-gvisor-mismatch', {**self.config, 'gvisor_dir': 'relative/gvisor'})
        for version in (3, 0, '2', None):
            with self.subTest(version=version):
                self.assertStatus('build-config-version-unsupported', {**self.config, 'version': version})

    def test_gvisor_manifest_and_launcher_hash_and_ownership_checked_on_load(self):
        self.load()
        (self.gvisor / 'gvisor-bin/gvisor_sentry').write_bytes(b'swapped sentry')
        self.assertStatus('build-config-gvisor-mismatch')
        (self.gvisor / 'gvisor-bin/gvisor_sentry').write_bytes(b'sentry'); self.load()
        (self.gvisor / 'gvisor-bin/extra').write_bytes(b'extra')
        self.assertStatus('build-config-gvisor-mismatch')
        (self.gvisor / 'gvisor-bin/extra').unlink(); self.load()
        (self.gvisor / 'runsc').chmod(0o775)
        self.assertStatus('build-config-gvisor-mismatch')
        (self.gvisor / 'runsc').chmod(0o755); (self.gvisor / 'gvisor-bin').chmod(0o777)
        self.assertStatus('build-config-gvisor-mismatch')
        (self.gvisor / 'gvisor-bin').chmod(0o755)
        (self.gvisor / 'gvisor-bin/runsc-gofer').unlink()
        self.assertStatus('build-config-gvisor-mismatch')
        (self.gvisor / 'gvisor-bin/runsc-gofer').symlink_to(self.gvisor / 'runsc')
        self.assertStatus('build-config-gvisor-mismatch')
        (self.gvisor / 'gvisor-bin/runsc-gofer').unlink(); (self.gvisor / 'gvisor-bin/runsc-gofer').write_bytes(b'gofer')
        self.load()
        with patch.object(vm, 'PINNED_OWNER', os.getuid() + 1):
            self.assertStatus('build-config-gvisor-mismatch')
        self.assertStatus('build-config-launcher-mismatch', {**self.config, 'launcher_sha256': '0' * 64})
        self.launcher.chmod(0o775)
        self.assertStatus('build-config-launcher-mismatch')
        self.launcher.chmod(0o755); self.launcher.unlink()
        self.assertStatus('build-config-launcher-mismatch')

    def test_version_alone_selects_launch_path(self):
        artifact = self.root / 'artifact'; artifact.write_bytes(b'synthetic'); artifact.chmod(0o600)
        v1 = {name: str(artifact) for name in ('qemu', 'kernel', 'busybox', 'firmware', 'data_dir', 'library_dir', 'module_dir')}
        v1.update(modules=[str(artifact)], memory_mb=512)
        self.path.write_text(json.dumps(v1)); self.path.chmod(0o600)
        self.assertEqual(vm.Runtime.load(self.path).config, v1, 'v1 no longer loads unchanged')
        v2 = self.load().config
        chosen = []
        def spec(config):
            private = Path(tempfile.mkdtemp(dir=self.root))
            return vm.sandbox.Spec(runtime=config, mode='build', entries=[], mounts=[], memory_mb=config['memory_mb'],
                                   private_dir=private, stdio={}, archive=lambda entries: b'image')
        with patch.object(vm.sandbox, 'prepare_gvisor', side_effect=lambda s: chosen.append('gvisor') or 'gvisor-launch'), \
                patch.object(vm.sandbox, 'prepare_qemu', side_effect=lambda s: chosen.append('qemu') or 'qemu-launch'), \
                patch.object(vm.os.path, 'exists', side_effect=AssertionError('probed the host')):
            self.assertEqual(vm.sandbox.prepare(spec(v1)), 'qemu-launch')
            self.assertEqual(vm.sandbox.prepare(spec(v2)), 'gvisor-launch')
            with self.assertRaises(vm.Unavailable):
                vm.sandbox.prepare(spec({**v2, 'version': 3}))
        self.assertEqual(chosen, ['qemu', 'gvisor'])
        self.assertEqual(vm.sandbox.prepare(spec(v1)).argv[0], str(artifact))


@unittest.skipUnless(os.environ.get('JARVIS_TEST_VM_CONFIG'), 'requires a provisioned private KVM runtime')
class BuildVmTests(unittest.TestCase):
    def test_explicit_ort_cache_is_visible_but_not_writable_or_a_home_export(self):
        runtime = vm.Runtime.load(Path(os.environ['JARVIS_TEST_VM_CONFIG']))
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary); workspace=root/'workspace'; workspace.mkdir()
            cache=root/'ort'; cache.mkdir(); (cache/'fixture.a').write_bytes(b'synthetic native dependency')
            secret=root/'private'; secret.write_bytes(b'SYNTHETIC_PRIVATE')
            runtime.config['ort_cache']=str(cache)
            program='''import json,os
from pathlib import Path
cache=Path(os.environ['ORT_CACHE_DIR'])
result={'value':(cache/'fixture.a').read_text(),'home':os.environ['HOME'],
        'interfaces':sorted(p.name for p in Path('/sys/class/net').iterdir()),
        'sibling_visible':(cache.parent/'private').exists()}
try:
 (cache/'fixture.a').write_text('forged'); result['writable']=True
except OSError: result['writable']=False
print(json.dumps(result))
'''
            result=vm.run(runtime,workspace,['/usr/bin/python3','-c',program],{},timeout=30)
            self.assertEqual(result['exit_code'],0,result)
            self.assertEqual(json.loads(result['stdout']),{'value':'synthetic native dependency',
                'home':'/home/worker','interfaces':['lo'],'sibling_visible':False,'writable':False})
            self.assertEqual((cache/'fixture.a').read_bytes(),b'synthetic native dependency')

    def test_output_limit_stops_a_running_command_before_its_deadline(self):
        runtime = vm.Runtime.load(Path(os.environ['JARVIS_TEST_VM_CONFIG']))
        with tempfile.TemporaryDirectory() as temporary:
            workspace = Path(temporary) / 'workspace'; workspace.mkdir()
            # The producer never exits by itself: enforce the cap while reading,
            # rather than allowing unbounded spool files until process exit.
            program = "import os,time; os.write(1,b'x'*(9*1024*1024)); time.sleep(60)"
            with self.assertRaisesRegex(vm.Unavailable, 'exceeded output limit'):
                vm.run(runtime, workspace, ['/usr/bin/python3', '-c', program], {}, timeout=10)

    def test_cargo_compiles_and_runs_tests_with_loopback_and_process_sessions(self):
        runtime = vm.Runtime.load(Path(os.environ['JARVIS_TEST_VM_CONFIG']))
        self.assertIn('toolchain', runtime.config, 'provision Rust for the build contract')
        with tempfile.TemporaryDirectory() as temporary:
            workspace = Path(temporary) / 'workspace'; workspace.mkdir()
            (workspace / 'src').mkdir()
            (workspace / 'Cargo.toml').write_text('[package]\nname="synthetic-vm-fixture"\nversion="0.1.0"\nedition="2021"\n')
            source = '''#[test]
fn guest_runtime_supports_normal_tests() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let _server = listener.accept().unwrap();
    drop(client);
    assert!(std::process::Command::new("setsid").arg("true").status().unwrap().success());
}
'''
            (workspace / 'src/lib.rs').write_text(source)
            result = vm.run(runtime, workspace, ['cargo', 'test', '--offline'], {}, timeout=30)
            self.assertEqual(result['exit_code'], 0, result)
            self.assertIn('1 passed', result['stdout'])
            self.assertEqual((workspace / 'src/lib.rs').read_text(), source)

    def test_guest_supports_loopback_sessions_and_scoped_writes_without_host_access(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            workspace = root / 'workspace'; workspace.mkdir()
            secret = root / 'private.txt'; secret.write_text('SYNTHETIC_PRIVATE')
            readonly = root / 'readonly'; readonly.mkdir()
            (workspace / 'escape').symlink_to(secret)
            (workspace / 'probe.py').write_text('''import json, os, socket, subprocess
from pathlib import Path
server=socket.socket(); server.bind(('127.0.0.1',0)); server.listen(1)
client=socket.create_connection(server.getsockname()); accepted,_=server.accept()
client.sendall(b'synthetic'); assert accepted.recv(9)==b'synthetic'
subprocess.run(['/usr/bin/setsid','/usr/bin/true'],check=True)
Path('result.txt').write_text('SYNTHETIC_GUEST_WRITE')
result={'interfaces':sorted(p.name for p in Path('/sys/class/net').iterdir()),
        'uid':os.getuid(),'secret_env':os.environ.get('SYNTHETIC_HOST_SECRET'),
        'escaped':Path('escape').exists(),'control_readable':os.access('/root/control/outcome.json',os.R_OK)}
result['no_new_privileges']='NoNewPrivs:\t1' in Path('/proc/self/status').read_text()
try:
 Path('/cargo/registry/denied.txt').write_text('bad')
 result['cache_write']=True
except OSError:
 result['cache_write']=False
try:
 Path('/root/control/outcome.json').write_text('forged')
 result['forged_receipt']=True
except PermissionError:
 result['forged_receipt']=False
print(json.dumps(result))
''')
            runtime = vm.Runtime.load(Path(os.environ['JARVIS_TEST_VM_CONFIG']))
            runtime.config['registry'] = str(readonly)
            result = vm.run(runtime, workspace, ['/usr/bin/python3', 'probe.py'], {}, timeout=20)
            self.assertEqual(result['exit_code'], 0, result)
            observed = json.loads(result['stdout'])
            self.assertEqual(observed['interfaces'], ['lo'])
            self.assertNotEqual(observed['uid'], 0)
            self.assertIsNone(observed['secret_env'])
            self.assertFalse(observed['escaped'])
            self.assertFalse(observed['control_readable'])
            self.assertFalse(observed['forged_receipt'])
            self.assertTrue(observed['no_new_privileges'])
            self.assertFalse(observed['cache_write'])
            self.assertFalse((readonly / 'denied.txt').exists())
            self.assertEqual((workspace / 'result.txt').read_text(), 'SYNTHETIC_GUEST_WRITE')
            self.assertEqual(secret.read_text(), 'SYNTHETIC_PRIVATE')

    def test_exit_status_is_from_guest_command_and_deadline_stops_vm(self):
        with tempfile.TemporaryDirectory() as temporary:
            workspace = Path(temporary) / 'workspace'; workspace.mkdir()
            runtime = vm.Runtime.load(Path(os.environ['JARVIS_TEST_VM_CONFIG']))
            result = vm.run(runtime, workspace, ['/usr/bin/python3', '-c', 'raise SystemExit(17)'], {}, timeout=20)
            self.assertEqual(result['exit_code'], 17)
            with self.assertRaisesRegex(vm.Unavailable, 'timed out'):
                vm.run(runtime, workspace, ['/usr/bin/sleep', '60'], {}, timeout=2)

    def test_timeout_prevents_later_background_writes(self):
        with tempfile.TemporaryDirectory() as temporary:
            workspace = Path(temporary) / 'workspace'; workspace.mkdir()
            runtime = vm.Runtime.load(Path(os.environ['JARVIS_TEST_VM_CONFIG']))
            program = "import os,time; os.setsid(); open('ready.txt','w').write('ready'); time.sleep(5); open('late.txt','w').write('late')"
            with self.assertRaisesRegex(vm.Unavailable, 'timed out'):
                vm.run(runtime, workspace, ['/usr/bin/python3', '-c',
                    "import subprocess,time; subprocess.Popen(['/usr/bin/python3','-c'," + repr(program) + "]); time.sleep(60)"],
                    {}, timeout=3)
            self.assertTrue((workspace / 'ready.txt').exists(), 'probe must reach its detached child before timeout')
            time.sleep(4)
            self.assertFalse((workspace / 'late.txt').exists())


if __name__ == '__main__':
    unittest.main()
