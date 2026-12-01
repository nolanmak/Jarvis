"""gvisor-wrapper.py (spec D7, v7 B3, B12) against a fake sudo and a fake root launcher."""
import json
import os
from pathlib import Path
import signal
import stat
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest

SCRIPTS = Path(__file__).resolve().parents[1]
WRAPPER = SCRIPTS / 'gvisor-wrapper.py'
# Production constants stay fixed; only this test driver points them at fakes.
DRIVER = textwrap.dedent('''
    import importlib.util, sys
    spec = importlib.util.spec_from_file_location('gvisor_wrapper', sys.argv[1])
    wrapper = importlib.util.module_from_spec(spec); spec.loader.exec_module(wrapper)
    assert wrapper.SUDO == ['sudo', '-n'] and wrapper.LAUNCHER == '/usr/local/libexec/jarvis-runsc'
    assert wrapper.STATE_BASE == '/run/jarvis-runsc'
    wrapper.SUDO = [sys.argv[2], '-n']; wrapper.LAUNCHER = sys.argv[3]; wrapper.STATE_BASE = sys.argv[4]
    sys.exit(wrapper.main(sys.argv[5:]))
''')
FAKE_SUDO = textwrap.dedent('''\
    #!{python}
    import os, sys
    if sys.argv[1] != '-n':
        sys.exit(97)
    os.execv(sys.argv[2], sys.argv[2:])
''')
# Behaviour comes from files in its own dir: run-exit, run-waits, delete-exit, keep-state.
FAKE_LAUNCHER = textwrap.dedent('''\
    #!{python}
    import json, os, sys, time
    here = {here!r}
    state = os.path.join({state!r}, str(os.getuid()))
    with open(os.path.join(here, 'calls.jsonl'), 'a') as log:
        log.write(json.dumps({{'argv': sys.argv[1:], 'id_file': os.path.exists(os.path.join({private!r}, 'sandbox-id'))}}) + '\\n')
    flag = lambda name: os.path.exists(os.path.join(here, name))
    value = lambda name, default: int(open(os.path.join(here, name)).read()) if flag(name) else default
    verb, cid = sys.argv[1], sys.argv[-1]
    if verb == 'run':
        os.makedirs(os.path.join(state, cid))
        sys.stdout.write('guest-output\\n'); sys.stdout.flush()
        if flag('run-waits'):
            open(os.path.join(here, 'running'), 'w').close()
            while not flag('killed'):
                time.sleep(0.01)
            sys.exit(143)
        sys.exit(value('run-exit', 0))
    if verb == 'kill':
        open(os.path.join(here, 'killed'), 'w').close()
        sys.exit(0)
    if verb == 'delete':
        if not flag('keep-state') and os.path.isdir(os.path.join(state, cid)):
            os.rmdir(os.path.join(state, cid))
        sys.exit(value('delete-exit', 0))
    sys.exit(2)
''')


class GvisorWrapperTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(os.path.realpath(temporary.name))
        self.fake = self.root / 'fake'; self.fake.mkdir()
        self.state = self.root / 'run'; self.state.mkdir()
        self.private = self.root / 'private'; self.private.mkdir(mode=0o700)
        self.bundle = self.private / 'bundle'; self.bundle.mkdir()
        self.writable = self.root / 'workspace'; self.writable.mkdir()
        self.sudo = self.fake / 'sudo'
        self.sudo.write_text(FAKE_SUDO.format(python=sys.executable)); self.sudo.chmod(0o755)
        self.launcher = self.fake / 'jarvis-runsc'
        self.launcher.write_text(FAKE_LAUNCHER.format(python=sys.executable, here=str(self.fake),
                                                      state=str(self.state), private=str(self.private)))
        self.launcher.chmod(0o755)

    def set(self, name, value=''):
        (self.fake / name).write_text(str(value))

    def command(self):
        return [sys.executable, '-I', '-c', DRIVER, str(WRAPPER), str(self.sudo), str(self.launcher), str(self.state),
                str(self.private), str(self.bundle), str(self.writable)]

    def calls(self):
        path = self.fake / 'calls.jsonl'
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def sandbox_id(self):
        path = self.private / 'sandbox-id'
        self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
        data = path.read_text()
        self.assertRegex(data, r'\A[0-9a-f]{16}\n\Z')
        return data.strip()

    def proof(self):
        return self.private / 'sandbox-proof'

    def test_clean_exit_writes_proof_and_keeps_exit_status(self):
        setuid = self.writable / 'escalate'; setuid.write_bytes(b'x'); setuid.chmod(0o6755)
        nested = self.writable / 'target'; nested.mkdir(); (nested / 'tool').write_bytes(b'x')
        (nested / 'tool').chmod(0o4700)
        (self.writable / 'link').symlink_to(setuid)
        for code in (0, 3):
            with self.subTest(code=code):
                for name in ('calls.jsonl',):
                    (self.fake / name).unlink(missing_ok=True)
                for name in ('sandbox-id', 'sandbox-proof'):
                    (self.private / name).unlink(missing_ok=True)
                self.set('run-exit', code)
                result = subprocess.run(self.command(), capture_output=True, timeout=30)
                self.assertEqual(result.returncode, code, result.stderr)
                self.assertEqual(result.stdout, b'guest-output\n', 'run did not inherit the caller stdio')
                identifier = self.sandbox_id()
                calls = self.calls()
                self.assertEqual([call['argv'] for call in calls],
                                 [['run', str(self.bundle), identifier], ['delete', identifier]])
                self.assertTrue(calls[0]['id_file'], 'sandbox-id was not written before run')
                self.assertEqual(self.proof().read_bytes(), b'sandbox-deleted\n')
                self.assertEqual(stat.S_IMODE(self.proof().stat().st_mode), 0o600)
                self.assertEqual(stat.S_IMODE(setuid.stat().st_mode), 0o755)
                self.assertEqual(stat.S_IMODE((nested / 'tool').stat().st_mode), 0o700)
                self.assertFalse((self.private / 'runsc-root').exists())

    def test_sigterm_forwarded_as_launcher_kill_then_delete(self):
        self.set('run-waits')
        process = subprocess.Popen(self.command(), stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        deadline = time.monotonic() + 10
        while not (self.fake / 'running').exists():
            self.assertIsNone(process.poll(), 'wrapper exited before run started')
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.01)
        process.send_signal(signal.SIGTERM)
        self.assertEqual(process.wait(timeout=10), 143)
        identifier = self.sandbox_id()
        argv = [call['argv'] for call in self.calls()]
        self.assertEqual(argv, [['run', str(self.bundle), identifier], ['kill', identifier], ['delete', identifier]])
        self.assertFalse(any(arg.startswith('-') for call in argv for arg in call), 'a runsc flag reached the launcher')
        self.assertEqual(self.proof().read_bytes(), b'sandbox-deleted\n')

    def test_delete_failure_or_leftover_state_writes_no_proof(self):
        for name, setup in [('delete-exit', lambda: self.set('delete-exit', 1)), ('keep-state', lambda: self.set('keep-state'))]:
            with self.subTest(name):
                for flag in ('delete-exit', 'keep-state'):
                    (self.fake / flag).unlink(missing_ok=True)
                for leftover in ('sandbox-id', 'sandbox-proof'):
                    (self.private / leftover).unlink(missing_ok=True)
                setup()
                self.set('run-exit', 0)
                result = subprocess.run(self.command(), capture_output=True, timeout=30)
                self.assertEqual(result.returncode, 0, 'the run status must pass through unchanged')
                self.assertFalse(self.proof().exists(), f'{name}: proof written without a verified delete')
        (self.fake / 'keep-state').unlink()
        for leftover in ('sandbox-id', 'sandbox-proof'):
            (self.private / leftover).unlink(missing_ok=True)
        result = subprocess.run(self.command() + ['/nonexistent/writable'], capture_output=True, timeout=30)
        self.assertEqual(result.returncode, 0)
        self.assertFalse(self.proof().exists(), 'an unwalkable writable mount must withhold the proof')

    def test_usage_refuses_without_launching(self):
        result = subprocess.run(self.command()[:-3] + ['relative/private', str(self.bundle)], capture_output=True, timeout=30)
        self.assertEqual(result.returncode, 2)
        self.assertEqual(self.calls(), [])


if __name__ == '__main__':
    unittest.main()
