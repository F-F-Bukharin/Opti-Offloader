//! Raw Windows bindings and the process snapshot.
//!
//! One NtQuerySystemInformation call fills one reused buffer; processes are copied
//! into a flat Vec<Proc> and their names into one shared u16 arena, so a refresh
//! allocates nothing once the buffers have grown to size.

use std::ffi::c_void;
use std::mem::{offset_of, size_of};
use std::ptr::null_mut;

pub type Handle = isize;

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(class: u32, buf: *mut c_void, len: u32, ret: *mut u32) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn CloseHandle(h: Handle) -> i32;
    fn QueryFullProcessImageNameW(h: Handle, flags: u32, buf: *mut u16, size: *mut u32) -> i32;
    pub fn GetCurrentProcessId() -> u32;
}

const SYSTEM_PROCESS_INFORMATION: u32 = 5;
const SYSTEM_PROCESS_ID_INFORMATION: u32 = 88;
const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

/// Head of SYSTEM_PROCESS_INFORMATION (x64). Only the fields up to PrivatePageCount.
#[repr(C)]
#[derive(Clone, Copy)]
struct SpiHead {
    next: u32,
    threads: u32,
    ws_private: i64,
    hard_faults: u32,
    threads_hwm: u32,
    cycle_time: u64,
    create_time: i64,
    user_time: i64,
    kernel_time: i64,
    name_len: u16,
    name_max: u16,
    name_buf: *const u16,
    base_priority: i32,
    pid: usize,
    ppid: usize,
    handles: u32,
    session: u32,
    key: usize,
    peak_vsize: usize,
    vsize: usize,
    page_faults: u32,
    peak_ws: usize,
    ws: usize,
    q_peak_paged: usize,
    q_paged: usize,
    q_peak_nonpaged: usize,
    q_nonpaged: usize,
    pagefile: usize,
    peak_pagefile: usize,
    private_pages: usize,
}
const _: () = assert!(offset_of!(SpiHead, name_buf) == 0x40);
const _: () = assert!(offset_of!(SpiHead, pid) == 0x50);
const _: () = assert!(offset_of!(SpiHead, ws) == 0x90);
const _: () = assert!(offset_of!(SpiHead, private_pages) == 0xC8);

#[derive(Clone, Copy, Debug)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    /// FILETIME of creation; (pid, create) is the identity that survives pid reuse.
    pub create: i64,
    pub private: u64,
    /// Terminal-services session (0 = services).
    pub session: u32,
    /// CPU time used so far, user + kernel, in 100 ns units.
    pub cpu: i64,
    name_off: u32,
    name_len: u32,
}

/// Flat process table: plain data, filled by a snapshot or by tests.
#[derive(Default)]
pub struct Table {
    pub procs: Vec<Proc>,
    names: Vec<u16>,
}

impl Table {
    pub fn clear(&mut self) {
        self.procs.clear();
        self.names.clear();
    }

    pub fn push(&mut self, pid: u32, ppid: u32, create: i64, private: u64, name: &[u16]) {
        let name_off = self.names.len() as u32;
        self.names.extend_from_slice(name);
        self.procs.push(Proc { pid, ppid, create, private, session: 0, cpu: 0, name_off, name_len: name.len() as u32 });
    }

    pub fn name(&self, i: usize) -> &[u16] {
        let p = &self.procs[i];
        &self.names[p.name_off as usize..(p.name_off + p.name_len) as usize]
    }
}

const IDLE: [u16; 4] = [b'I' as u16, b'd' as u16, b'l' as u16, b'e' as u16];

pub struct Snapshot {
    buf: Vec<u64>, // u64 for 8-byte alignment of the entries
    pub t: Table,
}

impl Snapshot {
    pub fn new() -> Self {
        Snapshot { buf: vec![0; (1 << 20) / 8], t: Table::default() }
    }

    pub fn refresh(&mut self) -> Result<(), String> {
        let used = loop {
            let len = (self.buf.len() * 8) as u32;
            let mut ret = 0u32;
            let st = unsafe {
                NtQuerySystemInformation(SYSTEM_PROCESS_INFORMATION, self.buf.as_mut_ptr().cast(), len, &mut ret)
            };
            if st == STATUS_INFO_LENGTH_MISMATCH {
                let need = (ret as usize).max(len as usize) + (256 << 10);
                self.buf.resize(need / 8 + 1, 0);
                continue;
            }
            if st < 0 {
                return Err(format!("NtQuerySystemInformation failed: 0x{:08X}", st as u32));
            }
            break ret as usize;
        };
        self.t.clear();
        let base = self.buf.as_ptr() as *const u8;
        let mut off = 0usize;
        while off + size_of::<SpiHead>() <= used {
            // SAFETY: the kernel wrote `used` bytes of SYSTEM_PROCESS_INFORMATION entries.
            let h: SpiHead = unsafe { std::ptr::read_unaligned(base.add(off).cast()) };
            let name: &[u16] = if h.name_buf.is_null() || h.name_len == 0 {
                &IDLE
            } else {
                // SAFETY: the name buffer points into self.buf, valid until the next refresh.
                unsafe { std::slice::from_raw_parts(h.name_buf, h.name_len as usize / 2) }
            };
            self.t.push(h.pid as u32, h.ppid as u32, h.create_time, h.private_pages as u64, name);
            if let Some(last) = self.t.procs.last_mut() {
                last.session = h.session;
                last.cpu = h.user_time + h.kernel_time;
            }
            if h.next == 0 {
                break;
            }
            off += h.next as usize;
        }
        Ok(())
    }
}

#[repr(C)]
struct SpiId {
    pid: usize,
    len: u16,
    max: u16,
    buf: *mut u16,
}

/// NT image path ("\Device\HarddiskVolume3\...") by pid, without opening a handle,
/// so games and anti-cheat never see us. Returns false when the process is gone.
pub fn image_path(pid: u32, out: &mut Vec<u16>) -> bool {
    crate::trace::count(crate::trace::Stage::ImagePath);
    out.clear();
    if out.capacity() < 512 {
        out.reserve(512);
    }
    loop {
        let cap = out.capacity().min(32767);
        let mut info = SpiId { pid: pid as usize, len: 0, max: (cap * 2) as u16, buf: out.as_mut_ptr() };
        let st = unsafe {
            NtQuerySystemInformation(
                SYSTEM_PROCESS_ID_INFORMATION,
                (&mut info as *mut SpiId).cast(),
                size_of::<SpiId>() as u32,
                null_mut(),
            )
        };
        if st == STATUS_INFO_LENGTH_MISMATCH && (info.max as usize) / 2 > cap {
            out.reserve(info.max as usize / 2);
            continue;
        }
        if st < 0 {
            return false;
        }
        // SAFETY: the kernel wrote info.len bytes into out's buffer.
        unsafe { out.set_len((info.len as usize / 2).min(cap)) };
        return true;
    }
}

/// DOS path ("C:\...") of a process. Opens a query-only handle, so call it only
/// for apps we manage, never for games or anti-cheat.
pub fn dos_path(pid: u32) -> Option<String> {
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h == 0 {
        return None;
    }
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) };
    unsafe { CloseHandle(h) };
    if ok == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

/// NUL-terminated UTF-16 for Win32 calls.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_snapshot_sees_itself() {
        let mut s = Snapshot::new();
        s.refresh().expect("snapshot");
        let me = unsafe { GetCurrentProcessId() };
        assert!(s.t.procs.len() > 20, "only {} processes", s.t.procs.len());
        let i = s.t.procs.iter().position(|p| p.pid == me).expect("own pid in snapshot");
        assert!(s.t.procs[i].private > 0);
        let mut path = Vec::new();
        assert!(image_path(me, &mut path));
        assert!(String::from_utf16_lossy(&path).to_ascii_lowercase().ends_with(".exe"));
    }
}
