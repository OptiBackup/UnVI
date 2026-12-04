//! D3D12 patches: Xbox-only invariants that native objects cannot satisfy.

use super::GamePatch;

const JMP_SHORT: u8 = 0xEB;

pub const PATCHES: &[GamePatch] = &[
    GamePatch {
        // The engine already computes the native topology in EDX. Use its
        // IASetPrimitiveTopology virtual-call branch instead of its inline packet.
        name: "native primitive topology",
        signature: "49 8B 46 18 49 3B 46 30 73 20 89 D1 C7 00 00 B6 00 C0 48 8D 15 8D A9 1B 06 0F B6 0C 11 89 48 04 48 83 C0 08 49 89 46 18 EB 0C 49 8B 06 4C 89 F1 FF 90 A0 00 00 00",
        offset: 0,
        bytes: &[JMP_SHORT, 0x28],
    },
    GamePatch {
        // The title stores the successful CreatePipelineState result at
        // pipeline+0x38. Use the existing SetPipelineState call rather than
        // accessing the private Xbox PSO and command-list representations.
        name: "native pipeline state selection",
        signature: "C5 F8 28 42 10 C4 C1 78 11 86 44 05 00 00 C5 F9 6F 42 20 C4 C1 7A 7F 86 54 05 00 00 49 8B 46 18 49 3B 46 30 0F 82 32 14 00 00 49 8B 06 4C 89 F1 FF 90 C8 00 00 00",
        offset: 0,
        bytes: &[JMP_SHORT, 0x28],
    },
    GamePatch {
        // Both branches reach the existing native index-view resolver. No
        // Xbox command memory is allocated or written by this path.
        name: "native index view selection",
        signature: "49 8B 56 18 49 3B 56 30 73 2A 81 C9 00 B7 01 40 89 0A 48 89 42 04 48 83 C2 0C 49 89 56 18 EB 28 49 8B 46 18 49 3B 46 30 72 1E",
        offset: 0,
        bytes: &[JMP_SHORT, 0x32],
    },
    GamePatch {
        name: "native null index view selection",
        signature: "49 8B 46 18 49 3B 46 30 72 1E 49 8B 06 4C 89 F1 31 D2 EB 0E 49 8B 06 48 8D 94 24 10 01 00 00",
        offset: 0,
        bytes: &[JMP_SHORT, 0x08],
    },
    GamePatch {
        // The engine has already built D3D12_VERTEX_BUFFER_VIEW records at
        // [rsp+0x110]; use its IASetVertexBuffers call, not the inline packet.
        name: "native vertex buffer selection",
        signature: "49 8B 46 18 49 3B 46 30 0F 82 CD 12 00 00 49 8B 06 4C 8D 8C 24 10 01 00 00 4C 89 F1 31 D2 FF 90 80 01 00 00",
        offset: 0,
        bytes: &[JMP_SHORT, 0x0C],
    },
    // Root parameter helper 0x32130: each dirty group has an inline packet
    // branch and a virtual-call branch. Select the virtual call for all five.
    GamePatch {
        name: "native root table selection",
        signature: "48 8B 4F 18 48 3B 4F 30 72 4C 4C 8B 0F 48 89 F9 4D 89 E8 41 FF 91 20 01 00 00",
        offset: 0,
        bytes: &[JMP_SHORT, 0x08],
    },
    GamePatch {
        name: "native cached root table selection",
        signature: "48 8B 47 18 48 3B 47 30 72 63 48 8B 07 48 89 F9 FF 90 20 01 00 00 EB C4",
        offset: 0,
        bytes: &[JMP_SHORT, 0x08],
    },
    GamePatch {
        name: "native root SRV selection",
        signature: "48 8B 4F 18 4C 01 F2 48 3B 4F 30 72 1C 48 8B 07 48 89 F9 FF 90 60 01 00 00",
        offset: 7,
        bytes: &[JMP_SHORT, 0x04],
    },
    GamePatch {
        name: "native root UAV selection",
        signature: "48 8B 4F 18 4C 01 F2 48 3B 4F 30 73 1A 89 D2 8B 94 97 44 01 00 00",
        offset: 7,
        bytes: &[JMP_SHORT, 0x1E],
    },
    GamePatch {
        name: "native root constants selection",
        signature: "48 8B 47 18 48 81 C6 48 7A 04 00 48 3B 47 30 72 29 48 8B 07 48 89 F9 49 89 F1",
        offset: 11,
        bytes: &[JMP_SHORT, 0x04],
    },
    // Compute root parameter helpers 0x248c2a0 and 0x248c6b0: as in the graphics
    // helper, select each virtual call instead of its inline command packet.
    GamePatch {
        name: "native compute PSO selection",
        signature: "48 8B 47 18 48 3B 47 30 0F 82 ED 02 00 00",
        offset: 0,
        bytes: &[JMP_SHORT, 0xC],
    },
    GamePatch {
        name: "native compute flush PSO selection",
        signature: "48 8B 47 18 48 3B 47 30 0F 82 AE 02 00 00",
        offset: 0,
        bytes: &[JMP_SHORT, 0xC],
    },
    GamePatch {
        name: "native compute table selection",
        signature: "71 FF FF 48 8B 47 18 48 3B 47 30 73 26",
        offset: 3,
        bytes: &[JMP_SHORT, 0x2E],
    },
    GamePatch {
        name: "native compute flush table selection",
        signature: "9D FF FF 48 8B 47 18 48 3B 47 30 73 26",
        offset: 3,
        bytes: &[JMP_SHORT, 0x2E],
    },
    GamePatch {
        name: "native compute table2 selection",
        signature: "1E FF FF FF EB 30 48 8B 47 18 48 3B 47 30 73 1E",
        offset: 6,
        bytes: &[JMP_SHORT, 0x26],
    },
    GamePatch {
        name: "native compute flush table2 selection",
        signature: "24 FF FF FF EB 30 48 8B 47 18 48 3B 47 30 73 1E",
        offset: 6,
        bytes: &[JMP_SHORT, 0x26],
    },
    GamePatch {
        name: "native compute SRV selection",
        signature: "6C 31 DB 41 0F B6 95 10 01 00 00 4C 8B 84 DE C0 DA 00 00 48 8B 4F 18 48 01 DA 48 3B 4F 30 73 28",
        offset: 26,
        bytes: &[JMP_SHORT, 0x2C],
    },
    GamePatch {
        name: "native compute UAV selection",
        signature: "6C 31 DB 41 0F B6 95 12 01 00 00 4C 8B 84 DE 00 DB 00 00 48 8B 4F 18 48 01 DA 48 3B 4F 30 73 28",
        offset: 26,
        bytes: &[JMP_SHORT, 0x2C],
    },
    GamePatch {
        name: "native compute flush SRV selection",
        signature: "69 31 DB 41 0F B6 95 10 01 00 00 4C 8B 84 DE C0 DA 00 00 48 8B 4F 18 48 01 DA 48 3B 4F 30 73 28",
        offset: 26,
        bytes: &[JMP_SHORT, 0x2C],
    },
    GamePatch {
        name: "native compute flush UAV selection",
        signature: "69 31 DB 41 0F B6 95 12 01 00 00 4C 8B 84 DE 00 DB 00 00 48 8B 4F 18 48 01 DA 48 3B 4F 30 73 28",
        offset: 26,
        bytes: &[JMP_SHORT, 0x2C],
    },
    GamePatch {
        name: "native compute const selection",
        signature: "48 3B 47 30 72 69",
        offset: 0,
        bytes: &[JMP_SHORT, 0x4],
    },
    GamePatch {
        name: "native compute flush const selection",
        signature: "48 3B 47 30 72 66",
        offset: 0,
        bytes: &[JMP_SHORT, 0x4],
    },
    GamePatch {
        // Dispatch tail-calls Xbox slot 14, which is Windows Dispatch as well.
        name: "native dispatch selection",
        signature: "49 8B 46 18 49 3B 46 28 72 25 49 8B 06 4C 89 F1 89 DA 41 89 F8 41 89 F1 48 8B 40 70",
        offset: 0,
        bytes: &[JMP_SHORT, 0x08],
    },
    // Xbox slots 13/14 are Windows DrawIndexedInstanced/Dispatch too.
    GamePatch {
        name: "native indexed draw selection",
        signature: "48 8B 47 18 48 3B 47 28 0F 82 C3 00 00 00 8B 4C 24 34 48 8B 07 41 89 E8 45 31 C9",
        offset: 0,
        bytes: &[JMP_SHORT, 0x0C],
    },
    GamePatch {
        name: "native single-instance indexed draw selection",
        signature: "49 8B 46 18 49 3B 46 28 72 32 49 8B 06 4C 89 F1 89 FA 41 B8 01 00 00 00",
        offset: 0,
        bytes: &[JMP_SHORT, 0x08],
    },
    GamePatch {
        name: "native compute indexed draw selection",
        signature: "49 8B 4E 18 49 3B 4E 28 72 30 4D 8B 16 4C 89 F1 89 FA 41 89 D8 41 89 F1",
        offset: 0,
        bytes: &[JMP_SHORT, 0x08],
    },
    GamePatch {
        name: "native secondary dispatch selection",
        signature: "49 8B 46 18 49 3B 46 28 72 22 49 8B 06 4C 89 F1 89 DA 41 89 F8 41 89 F1 48 8B 40 70",
        offset: 0,
        bytes: &[JMP_SHORT, 0x08],
    },
    GamePatch {
        // The engine has already cached the stencil reference in EDX.
        // Its fallback calls the native OMSetStencilRef slot (24).
        name: "native stencil reference",
        signature: "49 8B 46 18 49 3B 46 30 73 13 C7 00 00 B8 00 C0 89 50 04 48 83 C0 08 49 89 46 18 EB 0C 49 8B 06 4C 89 F1 FF 90 C0 00 00 00",
        offset: 0,
        bytes: &[JMP_SHORT, 0x1B],
    },
    GamePatch {
        // Use the title's DrawInstanced ABI, never its inline command packet.
        name: "native nonindexed draw selection",
        signature: "48 8B 47 18 48 3B 47 28 0F 82 8F 00 00 00 48 8B 07 48 89 F9 44 89 F2 41 89 E8 45 89 E9 C7 44 24 20 00 00 00 00 FF 50 60",
        offset: 0,
        bytes: &[JMP_SHORT, 0x0C],
    },
    GamePatch {
        // The native timestamp-frequency method is slot 16, not slot 18
        // (GetDesc, whose hidden output would overwrite the caller's stack).
        name: "native queue timestamp frequency",
        signature: "48 89 FA 48 8B 01 FF 90 90 00 00 00 89 C1 89 C3 E8 AB 74 A1 02 48 8B 07",
        offset: 8,
        bytes: &[0x80],
    },
    GamePatch {
        // Descriptor allocator asserts that the heap starts at the title-owned
        // address it passed in; native heaps choose their own CPU start.
        name: "descriptor heap start assert",
        signature: "48 89 46 20 48 85 DB 74 06 49 39 DE 74 01 CC",
        offset: 12,
        bytes: &[JMP_SHORT],
    },
    GamePatch {
        // Back-buffer arena asserts that at most 2 MiB stays unused; Windows
        // allocation sizes differ from the Xbox tiled sizes it was sized for.
        name: "back-buffer arena slack assert",
        signature: "48 3D FF FF 1F 00 76 01 CC",
        offset: 6,
        bytes: &[JMP_SHORT],
    },
];
