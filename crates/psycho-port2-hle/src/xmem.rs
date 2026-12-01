//! `xmem.dll`: console memory on host memory.
//!
//! For M1 the allocations are plain host `VirtualAlloc`; the tracker records
//! each one's class so the memory-first manager has data from the first call.

#![allow(non_snake_case)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile3, MEM_ADDRESS_REQUIREMENTS, MEM_COMMIT, MEM_EXTENDED_PARAMETER,
    MEM_RELEASE, MEM_REPLACE_PLACEHOLDER, MEM_RESERVE, MEM_RESERVE_PLACEHOLDER,
    MemExtendedParameterAddressRequirements, PAGE_NOACCESS, PAGE_READWRITE, SEC_RESERVE, VirtualAlloc,
    VirtualAlloc2, VirtualFree,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use crate::memory;

/// Host protection bits; console-only bits live above this mask.
const HOST_PROTECTION: u32 = 0x1ff;
const GRAPHICS_PROTECTION: u32 = 0x7_F800;

/// Console large-page bits.
const PAGES_2M: u32 = 0x2000_0000;
const PAGES_64K: u32 = PAGES_2M | 0x40_0000;
/// Physical-page size: 64 KiB, and the number of 4 KiB frames it spans.
const PAGE: usize = 64 * 1024;
const FRAMES: usize = PAGE >> 12;

/// One entry in the physical-page table: a pagefile-backed section and the
/// byte offset of the page inside it.
struct PageEntry {
    handle: usize,
    offset: u64,
}

static PAGE_TABLE: std::sync::LazyLock<Mutex<HashMap<usize, PageEntry>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_PAGE: AtomicUsize = AtomicUsize::new(0);

fn map_protect(protect: u32) -> u32 {
    match protect & HOST_PROTECTION {
        // A caller that set only graphics bits asked for readable memory.
        0 if protect & GRAPHICS_PROTECTION != 0 => PAGE_READWRITE,
        0 => PAGE_NOACCESS,
        p => p,
    }
}

/// The address range the console allows for a `flags` request: the low 4 GiB
/// for 32-bit graphics memory; otherwise 40 bits by default, or a field-
/// narrowed range read from bits 12-14.
fn address_range(flags: u64) -> (usize, usize) {
    const ADDRESS_32BIT: u64 = 4;
    match (flags & ADDRESS_32BIT, flags >> 12 & 7) {
        (0, 0) => (1 << 32, (1 << 40) - 1),
        (0, field) => (1 << 32, (1 << (47 - field)) - 1),
        _ => (0, u32::MAX as usize),
    }
}

pub extern "system" fn XMemVirtualAlloc(
    base: *mut c_void,
    size: usize,
    kind: u32,
    flags: u64,
    protect: u32,
) -> *mut c_void {
    // Console code reserves huge 64K-page pools and then writes into them
    // without an explicit commit (commit-on-touch, unified memory). A real
    // MEM_RESERVE_PLACEHOLDER cannot be committed from outside, so the loader's
    // demand-map could never back those pages. Reserve normally instead and let
    // the demand-map commit each block as the title touches it.
    let placeholder = kind & PAGES_64K == PAGES_64K && kind & MEM_COMMIT == 0;
    let alloc_type = if kind & MEM_COMMIT != 0 {
        MEM_COMMIT | MEM_RESERVE
    } else {
        MEM_RESERVE
    };
    let protect_final = if placeholder {
        PAGE_READWRITE
    } else {
        map_protect(protect)
    };

    let (lowest, highest) = address_range(flags);
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: lowest as *mut c_void,
        HighestEndingAddress: highest as *mut c_void,
        Alignment: 0,
    };
    let mut ext = MEM_EXTENDED_PARAMETER::default();
    ext.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    ext.Anonymous2.Pointer = (&raw mut requirements).cast();

    // SAFETY: fresh extended parameter; the pseudo-handle means this process.
    let mut addr = unsafe {
        VirtualAlloc2(
            GetCurrentProcess(),
            base,
            size,
            alloc_type,
            protect_final,
            &mut ext,
            1,
        )
    };
    if addr.is_null() {
        // The Xbox address requirements (e.g. the 32-bit range for flags 0x27)
        // are unsatisfiable on PC; retry allocating anywhere (null base + no
        // address requirements), so the low-4GiB pool exhaustion doesn't abort
        // the boot.
        addr = unsafe {
            VirtualAlloc2(
                GetCurrentProcess(),
                std::ptr::null_mut(),
                size,
                alloc_type,
                protect_final,
                std::ptr::null_mut(),
                0,
            )
        };
    }
    tracing::debug!(
        size,
        kind = format!("{kind:#x}"),
        flags = format!("{flags:#x}"),
        alloc_type = format!("{alloc_type:#x}"),
        result = if addr.is_null() { "null" } else { "ok" },
        error = std::io::Error::last_os_error().raw_os_error(),
        "XMemVirtualAlloc"
    );
    if !addr.is_null() {
        memory::record(addr as usize, size, memory::classify_va(protect));
    } else {
        tracing::warn!(
            size,
            kind = format!("{kind:#x}"),
            flags = format!("{flags:#x}"),
            alloc_type = format!("{alloc_type:#x}"),
            "XMemVirtualAlloc FAILED (null)"
        );
    }
    addr
}

pub extern "system" fn XMemAlloc(size: usize, attributes: u64) -> *mut c_void {
    // SAFETY: plain allocation.
    let addr = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            size,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        )
    };
    if !addr.is_null() {
        memory::record(addr as usize, size, memory::classify_alloc(attributes));
    }
    addr
}

pub extern "system" fn XMemAllocDefault(size: usize, attributes: u64) -> *mut c_void {
    XMemAlloc(size, attributes)
}

pub extern "system" fn XMemFree(address: *mut c_void, _attributes: u64) {
    if address.is_null() {
        return;
    }
    // Only free memory we actually handed out. The title may pass host-heap
    // pointers (e.g. from its own operator new fallback) here; releasing those
    // with VirtualFree would tear down the Windows heap and corrupt it.
    if !memory::contains(address as usize) {
        tracing::warn!(address = format!("{:#x}", address as usize), "XMemFree: refusing unknown pointer");
        return;
    }
    // SAFETY: `address` came from one of our allocators.
    unsafe { VirtualFree(address, 0, MEM_RELEASE) };
    memory::forget(address as usize);
}

pub extern "system" fn XMemFreeDefault(address: *mut c_void, attributes: u64) {
    XMemFree(address, attributes);
}

pub extern "system" fn XMemIsToolsMemAvailable() -> i32 {
    1
}

pub extern "system" fn XMemTransferMemory(_kind: u32, _size: usize) -> i32 {
    1
}

/// Allocates `count` physical pages from a pagefile-backed section, writing
/// their page numbers (4 KiB frames) to `pages`.
pub extern "system" fn XMemAllocatePhysicalPages(
    _flags: u64,
    count: *mut usize,
    pages: *mut usize,
) -> i32 {
    if count.is_null() || pages.is_null() {
        return 0;
    }
    // SAFETY: checked non-null.
    let n = unsafe { *count };
    let Some(size) = n.checked_mul(PAGE).filter(|&s| s > 0) else {
        return 0;
    };
    // A pagefile-backed section: its pages commit when first mapped/touched.
    // SAFETY: plain section creation.
    let handle = unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            PAGE_READWRITE | SEC_RESERVE,
            (size as u64 >> 32) as u32,
            size as u32,
            std::ptr::null(),
        )
    };
    if handle.is_null() {
        return 0;
    }
    let mut table = PAGE_TABLE.lock().unwrap();
    let first = NEXT_PAGE.fetch_add(n * FRAMES, Ordering::SeqCst);
    for i in 0..n {
        let page_number = first + i * FRAMES;
        table.insert(
            page_number,
            PageEntry {
                handle: handle as usize,
                offset: (i * PAGE) as u64,
            },
        );
        // SAFETY: `pages` has room for `count` page numbers.
        unsafe { pages.add(i).write(page_number) };
    }
    1
}

pub extern "system" fn XMemFreePhysicalPages(n: usize, pages: *const usize) -> i32 {
    if pages.is_null() {
        return 1;
    }
    let mut table = PAGE_TABLE.lock().unwrap();
    for i in 0..n {
        // SAFETY: the title passes `n` page numbers.
        let page_number = unsafe { *pages.add(i) };
        table.remove(&page_number);
    }
    1
}

/// Maps `n` physical pages into a placeholder reservation. Physical-page
/// residency is a console concept (unified memory); the title's descriptor
/// writes are handled by the VirtualFree hook (which keeps the heap region
/// committed), so this can stay a no-op that returns the address.
pub extern "system" fn XMemMapPhysicalPages(
    address: *mut c_void,
    n: usize,
    pages: *const usize,
) -> *mut c_void {
    if address.is_null() {
        return std::ptr::null_mut();
    }
    let _ = pages;
    // On console this maps `n` physical 64 KiB pages into `address`. On PC the
    // physical pages don't exist, but the title still touches the range, so we
    // commit it (reserve-then-commit if the region is free).
    let size = n.max(1) * PAGE;
    unsafe {
        let r = VirtualAlloc(address as *const c_void, size, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
        let mut r2 = r;
        if r.is_null() {
            r2 = VirtualAlloc(address as *const c_void, size, MEM_COMMIT, PAGE_READWRITE);
            if r2.is_null() {
                // Placeholder reservation (the title reserved the range with
                // VirtualAlloc2/MEM_RESERVE_PLACEHOLDER): map a pagefile-backed
                // section into it instead of failing.
                let sec = CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    std::ptr::null(),
                    PAGE_READWRITE,
                    (size as u64 >> 32) as u32,
                    size as u32,
                    std::ptr::null(),
                );
                let view = if sec.is_null() {
                    std::ptr::null_mut()
                } else {
                    MapViewOfFile3(
                        sec as *mut c_void,
                        GetCurrentProcess(),
                        address as *mut c_void,
                        0,
                        size,
                        MEM_REPLACE_PLACEHOLDER,
                        PAGE_READWRITE,
                        std::ptr::null_mut(),
                        0,
                    ).Value
                };
                tracing::info!(
                    addr = format!("{:#x}", address as usize),
                    mapped = !view.is_null(),
                    "XMemMapPhysicalPages placeholder-fallback"
                );
            }
        }
        tracing::info!(
            addr = format!("{:#x}", address as usize),
            n, size,
            ok = !r.is_null(),
            committed = !r2.is_null(),
            "XMemMapPhysicalPages"
        );
    }
    address
}

pub extern "system" fn XMemMapPhysicalPagesScatter(
    addresses: *const *mut c_void,
    n: usize,
    pages: *const usize,
) -> i32 {
    if addresses.is_null() || n == 0 {
        return 0;
    }
    let _ = pages;
    // Same as XMemMapPhysicalPages, one 64 KiB page per address.
    unsafe {
        for i in 0..n {
            let addr = *addresses.add(i);
            if addr.is_null() {
                continue;
            }
            let r = VirtualAlloc(addr as *const c_void, 0x10000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
            if r.is_null() {
                VirtualAlloc(addr as *const c_void, 0x10000, MEM_COMMIT, PAGE_READWRITE);
            }
        }
    }
    1
}
