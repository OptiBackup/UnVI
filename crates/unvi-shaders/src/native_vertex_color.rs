//! Native colored-vertex passes selected by the captured title fingerprints.

use crate::fingerprint;

pub fn replacement(vertex: &[u8], pixel: &[u8]) -> Option<(&'static [u8], &'static [u8])> {
    let vertex = match (vertex.len(), fingerprint(vertex).fnv1a64) {
        (1060, 0x36d9db32d177085f) => include_bytes!("native_vertex_color_vs5.dxil").as_slice(),
        (1076, 0x1d37496529ec7149) | (1084, 0x7d8f51dc60f63513) => {
            include_bytes!("native_vertex_color_vs8.dxil").as_slice()
        }
        _ => return None,
    };
    let pixel = match (pixel.len(), fingerprint(pixel).fnv1a64) {
        (924, 0x369d262c0ef7b8ff | 0xaa71bf229112ca80) => {
            include_bytes!("native_vertex_color_ps.dxil").as_slice()
        }
        (940, 0x83c7bdeaf352de0d) | (944, 0xfe218b393ff92540) => {
            include_bytes!("native_vertex_color_mul.dxil").as_slice()
        }
        _ => return None,
    };
    Some((vertex, pixel))
}

pub fn is_program_pair(vertex: &[u8], pixel: &[u8]) -> bool {
    let vertices = [
        include_bytes!("native_vertex_color_vs5.dxil").as_slice(),
        include_bytes!("native_vertex_color_vs8.dxil").as_slice(),
    ];
    let pixels = [
        include_bytes!("native_vertex_color_ps.dxil").as_slice(),
        include_bytes!("native_vertex_color_mul.dxil").as_slice(),
    ];
    vertices.contains(&vertex) && pixels.contains(&pixel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_pairs_are_accepted() {
        assert!(replacement(&[0; 1060], &[0; 924]).is_none());
        assert!(is_program_pair(
            include_bytes!("native_vertex_color_vs5.dxil"),
            include_bytes!("native_vertex_color_mul.dxil"),
        ));
        assert!(!is_program_pair(b"DXBC", b"DXBC"));
    }

    #[test]
    fn programs_are_native_dxil() {
        for shader in [
            include_bytes!("native_vertex_color_vs5.dxil").as_slice(),
            include_bytes!("native_vertex_color_vs8.dxil").as_slice(),
            include_bytes!("native_vertex_color_ps.dxil").as_slice(),
            include_bytes!("native_vertex_color_mul.dxil").as_slice(),
        ] {
            assert!(shader.starts_with(b"DXBC"));
            assert!(shader.windows(4).any(|part| part == b"DXIL"));
            assert!(!shader.windows(4).any(|part| part == b"XDAT"));
        }
    }
}
