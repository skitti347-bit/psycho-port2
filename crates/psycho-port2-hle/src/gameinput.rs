//! `GameInput.dll`: input. Served by our HLE, not the host — the host DLL
//! drags in xgameruntime, which fails on module identity for a non-package
//! process. The factory is a stub that reports success and no devices.

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};

const S_OK: i32 = 0;
const E_INVALIDARG: i32 = 0x8007_0057u32 as i32;

/// COM object header: method table first, then a reference count.
#[repr(C)]
struct Object {
    vtable: *const Vtable,
    refs: AtomicU32,
}

#[repr(C)]
struct Vtable {
    slots: [*const c_void; 32],
}

unsafe extern "system" fn query_interface(this: *mut Object, _iid: *const u8, out: *mut *mut c_void) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: our object and a valid out-pointer.
    unsafe {
        *out = this as *mut c_void;
        (*this).refs.fetch_add(1, Ordering::Relaxed);
    }
    S_OK
}

unsafe extern "system" fn add_ref(this: *mut Object) -> u32 {
    unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn release(this: *mut Object) -> u32 {
    unsafe { &*this }.refs.fetch_sub(1, Ordering::AcqRel) - 1
}

macro_rules! ok_stub {
    ($($name:ident),*) => {
        $(unsafe extern "system" fn $name(_this: *mut c_void) -> i32 { S_OK })*
    };
}

ok_stub!(
    m3, m4, m5, m6, m7, m8, m9, m10, m11, m12, m13, m14, m15, m16, m17, m18, m19, m20, m21,
    m22, m23, m24, m25, m26, m27, m28, m29, m30, m31
);

static GAME_INPUT_VTABLE: Vtable = Vtable {
    slots: [
        query_interface as *const c_void,
        add_ref as *const c_void,
        release as *const c_void,
        m3 as *const c_void, m4 as *const c_void, m5 as *const c_void, m6 as *const c_void,
        m7 as *const c_void, m8 as *const c_void, m9 as *const c_void, m10 as *const c_void,
        m11 as *const c_void, m12 as *const c_void, m13 as *const c_void, m14 as *const c_void,
        m15 as *const c_void, m16 as *const c_void, m17 as *const c_void, m18 as *const c_void,
        m19 as *const c_void, m20 as *const c_void, m21 as *const c_void, m22 as *const c_void,
        m23 as *const c_void, m24 as *const c_void, m25 as *const c_void, m26 as *const c_void,
        m27 as *const c_void, m28 as *const c_void, m29 as *const c_void, m30 as *const c_void,
        m31 as *const c_void,
    ],
};

static GAME_INPUT: Object = Object {
    vtable: &GAME_INPUT_VTABLE,
    refs: AtomicU32::new(1),
};

// SAFETY: immutable after initialization.
unsafe impl Sync for Vtable {}
unsafe impl Sync for Object {}

/// `GameInputCreate` (ordinal 1).
pub extern "system" fn GameInputCreate(out: *mut *mut c_void) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: valid out-pointer; the factory is a static object.
    unsafe { *out = &GAME_INPUT as *const Object as *mut c_void };
    S_OK
}
