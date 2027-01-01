//! Out-of-process Windows Named Pipe IPC server with AppContainer-compatible DACL
//! (`S-1-15-2-1` / `AC`) so sandboxed UWP apps, Windows Search, Edge, Chrome, and Win32
//! apps can all communicate seamlessly with `ime-daemon.exe`.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use ime_core::lattice::TokenLang;
use ime_core::memory::PersonalMemory;
use ime_core::predictor::PredictionSensitivity;
use ime_core::script::ScriptMode;
use ime_core::{EngineOutcome, ImeEngine, KeyInput, SessionState};
use ime_ipc::{current_session_pipe_name, CandidateView, ClientRequest, DaemonResponse};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL, POINT, RECT};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
    TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetWindowRect, GetWindowThreadProcessId,
    GUITHREADINFO,
};

use crate::popup::{HudStyle, PopupFontSize, PopupLayout, PopupModel, PopupTheme};

pub fn lock_or_recover<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct SharedDaemonState {
    pub engine: ImeEngine,
    pub active_session_id: Option<u64>,
    pub sessions: HashMap<u64, SessionState>,
    /// Per-session caret bounding box `(x, y, width, height)` in physical screen pixels.
    pub caret_by_session: HashMap<u64, (i32, i32, i32, i32)>,
    pub callback_hwnd_by_session: HashMap<u64, u64>,
    pub settings_path: PathBuf,
    pub memory_path: PathBuf,
    pub last_settings_mtime: Option<SystemTime>,
    pub last_memory_mtime: Option<SystemTime>,
    pub last_reload_check: Instant,
    pub commits_since_save: usize,
    pub auto_check_updates: bool,
    pub last_notified_version: Option<String>,
    pub shift_toggle: bool,
    pub default_en_in_code: bool,
    /// User-configured `.exe` basenames (lowercased) that default to English passthrough on focus.
    pub english_apps: Vec<String>,
}

fn is_builtin_code_exe(exe_lower: &str) -> bool {
    matches!(
        exe_lower,
        "code.exe"
            | "windowsterminal.exe"
            | "wt.exe"
            | "pwsh.exe"
            | "powershell.exe"
            | "cmd.exe"
            | "devenv.exe"
            | "idea64.exe"
            | "clion64.exe"
            | "rustrover64.exe"
            | "cursor.exe"
            | "zed.exe"
            | "neovide.exe"
    )
}

impl SharedDaemonState {
    pub fn should_auto_english_for_process(&self, proc_name: &str) -> bool {
        let lower = proc_name.to_ascii_lowercase();
        let exe = lower.rsplit(['\\', '/']).next().unwrap_or(&lower);
        if exe.is_empty() {
            return false;
        }
        if self.default_en_in_code && is_builtin_code_exe(exe) {
            return true;
        }
        self.english_apps.iter().any(|a| a.eq_ignore_ascii_case(exe))
    }

    /// Switch the active engine session slot to `session_id` (saving the previous session
    /// in `self.sessions` so concurrent apps never clobber each other's composition/context).
    pub fn activate_session(&mut self, session_id: u64) {
        if self.active_session_id == Some(session_id) {
            return;
        }
        if let Some(prev_id) = self.active_session_id {
            let prev = self.engine.take_session();
            if self.sessions.len() >= 64 {
                if let Some(&evict) = self.sessions.keys().next() {
                    self.sessions.remove(&evict);
                    self.caret_by_session.remove(&evict);
                    self.callback_hwnd_by_session.remove(&evict);
                }
            }
            self.sessions.insert(prev_id, prev);
        }
        let next = self.sessions.remove(&session_id).unwrap_or_default();
        self.engine.restore_session(next);
        self.active_session_id = Some(session_id);
    }

    /// Return the registered UIPI-safe `HWND_MESSAGE` callback window for the active session.
    pub fn active_notify_hwnd(&self) -> Option<u64> {
        let sid = self.active_session_id?;
        self.callback_hwnd_by_session
            .get(&sid)
            .copied()
            .filter(|&h| h != 0)
    }

    /// Lightweight mtime-based hot-reload (checked at most once every 500 ms -> ~0 ms overhead).
    pub fn maybe_hot_reload(&mut self, popup_model: &Arc<Mutex<PopupModel>>) {
        if self.last_reload_check.elapsed() < Duration::from_millis(500) {
            return;
        }
        self.last_reload_check = Instant::now();

        if let Ok(meta) = std::fs::metadata(&self.settings_path) {
            if let Ok(mt) = meta.modified() {
                if self.last_settings_mtime != Some(mt) {
                    self.last_settings_mtime = Some(mt);
                    if let Ok(text) = std::fs::read_to_string(&self.settings_path) {
                        let mut pm = lock_or_recover(popup_model);
                        apply_settings_json(&mut self.engine, Some(&mut pm), &text);
                        let (st, dec) = parse_input_behavior_settings_json(&text);
                        self.shift_toggle = st;
                        self.default_en_in_code = dec;
                        self.english_apps = parse_english_apps_json(&text);
                    }
                }
            }
        }

        if let Ok(meta) = std::fs::metadata(&self.memory_path) {
            if let Ok(mt) = meta.modified() {
                if self.last_memory_mtime != Some(mt) {
                    self.last_memory_mtime = Some(mt);
                    if let Ok(mem) = PersonalMemory::load_from_file(&self.memory_path) {
                        self.engine.memory = mem;
                    }
                }
            }
        }
    }

    pub fn save_memory_now(&mut self) {
        self.commits_since_save = 0;
        if let Some(parent) = self.memory_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if self.engine.memory.save_to_file(&self.memory_path).is_ok() {
            self.last_memory_mtime = std::fs::metadata(&self.memory_path)
                .ok()
                .and_then(|m| m.modified().ok());
        }
    }

    pub fn maybe_persist_memory(&mut self) {
        self.commits_since_save += 1;
        if self.commits_since_save >= 20 {
            self.save_memory_now();
        }
    }
}

/// Persist all current engine + popup + behavior + updater settings cleanly to `settings.json`.
pub fn persist_current_settings(
    shared: &Arc<Mutex<SharedDaemonState>>,
    popup_model: &Arc<Mutex<PopupModel>>,
) {
    let mut st = lock_or_recover(shared);
    let pm = lock_or_recover(popup_model);
    let json = serialize_settings_json(
        &st.engine,
        &pm,
        st.auto_check_updates,
        st.last_notified_version.as_deref(),
        st.shift_toggle,
        st.default_en_in_code,
        &st.english_apps,
    );
    drop(pm);
    if let Some(parent) = st.settings_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::write(&st.settings_path, json).is_ok() {
        st.last_settings_mtime = std::fs::metadata(&st.settings_path)
            .ok()
            .and_then(|m| m.modified().ok());
    }
}

/// Live fallback anchor for HUD toasts / first popup before a TSF edit session reports a caret rect:
/// queries foreground window's `GetGUIThreadInfo` caret -> focused window / cursor -> `(160, 160)`.
pub fn resolve_live_caret_or_cursor() -> (i32, i32, i32, i32) {
    unsafe {
        let fg = GetForegroundWindow();
        if !fg.0.is_null() {
            let tid = GetWindowThreadProcessId(fg, None);
            if tid != 0 {
                let mut gui = GUITHREADINFO {
                    cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                    ..Default::default()
                };
                if GetGUIThreadInfo(tid, &mut gui).is_ok() {
                    if !gui.hwndCaret.0.is_null() {
                        let mut tl = POINT {
                            x: gui.rcCaret.left,
                            y: gui.rcCaret.top,
                        };
                        let mut br = POINT {
                            x: gui.rcCaret.right,
                            y: gui.rcCaret.bottom,
                        };
                        if ClientToScreen(gui.hwndCaret, &mut tl).as_bool()
                            && ClientToScreen(gui.hwndCaret, &mut br).as_bool()
                            && (tl.x != 0 || tl.y != 0 || br.x != 0 || br.y != 0)
                        {
                            return (
                                tl.x,
                                br.y.max(tl.y),
                                (br.x - tl.x).max(1),
                                (br.y - tl.y).clamp(16, 80),
                            );
                        }
                    }
                    let target = if !gui.hwndFocus.0.is_null() {
                        gui.hwndFocus
                    } else {
                        fg
                    };
                    let mut wr = RECT::default();
                    if GetWindowRect(target, &mut wr).is_ok()
                        && wr.right > wr.left
                        && wr.bottom > wr.top
                    {
                        let mut cur = POINT::default();
                        if GetCursorPos(&mut cur).is_ok()
                            && cur.x >= wr.left
                            && cur.x <= wr.right
                            && cur.y >= wr.top
                            && cur.y <= wr.bottom
                        {
                            return (cur.x, cur.y, 1, 20);
                        }
                        return (wr.left + 48, wr.top + 64, 1, 20);
                    }
                }
            }
        }
        let mut cur = POINT::default();
        if GetCursorPos(&mut cur).is_ok() {
            return (cur.x, cur.y, 1, 20);
        }
    }
    (160, 160, 1, 20)
}

fn caret_for_session_or_live(st: &SharedDaemonState, session_id: Option<u64>) -> (i32, i32, i32, i32) {
    if let Some(sid) = session_id {
        if let Some(&c) = st.caret_by_session.get(&sid) {
            return c;
        }
    }
    if let Some(sid) = st.active_session_id {
        if let Some(&c) = st.caret_by_session.get(&sid) {
            return c;
        }
    }
    resolve_live_caret_or_cursor()
}

/// Display a brief near-caret color-coded Mode HUD toast (`中` / `英` / `标点 。` / `联想 开` / `简` / `繁`).
pub fn show_hud_toast(
    shared: &Arc<Mutex<SharedDaemonState>>,
    popup_model: &Arc<Mutex<PopupModel>>,
    notify_ui: &Arc<dyn Fn() + Send + Sync>,
    session_id: Option<u64>,
    label: impl Into<String>,
    style: HudStyle,
) {
    let caret = {
        let st = lock_or_recover(shared);
        caret_for_session_or_live(&st, session_id)
    };
    {
        let mut pm = lock_or_recover(popup_model);
        pm.caret_x = caret.0;
        pm.caret_y = caret.1;
        pm.caret_h = caret.3;
        pm.hud_label = Some(label.into());
        pm.hud_style = style;
        pm.hud_expires_at = Some(Instant::now() + Duration::from_millis(950));
    }
    notify_ui();
}

/// Whitespace-tolerant, string-aware flat JSON parser for `settings.json` (tolerates pretty-printed
/// or hand-edited files cleanly without pulling in serde).
fn parse_settings_map(json: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let bytes = json.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;

    let skip_ws = |idx: &mut usize| {
        while *idx < n && bytes[*idx].is_ascii_whitespace() {
            *idx += 1;
        }
    };
    let read_str = |idx: &mut usize| -> Option<String> {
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
                out.push(esc as char);
            } else {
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
        let Some(key) = read_str(&mut i) else {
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
            match read_str(&mut i) {
                Some(s) => s,
                None => break,
            }
        } else {
            let start = i;
            while i < n && !matches!(bytes[i], b',' | b'}') && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            json[start..i].to_string()
        };
        map.insert(key, val);
    }
    map
}

pub fn apply_settings_json(engine: &mut ImeEngine, popup: Option<&mut PopupModel>, json: &str) {
    let map = parse_settings_map(json);
    let get_bool = |key: &str, current: bool| -> bool {
        match map.get(key).map(|s| s.as_str()) {
            Some("true") => true,
            Some("false") => false,
            _ => current,
        }
    };

    engine.config.prediction.enabled = get_bool("pred_enabled", engine.config.prediction.enabled);
    if let Some(s) = map.get("pred_sensitivity") {
        engine.config.prediction.sensitivity = match s.as_str() {
            "off" => PredictionSensitivity::Off,
            "conservative" => PredictionSensitivity::Conservative,
            "balanced" => PredictionSensitivity::Balanced,
            "aggressive" => PredictionSensitivity::Aggressive,
            _ => engine.config.prediction.sensitivity,
        };
    }
    let spacing = get_bool("smart_spacing", engine.config.decoder.smart_spacing);
    engine.config.decoder.smart_spacing = spacing;
    engine.config.prediction.smart_spacing = spacing;
    engine.config.smart_punctuation = get_bool("smart_punct", engine.config.smart_punctuation);
    engine.config.traditional_corner_quotes = get_bool(
        "trad_corner_quotes",
        engine.config.traditional_corner_quotes,
    );
    engine.config.inline_preview = get_bool("inline_preview", engine.config.inline_preview);
    engine.config.decoder.emoji_candidates =
        get_bool("emoji_candidates", engine.config.decoder.emoji_candidates);
    engine.config.decoder.expressive_helpers = get_bool(
        "expressive_helpers",
        engine.config.decoder.expressive_helpers,
    );

    if let Some(ps_str) = map.get("page_size") {
        if let Ok(ps) = ps_str.parse::<usize>() {
            engine.config.page_size = ps.clamp(5, 9);
        }
    }

    if let Some(s) = map.get("script_mode") {
        engine.config.decoder.script_mode = ScriptMode::parse(s);
    }

    let fz = &mut engine.config.decoder.fuzzy;
    fz.z_zh = get_bool("fuzzy_z_zh", fz.z_zh);
    fz.c_ch = get_bool("fuzzy_c_ch", fz.c_ch);
    fz.s_sh = get_bool("fuzzy_s_sh", fz.s_sh);
    fz.n_l = get_bool("fuzzy_n_l", fz.n_l);
    fz.f_h = get_bool("fuzzy_f_h", fz.f_h);
    fz.r_l = get_bool("fuzzy_r_l", fz.r_l);
    fz.an_ang = get_bool("fuzzy_an_ang", fz.an_ang);
    fz.en_eng = get_bool("fuzzy_en_eng", fz.en_eng);
    fz.in_ing = get_bool("fuzzy_in_ing", fz.in_ing);

    // Popup appearance settings (hot-reloaded live!)
    if let Some(pm) = popup {
        pm.page_size = engine.config.page_size.clamp(5, 9);
        if let Some(s) = map.get("popup_layout") {
            match s.as_str() {
                "vertical" => pm.layout = PopupLayout::Vertical,
                "horizontal" => pm.layout = PopupLayout::Horizontal,
                _ => {}
            }
        }
        if let Some(s) = map.get("popup_theme") {
            match s.as_str() {
                "dark" => pm.theme = PopupTheme::Dark,
                "light" => pm.theme = PopupTheme::Light,
                "auto" => pm.theme = PopupTheme::Auto,
                _ => {}
            }
        }
        if let Some(s) = map.get("popup_font_size") {
            match s.as_str() {
                "small" => pm.font_size = PopupFontSize::Small,
                "medium" => pm.font_size = PopupFontSize::Medium,
                "large" => pm.font_size = PopupFontSize::Large,
                _ => {}
            }
        }
    }
}

/// Parse `shift_toggle` (default `true`) and `default_en_in_code` (default `false`) from `settings.json`.
pub fn parse_input_behavior_settings_json(json: &str) -> (bool, bool) {
    let map = parse_settings_map(json);
    let shift_toggle = map.get("shift_toggle").map(|s| s.as_str()) != Some("false");
    let default_en_in_code = map.get("default_en_in_code").map(|s| s.as_str()) == Some("true");
    (shift_toggle, default_en_in_code)
}

/// Parse user-configured comma-separated `english_apps` `.exe` list from `settings.json`.
pub fn parse_english_apps_json(json: &str) -> Vec<String> {
    let map = parse_settings_map(json);
    let Some(raw) = map.get("english_apps") else {
        return Vec::new();
    };
    let mut out: Vec<String> = raw
        .split([',', ';', '\n'])
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Parse `auto_check_updates` (defaults to `true`) and `last_notified_version` from `settings.json`.
pub fn parse_updater_settings_json(json: &str) -> (bool, Option<String>) {
    let map = parse_settings_map(json);
    let auto_check = map.get("auto_check_updates").map(|s| s.as_str()) != Some("false");
    let last_notified = map
        .get("last_notified_version")
        .filter(|s| !s.is_empty())
        .cloned();
    (auto_check, last_notified)
}

fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' | '\r' | '\t' => {}
            _ => out.push(c),
        }
    }
    out
}

/// Serialize active engine + popup + behavior + updater preferences to `%APPDATA%\Yelu\settings.json`.
pub fn serialize_settings_json(
    engine: &ImeEngine,
    pm: &PopupModel,
    auto_check_updates: bool,
    last_notified_version: Option<&str>,
    shift_toggle: bool,
    default_en_in_code: bool,
    english_apps: &[String],
) -> String {
    let sens = match engine.config.prediction.sensitivity {
        PredictionSensitivity::Off => "off",
        PredictionSensitivity::Conservative => "conservative",
        PredictionSensitivity::Balanced => "balanced",
        PredictionSensitivity::Aggressive => "aggressive",
    };
    let script = match engine.config.decoder.script_mode {
        ScriptMode::Simplified => "simplified",
        ScriptMode::Traditional => "traditional",
        ScriptMode::Both => "both",
    };
    let layout = match pm.layout {
        PopupLayout::Horizontal => "horizontal",
        PopupLayout::Vertical => "vertical",
    };
    let theme = match pm.theme {
        PopupTheme::Auto => "auto",
        PopupTheme::Dark => "dark",
        PopupTheme::Light => "light",
    };
    let font_size = match pm.font_size {
        PopupFontSize::Small => "small",
        PopupFontSize::Medium => "medium",
        PopupFontSize::Large => "large",
    };
    let fz = engine.config.decoder.fuzzy;
    let notified = escape_json_str(last_notified_version.unwrap_or(""));
    let apps_csv = escape_json_str(&english_apps.join(","));
    format!(
        "{{\
\"pred_enabled\":{},\
\"pred_sensitivity\":\"{}\",\
\"smart_spacing\":{},\
\"smart_punct\":{},\
\"trad_corner_quotes\":{},\
\"inline_preview\":{},\
\"emoji_candidates\":{},\
\"expressive_helpers\":{},\
\"page_size\":{},\
\"shift_toggle\":{},\
\"default_en_in_code\":{},\
\"english_apps\":\"{}\",\
\"script_mode\":\"{}\",\
\"fuzzy_z_zh\":{},\
\"fuzzy_c_ch\":{},\
\"fuzzy_s_sh\":{},\
\"fuzzy_n_l\":{},\
\"fuzzy_f_h\":{},\
\"fuzzy_r_l\":{},\
\"fuzzy_an_ang\":{},\
\"fuzzy_en_eng\":{},\
\"fuzzy_in_ing\":{},\
\"popup_layout\":\"{}\",\
\"popup_theme\":\"{}\",\
\"popup_font_size\":\"{}\",\
\"auto_check_updates\":{},\
\"last_notified_version\":\"{}\"\
}}\n",
        engine.config.prediction.enabled,
        sens,
        engine.config.decoder.smart_spacing,
        engine.config.smart_punctuation,
        engine.config.traditional_corner_quotes,
        engine.config.inline_preview,
        engine.config.decoder.emoji_candidates,
        engine.config.decoder.expressive_helpers,
        engine.config.page_size.clamp(5, 9),
        shift_toggle,
        default_en_in_code,
        apps_csv,
        script,
        fz.z_zh,
        fz.c_ch,
        fz.s_sh,
        fz.n_l,
        fz.f_h,
        fz.r_l,
        fz.an_ang,
        fz.en_eng,
        fz.in_ing,
        layout,
        theme,
        font_size,
        auto_check_updates,
        notified,
    )
}

/// Spawn the background Named Pipe listener thread (per-Windows-session scoped & local-only).
pub fn spawn_pipe_server(
    shared: Arc<Mutex<SharedDaemonState>>,
    popup_model: Arc<Mutex<PopupModel>>,
    notify_ui: Arc<dyn Fn() + Send + Sync>,
    show_menu: Arc<dyn Fn(i32, i32) + Send + Sync>,
    open_settings: Arc<dyn Fn() + Send + Sync>,
) {
    thread::spawn(move || {
        let pipe_name = current_session_pipe_name();
        let pipe_wide: Vec<u16> = pipe_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        loop {
            let handle = match create_appcontainer_pipe(&pipe_wide) {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("[ime-daemon] CreateNamedPipeW failed: {e}");
                    thread::sleep(std::time::Duration::from_millis(250));
                    continue;
                }
            };

            let connected = unsafe { ConnectNamedPipe(handle, None) };
            if connected.is_err() {
                let err = windows::core::Error::from_win32();
                if err.code().0 as u32 != 0x80070217 {
                    unsafe {
                        let _ = CloseHandle(handle);
                    }
                    continue;
                }
            }

            let shared_c = shared.clone();
            let popup_c = popup_model.clone();
            let notify_c = notify_ui.clone();
            let menu_c = show_menu.clone();
            let settings_c = open_settings.clone();
            let raw_handle = handle.0 as usize;

            thread::spawn(move || {
                let h = HANDLE(raw_handle as *mut _);
                handle_client_connection(h, shared_c, popup_c, notify_c, menu_c, settings_c);
                unsafe {
                    let _ = DisconnectNamedPipe(h);
                    let _ = CloseHandle(h);
                }
            });
        }
    });
}

fn current_user_sid_string() -> Option<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        if needed == 0 {
            let _ = CloseHandle(token);
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr() as *mut _),
            needed,
            &mut needed,
        );
        let _ = CloseHandle(token);
        ok.ok()?;
        let tu = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut sid_pwstr = PWSTR::null();
        ConvertSidToStringSidW(tu.User.Sid, &mut sid_pwstr).ok()?;
        let res = sid_pwstr.to_string().ok();
        let _ = LocalFree(HLOCAL(sid_pwstr.0 as *mut _));
        res
    }
}

fn create_appcontainer_pipe(pipe_wide: &[u16]) -> windows::core::Result<HANDLE> {
    let user_ace = match current_user_sid_string() {
        Some(sid) => format!("(A;;GRGW;;;{sid})"),
        None => "(A;;GRGW;;;AU)".to_string(),
    };
    let sddl_str = format!("D:(A;;GRGW;;;SY)(A;;GRGW;;;BA){user_ace}(A;;GRGW;;;AC)S:(ML;;NW;;;LW)");
    let sddl_wide: Vec<u16> = sddl_str.encode_utf16().chain(std::iter::once(0)).collect();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_wide.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )?;
    }

    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };

    let result = unsafe {
        CreateNamedPipeW(
            PCWSTR(pipe_wide.as_ptr()),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            16 * 1024,
            16 * 1024,
            0,
            Some(&sa),
        )
    };

    unsafe {
        let _ = LocalFree(HLOCAL(sd.0));
    }

    let handle = result;
    if handle.is_invalid() {
        Err(windows::core::Error::from_win32())
    } else {
        Ok(handle)
    }
}

fn handle_client_connection(
    handle: HANDLE,
    shared: Arc<Mutex<SharedDaemonState>>,
    popup_model: Arc<Mutex<PopupModel>>,
    notify_ui: Arc<dyn Fn() + Send + Sync>,
    show_menu: Arc<dyn Fn(i32, i32) + Send + Sync>,
    open_settings: Arc<dyn Fn() + Send + Sync>,
) {
    let mut reader = PipeStream { handle };
    loop {
        let req = match ClientRequest::decode(&mut reader) {
            Ok(r) => r,
            Err(_) => break,
        };

        let resp = process_request(
            req,
            &shared,
            &popup_model,
            &notify_ui,
            &show_menu,
            &open_settings,
        );
        if let Ok(frame) = resp.encode() {
            if write_all_pipe(handle, &frame).is_err() {
                break;
            }
        }
    }
}

fn process_request(
    req: ClientRequest,
    shared: &Arc<Mutex<SharedDaemonState>>,
    popup_model: &Arc<Mutex<PopupModel>>,
    notify_ui: &Arc<dyn Fn() + Send + Sync>,
    show_menu: &Arc<dyn Fn(i32, i32) + Send + Sync>,
    open_settings: &Arc<dyn Fn() + Send + Sync>,
) -> DaemonResponse {
    match req {
        ClientRequest::Ping => DaemonResponse::Pong,
        ClientRequest::ShowMenu { x, y } => {
            show_menu(x, y);
            DaemonResponse::Pong
        }
        ClientRequest::OpenSettings => {
            open_settings();
            DaemonResponse::Pong
        }
        ClientRequest::QueryConfig => {
            let mut st = lock_or_recover(shared);
            st.maybe_hot_reload(popup_model);
            DaemonResponse::Config {
                smart_punctuation: st.engine.config.smart_punctuation,
                shift_toggle: st.shift_toggle,
                default_en_in_code: st.default_en_in_code,
                auto_english_for_app: false,
                inline_preview: st.engine.config.inline_preview,
            }
        }
        ClientRequest::ToggleSmartPunct { session_id } => {
            let (smart_punct, shift_toggle, default_en_in_code, inline_preview) = {
                let mut st = lock_or_recover(shared);
                st.activate_session(session_id);
                st.engine.config.smart_punctuation = !st.engine.config.smart_punctuation;
                (
                    st.engine.config.smart_punctuation,
                    st.shift_toggle,
                    st.default_en_in_code,
                    st.engine.config.inline_preview,
                )
            };
            persist_current_settings(shared, popup_model);
            show_hud_toast(
                shared,
                popup_model,
                notify_ui,
                Some(session_id),
                if smart_punct { "标点 。" } else { "标点 ." },
                HudStyle::Info,
            );
            DaemonResponse::Config {
                smart_punctuation: smart_punct,
                shift_toggle,
                default_en_in_code,
                auto_english_for_app: false,
                inline_preview,
            }
        }
        ClientRequest::ShowModeHud { session_id, label } => {
            let style = if label.contains('英') {
                HudStyle::English
            } else if label.contains('中') {
                HudStyle::Chinese
            } else {
                HudStyle::Info
            };
            show_hud_toast(shared, popup_model, notify_ui, Some(session_id), label, style);
            DaemonResponse::Pong
        }
        ClientRequest::SurroundingText {
            session_id,
            text_before_caret,
        } => {
            let mut st = lock_or_recover(shared);
            if st.active_session_id.is_none() || st.active_session_id == Some(session_id) {
                st.activate_session(session_id);
                st.engine.set_surrounding_text(&text_before_caret);
            }
            DaemonResponse::Pong
        }
        ClientRequest::RegisterCallbackHwnd { session_id, hwnd } => {
            let mut st = lock_or_recover(shared);
            if hwnd == 0 {
                st.callback_hwnd_by_session.remove(&session_id);
            } else {
                st.callback_hwnd_by_session.insert(session_id, hwnd);
            }
            DaemonResponse::Pong
        }
        ClientRequest::SelectCandidate { session_id, index } => {
            let (outcome, caret, smart_punct, page_size) = {
                let mut st = lock_or_recover(shared);
                st.activate_session(session_id);
                st.maybe_hot_reload(popup_model);
                let outcome = st.engine.handle_key(KeyInput::SelectCandidate(index as usize));
                if outcome.commit.is_some() {
                    st.maybe_persist_memory();
                }
                let caret = caret_for_session_or_live(&st, Some(session_id));
                (
                    outcome,
                    caret,
                    st.engine.config.smart_punctuation,
                    st.engine.config.page_size,
                )
            };
            apply_outcome_to_popup_and_respond(
                outcome,
                caret,
                smart_punct,
                page_size,
                popup_model,
                notify_ui,
            )
        }
        ClientRequest::FocusChanged {
            session_id,
            process_name,
            is_password_field,
        } => {
            let (smart_punct, shift_toggle, default_en_in_code, auto_en, inline_preview) = {
                let mut st = lock_or_recover(shared);
                st.activate_session(session_id);
                st.maybe_hot_reload(popup_model);
                let auto_en = st.should_auto_english_for_process(&process_name);
                st.engine.set_process_name(&process_name, is_password_field);
                st.engine.reset_context();
                (
                    st.engine.config.smart_punctuation,
                    st.shift_toggle,
                    st.default_en_in_code,
                    auto_en,
                    st.engine.config.inline_preview,
                )
            };
            {
                let mut pm = lock_or_recover(popup_model);
                pm.visible = false;
                pm.preedit.clear();
                pm.candidates.clear();
            }
            notify_ui();
            DaemonResponse::Config {
                smart_punctuation: smart_punct,
                shift_toggle,
                default_en_in_code,
                auto_english_for_app: auto_en,
                inline_preview,
            }
        }
        ClientRequest::CaretRect {
            session_id,
            x,
            y,
            width,
            height,
        } => {
            let is_active = {
                let mut st = lock_or_recover(shared);
                st.caret_by_session
                    .insert(session_id, (x, y, width.max(1), height.clamp(12, 120)));
                st.active_session_id.is_none() || st.active_session_id == Some(session_id)
            };
            if is_active {
                {
                    let mut pm = lock_or_recover(popup_model);
                    pm.caret_x = x;
                    pm.caret_y = y;
                    pm.caret_h = height.clamp(12, 120);
                }
                notify_ui();
            }
            DaemonResponse::Pong
        }
        ClientRequest::ResetSession { session_id } => {
            let is_active = {
                let mut st = lock_or_recover(shared);
                if st.active_session_id == Some(session_id) {
                    st.engine.reset_context();
                    true
                } else {
                    st.sessions.remove(&session_id);
                    st.caret_by_session.remove(&session_id);
                    st.callback_hwnd_by_session.remove(&session_id);
                    false
                }
            };
            if is_active {
                {
                    let mut pm = lock_or_recover(popup_model);
                    pm.visible = false;
                    pm.preedit.clear();
                    pm.candidates.clear();
                }
                notify_ui();
            }
            DaemonResponse::Pong
        }
        ClientRequest::KeyEvent {
            session_id,
            vk_code,
            ch,
            modifiers,
        } => {
            let (layout, in_pred_mode) = {
                let pm = lock_or_recover(popup_model);
                (pm.layout, pm.prediction_mode && pm.visible)
            };
            let (outcome, caret, smart_punct, page_size, toggled_pred) = {
                let mut st = lock_or_recover(shared);
                st.activate_session(session_id);
                st.maybe_hot_reload(popup_model);
                let is_composing = st.engine.is_composing();
                let sp = st.engine.config.smart_punctuation;
                let Some(key_input) =
                    map_win_key(vk_code, ch, modifiers, is_composing, in_pred_mode, layout)
                else {
                    return DaemonResponse::Action {
                        consumed: false,
                        commit_text: None,
                        preedit: String::new(),
                        preedit_cursor_chars: 0,
                        inline_text: None,
                        ghost_preview: None,
                        prediction_mode: false,
                        smart_punctuation: sp,
                        candidates: Vec::new(),
                    };
                };
                let is_pred_toggle = matches!(key_input, KeyInput::ToggleProactivePrediction);
                let outcome = st.engine.handle_key(key_input);
                if outcome.commit.is_some() {
                    st.maybe_persist_memory();
                }
                let caret = caret_for_session_or_live(&st, Some(session_id));
                let toggled_pred = is_pred_toggle.then_some(st.engine.config.prediction.enabled);
                (
                    outcome,
                    caret,
                    st.engine.config.smart_punctuation,
                    st.engine.config.page_size,
                    toggled_pred,
                )
            };

            let resp = apply_outcome_to_popup_and_respond(
                outcome,
                caret,
                smart_punct,
                page_size,
                popup_model,
                notify_ui,
            );
            if let Some(now_enabled) = toggled_pred {
                persist_current_settings(shared, popup_model);
                show_hud_toast(
                    shared,
                    popup_model,
                    notify_ui,
                    Some(session_id),
                    if now_enabled { "联想 开" } else { "联想 关" },
                    HudStyle::Info,
                );
            }
            resp
        }
    }
}

fn outcome_to_candidate_views(outcome: &EngineOutcome) -> Vec<CandidateView> {
    outcome
        .candidates
        .iter()
        .map(|c| CandidateView {
            text: c.text.clone(),
            hint: if !c.hint.is_empty() {
                c.hint.clone()
            } else if c.is_prediction {
                format!("{:.0}%", c.score * 100.0)
            } else {
                String::new()
            },
            is_prediction: c.is_prediction,
            is_english: c.lang == TokenLang::English,
        })
        .collect()
}

fn apply_outcome_to_popup_and_respond(
    outcome: EngineOutcome,
    caret: (i32, i32, i32, i32),
    smart_punctuation: bool,
    page_size: usize,
    popup_model: &Arc<Mutex<PopupModel>>,
    notify_ui: &Arc<dyn Fn() + Send + Sync>,
) -> DaemonResponse {
    let candidates = outcome_to_candidate_views(&outcome);
    {
        let mut pm = lock_or_recover(popup_model);
        pm.caret_x = caret.0;
        pm.caret_y = caret.1;
        pm.caret_h = caret.3;
        pm.preedit = outcome.preedit.clone();
        pm.preedit_cursor_chars = outcome.preedit_cursor_chars;
        pm.locked_prefix_chars = outcome.locked_prefix_chars;
        pm.ghost_preview = outcome.ghost_preview.clone();
        pm.prediction_mode = outcome.prediction_mode;
        pm.page_index = outcome.page_index;
        pm.selected_index = outcome.selected_index;
        pm.total_pages = outcome.total_pages;
        pm.page_size = page_size.clamp(5, 9);
        pm.candidates = candidates.clone();
        pm.visible = !pm.preedit.is_empty() || !pm.candidates.is_empty();
        if pm.visible {
            pm.hud_label = None;
            pm.hud_expires_at = None;
        }
    }
    notify_ui();

    DaemonResponse::Action {
        consumed: outcome.consumed,
        commit_text: outcome.commit,
        preedit: outcome.preedit,
        preedit_cursor_chars: outcome.preedit_cursor_chars as u32,
        inline_text: outcome.inline_text,
        ghost_preview: outcome.ghost_preview,
        prediction_mode: outcome.prediction_mode,
        smart_punctuation,
        candidates,
    }
}

/// Flip the active candidate page directly inside `ime-daemon` when clicking `‹` / `›` or
/// scrolling the mouse wheel over the popup — zero `SendInput`, 100% immune to UIPI!
pub fn flip_active_page(
    shared: &Arc<Mutex<SharedDaemonState>>,
    popup_model: &Arc<Mutex<PopupModel>>,
    next: bool,
) -> bool {
    let outcome = {
        let mut st = lock_or_recover(shared);
        if !st.engine.is_composing() {
            return false;
        }
        let key = if next {
            KeyInput::PageNext
        } else {
            KeyInput::PagePrev
        };
        st.engine.handle_key(key)
    };
    let candidates = outcome_to_candidate_views(&outcome);
    {
        let mut pm = lock_or_recover(popup_model);
        pm.preedit = outcome.preedit;
        pm.preedit_cursor_chars = outcome.preedit_cursor_chars;
        pm.locked_prefix_chars = outcome.locked_prefix_chars;
        pm.ghost_preview = outcome.ghost_preview;
        pm.prediction_mode = outcome.prediction_mode;
        pm.page_index = outcome.page_index;
        pm.selected_index = outcome.selected_index;
        pm.total_pages = outcome.total_pages;
        pm.candidates = candidates;
        pm.visible = !pm.preedit.is_empty() || !pm.candidates.is_empty();
    }
    true
}

/// Ban a specific visible candidate slot directly inside `ime-daemon` (from popup right-click menu).
pub fn ban_active_candidate_slot(
    shared: &Arc<Mutex<SharedDaemonState>>,
    popup_model: &Arc<Mutex<PopupModel>>,
    slot: usize,
    fallback_text: &str,
) -> bool {
    let outcome = {
        let mut st = lock_or_recover(shared);
        let outcome = st.engine.handle_key(KeyInput::BanSlot(slot));
        // If focus loss reset the active composition while the context menu was open,
        // `BanSlot(slot)` won't see the candidate anymore — still ban `fallback_text` directly!
        if !fallback_text.is_empty() && !st.engine.memory.is_banned(fallback_text) {
            st.engine.memory.ban_candidate(fallback_text);
        }
        st.save_memory_now();
        outcome
    };
    let candidates = outcome_to_candidate_views(&outcome);
    {
        let mut pm = lock_or_recover(popup_model);
        pm.preedit = outcome.preedit;
        pm.preedit_cursor_chars = outcome.preedit_cursor_chars;
        pm.locked_prefix_chars = outcome.locked_prefix_chars;
        pm.ghost_preview = outcome.ghost_preview;
        pm.prediction_mode = outcome.prediction_mode;
        pm.page_index = outcome.page_index;
        pm.selected_index = outcome.selected_index;
        pm.total_pages = outcome.total_pages;
        pm.candidates = candidates;
        pm.visible = !pm.preedit.is_empty() || !pm.candidates.is_empty();
    }
    true
}

pub fn map_win_key(
    vk: u16,
    ch: Option<char>,
    modifiers: u8,
    is_composing: bool,
    in_prediction_mode: bool,
    layout: PopupLayout,
) -> Option<KeyInput> {
    let ctrl = (modifiers & 1) != 0;
    let shift = (modifiers & 2) != 0;
    let alt = (modifiers & 4) != 0;

    if alt {
        return None;
    }

    // Ctrl+Shift+P -> Quick-toggle Proactive Post-Commit Auto-Prediction
    if ctrl && shift && vk == 0x50 {
        return Some(KeyInput::ToggleProactivePrediction);
    }
    // Ctrl+Delete -> Permanently ban highlighted candidate/prediction
    if ctrl && vk == 0x2E {
        return Some(KeyInput::BanCandidate(0));
    }
    // Ctrl+Left / Ctrl+Right -> Move editing cursor inside active preedit buffer!
    if ctrl && !shift && is_composing {
        if vk == 0x25 {
            return Some(KeyInput::CursorLeft);
        }
        if vk == 0x27 {
            return Some(KeyInput::CursorRight);
        }
    }
    if ctrl {
        return None;
    }

    match vk {
        0x20 => Some(KeyInput::Space),
        0x09 => Some(KeyInput::Tab),
        0x0D => Some(KeyInput::Enter),
        0x08 => Some(KeyInput::Backspace),
        0x1B => Some(KeyInput::Escape),
        // Home (0x24) / End (0x23) / Delete (0x2E) edit inside active preedit buffer!
        0x24 if is_composing && !shift => Some(KeyInput::CursorHome),
        0x23 if is_composing && !shift => Some(KeyInput::CursorEnd),
        0x2E if is_composing && !shift => Some(KeyInput::Delete),
        // `-` / `PageUp` and `=` / `PageDown` always page through candidates
        0xBB | 0x22 if is_composing && !shift => Some(KeyInput::PageNext),
        0xBD | 0x21 if is_composing && !shift => Some(KeyInput::PagePrev),
        // Layout-aware arrows while composing:
        // Horizontal -> Left/Right select item, Up/Down flip page
        // Vertical   -> Up/Down select item, Left/Right flip page!
        0x27 if is_composing && !shift => Some(match layout {
            PopupLayout::Horizontal => KeyInput::SelectNext,
            PopupLayout::Vertical => KeyInput::PageNext,
        }),
        0x25 if is_composing && !shift => Some(match layout {
            PopupLayout::Horizontal => KeyInput::SelectPrev,
            PopupLayout::Vertical => KeyInput::PagePrev,
        }),
        0x28 if is_composing && !shift => Some(match layout {
            PopupLayout::Horizontal => KeyInput::PageNext,
            PopupLayout::Vertical => KeyInput::SelectNext,
        }),
        0x26 if is_composing && !shift => Some(match layout {
            PopupLayout::Horizontal => KeyInput::PagePrev,
            PopupLayout::Vertical => KeyInput::SelectPrev,
        }),
        // Proactive prediction mode: Left/Right move highlight across predictions
        0x27 if in_prediction_mode && !shift => Some(KeyInput::SelectNext),
        0x25 if in_prediction_mode && !shift => Some(KeyInput::SelectPrev),
        0x30..=0x39 if !shift => Some(KeyInput::Digit((vk - 0x30) as u8)),
        _ => ch.map(KeyInput::Char),
    }
}

struct PipeStream {
    handle: HANDLE,
}

impl io::Read for PipeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut read_bytes = 0u32;
        let res = unsafe { ReadFile(self.handle, Some(buf), Some(&mut read_bytes), None) };
        match res {
            Ok(()) if read_bytes > 0 => Ok(read_bytes as usize),
            _ => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "pipe closed")),
        }
    }
}

fn write_all_pipe(handle: HANDLE, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        let mut written = 0u32;
        unsafe {
            WriteFile(handle, Some(data), Some(&mut written), None)
                .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e.to_string()))?;
        }
        data = &data[written as usize..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ime_core::EngineConfig;

    fn dummy_shared() -> Arc<Mutex<SharedDaemonState>> {
        Arc::new(Mutex::new(SharedDaemonState {
            engine: ImeEngine::with_builtin_seed(EngineConfig::default()),
            active_session_id: None,
            sessions: HashMap::new(),
            caret_by_session: HashMap::new(),
            callback_hwnd_by_session: HashMap::new(),
            settings_path: PathBuf::from("nonexistent_settings.json"),
            memory_path: PathBuf::from("nonexistent_memory.ime-mem"),
            last_settings_mtime: None,
            last_memory_mtime: None,
            last_reload_check: Instant::now(),
            commits_since_save: 0,
            auto_check_updates: true,
            last_notified_version: None,
            shift_toggle: true,
            default_en_in_code: false,
            english_apps: Vec::new(),
        }))
    }

    #[test]
    fn settings_json_roundtrips_all_options() {
        let mut eng = ImeEngine::empty(EngineConfig::default());
        eng.config.prediction.enabled = false;
        eng.config.prediction.sensitivity = PredictionSensitivity::Aggressive;
        eng.config.decoder.smart_spacing = false;
        eng.config.smart_punctuation = false;
        eng.config.traditional_corner_quotes = false;
        eng.config.inline_preview = true;
        eng.config.decoder.emoji_candidates = false;
        eng.config.decoder.expressive_helpers = false;
        eng.config.page_size = 8;
        eng.config.decoder.script_mode = ScriptMode::Traditional;
        eng.config.decoder.fuzzy.z_zh = true;
        eng.config.decoder.fuzzy.n_l = true;
        eng.config.decoder.fuzzy.in_ing = true;

        let mut pm = PopupModel::default();
        pm.layout = PopupLayout::Vertical;
        pm.theme = PopupTheme::Light;
        pm.font_size = PopupFontSize::Large;
        pm.page_size = 8;

        let apps = vec!["blender.exe".to_string(), "vim.exe".to_string()];
        let json = serialize_settings_json(&eng, &pm, false, Some("0.9.0"), false, true, &apps);

        let mut eng2 = ImeEngine::empty(EngineConfig::default());
        let mut pm2 = PopupModel::default();
        apply_settings_json(&mut eng2, Some(&mut pm2), &json);
        let (auto_chk, notified) = parse_updater_settings_json(&json);
        let (shift_tog, def_en) = parse_input_behavior_settings_json(&json);
        let apps2 = parse_english_apps_json(&json);

        assert!(!eng2.config.prediction.enabled);
        assert_eq!(eng2.config.prediction.sensitivity, PredictionSensitivity::Aggressive);
        assert!(!eng2.config.decoder.smart_spacing);
        assert!(!eng2.config.smart_punctuation);
        assert!(!eng2.config.traditional_corner_quotes);
        assert!(eng2.config.inline_preview);
        assert!(!eng2.config.decoder.emoji_candidates);
        assert!(!eng2.config.decoder.expressive_helpers);
        assert_eq!(eng2.config.page_size, 8);
        assert_eq!(pm2.page_size, 8);
        assert_eq!(eng2.config.decoder.script_mode, ScriptMode::Traditional);
        assert!(eng2.config.decoder.fuzzy.z_zh);
        assert!(!eng2.config.decoder.fuzzy.c_ch);
        assert!(eng2.config.decoder.fuzzy.n_l);
        assert!(eng2.config.decoder.fuzzy.in_ing);
        assert_eq!(pm2.layout, PopupLayout::Vertical);
        assert_eq!(pm2.theme, PopupTheme::Light);
        assert_eq!(pm2.font_size, PopupFontSize::Large);
        assert!(!auto_chk);
        assert_eq!(notified.as_deref(), Some("0.9.0"));
        assert!(!shift_tog);
        assert!(def_en);
        assert_eq!(apps2, apps);

        // Pretty-printed hand-edited JSON MUST also parse identically!
        let pretty = "{\n  \"smart_punct\": false,\n  \"page_size\": 7,\n  \"fuzzy_f_h\": true,\n  \"default_en_in_code\": true\n}";
        let mut eng3 = ImeEngine::empty(EngineConfig::default());
        apply_settings_json(&mut eng3, None, pretty);
        assert!(!eng3.config.smart_punctuation);
        assert_eq!(eng3.config.page_size, 7);
        assert!(eng3.config.decoder.fuzzy.f_h);
        assert_eq!(parse_input_behavior_settings_json(pretty), (true, true));
    }

    #[test]
    fn vertical_and_horizontal_layouts_map_arrows_intuitively() {
        // Horizontal: Left/Right select, Up/Down page
        assert_eq!(
            map_win_key(0x27, None, 0, true, false, PopupLayout::Horizontal),
            Some(KeyInput::SelectNext)
        );
        assert_eq!(
            map_win_key(0x28, None, 0, true, false, PopupLayout::Horizontal),
            Some(KeyInput::PageNext)
        );
        // Vertical: Up/Down select, Left/Right page!
        assert_eq!(
            map_win_key(0x28, None, 0, true, false, PopupLayout::Vertical),
            Some(KeyInput::SelectNext)
        );
        assert_eq!(
            map_win_key(0x26, None, 0, true, false, PopupLayout::Vertical),
            Some(KeyInput::SelectPrev)
        );
        assert_eq!(
            map_win_key(0x27, None, 0, true, false, PopupLayout::Vertical),
            Some(KeyInput::PageNext)
        );
        assert_eq!(
            map_win_key(0x25, None, 0, true, false, PopupLayout::Vertical),
            Some(KeyInput::PagePrev)
        );
    }

    #[test]
    fn stale_reset_session_does_not_clobber_active_window() {
        let shared = dummy_shared();
        let popup = Arc::new(Mutex::new(PopupModel::default()));
        let noop_ui: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let noop_menu: Arc<dyn Fn(i32, i32) + Send + Sync> = Arc::new(|_, _| {});
        let noop_settings: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        let _ = process_request(
            ClientRequest::FocusChanged {
                session_id: 101,
                process_name: "notepad.exe".into(),
                is_password_field: false,
            },
            &shared,
            &popup,
            &noop_ui,
            &noop_menu,
            &noop_settings,
        );
        for (vk, ch) in [(0x57, 'w'), (0x4F, 'o')] {
            let _ = process_request(
                ClientRequest::KeyEvent {
                    session_id: 101,
                    vk_code: vk,
                    ch: Some(ch),
                    modifiers: 0,
                },
                &shared,
                &popup,
                &noop_ui,
                &noop_menu,
                &noop_settings,
            );
        }

        let _ = process_request(
            ClientRequest::FocusChanged {
                session_id: 202,
                process_name: "Code.exe".into(),
                is_password_field: false,
            },
            &shared,
            &popup,
            &noop_ui,
            &noop_menu,
            &noop_settings,
        );
        for (vk, ch) in [(0x4E, 'n'), (0x49, 'i')] {
            let _ = process_request(
                ClientRequest::KeyEvent {
                    session_id: 202,
                    vk_code: vk,
                    ch: Some(ch),
                    modifiers: 0,
                },
                &shared,
                &popup,
                &noop_ui,
                &noop_menu,
                &noop_settings,
            );
        }
        assert!(popup.lock().unwrap().visible);
        assert_eq!(shared.lock().unwrap().engine.raw_buffer(), "ni");

        let _ = process_request(
            ClientRequest::ResetSession { session_id: 101 },
            &shared,
            &popup,
            &noop_ui,
            &noop_menu,
            &noop_settings,
        );

        assert!(popup.lock().unwrap().visible);
        assert_eq!(shared.lock().unwrap().engine.raw_buffer(), "ni");
        assert!(!shared.lock().unwrap().sessions.contains_key(&101));
    }

    #[test]
    fn direct_select_candidate_and_page_flip_work_without_sendinput() {
        let shared = dummy_shared();
        let popup = Arc::new(Mutex::new(PopupModel::default()));
        let noop_ui: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let noop_menu: Arc<dyn Fn(i32, i32) + Send + Sync> = Arc::new(|_, _| {});
        let noop_settings: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        let sid = 777u64;
        let _ = process_request(
            ClientRequest::FocusChanged {
                session_id: sid,
                process_name: "WindowsTerminal.exe".into(),
                is_password_field: false,
            },
            &shared,
            &popup,
            &noop_ui,
            &noop_menu,
            &noop_settings,
        );
        let _ = process_request(
            ClientRequest::RegisterCallbackHwnd {
                session_id: sid,
                hwnd: 0x123456,
            },
            &shared,
            &popup,
            &noop_ui,
            &noop_menu,
            &noop_settings,
        );
        assert_eq!(shared.lock().unwrap().active_notify_hwnd(), Some(0x123456));

        for (vk, ch) in [(0x53, 's'), (0x48, 'h'), (0x49, 'i')] {
            let _ = process_request(
                ClientRequest::KeyEvent {
                    session_id: sid,
                    vk_code: vk,
                    ch: Some(ch),
                    modifiers: 0,
                },
                &shared,
                &popup,
                &noop_ui,
                &noop_menu,
                &noop_settings,
            );
        }
        if popup.lock().unwrap().total_pages > 1 {
            assert!(flip_active_page(&shared, &popup, true));
            assert_eq!(popup.lock().unwrap().page_index, 1);
            assert!(flip_active_page(&shared, &popup, false));
            assert_eq!(popup.lock().unwrap().page_index, 0);
        }

        let _ = process_request(
            ClientRequest::ResetSession { session_id: sid },
            &shared,
            &popup,
            &noop_ui,
            &noop_menu,
            &noop_settings,
        );
        for (vk, ch) in [(0x55, 'u'), (0x34, '4'), (0x45, 'e'), (0x32, '2'), (0x44, 'd')] {
            let _ = process_request(
                ClientRequest::KeyEvent {
                    session_id: sid,
                    vk_code: vk,
                    ch: Some(ch),
                    modifiers: 0,
                },
                &shared,
                &popup,
                &noop_ui,
                &noop_menu,
                &noop_settings,
            );
        }
        let resp = process_request(
            ClientRequest::SelectCandidate {
                session_id: sid,
                index: 0,
            },
            &shared,
            &popup,
            &noop_ui,
            &noop_menu,
            &noop_settings,
        );
        match resp {
            DaemonResponse::Action {
                consumed,
                commit_text,
                ..
            } => {
                assert!(consumed);
                assert_eq!(commit_text.as_deref(), Some("中"));
            }
            other => panic!("unexpected response: {other:?}"),
        }
    }
}
