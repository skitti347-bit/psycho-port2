//! Maps the title image and runs its entry point with our own import binding.
//!
//! M0 strategy, minimal and memory-first:
//! 1. Patch a copy of the image: mark it a DLL, clear its entry point and
//!    import directory, detach TLS callbacks. The Windows loader then maps,
//!    relocates and registers unwind/static-TLS, but runs nothing and
//!    resolves nothing.
//! 2. Load that copy as a module (nothing runs: no entry, no imports).
//! 3. Bind every import slot ourselves: host Win32 via GetProcAddress,
//!    everything else (the console APIs) to a generated logging stub.
//! 4. Call the original entry point.

use std::ffi::{c_void, CString};
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};

use anyhow::{bail, Context, Result};
use psycho_port2_pe::Image;

use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, FlushInstructionCache, EXCEPTION_POINTERS,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryA, LoadLibraryExA, SetDllDirectoryW,
};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ,
    PAGE_EXECUTE_READWRITE, PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect, VirtualQuery,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// One unresolved (console) import: logged on first call, returns 0.
struct ImportSite {
    dll: String,
    symbol: String,
    calls: AtomicU64,
}

static STUB_CALLS: AtomicU64 = AtomicU64::new(0);
static IMAGE_BASE: AtomicU64 = AtomicU64::new(0);
static EXE_BASE: AtomicU64 = AtomicU64::new(0);

// ---- Content path redirect -------------------------------------------------
// The title reads its packages from the Xbox content root "G:/", which does
// not exist on this PC. Rewrite "G:<rest>" -> "<dump>/<rest>" in the file
// APIs the title uses to enumerate/open its .rpf packages.

static REDIRECT_TO: AtomicU64 = AtomicU64::new(0); // *mut u16, leaked wide prefix
static REDIRECT_COUNT: AtomicU64 = AtomicU64::new(0);
static REAL_CREATEFILEW: AtomicU64 = AtomicU64::new(0);
static REAL_READFILE: AtomicU64 = AtomicU64::new(0);
static REAL_FINDFIRSTFILEW: AtomicU64 = AtomicU64::new(0);
static REAL_GETFILEATTRIBUTESW: AtomicU64 = AtomicU64::new(0);
static HOST_IS_BAD_READ_PTR: AtomicU64 = AtomicU64::new(0);
/// GetModuleHandleExA / GetModuleFileNameA, used by the VEH to name the module
/// that owns a crashing RIP when it is outside the title image.
static HOST_GMHE: AtomicU64 = AtomicU64::new(0);
static HOST_GMFN: AtomicU64 = AtomicU64::new(0);
/// Demand-mapping of console unified-memory windows (see the VEH).
static GPU_DEMAND_MAPS: AtomicU64 = AtomicU64::new(0);
static ASSERT_SKIPS: AtomicU64 = AtomicU64::new(0);
static LAST_DEMAND_FAULT: AtomicU64 = AtomicU64::new(0);
static DEMAND_FAULT_REPEAT: AtomicU64 = AtomicU64::new(0);
static REAL_VIRTUALFREE: AtomicU64 = AtomicU64::new(0);
static REAL_REGISTERCLASSEXA: AtomicU64 = AtomicU64::new(0);
static REAL_CREATEWINDOWEXA: AtomicU64 = AtomicU64::new(0);

// ---- Trace breakpoints -----------------------------------------------------
// RVAs patched to int3 at startup so the VEH logs when the title reaches them
// (boot diagnostic). The original byte is restored and the instruction re-runs;
// we deliberately do not re-arm, so each site logs only its first hit.
static TRACE_RVAS: [usize; 13] = [
    0x22372c0, // RPF registration
    0xfc21c0,  // RPF parse (magic check + object)
    0xfc2490,  // archive "load" method (vtable[1])
    0xfc2540,  // load-object ctor
    0x1fb2600, // RPF magic validator (checks [r9] == 0x52504639)
    0xfc2530,  // load-ready predicate (checks [rcx+0x30])
    0x162b780, // config parser (reads [0x74530b0] as a string)
    0x4f657e6, // call site of the sdsm sync check (0x4f65820)
    0x4f65829, // sdsm sync check: cmp byte [rdx+0x78],1  (rdx = sdsm)
    0x4f658b7, // sdsm sync fail path (returns FALSE)
    0x4fac3cf, // allocator dispatch (rcx = allocator object, [rcx] = vtable)
    0xabfda9,  // footprint helper: call [rax+0x360] (rax = vtable)
    0xabfe15,  // footprint helper assert gate: cmp dword [rsi+4],0 (rsi = out struct)
];
// Trace boot-progress breakpoints (logged by the VEH; see TRACE_RVAS).
static TRACE_ORIG: [AtomicU8; 13] = [
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
];

unsafe fn install_trace_breakpoints(base: usize, image_size: usize) {
    for (i, &rva) in TRACE_RVAS.iter().enumerate() {
        let p = (base + rva) as *mut u8;
        TRACE_ORIG[i].store(std::ptr::read_volatile(p), Ordering::Relaxed);
        std::ptr::write_volatile(p, 0xCCu8);
    }
    FlushInstructionCache(GetCurrentProcess(), base as _, image_size);
}

unsafe fn wide_strlen(p: *const u16) -> usize {
    let mut n = 0;
    while *p.add(n) != 0 {
        n += 1;
    }
    n
}

unsafe fn wide_to_string(p: *const u16) -> String {
    if p.is_null() {
        return "<null>".to_string();
    }
    let len = wide_strlen(p);
    String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
}

/// Sets the redirect prefix (the dump dir, forward slashes, trailing slash).
fn set_redirect_target(dir: &std::path::Path) {
    let mut s = dir.to_string_lossy().replace('\\', "/");
    if !s.ends_with('/') {
        s.push('/');
    }
    let mut w: Vec<u16> = s.encode_utf16().collect();
    w.push(0);
    let ptr = w.as_ptr();
    std::mem::forget(w);
    REDIRECT_TO.store(ptr as u64, Ordering::Relaxed);
}

/// Rewrites "G:<rest>" (any case) to "<redirect prefix><rest>". Leaks the
/// result (fine for a short-lived boot). Returns the input if not "G:".
unsafe fn redirect_w(path: *const u16) -> *const u16 {
    if path.is_null() {
        return path;
    }
    let c0 = *path;
    if (c0 == 'G' as u16 || c0 == 'g' as u16) && *path.add(1) == ':' as u16 {
        let base = REDIRECT_TO.load(Ordering::Relaxed) as *const u16;
        if base.is_null() {
            return path;
        }
        let rest = path.add(2);
        let base_len = wide_strlen(base);
        let rest_len = wide_strlen(rest);
        let mut out: Vec<u16> = Vec::with_capacity(base_len + rest_len + 1);
        for i in 0..base_len {
            out.push(*base.add(i));
        }
        for i in 0..rest_len {
            out.push(*rest.add(i));
        }
        out.push(0);
        let n = REDIRECT_COUNT.fetch_add(1, Ordering::Relaxed);
        if n < 8 {
            tracing::info!(
                from = format!("G:{}", String::from_utf16_lossy(std::slice::from_raw_parts(rest, rest_len))),
                "redirected G: path"
            );
        }
        let ptr = out.as_ptr();
        std::mem::forget(out);
        return ptr;
    }
    path
}

unsafe extern "system" fn w_CreateFileW(
    path: *const u16,
    access: u32,
    share: u32,
    sec: *mut c_void,
    creation: u32,
    flags: u32,
    template: *mut c_void,
) -> *mut c_void {
    type F = unsafe extern "system" fn(*const u16, u32, u32, *mut c_void, u32, u32, *mut c_void) -> *mut c_void;
    let real: F = std::mem::transmute(REAL_CREATEFILEW.load(Ordering::Relaxed));
    real(redirect_w(path), access, share, sec, creation, flags, template)
}

/// VirtualAlloc hook: the title reserves address space itself (console code
/// assumes commit-on-touch), so log every reservation and keep the ranges we
/// hand out, letting the VEH commit pages lazily instead of dying.
static REAL_VIRTUALALLOC: AtomicU64 = AtomicU64::new(0);

unsafe extern "system" fn w_VirtualAlloc(
    addr: *const c_void,
    size: usize,
    typ: u32,
    protect: u32,
) -> *mut c_void {
    static N: AtomicU64 = AtomicU64::new(0);
    type F = unsafe extern "system" fn(*const c_void, usize, u32, u32) -> *mut c_void;
    let real: F = std::mem::transmute(REAL_VIRTUALALLOC.load(Ordering::Relaxed));
    let r = real(addr, size, typ, protect);
    let n = N.fetch_add(1, Ordering::Relaxed);
    if n < 200 {
        tracing::warn!(
            req = format!("{:#x}", addr as usize),
            size = format!("{:#x}", size),
            typ = format!("{:#x}", typ),
            protect = format!("{:#x}", protect),
            got = format!("{:#x}", r as usize),
            "VirtualAlloc"
        );
    }
    r
}

unsafe extern "system" fn w_ReadFile(
    handle: *mut c_void,
    buf: *mut c_void,
    size: u32,
    read: *mut u32,
    overlap: *mut c_void,
) -> i32 {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    type F = unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *mut u32, *mut c_void) -> i32;
    let real: F = std::mem::transmute(REAL_READFILE.load(Ordering::Relaxed));
    let r = real(handle, buf, size, read, overlap);
    if n < 80 {
        let got = if read.is_null() {
            0
        } else {
            std::ptr::read_volatile(read)
        };
        tracing::warn!(n, handle = format!("{:#x}", handle as usize), size, result = r, got, "ReadFile");
    }
    r
}

unsafe extern "system" fn w_FindFirstFileW(path: *const u16, data: *mut c_void) -> *mut c_void {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    if n < 40 {
        tracing::warn!(n, path = %wide_to_string(path), "FindFirstFileW");
    }
    type F = unsafe extern "system" fn(*const u16, *mut c_void) -> *mut c_void;
    let real: F = std::mem::transmute(REAL_FINDFIRSTFILEW.load(Ordering::Relaxed));
    real(redirect_w(path), data)
}

unsafe extern "system" fn w_GetFileAttributesW(path: *const u16) -> u32 {
    type F = unsafe extern "system" fn(*const u16) -> u32;
    let real: F = std::mem::transmute(REAL_GETFILEATTRIBUTESW.load(Ordering::Relaxed));
    real(redirect_w(path))
}

// Xbox VirtualFree: the title passes dwFreeType 0x8002 = MEM_RELEASE|0x2, where
// 0x2 is not a PC flag (Xbox physical-page model) and dwSize is non-zero with
// MEM_RELEASE (invalid on PC). Clear the 0x2 bit and force dwSize=0 on release.
// The VA is reclaimed here; XMemMapPhysicalPages re-commits the region later
// when the game re-maps it (e.g. the descriptor heap it writes directly).
unsafe extern "system" fn w_VirtualFree(ptr: *mut c_void, size: usize, free_type: u32) -> i32 {
    type F = unsafe extern "system" fn(*mut c_void, usize, u32) -> i32;
    let real: F = std::mem::transmute(REAL_VIRTUALFREE.load(Ordering::Relaxed));

    // The descriptor-heap region: the game allocates it, stores its address in
    // a global, then frees it (0x8002) — but writes descriptors straight into
    // it later. Keep it committed & writable instead of releasing the VA.
    let base = IMAGE_BASE.load(Ordering::Relaxed);
    if base != 0 {
        let g = *((base + 0x75df188) as *const u64);
        if g != 0 && g == ptr as u64 {
            let sz = if size != 0 { size } else { 32 * 1024 * 1024 };
            real(ptr, 0, 0x8000); // release whatever reservation sits there
            VirtualAlloc(ptr, sz, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
            return 1;
        }
    }

    let t = if free_type & 0x2 != 0 {
        // 0x8002 = MEM_RELEASE | 0x2: the console "release physical pages, keep
        // VA" flag. The title frees SUB-REGIONS of a larger reservation (e.g.
        // garlic/onion memory), so translate to MEM_DECOMMIT with the requested
        // size — MEM_RELEASE with size=0 would free the whole reservation and
        // take the still-used descriptor region with it.
        0x4000
    } else {
        free_type
    };
    let sz = if (t & 0x8000) != 0 { 0 } else { size };
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let r = real(ptr, sz, t);
    if n < 6 {
        tracing::warn!(n, ptr = format!("{:#x}", ptr as usize), size, free_type = format!("{:#x}", free_type), result = r, "VirtualFree hook");
    }
    // The title's allocator returns non-VirtualAlloc memory on PC; a failing
    // MEM_RELEASE is expected. Pretend success so its memory probe passes.
    if r != 0 { r } else { 1 }
}

// Window registration: log the WNDCLASSEX fields so we can see why the title's
// RegisterClassExA returns 0 (hInstance is often a hardcoded/console value).
unsafe extern "system" fn w_RegisterClassExA(wc: *const u8) -> u16 {
    type F = unsafe extern "system" fn(*const u8) -> u16;
    let real: F = std::mem::transmute(REAL_REGISTERCLASSEXA.load(Ordering::Relaxed));
    if !wc.is_null() {
        let cb_size = *(wc as *const u32);
        let h_inst = *(wc.add(0x18) as *const u64);
        let cls = *(wc.add(0x40) as *const u64);
        tracing::warn!(cb_size, h_instance = format!("{:#x}", h_inst), class = format!("{:#x}", cls), "RegisterClassExA");
    }
    let r = real(wc);
    tracing::warn!(r, "RegisterClassExA result");
    r
}

unsafe extern "system" fn w_CreateWindowExA(
    ex_style: u32, class: *const u8, window: *const u8, style: u32,
    x: i32, y: i32, w: i32, h: i32, parent: *mut c_void, menu: *mut c_void,
    h_inst: *mut c_void, param: *mut c_void,
) -> *mut c_void {
    type F = unsafe extern "system" fn(u32, *const u8, *const u8, u32, i32, i32, i32, i32, *mut c_void, *mut c_void, *mut c_void, *mut c_void) -> *mut c_void;
    let real: F = std::mem::transmute(REAL_CREATEWINDOWEXA.load(Ordering::Relaxed));
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    if n < 4 {
        tracing::warn!(n, style = format!("{:#x}", style), h_instance = format!("{:#x}", h_inst as usize), "CreateWindowExA");
    }
    let r = real(ex_style, class, window, style, x, y, w, h, parent, menu, h_inst, param);
    tracing::warn!(r = format!("{:#x}", r as usize), "CreateWindowExA result");
    r
}

extern "system" fn stub_handler(site: &'static ImportSite) -> u64 {
    STUB_CALLS.fetch_add(1, Ordering::Relaxed);
    let n = site.calls.fetch_add(1, Ordering::Relaxed);
    if n == 0 {
        tracing::warn!(
            dll = %site.dll,
            symbol = %site.symbol,
            "console API called (stub returning 0)"
        );
    } else {
        tracing::debug!(
            dll = %site.dll,
            symbol = %site.symbol,
            calls = n + 1,
            "console API called again"
        );
    }
    0
}

/// Logs the title's registers when it hits a fatal exception (int3 / access
/// violation / illegal instruction), then lets the default handler abort as
/// usual. Used to pin down exactly where and why the boot aborts.
unsafe extern "system" fn title_veh(info: *mut EXCEPTION_POINTERS) -> i32 {
    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
    const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;
    const STATUS_BREAKPOINT: u32 = 0x8000_0003;
    const STATUS_ACCESS_VIOLATION: u32 = 0xC000_0005;
    const STATUS_ILLEGAL_INSTRUCTION: u32 = 0xC000_001D;

    let code = (*(*info).ExceptionRecord).ExceptionCode as u32;

    // ---- trace breakpoints (boot diagnostic) ----
    let base = IMAGE_BASE.load(Ordering::Relaxed) as usize;
    if code == STATUS_BREAKPOINT && base != 0 {
        let ctxp = (*info).ContextRecord;
        let rip = (*ctxp).Rip as usize;
        // Windows reports RIP at the int3 itself (not one past it), so the
        // patched RVA is exactly rip - base.
        if rip > base {
            let hit = rip - base;
            if let Some(idx) = TRACE_RVAS.iter().position(|&r| r == hit) {
                let rva = TRACE_RVAS[idx];
                let bad_ptr = HOST_IS_BAD_READ_PTR.load(Ordering::Relaxed);
                let read_u64 = |p: usize| -> u64 {
                    if p == 0 || bad_ptr == 0 {
                        return 0;
                    }
                    let f: unsafe extern "system" fn(*const c_void, usize) -> i32 =
                        std::mem::transmute(bad_ptr);
                    if f(p as *const c_void, 8) != 0 {
                        return 0;
                    }
                    std::ptr::read_volatile(p as *const u64)
                };
                let rcx = (*ctxp).Rcx as usize;
                let r9 = (*ctxp).R9 as usize;
                let rdx = (*ctxp).Rdx as usize;
                let extra = if rva == 0xfc2530 {
                    read_u64(rcx.wrapping_add(0x30))
                } else if rva == 0x1fb2600 {
                    read_u64(r9)
                } else if rva == 0x4f65829 {
                    read_u64(rdx.wrapping_add(0x30))
                } else if rva == 0x4fac3cf {
                    read_u64(rcx) // allocator vtable
                } else if rva == 0xabfe15 {
                    (*ctxp).Rsi as u64 // out struct {size, align}
                } else if rva == 0xabfda9 {
                    (*ctxp).Rax as u64 // vtable of the object queried
                } else {
                    0
                };
                let extra2 = if rva == 0x4fac3cf {
                    read_u64(extra as usize) // first virtual entry = alloc function
                } else if rva == 0xabfe15 {
                    read_u64((*ctxp).Rsp as usize) // return address of the caller
                } else if rva == 0xabfda9 {
                    (*ctxp).Rcx as u64 // out struct (16 bytes written by the call)
                } else {
                    0
                };
                // sdsm sync state: flag byte +0x78, count +0x64, work ptr +0x70
                let rsi_reg = (*ctxp).Rsi as usize;
                let (b78, d64, d6c, q70) = if rva == 0xabfe15 && rsi_reg != 0 {
                    let v0 = read_u64(rsi_reg);
                    let v1 = read_u64(rsi_reg.wrapping_add(8));
                    (0u8, v0 as u32, (v0 >> 32) as u32, v1)
                } else if rva == 0x4f65829 && rdx != 0 {
                    let f78 = std::ptr::read_volatile((rdx + 0x78) as *const u8);
                    let f64 = std::ptr::read_volatile((rdx + 0x64) as *const u32);
                    let f6c = std::ptr::read_volatile((rdx + 0x6c) as *const u32);
                    let f70 = read_u64(rdx.wrapping_add(0x70));
                    (f78, f64, f6c, f70)
                } else {
                    (0u8, 0u32, 0u32, 0u64)
                };
                tracing::info!(
                    rva = format!("{:#x}", rva),
                    rcx = format!("{:#x}", rcx),
                    rdx = format!("{:#x}", rdx),
                    r8 = format!("{:#x}", (*ctxp).R8),
                    r9 = format!("{:#x}", r9),
                    field = format!("{:#x}", extra),
                    field2 = format!("{:#x}", extra2),
                    flag78 = b78,
                    count64 = d64,
                    count6c = d6c,
                    ptr70 = format!("{:#x}", q70),
                    "trace hit"
                );
                std::ptr::write_volatile(
                    (base + rva) as *mut u8,
                    TRACE_ORIG[idx].load(Ordering::Relaxed),
                );
                (*ctxp).Rip = (base + rva) as u64;
                return EXCEPTION_CONTINUE_EXECUTION;
            }
        }
    }
    // ---- end trace breakpoints ----

    if !matches!(
        code,
        STATUS_BREAKPOINT | STATUS_ACCESS_VIOLATION | STATUS_ILLEGAL_INSTRUCTION
    ) {
        return EXCEPTION_CONTINUE_SEARCH;
    }

    let ctx = &*(*info).ContextRecord;
    let rip = ctx.Rip as usize;
    let base = IMAGE_BASE.load(Ordering::Relaxed) as usize;
    let rva = if base != 0 && rip >= base { rip - base } else { 0 };

    // Console titles hand out GPU/segment virtual addresses (0x5_0000_0020,
    // 0x9_1000_0020, ...) and expect the CPU to write straight through them,
    // because the console has a single address space. On PC those pages are
    // unmapped, so back any such fault with real memory on demand and re-run
    // the faulting instruction. Every mapping is logged; a repeated fault at
    // the same address is not remapped, so a genuine bug still becomes fatal.
    if code == 0xc0000005 {
        let er = unsafe { &*(*info).ExceptionRecord };
        let fault = er.ExceptionInformation[1];
        let same = LAST_DEMAND_FAULT.load(Ordering::Relaxed) == fault as u64;
        let repeats = if same { DEMAND_FAULT_REPEAT.fetch_add(1, Ordering::Relaxed) + 1 } else { 0 };
        if !same {
            LAST_DEMAND_FAULT.store(fault as u64, Ordering::Relaxed);
            DEMAND_FAULT_REPEAT.store(0, Ordering::Relaxed);
        }
        let maps = GPU_DEMAND_MAPS.load(Ordering::Relaxed);
        if fault >= 0x10000 && fault < 0x0000_7FFF_0000_0000 && maps < 8192 && repeats < 4 {
            let window = fault & !0x3FF_FFFF; // 64 MiB aligned
            let page = fault & !0xFFF;
            unsafe {
                // Fast path: a whole 64 MiB window. Fall back to a single 4 KiB
                // page (VirtualAlloc rounds MEM_RESERVE to the 64 KiB
                // granularity block) when something else occupies the window.
                let mut m = VirtualAlloc(
                    window as *const c_void,
                    0x400_0000,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_READWRITE,
                );
                let mut how = "64MiB window";
                if m.is_null() {
                    m = VirtualAlloc(
                        page as *const c_void,
                        0x1000,
                        MEM_COMMIT | MEM_RESERVE,
                        PAGE_READWRITE,
                    );
                    how = "4KiB page";
                }
                if m.is_null() {
                    m = VirtualAlloc(page as *const c_void, 0x1000, MEM_COMMIT, PAGE_READWRITE);
                    how = "commit only";
                }
                if m.is_null() {
                    // The title reserved this range itself (it expects console
                    // "commit on touch" semantics). Windows refuses MEM_COMMIT
                    // on a reservation we did not create, so drop the
                    // reservation, re-reserve the exact same footprint, then
                    // commit only the faulting 64 KiB block.
                    let mut mbi: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
                    let q = VirtualQuery(
                        window as *const c_void,
                        &mut mbi,
                        std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
                    );
                    if q != 0 && mbi.State == MEM_RESERVE {
                        let rbase = mbi.BaseAddress as usize;
                        let rsize = mbi.RegionSize;
                        let freed = VirtualFree(rbase as *mut c_void, 0, MEM_RELEASE);
                        let back = VirtualAlloc(
                            rbase as *const c_void,
                            rsize,
                            MEM_RESERVE,
                            PAGE_READWRITE,
                        );
                        m = VirtualAlloc(page as *const c_void, 0x1000, MEM_COMMIT, PAGE_READWRITE);
                        how = "re-reserve+commit";
                        tracing::warn!(
                            region = format!("{:#x}", rbase),
                            size = format!("{:#x}", rsize),
                            freed = freed,
                            back = format!("{:#x}", back as usize),
                            "demand-map: took over a title reservation"
                        );
                    }
                }
                if !m.is_null() {
                    GPU_DEMAND_MAPS.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(
                        fault = format!("{:#x}", fault),
                        base = format!("{:#x}", m as usize),
                        how = how,
                        rip = format!("{:#x}", rip),
                        "demand-mapped console address window (unified memory)"
                    );
                    return EXCEPTION_CONTINUE_EXECUTION;
                } else {
                    let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    let mut mbi: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
                    let q = VirtualQuery(fault as *const c_void, &mut mbi, std::mem::size_of::<MEMORY_BASIC_INFORMATION>());
                    tracing::warn!(
                        fault = format!("{:#x}", fault),
                        window = format!("{:#x}", window),
                        err = err,
                        q = q,
                        q_base = format!("{:#x}", mbi.BaseAddress as usize),
                        q_state = format!("{:#x}", mbi.State),
                        q_protect = format!("{:#x}", mbi.Protect),
                        "demand-map FAILED (VirtualAlloc)"
                    );
                }
            }
        }
    }

    // Title asserts: the console build has __debugbreak() compiled in, so a
    // failed assert raises STATUS_BREAKPOINT on an `int3` inside the image.
    // On PC that is not a reason to die — log where it happened and step over
    // it (our own trace breakpoints were already handled above).
    if code == STATUS_BREAKPOINT && base != 0 && rva != 0 && rva < 0x1000_0000 {
        let byte = unsafe { std::ptr::read_volatile(rip as *const u8) };
        if byte == 0xCC {
            let n = ASSERT_SKIPS.fetch_add(1, Ordering::Relaxed) + 1;
            let sp = ctx.Rsp as usize;
            let st = |i: usize| format!("{:#x}", unsafe { std::ptr::read_volatile((sp + i * 8) as *const u64) });
            tracing::warn!(
                rva = format!("{:#x}", rva),
                rip = format!("{:#x}", rip),
                rsi = format!("{:#x}", ctx.Rsi),
                rcx = format!("{:#x}", ctx.Rcx),
                s0 = st(0),
                s1 = st(1),
                s2 = st(2),
                s3 = st(3),
                s4 = st(4),
                total = n,
                "title assert (int3) skipped"
            );
            unsafe { (*(*info).ContextRecord).Rip = rip as u64 + 1 };
            return EXCEPTION_CONTINUE_EXECUTION;
        }
    }

    let rsi = ctx.Rsi as usize;
    let rcx = ctx.Rcx as usize;
    // `rsi` may point anywhere at crash time; only read the object fields if
    // the memory is actually readable, so a bad `rsi` can't fault the handler
    // itself (which would nest another exception and hide the real crash).
    type IsBadReadPtrFn = unsafe extern "system" fn(*const c_void, usize) -> i32;
    let bad_ptr = HOST_IS_BAD_READ_PTR.load(Ordering::Relaxed);
    let readable = if rsi == 0 || bad_ptr == 0 {
        false
    } else {
        let f: IsBadReadPtrFn = unsafe { std::mem::transmute(bad_ptr) };
        unsafe { f(rsi as *const c_void, 16) == 0 }
    };
    let (field0, cap, cnt, cfg_count) = if readable {
        (
            unsafe { std::ptr::read_volatile(rsi as *const u64) },
            unsafe { std::ptr::read_volatile((rsi + 8) as *const u32) },
            unsafe { std::ptr::read_volatile((rsi + 0xc) as *const u32) },
            unsafe { std::ptr::read_volatile((rsi + 0xc04) as *const u32) },
        )
    } else {
        (0u64, 0u32, 0u32, 0u32)
    };

    // The registry lookup that gates this assert searches for a string the
    // title writes at runtime; dump it (and the companion global) so we can
    // see WHAT the title is looking for and why the registry has no match.
    let read_cstr = |rva: usize| -> String {
        let mut s = Vec::with_capacity(128);
        for i in 0..128usize {
            let b = unsafe { std::ptr::read_volatile(base.wrapping_add(rva + i) as *const u8) };
            if b == 0 {
                break;
            }
            s.push(b);
        }
        String::from_utf8_lossy(&s).into_owned()
    };
    // read a NUL-terminated string at an arbitrary runtime pointer (safe: VEH,
    // guard each byte with IsBadReadPtr).
    let read_cstr_at = |ptr: u64| -> String {
        if ptr == 0 || bad_ptr == 0 {
            return String::new();
        }
        let f: IsBadReadPtrFn = unsafe { std::mem::transmute(bad_ptr) };
        let mut s = Vec::with_capacity(128);
        for i in 0..128usize {
            let p = (ptr.wrapping_add(i as u64)) as *const u8;
            if unsafe { f(p as *const c_void, 1) } != 0 {
                break;
            }
            let b = unsafe { std::ptr::read_volatile(p) };
            if b == 0 {
                break;
            }
            s.push(b);
        }
        String::from_utf8_lossy(&s).into_owned()
    };
    let lazy_str_ptr =
        unsafe { std::ptr::read_volatile(base.wrapping_add(0x684b990) as *const u64) };
    // Walk the lazy-string chain: each object's +8 field holds the next lazy
    // object, and the terminal +8 holds the resolved string pointer.
    let read_u64_at = |p: u64| -> u64 {
        if p == 0 || bad_ptr == 0 {
            return 0;
        }
        let f: IsBadReadPtrFn = unsafe { std::mem::transmute(bad_ptr) };
        if unsafe { f(p as *const c_void, 8) } != 0 {
            return 0;
        }
        unsafe { std::ptr::read_volatile(p as *const u64) }
    };
    let chain_b = read_u64_at(lazy_str_ptr.wrapping_add(8));
    let chain_c = read_u64_at(chain_b.wrapping_add(8));
    let chain_str = read_u64_at(chain_c.wrapping_add(8));

    // The window/display object whose [vtable+0x40] call fails (0x247878a).
    let disp_obj = unsafe { std::ptr::read_volatile(base.wrapping_add(0x8759d00) as *const u64) };
    let disp_vt = read_u64_at(disp_obj);
    let disp_vt40 = read_u64_at(disp_vt.wrapping_add(0x40));
    let disp_vt_d0 = read_u64_at(disp_vt.wrapping_add(0xd0));

    // Dump the return-address stack (up to 24 qwords) so the REAL call chain
    // is read directly from [rsp] instead of inferred from disasm. Each entry
    // that lands in the image is shown as its RVA (hex without 0x prefix).
    let mut stack = String::new();
    let rsp = ctx.Rsp as usize;
    if rsp != 0 {
        for i in 0..24usize {
            let v = unsafe { std::ptr::read_volatile((rsp + i * 8) as *const u64) };
            if i > 0 {
                stack.push(' ');
            }
            if base != 0 && v >= base as u64 && (v - base as u64) < 0x600_0000 {
                stack.push_str(&format!("{:#x}", v - base as u64));
            } else {
                stack.push_str(&format!("{:#x}", v));
            }
        }
    }

    // Name the module that owns RIP (crash sites outside the title image used to
    // show a meaningless rva, which hid whether the fault was ours).
    let owner = {
        let p = HOST_GMHE.load(Ordering::Relaxed);
        let q = HOST_GMFN.load(Ordering::Relaxed);
        if p != 0 && q != 0 {
            type F1 = unsafe extern "system" fn(u32, *const u8, *mut *mut c_void) -> i32;
            type F2 = unsafe extern "system" fn(*mut c_void, *mut u8, u32) -> u32;
            let f1: F1 = unsafe { std::mem::transmute(p as usize) };
            let f2: F2 = unsafe { std::mem::transmute(q as usize) };
            let mut h: *mut c_void = std::ptr::null_mut();
            if unsafe { f1(0x4, rip as *const u8, &mut h) } != 0 && !h.is_null() {
                let mut buf = [0u8; 260];
                let n = unsafe { f2(h, buf.as_mut_ptr(), 260) } as usize;
                let name = String::from_utf8_lossy(&buf[..n.min(260)]).into_owned();
                format!("{}@{:#x}", name, rip.wrapping_sub(h as usize))
            } else {
                String::new()
            }
        } else {
            String::new()
        }
    };

    tracing::warn!(
        code = format!("{:#x}", code),
        owner = owner,
        rip = format!("{:#x}", rip),
        rva = format!("{:#x}", rva),
        rsi = format!("{:#x}", rsi),
        obj_field0 = format!("{:#x}", field0),
        obj_cap = cap,
        obj_count = cnt,
        cfg_count = cfg_count,
        cfg_530_str = read_cstr(0x74530b0),
        rcx = format!("{:#x}", rcx),
        exe_off = format!("{:#x}", rip as i64 - EXE_BASE.load(Ordering::Relaxed) as i64),
        alloc_idx = format!("{:#x}", unsafe { std::ptr::read_volatile(base.wrapping_add(0x75df12c) as *const u32) }),
        device_ptr = format!("{:#x}", unsafe { std::ptr::read_volatile(base.wrapping_add(0x75df010) as *const u64) }),
        default_malloc = format!("{:#x}", unsafe { std::ptr::read_volatile(base.wrapping_add(0xaad45b0) as *const u64) }),
        heap_vtable = format!("{:#x}", unsafe { std::ptr::read_volatile(base.wrapping_add(0x71c1560) as *const u64) }),
        heap_field78 = format!("{:#x}", unsafe { std::ptr::read_volatile(base.wrapping_add(0x71c1560 + 0x78) as *const u64) }),
        freelist_head = format!("{:#x}", unsafe { std::ptr::read_volatile(base.wrapping_add(0x71c1560 + 0x7c) as *const u64) }),
        heap_gate27e8 = format!("{:#x}", unsafe { std::ptr::read_volatile(base.wrapping_add(0x71c27e8) as *const u64) }),
        heap_reg27e0 = format!("{:#x}", unsafe { std::ptr::read_volatile(base.wrapping_add(0x71c27e0) as *const u64) }),
        heap_bucket1280 = format!("{:#x}", unsafe { std::ptr::read_volatile(base.wrapping_add(0x71c1560 + 0x1280) as *const u64) }),
        heap_maxsize1240 = format!("{:#x}", unsafe { std::ptr::read_volatile(base.wrapping_add(0x71c1560 + 0x1240) as *const u64) }),
        heap_bucket0 = format!("{:#x}", unsafe { std::ptr::read_volatile(base.wrapping_add(0x71c1560 + 0x30) as *const u64) }),
        heap_arena_base20 = format!("{:#x}", unsafe { std::ptr::read_volatile(base.wrapping_add(0x71c1560 + 0x20) as *const u64) }),
        heap_arena_end1230 = format!("{:#x}", unsafe { std::ptr::read_volatile(base.wrapping_add(0x71c1560 + 0x1230) as *const u64) }),
        mem_flag1 = unsafe { std::ptr::read_volatile(base.wrapping_add(0x7127f40) as *const u8) },
        mem_flag2 = unsafe { std::ptr::read_volatile(base.wrapping_add(0x6841fd0) as *const u8) },
        cfg_ptr50b0 = format!("{:#x}", unsafe { std::ptr::read_volatile(base.wrapping_add(0x74550b0) as *const u64) }),
        cfg_ptr50c8 = format!("{:#x}", unsafe { std::ptr::read_volatile(base.wrapping_add(0x74550c8) as *const u64) }),
        lazy_str_ptr = format!("{:#x}", lazy_str_ptr),
        lazy_str = read_cstr_at(lazy_str_ptr),
        chain_b = format!("{:#x}", chain_b),
        chain_c = format!("{:#x}", chain_c),
        chain_str = format!("{:#x}", chain_str),
        chain_str_text = read_cstr_at(chain_str),
        asset_state = format!("{:#x}", unsafe { std::ptr::read_volatile(base.wrapping_add(0xaab7e28) as *const u64) }),
        hash_base = format!("{:#x}", unsafe { std::ptr::read_volatile(base.wrapping_add(0xabbe030) as *const u64) }),
        hash_mult = unsafe { std::ptr::read_volatile(base.wrapping_add(0xabbe024) as *const u32) },
        search_str = read_cstr(0x74539f6),
        companion = read_cstr(0x678d1bb),
        stack = stack,
        disp_obj = format!("{:#x}", disp_obj),
        disp_vt = format!("{:#x}", disp_vt),
        disp_vt40 = format!("{:#x}", disp_vt40),
        disp_vt_d0 = format!("{:#x}", disp_vt_d0),
        "title fatal exception"
    );
    EXCEPTION_CONTINUE_SEARCH
}

const THUNK_SIZE: usize = 32;

/// Executable memory holding one stub per unresolved import.
struct ThunkBlock {
    base: *mut u8,
    len: usize,
    used: usize,
}

impl ThunkBlock {
    fn new(count: usize) -> Result<Self> {
        let len = (count.max(1) * THUNK_SIZE).next_multiple_of(4096);
        // SAFETY: fresh anonymous allocation; no existing memory is touched.
        let base = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                len,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        } as *mut u8;
        if base.is_null() {
            bail!(
                "VirtualAlloc for stubs failed: {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(ThunkBlock { base, len, used: 0 })
    }

    /// Emits `mov rcx, &site; mov rax, handler; jmp rax` and returns the address.
    fn emit(&mut self, site: &'static ImportSite) -> Result<usize> {
        if self.used + THUNK_SIZE > self.len {
            bail!("import stub block is full");
        }
        let mut code = [0xCCu8; THUNK_SIZE]; // int3 padding
        // mov rcx, imm64
        code[0..2].copy_from_slice(&[0x48, 0xB9]);
        code[2..10].copy_from_slice(&(site as *const ImportSite as u64).to_le_bytes());
        // mov rax, imm64
        code[10..12].copy_from_slice(&[0x48, 0xB8]);
        code[12..20].copy_from_slice(&(stub_handler as *const () as usize as u64).to_le_bytes());
        // jmp rax
        code[20..22].copy_from_slice(&[0xFF, 0xE0]);
        // SAFETY: `used + THUNK_SIZE <= len`, block still writable.
        let at = unsafe {
            let dst = self.base.add(self.used);
            std::ptr::copy_nonoverlapping(code.as_ptr(), dst, THUNK_SIZE);
            dst
        };
        self.used += THUNK_SIZE;
        Ok(at as usize)
    }

    /// Makes the block read+execute. Leaked: the title may hold these
    /// addresses for the life of the process.
    fn seal(self) -> Result<()> {
        let mut old = 0u32;
        // SAFETY: `base..base+len` is the allocation made in `new`.
        let ok = unsafe { VirtualProtect(self.base as _, self.len, PAGE_EXECUTE_READ, &mut old) };
        if ok == 0 {
            bail!(
                "VirtualProtect for stubs failed: {}",
                std::io::Error::last_os_error()
            );
        }
        // SAFETY: flushing our own process's instruction cache for our own block.
        unsafe { FlushInstructionCache(GetCurrentProcess(), self.base as _, self.len) };
        Ok(())
    }
}

/// Resolves a host Win32 import, or returns `None` for console APIs.
fn resolve_import(dll: &str, symbol: &str) -> Option<*const c_void> {
    // Loader hooks: the title loads xgameruntime.dll dynamically; serve it
    // through our HLE so its identity resolves offline. Everything else
    // forwards to the host inside the hook.
    match symbol {
        "LoadLibraryExA" => {
            return Some(psycho_port2_hle::xgameruntime::hle_LoadLibraryExA as *const () as usize as *const c_void);
        }
        "LoadLibraryExW" => {
            return Some(psycho_port2_hle::xgameruntime::hle_LoadLibraryExW as *const () as usize as *const c_void);
        }
        "LoadLibraryW" => {
            return Some(psycho_port2_hle::xgameruntime::hle_LoadLibraryW as *const () as usize as *const c_void);
        }
        "GetProcAddress" => {
            return Some(psycho_port2_hle::xgameruntime::hle_GetProcAddress as *const () as usize as *const c_void);
        }
        "RegOpenKeyW" => {
            return Some(psycho_port2_hle::xgameruntime::hle_RegOpenKeyW as *const () as usize as *const c_void);
        }
        "RegQueryValueExW" => {
            return Some(psycho_port2_hle::xgameruntime::hle_RegQueryValueExW as *const () as usize as *const c_void);
        }
        "RegCloseKey" => {
            return Some(psycho_port2_hle::xgameruntime::hle_RegCloseKey as *const () as usize as *const c_void);
        }
        "CreateFileW" => {
            return Some(w_CreateFileW as *const () as usize as *const c_void);
        }
        "VirtualAlloc" => {
            return Some(w_VirtualAlloc as *const () as usize as *const c_void);
        }
        "ReadFile" => {
            return Some(w_ReadFile as *const () as usize as *const c_void);
        }
        "FindFirstFileW" => {
            return Some(w_FindFirstFileW as *const () as usize as *const c_void);
        }
        "GetFileAttributesW" => {
            return Some(w_GetFileAttributesW as *const () as usize as *const c_void);
        }
        "VirtualFree" => {
            return Some(w_VirtualFree as *const () as usize as *const c_void);
        }
        "RegisterClassExA" => {
            return Some(w_RegisterClassExA as *const () as usize as *const c_void);
        }
        "CreateWindowExA" => {
            return Some(w_CreateWindowExA as *const () as usize as *const c_void);
        }
        _ => {}
    }
    // The console names some host DLLs differently.
    let host_dll = match dll {
        "XCRDAPI.dll" => "dstorage.dll",
        // GameInput is served by our HLE, not the host's — the host DLL
        // pulls in xgameruntime and fails on module identity.
        "GameInput.dll" => return None,
        _ => dll,
    };
    let cdll = CString::new(host_dll).ok()?;
    // SAFETY: `cdll` is a valid NUL-terminated name.
    let module = unsafe { LoadLibraryA(cdll.as_ptr() as *const u8) };
    if module.is_null() {
        return None;
    }
    let proc = if let Some(ord) = symbol.strip_prefix('#').and_then(|s| s.parse::<u16>().ok()) {
        // SAFETY: `module` is a live HMODULE; ordinal is in range.
        unsafe { GetProcAddress(module, ord as usize as *const u8) }
    } else {
        let csym = CString::new(symbol).ok()?;
        // SAFETY: `module` live, `csym` valid.
        unsafe { GetProcAddress(module, csym.as_ptr() as *const u8) }
    };
    proc.map(|p| p as usize as *const c_void)
}

/// Patches the image so the Windows loader maps it but runs/resolves nothing.
fn prepare(bytes: &mut [u8], image: &Image) -> Result<()> {
    const IMAGE_FILE_DLL: u16 = 0x2000;
    const FORCE_INTEGRITY: u16 = 0x0080;

    let e_lfanew = u32::from_le_bytes(
        bytes
            .get(0x3C..0x40)
            .context("truncated DOS header")?
            .try_into()
            .unwrap(),
    ) as usize;
    if bytes.get(e_lfanew..e_lfanew + 4) != Some(b"PE\0\0") {
        bail!("bad PE signature");
    }
    let file_header = e_lfanew + 4;
    let opt_header = file_header + 20;

    // Mark as DLL.
    let chars = u16::from_le_bytes(bytes[file_header + 18..file_header + 20].try_into().unwrap());
    bytes[file_header + 18..file_header + 20]
        .copy_from_slice(&(chars | IMAGE_FILE_DLL).to_le_bytes());

    // Clear entry point and checksum.
    bytes[opt_header + 16..opt_header + 20].copy_from_slice(&0u32.to_le_bytes());
    bytes[opt_header + 64..opt_header + 68].copy_from_slice(&0u32.to_le_bytes());

    // Clear FORCE_INTEGRITY (the copy is unsigned).
    let dc = u16::from_le_bytes(bytes[opt_header + 70..opt_header + 72].try_into().unwrap());
    bytes[opt_header + 70..opt_header + 72]
        .copy_from_slice(&(dc & !FORCE_INTEGRITY).to_le_bytes());

    // Clear import (index 1) and bound-import (index 11) directories.
    let dirs = opt_header + 112;
    bytes[dirs + 1 * 8..dirs + 1 * 8 + 8].fill(0);
    bytes[dirs + 11 * 8..dirs + 11 * 8 + 8].fill(0);

    // Detach TLS callbacks (index 9): zero AddressOfCallbacks.
    let tls_rva = u32::from_le_bytes(
        bytes[dirs + 9 * 8..dirs + 9 * 8 + 4]
            .try_into()
            .unwrap(),
    );
    if tls_rva != 0 {
        if let Some(off) = rva_to_file_offset(image, tls_rva) {
            let at = off + 24; // IMAGE_TLS_DIRECTORY64.AddressOfCallbacks
            if at + 8 <= bytes.len() {
                bytes[at..at + 8].copy_from_slice(&0u64.to_le_bytes());
            }
        }
        // The callback-pointer field's base relocation would turn the 0 into
        // `delta` on rebase, and the loader would call a bogus callback.
        // Make that relocation entry a no-op.
        let field_rva = tls_rva + 24;
        for (entry, target) in dir64_relocations(bytes, image) {
            if target == field_rva {
                bytes[entry..entry + 2].copy_from_slice(&0u16.to_le_bytes());
            }
        }
    }

    Ok(())
}

fn rva_to_file_offset(image: &Image, rva: u32) -> Option<usize> {
    image.sections.iter().find_map(|s| {
        let delta = rva.checked_sub(s.rva)?;
        let backed = if s.virtual_size == 0 {
            s.file_size
        } else {
            s.virtual_size.min(s.file_size)
        };
        (delta < backed).then(|| (s.file_offset + delta) as usize)
    })
}

/// Every `IMAGE_REL_BASED_DIR64` base relocation: (file offset of the entry,
/// the RVA it patches).
fn dir64_relocations(bytes: &[u8], image: &Image) -> Vec<(usize, u32)> {
    const DIR64: u16 = 10;
    let mut out = Vec::new();

    let e_lfanew = u32::from_le_bytes(bytes[0x3C..0x40].try_into().unwrap()) as usize;
    let dirs = e_lfanew + 4 + 20 + 112;
    // BASERELOC = index 5.
    let reloc_rva = u32::from_le_bytes(bytes[dirs + 5 * 8..dirs + 5 * 8 + 4].try_into().unwrap());
    let reloc_size = u32::from_le_bytes(bytes[dirs + 5 * 8 + 4..dirs + 5 * 8 + 8].try_into().unwrap());
    if reloc_rva == 0 || reloc_size == 0 {
        return out;
    }
    let Some(start) = rva_to_file_offset(image, reloc_rva) else {
        return out;
    };
    let (mut at, end) = (start, start + reloc_size as usize);
    while at + 8 <= end {
        let page = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let block = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        if block < 8 || at + block > end {
            break;
        }
        let mut e = at + 8;
        while e + 2 <= at + block {
            let v = u16::from_le_bytes(bytes[e..e + 2].try_into().unwrap());
            if v >> 12 == DIR64 {
                out.push((e, page + u32::from(v & 0xFFF)));
            }
            e += 2;
        }
        at += block;
    }
    out
}

const SCN_MEM_EXECUTE: u32 = 0x2000_0000;
const TLS64_ADDRESS_OF_INDEX: usize = 16;
const LOAD_LEN: usize = 9;

/// Redirects the image's `mov reg, gs:[0x58]` TLS-array loads if the OS gave
/// it a TLS index other than 0. Returns the number of loads patched.
fn redirect_tls(base: usize, image: &Image) -> Result<usize> {
    let Some(tls) = &image.tls else {
        return Ok(0);
    };
    // The loader wrote the assigned index into the TLS directory.
    // AddressOfIndex holds the VA of `_tls_index`; the loader relocated it.
    let index_ptr = unsafe {
        ((base + tls.directory_rva as usize + TLS64_ADDRESS_OF_INDEX) as *const usize).read()
    } as *mut u32;
    let index = unsafe { index_ptr.read() };
    if index == 0 {
        return Ok(0);
    }
    let thunks = make_thunks(near(base, image.size_of_image as usize)?, index)?;
    let mut patched = 0;
    for section in image
        .sections
        .iter()
        .filter(|s| s.characteristics & SCN_MEM_EXECUTE != 0)
    {
        let start = base + section.rva as usize;
        let len = section.virtual_size as usize;
        let mut old = 0u32;
        if unsafe { VirtualProtect(start as *const c_void, len, PAGE_EXECUTE_READWRITE, &mut old) }
            == 0
        {
            bail!("VirtualProtect(code) failed: {}", std::io::Error::last_os_error());
        }
        let code = unsafe { std::slice::from_raw_parts_mut(start as *mut u8, len) };
        patched += patch_tls_loads(code, start, thunks);
        let mut ignored = 0u32;
        unsafe {
            VirtualProtect(start as *const c_void, len, old, &mut ignored);
            FlushInstructionCache(GetCurrentProcess(), start as *const c_void, len);
        }
    }
    // Set `_tls_index` to 0 so CRT code adds nothing (the thunks already add
    // `index * 8`).
    unsafe { index_ptr.write(0) };
    Ok(patched)
}

/// Rewrites each `mov r64, gs:[0x58]` as `call thunks[r]; nop4`.
fn patch_tls_loads(code: &mut [u8], at: usize, thunks: usize) -> usize {
    let mut count = 0;
    let mut i = 0;
    while i + LOAD_LEN <= code.len() {
        let c = &code[i..i + LOAD_LEN];
        let rex = c[1];
        let reg = usize::from((c[3] >> 3) & 7) | if rex & 4 != 0 { 8 } else { 0 };
        if c[0] == 0x65
            && (rex == 0x48 || rex == 0x4C)
            && c[2] == 0x8B
            && c[3] & 0xC7 == 0x04
            && c[4..] == [0x25, 0x58, 0, 0, 0]
            && reg != 4
        {
            let rel = (thunks + reg * THUNK_SIZE) as i64 - (at + i + 5) as i64;
            code[i] = 0xE8;
            code[i + 1..i + 5].copy_from_slice(&(rel as i32).to_le_bytes());
            code[i + 5..i + 9].copy_from_slice(&[0x0F, 0x1F, 0x40, 0x00]);
            count += 1;
            i += LOAD_LEN;
        } else {
            i += 1;
        }
    }
    count
}

/// One thunk per register: `mov r, gs:[0x58]; lea r, [r + index*8]; ret`.
fn make_thunks(block: *mut u8, index: u32) -> Result<usize> {
    let disp = (index * 8).to_le_bytes();
    for reg in 0..16u8 {
        let (r, low) = (reg >> 3, reg & 7);
        let mut code = vec![0x65, 0x48 | r << 2, 0x8B, low << 3 | 4, 0x25, 0x58, 0, 0, 0];
        code.extend([0x48 | r << 2 | r, 0x8D, 0x80 | low << 3 | low]);
        if low == 4 {
            code.push(0x24); // SIB: [r12 + disp32]
        }
        code.extend(disp);
        code.push(0xC3);
        // SAFETY: the block holds 16 thunks and is still writable.
        unsafe {
            std::ptr::copy_nonoverlapping(
                code.as_ptr(),
                block.add(usize::from(reg) * THUNK_SIZE),
                code.len(),
            )
        };
    }
    let mut old = 0u32;
    if unsafe { VirtualProtect(block as *const c_void, 4096, PAGE_EXECUTE_READ, &mut old) } == 0 {
        bail!(
            "VirtualProtect(TLS thunks) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(block as usize)
}

/// One writable page within rel32 reach of `[base, base + size)`.
fn near(base: usize, size: usize) -> Result<*mut u8> {
    const GRANULE: usize = 0x1_0000;
    if size >= 1 << 30 {
        bail!("image too large for TLS thunks within rel32 reach");
    }
    let above = (base + size).next_multiple_of(GRANULE);
    for k in 0..(1usize << 14) {
        for hint in [base.checked_sub((k + 1) * GRANULE), Some(above + k * GRANULE)] {
            let Some(hint) = hint else { continue };
            // SAFETY: a fresh allocation at a free address, or null.
            let p = unsafe {
                VirtualAlloc(
                    hint as *const c_void,
                    4096,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_READWRITE,
                )
            };
            if !p.is_null() {
                return Ok(p.cast());
            }
        }
    }
    bail!("no free page near the image for TLS thunks")
}

/// Makes one IAT slot writable, writes the pointer, restores the protection.
/// Import tables can sit in read-only sections, so we protect each slot.
fn write_slot(slot: *mut u64, address: u64) -> Result<()> {
    let mut old = 0u32;
    // SAFETY: `slot` is inside the mapped image.
    if unsafe { VirtualProtect(slot as *const c_void, 8, PAGE_READWRITE, &mut old) } == 0 {
        bail!(
            "VirtualProtect(IAT slot) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    // SAFETY: the slot is now writable and 8-byte aligned by the PE format.
    unsafe { slot.write_volatile(address) };
    let mut ignored = 0u32;
    // SAFETY: restoring the protection we just changed.
    unsafe { VirtualProtect(slot as *const c_void, 8, old, &mut ignored) };
    Ok(())
}

/// Maps the title and runs its entry point. Returns only if the title's
/// entry point returns.
pub fn run(image_bytes: &[u8], dll_dir: &std::path::Path) -> Result<()> {
    let image = Image::parse(image_bytes)?;
    let entry_rva = image.entry_rva;

    // Let the title's own LoadLibraryW find the DLLs it ships beside it.
    let wide: Vec<u16> = dll_dir.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: valid NUL-terminated path.
    unsafe { SetDllDirectoryW(wide.as_ptr()) };

    // 1. Patch a copy.
    let mut patched = image_bytes.to_vec();
    prepare(&mut patched, &image)?;

    // 2. Load as an image resource.
    let path = std::env::temp_dir().join("psycho-port2-image.dll");
    std::fs::write(&path, &patched)?;
    let cpath = CString::new(path.to_string_lossy().as_bytes()).context("temp path not CString")?;
    // flags = 0: the prepared image has no entry, no imports and no TLS
    // callbacks, so the loader maps/relocates/registers it but runs nothing.
    let base = unsafe { LoadLibraryExA(cpath.as_ptr() as *const u8, std::ptr::null_mut(), 0) };
    if base.is_null() {
        bail!(
            "LoadLibraryExA failed: {}",
            std::io::Error::last_os_error()
        );
    }
    let base = base as *mut u8;
    tracing::info!(base = format!("{:#x}", base as usize), "image mapped");
    IMAGE_BASE.store(base as u64, Ordering::Relaxed);
    unsafe { psycho_port2_hle::d3d12_xs::set_image_base(base as u64) };
    // TEMP HACK: the title's descriptor-budget check computes `64 MiB + [0x75e6ff0]
    // <= 2 MiB`, where 0x75e6ff0 is a cache the game fills via a memory-manager
    // callback (currently a null function pointer). Pre-seed it with the two's
    // complement of the 64 MiB heap so the unsigned add wraps to 0 and the check
    // passes; this unblocks the boot to find the next wall.
    unsafe {
        let slot = (base as *mut u8).add(0x75e6ff0) as *mut u64;
        *slot = 0xFFFF_FFFF_FC00_0000u64; // -(64 MiB)
    }
    // TEMP HACK 2 (applied below, once the image is writable): the streaming
    // manager's sync gate at 0x4f65820 returns FALSE while byte [sdsm+0x78] != 1
    // and the title's streaming thread spins there forever because nothing ever
    // sets that flag (the no-op DirectStorage queue delivers no completion).
    // NOP the `jne` at 0x4f6582d so the gate only depends on the pending-work
    // counters, which are 0 -> ready.
    // SAFETY: registering a VEH is process-global and lives for the process.
    unsafe { AddVectoredExceptionHandler(1, Some(title_veh)); }

    // This Xbox dump keeps its global variables inside a giant .text section
    // that the PE header marks read-only; make the whole image writable so the
    // title's writes to those globals (e.g. the identity flag at 0xc0fa3d)
    // succeed instead of faulting.
    let mut old = 0u32;
    unsafe {
        VirtualProtect(
            base as *const c_void,
            image.size_of_image as usize,
            PAGE_EXECUTE_READWRITE,
            &mut old,
        );
    }
    tracing::info!("made image writable (dump keeps globals in .text)");
    // TEMP HACK 2: see the note next to the descriptor-budget hack. The sdsm
    // sync gate requires [sdsm+0x78] == 1, which nothing sets (no real
    // DirectStorage completions), so NOP its `jne` (6 bytes at 0x4f6582d).
    unsafe {
        let gate = (base as *mut u8).add(0x4f6582d);
        tracing::info!(
            bytes = format!("{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}", *gate, *gate.add(1), *gate.add(2), *gate.add(3), *gate.add(4), *gate.add(5)),
            "patching sdsm sync gate"
        );
        for i in 0..6 {
            *gate.add(i) = 0x90;
        }
    }
    // Some of the title's allocations come back as GPU virtual addresses in the
    // 0x5_0000_0000 window (console unified-memory semantics): the CPU is
    // expected to write straight through them. On PC that VA is unmapped and
    // the first write faults inside memcpy. Map the window so those writes and
    // the matching reads land in real memory.
    unsafe {
        let gpu = VirtualAlloc(
            0x500000000usize as *const c_void,
            0x1000_0000, // 256 MiB to start; expand if the title faults further in
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        );
        tracing::info!(
            addr = format!("{:#x}", gpu as usize),
            ok = !gpu.is_null(),
            "mapped console GPU VA window 0x500000000"
        );
    }
    // Probe who owns the 0x9_0000_0000 window before the title runs: if it is
    // already reserved here, the reservation is the driver's/system's, not the
    // title's, and demand-mapping it is impossible.
    unsafe {
        let mut mbi: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
        let q = VirtualQuery(
            0x910000000usize as *const c_void,
            &mut mbi,
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        );
        tracing::info!(
            q = q,
            base = format!("{:#x}", mbi.BaseAddress as usize),
            size = format!("{:#x}", mbi.RegionSize),
            state = format!("{:#x}", mbi.State),
            protect = format!("{:#x}", mbi.Protect),
            typ = format!("{:#x}", mbi.Type),
            "probe: 0x910000000 before entry point"
        );
    }
    // (Removed) the assert at 0xabfe1b is no longer NOPped: GetResourceAllocationInfo
    // now reports the console alignment (0x1000), which is what the helper at
    // 0xabfae0 checks for, so the assert should not fire at all.
    // Trace boot-progress breakpoints (logged by the VEH; see TRACE_RVAS).
    unsafe { install_trace_breakpoints(base as usize, image.size_of_image as usize); }

    // Serve xgameruntime.dll through our HLE so the title's identity
    // resolves offline (see psycho-port2-hle::xgameruntime).
    {
        let name = CString::new("kernel32.dll").context("kernel32 name")?;
        let k32 = unsafe { LoadLibraryA(name.as_ptr() as *const u8) };
        let proc_addr = |n: &str| -> *const c_void {
            let c = CString::new(n).unwrap();
            unsafe { GetProcAddress(k32, c.as_ptr() as *const u8) }
                .map(|p| p as *const () as usize as *const c_void)
                .unwrap_or(std::ptr::null())
        };
        psycho_port2_hle::xgameruntime::set_host(
            proc_addr("LoadLibraryExA"),
            proc_addr("LoadLibraryExW"),
            proc_addr("LoadLibraryW"),
            proc_addr("GetProcAddress"),
        );
        let a32_name = CString::new("advapi32.dll").context("advapi32 name")?;
        let a32 = unsafe { LoadLibraryA(a32_name.as_ptr() as *const u8) };
        let reg_addr = |n: &str| -> *const c_void {
            let c = CString::new(n).unwrap();
            unsafe { GetProcAddress(a32, c.as_ptr() as *const u8) }
                .map(|p| p as *const () as usize as *const c_void)
                .unwrap_or(std::ptr::null())
        };
        psycho_port2_hle::xgameruntime::set_host_registry(
            reg_addr("RegOpenKeyW"),
            reg_addr("RegQueryValueExW"),
            reg_addr("RegCloseKey"),
        );
        REAL_CREATEFILEW.store(proc_addr("CreateFileW") as u64, Ordering::Relaxed);
        REAL_VIRTUALALLOC.store(proc_addr("VirtualAlloc") as u64, Ordering::Relaxed);
        REAL_READFILE.store(proc_addr("ReadFile") as u64, Ordering::Relaxed);
        REAL_FINDFIRSTFILEW.store(proc_addr("FindFirstFileW") as u64, Ordering::Relaxed);
        REAL_GETFILEATTRIBUTESW.store(proc_addr("GetFileAttributesW") as u64, Ordering::Relaxed);
        REAL_VIRTUALFREE.store(proc_addr("VirtualFree") as u64, Ordering::Relaxed);
        {
            // user32 window functions (the title registers a window class).
            let u32_name = CString::new("user32.dll").ok();
            if let Some(u32_name) = u32_name {
                let u32_mod = unsafe { LoadLibraryA(u32_name.as_ptr() as *const u8) };
                if !u32_mod.is_null() {
                    let u32_addr = |n: &str| -> *const c_void {
                        let c = CString::new(n).unwrap();
                        unsafe { GetProcAddress(u32_mod, c.as_ptr() as *const u8) }
                            .map(|p| p as *const () as usize as *const c_void)
                            .unwrap_or(std::ptr::null())
                    };
                    REAL_REGISTERCLASSEXA.store(u32_addr("RegisterClassExA") as u64, Ordering::Relaxed);
                    REAL_CREATEWINDOWEXA.store(u32_addr("CreateWindowExA") as u64, Ordering::Relaxed);
                }
            }
        }
        HOST_IS_BAD_READ_PTR.store(proc_addr("IsBadReadPtr") as u64, Ordering::Relaxed);
        HOST_GMHE.store(proc_addr("GetModuleHandleExA") as u64, Ordering::Relaxed);
        HOST_GMFN.store(proc_addr("GetModuleFileNameA") as u64, Ordering::Relaxed);
        set_redirect_target(dll_dir);
        psycho_port2_hle::dstorage::set_host(
            w_CreateFileW as *const () as usize as *const c_void,
            proc_addr("GetFileInformationByHandle"),
        );
        {
            type Gmha = unsafe extern "system" fn(*const u8) -> *mut c_void;
            let gmha: Gmha = unsafe { std::mem::transmute(proc_addr("GetModuleHandleA") as usize) };
            let exe_base = unsafe { gmha(std::ptr::null()) };
            EXE_BASE.store(exe_base as u64, Ordering::Relaxed);
            tracing::info!(exe_base = format!("{:#x}", exe_base as usize), "loader base");
        }
        {
            let d3d12_name = CString::new("d3d12.dll").context("d3d12 name")?;
            let d3d12_mod = unsafe { LoadLibraryA(d3d12_name.as_ptr() as *const u8) };
            let d3d12_addr = |n: &str| -> *const c_void {
                let c = CString::new(n).unwrap();
                unsafe { GetProcAddress(d3d12_mod, c.as_ptr() as *const u8) }
                    .map(|p| p as *const () as usize as *const c_void)
                    .unwrap_or(std::ptr::null())
            };
            psycho_port2_hle::d3d12_xs::set_host(d3d12_addr("D3D12CreateDevice"));
            psycho_port2_hle::d3d12_xs::set_host_serialize_vrs(
                d3d12_addr("D3D12SerializeVersionedRootSignature"),
            );
        }
        tracing::info!("content path redirect armed (G: -> dump)");
    }

    // 3. Bind imports.
    let mut thunks = ThunkBlock::new(image.import_count())?;
    let mut resolved = 0usize;
    let mut stubbed = 0usize;
    for module in &image.imports {
        for entry in &module.entries {
            let slot = unsafe { base.add(entry.iat_slot_rva as usize) as *mut u64 };
            if entry.iat_slot_rva >= 0x06780000 && entry.iat_slot_rva <= 0x067a0000 {
                tracing::info!(
                    iat_slot_rva = format!("{:#x}", entry.iat_slot_rva),
                    dll = %module.dll,
                    symbol = %entry.symbol,
                    "IMPORT-SITE"
                );
            }
            let ptr = match resolve_import(&module.dll, &entry.symbol).or_else(|| {
                psycho_port2_hle::lookup(&module.dll, &entry.symbol).map(|a| a as *const c_void)
            }) {
                Some(p) => {
                    resolved += 1;
                    p as u64
                }
                None => {
                    tracing::warn!(dll = %module.dll, symbol = %entry.symbol, "import stubbed");
                    let site: &'static ImportSite = Box::leak(Box::new(ImportSite {
                        dll: module.dll.clone(),
                        symbol: entry.symbol.clone(),
                        calls: AtomicU64::new(0),
                    }));
                    stubbed += 1;
                    thunks.emit(site)? as u64
                }
            };
            write_slot(slot, ptr)?;
        }
    }
    thunks.seal()?;
    tracing::info!(resolved, stubbed, "imports bound");

    // Redirect static TLS: the title (an exe) reads slot 0, but mapped as a
    // DLL it got another index.
    let tls_patched = redirect_tls(base as usize, &image)?;
    tracing::info!(tls_patched, "static TLS loads patched");

    // Run the title's TLS callbacks. Windows calls them with DLL_PROCESS_ATTACH
    // (=1) on load, then DLL_THREAD_ATTACH (=2) for the current thread. The
    // title's memory init callback only runs on reason==2, AND the CRT's
    // per-thread data (read via gs:[0x58] by the title's malloc) is set by the
    // reason==2 callback. The entry runs on a fresh thread, so reason==2 must
    // run on THAT thread right before the entry — running it only on the
    // loader's main thread leaves the title thread with a null CRT thread-data
    // pointer and its custom malloc returns NULL.
    type TlsCallback = unsafe extern "system" fn(*mut c_void, u32, *mut c_void);
    let base_usize = base as usize;
    let hmodule = base as *mut c_void;
    let callback_rvas: Vec<u32> = image
        .tls
        .as_ref()
        .map(|t| t.callback_rvas.clone())
        .unwrap_or_default();
    // reason 1 (DLL_PROCESS_ATTACH) once, on the loader's thread.
    for &rva in &callback_rvas {
        let callback: TlsCallback =
            unsafe { std::mem::transmute((base_usize + rva as usize) as *mut u8) };
        // SAFETY: callback RVAs came from the image's own TLS directory; imports are bound.
        unsafe { callback(hmodule, 1, std::ptr::null_mut()) };
    }
    tracing::info!(callbacks = callback_rvas.len(), "TLS callbacks: process-attach ran");

    // 4. Call the entry point on a thread with the image's stack size.
    let entry = unsafe { base.add(entry_rva as usize) };
    tracing::info!(entry = format!("{:#x}", entry as usize), "calling entry point");
    // The image only asks for 1 MiB, but the title needs far more than that
    // at startup; give it a generous stack (the main thread has more too).
    let stack = usize::try_from(image.stack_reserve)
        .unwrap_or(usize::MAX)
        .max(16 * 1024 * 1024);
    tracing::info!(
        stack_reserve = image.stack_reserve,
        stack_commit = image.stack_commit,
        stack = stack,
        "title stack"
    );
    let entry_usize = entry as usize;
    std::thread::Builder::new()
        .name("title-main".into())
        .stack_size(stack)
        .spawn(move || {
            // reason 2 (DLL_THREAD_ATTACH) on THIS thread, before the entry,
            // so the CRT's gs:[0x58] per-thread data is initialized here.
            let hmodule = base_usize as *mut c_void;
            for &rva in &callback_rvas {
                let callback: TlsCallback =
                    unsafe { std::mem::transmute((base_usize + rva as usize) as *mut u8) };
                unsafe { callback(hmodule, 2, std::ptr::null_mut()) };
            }
            tracing::info!(callbacks = callback_rvas.len(), "TLS callbacks: thread-attach ran on title thread");
            let entry_fn: unsafe extern "system" fn() =
                unsafe { std::mem::transmute(entry_usize as *mut u8) };
            unsafe { entry_fn() };
        })
        .context("spawning title main thread")?
        .join()
        .ok();
    tracing::info!("entry point returned");

    Ok(())
}
