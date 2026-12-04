//! Native scalar depth copy candidate for CS_CopyDepth.

use crate::{ShaderFingerprint, fingerprint};

const COPY_DEPTH: ShaderFingerprint = ShaderFingerprint {
    length: 1088,
    fnv1a64: 0x54ab803a5a44b5d1,
};

/// Identifies the captured pass. The caller must independently verify the
/// root signature, scalar 2D views, mip, extent and dispatch contract.
pub fn candidate(original: &[u8]) -> Option<&'static [u8]> {
    (original.len() == COPY_DEPTH.length && fingerprint(original) == COPY_DEPTH)
        .then_some(include_bytes!("native_depth_copy.dxil").as_slice())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrelated_compute_is_not_selected() {
        assert!(candidate(&[0; 1088]).is_none());
        assert!(candidate(b"DXBC").is_none());
        let native = include_bytes!("native_depth_copy.dxil");
        assert!(native.starts_with(b"DXBC"));
        assert!(native.windows(4).any(|part| part == b"DXIL"));
        assert!(!native.windows(4).any(|part| part == b"XDAT"));
    }
}
