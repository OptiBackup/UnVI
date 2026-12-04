//! Typed views of every descriptor-table slot, for hand-written shaders.
//!
//! On the console a shader reads descriptors by position in the table the
//! root hands it, whatever ranges the root declared; RAGE binds many passes
//! with a generic one-range root. Windows matches by register, so each title
//! table also gets overlapping SRV, CBV and UAV ranges over its first slots,
//! (the first `SLOTS`), one register space per type and root parameter. A native shader reads
//! table slot `n` of parameter `p` as `t{n}`/`b{n}`/`u{n}` in space
//! `SRV_SPACE + p`/`CBV_SPACE + p`/`UAV_SPACE + p`.
//!
//! Console shaders also build their samplers inline from constant words. Every
//! such sampler of the native programs (`unvi_shaders::generated::inline_samplers()`;
//! `s0` linear and `s1` point, clamp, are RAGE's common two) is added as static
//! sampler `s{n}` in `SAMPLER_SPACE`.
//!
//! Root constants and root views are renumbered too: no console shader runs
//! on Windows, so the registers only need to agree with the native shaders.

/// Slots exposed per table.
pub(crate) const SLOTS: u32 = 256;
pub(crate) const SRV_SPACE: u32 = 100;
pub(crate) const CBV_SPACE: u32 = 200;
pub(crate) const UAV_SPACE: u32 = 300;
pub(crate) const SAMPLER_SPACE: u32 = 400;
/// By root parameter type (1 constants, 2 CBV, 3 SRV, 4 UAV): parameter `p` is
/// register 0 of space `ROOT_SPACES[type] + p`.
const ROOT_SPACES: [u32; 5] = [0, 900, 600, 700, 800];

const PARAM_BYTES: usize = 32;
const RANGE_BYTES: usize = 24;
const TABLE: u32 = 0;
const SAMPLER: u32 = 3;
/// `DESCRIPTORS_VOLATILE`: a slot of another type is never read by the pass.
const VOLATILE: u32 = 1;

/// `D3D12_STATIC_SAMPLER_DESC` (1.1) and `D3D12_STATIC_SAMPLER_DESC1` (1.2, adds flags).
const SAMPLER_BYTES: [usize; 2] = [52, 56];

/// Storage the extended description points at until it is serialized.
pub(crate) struct SlotRoot {
    _params: Vec<[u8; PARAM_BYTES]>,
    _ranges: Vec<Vec<[u8; RANGE_BYTES]>>,
    _samplers: Vec<u8>,
}

/// `D3D12_STATIC_SAMPLER_DESC` fields of a console inline sampler. The four
/// words are the GFX10 `SQ_IMG_SAMP_WORD0..3` registers as AMD publishes them
/// (Mesa `src/amd/common/sid.h`).
fn static_sampler(words: [u32; 4], compare: bool, register: u32) -> [u32; 13] {
    let field = |word: usize, shift: u32, width: u32| words[word] >> shift & ((1 << width) - 1);
    let clamp_x = field(0, 0, 3);
    let clamp_y = field(0, 3, 3);
    let clamp_z = field(0, 6, 3);
    let max_aniso_ratio = field(0, 9, 3);
    let depth_compare_func = field(0, 12, 3);
    let filter_mode = field(0, 29, 2);
    let min_lod = field(1, 0, 12);
    let max_lod = field(1, 12, 12);
    let lod_bias = field(2, 0, 14);
    let mag_filter = field(2, 20, 2);
    let min_filter = field(2, 22, 2);
    let mip_filter = field(2, 26, 2);
    let border_color_type = field(3, 30, 2);

    // SQ_TEX_* clamp -> D3D12_TEXTURE_ADDRESS_MODE; half-border modes take the nearest.
    let address_mode = |clamp: u32| [1, 2, 3, 5, 3, 5, 4, 5][clamp as usize];
    // Programs that compare get their own entry, so they always use the
    // comparison reduction; otherwise the filter mode picks min/max/standard.
    let reduction = match filter_mode {
        _ if compare => 1,
        1 => 2,
        2 => 3,
        _ => 0,
    };
    let anisotropic = mag_filter >= 2 || min_filter >= 2;
    let filter = if anisotropic {
        0x55 | reduction << 7
    } else {
        (min_filter & 1) << 4 | (mag_filter & 1) << 2 | u32::from(mip_filter == 2) | reduction << 7
    };
    // LODs are unsigned 4.8 fixed point; the bias is signed 6.8.
    let fixed = |value: u32| value as f32 / 256.0;
    // Without a mip filter only the base level is sampled.
    let (min_lod, max_lod) = if mip_filter == 0 {
        (0.0, 0.0)
    } else {
        (fixed(min_lod), fixed(max_lod))
    };
    let lod_bias = ((lod_bias << 18) as i32 >> 18) as f32 / 256.0;
    [
        filter,
        address_mode(clamp_x),
        address_mode(clamp_y),
        address_mode(clamp_z),
        lod_bias.to_bits(),
        1 << max_aniso_ratio.min(4),
        depth_compare_func + 1,
        // shortcut: a custom border colour (type 3) becomes transparent black.
        border_color_type % 3,
        min_lod.to_bits(),
        max_lod.to_bits(),
        register,
        SAMPLER_SPACE,
        0,
    ]
}

/// Every inline sampler of the native programs, as static samplers `s0`.. in `SAMPLER_SPACE`.
fn inline_samplers(size: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let compares = unvi_shaders::generated::inline_sampler_compares();
    for (register, words) in unvi_shaders::generated::inline_samplers()
        .iter()
        .enumerate()
    {
        let mut sampler = vec![0u8; size];
        let compare = compares.get(register).copied().unwrap_or(false);
        for (index, value) in static_sampler(*words, compare, register as u32)
            .into_iter()
            .enumerate()
        {
            sampler[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        out.extend(sampler);
    }
    out
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

// The verified native clear VS reads t0, space3 from this exact one-SRV root.
fn clear_root_contract(desc: &[u8; 0x30], params: &[[u8; PARAM_BYTES]]) -> bool {
    word(desc, 0) == 2
        && word(desc, 8) == 1
        && word(desc, 24) == 0
        && word(desc, 40) == 0
        && params.len() == 1
        && [0, 8, 12, 16, 24].map(|at| word(&params[0], at)) == [3, 0, 3, 0, 0]
}

fn range(kind: u32, space: u32) -> [u8; RANGE_BYTES] {
    let mut range = [0; RANGE_BYTES];
    for (at, value) in [
        (0, kind),
        (4, SLOTS),
        (8, 0),
        (12, space),
        (16, VOLATILE),
        (20, 0),
    ] {
        range[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    range
}

/// The ranges of one table followed by its typed slot views.
fn extended(index: u32, ranges: &[[u8; RANGE_BYTES]]) -> Vec<[u8; RANGE_BYTES]> {
    let mut out = ranges.to_vec();
    if ranges.iter().all(|r| word(r, 0) != SAMPLER) {
        out.extend(
            [(0, SRV_SPACE), (2, CBV_SPACE), (1, UAV_SPACE)]
                .map(|(kind, space)| range(kind, space + index)),
        );
    }
    out
}

/// Points a 1.1/1.2 versioned root description at extended copies of its tables.
///
/// # Safety
/// `desc` is the title's versioned description, whose parameter and range
/// arrays are readable for the counts it states.
pub(crate) unsafe fn extend(desc: &mut [u8; 0x30]) -> Option<SlotRoot> {
    if !matches!(word(desc, 0), 2 | 3) {
        return None;
    }
    let count = word(desc, 8) as usize;
    let address = usize::from_le_bytes(desc[16..24].try_into().unwrap());
    if count == 0 || address == 0 {
        return None;
    }
    // SAFETY: the caller guarantees `count` readable parameters.
    let mut params =
        unsafe { std::slice::from_raw_parts(address as *const [u8; PARAM_BYTES], count) }.to_vec();
    if clear_root_contract(desc, &params) {
        return None;
    }
    let mut ranges = Vec::with_capacity(count);
    for (index, param) in params.iter_mut().enumerate() {
        if word(param, 0) != TABLE {
            // Root constants and root views get a register space of their own.
            if let Some(space) = ROOT_SPACES.get(word(param, 0) as usize) {
                param[8..12].copy_from_slice(&0u32.to_le_bytes());
                param[12..16].copy_from_slice(&(space + index as u32).to_le_bytes());
            }
            ranges.push(Vec::new());
            continue;
        }
        let first = usize::from_le_bytes(param[16..24].try_into().unwrap());
        let original = match word(param, 8) as usize {
            0 => &[][..],
            // SAFETY: the caller guarantees the table's ranges are readable.
            n => unsafe { std::slice::from_raw_parts(first as *const [u8; RANGE_BYTES], n) },
        };
        let table = extended(index as u32, original);
        param[8..12].copy_from_slice(&(table.len() as u32).to_le_bytes());
        param[16..24].copy_from_slice(&(table.as_ptr() as usize).to_le_bytes());
        ranges.push(table);
    }
    desc[16..24].copy_from_slice(&(params.as_ptr() as usize).to_le_bytes());
    let size = SAMPLER_BYTES[(word(desc, 0) == 3) as usize];
    let existing = word(desc, 24) as usize;
    let first = usize::from_le_bytes(desc[32..40].try_into().unwrap());
    let mut samplers = match (existing, first) {
        (0, _) | (_, 0) => Vec::new(),
        // SAFETY: the caller guarantees the stated static samplers are readable.
        _ => unsafe { std::slice::from_raw_parts(first as *const u8, existing * size) }.to_vec(),
    };
    samplers.extend(inline_samplers(size));
    desc[24..28].copy_from_slice(&((samplers.len() / size) as u32).to_le_bytes());
    desc[32..40].copy_from_slice(&(samplers.as_ptr() as usize).to_le_bytes());
    Some(SlotRoot {
        _params: params,
        _ranges: ranges,
        _samplers: samplers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_root_keeps_its_original_shader_register() {
        let mut param = [0u8; PARAM_BYTES];
        param[0..4].copy_from_slice(&3u32.to_le_bytes());
        param[12..16].copy_from_slice(&3u32.to_le_bytes());
        let mut desc = [0u8; 0x30];
        desc[0..4].copy_from_slice(&2u32.to_le_bytes());
        desc[8..12].copy_from_slice(&1u32.to_le_bytes());
        desc[16..24].copy_from_slice(&(&param as *const _ as usize).to_le_bytes());
        let original = desc;
        assert!(unsafe { extend(&mut desc) }.is_none());
        assert_eq!(desc, original);
        param[12..16].copy_from_slice(&4u32.to_le_bytes());
        assert!(!clear_root_contract(&desc, &[param]));
    }

    #[test]
    fn tables_gain_typed_slot_views_and_sampler_tables_do_not() {
        let cbv = range(2, 1);
        let table = extended(0, &[cbv]);
        assert_eq!(table.len(), 4);
        assert_eq!((word(&table[1], 0), word(&table[1], 12)), (0, SRV_SPACE));
        assert_eq!((word(&table[3], 0), word(&table[3], 4)), (1, SLOTS));
        assert_eq!(extended(2, &[range(SAMPLER, 0)]).len(), 1);

        let mut param = [0u8; PARAM_BYTES];
        param[8..12].copy_from_slice(&1u32.to_le_bytes());
        param[16..24].copy_from_slice(&(&cbv as *const _ as usize).to_le_bytes());
        let mut desc = [0u8; 0x30];
        desc[0..4].copy_from_slice(&2u32.to_le_bytes());
        desc[8..12].copy_from_slice(&1u32.to_le_bytes());
        desc[16..24].copy_from_slice(&(&param as *const _ as usize).to_le_bytes());
        let root = unsafe { extend(&mut desc) }.unwrap();
        assert_eq!(word(&root._params[0], 8), 4);
        assert_ne!(&desc[16..24], &(&param as *const _ as usize).to_le_bytes());
        let count = unvi_shaders::generated::inline_samplers().len();
        assert_eq!(word(&desc, 24) as usize, count);
        // The sampler table comes from the generated shaders folder, absent in plain builds.
        if count >= 2 {
            assert_eq!(word(&root._samplers[52..], 40), 1);
            assert_eq!(word(&root._samplers, 44), SAMPLER_SPACE);
        }
        // RAGE's linear sampler: min/mag linear, point mips, clamp, LOD 0..12.
        let linear = static_sampler([0x92, 0x00c0_0000, 0x1450_0000, 0], false, 0);
        assert_eq!(&linear[..4], &[0x14, 3, 3, 3]);
        assert_eq!(f32::from_bits(linear[9]), 12.0);
        assert_eq!(
            static_sampler([0, 0x00c0_0000, 0x1400_0000, 0], false, 2)[..4],
            [0, 1, 1, 1]
        );
        // The same linear words as a comparison sampler: COMPARISON_MIN_MAG_LINEAR_MIP_POINT,
        // with the comparison function the words encode (less or equal is 4).
        let compare = static_sampler([0x92 | 3 << 12, 0x00c0_0000, 0x1450_0000, 0], true, 3);
        assert_eq!(compare[0], 0x94);
        assert_eq!(compare[6], 4);
    }
}
