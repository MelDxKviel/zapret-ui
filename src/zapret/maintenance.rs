//! In-app port of the `service.bat` SETTINGS / UPDATES menu items.
//!
//! Covers the game filter, the ipset filter, "Update IPSet List" and "Update
//! Hosts File". The Windows hosts update needs elevation; other operations
//! remain confined to the user-writable install dir.

use anyhow::{Context, Result};
use reqwest::header::USER_AGENT;
use std::path::PathBuf;

use crate::contracts::{
    DiscordCacheResult, GameFilterMode, HostsCheck, IpsetMode, MaintenanceStatus,
};
use crate::ports::Maintenance;
#[cfg(not(target_os = "macos"))]
use crate::zapret::batparse;
#[cfg(windows)]
use crate::zapret::hosts;

/// The Discord cache subfolders `service.bat` deletes under `%appdata%\discord`.
const DISCORD_CACHE_DIRS: [&str; 3] = ["Cache", "Code Cache", "GPUCache"];

/// The single placeholder entry `service.bat` writes for the ipset "none" mode.
#[cfg(not(target_os = "macos"))]
const IPSET_PLACEHOLDER: &str = "203.0.113.113/32";

/// Source lists in the Flowseal repo (raw.githubusercontent.com — reachable even
/// when api.github.com is DPI-blocked, per `github.rs`).
const IPSET_URL: &str =
    "https://raw.githubusercontent.com/Flowseal/zapret-discord-youtube/refs/heads/main/.service/ipset-service.txt";
const HOSTS_URL: &str =
    "https://raw.githubusercontent.com/Flowseal/zapret-discord-youtube/refs/heads/main/.service/hosts";

pub struct ZapretMaintenance {
    install_dir: PathBuf,
    client: reqwest::Client,
}

impl ZapretMaintenance {
    pub fn new(install_dir: PathBuf, client: reqwest::Client) -> Self {
        #[cfg(target_os = "macos")]
        let install_dir = {
            let _ = install_dir;
            crate::zapret::macos_bundle::user_data_dir().unwrap_or_default()
        };
        Self {
            install_dir,
            client,
        }
    }

    fn ipset_path(&self) -> PathBuf {
        self.install_dir.join("lists").join("ipset-all.txt")
    }
    fn ipset_backup_path(&self) -> PathBuf {
        self.install_dir.join("lists").join("ipset-all.txt.backup")
    }
    #[cfg(not(target_os = "macos"))]
    fn game_flag_path(&self) -> PathBuf {
        self.install_dir.join(batparse::GAME_FILTER_FILE)
    }

    /// Classify `ipset-all.txt` the way `service.bat:ipset_switch_status` does.
    #[cfg(not(target_os = "macos"))]
    fn read_ipset_mode(&self) -> IpsetMode {
        let content = match std::fs::read_to_string(self.ipset_path()) {
            Ok(c) => c,
            Err(_) => return IpsetMode::Unknown,
        };
        let non_empty: Vec<&str> = content
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if non_empty.is_empty() {
            IpsetMode::Any
        } else if non_empty.contains(&IPSET_PLACEHOLDER) {
            IpsetMode::None
        } else {
            IpsetMode::Loaded
        }
    }
    #[cfg(target_os = "macos")]
    fn read_ipset_mode(&self) -> IpsetMode {
        std::fs::read_to_string(self.install_dir.join("ipset-mode"))
            .map(|s| IpsetMode::from_slug(&s))
            .unwrap_or_default()
    }
}

#[async_trait::async_trait]
impl Maintenance for ZapretMaintenance {
    async fn status(&self) -> MaintenanceStatus {
        #[cfg(not(target_os = "macos"))]
        let game_filter = batparse::read_game_filter(&self.install_dir);
        #[cfg(target_os = "macos")]
        let game_filter = GameFilterMode::Disabled;
        let ipset_mode = self.read_ipset_mode();
        let ipset_lines = std::fs::read_to_string(self.ipset_path())
            .map(|c| c.lines().filter(|l| !l.trim().is_empty()).count() as u32)
            .unwrap_or(0);
        let ipset_age_days = std::fs::metadata(self.ipset_path())
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map(|d| (d.as_secs() / 86_400) as u32);
        MaintenanceStatus {
            game_filter,
            #[cfg(not(target_os = "macos"))]
            youtube_ws_mode: batparse::youtube_ws_mode(&self.install_dir),
            #[cfg(target_os = "macos")]
            youtube_ws_mode: None,
            ipset_mode,
            ipset_lines,
            ipset_age_days,
        }
    }

    #[cfg(not(target_os = "macos"))]
    async fn set_game_filter(&self, mode: GameFilterMode) -> Result<()> {
        let flag = self.game_flag_path();
        if let Some(parent) = flag.parent() {
            std::fs::create_dir_all(parent).context("creating utils dir")?;
        }
        let mut filter = batparse::GameFilter::read(&self.install_dir);
        filter.set_mode(mode);
        if batparse::executable_name(&self.install_dir) == Some(batparse::WINWS2) {
            std::fs::write(&flag, filter.encode()).context("writing game_filter.enabled")?;
        } else if mode == GameFilterMode::Disabled {
            match std::fs::remove_file(&flag) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("removing game_filter.enabled"),
            }
        } else {
            std::fs::write(&flag, format!("{}\n", mode.slug()))
                .context("writing game_filter.enabled")?;
        }
        tracing::info!("Game filter set to {:?}", mode);
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    async fn set_youtube_ws(&self, mode: &str) -> Result<()> {
        anyhow::ensure!(
            batparse::executable_name(&self.install_dir) == Some(batparse::WINWS2)
                && batparse::valid_youtube_ws_mode(mode),
            "YouTube WS mode {mode:?} is unavailable for this core"
        );
        let flag = self.install_dir.join(batparse::YOUTUBE_WS_FILE);
        std::fs::create_dir_all(self.install_dir.join("utils")).context("creating utils dir")?;
        std::fs::write(flag, format!("mode={mode}\n")).context("writing youtube_ws.enabled")?;
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    async fn set_ipset_mode(&self, mode: IpsetMode) -> Result<()> {
        let path = self.ipset_path();
        let backup = self.ipset_backup_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).context("creating lists dir")?;
        }
        let current = self.read_ipset_mode();

        // Preserve a real list before overwriting it, so "Loaded" can be restored.
        if current == IpsetMode::Loaded && mode != IpsetMode::Loaded {
            std::fs::copy(&path, &backup).context("backing up ipset list")?;
        }

        match mode {
            IpsetMode::Any => {
                std::fs::write(&path, "").context("writing empty ipset list")?;
            }
            IpsetMode::None => {
                std::fs::write(&path, format!("{IPSET_PLACEHOLDER}\n"))
                    .context("writing ipset placeholder")?;
            }
            IpsetMode::Loaded => {
                if backup.exists() {
                    std::fs::copy(&backup, &path).context("restoring ipset list")?;
                } else if current != IpsetMode::Loaded {
                    anyhow::bail!("No saved IP list to restore — run \"Update IPSet list\" first");
                }
            }
            IpsetMode::Unknown => {
                anyhow::bail!("Cannot switch the IPSet filter: zapret is not installed");
            }
        }
        tracing::info!("IPSet filter set to {:?}", mode);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    async fn set_game_filter(&self, _mode: GameFilterMode) -> Result<()> {
        anyhow::bail!("ZapretMac does not support GameFilter")
    }

    #[cfg(target_os = "macos")]
    async fn set_ipset_mode(&self, mode: IpsetMode) -> Result<()> {
        if mode == IpsetMode::Unknown || !self.ipset_path().is_file() {
            anyhow::bail!("Install the ZapretMac core first");
        }
        std::fs::write(
            self.install_dir.join("ipset-mode"),
            format!("{}\n", mode.slug()),
        )?;
        Ok(())
    }

    async fn update_ipset_list(&self) -> Result<usize> {
        let path = self.ipset_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).context("creating lists dir")?;
        }
        tracing::info!("Updating ipset-all.txt from {}", IPSET_URL);
        let resp = self
            .client
            .get(IPSET_URL)
            .header(USER_AGENT, "zapret-ui")
            .send()
            .await
            .context("downloading ipset list (raw.githubusercontent.com unreachable)")?;
        if !resp.status().is_success() {
            anyhow::bail!("ipset download returned HTTP {}", resp.status());
        }
        let body = resp.text().await.context("reading ipset response")?;
        let count = body.lines().filter(|l| !l.trim().is_empty()).count();
        if count == 0 {
            anyhow::bail!("the downloaded ipset list was empty");
        }
        std::fs::write(&path, &body).context("writing ipset-all.txt")?;
        // A fresh download replaces the placeholder/empty file with the real
        // list; drop the stale backup so "Loaded" reflects this list.
        let _ = std::fs::remove_file(self.ipset_backup_path());
        tracing::info!("ipset-all.txt updated — {count} entries");
        Ok(count)
    }

    async fn update_hosts_file(&self) -> Result<HostsCheck> {
        #[cfg(windows)]
        let hosts_path = hosts::system_hosts_path()?;
        #[cfg(not(windows))]
        let hosts_path = PathBuf::from("/etc/hosts");
        let hosts_dir = hosts_path.parent().context("hosts path has no parent")?;

        tracing::info!("Checking hosts file against {}", HOSTS_URL);
        let resp = self
            .client
            .get(HOSTS_URL)
            .header(USER_AGENT, "zapret-ui")
            .send()
            .await
            .context("downloading hosts file (raw.githubusercontent.com unreachable)")?;
        if !resp.status().is_success() {
            anyhow::bail!("hosts download returned HTTP {}", resp.status());
        }
        let repo = resp.text().await.context("reading hosts response")?;
        #[cfg(windows)]
        let updated = hosts::update_system_hosts(&hosts_path, &repo)?;
        #[cfg(not(windows))]
        let updated = false;
        #[cfg(windows)]
        let up_to_date = !updated;
        #[cfg(not(windows))]
        let up_to_date = hosts_entries_present(
            &std::fs::read_to_string(&hosts_path).context("reading system hosts file")?,
            &repo,
        )?;
        if up_to_date {
            tracing::info!("Hosts file is up to date");
        } else {
            tracing::info!("Hosts file needed an update");
        }

        Ok(HostsCheck {
            up_to_date,
            updated,
            content: repo,
            hosts_path: hosts_path.display().to_string(),
            hosts_dir: hosts_dir.display().to_string(),
        })
    }

    async fn clear_discord_cache(&self) -> Result<DiscordCacheResult> {
        // Discord locks its cache while running, so close it first (matches
        // `service.bat`: `taskkill /IM Discord.exe /F`). taskkill returns a
        // non-zero exit code when no matching process is found — that's not an
        // error here, it just means Discord wasn't running.
        let discord_was_running = kill_discord();

        #[cfg(not(target_os = "macos"))]
        let cache_dir = PathBuf::from(
            std::env::var("APPDATA")
                .context("APPDATA is not set — cannot locate the Discord cache")?,
        )
        .join("discord");

        #[cfg(target_os = "macos")]
        let cache_dir = directories::BaseDirs::new()
            .context("Cannot resolve home")?
            .home_dir()
            .join("Library/Application Support/discord");

        let mut cleared = 0u32;
        let mut failures = Vec::new();
        for sub in DISCORD_CACHE_DIRS {
            let dir = cache_dir.join(sub);
            if !dir.exists() {
                continue;
            }
            match std::fs::remove_dir_all(&dir) {
                Ok(_) => {
                    cleared += 1;
                    tracing::info!("Cleared Discord cache folder {}", dir.display());
                }
                Err(e) => {
                    // A single locked file shouldn't abort the whole operation;
                    // try the remaining cache dirs, then surface all failures.
                    tracing::warn!("Failed to delete {}: {}", dir.display(), e);
                    failures.push(format!("{}: {}", dir.display(), e));
                }
            }
        }
        tracing::info!(
            "Discord cache clear done — {} folder(s) removed (was running: {})",
            cleared,
            discord_was_running
        );
        if !failures.is_empty() {
            anyhow::bail!(
                "Discord cache partially cleared ({} folder(s) removed); failed to delete: {}",
                cleared,
                failures.join("; ")
            );
        }
        Ok(DiscordCacheResult {
            discord_was_running,
            cleared,
        })
    }
}

/// macOS keeps system hosts edits explicit in the review dialog. Compare all
/// supplied entries instead of only the first and last lines.
#[cfg(not(windows))]
fn hosts_entries_present(system: &str, proposed: &str) -> Result<bool> {
    fn entries(text: &str) -> std::collections::HashSet<String> {
        text.lines()
            .map(|line| line.split('#').next().unwrap_or_default())
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|line| !line.is_empty())
            .collect()
    }
    let required = entries(proposed);
    anyhow::ensure!(!required.is_empty(), "the downloaded hosts file was empty");
    Ok(required.is_subset(&entries(system)))
}

/// Force-close every `Discord.exe`, returning whether any process was running.
/// Uses `taskkill` (like `service.bat`) with the no-window flag so no console
/// flashes; the exit code distinguishes "killed" (0) from "not found" (128).
#[cfg(not(target_os = "macos"))]
fn kill_discord() -> bool {
    use std::process::Command;
    let taskkill = match crate::zapret::paths::system_executable("taskkill.exe") {
        Ok(path) => path,
        Err(e) => {
            tracing::warn!("Could not resolve taskkill.exe: {e:#}");
            return false;
        }
    };
    let mut cmd = Command::new(taskkill);
    cmd.args(["/IM", "Discord.exe", "/F"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    matches!(cmd.output(), Ok(out) if out.status.success())
}

#[cfg(target_os = "macos")]
fn kill_discord() -> bool {
    // Restrict to the login user's main Discord process.
    let uid = std::process::Command::new("/usr/bin/id").arg("-u").output();
    let Ok(uid) = uid else {
        return false;
    };
    std::process::Command::new("/usr/bin/pkill")
        .args([
            "-u",
            String::from_utf8_lossy(&uid.stdout).trim(),
            "-x",
            "Discord",
        ])
        .output()
        .is_ok_and(|o| o.status.success())
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::*;

    #[cfg(not(target_os = "macos"))]
    fn fixture() -> (tempfile::TempDir, ZapretMaintenance) {
        let tmp = tempfile::tempdir().unwrap();
        let m = ZapretMaintenance::new(tmp.path().to_path_buf(), reqwest::Client::new());
        (tmp, m)
    }

    #[tokio::test]
    async fn ipset_mode_round_trips_through_filesystem() {
        let (_tmp, m) = fixture();
        // Nothing written yet → file absent → Unknown.
        assert_eq!(m.status().await.ipset_mode, IpsetMode::Unknown);

        // Switching to "any" writes an empty list.
        m.set_ipset_mode(IpsetMode::Any).await.unwrap();
        assert_eq!(m.status().await.ipset_mode, IpsetMode::Any);

        // "none" writes the single placeholder entry.
        m.set_ipset_mode(IpsetMode::None).await.unwrap();
        assert_eq!(m.status().await.ipset_mode, IpsetMode::None);

        // Without a saved list, restoring "loaded" must fail clearly.
        assert!(m.set_ipset_mode(IpsetMode::Loaded).await.is_err());
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn game_filter_flag_round_trips() {
        let (_tmp, m) = fixture();
        assert_eq!(m.status().await.game_filter, GameFilterMode::Disabled);

        m.set_game_filter(GameFilterMode::Tcp).await.unwrap();
        assert_eq!(m.status().await.game_filter, GameFilterMode::Tcp);

        // Disabling removes the flag file (back to the default).
        m.set_game_filter(GameFilterMode::Disabled).await.unwrap();
        assert_eq!(m.status().await.game_filter, GameFilterMode::Disabled);
    }
}

#[cfg(all(test, not(windows)))]
mod hosts_review_tests {
    use super::hosts_entries_present;

    #[test]
    fn review_checks_every_entry_and_ignores_comments_and_spacing() {
        let proposed = "# Upstream\n127.0.0.1 first.example\n127.0.0.2 middle.example\n127.0.0.3 last.example\n";
        assert!(!hosts_entries_present(
            "127.0.0.1 first.example\n127.0.0.3 last.example\n",
            proposed
        )
        .unwrap());
        assert!(hosts_entries_present(
            "127.0.0.1\tfirst.example # custom comment\n127.0.0.2 middle.example\n127.0.0.3 last.example\n", proposed
        ).unwrap());
        assert!(hosts_entries_present("", "# no entries\n").is_err());
    }
}
