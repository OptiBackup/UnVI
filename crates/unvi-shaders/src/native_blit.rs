//! Native textured copies (`native_blit.hlsl`) selected by the captured title fingerprints.
//!
//! Each arm lists every captured container with the same GFX10 code and I/O; they differ
//! only in metadata such as the declared register numbers, which the title root decides.

use crate::fingerprint;

const VS: &[u8] = include_bytes!("native_blit_vs.dxil");
const VS_MAPPED: &[u8] = include_bytes!("native_blit_vs_mapped.dxil");
const VS_INDEXED: &[u8] = include_bytes!("native_blit_vs_indexed.dxil");
const PS: &[u8] = include_bytes!("native_blit_ps.dxil");
const PS_MUL: &[u8] = include_bytes!("native_blit_ps_mul.dxil");

pub fn replacement(vertex: &[u8], pixel: &[u8]) -> Option<(&'static [u8], &'static [u8])> {
    let vertex = match (vertex.len(), fingerprint(vertex).fnv1a64) {
        (1072, 0xc01f2468fc7ab810) => VS,
        (1016, 0x3f1a3a66e9cfa147) => VS_MAPPED,
        (1216, 0xd26bdadce00f428f) => VS_INDEXED,
        _ => return None,
    };
    let pixel = match (pixel.len(), fingerprint(pixel).fnv1a64) {
        (
            1088,
            0x34392a255ac594e5 | 0x3c430a8e3cdefc81 | 0xb62d133615dac09f | 0xcd0cf9b9188b950f,
        ) => PS,
        (1104, 0x4b316b42b8c1c329 | 0x602ade182738f306 | 0x7237e5f7824b21ae)
        | (1108, 0xc6ad7bfa6120b39b) => PS_MUL,
        _ => return None,
    };
    Some((vertex, pixel))
}

pub fn is_program_pair(vertex: &[u8], pixel: &[u8]) -> bool {
    [VS, VS_MAPPED, VS_INDEXED].contains(&vertex) && [PS, PS_MUL].contains(&pixel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_are_native_dxil_and_unknown_pairs_are_kept() {
        for shader in [VS, VS_MAPPED, VS_INDEXED, PS, PS_MUL] {
            assert!(shader.starts_with(b"DXBC"));
            assert!(!shader.windows(4).any(|part| part == b"XDAT"));
        }
        assert!(replacement(&[0; 1072], &[0; 1088]).is_none());
        assert!(is_program_pair(VS_MAPPED, PS_MUL));
        assert!(!is_program_pair(PS, VS));
    }
}
