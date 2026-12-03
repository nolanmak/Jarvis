#!/usr/bin/env python3
"""Controller-owned GitHub Actions evidence reader. Never executes repository code.
The controller supplies its embedded CI inventory; candidates cannot choose jobs.
Unknown, incomplete, changed-policy, or stale evidence holds instead of passing.
"""
import base64
import hashlib
import itertools
import json
import os
import re
import subprocess
import sys


def match_path(path, pattern):
    expression = re.escape(pattern).replace(r'\*\*/', '(?:.*/)?').replace(r'\*\*', '.*').replace(r'\*', '[^/]*').replace(r'\?', '[^/]')
    return re.fullmatch(expression, path) is not None


def applicable(trigger, changed):
    trigger = trigger or {}
    if not changed:
        return True
    if 'paths' in trigger:
        for path in changed:
            matched = False
            for pattern in trigger['paths']:
                if match_path(path, pattern.lstrip('!')):
                    matched = not pattern.startswith('!')
            if matched:
                return True
        return False
    return any(not any(match_path(path, p) for p in trigger.get('paths-ignore', [])) for path in changed)


def resolve(value, matrix):
    def replace(match):
        key = match.group(1).strip()
        if not key.startswith('matrix.') or key[7:] not in matrix:
            raise ValueError('unsupported hosted CI expression')
        return str(matrix[key[7:]])
    return re.sub(r'\$\{\{(.*?)\}\}', replace, value)


def on_main(github, prefix, head, cache, repository):
    """`head` is main's tip or a first-parent ancestor of it. Auto-ship reads
    a recent main commit's CI while the tip's own run is still pending; a
    diverged or unrelated commit is never main evidence. The tip is read
    fresh every time; ancestry between two exact commits cannot change, so
    a confirmed one is not compared again."""
    branch = github.api(f'{prefix}/branches/main')['commit']['sha']
    if branch == head:
        return True
    key = cache.key('onmain', repository, head, branch) if cache.key('onmain', repository, branch) else None
    if cache.get(key) is True:
        return True
    compared = github.api(f'{prefix}/compare/{head}...{branch}')
    if compared.get('status') == 'ahead' and compared.get('behind_by') == 0:
        cache.put(key, True)
        return True
    return False


def expected_jobs(contract, changed, event):
    result = {}
    for path, workflow in contract['workflows'].items():
        if workflow['role'] != 'validation' or event not in workflow['events']:
            continue
        if not applicable(workflow['events'][event], changed):
            continue
        names = set()
        for key, job in workflow['jobs'].items():
            matrix = job.get('strategy', {}).get('matrix', {})
            if matrix.get('include'):
                raise ValueError('unsupported hosted CI matrix include')
            keys = [k for k in matrix if k != 'exclude']
            rows = [dict(zip(keys, v)) for v in itertools.product(*(matrix[k] for k in keys))] if keys else [{}]
            for row in rows:
                if any(all(row.get(k) == v for k, v in exc.items()) for exc in matrix.get('exclude', [])):
                    continue
                runner = resolve(job['runs-on'], row)
                if runner.startswith('macos-'):
                    continue
                # macOS jobs are not evaluated, so only a Linux job's
                # condition could make an expected job never run.
                if job.get('if'):
                    raise ValueError('unsupported hosted CI job condition')
                if not re.fullmatch(r'ubuntu-(latest|[0-9]+\.[0-9]+)(-arm)?', runner):
                    raise ValueError('unsupported hosted CI runner')
                name = resolve(job.get('name', key), row)
                if row and 'name' not in job:
                    name += ' (' + ', '.join(str(row[k]) for k in keys) + ')'
                if name in names:
                    raise ValueError('ambiguous hosted CI job name')
                names.add(name)
        if names:
            result[path] = names
    return result


def job_verdict(expected, jobs):
    latest = {}
    for job in jobs:
        name = job['name']
        if name not in latest or job['id'] > latest[name]['id']:
            latest[name] = job
    failures = []
    pending = False
    for name in sorted(expected):
        job = latest.get(name)
        if job is None or job['status'] != 'completed':
            pending = True
        elif job['conclusion'] in ('failure', 'timed_out', 'startup_failure'):
            failures.append({'name': name, 'job': job['id'], 'url': job.get('html_url', '')})
        elif job['conclusion'] != 'success':
            pending = True
    return ('failed' if failures else 'pending' if pending else 'passed'), failures


def same_repository(name, repository, aliases=()):
    # `aliases` are operator-configured names for the same repository (a
    # transfer or rename); the controller passes them from its alias policy.
    name = str(name).casefold()
    return name == repository.casefold() or name in {a.casefold() for a in aliases}


def run_matches(run, repository, head, event, path, aliases=()):
    return (isinstance(run.get('id'), int) and run.get('head_sha') == head
            and run.get('event') == event and run.get('path') == path
            and same_repository(run.get('repository', {}).get('full_name', ''), repository, aliases))


RATE_LIMITED = 'GitHub rate limit exceeded; hosted CI evidence deferred'


def rate_limited(stderr):
    text = (stderr or '').casefold()
    return 'rate limit' in text or 'secondary rate' in text


class Cache:
    """Controller-held answers to reads that cannot change: file bytes at a
    commit SHA or as a git blob, a PR's changed paths at an exact head/base pair, the jobs of
    a completed run attempt, and that one exact commit is on main below
    another. The controller passes prior answers in and
    keeps `updates`; mutable state (PR identity, run inventory, required
    branch checks) is always read fresh. Policy hashes are still compared on
    every observation, so a cached read never certifies anything by itself."""
    def __init__(self, known=None):
        self.known = dict(known or {})
        self.updates = {}

    @staticmethod
    def key(kind, repository, ref, *rest):
        if not re.fullmatch(r'[a-f0-9]{40}|[a-f0-9]{64}', str(ref)):
            return None
        return ':'.join([kind, repository.casefold(), str(ref), *map(str, rest)])

    def get(self, key):
        return self.known.get(key) if key else None

    def put(self, key, value):
        if key:
            self.known[key] = value
            self.updates[key] = value


class GitHub:
    def __init__(self, binary):
        self.binary = binary
        # Every request made, reported so the controller can budget them.
        self.calls = 0

    def api(self, endpoint):
        self.calls += 1
        done = subprocess.run([self.binary, 'api', endpoint], capture_output=True, text=True, timeout=30)
        if done.returncode:
            # A spent quota is not evidence about the PR: the caller defers.
            if rate_limited(done.stderr):
                raise ValueError(RATE_LIMITED)
            raise ValueError('GitHub evidence unavailable')
        return json.loads(done.stdout)

    def pages(self, endpoint, key=None):
        rows = []
        total = None
        for page in range(1, 101):
            data = self.api(endpoint + ('&' if '?' in endpoint else '?') + f'per_page=100&page={page}')
            batch = data[key] if key else data
            if not isinstance(batch, list):
                raise ValueError('invalid GitHub page')
            rows.extend(batch)
            if key == 'workflow_runs':
                # Filtered Actions searches expose at most 1,000 runs. A
                # partial inventory cannot establish the newest run per policy.
                observed = data.get('total_count')
                if type(observed) is not int or not 0 <= observed <= 1000:
                    raise ValueError('workflow run inventory exceeds bounded search')
                if total is not None and total != observed:
                    raise ValueError('workflow run inventory changed during pagination')
                total = observed
                ids = [row.get('id') for row in rows]
                if (any(type(i) is not int or i <= 0 for i in ids)
                        or len(set(ids)) != len(ids) or len(rows) > total):
                    raise ValueError('workflow run inventory inconsistent')
                if len(rows) == total:
                    return rows
                if len(batch) < 100:
                    raise ValueError('workflow run inventory incomplete')
            elif len(batch) < 100:
                return rows
        raise ValueError('GitHub evidence pagination incomplete')


def policy_blobs(github, cache, prefix, repository, ref, paths):
    """Git blob ids of the policy files at one commit, from a single tree
    listing. Open PR heads and bases nearly all carry the same policy files,
    so a blob's digest is read once instead of once per commit. An unusable
    listing returns nothing and each file is read at the commit as before."""
    key = cache.key('policytree', repository, ref)
    blobs = cache.get(key)
    if isinstance(blobs, dict):
        return blobs
    try:
        tree = github.api(f'{prefix}/git/trees/{ref}?recursive=1')
    except ValueError as error:
        if str(error) == RATE_LIMITED:
            raise
        return {}
    if not isinstance(tree, dict) or tree.get('truncated') or not isinstance(tree.get('tree'), list):
        return {}
    blobs = {entry['path']: entry['sha'] for entry in tree['tree']
             if isinstance(entry, dict) and entry.get('type') == 'blob' and entry.get('path') in paths
             and re.fullmatch(r'[a-f0-9]{40}|[a-f0-9]{64}', str(entry.get('sha')))}
    cache.put(key, blobs)
    return blobs


class LocalGit:
    """Policy file bytes at an exact commit from the controller's own
    checkout, the way the publication preflight reads them. Git objects are
    content addressed, so these are the bytes GitHub would serve, at no API
    cost. A commit missing locally gets one quiet `git fetch` (git transport,
    not the REST quota); still missing, the caller reads through the API.
    Only object reads run: no hooks, filters or repository code."""
    def __init__(self, root):
        self.root = root if isinstance(root, str) and os.path.isabs(root) else None
        self.fetched = set()

    def git(self, args, data=None, timeout=30):
        # The ceiling keeps git from adopting a repository above the root.
        env = dict(os.environ, GIT_TERMINAL_PROMPT='0', GIT_OPTIONAL_LOCKS='0',
                   GIT_CEILING_DIRECTORIES=os.path.dirname(self.root.rstrip('/')))
        return subprocess.run(['git', '-C', self.root, *args], input=data, capture_output=True,
                              timeout=timeout, env=env)

    def has(self, ref):
        return self.git(['cat-file', '-e', f'{ref}^{{commit}}']).returncode == 0

    def files(self, ref, paths):
        """Bytes of each path at `ref`, or None when this checkout cannot
        answer for every path; the caller then reads through the API, which
        refuses a missing file exactly as before."""
        if not self.root or not re.fullmatch(r'[a-f0-9]{40}|[a-f0-9]{64}', str(ref)):
            return None
        paths = sorted(paths)
        try:
            if not self.has(ref):
                if ref in self.fetched:
                    return None
                self.fetched.add(ref)
                self.git(['fetch', '--quiet', '--no-tags', '--no-write-fetch-head', 'origin', ref], timeout=60)
                if not self.has(ref):
                    return None
            done = self.git(['cat-file', '--batch'], ''.join(f'{ref}:{p}\n' for p in paths).encode())
        except (OSError, subprocess.TimeoutExpired):
            return None
        if done.returncode:
            return None
        out, at, found = done.stdout, 0, {}
        for path in paths:
            end = out.find(b'\n', at)
            if end < 0:
                return None
            header = out[at:end].split(b' ')
            at = end + 1
            if len(header) != 3 or header[1] != b'blob' or not header[2].isdigit():
                return None
            size = int(header[2])
            if len(out) < at + size + 1:
                return None
            found[path] = out[at:at + size]
            at += size + 1
        return found


def evaluate(request, github, cache=None):
    cache = cache if cache is not None else Cache()
    repository = request['repository']
    aliases = tuple(a for a in request.get('aliases', []) if isinstance(a, str))
    # Requests go to the name GitHub serves now; cache keys keep the
    # controller's canonical name, which survives a transfer or rename.
    api_repository = request.get('api_repository') or repository
    if not all(isinstance(name, str) and re.fullmatch(r'[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+', name)
               for name in (repository, api_repository)) or not same_repository(api_repository, repository, aliases):
        raise ValueError('invalid repository')
    prefix = f'repos/{api_repository}'
    pr = request.get('pr')
    pull = github.api(f'{prefix}/pulls/{pr}') if pr else None
    event = 'pull_request' if pull else 'push'
    head = pull['head']['sha'] if pull else request['head']
    if not re.fullmatch(r'[a-f0-9]{40}|[a-f0-9]{64}', head):
        raise ValueError('invalid source head')
    if pull and (pull['base']['ref'] != 'main' or pull['state'] != 'open' or not same_repository(pull['base']['repo']['full_name'], repository, aliases)):
        raise ValueError('PR source identity unavailable')
    # Inside the controller's backoff an unfinished verdict stands for the
    # exact head and base it was read at; a green one is never reused.
    held = request.get('held')
    if (pull and isinstance(held, dict) and held.get('head') == head and held.get('base') == pull['base']['sha']
            and isinstance(held.get('result'), dict) and held['result'].get('head') == head
            and held['result'].get('state') in ('pending', 'failed')):
        return {**held['result'], 'reused': True}
    changed = []
    if pull:
        key = cache.key('files', repository, head, pr, pull['base']['sha'])
        changed = cache.get(key)
        if not isinstance(changed, list):
            files = github.pages(f'{prefix}/pulls/{pr}/files')
            if len(files) != pull['changed_files'] or len(files) >= 3000:
                raise ValueError('PR changed paths incomplete')
            changed = [f['filename'] for f in files]
            changed.extend(f['previous_filename'] for f in files if 'previous_filename' in f)
            cache.put(key, changed)
    else:
        if not on_main(github, prefix, head, cache, repository):
            raise ValueError('main source moved')
    if not pull:
        # The commit API exposes the diff to the first parent, including the
        # complete PR diff for the protected merge commits used by autoship.
        key = cache.key('commitfiles', repository, head)
        changed = cache.get(key)
        if not isinstance(changed, list):
            files = github.pages(f'{prefix}/commits/{head}', 'files')
            if len(files) >= 3000:
                raise ValueError('main changed paths incomplete')
            changed = [f['filename'] for f in files]
            changed.extend(f['previous_filename'] for f in files if 'previous_filename' in f)
            cache.put(key, changed)
    contract = request['contract']
    # Bind the actual executed workflow and helper bytes to controller policy.
    # Changes to CI policy wait for a reviewed controller rollout, rather than
    # allowing model-written checks to certify themselves.
    policy = dict(request['policy_files'])
    for path, workflow in contract['workflows'].items():
        if workflow['role'] == 'validation':
            policy[path] = workflow['sha256']
    # The merge tree runs on PRs, so check both parents for policy changes.
    refs = {head}
    if pull:
        refs.add(pull['base']['sha'])
    local = LocalGit(request.get('git_dir'))
    for ref in sorted(refs):
        blobs = None
        files = local.files(ref, policy)
        for path, expected in policy.items():
            if files is not None:
                if hashlib.sha256(files[path]).hexdigest() != expected:
                    raise ValueError('CI policy changed; reviewed controller rollout required')
                continue
            key = cache.key('contents', repository, ref, path)
            digest = cache.get(key)
            if not isinstance(digest, str):
                if blobs is None:
                    blobs = policy_blobs(github, cache, prefix, repository, ref, policy)
                blob = blobs.get(path)
                blob_key = cache.key('blob', repository, blob) if blob else None
                digest = cache.get(blob_key)
            if not isinstance(digest, str):
                content = github.api(f'{prefix}/contents/{path}?ref={ref}')
                if content.get('encoding') != 'base64' or content.get('type') != 'file':
                    raise ValueError('CI policy source unavailable')
                digest = hashlib.sha256(base64.b64decode(content['content'])).hexdigest()
                # The digest belongs to the blob only when GitHub served
                # exactly the blob the tree named.
                cache.put(blob_key if blob_key and content.get('sha') == blob else key, digest)
            if digest != expected:
                raise ValueError('CI policy changed; reviewed controller rollout required')
    expected = expected_jobs(contract, changed, event)
    # These two always run and cannot disappear with path filters.
    if not {'privacy', 'node-release'}.issubset(set().union(*expected.values()) if expected else set()):
        raise ValueError('mandatory release checks missing from controller policy')
    failures = []
    pending = False
    receipts = []
    inventory = expected if pull else expected_jobs(contract, [], event)
    # One fresh, complete inventory serves every workflow in this observation.
    # Results are never persisted or reused as a passing merge receipt.
    all_runs = github.pages(f'{prefix}/actions/runs?head_sha={head}&event={event}', 'workflow_runs')
    for path, names in sorted(inventory.items()):
        runs = [r for r in all_runs if run_matches(r, repository, head, event, path, aliases)
                and (not pull or any(p.get('number') == pr for p in r.get('pull_requests', [])))
                and (pull or r.get('head_branch') == 'main')]
        if not runs:
            # Path-filtered push workflows may legitimately have no run. Every
            # actual run is still checked, including multi-commit pushes whose
            # earlier changes are outside the last commit's diff.
            pending |= path in expected
            continue
        run = max(runs, key=lambda r: r['id'])
        # filter=latest includes the newest incarnation of each job.
        # A completed attempt's jobs are final; a re-run is a new attempt.
        key = cache.key('jobs', repository, head, run['id'], run.get('run_attempt'))
        jobs = cache.get(key)
        if not isinstance(jobs, list):
            jobs = github.pages(f"{prefix}/actions/runs/{run['id']}/jobs?filter=latest", 'jobs')
            if run.get('status') == 'completed' and jobs and all(j.get('status') == 'completed' for j in jobs):
                cache.put(key, [{k: j.get(k) for k in ('id', 'name', 'status', 'conclusion', 'html_url',
                                                       'run_id', 'head_sha', 'run_attempt')} for j in jobs])
        if any(j.get('run_id') != run['id'] or j.get('head_sha') != head
               or not isinstance(j.get('run_attempt'), int)
               or not 1 <= j['run_attempt'] <= run['run_attempt'] for j in jobs):
            raise ValueError('job/run identity mismatch')
        # Workflow status can remain "queued" solely because macOS has no
        # runner. Use actual jobs, while refusing a newly queued attempt that
        # still exposes only the previous attempt's green job records.
        if not any(j['run_attempt'] == run['run_attempt'] for j in jobs):
            pending = True
            continue
        state, failed = job_verdict(names, jobs)
        failures.extend(failed)
        pending |= state == 'pending'
        receipts.append({'workflow': path, 'run': run['id'], 'attempt': run['run_attempt'], 'jobs': sorted(names), 'state': state})
    # Additional branch-protection contexts (including explicitly required macOS)
    # remain mandatory. gh resolves both rulesets and legacy branch protection.
    if pull:
        github.calls = getattr(github, 'calls', 0) + 1
        done = subprocess.run([github.binary, 'pr', 'checks', str(pr), '--repo', api_repository,
                               '--required', '--json', 'name,state'], capture_output=True, text=True, timeout=30)
        if done.returncode not in (0, 1, 8) or (done.returncode and rate_limited(done.stderr)):
            raise ValueError(RATE_LIMITED if rate_limited(done.stderr) else 'required branch checks unavailable')
        checks = json.loads(done.stdout)
        if not checks:
            raise ValueError('required branch checks unavailable')
        pending |= any(c['state'] != 'SUCCESS' for c in checks)
        current = github.api(f'{prefix}/pulls/{pr}')
        if current['head']['sha'] != head or current['base']['sha'] != pull['base']['sha'] or current['state'] != 'open':
            raise ValueError('PR moved during CI observation')
    elif not on_main(github, prefix, head, cache, repository):
        raise ValueError('main moved during CI observation')
    # `active`: a run of this commit is unfinished, so the verdict can change
    # without a new run. The controller re-reads an older commit only then.
    return {'state': 'failed' if failures else 'pending' if pending else 'passed',
            'head': head, 'base': pull['base']['sha'] if pull else '', 'failures': failures, 'receipts': receipts,
            'active': any(r.get('status') != 'completed' for r in all_runs)}


def main():
    cache = Cache()
    github = None
    try:
        request = json.load(sys.stdin)
        cache = Cache(request.get('cache') if isinstance(request.get('cache'), dict) else {})
        github = GitHub(request['gh'])
        result = evaluate(request, github, cache)
    except (ValueError, KeyError, TypeError, OSError, subprocess.TimeoutExpired) as error:
        result = {'state': 'unknown', 'reason': str(error)}
    # Immutable reads made before a deferral still save the next observation.
    result['cache_updates'] = cache.updates
    result['calls'] = getattr(github, 'calls', 0)
    print(json.dumps(result, separators=(',', ':')))


if __name__ == '__main__':
    main()
