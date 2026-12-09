//! Windows lifecycle coordination. One lock protects both process and SCM
//! actions: an interceptor is never started until every previous one has stopped.
use crate::contracts::{RunningMode, RuntimeStatus, Strategy};
use crate::ports::{Runner, ServiceCtl};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

pub struct EngineRuntime {
    pub runner: Arc<dyn Runner>,
    pub service: Arc<dyn ServiceCtl>,
}

impl EngineRuntime {
    pub fn new(install_dir: PathBuf) -> Self {
        use super::{process::ProcessRunner, service::WindowsServiceCtl};
        Self::from_adapters(
            Arc::new(ProcessRunner::new(install_dir.clone())),
            Arc::new(WindowsServiceCtl::new(install_dir)),
        )
    }

    fn from_adapters(runner: Arc<dyn Runner>, service: Arc<dyn ServiceCtl>) -> Self {
        let shared = Arc::new(Shared {
            runner,
            service,
            action: Mutex::new(()),
            last_started: Mutex::new(None),
        });
        Self {
            runner: Arc::new(CoordinatedRunner {
                shared: shared.clone(),
            }),
            service: Arc::new(CoordinatedService { shared }),
        }
    }
}

struct Shared {
    runner: Arc<dyn Runner>,
    service: Arc<dyn ServiceCtl>,
    action: Mutex<()>,
    last_started: Mutex<Option<Strategy>>,
}

impl Shared {
    async fn stop_process(&self) -> anyhow::Result<()> {
        self.runner.stop().await?;
        anyhow::ensure!(
            self.runner.detect_running().await.running_mode != RunningMode::UserProcess,
            "Previous process is still running; refusing to start another interceptor"
        );
        Ok(())
    }

    async fn stop_all(&self) -> anyhow::Result<()> {
        if self.service.status().await? != RunningMode::None {
            self.service.stop().await?;
            anyhow::ensure!(
                self.service.status().await? == RunningMode::None,
                "Previous service is still running; refusing to start another interceptor"
            );
        }
        self.stop_process().await?;
        anyhow::ensure!(
            self.runner.detect_running().await.running_mode == RunningMode::None,
            "Previous core has not stopped; refusing to start another interceptor"
        );
        Ok(())
    }
}

pub struct CoordinatedRunner {
    shared: Arc<Shared>,
}

#[async_trait::async_trait]
impl Runner for CoordinatedRunner {
    async fn start(&self, strategy: &Strategy) -> anyhow::Result<u32> {
        let _guard = self.shared.action.lock().await;
        let previous_service = self.shared.service.status().await? != RunningMode::None;
        let status = self.shared.runner.detect_running().await;
        let previous_strategy = self
            .shared
            .last_started
            .lock()
            .await
            .clone()
            .filter(|previous| {
                status.running_mode == RunningMode::UserProcess
                    && status.active_strategy.as_deref() == Some(previous.id.as_str())
            });
        self.shared.stop_all().await?;
        match self.shared.runner.start(strategy).await {
            Ok(pid) => {
                *self.shared.last_started.lock().await = Some(strategy.clone());
                Ok(pid)
            }
            Err(start_error) => {
                // A manual switch should not discard a working bypass merely
                // because the new binary/arguments failed. Explicit Stop clears
                // this fallback, so tester candidates are still independent.
                self.shared.stop_all().await.map_err(|cleanup| {
                    anyhow::anyhow!(
                        "{start_error:#}; failed to stop rejected candidate: {cleanup:#}"
                    )
                })?;
                let restored = if previous_service {
                    self.shared.service.start().await
                } else if let Some(previous) = previous_strategy {
                    self.shared.runner.start(&previous).await.map(|_| ())
                } else {
                    Ok(())
                };
                if let Err(restore_error) = restored {
                    anyhow::bail!(
                        "{start_error:#}; previous engine could not be restored: {restore_error:#}"
                    );
                }
                Err(start_error)
            }
        }
    }

    async fn stop(&self) -> anyhow::Result<()> {
        let _guard = self.shared.action.lock().await;
        self.shared.stop_all().await?;
        *self.shared.last_started.lock().await = None;
        Ok(())
    }

    async fn detect_running(&self) -> RuntimeStatus {
        let _guard = self.shared.action.lock().await;
        self.shared.runner.detect_running().await
    }
}

struct CoordinatedService {
    shared: Arc<Shared>,
}

#[async_trait::async_trait]
impl ServiceCtl for CoordinatedService {
    async fn install(&self, strategy: &Strategy) -> anyhow::Result<()> {
        let _guard = self.shared.action.lock().await;
        self.shared.stop_all().await?;
        self.shared.service.install(strategy).await
    }

    async fn install_protected(&self, strategy: &Strategy) -> anyhow::Result<()> {
        let _guard = self.shared.action.lock().await;
        // The service adapter snapshots the existing registration/running state
        // before stopping it, so failed replacement can restore that state.
        self.shared.stop_process().await?;
        self.shared.service.install_protected(strategy).await
    }

    async fn reinstall_stopped(&self, strategy: &Strategy) -> anyhow::Result<()> {
        let _guard = self.shared.action.lock().await;
        self.shared.stop_process().await?;
        self.shared.service.reinstall_stopped(strategy).await
    }

    async fn registered_strategy(&self) -> Option<String> {
        let _guard = self.shared.action.lock().await;
        self.shared.service.registered_strategy().await
    }

    async fn start(&self) -> anyhow::Result<()> {
        let _guard = self.shared.action.lock().await;
        self.shared.stop_process().await?;
        // Start the already registered image; never choose an engine implicitly.
        self.shared.service.start().await
    }

    async fn stop(&self) -> anyhow::Result<()> {
        let _guard = self.shared.action.lock().await;
        self.shared.service.stop().await
    }

    async fn remove(&self) -> anyhow::Result<()> {
        let _guard = self.shared.action.lock().await;
        self.shared.service.remove().await
    }

    async fn status(&self) -> anyhow::Result<RunningMode> {
        let _guard = self.shared.action.lock().await;
        self.shared.service.status().await
    }

    async fn is_installed(&self) -> bool {
        let _guard = self.shared.action.lock().await;
        self.shared.service.is_installed().await
    }

    async fn needs_reinstall(&self) -> bool {
        let _guard = self.shared.action.lock().await;
        self.shared.service.needs_reinstall().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::Category;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex as StdMutex;

    struct MockRunner {
        running: AtomicBool,
        fail_stop: AtomicBool,
        refuse_stop: AtomicBool,
        fail_start: AtomicBool,
        active_id: StdMutex<Option<String>>,
        events: Arc<StdMutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl Runner for MockRunner {
        async fn start(&self, strategy: &Strategy) -> anyhow::Result<u32> {
            self.events
                .lock()
                .unwrap()
                .push(format!("start:{}", strategy.id));
            anyhow::ensure!(
                strategy.id != "candidate" || !self.fail_start.load(Ordering::SeqCst),
                "spawn failed"
            );
            self.running.store(true, Ordering::SeqCst);
            *self.active_id.lock().unwrap() = Some(strategy.id.clone());
            Ok(42)
        }
        async fn stop(&self) -> anyhow::Result<()> {
            self.events.lock().unwrap().push("stop".into());
            anyhow::ensure!(!self.fail_stop.load(Ordering::SeqCst), "stop failed");
            if !self.refuse_stop.load(Ordering::SeqCst) {
                self.running.store(false, Ordering::SeqCst);
                *self.active_id.lock().unwrap() = None;
            }
            Ok(())
        }
        async fn detect_running(&self) -> RuntimeStatus {
            let running = self.running.load(Ordering::SeqCst);
            RuntimeStatus {
                running_mode: if running {
                    RunningMode::UserProcess
                } else {
                    RunningMode::None
                },
                active_strategy: self.active_id.lock().unwrap().clone(),
                installed: true,
                ..RuntimeStatus::default()
            }
        }
    }

    struct MockService {
        running: AtomicBool,
        fail_stop: AtomicBool,
        events: Arc<StdMutex<Vec<String>>>,
    }
    #[async_trait::async_trait]
    impl ServiceCtl for MockService {
        async fn install(&self, strategy: &Strategy) -> anyhow::Result<()> {
            self.events
                .lock()
                .unwrap()
                .push(format!("install:{}", strategy.id));
            Ok(())
        }
        async fn remove(&self) -> anyhow::Result<()> {
            self.stop().await
        }
        async fn start(&self) -> anyhow::Result<()> {
            self.events.lock().unwrap().push("service:start".into());
            self.running.store(true, Ordering::SeqCst);
            Ok(())
        }
        async fn stop(&self) -> anyhow::Result<()> {
            self.events.lock().unwrap().push("service:stop".into());
            anyhow::ensure!(
                !self.fail_stop.load(Ordering::SeqCst),
                "service stop failed"
            );
            self.running.store(false, Ordering::SeqCst);
            Ok(())
        }
        async fn status(&self) -> anyhow::Result<RunningMode> {
            Ok(if self.running.load(Ordering::SeqCst) {
                RunningMode::SystemService
            } else {
                RunningMode::None
            })
        }
        async fn is_installed(&self) -> bool {
            true
        }
    }

    fn strategy(id: &str) -> Strategy {
        Strategy {
            id: id.into(),
            display_name: "test".into(),
            category: Category::Other,
            description: String::new(),
            winws_args: vec![],
            requires_lists: vec![],
        }
    }

    struct Fixture {
        runtime: EngineRuntime,
        runner: Arc<MockRunner>,
        service: Arc<MockService>,
        events: Arc<StdMutex<Vec<String>>>,
    }
    fn fixture() -> Fixture {
        let events = Arc::new(StdMutex::new(Vec::new()));
        let runner = Arc::new(MockRunner {
            running: AtomicBool::new(false),
            fail_stop: AtomicBool::new(false),
            refuse_stop: AtomicBool::new(false),
            fail_start: AtomicBool::new(false),
            active_id: StdMutex::new(None),
            events: events.clone(),
        });
        let service = Arc::new(MockService {
            running: AtomicBool::new(false),
            fail_stop: AtomicBool::new(false),
            events: events.clone(),
        });
        let runtime = EngineRuntime::from_adapters(runner.clone(), service.clone());
        Fixture {
            runtime,
            runner,
            service,
            events,
        }
    }

    #[tokio::test]
    async fn switch_aborts_when_stop_fails_or_does_not_actually_stop() {
        for refuse in [false, true] {
            let f = fixture();
            f.runner.running.store(true, Ordering::SeqCst);
            f.runner.fail_stop.store(!refuse, Ordering::SeqCst);
            f.runner.refuse_stop.store(refuse, Ordering::SeqCst);
            assert!(f
                .runtime
                .runner
                .start(&strategy("candidate"))
                .await
                .is_err());
            assert!(!f
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event.starts_with("start:")));
        }
    }

    #[tokio::test]
    async fn service_is_stopped_before_a_process_start_and_errors_abort_switch() {
        let f = fixture();
        f.service.running.store(true, Ordering::SeqCst);
        f.service.fail_stop.store(true, Ordering::SeqCst);
        assert!(f
            .runtime
            .runner
            .start(&strategy("candidate"))
            .await
            .is_err());
        assert_eq!(*f.events.lock().unwrap(), ["service:stop"]);
        f.service.fail_stop.store(false, Ordering::SeqCst);
        f.events.lock().unwrap().clear();
        f.runtime
            .runner
            .start(&strategy("candidate"))
            .await
            .unwrap();
        assert_eq!(
            *f.events.lock().unwrap(),
            ["service:stop", "stop", "start:candidate"]
        );
    }

    #[tokio::test]
    async fn failed_spawn_leaves_no_candidate_reported_running() {
        let f = fixture();
        f.runner.running.store(true, Ordering::SeqCst);
        f.runner.fail_start.store(true, Ordering::SeqCst);
        assert!(f
            .runtime
            .runner
            .start(&strategy("candidate"))
            .await
            .is_err());
        assert_eq!(
            f.runtime.runner.detect_running().await.running_mode,
            RunningMode::None
        );
    }

    #[tokio::test]
    async fn failed_manual_switch_restores_previous_process_but_explicit_stop_clears_it() {
        let f = fixture();
        f.runtime.runner.start(&strategy("previous")).await.unwrap();
        f.runner.fail_start.store(true, Ordering::SeqCst);
        assert!(f
            .runtime
            .runner
            .start(&strategy("candidate"))
            .await
            .is_err());
        assert_eq!(
            f.runtime
                .runner
                .detect_running()
                .await
                .active_strategy
                .as_deref(),
            Some("previous")
        );
        f.runtime.runner.stop().await.unwrap();
        assert!(f
            .runtime
            .runner
            .start(&strategy("candidate"))
            .await
            .is_err());
        assert_eq!(
            f.runtime.runner.detect_running().await.running_mode,
            RunningMode::None
        );
    }

    #[tokio::test]
    async fn failed_process_switch_restores_previously_running_service() {
        let f = fixture();
        f.service.running.store(true, Ordering::SeqCst);
        f.runner.fail_start.store(true, Ordering::SeqCst);
        assert!(f
            .runtime
            .runner
            .start(&strategy("candidate"))
            .await
            .is_err());
        assert!(f.service.running.load(Ordering::SeqCst));
        assert!(!f.runner.running.load(Ordering::SeqCst));
        assert_eq!(
            f.events.lock().unwrap().last().map(String::as_str),
            Some("service:start")
        );
    }

    #[tokio::test]
    async fn service_install_and_start_stop_user_processes_first() {
        let f = fixture();
        f.runner.running.store(true, Ordering::SeqCst);
        f.runtime
            .service
            .install(&strategy("candidate"))
            .await
            .unwrap();
        assert_eq!(*f.events.lock().unwrap(), ["stop", "install:candidate"]);
        f.events.lock().unwrap().clear();
        f.runtime.service.start().await.unwrap();
        assert_eq!(*f.events.lock().unwrap(), ["stop", "service:start"]);
    }

    #[tokio::test]
    async fn protected_install_leaves_prior_service_running_until_adapter_snapshots_it() {
        let f = fixture();
        f.service.running.store(true, Ordering::SeqCst);
        f.runtime
            .service
            .install_protected(&strategy("candidate"))
            .await
            .unwrap();
        assert!(f.service.running.load(Ordering::SeqCst));
        assert_eq!(*f.events.lock().unwrap(), ["stop", "install:candidate"]);
    }
}
