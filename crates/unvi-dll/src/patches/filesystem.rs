//! Path patches: the Xbox package root becomes the working directory.

use super::GamePatch;

/// Xbox mounts the package at `G:/`; the host runs from the game directory.
const RELATIVE_ROOT: [u8; 4] = [b'.', b'/', 0, 0];

pub const PATCHES: &[GamePatch] = &[
    GamePatch {
        // mov dword ptr [rip+disp], "G:/" before the search path is registered.
        name: "package search root",
        signature: "C7 05 ? ? ? ? 47 3A 2F 00",
        offset: 6,
        bytes: &RELATIVE_ROOT,
    },
    GamePatch {
        // `%ROOT%` expansion string, stored right after "extra:/".
        name: "%ROOT% expansion",
        signature: "65 78 74 72 61 3A 2F 00 47 3A 2F 00",
        offset: 8,
        bytes: &RELATIVE_ROOT,
    },
];
