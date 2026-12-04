//! Samplers from the console's sampler description.

use std::ffi::c_void;

use super::xbox_abi::DEVICE_VTABLE;

/// Windows `CreateSampler`.
const SLOT_CREATE_SAMPLER: usize = 22;
/// Xbox `CreateSamplerX(desc, dest)`.
pub(super) const SLOT_CREATE_SAMPLER_X: usize = 61;

const ADDRESS_CLAMP: u32 = 3;
const COMPARISON_NEVER: u32 = 1;
const COMPARISON_LESS: u32 = 2;
const COMPARISON_GREATER_EQUAL: u32 = 7;
const FILTER_ANISOTROPIC: u32 = 0x55;
const FLOAT32_MAX: f32 = 3.402_823_5e38;
const MIP_LOD_BIAS_MIN: f32 = -16.0;
const MIP_LOD_BIAS_MAX: f32 = 15.99;

/// Windows `D3D12_SAMPLER_DESC`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
struct SamplerDesc {
    filter: u32,
    address: [u32; 3],
    mip_lod_bias: f32,
    max_anisotropy: u32,
    comparison: u32,
    border: [f32; 4],
    min_lod: f32,
    max_lod: f32,
}

type CreateSampler = unsafe extern "system" fn(*mut c_void, *const SamplerDesc, u64);

fn address_mode(mode: u32) -> u32 {
    if (1..=5).contains(&mode) {
        mode
    } else {
        ADDRESS_CLAMP
    }
}

fn finite_lod(value: f32, fallback: f32) -> f32 {
    if value.is_nan() {
        fallback
    } else {
        value.clamp(-FLOAT32_MAX, FLOAT32_MAX)
    }
}

/// The Windows form of the console's 27-word sampler description: flags,
/// magnification, minification, mip and depth filters, filter mode, three
/// address modes, minimum and maximum LOD, LOD bias, secondary bias,
/// anisotropy, its bias and threshold, comparison, border color, then
/// tuning words with no Windows counterpart.
fn windows_desc(words: &[u32; 27]) -> SamplerDesc {
    let float = |index: usize| f32::from_bits(words[index]);
    let (mag, min, mip, mode, compare) = (words[1], words[2], words[3], words[5], words[16]);
    // Filters: point 0, bilinear 1, anisotropic point 2, anisotropic bilinear 3.
    let linear = |filter: u32| u32::from(filter == 1 || filter == 3);
    let anisotropic = mag >= 2 || min >= 2;
    let compares = (COMPARISON_LESS..=COMPARISON_GREATER_EQUAL).contains(&compare);
    let reduction = match mode {
        1 => 2,
        2 => 3,
        _ => u32::from(compares),
    };
    let filter = if anisotropic {
        FILTER_ANISOTROPIC
    } else {
        linear(min) << 4 | linear(mag) << 2 | u32::from(mip == 2)
    };
    let min_lod = finite_lod(float(9), 0.0);
    // Without a mip filter the console clamps sampling to the minimum LOD.
    let max_lod = if mip == 0 {
        min_lod
    } else {
        finite_lod(float(10), min_lod).max(min_lod)
    };
    let bias = float(11);
    SamplerDesc {
        filter: reduction << 7 | filter,
        address: [words[6], words[7], words[8]].map(address_mode),
        mip_lod_bias: if bias.is_nan() {
            0.0
        } else {
            bias.clamp(MIP_LOD_BIAS_MIN, MIP_LOD_BIAS_MAX)
        },
        max_anisotropy: if anisotropic {
            words[13].clamp(1, 16)
        } else {
            1
        },
        comparison: if reduction == 1 {
            compare
        } else {
            COMPARISON_NEVER
        },
        border: [float(17), float(18), float(19), float(20)],
        min_lod,
        max_lod,
    }
}

/// Xbox `CreateSamplerX`, created natively from its Windows form.
pub(super) unsafe extern "system" fn create_sampler_x(
    this: *mut c_void,
    desc: *const [u32; 27],
    dest: u64,
) {
    if desc.is_null() {
        return;
    }
    // SAFETY: the title passes the 27-word sampler description.
    let desc = windows_desc(unsafe { &*desc });
    // SAFETY: slot 22 of the native device is CreateSampler.
    let create: CreateSampler =
        unsafe { std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_CREATE_SAMPLER)) };
    // SAFETY: `dest` comes from a native sampler heap start.
    unsafe { create(this, &desc, dest) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_descriptions_decode() {
        let mut words = [0u32; 27];
        words[1] = 1;
        words[3] = 2;
        words[6..9].copy_from_slice(&[3, 0, 6]);
        words[10] = 1000.0f32.to_bits();
        let desc = windows_desc(&words);
        assert_eq!(desc.filter, 0x5);
        assert_eq!(desc.address, [ADDRESS_CLAMP; 3]);
        assert_eq!(desc.max_lod, 1000.0);
        words[16] = 4;
        assert_eq!(windows_desc(&words).filter, 0x85);
        assert_eq!(windows_desc(&words).comparison, 4);
        words[3] = 0;
        words[9] = 3.0f32.to_bits();
        assert_eq!(windows_desc(&words).max_lod, 3.0);
        assert_eq!(std::mem::size_of::<SamplerDesc>(), 52);
    }
}
