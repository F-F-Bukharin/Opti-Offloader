//! Which processes you can hear right now: every active audio session on every active
//! render endpoint (speakers, headphones, HDMI...) whose level is above silence, read through
//! the Core Audio COM vtables. An open but silent stream (Discord idle) doesn't count. Lets
//! the agent leave Spotify, or a video in Zen, alone while a game runs.

use std::ffi::c_void;
use std::mem::transmute;
use std::ptr::{null, null_mut};
use std::sync::Once;

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(reserved: *const c_void, coinit: u32) -> i32;
    fn CoIncrementMTAUsage(cookie: *mut *mut c_void) -> i32;
    fn CoCreateInstance(clsid: *const Guid, outer: *mut c_void, ctx: u32, iid: *const Guid, out: *mut *mut c_void) -> i32;
    fn CoUninitialize();
}

#[repr(C)]
struct Guid(u32, u16, u16, [u8; 8]);

const CLSID_MM_DEVICE_ENUMERATOR: Guid = Guid(0xbcde_0395, 0xe52f, 0x467c, [0x8e, 0x3d, 0xc4, 0x57, 0x92, 0x91, 0x69, 0x2e]);
const IID_IMM_DEVICE_ENUMERATOR: Guid = Guid(0xa956_64d2, 0x9614, 0x4f35, [0xa7, 0x46, 0xde, 0x8d, 0xb6, 0x36, 0x17, 0xe6]);
const IID_IAUDIO_SESSION_MANAGER2: Guid = Guid(0x77aa_99a0, 0x1bd6, 0x484f, [0x8b, 0xc7, 0x2c, 0x65, 0x4c, 0x9a, 0x9b, 0x6f]);
const IID_IAUDIO_SESSION_CONTROL2: Guid = Guid(0xbfb7_ff88, 0x7239, 0x4fc9, [0x8f, 0xa2, 0x07, 0xc9, 0x50, 0xbe, 0x9c, 0x6d]);
const IID_IAUDIO_METER_INFORMATION: Guid = Guid(0xc022_16f6, 0x8c67, 0x4b5b, [0x9d, 0x00, 0xd0, 0x08, 0xe7, 0x3e, 0x00, 0x64]);
/// Peak level (0..1) above which a session is audible: -40 dB. Measured: music in Zen peaks
/// 0.38-0.43; near-silent noise from an idle stream stays far below.
const AUDIBLE: f32 = 0.01;

const COINIT_MULTITHREADED: u32 = 0x0;
const RPC_E_CHANGED_MODE: i32 = 0x8001_0106_u32 as i32;
const CLSCTX_ALL: u32 = 0x17;
const E_RENDER: i32 = 0; // EDataFlow::eRender
const DEVICE_STATE_ACTIVE: u32 = 1;
const AUDIO_SESSION_STATE_ACTIVE: i32 = 1; // AudioSessionState::AudioSessionStateActive

// COM vtable slots, from the C vtables in mmdeviceapi.h and audiopolicy.h (SDK 10.0.26100).
// Every interface starts with IUnknown: QueryInterface 0, AddRef 1, Release 2.
const SLOT_QUERY_INTERFACE: usize = 0; // IUnknown::QueryInterface
const SLOT_RELEASE: usize = 2; // IUnknown::Release
const SLOT_ENUM_AUDIO_ENDPOINTS: usize = 3; // IMMDeviceEnumerator::EnumAudioEndpoints
const SLOT_DEVICES_GET_COUNT: usize = 3; // IMMDeviceCollection::GetCount
const SLOT_DEVICES_ITEM: usize = 4; // IMMDeviceCollection::Item
const SLOT_ACTIVATE: usize = 3; // IMMDevice::Activate
// IAudioSessionManager2: IAudioSessionManager::GetAudioSessionControl 3, GetSimpleAudioVolume 4.
const SLOT_GET_SESSION_ENUMERATOR: usize = 5; // IAudioSessionManager2::GetSessionEnumerator
const SLOT_SESSIONS_GET_COUNT: usize = 3; // IAudioSessionEnumerator::GetCount
const SLOT_GET_SESSION: usize = 4; // IAudioSessionEnumerator::GetSession
const SLOT_GET_STATE: usize = 3; // IAudioSessionControl::GetState
// IAudioSessionControl2: IAudioSessionControl 3-11 (GetState .. UnregisterAudioSessionNotification),
// GetSessionIdentifier 12, GetSessionInstanceIdentifier 13.
const SLOT_GET_PROCESS_ID: usize = 14; // IAudioSessionControl2::GetProcessId
const SLOT_GET_PEAK_VALUE: usize = 3; // IAudioMeterInformation::GetPeakValue

type QueryInterface = unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32;
type Release = unsafe extern "system" fn(*mut c_void) -> u32;
type EnumAudioEndpoints = unsafe extern "system" fn(*mut c_void, i32, u32, *mut *mut c_void) -> i32;
type DevicesGetCount = unsafe extern "system" fn(*mut c_void, *mut u32) -> i32;
type DevicesItem = unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32;
type Activate = unsafe extern "system" fn(*mut c_void, *const Guid, u32, *const c_void, *mut *mut c_void) -> i32;
type GetSessionEnumerator = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
type SessionsGetCount = unsafe extern "system" fn(*mut c_void, *mut i32) -> i32;
type GetSession = unsafe extern "system" fn(*mut c_void, i32, *mut *mut c_void) -> i32;
type GetState = unsafe extern "system" fn(*mut c_void, *mut i32) -> i32;
type GetProcessId = unsafe extern "system" fn(*mut c_void, *mut u32) -> i32;
type GetPeakValue = unsafe extern "system" fn(*mut c_void, *mut f32) -> i32;

/// An owned COM interface pointer, released exactly once when dropped, on every path.
struct Com(*mut c_void);

impl Com {
    /// Runs a call that hands back an interface through its out-pointer. None when the
    /// HRESULT is a failure or the pointer stayed null (COM nulls it on failure).
    fn from_call(call: impl FnOnce(*mut *mut c_void) -> i32) -> Option<Com> {
        let mut p = null_mut();
        let hr = call(&raw mut p);
        (hr >= 0 && !p.is_null()).then_some(Com(p))
    }

    /// The function pointer in vtable slot `i`.
    ///
    /// # Safety
    /// `i` must be a slot of the interface this pointer was obtained as.
    unsafe fn slot(&self, i: usize) -> usize {
        // SAFETY: a live COM object starts with a pointer to its vtable.
        unsafe { *(*(self.0 as *const *const usize)).add(i) }
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: self.0 is a live interface we own one reference to.
        unsafe {
            let release: Release = transmute(self.slot(SLOT_RELEASE));
            release(self.0);
        }
    }
}

/// Pids with an audible session (active, level above silence) on any active render endpoint,
/// sorted and deduped. One reading: a pause between songs reads as silent, so callers hold
/// the answer for a while.
/// Pid 0 (system sounds) is left out. Empty when Core Audio can't be reached; a device or
/// session that fails to answer is skipped. Allocates only the result.
pub fn playing_pids() -> Vec<u32> {
    let mut pids: Vec<u32> = session_peaks().into_iter().filter(|s| s.1 > AUDIBLE).map(|s| s.0).collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// (pid, peak level 0..1) of every active session on every active render endpoint, unsorted.
pub fn session_peaks() -> Vec<(u32, f32)> {
    // Keep the MTA alive for the life of the process (never decremented). Without it, each
    // call's CoUninitialize tears the apartment down and reloads the audio DLLs next time:
    // measured 7.6 ms/call and ~2 KB of private memory lost per call (1200 calls), against
    // 4.3 ms/call and ~0.1 KB/call, mostly flat (4000 calls), with the apartment kept.
    static MTA: Once = Once::new();
    let mut pids = Vec::new();
    // SAFETY: CoInitializeEx/CoUninitialize are balanced on this thread; every interface
    // collect() obtains is a `Com` dropped before it returns, so before CoUninitialize.
    unsafe {
        MTA.call_once(|| {
            let mut cookie = null_mut();
            CoIncrementMTAUsage(&raw mut cookie); // failure only costs the speedup
        });
        let hr = CoInitializeEx(null(), COINIT_MULTITHREADED);
        let owns = hr >= 0; // S_OK or S_FALSE: this call holds a reference to undo
        if !owns && hr != RPC_E_CHANGED_MODE {
            return pids; // RPC_E_CHANGED_MODE: the thread already has COM (STA); use it
        }
        collect(&mut pids); // None (no endpoint list) leaves pids empty
        if owns {
            CoUninitialize();
        }
    }
    pids
}

/// Walks every active render endpoint. None if the endpoint list itself can't be read.
unsafe fn collect(out: &mut Vec<(u32, f32)>) -> Option<()> {
    // SAFETY: each call goes through the vtable slot of the interface it was obtained as.
    unsafe {
        let enumerator = Com::from_call(|pp| {
            CoCreateInstance(&CLSID_MM_DEVICE_ENUMERATOR, null_mut(), CLSCTX_ALL, &IID_IMM_DEVICE_ENUMERATOR, pp)
        })?;
        let enum_endpoints: EnumAudioEndpoints = transmute(enumerator.slot(SLOT_ENUM_AUDIO_ENDPOINTS));
        let devices = Com::from_call(|pp| enum_endpoints(enumerator.0, E_RENDER, DEVICE_STATE_ACTIVE, pp))?;
        let get_count: DevicesGetCount = transmute(devices.slot(SLOT_DEVICES_GET_COUNT));
        let mut n = 0u32;
        if get_count(devices.0, &mut n) < 0 {
            return None;
        }
        let item: DevicesItem = transmute(devices.slot(SLOT_DEVICES_ITEM));
        for i in 0..n {
            if let Some(device) = Com::from_call(|pp| item(devices.0, i, pp)) {
                add_playing(&device, out);
            }
        }
    }
    Some(())
}

/// Pushes (pid, peak level) of every active session on one endpoint.
unsafe fn add_playing(device: &Com, out: &mut Vec<(u32, f32)>) -> Option<()> {
    // SAFETY: each call goes through the vtable slot of the interface it was obtained as.
    unsafe {
        let activate: Activate = transmute(device.slot(SLOT_ACTIVATE));
        let manager = Com::from_call(|pp| activate(device.0, &IID_IAUDIO_SESSION_MANAGER2, CLSCTX_ALL, null(), pp))?;
        let get_enumerator: GetSessionEnumerator = transmute(manager.slot(SLOT_GET_SESSION_ENUMERATOR));
        let sessions = Com::from_call(|pp| get_enumerator(manager.0, pp))?;
        let get_count: SessionsGetCount = transmute(sessions.slot(SLOT_SESSIONS_GET_COUNT));
        let mut n = 0i32;
        if get_count(sessions.0, &mut n) < 0 {
            return None;
        }
        let get_session: GetSession = transmute(sessions.slot(SLOT_GET_SESSION));
        for i in 0..n {
            let Some(control) = Com::from_call(|pp| get_session(sessions.0, i, pp)) else { continue };
            let get_state: GetState = transmute(control.slot(SLOT_GET_STATE));
            let mut state = 0i32;
            if get_state(control.0, &mut state) < 0 || state != AUDIO_SESSION_STATE_ACTIVE {
                continue;
            }
            let query: QueryInterface = transmute(control.slot(SLOT_QUERY_INTERFACE));
            let Some(control2) = Com::from_call(|pp| query(control.0, &IID_IAUDIO_SESSION_CONTROL2, pp)) else { continue };
            let get_pid: GetProcessId = transmute(control2.slot(SLOT_GET_PROCESS_ID));
            let mut pid = 0u32;
            // AUDCLNT_S_NO_SINGLE_PROCESS is a success code: pid is then the session's first process
            if get_pid(control2.0, &mut pid) < 0 || pid == 0 {
                continue;
            }
            let Some(meter) = Com::from_call(|pp| query(control.0, &IID_IAUDIO_METER_INFORMATION, pp)) else { continue };
            let get_peak: GetPeakValue = transmute(meter.slot(SLOT_GET_PEAK_VALUE));
            let mut peak = 0f32;
            if get_peak(meter.0, &mut peak) >= 0 {
                out.push((pid, peak));
            }
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted_unique(v: &[u32]) -> bool {
        v.windows(2).all(|w| w[0] < w[1]) && !v.contains(&0)
    }

    /// Live: two reads in a row don't panic and come back sorted, unique and without pid 0
    /// (empty on a silent machine).
    #[test]
    fn playing_pids_twice_sorted_and_unique() {
        for _ in 0..2 {
            let t = std::time::Instant::now();
            let v = playing_pids();
            println!("playing now: {v:?} in {:?}", t.elapsed());
            assert!(sorted_unique(&v), "{v:?}");
        }
    }

    /// Live: on a thread that already joined an STA, CoInitializeEx returns RPC_E_CHANGED_MODE;
    /// the read must still work and must not uninitialize the caller's COM.
    #[test]
    fn works_on_an_sta_thread() {
        std::thread::spawn(|| {
            const COINIT_APARTMENTTHREADED: u32 = 0x2;
            // SAFETY: balanced with the CoUninitialize below on this thread.
            let hr = unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED) };
            assert!(hr >= 0, "0x{hr:08X}");
            let v = playing_pids();
            assert!(sorted_unique(&v), "{v:?}");
            // still in the STA: a second MTA request is refused with RPC_E_CHANGED_MODE
            let again = unsafe { CoInitializeEx(null(), COINIT_MULTITHREADED) };
            unsafe { CoUninitialize() };
            assert_eq!(again, RPC_E_CHANGED_MODE);
        })
        .join()
        .unwrap();
    }
}
