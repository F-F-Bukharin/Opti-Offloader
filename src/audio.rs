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
    fn PropVariantClear(pv: *mut PropVariant) -> i32;
}

/// PROPVARIANT (x64), enough of it to read a VT_LPWSTR.
#[repr(C)]
struct PropVariant {
    vt: u16,
    r1: u16,
    r2: u16,
    r3: u16,
    ptr: *mut u16,
    pad: usize,
}
const _: () = assert!(size_of::<PropVariant>() == 24);

/// PROPERTYKEY.
#[repr(C)]
struct PropertyKey {
    fmtid: Guid,
    pid: u32,
}
/// PKEY_Device_EnumeratorName: "BTHENUM" / "BTHHFENUM" / "BTHLEDEVICE" for Bluetooth audio.
const PKEY_DEVICE_ENUMERATOR_NAME: PropertyKey =
    PropertyKey { fmtid: Guid(0xa45c_254e, 0xdf1c, 0x4efd, [0x80, 0x20, 0x67, 0xd1, 0x46, 0xa8, 0x50, 0xe0]), pid: 24 };
const VT_LPWSTR: u16 = 31;
const STGM_READ: u32 = 0;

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
const SLOT_OPEN_PROPERTY_STORE: usize = 4; // IMMDevice::OpenPropertyStore
const SLOT_PROPERTY_GET_VALUE: usize = 5; // IPropertyStore::GetValue (GetCount 3, GetAt 4)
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
type OpenPropertyStore = unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32;
type PropertyGetValue = unsafe extern "system" fn(*mut c_void, *const PropertyKey, *mut PropVariant) -> i32;
const E_CAPTURE: i32 = 1; // EDataFlow::eCapture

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

/// Pids with an active audio stream on a Bluetooth device, speakers or microphone (a
/// Bluetooth headset), sorted and deduped. Restarting or killing one makes the headset switch
/// profiles and drop for a moment, so these apps are left alone.
pub fn bluetooth_pids() -> Vec<u32> {
    let mut all: Vec<(u32, f32)> = Vec::new();
    with_com(|| {
        for flow in [E_RENDER, E_CAPTURE] {
            // SAFETY: inside with_com's apartment; every interface is a dropped Com.
            unsafe { collect_flow(flow, true, &mut all) };
        }
    });
    let mut pids: Vec<u32> = all.into_iter().map(|s| s.0).collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// One reading of every audio stream, for a caller that needs both who is audible and who is
/// on a Bluetooth device (the agent's tick): one walk of the render endpoints and one of the
/// capture endpoints (Bluetooth only), where `playing_pids`,
/// `bluetooth_pids` and `session_peaks` each walk on their own.
pub struct Pass {
    /// (pid, peak level 0..1) of every active session on every active render endpoint, unsorted
    /// (what `session_peaks` returns).
    pub peaks: Vec<(u32, f32)>,
    /// Sorted, unique pids with an active stream on a Bluetooth endpoint (what `bluetooth_pids`
    /// returns): the render walk's Bluetooth streams plus every Bluetooth capture stream.
    pub bluetooth: Vec<u32>,
}

impl Pass {
    /// Sorted, unique pids above silence (what `playing_pids` returns).
    pub fn playing(&self) -> Vec<u32> {
        let mut pids: Vec<u32> = self.peaks.iter().filter(|s| s.1 > AUDIBLE).map(|s| s.0).collect();
        pids.sort_unstable();
        pids.dedup();
        pids
    }
}

/// Reads every audio stream once. See `Pass`.
pub fn pass() -> Pass {
    let mut peaks: Vec<(u32, f32)> = Vec::new();
    let mut bt: Vec<(u32, f32)> = Vec::new();
    with_com(|| {
        // SAFETY: inside with_com's apartment; every interface is a dropped Com.
        unsafe {
            // Capture is always walked (review 2026-12-12): a Bluetooth headset whose output
            // endpoint is disabled still holds its microphone, and an app on it must stay spared.
            let _ = collect_render(&mut peaks, &mut bt);
            collect_flow(E_CAPTURE, true, &mut bt);
        }
    });
    let mut bluetooth: Vec<u32> = bt.into_iter().map(|s| s.0).collect();
    bluetooth.sort_unstable();
    bluetooth.dedup();
    Pass { peaks, bluetooth }
}

/// (pid, peak level 0..1) of every active session on every active render endpoint, unsorted.
pub fn session_peaks() -> Vec<(u32, f32)> {
    let mut out = Vec::new();
    // SAFETY: inside with_com's apartment; every interface is a `Com` dropped before it ends.
    with_com(|| unsafe {
        collect_flow(E_RENDER, false, &mut out);
    });
    out
}

/// Runs `f` with COM initialised on this thread (multithreaded), undone afterwards when this
/// call did it; does nothing if COM can't be set up.
fn with_com(f: impl FnOnce()) {
    let _s = crate::trace::span(crate::trace::Stage::Audio);
    // Keep the MTA alive for the life of the process (never decremented). Without it, each
    // call's CoUninitialize tears the apartment down and reloads the audio DLLs next time:
    // measured 7.6 ms/call and ~2 KB of private memory lost per call (1200 calls), against
    // 4.3 ms/call and ~0.1 KB/call, mostly flat (4000 calls), with the apartment kept.
    static MTA: Once = Once::new();
    // SAFETY: CoInitializeEx/CoUninitialize are balanced on this thread.
    unsafe {
        MTA.call_once(|| {
            let mut cookie = null_mut();
            CoIncrementMTAUsage(&raw mut cookie); // failure only costs the speedup
        });
        let hr = CoInitializeEx(null(), COINIT_MULTITHREADED);
        let owns = hr >= 0; // S_OK or S_FALSE: this call holds a reference to undo
        if !owns && hr != RPC_E_CHANGED_MODE {
            return; // RPC_E_CHANGED_MODE: the thread already has COM (STA); use it
        }
        f();
        if owns {
            CoUninitialize();
        }
    }
}

/// Walks every active endpoint of one direction (speakers or microphones); with `bt_only`,
/// only Bluetooth ones. None if the endpoint list itself can't be read.
unsafe fn collect_flow(flow: i32, bt_only: bool, out: &mut Vec<(u32, f32)>) -> Option<()> {
    // SAFETY: each call goes through the vtable slot of the interface it was obtained as.
    unsafe {
        let enumerator = Com::from_call(|pp| {
            CoCreateInstance(&CLSID_MM_DEVICE_ENUMERATOR, null_mut(), CLSCTX_ALL, &IID_IMM_DEVICE_ENUMERATOR, pp)
        })?;
        let enum_endpoints: EnumAudioEndpoints = transmute(enumerator.slot(SLOT_ENUM_AUDIO_ENDPOINTS));
        let devices = Com::from_call(|pp| enum_endpoints(enumerator.0, flow, DEVICE_STATE_ACTIVE, pp))?;
        let get_count: DevicesGetCount = transmute(devices.slot(SLOT_DEVICES_GET_COUNT));
        let mut n = 0u32;
        if get_count(devices.0, &mut n) < 0 {
            return None;
        }
        let item: DevicesItem = transmute(devices.slot(SLOT_DEVICES_ITEM));
        for i in 0..n {
            if let Some(device) = Com::from_call(|pp| item(devices.0, i, pp)) {
                if !bt_only || is_bluetooth(&device) {
                    add_playing(&device, out);
                }
            }
        }
    }
    Some(())
}

/// `collect_flow` of the render endpoints for `pass`: every active session goes to `all`, and
/// those on a Bluetooth endpoint to `bt` too. Some(true) when a Bluetooth endpoint exists.
unsafe fn collect_render(all: &mut Vec<(u32, f32)>, bt: &mut Vec<(u32, f32)>) -> Option<bool> {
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
        let mut any_bt = false;
        for i in 0..n {
            if let Some(device) = Com::from_call(|pp| item(devices.0, i, pp)) {
                let from = all.len();
                add_playing(&device, all);
                if is_bluetooth(&device) {
                    any_bt = true;
                    bt.extend_from_slice(&all[from..]);
                }
            }
        }
        Some(any_bt)
    }
}

/// Whether an endpoint is a Bluetooth device: its enumerator is BTHENUM, BTHHFENUM (hands-free)
/// or BTHLEDEVICE (LE Audio).
unsafe fn is_bluetooth(device: &Com) -> bool {
    // SAFETY: each call goes through the vtable slot of the interface it was obtained as; the
    // PROPVARIANT is cleared on every path that filled it.
    unsafe {
        let open: OpenPropertyStore = transmute(device.slot(SLOT_OPEN_PROPERTY_STORE));
        let Some(store) = Com::from_call(|pp| open(device.0, STGM_READ, pp)) else { return false };
        let get: PropertyGetValue = transmute(store.slot(SLOT_PROPERTY_GET_VALUE));
        let mut pv = PropVariant { vt: 0, r1: 0, r2: 0, r3: 0, ptr: null_mut(), pad: 0 };
        if get(store.0, &PKEY_DEVICE_ENUMERATOR_NAME, &mut pv) < 0 {
            return false;
        }
        let mut bt = false;
        if pv.vt == VT_LPWSTR && !pv.ptr.is_null() {
            let mut len = 0;
            while len < 64 && *pv.ptr.add(len) != 0 {
                len += 1;
            }
            let name = std::slice::from_raw_parts(pv.ptr, len);
            bt = name.len() >= 3 && name[..3].iter().map(|&c| c as u8).eq(*b"BTH");
        }
        PropVariantClear(&mut pv);
        bt
    }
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

    #[test]
    fn a_pass_answers_what_playing_pids_does() {
        let p = Pass { peaks: vec![(9, 0.5), (3, 0.0), (9, 0.2), (7, 0.011), (5, 0.01)], bluetooth: vec![] };
        // above silence only (0.01 itself is not), sorted, once each
        assert_eq!(p.playing(), vec![7, 9]);
        assert!(Pass { peaks: vec![], bluetooth: vec![] }.playing().is_empty());
    }

    /// Live: one merged reading doesn't panic and comes back sorted, unique and without pid 0.
    #[test]
    fn one_pass_is_sorted_and_unique() {
        for _ in 0..2 {
            let p = pass();
            assert!(sorted_unique(&p.playing()), "{:?}", p.playing());
            assert!(sorted_unique(&p.bluetooth), "{:?}", p.bluetooth);
            assert!(p.peaks.iter().all(|s| s.0 != 0));
        }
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

    /// Live: the Bluetooth walk (speakers and mics, property store) doesn't panic or leak a
    /// PROPVARIANT, and answers sorted and unique.
    #[test]
    fn bluetooth_pids_sorted_and_unique() {
        for _ in 0..2 {
            let v = bluetooth_pids();
            println!("bluetooth audio now: {v:?}");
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
