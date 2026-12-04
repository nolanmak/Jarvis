#!/usr/bin/env python3
"""Hosted CI policy tests; no credentials, builds, or network."""
import base64, copy, hashlib, importlib.util, json, subprocess, unittest
from unittest.mock import patch
from pathlib import Path
ROOT=Path(__file__).resolve().parents[2]
spec=importlib.util.spec_from_file_location('hosted',ROOT/'scripts/autoship-hosted-ci.py')
hosted=importlib.util.module_from_spec(spec);spec.loader.exec_module(hosted)
class PolicyTests(unittest.TestCase):
 def contract(self):
  return {'workflows':{'.github/workflows/test.yml':{'role':'validation','events':{'pull_request':None,'push':{'branches':['main']}},'jobs':{'tests':{'name':'tests (${{ matrix.os }})','runs-on':'${{ matrix.os }}','strategy':{'matrix':{'os':['ubuntu-latest','macos-latest']}}},'privacy':{'runs-on':'ubuntu-latest'},'node-release':{'runs-on':'ubuntu-latest'}}}}}
 def test_required_linux_matrix_only(self):
  self.assertEqual(hosted.expected_jobs(self.contract(),['src/a.rs'],'pull_request'),{'.github/workflows/test.yml':{'tests (ubuntu-latest)','privacy','node-release'}})
 def test_paths_select_missing_workflow_before_it_exists_remotely(self):
  c=self.contract();c['workflows']['.github/workflows/test.yml']['events']['pull_request']={'paths':['src/**','!src/docs/**']}
  self.assertTrue(hosted.expected_jobs(c,['src/a.rs'],'pull_request'))
  self.assertFalse(hosted.expected_jobs(c,['src/docs/a.md'],'pull_request'))
 def test_main_only_uses_push_workflows(self):
  c=self.contract();del c['workflows']['.github/workflows/test.yml']['events']['push']
  self.assertFalse(hosted.expected_jobs(c,[],'push'))
 def test_unknown_runner_or_expression_holds(self):
  for runner in ['self-hosted','windows-latest','${{ inputs.runner }}']:
   c=self.contract();c['workflows']['.github/workflows/test.yml']['jobs']['privacy']['runs-on']=runner
   with self.assertRaises(ValueError):hosted.expected_jobs(c,[],'pull_request')
 def test_only_linux_job_conditions_hold(self):
  c=self.contract();jobs=c['workflows']['.github/workflows/test.yml']['jobs']
  jobs['mac']={'runs-on':'macos-latest','needs':['privacy'],'if':"needs.privacy.outputs.macos == 'true'"}
  self.assertEqual(hosted.expected_jobs(c,['src/a.rs'],'pull_request'),{'.github/workflows/test.yml':{'tests (ubuntu-latest)','privacy','node-release'}})
  jobs['privacy']['if']='always()'
  with self.assertRaises(ValueError):hosted.expected_jobs(c,['src/a.rs'],'pull_request')
 def test_missing_pending_skipped_cancelled_and_neutral_never_pass(self):
  for status,conclusion in [('queued',None),('in_progress',None),('completed','skipped'),('completed','cancelled'),('completed','neutral')]:
   state,failures=hosted.job_verdict({'tests'},[{'id':1,'name':'tests','status':status,'conclusion':conclusion}])
   self.assertEqual(state,'pending',(status,conclusion))
  self.assertEqual(hosted.job_verdict({'tests'},[])[0],'pending')
 def test_success_and_real_failure(self):
  for conclusion,state in [('success','passed'),('failure','failed'),('timed_out','failed'),('action_required','pending')]:
   self.assertEqual(hosted.job_verdict({'tests'},[{'id':1,'name':'tests','status':'completed','conclusion':conclusion}])[0],state)
 def test_rerun_does_not_reuse_old_success(self):
  jobs=[{'id':1,'name':'tests','status':'completed','conclusion':'success'},{'id':2,'name':'tests','status':'queued','conclusion':None}]
  self.assertEqual(hosted.job_verdict({'tests'},jobs)[0],'pending')
 def test_mac_failure_does_not_gate_linux(self):
  jobs=[{'id':1,'name':'tests','status':'completed','conclusion':'success'},{'id':2,'name':'mac','status':'completed','conclusion':'failure'}]
  self.assertEqual(hosted.job_verdict({'tests'},jobs)[0],'passed')
 def test_run_must_match_repository_head_event_and_workflow(self):
  run={'id':1,'head_sha':'a'*40,'event':'pull_request','path':'.github/workflows/test.yml','repository':{'full_name':'o/r'}}
  self.assertTrue(hosted.run_matches(run,'o/r','a'*40,'pull_request','.github/workflows/test.yml'))
  for key,value in [('head_sha','b'*40),('event','push'),('path','.github/workflows/spoof.yml'),('repository',{'full_name':'evil/r'})]:
   changed=copy.deepcopy(run);changed[key]=value
   self.assertFalse(hosted.run_matches(changed,'o/r','a'*40,'pull_request','.github/workflows/test.yml'))
 def test_repository_identity_is_case_insensitive(self):
  run={'id':1,'head_sha':'a'*40,'event':'pull_request','path':'.github/workflows/test.yml','repository':{'full_name':'NolanMak/Jarvis'}}
  self.assertTrue(hosted.run_matches(run,'nolanmak/jarvis','a'*40,'pull_request','.github/workflows/test.yml'))
 def test_transferred_repository_alias_matches_runs(self):
  # The repo moved to Ship-Systems; the controller's canonical name stays nolanmak/jarvis.
  run={'id':1,'head_sha':'a'*40,'event':'push','path':'.github/workflows/test.yml','repository':{'full_name':'Ship-Systems/Jarvis'}}
  self.assertFalse(hosted.run_matches(run,'nolanmak/jarvis','a'*40,'push','.github/workflows/test.yml'))
  self.assertTrue(hosted.run_matches(run,'nolanmak/jarvis','a'*40,'push','.github/workflows/test.yml',('ship-systems/jarvis',)))
  run['repository']={'full_name':'evil/jarvis'}
  self.assertFalse(hosted.run_matches(run,'nolanmak/jarvis','a'*40,'push','.github/workflows/test.yml',('ship-systems/jarvis',)))
 def test_run_path_ref_suffix_is_not_a_workflow_identity(self):
  self.assertFalse(hosted.run_matches({'id':1,'head_sha':'a'*40,'event':'pull_request','path':'.github/workflows/test.yml@evil','repository':{'full_name':'o/r'}},'o/r','a'*40,'pull_request','.github/workflows/test.yml'))
class EvidenceTests(unittest.TestCase):
 def setUp(self):
  self.head='a'*40;self.base='b'*40
  self.path='.github/workflows/test.yml'
  self.contract=PolicyTests().contract()
  self.contract['workflows'][self.path]['sha256']=hashlib.sha256(b'policy').hexdigest()
  self.request={'repository':'o/r','pr':7,'contract':self.contract,'policy_files':{}}
  self.pull={'head':{'sha':self.head},'base':{'sha':self.base,'ref':'main','repo':{'full_name':'o/r'}},'state':'open','changed_files':1}
  self.runs=[{'id':10,'run_attempt':1,'status':'in_progress','head_sha':self.head,'head_branch':'branch','event':'pull_request','path':self.path,'repository':{'full_name':'o/r'},'pull_requests':[{'number':7}]}]
  self.jobs=[{'id':i,'run_id':10,'run_attempt':1,'head_sha':self.head,'name':name,'status':'completed','conclusion':'success'} for i,name in enumerate(['tests (ubuntu-latest)','privacy','node-release'],1)]
  self.required=[{'name':'privacy','state':'SUCCESS'},{'name':'node-release','state':'SUCCESS'}]
  self.after=None;self.policy=b'policy';self.files=[{'filename':'src/a.rs'}]
  self.calls=[];self.trees={};self.blobs={};self.truncated=False
  fixture=self
  class API:
   binary='fake-gh'
   def api(self,endpoint):
    fixture.calls.append(endpoint)
    if '/pulls/' in endpoint and not endpoint.endswith('/files'):
     n=sum('/pulls/' in e and not e.endswith('/files') for e in fixture.calls)
     return fixture.after if n>1 and fixture.after is not None else fixture.pull
    if '/git/trees/' in endpoint:
     ref=endpoint.split('/git/trees/',1)[1].split('?',1)[0]
     if ref not in fixture.trees:raise ValueError('GitHub evidence unavailable')
     return {'truncated':fixture.truncated,'tree':[{'path':p,'type':'blob','sha':b} for p,b in fixture.trees[ref].items()]+[{'path':'src','type':'tree','sha':'9'*40}]}
    if '/contents/' in endpoint:
     path,ref=endpoint.split('/contents/',1)[1].split('?ref=')
     blob=fixture.trees.get(ref,{}).get(path)
     if blob:return {'type':'file','encoding':'base64','sha':blob,'content':base64.b64encode(fixture.blobs[blob]).decode()}
     return {'type':'file','encoding':'base64','content':base64.b64encode(fixture.policy).decode()}
    if endpoint.endswith('/branches/main'):return {'commit':{'sha':getattr(fixture,'main_tip',fixture.head)}}
    if '/compare/' in endpoint:return getattr(fixture,'compare',{'status':'diverged','behind_by':1})
    raise AssertionError(endpoint)
   def pages(self,endpoint,key=None):
    fixture.calls.append(endpoint)
    if endpoint.endswith('/files'):return fixture.files
    if '/commits/' in endpoint:return fixture.files
    if '/workflows/' in endpoint or '/actions/runs?' in endpoint:return fixture.runs
    if '/jobs?' in endpoint:return fixture.jobs
    raise AssertionError(endpoint)
  self.api=API()
 def evaluate(self,cache=None):
  with patch.object(hosted.subprocess,'run',return_value=subprocess.CompletedProcess([],0,json.dumps(self.required),'')):
   return hosted.evaluate(self.request,self.api,cache)
 def test_immutable_reads_are_cached_by_commit_and_completed_attempt(self):
  # Ratebudget: policy bytes at a commit SHA, a PR's diff at an exact
  # head/base pair, and the jobs of a completed run attempt never change.
  self.runs[0]['status']='completed'
  cache=hosted.Cache({})
  self.assertEqual(self.evaluate(cache)['state'],'passed')
  self.assertTrue(any('/contents/' in c for c in self.calls))
  self.calls=[]
  again=hosted.Cache(dict(cache.updates))
  self.assertEqual(self.evaluate(again)['state'],'passed')
  self.assertFalse([c for c in self.calls if '/contents/' in c or c.endswith('/files') or '/jobs?' in c],self.calls)
  # Fresh identity reads remain: PR, run inventory, and the re-check.
  self.assertTrue(any('/actions/runs?' in c for c in self.calls))
  self.assertEqual(sum('/pulls/7' in c for c in self.calls),2)
  self.assertEqual(again.updates,{})
 def test_policy_bytes_shared_by_many_commits_are_read_once(self):
  # #2929: every open PR head and base carries the same workflow files. One
  # tree listing per commit names their blobs; a blob is read once.
  good,bad='1'*40,'2'*40;self.blobs={good:b'policy',bad:b'edited'}
  self.trees={self.head:{self.path:good},self.base:{self.path:good}}
  known={}
  def observe():
   self.calls=[];cache=hosted.Cache(known);result=self.evaluate(cache);known.update(cache.updates);return result
  self.assertEqual(observe()['state'],'passed')
  self.assertEqual(sum('/contents/' in c for c in self.calls),1,self.calls)
  self.assertEqual(sum('/git/trees/' in c for c in self.calls),2,self.calls)
  # A new head with the same files costs one listing and no file read.
  self.head='c'*40;self.pull['head']['sha']=self.head;self.trees[self.head]={self.path:good}
  for row in self.runs+self.jobs:row['head_sha']=self.head
  self.assertEqual(observe()['state'],'passed')
  self.assertFalse([c for c in self.calls if '/contents/' in c],self.calls)
  self.assertEqual(sum('/git/trees/' in c for c in self.calls),1,self.calls)
  # Seen again, it costs neither.
  observe()
  self.assertFalse([c for c in self.calls if '/contents/' in c or '/git/trees/' in c],self.calls)
  # A head that edits the file has another blob: it is read and refused.
  self.head='d'*40;self.pull['head']['sha']=self.head;self.trees[self.head]={self.path:bad}
  with self.assertRaisesRegex(ValueError,'policy changed'):observe()
 def git_checkout(self,policy):
  import tempfile
  root=tempfile.mkdtemp();self.addCleanup(__import__('shutil').rmtree,root)
  run=lambda *a:subprocess.run(['git','-C',root,*a],check=True,capture_output=True,text=True).stdout.strip()
  run('init','-q');Path(root,'.github/workflows').mkdir(parents=True)
  Path(root,self.path).write_bytes(policy)
  run('add','-A');run('-c','user.name=F','-c','user.email=f@example.invalid','commit','-qm','policy')
  return root,run('rev-parse','HEAD')
 def evaluate_with_git(self,cache=None):
  real=subprocess.run
  def fake(args,*a,**k):
   if args[0]=='git':return real(args,*a,**k)
   return subprocess.CompletedProcess([],0,json.dumps(self.required),'')
  with patch.object(hosted.subprocess,'run',side_effect=fake):
   return hosted.evaluate(self.request,self.api,cache)
 def test_policy_bytes_at_a_local_commit_are_read_from_git(self):
  # A new process and a new head with the same files make no contents or
  # tree reads when the controller's checkout has the commits.
  root,commit=self.git_checkout(b'policy')
  self.request['git_dir']=root;self.head=self.base=commit
  self.pull['head']['sha']=self.pull['base']['sha']=commit
  for row in self.runs+self.jobs:row['head_sha']=commit
  for _ in range(2):
   self.calls=[]
   self.assertEqual(self.evaluate_with_git(hosted.Cache({}))['state'],'passed')
   self.assertFalse([c for c in self.calls if '/contents/' in c or '/git/trees/' in c],self.calls)
 def test_local_policy_bytes_are_still_hashed(self):
  root,commit=self.git_checkout(b'edited')
  self.request['git_dir']=root;self.head=self.base=commit;self.pull['head']['sha']=self.pull['base']['sha']=commit
  with self.assertRaisesRegex(ValueError,'policy changed'):self.evaluate_with_git(hosted.Cache({}))
  self.assertFalse([c for c in self.calls if '/contents/' in c],self.calls)
 def test_commit_missing_locally_falls_back_to_the_api(self):
  root,commit=self.git_checkout(b'policy')
  self.request['git_dir']=root
  self.assertEqual(self.evaluate_with_git(hosted.Cache({}))['state'],'passed')
  self.assertEqual(sum('/contents/' in c for c in self.calls),2,self.calls)
 def test_unusable_tree_listing_falls_back_to_reading_each_file(self):
  good='1'*40;self.blobs={good:b'policy'}
  self.trees={self.head:{self.path:good},self.base:{self.path:good}};self.truncated=True
  cache=hosted.Cache({})
  self.assertEqual(self.evaluate(cache)['state'],'passed')
  self.assertEqual(sum('/contents/' in c for c in self.calls),2,self.calls)
  self.assertFalse([k for k in cache.updates if k.startswith(('policytree:','blob:'))])
 def test_held_verdict_costs_one_identity_read_while_the_pr_is_unchanged(self):
  # #2929: inside the controller's backoff an unfinished verdict stands for
  # the exact head and base it was read at. Only the PR identity is read.
  self.jobs[0]['status']='in_progress'
  first=self.evaluate()
  self.assertEqual((first['state'],first['base']),('pending',self.base))
  self.request['held']={'head':self.head,'base':self.base,'result':first};self.calls=[]
  again=self.evaluate()
  self.assertEqual(self.calls,['repos/o/r/pulls/7'])
  self.assertEqual((again['state'],again['reused']),('pending',True))
  # A moved head or base, or a green verdict, is always read in full.
  for held in [{'head':'c'*40,'base':self.base,'result':first},{'head':self.head,'base':'c'*40,'result':first},
               {'head':self.head,'base':self.base,'result':{**first,'state':'passed'}},'junk']:
   self.request['held']=held;self.calls=[]
   self.assertNotIn('reused',self.evaluate())
   self.assertGreater(len(self.calls),1)
 def test_requests_use_the_current_repository_name_and_keys_the_canonical_one(self):
  # #2929: after a transfer the canonical name keeps stored state valid,
  # while requests go to the name GitHub now serves.
  self.request.update(repository='old/r',aliases=['o/r'],api_repository='o/r')
  cache=hosted.Cache({})
  with patch.object(hosted.subprocess,'run',return_value=subprocess.CompletedProcess([],0,json.dumps(self.required),'')) as run:
   self.assertEqual(hosted.evaluate(self.request,self.api,cache)['state'],'passed')
  self.assertTrue(all(c.startswith('repos/o/r/') for c in self.calls),self.calls)
  self.assertIn('o/r',run.call_args[0][0])
  self.assertTrue(all(':old/r:' in k for k in cache.updates),list(cache.updates))
  self.request['api_repository']='evil/r'
  with self.assertRaisesRegex(ValueError,'invalid repository'):self.evaluate()
 def test_cached_policy_hash_still_refuses_a_changed_policy(self):
  cache=hosted.Cache({})
  self.evaluate(cache)
  self.contract['workflows'][self.path]['sha256']=hashlib.sha256(b'other').hexdigest()
  with self.assertRaisesRegex(ValueError,'policy changed'):self.evaluate(hosted.Cache(dict(cache.updates)))
 def test_incomplete_run_jobs_are_never_cached(self):
  for status,job_status in [('in_progress','completed'),('completed','in_progress')]:
   self.setUp();self.runs[0]['status']=status;self.jobs[0]['status']=job_status
   cache=hosted.Cache({});self.evaluate(cache)
   self.assertFalse([k for k in cache.updates if k.startswith('jobs:')],(status,job_status))
 def test_non_commit_ref_is_never_cached(self):
  cache=hosted.Cache({})
  self.assertIsNone(cache.key('contents','o/r','main','x'))
  self.assertIsNotNone(cache.key('contents','o/r',self.head,'x'))
 def test_multiple_workflows_share_one_fresh_run_inventory(self):
  other='.github/workflows/other.yml'
  self.contract['workflows'][other]=copy.deepcopy(self.contract['workflows'][self.path])
  self.runs.append({**self.runs[0],'id':11,'path':other})
  original=self.api.pages
  def pages(endpoint,key=None):
   if '/jobs?' in endpoint and '/11/' in endpoint:
    self.calls.append(endpoint)
    return [{**j,'id':j['id']+10,'run_id':11} for j in self.jobs]
   if '/actions/runs?' in endpoint:
    self.calls.append(endpoint)
    return self.runs
   return original(endpoint,key)
  self.api.pages=pages
  evidence=self.evaluate()
  self.assertEqual(evidence['state'],'passed')
  self.assertEqual(len(evidence['receipts']),2)
  inventories=[c for c in self.calls if '/runs?' in c and '/jobs?' not in c]
  self.assertEqual(inventories,[f'repos/o/r/actions/runs?head_sha={self.head}&event=pull_request'])

 def test_complete_current_head_passes(self):
  evidence=self.evaluate();self.assertEqual(evidence['state'],'passed');self.assertEqual(evidence['head'],self.head)
  self.assertEqual(len(evidence['receipts']),1)
 def test_absent_workflow_or_job_holds(self):
  self.runs=[];self.assertEqual(self.evaluate()['state'],'pending')
  self.setUp();self.jobs.pop();self.assertEqual(self.evaluate()['state'],'pending')
 def test_wrong_pr_or_head_never_adopts_green(self):
  for field,value in [('head_sha','c'*40),('pull_requests',[{'number':8}])]:
   self.setUp();self.runs[0][field]=value;self.assertEqual(self.evaluate()['state'],'pending')
 def test_newest_run_pending_supersedes_old_green(self):
  self.runs.append({**self.runs[0],'id':11});self.jobs=[]
  self.assertEqual(self.evaluate()['state'],'pending')
 def test_failure_retains_job_id_for_repair_logs(self):
  self.jobs[0]['conclusion']='failure'
  evidence=self.evaluate();self.assertEqual(evidence['state'],'failed');self.assertEqual(evidence['failures'][0]['job'],1)
 def test_explicitly_required_macos_still_blocks(self):
  self.required.append({'name':'platform (macos-latest)','state':'PENDING'})
  self.assertEqual(self.evaluate()['state'],'pending')
 def test_head_or_base_change_during_observation_holds(self):
  for side in ['head','base']:
   self.setUp();self.after=copy.deepcopy(self.pull);self.after[side]['sha']='c'*40
   with self.assertRaisesRegex(ValueError,'moved'):self.evaluate()
 def test_policy_changes_in_either_merge_parent_hold(self):
  self.policy=b'weakened'
  with self.assertRaisesRegex(ValueError,'policy changed'):self.evaluate()
 def test_truncated_changed_paths_hold(self):
  self.pull['changed_files']=2
  with self.assertRaisesRegex(ValueError,'incomplete'):self.evaluate()
 def test_renamed_old_path_is_in_applicability(self):
  self.files=[{'filename':'docs/a.md','previous_filename':'src/a.rs'}]
  self.contract['workflows'][self.path]['events']['pull_request']={'paths':['src/**']}
  self.assertEqual(self.evaluate()['state'],'passed')
 def test_main_uses_exact_push_head_without_local_build(self):
  self.request.update(pr=None,head=self.head)
  self.runs[0].update(event='push',head_branch='main')
  self.assertEqual(self.evaluate()['state'],'passed')
 def test_main_ancestor_evidence_is_readable_but_diverged_is_not(self):
  # Auto-ship reads a recent main commit while the tip's run is pending.
  self.request.update(pr=None,head=self.head)
  self.runs[0].update(event='push',head_branch='main')
  self.main_tip='d'*40;self.compare={'status':'ahead','ahead_by':2,'behind_by':0}
  self.assertEqual(self.evaluate()['state'],'passed')
  self.assertTrue(any(f'/compare/{self.head}...{self.main_tip}' in c for c in self.calls))
  for compare in [{'status':'diverged','ahead_by':1,'behind_by':1},{'status':'behind','ahead_by':0,'behind_by':3}]:
   self.compare=compare;self.calls=[]
   with self.assertRaisesRegex(ValueError,'main source moved'):self.evaluate()
 def test_main_ancestry_between_exact_commits_is_read_once(self):
  # #2909: whether one exact commit is a first-parent ancestor of another
  # never changes, so the comparison is made once per (commit, main tip).
  self.request.update(pr=None,head=self.head)
  self.runs[0].update(event='push',head_branch='main')
  self.main_tip='d'*40;self.compare={'status':'ahead','ahead_by':2,'behind_by':0}
  cache=hosted.Cache({})
  self.assertEqual(self.evaluate(cache)['state'],'passed')
  self.assertEqual(sum('/compare/' in c for c in self.calls),1,self.calls)
  known=dict(cache.updates);self.calls=[]
  self.assertEqual(self.evaluate(hosted.Cache(known))['state'],'passed')
  self.assertFalse([c for c in self.calls if '/compare/' in c],self.calls)
  # The tip is still read fresh, and a moved tip is compared again.
  self.assertEqual(sum(c.endswith('/branches/main') for c in self.calls),2)
  self.main_tip='e'*40;self.calls=[]
  self.evaluate(hosted.Cache(known))
  self.assertEqual(sum('/compare/' in c for c in self.calls),1,self.calls)
  # A commit that is not on main is never remembered as one.
  self.compare={'status':'diverged','ahead_by':1,'behind_by':1};self.main_tip='f'*40
  refused=hosted.Cache({})
  with self.assertRaisesRegex(ValueError,'main source moved'):self.evaluate(refused)
  self.assertFalse([k for k in refused.updates if k.startswith('onmain:')])
 def test_pending_main_commit_costs_a_bounded_number_of_reads_per_observation(self):
  # #2909: observing the same pending main commit again re-reads only what
  # can change: main's tip (before and after), its runs and their jobs.
  self.request.update(pr=None,head=self.head)
  self.runs[0].update(event='push',head_branch='main');self.jobs[0]['status']='in_progress'
  self.main_tip='d'*40;self.compare={'status':'ahead','ahead_by':2,'behind_by':0}
  known={};counts=[]
  for _ in range(6):
   self.calls=[];cache=hosted.Cache(known)
   self.assertEqual(self.evaluate(cache)['state'],'pending')
   known.update(cache.updates);counts.append(len(self.calls))
  self.assertTrue(all(count<=4 for count in counts[1:]),counts)
 def test_evidence_reports_whether_a_run_can_still_change(self):
  # #2909: the controller re-polls a commit only while a run is unfinished.
  self.request.update(pr=None,head=self.head)
  self.runs[0].update(event='push',head_branch='main')
  self.assertIs(self.evaluate()['active'],True)
  self.runs[0]['status']='completed'
  self.assertIs(self.evaluate()['active'],False)
  self.jobs[0]['conclusion']='cancelled'
  cancelled=self.evaluate()
  self.assertEqual((cancelled['state'],cancelled['active']),('pending',False))
  self.runs=[]
  absent=self.evaluate()
  self.assertEqual((absent['state'],absent['active']),('pending',False))
 def test_main_path_filtered_workflow_can_be_absent(self):
  self.request.update(pr=None,head=self.head)
  self.runs[0].update(event='push',head_branch='main')
  c=self.contract['workflows'];c['.github/workflows/conditional.yml']={'sha256':hashlib.sha256(b'policy').hexdigest(),'role':'validation','events':{'push':{'paths':['other/**']}},'jobs':{'extra':{'runs-on':'ubuntu-latest'}}}
  original=self.api.pages
  self.api.pages=lambda endpoint,key=None: [] if '/conditional.yml/' in endpoint else original(endpoint,key)
  self.assertEqual(self.evaluate()['state'],'passed')
 def test_main_ignores_no_failure_from_an_actual_conditional_run(self):
  self.request.update(pr=None,head=self.head)
  self.runs[0].update(event='push',head_branch='main')
  self.contract['workflows'][self.path]['events']['push']['paths']=['other/**']
  # Mandatory checks remain in a separate unconditional workflow.
  self.contract['workflows']['.github/workflows/release.yml']=copy.deepcopy(self.contract['workflows'][self.path])
  self.contract['workflows']['.github/workflows/release.yml']['events']['push']={}
  self.jobs[0]['conclusion']='failure'
  self.assertEqual(self.evaluate()['state'],'failed')
 def test_workflow_queued_for_macos_does_not_block_current_linux_success(self):
  self.runs[0]['status']='queued'
  self.assertEqual(self.evaluate()['state'],'passed')
 def test_queued_macos_only_rerun_keeps_linux_informational_independence(self):
  self.runs[0].update(run_attempt=2,status='queued')
  self.jobs.append({'id':99,'run_id':10,'run_attempt':2,'head_sha':self.head,'name':'tests (macos-latest)','status':'queued','conclusion':None})
  self.assertEqual(self.evaluate()['state'],'passed')
 def test_queued_rerun_cannot_reuse_previous_green_jobs(self):
  self.runs[0].update(run_attempt=2,status='queued')
  self.assertEqual(self.evaluate()['state'],'pending')
 def test_job_head_and_attempt_are_bound(self):
  for key,value in [('head_sha','c'*40),('run_attempt',2)]:
   self.setUp();self.jobs[0][key]=value
   with self.assertRaisesRegex(ValueError,'identity'):self.evaluate()
 def test_mismatched_job_run_holds(self):
  self.jobs[0]['run_id']=99
  with self.assertRaisesRegex(ValueError,'identity'):self.evaluate()

class RateLimitTests(unittest.TestCase):
 def test_rate_limit_is_deferred_evidence_never_a_failure(self):
  limited=subprocess.CompletedProcess([],1,'','gh: API rate limit exceeded for user ID 1. (HTTP 403)')
  with patch.object(hosted.subprocess,'run',return_value=limited):
   with self.assertRaisesRegex(ValueError,'rate limit.*deferred'):
    hosted.GitHub('fake-gh').api('repos/o/r/pulls/7')
  request={'gh':'fake-gh','repository':'o/r','pr':7,'contract':{},'policy_files':{}}
  import io,contextlib
  out=io.StringIO()
  with patch.object(hosted.subprocess,'run',return_value=limited),patch.object(hosted.sys,'stdin',io.StringIO(json.dumps(request))),contextlib.redirect_stdout(out):
   hosted.main()
  result=json.loads(out.getvalue())
  self.assertEqual(result['state'],'unknown')
  self.assertIn('deferred',result['reason'])

class CallCountTests(unittest.TestCase):
 def test_every_request_is_counted_and_reported(self):
  # #2929: the controller budgets the worker by what the reader spent.
  gh=hosted.GitHub('fake-gh')
  with patch.object(hosted.subprocess,'run',return_value=subprocess.CompletedProcess([],0,'{"workflow_runs":[],"total_count":0}','')):
   gh.api('x');gh.pages('y?z=1','workflow_runs')
  self.assertEqual(gh.calls,2)
  import io,contextlib
  out=io.StringIO()
  with patch.object(hosted.sys,'stdin',io.StringIO(json.dumps({'gh':'fake-gh','repository':'o/r','pr':7}))),contextlib.redirect_stdout(out):
   with patch.object(hosted.subprocess,'run',return_value=subprocess.CompletedProcess([],1,'','boom')):hosted.main()
  self.assertEqual(json.loads(out.getvalue())['calls'],1)
class RunInventoryPaginationTests(unittest.TestCase):
 def test_filtered_search_limit_and_incomplete_inventory_hold(self):
  for total,rows in [(1001,100),(101,99),(99,100)]:
   with self.subTest(total=total,rows=rows):
    api=hosted.GitHub('fake-gh')
    api.api=lambda endpoint: {'total_count':total,'workflow_runs':[{'id':i+1} for i in range(rows)]}
    with self.assertRaisesRegex(ValueError,'inventory|pagination'):
     api.pages('repos/o/r/actions/runs?head_sha='+'a'*40,'workflow_runs')
 def test_oversized_and_invalid_counts_stop_after_one_request(self):
  for total in [1001,-1,True,None,'1']:
   with self.subTest(total=total):
    api=hosted.GitHub('fake-gh');calls=[]
    def page(endpoint):
     calls.append(endpoint)
     return {'total_count':total,'workflow_runs':[{'id':i+1} for i in range(100)]}
    api.api=page
    with self.assertRaisesRegex(ValueError,'inventory'):
     api.pages('repos/o/r/actions/runs?head_sha='+'a'*40,'workflow_runs')
    self.assertEqual(len(calls),1)
 def test_changed_count_or_duplicate_run_between_pages_holds(self):
  for changed in [True,False]:
   with self.subTest(changed_count=changed):
    api=hosted.GitHub('fake-gh')
    def page(endpoint):
     first=endpoint.endswith('page=1')
     return {'total_count':101 if first or not changed else 102,
             'workflow_runs':[{'id':i+1} for i in range(100)] if first else [{'id':1}]}
    api.api=page
    with self.assertRaisesRegex(ValueError,'inventory'):
     api.pages('repos/o/r/actions/runs?head_sha='+'a'*40,'workflow_runs')
 def test_empty_and_exact_search_ceiling_are_complete(self):
  for total in [0,1000]:
   with self.subTest(total=total):
    api=hosted.GitHub('fake-gh');calls=[]
    def page(endpoint):
     calls.append(endpoint);start=(len(calls)-1)*100
     return {'total_count':total,'workflow_runs':[{'id':i+1} for i in range(start,min(start+100,total))]}
    api.api=page
    self.assertEqual(len(api.pages('repos/o/r/actions/runs?head_sha='+'a'*40,'workflow_runs')),total)
    self.assertEqual(len(calls),max(1,total//100))
 def test_complete_inventory_uses_all_pages(self):
  api=hosted.GitHub('fake-gh');calls=[]
  def page(endpoint):
   calls.append(endpoint)
   first=endpoint.endswith('page=1')
   return {'total_count':101,'workflow_runs':[{'id':i+1} for i in range(100)] if first else [{'id':101}]}
  api.api=page
  self.assertEqual(len(api.pages('repos/o/r/actions/runs?head_sha='+'a'*40,'workflow_runs')),101)
  self.assertEqual(len(calls),2)

class WorkflowSecurityTests(unittest.TestCase):
 def test_all_pr_and_push_validation_jobs_are_read_only_and_secret_free(self):
  import yaml
  contract=json.loads((ROOT/'scripts/ci-contract.json').read_text())
  for path,row in contract['workflows'].items():
   workflow=yaml.safe_load((ROOT/path).read_text())
   events=workflow.get('on',workflow.get(True,{}))
   if not any(e in events for e in ['pull_request','push','pull_request_target']):continue
   raw=(ROOT/path).read_text()
   self.assertNotRegex(raw,r'\$\{\{\s*secrets(?:\.|\[)',path)
   self.assertNotIn('pull_request_target',events,path)
   self.assertTrue(all(v=='read' or v=='none' for v in workflow.get('permissions',{}).values()),path)
   for job in workflow['jobs'].values():
    self.assertTrue(all(v=='read' or v=='none' for v in job.get('permissions',{}).values()),path)
    for step in job.get('steps',[]):
     if step.get('uses','').startswith('actions/checkout@'):
      self.assertIs(step['with']['persist-credentials'],False,path)
if __name__=='__main__':unittest.main()
