//! Lightweight, UI-thread-safe Named Pipe client embedded inside `ime-tsf.dll`.
//!
//! Hardened against host-app freezes:
//! - Connects to a per-Windows-session pipe (`\\.\pipe\YeluImeV1_S<session_id>`)
//! - Uses overlapped I/O (`FILE_FLAG_OVERLAPPED`) with strict read/write timeouts so a
//!   stalled daemon can NEVER hang Chrome, VS Code, or Explorer's UI thread
//! - Applies an exponential backoff circuit breaker when daemon launch fails (e.g. inside
//!   AppContainer sandboxes) so keystrokes pass through with 0 ms delay instead of sleeping

use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use ime_ipc::{current_session_pipe_name, ClientRequest, DaemonResponse};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_IO_PENDING, ERROR_PIPE_BUSY, HANDLE, HMODULE, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Pipes::WaitNamedPipeW;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

const GENERIC_RW: u32 = 0x8000_0000 | 0x4000_0000; // GENERIC_READ | GENERIC_WRITE
const WRITE_TIMEOUT_MS: u32 = 150;
const READ_TIMEOUT_MS: u32 = 250;
const WAIT_PIPE_TIMEOUT_MS: u32 = 40;

pub struct PipeClient {
    handle: Option<HANDLE>,
    io_event: Option<HANDLE>,
    dll_module: Option<HMODULE>,
    pipe_name_wide: Vec<u16>,
    backoff_until: Option<Instant>,
    consecutive_failures: u32,
}

impl PipeClient {
    pub fn new(dll_module: Option<HMODULE>) -> Self {
        let name = current_session_pipe_name();
        let pipe_name_wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let io_event = unsafe { CreateEventW(None, true, false, None) }.ok();
        Self {
            handle: None,
            io_event,
            dll_module,
            pipe_name_wide,
            backoff_until: None,
            consecutive_failures: 0,
        }
    }

    pub fn send(&mut self, req: &ClientRequest) -> Option<DaemonResponse> {
        let frame = req.encode().ok()?;
        let had_existing = self.handle.is_some();
        for attempt in 0..2 {
            if self.handle.is_none() {
                if attempt == 0 {
                    if let Some(until) = self.backoff_until {
                        if Instant::now() < until {
                            return None;
                        }
                    }
                }
                if !self.connect() {
                    // Only attempt spawning daemon once per backoff window, and never sleep long
                    // on the host app's UI thread.
                    if self.consecutive_failures == 0 {
                        self.try_spawn_daemon();
                        for _ in 0..3 {
                            std::thread::sleep(Duration::from_millis(12));
                            if self.connect() {
                                break;
                            }
                        }
                    }
                    if self.handle.is_none() {
                        self.record_failure();
                        return None;
                    }
                }
            }
            let h = self.handle?;
            let ev = self.io_event?;
            if write_all_overlapped(h, ev, &frame, WRITE_TIMEOUT_MS).is_err() {
                self.disconnect();
                if attempt == 0 && had_existing {
                    continue;
                }
                self.record_failure();
                return None;
            }
            let mut reader = OverlappedReader {
                handle: h,
                event: ev,
                timeout_ms: READ_TIMEOUT_MS,
            };
            match DaemonResponse::decode(&mut reader) {
                Ok(resp) => {
                    self.consecutive_failures = 0;
                    self.backoff_until = None;
                    return Some(resp);
                }
                Err(_) => {
                    self.disconnect();
                    if attempt == 0 && had_existing {
                        continue;
                    }
                    self.record_failure();
                    return None;
                }
            }
        }
        None
    }

    fn record_failure(&mut self) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let delay_ms = match self.consecutive_failures {
            1 => 250,
            2 => 1000,
            _ => 3000,
        };
        self.backoff_until = Some(Instant::now() + Duration::from_millis(delay_ms));
    }

    fn connect(&mut self) -> bool {
        for attempt in 0..2 {
            let res = unsafe {
                CreateFileW(
                    PCWSTR(self.pipe_name_wide.as_ptr()),
                    GENERIC_RW,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    None,
                )
            };
            match res {
                Ok(h) if !h.is_invalid() => {
                    self.handle = Some(h);
                    self.consecutive_failures = 0;
                    self.backoff_until = None;
                    return true;
                }
                Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() && attempt == 0 => {
                    let _ = unsafe {
                        WaitNamedPipeW(PCWSTR(self.pipe_name_wide.as_ptr()), WAIT_PIPE_TIMEOUT_MS)
                    };
                }
                _ => return false,
            }
        }
        false
    }

    fn disconnect(&mut self) {
        if let Some(h) = self.handle.take() {
            unsafe {
                let _ = CancelIoEx(h, None);
                let _ = CloseHandle(h);
            }
        }
    }

    fn try_spawn_daemon(&self) {
        if let Some(dir) = self.dll_dir() {
            let daemon = dir.join("ime-daemon.exe");
            if daemon.exists() {
                let _ = Command::new(daemon).spawn();
            }
        }
    }

    fn dll_dir(&self) -> Option<PathBuf> {
        let hmod = self.dll_module?;
        let mut buf = [0u16; 512];
        let len = unsafe { GetModuleFileNameW(hmod, &mut buf) } as usize;
        if len == 0 {
            return None;
        }
        let s = String::from_utf16_lossy(&buf[..len]);
        PathBuf::from(s).parent().map(PathBuf::from)
    }
}

impl Drop for PipeClient {
    fn drop(&mut self) {
        self.disconnect();
        if let Some(ev) = self.io_event.take() {
            unsafe {
                let _ = CloseHandle(ev);
            }
        }
    }
}

struct OverlappedReader {
    handle: HANDLE,
    event: HANDLE,
    timeout_ms: u32,
}

impl io::Read for OverlappedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut ov = OVERLAPPED {
            hEvent: self.event,
            ..Default::default()
        };
        let mut n = 0u32;
        let res = unsafe { ReadFile(self.handle, Some(buf), Some(&mut n), Some(&mut ov)) };
        match res {
            Ok(()) => {
                if n > 0 {
                    Ok(n as usize)
                } else {
                    Err(io::Error::new(io::ErrorKind::UnexpectedEof, "pipe eof"))
                }
            }
            Err(_) => {
                let err = unsafe { GetLastError() };
                if err != ERROR_IO_PENDING {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe read failed"));
                }
                let wait = unsafe { WaitForSingleObject(self.event, self.timeout_ms) };
                if wait != WAIT_OBJECT_0 {
                    unsafe {
                        let _ = CancelIoEx(self.handle, Some(&ov));
                        let mut dummy = 0u32;
                        let _ = GetOverlappedResult(self.handle, &ov, &mut dummy, true);
                    }
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "pipe read timed out"));
                }
                let mut transferred = 0u32;
                unsafe { GetOverlappedResult(self.handle, &ov, &mut transferred, false) }
                    .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "overlapped read failed"))?;
                if transferred > 0 {
                    Ok(transferred as usize)
                } else {
                    Err(io::Error::new(io::ErrorKind::UnexpectedEof, "pipe eof"))
                }
            }
        }
    }
}

fn write_all_overlapped(handle: HANDLE, event: HANDLE, mut data: &[u8], timeout_ms: u32) -> io::Result<()> {
    while !data.is_empty() {
        let mut ov = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        let mut n = 0u32;
        let res = unsafe { WriteFile(handle, Some(data), Some(&mut n), Some(&mut ov)) };
        let written = match res {
            Ok(()) => n as usize,
            Err(_) => {
                let err = unsafe { GetLastError() };
                if err != ERROR_IO_PENDING {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe write failed"));
                }
                let wait = unsafe { WaitForSingleObject(event, timeout_ms) };
                if wait != WAIT_OBJECT_0 {
                    unsafe {
                        let _ = CancelIoEx(handle, Some(&ov));
                        let mut dummy = 0u32;
                        let _ = GetOverlappedResult(handle, &ov, &mut dummy, true);
                    }
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "pipe write timed out"));
                }
                let mut transferred = 0u32;
                unsafe { GetOverlappedResult(handle, &ov, &mut transferred, false) }
                    .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "overlapped write failed"))?;
                transferred as usize
            }
        };
        if written == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "pipe write zero"));
        }
        data = &data[written..];
    }
    Ok(())
}
