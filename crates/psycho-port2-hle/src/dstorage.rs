//! `XCRDAPI.dll`: DirectStorage. Built incrementally, COM-style.
//!
//! For M1 the factory is real (it hands out an `IDStorageFactoryX2` object),
//! but its methods are logging stubs: the title calls them and we see, slot
//! by slot, which ones it actually needs first. We implement them one at a
//! time from the log, instead of guessing the whole surface.

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

const S_OK: i32 = 0;
const E_NOTIMPL: i32 = 0x8000_4001u32 as i32;
const E_NOINTERFACE: i32 = 0x8000_4002u32 as i32;

/// `IDStorageFactoryX2` (`dstorage_xs.h`), the interface the title asks for:
/// GUID 62959d11-d45f-4884-a0a3-f7862ea243ae.
const FACTORY_IID: [u8; 16] = [
    0x11, 0x9d, 0x95, 0x62, 0x5f, 0xd4, 0x84, 0x48, 0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43,
    0xae,
];

const GENERIC_READ: u32 = 0x8000_0000;
const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_WRITE: u32 = 2;
const OPEN_EXISTING: u32 = 3;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
const INVALID_HANDLE_VALUE: *mut c_void = usize::MAX as *mut c_void;

/// COM object header: method table first, then a reference count.
#[repr(C)]
struct Object {
    vtable: *const Vtable,
    refs: AtomicU32,
}

#[repr(C)]
struct Vtable {
    slots: [*const c_void; 16],
}

// SAFETY: the factory and its vtable are immutable after initialization.
unsafe impl Sync for Vtable {}
unsafe impl Sync for Object {}

unsafe extern "system" fn query_interface(
    this: *mut Object,
    iid: *const u8,
    out: *mut *mut c_void,
) -> i32 {
    if iid.is_null() || out.is_null() {
        return E_NOINTERFACE;
    }
    // SAFETY: the title passes a 16-byte GUID.
    if unsafe { std::slice::from_raw_parts(iid, 16) } == FACTORY_IID {
        // SAFETY: `this` and `out` are the title's, and point at our object.
        unsafe {
            *out = this as *mut c_void;
            (*this).refs.fetch_add(1, Ordering::Relaxed);
        }
        S_OK
    } else {
        // SAFETY: as above.
        unsafe { *out = std::ptr::null_mut() };
        E_NOINTERFACE
    }
}

unsafe extern "system" fn add_ref(this: *mut Object) -> u32 {
    // SAFETY: an object we created and the title still holds.
    unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn release(this: *mut Object) -> u32 {
    // The factory is a static singleton, so nothing is freed.
    unsafe { &*this }.refs.fetch_sub(1, Ordering::AcqRel) - 1
}

/// `IDStorageFactory::SetStagingBufferSize` (slot 8): the title tells us how
/// much compressed source may be in flight. Noted, not acted on yet.
unsafe extern "system" fn set_staging_buffer_size(_this: *mut c_void, size: u32) -> i32 {
    tracing::info!(size, "SetStagingBufferSize");
    S_OK
}

// ---- OpenFile + IDStorageFile (implemented because the title needs it to
// open its .rpf packages during the boot registry lookup). The host CreateFileW
// pointer (with the G:->dump redirect) and GetFileInformationByHandle are set
// by the loader via `set_host`.

static HOST_CREATE_FILE_W: AtomicU64 = AtomicU64::new(0);
static HOST_GET_FILE_INFO: AtomicU64 = AtomicU64::new(0);

pub fn set_host(create_file_w: *const c_void, get_file_info: *const c_void) {
    HOST_CREATE_FILE_W.store(create_file_w as u64, Ordering::Relaxed);
    HOST_GET_FILE_INFO.store(get_file_info as u64, Ordering::Relaxed);
}

#[repr(C)]
struct FileObject {
    vtable: *const FileVtable,
    refs: AtomicU32,
    handle: *mut c_void,
}

#[repr(C)]
struct FileVtable {
    slots: [*const c_void; 16],
}

unsafe impl Sync for FileVtable {}
unsafe impl Sync for FileObject {}

unsafe extern "system" fn file_query_interface(
    this: *mut FileObject,
    _iid: *const u8,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_NOINTERFACE;
    }
    unsafe {
        *out = this as *mut c_void;
        (*this).refs.fetch_add(1, Ordering::Relaxed);
    }
    S_OK
}

unsafe extern "system" fn file_add_ref(this: *mut FileObject) -> u32 {
    unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn file_release(this: *mut FileObject) -> u32 {
    unsafe { &*this }.refs.fetch_sub(1, Ordering::AcqRel) - 1
}

unsafe extern "system" fn file_close(_this: *mut FileObject) {
    // Handle intentionally leaked for now (boot harness).
}

unsafe extern "system" fn file_get_info(this: *mut FileObject, out: *mut c_void) -> i32 {
    tracing::info!("IDStorageFile::GetFileInformation");
    type F = unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32;
    let real: F = std::mem::transmute(HOST_GET_FILE_INFO.load(Ordering::Relaxed));
    let ok = real((*this).handle, out);
    if ok == 0 {
        return 0x8007_0005u32 as i32; // E_FAIL
    }
    S_OK
}

unsafe extern "system" fn file_stub(_this: *mut FileObject) -> i32 {
    tracing::warn!("IDStorageFile method called (stub, slot >= 5)");
    E_NOTIMPL
}

static FILE_VTABLE: FileVtable = FileVtable {
    slots: [
        file_query_interface as *const c_void,
        file_add_ref as *const c_void,
        file_release as *const c_void,
        file_close as *const c_void,
        file_get_info as *const c_void,
        file_stub as *const c_void,
        file_stub as *const c_void,
        file_stub as *const c_void,
        file_stub as *const c_void,
        file_stub as *const c_void,
        file_stub as *const c_void,
        file_stub as *const c_void,
        file_stub as *const c_void,
        file_stub as *const c_void,
        file_stub as *const c_void,
        file_stub as *const c_void,
    ],
};

/// `IDStorageFactory::OpenFile` (slot 4): open a package via the redirected
/// CreateFileW and hand back a minimal `IDStorageFile`.
unsafe extern "system" fn open_file(
    _this: *mut c_void,
    path: *const u16,
    _iid: *const u8,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_NOINTERFACE;
    }
    unsafe { *out = std::ptr::null_mut() };

    type F = unsafe extern "system" fn(*const u16, u32, u32, *mut c_void, u32, u32, *mut c_void) -> *mut c_void;
    let create: F = std::mem::transmute(HOST_CREATE_FILE_W.load(Ordering::Relaxed));
    let handle = create(
        path,
        GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        std::ptr::null_mut(),
        OPEN_EXISTING,
        FILE_ATTRIBUTE_NORMAL,
        std::ptr::null_mut(),
    );
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        tracing::warn!("OpenFile failed (not found or access denied)");
        return E_NOTIMPL;
    }
    let obj: &'static FileObject = Box::leak(Box::new(FileObject {
        vtable: &FILE_VTABLE,
        refs: AtomicU32::new(1),
        handle,
    }));
    unsafe { *out = obj as *const FileObject as *mut c_void };
    tracing::info!("OpenFile OK");
    S_OK
}

macro_rules! stub_methods {
    ($(($slot:literal, $name:ident)),*) => {
        $(
            unsafe extern "system" fn $name(_this: *mut c_void) -> i32 {
                tracing::warn!(slot = $slot, "IDStorageFactory method called (stub)");
                E_NOTIMPL
            }
        )*
    };
}

stub_methods!(
    (3, method3),
    (6, method6),
    (7, method7),
    (9, method9),
    (11, method11),
    (12, method12),
    (13, method13),
    (14, method14),
    (15, method15)
);

// ---- CreateQueue (slot 10): a minimal no-op IDStorageQueue so the title can
// proceed. Every request method returns S_OK (reads are not yet performed).

#[repr(C)]
struct QueueObject {
    vtable: *const QueueVtable,
    refs: AtomicU32,
}

#[repr(C)]
struct QueueVtable {
    slots: [*const c_void; 16],
}

unsafe impl Sync for QueueVtable {}
unsafe impl Sync for QueueObject {}

unsafe extern "system" fn queue_qi(
    this: *mut QueueObject,
    _iid: *const u8,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_NOINTERFACE;
    }
    unsafe {
        *out = this as *mut c_void;
        (*this).refs.fetch_add(1, Ordering::Relaxed);
    }
    S_OK
}

unsafe extern "system" fn queue_add_ref(this: *mut QueueObject) -> u32 {
    unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn queue_release(this: *mut QueueObject) -> u32 {
    unsafe { &*this }.refs.fetch_sub(1, Ordering::AcqRel) - 1
}


/// Slot 3 = EnqueueRequest. Dump the raw request bytes so the DSTORAGE_REQUEST
/// layout the title uses can be derived from real data instead of the header
/// guesswork, then behave as a no-op (the read is implemented next).
unsafe extern "system" fn q_enqueue(_t: *mut c_void, req: *const u8) -> i32 {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    if n < 3 && !req.is_null() {
        let mut buf = [0u8; 0x38];
        std::ptr::copy_nonoverlapping(req, buf.as_mut_ptr(), 0x38);
        let hex: Vec<String> = buf.iter().map(|b| format!("{:02x}", b)).collect();
        tracing::warn!(dump = hex.join(""), n, "EnqueueRequest dump");
    }
    S_OK
}

unsafe extern "system" fn queue_stub(_this: *mut QueueObject) -> i32 {
    S_OK
}

macro_rules! queue_log_stubs {
    ($(($slot:literal, $name:ident)),*) => {
        $(
            unsafe extern "system" fn $name(_t: *mut c_void) -> i32 {
                tracing::warn!(slot = $slot, "IDStorageQueue method (stub)");
                S_OK
            }
        )*
    };
}

queue_log_stubs!(
    (3, q3), (4, q4), (5, q5), (6, q6), (7, q7),
    (8, q8), (9, q9), (10, q10), (11, q11), (12, q12),
    (13, q13), (14, q14), (15, q15)
);

static QUEUE_VTABLE: QueueVtable = QueueVtable {
    slots: [
        queue_qi as *const c_void,
        queue_add_ref as *const c_void,
        queue_release as *const c_void,
        q_enqueue as *const c_void,
        q4 as *const c_void,
        q5 as *const c_void,
        q6 as *const c_void,
        q7 as *const c_void,
        q8 as *const c_void,
        q9 as *const c_void,
        q10 as *const c_void,
        q11 as *const c_void,
        q12 as *const c_void,
        q13 as *const c_void,
        q14 as *const c_void,
        q15 as *const c_void,
    ],
};

/// `IDStorageFactory::CreateQueue` (slot 10): hand back a no-op queue.
unsafe extern "system" fn create_queue(
    _this: *mut c_void,
    _desc: *const c_void,
    _iid: *const u8,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_NOINTERFACE;
    }
    let q = Box::leak(Box::new(QueueObject {
        vtable: &QUEUE_VTABLE,
        refs: AtomicU32::new(1),
    }));
    unsafe { *out = q as *const QueueObject as *mut c_void };
    tracing::info!("CreateQueue OK");
    S_OK
}

/// Slot-5 sub-object: the title's sync loop (0x4f65820) asks its vtable+0x18
/// whether work is ready; our generic queue stub answered S_OK (0 = "not
/// ready") so the wait spun forever. Report ready.
unsafe extern "system" fn slot5_ready(_this: *mut c_void) -> i32 {
    1
}

static SLOT5_VTABLE: QueueVtable = QueueVtable {
    slots: [
        queue_qi as *const c_void,
        queue_add_ref as *const c_void,
        queue_release as *const c_void,
        slot5_ready as *const c_void,
        queue_stub as *const c_void,
        queue_stub as *const c_void,
        queue_stub as *const c_void,
        queue_stub as *const c_void,
        queue_stub as *const c_void,
        queue_stub as *const c_void,
        queue_stub as *const c_void,
        queue_stub as *const c_void,
        queue_stub as *const c_void,
        queue_stub as *const c_void,
        queue_stub as *const c_void,
        queue_stub as *const c_void,
    ],
};

/// `IDStorageFactoryX2` slot 5: the title uses it to create the sub-object it
/// stores at sdsm+0x30 (called with out-pointer as the 5th arg). Returning
/// E_NOTIMPL left that field NULL and the title crashed dereferencing it, so
/// hand back a live stub object instead.
unsafe extern "system" fn method5(
    _this: *mut c_void,
    _a: u64,
    _b: *const c_void,
    _c: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    let q = Box::leak(Box::new(QueueObject {
        vtable: &SLOT5_VTABLE,
        refs: AtomicU32::new(1),
    }));
    if !out.is_null() {
        unsafe { *out = q as *const QueueObject as *mut c_void };
    }
    tracing::warn!(
        out = format!("{:#x}", out as usize),
        obj = format!("{:#x}", q as *const QueueObject as usize),
        "IDStorageFactory slot5 -> stub object"
    );
    S_OK
}

static FACTORY_VTABLE: Vtable = Vtable {
    slots: [
        query_interface as *const c_void,
        add_ref as *const c_void,
        release as *const c_void,
        method3 as *const c_void,
        open_file as *const c_void,
        method5 as *const c_void,
        method6 as *const c_void,
        method7 as *const c_void,
        set_staging_buffer_size as *const c_void,
        method9 as *const c_void,
        create_queue as *const c_void,
        method11 as *const c_void,
        method12 as *const c_void,
        method13 as *const c_void,
        method14 as *const c_void,
        method15 as *const c_void,
    ],
};

static FACTORY: Object = Object {
    vtable: &FACTORY_VTABLE,
    refs: AtomicU32::new(1),
};

pub extern "system" fn DStorageGetFactory(iid: *const u8, out: *mut *mut c_void) -> i32 {
    if out.is_null() {
        return E_NOINTERFACE;
    }
    if !iid.is_null() {
        // SAFETY: the title passes a 16-byte GUID (null tolerated).
        if unsafe { std::slice::from_raw_parts(iid, 16) } != FACTORY_IID {
            // SAFETY: valid out-pointer.
            unsafe { *out = std::ptr::null_mut() };
            return E_NOINTERFACE;
        }
    }
    // SAFETY: the factory is a valid static object.
    unsafe { *out = &FACTORY as *const Object as *mut c_void };
    S_OK
}
