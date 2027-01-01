#![windows_subsystem = "windows"]
//! Persistent out-of-process Windows IME daemon (`ime-daemon.exe`).
//!
//! Owns the single shared `ImeEngine` (190K-entry `.imedict` + 7.2 MB INT8 `.imelm` +
//! personal learning memory), serves all apps over an AppContainer-accessible Named Pipe,
//! renders the native Direct2D + DirectWrite + Windows 11 Acrylic candidate popup, and
//! hosts the system tray icon.

mod pipe_server;
mod popup;
mod settings_ui;
mod tray;
mod updater;

use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ime_core::memory::PersonalMemory;
use ime_core::{EngineConfig, ImeEngine};
use ime_ipc::{CandidateView, APP_NAME};
use windows::core::{w, GUID};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Shell::{FOLDERID_RoamingAppData, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, TranslateMessage, MSG,
};

use crate::pipe_server::{
    apply_settings_json, lock_or_recover, parse_english_apps_json,
    parse_input_behavior_settings_json, parse_updater_settings_json, persist_current_settings,
    spawn_pipe_server, SharedDaemonState,
};
use crate::popup::{load_private_fallback_fonts, CandidatePopup, PopupModel};
use crate::settings_ui::open_settings_window;
use crate::tray::TrayIcon;
use crate::updater::UpdateManager;

fn main() {
    let args: Vec<String> = env::args().collect();
    let preview_mode = args.iter().any(|a| a == "--preview");
    let open_settings_on_start = args.iter().any(|a| a == "--settings");

    // Single-instance guard (skipped only in --preview / --settings standalone inspection modes)
    let _single_instance_mutex = if !preview_mode && !open_settings_on_start {
        let h = unsafe { CreateMutexW(None, false, w!("Local\\YeluImeDaemonMutexV3")) };
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            return;
        }
        h.ok()
    } else {
        None
    };

    // Must be called before creating any Win32/Direct2D window so Windows renders
    // at native physical resolution (150%/200%/4K) with zero bilinear upscaling!
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    // Load bundled Plangothic extended Unicode fallback fonts privately if present.
    if let Some(font_dir) = find_asset_path("fonts").or_else(|| find_asset_path("data/fonts")) {
        let n = load_private_fallback_fonts(&font_dir);
        if n > 0 {
            eprintln!("[ime-daemon] Loaded {n} private Unicode fallback font(s) from {}", font_dir.display());
        }
    }

    // Start with the fast built-in seed so the Named Pipe server comes online in < 20 ms
    // (zero cold-start keystroke drops!). Full 396K dict + 19.6 MB INT8 neural model load
    // asynchronously on a background thread and swap in seamlessly right after boot.
    let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
    let dict_path = find_asset_path("data/ime_full.imedict")
        .or_else(|| find_asset_path("ime_full.imedict"));
    let model_path = find_asset_path("data/models/ime_8m_int8.imelm")
        .or_else(|| find_asset_path("ime_8m_int8.imelm"));

    let data_dir = app_data_dir();
    migrate_legacy_data_dir(&data_dir);

    let mut init_popup_model = PopupModel::default();
    let mut auto_check_updates = true;
    let mut last_notified_version: Option<String> = None;
    let mut shift_toggle = true;
    let mut default_en_in_code = false;
    let mut english_apps: Vec<String> = Vec::new();
    let settings_path = data_dir.join("settings.json");
    let last_settings_mtime = std::fs::metadata(&settings_path)
        .ok()
        .and_then(|m| m.modified().ok());
    if let Ok(json) = std::fs::read_to_string(&settings_path) {
        apply_settings_json(&mut engine, Some(&mut init_popup_model), &json);
        let (ac, nv) = parse_updater_settings_json(&json);
        auto_check_updates = ac;
        last_notified_version = nv;
        let (st, dec) = parse_input_behavior_settings_json(&json);
        shift_toggle = st;
        default_en_in_code = dec;
        english_apps = parse_english_apps_json(&json);
    }

    let mem_path = data_dir.join("personal.ime-mem");
    let last_memory_mtime = std::fs::metadata(&mem_path)
        .ok()
        .and_then(|m| m.modified().ok());
    if mem_path.exists() {
        if let Ok(mem) = PersonalMemory::load_from_file(&mem_path) {
            engine.memory = mem;
            eprintln!("[ime-daemon] Restored personal memory from {}", mem_path.display());
        }
    }

    let popup_model = Arc::new(Mutex::new(init_popup_model));
    let shared = Arc::new(Mutex::new(SharedDaemonState {
        engine,
        active_session_id: None,
        sessions: HashMap::new(),
        caret_by_session: HashMap::new(),
        callback_hwnd_by_session: HashMap::new(),
        settings_path,
        memory_path: mem_path.clone(),
        last_settings_mtime,
        last_memory_mtime,
        last_reload_check: Instant::now(),
        commits_since_save: 0,
        auto_check_updates,
        last_notified_version: last_notified_version.clone(),
        shift_toggle,
        default_en_in_code,
        english_apps,
    }));

    let shared_for_upd = shared.clone();
    let pm_for_upd = popup_model.clone();
    let updater = UpdateManager::new(
        auto_check_updates,
        last_notified_version,
        Arc::new(move |ver: &str| {
            {
                let mut st = lock_or_recover(&shared_for_upd);
                st.last_notified_version = Some(ver.to_string());
            }
            persist_current_settings(&shared_for_upd, &pm_for_upd);
        }),
    );

    let popup_hwnd_holder: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));
    let hwnd_holder_notify = popup_hwnd_holder.clone();
    let notify_ui: Arc<dyn Fn() + Send + Sync> = Arc::new(move || unsafe {
        let raw = *lock_or_recover(&hwnd_holder_notify);
        if raw != 0 {
            let hwnd = windows::Win32::Foundation::HWND(raw as *mut _);
            let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                hwnd,
                popup::WM_IME_UPDATE_UI,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
    });

    let open_settings: Arc<dyn Fn() + Send + Sync> = {
        let sh = shared.clone();
        let pm = popup_model.clone();
        let nu = notify_ui.clone();
        let up = updater.clone();
        Arc::new(move || open_settings_window(sh.clone(), pm.clone(), nu.clone(), up.clone()))
    };

    let popup = CandidatePopup::create(popup_model.clone(), shared.clone(), open_settings.clone())
        .expect("failed to create Direct2D Acrylic candidate popup");
    *lock_or_recover(&popup_hwnd_holder) = popup.hwnd().0 as usize;

    let tray = TrayIcon::create(
        shared.clone(),
        popup_model.clone(),
        notify_ui.clone(),
        open_settings.clone(),
        updater.clone(),
    )
    .ok();

    let menu_hwnd_raw = tray.as_ref().map_or(0usize, |t| t.hwnd().0 as usize);
    let show_menu: Arc<dyn Fn(i32, i32) + Send + Sync> = Arc::new(move |x, y| {
        if menu_hwnd_raw != 0 {
            unsafe {
                let hwnd = windows::Win32::Foundation::HWND(menu_hwnd_raw as *mut _);
                let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                    hwnd,
                    tray::WM_SHOW_IME_MENU,
                    windows::Win32::Foundation::WPARAM(x as isize as usize),
                    windows::Win32::Foundation::LPARAM(y as isize),
                );
            }
        }
    });

    if !preview_mode && !open_settings_on_start {
        updater.start_background_loop();
    }

    spawn_pipe_server(
        shared.clone(),
        popup_model.clone(),
        notify_ui,
        show_menu,
        open_settings.clone(),
    );

    // Load the full binary dictionary + INT8 neural model off the main/pipe thread so
    // first keystrokes never stall while booting, then swap them into the engine under
    // a brief lock (< 1 ms).
    if dict_path.is_some() || model_path.is_some() {
        let shared_bg = shared.clone();
        std::thread::Builder::new()
            .name("yelu-asset-loader".into())
            .spawn(move || {
                let t0 = Instant::now();
                let mut bg = ImeEngine::with_builtin_seed(EngineConfig::default());
                let loaded_dict = dict_path
                    .as_ref()
                    .and_then(|p| bg.load_binary_dict(p).ok().map(|s| (p, s)));
                let loaded_model = model_path
                    .as_ref()
                    .and_then(|p| ime_core::neural::Int8NeuralLm::load_from_file(p).ok().map(|m| (p, m)));

                if let Ok(mut st) = shared_bg.lock() {
                    if let Some((p, stats)) = loaded_dict {
                        st.engine.zh_lexicon = bg.zh_lexicon;
                        st.engine.en_trie = bg.en_trie;
                        st.engine.lm.ngram = bg.lm.ngram;
                        eprintln!(
                            "[ime-daemon] Hot-loaded dict `{}` ({} ZH, {} EN) in {:.0} ms",
                            p.display(),
                            stats.zh_entries,
                            stats.en_words,
                            t0.elapsed().as_secs_f64() * 1000.0
                        );
                    }
                    if let Some((p, model)) = loaded_model {
                        st.engine.set_neural_model(model);
                        eprintln!(
                            "[ime-daemon] Hot-loaded INT8 neural model `{}` in {:.0} ms",
                            p.display(),
                            t0.elapsed().as_secs_f64() * 1000.0
                        );
                    }
                }
            })
            .ok();
    }

    if preview_mode {
        // Show a live sample of the upgraded Windows 11 Acrylic + Direct2D candidate popup right away!
        let mut pm = lock_or_recover(&popup_model);
        pm.visible = true;
        pm.caret_x = 240;
        pm.caret_y = 220;
        pm.preedit = "我men'biang'biang'mian".into();
        pm.locked_prefix_chars = 1;
        pm.preedit_cursor_chars = 9;
        pm.total_pages = 4;
        pm.prediction_mode = false;
        pm.candidates = vec![
            CandidateView {
                text: "𰻞𰻞面".into(),
                hint: "U+30EDE".into(),
                is_prediction: false,
                is_english: false,
            },
            CandidateView {
                text: "😊".into(),
                hint: "表情".into(),
                is_prediction: false,
                is_english: false,
            },
            CandidateView {
                text: "commit".into(),
                hint: String::new(),
                is_prediction: false,
                is_english: true,
            },
            CandidateView {
                text: "2027年1月1日".into(),
                hint: "日期".into(),
                is_prediction: false,
                is_english: false,
            },
            CandidateView {
                text: "一百二十三".into(),
                hint: "数字".into(),
                is_prediction: false,
                is_english: false,
            },
        ];
        drop(pm);
        popup.notify_update();
    }

    if open_settings_on_start {
        open_settings();
    }

    // Standard Win32 STA message pump
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Persist personal memory cleanly on daemon shutdown.
    if let Ok(st) = shared.lock() {
        if let Some(parent) = mem_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = st.engine.memory.save_to_file(&mem_path);
    }
}

fn find_asset_path(rel: &str) -> Option<PathBuf> {
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join(rel);
            if p.exists() {
                return Some(p);
            }
        }
    }
    let cwd = Path::new(rel);
    if cwd.exists() {
        return Some(cwd.to_path_buf());
    }
    None
}

/// Resolve a Windows Known Folder directly from the current process token (immune to
/// inherited `%APPDATA%` / `%LOCALAPPDATA%` env vars from an elevated UAC admin account!).
pub fn known_folder_path(folder_id: &GUID) -> Option<PathBuf> {
    unsafe {
        let raw = SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, None).ok()?;
        let s = raw.to_string().ok();
        CoTaskMemFree(Some(raw.0 as *const _));
        s.filter(|p| !p.is_empty()).map(PathBuf::from)
    }
}

fn app_data_dir() -> PathBuf {
    known_folder_path(&FOLDERID_RoamingAppData)
        .or_else(|| env::var_os("APPDATA").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
        .join(APP_NAME)
}

/// Seamless one-time migration of settings & personal memory from legacy `%APPDATA%\LingType`
/// into `%APPDATA%\Yelu` when upgrading to 夜录 (Yelu).
fn migrate_legacy_data_dir(new_dir: &Path) {
    let Some(parent) = new_dir.parent() else {
        return;
    };
    let legacy = parent.join("LingType");
    if !legacy.exists() {
        return;
    }
    let _ = std::fs::create_dir_all(new_dir);
    for fname in ["settings.json", "personal.ime-mem"] {
        let src = legacy.join(fname);
        let dst = new_dir.join(fname);
        if src.exists() && !dst.exists() {
            let _ = std::fs::copy(&src, &dst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Shell::FOLDERID_LocalAppData;

    #[test]
    fn known_folders_resolve_current_user_profile() {
        let roaming = known_folder_path(&FOLDERID_RoamingAppData)
            .expect("SHGetKnownFolderPath(RoamingAppData) must succeed");
        let local = known_folder_path(&FOLDERID_LocalAppData)
            .expect("SHGetKnownFolderPath(LocalAppData) must succeed");
        assert!(roaming.is_absolute(), "got {}", roaming.display());
        assert!(local.is_absolute(), "got {}", local.display());
        // Must resolve via process token (never an arbitrary/admin path)
        assert!(!roaming.to_string_lossy().contains("ADMIN_Admin"));
        assert!(!local.to_string_lossy().contains("ADMIN_Admin"));
    }
}
