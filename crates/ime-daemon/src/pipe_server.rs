//! Out-of-process Windows Named Pipe IPC server with AppContainer-compatible DACL
//! (`S-1-15-2-1` / `AC`) so sandboxed UWP apps, Windows Search, Edge, Chrome, and Win32
//! apps can all communicate seamlessly with `ime-daemon.exe`.

use std::collections::HashMap;
use std::io::{self, Cursor};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use ime_core::lattice::TokenLang;
use ime_core::memory::PersonalMemory;
use ime_core::predictor::PredictionSensitivity;
use ime_core::script::ScriptMode;
use ime_core::{EngineOutcome, ImeEngine, KeyInput, SessionState};
use ime_ipc::{CandidateView, ClientRequest, DaemonResponse, DEFAULT_PIPE_NAME};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    ReadFile, WriteFile, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};

use crate::popup::{PopupFontSize, PopupLayout, PopupModel, PopupTheme};

pub struct SharedDaemonState {
    pub engine: ImeEngine,
    pub active_session_id: Option<u64>,
    pub sessions: HashMap<u64, SessionState>,
    pub caret_by_session: HashMap<u64, (i32, i32)>,
    pub callback_hwnd_by_session: HashMap<u64, u64>,
    pub settings_path: PathBuf,
    pub memory_path: PathBuf,
    pub last_settings_mtime: Option<SystemTime>,
    pub last_memory_mtime: Option<SystemTime>,
    pub last_reload_check: Instant,
    pub commits_since_save: usize,
    pub auto_check_updates: bool,
    pub last_notified_version: Option<String>,
}

impl SharedDaemonState {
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
                        let mut pm = popup_model.lock().unwrap();
                        apply_settings_json(&mut self.engine, Some(&mut pm), &text);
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

    pub fn maybe_persist_memory(&mut self) {
        self.commits_since_save += 1;
        if self.commits_since_save >= 20 {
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
    }
}

pub fn apply_settings_json(engine: &mut ImeEngine, popup: Option<&mut PopupModel>, json: &str) {
    if json.contains("\"pred_enabled\":false") {
        engine.config.prediction.enabled = false;
    } else if json.contains("\"pred_enabled\":true") {
        engine.config.prediction.enabled = true;
    }
    if json.contains("\"pred_sensitivity\":\"off\"") {
        engine.config.prediction.sensitivity = PredictionSensitivity::Off;
    } else if json.contains("\"pred_sensitivity\":\"conservative\"") {
        engine.config.prediction.sensitivity = PredictionSensitivity::Conservative;
    } else if json.contains("\"pred_sensitivity\":\"balanced\"") {
        engine.config.prediction.sensitivity = PredictionSensitivity::Balanced;
    } else if json.contains("\"pred_sensitivity\":\"aggressive\"") {
        engine.config.prediction.sensitivity = PredictionSensitivity::Aggressive;
    }
    if json.contains("\"smart_spacing\":false") {
        engine.config.decoder.smart_spacing = false;
        engine.config.prediction.smart_spacing = false;
    } else if json.contains("\"smart_spacing\":true") {
        engine.config.decoder.smart_spacing = true;
        engine.config.prediction.smart_spacing = true;
    }
    if json.contains("\"smart_punct\":false") {
        engine.config.smart_punctuation = false;
    } else if json.contains("\"smart_punct\":true") {
        engine.config.smart_punctuation = true;
    }
    if json.contains("\"script_mode\":\"traditional\"") {
        engine.config.decoder.script_mode = ScriptMode::Traditional;
    } else if json.contains("\"script_mode\":\"both\"") {
        engine.config.decoder.script_mode = ScriptMode::Both;
    } else if json.contains("\"script_mode\":\"simplified\"") {
        engine.config.decoder.script_mode = ScriptMode::Simplified;
    }

    // Smart Fuzzy Pinyin toggles
    let parse_bool = |key: &str, current: bool| -> bool {
        if json.contains(&format!("\"{key}\":true")) {
            true
        } else if json.contains(&format!("\"{key}\":false")) {
            false
        } else {
            current
        }
    };
    let fz = &mut engine.config.decoder.fuzzy;
    fz.z_zh = parse_bool("fuzzy_z_zh", fz.z_zh);
    fz.c_ch = parse_bool("fuzzy_c_ch", fz.c_ch);
    fz.s_sh = parse_bool("fuzzy_s_sh", fz.s_sh);
    fz.n_l = parse_bool("fuzzy_n_l", fz.n_l);
    fz.an_ang = parse_bool("fuzzy_an_ang", fz.an_ang);
    fz.en_eng = parse_bool("fuzzy_en_eng", fz.en_eng);
    fz.in_ing = parse_bool("fuzzy_in_ing", fz.in_ing);

    // Popup appearance settings (hot-reloaded live!)
    if let Some(pm) = popup {
        if json.contains("\"popup_layout\":\"vertical\"") {
            pm.layout = PopupLayout::Vertical;
        } else if json.contains("\"popup_layout\":\"horizontal\"") {
            pm.layout = PopupLayout::Horizontal;
        }
        if json.contains("\"popup_theme\":\"dark\"") {
            pm.theme = PopupTheme::Dark;
        } else if json.contains("\"popup_theme\":\"light\"") {
            pm.theme = PopupTheme::Light;
        } else if json.contains("\"popup_theme\":\"auto\"") {
            pm.theme = PopupTheme::Auto;
        }
        if json.contains("\"popup_font_size\":\"small\"") {
            pm.font_size = PopupFontSize::Small;
        } else if json.contains("\"popup_font_size\":\"large\"") {
            pm.font_size = PopupFontSize::Large;
        } else if json.contains("\"popup_font_size\":\"medium\"") {
            pm.font_size = PopupFontSize::Medium;
        }
    }
}

/// Parse `auto_check_updates` (defaults to `true`) and `last_notified_version` from `settings.json`.
pub fn parse_updater_settings_json(json: &str) -> (bool, Option<String>) {
    let auto_check = if json.contains("\"auto_check_updates\":false") {
        false
    } else {
        true
    };
    let last_notified = extract_string_field(json, "last_notified_version").filter(|s| !s.is_empty());
    (auto_check, last_notified)
}

fn extract_string_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = json.find(&needle)? + needle.len();
    let end = json[start..].find('"')?;
    Some(json[start..start + end].to_string())
}

/// Serialize active engine + popup + updater preferences to `%APPDATA%\Yelu\settings.json`.
pub fn serialize_settings_json(
    engine: &ImeEngine,
    pm: &PopupModel,
    auto_check_updates: bool,
    last_notified_version: Option<&str>,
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
    let notified = last_notified_version.unwrap_or("");
    format!(
        "{{\
\"pred_enabled\":{},\
\"pred_sensitivity\":\"{}\",\
\"smart_spacing\":{},\
\"smart_punct\":{},\
\"script_mode\":\"{}\",\
\"fuzzy_z_zh\":{},\
\"fuzzy_c_ch\":{},\
\"fuzzy_s_sh\":{},\
\"fuzzy_n_l\":{},\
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
        script,
        fz.z_zh,
        fz.c_ch,
        fz.s_sh,
        fz.n_l,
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

/// Spawn the background Named Pipe listener thread.
pub fn spawn_pipe_server(
    shared: Arc<Mutex<SharedDaemonState>>,
    popup_model: Arc<Mutex<PopupModel>>,
    notify_ui: Arc<dyn Fn() + Send + Sync>,
    show_menu: Arc<dyn Fn(i32, i32) + Send + Sync>,
) {
    thread::spawn(move || {
        let pipe_wide: Vec<u16> = DEFAULT_PIPE_NAME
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

            // Wait for a TSF client (`ime-tsf.dll` inside any app process) to connect.
            let connected = unsafe { ConnectNamedPipe(handle, None) };
            if connected.is_err() {
                // `ERROR_PIPE_CONNECTED` means client connected between Create and Connect — still valid!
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
            let raw_handle = handle.0 as usize;

            thread::spawn(move || {
                let h = HANDLE(raw_handle as *mut _);
                handle_client_connection(h, shared_c, popup_c, notify_c, menu_c);
                unsafe {
                    let _ = DisconnectNamedPipe(h);
                    let _ = CloseHandle(h);
                }
            });
        }
    });
}

fn create_appcontainer_pipe(pipe_wide: &[u16]) -> windows::core::Result<HANDLE> {
    // Allow SYSTEM (SY), Administrators (BA), Authenticated Users (AU), and ALL APPLICATION PACKAGES (AC / UWP),
    // PLUS Low Mandatory Integrity Label (S:(ML;;NW;;;LW)) so UWP/AppContainer/Medium apps can always connect!
    let sddl = w!("D:(A;;GRGW;;;SY)(A;;GRGW;;;BA)(A;;GRGW;;;AU)(A;;GRGW;;;AC)S:(ML;;NW;;;LW)");
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl,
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
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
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
) {
    let mut reader = PipeStream { handle };
    loop {
        let req = match ClientRequest::decode(&mut reader) {
            Ok(r) => r,
            Err(_) => break,
        };

        let resp = process_request(req, &shared, &popup_model, &notify_ui, &show_menu);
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
) -> DaemonResponse {
    match req {
        ClientRequest::Ping => DaemonResponse::Pong,
        ClientRequest::ShowMenu { x, y } => {
            show_menu(x, y);
            DaemonResponse::Pong
        }
        ClientRequest::SurroundingText {
            session_id,
            text_before_caret,
        } => {
            if let Ok(mut st) = shared.lock() {
                if st.active_session_id.is_none() || st.active_session_id == Some(session_id) {
                    st.activate_session(session_id);
                    st.engine.set_surrounding_text(&text_before_caret);
                }
            }
            DaemonResponse::Pong
        }
        ClientRequest::RegisterCallbackHwnd { session_id, hwnd } => {
            if let Ok(mut st) = shared.lock() {
                if hwnd == 0 {
                    st.callback_hwnd_by_session.remove(&session_id);
                } else {
                    st.callback_hwnd_by_session.insert(session_id, hwnd);
                }
            }
            DaemonResponse::Pong
        }
        ClientRequest::SelectCandidate { session_id, index } => {
            let (outcome, caret) = {
                let mut st = shared.lock().unwrap();
                st.activate_session(session_id);
                st.maybe_hot_reload(popup_model);
                let outcome = st.engine.handle_key(KeyInput::SelectCandidate(index as usize));
                if outcome.commit.is_some() {
                    st.maybe_persist_memory();
                }
                let caret = st
                    .caret_by_session
                    .get(&session_id)
                    .copied()
                    .unwrap_or((160, 160));
                (outcome, caret)
            };
            apply_outcome_to_popup_and_respond(outcome, caret, popup_model, notify_ui)
        }
        ClientRequest::FocusChanged {
            session_id,
            process_name,
            is_password_field,
        } => {
            if let Ok(mut st) = shared.lock() {
                st.activate_session(session_id);
                st.engine.set_process_name(&process_name, is_password_field);
                st.engine.reset_context();
            }
            if let Ok(mut pm) = popup_model.lock() {
                pm.visible = false;
                pm.preedit.clear();
                pm.candidates.clear();
            }
            notify_ui();
            DaemonResponse::Pong
        }
        ClientRequest::CaretRect {
            session_id,
            x,
            y,
            width: _,
            height: _,
        } => {
            let is_active = if let Ok(mut st) = shared.lock() {
                st.caret_by_session.insert(session_id, (x, y));
                st.active_session_id.is_none() || st.active_session_id == Some(session_id)
            } else {
                false
            };
            if is_active {
                if let Ok(mut pm) = popup_model.lock() {
                    pm.caret_x = x;
                    pm.caret_y = y;
                }
                notify_ui();
            }
            DaemonResponse::Pong
        }
        ClientRequest::ResetSession { session_id } => {
            let is_active = if let Ok(mut st) = shared.lock() {
                if st.active_session_id == Some(session_id) {
                    st.engine.reset_context();
                    true
                } else {
                    // Stale ResetSession from a backgrounded window: clear ONLY that session
                    // without disrupting the newly focused window's active composition/popup!
                    st.sessions.remove(&session_id);
                    false
                }
            } else {
                false
            };
            if is_active {
                if let Ok(mut pm) = popup_model.lock() {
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
            let (outcome, caret) = {
                let mut st = shared.lock().unwrap();
                st.activate_session(session_id);
                st.maybe_hot_reload(popup_model);
                let is_composing = st.engine.is_composing();
                let Some(key_input) = map_win_key(vk_code, ch, modifiers, is_composing) else {
                    return DaemonResponse::Action {
                        consumed: false,
                        commit_text: None,
                        preedit: String::new(),
                        ghost_preview: None,
                        prediction_mode: false,
                        candidates: Vec::new(),
                    };
                };
                let outcome = st.engine.handle_key(key_input);
                if outcome.commit.is_some() {
                    st.maybe_persist_memory();
                }
                let caret = st.caret_by_session.get(&session_id).copied().unwrap_or((160, 160));
                (outcome, caret)
            };

            apply_outcome_to_popup_and_respond(outcome, caret, popup_model, notify_ui)
        }
    }
}

fn outcome_to_candidate_views(outcome: &EngineOutcome) -> Vec<CandidateView> {
    outcome
        .candidates
        .iter()
        .map(|c| CandidateView {
            text: c.text.clone(),
            hint: if c.is_prediction {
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
    caret: (i32, i32),
    popup_model: &Arc<Mutex<PopupModel>>,
    notify_ui: &Arc<dyn Fn() + Send + Sync>,
) -> DaemonResponse {
    let candidates = outcome_to_candidate_views(&outcome);
    {
        let mut pm = popup_model.lock().unwrap();
        pm.caret_x = caret.0;
        pm.caret_y = caret.1;
        pm.preedit = outcome.preedit.clone();
        pm.ghost_preview = outcome.ghost_preview.clone();
        pm.prediction_mode = outcome.prediction_mode;
        pm.page_index = outcome.page_index;
        pm.selected_index = outcome.selected_index;
        pm.total_pages = outcome.total_pages;
        pm.candidates = candidates.clone();
        pm.visible = !pm.preedit.is_empty() || !pm.candidates.is_empty();
    }
    notify_ui();

    DaemonResponse::Action {
        consumed: outcome.consumed,
        commit_text: outcome.commit,
        preedit: outcome.preedit,
        ghost_preview: outcome.ghost_preview,
        prediction_mode: outcome.prediction_mode,
        candidates,
    }
}

/// Flip the active candidate page directly inside `ime-daemon` when clicking `‹` or `›`
/// in the popup — zero `SendInput`, 100% immune to UIPI in elevated/admin apps!
pub fn flip_active_page(
    shared: &Arc<Mutex<SharedDaemonState>>,
    popup_model: &Arc<Mutex<PopupModel>>,
    next: bool,
) -> bool {
    let outcome = {
        let Ok(mut st) = shared.lock() else {
            return false;
        };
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
    if let Ok(mut pm) = popup_model.lock() {
        pm.preedit = outcome.preedit;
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

fn map_win_key(vk: u16, ch: Option<char>, modifiers: u8, is_composing: bool) -> Option<KeyInput> {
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
    // Ctrl+Delete -> Permanently ban top candidate
    if ctrl && vk == 0x2E {
        return Some(KeyInput::BanCandidate(0));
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
        // `-` / `PageUp` / `Up` and `=` / `PageDown` / `Down` page through all candidates
        0xBB | 0x22 | 0x28 if is_composing && !shift => Some(KeyInput::PageNext),
        0xBD | 0x21 | 0x26 if is_composing && !shift => Some(KeyInput::PagePrev),
        // `Right` / `Left` move candidate selection across candidates and pages
        0x27 if is_composing && !shift => Some(KeyInput::SelectNext),
        0x25 if is_composing && !shift => Some(KeyInput::SelectPrev),
        0x31..=0x39 if !shift => Some(KeyInput::Digit((vk - 0x30) as u8)),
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

#[allow(dead_code)]
fn _unused_cursor(_: Cursor<Vec<u8>>) {}

#[cfg(test)]
mod tests {
    use super::*;
    use ime_core::EngineConfig;

    #[test]
    fn settings_json_roundtrips_all_tray_options() {
        let mut eng = ImeEngine::empty(EngineConfig::default());
        eng.config.prediction.enabled = false;
        eng.config.prediction.sensitivity = PredictionSensitivity::Aggressive;
        eng.config.decoder.smart_spacing = false;
        eng.config.smart_punctuation = false;
        eng.config.decoder.script_mode = ScriptMode::Traditional;
        eng.config.decoder.fuzzy.z_zh = true;
        eng.config.decoder.fuzzy.n_l = true;
        eng.config.decoder.fuzzy.in_ing = true;

        let mut pm = PopupModel::default();
        pm.layout = PopupLayout::Vertical;
        pm.theme = PopupTheme::Light;
        pm.font_size = PopupFontSize::Large;

        let json = serialize_settings_json(&eng, &pm, false, Some("0.7.0"));

        let mut eng2 = ImeEngine::empty(EngineConfig::default());
        let mut pm2 = PopupModel::default();
        apply_settings_json(&mut eng2, Some(&mut pm2), &json);
        let (auto_chk, notified) = parse_updater_settings_json(&json);

        assert!(!eng2.config.prediction.enabled);
        assert_eq!(eng2.config.prediction.sensitivity, PredictionSensitivity::Aggressive);
        assert!(!eng2.config.decoder.smart_spacing);
        assert!(!eng2.config.smart_punctuation);
        assert_eq!(eng2.config.decoder.script_mode, ScriptMode::Traditional);
        assert!(eng2.config.decoder.fuzzy.z_zh);
        assert!(!eng2.config.decoder.fuzzy.c_ch);
        assert!(eng2.config.decoder.fuzzy.n_l);
        assert!(eng2.config.decoder.fuzzy.in_ing);
        assert_eq!(pm2.layout, PopupLayout::Vertical);
        assert_eq!(pm2.theme, PopupTheme::Light);
        assert_eq!(pm2.font_size, PopupFontSize::Large);
        assert!(!auto_chk);
        assert_eq!(notified.as_deref(), Some("0.7.0"));
    }

    #[test]
    fn stale_reset_session_does_not_clobber_active_window() {
        let shared = Arc::new(Mutex::new(SharedDaemonState {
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
        }));
        let popup = Arc::new(Mutex::new(PopupModel::default()));
        let noop_ui: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let noop_menu: Arc<dyn Fn(i32, i32) + Send + Sync> = Arc::new(|_, _| {});

        // App A focuses and starts composing `wo`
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
            );
        }

        // App B focuses and starts composing `ni`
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
            );
        }
        assert!(popup.lock().unwrap().visible);
        assert_eq!(shared.lock().unwrap().engine.raw_buffer(), "ni");

        // Delayed OnKillThreadFocus from App A arrives AFTER App B is already typing!
        let _ = process_request(
            ClientRequest::ResetSession { session_id: 101 },
            &shared,
            &popup,
            &noop_ui,
            &noop_menu,
        );

        // App B's composition and popup MUST remain completely intact!
        assert!(popup.lock().unwrap().visible);
        assert_eq!(shared.lock().unwrap().engine.raw_buffer(), "ni");
        assert!(!shared.lock().unwrap().sessions.contains_key(&101));
    }

    #[test]
    fn direct_select_candidate_and_page_flip_work_without_sendinput() {
        let shared = Arc::new(Mutex::new(SharedDaemonState {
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
        }));
        let popup = Arc::new(Mutex::new(PopupModel::default()));
        let noop_ui: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let noop_menu: Arc<dyn Fn(i32, i32) + Send + Sync> = Arc::new(|_, _| {});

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
        );
        assert_eq!(shared.lock().unwrap().active_notify_hwnd(), Some(0x123456));

        // Type `shi` and test direct in-daemon page flip (no SendInput!)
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
            );
        }
        if popup.lock().unwrap().total_pages > 1 {
            assert!(flip_active_page(&shared, &popup, true));
            assert_eq!(popup.lock().unwrap().page_index, 1);
            assert!(flip_active_page(&shared, &popup, false));
            assert_eq!(popup.lock().unwrap().page_index, 0);
        }

        // Reset, type 5-char Unicode hex `u4e2d`, and click candidate #0 via SelectCandidate!
        let _ = process_request(
            ClientRequest::ResetSession { session_id: sid },
            &shared,
            &popup,
            &noop_ui,
            &noop_menu,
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
