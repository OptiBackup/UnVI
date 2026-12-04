//! Native 2D fill passes (`native_rect.hlsl`) selected by the captured title fingerprints.
//!
//! Each arm lists every captured container with the same GFX10 code and I/O.

use crate::fingerprint;

const VS_ROWS: &[u8] = include_bytes!("native_rect_vs_rows.dxil");
const VS_INDEXED: &[u8] = include_bytes!("native_rect_vs_indexed.dxil");
const VS_ROW_CONSTANTS_FAR: &[u8] = include_bytes!("native_rect_vs_row_constants_far.dxil");
const PS_FILL: &[u8] = include_bytes!("native_rect_ps_fill.dxil");
const PS_FILL_MUL: &[u8] = include_bytes!("native_rect_ps_fill_mul.dxil");

pub fn replacement(vertex: &[u8], pixel: &[u8]) -> Option<(&'static [u8], &'static [u8])> {
    let vertex = match (vertex.len(), fingerprint(vertex).fnv1a64) {
        // Rows 0 and 1 of the slot 0 buffer.
        (912, 0x735879f7cafa899d) => VS_ROWS,
        // Rows 2 * COLOR1 and the next of the slot 0 buffer.
        (1060, 0x8bb464ff7502f784) => VS_INDEXED,
        // Slot 0 constants, at depth 1.
        (912, 0x89e372ec3ef39678) => VS_ROW_CONSTANTS_FAR,
        _ => return None,
    };
    let pixel = match (pixel.len(), fingerprint(pixel).fnv1a64) {
        (884, 0x92fe47e2fc3fcf23) | (904, 0x60d2c56ffe54667a) | (908, 0x05d25eeba759df11) => {
            PS_FILL
        }
        (920, 0xa14f5b7d60b3cfe3 | 0xe389bb860ed4b852) => PS_FILL_MUL,
        _ => return None,
    };
    Some((vertex, pixel))
}

pub fn is_program_pair(vertex: &[u8], pixel: &[u8]) -> bool {
    [VS_ROWS, VS_INDEXED, VS_ROW_CONSTANTS_FAR].contains(&vertex)
        && [PS_FILL, PS_FILL_MUL].contains(&pixel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_are_native_dxil_and_unknown_pairs_are_kept() {
        for shader in [
            VS_ROWS,
            VS_INDEXED,
            VS_ROW_CONSTANTS_FAR,
            PS_FILL,
            PS_FILL_MUL,
        ] {
            assert!(shader.starts_with(b"DXBC"));
            assert!(shader.windows(4).any(|part| part == b"DXIL"));
            assert!(!shader.windows(4).any(|part| part == b"XDAT"));
        }
        assert!(replacement(&[0; 912], &[0; 904]).is_none());
        assert!(is_program_pair(VS_INDEXED, PS_FILL));
        assert!(!is_program_pair(PS_FILL, VS_INDEXED));
    }
}
