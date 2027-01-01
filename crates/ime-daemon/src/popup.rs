//! Native Win32 + Direct2D + DirectWrite + Windows 11 DWM Acrylic Candidate Popup.
//!
//! Features:
//! - Sub-millisecond paint times & razor-sharp HiDPI DirectWrite text + Plangothic Ext B–J fallback
//!   + full color emoji rendering (`D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT`)
//! - Distinct visual hierarchy: separate index numbers (`1`–`9`), candidate text, subtle `hint` /
//!   `EN` / `Tab` badges, styled locked-Chinese vs. editable-pinyin preedit header, and a true
//!   1.5 px Direct2D vertical editing caret (zero layout shift!)
//! - Horizontal Strip & Compact Vertical List layouts, configurable 5–9 candidates/page
//! - System Auto / Dark / Light theme & Small / Medium / Large font sizes (live hot-reload)
//! - Mouse-clickable candidate pills, `‹` / `›` page buttons (with disabled dimming),
//!   `WM_MOUSEWHEEL` page flipping, and right-click candidate context menu (Copy / Ban / Settings)
//! - Color-coded near-caret Mode HUD (`中` / `英` / `标点` / `联想` / `简` / `繁`) with smooth fade-out

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use ime_ipc::{CandidateView, WM_YELU_SELECT_CANDIDATE};
use windows::core::{w, HRESULT, Interface, PCWSTR};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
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
    DWriteCreateFactory, IDWriteFactory, IDWriteFactory2, IDWriteFontFallback, IDWriteTextFormat,
    IDWriteTextLayout, IDWriteTextLayout2, DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL,
    DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_MEDIUM, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_HIT_TEST_METRICS, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_METRICS,
    DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_UNICODE_RANGE,
    DWRITE_WORD_WRAPPING_NO_WRAP,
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
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, TrackMouseEvent, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
    TME_LEAVE, TRACKMOUSEEVENT, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    GetClientRect, GetCursorPos, GetWindowLongPtrW, KillTimer, LoadCursorW, PostMessageW,
    RegisterClassExW, SetCursor, SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, TrackPopupMenuEx, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, HTCLIENT,
    HWND_TOPMOST, IDC_ARROW, IDC_HAND, MF_SEPARATOR, MF_STRING, SWP_NOACTIVATE, SW_HIDE,
    SW_SHOWNOACTIVATE, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TPM_TOPALIGN,
    WM_APP, WM_CREATE, WM_DPICHANGED, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_MOUSEACTIVATE,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NULL, WM_PAINT, WM_RBUTTONDOWN, WM_SETCURSOR,
    WM_SETTINGCHANGE, WM_TIMER, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};

use crate::pipe_server::{
    ban_active_candidate_slot, flip_active_page, lock_or_recover, SharedDaemonState,
};

pub const WM_IME_UPDATE_UI: u32 = WM_APP + 1;
const WM_MOUSELEAVE_CODE: u32 = 0x02A3;
const MA_NOACTIVATE: isize = 3;
const DWMSBT_TRANSIENTWINDOW: i32 = 3; // Windows 11 native Acrylic backdrop
const HUD_TIMER_ID: usize = 0x7E10;
const HUD_FADE_MS: f32 = 220.0;
const CF_UNICODETEXT_ID: u32 = 13;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HudStyle {
    #[default]
    Chinese,
    English,
    Info,
}

impl PopupFontSize {
    pub fn candidate_px(self) -> f32 {
        match self {
            PopupFontSize::Small => 14.0,
            PopupFontSize::Medium => 16.0,
            PopupFontSize::Large => 19.0,
        }
    }

    pub fn index_px(self) -> f32 {
        match self {
            PopupFontSize::Small => 11.5,
            PopupFontSize::Medium => 12.5,
            PopupFontSize::Large => 14.0,
        }
    }

    pub fn preedit_px(self) -> f32 {
        match self {
            PopupFontSize::Small => 12.0,
            PopupFontSize::Medium => 13.5,
            PopupFontSize::Large => 15.0,
        }
    }

    pub fn row_height(self) -> f32 {
        match self {
            PopupFontSize::Small => 30.0,
            PopupFontSize::Medium => 34.0,
            PopupFontSize::Large => 40.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PopupModel {
    pub visible: bool,
    pub caret_x: i32,
    pub caret_y: i32,
    pub caret_h: i32,
    pub preedit: String,
    pub preedit_cursor_chars: usize,
    pub locked_prefix_chars: usize,
    pub ghost_preview: Option<String>,
    pub prediction_mode: bool,
    pub page_index: usize,
    pub selected_index: usize,
    pub total_pages: usize,
    pub page_size: usize,
    pub candidates: Vec<CandidateView>,
    pub layout: PopupLayout,
    pub theme: PopupTheme,
    pub font_size: PopupFontSize,
    /// Brief near-caret mode toast (`中` / `英` / `标点 。` / `标点 .` / `联想 开` / `简` / `繁`).
    pub hud_label: Option<String>,
    pub hud_style: HudStyle,
    pub hud_expires_at: Option<Instant>,
}

impl Default for PopupModel {
    fn default() -> Self {
        Self {
            visible: false,
            caret_x: 0,
            caret_y: 0,
            caret_h: 20,
            preedit: String::new(),
            preedit_cursor_chars: 0,
            locked_prefix_chars: 0,
            ghost_preview: None,
            prediction_mode: false,
            page_index: 0,
            selected_index: 0,
            total_pages: 0,
            page_size: 5,
            candidates: Vec::new(),
            layout: PopupLayout::Horizontal,
            theme: PopupTheme::Auto,
            font_size: PopupFontSize::Medium,
            hud_label: None,
            hud_style: HudStyle::Chinese,
            hud_expires_at: None,
        }
    }
}

pub struct TextFormats {
    pub preedit: IDWriteTextFormat,
    pub candidate: IDWriteTextFormat,
    pub index: IDWriteTextFormat,
    pub badge: IDWriteTextFormat,
    pub chip: IDWriteTextFormat,
}

struct PopupState {
    model: Arc<Mutex<PopupModel>>,
    shared: Arc<Mutex<SharedDaemonState>>,
    open_settings: Arc<dyn Fn() + Send + Sync>,
    d2d_factory: ID2D1Factory,
    dwrite_factory: IDWriteFactory,
    font_fallback: Option<IDWriteFontFallback>,
    render_target: Option<ID2D1HwndRenderTarget>,
    formats: TextFormats,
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

pub fn create_text_formats(
    dwrite: &IDWriteFactory,
    fs: PopupFontSize,
) -> windows::core::Result<TextFormats> {
    let preedit = unsafe {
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
    let candidate = unsafe {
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
    let index = unsafe {
        let fmt = dwrite.CreateTextFormat(
            w!("Segoe UI Variable"),
            None,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            fs.index_px(),
            w!("zh-CN"),
        )?;
        fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        fmt
    };
    let badge = unsafe {
        let fmt = dwrite.CreateTextFormat(
            w!("Segoe UI Variable"),
            None,
            DWRITE_FONT_WEIGHT_MEDIUM,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            10.5,
            w!("zh-CN"),
        )?;
        fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        fmt
    };
    let chip = unsafe {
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
        fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        fmt
    };
    Ok(TextFormats {
        preedit,
        candidate,
        index,
        badge,
        chip,
    })
}

pub struct CandidatePopup {
    hwnd: HWND,
    _model: Arc<Mutex<PopupModel>>,
}

impl CandidatePopup {
    pub fn create(
        model: Arc<Mutex<PopupModel>>,
        shared: Arc<Mutex<SharedDaemonState>>,
        open_settings: Arc<dyn Fn() + Send + Sync>,
    ) -> windows::core::Result<Self> {
        let d2d_factory: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)? };
        let dwrite_factory: IDWriteFactory =
            unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? };

        let (init_fs, init_theme) = {
            let m = lock_or_recover(&model);
            (m.font_size, m.theme)
        };
        let formats = create_text_formats(&dwrite_factory, init_fs)?;

        let font_fallback = build_cjk_ext_font_fallback(&dwrite_factory);
        let system_dark_mode = is_windows_dark_mode();
        let dark_mode = resolve_dark_mode(init_theme, system_dark_mode);
        let state = Box::new(PopupState {
            model: model.clone(),
            shared,
            open_settings,
            d2d_factory,
            dwrite_factory,
            font_fallback,
            render_target: None,
            formats,
            active_font_size: init_fs,
            system_dark_mode,
            dark_mode,
            cand_rects: Vec::with_capacity(9),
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

pub fn resolve_dark_mode(theme: PopupTheme, system_dark: bool) -> bool {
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

fn copy_text_to_clipboard(text: &str) {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        if OpenClipboard(None).is_ok() {
            let _ = EmptyClipboard();
            if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, bytes) {
                let ptr = GlobalLock(hmem) as *mut u16;
                if !ptr.is_null() {
                    std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
                    let _ = GlobalUnlock(hmem);
                    let _ = SetClipboardData(CF_UNICODETEXT_ID, HANDLE(hmem.0));
                }
            }
            let _ = CloseClipboard();
        }
    }
}

fn spawn_candidate_context_menu(
    popup_hwnd: HWND,
    shared: Arc<Mutex<SharedDaemonState>>,
    model: Arc<Mutex<PopupModel>>,
    open_settings: Arc<dyn Fn() + Send + Sync>,
    slot: usize,
    cand_text: String,
    screen_pt: POINT,
) {
    let popup_raw = popup_hwnd.0 as usize;
    let _ = thread::Builder::new()
        .name("yelu-cand-ctx".into())
        .spawn(move || unsafe {
            let Ok(hinstance) = GetModuleHandleW(None) else {
                return;
            };
            let Ok(owner) = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                w!("YeluPopupOwnerClass"),
                w!("Yelu Candidate Menu"),
                WS_POPUP,
                screen_pt.x,
                screen_pt.y,
                0,
                0,
                None,
                None,
                hinstance,
                None,
            ) else {
                return;
            };
            let Ok(menu) = CreatePopupMenu() else {
                let _ = DestroyWindow(owner);
                return;
            };

            let preview = if cand_text.chars().count() > 14 {
                let short: String = cand_text.chars().take(14).collect();
                format!("{short}…")
            } else {
                cand_text.clone()
            };
            let lbl_copy: Vec<u16> = format!("Copy \"{preview}\"")
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let lbl_ban: Vec<u16> = format!("Ban / Forget \"{preview}\"  (Ctrl+Del)")
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let _ = AppendMenuW(menu, MF_STRING, 1, PCWSTR(lbl_copy.as_ptr()));
            let _ = AppendMenuW(menu, MF_STRING, 2, PCWSTR(lbl_ban.as_ptr()));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, 3, w!("Settings & Dictionary..."));

            let _ = SetForegroundWindow(owner);
            let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_TOPALIGN | TPM_LEFTALIGN | TPM_RIGHTBUTTON;
            let cmd = TrackPopupMenuEx(menu, flags.0, screen_pt.x, screen_pt.y, owner, None);
            let _ = PostMessageW(owner, WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
            let _ = DestroyWindow(owner);

            match cmd.0 {
                1 => copy_text_to_clipboard(&cand_text),
                2 => {
                    if ban_active_candidate_slot(&shared, &model, slot) {
                        let _ = PostMessageW(
                            HWND(popup_raw as *mut _),
                            WM_IME_UPDATE_UI,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
                3 => open_settings(),
                _ => {}
            }
        });
}

fn point_in_rect(x: f32, y: f32, r: D2D_RECT_F) -> bool {
    x >= r.left && x <= r.right && y >= r.top && y <= r.bottom
}

fn sync_appearance(hwnd: HWND, state: &mut PopupState, snap: &PopupModel) {
    if snap.font_size != state.active_font_size {
        if let Ok(formats) = create_text_formats(&state.dwrite_factory, snap.font_size) {
            state.formats = formats;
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
                let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut PopupState;
                if !ptr.is_null() {
                    let state = unsafe { &mut *ptr };
                    let now = Instant::now();
                    let (expired, remaining_ms) = {
                        let mut m = lock_or_recover(&state.model);
                        if let Some(exp) = m.hud_expires_at {
                            if now >= exp {
                                m.hud_label = None;
                                m.hud_expires_at = None;
                                (true, 0u32)
                            } else {
                                (false, exp.saturating_duration_since(now).as_millis() as u32)
                            }
                        } else {
                            (true, 0u32)
                        }
                    };
                    if expired {
                        unsafe {
                            let _ = KillTimer(hwnd, HUD_TIMER_ID);
                            let _ = PostMessageW(hwnd, WM_IME_UPDATE_UI, WPARAM(0), LPARAM(0));
                        }
                    } else {
                        // Smooth 30 ms repaint steps during the final fade-out window!
                        let next_ms = if remaining_ms <= HUD_FADE_MS as u32 {
                            28
                        } else {
                            (remaining_ms - HUD_FADE_MS as u32).clamp(28, 300)
                        };
                        unsafe {
                            let _ = SetTimer(hwnd, HUD_TIMER_ID, next_ms, None);
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut PopupState;
            if !ptr.is_null() {
                let state = unsafe { &mut *ptr };
                let delta = ((wparam.0 >> 16) & 0xFFFF) as i16;
                if delta != 0 {
                    let next = delta < 0;
                    if flip_active_page(&state.shared, &state.model, next) {
                        unsafe {
                            let _ = PostMessageW(hwnd, WM_IME_UPDATE_UI, WPARAM(0), LPARAM(0));
                        }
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
        WM_RBUTTONDOWN => {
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
                    let cand_text = {
                        let m = lock_or_recover(&state.model);
                        m.candidates.get(idx).map(|c| c.text.clone())
                    };
                    if let Some(text) = cand_text {
                        let mut pt = POINT::default();
                        let _ = unsafe { GetCursorPos(&mut pt) };
                        spawn_candidate_context_menu(
                            hwnd,
                            state.shared.clone(),
                            state.model.clone(),
                            state.open_settings.clone(),
                            idx,
                            text,
                            pt,
                        );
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
                        if !dispatched && idx < 9 {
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

                let has_candidates =
                    snap.visible && (!snap.preedit.is_empty() || !snap.candidates.is_empty());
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
                    let dpi = monitor_dpi_at(snap.caret_x, snap.caret_y, hwnd);
                    let scale = dpi / 96.0;
                    let (dip_w, dip_h) = if has_candidates {
                        measure_popup_dips(
                            &state.dwrite_factory,
                            &state.formats,
                            state.font_fallback.as_ref(),
                            &snap,
                        )
                    } else {
                        let label = snap.hud_label.as_deref().unwrap_or("");
                        let tw = measure_text_w(
                            &state.dwrite_factory,
                            state.font_fallback.as_ref(),
                            &state.formats.candidate,
                            label,
                            16.0,
                        );
                        ((tw + 28.0).clamp(52.0, 200.0), 34.0)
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
                                .map(|exp| {
                                    exp.saturating_duration_since(Instant::now()).as_millis() as u32
                                })
                                .unwrap_or(900);
                            let first_tick = if rem_ms > HUD_FADE_MS as u32 {
                                (rem_ms - HUD_FADE_MS as u32).clamp(28, 1200)
                            } else {
                                28
                            };
                            let _ = SetTimer(hwnd, HUD_TIMER_ID, first_tick, None);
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

fn measure_text_w(
    dwrite: &IDWriteFactory,
    fallback: Option<&IDWriteFontFallback>,
    fmt: &IDWriteTextFormat,
    text: &str,
    fallback_char_w: f32,
) -> f32 {
    build_layout(dwrite, fmt, text, fallback, 960.0, 44.0)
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

fn candidate_badge_text<'a>(
    cand: &'a CandidateView,
    prediction_mode: bool,
    is_selected: bool,
    mixed_en: bool,
) -> Option<&'a str> {
    if prediction_mode {
        if is_selected {
            return Some("Tab");
        }
        return None;
    }
    if !cand.hint.is_empty() {
        return Some(cand.hint.as_str());
    }
    if cand.is_english && mixed_en {
        return Some("EN");
    }
    None
}

/// Compute exact logical DIP dimensions using real DirectWrite metrics for both Horizontal and Vertical modes.
pub fn measure_popup_dips(
    dwrite: &IDWriteFactory,
    formats: &TextFormats,
    fallback: Option<&IDWriteFontFallback>,
    m: &PopupModel,
) -> (f32, f32) {
    let row_h = m.font_size.row_height();
    let page_cap = m.page_size.clamp(5, 9);
    let pred_hdr;
    let header_text = if m.prediction_mode {
        pred_hdr = prediction_header_text(m);
        pred_hdr.as_str()
    } else {
        m.preedit.as_str()
    };
    let page_reserve = if m.total_pages > 1 { 96.0 } else { 0.0 };
    let header_w = measure_text_w(dwrite, fallback, &formats.preedit, header_text, 10.0)
        + 36.0
        + page_reserve;

    let visible_slice = &m.candidates[..m.candidates.len().min(page_cap)];
    let mixed_en = visible_slice.iter().any(|c| !c.is_english);
    let count = visible_slice.len();
    let idx_w = 18.0f32;

    match m.layout {
        PopupLayout::Horizontal => {
            let mut row_w = 24.0f32;
            for (idx, cand) in visible_slice.iter().enumerate() {
                let text_w = measure_text_w(
                    dwrite,
                    fallback,
                    &formats.candidate,
                    &cand.text,
                    m.font_size.candidate_px(),
                );
                let badge_extra =
                    if let Some(btxt) = candidate_badge_text(cand, m.prediction_mode, idx == m.selected_index, mixed_en) {
                        let bw = measure_text_w(dwrite, fallback, &formats.badge, btxt, 7.5);
                        (bw + 12.0).max(26.0) + 6.0
                    } else {
                        0.0
                    };
                let item_w = (idx_w + text_w + 18.0 + badge_extra).max(48.0);
                row_w += item_w + if idx > 0 { 6.0 } else { 0.0 };
            }
            let dip_w = row_w.max(header_w).clamp(196.0, 1080.0);
            let dip_h = 42.0 + row_h + 10.0;
            (dip_w, dip_h)
        }
        PopupLayout::Vertical => {
            let mut max_item_w = 188.0f32;
            for (idx, cand) in visible_slice.iter().enumerate() {
                let text_w = measure_text_w(
                    dwrite,
                    fallback,
                    &formats.candidate,
                    &cand.text,
                    m.font_size.candidate_px(),
                );
                let badge_extra =
                    if let Some(btxt) = candidate_badge_text(cand, m.prediction_mode, idx == m.selected_index, mixed_en) {
                        let bw = measure_text_w(dwrite, fallback, &formats.badge, btxt, 7.5);
                        (bw + 12.0).max(28.0) + 12.0
                    } else {
                        0.0
                    };
                max_item_w = max_item_w.max(idx_w + text_w + 40.0 + badge_extra);
            }
            let dip_w = max_item_w.max(header_w).clamp(220.0, 560.0);
            let dip_h = 42.0 + (count.max(1) as f32) * (row_h + 3.0) + 10.0;
            (dip_w, dip_h)
        }
    }
}

/// Reusable Direct2D candidate popup renderer used by BOTH the live Acrylic popup window
/// AND the Settings window's live appearance preview card!
#[allow(clippy::too_many_arguments)]
pub fn draw_candidate_surface(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    formats: &TextFormats,
    fallback: Option<&IDWriteFontFallback>,
    snap: &PopupModel,
    dark: bool,
    origin_x: f32,
    origin_y: f32,
    w: f32,
    h: f32,
    hovered_cand: Option<usize>,
    hovered_page_btn: Option<i8>,
    out_cand_rects: Option<&mut Vec<D2D_RECT_F>>,
    out_prev_rect: Option<&mut Option<D2D_RECT_F>>,
    out_next_rect: Option<&mut Option<D2D_RECT_F>>,
    draw_card_bg: bool,
) {
    let bg_tint = if dark {
        rgba(0.11, 0.12, 0.15, if draw_card_bg { 0.96 } else { 0.80 })
    } else {
        rgba(0.97, 0.98, 1.0, if draw_card_bg { 0.98 } else { 0.88 })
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
    let text_disabled = if dark {
        rgba(0.68, 0.72, 0.80, 0.32)
    } else {
        rgba(0.40, 0.44, 0.52, 0.30)
    };
    let accent_pill = if snap.prediction_mode {
        rgba(0.09, 0.62, 0.52, 0.24)
    } else {
        rgba(0.18, 0.52, 0.96, 0.24)
    };
    let hover_pill = if dark {
        rgba(1.0, 1.0, 1.0, 0.10)
    } else {
        rgba(0.0, 0.0, 0.0, 0.07)
    };
    let chip_bg = if snap.prediction_mode {
        if dark {
            rgba(0.42, 0.92, 0.80, 0.18)
        } else {
            rgba(0.04, 0.48, 0.40, 0.14)
        }
    } else if dark {
        rgba(1.0, 1.0, 1.0, 0.09)
    } else {
        rgba(0.0, 0.0, 0.0, 0.065)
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
        rgba(1.0, 1.0, 1.0, 0.14)
    } else {
        rgba(0.0, 0.0, 0.0, 0.12)
    };

    unsafe {
        let Ok(brush_bg) = rt.CreateSolidColorBrush(&bg_tint, None) else { return };
        let Ok(brush_text) = rt.CreateSolidColorBrush(&text_primary, None) else { return };
        let Ok(brush_muted) = rt.CreateSolidColorBrush(&text_muted, None) else { return };
        let Ok(brush_disabled) = rt.CreateSolidColorBrush(&text_disabled, None) else { return };
        let Ok(brush_pill) = rt.CreateSolidColorBrush(&accent_pill, None) else { return };
        let Ok(brush_hover) = rt.CreateSolidColorBrush(&hover_pill, None) else { return };
        let Ok(brush_chip) = rt.CreateSolidColorBrush(&chip_bg, None) else { return };
        let Ok(brush_accent) = rt.CreateSolidColorBrush(&accent_text, None) else { return };
        let Ok(brush_border) = rt.CreateSolidColorBrush(&border_col, None) else { return };

        if draw_card_bg {
            rt.FillRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: origin_x,
                        top: origin_y,
                        right: origin_x + w,
                        bottom: origin_y + h,
                    },
                    radiusX: 10.0,
                    radiusY: 10.0,
                },
                &brush_bg,
            );
        }

        // Subtle inner hairline border
        rt.DrawRoundedRectangle(
            &D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: origin_x + 0.5,
                    top: origin_y + 0.5,
                    right: origin_x + w - 0.5,
                    bottom: origin_y + h - 0.5,
                },
                radiusX: 10.0,
                radiusY: 10.0,
            },
            &brush_border,
            1.0,
            None,
        );

        let header_right = if snap.total_pages > 1 {
            origin_x + w - 92.0
        } else {
            origin_x + w - 14.0
        };
        let header_max_w = (header_right - (origin_x + 14.0)).max(24.0);

        if snap.prediction_mode {
            let hdr = prediction_header_text(snap);
            if let Some(lay) =
                build_layout(dwrite, &formats.preedit, &hdr, fallback, header_max_w, 24.0)
            {
                rt.DrawTextLayout(
                    D2D_POINT_2F {
                        x: origin_x + 14.0,
                        y: origin_y + 6.0,
                    },
                    &lay,
                    &brush_accent,
                    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT | D2D1_DRAW_TEXT_OPTIONS_CLIP,
                );
            }
        } else {
            // Styled preedit header: locked Chinese prefix in primary color + editable pinyin in muted color
            // + true 1.5 px Direct2D vertical caret bar (zero horizontal text shift!).
            let total_chars = snap.preedit.chars().count();
            let locked_n = snap.locked_prefix_chars.min(total_chars);
            let split_byte = snap
                .preedit
                .char_indices()
                .nth(locked_n)
                .map(|(b, _)| b)
                .unwrap_or(snap.preedit.len());
            let locked_str = &snap.preedit[..split_byte];
            let raw_str = &snap.preedit[split_byte..];

            let mut x_cursor = origin_x + 14.0;
            if !locked_str.is_empty() {
                if let Some(lay) = build_layout(
                    dwrite,
                    &formats.preedit,
                    locked_str,
                    fallback,
                    header_max_w,
                    24.0,
                ) {
                    rt.DrawTextLayout(
                        D2D_POINT_2F {
                            x: x_cursor,
                            y: origin_y + 6.0,
                        },
                        &lay,
                        &brush_text,
                        D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT | D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    );
                    let mut met = DWRITE_TEXT_METRICS::default();
                    if lay.GetMetrics(&mut met).is_ok() {
                        x_cursor += met.widthIncludingTrailingWhitespace + 2.0;
                    }
                }
            }

            let raw_avail_w = (header_right - x_cursor).max(16.0);
            if !raw_str.is_empty() {
                if let Some(lay) =
                    build_layout(dwrite, &formats.preedit, raw_str, fallback, raw_avail_w, 24.0)
                {
                    rt.DrawTextLayout(
                        D2D_POINT_2F {
                            x: x_cursor,
                            y: origin_y + 6.0,
                        },
                        &lay,
                        &brush_muted,
                        D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT | D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    );

                    // Draw crisp 1.5 px vertical caret line when cursor is mid-preedit!
                    if snap.preedit_cursor_chars < total_chars {
                        let rel_chars = snap.preedit_cursor_chars.saturating_sub(locked_n);
                        let utf16_pos: u32 = raw_str
                            .chars()
                            .take(rel_chars)
                            .map(|c| c.len_utf16() as u32)
                            .sum();
                        let mut cx = 0.0f32;
                        let mut cy = 0.0f32;
                        let mut htm = DWRITE_HIT_TEST_METRICS::default();
                        if lay
                            .HitTestTextPosition(utf16_pos, false, &mut cx, &mut cy, &mut htm)
                            .is_ok()
                        {
                            let caret_x = (x_cursor + cx).min(header_right);
                            rt.DrawLine(
                                D2D_POINT_2F {
                                    x: caret_x,
                                    y: origin_y + 10.0,
                                },
                                D2D_POINT_2F {
                                    x: caret_x,
                                    y: origin_y + 26.0,
                                },
                                &brush_accent,
                                1.6,
                                None,
                            );
                        }
                    }
                }
            }
        }

        // Clickable `‹ 1/8 ›` pager buttons when multiple pages exist (dimmed when at boundary)
        if snap.total_pages > 1 {
            let can_prev = snap.page_index > 0;
            let can_next = snap.page_index + 1 < snap.total_pages;

            let next_rect = D2D_RECT_F {
                left: origin_x + w - 28.0,
                top: origin_y + 7.0,
                right: origin_x + w - 10.0,
                bottom: origin_y + 29.0,
            };
            let prev_rect = D2D_RECT_F {
                left: origin_x + w - 88.0,
                top: origin_y + 7.0,
                right: origin_x + w - 70.0,
                bottom: origin_y + 29.0,
            };
            if let Some(pr) = out_prev_rect {
                *pr = can_prev.then_some(prev_rect);
            }
            if let Some(nr) = out_next_rect {
                *nr = can_next.then_some(next_rect);
            }

            if can_prev && hovered_page_btn == Some(-1) {
                rt.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: prev_rect,
                        radiusX: 5.0,
                        radiusY: 5.0,
                    },
                    &brush_hover,
                );
            }
            if can_next && hovered_page_btn == Some(1) {
                rt.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: next_rect,
                        radiusX: 5.0,
                        radiusY: 5.0,
                    },
                    &brush_hover,
                );
            }
            draw_text(
                rt,
                &formats.chip,
                "‹",
                prev_rect,
                if can_prev { &brush_muted } else { &brush_disabled },
            );
            draw_text(
                rt,
                &formats.chip,
                "›",
                next_rect,
                if can_next { &brush_muted } else { &brush_disabled },
            );

            let page_str = format!("{}/{}", snap.page_index + 1, snap.total_pages);
            draw_text(
                rt,
                &formats.chip,
                &page_str,
                D2D_RECT_F {
                    left: origin_x + w - 70.0,
                    top: origin_y + 7.0,
                    right: origin_x + w - 28.0,
                    bottom: origin_y + 29.0,
                },
                &brush_muted,
            );
        }

        // Subtle divider line
        rt.DrawLine(
            D2D_POINT_2F {
                x: origin_x + 12.0,
                y: origin_y + 34.0,
            },
            D2D_POINT_2F {
                x: origin_x + w - 12.0,
                y: origin_y + 34.0,
            },
            &brush_border,
            1.0,
            None,
        );

        let row_h = snap.font_size.row_height();
        let page_cap = snap.page_size.clamp(5, 9);
        let visible_slice = &snap.candidates[..snap.candidates.len().min(page_cap)];
        let mixed_en = visible_slice.iter().any(|c| !c.is_english);
        let idx_w = 18.0f32;
        let mut rects_opt = out_cand_rects;

        match snap.layout {
            PopupLayout::Horizontal => {
                let mut cursor_x = origin_x + 12.0;
                let max_right = (origin_x + w - 12.0).max(origin_x + 60.0);
                let mut clipped_any = false;
                for (idx, cand) in visible_slice.iter().enumerate() {
                    let is_selected = idx == snap.selected_index;
                    let is_hovered = hovered_cand == Some(idx);
                    let badge = candidate_badge_text(cand, snap.prediction_mode, is_selected, mixed_en);
                    let badge_w = badge.map_or(0.0, |b| {
                        (measure_text_w(dwrite, fallback, &formats.badge, b, 7.5) + 12.0).max(26.0)
                    });
                    let badge_pad = if badge.is_some() { badge_w + 6.0 } else { 0.0 };

                    let avail_w = (max_right - cursor_x).max(40.0);
                    let max_text_w = (avail_w - 16.0 - idx_w - badge_pad).max(20.0);
                    let layout = build_layout(
                        dwrite,
                        &formats.candidate,
                        &cand.text,
                        fallback,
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
                            ((cand.text.chars().count() as f32) * snap.font_size.candidate_px())
                                .min(max_text_w)
                        });
                    let item_w = (idx_w + measured_w + 18.0 + badge_pad).clamp(48.0, avail_w);
                    let pill_rect = D2D_RECT_F {
                        left: cursor_x,
                        top: origin_y + 42.0,
                        right: (cursor_x + item_w).min(max_right),
                        bottom: origin_y + 42.0 + row_h,
                    };
                    if let Some(ref mut v) = rects_opt {
                        v.push(pill_rect);
                    }

                    if is_selected {
                        rt.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT {
                                rect: pill_rect,
                                radiusX: 7.0,
                                radiusY: 7.0,
                            },
                            &brush_pill,
                        );
                    } else if is_hovered {
                        rt.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT {
                                rect: pill_rect,
                                radiusX: 7.0,
                                radiusY: 7.0,
                            },
                            &brush_hover,
                        );
                    }

                    // Distinct index number badge (`1`..`9`)
                    let num_str = (idx + 1).to_string();
                    let num_rect = D2D_RECT_F {
                        left: cursor_x + 5.0,
                        top: origin_y + 42.0,
                        right: cursor_x + 5.0 + idx_w,
                        bottom: origin_y + 42.0 + row_h,
                    };
                    draw_text(
                        rt,
                        &formats.index,
                        &num_str,
                        num_rect,
                        if is_selected { &brush_accent } else { &brush_muted },
                    );

                    // Candidate text
                    let text_brush = if is_selected { &brush_accent } else { &brush_text };
                    if let Some(ref lay) = layout {
                        rt.DrawTextLayout(
                            D2D_POINT_2F {
                                x: cursor_x + 6.0 + idx_w,
                                y: origin_y + 42.0,
                            },
                            lay,
                            text_brush,
                            D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT | D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        );
                    } else {
                        draw_text(
                            rt,
                            &formats.candidate,
                            &cand.text,
                            D2D_RECT_F {
                                left: cursor_x + 6.0 + idx_w,
                                top: origin_y + 42.0,
                                right: pill_rect.right - 6.0,
                                bottom: origin_y + 42.0 + row_h,
                            },
                            text_brush,
                        );
                    }

                    // Optional hint / EN / Tab chip
                    if let Some(btxt) = badge {
                        let chip_rect = D2D_RECT_F {
                            left: pill_rect.right - badge_w - 6.0,
                            top: origin_y + 42.0 + (row_h - 18.0) * 0.5,
                            right: pill_rect.right - 6.0,
                            bottom: origin_y + 42.0 + (row_h + 18.0) * 0.5,
                        };
                        rt.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT {
                                rect: chip_rect,
                                radiusX: 4.0,
                                radiusY: 4.0,
                            },
                            &brush_chip,
                        );
                        draw_text(
                            rt,
                            &formats.badge,
                            btxt,
                            chip_rect,
                            if snap.prediction_mode {
                                &brush_accent
                            } else {
                                &brush_muted
                            },
                        );
                    }

                    cursor_x = pill_rect.right + 6.0;
                    if cursor_x + 42.0 > max_right && idx + 1 < visible_slice.len() {
                        clipped_any = true;
                        break;
                    }
                }
                if clipped_any {
                    draw_text(
                        rt,
                        &formats.index,
                        "…",
                        D2D_RECT_F {
                            left: max_right - 14.0,
                            top: origin_y + 42.0,
                            right: max_right,
                            bottom: origin_y + 42.0 + row_h,
                        },
                        &brush_muted,
                    );
                }
            }
            PopupLayout::Vertical => {
                let mut cursor_y = origin_y + 42.0;
                for (idx, cand) in visible_slice.iter().enumerate() {
                    let is_selected = idx == snap.selected_index;
                    let is_hovered = hovered_cand == Some(idx);
                    let badge = candidate_badge_text(cand, snap.prediction_mode, is_selected, mixed_en);
                    let badge_w = badge.map_or(0.0, |b| {
                        (measure_text_w(dwrite, fallback, &formats.badge, b, 7.5) + 12.0).max(28.0)
                    });
                    let badge_pad = if badge.is_some() { badge_w + 14.0 } else { 0.0 };

                    let text_max_w = (w - 32.0 - idx_w - badge_pad).max(40.0);
                    let layout = build_layout(
                        dwrite,
                        &formats.candidate,
                        &cand.text,
                        fallback,
                        text_max_w,
                        row_h,
                    );
                    let pill_rect = D2D_RECT_F {
                        left: origin_x + 10.0,
                        top: cursor_y,
                        right: origin_x + w - 10.0,
                        bottom: cursor_y + row_h,
                    };
                    if let Some(ref mut v) = rects_opt {
                        v.push(pill_rect);
                    }

                    if is_selected {
                        rt.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT {
                                rect: pill_rect,
                                radiusX: 7.0,
                                radiusY: 7.0,
                            },
                            &brush_pill,
                        );
                    } else if is_hovered {
                        rt.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT {
                                rect: pill_rect,
                                radiusX: 7.0,
                                radiusY: 7.0,
                            },
                            &brush_hover,
                        );
                    }

                    let num_str = (idx + 1).to_string();
                    draw_text(
                        rt,
                        &formats.index,
                        &num_str,
                        D2D_RECT_F {
                            left: origin_x + 14.0,
                            top: cursor_y,
                            right: origin_x + 14.0 + idx_w,
                            bottom: cursor_y + row_h,
                        },
                        if is_selected { &brush_accent } else { &brush_muted },
                    );

                    let text_brush = if is_selected { &brush_accent } else { &brush_text };
                    if let Some(ref lay) = layout {
                        rt.DrawTextLayout(
                            D2D_POINT_2F {
                                x: origin_x + 16.0 + idx_w,
                                y: cursor_y,
                            },
                            lay,
                            text_brush,
                            D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT | D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        );
                    } else {
                        draw_text(rt, &formats.candidate, &cand.text, pill_rect, text_brush);
                    }

                    if let Some(btxt) = badge {
                        let chip_rect = D2D_RECT_F {
                            left: pill_rect.right - badge_w - 8.0,
                            top: cursor_y + (row_h - 18.0) * 0.5,
                            right: pill_rect.right - 8.0,
                            bottom: cursor_y + (row_h + 18.0) * 0.5,
                        };
                        rt.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT {
                                rect: chip_rect,
                                radiusX: 4.0,
                                radiusY: 4.0,
                            },
                            &brush_chip,
                        );
                        draw_text(
                            rt,
                            &formats.badge,
                            btxt,
                            chip_rect,
                            if snap.prediction_mode {
                                &brush_accent
                            } else {
                                &brush_muted
                            },
                        );
                    }

                    cursor_y += row_h + 3.0;
                }
            }
        }
    }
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
    let has_candidates =
        snap.visible && (!snap.preedit.is_empty() || !snap.candidates.is_empty());

    let hud_fade = if !has_candidates {
        if let Some(exp) = snap.hud_expires_at {
            let rem = exp.saturating_duration_since(Instant::now()).as_secs_f32() * 1000.0;
            (rem / HUD_FADE_MS).clamp(0.0, 1.0)
        } else {
            1.0
        }
    } else {
        1.0
    };

    let bg_tint = if dark {
        rgba(0.11, 0.12, 0.15, 0.80 * hud_fade)
    } else {
        rgba(0.97, 0.98, 1.0, 0.88 * hud_fade)
    };

    state.cand_rects.clear();
    state.prev_page_rect = None;
    state.next_page_rect = None;

    unsafe {
        rt.BeginDraw();
        rt.Clear(Some(&bg_tint));

        if !has_candidates {
            if let Some(ref hud) = snap.hud_label {
                let hud_color = match snap.hud_style {
                    HudStyle::Chinese => {
                        if dark {
                            rgba(0.60, 0.83, 1.0, hud_fade)
                        } else {
                            rgba(0.05, 0.36, 0.82, hud_fade)
                        }
                    }
                    HudStyle::English => {
                        if dark {
                            rgba(0.96, 0.78, 0.42, hud_fade)
                        } else {
                            rgba(0.68, 0.42, 0.04, hud_fade)
                        }
                    }
                    HudStyle::Info => {
                        if dark {
                            rgba(0.42, 0.92, 0.80, hud_fade)
                        } else {
                            rgba(0.04, 0.48, 0.40, hud_fade)
                        }
                    }
                };
                let border_col = if dark {
                    rgba(1.0, 1.0, 1.0, 0.14 * hud_fade)
                } else {
                    rgba(0.0, 0.0, 0.0, 0.12 * hud_fade)
                };
                if let (Ok(b_hud), Ok(b_bdr)) = (
                    rt.CreateSolidColorBrush(&hud_color, None),
                    rt.CreateSolidColorBrush(&border_col, None),
                ) {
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
                        &b_bdr,
                        1.0,
                        None,
                    );
                    if let Some(lay) = build_layout(
                        &state.dwrite_factory,
                        &state.formats.candidate,
                        hud,
                        state.font_fallback.as_ref(),
                        (w - 8.0).max(20.0),
                        (h - 4.0).max(20.0),
                    ) {
                        let _ = lay.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
                        rt.DrawTextLayout(
                            D2D_POINT_2F { x: 4.0, y: 2.0 },
                            &lay,
                            &b_hud,
                            D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT | D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        );
                    }
                }
            }
        } else {
            let rt_base: ID2D1RenderTarget = rt.clone().into();
            draw_candidate_surface(
                &rt_base,
                &state.dwrite_factory,
                &state.formats,
                state.font_fallback.as_ref(),
                &snap,
                dark,
                0.0,
                0.0,
                w,
                h,
                state.hovered_cand,
                state.hovered_page_btn,
                Some(&mut state.cand_rects),
                Some(&mut state.prev_page_rect),
                Some(&mut state.next_page_rect),
                false,
            );
        }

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
pub fn build_cjk_ext_font_fallback(factory: &IDWriteFactory) -> Option<IDWriteFontFallback> {
    let f2: IDWriteFactory2 = factory.cast().ok()?;
    let builder = unsafe { f2.CreateFontFallbackBuilder().ok()? };
    let ranges = [
        DWRITE_UNICODE_RANGE {
            first: 0x3400,
            last: 0x4DBF,
        },
        DWRITE_UNICODE_RANGE {
            first: 0x4E00,
            last: 0x9FFF,
        },
        DWRITE_UNICODE_RANGE {
            first: 0x20000,
            last: 0x3347F,
        },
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
    rt: &ID2D1RenderTarget,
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
            D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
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
