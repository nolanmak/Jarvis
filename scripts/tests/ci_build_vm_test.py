"""No VM/model calls: controller binding, real lock inheritance, and mocked launch boundary."""
import fcntl,hashlib,importlib.util,json,os,stat,subprocess,tempfile,unittest
from pathlib import Path
from unittest.mock import patch
ROOT=Path(__file__).resolve().parents[2]
spec=importlib.util.spec_from_file_location('ci_vm',ROOT/'scripts/ci-build-vm.py');adapter=importlib.util.module_from_spec(spec);spec.loader.exec_module(adapter)
vm=adapter.vm
class AdapterTests(unittest.TestCase):
 def fixture(self,root):
  for name in ['workspace','state','scratch','objects']:(root/name).mkdir(mode=0o700)
  for name,data in [('runner',b'controller runner'),('contract',b'{"version":1}')]:
   (root/name).write_bytes(data);(root/name).chmod(0o600)
  lock=root/'disk-build.lock';fd=os.open(lock,os.O_RDWR|os.O_CREAT,0o600);fcntl.flock(fd,fcntl.LOCK_EX)
  self.addCleanup(os.close,fd);info=os.fstat(fd)
  return {'version':1,'operation':'plan','runtime_config':str(root/'runtime.json'),'workspace':str(root/'workspace'),
   'state':str(root/'state'),'scratch':str(root/'scratch'),'git_objects':str(root/'objects'),
   'runner':str(root/'runner'),'contract':str(root/'contract'),'head':'a'*40,'base':'b'*40,'build_cache':None,
   'storage':{'fd':fd,'fds':[fd],'path':str(lock),'device':info.st_dev,'inode':info.st_ino,'floor_bytes':0}}
 def test_plan_probe_is_only_dispatched_inside_vm_with_pinned_bundle(self):
  with tempfile.TemporaryDirectory() as d:
   request=self.fixture(Path(d));request.update(id=None,changed_files=[],packages=[],filters=[],command=None,cache_bytes=None);seen=[]
   def execute(runtime,workspace,argv,environment,**options):
    seen.append((argv,options));self.assertIn('--probe-prerequisites',argv);self.assertEqual(environment,{})
    self.assertEqual(options['ci_context']['runner'],b'controller runner');self.assertIsNone(options['timeout'])
    plan={'head':request['head'],'base':request['base'],'contract_sha256':hashlib.sha256(b'{"version":1}').hexdigest(),'checks':[]}
    return {'exit_code':0,'stdout':json.dumps(plan),'stderr':''}
   with patch.object(vm.Runtime,'load',return_value=object()):result=adapter.execute(request,run=execute)
   self.assertEqual(result['status'],'planned');self.assertEqual(len(seen),1)
 def test_wrong_guest_binding_never_becomes_authority(self):
  with tempfile.TemporaryDirectory() as d:
   request=self.fixture(Path(d))
   with patch.object(vm.Runtime,'load',return_value=object()),self.assertRaisesRegex(vm.Unavailable,'binding mismatch'):
    adapter.execute(request,run=lambda *a,**k:{'exit_code':0,'stdout':'{}','stderr':''})
 def test_real_inherited_lock_not_proc_reopen_and_fd_identity_refusal(self):
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);request=self.fixture(root);lease=adapter.InheritedStorage(request['storage'],root/'scratch');lease.check()
   fcntl.flock(lease.fd,fcntl.LOCK_UN)
   with self.assertRaisesRegex(vm.Unavailable,'not held'):adapter.InheritedStorage(request['storage'],root/'scratch')
 def test_rust_shaped_group_writable_data_directory_is_not_lock_authority(self):
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);request=self.fixture(root);target=root/'target';target.mkdir(mode=0o775);target.chmod(0o775)
   fd=os.open(target,os.O_RDONLY|os.O_DIRECTORY);self.addCleanup(os.close,fd)
   request['storage']['fds'].append(fd)
   adapter.InheritedStorage(request['storage'],root/'scratch').check()
   target.chmod(0o777)
   with self.assertRaisesRegex(vm.Unavailable,'target lease'):adapter.InheritedStorage(request['storage'],root/'scratch')
   target.chmod(0o775);os.fchmod(request['storage']['fd'],0o664)
   with self.assertRaisesRegex(vm.Unavailable,'target lease'):adapter.InheritedStorage(request['storage'],root/'scratch')
 def test_step_exit_is_not_fabricated_from_output_and_requires_managed_cache(self):
  with tempfile.TemporaryDirectory() as d:
   request=self.fixture(Path(d));request.update(operation='step',id='test/job/1')
   with patch.object(vm.Runtime,'load',return_value=object()),self.assertRaisesRegex(vm.Unavailable,'cache image'):
    adapter.execute(request,run=lambda *a,**k:None)
   request['build_cache']=str(Path(d)/'registered-image')
   with patch.object(vm.Runtime,'load',return_value=object()),patch.object(adapter,'ensure_cache'):
    result=adapter.execute(request,run=lambda *a,**k:{'exit_code':17,'stdout':'{"status":"passed"}','stderr':''})
   self.assertEqual(result['status'],'failed');self.assertEqual(result['exit_code'],17)

 def test_cache_reuse_capacity_and_private_identity(self):
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);image=root/'cache.img';capacity=64*1024*1024
   class Lease:
    fds=[4,5];floor=0
    def check(self):pass
   lease=Lease()
   def format_image(argv,**kwargs):
    fd=int(argv[-1].split('/')[-1]);header=bytearray(1024)
    import struct
    struct.pack_into('<I',header,4,capacity//4096);struct.pack_into('<I',header,12,capacity//4096);struct.pack_into('<I',header,24,2);header[56:58]=b'\x53\xef'
    os.pwrite(fd,header,1024)
   with patch.object(adapter.subprocess,'run',side_effect=format_image) as formatter:
    adapter.ensure_cache(image,capacity,lease);inode=image.stat().st_ino
    adapter.ensure_cache(image,capacity,lease)
    self.assertEqual(formatter.call_count,1);self.assertEqual(image.stat().st_ino,inode)
    with self.assertRaisesRegex(vm.Unavailable,'capacity changed'):adapter.ensure_cache(image,capacity*2,lease)
    image.chmod(0o644)
    with self.assertRaisesRegex(vm.Unavailable,'identity'):adapter.ensure_cache(image,capacity,lease)
 def test_directory_mode_uses_rmtree_not_mke2fs(self):
  with tempfile.TemporaryDirectory() as d:
   root=Path(os.path.realpath(d));cache=root/'cache';capacity=64*1024*1024
   class Lease:
    fds=[4,5];floor=0
    def check(self):pass
   lease=Lease()
   with patch.object(adapter.subprocess,'run',side_effect=AssertionError('mke2fs ran in directory mode')):
    adapter.ensure_cache(cache,capacity,lease,directory=True)
    self.assertTrue(cache.is_dir());self.assertEqual(stat.S_IMODE(cache.stat().st_mode),0o700)
    (cache/'target').mkdir();(cache/'target/kept').write_bytes(b'x'*4096);(cache/'target/kept').chmod(0o640);inode=cache.stat().st_ino
    adapter.ensure_cache(cache,capacity,lease,directory=True)
    self.assertEqual(cache.stat().st_ino,inode);self.assertEqual(stat.S_IMODE((cache/'target/kept').stat().st_mode),0o640,'the cache was chmodded')
    adapter.discard_cache(cache,lease,directory=True)
    self.assertTrue((cache/'target/kept').exists(),'discard must be a no-op for a directory cache')
    (cache/'target/big').write_bytes(os.urandom(capacity))
    adapter.ensure_cache(cache,capacity,lease,directory=True)
    self.assertEqual(list(cache.iterdir()),[],'an over-budget directory was not reset with rmtree')
    (cache/'kept').write_bytes(b'x')
    adapter.ensure_cache(cache,capacity,lease,directory=True,reset=True)
    self.assertEqual(list(cache.iterdir()),[],'a reset after ENOSPC kept the old contents')
    with patch.object(adapter,'directory_usage',return_value=None):
     (cache/'kept').write_bytes(b'x');adapter.ensure_cache(cache,capacity,lease,directory=True)
     self.assertEqual(list(cache.iterdir()),[],'a walk that hit its bound must count as over budget')
    cache.chmod(0o755)
    with self.assertRaisesRegex(vm.Unavailable,'identity'):adapter.ensure_cache(cache,capacity,lease,directory=True)
   self.assertEqual(adapter.directory_usage(root,limit_entries=0),None)
 def test_v2_execute_selects_directory_mode_and_v1_keeps_the_image(self):
  for version,expected in [(2,{'directory':True}),(1,{})]:
   with self.subTest(version=version),tempfile.TemporaryDirectory() as d:
    request=self.fixture(Path(d));request.update(operation='step',id='x/y/1',build_cache=str(Path(d)/'cache'),cache_bytes=67108864)
    runtime=type('Runtime',(),{})();runtime.config={'version':2} if version==2 else {'memory_mb':512}
    seen=[]
    with patch.object(vm.Runtime,'load',return_value=runtime),patch.object(adapter,'ensure_cache',side_effect=lambda *a,**k:seen.append(k)):
     adapter.execute(request,run=lambda *a,**k:{'exit_code':0,'stdout':'','stderr':''})
    self.assertEqual(seen,[expected])
 def test_a_nearly_full_cache_is_reformatted_before_the_vm_boots(self):
  # The persistent cache only ever grew: once full, every build failed with
  # ENOSPC and the gate retried hourly forever ("disk full", main never green).
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);image=root/'cache.img';capacity=64*1024*1024
   class Lease:
    fds=[4,5];floor=0
    def check(self):pass
   lease=Lease();free_blocks=[capacity//4096]
   def format_image(argv,**kwargs):
    fd=int(argv[-1].split('/')[-1]);header=bytearray(1024)
    import struct
    struct.pack_into('<I',header,4,capacity//4096);struct.pack_into('<I',header,12,free_blocks[0]);struct.pack_into('<I',header,24,2);header[56:58]=b'\x53\xef'
    os.pwrite(fd,header,1024)
   with patch.object(adapter.subprocess,'run',side_effect=format_image) as formatter:
    free_blocks[0]=(capacity//4096)//20   # 5% free, like the host's 630 MB of 12 GiB
    adapter.ensure_cache(image,capacity,lease);first=image.stat().st_ino
    free_blocks[0]=capacity//4096
    adapter.ensure_cache(image,capacity,lease)
    self.assertEqual(formatter.call_count,2,'a nearly full cache is recreated, not reused')
    with open(image,'rb') as f:f.seek(1024);fresh=f.read(1024)
    self.assertEqual(adapter.cache_free_bytes(fresh),capacity,'the recreated cache starts empty')
    adapter.ensure_cache(image,capacity,lease)
    self.assertEqual(formatter.call_count,2,'a roomy cache is reused')
 def test_a_cache_full_build_resets_the_cache_and_retries_once(self):
  for failure in [{'exit_code':101,'stdout':'','stderr':'error: failed to write: No space left on device (os error 28)'},
                  vm.Unavailable('VM build cache is full')]:
   with tempfile.TemporaryDirectory() as d:
    request=self.fixture(Path(d));image=Path(d)/'cache.img';image.write_bytes(b'x');image.chmod(0o600)
    request.update(operation='step',id='platform/platform/3',build_cache=str(image),cache_bytes=67108864)
    calls=[];ensured=[]
    def run(*a,**k):
     calls.append(1)
     if len(calls)==1:
      self.assertTrue(image.exists())
      if isinstance(failure,Exception):raise failure
      return failure
     self.assertFalse(image.exists(),'the full cache was discarded before the retry')
     return {'exit_code':0,'stdout':'','stderr':''}
    with patch.object(vm.Runtime,'load',return_value=object()),patch.object(adapter,'ensure_cache',side_effect=lambda *a:ensured.append(1)):
     result=adapter.execute(request,run=run)
    self.assertEqual(result['status'],'passed',result);self.assertEqual(len(calls),2);self.assertEqual(len(ensured),2)
    self.assertEqual(result.get('cache_reset'),'full')
 def test_a_second_cache_full_failure_is_reported_not_looped(self):
  with tempfile.TemporaryDirectory() as d:
   request=self.fixture(Path(d));image=Path(d)/'cache.img'
   request.update(operation='step',id='platform/platform/3',build_cache=str(image),cache_bytes=67108864)
   calls=[]
   def run(*a,**k):
    calls.append(1);return {'exit_code':101,'stdout':'','stderr':'No space left on device'}
   with patch.object(vm.Runtime,'load',return_value=object()),patch.object(adapter,'ensure_cache'):
    result=adapter.execute(request,run=run)
   self.assertEqual(len(calls),2);self.assertEqual(result['status'],'failed')
 def test_an_ordinary_failure_keeps_the_cache(self):
  with tempfile.TemporaryDirectory() as d:
   request=self.fixture(Path(d));image=Path(d)/'cache.img';image.write_bytes(b'x')
   request.update(operation='step',id='x/y/1',build_cache=str(image),cache_bytes=67108864)
   calls=[]
   def run(*a,**k):
    calls.append(1);return {'exit_code':101,'stdout':'','stderr':'test result: FAILED. 1 failed'}
   with patch.object(vm.Runtime,'load',return_value=object()),patch.object(adapter,'ensure_cache'):
    result=adapter.execute(request,run=run)
   self.assertEqual(len(calls),1);self.assertTrue(image.exists());self.assertEqual(result['status'],'failed')
 def test_cache_refuses_symlink_and_missing_target_admission(self):
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);image=root/'cache.img'
   class Lease:
    fds=[4];floor=0
    def check(self):pass
   lease=Lease()
   with self.assertRaisesRegex(vm.Unavailable,'target lease'):adapter.ensure_cache(image,64*1024*1024,lease)
   lease.fds=[4,5];image.symlink_to(root/'other')
   with self.assertRaises(OSError):adapter.ensure_cache(image,64*1024*1024,lease)

 def test_fixed_targeted_and_baseline_argv_and_validation(self):
  for operation,packages,filters,expected in [
   ('targeted',['core-lib','cli'],[],[['/toolchain/bin/cargo','build','-p','core-lib','-p','cli'],['/toolchain/bin/cargo','test','-p','core-lib','-p','cli','--no-fail-fast','--','--test-threads=1']]),
   ('baseline',[],['tests::red'],[['/toolchain/bin/cargo','test','--workspace','--no-fail-fast','--','--test-threads=1','tests::red']])]:
   with tempfile.TemporaryDirectory() as d:
    request=self.fixture(Path(d));request.update(operation=operation,packages=packages,filters=filters,build_cache=str(Path(d)/'cache'),cache_bytes=67108864)
    seen=[]
    def run(runtime,workspace,argv,env,**kwargs):
     self.assertEqual(argv[:3],['/usr/bin/python3','-I','-c'])
     with patch.object(adapter.subprocess,'run',side_effect=lambda command:seen.append(command) or subprocess.CompletedProcess(command,0)),patch.object(adapter.sys,'argv',['script',argv[4]]):
      exec(argv[3],{})
     return {'exit_code':0,'stdout':'','stderr':''}
    with patch.object(vm.Runtime,'load',return_value=object()),patch.object(adapter,'ensure_cache'):
     self.assertEqual(adapter.execute(request,run=run)['status'],'passed')
    self.assertEqual(seen,expected)
  for invalid in [dict(operation='targeted',packages=[]),dict(operation='targeted',packages=['--workspace']),dict(operation='baseline',filters=['x;touch bad']),dict(operation='step',packages=['cli'])]:
   with self.assertRaises(vm.Unavailable):adapter.cargo_request(invalid)
 def test_repository_command_only_in_admitted_guest(self):
  with tempfile.TemporaryDirectory() as d:
   request=self.fixture(Path(d));request.update(operation='repository',command='printf owner-configured',build_cache=str(Path(d)/'cache'),cache_bytes=67108864)
   def run(runtime,workspace,argv,env,**kwargs):
    self.assertEqual(argv,['/bin/bash','--noprofile','--norc','-o','pipefail','-c','printf owner-configured'])
    return {'exit_code':12,'stdout':'','stderr':'failed'}
   with patch.object(vm.Runtime,'load',return_value=object()),patch.object(adapter,'ensure_cache'):
    self.assertEqual(adapter.execute(request,run=run)['status'],'failed')
  with self.assertRaises(vm.Unavailable):adapter.cargo_request({'operation':'repository','command':'x'*65537})

 def test_setup_diagnostics_are_fixed_and_exclude_request_content(self):
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);request=self.fixture(root);request.update(id=None,changed_files=[],packages=[],filters=[],command=None,cache_bytes=None)
   path=root/'request.json';path.write_text(json.dumps(request));path.chmod(0o600)
   # Real Rust-shaped request through parser, actual held descriptors and safe
   # failure at the runtime loader. No VM launch or arbitrary stderr text.
   import io,contextlib
   output=io.StringIO()
   with patch.object(adapter.sys,'argv',['adapter','--spec',str(path)]),patch.object(vm.Runtime,'load',side_effect=PermissionError(13,'SECRET_PATH_AND_PAYLOAD')),contextlib.redirect_stdout(output):
    self.assertEqual(adapter.main(),2)
   result=json.loads(output.getvalue());self.assertEqual(result['stage'],'runtime_load');self.assertEqual(result['category'],'PermissionError');self.assertEqual(result['errno'],13)
   self.assertNotIn('SECRET',output.getvalue());self.assertNotIn(str(root),output.getvalue())

class BuildVMExtensionTests(unittest.TestCase):
 def runtime(self,root):
  artifact=root/'artifact';artifact.write_bytes(b'synthetic');artifact.chmod(0o600)
  runtime=vm.Runtime();runtime.config={key:str(artifact) for key in ['qemu','kernel','busybox','firmware','data_dir','library_dir','module_dir']};runtime.config.update(memory_mb=512,modules=[str(artifact)]);return runtime
 def setup(self,root):
  for name in ['workspace','state','objects','scratch']:(root/name).mkdir(mode=0o700)
  return {'state':root/'state','git_objects':root/'objects','runner':b'pinned runner','contract':b'pinned contract'}
 def openssl(self,argv,**kwargs):
  Path(argv[argv.index('-keyout')+1]).write_bytes(b'fixture-key');Path(argv[argv.index('-out')+1]).write_bytes(b'fixture-cert');return subprocess.CompletedProcess(argv,0)
 def test_gvisor_build_cache_is_a_private_directory_bound_read_write(self):
  class Stop(Exception):pass
  with tempfile.TemporaryDirectory() as d:
   root=Path(os.path.realpath(d));self.setup(root);cache=root/'cache';cache.mkdir(mode=0o700)
   image=root/'cache.img';image.write_bytes(b'');image.chmod(0o600)
   v2=vm.Runtime();v2.config={'version':2,'gvisor_dir':'/x','gvisor_manifest':{},'launcher_sha256':'0'*64,'memory_mb':512}
   seen={}
   def prepare(spec):seen['spec']=spec;raise Stop()
   (root/'bundle-dir').mkdir(mode=0o700)
   with patch.object(vm.subprocess,'run',side_effect=self.openssl),patch.object(vm.sandbox,'prepare',side_effect=prepare), \
     patch.object(vm.sandbox,'new_private_dir',return_value=root/'bundle-dir'),patch.object(vm.sandbox,'trusted_owners',return_value=None),self.assertRaises(Stop):
    vm.run(v2,root/'workspace',['true'],{},scratch_dir=root/'scratch',build_cache=str(cache))
   self.assertIn(('/build-cache',str(cache),False),seen['spec'].mounts);self.assertIsNone(seen['spec'].build_cache)
   for bad in (image,root/'missing'):
    with self.subTest(cache=bad),self.assertRaisesRegex(vm.Unavailable,'invalid build cache directory'):
     vm.run(v2,root/'workspace',['true'],{},scratch_dir=root/'scratch',build_cache=str(bad))
   cache.chmod(0o750)
   with self.assertRaisesRegex(vm.Unavailable,'invalid build cache directory'):
    vm.run(v2,root/'workspace',['true'],{},scratch_dir=root/'scratch',build_cache=str(cache))
   with self.assertRaisesRegex(vm.Unavailable,'invalid build cache image'):
    vm.run(self.runtime(root),root/'workspace',['true'],{},scratch_dir=root/'scratch',build_cache=str(cache))
 def test_ci_mounts_are_explicit_and_controller_bundle_is_readonly(self):
  class Stop(Exception):pass
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);context=self.setup(root);(root/'objects').chmod(0o775);captured={}
   def archive(entries):captured['entries']=entries;return b'fixture'
   def qemu(config,image,shares,cache):captured['shares']=shares;raise Stop()
   with patch.object(vm.subprocess,'run',side_effect=self.openssl),patch.object(vm,'initrd',side_effect=archive),patch.object(vm,'qemu_command',side_effect=qemu),self.assertRaises(Stop):
    vm.run(self.runtime(root),root/'workspace',['true'],{},scratch_dir=root/'scratch',ci_context=context)
   self.assertIn(('ci_objects',root/'objects',True),captured['shares']);self.assertIn(('ci_runtime',root/'state',False),captured['shares'])
   entries={name:(mode,data) for name,mode,data,_,_ in captured['entries']};self.assertEqual(entries['ci-tools/runner.py'],(stat.S_IFREG|0o444,b'pinned runner'))
   self.assertIn(b'ro,nosuid,nodev ci_objects /ci-git-objects',entries['init'][1])
   (root/'objects').chmod(0o777)
   with self.assertRaisesRegex(vm.Unavailable,'separate owned'):vm.run(self.runtime(root),root/'workspace',['true'],{},ci_context=context)
   (root/'objects').chmod(0o775)
   context['state']=root/'workspace'
   with self.assertRaisesRegex(vm.Unavailable,'separate owned'):vm.run(self.runtime(root),root/'workspace',['true'],{},ci_context=context)
 def test_supervised_ci_has_no_900_second_wall_kill(self):
  with tempfile.TemporaryDirectory() as d:
   root=Path(d);self.setup(root);polls=[];clock=[0]
   class Broker:
    requests=0;bytes=0
    def __init__(self,control):self.control=control
    def poll(self,remaining):polls.append(remaining);clock[0]+=1000
   class Process:
    pid=999999
    def __init__(self,argv,**kwargs):
     self.calls=0;self.returncode=None;cleanup=Path(argv[3]);cleanup.write_text('all-descendants-reaped\n');cleanup.chmod(0o600)
     result=cleanup.parent/'control/outcome.json';result.write_text('{"exit_code":0,"stdout":"finished","stderr":""}');result.chmod(0o600)
    def wait(self,timeout):
     self.calls+=1
     if self.calls<3:raise subprocess.TimeoutExpired('fixture',timeout)
     self.returncode=0;return 0
    def poll(self):return self.returncode
   with patch.object(vm.subprocess,'run',side_effect=self.openssl),patch.object(vm.subprocess,'Popen',Process),patch.object(vm.dependency_proxy,'Broker',Broker),patch.object(vm.time,'monotonic',side_effect=lambda:clock[0]):
    result=vm.run(self.runtime(root),root/'workspace',['true'],{},scratch_dir=root/'scratch',timeout=None)
   self.assertEqual(result['stdout'],'finished');self.assertEqual(polls,[1,1,1]);self.assertEqual(clock[0],3000)
if __name__=='__main__':unittest.main()
