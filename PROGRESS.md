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
The title maps ~187 MB of XMem physical pages (all OK) and creates 4 committed
resources, then fails its init assert (rva 0x19f4f58) with `E_INVALIDARG`.

Root cause (re-traced to the ACTUAL assert): the crash is NOT the heap. The
failing call is the FONT init (0x43a4911 → 0x580437e → 0x19f4a10), a DDS
texture parser ('DDS ' magic 0x20534444) loading the font 'HelveticaNeue LT 67
MdCn'. 0x19f4a10 searches an archive via 0x48c90, which returns NULL because
its entry count [singleton+0xc04] is empty (or the font file is absent). The
archive singleton (thread-local, 0x643cd0) IS allocated via 0x4f97130 (the heap
malloc succeeds), so the heap is NOT the blocker — the earlier bucket-index/
inverted-arena analysis was a red herring. The RPF archives DO open (DirectStorage
OpenFile OK for appdata0.rpf / common.rpf / movies.rpf, G: redirect works), but
the game's archive-manager singleton is not populated → font lookup fails →
E_INVALIDARG assert. The RPF archives are VALID and decrypted (magic 'RPF9',
0x39504652) and the game reads them via real CreateFileW/ReadFile/
SetFilePointerEx (G: redirect), so the file I/O is fine — the packages are just
never REGISTERED into the singleton (the RPF parse/register step is the blocker,
not the heap and not the file opens). DirectStorage reads are stubs but the
queue is not created yet, so they are not the cause. Traced further: the
singleton's entry count is written by the register/parse fn 0x162b780 (called
from 0x43a478b / 0x43a47eb just before the font init), which resets [0xc04]=0
then parses a config table at [0x74550b0]. Runtime read: that slot IS populated —
0x58a9950 (set by the initializer 0x22488b0) — and 0x58a9950 is a LAZY-STRING
GETTER: it reads its cache [0x684b990] and, when null, lazy-inits it via
0xc884b0(0x684b990, lambda 0xfe9a70). 0xc884b0 allocates a 0x80-byte object
(alloc 0x4f97130, ctor 0xc88520), stores the resolve lambda at [obj+0x40], caches
it at [0x684b990], and returns the OBJECT (not a C string). So the config table
holds a GETTER, and 0x162b780 (the strtok-style parser) reads the getter's
ADDRESS bytes ("P..") as if it were the string → 0 tokens → count 0 → font lookup
E_INVALIDARG. Root cause: the lazy-string getter is never RESOLVED (called + its
resolve lambda) before 0x162b780 reads it. Boot120 (corrected diagnostic) confirms
the fatal is the font assert 0x19f4f58 (code 0x80000003, rcx 0x80070057); the
boot118/119 "access violation at 0xd7082a96" was a SELF-INFLICTED artifact of the
bad diagnostic (read of the wrong slot [0x60fb98b] + IsBadReadPtr probe), not a
real crash. Lazy-string resolve protocol (fully traced): the getter 0x58a9950
returns its cache [0x684b990], lazily initialized by 0xc884b0 (allocates a 0x80-byte
object via 0x4f97130, ctor 0xc88520, stores the resolve lambda at [obj+0x40],
caches at [0x684b990]). The resolve lambda (entry 0xfe99d0) checks game-state
globals (0xaaade28, 0xab56e38 — 0xab56e38 is a global STATE field written by
0x5c222e0, NOT a config source) and resolves an ID at [obj+0x9c] through a HASH
TABLE (0x4eaa5a0 → hash lookup 0x4eaa5c0, returns [entry+0x1f08]). So the config
value is resolved from the game's asset/object table, which is populated by the
RPF archive loading. The table is empty (no RPF registration yet: [0xc04]=0), so
the getter resolves to nothing AND 0x162b780 reads the getter's address as a
string. Fix belongs to the RPF-loading sector (populate the asset table), not
this one.

RPF-loading sector (traced): the .rpf files are VALID — magic "9FPR" 0x52504639
(bytes 39 46 50 52) + a 0x40-byte header, then an encrypted table. The RPF parse
is 0xfc21c0 (magic check + 0x60-byte object) + 0xfc2240 (parse body; copies the
RPF path via the shared strncpy 0x4dac8f0 then 0x79e350). The registration is
0x22372c0 (takes the path global [0x74539f6]="appdata0.rpf", calls 0xfc21c0, then
the object's load method, then appends to a container). Boot121 (info log) shows:
SetStagingBufferSize(32MB) + OpenFile OK ×12 (G: redirect works) but NO
CreateQueue (factory slot 10 is never called) and no CreateFileW/ReadFile on the
.rpf content — so the queue is never created and the archive contents are never
read; the container stays empty (count 0) and the font lookup fails. Open: why
the title never calls CreateQueue (queue slot/vtable layout) and whether
0x22372c0 runs before the crash.

CORRECTION (trace breakpoints, boot123): the RPF load actually WORKS. VEH
breakpoints on the chain log, in order: 0x22372c0 (registration) -> 0xfc21c0
(parse, rdx points at "appdata0.rpf") -> 0xfc2490 (load) -> 0xfc2540 (ctor) ->
0x1fb2600 (magic validator, r9=0) -> 0xfc2530 (load-ready predicate, [rcx+0x30]
= 0xd0156e8f0 NON-ZERO). So the archive loads and the predicate returns
"ready"; the DirectStorage queue never being created is NOT the wall. The boot
still dies at the SAME font assert (0x19f4f58, obj_count=0). Real blocker is the
config: 0x162b780 copies via 0x4dac8f0 which reads *rdx = [0x74550b0] = 0x58a9950
(the getter's ADDRESS) as the string pointer, so the parser sees the getter's
code bytes and counts 0 tokens. Fix belongs in the config/lazy-string sector,
not RPF-loading.

Config/lazy-string chain (boot124 fatal dump): [0x684b990] (the getter's cache)
= 0xd0158db00 -> [+8] 0xd0158ce80 -> [+8] 0xd0149ad00 -> [+8] NULL. So the
[obj+8] chain is NOT the string; the resolved string comes from the object's
resolve lambda (0xfe99d0, at [obj+0x40]) which reads the asset id [obj+0x9c] and
does a hash lookup (0x4eaa5a0) -> [entry+0x1f08]. Next: confirm whether that
hash table is actually populated (asset registration) or empty, which decides
between "patch 0x74550b0 to the resolved string" vs "the asset registration
never ran".

Answer (boot125 fatal dump): asset_state [0xaab7e28] = 0xd0023ddd0 (non-null, so
the asset registration DID run) but hash_base [0xabbe030] = 0 and hash_mult
[0xabbe024] = 0 — the asset hash table was never allocated/populated. So the
getter's hash lookup (0x4eaa5a0) always returns null -> config resolves to
nothing -> 0x162b780 counts 0 -> font assert. The empty hash table ties back to
the earlier finding: the .rpf content (the encrypted entry table) is never READ
because the DirectStorage queue is never created (CreateQueue never called), so
the asset registration has no entries to register. Fix = get the .rpf content
read (DirectStorage queue / enqueue) so the asset table gets built.

Second gap: the descriptor methods are still stubs (CreateShaderResourceView
slot 18, CreateUnorderedAccessView 19, CreateRenderTargetView 20,
CreatePlacedRawShaderResourceViewX 70).

## Next steps

1. Find what populates the heap's bucket-pointer array at [heap_object + 0x30]
   (the size-class→bucket link) — likely a separate init step or the vtable
   methods 0xe0/0xf8 — and fix why it doesn't run.
2. Implement the Create*View methods (slots 18/19/20/70/71): write the console
   descriptor into the shadow descriptor heap.
3. Make the title's descriptor accounting line up so its 2 MiB budget holds.
4. Proceed through root-signature binding and the frame loop.

## CORRECTION (boot130-134) — content IS read, config is "G:/", not a getter

Two earlier conclusions were wrong and are corrected here:

1. The .rpf content IS read. With a ReadFile import-hook (w_ReadFile logging
   result/got), the game reads the 12 .rpf files via plain kernel32 ReadFile
   (result=1, got=4096/4784/...). The "DirectStorage queue never created ->
   content never read" hypothesis was wrong: reading goes through ReadFile,
   not the DS queue. The DS OpenFile (12x) only maps the files; the actual
   bytes come from ReadFile.

2. The config read by 0x162b780 is a PLAIN STRING "G:/" at [0x74530b0] (the
   content root), NOT the lazy getter at [0x74550b0]. Trace order (boot134):
   0x162b780 runs FIRST (rcx=0xd0156d840 heap singleton, rdx=base+0x74530b0)
   before the RPF chain. The fatal dump's rsi (0x7ffed3dadbe8) is a DIFFERENT
   object than the singleton, so "obj_count=0 / cfg_count=0" were reading the
   wrong object. The getter at [0x74550b0] (0x58a9950) is unrelated.

3. The REAL wall is still the empty asset hash table: hash_base [0xabbe030]=0
   even though the RPF chain completes (0xfc2530 field non-zero) and the
   content is read. A full byte-scan of .text found only 4 WRITES to the hash
   globals ([0xabbe024]/[0xabbe030]/[0xabbe040]), and disasm shows they are ALL
   reset/cleanup: 0x21bdf80 and 0x3f37910 both zero the fields and free the
   pointers (call 0x4d9c130). There is NO register-write (`48 89`/`4c 89`), NO
   imm32-write with a non-zero value, and NO `lea` to any of the 3 globals —
   551 reads, 0 non-reset writes. So the hash table is NEVER populated by any
   rip-relative or LEA-based code before the assert. Either the populate uses
   an absolute address (`48 a3 moffs64`, unlikely for PIE-style code) or the
   table is populated lazily and that path never runs.

Next: get a cdb stack trace AT the assert (sxe -c "k;q" av / bp on base+0x19f4f58)
to pin the exact call chain — disasm-inference has already burned 2 wrong-global
hypotheses (0x74550b0 getter vs 0x74530b0 "G:/"), so read the real call site.

## Pitfall (fixed)

read_cstr_at() on a VALUE read from a config entry ([0x74530b0] = 0x2f3a47 =
"G:/") treated the inline string bytes as a pointer and caused an AV loop
(216x 0xc0000005 at rva 0xd7082a96). Never read_cstr_at a config-entry VALUE;
only read_cstr(base+rva) on a known static address.

## BREAKTHROUGH (boot135, VEH stack dump) — the REAL assert chain

Dumped the return-address stack from the VEH ([rsp+0..0xb8]) instead of cdb.
Real chain (disasm-inference had the wrong function):

  0x5804379 `call 0x19f4df0` -> 0x19f4df0 (init, 0x19f4df0..0x19f5297)
    -> 0x19f4f4a call 0x24781d0; 0x19f4f4f call 0x2478440
    -> 0x19f4f54 test al,al; jne; 0x19f4f58 int3   (asserts when 0x2478440 == 0)

0x2478440 is a window/display init. Instrumented log (boot135) shows ALL of
these SUCCEED: RegisterClassExA (ATOM 49706, hInstance=0x7ffecc7d0000 valid),
CreateWindowExA (HWND 0x3500fa), D3D12XboxCreateDevice (S_OK, device
0x1e63a34d5b0). So the earlier "RegisterClassExA fails / hInstance=0" and
"D3D12XboxCreateDevice fails" hypotheses were BOTH wrong.

The window/device init in 0x2478440 then continues:
  0x2478766 mov rcx,[0x8759d00] ; == device_ptr (VEH dump: same value)
  0x247870d/731/758 call [rax+0xd0]  x3, r9d=1,2,3   (object alive)
  0x247878a call [rax+0x40]     ; DeviceFunctionTable entry 5
  0x2478796 test esi,esi; jns success-path (0x24787d1)
  0x24787a7 xor esi,esi -> return FALSE -> assert
The device HLE table (d3d12_xs.rs) puts create_command_queue at entry 5.
BUT the HLE log shows the title keeps going after this point:
CreateCommittedResource hr=0, CreateCommandAllocator hr=0, wrap_command_list x4,
heap_get_cpu_handle ok=false, then stubs slot=70. So [rax+0x40] did NOT abort
the init — the failing check is LATER (0x2478440 is long: after the 0x24787d1
success path it calls [rax+0x180] (entry 45) with its own `int3` at 0x2478826,
and more). Bottom line: the assert fires because 0x2478440 finally returns 0,
but which inner call fails is still open.

Next: log 0x2478440's return value + the last non-zero/negative HRESULT it saw
(add a couple of VEH fields or a trace bp at 0x24787bb `mov eax,esi`), instead of
guessing from the disasm.

## ROOT CAUSE FOUND (boot139) — CreateCommandSignature #3, indirect arg type 105

Trace bps on the failure checks (0x247955f/0x247959b/0x24795d7) + the failure
entry 0x24787a7 + the success `mov sil,1` (0x247967a) show: the first two
`js 0x24787a7` are NOT taken, the THIRD one (0x24795d7) jumps to 0x24787a7
(failure), and 0x247967a is never reached.

The three checks follow three identical calls `call [rax+0x148]` on the DEVICE
(rcx = [0x8759d00]) at 0x247954e / 0x247958a / 0x24795c6, each with a different
D3D12_COMMAND_SIGNATURE_DESC. HLE log (boot139), [rax+0x148] = table entry 38 =
create_command_signature (forwards to PC slot 41):

  1. hr=0x0          byte_stride=16 num_arg_descs=1 type0=0    (DRAW)
  2. hr=0x0          byte_stride=20 num_arg_descs=1 type0=1    (DRAW_INDEXED)
  3. hr=0x80070057   byte_stride=12 num_arg_descs=1 type0=105  <-- E_INVALIDARG

So the wall is a CONSOLE-ONLY indirect argument type 105 (0x69): the title
writes it deliberately (0x24794da `mov qword [r9],0x69`, r9 -> the arg desc),
and the PC D3D12 rejects it with E_INVALIDARG, which makes 0x2478440 return
FALSE, which trips the assert at 0x19f4f58. Nothing to do with fonts/config:
the whole RPF/config chain runs fine earlier.

Next: decide the fix for type 105 — (a) map it to a PC-valid type if it has a
PC equivalent (mesh/ray dispatch?), or (b) have the HLE synthesise a console
signature wrapper instead of forwarding to the host, and handle it in
ExecuteIndirect. Then re-run and see the next wall.

## FIXED (boot140) — assert gone; title now streams through DirectStorage

Took option (b): create_command_signature() now synthesises a signature
wrapper (wrap_query_heap(null)) when the host rejects a console-only argument
type, returning S_OK. Result in boot140:

  - trace bp at 0x247967a (`mov sil,1`) HITS: 0x2478440 returns TRUE.
  - the font/window assert at 0x19f4f58 is GONE (no fatal there).
  - title continues: CreateCommittedResource, CreateCommandAllocator,
    CreateFence, and **CreateQueue OK x17** from the DirectStorage HLE —
    the DS queue that earlier never got created is now created and used.

Next wall (new): access violation, NULL deref at rva 0x4f65844
(`mov rax,[rcx]` with rcx = [rsi+0x30] = 0; caller 0x4f65820, rsi first
dword = "sdsm"). Object at +0x30 is NULL — either a missing init or a
console-only sub-object the HLE returns 0 for. Next: identify what fills
[rsi+0x30] and why it stayed NULL.

Note (technique): the VEH [rsp] stack dump + trace bps on the failure/success
branches located this in a few runs; disasm-only inference had failed 3 times.

## MILESTONE (boot141) — THE GAME WINDOW OPENS ("Americas")

The NULL at sdsm+0x30 came from IDStorageFactoryX2 slot 5: it was a
stub_methods! stub returning E_NOTIMPL without filling the out-pointer
(5th arg). Implemented method5 to hand back a live stub object. boot141:

  - slot5 -> stub object x17, CreateQueue OK x17.
  - ZERO fatal exceptions: the run no longer crashes at all.
  - Process keeps running; PowerShell reports MainWindowTitle = "Americas"
    (the title's own window) — the title now gets through window + device +
    DirectStorage init and shows its window.

Remaining: the title then spins (Responding=False, ~100% CPU, log stops after
the 17 queues). The spin is a sync loop at 0x4f657cc calling 0x4f65820, which
returns FALSE unless byte [sdsm+0x78] == 1 AND (count [sdsm+0x64] == 0 OR the
sdsm sub-object's vtable+0x18 returns TRUE). The sdsm ctor sets [sdsm+0x78]=0
and our stub vtable+0x18 returns S_OK(0), so the wait never completes.

Next: make the sdsm sub-object's vtable+0x18 report completion (return 1) and
find what is supposed to set [sdsm+0x78]=1, so the sync loop can exit and the
present/frame path runs.

## MILESTONE (boot145-150) — THE STREAMING GATE IS BYPASSED, AND THE NEXT WALL IS THE TITLE'S OWN ALLOCATOR

Where the spin actually lives (verified, not guessed):

  - A cdb dump of all thread stacks on a live run shows exactly one thread
    spinning, and its top frame is `psycho_port2_image+0x4f657cc`, i.e. the
    sync loop itself:
        0x4f657cc  mov rdx,[0x79f9d70]        ; streaming manager object
        0x4f657d3  mov rcx,[rdx+0x10]         ; its device-ish object
        0x4f657da  mov rax,[[rcx]+0x260]      ; per-object callback
        0x4f657e1  cmp rax,rsi                ; rsi = &0x4f65820 (our check fn)
        0x4f657e4  jne 0x4f65818              ; other path: call rax
        0x4f657e6  call 0x4f65820             ; sync check
        0x4f657eb  test al,al                 ; FALSE -> spin
        0x4f657ef  pause / jmp 0x4f657cc
  - Live registers at the loop head and at 0x4f657eb (cdb) prove the failing
    path: al=0, i.e. 0x4f65820 returned FALSE.
  - 0x4f65820 starts by requiring byte [sdsm+0x78] == 1 and returns FALSE
    otherwise. The sdsm ctor at 0x28c956b sets it to 0, and NOTHING in the run
    ever writes it: the DirectStorage queue is never even called (logging every
    queue vtable slot 3..15 produced zero hits), so no completion can arrive.

Fix adopted (a compatibility shim, same class as the command-signature one):
NOP the 6-byte `jne` at 0x4f6582d (verified as 0f 85 84 00 00 00 before the
patch) so the gate only depends on the pending-work counters, and let the
factory slot-5 sub-object report ready (SLOT5_VTABLE).

Result: the spin is gone and the title advances a long way into frame setup —
221 CreateCommandAllocator(cmd_type=0/2), CreateCommittedResource, generic
GraphicsCommandList stubs, 17 DirectStorage queues — then crashes ~40 ms later.

New wall: a 32-byte aligned store to an invalid address inside
VCRUNTIME140!memcpy (vmovdqa [rcx],ymm1), rcx = 0x500000020, src = a valid
0xd0... heap pointer, count 985. Full call stack (cdb `kb`):

    VCRUNTIME140!memcpy
    psycho_port2_image+0x51d22dd   (byte-copy helper, dst=rdx in, src=[rcx+0x10])
    psycho_port2_image+0x247f67a   (caller: allocates r12+1 bytes, then copies)
    psycho_port2_image+0x2499f0d
    psycho_port2_image+0x249981c
    psycho_port2_image+0x374f28b
    psycho_port2_image+0x3750bad
    psycho_port2_image+0x43a4931
    psycho_port2_image+0x224070b
    psycho_port2_image+0x23cf00a
    psycho_port2_image+0x2215eca

The destination comes straight out of the title's allocator, not from us:
0x247f65f does `lea ecx,[r12+1]; call 0x247fc20`, and 0x247fc20 tail-jumps into
the generic allocator 0x4fac3c0 (align 16, allocator object at RVA 0x51c1560,
first virtual entry = RVA 0x3db8160). Tracing that dispatch logs, for the first
allocation, rcx=0x7ffed3991560 / vtable=0x7ffed2dc5420 / fn=0x7ffed1588160 —
i.e. the title's own heap, not an HLE stub. So the bogus pointer means the
title's heap hands out a broken block, not that we returned something wrong.

Also fixed this round: the VEH now resolves the module that owns a faulting RIP
(GetModuleHandleExA + GetModuleFileNameA) instead of logging a meaningless rva;
that is how `VCRUNTIME140.dll@0x1c1d3` and the `owner=` field appear.

Next: explain 0x500000020 — catch the exact allocation that returns it (break
on 0x247f675 filtered by the request size) and check whether the title's heap
was corrupted by a write of ours or by an uninitialised callbacks table in the
memory-manager interface.

## ROOT CAUSE OF THE 0x...00000020 POINTERS (boot151-157): CONSOLE VA RESERVATIONS, COMMIT ON TOUCH

The bogus destinations are not heap garbage, they are console-style address
space windows the title reserves itself and then writes into without committing:

  - Mapping 0x5_0000_0000 by hand made the SAME crash reappear at 0x9_1000_0020,
    i.e. the value is a window base + tiny offset, not a heap block.
  - A startup probe of 0x9_1000_0000 (before the entry point) reports
    state=MEM_FREE, so nobody pre-reserved it: the title does it later.
  - At fault time VirtualQuery(0x9_1000_0000) reports base=0x910000000,
    RegionSize=0x200000000 (8 GiB), state=MEM_RESERVE, Protect=0x0 — the
    title reserved 8 GiB of address space and expects commit-on-touch (console
    unified memory), then wrote at +0x20.
  - Windows refuses to commit into that reservation from outside: VirtualAlloc
    (MEM_COMMIT) returns ERROR_INVALID_ADDRESS, and VirtualFree(MEM_RELEASE)
    also fails, which is what a VirtualAlloc2 placeholder reservation looks
    like (VirtualQuery shows MEM_RESERVE with Protect=0 for placeholders).

So the VEH now has a demand-map: on an access violation whose fault address is
in the user range it tries, in order, (a) a 64 MiB MEM_RESERVE|MEM_COMMIT
window, (b) a single 4 KiB page, (c) MEM_COMMIT only, (d) release + re-reserve
the same footprint + commit, logging which strategy worked, and it re-runs the
faulting instruction. A repeated fault at the same address is not remapped, so
a genuine bug still surfaces. That is how the 0x910000020 window was identified
as an 8 GiB reservation rather than a corrupt pointer.

FIX (boot159): the reservations were OUR OWN doing. XMemVirtualAlloc turned
"64K pages, no MEM_COMMIT" into a real MEM_RESERVE_PLACEHOLDER, and a
placeholder can never be committed from outside — that is why every strategy in
the demand-map returned 487. It now reserves NORMALLY (MEM_RESERVE only, RW)
for that case, and the loader's demand-map commits each block on first touch.
XMemMapPhysicalPages keeps working because its first two strategies
(MEM_COMMIT|MEM_RESERVE, then MEM_COMMIT) now succeed.

Result: the memcpy fault is gone. boot159 logs
`demand-mapped console address window ... how="commit only"` at 0x95fe16000 and
the title runs past the whole allocation, then stops on its OWN assert:
exception 0x80000003 (int3) at rva 0x344196, right after
`GetResourceAllocationInfo ... size=18446744073709551615 align=65536`, i.e. the
PC D3D12 runtime rejects the console resource desc and the title asserts on the
SIZE_MAX footprint. Exit code 3, no access violations.

Then (boot160-161) the refused desc was dumped field by field: dim=4,
width/height/depth=1, mips=1, fmt=0x1c, samp=1, flags=0 and **layout=0x105** —
not a valid PC D3D12_TEXTURE_LAYOUT (only 0..3 exist). The console desc carries
its own layout enum. get_resource_allocation_info now masks the layout to
UNKNOWN when it is above 3 (like it already did for the flags word):

  boot160: 22 x GetResourceAllocationInfo, the last ones returning SIZE_MAX.
  boot161: ZERO SIZE_MAX — real footprints (4096/4096, 4194304/4194304), so the
           title gets past the D3D12 assert at rva 0x344196 and stops later, on
           a different int3 assert at rva 0xabfe1b.

Next: identify the assert at 0xabfe1b (function bounds + the failing predicate)
and keep translating the console-only fields the PC runtime rejects.


## PERCENTAGES CORRECTED DOWN (honest accounting) + THE NEW WALL

The bars were optimistic. What actually holds, checked against a boot161-163 log:

  - M0 Native Loader 100% / M1 Memory Loader 100%: verifiable, no exceptions.
  - M2 Layer D3D12 was 85%, corrected to 70%: the title does create queues,
    allocators (440 CreateCommandAllocator), command lists (585 wrapped) and
    queries real footprints (31 GetResourceAllocationInfo), but 673 calls land
    on generic stubs (device slots 70, 86, 104-110) and 10 on the generic
    GraphicsCommandList stub, and nothing has ever been submitted/presented.
  - M2.5 Layer Other was 50%, corrected to 35%: the DirectStorage queue is a
    pure no-op — the title now calls its methods 4209 times and every single
    call returns S_OK without touching a byte of the requested data. The
    streaming path only "works" in the sense that it no longer blocks.
  - Full Playable was 23%, corrected to 12%: the window opens and init runs,
    but no frame has ever been produced for present. Calling that a fifth of
    "playable" was flattery.

Wall after the layout fix: the assert at 0xabfe1b (function 0xabfae0, a texture
footprint helper that checks `[out+8] == 0x1000` and `[out+4] == 0`) is now
NOPped, the boot moves past it, and the title dies a bit later on its own
"cannot happen" marker: int3 at rva 0x2219650, immediately after
`call qword ptr [rax+0x30]` in a 0x42-byte thunk — i.e. the title entered an
error path and called a virtual method that is expected NOT to return, while
our stub returned normally.

Root cause of that error path is the footprint itself: PC D3D12 answers the
query with align=4194304 (4 MiB, the MSAA granularity) where the console helper
insists on 0x1000, so the title takes its "unsupported" branch. NOTE: the
`call [rax+0x360]` in that helper is NOT our device table — replacing device
slot 108 with a logging stub produced ZERO calls, so the callee is a title-side
object vtable. Next step: trace that call site (0xabfda9 / 0xabfe07) to identify
the object and decide whether to clamp the reported alignment to the console's
0x1000 or translate the query.


## ASSERT-SKIPPING SHIM + WALL MOVE (boot166-171)

The title's asserts are `__debugbreak()` (int3) compiled into the console build.
Dying on them is unnecessary on PC, so the VEH now treats STATUS_BREAKPOINT on an
int3 *inside the image* (and not one of our trace sites) as a warning: it logs
the rva and steps over the instruction. Boot171 skipped five:

    0xabfe1b  (footprint helper: high dword of the size != 0)
    0x2219650 (0x42-byte thunk, int3 right after `call [rax+0x30]`)
    0xabfe1b  (again, second resource)
    0x2219650 (again)
    0xcc2936  (rsi=0, rcx=0 — an object was NULL)

and then hit a real fault: 0xc0000005 at rva 0xcc2861 with rcx=0, rsi=0 — a NULL
dereference in the same function that raised the 0xcc2936 assert, i.e. the title
noticed a missing object and then used it anyway.

Resolved on the way: GetResourceAllocationInfo now reports the console page
alignment (0x1000) instead of the PC MSAA granularity, and its log carries
ret_ptr/pc_align so the struct the title reads can be followed. The console
texture layout (0x105) is already translated to UNKNOWN, which removed every
SIZE_MAX footprint.

Open question for the next session: the helper at 0xabfae0 copies the footprint
from rbx, not from the struct our slot-25 delegate filled, and it calls
`[rax+0x360]` (slot 108) on an object that is NOT our device table (a slot-108
logging stub recorded zero calls). That call leaves the destination untouched,
so the title reads junk with a non-zero high dword and asserts. Next step: catch
the caller chain of the 0xcc2861 NULL dereference and identify that object.


### Follow-up (boot172-173): the NULL is passed IN, not produced there

Disassembly of the faulting function (0xcc2840) is unambiguous:

    0xcc284c  mov rdi, rcx
    0xcc284f  test rcx, rcx
    0xcc2852  je 0xcc2936          ; assert (rcx == NULL)
    0xcc2861  test byte [rdi+0x10], 4   ; <-- the AV, rdi == NULL

So the assert is the guard for a NULL argument and the fault is only the
fall-through after we skip it: some caller passes rcx == 0. The raw [rsp..]
words at the assert are non-image values, so the next session should capture a
real backtrace (RtlCaptureStackBackTrace in the VEH) instead of scanning the
stack by hand.

Where the NULL most plausibly comes from is the streaming path: the title calls
the DirectStorage queue 4209 times per boot and every method is a no-op that
returns S_OK without reading a byte, so buffers stay empty and structures that
should have been populated by a completion contain NULL. That is an
implementation gap, not a translation bug — the queue has to be real.

Next concrete work (in order):
  1. Implement the queue for real: slot 3 EnqueueRequest -> parse
     DSTORAGE_REQUEST and ReadFile into Destination+DestinationOffset,
     slot 4 EnqueueStatus -> write the HRESULT into the status array,
     slot 6 Submit -> mark the batch complete, and make the status array's
     "ready" query reflect it. That replaces 4209 no-op calls with real I/O.
  2. Backtrace capture on assert/fatal (RtlCaptureStackBackTrace).
  3. Re-run and see whether the 0xcc2840 NULL disappears.


### DirectStorage queue slot 3: the real request shape (boot174)

Logging slot 3 turned out to be the queue's only hot method (4209 calls/boot).
The first three calls carry requests of 0x38 bytes; two consecutive ones:

    +0x00  u64  0x1                (constant: request type/options)
    +0x08  u64  0x1049fd210        (per request: source handle/pointer)
    +0x10  u64  0x0                (constant: source offset)
    +0x18  u64  0x10000            (constant: 64 KiB, the chunk size)
    +0x20  u64  0x1ab1b9cfcc0      (constant across requests: tag/cookie)
    +0x28  u64  0x1057d7c0         (per request: destination buffer)
    +0x30  u64  0x4594             (per request: byte count, 17812)

Second call differs only in +0x08 (0x104a0d210), +0x28 (0x10581d60) and +0x30
(0x4770). So the sensible read is: type, source, source offset, chunk size, tag,
destination, size — which is enough to implement a synchronous
"ReadFile(source, offset, size) -> destination" shim for slot 3.

Both the source and the destination live in the title's own heap
(0x10xxxxxxx), so the read has to go through the handle our
IDStorageFactory::OpenFile returned, not a raw path.
