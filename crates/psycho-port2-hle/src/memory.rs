//! Allocation tracker: the seed of the memory-first resource manager.
//!
//! Every console allocation lands here with its memory class, so the runtime
//! can later make copy-vs-in-place and eviction decisions from real data.

use std::collections::HashMap;
use std::sync::Mutex;

/// The console memory classes that matter for a PC port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemKind {
    /// Write-combined, non-coherent upload memory (copy, never in-place).
    Garlic,
    /// Coherent, CPU/GPU-visible memory (in-place candidate).
    Onion,
    /// Cached, GPU read-only (in-place candidate for read-mostly structures).
    CachedGarlic,
    /// Plain CPU heap.
    Heap,
    /// Anything else.
    Other,
}

/// One live allocation.
pub struct Alloc {
    pub size: usize,
    pub kind: MemKind,
}

static ALLOCS: std::sync::LazyLock<Mutex<HashMap<usize, Alloc>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn record(address: usize, size: usize, kind: MemKind) {
    if let Ok(mut m) = ALLOCS.lock() {
        m.insert(address, Alloc { size, kind });
    }
    tracing::debug!(
        address = format!("{address:#x}"),
        size,
        kind = ?kind,
        "allocation recorded"
    );
}

pub fn forget(address: usize) {
    if let Ok(mut m) = ALLOCS.lock() {
        m.remove(&address);
    }
}

/// True if `address` is a live allocation we handed out (XMemAlloc /
/// XMemVirtualAlloc). Used to refuse freeing host-heap pointers that would
/// otherwise corrupt the Windows heap.
pub fn contains(address: usize) -> bool {
    if let Ok(m) = ALLOCS.lock() {
        m.contains_key(&address)
    } else {
        false
    }
}

/// Classifies a `XMemAlloc` `attributes` value (`XALLOC_MEMTYPE_*`).
pub fn classify_alloc(attributes: u64) -> MemKind {
    match attributes & 0xF {
        0x1 => MemKind::Garlic,       // GRAPHICS_WRITECOMBINE
        0x3 => MemKind::Onion,        // GRAPHICS_CACHEABLE
        0x4 => MemKind::CachedGarlic, // CACHEABLE_NONCOHERENT_GPU_READONLY
        0x0 => MemKind::Heap,         // HEAP_CACHEABLE
        _ => MemKind::Other,
    }
}

/// Classifies a `XMemVirtualAlloc` `protect` value (PAGE_* + PAGE_GRAPHICS_*).
pub fn classify_va(protect: u32) -> MemKind {
    const PAGE_WRITECOMBINE: u32 = 0x400;
    const GRAPHICS_PROTECTION: u32 = 0x7_F800;
    if protect & PAGE_WRITECOMBINE != 0 {
        MemKind::Garlic
    } else if protect & GRAPHICS_PROTECTION != 0 {
        MemKind::Onion
    } else {
        MemKind::Heap
    }
}
