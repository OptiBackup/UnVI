//! Hand-written Windows shaders for the title's first clear pass.

use crate::{ShaderFingerprint, fingerprint};

const CLEAR_VS: ShaderFingerprint = ShaderFingerprint {
    length: 992,
    fnv1a64: 0xe5fcb71cbca948c4,
};
const CLEAR_PS: ShaderFingerprint = ShaderFingerprint {
    length: 964,
    fnv1a64: 0x7ba0e3e2345b876d,
};

/// Select both stages together; an unidentified pass is never substituted.
pub fn replacement(vertex: &[u8], pixel: &[u8]) -> Option<(&'static [u8], &'static [u8])> {
    if vertex.len() != CLEAR_VS.length || pixel.len() != CLEAR_PS.length {
        return None;
    }
    (fingerprint(vertex) == CLEAR_VS && fingerprint(pixel) == CLEAR_PS).then_some(programs())
}

pub fn programs() -> (&'static [u8], &'static [u8]) {
    (
        include_bytes!("native_clear_vs.dxil").as_slice(),
        include_bytes!("native_clear_ps.dxil").as_slice(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrelated_shader_pairs_are_not_replaced() {
        assert!(replacement(b"DXBC", b"DXBC").is_none());
        assert!(replacement(&[0; 992], &[0; 964]).is_none());
    }

    #[test]
    fn native_shaders_are_dxbc_containers() {
        for bytes in [
            include_bytes!("native_clear_vs.dxil").as_slice(),
            include_bytes!("native_clear_ps.dxil").as_slice(),
        ] {
            assert!(bytes.starts_with(b"DXBC"));
            assert!(bytes.windows(4).any(|word| word == b"DXIL"));
            assert!(!bytes.windows(4).any(|word| word == b"XDAT"));
        }
    }
}
