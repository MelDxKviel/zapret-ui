pub use zapret_ui::{contracts, ports};
// Exercise the Windows preset format on both platforms, just as
// macos_core_tests exercises the macOS TSV format on either host.
#[path = "../src/zapret/catalog.rs"]
pub mod catalog;

pub mod zapret {
    pub use crate::catalog;
    pub use zapret_ui::zapret::batparse;
}

use ports::StrategyCatalog;
use tempfile::TempDir;
use zapret::catalog::LocalStrategyCatalog;

/// Build a throwaway install dir containing a couple of preset `.bat` files
/// shaped like the real zapret distribution, plus a service.bat that must be
/// ignored. Returns the `TempDir` guard (kept alive by the caller) so parallel
/// tests get isolated, auto-cleaned directories instead of a shared pid path.
fn make_fixture() -> TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    std::fs::write(dir.join("winws.exe"), b"stub").unwrap();
    let winws = |name: &str| {
        format!(
            "@echo off\r\nset \"BIN=%~dp0bin\\\"\r\nset \"LISTS=%~dp0lists\\\"\r\n\
         start \"zapret: {name}\" /min \"%BIN%winws.exe\" --wf-tcp=80,443 \
         --hostlist=\"%LISTS%list-general.txt\" --dpi-desync=fake\r\n"
        )
    };

    std::fs::write(dir.join("general.bat"), winws("general")).unwrap();
    std::fs::write(dir.join("general (ALT).bat"), winws("alt")).unwrap();
    // service.bat must be skipped by the catalog.
    std::fs::write(
        dir.join("service.bat"),
        "@echo off\r\nrem control script\r\n",
    )
    .unwrap();
    tmp
}

#[test]
fn scans_bat_presets_and_skips_service() {
    let tmp = make_fixture();
    let catalog = LocalStrategyCatalog::new(tmp.path().to_path_buf());
    let all = catalog.all();

    assert_eq!(
        all.len(),
        2,
        "should find exactly the two preset .bat files, got {}",
        all.len()
    );
    assert!(
        all.iter().all(|s| !s.id.eq_ignore_ascii_case("service")),
        "service.bat must be skipped"
    );
    // "general" is ranked first.
    assert_eq!(all[0].id, "general");
}

#[test]
fn parses_resolved_args() {
    let tmp = make_fixture();
    let dir = tmp.path();
    let catalog = LocalStrategyCatalog::new(dir.to_path_buf());
    let s = catalog.by_id("general").expect("general should exist");

    assert_eq!(s.winws_args[0], "--wf-tcp=80,443");
    // %LISTS% resolved to an absolute path, no batch variables remain.
    assert!(s
        .winws_args
        .iter()
        .any(|a| a.contains("list-general.txt") && a.contains(&dir.display().to_string())));
    assert!(
        s.winws_args.iter().all(|a| !a.contains('%')),
        "no unresolved %vars%"
    );

    assert!(catalog.by_id("does-not-exist").is_none());
}

#[test]
fn empty_dir_yields_no_strategies() {
    let tmp = tempfile::tempdir().unwrap();
    let catalog = LocalStrategyCatalog::new(tmp.path().to_path_buf());
    assert!(
        catalog.all().is_empty(),
        "empty install dir should have no strategies"
    );
}

#[test]
fn discovers_flowseal_v2_presets_and_expands_tuning_without_running_them() {
    let tmp = make_fixture();
    let dir = tmp.path();
    std::fs::create_dir(dir.join("bin")).unwrap();
    std::fs::create_dir(dir.join("utils")).unwrap();
    std::fs::write(dir.join("bin/winws2.exe"), b"stub").unwrap();
    std::fs::write(
        dir.join("service.bat"),
        r#"
:youtube_ws_status
set "YoutubeWSOptions="
set "YoutubeWSProfile="
if not exist "%YoutubeWSFile%" set "YoutubeWSRequestedMode=ws-disorder"
call :youtube_ws_mode disabled
call :youtube_ws_mode ws-disorder "--lua-desync=example"
set "YoutubeWSOptions=--lua-init=@"..\lua\extra.lua""
set "YoutubeWSProfile=--name="WS profile" %YoutubeWSActions% --new"
:youtube_ws_mode
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("general.bat"),
        r#"
start "zapret: %~n0" /min "%BIN%winws2.exe" --wf-tcp-out=443,%GameFilterTCP% %YoutubeWSOptions% ^

--lua-init=@"%LUA%example.lua" ^
%YoutubeWSProfile% ^
--name="Last profile" --filter-udp=%GameFilterUDP%
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("utils/game_filter.enabled"),
        "mode=tcp\ntcp=1024-1934,1936-65535\nudp=65536\n",
    )
    .unwrap();

    let catalog = LocalStrategyCatalog::new(dir.to_path_buf());
    let entries = catalog.all();
    assert_eq!(entries.len(), 1, "an old winws.exe preset must be excluded");
    let args = &entries[0].winws_args;
    assert_eq!(args[0], "--wf-tcp-out=443,1024-1934,1936-65535");
    assert!(args
        .iter()
        .any(|arg| arg == r"--lua-init=@..\lua\extra.lua"));
    assert!(args
        .iter()
        .any(|arg| arg == &format!("--lua-init=@{}\\example.lua", dir.join("lua").display())));
    assert!(args.iter().any(|arg| arg == "--name=WS profile"));
    assert_eq!(args.last().unwrap(), "--filter-udp=12");

    std::fs::write(dir.join("utils/youtube_ws.enabled"), "mode=disabled\n").unwrap();
    let args = catalog.by_id("general").unwrap().winws_args;
    assert!(!args
        .iter()
        .any(|arg| arg.contains("WS profile") || arg.contains("extra.lua")));
    assert!(args.iter().any(|arg| arg == "--name=Last profile"));
}
