use std::path::{Path, PathBuf};

/// Machine-wide, admin-only directory used for **service-mode** binaries:
/// `%ProgramData%\zapret-ui\zapret`. The per-user `%APPDATA%` install dir is
/// writable by the (unprivileged) user, so pointing a `LocalSystem` service at
/// it would let that user swap `winws.exe` and gain code execution as SYSTEM.
/// The elevated installer copies the install here and locks it down (see
/// `service.rs::prepare_protected_dir`) before registering the service.
pub fn service_install_dir() -> PathBuf {
    program_data_root().join("zapret")
}

#[cfg(windows)]
pub(crate) fn legacy_beta_service_dir() -> PathBuf {
    program_data_root().join("zapret2")
}

fn program_data_root() -> PathBuf {
    std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
        .join("zapret-ui")
}

#[cfg(windows)]
pub fn core_executable(dir: &Path) -> PathBuf {
    use crate::zapret::batparse::{executable_name, WINWS2};
    let name = executable_name(dir).unwrap_or(WINWS2);
    let bin = dir.join("bin").join(name);
    if name == WINWS2 || bin.is_file() {
        bin
    } else {
        dir.join(name)
    }
}

/// Machine-wide location for one-shot elevated helper result files. The helper
/// locks this directory down to Administrators/System write + Users read before
/// writing a result, so same-user processes cannot race a forged outcome in temp.
pub fn elevation_result_dir() -> PathBuf {
    program_data_root().join("elev-results")
}

/// Helper to check if a directory has a valid installation.
/// A pre-2.0 Flowseal install remains usable until its next core update.
pub fn is_valid_install_dir(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::zapret::macos_bundle::valid_payload(path)
    }
    #[cfg(not(target_os = "macos"))]
    {
        use crate::zapret::batparse::{executable_name, WINWS, WINWS2};
        match executable_name(path) {
            Some(WINWS) => true,
            Some(WINWS2) => valid_flowseal_bundle(path),
            _ => false,
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn valid_flowseal_bundle(path: &Path) -> bool {
    [
        "bin/winws2.exe",
        "bin/WinDivert.dll",
        "bin/WinDivert64.sys",
        "bin/cygwin1.dll",
        "lua/blobs.lua",
        "lua/zapret-lib.lua",
        "lua/zapret-antidpi.lua",
        "lua/wssize-compensate.lua",
        "lua/wssize-retry.lua",
        "bin/ACTIVE_DISCORD_UDP.bin",
        "bin/ACTIVE_GAME_UDP.bin",
        "service.bat",
    ]
    .iter()
    .all(|file| {
        std::fs::metadata(path.join(file)).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
    })
}

pub fn lists_dir(install_dir: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        let _ = install_dir;
        crate::zapret::macos_bundle::user_data_dir()
            .unwrap_or_default()
            .join("lists")
    }
    #[cfg(not(target_os = "macos"))]
    {
        install_dir.join("lists")
    }
}

/// Resolve a Windows utility without searching the working directory, PATH or
/// environment variables. These callers can run elevated.
pub fn system_executable(name: &str) -> anyhow::Result<PathBuf> {
    if name.is_empty() || name.contains(['/', '\\', ':']) || name == "." || name == ".." {
        anyhow::bail!("Expected a system executable basename, got {name:?}");
    }
    #[cfg(windows)]
    {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;

        extern "system" {
            fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
        }
        let mut buffer = vec![0u16; 32_768];
        let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
        if len == 0 || len >= buffer.len() {
            anyhow::bail!(
                "Failed to resolve the Windows system directory: {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(PathBuf::from(OsString::from_wide(&buffer[..len])).join(name))
    }
    #[cfg(not(windows))]
    {
        anyhow::bail!("Windows system utilities are unavailable on this platform")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_named_winws_is_not_an_installation() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("winws.exe")).unwrap();
        assert!(!is_valid_install_dir(tmp.path()));
    }

    #[test]
    fn system_executable_rejects_paths() {
        for name in ["", "..", "../sc.exe", r"C:\sc.exe", r"sub\sc.exe"] {
            assert!(system_executable(name).is_err());
        }
    }

    #[cfg(windows)]
    #[test]
    fn system_executable_resolves_an_absolute_system_path() {
        let exe = system_executable("sc.exe").unwrap();
        assert!(exe.is_absolute());
        assert!(exe.is_file());
        assert_eq!(exe.file_name().unwrap(), "sc.exe");
    }
}
