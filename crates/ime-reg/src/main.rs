//! Professional Windows TSF Registration & Unregistration Helper (`ime-reg.exe`).
//!
//! Invoked by the Inno Setup installer (or manually as Admin) to:
//! 1. Register COM InprocServer32 for both 64-bit (`HKLM64`) and 32-bit WoW64 (`HKLM32`) DLLs.
//! 2. Register the TSF Language Profile (`0x0804` Simplified Chinese) & all 7 Windows 11 TSF
//!    capability categories (including UWP/AppContainer Immersive, COM-less, SecureMode, and
//!    InputModeCompartment).
//! 3. Enable and activate LingType inside the logged-in user's Windows 11 Language Bar (`Win + Space`)
//!    via `InstallLayoutOrTip`, `EnableLanguageProfile`, and `ActivateProfile(..., TF_IPPMF_FORSESSION)`.

use std::env;
use std::path::PathBuf;

use ime_ipc::{
    CLSID_TIP_STR, CLSID_TIP_U128, GUID_PROFILE_STR, GUID_PROFILE_U128, IME_DISPLAY_NAME,
    INSTALL_LAYOUT_TIP_STR, LANGID_ZH_CN,
};
use windows::core::{s, w, GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, FreeLibrary, BOOL, HANDLE};
use windows::Win32::Security::{
    AdjustTokenPrivileges, DuplicateTokenEx, LookupPrivilegeValueW, SecurityImpersonation,
    TokenPrimary, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES,
    TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyExW, RegDeleteTreeW, RegOpenKeyExW, RegSetValueExW,
    HKEY_LOCAL_MACHINE, KEY_WOW64_32KEY, KEY_WOW64_64KEY, KEY_WRITE, REG_DWORD,
    REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS, REG_SZ,
};
use windows::Win32::System::Threading::{
    CreateProcessWithTokenW, GetCurrentProcess, OpenProcess, OpenProcessToken,
    WaitForSingleObject, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, LOGON_WITH_PROFILE,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::HKL;
use windows::Win32::UI::TextServices::{
    CLSID_TF_CategoryMgr, CLSID_TF_InputProcessorProfiles, GUID_TFCAT_DISPLAYATTRIBUTEPROVIDER,
    GUID_TFCAT_TIPCAP_COMLESS, GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT,
    GUID_TFCAT_TIPCAP_INPUTMODECOMPARTMENT, GUID_TFCAT_TIPCAP_SECUREMODE,
    GUID_TFCAT_TIPCAP_SYSTRAYSUPPORT, GUID_TFCAT_TIPCAP_UIELEMENTENABLED, GUID_TFCAT_TIP_KEYBOARD,
    ITfCategoryMgr, ITfInputProcessorProfileMgr, ITfInputProcessorProfiles, ITfTextInputProcessor,
    ITfTextInputProcessorEx, TF_IPPMF_DONTCARECURRENTINPUTLANGUAGE, TF_IPPMF_FORSESSION,
};
use windows::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId};

const ILOT_UNINSTALL: u32 = 0x0000_0001;

const TSF_CATEGORIES: [GUID; 8] = [
    GUID_TFCAT_TIP_KEYBOARD,
    GUID_TFCAT_DISPLAYATTRIBUTEPROVIDER,
    GUID_TFCAT_TIPCAP_SECUREMODE,
    GUID_TFCAT_TIPCAP_UIELEMENTENABLED,
    GUID_TFCAT_TIPCAP_INPUTMODECOMPARTMENT,
    GUID_TFCAT_TIPCAP_COMLESS,
    GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT,
    GUID_TFCAT_TIPCAP_SYSTRAYSUPPORT,
];

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage:");
        eprintln!("  ime-reg install --dll64 <path> [--dll32 <path>] [--icon <path>]");
        eprintln!("  ime-reg activate-user");
        eprintln!("  ime-reg deactivate-user");
        eprintln!("  ime-reg diagnose");
        eprintln!("  ime-reg uninstall");
        std::process::exit(2);
    }

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let result = match args[1].as_str() {
        "install" => {
            let dll64 = flag(&args, "--dll64").map(PathBuf::from);
            let dll32 = flag(&args, "--dll32").map(PathBuf::from);
            let icon = flag(&args, "--icon").map(PathBuf::from);
            install(dll64.as_deref(), dll32.as_deref(), icon.as_deref())
        }
        "activate-user" => activate_user(),
        "launch-desktop" => {
            let mut rest = &args[2..];
            let wait = if rest.first().map(String::as_str) == Some("--wait") {
                rest = &rest[1..];
                true
            } else {
                false
            };
            if let Some(exe) = rest.first() {
                launch_as_desktop_user(exe, &rest[1..], wait)
            } else {
                eprintln!("Usage: ime-reg launch-desktop [--wait] <exe> [args...]");
                std::process::exit(2);
            }
        }
        "deactivate-user" => {
            // Deactivate in BOTH current (possibly elevated Admin) HKCU AND logged-in desktop user's HKCU!
    call_install_layout_or_tip(INSTALL_LAYOUT_TIP_STR, ILOT_UNINSTALL);
    if let Ok(exe) = env::current_exe() {
        if let Some(exe_s) = exe.to_str() {
            let _ = launch_as_desktop_user(exe_s, &["deactivate-user".to_string()], true);
        }
    }
            Ok(())
        }
        "diagnose" => diagnose(),
        "uninstall" => uninstall(),
        other => {
            eprintln!("Unknown command `{other}`");
            std::process::exit(2);
        }
    };

    unsafe {
        CoUninitialize();
    }

    if let Err(e) = result {
        eprintln!("[ime-reg] ERROR: {e}");
        std::process::exit(1);
    }
    println!("[ime-reg] Success.");
}

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(|s| s.as_str())
}

fn install(
    dll64: Option<&std::path::Path>,
    dll32: Option<&std::path::Path>,
    icon: Option<&std::path::Path>,
) -> windows::core::Result<()> {
    let clsid = GUID::from_u128(CLSID_TIP_U128);
    let profile = GUID::from_u128(GUID_PROFILE_U128);

    if let Some(p64) = dll64 {
        register_com_server(p64, KEY_WOW64_64KEY.0)?;
        println!("[ime-reg] Registered 64-bit COM server -> {}", p64.display());
    }
    if let Some(p32) = dll32 {
        register_com_server(p32, KEY_WOW64_32KEY.0)?;
        println!("[ime-reg] Registered 32-bit WoW64 COM server -> {}", p32.display());
    } else {
        unregister_com_server(KEY_WOW64_32KEY.0);
    }

    // Register TIP CLSID first via ITfInputProcessorProfiles::Register (official TSF requirement)
    if let Ok(profiles) = unsafe {
        CoCreateInstance::<_, ITfInputProcessorProfiles>(
            &CLSID_TF_InputProcessorProfiles,
            None,
            CLSCTX_INPROC_SERVER,
        )
    } {
        let _ = unsafe { profiles.Register(&clsid) };
    }

    // Register TSF Language Profile (0x0804 Simplified Chinese)
    let prof_mgr: ITfInputProcessorProfileMgr =
        unsafe { CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)? };
    let desc: Vec<u16> = IME_DISPLAY_NAME.encode_utf16().collect();
    let icon_path_w: Vec<u16> = icon
        .and_then(|p| p.to_str())
        .unwrap_or("")
        .encode_utf16()
        .collect();

    unsafe {
        prof_mgr.RegisterProfile(
            &clsid,
            LANGID_ZH_CN,
            &profile,
            &desc,
            &icon_path_w,
            0,
            HKL::default(),
            0,
            true,
            0,
        )?;
    }

    // `RegisterProfile` does not overwrite an existing profile's Description / IconFile on upgrade
    // (leaving legacy "LingType 灵打中文输入法" or empty IconFile stuck in Windows Win+Space!).
    // Explicitly sync Description, IconFile, and IconIndex in HKLM CTF TIP registry keys!
    let profile_subkey = format!(
        r"SOFTWARE\Microsoft\CTF\TIP\{CLSID_TIP_STR}\LanguageProfile\0x{LANGID_ZH_CN:08X}\{GUID_PROFILE_STR}"
    );
    let icon_str = icon.and_then(|p| p.to_str()).unwrap_or("");
    for wow in [KEY_WOW64_64KEY.0, KEY_WOW64_32KEY.0] {
        let _ = set_reg_sz(&profile_subkey, Some("Description"), IME_DISPLAY_NAME, wow);
        let _ = set_reg_sz(&profile_subkey, Some("IconFile"), icon_str, wow);
        let _ = set_reg_dword(&profile_subkey, "IconIndex", 0, wow);
    }

    // Register all 7 Windows 11 TSF capabilities (Immersive/UWP, COM-less, SecureMode, InputModeCompartment, etc.)
    let cat_mgr: ITfCategoryMgr =
        unsafe { CoCreateInstance(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER)? };
    for cat in TSF_CATEGORIES {
        unsafe {
            cat_mgr.RegisterCategory(&clsid, &cat, &clsid)?;
        }
    }

    call_install_layout_or_tip(INSTALL_LAYOUT_TIP_STR, 0);
    println!("[ime-reg] Registered system TIP & all 7 Windows 11 TSF categories.");
    Ok(())
}

/// Run as the logged-in (non-elevated) user to enable and activate LingType inside
/// the current user's Windows 11 Language Bar (`Win + Space`).
fn activate_user() -> windows::core::Result<()> {
    let clsid = GUID::from_u128(CLSID_TIP_U128);
    let profile = GUID::from_u128(GUID_PROFILE_U128);

    // 1. Add to user's Win + Space language list
    call_install_layout_or_tip(INSTALL_LAYOUT_TIP_STR, 0);

    // 2. Explicitly enable the profile in HKCU\SOFTWARE\Microsoft\CTF\TIP\{CLSID}\...
    if let Ok(profiles) = unsafe {
        CoCreateInstance::<_, ITfInputProcessorProfiles>(
            &CLSID_TF_InputProcessorProfiles,
            None,
            CLSCTX_INPROC_SERVER,
        )
    } {
        let _ = unsafe { profiles.EnableLanguageProfile(&clsid, LANGID_ZH_CN, &profile, true) };
    }

    // 3. Activate LingType for the current desktop session (using proper FORSESSION | DONTCARECURRENTINPUTLANGUAGE!)
    if let Ok(prof_mgr) = unsafe {
        CoCreateInstance::<_, ITfInputProcessorProfileMgr>(
            &CLSID_TF_InputProcessorProfiles,
            None,
            CLSCTX_INPROC_SERVER,
        )
    } {
        let _ = unsafe {
            prof_mgr.ActivateProfile(
                1, // TF_PROFILETYPE_INPUTPROCESSOR
                LANGID_ZH_CN,
                &clsid,
                &profile,
                HKL::default(),
                TF_IPPMF_FORSESSION | TF_IPPMF_DONTCARECURRENTINPUTLANGUAGE,
            )
        };
    }
    println!("[ime-reg] Enabled & activated 夜录 (Yelu) in current user's Win + Space language bar.");
    Ok(())
}

/// Best-effort enable a privilege (e.g. `SeDebugPrivilege`) on the current elevated process token
/// so `OpenProcess` / `OpenProcessToken` can access a different logged-in user's `explorer.exe`.
unsafe fn enable_privilege(name: PCWSTR) {
    let mut cur_tok = HANDLE::default();
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut cur_tok,
        )
    }
    .is_err()
    {
        return;
    }
    let mut luid = windows::Win32::Foundation::LUID::default();
    if unsafe { LookupPrivilegeValueW(PCWSTR::null(), name, &mut luid) }.is_ok() {
        let tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        let _ = unsafe { AdjustTokenPrivileges(cur_tok, false, Some(&tp), 0, None, None) };
    }
    let _ = unsafe { CloseHandle(cur_tok) };
}

/// Launch an executable as the actual logged-in interactive desktop user (the owner of
/// `explorer.exe`'s shell window) from an elevated installer — works even when a standard user
/// authenticated UAC with a separate Administrator account!
fn launch_as_desktop_user(exe: &str, extra_args: &[String], wait: bool) -> windows::core::Result<()> {
    let mut cmdline = format!("\"{exe}\"");
    for a in extra_args {
        cmdline.push(' ');
        if a.contains(' ') {
            cmdline.push('"');
            cmdline.push_str(a);
            cmdline.push('"');
        } else {
            cmdline.push_str(a);
        }
    }

    unsafe {
        enable_privilege(w!("SeDebugPrivilege"));
        enable_privilege(w!("SeImpersonatePrivilege"));
        let shell_hwnd = GetShellWindow();
        if !shell_hwnd.0.is_null() {
            let mut shell_pid = 0u32;
            GetWindowThreadProcessId(shell_hwnd, Some(&mut shell_pid));
            if shell_pid != 0 {
                if let Ok(proc_h) =
                    OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, shell_pid)
                {
                    let mut shell_tok = HANDLE::default();
                    let ok_open = OpenProcessToken(
                        proc_h,
                        TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY,
                        &mut shell_tok,
                    );
                    let _ = CloseHandle(proc_h);
                    if ok_open.is_ok() {
                        let mut primary_tok = HANDLE::default();
                        let ok_dup = DuplicateTokenEx(
                            shell_tok,
                            TOKEN_ASSIGN_PRIMARY | TOKEN_DUPLICATE | TOKEN_QUERY,
                            None,
                            SecurityImpersonation,
                            TokenPrimary,
                            &mut primary_tok,
                        );
                        let _ = CloseHandle(shell_tok);
                        if ok_dup.is_ok() {
                            let mut cmd_wide: Vec<u16> =
                                cmdline.encode_utf16().chain(std::iter::once(0)).collect();
                            let cwd_wide: Option<Vec<u16>> = std::path::Path::new(exe)
                                .parent()
                                .and_then(|p| p.to_str())
                                .filter(|s| !s.is_empty())
                                .map(to_wide);
                            let cwd_ptr = cwd_wide
                                .as_ref()
                                .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
                            let si = STARTUPINFOW {
                                cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                                ..Default::default()
                            };
                            let mut pi = PROCESS_INFORMATION::default();
                            // Build the desktop user's REAL environment block (not the elevated Admin's!)
                            // so %APPDATA%, %LOCALAPPDATA%, and %USERPROFILE% point to the desktop user.
                            let mut env_block: *mut std::ffi::c_void = std::ptr::null_mut();
                            let has_env =
                                CreateEnvironmentBlock(&mut env_block, primary_tok, false).is_ok()
                                    && !env_block.is_null();
                            let mut flags = if wait {
                                CREATE_NO_WINDOW
                            } else {
                                Default::default()
                            };
                            if has_env {
                                flags |= CREATE_UNICODE_ENVIRONMENT;
                            }
                            let created = CreateProcessWithTokenW(
                                primary_tok,
                                LOGON_WITH_PROFILE,
                                PCWSTR::null(),
                                PWSTR(cmd_wide.as_mut_ptr()),
                                flags,
                                if has_env { Some(env_block as *const _) } else { None },
                                cwd_ptr,
                                &si,
                                &mut pi,
                            );
                            if has_env {
                                let _ = DestroyEnvironmentBlock(env_block);
                            }
                            let _ = CloseHandle(primary_tok);
                            if created.is_ok() {
                                if wait {
                                    let _ = WaitForSingleObject(pi.hProcess, 10_000);
                                }
                                let _ = CloseHandle(pi.hThread);
                                let _ = CloseHandle(pi.hProcess);
                                println!(
                                    "[ime-reg] Launched `{cmdline}` in logged-in desktop user's session (shell pid={shell_pid})."
                                );
                                return Ok(());
                            }
                        }
                    }
                }
            }
        }
    }

    // Fallback (already running directly as the desktop user without separate admin elevation)
    let mut cmd = std::process::Command::new(exe);
    cmd.args(extra_args);
    if wait {
        let _ = cmd.status();
    } else {
        let _ = cmd.spawn();
    }
    Ok(())
}

fn diagnose() -> windows::core::Result<()> {
    let clsid = GUID::from_u128(CLSID_TIP_U128);
    let profile = GUID::from_u128(GUID_PROFILE_U128);
    println!("CLSID   = {clsid:?}");
    println!("Profile = {profile:?}");

    let c1: windows::core::Result<ITfTextInputProcessor> =
        unsafe { CoCreateInstance(&clsid, None, CLSCTX_INPROC_SERVER) };
    println!("CoCreateInstance(ITfTextInputProcessor)   = {:?}", c1.as_ref().map(|_| "OK"));
    let c2: windows::core::Result<ITfTextInputProcessorEx> =
        unsafe { CoCreateInstance(&clsid, None, CLSCTX_INPROC_SERVER) };
    println!("CoCreateInstance(ITfTextInputProcessorEx) = {:?}", c2.as_ref().map(|_| "OK"));

    let prof_mgr: ITfInputProcessorProfileMgr =
        unsafe { CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)? };

    if let Ok(en) = unsafe { prof_mgr.EnumProfiles(LANGID_ZH_CN) } {
        let mut buf = [Default::default(); 16];
        let mut fetched = 0u32;
        if unsafe { en.Next(&mut buf, &mut fetched) }.is_ok() {
            println!("EnumProfiles(0x0804) found {fetched} profiles:");
            for p in &buf[..fetched as usize] {
                println!(
                    "  type={} lang=0x{:04X} clsid={:?} prof={:?} caps=0x{:X} flags=0x{:X}",
                    p.dwProfileType, p.langid, p.clsid, p.guidProfile, p.dwCaps, p.dwFlags
                );
            }
        }
    }

    let mut cur_prof = Default::default();
    let cur = unsafe { prof_mgr.GetActiveProfile(&GUID_TFCAT_TIP_KEYBOARD, &mut cur_prof) };
    println!(
        "GetActiveProfile = {:?} -> clsid={:?} prof={:?} lang=0x{:04X}",
        cur, cur_prof.clsid, cur_prof.guidProfile, cur_prof.langid
    );
    Ok(())
}

fn uninstall() -> windows::core::Result<()> {
    let clsid = GUID::from_u128(CLSID_TIP_U128);
    let profile = GUID::from_u128(GUID_PROFILE_U128);

    // Deactivate in BOTH current (possibly elevated Admin) HKCU AND logged-in desktop user's HKCU!
    call_install_layout_or_tip(INSTALL_LAYOUT_TIP_STR, ILOT_UNINSTALL);
    if let Ok(exe) = env::current_exe() {
        if let Some(exe_s) = exe.to_str() {
            let _ = launch_as_desktop_user(exe_s, &["deactivate-user".to_string()], true);
        }
    }

    if let Ok(cat_mgr) =
        unsafe { CoCreateInstance::<_, ITfCategoryMgr>(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER) }
    {
        for cat in TSF_CATEGORIES {
            let _ = unsafe { cat_mgr.UnregisterCategory(&clsid, &cat, &clsid) };
        }
    }

    if let Ok(prof_mgr) = unsafe {
        CoCreateInstance::<_, ITfInputProcessorProfileMgr>(
            &CLSID_TF_InputProcessorProfiles,
            None,
            CLSCTX_INPROC_SERVER,
        )
    } {
        let _ = unsafe { prof_mgr.UnregisterProfile(&clsid, LANGID_ZH_CN, &profile, 0) };
    }

    if let Ok(profiles) = unsafe {
        CoCreateInstance::<_, ITfInputProcessorProfiles>(
            &CLSID_TF_InputProcessorProfiles,
            None,
            CLSCTX_INPROC_SERVER,
        )
    } {
        let _ = unsafe { profiles.Unregister(&clsid) };
    }

    unregister_com_server(KEY_WOW64_64KEY.0);
    unregister_com_server(KEY_WOW64_32KEY.0);
    println!("[ime-reg] Uninstalled TSF profile and cleaned up 64-bit/32-bit COM keys.");
    Ok(())
}

fn register_com_server(dll_path: &std::path::Path, wow_flag: u32) -> windows::core::Result<()> {
    let clsid_key = format!(r"SOFTWARE\Classes\CLSID\{CLSID_TIP_STR}");
    let inproc_key = format!(r"{clsid_key}\InprocServer32");

    set_reg_sz(&clsid_key, None, IME_DISPLAY_NAME, wow_flag)?;
    let dll_str = dll_path.to_string_lossy();
    set_reg_sz(&inproc_key, None, &dll_str, wow_flag)?;
    set_reg_sz(&inproc_key, Some("ThreadingModel"), "Apartment", wow_flag)?;
    Ok(())
}

fn unregister_com_server(wow_flag: u32) {
    // Open parent `SOFTWARE\Classes\CLSID` and remove both subtrees AND the CLSID key itself
    // so zero empty orphan CLSID keys remain in HKLM64 or HKLM32!
    let parent_w = to_wide(r"SOFTWARE\Classes\CLSID");
    let child_w = to_wide(CLSID_TIP_STR);
    let mut hparent = windows::Win32::System::Registry::HKEY::default();
    let res = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(parent_w.as_ptr()),
            0,
            REG_SAM_FLAGS(KEY_WRITE.0 | wow_flag),
            &mut hparent,
        )
    };
    if res.is_ok() {
        unsafe {
            let _ = RegDeleteTreeW(hparent, PCWSTR(child_w.as_ptr()));
            let _ = RegDeleteKeyExW(hparent, PCWSTR(child_w.as_ptr()), wow_flag, 0);
            let _ = RegCloseKey(hparent);
        }
    }
}

fn set_reg_sz(subkey: &str, name: Option<&str>, value: &str, wow_flag: u32) -> windows::core::Result<()> {
    let sub_w = to_wide(subkey);
    let mut hkey = windows::Win32::System::Registry::HKEY::default();
    unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(sub_w.as_ptr()),
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            windows::Win32::System::Registry::REG_SAM_FLAGS(KEY_WRITE.0 | wow_flag),
            None,
            &mut hkey,
            None,
        )
        .ok()?;
    }

    let name_w = name.map(to_wide);
    let val_w = to_wide(value);
    let val_bytes: &[u8] =
        unsafe { std::slice::from_raw_parts(val_w.as_ptr() as *const u8, val_w.len() * 2) };
    let res = unsafe {
        RegSetValueExW(
            hkey,
            name_w
                .as_ref()
                .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
            0,
            REG_SZ,
            Some(val_bytes),
        )
    };
    unsafe {
        let _ = windows::Win32::System::Registry::RegCloseKey(hkey);
    }
    res.ok()
}

fn set_reg_dword(subkey: &str, name: &str, value: u32, wow_flag: u32) -> windows::core::Result<()> {
    let sub_w = to_wide(subkey);
    let mut hkey = windows::Win32::System::Registry::HKEY::default();
    unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(sub_w.as_ptr()),
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            windows::Win32::System::Registry::REG_SAM_FLAGS(KEY_WRITE.0 | wow_flag),
            None,
            &mut hkey,
            None,
        )
        .ok()?;
    }

    let name_w = to_wide(name);
    let val_bytes = value.to_le_bytes();
    let res = unsafe {
        RegSetValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            0,
            REG_DWORD,
            Some(&val_bytes),
        )
    };
    unsafe {
        let _ = windows::Win32::System::Registry::RegCloseKey(hkey);
    }
    res.ok()
}

fn call_install_layout_or_tip(tip: &str, flags: u32) {
    type FnInstallLayoutOrTip = unsafe extern "system" fn(PCWSTR, u32) -> BOOL;
    let Ok(hmod) = (unsafe { LoadLibraryW(w!("input.dll")) }) else {
        return;
    };
    if let Some(proc_addr) = unsafe { GetProcAddress(hmod, s!("InstallLayoutOrTip")) } {
        let func: FnInstallLayoutOrTip = unsafe { std::mem::transmute(proc_addr) };
        let wide = to_wide(tip);
        let _ = unsafe { func(PCWSTR(wide.as_ptr()), flags) };
    }
    unsafe {
        let _ = FreeLibrary(hmod);
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
