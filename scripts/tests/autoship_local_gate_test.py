#!/usr/bin/env python3
"""scripts/autoship-local-gate.py: the test command the standalone Auto Ship
engine runs on its uncommitted working tree before it publishes a Jarvis PR.
It must test what the CI `targeted` check would, and never pass a change it
did not compile."""
import importlib.util, os, subprocess, tempfile, unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location('autoship_local_gate', ROOT / 'scripts/autoship-local-gate.py')
gate = importlib.util.module_from_spec(spec); spec.loader.exec_module(gate)

FIXTURE = {
    'core': {'dir': 'crates/core', 'deps': set(), 'reads': set()},
    'cli': {'dir': 'crates/cli', 'deps': {'core'}, 'reads': set()},
}


class Recorder:
    def __init__(self, fail_on=None):
        self.calls, self.fail_on = [], fail_on

    def __call__(self, argv, env):
        self.calls.append(argv)
        return 1 if self.fail_on and self.fail_on in ' '.join(argv) else 0


class Commands(unittest.TestCase):
    def test_crate_change_runs_the_targeted_tests_and_no_fmt_check(self):
        # main is not rustfmt-clean and no CI check enforces it: a fmt step
        # would fail every job on code the change never touched.
        run = Recorder()
        self.assertEqual(gate.check(['crates/core/src/lib.rs'], FIXTURE, run), 0)
        self.assertFalse([c for c in run.calls if c[:2] == ['cargo', 'fmt']], run.calls)
        tested = [c for c in run.calls if c[:2] == ['cargo', 'test']]
        self.assertTrue(tested, run.calls)
        self.assertIn('core', tested[0])
        self.assertIn('cli', tested[0])

    def test_full_mode_change_compiles_the_whole_workspace(self):
        # ci-targeted's own `test` is a no-op in full mode; the gate must not be.
        run = Recorder()
        self.assertEqual(gate.check(['crates/core/src/lib.rs', 'Cargo.toml'], FIXTURE, run), 0)
        self.assertIn(['cargo', 'check', '--workspace', '--all-targets', '--locked'], run.calls)

    def test_changed_python_script_tests_run_in_full_mode(self):
        run = Recorder()
        gate.check(['scripts/foo.py', 'scripts/tests/foo_test.py', 'scripts/tests/gone_test.py'], FIXTURE, run,
                   exists=lambda p: p != 'scripts/tests/gone_test.py')
        self.assertIn(['python3', 'scripts/tests/foo_test.py'], run.calls)
        self.assertNotIn(['python3', 'scripts/tests/gone_test.py'], run.calls, 'deleted test files are skipped')

    def test_no_change_runs_nothing_and_passes(self):
        run = Recorder()
        self.assertEqual(gate.check([], FIXTURE, run), 0)
        self.assertEqual(run.calls, [])

    def test_a_failing_command_fails_the_gate_and_stops(self):
        run = Recorder(fail_on='cargo test')
        self.assertNotEqual(gate.check(['crates/core/src/lib.rs'], FIXTURE, run), 0)
        self.assertEqual(len(run.calls), 1)


class WorkingTree(unittest.TestCase):
    def git(self, *args):
        return subprocess.run(['git', '-C', self.dir, *args], check=True, capture_output=True, text=True).stdout

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(); self.dir = self.tmp.name
        self.git('init', '-q', '-b', 'main')
        self.git('config', 'user.email', 't@example.invalid'); self.git('config', 'user.name', 't')
        Path(self.dir, 'crates/core/src').mkdir(parents=True)
        Path(self.dir, 'crates/core/src/lib.rs').write_text('fn a() {}\n')
        Path(self.dir, '.gitignore').write_text('target/\n')
        self.git('add', '-A'); self.git('commit', '-q', '-m', 'base')

    def tearDown(self):
        self.tmp.cleanup()

    def test_uncommitted_and_untracked_files_count_and_the_index_is_untouched(self):
        Path(self.dir, 'crates/core/src/lib.rs').write_text('fn a() { 1; }\n')
        Path(self.dir, 'crates/core/src/new.rs').write_text('fn b() {}\n')
        Path(self.dir, 'target').mkdir(); Path(self.dir, 'target/junk.rs').write_text('x')
        before = self.git('status', '--porcelain')
        changed = gate.changed_paths(Path(self.dir))
        self.assertEqual(changed, ['crates/core/src/lib.rs', 'crates/core/src/new.rs'])
        self.assertEqual(self.git('status', '--porcelain'), before, 'the engine commits later; leave its index alone')

    def test_committed_branch_changes_count_against_the_origin_main_merge_base(self):
        # A CI repair runs on the published PR branch: earlier PR commits count too.
        self.git('update-ref', 'refs/remotes/origin/main', 'HEAD')
        self.git('checkout', '-q', '-b', 'pr')
        Path(self.dir, 'crates/core/src/pr.rs').write_text('fn c() {}\n')
        self.git('add', '-A'); self.git('commit', '-q', '-m', 'pr')
        self.assertEqual(gate.changed_paths(Path(self.dir)), ['crates/core/src/pr.rs'])


if __name__ == '__main__':
    unittest.main()
