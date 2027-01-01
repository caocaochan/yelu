//! Compact, zero-dependency binary IPC protocol between the thin in-process
//! Windows TSF DLL (`ime-tsf.dll`) and the persistent out-of-process daemon
//! (`ime-daemon.exe`) over a Windows Named Pipe.

use std::io::{self, Read, Write};

pub const PROTOCOL_VERSION: u16 = 3;
pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\CustomZhEnImeV1";
pub const APP_NAME: &str = "Yelu";
pub const IME_DISPLAY_NAME: &str = "夜录 (Yelu) 中文输入法";

/// Per-Windows-session Named Pipe path so Fast User Switching / multi-session RDP users
/// are strictly isolated from each other's keystrokes, personal memory, and popups.
pub fn session_pipe_name(ts_session_id: u32) -> String {
    format!(r"\\.\pipe\YeluImeV3_S{ts_session_id}")
}

/// Return the current process's Windows Terminal Services session ID (0 on non-Windows).
pub fn current_ts_session_id() -> u32 {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcessId() -> u32;
            fn ProcessIdToSessionId(dw_process_id: u32, p_session_id: *mut u32) -> i32;
        }
        let mut sid = 0u32;
        let pid = unsafe { GetCurrentProcessId() };
        if unsafe { ProcessIdToSessionId(pid, &mut sid) } != 0 {
            sid
        } else {
            0
        }
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// Convenience helper returning the session-scoped Named Pipe path for the current process.
pub fn current_session_pipe_name() -> String {
    session_pipe_name(current_ts_session_id())
}

/// Private window message (`WM_APP + 0x41`) posted by `ime-daemon.exe` to a session's
/// UIPI-whitelisted `HWND_MESSAGE` callback window in `ime-tsf.dll` when the user clicks
/// a candidate pill in the popup (bypassing `SendInput` UIPI blocks & `uXXXX` hex collisions).
pub const WM_YELU_SELECT_CANDIDATE: u32 = 0x8041;

/// Shared COM Class ID for `ime-tsf.dll` (`{7A4C8E12-5B21-4D9A-9F3E-6C1D8E2B4A01}`).
pub const CLSID_TIP_STR: &str = "{7A4C8E12-5B21-4D9A-9F3E-6C1D8E2B4A01}";
pub const CLSID_TIP_U128: u128 = 0x7A4C8E12_5B21_4D9A_9F3E_6C1D8E2B4A01;

/// Shared TSF Language Profile GUID (`{7A4C8E12-5B21-4D9A-9F3E-6C1D8E2B4A02}`).
pub const GUID_PROFILE_STR: &str = "{7A4C8E12-5B21-4D9A-9F3E-6C1D8E2B4A02}";
pub const GUID_PROFILE_U128: u128 = 0x7A4C8E12_5B21_4D9A_9F3E_6C1D8E2B4A02;

/// Simplified Chinese (PRC) LANGID (`0x0804`).
pub const LANGID_ZH_CN: u16 = 0x0804;

/// Format string for `input.dll!InstallLayoutOrTip`.
pub const INSTALL_LAYOUT_TIP_STR: &str =
    "0804:{7A4C8E12-5B21-4D9A-9F3E-6C1D8E2B4A01}{7A4C8E12-5B21-4D9A-9F3E-6C1D8E2B4A02}";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MessageKind {
    Ping = 1,
    Pong = 2,
    FocusChanged = 3,
    KeyEvent = 4,
    CaretRect = 5,
    UiState = 6,
    CommitText = 7,
    ResetSession = 8,
    ShowMenu = 9,
    SurroundingText = 10,
    RegisterCallbackHwnd = 11,
    SelectCandidate = 12,
    QueryConfig = 13,
    ToggleSmartPunct = 14,
    ShowModeHud = 15,
    Config = 16,
    OpenSettings = 17,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientRequest {
    Ping,
    FocusChanged {
        session_id: u64,
        process_name: String,
        is_password_field: bool,
    },
    KeyEvent {
        session_id: u64,
        vk_code: u16,
        ch: Option<char>,
        modifiers: u8,
    },
    CaretRect {
        session_id: u64,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },
    ResetSession {
        session_id: u64,
    },
    ShowMenu {
        x: i32,
        y: i32,
    },
    SurroundingText {
        session_id: u64,
        text_before_caret: String,
    },
    RegisterCallbackHwnd {
        session_id: u64,
        hwnd: u64,
    },
    SelectCandidate {
        session_id: u64,
        index: u8,
    },
    QueryConfig,
    ToggleSmartPunct {
        session_id: u64,
    },
    ShowModeHud {
        session_id: u64,
        label: String,
    },
    OpenSettings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateView {
    pub text: String,
    pub hint: String,
    pub is_prediction: bool,
    pub is_english: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonResponse {
    Pong,
    Config {
        smart_punctuation: bool,
        shift_toggle: bool,
        default_en_in_code: bool,
        auto_english_for_app: bool,
        inline_preview: bool,
    },
    Action {
        consumed: bool,
        commit_text: Option<String>,
        preedit: String,
        preedit_cursor_chars: u32,
        inline_text: Option<String>,
        ghost_preview: Option<String>,
        prediction_mode: bool,
        smart_punctuation: bool,
        candidates: Vec<CandidateView>,
    },
}

fn write_str<W: Write>(w: &mut W, s: &str) -> io::Result<()> {
    let bytes = s.as_bytes();
    let len = u32::try_from(bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "string too large"))?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(bytes)
}

fn read_str<R: Read>(r: &mut R) -> io::Result<String> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > 1024 * 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "string exceeds limit"));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

impl ClientRequest {
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let mut payload = Vec::with_capacity(64);
        match self {
            ClientRequest::Ping => payload.push(MessageKind::Ping as u8),
            ClientRequest::FocusChanged {
                session_id,
                process_name,
                is_password_field,
            } => {
                payload.push(MessageKind::FocusChanged as u8);
                payload.extend_from_slice(&session_id.to_le_bytes());
                payload.push(u8::from(*is_password_field));
                write_str(&mut payload, process_name)?;
            }
            ClientRequest::KeyEvent {
                session_id,
                vk_code,
                ch,
                modifiers,
            } => {
                payload.push(MessageKind::KeyEvent as u8);
                payload.extend_from_slice(&session_id.to_le_bytes());
                payload.extend_from_slice(&vk_code.to_le_bytes());
                payload.extend_from_slice(&ch.map_or(0u32, |c| c as u32).to_le_bytes());
                payload.push(*modifiers);
            }
            ClientRequest::CaretRect {
                session_id,
                x,
                y,
                width,
                height,
            } => {
                payload.push(MessageKind::CaretRect as u8);
                payload.extend_from_slice(&session_id.to_le_bytes());
                payload.extend_from_slice(&x.to_le_bytes());
                payload.extend_from_slice(&y.to_le_bytes());
                payload.extend_from_slice(&width.to_le_bytes());
                payload.extend_from_slice(&height.to_le_bytes());
            }
            ClientRequest::ResetSession { session_id } => {
                payload.push(MessageKind::ResetSession as u8);
                payload.extend_from_slice(&session_id.to_le_bytes());
            }
            ClientRequest::ShowMenu { x, y } => {
                payload.push(MessageKind::ShowMenu as u8);
                payload.extend_from_slice(&x.to_le_bytes());
                payload.extend_from_slice(&y.to_le_bytes());
            }
            ClientRequest::SurroundingText {
                session_id,
                text_before_caret,
            } => {
                payload.push(MessageKind::SurroundingText as u8);
                payload.extend_from_slice(&session_id.to_le_bytes());
                write_str(&mut payload, text_before_caret)?;
            }
            ClientRequest::RegisterCallbackHwnd { session_id, hwnd } => {
                payload.push(MessageKind::RegisterCallbackHwnd as u8);
                payload.extend_from_slice(&session_id.to_le_bytes());
                payload.extend_from_slice(&hwnd.to_le_bytes());
            }
            ClientRequest::SelectCandidate { session_id, index } => {
                payload.push(MessageKind::SelectCandidate as u8);
                payload.extend_from_slice(&session_id.to_le_bytes());
                payload.push(*index);
            }
            ClientRequest::QueryConfig => {
                payload.push(MessageKind::QueryConfig as u8);
            }
            ClientRequest::ToggleSmartPunct { session_id } => {
                payload.push(MessageKind::ToggleSmartPunct as u8);
                payload.extend_from_slice(&session_id.to_le_bytes());
            }
            ClientRequest::ShowModeHud { session_id, label } => {
                payload.push(MessageKind::ShowModeHud as u8);
                payload.extend_from_slice(&session_id.to_le_bytes());
                write_str(&mut payload, label)?;
            }
            ClientRequest::OpenSettings => {
                payload.push(MessageKind::OpenSettings as u8);
            }
        }

        let mut frame = Vec::with_capacity(6 + payload.len());
        frame.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(&payload);
        Ok(frame)
    }

    pub fn decode<R: Read>(r: &mut R) -> io::Result<Self> {
        let mut header = [0u8; 6];
        r.read_exact(&mut header)?;
        let version = u16::from_le_bytes([header[0], header[1]]);
        if version != PROTOCOL_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported IPC protocol version {version}"),
            ));
        }
        let len = u32::from_le_bytes([header[2], header[3], header[4], header[5]]) as usize;
        if len == 0 || len > 4 * 1024 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid frame size"));
        }
        let mut buf = vec![0u8; len];
        r.read_exact(&mut buf)?;
        let mut cur = io::Cursor::new(buf);
        let mut tag = [0u8; 1];
        cur.read_exact(&mut tag)?;
        match tag[0] {
            1 => Ok(ClientRequest::Ping),
            3 => {
                let mut sid = [0u8; 8];
                let mut pw = [0u8; 1];
                cur.read_exact(&mut sid)?;
                cur.read_exact(&mut pw)?;
                let process_name = read_str(&mut cur)?;
                Ok(ClientRequest::FocusChanged {
                    session_id: u64::from_le_bytes(sid),
                    process_name,
                    is_password_field: pw[0] != 0,
                })
            }
            4 => {
                let mut sid = [0u8; 8];
                let mut vk = [0u8; 2];
                let mut ch_u32 = [0u8; 4];
                let mut mods = [0u8; 1];
                cur.read_exact(&mut sid)?;
                cur.read_exact(&mut vk)?;
                cur.read_exact(&mut ch_u32)?;
                cur.read_exact(&mut mods)?;
                let raw_ch = u32::from_le_bytes(ch_u32);
                let ch = if raw_ch == 0 { None } else { char::from_u32(raw_ch) };
                Ok(ClientRequest::KeyEvent {
                    session_id: u64::from_le_bytes(sid),
                    vk_code: u16::from_le_bytes(vk),
                    ch,
                    modifiers: mods[0],
                })
            }
            5 => {
                let mut sid = [0u8; 8];
                let mut rect = [0u8; 16];
                cur.read_exact(&mut sid)?;
                cur.read_exact(&mut rect)?;
                Ok(ClientRequest::CaretRect {
                    session_id: u64::from_le_bytes(sid),
                    x: i32::from_le_bytes(rect[0..4].try_into().unwrap()),
                    y: i32::from_le_bytes(rect[4..8].try_into().unwrap()),
                    width: i32::from_le_bytes(rect[8..12].try_into().unwrap()),
                    height: i32::from_le_bytes(rect[12..16].try_into().unwrap()),
                })
            }
            8 => {
                let mut sid = [0u8; 8];
                cur.read_exact(&mut sid)?;
                Ok(ClientRequest::ResetSession {
                    session_id: u64::from_le_bytes(sid),
                })
            }
            9 => {
                let mut pt = [0u8; 8];
                cur.read_exact(&mut pt)?;
                Ok(ClientRequest::ShowMenu {
                    x: i32::from_le_bytes(pt[0..4].try_into().unwrap()),
                    y: i32::from_le_bytes(pt[4..8].try_into().unwrap()),
                })
            }
            10 => {
                let mut sid = [0u8; 8];
                cur.read_exact(&mut sid)?;
                let text_before_caret = read_str(&mut cur)?;
                Ok(ClientRequest::SurroundingText {
                    session_id: u64::from_le_bytes(sid),
                    text_before_caret,
                })
            }
            11 => {
                let mut sid = [0u8; 8];
                let mut hwnd = [0u8; 8];
                cur.read_exact(&mut sid)?;
                cur.read_exact(&mut hwnd)?;
                Ok(ClientRequest::RegisterCallbackHwnd {
                    session_id: u64::from_le_bytes(sid),
                    hwnd: u64::from_le_bytes(hwnd),
                })
            }
            12 => {
                let mut sid = [0u8; 8];
                let mut idx = [0u8; 1];
                cur.read_exact(&mut sid)?;
                cur.read_exact(&mut idx)?;
                Ok(ClientRequest::SelectCandidate {
                    session_id: u64::from_le_bytes(sid),
                    index: idx[0],
                })
            }
            13 => Ok(ClientRequest::QueryConfig),
            14 => {
                let mut sid = [0u8; 8];
                cur.read_exact(&mut sid)?;
                Ok(ClientRequest::ToggleSmartPunct {
                    session_id: u64::from_le_bytes(sid),
                })
            }
            15 => {
                let mut sid = [0u8; 8];
                cur.read_exact(&mut sid)?;
                let label = read_str(&mut cur)?;
                Ok(ClientRequest::ShowModeHud {
                    session_id: u64::from_le_bytes(sid),
                    label,
                })
            }
            17 => Ok(ClientRequest::OpenSettings),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown request tag {other}"),
            )),
        }
    }
}

impl DaemonResponse {
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let mut payload = Vec::with_capacity(128);
        match self {
            DaemonResponse::Pong => payload.push(MessageKind::Pong as u8),
            DaemonResponse::Config {
                smart_punctuation,
                shift_toggle,
                default_en_in_code,
                auto_english_for_app,
                inline_preview,
            } => {
                payload.push(MessageKind::Config as u8);
                let flags = u8::from(*smart_punctuation)
                    | (u8::from(*shift_toggle) << 1)
                    | (u8::from(*default_en_in_code) << 2)
                    | (u8::from(*auto_english_for_app) << 3)
                    | (u8::from(*inline_preview) << 4);
                payload.push(flags);
            }
            DaemonResponse::Action {
                consumed,
                commit_text,
                preedit,
                preedit_cursor_chars,
                inline_text,
                ghost_preview,
                prediction_mode,
                smart_punctuation,
                candidates,
            } => {
                payload.push(MessageKind::UiState as u8);
                let flags = (u8::from(*consumed))
                    | (u8::from(commit_text.is_some()) << 1)
                    | (u8::from(ghost_preview.is_some()) << 2)
                    | (u8::from(*prediction_mode) << 3)
                    | (u8::from(*smart_punctuation) << 4)
                    | (u8::from(inline_text.is_some()) << 5);
                payload.push(flags);
                if let Some(commit) = commit_text {
                    write_str(&mut payload, commit)?;
                }
                write_str(&mut payload, preedit)?;
                payload.extend_from_slice(&preedit_cursor_chars.to_le_bytes());
                if let Some(inline) = inline_text {
                    write_str(&mut payload, inline)?;
                }
                if let Some(ghost) = ghost_preview {
                    write_str(&mut payload, ghost)?;
                }
                payload.extend_from_slice(&(candidates.len() as u16).to_le_bytes());
                for c in candidates {
                    let cflags = u8::from(c.is_prediction) | (u8::from(c.is_english) << 1);
                    payload.push(cflags);
                    write_str(&mut payload, &c.text)?;
                    write_str(&mut payload, &c.hint)?;
                }
            }
        }

        let mut frame = Vec::with_capacity(6 + payload.len());
        frame.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(&payload);
        Ok(frame)
    }

    pub fn decode<R: Read>(r: &mut R) -> io::Result<Self> {
        let mut header = [0u8; 6];
        r.read_exact(&mut header)?;
        let version = u16::from_le_bytes([header[0], header[1]]);
        if version != PROTOCOL_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported IPC protocol version {version}"),
            ));
        }
        let len = u32::from_le_bytes([header[2], header[3], header[4], header[5]]) as usize;
        if len == 0 || len > 4 * 1024 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid frame size"));
        }
        let mut buf = vec![0u8; len];
        r.read_exact(&mut buf)?;
        let mut cur = io::Cursor::new(buf);
        let mut tag = [0u8; 1];
        cur.read_exact(&mut tag)?;
        match tag[0] {
            2 => Ok(DaemonResponse::Pong),
            16 => {
                let mut flags = [0u8; 1];
                cur.read_exact(&mut flags)?;
                let f = flags[0];
                Ok(DaemonResponse::Config {
                    smart_punctuation: (f & 1) != 0,
                    shift_toggle: (f & 2) != 0,
                    default_en_in_code: (f & 4) != 0,
                    auto_english_for_app: (f & 8) != 0,
                    inline_preview: (f & 16) != 0,
                })
            }
            6 => {
                let mut flags = [0u8; 1];
                cur.read_exact(&mut flags)?;
                let f = flags[0];
                let consumed = (f & 1) != 0;
                let has_commit = (f & 2) != 0;
                let has_ghost = (f & 4) != 0;
                let prediction_mode = (f & 8) != 0;
                let smart_punctuation = (f & 16) != 0;
                let has_inline = (f & 32) != 0;
                let commit_text = if has_commit {
                    Some(read_str(&mut cur)?)
                } else {
                    None
                };
                let preedit = read_str(&mut cur)?;
                let mut cur_buf = [0u8; 4];
                cur.read_exact(&mut cur_buf)?;
                let preedit_cursor_chars = u32::from_le_bytes(cur_buf);
                let inline_text = if has_inline {
                    Some(read_str(&mut cur)?)
                } else {
                    None
                };
                let ghost_preview = if has_ghost {
                    Some(read_str(&mut cur)?)
                } else {
                    None
                };
                let mut count_buf = [0u8; 2];
                cur.read_exact(&mut count_buf)?;
                let count = u16::from_le_bytes(count_buf) as usize;
                let mut candidates = Vec::with_capacity(count);
                for _ in 0..count {
                    let mut cflags = [0u8; 1];
                    cur.read_exact(&mut cflags)?;
                    let text = read_str(&mut cur)?;
                    let hint = read_str(&mut cur)?;
                    candidates.push(CandidateView {
                        text,
                        hint,
                        is_prediction: (cflags[0] & 1) != 0,
                        is_english: (cflags[0] & 2) != 0,
                    });
                }
                Ok(DaemonResponse::Action {
                    consumed,
                    commit_text,
                    preedit,
                    preedit_cursor_chars,
                    inline_text,
                    ghost_preview,
                    prediction_mode,
                    smart_punctuation,
                    candidates,
                })
            }
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown response tag {other}"),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_key_event() {
        let req = ClientRequest::KeyEvent {
            session_id: 42,
            vk_code: 0x41,
            ch: Some('a'),
            modifiers: 0,
        };
        let bytes = req.encode().unwrap();
        let decoded = ClientRequest::decode(&mut io::Cursor::new(bytes)).unwrap();
        assert_eq!(req, decoded);

        let menu = ClientRequest::ShowMenu { x: 1840, y: 1050 };
        let mbytes = menu.encode().unwrap();
        let mdec = ClientRequest::decode(&mut io::Cursor::new(mbytes)).unwrap();
        assert_eq!(menu, mdec);

        let sur = ClientRequest::SurroundingText {
            session_id: 99,
            text_before_caret: "我们明天去".into(),
        };
        let sbytes = sur.encode().unwrap();
        let sdec = ClientRequest::decode(&mut io::Cursor::new(sbytes)).unwrap();
        assert_eq!(sur, sdec);

        let reg = ClientRequest::RegisterCallbackHwnd {
            session_id: 99,
            hwnd: 0x0012_3456,
        };
        assert_eq!(
            reg,
            ClientRequest::decode(&mut io::Cursor::new(reg.encode().unwrap())).unwrap()
        );

        let sel = ClientRequest::SelectCandidate {
            session_id: 99,
            index: 2,
        };
        assert_eq!(
            sel,
            ClientRequest::decode(&mut io::Cursor::new(sel.encode().unwrap())).unwrap()
        );

        let qcfg = ClientRequest::QueryConfig;
        assert_eq!(
            qcfg,
            ClientRequest::decode(&mut io::Cursor::new(qcfg.encode().unwrap())).unwrap()
        );
        let tsp = ClientRequest::ToggleSmartPunct { session_id: 99 };
        assert_eq!(
            tsp,
            ClientRequest::decode(&mut io::Cursor::new(tsp.encode().unwrap())).unwrap()
        );
        let hud = ClientRequest::ShowModeHud {
            session_id: 99,
            label: "中".into(),
        };
        assert_eq!(
            hud,
            ClientRequest::decode(&mut io::Cursor::new(hud.encode().unwrap())).unwrap()
        );
        let os = ClientRequest::OpenSettings;
        assert_eq!(
            os,
            ClientRequest::decode(&mut io::Cursor::new(os.encode().unwrap())).unwrap()
        );
        assert_eq!(session_pipe_name(2), r"\\.\pipe\YeluImeV3_S2");
    }

    #[test]
    fn roundtrip_action_response() {
        let resp = DaemonResponse::Action {
            consumed: true,
            commit_text: Some("你好".into()),
            preedit: "wo'men".into(),
            preedit_cursor_chars: 3,
            inline_text: Some("我们".into()),
            ghost_preview: Some("吗".into()),
            prediction_mode: true,
            smart_punctuation: true,
            candidates: vec![CandidateView {
                text: "吗".into(),
                hint: "联想".into(),
                is_prediction: true,
                is_english: false,
            }],
        };
        let bytes = resp.encode().unwrap();
        let decoded = DaemonResponse::decode(&mut io::Cursor::new(bytes)).unwrap();
        assert_eq!(resp, decoded);

        let cfg = DaemonResponse::Config {
            smart_punctuation: false,
            shift_toggle: true,
            default_en_in_code: true,
            auto_english_for_app: true,
            inline_preview: true,
        };
        assert_eq!(
            cfg,
            DaemonResponse::decode(&mut io::Cursor::new(cfg.encode().unwrap())).unwrap()
        );
    }
}
