//! `d3d12_xs.dll`: graphics memory configuration.

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile3, VirtualAlloc, VirtualFree, VirtualQuery, MEM_COMMIT,
    MEM_RELEASE, MEM_REPLACE_PLACEHOLDER, MEM_RESERVE, PAGE_READWRITE, MEMORY_BASIC_INFORMATION,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// What `D3D12ConfigureVirtualMemoryX` takes and fills in.
#[repr(C)]
pub struct VirtualMemory {
    flags: u32,
    /// GPU page table size in 4 MiB pages.
    page_table_pages: u32,
    /// Memory kept across title processes for the frame buffer.
    preserved_bytes: u32,
    /// Out: the range graphics addresses fall in.
    lowest: u64,
    highest: u64,
}

const S_OK: i32 = 0;
const E_INVALIDARG: i32 = 0x8007_0057u32 as i32;

pub extern "system" fn D3D12ConfigureVirtualMemoryX(config: *mut VirtualMemory) -> i32 {
    // SAFETY: the title passes its configuration (null is tolerated).
    let Some(config) = (unsafe { config.as_mut() }) else {
        return E_INVALIDARG;
    };
    // GPU addresses are CPU addresses: the whole user space.
    (config.lowest, config.highest) = (0x10000, 0x7FFF_FFFF_FFFF);
    S_OK
}

// --- Device creation (M2) -------------------------------------------------

const FEATURE_LEVEL_12_0: u32 = 0xc000;
const E_FAIL: i32 = 0x8000_4005u32 as i32;
const E_NOINTERFACE: i32 = 0x8000_4002u32 as i32;

/// PC `IID_ID3D12Device` (d3d12.dll) — different from the console IID.
const PC_ID3D12DEVICE: [u8; 16] = [
    0xf1, 0x19, 0x98, 0x18, 0xb6, 0x1d, 0x57, 0x4b, 0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85,
    0xf7,
];

static HOST_D3D12CREATE: AtomicU64 = AtomicU64::new(0);

/// Base address at which the Xbox image is mapped (set by the loader).
static GAME_IMAGE_BASE: AtomicU64 = AtomicU64::new(0);

pub fn set_image_base(base: u64) {
    GAME_IMAGE_BASE.store(base, Ordering::Relaxed);
}

/// RVA of the global holding the game-computed descriptor-heap CPU handle.
/// The console model lets the GAME own descriptor-heap memory: it reserves a
/// region, stores its address here and asserts that
/// GetCPUDescriptorHandleForHeapStart returns exactly that value.
const DESCRIPTOR_HEAP_BASE_RVA: u64 = 0x75df188;

/// Size of the shadow buffer committed at the game's descriptor-heap address.
/// The console allows up to ~1M descriptor slots (32-byte SRV/UAV stride) per
/// heap, so 32 MiB covers the worst case; the writes are shadowed, not used.
const DESCRIPTOR_HEAP_SHADOW_SIZE: usize = 32 * 1024 * 1024;

/// The host `D3D12CreateDevice` (d3d12.dll), set by the loader.
pub fn set_host(create_device: *const c_void) {
    HOST_D3D12CREATE.store(create_device as u64, Ordering::Relaxed);
}

/// Host `D3D12SerializeVersionedRootSignature` (d3d12.dll), set by the loader.
static HOST_D3D12SERIALIZE_VRS: AtomicU64 = AtomicU64::new(0);

pub fn set_host_serialize_vrs(p: *const c_void) {
    HOST_D3D12SERIALIZE_VRS.store(p as u64, Ordering::Relaxed);
}

/// D3D12SerializeVersionedRootSignature -> host (1:1; the PC d3d12.dll exports
/// the identical function with the identical signature).
pub unsafe extern "system" fn D3D12SerializeVersionedRootSignature(
    p_desc: *const c_void,
    pp_blob: *mut *mut c_void,
    pp_error: *mut *mut c_void,
) -> i32 {
    let host = HOST_D3D12SERIALIZE_VRS.load(Ordering::Relaxed);
    if host == 0 {
        return 0x8000_4001u32 as i32; // E_NOTIMPL
    }
    type F = unsafe extern "system" fn(*const c_void, *mut *mut c_void, *mut *mut c_void) -> i32;
    let f: F = std::mem::transmute(host);
    unsafe { f(p_desc, pp_blob, pp_error) }
}

/// `D3D12XboxCreateDevice` -> host `D3D12CreateDevice`, wrapped in the console
/// ID3D12Device STRUCT (m_pFunction + fields) the title's inline code expects.
pub unsafe extern "system" fn D3D12XboxCreateDevice(
    _adapter: *const c_void,
    _parameters: *const c_void,
    _riid: *const u8,
    pp_device: *mut *mut c_void,
) -> i32 {
    if pp_device.is_null() {
        return E_FAIL;
    }
    unsafe { *pp_device = std::ptr::null_mut() };
    type F = unsafe extern "system" fn(*const c_void, u32, *const u8, *mut *mut c_void) -> i32;
    let create: F = std::mem::transmute(HOST_D3D12CREATE.load(Ordering::Relaxed));
    let hr = create(
        std::ptr::null(),
        FEATURE_LEVEL_12_0,
        PC_ID3D12DEVICE.as_ptr(),
        pp_device,
    );
    if hr < 0 || (*pp_device).is_null() {
        tracing::info!(hr = format!("{:#x}", hr as u32), "D3D12CreateDevice failed");
        return hr;
    }
    // Wrap the PC device in the console struct.
    PC_DEVICE.store(*pp_device as u64, Ordering::Relaxed);
    let dev: &'static Device = Box::leak(Box::new(Device::new()));
    unsafe { *pp_device = dev as *const Device as *mut c_void };
    tracing::info!(
        obj = format!("{:#x}", dev as *const Device as usize),
        vt = format!("{:#x}", &DEVICE_FUNCTION_TABLE as *const DeviceFunctionTable as usize),
        "D3D12XboxCreateDevice OK (console struct wrapper)"
    );
    S_OK
}

// --- Console ID3D12Device struct + function table (M2, incremental) --------

/// The console device is a STRUCT, not a vtable: `m_pFunction` at offset 0
/// points to a `D3D12Device_Function_Table`. The title's inline code reads the
/// struct fields directly. We fill the function table one entry at a time as
/// the title calls them.

static PC_DEVICE: AtomicU64 = AtomicU64::new(0);

#[repr(C)]
struct Device {
    // IGraphicsUnknown base (d3d12_xs.h): m_pFunction, flags bitfield, refcount.
    m_pFunction: *const DeviceFunctionTable,
    flags: u32,
    ref_count: u32,
    // ID3D12Object + ID3D12Device fields (m_NullConstantBufferAddress,
    // m_OutOfLineFlags, m_Reserved[16], ...): zero-filled so the inline code
    // reads 0 (DoInline() == true -> inline path) instead of faulting.
    zero_fill: [u64; 1024],
}

#[repr(C)]
struct DeviceFunctionTable {
    query_interface: unsafe extern "system" fn(*mut c_void, *const u8, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    slots: [*const c_void; 160],
}

unsafe impl Sync for Device {}
unsafe impl Sync for DeviceFunctionTable {}

unsafe extern "system" fn dev_query_interface(
    _this: *mut c_void,
    riid: *const u8,
    out: *mut *mut c_void,
) -> i32 {
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    if pc.is_null() || out.is_null() {
        return E_NOINTERFACE;
    }
    let qi: unsafe extern "system" fn(*mut c_void, *const u8, *mut *mut c_void) -> i32 =
        std::mem::transmute(pc_slot(0));
    unsafe { qi(pc, riid, out) }
}

unsafe extern "system" fn dev_add_ref(_this: *mut c_void) -> u32 {
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    let addref: unsafe extern "system" fn(*mut c_void) -> u32 =
        std::mem::transmute(pc_slot(1));
    unsafe { addref(pc) + 1 }
}

unsafe extern "system" fn dev_release(_this: *mut c_void) -> u32 {
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    let rel: unsafe extern "system" fn(*mut c_void) -> u32 =
        std::mem::transmute(pc_slot(2));
    unsafe { rel(pc) }
}

// Per-slot stubs that log which function-table entry the title called.
macro_rules! device_stubs {
    ($(($slot:literal, $name:ident)),*) => {
        $(
            unsafe extern "system" fn $name(_a: *mut c_void) -> i64 {
                tracing::warn!(slot = $slot, "ID3D12Device function-table entry called (stub)");
                0
            }
        )*
    };
}

device_stubs!(
    (3, d3),
    (4, d4),
    (5, d5),
    (6, d6),
    (7, d7),
    (8, d8),
    (9, d9),
    (10, d10),
    (11, d11),
    (12, d12),
    (13, d13),
    (14, d14),
    (15, d15),
    (16, d16),
    (17, d17),
    (18, d18),
    (19, d19),
    (20, d20),
    (21, d21),
    (22, d22),
    (23, d23),
    (24, d24),
    (25, d25),
    (26, d26),
    (27, d27),
    (28, d28),
    (29, d29),
    (30, d30),
    (31, d31),
    (32, d32),
    (33, d33),
    (34, d34),
    (35, d35),
    (36, d36),
    (37, d37),
    (38, d38),
    (39, d39),
    (40, d40),
    (41, d41),
    (42, d42),
    (43, d43),
    (44, d44),
    (45, d45),
    (46, d46),
    (47, d47),
    (48, d48),
    (49, d49),
    (50, d50),
    (51, d51),
    (52, d52),
    (53, d53),
    (54, d54),
    (55, d55),
    (56, d56),
    (57, d57),
    (58, d58),
    (59, d59),
    (60, d60),
    (61, d61),
    (62, d62),
    (63, d63),
    (64, d64),
    (65, d65),
    (66, d66),
    (67, d67),
    (68, d68),
    (69, d69),
    (70, d70),
    (71, d71),
    (72, d72),
    (73, d73),
    (74, d74),
    (75, d75),
    (76, d76),
    (77, d77),
    (78, d78),
    (79, d79),
    (80, d80),
    (81, d81),
    (82, d82),
    (83, d83),
    (84, d84),
    (85, d85),
    (86, d86)
);

/// Generic stub for the console `ID3D12Device1..11` extension slots (87+).
/// Returns S_OK so the title's resource-creation paths proceed; the real
/// per-slot behaviour is filled in as each extension method is needed.
unsafe extern "system" fn d_ext(_a: *mut c_void) -> i64 {
    0
}


// --- Delegation: console function-table entries -> PC vtable slots ----------
// Slots 7-43 (GetNodeCount..GetAdapterLuid) align 1:1 with the PC vtable; only
// the console-specific *X functions (slot 44+) need translation.

/// Read the PC device's vtable slot N as an opaque function pointer.
unsafe fn pc_slot(slot: usize) -> *const c_void {
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    let vt: *const *const c_void = *(pc as *const *const *const c_void);
    *vt.add(slot)
}

// slot 8 = CreateCommandQueue -> PC slot 8 (1:1)
unsafe extern "system" fn create_command_queue(
    _p_device: *mut c_void,
    p_desc: *const c_void,
    riid: *const u8,
    pp_queue: *mut *mut c_void,
) -> i32 {
    type F = unsafe extern "system" fn(*mut c_void, *const c_void, *const u8, *mut *mut c_void) -> i32;
    let f: F = std::mem::transmute(pc_slot(8));
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    let hr = unsafe { f(pc, p_desc, riid, pp_queue) };
    let desc_type = if !p_desc.is_null() { unsafe { *(p_desc as *const u32) } } else { u32::MAX };
    tracing::warn!(hr, desc_type, desc_null = p_desc.is_null(), "CreateCommandQueue");
    hr
}

// slot 25 = GetResourceAllocationInfo -> PC slot 25.
// Console (FREE fn) returns the 16-byte struct via SRET (sret=rcx, pDevice=rdx,
// visibleMask=r8, numDescs=r9, pRDescs=stack). The PC D3D12Core runtime uses the
// CINTERFACE convention (this=rcx, RetVal=rdx, ...) and writes the 16 bytes to
// [rdx]. So map console sret(rcx) -> PC RetVal(rdx) and let the PC write it.
unsafe extern "system" fn get_resource_allocation_info(
    ret_ptr: *mut c_void,   // rcx = console sret
    _p_device: *mut c_void, // rdx = console pDevice (we substitute the PC device)
    visible_mask: u32,      // r8
    num_descs: u32,         // r9
    p_descs: *const c_void, // stack (arg 5)
) {
    // The console D3D12_RESOURCE_DESC carries console-specific flag bits in the
    // high word (e.g. 0x300000) that the PC runtime rejects (returns SIZE_MAX).
    // Copy each desc and mask Flags down to the PC bits before delegating.
    let mut scratch = [0u8; 64];
    let pc_desc = if !p_descs.is_null() && num_descs > 0 {
        let n = (num_descs as usize).min(1);
        std::ptr::copy_nonoverlapping(p_descs as *const u8, scratch.as_mut_ptr(), 52 * n);
        let flags = scratch.as_mut_ptr().add(48) as *mut u32;
        *flags &= 0x7f; // keep only PC D3D12_RESOURCE_FLAGS bits
        // The console desc also carries console-only texture layouts (observed
        // 0x105). Anything above D3D12_TEXTURE_LAYOUT_64KB_STANDARD_SWIZZLE(3)
        // makes the PC runtime return SIZE_MAX, so fall back to UNKNOWN, which
        // lets D3D12 pick the layout itself.
        let layout = scratch.as_mut_ptr().add(0x2c) as *mut u32;
        if *layout > 3 {
            *layout = 0;
        }
        scratch.as_ptr() as *const c_void
    } else {
        p_descs
    };
    type F = unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, *const c_void);
    let f: F = std::mem::transmute(pc_slot(25));
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    unsafe { f(pc, ret_ptr, visible_mask, num_descs, pc_desc) };
    let size = unsafe { *(ret_ptr as *const u64) };
    let align = unsafe { *((ret_ptr as *const u8).add(8) as *const u64) };
    // The console helper that consumes this struct (function 0xabfae0) insists
    // on Alignment == 0x1000 and treats anything else as unsupported, while the
    // PC runtime reports the MSAA granularity (4 MiB). Report the console page
    // alignment instead: the title only uses it for its own placement math, and
    // the resources are created by us, not by the title's allocator.
    let console_align = 0x1000u64;
    if !ret_ptr.is_null() {
        unsafe { *((ret_ptr as *mut u8).add(8) as *mut u64) = console_align };
    }
    // When D3D12 refuses the desc it writes SIZE_MAX; dump the fields the PC
    // runtime validates so the console-specific one can be translated.
    let (dim, width, height, depth, mips, fmt, samp, layout, flags) = unsafe {
        let p = pc_desc as *const u8;
        (
            *(p as *const u32),
            *(p.add(0x10) as *const u64),
            *(p.add(0x18) as *const u32),
            *(p.add(0x1c) as *const u16),
            *(p.add(0x1e) as *const u16),
            *(p.add(0x20) as *const u32),
            *(p.add(0x24) as *const u32),
            *(p.add(0x2c) as *const u32),
            *(p.add(0x30) as *const u32),
        )
    };
    tracing::warn!(
        ret_ptr = format!("{:#x}", ret_ptr as usize),
        visible_mask,
        num_descs,
        size,
        pc_align = align,
        align = console_align,
        dim,
        width,
        height,
        depth,
        mips,
        fmt = format!("{:#x}", fmt),
        samp,
        layout,
        flags = format!("{:#x}", flags),
        "GetResourceAllocationInfo"
    );
}

// slot 26 = GetCustomHeapProperties -> PC slot 26.
// Console (FREE fn) returns a 20-byte struct: (sret=rcx, pDevice=rdx, nodeMask=r8,
// heapType=r9). PC (C++ MEMBER fn) also sret but: (this=rcx, sret=rdx, nodeMask=r8,
// heapType=r9). So the first two args are SWAPPED between the two conventions.
unsafe extern "system" fn get_custom_heap_properties(
    ret_ptr: *mut c_void,  // rcx = sret (console convention)
    _p_device: *mut c_void, // rdx = pDevice (console; we substitute the PC device)
    node_mask: u32,        // r8
    heap_type: u32,        // r9
) {
    type F = unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32);
    let f: F = std::mem::transmute(pc_slot(26));
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    unsafe { f(pc, ret_ptr, node_mask, heap_type) }
}

// slot 36 = CreateFence -> PC slot 36 (1:1)
unsafe extern "system" fn create_fence(
    _p_device: *mut c_void,
    initial_value: u64,
    flags: u32,
    riid: *const u8,
    pp_fence: *mut *mut c_void,
) -> i32 {
    type F = unsafe extern "system" fn(*mut c_void, u64, u32, *const u8, *mut *mut c_void) -> i32;
    let f: F = std::mem::transmute(pc_slot(36));
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    let hr = unsafe { f(pc, initial_value, flags, riid, pp_fence) };
    tracing::info!(
        hr,
        fence = format!("{:#x}", if pp_fence.is_null() { 0 } else { *pp_fence as usize }),
        "CreateFence"
    );
    hr
}

// slot 48 = CreateCommandQueueX (console-specific) -> PC CreateCommandQueue
// with a translated D3D12XBOX_COMMAND_QUEUE_DESC -> D3D12_COMMAND_QUEUE_DESC.
#[repr(C)]
struct PcCommandQueueDesc {
    type_: u32,
    priority: i32,
    flags: u32,
    node_mask: u32,
}

unsafe extern "system" fn create_command_queue_x(
    _p_device: *mut c_void,
    p_desc: *const c_void, // D3D12XBOX_COMMAND_QUEUE_DESC: Type, Flags, EngineOrPipeIndex, QueueIndex
    riid: *const u8,
    pp_queue: *mut *mut c_void,
) -> i32 {
    let desc_type = *(p_desc as *const u32); // offset 0
    let desc_flags = *((p_desc as *const u8).add(4) as *const u32); // offset 4
    let pc_desc = PcCommandQueueDesc {
        type_: desc_type,
        priority: 0,
        flags: desc_flags,
        node_mask: 0,
    };
    type F = unsafe extern "system" fn(*mut c_void, *const c_void, *const u8, *mut *mut c_void) -> i32;
    let f: F = std::mem::transmute(pc_slot(8));
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    let hr = unsafe { f(pc, &pc_desc as *const PcCommandQueueDesc as *const c_void, riid, pp_queue) };
    tracing::warn!(hr, desc_type, desc_flags, "CreateCommandQueueX");
    hr
}

// The remaining standard functions (slots 7-43) are 1:1 delegations: the console
// table passes pDevice as an explicit first arg, the PC vtable has it as `this`,
// and both occupy rcx (no sret for these signatures).

unsafe extern "system" fn get_node_count(_p_device: *mut c_void) -> u32 {
    type F = unsafe extern "system" fn(*mut c_void) -> u32;
    let f: F = std::mem::transmute(pc_slot(7));
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    unsafe { f(pc) }
}

unsafe extern "system" fn create_command_allocator(
    _p_device: *mut c_void,
    cmd_type: u32,
    riid: *const u8,
    pp_allocator: *mut *mut c_void,
) -> i32 {
    type F = unsafe extern "system" fn(*mut c_void, u32, *const u8, *mut *mut c_void) -> i32;
    let f: F = std::mem::transmute(pc_slot(9));
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    let hr = unsafe { f(pc, cmd_type, riid, pp_allocator) };
    tracing::warn!(cmd_type, hr, "CreateCommandAllocator");
    if hr >= 0 && !(*pp_allocator).is_null() {
        let pc_alloc = *pp_allocator;
        *pp_allocator = wrap_command_allocator(pc_alloc);
    }
    hr
}

unsafe extern "system" fn create_graphics_pipeline_state(
    _p_device: *mut c_void,
    p_desc: *const c_void,
    riid: *const u8,
    pp_state: *mut *mut c_void,
) -> i32 {
    type F = unsafe extern "system" fn(*mut c_void, *const c_void, *const u8, *mut *mut c_void) -> i32;
    let f: F = std::mem::transmute(pc_slot(10));
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    let hr = unsafe { f(pc, p_desc, riid, pp_state) };
    tracing::warn!(hr, "CreateGraphicsPipelineState");
    hr
}

unsafe extern "system" fn create_compute_pipeline_state(
    _p_device: *mut c_void,
    p_desc: *const c_void,
    riid: *const u8,
    pp_state: *mut *mut c_void,
) -> i32 {
    type F = unsafe extern "system" fn(*mut c_void, *const c_void, *const u8, *mut *mut c_void) -> i32;
    let f: F = std::mem::transmute(pc_slot(11));
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    let hr = unsafe { f(pc, p_desc, riid, pp_state) };
    tracing::warn!(hr, "CreateComputePipelineState");
    hr
}

unsafe extern "system" fn create_command_list(
    _p_device: *mut c_void,
    node_mask: u32,
    cmd_type: u32,
    p_allocator: *mut c_void,
    p_initial_state: *mut c_void,
    riid: *const u8,
    pp_list: *mut *mut c_void,
) -> i32 {
    type F = unsafe extern "system" fn(
        *mut c_void, u32, u32, *mut c_void, *mut c_void, *const u8, *mut *mut c_void,
    ) -> i32;
    let f: F = std::mem::transmute(pc_slot(12));
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    unsafe { f(pc, node_mask, cmd_type, p_allocator, p_initial_state, riid, pp_list) }
}

unsafe extern "system" fn create_descriptor_heap(
    _p_device: *mut c_void,
    p_desc: *const c_void,
    riid: *const u8,
    pp_heap: *mut *mut c_void,
) -> i32 {
    type F = unsafe extern "system" fn(*mut c_void, *const c_void, *const u8, *mut *mut c_void) -> i32;
    let f: F = std::mem::transmute(pc_slot(14));
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    let hr = unsafe { f(pc, p_desc, riid, pp_heap) };
    if hr >= 0 && !(*pp_heap).is_null() {
        let pc_heap = *pp_heap;
        *pp_heap = wrap_descriptor_heap(pc_heap);
    }
    hr
}

// slot 15 = GetDescriptorHandleIncrementSize. The console descriptor heap has
// FIXED strides (hardware-native words) that differ from the PC driver's:
// CBV_SRV_UAV=32, SAMPLER=16, RTV=112, DSV=128. Return the console values so the
// game's own descriptor allocator computes the same layout it expects.
unsafe extern "system" fn get_descriptor_handle_increment_size(_p_device: *mut c_void, heap_type: u32) -> u32 {
    match heap_type {
        0 => 32,   // D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV (SRV/UAV = 2 owords)
        1 => 16,   // SAMPLER (1 oword)
        2 => 112,  // RTV (7 owords)
        3 => 128,  // DSV (8 owords)
        4 => 16,   // D3D12XBOX_DESCRIPTOR_HEAP_TYPE_SAMPLER_UNBOUNDED (1 oword)
        _ => 16,
    }
}

unsafe extern "system" fn create_root_signature(
    _p_device: *mut c_void,
    node_mask: u32,
    p_blob: *const c_void,
    blob_len: u64,
    riid: *const u8,
    pp_root_sig: *mut *mut c_void,
) -> i32 {
    type F = unsafe extern "system" fn(*mut c_void, u32, *const c_void, u64, *const u8, *mut *mut c_void) -> i32;
    let f: F = std::mem::transmute(pc_slot(16));
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    unsafe { f(pc, node_mask, p_blob, blob_len, riid, pp_root_sig) }
}

// Translate console IIDs to PC IIDs where they differ. Xbox and PC D3D12 share
// most IIDs, but the versioned GraphicsCommandListN interfaces have different
// GUIDs (the Xbox interface carries extra methods). Map to the PC base.
fn translate_riid(riid: *const u8) -> *const u8 {    // Console ID3D12GraphicsCommandList6 = c3827890-4024-474c-98cf-645b51dc4874
    const CONSOLE_GCL6: [u8; 16] = [
        0x90, 0x78, 0x82, 0xc3, 0x24, 0x40, 0x4c, 0x47, 0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74,
    ];
    // PC ID3D12GraphicsCommandList = 5b160d0f-ac1b-4185-8ba8-b3ae42a5a455
    const PC_GCL: [u8; 16] = [
        0x0f, 0x0d, 0x16, 0x5b, 0x1b, 0xac, 0x85, 0x41, 0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55,
    ];
    if !riid.is_null() {
        let bytes = unsafe { std::slice::from_raw_parts(riid, 16) };
        if bytes == CONSOLE_GCL6 {
            return PC_GCL.as_ptr();
        }
    }
    riid
}

// slot 73 = CreateCommandListX (console) -> PC CreateCommandList (slot 12).// D3D12XBOX_COMMAND_LIST_DESC: Type(0), Flags(4), NodeMask(8), ResourceBarrierBatchSize(12).
unsafe extern "system" fn create_command_list_x(
    _p_device: *mut c_void,
    p_desc: *const c_void,
    p_allocator: *mut c_void,
    p_initial_state: *mut c_void,
    riid: *const u8,
    pp_list: *mut *mut c_void,
) -> i32 {
    let cmd_type = *(p_desc as *const u32); // Type (offset 0)
    let node_mask = *((p_desc as *const u8).add(8) as *const u32); // NodeMask (offset 8)
    // Xbox NodeMask==1 means "node 0"; PC D3D12 wants 0 (default) for single GPU.
    let pc_node_mask = if node_mask == 1 { 0 } else { node_mask };
    type F = unsafe extern "system" fn(
        *mut c_void, u32, u32, *mut c_void, *mut c_void, *const u8, *mut *mut c_void,
    ) -> i32;
    let f: F = std::mem::transmute(pc_slot(12));
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    let pc_riid = translate_riid(riid);
    // The game passes the WRAPPED allocator; unwrap to the raw PC object.
    let stashed = unsafe { get_stashed(p_allocator) };
    let pc_alloc = if stashed.is_null() { p_allocator } else { stashed };
    let hr = unsafe { f(pc, pc_node_mask, cmd_type, pc_alloc, p_initial_state, pc_riid, pp_list) };
    if hr >= 0 && !(*pp_list).is_null() {
        let pc_list = *pp_list;
        *pp_list = wrap_command_list(pc_list);
    } else {
        let g = |o: usize| *riid.add(o);
        let db = |o: usize| *((p_desc as *const u8).add(o) as *const u32);
        tracing::warn!(
            hr = format!("{:#x}", hr as u32),
            cmd_type,
            node_mask,
            alloc_null = p_allocator.is_null(),
            alloc = format!("{:#x}", p_allocator as usize),
            init_null = p_initial_state.is_null(),
            desc = format!("{:08x} {:08x} {:08x} {:08x}", db(0), db(4), db(8), db(12)),
            riid = format!(
                "{:08x}-{:04x}-{:04x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                g(0) as u32 | (g(1) as u32) << 8 | (g(2) as u32) << 16 | (g(3) as u32) << 24,
                g(4) as u16 | (g(5) as u16) << 8,
                g(6) as u16 | (g(7) as u16) << 8,
                g(8), g(9), g(10), g(11), g(12), g(13), g(14), g(15)
            ),
            "CreateCommandListX FAILED"
        );
    }
    hr
}

// --- Xbox frame pipeline (slots 78-80): minimal no-op for now ---------------
// The game schedules frame events and waits on them; a real implementation needs
// a thread firing events at the requested cadence. For boot, no-ops let the frame
// loop proceed unthrottled.

unsafe extern "system" fn set_frame_interval_x(
    _p_device: *mut c_void,
    _p_output: *mut c_void,
    _length_us: u32,
    _period: u32,
    _flags: u32,
) -> i32 {
    0
}

unsafe extern "system" fn schedule_frame_event_x(
    _p_device: *mut c_void,
    _evt_type: u32,
    _offset_us: u32,
    _p_ancillary: *mut c_void,
    _flags: u32,
) -> i32 {
    0
}

unsafe extern "system" fn wait_frame_event_x(
    _p_device: *mut c_void,
    _evt_type: u32,
    _timeout_ms: u32,
    _p_ancillary: *mut c_void,
    _flags: u32,
    p_token: *mut u64,
) -> i32 {
    if !p_token.is_null() {
        unsafe { *p_token = 0 };
    }
    0
}

impl Device {
    fn new() -> Self {
        Device {
            m_pFunction: &DEVICE_FUNCTION_TABLE,
            flags: 0,
            ref_count: 1,
            zero_fill: [0u64; 1024],
        }
    }
}

// --- Console ID3D12GraphicsCommandList6 wrapper (M2, incremental) -----------

/// The console command list is also a STRUCT (m_pFunction -> function table).
/// Its table has ~167 entries (base 8 + 159 methods). For now every method is a
/// generic stub returning 0; the game's call sites are identified by disassembly
/// and delegated/stubbed one at a time, same as the device.

#[repr(C)]
struct CommandList {
    m_pFunction: *const CommandListFunctionTable,
    zero_fill: [u64; 256],
}

#[repr(C)]
struct CommandListFunctionTable {
    query_interface: unsafe extern "system" fn(*mut c_void, *const u8, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    slots: [*const c_void; 200],
}

unsafe impl Sync for CommandList {}
unsafe impl Sync for CommandListFunctionTable {}

unsafe extern "system" fn cl_query_interface(_t: *mut c_void, _r: *const u8, _o: *mut *mut c_void) -> i32 {
    E_NOINTERFACE
}
unsafe extern "system" fn cl_add_ref(_t: *mut c_void) -> u32 { 1 }
unsafe extern "system" fn cl_release(_t: *mut c_void) -> u32 { 1 }

unsafe extern "system" fn cl_stub(_p: *mut c_void) -> i64 {
    tracing::warn!("ID3D12GraphicsCommandList method called (generic stub)");
    0
}

// slot 9 = Close -> PC Close (slot 9). Needed so the game can close a list and
// reuse its allocator.
unsafe extern "system" fn cl_close(this: *mut c_void) -> i32 {
    let pc = unsafe { get_stashed(this) };
    if pc.is_null() {
        return 0;
    }
    let vt: *const *const c_void = *(pc as *const *const *const c_void);
    let close: unsafe extern "system" fn(*mut c_void) -> i32 = std::mem::transmute(*vt.add(9));
    unsafe { close(pc) }
}

// slot 10 = Reset -> PC Reset (slot 10)
unsafe extern "system" fn cl_reset(
    this: *mut c_void,
    p_allocator: *mut c_void,
    p_initial_state: *mut c_void,
) -> i32 {
    let pc = unsafe { get_stashed(this) };
    if pc.is_null() {
        return 0;
    }
    let stashed = unsafe { get_stashed(p_allocator) };
    let pc_alloc = if stashed.is_null() { p_allocator } else { stashed };
    let vt: *const *const c_void = *(pc as *const *const *const c_void);
    type F = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> i32;
    let reset: F = std::mem::transmute(*vt.add(10));
    unsafe { reset(pc, pc_alloc, p_initial_state) }
}

const fn build_cl_slots() -> [*const c_void; 200] {
    let mut arr = [cl_stub as *const c_void; 200];
    arr[6] = cl_close as *const c_void; // slot 9 = Close
    arr[7] = cl_reset as *const c_void; // slot 10 = Reset
    arr
}

static COMMAND_LIST_FUNCTION_TABLE: CommandListFunctionTable = CommandListFunctionTable {
    query_interface: cl_query_interface,
    add_ref: cl_add_ref,
    release: cl_release,
    slots: build_cl_slots(),
};

/// Wrap a PC ID3D12GraphicsCommandList pointer in the console struct.
fn wrap_command_list(pc: *mut c_void) -> *mut c_void {
    let cl = Box::leak(Box::new(CommandList {
        m_pFunction: &COMMAND_LIST_FUNCTION_TABLE,
        zero_fill: [0u64; 256],
    }));
    // Stash the PC object pointer at byte offset 0x100 (well past the console fields).
    let slot = cl as *const CommandList as *mut c_void as *mut *mut c_void;
    unsafe { *slot.add(0x20) = pc };
    tracing::info!(
        obj = format!("{:#x}", cl as *const CommandList as usize),
        vt = format!("{:#x}", &COMMAND_LIST_FUNCTION_TABLE as *const CommandListFunctionTable as usize),
        "wrap_command_list"
    );
    cl as *const CommandList as *mut c_void
}

// --- Console ID3D12CommandAllocator wrapper (M2, incremental) ----------------

#[repr(C)]
struct CommandAllocator {
    m_pFunction: *const CommandAllocatorFunctionTable,
    zero_fill: [u64; 64],
}

#[repr(C)]
struct CommandAllocatorFunctionTable {
    query_interface: unsafe extern "system" fn(*mut c_void, *const u8, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    // slots 3-8: GetPrivateData, SetPrivateData, SetPrivateDataInterface, SetName, GetDevice, Reset
    slots: [*const c_void; 6],
}

unsafe impl Sync for CommandAllocator {}
unsafe impl Sync for CommandAllocatorFunctionTable {}

/// Retrieve the stashed PC object pointer (byte offset 0x100).
unsafe fn get_stashed(wrapper: *mut c_void) -> *mut c_void {
    *(wrapper as *const *mut c_void).add(0x20)
}

// slot 8 = Reset -> PC Reset (slot 8)
unsafe extern "system" fn allocator_reset(this: *mut c_void) -> i32 {
    let pc = unsafe { get_stashed(this) };
    if pc.is_null() {
        return 0;
    }
    let vt: *const *const c_void = *(pc as *const *const *const c_void);
    let reset: unsafe extern "system" fn(*mut c_void) -> i32 = std::mem::transmute(*vt.add(8));
    unsafe { reset(pc) }
}

unsafe extern "system" fn allocator_stub(_t: *mut c_void) -> i64 {
    0
}

static COMMAND_ALLOCATOR_FUNCTION_TABLE: CommandAllocatorFunctionTable = CommandAllocatorFunctionTable {
    query_interface: cl_query_interface,
    add_ref: cl_add_ref,
    release: cl_release,
    slots: [
        allocator_stub as *const c_void,
        allocator_stub as *const c_void,
        allocator_stub as *const c_void,
        allocator_stub as *const c_void,
        allocator_stub as *const c_void,
        allocator_reset as *const c_void,
    ],
};

fn wrap_command_allocator(pc: *mut c_void) -> *mut c_void {
    let ca = Box::leak(Box::new(CommandAllocator {
        m_pFunction: &COMMAND_ALLOCATOR_FUNCTION_TABLE,
        zero_fill: [0u64; 64],
    }));
    let slot = ca as *const CommandAllocator as *mut c_void as *mut *mut c_void;
    unsafe { *slot.add(0x20) = pc };
    ca as *const CommandAllocator as *mut c_void
}

// --- Console ID3D12DescriptorHeap wrapper ------------------------------------
// Console order: GetDesc(8), GetCPUDescriptorHandleForHeapStart(9),
// GetGPUDescriptorHandleForHeapStart(10). PC order: GetCPUHandle(8),
// GetGPUHandle(9), GetDesc(10) — permuted, so delegate per-method.

#[repr(C)]
struct DescriptorHeap {
    m_pFunction: *const DescriptorHeapFunctionTable,
    zero_fill: [u64; 64],
}

#[repr(C)]
struct DescriptorHeapFunctionTable {
    query_interface: unsafe extern "system" fn(*mut c_void, *const u8, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    slots: [*const c_void; 8], // slots 3-10
}

unsafe impl Sync for DescriptorHeap {}
unsafe impl Sync for DescriptorHeapFunctionTable {}

unsafe fn obj_slot(obj: *mut c_void, slot: usize) -> *const c_void {
    let vt: *const *const c_void = *(obj as *const *const *const c_void);
    *vt.add(slot)
}

unsafe extern "system" fn heap_get_desc(this: *mut c_void, p_desc: *mut c_void) {
    let pc = unsafe { get_stashed(this) };
    type F = unsafe extern "system" fn(*mut c_void, *mut c_void);
    let f: F = std::mem::transmute(obj_slot(pc, 8));
    unsafe { f(pc, p_desc) };
}

unsafe extern "system" fn heap_get_cpu_handle(_this: *mut c_void) -> u64 {
    let base = GAME_IMAGE_BASE.load(Ordering::Relaxed);
    if base != 0 {
        let expected = unsafe { *((base + DESCRIPTOR_HEAP_BASE_RVA) as *const u64) };
        if expected != 0 {
            // Console model: the game owns descriptor-heap memory and writes
            // descriptors directly (32-byte SRV/UAV stride). The PC driver
            // heap lives elsewhere, so shadow the game's region: free whatever
            // is at the expected address and re-commit it writable.
            let ok = unsafe {
                // Try to commit directly first: if the game already reserved (or
                // committed) the region with plain MEM_RESERVE, MEM_COMMIT just
                // commits it (no-op if already committed). Only fall back to the
                // placeholder path if it was reserved as a PAGE_NOACCESS
                // placeholder (VirtualAlloc can't commit those).
                let r = VirtualAlloc(
                    expected as *mut c_void,
                    DESCRIPTOR_HEAP_SHADOW_SIZE,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_READWRITE,
                );
                if !r.is_null() {
                    true
                } else {
                    let sec = CreateFileMappingW(
                        INVALID_HANDLE_VALUE,
                        std::ptr::null(),
                        PAGE_READWRITE,
                        (DESCRIPTOR_HEAP_SHADOW_SIZE as u64 >> 32) as u32,
                        DESCRIPTOR_HEAP_SHADOW_SIZE as u32,
                        std::ptr::null(),
                    );
                    if sec.is_null() {
                        false
                    } else {
                        let view = MapViewOfFile3(
                            sec as *mut c_void,
                            GetCurrentProcess(),
                            expected as *mut c_void,
                            0,
                            DESCRIPTOR_HEAP_SHADOW_SIZE,
                            MEM_REPLACE_PLACEHOLDER,
                            PAGE_READWRITE,
                            std::ptr::null_mut(),
                            0,
                        )
                        .Value;
                        !view.is_null()
                    }
                }
            };
            let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            let q = unsafe {
                VirtualQuery(
                    expected as *const c_void,
                    &mut mbi,
                    std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            tracing::info!(
                expected = format!("{:#x}", expected),
                q,
                state = format!("{:#x}", mbi.State),
                prot = format!("{:#x}", mbi.Protect),
                ok,
                "heap_get_cpu_handle shadow"
            );
            return expected;
        }
    }
    let pc = unsafe { get_stashed(_this) };
    // PC runtime uses the out-param convention: writes the handle to [rdx] and
    // returns rdx (not by-value in rax).
    type F = unsafe extern "system" fn(*mut c_void, *mut c_void) -> *mut c_void;
    let f: F = std::mem::transmute(obj_slot(pc, 9));
    let mut ret: u64 = 0;
    unsafe { f(pc, &mut ret as *mut u64 as *mut c_void) };
    ret
}

unsafe extern "system" fn heap_get_gpu_handle(this: *mut c_void) -> u64 {
    let pc = unsafe { get_stashed(this) };
    type F = unsafe extern "system" fn(*mut c_void, *mut c_void) -> *mut c_void;
    let f: F = std::mem::transmute(obj_slot(pc, 10));
    let mut ret: u64 = 0;
    unsafe { f(pc, &mut ret as *mut u64 as *mut c_void) };
    ret
}

unsafe extern "system" fn heap_stub(_t: *mut c_void) -> i64 {
    0
}

static DESCRIPTOR_HEAP_FUNCTION_TABLE: DescriptorHeapFunctionTable = DescriptorHeapFunctionTable {
    query_interface: cl_query_interface,
    add_ref: cl_add_ref,
    release: cl_release,
    slots: [
        heap_stub as *const c_void,      // 3 GetPrivateData
        heap_stub as *const c_void,      // 4 SetPrivateData
        heap_stub as *const c_void,      // 5 SetPrivateDataInterface
        heap_stub as *const c_void,      // 6 SetName
        heap_stub as *const c_void,      // 7 GetDevice
        heap_get_desc as *const c_void,  // 8 GetDesc -> PC 10
        heap_get_cpu_handle as *const c_void, // 9 -> PC 8
        heap_get_gpu_handle as *const c_void, // 10 -> PC 9
    ],
};

fn wrap_descriptor_heap(pc: *mut c_void) -> *mut c_void {
    let h = Box::leak(Box::new(DescriptorHeap {
        m_pFunction: &DESCRIPTOR_HEAP_FUNCTION_TABLE,
        zero_fill: [0u64; 64],
    }));
    let slot = h as *const DescriptorHeap as *mut c_void as *mut *mut c_void;
    unsafe { *slot.add(0x20) = pc };
    h as *const DescriptorHeap as *mut c_void
}

// --- Console ID3D12QueryHeap wrapper (slot 39) ------------------------------
// Just ID3D12Object (QueryInterface/AddRef/Release + Get/SetPrivateData + SetName).

#[repr(C)]
struct QueryHeap {
    m_pFunction: *const QueryHeapFunctionTable,
    zero_fill: [u64; 16],
}

#[repr(C)]
struct QueryHeapFunctionTable {
    query_interface: unsafe extern "system" fn(*mut c_void, *const u8, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    slots: [*const c_void; 4],
}

unsafe impl Sync for QueryHeap {}
unsafe impl Sync for QueryHeapFunctionTable {}

static QUERY_HEAP_FUNCTION_TABLE: QueryHeapFunctionTable = QueryHeapFunctionTable {
    query_interface: cl_query_interface,
    add_ref: cl_add_ref,
    release: cl_release,
    slots: [
        heap_stub as *const c_void, // 3 GetPrivateData
        heap_stub as *const c_void, // 4 SetPrivateData
        heap_stub as *const c_void, // 5 SetPrivateDataInterface
        heap_stub as *const c_void, // 6 SetName
    ],
};

fn wrap_query_heap(pc: *mut c_void) -> *mut c_void {
    let q = Box::leak(Box::new(QueryHeap {
        m_pFunction: &QUERY_HEAP_FUNCTION_TABLE,
        zero_fill: [0u64; 16],
    }));
    let slot = q as *const QueryHeap as *mut c_void as *mut *mut c_void;
    unsafe { *slot.add(0x20) = pc };
    q as *const QueryHeap as *mut c_void
}

// slot 39 = CreateQueryHeap -> PC slot 39 (1:1) + wrap.
unsafe extern "system" fn create_query_heap(
    _p_device: *mut c_void,
    p_desc: *const c_void,
    riid: *const u8,
    pp_heap: *mut *mut c_void,
) -> i32 {
    type F = unsafe extern "system" fn(*mut c_void, *const c_void, *const u8, *mut *mut c_void) -> i32;
    let f: F = std::mem::transmute(pc_slot(39));
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    let hr = unsafe { f(pc, p_desc, riid, pp_heap) };
    if hr >= 0 && !(*pp_heap).is_null() {
        let pc_heap = *pp_heap;
        *pp_heap = wrap_query_heap(pc_heap);
    }
    hr
}

// slot 41 = CreateCommandSignature -> PC slot 41 (1:1) + wrap (reuses the
// generic 7-method object wrapper: ID3D12CommandSignature is just ID3D12Object).
unsafe extern "system" fn create_command_signature(
    _p_device: *mut c_void,
    p_desc: *const c_void,
    p_root_sig: *mut c_void,
    riid: *const u8,
    pp_sig: *mut *mut c_void,
) -> i32 {
    type F = unsafe extern "system" fn(*mut c_void, *const c_void, *mut c_void, *const u8, *mut *mut c_void) -> i32;
    let f: F = std::mem::transmute(pc_slot(41));
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    let hr = unsafe { f(pc, p_desc, p_root_sig, riid, pp_sig) };
    let (bs, nad, p_ad, nm) = if p_desc.is_null() {
        (0u32, 0u32, 0u64, 0u32)
    } else {
        let d = p_desc as *const u32;
        unsafe { (*d, *d.add(1), *((p_desc as *const u64).add(1)), *d.add(4)) }
    };
    let t0 = if p_ad == 0 {
        u32::MAX
    } else {
        unsafe { *(p_ad as *const u32) }
    };
    tracing::warn!(
        hr = format!("{:#x}", hr as u32),
        p_root_sig = format!("{:#x}", p_root_sig as usize),
        p_desc = format!("{:#x}", p_desc as usize),
        byte_stride = bs,
        num_arg_descs = nad,
        node_mask = nm,
        type0 = t0,
        "CreateCommandSignature"
    );
    if hr >= 0 && !(*pp_sig).is_null() {
        let pc_sig = *pp_sig;
        *pp_sig = wrap_query_heap(pc_sig);
    } else if hr < 0 {
        // The title uses a console-only indirect argument type (105) that the
        // PC D3D12 rejects with E_INVALIDARG. Synthesise a signature wrapper so
        // the init can finish; ExecuteIndirect must special-case it later.
        tracing::warn!(
            hr = format!("{:#x}", hr as u32),
            "CreateCommandSignature: host rejected console type -> synthesising wrapper"
        );
        *pp_sig = wrap_query_heap(std::ptr::null_mut());
        return 0;
    }
    hr
}

// --- Console ID3D12Resource wrapper ------------------------------------------
// Console order: Map(8), Unmap(9), GetDesc(10), GetGPUVirtualAddress(11),
// WriteToSubresource(12), ReadFromSubresource(13), GetHeapProperties(14) —
// same order as PC, so delegate 1:1.

#[repr(C)]
struct Resource {
    m_pFunction: *const ResourceFunctionTable,
    zero_fill: [u64; 64],
}

#[repr(C)]
struct ResourceFunctionTable {
    query_interface: unsafe extern "system" fn(*mut c_void, *const u8, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    slots: [*const c_void; 12], // slots 3-14
}

unsafe impl Sync for Resource {}
unsafe impl Sync for ResourceFunctionTable {}

unsafe extern "system" fn res_stub(_t: *mut c_void) -> i64 {
    0
}

// slot 8 = Map -> PC slot 8 (1:1)
unsafe extern "system" fn res_map(
    this: *mut c_void,
    subresource: u32,
    p_read_range: *const c_void,
    pp_data: *mut *mut c_void,
) -> i32 {
    let pc = unsafe { get_stashed(this) };
    if pc.is_null() {
        return 0x8000_0001u32 as i32; // E_NOTIMPL
    }
    type F = unsafe extern "system" fn(*mut c_void, u32, *const c_void, *mut *mut c_void) -> i32;
    let f: F = std::mem::transmute(obj_slot(pc, 8));
    unsafe { f(pc, subresource, p_read_range, pp_data) }
}

// slot 9 = Unmap -> PC slot 9
unsafe extern "system" fn res_unmap(this: *mut c_void, subresource: u32, p_written_range: *const c_void) {
    let pc = unsafe { get_stashed(this) };
    if pc.is_null() {
        return;
    }
    type F = unsafe extern "system" fn(*mut c_void, u32, *const c_void);
    let f: F = std::mem::transmute(obj_slot(pc, 9));
    unsafe { f(pc, subresource, p_written_range) }
}

// slot 11 = GetGPUVirtualAddress -> PC slot 11
unsafe extern "system" fn res_gpu_va(this: *mut c_void) -> u64 {
    let pc = unsafe { get_stashed(this) };
    if pc.is_null() {
        return 0;
    }
    type F = unsafe extern "system" fn(*mut c_void) -> u64;
    let f: F = std::mem::transmute(obj_slot(pc, 11));
    unsafe { f(pc) }
}

static RESOURCE_FUNCTION_TABLE: ResourceFunctionTable = ResourceFunctionTable {
    query_interface: cl_query_interface,
    add_ref: cl_add_ref,
    release: cl_release,
    slots: [
        res_stub as *const c_void,      // 3 GetPrivateData
        res_stub as *const c_void,      // 4 SetPrivateData
        res_stub as *const c_void,      // 5 SetPrivateDataInterface
        res_stub as *const c_void,      // 6 SetName
        res_stub as *const c_void,      // 7 GetDevice
        res_map as *const c_void,       // 8 Map
        res_unmap as *const c_void,     // 9 Unmap
        res_stub as *const c_void,      // 10 GetDesc
        res_gpu_va as *const c_void,    // 11 GetGPUVirtualAddress
        res_stub as *const c_void,      // 12 WriteToSubresource
        res_stub as *const c_void,      // 13 ReadFromSubresource
        res_stub as *const c_void,      // 14 GetHeapProperties
    ],
};

fn wrap_resource(pc: *mut c_void) -> *mut c_void {
    let r = Box::leak(Box::new(Resource {
        m_pFunction: &RESOURCE_FUNCTION_TABLE,
        zero_fill: [0u64; 64],
    }));
    let slot = r as *const Resource as *mut c_void as *mut *mut c_void;
    unsafe { *slot.add(0x20) = pc };
    r as *const Resource as *mut c_void
}

// slot 27 = CreateCommittedResource -> PC slot 27. The console resource desc
// carries console-specific flag bits; mask them before delegating (same as
// GetResourceAllocationInfo), then wrap the PC resource.
unsafe extern "system" fn create_committed_resource(
    _p_device: *mut c_void,
    p_heap_props: *const c_void,
    heap_flags: u32,
    p_desc: *const c_void,
    initial_state: u32,
    p_clear: *const c_void,
    riid: *const u8,
    pp_resource: *mut *mut c_void,
) -> i32 {
    let mut scratch = [0u8; 64];
    let pc_desc = if !p_desc.is_null() {
        std::ptr::copy_nonoverlapping(p_desc as *const u8, scratch.as_mut_ptr(), 52);
        let flags = scratch.as_mut_ptr().add(48) as *mut u32;
        *flags &= 0x7f;
        scratch.as_ptr() as *const c_void
    } else {
        p_desc
    };
    type F = unsafe extern "system" fn(
        *mut c_void, *const c_void, u32, *const c_void, u32, *const c_void, *const u8, *mut *mut c_void,
    ) -> i32;
    let f: F = std::mem::transmute(pc_slot(27));
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    tracing::info!(heap_flags, desc = format!("{:#x}", p_desc as usize), "CreateCommittedResource pre-call");
    let hr = unsafe { f(pc, p_heap_props, heap_flags, pc_desc, initial_state, p_clear, riid, pp_resource) };
    tracing::info!(hr, heap_flags, "CreateCommittedResource");
    if hr >= 0 && !(*pp_resource).is_null() {
        let pc_res = *pp_resource;
        *pp_resource = wrap_resource(pc_res);
    }
    hr
}

/// Slot 70 `CreateCommittedResourceX`: same shape as slot 27 but the title
/// passes a `D3D12XBOX_RESOURCE_DESC` (56 bytes = D3D12_RESOURCE_DESC + a
/// trailing DCC options field). The first 52 bytes are layout-identical to
/// `D3D12_RESOURCE_DESC`, so delegate to the PC path with the same masking.
unsafe extern "system" fn create_committed_resource_x(
    _p_device: *mut c_void,
    p_heap_props: *const c_void,
    heap_flags: u32,
    p_desc: *const c_void,
    initial_state: u32,
    p_clear: *const c_void,
    riid: *const u8,
    pp_resource: *mut *mut c_void,
) -> i32 {
    let mut scratch = [0u8; 64];
    let pc_desc = if !p_desc.is_null() {
        std::ptr::copy_nonoverlapping(p_desc as *const u8, scratch.as_mut_ptr(), 52);
        let flags = scratch.as_mut_ptr().add(48) as *mut u32;
        *flags &= 0x7f;
        scratch.as_ptr() as *const c_void
    } else {
        p_desc
    };
    type F = unsafe extern "system" fn(
        *mut c_void, *const c_void, u32, *const c_void, u32, *const c_void, *const u8, *mut *mut c_void,
    ) -> i32;
    let f: F = std::mem::transmute(pc_slot(27));
    let pc = PC_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    // Xbox heap flags differ from PC: bit 0x2 (ALLOW_INDIRECT_BUFFERS) is
    // console-only; the "allow only" aliases are plain DENY_* combinations that
    // the PC already understands. Drop the console-only bit before delegating.
    let pc_heap_flags = heap_flags & !0x2;
    tracing::info!(
        heap_props = format!("{:#x}", p_heap_props as usize),
        heap_flags,
        desc = format!("{:#x}", p_desc as usize),
        init_state = format!("{:#x}", initial_state),
        clear = format!("{:#x}", p_clear as usize),
        "CreateCommittedResourceX pre-call"
    );
    let hr = unsafe { f(pc, p_heap_props, pc_heap_flags, pc_desc, initial_state, p_clear, riid, pp_resource) };
    tracing::info!(
        hr,
        heap_props = format!("{:#x}", p_heap_props as usize),
        heap_flags,
        pc_heap_flags = format!("{:#x}", pc_heap_flags),
        desc = format!("{:#x}", p_desc as usize),
        init_state = format!("{:#x}", initial_state),
        clear = format!("{:#x}", p_clear as usize),
        "CreateCommittedResourceX"
    );
    if hr >= 0 && !(*pp_resource).is_null() {
        let pc_res = *pp_resource;
        *pp_resource = wrap_resource(pc_res);
    }
    hr
}

static DEVICE_FUNCTION_TABLE: DeviceFunctionTable = DeviceFunctionTable {
    query_interface: dev_query_interface,
    add_ref: dev_add_ref,
    release: dev_release,
    slots: [
        d3 as *const c_void, d4 as *const c_void, d5 as *const c_void, d6 as *const c_void,
        get_node_count as *const c_void, create_command_queue as *const c_void, create_command_allocator as *const c_void, create_graphics_pipeline_state as *const c_void,
        create_compute_pipeline_state as *const c_void, create_command_list as *const c_void, d13 as *const c_void, create_descriptor_heap as *const c_void,
        get_descriptor_handle_increment_size as *const c_void, create_root_signature as *const c_void, d17 as *const c_void, d18 as *const c_void,
        d19 as *const c_void, d20 as *const c_void, d21 as *const c_void, d22 as *const c_void,
        d23 as *const c_void, d24 as *const c_void, get_resource_allocation_info as *const c_void, get_custom_heap_properties as *const c_void,
        create_committed_resource as *const c_void, d28 as *const c_void, d29 as *const c_void, d30 as *const c_void,
        d31 as *const c_void, d32 as *const c_void, d33 as *const c_void, d34 as *const c_void,
        d35 as *const c_void, create_fence as *const c_void, d37 as *const c_void, d38 as *const c_void,
        create_query_heap as *const c_void, d40 as *const c_void, create_command_signature as *const c_void, d42 as *const c_void,
        d43 as *const c_void, d44 as *const c_void, d45 as *const c_void, d46 as *const c_void,
        d47 as *const c_void, create_command_queue_x as *const c_void, d49 as *const c_void, d50 as *const c_void,
        d51 as *const c_void, d52 as *const c_void, d53 as *const c_void, d54 as *const c_void,
        d55 as *const c_void, d56 as *const c_void, d57 as *const c_void, d58 as *const c_void,
        d59 as *const c_void, d60 as *const c_void, d61 as *const c_void, d62 as *const c_void,
        d63 as *const c_void, d64 as *const c_void, d65 as *const c_void, d66 as *const c_void,
        d67 as *const c_void, d68 as *const c_void, d69 as *const c_void, d70 as *const c_void,
        d71 as *const c_void, d72 as *const c_void, create_command_list_x as *const c_void, d74 as *const c_void,
        d75 as *const c_void, create_committed_resource_x as *const c_void, d77 as *const c_void, set_frame_interval_x as *const c_void,
        schedule_frame_event_x as *const c_void, wait_frame_event_x as *const c_void, d81 as *const c_void, d82 as *const c_void,
        d83 as *const c_void, d84 as *const c_void, d85 as *const c_void, d86 as *const c_void,
        d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void,
        d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void,
        d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void,
        d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void,
        d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void,
        d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void,
        d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void,
        d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void,
        d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void,
        d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void,
        d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void,
        d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void,
        d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void,
        d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void,
        d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void,
        d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void,
        d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void,
        d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void,
        d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void, d_ext as *const c_void,
    ],
};
