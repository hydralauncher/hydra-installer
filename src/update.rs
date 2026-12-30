//! Runs as an update of the Electron app (Hydra 4). Its updater, electron-updater,
//! starts whatever executable `latest.yml` lists the way it would start an NSIS
//! setup: `--updated --force-run` when the user asked for the update, and
//! `--updated /S` once the Electron app has quit with an update downloaded.
use crate::{
    model::{Event, Failure, Kind},
    platform::{self, Cache, APP_EXE, APP_NAME, UNINSTALL_KEY},
};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::{atomic::AtomicBool, mpsc, Arc},
};

/// Hydra Neo removes the Electron app and exits, without a window.
const REPLACE_ELECTRON: &str = "--replace-electron";
/// Set in Hydra Neo's installed-apps entry once a silent update installed a
/// release that knows `REPLACE_ELECTRON`. An older one would open its window.
const REPLACES_ELECTRON: &str = "ReplacesElectron";
const ERROR_LOG: &str = "HydraInstaller-update-error.log";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The window, installing at once and opening Hydra at the end.
    Visible,
    /// No window: the user closed Hydra and gets the new one the next time.
    Silent,
}
impl Mode {
    pub fn of(args: &[String]) -> Option<Mode> {
        let has = |flag: &str| args.iter().any(|a| a == flag);
        has("--updated").then(|| {
            if has("/S") {
                Mode::Silent
            } else {
                Mode::Visible
            }
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    /// Hydra Neo is open, so its files can't be replaced.
    Nothing,
    Install,
    /// Installed by an earlier silent update that couldn't remove the
    /// Electron app: only that is left, and nothing is downloaded again.
    Replace,
}
fn next(installed: bool, open: bool, replaces: bool) -> Step {
    match (installed, open, replaces) {
        (true, _, true) => Step::Replace,
        (true, true, false) => Step::Nothing,
        _ => Step::Install,
    }
}

/// Windows refuses to open a running program for writing.
fn is_open(exe: &Path) -> bool {
    exe.is_file() && std::fs::OpenOptions::new().write(true).open(exe).is_err()
}

fn install() -> Result<PathBuf, Failure> {
    let (tx, rx) = mpsc::channel();
    let cache = Cache::default();
    platform::install(tx, false, Arc::new(AtomicBool::new(false)), cache.clone());
    let result = rx.iter().find_map(|event| match event {
        Event::Installed(app) => Some(Ok(app)),
        Event::Error(failure) => Some(Err(failure)),
        _ => None,
    });
    if let Some(kept) = cache.lock().unwrap_or_else(|e| e.into_inner()).take() {
        kept.discard();
    }
    result.unwrap_or_else(|| Err(Failure::new(Kind::Unknown, "the install reported nothing")))
}

/// Installs Hydra Neo and has it remove the Electron app.
fn update() -> Result<(), Failure> {
    let programs = platform::programs_dir().map_err(|e| Failure::new(Kind::FileError, e))?;
    let installed = programs.join(APP_NAME).join(APP_EXE);
    let replaces = platform::flag(UNINSTALL_KEY, REPLACES_ELECTRON);
    let app = match next(installed.is_file(), is_open(&installed), replaces) {
        Step::Nothing => return Ok(()),
        Step::Replace => installed,
        Step::Install => {
            let app = install()?;
            let _ = platform::set_flag(UNINSTALL_KEY, REPLACES_ELECTRON);
            app
        }
    };
    Command::new(&app)
        .arg(REPLACE_ELECTRON)
        .current_dir(app.parent().unwrap_or(&app))
        .spawn()
        .map_err(|e| Failure::new(Kind::LaunchFailed, e))?;
    Ok(())
}

/// Leaves the last run's failure in `log`, for support: no window shows it.
fn record(result: &Result<(), Failure>, log: &Path) {
    let _ = match result {
        Ok(()) => std::fs::remove_file(log),
        Err(failure) => std::fs::write(log, failure.to_string()),
    };
}

/// Runs the update without a window and returns the exit code. After a failure
/// the Electron app is untouched, and its updater runs this again the next
/// time it quits.
pub fn run_silent() -> i32 {
    let result = update();
    record(&result, &std::env::temp_dir().join(ERROR_LOG));
    result.is_err().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::{
        Com::CoCreateGuid,
        Registry::{RegDeleteKeyW, HKEY_CURRENT_USER},
    };

    fn mode(args: &[&str]) -> Option<Mode> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        Mode::of(&args)
    }

    #[test]
    fn reads_what_electron_updater_passes() {
        let exe = "hydra-installer.exe";
        assert_eq!(mode(&[exe]), None);
        assert_eq!(mode(&[exe, "/S"]), None);
        assert_eq!(
            mode(&[exe, "--updated", "--force-run"]),
            Some(Mode::Visible)
        );
        assert_eq!(mode(&[exe, "--updated", "/S"]), Some(Mode::Silent));
    }

    #[test]
    fn downloads_only_when_it_can_help() {
        assert_eq!(next(false, false, false), Step::Install);
        // The entry outlived the app's folder.
        assert_eq!(next(false, false, true), Step::Install);
        assert_eq!(next(true, false, false), Step::Install);
        assert_eq!(next(true, true, false), Step::Nothing);
        assert_eq!(next(true, false, true), Step::Replace);
        assert_eq!(next(true, true, true), Step::Replace);
    }

    #[test]
    fn a_running_program_is_open() {
        assert!(is_open(&std::env::current_exe().unwrap()));
        assert!(!is_open(Path::new(r"C:\missing\Hydra Neo.exe")));
    }

    #[test]
    fn records_the_last_failure_only() {
        let root = platform::temporary_dir("update-log-test").unwrap();
        let log = root.join(ERROR_LOG);
        let failure = Failure::new(Kind::DiskFull, "os error 112");
        record(&Err(failure), &log);
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "DiskFull: os error 112"
        );
        record(&Ok(()), &log);
        assert!(!log.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn remembers_the_flag_in_an_existing_entry_only() {
        let id = unsafe { CoCreateGuid().unwrap() };
        let key = format!(r"Software\HydraInstallerTest-{id:?}");
        assert!(platform::set_flag(&key, REPLACES_ELECTRON).is_err());
        assert!(!platform::flag(&key, REPLACES_ELECTRON));
        let root = platform::temporary_dir("update-test").unwrap();
        let app = root.join(APP_EXE);
        std::fs::write(&app, b"MZ").unwrap();
        platform::register(&app, &app, &key).unwrap();
        assert!(!platform::flag(&key, REPLACES_ELECTRON));
        platform::set_flag(&key, REPLACES_ELECTRON).unwrap();
        assert!(platform::flag(&key, REPLACES_ELECTRON));
        let name = platform::wide(&key);
        unsafe {
            RegDeleteKeyW(HKEY_CURRENT_USER, windows::core::PCWSTR(name.as_ptr()))
                .ok()
                .unwrap()
        };
        std::fs::remove_dir_all(&root).unwrap();
    }
}
