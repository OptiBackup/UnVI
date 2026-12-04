//! Rectangle-list geometry stages for the observed vertex output signatures.

const COLOR: &[u8] = include_bytes!("native_rectangle_color.gs.dxil");
const UV: &[u8] = include_bytes!("native_rectangle_uv.gs.dxil");

/// The hand-written geometry programs for the inspected vertex programs, else the one
/// `unvi-shadergen` generated from the vertex program's output signature.
pub fn replacement(vertex: &[u8]) -> Option<&'static [u8]> {
    let named = |names: &[&str]| crate::generated::file_names(vertex).any(|f| names.contains(&f));
    if named(&["vs_ef8133df4c21a0b9.dxil", "vs_0806532a7137c52f.dxil"]) {
        Some(COLOR)
    } else if named(&["vs_1461cd5f39e39a28.dxil"]) {
        Some(UV)
    } else {
        crate::generated::rectangle_geometry(vertex)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn generated(file: &str) -> Vec<u8> {
        let dir = std::env::var_os("UNVI_SHADERS_DIR").expect("UNVI_SHADERS_DIR");
        std::fs::read(std::path::Path::new(&dir).join(file)).unwrap()
    }

    #[test]
    #[ignore = "needs a generated shaders folder in UNVI_SHADERS_DIR"]
    fn only_inspected_vertex_outputs_select_geometry() {
        assert_eq!(
            replacement(&generated("vs_ef8133df4c21a0b9.dxil")),
            Some(COLOR)
        );
        assert_eq!(
            replacement(&generated("vs_1461cd5f39e39a28.dxil")),
            Some(UV)
        );
        assert!(replacement(crate::native_clear::programs().0).is_none());
        assert!(replacement(&[]).is_none());
    }
}
