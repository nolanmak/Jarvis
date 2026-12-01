#!/usr/bin/env bash
# Provision the auto-ship worker (`augmentagent auto-pr-worker`) independently
# of daemon restart. It is auto-ship's only execution path (#2275): systemd
# runs it as augmentagent-autopr.service on Linux and launchd runs it as the
# com.nolanmak.augmentagent.autopr LaunchAgent on macOS. The daemon never
# hosts the loop, whatever AUGMENTAGENT_AUTOPR_EXTERNAL says.
set -euo pipefail
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
export REPO_ROOT
# #3037 — the host role decides whether this host runs the worker at all.
# Absent means combined (today's behaviour); an invalid file changes nothing.
# Absent library (partial fixtures, older checkouts): combined, as before.
AUTOPR_HOST_ROLE=combined
if [ -f "$REPO_ROOT/scripts/lib/autopr-host-role.sh" ]; then
  # shellcheck source=lib/autopr-host-role.sh
  . "$REPO_ROOT/scripts/lib/autopr-host-role.sh"
fi
if declare -F autopr_host_role >/dev/null && ! AUTOPR_HOST_ROLE="$(autopr_host_role)"; then
  echo "autopr-host-role-invalid: $(autopr_host_role_file) must hold combined, daemon-only or worker-only; no unit changed" >&2
  exit 1
fi
export AUTOPR_HOST_ROLE

# macOS mirror of scripts/systemd/augmentagent-autopr.service: same command,
# working directory, environment (the daemon job's, plus the repo .env the
# binary loads itself), logs and restart policy. KeepAlive restarts on any
# non-zero exit, including 75 (load the updated executable), and leaves a
# disabled worker's clean exit 0 stopped. ThrottleInterval mirrors RestartSec.
ensure_macos() {
  local label="com.nolanmak.augmentagent.autopr"
  local agents="$HOME/Library/LaunchAgents"
  local plist="$agents/$label.plist"
  local log_dir="${XDG_STATE_HOME:-$HOME/.local/state}/augmentagent"
  # shellcheck source=lib/launchd-install.sh
  source "$REPO_ROOT/scripts/lib/launchd-install.sh"
  mkdir -p "$agents" "$log_dir"
  python3 "$REPO_ROOT/scripts/secure-release-executables.py" "$REPO_ROOT/target/release"
  local candidate status=0
  candidate="$(launchd_candidate "$plist")"
  python3 - "$plist" "$agents/com.nolanmak.augmentagent.plist" "$candidate" "$log_dir" "$label" <<'PY' || status=$?
import os, plistlib, sys
plist, daemon, candidate, log_dir, label = sys.argv[1:]
repo, home = os.environ['REPO_ROOT'], os.environ['HOME']
marker = b'<!-- Managed by ensure-autopr-worker.sh -->'
try:
    with open(daemon, 'rb') as f: job = plistlib.load(f)
except FileNotFoundError:
    job = {}
arguments = job.get('ProgramArguments', [])
dry = os.environ.get('AUGMENTAGENT_AUTOSTART_DRY_RUN')
if dry is None:
    dry = next((arguments[i + 1] for i, a in enumerate(arguments[:-1]) if a == '--dry-run'), 'true')
if dry not in ('true', 'false'):
    sys.exit('invalid worker dry-run setting')
if os.environ.get('AUGMENTAGENT_NATIVE_VM_POLICY'):
    print('native VM policy selection is Linux-only; not applied to the macOS worker', file=sys.stderr)
environment = {'PATH': os.environ.get('PATH', '/usr/bin:/bin'), 'RUST_LOG': 'info', 'HOME': home}
environment.update({k: str(v) for k, v in job.get('EnvironmentVariables', {}).items()})
environment.pop('AUGMENTAGENT_AUTOPR_EXTERNAL', None)
data = plistlib.dumps({
    'Label': label,
    'WorkingDirectory': repo,
    'ProgramArguments': [repo + '/scripts/run-rs.sh', 'auto-pr-worker', '--dry-run', dry],
    'EnvironmentVariables': environment,
    'RunAtLoad': True,
    'KeepAlive': {'SuccessfulExit': False, 'Crashed': True},
    'ThrottleInterval': 3,
    'StandardOutPath': log_dir + '/stdout.log',
    'StandardErrorPath': log_dir + '/stderr.log',
})
declaration, rest = data.split(b'\n', 1)
data = declaration + b'\n' + marker + b'\n' + rest
if os.path.lexists(plist):
    with open(plist, 'rb') as f: previous = f.read()
    if marker not in previous:
        sys.exit('preserving unmanaged launchd job ' + plist)
    if previous == data:
        sys.exit(10)
with open(candidate, 'wb') as f: f.write(data)
PY
  case "$status" in
    0) ;;
    10)
      rm -f "$candidate"
      # Unchanged and loaded: leave the running worker alone. It reloads a
      # new executable itself at its next clean boundary (exit 75).
      if launchctl print "gui/$(id -u)/$label" >/dev/null 2>&1; then return 0; fi
      cp -p "$plist" "$candidate" ;;
    *) rm -f "$candidate"; return 1 ;;
  esac
  launchd_install "$label" "$plist" "$candidate" false
}

case "$(uname -s)" in
  Linux) ;;
  Darwin)
    if [ "$AUTOPR_HOST_ROLE" = daemon-only ]; then
      echo "auto-ship worker hosted remotely (daemon-only)"; exit 0
    fi
    ensure_macos; exit ;;
  *) exit 0 ;;
esac
# #2468 — once a pinned build is installed, the worker runs it through
# scripts/run-autoship-pinned.sh and watches the pinned stamp instead of
# built-commit, so main deploys do not reload it. Unpinned: run-rs.sh.
AUTOSHIP_PINNED_BINARY=""; AUTOSHIP_PINNED_STAMP=""
if [ "$AUTOPR_HOST_ROLE" != daemon-only ] && [ -f "$REPO_ROOT/scripts/lib/autoship-pin.sh" ]; then
  # shellcheck source=lib/autoship-pin.sh
  . "$REPO_ROOT/scripts/lib/autoship-pin.sh"
  if autoship_pin_enabled && autoship_pin_ready; then
    AUTOSHIP_PINNED_BINARY="$(autoship_pin_binary)"; AUTOSHIP_PINNED_STAMP="$(autoship_pin_stamp)"
  fi
fi
# #3042 — a worker-only host has no deploy build to fall back to: it runs the
# pinned build or nothing.
if [ "$AUTOPR_HOST_ROLE" = worker-only ] && [ -z "$AUTOSHIP_PINNED_BINARY" ]; then
  echo "ensure-autopr-worker.sh: worker-only-requires-pin: no pinned auto-ship build is ready; no unit changed" >&2
  exit 1
fi
export AUTOSHIP_PINNED_BINARY AUTOSHIP_PINNED_STAMP AUTOPR_HOST_ROLE
python3 - <<'PY'
import os, pathlib, re, shlex, subprocess, sys, tempfile, json, stat
repo=pathlib.Path(os.environ['REPO_ROOT'])
home=pathlib.Path.home()
unit_dir=pathlib.Path(os.environ.get('XDG_CONFIG_HOME',str(home/'.config')))/'systemd/user'
log_dir=pathlib.Path(os.environ.get('XDG_STATE_HOME',str(home/'.local/state')))/'augmentagent'
# #3037 — daemon-only: the worker runs on another host. Keep the daemon's
# drop-in environment and slice, drop its Wants= on the worker, and disable
# (never write or enable) the local worker unit.
remote=os.environ['AUTOPR_HOST_ROLE']=='daemon-only'
# #3042 — worker-only: no daemon unit here, so nothing is read from it.
worker_only=os.environ.get('AUTOPR_HOST_ROLE')=='worker-only'
def refuse(reason,detail):
 print('ensure-autopr-worker.sh: '+reason+': '+detail+'; no unit changed',file=sys.stderr);sys.exit(1)
def show(key):
 if worker_only:raise RuntimeError('worker-only must not read augmentagent.service')
 r=subprocess.run(['systemctl','--user','show','augmentagent.service','-p',key,'--value'],capture_output=True,text=True)
 return r.stdout.strip() if r.returncode==0 else ''
def escaped(value):
 if '\n' in value or '\r' in value: raise RuntimeError('newline in service configuration')
 return value.replace('\\','\\\\').replace('"','\\"').replace('%','%%')
def environment_file(path,optional=False,literal=False):
 # This directive consumes the whole path; embedded shell quotes become
 # literal filename characters. Preserve inherited glob patterns below.
 if not pathlib.Path(path).is_absolute() or any(c in path for c in '\n\r\0'):
  raise RuntimeError('environment file must be an absolute single-line path')
 if path.endswith('\\'):
  raise RuntimeError('environment file path cannot end in a line continuation')
 if literal:
  # EnvironmentFile uses libc glob patterns. Inherited daemon directives keep
  # their patterns; our shared selection names one exact file instead.
  path=''.join('\\'+c if c in '\\*?[]' else c for c in path)
 return 'EnvironmentFile='+('-' if optional else '')+path.replace('%','%%')
plan={}
def write(path,text):
 path.parent.mkdir(parents=True,exist_ok=True)
 if path.exists():
  previous=path.read_text()
  if not previous.startswith('# Managed by ensure-autopr-worker.sh'):
   raise RuntimeError('preserving unmanaged unit '+str(path))
  if previous==text:return
 plan[path]=text.encode()
def replace(path,data,mode=0o600):
 with tempfile.NamedTemporaryFile(dir=path.parent,prefix='.autopr-',delete=False) as f:
  temporary=pathlib.Path(f.name)
  try:
   f.write(data);f.flush();os.fsync(f.fileno());os.fchmod(f.fileno(),mode)
   temporary.replace(path)
  finally:temporary.unlink(missing_ok=True)
def setting(name,override,fallback):
 value=os.environ.get(override) or ('' if worker_only else show(name)) or fallback
 if not re.fullmatch(r'(?:[0-9]+[KMGTPE]?|infinity)',value):
  raise RuntimeError('invalid resource setting '+name)
 return value

if worker_only:
 # The worker's own environment: required, owner-private, a regular file.
 worker_env=unit_dir.parent.parent/'augmentagent/autoship-worker.env'
 try:meta=os.lstat(worker_env)
 except FileNotFoundError:refuse('worker-env-missing',str(worker_env)+' does not exist')
 if not stat.S_ISREG(meta.st_mode) or meta.st_uid!=os.geteuid() or meta.st_mode & 0o077:
  refuse('worker-env-missing',str(worker_env)+' must be an owner-private regular file')
 extra=[environment_file(str(worker_env),literal=True)]
 raw=''
else:
 extra=['Environment="'+escaped(value)+'"' for value in shlex.split(show('Environment'))]
 # systemctl expands EnvironmentFile specifiers; preserve the resolved paths,
 # optional-file semantics, and order without reading credential contents.
 raw=show('EnvironmentFiles')
while raw:
 match=re.match(r'(.*?) \(ignore_errors=(yes|no)\)(?:\s+|$)',raw,re.S)
 if not match:raise RuntimeError('cannot preserve daemon EnvironmentFiles')
 name,optional=match.groups()
 extra.append(environment_file(name,optional=='yes'))
 raw=raw[match.end():]
# Selection is explicit; merely staging a profile never activates it. Keep a
# shared final EnvironmentFile so both units use the same choice on rollout.
# This validates safe configuration storage, not live provider readiness.
selection=unit_dir.parent.parent/'augmentagent/autoship-native.env'
selected=os.environ.get('AUGMENTAGENT_NATIVE_VM_POLICY')
selection_text=None
if selected:
 path=pathlib.Path(selected)
 if not path.is_absolute() or '\n' in selected or '\r' in selected:
  raise RuntimeError('native policy selection must be an absolute single-line path')
 with os.fdopen(os.open(path,os.O_RDONLY|os.O_NOFOLLOW),'rb') as f:
  meta=os.fstat(f.fileno())
  if not stat.S_ISREG(meta.st_mode) or meta.st_uid!=os.geteuid() or meta.st_mode & 0o077 or meta.st_nlink!=1 or meta.st_size>2*1024*1024:
   raise RuntimeError('native policy must be an owner-private regular file')
  policy=json.load(f)
 if policy.get('version')!=1 or not isinstance(policy.get('providers'),dict) or not policy['providers']:
  raise RuntimeError('invalid native policy declaration')
 # EnvironmentFile does not expand systemd specifiers or shell variables.
 value=selected.replace('\\','\\\\').replace('"','\\"')
 selection_text='# Managed by ensure-autopr-worker.sh\nAUGMENTAGENT_NATIVE_VM_POLICY="'+value+'"\n'
shared_environment=environment_file(str(selection),True,literal=True)
pinned=os.environ.get('AUTOSHIP_PINNED_BINARY','')
launcher='run-autoship-pinned.sh' if pinned else 'run-rs.sh'
if pinned:
 extra.append('Environment="AUGMENTAGENT_AUTOSHIP_PINNED_BINARY='+escaped(pinned)+'"')
 extra.append('Environment="AUGMENTAGENT_AUTOSHIP_DEPLOY_STAMP='+escaped(os.environ['AUTOSHIP_PINNED_STAMP'])+'"')
extra.append(shared_environment)
dry=os.environ.get('AUGMENTAGENT_AUTOSTART_DRY_RUN')
if worker_only and dry not in ('true','false'):
 refuse('worker-dry-run-unset','AUGMENTAGENT_AUTOSTART_DRY_RUN must be true or false')
if dry is None:
 match=re.search(r'--dry-run\s+(true|false)',show('ExecStart'))
 dry=match.group(1) if match else 'true'
if dry not in ('true','false'):raise RuntimeError('invalid worker dry-run setting')
high=setting('MemoryHigh','AUGMENTAGENT_UNIT_MEMORY_HIGH','8G')
maximum=setting('MemoryMax','AUGMENTAGENT_UNIT_MEMORY_MAX','10G')
tasks=setting('TasksMax','AUGMENTAGENT_UNIT_TASKS_MAX','2048')
# The daemon and the worker share the slice. Cap the worker a fixed reserve
# below the slice so its builds are throttled first and the daemon (Discord,
# channels) always keeps headroom (2026-11-30: a full slice froze the daemon).
def to_bytes(value):
 if value=='infinity':return None
 number,suffix=re.fullmatch(r'([0-9]+)([KMGTPE]?)',value).groups()
 return int(number)*1024**('KMGTPE'.index(suffix)+1 if suffix else 0)
reserve_text=os.environ.get('AUGMENTAGENT_DAEMON_MEMORY_RESERVE') or '3G'
if not re.fullmatch(r'[0-9]+[KMGTPE]?',reserve_text):raise RuntimeError('invalid daemon memory reserve')
reserve=to_bytes(reserve_text)
def worker_limit(value):
 total=to_bytes(value)
 # Too small a budget to split: keep the old shared behaviour.
 if total is None or total<=2*reserve:return value
 return str(total-reserve)
worker_high=worker_limit(high)
worker_max=worker_limit(maximum)
# Keep the existing aggregate CPU ceiling across both services. systemctl
# exposes a human duration per second, e.g. 4s means 400 percent.
quota='infinity' if worker_only else show('CPUQuotaPerSecUSec') or 'infinity'
cpu=''
if worker_only:
 # No daemon shares the budget: explicit limits, no reserve split.
 worker_high,worker_max=high,maximum
 percent=os.environ.get('AUGMENTAGENT_UNIT_CPU_QUOTA','')
 if percent:
  if not re.fullmatch(r'[1-9][0-9]*%?',percent):raise RuntimeError('invalid resource setting CPUQuota')
  cpu='CPUQuota='+percent.rstrip('%')+'%'
elif quota!='infinity':
 import decimal
 units={'us':decimal.Decimal('.000001'),'µs':decimal.Decimal('.000001'),'ms':decimal.Decimal('.001'),'s':decimal.Decimal(1),'min':decimal.Decimal(60),'h':decimal.Decimal(3600)}
 parts=re.findall(r'([0-9]+(?:\.[0-9]+)?)(us|µs|ms|min|s|h)',quota)
 if not parts or ''.join(a+b for a,b in parts)!=quota.replace(' ',''):raise RuntimeError('cannot preserve CPU quota')
 cpu='CPUQuota='+str(sum(decimal.Decimal(a)*units[b] for a,b in parts)*100)+'%'
delegation=''
if worker_only:
 delegation='Delegate=cpu memory pids\nDelegateSubgroup=daemon'
elif show('Delegate')=='yes':
 if show('DelegateSubgroup')!='daemon':raise RuntimeError('cannot preserve run-resource delegation')
 delegation='Delegate=cpu memory pids\nDelegateSubgroup=daemon'
# Path-valued directives consume a whole path, not a shell-style quoted
# word. ExecStart and Environment use the quoted-word parser instead.
values={'REPO_ROOT':escaped(str(repo)), 'WORKING_DIR':str(repo).replace('%','%%'),'LAUNCHER':launcher,
 'LOG_DIR':str(log_dir).replace('%','%%'),
 'SERVICE_PATH':escaped(os.environ.get('PATH','/usr/bin:/bin')), 'DRY_RUN':dry,
 'EXTRA_ENV':'\n'.join(extra),
 'MEMORY_HIGH':worker_high,'MEMORY_MAX':worker_max,'TASKS_MAX':tasks,
 'DELEGATION':delegation,'CPU_QUOTA':cpu,
 'NOFILE':setting('LimitNOFILE','AUGMENTAGENT_UNIT_NOFILE','4096')}
template=(repo/'scripts/systemd/augmentagent-autopr.service').read_text()
template=re.sub(r'@([A-Z_]+)@',lambda match:values[match.group(1)],template)
if not remote:write(unit_dir/'augmentagent-autopr.service',template)
write(unit_dir/'augmentagent-runtime.slice',f'''# Managed by ensure-autopr-worker.sh
[Unit]
Description=AugmentAgent daemon and auto-ship shared resource budget
[Slice]
MemoryHigh={high}
MemoryMax={maximum}
MemorySwapMax=0
TasksMax={tasks}
{cpu}
''')
# The daemon's liveness timer and drop-in belong to a host that runs it.
if not worker_only:
 for name in ('augmentagent-liveness.service','augmentagent-liveness.timer'):
  unit=(repo/'scripts/systemd'/name).read_text().replace('@REPO_ROOT@',escaped(str(repo)))
  write(unit_dir/name,'# Managed by ensure-autopr-worker.sh\n'+unit)
 wants='' if remote else '[Unit]\nWants=augmentagent-autopr.service\n'
 write(unit_dir/'augmentagent.service.d/autoship-worker.conf',f'''# Managed by ensure-autopr-worker.sh
{wants}[Service]
{shared_environment}
Slice=augmentagent-runtime.slice
''')
# Validate every destination before changing any managed file. Selection is
# committed last; manager failures restore the prior units and selection.
if selection_text is not None:write(selection,selection_text)
subprocess.run(['python3',str(repo/'scripts/secure-release-executables.py'),str(repo/'target/release')],check=True)
log_dir.mkdir(parents=True,exist_ok=True)
previous={path:(path.read_bytes(),stat.S_IMODE(path.stat().st_mode)) if path.exists() else None for path in plan}
written=[]
try:
 for path,data in plan.items():
  replace(path,data);written.append(path)
 subprocess.run(['systemctl','--user','daemon-reload'],check=True)
 if not remote:
  subprocess.run(['systemctl','--user','enable','augmentagent-autopr.service'],check=True,stdout=subprocess.DEVNULL)
 elif (unit_dir/'augmentagent-autopr.service').exists():
  subprocess.run(['systemctl','--user','disable','--now','augmentagent-autopr.service'],check=True,stdout=subprocess.DEVNULL)
 if not worker_only:
  subprocess.run(['systemctl','--user','enable','augmentagent-liveness.timer'],check=True,stdout=subprocess.DEVNULL)
except BaseException:
 for path in reversed(written):
  if path.read_bytes()!=plan[path]:raise RuntimeError('preserving concurrently changed unit '+str(path))
  old=previous[path]
  if old is None:path.unlink()
  else:replace(path,*old)
 subprocess.run(['systemctl','--user','daemon-reload'],check=False)
 raise
if remote:print('auto-ship worker hosted remotely (daemon-only)')
PY
