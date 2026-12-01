//! Read-only verification of the controller's native guest inventory.
use super::*;

#[derive(Debug, Serialize)]
pub struct RuntimeReport {
    pub status: String,
    pub policy_sha256: Option<String>,
    pub guest_manifest_sha256: Option<String>,
    pub build_status: String,
    pub build_config_sha256: Option<String>,
    pub build_artifact_sha256: BTreeMap<String,String>,
    pub providers: BTreeMap<String,ProviderRuntimeReport>,
    pub verified_files: usize,
    pub verified_bytes: u64,
    pub live_verified: bool,
}

pub fn inspect() -> RuntimeReport {
    let path=std::env::var_os("AUGMENTAGENT_NATIVE_VM_POLICY");
    inspect_at(path.as_deref().map(Path::new))
}

pub fn inspect_at(path:Option<&Path>) -> RuntimeReport {
    use sha2::{Digest,Sha256};
    let mut report=RuntimeReport {status:"policy-missing".into(),policy_sha256:None,guest_manifest_sha256:None,
        build_status:"unverified".into(),build_config_sha256:None,build_artifact_sha256:BTreeMap::new(),providers:BTreeMap::new(),
        verified_files:0,verified_bytes:0,live_verified:false};
    let Some(path)=path else{return report};
    let bytes=match private(path) {Ok(bytes)=>bytes,Err(error)=>{
        report.status=if error.downcast_ref::<std::io::Error>().is_some_and(|error|error.kind()==std::io::ErrorKind::NotFound) {
            "policy-missing"
        } else {"policy-invalid"}.into();return report
    }};
    report.policy_sha256=Some(format!("{:x}",Sha256::digest(&bytes)));
    let policy=match serde_json::from_slice::<Policy>(&bytes) {Ok(policy) if policy_readiness::limits(&policy).is_ok()=>policy,
        _=>{report.status="policy-invalid".into();return report}};
    for provider in policy.providers.keys() {
        report.providers.insert(provider.clone(),inspect_provider(&policy.guest_runtime,provider));
    }
    match verify_build_config(&policy.runtime_config) {
        Ok((config,artifacts))=>{report.build_status="build-declaration-verified".into();report.build_config_sha256=Some(config);report.build_artifact_sha256=artifacts;},
        Err(error)=>report.build_status=build_error_status(&error,&policy.runtime_config).into(),
    }
    match verify_guest(&policy.guest_runtime) {
        Ok((manifest,files,bytes))=>{
            report.status="native-guest-verified".into();report.guest_manifest_sha256=Some(manifest);
            report.verified_files=files;report.verified_bytes=bytes;
        },
        Err(reason)=>report.status=reason.into(),
    }
    report
}

fn verify_guest(root:&Path)->std::result::Result<(String,usize,u64),&'static str> {
    use sha2::{Digest,Sha256};
    use std::collections::BTreeSet;
    let metadata=std::fs::symlink_metadata(root).map_err(|_|"guest-runtime-missing")?;
    if !root.is_absolute() || !metadata.is_dir() || metadata.uid()!=unsafe{libc::geteuid()} || metadata.mode() & 0o077!=0 {
        return Err("guest-runtime-not-private");
    }
    let manifest=root.join("manifest.json");
    let mut file=std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(&manifest).map_err(|_|"guest-manifest-missing")?;
    let meta=file.metadata().map_err(|_|"guest-manifest-invalid")?;
    if !meta.is_file() || meta.len()>2*1024*1024 {return Err("guest-manifest-invalid");}
    let mut bytes=Vec::new();
    use std::io::Read;
    (&mut file).take(2*1024*1024+1).read_to_end(&mut bytes).map_err(|_|"guest-manifest-invalid")?;
    if bytes.len()>2*1024*1024 {return Err("guest-manifest-invalid");}
    let value:serde_json::Value=serde_json::from_slice(&bytes).map_err(|_|"guest-manifest-invalid")?;
    if value["version"]!=1 {return Err("guest-manifest-invalid");}
    let entries=value["files"].as_array().filter(|entries|!entries.is_empty() && entries.len()<=10000).ok_or("guest-manifest-invalid")?;
    let mut declared=BTreeSet::new();
    let mut total=0u64;
    for entry in entries {
        let relative=entry["path"].as_str().ok_or("guest-manifest-invalid")?;
        if relative.split('/').any(|part|part.is_empty() || part=="." || part=="..") || relative=="manifest.json"
            || !declared.insert(relative.to_owned()) {return Err("guest-manifest-invalid");}
        let expected=entry["sha256"].as_str().filter(|sha|sha.len()==64 && sha.bytes().all(|b|b.is_ascii_hexdigit())).ok_or("guest-manifest-invalid")?;
        let mut path=root.to_path_buf();
        for part in relative.split('/') {
            path.push(part);
            if std::fs::symlink_metadata(&path).map_err(|_|"guest-artifact-missing")?.file_type().is_symlink() {
                return Err("guest-artifact-link");
            }
        }
        let mut artifact=std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(&path).map_err(|_|"guest-artifact-missing")?;
        let before=artifact.metadata().map_err(|_|"guest-artifact-invalid")?;
        if !before.is_file() || before.len()>512*1024*1024 {return Err("guest-artifact-invalid");}
        total=total.checked_add(before.len()).filter(|bytes|*bytes<=8*1024*1024*1024).ok_or("guest-inventory-exceeds-bound")?;
        let mut digest=Sha256::new();let mut buffer=[0u8;65536];let mut read=0u64;
        loop {
            let count=artifact.read(&mut buffer).map_err(|_|"guest-artifact-unreadable")?;
            if count==0 {break;}
            read+=count as u64;if read>before.len() {return Err("guest-artifact-changed");}
            digest.update(&buffer[..count]);
        }
        let after=artifact.metadata().map_err(|_|"guest-artifact-unreadable")?;
        if read!=before.len() || before.mtime()!=after.mtime() || before.mtime_nsec()!=after.mtime_nsec()
            || before.ctime()!=after.ctime() || before.ctime_nsec()!=after.ctime_nsec() {
            return Err("guest-artifact-changed");
        }
        if format!("{:x}",digest.finalize())!=expected {return Err("guest-artifact-digest-mismatch");}
    }
    fn inventory(root:&Path,at:&Path,depth:usize,files:&mut BTreeSet<String>)->std::result::Result<(),&'static str> {
        if depth>128 {return Err("guest-inventory-exceeds-bound");}
        for entry in std::fs::read_dir(at).map_err(|_|"guest-inventory-unreadable")? {
            let entry=entry.map_err(|_|"guest-inventory-unreadable")?;
            let kind=entry.file_type().map_err(|_|"guest-inventory-unreadable")?;
            if kind.is_symlink() {return Err("guest-artifact-link");}
            if kind.is_dir() {inventory(root,&entry.path(),depth+1,files)?;}
            else if kind.is_file() {
                files.insert(entry.path().strip_prefix(root).map_err(|_|"guest-inventory-invalid")?.to_str().ok_or("guest-inventory-invalid")?.into());
                if files.len()>10001 {return Err("guest-inventory-exceeds-bound");}
            } else {return Err("guest-inventory-invalid");}
        }
        Ok(())
    }
    let mut actual=BTreeSet::new();inventory(root,root,0,&mut actual)?;
    declared.insert("manifest.json".into());
    if actual!=declared {return Err("guest-inventory-mismatch");}
    // Do not accept a manifest replaced while its artifacts were inspected.
    let current=std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(&manifest).map_err(|_|"guest-manifest-changed")?;
    let mut current_bytes=Vec::new();current.take(2*1024*1024+1).read_to_end(&mut current_bytes).map_err(|_|"guest-manifest-changed")?;
    if current_bytes!=bytes {return Err("guest-manifest-changed");}
    Ok((format!("{:x}",Sha256::digest(&bytes)),entries.len(),total))
}

/// D9 statuses a v2 declaration can fail with; anything else maps to the
/// pre-existing `build-runtime-invalid` / `build-runtime-missing`.
const GVISOR_MISMATCH:&str="build-config-gvisor-mismatch";
const LAUNCHER_MISMATCH:&str="build-config-launcher-mismatch";
const VERSION_UNSUPPORTED:&str="build-config-version-unsupported";
/// The root-owned runsc launcher that `launcher_sha256` pins (spec D3, D9).
const RUNSC_LAUNCHER:&str="/usr/local/libexec/jarvis-runsc";

fn build_error_status(error:&anyhow::Error,path:&Path)->&'static str {
    let message=error.to_string();
    [GVISOR_MISMATCH,LAUNCHER_MISMATCH,VERSION_UNSUPPORTED].into_iter().find(|status|*status==message)
        .unwrap_or(if path.exists() {"build-runtime-invalid"} else {"build-runtime-missing"})
}

/// The `runtime.json` digest and the digest of each pinned artifact.
type VerifiedBuild=(String,BTreeMap<String,String>);

fn verify_build_config(path:&Path)->Result<VerifiedBuild> {
    verify_build_config_with(path,0,Path::new(RUNSC_LAUNCHER))
}

/// Migration switch (D9, Stages 1-8): the declared `version` alone selects the
/// rules. No `version` (today's QEMU hosts) or `1` is v1, `2` is gVisor, and
/// anything else is unsupported. `root_uid` and `launcher` are fixed in
/// production and injectable only so tests can run unprivileged.
fn verify_build_config_with(path:&Path,root_uid:u32,launcher:&Path)->Result<VerifiedBuild> {
    let bytes=private(path)?;
    let value:serde_json::Value=serde_json::from_slice(&bytes)?;
    let fields=value.as_object().context("runtime configuration must be an object")?;
    match fields.get("version") {
        None=>verify_v1_build_config(bytes,&value,false),
        Some(version) if *version==1=>verify_v1_build_config(bytes,&value,true),
        Some(version) if *version==2=>verify_v2_build_config(bytes,&value,root_uid,launcher),
        Some(_)=>anyhow::bail!(VERSION_UNSUPPORTED),
    }
}

/// Today's QEMU rules, unchanged apart from tolerating an explicit `"version": 1`.
fn verify_v1_build_config(bytes:Vec<u8>,value:&serde_json::Value,versioned:bool)->Result<VerifiedBuild> {
    use sha2::{Digest,Sha256};
    use std::io::Read;
    let fields=value.as_object().context("runtime configuration must be an object")?;
    let required=["qemu","kernel","busybox","firmware","data_dir","library_dir","module_dir","modules","memory_mb"];
    let optional=["toolchain","registry","cargo_git","ort_cache"];
    ensure!(required.iter().all(|key|fields.contains_key(*key)) && fields.keys().all(|key|required.contains(&key.as_str()) || optional.contains(&key.as_str())
        || (versioned && key=="version")),"invalid runtime fields");
    ensure!(value["memory_mb"].as_u64().is_some_and(|memory|(512..=4096).contains(&memory)),"invalid runtime memory");
    let modules=value["modules"].as_array().filter(|modules|!modules.is_empty() && modules.len()<=32).context("invalid modules")?;
    let trusted=|path:&Path|->Result<std::fs::Metadata> {
        ensure!(path.is_absolute(),"runtime path must be absolute");
        let metadata=path.metadata()?;
        ensure!((metadata.uid()==0 || metadata.uid()==unsafe{libc::geteuid()}) && metadata.mode() & 0o022==0,"runtime artifact is not trusted");
        Ok(metadata)
    };
    for key in ["data_dir","library_dir","module_dir","toolchain","registry","cargo_git","ort_cache"] {
        if optional.contains(&key) && value.get(key).is_none() {continue;}
        let path=Path::new(value[key].as_str().context("runtime directory missing")?);
        ensure!(path.is_absolute() && path.is_dir(),"invalid runtime directory");
        if key=="ort_cache" {ensure!(path.canonicalize()?==path,"ONNX dependency cache must be a literal directory");}
        if !matches!(key,"registry"|"cargo_git"|"ort_cache") {trusted(path)?;}
    }
    let mut paths=BTreeMap::new();
    for key in ["qemu","kernel","busybox","firmware"] {
        paths.insert(key.to_owned(),PathBuf::from(value[key].as_str().context("runtime artifact missing")?));
    }
    for (index,module) in modules.iter().enumerate() {
        paths.insert(format!("module-{index}"),PathBuf::from(module.as_str().context("invalid module")?));
    }
    let mut hashes=BTreeMap::new();
    for (name,path) in paths {
        let metadata=trusted(&path)?;ensure!(metadata.is_file() && metadata.len()<=512*1024*1024,"invalid runtime file");
        let canonical=path.canonicalize()?;
        let mut file=std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(canonical)?;
        let before=file.metadata()?;
        ensure!(before.dev()==metadata.dev() && before.ino()==metadata.ino(),"runtime file changed during open");
        let mut digest=Sha256::new();let mut buffer=[0u8;65536];let mut read=0u64;
        loop {let count=file.read(&mut buffer)?;if count==0 {break;}read+=count as u64;
            ensure!(read<=metadata.len(),"runtime file grew while hashing");digest.update(&buffer[..count]);}
        let after=file.metadata()?;
        ensure!(read==before.len() && before.mtime()==after.mtime() && before.mtime_nsec()==after.mtime_nsec()
            && before.ctime()==after.ctime() && before.ctime_nsec()==after.ctime_nsec(),"runtime file changed while hashing");
        hashes.insert(name,format!("{:x}",digest.finalize()));
    }
    Ok((format!("{:x}",Sha256::digest(bytes)),hashes))
}

fn is_sha256(value:&serde_json::Value)->bool {
    value.as_str().is_some_and(|sha|sha.len()==64 && sha.bytes().all(|b|b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// Hash one pinned file without following a final symlink. It must be a
/// regular file owned by `root_uid` with no group or other write bit.
fn pinned_digest(path:&Path,root_uid:u32)->Option<String> {
    use sha2::{Digest,Sha256};
    use std::io::Read;
    let mut file=std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW|libc::O_NONBLOCK).open(path).ok()?;
    let before=file.metadata().ok()?;
    if !before.is_file() || before.uid()!=root_uid || before.mode() & 0o022!=0 || before.len()>512*1024*1024 {return None;}
    let mut digest=Sha256::new();let mut buffer=[0u8;65536];let mut read=0u64;
    loop {let count=file.read(&mut buffer).ok()?;if count==0 {break;}read+=count as u64;
        if read>before.len() {return None;}digest.update(&buffer[..count]);}
    let after=file.metadata().ok()?;
    (read==before.len() && before.mtime()==after.mtime() && before.mtime_nsec()==after.mtime_nsec()
        && before.ctime()==after.ctime() && before.ctime_nsec()==after.ctime_nsec()).then(||format!("{:x}",digest.finalize()))
}

/// D9 v2: every file in `gvisor_dir` must be declared in `gvisor_manifest`
/// and match it, every directory and file there must be root-owned without
/// group/other write, and no symlink or special file may appear.
fn verify_gvisor_dir(dir:&Path,manifest:&serde_json::Value,root_uid:u32)->Option<BTreeMap<String,String>> {
    use std::collections::BTreeSet;
    fn walk(root:&Path,at:&Path,depth:usize,root_uid:u32,files:&mut BTreeSet<String>)->Option<()> {
        let metadata=std::fs::symlink_metadata(at).ok()?;
        if depth>16 || !metadata.is_dir() || metadata.uid()!=root_uid || metadata.mode() & 0o022!=0 {return None;}
        for entry in std::fs::read_dir(at).ok()? {
            let entry=entry.ok()?;let kind=entry.file_type().ok()?;
            if kind.is_dir() {walk(root,&entry.path(),depth+1,root_uid,files)?;}
            else if kind.is_file() {
                files.insert(entry.path().strip_prefix(root).ok()?.to_str()?.to_owned());
                if files.len()>256 {return None;}
            } else {return None;}
        }
        Some(())
    }
    let entries=manifest.as_object().filter(|entries|!entries.is_empty() && entries.len()<=256)?;
    for (relative,sha) in entries {
        if relative.split('/').any(|part|part.is_empty() || part=="." || part=="..") || !is_sha256(sha) {return None;}
    }
    let mut actual=BTreeSet::new();walk(dir,dir,0,root_uid,&mut actual)?;
    if actual!=entries.keys().cloned().collect::<BTreeSet<_>>() {return None;}
    let mut hashes=BTreeMap::new();
    for (relative,expected) in entries {
        let digest=pinned_digest(&dir.join(relative),root_uid)?;
        if expected.as_str()!=Some(digest.as_str()) {return None;}
        hashes.insert(format!("gvisor/{relative}"),digest);
    }
    Some(hashes)
}

/// D9 v2 (gVisor). The same required, optional and forbidden keys as the
/// Python `Runtime.load`; the QEMU keys and `data_dir` are forbidden.
fn verify_v2_build_config(bytes:Vec<u8>,value:&serde_json::Value,root_uid:u32,launcher:&Path)->Result<VerifiedBuild> {
    use sha2::{Digest,Sha256};
    let fields=value.as_object().context("runtime configuration must be an object")?;
    let required=["version","gvisor_dir","gvisor_manifest","launcher_sha256","memory_mb"];
    let optional=["toolchain","registry","cargo_git","ort_cache"];
    ensure!(required.iter().all(|key|fields.contains_key(*key)) && fields.keys().all(|key|required.contains(&key.as_str()) || optional.contains(&key.as_str())),"invalid runtime fields");
    ensure!(value["memory_mb"].as_u64().is_some_and(|memory|(512..=4096).contains(&memory)),"invalid runtime memory");
    let gvisor_dir=Path::new(value["gvisor_dir"].as_str().context("invalid gVisor directory")?);
    ensure!(gvisor_dir.is_absolute() && gvisor_dir.components().all(|part|matches!(part,std::path::Component::RootDir|std::path::Component::Normal(_))),
        "invalid gVisor directory");
    for key in optional {
        let Some(raw)=value.get(key) else {continue};
        let path=Path::new(raw.as_str().context("runtime directory missing")?);
        ensure!(path.is_absolute() && path.is_dir(),"invalid runtime directory");
        if key=="ort_cache" {ensure!(path.canonicalize()?==path,"ONNX dependency cache must be a literal directory");}
        if key=="toolchain" {
            let metadata=path.metadata()?;
            ensure!((metadata.uid()==0 || metadata.uid()==unsafe{libc::geteuid()}) && metadata.mode() & 0o022==0,"runtime artifact is not trusted");
        }
    }
    let mut hashes=verify_gvisor_dir(gvisor_dir,&value["gvisor_manifest"],root_uid).ok_or_else(||anyhow::anyhow!(GVISOR_MISMATCH))?;
    let expected=&value["launcher_sha256"];
    let digest=is_sha256(expected).then(||pinned_digest(launcher,root_uid)).flatten()
        .filter(|digest|expected.as_str()==Some(digest.as_str())).ok_or_else(||anyhow::anyhow!(LAUNCHER_MISMATCH))?;
    hashes.insert("launcher".into(),digest);
    Ok((format!("{:x}",Sha256::digest(bytes)),hashes))
}

/// A preflight rejection is authoritative only for the observed declaration.
/// Success is not a role/resource/live readiness claim; launch revalidates it.
pub fn preflight() -> Result<RuntimeReport> {
    let report=inspect();
    ensure!(report.status=="native-guest-verified","native-runtime:{}",report.status);
    ensure!(report.build_status=="build-declaration-verified","native-runtime:{}",report.build_status);
    Ok(report)
}

#[derive(Debug,Serialize)]
pub struct ProviderRuntimeReport {
    pub status:String,
    pub executable_sha256:Option<String>,
}

pub fn provider_runtime(provider:&str)->ProviderRuntimeReport {
    let observed=(||->Result<ProviderRuntimeReport>{
        let path=std::env::var_os("AUGMENTAGENT_NATIVE_VM_POLICY").context("policy-missing")?;
        let policy:Policy=serde_json::from_slice(&private(Path::new(&path))?).context("policy-invalid")?;
        ensure!(policy.version==1 && policy.providers.contains_key(provider),"route-undeclared");
        Ok(inspect_provider(&policy.guest_runtime,provider))
    })();
    observed.unwrap_or(ProviderRuntimeReport{status:"provider-runtime-declaration-unavailable".into(),executable_sha256:None})
}

fn inspect_provider(guest:&Path,provider:&str)->ProviderRuntimeReport {
    let observed=(||->Result<String>{
        let (key,default)=match provider {"claude"=>("CLAUDE_CLI","claude"),"codex"|"qwen"|"glm"=>("CODEX_CLI","codex"),_=>anyhow::bail!("provider-runtime-unsupported")};
        let program=PathBuf::from(std::env::var_os(key).unwrap_or_else(||default.into()));
        let executable=if program.is_absolute(){program} else {
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_else(||"/usr/bin:/bin".into()))
                .map(|root|root.join(&program)).find(|path|path.is_file()).context("provider-executable-missing")?
        };
        provider_runtime_at(guest,provider,&executable)
    })();
    match observed {
        Ok(hash)=>ProviderRuntimeReport{status:"executable-compatible".into(),executable_sha256:Some(hash)},
        Err(error)=>ProviderRuntimeReport{status:error.to_string(),executable_sha256:None},
    }
}

fn provider_runtime_at(guest:&Path,_provider:&str,executable:&Path)->Result<String> {
    let executable=executable.canonicalize().context("provider-executable-missing")?;
    let mut file=std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(&executable).context("provider-executable-unreadable")?;
    let metadata=file.metadata().context("provider-executable-unreadable")?;
    ensure!(metadata.is_file() && (metadata.uid()==0 || metadata.uid()==unsafe{libc::geteuid()})
        && metadata.mode() & 0o022==0 && metadata.mode() & 0o111!=0 && metadata.len()<=512*1024*1024,"provider-executable-untrusted");
    let digest=cached_file_digest(&mut file,&metadata,"provider-executable-unreadable","provider-executable-changed")?;
    // Match the launcher's executable-based companion contract, including
    // Codex-backed routes. A fixture executable is not a live provider proof.
    if executable.file_name().is_none_or(|name|name!="codex") {return Ok(digest);}
    let manifest:serde_json::Value=serde_json::from_slice(&private(&guest.join("manifest.json")).context("provider-runtime-manifest-unavailable")?).context("provider-runtime-manifest-invalid")?;
    let entries=manifest["native_companions"][&digest].as_array().filter(|entries|entries.len()==1).context("provider-runtime-companion-missing")?;
    let entry=&entries[0];ensure!(entry["name"]=="codex-code-mode-host","provider-runtime-companion-invalid");
    let relative=entry["path"].as_str().context("provider-runtime-companion-invalid")?;
    ensure!(!relative.split('/').any(|part|part.is_empty()||part=="."||part==".."),"provider-runtime-companion-invalid");
    let hash=entry["sha256"].as_str().context("provider-runtime-companion-invalid")?;
    ensure!(manifest["files"].as_array().is_some_and(|files|files.iter().any(|file|file["path"]==relative && file["sha256"]==hash)),"provider-runtime-companion-unmanifested");
    let mut path=guest.to_path_buf();
    for part in relative.split('/') {path.push(part);ensure!(!std::fs::symlink_metadata(&path).context("provider-runtime-companion-missing")?.file_type().is_symlink(),"provider-runtime-companion-invalid");}
    let mut file=std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path).context("provider-runtime-companion-missing")?;
    let metadata=file.metadata().context("provider-runtime-companion-invalid")?;
    ensure!(metadata.is_file() && metadata.len()<=128*1024*1024,"provider-runtime-companion-invalid");
    ensure!(cached_file_digest(&mut file,&metadata,"provider-runtime-companion-unreadable","provider-runtime-companion-changed")?==hash,
        "provider-runtime-companion-digest-mismatch");
    Ok(digest)
}

// Revalidate identity and permissions on every dispatch. Immutable file bytes
// need hashing only once per metadata generation; in-place edits, replacements
// and permission changes invalidate this bounded process-local cache.
fn cached_file_digest(file:&mut std::fs::File,metadata:&std::fs::Metadata,unreadable:&'static str,changed:&'static str)->Result<String> {
    use sha2::{Digest,Sha256};
    use std::io::Read;
    use std::sync::{Mutex,OnceLock};
    type Identity=(u64,u64,u64,i64,i64,i64,i64,u32,u32);
    fn identity(m:&std::fs::Metadata)->Identity {(m.dev(),m.ino(),m.len(),m.mtime(),m.mtime_nsec(),m.ctime(),m.ctime_nsec(),m.mode(),m.uid())}
    static CACHE:OnceLock<Mutex<BTreeMap<Identity,String>>>=OnceLock::new();
    let cache=CACHE.get_or_init(||Mutex::new(BTreeMap::new()));
    let key=identity(metadata);
    let cached=cache.lock().map_err(|_|anyhow::anyhow!("provider-digest-cache-unavailable"))?.get(&key).cloned();
    if let Some(hash)=cached {
        ensure!(identity(&file.metadata().context(unreadable)?)==key,"{changed}");
        return Ok(hash);
    }
    let mut digest=Sha256::new();let mut bytes=0u64;let mut buffer=[0u8;65536];
    loop {let count=file.read(&mut buffer).context(unreadable)?;if count==0{break;}
        bytes+=count as u64;ensure!(bytes<=metadata.len(),"{changed}");digest.update(&buffer[..count]);}
    ensure!(bytes==metadata.len() && identity(&file.metadata().context(unreadable)?)==key,"{changed}");
    let digest=format!("{:x}",digest.finalize());
    let mut cache=cache.lock().map_err(|_|anyhow::anyhow!("provider-digest-cache-unavailable"))?;
    if cache.len()>=64 {cache.clear();}
    cache.insert(key,digest.clone());
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn provider_digest_cache_invalidates_in_place_edits_and_permission_changes() {
        let root=tempfile::tempdir().unwrap();let path=root.path().join("synthetic-provider");
        for bytes in [b"first-executable",b"other-executable"] {
            std::fs::write(&path,bytes).unwrap();std::fs::set_permissions(&path,std::fs::Permissions::from_mode(0o700)).unwrap();
            let expected=format!("{:x}",Sha256::digest(bytes));
            for _ in 0..2 {assert_eq!(provider_runtime_at(root.path(),"claude",&path).unwrap(),expected);}
        }
        std::fs::set_permissions(&path,std::fs::Permissions::from_mode(0o722)).unwrap();
        assert!(provider_runtime_at(root.path(),"claude",&path).is_err());
    }
    use sha2::{Digest,Sha256};
    #[test]
    fn codex_runtime_must_match_the_current_executable_and_manifested_companion() {
        for scenario in ["valid","updated-executable","missing-map","unmanifested","changed-companion"] {
            let root=tempfile::tempdir().unwrap();let executable=root.path().join("codex");
            write(&executable,b"native executable").unwrap();
            std::fs::set_permissions(&executable,std::fs::Permissions::from_mode(0o700)).unwrap();
            let digest=format!("{:x}",Sha256::digest(b"native executable"));
            let companion=root.path().join("companion");write(&companion,b"native companion").unwrap();
            let hash=format!("{:x}",Sha256::digest(b"native companion"));
            let mut manifest=serde_json::json!({"version":1,"files":[{"path":"companion","sha256":hash}],
                "native_companions":{digest.clone():[{"name":"codex-code-mode-host","path":"companion","sha256":hash}]}});
            match scenario {
                "updated-executable"=>std::fs::write(&executable,b"updated native executable").unwrap(),
                "missing-map"=>manifest["native_companions"]=serde_json::json!({}),
                "unmanifested"=>manifest["files"]=serde_json::json!([]),
                "changed-companion"=>std::fs::write(&companion,b"changed companion").unwrap(),
                _=>(),
            }
            write(&root.path().join("manifest.json"),manifest.to_string().as_bytes()).unwrap();
            let result=provider_runtime_at(root.path(),"codex",&executable);
            assert_eq!(result.is_ok(),scenario=="valid","{scenario}: {result:?}");
            if scenario=="valid" {assert_eq!(result.unwrap(),digest);}
        }
    }
    #[test]
    fn build_runtime_requires_complete_trusted_declaration_and_hashes_executables() {
        for scenario in ["valid","ort-cache","ort-cache-symlink","ort-cache-missing","missing","public-config","writable-artifact","unknown-field","bad-memory","no-modules"] {
            let root=tempfile::tempdir().unwrap();let config=root.path().join("runtime.json");
            let mut value=serde_json::json!({"memory_mb":1024,"modules":[]});
            for key in ["qemu","kernel","busybox","firmware","module"] {
                let path=root.path().join(key);write(&path,b"trusted fixture").unwrap();
                if key=="module" {value["modules"]=serde_json::json!([path]);} else {value[key]=serde_json::to_value(path).unwrap();}
            }
            for key in ["data_dir","library_dir","module_dir"] {
                let path=root.path().join(key);std::fs::create_dir(&path).unwrap();
                std::fs::set_permissions(&path,std::fs::Permissions::from_mode(0o700)).unwrap();value[key]=serde_json::to_value(path).unwrap();
            }
            match scenario {
                "ort-cache"|"ort-cache-symlink"|"ort-cache-missing"=>{
                    let cache=root.path().join("ort");std::fs::create_dir(&cache).unwrap();
                    let selected=if scenario=="ort-cache-symlink" {
                        let alias=root.path().join("alias");std::os::unix::fs::symlink(&cache,&alias).unwrap();alias
                    } else if scenario=="ort-cache-missing" {root.path().join("missing-cache")} else {cache};
                    value["ort_cache"]=serde_json::to_value(selected).unwrap();
                },
                "unknown-field"=>value["unexpected"]=true.into(),
                "bad-memory"=>value["memory_mb"]=1.into(),
                "no-modules"=>value["modules"]=serde_json::json!([]),
                "writable-artifact"=>std::fs::set_permissions(root.path().join("qemu"),std::fs::Permissions::from_mode(0o666)).unwrap(),
                _=>(),
            }
            if scenario!="missing" {write(&config,value.to_string().as_bytes()).unwrap();}
            if scenario=="public-config" {std::fs::set_permissions(&config,std::fs::Permissions::from_mode(0o644)).unwrap();}
            let result=verify_build_config(&config);
            assert_eq!(result.is_ok(),matches!(scenario,"valid"|"ort-cache"),"{scenario}: {result:?}");
            if let Ok((hash,artifacts))=result {
                assert_eq!(hash,format!("{:x}",Sha256::digest(value.to_string().as_bytes())));
                assert_eq!(artifacts.len(),5);
                assert_eq!(artifacts["qemu"],format!("{:x}",Sha256::digest(b"trusted fixture")));
            }
        }
    }

    fn sha(bytes:&[u8])->String {format!("{:x}",Sha256::digest(bytes))}
    fn mode(path:&Path,mode:u32) {std::fs::set_permissions(path,std::fs::Permissions::from_mode(mode)).unwrap();}
    /// A v1 (QEMU) declaration exactly as hosts carry it today: no `version` key.
    fn v1_fixture(root:&Path)->serde_json::Value {
        let mut value=serde_json::json!({"memory_mb":1024});
        for key in ["qemu","kernel","busybox","firmware","module"] {
            let path=root.join(format!("v1-{key}"));write(&path,b"trusted fixture").unwrap();
            if key=="module" {value["modules"]=serde_json::json!([path]);} else {value[key]=serde_json::to_value(path).unwrap();}
        }
        for key in ["data_dir","library_dir","module_dir"] {
            let path=root.join(format!("v1-{key}"));std::fs::create_dir(&path).unwrap();mode(&path,0o700);
            value[key]=serde_json::to_value(path).unwrap();
        }
        value
    }
    /// A v2 (gVisor) declaration: `runsc` plus `gvisor-bin/`, every file pinned, plus the launcher.
    fn v2_fixture(root:&Path)->(serde_json::Value,PathBuf) {
        let gvisor=root.join("gvisor");std::fs::create_dir_all(gvisor.join("gvisor-bin")).unwrap();
        let mut manifest=serde_json::Map::new();
        for (relative,bytes) in [("runsc",&b"runsc fixture"[..]),("gvisor-bin/gvisor_sentry",&b"sentry fixture"[..])] {
            let path=gvisor.join(relative);std::fs::write(&path,bytes).unwrap();mode(&path,0o755);
            manifest.insert(relative.into(),sha(bytes).into());
        }
        mode(&gvisor.join("gvisor-bin"),0o755);mode(&gvisor,0o755);
        let launcher=root.join("jarvis-runsc");std::fs::write(&launcher,b"launcher fixture").unwrap();mode(&launcher,0o755);
        (serde_json::json!({"version":2,"gvisor_dir":gvisor,"gvisor_manifest":manifest,
            "launcher_sha256":sha(b"launcher fixture"),"memory_mb":1024}),launcher)
    }
    fn check(root:&Path,name:&str,value:&serde_json::Value,uid:u32,launcher:&Path)->(Result<VerifiedBuild>,String) {
        let config=root.join(name);let _=std::fs::remove_file(&config);write(&config,value.to_string().as_bytes()).unwrap();
        let result=verify_build_config_with(&config,uid,launcher);let status=build_status(&result,&config);(result,status)
    }
    fn euid()->u32 {unsafe{libc::geteuid()}}
    fn build_status(result:&Result<VerifiedBuild>,path:&Path)->String {
        match result {Ok(_)=>"build-declaration-verified".into(),Err(error)=>build_error_status(error,path).into()}
    }
    #[test]
    fn v2_build_config_required_optional_and_forbidden_keys() {
        let root=tempfile::tempdir().unwrap();let (base,launcher)=v2_fixture(root.path());
        let (result,status)=check(root.path(),"valid.json",&base,euid(),&launcher);
        let (_,artifacts)=result.unwrap();assert_eq!(status,"build-declaration-verified");
        assert_eq!(artifacts["launcher"],sha(b"launcher fixture"));
        assert_eq!(artifacts["gvisor/runsc"],sha(b"runsc fixture"));
        assert_eq!(artifacts["gvisor/gvisor-bin/gvisor_sentry"],sha(b"sentry fixture"));
        for key in ["toolchain","registry","cargo_git","ort_cache"] {
            let dir=root.path().join(key);std::fs::create_dir(&dir).unwrap();mode(&dir,0o700);
            let mut value=base.clone();value[key]=serde_json::to_value(&dir).unwrap();
            let (result,_)=check(root.path(),"optional.json",&value,euid(),&launcher);
            assert!(result.is_ok(),"optional {key}: {result:?}");
        }
        for key in ["version","gvisor_dir","gvisor_manifest","launcher_sha256","memory_mb"] {
            let mut value=base.clone();value.as_object_mut().unwrap().remove(key);
            let (result,_)=check(root.path(),"required.json",&value,euid(),&launcher);
            assert!(result.is_err(),"required {key} missing must be rejected");
        }
        let v1=v1_fixture(root.path());
        for key in ["qemu","kernel","busybox","firmware","library_dir","module_dir","modules","data_dir","unexpected"] {
            let mut value=base.clone();value[key]=v1.get(key).cloned().unwrap_or(true.into());
            let (result,status)=check(root.path(),"forbidden.json",&value,euid(),&launcher);
            assert!(result.is_err(),"forbidden {key} must be rejected");
            assert_eq!(status,"build-runtime-invalid","{key}");
        }
        for memory in [serde_json::json!(511),serde_json::json!(4097),serde_json::json!("1024")] {
            let mut value=base.clone();value["memory_mb"]=memory.clone();
            assert!(check(root.path(),"memory.json",&value,euid(),&launcher).0.is_err(),"memory {memory}");
        }
        let mut value=base.clone();value["gvisor_dir"]="relative/gvisor".into();
        assert!(check(root.path(),"relative.json",&value,euid(),&launcher).0.is_err());
    }
    #[test]
    fn v1_and_v2_build_configs_load_side_by_side() {
        let root=tempfile::tempdir().unwrap();
        let v1=v1_fixture(root.path());let (v2,launcher)=v2_fixture(root.path());
        let (result,status)=check(root.path(),"v1.json",&v1,euid(),&launcher);
        assert_eq!(status,"build-declaration-verified","{result:?}");
        let (hash,artifacts)=result.unwrap();
        assert_eq!(hash,sha(v1.to_string().as_bytes()));assert_eq!(artifacts.len(),5);
        assert_eq!(artifacts["qemu"],sha(b"trusted fixture"));
        // The production entry point still validates v1 exactly as before.
        let config=root.path().join("v1-production.json");write(&config,v1.to_string().as_bytes()).unwrap();
        assert_eq!(verify_build_config(&config).unwrap().1,artifacts);
        let mut explicit=v1.clone();explicit["version"]=1.into();
        assert!(check(root.path(),"v1-explicit.json",&explicit,euid(),&launcher).0.is_ok());
        let (result,status)=check(root.path(),"v2.json",&v2,euid(),&launcher);
        assert_eq!(status,"build-declaration-verified","{result:?}");
        assert_eq!(result.unwrap().0,sha(v2.to_string().as_bytes()));
        for version in [serde_json::json!(3),serde_json::json!(0),serde_json::json!("2"),serde_json::Value::Null] {
            let mut value=v2.clone();value["version"]=version.clone();
            assert_eq!(check(root.path(),"unknown.json",&value,euid(),&launcher).1,"build-config-version-unsupported","{version}");
        }
        // A v1 key set under version 2 is a schema error, not a version error.
        let mut mixed=v1.clone();mixed["version"]=2.into();
        assert_eq!(check(root.path(),"mixed.json",&mixed,euid(),&launcher).1,"build-runtime-invalid");
        assert_eq!(build_status(&verify_build_config(&root.path().join("absent.json")),&root.path().join("absent.json")),"build-runtime-missing");
    }
    #[test]
    fn gvisor_manifest_and_launcher_mismatches_have_distinct_statuses() {
        for scenario in ["changed","extra","missing","group-writable","dir-writable","symlink","unpinned-owner","manifest-traversal","manifest-bad-hash",
            "launcher-hash","launcher-writable","launcher-owner","launcher-missing","launcher-bad-hash"] {
            let root=tempfile::tempdir().unwrap();let (mut value,mut launcher)=v2_fixture(root.path());
            let gvisor=root.path().join("gvisor");let mut uid=euid();
            match scenario {
                "changed"=>std::fs::write(gvisor.join("gvisor-bin/gvisor_sentry"),b"swapped sentry").unwrap(),
                "extra"=>{std::fs::write(gvisor.join("gvisor-bin/extra"),b"extra").unwrap();mode(&gvisor.join("gvisor-bin/extra"),0o755);},
                "missing"=>std::fs::remove_file(gvisor.join("runsc")).unwrap(),
                "group-writable"=>mode(&gvisor.join("runsc"),0o775),
                "dir-writable"=>mode(&gvisor.join("gvisor-bin"),0o777),
                "symlink"=>{std::fs::remove_file(gvisor.join("runsc")).unwrap();std::os::unix::fs::symlink(&launcher,gvisor.join("runsc")).unwrap();},
                "unpinned-owner"=>uid=uid.wrapping_add(1),
                "manifest-traversal"=>{value["gvisor_manifest"]["../jarvis-runsc"]=sha(b"launcher fixture").into();},
                "manifest-bad-hash"=>value["gvisor_manifest"]["runsc"]="not-a-hash".into(),
                "launcher-hash"=>value["launcher_sha256"]=sha(b"other launcher").into(),
                "launcher-writable"=>mode(&launcher,0o775),
                // A file owned by someone other than the pinned owner: the system shell.
                "launcher-owner"=>launcher=PathBuf::from("/bin/sh"),
                "launcher-missing"=>launcher=root.path().join("absent-launcher"),
                "launcher-bad-hash"=>value["launcher_sha256"]="LAUNCHER".into(),
                _=>unreachable!(),
            }
            let (result,status)=check(root.path(),"runtime.json",&value,uid,&launcher);
            let expected=if scenario.starts_with("launcher") {"build-config-launcher-mismatch"} else {"build-config-gvisor-mismatch"};
            assert_eq!(status,expected,"{scenario}: {result:?}");
        }
    }
    #[test]
    fn runtime_readiness_verifies_bytes_inventory_and_never_repairs_artifacts() {
        for scenario in ["valid","missing","changed","extra","symlink","traversal","duplicate","public","missing-manifest"] {
            let root=tempfile::tempdir().unwrap();
            let guest=root.path().join("guest");std::fs::create_dir(&guest).unwrap();
            std::fs::set_permissions(&guest,std::fs::Permissions::from_mode(0o700)).unwrap();
            let artifact=guest.join("python");std::fs::write(&artifact,b"runtime fixture").unwrap();
            let entry=serde_json::json!({"path":"python","sha256":format!("{:x}",Sha256::digest(b"runtime fixture"))});
            let mut manifest=serde_json::json!({"version":1,"files":[entry.clone()]});
            match scenario {
                "missing"=>std::fs::remove_file(&artifact).unwrap(),
                "changed"=>std::fs::write(&artifact,b"modified runtime").unwrap(),
                "extra"=>std::fs::write(guest.join("undeclared"),b"extra").unwrap(),
                "symlink"=>{std::fs::remove_file(&artifact).unwrap();std::os::unix::fs::symlink("/etc/hosts",&artifact).unwrap();},
                "traversal"=>manifest["files"][0]["path"]="../escape".into(),
                "duplicate"=>manifest["files"].as_array_mut().unwrap().push(entry),
                "public"=>std::fs::set_permissions(&guest,std::fs::Permissions::from_mode(0o755)).unwrap(),
                _=>(),
            }
            if scenario!="missing-manifest" {std::fs::write(guest.join("manifest.json"),manifest.to_string()).unwrap();}
            let policy=root.path().join("policy.json");
            write(&policy,serde_json::json!({"version":1,"runtime_config":"/runtime.json","guest_runtime":guest,
                "state_root":root.path(),"memory_mb":1024,"max_state_bytes":8589934592u64,"max_sessions":16,"providers":{}}).to_string().as_bytes()).unwrap();
            let before=std::fs::read(&policy).unwrap();
            let report=inspect_at(Some(&policy));
            assert_eq!(report.status=="native-guest-verified",scenario=="valid","{scenario}: {}",report.status);
            assert!(!report.live_verified);
            if scenario=="valid" {assert_eq!(report.verified_files,1);assert_eq!(report.verified_bytes,15);}
            assert_eq!(std::fs::read(&policy).unwrap(),before);
            if scenario=="changed" {assert_eq!(std::fs::read(&artifact).unwrap(),b"modified runtime");}
        }
    }
}
