use anyhow::{Context, Result};
use reqwest::header::USER_AGENT;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::SystemTime;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct GithubRelease {
    pub tag_name: String,
    pub html_url: String,
    pub assets: Vec<GithubAsset>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct GithubAsset {
    pub name: String,
    pub browser_download_url: String,
    pub size: u64,
    #[serde(default)]
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CachedRelease {
    pub release: GithubRelease,
    pub fetched_at: SystemTime,
}

pub struct GithubClient {
    pub client: reqwest::Client,
    pub cache_path: Option<PathBuf>,
}

impl GithubClient {
    pub fn new(client: reqwest::Client, cache_path: Option<PathBuf>) -> Self {
        Self { client, cache_path }
    }

    fn get_cache_path(&self) -> Option<PathBuf> {
        if self.cache_path.is_some() {
            return self.cache_path.clone();
        }
        // Fallback to default config directory
        if let Some(cache_dir) = crate::app_dirs::root() {
            let name = if cfg!(target_os = "macos") {
                "release_cache_macos.json"
            } else {
                "release_cache_flowseal_windows.json"
            };
            return Some(cache_dir.join(name));
        }
        None
    }

    pub fn read_cache(&self) -> Option<CachedRelease> {
        let path = self.get_cache_path()?;
        if !path.exists() {
            return None;
        }
        let content = std::fs::read_to_string(&path).ok()?;
        serde_json::from_str(&content).ok()
    }

    pub fn write_cache(&self, release: &GithubRelease) {
        if let Some(path) = self.get_cache_path() {
            let cached = CachedRelease {
                release: release.clone(),
                fetched_at: SystemTime::now(),
            };
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(content) = serde_json::to_string(&cached) {
                let _ = std::fs::write(&path, content);
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub async fn get_latest_release(&self) -> Result<GithubRelease> {
        let result = async {
            let releases = self
                .client
                .get(format!("{WINDOWS_REPO}/releases.atom"))
                .header(USER_AGENT, "zapret-ui-updater")
                .send()
                .await?
                .error_for_status()?
                .text()
                .await?;
            let tag = latest_windows_tag(&releases)
                .context("No stable Flowseal 2.x or newer release in the feed")?;
            let assets = self
                .client
                .get(format!("{WINDOWS_REPO}/releases/expanded_assets/{tag}"))
                .header(USER_AGENT, "zapret-ui-updater")
                .send()
                .await?
                .error_for_status()?
                .text()
                .await?;
            let digest = windows_zip_digest(&assets, &tag)
                .context("Flowseal release has no Windows ZIP with a published SHA-256")?;
            let name = windows_zip_name(&tag);
            Ok::<_, anyhow::Error>(GithubRelease {
                html_url: format!("{WINDOWS_REPO}/releases/tag/{tag}"),
                assets: vec![GithubAsset {
                    browser_download_url: format!("{WINDOWS_REPO}/releases/download/{tag}/{name}"),
                    name,
                    size: 0,
                    sha256: Some(digest),
                }],
                tag_name: tag,
            })
        }
        .await;
        match result {
            Ok(release) => {
                self.write_cache(&release);
                Ok(release)
            }
            Err(error) => match self.read_cache() {
                Some(cached) if valid_windows_cache(&cached.release) => {
                    tracing::warn!("Flowseal release lookup failed ({error:#}); using cache");
                    Ok(cached.release)
                }
                _ => Err(error).context("Cannot fetch the official Flowseal Windows release"),
            },
        }
    }

    #[cfg(target_os = "macos")]
    pub async fn get_latest_release(&self) -> Result<GithubRelease> {
        use crate::zapret::macos_bundle::{release_tag, ASSET, REPO};
        let result = async {
            let body = self
                .client
                .get(format!("{REPO}/releases.atom"))
                .header(USER_AGENT, "zapret-ui-updater")
                .send()
                .await?
                .error_for_status()?
                .text()
                .await?;
            let tag = release_tag(&body).context("No ZapretMac release in feed")?;
            Ok::<_, anyhow::Error>(GithubRelease {
                html_url: format!("{REPO}/releases/tag/{tag}"),
                assets: vec![GithubAsset {
                    name: ASSET.into(),
                    browser_download_url: format!("{REPO}/releases/download/{tag}/{ASSET}"),
                    size: 0,
                    sha256: None,
                }],
                tag_name: tag,
            })
        }
        .await;
        match result {
            Ok(release) => {
                self.write_cache(&release);
                Ok(release)
            }
            Err(e) => match self.read_cache() {
                Some(cached) => {
                    tracing::warn!("ZapretMac release lookup failed ({e:#}); using cache");
                    Ok(cached.release)
                }
                None => Err(e).context("Cannot fetch ZapretMac release"),
            },
        }
    }
}

#[cfg(not(target_os = "macos"))]
const WINDOWS_REPO: &str = "https://github.com/Flowseal/zapret-discord-youtube";

#[cfg(not(target_os = "macos"))]
fn windows_zip_name(tag: &str) -> String {
    format!("zapret-discord-youtube-{tag}.zip")
}

#[cfg(not(target_os = "macos"))]
fn valid_windows_cache(release: &GithubRelease) -> bool {
    let tag = &release.tag_name;
    let name = windows_zip_name(tag);
    let [asset] = release.assets.as_slice() else {
        return false;
    };
    windows_version(tag).is_some()
        && asset.name == name
        && asset.browser_download_url == format!("{WINDOWS_REPO}/releases/download/{tag}/{name}")
        && asset.sha256.as_ref().is_some_and(|digest| {
            digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

#[cfg(any(not(target_os = "macos"), test))]
fn windows_version(tag: &str) -> Option<semver::Version> {
    let version = semver::Version::parse(tag.strip_prefix('v').unwrap_or(tag)).ok()?;
    (version.major >= 2 && version.pre.is_empty() && version.build.is_empty()).then_some(version)
}

#[cfg(any(not(target_os = "macos"), test))]
fn latest_windows_tag(atom: &str) -> Option<String> {
    crate::release_feed::tags(atom)
        .into_iter()
        .filter_map(|tag| windows_version(&tag).map(|version| (version, tag)))
        .max_by(|(first, _), (second, _)| first.cmp(second))
        .map(|(_, tag)| tag)
}

#[cfg(any(not(target_os = "macos"), test))]
fn windows_zip_digest(html: &str, tag: &str) -> Option<String> {
    let asset = format!(
        r#"href="/Flowseal/zapret-discord-youtube/releases/download/{tag}/zapret-discord-youtube-{tag}.zip""#
    );
    html.split("</li>").find_map(|row| {
        let (_, tail) = row.split_once(&asset)?;
        let (_, hash) = tail.split_once("sha256:")?;
        let digest: String = hash.chars().take_while(char::is_ascii_hexdigit).collect();
        (digest.len() == 64).then(|| digest.to_ascii_lowercase())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_the_latest_stable_flowseal_v2_release() {
        let atom = ["2.2.0-rc1", "2.0.0", "2.0.1", "1.10.4"].map(|tag| {
            format!(r#"<entry><link href="https://github.com/Flowseal/zapret-discord-youtube/releases/tag/{tag}"/></entry>"#)
        }).join("");
        assert_eq!(latest_windows_tag(&atom).as_deref(), Some("2.0.1"));
    }

    #[test]
    fn windows_checksum_must_come_from_the_exact_zip_asset_row() {
        let hash = "c".repeat(64);
        let archive = r#"<li><a href="/Flowseal/zapret-discord-youtube/releases/download/2.0.0/zapret-discord-youtube-2.0.0.zip">ZIP</a>"#;
        let other = format!(
            r#"<li><a href="/archive/refs/tags/2.0.0.zip">Source</a><span>sha256:{hash}</span></li>"#
        );
        assert!(windows_zip_digest(&format!("{archive}</li>{other}"), "2.0.0").is_none());
        assert_eq!(
            windows_zip_digest(
                &format!("{archive}<span>sha256:{hash}</span></li>{other}"),
                "2.0.0"
            ),
            Some(hash)
        );
    }
}
