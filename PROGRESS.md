# psycho-port2 — Progress

Native re-implementation of a console graphics runtime on Windows, built from
scratch (no emulation layer). A PE loader maps the console executable into the
process, and a set of HLE (high-level emulation) DLLs reproduce the console's
system and graphics APIs on top of the host Windows / D3D12 stack.

## Overview

The project runs a console title natively by:

1. Mapping the console PE and binding its imports to HLE DLLs.
2. Re-implementing the console's memory model (XMem physical pages) on host
   virtual memory.
3. Re-implementing the console's D3D12 graphics interface — a struct + function
   table per object — on top of host D3D12.

## Repository layout

- `apps/psycho-port2` — the runner binary.
- `crates/psycho-port2-pe` — console PE parser.
- `crates/psycho-port2-loader` — maps the image, binds imports, installs a
  vectored exception handler, hooks console-specific kernel calls.
- `crates/psycho-port2-hle` — console DLLs: `xmem`, `dstorage`, `xgameruntime`,
  `xasync`, `xuser`, `gameinput`, `d3d12_xs`, `memory`.

## Milestones

### M0 — Native loader

- Parse and map the console PE into the process at its preferred base.
- Bind imports (533 resolved, 54 stubbed) to HLE DLLs.
- Make the whole image writable: the title keeps its globals in a read-only
  `.text` section and writes to them at runtime.
- TLS thunks and IAT slot patching.
- Redirect the title's data drive (`G:`) to the local game directory
  (CreateFileW / FindFirstFileW / GetFileAttributesW).
- TLS callbacks run with DLL_PROCESS_ATTACH (main thread) and
  DLL_THREAD_ATTACH on the title's own entry thread — the CRT's per-thread
  data (gs:[0x58]) must be set on the thread that runs the entry, or the
  title's custom malloc reads a null allocation-function pointer.

### M1 — Memory model

- XMemVirtualAlloc / XMemAlloc / XMemAllocatePhysicalPages on host
  VirtualAlloc2, with console address-range requirements and a fallback to any
  address when the low-4 GiB pool is exhausted.
- XMemMapPhysicalPages / Scatter return the reservation: physical residency is
  a console concept, and the title only checks for a non-null result.
- VirtualFree semantics translation: the console `0x8002` flag is
  `MEM_RELEASE | <graphics bit>`; the descriptor-heap region is kept committed
  for later direct writes instead of being released.

### M2 — Console D3D12 graphics layer

The console `ID3D12Device` is a struct (`m_pFunction` + fields), not a plain
vtable, and every object has a function table longer than the PC one. Each
object is re-implemented as a console struct + function table.

- Console `ID3D12Device` struct + 87-entry function table (QI/AddRef/Release +
  slots), with per-slot delegation to the host device:
  - 1:1 where the methods match: CreateCommandQueue, CreateCommandAllocator,
    CreateFence, CreateRootSignature, GetDescriptorHandleIncrementSize.
  - Console-specific `*X` variants translated: CreateCommandQueueX (console
    queue desc -> PC desc), CreateCommandListX (console list desc -> PC
    CreateCommandList + IID translation).
  - GetResourceAllocationInfo: sret -> out-param convention, console
    resource-flag bits masked to the PC set.
  - GetCustomHeapProperties: sret convention swap (console vs PC member).
- Wrapped console objects in struct + function tables: command list
  (200-entry), command allocator, descriptor heap. Close/Reset delegated so
  allocators can be reused across lists.
- Descriptor-heap model: the title owns descriptor-heap memory and writes
  descriptors directly into a reserved region. GetCPUDescriptorHandleForHeapStart
  returns the title's reserved base (deterministic), not the driver's arbitrary
  address. The PC runtime's struct-return methods use the out-param convention
  (RetVal in rdx), which differs from the header's "by value" signature.
- Frame pipeline (SetFrameIntervalX / ScheduleFrameEventX / WaitFrameEventX)
  implemented as no-ops for boot.
- GetDescriptorHandleIncrementSize returns the console strides
  (CBV/SRV/UAV 32 B, sampler 16 B, RTV 112 B, DSV 128 B).
- Console `*X` resource/command methods implemented and mapped to the correct
  slots (verified against the title's own call sites via disassembly):
  - slot 70 = CreatePlacedRawShaderResourceViewX (still stub),
    73 = CreateCommandListX (console list desc -> PC CreateCommandList,
    IID translation, allocator unwrap),
    76 = CreateCommittedResourceX (D3D12XBOX_RESOURCE_DESC -> PC
    D3D12_RESOURCE_DESC, drops the trailing DCC options field, masks flags,
    drops the console-only heap flag 0x2 = ALLOW_INDIRECT_BUFFERS).
  - The X-method slots were initially off by 3 (ObjectFunction is 7 methods,
    not 3); corrected after the title's `call [dev+0x248]` reached the wrong
    delegate.
- XMemFree now refuses to release pointers it never handed out (heap-corruption
  guard). Descriptor-heap shadow uses commit-first, then placeholder fallback.

## Current status

The boot reaches the init self-check: the device, fences, allocators, committed
resources and command lists (via CreateCommandListX) are all created with hr=0.
The title then fails its init assert (rva 0x19f4f58) with `E_INVALIDARG`.

Root cause (traced): the title's custom malloc (0x3a10, reached via
0x17f6a30 → 0x17f6ba0 → 0x4f97130 → 0x4d9c170) reads the CRT per-thread data
(gs:[0x58], patched by redirect_tls) at index 0xd and finds a null allocation-
function pointer in [thread_data + 0x68]; malloc returns NULL and the init path
aborts. All D3D12 delegates return hr=0 — this is the title's own CRT
initialization, not a graphics-layer issue.

## Next steps

1. Fix the title CRT init: trace 0x55db994 (the malloc init) and verify
   redirect_tls patches the 0x3a22/0x3a79 gs:[0x58] loads correctly, so
   [gs:[0x58] + 0x68] points at a valid allocator.
2. Implement the Create*View methods (SRV/UAV/RTV/DSV, incl. raw/placed
   variants) into the shadowed descriptor region.
3. Make the title's descriptor accounting line up so its 2 MiB budget holds.
4. Proceed through root-signature binding and the frame loop.
