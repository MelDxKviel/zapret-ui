use crate::contracts::{
    AutoEngageOutcome, Category, DiscordCacheResult, GameFilterMode, HostsCheck, InstallStage,
    IpsetMode, MaintenanceStatus, RunningMode, RuntimeStatus, Strategy, StrategyTestResult,
};

pub type ProgressCb = Box<dyn Fn(InstallStage, u64, Option<u64>) + Send + Sync>;

/// Called before each strategy is tested: `(index_1based, total, strategy_id)`.
pub type TestProgressCb = Box<dyn Fn(u32, u32, &str) + Send + Sync>;

/// Called as a download streams: `(bytes_so_far, total_bytes_if_known)`.
pub type DownloadProgressCb = Box<dyn Fn(u64, Option<u64>) + Send + Sync>;

pub type TelegramStatusCb =
    std::sync::Arc<dyn Fn(crate::contracts::TelegramProxyStatus) + Send + Sync>;

#[async_trait::async_trait]
pub trait TelegramProxy: Send + Sync {
    /// Validate and normalize settings; generate a secret only when requested.
    fn prepare_settings(
        &self,
        settings: crate::contracts::TelegramProxySettings,
    ) -> anyhow::Result<crate::contracts::TelegramProxySettings>;
    async fn start(
        &self,
        settings: crate::contracts::TelegramProxySettings,
        on_status: TelegramStatusCb,
    ) -> anyhow::Result<()>;
    /// Cancels and joins the listener and every connection before returning.
    async fn stop(&self) -> anyhow::Result<()>;
    async fn is_running(&self) -> bool;
}

#[async_trait::async_trait]
pub trait Installer: Send + Sync {
    async fn is_installed(&self) -> bool;
    async fn installed_version(&self) -> Option<String>;
    async fn latest_version(&self) -> anyhow::Result<String>;
    async fn install_or_update(&self, on_progress: ProgressCb) -> anyhow::Result<()>;
}

/// Self-update for the zapret-ui binary itself (distinct from [`Installer`],
/// which manages the zapret *core*). The concrete adapter resolves the latest
/// published release from GitHub, downloads the new `zapret-ui.exe`, verifies
/// it and swaps it in for the running binary. The orchestrator relaunches.
#[async_trait::async_trait]
pub trait SelfUpdater: Send + Sync {
    /// The version this running binary was built as (e.g. `"v0.1.0"`).
    fn current_version(&self) -> String;
    /// Resolve a newer release with ready assets (e.g. `"v0.2.0"`), or return
    /// the current version when no downloadable update is available.
    async fn latest_version(&self) -> anyhow::Result<String>;
    /// Download the latest `zapret-ui.exe`, verify its checksum, and atomically
    /// replace the running binary on disk. Does **not** relaunch or exit — the
    /// caller spawns the freshly-written exe and terminates this process.
    async fn download_and_apply(&self, on_progress: DownloadProgressCb) -> anyhow::Result<()>;
}

#[async_trait::async_trait]
pub trait Runner: Send + Sync {
    async fn start(&self, strategy: &Strategy) -> anyhow::Result<u32>;
    async fn stop(&self) -> anyhow::Result<()>;
    async fn detect_running(&self) -> RuntimeStatus;
}

#[async_trait::async_trait]
pub trait ServiceCtl: Send + Sync {
    /// A registered service may still point at a retired bundle or core version.
    async fn needs_reinstall(&self) -> bool {
        false
    }
    async fn install(&self, strategy: &Strategy) -> anyhow::Result<()>;
    /// Stage the core in an administrator-owned directory and install/start it.
    async fn install_protected(&self, strategy: &Strategy) -> anyhow::Result<()> {
        self.install(strategy).await
    }
    #[cfg(windows)]
    async fn reinstall_stopped(&self, _strategy: &Strategy) -> anyhow::Result<()> {
        anyhow::bail!("Service replacement is unavailable")
    }
    #[cfg(windows)]
    async fn registered_strategy(&self) -> Option<String> {
        None
    }
    async fn remove(&self) -> anyhow::Result<()>;
    async fn start(&self) -> anyhow::Result<()>;
    async fn stop(&self) -> anyhow::Result<()>;
    async fn status(&self) -> anyhow::Result<RunningMode>;
    /// True if the service is registered with the SCM, regardless of run state.
    async fn is_installed(&self) -> bool;
}

pub trait StrategyCatalog: Send + Sync {
    fn all(&self) -> Vec<Strategy>;
    fn by_id(&self, id: &str) -> Option<Strategy>;
    fn by_category(&self, c: Category) -> Vec<Strategy>;
}

#[async_trait::async_trait]
pub trait StrategyTester: Send + Sync {
    /// Last completed or cancelled scan, including automatic selection, for
    /// persistence and display. Adapters without stored diagnostics return none.
    fn last_results(&self) -> Vec<StrategyTestResult> {
        Vec::new()
    }

    /// Run each strategy in turn, probe the target endpoints, and return the
    /// per-strategy results ranked best-first. `on_progress` fires before each
    /// strategy is started so the UI can show which one is being tested.
    /// Returns an empty vec if cancelled before any strategy completed.
    async fn test_all(
        &self,
        strategies: Vec<Strategy>,
        on_each: TestResultCb,
        on_progress: TestProgressCb,
    ) -> anyhow::Result<Vec<StrategyTestResult>>;

    /// Windows ranks candidates by successful HTTP/TLS checks, then ping and
    /// latency. macOS can stop after its first successful candidate. Candidate
    /// order preserves last-good priority when scores are equal.
    /// `on_progress` fires before each candidate. Honours [`Self::cancel`].
    async fn auto_engage(
        &self,
        candidates: Vec<Strategy>,
        on_progress: TestProgressCb,
    ) -> anyhow::Result<AutoEngageOutcome>;

    /// Automatic selection with one result per completed candidate. Adapters
    /// should emit results as they finish; legacy adapters replay their stored
    /// results at completion. Winner restart attempts do not emit duplicate rows.
    async fn auto_engage_with_results(
        &self,
        candidates: Vec<Strategy>,
        on_each: TestResultCb,
        on_progress: TestProgressCb,
    ) -> anyhow::Result<AutoEngageOutcome> {
        let outcome = self.auto_engage(candidates, on_progress).await;
        for result in self.last_results() {
            on_each(result);
        }
        outcome
    }

    /// Probe the *currently running* strategy (no start/stop) after a short
    /// settle wait, returning whether it still restores connectivity. Used by
    /// simple-mode fast-engage to verify the remembered strategy in the
    /// background while the user already sees the bypass as on.
    async fn verify(&self) -> anyhow::Result<bool>;

    /// Request cancellation of an in-flight `test_all`.
    fn cancel(&self);
}

/// Called as soon as a single strategy's result is ready (for incremental UI).
pub type TestResultCb = Box<dyn Fn(StrategyTestResult) + Send + Sync>;

/// The in-app port of the `service.bat` SETTINGS / UPDATES menu items: the game
/// filter, the ipset filter, and the ipset-list / hosts-file updaters. All
/// Most operations act on files inside the install dir. Updating Windows hosts
/// requires elevation and is handled through the one-shot elevated helper.
#[async_trait::async_trait]
pub trait Maintenance: Send + Sync {
    /// Read the current game-filter + ipset state from the install dir.
    async fn status(&self) -> MaintenanceStatus;
    /// Persist the game filter mode (writes/removes `utils\game_filter.enabled`).
    async fn set_game_filter(&self, mode: GameFilterMode) -> anyhow::Result<()>;
    async fn set_youtube_ws(&self, _mode: &str) -> anyhow::Result<()> {
        anyhow::bail!("YouTube WS is unavailable for this core")
    }
    /// Switch `ipset-all.txt` to the target any/none/loaded state (with backup).
    async fn set_ipset_mode(&self, mode: IpsetMode) -> anyhow::Result<()>;
    /// Download the latest ipset list into `lists\ipset-all.txt`. Returns the
    /// number of entries loaded (the caller builds the localized message).
    async fn update_ipset_list(&self) -> anyhow::Result<usize>;
    /// Download the repo hosts file and apply it to the system hosts file on
    /// Windows, preserving unrelated entries and making a backup first.
    async fn update_hosts_file(&self) -> anyhow::Result<HostsCheck>;
    /// Close Discord (if running) and delete its `Cache`/`Code Cache`/`GPUCache`
    /// folders under `%appdata%\discord`. Returns what was closed/cleared.
    async fn clear_discord_cache(&self) -> anyhow::Result<DiscordCacheResult>;
}
