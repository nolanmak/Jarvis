#!/usr/bin/env python3
"""Actual subprocess fixtures for durable raw-verifier output, without models."""
import hashlib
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


class CaptureTests(unittest.TestCase):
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
            self.assertFalse(Path(f'/proc/{child}').exists(), 'result published before the child was reaped')
            self.assertEqual((self.session / 'cleanup-complete').read_bytes(), b'all-descendants-reaped\n')
        finally:
            if owner.poll() is None:
                owner.kill()
                owner.communicate(timeout=5)
            try:
                command = Path(f'/proc/{supervisor}/cmdline').read_bytes()
                if str(self.session).encode() in command:
                    os.kill(supervisor, signal.SIGTERM)
            except (FileNotFoundError, ProcessLookupError):
                pass


@unittest.skipUnless(sys.platform.startswith('linux'), 'the supervisor needs a Linux subreaper')
class UnsignallableDescendantTests(unittest.TestCase):
    """gVisor: a root-owned descendant (sudo, runsc) can't be signalled by the service user."""

    def test_permission_denied_descendant_is_awaited_not_fatal(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            receipt = root / 'cleanup-complete'
            # Every SIGKILL the supervisor sends is refused, as for a root-owned process;
            # the detached grandchild then exits by itself and waitpid still reaps it.
            driver = ("import os,runpy,signal,sys\n"
                      "real_kill,real_killpg=os.kill,os.killpg\n"
                      "def refuse(real):\n"
                      "    def call(pid,sig):\n"
                      "        if sig==signal.SIGKILL: raise PermissionError(1,'Operation not permitted')\n"
                      "        return real(pid,sig)\n"
                      "    return call\n"
                      "os.kill,os.killpg=refuse(real_kill),refuse(real_killpg)\n"
                      "sys.argv=sys.argv[1:]\n"
                      "runpy.run_path(sys.argv[0],run_name='__main__')\n")
            for lifetime, reaped in [(0.3, True), (60, False)]:
                with self.subTest(descendant_lifetime=lifetime):
                    receipt.unlink(missing_ok=True)
                    marker = root / f'descendant-{lifetime}'
                    grandchild = f"import os,time; open({str(marker)!r},'w').write(str(os.getpid())); time.sleep({lifetime})"
                    child = ("import os,subprocess,sys,time; subprocess.Popen([sys.executable,'-c',"
                             f"{grandchild!r}],start_new_session=True,stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)\n"
                             f"while not os.path.exists({str(marker)!r}): time.sleep(0.01)")
                    result = subprocess.run([sys.executable, '-I', '-c', driver, str(SUPERVISOR), str(receipt),
                                             sys.executable, '-I', '-c', child],
                                            env={'PATH': '/usr/bin:/bin'}, capture_output=True, timeout=20)
                    if reaped:
                        self.assertEqual(result.returncode, 0, result.stderr.decode())
                        self.assertEqual(receipt.read_bytes(), b'all-descendants-reaped\n')
                    else:
                        # A descendant still alive at the deadline: never a receipt.
                        pid = int(marker.read_text())
                        alive = Path(f'/proc/{pid}').exists()
                        try:
                            os.kill(pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass
                        self.assertTrue(alive, 'the fixture descendant ended before the deadline')
                        self.assertEqual(result.returncode, 125, result.stderr.decode())
                        self.assertFalse(receipt.exists(), 'a receipt was written while a descendant lived')


if __name__ == '__main__':
    unittest.main()
