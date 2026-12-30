use crate::{
    log,
    model::{self, Event, Failure, Kind, Package},
    unzip,
};
use std::{
    ffi::c_void,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use windows::{
    core::*,
    Win32::{
        Foundation::*,
        Networking::WinHttp::*,
        Security::Cryptography::*,
        System::{
            Com::*,
            Registry::*,
            Threading::{GetCurrentProcessId, GetProcessId, WaitForSingleObject},
        },
        UI::{Shell::*, WindowsAndMessaging::*},
    },
};

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
pub fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}
/// Classifies a WinHTTP failure: name resolution and connection refusals mean
/// the machine is offline; everything else is a reachable but failing path.
fn net(e: Error) -> Failure {
    let code = e.code().0 as u32;
    let win32 = if code >> 16 == 0x8007 {
        code & 0xffff
    } else {
        0
    };
    let kind = match win32 {
        12007 | 12029 => Kind::Offline,
        _ => Kind::Unreachable,
    };
    Failure::new(kind, e)
}
struct Internet(*mut c_void);
impl Internet {
    fn new(p: *mut c_void) -> Result<Self> {
        if p.is_null() {
            Err(Error::from_win32())
        } else {
            Ok(Self(p))
        }
    }
}
impl Drop for Internet {
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}
pub struct Http {
    request: Internet,
    _connection: Internet,
    _session: Internet,
    pub total: Option<u64>,
}
impl Http {
    pub fn get(url: &str) -> std::result::Result<Self, Failure> {
        fn bad(e: impl std::fmt::Display) -> Failure {
            Failure::new(Kind::BadRelease, e)
        }
        unsafe {
            let url16 = wide(url);
            let mut parts = URL_COMPONENTS {
                dwStructSize: std::mem::size_of::<URL_COMPONENTS>() as u32,
                dwHostNameLength: u32::MAX,
                dwUrlPathLength: u32::MAX,
                dwExtraInfoLength: u32::MAX,
                ..Default::default()
            };
            WinHttpCrackUrl(&url16[..url16.len() - 1], 0, &mut parts).map_err(bad)?;
            if parts.nScheme != WINHTTP_INTERNET_SCHEME_HTTPS {
                return Err(bad("Only HTTPS downloads are supported"));
            }
            if parts.dwHostNameLength == 0 || parts.lpszHostName.is_null() {
                return Err(bad("Download URL has no host"));
            }
            let host = wide(&String::from_utf16_lossy(std::slice::from_raw_parts(
                parts.lpszHostName.0,
                parts.dwHostNameLength as usize,
            )));
            let path = if parts.dwUrlPathLength == 0 {
                "/".into()
            } else {
                String::from_utf16_lossy(std::slice::from_raw_parts(
                    parts.lpszUrlPath.0,
                    parts.dwUrlPathLength as usize,
                ))
            };
            let extra = if parts.dwExtraInfoLength > 0 {
                String::from_utf16_lossy(std::slice::from_raw_parts(
                    parts.lpszExtraInfo.0,
                    parts.dwExtraInfoLength as usize,
                ))
            } else {
                String::new()
            };
            let path = wide(&format!("{path}{extra}"));
            let session = Internet::new(WinHttpOpen(
                w!("HydraInstaller/0.1"),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            ))
            .map_err(net)?;
            WinHttpSetTimeouts(session.0, 15000, 15000, 30000, 30000).map_err(net)?;
            let connection = Internet::new(WinHttpConnect(
                session.0,
                PCWSTR(host.as_ptr()),
                parts.nPort,
                0,
            ))
            .map_err(net)?;
            let request = Internet::new(WinHttpOpenRequest(
                connection.0,
                w!("GET"),
                PCWSTR(path.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            ))
            .map_err(net)?;
            // Disallow HTTPS-to-HTTP redirects; use Windows' certificate validation unchanged.
            let policy = WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP;
            WinHttpSetOption(
                Some(request.0),
                WINHTTP_OPTION_REDIRECT_POLICY,
                Some(&policy.to_le_bytes()),
            )
            .map_err(net)?;
            WinHttpSendRequest(request.0, None, None, 0, 0, 0).map_err(net)?;
            WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(net)?;
            let mut status = 0u32;
            let mut len = 4;
            WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some((&mut status as *mut u32).cast()),
                &mut len,
                std::ptr::null_mut(),
            )
            .map_err(net)?;
            if status != 200 {
                return Err(Failure::new(
                    Kind::ServerError,
                    format!("Server returned HTTP {status}"),
                ));
            }
            let mut value = [0u16; 32];
            let mut length = 64;
            let total = WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_CONTENT_LENGTH,
                PCWSTR::null(),
                Some(value.as_mut_ptr().cast()),
                &mut length,
                std::ptr::null_mut(),
            )
            .ok()
            .and_then(|_| {
                String::from_utf16_lossy(
                    &value[..value.iter().position(|c| *c == 0).unwrap_or(value.len())],
                )
                .parse()
                .ok()
            });
            Ok(Self {
                request,
                _connection: connection,
                _session: session,
                total,
            })
        }
    }
}
impl Read for Http {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let mut n = 0;
        unsafe {
            WinHttpReadData(
                self.request.0,
                buffer.as_mut_ptr().cast(),
                buffer.len().min(u32::MAX as usize) as u32,
                &mut n,
            )
            .map_err(io::Error::other)?;
        }
        Ok(n as usize)
    }
}
/// Hydra Neo's folder name under the user's programs folder, and its shortcut.
pub const APP_NAME: &str = "Hydra Neo";
/// The executable inside the release zip's app folder.
pub const APP_EXE: &str = "Hydra Neo.exe";
/// Hydra Neo's entry in Windows' installed apps (per user).
pub const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\HydraNeo";
/// The publisher Installed apps shows: the company that signs the releases.
/// `assets/app.rc` carries the same name as this executable's company. (The
/// Electron app's setup registered "Los Broxas".)
pub const PUBLISHER: &str = "HYDRA SOFTWARE LTDA";
/// This installer, copied into the app folder, is what removes Hydra Neo.
/// Neo's updater replaces only the files its releases contain, so it stays.
pub const UNINSTALLER: &str = "Uninstall Hydra.exe";
/// How long an install or an uninstall waits for the other one to finish.
pub const LOCK_PATIENCE: Duration = Duration::from_secs(30);
/// How long to sleep between two tries for a lock someone else holds.
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(50);

/// Held while an install or an uninstall changes `Programs\Hydra Neo`, its
/// shortcuts and its installed-apps entry, so the two never interleave. It is
/// a file in the programs folder that only one process can have open at a
/// time; Windows deletes it when the holder closes it or dies.
#[derive(Debug)]
pub struct Lock {
    _file: std::fs::File,
}
impl Lock {
    /// Waits up to `patience` for the lock, or until `cancel` is set. A lock
    /// that is free is taken whatever `cancel` says: check it afterwards.
    pub fn acquire(programs: &Path, patience: Duration, cancel: &AtomicBool) -> io::Result<Lock> {
        use std::os::windows::fs::OpenOptionsExt;
        // GENERIC_WRITE | DELETE, and FILE_FLAG_DELETE_ON_CLOSE.
        const ACCESS: u32 = 0x4000_0000 | 0x0001_0000;
        const DELETE_ON_CLOSE: u32 = 0x0400_0000;
        let path = programs.join(format!("{APP_NAME}.lock"));
        let start = Instant::now();
        loop {
            let opened = std::fs::OpenOptions::new()
                .write(true)
                .access_mode(ACCESS)
                .create(true)
                .share_mode(0)
                .custom_flags(DELETE_ON_CLOSE)
                .open(&path);
            // Held by someone else: a sharing violation, or access denied
            // while Windows is still deleting the last holder's file.
            let busy = |e: &io::Error| {
                [ERROR_SHARING_VIOLATION, ERROR_ACCESS_DENIED]
                    .iter()
                    .any(|code| e.raw_os_error() == Some(code.0 as i32))
            };
            match opened {
                Ok(file) => return Ok(Lock { _file: file }),
                Err(e) if !busy(&e) => return Err(e),
                Err(_) if cancel.load(Ordering::Relaxed) => {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
                }
                Err(e) if start.elapsed() >= patience => return Err(e),
                Err(_) => std::thread::sleep(LOCK_RETRY_INTERVAL),
            }
        }
    }
}

/// The build to install, from hydra-api's release feed.
pub fn latest() -> std::result::Result<Package, Failure> {
    let response = Http::get(model::RELEASES_URL)?;
    let mut data = Vec::new();
    response
        .take(1024 * 1024 + 1)
        .read_to_end(&mut data)
        .map_err(|e| Failure::new(Kind::Unreachable, e))?;
    if data.len() > 1024 * 1024 {
        return Err(Failure::new(Kind::BadRelease, "Release feed too large"));
    }
    let key = model::base64(model::RELEASE_KEY).unwrap_or_default();
    model::release(&data, &key)
}
fn known_folder(id: &GUID) -> std::result::Result<PathBuf, String> {
    unsafe {
        let path = SHGetKnownFolderPath(id, KF_FLAG_CREATE, HANDLE::default()).map_err(err)?;
        let result = path.to_string().map(PathBuf::from).map_err(err);
        CoTaskMemFree(Some(path.0.cast()));
        result
    }
}
/// Hydra Neo's data folders that exist (hydra-db's `native_user_data`):
/// `hydra-neo`, and `hydralauncher-native`, which installs the betas started
/// keep. Neo imports the Electron app's `hydralauncher` folder, so that one
/// is left alone.
pub fn data_dirs() -> std::result::Result<Vec<PathBuf>, String> {
    let roaming = known_folder(&FOLDERID_RoamingAppData)?;
    Ok(["hydra-neo", "hydralauncher-native"]
        .iter()
        .map(|name| roaming.join(name))
        .filter(|dir| dir.is_dir())
        .collect())
}
/// `%LOCALAPPDATA%\Programs`: per-user installs, no administrator needed.
pub fn programs_dir() -> std::result::Result<PathBuf, String> {
    known_folder(&FOLDERID_UserProgramFiles)
}
/// Where Hydra Neo's shortcuts go: the desktop and the Start menu.
pub fn shortcut_dirs() -> Vec<PathBuf> {
    [FOLDERID_Desktop, FOLDERID_Programs]
        .iter()
        .filter_map(|id| known_folder(id).ok())
        .collect()
}
fn folder_size(dir: &Path) -> u64 {
    let mut total = 0;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            match entry.metadata() {
                Ok(m) if m.is_dir() => pending.push(entry.path()),
                Ok(m) => total += m.len(),
                Err(_) => {}
            }
        }
    }
    total
}
/// Lists Hydra Neo in Windows' installed apps under `key` (in HKCU), with
/// `uninstaller` copied into its folder to remove it.
pub fn register(app: &Path, uninstaller: &Path, key: &str) -> io::Result<()> {
    let dir = app
        .parent()
        .ok_or_else(|| io::Error::other("the app has no folder"))?;
    let target = dir.join(UNINSTALLER);
    std::fs::copy(uninstaller, &target)?;
    let quoted = format!("\"{}\"", target.display());
    let size_kb = (folder_size(dir) / 1024).min(u32::MAX as u64) as u32;
    let key = wide(key);
    unsafe {
        let mut handle = HKEY::default();
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut handle,
            None,
        )
        .ok()
        .map_err(io::Error::other)?;
        let text = |name: &str, value: &str| {
            let name = wide(name);
            let value: Vec<u8> = wide(value).iter().flat_map(|c| c.to_le_bytes()).collect();
            RegSetValueExW(handle, PCWSTR(name.as_ptr()), 0, REG_SZ, Some(&value)).ok()
        };
        let number = |name: &str, value: u32| {
            let name = wide(name);
            RegSetValueExW(
                handle,
                PCWSTR(name.as_ptr()),
                0,
                REG_DWORD,
                Some(&value.to_le_bytes()),
            )
            .ok()
        };
        let result = (|| -> Result<()> {
            text("DisplayName", APP_NAME)?;
            text("DisplayIcon", &app.display().to_string())?;
            text("Publisher", PUBLISHER)?;
            text("InstallLocation", &dir.display().to_string())?;
            text("URLInfoAbout", "https://hydralauncher.gg")?;
            text("UninstallString", &format!("{quoted} --uninstall"))?;
            text(
                "QuietUninstallString",
                &format!("{quoted} --uninstall --quiet"),
            )?;
            number("EstimatedSize", size_kb)?;
            number("NoModify", 1)?;
            number("NoRepair", 1)
        })();
        let _ = RegCloseKey(handle);
        result.map_err(io::Error::other)
    }
}
/// Sets a yes/no value in an installed-apps entry that exists.
pub fn set_flag(key: &str, name: &str) -> io::Result<()> {
    let (key, name) = (wide(key), wide(name));
    unsafe {
        let mut handle = HKEY::default();
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut handle,
        )
        .ok()
        .map_err(io::Error::other)?;
        let result = RegSetValueExW(
            handle,
            PCWSTR(name.as_ptr()),
            0,
            REG_DWORD,
            Some(&1u32.to_le_bytes()),
        );
        let _ = RegCloseKey(handle);
        result.ok().map_err(io::Error::other)
    }
}
/// Whether an installed-apps entry has a value `set_flag` set.
pub fn flag(key: &str, name: &str) -> bool {
    let (key, name) = (wide(key), wide(name));
    let mut value = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
        .is_ok()
            && value == 1
    }
}
/// Finds a file another process holds open without delete sharing, which is
/// what stops the shell from recycling a folder while Hydra is running.
pub fn locked_file(dir: &Path) -> Option<PathBuf> {
    use std::os::windows::fs::OpenOptionsExt;
    const DELETE: u32 = 0x0001_0000;
    const SHARE_ALL: u32 = 7;
    let mut pending = vec![dir.to_path_buf()];
    let mut budget = 20_000;
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            budget -= 1;
            if budget == 0 {
                return None;
            }
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let probe = std::fs::OpenOptions::new()
                .access_mode(DELETE)
                .share_mode(SHARE_ALL)
                .open(&path);
            if probe
                .err()
                .is_some_and(|e| matches!(e.raw_os_error(), Some(32) | Some(33)))
            {
                return Some(path);
            }
        }
    }
    None
}
pub fn recycle(path: &Path) -> std::result::Result<(), Failure> {
    if !path.is_dir() {
        return Ok(());
    }
    fn err(e: impl std::fmt::Display) -> Failure {
        Failure::new(Kind::CleanupFailed, e)
    }
    unsafe {
        let op: IFileOperation =
            CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER).map_err(err)?;
        op.SetOperationFlags(
            FOF_ALLOWUNDO
                | FOF_NOCONFIRMATION
                | FOF_NOERRORUI
                | FOF_SILENT
                | FILEOPERATION_FLAGS(FOFX_RECYCLEONDELETE.0),
        )
        .map_err(err)?;
        let name = wide(&path.to_string_lossy());
        let item: IShellItem =
            SHCreateItemFromParsingName(PCWSTR(name.as_ptr()), None).map_err(err)?;
        op.DeleteItem(&item, None).map_err(err)?;
        op.PerformOperations().map_err(err)?;
        // With confirmations and error UI suppressed, an abort is never the
        // user's choice: some item could not be moved, usually because Hydra
        // still holds it open. Nothing is deleted in that case.
        if op.GetAnyOperationsAborted().map_err(err)?.as_bool() {
            return Err(match locked_file(path) {
                Some(file) => Failure::new(
                    Kind::HydraRunning,
                    format!("In use by another process: {}", file.display()),
                ),
                None => err("The shell cancelled the cleanup"),
            });
        }
        Ok(())
    }
}
/// Starts `path` from its own folder.
pub fn launch(path: &Path) -> std::result::Result<(), Failure> {
    let folder = wide(&path.parent().unwrap_or(path).to_string_lossy());
    let path = wide(&path.to_string_lossy());
    unsafe {
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI,
            lpVerb: w!("open"),
            lpFile: PCWSTR(path.as_ptr()),
            lpDirectory: PCWSTR(folder.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        ShellExecuteExW(&mut info)
            .map_err(|e| Failure::new(Kind::LaunchFailed, format!("Failed to open Hydra: {e}")))?;
        if !info.hProcess.is_invalid() {
            hand_over_foreground(info.hProcess);
            let _ = CloseHandle(info.hProcess);
        }
        Ok(())
    }
}
/// Lets the started app take the foreground, and waits until it has (or the
/// user switched away, or 15 seconds passed). The installer closes once this
/// returns. If it closed while Hydra is still starting, Windows would give the
/// foreground to whatever window was behind the installer, and Hydra, then no
/// longer started by the foreground process, would open underneath it.
unsafe fn hand_over_foreground(process: HANDLE) {
    let _ = AllowSetForegroundWindow(GetProcessId(process));
    let ours = GetCurrentProcessId();
    let start = Instant::now();
    let mut limit = Duration::from_secs(15);
    while start.elapsed() < limit {
        let foreground = GetForegroundWindow();
        let mut owner = 0;
        // No foreground window at all is the instant between two of them.
        if !foreground.is_invalid() {
            GetWindowThreadProcessId(foreground, Some(&mut owner));
            if owner != ours {
                return;
            }
        }
        // The handle is the sleep. Once the process is gone it either handed
        // over to a Hydra that was already running, which comes forward now,
        // or it failed: either way a few seconds are enough.
        if WaitForSingleObject(process, 50) == WAIT_OBJECT_0 {
            limit = limit.min(start.elapsed() + Duration::from_secs(3));
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}
/// SHA-512 through Windows CNG.
pub struct Sha512(BCRYPT_HASH_HANDLE);
impl Sha512 {
    pub fn new() -> io::Result<Self> {
        let mut hash = BCRYPT_HASH_HANDLE::default();
        unsafe { BCryptCreateHash(BCRYPT_SHA512_ALG_HANDLE, &mut hash, None, None, 0) }
            .ok()
            .map_err(io::Error::other)?;
        Ok(Self(hash))
    }
    pub fn update(&mut self, bytes: &[u8]) -> io::Result<()> {
        unsafe { BCryptHashData(self.0, bytes, 0) }
            .ok()
            .map_err(io::Error::other)
    }
    pub fn finish(self) -> io::Result<[u8; 64]> {
        let mut digest = [0; 64];
        unsafe { BCryptFinishHash(self.0, &mut digest, 0) }
            .ok()
            .map_err(io::Error::other)?;
        Ok(digest)
    }
}
impl Drop for Sha512 {
    fn drop(&mut self) {
        unsafe {
            let _ = BCryptDestroyHash(self.0);
        }
    }
}
/// A writer that hashes what it writes.
struct Hashing<W> {
    inner: W,
    hash: Sha512,
}
impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(bytes)?;
        self.hash.update(&bytes[..n])?;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// A verified download kept after an install that failed later on (Hydra was
/// open, the disk filled up), so trying again does not download it again.
pub struct Kept {
    /// The temporary folder that holds the zip, removed with it.
    dir: PathBuf,
    zip: PathBuf,
    sha512: Vec<u8>,
}
impl Kept {
    pub fn discard(self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
/// The download kept between attempts of one installer run, if any.
pub type Cache = Arc<Mutex<Option<Kept>>>;

fn file_sha512(path: &Path) -> io::Result<[u8; 64]> {
    let mut file = std::fs::File::open(path)?;
    let mut hash = Sha512::new()?;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            return hash.finish();
        }
        hash.update(&buffer[..n])?;
    }
}
/// Takes the kept download out of `cache` when it is the file the release
/// lists: the same SHA-512, checked again on disk. Anything else is deleted.
fn take_kept(cache: &Cache, sha512: &[u8]) -> Option<Kept> {
    let kept = cache.lock().unwrap_or_else(|e| e.into_inner()).take()?;
    let intact =
        kept.sha512 == sha512 && file_sha512(&kept.zip).is_ok_and(|digest| digest[..] == *sha512);
    if intact {
        Some(kept)
    } else {
        kept.discard();
        None
    }
}

/// Downloads, verifies and installs Hydra Neo on a worker thread, reporting
/// progress and ending with `Installed` or `Error`. A download that was
/// verified stays in `cache` when a later step fails.
pub fn install(tx: Sender<Event>, cleanup: bool, cancel: Arc<AtomicBool>, cache: Cache) {
    std::thread::spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        log::open();
        log::info("Installing");
        let start = Instant::now();
        // What earlier runs left behind. Not before Install is clicked:
        // starting the installer changes nothing on disk.
        sweep();
        let result = (|| -> std::result::Result<PathBuf, Failure> {
            let check_cancel = || {
                if cancel.load(Ordering::Relaxed) {
                    Err(Failure::new(Kind::Cancelled, "Installation cancelled"))
                } else {
                    Ok(())
                }
            };
            check_cancel()?;
            if cleanup {
                for dir in data_dirs().map_err(|e| Failure::new(Kind::CleanupFailed, e))? {
                    recycle(&dir)?;
                    log::info(format_args!("Moved {} to the Recycle Bin", dir.display()));
                }
            }
            check_cancel()?;
            let package = latest()?;
            log::info(format_args!(
                "The release is {}, {}",
                package.version, package.url
            ));
            check_cancel()?;
            // With a download at hand the interface is already on "Installing";
            // the first progress of a new download moves it back.
            let kept = match take_kept(&cache, &package.sha512) {
                Some(kept) => {
                    log::info("Using the download of the last attempt");
                    kept
                }
                None => download(&package, &tx, &cancel)?,
            };
            let result = (|| {
                check_cancel()?;
                let mut last = Instant::now() - Duration::from_secs(1);
                let programs = programs_dir().map_err(|e| Failure::new(Kind::FileError, e))?;
                // The lock is held until the shortcuts and the installed-apps
                // entry are written, so an uninstall can't run in between.
                let (app, _lock) = deploy(&kept.zip, &programs, &cancel, |done, total| {
                    if last.elapsed() >= Duration::from_millis(100) || done == total {
                        let _ = tx.send(Event::Unpacking(done, total));
                        last = Instant::now();
                    }
                })?;
                // Installed either way: shortcuts and the installed-apps entry
                // are not worth failing over.
                for folder in shortcut_dirs() {
                    if let Err(e) = shortcut(&app, &folder.join(format!("{APP_NAME}.lnk"))) {
                        log::warn(format_args!(
                            "The shortcut in {} failed: {e}",
                            folder.display()
                        ));
                    }
                }
                let registered = std::env::current_exe()
                    .and_then(|uninstaller| register(&app, &uninstaller, UNINSTALL_KEY));
                if let Err(e) = registered {
                    log::warn(format_args!("The installed-apps entry failed: {e}"));
                }
                Ok(app)
            })();
            // The zip is good for another try unless the release itself is
            // the problem, or the window is closing.
            let again = result.as_ref().is_err_and(|e: &Failure| {
                !matches!(
                    e.kind,
                    Kind::BadRelease | Kind::VerifyFailed | Kind::Cancelled
                )
            });
            if again && !cancel.load(Ordering::Relaxed) {
                *cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(kept);
            } else {
                kept.discard();
            }
            result
        })();
        let seconds = start.elapsed().as_secs_f32();
        let event = match result {
            Ok(app) => {
                log::info(format_args!(
                    "Installed {} in {seconds:.1} s",
                    app.display()
                ));
                Event::Installed(app)
            }
            // A failure raised while the window is closing is just the cancellation.
            Err(e) if cancel.load(Ordering::Relaxed) => {
                log::info(format_args!("Cancelled after {seconds:.1} s: {}", e.raw));
                Event::Error(Failure::new(Kind::Cancelled, e.raw))
            }
            Err(e) => {
                log::error(format_args!("The install failed after {seconds:.1} s: {e}"));
                Event::Error(e)
            }
        };
        let _ = tx.send(event);
        unsafe {
            CoUninitialize();
        }
    });
}
/// Downloads `package` into a new temporary folder and verifies it. Nothing
/// is left behind when it fails.
fn download(
    package: &Package,
    tx: &Sender<Event>,
    cancel: &Arc<AtomicBool>,
) -> std::result::Result<Kept, Failure> {
    let response = Http::get(&package.url)?;
    if let (Some(expected), Some(served)) = (package.size, response.total) {
        if expected != served {
            return Err(Failure::new(
                Kind::VerifyFailed,
                format!("Server sent {served} bytes, the release lists {expected}"),
            ));
        }
    }
    let total = package.size.or(response.total);
    let dir = temporary_dir("download").map_err(|e| Failure::new(model::disk_kind(&e), e))?;
    struct CancelRead {
        inner: Http,
        cancel: Arc<AtomicBool>,
    }
    impl Read for CancelRead {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            if self.cancel.load(Ordering::Relaxed) {
                Err(io::Error::other("Download cancelled"))
            } else {
                self.inner.read(b)
            }
        }
    }
    let start = Instant::now();
    let mut last = start - Duration::from_secs(1);
    let mut received = 0;
    let fetched = fetch(
        &dir,
        CancelRead {
            inner: response,
            cancel: cancel.clone(),
        },
        total,
        &package.sha512,
        cancel,
        |n| {
            received = n;
            if last.elapsed() >= Duration::from_millis(100) {
                let _ = tx.send(Event::Progress(n, total));
                last = Instant::now();
            }
        },
    );
    log::info(format_args!(
        "{} {received} of {} bytes in {:.1} s",
        if fetched.is_ok() {
            "Downloaded and verified"
        } else {
            "The download failed after"
        },
        total.map_or("unknown".into(), |n| n.to_string()),
        start.elapsed().as_secs_f32()
    ));
    match fetched {
        Ok(zip) => {
            let _ = tx.send(Event::Progress(total.unwrap_or(0), total));
            Ok(Kept {
                dir,
                zip,
                sha512: package.sha512.clone(),
            })
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            Err(e)
        }
    }
}
/// Opens the installed Hydra Neo off the UI thread.
pub fn open(tx: Sender<Event>, app: PathBuf) {
    std::thread::spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let _ = tx.send(match launch(&app) {
            Ok(()) => {
                log::info("Opened Hydra Neo");
                Event::Finished
            }
            Err(e) => {
                log::error(format_args!("Opening Hydra Neo failed: {e}"));
                Event::Error(e)
            }
        });
        unsafe {
            CoUninitialize();
        }
    });
}
/// Saves the download in `dir` and checks its size and SHA-512. Only a
/// complete, matching file is kept; it is returned.
fn fetch(
    dir: &Path,
    reader: impl Read,
    total: Option<u64>,
    sha512: &[u8],
    cancel: &AtomicBool,
    progress: impl FnMut(u64),
) -> std::result::Result<PathBuf, Failure> {
    let partial = dir.join("Hydra.zip.part");
    let complete = dir.join("Hydra.zip");
    let disk = |e: io::Error| Failure::new(model::disk_kind(&e), e);
    let result = (|| -> std::result::Result<PathBuf, Failure> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&partial)
            .map_err(disk)?;
        let mut writer = Hashing {
            inner: file,
            hash: Sha512::new().map_err(|e| Failure::new(Kind::Unknown, e))?,
        };
        model::copy_download(reader, &mut writer, total, progress)
            .map_err(|e| Failure::new(e.kind(), e))?;
        writer.inner.sync_all().map_err(disk)?;
        let Hashing { inner, hash } = writer;
        drop(inner);
        let digest = hash.finish().map_err(|e| Failure::new(Kind::Unknown, e))?;
        if digest[..] != *sha512 {
            return Err(Failure::new(
                Kind::VerifyFailed,
                "The download's SHA-512 does not match the release",
            ));
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(Failure::new(Kind::Cancelled, "Download cancelled"));
        }
        std::fs::rename(&partial, &complete).map_err(disk)?;
        Ok(complete.clone())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
        let _ = std::fs::remove_file(&complete);
    }
    result
}
/// The folder in `dir` holding `Hydra Neo.exe`: `dir` itself, or its only
/// subfolder (the zip holds the `Hydra Neo` folder).
fn app_root(dir: &Path) -> Option<PathBuf> {
    if dir.join(APP_EXE).is_file() {
        return Some(dir.to_path_buf());
    }
    let entries: Vec<_> = std::fs::read_dir(dir).ok()?.flatten().collect();
    match entries.as_slice() {
        [only] if only.path().join(APP_EXE).is_file() => Some(only.path()),
        _ => None,
    }
}
/// Unpacks the verified zip beside `programs\Hydra Neo`, then swaps it in.
/// A previous install is replaced only once the new one is complete; if the
/// swap fails (Hydra is open), the previous install is put back. Returns the
/// installed executable and the lock the swap was made under, for the caller
/// to hold while it finishes the install.
fn deploy(
    zip: &Path,
    programs: &Path,
    cancel: &AtomicBool,
    progress: impl FnMut(u64, u64),
) -> std::result::Result<(PathBuf, Lock), Failure> {
    let disk = |e: io::Error| Failure::new(model::disk_kind(&e), e);
    std::fs::create_dir_all(programs).map_err(disk)?;
    let id = unsafe { CoCreateGuid().map_err(|e| Failure::new(Kind::Unknown, e))? };
    let staging = programs.join(format!("{APP_NAME}.partial-{id:?}"));
    let target = programs.join(APP_NAME);
    let result = (|| {
        unzip::extract(zip, &staging, cancel, progress).map_err(|e| match e.kind() {
            io::ErrorKind::Interrupted => Failure::new(Kind::Cancelled, e),
            io::ErrorKind::InvalidData => Failure::new(Kind::BadRelease, e),
            _ => disk(e),
        })?;
        log::info("Unpacked");
        let root = app_root(&staging).ok_or_else(|| {
            Failure::new(Kind::BadRelease, format!("The release has no {APP_EXE}"))
        })?;
        let lock = Lock::acquire(programs, LOCK_PATIENCE, cancel).map_err(|e| match e.kind() {
            io::ErrorKind::Interrupted => Failure::new(Kind::Cancelled, e),
            _ => Failure::new(
                Kind::InstallFailed,
                format!("Another install or uninstall is still running: {e}"),
            ),
        })?;
        // Checked with the lock in hand: the window may have closed while
        // unpacking or while waiting, and nothing is replaced after that.
        if cancel.load(Ordering::Relaxed) {
            return Err(Failure::new(Kind::Cancelled, "Installation cancelled"));
        }
        let previous = programs.join(format!("{APP_NAME}{BACKUP}{id:?}"));
        let replacing = target.exists();
        let in_use =
            |e: io::Error| Failure::new(Kind::InstallFailed, format!("{}: {e}", target.display()));
        if replacing {
            std::fs::rename(&target, &previous).map_err(in_use)?;
        }
        if let Err(e) = std::fs::rename(&root, &target) {
            if replacing {
                if let Err(e) = std::fs::rename(&previous, &target) {
                    log::error(format_args!(
                        "The previous install stays in {}: {e}",
                        previous.display()
                    ));
                }
            }
            return Err(in_use(e));
        }
        if replacing {
            log::info("Replaced the previous install");
            if let Err(e) = std::fs::remove_dir_all(&previous) {
                log::warn(format_args!("Deleting {} failed: {e}", previous.display()));
            }
        }
        Ok((target.join(APP_EXE), lock))
    })();
    let _ = std::fs::remove_dir_all(&staging);
    result
}
/// Saves a shortcut to `app` at `link`.
pub fn shortcut(app: &Path, link: &Path) -> Result<()> {
    let folder = wide(&app.parent().unwrap_or(app).to_string_lossy());
    let target = wide(&app.to_string_lossy());
    let link = wide(&link.to_string_lossy());
    unsafe {
        let shell: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        shell.SetPath(PCWSTR(target.as_ptr()))?;
        shell.SetWorkingDirectory(PCWSTR(folder.as_ptr()))?;
        shell.SetIconLocation(PCWSTR(target.as_ptr()), 0)?;
        shell.SetDescription(PCWSTR(wide(APP_NAME).as_ptr()))?;
        shell
            .cast::<IPersistFile>()?
            .Save(PCWSTR(link.as_ptr()), true)
    }
}
/// Folder name prefixes this installer leaves in Temp: downloads a crash or a
/// closed window left behind, uninstallers that moved there (which can't
/// delete themselves), and the old design's font folder.
const TEMP_LEFTOVERS: [&str; 3] = [
    "HydraInstaller-download-",
    "HydraInstaller-uninstall-",
    "HydraInstaller-assets-",
];
/// Folder name prefixes an interrupted install or uninstall leaves beside
/// `Programs\Hydra Neo`.
const PROGRAM_LEFTOVERS: [&str; 3] = [".partial-", BACKUP, ".removing-"];
/// The previous install, moved aside while the new one is swapped in.
pub const BACKUP: &str = ".old-";

/// Puts back the install an interrupted swap moved aside. A swap that
/// stopped between its two renames (a crash, the power) leaves no
/// `Programs\Hydra Neo`, only its `.old-*` copy: the newest complete one
/// becomes the app again. Call it under the [`Lock`].
fn recover(programs: &Path) {
    let target = programs.join(APP_NAME);
    if target.exists() {
        return;
    }
    let prefix = format!("{APP_NAME}{BACKUP}");
    let backup = std::fs::read_dir(programs)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .filter(|e| e.path().join(APP_EXE).is_file())
        .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok());
    if let Some(backup) = backup {
        let from = backup.path();
        match std::fs::rename(&from, &target) {
            Ok(()) => log::info(format_args!(
                "Put back {}, which an interrupted install moved aside",
                from.display()
            )),
            Err(e) => log::error(format_args!("Putting back {} failed: {e}", from.display())),
        }
    }
}

/// Deletes what earlier runs left behind, in Temp and in the programs folder.
pub fn sweep() {
    let programs = programs_dir().ok();
    sweep_in(
        &std::env::temp_dir(),
        programs.as_deref(),
        Duration::from_secs(24 * 60 * 60),
    );
}
/// The sweep, for any folders. Folders of a run that may still be going
/// (younger than `min_age`) are kept; an uninstaller that is still running
/// can't be deleted, so it stays too. The programs folder is left alone while
/// an install or an uninstall holds its [`Lock`]; otherwise an interrupted
/// swap is undone before its leftovers go.
fn sweep_in(temp: &Path, programs: Option<&Path>, min_age: Duration) {
    let old = |path: &Path| {
        std::fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= min_age)
    };
    let mut doomed = Vec::new();
    for entry in std::fs::read_dir(temp).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        // Uninstallers go at once; downloads once surely abandoned.
        let ours = TEMP_LEFTOVERS.iter().any(|p| name.starts_with(p));
        let ready = name.starts_with("HydraInstaller-uninstall-") || old(&path);
        if ours && ready {
            doomed.push(path);
        }
    }
    let lock =
        programs.and_then(|dir| Lock::acquire(dir, Duration::ZERO, &AtomicBool::new(false)).ok());
    if let (Some(programs), Some(_)) = (programs, &lock) {
        recover(programs);
        for entry in std::fs::read_dir(programs).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let ours = name
                .strip_prefix(APP_NAME)
                .is_some_and(|rest| PROGRAM_LEFTOVERS.iter().any(|p| rest.starts_with(p)));
            if ours && old(&path) {
                doomed.push(path);
            }
        }
    }
    for path in doomed {
        if entry_is_dir(&path) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}
fn entry_is_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}
pub fn temporary_dir(label: &str) -> io::Result<PathBuf> {
    let id = unsafe { CoCreateGuid().map_err(io::Error::other)? };
    let path = std::env::temp_dir().join(format!("HydraInstaller-{label}-{id:?}"));
    std::fs::create_dir(&path)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sha512(bytes: &[u8]) -> [u8; 64] {
        let mut hash = Sha512::new().unwrap();
        hash.update(bytes).unwrap();
        hash.finish().unwrap()
    }
    #[test]
    fn hashes_with_cng() {
        // FIPS 180-2's "abc" vector.
        assert_eq!(
            sha512(b"abc")[..8],
            [0xdd, 0xaf, 0x35, 0xa1, 0x93, 0x61, 0x7a, 0xba]
        );
    }
    #[test]
    fn keeps_only_complete_verified_downloads() {
        let dir = temporary_dir("test").unwrap();
        let cancel = AtomicBool::new(false);
        let good = sha512(b"fixture");
        let zip = fetch(&dir, &b"fixture"[..], Some(7), &good, &cancel, |_| {}).unwrap();
        assert_eq!(std::fs::read(&zip).unwrap(), b"fixture");
        assert!(!dir.join("Hydra.zip.part").exists());
        std::fs::remove_file(zip).unwrap();
        // Short, long, empty or tampered downloads leave nothing behind.
        for (data, total) in [
            (&b"fixture"[..], Some(8)),
            (&b"fixture"[..], Some(0)),
            (&b""[..], None),
        ] {
            assert!(fetch(&dir, data, total, &good, &cancel, |_| {}).is_err());
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        }
        let tampered = fetch(&dir, &b"fixturf"[..], Some(7), &good, &cancel, |_| {}).unwrap_err();
        assert_eq!(tampered.kind, Kind::VerifyFailed);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        cancel.store(true, Ordering::Relaxed);
        let cancelled = fetch(&dir, &b"fixture"[..], None, &good, &cancel, |_| {}).unwrap_err();
        assert_eq!(cancelled.kind, Kind::Cancelled);
        std::fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn reuses_only_an_intact_download_of_the_same_release() {
        let keep = |contents: &[u8], sha512: &[u8]| {
            let dir = temporary_dir("kept-test").unwrap();
            let zip = dir.join("Hydra.zip");
            std::fs::write(&zip, contents).unwrap();
            let cache: Cache = Arc::new(Mutex::new(Some(Kept {
                dir: dir.clone(),
                zip,
                sha512: sha512.to_vec(),
            })));
            (cache, dir)
        };
        let good = sha512(b"fixture");
        // The same release, the file as it was verified: used again.
        let (cache, dir) = keep(b"fixture", &good);
        let kept = take_kept(&cache, &good).unwrap();
        assert_eq!(std::fs::read(&kept.zip).unwrap(), b"fixture");
        assert!(cache.lock().unwrap().is_none());
        kept.discard();
        assert!(!dir.exists());
        // A newer release, or a file changed since: deleted, downloaded again.
        let (cache, dir) = keep(b"fixture", &good);
        assert!(take_kept(&cache, &sha512(b"newer release")).is_none());
        assert!(!dir.exists());
        let (cache, dir) = keep(b"fixturf", &good);
        assert!(take_kept(&cache, &good).is_none());
        assert!(!dir.exists());
        assert!(take_kept(&Cache::default(), &good).is_none());
    }
    /// A zip of the app folder with its executable holding `contents`, stored.
    fn package(contents: &[u8]) -> Vec<u8> {
        let name = format!("{APP_NAME}\\{APP_EXE}").into_bytes();
        let mut out = Vec::new();
        out.extend(0x0403_4b50u32.to_le_bytes());
        out.extend([20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        out.extend((contents.len() as u32).to_le_bytes());
        out.extend((contents.len() as u32).to_le_bytes());
        out.extend((name.len() as u16).to_le_bytes());
        out.extend([0, 0]);
        out.extend(&name);
        out.extend(contents);
        let directory = out.len() as u32;
        out.extend(0x0201_4b50u32.to_le_bytes());
        out.extend([20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        out.extend((contents.len() as u32).to_le_bytes());
        out.extend((contents.len() as u32).to_le_bytes());
        out.extend((name.len() as u16).to_le_bytes());
        out.extend([0; 12]);
        out.extend(0u32.to_le_bytes());
        out.extend(&name);
        let size = out.len() as u32 - directory;
        out.extend(0x0605_4b50u32.to_le_bytes());
        out.extend([0, 0, 0, 0, 1, 0, 1, 0]);
        out.extend(size.to_le_bytes());
        out.extend(directory.to_le_bytes());
        out.extend([0, 0]);
        out
    }
    #[test]
    fn installs_and_replaces_the_app_folder() {
        let dir = temporary_dir("deploy").unwrap();
        let programs = dir.join("Programs");
        let cancel = AtomicBool::new(false);
        std::fs::write(dir.join("v1.zip"), package(b"v1")).unwrap();
        std::fs::write(dir.join("v2.zip"), package(b"v2")).unwrap();
        let deployed = deploy(&dir.join("v1.zip"), &programs, &cancel, |_, _| {});
        let app = deployed.unwrap().0;
        assert_eq!(app, programs.join(APP_NAME).join(APP_EXE));
        assert_eq!(std::fs::read(&app).unwrap(), b"v1");
        std::fs::write(programs.join(APP_NAME).join("stale.dll"), b"old").unwrap();
        // While the app holds a file open, the old install stays as it was.
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&app)
                .unwrap();
            let failure = deploy(&dir.join("v2.zip"), &programs, &cancel, |_, _| {}).unwrap_err();
            assert_eq!(failure.kind, Kind::InstallFailed);
            assert_eq!(std::fs::read(&app).unwrap(), b"v1");
        }
        // While an uninstall (or another install) holds the lock, it waits,
        // and a closing window ends the wait.
        {
            let _held = Lock::acquire(&programs, Duration::ZERO, &cancel).unwrap();
            let closing = AtomicBool::new(true);
            let failure = deploy(&dir.join("v2.zip"), &programs, &closing, |_, _| {});
            assert_eq!(failure.err().map(|e| e.kind), Some(Kind::Cancelled));
            assert_eq!(std::fs::read(&app).unwrap(), b"v1");
        }
        assert_eq!(std::fs::read_dir(&programs).unwrap().count(), 1);
        let (_, lock) = deploy(&dir.join("v2.zip"), &programs, &cancel, |_, _| {}).unwrap();
        assert_eq!(std::fs::read(&app).unwrap(), b"v2");
        assert!(!programs.join(APP_NAME).join("stale.dll").exists());
        // The caller still holds the lock, for the shortcuts and the entry.
        assert!(Lock::acquire(&programs, Duration::ZERO, &cancel).is_err());
        drop(lock);
        // Nothing but the app folder is left in Programs.
        assert_eq!(std::fs::read_dir(&programs).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn restores_an_install_an_interrupted_swap_moved_aside() {
        let root = temporary_dir("recover-test").unwrap();
        let (temp, programs) = (root.join("Temp"), root.join("Programs"));
        let app = programs.join(APP_NAME);
        let backup = programs.join(format!("{APP_NAME}{BACKUP}{{A}}"));
        let emptied = programs.join(format!("{APP_NAME}{BACKUP}{{B}}"));
        let staging = programs.join(format!("{APP_NAME}.partial-{{A}}"));
        std::fs::create_dir_all(&temp).unwrap();
        for dir in [&backup, &emptied, &staging] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(backup.join(APP_EXE), b"v1").unwrap();
        let never = AtomicBool::new(false);
        // Not while an install or an uninstall is at work there.
        {
            let _held = Lock::acquire(&programs, Duration::ZERO, &never).unwrap();
            sweep_in(&temp, Some(&programs), Duration::ZERO);
            assert!(backup.exists() && emptied.exists() && staging.exists());
            assert!(!app.exists());
        }
        // The complete copy is the app again; the other leftovers go.
        sweep_in(&temp, Some(&programs), Duration::ZERO);
        assert_eq!(std::fs::read(app.join(APP_EXE)).unwrap(), b"v1");
        assert_eq!(std::fs::read_dir(&programs).unwrap().count(), 1);
        // With the app in place, a copy is only a leftover.
        std::fs::create_dir_all(&backup).unwrap();
        std::fs::write(backup.join(APP_EXE), b"v0").unwrap();
        sweep_in(&temp, Some(&programs), Duration::ZERO);
        assert_eq!(std::fs::read(app.join(APP_EXE)).unwrap(), b"v1");
        assert_eq!(std::fs::read_dir(&programs).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn writes_shortcuts() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let dir = temporary_dir("shortcut").unwrap();
        std::fs::write(dir.join(APP_EXE), b"MZ").unwrap();
        let link = dir.join(format!("{APP_NAME}.lnk"));
        shortcut(&dir.join(APP_EXE), &link).unwrap();
        assert!(std::fs::metadata(&link).unwrap().len() > 0);
        std::fs::remove_dir_all(dir).unwrap();
        unsafe {
            CoUninitialize();
        }
    }
    #[test]
    fn sweeps_only_abandoned_leftovers() {
        let root = temporary_dir("sweep-test").unwrap();
        let (temp, programs) = (root.join("Temp"), root.join("Programs"));
        let dirs = [
            temp.join("HydraInstaller-uninstall-{A}"),
            temp.join("HydraInstaller-download-{B}"),
            temp.join("HydraInstaller-assets-{C}"),
            temp.join("Other-app-{D}"),
            programs.join(APP_NAME),
            programs.join(format!("{APP_NAME}.partial-{{E}}")),
            programs.join(format!("{APP_NAME}.removing-{{F}}")),
            programs.join("Other App.partial-{G}"),
        ];
        for dir in &dirs {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("file"), b"x").unwrap();
        }
        // A day's grace: only uninstallers go.
        sweep_in(&temp, Some(&programs), Duration::from_secs(86_400));
        let exists: Vec<bool> = dirs.iter().map(|d| d.exists()).collect();
        assert_eq!(exists, [false, true, true, true, true, true, true, true]);
        // Once abandoned, downloads and interrupted installs go as well.
        sweep_in(&temp, Some(&programs), Duration::ZERO);
        let exists: Vec<bool> = dirs.iter().map(|d| d.exists()).collect();
        assert_eq!(
            exists,
            [false, false, false, true, true, false, false, true]
        );
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn rejects_non_https() {
        let kind = Http::get("http://example.com/test").err().map(|e| e.kind);
        assert_eq!(kind, Some(Kind::BadRelease));
    }
    #[test]
    fn classifies_winhttp_codes() {
        let win32 = |n: u32| Error::from_hresult(HRESULT((0x8007_0000 | n) as i32));
        assert_eq!(net(win32(12007)).kind, Kind::Offline);
        assert_eq!(net(win32(12029)).kind, Kind::Offline);
        assert_eq!(net(win32(12002)).kind, Kind::Unreachable);
        assert_eq!(net(win32(12175)).kind, Kind::Unreachable);
        assert_eq!(net(Error::from_hresult(E_FAIL)).kind, Kind::Unreachable);
    }
    #[test]
    fn detects_files_held_open() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = temporary_dir("locked").unwrap();
        std::fs::create_dir(dir.join("nested")).unwrap();
        std::fs::write(dir.join("free.txt"), b"x").unwrap();
        std::fs::write(dir.join("nested/held.txt"), b"y").unwrap();
        assert_eq!(locked_file(&dir), None);
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(dir.join("nested/held.txt"))
            .unwrap();
        assert_eq!(locked_file(&dir), Some(dir.join("nested/held.txt")));
        drop(held);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    #[ignore = "requires network"]
    fn live_release_lookup() {
        let package = latest().unwrap();
        assert!(package.url.starts_with("https://"));
        assert_eq!(package.sha512.len(), 64);
    }
    #[test]
    #[ignore = "downloads Hydra Neo (about 100 MB) into a temporary folder"]
    fn live_install_into_temporary_folder() {
        let package = latest().unwrap();
        let response = Http::get(&package.url).unwrap();
        let dir = temporary_dir("live-install").unwrap();
        let cancel = AtomicBool::new(false);
        let zip = fetch(
            &dir,
            response,
            package.size,
            &package.sha512,
            &cancel,
            |_| {},
        )
        .unwrap();
        let deployed = deploy(&zip, &dir.join("Programs"), &cancel, |_, _| {});
        assert!(deployed.unwrap().0.is_file());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    #[ignore = "uses the Windows shell with disposable fixtures"]
    fn shell_fixtures() {
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
        }
        let dir = temporary_dir("recycle-test").unwrap();
        std::fs::write(dir.join("disposable.txt"), b"test fixture").unwrap();
        {
            use std::os::windows::fs::OpenOptionsExt;
            let held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(dir.join("disposable.txt"))
                .unwrap();
            assert_eq!(recycle(&dir).unwrap_err().kind, Kind::HydraRunning);
            assert!(dir.join("disposable.txt").exists());
            drop(held);
        }
        recycle(&dir).unwrap();
        assert!(!dir.exists());
        let fixture = std::env::var_os("HYDRA_LAUNCH_FIXTURE")
            .expect("Set HYDRA_LAUNCH_FIXTURE to the compiled harmless fixture");
        launch(Path::new(&fixture)).unwrap();
        assert!(launch(&std::env::temp_dir().join("hydra-nonexistent-fixture.exe")).is_err());
        unsafe {
            CoUninitialize();
        }
    }
}
