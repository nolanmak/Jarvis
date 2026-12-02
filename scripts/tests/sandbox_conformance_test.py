"""Sandbox conformance (spec D11): the invariants on a real gVisor sandbox.

Gated on JARVIS_TEST_SANDBOX_CONFIG=<runtime.json v2>; every real case skips when it is
unset, so ordinary CI stays green without runsc. The host also needs the root launcher
and its sudoers line (docs/RUNSC-LAUNCHER.md). Core cases use only /usr/bin/python3 and
sh. Cargo cases also skip unless the config declares `toolchain`.
"""
import importlib.util
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location('sandbox_conformance_vm', HERE.parent / 'codex-build-vm.py')
vm = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(vm)
CONFIG = 'JARVIS_TEST_SANDBOX_CONFIG'
STATE = Path('/run/jarvis-runsc') / str(os.getuid())


def load_runtime():
    return vm.Runtime.load(Path(os.environ[CONFIG]))


class SandboxCase(unittest.TestCase):
    def setUp(self):
        if not os.environ.get(CONFIG):
            self.skipTest(f'requires {CONFIG}=<runtime.json v2> and the installed launcher')
        self.runtime = load_runtime()
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(os.path.realpath(temporary.name))
        self.workspace = self.root / 'workspace'; self.workspace.mkdir()

    def run_python(self, program, timeout=30, **kwargs):
        return vm.run(self.runtime, self.workspace, ['/usr/bin/python3', '-c', program], {}, timeout=timeout, **kwargs)

    def probe(self, program):
        result = self.run_python(program)
        self.assertEqual(result['exit_code'], 0, result)
        return json.loads(result['stdout'])


class SandboxCoreTests(SandboxCase):
    def test_i1_only_loopback_and_no_route_out(self):
        observed = self.probe('''import json,socket
names=sorted(line.split(':')[0].strip() for line in open('/proc/net/dev').read().splitlines()[2:])
outbound=[]
for address in [('1.1.1.1',443),('8.8.8.8',53)]:
    try: socket.create_connection(address,timeout=2); outbound.append(address[0])
    except OSError: pass
server=socket.socket(); server.bind(('127.0.0.1',0)); server.listen(1)
client=socket.create_connection(server.getsockname()); accepted,_=server.accept()
client.sendall(b'loop'); print(json.dumps({'interfaces':names,'outbound':outbound,'loopback':accepted.recv(4).decode()}))
''')
        self.assertEqual(observed, {'interfaces': ['lo'], 'outbound': [], 'loopback': 'loop'})

    def test_i2_no_host_secrets_home_or_environment(self):
        secret = self.root / 'private.txt'; secret.write_text('SYNTHETIC_PRIVATE')
        (self.workspace / 'escape').symlink_to(secret)
        with patch.dict(os.environ, {'SYNTHETIC_HOST_SECRET': 'leak'}):
            observed = self.probe(f'''import json,os
from pathlib import Path
print(json.dumps({{'env':sorted(k for k in os.environ if 'SECRET' in k),'home':os.environ['HOME'],
  'host_home':Path({str(Path.home())!r}).exists(),'escaped':Path('escape').exists(),
  'private':Path({str(secret)!r}).exists()}}))
''')
        self.assertEqual(observed, {'env': [], 'home': '/home/worker', 'host_home': False, 'escaped': False, 'private': False})

    def test_p1_worker_cannot_read_or_write_sandbox_root_files(self):
        observed = self.probe('''import json,os
from pathlib import Path
def denied(action):
    try: action(); return False
    except PermissionError: return True
print(json.dumps({'uid':os.getuid(),
  'root_dir':denied(lambda: os.listdir('/root')),
  'control':denied(lambda: os.listdir('/root/control')),
  'outcome':denied(lambda: Path('/root/control/outcome.json').write_text('forged')),
  'passwd':denied(lambda: open('/etc/passwd','a').write('x')),
  'setuid':denied(lambda: os.setuid(0)),
  'no_new_privs':'NoNewPrivs:\\t1' in Path('/proc/self/status').read_text()}))
''')
        self.assertEqual(observed, {'uid': os.getuid(), 'root_dir': True, 'control': True, 'outcome': True,
                                    'passwd': True, 'setuid': True, 'no_new_privs': True})

    def test_p2_p3_worker_files_on_host_mounts_are_the_service_users_and_removable(self):
        result = vm.run(self.runtime, self.workspace, ['/bin/sh', '-c',
            'mkdir -p a/b/c && echo data > a/b/c/file && ln -s file a/b/c/link && mv a/b/c/file a/b/c/moved'], {}, timeout=30)
        self.assertEqual(result['exit_code'], 0, result)
        self.assertEqual((self.workspace / 'a/b/c/moved').read_text(), 'data\n')
        for base, dirs, files in os.walk(self.workspace):
            for name in [*dirs, *files]:
                info = os.lstat(os.path.join(base, name))
                self.assertEqual(info.st_uid, os.getuid(), name)
                self.assertFalse(info.st_mode & (stat.S_ISUID | stat.S_ISGID), name)
                if not stat.S_ISLNK(info.st_mode):
                    self.assertFalse(stat.S_IMODE(info.st_mode) & 0o002, name)
        shutil.rmtree(self.workspace / 'a')

    def test_p4_worker_cannot_reach_pid_1(self):
        observed = self.probe('''import json,os,signal
def denied(action):
    try: action(); return False
    except (PermissionError,ProcessLookupError): return True
print(json.dumps({'environ':denied(lambda: open('/proc/1/environ','rb').read()),
  'fd':denied(lambda: os.listdir('/proc/1/fd')),'signal':denied(lambda: os.kill(1,0))}))
''')
        self.assertEqual(observed, {'environ': True, 'fd': True, 'signal': True})

    def test_i5_both_cleanup_proofs_and_no_launcher_state_remains(self):
        before = set(os.listdir(STATE)) if STATE.is_dir() else set()
        bundles = vm.sandbox.sandbox_root()
        bundles_before = set(os.listdir(bundles)) if bundles.is_dir() else set()
        receipt_dir = self.root / 'receipt'; receipt_dir.mkdir(mode=0o700)
        result = self.run_python('print("done")', cleanup_receipt=receipt_dir / 'cleanup-complete')
        self.assertEqual(result['stdout'], 'done\n')
        self.assertTrue(vm.cleanup_verified(receipt_dir / 'cleanup-complete'))
        after = set(os.listdir(STATE)) if STATE.is_dir() else set()
        self.assertEqual(after - before, set(), 'launcher state left after delete')
        self.assertEqual(set(os.listdir(bundles)) - bundles_before, set(), 'bundle dir left after a verified run')

    def test_no_root_owned_or_setuid_file_in_writable_mounts(self):
        result = vm.run(self.runtime, self.workspace, ['/bin/sh', '-c',
            'echo x > plain && cp /bin/true tool && chmod 6755 tool'], {}, timeout=30)
        self.assertEqual(result['exit_code'], 0, result)
        for path in self.workspace.rglob('*'):
            info = path.lstat()
            self.assertNotEqual(info.st_uid, 0, path)
            self.assertFalse(info.st_mode & (stat.S_ISUID | stat.S_ISGID), path)

    def test_i6_output_limit_stops_a_running_command_before_its_deadline(self):
        program = "import os,time; os.write(1,b'x'*(9*1024*1024)); time.sleep(60)"
        started = time.monotonic()
        with self.assertRaisesRegex(vm.Unavailable, 'exceeded output limit'):
            self.run_python(program, timeout=20)
        self.assertLess(time.monotonic() - started, 20)

    def test_exit_status_is_from_guest_command_and_deadline_stops_the_sandbox(self):
        self.assertEqual(self.run_python('raise SystemExit(17)')['exit_code'], 17)
        with self.assertRaises(vm.CommandTimedOut):
            vm.run(self.runtime, self.workspace, ['/bin/sh', '-c', 'sleep 60'], {}, timeout=2)

    def test_timeout_prevents_later_background_writes(self):
        program = "import os,time; os.setsid(); open('ready.txt','w').write('ready'); time.sleep(5); open('late.txt','w').write('late')"
        with self.assertRaises(vm.CommandTimedOut):
            self.run_python("import subprocess,time; subprocess.Popen(['/usr/bin/python3','-c'," + repr(program) + "]); time.sleep(60)",
                            timeout=4)
        self.assertTrue((self.workspace / 'ready.txt').exists(), 'probe must reach its detached child before timeout')
        time.sleep(6)
        self.assertFalse((self.workspace / 'late.txt').exists())

    def test_read_only_dependency_tree_is_visible_but_not_writable(self):
        cache = self.root / 'ort'; cache.mkdir(); (cache / 'fixture.a').write_bytes(b'synthetic native dependency')
        self.runtime.config['ort_cache'] = str(cache)
        observed = self.probe('''import json,os
from pathlib import Path
cache=Path(os.environ['ORT_CACHE_DIR']); result={'value':(cache/'fixture.a').read_text()}
try: (cache/'fixture.a').write_text('forged'); result['writable']=True
except OSError: result['writable']=False
print(json.dumps(result))
''')
        self.assertEqual(observed, {'value': 'synthetic native dependency', 'writable': False})
        self.assertEqual((cache / 'fixture.a').read_bytes(), b'synthetic native dependency')


class SandboxBuildCacheTests(SandboxCase):
    """D10 and T4: the per-session cache directory keeps sub-second mtimes, which Cargo needs."""

    def test_cache_directory_keeps_subsecond_mtimes_worker_ownership_and_contents(self):
        cache = self.root / 'build-cache'; cache.mkdir(mode=0o700)
        result = vm.run(self.runtime, self.workspace, ['/usr/bin/python3', '-c', '''import json,os
path='/build-cache/target/stamp'
open(path,'w').write('one'); os.utime(path,ns=(1700000000123456789,1700000000123456789))
print(json.dumps({'mtime_ns':os.stat(path).st_mtime_ns,'cargo_home':os.environ['CARGO_HOME'],
  'seeded':os.path.exists('/build-cache/cargo-home/.jarvis-seeded')}))
'''], {}, timeout=60, build_cache=str(cache))
        self.assertEqual(result['exit_code'], 0, result)
        observed = json.loads(result['stdout'])
        self.assertEqual(observed, {'mtime_ns': 1700000000123456789, 'cargo_home': '/build-cache/cargo-home', 'seeded': True})
        stamp = cache / 'target/stamp'
        self.assertEqual(stamp.stat().st_mtime_ns % 1_000_000_000, 123456789, 'sub-second mtime lost on the host')
        for path in [cache, *cache.rglob('*')]:
            self.assertEqual(path.lstat().st_uid, os.getuid(), path)
        again = vm.run(self.runtime, self.workspace, ['/usr/bin/python3', '-c',
                       "print(open('/build-cache/target/stamp').read())"], {}, timeout=60, build_cache=str(cache))
        self.assertEqual(again['stdout'], 'one\n', 'the session cache did not persist across commands')


class SandboxCargoTests(SandboxCase):
    def setUp(self):
        super().setUp()
        if 'toolchain' not in self.runtime.config:
            self.skipTest('the sandbox config declares no toolchain')

    def test_cargo_compiles_and_runs_tests_with_loopback_and_process_sessions(self):
        (self.workspace / 'src').mkdir()
        (self.workspace / 'Cargo.toml').write_text('[package]\nname="synthetic-sandbox-fixture"\nversion="0.1.0"\nedition="2021"\n')
        source = '''#[test]
fn guest_runtime_supports_normal_tests() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let _server = listener.accept().unwrap();
    drop(client);
    assert!(std::process::Command::new("setsid").arg("true").status().unwrap().success());
}
'''
        (self.workspace / 'src/lib.rs').write_text(source)
        result = vm.run(self.runtime, self.workspace, ['cargo', 'test', '--offline'], {}, timeout=120)
        self.assertEqual(result['exit_code'], 0, result)
        self.assertIn('1 passed', result['stdout'])
        self.assertEqual((self.workspace / 'src/lib.rs').read_text(), source)
        self.assertTrue(all(path.lstat().st_uid == os.getuid() for path in (self.workspace / 'target').rglob('*')))



class SandboxComputePrepareTests(SandboxCase):
    """#3135: compute dependency preparation installs a real wheel under gVisor, sealed host-side."""
    def setUp(self):
        super().setUp()
        if not (os.environ.get('JARVIS_TEST_COMPUTE_PIP') and os.environ.get('JARVIS_TEST_COMPUTE_SCRATCH')):
            self.skipTest('requires JARVIS_TEST_COMPUTE_PIP and JARVIS_TEST_COMPUTE_SCRATCH')
        spec = importlib.util.spec_from_file_location('sandbox_conformance_compute', HERE.parent / 'code-mode-compute.py')
        self.compute = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.compute)

    def test_compute_prepare_installs_a_real_wheel_and_execution_reads_it_read_only(self):
        compute = self.compute
        backend = compute.VMBackend(os.environ[CONFIG], os.environ['JARVIS_TEST_COMPUTE_SCRATCH'],
                                    json.loads(Path(os.environ['JARVIS_TEST_COMPUTE_PIP']).read_text()))
        self.addCleanup(backend.close)
        task = compute.ComputeTask(backend, compute.ArtifactStore(self.root), enabled=True)
        code = """
import et_xmlfile, os
from pathlib import Path
try:
    Path(et_xmlfile.__file__).write_text('mutated')
    raise AssertionError('dependency environment is writable')
except OSError:
    pass
assert not os.path.exists('/root/control') or not os.access('/root/control', os.W_OK)
print('imported', et_xmlfile.__name__)
"""
        result = task.execute({'runtime': 'python', 'dependencies': ['et-xmlfile==2.0.0'], 'code': code,
                               'timeoutSecs': 120})
        self.assertTrue(result['ok'], result)
        self.assertIn('imported et_xmlfile', result['stdout'])
        self.assertEqual([entry['name'] for entry in result['dependencyLock']], ['et-xmlfile'])
        self.assertTrue(backend.scratch.directory_mode)
        envs = backend.scratch.cache / 'envs'
        [environment] = list(envs.iterdir())
        for path in [environment, *environment.rglob('*')]:
            info = path.lstat()
            self.assertEqual(info.st_uid, os.getuid(), path)
            self.assertFalse(info.st_mode & (stat.S_ISUID | stat.S_ISGID | 0o222), path)

    def test_disk_exhaustion_in_work_is_a_resource_limit(self):
        compute = self.compute
        backend = compute.VMBackend(os.environ[CONFIG], os.environ['JARVIS_TEST_COMPUTE_SCRATCH'])
        self.addCleanup(backend.close)
        task = compute.ComputeTask(backend, compute.ArtifactStore(self.root), enabled=True)
        code = "from pathlib import Path\nfor i in range(20):Path('/work/chunk-'+str(i)).write_bytes(b'x'*(20*1024*1024))"
        result = task.execute({'runtime': 'python', 'dependencies': [], 'code': code, 'outputs': ['bad'],
                               'timeoutSecs': 60})
        self.assertFalse(result['ok'], result)
        self.assertEqual(result['error']['code'], 'resource_limit', result)
        self.assertTrue(task.records[-1]['cleanupVerified'])


class ConformanceGateTests(unittest.TestCase):
    def test_suite_skips_without_sandbox_config(self):
        environment = {key: value for key, value in os.environ.items() if key != CONFIG}
        result = subprocess.run([sys.executable, '-m', 'unittest', '-v', 'sandbox_conformance_test.SandboxCoreTests',
                                 'sandbox_conformance_test.SandboxBuildCacheTests', 'sandbox_conformance_test.SandboxCargoTests'],
                                cwd=HERE, env=environment, capture_output=True, text=True, timeout=120)
        self.assertEqual(result.returncode, 0, result.stderr)
        cases = [name for cls in (SandboxCoreTests, SandboxBuildCacheTests, SandboxCargoTests) for name in unittest.TestLoader().getTestCaseNames(cls)]
        self.assertGreaterEqual(len(cases), 11)
        self.assertIn(f'OK (skipped={len(cases)})', result.stderr)
        for name in ('codex_build_vm_test.py', 'codex_tool_bridge_test.py'):
            self.assertNotIn('JARVIS_TEST_VM_CONFIG', (HERE / name).read_text(), name)

    def test_cargo_cases_skip_without_toolchain(self):
        runtime = vm.Runtime(); runtime.config = {'version': 2, 'memory_mb': 1024}
        with patch.dict(os.environ, {CONFIG: '/synthetic/runtime.json'}), \
                patch(f'{__name__}.load_runtime', return_value=runtime):
            outcome = unittest.TestResult()
            SandboxCargoTests('test_cargo_compiles_and_runs_tests_with_loopback_and_process_sessions').run(outcome)
        self.assertEqual([reason for _, reason in outcome.skipped], ['the sandbox config declares no toolchain'])
        self.assertEqual((outcome.errors, outcome.failures), ([], []))


if __name__ == '__main__':
    unittest.main()
