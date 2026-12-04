//! Xbox-only DXGI formats and their native Windows equivalents.
//!
//! Xbox adds a 16-bit depth with 8-bit stencil family (118-120). Windows has
//! no D16S8; the native depth-stencil family with an 8-bit stencil is D24S8,
//! which keeps the stencil semantics and widens depth precision.

const D16_UNORM_S8_UINT: u32 = 118;
const R16_UNORM_X8_TYPELESS: u32 = 119;
const X16_TYPELESS_G8_UINT: u32 = 120;
const R24G8_TYPELESS: u32 = 44;
const D24_UNORM_S8_UINT: u32 = 45;
const R24_UNORM_X8_TYPELESS: u32 = 46;
const X24_TYPELESS_G8_UINT: u32 = 47;
/// `D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL`.
const ALLOW_DEPTH_STENCIL: u32 = 2;
/// `D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS`; Windows forbids it with depth-stencil.
const ALLOW_UNORDERED_ACCESS: u32 = 4;

fn depth_stencil_family(format: u32) -> bool {
    matches!(
        format,
        D16_UNORM_S8_UINT | R16_UNORM_X8_TYPELESS | X16_TYPELESS_G8_UINT
    )
}

/// Resource format: typeless, so depth, depth-read and stencil-read views share it.
pub(super) fn resource_format(format: u32) -> u32 {
    if depth_stencil_family(format) {
        R24G8_TYPELESS
    } else {
        format
    }
}

/// Resource flags Windows accepts: Xbox depth surfaces may also allow UAVs, Windows
/// depth-stencil resources may not.
pub(super) fn resource_flags(flags: u32) -> u32 {
    if flags & ALLOW_DEPTH_STENCIL != 0 {
        // shortcut: a UAV view of such a surface needs a separate scalar companion, as the R32G8X24 pair has; add one per format when its UAV view is created.
        flags & !ALLOW_UNORDERED_ACCESS
    } else {
        flags
    }
}

/// View, optimized-clear and pipeline target format.
pub fn view_format(format: u32) -> u32 {
    match format {
        D16_UNORM_S8_UINT => D24_UNORM_S8_UINT,
        R16_UNORM_X8_TYPELESS => R24_UNORM_X8_TYPELESS,
        X16_TYPELESS_G8_UINT => X24_TYPELESS_G8_UINT,
        other => other,
    }
}

/// Formats with more than one plane (depth+stencil, video); every other resource has plane 0 only.
fn planar(format: u32) -> bool {
    matches!(
        format,
        19 | 20 | 21 | 22 | 44 | 45 | 46 | 47 | 103..=106 | 108 | 110
    )
}

/// `D3D12_UNORDERED_ACCESS_VIEW_DESC` for a resource of `resource_format`: Xbox addresses
/// the stencil of a surface as plane 1 even on single-plane resources.
pub(super) fn native_uav_desc(desc: [u32; 10], resource_format: u32) -> [u32; 10] {
    const TEXTURE2D: u32 = 4;
    const TEXTURE2D_ARRAY: u32 = 5;
    let plane = match desc[1] {
        TEXTURE2D => 3,
        TEXTURE2D_ARRAY => 5,
        _ => return desc,
    };
    let mut native = desc;
    if !planar(resource_format) {
        native[plane] = 0;
    }
    native
}

/// Copy of a view or clear descriptor whose first field is its DXGI format,
/// with the format translated; `None` when the descriptor needs no change.
///
/// # Safety
/// `desc` is null or points to at least `N` readable bytes.
pub(super) unsafe fn translated<const N: usize>(desc: *const u8) -> Option<[u8; N]> {
    if desc.is_null() {
        return None;
    }
    let mut bytes = unsafe { desc.cast::<[u8; N]>().read_unaligned() };
    let format = u32::from_le_bytes(bytes[..4].try_into().unwrap());
    let native = view_format(format);
    (native != format).then(|| {
        bytes[..4].copy_from_slice(&native.to_le_bytes());
        bytes
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_plane_uav_uses_plane_zero() {
        let texture2d = [61, 4, 0, 1, 0, 0, 0, 0, 0, 0];
        assert_eq!(native_uav_desc(texture2d, 61)[3], 0);
        assert_eq!(native_uav_desc(texture2d, 44)[3], 1);
        let array = [61, 5, 0, 0, 2, 1, 0, 0, 0, 0];
        assert_eq!(native_uav_desc(array, 61)[5], 0);
        let buffer = [61, 1, 0, 1, 0, 0, 0, 0, 0, 0];
        assert_eq!(native_uav_desc(buffer, 61), buffer);
    }

    #[test]
    fn d16s8_family_maps_to_d24s8() {
        assert_eq!(resource_format(118), 44);
        assert_eq!(resource_flags(6), 2);
        assert_eq!(resource_flags(5), 5);
        assert_eq!(
            [view_format(118), view_format(119), view_format(120)],
            [45, 46, 47]
        );
        assert_eq!(view_format(28), 28);
        let clear = [
            118u32.to_le_bytes(),
            1f32.to_bits().to_le_bytes(),
            [0; 4],
            [0; 4],
            [0; 4],
        ]
        .concat();
        let native = unsafe { translated::<20>(clear.as_ptr()) }.unwrap();
        assert_eq!(&native[..4], &45u32.to_le_bytes());
        assert_eq!(&native[4..], &clear[4..]);
        let rgba = [28u32.to_le_bytes(); 5].concat();
        assert!(unsafe { translated::<20>(rgba.as_ptr()) }.is_none());
    }
}
