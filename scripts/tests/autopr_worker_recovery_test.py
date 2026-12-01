"""Real process/managed-unit fixtures; the service-manager boundary is scripted."""
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT=Path(__file__).resolve().parents[2]
spec=importlib.util.spec_from_file_location('recovery',ROOT/'scripts/recover-autopr-worker.py')
recovery=importlib.util.module_from_spec(spec);spec.loader.exec_module(recovery)

class WorkerRecoveryTests(unittest.TestCase):
    def setUp(self):
        self.temp=tempfile.TemporaryDirectory();self.addCleanup(self.temp.cleanup)
        self.root=Path(self.temp.name);self.state=self.root/'state';self.state.mkdir()
        self.proc=self.root/'proc';self.proc.mkdir()
        self.repository=self.root/'repo';release=self.repository/'target/release';release.mkdir(parents=True)
        self.binary=release/'augmentagent';self.binary.write_text('synthetic executable');self.binary.chmod(0o700)
        self.fragment=self.root/'augmentagent-autopr.service'
        self.fragment.write_text('# Managed by ensure-autopr-worker.sh\n[Service]\n');self.fragment.chmod(0o600)
        for pid,unit in [(31,'augmentagent.service'),(45,'augmentagent-autopr.service')]:
            path=self.proc/str(pid);path.mkdir()
            (path/'stat').write_text(f'{pid} (fixture) '+' '.join(['0']*19+['77']))
            (path/'cgroup').write_text('0::/augmentagent-runtime.slice/'+unit)
            (path/'cmdline').write_bytes(b'augmentagent\0'+(b'serve' if pid==31 else b'auto-pr-worker')+b'\0')
            (path/'exe').symlink_to(self.binary)
        self.marker=self.state/'autopr-host.json';self.host={'pid':31,'birth':'77','external':True}
        self.marker.write_text(json.dumps(self.host))
        launcher=str(self.repository/'scripts/run-rs.sh')
        self.worker={'ActiveState':'failed','Result':'start-limit-hit','MainPID':'0','UnitFileState':'enabled',
            'Job':'','FragmentPath':str(self.fragment),'ExecStart':f'{{ path={launcher} ; argv[]={launcher} auto-pr-worker --dry-run false ; ignore_errors=no ; }}'}
        self.daemon={'ActiveState':'active','MainPID':'31'}
        self.starts=[];self.on_recheck=None;self.fail_start=False;self.after_start=None
        fixture=self
        class Manager:
            def properties(self,unit):
                if unit=='augmentagent.service':return dict(fixture.daemon)
                if fixture.on_recheck and getattr(self,'seen',False):fixture.on_recheck()
                self.seen=True
                return dict(fixture.worker)
            def start(self):
                fixture.starts.append('start')
                if fixture.fail_start:raise RuntimeError('manager refused start')
                fixture.worker.update(ActiveState='active',Result='success',MainPID='45')
                if fixture.after_start:fixture.after_start()
        self.manager=Manager()
        # #3037 — the host role is read from this isolated config home; absent is combined.
        self.config=self.root/'config'
        environment=patch.dict(os.environ,{'XDG_CONFIG_HOME':str(self.config)});environment.start();self.addCleanup(environment.stop)
    def write_role(self,content):
        path=self.config/'augmentagent/autopr-host-role';path.parent.mkdir(parents=True,exist_ok=True)
        path.write_text(content);return path
    def run_recovery(self):
        return recovery.recover(self.repository,self.state,self.proc,self.manager)
    def test_failed_worker_is_started_once_and_verified_without_restart_or_reset(self):
        self.assertEqual(self.run_recovery()['state'],'recovered')
        self.assertEqual(self.starts,['start'])
        self.assertEqual(self.run_recovery()['state'],'not-eligible')
        self.assertEqual(self.starts,['start'])
    def test_daemon_only_role_never_starts_worker(self):
        self.write_role('daemon-only\n')
        self.assertEqual(self.run_recovery(),{'state':'remote'})
        self.assertEqual(self.starts,[])
        script=subprocess.run([sys.executable,str(ROOT/'scripts/recover-autopr-worker.py'),'--repository',str(self.repository),
            '--state',str(self.state)],capture_output=True,text=True,timeout=30)
        self.assertEqual((script.returncode,json.loads(script.stdout)),(0,{'state':'remote'}),script.stderr)
    def test_invalid_role_starts_nothing_and_unpinned_worker_only_is_held(self):
        for content in ('','worker\n','combined'+' '*64):
            with self.subTest(content=content):
                self.write_role(content)
                self.assertEqual(self.run_recovery(),{'state':'held','reason':'autopr-host-role-invalid'})
                self.assertEqual(self.starts,[])
        path=self.write_role('daemon-only\n');target=self.root/'linked-role';target.write_text('combined\n')
        path.unlink();path.symlink_to(target)
        self.assertEqual(self.run_recovery()['state'],'held');self.assertEqual(self.starts,[])
        # #3043: a worker-only host recovers only a managed pinned worker (covered by
        # the worker-only recovery tests); this fixture's unpinned unit is held.
        path.unlink();self.write_role('worker-only\n')
        self.assertEqual(self.run_recovery()['state'],'held');self.assertEqual(self.starts,[])
    def test_pinned_worker_launcher_and_build_are_recovery_proof(self):
        # #2468 — the worker runs its pinned build through its own launcher.
        pinned=self.root/'pinned/bin/augmentagent';pinned.parent.mkdir(parents=True)
        pinned.write_text('pinned executable');pinned.chmod(0o700)
        exe=self.proc/'45/exe';exe.unlink();exe.symlink_to(pinned)
        launcher=str(self.repository/'scripts/run-autoship-pinned.sh')
        self.worker['ExecStart']=f'{{ path={launcher} ; argv[]={launcher} auto-pr-worker --dry-run false ; ignore_errors=no ; }}'
        self.assertEqual(recovery.recover(self.repository,self.state,self.proc,self.manager,pinned)['state'],'recovered')
        self.assertEqual(self.starts,['start'])
    def test_pinned_worker_without_its_build_is_not_recovery_proof(self):
        pinned=self.root/'pinned/bin/augmentagent';pinned.parent.mkdir(parents=True)
        pinned.write_text('pinned executable');pinned.chmod(0o700)
        exe=self.proc/'45/exe';exe.unlink();exe.symlink_to(pinned)
        with patch.object(recovery.time,'sleep'),patch.object(recovery.time,'monotonic',side_effect=[0,0,11]):
            with self.assertRaisesRegex(RuntimeError,'identity is unverified'):self.run_recovery()
    def test_owner_stop_disable_active_worker_and_pending_stop_are_preserved(self):
        for change in [{'ActiveState':'inactive'},{'UnitFileState':'disabled'},
                       {'ActiveState':'active','MainPID':'45'},{'Job':'42 /job/42'}, {'Result':'exit-code'}]:
            with self.subTest(change=change):
                prior=dict(self.worker);self.worker.update(change)
                self.assertEqual(self.run_recovery()['state'],'not-eligible');self.assertEqual(self.starts,[])
                self.worker=prior
    def test_legacy_stale_pid_birth_and_missing_host_attestation_never_start(self):
        for change in [{'external':False},{'birth':'old'},{'pid':999}]:
            with self.subTest(change=change):
                self.marker.write_text(json.dumps(dict(self.host,**change)))
                self.assertEqual(self.run_recovery()['state'],'held');self.assertEqual(self.starts,[])
        self.marker.unlink();self.assertEqual(self.run_recovery()['state'],'held');self.assertEqual(self.starts,[])
    def test_unmanaged_pinned_and_unsafe_units_never_start(self):
        original=self.fragment.read_text()
        self.fragment.write_text('# owner managed\n')
        self.assertEqual(self.run_recovery()['state'],'held')
        self.fragment.write_text(original);self.fragment.chmod(0o666)
        self.assertEqual(self.run_recovery()['state'],'held');self.fragment.chmod(0o600)
        self.worker['ExecStart']='{ path=/frozen/run-rs.sh ; argv[]=/frozen/run-rs.sh auto-pr-worker ; }'
        self.assertEqual(self.run_recovery()['state'],'held');self.assertEqual(self.starts,[])
    def test_unrolled_binary_or_reused_daemon_pid_never_start(self):
        old=self.root/'old-executable';old.write_text('old executable')
        exe=self.proc/'31/exe';exe.unlink();exe.symlink_to(old)
        self.assertEqual(self.run_recovery()['state'],'held');self.assertEqual(self.starts,[])
    def test_owner_stop_between_checks_cannot_be_overridden(self):
        self.on_recheck=lambda:self.worker.update(ActiveState='inactive')
        self.assertEqual(self.run_recovery()['state'],'held');self.assertEqual(self.starts,[])
    def test_daemon_mode_change_between_checks_cannot_start_worker(self):
        self.on_recheck=lambda:self.marker.write_text(json.dumps(dict(self.host,external=False)))
        self.assertEqual(self.run_recovery()['state'],'held');self.assertEqual(self.starts,[])
    def test_manager_failure_is_reported_without_a_success_receipt(self):
        self.fail_start=True
        with self.assertRaisesRegex(RuntimeError,'manager refused'):self.run_recovery()
        self.assertEqual(self.starts,['start'])
    def test_running_state_with_wrong_executable_is_not_recovery_proof(self):
        def changed():
            wrong=self.root/'wrong';wrong.write_text('wrong executable')
            exe=self.proc/'45/exe';exe.unlink();exe.symlink_to(wrong)
        self.after_start=changed
        with patch.object(recovery.time,'sleep'),patch.object(recovery.time,'monotonic',side_effect=[0,0,11]):
            with self.assertRaisesRegex(RuntimeError,'identity is unverified'):self.run_recovery()
        self.assertEqual(self.starts,['start'])
    def test_daemon_mode_change_after_start_cannot_receive_recovery_receipt(self):
        self.after_start=lambda:self.marker.write_text(json.dumps(dict(self.host,external=False)))
        with patch.object(recovery.time,'sleep'),patch.object(recovery.time,'monotonic',side_effect=[0,0,11]):
            with self.assertRaisesRegex(RuntimeError,'identity is unverified'):self.run_recovery()
        self.assertEqual(self.starts,['start'])
    def test_malformed_or_symlinked_host_marker_is_not_authority(self):
        for value in ['null','[]','invalid json']:
            self.marker.write_text(value)
            self.assertEqual(self.run_recovery()['state'],'held')
        target=self.root/'other-marker';target.write_text(json.dumps(self.host))
        self.marker.unlink();self.marker.symlink_to(target)
        self.assertEqual(self.run_recovery()['state'],'held');self.assertEqual(self.starts,[])

    def worker_only(self):
        """#3043: no daemon on this host. Querying it fails the test, and the
        worker runs its pinned build through the pinned launcher."""
        config=self.root/'config';(config/'augmentagent').mkdir(parents=True)
        (config/'augmentagent/autopr-host-role').write_text('worker-only\n')
        environment=patch.dict(os.environ,{'XDG_CONFIG_HOME':str(config)});environment.start()
        self.addCleanup(environment.stop)
        self.daemon=None;self.marker.unlink()
        properties=self.manager.properties
        def no_daemon(unit):
            if unit=='augmentagent.service':raise AssertionError('worker-only recovery queried the daemon')
            return properties(unit)
        self.manager.properties=no_daemon
        self.pinned=self.root/'pinned/bin/augmentagent';self.pinned.parent.mkdir(parents=True)
        self.pinned.write_text('pinned executable');self.pinned.chmod(0o700)
        exe=self.proc/'45/exe';exe.unlink();exe.symlink_to(self.pinned)
        launcher=str(self.repository/'scripts/run-autoship-pinned.sh')
        self.worker['ExecStart']=f'{{ path={launcher} ; argv[]={launcher} auto-pr-worker --dry-run false ; ignore_errors=no ; }}'
    def test_worker_only_recovers_managed_pinned_worker_without_daemon(self):
        self.worker_only()
        result=recovery.recover(self.repository,self.state,self.proc,self.manager,self.pinned)
        self.assertEqual(result['state'],'recovered')
        self.assertEqual(result['pid'],45)
        self.assertEqual(self.starts,['start'])
        self.assertEqual(recovery.recover(self.repository,self.state,self.proc,self.manager,self.pinned)['state'],'not-eligible')
        self.assertEqual(self.starts,['start'],'at most one start')
    def test_worker_only_still_refuses_unmanaged_or_unpinned_worker(self):
        self.worker_only()
        run=lambda pinned=self.pinned:recovery.recover(self.repository,self.state,self.proc,self.manager,pinned)
        original=self.fragment.read_text()
        self.fragment.write_text('# owner managed\n')
        self.assertEqual(run()['state'],'held')
        self.fragment.write_text(original)
        self.assertEqual(run(None)['state'],'held','no pinned build named')
        self.pinned.chmod(0o722)
        self.assertEqual(run()['state'],'held','unsafe pinned build')
        self.pinned.chmod(0o700)
        launcher=str(self.repository/'scripts/run-rs.sh')
        unpinned=f'{{ path={launcher} ; argv[]={launcher} auto-pr-worker --dry-run false ; ignore_errors=no ; }}'
        pinned_start=self.worker['ExecStart'];self.worker['ExecStart']=unpinned
        self.assertEqual(run()['state'],'held','the unpinned launcher is not a worker-only worker')
        self.worker['ExecStart']=pinned_start
        self.worker['Result']='exit-code'
        self.assertEqual(run()['state'],'not-eligible')
        self.assertEqual(self.starts,[])
        # Started, but running the deploy build instead of the pin: unverified.
        self.worker['Result']='start-limit-hit'
        def deploy_build():
            exe=self.proc/'45/exe';exe.unlink();exe.symlink_to(self.binary)
        self.after_start=deploy_build
        with patch.object(recovery.time,'sleep'),patch.object(recovery.time,'monotonic',side_effect=[0,0,11]):
            with self.assertRaisesRegex(RuntimeError,'identity is unverified'):run()
        self.assertEqual(self.starts,['start'])

if __name__=='__main__':unittest.main()
