//! Parser for Flowseal's zapret-discord-youtube `.bat` strategy files.
//!
//! Read preset arguments and Flowseal settings without executing batch files.

use crate::contracts::{Category, GameFilterMode, Strategy};
use std::path::Path;

pub(crate) const WINWS: &str = "winws.exe";
pub(crate) const WINWS2: &str = "winws2.exe";

pub fn executable_name(dir: &Path) -> Option<&'static str> {
    if dir.join("bin").join(WINWS2).is_file() {
        Some(WINWS2)
    } else if dir.join("bin").join(WINWS).is_file() || dir.join(WINWS).is_file() {
        Some(WINWS)
    } else {
        None
    }
}

pub(crate) const GAME_FILTER_FILE: &str = "utils/game_filter.enabled";
pub(crate) const YOUTUBE_WS_FILE: &str = "utils/youtube_ws.enabled";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GameFilter {
    pub mode: GameFilterMode,
    tcp: String,
    udp: String,
}

impl GameFilter {
    fn parse(content: &str) -> Self {
        let mut mode = GameFilterMode::Disabled;
        let mut tcp = "1024-65535";
        let mut udp = "1024-65535";
        for line in content.lines().map(str::trim) {
            let (key, value) = line.split_once('=').unwrap_or((line, ""));
            match key.to_ascii_lowercase().as_str() {
                "mode" => mode = GameFilterMode::from_slug(value),
                "all" => mode = GameFilterMode::All,
                "tcp" if value.is_empty() => mode = GameFilterMode::Tcp,
                "udp" if value.is_empty() => mode = GameFilterMode::Udp,
                "tcp" if valid_ports(value) => tcp = value,
                "udp" if valid_ports(value) => udp = value,
                _ => {}
            }
        }
        Self {
            mode,
            tcp: tcp.into(),
            udp: udp.into(),
        }
    }

    pub fn read(dir: &Path) -> Self {
        Self::parse(&std::fs::read_to_string(dir.join(GAME_FILTER_FILE)).unwrap_or_default())
    }

    #[cfg(any(not(target_os = "macos"), test))]
    pub fn set_mode(&mut self, mode: GameFilterMode) {
        self.mode = mode;
    }

    #[cfg(not(target_os = "macos"))]
    pub fn encode(&self) -> String {
        let mode = if self.mode == GameFilterMode::Disabled {
            "disabled"
        } else {
            self.mode.slug()
        };
        format!("mode={mode}\ntcp={}\nudp={}\n", self.tcp, self.udp)
    }

    fn tcp(&self) -> &str {
        match self.mode {
            GameFilterMode::All | GameFilterMode::Tcp => &self.tcp,
            _ => "12",
        }
    }

    fn udp(&self) -> &str {
        match self.mode {
            GameFilterMode::All | GameFilterMode::Udp => &self.udp,
            _ => "12",
        }
    }
}

fn valid_ports(value: &str) -> bool {
    fn port(value: &str) -> Option<u16> {
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        value.parse().ok().filter(|&port| port > 0)
    }
    value.split(',').all(|item| {
        let (first, last) = item.split_once('-').unwrap_or((item, item));
        port(first)
            .zip(port(last))
            .is_some_and(|(first, last)| first <= last)
    })
}

pub fn read_game_filter(dir: &Path) -> GameFilterMode {
    GameFilter::read(dir).mode
}

fn saved_youtube_ws_mode(settings: &str) -> Option<&str> {
    settings.lines().rev().find_map(|line| {
        let (key, value) = line.trim().split_once('=')?;
        key.eq_ignore_ascii_case("mode").then_some(value)
    })
}

#[cfg(not(target_os = "macos"))]
pub fn youtube_ws_mode(dir: &Path) -> Option<String> {
    if executable_name(dir) != Some(WINWS2) {
        return None;
    }
    let mode = match std::fs::read_to_string(dir.join(YOUTUBE_WS_FILE)) {
        Ok(settings) => saved_youtube_ws_mode(&settings)
            .unwrap_or("disabled")
            .to_ascii_lowercase(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "ws-disorder".into(),
        Err(_) => "disabled".into(),
    };
    Some(if valid_youtube_ws_mode(&mode) {
        mode
    } else {
        "disabled".into()
    })
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn valid_youtube_ws_mode(mode: &str) -> bool {
    matches!(
        mode,
        "disabled" | "ws-fake" | "ws-disorder" | "ws-disorder2"
    )
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct YoutubeWs {
    options: Vec<String>,
    profile: Vec<String>,
}

impl YoutubeWs {
    fn read(dir: &Path) -> Option<Self> {
        let service = std::fs::read_to_string(dir.join("service.bat")).ok()?;
        let settings = std::fs::read_to_string(dir.join(YOUTUBE_WS_FILE));
        Self::parse(&service, settings.as_deref().ok())
    }

    fn parse(service: &str, settings: Option<&str>) -> Option<Self> {
        // Interpret just the declarations in :youtube_ws_status for the installed
        // release. Keep the options and profiles in sync with Flowseal updates.
        let section = service
            .lines()
            .map(str::trim)
            .skip_while(|line| !line.eq_ignore_ascii_case(":youtube_ws_status"))
            .skip(1)
            .take_while(|line| !line.starts_with(':') || line.starts_with("::"))
            .collect::<Vec<_>>();
        let mode = match settings {
            Some(settings) => saved_youtube_ws_mode(settings),
            None => section.iter().find_map(|line| {
                line.strip_prefix(r#"if not exist "%YoutubeWSFile%" set "YoutubeWSRequestedMode="#)?
                    .strip_suffix('"')
            }),
        }
        .unwrap_or("disabled");
        let Some((_, actions, extra)) = section
            .iter()
            .filter_map(|line| {
                let fields = tokenize(line.strip_prefix("call :youtube_ws_mode ")?);
                let [name, actions, rest @ ..] = fields.as_slice() else {
                    return None;
                };
                name.eq_ignore_ascii_case(mode).then(|| {
                    (
                        name.clone(),
                        actions.clone(),
                        rest.first().cloned().unwrap_or_default(),
                    )
                })
            })
            .next()
        else {
            return (!section.is_empty()).then(Self::default);
        };
        let value = |key: &str| {
            section.iter().find_map(|line| {
                let (name, value) = line
                    .strip_prefix(r#"set ""#)?
                    .strip_suffix('"')?
                    .split_once('=')?;
                (name == key && !value.is_empty()).then_some(value)
            })
        };
        let mut options = tokenize(value("YoutubeWSOptions")?);
        options.extend(tokenize(&extra));
        let profile = tokenize(&value("YoutubeWSProfile")?.replace("%YoutubeWSActions%", &actions));
        Some(Self { options, profile })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresetSettings {
    pub executable: &'static str,
    game: GameFilter,
    youtube_ws: Option<YoutubeWs>,
}

impl PresetSettings {
    pub fn read(dir: &Path) -> Option<Self> {
        let executable = executable_name(dir)?;
        Some(Self {
            executable,
            game: GameFilter::read(dir),
            youtube_ws: (executable == WINWS2)
                .then(|| YoutubeWs::read(dir))
                .flatten(),
        })
    }
}

/// Create the user list files that `service.bat:load_user_lists` would create,
/// otherwise winws.exe aborts with "cannot access hostlist file". Returns an
/// error if the lists directory or files can't be written, so the caller can
/// surface a clear message instead of letting winws fail later cryptically.
pub fn ensure_user_lists(install_dir: &Path) -> anyhow::Result<()> {
    use anyhow::Context;
    let lists = install_dir.join("lists");
    std::fs::create_dir_all(&lists)
        .with_context(|| format!("creating lists directory {:?}", lists))?;
    let defaults = [
        ("ipset-exclude-user.txt", "203.0.113.113/32\n"),
        ("list-general-user.txt", "domain.example.abc\n"),
        ("list-exclude-user.txt", "domain.example.abc\n"),
    ];
    for (name, content) in defaults {
        let p = lists.join(name);
        if !p.exists() {
            std::fs::write(&p, content).with_context(|| format!("writing user list {:?}", p))?;
        }
    }
    Ok(())
}

/// Extract the continued launch command for this bundle's executable.
fn extract_winws_command(content: &str, executable: &str) -> Option<String> {
    let mut lines = content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    while let Some(line) = lines.next() {
        let lower = line.to_ascii_lowercase();
        // Accept upstream's START line and direct invocations in custom presets.
        if !lower.starts_with("start ")
            && !lower.starts_with(r#""%"#)
            && !lower.starts_with(executable)
        {
            continue;
        }
        let Some(index) = lower.find(executable) else {
            continue;
        };
        let tail = &line[index + executable.len()..];
        let tail = tail.strip_prefix('"').unwrap_or(tail).trim();
        if !tail.starts_with("--") && tail != "^" {
            continue;
        }
        let mut joined = String::new();
        let mut part = tail;
        loop {
            joined.push_str(part.trim_end_matches('^'));
            if !part.ends_with('^') {
                return Some(joined);
            }
            joined.push(' ');
            part = lines.next()?;
        }
    }
    None
}

/// Tokenize a command string by whitespace, treating double-quoted spans as part of a token.
fn tokenize(cmd: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut has_content = false;
    for ch in cmd.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                has_content = true; // keep empty-quoted tokens out, but mark seen
            }
            c if c.is_whitespace() && !in_quotes => {
                if has_content {
                    tokens.push(std::mem::take(&mut cur));
                    has_content = false;
                }
            }
            c => {
                cur.push(c);
                has_content = true;
            }
        }
    }
    if has_content && !cur.is_empty() {
        tokens.push(cur);
    }
    tokens.retain(|t| !t.is_empty() && t != "^");
    tokens
}

/// Resolve paths after splitting quotes so a directory with spaces is one argument.
pub fn parse_winws_args(
    content: &str,
    install_dir: &Path,
    settings: &PresetSettings,
) -> Option<Vec<String>> {
    let cmd = extract_winws_command(content, settings.executable)?;
    let game = &settings.game;
    let root = std::path::absolute(install_dir).ok()?;
    let generic = if game.mode == GameFilterMode::Udp {
        game.udp()
    } else {
        game.tcp()
    };
    let replacements = [
        ("%~dp0", format!("{}\\", root.display())),
        ("%BIN%", format!("{}\\", root.join("bin").display())),
        ("%LISTS%", format!("{}\\", root.join("lists").display())),
        ("%LUA%", format!("{}\\", root.join("lua").display())),
        ("%GameFilterTCP%", game.tcp().into()),
        ("%GameFilterUDP%", game.udp().into()),
        ("%GameFilter%", generic.into()),
    ];
    let mut args = Vec::new();
    for token in tokenize(&cmd) {
        if token.eq_ignore_ascii_case("%YoutubeWSOptions%") {
            args.extend(settings.youtube_ws.as_ref()?.options.iter().cloned());
        } else if token.eq_ignore_ascii_case("%YoutubeWSProfile%") {
            args.extend(settings.youtube_ws.as_ref()?.profile.iter().cloned());
        } else {
            let mut resolved = String::new();
            let mut rest = token.as_str();
            while let Some(index) = rest.find('%') {
                resolved.push_str(&rest[..index]);
                let variable = &rest[index..];
                let (name, value) = replacements.iter().find(|(name, _)| {
                    variable
                        .get(..name.len())
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(name))
                })?;
                resolved.push_str(value);
                rest = &variable[name.len()..];
            }
            resolved.push_str(rest);
            args.push(resolved);
        }
    }
    (!args.is_empty()).then_some(args)
}

/// Hostlist files referenced by the args (for diagnostics).
pub fn referenced_lists(args: &[String]) -> Vec<String> {
    args.iter()
        .filter_map(|a| {
            for key in [
                "--hostlist=",
                "--ipset=",
                "--hostlist-exclude=",
                "--ipset-exclude=",
            ] {
                if let Some(v) = a.strip_prefix(key) {
                    return Some(v.to_string());
                }
            }
            None
        })
        .collect()
}

/// Guess a category from the preset file name.
pub fn category_for(name: &str) -> Category {
    let n = name.to_lowercase();
    if n.contains("discord") {
        Category::Discord
    } else if n.contains("youtube") || n.contains("yt") {
        Category::Youtube
    } else if n.contains("mgts") {
        Category::Mgts
    } else if n.contains("rostelecom") || n.contains("rt") {
        Category::Rostelecom
    } else if n.contains("mts") {
        Category::Mts
    } else if n.contains("beeline") {
        Category::Beeline
    } else {
        // The flowseal presets are general "mixed" Discord+YouTube bypass profiles.
        Category::Mixed
    }
}

/// Human-friendly description from the preset file name.
pub fn describe(name: &str) -> String {
    let upper = name.to_uppercase();
    if upper == "GENERAL" {
        "Default recommended profile (Discord + YouTube + general TCP/UDP).".to_string()
    } else if upper.contains("FAKE TLS AUTO") {
        "Auto fake-TLS variant. Try if the default profile is unstable.".to_string()
    } else if upper.contains("SIMPLE FAKE") {
        "Lightweight fake-packet variant.".to_string()
    } else if upper.starts_with("GENERAL (ALT") {
        "Alternative desync profile — try if the default does not work for your ISP.".to_string()
    } else {
        "Bypass profile from the zapret distribution.".to_string()
    }
}

/// Build a Strategy from a preset .bat file path, resolving `%GameFilter*%`
/// with the given mode.
pub fn strategy_from_bat(
    bat_path: &Path,
    install_dir: &Path,
    settings: &PresetSettings,
) -> Option<Strategy> {
    let stem = bat_path.file_stem()?.to_string_lossy().to_string();
    if stem.to_ascii_lowercase().starts_with("service") {
        return None;
    }
    let content = std::fs::read_to_string(bat_path).ok()?;
    let args = parse_winws_args(&content, install_dir, settings)?;
    let lists = referenced_lists(&args);
    Some(Strategy {
        id: stem.clone(),
        display_name: stem.clone(),
        category: category_for(&stem),
        description: describe(&stem),
        winws_args: args,
        requires_lists: lists,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn legacy(mode: GameFilterMode) -> PresetSettings {
        let mut game = GameFilter::parse("");
        game.set_mode(mode);
        PresetSettings {
            executable: WINWS,
            game,
            youtube_ws: None,
        }
    }

    // Trimmed but faithful slice of the real general.bat winws invocation.
    const SAMPLE_BAT: &str = concat!(
        "@echo off\r\n",
        "set \"BIN=%~dp0bin\\\"\r\n",
        "set \"LISTS=%~dp0lists\\\"\r\n",
        "cd /d %BIN%\r\n",
        "start \"zapret: %~n0\" /min \"%BIN%winws.exe\" --wf-tcp=80,443,2053,%GameFilterTCP% --wf-udp=443,50000-50100,%GameFilterUDP% ^\r\n",
        "--filter-udp=443 --hostlist=\"%LISTS%list-general.txt\" --hostlist-exclude=\"%LISTS%list-exclude.txt\" --dpi-desync=fake --dpi-desync-repeats=6 --dpi-desync-fake-quic=\"%BIN%quic_initial_www_google_com.bin\" --new ^\r\n",
        "--filter-tcp=443 --hostlist=\"%LISTS%list-google.txt\" --dpi-desync=multisplit --dpi-desync-split-pos=1\r\n",
    );

    #[test]
    fn parses_real_general_bat() {
        let content = SAMPLE_BAT.to_string();
        let dir = PathBuf::from(r"C:\zap");
        let args = parse_winws_args(&content, &dir, &legacy(GameFilterMode::Disabled))
            .expect("should parse");
        let dir = std::path::absolute(dir).unwrap();
        let list = format!(
            "--hostlist={}\\list-general.txt",
            dir.join("lists").display()
        );
        let fake = format!(
            "--dpi-desync-fake-quic={}\\quic_initial_www_google_com.bin",
            dir.join("bin").display()
        );
        // No unresolved batch variables / stray quotes remain
        for a in &args {
            assert!(!a.contains('%'), "unresolved var in: {a}");
            assert!(!a.contains('"'), "stray quote in: {a}");
        }
        // First arg should be the --wf-tcp filter, game filter resolved to 12
        assert!(args[0].starts_with("--wf-tcp="), "first arg: {}", args[0]);
        assert!(
            args[0].ends_with(",12"),
            "game filter not resolved: {}",
            args[0]
        );
        // The --wf-udp filter's %GameFilterUDP% also resolves to the off marker.
        assert!(
            args.iter()
                .any(|a| a.starts_with("--wf-udp=") && a.ends_with(",12")),
            "udp game filter not resolved; args={args:?}"
        );
        // hostlist points at our absolute lists dir
        assert!(
            args.contains(&list),
            "no resolved list-general path; args={args:?}"
        );
        // bin files resolved
        assert!(args.contains(&fake), "no resolved bin path");
        // The start/min prefix must be gone
        assert!(
            !args
                .iter()
                .any(|a| a.eq_ignore_ascii_case("/min") || a.contains("zapret:")),
            "start prefix leaked: {args:?}"
        );
        println!(
            "parsed {} args; sample: {:?}",
            args.len(),
            &args[..args.len().min(6)]
        );
    }

    #[test]
    fn game_filter_modes_resolve_port_ranges() {
        let dir = PathBuf::from(r"C:\zap");
        // TCP-only: --wf-tcp gets the range, --wf-udp stays off.
        let args = parse_winws_args(SAMPLE_BAT, &dir, &legacy(GameFilterMode::Tcp)).unwrap();
        assert!(
            args[0].ends_with(",1024-65535"),
            "tcp not ranged: {}",
            args[0]
        );
        assert!(
            args.iter()
                .any(|a| a.starts_with("--wf-udp=") && a.ends_with(",12")),
            "udp should stay off in TCP mode; args={args:?}"
        );
        // All: both protocols get the range.
        let args = parse_winws_args(SAMPLE_BAT, &dir, &legacy(GameFilterMode::All)).unwrap();
        assert!(args[0].ends_with(",1024-65535"));
        assert!(args
            .iter()
            .any(|a| a.starts_with("--wf-udp=") && a.ends_with(",1024-65535")));
    }

    #[test]
    fn skips_preflight_winws_mentions() {
        let content = concat!(
            "@echo off\r\n",
            "if not exist \"%BIN%winws.exe\" echo missing\r\n",
            "start \"zapret\" /min \"%BIN%winws.exe\" --wf-tcp=80 --hostlist=\"%LISTS%list-general.txt\"\r\n",
        );
        let args = parse_winws_args(
            content,
            &PathBuf::from(r"C:\zap"),
            &legacy(GameFilterMode::Disabled),
        )
        .unwrap();
        assert_eq!(args[0], "--wf-tcp=80");
    }

    #[test]
    fn substitutes_batch_vars_case_insensitively() {
        let content = "\"%bin%winws.exe\" --hostlist=\"%lists%list-general.txt\" --wf-tcp=%gamefiltertcp%\r\n";
        let dir = std::path::absolute(PathBuf::from(r"C:\zap")).unwrap();
        let args = parse_winws_args(content, &dir, &legacy(GameFilterMode::Tcp)).unwrap();
        assert!(
            args.iter().all(|a| !a.contains('%')),
            "unresolved vars: {args:?}"
        );
        assert!(args.contains(&format!(
            "--hostlist={}\\list-general.txt",
            dir.join("lists").display()
        )));
        assert!(args.iter().any(|a| a == "--wf-tcp=1024-65535"));
    }
}
