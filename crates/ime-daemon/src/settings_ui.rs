//! Native Win32 + Direct2D + DirectWrite Settings, Live Preview & Personal Dictionary Window.
//!
//! Zero Electron, zero WebView2, zero extra crates — pure Fluent-inspired Direct2D UI with:
//! - Tab 1: Appearance + **Live Direct2D Candidate Popup Preview** (Layout, Theme, Font Size, 5–9 Page Size, Inline Preview)
//! - Tab 2: Input & Apps (Script Mode, `「」` Traditional Quotes, Auto-Prediction, Expressive Input, Fuzzy Pinyin, Per-App EN Rules)
//! - Tab 3: Personal Dictionary & Banned Words (Teach custom phrases, inspect/forget learned words, unban individual `Ctrl+Del` words)
//! - Tab 4: Shortcuts Reference & Non-Modal Live Auto-Updater

use std::process::Command;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use ime_core::memory::PersonalMemory;
use ime_core::predictor::PredictionSensitivity;
use ime_core::script::ScriptMode;
use ime_ipc::CandidateView;
use windows::core::{w, HRESULT};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_POINT_2F, D2D_RECT_F,
    D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Factory, ID2D1HwndRenderTarget, ID2D1RenderTarget,
    ID2D1SolidColorBrush, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_HWND_RENDER_TARGET_PROPERTIES,
    D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
    D2D1_ROUNDED_RECT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteFontFallback, IDWriteTextFormat,
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_MEDIUM, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, EndPaint, InvalidateRect, SetBkColor,
    SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH,
    FF_DONTCARE, FW_NORMAL, HBRUSH, HDC, HFONT, OUT_TT_PRECIS, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW, KillTimer, LoadCursorW, MessageBoxW,
    MoveWindow, PostQuitMessage, RegisterClassExW, SendMessageW, SetCursor, SetTimer,
    SetWindowLongPtrW, SetWindowTextW, ShowWindow, TranslateMessage, CREATESTRUCTW,
    CS_HREDRAW, CS_VREDRAW, ES_AUTOHSCROLL, GWLP_USERDATA, HTCLIENT, IDC_ARROW, IDC_HAND, IDYES,
    MB_DEFBUTTON2, MB_ICONWARNING, MB_YESNO, MSG, SW_HIDE, SW_RESTORE, SW_SHOW, WM_CLOSE,
    WM_CREATE, WM_CTLCOLOREDIT, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_LBUTTONDOWN,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_SETCURSOR, WM_SETFONT, WM_SETTINGCHANGE, WM_TIMER,
    WNDCLASSEXW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN, WS_EX_APPWINDOW, WS_MINIMIZEBOX,
    WS_SYSMENU, WS_TABSTOP,
};

use crate::pipe_server::{
    lock_or_recover, persist_current_settings, show_hud_toast, SharedDaemonState,
};
use crate::popup::{
    build_cjk_ext_font_fallback, create_text_formats, draw_candidate_surface, is_windows_dark_mode,
    measure_popup_dips, resolve_dark_mode, HudStyle, PopupFontSize, PopupLayout, PopupModel,
    PopupTheme, TextFormats,
};
use crate::updater::{UpdateKind, UpdateManager, UpdateState, CURRENT_VERSION};

static ACTIVE_SETTINGS_HWND: AtomicIsize = AtomicIsize::new(0);
const UPDATE_POLL_TIMER_ID: usize = 0x7E20;
const D2DERR_RECREATE_TARGET: HRESULT = HRESULT(0x8899_000C_u32 as i32);

const WIN_DIP_W: f32 = 840.0;
const WIN_DIP_H: f32 = 620.0;
const SIDEBAR_W: f32 = 188.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    Appearance = 0,
    InputApps = 1,
    Dictionary = 2,
    ShortcutsUpdates = 3,
}

#[derive(Debug, Clone)]
enum HitAction {
    SwitchTab(SettingsTab),
    SetLayout(PopupLayout),
    SetTheme(PopupTheme),
    SetFontSize(PopupFontSize),
    SetPageSize(usize),
    ToggleInlinePreview,
    SetScript(ScriptMode),
    ToggleTradQuotes,
    TogglePrediction,
    SetPredSens(PredictionSensitivity),
    ToggleSmartSpacing,
    ToggleSmartPunct,
    ToggleShiftToggle,
    ToggleEmoji,
    ToggleExpressive,
    ToggleFuzzy(u8),
    ToggleDefaultEnCode,
    AddEnglishApp,
    RemoveEnglishApp(String),
    TeachPhrase,
    ForgetWord(String),
    RemoveCustomPhrase(String, String),
    UnbanWord(String),
    UnbanAll,
    OpenDataDir,
    ResetAllMemory,
    CheckUpdates,
    InstallUpdate,
    ToggleAutoUpdates,
}

struct HitBox {
    rect: D2D_RECT_F,
    action: HitAction,
}

struct SettingsState {
    shared: Arc<Mutex<SharedDaemonState>>,
    popup_model: Arc<Mutex<PopupModel>>,
    notify_ui: Arc<dyn Fn() + Send + Sync>,
    updater: UpdateManager,
    tab: SettingsTab,
    dark: bool,
    d2d_factory: ID2D1Factory,
    dwrite_factory: IDWriteFactory,
    font_fallback: Option<IDWriteFontFallback>,
    render_target: Option<ID2D1HwndRenderTarget>,
    preview_formats: TextFormats,
    preview_fs: PopupFontSize,
    fmt_brand: IDWriteTextFormat,
    fmt_title: IDWriteTextFormat,
    fmt_section: IDWriteTextFormat,
    fmt_body: IDWriteTextFormat,
    fmt_small: IDWriteTextFormat,
    fmt_center: IDWriteTextFormat,
    edit_app: HWND,
    edit_py: HWND,
    edit_word: HWND,
    edit_font: HFONT,
    edit_bg_brush: HBRUSH,
    hit_boxes: Vec<HitBox>,
    hovered_idx: Option<usize>,
    dict_scroll: i32,
    ban_scroll: i32,
    status_banner: Option<String>,
}

/// Open the native Settings & Personal Dictionary window (or bring the existing one to front).
pub fn open_settings_window(
    shared: Arc<Mutex<SharedDaemonState>>,
    popup_model: Arc<Mutex<PopupModel>>,
    notify_ui: Arc<dyn Fn() + Send + Sync>,
    updater: UpdateManager,
) {
    let existing = ACTIVE_SETTINGS_HWND.load(Ordering::Acquire);
    if existing != 0 {
        let hwnd = HWND(existing as *mut _);
        unsafe {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            crate::tray::force_foreground_window(hwnd, false);
        }
        return;
    }

    let _ = thread::Builder::new()
        .name("yelu-settings-ui".into())
        .spawn(move || {
            run_settings_window_loop(shared, popup_model, notify_ui, updater);
        });
}

fn run_settings_window_loop(
    shared: Arc<Mutex<SharedDaemonState>>,
    popup_model: Arc<Mutex<PopupModel>>,
    notify_ui: Arc<dyn Fn() + Send + Sync>,
    updater: UpdateManager,
) {
    let Ok(d2d_factory) = (unsafe { D2D1CreateFactory::<ID2D1Factory>(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }) else {
        return;
    };
    let Ok(dwrite_factory) = (unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED) }) else {
        return;
    };
    let init_fs = lock_or_recover(&popup_model).font_size;
    let Ok(preview_formats) = create_text_formats(&dwrite_factory, init_fs) else {
        return;
    };
    let Ok((fmt_brand, fmt_title, fmt_section, fmt_body, fmt_small, fmt_center)) =
        create_ui_formats(&dwrite_factory)
    else {
        return;
    };
    let font_fallback = build_cjk_ext_font_fallback(&dwrite_factory);
    let dark = is_windows_dark_mode();

    let hinstance = match unsafe { GetModuleHandleW(None) } {
        Ok(h) => h,
        Err(_) => return,
    };

    let class_name = w!("YeluSettingsWindowClass");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(settings_wnd_proc),
        hInstance: hinstance.into(),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
        lpszClassName: class_name,
        ..Default::default()
    };
    unsafe {
        RegisterClassExW(&wc);
    }

    let edit_bg_brush = make_edit_bg_brush(dark);
    let state = Box::new(SettingsState {
        shared,
        popup_model,
        notify_ui,
        updater,
        tab: SettingsTab::Appearance,
        dark,
        d2d_factory,
        dwrite_factory,
        font_fallback,
        render_target: None,
        preview_formats,
        preview_fs: init_fs,
        fmt_brand,
        fmt_title,
        fmt_section,
        fmt_body,
        fmt_small,
        fmt_center,
        edit_app: HWND::default(),
        edit_py: HWND::default(),
        edit_word: HWND::default(),
        edit_font: HFONT::default(),
        edit_bg_brush,
        hit_boxes: Vec::with_capacity(64),
        hovered_idx: None,
        dict_scroll: 0,
        ban_scroll: 0,
        status_banner: None,
    });
    let state_ptr = Box::into_raw(state);

    let hwnd = match unsafe {
        CreateWindowExW(
            WS_EX_APPWINDOW,
            class_name,
            w!("夜录 (Yelu) — Settings & Dictionary"),
            WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN,
            160,
            100,
            WIN_DIP_W as i32,
            WIN_DIP_H as i32,
            None,
            None,
            hinstance,
            Some(state_ptr as *const _),
        )
    } {
        Ok(h) => h,
        Err(_) => {
            unsafe {
                let _ = Box::from_raw(state_ptr);
            }
            return;
        }
    };

    ACTIVE_SETTINGS_HWND.store(hwnd.0 as isize, Ordering::Release);

    unsafe {
        let dpi = window_dpi(hwnd);
        let scale = dpi / 96.0;
        let phys_w = (WIN_DIP_W * scale).round() as i32;
        let phys_h = (WIN_DIP_H * scale).round() as i32;
        let _ = MoveWindow(hwnd, 160, 100, phys_w, phys_h, false);
        apply_titlebar_theme(hwnd, dark);
        let _ = ShowWindow(hwnd, SW_SHOW);
        crate::tray::force_foreground_window(hwnd, false);
        let _ = SetTimer(hwnd, UPDATE_POLL_TIMER_ID, 600, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    let _ = ACTIVE_SETTINGS_HWND.compare_exchange(
        hwnd.0 as isize,
        0,
        Ordering::AcqRel,
        Ordering::Acquire,
    );
}

fn create_ui_formats(
    dwrite: &IDWriteFactory,
) -> windows::core::Result<(
    IDWriteTextFormat,
    IDWriteTextFormat,
    IDWriteTextFormat,
    IDWriteTextFormat,
    IDWriteTextFormat,
    IDWriteTextFormat,
)> {
    let mk = |size: f32, weight, align| -> windows::core::Result<IDWriteTextFormat> {
        unsafe {
            let f = dwrite.CreateTextFormat(
                w!("Segoe UI Variable"),
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("zh-CN"),
            )?;
            f.SetTextAlignment(align)?;
            f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            Ok(f)
        }
    };
    Ok((
        mk(17.0, DWRITE_FONT_WEIGHT_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING)?,
        mk(20.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING)?,
        mk(13.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING)?,
        mk(13.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING)?,
        mk(11.5, DWRITE_FONT_WEIGHT_MEDIUM, DWRITE_TEXT_ALIGNMENT_LEADING)?,
        mk(12.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER)?,
    ))
}

fn apply_titlebar_theme(hwnd: HWND, dark: bool) {
    let val = i32::from(dark);
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &val as *const _ as *const _,
            std::mem::size_of_val(&val) as u32,
        );
    }
}

fn make_edit_bg_brush(dark: bool) -> HBRUSH {
    let col = if dark {
        COLORREF(0x002B_2521)
    } else {
        COLORREF(0x00FF_FFFF)
    };
    unsafe { CreateSolidBrush(col) }
}

fn window_dpi(hwnd: HWND) -> f32 {
    let raw = unsafe { GetDpiForWindow(hwnd) };
    if raw >= 96 { raw as f32 } else { 96.0 }
}

fn read_edit_text(hwnd: HWND) -> String {
    if hwnd.0.is_null() {
        return String::new();
    }
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let got = GetWindowTextW(hwnd, &mut buf) as usize;
        String::from_utf16_lossy(&buf[..got]).trim().to_string()
    }
}

fn clear_edit_text(hwnd: HWND) {
    if !hwnd.0.is_null() {
        unsafe {
            let _ = SetWindowTextW(hwnd, w!(""));
        }
    }
}

fn layout_child_edits(hwnd: HWND, st: &SettingsState) {
    let dpi = window_dpi(hwnd);
    let s = dpi / 96.0;
    let mv = |child: HWND, show: bool, x: f32, y: f32, w: f32, h: f32| {
        if child.0.is_null() {
            return;
        }
        unsafe {
            if show {
                let _ = MoveWindow(
                    child,
                    (x * s).round() as i32,
                    (y * s).round() as i32,
                    (w * s).round() as i32,
                    (h * s).round() as i32,
                    true,
                );
                let _ = ShowWindow(child, SW_SHOW);
            } else {
                let _ = ShowWindow(child, SW_HIDE);
            }
        }
    };

    let cx = SIDEBAR_W + 24.0;
    mv(
        st.edit_app,
        st.tab == SettingsTab::InputApps,
        cx + 12.0,
        494.0,
        220.0,
        26.0,
    );
    mv(
        st.edit_py,
        st.tab == SettingsTab::Dictionary,
        cx + 12.0,
        122.0,
        150.0,
        26.0,
    );
    mv(
        st.edit_word,
        st.tab == SettingsTab::Dictionary,
        cx + 174.0,
        122.0,
        240.0,
        26.0,
    );
}

unsafe extern "system" fn settings_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => {
            let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
            let ptr = cs.lpCreateParams as *mut SettingsState;
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
                if !ptr.is_null() {
                    let st = &mut *ptr;
                    let hinst = GetModuleHandleW(None).unwrap_or_default();
                    let dpi = window_dpi(hwnd);
                    let font_h = -((14.0 * dpi / 96.0).round() as i32);
                    st.edit_font = CreateFontW(
                        font_h,
                        0,
                        0,
                        0,
                        FW_NORMAL.0 as i32,
                        0,
                        0,
                        0,
                        DEFAULT_CHARSET.0 as u32,
                        OUT_TT_PRECIS.0 as u32,
                        CLIP_DEFAULT_PRECIS.0 as u32,
                        CLEARTYPE_QUALITY.0 as u32,
                        (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
                        w!("Segoe UI Variable"),
                    );
                    let edit_style =
                        WS_CHILD | WS_BORDER | WS_TABSTOP | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(ES_AUTOHSCROLL as u32);
                    for (slot, hint) in [
                        (&mut st.edit_app, w!("e.g. blender.exe")),
                        (&mut st.edit_py, w!("pinyin (e.g. yl)")),
                        (&mut st.edit_word, w!("phrase (e.g. 夜录)")),
                    ] {
                        if let Ok(ed) = CreateWindowExW(
                            Default::default(),
                            w!("EDIT"),
                            w!(""),
                            edit_style,
                            0,
                            0,
                            120,
                            24,
                            hwnd,
                            None,
                            hinst,
                            None,
                        ) {
                            let _ = SendMessageW(
                                ed,
                                WM_SETFONT,
                                WPARAM(st.edit_font.0 as usize),
                                LPARAM(1),
                            );
                            // EM_SETCUEBANNER = 0x1501 (shows crisp placeholder hint text!)
                            let _ = SendMessageW(ed, 0x1501, WPARAM(1), LPARAM(hint.0 as isize));
                            *slot = ed;
                        }
                    }
                    layout_child_edits(hwnd, st);
                }
            }
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const SettingsState;
            if !ptr.is_null() {
                let st = unsafe { &*ptr };
                let hdc = HDC(wparam.0 as *mut _);
                unsafe {
                    if st.dark {
                        SetTextColor(hdc, COLORREF(0x00F5_F7FA));
                        SetBkColor(hdc, COLORREF(0x002B_2521));
                    } else {
                        SetTextColor(hdc, COLORREF(0x0018_1614));
                        SetBkColor(hdc, COLORREF(0x00FF_FFFF));
                    }
                }
                return LRESULT(st.edit_bg_brush.0 as isize);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_SETCURSOR => {
            if (lparam.0 & 0xFFFF) as u32 == HTCLIENT {
                let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const SettingsState;
                let clickable = !ptr.is_null() && unsafe { (*ptr).hovered_idx.is_some() };
                if let Ok(hc) = unsafe { LoadCursorW(None, if clickable { IDC_HAND } else { IDC_ARROW }) } {
                    unsafe {
                        SetCursor(hc);
                    }
                }
                return LRESULT(1);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_DPICHANGED => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut SettingsState;
            if !ptr.is_null() {
                let st = unsafe { &mut *ptr };
                layout_child_edits(hwnd, st);
                unsafe {
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut SettingsState;
            if !ptr.is_null() {
                let st = unsafe { &mut *ptr };
                let dark = is_windows_dark_mode();
                if dark != st.dark {
                    st.dark = dark;
                    unsafe {
                        let _ = DeleteObject(st.edit_bg_brush);
                    }
                    st.edit_bg_brush = make_edit_bg_brush(dark);
                    apply_titlebar_theme(hwnd, dark);
                    unsafe {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == UPDATE_POLL_TIMER_ID {
                let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const SettingsState;
                if !ptr.is_null() && unsafe { (*ptr).tab == SettingsTab::ShortcutsUpdates } {
                    unsafe {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut SettingsState;
            if !ptr.is_null() {
                let st = unsafe { &mut *ptr };
                if st.tab == SettingsTab::Dictionary {
                    let delta = ((wparam.0 >> 16) & 0xFFFF) as i16;
                    let step = if delta < 0 { 1 } else { -1 };
                    let dpi = window_dpi(hwnd);
                    let scale = dpi / 96.0;
                    // Scroll whichever column the mouse is over (left = phrases, right = banned)
                    let mut pt = windows::Win32::Foundation::POINT::default();
                    let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt) };
                    let mut wr = RECT::default();
                    let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut wr) };
                    let rel_x = (pt.x - wr.left) as f32 / scale;
                    if rel_x > SIDEBAR_W + 340.0 {
                        st.ban_scroll = (st.ban_scroll + step).max(0);
                    } else {
                        st.dict_scroll = (st.dict_scroll + step).max(0);
                    }
                    unsafe {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut SettingsState;
            if !ptr.is_null() {
                let st = unsafe { &mut *ptr };
                let scale = window_dpi(hwnd) / 96.0;
                let px = (lparam.0 & 0xFFFF) as i16 as f32 / scale;
                let py = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32 / scale;
                let next_hover = st.hit_boxes.iter().position(|b| {
                    px >= b.rect.left && px <= b.rect.right && py >= b.rect.top && py <= b.rect.bottom
                });
                if next_hover != st.hovered_idx {
                    st.hovered_idx = next_hover;
                    unsafe {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut SettingsState;
            if !ptr.is_null() {
                let st = unsafe { &mut *ptr };
                let scale = window_dpi(hwnd) / 96.0;
                let px = (lparam.0 & 0xFFFF) as i16 as f32 / scale;
                let py = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32 / scale;
                let action = st
                    .hit_boxes
                    .iter()
                    .find(|b| {
                        px >= b.rect.left
                            && px <= b.rect.right
                            && py >= b.rect.top
                            && py <= b.rect.bottom
                    })
                    .map(|b| b.action.clone());
                if let Some(act) = action {
                    handle_settings_action(hwnd, st, act);
                    unsafe {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut SettingsState;
            let mut ps = PAINTSTRUCT::default();
            unsafe {
                let _ = BeginPaint(hwnd, &mut ps);
            }
            if !ptr.is_null() {
                paint_settings_window(hwnd, unsafe { &mut *ptr });
            }
            unsafe {
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe {
                let _ = KillTimer(hwnd, UPDATE_POLL_TIMER_ID);
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            let ptr = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) } as *mut SettingsState;
            if !ptr.is_null() {
                unsafe {
                    let st = Box::from_raw(ptr);
                    if !st.edit_font.0.is_null() {
                        let _ = DeleteObject(st.edit_font);
                    }
                    if !st.edit_bg_brush.0.is_null() {
                        let _ = DeleteObject(st.edit_bg_brush);
                    }
                }
            }
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn handle_settings_action(hwnd: HWND, st: &mut SettingsState, action: HitAction) {
    let mut save_settings = false;
    let mut trigger_popup = false;
    st.status_banner = None;

    match action {
        HitAction::SwitchTab(tab) => {
            st.tab = tab;
            layout_child_edits(hwnd, st);
        }
        HitAction::SetLayout(l) => {
            lock_or_recover(&st.popup_model).layout = l;
            save_settings = true;
            trigger_popup = true;
        }
        HitAction::SetTheme(t) => {
            lock_or_recover(&st.popup_model).theme = t;
            save_settings = true;
            trigger_popup = true;
        }
        HitAction::SetFontSize(fs) => {
            lock_or_recover(&st.popup_model).font_size = fs;
            save_settings = true;
            trigger_popup = true;
        }
        HitAction::SetPageSize(ps) => {
            let clamped = ps.clamp(5, 9);
            lock_or_recover(&st.shared).engine.config.page_size = clamped;
            lock_or_recover(&st.popup_model).page_size = clamped;
            save_settings = true;
            trigger_popup = true;
        }
        HitAction::ToggleInlinePreview => {
            let mut s = lock_or_recover(&st.shared);
            s.engine.config.inline_preview = !s.engine.config.inline_preview;
            save_settings = true;
        }
        HitAction::SetScript(mode) => {
            lock_or_recover(&st.shared).engine.config.decoder.script_mode = mode;
            save_settings = true;
            let lbl = match mode {
                ScriptMode::Simplified => "简",
                ScriptMode::Traditional => "繁",
                ScriptMode::Both => "简繁",
            };
            show_hud_toast(&st.shared, &st.popup_model, &st.notify_ui, None, lbl, HudStyle::Info);
        }
        HitAction::ToggleTradQuotes => {
            let mut s = lock_or_recover(&st.shared);
            s.engine.config.traditional_corner_quotes = !s.engine.config.traditional_corner_quotes;
            save_settings = true;
        }
        HitAction::TogglePrediction => {
            let now = {
                let mut s = lock_or_recover(&st.shared);
                s.engine.config.prediction.enabled = !s.engine.config.prediction.enabled;
                s.engine.config.prediction.enabled
            };
            save_settings = true;
            show_hud_toast(
                &st.shared,
                &st.popup_model,
                &st.notify_ui,
                None,
                if now { "联想 开" } else { "联想 关" },
                HudStyle::Info,
            );
        }
        HitAction::SetPredSens(sens) => {
            let mut s = lock_or_recover(&st.shared);
            s.engine.config.prediction.enabled = true;
            s.engine.config.prediction.sensitivity = sens;
            save_settings = true;
        }
        HitAction::ToggleSmartSpacing => {
            let mut s = lock_or_recover(&st.shared);
            let next = !s.engine.config.decoder.smart_spacing;
            s.engine.config.decoder.smart_spacing = next;
            s.engine.config.prediction.smart_spacing = next;
            save_settings = true;
        }
        HitAction::ToggleSmartPunct => {
            let mut s = lock_or_recover(&st.shared);
            s.engine.config.smart_punctuation = !s.engine.config.smart_punctuation;
            save_settings = true;
        }
        HitAction::ToggleShiftToggle => {
            let mut s = lock_or_recover(&st.shared);
            s.shift_toggle = !s.shift_toggle;
            save_settings = true;
        }
        HitAction::ToggleEmoji => {
            let mut s = lock_or_recover(&st.shared);
            s.engine.config.decoder.emoji_candidates = !s.engine.config.decoder.emoji_candidates;
            save_settings = true;
        }
        HitAction::ToggleExpressive => {
            let mut s = lock_or_recover(&st.shared);
            s.engine.config.decoder.expressive_helpers = !s.engine.config.decoder.expressive_helpers;
            save_settings = true;
        }
        HitAction::ToggleFuzzy(idx) => {
            let mut s = lock_or_recover(&st.shared);
            let fz = &mut s.engine.config.decoder.fuzzy;
            match idx {
                0 => fz.z_zh = !fz.z_zh,
                1 => fz.c_ch = !fz.c_ch,
                2 => fz.s_sh = !fz.s_sh,
                3 => fz.n_l = !fz.n_l,
                4 => fz.f_h = !fz.f_h,
                5 => fz.r_l = !fz.r_l,
                6 => fz.an_ang = !fz.an_ang,
                7 => fz.en_eng = !fz.en_eng,
                8 => fz.in_ing = !fz.in_ing,
                _ => {}
            }
            save_settings = true;
        }
        HitAction::ToggleDefaultEnCode => {
            let mut s = lock_or_recover(&st.shared);
            s.default_en_in_code = !s.default_en_in_code;
            save_settings = true;
        }
        HitAction::AddEnglishApp => {
            let raw = read_edit_text(st.edit_app).to_ascii_lowercase();
            let exe = raw
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or(&raw)
                .trim()
                .to_string();
            if !exe.is_empty() {
                let normalized = if exe.ends_with(".exe") {
                    exe
                } else {
                    format!("{exe}.exe")
                };
                let mut s = lock_or_recover(&st.shared);
                if !s.english_apps.iter().any(|a| a == &normalized) {
                    s.english_apps.push(normalized.clone());
                    s.english_apps.sort();
                }
                drop(s);
                clear_edit_text(st.edit_app);
                save_settings = true;
                st.status_banner = Some(format!("Added {normalized} to English-default apps."));
            }
        }
        HitAction::RemoveEnglishApp(app) => {
            let mut s = lock_or_recover(&st.shared);
            s.english_apps.retain(|a| a != &app);
            save_settings = true;
        }
        HitAction::TeachPhrase => {
            let py = read_edit_text(st.edit_py);
            let word = read_edit_text(st.edit_word);
            if !py.is_empty() && !word.is_empty() {
                let mut s = lock_or_recover(&st.shared);
                s.engine.memory.teach_word(&py, &word);
                s.save_memory_now();
                clear_edit_text(st.edit_py);
                clear_edit_text(st.edit_word);
                st.status_banner = Some(format!("Taught `{py}` → `{word}`."));
            } else {
                st.status_banner = Some("Enter both a pinyin/shortcut and phrase first.".into());
            }
        }
        HitAction::RemoveCustomPhrase(py, word) => {
            let mut s = lock_or_recover(&st.shared);
            s.engine.memory.remove_custom_phrase(&py, &word);
            s.save_memory_now();
            st.status_banner = Some(format!("Removed `{py}` → `{word}`."));
        }
        HitAction::ForgetWord(word) => {
            let mut s = lock_or_recover(&st.shared);
            s.engine.memory.forget_word(&word);
            s.save_memory_now();
            st.status_banner = Some(format!("Forgot `{word}` from personal history."));
        }
        HitAction::UnbanWord(word) => {
            let mut s = lock_or_recover(&st.shared);
            s.engine.memory.unban_candidate(&word);
            s.save_memory_now();
            st.status_banner = Some(format!("Unbanned `{word}`."));
        }
        HitAction::UnbanAll => {
            let mut s = lock_or_recover(&st.shared);
            s.engine.memory.clear_all_banned();
            s.save_memory_now();
            st.status_banner = Some("Cleared all banned words.".into());
        }
        HitAction::OpenDataDir => {
            let dir = lock_or_recover(&st.shared)
                .settings_path
                .parent()
                .map(|p| p.to_path_buf());
            if let Some(dir) = dir {
                let _ = std::fs::create_dir_all(&dir);
                let _ = Command::new("explorer.exe").arg(dir).spawn();
            }
        }
        HitAction::ResetAllMemory => {
            let answer = unsafe {
                MessageBoxW(
                    hwnd,
                    w!("Reset all learned words, custom phrases, and banned candidates?"),
                    w!("夜录 (Yelu)"),
                    MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                )
            };
            if answer == IDYES {
                let mut s = lock_or_recover(&st.shared);
                s.engine.memory = PersonalMemory::default();
                s.save_memory_now();
                st.status_banner = Some("Personal learning memory reset.".into());
            }
        }
        HitAction::CheckUpdates => {
            st.updater.check_now_async(false);
        }
        HitAction::InstallUpdate => {
            st.updater.download_and_install_async();
        }
        HitAction::ToggleAutoUpdates => {
            let next = {
                let mut s = lock_or_recover(&st.shared);
                s.auto_check_updates = !s.auto_check_updates;
                s.auto_check_updates
            };
            st.updater.set_auto_check(next);
            save_settings = true;
        }
    }

    if save_settings {
        persist_current_settings(&st.shared, &st.popup_model);
    }
    if trigger_popup {
        (st.notify_ui)();
    }
}

struct Palette {
    bg: D2D1_COLOR_F,
    sidebar: D2D1_COLOR_F,
    card: D2D1_COLOR_F,
    border: D2D1_COLOR_F,
    text: D2D1_COLOR_F,
    muted: D2D1_COLOR_F,
    accent: D2D1_COLOR_F,
    accent_bg: D2D1_COLOR_F,
    hover: D2D1_COLOR_F,
    pill_off: D2D1_COLOR_F,
    danger: D2D1_COLOR_F,
    danger_bg: D2D1_COLOR_F,
}

fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            bg: rgba(0.10, 0.11, 0.13, 1.0),
            sidebar: rgba(0.08, 0.09, 0.11, 1.0),
            card: rgba(0.14, 0.15, 0.18, 1.0),
            border: rgba(1.0, 1.0, 1.0, 0.10),
            text: rgba(0.95, 0.96, 0.98, 1.0),
            muted: rgba(0.64, 0.68, 0.76, 1.0),
            accent: rgba(0.42, 0.74, 1.0, 1.0),
            accent_bg: rgba(0.20, 0.52, 0.95, 0.25),
            hover: rgba(1.0, 1.0, 1.0, 0.08),
            pill_off: rgba(1.0, 1.0, 1.0, 0.06),
            danger: rgba(1.0, 0.52, 0.52, 1.0),
            danger_bg: rgba(0.90, 0.22, 0.22, 0.18),
        }
    } else {
        Palette {
            bg: rgba(0.95, 0.96, 0.98, 1.0),
            sidebar: rgba(0.92, 0.93, 0.96, 1.0),
            card: rgba(1.0, 1.0, 1.0, 1.0),
            border: rgba(0.0, 0.0, 0.0, 0.10),
            text: rgba(0.10, 0.11, 0.14, 1.0),
            muted: rgba(0.42, 0.46, 0.54, 1.0),
            accent: rgba(0.06, 0.40, 0.86, 1.0),
            accent_bg: rgba(0.08, 0.45, 0.92, 0.14),
            hover: rgba(0.0, 0.0, 0.0, 0.05),
            pill_off: rgba(0.0, 0.0, 0.0, 0.045),
            danger: rgba(0.76, 0.12, 0.12, 1.0),
            danger_bg: rgba(0.86, 0.16, 0.16, 0.11),
        }
    }
}

fn paint_settings_window(hwnd: HWND, st: &mut SettingsState) {
    let dpi = window_dpi(hwnd);
    let scale = dpi / 96.0;
    let mut client = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut client) };
    let phys_w = (client.right - client.left).max(1) as u32;
    let phys_h = (client.bottom - client.top).max(1) as u32;
    let w = (phys_w as f32) / scale;
    let h = (phys_h as f32) / scale;

    let rt = match &st.render_target {
        Some(existing) => {
            unsafe {
                existing.SetDpi(dpi, dpi);
                let _ = existing.Resize(&D2D_SIZE_U {
                    width: phys_w,
                    height: phys_h,
                });
            }
            existing.clone()
        }
        None => {
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: dpi,
                dpiY: dpi,
                ..Default::default()
            };
            let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                hwnd,
                pixelSize: D2D_SIZE_U {
                    width: phys_w,
                    height: phys_h,
                },
                presentOptions: D2D1_PRESENT_OPTIONS_NONE,
            };
            match unsafe { st.d2d_factory.CreateHwndRenderTarget(&props, &hwnd_props) } {
                Ok(created) => {
                    unsafe {
                        created.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                    }
                    st.render_target = Some(created.clone());
                    created
                }
                Err(_) => return,
            }
        }
    };

    // Snapshot all daemon & popup state in one short lock so painting never stalls typing!
    let (
        layout,
        theme,
        font_size,
        page_size,
        inline_preview,
        script_mode,
        trad_quotes,
        pred_enabled,
        pred_sens,
        smart_spacing,
        smart_punct,
        shift_toggle,
        emoji_candidates,
        expressive_helpers,
        fuzzy,
        default_en_in_code,
        english_apps,
        auto_check_updates,
        mem_stats,
        custom_phrases,
        top_learned,
        banned_words,
    ) = {
        let pm = lock_or_recover(&st.popup_model);
        let sh = lock_or_recover(&st.shared);
        (
            pm.layout,
            pm.theme,
            pm.font_size,
            sh.engine.config.page_size.clamp(5, 9),
            sh.engine.config.inline_preview,
            sh.engine.config.decoder.script_mode,
            sh.engine.config.traditional_corner_quotes,
            sh.engine.config.prediction.enabled,
            sh.engine.config.prediction.sensitivity,
            sh.engine.config.decoder.smart_spacing,
            sh.engine.config.smart_punctuation,
            sh.shift_toggle,
            sh.engine.config.decoder.emoji_candidates,
            sh.engine.config.decoder.expressive_helpers,
            sh.engine.config.decoder.fuzzy,
            sh.default_en_in_code,
            sh.english_apps.clone(),
            sh.auto_check_updates,
            sh.engine.memory.stats_summary(),
            sh.engine.memory.list_custom_phrases(60),
            sh.engine.memory.list_top_learned(60),
            sh.engine.memory.list_banned(),
        )
    };
    let update_state = st.updater.state();

    if font_size != st.preview_fs {
        if let Ok(pf) = create_text_formats(&st.dwrite_factory, font_size) {
            st.preview_formats = pf;
            st.preview_fs = font_size;
        }
    }

    let pal = palette(st.dark);
    let hovered = st.hovered_idx;
    st.hit_boxes.clear();

    unsafe {
        rt.BeginDraw();
        rt.Clear(Some(&pal.bg));

        let Ok(b_sidebar) = rt.CreateSolidColorBrush(&pal.sidebar, None) else { let _ = rt.EndDraw(None, None); return; };
        let Ok(b_card) = rt.CreateSolidColorBrush(&pal.card, None) else { let _ = rt.EndDraw(None, None); return; };
        let Ok(b_border) = rt.CreateSolidColorBrush(&pal.border, None) else { let _ = rt.EndDraw(None, None); return; };
        let Ok(b_text) = rt.CreateSolidColorBrush(&pal.text, None) else { let _ = rt.EndDraw(None, None); return; };
        let Ok(b_muted) = rt.CreateSolidColorBrush(&pal.muted, None) else { let _ = rt.EndDraw(None, None); return; };
        let Ok(b_accent) = rt.CreateSolidColorBrush(&pal.accent, None) else { let _ = rt.EndDraw(None, None); return; };
        let Ok(b_accent_bg) = rt.CreateSolidColorBrush(&pal.accent_bg, None) else { let _ = rt.EndDraw(None, None); return; };
        let Ok(b_hover) = rt.CreateSolidColorBrush(&pal.hover, None) else { let _ = rt.EndDraw(None, None); return; };
        let Ok(b_pill_off) = rt.CreateSolidColorBrush(&pal.pill_off, None) else { let _ = rt.EndDraw(None, None); return; };
        let Ok(b_danger) = rt.CreateSolidColorBrush(&pal.danger, None) else { let _ = rt.EndDraw(None, None); return; };
        let Ok(b_danger_bg) = rt.CreateSolidColorBrush(&pal.danger_bg, None) else { let _ = rt.EndDraw(None, None); return; };

        let rt_base: ID2D1RenderTarget = rt.clone().into();

        // Sidebar background & divider
        rt.FillRectangle(
            &D2D_RECT_F {
                left: 0.0,
                top: 0.0,
                right: SIDEBAR_W,
                bottom: h,
            },
            &b_sidebar,
        );
        rt.DrawLine(
            D2D_POINT_2F { x: SIDEBAR_W, y: 0.0 },
            D2D_POINT_2F { x: SIDEBAR_W, y: h },
            &b_border,
            1.0,
            None,
        );

        // Brand Header
        draw_str(&rt_base, &st.fmt_brand, "夜录 · Yelu", rect(18.0, 18.0, SIDEBAR_W - 16.0, 44.0), &b_text);
        let ver_s = format!("v{CURRENT_VERSION} · Offline Rust IME");
        draw_str(&rt_base, &st.fmt_small, &ver_s, rect(18.0, 44.0, SIDEBAR_W - 12.0, 62.0), &b_muted);

        // Sidebar Tabs
        let tabs = [
            (SettingsTab::Appearance, "Appearance"),
            (SettingsTab::InputApps, "Input & Apps"),
            (SettingsTab::Dictionary, "Dictionary & Bans"),
            (SettingsTab::ShortcutsUpdates, "Shortcuts & Updates"),
        ];
        for (i, (tab, label)) in tabs.into_iter().enumerate() {
            let r = rect(12.0, 82.0 + (i as f32) * 42.0, SIDEBAR_W - 12.0, 118.0 + (i as f32) * 42.0);
            let idx = st.hit_boxes.len();
            st.hit_boxes.push(HitBox {
                rect: r,
                action: HitAction::SwitchTab(tab),
            });
            let active = st.tab == tab;
            if active {
                rt.FillRoundedRectangle(&rr(r, 7.0), &b_accent_bg);
                rt.FillRoundedRectangle(
                    &rr(rect(r.left + 2.0, r.top + 8.0, r.left + 5.0, r.bottom - 8.0), 1.5),
                    &b_accent,
                );
            } else if hovered == Some(idx) {
                rt.FillRoundedRectangle(&rr(r, 7.0), &b_hover);
            }
            draw_str(
                &rt_base,
                &st.fmt_section,
                label,
                rect(r.left + 14.0, r.top, r.right - 8.0, r.bottom),
                if active { &b_accent } else { &b_text },
            );
        }

        // Content area coordinates
        let cx = SIDEBAR_W + 24.0;
        let cw = (w - cx - 24.0).max(320.0);

        // Helper closures for buttons/pills/toggles
        let draw_pill = |hit_boxes: &mut Vec<HitBox>,
                         r: D2D_RECT_F,
                         label: &str,
                         selected: bool,
                         danger: bool,
                         action: HitAction| {
            let idx = hit_boxes.len();
            hit_boxes.push(HitBox { rect: r, action });
            let bg = if danger {
                &b_danger_bg
            } else if selected {
                &b_accent_bg
            } else if hovered == Some(idx) {
                &b_hover
            } else {
                &b_pill_off
            };
            let fg = if danger {
                &b_danger
            } else if selected {
                &b_accent
            } else {
                &b_text
            };
            rt.FillRoundedRectangle(&rr(r, 6.0), bg);
            if selected || danger {
                rt.DrawRoundedRectangle(&rr(r, 6.0), fg, 1.0, None);
            }
            draw_str(&rt_base, &st.fmt_center, label, r, fg);
        };

        let draw_toggle = |hit_boxes: &mut Vec<HitBox>,
                           x: f32,
                           y: f32,
                           width: f32,
                           label: &str,
                           on: bool,
                           action: HitAction| {
            let r = rect(x, y, x + width, y + 30.0);
            let idx = hit_boxes.len();
            hit_boxes.push(HitBox { rect: r, action });
            if hovered == Some(idx) {
                rt.FillRoundedRectangle(&rr(r, 6.0), &b_hover);
            }
            draw_str(&rt_base, &st.fmt_body, label, rect(x + 8.0, y, x + width - 52.0, y + 30.0), &b_text);
            let sw = rect(x + width - 44.0, y + 6.0, x + width - 8.0, y + 24.0);
            rt.FillRoundedRectangle(&rr(sw, 9.0), if on { &b_accent } else { &b_pill_off });
            rt.DrawRoundedRectangle(&rr(sw, 9.0), &b_border, 1.0, None);
            let knob_x = if on { sw.right - 15.0 } else { sw.left + 3.0 };
            rt.FillRoundedRectangle(
                &rr(rect(knob_x, sw.top + 3.0, knob_x + 12.0, sw.bottom - 3.0), 6.0),
                if on { &b_card } else { &b_muted },
            );
        };

        match st.tab {
            SettingsTab::Appearance => {
                draw_str(&rt_base, &st.fmt_title, "Appearance & Live Preview", rect(cx, 16.0, cx + cw, 46.0), &b_text);

                // Live Direct2D Candidate Popup Preview Stage!
                let stage_h = if layout == PopupLayout::Vertical {
                    (46.0 + (page_size.min(6) as f32) * (font_size.row_height() + 3.0) + 34.0).clamp(150.0, 260.0)
                } else {
                    132.0
                };
                let stage = rect(cx, 54.0, cx + cw, 54.0 + stage_h);
                rt.FillRoundedRectangle(&rr(stage, 10.0), &b_card);
                rt.DrawRoundedRectangle(&rr(stage, 10.0), &b_border, 1.0, None);
                draw_str(
                    &rt_base,
                    &st.fmt_small,
                    "LIVE CANDIDATE POPUP PREVIEW",
                    rect(stage.left + 14.0, stage.top + 8.0, stage.right - 14.0, stage.top + 24.0),
                    &b_muted,
                );

                let preview_model = sample_preview_model(layout, theme, font_size, page_size);
                let (pw, ph) = measure_popup_dips(
                    &st.dwrite_factory,
                    &st.preview_formats,
                    st.font_fallback.as_ref(),
                    &preview_model,
                );
                let fit_w = pw.min(cw - 28.0);
                let fit_h = ph.min(stage_h - 34.0);
                let px = stage.left + ((cw - fit_w) * 0.5).max(14.0);
                let py = stage.top + 28.0 + ((stage_h - 34.0 - fit_h) * 0.5).max(0.0);
                let preview_dark = resolve_dark_mode(theme, st.dark);
                draw_candidate_surface(
                    &rt_base,
                    &st.dwrite_factory,
                    &st.preview_formats,
                    st.font_fallback.as_ref(),
                    &preview_model,
                    preview_dark,
                    px,
                    py,
                    fit_w,
                    fit_h,
                    None,
                    None,
                    None,
                    None,
                    None,
                    true,
                );

                let mut y = stage.bottom + 18.0;
                // Layout row
                draw_str(&rt_base, &st.fmt_section, "Layout", rect(cx, y, cx + 140.0, y + 30.0), &b_text);
                draw_pill(&mut st.hit_boxes, rect(cx + 150.0, y, cx + 310.0, y + 30.0), "Horizontal Strip", layout == PopupLayout::Horizontal, false, HitAction::SetLayout(PopupLayout::Horizontal));
                draw_pill(&mut st.hit_boxes, rect(cx + 320.0, y, cx + 470.0, y + 30.0), "Vertical List", layout == PopupLayout::Vertical, false, HitAction::SetLayout(PopupLayout::Vertical));
                y += 42.0;

                // Theme row
                draw_str(&rt_base, &st.fmt_section, "Theme", rect(cx, y, cx + 140.0, y + 30.0), &b_text);
                draw_pill(&mut st.hit_boxes, rect(cx + 150.0, y, cx + 260.0, y + 30.0), "Auto (System)", theme == PopupTheme::Auto, false, HitAction::SetTheme(PopupTheme::Auto));
                draw_pill(&mut st.hit_boxes, rect(cx + 270.0, y, cx + 360.0, y + 30.0), "Dark", theme == PopupTheme::Dark, false, HitAction::SetTheme(PopupTheme::Dark));
                draw_pill(&mut st.hit_boxes, rect(cx + 370.0, y, cx + 460.0, y + 30.0), "Light", theme == PopupTheme::Light, false, HitAction::SetTheme(PopupTheme::Light));
                y += 42.0;

                // Font size row
                draw_str(&rt_base, &st.fmt_section, "Font Size", rect(cx, y, cx + 140.0, y + 30.0), &b_text);
                draw_pill(&mut st.hit_boxes, rect(cx + 150.0, y, cx + 240.0, y + 30.0), "Small", font_size == PopupFontSize::Small, false, HitAction::SetFontSize(PopupFontSize::Small));
                draw_pill(&mut st.hit_boxes, rect(cx + 250.0, y, cx + 350.0, y + 30.0), "Medium", font_size == PopupFontSize::Medium, false, HitAction::SetFontSize(PopupFontSize::Medium));
                draw_pill(&mut st.hit_boxes, rect(cx + 360.0, y, cx + 450.0, y + 30.0), "Large", font_size == PopupFontSize::Large, false, HitAction::SetFontSize(PopupFontSize::Large));
                y += 42.0;

                // Candidates per Page (5..9)
                draw_str(&rt_base, &st.fmt_section, "Candidates / Page", rect(cx, y, cx + 140.0, y + 30.0), &b_text);
                for (i, n) in (5usize..=9).enumerate() {
                    let bx = cx + 150.0 + (i as f32) * 52.0;
                    draw_pill(&mut st.hit_boxes, rect(bx, y, bx + 44.0, y + 30.0), &n.to_string(), page_size == n, false, HitAction::SetPageSize(n));
                }
                y += 46.0;

                // Inline candidate preview toggle
                draw_toggle(
                    &mut st.hit_boxes,
                    cx,
                    y,
                    cw,
                    "Inline Candidate Preview (show top Chinese candidate underlined at caret)",
                    inline_preview,
                    HitAction::ToggleInlinePreview,
                );
            }

            SettingsTab::InputApps => {
                draw_str(&rt_base, &st.fmt_title, "Input Behavior & Per-App Rules", rect(cx, 16.0, cx + cw, 44.0), &b_text);

                let mut y = 54.0;
                // Script mode
                draw_str(&rt_base, &st.fmt_section, "Character Set", rect(cx, y, cx + 130.0, y + 28.0), &b_text);
                draw_pill(&mut st.hit_boxes, rect(cx + 136.0, y, cx + 258.0, y + 28.0), "Simplified 简体", script_mode == ScriptMode::Simplified, false, HitAction::SetScript(ScriptMode::Simplified));
                draw_pill(&mut st.hit_boxes, rect(cx + 266.0, y, cx + 392.0, y + 28.0), "Traditional 繁体", script_mode == ScriptMode::Traditional, false, HitAction::SetScript(ScriptMode::Traditional));
                draw_pill(&mut st.hit_boxes, rect(cx + 400.0, y, cx + 516.0, y + 28.0), "Both 简繁", script_mode == ScriptMode::Both, false, HitAction::SetScript(ScriptMode::Both));
                y += 38.0;

                // Auto-Prediction sensitivity
                draw_str(&rt_base, &st.fmt_section, "Auto-Prediction", rect(cx, y, cx + 130.0, y + 28.0), &b_text);
                draw_pill(&mut st.hit_boxes, rect(cx + 136.0, y, cx + 206.0, y + 28.0), if pred_enabled { "On" } else { "Off" }, pred_enabled, false, HitAction::TogglePrediction);
                draw_pill(&mut st.hit_boxes, rect(cx + 216.0, y, cx + 324.0, y + 28.0), "Conservative", pred_enabled && pred_sens == PredictionSensitivity::Conservative, false, HitAction::SetPredSens(PredictionSensitivity::Conservative));
                draw_pill(&mut st.hit_boxes, rect(cx + 332.0, y, cx + 426.0, y + 28.0), "Balanced", pred_enabled && pred_sens == PredictionSensitivity::Balanced, false, HitAction::SetPredSens(PredictionSensitivity::Balanced));
                draw_pill(&mut st.hit_boxes, rect(cx + 434.0, y, cx + 536.0, y + 28.0), "Aggressive", pred_enabled && pred_sens == PredictionSensitivity::Aggressive, false, HitAction::SetPredSens(PredictionSensitivity::Aggressive));
                y += 40.0;

                // Two-column toggles
                let half = (cw - 16.0) * 0.5;
                draw_toggle(&mut st.hit_boxes, cx, y, half, "Smart ZH/EN Spacing", smart_spacing, HitAction::ToggleSmartSpacing);
                draw_toggle(&mut st.hit_boxes, cx + half + 16.0, y, half, "Smart Chinese Punctuation (Ctrl+.)", smart_punct, HitAction::ToggleSmartPunct);
                y += 32.0;
                draw_toggle(&mut st.hit_boxes, cx, y, half, "Shift Tap Toggles 中 / 英", shift_toggle, HitAction::ToggleShiftToggle);
                draw_toggle(&mut st.hit_boxes, cx + half + 16.0, y, half, "Traditional Corner Quotes (「」)", trad_quotes, HitAction::ToggleTradQuotes);
                y += 32.0;
                draw_toggle(&mut st.hit_boxes, cx, y, half, "Inline Emoji Candidates (kaixin → 😊)", emoji_candidates, HitAction::ToggleEmoji);
                draw_toggle(&mut st.hit_boxes, cx + half + 16.0, y, half, "Date/Time (rq/sj) & v-Mode (v123)", expressive_helpers, HitAction::ToggleExpressive);
                y += 42.0;

                // Fuzzy Pinyin pills
                draw_str(&rt_base, &st.fmt_section, "Fuzzy Pinyin (模糊音)", rect(cx, y, cx + cw, y + 22.0), &b_text);
                y += 26.0;
                let fuzzy_items = [
                    ("z ↔ zh", fuzzy.z_zh),
                    ("c ↔ ch", fuzzy.c_ch),
                    ("s ↔ sh", fuzzy.s_sh),
                    ("n ↔ l", fuzzy.n_l),
                    ("f ↔ h", fuzzy.f_h),
                    ("r ↔ l", fuzzy.r_l),
                    ("an ↔ ang", fuzzy.an_ang),
                    ("en ↔ eng", fuzzy.en_eng),
                    ("in ↔ ing", fuzzy.in_ing),
                ];
                for (i, (lbl, on)) in fuzzy_items.into_iter().enumerate() {
                    let col = (i % 5) as f32;
                    let row = (i / 5) as f32;
                    let px = cx + col * 116.0;
                    let py = y + row * 34.0;
                    draw_pill(&mut st.hit_boxes, rect(px, py, px + 108.0, py + 26.0), lbl, on, false, HitAction::ToggleFuzzy(i as u8));
                }
                y += 78.0;

                // Per-App English Mode card
                let card = rect(cx, y, cx + cw, 560.0);
                rt.FillRoundedRectangle(&rr(card, 10.0), &b_card);
                rt.DrawRoundedRectangle(&rr(card, 10.0), &b_border, 1.0, None);
                draw_toggle(
                    &mut st.hit_boxes,
                    cx + 10.0,
                    y + 8.0,
                    cw - 20.0,
                    "Default English in Code Editors & Terminals (VS Code, Terminal, PowerShell, etc.)",
                    default_en_in_code,
                    HitAction::ToggleDefaultEnCode,
                );
                draw_str(
                    &rt_base,
                    &st.fmt_small,
                    "Additional custom English-default apps (click a chip to remove):",
                    rect(cx + 14.0, y + 42.0, cx + cw - 14.0, y + 60.0),
                    &b_muted,
                );

                // Custom app chips
                let mut chip_x = cx + 14.0;
                let mut chip_y = y + 66.0;
                if english_apps.is_empty() {
                    draw_str(&rt_base, &st.fmt_small, "None added yet — type an .exe name below.", rect(chip_x, chip_y, cx + cw - 14.0, chip_y + 22.0), &b_muted);
                } else {
                    for app in &english_apps {
                        let cw_pill = ((app.len() as f32) * 7.6 + 34.0).clamp(74.0, 190.0);
                        if chip_x + cw_pill > cx + cw - 14.0 {
                            chip_x = cx + 14.0;
                            chip_y += 30.0;
                            if chip_y > 480.0 {
                                break;
                            }
                        }
                        let lbl = format!("{app} ×");
                        draw_pill(&mut st.hit_boxes, rect(chip_x, chip_y, chip_x + cw_pill, chip_y + 24.0), &lbl, true, false, HitAction::RemoveEnglishApp(app.clone()));
                        chip_x += cw_pill + 8.0;
                    }
                }

                // Add button next to Win32 EDIT (`edit_app` is at cx+12, y=494, w=220)
                draw_pill(&mut st.hit_boxes, rect(cx + 242.0, 493.0, cx + 334.0, 521.0), "+ Add App", true, false, HitAction::AddEnglishApp);
            }

            SettingsTab::Dictionary => {
                draw_str(&rt_base, &st.fmt_title, "Personal Dictionary & Banned Words", rect(cx, 16.0, cx + cw, 44.0), &b_text);

                // Stats summary strip
                let stats_str = format!(
                    "Learned words: {}   ·   Bigrams: {}   ·   Neural cache: {}   ·   Banned: {}",
                    mem_stats.0, mem_stats.1, mem_stats.2, mem_stats.3
                );
                draw_str(&rt_base, &st.fmt_small, &stats_str, rect(cx, 48.0, cx + cw, 68.0), &b_muted);

                // Teach custom phrase card (EDIT controls sit at y=122)
                let teach_card = rect(cx, 76.0, cx + cw, 164.0);
                rt.FillRoundedRectangle(&rr(teach_card, 10.0), &b_card);
                rt.DrawRoundedRectangle(&rr(teach_card, 10.0), &b_border, 1.0, None);
                draw_str(&rt_base, &st.fmt_section, "Teach Custom Phrase / Shortcut", rect(cx + 12.0, 84.0, cx + cw - 12.0, 104.0), &b_text);
                draw_str(&rt_base, &st.fmt_small, "Pinyin / Code", rect(cx + 12.0, 104.0, cx + 162.0, 120.0), &b_muted);
                draw_str(&rt_base, &st.fmt_small, "Word or Phrase", rect(cx + 174.0, 104.0, cx + 414.0, 120.0), &b_muted);
                draw_pill(&mut st.hit_boxes, rect(cx + 426.0, 120.0, cx + 528.0, 149.0), "+ Teach", true, false, HitAction::TeachPhrase);

                // Split lists: Left = Custom & Learned Phrases, Right = Banned Words (Ctrl+Del)
                let list_top = 178.0;
                let list_bot = 508.0;
                let left_w = (cw - 14.0) * 0.56;
                let right_x = cx + left_w + 14.0;
                let right_w = cw - left_w - 14.0;

                // Left Card: Custom & Learned Phrases
                let left_card = rect(cx, list_top, cx + left_w, list_bot);
                rt.FillRoundedRectangle(&rr(left_card, 10.0), &b_card);
                rt.DrawRoundedRectangle(&rr(left_card, 10.0), &b_border, 1.0, None);
                draw_str(&rt_base, &st.fmt_section, "Custom & Top Learned Phrases (scroll)", rect(cx + 12.0, list_top + 8.0, cx + left_w - 12.0, list_top + 30.0), &b_text);

                // Build combined display rows: custom overrides first, then top unigrams
                let mut phrase_rows: Vec<(String, Option<String>, String)> = Vec::new();
                for (py, word, _) in &custom_phrases {
                    phrase_rows.push((format!("{py}  →  {word}"), Some(py.clone()), word.clone()));
                }
                for (word, _) in &top_learned {
                    if !custom_phrases.iter().any(|(_, w, _)| w == word) {
                        phrase_rows.push((word.clone(), None, word.clone()));
                    }
                }
                let max_rows = 9usize;
                let max_scroll = phrase_rows.len().saturating_sub(max_rows) as i32;
                st.dict_scroll = st.dict_scroll.clamp(0, max_scroll);
                if phrase_rows.is_empty() {
                    draw_str(&rt_base, &st.fmt_small, "No learned phrases yet. Type or teach one above!", rect(cx + 12.0, list_top + 42.0, cx + left_w - 12.0, list_top + 66.0), &b_muted);
                } else {
                    for (row_i, (label, py_opt, word)) in phrase_rows
                        .iter()
                        .skip(st.dict_scroll as usize)
                        .take(max_rows)
                        .enumerate()
                    {
                        let ry = list_top + 36.0 + (row_i as f32) * 31.0;
                        draw_str(&rt_base, &st.fmt_body, label, rect(cx + 12.0, ry, cx + left_w - 78.0, ry + 26.0), &b_text);
                        let act = match py_opt {
                            Some(py) => HitAction::RemoveCustomPhrase(py.clone(), word.clone()),
                            None => HitAction::ForgetWord(word.clone()),
                        };
                        draw_pill(&mut st.hit_boxes, rect(cx + left_w - 72.0, ry + 1.0, cx + left_w - 10.0, ry + 25.0), "Forget", false, false, act);
                    }
                }

                // Right Card: Banned Words
                let right_card = rect(right_x, list_top, right_x + right_w, list_bot);
                rt.FillRoundedRectangle(&rr(right_card, 10.0), &b_card);
                rt.DrawRoundedRectangle(&rr(right_card, 10.0), &b_border, 1.0, None);
                draw_str(&rt_base, &st.fmt_section, "Banned (Ctrl+Del)", rect(right_x + 12.0, list_top + 8.0, right_x + right_w - 84.0, list_top + 30.0), &b_text);
                if !banned_words.is_empty() {
                    draw_pill(&mut st.hit_boxes, rect(right_x + right_w - 82.0, list_top + 7.0, right_x + right_w - 10.0, list_top + 30.0), "Unban All", false, false, HitAction::UnbanAll);
                }

                let max_ban_scroll = banned_words.len().saturating_sub(max_rows) as i32;
                st.ban_scroll = st.ban_scroll.clamp(0, max_ban_scroll);
                if banned_words.is_empty() {
                    draw_str(&rt_base, &st.fmt_small, "No banned candidates.", rect(right_x + 12.0, list_top + 42.0, right_x + right_w - 12.0, list_top + 66.0), &b_muted);
                } else {
                    for (row_i, word) in banned_words
                        .iter()
                        .skip(st.ban_scroll as usize)
                        .take(max_rows)
                        .enumerate()
                    {
                        let ry = list_top + 36.0 + (row_i as f32) * 31.0;
                        draw_str(&rt_base, &st.fmt_body, word, rect(right_x + 12.0, ry, right_x + right_w - 76.0, ry + 26.0), &b_text);
                        draw_pill(&mut st.hit_boxes, rect(right_x + right_w - 70.0, ry + 1.0, right_x + right_w - 10.0, ry + 25.0), "Unban", true, false, HitAction::UnbanWord(word.clone()));
                    }
                }

                // Bottom actions bar
                draw_pill(&mut st.hit_boxes, rect(cx, 522.0, cx + 170.0, 552.0), "Open Data Folder...", false, false, HitAction::OpenDataDir);
                draw_pill(&mut st.hit_boxes, rect(cx + cw - 186.0, 522.0, cx + cw, 552.0), "Reset All Learning...", false, true, HitAction::ResetAllMemory);
            }

            SettingsTab::ShortcutsUpdates => {
                draw_str(&rt_base, &st.fmt_title, "Keyboard Shortcuts & Updates", rect(cx, 16.0, cx + cw, 44.0), &b_text);

                // Shortcuts table card
                let sc_card = rect(cx, 54.0, cx + cw, 412.0);
                rt.FillRoundedRectangle(&rr(sc_card, 10.0), &b_card);
                rt.DrawRoundedRectangle(&rr(sc_card, 10.0), &b_border, 1.0, None);
                let shortcuts = [
                    ("Space / 1–9 / Click", "Commit highlighted or numbered candidate / fragment"),
                    ("Arrow Keys / Scroll Wheel", "Navigate candidates & flip pages (adapts to Horizontal/Vertical)"),
                    ("Tab", "Accept highlighted proactive Auto-联想 prediction (chains)"),
                    ("Shift (tap) / Ctrl+Space", "Toggle Chinese IME ↔ English passthrough (中 ↔ 英)"),
                    ("Ctrl+.", "Toggle Smart Chinese Punctuation (。 ↔ .)"),
                    ("Ctrl+Left / Right / Home / End", "Move editing caret inside active preedit buffer"),
                    ("Ctrl+Shift+P", "Quick-toggle proactive post-commit Auto-联想"),
                    ("Ctrl+Del / Right-Click", "Ban/forget candidate (recoverable in Dictionary tab)"),
                    ("uXXXX  (e.g. u30ede)", "Direct Unicode hex lookup (full CJK Ext A–J)"),
                    ("v / v123 / vg / vs / va / ve", "Symbols, Chinese & financial numerals, Greek, math, emoji"),
                    ("rq / sj / xq", "Dynamic local date, time, and weekday candidates"),
                    ("Enter / Backspace", "Commit raw ASCII literally / undo locked fragment in 1 key"),
                ];
                for (i, (key, desc)) in shortcuts.into_iter().enumerate() {
                    let ry = 64.0 + (i as f32) * 28.0;
                    draw_str(&rt_base, &st.fmt_section, key, rect(cx + 14.0, ry, cx + 220.0, ry + 24.0), &b_accent);
                    draw_str(&rt_base, &st.fmt_body, desc, rect(cx + 228.0, ry, cx + cw - 12.0, ry + 24.0), &b_text);
                }

                // Live Non-Modal Updates card
                let up_card = rect(cx, 426.0, cx + cw, 554.0);
                rt.FillRoundedRectangle(&rr(up_card, 10.0), &b_card);
                rt.DrawRoundedRectangle(&rr(up_card, 10.0), &b_border, 1.0, None);
                draw_str(
                    &rt_base,
                    &st.fmt_section,
                    &format!("Updates · Current Version v{CURRENT_VERSION}"),
                    rect(cx + 14.0, 436.0, cx + cw - 14.0, 458.0),
                    &b_text,
                );
                let status_txt = match &update_state {
                    UpdateState::Idle => "Ready to check for updates.".to_string(),
                    UpdateState::Checking => "Checking GitHub Releases...".to_string(),
                    UpdateState::UpToDate => format!("夜录 (Yelu) v{CURRENT_VERSION} is up to date."),
                    UpdateState::Available(av) => {
                        let kind = if av.kind == UpdateKind::Patch { "patch" } else { "full" };
                        format!("Update v{} ({kind}) is ready to install!", av.manifest.version)
                    }
                    UpdateState::Downloading { version, percent, is_patch } => {
                        let tag = if *is_patch { "patch" } else { "full" };
                        format!("Downloading v{version} ({tag}) — {percent}%...")
                    }
                    UpdateState::Installing { version } => format!("Launching installer for v{version}..."),
                    UpdateState::Error(e) => format!("Update check error: {e}"),
                };
                draw_str(&rt_base, &st.fmt_body, &status_txt, rect(cx + 14.0, 462.0, cx + cw - 14.0, 484.0), &b_muted);

                draw_pill(&mut st.hit_boxes, rect(cx + 14.0, 494.0, cx + 168.0, 524.0), "Check for Updates", false, false, HitAction::CheckUpdates);
                if matches!(update_state, UpdateState::Available(_)) {
                    draw_pill(&mut st.hit_boxes, rect(cx + 178.0, 494.0, cx + 318.0, 524.0), "Install Update", true, false, HitAction::InstallUpdate);
                }
                draw_toggle(&mut st.hit_boxes, cx + cw - 230.0, 494.0, 216.0, "Auto-Check Daily", auto_check_updates, HitAction::ToggleAutoUpdates);
            }
        }

        // Subtle bottom status banner feedback (e.g., "Taught yl → 夜录")
        if let Some(ref banner) = st.status_banner {
            draw_str(&rt_base, &st.fmt_small, banner, rect(cx, h - 28.0, cx + cw, h - 8.0), &b_accent);
        }

        if let Err(e) = rt.EndDraw(None, None) {
            if e.code() == D2DERR_RECREATE_TARGET {
                st.render_target = None;
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
    }
}

fn sample_preview_model(
    layout: PopupLayout,
    theme: PopupTheme,
    font_size: PopupFontSize,
    page_size: usize,
) -> PopupModel {
    let all = vec![
        CandidateView {
            text: "我们明天见".into(),
            hint: String::new(),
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
            text: "𰻞𰻞面".into(),
            hint: "U+30EDE".into(),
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
        CandidateView {
            text: "夜录".into(),
            hint: String::new(),
            is_prediction: false,
            is_english: false,
        },
        CandidateView {
            text: "输入法".into(),
            hint: String::new(),
            is_prediction: false,
            is_english: false,
        },
        CandidateView {
            text: "汉字".into(),
            hint: String::new(),
            is_prediction: false,
            is_english: false,
        },
    ];
    PopupModel {
        visible: true,
        preedit: "我men'ming'tian'jian".into(),
        preedit_cursor_chars: 7,
        locked_prefix_chars: 1,
        page_index: 0,
        selected_index: 0,
        total_pages: 3,
        page_size: page_size.clamp(5, 9),
        candidates: all.into_iter().take(page_size.clamp(5, 9)).collect(),
        layout,
        theme,
        font_size,
        ..Default::default()
    }
}

fn draw_str(
    rt: &ID2D1RenderTarget,
    fmt: &IDWriteTextFormat,
    text: &str,
    r: D2D_RECT_F,
    brush: &ID2D1SolidColorBrush,
) {
    let wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        rt.DrawText(
            &wide,
            fmt,
            &r,
            brush,
            D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT | D2D1_DRAW_TEXT_OPTIONS_CLIP,
            windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

fn rect(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left,
        top,
        right,
        bottom,
    }
}

fn rr(r: D2D_RECT_F, rad: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT {
        rect: r,
        radiusX: rad,
        radiusY: rad,
    }
}

fn rgba(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}
