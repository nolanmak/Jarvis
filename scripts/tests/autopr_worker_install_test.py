"""Render units in an isolated home; never touches the host service manager."""
import os
import plistlib
import json
import hashlib
import shlex
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]

ROLE_FIXTURE_SYSTEMCTL='''#!/usr/bin/env python3
import os,sys
with open(os.environ['CALLS'],'a') as f:f.write(' '.join(sys.argv[1:])+'\\n')
if 'show' in sys.argv:
 key=sys.argv[sys.argv.index('-p')+1]
 print({'Environment':'PATH=/usr/bin SYNTHETIC=fixture','EnvironmentFiles':'/fixture/config (ignore_errors=yes)',
 'ExecStart':'{ argv[]=/fixture/bin serve --dry-run false ; }'}.get(key,''))
'''

class InstallTests(unittest.TestCase):
    # #3037 — ${XDG_CONFIG_HOME}/augmentagent/autopr-host-role selects what
    # this host runs. Absent means combined, today's single-host install.
    def role_fixture(self,base,role=None):
        repo=base/'repo';(repo/'scripts/systemd').mkdir(parents=True);(repo/'scripts/lib').mkdir()
        for name in ('ensure-autopr-worker.sh','secure-release-executables.py','systemd/augmentagent-autopr.service',
                     'systemd/augmentagent-liveness.service','systemd/augmentagent-liveness.timer','lib/autoship-pin.sh','lib/autopr-host-role.sh'):
            shutil.copy(ROOT/'scripts'/name,repo/'scripts'/name)
        release=repo/'target/release';release.mkdir(parents=True)
        for name in ('augmentagent','augmentagent-mcp-memory'):
            (release/name).write_text('#!/bin/sh\nexit 0\n');(release/name).chmod(0o755)
        tools=base/'bin';tools.mkdir()
        (tools/'systemctl').write_text(ROLE_FIXTURE_SYSTEMCTL);(tools/'systemctl').chmod(0o700)
        (tools/'uname').write_text('#!/bin/sh\necho Linux\n');(tools/'uname').chmod(0o700)
        config=base/'config'
        if role is not None:
            (config/'augmentagent').mkdir(parents=True);(config/'augmentagent/autopr-host-role').write_text(role)
        env=dict(os.environ,PATH=str(tools)+os.pathsep+os.environ['PATH'],XDG_CONFIG_HOME=str(config),
                 XDG_STATE_HOME=str(base/'state'),CALLS=str(base/'calls'),AUGMENTAGENT_AUTOSHIP_PIN_ROOT=str(base/'pinned'))
        for key in ('AUGMENTAGENT_AUTOSHIP_PIN','AUGMENTAGENT_AUTOSTART_DRY_RUN','AUGMENTAGENT_NATIVE_VM_POLICY'):env.pop(key,None)
        return repo,env,config/'systemd/user'
    def ensure(self,repo,env):
        return subprocess.run(['bash',str(repo/'scripts/ensure-autopr-worker.sh')],env=env,capture_output=True,text=True)
    def installed(self,base,units):
        files={str(p.relative_to(units)):p.read_text() for p in sorted(units.rglob('*')) if p.is_file()} if units.exists() else {}
        calls=(base/'calls').read_text() if (base/'calls').exists() else ''
        return files,calls

    def test_absent_role_installs_exactly_as_before(self):
        results=[]
        for role in (None,'combined\n','  combined  \n'):
            with self.subTest(role=role),tempfile.TemporaryDirectory() as temporary:
                base=Path(temporary);repo,env,units=self.role_fixture(base,role)
                result=self.ensure(repo,env)
                self.assertEqual(result.returncode,0,result.stderr)
                files,calls=self.installed(base,units)
                self.assertIn('Wants=augmentagent-autopr.service',files['augmentagent.service.d/autoship-worker.conf'])
                self.assertIn('augmentagent-autopr.service',files)
                self.assertIn('enable augmentagent-autopr.service',calls)
                self.assertNotIn('disable',calls)
                self.assertNotIn('hosted remotely',result.stdout+result.stderr)
                results.append(({k:v.replace(str(base),'BASE') for k,v in files.items()},calls.replace(str(base),'BASE'),result.stdout.replace(str(base),'BASE'),result.stderr.replace(str(base),'BASE')))
        # combined (however padded) renders byte-for-byte what an absent file does; worker-only is #3042's.
        self.assertEqual(results[1],results[0]);self.assertEqual(results[2],results[0])

    def test_daemon_only_role_removes_wants_and_disables_worker(self):
        with tempfile.TemporaryDirectory() as temporary:
            base=Path(temporary);repo,env,units=self.role_fixture(base)
            self.assertEqual(self.ensure(repo,env).returncode,0)
            worker_before=(units/'augmentagent-autopr.service').read_text()
            role=base/'config/augmentagent/autopr-host-role';role.parent.mkdir(parents=True,exist_ok=True)
            role.write_text('daemon-only\n');(base/'calls').unlink()
            result=self.ensure(repo,env)
            self.assertEqual(result.returncode,0,result.stderr)
            self.assertIn('auto-ship worker hosted remotely (daemon-only)',result.stdout)
            dropin=(units/'augmentagent.service.d/autoship-worker.conf').read_text()
            self.assertTrue(dropin.startswith('# Managed by ensure-autopr-worker.sh'))
            self.assertNotIn('Wants=',dropin)
            self.assertIn('Slice=augmentagent-runtime.slice',dropin)
            self.assertIn('EnvironmentFile=-',dropin)
            calls=(base/'calls').read_text()
            self.assertIn('--user disable --now augmentagent-autopr.service',calls)
            self.assertNotIn('enable augmentagent-autopr.service',calls)
            self.assertNotIn(' start',calls)
            self.assertEqual((units/'augmentagent-autopr.service').read_text(),worker_before,'the worker unit is not rewritten')
        # A daemon-only host never renders a worker unit at all.
        with tempfile.TemporaryDirectory() as fresh:
            base=Path(fresh);repo,env,units=self.role_fixture(base,'daemon-only')
            result=self.ensure(repo,env)
            self.assertEqual(result.returncode,0,result.stderr)
            self.assertFalse((units/'augmentagent-autopr.service').exists())
            self.assertNotIn('Wants=',(units/'augmentagent.service.d/autoship-worker.conf').read_text())
            self.assertNotIn('enable augmentagent-autopr.service',(base/'calls').read_text())

    def test_invalid_role_changes_no_unit(self):
        with tempfile.TemporaryDirectory() as temporary:
            base=Path(temporary);repo,env,units=self.role_fixture(base)
            self.assertEqual(self.ensure(repo,env).returncode,0)
            role=base/'config/augmentagent/autopr-host-role';role.parent.mkdir(parents=True,exist_ok=True)
            target=base/'elsewhere';target.write_text('daemon-only\n')
            cases={'empty':'','whitespace':' \n','other word':'worker\n','two words':'daemon-only combined\n',
                   'inner space':'daemon -only\n','oversized':'combined'+' '*64,'symlink':None,'directory':None}
            for name,content in cases.items():
                with self.subTest(case=name):
                    if role.is_dir() and not role.is_symlink():role.rmdir()
                    else:role.unlink(missing_ok=True)
                    if name=='symlink':role.symlink_to(target)
                    elif name=='directory':role.mkdir()
                    else:role.write_text(content)
                    before=self.installed(base,units)[0]
                    (base/'calls').unlink(missing_ok=True)
                    result=self.ensure(repo,env)
                    self.assertEqual(result.returncode,1,result.stderr)
                    self.assertIn('autopr-host-role-invalid',result.stderr)
                    self.assertEqual(self.installed(base,units)[0],before)
                    self.assertFalse((base/'calls').exists(),'an invalid role must not reach the service manager')

    def test_preserves_configuration_and_orders_first_migration(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            repo = base / 'repo fixture'
            (repo / 'scripts/systemd').mkdir(parents=True)
            (repo / 'scripts/lib').mkdir()
            for name in ('ensure-autopr-worker.sh','secure-release-executables.py', 'systemd/augmentagent-autopr.service','systemd/augmentagent-liveness.service','systemd/augmentagent-liveness.timer','lib/autopr-host-role.sh'):
                shutil.copy(ROOT / 'scripts' / name, repo / 'scripts' / name)
            runner=repo/'scripts/run-rs.sh'
            runner.write_text('#!/bin/sh\nexit 0\n');runner.chmod(0o700)
            release=repo/'target/release';release.mkdir(parents=True)
            artifacts=[release/name for name in ('augmentagent','augmentagent-mcp-memory')]
            for artifact in artifacts:
                artifact.write_text('#!/bin/sh\nexit 0\n');artifact.chmod(0o775)
            # Cargo's public artifact and deps entry share the executable inode.
            os.link(artifacts[0],release/'cargo-deps-link')
            binary = base / 'bin'; binary.mkdir()
            stub = binary / 'systemctl'
            stub.write_text('''#!/usr/bin/env python3
import os,sys
if os.environ.get('FAIL_MANAGER') in sys.argv:sys.exit(1)
with open(os.environ['CALLS'],'a') as f:f.write(' '.join(sys.argv[1:])+'\\n')
if 'show' in sys.argv:
 key=sys.argv[sys.argv.index('-p')+1]
 print({'Environment':'PATH=/usr/bin RUST_LOG=warn SYNTHETIC=fixture',
 'EnvironmentFiles':os.environ.get('FIXTURE_ENVIRONMENT_FILES','/fixture/config (ignore_errors=yes) /fixture/required config% (ignore_errors=no) /fixture/pattern*.env (ignore_errors=yes)'),
 'ExecStart':'{ argv[]=/fixture/bin serve --dry-run false ; }',
 'MemoryHigh':'8589934592','MemoryMax':'10737418240',
 'TasksMax':'2048','LimitNOFILE':'4096','CPUQuotaPerSecUSec':'4s',
 'Delegate':'yes','DelegateSubgroup':'daemon'}.get(key,''))
''')
            stub.chmod(0o700)
            # Render the Linux units on any host OS; macOS has its own test.
            (binary/'uname').write_text('#!/bin/sh\necho Linux\n');(binary/'uname').chmod(0o700)
            env = dict(os.environ, PATH=str(binary)+os.pathsep+os.environ['PATH'],
                       XDG_CONFIG_HOME=str(base/'config fixture%[prod]*?\\folder'), XDG_STATE_HOME=str(base/'state'),
                       CALLS=str(base/'calls'))
            command = ['bash', str(repo/'scripts/ensure-autopr-worker.sh')]
            subprocess.run(command, env=env, check=True)
            self.assertEqual([p.stat().st_mode & 0o777 for p in artifacts],[0o755,0o755],
                'normal worker installation must make cached Cargo executables pass deployment trust checks')
            self.assertEqual((release/'cargo-deps-link').stat().st_mode & 0o777,0o755)
            units = base/'config fixture%[prod]*?\\folder/systemd/user'
            worker = (units/'augmentagent-autopr.service').read_text()
            # Upgrade exits (75) overlapping the daemon restart must not trip
            # systemd's default 5-starts-in-10s limit and leave the worker dead.
            unit_section=worker.split('[Service]')[0]
            self.assertIn('StartLimitIntervalSec=60',unit_section)
            self.assertIn('StartLimitBurst=10',unit_section)
            self.assertIn('--dry-run false', worker)
            self.assertIn('Environment="SYNTHETIC=fixture"', worker)
            self.assertIn('EnvironmentFile=-/fixture/config', worker)
            self.assertIn('EnvironmentFile=/fixture/required config%%',worker)
            self.assertIn('EnvironmentFile=-/fixture/pattern*.env',worker)
            self.assertLess(worker.index('EnvironmentFile=-/fixture/config'),
                            worker.index('EnvironmentFile=/fixture/required config%%'))
            self.assertIn('After=network-online.target augmentagent.service', worker)
            self.assertNotIn('PartOf=', worker)
            self.assertNotIn('BindsTo=', worker)
            self.assertIn('MemoryMax=10737418240', (units/'augmentagent-runtime.slice').read_text())
            self.assertIn('Slice=augmentagent-runtime.slice',worker)
            self.assertIn('DelegateSubgroup=daemon',worker)
            self.assertIn('Delegate=cpu memory pids',worker)
            # The slice keeps the whole budget; the worker sits 3G below it so the
            # daemon keeps headroom when builds fill the slice (2026-11-30 freeze).
            self.assertIn('MemoryMax=7516192768',worker)
            self.assertIn('MemoryHigh=5368709120',worker)
            self.assertIn('MemoryHigh=8589934592',(units/'augmentagent-runtime.slice').read_text())
            liveness=(units/'augmentagent-liveness.service').read_text()
            self.assertIn('scripts/augmentagent-liveness.sh',liveness)
            self.assertNotIn('@REPO_ROOT@',liveness)
            self.assertIn('OnUnitActiveSec=5min',(units/'augmentagent-liveness.timer').read_text())
            self.assertIn('enable augmentagent-liveness.timer',(base/'calls').read_text())
            self.assertIn('CPUQuota=400%',worker)
            self.assertIn('CPUQuota=400%',(units/'augmentagent-runtime.slice').read_text())
            dropin = units/'augmentagent.service.d/autoship-worker.conf'
            # #2275: the daemon never hosts auto-ship, so the drop-in no
            # longer selects a mode with the deprecated flag.
            self.assertNotIn('AUGMENTAGENT_AUTOPR_EXTERNAL',dropin.read_text())
            self.assertNotIn('ExecStart=',dropin.read_text())
            before = (units/'augmentagent-autopr.service').stat().st_mtime_ns
            subprocess.run(command, env=env, check=True)
            self.assertEqual(before,(units/'augmentagent-autopr.service').stat().st_mtime_ns)
            self.assertNotIn('start ',(base/'calls').read_text())
            self.assertNotIn('--now',(base/'calls').read_text())
            if shutil.which('systemd-analyze'):
                # Offline parser validation; this neither reloads nor starts
                # any host unit. Supply the daemon dependency as a fixture.
                (units/'augmentagent.service').write_text('[Service]\nExecStart=/usr/bin/true\n')
                verify=subprocess.run(['systemd-analyze','--user','verify',str(units/'augmentagent-autopr.service')],
                    env=dict(env,SYSTEMD_UNIT_PATH=str(units)+':'),capture_output=True,text=True)
                self.assertEqual(verify.returncode,0,verify.stderr)
                self.assertNotIn('EnvironmentFile= path is not absolute',verify.stderr,
                    'systemd must accept every generated environment file path')
            # Explicit install dry-run wins; configuration cannot silently
            # enable write actions when reinstalling a dry-run daemon.
            subprocess.run(command, env=dict(env,AUGMENTAGENT_AUTOSTART_DRY_RUN='true'),check=True)
            self.assertIn('--dry-run true',(units/'augmentagent-autopr.service').read_text())
            # Explicit policy selection persists independently of installer env,
            # and both service processes receive the same final environment file.
            policy=base/'private profile.json'
            policy.write_text(json.dumps({'version':1,'providers':{'claude':{'refresh_auth':False},'codex':{'refresh_auth':False}}}))
            policy.chmod(0o600)
            original=hashlib.sha256(policy.read_bytes()).hexdigest()
            subprocess.run(command,env=dict(env,AUGMENTAGENT_NATIVE_VM_POLICY=str(policy)),check=True)
            selection=base/'config fixture%[prod]*?\\folder/augmentagent/autoship-native.env'
            self.assertTrue(selection.exists(),'explicit native profile selection must persist')
            self.assertEqual(shlex.split(selection.read_text().splitlines()[-1]),['AUGMENTAGENT_NATIVE_VM_POLICY='+str(policy)])
            self.assertEqual(selection.stat().st_mode & 0o777,0o600)
            import ctypes
            pattern=next(line.removeprefix('EnvironmentFile=-') for line in (units/'augmentagent-autopr.service').read_text().splitlines() if line.startswith('EnvironmentFile=-') and 'autoship-native.env' in line).replace('%%','%')
            fnmatch=ctypes.CDLL(None).fnmatch
            fnmatch.argtypes=[ctypes.c_char_p,ctypes.c_char_p,ctypes.c_int]
            self.assertEqual(fnmatch(os.fsencode(pattern),os.fsencode(selection),0),0,
                             'shared policy path must glob-match its literal filename')
            self.assertNotEqual(fnmatch(os.fsencode(pattern),
                os.fsencode(str(selection).replace('*?','ANYTHINGz')),0),0,
                'literal policy path must not glob-match a neighboring filename')
            shared='EnvironmentFile=-'+pattern.replace('%','%%')
            self.assertIn(shared,dropin.read_text())
            # Validate both artifacts before changing either mode or units.
            before_units={p:p.read_bytes() for p in [units/'augmentagent-autopr.service',dropin,selection]}
            memory_bytes=artifacts[1].read_bytes()
            foreign=base/'foreign-executable';foreign.write_bytes(memory_bytes);foreign.chmod(0o775)
            for kind in ['symlink','fifo','non-executable']:
                artifacts[0].chmod(0o775);artifacts[1].unlink()
                if kind=='symlink':artifacts[1].symlink_to(foreign)
                elif kind=='fifo':os.mkfifo(artifacts[1])
                else:artifacts[1].write_bytes(memory_bytes);artifacts[1].chmod(0o600)
                rejected=subprocess.run(command,env=env,capture_output=True,text=True,timeout=5)
                self.assertNotEqual(rejected.returncode,0,kind)
                self.assertEqual(artifacts[0].stat().st_mode & 0o777,0o775,'partial executable permission change')
                self.assertEqual(foreign.stat().st_mode & 0o777,0o775,'followed a foreign symlink')
                self.assertEqual(before_units,{p:p.read_bytes() for p in before_units})
            artifacts[1].unlink();artifacts[1].write_bytes(memory_bytes);artifacts[1].chmod(0o755)
            artifacts[0].chmod(0o700)
            subprocess.run(command,env=env,check=True)
            self.assertEqual(artifacts[0].stat().st_mode & 0o777,0o700,'installer widened existing read access')
            prior=selection.read_bytes()
            alternate=base/'alternate.json'
            alternate.write_bytes(policy.read_bytes());alternate.chmod(0o600)
            watched=[selection,units/'augmentagent-autopr.service',units/'augmentagent-runtime.slice',dropin]
            before_failed={p:p.read_bytes() for p in watched}
            for failure in ({'AUGMENTAGENT_AUTOSTART_DRY_RUN':'invalid'},
                            {'AUGMENTAGENT_UNIT_MEMORY_MAX':'invalid'},
                            {'FAIL_MANAGER':'daemon-reload'},{'FAIL_MANAGER':'enable'},
                            {'FIXTURE_ENVIRONMENT_FILES':'/fixture/trailing'+chr(92)+' (ignore_errors=yes)'}):
                rejected=subprocess.run(command,env=dict(env,AUGMENTAGENT_NATIVE_VM_POLICY=str(alternate),**failure),capture_output=True,text=True)
                self.assertNotEqual(rejected.returncode,0)
                self.assertEqual(before_failed,{p:p.read_bytes() for p in watched},'failed install must restore every managed file')
            subprocess.run(command,env=env,check=True)
            self.assertEqual(selection.read_bytes(),prior)
            self.assertEqual(hashlib.sha256(policy.read_bytes()).hexdigest(),original,'installer must not enlarge credential grants')
            policy.chmod(0o644)
            rejected=subprocess.run(command,env=dict(env,AUGMENTAGENT_NATIVE_VM_POLICY=str(policy)),capture_output=True,text=True)
            self.assertNotEqual(rejected.returncode,0,'unsafe explicit profile must fail before replacing selection')
            self.assertEqual(selection.read_bytes(),prior)
            policy.chmod(0o600)
            subprocess.run(['bash',str(ROOT/'scripts/uninstall-autostart.sh')],env=env,check=True,capture_output=True)
            self.assertFalse((units/'augmentagent-autopr.service').exists())
            self.assertFalse((units/'augmentagent-runtime.slice').exists())
            self.assertFalse(dropin.exists())
            self.assertIn('disable --now augmentagent-autopr.service',(base/'calls').read_text())
            subprocess.run(command,env=env,check=True)
            (units/'augmentagent-autopr.service').write_text('# user managed\n')
            result=subprocess.run(command,env=env,capture_output=True,text=True)
            self.assertNotEqual(result.returncode,0)
            self.assertIn('preserving unmanaged unit',result.stderr)

    def test_installed_pinned_build_runs_the_worker_and_its_stamp_drives_reloads(self):
        """#2468: once a pinned build is installed the unit runs it and the
        worker watches the pinned stamp; unpinned or not installed, run-rs.sh."""
        with tempfile.TemporaryDirectory() as temporary:
            base=Path(temporary);repo=base/'repo'
            (repo/'scripts/systemd').mkdir(parents=True);(repo/'scripts/lib').mkdir()
            for name in ('ensure-autopr-worker.sh','secure-release-executables.py','systemd/augmentagent-autopr.service','systemd/augmentagent-liveness.service','systemd/augmentagent-liveness.timer','lib/autoship-pin.sh','lib/autopr-host-role.sh'):
                shutil.copy(ROOT/'scripts'/name,repo/'scripts'/name)
            release=repo/'target/release';release.mkdir(parents=True)
            for name in ('augmentagent','augmentagent-mcp-memory'):
                (release/name).write_text('#!/bin/sh\nexit 0\n');(release/name).chmod(0o755)
            tools=base/'bin';tools.mkdir()
            (tools/'systemctl').write_text('#!/bin/sh\nexit 0\n');(tools/'systemctl').chmod(0o700)
            (tools/'uname').write_text('#!/bin/sh\necho Linux\n');(tools/'uname').chmod(0o700)
            pin_root=base/'build volume/pinned'
            env=dict(os.environ,PATH=str(tools)+os.pathsep+os.environ['PATH'],XDG_CONFIG_HOME=str(base/'config'),
                     XDG_STATE_HOME=str(base/'state'),AUGMENTAGENT_AUTOSHIP_PIN_ROOT=str(pin_root))
            env.pop('AUGMENTAGENT_AUTOSHIP_PIN',None)
            unit=base/'config/systemd/user/augmentagent-autopr.service'
            def render():
                subprocess.run(['bash',str(repo/'scripts/ensure-autopr-worker.sh')],env=env,check=True,capture_output=True)
                return unit.read_text()
            # No pin installed yet: the unpinned launcher, no pinned stamp.
            worker=render()
            self.assertIn('/scripts/run-rs.sh" auto-pr-worker',worker)
            self.assertNotIn('AUGMENTAGENT_AUTOSHIP_DEPLOY_STAMP',worker)
            sha='a'*40
            (base/'config/augmentagent').mkdir(parents=True,exist_ok=True)
            (base/'config/augmentagent/autoship-pin').write_text(sha+'\n')
            (base/'state/augmentagent').mkdir(parents=True,exist_ok=True)
            (base/'state/augmentagent/autoship-pinned-built').write_text(sha+'\n')
            self.assertIn('/scripts/run-rs.sh" auto-pr-worker',render(),'a stamp without a pinned binary is not ready')
            (pin_root/'bin').mkdir(parents=True)
            shutil.copy(release/'augmentagent',pin_root/'bin/augmentagent');(pin_root/'bin/augmentagent').chmod(0o755)
            worker=render()
            self.assertIn(f'ExecStart="{repo}/scripts/run-autoship-pinned.sh" auto-pr-worker --dry-run',worker)
            self.assertIn(f'Environment="AUGMENTAGENT_AUTOSHIP_PINNED_BINARY={pin_root}/bin/augmentagent"',worker)
            self.assertIn(f'Environment="AUGMENTAGENT_AUTOSHIP_DEPLOY_STAMP={base}/state/augmentagent/autoship-pinned-built"',worker)
            # A moved pin still building keeps the worker on its pinned build.
            (base/'config/augmentagent/autoship-pin').write_text('b'*40+'\n')
            self.assertIn('run-autoship-pinned.sh',render())
            # Unpinned: back to the main deploy build.
            (base/'config/augmentagent/autoship-pin').write_text('main\n')
            worker=render()
            self.assertIn('/scripts/run-rs.sh" auto-pr-worker',worker)
            self.assertNotIn('AUGMENTAGENT_AUTOSHIP',worker)
            # The kill switch wins over an installed pin.
            (base/'config/augmentagent/autoship-pin').write_text(sha+'\n')
            env['AUGMENTAGENT_AUTOSHIP_PIN']='off'
            self.assertNotIn('AUGMENTAGENT_AUTOSHIP',render())

    def worker_only_fixture(self,base):
        """#3042: a worker-only host. Its systemctl fails the test if the
        daemon unit is ever queried; the pin is installed and ready."""
        repo=base/'repo';(repo/'scripts/systemd').mkdir(parents=True);(repo/'scripts/lib').mkdir()
        names=['ensure-autopr-worker.sh','secure-release-executables.py','systemd/augmentagent-autopr.service',
               'systemd/augmentagent-liveness.service','systemd/augmentagent-liveness.timer','lib/autoship-pin.sh']
        if (ROOT/'scripts/lib/autopr-host-role.sh').exists():names.append('lib/autopr-host-role.sh')
        for name in names:shutil.copy(ROOT/'scripts'/name,repo/'scripts'/name)
        tools=base/'bin';tools.mkdir()
        (tools/'systemctl').write_text('#!/usr/bin/env python3\nimport os,sys\n'
            "open(os.environ['CALLS'],'a').write(' '.join(sys.argv[1:])+'\\n')\n"
            "if 'show' in sys.argv and 'augmentagent.service' in sys.argv:\n"
            " open(os.environ['DAEMON_QUERIED'],'w').write(' '.join(sys.argv));sys.exit(1)\n")
        (tools/'uname').write_text('#!/bin/sh\necho Linux\n')
        for tool in tools.iterdir():tool.chmod(0o700)
        config=base/'config';(config/'augmentagent').mkdir(parents=True)
        (config/'augmentagent/autopr-host-role').write_text('worker-only\n')
        sha='a'*40;pin_root=base/'pinned'
        (config/'augmentagent/autoship-pin').write_text(sha+'\n')
        (base/'state/augmentagent').mkdir(parents=True)
        (base/'state/augmentagent/autoship-pinned-built').write_text(sha+'\n')
        (pin_root/'bin').mkdir(parents=True)
        (pin_root/'bin/augmentagent').write_text('#!/bin/sh\nexit 0\n');(pin_root/'bin/augmentagent').chmod(0o755)
        worker_env=config/'augmentagent/autoship-worker.env'
        worker_env.write_text('GH_BIN=/fixture/gh\n');worker_env.chmod(0o600)
        env=dict(os.environ,PATH=str(tools)+os.pathsep+os.environ['PATH'],XDG_CONFIG_HOME=str(config),
                 XDG_STATE_HOME=str(base/'state'),AUGMENTAGENT_AUTOSHIP_PIN_ROOT=str(pin_root),
                 CALLS=str(base/'calls'),DAEMON_QUERIED=str(base/'daemon-queried'),
                 AUGMENTAGENT_AUTOSTART_DRY_RUN='false')
        for name in ('AUGMENTAGENT_AUTOSHIP_PIN','AUGMENTAGENT_NATIVE_VM_POLICY','AUGMENTAGENT_UNIT_MEMORY_HIGH',
                     'AUGMENTAGENT_UNIT_MEMORY_MAX','AUGMENTAGENT_UNIT_TASKS_MAX','AUGMENTAGENT_UNIT_CPU_QUOTA'):
            env.pop(name,None)
        return repo,env,config/'systemd/user',worker_env,pin_root

    def test_worker_only_unit_uses_worker_env_explicit_limits_and_delegation_without_daemon(self):
        with tempfile.TemporaryDirectory() as temporary:
            base=Path(temporary)
            repo,env,units,worker_env,pin_root=self.worker_only_fixture(base)
            env.update(AUGMENTAGENT_UNIT_MEMORY_HIGH='6G',AUGMENTAGENT_UNIT_MEMORY_MAX='7G',
                       AUGMENTAGENT_UNIT_TASKS_MAX='1024',AUGMENTAGENT_UNIT_CPU_QUOTA='300%')
            result=subprocess.run(['bash',str(repo/'scripts/ensure-autopr-worker.sh')],env=env,capture_output=True,text=True)
            self.assertFalse((base/'daemon-queried').exists(),'worker-only must never query augmentagent.service')
            self.assertEqual(result.returncode,0,result.stderr)
            worker=(units/'augmentagent-autopr.service').read_text()
            self.assertIn(f'ExecStart="{repo}/scripts/run-autoship-pinned.sh" auto-pr-worker --dry-run false',worker)
            self.assertIn(f'Environment="AUGMENTAGENT_AUTOSHIP_PINNED_BINARY={pin_root}/bin/augmentagent"',worker)
            lines=worker.splitlines()
            files=[line for line in lines if line.startswith('EnvironmentFile=')]
            self.assertEqual(files[0],f'EnvironmentFile={worker_env}','the worker env file is required and first')
            self.assertIn('autoship-native.env',files[-1],'the shared selection follows the worker env')
            self.assertEqual(len(files),2)
            self.assertNotIn('Environment="SYNTHETIC',worker)
            for line in ('MemoryHigh=6G','MemoryMax=7G','TasksMax=1024','CPUQuota=300%',
                         'Delegate=cpu memory pids','DelegateSubgroup=daemon','Slice=augmentagent-runtime.slice'):
                self.assertIn(line,lines)
            slice_unit=(units/'augmentagent-runtime.slice').read_text()
            self.assertIn('MemoryMax=7G',slice_unit)
            self.assertFalse((units/'augmentagent.service.d').exists(),'no daemon drop-in on worker-only')
            self.assertFalse((units/'augmentagent-liveness.timer').exists(),'no liveness timer on worker-only')
            calls=(base/'calls').read_text()
            self.assertIn('enable augmentagent-autopr.service',calls)
            self.assertNotIn('liveness',calls)
            # Defaults without explicit limits; no CPU quota unless asked.
            for name in ('AUGMENTAGENT_UNIT_MEMORY_HIGH','AUGMENTAGENT_UNIT_MEMORY_MAX','AUGMENTAGENT_UNIT_TASKS_MAX','AUGMENTAGENT_UNIT_CPU_QUOTA'):
                env.pop(name)
            subprocess.run(['bash',str(repo/'scripts/ensure-autopr-worker.sh')],env=env,check=True,capture_output=True)
            lines=(units/'augmentagent-autopr.service').read_text().splitlines()
            for line in ('MemoryHigh=8G','MemoryMax=10G','TasksMax=2048','Delegate=cpu memory pids'):
                self.assertIn(line,lines)
            self.assertFalse([line for line in lines if line.startswith('CPUQuota=')])
            self.assertFalse((base/'daemon-queried').exists())
            rejected=subprocess.run(['bash',str(repo/'scripts/ensure-autopr-worker.sh')],
                env=dict(env,AUGMENTAGENT_UNIT_CPU_QUOTA='lots'),capture_output=True,text=True)
            self.assertNotEqual(rejected.returncode,0)

    def test_worker_only_refuses_missing_env_dry_run_or_pin(self):
        with tempfile.TemporaryDirectory() as temporary:
            base=Path(temporary)
            repo,env,units,worker_env,pin_root=self.worker_only_fixture(base)
            command=['bash',str(repo/'scripts/ensure-autopr-worker.sh')]
            def snapshot():
                return {p:p.read_bytes() for p in units.rglob('*') if p.is_file()} if units.exists() else {}
            def refuses(reason,**changes):
                before=snapshot()
                run_env=dict(env,**{k:v for k,v in changes.items() if v is not None})
                for k,v in changes.items():
                    if v is None:run_env.pop(k,None)
                result=subprocess.run(command,env=run_env,capture_output=True,text=True)
                self.assertEqual(result.returncode,1,f'{reason}: {result.stderr}')
                self.assertIn(reason,result.stderr)
                self.assertEqual(before,snapshot(),f'{reason}: no unit may change')
                self.assertFalse((base/'daemon-queried').exists())
            def env_cases():
                worker_env.unlink()
                refuses('worker-env-missing')
                worker_env.write_text('A=1\n');worker_env.chmod(0o644)
                refuses('worker-env-missing')
                worker_env.unlink();(base/'elsewhere.env').write_text('A=1\n');(base/'elsewhere.env').chmod(0o600)
                worker_env.symlink_to(base/'elsewhere.env')
                refuses('worker-env-missing')
                worker_env.unlink();worker_env.mkdir()
                refuses('worker-env-missing')
                worker_env.rmdir();worker_env.write_text('A=1\n');worker_env.chmod(0o600)
            # On a fresh host nothing is created; after an install nothing changes.
            for installed in (False,True):
                if installed:
                    subprocess.run(command,env=env,check=True,capture_output=True)
                    self.assertTrue((units/'augmentagent-autopr.service').exists())
                env_cases()
                refuses('worker-dry-run-unset',AUGMENTAGENT_AUTOSTART_DRY_RUN=None)
                refuses('worker-dry-run-unset',AUGMENTAGENT_AUTOSTART_DRY_RUN='maybe')
                (pin_root/'bin/augmentagent').chmod(0o644)
                refuses('worker-only-requires-pin')
                (pin_root/'bin/augmentagent').chmod(0o755)
                refuses('worker-only-requires-pin',AUGMENTAGENT_AUTOSHIP_PIN='off')
                if not installed:self.assertEqual(snapshot(),{})

WORKER_LABEL='com.nolanmak.augmentagent.autopr'
DAEMON_LABEL='com.nolanmak.augmentagent'

class MacInstallTests(unittest.TestCase):
    """#2275: macOS runs the same external worker, under a launchd LaunchAgent."""
    def setUp(self):
        self.scratch=tempfile.TemporaryDirectory(prefix='autopr-launchd-')
        self.addCleanup(self.scratch.cleanup)
        base=self.base=Path(self.scratch.name)
        self.repo=repo=base/'repo & <fixture>'
        (repo/'scripts/lib').mkdir(parents=True)
        for name in ('ensure-autopr-worker.sh','secure-release-executables.py','uninstall-autostart.sh',
                     'lib/launchd-install.sh','lib/autopr-host-role.sh','systemd/augmentagent-autopr.service','systemd/augmentagent-liveness.service','systemd/augmentagent-liveness.timer'):
            (repo/'scripts'/name).parent.mkdir(parents=True,exist_ok=True)
            shutil.copy(ROOT/'scripts'/name,repo/'scripts'/name)
        runner=repo/'scripts/run-rs.sh';runner.write_text('#!/bin/sh\nexit 0\n');runner.chmod(0o755)
        release=repo/'target/release';release.mkdir(parents=True)
        for name in ('augmentagent','augmentagent-mcp-memory'):
            (release/name).write_text('#!/bin/sh\nexit 0\n');(release/name).chmod(0o755)
        self.home=base/'home'
        self.agents=self.home/'Library/LaunchAgents';self.agents.mkdir(parents=True)
        bin_dir=base/'bin';bin_dir.mkdir()
        for name,body in {
            'uname':'echo Darwin\n',
            'systemctl':'echo "$*" >> "$SYSTEMCTL_LOG"\nexit 1\n',
            'launchctl':'printf "%s\\n" "$*" >> "$LAUNCHCTL_LOG"\n'
                        'if [ "$1" = print ]; then [ -f "$LAUNCHCTL_LOADED" ]; exit; fi\n'
                        'if [ "$1" = bootout ]; then rm -f "$LAUNCHCTL_LOADED"; exit; fi\n'
                        '[ "$1" = bootstrap ] && touch "$LAUNCHCTL_LOADED"\nexit 0\n',
        }.items():
            (bin_dir/name).write_text('#!/bin/sh\n'+body);(bin_dir/name).chmod(0o755)
        self.calls=base/'launchctl.log';self.systemctl=base/'systemctl.log'
        self.env=dict(os.environ,HOME=str(self.home),PATH=str(bin_dir)+':/usr/bin:/bin',
            XDG_STATE_HOME=str(base/'state'),LAUNCHCTL_LOG=str(self.calls),
            LAUNCHCTL_LOADED=str(base/'loaded'),SYSTEMCTL_LOG=str(self.systemctl))
        self.env.pop('AUGMENTAGENT_AUTOSTART_DRY_RUN',None)
        self.env.pop('AUGMENTAGENT_NATIVE_VM_POLICY',None)
        self.env.pop('XDG_CONFIG_HOME',None)
        # The worker mirrors the installed daemon's environment and dry-run,
        # as the Linux unit mirrors augmentagent.service.
        (self.agents/f'{DAEMON_LABEL}.plist').write_bytes(plistlib.dumps({
            'Label':DAEMON_LABEL,'WorkingDirectory':str(repo),
            'ProgramArguments':[str(runner),'--wiki-dir','./wiki','serve','--dry-run','false'],
            'EnvironmentVariables':{'PATH':'/fixture/tools:/usr/bin:/bin','RUST_LOG':'warn',
                                    'HOME':str(self.home),'SYNTHETIC':'fixture'}}))
        self.plist=self.agents/f'{WORKER_LABEL}.plist'

    def ensure(self,**extra):
        return subprocess.run(['bash',str(self.repo/'scripts/ensure-autopr-worker.sh')],
            env=dict(self.env,**extra),capture_output=True,text=True)

    def test_installer_emits_a_launchd_worker_mirroring_the_linux_unit(self):
        result=self.ensure()
        self.assertEqual(result.returncode,0,result.stderr)
        self.assertTrue(self.plist.read_text().splitlines()[1].startswith('<!-- Managed by ensure-autopr-worker.sh'),
            'the worker plist must be marked as managed so uninstall and reinstall can own it')
        job=plistlib.loads(self.plist.read_bytes())
        self.assertEqual(job['Label'],WORKER_LABEL)
        self.assertEqual(job['ProgramArguments'],
            [str(self.repo/'scripts/run-rs.sh'),'auto-pr-worker','--dry-run','false'])
        self.assertEqual(job['WorkingDirectory'],str(self.repo))
        environment=job['EnvironmentVariables']
        self.assertEqual(environment['SYNTHETIC'],'fixture')
        self.assertEqual(environment['PATH'],'/fixture/tools:/usr/bin:/bin')
        self.assertEqual(environment['HOME'],str(self.home))
        self.assertNotIn('AUGMENTAGENT_AUTOPR_EXTERNAL',environment)
        logs=self.base/'state/augmentagent'
        self.assertEqual(job['StandardOutPath'],str(logs/'stdout.log'))
        self.assertEqual(job['StandardErrorPath'],str(logs/'stderr.log'))
        # Restart=on-failure + RestartForceExitStatus=75: any non-zero exit
        # (75 = load the updated executable) restarts; a disabled worker's
        # clean exit 0 stays stopped.
        self.assertTrue(job['RunAtLoad'])
        self.assertEqual(job['KeepAlive'],{'SuccessfulExit':False,'Crashed':True})
        self.assertEqual(job['ThrottleInterval'],3)
        self.assertIn(f'bootstrap gui/',self.calls.read_text())
        self.assertFalse(self.systemctl.exists(),'macOS must not call systemctl')
        # An unchanged reinstall (every updater tick) must not interrupt the
        # running worker: no bootout, no bootstrap.
        before=self.calls.read_text()
        result=self.ensure()
        self.assertEqual(result.returncode,0,result.stderr)
        self.assertNotIn('bootout',self.calls.read_text()[len(before):])
        self.assertNotIn('bootstrap',self.calls.read_text()[len(before):])
        # An explicit install dry-run wins over the daemon's setting.
        self.assertEqual(self.ensure(AUGMENTAGENT_AUTOSTART_DRY_RUN='true').returncode,0)
        self.assertEqual(plistlib.loads(self.plist.read_bytes())['ProgramArguments'][-1],'true')
        rejected=self.ensure(AUGMENTAGENT_AUTOSTART_DRY_RUN='maybe')
        self.assertNotEqual(rejected.returncode,0)
        self.assertEqual(plistlib.loads(self.plist.read_bytes())['ProgramArguments'][-1],'true')

    def test_without_a_daemon_plist_the_worker_defaults_to_dry_run(self):
        (self.agents/f'{DAEMON_LABEL}.plist').unlink()
        result=self.ensure()
        self.assertEqual(result.returncode,0,result.stderr)
        job=plistlib.loads(self.plist.read_bytes())
        self.assertEqual(job['ProgramArguments'][-2:],['--dry-run','true'])
        self.assertEqual(job['EnvironmentVariables']['RUST_LOG'],'info')

    def test_unmanaged_plist_is_preserved_and_uninstall_removes_the_managed_worker(self):
        self.plist.write_text('<?xml version="1.0"?><plist version="1.0"><dict/></plist>\n')
        result=self.ensure()
        self.assertNotEqual(result.returncode,0)
        self.assertIn('preserving unmanaged',result.stderr)
        self.plist.unlink()
        self.assertEqual(self.ensure().returncode,0)
        result=subprocess.run(['bash',str(self.repo/'scripts/uninstall-autostart.sh')],
            env=self.env,capture_output=True,text=True)
        self.assertEqual(result.returncode,0,result.stderr)
        self.assertFalse(self.plist.exists())
        self.assertIn(f'bootout gui/{os.getuid()}/{WORKER_LABEL}',self.calls.read_text())

if __name__ == '__main__': unittest.main()
