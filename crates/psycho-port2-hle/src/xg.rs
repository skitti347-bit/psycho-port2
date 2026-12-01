//! `xg_xs.dll`: Xbox Graphics texture-address computer and swizzle helpers.
//!
//! Minimal for boot: `XGCreateTextureComputer` returns a refcounted object whose
//! methods are no-ops (real tiling/microtiling is deferred). The title only
//! needs a non-null object so its texture-prep loop can proceed.

#![allow(non_snake_case)]

use std::ffi::c_void;

#[repr(C)]
struct TextureComputer {
    vtable: *const TextureComputerVtable,
    ref_count: u32,
    _pad: u32,
}

#[repr(C)]
struct TextureComputerVtable {
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    // slots 2..16: GetResourceLayout, GetResourceSizeBytes, GetResourceBaseAlignmentBytes,
    // GetMipLevelOffsetBytes, GetTexelElementOffsetBytes, GetTexelCoordinate,
    // CopyIntoSubresource, CopyWithinResource, CopyLinearToSwizzled, ...
    slots: [*const c_void; 14],
}

unsafe impl Sync for TextureComputer {}
unsafe impl Sync for TextureComputerVtable {}

unsafe extern "system" fn tc_add_ref(_t: *mut c_void) -> u32 {
    1
}
unsafe extern "system" fn tc_release(_t: *mut c_void) -> u32 {
    1
}
unsafe extern "system" fn tc_stub(_t: *mut c_void) -> i64 {
    0
}

static TEXTURE_COMPUTER_VTABLE: TextureComputerVtable = TextureComputerVtable {
    add_ref: tc_add_ref,
    release: tc_release,
    slots: [tc_stub as *const c_void; 14],
};

/// XGCreateTextureComputer -> a refcounted no-op texture-address computer.
pub unsafe extern "system" fn XGCreateTextureComputer(
    _p_desc: *const c_void,
    pp_computer: *mut *mut c_void,
) -> i32 {
    if pp_computer.is_null() {
        return 0x8007_0057u32 as i32; // E_INVALIDARG
    }
    let tc = Box::leak(Box::new(TextureComputer {
        vtable: &TEXTURE_COMPUTER_VTABLE,
        ref_count: 1,
        _pad: 0,
    }));
    *pp_computer = tc as *const TextureComputer as *mut c_void;
    0 // S_OK
}

/// XGSuggestSwizzleMode -> default swizzle (no-op).
pub unsafe extern "system" fn XGSuggestSwizzleMode() -> u32 {
    0
}
