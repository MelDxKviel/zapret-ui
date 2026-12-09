use std::fs;
use tempfile::tempdir;
use zapret_ui::config::{AppConfig, Language, Theme};
use zapret_ui::contracts::{self, RunningMode, RuntimeStatus};
use zapret_ui::state::AppState;

#[test]
fn retired_simple_dashboard_preference_keeps_other_saved_settings() {
    let expected = AppConfig {
        language: Language::En,
        last_strategy: Some("general (ALT2)".into()),
        simple_last_good: Some("general (ALT2)".into()),
        ..Default::default()
    };
    let legacy = format!(
        "ui_mode = \"Simple\"\n{}",
        toml::to_string(&expected).unwrap()
    );
    let restored: AppConfig = toml::from_str(&legacy).unwrap();
    assert_eq!(restored, expected);
    assert!(!toml::to_string(&restored).unwrap().contains("ui_mode"));
}

#[test]
fn telegram_relay_defaults_on_and_preserves_explicit_opt_out_and_custom_domains() {
    let legacy_text = toml::to_string(&AppConfig::default())
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with("relay_enabled =") && !line.starts_with("relay_domains ="))
        .collect::<Vec<_>>()
        .join("\n");
    let legacy: AppConfig = toml::from_str(&legacy_text).unwrap();
    assert!(legacy.telegram_proxy.relay_enabled);
    assert!(legacy.telegram_proxy.relay_domains.is_empty());
    let mut opted_out = legacy;
    opted_out.telegram_proxy.relay_enabled = false;
    opted_out.telegram_proxy.relay_domains = "relay.example.org".into();
    let restored: AppConfig = toml::from_str(&toml::to_string(&opted_out).unwrap()).unwrap();
    assert_eq!(restored, opted_out);
}

#[test]
fn test_config_default() {
    let config = AppConfig::default();
    assert_eq!(config.last_strategy, None);
    assert!(!config.autostart);
    assert!(config.autoupdate_check);
    assert_eq!(config.install_dir_override, None);
    assert_eq!(config.theme, Theme::System);
    assert!(config.minimize_to_tray);
    assert!(!config.tray_notice_shown);
    assert_eq!(config.language, Language::Ru);
    assert!(config.favorites.is_empty());
    assert!(config.notifications_enabled);
    assert!(!config.autoengage);
    assert!(config.show_telegram_proxy);
    assert!(!config.telegram_autostart);
    assert!(config.telegram_proxy.secret.is_empty());
}

#[test]
fn telegram_settings_persist_and_old_configs_keep_defaults() {
    let config = AppConfig {
        show_telegram_proxy: false,
        telegram_autostart: true,
        telegram_proxy: contracts::TelegramProxySettings {
            port: 2443,
            secret: "00112233445566778899aabbccddeeff".into(),
            tcp_fallback: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let text = toml::to_string(&config).unwrap();
    assert_eq!(toml::from_str::<AppConfig>(&text).unwrap(), config);
    let mut old = toml::Value::try_from(config).unwrap();
    old.as_table_mut().unwrap().remove("telegram_proxy");
    old.as_table_mut().unwrap().remove("show_telegram_proxy");
    old.as_table_mut().unwrap().remove("telegram_autostart");
    let loaded: AppConfig = old.try_into().unwrap();
    assert!(loaded.show_telegram_proxy);
    assert!(!loaded.telegram_autostart);
    assert_eq!(
        loaded.telegram_proxy,
        contracts::TelegramProxySettings::default()
    );
}

#[test]
fn test_config_round_trip() {
    let dir = tempdir().unwrap();
    let config_path = dir.path().join("config.toml");

    let config = AppConfig {
        last_strategy: Some("discord_alt4".to_string()),
        autostart: true,
        autoupdate_check: false,
        install_dir_override: Some(dir.path().to_path_buf()),
        theme: Theme::Dark,
        minimize_to_tray: true,
        ..AppConfig::default()
    };

    // Save config
    config.save_to_path(&config_path).unwrap();

    // Load config
    let loaded = AppConfig::load_from_path(&config_path);
    assert_eq!(config, loaded);
}

#[test]
fn test_config_fallback_on_corrupt() {
    let dir = tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    let backup_path = dir.path().join("config.toml.bak");

    // Write a corrupted file (invalid TOML syntax)
    fs::write(&config_path, "not a valid toml = [[{").unwrap();

    // Load from path should fallback to default config
    let loaded = AppConfig::load_from_path(&config_path);
    assert_eq!(loaded, AppConfig::default());

    // Verify backup exists and contains corrupted content
    assert!(backup_path.exists());
    let backup_content = fs::read_to_string(&backup_path).unwrap();
    assert_eq!(backup_content, "not a valid toml = [[{");

    // Verify a new default config file was saved to config_path
    assert!(config_path.exists());
    let new_content = fs::read_to_string(&config_path).unwrap();
    let parsed: AppConfig = toml::from_str(&new_content).unwrap();
    assert_eq!(parsed, AppConfig::default());
}

#[tokio::test]
async fn test_state_get_and_set_status() {
    let initial_status = RuntimeStatus {
        active_executable: None,
        core_executable: None,
        installed: false,
        installed_version: None,
        running_mode: RunningMode::None,
        active_strategy: None,
        winws_pid: None,
        service_installed: false,
        uptime_secs: None,
    };

    let state = AppState::new(initial_status.clone());

    // Get current status
    let current = state.get_status().await;
    assert!(!current.installed);

    // Update status using set_status
    let new_status = RuntimeStatus {
        active_executable: None,
        core_executable: None,
        installed: true,
        installed_version: Some("v1.0.0".to_string()),
        running_mode: RunningMode::UserProcess,
        active_strategy: Some("discord_alt4".to_string()),
        winws_pid: Some(1234),
        service_installed: false,
        uptime_secs: Some(42),
    };

    state.set_status(new_status.clone()).await;

    // Verify status was updated in state
    let updated = state.get_status().await;
    assert!(updated.installed);
    assert_eq!(updated.installed_version, Some("v1.0.0".to_string()));
    assert_eq!(updated.running_mode, RunningMode::UserProcess);
    assert_eq!(updated.active_strategy, Some("discord_alt4".to_string()));
    assert_eq!(updated.winws_pid, Some(1234));
}

#[test]
fn config_recovery_preserves_source_when_backup_is_unavailable() {
    let dir = tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    let backup_path = dir.path().join("config.toml.bak");
    let corrupt = "not a valid toml = [[{";
    fs::write(&config_path, corrupt).unwrap();
    // A directory at the backup destination cannot be removed as a file.
    fs::create_dir(&backup_path).unwrap();

    assert_eq!(
        AppConfig::load_from_path(&config_path),
        AppConfig::default()
    );
    assert_eq!(fs::read_to_string(config_path).unwrap(), corrupt);
    assert!(backup_path.is_dir());
}

#[test]
fn corrupt_config_diagnostics_do_not_log_proxy_secrets() {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    struct LogWriter(Arc<Mutex<Vec<u8>>>);
    impl Write for LogWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let dir = tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    let secret = "00112233445566778899aabbccddeeff";
    // An unterminated secret makes TOML's Display include the secret source line.
    fs::write(
        &config_path,
        format!("[telegram_proxy]\nsecret = \"{secret}"),
    )
    .unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(move || LogWriter(sink.clone()))
        .finish();
    // A single global subscriber keeps callsite interest stable while the other
    // config tests log concurrently; a thread-local subscriber can lose events
    // when tracing rebuilds its interest cache on another test thread.
    tracing::subscriber::set_global_default(subscriber).unwrap();
    assert_eq!(
        AppConfig::load_from_path(&config_path),
        AppConfig::default()
    );
    let logs = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("Failed to parse config file"));
    assert!(!logs.contains(secret));
}

#[test]
fn retired_beta_preferences_load_without_affecting_the_main_core() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let config = AppConfig {
        install_dir_override: Some(dir.path().join("main")),
        last_strategy: Some("zapret2:multisplit".into()),
        simple_last_good: Some("zapret2:multisplit".into()),
        favorites: vec!["general".into(), "zapret2:user-custom".into()],
        ..AppConfig::default()
    };
    let legacy = format!(
        "{}\nzapret2_enabled = true\nengine_mode = \"Zapret2\"\nzapret2_install_dir_override = \"beta\"\n",
        toml::to_string(&config).unwrap()
    );
    // Insert the old keys before any TOML table.
    let (main, retired) = legacy.rsplit_once("\nzapret2_enabled").unwrap();
    std::fs::write(&path, format!("zapret2_enabled{retired}{main}")).unwrap();

    let loaded = AppConfig::load_from_path(&path);
    assert_eq!(loaded.install_dir(), dir.path().join("main"));
    assert_eq!(loaded.last_strategy, None);
    assert_eq!(loaded.simple_last_good, None);
    assert_eq!(loaded.favorites, ["general"]);
}
