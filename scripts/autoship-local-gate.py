#!/usr/bin/env python3
"""Local gate for the standalone Auto Ship engine (Ship-Systems/autoship).

The engine runs its configured test command on the uncommitted working tree
before it publishes a PR, and again before each CI repair. For Jarvis that
command is this script:

    python3 scripts/autoship-local-gate.py

It tests what the hosted `targeted` check would (scripts/ci-targeted.py):
the changed crates plus everything depending on them. There is no
rustfmt step, matching CI (main is not rustfmt-clean). For changes the
planner sends to the full suites, ci-targeted's `test` step is a no-op, so
this gate compiles the whole workspace instead: a change is never published
without being compiled. Changed Python tests under scripts/tests also run.

Changed paths are the working tree (tracked and untracked, honouring
.gitignore) against the merge base with origin/main, read through a private
index, so the engine's own index is left alone.
"""
import importlib.util, os, subprocess, sys, tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def _targeted():
    spec = importlib.util.spec_from_file_location('ci_targeted', ROOT / 'scripts/ci-targeted.py')
    module = importlib.util.module_from_spec(spec); spec.loader.exec_module(module)
    return module


def _git(root, *args, env=None):
    return subprocess.run(['git', '-C', str(root), *args], check=True, capture_output=True, text=True, env=env).stdout.strip()


def changed_paths(root):
    """Repo-relative paths that differ between the working tree and the
    merge base with origin/main (HEAD when origin/main is absent)."""
    try:
        base = _git(root, 'merge-base', 'HEAD', 'refs/remotes/origin/main')
    except subprocess.CalledProcessError:
        base = _git(root, 'rev-parse', 'HEAD')
    with tempfile.TemporaryDirectory() as tmp:
        env = {**os.environ, 'GIT_INDEX_FILE': str(Path(tmp) / 'index')}
        _git(root, 'read-tree', 'HEAD', env=env)
        _git(root, 'add', '-A', env=env)
        tree = _git(root, 'write-tree', env=env)
    out = _git(root, 'diff', '--name-only', '--no-renames', base, tree)
    return sorted(p for p in out.splitlines() if p)


def _run(argv, env):
    print('+ ' + ' '.join(argv), flush=True)
    return subprocess.run(argv, cwd=ROOT, env=env).returncode


def check(changed, crates, run=_run, exists=lambda p: (ROOT / p).exists()):
    """Run the gate for `changed` against workspace `crates`. Returns the
    exit status of the first failing command, or 0."""
    targeted = _targeted()
    plan = targeted.classify(changed, crates)
    if plan['mode'] == 'none':
        print('autoship-local-gate: no changes; nothing to test')
        return 0
    env = {**os.environ, **targeted.TEST_ENV}
    # No rustfmt step: main is not rustfmt-clean and CI does not enforce it.
    commands = []
    if plan['mode'] == 'targeted':
        commands += targeted.test_commands(plan['affected'])
    else:
        commands.append(['cargo', 'check', '--workspace', '--all-targets', '--locked'])
        # A deleted test file appears in `changed` too; only run ones present.
        commands += [['python3', p] for p in changed
                     if p.startswith('scripts/tests/') and p.endswith('_test.py') and exists(p)]
    print(f"autoship-local-gate: mode={plan['mode']} changed={len(changed)}", flush=True)
    for argv in commands:
        status = run(argv, env)
        if status:
            return status
    return 0


def main():
    changed = changed_paths(ROOT)
    crates = _targeted().workspace(ROOT) if changed else {}
    return check(changed, crates)


if __name__ == '__main__':
    sys.exit(main())
