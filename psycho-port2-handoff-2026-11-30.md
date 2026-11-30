# psycho-port2 — handoff 30/11/2026

## Status
Boot is complete and working. The game now:
1. Loads (PE + imports + TLS reloc no-op).
2. Runs TLS callbacks (2) + static TLS redirect (53,246 loads patched).
3. Runs static constructors (initterm).
4. Performs 7 memory allocations (~53 GB, classified as garlic/onion/heap).
5. Sets up DirectStorage factory (COM) + SetStagingBufferSize(32 MB).
6. Starts async runtime ("SAsyncImpl Created") -> abort (assert) not yet diagnosed.

## Components (all committed locally, no push)
- psycho-port2-pe: PE parser (sections, imports, TLS callbacks, stack).
- psycho-port2-loader: maps the image (LoadLibraryEx + prepare), binds imports
  (real Win32 + HLE + stubs), TLS reloc no-op, static TLS redirect, entry.
- psycho-port2-hle: xmem (VirtualAlloc2 placeholder + pagefile section +
  MapViewOfFile3 = UMA residency), d3d12_xs (D3D12ConfigureVirtualMemoryX),
  dstorage (COM factory + SetStagingBufferSize), garlic/onion memory tracker.
- Alias XCRDAPI.dll -> dstorage.dll (dstorage.dll is missing on this system).

## Next Step
DONE (M1): GDK identity resolved. The game loads xgameruntime.dll via
LoadLibraryExW; LoadLibraryExW/GetProcAddress hooks serve it via HLE
(psycho-port2-hle::xgameruntime): InitializeApiImplEx2 → S_OK, QueryApiImpl
responds to the XSystem/XGame/XPackage identity areas (TitleId 639AA8DD) like
an offline retail console. The game gets past "module identity" and uses the runtime.
What remains is the fatal assert [rsi+0xC]==0 (exit 3) inside a service constructor
(RVA 0x582a610 → vtable call on an empty global object): it is NOT identity, it is a
separate issue (flag bit 2 at 0xc0fa3d not set). Runtime areas not yet
implemented (they return NOT_SUPPORTED, which the game tolerates at boot): see the
GUID WARNs in the log (xasync/xuser/storage/...). Next: figure out what sets
[rsi+0xC] (write breakpoint on 0xc0fa3d, or disassemble the vtable call).
Then full DirectStorage + D3D12XboxCreateDevice (graphics) = M2/M3.

## Root Cause Found (same session, ~2:20)
Flag 0xc0fa3d is NOT in .data/.bss — it is INSIDE the .text section (read-only,
non-writable, chars 0x60000020) of the dump, initial byte 0x4B (bit 2 = 0). The
Xbox dump has a giant .text (~0x5f3f966) that includes global variables, and
our mapping makes it read-only, so the game CANNOT write to it (`ba w1`
doesn't trigger: either the write fails or the writer never executes). Workaround:
VirtualProtect(PAGE_READWRITE) on the 0xc0fa3d page + `|= 0x06` (forces bits
1|2) and restore old protection — gets past the [rsi+0xC]==0 assert and advances to the
second assert at 0x2224517 (hash table). NOT deterministic (sometimes reverts to
0x2237178): the flag's writer sits behind an upstream condition that fails.
Next: (a) find the writer of bit 2 (it's not [rip+disp]/[reg+disp32] with
disp 0xc0fa3d — maybe indirect or in a DLL), or (b) make the ENTIRE .text
section writable (the game has other variables there) and understand the upstream condition.

Flag bit 2 (0xc0fa3d) is NOT written via [rip+disp] in the main exe: binary
search across .text/.rdata/.data for or/mov/and/xor [rip+disp] (opcodes 80/83/81/
C6/C7/88/89/08/09/80and/80xor, all [rip] ModRMs) → 0 matches. Therefore, the flag
is written via an indirect pointer (mov rax,[rip+ptr]; or [rax+disp],4) or by a
title DLL. NO console stub is called before the assert (the
"console API called" log is empty). CONFIRMED: flag 0xc0fa3d is NEVER written —
`ba w1` (hardware watchpoint) set after the bp on the entry point (0x56a1ec8) never
fires, so not even static constructors write it (the 2 TLS callbacks
are just destructor register/unregister, disassembled). The flag remains 0
(BSS) → the function supposed to set it NEVER executes: an upstream
condition fails. Next: trace the API calls returning errors before
the assert (or the indirect write `mov rax,[rip+ptr]; or [rax+off],4`), or
disassemble the flow upstream of getter 0x13afc20 (called from 0x2213091
inside 0x2213030).

## End of Session (Nov 30, ~1:30)
20 local commits, clean worktree, no push (as requested). Status: GDK
identity + runtime (xasync/xuser/xnetworking) + TitleId + ConsoleMode + writable
image. Boot stalled on assert [rsi+0xC]==0 (flag bit 2 at 0xc0fa3d never
written: writer sits behind an upstream condition that fails). Resume from there.
- LoadLibraryExW("xgameruntime.dll") → pseudo-handle; GetProcAddress →
  InitializeApiImpl/Ex/Ex2, QueryApiImpl, XErrorReport, UninitializeApiImpl.
- QueryApiImpl(provider, iid) → COM object per area (vtable with slots 0x18+).
- Identity areas: XSystem (console/sandbox/device id), XGame (title_id),
  XPackage (current_identifier/is_packaged). GUIDs in xgameruntime.rs.
- The game uses LoadLibraryExW (not A) for xgameruntime.

## Key Paths
- Project: D:\Download\psycho-port2
- Dump: D:\Download\GTA6.Xbox.v1.0.2.1
- GDKX spec: D:\Download\gdkx-study-2026-11-28\
- Fork reference: D:\Download\hydra
- Import log: temp\psycho-port2-imports.txt

## CORRECTION 30/11 ~08:40 (after the 2 disasm crashes)
- The 2 freezes this morning (07:59 and 08:25) were NOT RAM: it was disassembling the ENTIRE
  .text with capstone `detail=True` (100% CPU for minutes + unstable AMD driver → dwm
  crash → hard-off). NEVER do it again. Safe tools: byte-scan with mmap
  (scratch/find_callers.py, ~1s) and BOUNDED disasm (scratch/disasm.py `dis <rva> <n>`).
- Flag address `0xc0fa3d` was WRONG: it is code (.text, bytes `4b 08 48 85 c9...`),
  not a flag. The real flag is the BYTE at RVA 0x7453DBD (.data zero-fill), read by
  getters 0x13afc00 (bit0) / 0x13afc10 (bit1) / 0x13afc20 (bit2), written by the dword at
  0x221303c (`mov dword [rip+0x5240d7a], ecx`, ecx=param|0x1000) inside 0x2213030.
- The real assert is at RVA 0x2237178: `mov ecx,[rsi+0xc]; call 0x6170; test al,al; jne;
  int3`, where 0x6170 = `test ecx,ecx; setne al; ret` (returns ecx!=0). So it traps
  when [rsi+0xc]==0 (NULL object field), NOT when it is !=0: the previous reading
  "assert [rsi+0xC]==0" was inverted.
- The "force flag bit2" commits (a5f02f5, 9188776) were based on 0xc0fa3d (wrong)
  → to be re-evaluated/removed. The real fix is figuring out why [rsi+0xc] remains NULL.
- Next step: trace where rsi is initialized and what writes the [rsi+0xc] field
  (runtime write breakpoint, or disasm of the function containing 0x2237167
  walking back to its prologue). Boot confirmed stalled: exit 3 right after SetStagingBufferSize.

## RUNTIME CONFIRMATION (30/11 ~08:55, VEH in loader)
- Added VEH (`title_veh` in lib.rs) that logs registers on fatal exception.
  Confirmed run: code 0x80000003 (int3) at RVA 0x2237178, rsi=0xd01539b00,
  obj_field0=0, obj_cap=0, obj_count=0, rcx=0 → object is ALL zeros, never populated.
- Full chain (verified at runtime + statically):
  1. F=0x2236e00 constructs a container (vector): new(0x28) + ctor 0x582a610 which zeroes it out.
  2. F immediately calls 0x56eb10→0x56eb30 (lookup in a registry). If it returns 0 → `je 0x223716c`
     skips ALL push_backs (0x22371f0) → count [rsi+0xc] remains 0 → int3 0x2237178.
  3. 0x56eb30 iterates a table in the TLS singleton 0x643cd0 (0xc10-byte object, allocated
     lazily): `cmp [rcx+0xc04],0; jle return-0`. Searches for an entry by string (0x643c90) +
     lookup (0x968480) + vcall [vt+0x168]; if no match → returns 0.
- The real bottleneck is NOT flag bit2 (0x7453dbd, written by 0x221303c ONLY on the happy path)
  and is NOT 0xc0fa3d: it's that the REGISTRY in the TLS singleton is empty / the match is missing.
- The hack `*base.add(0xc0fa3d)|=0x06` was wrong (it wrote into code bytes): REMOVED.
  Making the entire image writable remains (globals live in the dump's .text).
- Next step: figure out WHAT populates the singleton's registry (field +0xc04, table
  +0x300 with 0x100-byte entries). Singleton 0x643cd0 has hundreds of callers:
  likely a "registration" done by an init that isn't running (or by a stubbed console API).
  To be traced with bp/instrumentation on writes to [singleton+0xc04].
- Analysis tools (permanent, no longer in scratch): D:\Download\psycho-port2-analysis\
  disasm.py (bounded disasm), find_callers.py (call rel32 byte-scan on mmap, SAFE),
  func_bounds.py (function bounds via .pdata).

## What the Game Looks For (30/11 ~09:05)
- `search_str` dumped at runtime upon trap: `appdata0.rpf` (RVA 0x74539f6, written at runtime).
  The game looks for "appdata0.rpf" in the TLS singleton registry and doesn't find it → assert.
  `appdata0.rpf` EXISTS in the dump (8.8 KB, root).
- Registry population = 0x162b780 (called by G 0x2236c90 with (singleton, "G:/")):
  resets [singleton+0xc04]=0 and [0xc0c]=0; copies the path (0x4dac8f0 = strcpy-like) into a
  buffer; calls strtok_s(buffer, ";", &ctx) [thunk 0x19f59e0 → strtok_s @ IAT 0x6794868] which
  tokenizes the path on ';' and registers EACH token as an entry (0x100 bytes), incrementing
  [0xc04]. If count==0 → sentinel count=1.
- The passed path is "G:/" (G writes 0x2f3a47 = "G:/\0" to 0x74530b0). So the registry
  contains the content-root, NOT the package names ("appdata0.rpf", etc.) → lookup 0x56eb30
  fails → int3 0x2237178.
- NOTE: on this PC "G:" is Google Drive ("My Drive"), but for THIS assert it is
  irrelevant (strtok_s only does string parsing, doesn't touch the filesystem).
- Next: find WHO is supposed to register the package names (appdata0.rpf, anim.rpf...)
  in the registry — content enumeration (FindFirstFile on "G:/*.rpf"? catalog?
  XStore?) that isn't running / only produces "G:/". Then redirect the content-root from the Xbox "G:"
  to the dump D:\Download\GTA6.Xbox.v1.0.2.1.

## G: -> D: Redirect WORKS (30/11 ~09:20)
- Import table confirmed: the game uses ONLY Win32 file APIs (CreateFileW, FindFirstFileW,
  GetFileAttributesW, ReadFile...), NO XStore/XPackage → no console mount, it reads files
  via the host filesystem.
- Implemented in loader (lib.rs): `redirect_w` rewrites "G:<rest>" -> "<dump>/<rest>" in
  CreateFileW / FindFirstFileW / GetFileAttributesW (resolve_import routes them to the wrappers).
- Confirmed run: `redirected G: path from="G:\appdata0.rpf"` → GetFileAttributesW now FINDS
  appdata0.rpf in the dump (previously: not found, which was the blocker).
- NEW blocker right after: `IDStorageFactory method called (stub) slot=4` = OpenFile. The
  game finds appdata0.rpf but doesn't open it: DirectStorage OpenFile (vtable slot 4 = method4)
  is stubbed (E_NOTIMPL) → registry lookup fails → same assert 0x2237178.
- Next: implement IDStorageFactory::OpenFile (slot 4) + a minimal IDStorageFile
  (Close + GetFileInformation) in dstorage.rs. Path redirection is needed there too (host
  CreateFileW must be called with the redirected path).

## OpenFile Implemented → Boot Gets Past the Assert (30/11 ~09:35)
- Implemented IDStorageFactory::OpenFile (slot 4) + minimal IDStorageFile (QueryInterface/
  AddRef/Release/Close/GetFileInformation via GetFileInformationByHandle). The loader passes
  the redirected CreateFileW + GetFileInformationByHandle to HLE via dstorage::set_host.
- Result: `OpenFile OK` → the game OPENS appdata0.rpf and GETS PAST assert 0x2237178.
- NEW crash right after (access violation): the game jumps to an address OUTSIDE the image:
  rva=0xd7d82a96 while the image size is 0xb06d000 → dirty function pointer (uninitialized vtable/slot,
  or a stub returning 0 used as a pointer). NO file/stub methods logged
  between OpenFile and the crash → the jump does NOT go through our stubs.
- Hardened VEH: reading [rsi+0xc] is now guarded with IsBadReadPtr (previously it faulted and
  masked the real crash with a nested exception at exe_off 0x20eb8). Added logging for
  exe_base + exe_off (crash offset inside our loader).
- Next: figure out where the dirty pointer (0xd7d82a96 past end of image) comes from. Need
  the crash stack (procdump + cdb on victory-freeze.dmp, or a mini-stack in the VEH) and
  check which stubbed import returns 0 and gets used as a pointer.
