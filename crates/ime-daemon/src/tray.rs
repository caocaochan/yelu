//! Native Windows right-click settings & updater menu host for `ime-daemon.exe`.
//!
//! Zero extra system tray icon: the Windows 11 taskbar IME indicator (`中` / `英`)
//! invokes this menu via `ClientRequest::ShowMenu` on right-click, keeping the taskbar
//! 100% clean and native just like Microsoft Pinyin.

use std::process::Command;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::thread;

use ime_core::memory::PersonalMemory;
use ime_core::predictor::PredictionSensitivity;
use ime_core::script::ScriptMode;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::SetActiveWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, BringWindowToTop, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
    DestroyWindow, FindWindowW, GetCursorPos, GetForegroundWindow, GetSystemMetrics,
    GetWindowLongPtrW, GetWindowThreadProcessId, IsWindow, MessageBoxW, PostMessageW,
    PostQuitMessage, RegisterClassExW, SetForegroundWindow, SetLayeredWindowAttributes,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, TrackPopupMenuEx, CREATESTRUCTW, GWLP_USERDATA,
    HMENU, HWND_TOPMOST, IDYES, LWA_ALPHA, MB_DEFBUTTON2, MB_ICONINFORMATION, MB_ICONWARNING,
    MB_OK, MB_YESNO, MENU_ITEM_FLAGS, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING,
    MF_UNCHECKED, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_SHOW, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CANCELMODE, WM_CREATE, WM_NULL, WNDCLASSEXW,
    WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::pipe_server::{
    lock_or_recover, persist_current_settings, show_hud_toast, SharedDaemonState,
};
use crate::popup::{HudStyle, PopupFontSize, PopupLayout, PopupModel, PopupTheme};
use crate::updater::{
    UpdateKind, UpdateManager, UpdateState, CURRENT_VERSION, WM_TRAY_UPDATE_EVENT,
};

/// Posted when the user right-clicks the native Windows 11 `中`/`英` IME taskbar button.
pub const WM_SHOW_IME_MENU: u32 = WM_APP + 12;
const WM_EXIT_DAEMON: u32 = WM_APP + 13;

/// Tracks any currently-open popup menu helper window so a second right-click cleanly closes it.
static ACTIVE_MENU_HWND: AtomicIsize = AtomicIsize::new(0);
static POPUP_OWNER_CLASS_ONCE: Once = Once::new();

fn ensure_popup_owner_class() {
    POPUP_OWNER_CLASS_ONCE.call_once(|| unsafe {
        if let Ok(hinstance) = GetModuleHandleW(None) {
            let popup_wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(popup_owner_wnd_proc),
                hInstance: hinstance.into(),
                lpszClassName: w!("YeluPopupOwnerClass"),
                ..Default::default()
            };
            RegisterClassExW(&popup_wc);
        }
    });
}

/// Dismiss any currently-open Win32 popup menu and wait briefly for its `TrackPopupMenuEx`
/// modal loop to unwind so Windows doesn't reject our next `TrackPopupMenuEx` call.
pub(crate) unsafe fn cancel_active_menu_and_wait() {
    let old = ACTIVE_MENU_HWND.load(Ordering::Acquire);
    if old != 0 {
        let old_hwnd = HWND(old as *mut _);
        unsafe {
            let _ = PostMessageW(old_hwnd, WM_CANCELMODE, WPARAM(0), LPARAM(0));
            let _ = PostMessageW(old_hwnd, WM_NULL, WPARAM(0), LPARAM(0));
            for _ in 0..15 {
                if ACTIVE_MENU_HWND.load(Ordering::Acquire) != old || !IsWindow(old_hwnd).as_bool() {
                    break;
                }
                thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
}

pub(crate) fn register_active_menu(owner: HWND) -> isize {
    let raw = owner.0 as isize;
    let prev = ACTIVE_MENU_HWND.swap(raw, Ordering::AcqRel);
    if prev != 0 && prev != raw {
        unsafe {
            let _ = PostMessageW(HWND(prev as *mut _), WM_CANCELMODE, WPARAM(0), LPARAM(0));
            let _ = PostMessageW(HWND(prev as *mut _), WM_NULL, WPARAM(0), LPARAM(0));
        }
    }
    raw
}

pub(crate) fn unregister_active_menu(raw: isize) {
    let _ = ACTIVE_MENU_HWND.compare_exchange(raw, 0, Ordering::AcqRel, Ordering::Acquire);
}

/// Create an invisible (1x1 alpha=0) yet visible-to-Win32 topmost owner window for `TrackPopupMenuEx`.
/// Using a shown layered 1x1 window instead of a hidden 0x0 window ensures `SetForegroundWindow`
/// and Windows 11 menu activation/dismissal behave reliably across Electron/Chromium/UWP apps.
pub(crate) unsafe fn create_popup_owner_window(
    title: PCWSTR,
    x: i32,
    y: i32,
) -> windows::core::Result<HWND> {
    ensure_popup_owner_class();
    let hinstance = unsafe { GetModuleHandleW(None)? };
    let owner = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED,
            w!("YeluPopupOwnerClass"),
            title,
            WS_POPUP,
            x,
            y,
            1,
            1,
            None,
            None,
            hinstance,
            None,
        )?
    };
    unsafe {
        let _ = SetLayeredWindowAttributes(owner, COLORREF(0), 0, LWA_ALPHA);
        let _ = ShowWindow(owner, SW_SHOW);
        let _ = SetWindowPos(
            owner,
            HWND_TOPMOST,
            x,
            y,
            1,
            1,
            SWP_SHOWWINDOW,
        );
    }
    Ok(owner)
}

/// Reliably bring `hwnd` to foreground even when `ime-daemon.exe` does not currently hold
/// the Windows foreground activation lock (e.g. right-clicking a `WS_EX_NOACTIVATE` candidate
/// popup or right-clicking the taskbar icon while `Shell_TrayWnd` / Electron holds focus).
pub(crate) unsafe fn force_foreground_window(hwnd: HWND, topmost: bool) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        if topmost {
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
        }
        if SetForegroundWindow(hwnd).as_bool() && GetForegroundWindow() == hwnd {
            return;
        }

        let cur_tid = GetCurrentThreadId();
        let try_attach = |target: HWND| -> bool {
            if target.0.is_null() || target == hwnd {
                return false;
            }
            let target_tid = GetWindowThreadProcessId(target, None);
            if target_tid == 0 || target_tid == cur_tid {
                return false;
            }
            let attached = AttachThreadInput(cur_tid, target_tid, true).as_bool();
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetActiveWindow(hwnd);
            if attached {
                let _ = AttachThreadInput(cur_tid, target_tid, false);
            }
            GetForegroundWindow() == hwnd
        };

        let fg = GetForegroundWindow();
        if try_attach(fg) {
            return;
        }
        if let Ok(tray_wnd) = FindWindowW(w!("Shell_TrayWnd"), None) {
            if try_attach(tray_wnd) {
                return;
            }
        }
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
    }
}

// Menu command IDs
const CMD_OPEN_SETTINGS: usize = 2000;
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
const CMD_PAGE_5: usize = 2028;
const CMD_PAGE_7: usize = 2029;
const CMD_PAGE_9: usize = 2070;
const CMD_INLINE_PREVIEW: usize = 2071;

const CMD_FUZZY_Z_ZH: usize = 2030;
const CMD_FUZZY_C_CH: usize = 2031;
const CMD_FUZZY_S_SH: usize = 2032;
const CMD_FUZZY_N_L: usize = 2033;
const CMD_FUZZY_F_H: usize = 2037;
const CMD_FUZZY_R_L: usize = 2038;
const CMD_FUZZY_AN_ANG: usize = 2034;
const CMD_FUZZY_EN_ENG: usize = 2035;
const CMD_FUZZY_IN_ING: usize = 2036;

const CMD_SMART_SPACING: usize = 2040;
const CMD_SMART_PUNCT: usize = 2041;
const CMD_SHIFT_TOGGLE: usize = 2042;
const CMD_DEFAULT_EN_CODE: usize = 2043;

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
    open_settings: Arc<dyn Fn() + Send + Sync>,
    updater: UpdateManager,
}

/// Hidden Win32 owner window for the native right-click menu triggered by the
/// Windows 11 taskbar `中`/`英` IME button (no separate tray icon!).
pub struct TrayIcon {
    hwnd: HWND,
    state_ptr: *mut TrayState,
}

impl TrayIcon {
    pub fn create(
        shared: Arc<Mutex<SharedDaemonState>>,
        popup_model: Arc<Mutex<PopupModel>>,
        notify_ui: Arc<dyn Fn() + Send + Sync>,
        open_settings: Arc<dyn Fn() + Send + Sync>,
        updater: UpdateManager,
    ) -> windows::core::Result<Self> {
        let hinstance = unsafe { GetModuleHandleW(None)? };
        let class_name = w!("YeluMenuHostClass");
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
        ensure_popup_owner_class();

        let state_ptr = Box::into_raw(Box::new(TrayState {
            shared,
            popup_model,
            notify_ui,
            open_settings,
            updater: updater.clone(),
        }));

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class_name,
                w!("Yelu Menu Host"),
                WS_POPUP,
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

        updater.set_tray_hwnd(hwnd);
        Ok(Self { hwnd, state_ptr })
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        unsafe {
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

unsafe fn append_checked(menu: HMENU, checked: bool, id: usize, label: PCWSTR) {
    let flag: MENU_ITEM_FLAGS = MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED };
    unsafe {
        let _ = AppendMenuW(menu, flag, id, label);
    }
}

unsafe fn spawn_popup_menu_thread(main_hwnd: HWND, state: &TrayState, anchor: (i32, i32)) {
    let cloned = TrayState {
        shared: state.shared.clone(),
        popup_model: state.popup_model.clone(),
        notify_ui: state.notify_ui.clone(),
        open_settings: state.open_settings.clone(),
        updater: state.updater.clone(),
    };
    let main_raw = main_hwnd.0 as usize;

    let _ = thread::Builder::new()
        .name("yelu-ime-menu".into())
        .spawn(move || unsafe {
            cancel_active_menu_and_wait();

            let mut pt = POINT::default();
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            let anchor_valid = (anchor.0 != 0 || anchor.1 != 0)
                && anchor.0 >= vx
                && anchor.0 < vx + vw
                && anchor.1 >= vy
                && anchor.1 < vy + vh;
            if anchor_valid {
                pt.x = anchor.0;
                pt.y = anchor.1;
            } else {
                let _ = GetCursorPos(&mut pt);
            }

            let Ok(owner) = create_popup_owner_window(w!("夜录 (Yelu) Menu"), pt.x, pt.y) else {
                return;
            };

            let raw = register_active_menu(owner);
            let chosen_cmd = show_tray_menu(owner, &cloned, pt);
            let _ = DestroyWindow(owner);
            unregister_active_menu(raw);

            if chosen_cmd != 0 {
                handle_tray_command(HWND(main_raw as *mut _), HWND(main_raw as *mut _), &cloned, chosen_cmd);
            }
        });
}

unsafe fn show_tray_menu(owner: HWND, state: &TrayState, pt: POINT) -> usize {
    let (
        script_mode,
        pred_enabled,
        pred_sens,
        smart_spacing,
        smart_punct,
        shift_toggle,
        default_en_in_code,
        fuzzy,
        auto_check_updates,
        layout,
        theme,
        font_size,
        page_size,
        inline_preview,
    ) = {
        let st = lock_or_recover(&state.shared);
        let pm = lock_or_recover(&state.popup_model);
        (
            st.engine.config.decoder.script_mode,
            st.engine.config.prediction.enabled,
            st.engine.config.prediction.sensitivity,
            st.engine.config.decoder.smart_spacing,
            st.engine.config.smart_punctuation,
            st.shift_toggle,
            st.default_en_in_code,
            st.engine.config.decoder.fuzzy,
            st.auto_check_updates,
            pm.layout,
            pm.theme,
            pm.font_size,
            st.engine.config.page_size.clamp(5, 9),
            st.engine.config.inline_preview,
        )
    };
    let update_state = state.updater.state();

    let Ok(root) = (unsafe { CreatePopupMenu() }) else {
        return 0;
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
        let _ = AppendMenuW(
            root,
            MF_STRING,
            CMD_OPEN_SETTINGS,
            w!("Settings & Dictionary..."),
        );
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
            let _ = AppendMenuW(sub_ui, MF_SEPARATOR, 0, PCWSTR::null());
            append_checked(sub_ui, page_size == 5, CMD_PAGE_5, w!("Candidates / Page: 5"));
            append_checked(sub_ui, page_size == 7, CMD_PAGE_7, w!("Candidates / Page: 7"));
            append_checked(sub_ui, page_size == 9, CMD_PAGE_9, w!("Candidates / Page: 9"));
            let _ = AppendMenuW(sub_ui, MF_SEPARATOR, 0, PCWSTR::null());
            append_checked(
                sub_ui,
                inline_preview,
                CMD_INLINE_PREVIEW,
                w!("Inline Candidate Preview"),
            );
            let _ = AppendMenuW(root, MF_POPUP, sub_ui.0 as usize, w!("Appearance"));
        }

        // 4) Fuzzy Pinyin submenu
        if let Ok(sub_fuzzy) = CreatePopupMenu() {
            append_checked(sub_fuzzy, fuzzy.z_zh, CMD_FUZZY_Z_ZH, w!("z ↔ zh"));
            append_checked(sub_fuzzy, fuzzy.c_ch, CMD_FUZZY_C_CH, w!("c ↔ ch"));
            append_checked(sub_fuzzy, fuzzy.s_sh, CMD_FUZZY_S_SH, w!("s ↔ sh"));
            append_checked(sub_fuzzy, fuzzy.n_l, CMD_FUZZY_N_L, w!("n ↔ l"));
            append_checked(sub_fuzzy, fuzzy.f_h, CMD_FUZZY_F_H, w!("f ↔ h"));
            append_checked(sub_fuzzy, fuzzy.r_l, CMD_FUZZY_R_L, w!("r ↔ l"));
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
            w!("Smart Chinese Punctuation (Ctrl+.)"),
        );
        append_checked(
            root,
            shift_toggle,
            CMD_SHIFT_TOGGLE,
            w!("Shift Tap Toggles 中/英"),
        );
        append_checked(
            root,
            default_en_in_code,
            CMD_DEFAULT_EN_CODE,
            w!("Default English in Code/Terminals"),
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

        // KB 135788 + Windows 11 foreground handoff: ensure our visible layered topmost owner
        // window owns foreground before TrackPopupMenuEx so the menu ALWAYS appears on top and
        // dismisses cleanly on outside clicks (across VS Code, T3 Code, Electron, and UWP apps).
        force_foreground_window(owner, true);
        let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN | TPM_LEFTALIGN | TPM_RIGHTBUTTON;
        let cmd = TrackPopupMenuEx(root, flags.0, pt.x, pt.y, owner, None);
        let _ = PostMessageW(owner, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(root);
        cmd.0.max(0) as usize
    }
}

fn persist_settings(state: &TrayState) {
    persist_current_settings(&state.shared, &state.popup_model);
}

fn handle_tray_command(hwnd: HWND, main_hwnd: HWND, state: &TrayState, cmd: usize) {
    let mut changed_settings = true;
    let mut changed_ui = false;

    match cmd {
        CMD_OPEN_SETTINGS => {
            changed_settings = false;
            (state.open_settings)();
        }
        CMD_SCRIPT_SIMPLIFIED => {
            lock_or_recover(&state.shared).engine.config.decoder.script_mode = ScriptMode::Simplified;
            show_hud_toast(&state.shared, &state.popup_model, &state.notify_ui, None, "简", HudStyle::Info);
        }
        CMD_SCRIPT_TRADITIONAL => {
            lock_or_recover(&state.shared).engine.config.decoder.script_mode = ScriptMode::Traditional;
            show_hud_toast(&state.shared, &state.popup_model, &state.notify_ui, None, "繁", HudStyle::Info);
        }
        CMD_SCRIPT_BOTH => {
            lock_or_recover(&state.shared).engine.config.decoder.script_mode = ScriptMode::Both;
            show_hud_toast(&state.shared, &state.popup_model, &state.notify_ui, None, "简繁", HudStyle::Info);
        }
        CMD_PRED_TOGGLE => {
            let mut st = lock_or_recover(&state.shared);
            st.engine.config.prediction.enabled = !st.engine.config.prediction.enabled;
        }
        CMD_PRED_CONSERVATIVE => {
            let mut st = lock_or_recover(&state.shared);
            st.engine.config.prediction.enabled = true;
            st.engine.config.prediction.sensitivity = PredictionSensitivity::Conservative;
        }
        CMD_PRED_BALANCED => {
            let mut st = lock_or_recover(&state.shared);
            st.engine.config.prediction.enabled = true;
            st.engine.config.prediction.sensitivity = PredictionSensitivity::Balanced;
        }
        CMD_PRED_AGGRESSIVE => {
            let mut st = lock_or_recover(&state.shared);
            st.engine.config.prediction.enabled = true;
            st.engine.config.prediction.sensitivity = PredictionSensitivity::Aggressive;
        }
        CMD_LAYOUT_HORIZONTAL => {
            lock_or_recover(&state.popup_model).layout = PopupLayout::Horizontal;
            changed_ui = true;
        }
        CMD_LAYOUT_VERTICAL => {
            lock_or_recover(&state.popup_model).layout = PopupLayout::Vertical;
            changed_ui = true;
        }
        CMD_THEME_AUTO => {
            lock_or_recover(&state.popup_model).theme = PopupTheme::Auto;
            changed_ui = true;
        }
        CMD_THEME_DARK => {
            lock_or_recover(&state.popup_model).theme = PopupTheme::Dark;
            changed_ui = true;
        }
        CMD_THEME_LIGHT => {
            lock_or_recover(&state.popup_model).theme = PopupTheme::Light;
            changed_ui = true;
        }
        CMD_FONT_SMALL => {
            lock_or_recover(&state.popup_model).font_size = PopupFontSize::Small;
            changed_ui = true;
        }
        CMD_FONT_MEDIUM => {
            lock_or_recover(&state.popup_model).font_size = PopupFontSize::Medium;
            changed_ui = true;
        }
        CMD_FONT_LARGE => {
            lock_or_recover(&state.popup_model).font_size = PopupFontSize::Large;
            changed_ui = true;
        }
        CMD_PAGE_5 | CMD_PAGE_7 | CMD_PAGE_9 => {
            let ps = match cmd {
                CMD_PAGE_7 => 7,
                CMD_PAGE_9 => 9,
                _ => 5,
            };
            lock_or_recover(&state.shared).engine.config.page_size = ps;
            lock_or_recover(&state.popup_model).page_size = ps;
            changed_ui = true;
        }
        CMD_INLINE_PREVIEW => {
            let mut st = lock_or_recover(&state.shared);
            st.engine.config.inline_preview = !st.engine.config.inline_preview;
        }
        CMD_FUZZY_Z_ZH => {
            let mut st = lock_or_recover(&state.shared);
            st.engine.config.decoder.fuzzy.z_zh = !st.engine.config.decoder.fuzzy.z_zh;
        }
        CMD_FUZZY_C_CH => {
            let mut st = lock_or_recover(&state.shared);
            st.engine.config.decoder.fuzzy.c_ch = !st.engine.config.decoder.fuzzy.c_ch;
        }
        CMD_FUZZY_S_SH => {
            let mut st = lock_or_recover(&state.shared);
            st.engine.config.decoder.fuzzy.s_sh = !st.engine.config.decoder.fuzzy.s_sh;
        }
        CMD_FUZZY_N_L => {
            let mut st = lock_or_recover(&state.shared);
            st.engine.config.decoder.fuzzy.n_l = !st.engine.config.decoder.fuzzy.n_l;
        }
        CMD_FUZZY_F_H => {
            let mut st = lock_or_recover(&state.shared);
            st.engine.config.decoder.fuzzy.f_h = !st.engine.config.decoder.fuzzy.f_h;
        }
        CMD_FUZZY_R_L => {
            let mut st = lock_or_recover(&state.shared);
            st.engine.config.decoder.fuzzy.r_l = !st.engine.config.decoder.fuzzy.r_l;
        }
        CMD_FUZZY_AN_ANG => {
            let mut st = lock_or_recover(&state.shared);
            st.engine.config.decoder.fuzzy.an_ang = !st.engine.config.decoder.fuzzy.an_ang;
        }
        CMD_FUZZY_EN_ENG => {
            let mut st = lock_or_recover(&state.shared);
            st.engine.config.decoder.fuzzy.en_eng = !st.engine.config.decoder.fuzzy.en_eng;
        }
        CMD_FUZZY_IN_ING => {
            let mut st = lock_or_recover(&state.shared);
            st.engine.config.decoder.fuzzy.in_ing = !st.engine.config.decoder.fuzzy.in_ing;
        }
        CMD_SMART_SPACING => {
            let mut st = lock_or_recover(&state.shared);
            let next = !st.engine.config.decoder.smart_spacing;
            st.engine.config.decoder.smart_spacing = next;
            st.engine.config.prediction.smart_spacing = next;
        }
        CMD_SMART_PUNCT => {
            let mut st = lock_or_recover(&state.shared);
            st.engine.config.smart_punctuation = !st.engine.config.smart_punctuation;
        }
        CMD_SHIFT_TOGGLE => {
            let mut st = lock_or_recover(&state.shared);
            st.shift_toggle = !st.shift_toggle;
        }
        CMD_DEFAULT_EN_CODE => {
            let mut st = lock_or_recover(&state.shared);
            st.default_en_in_code = !st.default_en_in_code;
        }
        CMD_OPEN_DATA_DIR => {
            changed_settings = false;
            let dir = lock_or_recover(&state.shared)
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
                let mut st = lock_or_recover(&state.shared);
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
                let mut st = lock_or_recover(&state.shared);
                st.auto_check_updates = !st.auto_check_updates;
                st.auto_check_updates
            };
            state.updater.set_auto_check(next);
        }
        CMD_EXIT => {
            changed_settings = false;
            unsafe {
                let _ = PostMessageW(main_hwnd, WM_EXIT_DAEMON, WPARAM(0), LPARAM(0));
            }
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
        WM_SHOW_IME_MENU => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TrayState;
            if !ptr.is_null() {
                let x = wparam.0 as isize as i32;
                let y = lparam.0 as i32;
                unsafe { spawn_popup_menu_thread(hwnd, &*ptr, (x, y)) };
            }
            LRESULT(0)
        }
        WM_EXIT_DAEMON => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        WM_TRAY_UPDATE_EVENT => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TrayState;
            if !ptr.is_null() && wparam.0 == 2 {
                let updater = unsafe { (*ptr).updater.clone() };
                // Run modal MessageBoxW on a worker thread so it NEVER stalls the main daemon
                // message pump that paints the candidate popup!
                let _ = thread::Builder::new()
                    .name("yelu-update-dialog".into())
                    .spawn(move || match updater.state() {
                        UpdateState::Available(avail) => {
                            let kind = if avail.kind == UpdateKind::Patch {
                                "patch"
                            } else {
                                "full"
                            };
                            let sz = format_mb(avail.expected_size);
                            let body = if sz.is_empty() {
                                format!(
                                    "夜录 (Yelu) v{} ({kind}) is available.\n\nDownload and install now?",
                                    avail.manifest.version
                                )
                            } else {
                                format!(
                                    "夜录 (Yelu) v{} ({sz} {kind}) is available.\n\nDownload and install now?",
                                    avail.manifest.version
                                )
                            };
                            let bw = to_wide_z(&body);
                            let answer = unsafe {
                                MessageBoxW(
                                    None,
                                    PCWSTR(bw.as_ptr()),
                                    w!("夜录 (Yelu) Update"),
                                    MB_YESNO | MB_ICONINFORMATION,
                                )
                            };
                            if answer == IDYES {
                                updater.download_and_install_async();
                            }
                        }
                        UpdateState::UpToDate => {
                            let body = to_wide_z(&format!(
                                "夜录 (Yelu) v{CURRENT_VERSION} is up to date."
                            ));
                            unsafe {
                                MessageBoxW(
                                    None,
                                    PCWSTR(body.as_ptr()),
                                    w!("夜录 (Yelu)"),
                                    MB_OK | MB_ICONINFORMATION,
                                );
                            }
                        }
                        UpdateState::Error(err) => {
                            let body = to_wide_z(&format!("Update error: {err}"));
                            unsafe {
                                MessageBoxW(
                                    None,
                                    PCWSTR(body.as_ptr()),
                                    w!("夜录 (Yelu) Update"),
                                    MB_OK | MB_ICONWARNING,
                                );
                            }
                        }
                        _ => {}
                    });
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn popup_owner_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
