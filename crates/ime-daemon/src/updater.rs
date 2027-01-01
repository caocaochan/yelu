//! Zero-dependency native Windows auto-updater for 夜录 (Yelu).
//!
//! Uses only built-in Windows APIs:
//! - **WinHTTP** (`WinHttpOpen` / `WinHttpSendRequest`) with system TLS, proxy, and `ETag` caching
//!   against GitHub Releases (`releases/latest/download/latest.json` — zero API rate limits).
//! - **Windows CNG BCrypt** (`BCRYPT_SHA256_ALGORITHM`) for streaming SHA-256 verification of both
//!   local assets (smart ~1.2 MB patch vs ~35 MB full installer selection) and downloaded installers.
//! - **ShellExecuteW("runas", "/SILENT /NORESTART")** to hand off cleanly to Inno Setup for UAC +
//!   locked-DLL upgrade + desktop-user daemon relaunch.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpCrackUrl, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts, ICU_DECODE, URL_COMPONENTS,
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP, WINHTTP_QUERY_CONTENT_LENGTH,
    WINHTTP_QUERY_ETAG, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};
use windows::Win32::Security::Cryptography::{
    BCryptCloseAlgorithmProvider, BCryptCreateHash, BCryptDestroyHash, BCryptFinishHash,
    BCryptHashData, BCryptOpenAlgorithmProvider, BCRYPT_ALG_HANDLE, BCRYPT_HASH_HANDLE,
    BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS, BCRYPT_SHA256_ALGORITHM,
};
use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, SW_SHOWNORMAL, WM_APP};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const LATEST_MANIFEST_URL: &str =
    "https://github.com/caocaochan/yelu/releases/latest/download/latest.json";
pub const RELEASE_DOWNLOAD_BASE: &str =
    "https://github.com/caocaochan/yelu/releases/download";

/// Posted to the tray HWND whenever update status changes and warrants a balloon toast.
/// `wparam == 1` -> new update available; `wparam == 2` -> manual check finished (up-to-date or error).
pub const WM_TRAY_UPDATE_EVENT: u32 = WM_APP + 11;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateManifest {
    pub version: String,
    pub full_asset: String,
    pub full_sha256: String,
    pub full_size: u64,
    pub patch_asset: String,
    pub patch_sha256: String,
    pub patch_size: u64,
    pub dict_sha256: String,
    pub model_sha256: String,
    pub font_p1_sha256: String,
    pub font_p2_sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateKind {
    /// ~1.2 MB binary-only update (local dict/model/fonts already match the release!).
    Patch,
    /// Full installer (~35 MB, includes updated model/dict/fonts).
    Full,
}

#[derive(Debug, Clone)]
pub struct AvailableUpdate {
    pub manifest: UpdateManifest,
    pub kind: UpdateKind,
    pub asset_name: String,
    pub expected_sha256: String,
    pub expected_size: u64,
}

#[derive(Debug, Clone)]
pub enum UpdateState {
    Idle,
    Checking,
    UpToDate,
    Available(AvailableUpdate),
    Downloading {
        version: String,
        percent: u8,
        is_patch: bool,
    },
    Installing {
        version: String,
    },
    Error(String),
}

struct Inner {
    state: UpdateState,
    auto_check: bool,
    last_etag: Option<String>,
    last_notified_version: Option<String>,
    tray_hwnd_raw: usize,
    busy: bool,
}

/// Thread-safe background update coordinator owned by `ime-daemon.exe`.
#[derive(Clone)]
pub struct UpdateManager {
    inner: Arc<Mutex<Inner>>,
    on_persist_notified: Arc<dyn Fn(&str) + Send + Sync>,
}

fn lock_inner(m: &Mutex<Inner>) -> std::sync::MutexGuard<'_, Inner> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Strictly validate release installer asset names so remote `latest.json` can never
/// perform path traversal (`..`, `/`, `\`, `:`) or execute non-`.exe` payloads.
pub fn is_safe_asset_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.ends_with(".exe")
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// Strictly validate semver strings before interpolating into release URLs.
pub fn is_safe_version(v: &str) -> bool {
    parse_semver(v).is_some()
        && !v.is_empty()
        && v.len() <= 32
        && !v.contains("..")
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
}

impl UpdateManager {
    pub fn new(
        auto_check: bool,
        last_notified_version: Option<String>,
        on_persist_notified: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                state: UpdateState::Idle,
                auto_check,
                last_etag: None,
                last_notified_version,
                tray_hwnd_raw: 0,
                busy: false,
            })),
            on_persist_notified,
        }
    }

    pub fn set_tray_hwnd(&self, hwnd: HWND) {
        lock_inner(&self.inner).tray_hwnd_raw = hwnd.0 as usize;
    }

    pub fn set_auto_check(&self, enabled: bool) {
        lock_inner(&self.inner).auto_check = enabled;
    }

    pub fn auto_check(&self) -> bool {
        lock_inner(&self.inner).auto_check
    }

    pub fn state(&self) -> UpdateState {
        lock_inner(&self.inner).state.clone()
    }

    /// Clean up leftover downloaded installers in `%LOCALAPPDATA%\Yelu\updates\` and start the
    /// silent background check loop (initial check after 30 s, then once every 24 hours).
    pub fn start_background_loop(&self) {
        cleanup_old_installers();
        let mgr = self.clone();
        thread::spawn(move || {
            // Delay initial check by 30 s so login / daemon startup stays instant.
            thread::sleep(Duration::from_secs(30));
            loop {
                if mgr.auto_check() {
                    mgr.run_check_sync(false);
                }
                // Re-check once every 24 hours (sleep in 15-min slices so flag changes apply smoothly).
                for _ in 0..96 {
                    thread::sleep(Duration::from_secs(900));
                }
            }
        });
    }

    /// Trigger an immediate non-blocking update check (e.g. user clicked "Check for Updates...").
    pub fn check_now_async(&self, manual: bool) {
        let mgr = self.clone();
        thread::spawn(move || {
            mgr.run_check_sync(manual);
        });
    }

    /// Download, SHA-256 verify, and launch the available update installer (`/SILENT`) asynchronously.
    pub fn download_and_install_async(&self) {
        let avail = {
            let mut g = lock_inner(&self.inner);
            if g.busy {
                return;
            }
            let avail = match &g.state {
                UpdateState::Available(a) => a.clone(),
                _ => return,
            };
            g.busy = true;
            g.state = UpdateState::Downloading {
                version: avail.manifest.version.clone(),
                percent: 0,
                is_patch: avail.kind == UpdateKind::Patch,
            };
            avail
        };

        let mgr = self.clone();
        thread::spawn(move || {
            let res = mgr.download_verify_and_launch(&avail);
            if let Err(err) = res {
                let mut g = lock_inner(&mgr.inner);
                g.state = UpdateState::Error(err);
                g.busy = false;
                let hwnd = g.tray_hwnd_raw;
                drop(g);
                post_tray_event(hwnd, 2);
            } else {
                let mut g = lock_inner(&mgr.inner);
                g.state = UpdateState::Installing {
                    version: avail.manifest.version.clone(),
                };
                g.busy = false;
            }
        });
    }

    fn run_check_sync(&self, manual: bool) {
        let etag = {
            let mut g = lock_inner(&self.inner);
            if g.busy {
                return;
            }
            g.busy = true;
            if manual {
                g.state = UpdateState::Checking;
            }
            // Force a fresh fetch on manual check; use cached ETag on background checks.
            if manual { None } else { g.last_etag.clone() }
        };

        let fetch = winhttp_get_text(LATEST_MANIFEST_URL, etag.as_deref());
        match fetch {
            Ok(FetchText::NotModified) => {
                let mut g = lock_inner(&self.inner);
                g.busy = false;
                if manual {
                    g.state = UpdateState::UpToDate;
                    let hwnd = g.tray_hwnd_raw;
                    drop(g);
                    post_tray_event(hwnd, 2);
                }
            }
            Ok(FetchText::Ok { body, etag: new_etag }) => {
                if let Some(manifest) = parse_manifest_json(&body) {
                    if is_newer_version(&manifest.version, CURRENT_VERSION) {
                        let install_dir = current_install_dir();
                        let chosen = choose_update_package(&manifest, &install_dir);
                        let (should_notify, hwnd) = {
                            let mut g = lock_inner(&self.inner);
                            g.last_etag = new_etag;
                            let already = g.last_notified_version.as_deref()
                                == Some(manifest.version.as_str());
                            if !already {
                                g.last_notified_version = Some(manifest.version.clone());
                            }
                            g.state = UpdateState::Available(chosen);
                            g.busy = false;
                            (manual || !already, g.tray_hwnd_raw)
                        };
                        if should_notify {
                            (self.on_persist_notified)(&manifest.version);
                            post_tray_event(hwnd, if manual { 2 } else { 1 });
                        }
                    } else {
                        let mut g = lock_inner(&self.inner);
                        g.last_etag = new_etag;
                        g.state = UpdateState::UpToDate;
                        g.busy = false;
                        let hwnd = g.tray_hwnd_raw;
                        drop(g);
                        if manual {
                            post_tray_event(hwnd, 2);
                        }
                    }
                } else {
                    let mut g = lock_inner(&self.inner);
                    g.busy = false;
                    if manual {
                        g.state = UpdateState::Error("Invalid release manifest".into());
                        let hwnd = g.tray_hwnd_raw;
                        drop(g);
                        post_tray_event(hwnd, 2);
                    }
                }
            }
            Err(e) => {
                let mut g = lock_inner(&self.inner);
                g.busy = false;
                if manual {
                    g.state = UpdateState::Error(e);
                    let hwnd = g.tray_hwnd_raw;
                    drop(g);
                    post_tray_event(hwnd, 2);
                }
            }
        }
    }

    fn download_verify_and_launch(&self, avail: &AvailableUpdate) -> Result<(), String> {
        if !is_safe_asset_name(&avail.asset_name) {
            return Err("Rejected unsafe update asset name".into());
        }
        if !is_safe_version(&avail.manifest.version) {
            return Err("Rejected unsafe update version string".into());
        }
        let dir = updates_cache_dir();
        fs::create_dir_all(&dir).map_err(|e| format!("create updates dir: {e}"))?;

        let part_path = dir.join(format!("{}.part", avail.asset_name));
        let final_path = dir.join(&avail.asset_name);

        let url = format!(
            "{}/v{}/{}",
            RELEASE_DOWNLOAD_BASE,
            avail.manifest.version.trim_start_matches(['v', 'V']),
            avail.asset_name
        );

        let is_patch = avail.kind == UpdateKind::Patch;
        let ver = avail.manifest.version.clone();
        let inner_ref = self.inner.clone();

        // Reuse already-downloaded file if its SHA-256 already matches!
        let need_download = match sha256_file(&final_path) {
            Ok(h) if h.eq_ignore_ascii_case(&avail.expected_sha256) => false,
            _ => true,
        };

        if need_download {
            let _ = fs::remove_file(&part_path);
            let dl = winhttp_download_file(&url, &part_path, avail.expected_size, |pct| {
                let mut g = lock_inner(&inner_ref);
                g.state = UpdateState::Downloading {
                    version: ver.clone(),
                    percent: pct,
                    is_patch,
                };
            });
            if let Err(e) = dl {
                let _ = fs::remove_file(&part_path);
                return Err(e);
            }

            if avail.expected_size > 0 {
                let actual_size = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
                if actual_size != avail.expected_size {
                    let _ = fs::remove_file(&part_path);
                    return Err("Downloaded size mismatch — file discarded".into());
                }
            }

            let actual_hash =
                sha256_file(&part_path).map_err(|e| format!("SHA-256 verification error: {e}"))?;
            if !actual_hash.eq_ignore_ascii_case(&avail.expected_sha256) {
                let _ = fs::remove_file(&part_path);
                return Err("Checksum mismatch — download discarded".into());
            }

            let _ = fs::remove_file(&final_path);
            fs::rename(&part_path, &final_path).map_err(|e| format!("finalize file: {e}"))?;
        }

        launch_installer_elevated(&final_path)
    }
}

fn post_tray_event(hwnd_raw: usize, kind: usize) {
    if hwnd_raw != 0 {
        unsafe {
            let hwnd = HWND(hwnd_raw as *mut _);
            let _ = PostMessageW(
                hwnd,
                WM_TRAY_UPDATE_EVENT,
                windows::Win32::Foundation::WPARAM(kind),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
    }
}

fn current_install_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn updates_cache_dir() -> PathBuf {
    crate::known_folder_path(&FOLDERID_LocalAppData)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir)
        .join("Yelu")
        .join("updates")
}

/// Remove previously downloaded installers once a newer daemon is running.
pub fn cleanup_old_installers() {
    let dir = updates_cache_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if name.ends_with(".part") || name.ends_with(".exe") {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Decide between the tiny ~1.2 MB binary-only Patch installer vs the full ~35 MB installer
/// by verifying local asset SHA-256 hashes against the release manifest!
pub fn choose_update_package(manifest: &UpdateManifest, install_dir: &Path) -> AvailableUpdate {
    let can_patch = !manifest.patch_asset.is_empty()
        && manifest.patch_sha256.len() == 64
        && asset_hash_matches(&install_dir.join("data").join("ime_full.imedict"), &manifest.dict_sha256)
        && asset_hash_matches(
            &install_dir.join("data").join("models").join("ime_8m_int8.imelm"),
            &manifest.model_sha256,
        )
        && asset_hash_matches(
            &install_dir.join("fonts").join("PlangothicP1-Regular.ttf"),
            &manifest.font_p1_sha256,
        )
        && asset_hash_matches(
            &install_dir.join("fonts").join("PlangothicP2-Regular.ttf"),
            &manifest.font_p2_sha256,
        );

    if can_patch {
        AvailableUpdate {
            manifest: manifest.clone(),
            kind: UpdateKind::Patch,
            asset_name: manifest.patch_asset.clone(),
            expected_sha256: manifest.patch_sha256.clone(),
            expected_size: manifest.patch_size,
        }
    } else {
        AvailableUpdate {
            manifest: manifest.clone(),
            kind: UpdateKind::Full,
            asset_name: manifest.full_asset.clone(),
            expected_sha256: manifest.full_sha256.clone(),
            expected_size: manifest.full_size,
        }
    }
}

fn asset_hash_matches(path: &Path, expected_hex: &str) -> bool {
    if expected_hex.len() != 64 || !expected_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    match sha256_file(path) {
        Ok(actual) => actual.eq_ignore_ascii_case(expected_hex),
        Err(_) => false,
    }
}

pub fn parse_semver(v: &str) -> Option<(u32, u32, u32)> {
    let clean = v.trim().trim_start_matches(['v', 'V']);
    let core = clean.split('-').next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    Some((major, minor, patch))
}

pub fn is_newer_version(remote: &str, local: &str) -> bool {
    match (parse_semver(remote), parse_semver(local)) {
        (Some(r), Some(l)) => r > l,
        _ => false,
    }
}

/// Parse flat `latest.json` using a proper string-aware key/value scanner without serde.
pub fn parse_manifest_json(json: &str) -> Option<UpdateManifest> {
    let fields = parse_flat_json_object(json);
    let version = fields.get("version")?.as_str()?.to_string();
    let full_asset = fields.get("full_asset")?.as_str()?.to_string();
    let full_sha256 = fields.get("full_sha256")?.as_str()?.to_string();
    if !is_safe_version(&version) || !is_safe_asset_name(&full_asset) {
        return None;
    }
    if full_sha256.len() != 64 || !full_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let patch_asset = fields
        .get("patch_asset")
        .and_then(JsonVal::as_str)
        .filter(|s| is_safe_asset_name(s))
        .unwrap_or_default()
        .to_string();
    Some(UpdateManifest {
        version,
        full_asset,
        full_sha256,
        full_size: fields.get("full_size").and_then(JsonVal::as_u64).unwrap_or(0),
        patch_asset,
        patch_sha256: fields
            .get("patch_sha256")
            .and_then(JsonVal::as_str)
            .unwrap_or_default()
            .to_string(),
        patch_size: fields.get("patch_size").and_then(JsonVal::as_u64).unwrap_or(0),
        dict_sha256: fields
            .get("dict_sha256")
            .and_then(JsonVal::as_str)
            .unwrap_or_default()
            .to_string(),
        model_sha256: fields
            .get("model_sha256")
            .and_then(JsonVal::as_str)
            .unwrap_or_default()
            .to_string(),
        font_p1_sha256: fields
            .get("font_p1_sha256")
            .and_then(JsonVal::as_str)
            .unwrap_or_default()
            .to_string(),
        font_p2_sha256: fields
            .get("font_p2_sha256")
            .and_then(JsonVal::as_str)
            .unwrap_or_default()
            .to_string(),
    })
}

enum JsonVal {
    Str(String),
    Num(u64),
    Other,
}

impl JsonVal {
    fn as_str(&self) -> Option<&str> {
        match self {
            JsonVal::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }
    fn as_u64(&self) -> Option<u64> {
        match self {
            JsonVal::Num(n) => Some(*n),
            _ => None,
        }
    }
}

fn parse_flat_json_object(json: &str) -> std::collections::HashMap<String, JsonVal> {
    let mut map = std::collections::HashMap::new();
    let bytes = json.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;

    let skip_ws = |idx: &mut usize| {
        while *idx < n && bytes[*idx].is_ascii_whitespace() {
            *idx += 1;
        }
    };
    let read_json_str = |idx: &mut usize| -> Option<String> {
        if *idx >= n || bytes[*idx] != b'"' {
            return None;
        }
        *idx += 1;
        let mut out = String::new();
        while *idx < n {
            let b = bytes[*idx];
            *idx += 1;
            if b == b'"' {
                return Some(out);
            }
            if b == b'\\' && *idx < n {
                let esc = bytes[*idx];
                *idx += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    _ => out.push(esc as char),
                }
            } else {
                // Handle UTF-8 slices properly
                let start = *idx - 1;
                let ch = json[start..].chars().next()?;
                out.push(ch);
                *idx = start + ch.len_utf8();
            }
        }
        None
    };

    skip_ws(&mut i);
    if i >= n || bytes[i] != b'{' {
        return map;
    }
    i += 1;
    while i < n {
        skip_ws(&mut i);
        if i >= n || bytes[i] == b'}' {
            break;
        }
        if bytes[i] == b',' {
            i += 1;
            continue;
        }
        let Some(key) = read_json_str(&mut i) else {
            break;
        };
        skip_ws(&mut i);
        if i >= n || bytes[i] != b':' {
            break;
        }
        i += 1;
        skip_ws(&mut i);
        if i >= n {
            break;
        }
        let val = if bytes[i] == b'"' {
            match read_json_str(&mut i) {
                Some(s) => JsonVal::Str(s),
                None => break,
            }
        } else if bytes[i].is_ascii_digit() {
            let start = i;
            while i < n && bytes[i].is_ascii_digit() {
                i += 1;
            }
            json[start..i]
                .parse::<u64>()
                .map(JsonVal::Num)
                .unwrap_or(JsonVal::Other)
        } else {
            while i < n && !matches!(bytes[i], b',' | b'}') {
                i += 1;
            }
            JsonVal::Other
        };
        map.insert(key, val);
    }
    map
}

/// Streaming SHA-256 hash of a file using built-in Windows CNG (`BCrypt`).
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    sha256_reader(&mut file).map_err(|e| io::Error::other(e))
}

/// SHA-256 hash of an in-memory byte slice using built-in Windows CNG (`BCrypt`).
#[cfg(test)]
pub fn sha256_bytes(data: &[u8]) -> Result<String, String> {
    let mut cursor = io::Cursor::new(data);
    sha256_reader(&mut cursor)
}

fn sha256_reader<R: Read>(reader: &mut R) -> Result<String, String> {
    unsafe {
        let mut alg = BCRYPT_ALG_HANDLE::default();
        BCryptOpenAlgorithmProvider(
            &mut alg,
            BCRYPT_SHA256_ALGORITHM,
            PCWSTR::null(),
            BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0),
        )
        .ok()
        .map_err(|e| format!("BCryptOpenAlgorithmProvider: {e}"))?;

        let mut hash = BCRYPT_HASH_HANDLE::default();
        let res = BCryptCreateHash(alg, &mut hash, None, None, 0);
        if let Err(e) = res.ok() {
            let _ = BCryptCloseAlgorithmProvider(alg, 0);
            return Err(format!("BCryptCreateHash: {e}"));
        }

        let mut buf = [0u8; 64 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if let Err(e) = BCryptHashData(hash, &buf[..n], 0).ok() {
                        let _ = BCryptDestroyHash(hash);
                        let _ = BCryptCloseAlgorithmProvider(alg, 0);
                        return Err(format!("BCryptHashData: {e}"));
                    }
                }
                Err(e) => {
                    let _ = BCryptDestroyHash(hash);
                    let _ = BCryptCloseAlgorithmProvider(alg, 0);
                    return Err(format!("read error: {e}"));
                }
            }
        }

        let mut digest = [0u8; 32];
        let fin = BCryptFinishHash(hash, &mut digest, 0);
        let _ = BCryptDestroyHash(hash);
        let _ = BCryptCloseAlgorithmProvider(alg, 0);
        fin.ok().map_err(|e| format!("BCryptFinishHash: {e}"))?;

        let mut hex = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        Ok(hex)
    }
}

enum FetchText {
    NotModified,
    Ok { body: String, etag: Option<String> },
}

struct ParsedUrl {
    host: Vec<u16>,
    path: Vec<u16>,
    port: u16,
    is_https: bool,
}

fn crack_url(url: &str) -> Result<ParsedUrl, String> {
    let url_wide: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    let mut host_buf = vec![0u16; 256];
    let mut path_buf = vec![0u16; 2048];
    let mut comp = URL_COMPONENTS {
        dwStructSize: std::mem::size_of::<URL_COMPONENTS>() as u32,
        lpszHostName: windows::core::PWSTR(host_buf.as_mut_ptr()),
        dwHostNameLength: host_buf.len() as u32,
        lpszUrlPath: windows::core::PWSTR(path_buf.as_mut_ptr()),
        dwUrlPathLength: path_buf.len() as u32,
        ..Default::default()
    };
    unsafe {
        WinHttpCrackUrl(&url_wide[..url_wide.len() - 1], ICU_DECODE.0, &mut comp)
            .map_err(|e| format!("WinHttpCrackUrl: {e}"))?;
    }
    host_buf.truncate(comp.dwHostNameLength as usize);
    host_buf.push(0);
    path_buf.truncate(comp.dwUrlPathLength as usize);
    path_buf.push(0);
    Ok(ParsedUrl {
        host: host_buf,
        path: path_buf,
        port: comp.nPort,
        is_https: comp.nScheme.0 == 2, // INTERNET_SCHEME_HTTPS
    })
}

fn open_winhttp_request(
    url: &str,
    etag: Option<&str>,
) -> Result<(*mut std::ffi::c_void, *mut std::ffi::c_void, *mut std::ffi::c_void), String> {
    let parsed = crack_url(url)?;
    if !parsed.is_https {
        return Err("Refusing non-HTTPS update URL".into());
    }
    unsafe {
        let session = WinHttpOpen(
            w!("YeluUpdater/1.0"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return Err("WinHttpOpen failed".into());
        }
        // Prevent stalled connections from hanging the updater busy-flag forever.
        let _ = WinHttpSetTimeouts(session, 10_000, 10_000, 15_000, 30_000);
        // Never downgrade HTTPS -> HTTP on redirects!
        let redirect_policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP;
        let _ = WinHttpSetOption(
            Some(session),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&redirect_policy.to_ne_bytes()),
        );

        let connect = WinHttpConnect(session, PCWSTR(parsed.host.as_ptr()), parsed.port, 0);
        if connect.is_null() {
            let _ = WinHttpCloseHandle(session);
            return Err("WinHttpConnect failed".into());
        }

        let flags = if parsed.is_https {
            WINHTTP_FLAG_SECURE
        } else {
            Default::default()
        };
        let req = WinHttpOpenRequest(
            connect,
            w!("GET"),
            PCWSTR(parsed.path.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        );
        if req.is_null() {
            let _ = WinHttpCloseHandle(connect);
            let _ = WinHttpCloseHandle(session);
            return Err("WinHttpOpenRequest failed".into());
        }

        let header_wide: Option<Vec<u16>> = etag.map(|e| {
            format!("If-None-Match: {e}\r\n")
                .encode_utf16()
                .collect()
        });
        let send_res = if let Some(ref hw) = header_wide {
            WinHttpSendRequest(req, Some(hw.as_slice()), None, 0, 0, 0)
        } else {
            WinHttpSendRequest(req, None, None, 0, 0, 0)
        };
        if let Err(e) = send_res {
            let _ = WinHttpCloseHandle(req);
            let _ = WinHttpCloseHandle(connect);
            let _ = WinHttpCloseHandle(session);
            return Err(format!("Network error: {e}"));
        }
        if let Err(e) = WinHttpReceiveResponse(req, std::ptr::null_mut()) {
            let _ = WinHttpCloseHandle(req);
            let _ = WinHttpCloseHandle(connect);
            let _ = WinHttpCloseHandle(session);
            return Err(format!("Response error: {e}"));
        }

        Ok((session, connect, req))
    }
}

fn query_status_code(req: *mut std::ffi::c_void) -> u32 {
    let mut status: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    unsafe {
        let _ = WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut _),
            &mut size,
            std::ptr::null_mut(),
        );
    }
    status
}

fn query_header_string(req: *mut std::ffi::c_void, query_flag: u32) -> Option<String> {
    let mut buf = vec![0u16; 256];
    let mut byte_len = (buf.len() * 2) as u32;
    let ok = unsafe {
        WinHttpQueryHeaders(
            req,
            query_flag,
            PCWSTR::null(),
            Some(buf.as_mut_ptr() as *mut _),
            &mut byte_len,
            std::ptr::null_mut(),
        )
    };
    if ok.is_ok() && byte_len > 0 {
        let u16_len = (byte_len as usize) / 2;
        Some(String::from_utf16_lossy(&buf[..u16_len]).trim().to_string())
    } else {
        None
    }
}

fn winhttp_get_text(url: &str, etag: Option<&str>) -> Result<FetchText, String> {
    let (session, connect, req) = open_winhttp_request(url, etag)?;
    let status = query_status_code(req);
    if status == 304 {
        unsafe {
            let _ = WinHttpCloseHandle(req);
            let _ = WinHttpCloseHandle(connect);
            let _ = WinHttpCloseHandle(session);
        }
        return Ok(FetchText::NotModified);
    }
    if status != 200 {
        unsafe {
            let _ = WinHttpCloseHandle(req);
            let _ = WinHttpCloseHandle(connect);
            let _ = WinHttpCloseHandle(session);
        }
        return Err(format!("HTTP {status}"));
    }

    let new_etag = query_header_string(req, WINHTTP_QUERY_ETAG);
    let mut body = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    unsafe {
        loop {
            let mut avail = 0u32;
            if WinHttpQueryDataAvailable(req, &mut avail).is_err() || avail == 0 {
                break;
            }
            let to_read = (avail as usize).min(buf.len()) as u32;
            let mut read = 0u32;
            if WinHttpReadData(req, buf.as_mut_ptr() as *mut _, to_read, &mut read).is_err()
                || read == 0
            {
                break;
            }
            body.extend_from_slice(&buf[..read as usize]);
            if body.len() > 256 * 1024 {
                break;
            }
        }
        let _ = WinHttpCloseHandle(req);
        let _ = WinHttpCloseHandle(connect);
        let _ = WinHttpCloseHandle(session);
    }

    let text = String::from_utf8(body).map_err(|_| "UTF-8 decode error".to_string())?;
    Ok(FetchText::Ok {
        body: text,
        etag: new_etag,
    })
}

fn winhttp_download_file<F: FnMut(u8)>(
    url: &str,
    dest: &Path,
    expected_size: u64,
    mut on_progress: F,
) -> Result<(), String> {
    let (session, connect, req) = open_winhttp_request(url, None)?;
    let status = query_status_code(req);
    if status != 200 {
        unsafe {
            let _ = WinHttpCloseHandle(req);
            let _ = WinHttpCloseHandle(connect);
            let _ = WinHttpCloseHandle(session);
        }
        return Err(format!("Download failed (HTTP {status})"));
    }

    let content_len = query_header_string(req, WINHTTP_QUERY_CONTENT_LENGTH)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(expected_size);

    let mut file = File::create(dest).map_err(|e| format!("create file: {e}"))?;
    let mut buf = [0u8; 64 * 1024];
    let mut downloaded: u64 = 0;
    let mut last_pct: u8 = 0;

    let mut io_err: Option<String> = None;
    unsafe {
        loop {
            let mut avail = 0u32;
            if let Err(e) = WinHttpQueryDataAvailable(req, &mut avail) {
                io_err = Some(format!("read error: {e}"));
                break;
            }
            if avail == 0 {
                break;
            }
            let to_read = (avail as usize).min(buf.len()) as u32;
            let mut read = 0u32;
            if let Err(e) =
                WinHttpReadData(req, buf.as_mut_ptr() as *mut _, to_read, &mut read)
            {
                io_err = Some(format!("download interrupted: {e}"));
                break;
            }
            if read == 0 {
                break;
            }
            if let Err(e) = file.write_all(&buf[..read as usize]) {
                io_err = Some(format!("disk write error: {e}"));
                break;
            }
            downloaded += read as u64;
            if content_len > 0 {
                let pct = ((downloaded.saturating_mul(100)) / content_len).min(100) as u8;
                if pct != last_pct {
                    last_pct = pct;
                    on_progress(pct);
                }
            }
        }
        let _ = WinHttpCloseHandle(req);
        let _ = WinHttpCloseHandle(connect);
        let _ = WinHttpCloseHandle(session);
    }

    if let Some(e) = io_err {
        return Err(e);
    }
    file.flush().map_err(|e| format!("flush error: {e}"))?;
    on_progress(100);
    Ok(())
}

fn launch_installer_elevated(exe_path: &Path) -> Result<(), String> {
    let exe_wide: Vec<u16> = exe_path
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let params = w!("/SILENT /NORESTART");
    let h = unsafe {
        ShellExecuteW(
            None,
            w!("runas"),
            PCWSTR(exe_wide.as_ptr()),
            params,
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    // Per MSDN: ShellExecuteW returns > 32 on success.
    if (h.0 as isize) > 32 {
        Ok(())
    } else {
        Err("Installer elevation was cancelled".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_works() {
        assert!(is_newer_version("0.7.1", "0.7.0"));
        assert!(is_newer_version("v0.8.0", "0.7.9"));
        assert!(is_newer_version("1.0.0", "0.99.99"));
        assert!(!is_newer_version("0.7.0", "0.7.0"));
        assert!(!is_newer_version("0.6.9", "0.7.0"));
    }

    #[test]
    fn cng_sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_bytes(b"").unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes(b"abc").unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn manifest_parse_and_smart_patch_selection() {
        let tmp = std::env::temp_dir().join("yelu_updater_test_dir");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("data").join("models")).unwrap();
        fs::create_dir_all(tmp.join("fonts")).unwrap();
        fs::write(tmp.join("data").join("ime_full.imedict"), b"dict_v1").unwrap();
        fs::write(tmp.join("data").join("models").join("ime_8m_int8.imelm"), b"model_v1").unwrap();
        fs::write(tmp.join("fonts").join("PlangothicP1-Regular.ttf"), b"font1").unwrap();
        fs::write(tmp.join("fonts").join("PlangothicP2-Regular.ttf"), b"font2").unwrap();

        let h_dict = sha256_bytes(b"dict_v1").unwrap();
        let h_model = sha256_bytes(b"model_v1").unwrap();
        let h_f1 = sha256_bytes(b"font1").unwrap();
        let h_f2 = sha256_bytes(b"font2").unwrap();
        let h_full = "a".repeat(64);
        let h_patch = "b".repeat(64);

        let json = format!(
            r#"{{
  "version": "0.8.0",
  "full_asset": "Yelu-Setup-0.8.0.exe",
  "full_sha256": "{h_full}",
  "full_size": 36700000,
  "patch_asset": "Yelu-Patch-0.8.0.exe",
  "patch_sha256": "{h_patch}",
  "patch_size": 1250000,
  "dict_sha256": "{h_dict}",
  "model_sha256": "{h_model}",
  "font_p1_sha256": "{h_f1}",
  "font_p2_sha256": "{h_f2}"
}}"#
        );

        let manifest = parse_manifest_json(&json).expect("parse manifest");
        assert_eq!(manifest.version, "0.8.0");
        assert_eq!(manifest.patch_size, 1250000);

        // When all local assets match -> picks tiny ~1.2 MB Patch installer!
        let picked1 = choose_update_package(&manifest, &tmp);
        assert_eq!(picked1.kind, UpdateKind::Patch);
        assert_eq!(picked1.asset_name, "Yelu-Patch-0.8.0.exe");

        // When model changed -> automatically upgrades via Full installer!
        fs::write(tmp.join("data").join("models").join("ime_8m_int8.imelm"), b"old_model").unwrap();
        let picked2 = choose_update_package(&manifest, &tmp);
        assert_eq!(picked2.kind, UpdateKind::Full);
        assert_eq!(picked2.asset_name, "Yelu-Setup-0.8.0.exe");

        // When manifest omits an asset hash -> refuse binary-only Patch (must use Full!).
        let mut missing_hash_manifest = manifest.clone();
        missing_hash_manifest.model_sha256.clear();
        let picked3 = choose_update_package(&missing_hash_manifest, &tmp);
        assert_eq!(picked3.kind, UpdateKind::Full);

        // Reject path-traversal asset names in manifest!
        let bad_json = format!(
            r#"{{"version":"0.8.0","full_asset":"..\\..\\evil.exe","full_sha256":"{h_full}"}}"#
        );
        assert!(parse_manifest_json(&bad_json).is_none());
        assert!(!is_safe_asset_name("../evil.exe"));
        assert!(!is_safe_asset_name("a/b.exe"));
        assert!(!is_safe_asset_name("payload.bat"));
        assert!(is_safe_asset_name("Yelu-Setup-0.8.1.exe"));

        let _ = fs::remove_dir_all(&tmp);
    }
}
