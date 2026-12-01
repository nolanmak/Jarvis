//! Process-bound effective configuration evidence for the two serving roles.
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Stdio;
const HELPER: &str = include_str!("../../../scripts/autoship-deployment-readiness.py");
fn receipts() -> Result<PathBuf> {
    Ok(crate::build_storage::state_dir()?.join("autoship-effective-config"))
}
fn command() -> tokio::process::Command {
    let mut command = tokio::process::Command::new("/usr/bin/python3");
    command
        .args(["-I", "-c", HELPER])
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerStoreConfiguration {
    cwd:PathBuf,workflow_db:Option<String>,state_home:Option<String>,home:Option<String>,daily_cap:Option<String>,native_policy:Option<String>,
}
/// Descriptive settings only; never a workflow lease or admission grant.
pub(crate) struct WorkerWorkflowConfiguration {pub path:PathBuf,pub daily_cap:u32,pub native_policy:Option<PathBuf>}
fn resolve_worker_store(config:WorkerStoreConfiguration)->Result<WorkerWorkflowConfiguration> {
    anyhow::ensure!(config.cwd.is_absolute(),"worker cwd unavailable");
    let daily_cap=crate::self_improve::AutoPrLoop::cap_from(config.daily_cap.as_deref());
    let path=if let Some(path)=config.workflow_db {
        anyhow::ensure!(!path.is_empty(),"worker workflow store override is empty");PathBuf::from(path)
    } else {
        augmentagent_channel_core::state_dir::resolve(config.state_home.map(Into::into),
            Some(config.home.unwrap_or_else(||".".into()).into()))
            .context("worker state directory unavailable")?.join("autopr-workflow.sqlite3")
    };
    let native_policy=config.native_policy.map(|path|->Result<PathBuf> {
        anyhow::ensure!(!path.is_empty(),"worker native policy override is empty");
        let path=PathBuf::from(path);Ok(if path.is_absolute() {path}else {config.cwd.join(path)})
    }).transpose()?;
    Ok(WorkerWorkflowConfiguration {native_policy,path:if path.is_absolute() {path}else {config.cwd.join(path)},daily_cap})
}
/// Read the actual worker's private effective-configuration receipt. No native
/// admission, environment mutation, provider probe or workflow-store write.
pub(crate) async fn worker_workflow_configuration()->Result<WorkerWorkflowConfiguration> {
    anyhow::ensure!(cfg!(target_os="linux"),"effective worker configuration is unverified on this platform");
    let mut command=command();
    command.args(["--workflow-store","--receipts"]).arg(receipts()?);
    read_worker_store_configuration(command,std::time::Duration::from_secs(15)).await
}
async fn read_worker_store_configuration(mut command:tokio::process::Command,deadline:std::time::Duration)
    ->Result<WorkerWorkflowConfiguration> {
    command.stdin(Stdio::null()).kill_on_drop(true);
    let output=tokio::time::timeout(deadline,command.output()).await
        .context("worker workflow store configuration timed out")??;
    anyhow::ensure!(output.status.success() && output.stdout.len()<=16384,"worker workflow store configuration unavailable");
    resolve_worker_store(serde_json::from_slice(&output.stdout).context("worker workflow store configuration invalid")?)
}

pub async fn record(role: &str, dry_run: bool, external: bool) -> Result<()> {
    if !cfg!(target_os = "linux") {
        return Ok(());
    }
    anyhow::ensure!(
        matches!(role, "daemon" | "worker"),
        "invalid configuration role"
    );
    let mut command = command();
    command
        .args([
            "--record",
            role,
            "--pid",
            &std::process::id().to_string(),
            "--receipts",
        ])
        .arg(receipts()?);
    if dry_run {
        command.arg("--dry-run");
    }
    if external {
        command.arg("--external");
    }
    // Inherit the effective environment AFTER dotenv/bootstrap. The trusted
    // helper retains only its explicit non-credential allowlist in a private
    // atomic receipt tied to this parent's PID, boot and process birth.
    let output = tokio::time::timeout(std::time::Duration::from_secs(5), command.output())
        .await
        .context("effective configuration recording timed out")??;
    anyhow::ensure!(
        output.status.success(),
        "effective configuration recording failed"
    );
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Report {
    pub status: String,
    pub matches: bool,
    pub live_verified: bool,
    pub worker_running: bool,
    pub expected_active: bool,
    pub services: serde_json::Value,
    #[serde(default)]
    pub expected_executable_sha256: Option<String>,
    #[serde(default)]
    pub selected_policy_sha256: Option<String>,
    /// #3038 — the role this report was taken for; older helpers omit it.
    #[serde(default = "combined_role")]
    pub host_role: String,
}
fn combined_role() -> String {
    HostRole::Combined.as_str().into()
}

/// Where this host stands in the autoship split (#3036).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostRole {
    Combined,
    DaemonOnly,
    WorkerOnly,
}
impl HostRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::Combined => "combined",
            Self::DaemonOnly => "daemon-only",
            Self::WorkerOnly => "worker-only",
        }
    }
}
fn config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"))
}
/// Minimal private reader for `augmentagent/autopr-host-role`, with the
/// semantics #3037 specifies for `autopr_host_role::current()`; consolidate
/// onto that reader once it lands. Read on every call, never cached. Absent
/// is `combined`; anything that is not one known word fails closed.
fn read_host_role(path: &Path) -> Result<HostRole> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    const INVALID: &str = "autopr-host-role-invalid";
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HostRole::Combined),
        result => result.context(INVALID)?,
    };
    let metadata = file.metadata().context(INVALID)?;
    anyhow::ensure!(
        metadata.is_file() && metadata.uid() == unsafe { libc::geteuid() } && metadata.len() <= 64,
        INVALID
    );
    let mut text = String::new();
    file.take(65).read_to_string(&mut text).context(INVALID)?;
    anyhow::ensure!(text.len() <= 64, INVALID);
    match text.trim() {
        "combined" => Ok(HostRole::Combined),
        "daemon-only" => Ok(HostRole::DaemonOnly),
        "worker-only" => Ok(HostRole::WorkerOnly),
        _ => anyhow::bail!(INVALID),
    }
}
/// A worker-only host runs its pinned build, so it never names the
/// repository's `target/release` binary, which may not exist there.
fn helper_args(repo: &Path, config: &Path, receipts: &Path, role: HostRole) -> Vec<std::ffi::OsString> {
    let mut args = Vec::new();
    if role != HostRole::WorkerOnly {
        args.push("--binary".into());
        args.push(repo.join("target/release/augmentagent").into());
    }
    args.push("--selection".into());
    args.push(config.join("augmentagent/autoship-native.env").into());
    args.push("--receipts".into());
    args.push(receipts.into());
    args.push("--host-role".into());
    args.push(role.as_str().into());
    args
}
impl Report {
    pub(crate) fn unavailable(status: &str) -> Self {
        Self {
            status: status.into(),
            matches: false,
            live_verified: false,
            worker_running: false,
            expected_active: false,
            services: serde_json::json!({}),
            expected_executable_sha256: None,
            selected_policy_sha256: None,
            host_role: combined_role(),
        }
    }
    pub fn preflight(&self) -> Result<()> {
        anyhow::ensure!(self.matches && self.status == "configuration-matched", "workflow-deployment:{}",self.status);
        anyhow::ensure!(self.services["publish"]["status"]=="publish-ready"
            && self.services["publish"]["permits_attempt"]==true
            && self.services["publish"]["live_verified"]==false,
            "workflow-deployment:publish-smoke-unverified");
        Ok(())
    }
}
pub async fn inspect(repo: &Path) -> Report {
    if !cfg!(target_os = "linux") {
        return Report::unavailable("platform-unverified");
    }
    let Ok(receipts) = receipts() else {
        return Report::unavailable("state-directory-unavailable");
    };
    let config = config_home();
    let Ok(role) = read_host_role(&config.join("augmentagent/autopr-host-role")) else {
        return Report::unavailable("autopr-host-role-invalid");
    };
    let mut command = command();
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .args(helper_args(repo, &config, &receipts, role));
    for key in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let output =
        match tokio::time::timeout(std::time::Duration::from_secs(15), command.output()).await {
            Ok(Ok(output)) if output.status.success() && output.stdout.len() <= 65536 => output,
            Err(_) => return Report::unavailable("deployment-inspection-timeout"),
            _ => return Report::unavailable("deployment-inspection-unavailable"),
        };
    match serde_json::from_slice::<Report>(&output.stdout) {
        Ok(mut report)
            if !report.live_verified
                && (!report.matches || report.status == "configuration-matched")
                && (role != HostRole::WorkerOnly || report.host_role == role.as_str()) =>
        {
            if report.matches {
                report.services["publish"]=crate::self_improve::deployment_publish_smoke(repo).await;
                if report.services["publish"]["permits_attempt"]!=true {
                    report.matches=false;report.status="publish-smoke-unverified".into();
                }
            }
            report
        }
        _ => Report::unavailable("deployment-report-invalid"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inspect_passes_host_role_and_omits_missing_binary_for_worker_only() {
        let args=|role|helper_args(Path::new("/repo"),Path::new("/config"),Path::new("/receipts"),role)
            .into_iter().map(|arg|arg.into_string().unwrap()).collect::<Vec<_>>();
        assert_eq!(args(HostRole::Combined),["--binary","/repo/target/release/augmentagent","--selection",
            "/config/augmentagent/autoship-native.env","--receipts","/receipts","--host-role","combined"]);
        assert_eq!(args(HostRole::DaemonOnly),["--binary","/repo/target/release/augmentagent","--selection",
            "/config/augmentagent/autoship-native.env","--receipts","/receipts","--host-role","daemon-only"]);
        // A worker-only host runs its pinned build; no repository binary is read.
        assert_eq!(args(HostRole::WorkerOnly),["--selection","/config/augmentagent/autoship-native.env",
            "--receipts","/receipts","--host-role","worker-only"]);
        // Reports from a helper without the field remain combined.
        let report:Report=serde_json::from_value(serde_json::json!({"status":"service-configuration-unverified","matches":false,
            "live_verified":false,"worker_running":true,"expected_active":true,"services":{}})).unwrap();
        assert_eq!(report.host_role,"combined");
        assert_eq!(Report::unavailable("x").host_role,"combined");
    }
    #[test]
    fn host_role_reader_absent_is_combined_and_bad_content_fails_closed() {
        use std::os::unix::fs::PermissionsExt;
        let root=tempfile::tempdir().unwrap();
        let path=root.path().join("autopr-host-role");
        assert_eq!(read_host_role(&path).unwrap(),HostRole::Combined);
        for (content,role) in [("combined",HostRole::Combined),(" daemon-only\n",HostRole::DaemonOnly),("worker-only\n",HostRole::WorkerOnly)] {
            std::fs::write(&path,content).unwrap();
            assert_eq!(read_host_role(&path).unwrap(),role,"{content:?}");
        }
        for content in ["","  \n","worker","worker-only extra",&"w".repeat(65)] {
            std::fs::write(&path,content).unwrap();
            assert!(read_host_role(&path).is_err(),"{content:?}");
        }
        std::fs::remove_file(&path).unwrap();
        let target=root.path().join("target");std::fs::write(&target,"worker-only").unwrap();
        std::os::unix::fs::symlink(&target,&path).unwrap();
        assert!(read_host_role(&path).is_err(),"symlink");
        std::fs::remove_file(&path).unwrap();std::fs::create_dir(&path).unwrap();
        assert!(read_host_role(&path).is_err(),"directory");
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path,"worker-only").unwrap();std::fs::set_permissions(&path,std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(read_host_role(&path).is_err() || unsafe{libc::geteuid()}==0,"unreadable");
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn worker_store_helper_is_bounded_and_stops_on_timeout() {
        let root = tempfile::tempdir().unwrap();
        let pid_file = root.path().join("helper.pid");
        let mut command = tokio::process::Command::new("/usr/bin/python3");
        command.args(["-I", "-c", "import os,sys,time; from pathlib import Path; Path(sys.argv[1]).write_text(str(os.getpid())); time.sleep(60)"])
            .arg(&pid_file);
        let error = read_worker_store_configuration(command, std::time::Duration::from_secs(2))
            .await.err().expect("hanging helper must time out");
        assert!(format!("{error:#}").contains("timed out"));
        let pid = std::fs::read_to_string(pid_file).expect("helper started before deadline");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while Path::new(&format!("/proc/{pid}")).exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await.expect("timed-out helper must be killed and reaped");
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn worker_store_helper_preserves_success_and_refuses_bad_output() {
        for (script, accepted) in [
            (r#"print('{"cwd":"/worker","workflow_db":"db","state_home":null,"home":null,"daily_cap":"7","native_policy":null}')"#, true),
            ("print('invalid')", false),
            ("print('x' * 16385)", false),
            ("raise SystemExit(1)", false),
        ] {
            let mut command = tokio::process::Command::new("/usr/bin/python3");
            command.args(["-I", "-c", script]);
            let result = read_worker_store_configuration(command, std::time::Duration::from_secs(2)).await;
            assert_eq!(result.is_ok(), accepted, "{script}");
            if let Ok(config) = result {
                assert_eq!(config.path, PathBuf::from("/worker/db"));
                assert_eq!(config.daily_cap, 7);
            }
        }
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn worker_store_resolution_uses_worker_override_cwd_and_state_configuration() {
        let config=|workflow_db:Option<&str>,state_home:Option<&str>|WorkerStoreConfiguration {
            cwd:"/worker/cwd".into(),workflow_db:workflow_db.map(str::to_owned),state_home:state_home.map(str::to_owned),home:Some("/worker/home".into()),daily_cap:None,native_policy:None};
        assert_eq!(resolve_worker_store(config(Some("/worker/db"),None)).unwrap().path,PathBuf::from("/worker/db"));
        assert_eq!(resolve_worker_store(config(Some("relative.db"),Some("/other"))).unwrap().path,PathBuf::from("/worker/cwd/relative.db"));
        assert_eq!(resolve_worker_store(config(None,Some("/worker/state"))).unwrap().path,PathBuf::from("/worker/state/augmentagent/autopr-workflow.sqlite3"));
        let expected=augmentagent_channel_core::state_dir::resolve(None,Some("/worker/home".into())).unwrap().join("autopr-workflow.sqlite3");
        assert_eq!(resolve_worker_store(config(None,Some("relative"))).unwrap().path,expected);
        let mut homeless=config(None,None);homeless.home=None;
        let expected=PathBuf::from("/worker/cwd").join(augmentagent_channel_core::state_dir::resolve(None,Some(".".into())).unwrap()).join("autopr-workflow.sqlite3");
        assert_eq!(resolve_worker_store(homeless).unwrap().path,expected);
        let mut capped=config(None,None);capped.daily_cap=Some("7".into());
        assert_eq!(resolve_worker_store(capped).unwrap().daily_cap,7);
        let mut native=config(None,None);native.native_policy=Some("native/policy.json".into());
        assert_eq!(resolve_worker_store(native).unwrap().native_policy,Some(PathBuf::from("/worker/cwd/native/policy.json")));
        let mut native=config(None,None);native.native_policy=Some("".into());
        assert!(resolve_worker_store(native).is_err());
        assert!(resolve_worker_store(config(Some(""),None)).is_err());
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn startup_receipt_captures_loaded_configuration_without_credentials() {
        const CHILD: &str = "AUTOSHIP_EFFECTIVE_CONFIG_FIXTURE";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let status=std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact","autoship_deployment::tests::startup_receipt_captures_loaded_configuration_without_credentials","--nocapture"])
                .env_clear().env("PATH","/usr/bin:/bin").env("HOME",root.path())
                .env("XDG_STATE_HOME",root.path().join("state")).env(CHILD,root.path()).status().unwrap();
            assert!(status.success());
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let root = std::path::PathBuf::from(std::env::var_os(CHILD).unwrap());
        let envfile = root.join("loaded.env");
        std::fs::write(
            &envfile,
            "AUGMENTAGENT_REASONER_CHAIN=codex\nCODEX_API_KEY=private-fixture-never-record\nAUGMENTAGENT_AUTOPR_WORKFLOW_DB=private-worker.db\nAUGMENTAGENT_AUTOPR_DAILY_CAP=7\n",
        )
        .unwrap();
        dotenvy::from_path(&envfile).unwrap();
        let initial = std::fs::read("/proc/self/environ").unwrap();
        assert!(!initial
            .windows(b"AUGMENTAGENT_REASONER_CHAIN=codex".len())
            .any(|bytes| bytes == b"AUGMENTAGENT_REASONER_CHAIN=codex"));
        record("worker", false, true).await.unwrap();
        let directory = root.join("state/augmentagent/autoship-effective-config");
        let path = directory.join("worker.json");
        let bytes = std::fs::read(&path).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["config"]["AUGMENTAGENT_REASONER_CHAIN"], "codex");
        assert_eq!(value["config"]["AUGMENTAGENT_AUTOPR_WORKFLOW_DB"],"private-worker.db");
        assert_eq!(value["config"]["AUGMENTAGENT_AUTOPR_DAILY_CAP"],"7");
        assert_eq!(value["pid"], std::process::id());
        assert_eq!(value["role"], "worker");
        assert!(!String::from_utf8_lossy(&bytes).contains("private-fixture-never-record"));
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(
            directory.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        record("worker", false, true).await.unwrap();
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }
}

#[cfg(test)]
#[path="autoship_publish_readiness_tests.rs"]
mod publish_readiness_tests;
