//! Native fullscreen passes (`native_fullscreen.hlsl`) selected by the captured title fingerprints.

use crate::fingerprint;

const VS: &[u8] = include_bytes!("native_fullscreen_vs.dxil");
const PS_DEPTH_BLUR: &[u8] = include_bytes!("native_fullscreen_ps_depth_blur.dxil");

/// Every captured vertex shader with the fullscreen-triangle code and I/O.
const FULLSCREEN: &[(usize, u64)] = &[
    (1076, 0xca62f6818bda7302),
    (1084, 0x1464dd6000cdf330),
    (1084, 0x52658495a9858524),
    (1084, 0xb464a8efc9133cb8),
    (1084, 0xb9a8dae86cf12c89),
    (1092, 0x967277ece3857680),
    (1092, 0xdd70e72c8856c728),
    (1100, 0x01ed1c77e99bd4cd),
    (1100, 0x2aae3b7add31f293),
    (1104, 0x824bd07fc5334685),
    (1104, 0xa123afd4e4827788),
    (1104, 0xc78c3a2c1a47465e),
    (1112, 0x6a3f00597430e8a4),
    (1116, 0xd706af6db3ebcd05),
    (1120, 0xbdb7051ce356ff42),
    (1248, 0x8de7e19757c35be3),
    (1260, 0xf175eed4ebf84433),
    (1264, 0xbd7bbf191e059963),
    (1264, 0xdabc90ccc9151633),
    (1268, 0x02c8c42b835acd9a),
    (1268, 0x751d7670297b67f2),
    (1272, 0x02a7606ac309291e),
    (1272, 0xfaaf9bc9f740f236),
    (1276, 0x996e7e1576b34fff),
    (1280, 0x50e07734af44b7d5),
    (1280, 0xd1be9164767d007e),
    (1284, 0x4e4406ce1bf717a9),
    (1284, 0x5e3cba0b3a1e3135),
    (1288, 0x052e204c980a4230),
    (1288, 0x883db394f80d9791),
    (1292, 0xafb31cbb17188b96),
    (1296, 0x5db7385cbb80e1cc),
    (1296, 0x7af58647de52e99a),
    (1296, 0xbee4089e8db26003),
    (1304, 0x7e2213d01e46f96d),
    (1304, 0xe3d686abaf125f7c),
    (1312, 0xd9eb77aa645feec8),
    (1328, 0x4d18fbcc8aeb1468),
    (1348, 0x425c6f8b2697ca29),
    (1348, 0x50e12576e0b25b96),
    (1352, 0x29b0be631a937607),
    (1360, 0xe5604788f5b99a9e),
    (1512, 0x13faa09b7b83e785),
];

pub fn replacement(vertex: &[u8], pixel: &[u8]) -> Option<(&'static [u8], &'static [u8])> {
    if !FULLSCREEN.contains(&(vertex.len(), fingerprint(vertex).fnv1a64)) {
        return None;
    }
    let pixel = match (pixel.len(), fingerprint(pixel).fnv1a64) {
        (2392, 0x789375cbef747223) => PS_DEPTH_BLUR,
        _ => return None,
    };
    Some((VS, pixel))
}

pub fn is_program_pair(vertex: &[u8], pixel: &[u8]) -> bool {
    vertex == VS && pixel == PS_DEPTH_BLUR
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_are_native_dxil_and_unknown_pairs_are_kept() {
        for shader in [VS, PS_DEPTH_BLUR] {
            assert!(shader.starts_with(b"DXBC"));
            assert!(!shader.windows(4).any(|part| part == b"XDAT"));
        }
        assert!(replacement(&[0; 1120], &[0; 2392]).is_none());
        assert!(is_program_pair(VS, PS_DEPTH_BLUR));
    }
}
