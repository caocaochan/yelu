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
use std::panic::catch_unwind;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ime_ipc::{ClientRequest, DaemonResponse, CLSID_TIP_U128};
use windows::core::{implement, w, IUnknown, Interface, GUID, HRESULT};
use windows::Win32::Foundation::{
    BOOL, CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, COLORREF, E_FAIL, HMODULE, LPARAM,
    POINT, RECT, S_FALSE, S_OK, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, CreateBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC,
    DeleteObject, DrawTextW, SelectObject, SetBkMode, SetTextColor, ANTIALIASED_QUALITY,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH,
    DIB_RGB_COLORS, DT_CENTER, DT_NOCLIP, DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, FW_SEMIBOLD,
    OUT_TT_PRECIS, TRANSPARENT,
};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Ole::{CONNECT_E_CANNOTCONNECT, CONNECT_E_NOCONNECTION};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, GetKeyboardState, ToUnicode};
use windows::Win32::UI::TextServices::{
    GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION, GUID_COMPARTMENT_KEYBOARD_OPENCLOSE,
    GUID_LBI_INPUTMODE, ITfCompartment, ITfCompartmentEventSink, ITfCompartmentEventSink_Impl,
    ITfCompartmentMgr, ITfComposition, ITfCompositionSink, ITfCompositionSink_Impl, ITfContext,
    ITfContextComposition, ITfDocumentMgr, ITfEditSession, ITfEditSession_Impl,
    ITfInsertAtSelection, ITfKeyEventSink, ITfKeyEventSink_Impl, ITfKeystrokeMgr, ITfLangBarItem,
    ITfLangBarItemButton, ITfLangBarItemButton_Impl, ITfLangBarItemMgr, ITfLangBarItemSink,
    ITfLangBarItem_Impl, ITfMenu, ITfRange, ITfSource, ITfSource_Impl, ITfTextInputProcessorEx,
    ITfTextInputProcessorEx_Impl, ITfTextInputProcessor_Impl, ITfThreadFocusSink,
    ITfThreadFocusSink_Impl, ITfThreadMgr, ITfThreadMgrEventSink, ITfThreadMgrEventSink_Impl,
    INSERT_TEXT_AT_SELECTION_FLAGS, TF_ANCHOR_END, TF_CONVERSIONMODE_ALPHANUMERIC,
    TF_CONVERSIONMODE_NATIVE, TF_ES_ASYNCDONTCARE, TF_ES_READWRITE, TF_IAS_QUERYONLY,
    TF_INVALID_COOKIE, TF_LANGBARITEMINFO, TF_LBI_CLK_RIGHT, TF_LBI_ICON, TF_LBI_STATUS,
    TF_LBI_STYLE_BTN_BUTTON, TF_LBI_STYLE_SHOWNINTRAY, TF_LBI_TEXT, TF_LBI_TOOLTIP,
    TF_MOD_CONTROL, TF_PRESERVEDKEY, TF_SELECTION, TfLBIClick,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CreateIconIndirect, GetCursorPos, GetGUIThreadInfo,
    GetSystemMetrics, ASFW_ANY, GUITHREADINFO, HICON, ICONINFO, SM_CXSMICON,
};

use crate::pipe_client::PipeClient;

static DLL_HMODULE: AtomicUsize = AtomicUsize::new(0);
static LIVE_OBJECTS: AtomicUsize = AtomicUsize::new(0);

pub const CLSID_LINGTYPE_TIP: GUID = GUID::from_u128(CLSID_TIP_U128);

/// Preserved-key GUID for `Ctrl+Space` Chinese ↔ English passthrough toggle.
const GUID_PRESERVEDKEY_TOGGLE_EN: GUID =
    GUID::from_u128(0x9E4B_2F10_7C3A_4D88_A102_5F6E_1B84_C901);
const PK_CTRL_SPACE: TF_PRESERVEDKEY = TF_PRESERVEDKEY {
    uVKey: 0x20, // VK_SPACE
    uModifiers: TF_MOD_CONTROL,
};

#[unsafe(no_mangle)]
pub extern "system" fn DllMain(hinst: HMODULE, reason: u32, _reserved: *mut c_void) -> BOOL {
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
        let factory: IClassFactory = LingTypeClassFactory.into();
        unsafe { factory.query(riid, ppv) }
    })
    .unwrap_or(E_FAIL)
}

#[implement(IClassFactory)]
struct LingTypeClassFactory;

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
    is_composing: bool,
    in_prediction_mode: bool,
    last_committed_cjk: bool,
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
    ITfCompositionSink
)]
struct LingTypeTip {
    inner: RefCell<TipInner>,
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
        Self {
            inner: RefCell::new(TipInner {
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
                session_id: pid,
                english_mode: Rc::new(Cell::new(false)),
                is_composing: false,
                in_prediction_mode: false,
                last_committed_cjk: false,
            }),
        }
    }
}

impl Drop for LingTypeTip {
    fn drop(&mut self) {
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
            inner.is_composing = false;
            inner.in_prediction_mode = false;
            inner.last_committed_cjk = false;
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
            let (en_rc, upd_rc, sinks_rc, pipe_rc, sid) = {
                let inner = self.inner.borrow();
                (
                    inner.english_mode.clone(),
                    inner.updating_compartment.clone(),
                    inner.lang_bar_sinks.clone(),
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
                        comp.clone(),
                        en_rc,
                        upd_rc.clone(),
                        sinks_rc,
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
            let (en_rc, upd_rc, sinks_rc, pipe_rc, sid) = {
                let inner = self.inner.borrow();
                (
                    inner.english_mode.clone(),
                    inner.updating_compartment.clone(),
                    inner.lang_bar_sinks.clone(),
                    inner.pipe.clone(),
                    inner.session_id,
                )
            };
            let btn: ITfLangBarItemButton = LingTypeLangBarButton::new(
                en_rc,
                upd_rc,
                sinks_rc,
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

        // Notify daemon of host process
        let proc_name = current_process_exe_name();
        trace_log(&format!("ActivateEx OK in `{proc_name}` tid={tid}"));
        let (pipe_rc, sid) = {
            let inner = self.inner.borrow();
            (inner.pipe.clone(), inner.session_id)
        };
        let _ = pipe_rc.borrow_mut().send(&ClientRequest::FocusChanged {
            session_id: sid,
            process_name: proc_name,
            is_password_field: false,
        });
        Ok(())
    }

    fn apply_daemon_action(
        &self,
        ctx: &ITfContext,
        commit_text: Option<String>,
        preedit: String,
    ) {
        let (cid, comp_rc, pipe_rc, sid) = {
            let inner = self.inner.borrow();
            (
                inner.client_id,
                inner.composition.clone(),
                inner.pipe.clone(),
                inner.session_id,
            )
        };
        let comp_sink: Option<ITfCompositionSink> = unsafe { self.cast().ok() };

        let session: ITfEditSession = CommitAndPreeditSession {
            ctx: ctx.clone(),
            commit_text,
            preedit,
            comp_sink,
            comp_slot: comp_rc,
            pipe: pipe_rc,
            session_id: sid,
        }
        .into();

        // IMPORTANT: Never combine TF_ES_SYNC with TF_ES_ASYNCDONTCARE (mutually exclusive -> E_INVALIDARG!).
        // TF_ES_ASYNCDONTCARE runs synchronously when possible and safely falls back to async in Chrome/VS Code.
        let _ = unsafe { ctx.RequestEditSession(cid, &session, TF_ES_ASYNCDONTCARE | TF_ES_READWRITE) };
    }

    /// Set Chinese (`false`) vs English passthrough (`true`) mode, updating both TSF compartments,
    /// clearing any active composition/popup when turning IME off, and refreshing the taskbar `中`/`英` icon.
    fn apply_english_mode(&self, now_english: bool, pic: Option<&ITfContext>, write_compartments: bool) {
        let (tm_opt, tid, had_comp, pipe_rc, sid, sinks_rc) = {
            let mut inner = self.inner.borrow_mut();
            inner.english_mode.set(now_english);
            let had_comp = inner.is_composing || inner.composition.borrow().is_some();
            if now_english {
                inner.is_composing = false;
                inner.in_prediction_mode = false;
                inner.last_committed_cjk = false;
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
                    self.apply_daemon_action(ctx, None, String::new());
                }
            }
            let _ = pipe_rc
                .borrow_mut()
                .send(&ClientRequest::ResetSession { session_id: sid });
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
        self.apply_english_mode(next, pic, true);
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
                                self.apply_english_mode(true, None, false);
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
        self.activate_common(ptim, tid)
    }

    fn Deactivate(&self) -> windows::core::Result<()> {
        trace_log("Deactivate()");
        let (tm, tid, cookie, fcookie, oc_cookie, lb_item, pipe_rc, sid) = {
            let mut inner = self.inner.borrow_mut();
            let tm = inner.thread_mgr.take();
            let tid = inner.client_id;
            let cookie = inner.thread_mgr_sink_cookie;
            let fcookie = inner.thread_focus_sink_cookie;
            let oc_cookie = inner.openclose_sink_cookie;
            let lb_item = inner.lang_bar_item.take();
            inner.thread_mgr_sink_cookie = TF_INVALID_COOKIE;
            inner.thread_focus_sink_cookie = TF_INVALID_COOKIE;
            inner.openclose_sink_cookie = TF_INVALID_COOKIE;
            inner.is_composing = false;
            inner.in_prediction_mode = false;
            inner.last_committed_cjk = false;
            *inner.composition.borrow_mut() = None;
            (
                tm,
                tid,
                cookie,
                fcookie,
                oc_cookie,
                lb_item,
                inner.pipe.clone(),
                inner.session_id,
            )
        };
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
                let _ = unsafe { km.UnpreserveKey(&GUID_PRESERVEDKEY_TOGGLE_EN, &PK_CTRL_SPACE) };
                let _ = unsafe { km.UnadviseKeyEventSink(tid) };
            }
        }
        self.inner.borrow().lang_bar_sinks.borrow_mut().clear();
        let _ = pipe_rc
            .borrow_mut()
            .send(&ClientRequest::ResetSession { session_id: sid });
        Ok(())
    }
}

impl ITfTextInputProcessorEx_Impl for LingTypeTip_Impl {
    fn ActivateEx(
        &self,
        ptim: Option<&ITfThreadMgr>,
        tid: u32,
        _dwflags: u32,
    ) -> windows::core::Result<()> {
        self.activate_common(ptim, tid)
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
        _pdimfocus: Option<&ITfDocumentMgr>,
        _pdimprevfocus: Option<&ITfDocumentMgr>,
    ) -> windows::core::Result<()> {
        let proc_name = current_process_exe_name();
        let (pipe_rc, sid) = {
            let mut inner = self.inner.borrow_mut();
            inner.is_composing = false;
            inner.in_prediction_mode = false;
            inner.last_committed_cjk = false;
            *inner.composition.borrow_mut() = None;
            (inner.pipe.clone(), inner.session_id)
        };
        let _ = pipe_rc.borrow_mut().send(&ClientRequest::FocusChanged {
            session_id: sid,
            process_name: proc_name,
            is_password_field: false,
        });
        Ok(())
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
        let proc_name = current_process_exe_name();
        let (pipe_rc, sid) = {
            let inner = self.inner.borrow();
            (inner.pipe.clone(), inner.session_id)
        };
        let _ = pipe_rc.borrow_mut().send(&ClientRequest::FocusChanged {
            session_id: sid,
            process_name: proc_name,
            is_password_field: false,
        });
        Ok(())
    }

    fn OnKillThreadFocus(&self) -> windows::core::Result<()> {
        let (pipe_rc, sid) = {
            let mut inner = self.inner.borrow_mut();
            inner.is_composing = false;
            inner.in_prediction_mode = false;
            (inner.pipe.clone(), inner.session_id)
        };
        let _ = pipe_rc
            .borrow_mut()
            .send(&ClientRequest::ResetSession { session_id: sid });
        Ok(())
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
        _pic: Option<&ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> windows::core::Result<BOOL> {
        let vk = (wparam.0 & 0xFFFF) as u16;
        // Never intercept bare modifier keys (Shift, Ctrl, Alt, Win)
        if matches!(vk, 0x10..=0x12 | 0x5B | 0x5C | 0xA0..=0xA5) {
            return Ok(BOOL(0));
        }

        let (modifiers, win_down) = current_modifiers();
        let ch = vk_to_char(vk, lparam);
        let english_mode = self.effective_english_mode();
        let (is_composing, in_pred, last_cjk, pipe_rc, sid) = {
            let inner = self.inner.borrow();
            (
                inner.is_composing,
                inner.in_prediction_mode,
                inner.last_committed_cjk,
                inner.pipe.clone(),
                inner.session_id,
            )
        };

        let eat = should_eat_key(
            vk,
            ch,
            modifiers,
            win_down,
            english_mode,
            is_composing,
            in_pred,
            last_cjk,
        );

        // If user is in Proactive Prediction Mode and hits a non-eaten key (Space, Enter,
        // Backspace, arrows, etc.), immediately dismiss the prediction bar without eating the key!
        if !eat && !english_mode && !is_composing && in_pred {
            self.inner.borrow_mut().in_prediction_mode = false;
            let _ = pipe_rc
                .borrow_mut()
                .send(&ClientRequest::ResetSession { session_id: sid });
        }

        Ok(BOOL(i32::from(eat)))
    }

    fn OnTestKeyUp(
        &self,
        _pic: Option<&ITfContext>,
        _wparam: WPARAM,
        _lparam: LPARAM,
    ) -> windows::core::Result<BOOL> {
        Ok(BOOL(0))
    }

    fn OnKeyDown(
        &self,
        pic: Option<&ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> windows::core::Result<BOOL> {
        let vk = (wparam.0 & 0xFFFF) as u16;
        if matches!(vk, 0x10..=0x12 | 0x5B | 0x5C | 0xA0..=0xA5) {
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

        // In English passthrough mode, let EVERY key go straight to the host app untouched!
        if self.effective_english_mode() {
            return Ok(BOOL(0));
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
            prediction_mode,
            ..
        }) = resp
        else {
            // Daemon unreachable: never drop keys — reset local state and pass through cleanly!
            let mut inner = self.inner.borrow_mut();
            inner.is_composing = false;
            inner.in_prediction_mode = false;
            return Ok(BOOL(0));
        };

        {
            let mut inner = self.inner.borrow_mut();
            inner.is_composing = !preedit.is_empty();
            inner.in_prediction_mode = prediction_mode;
            if let Some(ref committed) = commit_text {
                if let Some(last_ch) = committed.chars().last() {
                    inner.last_committed_cjk = is_cjk_char(last_ch);
                }
            } else if !consumed && matches!(vk, 0x0D | 0x08 | 0x20) {
                inner.last_committed_cjk = false;
            }
        }

        if consumed {
            trace_log(&format!(
                "OnKeyDown vk=0x{vk:02X} ch={ch:?} -> consumed commit={commit_text:?} preedit=`{preedit}`"
            ));
            if let Some(ctx) = pic {
                if commit_text.is_some() || !preedit.is_empty() || self.inner.borrow().composition.borrow().is_some() {
                    self.apply_daemon_action(ctx, commit_text, preedit);
                }
            }
            return Ok(BOOL(1));
        }

        Ok(BOOL(0))
    }

    fn OnKeyUp(
        &self,
        _pic: Option<&ITfContext>,
        _wparam: WPARAM,
        _lparam: LPARAM,
    ) -> windows::core::Result<BOOL> {
        Ok(BOOL(0))
    }

    fn OnPreservedKey(
        &self,
        pic: Option<&ITfContext>,
        rguid: *const GUID,
    ) -> windows::core::Result<BOOL> {
        if !rguid.is_null() && unsafe { *rguid } == GUID_PRESERVEDKEY_TOGGLE_EN {
            self.toggle_english_mode(pic);
            return Ok(BOOL(1));
        }
        Ok(BOOL(0))
    }
}

impl ITfCompositionSink_Impl for LingTypeTip_Impl {
    fn OnCompositionTerminated(
        &self,
        _ecwrite: u32,
        _pcomposition: Option<&ITfComposition>,
    ) -> windows::core::Result<()> {
        let (pipe_rc, sid) = {
            let mut inner = self.inner.borrow_mut();
            inner.is_composing = false;
            inner.in_prediction_mode = false;
            *inner.composition.borrow_mut() = None;
            (inner.pipe.clone(), inner.session_id)
        };
        let _ = pipe_rc
            .borrow_mut()
            .send(&ClientRequest::ResetSession { session_id: sid });
        Ok(())
    }
}

/// Standalone single-interface COM sink for `GUID_COMPARTMENT_KEYBOARD_OPENCLOSE` so Windows 11
/// `ctfmon.exe` `Ctrl+Space` toggles stay 100% in sync on both x64 and 32-bit WoW64 without
/// multi-interface thunk issues.
#[implement(ITfCompartmentEventSink)]
struct CompartmentSink {
    comp: ITfCompartment,
    english_mode: Rc<Cell<bool>>,
    updating_compartment: Rc<Cell<bool>>,
    lang_bar_sinks: Rc<RefCell<Vec<(u32, ITfLangBarItemSink)>>>,
    pipe: Rc<RefCell<PipeClient>>,
    session_id: u64,
}

impl CompartmentSink {
    fn new(
        comp: ITfCompartment,
        english_mode: Rc<Cell<bool>>,
        updating_compartment: Rc<Cell<bool>>,
        lang_bar_sinks: Rc<RefCell<Vec<(u32, ITfLangBarItemSink)>>>,
        pipe: Rc<RefCell<PipeClient>>,
        session_id: u64,
    ) -> Self {
        LIVE_OBJECTS.fetch_add(1, Ordering::AcqRel);
        Self {
            comp,
            english_mode,
            updating_compartment,
            lang_bar_sinks,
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
        if self.updating_compartment.get() {
            return Ok(());
        }
        if let Ok(val) = unsafe { self.comp.GetValue() } {
            if let Ok(v) = i32::try_from(&val) {
                let now_en = v == 0;
                if now_en != self.english_mode.get() {
                    self.english_mode.set(now_en);
                    if now_en {
                        let _ = self.pipe.borrow_mut().send(&ClientRequest::ResetSession {
                            session_id: self.session_id,
                        });
                    }
                    notify_lang_bar_sinks(&self.lang_bar_sinks);
                    trace_log(&format!(
                        "Compartment OPENCLOSE changed -> val={v} (english_mode={now_en})"
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Pure, read-only decision matching `ime-core` + `pipe_server::map_win_key`.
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
        // Ctrl+Shift+P toggles Proactive Chinese Auto-Prediction
        if shift && vk == 0x50 {
            return true;
        }
        // Ctrl+Delete bans top candidate while composing or predicting
        if vk == 0x2E && (is_composing || in_prediction_mode) {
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
            // Paging & navigation: `-` (0xBD), `=` (0xBB), PageUp (0x21), PageDown (0x22),
            // Left (0x25), Up (0x26), Right (0x27), Down (0x28)
            0xBD | 0xBB | 0x21 | 0x22 | 0x25..=0x28 => true,
            // Printable ASCII punctuation (auto-commits + appends punctuation)
            _ => ch.is_some_and(|c| !c.is_control()),
        };
    }

    if in_prediction_mode {
        return match vk {
            // Tab accepts #1 prediction; Escape dismisses prediction
            0x09 | 0x1B => true,
            // Digits 1..=5 (unshifted) accept prediction #1..#5
            0x31..=0x35 if !shift => true,
            // Letters start typing / filter predictions
            0x41..=0x5A => true,
            // Smart ZH punctuation right after Chinese commit
            _ => last_committed_cjk && ch.is_some_and(is_smart_punct),
        };
    }

    // Idle state: eat letters A..Z, and smart punctuation ONLY when immediately after CJK!
    if matches!(vk, 0x41..=0x5A) {
        return true;
    }
    if last_committed_cjk && ch.is_some_and(is_smart_punct) {
        return true;
    }
    false
}

fn is_smart_punct(c: char) -> bool {
    matches!(c, '.' | ',' | '?' | '!' | ':' | ';' | '(' | ')')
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

/// Read-write edit session to commit finalized text, update inline preedit composition,
/// move selection cleanly to `TF_ANCHOR_END`, and sync the live caret rect to `ime-daemon.exe`.
#[implement(ITfEditSession)]
struct CommitAndPreeditSession {
    ctx: ITfContext,
    commit_text: Option<String>,
    preedit: String,
    comp_sink: Option<ITfCompositionSink>,
    comp_slot: Rc<RefCell<Option<ITfComposition>>>,
    pipe: Rc<RefCell<PipeClient>>,
    session_id: u64,
}

impl ITfEditSession_Impl for CommitAndPreeditSession_Impl {
    fn DoEditSession(&self, ec: u32) -> windows::core::Result<()> {
        let mut comp_opt = self.comp_slot.borrow_mut();
        let mut caret_range: Option<ITfRange> = None;

        // 1. Handle finalized commit (replaces any active composition, moves caret to end, and ends it)
        if let Some(ref commit) = self.commit_text {
            let wide: Vec<u16> = commit.encode_utf16().collect();
            if let Some(comp) = comp_opt.take() {
                if let Ok(range) = unsafe { comp.GetRange() } {
                    let _ = unsafe { range.SetText(ec, 0, &wide) };
                    collapse_and_select_end(&self.ctx, ec, &range);
                    caret_range = Some(range);
                }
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
            if let Some(comp) = comp_opt.take() {
                if let Ok(range) = unsafe { comp.GetRange() } {
                    let _ = unsafe { range.SetText(ec, 0, &[]) };
                    collapse_and_select_end(&self.ctx, ec, &range);
                    caret_range = Some(range);
                }
                let _ = unsafe { comp.EndComposition(ec) };
            }
        } else {
            let wide: Vec<u16> = self.preedit.encode_utf16().collect();
            if let Some(ref comp) = *comp_opt {
                if let Ok(range) = unsafe { comp.GetRange() } {
                    let _ = unsafe { range.SetText(ec, 0, &wide) };
                    collapse_and_select_end(&self.ctx, ec, &range);
                    caret_range = Some(range);
                }
            } else if let (Ok(insert), Ok(ctx_comp)) = (
                self.ctx.cast::<ITfInsertAtSelection>(),
                self.ctx.cast::<ITfContextComposition>(),
            ) {
                if let Ok(range) =
                    unsafe { insert.InsertTextAtSelection(ec, TF_IAS_QUERYONLY, &[]) }
                {
                    if let Ok(comp) =
                        unsafe { ctx_comp.StartComposition(ec, &range, self.comp_sink.as_ref()) }
                    {
                        if let Ok(crange) = unsafe { comp.GetRange() } {
                            let _ = unsafe { crange.SetText(ec, 0, &wide) };
                            collapse_and_select_end(&self.ctx, ec, &crange);
                            caret_range = Some(crange);
                        }
                        *comp_opt = Some(comp);
                    }
                }
            }
        }

        drop(comp_opt);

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
    }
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

/// Lightweight diagnostic trace writer (`%LOCALAPPDATA%\Yelu\tsf_trace.log`).
/// Best-effort & silent on error so sandboxed / AppContainer apps are never impacted.
fn trace_log(msg: &str) {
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
    english_mode: Rc<Cell<bool>>,
    updating_compartment: Rc<Cell<bool>>,
    sinks: Rc<RefCell<Vec<(u32, ITfLangBarItemSink)>>>,
    next_cookie: Cell<u32>,
    openclose_comp: Option<ITfCompartment>,
    conv_comp: Option<ITfCompartment>,
    client_id: u32,
    pipe: Rc<RefCell<PipeClient>>,
    session_id: u64,
}

impl LingTypeLangBarButton {
    #[allow(clippy::too_many_arguments)]
    fn new(
        english_mode: Rc<Cell<bool>>,
        updating_compartment: Rc<Cell<bool>>,
        sinks: Rc<RefCell<Vec<(u32, ITfLangBarItemSink)>>>,
        openclose_comp: Option<ITfCompartment>,
        conv_comp: Option<ITfCompartment>,
        client_id: u32,
        pipe: Rc<RefCell<PipeClient>>,
        session_id: u64,
    ) -> Self {
        LIVE_OBJECTS.fetch_add(1, Ordering::AcqRel);
        Self {
            english_mode,
            updating_compartment,
            sinks,
            next_cookie: Cell::new(1),
            openclose_comp,
            conv_comp,
            client_id,
            pipe,
            session_id,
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
        let tip = if self.english_mode.get() {
            "夜录 (Yelu) · 英文模式 (左键/Ctrl+Space 切换 · 右键打开菜单)"
        } else {
            "夜录 (Yelu) · 中文模式 (左键/Ctrl+Space 切换 · 右键打开菜单)"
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
            let (mut x, mut y) = (pt.x, pt.y);
            if x == 0 && y == 0 {
                let mut cur = POINT::default();
                if unsafe { GetCursorPos(&mut cur) }.is_ok() {
                    x = cur.x;
                    y = cur.y;
                } else if !prcarea.is_null() {
                    let r = unsafe { *prcarea };
                    x = r.left;
                    y = r.top;
                }
            }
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
            let _ = self.pipe.borrow_mut().send(&ClientRequest::ResetSession {
                session_id: self.session_id,
            });
        }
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
