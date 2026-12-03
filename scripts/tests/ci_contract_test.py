#!/usr/bin/env python3
"""Behavior fixtures never run actual CI builds or mutate host packages."""
import argparse,copy,hashlib,shutil,importlib.util,json,os,subprocess,sys,tempfile,unittest
from pathlib import Path
from unittest.mock import patch
ROOT=Path(__file__).resolve().parents[2]
spec=importlib.util.spec_from_file_location('shared_ci',ROOT/'scripts/ci-contract.py');ci=importlib.util.module_from_spec(spec);spec.loader.exec_module(ci)
class ContractTests(unittest.TestCase):
 def test_autoship_cli_suites_execute_as_separate_cargo_commands(self):
  body=json.loads((ROOT/'scripts/ci-contract.json').read_text())['commands']['rust/cli/7']['body']
  with tempfile.TemporaryDirectory() as directory:
   root=Path(directory);cargo=root/'cargo';calls=root/'calls'
   cargo.write_text('#!'+sys.executable+'\nimport json,os,sys\nwith open(os.environ["CALLS"],"a") as f:f.write(json.dumps(sys.argv[1:])+"\\n")\n');cargo.chmod(0o700)
   done=subprocess.run(['bash','--noprofile','--norc','-ec',body],cwd=ROOT,env={'PATH':str(root)+':/usr/bin:/bin','CALLS':str(calls)},capture_output=True,text=True)
   self.assertEqual(done.returncode,0,done.stderr)
   rows=[json.loads(line) for line in calls.read_text().splitlines()]
   self.assertEqual(len(rows),2,rows)
   self.assertTrue(all(row[:3]==['test','-p','augmentagent-cli'] for row in rows))
   self.assertIn('--bin',rows[0]);self.assertIn('--test-threads=1',rows[0])
   self.assertEqual({rows[1][i+1] for i,a in enumerate(rows[1]) if a=='--test'},
                    {'autoship_commands_cli','autoship_resolution_cli','autoship_submit_cli','env_key_snapshot_cli'})
 def fixture(self,root,body='printf ok',matrix=None):
  workflows=root/'.github/workflows';workflows.mkdir(parents=True);source=workflows/'test.yml';source.write_text('fixture')
  job={'runs-on':'${{ matrix.os }}' if matrix else 'macos-latest' if sys.platform=='darwin' else 'ubuntu-latest','steps':[{'command_id':'test/check/0'}]}
  if matrix:job['strategy']={'matrix':{'os':matrix}}
  return {'version':1,'commands':{'test/check/0':{'body':body,'shell':'bash'}},'workflows':{'.github/workflows/test.yml':{'role':'validation','sha256':hashlib.sha256(b'fixture').hexdigest(),'events':{'pull_request':{'paths':['src/**']}},'env':{},'jobs':{'check':job}}}}
 def args(self,root,**changes):
  return argparse.Namespace(**dict({'root':str(root),'head':'head','base':'base','platform':'linux','changed_file':['src/a.rs'],'probe_prerequisites':False},**changes))
 def test_fixture_default_runner_matches_host(self):
  # `step` refuses a job whose runner is another system, so a fixture that
  # executes locally has to name the runner of the host running the test.
  def job(contract):return contract['workflows']['.github/workflows/test.yml']['jobs']['check']
  def host(job):
   runner=ci.resolve(job['runs-on'],{})
   return 'darwin' if runner.startswith('macos-') else 'linux' if runner.startswith('ubuntu-') else 'unsupported'
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);self.assertEqual(host(job(self.fixture(root))),sys.platform)
   for platform in ['darwin','linux']:
    with patch.object(sys,'platform',platform):
     self.assertEqual(host(job(self.fixture(root/platform))),platform)
   explicit=job(self.fixture(root/'matrix',matrix=['ubuntu-latest','macos-latest']))
   self.assertEqual(explicit['runs-on'],'${{ matrix.os }}');self.assertEqual(explicit['strategy']['matrix']['os'],['ubuntu-latest','macos-latest'])
 def test_vm_provisioning_is_exact_and_does_not_skip_unrelated_tests(self):
  c=json.loads((ROOT/'scripts/ci-contract.json').read_text())
  with patch.object(ci,'prerequisite_check',return_value=[]):
   plan=ci.plan(c,self.args(ROOT,changed_file=['scripts/ci-contract.json'],probe_prerequisites=True,vm_runtime=True))
  rows={row['command_id']:row for row in plan['checks'] if row.get('platform')=='linux' and 'command_id' in row}
  for identifier in ['browser-sidecar/synthetic-page/2','browser-sidecar/synthetic-page/3','rust/pdf/5','rust/pdf/6','rust/pdf/10','rust/pdf/14','model-router/adapter-compose/1','model-router/codex-redirect/2','model-router/codex-redirect/4','computer-use/browser/6','platform/platform/36','privacy/privacy/5']:
   self.assertEqual(rows[identifier]['status'],'remote_required',identifier)
  for identifier in ['model-router/pinned-gateway/2','rust/pdf/7','rust/pdf/8','rust/pdf/9','model-router/codex-redirect/3','model-router/installer/3','computer-use/browser/8']:
   self.assertEqual(rows[identifier]['status'],'ready',identifier)
  with self.assertRaisesRegex(ValueError,'unsupported CI provisioning'):ci.vm_provisioning({'vm_provisioning':['invented-exemption']})
 def test_vm_step_refuses_unprovisioned_dependency_before_execution(self):
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);c=self.fixture(root,body='touch must-not-run');c['commands']['test/check/0']['vm_provisioning']=['pdf-python-runtime']
   result=subprocess.run([sys.executable,str(ROOT/'scripts/ci-contract.py'),'--contract-json',json.dumps(c),'step','--vm-runtime','--id','test/check/0'],cwd=root,capture_output=True,text=True)
   self.assertEqual(result.returncode,2);self.assertIn('shared CI prerequisite unavailable',result.stderr);self.assertFalse((root/'must-not-run').exists())
 def test_validation_concurrency_rejects_omission_and_push_cancellation(self):
  syncspec=importlib.util.spec_from_file_location('sync_concurrency',ROOT/'scripts/ci-contract-sync.py');sync=importlib.util.module_from_spec(syncspec);syncspec.loader.exec_module(sync)
  import yaml
  contract=json.loads((ROOT/'scripts/ci-contract.json').read_text())
  for path,row in contract['workflows'].items():
   if row['role']=='validation':sync.validate_concurrency(Path(path).name,yaml.safe_load((ROOT/path).read_text()))
  for policy in [None,{'group':'${{ github.workflow }}-${{ github.ref }}','cancel-in-progress':True},
                 {**sync.PR_CONCURRENCY,'group':'${{ github.workflow }}-${{ github.ref }}'},
                 {**sync.PR_CONCURRENCY,'cancel-in-progress':True}]:
   with self.assertRaisesRegex(ValueError,'PR concurrency policy'):sync.validate_concurrency('future-validation.yaml',{'concurrency':policy})
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);shutil.copytree(ROOT/'.github/workflows',root/'.github/workflows');(root/'scripts').mkdir()
   shutil.copyfile(ROOT/'scripts/ci-contract.json',root/'scripts/ci-contract.json')
   (root/'.github/workflows/future-validation.yaml').write_text('name: Future\non:\n  pull_request:\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: true\n')
   with self.assertRaisesRegex(ValueError,'PR concurrency policy'):sync.generate(root)
 def test_inventory_all_workflows_and_command_wrappers_match(self):
  c=json.loads((ROOT/'scripts/ci-contract.json').read_text());self.assertEqual(ci.verify(c,ROOT),[])
  self.assertEqual(len(c['workflows']),len(list((ROOT/'.github/workflows').glob('*.yml'))))
  for path,w in c['workflows'].items():
   if w['role']=='validation':
    raw=(ROOT/path).read_text()
    for j in w['jobs'].values():
     for s in j['steps']:
      if 'command_id'in s:self.assertIn('--id '+s['command_id'],raw);self.assertIn(s['command_id'],c['commands'])
 def test_generated_inventory_is_reproducible_and_new_workflow_fails_closed(self):
  syncspec=importlib.util.spec_from_file_location('sync',ROOT/'scripts/ci-contract-sync.py');sync=importlib.util.module_from_spec(syncspec);syncspec.loader.exec_module(sync)
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);shutil.copytree(ROOT/'.github/workflows',root/'.github/workflows');(root/'scripts').mkdir()
   shutil.copyfile(ROOT/'scripts/ci-contract.json',root/'scripts/ci-contract.json')
   before=(root/'scripts/ci-contract.json').read_bytes();sync.generate(root)
   self.assertEqual((root/'scripts/ci-contract.json').read_bytes(),before)
   (root/'.github/workflows/undeclared.yml').write_text('on: workflow_dispatch\njobs: {}\n')
   with self.assertRaisesRegex(ValueError,'unclassified workflow'):sync.generate(root)
 def test_paths_matrix_and_unsupported_platform_do_not_claim_pass(self):
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);c=self.fixture(root,matrix=['ubuntu-latest','macos-latest']);p=ci.plan(c,self.args(root))
   self.assertEqual([x['status'] for x in p['checks']],['ready','remote_required']);self.assertTrue(p['remote_pending'])
   self.assertEqual(len(set(x['id'] for x in p['checks'])),2)
   self.assertTrue(all(x['status']=='not_applicable' for x in ci.plan(c,self.args(root,changed_file=['README.md']))['checks']))
 def test_changed_workflow_needs_external_authority_but_retains_local_checks(self):
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);c=self.fixture(root);(root/'.github/workflows/new.yml').write_text('new')
   checks=ci.plan(c,self.args(root))['checks'];self.assertEqual(checks[0]['status'],'remote_required');self.assertEqual(checks[1]['status'],'ready')
 def test_missing_version_and_setup_are_never_green_or_executed(self):
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);c=self.fixture(root);c['workflows']['.github/workflows/test.yml']['jobs']['check']['steps'].insert(0,{'uses':'actions/setup-node@pinned','with':{'node-version':'22'}})
   with patch.object(ci.subprocess,'run',return_value=subprocess.CompletedProcess([],0,'v18.0.0','')):
    self.assertEqual(ci.plan(c,self.args(root,probe_prerequisites=True))['checks'][0]['status'],'prerequisite_hold')
   c=self.fixture_body(c,'sudo apt-get install -y private-package')
   self.assertEqual(ci.plan(c,self.args(root))['checks'][0]['status'],'remote_required')
 def test_ci_apt_helper_is_setup_and_only_probed_locally(self):
  body='python3 scripts/ci-apt-install.py poppler-utils python3-yaml'
  self.assertTrue(ci.host_setup(body))
  requirements=ci.tool_prerequisites([{'_body':body}],'linux')
  self.assertEqual(len(requirements),1)
  with patch.object(ci.subprocess,'run',return_value=subprocess.CompletedProcess([],0,'install ok installed','')) as run:
   self.assertEqual(ci.prerequisite_check(requirements,ROOT),[])
   self.assertEqual([call.args[0][-1] for call in run.call_args_list],['poppler-utils','python3-yaml'])
   self.assertTrue(all(call.args[0][0]=='dpkg-query' for call in run.call_args_list))
 def fixture_body(self,c,body):c['commands']['test/check/0']['body']=body;return c
 def test_shared_step_executes_same_body_env_and_directory(self):
  with tempfile.TemporaryDirectory() as state, tempfile.TemporaryDirectory() as d:
   root=Path(d);(root/'sub').mkdir();c=self.fixture(root,'test "$DECLARED" = yes; test "${PWD##*/}" = sub; printf exact')
   job=c['workflows']['.github/workflows/test.yml']['jobs']['check'];job['env']={'DECLARED':'yes'};job['steps'][0]['working-directory']='sub'
   done=subprocess.run([sys.executable,'-I',str(ROOT/'scripts/ci-contract.py'),'--contract-json',json.dumps(c),'step','--id','test/check/0','--state-dir',state],cwd=root,capture_output=True,text=True)
   self.assertEqual(done.returncode,0,done.stderr);self.assertEqual(done.stdout,'exact')
   c['commands']['test/check/0']['body']='exit 23'
   failed=subprocess.run([sys.executable,'-I',str(ROOT/'scripts/ci-contract.py'),'--contract-json',json.dumps(c),'step','--id','test/check/0','--state-dir',state],cwd=root,capture_output=True,text=True)
   self.assertEqual(failed.returncode,23)
 @unittest.skipUnless(sys.platform=='linux','Linux runner temporary filesystem placement')
 def test_hosted_linux_temporary_files_use_runner_disk_instead_of_system_tmp(self):
  with tempfile.TemporaryDirectory() as d, tempfile.TemporaryDirectory() as runtime, tempfile.TemporaryDirectory() as state:
   root=Path(d);c=self.fixture(root,'test "$TMPDIR" = "$RUNNER_TEMP"; python3 -c \'import os,tempfile; assert tempfile.gettempdir() == os.environ["RUNNER_TEMP"]\'')
   env={**os.environ,'RUNNER_TEMP':runtime,'TMPDIR':'/tmp'}
   for mode in [['--hosted'],['--state-dir',state]]:
    done=subprocess.run([sys.executable,'-I',str(ROOT/'scripts/ci-contract.py'),'--contract-json',json.dumps(c),'step',*mode,'--id','test/check/0'],cwd=root,env=env,capture_output=True,text=True)
    self.assertEqual(done.returncode,0,done.stderr)
   for invalid in ['', 'relative', str(root/'missing')]:
    env['RUNNER_TEMP']=invalid
    failed=subprocess.run([sys.executable,'-I',str(ROOT/'scripts/ci-contract.py'),'--contract-json',json.dumps(c),'step','--hosted','--id','test/check/0'],cwd=root,env=env,capture_output=True,text=True)
    self.assertEqual(failed.returncode,2,failed.stderr)
    self.assertIn('runner temporary directory',failed.stderr)
 def test_raw_contract_bytes_bind_plan(self):
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);c=self.fixture(root);raw=json.dumps(c,indent=2)
   out=subprocess.check_output([sys.executable,'-I',str(ROOT/'scripts/ci-contract.py'),'--contract-json',raw,'plan','--head','h','--base','b','--root',str(root)],text=True)
   self.assertEqual(json.loads(out)['contract_sha256'],hashlib.sha256(raw.encode()).hexdigest())
 def test_embedded_controller_runner_needs_no_checkout_script(self):
  with tempfile.TemporaryDirectory() as state, tempfile.TemporaryDirectory() as d:
   root=Path(d);c=self.fixture(root);source=(ROOT/'scripts/ci-contract.py').read_text()
   done=subprocess.run([sys.executable,'-I','-c',source,'--contract-json',json.dumps(c),'step','--id','test/check/0','--state-dir',state],cwd=root,capture_output=True,text=True)
   self.assertEqual(done.returncode,0,done.stderr);self.assertEqual(done.stdout,'ok')
 def test_github_globs_match_root_nested_and_matrix_include_refuses(self):
  self.assertTrue(ci.match_path('Cargo.toml','**/Cargo.toml'))
  self.assertTrue(ci.match_path('a/b/Cargo.toml','**/Cargo.toml'))
  self.assertFalse(ci.match_path('a/b/Cargo.toml','*/Cargo.toml'))
  with self.assertRaisesRegex(ValueError,'matrix include'):ci.matrices({'strategy':{'matrix':{'os':['ubuntu-latest'],'include':[{'os':'ubuntu-latest','extra':1}]}}})
 def test_yaml_workflow_cannot_escape_inventory(self):
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);c=self.fixture(root);(root/'.github/workflows/new.yaml').write_text('new')
   self.assertEqual(ci.verify(c,root),['.github/workflows/new.yaml'])
 def test_host_browser_install_never_runs_locally_and_foreign_condition_is_preserved(self):
  self.assertTrue(ci.host_setup('npx playwright install --with-deps chrome'))
  self.assertTrue(ci.host_setup('npx playwright install-deps'))
  requirements=ci.tool_prerequisites([{'if':"runner.os == 'macOS'",'_body':'brew install x'}],'linux')
  self.assertEqual(requirements,[])
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);c=self.fixture(root,matrix=['ubuntu-latest','macos-latest'])
   c['workflows']['.github/workflows/test.yml']['jobs']['check']['steps'][0]['if']="runner.os == 'macOS'"
   self.assertEqual([x['status'] for x in ci.plan(c,self.args(root))['checks']],['not_applicable','remote_required'])
 def test_all_jobs_share_private_runtime_across_steps_but_not_heads(self):
  with tempfile.TemporaryDirectory() as state, tempfile.TemporaryDirectory() as d:
   root=Path(d);c=self.fixture(root,'printf marker > "$RUNNER_TEMP/marker"')
   job=c['workflows']['.github/workflows/test.yml']['jobs']['check'];job['steps'].append({'command_id':'test/check/1'})
   c['commands']['test/check/1']={'body':'test "$(cat "$RUNNER_TEMP/marker")" = marker','shell':'bash'}
   def call(index,head):return subprocess.run([sys.executable,'-I',str(ROOT/'scripts/ci-contract.py'),'--contract-json',json.dumps(c),'step','--id','test/check/'+str(index),'--state-dir',state,'--input-head',head,'--input-base','base'],cwd=root,capture_output=True,text=True)
   self.assertEqual(call(0,'head').returncode,0);self.assertEqual(call(1,'head').returncode,0)
   self.assertNotEqual(call(1,'new-head').returncode,0)
 def test_github_declared_and_default_deadlines_are_explicit(self):
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);c=self.fixture(root);job=c['workflows']['.github/workflows/test.yml']['jobs']['check']
   row=ci.plan(c,self.args(root))['checks'][0];self.assertEqual(row['job_timeout_seconds'],21600);self.assertIsNone(row['step_timeout_seconds'])
   job['timeout-minutes']=45;job['steps'][0]['timeout-minutes']=7
   row=ci.plan(c,self.args(root))['checks'][0];self.assertEqual(row['job_timeout_seconds'],2700);self.assertEqual(row['step_timeout_seconds'],420)
   job['timeout-minutes']=False
   with self.assertRaisesRegex(ValueError,'timeout'):ci.plan(c,self.args(root))
 def test_unknown_expression_or_action_is_not_silent_pass(self):
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);c=self.fixture(root);job=c['workflows']['.github/workflows/test.yml']['jobs']['check'];job['env']={'X':'${{ secrets.UNDECLARED }}'}
   self.assertEqual(ci.plan(c,self.args(root))['checks'][0]['status'],'remote_required')
 def test_macos_jobs_mirror_their_linux_jobs(self):
  c=json.loads((ROOT/'scripts/ci-contract.json').read_text())
  self.assertEqual(mirror_drift(c),[])
  for job in [j for w in c['workflows'].values() if w['role']=='validation' for j in w['jobs'].values()]:
   for step in job['steps']:
    self.assertIn(step.get('if'),ALLOWED_STEP_IF,step)
 def test_mirror_check_detects_each_kind_of_drift(self):
  c=json.loads((ROOT/'scripts/ci-contract.json').read_text())
  mac=lambda d:d['workflows']['.github/workflows/macos.yml']['jobs']['channels-macos']
  linux=lambda d:d['workflows']['.github/workflows/rust.yml']['jobs']['phone']
  def command_steps(job):return [s for s in job['steps'] if 'command_id' in s]
  cases=[]
  d=copy.deepcopy(c);mac(d)['steps'].remove(command_steps(mac(d))[-1]);cases.append(('dropped macOS step',d))
  d=copy.deepcopy(c);s=command_steps(mac(d));s[0],s[1]=s[1],s[0];i=[mac(d)['steps'].index(x) for x in s[:2]];mac(d)['steps'][min(i)],mac(d)['steps'][max(i)]=mac(d)['steps'][max(i)],mac(d)['steps'][min(i)];cases.append(('reordered macOS steps',d))
  d=copy.deepcopy(c);d['commands'][command_steps(linux(d))[0]['command_id']]['body']+='\necho changed\n';cases.append(('changed Linux body',d))
  d=copy.deepcopy(c);command_steps(linux(d))[0].setdefault('env',{})['NEW']='1';cases.append(('changed Linux step env',d))
  d=copy.deepcopy(c);linux(d)['env']['CARGO_PROFILE_TEST_DEBUG']=2;cases.append(('changed Linux job env',d))
  d=copy.deepcopy(c);linux(d)['steps'].insert(1,{'uses':'actions/setup-node@x','with':{'node-version':'22'}});cases.append(('Linux-only setup action',d))
  d=copy.deepcopy(c);mac(d)['name']='channels (macos-14)';cases.append(('name not derived from runner',d))
  d=copy.deepcopy(c);[x for x in linux(d)['steps'] if x.get('uses','').startswith('actions/setup-python@')][0]['with']['python-version']='3.13';cases.append(('changed setup input',d))
  d=copy.deepcopy(c);linux(d)['timeout-minutes']=10;cases.append(('changed timeout',d))
  router=lambda d:d['workflows']['.github/workflows/model-router.yml']['jobs']
  d=copy.deepcopy(c);mac(d)['if']="needs.mac-paths.outputs.macos == 'true'";cases.append(('ungranted macOS job condition',d))
  d=copy.deepcopy(c);router(d)['installer-macos']['if']='always()';cases.append(('changed path gate',d))
  d=copy.deepcopy(c);router(d)['installer-macos']['needs']=['installer'];cases.append(('path gate not needed',d))
  d=copy.deepcopy(c);router(d)['installer']['if']="needs.mac-paths.outputs.macos == 'true'";cases.append(('gated Linux twin',d))
  for label,case in cases:self.assertNotEqual(mirror_drift(case),[],label)
  # A Linux-only step needs no macOS twin.
  d=copy.deepcopy(c);row=dict(command_steps(linux(d))[0]);row['if']="runner.os == 'Linux'";linux(d)['steps'].insert(3,row)
  self.assertEqual(mirror_drift(d),[])
  # So does a macOS-only step.
  d=copy.deepcopy(c);row=dict(command_steps(mac(d))[0]);row['if']="runner.os == 'macOS'";mac(d)['steps'].insert(3,row)
  self.assertEqual(mirror_drift(d),[])
 def test_model_router_macos_leg_runs_on_prs_only_for_macos_paths(self):
  c=json.loads((ROOT/'scripts/ci-contract.json').read_text())
  job=c['workflows']['.github/workflows/model-router.yml']['jobs']['mac-paths']
  self.assertEqual(job['steps'][0]['with']['fetch-depth'],0)
  step=job['steps'][1];body=c['commands'][step['command_id']]['body']
  self.assertEqual(job['outputs']['macos'],'${{ steps.'+step['id']+'.outputs.macos }}')
  with tempfile.TemporaryDirectory() as d:
   repo=Path(d)/'repo';repo.mkdir();out=Path(d)/'out'
   git=lambda *a:subprocess.run(['git','-c','user.name=t','-c','user.email=t@example.invalid','-c','commit.gpgsign=false',*a],cwd=repo,check=True,capture_output=True,text=True).stdout.strip()
   git('init','-q');(repo/'README.md').write_text('x\n');git('add','.');git('commit','-qm','base');base=git('rev-parse','HEAD')
   def decide(path,event_base):
    git('checkout','-q','--detach',base);target=repo/path;target.parent.mkdir(parents=True,exist_ok=True);target.write_text(path+'\n')
    git('add','.');git('commit','-qm',path);head=git('rev-parse','HEAD');out.write_text('')
    env={'PATH':os.environ['PATH'],'GITHUB_OUTPUT':str(out),'MACOS_PATHS_BASE':base if event_base else '','MACOS_PATHS_HEAD':head if event_base else ''}
    done=subprocess.run(['bash','--noprofile','--norc','-e','-o','pipefail','-c',body],cwd=repo,env=env,capture_output=True,text=True)
    self.assertEqual(done.returncode,0,done.stderr);return out.read_text()
   for path in ['docs/ci/macos-batching.md','README.md','scripts/ci-targeted.py','crates/augmentagent-cli/src/main.rs','scripts/tests/autoship_hosted_ci_test.py']:
    self.assertEqual(decide(path,True),'macos=false\n',path)
    self.assertEqual(decide(path,False),'macos=true\n','push/nightly: '+path)
   for path in ['scripts/install-omniroute.sh','scripts/lib/omniroute_install.py','scripts/runpod-adapter/server.py','scripts/install-runpod-adapter.py',
                'scripts/tests/runpod-adapter-uninstall.test.sh','scripts/lib/install-launchd-plist.sh','docs/macos-parity-inventory.json',
                'scripts/tests/model_router_retirement_test.py','.github/workflows/model-router.yml','scripts/ci-contract.json']:
    self.assertEqual(decide(path,True),'macos=true\n',path)
 def test_validation_rust_jobs_restore_the_warm_cache_without_writing(self):
  # rust-cache.yml is the only writer; a job only hits its cache when the key
  # inputs (runner label, toolchain, CARGO* env) match the warm job's.
  c=json.loads((ROOT/'scripts/ci-contract.json').read_text())
  warm=yaml_load(ROOT/'.github/workflows/rust-cache.yml')['jobs']['warm']
  labels=set(warm['strategy']['matrix']['os']);toolchain=[s for s in warm['steps'] if s.get('uses','').startswith('dtolnay/rust-toolchain@')][0]['with']['toolchain']
  checked=0
  for path,w in c['workflows'].items():
   if w['role']!='validation':continue
   for name,job in w['jobs'].items():
    caches=[s for s in job['steps'] if s.get('uses','').startswith('Swatinem/rust-cache@')]
    if not caches:continue
    checked+=1;where=path+':'+name
    self.assertEqual(caches[0]['with'],{'shared-key':'ci','env-vars':'ImageOS','save-if':False},where)
    self.assertEqual(job.get('env'),warm['env'],where)
    rows=ci.matrices(job)
    self.assertTrue({ci.resolve(job['runs-on'],{'matrix.'+k:v for k,v in r.items()}) for r in rows}<=labels,where)
    for s in job['steps']:
     if s.get('uses','').startswith('dtolnay/rust-toolchain@'):self.assertEqual(s['with']['toolchain'],toolchain,where)
  self.assertGreaterEqual(checked,9)
 def test_linux_keeps_a_run_per_main_commit_and_macos_batches(self):
  # Policy: docs/ci/macos-batching.md. Linux work is not batched: its group
  # carries the run id outside pull requests, so main runs neither cancel nor
  # wait for each other. A macOS-only workflow shares one group per ref, which
  # keeps one run in progress and one waiting; only pull requests cancel.
  sync=load_sync('sync_platform')
  with self.assertRaisesRegex(ValueError,'PR concurrency policy'):
   sync.validate_concurrency('platform.yml',{'concurrency':{'group':'platform-${{ github.ref }}','cancel-in-progress':True}})
  linux={'jobs':{'platform':{'runs-on':'ubuntu-latest'}}}
  sync.validate_concurrency('platform.yml',{**linux,'concurrency':sync.PR_CONCURRENCY})
  with self.assertRaisesRegex(ValueError,'PR concurrency policy'):sync.validate_concurrency('platform.yml',{**linux,'concurrency':sync.MACOS_CONCURRENCY})
  self.assertIn('github.run_id',sync.PR_CONCURRENCY['group'])
  mac={'jobs':{'suite':{'runs-on':'macos-latest'}}}
  sync.validate_concurrency('macos.yml',{**mac,'concurrency':sync.MACOS_CONCURRENCY})
  for policy in [None,sync.PR_CONCURRENCY,{**sync.MACOS_CONCURRENCY,'cancel-in-progress':True},{**sync.MACOS_CONCURRENCY,'cancel-in-progress':False},
                 {**sync.MACOS_CONCURRENCY,'group':sync.MACOS_CONCURRENCY['group']+'-${{ github.sha }}'},{**sync.MACOS_CONCURRENCY,'queue':'max'}]:
   with self.assertRaisesRegex(ValueError,'macOS batching policy'):sync.validate_concurrency('macos.yml',{**mac,'concurrency':policy})
  with self.assertRaisesRegex(ValueError,'macOS batching policy'):
   sync.validate_concurrency('macos.yml',{'jobs':{'suite':{'runs-on':'macos-latest','concurrency':sync.macos_job_concurrency('suite')}},'concurrency':sync.MACOS_CONCURRENCY})
  group=sync.MACOS_CONCURRENCY['group']
  self.assertNotIn('run_id',group);self.assertNotIn('sha',group);self.assertIn('github.event.pull_request.number || github.ref',group)
  self.assertEqual(sync.MACOS_CONCURRENCY['cancel-in-progress'],"${{ github.event_name == 'pull_request' }}")
  live=yaml_load(ROOT/'.github/workflows/macos.yml')
  self.assertEqual(live['concurrency'],sync.MACOS_CONCURRENCY);self.assertEqual(sync.macos_jobs(live),set(live['jobs']))
  # Main, the nightly run and dispatches stay; pull requests stay path-filtered.
  events=live.get('on',live.get(True));self.assertEqual(events['push'],{'branches':['main']})
  self.assertTrue(events['schedule']);self.assertIn('workflow_dispatch',events);self.assertTrue(events['pull_request']['paths'])
 def test_macos_legs_of_mixed_workflows_batch_and_wait_for_linux(self):
  sync=load_sync('sync_mixed')
  def workflow(mac,**linux):return {'concurrency':sync.PR_CONCURRENCY,'jobs':{'unit':{'runs-on':'ubuntu-latest',**linux},'unit-macos':mac}}
  good={'name':'unit (macos-latest)','runs-on':'macos-latest','needs':['unit'],'concurrency':sync.macos_job_concurrency('unit-macos')}
  sync.validate_concurrency('mixed.yml',workflow(good));sync.validate_concurrency('mixed.yml',workflow({**good,'needs':'unit'}))
  self.assertEqual(good['concurrency']['cancel-in-progress'],False)
  self.assertNotIn('run_id',good['concurrency']['group']);self.assertIn('-unit-macos-',good['concurrency']['group'])
  def without(key):return {k:v for k,v in good.items() if k!=key}
  cases=[('not batched',without('concurrency'),'job batching group'),
         ('another job\'s group',{**good,'concurrency':sync.macos_job_concurrency('unit')},'job batching group'),
         ('cancels a running main job',{**good,'concurrency':{**good['concurrency'],'cancel-in-progress':True}},'job batching group'),
         ('a slot per run',{**good,'concurrency':{**good['concurrency'],'group':good['concurrency']['group']+'-${{ github.run_id }}'}},'job batching group'),
         ('starts before Linux',without('needs'),'wait for a Linux job'),
         ('waits for nothing real',{**good,'needs':['missing']},'wait for a Linux job'),
         ('waits only for macOS',{**good,'needs':['unit-macos']},'wait for a Linux job'),
         ('matrix leg',{**good,'runs-on':'${{ matrix.os }}','strategy':{'matrix':{'os':['macos-latest']}}},'static macOS job'),
         ('templated check name',{**good,'name':'unit (${{ github.ref_name }})'},'static macOS job')]
  for label,job,message in cases:
   with self.assertRaisesRegex(ValueError,message,msg=label):sync.validate_concurrency('mixed.yml',workflow(job))
  # A gated leg reaches its group when Linux finishes, so main needs a scheduled backstop.
  on_main={**workflow(good),'on':{'pull_request':None,'push':{'branches':['main']}}}
  with self.assertRaisesRegex(ValueError,'scheduled run'):sync.validate_concurrency('mixed.yml',on_main)
  on_main['on']['schedule']=[{'cron':'1 2 * * *'}];sync.validate_concurrency('mixed.yml',on_main)
  # The old shape, one matrix over both systems, is refused.
  with self.assertRaisesRegex(ValueError,'static macOS job'):
   sync.validate_concurrency('mixed.yml',{'concurrency':sync.PR_CONCURRENCY,'jobs':{'lint':{'runs-on':'ubuntu-latest'},'unit':{'runs-on':'${{ matrix.os }}','strategy':{'matrix':{'os':['ubuntu-latest','macos-latest']}}}}})
  # An ungated macOS job is a named exception, and the exception cannot go stale.
  ungated=without('needs');ungated['concurrency']=sync.macos_job_concurrency('macos-check')
  data={'concurrency':sync.PR_CONCURRENCY,'jobs':{'unit':{'runs-on':'ubuntu-latest'},'macos-check':ungated}}
  sync.validate_concurrency('rust.yml',data)
  with self.assertRaisesRegex(ValueError,'wait for a Linux job'):sync.validate_concurrency('other.yml',data)
  data['jobs']['macos-check']={**ungated,'needs':['unit']}
  with self.assertRaisesRegex(ValueError,'stale ungated exception'):sync.validate_concurrency('rust.yml',data)
  self.assertEqual(set(sync.MACOS_UNGATED),{('rust.yml','macos-check')})
 def test_every_macos_job_in_the_repository_is_batched(self):
  # Includes workflows outside the contract (the cache warmer): any job that
  # can take a macOS runner must sit in a group that is not per run and that
  # never cancels a running main job.
  sync=load_sync('sync_all');seen={};groups=set()
  for source in sorted((ROOT/'.github/workflows').glob('*.y*ml')):
   data=yaml_load(source)
   if source.name not in sync.EXCLUDED:sync.validate_concurrency(source.name,data)
   for name in sorted(sync.macos_jobs(data)):
    job=data['jobs'][name];policy=job.get('concurrency') or data.get('concurrency');where=source.name+':'+name
    self.assertIsInstance(policy,dict,where);self.assertNotIn('run_id',policy['group'],where);self.assertNotIn('queue',policy,where)
    self.assertIn(policy.get('cancel-in-progress',False),(False,"${{ github.event_name == 'pull_request' }}"),where)
    self.assertIn('github.ref',policy['group'],where)
    groups.add((source.name if 'github.workflow' in policy['group'] else '')+policy['group']);seen[where]=job.get('needs')
  self.assertEqual(set(seen),{'macos.yml:channels-macos','macos.yml:platform-macos','rust.yml:macos-check','rust-cache.yml:warm',
   'dashboard-sessions.yml:sessions-macos','model-router.yml:installer-macos','browser-sidecar.yml:synthetic-page-macos','computer-use.yml:browser-macos'})
  # One group per workflow-level policy and one per batched job: no two
  # different macOS jobs replace each other's waiting run.
  self.assertEqual(len(groups),7)
  self.assertEqual({k:v for k,v in seen.items() if v},{'dashboard-sessions.yml:sessions-macos':['sessions'],'model-router.yml:installer-macos':['installer','mac-paths'],
   'browser-sidecar.yml:synthetic-page-macos':['synthetic-page'],'computer-use.yml:browser-macos':['browser']})
  # A new macOS job cannot enter a contract workflow unbatched.
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);shutil.copytree(ROOT/'.github/workflows',root/'.github/workflows');(root/'scripts').mkdir()
   shutil.copyfile(ROOT/'scripts/ci-contract.json',root/'scripts/ci-contract.json')
   target=root/'.github/workflows/privacy.yml';target.write_text(target.read_text().rstrip()+'\n  extra-macos:\n    runs-on: macos-latest\n    steps:\n      - run: "true"\n')
   with self.assertRaisesRegex(ValueError,'macOS batching policy'):sync.generate(root)

def load_sync(name):
 syncspec=importlib.util.spec_from_file_location(name,ROOT/'scripts/ci-contract-sync.py');sync=importlib.util.module_from_spec(syncspec);syncspec.loader.exec_module(sync)
 return sync
def yaml_load(path):
 import yaml
 return yaml.safe_load(path.read_text())
# macOS job -> the Linux jobs whose steps it runs, in this order. The macOS
# job runs every step of its twins except those marked Linux-only; shared
# checkout/toolchain/cache setup appears once. It may add `runner.os ==
# 'macOS'` steps of its own.
MIRRORS={('.github/workflows/macos.yml','channels-macos'):[('.github/workflows/rust.yml','channels'),('.github/workflows/rust.yml','phone')],
         ('.github/workflows/macos.yml','platform-macos'):[('.github/workflows/platform.yml','platform')],
         ('.github/workflows/dashboard-sessions.yml','sessions-macos'):[('.github/workflows/dashboard-sessions.yml','sessions')],
         ('.github/workflows/model-router.yml','installer-macos'):[('.github/workflows/model-router.yml','installer')],
         ('.github/workflows/browser-sidecar.yml','synthetic-page-macos'):[('.github/workflows/browser-sidecar.yml','synthetic-page')],
         ('.github/workflows/computer-use.yml','browser-macos'):[('.github/workflows/computer-use.yml','browser')]}
# macOS job -> the job-level condition it may carry: a Linux job of its own
# workflow that decides from the pull request's diff whether the macOS leg
# is needed (docs/ci/macos-batching.md, "Path filters").
MACOS_GATES={('.github/workflows/model-router.yml','installer-macos'):('mac-paths',"needs.mac-paths.outputs.macos == 'true'")}
LINUX_ONLY="runner.os == 'Linux'";MACOS_ONLY="runner.os == 'macOS'"
ALLOWED_STEP_IF={None,'always()','success()',LINUX_ONLY,MACOS_ONLY}
def mirror_drift(contract):
 """Differences between each macOS job and its Linux twin(s); [] when they agree."""
 workflows=contract['workflows'];drift=[]
 def row(step):
  if 'command_id' in step:
   body=contract['commands'][step['command_id']]
   key=('run',body['body'],body['shell'])
  else:key=('uses',step['uses'],json.dumps(step.get('with',{}),sort_keys=True).replace('ubuntu-latest','macos-latest'))
  return key+(json.dumps(step.get('env',{}),sort_keys=True),step.get('working-directory','.'),step.get('if'))
 for (mac_path,mac_name),twins in MIRRORS.items():
  mac=workflows[mac_path]['jobs'][mac_name];linux=[workflows[p]['jobs'][n] for p,n in twins]
  def runner(job):
   # A Linux twin may keep a one-entry matrix so its check ids keep their suffix.
   rows=ci.matrices(job)
   return ci.resolve(job['runs-on'],{'matrix.'+k:v for k,v in rows[0].items()}) if len(rows)==1 else None
  def display(job,key):
   # GitHub's default for an unnamed matrix job: `<job id> (<values>)`.
   values=ci.matrices(job)[0]
   return ci.resolve(job['name'],{'matrix.'+k:v for k,v in values.items()}) if 'name' in job else key+(' ('+', '.join(str(v) for v in values.values())+')' if values else '')
  gate=MACOS_GATES.get((mac_path,mac_name))
  if gate and (gate[0] not in mac.get('needs',[]) or runner(workflows[mac_path]['jobs'].get(gate[0],{'runs-on':''}))!='ubuntu-latest'):
   drift.append(mac_name+': path gate must be a Linux job it needs: '+gate[0])
  for job,os_name,allowed in [(mac,'macos-latest',gate[1] if gate else None)]+[(j,'ubuntu-latest',None) for j in linux]:
   if job.get('if')!=allowed or runner(job)!=os_name:drift.append('job must run only on '+os_name+': '+str(job.get('name')))
  expected=[]
  for j in linux:
   for s in j['steps']:
    if s.get('if')==LINUX_ONLY:continue
    r=row(s)
    if r[0]=='uses' and r[1].split('@')[0] in ('actions/checkout','dtolnay/rust-toolchain','Swatinem/rust-cache') and r in expected:continue
    expected.append(r)
  # A macOS-only step the Linux twin also declares (it never runs there) is
  # mirrored like any other; one only the macOS job has is its own.
  actual=[r for r in (row(s) for s in mac['steps']) if r[-1]!=MACOS_ONLY or r in expected]
  if actual!=expected:
   first=next((i for i,(a,b) in enumerate(zip(actual,expected)) if a!=b),min(len(actual),len(expected)))
   drift.append(mac_name+': steps differ from '+', '.join(n for _,n in twins)+' at step '+str(first))
  for j in linux:
   for key in ('env','timeout-minutes'):
    if j.get(key)!=mac.get(key):drift.append(mac_name+': job '+key+' differs')
  prefix=mac['name'].split(' (')[0]
  if display(mac,mac_name)!=prefix+' (macos-latest)' or display(linux[0],twins[0][1])!=prefix+' (ubuntu-latest)':drift.append(mac_name+': check names must be <job> (<runner>)')
 return drift
if __name__=='__main__':unittest.main()
