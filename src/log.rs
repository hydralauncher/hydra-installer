//! The installer's log, `HydraInstaller.log` in Temp: what each run did, what
//! failed and where it crashed, in the line format of Hydra Neo's own logs.
//!
//! Starting the installer changes nothing on disk, so lines are held in memory
//! until [`open`], once an install, an update or an uninstall begins, or until
//! the first error. Before [`start`], which most tests never call, lines go
//! nowhere.
use std::{
    ffi::c_void,
    fmt::Display,
    fs::{File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock, TryLockError},
};
use windows::{
    core::PCWSTR,
    Wdk::System::SystemServices::RtlGetVersion,
    Win32::{
        Foundation::{HMODULE, SYSTEMTIME},
        System::{
            Diagnostics::Debug::{SetUnhandledExceptionFilter, EXCEPTION_POINTERS},
            LibraryLoader::{
                GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
                GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            },
            SystemInformation::{GetLocalTime, OSVERSIONINFOW},
        },
    },
};

const NAME: &str = "HydraInstaller.log";
/// A log over this size becomes `HydraInstaller.old.log` when it is opened.
const MAX_SIZE: u64 = 1024 * 1024;
/// Room for a module's path, in UTF-16 units: about twice Windows' usual limit.
const MODULE_PATH_LEN: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Info,
    Warn,
    Error,
}
impl Level {
    fn label(self) -> &'static str {
        match self {
            Level::Info => "[info]",
            Level::Warn => "[warn]",
            Level::Error => "[error]",
        }
    }
}

struct Log {
    file: Option<File>,
    /// Lines from before the file was opened.
    held: String,
}
impl Log {
    const fn new() -> Self {
        Self {
            file: None,
            held: String::new(),
        }
    }
    fn write(&mut self, path: &Path, level: Level, line: &str) {
        match &mut self.file {
            Some(file) => {
                let _ = file.write_all(line.as_bytes());
            }
            None => self.held.push_str(line),
        }
        if level == Level::Error {
            self.open(path);
        }
    }
    fn open(&mut self, path: &Path) {
        if self.file.is_some() {
            return;
        }
        if let Ok(mut file) = append(path) {
            let _ = file.write_all(self.held.as_bytes());
            self.held.clear();
            self.file = Some(file);
        }
    }
}

static PATH: OnceLock<PathBuf> = OnceLock::new();
static LOG: Mutex<Log> = Mutex::new(Log::new());

fn append(path: &Path) -> io::Result<File> {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_SIZE) {
        let _ = std::fs::rename(path, path.with_extension("old.log"));
    }
    OpenOptions::new().create(true).append(true).open(path)
}

fn format_line(time: &SYSTEMTIME, level: Level, text: &str) -> String {
    format!(
        "[{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}] {:<7} {}\r\n",
        time.wYear,
        time.wMonth,
        time.wDay,
        time.wHour,
        time.wMinute,
        time.wSecond,
        time.wMilliseconds,
        level.label(),
        text.replace("\r\n", " ").replace('\n', " ")
    )
}

fn record(level: Level, text: impl Display) {
    if let Some(path) = PATH.get() {
        let line = format_line(&unsafe { GetLocalTime() }, level, &text.to_string());
        let mut log = LOG.lock().unwrap_or_else(|e| e.into_inner());
        log.write(path, level, &line);
    }
}
pub fn info(text: impl Display) {
    record(Level::Info, text);
}
pub fn warn(text: impl Display) {
    record(Level::Warn, text);
}
pub fn error(text: impl Display) {
    record(Level::Error, text);
}

/// Writes the lines held so far to the file, and every later one as it comes.
pub fn open() {
    if let Some(path) = PATH.get() {
        LOG.lock().unwrap_or_else(|e| e.into_inner()).open(path);
    }
}

/// Starts this run's log and catches its crashes.
pub fn start(args: &[String]) {
    start_in(&std::env::temp_dir(), args);
}
fn start_in(dir: &Path, args: &[String]) {
    if PATH.set(dir.join(NAME)).is_err() {
        return;
    }
    info(format_args!(
        "Hydra Installer {} on Windows {}, process {}, arguments: {:?}",
        env!("CARGO_PKG_VERSION"),
        windows_version(),
        std::process::id(),
        args.get(1..).unwrap_or_default(),
    ));
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        crashed(panic);
        default(panic);
    }));
    unsafe {
        SetUnhandledExceptionFilter(Some(on_exception));
    }
}

fn windows_version() -> String {
    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    let _ = unsafe { RtlGetVersion(&mut info) };
    format!(
        "{}.{}.{}",
        info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber
    )
}

/// Records a crash. The thread that crashed may hold the log's lock, so this
/// never waits for it.
fn crashed(what: impl Display) {
    let Some(path) = PATH.get() else {
        return;
    };
    let text = format!("Crashed: {what}");
    let line = format_line(&unsafe { GetLocalTime() }, Level::Error, &text);
    match LOG.try_lock() {
        Ok(mut log) => log.write(path, Level::Error, &line),
        Err(TryLockError::Poisoned(e)) => e.into_inner().write(path, Level::Error, &line),
        Err(TryLockError::WouldBlock) => {
            let _ = append(path).and_then(|mut file| file.write_all(line.as_bytes()));
        }
    }
}

/// A crash outside Rust, such as in a graphics driver, never reaches the panic
/// hook. Windows Error Reporting still gets it afterwards.
unsafe extern "system" fn on_exception(pointers: *const EXCEPTION_POINTERS) -> i32 {
    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
    if let Some(record) = pointers.as_ref().and_then(|p| p.ExceptionRecord.as_ref()) {
        crashed(format_args!(
            "exception 0x{:08X} in {}",
            record.ExceptionCode.0,
            place(record.ExceptionAddress)
        ));
    }
    EXCEPTION_CONTINUE_SEARCH
}

/// The module that holds `address` and the offset in it: the address alone
/// means nothing, since Windows loads modules at a different place each time.
unsafe fn place(address: *mut c_void) -> String {
    let mut module = HMODULE::default();
    let found = GetModuleHandleExW(
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        PCWSTR(address.cast()),
        &mut module,
    );
    if found.is_err() {
        return format!("no module, at {address:?}");
    }
    let mut name = [0u16; MODULE_PATH_LEN];
    let len = GetModuleFileNameW(module, &mut name) as usize;
    let name = String::from_utf16_lossy(&name[..len]);
    let offset = address as usize - module.0 as usize;
    format!("{}+0x{offset:X}", name.rsplit('\\').next().unwrap_or(&name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::temporary_dir;
    use windows::Win32::System::Diagnostics::Debug::{SetErrorMode, SEM_NOGPFAULTERRORBOX};

    #[test]
    fn formats_one_line_per_entry() {
        let time = SYSTEMTIME {
            wYear: 2026,
            wMonth: 1,
            wDay: 2,
            wHour: 3,
            wMinute: 4,
            wSecond: 5,
            wMilliseconds: 6,
            ..Default::default()
        };
        assert_eq!(
            format_line(&time, Level::Info, "one\r\ntwo\nthree"),
            "[2026-01-02 03:04:05.006] [info]  one two three\r\n"
        );
        assert_eq!(
            format_line(&time, Level::Error, "x"),
            "[2026-01-02 03:04:05.006] [error] x\r\n"
        );
    }

    #[test]
    fn touches_the_disk_only_once_opened_or_failing() {
        let dir = temporary_dir("log-test").unwrap();
        for (name, fail) in [("opened.log", false), ("failed.log", true)] {
            let path = dir.join(name);
            let mut log = Log::new();
            log.write(&path, Level::Info, "a\n");
            log.write(&path, Level::Warn, "b\n");
            assert!(!path.exists());
            if fail {
                log.write(&path, Level::Error, "c\n");
            } else {
                log.open(&path);
                log.write(&path, Level::Info, "c\n");
            }
            log.write(&path, Level::Info, "d\n");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\nb\nc\nd\n");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn keeps_earlier_runs_until_the_file_is_large() {
        let dir = temporary_dir("log-test").unwrap();
        let path = dir.join(NAME);
        for run in ["first\n", "second\n"] {
            Log::new().write(&path, Level::Error, run);
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first\nsecond\n");
        std::fs::write(&path, vec![b'x'; MAX_SIZE as usize + 1]).unwrap();
        Log::new().write(&path, Level::Error, "third\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "third\n");
        let old = std::fs::metadata(dir.join("HydraInstaller.old.log")).unwrap();
        assert_eq!(old.len(), MAX_SIZE + 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    const CRASH_DIR: &str = "HYDRA_INSTALLER_TEST_CRASH_DIR";
    const CRASH_KIND: &str = "HYDRA_INSTALLER_TEST_CRASH_KIND";
    /// In the first 64 KiB, which Windows never maps: writing there crashes.
    const UNMAPPED_ADDRESS: usize = 16;

    /// Not a test: the process `records_crashes` starts, to crash in it.
    #[test]
    #[ignore = "crashes on purpose, started by records_crashes"]
    fn crash() {
        let (Some(dir), Ok(kind)) = (std::env::var_os(CRASH_DIR), std::env::var(CRASH_KIND)) else {
            return;
        };
        unsafe { SetErrorMode(SEM_NOGPFAULTERRORBOX) };
        start_in(Path::new(&dir), &["installer.exe".into(), "--flag".into()]);
        info("before");
        let _held = (kind == "locked").then(|| LOG.lock().unwrap());
        if kind == "exception" {
            unsafe { std::ptr::without_provenance_mut::<u32>(UNMAPPED_ADDRESS).write_volatile(1) };
        }
        panic!("on\npurpose");
    }

    #[test]
    fn records_crashes() {
        let exe = std::env::current_exe().unwrap();
        for (kind, expected) in [
            ("panic", "on purpose"),
            ("locked", "on purpose"),
            ("exception", "Crashed: exception 0xC0000005 in "),
        ] {
            let dir = temporary_dir("log-test").unwrap();
            let status = std::process::Command::new(&exe)
                .args(["--exact", "log::tests::crash", "--ignored"])
                .env(CRASH_DIR, &dir)
                .env(CRASH_KIND, kind)
                .output()
                .unwrap()
                .status;
            assert!(!status.success(), "{kind}");
            let text = std::fs::read_to_string(dir.join(NAME)).unwrap();
            let last = text.lines().last().unwrap();
            assert!(last.contains("[error] Crashed: "), "{kind}: {text}");
            assert!(last.contains(expected), "{kind}: {text}");
            // With the lock taken, only the crash itself is written.
            if kind != "locked" {
                assert!(text.contains(r#"arguments: ["--flag"]"#), "{kind}: {text}");
                assert!(text.contains("before"), "{kind}: {text}");
            }
            if kind == "exception" {
                let module = exe.file_name().unwrap().to_string_lossy();
                assert!(last.contains(&format!("{module}+0x")), "{kind}: {text}");
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}
