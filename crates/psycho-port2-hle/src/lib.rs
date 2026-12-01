//! Console API implementations, served to the title through its import table.
//!
//! Memory-first: every allocation is classified garlic/onion/cached from
//! day one, so the resource manager has real data instead of a flat heap.

pub mod d3d12_xs;
pub mod dstorage;
pub mod gameinput;
pub mod memory;
pub mod xasync;
pub mod xg;
pub mod xgameruntime;
pub mod xmem;
pub mod xuser;

/// Resolves a console import by DLL and symbol name, or `None`.
pub fn lookup(dll: &str, symbol: &str) -> Option<usize> {
    let f: *const () = match (dll, symbol) {
        ("xmem.dll", "XMemVirtualAlloc") => xmem::XMemVirtualAlloc as *const (),
        ("xmem.dll", "XMemAlloc") => xmem::XMemAlloc as *const (),
        ("xmem.dll", "XMemAllocDefault") => xmem::XMemAllocDefault as *const (),
        ("xmem.dll", "XMemFree") => xmem::XMemFree as *const (),
        ("xmem.dll", "XMemFreeDefault") => xmem::XMemFreeDefault as *const (),
        ("xmem.dll", "XMemIsToolsMemAvailable") => xmem::XMemIsToolsMemAvailable as *const (),
        ("xmem.dll", "XMemTransferMemory") => xmem::XMemTransferMemory as *const (),
        ("xmem.dll", "XMemAllocatePhysicalPages") => xmem::XMemAllocatePhysicalPages as *const (),
        ("xmem.dll", "XMemFreePhysicalPages") => xmem::XMemFreePhysicalPages as *const (),
        ("xmem.dll", "XMemMapPhysicalPages") => xmem::XMemMapPhysicalPages as *const (),
        ("xmem.dll", "XMemMapPhysicalPagesScatter") => {
            xmem::XMemMapPhysicalPagesScatter as *const ()
        }
        ("d3d12_xs.dll", "D3D12ConfigureVirtualMemoryX") => {
            d3d12_xs::D3D12ConfigureVirtualMemoryX as *const ()
        }
        ("d3d12_xs.dll", "D3D12XboxCreateDevice") => d3d12_xs::D3D12XboxCreateDevice as *const (),
        ("d3d12_xs.dll", "D3D12SerializeVersionedRootSignature") => {
            d3d12_xs::D3D12SerializeVersionedRootSignature as *const ()
        }
        ("XCRDAPI.dll", "DStorageGetFactory") => dstorage::DStorageGetFactory as *const (),
        ("xg_xs.dll", "XGCreateTextureComputer") => xg::XGCreateTextureComputer as *const (),
        ("xg_xs.dll", "XGSuggestSwizzleMode") => xg::XGSuggestSwizzleMode as *const (),
        ("GameInput.dll", "#1") => gameinput::GameInputCreate as *const (),
        _ => return None,
    };
    Some(f as usize)
}
