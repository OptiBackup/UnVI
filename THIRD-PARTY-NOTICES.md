# Third-party notices

UnVI is licensed under GPL-3.0-or-later. Parts of it are adapted from the
projects below. Their attribution lives here so the source code describes only
what it does.

## Victory Ultra Lite (GPL-3.0-or-later)

Used as a reference and, for the files below, as the source of adapted code.
No Victory crate is a dependency of `unvi.dll`.

| UnVI file | Adapted from |
|---|---|
| `crates/unvi-memory/src/xmem.rs` | `victory-hle/src/modules/xmem.rs` |
| `crates/unvi-xg/src/xg.rs` | `victory-hle/src/modules/xg.rs` |
| `crates/unvi-xg/src/texture.rs` | `victory-formats` (texture layouts) |
| `crates/unvi-xbox/src/acphal.rs` | `victory-hle/src/modules/audio.rs` |
| `crates/unvi-xma` | `victory-formats` (XMA decoder port) |
| `crates/unvi-xbox/src/native_dstorage/console.rs` | `victory-hle` dstorage module (interface slots and layouts) |
| `crates/unvi-dsp` | `victory-hle` DSP module |
| `crates/unvi-dll/src/lib.rs` (XDsp exports) | `victory-hle` XDsp declarations |
| `crates/unvi-dll/src/patches/offline_user.rs` | `victory-hle/src/modules/xuser.rs` |
| `crates/unvi-dll/src/patches/offline_saves.rs` | `victory-hle/src/modules/xgamesave.rs` |
| `crates/unvi-dll/src/patches/offline_package.rs` | `victory-hle/src/modules/xpackage.rs` |
| `crates/unvi-dll/src/patches/keyboard_pad.rs` | `victory-hle/src/modules/gameinput.rs` (device/reading layouts, key map) |
| `crates/unvi-graphics/src/d3d12/allocators.rs` | `victory-gpu/src/list.rs` |
| `crates/unvi-graphics/src/d3d12/queue.rs` | `victory-gpu/src/queue.rs` |
| `tools/unvi-shadergen` | links `victory-shader` (GFX10 decoder); offline tool, never linked into `unvi.dll` |

Rewritten without Victory code (2026-12-03): `unvi-pe` (now built only on
`object` and the PE/COFF specification), the D3D12 export loading in
`unvi-graphics/src/d3d12.rs`, and the inline sampler decoding in
`root_slots.rs` (AMD's published GFX10 `SQ_IMG_SAMP_WORD*` registers).

`crates/unvi-graphics/src/d3d12/xbox_*.rs` is UnVI code; it took only console
slot and layout facts from Victory's notes. Those facts are now backed by the
title's own binary and run logs in `docs/UNVI-ABI-EVIDENCIA.md`.

## FFmpeg (LGPL-2.1-or-later)

The decoder lives alone in the `unvi-xma` crate. It came through Victory's
GPL-3.0 port of FFmpeg, so the crate is GPL-3.0-or-later until that port's
own changes are replaced; FFmpeg's original code stays LGPL-2.1-or-later.

- `crates/unvi-xma/src/lib.rs`: frame decoder follows `libavcodec/wmaprodec.c`.
- `crates/unvi-xma/src/tables.rs`: tables converted from `libavcodec/wmaprodata.h`.

## AMD / Mesa addrlib (MIT)

- `crates/unvi-xg/src/texture.rs`: texture layout engine; its addrlib attribution is kept in the file.

## Cargo dependencies

- `object` — PE structure reading in `unvi-pe`.
- `zlib-rs` — inflate for DirectStorage.
- `opus-pure` (BSD-3-Clause) — Opus decoding for XAPU.

See each crate's own license for its terms.
