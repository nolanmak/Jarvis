#!/usr/bin/env python3
"""scripts/augmentagent-liveness.sh restarts only a wedged daemon."""
import os, pathlib, subprocess, tempfile, unittest

SCRIPT = pathlib.Path(__file__).resolve().parents[1] / 'augmentagent-liveness.sh'


class LivenessTests(unittest.TestCase):
    def run_check(self, *, active=True, up_for=3600, log_age=1200, has_log=True):
        with tempfile.TemporaryDirectory() as tmp:
            base = pathlib.Path(tmp)
            calls = base / 'calls'
            bin_dir = base / 'bin'; bin_dir.mkdir()
            uptime = 100000
            started_us = (uptime - up_for) * 1_000_000
            (bin_dir / 'systemctl').write_text(f'''#!/bin/sh
echo "$@" >> "{calls}"
case "$*" in
  *is-active*) {'exit 0' if active else 'exit 3'} ;;
  *ActiveEnterTimestampMonotonic*) echo {started_us} ;;
esac
''')
            (bin_dir / 'systemctl').chmod(0o755)
            proc = base / 'uptime'; proc.write_text(f'{uptime}.00 1.00\n')
            log = base / 'stderr.log'
            now = 2_000_000_000
            if has_log:
                log.write_text('x')
                os.utime(log, (now - log_age, now - log_age))
            script = SCRIPT.read_text().replace('/proc/uptime', str(proc))
            runner = base / 'liveness.sh'; runner.write_text(script); runner.chmod(0o755)
            env = dict(os.environ, PATH=f'{bin_dir}:{os.environ["PATH"]}',
                       AUGMENTAGENT_LIVENESS_LOG=str(log), AUGMENTAGENT_LIVENESS_NOW=str(now))
            done = subprocess.run(['bash', str(runner)], env=env, capture_output=True, text=True)
            self.assertEqual(done.returncode, 0, done.stderr)
            return calls.read_text() if calls.exists() else ''

    def test_restarts_an_active_daemon_whose_log_went_silent(self):
        self.assertIn('restart augmentagent.service', self.run_check())

    def test_leaves_a_daemon_that_is_still_logging(self):
        self.assertNotIn('restart', self.run_check(log_age=60))

    def test_leaves_a_daemon_that_only_just_started(self):
        self.assertNotIn('restart', self.run_check(up_for=120))

    def test_leaves_a_stopped_daemon_alone(self):
        self.assertNotIn('restart', self.run_check(active=False))

    def test_missing_log_is_not_a_reason_to_restart(self):
        self.assertNotIn('restart', self.run_check(has_log=False))


if __name__ == '__main__':
    unittest.main()
