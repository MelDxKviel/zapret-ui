use crate::contracts::{RunningMode, RuntimeStatus, Strategy};
use crate::ports::{Runner, ServiceCtl};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use sysinfo::System;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::Mutex;
use tokio::time::{timeout, Duration};

extern "system" {
    fn GenerateConsoleCtrlEvent(dwCtrlEvent: u32, dwProcessGroupId: u32) -> i32;
}

/// Refuse conflicting unmanaged installations instead of killing processes by
/// basename. Owned-process termination uses canonical paths separately.
pub(crate) fn ensure_no_interceptor() -> anyhow::Result<()> {
    let mut snapshot = System::new();
    snapshot.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    for (pid, process) in snapshot.processes() {
        let name = process.name().to_string_lossy();
        if ["winws", "winws.exe", "winws2", "winws2.exe"]
            .iter()
            .any(|expected| name.eq_ignore_ascii_case(expected))
        {
            anyhow::bail!(
                "An existing {name} process (PID {}) is still running. Stop that bypass before starting another engine",
                pid.as_u32()
            );
        }
    }
    Ok(())
}

pub struct ProcessRunner {
    install_dir: PathBuf,
    protected_dir: PathBuf,
    active_child: Arc<Mutex<Option<tokio::process::Child>>>,
    active_strategy_id: Arc<Mutex<Option<String>>>,
    active_started_at: Arc<Mutex<Option<Instant>>>,
    process_snapshot: Arc<Mutex<System>>,
    tcp_preflight: bool,
    interceptor_guard: bool,
    service_name: String,
}

impl ProcessRunner {
    pub fn new(install_dir: PathBuf) -> Self {
        Self {
            install_dir,
            protected_dir: crate::zapret::paths::service_install_dir(),
            active_child: Arc::new(Mutex::new(None)),
            active_strategy_id: Arc::new(Mutex::new(None)),
            active_started_at: Arc::new(Mutex::new(None)),
            process_snapshot: Arc::new(Mutex::new(System::new())),
            tcp_preflight: true,
            interceptor_guard: true,
            service_name: "zapret".to_string(),
        }
    }

    pub fn with_service_name(mut self, name: String) -> Self {
        self.service_name = name;
        // Custom service names are used by isolated test runners. Their file
        // ownership must also be scoped to the supplied installation directory.
        self.protected_dir = self.install_dir.clone();
        self
    }

    /// Disable the machine-wide TCP prerequisite for isolated process tests.
    /// Production runners keep it enabled by default.
    pub fn with_tcp_preflight(mut self, enabled: bool) -> Self {
        self.tcp_preflight = enabled;
        self
    }

    /// Tests use inert executable stubs and may run concurrently. Production
    /// keeps this guard enabled and refuses to overlap any unmanaged winws core.
    pub fn with_interceptor_guard(mut self, enabled: bool) -> Self {
        self.interceptor_guard = enabled;
        self
    }

    fn ensure_no_interceptor(&self) -> anyhow::Result<()> {
        if !self.interceptor_guard {
            return Ok(());
        }
        ensure_no_interceptor()
    }

    fn get_winws_path(&self) -> PathBuf {
        crate::zapret::paths::core_executable(&self.install_dir)
    }

    /// Canonical paths of managed copies, including an orphaned Windows beta
    /// process that may have survived a GUI self-update.
    fn owned_winws_paths(&self) -> Vec<PathBuf> {
        use crate::zapret::{
            batparse::{WINWS, WINWS2},
            paths,
        };
        let mut dirs = vec![self.install_dir.clone(), self.protected_dir.clone()];
        if self.service_name == "zapret" {
            dirs.push(paths::legacy_beta_service_dir());
            if let Some(root) = crate::app_dirs::root() {
                dirs.push(root.join("zapret2"));
            }
        }
        let mut owned = Vec::new();
        for dir in dirs {
            for executable in [
                dir.join("bin").join(WINWS2),
                dir.join("bin").join(WINWS),
                dir.join(WINWS),
            ] {
                if let Ok(path) = executable.canonicalize() {
                    owned.push(path);
                }
            }
        }
        owned
    }

    async fn stoppable_winws_paths(&self) -> anyhow::Result<Vec<PathBuf>> {
        let service = crate::zapret::service::WindowsServiceCtl::new(self.install_dir.clone())
            .with_service_name(self.service_name.clone())
            .with_owned_dir(self.protected_dir.clone());
        if service.status().await? != RunningMode::None {
            // A running service is managed through SCM, including old installations.
            return Ok(Vec::new());
        }
        Ok(self.owned_winws_paths())
    }

    fn is_owned_winws(&self, process: &sysinfo::Process, owned: &[PathBuf]) -> bool {
        let name = process.name().to_string_lossy();
        if !["winws", "winws.exe", "winws2", "winws2.exe"]
            .iter()
            .any(|exe| name.eq_ignore_ascii_case(exe))
        {
            return false;
        }
        process.exe().is_some_and(|exe| {
            let executable = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
            owned.contains(&executable)
        })
    }

    fn running_service(&self) -> Option<(PathBuf, Option<u32>)> {
        use windows_service::{
            service::ServiceAccess,
            service_manager::{ServiceManager, ServiceManagerAccess},
        };
        if let Ok(manager) =
            ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        {
            if let Ok(service) = manager.open_service(
                &self.service_name,
                ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG,
            ) {
                let owned_dirs = [
                    self.install_dir.clone(),
                    self.protected_dir.clone(),
                    crate::zapret::paths::legacy_beta_service_dir(),
                ];
                let owned = crate::zapret::service::service_belongs_to_dirs(
                    &self.service_name,
                    &service,
                    &owned_dirs,
                )
                .unwrap_or(false);
                if owned {
                    let status = service.query_status().ok()?;
                    if status.current_state == windows_service::service::ServiceState::Running {
                        let image = crate::zapret::service::service_executable(
                            &self.service_name,
                            &service,
                        )
                        .ok()?;
                        return Some((image, status.process_id));
                    }
                }
            }
        }
        None
    }
}

#[async_trait::async_trait]
impl Runner for ProcessRunner {
    async fn start(&self, strategy: &Strategy) -> anyhow::Result<u32> {
        let winws_path = self.get_winws_path();
        anyhow::ensure!(
            winws_path.is_file(),
            "Core executable not found at {winws_path:?}"
        );
        let executable = winws_path.file_name().unwrap_or_default().to_string_lossy();
        let mut active_child = self.active_child.lock().await;
        // If already running, stop it first
        if active_child.is_some() {
            drop(active_child);
            self.stop().await?;
            active_child = self.active_child.lock().await;
        }
        // The router has stopped owned engines. Never terminate an unmanaged
        // installation, and never start a second interceptor alongside it.
        self.ensure_no_interceptor()?;

        // Both Flowseal generations run this prerequisite in service.bat.
        // Refuse conflicting processes before attempting machine-wide changes.
        if self.tcp_preflight {
            if let Err(e) = crate::zapret::tcp::ensure_tcp_timestamps_enabled().await {
                tracing::warn!("TCP timestamps preflight failed; continuing process start: {e:#}");
            }
        }

        // Make sure the user list files winws expects exist (service.bat does this too).
        crate::zapret::batparse::ensure_user_lists(&self.install_dir)?;

        // winws.exe is launched with bin/ as the working directory (matches the .bat: `cd /d %BIN%`).
        let bin_dir = winws_path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| self.install_dir.clone());

        // Configure process command
        let mut cmd = tokio::process::Command::new(&winws_path);
        cmd.args(&strategy.winws_args);
        cmd.current_dir(&bin_dir);

        // Windows-specific flags: CREATE_NO_WINDOW (0x08000000) and CREATE_NEW_PROCESS_GROUP (0x00000200)
        #[cfg(windows)]
        {
            cmd.creation_flags(0x08000000 | 0x00000200);
        }

        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        cmd.kill_on_drop(true);

        let mut child = cmd.spawn()?;
        let pid = child
            .id()
            .ok_or_else(|| anyhow::anyhow!("Failed to get process ID"))?;

        // winws output goes through `tracing` (target "winws") rather than a raw
        // UiEvent::LogLine: that stamps every line with a local timestamp +
        // level, persists it to app.log and still reaches the in-app Logs page
        // via the UiWriter broadcast.
        let log_executable = executable.to_string();
        let stderr_executable = log_executable.clone();
        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(async move {
                let mut reader = BufReader::new(stdout);
                let mut buf = Vec::new();
                while let Ok(n) = reader.read_until(b'\n', &mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let line = String::from_utf8_lossy(&buf);
                    let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                    if !trimmed.is_empty() {
                        tracing::info!(target: "winws", executable = %log_executable, "{}", trimmed);
                    }
                    buf.clear();
                }
            });
        }

        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut buf = Vec::new();
                while let Ok(n) = reader.read_until(b'\n', &mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let line = String::from_utf8_lossy(&buf);
                    let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                    if !trimmed.is_empty() {
                        tracing::warn!(target: "winws", executable = %stderr_executable, "{}", trimmed);
                    }
                    buf.clear();
                }
            });
        }

        // Argument/Lua/driver initialization failures normally exit immediately.
        // Observe that failure before reporting a running engine to the GUI or
        // replacing a working engine in the router. The handle stays local, so
        // cancellation during this wait also kills the uncommitted child.
        match timeout(Duration::from_millis(200), child.wait()).await {
            Ok(Ok(status)) => anyhow::bail!(
                "{} exited during startup ({status}); inspect the core log for its argument or driver error",
                executable
            ),
            Ok(Err(error)) => anyhow::bail!(
                "Failed to verify {} startup: {error}",
                executable
            ),
            Err(_) => {}
        }

        *active_child = Some(child);
        *self.active_strategy_id.lock().await = Some(strategy.id.to_string());
        *self.active_started_at.lock().await = Some(Instant::now());

        Ok(pid)
    }

    async fn stop(&self) -> anyhow::Result<()> {
        // Retain the child and its metadata until termination is confirmed. If
        // Stop is cancelled or killing fails, the next action can still own it.
        let mut active_child = self.active_child.lock().await;
        if let Some(child) = active_child.as_mut() {
            let pid = child.id();
            if let Some(pid) = pid {
                #[cfg(windows)]
                unsafe {
                    if GenerateConsoleCtrlEvent(1, pid) == 0 {
                        // Not fatal — we fall back to kill below — but log why the
                        // graceful CTRL_BREAK shutdown didn't take.
                        tracing::warn!(
                            "GenerateConsoleCtrlEvent for pid {pid} failed: {}",
                            std::io::Error::last_os_error()
                        );
                    }
                }
            }

            // Wait for it to stop with timeout, fallback to kill/TerminateProcess
            match timeout(Duration::from_millis(2000), child.wait()).await {
                Ok(Ok(_)) => {
                    // Exited cleanly
                }
                _ => {
                    // Timeout or error, terminate it
                    child.kill().await.map_err(|e| {
                        anyhow::anyhow!("Failed to terminate winws process {pid:?}: {e}")
                    })?;
                }
            }
        }
        {
            // Also join detached owned copies, including protected-directory
            // orphans after SCM has stopped. Never terminate an active service
            // behind SCM's back, or a process from an unmanaged directory.
            let owned = self.stoppable_winws_paths().await?;

            let mut sys = System::new();
            sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
            for (pid, process) in sys.processes() {
                if self.is_owned_winws(process, &owned) {
                    let pid_val = pid.as_u32();
                    #[cfg(windows)]
                    unsafe {
                        if GenerateConsoleCtrlEvent(1, pid_val) == 0 {
                            tracing::warn!(
                                "GenerateConsoleCtrlEvent for pid {pid_val} failed: {}",
                                std::io::Error::last_os_error()
                            );
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    let killed = process.kill();
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                    let mut confirmation = System::new();
                    loop {
                        confirmation
                            .refresh_processes(sysinfo::ProcessesToUpdate::Some(&[*pid]), true);
                        if !confirmation.processes().contains_key(pid) {
                            break;
                        }
                        if tokio::time::Instant::now() >= deadline {
                            return Err(anyhow::anyhow!(
                                    "Owned winws process {pid_val} did not terminate (kill accepted: {killed})"
                                ));
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }

        active_child.take();
        *self.active_strategy_id.lock().await = None;
        *self.active_started_at.lock().await = None;
        Ok(())
    }

    async fn detect_running(&self) -> RuntimeStatus {
        let winws_exists = self.get_winws_path().is_file();
        let version = std::fs::read_to_string(self.install_dir.join("version.txt"))
            .ok()
            .map(|s| s.trim().to_string());

        let mut mode = RunningMode::None;
        let mut winws_pid = None;
        let mut uptime_secs = None;
        let mut spawned_child_exited = false;

        // 1. Most reliable: the process we spawned ourselves. Trust our handle.
        {
            let mut guard = self.active_child.lock().await;
            if let Some(child) = guard.as_mut() {
                match child.try_wait() {
                    Ok(None) => {
                        // Still running.
                        mode = RunningMode::UserProcess;
                        winws_pid = child.id();
                        uptime_secs = self
                            .active_started_at
                            .lock()
                            .await
                            .as_ref()
                            .map(|started| started.elapsed().as_secs());
                    }
                    _ => {
                        // Exited or errored: drop the dead handle.
                        *guard = None;
                        spawned_child_exited = true;
                    }
                }
            }
        }
        if spawned_child_exited {
            *self.active_strategy_id.lock().await = None;
            *self.active_started_at.lock().await = None;
        }

        // 2. Windows service.
        let service = (mode == RunningMode::None)
            .then(|| self.running_service())
            .flatten();
        if let Some((_, pid)) = &service {
            mode = RunningMode::SystemService;
            winws_pid = *pid;
        }
        let mut active_path = service.as_ref().map(|(path, _)| path.clone());

        // 3. Take at most one process snapshot when we need fallback detection or
        //    OS-derived uptime. While our own child is alive, the monotonic start
        //    time above avoids enumerating every Windows process on each poll.
        if mode == RunningMode::None || uptime_secs.is_none() {
            let owned = self.owned_winws_paths();
            let mut sys = self.process_snapshot.lock().await;
            sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
            let mut first_owned = None;
            let mut exact_pid = None;
            for (pid, process) in sys.processes() {
                if self.is_owned_winws(process, &owned) {
                    let observed = (
                        pid.as_u32(),
                        process.run_time(),
                        process.exe().map(PathBuf::from),
                    );
                    if Some(pid.as_u32()) == winws_pid {
                        exact_pid = Some(observed);
                        break;
                    }
                    first_owned.get_or_insert(observed);
                }
            }
            let observed = if winws_pid.is_some() {
                exact_pid
            } else {
                first_owned
            };
            if mode == RunningMode::None {
                if let Some((pid, run_time, executable)) = observed {
                    winws_pid = Some(pid);
                    active_path = executable;
                    mode = RunningMode::UserProcess;
                    uptime_secs = Some(run_time);
                }
            } else if uptime_secs.is_none() {
                uptime_secs = observed.map(|(_, run_time, _)| run_time);
            }
        }

        let active_strategy_id = self.active_strategy_id.lock().await.clone();
        let detected_strategy = if mode == RunningMode::None {
            None
        } else if mode == RunningMode::SystemService {
            active_path
                .as_deref()
                .and_then(crate::zapret::service::core_dir_for_image)
                .and_then(|dir| std::fs::read_to_string(dir.join(".zapret-ui-strategy")).ok())
                .map(|id| id.trim().to_string())
        } else {
            active_strategy_id
        };

        RuntimeStatus {
            installed: winws_exists,
            installed_version: version,
            running_mode: mode,
            active_strategy: detected_strategy,
            core_executable: crate::zapret::batparse::executable_name(&self.install_dir),
            active_executable: if let Some(path) = active_path {
                path.file_name().and_then(|name| {
                    [
                        crate::zapret::batparse::WINWS2,
                        crate::zapret::batparse::WINWS,
                    ]
                    .into_iter()
                    .find(|exe| name.eq_ignore_ascii_case(exe))
                })
            } else if mode != RunningMode::None {
                crate::zapret::batparse::executable_name(&self.install_dir)
            } else {
                None
            },
            winws_pid,
            service_installed: false,
            uptime_secs,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    #[tokio::test]
    async fn stop_joins_protected_orphan_without_touching_unmanaged_copy() {
        let root = tempfile::tempdir().unwrap();
        let protected = root.path().join("protected");
        let unmanaged = root.path().join("unmanaged");
        std::fs::create_dir_all(protected.join("bin")).unwrap();
        std::fs::create_dir_all(&unmanaged).unwrap();
        let source = root.path().join("stub.rs");
        std::fs::write(
            &source,
            "fn main() { std::thread::sleep(std::time::Duration::from_secs(30)); }",
        )
        .unwrap();
        let exe = protected.join("bin/winws2.exe");
        assert!(std::process::Command::new("rustc")
            .arg(source)
            .arg("-o")
            .arg(&exe)
            .status()
            .unwrap()
            .success());
        let foreign_exe = unmanaged.join("winws2.exe");
        std::fs::copy(&exe, &foreign_exe).unwrap();
        let spawn = |path| {
            let mut command = tokio::process::Command::new(path);
            command
                .creation_flags(0x0800_0000 | 0x0000_0200)
                .kill_on_drop(true);
            command.spawn().unwrap()
        };
        let mut owned_child = spawn(&exe);
        let mut foreign_child = spawn(&foreign_exe);
        let mut runner = ProcessRunner::new(root.path().join("user"))
            .with_service_name("zapret-test-protected-orphan".into())
            .with_tcp_preflight(false);
        runner.protected_dir = protected;
        assert_eq!(runner.detect_running().await.winws_pid, owned_child.id());
        runner.stop().await.unwrap();
        let owned_stopped = owned_child.try_wait().unwrap().is_some();
        let foreign_alive = foreign_child.try_wait().unwrap().is_none();
        foreign_child.kill().await.unwrap();
        assert!(owned_stopped);
        assert!(foreign_alive);
        assert_eq!(
            runner.detect_running().await.running_mode,
            RunningMode::None
        );
    }

    #[tokio::test]
    async fn cancelled_stop_keeps_the_child_handle_and_strategy_until_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let runner = ProcessRunner::new(tmp.path().to_path_buf())
            .with_tcp_preflight(false)
            .with_service_name("zapret-test-cancelled-stop".into());
        let system_cmd = crate::zapret::paths::system_executable("cmd.exe").unwrap();
        let powershell = system_cmd
            .parent()
            .unwrap()
            .join("WindowsPowerShell/v1.0/powershell.exe");
        let mut command = tokio::process::Command::new(powershell);
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Seconds 30",
        ]);
        command.creation_flags(0x0800_0000 | 0x0000_0200);
        command.kill_on_drop(true);
        let child = command.spawn().unwrap();
        let pid = child.id().unwrap();
        *runner.active_child.lock().await = Some(child);
        *runner.active_strategy_id.lock().await = Some("remembered".into());
        *runner.active_started_at.lock().await = Some(Instant::now());

        assert!(runner.stop().now_or_never().is_none());
        let status = runner.detect_running().await;
        assert_eq!(status.winws_pid, Some(pid));
        assert_eq!(status.active_strategy.as_deref(), Some("remembered"));
        timeout(Duration::from_secs(5), runner.stop())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            runner.detect_running().await.running_mode,
            RunningMode::None
        );
    }
}
