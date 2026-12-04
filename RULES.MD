# UnVI — Project Rules

These rules apply to every change in this workspace. Read them together with
`CODESTYLE.MD`. Architecture, history and current state live in
`docs/UNVI-MASTER-PLAN.md` and `docs/UNVI-PROGRESO-Y-HOJA-DE-RUTA-V55.md`.

## 1. Everything native

UnVI is a native Windows port layer for one Xbox/GDK title. It is **not an
emulator** and must never become one.

- Solve problems by hooking the title's own functions and calling native
  Windows APIs directly. Do not rebuild console hardware or OS behavior in
  software.
- **Memory:** do not emulate the console's unified memory, page tables or
  physical pages. Hook the title's allocators, mappers and copy routines and
  back them with native Windows virtual memory and real D3D12 heaps/resources.
  No CPU shadow copies, mirror pages or sync-by-scanning when a hook on the
  producer or consumer can give the exact native resource instead.
- **Graphics:** hook the title's render passes and drive native D3D12/DXGI
  directly: native resources, states, barriers, queues and fences. Shaders are
  our own HLSL compiled to DXIL with DXC. No GPU command-stream interpreter,
  no GFX10/ISA translator inside `unvi.dll`, no console command buffers.
- **Services (user, saves, package, input, networking, audio, storage):** use
  the real Windows/GDK runtime. Hook only the point where the title's contract
  differs from Windows and adapt it there.
- Existing adapters (shadow memory, table mirroring, generated shaders, etc.)
  are migration steps, not the target. Replace them with native hooks once the
  native path is proven equivalent; do not extend them.
- The owner-approved exceptions listed in the master plan (offline user, local
  saves, installed package, keyboard pad) stay as they are. Do not add new
  exceptions without explicit owner approval.

## 2. Correctness over progress

- Do not invent signatures, layouts, vtables, ordinals, flags, formats,
  pitches or semantics. Prove them from the binary, logs or headers.
- Do not fabricate objects or handles, skip commands or waits, fake
  completion, or hide debug-layer errors to get past a crash.
- A stub never becomes `Implemented` because it avoids a crash. ABI is not
  `Verified` without evidence. Only `Implemented && Verified` is redirectable.
- Keep the distinction: PSO accepted ≠ draw recorded ≠ submitted ≠ GPU
  completed ≠ visible frame. Never claim the game works until it is run and
  shown.

## 3. Clean codebase

- Victory is a read-only reference for understanding contracts. It is not a
  dependency, and its emulator architecture is not copied.
- No Victory names in code: no identifiers, module names, comments, log
  messages or env vars referencing it. Code describes what it does natively,
  not where it came from.
- License attribution for adapted code goes in `THIRD-PARTY-NOTICES.md` only
  (GPL attribution must be kept there). When you touch a file that still
  mentions Victory inline, move that mention to the notices file.
- No hacks, no magic workarounds, no temporary experiments left in source.
  Diagnostics are opt-in through `UNVI_*` env vars and go through
  `unvi_diagnostics`.
- Do not delete dead code without asking first.

## 4. Architecture

- One deployable compatibility DLL: `unvi.dll`. No proxy DLLs per API.
- `unvi-patcher.exe` stays outside the game process, works on copies and is
  always reversible. Never modify the original executable or dump assets.
- Windows API sets and the CRT stay native; only Xbox/GDK imports go to UnVI.
- Respect the existing crate boundaries; do not add large dependencies when an
  existing capability covers the need.
- Offline tools (`tools/`) are never linked into `unvi.dll`.

## 5. Workflow

- Code, comments and identifiers in English. Reports and progress docs in
  Spanish. Talk to the owner in Spanish.
- No Git (not even `status`), no commits.
- Before closing a round: `cargo fmt --all -- --check`,
  `cargo test --workspace --offline`, and the Release build of `unvi-dll` and
  `unvi-patcher`.
- Each test run goes into a new, independent install folder; never overwrite
  previous installs, logs or captures.
- Update the master plan and write a round report with real evidence.
