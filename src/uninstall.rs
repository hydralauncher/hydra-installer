//! `--uninstall`: what Windows' installed apps list runs to remove Hydra Neo.
//!
//! The uninstaller is this executable, copied into Hydra Neo's folder. After
//! the user confirms, it renames the app folder aside, moves itself out of it
//! to a folder in Temp (a running program can't be deleted, but Windows lets
//! it be renamed), and deletes the rest. Then it removes the shortcuts and the
//! installed-apps entry, and keeps the user's data. It starts no other
//! process. The moved file stays in Temp until the next installer or
//! uninstaller run sweeps it (`platform::sweep`), or Windows cleans Temp.
//! `--quiet` skips every dialog (the entry's `QuietUninstallString`).
use crate::{
    language::{tr, Locale},
    log,
    platform::{self, wide, Lock, APP_NAME, BACKUP, LOCK_PATIENCE, UNINSTALL_KEY},
};
use std::{
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};
use windows::{
    core::*,
    Win32::{
        System::{
            Com::CoCreateGuid,
            Registry::{RegDeleteTreeW, HKEY_CURRENT_USER},
        },
        UI::WindowsAndMessaging::*,
    },
};

#[derive(Debug, PartialEq)]
pub enum Problem {
    /// The app folder can't be moved: Hydra is open, or an install is still
    /// running. Nothing was removed.
    InUse(String),
    /// Removed, but some of the folder's files stayed behind.
    Leftovers(String),
}

/// Removes Hydra Neo from `programs`, its shortcut from each of `link_dirs`
/// and its installed-apps entry `key`. The folder is renamed aside first, so
/// while Hydra is open the app, its shortcuts and its entry stay as they are.
/// `running`, this uninstaller, is moved out of the folder before it is
/// deleted ([`step_out`]). It all happens under the install [`Lock`], so an
/// install can't put a new app in place halfway through and lose its
/// shortcuts and its entry.
pub fn remove(
    programs: &Path,
    link_dirs: &[PathBuf],
    key: &str,
    running: Option<&Path>,
) -> std::result::Result<(), Problem> {
    let _lock = Lock::acquire(programs, LOCK_PATIENCE, &AtomicBool::new(false))
        .map_err(|e| Problem::InUse(format!("An install is still running: {e}")))?;
    // Copies an interrupted install left go too, and first: the next install
    // would put one back as the app (`platform::sweep`).
    let backup = format!("{APP_NAME}{BACKUP}");
    let mut doomed: Vec<PathBuf> = std::fs::read_dir(programs)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&backup))
        .map(|e| e.path())
        .collect();
    let dir = programs.join(APP_NAME);
    if dir.exists() {
        doomed.push(dir);
    }
    let mut leftovers = None;
    for path in doomed {
        // Renamed before it is deleted: what can't be moved stops the
        // uninstall with the app untouched, and what can't be deleted is left
        // under a name nothing puts back.
        let id = unsafe { CoCreateGuid().unwrap_or_default() };
        let aside = programs.join(format!("{APP_NAME}.removing-{id:?}"));
        std::fs::rename(&path, &aside)
            .map_err(|e| Problem::InUse(format!("{}: {e}", path.display())))?;
        if let Some(inner) = running.and_then(|exe| within(exe, &path)) {
            step_out(&aside.join(inner), programs);
        }
        if let Err(e) = std::fs::remove_dir_all(&aside) {
            leftovers.get_or_insert(format!("{}: {e}", aside.display()));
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

/// `path` relative to `dir`, when it is inside it. Letter case is ignored,
/// as Windows ignores it.
fn within(path: &Path, dir: &Path) -> Option<PathBuf> {
    let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    let depth = lower(path)
        .strip_prefix(lower(dir))
        .ok()?
        .components()
        .count();
    let skip = path.components().count().checked_sub(depth)?;
    Some(path.components().skip(skip).collect())
}

/// Moves the running uninstaller at `exe` out of the folder being deleted:
/// Windows lets a running program be renamed, though not deleted. It goes to
/// a new folder in Temp or, should Temp be on another drive, to a
/// `.removing-` folder in `programs` that a later sweep deletes.
fn step_out(exe: &Path, programs: &Path) {
    let Some(name) = exe.file_name() else {
        return;
    };
    let in_temp = || platform::temporary_dir("uninstall").ok();
    let beside = || {
        let id = unsafe { CoCreateGuid().ok()? };
        let dir = programs.join(format!("{APP_NAME}.removing-{id:?}"));
        std::fs::create_dir(&dir).ok().map(|()| dir)
    };
    let places: [&dyn Fn() -> Option<PathBuf>; 2] = [&in_temp, &beside];
    for dir in places.iter().filter_map(|place| place()) {
        if std::fs::rename(exe, dir.join(name)).is_ok() {
            return;
        }
        let _ = std::fs::remove_dir(&dir);
    }
}

/// Runs `--uninstall` in the user's language (the `uninstall` strings).
pub fn run(args: &[String], locale: &Locale) {
    let text = |key: &str| tr(&locale.strings, &format!("uninstall.{key}")).to_string();
    let message = |text: &str, flags| {
        let direction = if locale.rtl {
            MB_RTLREADING | MB_RIGHT
        } else {
            MESSAGEBOX_STYLE(0)
        };
        message(text, flags | direction)
    };
    let quiet = args.iter().any(|a| a == "--quiet");
    if !quiet && message(&text("confirm"), MB_YESNO | MB_ICONQUESTION) != IDYES {
        return;
    }
    log::open();
    let running = std::env::current_exe().ok();
    // The working directory would hold the app folder open.
    let _ = std::env::set_current_dir(std::env::temp_dir());
    // What earlier runs left behind, such as the files earlier uninstalls
    // moved to Temp.
    platform::sweep();
    let result = match platform::programs_dir() {
        Ok(programs) => remove(
            &programs,
            &platform::shortcut_dirs(),
            UNINSTALL_KEY,
            running.as_deref(),
        ),
        Err(e) => Err(Problem::Leftovers(e)),
    };
    match &result {
        Ok(()) => log::info("Uninstalled Hydra Neo"),
        Err(Problem::InUse(e)) => log::error(format_args!("Nothing was uninstalled: {e}")),
        Err(Problem::Leftovers(e)) => {
            log::error(format_args!("Uninstalled, but files stayed behind: {e}"))
        }
    }
    if !quiet {
        match result {
            Ok(()) => message(&text("done"), MB_OK | MB_ICONINFORMATION),
            Err(Problem::InUse(_)) => message(&text("in_use"), MB_OK | MB_ICONWARNING),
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
        let id = unsafe { CoCreateGuid().unwrap() };
        let uninstaller = format!("MZ uninstaller {id:?}");
        std::fs::write(root.join("uninstaller.exe"), &uninstaller).unwrap();
        std::fs::write(links.join(format!("{APP_NAME}.lnk")), b"link").unwrap();
        let backup = programs.join(format!("{APP_NAME}{BACKUP}{{A}}"));
        std::fs::create_dir_all(&backup).unwrap();
        std::fs::write(backup.join(APP_EXE), b"MZ").unwrap();
        let key = format!(r"Software\HydraInstallerTest-{id:?}");
        register(&app_dir.join(APP_EXE), &root.join("uninstaller.exe"), &key).unwrap();
        assert_eq!(read(&key, "DisplayName").as_deref(), Some(APP_NAME));
        assert_eq!(read(&key, "Publisher").as_deref(), Some(PUBLISHER));
        let uninstall = read(&key, "UninstallString").unwrap();
        assert!(
            uninstall.ends_with(&format!("{UNINSTALLER}\" --uninstall")),
            "{uninstall}"
        );
        let running = app_dir.join(UNINSTALLER);
        assert!(running.is_file());
        // While Hydra holds a file open, nothing is removed.
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(app_dir.join(APP_EXE))
                .unwrap();
            let problem = remove(
                &programs,
                std::slice::from_ref(&links),
                &key,
                Some(&running),
            )
            .unwrap_err();
            assert!(matches!(problem, Problem::InUse(_)));
            assert!(app_dir.join(APP_EXE).exists());
            assert!(running.is_file());
            assert!(links.join(format!("{APP_NAME}.lnk")).exists());
            assert!(read(&key, "DisplayName").is_some());
        }
        // Nor while something holds a file of a copy an install left behind.
        std::fs::create_dir_all(&backup).unwrap();
        std::fs::write(backup.join(APP_EXE), b"MZ").unwrap();
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(backup.join(APP_EXE))
                .unwrap();
            let problem = remove(
                &programs,
                std::slice::from_ref(&links),
                &key,
                Some(&running),
            )
            .unwrap_err();
            assert!(matches!(problem, Problem::InUse(_)));
            assert!(app_dir.join(APP_EXE).exists());
            assert!(running.is_file());
            assert!(read(&key, "DisplayName").is_some());
        }
        remove(
            &programs,
            std::slice::from_ref(&links),
            &key,
            Some(&running),
        )
        .unwrap();
        assert!(!app_dir.exists());
        assert_eq!(std::fs::read_dir(&programs).unwrap().count(), 0);
        // The uninstaller moved itself to a folder in Temp, for a sweep.
        let moved: Vec<PathBuf> = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .flatten()
            .filter(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.starts_with("HydraInstaller-uninstall-")
                    && std::fs::read_to_string(e.path().join(UNINSTALLER))
                        .is_ok_and(|text| text == uninstaller)
            })
            .map(|e| e.path())
            .collect();
        assert_eq!(moved.len(), 1);
        std::fs::remove_dir_all(&moved[0]).unwrap();
        assert!(!links.join(format!("{APP_NAME}.lnk")).exists());
        assert!(read(&key, "DisplayName").is_none());
        std::fs::remove_dir_all(root).unwrap();
    }
}
