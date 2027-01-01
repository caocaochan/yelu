//! Native Win32 + Direct2D + DirectWrite + Windows 11 DWM Acrylic Candidate Popup.
//!
//! Features:
//! - Sub-millisecond paint times & razor-sharp HiDPI DirectWrite text + Plangothic Ext B–J fallback
//! - Horizontal Strip & Compact Vertical List layouts
//! - System Auto / Dark / Light theme & Small / Medium / Large font sizes (live hot-reload)
//! - Mouse-clickable candidate pills & `‹` / `›` page buttons with smooth hover highlights
//!   (dispatches via SendInput with WS_EX_NOACTIVATE so the host app never loses focus!)
//! - Sleek `Tab` keycap hint chip in Proactive Chinese Auto-联想 mode

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use std::time::Instant;

use ime_ipc::{CandidateView, WM_YELU_SELECT_CANDIDATE};
use crate::pipe_server::{flip_active_page, lock_or_recover, SharedDaemonState};
use windows::core::{w, HRESULT, Interface, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_POINT_2F, D2D_RECT_F,
    D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Factory, ID2D1HwndRenderTarget, ID2D1SolidColorBrush,
    D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_HWND_RENDER_TARGET_PROPERTIES,
    D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
    D2D1_ROUNDED_RECT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteFactory2, IDWriteFontFallback, IDWriteTextFormat,
    IDWriteTextLayout, IDWriteTextLayout2, DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL,
    DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_MEDIUM, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
    DWRITE_TEXT_METRICS, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
    DWRITE_UNICODE_RANGE, DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMWA_SYSTEMBACKDROP_TYPE,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    AddFontResourceExW, BeginPaint, EndPaint, GetMonitorInfoW, InvalidateRect, MonitorFromPoint,
    FR_PRIVATE, MONITORINFO, MONITOR_DEFAULTTONEAREST, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, TrackMouseEvent, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
    TME_LEAVE, TRACKMOUSEEVENT, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetClientRect, GetWindowLongPtrW, KillTimer, LoadCursorW,
    PostMessageW, RegisterClassExW, SetCursor, SetTimer, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, HTCLIENT, HWND_TOPMOST,
    IDC_ARROW, IDC_HAND, SWP_NOACTIVATE, SW_HIDE, SW_SHOWNOACTIVATE, WM_APP, WM_CREATE,
    WM_DPICHANGED, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_PAINT,
    WM_SETCURSOR, WM_SETTINGCHANGE, WM_TIMER, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

pub const WM_IME_UPDATE_UI: u32 = WM_APP + 1;
const WM_MOUSELEAVE_CODE: u32 = 0x02A3;
const MA_NOACTIVATE: isize = 3;
const DWMSBT_TRANSIENTWINDOW: i32 = 3; // Windows 11 native Acrylic backdrop
const HUD_TIMER_ID: usize = 0x7E10;
const D2DERR_RECREATE_TARGET: HRESULT = HRESULT(0x8899_000C_u32 as i32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PopupLayout {
    #[default]
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PopupTheme {
    #[default]
    Auto,
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PopupFontSize {
    Small,
    #[default]
    Medium,
    Large,
}

impl PopupFontSize {
    fn candidate_px(self) -> f32 {
        match self {
            PopupFontSize::Small => 14.0,
            PopupFontSize::Medium => 16.0,
            PopupFontSize::Large => 19.0,
        }
    }

    fn preedit_px(self) -> f32 {
        match self {
            PopupFontSize::Small => 12.0,
            PopupFontSize::Medium => 13.5,
            PopupFontSize::Large => 15.0,
        }
    }

    fn row_height(self) -> f32 {
        match self {
            PopupFontSize::Small => 30.0,
            PopupFontSize::Medium => 34.0,
            PopupFontSize::Large => 40.0,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PopupModel {
    pub visible: bool,
    pub caret_x: i32,
    pub caret_y: i32,
    pub caret_h: i32,
    pub preedit: String,
    pub preedit_cursor_chars: usize,
    pub ghost_preview: Option<String>,
    pub prediction_mode: bool,
    pub page_index: usize,
    pub selected_index: usize,
    pub total_pages: usize,
    pub candidates: Vec<CandidateView>,
    pub layout: PopupLayout,
    pub theme: PopupTheme,
    pub font_size: PopupFontSize,
    /// Brief near-caret mode toast (`中` / `英` / `标点 。` / `标点 .`).
    pub hud_label: Option<String>,
    pub hud_expires_at: Option<Instant>,
}

struct PopupState {
    model: Arc<Mutex<PopupModel>>,
    shared: Arc<Mutex<SharedDaemonState>>,
    d2d_factory: ID2D1Factory,
    dwrite_factory: IDWriteFactory,
    font_fallback: Option<IDWriteFontFallback>,
    render_target: Option<ID2D1HwndRenderTarget>,
    fmt_preedit: IDWriteTextFormat,
    fmt_candidate: IDWriteTextFormat,
    fmt_badge: IDWriteTextFormat,
    fmt_chip: IDWriteTextFormat,
    active_font_size: PopupFontSize,
    system_dark_mode: bool,
    dark_mode: bool,
    // Hit-test rects in logical DIPs for mouse hover & click!
    cand_rects: Vec<D2D_RECT_F>,
    prev_page_rect: Option<D2D_RECT_F>,
    next_page_rect: Option<D2D_RECT_F>,
    hovered_cand: Option<usize>,
    hovered_page_btn: Option<i8>, // -1 = prev, +1 = next
    tracking_mouse: bool,
}

/// Privately load bundled Plangothic (`P1` / `P2`) extended Unicode CJK fallback fonts
/// into this process so rare Ext B–J glyphs (e.g., `𰻞` U+30EDE) render with zero tofu boxes.
pub fn load_private_fallback_fonts(font_dir: &Path) -> usize {
    let mut loaded = 0usize;
    if let Ok(entries) = std::fs::read_dir(font_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase());
            if matches!(ext.as_deref(), Some("ttf" | "otf" | "ttc")) {
                let wide = to_wide(path.as_os_str());
                let count = unsafe { AddFontResourceExW(PCWSTR(wide.as_ptr()), FR_PRIVATE, None) };
                if count > 0 {
                    loaded += 1;
                }
            }
        }
    }
    loaded
}

/// Query Windows 11 Light/Dark app theme preference.
pub fn is_windows_dark_mode() -> bool {
    let mut value: u32 = 1;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut _),
            Some(&mut size),
        )
    };
    if status.is_ok() {
        value == 0
    } else {
        true
    }
}

fn create_text_formats(
    dwrite: &IDWriteFactory,
    fs: PopupFontSize,
) -> windows::core::Result<(
    IDWriteTextFormat,
    IDWriteTextFormat,
    IDWriteTextFormat,
    IDWriteTextFormat,
)> {
    let fmt_preedit = unsafe {
        let fmt = dwrite.CreateTextFormat(
            w!("Segoe UI Variable"),
            None,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            fs.preedit_px(),
            w!("zh-CN"),
        )?;
        fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
        fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        fmt
    };
    let fmt_candidate = unsafe {
        let fmt = dwrite.CreateTextFormat(
            w!("Microsoft YaHei UI"),
            None,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            fs.candidate_px(),
            w!("zh-CN"),
        )?;
        fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
        fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        fmt
    };
    let fmt_badge = unsafe {
        let fmt = dwrite.CreateTextFormat(
            w!("Segoe UI Variable"),
            None,
            DWRITE_FONT_WEIGHT_MEDIUM,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            11.5,
            w!("zh-CN"),
        )?;
        fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_TRAILING)?;
        fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        fmt
    };
    let fmt_chip = unsafe {
        let fmt = dwrite.CreateTextFormat(
            w!("Segoe UI Variable"),
            None,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            10.5,
            w!("zh-CN"),
        )?;
        fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        fmt
    };
    Ok((fmt_preedit, fmt_candidate, fmt_badge, fmt_chip))
}

pub struct CandidatePopup {
    hwnd: HWND,
    _model: Arc<Mutex<PopupModel>>,
}

impl CandidatePopup {
    pub fn create(
        model: Arc<Mutex<PopupModel>>,
        shared: Arc<Mutex<SharedDaemonState>>,
    ) -> windows::core::Result<Self> {
        let d2d_factory: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)? };
        let dwrite_factory: IDWriteFactory =
            unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? };

        let (init_fs, init_theme) = {
            let m = lock_or_recover(&model);
            (m.font_size, m.theme)
        };
        let (fmt_preedit, fmt_candidate, fmt_badge, fmt_chip) =
            create_text_formats(&dwrite_factory, init_fs)?;

        let font_fallback = build_cjk_ext_font_fallback(&dwrite_factory);
        let system_dark_mode = is_windows_dark_mode();
        let dark_mode = resolve_dark_mode(init_theme, system_dark_mode);
        let state = Box::new(PopupState {
            model: model.clone(),
            shared,
            d2d_factory,
            dwrite_factory,
            font_fallback,
            render_target: None,
            fmt_preedit,
            fmt_candidate,
            fmt_badge,
            fmt_chip,
            active_font_size: init_fs,
            system_dark_mode,
            dark_mode,
            cand_rects: Vec::with_capacity(5),
            prev_page_rect: None,
            next_page_rect: None,
            hovered_cand: None,
            hovered_page_btn: None,
            tracking_mouse: false,
        });

        let hinstance = unsafe { GetModuleHandleW(None)? };
        let class_name = w!("YeluCandidatePopupClass");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(popup_wnd_proc),
            hInstance: hinstance.into(),
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
            lpszClassName: class_name,
            ..Default::default()
        };
        unsafe {
            RegisterClassExW(&wc);
        }

        let state_ptr = Box::into_raw(state);
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                class_name,
                w!("Yelu Candidate Window"),
                WS_POPUP,
                120,
                120,
                420,
                92,
                None,
                None,
                hinstance,
                Some(state_ptr as *const _),
            )?
        };

        apply_win11_acrylic_chrome(hwnd, dark_mode);
        Ok(Self {
            hwnd,
            _model: model,
        })
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Thread-safe update trigger from the Named Pipe worker threads.
    pub fn notify_update(&self) {
        unsafe {
            let _ = PostMessageW(self.hwnd, WM_IME_UPDATE_UI, WPARAM(0), LPARAM(0));
        }
    }
}

fn resolve_dark_mode(theme: PopupTheme, system_dark: bool) -> bool {
    match theme {
        PopupTheme::Auto => system_dark,
        PopupTheme::Dark => true,
        PopupTheme::Light => false,
    }
}

fn apply_win11_acrylic_chrome(hwnd: HWND, dark_mode: bool) {
    unsafe {
        let margins = MARGINS {
            cxLeftWidth: -1,
            cxRightWidth: -1,
            cyTopHeight: -1,
            cyBottomHeight: -1,
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);

        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const _,
            std::mem::size_of_val(&corner) as u32,
        );

        let backdrop = DWMSBT_TRANSIENTWINDOW;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &backdrop as *const _ as *const _,
            std::mem::size_of_val(&backdrop) as u32,
        );

        let dark: i32 = i32::from(dark_mode);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const _ as *const _,
            std::mem::size_of_val(&dark) as u32,
        );
    }
}

fn send_vk_tap(vk: u16) {
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: 0,
                    dwFlags: Default::default(),
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
    ];
    unsafe {
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

fn point_in_rect(x: f32, y: f32, r: D2D_RECT_F) -> bool {
    x >= r.left && x <= r.right && y >= r.top && y <= r.bottom
}

fn sync_appearance(hwnd: HWND, state: &mut PopupState, snap: &PopupModel) {
    if snap.font_size != state.active_font_size {
        if let Ok((fp, fc, fb, fch)) = create_text_formats(&state.dwrite_factory, snap.font_size) {
            state.fmt_preedit = fp;
            state.fmt_candidate = fc;
            state.fmt_badge = fb;
            state.fmt_chip = fch;
            state.active_font_size = snap.font_size;
        }
    }
    let want_dark = resolve_dark_mode(snap.theme, state.system_dark_mode);
    if want_dark != state.dark_mode {
        state.dark_mode = want_dark;
        apply_win11_acrylic_chrome(hwnd, want_dark);
    }
}

unsafe extern "system" fn popup_wnd_proc(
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
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE),
        WM_SETCURSOR => {
            if (lparam.0 & 0xFFFF) as u32 == HTCLIENT {
                let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const PopupState;
                let over_clickable = if !ptr.is_null() {
                    let st = unsafe { &*ptr };
                    st.hovered_cand.is_some() || st.hovered_page_btn.is_some()
                } else {
                    false
                };
                let cursor_id = if over_clickable { IDC_HAND } else { IDC_ARROW };
                if let Ok(hc) = unsafe { LoadCursorW(None, cursor_id) } {
                    unsafe {
                        SetCursor(hc);
                    }
                }
                return LRESULT(1);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_DPICHANGED => {
            unsafe {
                let _ = PostMessageW(hwnd, WM_IME_UPDATE_UI, WPARAM(0), LPARAM(0));
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut PopupState;
            if !ptr.is_null() {
                let state = unsafe { &mut *ptr };
                state.system_dark_mode = is_windows_dark_mode();
                let snap = lock_or_recover(&state.model).clone();
                sync_appearance(hwnd, state, &snap);
                unsafe {
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == HUD_TIMER_ID {
                unsafe {
                    let _ = KillTimer(hwnd, HUD_TIMER_ID);
                }
                let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut PopupState;
                if !ptr.is_null() {
                    let state = unsafe { &mut *ptr };
                    let mut m = lock_or_recover(&state.model);
                    if m.hud_expires_at.is_some_and(|exp| Instant::now() >= exp) {
                        m.hud_label = None;
                        m.hud_expires_at = None;
                    }
                    drop(m);
                    unsafe {
                        let _ = PostMessageW(hwnd, WM_IME_UPDATE_UI, WPARAM(0), LPARAM(0));
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut PopupState;
            if !ptr.is_null() {
                let state = unsafe { &mut *ptr };
                if !state.tracking_mouse {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = unsafe { TrackMouseEvent(&mut tme) };
                    state.tracking_mouse = true;
                }
                let dpi = window_dpi(hwnd);
                let scale = dpi / 96.0;
                let px = (lparam.0 & 0xFFFF) as i16 as f32 / scale;
                let py = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32 / scale;

                let new_cand = state
                    .cand_rects
                    .iter()
                    .position(|&r| point_in_rect(px, py, r));
                let new_page = if state.prev_page_rect.is_some_and(|r| point_in_rect(px, py, r)) {
                    Some(-1)
                } else if state.next_page_rect.is_some_and(|r| point_in_rect(px, py, r)) {
                    Some(1)
                } else {
                    None
                };
                if new_cand != state.hovered_cand || new_page != state.hovered_page_btn {
                    state.hovered_cand = new_cand;
                    state.hovered_page_btn = new_page;
                    let cursor_id = if new_cand.is_some() || new_page.is_some() {
                        IDC_HAND
                    } else {
                        IDC_ARROW
                    };
                    if let Ok(hc) = unsafe { LoadCursorW(None, cursor_id) } {
                        unsafe {
                            SetCursor(hc);
                        }
                    }
                    unsafe {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE_CODE => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut PopupState;
            if !ptr.is_null() {
                let state = unsafe { &mut *ptr };
                state.tracking_mouse = false;
                if state.hovered_cand.is_some() || state.hovered_page_btn.is_some() {
                    state.hovered_cand = None;
                    state.hovered_page_btn = None;
                    unsafe {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut PopupState;
            if !ptr.is_null() {
                let state = unsafe { &mut *ptr };
                let dpi = window_dpi(hwnd);
                let scale = dpi / 96.0;
                let px = (lparam.0 & 0xFFFF) as i16 as f32 / scale;
                let py = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32 / scale;

                if let Some(idx) = state
                    .cand_rects
                    .iter()
                    .position(|&r| point_in_rect(px, py, r))
                {
                    if idx < 9 {
                        // Primary path (UIPI-proof & uXXXX hex-safe): notify the active TSF
                        // session's whitelisted `HWND_MESSAGE` callback window directly so
                        // `ime-tsf.dll` commits inside the host process (even elevated/admin!).
                        let notify_hwnd = state
                            .shared
                            .lock()
                            .ok()
                            .and_then(|st| st.active_notify_hwnd())
                            .unwrap_or(0);
                        let dispatched = if notify_hwnd != 0 {
                            unsafe {
                                PostMessageW(
                                    HWND(notify_hwnd as *mut _),
                                    WM_YELU_SELECT_CANDIDATE,
                                    WPARAM(idx),
                                    LPARAM(0),
                                )
                                .is_ok()
                            }
                        } else {
                            false
                        };
                        if !dispatched && idx < 5 {
                            // Best-effort fallback if callback HWND wasn't registered yet.
                            let pred_mode = lock_or_recover(&state.model).prediction_mode;
                            let vk = if idx == 0 {
                                if pred_mode { 0x09 } else { 0x20 }
                            } else {
                                0x31 + idx as u16
                            };
                            send_vk_tap(vk);
                        }
                    }
                } else if state.prev_page_rect.is_some_and(|r| point_in_rect(px, py, r)) {
                    // Direct in-daemon page flip: zero `SendInput`, works in elevated/admin & hex mode!
                    if flip_active_page(&state.shared, &state.model, false) {
                        unsafe {
                            let _ = PostMessageW(hwnd, WM_IME_UPDATE_UI, WPARAM(0), LPARAM(0));
                        }
                    }
                } else if state.next_page_rect.is_some_and(|r| point_in_rect(px, py, r)) {
                    if flip_active_page(&state.shared, &state.model, true) {
                        unsafe {
                            let _ = PostMessageW(hwnd, WM_IME_UPDATE_UI, WPARAM(0), LPARAM(0));
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_IME_UPDATE_UI => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut PopupState;
            if !ptr.is_null() {
                let state = unsafe { &mut *ptr };
                let snap = lock_or_recover(&state.model).clone();
                sync_appearance(hwnd, state, &snap);

                let has_candidates = snap.visible && (!snap.preedit.is_empty() || !snap.candidates.is_empty());
                let active_hud = !has_candidates
                    && snap.hud_label.is_some()
                    && snap.hud_expires_at.is_some_and(|exp| exp > Instant::now());

                if !has_candidates && !active_hud {
                    state.hovered_cand = None;
                    state.hovered_page_btn = None;
                    unsafe {
                        let _ = KillTimer(hwnd, HUD_TIMER_ID);
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                } else {
                    // Use the TARGET monitor's DPI before moving so cross-monitor mixed-DPI
                    // positioning never mis-sizes or flickers!
                    let dpi = monitor_dpi_at(snap.caret_x, snap.caret_y, hwnd);
                    let scale = dpi / 96.0;
                    let (dip_w, dip_h) = if has_candidates {
                        measure_popup_dips(state, &snap)
                    } else {
                        let label = snap.hud_label.as_deref().unwrap_or("");
                        let tw = measure_text_w(state, &state.fmt_candidate, label, 16.0);
                        ((tw + 26.0).clamp(52.0, 180.0), 34.0)
                    };
                    let phys_w = (dip_w * scale).ceil() as i32;
                    let phys_h = (dip_h * scale).ceil() as i32;
                    let gap_y = (8.0 * scale).round() as i32;
                    let flip_margin = if snap.caret_h >= 12 {
                        snap.caret_h + (8.0 * scale).round() as i32
                    } else {
                        (28.0 * scale).round() as i32
                    };
                    let (pos_x, pos_y) = clamp_popup_to_monitor(
                        snap.caret_x,
                        snap.caret_y,
                        phys_w,
                        phys_h,
                        gap_y,
                        flip_margin,
                    );
                    unsafe {
                        if active_hud {
                            let rem_ms = snap
                                .hud_expires_at
                                .map(|exp| exp.saturating_duration_since(Instant::now()).as_millis() as u32)
                                .unwrap_or(900)
                                .clamp(100, 1500);
                            let _ = SetTimer(hwnd, HUD_TIMER_ID, rem_ms, None);
                        } else {
                            let _ = KillTimer(hwnd, HUD_TIMER_ID);
                        }
                        let _ = SetWindowPos(
                            hwnd,
                            HWND_TOPMOST,
                            pos_x,
                            pos_y,
                            phys_w,
                            phys_h,
                            SWP_NOACTIVATE,
                        );
                        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut PopupState;
            let mut ps = PAINTSTRUCT::default();
            unsafe {
                let _ = BeginPaint(hwnd, &mut ps);
            }
            if !ptr.is_null() {
                let state = unsafe { &mut *ptr };
                paint_popup(hwnd, state);
            }
            unsafe {
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn window_dpi(hwnd: HWND) -> f32 {
    let raw = unsafe { GetDpiForWindow(hwnd) };
    if raw >= 96 { raw as f32 } else { 96.0 }
}

fn monitor_dpi_at(x: i32, y: i32, fallback_hwnd: HWND) -> f32 {
    let hmon = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    let mut dpi_x = 0u32;
    let mut dpi_y = 0u32;
    if unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_ok()
        && dpi_x >= 96
    {
        dpi_x as f32
    } else {
        window_dpi(fallback_hwnd)
    }
}

/// Clamp popup coordinates to the monitor work area containing the caret,
/// flipping cleanly above the caret whenever typing near the bottom of the screen.
fn clamp_popup_to_monitor(
    caret_x: i32,
    caret_y: i32,
    phys_w: i32,
    phys_h: i32,
    gap_y: i32,
    caret_h_est: i32,
) -> (i32, i32) {
    let hmon = unsafe { MonitorFromPoint(POINT { x: caret_x, y: caret_y }, MONITOR_DEFAULTTONEAREST) };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
        let work = mi.rcWork;
        let x = caret_x.clamp(work.left + 8, (work.right - phys_w - 8).max(work.left + 8));
        let below_y = caret_y + gap_y;
        let y = if below_y + phys_h <= work.bottom - 8 {
            below_y.max(work.top + 8)
        } else {
            (caret_y - caret_h_est - phys_h - gap_y)
                .clamp(work.top + 8, (work.bottom - phys_h - 8).max(work.top + 8))
        };
        (x, y)
    } else {
        (caret_x.max(8), (caret_y + gap_y).max(8))
    }
}

fn measure_text_w(state: &PopupState, fmt: &IDWriteTextFormat, text: &str, fallback_char_w: f32) -> f32 {
    build_layout(&state.dwrite_factory, fmt, text, state.font_fallback.as_ref(), 960.0, 44.0)
        .and_then(|l| {
            let mut met = DWRITE_TEXT_METRICS::default();
            unsafe { l.GetMetrics(&mut met).ok().map(|_| met.widthIncludingTrailingWhitespace) }
        })
        .unwrap_or_else(|| (text.chars().count() as f32) * fallback_char_w)
}

fn prediction_header_text(m: &PopupModel) -> String {
    if let Some(ref ghost) = m.ghost_preview {
        if !ghost.is_empty() {
            return format!("✦ 联想 ▸ {ghost}");
        }
    }
    "✦ 联想 · Tab 接受".to_string()
}

/// Compute exact logical DIP dimensions using real DirectWrite metrics for both Horizontal and Vertical modes.
fn measure_popup_dips(state: &PopupState, m: &PopupModel) -> (f32, f32) {
    let row_h = m.font_size.row_height();
    let pred_hdr;
    let header_text = if m.prediction_mode {
        pred_hdr = prediction_header_text(m);
        pred_hdr.as_str()
    } else {
        m.preedit.as_str()
    };
    let page_reserve = if m.total_pages > 1 { 96.0 } else { 0.0 };
    let header_w = measure_text_w(state, &state.fmt_preedit, header_text, 10.0) + 32.0 + page_reserve;

    let count = m.candidates.len().min(5);
    match m.layout {
        PopupLayout::Horizontal => {
            let mut row_w = 24.0f32;
            for (idx, cand) in m.candidates.iter().take(5).enumerate() {
                let label = format!("{} {}", idx + 1, cand.text);
                let text_w = measure_text_w(state, &state.fmt_candidate, &label, m.font_size.candidate_px());
                let chip_extra = if m.prediction_mode && idx == 0 { 36.0 } else { 0.0 };
                let item_w = (text_w + 18.0 + chip_extra).max(46.0);
                row_w += item_w + if idx > 0 { 6.0 } else { 0.0 };
            }
            let dip_w = row_w.max(header_w).clamp(190.0, 1080.0);
            let dip_h = 42.0 + row_h + 10.0;
            (dip_w, dip_h)
        }
        PopupLayout::Vertical => {
            let mut max_item_w = 180.0f32;
            for (idx, cand) in m.candidates.iter().take(5).enumerate() {
                let label = format!("{} {}", idx + 1, cand.text);
                let text_w = measure_text_w(state, &state.fmt_candidate, &label, m.font_size.candidate_px());
                let chip_extra = if m.prediction_mode && idx == 0 { 44.0 } else { 0.0 };
                max_item_w = max_item_w.max(text_w + 40.0 + chip_extra);
            }
            let dip_w = max_item_w.max(header_w).clamp(210.0, 540.0);
            let dip_h = 42.0 + (count.max(1) as f32) * (row_h + 3.0) + 10.0;
            (dip_w, dip_h)
        }
    }
}

fn format_preedit_with_caret(preedit: &str, cursor_chars: usize) -> String {
    let total = preedit.chars().count();
    if cursor_chars >= total {
        return preedit.to_string();
    }
    let mut out = String::with_capacity(preedit.len() + 3);
    for (idx, ch) in preedit.chars().enumerate() {
        if idx == cursor_chars {
            out.push('▏');
        }
        out.push(ch);
    }
    out
}

fn paint_popup(hwnd: HWND, state: &mut PopupState) {
    let snap = lock_or_recover(&state.model).clone();
    sync_appearance(hwnd, state, &snap);

    let dpi = window_dpi(hwnd);
    let scale = dpi / 96.0;

    let mut client = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut client) };
    let phys_w = (client.right - client.left).max(1) as u32;
    let phys_h = (client.bottom - client.top).max(1) as u32;
    let w = (phys_w as f32) / scale;
    let h = (phys_h as f32) / scale;

    let rt = match &state.render_target {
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
            match unsafe { state.d2d_factory.CreateHwndRenderTarget(&props, &hwnd_props) } {
                Ok(created) => {
                    unsafe {
                        created.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                    }
                    state.render_target = Some(created.clone());
                    created
                }
                Err(_) => return,
            }
        }
    };

    let dark = state.dark_mode;
    let bg_tint = if dark {
        rgba(0.11, 0.12, 0.15, 0.80)
    } else {
        rgba(0.97, 0.98, 1.0, 0.88)
    };
    let text_primary = if dark {
        rgba(0.96, 0.97, 0.99, 1.0)
    } else {
        rgba(0.08, 0.09, 0.12, 1.0)
    };
    let text_muted = if dark {
        rgba(0.68, 0.72, 0.80, 1.0)
    } else {
        rgba(0.40, 0.44, 0.52, 1.0)
    };
    let accent_pill = if snap.prediction_mode {
        rgba(0.09, 0.62, 0.52, 0.24)
    } else {
        rgba(0.18, 0.52, 0.96, 0.25)
    };
    let hover_pill = if dark {
        rgba(1.0, 1.0, 1.0, 0.10)
    } else {
        rgba(0.0, 0.0, 0.0, 0.07)
    };
    let chip_bg = if dark {
        rgba(0.42, 0.92, 0.80, 0.18)
    } else {
        rgba(0.04, 0.48, 0.40, 0.14)
    };
    let accent_text = if snap.prediction_mode {
        if dark {
            rgba(0.42, 0.92, 0.80, 1.0)
        } else {
            rgba(0.04, 0.48, 0.40, 1.0)
        }
    } else if dark {
        rgba(0.60, 0.83, 1.0, 1.0)
    } else {
        rgba(0.05, 0.36, 0.82, 1.0)
    };
    let border_col = if dark {
        rgba(1.0, 1.0, 1.0, 0.13)
    } else {
        rgba(0.0, 0.0, 0.0, 0.11)
    };

    state.cand_rects.clear();
    state.prev_page_rect = None;
    state.next_page_rect = None;

    unsafe {
        rt.BeginDraw();
        rt.Clear(Some(&bg_tint));

        let Ok(brush_text) = rt.CreateSolidColorBrush(&text_primary, None) else {
            let _ = rt.EndDraw(None, None);
            return;
        };
        let Ok(brush_muted) = rt.CreateSolidColorBrush(&text_muted, None) else {
            let _ = rt.EndDraw(None, None);
            return;
        };
        let Ok(brush_pill) = rt.CreateSolidColorBrush(&accent_pill, None) else {
            let _ = rt.EndDraw(None, None);
            return;
        };
        let Ok(brush_hover) = rt.CreateSolidColorBrush(&hover_pill, None) else {
            let _ = rt.EndDraw(None, None);
            return;
        };
        let Ok(brush_chip) = rt.CreateSolidColorBrush(&chip_bg, None) else {
            let _ = rt.EndDraw(None, None);
            return;
        };
        let Ok(brush_accent) = rt.CreateSolidColorBrush(&accent_text, None) else {
            let _ = rt.EndDraw(None, None);
            return;
        };
        let Ok(brush_border) = rt.CreateSolidColorBrush(&border_col, None) else {
            let _ = rt.EndDraw(None, None);
            return;
        };

        // Subtle inner hairline border
        rt.DrawRoundedRectangle(
            &D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: 0.5,
                    top: 0.5,
                    right: w - 0.5,
                    bottom: h - 0.5,
                },
                radiusX: 10.0,
                radiusY: 10.0,
            },
            &brush_border,
            1.0,
            None,
        );

        // Compact Mode HUD toast (`中` / `英` / `标点 。` / `标点 .`) when not composing
        let has_candidates = snap.visible && (!snap.preedit.is_empty() || !snap.candidates.is_empty());
        if !has_candidates {
            if let Some(ref hud) = snap.hud_label {
                let hud_rect = D2D_RECT_F {
                    left: 4.0,
                    top: 2.0,
                    right: w - 4.0,
                    bottom: h - 2.0,
                };
                if let Some(lay) = build_layout(
                    &state.dwrite_factory,
                    &state.fmt_candidate,
                    hud,
                    state.font_fallback.as_ref(),
                    (w - 8.0).max(20.0),
                    (h - 4.0).max(20.0),
                ) {
                    let _ = lay.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
                    rt.DrawTextLayout(
                        D2D_POINT_2F { x: 4.0, y: 2.0 },
                        &lay,
                        &brush_accent,
                        D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT | D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    );
                } else {
                    draw_text(&rt, &state.fmt_chip, hud, hud_rect, &brush_accent);
                }
            }
            if let Err(e) = rt.EndDraw(None, None) {
                if e.code() == D2DERR_RECREATE_TARGET {
                    state.render_target = None;
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            return;
        }

        // Header Row: Preedit OR "✦ 联想 ▸ <ghost_preview>" + right-aligned pager controls (when multi-page)
        let header_str = if snap.prediction_mode {
            prediction_header_text(&snap)
        } else {
            format_preedit_with_caret(&snap.preedit, snap.preedit_cursor_chars)
        };
        let header_right = if snap.total_pages > 1 { w - 92.0 } else { w - 14.0 };
        draw_text(
            &rt,
            &state.fmt_preedit,
            &header_str,
            D2D_RECT_F {
                left: 14.0,
                top: 6.0,
                right: header_right,
                bottom: 30.0,
            },
            if snap.prediction_mode {
                &brush_accent
            } else {
                &brush_muted
            },
        );

        // Clickable `‹ 1/8 ›` pager buttons when multiple pages exist
        if snap.total_pages > 1 {
            let next_rect = D2D_RECT_F {
                left: w - 28.0,
                top: 7.0,
                right: w - 10.0,
                bottom: 29.0,
            };
            let prev_rect = D2D_RECT_F {
                left: w - 88.0,
                top: 7.0,
                right: w - 70.0,
                bottom: 29.0,
            };
            state.prev_page_rect = Some(prev_rect);
            state.next_page_rect = Some(next_rect);

            if state.hovered_page_btn == Some(-1) {
                rt.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT { rect: prev_rect, radiusX: 5.0, radiusY: 5.0 },
                    &brush_hover,
                );
            }
            if state.hovered_page_btn == Some(1) {
                rt.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT { rect: next_rect, radiusX: 5.0, radiusY: 5.0 },
                    &brush_hover,
                );
            }
            draw_text(&rt, &state.fmt_chip, "‹", prev_rect, &brush_muted);
            draw_text(&rt, &state.fmt_chip, "›", next_rect, &brush_muted);

            let page_str = format!("{}/{}", snap.page_index + 1, snap.total_pages);
            draw_text(
                &rt,
                &state.fmt_chip,
                &page_str,
                D2D_RECT_F {
                    left: w - 70.0,
                    top: 7.0,
                    right: w - 28.0,
                    bottom: 29.0,
                },
                &brush_muted,
            );
        }

        // Subtle divider line
        rt.DrawLine(
            D2D_POINT_2F { x: 12.0, y: 34.0 },
            D2D_POINT_2F { x: w - 12.0, y: 34.0 },
            &brush_border,
            1.0,
            None,
        );

        let row_h = snap.font_size.row_height();

        match snap.layout {
            PopupLayout::Horizontal => {
                let mut cursor_x = 12.0f32;
                let max_right = (w - 12.0).max(60.0);
                for (idx, cand) in snap.candidates.iter().take(5).enumerate() {
                    let label = format!("{} {}", idx + 1, cand.text);
                    let has_tab_chip = snap.prediction_mode && idx == 0;
                    let chip_w = if has_tab_chip { 32.0 } else { 0.0 };
                    let avail_w = (max_right - cursor_x).max(40.0);
                    let max_text_w = (avail_w - 18.0 - if has_tab_chip { chip_w + 6.0 } else { 0.0 }).max(24.0);
                    let layout = build_layout(
                        &state.dwrite_factory,
                        &state.fmt_candidate,
                        &label,
                        state.font_fallback.as_ref(),
                        max_text_w,
                        row_h,
                    );
                    let measured_w = layout
                        .as_ref()
                        .and_then(|l| {
                            let mut m = DWRITE_TEXT_METRICS::default();
                            l.GetMetrics(&mut m)
                                .ok()
                                .map(|_| m.widthIncludingTrailingWhitespace.min(max_text_w))
                        })
                        .unwrap_or_else(|| {
                            (24.0 + (cand.text.chars().count() as f32) * snap.font_size.candidate_px())
                                .min(max_text_w)
                        });
                    let item_w = (measured_w + 18.0 + if has_tab_chip { chip_w + 6.0 } else { 0.0 })
                        .clamp(46.0, avail_w);
                    let pill_rect = D2D_RECT_F {
                        left: cursor_x,
                        top: 42.0,
                        right: (cursor_x + item_w).min(max_right),
                        bottom: 42.0 + row_h,
                    };
                    state.cand_rects.push(pill_rect);

                    let is_selected = idx == snap.selected_index;
                    let is_hovered = state.hovered_cand == Some(idx);
                    if is_selected {
                        rt.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT { rect: pill_rect, radiusX: 7.0, radiusY: 7.0 },
                            &brush_pill,
                        );
                    } else if is_hovered {
                        rt.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT { rect: pill_rect, radiusX: 7.0, radiusY: 7.0 },
                            &brush_hover,
                        );
                    }

                    let brush = if is_selected { &brush_accent } else { &brush_text };
                    if let Some(ref lay) = layout {
                        rt.DrawTextLayout(
                            D2D_POINT_2F { x: cursor_x + 9.0, y: 42.0 },
                            lay,
                            brush,
                            D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT | D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        );
                    } else {
                        draw_text(
                            &rt,
                            &state.fmt_candidate,
                            &label,
                            D2D_RECT_F {
                                left: cursor_x + 9.0,
                                top: 42.0,
                                right: pill_rect.right - 6.0,
                                bottom: 42.0 + row_h,
                            },
                            brush,
                        );
                    }

                    if has_tab_chip {
                        let chip_rect = D2D_RECT_F {
                            left: pill_rect.right - chip_w - 6.0,
                            top: 42.0 + (row_h - 18.0) * 0.5,
                            right: pill_rect.right - 6.0,
                            bottom: 42.0 + (row_h + 18.0) * 0.5,
                        };
                        rt.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT { rect: chip_rect, radiusX: 4.0, radiusY: 4.0 },
                            &brush_chip,
                        );
                        draw_text(&rt, &state.fmt_chip, "Tab", chip_rect, &brush_accent);
                    }

                    cursor_x = pill_rect.right + 6.0;
                    if cursor_x + 40.0 > max_right {
                        break;
                    }
                }
            }
            PopupLayout::Vertical => {
                let mut cursor_y = 42.0f32;
                for (idx, cand) in snap.candidates.iter().take(5).enumerate() {
                    let label = format!("{} {}", idx + 1, cand.text);
                    let has_tab_chip = snap.prediction_mode && idx == 0;
                    let text_max_w = (w - 30.0 - if has_tab_chip { 46.0 } else { 0.0 }).max(40.0);
                    let layout = build_layout(
                        &state.dwrite_factory,
                        &state.fmt_candidate,
                        &label,
                        state.font_fallback.as_ref(),
                        text_max_w,
                        row_h,
                    );
                    let pill_rect = D2D_RECT_F {
                        left: 10.0,
                        top: cursor_y,
                        right: w - 10.0,
                        bottom: cursor_y + row_h,
                    };
                    state.cand_rects.push(pill_rect);

                    let is_selected = idx == snap.selected_index;
                    let is_hovered = state.hovered_cand == Some(idx);
                    if is_selected {
                        rt.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT { rect: pill_rect, radiusX: 7.0, radiusY: 7.0 },
                            &brush_pill,
                        );
                    } else if is_hovered {
                        rt.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT { rect: pill_rect, radiusX: 7.0, radiusY: 7.0 },
                            &brush_hover,
                        );
                    }

                    let brush = if is_selected { &brush_accent } else { &brush_text };
                    if let Some(ref lay) = layout {
                        rt.DrawTextLayout(
                            D2D_POINT_2F { x: 20.0, y: cursor_y },
                            lay,
                            brush,
                            D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT | D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        );
                    } else {
                        draw_text(&rt, &state.fmt_candidate, &label, pill_rect, brush);
                    }

                    if has_tab_chip {
                        let chip_rect = D2D_RECT_F {
                            left: pill_rect.right - 42.0,
                            top: cursor_y + (row_h - 18.0) * 0.5,
                            right: pill_rect.right - 8.0,
                            bottom: cursor_y + (row_h + 18.0) * 0.5,
                        };
                        rt.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT { rect: chip_rect, radiusX: 4.0, radiusY: 4.0 },
                            &brush_chip,
                        );
                        draw_text(&rt, &state.fmt_chip, "Tab", chip_rect, &brush_accent);
                    }

                    cursor_y += row_h + 3.0;
                }
            }
        }

        // Handle GPU device lost / sleep-resume / RDP reconnect cleanly!
        if let Err(e) = rt.EndDraw(None, None) {
            if e.code() == D2DERR_RECREATE_TARGET {
                state.render_target = None;
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
    }
}

/// Build an explicit DirectWrite font fallback mapping CJK Extensions A–J (`U+3400..U+3347F`)
/// through `Microsoft YaHei UI` -> `Plangothic P1` -> `Plangothic P2` -> system fallback so
/// rare characters like `𰻞` (`U+30EDE`) render crisply with zero tofu boxes.
fn build_cjk_ext_font_fallback(factory: &IDWriteFactory) -> Option<IDWriteFontFallback> {
    let f2: IDWriteFactory2 = factory.cast().ok()?;
    let builder = unsafe { f2.CreateFontFallbackBuilder().ok()? };
    let ranges = [
        DWRITE_UNICODE_RANGE { first: 0x3400, last: 0x4DBF },
        DWRITE_UNICODE_RANGE { first: 0x4E00, last: 0x9FFF },
        DWRITE_UNICODE_RANGE { first: 0x20000, last: 0x3347F },
    ];
    let families = [
        w!("Microsoft YaHei UI").as_ptr(),
        w!("Plangothic P1").as_ptr(),
        w!("Plangothic P2").as_ptr(),
    ];
    unsafe {
        let _ = builder.AddMapping(&ranges, &families, None, None, None, 1.0);
        if let Ok(sys_fallback) = f2.GetSystemFontFallback() {
            let _ = builder.AddMappings(&sys_fallback);
        }
        builder.CreateFontFallback().ok()
    }
}

fn build_layout(
    factory: &IDWriteFactory,
    fmt: &IDWriteTextFormat,
    text: &str,
    fallback: Option<&IDWriteFontFallback>,
    max_w: f32,
    max_h: f32,
) -> Option<IDWriteTextLayout> {
    let wide: Vec<u16> = text.encode_utf16().collect();
    let layout = unsafe { factory.CreateTextLayout(&wide, fmt, max_w, max_h).ok()? };
    let trim = DWRITE_TRIMMING {
        granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
        delimiter: 0,
        delimiterCount: 0,
    };
    unsafe {
        let _ = layout.SetTrimming(&trim, None);
    }
    if let Some(fb) = fallback {
        if let Ok(l2) = layout.cast::<IDWriteTextLayout2>() {
            let _ = unsafe { l2.SetFontFallback(fb) };
        }
    }
    Some(layout)
}

fn draw_text(
    rt: &ID2D1HwndRenderTarget,
    fmt: &IDWriteTextFormat,
    text: &str,
    rect: D2D_RECT_F,
    brush: &ID2D1SolidColorBrush,
) {
    let wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        rt.DrawText(
            &wide,
            fmt,
            &rect,
            brush,
            windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
            windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

fn rgba(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}

fn to_wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

#[allow(dead_code)]
fn _rect_unused(_: RECT) {}
