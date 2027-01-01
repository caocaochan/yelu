//! Lightweight Named Pipe client embedded inside `ime-tsf.dll`.
//! Connects to `ime-daemon.exe` over `\\.\pipe\CustomZhEnImeV1` and spawns
//! `ime-daemon.exe` on demand if it isn't running yet.

use std::io;
use std::path::PathBuf;
use std::process::Command;

use ime_ipc::{ClientRequest, DaemonResponse, DEFAULT_PIPE_NAME};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_BUSY, HANDLE, HMODULE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_SHARE_NONE, OPEN_EXISTING,
};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Pipes::WaitNamedPipeW;

const GENERIC_RW: u32 = 0x8000_0000 | 0x4000_0000; // GENERIC_READ | GENERIC_WRITE

pub struct PipeClient {
    handle: Option<HANDLE>,
    dll_module: Option<HMODULE>,
}

impl PipeClient {
    pub fn new(dll_module: Option<HMODULE>) -> Self {
        Self {
            handle: None,
            dll_module,
        }
    }

    pub fn send(&mut self, req: &ClientRequest) -> Option<DaemonResponse> {
        if self.handle.is_none() {
            if !self.connect() {
                self.try_spawn_daemon();
                let mut connected = false;
                for _ in 0..8 {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    if self.connect() {
                        connected = true;
                        break;
                    }
                }
                if !connected {
                    return None;
                }
            }
        }
        let h = self.handle?;
        let frame = req.encode().ok()?;
        if write_all(h, &frame).is_err() {
            self.disconnect();
            return None;
        }
        let mut reader = HandleReader { handle: h };
        match DaemonResponse::decode(&mut reader) {
            Ok(resp) => Some(resp),
            Err(_) => {
                self.disconnect();
                None
            }
        }
    }

    fn connect(&mut self) -> bool {
        let wide: Vec<u16> = DEFAULT_PIPE_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        for _ in 0..3 {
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
            match res {
                Ok(h) if !h.is_invalid() => {
                    self.handle = Some(h);
                    return true;
                }
                Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() => {
                    let _ = unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), 150) };
                }
                _ => return false,
            }
        }
        false
    }

    fn disconnect(&mut self) {
        if let Some(h) = self.handle.take() {
            unsafe {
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
    }
}

struct HandleReader {
    handle: HANDLE,
}

impl io::Read for HandleReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut n = 0u32;
        let res = unsafe { ReadFile(self.handle, Some(buf), Some(&mut n), None) };
        match res {
            Ok(()) if n > 0 => Ok(n as usize),
            _ => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "pipe read failed")),
        }
    }
}

fn write_all(handle: HANDLE, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        let mut n = 0u32;
        unsafe {
            WriteFile(handle, Some(data), Some(&mut n), None)
                .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e.to_string()))?;
        }
        data = &data[n as usize..];
    }
    Ok(())
}
