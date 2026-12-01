//! `xgameruntime.dll`: the console game runtime. The title loads this with
//! `LoadLibraryExA` and looks up `InitializeApiImpl` / `QueryApiImpl` /
//! `XErrorReport` with `GetProcAddress`. Each area is a COM object asked for
//! by (provider, interface) GUIDs. We serve the identity areas (system,
//! title id, package) as an offline retail console; everything else fails,
//! which the title tolerates during boot.

#![allow(non_snake_case)]

use std::ffi::{c_char, c_void, CStr};
use std::sync::atomic::{AtomicU64, Ordering};

pub type HRESULT = i32;
const E_INVALIDARG: HRESULT = 0x8007_0057u32 as i32;
pub const S_OK: HRESULT = 0;
const E_NOTIMPL: HRESULT = 0x8000_4001u32 as i32;
const NOT_SUPPORTED: HRESULT = 0x8007_0032u32 as i32;

/// Title id from the dump's `MicrosoftGame.config` (see handoff).
const TITLE_ID: u32 = 0x7952_987A;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

const fn guid(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Guid {
    Guid { data1, data2, data3, data4 }
}

#[repr(C)]
pub struct Object {
    pub vtable: *const *const c_void,
}

// SAFETY: tables are static arrays of function addresses.
unsafe impl Sync for Object {}

impl Object {
    pub const fn new<const N: usize>(methods: &'static Methods<N>) -> Object {
        Object {
            vtable: methods.0.as_ptr(),
        }
    }
}

pub struct Methods<const N: usize>(pub [*const c_void; N]);
// SAFETY: function addresses only.
unsafe impl<const N: usize> Sync for Methods<N> {}

/// The three COM slots every object has.
pub unsafe extern "system" fn add_ref(_: *const Object) -> u32 {
    1
}
pub unsafe extern "system" fn release(_: *const Object) -> u32 {
    1
}

/// A (provider, interface id) pair and the object that answers it.
pub type Interface = (Guid, Guid, &'static Object);

/// A slot nobody has needed yet; logged, returns E_NOTIMPL.
pub unsafe extern "system" fn missing<const SLOT: usize>(_: *const Object) -> HRESULT {
    tracing::warn!(slot = SLOT * 8, "runtime method not implemented");
    E_NOTIMPL
}

pub fn put<T>(out: *mut T, value: T) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the title passes room for a `T`.
    unsafe { out.write(value) };
    S_OK
}

pub fn put_string(text: &str, size: usize, buffer: *mut u8, used: *mut usize) -> HRESULT {
    let len = text.len() + 1;
    if buffer.is_null() || size < len {
        return E_INVALIDARG;
    }
    // SAFETY: the buffer holds `size` bytes, checked above.
    unsafe {
        buffer.copy_from_nonoverlapping(text.as_ptr(), text.len());
        buffer.add(text.len()).write(0);
    }
    if !used.is_null() {
        // SAFETY: checked non-null.
        unsafe { used.write(len) };
    }
    S_OK
}

/// The NUL-terminated string, if any.
pub fn text(s: *const c_char) -> Option<String> {
    (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned())
}

/// A fresh registration token for callbacks we never call.
pub fn token() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

// --- XSystem: console identity -------------------------------------------

const SYSTEM_PROVIDER: Guid = guid(
    0xe349_bd1a, 0xfc20, 0x4e40,
    [0xb9, 0x9c, 0x41, 0x78, 0xcc, 0x6b, 0x40, 0x9f],
);
const SYSTEM_IID: Guid = guid(
    0x6fd7_1f09, 0x7513, 0x49f0,
    [0x89, 0xbc, 0xbf, 0xaf, 0x5d, 0xf6, 0xf8, 0x52],
);
const SYSTEM_IID_2026: Guid = guid(
    0x1861_cf2e, 0xe18b, 0x4834,
    [0xa9, 0xf5, 0xb4, 0xa4, 0xe6, 0xef, 0xb4, 0xcf],
);

unsafe extern "system" fn console_id(_: *const Object, size: usize, buffer: *mut u8, used: *mut usize) -> HRESULT {
    put_string("00000000000000000000000000000000000001", size, buffer, used)
}
unsafe extern "system" fn sandbox_id(_: *const Object, size: usize, buffer: *mut u8, used: *mut usize) -> HRESULT {
    put_string("RETAIL", size, buffer, used)
}
unsafe extern "system" fn device_id(_: *const Object, size: usize, buffer: *mut u8, used: *mut usize) -> HRESULT {
    put_string("VkljdG9yeSBvZmZsaW5lIGRldmljZSBpZGVudGl0eSE=", size, buffer, used)
}

static SYSTEM_VTABLE: Methods<6> = Methods([
    std::ptr::null(),
    add_ref as *const c_void,
    release as *const c_void,
    console_id as *const c_void,
    sandbox_id as *const c_void,
    device_id as *const c_void,
]);
static SYSTEM_OBJECT: Object = Object { vtable: SYSTEM_VTABLE.0.as_ptr() };

// --- XGame: title id -----------------------------------------------------

const TITLE_PROVIDER: Guid = guid(
    0x973a_344e, 0x24bf, 0x4d0f,
    [0x84, 0x57, 0x56, 0xc5, 0x34, 0x89, 0x2b, 0x29],
);
const TITLE_IID: Guid = guid(
    0x2549_f142, 0x6419, 0x4a06,
    [0x97, 0xb5, 0x93, 0x1a, 0xab, 0x7c, 0x2f, 0x34],
);

unsafe extern "system" fn title_id(_: *const Object, out: *mut u32) -> HRESULT {
    put(out, TITLE_ID)
}

static TITLE_VTABLE: Methods<5> = Methods([
    std::ptr::null(),
    add_ref as *const c_void,
    release as *const c_void,
    title_id as *const c_void,
    missing::<0> as *const c_void, // 0x20 launch new game (not used offline)
]);
static TITLE_OBJECT: Object = Object { vtable: TITLE_VTABLE.0.as_ptr() };

// --- XPackage: package identity -------------------------------------------

const PACKAGE_PROVIDER: Guid = guid(
    0xaf40_6016, 0xe850, 0x4aa8,
    [0xa8, 0x8d, 0x2f, 0x3d, 0xcb, 0x9d, 0xac, 0x7e],
);
const PACKAGE_IID: Guid = guid(
    0x0b9d_556e, 0xab70, 0x43f4,
    [0xba, 0xa0, 0x99, 0x99, 0xac, 0x4c, 0xb0, 0x40],
);

unsafe extern "system" fn current_identifier(_: *const Object, size: usize, buffer: *mut u8) -> HRESULT {
    put_string(&format!("{:08X}", TITLE_ID), size, buffer, std::ptr::null_mut())
}
unsafe extern "system" fn is_packaged(_: *const Object) -> bool {
    true
}

static PACKAGE_VTABLE: Methods<40> = {
    let mut slots = [missing::<0> as *const c_void; 40];
    slots[0] = std::ptr::null();
    slots[1] = add_ref as *const c_void;
    slots[2] = release as *const c_void;
    slots[3] = current_identifier as *const c_void;
    slots[4] = is_packaged as *const c_void;
    Methods(slots)
};
static PACKAGE_OBJECT: Object = Object { vtable: PACKAGE_VTABLE.0.as_ptr() };

// --- XAsync / XTaskQueue (minimal: offline task queues) -------------------

const XASYNC_PROVIDER: Guid = guid(
    0x073b_7dcb, 0x1fcf, 0x4030,
    [0x94, 0xbe, 0xe3, 0xc9, 0xeb, 0x62, 0x34, 0x28],
);

/// A queue handle is a fake address; queues run nothing (offline boot).
static TASK_QUEUE: u8 = 0;
fn task_queue() -> *mut c_void {
    (&raw const TASK_QUEUE).cast_mut().cast()
}

unsafe extern "system" fn xq_create(
    _: *const c_void, _work: u32, _completion: u32, out: *mut *mut c_void,
) -> HRESULT {
    if !out.is_null() {
        unsafe { *out = task_queue() };
    }
    S_OK
}

/// Stub for slots the title does not depend on during boot: S_OK.
unsafe extern "system" fn xq_ok(_: *const c_void) -> HRESULT {
    S_OK
}
unsafe extern "system" fn xq_bool(_: *const c_void) -> u32 {
    1
}

static XASYNC_VTABLE: Methods<64> = {
    let mut slots = [xq_ok as *const c_void; 64];
    slots[0] = std::ptr::null();
    slots[1] = add_ref as *const c_void;
    slots[2] = release as *const c_void;
    slots[12] = xq_create as *const c_void; // 0x60 create queue
    slots[16] = xq_bool as *const c_void;   // 0x80 dispatch
    slots[25] = xq_bool as *const c_void;   // 0xc8 get process queue
    Methods(slots)
};
static XASYNC_OBJECT: Object = Object { vtable: XASYNC_VTABLE.0.as_ptr() };

// --- XNetworking + one unknown area (stub: offline, nothing to report) -----

const XNETWORKING_PROVIDER: Guid = guid(
    0x37e5_6907, 0x2f10, 0x41e8,
    [0xb7, 0x2f, 0x36, 0xed, 0xb1, 0x85, 0x33, 0x1a],
);
const XNETWORKING_IID: Guid = guid(
    0xbf23_46b2, 0x39af, 0x4658,
    [0xb5, 0xea, 0x44, 0x71, 0x3c, 0x7e, 0x83, 0xb3],
);
const UNKNOWN_PROVIDER: Guid = guid(
    0x1acd_177, 0x91f9, 0x4763,
    [0xa3, 0x8e, 0xcc, 0xbb, 0x55, 0xce, 0x32, 0xe0],
);

/// A 64-slot table of S_OK stubs for areas the title tolerates offline.
static STUB_VTABLE: Methods<64> = {
    let mut slots = [xq_ok as *const c_void; 64];
    slots[0] = std::ptr::null();
    slots[1] = add_ref as *const c_void;
    slots[2] = release as *const c_void;
    Methods(slots)
};
static XNETWORKING_OBJECT: Object = Object { vtable: STUB_VTABLE.0.as_ptr() };
static UNKNOWN_OBJECT: Object = Object { vtable: STUB_VTABLE.0.as_ptr() };

// --- runtime entry points ------------------------------------------------

pub extern "system" fn InitializeApiImpl(_version: u64, _build: u64) -> HRESULT {
    tracing::info!(version = _version, build = _build, "XGameRuntime InitializeApiImpl");
    S_OK
}
pub extern "system" fn InitializeApiImplEx(_version: u64, _build: u64, _flags: u64) -> HRESULT {
    tracing::info!(version = _version, build = _build, "InitializeApiImplEx");
    S_OK
}
pub extern "system" fn InitializeApiImplEx2(_version: u64, _build: u64, _flags: u64, _options: *const c_void) -> HRESULT {
    tracing::info!(version = _version, build = _build, "InitializeApiImplEx2");
    S_OK
}
pub extern "system" fn UninitializeApiImpl() {
    tracing::info!("UninitializeApiImpl");
}

pub extern "system" fn QueryApiImpl(
    provider: *const Guid,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: the title passes pointers to GUIDs (null is tolerated).
    let (Some(p), Some(i)) = (unsafe { provider.as_ref() }, unsafe { iid.as_ref() }) else {
        return NOT_SUPPORTED;
    };
    let object: Option<&Object> = if *p == SYSTEM_PROVIDER && (*i == SYSTEM_IID || *i == SYSTEM_IID_2026) {
        Some(&SYSTEM_OBJECT)
    } else if *p == TITLE_PROVIDER && *i == TITLE_IID {
        Some(&TITLE_OBJECT)
    } else if *p == PACKAGE_PROVIDER && *i == PACKAGE_IID {
        Some(&PACKAGE_OBJECT)
    } else if *p == crate::xasync::PROVIDER && *i == crate::xasync::PROVIDER {
        Some(&crate::xasync::OBJECT)
    } else if *p == XNETWORKING_PROVIDER && *i == XNETWORKING_IID {
        Some(&XNETWORKING_OBJECT)
    } else if let Some(&(_, _, obj)) = crate::xuser::INTERFACES
        .iter()
        .find(|(pp, ii, _)| *pp == *p && *ii == *i)
    {
        Some(obj)
    } else {
        None
    };
    let Some(object) = object else {
        tracing::warn!(provider = ?*p, iid = ?*i, "runtime area not implemented");
        return NOT_SUPPORTED;
    };
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: valid out-pointer; the object is static.
    unsafe { *out = (object as *const Object).cast_mut().cast() };
    S_OK
}

pub extern "system" fn XErrorReport(hr: HRESULT, message: *const i8) {
    let _ = (hr, message);
}

// --- host forwarding (set by the loader before the title runs) -----------

/// Address of the real kernel32 `LoadLibraryExA` / `GetProcAddress`.
static mut REAL_LOAD_LIBRARY_EXA: *const c_void = std::ptr::null();
static mut REAL_LOAD_LIBRARY_EXW: *const c_void = std::ptr::null();
static mut REAL_LOAD_LIBRARY_W: *const c_void = std::ptr::null();
static mut REAL_GET_PROC_ADDRESS: *const c_void = std::ptr::null();

pub fn set_host(
    load_library_exa: *const c_void,
    load_library_exw: *const c_void,
    load_library_w: *const c_void,
    get_proc_address: *const c_void,
) {
    // SAFETY: called once before the title runs.
    unsafe {
        REAL_LOAD_LIBRARY_EXA = load_library_exa;
        REAL_LOAD_LIBRARY_EXW = load_library_exw;
        REAL_LOAD_LIBRARY_W = load_library_w;
        REAL_GET_PROC_ADDRESS = get_proc_address;
    }
}

type LoadLibraryExAFn = unsafe extern "system" fn(*const i8, *mut c_void, u32) -> *mut c_void;
type LoadLibraryExWFn = unsafe extern "system" fn(*const u16, *mut c_void, u32) -> *mut c_void;
type LoadLibraryWFn = unsafe extern "system" fn(*const u16) -> *mut c_void;
type GetProcAddressFn = unsafe extern "system" fn(*mut c_void, *const i8) -> *mut c_void;

/// A fake module handle for `xgameruntime.dll`.
static PSEUDO_HANDLE: u8 = 0;
fn pseudo_handle() -> *mut c_void {
    (&raw const PSEUDO_HANDLE).cast_mut().cast()
}

fn name_is(text: *const i8, expected: &str) -> bool {
    if text.is_null() {
        return false;
    }
    // SAFETY: the title passes a NUL-terminated string.
    unsafe {
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        std::str::from_utf8(std::slice::from_raw_parts(text.cast(), len))
            .is_ok_and(|s| s.eq_ignore_ascii_case(expected))
    }
}

fn name_str(text: *const i8) -> String {
    if text.is_null() {
        return "<null>".into();
    }
    // SAFETY: the title passes a NUL-terminated string.
    unsafe {
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        std::str::from_utf8(std::slice::from_raw_parts(text.cast(), len))
            .unwrap_or("<utf8>")
            .to_owned()
    }
}

pub extern "system" fn hle_LoadLibraryExA(name: *const i8, file: *mut c_void, flags: u32) -> *mut c_void {
    let n = name_str(name);
    if n.to_ascii_lowercase().contains("game") || n.to_ascii_lowercase().contains("runtime") {
        tracing::info!(name = n, "LoadLibraryExA");
    }
    if name_is(name, "xgameruntime.dll") {
        tracing::info!("serving xgameruntime.dll via HLE (LoadLibraryExA)");
        return pseudo_handle();
    }
    // SAFETY: forwarded to the host once set.
    let real: LoadLibraryExAFn = unsafe { std::mem::transmute(REAL_LOAD_LIBRARY_EXA) };
    if real as *const c_void == std::ptr::null() {
        return std::ptr::null_mut();
    }
    unsafe { real(name, file, flags) }
}

fn name_is_w(text: *const u16, expected: &str) -> bool {
    if text.is_null() {
        return false;
    }
    // SAFETY: the title passes a NUL-terminated wide string.
    unsafe {
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        s.eq_ignore_ascii_case(expected)
    }
}

pub extern "system" fn hle_LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void {
    if name_is_w(name, "xgameruntime.dll") {
        tracing::info!("serving xgameruntime.dll via HLE (LoadLibraryExW)");
        return pseudo_handle();
    }
    let real: LoadLibraryExWFn = unsafe { std::mem::transmute(REAL_LOAD_LIBRARY_EXW) };
    if real as *const c_void == std::ptr::null() {
        return std::ptr::null_mut();
    }
    unsafe { real(name, file, flags) }
}

pub extern "system" fn hle_LoadLibraryW(name: *const u16) -> *mut c_void {
    if name_is_w(name, "xgameruntime.dll") {
        tracing::info!("serving xgameruntime.dll via HLE (LoadLibraryW)");
        return pseudo_handle();
    }
    let real: LoadLibraryWFn = unsafe { std::mem::transmute(REAL_LOAD_LIBRARY_W) };
    if real as *const c_void == std::ptr::null() {
        return std::ptr::null_mut();
    }
    unsafe { real(name) }
}

pub extern "system" fn hle_GetProcAddress(module: *mut c_void, name: *const i8) -> *mut c_void {
    if module == pseudo_handle() {
        let n = name_str(name);
        tracing::info!(name = n, "GetProcAddress(xgameruntime)");
        if name_is(name, "InitializeApiImpl") {
            return InitializeApiImpl as *const c_void as *mut c_void;
        }
        if name_is(name, "InitializeApiImplEx") {
            return InitializeApiImplEx as *const c_void as *mut c_void;
        }
        if name_is(name, "InitializeApiImplEx2") {
            return InitializeApiImplEx2 as *const c_void as *mut c_void;
        }
        if name_is(name, "UninitializeApiImpl") {
            return UninitializeApiImpl as *const c_void as *mut c_void;
        }
        if name_is(name, "QueryApiImpl") {
            return QueryApiImpl as *const c_void as *mut c_void;
        }
        if name_is(name, "XErrorReport") {
            return XErrorReport as *const c_void as *mut c_void;
        }
        return std::ptr::null_mut();
    }
    let real: GetProcAddressFn = unsafe { std::mem::transmute(REAL_GET_PROC_ADDRESS) };
    if real as *const c_void == std::ptr::null() {
        return std::ptr::null_mut();
    }
    unsafe { real(module, name) }
}

// --- device type: the console model via the ConsoleMode registry key -------

static mut REAL_REG_OPEN_KEY_W: *const c_void = std::ptr::null();
static mut REAL_REG_QUERY_VALUE_W: *const c_void = std::ptr::null();
static mut REAL_REG_CLOSE_KEY: *const c_void = std::ptr::null();

pub fn set_host_registry(open: *const c_void, query: *const c_void, close: *const c_void) {
    // SAFETY: called once before the title runs.
    unsafe {
        REAL_REG_OPEN_KEY_W = open;
        REAL_REG_QUERY_VALUE_W = query;
        REAL_REG_CLOSE_KEY = close;
    }
}

type RegOpenKeyWFn = unsafe extern "system" fn(*mut c_void, *const u16, *mut *mut c_void) -> u32;
type RegQueryValueExWFn =
    unsafe extern "system" fn(*mut c_void, *const u16, *mut u32, *mut u32, *mut u8, *mut u32) -> u32;
type RegCloseKeyFn = unsafe extern "system" fn(*mut c_void) -> u32;

const LOCAL_MACHINE: *mut c_void = 0xffff_ffff_8000_0002_u64 as *mut c_void;
const CONSOLE_MODE_KEY: &str = r"Software\Microsoft\Windows NT\CurrentVersion\OEM";
const CONSOLE_MODE_VALUE: &str = "ConsoleMode";
/// Series X (the fork's `console::current`); 0x60 for Series S.
const CONSOLE_MODE_SERIES_X: u32 = 0x64;

static OEM_KEY: u8 = 0;
fn oem_key() -> *mut c_void {
    (&raw const OEM_KEY).cast_mut().cast()
}

fn wstr_is(text: *const u16, expected: &str) -> bool {
    if text.is_null() {
        return false;
    }
    // SAFETY: the title passes a NUL-terminated wide string.
    unsafe {
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
            .eq_ignore_ascii_case(expected)
    }
}

fn wstr_dump(text: *const u16) -> String {
    if text.is_null() {
        return "<null>".to_string();
    }
    // SAFETY: the title passes a NUL-terminated wide string.
    unsafe {
        let len = (0..=256).take_while(|&i| *text.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
    }
}

pub extern "system" fn hle_RegOpenKeyW(root: *mut c_void, sub: *const u16, out: *mut *mut c_void) -> u32 {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if n < 16 {
        tracing::info!(n, sub = %wstr_dump(sub), "RegOpenKeyW");
    }
    if root == LOCAL_MACHINE && wstr_is(sub, CONSOLE_MODE_KEY) && !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a key handle.
        unsafe { *out = oem_key() };
        return 0;
    }
    let real: RegOpenKeyWFn = unsafe { std::mem::transmute(REAL_REG_OPEN_KEY_W) };
    if real as *const c_void == std::ptr::null() {
        return 2;
    }
    unsafe { real(root, sub, out) }
}

pub extern "system" fn hle_RegQueryValueExW(
    key: *mut c_void,
    name: *const u16,
    _reserved: *mut u32,
    kind: *mut u32,
    data: *mut u8,
    size: *mut u32,
) -> u32 {
    if key == oem_key() {
        if !wstr_is(name, CONSOLE_MODE_VALUE) {
            return 2;
        }
        // SAFETY: the title passes valid or null pointers, sized by `size`.
        unsafe {
            if !kind.is_null() {
                kind.write(4);
            }
            if size.is_null() {
                return 0;
            }
            let room = size.read();
            size.write(4);
            if data.is_null() {
                return 0;
            }
            if room < 4 {
                return 234;
            }
            data.cast::<u32>().write_unaligned(CONSOLE_MODE_SERIES_X);
        }
        return 0;
    }
    let real: RegQueryValueExWFn = unsafe { std::mem::transmute(REAL_REG_QUERY_VALUE_W) };
    static NQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nq = NQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if nq < 16 {
        tracing::info!(nq, name = %wstr_dump(name), "RegQueryValueExW");
    }
    if real as *const c_void == std::ptr::null() {
        return 2;
    }
    unsafe { real(key, name, _reserved, kind, data, size) }
}

pub extern "system" fn hle_RegCloseKey(key: *mut c_void) -> u32 {
    if key == oem_key() {
        return 0;
    }
    let real: RegCloseKeyFn = unsafe { std::mem::transmute(REAL_REG_CLOSE_KEY) };
    if real as *const c_void == std::ptr::null() {
        return 2;
    }
    unsafe { real(key) }
}
