#!/usr/bin/env python3
"""Recover an unexpectedly failed independent worker through the normal updater."""
import argparse
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import time

WORKER='augmentagent-autopr.service'
DAEMON='augmentagent.service'
ROLE_READER=Path(__file__).resolve().parent/'lib/autopr-host-role.sh'

def host_role():
    """#3037 — this host's role from the shared shell reader, or None when invalid."""
    # Absent library (partial fixtures, older checkouts): combined, as before.
    if not ROLE_READER.exists():return 'combined'
    try:
        result=subprocess.run(['bash','-c','. "$1" && autopr_host_role','autopr-host-role',str(ROLE_READER)],
                              capture_output=True,text=True,timeout=15)
    except (OSError,subprocess.SubprocessError):return None
    role=result.stdout.strip()
    return role if result.returncode==0 and role in ('combined','daemon-only','worker-only') else None

class Manager:
    def properties(self,unit):
        fields=['ActiveState','Result','MainPID','UnitFileState','Job','FragmentPath','ExecStart']
        command=['systemctl','--user','show',unit]
        for field in fields:command+=['-p',field]
        output=subprocess.run(command,check=True,capture_output=True,text=True,timeout=15).stdout
        return dict(line.split('=',1) for line in output.splitlines() if '=' in line)
    def start(self):
        # Never replace an owner's conflicting stop job or reset failure limits.
        subprocess.run(['systemctl','--user','--job-mode=fail','start',WORKER],check=True,
                       capture_output=True,text=True,timeout=20)

def current_executable(repository,proc,pid,binary=None):
    binary=binary or repository/'target/release/augmentagent'
    expected=binary.lstat();actual=(proc/str(pid)/'exe').stat()
    return (stat.S_ISREG(expected.st_mode) and expected.st_uid==os.geteuid()
            and not expected.st_mode & 0o022
            and (expected.st_dev,expected.st_ino)==(actual.st_dev,actual.st_ino))

def host(repository,state,proc,manager):
    try:
        daemon=manager.properties(DAEMON);pid=int(daemon.get('MainPID','0'))
        if daemon.get('ActiveState')!='active' or pid<=1:return None
        marker_path=state/'autopr-host.json';meta=marker_path.lstat()
        if not (stat.S_ISREG(meta.st_mode) and meta.st_uid==os.geteuid() and meta.st_size<=4096):return None
        marker=json.loads(marker_path.read_text())
        if not isinstance(marker,dict):return None
        birth=(proc/str(pid)/'stat').read_text().rsplit(')',1)[1].split()[19]
        if marker.get('external') is not True or marker.get('pid')!=pid or marker.get('birth')!=birth:return None
        group=(proc/str(pid)/'cgroup').read_text()
        if not any(DAEMON in line.split('/') for line in group.splitlines()):return None
        return (pid,birth) if current_executable(repository,proc,pid) else None
    except (OSError,ValueError,IndexError):return None

def host_role():
    """#3037 host role: combined when the file is absent; anything unreadable
    or unknown is None (fail closed). Mirrors scripts/lib/autopr-host-role.sh."""
    base=os.environ.get('XDG_CONFIG_HOME') or str(Path.home()/'.config')
    path=Path(base)/'augmentagent/autopr-host-role'
    try:meta=path.lstat()
    except FileNotFoundError:return 'combined'
    except OSError:return None
    if not stat.S_ISREG(meta.st_mode) or meta.st_uid!=os.geteuid() or meta.st_size>64:return None
    try:value=path.read_text().strip()
    except (OSError,UnicodeDecodeError):return None
    return value if value in ('combined','daemon-only','worker-only') else None

def pinned_build(pinned):
    """#3043 — a worker-only host runs only its pinned build: owned by this
    user, a regular file, not writable by group or others."""
    try:
        meta=Path(pinned).lstat()
        return (stat.S_ISREG(meta.st_mode) and meta.st_uid==os.geteuid()
                and bool(meta.st_mode & 0o111) and not meta.st_mode & 0o022)
    except (OSError,TypeError):return False

def eligible(worker):
    return (worker.get('ActiveState')=='failed' and worker.get('Result')=='start-limit-hit'
            and worker.get('MainPID')=='0' and worker.get('UnitFileState')=='enabled'
            and worker.get('Job')=='')

def managed(repository,worker,launchers=('run-rs.sh','run-autoship-pinned.sh')):
    try:
        fragment=Path(worker['FragmentPath']);meta=fragment.lstat()
        if not (stat.S_ISREG(meta.st_mode) and meta.st_uid==os.geteuid() and not meta.st_mode & 0o022
                and meta.st_nlink==1 and meta.st_size<=64*1024):return False
        if not fragment.read_text().startswith('# Managed by ensure-autopr-worker.sh\n'):return False
        match=re.match(r'^\{ path=(.*?) ; argv\[\]=(.*?) ; ',worker.get('ExecStart',''))
        # #2468 — a pinned worker starts through run-autoship-pinned.sh.
        for name in launchers:
            launcher=str(repository/'scripts'/name)
            if (match and Path(match[1]).resolve()==Path(launcher).resolve()
                    and match[2] in [launcher+' auto-pr-worker --dry-run '+dry for dry in ('true','false')]):
                return True
        return False
    except (OSError,KeyError,ValueError):return False

def worker_executable(repository,proc,pid,pinned):
    # #2468 — the worker may run its pinned build instead of target/release.
    if current_executable(repository,proc,pid):return True
    try:return bool(pinned) and current_executable(repository,proc,pid,pinned)
    except OSError:return False

def recover_worker_only(repository, proc, manager, pinned, before):
    # #3043 — no daemon here to attest; the managed pinned unit and its
    # pinned build are the whole authority.
    if not (pinned_build(pinned) and managed(repository,before,('run-autoship-pinned.sh',))):
        return {'state':'held','reason':'worker-recovery-authority-unproven'}
    if manager.properties(WORKER)!=before:
        return {'state':'held','reason':'worker-recovery-source-changed'}
    manager.start()
    deadline=time.monotonic()+10
    while time.monotonic()<deadline:
        after=manager.properties(WORKER)
        try:
            pid=int(after.get('MainPID','0'))
            if after.get('ActiveState')=='active' and pid>1 and current_executable(repository,proc,pid,Path(pinned)):
                command=(proc/str(pid)/'cmdline').read_bytes().split(b'\0')
                group=(proc/str(pid)/'cgroup').read_text()
                if b'auto-pr-worker' in command and any(WORKER in line.split('/') for line in group.splitlines()):
                    return {'state':'recovered','pid':pid,'host':'worker-only'}
        except (OSError,ValueError):pass
        if after.get('ActiveState')=='failed':break
        time.sleep(0.5)
    raise RuntimeError('worker recovery requested but running identity is unverified')

def recover(repository, state, proc, manager, pinned=None):
    # A daemon-only host never starts a worker; an unreadable role starts nothing.
    role=host_role()
    if role is None:return {'state':'held','reason':'autopr-host-role-invalid'}
    if role=='daemon-only':return {'state':'remote'}
    before=manager.properties(WORKER)
    if not eligible(before):return {'state':'not-eligible'}
    role=host_role()
    if role is None:return {'state':'held','reason':'autopr-host-role-invalid'}
    if role=='worker-only':return recover_worker_only(repository,proc,manager,pinned,before)
    original_host=host(repository,state,proc,manager)
    if original_host is None or not managed(repository,before):return {'state':'held','reason':'worker-recovery-authority-unproven'}
    # Re-read both sides immediately before requesting the systemd transaction.
    # PID reuse, a mode transition, an owner stop, or a config change invalidates it.
    if manager.properties(WORKER)!=before or host(repository,state,proc,manager)!=original_host:
        return {'state':'held','reason':'worker-recovery-source-changed'}
    manager.start()
    deadline=time.monotonic()+10
    while time.monotonic()<deadline:
        after=manager.properties(WORKER)
        try:
            pid=int(after.get('MainPID','0'))
            if after.get('ActiveState')=='active' and pid>1 and worker_executable(repository,proc,pid,pinned):
                command=(proc/str(pid)/'cmdline').read_bytes().split(b'\0')
                group=(proc/str(pid)/'cgroup').read_text()
                if (b'auto-pr-worker' in command and any(WORKER in line.split('/') for line in group.splitlines())
                        and host(repository,state,proc,manager)==original_host):
                    return {'state':'recovered','pid':pid,'daemon_pid':original_host[0]}
        except (OSError,ValueError):pass
        if after.get('ActiveState')=='failed':break
        time.sleep(0.5)
    raise RuntimeError('worker recovery requested but running identity is unverified')

if __name__=='__main__':
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--repository',type=Path,required=True)
    parser.add_argument('--state',type=Path,required=True)
    parser.add_argument('--worker-binary',type=Path,help='the pinned auto-ship build (#2468)')
    args=parser.parse_args()
    try:
        result=recover(args.repository,args.state,Path('/proc'),Manager(),args.worker_binary)
        print(json.dumps(result))
        if result['state']=='held':raise SystemExit(3)
    except (OSError,RuntimeError,subprocess.SubprocessError):
        print(json.dumps({'state':'failed','reason':'worker-recovery-unverified'}))
        raise SystemExit(1)
