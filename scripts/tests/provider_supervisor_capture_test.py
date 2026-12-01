#!/usr/bin/env python3
"""Actual subprocess fixtures for durable raw-verifier output, without models."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest

SUPERVISOR = Path(__file__).resolve().parents[1] / 'provider-supervisor.py'

# Only the kqueue parent watch is darwin-only, so the polled descendant
# tracking, signalling and receipt decisions are exercised on any platform.
DARWIN_DRIVER = """
import importlib.util, sys
script, receipt, fault = sys.argv[1:4]
spec = importlib.util.spec_from_file_location('supervisor_fixture', script)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
module.parent_exit_watch = lambda parent: (lambda: False)
module.platform_tree = lambda parent, backend=module.DarwinTree: backend(parent)
if fault == 'survivor':
    module.DarwinTree.sweep = lambda self: {2 ** 22}
elif fault == 'unprovable':
    module.DarwinTree.sweep = lambda self: None
elif fault == 'snapshot':
    module.process_snapshot = lambda: None
sys.exit(module.supervise(receipt, sys.argv[4:]))
"""

DETACHED_CHILD = ("import os,sys,time; from pathlib import Path; os.setsid(); "
                  "Path(sys.argv[1]).write_text(f'{os.getpid()} {os.getsid(0)}'); "
                  "time.sleep(1.5); Path(sys.argv[2]).write_text('escaped')")

PROVIDER_DETACHING_A_CHILD = ("import subprocess,sys,time; "
                              "subprocess.Popen([sys.executable,'-I','-c',sys.argv[1],sys.argv[2],sys.argv[3]]); "
                              "time.sleep(0.8)")


def load_supervisor():
    spec = importlib.util.spec_from_file_location('supervisor_fixture', SUPERVISOR)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def alive(pid):
    """Liveness without /proc; a process pending reaping is not alive."""
    state = subprocess.run(['ps', '-o', 'state=', '-p', str(pid)], capture_output=True).stdout.split()
    return bool(state) and not state[0].startswith(b'Z')


def command_line(pid):
    """What the process was started as, so a reused pid is not signalled."""
    return subprocess.run(['ps', '-o', 'command=', '-p', str(pid)], capture_output=True).stdout


class SupervisorFixture(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.session = self.root / 'supervisor'
        self.capture = self.root / 'capture'
        for path in (self.session, self.capture):
            path.mkdir(mode=0o700)
        self.command = hashlib.sha256(b'original raw command fixture').hexdigest()
        request = self.capture / 'request.json'
        request.write_text(json.dumps({'version': 1, 'command': self.command, 'output_limit': 1024}))
        request.chmod(0o600)
        proceed = self.session / 'launch-continue'
        proceed.write_bytes(b'admitted\n')
        proceed.chmod(0o600)
        self.environment = {'PATH': '/usr/bin:/bin', 'JARVIS_SUPERVISOR_ADMISSION': '1',
                            'JARVIS_RAW_VERIFIER_CAPTURE': str(self.capture)}

    def launch(self, code):
        return subprocess.run([sys.executable, '-I', str(SUPERVISOR),
                               str(self.session / 'cleanup-complete'),
                               sys.executable, '-I', '-c', code],
                              env=self.environment, capture_output=True, timeout=10)

    def manifest(self):
        path = self.capture / 'result.json'
        self.assertTrue(path.exists(), 'the supervisor lost the actual command result')
        return json.loads(path.read_text())


class CaptureTests(SupervisorFixture):
    def test_completed_command_is_recorded_before_controller_consumption(self):
        result = self.launch("import os,sys; assert 'JARVIS_RAW_VERIFIER_CAPTURE' not in os.environ; print('false'); print('diagnostic',file=sys.stderr)")
        record = self.manifest()
        self.assertEqual(result.returncode, 0, result.stderr.decode())
        self.assertEqual(record['command'], self.command)
        self.assertEqual(record['exit_code'], 0)
        self.assertFalse(record['interrupted'])
        self.assertTrue(record['output_complete'])
        for name, expected in [('stdout', b'false\n'), ('stderr', b'diagnostic\n')]:
            self.assertEqual((self.capture / name).read_bytes(), expected)
            self.assertEqual(record[name + '_sha256'], hashlib.sha256(expected).hexdigest())
            self.assertEqual(record[name + '_bytes'], len(expected))
        self.assertEqual(result.stdout, b'', 'recording must not depend on a live controller pipe')

    def test_output_limit_is_a_recorded_interruption(self):
        self.launch("import sys; sys.stdout.write('x'*8192); sys.stdout.flush()")
        record = self.manifest()
        self.assertTrue(record['interrupted'])
        self.assertFalse(record['output_complete'])
        self.assertLessEqual((self.capture / 'stdout').stat().st_size, 1024)

    def test_untrusted_capture_directory_refuses_before_child_release(self):
        self.capture.chmod(0o755)
        touched = self.root / 'child-ran'
        result = self.launch(f"from pathlib import Path; Path({str(touched)!r}).touch()")
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(touched.exists())

    def test_cancellation_before_release_is_retained_without_running_child(self):
        (self.session / 'launch-continue').unlink()
        touched = self.root / 'child-ran'
        process = subprocess.Popen([sys.executable, '-I', str(SUPERVISOR),
                                    str(self.session / 'cleanup-complete'), sys.executable, '-I', '-c',
                                    f"from pathlib import Path; Path({str(touched)!r}).touch()"],
                                   env=self.environment, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            deadline = time.monotonic() + 5
            while not (self.session / 'launch-ready').exists() and time.monotonic() < deadline:
                time.sleep(0.01)
            self.assertTrue((self.session / 'launch-ready').exists())
            process.terminate()
            process.communicate(timeout=5)
            record = self.manifest()
            self.assertTrue(record['interrupted'])
            self.assertEqual(record['terminal_cause'], 'cancelled_before_dispatch')
            self.assertFalse(touched.exists())
        finally:
            if process.poll() is None:
                process.kill()
                process.communicate(timeout=5)

    def test_cancellation_during_probe_is_not_overwritten(self):
        touched = self.root / 'child-ran-after-cancellation'
        # Deliver SIGTERM while the cancellation-file probe is in progress.
        # Its false result must never overwrite the handler's sticky stop bit.
        driver = """
import importlib.util, os, signal, sys
from pathlib import Path
script, receipt = sys.argv[1:3]
spec = importlib.util.spec_from_file_location('supervisor_fixture', script)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
original_exists = Path.exists
cancel = Path(receipt).with_name('cancel-requested')
fired = False
def probe(path):
    global fired
    if path == cancel and not fired:
        fired = True
        os.kill(os.getpid(), signal.SIGTERM)
        return False
    return original_exists(path)
Path.exists = probe
sys.exit(module.supervise(receipt, sys.argv[3:]))
"""
        result = subprocess.run([sys.executable, '-I', '-c', driver, str(SUPERVISOR),
                                 str(self.session / 'cleanup-complete'), sys.executable, '-I', '-c',
                                 f"from pathlib import Path; Path({str(touched)!r}).touch()"],
                                env=self.environment, capture_output=True, timeout=10)
        self.assertFalse(touched.exists(), 'SIGTERM was lost and the refused command ran')
        self.assertEqual(result.returncode, 125, result.stderr.decode())
        self.assertEqual((self.session / 'cleanup-complete').read_bytes(), b'all-descendants-reaped\n')
        record = self.manifest()
        self.assertTrue(record['interrupted'])
        self.assertEqual(record['terminal_cause'], 'cancelled_before_dispatch')

    def test_owner_death_retains_an_interrupted_result_and_reaps_child(self):
        started = self.root / 'started'
        child_code = f"import os,time; from pathlib import Path; print('before owner exit',flush=True); Path({str(started)!r}).write_text(str(os.getpid())); time.sleep(60)"
        owner_code = "import subprocess,sys; p=subprocess.Popen(sys.argv[1:],stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL); print(p.pid,flush=True); sys.stdin.readline()"
        owner = subprocess.Popen([sys.executable, '-I', '-c', owner_code,
                                  sys.executable, '-I', str(SUPERVISOR),
                                  str(self.session / 'cleanup-complete'),
                                  sys.executable, '-I', '-c', child_code],
                                 env=self.environment, stdin=subprocess.PIPE,
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        supervisor = int(owner.stdout.readline())
        try:
            deadline = time.monotonic() + 5
            while not started.exists() and time.monotonic() < deadline:
                time.sleep(0.01)
            self.assertTrue(started.exists(), 'the live child never reached its handshake')
            child = int(started.read_text())
            owner.kill()
            owner.communicate(timeout=5)
            deadline = time.monotonic() + 5
            while not (self.capture / 'result.json').exists() and time.monotonic() < deadline:
                time.sleep(0.01)
            record = self.manifest()
            self.assertTrue(record['interrupted'])
            self.assertEqual(record['command'], self.command)
            self.assertIn(b'before owner exit', (self.capture / 'stdout').read_bytes())
            self.assertFalse(alive(child), 'result published before the child was reaped')
            self.assertEqual((self.session / 'cleanup-complete').read_bytes(), b'all-descendants-reaped\n')
        finally:
            if owner.poll() is None:
                owner.kill()
                owner.communicate(timeout=5)
            try:
                if str(self.session).encode() in command_line(supervisor):
                    os.kill(supervisor, signal.SIGTERM)
            except ProcessLookupError:
                pass


class DarwinBackendTests(unittest.TestCase):
    """Descendant identity discovery for the platform without /proc."""
    def setUp(self):
        self.module = load_supervisor()

    def test_a_detached_descendant_stays_in_the_tracked_chain(self):
        listing = ('  100     1 Mon Dec  1 10:00:00 2026\n'
                   '  101   100 Mon Dec  1 10:00:01 2026\n'
                   '  102   101 Mon Dec  1 10:00:02 2026\n'
                   '  200     1 Mon Dec  1 10:00:03 2026\n').encode()
        table = self.module.process_table(listing)
        self.assertEqual(self.module.descendant_identities(table, 100),
                         {101: 'Mon Dec  1 10:00:01 2026', 102: 'Mon Dec  1 10:00:02 2026'})

    def test_an_unreadable_process_table_is_never_trusted(self):
        for listing in [None, b'', b'100 1\n', b'oops 1 Mon Dec  1 10:00:00 2026\n', b'100 1 \n']:
            self.assertIsNone(self.module.process_table(listing), listing)

    def test_a_reused_pid_is_not_a_live_tracked_identity(self):
        table = self.module.process_table(b'  101   100 Mon Dec  1 10:00:01 2026\n')
        self.assertEqual(self.module.live_identities(table, {101: 'Mon Dec  1 10:00:01 2026'}), {101})
        self.assertEqual(self.module.live_identities(table, {101: 'Tue Dec  2 10:00:01 2026'}), set())
        self.assertEqual(self.module.live_identities(table, {999: 'Mon Dec  1 10:00:01 2026'}), set())


class DarwinSupervisionTests(SupervisorFixture):
    """The darwin backend end to end: no prctl, no /proc, polled identities."""
    def launch(self, code, *arguments, fault='none'):
        return subprocess.run([sys.executable, '-I', '-c', DARWIN_DRIVER, str(SUPERVISOR),
                               str(self.session / 'cleanup-complete'), fault,
                               sys.executable, '-I', '-c', code, *arguments],
                              env=self.environment, capture_output=True, timeout=20)

    def test_completed_command_is_recorded_with_its_cleanup_backend(self):
        result = self.launch("import sys; print('false'); print('diagnostic',file=sys.stderr)")
        self.assertEqual(result.returncode, 0, result.stderr.decode())
        record = self.manifest()
        self.assertEqual(record['command'], self.command)
        self.assertEqual(record['exit_code'], 0)
        self.assertFalse(record['interrupted'])
        self.assertEqual((self.capture / 'stdout').read_bytes(), b'false\n')
        self.assertEqual((self.session / 'cleanup-complete').read_bytes(), b'all-descendants-reaped\n')
        self.assertEqual(json.loads((self.session / 'cleanup-receipt.json').read_text())['backend'],
                         'darwin-pgroup-poll')

    def test_a_descendant_that_left_the_session_is_still_signalled(self):
        detached = self.root / 'detached-identity'
        marker = self.root / 'unexpected-detached-effect'
        result = self.launch(PROVIDER_DETACHING_A_CHILD, DETACHED_CHILD, str(detached), str(marker))
        self.assertEqual(result.returncode, 0, result.stderr.decode())
        pid, session = (int(value) for value in detached.read_text().split())
        self.assertEqual(pid, session, 'the fixture never left the provider session')
        self.assertFalse(alive(pid), 'the detached descendant outlived its tracked identity')
        self.assertEqual((self.session / 'cleanup-complete').read_bytes(), b'all-descendants-reaped\n')
        self.assertEqual(json.loads((self.session / 'cleanup-receipt.json').read_text())['backend'],
                         'darwin-pgroup-poll')
        time.sleep(1.2)
        self.assertFalse(marker.exists(), 'the detached descendant still did its work')

    def unproven_cleanup(self, fault):
        result = self.launch("print('false')", fault=fault)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('provider descendant cleanup did not complete', result.stderr.decode())
        self.assertFalse((self.session / 'cleanup-complete').exists())
        self.assertFalse((self.session / 'cleanup-receipt.json').exists())
        self.assertFalse((self.capture / 'result.json').exists())

    def test_a_surviving_tracked_descendant_publishes_no_success_receipt(self):
        self.unproven_cleanup('survivor')

    def test_an_unreadable_descendant_chain_publishes_no_success_receipt(self):
        self.unproven_cleanup('unprovable')

    def test_an_unreadable_process_table_refuses_before_the_provider_runs(self):
        touched = self.root / 'child-ran'
        result = self.launch(f"from pathlib import Path; Path({str(touched)!r}).touch()", fault='snapshot')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('readable process table', result.stderr.decode())
        self.assertFalse(touched.exists())
        self.assertFalse((self.session / 'cleanup-complete').exists())


if __name__ == '__main__':
    unittest.main()
