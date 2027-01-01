//! Native Windows System Tray icon & right-click settings menu for `ime-daemon.exe`.
//!
//! Zero WebView2 / zero extra processes: every LingType preference (character set,
//! Auto-联想 sensitivity, appearance, fuzzy Pinyin, smart spacing/punctuation, and
//! personal dictionary actions) is available instantly from the system tray menu.

use std::process::Command;
use std::sync::{Arc, Mutex};

use ime_core::memory::PersonalMemory;
use ime_core::predictor::PredictionSensitivity;
use ime_core::script::ScriptMode;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, ChangeWindowMessageFilterEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, GetCursorPos, GetSystemMetrics, GetWindowLongPtrW, LoadIconW,
    LoadImageW, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassExW,
    RegisterWindowMessageW, SetForegroundWindow, SetWindowLongPtrW, TrackPopupMenu, CREATESTRUCTW,
    GWLP_USERDATA, HICON, HMENU, IDI_APPLICATION, IDYES, IMAGE_ICON, LR_DEFAULTCOLOR,
    MB_DEFBUTTON2, MB_ICONWARNING, MB_YESNO, MENU_ITEM_FLAGS, MF_CHECKED, MF_GRAYED, MF_POPUP,
    MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSGFLT_ALLOW, SM_CXSMICON, SM_CYSMICON,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, WM_APP, WM_COMMAND, WM_CONTEXTMENU,
    WM_CREATE, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSEXW,
};

use crate::pipe_server::{serialize_settings_json, SharedDaemonState};
use crate::popup::{PopupFontSize, PopupLayout, PopupModel, PopupTheme};
use crate::updater::{
    UpdateKind, UpdateManager, UpdateState, CURRENT_VERSION, WM_TRAY_UPDATE_EVENT,
};

const WM_TRAY_ICON: u32 = WM_APP + 10;

// Menu command IDs
const CMD_SCRIPT_SIMPLIFIED: usize = 2001;
const CMD_SCRIPT_TRADITIONAL: usize = 2002;
const CMD_SCRIPT_BOTH: usize = 2003;

const CMD_PRED_TOGGLE: usize = 2010;
const CMD_PRED_CONSERVATIVE: usize = 2011;
const CMD_PRED_BALANCED: usize = 2012;
const CMD_PRED_AGGRESSIVE: usize = 2013;

const CMD_LAYOUT_HORIZONTAL: usize = 2020;
const CMD_LAYOUT_VERTICAL: usize = 2021;
const CMD_THEME_AUTO: usize = 2022;
const CMD_THEME_DARK: usize = 2023;
const CMD_THEME_LIGHT: usize = 2024;
const CMD_FONT_SMALL: usize = 2025;
const CMD_FONT_MEDIUM: usize = 2026;
const CMD_FONT_LARGE: usize = 2027;

const CMD_FUZZY_Z_ZH: usize = 2030;
const CMD_FUZZY_C_CH: usize = 2031;
const CMD_FUZZY_S_SH: usize = 2032;
const CMD_FUZZY_N_L: usize = 2033;
const CMD_FUZZY_AN_ANG: usize = 2034;
const CMD_FUZZY_EN_ENG: usize = 2035;
const CMD_FUZZY_IN_ING: usize = 2036;

const CMD_SMART_SPACING: usize = 2040;
const CMD_SMART_PUNCT: usize = 2041;

const CMD_OPEN_DATA_DIR: usize = 2050;
const CMD_CLEAR_MEMORY: usize = 2051;
const CMD_UPDATE_INSTALL: usize = 2060;
const CMD_UPDATE_CHECK: usize = 2061;
const CMD_UPDATE_AUTO_TOGGLE: usize = 2062;
const CMD_EXIT: usize = 2099;

struct TrayState {
    shared: Arc<Mutex<SharedDaemonState>>,
    popup_model: Arc<Mutex<PopupModel>>,
    notify_ui: Arc<dyn Fn() + Send + Sync>,
    updater: UpdateManager,
    wm_taskbar_created: u32,
    nid: std::cell::RefCell<Option<NOTIFYICONDATAW>>,
}

pub struct TrayIcon {
    hwnd: HWND,
    nid: NOTIFYICONDATAW,
    owns_icon: bool,
    state_ptr: *mut TrayState,
}

impl TrayIcon {
    pub fn create(
        shared: Arc<Mutex<SharedDaemonState>>,
        popup_model: Arc<Mutex<PopupModel>>,
        notify_ui: Arc<dyn Fn() + Send + Sync>,
        updater: UpdateManager,
    ) -> windows::core::Result<Self> {
        let hinstance = unsafe { GetModuleHandleW(None)? };
        let class_name = w!("YeluTrayWindowClass");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        unsafe {
            RegisterClassExW(&wc);
        }

        let wm_taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
        let state_ptr = Box::into_raw(Box::new(TrayState {
            shared,
            popup_model,
            notify_ui,
            updater: updater.clone(),
            wm_taskbar_created,
            nid: std::cell::RefCell::new(None),
        }));

        let hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                class_name,
                w!("Yelu Tray"),
                Default::default(),
                0,
                0,
                0,
                0,
                None,
                None,
                hinstance,
                Some(state_ptr as *const _),
            )?
        };

        // Allow tray callback messages from Medium-integrity explorer.exe even if ime-daemon.exe
        // happens to run at High integrity (prevents Windows UIPI from silently dropping clicks!).
        unsafe {
            let _ = ChangeWindowMessageFilterEx(hwnd, WM_TRAY_ICON, MSGFLT_ALLOW, None);
            if wm_taskbar_created != 0 {
                let _ = ChangeWindowMessageFilterEx(hwnd, wm_taskbar_created, MSGFLT_ALLOW, None);
            }
        }

        // Load our embedded multi-size Crescent Keycap icon (resource ID 1) at crisp HiDPI tray size!
        let (hicon, owns_icon) = unsafe {
            let cx = GetSystemMetrics(SM_CXSMICON).max(16);
            let cy = GetSystemMetrics(SM_CYSMICON).max(16);
            match LoadImageW(
                hinstance,
                PCWSTR(1 as *const u16),
                IMAGE_ICON,
                cx,
                cy,
                LR_DEFAULTCOLOR,
            ) {
                Ok(h) if !h.is_invalid() => (HICON(h.0), true),
                _ => (LoadIconW(None, IDI_APPLICATION)?, false),
            }
        };

        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY_ICON,
            hIcon: hicon,
            ..Default::default()
        };
        let tip = "夜录 (Yelu) · Right-click for options";
        for (dst, ch) in nid.szTip.iter_mut().zip(tip.encode_utf16()) {
            *dst = ch;
        }
        unsafe {
            *(*state_ptr).nid.borrow_mut() = Some(nid);
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        }
        updater.set_tray_hwnd(hwnd);
        Ok(Self {
            hwnd,
            nid,
            owns_icon,
            state_ptr,
        })
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.nid);
            if self.owns_icon && !self.nid.hIcon.is_invalid() {
                let _ = DestroyIcon(self.nid.hIcon);
            }
            if !self.state_ptr.is_null() {
                let _ = SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                let _ = Box::from_raw(self.state_ptr);
                self.state_ptr = std::ptr::null_mut();
            }
        }
    }
}

fn to_wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn format_mb(bytes: u64) -> String {
    if bytes == 0 {
        return String::new();
    }
    let mb = (bytes as f64) / (1024.0 * 1024.0);
    if mb < 10.0 {
        format!("{mb:.1} MB")
    } else {
        format!("{mb:.0} MB")
    }
}

unsafe fn show_tray_balloon(state: &TrayState, title: &str, body: &str) {
    let Some(mut nid) = *state.nid.borrow() else {
        return;
    };
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = NIIF_INFO;
    nid.szInfoTitle.fill(0);
    for (dst, ch) in nid.szInfoTitle.iter_mut().take(63).zip(title.encode_utf16()) {
        *dst = ch;
    }
    nid.szInfo.fill(0);
    for (dst, ch) in nid.szInfo.iter_mut().take(255).zip(body.encode_utf16()) {
        *dst = ch;
    }
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

unsafe fn append_checked(menu: HMENU, checked: bool, id: usize, label: PCWSTR) {
    let flag: MENU_ITEM_FLAGS = MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED };
    unsafe {
        let _ = AppendMenuW(menu, flag, id, label);
    }
}

unsafe fn show_tray_menu(hwnd: HWND, state: &TrayState) {
    let (
        script_mode,
        pred_enabled,
        pred_sens,
        smart_spacing,
        smart_punct,
        fuzzy,
        auto_check_updates,
        layout,
        theme,
        font_size,
    ) = {
        let st = state.shared.lock().unwrap();
        let pm = state.popup_model.lock().unwrap();
        (
            st.engine.config.decoder.script_mode,
            st.engine.config.prediction.enabled,
            st.engine.config.prediction.sensitivity,
            st.engine.config.decoder.smart_spacing,
            st.engine.config.smart_punctuation,
            st.engine.config.decoder.fuzzy,
            st.auto_check_updates,
            pm.layout,
            pm.theme,
            pm.font_size,
        )
    };
    let update_state = state.updater.state();

    let Ok(root) = (unsafe { CreatePopupMenu() }) else {
        return;
    };

    unsafe {
        let header_w = to_wide_z(&format!("夜录 (Yelu) v{CURRENT_VERSION}"));
        let _ = AppendMenuW(root, MF_STRING | MF_GRAYED, 0, PCWSTR(header_w.as_ptr()));

        // Dynamic top update status / 1-click install banner when an update is active!
        match &update_state {
            UpdateState::Available(avail) => {
                let kind_str = if avail.kind == UpdateKind::Patch {
                    "patch"
                } else {
                    "full"
                };
                let sz = format_mb(avail.expected_size);
                let label = if sz.is_empty() {
                    format!("✦ Install Update v{} ({kind_str})", avail.manifest.version)
                } else {
                    format!("✦ Install Update v{} ({sz} {kind_str})", avail.manifest.version)
                };
                let lw = to_wide_z(&label);
                let _ = AppendMenuW(root, MF_STRING, CMD_UPDATE_INSTALL, PCWSTR(lw.as_ptr()));
            }
            UpdateState::Downloading {
                version,
                percent,
                is_patch,
            } => {
                let tag = if *is_patch { "patch" } else { "full" };
                let lw = to_wide_z(&format!("Downloading v{version} ({tag} · {percent}%)..."));
                let _ = AppendMenuW(root, MF_STRING | MF_GRAYED, 0, PCWSTR(lw.as_ptr()));
            }
            UpdateState::Installing { version } => {
                let lw = to_wide_z(&format!("Installing v{version}..."));
                let _ = AppendMenuW(root, MF_STRING | MF_GRAYED, 0, PCWSTR(lw.as_ptr()));
            }
            UpdateState::Checking => {
                let _ = AppendMenuW(root, MF_STRING | MF_GRAYED, 0, w!("Checking for updates..."));
            }
            _ => {}
        }

        let _ = AppendMenuW(root, MF_SEPARATOR, 0, PCWSTR::null());

        // 1) Character Set submenu
        if let Ok(sub_script) = CreatePopupMenu() {
            append_checked(
                sub_script,
                script_mode == ScriptMode::Simplified,
                CMD_SCRIPT_SIMPLIFIED,
                w!("Simplified Chinese (简体)"),
            );
            append_checked(
                sub_script,
                script_mode == ScriptMode::Traditional,
                CMD_SCRIPT_TRADITIONAL,
                w!("Traditional Chinese (繁体)"),
            );
            append_checked(
                sub_script,
                script_mode == ScriptMode::Both,
                CMD_SCRIPT_BOTH,
                w!("Both (简繁同时)"),
            );
            let _ = AppendMenuW(root, MF_POPUP, sub_script.0 as usize, w!("Character Set"));
        }

        // 2) Auto-Prediction (联想) submenu
        if let Ok(sub_pred) = CreatePopupMenu() {
            append_checked(
                sub_pred,
                pred_enabled,
                CMD_PRED_TOGGLE,
                w!("Enable Auto-Prediction (联想)"),
            );
            let _ = AppendMenuW(sub_pred, MF_SEPARATOR, 0, PCWSTR::null());
            append_checked(
                sub_pred,
                pred_sens == PredictionSensitivity::Conservative,
                CMD_PRED_CONSERVATIVE,
                w!("Sensitivity: Conservative"),
            );
            append_checked(
                sub_pred,
                pred_sens == PredictionSensitivity::Balanced,
                CMD_PRED_BALANCED,
                w!("Sensitivity: Balanced"),
            );
            append_checked(
                sub_pred,
                pred_sens == PredictionSensitivity::Aggressive,
                CMD_PRED_AGGRESSIVE,
                w!("Sensitivity: Aggressive"),
            );
            let _ = AppendMenuW(
                root,
                MF_POPUP,
                sub_pred.0 as usize,
                w!("Auto-Prediction (联想)"),
            );
        }

        // 3) Appearance submenu
        if let Ok(sub_ui) = CreatePopupMenu() {
            append_checked(
                sub_ui,
                layout == PopupLayout::Horizontal,
                CMD_LAYOUT_HORIZONTAL,
                w!("Layout: Horizontal Strip"),
            );
            append_checked(
                sub_ui,
                layout == PopupLayout::Vertical,
                CMD_LAYOUT_VERTICAL,
                w!("Layout: Vertical List"),
            );
            let _ = AppendMenuW(sub_ui, MF_SEPARATOR, 0, PCWSTR::null());
            append_checked(
                sub_ui,
                theme == PopupTheme::Auto,
                CMD_THEME_AUTO,
                w!("Theme: Auto (System)"),
            );
            append_checked(
                sub_ui,
                theme == PopupTheme::Dark,
                CMD_THEME_DARK,
                w!("Theme: Dark"),
            );
            append_checked(
                sub_ui,
                theme == PopupTheme::Light,
                CMD_THEME_LIGHT,
                w!("Theme: Light"),
            );
            let _ = AppendMenuW(sub_ui, MF_SEPARATOR, 0, PCWSTR::null());
            append_checked(
                sub_ui,
                font_size == PopupFontSize::Small,
                CMD_FONT_SMALL,
                w!("Font Size: Small"),
            );
            append_checked(
                sub_ui,
                font_size == PopupFontSize::Medium,
                CMD_FONT_MEDIUM,
                w!("Font Size: Medium"),
            );
            append_checked(
                sub_ui,
                font_size == PopupFontSize::Large,
                CMD_FONT_LARGE,
                w!("Font Size: Large"),
            );
            let _ = AppendMenuW(root, MF_POPUP, sub_ui.0 as usize, w!("Appearance"));
        }

        // 4) Fuzzy Pinyin submenu
        if let Ok(sub_fuzzy) = CreatePopupMenu() {
            append_checked(sub_fuzzy, fuzzy.z_zh, CMD_FUZZY_Z_ZH, w!("z ↔ zh"));
            append_checked(sub_fuzzy, fuzzy.c_ch, CMD_FUZZY_C_CH, w!("c ↔ ch"));
            append_checked(sub_fuzzy, fuzzy.s_sh, CMD_FUZZY_S_SH, w!("s ↔ sh"));
            append_checked(sub_fuzzy, fuzzy.n_l, CMD_FUZZY_N_L, w!("n ↔ l"));
            append_checked(sub_fuzzy, fuzzy.an_ang, CMD_FUZZY_AN_ANG, w!("an ↔ ang"));
            append_checked(sub_fuzzy, fuzzy.en_eng, CMD_FUZZY_EN_ENG, w!("en ↔ eng"));
            append_checked(sub_fuzzy, fuzzy.in_ing, CMD_FUZZY_IN_ING, w!("in ↔ ing"));
            let _ = AppendMenuW(
                root,
                MF_POPUP,
                sub_fuzzy.0 as usize,
                w!("Fuzzy Pinyin (模糊音)"),
            );
        }

        let _ = AppendMenuW(root, MF_SEPARATOR, 0, PCWSTR::null());
        append_checked(root, smart_spacing, CMD_SMART_SPACING, w!("Smart ZH/EN Spacing"));
        append_checked(
            root,
            smart_punct,
            CMD_SMART_PUNCT,
            w!("Smart Chinese Punctuation"),
        );

        let _ = AppendMenuW(root, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(root, MF_STRING, CMD_UPDATE_CHECK, w!("Check for Updates..."));
        append_checked(
            root,
            auto_check_updates,
            CMD_UPDATE_AUTO_TOGGLE,
            w!("Auto-Check for Updates"),
        );

        let _ = AppendMenuW(root, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(root, MF_STRING, CMD_OPEN_DATA_DIR, w!("Open User Data Folder..."));
        let _ = AppendMenuW(root, MF_STRING, CMD_CLEAR_MEMORY, w!("Reset Personal Learning..."));

        let _ = AppendMenuW(root, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(root, MF_STRING, CMD_EXIT, w!("Exit 夜录 (Yelu)"));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(
            root,
            TPM_BOTTOMALIGN | TPM_LEFTALIGN | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        );
        // Required per MSDN so clicking outside the menu dismisses it reliably next time.
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(root);
    }
}

fn persist_settings(state: &TrayState) {
    let mut st = state.shared.lock().unwrap();
    let pm = state.popup_model.lock().unwrap();
    let json = serialize_settings_json(
        &st.engine,
        &pm,
        st.auto_check_updates,
        st.last_notified_version.as_deref(),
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

fn handle_tray_command(hwnd: HWND, state: &TrayState, cmd: usize) {
    let mut changed_settings = true;
    let mut changed_ui = false;

    match cmd {
        CMD_SCRIPT_SIMPLIFIED => {
            state.shared.lock().unwrap().engine.config.decoder.script_mode = ScriptMode::Simplified;
        }
        CMD_SCRIPT_TRADITIONAL => {
            state.shared.lock().unwrap().engine.config.decoder.script_mode = ScriptMode::Traditional;
        }
        CMD_SCRIPT_BOTH => {
            state.shared.lock().unwrap().engine.config.decoder.script_mode = ScriptMode::Both;
        }
        CMD_PRED_TOGGLE => {
            let mut st = state.shared.lock().unwrap();
            st.engine.config.prediction.enabled = !st.engine.config.prediction.enabled;
        }
        CMD_PRED_CONSERVATIVE => {
            let mut st = state.shared.lock().unwrap();
            st.engine.config.prediction.enabled = true;
            st.engine.config.prediction.sensitivity = PredictionSensitivity::Conservative;
        }
        CMD_PRED_BALANCED => {
            let mut st = state.shared.lock().unwrap();
            st.engine.config.prediction.enabled = true;
            st.engine.config.prediction.sensitivity = PredictionSensitivity::Balanced;
        }
        CMD_PRED_AGGRESSIVE => {
            let mut st = state.shared.lock().unwrap();
            st.engine.config.prediction.enabled = true;
            st.engine.config.prediction.sensitivity = PredictionSensitivity::Aggressive;
        }
        CMD_LAYOUT_HORIZONTAL => {
            state.popup_model.lock().unwrap().layout = PopupLayout::Horizontal;
            changed_ui = true;
        }
        CMD_LAYOUT_VERTICAL => {
            state.popup_model.lock().unwrap().layout = PopupLayout::Vertical;
            changed_ui = true;
        }
        CMD_THEME_AUTO => {
            state.popup_model.lock().unwrap().theme = PopupTheme::Auto;
            changed_ui = true;
        }
        CMD_THEME_DARK => {
            state.popup_model.lock().unwrap().theme = PopupTheme::Dark;
            changed_ui = true;
        }
        CMD_THEME_LIGHT => {
            state.popup_model.lock().unwrap().theme = PopupTheme::Light;
            changed_ui = true;
        }
        CMD_FONT_SMALL => {
            state.popup_model.lock().unwrap().font_size = PopupFontSize::Small;
            changed_ui = true;
        }
        CMD_FONT_MEDIUM => {
            state.popup_model.lock().unwrap().font_size = PopupFontSize::Medium;
            changed_ui = true;
        }
        CMD_FONT_LARGE => {
            state.popup_model.lock().unwrap().font_size = PopupFontSize::Large;
            changed_ui = true;
        }
        CMD_FUZZY_Z_ZH => {
            let mut st = state.shared.lock().unwrap();
            st.engine.config.decoder.fuzzy.z_zh = !st.engine.config.decoder.fuzzy.z_zh;
        }
        CMD_FUZZY_C_CH => {
            let mut st = state.shared.lock().unwrap();
            st.engine.config.decoder.fuzzy.c_ch = !st.engine.config.decoder.fuzzy.c_ch;
        }
        CMD_FUZZY_S_SH => {
            let mut st = state.shared.lock().unwrap();
            st.engine.config.decoder.fuzzy.s_sh = !st.engine.config.decoder.fuzzy.s_sh;
        }
        CMD_FUZZY_N_L => {
            let mut st = state.shared.lock().unwrap();
            st.engine.config.decoder.fuzzy.n_l = !st.engine.config.decoder.fuzzy.n_l;
        }
        CMD_FUZZY_AN_ANG => {
            let mut st = state.shared.lock().unwrap();
            st.engine.config.decoder.fuzzy.an_ang = !st.engine.config.decoder.fuzzy.an_ang;
        }
        CMD_FUZZY_EN_ENG => {
            let mut st = state.shared.lock().unwrap();
            st.engine.config.decoder.fuzzy.en_eng = !st.engine.config.decoder.fuzzy.en_eng;
        }
        CMD_FUZZY_IN_ING => {
            let mut st = state.shared.lock().unwrap();
            st.engine.config.decoder.fuzzy.in_ing = !st.engine.config.decoder.fuzzy.in_ing;
        }
        CMD_SMART_SPACING => {
            let mut st = state.shared.lock().unwrap();
            let next = !st.engine.config.decoder.smart_spacing;
            st.engine.config.decoder.smart_spacing = next;
            st.engine.config.prediction.smart_spacing = next;
        }
        CMD_SMART_PUNCT => {
            let mut st = state.shared.lock().unwrap();
            st.engine.config.smart_punctuation = !st.engine.config.smart_punctuation;
        }
        CMD_OPEN_DATA_DIR => {
            changed_settings = false;
            let dir = state
                .shared
                .lock()
                .unwrap()
                .settings_path
                .parent()
                .map(|p| p.to_path_buf());
            if let Some(dir) = dir {
                let _ = std::fs::create_dir_all(&dir);
                let _ = Command::new("explorer.exe").arg(dir).spawn();
            }
        }
        CMD_CLEAR_MEMORY => {
            changed_settings = false;
            let answer = unsafe {
                MessageBoxW(
                    hwnd,
                    w!("Reset all learned words, personal frequencies, and banned candidates?"),
                    w!("夜录 (Yelu)"),
                    MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                )
            };
            if answer == IDYES {
                let mut st = state.shared.lock().unwrap();
                st.engine.memory = PersonalMemory::default();
                if let Some(parent) = st.memory_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if st.engine.memory.save_to_file(&st.memory_path).is_ok() {
                    st.last_memory_mtime = std::fs::metadata(&st.memory_path)
                        .ok()
                        .and_then(|m| m.modified().ok());
                }
            }
        }
        CMD_UPDATE_INSTALL => {
            changed_settings = false;
            state.updater.download_and_install_async();
        }
        CMD_UPDATE_CHECK => {
            changed_settings = false;
            state.updater.check_now_async(true);
        }
        CMD_UPDATE_AUTO_TOGGLE => {
            let next = {
                let mut st = state.shared.lock().unwrap();
                st.auto_check_updates = !st.auto_check_updates;
                st.auto_check_updates
            };
            state.updater.set_auto_check(next);
        }
        CMD_EXIT => {
            changed_settings = false;
            unsafe { PostQuitMessage(0) };
        }
        _ => {
            changed_settings = false;
        }
    }

    if changed_settings {
        persist_settings(state);
    }
    if changed_ui {
        (state.notify_ui)();
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => {
            let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
            unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize) };
            LRESULT(0)
        }
        WM_TRAY_ICON => {
            let mouse_msg = (lparam.0 & 0xFFFF) as u32;
            if mouse_msg == WM_RBUTTONUP
                || mouse_msg == WM_LBUTTONUP
                || mouse_msg == WM_CONTEXTMENU
            {
                let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TrayState;
                if !ptr.is_null() {
                    unsafe { show_tray_menu(hwnd, &*ptr) };
                }
            }
            LRESULT(0)
        }
        WM_TRAY_UPDATE_EVENT => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TrayState;
            if !ptr.is_null() {
                let state = unsafe { &*ptr };
                match (wparam.0, state.updater.state()) {
                    (1, UpdateState::Available(avail)) => {
                        let kind = if avail.kind == UpdateKind::Patch {
                            "patch"
                        } else {
                            "full"
                        };
                        let sz = format_mb(avail.expected_size);
                        let body = if sz.is_empty() {
                            format!(
                                "Version {} ({kind}) is ready. Right-click the tray icon to install.",
                                avail.manifest.version
                            )
                        } else {
                            format!(
                                "Version {} ({sz} {kind}) is ready. Right-click the tray icon to install.",
                                avail.manifest.version
                            )
                        };
                        unsafe { show_tray_balloon(state, "夜录 (Yelu) Update Available", &body) };
                    }
                    (2, UpdateState::UpToDate) => {
                        let body = format!("夜录 (Yelu) v{CURRENT_VERSION} is up to date.");
                        unsafe { show_tray_balloon(state, "夜录 (Yelu)", &body) };
                    }
                    (2, UpdateState::Error(err)) => {
                        let body = format!("Update error: {err}");
                        unsafe { show_tray_balloon(state, "夜录 (Yelu) Update", &body) };
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = wparam.0 & 0xFFFF;
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TrayState;
            if !ptr.is_null() {
                handle_tray_command(hwnd, unsafe { &*ptr }, cmd);
            }
            LRESULT(0)
        }
        _ => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TrayState;
            if !ptr.is_null() {
                let state = unsafe { &*ptr };
                if state.wm_taskbar_created != 0 && msg == state.wm_taskbar_created {
                    if let Some(nid) = *state.nid.borrow() {
                        unsafe {
                            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
                        }
                    }
                    return LRESULT(0);
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}
