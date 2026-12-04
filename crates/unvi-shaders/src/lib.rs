#![forbid(unsafe_code)]

pub mod capture;
pub mod generated;
pub mod native_blit;
pub mod native_clear;
pub mod native_depth_copy;
pub mod native_fullscreen;
pub mod native_rect;
pub mod native_rectangle_geometry;
pub mod native_vertex_color;
pub mod root;

/// The hand-written native pair for a title vertex/pixel pair, if one exists.
pub fn replacement(vertex: &[u8], pixel: &[u8]) -> Option<(&'static [u8], &'static [u8])> {
    native_clear::replacement(vertex, pixel)
        .or_else(|| native_vertex_color::replacement(vertex, pixel))
        .or_else(|| native_rect::replacement(vertex, pixel))
        .or_else(|| native_blit::replacement(vertex, pixel))
        .or_else(|| native_fullscreen::replacement(vertex, pixel))
        .or_else(|| generated::replacement(vertex, pixel))
}

/// True when both programs are native replacements from this crate.
pub fn is_program_pair(vertex: &[u8], pixel: &[u8]) -> bool {
    native_clear::programs() == (vertex, pixel)
        || native_vertex_color::is_program_pair(vertex, pixel)
        || native_rect::is_program_pair(vertex, pixel)
        || native_blit::is_program_pair(vertex, pixel)
        || native_fullscreen::is_program_pair(vertex, pixel)
        || generated::is_program_pair(vertex, pixel)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShaderStage {
    Vertex,
    Pixel,
    Geometry,
    Hull,
    Domain,
    Compute,
    Library,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranslationState {
    Unclassified,
    Analyzed,
    Translated,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShaderFingerprint {
    pub length: usize,
    pub fnv1a64: u64,
}

pub fn fingerprint(bytecode: &[u8]) -> ShaderFingerprint {
    let hash = bytecode.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01B3)
    });
    ShaderFingerprint {
        length: bytecode.len(),
        fnv1a64: hash,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_are_stable_and_include_length() {
        let first = fingerprint(b"shader");
        assert_eq!(first, fingerprint(b"shader"));
        assert_ne!(first, fingerprint(b"shader2"));
        assert_eq!(first.length, 6);
    }
}
