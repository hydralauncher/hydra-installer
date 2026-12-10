use serde::Deserialize;
use std::{
    fmt,
    io::{self, Read, Write},
    path::PathBuf,
};

/// hydra-api's Hydra Neo release feed: the signed manifests of the newest
/// stable release and the newest prerelease.
pub const RELEASES_URL: &str = "https://hydra-api-us-east-1.losbroxas.org/neo/releases";
/// The public half of the key hydra-neo's release workflow signs manifests
/// with (raw Ed25519, base64): hydra-neo's `HYDRA_UPDATE_PUBLIC_KEY`, which
/// Neo itself checks updates with.
pub const RELEASE_KEY: &str = "wD/ZM613wk43v9bzUguQbOqbDxbVpjzWDf+oI7XQE4Q=";

#[derive(Deserialize)]
struct Envelope {
    #[serde(default)]
    stable: Option<Signed>,
    #[serde(default)]
    beta: Option<Signed>,
}
#[derive(Deserialize)]
struct Signed {
    manifest: String,
    signature: String,
}
/// What the installer reads of a release manifest (hydra-neo's
/// `tools/release/manifest.py`, schema 1).
#[derive(Deserialize)]
struct Manifest {
    schema: u32,
    version: String,
    #[serde(default)]
    rollout: Rollout,
    #[serde(default)]
    artifacts: Vec<Artifact>,
    #[serde(default)]
    pulled: Vec<String>,
}
#[derive(Deserialize, Default)]
struct Rollout {
    #[serde(default)]
    halted: bool,
}
#[derive(Deserialize)]
struct Artifact {
    platform: String,
    arch: String,
    kind: String,
    url: String,
    sha512: String,
    #[serde(default)]
    size: Option<u64>,
}

/// The Hydra Neo build to install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub version: String,
    pub url: String,
    pub sha512: Vec<u8>,
    pub size: Option<u64>,
}

/// Standard base64, padding optional.
pub fn base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in text.trim().trim_end_matches('=').bytes() {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6 | value as u32) & 0xFFFF;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

fn same_version(a: &str, b: &str) -> bool {
    a.trim().trim_start_matches('v') == b.trim().trim_start_matches('v')
}

/// The build to install from the release feed: the stable release, else
/// the prerelease, once every manifest's signature checks out with `key`.
/// Pulled versions and halted rollouts are never installed.
pub fn release(json: &[u8], key: &[u8]) -> Result<Package, Failure> {
    let bad = |e: String| Failure::new(Kind::BadRelease, e);
    let envelope: Envelope =
        serde_json::from_slice(json).map_err(|e| bad(format!("Invalid release feed: {e}")))?;
    let key = ed25519_compact::PublicKey::from_slice(key)
        .map_err(|_| bad("Invalid release key".into()))?;
    let mut manifests = Vec::new();
    for signed in [envelope.stable, envelope.beta].into_iter().flatten() {
        let signature = base64(&signed.signature)
            .and_then(|s| ed25519_compact::Signature::from_slice(&s).ok())
            .ok_or_else(|| Failure::new(Kind::VerifyFailed, "Malformed release signature"))?;
        key.verify(signed.manifest.as_bytes(), &signature)
            .map_err(|_| Failure::new(Kind::VerifyFailed, "Release signature does not match"))?;
        let manifest: Manifest = serde_json::from_str(&signed.manifest)
            .map_err(|e| bad(format!("Invalid release manifest: {e}")))?;
        if manifest.schema != 1 {
            return Err(bad(format!(
                "Release manifest schema {} is not supported",
                manifest.schema
            )));
        }
        manifests.push(manifest);
    }
    let pulled: Vec<&str> = manifests
        .iter()
        .flat_map(|m| m.pulled.iter().map(String::as_str))
        .collect();
    manifests
        .iter()
        .filter(|m| !m.rollout.halted && !pulled.iter().any(|p| same_version(p, &m.version)))
        .find_map(|m| {
            let artifact = m.artifacts.iter().find(|a| {
                a.platform == "windows"
                    && a.arch == "x64"
                    && a.kind == "zip"
                    && a.url.starts_with("https://")
            })?;
            Some(Package {
                version: m.version.clone(),
                url: artifact.url.clone(),
                sha512: base64(&artifact.sha512).filter(|h| h.len() == 64)?,
                size: artifact.size,
            })
        })
        .ok_or_else(|| bad("No Hydra release for Windows x64 is available".into()))
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Phase {
    #[default]
    Ready,
    Downloading,
    /// Unpacking into the user's programs folder.
    Installing,
    /// Installed: "All done".
    Done,
    /// Starting Hydra Neo from the done screen.
    Opening,
    Finished,
}
/// What went wrong, in terms the interface can explain. Each variant maps to a
/// locale entry under `errors`; the raw message travels alongside for support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    HydraRunning,
    CleanupFailed,
    Offline,
    Unreachable,
    ServerError,
    BadRelease,
    /// The manifest's signature or the download's SHA-512 did not match.
    VerifyFailed,
    Interrupted,
    DiskFull,
    FileError,
    /// The app folder could not be replaced, usually because Hydra is open.
    InstallFailed,
    LaunchFailed,
    Unknown,
    Cancelled,
}
impl Kind {
    pub const ALL: [Kind; 14] = [
        Kind::HydraRunning,
        Kind::CleanupFailed,
        Kind::Offline,
        Kind::Unreachable,
        Kind::ServerError,
        Kind::BadRelease,
        Kind::VerifyFailed,
        Kind::Interrupted,
        Kind::DiskFull,
        Kind::FileError,
        Kind::InstallFailed,
        Kind::LaunchFailed,
        Kind::Unknown,
        Kind::Cancelled,
    ];
    /// Its strings are `errors.<key>_title` and `errors.<key>_body`; also the
    /// `--preview error-<key>` name.
    pub fn key(self) -> &'static str {
        match self {
            Kind::HydraRunning => "hydra_running",
            Kind::CleanupFailed => "cleanup_failed",
            Kind::Offline => "offline",
            Kind::Unreachable => "unreachable",
            Kind::ServerError => "server_error",
            Kind::BadRelease => "bad_release",
            Kind::VerifyFailed => "verify_failed",
            Kind::Interrupted => "interrupted",
            Kind::DiskFull => "disk_full",
            Kind::FileError => "file_error",
            Kind::InstallFailed => "install_failed",
            Kind::LaunchFailed => "launch_failed",
            Kind::Unknown | Kind::Cancelled => "unknown",
        }
    }
    /// Failures of the optional cleanup step offer "Install anyway".
    pub fn cleanup(self) -> bool {
        matches!(self, Kind::HydraRunning | Kind::CleanupFailed)
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub kind: Kind,
    pub raw: String,
}
impl Failure {
    pub fn new(kind: Kind, raw: impl fmt::Display) -> Self {
        Self {
            kind,
            raw: raw.to_string(),
        }
    }
}
impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.raw)
    }
}
/// Windows reports a full volume as ERROR_DISK_FULL (112) or ERROR_HANDLE_DISK_FULL (39).
pub fn disk_kind(e: &io::Error) -> Kind {
    match e.raw_os_error() {
        Some(112) | Some(39) => Kind::DiskFull,
        _ => Kind::FileError,
    }
}
#[derive(Debug)]
pub enum Event {
    /// Bytes downloaded, of the total when known.
    Progress(u64, Option<u64>),
    /// Bytes unpacked, of the total.
    Unpacking(u64, u64),
    /// Installed; the path is Hydra Neo's executable.
    Installed(PathBuf),
    Finished,
    Error(Failure),
}
#[derive(Default)]
pub struct Model {
    pub phase: Phase,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub unpacked: u64,
    pub unpacked_total: u64,
    pub error: Option<Failure>,
    /// The installed executable, opened from the done screen.
    pub app: Option<PathBuf>,
}
impl Model {
    /// Starts an attempt; false when one is already going. With `downloaded`,
    /// an earlier attempt's download is at hand, so this one opens on
    /// "Installing" instead of passing through "Downloading".
    pub fn start(&mut self, downloaded: bool) -> bool {
        if self.phase != Phase::Ready {
            return false;
        }
        self.phase = if downloaded {
            Phase::Installing
        } else {
            Phase::Downloading
        };
        self.downloaded = 0;
        self.total = None;
        self.unpacked = 0;
        self.unpacked_total = 0;
        self.error = None;
        true
    }
    /// Moves from the done screen to opening Hydra; false in any other phase.
    pub fn open(&mut self) -> bool {
        if self.phase != Phase::Done || self.app.is_none() {
            return false;
        }
        self.phase = Phase::Opening;
        self.error = None;
        true
    }
    pub fn event(&mut self, event: Event) {
        match event {
            Event::Progress(n, t) => {
                // The download at hand could not be used after all.
                if self.phase == Phase::Installing {
                    self.phase = Phase::Downloading;
                }
                self.downloaded = n;
                self.total = t;
            }
            Event::Unpacking(n, t) => {
                self.phase = Phase::Installing;
                self.unpacked = n;
                self.unpacked_total = t;
            }
            Event::Installed(path) => {
                self.app = Some(path);
                self.phase = Phase::Done;
            }
            Event::Finished => self.phase = Phase::Finished,
            Event::Error(e) => {
                // Hydra stays installed when it fails to open: trying again reopens it.
                self.phase = if self.app.is_some() && e.kind == Kind::LaunchFailed {
                    Phase::Done
                } else {
                    Phase::Ready
                };
                self.error = Some(e);
            }
        }
    }
    /// Progress of the current step: the download, then the unpacking.
    pub fn percentage(&self) -> f32 {
        let (done, total) = match self.phase {
            Phase::Installing => (self.unpacked, Some(self.unpacked_total)),
            Phase::Done | Phase::Opening | Phase::Finished => return 100.,
            _ => (self.downloaded, self.total),
        };
        total
            .filter(|n| *n > 0)
            .map_or(0., |n| (done as f64 / n as f64 * 100.).min(100.) as f32)
    }
}

/// A failed transfer, keeping which side failed so the interface can tell a
/// dropped connection from a full disk.
#[derive(Debug)]
pub enum CopyError {
    Read(io::Error),
    Write(io::Error),
    Oversized,
    Incomplete,
}
impl CopyError {
    pub fn kind(&self) -> Kind {
        match self {
            CopyError::Read(_) | CopyError::Oversized | CopyError::Incomplete => Kind::Interrupted,
            CopyError::Write(e) => disk_kind(e),
        }
    }
}
impl fmt::Display for CopyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CopyError::Read(e) | CopyError::Write(e) => e.fmt(f),
            CopyError::Oversized => f.write_str("Download exceeds advertised size"),
            CopyError::Incomplete => f.write_str("Incomplete installer download"),
        }
    }
}
pub fn copy_download(
    mut reader: impl Read,
    mut writer: impl Write,
    total: Option<u64>,
    mut progress: impl FnMut(u64),
) -> Result<u64, CopyError> {
    let mut buffer = [0; 64 * 1024];
    let mut count = 0u64;
    loop {
        let n = reader.read(&mut buffer).map_err(CopyError::Read)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buffer[..n]).map_err(CopyError::Write)?;
        count += n as u64;
        if total.is_some_and(|t| count > t) {
            return Err(CopyError::Oversized);
        }
        progress(count);
    }
    if count == 0 || total.is_some_and(|t| t != count) {
        return Err(CopyError::Incomplete);
    }
    writer.flush().map_err(CopyError::Write)?;
    Ok(count)
}

pub fn bytes(n: u64) -> String {
    let mut size = n as f64;
    let mut i = 0;
    while size >= 1024. && i < 4 {
        size /= 1024.;
        i += 1;
    }
    // Megabytes and up keep one decimal so download progress visibly moves.
    let digits = if i >= 2 { 1 } else { 0 };
    format!("{:.*} {}", digits, size, ["B", "KB", "MB", "GB", "TB"][i])
}
pub fn ease(t: f32) -> f32 {
    let t = t.clamp(0., 1.);
    let (mut lo, mut hi) = (0., 1.);
    for _ in 0..16 {
        let u = (lo + hi) / 2.;
        let x = 3. * (1. - u) * (1. - u) * u * 0.4 + 3. * (1. - u) * u * u * 0.2 + u * u * u;
        if x < t {
            lo = u;
        } else {
            hi = u;
        }
    }
    let u = (lo + hi) / 2.;
    3. * (1. - u) * u * u + u * u * u
}

#[cfg(test)]
mod tests {
    use super::*;
    fn encode(bytes: &[u8]) -> String {
        const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }
    fn signed(keys: &ed25519_compact::KeyPair, manifest: &str) -> String {
        let signature = keys.sk.sign(manifest, None);
        serde_json::json!({ "manifest": manifest, "signature": encode(signature.as_ref()) })
            .to_string()
    }
    fn manifest(version: &str, extra: &str) -> String {
        format!(
            r#"{{"schema":1,"version":"{version}","channel":"stable","rollout":{{"halted":false}},"artifacts":[{{"platform":"linux","arch":"x64","kind":"deb","url":"https://b/x.deb","sha512":"{h}"}},{{"platform":"windows","arch":"x64","kind":"zip","url":"https://b/{version}.zip","sha512":"{h}","size":42}}],"pulled":[]{extra}}}"#,
            h = encode(&[9; 64])
        )
    }
    #[test]
    fn base64_round_trip() {
        for len in 0..70 {
            let bytes: Vec<u8> = (0..len as u8).map(|i| i.wrapping_mul(37)).collect();
            assert_eq!(base64(&encode(&bytes)).unwrap(), bytes);
        }
        assert!(base64("not base64!").is_none());
    }
    #[test]
    fn release_selection() {
        let keys = ed25519_compact::KeyPair::from_seed(ed25519_compact::Seed::new([7; 32]));
        let key = keys.pk.as_ref();
        let feed = |stable: Option<String>, beta: Option<String>| {
            format!(
                r#"{{"stable":{},"beta":{}}}"#,
                stable.unwrap_or("null".into()),
                beta.unwrap_or("null".into())
            )
        };
        let stable = signed(&keys, &manifest("4.5.0", ""));
        let beta = signed(&keys, &manifest("4.6.0-beta.1", ""));
        // Stable first, its Windows x64 zip.
        let package = release(
            feed(Some(stable.clone()), Some(beta.clone())).as_bytes(),
            key,
        )
        .unwrap();
        assert_eq!(package.version, "4.5.0");
        assert_eq!(package.url, "https://b/4.5.0.zip");
        assert_eq!(package.sha512, vec![9; 64]);
        assert_eq!(package.size, Some(42));
        // Only a prerelease: install it.
        let package = release(feed(None, Some(beta.clone())).as_bytes(), key).unwrap();
        assert_eq!(package.version, "4.6.0-beta.1");
        // A pulled or halted stable falls back to the prerelease.
        let pulled = signed(
            &keys,
            &manifest("4.6.0-beta.1", "").replace(r#""pulled":[]"#, r#""pulled":["4.5.0"]"#),
        );
        let package = release(feed(Some(stable.clone()), Some(pulled)).as_bytes(), key).unwrap();
        assert_eq!(package.version, "4.6.0-beta.1");
        let halted = signed(
            &keys,
            &manifest("4.5.0", "").replace(r#""halted":false"#, r#""halted":true"#),
        );
        assert_eq!(
            release(feed(Some(halted.clone()), None).as_bytes(), key)
                .unwrap_err()
                .kind,
            Kind::BadRelease
        );
        // Nothing installable, or not a feed at all.
        assert_eq!(
            release(feed(None, None).as_bytes(), key).unwrap_err().kind,
            Kind::BadRelease
        );
        assert_eq!(
            release(b"bad json", key).unwrap_err().kind,
            Kind::BadRelease
        );
        // A manifest changed after signing, or signed with another key, is refused.
        let tampered = stable.replace("https://b/4.5.0.zip", "https://evil/4.5.0.zip");
        assert_eq!(
            release(feed(Some(tampered), None).as_bytes(), key)
                .unwrap_err()
                .kind,
            Kind::VerifyFailed
        );
        let other = ed25519_compact::KeyPair::from_seed(ed25519_compact::Seed::new([8; 32]));
        assert_eq!(
            release(
                feed(Some(signed(&other, &manifest("4.5.0", ""))), None).as_bytes(),
                key
            )
            .unwrap_err()
            .kind,
            Kind::VerifyFailed
        );
    }
    #[test]
    fn verifies_the_real_feed() {
        // hydra-api's /neo/releases as served on 2026-11-27 (only a prerelease).
        let feed = include_bytes!("../tests/fixtures/neo-releases.json");
        let package = release(feed, &base64(RELEASE_KEY).unwrap()).unwrap();
        assert_eq!(package.version, "4.4.1-beta.4");
        assert!(package.url.ends_with("-windows-x64.zip"));
    }
    #[test]
    fn duplicate_and_retry() {
        let mut m = Model::default();
        assert!(m.start(false));
        assert!(!m.start(false));
        m.event(Event::Error(Failure::new(Kind::Offline, "offline")));
        assert_eq!(m.phase, Phase::Ready);
        assert!(m.start(false));
        assert!(m.error.is_none());
    }
    #[test]
    fn install_steps_through_to_done() {
        let mut m = Model::default();
        assert!(!m.open());
        assert!(m.start(false));
        m.event(Event::Progress(50, Some(100)));
        assert_eq!(m.percentage(), 50.);
        m.event(Event::Unpacking(1, 4));
        assert_eq!(m.phase, Phase::Installing);
        assert_eq!(m.percentage(), 25.);
        m.event(Event::Installed(PathBuf::from("Hydra Neo.exe")));
        assert_eq!(m.phase, Phase::Done);
        assert_eq!(m.percentage(), 100.);
        assert!(!m.start(false));
        assert!(m.open());
        assert!(!m.open());
        m.event(Event::Error(Failure::new(Kind::LaunchFailed, "blocked")));
        assert_eq!(m.phase, Phase::Done);
        assert!(m.open());
        m.event(Event::Finished);
        assert_eq!(m.phase, Phase::Finished);
    }
    #[test]
    fn retry_with_a_download_at_hand_skips_downloading() {
        let mut m = Model::default();
        assert!(m.start(true));
        assert_eq!(m.phase, Phase::Installing);
        assert_eq!(m.percentage(), 0.);
        m.event(Event::Unpacking(1, 4));
        assert_eq!(m.phase, Phase::Installing);
        m.event(Event::Error(Failure::new(Kind::InstallFailed, "in use")));
        // The download turned out to be outdated: back to downloading.
        assert!(m.start(true));
        m.event(Event::Progress(10, Some(100)));
        assert_eq!(m.phase, Phase::Downloading);
        assert_eq!(m.percentage(), 10.);
        m.event(Event::Unpacking(4, 4));
        assert_eq!(m.phase, Phase::Installing);
    }
    #[test]
    fn download_boundaries() {
        let data = b"installer";
        let mut output = Vec::new();
        assert_eq!(
            copy_download(&data[..], &mut output, None, |_| {}).unwrap(),
            9
        );
        assert_eq!(output, data);
        assert!(matches!(
            copy_download(&data[..], Vec::new(), Some(10), |_| {}),
            Err(CopyError::Incomplete)
        ));
        assert!(matches!(
            copy_download(&data[..], Vec::new(), Some(8), |_| {}),
            Err(CopyError::Oversized)
        ));
        assert!(matches!(
            copy_download(&b""[..], Vec::new(), None, |_| {}),
            Err(CopyError::Incomplete)
        ));
    }
    #[test]
    fn disk_and_network_failures() {
        struct Fail;
        impl Write for Fail {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from_raw_os_error(112))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl Read for Fail {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("disconnected"))
            }
        }
        let write = copy_download(&b"data"[..], Fail, None, |_| {}).unwrap_err();
        assert!(matches!(write, CopyError::Write(_)));
        assert_eq!(write.kind(), Kind::DiskFull);
        let read = copy_download(Fail, Vec::new(), None, |_| {}).unwrap_err();
        assert!(matches!(read, CopyError::Read(_)));
        assert_eq!(read.kind(), Kind::Interrupted);
        assert_eq!(disk_kind(&io::Error::from_raw_os_error(5)), Kind::FileError);
    }
    #[test]
    fn formatting() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(1536), "2 KB");
        assert_eq!(bytes(88_394_957), "84.3 MB");
        assert!(ease(0.).abs() < 0.001);
        assert!((ease(1.) - 1.).abs() < 0.001);
    }
}
