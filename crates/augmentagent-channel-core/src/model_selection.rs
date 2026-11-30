//! Owner-selected model profiles. Discord conversation overrides and the
//! daemon default live in a small private file; each request snapshots one.
use crate::providers::ProviderKind;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u32,
    default: Option<String>,
    conversations: std::collections::BTreeMap<String, String>,
}

impl State {
    fn read(path: &Path) -> anyhow::Result<Self> {
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    version: 1,
                    ..Self::default()
                })
            }
            Err(error) => return Err(error.into()),
        };
        let info = file.metadata()?;
        anyhow::ensure!(
            info.is_file()
                && info.uid() == unsafe { libc::geteuid() }
                && info.permissions().mode() & 0o077 == 0,
            "model selection file is not private"
        );
        let mut raw = Vec::new();
        file.take(65537).read_to_end(&mut raw)?;
        anyhow::ensure!(raw.len() <= 65536, "model selection file is too large");
        let state: Self = serde_json::from_slice(&raw)?;
        anyhow::ensure!(state.version == 1, "unsupported model selection version");
        for value in state.default.iter().chain(state.conversations.values()) {
            anyhow::ensure!(
                profile(value).is_some(),
                "invalid model profile in selection file"
            );
        }
        Ok(state)
    }
}

fn profile(name: &str) -> Option<ProviderKind> {
    match ProviderKind::parse(name) {
        Some(kind @ (ProviderKind::Claude | ProviderKind::Qwen | ProviderKind::Glm | ProviderKind::Codex)) => Some(kind),
        _ => None,
    }
}

/// The operator's runtime pause gate. It is checked at dispatch as well as
/// selection time because a persisted choice can outlive a profile shutdown.
pub fn runtime_profile_enabled(kind: ProviderKind) -> bool {
    let flag = match kind {
        ProviderKind::Qwen => "AUGMENTAGENT_MODEL_QWEN_ENABLED",
        ProviderKind::Glm => "AUGMENTAGENT_MODEL_GLM_ENABLED",
        ProviderKind::Yolo => crate::yolo::ENABLED_ENV,
        _ => return true,
    };
    std::env::var(flag).ok().as_deref() == Some("1")
}

/// A Discord channel ID (digits), or (#1292) a transport-neutral
/// conversation storage key (`v1|<len>:<platform>|…`, as
/// `SurfaceConversationRef::storage_key` writes it): printable ASCII from a
/// narrow set, bounded, never a path or free text. Or (#2858) a Jarvis
/// Dashboard thread, `web:<thread uuid>` in lowercase hyphenated form, as
/// the web turn runner scopes its channel tools.
fn valid_conversation_key(id: &str) -> bool {
    let discord = !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_digit());
    let surface = id.starts_with("v1|")
        && id.len() <= 256
        && id.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'|' | b':' | b'.' | b'/' | b'_' | b'-')
        })
        && !id.contains("..");
    let web = id.strip_prefix("web:").is_some_and(|thread| {
        thread.len() == 36
            && thread.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
            })
    });
    discord || surface || web
}

struct Lock(std::fs::File);
impl Drop for Lock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

pub struct SelectionStore {
    path: PathBuf,
}

tokio::task_local! { pub static SELECTED_PROFILE: Option<ProviderKind>; }

tokio::task_local! {
    /// #1292 — the model selection a surface turn resolved for its own
    /// conversation (Slack keys it by the transport-neutral conversation,
    /// not a Discord channel). The query handler uses it on the legacy
    /// (non-native) route in place of a Discord channel lookup.
    pub static CONVERSATION_SELECTION: Option<ProviderKind>;
}

/// `Some(selection)` inside a surface turn that resolved one (the inner
/// `None` meaning "no selection: use the route"), `None` outside.
pub fn conversation_selection() -> Option<Option<ProviderKind>> {
    CONVERSATION_SELECTION.try_with(|selected| *selected).ok()
}

pub fn current() -> anyhow::Result<Option<ProviderKind>> {
    match SELECTED_PROFILE.try_with(|profile| *profile) {
        Ok(profile) => Ok(profile),
        Err(_) => {
            #[cfg(test)]
            if std::env::var_os("AUGMENTAGENT_MODEL_SELECTION_CONFIG").is_none() {
                return Ok(None);
            }
            SelectionStore::new(config_path()).selected(None)
        }
    }
}

impl SelectionStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn lock(&self) -> anyhow::Result<Lock> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("invalid model selection path"))?;
        std::fs::create_dir_all(parent)?;
        let mut lock_path = self.path.as_os_str().to_os_string();
        lock_path.push(".lock");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(PathBuf::from(lock_path))?;
        let info = file.metadata()?;
        anyhow::ensure!(
            info.is_file()
                && info.uid() == unsafe { libc::geteuid() }
                && info.permissions().mode() & 0o077 == 0,
            "model selection lock is not private"
        );
        anyhow::ensure!(
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0,
            "model selection lock failed"
        );
        Ok(Lock(file))
    }

    pub fn selected(&self, conversation: Option<&str>) -> anyhow::Result<Option<ProviderKind>> {
        // Writers publish by atomic rename. One open observes a complete old
        // or new snapshot; a read must not create directories or lock files.
        let state = State::read(&self.path)?;
        let name = conversation
            .and_then(|id| state.conversations.get(id))
            .or(state.default.as_ref());
        Ok(name.and_then(|name| profile(name)))
    }

    pub fn describe(
        &self,
        conversation: &str,
    ) -> anyhow::Result<(Option<ProviderKind>, &'static str)> {
        let _lock = self.lock()?;
        let state = State::read(&self.path)?;
        if let Some(name) = state.conversations.get(conversation) {
            Ok((profile(name), "conversation"))
        } else if let Some(name) = state.default.as_ref() {
            Ok((profile(name), "daemon default"))
        } else {
            Ok((None, "existing route"))
        }
    }

    pub fn set(
        &self,
        conversation: Option<&str>,
        selected: Option<ProviderKind>,
    ) -> anyhow::Result<()> {
        let name = selected
            .map(|kind| {
                anyhow::ensure!(profile(kind.name()).is_some(), "unsupported model profile");
                Ok::<_, anyhow::Error>(kind.name().to_string())
            })
            .transpose()?;
        if let Some(id) = conversation {
            anyhow::ensure!(valid_conversation_key(id), "invalid conversation id");
        }
        let _lock = self.lock()?;
        let mut state = State::read(&self.path)?;
        match conversation {
            Some(id) => match name {
                Some(name) => {
                    state.conversations.insert(id.into(), name);
                }
                None => {
                    state.conversations.remove(id);
                }
            },
            None => state.default = name,
        }
        let parent = self.path.parent().expect("validated path");
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        temp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        serde_json::to_writer(&mut temp, &state)?;
        temp.as_file().sync_all()?;
        temp.persist(&self.path)?;
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    }
}

/// Parse a Discord text command without invoking an LLM. Invalid model
/// commands are still consumed so they cannot become agent instructions.
pub fn run_command(
    store: &SelectionStore,
    channel_id: &str,
    text: &str,
    available: impl Fn(ProviderKind) -> Result<(), String>,
) -> Option<String> {
    let mut words = text.split_whitespace();
    if !matches!(words.next(), Some("/model" | "model")) {
        return None;
    }
    let args: Vec<_> = words.collect();
    let reply = match args.as_slice() {
        [] | ["help"] => "Usage: /model list | status | set claude|codex|qwen|glm [scope:default] | reset [scope:default]".into(),
        ["list"] => "Profiles: claude (Claude Code), codex (Codex CLI), qwen (Runpod), glm (Runpod). Use /model status for the current selection.".into(),
        ["status"] => match store.describe(channel_id) {
            Ok((Some(profile), source)) => {
                let readiness = match available(profile) {
                    Ok(()) => "ready".to_string(),
                    Err(reason) => reason,
                };
                format!("Model: {} ({source}). Effective model: {}. Readiness: {readiness}. Fallback: disabled for this selection. New calls use it; running calls keep their snapshot.",
                    profile.name(), profile.name())
            }
            Ok((None, source)) => format!("Model: existing route ({source}). Effective model: chosen by the configured route at dispatch. Readiness: configured chain. Fallback: configured chain policy. Running calls keep their snapshot."),
            Err(error) => format!("Model status unavailable: {error}"),
        },
        ["reset"] | ["reset", "scope:default"] => {
            let scope = if args.len() == 2 { None } else { Some(channel_id) };
            match store.set(scope, None) {
                Ok(()) => format!("Model selection reset for {}.", if scope.is_some() { "this conversation" } else { "daemon default" }),
                Err(error) => format!("Model selection unchanged: {error}"),
            }
        }
        [name] | ["set", name] | ["set", name, "scope:default"] => {
            let scope = if args.len() == 3 { None } else { Some(channel_id) };
            match profile(name) {
                None if name.eq_ignore_ascii_case("yolo") => "Use /yolo to start a yolo thread.".into(),
                None => "Unknown model. Choose claude, codex, qwen, or glm.".into(),
                Some(kind) => match available(kind) {
                    Err(reason) => format!("Model selection unchanged: {reason}"),
                    Ok(()) => match store.set(scope, Some(kind)) {
                        Ok(()) => format!("Model set to {} for {}. Running calls keep their current model.", kind.name(),
                            if scope.is_some() { "this conversation" } else { "daemon default" }),
                        Err(error) => format!("Model selection unchanged: {error}"),
                    }
                },
            }
        }
        _ => "Invalid /model command. Use /model help.".into(),
    };
    Some(reply)
}

pub fn config_path() -> PathBuf {
    std::env::var_os("AUGMENTAGENT_MODEL_SELECTION_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let root = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
                });
            root.join("augmentagent/model-selection.json")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_profile_command_uses_the_same_pause_gate() {
        let temp = tempfile::tempdir().unwrap();
        let store = SelectionStore::new(temp.path().join("selection.json"));
        assert!(run_command(&store, "42", "model qwen", |_| Err("paused".into())).unwrap().contains("paused"));
        assert_eq!(store.selected(Some("42")).unwrap(), None);
        assert!(run_command(&store, "42", "/model codex", |_| Ok(())).unwrap().contains("Model set to codex"));
        assert_eq!(store.selected(Some("42")).unwrap(), Some(ProviderKind::Codex));
    }

    #[test]
    fn claude_and_codex_commands_persist_and_reset() {
        let temp = tempfile::tempdir().unwrap();
        let store = SelectionStore::new(temp.path().join("selection.json"));
        for kind in [ProviderKind::Claude, ProviderKind::Codex] {
            let reply = run_command(&store, "123", &format!("/model set {}", kind.name()), |_| Ok(())).unwrap();
            assert!(reply.contains(&format!("set to {}", kind.name())), "{reply}");
            assert_eq!(SelectionStore::new(temp.path().join("selection.json")).selected(Some("123")).unwrap(), Some(kind));
        }
        run_command(&store, "123", "/model reset", |_| Ok(()));
        assert_eq!(store.selected(Some("123")).unwrap(), None);
    }

    #[test]
    fn conversation_override_survives_restart_and_reset_restores_default() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("selection.json");
        let store = SelectionStore::new(&path);
        store.set(None, Some(ProviderKind::Codex)).unwrap();
        store.set(Some("1001"), Some(ProviderKind::Qwen)).unwrap();
        let restarted = SelectionStore::new(&path);
        assert_eq!(
            restarted.selected(Some("1001")).unwrap(),
            Some(ProviderKind::Qwen)
        );
        assert_eq!(
            restarted.selected(Some("1002")).unwrap(),
            Some(ProviderKind::Codex)
        );
        restarted.set(Some("1001"), None).unwrap();
        assert_eq!(
            store.selected(Some("1001")).unwrap(),
            Some(ProviderKind::Codex)
        );
    }

    /// #1292 — a Slack conversation is keyed by its transport-neutral storage
    /// key, never a Discord snowflake; both live in the same file.
    #[test]
    fn surface_conversation_keys_persist_beside_discord_channel_ids() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("selection.json");
        let store = SelectionStore::new(&path);
        let slack = "v1|5:slack|14:team:T00000001|9:D00000001|N";
        let thread =
            "v1|5:slack|31:enterprise:E00000001/team:T00000001|9:C00000001|S17:1700000100.000100";
        store.set(Some(slack), Some(ProviderKind::Codex)).unwrap();
        store.set(Some(thread), Some(ProviderKind::Qwen)).unwrap();
        store.set(Some("123"), Some(ProviderKind::Claude)).unwrap();
        let restarted = SelectionStore::new(&path);
        assert_eq!(
            restarted.selected(Some(slack)).unwrap(),
            Some(ProviderKind::Codex)
        );
        assert_eq!(
            restarted.selected(Some(thread)).unwrap(),
            Some(ProviderKind::Qwen)
        );
        assert_eq!(
            restarted.selected(Some("123")).unwrap(),
            Some(ProviderKind::Claude)
        );
        assert_eq!(restarted.describe(slack).unwrap().1, "conversation");
        for bad in [
            "",
            "not a key",
            "slack|D1",
            "v1|../../x y",
            &format!("v1|{}", "9".repeat(300)),
        ] {
            assert!(
                store.set(Some(bad), Some(ProviderKind::Codex)).is_err(),
                "{bad:?}"
            );
        }
        store.set(Some(slack), None).unwrap();
        assert_eq!(store.selected(Some(slack)).unwrap(), None);
    }

    /// #2858 — a Jarvis Dashboard thread is keyed `web:<thread uuid>` (the
    /// web turn runner's tool scope); the model-switch tool must be able to
    /// persist a choice for it, beside Discord channel IDs.
    #[test]
    fn web_thread_keys_persist_beside_discord_channel_ids() {
        let temp = tempfile::tempdir().unwrap();
        let store = SelectionStore::new(temp.path().join("selection.json"));
        let web = "web:01a224cc-5b7e-4c1d-9f3a-2b8e6d4c0a11";
        store.set(Some(web), Some(ProviderKind::Codex)).unwrap();
        store.set(Some("123"), Some(ProviderKind::Claude)).unwrap();
        assert_eq!(store.describe(web).unwrap(), (Some(ProviderKind::Codex), "conversation"));
        assert_eq!(store.selected(Some("123")).unwrap(), Some(ProviderKind::Claude));
        assert!(run_command(&store, web, "/model set claude", |_| Ok(())).unwrap().contains("set to claude"));
        assert_eq!(store.selected(Some(web)).unwrap(), Some(ProviderKind::Claude));
        for bad in [
            "web:",
            "web:not-a-uuid",
            "web:../../etc/passwd",
            "web:01a224cc-5b7e-4c1d-9f3a-2b8e6d4c0a11/x",
            "web:01A224CC-5B7E-4C1D-9F3A-2B8E6D4C0A11 ",
            "WEB:01a224cc-5b7e-4c1d-9f3a-2b8e6d4c0a11",
        ] {
            assert!(store.set(Some(bad), Some(ProviderKind::Codex)).is_err(), "{bad:?}");
        }
        store.set(Some(web), None).unwrap();
        assert_eq!(store.selected(Some(web)).unwrap(), None);
    }

    #[tokio::test]
    async fn a_surface_turn_carries_its_conversation_selection_to_the_legacy_route() {
        assert_eq!(conversation_selection(), None);
        CONVERSATION_SELECTION
            .scope(Some(ProviderKind::Qwen), async {
                assert_eq!(conversation_selection(), Some(Some(ProviderKind::Qwen)));
            })
            .await;
        CONVERSATION_SELECTION
            .scope(None, async {
                assert_eq!(conversation_selection(), Some(None));
            })
            .await;
    }

    #[test]
    fn invalid_profile_cannot_change_persisted_selection() {
        let temp = tempfile::tempdir().unwrap();
        let store = SelectionStore::new(temp.path().join("selection.json"));
        store.set(None, Some(ProviderKind::Codex)).unwrap();
        assert!(store.set(None, Some(ProviderKind::Cerebras)).is_err());
        assert_eq!(store.selected(None).unwrap(), Some(ProviderKind::Codex));
    }

    #[test]
    fn commands_are_deterministic_and_paused_models_do_not_mutate_state() {
        let temp = tempfile::tempdir().unwrap();
        let store = SelectionStore::new(temp.path().join("selection.json"));
        let check = |kind| {
            if kind == ProviderKind::Glm {
                Err("GLM paused".into())
            } else {
                Ok(())
            }
        };
        assert!(run_command(&store, "123", "/models set qwen", check).is_none());
        assert!(run_command(&store, "123", "/model set qwen", check)
            .unwrap()
            .contains("set to qwen"));
        assert!(run_command(&store, "123", "/model set glm", check)
            .unwrap()
            .contains("GLM paused"));
        assert_eq!(
            store.selected(Some("123")).unwrap(),
            Some(ProviderKind::Qwen)
        );
        assert!(run_command(&store, "123", "/model status", check)
            .unwrap()
            .contains("conversation"));
        run_command(&store, "123", "/model reset", check);
        assert_eq!(store.selected(Some("123")).unwrap(), None);
    }

    #[test]
    fn status_reports_readiness_source_and_fallback_without_calling_a_model() {
        let temp = tempfile::tempdir().unwrap();
        let store = SelectionStore::new(temp.path().join("selection.json"));
        store.set(None, Some(ProviderKind::Codex)).unwrap();
        store.set(Some("123"), Some(ProviderKind::Qwen)).unwrap();
        let calls = std::cell::Cell::new(0);
        let check = |kind| {
            calls.set(calls.get() + 1);
            if kind == ProviderKind::Qwen { Err("Qwen is paused".into()) } else { Ok(()) }
        };
        let paused = run_command(&store, "123", "/model status", check).unwrap();
        assert!(paused.contains("qwen") && paused.contains("conversation"), "{paused}");
        assert!(paused.contains("Qwen is paused") && paused.contains("Fallback: disabled"), "{paused}");
        let inherited = run_command(&store, "456", "/model status", check).unwrap();
        assert!(inherited.contains("codex") && inherited.contains("daemon default"), "{inherited}");
        assert!(inherited.contains("Readiness: ready") && inherited.contains("Fallback: disabled"), "{inherited}");
        assert_eq!(calls.get(), 2, "status performs only readiness checks, no inference");
    }

    #[test]
    fn discord_default_scope_applies_only_to_unpinned_conversations() {
        let temp = tempfile::tempdir().unwrap();
        let store = SelectionStore::new(temp.path().join("selection.json"));
        let available = |_| Ok(());
        assert!(run_command(&store, "123", "/model set qwen scope:default", available)
            .unwrap().contains("daemon default"));
        assert_eq!(store.selected(Some("123")).unwrap(), Some(ProviderKind::Qwen));
        assert_eq!(store.selected(Some("456")).unwrap(), Some(ProviderKind::Qwen));
        run_command(&store, "123", "/model set codex", available);
        run_command(&store, "456", "/model set glm scope:default", available);
        assert_eq!(store.selected(Some("123")).unwrap(), Some(ProviderKind::Codex));
        assert_eq!(store.selected(Some("456")).unwrap(), Some(ProviderKind::Glm));
        assert_eq!(store.selected(None).unwrap(), Some(ProviderKind::Glm));
        run_command(&store, "123", "/model reset", available);
        assert_eq!(store.selected(Some("123")).unwrap(), Some(ProviderKind::Glm));
    }

    #[test]
    fn concurrent_channel_updates_remain_valid_and_isolated() {
        let temp = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(SelectionStore::new(temp.path().join("selection.json")));
        std::thread::scope(|scope| {
            for channel in 1000..1020 {
                let store = store.clone();
                scope.spawn(move || {
                    store
                        .set(Some(&channel.to_string()), Some(ProviderKind::Qwen))
                        .unwrap()
                });
            }
        });
        for channel in 1000..1020 {
            assert_eq!(
                store.selected(Some(&channel.to_string())).unwrap(),
                Some(ProviderKind::Qwen)
            );
        }
        assert_eq!(store.selected(Some("9999")).unwrap(), None);
    }

    #[test]
    fn yolo_is_not_selectable_and_points_at_its_own_command() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("selection.json");
        let store = SelectionStore::new(&path);
        for command in ["/model yolo", "model set yolo", "/model set YOLO scope:default"] {
            let reply = run_command(&store, "123", command, |_| Ok(())).unwrap();
            assert_eq!(reply, "Use /yolo to start a yolo thread.", "{command}");
        }
        assert!(!path.exists(), "nothing is written");
        assert!(store.set(Some("123"), Some(ProviderKind::Yolo)).is_err());
        assert_eq!(store.selected(Some("123")).unwrap(), None);
    }

    #[test]
    fn malformed_state_fails_closed_without_replacing_it() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("selection.json");
        std::fs::write(&path, b"{broken").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let store = SelectionStore::new(&path);
        assert!(store.set(Some("123"), Some(ProviderKind::Qwen)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{broken");
    }

    #[tokio::test]
    async fn running_call_keeps_its_profile_after_a_switch() {
        let temp = tempfile::tempdir().unwrap();
        let store = SelectionStore::new(temp.path().join("selection.json"));
        store.set(Some("123"), Some(ProviderKind::Qwen)).unwrap();
        let selected = store.selected(Some("123")).unwrap();
        SELECTED_PROFILE
            .scope(selected, async {
                assert_eq!(current().unwrap(), Some(ProviderKind::Qwen));
                store.set(Some("123"), Some(ProviderKind::Codex)).unwrap();
                tokio::task::yield_now().await;
                assert_eq!(current().unwrap(), Some(ProviderKind::Qwen));
            })
            .await;
        assert_eq!(store.selected(Some("123")).unwrap(), Some(ProviderKind::Codex));
    }
}
