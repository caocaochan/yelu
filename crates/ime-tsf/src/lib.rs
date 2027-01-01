//! Ultra-thin, panic-safe Windows Text Services Framework (TSF) in-process COM DLL (`ime_tsf.dll`).
//!
//! Responsibilities inside host processes (Chrome, Brave, VS Code, Terminal, Notepad, UWP apps, Office):
//! 1. Capture keyboard events (`ITfKeyEventSink`) and focus changes (`ITfThreadMgrEventSink`).
//!    - `OnTestKeyDown` is strictly read-only (never mutates daemon state or drops keys).
//!    - `OnKeyDown` is the single authoritative IPC dispatch point.
//! 2. Commit finalized text and manage inline TSF compositions via `ITfEditSession`
//!    (`TF_ES_ASYNCDONTCARE | TF_ES_READWRITE`), collapsing selection to `TF_ANCHOR_END`
//!    with zero COM reference leaks.
//! 3. Query the caret bounding box directly inside `DoEditSession` (so it works in async
//!    Chromium/WebView2/Electron/VS Code hosts as well as Win32 apps) with `GetGUIThreadInfo`
//!    fallback, and forward it over Named Pipe to `ime-daemon.exe`.

mod pipe_client;

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ime_ipc::{ClientRequest, DaemonResponse, CLSID_TIP_U128, WM_YELU_SELECT_CANDIDATE};
use windows::core::{implement, w, BSTR, IUnknown, Interface, GUID, HRESULT};
use windows::Win32::Foundation::{
    BOOL, CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, COLORREF, E_FAIL, HMODULE, HWND,
    LPARAM, LRESULT, POINT, RECT, S_FALSE, S_OK, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, CreateBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC,
    DeleteObject, DrawTextW, SelectObject, SetBkMode, SetTextColor, ANTIALIASED_QUALITY,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH,
    DIB_RGB_COLORS, DT_CENTER, DT_NOCLIP, DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, FW_SEMIBOLD,
    OUT_TT_PRECIS, TRANSPARENT,
};
use windows::Win32::System::Com::{
    CoCreateInstance, IClassFactory, IClassFactory_Impl, CLSCTX_INPROC_SERVER,
};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Ole::{CONNECT_E_CANNOTCONNECT, CONNECT_E_NOCONNECTION};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, GetKeyboardState, ToUnicode,
};
use windows::Win32::UI::TextServices::{
    CLSID_TF_CategoryMgr, GUID_COMPARTMENT_EMPTYCONTEXT, GUID_COMPARTMENT_KEYBOARD_DISABLED,
    GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION, GUID_COMPARTMENT_KEYBOARD_OPENCLOSE,
    GUID_LBI_INPUTMODE, GUID_PROP_ATTRIBUTE, IEnumTfDisplayAttributeInfo,
    IEnumTfDisplayAttributeInfo_Impl, ITfCategoryMgr, ITfCompartment, ITfCompartmentEventSink,
    ITfCompartmentEventSink_Impl, ITfCompartmentMgr, ITfComposition, ITfCompositionSink,
    ITfCompositionSink_Impl, ITfContext, ITfContextComposition, ITfDisplayAttributeInfo,
    ITfDisplayAttributeInfo_Impl, ITfDisplayAttributeProvider, ITfDisplayAttributeProvider_Impl,
    ITfDocumentMgr, ITfEditSession, ITfEditSession_Impl, ITfInsertAtSelection, ITfKeyEventSink,
    ITfKeyEventSink_Impl, ITfKeystrokeMgr, ITfLangBarItem, ITfLangBarItemButton,
    ITfLangBarItemButton_Impl, ITfLangBarItemMgr, ITfLangBarItemSink, ITfLangBarItem_Impl,
    ITfMenu, ITfRange, ITfSource, ITfSource_Impl, ITfTextInputProcessorEx,
    ITfTextInputProcessorEx_Impl, ITfTextInputProcessor_Impl, ITfThreadFocusSink,
    ITfThreadFocusSink_Impl, ITfThreadMgr, ITfThreadMgrEventSink, ITfThreadMgrEventSink_Impl,
    INSERT_TEXT_AT_SELECTION_FLAGS, TF_ANCHOR_END, TF_ANCHOR_START, TF_ATTR_INPUT,
    TF_CONVERSIONMODE_ALPHANUMERIC, TF_CONVERSIONMODE_NATIVE, TF_CT_NONE, TF_DA_COLOR,
    TF_DA_COLOR_0, TF_DEFAULT_SELECTION, TF_DISPLAYATTRIBUTE, TF_ES_ASYNCDONTCARE, TF_ES_READ,
    TF_ES_READWRITE, TF_IAS_QUERYONLY, TF_INVALID_COOKIE, TF_LANGBARITEMINFO, TF_LBI_CLK_RIGHT,
    TF_LBI_ICON, TF_LBI_STATUS, TF_LBI_STYLE_BTN_BUTTON, TF_LBI_STYLE_SHOWNINTRAY, TF_LBI_TEXT,
    TF_LBI_TOOLTIP, TF_LS_DOT, TF_MOD_CONTROL, TF_PRESERVEDKEY, TF_SELECTION,
    TS_SD_READONLY, TfLBIClick,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, ChangeWindowMessageFilterEx, CreateIconIndirect, CreateWindowExW,
    DefWindowProcW, DestroyWindow, GetClassNameW, GetCursorPos, GetGUIThreadInfo,
    GetSystemMetrics, GetWindowLongPtrW, GetWindowLongW, GetWindowRect, RegisterClassExW,
    SendMessageW, SetWindowLongPtrW, ASFW_ANY, CREATESTRUCTW, GUITHREADINFO, GWLP_USERDATA,
    GWL_STYLE, HICON, HWND_MESSAGE, ICONINFO, MSGFLT_ALLOW, SM_CXSMICON, WM_CREATE, WM_NCDESTROY,
    WNDCLASSEXW,
};

use crate::pipe_client::PipeClient;

static DLL_HMODULE: AtomicUsize = AtomicUsize::new(0);
static LIVE_OBJECTS: AtomicUsize = AtomicUsize::new(0);
static NEXT_SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

const EM_GETPASSWORDCHAR: u32 = 0x00D2;
const ES_PASSWORD: i32 = 0x0020;

pub const CLSID_LINGTYPE_TIP: GUID = GUID::from_u128(CLSID_TIP_U128);

/// Display attribute GUID for Yelu's active preedit dotted underline (`TF_LS_DOT`).
const GUID_DISPLAY_ATTR_INPUT: GUID =
    GUID::from_u128(0x7A4C8E12_5B21_4D9A_9F3E_6C1D8E2B4A10);

/// Preserved-key GUID for `Ctrl+Space` Chinese ↔ English passthrough toggle.
const GUID_PRESERVEDKEY_TOGGLE_EN: GUID =
    GUID::from_u128(0x9E4B_2F10_7C3A_4D88_A102_5F6E_1B84_C901);
const PK_CTRL_SPACE: TF_PRESERVEDKEY = TF_PRESERVEDKEY {
    uVKey: 0x20, // VK_SPACE
    uModifiers: TF_MOD_CONTROL,
};

#[unsafe(no_mangle)]
pub extern "system" fn DllMain(hinst: HMODULE, reason: u32, _reserved: *mut c_void) -> BOOL {
    // Strictly adhere to Windows Loader Lock rules: never call USER32 (`UnregisterClassW`) here!
    if reason == DLL_PROCESS_ATTACH {
        DLL_HMODULE.store(hinst.0 as usize, Ordering::Relaxed);
    }
    BOOL(1)
}

#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if LIVE_OBJECTS.load(Ordering::Acquire) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(|| {
        if rclsid.is_null() || riid.is_null() || ppv.is_null() {
            return E_FAIL;
        }
        let clsid = unsafe { *rclsid };
        if clsid != CLSID_LINGTYPE_TIP {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let factory: IClassFactory = LingTypeClassFactory::new().into();
        unsafe { factory.query(riid, ppv) }
    })
    .unwrap_or(E_FAIL)
}

#[implement(IClassFactory)]
struct LingTypeClassFactory;

impl LingTypeClassFactory {
    fn new() -> Self {
        LIVE_OBJECTS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for LingTypeClassFactory {
    fn drop(&mut self) {
        LIVE_OBJECTS.fetch_sub(1, Ordering::AcqRel);
    }
}

impl IClassFactory_Impl for LingTypeClassFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Option<&IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> windows::core::Result<()> {
        if punkouter.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        if riid.is_null() || ppvobject.is_null() {
            return Err(E_FAIL.into());
        }
        let tip: ITfTextInputProcessorEx = LingTypeTip::new().into();
        unsafe { tip.query(riid, ppvobject).ok() }
    }

    fn LockServer(&self, flock: BOOL) -> windows::core::Result<()> {
        if flock.as_bool() {
            LIVE_OBJECTS.fetch_add(1, Ordering::AcqRel);
        } else {
            LIVE_OBJECTS.fetch_sub(1, Ordering::AcqRel);
        }
        Ok(())
    }
}

struct TipInner {
    thread_mgr: Option<ITfThreadMgr>,
    client_id: u32,
    thread_mgr_sink_cookie: u32,
    thread_focus_sink_cookie: u32,
    openclose_sink_cookie: u32,
    updating_compartment: Rc<Cell<bool>>,
    lang_bar_item: Option<ITfLangBarItem>,
    lang_bar_sinks: Rc<RefCell<Vec<(u32, ITfLangBarItemSink)>>>,
    composition: Rc<RefCell<Option<ITfComposition>>>,
    pipe: Rc<RefCell<PipeClient>>,
    session_id: u64,
    english_mode: Rc<Cell<bool>>,
    smart_punctuation: Rc<Cell<bool>>,
    shift_toggle: Rc<Cell<bool>>,
    default_en_in_code: Rc<Cell<bool>>,
    is_password_field: Rc<Cell<bool>>,
    is_code_app: bool,
    is_composing: Rc<Cell<bool>>,
    in_prediction_mode: Rc<Cell<bool>>,
    last_committed_cjk: Rc<Cell<bool>>,
    last_committed_ascii: Rc<Cell<bool>>,
    input_attr_atom: u32,
    click_hwnd: Option<HWND>,
    shift_tap_armed: bool,
    shift_down_time: Option<Instant>,
    shift_down_cursor: Option<POINT>,
    pending_surrounding_refresh: bool,
}

fn notify_lang_bar_sinks(sinks: &Rc<RefCell<Vec<(u32, ITfLangBarItemSink)>>>) {
    let cloned: Vec<ITfLangBarItemSink> = sinks.borrow().iter().map(|(_, s)| s.clone()).collect();
    for sink in cloned {
        let _ = unsafe { sink.OnUpdate(TF_LBI_ICON | TF_LBI_STATUS | TF_LBI_TEXT | TF_LBI_TOOLTIP) };
    }
}

#[implement(
    ITfTextInputProcessorEx,
    ITfThreadMgrEventSink,
    ITfThreadFocusSink,
    ITfKeyEventSink,
    ITfCompositionSink,
    ITfDisplayAttributeProvider
)]
struct LingTypeTip {
    // Boxed so `align_of::<LingTypeTip>() == align_of::<usize>()` (4 bytes on 32-bit i686 WoW64),
    // preventing `#[repr(C)]` padding before `this` inside `windows-implement 0.58`'s generated
    // `LingTypeTip_Impl` when an even number of interfaces are implemented!
    inner: Box<RefCell<TipInner>>,
}

impl LingTypeTip {
    fn new() -> Self {
        LIVE_OBJECTS.fetch_add(1, Ordering::AcqRel);
        let raw_mod = DLL_HMODULE.load(Ordering::Relaxed);
        let hmod = if raw_mod != 0 {
            Some(HMODULE(raw_mod as *mut _))
        } else {
            None
        };
        let pid = unsafe { GetCurrentProcessId() } as u64;
        let seq = NEXT_SESSION_SEQ.fetch_add(1, Ordering::Relaxed) & 0xFFFF_FFFF;
        let session_id = (pid << 32) | seq;
        Self {
            inner: Box::new(RefCell::new(TipInner {
                thread_mgr: None,
                client_id: 0,
                thread_mgr_sink_cookie: TF_INVALID_COOKIE,
                thread_focus_sink_cookie: TF_INVALID_COOKIE,
                openclose_sink_cookie: TF_INVALID_COOKIE,
                updating_compartment: Rc::new(Cell::new(false)),
                lang_bar_item: None,
                lang_bar_sinks: Rc::new(RefCell::new(Vec::new())),
                composition: Rc::new(RefCell::new(None)),
                pipe: Rc::new(RefCell::new(PipeClient::new(hmod))),
                session_id,
                english_mode: Rc::new(Cell::new(false)),
                smart_punctuation: Rc::new(Cell::new(true)),
                shift_toggle: Rc::new(Cell::new(true)),
                default_en_in_code: Rc::new(Cell::new(false)),
                is_password_field: Rc::new(Cell::new(false)),
                is_code_app: false,
                is_composing: Rc::new(Cell::new(false)),
                in_prediction_mode: Rc::new(Cell::new(false)),
                last_committed_cjk: Rc::new(Cell::new(false)),
                last_committed_ascii: Rc::new(Cell::new(false)),
                input_attr_atom: 0,
                click_hwnd: None,
                shift_tap_armed: false,
                shift_down_time: None,
                shift_down_cursor: None,
                pending_surrounding_refresh: false,
            })),
        }
    }
}

impl Drop for LingTypeTip {
    fn drop(&mut self) {
        if let Some(ch) = self.inner.borrow_mut().click_hwnd.take() {
            unsafe {
                let _ = DestroyWindow(ch);
            }
        }
        LIVE_OBJECTS.fetch_sub(1, Ordering::AcqRel);
    }
}

impl LingTypeTip_Impl {
    fn activate_common(&self, ptim: Option<&ITfThreadMgr>, tid: u32) -> windows::core::Result<()> {
        let Some(tm) = ptim else {
            return Err(E_FAIL.into());
        };
        {
            let mut inner = self.inner.borrow_mut();
            inner.thread_mgr = Some(tm.clone());
            inner.client_id = tid;
            inner.english_mode.set(false);
            inner.is_composing.set(false);
            inner.in_prediction_mode.set(false);
            inner.last_committed_cjk.set(false);
            inner.last_committed_ascii.set(false);
        }

        // Advise ITfThreadMgrEventSink and ITfThreadFocusSink
        if let Ok(source) = tm.cast::<ITfSource>() {
            if let Ok(sink) = unsafe { self.cast::<ITfThreadMgrEventSink>() } {
                if let Ok(cookie) = unsafe { source.AdviseSink(&ITfThreadMgrEventSink::IID, &sink) } {
                    self.inner.borrow_mut().thread_mgr_sink_cookie = cookie;
                }
            }
            if let Ok(fsink) = unsafe { self.cast::<ITfThreadFocusSink>() } {
                if let Ok(fcookie) = unsafe { source.AdviseSink(&ITfThreadFocusSink::IID, &fsink) } {
                    self.inner.borrow_mut().thread_focus_sink_cookie = fcookie;
                }
            }
        }

        // Advise ITfKeyEventSink and register `Ctrl+Space` preserved key for ZH ↔ EN passthrough toggle
        if let Ok(km) = tm.cast::<ITfKeystrokeMgr>() {
            let ksink: ITfKeyEventSink = unsafe { self.cast()? };
            let r = unsafe { km.AdviseKeyEventSink(tid, &ksink, true) };
            trace_log(&format!("ActivateEx AdviseKeyEventSink(tid={tid}) -> {r:?}"));
            let desc: Vec<u16> = "Toggle Chinese/English".encode_utf16().collect();
            let _ = unsafe { km.PreserveKey(tid, &GUID_PRESERVEDKEY_TOGGLE_EN, &PK_CTRL_SPACE, &desc) };
        }

        // Register our dotted-underline display attribute GUID atom so inline preedit renders
        // with a crisp native TSF dotted underline in Notepad, Chrome, VS Code, Word, and UWP apps!
        let attr_atom = unsafe {
            CoCreateInstance::<_, ITfCategoryMgr>(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER)
                .ok()
                .and_then(|cat| cat.RegisterGUID(&GUID_DISPLAY_ATTR_INPUT).ok())
                .unwrap_or(0)
        };
        self.inner.borrow_mut().input_attr_atom = attr_atom;

        // Initialize compartments FIRST (OPEN=1, CONVERSION=NATIVE) before adding the taskbar
        // GUID_LBI_INPUTMODE button, and advise standalone ITfCompartmentEventSink ONLY on
        // GUID_COMPARTMENT_KEYBOARD_OPENCLOSE (which Windows 11's `Ctrl+Space` toggles!).
        // Never listen to CONVERSION changes because Windows resets CONVERSION=0 on app focus!
        let (openclose_comp_opt, conv_comp_opt) = if let Ok(comp_mgr) = tm.cast::<ITfCompartmentMgr>() {
            (
                unsafe { comp_mgr.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE) }.ok(),
                unsafe { comp_mgr.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION) }.ok(),
            )
        } else {
            (None, None)
        };

        if openclose_comp_opt.is_some() || conv_comp_opt.is_some() {
            let (en_rc, upd_rc, sinks_rc, comp_rc, composing_rc, pred_rc, pipe_rc, sid) = {
                let inner = self.inner.borrow();
                (
                    inner.english_mode.clone(),
                    inner.updating_compartment.clone(),
                    inner.lang_bar_sinks.clone(),
                    inner.composition.clone(),
                    inner.is_composing.clone(),
                    inner.in_prediction_mode.clone(),
                    inner.pipe.clone(),
                    inner.session_id,
                )
            };
            upd_rc.set(true);
            if let Some(ref comp) = openclose_comp_opt {
                let var = windows::core::VARIANT::from(1i32);
                let _ = unsafe { comp.SetValue(tid, &var) };
                if let Ok(src) = comp.cast::<ITfSource>() {
                    let csink: ITfCompartmentEventSink = CompartmentSink::new(
                        tm.clone(),
                        tid,
                        comp.clone(),
                        en_rc,
                        upd_rc.clone(),
                        sinks_rc,
                        comp_rc,
                        composing_rc,
                        pred_rc,
                        pipe_rc,
                        sid,
                    )
                    .into();
                    if let Ok(c) = unsafe { src.AdviseSink(&ITfCompartmentEventSink::IID, &csink) } {
                        self.inner.borrow_mut().openclose_sink_cookie = c;
                    }
                }
            }
            if let Some(ref conv) = conv_comp_opt {
                let var = windows::core::VARIANT::from(TF_CONVERSIONMODE_NATIVE as i32);
                let _ = unsafe { conv.SetValue(tid, &var) };
            }
            upd_rc.set(false);
        }

        // Register native Windows 11 Language Bar Input Mode button ("中" / "英") via GUID_LBI_INPUTMODE
        if let Ok(lb_mgr) = tm.cast::<ITfLangBarItemMgr>() {
            let (en_rc, sp_rc, upd_rc, sinks_rc, comp_rc, composing_rc, pred_rc, pipe_rc, sid) = {
                let inner = self.inner.borrow();
                (
                    inner.english_mode.clone(),
                    inner.smart_punctuation.clone(),
                    inner.updating_compartment.clone(),
                    inner.lang_bar_sinks.clone(),
                    inner.composition.clone(),
                    inner.is_composing.clone(),
                    inner.in_prediction_mode.clone(),
                    inner.pipe.clone(),
                    inner.session_id,
                )
            };
            let btn: ITfLangBarItemButton = LingTypeLangBarButton::new(
                tm.clone(),
                en_rc,
                sp_rc,
                upd_rc,
                sinks_rc,
                comp_rc,
                composing_rc,
                pred_rc,
                openclose_comp_opt,
                conv_comp_opt,
                tid,
                pipe_rc,
                sid,
            )
            .into();
            let add_res = unsafe { lb_mgr.AddItem(&btn) };
            trace_log(&format!("ActivateEx LangBar AddItem -> {add_res:?}"));
            if add_res.is_ok() {
                let item: ITfLangBarItem = btn.into();
                self.inner.borrow_mut().lang_bar_item = Some(item);
            }
        }

        // Create UIPI-whitelisted message-only callback window on this STA thread so clicking
        // candidates in `ime-daemon`'s popup commits directly inside the host process (even elevated/admin!).
        let comp_sink_for_click: Option<ITfCompositionSink> = unsafe { self.cast().ok() };
        let click_hwnd = {
            let inner = self.inner.borrow();
            create_click_callback_window(ClickCallbackState {
                thread_mgr: tm.clone(),
                client_id: tid,
                composition: inner.composition.clone(),
                comp_sink: comp_sink_for_click,
                input_attr_atom: inner.input_attr_atom,
                pipe: inner.pipe.clone(),
                session_id: inner.session_id,
                english_mode: inner.english_mode.clone(),
                smart_punctuation: inner.smart_punctuation.clone(),
                is_password_field: inner.is_password_field.clone(),
                is_composing: inner.is_composing.clone(),
                in_prediction_mode: inner.in_prediction_mode.clone(),
                last_committed_cjk: inner.last_committed_cjk.clone(),
                last_committed_ascii: inner.last_committed_ascii.clone(),
            })
        };

        // Notify daemon of host process & initial password/disabled context status
        let proc_name = current_process_exe_name();
        let is_pw = is_password_or_disabled_context(None, None, Some(tm));
        let is_code = is_code_process(&proc_name);
        trace_log(&format!("ActivateEx OK in `{proc_name}` tid={tid} pw={is_pw} code={is_code}"));
        let (pipe_rc, sid) = {
            let mut inner = self.inner.borrow_mut();
            inner.is_password_field.set(is_pw);
            inner.is_code_app = is_code;
            inner.click_hwnd = click_hwnd;
            inner.last_committed_ascii.set(false);
            inner.shift_tap_armed = false;
            inner.shift_down_time = None;
            inner.shift_down_cursor = None;
            (inner.pipe.clone(), inner.session_id)
        };
        let focus_resp = pipe_rc.borrow_mut().send(&ClientRequest::FocusChanged {
            session_id: sid,
            process_name: proc_name,
            is_password_field: is_pw,
        });
        self.apply_config_response(focus_resp, is_code, None);
        if let Some(ch) = click_hwnd {
            let _ = pipe_rc
                .borrow_mut()
                .send(&ClientRequest::RegisterCallbackHwnd {
                    session_id: sid,
                    hwnd: ch.0 as usize as u64,
                });
        }
        Ok(())
    }

    fn apply_config_response(
        &self,
        resp: Option<DaemonResponse>,
        is_code: bool,
        pic: Option<&ITfContext>,
    ) {
        if let Some(DaemonResponse::Config {
            smart_punctuation,
            shift_toggle,
            default_en_in_code,
            auto_english_for_app,
            ..
        }) = resp
        {
            let should_auto_en = {
                let inner = self.inner.borrow();
                inner.smart_punctuation.set(smart_punctuation);
                inner.shift_toggle.set(shift_toggle);
                inner.default_en_in_code.set(default_en_in_code);
                (auto_english_for_app || (default_en_in_code && is_code)) && !inner.english_mode.get()
            };
            if should_auto_en {
                self.apply_english_mode(true, pic, true, false);
            }
        }
    }

    fn apply_daemon_action(
        &self,
        ctx: &ITfContext,
        commit_text: Option<String>,
        preedit: String,
        preedit_cursor_chars: u32,
    ) {
        let (cid, comp_rc, pipe_rc, sid, attr_atom) = {
            let inner = self.inner.borrow();
            (
                inner.client_id,
                inner.composition.clone(),
                inner.pipe.clone(),
                inner.session_id,
                inner.input_attr_atom,
            )
        };
        let comp_sink: Option<ITfCompositionSink> = unsafe { self.cast().ok() };

        let session: ITfEditSession = CommitAndPreeditSession::new(
            ctx.clone(),
            commit_text,
            preedit,
            preedit_cursor_chars,
            attr_atom,
            comp_sink,
            comp_rc,
            pipe_rc,
            sid,
        )
        .into();

        // IMPORTANT: Never combine TF_ES_SYNC with TF_ES_ASYNCDONTCARE (mutually exclusive -> E_INVALIDARG!).
        // TF_ES_ASYNCDONTCARE runs synchronously when possible and safely falls back to async in Chrome/VS Code.
        let _ = unsafe { ctx.RequestEditSession(cid, &session, TF_ES_ASYNCDONTCARE | TF_ES_READWRITE) };
    }

    /// Request a lightweight read-only TSF edit session to pull up to 48 UTF-16 chars
    /// immediately left of the caret into `ime-daemon` (gives neural LM & Auto-联想 live
    /// document context when clicking into existing sentences or moving the caret).
    fn request_surrounding_text(&self, ctx: &ITfContext) {
        let (cid, pipe_rc, sid, cjk_rc, ascii_rc, is_pw) = {
            let inner = self.inner.borrow();
            (
                inner.client_id,
                inner.pipe.clone(),
                inner.session_id,
                inner.last_committed_cjk.clone(),
                inner.last_committed_ascii.clone(),
                inner.is_password_field.get(),
            )
        };
        if is_pw {
            return;
        }
        let session: ITfEditSession =
            ReadSurroundingTextSession::new(ctx.clone(), pipe_rc, sid, cjk_rc, ascii_rc).into();
        let _ = unsafe { ctx.RequestEditSession(cid, &session, TF_ES_ASYNCDONTCARE | TF_ES_READ) };
    }

    /// Set Chinese (`false`) vs English passthrough (`true`) mode, updating both TSF compartments,
    /// clearing any active composition/popup when turning IME off, refreshing the taskbar `中`/`英` icon,
    /// and optionally showing a brief near-caret Acrylic mode HUD!
    fn apply_english_mode(
        &self,
        now_english: bool,
        pic: Option<&ITfContext>,
        write_compartments: bool,
        show_hud: bool,
    ) {
        let (tm_opt, tid, had_comp, pipe_rc, sid, sinks_rc) = {
            let inner = self.inner.borrow();
            inner.english_mode.set(now_english);
            let had_comp = inner.is_composing.get() || inner.composition.borrow().is_some();
            if now_english {
                inner.is_composing.set(false);
                inner.in_prediction_mode.set(false);
                inner.last_committed_cjk.set(false);
                inner.last_committed_ascii.set(false);
            }
            (
                inner.thread_mgr.clone(),
                inner.client_id,
                had_comp,
                inner.pipe.clone(),
                inner.session_id,
                inner.lang_bar_sinks.clone(),
            )
        };

        if now_english {
            // Clear any active preedit composition and dismiss daemon popup immediately.
            if had_comp {
                if let Some(ctx) = pic {
                    self.apply_daemon_action(ctx, None, String::new(), 0);
                } else if let Some(ref tm) = tm_opt {
                    if let Ok(dm) = unsafe { tm.GetFocus() } {
                        if let Ok(ctx) = unsafe { dm.GetTop() } {
                            self.apply_daemon_action(&ctx, None, String::new(), 0);
                        }
                    }
                }
            }
            let _ = pipe_rc
                .borrow_mut()
                .send(&ClientRequest::ResetSession { session_id: sid });
        }

        if show_hud {
            send_fallback_caret_rect(&pipe_rc, sid);
            let _ = pipe_rc.borrow_mut().send(&ClientRequest::ShowModeHud {
                session_id: sid,
                label: if now_english { "英".into() } else { "中".into() },
            });
        }

        // Sync Windows TSF OPENCLOSE + CONVERSION compartments (guarded against OnChange re-entrancy!)
        if write_compartments {
            if let Some(tm) = tm_opt {
                if let Ok(comp_mgr) = tm.cast::<ITfCompartmentMgr>() {
                    let upd = self.inner.borrow().updating_compartment.clone();
                    upd.set(true);
                    if let Ok(open_comp) =
                        unsafe { comp_mgr.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE) }
                    {
                        let var = windows::core::VARIANT::from(i32::from(!now_english));
                        let _ = unsafe { open_comp.SetValue(tid, &var) };
                    }
                    if let Ok(conv) = unsafe {
                        comp_mgr.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION)
                    } {
                        let mode = if now_english {
                            TF_CONVERSIONMODE_ALPHANUMERIC as i32
                        } else {
                            TF_CONVERSIONMODE_NATIVE as i32
                        };
                        let var = windows::core::VARIANT::from(mode);
                        let _ = unsafe { conv.SetValue(tid, &var) };
                    }
                    upd.set(false);
                }
            }
        }

        // Refresh Windows 11 taskbar input indicator icon & tooltip (`中` <-> `英`) immediately!
        notify_lang_bar_sinks(&sinks_rc);
        trace_log(&format!(
            "Mode switched: english_mode={now_english} ({})",
            if now_english { "英" } else { "中" }
        ));
    }

    fn toggle_english_mode(&self, pic: Option<&ITfContext>) {
        let next = !self.inner.borrow().english_mode.get();
        self.apply_english_mode(next, pic, true, true);
    }

    /// Handle a solo `Shift` release (no intervening key, no mouse click/drag, not held >= 450 ms):
    /// - If currently composing in Chinese mode, commits the raw ASCII preedit first (like
    ///   Microsoft Pinyin / Sogou) so typed English words aren't lost.
    /// - Toggles `中` <-> `英` cleanly while returning `false` so the host app still sees
    ///   matching `WM_KEYUP(VK_SHIFT)` and never suffers stuck-Shift issues.
    fn try_handle_shift_tap_up(&self, pic: Option<&ITfContext>, vk: u16) {
        if !is_shift_vk(vk) {
            return;
        }
        let (armed, down_time, down_cursor, shift_enabled, was_composing, was_english, is_pw, pipe_rc, sid) = {
            let mut inner = self.inner.borrow_mut();
            let armed = std::mem::replace(&mut inner.shift_tap_armed, false);
            let down_time = inner.shift_down_time.take();
            let down_cursor = inner.shift_down_cursor.take();
            (
                armed,
                down_time,
                down_cursor,
                inner.shift_toggle.get(),
                inner.is_composing.get(),
                inner.english_mode.get(),
                inner.is_password_field.get(),
                inner.pipe.clone(),
                inner.session_id,
            )
        };
        if !armed || !shift_enabled || is_pw {
            return;
        }
        if down_time.is_some_and(|t| t.elapsed() > Duration::from_millis(450)) {
            return;
        }
        // Disarm if any mouse button was clicked during Shift (prevents Shift+Click false toggles!).
        let mouse_clicked = unsafe {
            (GetAsyncKeyState(0x01) as u16 & 0x8001) != 0
                || (GetAsyncKeyState(0x02) as u16 & 0x8001) != 0
                || (GetAsyncKeyState(0x04) as u16 & 0x8001) != 0
        };
        if mouse_clicked {
            return;
        }
        if let Some(p0) = down_cursor {
            let mut p1 = POINT::default();
            if unsafe { GetCursorPos(&mut p1) }.is_ok()
                && ((p1.x - p0.x).abs() > 16 || (p1.y - p0.y).abs() > 16)
            {
                return;
            }
        }

        // If switching from Chinese -> English mid-composition, commit raw buffer via Enter first
        // and clear `is_composing` so `apply_english_mode` doesn't schedule a duplicate edit session!
        if !was_english && was_composing {
            if let Some(DaemonResponse::Action {
                commit_text: Some(raw_commit),
                ..
            }) = pipe_rc.borrow_mut().send(&ClientRequest::KeyEvent {
                session_id: sid,
                vk_code: 0x0D, // VK_RETURN commits raw ASCII literally
                ch: None,
                modifiers: 0,
            }) {
                self.inner.borrow().is_composing.set(false);
                if let Some(ctx) = pic {
                    self.apply_daemon_action(ctx, Some(raw_commit), String::new(), 0);
                }
            }
        }

        self.apply_english_mode(!was_english, pic, true, true);
    }

    /// Read live English passthrough state — respects both our local flag (toggled by direct
    /// `Ctrl+Space` or taskbar click) AND Windows CTF `GUID_COMPARTMENT_KEYBOARD_OPENCLOSE == 0`!
    fn effective_english_mode(&self) -> bool {
        let (local_en, tm_opt) = {
            let inner = self.inner.borrow();
            (inner.english_mode.get(), inner.thread_mgr.clone())
        };
        if local_en {
            return true;
        }
        if let Some(tm) = tm_opt {
            if let Ok(cm) = tm.cast::<ITfCompartmentMgr>() {
                if let Ok(comp) = unsafe { cm.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE) }
                {
                    if let Ok(val) = unsafe { comp.GetValue() } {
                        if let Ok(open_i32) = i32::try_from(&val) {
                            if open_i32 == 0 {
                                self.apply_english_mode(true, None, false, false);
                                return true;
                            }
                        }
                    }
                }
            }
        }
        false
    }
}

impl ITfTextInputProcessor_Impl for LingTypeTip_Impl {
    fn Activate(&self, ptim: Option<&ITfThreadMgr>, tid: u32) -> windows::core::Result<()> {
        catch_unwind(AssertUnwindSafe(|| self.activate_common(ptim, tid)))
            .unwrap_or_else(|_| Err(E_FAIL.into()))
    }

    fn Deactivate(&self) -> windows::core::Result<()> {
        catch_unwind(AssertUnwindSafe(|| {
            trace_log("Deactivate()");
            let (tm, tid, cookie, fcookie, oc_cookie, lb_item, click_hwnd, pipe_rc, sid) = {
                let mut inner = self.inner.borrow_mut();
                let tm = inner.thread_mgr.take();
                let tid = inner.client_id;
                let cookie = inner.thread_mgr_sink_cookie;
                let fcookie = inner.thread_focus_sink_cookie;
                let oc_cookie = inner.openclose_sink_cookie;
                let lb_item = inner.lang_bar_item.take();
                let click_hwnd = inner.click_hwnd.take();
                inner.thread_mgr_sink_cookie = TF_INVALID_COOKIE;
                inner.thread_focus_sink_cookie = TF_INVALID_COOKIE;
                inner.openclose_sink_cookie = TF_INVALID_COOKIE;
                inner.is_composing.set(false);
                inner.in_prediction_mode.set(false);
                inner.last_committed_cjk.set(false);
                inner.last_committed_ascii.set(false);
                inner.shift_tap_armed = false;
                inner.shift_down_time = None;
                inner.shift_down_cursor = None;
                *inner.composition.borrow_mut() = None;
                (
                    tm,
                    tid,
                    cookie,
                    fcookie,
                    oc_cookie,
                    lb_item,
                    click_hwnd,
                    inner.pipe.clone(),
                    inner.session_id,
                )
            };
            if let Some(ch) = click_hwnd {
                unsafe {
                    let _ = DestroyWindow(ch);
                }
                let _ = pipe_rc
                    .borrow_mut()
                    .send(&ClientRequest::RegisterCallbackHwnd {
                        session_id: sid,
                        hwnd: 0,
                    });
            }
            if let Some(tm) = tm {
                if let Ok(comp_mgr) = tm.cast::<ITfCompartmentMgr>() {
                    if oc_cookie != TF_INVALID_COOKIE {
                        if let Ok(comp) =
                            unsafe { comp_mgr.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE) }
                        {
                            if let Ok(src) = comp.cast::<ITfSource>() {
                                let _ = unsafe { src.UnadviseSink(oc_cookie) };
                            }
                        }
                    }
                }
                if let Some(item) = lb_item {
                    if let Ok(lb_mgr) = tm.cast::<ITfLangBarItemMgr>() {
                        let _ = unsafe { lb_mgr.RemoveItem(&item) };
                    }
                }
                if let Ok(source) = tm.cast::<ITfSource>() {
                    if cookie != TF_INVALID_COOKIE {
                        let _ = unsafe { source.UnadviseSink(cookie) };
                    }
                    if fcookie != TF_INVALID_COOKIE {
                        let _ = unsafe { source.UnadviseSink(fcookie) };
                    }
                }
                if let Ok(km) = tm.cast::<ITfKeystrokeMgr>() {
                    let _ =
                        unsafe { km.UnpreserveKey(&GUID_PRESERVEDKEY_TOGGLE_EN, &PK_CTRL_SPACE) };
                    let _ = unsafe { km.UnadviseKeyEventSink(tid) };
                }
            }
            self.inner.borrow().lang_bar_sinks.borrow_mut().clear();
            let _ = pipe_rc
                .borrow_mut()
                .send(&ClientRequest::ResetSession { session_id: sid });
            Ok(())
        }))
        .unwrap_or(Ok(()))
    }
}

impl ITfTextInputProcessorEx_Impl for LingTypeTip_Impl {
    fn ActivateEx(
        &self,
        ptim: Option<&ITfThreadMgr>,
        tid: u32,
        _dwflags: u32,
    ) -> windows::core::Result<()> {
        catch_unwind(AssertUnwindSafe(|| self.activate_common(ptim, tid)))
            .unwrap_or_else(|_| Err(E_FAIL.into()))
    }
}

impl ITfDisplayAttributeProvider_Impl for LingTypeTip_Impl {
    fn EnumDisplayAttributeInfo(&self) -> windows::core::Result<IEnumTfDisplayAttributeInfo> {
        Ok(YeluEnumDisplayAttributeInfo::new().into())
    }

    fn GetDisplayAttributeInfo(
        &self,
        guid: *const GUID,
    ) -> windows::core::Result<ITfDisplayAttributeInfo> {
        if guid.is_null() || unsafe { *guid } != GUID_DISPLAY_ATTR_INPUT {
            return Err(E_FAIL.into());
        }
        Ok(YeluInputDisplayAttributeInfo::new().into())
    }
}

#[implement(ITfDisplayAttributeInfo)]
struct YeluInputDisplayAttributeInfo;

impl YeluInputDisplayAttributeInfo {
    fn new() -> Self {
        LIVE_OBJECTS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for YeluInputDisplayAttributeInfo {
    fn drop(&mut self) {
        LIVE_OBJECTS.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ITfDisplayAttributeInfo_Impl for YeluInputDisplayAttributeInfo_Impl {
    fn GetGUID(&self) -> windows::core::Result<GUID> {
        Ok(GUID_DISPLAY_ATTR_INPUT)
    }

    fn GetDescription(&self) -> windows::core::Result<BSTR> {
        Ok(BSTR::from("Yelu Active Preedit"))
    }

    fn GetAttributeInfo(&self, pda: *mut TF_DISPLAYATTRIBUTE) -> windows::core::Result<()> {
        if pda.is_null() {
            return Err(E_FAIL.into());
        }
        let none_col = TF_DA_COLOR {
            r#type: TF_CT_NONE,
            Anonymous: TF_DA_COLOR_0 { nIndex: 0 },
        };
        unsafe {
            *pda = TF_DISPLAYATTRIBUTE {
                crText: none_col,
                crBk: none_col,
                lsStyle: TF_LS_DOT,
                fBoldLine: BOOL(0),
                crLine: none_col,
                bAttr: TF_ATTR_INPUT,
            };
        }
        Ok(())
    }

    fn SetAttributeInfo(&self, _pda: *const TF_DISPLAYATTRIBUTE) -> windows::core::Result<()> {
        Ok(())
    }

    fn Reset(&self) -> windows::core::Result<()> {
        Ok(())
    }
}

#[implement(IEnumTfDisplayAttributeInfo)]
struct YeluEnumDisplayAttributeInfo {
    index: Cell<u32>,
}

impl YeluEnumDisplayAttributeInfo {
    fn new() -> Self {
        LIVE_OBJECTS.fetch_add(1, Ordering::AcqRel);
        Self {
            index: Cell::new(0),
        }
    }
}

impl Drop for YeluEnumDisplayAttributeInfo {
    fn drop(&mut self) {
        LIVE_OBJECTS.fetch_sub(1, Ordering::AcqRel);
    }
}

impl IEnumTfDisplayAttributeInfo_Impl for YeluEnumDisplayAttributeInfo_Impl {
    fn Clone(&self) -> windows::core::Result<IEnumTfDisplayAttributeInfo> {
        let cloned = YeluEnumDisplayAttributeInfo::new();
        cloned.index.set(self.index.get());
        Ok(cloned.into())
    }

    fn Next(
        &self,
        ulcount: u32,
        rginfo: *mut Option<ITfDisplayAttributeInfo>,
        pcfetched: *mut u32,
    ) -> windows::core::Result<()> {
        let mut fetched = 0u32;
        if ulcount > 0 && self.index.get() == 0 && !rginfo.is_null() {
            unsafe {
                *rginfo = Some(YeluInputDisplayAttributeInfo::new().into());
            }
            self.index.set(1);
            fetched = 1;
        }
        if !pcfetched.is_null() {
            unsafe {
                *pcfetched = fetched;
            }
        }
        if fetched == ulcount {
            Ok(())
        } else {
            Err(S_FALSE.into())
        }
    }

    fn Reset(&self) -> windows::core::Result<()> {
        self.index.set(0);
        Ok(())
    }

    fn Skip(&self, ulcount: u32) -> windows::core::Result<()> {
        let next = self.index.get().saturating_add(ulcount).min(1);
        self.index.set(next);
        Ok(())
    }
}

impl ITfThreadMgrEventSink_Impl for LingTypeTip_Impl {
    fn OnInitDocumentMgr(&self, _pdim: Option<&ITfDocumentMgr>) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnUninitDocumentMgr(&self, _pdim: Option<&ITfDocumentMgr>) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnSetFocus(
        &self,
        pdimfocus: Option<&ITfDocumentMgr>,
        _pdimprevfocus: Option<&ITfDocumentMgr>,
    ) -> windows::core::Result<()> {
        catch_unwind(AssertUnwindSafe(|| {
            let proc_name = current_process_exe_name();
            let tm_opt = self.inner.borrow().thread_mgr.clone();
            let is_pw = is_password_or_disabled_context(None, pdimfocus, tm_opt.as_ref());
            let is_code = is_code_process(&proc_name);
            let (pipe_rc, sid, click_hwnd) = {
                let mut inner = self.inner.borrow_mut();
                inner.is_password_field.set(is_pw);
                inner.is_code_app = is_code;
                inner.is_composing.set(false);
                inner.in_prediction_mode.set(false);
                inner.last_committed_cjk.set(false);
                inner.last_committed_ascii.set(false);
                inner.shift_tap_armed = false;
                inner.shift_down_time = None;
                inner.shift_down_cursor = None;
                inner.pending_surrounding_refresh = false;
                *inner.composition.borrow_mut() = None;
                (inner.pipe.clone(), inner.session_id, inner.click_hwnd)
            };
            let focus_resp = pipe_rc.borrow_mut().send(&ClientRequest::FocusChanged {
                session_id: sid,
                process_name: proc_name,
                is_password_field: is_pw,
            });
            let top_ctx = pdimfocus.and_then(|dm| unsafe { dm.GetTop() }.ok());
            self.apply_config_response(focus_resp, is_code, top_ctx.as_ref());
            if let Some(ch) = click_hwnd {
                let _ = pipe_rc
                    .borrow_mut()
                    .send(&ClientRequest::RegisterCallbackHwnd {
                        session_id: sid,
                        hwnd: ch.0 as usize as u64,
                    });
            }
            if !is_pw {
                send_fallback_caret_rect(&pipe_rc, sid);
                if let Some(ctx) = top_ctx {
                    self.request_surrounding_text(&ctx);
                }
            }
            Ok(())
        }))
        .unwrap_or(Ok(()))
    }

    fn OnPushContext(&self, _pic: Option<&ITfContext>) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnPopContext(&self, _pic: Option<&ITfContext>) -> windows::core::Result<()> {
        Ok(())
    }
}

impl ITfThreadFocusSink_Impl for LingTypeTip_Impl {
    fn OnSetThreadFocus(&self) -> windows::core::Result<()> {
        catch_unwind(AssertUnwindSafe(|| {
            let proc_name = current_process_exe_name();
            let tm_opt = self.inner.borrow().thread_mgr.clone();
            let is_pw = is_password_or_disabled_context(None, None, tm_opt.as_ref());
            let is_code = is_code_process(&proc_name);
            let (pipe_rc, sid, click_hwnd) = {
                let mut inner = self.inner.borrow_mut();
                inner.is_password_field.set(is_pw);
                inner.is_code_app = is_code;
                (inner.pipe.clone(), inner.session_id, inner.click_hwnd)
            };
            let resp = pipe_rc.borrow_mut().send(&ClientRequest::FocusChanged {
                session_id: sid,
                process_name: proc_name,
                is_password_field: is_pw,
            });
            self.apply_config_response(resp, is_code, None);
            if let Some(ch) = click_hwnd {
                let _ = pipe_rc
                    .borrow_mut()
                    .send(&ClientRequest::RegisterCallbackHwnd {
                        session_id: sid,
                        hwnd: ch.0 as usize as u64,
                    });
            }
            Ok(())
        }))
        .unwrap_or(Ok(()))
    }

    fn OnKillThreadFocus(&self) -> windows::core::Result<()> {
        catch_unwind(AssertUnwindSafe(|| {
            let (pipe_rc, sid) = {
                let mut inner = self.inner.borrow_mut();
                inner.is_composing.set(false);
                inner.in_prediction_mode.set(false);
                inner.shift_tap_armed = false;
                inner.shift_down_time = None;
                inner.shift_down_cursor = None;
                (inner.pipe.clone(), inner.session_id)
            };
            let _ = pipe_rc
                .borrow_mut()
                .send(&ClientRequest::ResetSession { session_id: sid });
            Ok(())
        }))
        .unwrap_or(Ok(()))
    }
}

impl ITfKeyEventSink_Impl for LingTypeTip_Impl {
    fn OnSetFocus(&self, _fforeground: BOOL) -> windows::core::Result<()> {
        Ok(())
    }

    /// Strictly read-only key decision: NEVER mutates daemon composition state!
    /// Prevents double-typing or dropped keys when apps invoke OnTestKeyDown multiple times
    /// or call OnKeyDown directly.
    fn OnTestKeyDown(
        &self,
        pic: Option<&ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> windows::core::Result<BOOL> {
        catch_unwind(AssertUnwindSafe(|| {
            let vk = (wparam.0 & 0xFFFF) as u16;
            let (modifiers, win_down) = current_modifiers();

            // Track solo Shift tap (`Shift` down -> no other key/mouse -> `Shift` up) for quick 中/英 toggle!
            if is_shift_vk(vk) {
                let is_repeat = ((lparam.0 >> 30) & 1) != 0;
                let other_mods = (modifiers & 1) != 0 || (modifiers & 4) != 0 || win_down;
                let mut inner = self.inner.borrow_mut();
                if is_repeat || other_mods || !inner.shift_toggle.get() {
                    inner.shift_tap_armed = false;
                } else if !inner.shift_tap_armed {
                    inner.shift_tap_armed = true;
                    inner.shift_down_time = Some(Instant::now());
                    // Reset GetAsyncKeyState LSB latch for mouse buttons at Shift-down time!
                    unsafe {
                        let _ = GetAsyncKeyState(0x01);
                        let _ = GetAsyncKeyState(0x02);
                        let _ = GetAsyncKeyState(0x04);
                    }
                    let mut pt = POINT::default();
                    inner.shift_down_cursor = if unsafe { GetCursorPos(&mut pt) }.is_ok() {
                        Some(pt)
                    } else {
                        None
                    };
                }
                return Ok(BOOL(0));
            }
            // Any other key pressed while Shift is held immediately disarms solo-Shift tap!
            if self.inner.borrow().shift_tap_armed {
                self.inner.borrow_mut().shift_tap_armed = false;
            }
            // Never intercept bare modifier keys (Ctrl, Alt, Win)
            if matches!(vk, 0x11 | 0x12 | 0x5B | 0x5C | 0xA2..=0xA5) {
                return Ok(BOOL(0));
            }

            // Security guard: never intercept keystrokes in password fields or TSF-disabled contexts!
            let is_pw = is_password_or_disabled_context(pic, None, None);
            if is_pw {
                let (had_state, pipe_rc, sid) = {
                    let inner = self.inner.borrow();
                    inner.is_password_field.set(true);
                    let had = inner.is_composing.get()
                        || inner.in_prediction_mode.get()
                        || inner.composition.borrow().is_some();
                    inner.is_composing.set(false);
                    inner.in_prediction_mode.set(false);
                    (had, inner.pipe.clone(), inner.session_id)
                };
                if had_state {
                    if let Some(ctx) = pic {
                        self.apply_daemon_action(ctx, None, String::new(), 0);
                    }
                    let _ = pipe_rc
                        .borrow_mut()
                        .send(&ClientRequest::ResetSession { session_id: sid });
                }
                return Ok(BOOL(0));
            } else if self.inner.borrow().is_password_field.get() {
                self.inner.borrow().is_password_field.set(false);
            }

            let ch = vk_to_char(vk, lparam);
            let english_mode = self.effective_english_mode();
            let (is_composing, in_pred, last_cjk, last_ascii, is_code, smart_punct, pipe_rc, sid) = {
                let inner = self.inner.borrow();
                (
                    inner.is_composing.get(),
                    inner.in_prediction_mode.get(),
                    inner.last_committed_cjk.get(),
                    inner.last_committed_ascii.get(),
                    inner.is_code_app,
                    inner.smart_punctuation.get(),
                    inner.pipe.clone(),
                    inner.session_id,
                )
            };

            // Schedule surrounding-text refresh on KeyUp (AFTER host app moves caret!) when user
            // navigates with arrows/Home/End/PgUp/PgDn in idle state.
            if !is_composing && !english_mode && matches!(vk, 0x21..=0x28) {
                self.inner.borrow_mut().pending_surrounding_refresh = true;
            }

            // Track idle digits `0..=9` so decimals/times right after Chinese (`价格3.14`, `10:30`)
            // immediately clear `last_committed_cjk` and stay ASCII!
            if !is_composing && !english_mode && (modifiers & 5) == 0 && (0x30..=0x39).contains(&vk) && !in_pred {
                let inner = self.inner.borrow();
                inner.last_committed_cjk.set(false);
                inner.last_committed_ascii.set(true);
            }

            let eat = should_eat_key_full(
                vk,
                ch,
                modifiers,
                win_down,
                english_mode,
                is_composing,
                in_pred,
                last_cjk,
                last_ascii,
                is_code,
                smart_punct,
            );

            // If user is in Proactive Prediction Mode and hits a non-eaten key (Space, Enter,
            // Backspace, arrows, etc.), immediately dismiss the prediction bar without eating the key!
            if !eat && !english_mode && !is_composing && in_pred {
                self.inner.borrow().in_prediction_mode.set(false);
                let _ = pipe_rc
                    .borrow_mut()
                    .send(&ClientRequest::ResetSession { session_id: sid });
            }

            Ok(BOOL(i32::from(eat)))
        }))
        .unwrap_or(Ok(BOOL(0)))
    }

    fn OnTestKeyUp(
        &self,
        pic: Option<&ITfContext>,
        wparam: WPARAM,
        _lparam: LPARAM,
    ) -> windows::core::Result<BOOL> {
        catch_unwind(AssertUnwindSafe(|| {
            let vk = (wparam.0 & 0xFFFF) as u16;
            self.try_handle_shift_tap_up(pic, vk);
            if matches!(vk, 0x21..=0x28) {
                let pending = {
                    let mut inner = self.inner.borrow_mut();
                    std::mem::replace(&mut inner.pending_surrounding_refresh, false)
                };
                if pending {
                    if let Some(ctx) = pic {
                        self.request_surrounding_text(ctx);
                    }
                }
            }
            Ok(BOOL(0))
        }))
        .unwrap_or(Ok(BOOL(0)))
    }

    fn OnKeyDown(
        &self,
        pic: Option<&ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> windows::core::Result<BOOL> {
        catch_unwind(AssertUnwindSafe(|| {
            let vk = (wparam.0 & 0xFFFF) as u16;
            if is_shift_vk(vk) {
                return Ok(BOOL(0));
            }
            if self.inner.borrow().shift_tap_armed {
                self.inner.borrow_mut().shift_tap_armed = false;
            }
            if matches!(vk, 0x11 | 0x12 | 0x5B | 0x5C | 0xA2..=0xA5) {
                return Ok(BOOL(0));
            }

            let (modifiers, win_down) = current_modifiers();
            if win_down || (modifiers & 4) != 0 {
                return Ok(BOOL(0));
            }

            // Ctrl+Space toggles Chinese IME <-> English full passthrough while staying selected!
            if vk == 0x20 && modifiers == 1 {
                self.toggle_english_mode(pic);
                return Ok(BOOL(1));
            }

            // In English passthrough mode or password/disabled fields, pass EVERY key untouched!
            if self.effective_english_mode() || is_password_or_disabled_context(pic, None, None) {
                return Ok(BOOL(0));
            }

            // Ctrl+. (`VK_OEM_PERIOD = 0xBE`) toggles Smart Chinese Punctuation (`。` <-> `.`) live!
            if vk == 0xBE && modifiers == 1 {
                let (pipe_rc, sid, sinks_rc) = {
                    let inner = self.inner.borrow();
                    (inner.pipe.clone(), inner.session_id, inner.lang_bar_sinks.clone())
                };
                send_fallback_caret_rect(&pipe_rc, sid);
                let resp = pipe_rc
                    .borrow_mut()
                    .send(&ClientRequest::ToggleSmartPunct { session_id: sid });
                if let Some(DaemonResponse::Config {
                    smart_punctuation,
                    shift_toggle,
                    default_en_in_code,
                    ..
                }) = resp
                {
                    let inner = self.inner.borrow();
                    inner.smart_punctuation.set(smart_punctuation);
                    inner.shift_toggle.set(shift_toggle);
                    inner.default_en_in_code.set(default_en_in_code);
                    notify_lang_bar_sinks(&sinks_rc);
                }
                return Ok(BOOL(1));
            }

            let ch = vk_to_char(vk, lparam);

            let (pipe_rc, sid) = {
                let inner = self.inner.borrow();
                (inner.pipe.clone(), inner.session_id)
            };

            let resp = pipe_rc.borrow_mut().send(&ClientRequest::KeyEvent {
                session_id: sid,
                vk_code: vk,
                ch,
                modifiers,
            });

            let Some(DaemonResponse::Action {
                consumed,
                commit_text,
                preedit,
                preedit_cursor_chars,
                inline_text,
                prediction_mode,
                smart_punctuation,
                ..
            }) = resp
            else {
                // Daemon unreachable: never drop keys — reset local state and pass through cleanly!
                let inner = self.inner.borrow();
                inner.is_composing.set(false);
                inner.in_prediction_mode.set(false);
                return Ok(BOOL(0));
            };

            {
                let inner = self.inner.borrow();
                inner.is_composing.set(!preedit.is_empty());
                inner.in_prediction_mode.set(prediction_mode);
                inner.smart_punctuation.set(smart_punctuation);
                if let Some(ref committed) = commit_text {
                    if let Some(last_ch) = committed.chars().last() {
                        inner.last_committed_cjk.set(is_cjk_or_zh_punct(last_ch));
                        inner.last_committed_ascii.set(last_ch.is_ascii_alphanumeric());
                    }
                } else if !consumed && matches!(vk, 0x0D | 0x08 | 0x20) {
                    inner.last_committed_cjk.set(false);
                    inner.last_committed_ascii.set(false);
                }
            }

            if consumed {
                trace_log(&format!(
                    "OnKeyDown vk=0x{vk:02X} ch={ch:?} -> consumed commit={commit_text:?} preedit=`{preedit}`"
                ));
                if let Some(ctx) = pic {
                    let (display_preedit, display_cursor) = match inline_text {
                        Some(it) if !it.is_empty() => {
                            let len = it.chars().count() as u32;
                            (it, len)
                        }
                        _ => (preedit, preedit_cursor_chars),
                    };
                    if commit_text.is_some()
                        || !display_preedit.is_empty()
                        || self.inner.borrow().composition.borrow().is_some()
                    {
                        self.apply_daemon_action(ctx, commit_text, display_preedit, display_cursor);
                    }
                }
                return Ok(BOOL(1));
            }

            Ok(BOOL(0))
        }))
        .unwrap_or(Ok(BOOL(0)))
    }

    fn OnKeyUp(
        &self,
        pic: Option<&ITfContext>,
        wparam: WPARAM,
        _lparam: LPARAM,
    ) -> windows::core::Result<BOOL> {
        catch_unwind(AssertUnwindSafe(|| {
            let vk = (wparam.0 & 0xFFFF) as u16;
            self.try_handle_shift_tap_up(pic, vk);
            Ok(BOOL(0))
        }))
        .unwrap_or(Ok(BOOL(0)))
    }

    fn OnPreservedKey(
        &self,
        pic: Option<&ITfContext>,
        rguid: *const GUID,
    ) -> windows::core::Result<BOOL> {
        catch_unwind(AssertUnwindSafe(|| {
            if !rguid.is_null() && unsafe { *rguid } == GUID_PRESERVEDKEY_TOGGLE_EN {
                self.toggle_english_mode(pic);
                return Ok(BOOL(1));
            }
            Ok(BOOL(0))
        }))
        .unwrap_or(Ok(BOOL(0)))
    }
}

impl ITfCompositionSink_Impl for LingTypeTip_Impl {
    fn OnCompositionTerminated(
        &self,
        _ecwrite: u32,
        _pcomposition: Option<&ITfComposition>,
    ) -> windows::core::Result<()> {
        catch_unwind(AssertUnwindSafe(|| {
            let (pipe_rc, sid) = {
                let inner = self.inner.borrow();
                inner.is_composing.set(false);
                inner.in_prediction_mode.set(false);
                // Safe against re-entrancy: never panic even if called while comp_slot is borrowed!
                if let Ok(mut slot) = inner.composition.try_borrow_mut() {
                    *slot = None;
                }
                (inner.pipe.clone(), inner.session_id)
            };
            let _ = pipe_rc
                .borrow_mut()
                .send(&ClientRequest::ResetSession { session_id: sid });
            Ok(())
        }))
        .unwrap_or(Ok(()))
    }
}

/// Standalone single-interface COM sink for `GUID_COMPARTMENT_KEYBOARD_OPENCLOSE` so Windows 11
/// `ctfmon.exe` `Ctrl+Space` toggles stay 100% in sync on both x64 and 32-bit WoW64 without
/// multi-interface thunk issues.
#[implement(ITfCompartmentEventSink)]
struct CompartmentSink {
    thread_mgr: ITfThreadMgr,
    client_id: u32,
    comp: ITfCompartment,
    english_mode: Rc<Cell<bool>>,
    updating_compartment: Rc<Cell<bool>>,
    lang_bar_sinks: Rc<RefCell<Vec<(u32, ITfLangBarItemSink)>>>,
    composition: Rc<RefCell<Option<ITfComposition>>>,
    is_composing: Rc<Cell<bool>>,
    in_prediction_mode: Rc<Cell<bool>>,
    pipe: Rc<RefCell<PipeClient>>,
    session_id: u64,
}

impl CompartmentSink {
    #[allow(clippy::too_many_arguments)]
    fn new(
        thread_mgr: ITfThreadMgr,
        client_id: u32,
        comp: ITfCompartment,
        english_mode: Rc<Cell<bool>>,
        updating_compartment: Rc<Cell<bool>>,
        lang_bar_sinks: Rc<RefCell<Vec<(u32, ITfLangBarItemSink)>>>,
        composition: Rc<RefCell<Option<ITfComposition>>>,
        is_composing: Rc<Cell<bool>>,
        in_prediction_mode: Rc<Cell<bool>>,
        pipe: Rc<RefCell<PipeClient>>,
        session_id: u64,
    ) -> Self {
        LIVE_OBJECTS.fetch_add(1, Ordering::AcqRel);
        Self {
            thread_mgr,
            client_id,
            comp,
            english_mode,
            updating_compartment,
            lang_bar_sinks,
            composition,
            is_composing,
            in_prediction_mode,
            pipe,
            session_id,
        }
    }
}

impl Drop for CompartmentSink {
    fn drop(&mut self) {
        LIVE_OBJECTS.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ITfCompartmentEventSink_Impl for CompartmentSink_Impl {
    fn OnChange(&self, _rguid: *const GUID) -> windows::core::Result<()> {
        catch_unwind(AssertUnwindSafe(|| {
            if self.updating_compartment.get() {
                return Ok(());
            }
            if let Ok(val) = unsafe { self.comp.GetValue() } {
                if let Ok(v) = i32::try_from(&val) {
                    let now_en = v == 0;
                    if now_en != self.english_mode.get() {
                        self.english_mode.set(now_en);
                        if now_en {
                            clear_active_composition(
                                &self.thread_mgr,
                                self.client_id,
                                &self.composition,
                                &self.is_composing,
                                &self.in_prediction_mode,
                                &self.pipe,
                                self.session_id,
                            );
                        }
                        let _ = self.pipe.borrow_mut().send(&ClientRequest::ShowModeHud {
                            session_id: self.session_id,
                            label: if now_en { "英".into() } else { "中".into() },
                        });
                        notify_lang_bar_sinks(&self.lang_bar_sinks);
                        trace_log(&format!(
                            "Compartment OPENCLOSE changed -> val={v} (english_mode={now_en})"
                        ));
                    }
                }
            }
            Ok(())
        }))
        .unwrap_or(Ok(()))
    }
}

/// Cleanly end any active `ITfComposition` and reset the daemon session when switching to English
/// via taskbar click or Windows CTF compartment toggle so preedit text is never orphaned!
fn clear_active_composition(
    tm: &ITfThreadMgr,
    client_id: u32,
    comp_slot: &Rc<RefCell<Option<ITfComposition>>>,
    is_composing: &Rc<Cell<bool>>,
    in_prediction_mode: &Rc<Cell<bool>>,
    pipe: &Rc<RefCell<PipeClient>>,
    session_id: u64,
) {
    let had_comp = is_composing.get() || comp_slot.borrow().is_some();
    is_composing.set(false);
    in_prediction_mode.set(false);
    if had_comp {
        if let Ok(dm) = unsafe { tm.GetFocus() } {
            if let Ok(ctx) = unsafe { dm.GetTop() } {
                let session: ITfEditSession = CommitAndPreeditSession::new(
                    ctx.clone(),
                    None,
                    String::new(),
                    0,
                    0,
                    None,
                    comp_slot.clone(),
                    pipe.clone(),
                    session_id,
                )
                .into();
                let _ = unsafe {
                    ctx.RequestEditSession(client_id, &session, TF_ES_ASYNCDONTCARE | TF_ES_READWRITE)
                };
            }
        }
    }
    let _ = pipe
        .borrow_mut()
        .send(&ClientRequest::ResetSession { session_id });
}

fn is_shift_vk(vk: u16) -> bool {
    matches!(vk, 0x10 | 0xA0 | 0xA1)
}

fn is_code_process(proc_name: &str) -> bool {
    let lower = proc_name.to_ascii_lowercase();
    let exe = lower.rsplit(['\\', '/']).next().unwrap_or(&lower);
    matches!(
        exe,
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

/// Pure, read-only decision matching `ime-core` + `pipe_server::map_win_key`.
#[allow(dead_code)]
fn should_eat_key(
    vk: u16,
    ch: Option<char>,
    modifiers: u8,
    win_down: bool,
    english_mode: bool,
    is_composing: bool,
    in_prediction_mode: bool,
    last_committed_cjk: bool,
) -> bool {
    should_eat_key_ctx(
        vk,
        ch,
        modifiers,
        win_down,
        english_mode,
        is_composing,
        in_prediction_mode,
        last_committed_cjk,
        false,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn should_eat_key_ctx(
    vk: u16,
    ch: Option<char>,
    modifiers: u8,
    win_down: bool,
    english_mode: bool,
    is_composing: bool,
    in_prediction_mode: bool,
    last_committed_cjk: bool,
    last_committed_ascii: bool,
    is_code_app: bool,
) -> bool {
    should_eat_key_full(
        vk,
        ch,
        modifiers,
        win_down,
        english_mode,
        is_composing,
        in_prediction_mode,
        last_committed_cjk,
        last_committed_ascii,
        is_code_app,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn should_eat_key_full(
    vk: u16,
    ch: Option<char>,
    modifiers: u8,
    win_down: bool,
    english_mode: bool,
    is_composing: bool,
    in_prediction_mode: bool,
    last_committed_cjk: bool,
    last_committed_ascii: bool,
    is_code_app: bool,
    smart_punctuation: bool,
) -> bool {
    let ctrl = (modifiers & 1) != 0;
    let shift = (modifiers & 2) != 0;
    let alt = (modifiers & 4) != 0;

    if win_down || alt {
        return false;
    }

    // Ctrl+Space ALWAYS toggles Chinese <-> English passthrough mode!
    if ctrl && !shift && vk == 0x20 {
        return true;
    }

    // English passthrough mode: IME stays selected, all keys pass straight through untouched!
    if english_mode {
        return false;
    }

    if ctrl {
        // Ctrl+. toggles Smart Chinese Punctuation live!
        if !shift && vk == 0xBE {
            return true;
        }
        // Ctrl+Shift+P toggles Proactive Chinese Auto-Prediction
        if shift && vk == 0x50 {
            return true;
        }
        // Ctrl+Delete bans top candidate while composing or predicting
        if vk == 0x2E && (is_composing || in_prediction_mode) {
            return true;
        }
        // Ctrl+Left / Ctrl+Right move editing cursor inside active preedit buffer!
        if !shift && is_composing && matches!(vk, 0x25 | 0x27) {
            return true;
        }
        return false;
    }

    if is_composing {
        return match vk {
            // Letters A..Z, Digits 0..9
            0x41..=0x5A | 0x30..=0x39 => true,
            // Space, Tab, Enter, Backspace, Escape
            0x20 | 0x09 | 0x0D | 0x08 | 0x1B => true,
            // Paging, navigation & mid-preedit editing: `-` (0xBD), `=` (0xBB),
            // PageUp (0x21), PageDown (0x22), End (0x23), Home (0x24),
            // Left (0x25), Up (0x26), Right (0x27), Down (0x28), Delete (0x2E)
            0xBD | 0xBB | 0x21..=0x28 | 0x2E => true,
            // Printable ASCII punctuation (auto-commits + appends punctuation)
            _ => ch.is_some_and(|c| !c.is_control()),
        };
    }

    if in_prediction_mode {
        return match vk {
            // Tab accepts highlighted prediction; Escape dismisses prediction
            0x09 | 0x1B => true,
            // Left/Right arrows move highlight across proactive predictions (unshifted)
            0x25 | 0x27 if !shift => true,
            // Digits 1..=9 (unshifted) accept prediction #1..#9
            0x31..=0x39 if !shift => true,
            // Letters start typing / filter predictions
            0x41..=0x5A => true,
            // Smart ZH punctuation right after Chinese commit (only when enabled!)
            _ => smart_punctuation && last_committed_cjk && ch.is_some_and(is_smart_punct),
        };
    }

    // Idle state: eat letters A..Z, smart punctuation after CJK/ZH-punct (when enabled!),
    // and opening/Chinese-specific marks (`"`, `'`, `(`, `<`, `[`, `\`, `^`, `$`) at line start outside code editors.
    if matches!(vk, 0x41..=0x5A) {
        return true;
    }
    if smart_punctuation && last_committed_cjk && ch.is_some_and(is_smart_punct) {
        return true;
    }
    if smart_punctuation && !is_code_app && !last_committed_ascii && ch.is_some_and(is_start_of_line_zh_punct) {
        return true;
    }
    false
}

fn is_smart_punct(c: char) -> bool {
    matches!(
        c,
        '.' | ',' | '?' | '!' | ':' | ';' | '(' | ')' | '\\' | '<' | '>' | '[' | ']' | '"' | '\'' | '^' | '_' | '$'
    )
}

fn is_start_of_line_zh_punct(c: char) -> bool {
    matches!(c, '"' | '\'' | '(' | '<' | '[' | '\\' | '^' | '$')
}

fn is_cjk_or_zh_punct(c: char) -> bool {
    is_cjk_char(c)
        || matches!(
            c,
            '。' | '，' | '？' | '！' | '：' | '；' | '（' | '）' | '【' | '】' | '《' | '》' | '、' | '“' | '”' | '‘' | '’' | '「' | '」' | '『' | '』' | '…' | '—' | '￥'
        )
}

fn is_cjk_char(c: char) -> bool {
    let cp = c as u32;
    matches!(
        cp,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x20000..=0x2A6DF
            | 0x2A700..=0x2B73F
            | 0x2B740..=0x2B81F
            | 0x2B820..=0x2CEAF
            | 0x2CEB0..=0x2EBEF
            | 0x30000..=0x3134F
            | 0x31350..=0x323AF
            | 0x323B0..=0x3347F
            | 0x3007
    )
}

/// Safely set the TSF selection to the collapsed end of `range` and release the COM ref
/// inside `ManuallyDrop` so we never leak an `ITfRange` per keystroke!
fn collapse_and_select_end(ctx: &ITfContext, ec: u32, range: &ITfRange) {
    let _ = unsafe { range.Collapse(ec, TF_ANCHOR_END) };
    let mut sel = [TF_SELECTION {
        range: ManuallyDrop::new(Some(range.clone())),
        style: Default::default(),
    }];
    let _ = unsafe { ctx.SetSelection(ec, &sel) };
    unsafe {
        ManuallyDrop::drop(&mut sel[0].range);
    }
}

/// Best-effort caret or focused-window screen anchor sent before Mode HUD toasts or on focus
/// so toasts appear near the active caret/window instead of falling back to `(160, 160)`.
fn send_fallback_caret_rect(pipe: &Rc<RefCell<PipeClient>>, session_id: u64) {
    let mut gui = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    let rect_opt = if unsafe { GetGUIThreadInfo(0, &mut gui) }.is_ok() {
        if !gui.hwndCaret.0.is_null() {
            let mut tl = POINT {
                x: gui.rcCaret.left,
                y: gui.rcCaret.top,
            };
            let mut br = POINT {
                x: gui.rcCaret.right,
                y: gui.rcCaret.bottom,
            };
            unsafe {
                if ClientToScreen(gui.hwndCaret, &mut tl).as_bool()
                    && ClientToScreen(gui.hwndCaret, &mut br).as_bool()
                    && (tl.x != 0 || tl.y != 0 || br.x != 0 || br.y != 0)
                {
                    Some((tl.x, br.y.max(tl.y), (br.x - tl.x).max(1), (br.y - tl.y).max(18)))
                } else {
                    None
                }
            }
        } else if !gui.hwndFocus.0.is_null() {
            let mut wr = RECT::default();
            if unsafe { GetWindowRect(gui.hwndFocus, &mut wr) }.is_ok()
                && wr.right > wr.left
                && wr.bottom > wr.top
            {
                let mut cur = POINT::default();
                if unsafe { GetCursorPos(&mut cur) }.is_ok()
                    && cur.x >= wr.left
                    && cur.x <= wr.right
                    && cur.y >= wr.top
                    && cur.y <= wr.bottom
                {
                    Some((cur.x, cur.y, 1, 20))
                } else {
                    Some((wr.left + 48, wr.top + 64, 1, 20))
                }
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    if let Some((x, y, width, height)) = rect_opt {
        let _ = pipe.borrow_mut().send(&ClientRequest::CaretRect {
            session_id,
            x,
            y,
            width,
            height,
        });
    }
}

/// Query screen-space caret rect inside an active edit session (works in async Chromium/VS Code/WebView2!),
/// with a `GetGUIThreadInfo` + `ClientToScreen` fallback for legacy controls.
fn query_caret_rect(ctx: &ITfContext, ec: u32, range: Option<&ITfRange>) -> Option<RECT> {
    if let (Ok(view), Some(r)) = (unsafe { ctx.GetActiveView() }, range) {
        let mut rc = RECT::default();
        let mut clipped = BOOL(0);
        if unsafe { view.GetTextExt(ec, r, &mut rc, &mut clipped) }.is_ok()
            && (rc.left != 0 || rc.top != 0 || rc.right != 0 || rc.bottom != 0)
        {
            return Some(rc);
        }
    }

    // Fallback: Win32 GUI thread caret coordinates
    let mut gui = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetGUIThreadInfo(0, &mut gui) }.is_ok() && !gui.hwndCaret.0.is_null() {
        let mut tl = POINT {
            x: gui.rcCaret.left,
            y: gui.rcCaret.top,
        };
        let mut br = POINT {
            x: gui.rcCaret.right,
            y: gui.rcCaret.bottom,
        };
        unsafe {
            if ClientToScreen(gui.hwndCaret, &mut tl).as_bool()
                && ClientToScreen(gui.hwndCaret, &mut br).as_bool()
            {
                return Some(RECT {
                    left: tl.x,
                    top: tl.y,
                    right: br.x,
                    bottom: br.y,
                });
            }
        }
    }
    None
}

/// Collapse selection to a specific UTF-16 offset inside `range` (or `TF_ANCHOR_END` when
/// `utf16_offset >= total_utf16`) without leaking any COM `ITfRange`.
fn select_preedit_caret(ctx: &ITfContext, ec: u32, range: &ITfRange, utf16_offset: usize, total_utf16: usize) {
    if let Ok(caret) = unsafe { range.Clone() } {
        if utf16_offset >= total_utf16 {
            collapse_and_select_end(ctx, ec, &caret);
        } else {
            let _ = unsafe { caret.Collapse(ec, TF_ANCHOR_START) };
            let mut shifted = 0i32;
            let _ = unsafe { caret.ShiftStart(ec, utf16_offset as i32, &mut shifted, std::ptr::null()) };
            let _ = unsafe { caret.Collapse(ec, TF_ANCHOR_START) };
            let mut sel = [TF_SELECTION {
                range: ManuallyDrop::new(Some(caret)),
                style: Default::default(),
            }];
            let _ = unsafe { ctx.SetSelection(ec, &sel) };
            unsafe {
                ManuallyDrop::drop(&mut sel[0].range);
            }
        }
    } else {
        collapse_and_select_end(ctx, ec, range);
    }
}

/// Apply our dotted-underline display attribute (`GUID_PROP_ATTRIBUTE`) onto an active preedit range.
fn apply_input_display_attr(ctx: &ITfContext, ec: u32, range: &ITfRange, attr_atom: u32) {
    if attr_atom == 0 {
        return;
    }
    if let Ok(prop) = unsafe { ctx.GetProperty(&GUID_PROP_ATTRIBUTE) } {
        let var = windows::core::VARIANT::from(attr_atom as i32);
        let _ = unsafe { prop.SetValue(ec, range, &var) };
    }
}

/// Read-write edit session to commit finalized text, update inline preedit composition with
/// dotted-underline display attributes, position the caret at `preedit_cursor_chars`, and sync
/// the live caret rect to `ime-daemon.exe`.
///
/// Re-entrancy safe: NEVER holds `self.comp_slot.borrow_mut()` across `EndComposition` or
/// `StartComposition` (which may synchronously re-enter `ITfCompositionSink::OnCompositionTerminated`).
#[implement(ITfEditSession)]
struct CommitAndPreeditSession {
    ctx: ITfContext,
    commit_text: Option<String>,
    preedit: String,
    preedit_cursor_chars: u32,
    input_attr_atom: u32,
    comp_sink: Option<ITfCompositionSink>,
    comp_slot: Rc<RefCell<Option<ITfComposition>>>,
    pipe: Rc<RefCell<PipeClient>>,
    session_id: u64,
}

impl CommitAndPreeditSession {
    #[allow(clippy::too_many_arguments)]
    fn new(
        ctx: ITfContext,
        commit_text: Option<String>,
        preedit: String,
        preedit_cursor_chars: u32,
        input_attr_atom: u32,
        comp_sink: Option<ITfCompositionSink>,
        comp_slot: Rc<RefCell<Option<ITfComposition>>>,
        pipe: Rc<RefCell<PipeClient>>,
        session_id: u64,
    ) -> Self {
        LIVE_OBJECTS.fetch_add(1, Ordering::AcqRel);
        Self {
            ctx,
            commit_text,
            preedit,
            preedit_cursor_chars,
            input_attr_atom,
            comp_sink,
            comp_slot,
            pipe,
            session_id,
        }
    }
}

impl Drop for CommitAndPreeditSession {
    fn drop(&mut self) {
        LIVE_OBJECTS.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ITfEditSession_Impl for CommitAndPreeditSession_Impl {
    fn DoEditSession(&self, ec: u32) -> windows::core::Result<()> {
        catch_unwind(AssertUnwindSafe(|| {
            let mut caret_range: Option<ITfRange> = None;

            // 1. Handle finalized commit (replaces any active composition, moves caret to end, and ends it)
            if let Some(ref commit) = self.commit_text {
                let wide: Vec<u16> = commit.encode_utf16().collect();
                let existing_comp = self.comp_slot.borrow_mut().take();
                if let Some(comp) = existing_comp {
                    if let Ok(range) = unsafe { comp.GetRange() } {
                        if let Ok(prop) = unsafe { self.ctx.GetProperty(&GUID_PROP_ATTRIBUTE) } {
                            let _ = unsafe { prop.Clear(ec, &range) };
                        }
                        let _ = unsafe { range.SetText(ec, 0, &wide) };
                        collapse_and_select_end(&self.ctx, ec, &range);
                        caret_range = Some(range);
                    }
                    // Safe: `comp_slot` borrow is already dropped before calling EndComposition!
                    let _ = unsafe { comp.EndComposition(ec) };
                } else if let Ok(insert) = self.ctx.cast::<ITfInsertAtSelection>() {
                    if let Ok(range) = unsafe {
                        insert.InsertTextAtSelection(ec, INSERT_TEXT_AT_SELECTION_FLAGS(0), &wide)
                    } {
                        collapse_and_select_end(&self.ctx, ec, &range);
                        caret_range = Some(range);
                    }
                }
            }

            // 2. Update or clear inline preedit composition
            if self.preedit.is_empty() {
                let existing_comp = self.comp_slot.borrow_mut().take();
                if let Some(comp) = existing_comp {
                    if let Ok(range) = unsafe { comp.GetRange() } {
                        if let Ok(prop) = unsafe { self.ctx.GetProperty(&GUID_PROP_ATTRIBUTE) } {
                            let _ = unsafe { prop.Clear(ec, &range) };
                        }
                        let _ = unsafe { range.SetText(ec, 0, &[]) };
                        collapse_and_select_end(&self.ctx, ec, &range);
                        caret_range = Some(range);
                    }
                    let _ = unsafe { comp.EndComposition(ec) };
                }
            } else {
                let wide: Vec<u16> = self.preedit.encode_utf16().collect();
                let utf16_cursor: usize = self
                    .preedit
                    .chars()
                    .take(self.preedit_cursor_chars as usize)
                    .map(|c| c.len_utf16())
                    .sum();
                let existing_comp = self.comp_slot.borrow().clone();
                if let Some(comp) = existing_comp {
                    if let Ok(range) = unsafe { comp.GetRange() } {
                        let _ = unsafe { range.SetText(ec, 0, &wide) };
                        apply_input_display_attr(&self.ctx, ec, &range, self.input_attr_atom);
                        select_preedit_caret(&self.ctx, ec, &range, utf16_cursor, wide.len());
                        caret_range = Some(range);
                    }
                } else if let (Ok(insert), Ok(ctx_comp)) = (
                    self.ctx.cast::<ITfInsertAtSelection>(),
                    self.ctx.cast::<ITfContextComposition>(),
                ) {
                    if let Ok(range) =
                        unsafe { insert.InsertTextAtSelection(ec, TF_IAS_QUERYONLY, &[]) }
                    {
                        // Safe: `comp_slot` is NOT borrowed across `StartComposition`!
                        if let Ok(comp) =
                            unsafe { ctx_comp.StartComposition(ec, &range, self.comp_sink.as_ref()) }
                        {
                            if let Ok(crange) = unsafe { comp.GetRange() } {
                                let _ = unsafe { crange.SetText(ec, 0, &wide) };
                                apply_input_display_attr(&self.ctx, ec, &crange, self.input_attr_atom);
                                select_preedit_caret(&self.ctx, ec, &crange, utf16_cursor, wide.len());
                                caret_range = Some(crange);
                            }
                            *self.comp_slot.borrow_mut() = Some(comp);
                        }
                    }
                }
            }

            // 3. Query caret screen bounding box directly inside this edit session and send to daemon!
            if let Some(rc) = query_caret_rect(&self.ctx, ec, caret_range.as_ref()) {
                let _ = self.pipe.borrow_mut().send(&ClientRequest::CaretRect {
                    session_id: self.session_id,
                    x: rc.left,
                    y: rc.bottom.max(rc.top),
                    width: (rc.right - rc.left).max(1),
                    height: (rc.bottom - rc.top).max(16),
                });
            }

            Ok(())
        }))
        .unwrap_or(Ok(()))
    }
}

/// Read-only edit session that inspects up to 48 UTF-16 code units immediately before the
/// active selection and forwards them to `ime-daemon` for live neural context & punctuation state.
#[implement(ITfEditSession)]
struct ReadSurroundingTextSession {
    ctx: ITfContext,
    pipe: Rc<RefCell<PipeClient>>,
    session_id: u64,
    last_committed_cjk: Rc<Cell<bool>>,
    last_committed_ascii: Rc<Cell<bool>>,
}

impl ReadSurroundingTextSession {
    fn new(
        ctx: ITfContext,
        pipe: Rc<RefCell<PipeClient>>,
        session_id: u64,
        last_committed_cjk: Rc<Cell<bool>>,
        last_committed_ascii: Rc<Cell<bool>>,
    ) -> Self {
        LIVE_OBJECTS.fetch_add(1, Ordering::AcqRel);
        Self {
            ctx,
            pipe,
            session_id,
            last_committed_cjk,
            last_committed_ascii,
        }
    }
}

impl Drop for ReadSurroundingTextSession {
    fn drop(&mut self) {
        LIVE_OBJECTS.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ITfEditSession_Impl for ReadSurroundingTextSession_Impl {
    fn DoEditSession(&self, ec: u32) -> windows::core::Result<()> {
        catch_unwind(AssertUnwindSafe(|| {
            let mut sel = [TF_SELECTION::default()];
            let mut fetched = 0u32;
            if unsafe {
                self.ctx
                    .GetSelection(ec, TF_DEFAULT_SELECTION, &mut sel, &mut fetched)
            }
            .is_err()
                || fetched == 0
            {
                return Ok(());
            }
            let range_opt = unsafe { ManuallyDrop::take(&mut sel[0].range) };
            let Some(range) = range_opt else {
                return Ok(());
            };
            let Ok(before) = (unsafe { range.Clone() }) else {
                return Ok(());
            };
            if unsafe { before.Collapse(ec, TF_ANCHOR_START) }.is_err() {
                return Ok(());
            }
            let mut shifted = 0i32;
            let shift_ok =
                unsafe { before.ShiftStart(ec, -48, &mut shifted, std::ptr::null()) }.is_ok();
            if !shift_ok || shifted == 0 {
                // Start of document: explicitly reset punctuation flags & daemon left_context!
                self.last_committed_cjk.set(false);
                self.last_committed_ascii.set(false);
                let _ = self.pipe.borrow_mut().send(&ClientRequest::SurroundingText {
                    session_id: self.session_id,
                    text_before_caret: String::new(),
                });
                return Ok(());
            }
            let mut buf = [0u16; 64];
            let mut len = 0u32;
            if unsafe { before.GetText(ec, 0, &mut buf, &mut len) }.is_ok() {
                let text = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
                let line = text
                    .rsplit(['\n', '\r'])
                    .next()
                    .unwrap_or("")
                    .trim_end_matches([' ', '\t']);
                if let Some(last_ch) = line.chars().last() {
                    self.last_committed_cjk.set(is_cjk_or_zh_punct(last_ch));
                    self.last_committed_ascii.set(last_ch.is_ascii_alphanumeric());
                } else {
                    self.last_committed_cjk.set(false);
                    self.last_committed_ascii.set(false);
                }
                let _ = self.pipe.borrow_mut().send(&ClientRequest::SurroundingText {
                    session_id: self.session_id,
                    text_before_caret: text,
                });
            }
            Ok(())
        }))
        .unwrap_or(Ok(()))
    }
}

struct ClickCallbackState {
    thread_mgr: ITfThreadMgr,
    client_id: u32,
    composition: Rc<RefCell<Option<ITfComposition>>>,
    comp_sink: Option<ITfCompositionSink>,
    input_attr_atom: u32,
    pipe: Rc<RefCell<PipeClient>>,
    session_id: u64,
    english_mode: Rc<Cell<bool>>,
    smart_punctuation: Rc<Cell<bool>>,
    is_password_field: Rc<Cell<bool>>,
    is_composing: Rc<Cell<bool>>,
    in_prediction_mode: Rc<Cell<bool>>,
    last_committed_cjk: Rc<Cell<bool>>,
    last_committed_ascii: Rc<Cell<bool>>,
}

fn create_click_callback_window(state: ClickCallbackState) -> Option<HWND> {
    let raw_mod = DLL_HMODULE.load(Ordering::Relaxed);
    let hinst = HMODULE(raw_mod as *mut _);
    let class_name = w!("YeluTsfClickCallbackClass");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(click_callback_wnd_proc),
        hInstance: hinst.into(),
        lpszClassName: class_name,
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassExW(&wc);
    }

    let state_ptr = Box::into_raw(Box::new(state));
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            class_name,
            w!(""),
            Default::default(),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            None,
            hinst,
            Some(state_ptr as *const c_void),
        )
    };
    match hwnd {
        Ok(h) if !h.is_invalid() => {
            // Explicitly allow Medium-integrity `ime-daemon.exe` to post `WM_YELU_SELECT_CANDIDATE`
            // into this window even when the host app runs elevated (Admin Terminal / VS Code)!
            unsafe {
                let _ = ChangeWindowMessageFilterEx(h, WM_YELU_SELECT_CANDIDATE, MSGFLT_ALLOW, None);
            }
            Some(h)
        }
        _ => {
            unsafe {
                let _ = Box::from_raw(state_ptr);
            }
            None
        }
    }
}

unsafe extern "system" fn click_callback_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_unwind(|| match msg {
        WM_CREATE => {
            let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize as _);
            }
            LRESULT(0)
        }
        WM_YELU_SELECT_CANDIDATE => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as usize
                as *const ClickCallbackState;
            if !ptr.is_null() {
                let st = unsafe { &*ptr };
                if !st.english_mode.get() && !st.is_password_field.get() {
                    let index = (wparam.0 & 0xFF) as u8;
                    if let Some(DaemonResponse::Action {
                        consumed: true,
                        commit_text,
                        preedit,
                        preedit_cursor_chars,
                        inline_text,
                        prediction_mode,
                        smart_punctuation,
                        ..
                    }) = st.pipe.borrow_mut().send(&ClientRequest::SelectCandidate {
                        session_id: st.session_id,
                        index,
                    }) {
                        st.is_composing.set(!preedit.is_empty());
                        st.in_prediction_mode.set(prediction_mode);
                        st.smart_punctuation.set(smart_punctuation);
                        if let Some(ref committed) = commit_text {
                            if let Some(last_ch) = committed.chars().last() {
                                st.last_committed_cjk.set(is_cjk_or_zh_punct(last_ch));
                                st.last_committed_ascii.set(last_ch.is_ascii_alphanumeric());
                            }
                        }
                        if let Ok(dm) = unsafe { st.thread_mgr.GetFocus() } {
                            if let Ok(ctx) = unsafe { dm.GetTop() } {
                                let (display_preedit, display_cursor) = match inline_text {
                                    Some(it) if !it.is_empty() => {
                                        let len = it.chars().count() as u32;
                                        (it, len)
                                    }
                                    _ => (preedit, preedit_cursor_chars),
                                };
                                if commit_text.is_some()
                                    || !display_preedit.is_empty()
                                    || st.composition.borrow().is_some()
                                {
                                    let session: ITfEditSession = CommitAndPreeditSession::new(
                                        ctx.clone(),
                                        commit_text,
                                        display_preedit,
                                        display_cursor,
                                        st.input_attr_atom,
                                        st.comp_sink.clone(),
                                        st.composition.clone(),
                                        st.pipe.clone(),
                                        st.session_id,
                                    )
                                    .into();
                                    let _ = unsafe {
                                        ctx.RequestEditSession(
                                            st.client_id,
                                            &session,
                                            TF_ES_ASYNCDONTCARE | TF_ES_READWRITE,
                                        )
                                    };
                                }
                            }
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            let ptr = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) } as usize
                as *mut ClickCallbackState;
            if !ptr.is_null() {
                unsafe {
                    let _ = Box::from_raw(ptr);
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    })
    .unwrap_or(LRESULT(0))
}

fn current_modifiers() -> (u8, bool) {
    let mut m = 0u8;
    let mut win_down = false;
    unsafe {
        if (GetKeyState(0x11) as u16 & 0x8000) != 0 {
            m |= 1; // Ctrl
        }
        if (GetKeyState(0x10) as u16 & 0x8000) != 0 {
            m |= 2; // Shift
        }
        if (GetKeyState(0x12) as u16 & 0x8000) != 0 {
            m |= 4; // Alt
        }
        if (GetKeyState(0x5B) as u16 & 0x8000) != 0 || (GetKeyState(0x5C) as u16 & 0x8000) != 0 {
            win_down = true;
        }
    }
    (m, win_down)
}

fn vk_to_char(vk: u16, lparam: LPARAM) -> Option<char> {
    let mut state = [0u8; 256];
    let mut buf = [0u16; 4];
    let scan = ((lparam.0 >> 16) & 0xFF) as u32;
    let count = unsafe {
        if GetKeyboardState(&mut state).is_err() {
            return fallback_ascii_letter(vk);
        }
        // Flag 4 = do not alter dead-key keyboard state (Win10 1607+)
        ToUnicode(vk as u32, scan, Some(&state), &mut buf, 4)
    };
    if count == 1 {
        char::from_u32(buf[0] as u32)
    } else {
        fallback_ascii_letter(vk)
    }
}

fn fallback_ascii_letter(vk: u16) -> Option<char> {
    if (0x41..=0x5A).contains(&vk) {
        let shift = unsafe { (GetKeyState(0x10) as u16 & 0x8000) != 0 };
        let caps = unsafe { (GetKeyState(0x14) as u16 & 0x0001) != 0 };
        let upper = shift ^ caps;
        let base = if upper { b'A' } else { b'a' };
        Some((base + (vk as u8 - 0x41)) as char)
    } else {
        None
    }
}

fn current_process_exe_name() -> String {
    let mut buf = [0u16; 512];
    let len = unsafe { GetModuleFileNameW(None, &mut buf) } as usize;
    if len == 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len])
}

/// Returns `true` if the active TSF context or focused Win32 Edit/RichEdit control is a
/// password field or has IME/keyboard input disabled by the host app (e.g., Chromium/UWP
/// `<input type="password">` sets `GUID_COMPARTMENT_KEYBOARD_DISABLED` or `EMPTYCONTEXT`,
/// and classic Win32 Edit/RichEdit password boxes set `ES_PASSWORD` / `EM_GETPASSWORDCHAR`).
fn is_password_or_disabled_context(
    pic: Option<&ITfContext>,
    doc_mgr: Option<&ITfDocumentMgr>,
    tm: Option<&ITfThreadMgr>,
) -> bool {
    let owned_ctx: Option<ITfContext> = if pic.is_some() {
        None
    } else if let Some(dm) = doc_mgr {
        unsafe { dm.GetTop() }.ok()
    } else if let Some(t) = tm {
        unsafe { t.GetFocus() }
            .ok()
            .and_then(|dm| unsafe { dm.GetTop() }.ok())
    } else {
        None
    };
    let ctx_ref = pic.or(owned_ctx.as_ref());

    if let Some(ctx) = ctx_ref {
        // Also respect read-only TSF contexts (`TS_SD_READONLY`).
        if let Ok(status) = unsafe { ctx.GetStatus() } {
            if (status.dwDynamicFlags & TS_SD_READONLY) != 0 {
                return true;
            }
        }
        if let Ok(cm) = ctx.cast::<ITfCompartmentMgr>() {
            for guid in [
                &GUID_COMPARTMENT_KEYBOARD_DISABLED,
                &GUID_COMPARTMENT_EMPTYCONTEXT,
            ] {
                if let Ok(comp) = unsafe { cm.GetCompartment(guid) } {
                    if let Ok(val) = unsafe { comp.GetValue() } {
                        if i32::try_from(&val).is_ok_and(|v| v != 0) {
                            return true;
                        }
                    }
                }
            }
        }
    }

    // Fallback for classic Win32 Edit / RichEdit password fields
    let mut gui = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetGUIThreadInfo(0, &mut gui) }.is_ok() && !gui.hwndFocus.0.is_null() {
        let mut cls_buf = [0u16; 64];
        let len = unsafe { GetClassNameW(gui.hwndFocus, &mut cls_buf) } as usize;
        if len > 0 {
            let cls = String::from_utf16_lossy(&cls_buf[..len]);
            if is_win32_edit_class(&cls) {
                let style = unsafe { GetWindowLongW(gui.hwndFocus, GWL_STYLE) };
                if (style & ES_PASSWORD) != 0 {
                    return true;
                }
                let pw_char = unsafe {
                    SendMessageW(gui.hwndFocus, EM_GETPASSWORDCHAR, WPARAM(0), LPARAM(0))
                };
                if pw_char.0 != 0 {
                    return true;
                }
            }
        }
    }

    false
}

fn is_win32_edit_class(class_name: &str) -> bool {
    class_name.eq_ignore_ascii_case("Edit")
        || class_name.to_ascii_lowercase().contains("richedit")
}

/// Opt-in diagnostic trace writer (`%LOCALAPPDATA%\Yelu\tsf_trace.log`).
/// Disabled by default in production so typed text is NEVER logged to disk and zero
/// filesystem I/O occurs on the keystroke path. Set `YELU_TSF_TRACE=1` to enable.
fn trace_log(msg: &str) {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    let enabled = *ENABLED.get_or_init(|| {
        std::env::var("YELU_TSF_TRACE")
            .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    });
    if !enabled {
        return;
    }
    use std::io::Write;
    let Ok(local) = std::env::var("LOCALAPPDATA") else {
        return;
    };
    let dir = std::path::PathBuf::from(local).join("Yelu");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("tsf_trace.log");
    // Cap log file size at 512 KB so it never grows unbounded
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 512 * 1024 {
            let _ = std::fs::remove_file(&path);
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let pid = unsafe { GetCurrentProcessId() };
        let exe = current_process_exe_name();
        let short_exe = exe.rsplit('\\').next().unwrap_or(&exe);
        let _ = writeln!(f, "[pid={pid} {short_exe}] {msg}");
    }
}

/// Returns `true` when Windows 11's taskbar uses the Light theme (`SystemUsesLightTheme == 1`).
fn is_system_taskbar_light() -> bool {
    let mut val = 0u32;
    let mut cb = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut val as *mut u32 as *mut c_void),
            Some(&mut cb),
        )
    };
    status.is_ok() && val != 0
}

/// Render a crisp, HiDPI, 32-bit premultiplied-alpha transparent `HICON` displaying `中` or `英`
/// for the Windows 11 Taskbar Input Indicator (`GUID_LBI_INPUTMODE`) right beside `简体`.
///
/// Per `ITfLangBarItemButton::GetIcon` contract, the caller owns and destroys the returned `HICON`.
fn render_mode_hicon(english_mode: bool) -> windows::core::Result<HICON> {
    let sz = unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(32, 64);
    let light_taskbar = is_system_taskbar_light();

    unsafe {
        let hdc = CreateCompatibleDC(None);
        if hdc.is_invalid() {
            return Err(E_FAIL.into());
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: sz,
                biHeight: -sz, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut c_void = std::ptr::null_mut();
        let hbm_color = match CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(b) if !b.is_invalid() && !bits.is_null() => b,
            _ => {
                let _ = DeleteDC(hdc);
                return Err(E_FAIL.into());
            }
        };

        let pixel_count = (sz as usize) * (sz as usize);
        let pixels = std::slice::from_raw_parts_mut(bits as *mut u32, pixel_count);
        pixels.fill(0);

        let old_bmp = SelectObject(hdc, hbm_color);

        // Render white grayscale-AA text onto black background so pixel luminance IS our exact alpha mask!
        let font_height = -((sz * 82) / 100);
        let hfont = CreateFontW(
            font_height,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_TT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            ANTIALIASED_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            w!("Microsoft YaHei UI"),
        );
        let old_font = if !hfont.is_invalid() {
            Some(SelectObject(hdc, hfont))
        } else {
            None
        };

        let _ = SetBkMode(hdc, TRANSPARENT);
        let _ = SetTextColor(hdc, COLORREF(0x00FF_FFFF));
        let mut glyph: Vec<u16> = if english_mode { "英" } else { "中" }
            .encode_utf16()
            .collect();
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: sz,
            bottom: sz,
        };
        let _ = DrawTextW(
            hdc,
            &mut glyph,
            &mut rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOCLIP,
        );

        // Convert grayscale luminance -> crisp premultiplied 32-bit BGRA matching taskbar theme.
        let ink: u32 = if light_taskbar { 0x1A } else { 0xFF };
        for px in pixels.iter_mut() {
            let b = *px & 0xFF;
            let g = (*px >> 8) & 0xFF;
            let r = (*px >> 16) & 0xFF;
            let lum = r.max(g).max(b);
            if lum == 0 {
                *px = 0;
            } else {
                // Slight gamma boost matches Windows 11's DirectWrite `简体` stroke crispness.
                let a = (((lum as f32 / 255.0).powf(0.80) * 255.0).round() as u32).min(255);
                let c = (ink * a + 127) / 255;
                *px = (a << 24) | (c << 16) | (c << 8) | c;
            }
        }

        if let Some(prev_f) = old_font {
            let _ = SelectObject(hdc, prev_f);
        }
        if !hfont.is_invalid() {
            let _ = DeleteObject(hfont);
        }
        let _ = SelectObject(hdc, old_bmp);

        // 1bpp all-zero mask bitmap (Windows uses the 32-bit alpha channel in `hbm_color`).
        let hbm_mask = CreateBitmap(sz, sz, 1, 1, None);
        let ii = ICONINFO {
            fIcon: BOOL(1),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let hicon = CreateIconIndirect(&ii);

        if !hbm_mask.is_invalid() {
            let _ = DeleteObject(hbm_mask);
        }
        let _ = DeleteObject(hbm_color);
        let _ = DeleteDC(hdc);

        hicon
    }
}

/// Windows 11 Language Bar Input Mode Button (`GUID_LBI_INPUTMODE`) so the taskbar
/// displays live Chinese (`中`) or English passthrough (`英`) icon right next to `简体`.
#[implement(ITfLangBarItemButton, ITfSource)]
struct LingTypeLangBarButton {
    thread_mgr: ITfThreadMgr,
    english_mode: Rc<Cell<bool>>,
    smart_punctuation: Rc<Cell<bool>>,
    updating_compartment: Rc<Cell<bool>>,
    sinks: Rc<RefCell<Vec<(u32, ITfLangBarItemSink)>>>,
    composition: Rc<RefCell<Option<ITfComposition>>>,
    is_composing: Rc<Cell<bool>>,
    in_prediction_mode: Rc<Cell<bool>>,
    next_cookie: Cell<u32>,
    openclose_comp: Option<ITfCompartment>,
    conv_comp: Option<ITfCompartment>,
    client_id: u32,
    pipe: Rc<RefCell<PipeClient>>,
    // Split u64 into (lo, hi) so `align_of::<LingTypeLangBarButton>() == align_of::<usize>()` on i686!
    session_id_lo: u32,
    session_id_hi: u32,
}

impl LingTypeLangBarButton {
    #[inline]
    fn session_id(&self) -> u64 {
        ((self.session_id_hi as u64) << 32) | (self.session_id_lo as u64)
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        thread_mgr: ITfThreadMgr,
        english_mode: Rc<Cell<bool>>,
        smart_punctuation: Rc<Cell<bool>>,
        updating_compartment: Rc<Cell<bool>>,
        sinks: Rc<RefCell<Vec<(u32, ITfLangBarItemSink)>>>,
        composition: Rc<RefCell<Option<ITfComposition>>>,
        is_composing: Rc<Cell<bool>>,
        in_prediction_mode: Rc<Cell<bool>>,
        openclose_comp: Option<ITfCompartment>,
        conv_comp: Option<ITfCompartment>,
        client_id: u32,
        pipe: Rc<RefCell<PipeClient>>,
        session_id: u64,
    ) -> Self {
        LIVE_OBJECTS.fetch_add(1, Ordering::AcqRel);
        Self {
            thread_mgr,
            english_mode,
            smart_punctuation,
            updating_compartment,
            sinks,
            composition,
            is_composing,
            in_prediction_mode,
            next_cookie: Cell::new(1),
            openclose_comp,
            conv_comp,
            client_id,
            pipe,
            session_id_lo: session_id as u32,
            session_id_hi: (session_id >> 32) as u32,
        }
    }
}

impl Drop for LingTypeLangBarButton {
    fn drop(&mut self) {
        LIVE_OBJECTS.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ITfLangBarItem_Impl for LingTypeLangBarButton_Impl {
    fn GetInfo(&self, pinfo: *mut TF_LANGBARITEMINFO) -> windows::core::Result<()> {
        if pinfo.is_null() {
            return Err(E_FAIL.into());
        }
        let mut info = TF_LANGBARITEMINFO {
            clsidService: CLSID_LINGTYPE_TIP,
            guidItem: GUID_LBI_INPUTMODE,
            dwStyle: TF_LBI_STYLE_BTN_BUTTON | TF_LBI_STYLE_SHOWNINTRAY,
            ulSort: 0,
            szDescription: [0u16; 32],
        };
        for (dst, ch) in info.szDescription.iter_mut().zip("夜录 (Yelu)".encode_utf16()) {
            *dst = ch;
        }
        unsafe {
            *pinfo = info;
        }
        Ok(())
    }

    fn GetStatus(&self) -> windows::core::Result<u32> {
        Ok(0)
    }

    fn Show(&self, _fshow: BOOL) -> windows::core::Result<()> {
        notify_lang_bar_sinks(&self.sinks);
        Ok(())
    }

    fn GetTooltipString(&self) -> windows::core::Result<windows::core::BSTR> {
        let punct = if self.smart_punctuation.get() { "。" } else { "." };
        let tip = if self.english_mode.get() {
            format!("夜录 (Yelu) · 英文模式 · 标点 {punct} (左键/Ctrl+Space 切换 · 右键打开菜单)")
        } else {
            format!("夜录 (Yelu) · 中文模式 · 标点 {punct} (左键/Ctrl+Space 切换 · 右键打开菜单)")
        };
        Ok(windows::core::BSTR::from(tip))
    }
}

impl ITfLangBarItemButton_Impl for LingTypeLangBarButton_Impl {
    fn OnClick(
        &self,
        click: TfLBIClick,
        pt: &POINT,
        prcarea: *const RECT,
    ) -> windows::core::Result<()> {
        trace_log(&format!(
            "LangBar OnClick click={} pt=({}, {})",
            click.0, pt.x, pt.y
        ));
        if click == TF_LBI_CLK_RIGHT {
            // Prefer exact current physical cursor position on screen (Windows 11's taskbar
            // LangBar button can pass `(0, 0)` or stale/scaled coordinates in `pt`).
            let mut cur = POINT::default();
            let (x, y) = if unsafe { GetCursorPos(&mut cur) }.is_ok() {
                (cur.x, cur.y)
            } else if pt.x != 0 || pt.y != 0 {
                (pt.x, pt.y)
            } else if !prcarea.is_null() {
                let r = unsafe { *prcarea };
                (r.left, r.top)
            } else {
                (0, 0)
            };
            // Grant foreground activation rights to `ime-daemon.exe` so its TrackPopupMenuEx
            // can take focus cleanly and dismiss when clicking outside!
            unsafe {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
            }
            let sent = self.pipe.borrow_mut().send(&ClientRequest::ShowMenu { x, y });
            trace_log(&format!(
                "Taskbar button right-clicked at ({x}, {y}) -> ShowMenu resp={}",
                sent.is_some()
            ));
            return Ok(());
        }

        let now_english = !self.english_mode.get();
        self.english_mode.set(now_english);
        if now_english {
            clear_active_composition(
                &self.thread_mgr,
                self.client_id,
                &self.composition,
                &self.is_composing,
                &self.in_prediction_mode,
                &self.pipe,
                self.session_id(),
            );
        }
        let _ = self.pipe.borrow_mut().send(&ClientRequest::ShowModeHud {
            session_id: self.session_id(),
            label: if now_english { "英".into() } else { "中".into() },
        });
        self.updating_compartment.set(true);
        if let Some(ref open_comp) = self.openclose_comp {
            let var = windows::core::VARIANT::from(i32::from(!now_english));
            let _ = unsafe { open_comp.SetValue(self.client_id, &var) };
        }
        if let Some(ref conv) = self.conv_comp {
            let mode = if now_english {
                TF_CONVERSIONMODE_ALPHANUMERIC as i32
            } else {
                TF_CONVERSIONMODE_NATIVE as i32
            };
            let var = windows::core::VARIANT::from(mode);
            let _ = unsafe { conv.SetValue(self.client_id, &var) };
        }
        self.updating_compartment.set(false);
        notify_lang_bar_sinks(&self.sinks);
        trace_log(&format!(
            "Taskbar button left-clicked -> english_mode={now_english} ({}, sinks={})",
            if now_english { "英" } else { "中" },
            self.sinks.borrow().len()
        ));
        Ok(())
    }

    fn InitMenu(&self, _pmenu: Option<&ITfMenu>) -> windows::core::Result<()> {
        trace_log("LangBar InitMenu called");
        Ok(())
    }

    fn OnMenuSelect(&self, wid: u32) -> windows::core::Result<()> {
        trace_log(&format!("LangBar OnMenuSelect wid={wid}"));
        Ok(())
    }

    fn GetIcon(&self) -> windows::core::Result<HICON> {
        render_mode_hicon(self.english_mode.get())
    }

    fn GetText(&self) -> windows::core::Result<windows::core::BSTR> {
        Ok(windows::core::BSTR::from(if self.english_mode.get() {
            "英"
        } else {
            "中"
        }))
    }
}

impl ITfSource_Impl for LingTypeLangBarButton_Impl {
    fn AdviseSink(
        &self,
        riid: *const GUID,
        punk: Option<&IUnknown>,
    ) -> windows::core::Result<u32> {
        if riid.is_null() {
            return Err(E_FAIL.into());
        }
        if unsafe { *riid } != ITfLangBarItemSink::IID {
            return Err(CONNECT_E_CANNOTCONNECT.into());
        }
        let Some(u) = punk else {
            return Err(E_FAIL.into());
        };
        let s: ITfLangBarItemSink = u.cast()?;
        let cookie = self.next_cookie.get();
        self.next_cookie.set(cookie.wrapping_add(1).max(1));
        self.sinks.borrow_mut().push((cookie, s));
        trace_log(&format!(
            "LangBar AdviseSink -> cookie={cookie} (total={})",
            self.sinks.borrow().len()
        ));
        Ok(cookie)
    }

    fn UnadviseSink(&self, dwcookie: u32) -> windows::core::Result<()> {
        let mut list = self.sinks.borrow_mut();
        let before = list.len();
        list.retain(|(c, _)| *c != dwcookie);
        if list.len() == before {
            return Err(CONNECT_E_NOCONNECTION.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_eat_key_safety_rules() {
        // Idle (Chinese mode): eat letters, never eat Space/Enter/Backspace/Ctrl+C/Alt+F4/Win+Space
        assert!(should_eat_key(0x41, Some('a'), 0, false, false, false, false, false));
        assert!(!should_eat_key(0x20, Some(' '), 0, false, false, false, false, false));
        assert!(!should_eat_key(0x0D, None, 0, false, false, false, false, false));
        assert!(!should_eat_key(0x08, None, 0, false, false, false, false, false));
        assert!(!should_eat_key(0x43, Some('c'), 1, false, false, false, false, false)); // Ctrl+C
        assert!(!should_eat_key(0x73, None, 4, false, false, false, false, false)); // Alt+F4
        assert!(!should_eat_key(0x20, Some(' '), 0, true, false, false, false, false)); // Win+Space

        // Ctrl+Space ALWAYS eaten (in both Chinese & English passthrough modes)
        assert!(should_eat_key(0x20, Some(' '), 1, false, false, false, false, false));
        assert!(should_eat_key(0x20, Some(' '), 1, false, true, false, false, false));

        // English passthrough mode: ALL keys except Ctrl+Space pass straight through!
        assert!(!should_eat_key(0x41, Some('a'), 0, false, true, false, false, false));
        assert!(!should_eat_key(0xBE, Some('.'), 0, false, true, false, false, true));
        assert!(!should_eat_key(0x09, None, 0, false, true, false, true, true));

        // Idle smart punctuation: ONLY eat after CJK commit, never after English
        assert!(should_eat_key(0xBE, Some('.'), 0, false, false, false, false, true));
        assert!(!should_eat_key(0xBE, Some('.'), 0, false, false, false, false, false));

        // Composing: eat Space, Enter, Backspace, Escape, digits, paging `-`/`=`
        assert!(should_eat_key(0x20, Some(' '), 0, false, false, true, false, false));
        assert!(should_eat_key(0x0D, None, 0, false, false, true, false, false));
        assert!(should_eat_key(0x08, None, 0, false, false, true, false, false));
        assert!(should_eat_key(0x31, Some('1'), 0, false, false, true, false, false));
        assert!(should_eat_key(0xBB, Some('='), 0, false, false, true, false, false));
        // Still never eat Ctrl+C or Win+Space while composing
        assert!(!should_eat_key(0x43, Some('c'), 1, false, false, true, false, false));
        assert!(!should_eat_key(0x20, Some(' '), 0, true, false, true, false, false));

        // Proactive prediction mode: eat Tab, Escape, digits 1..5, letters; NEVER eat Space/Enter/Backspace!
        assert!(should_eat_key(0x09, None, 0, false, false, false, true, true));
        assert!(should_eat_key(0x1B, None, 0, false, false, false, true, true));
        assert!(should_eat_key(0x31, Some('1'), 0, false, false, false, true, true));
        assert!(!should_eat_key(0x20, Some(' '), 0, false, false, false, true, true));
        assert!(!should_eat_key(0x0D, None, 0, false, false, false, true, true));
        assert!(!should_eat_key(0x08, None, 0, false, false, false, true, true));

        // Hotkeys: Ctrl+Shift+P always eaten in Chinese mode; Ctrl+Del eaten only when composing/predicting
        assert!(should_eat_key(0x50, Some('P'), 3, false, false, false, false, false));
        assert!(should_eat_key(0x2E, None, 1, false, false, true, false, false));
        assert!(!should_eat_key(0x2E, None, 1, false, false, false, false, false));

        // Extended Chinese punctuation after CJK/ZH-punct vs start-of-line in Chat vs Code
        assert!(should_eat_key_ctx(0xDC, Some('\\'), 0, false, false, false, false, true, false, false));
        assert!(should_eat_key_ctx(0xBC, Some('<'), 2, false, false, false, false, false, false, false));
        assert!(!should_eat_key_ctx(0xBC, Some('<'), 2, false, false, false, false, false, false, true));
        assert!(!should_eat_key_ctx(0xDE, Some('"'), 2, false, false, false, false, false, true, false));
        assert!(is_cjk_or_zh_punct('》'));
        assert!(is_cjk_or_zh_punct('”'));
        assert!(is_win32_edit_class("Edit"));
        assert!(is_win32_edit_class("RICHEDIT50W"));
        assert!(!is_win32_edit_class("Chrome_WidgetWin_1"));
    }

    #[test]
    fn com_structs_match_pointer_alignment_for_wow64_safety() {
        assert_eq!(std::mem::align_of::<LingTypeTip>(), std::mem::align_of::<usize>());
        assert_eq!(
            std::mem::align_of::<LingTypeLangBarButton>(),
            std::mem::align_of::<usize>()
        );
    }

    #[test]
    fn renders_valid_chinese_and_english_taskbar_hicons() {
        use windows::Win32::UI::WindowsAndMessaging::DestroyIcon;
        let zh = render_mode_hicon(false).expect("render 中 HICON");
        let en = render_mode_hicon(true).expect("render 英 HICON");
        assert!(!zh.is_invalid());
        assert!(!en.is_invalid());
        unsafe {
            let _ = DestroyIcon(zh);
            let _ = DestroyIcon(en);
        }
    }
}
