use crate::contracts::WindowsProbeStats;
use crate::zapret::paths::system_executable;
use anyhow::{Context, Result};
use futures_util::{stream, StreamExt};
use reqwest::Url;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::process::Command;

const MAX_TARGETS: usize = 64;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const TLS_PROFILES: &[&[&str]] = &[
    &["--http1.1"],
    &["--tlsv1.2", "--tls-max", "1.2"],
    &["--tlsv1.3", "--tls-max", "1.3"],
];
const HTTP_PROFILES: &[&[&str]] = &[&["--http1.1"]];
const DEFAULT_PINGS: &[&str] = &["1.1.1.1", "1.0.0.1", "8.8.8.8", "8.8.4.4"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HttpCheck {
    Reachable(u32),
    Failed,
    Unsupported,
}

#[derive(Debug, Default)]
pub(super) struct ProbeResults {
    pub http: Vec<HttpCheck>,
    pub stats: WindowsProbeStats,
}

impl ProbeResults {
    pub fn summarize(&self) -> (u32, u32) {
        let (count, time) = self
            .http
            .iter()
            .fold((0, 0u64), |(count, time), check| match check {
                HttpCheck::Reachable(ms) => (count + 1, time + u64::from(*ms)),
                _ => (count, time),
            });
        (count, (time / u64::from(count.max(1))) as u32)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Target {
    url: Option<Url>,
    host: String,
}

impl Target {
    fn parse(value: &str) -> Option<Self> {
        if let Some(prefix) = value
            .get(..5)
            .filter(|prefix| prefix.eq_ignore_ascii_case("PING:"))
        {
            let host = value[prefix.len()..].trim();
            let hostname = !host.is_empty()
                && host.len() <= 253
                && host.as_bytes()[0].is_ascii_alphanumeric()
                && host
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'));
            return (hostname || host.parse::<IpAddr>().is_ok()).then(|| Self {
                url: None,
                host: host.into(),
            });
        }
        let url = Url::parse(value).ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        let host = url.host_str()?.trim_matches(['[', ']']).to_string();
        Some(Self {
            url: Some(url),
            host,
        })
    }

    fn profiles(&self) -> &[&[&str]] {
        match self.url.as_ref().map(Url::scheme) {
            Some("https") => TLS_PROFILES,
            Some(_) => HTTP_PROFILES,
            None => &[],
        }
    }
}

pub(super) struct StandardProbe {
    targets: Vec<Target>,
    curl: PathBuf,
    ping: PathBuf,
}

impl StandardProbe {
    pub fn load(dir: &Path) -> Result<Self> {
        let targets = load_targets(
            &std::fs::read_to_string(dir.join("utils/targets.txt")).unwrap_or_default(),
        );
        let curl = system_executable("curl.exe")?;
        let ping = system_executable("ping.exe")?;
        anyhow::ensure!(
            curl.is_file() && ping.is_file(),
            "Windows curl.exe and ping.exe are required for strategy testing"
        );
        Ok(Self {
            targets,
            curl,
            ping,
        })
    }

    pub fn failed_start(&self) -> ProbeResults {
        ProbeResults {
            stats: WindowsProbeStats {
                start_failed: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    pub async fn run(&self, cancel: &AtomicBool) -> Result<ProbeResults> {
        let parallel =
            std::thread::available_parallelism().map_or(8, |n| (n.get() * 2).clamp(8, 16));
        let mut checks = stream::iter(0..self.targets.len())
            .map(|index| self.check_target(&self.targets[index]))
            .buffered(parallel);
        let mut results = ProbeResults::default();
        loop {
            tokio::select! {
                biased;
                _ = super::tester::wait_cancelled(cancel) => return Ok(ProbeResults::default()),
                result = checks.next() => {
                    let Some(result) = result else { break; };
                    let (http, ping) = result?;
                    results.stats.ping_total += 1;
                    results.stats.ping_ok += u32::from(ping);
                    results.stats.unsupported += http.iter().filter(|check| **check == HttpCheck::Unsupported).count() as u32;
                    results.http.extend(http);
                }
            }
        }
        Ok(results)
    }

    async fn check_target(&self, target: &Target) -> Result<(Vec<HttpCheck>, bool)> {
        let mut http = Vec::new();
        if let Some(url) = &target.url {
            for profile in target.profiles() {
                http.push(self.check_http(url, profile).await?);
            }
        }
        Ok((http, self.check_ping(&target.host).await?))
    }

    async fn check_http(&self, url: &Url, profile: &[&str]) -> Result<HttpCheck> {
        let mut cmd = hidden_command(&self.curl);
        cmd.args([
            "-q",
            "--noproxy",
            "*",
            "--globoff",
            "--head",
            "--silent",
            "--show-error",
            "--max-time",
            "4",
            "--connect-timeout",
            "2",
            "--output",
            "NUL",
            "--write-out",
            "%{http_code} %{time_total}",
        ])
        .args(profile)
        .arg("--url")
        .arg(url.as_str());
        match tokio::time::timeout(Duration::from_secs(6), cmd.output()).await {
            Ok(output) => Ok(classify_curl(&output.context("Running Windows curl.exe")?)),
            Err(_) => Ok(HttpCheck::Failed),
        }
    }

    async fn check_ping(&self, host: &str) -> Result<bool> {
        let mut cmd = hidden_command(&self.ping);
        cmd.args(["-n", "1", "-w", "1000", host]);
        match tokio::time::timeout(Duration::from_secs(3), cmd.output()).await {
            Ok(output) => {
                let output = output.context("Running Windows ping.exe")?;
                // Unreachable IPv4 replies can still exit successfully. A real
                // echo reports TTL (IPv4) or the per-reply round-trip time.
                let echo = output
                    .stdout
                    .windows(2)
                    .any(|bytes| matches!(bytes[0], b'=' | b'<') && bytes[1].is_ascii_digit());
                Ok(output.status.success() && echo)
            }
            Err(_) => Ok(false),
        }
    }
}

fn hidden_command(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.creation_flags(CREATE_NO_WINDOW)
        .kill_on_drop(true)
        .stdin(Stdio::null());
    cmd
}

fn load_targets(contents: &str) -> Vec<Target> {
    let mut entries: Vec<(&str, Target)> = Vec::new();
    for line in contents.lines() {
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            continue;
        }
        let value = value
            .strip_prefix('"')
            .and_then(|value| value.split_once('"'))
            .map(|(value, _)| value)
            .unwrap_or(value);
        let Some(target) = Target::parse(value.trim()) else {
            continue;
        };
        if let Some((_, previous)) = entries
            .iter_mut()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
        {
            *previous = target;
        } else if entries.len() < MAX_TARGETS {
            entries.push((name, target));
        }
    }
    if entries.is_empty() {
        return super::tester::DEFAULT_TARGETS
            .iter()
            .copied()
            .map(str::to_string)
            .chain(DEFAULT_PINGS.iter().map(|host| format!("PING:{host}")))
            .filter_map(|value| Target::parse(&value))
            .collect();
    }
    entries.into_iter().map(|(_, target)| target).collect()
}

fn classify_curl(output: &Output) -> HttpCheck {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut fields = stdout.split_ascii_whitespace();
    let status = fields.next().and_then(|value| value.parse::<u16>().ok());
    if output.status.success() && status.is_some_and(|status| (100..600).contains(&status)) {
        let time = fields
            .next()
            .and_then(|value| value.parse::<f64>().ok())
            .unwrap_or_default();
        return HttpCheck::Reachable((time * 1000.0).round() as u32);
    }
    let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    if matches!(output.status.code(), Some(6 | 51 | 60))
        || ["certificate", "self-signed", "self signed"]
            .iter()
            .any(|text| stderr.contains(text))
    {
        return HttpCheck::Failed;
    }
    if output.status.code() == Some(35)
        || [
            "not support",
            "unsupported",
            "unrecognized option",
            "unknown option",
            "schannel",
        ]
        .iter()
        .any(|text| stderr.contains(text))
    {
        return HttpCheck::Unsupported;
    }
    HttpCheck::Failed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::ExitStatusExt;

    fn output(code: u32, stdout: &str, stderr: &str) -> Output {
        Output {
            status: std::process::ExitStatus::from_raw(code),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn follows_flowseal_http_and_tls_outcomes() {
        for status in [302, 403, 503] {
            assert_eq!(
                classify_curl(&output(0, &format!("{status} 0.123"), "")),
                HttpCheck::Reachable(123)
            );
        }
        assert_eq!(
            classify_curl(&output(35, "000 0", "TLS handshake error")),
            HttpCheck::Unsupported
        );
        assert_eq!(
            classify_curl(&output(35, "000 0", "schannel: certificate invalid")),
            HttpCheck::Failed
        );
        assert_eq!(
            classify_curl(&output(28, "000 4.000", "Operation timed out")),
            HttpCheck::Failed
        );
    }

    #[test]
    fn reads_named_https_and_ping_targets() {
        let targets = load_targets("# comment\nA = \"https://example.com/redirect\" # note\nGoogleDNS = \"PING:8.8.8.8\"\nB = \"PING:-t\"\n");
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].profiles().len(), 3);
        assert_eq!(targets[0].host, "example.com");
        assert!(targets[1].profiles().is_empty());
        assert_eq!(targets[1].host, "8.8.8.8");
    }
}
