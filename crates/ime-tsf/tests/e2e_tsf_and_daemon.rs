//! Comprehensive End-to-End Integration Verification for LingType Windows Components:
//! 1. Live `ime-daemon.exe` single-instance guard + Named Pipe IPC + 190K dict + 7.2 MB INT8 model
//!    (full ZH conversion, mixed ZH+EN, English-silent prediction, Ext-G `biangbiangmian`, `u30ede`).
//! 2. Real `ime_tsf.dll` COM `DllGetClassObject` -> `IClassFactory` -> all 5 TSF interfaces ->
//!    real Windows `ITfThreadMgr::Activate` + `ActivateEx` -> `OnTestKeyDown`/`OnKeyDown` ->
//!    `Deactivate` -> `DllCanUnloadNow() == S_OK` (proves zero COM ref leaks).

use std::ffi::c_void;
use std::io;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::thread;
use std::time::Duration;

use ime_ipc::{current_session_pipe_name, ClientRequest, DaemonResponse, CLSID_TIP_U128};
use windows::core::{Interface, GUID, HRESULT, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, FreeLibrary, HANDLE, LPARAM, POINT, RECT, S_OK, WPARAM};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_SHARE_NONE, OPEN_EXISTING,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, IClassFactory, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Pipes::WaitNamedPipeW;
use windows::Win32::UI::TextServices::{
    CLSID_TF_ThreadMgr, GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION,
    GUID_COMPARTMENT_KEYBOARD_OPENCLOSE, GUID_LBI_INPUTMODE, ITfCompartmentMgr, ITfCompositionSink,
    ITfDisplayAttributeProvider, ITfKeyEventSink, ITfLangBarItemButton, ITfLangBarItemMgr,
    ITfTextInputProcessor, ITfTextInputProcessorEx, ITfThreadFocusSink, ITfThreadMgr,
    ITfThreadMgrEventSink, TF_LBI_CLK_LEFT,
};
use windows::Win32::UI::WindowsAndMessaging::DestroyIcon;

const GENERIC_RW: u32 = 0x8000_0000 | 0x4000_0000;

struct ChildGuard(Option<Child>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

struct TestPipe {
    handle: HANDLE,
}
impl Drop for TestPipe {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}
impl TestPipe {
    fn connect_with_retry(attempts: usize) -> Option<Self> {
        let pipe_name = current_session_pipe_name();
        let wide: Vec<u16> = pipe_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        for _ in 0..attempts {
            let res = unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    GENERIC_RW,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    Default::default(),
                    None,
                )
            };
            if let Ok(h) = res {
                if !h.is_invalid() {
                    return Some(Self { handle: h });
                }
            }
            let _ = unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), 100) };
            thread::sleep(Duration::from_millis(80));
        }
        None
    }

    fn send(&self, req: &ClientRequest) -> DaemonResponse {
        let frame = req.encode().expect("encode request");
        let mut data = frame.as_slice();
        while !data.is_empty() {
            let mut n = 0u32;
            unsafe {
                WriteFile(self.handle, Some(data), Some(&mut n), None).expect("pipe write");
            }
            data = &data[n as usize..];
        }
        struct Reader(HANDLE);
        impl io::Read for Reader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let mut n = 0u32;
                unsafe {
                    ReadFile(self.0, Some(buf), Some(&mut n), None)
                        .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e.to_string()))?;
                }
                Ok(n as usize)
            }
        }
        DaemonResponse::decode(&mut Reader(self.handle)).expect("decode daemon response")
    }
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn type_ascii(pipe: &TestPipe, sid: u64, text: &str) -> DaemonResponse {
    let mut last = DaemonResponse::Pong;
    for ch in text.chars() {
        let vk = match ch {
            'a'..='z' => (ch as u8 - b'a' + 0x41) as u16,
            'A'..='Z' => (ch as u8 - b'A' + 0x41) as u16,
            '0'..='9' => (ch as u8 - b'0' + 0x30) as u16,
            _ => 0,
        };
        last = pipe.send(&ClientRequest::KeyEvent {
            session_id: sid,
            vk_code: vk,
            ch: Some(ch),
            modifiers: 0,
        });
    }
    last
}

#[test]
fn e2e_daemon_and_tsf_com() {
    let root = workspace_root();
    let release_dir = root.join("target").join("release");
    let daemon_exe = release_dir.join("ime-daemon.exe");
    let tsf_dll = if cfg!(target_pointer_width = "32") {
        root.join("target")
            .join("i686-pc-windows-msvc")
            .join("release")
            .join("ime_tsf.dll")
    } else {
        release_dir.join("ime_tsf.dll")
    };

    assert!(daemon_exe.exists(), "missing {}", daemon_exe.display());
    assert!(tsf_dll.exists(), "missing {}", tsf_dll.display());

    // ---------------------------------------------------------------------
    // TEST 1: Live ime-daemon.exe + Single-Instance Guard + Named Pipe E2E
    // ---------------------------------------------------------------------
    let mut daemon_guard = ChildGuard(None);
    let pipe = match TestPipe::connect_with_retry(2) {
        Some(existing) => existing,
        None => {
            let child = Command::new(&daemon_exe)
                .current_dir(&root)
                .spawn()
                .expect("spawn ime-daemon.exe");
            daemon_guard.0 = Some(child);
            TestPipe::connect_with_retry(40).expect("connect to spawned ime-daemon.exe")
        }
    };

    // Verify single-instance mutex when daemon was spawned in the same session namespace
    if daemon_guard.0.is_some() {
        let mut dup = Command::new(&daemon_exe)
            .current_dir(&root)
            .spawn()
            .expect("spawn duplicate daemon check");
        let mut dup_exited = false;
        for _ in 0..25 {
            if let Ok(Some(status)) = dup.try_wait() {
                assert!(status.success(), "duplicate daemon exited with error: {status}");
                dup_exited = true;
                break;
            }
            thread::sleep(Duration::from_millis(80));
        }
        if !dup_exited {
            let _ = dup.kill();
            panic!("Single-instance guard failed: duplicate ime-daemon.exe stayed running!");
        }
        println!("[E2E] PASS: ime-daemon single-instance guard verified.");
    } else {
        println!("[E2E] Connected to existing live host ime-daemon.exe.");
    }

    assert_eq!(pipe.send(&ClientRequest::Ping), DaemonResponse::Pong);
    let sid = 99001u64;
    match pipe.send(&ClientRequest::FocusChanged {
        session_id: sid,
        process_name: "Code.exe".into(),
        is_password_field: false,
    }) {
        DaemonResponse::Config { .. } => {}
        other => panic!("expected DaemonResponse::Config on FocusChanged, got {other:?}"),
    }
    assert_eq!(
        pipe.send(&ClientRequest::CaretRect {
            session_id: sid,
            x: 320,
            y: 320,
            width: 2,
            height: 22,
        }),
        DaemonResponse::Pong
    );

    // 1a. Full Chinese + Proactive Auto-Prediction + Tab Chaining
    let _ = type_ascii(&pipe, sid, "women");
    let resp = pipe.send(&ClientRequest::KeyEvent {
        session_id: sid,
        vk_code: 0x20, // Space
        ch: Some(' '),
        modifiers: 0,
    });
    match resp {
        DaemonResponse::Action {
            consumed,
            commit_text,
            prediction_mode,
            candidates,
            ..
        } => {
            assert!(consumed);
            assert_eq!(commit_text.as_deref(), Some("我们"));
            assert!(prediction_mode, "Expected Chinese proactive prediction after 我们");
            assert!(!candidates.is_empty());
            println!(
                "[E2E] PASS: `women`+Space -> 我们 | proactive predictions: {:?}",
                candidates.iter().map(|c| &c.text).collect::<Vec<_>>()
            );
        }
        other => panic!("unexpected response: {other:?}"),
    }

    // Tab accepts proactive prediction #1!
    let tab_resp = pipe.send(&ClientRequest::KeyEvent {
        session_id: sid,
        vk_code: 0x09, // Tab
        ch: None,
        modifiers: 0,
    });
    match tab_resp {
        DaemonResponse::Action {
            consumed,
            commit_text,
            ..
        } => {
            assert!(consumed);
            let committed = commit_text.expect("Tab should accept Chinese prediction");
            assert!(!committed.is_empty());
            println!("[E2E] PASS: Tab accepted Chinese proactive prediction -> `{committed}`");
        }
        other => panic!("unexpected Tab response: {other:?}"),
    }

    // 1b. FocusChanged clears ephemeral state; test Mixed ZH+EN (`zhegebugzenmefix`)
    let _ = pipe.send(&ClientRequest::FocusChanged {
        session_id: sid,
        process_name: "Code.exe".into(),
        is_password_field: false,
    });
    let _ = type_ascii(&pipe, sid, "zhegebugzenmefix");
    let mixed_resp = pipe.send(&ClientRequest::KeyEvent {
        session_id: sid,
        vk_code: 0x20,
        ch: Some(' '),
        modifiers: 0,
    });
    match mixed_resp {
        DaemonResponse::Action { commit_text, .. } => {
            assert_eq!(commit_text.as_deref(), Some("这个 bug 怎么 fix"));
            println!("[E2E] PASS: Mixed ZH+EN `zhegebugzenmefix` -> `这个 bug 怎么 fix`");
        }
        other => panic!("unexpected mixed response: {other:?}"),
    }

    // 1c. Pure English must NOT trigger proactive predictions!
    let _ = pipe.send(&ClientRequest::ResetSession { session_id: sid });
    let _ = type_ascii(&pipe, sid, "benchmark");
    let en_resp = pipe.send(&ClientRequest::KeyEvent {
        session_id: sid,
        vk_code: 0x20,
        ch: Some(' '),
        modifiers: 0,
    });
    match en_resp {
        DaemonResponse::Action {
            commit_text,
            prediction_mode,
            candidates,
            ..
        } => {
            assert_eq!(commit_text.as_deref(), Some("benchmark"));
            assert!(!prediction_mode, "Pure English MUST stay silent for predictions!");
            assert!(candidates.is_empty());
            println!("[E2E] PASS: Pure English `benchmark` committed with prediction_mode=false.");
        }
        other => panic!("unexpected English response: {other:?}"),
    }

    // 1d. Rare Unicode Ext-G: `biangbiangmian` AND live `u30ede` hex typing!
    let _ = pipe.send(&ClientRequest::ResetSession { session_id: sid });
    let _ = type_ascii(&pipe, sid, "biangbiangmian");
    let biang_resp = pipe.send(&ClientRequest::KeyEvent {
        session_id: sid,
        vk_code: 0x20,
        ch: Some(' '),
        modifiers: 0,
    });
    match biang_resp {
        DaemonResponse::Action { commit_text, .. } => {
            assert_eq!(commit_text.as_deref(), Some("𰻞𰻞面"));
            println!("[E2E] PASS: Rare Ext-G `biangbiangmian` -> `𰻞𰻞面`");
        }
        other => panic!("unexpected biang response: {other:?}"),
    }

    let _ = pipe.send(&ClientRequest::ResetSession { session_id: sid });
    let _ = type_ascii(&pipe, sid, "u30ede");
    let hex_resp = pipe.send(&ClientRequest::KeyEvent {
        session_id: sid,
        vk_code: 0x20,
        ch: Some(' '),
        modifiers: 0,
    });
    match hex_resp {
        DaemonResponse::Action { commit_text, .. } => {
            assert_eq!(commit_text.as_deref(), Some("𰻞"));
            println!("[E2E] PASS: Live hex keystrokes `u30ede` -> `𰻞`");
        }
        other => panic!("unexpected hex response: {other:?}"),
    }

    // ---------------------------------------------------------------------
    // TEST 2: Real `ime_tsf.dll` COM + Windows TSF `ITfThreadMgr` Lifecycle
    // ---------------------------------------------------------------------
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let dll_wide: Vec<u16> = tsf_dll
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        println!("[32/64] Loading {:?}", tsf_dll);
        let hmod = LoadLibraryW(PCWSTR(dll_wide.as_ptr())).expect("LoadLibraryW(ime_tsf.dll)");
        println!("[32/64] Loaded hmod={hmod:?}");

        type FnDllGetClassObject =
            unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
        type FnDllCanUnloadNow = unsafe extern "system" fn() -> HRESULT;

        let get_co: FnDllGetClassObject = std::mem::transmute(
            GetProcAddress(hmod, windows::core::s!("DllGetClassObject"))
                .expect("DllGetClassObject export"),
        );
        let can_unload: FnDllCanUnloadNow = std::mem::transmute(
            GetProcAddress(hmod, windows::core::s!("DllCanUnloadNow"))
                .expect("DllCanUnloadNow export"),
        );

        {
            let clsid = GUID::from_u128(CLSID_TIP_U128);
            let mut factory_raw: *mut c_void = std::ptr::null_mut();
            println!("[32/64] Calling DllGetClassObject...");
            let hr = get_co(&clsid, &IClassFactory::IID, &mut factory_raw);
            println!("[32/64] DllGetClassObject hr={hr:?} ptr={factory_raw:?}");
            assert_eq!(hr, S_OK, "DllGetClassObject failed: {hr:?}");
            let factory = IClassFactory::from_raw(factory_raw);

            println!("[32/64] Calling factory.CreateInstance...");
            let tip_ex: ITfTextInputProcessorEx =
                factory.CreateInstance(None).expect("CreateInstance(ITfTextInputProcessorEx)");
            println!("[32/64] CreateInstance OK! Querying interfaces...");
            let _tip: ITfTextInputProcessor = tip_ex.cast().expect("QI ITfTextInputProcessor");
            let _tm_sink: ITfThreadMgrEventSink = tip_ex.cast().expect("QI ITfThreadMgrEventSink");
            let _focus_sink: ITfThreadFocusSink = tip_ex.cast().expect("QI ITfThreadFocusSink");
            let key_sink: ITfKeyEventSink = tip_ex.cast().expect("QI ITfKeyEventSink");
            let _comp_sink: ITfCompositionSink = tip_ex.cast().expect("QI ITfCompositionSink");
            let disp_prov: ITfDisplayAttributeProvider =
                tip_ex.cast().expect("QI ITfDisplayAttributeProvider");
            let disp_enum = disp_prov
                .EnumDisplayAttributeInfo()
                .expect("EnumDisplayAttributeInfo");
            let mut infos = [None];
            let mut fetched = 0u32;
            disp_enum.Next(&mut infos, &mut fetched).expect("Next display attr");
            assert_eq!(fetched, 1);
            let info = infos[0].take().expect("display attr info");
            let mut da = Default::default();
            info.GetAttributeInfo(&mut da).expect("GetAttributeInfo");
            drop(info);
            drop(disp_enum);
            drop(disp_prov);

            println!("[32/64] Creating ITfThreadMgr & calling ActivateEx...");
            // Activate on a REAL Windows ITfThreadMgr!
            let tm: ITfThreadMgr = CoCreateInstance(&CLSID_TF_ThreadMgr, None, CLSCTX_INPROC_SERVER)
                .expect("CoCreateInstance(CLSID_TF_ThreadMgr)");
            let tid = tm.Activate().expect("ITfThreadMgr::Activate");
            tip_ex.ActivateEx(&tm, tid, 0).expect("LingTypeTip::ActivateEx");
            println!("[32/64] ActivateEx OK!");

            println!("[32/64] Checking compartments...");
            // Verify both OPENCLOSE and NATIVE conversion compartments were initialized!
            let cm: ITfCompartmentMgr = tm.cast().expect("ITfCompartmentMgr");
            let open_v = cm.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE).unwrap().GetValue().unwrap();
            let conv_v = cm.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION).unwrap().GetValue().unwrap();
            assert_eq!(i32::try_from(&open_v).unwrap_or(0), 1, "KEYBOARD_OPENCLOSE must be 1");
            assert_eq!(i32::try_from(&conv_v).unwrap_or(0), 1, "INPUTMODE_CONVERSION must be TF_CONVERSIONMODE_NATIVE (1)");
            println!("[32/64] Compartments OK! Calling OnTestKeyDown...");

            // Idle: 'W' eaten, Space NOT eaten, and calling OnTestKeyDown twice does NOT mutate state!
            let eat_w1 = key_sink.OnTestKeyDown(None, WPARAM(0x57), LPARAM(0)).unwrap();
            let eat_w2 = key_sink.OnTestKeyDown(None, WPARAM(0x57), LPARAM(0)).unwrap();
            let eat_sp_idle = key_sink.OnTestKeyDown(None, WPARAM(0x20), LPARAM(0)).unwrap();
            assert!(eat_w1.as_bool() && eat_w2.as_bool(), "OnTestKeyDown('W') should be idempotent TRUE");
            assert!(!eat_sp_idle.as_bool(), "OnTestKeyDown(Space) when idle MUST be FALSE");
            println!("[32/64] OnTestKeyDown OK! Calling OnKeyDown...");

            // Send real OnKeyDown('w','o') -> enters composing state -> Space is now eaten!
            assert!(key_sink.OnKeyDown(None, WPARAM(0x57), LPARAM(0)).unwrap().as_bool());
            assert!(key_sink.OnKeyDown(None, WPARAM(0x4F), LPARAM(0)).unwrap().as_bool());
            assert!(
                key_sink.OnTestKeyDown(None, WPARAM(0x20), LPARAM(0)).unwrap().as_bool(),
                "OnTestKeyDown(Space) while composing MUST be TRUE"
            );

            // Commit with Space -> enters Chinese prediction mode -> Tab=TRUE, Space=FALSE!
            assert!(key_sink.OnKeyDown(None, WPARAM(0x20), LPARAM(0)).unwrap().as_bool());
            assert!(
                key_sink.OnTestKeyDown(None, WPARAM(0x09), LPARAM(0)).unwrap().as_bool(),
                "OnTestKeyDown(Tab) in prediction mode MUST be TRUE"
            );
            assert!(
                !key_sink.OnTestKeyDown(None, WPARAM(0x20), LPARAM(0)).unwrap().as_bool(),
                "OnTestKeyDown(Space) in prediction mode MUST be FALSE (non-destructive passthrough!)"
            );

            // Ctrl+Space preserved key toggles English passthrough mode -> 'W' passes through untouched!
            let pk_guid = GUID::from_u128(0x9E4B_2F10_7C3A_4D88_A102_5F6E_1B84_C901);
            assert!(
                key_sink.OnPreservedKey(None, &pk_guid).unwrap().as_bool(),
                "Ctrl+Space preserved key must be handled"
            );
            assert!(
                !key_sink.OnTestKeyDown(None, WPARAM(0x57), LPARAM(0)).unwrap().as_bool(),
                "OnTestKeyDown('W') in English passthrough mode MUST be FALSE"
            );
            let conv_en = cm
                .GetCompartment(&GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION)
                .unwrap()
                .GetValue()
                .unwrap();
            assert_eq!(i32::try_from(&conv_en).unwrap_or(-1), 0, "English mode must set ALPHANUMERIC (0)");

            // Second Ctrl+Space toggles back to Chinese -> 'W' is eaten again!
            assert!(key_sink.OnPreservedKey(None, &pk_guid).unwrap().as_bool());
            assert!(
                key_sink.OnTestKeyDown(None, WPARAM(0x57), LPARAM(0)).unwrap().as_bool(),
                "OnTestKeyDown('W') after toggling back to Chinese MUST be TRUE"
            );

            // Solo Shift tap (Shift down -> Shift up with no other key) toggles Chinese <-> English!
            assert!(!key_sink.OnTestKeyDown(None, WPARAM(0x10), LPARAM(0)).unwrap().as_bool());
            assert!(!key_sink.OnTestKeyUp(None, WPARAM(0x10), LPARAM(0)).unwrap().as_bool());
            assert!(
                !key_sink.OnTestKeyDown(None, WPARAM(0x57), LPARAM(0)).unwrap().as_bool(),
                "After solo Shift tap -> English mode, 'W' MUST pass through!"
            );
            // Second solo Shift tap toggles back to Chinese!
            assert!(!key_sink.OnTestKeyDown(None, WPARAM(0x10), LPARAM(0)).unwrap().as_bool());
            assert!(!key_sink.OnTestKeyUp(None, WPARAM(0x10), LPARAM(0)).unwrap().as_bool());
            assert!(
                key_sink.OnTestKeyDown(None, WPARAM(0x57), LPARAM(0)).unwrap().as_bool(),
                "After second solo Shift tap -> Chinese mode, 'W' MUST be eaten again!"
            );
            // Shift+W (intervening key) MUST NOT toggle mode!
            assert!(!key_sink.OnTestKeyDown(None, WPARAM(0x10), LPARAM(0)).unwrap().as_bool());
            assert!(key_sink.OnTestKeyDown(None, WPARAM(0x57), LPARAM(0)).unwrap().as_bool());
            assert!(!key_sink.OnTestKeyUp(None, WPARAM(0x10), LPARAM(0)).unwrap().as_bool());
            assert!(
                key_sink.OnTestKeyDown(None, WPARAM(0x57), LPARAM(0)).unwrap().as_bool(),
                "Shift+W combo MUST NOT toggle English mode!"
            );
            let conv_zh = cm
                .GetCompartment(&GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION)
                .unwrap()
                .GetValue()
                .unwrap();
            assert_eq!(i32::try_from(&conv_zh).unwrap_or(-1), 1, "Chinese mode must restore NATIVE (1)");
            drop(conv_en);
            drop(conv_zh);

            // Simulate Windows 11 resetting CONVERSION=0 on app focus (Notepad/VS Code):
            // MUST NOT disable Chinese IME!
            let conv_comp = cm
                .GetCompartment(&GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION)
                .unwrap();
            let cv0 = windows::core::VARIANT::from(0i32);
            conv_comp.SetValue(tid, &cv0).expect("SetValue CONVERSION=0");
            assert!(
                key_sink.OnTestKeyDown(None, WPARAM(0x57), LPARAM(0)).unwrap().as_bool(),
                "Windows setting CONVERSION=0 on app focus MUST NOT turn Chinese IME off!"
            );
            drop(cv0);
            drop(conv_comp);

            // Simulate Windows 11 ctfmon.exe toggling GUID_COMPARTMENT_KEYBOARD_OPENCLOSE directly on Ctrl+Space!
            let open_comp = cm.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE).unwrap();
            let v0 = windows::core::VARIANT::from(0i32);
            open_comp.SetValue(tid, &v0).expect("SetValue OPENCLOSE=0");
            assert!(
                !key_sink.OnTestKeyDown(None, WPARAM(0x57), LPARAM(0)).unwrap().as_bool(),
                "When Windows CTF sets OPENCLOSE=0, 'W' MUST pass through untouched!"
            );
            let v1 = windows::core::VARIANT::from(1i32);
            open_comp.SetValue(tid, &v1).expect("SetValue OPENCLOSE=1");
            assert!(
                key_sink.OnTestKeyDown(None, WPARAM(0x57), LPARAM(0)).unwrap().as_bool(),
                "When Windows CTF restores OPENCLOSE=1, 'W' MUST be eaten again!"
            );
            drop(v0);
            drop(v1);
            drop(open_comp);

            // Verify native Windows 11 taskbar GUID_LBI_INPUTMODE button renders crisp HICON
            // AND toggles Chinese ("中") <-> English ("英") cleanly on left-click!
            let lb_mgr: ITfLangBarItemMgr = tm.cast().expect("QI ITfLangBarItemMgr");
            let lb_item = lb_mgr
                .GetItem(&GUID_LBI_INPUTMODE)
                .expect("GetItem(GUID_LBI_INPUTMODE)");
            let lb_btn: ITfLangBarItemButton = lb_item.cast().expect("QI ITfLangBarItemButton");
            assert_eq!(lb_btn.GetText().unwrap().to_string(), "中");
            let hicon_zh = lb_btn.GetIcon().expect("GetIcon(中)");
            assert!(!hicon_zh.is_invalid());
            let _ = DestroyIcon(hicon_zh);

            let rc_zero = RECT::default();
            lb_btn
                .OnClick(TF_LBI_CLK_LEFT, POINT { x: 0, y: 0 }, &rc_zero)
                .expect("OnClick left -> English");
            assert_eq!(lb_btn.GetText().unwrap().to_string(), "英");
            assert!(
                !key_sink.OnTestKeyDown(None, WPARAM(0x57), LPARAM(0)).unwrap().as_bool(),
                "After left-clicking taskbar 中->英, 'W' MUST pass through untouched!"
            );
            let hicon_en = lb_btn.GetIcon().expect("GetIcon(英)");
            assert!(!hicon_en.is_invalid());
            let _ = DestroyIcon(hicon_en);

            lb_btn
                .OnClick(TF_LBI_CLK_LEFT, POINT { x: 0, y: 0 }, &rc_zero)
                .expect("OnClick left -> Chinese");
            assert_eq!(lb_btn.GetText().unwrap().to_string(), "中");
            assert!(
                key_sink.OnTestKeyDown(None, WPARAM(0x57), LPARAM(0)).unwrap().as_bool(),
                "After left-clicking taskbar 英->中, 'W' MUST be eaten again!"
            );
            drop(lb_btn);
            drop(lb_item);
            drop(lb_mgr);
            println!("[32/64] Keys + Ctrl+Space + OPENCLOSE + Taskbar 中/英 OnClick OK! Calling Deactivate...");

            tip_ex.Deactivate().expect("LingTypeTip::Deactivate");
            println!("[32/64] tip_ex.Deactivate OK! Calling tm.Deactivate...");
            tm.Deactivate().expect("ITfThreadMgr::Deactivate");
            println!("[32/64] drop(conv_v)"); drop(conv_v);
            println!("[32/64] drop(open_v)"); drop(open_v);
            println!("[32/64] drop(cm)"); drop(cm);
            println!("[32/64] drop(tm)"); drop(tm);
            println!("[32/64] drop(_comp_sink)"); drop(_comp_sink);
            println!("[32/64] drop(key_sink)"); drop(key_sink);
            println!("[32/64] drop(_focus_sink)"); drop(_focus_sink);
            println!("[32/64] drop(_tm_sink)"); drop(_tm_sink);
            println!("[32/64] drop(_tip)"); drop(_tip);
            println!("[32/64] drop(tip_ex)"); drop(tip_ex);
            println!("[32/64] drop(factory)"); drop(factory);
        }
        println!("[32/64] COM refs dropped! Calling DllCanUnloadNow...");

        // All COM interfaces dropped -> DllCanUnloadNow MUST return S_OK (zero ref leaks!)
        let unload_hr = can_unload();
        println!("[32/64] DllCanUnloadNow={unload_hr:?}! Calling FreeLibrary...");
        assert_eq!(unload_hr, S_OK, "COM reference leak detected! DllCanUnloadNow returned {unload_hr:?}");
        let _ = FreeLibrary(hmod);
        println!("[32/64] FreeLibrary OK! Calling CoUninitialize...");
        CoUninitialize();
        println!("[32/64] CoUninitialize OK!");
    }
    println!("[E2E] PASS: Real ime_tsf.dll COM + ITfThreadMgr lifecycle + zero COM leaks verified!");

    drop(pipe);
    drop(daemon_guard);
}
