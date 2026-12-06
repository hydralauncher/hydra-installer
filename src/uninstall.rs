//! `--uninstall`: what Windows' installed apps list runs to remove Hydra Neo.
//!
//! The uninstaller is this executable, copied into Hydra Neo's folder. A
//! running program can't delete its own folder, so after the user confirms it
//! copies itself to a temporary folder and runs from there (`--detached`).
//! That copy removes the app folder, the shortcuts and the installed-apps
//! entry, and keeps the user's data. It can't delete itself while it runs,
//! so it stays in Temp until the next installer or uninstaller run sweeps it
//! (`platform::sweep`), or Windows cleans Temp: no shell command involved.
//! `--quiet` skips every dialog (the entry's `QuietUninstallString`).
use crate::platform::{self, wide, APP_NAME, UNINSTALL_KEY};
use std::path::{Path, PathBuf};
use windows::{
    core::*,
    Win32::{
        Foundation::*,
        System::{
            Com::CoCreateGuid,
            Registry::{RegDeleteTreeW, HKEY_CURRENT_USER},
            Threading::{
                CreateProcessW, OpenProcess, WaitForSingleObject, PROCESS_CREATION_FLAGS,
                PROCESS_INFORMATION, PROCESS_SYNCHRONIZE, STARTUPINFOW,
            },
        },
        UI::WindowsAndMessaging::*,
    },
};

#[derive(Debug, PartialEq)]
pub enum Problem {
    /// The app folder can't be moved: Hydra is open. Nothing was removed.
    InUse(String),
    /// Removed, but some of the folder's files stayed behind.
    Leftovers(String),
}

/// Removes Hydra Neo from `programs`, its shortcut from each of `link_dirs`
/// and its installed-apps entry `key`. The folder is renamed aside first, so
/// while Hydra is open nothing changes at all.
pub fn remove(
    programs: &Path,
    link_dirs: &[PathBuf],
    key: &str,
) -> std::result::Result<(), Problem> {
    let dir = programs.join(APP_NAME);
    let mut leftovers = None;
    if dir.exists() {
        let id = unsafe { CoCreateGuid().unwrap_or_default() };
        let doomed = programs.join(format!("{APP_NAME}.removing-{id:?}"));
        std::fs::rename(&dir, &doomed)
            .map_err(|e| Problem::InUse(format!("{}: {e}", dir.display())))?;
        if let Err(e) = std::fs::remove_dir_all(&doomed) {
            leftovers = Some(format!("{}: {e}", doomed.display()));
        }
    }
    for folder in link_dirs {
        let _ = std::fs::remove_file(folder.join(format!("{APP_NAME}.lnk")));
    }
    let key = wide(key);
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr()));
    }
    leftovers.map_or(Ok(()), |e| Err(Problem::Leftovers(e)))
}

fn message(text: &str, flags: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    let text = wide(text);
    let title = wide(APP_NAME);
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            flags | MB_SETFOREGROUND,
        )
    }
}

/// Runs `--uninstall` with the user's `strings` (the `uninstall` section).
pub fn run(args: &[String], strings: &serde_json::Value) {
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let text = |key: &str| strings["uninstall"][key].as_str().unwrap_or("").to_string();
    let quiet = has("--quiet");
    if !has("--detached") {
        if !quiet && message(&text("confirm"), MB_YESNO | MB_ICONQUESTION) != IDYES {
            return;
        }
        let relaunch = || -> std::io::Result<()> {
            let dir = platform::temporary_dir("uninstall")?;
            let copy = dir.join("uninstall.exe");
            std::fs::copy(std::env::current_exe()?, &copy)?;
            let mut line = wide(&format!(
                "\"{}\" --uninstall --detached --wait {}{}",
                copy.display(),
                std::process::id(),
                if quiet { " --quiet" } else { "" }
            ));
            let (app, folder) = (wide(&copy.to_string_lossy()), wide(&dir.to_string_lossy()));
            let startup = STARTUPINFOW {
                cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                ..Default::default()
            };
            let mut process = PROCESS_INFORMATION::default();
            unsafe {
                // Started from Temp, so it holds no handle on the folder it removes.
                CreateProcessW(
                    PCWSTR(app.as_ptr()),
                    PWSTR(line.as_mut_ptr()),
                    None,
                    None,
                    false,
                    PROCESS_CREATION_FLAGS(0),
                    None,
                    PCWSTR(folder.as_ptr()),
                    &startup,
                    &mut process,
                )?;
                let _ = CloseHandle(process.hThread);
                let _ = CloseHandle(process.hProcess);
            }
            Ok(())
        };
        if let Err(e) = relaunch() {
            if !quiet {
                message(&format!("{}\n\n{e}", text("failed")), MB_OK | MB_ICONERROR);
            }
        }
        return;
    }
    // Copies left by earlier uninstalls; this one is running, so it stays.
    platform::sweep();
    // Let the first copy exit, so its folder can be moved.
    let wait = args
        .iter()
        .position(|a| a == "--wait")
        .and_then(|i| args.get(i + 1))
        .and_then(|pid| pid.parse().ok());
    if let Some(pid) = wait {
        unsafe {
            if let Ok(process) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
                WaitForSingleObject(process, 15_000);
                let _ = CloseHandle(process);
            }
        }
    }
    let result = match platform::programs_dir() {
        Ok(programs) => remove(&programs, &platform::shortcut_dirs(), UNINSTALL_KEY),
        Err(e) => Err(Problem::Leftovers(e)),
    };
    if !quiet {
        match result {
            Ok(()) => message(&text("done"), MB_OK | MB_ICONINFORMATION),
            Err(Problem::InUse(_)) => message(&text("inUse"), MB_OK | MB_ICONWARNING),
            Err(Problem::Leftovers(e)) => {
                message(&format!("{}\n\n{e}", text("failed")), MB_OK | MB_ICONERROR)
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{register, temporary_dir, APP_EXE, PUBLISHER, UNINSTALLER};
    use windows::Win32::System::Registry::{RegGetValueW, RRF_RT_REG_SZ};

    fn read(key: &str, name: &str) -> Option<String> {
        let (key, name) = (wide(key), wide(name));
        let mut buffer = [0u16; 512];
        let mut size = (buffer.len() * 2) as u32;
        unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                PCWSTR(key.as_ptr()),
                PCWSTR(name.as_ptr()),
                RRF_RT_REG_SZ,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&mut size),
            )
            .ok()
            .ok()?;
        }
        let len = buffer.iter().position(|c| *c == 0).unwrap_or(0);
        Some(String::from_utf16_lossy(&buffer[..len]))
    }

    #[test]
    fn registers_and_removes_everything_but_data() {
        let root = temporary_dir("uninstall-test").unwrap();
        let programs = root.join("Programs");
        let links = root.join("Desktop");
        let app_dir = programs.join(APP_NAME);
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::create_dir_all(&links).unwrap();
        std::fs::write(app_dir.join(APP_EXE), b"MZ").unwrap();
        std::fs::write(root.join("uninstaller.exe"), b"MZ uninstaller").unwrap();
        std::fs::write(links.join(format!("{APP_NAME}.lnk")), b"link").unwrap();
        let id = unsafe { CoCreateGuid().unwrap() };
        let key = format!(r"Software\HydraInstallerTest-{id:?}");
        register(&app_dir.join(APP_EXE), &root.join("uninstaller.exe"), &key).unwrap();
        assert_eq!(read(&key, "DisplayName").as_deref(), Some(APP_NAME));
        assert_eq!(read(&key, "Publisher").as_deref(), Some(PUBLISHER));
        let uninstall = read(&key, "UninstallString").unwrap();
        assert!(
            uninstall.ends_with(&format!("{UNINSTALLER}\" --uninstall")),
            "{uninstall}"
        );
        assert!(app_dir.join(UNINSTALLER).is_file());
        // While Hydra holds a file open, nothing is removed.
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(app_dir.join(APP_EXE))
                .unwrap();
            let problem = remove(&programs, std::slice::from_ref(&links), &key).unwrap_err();
            assert!(matches!(problem, Problem::InUse(_)));
            assert!(app_dir.join(APP_EXE).exists());
            assert!(links.join(format!("{APP_NAME}.lnk")).exists());
            assert!(read(&key, "DisplayName").is_some());
        }
        remove(&programs, std::slice::from_ref(&links), &key).unwrap();
        assert!(!app_dir.exists());
        assert_eq!(std::fs::read_dir(&programs).unwrap().count(), 0);
        assert!(!links.join(format!("{APP_NAME}.lnk")).exists());
        assert!(read(&key, "DisplayName").is_none());
        std::fs::remove_dir_all(root).unwrap();
    }
}
