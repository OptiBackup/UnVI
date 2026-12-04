//! One console vertex or pixel program, rewritten as HLSL source.
//!
//! The registers of one lane become local arrays (`s`, `v`), indexed by
//! constants only so DXC keeps them in registers; every instruction becomes
//! the statement computing the same bits. Resources are declared through the
//! table-slot views and static samplers UnVI adds to each title root (see
//! `unvi-graphics` `root_slots`): table parameter `p`, slot `n` is `t{n}` in
//! space `100 + p`, `b{n}` in `200 + p`, `u{n}` in `300 + p`; RAGE's inline
//! samplers are `s0` (linear) and `s1` (point) in space 400.
//!
//! Only straight-line programs are handled; anything else is refused with
//! the reason, so it can be written by hand.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use victory_shader::gfx10::{self, Fields, Instruction, Operand, Valu};
use victory_shader::native::StageIo;
use victory_shader::{HwStage, NativeProgram, ResourceType, RootType};

use crate::signature::Element;

/// What a scalar register holds besides its bits.
#[derive(Clone, PartialEq)]
enum Symbol {
    /// The address of root parameter `param`'s table.
    Table(u8),
    SamplerHeap,
    /// The address of root descriptor parameter `param`.
    RootDescriptor(u8),
    /// The CBV/SRV/UAV heap (SM 6.6 dynamic resources).
    ResourceHeap,
    /// A descriptor of that heap: its index expression.
    HeapDescriptor(String),
    /// Descriptor of table slot `slot` of parameter `param`.
    Descriptor {
        param: u8,
        slot: u32,
        kind: ResourceType,
        stride: u32,
    },
    /// A sampler-heap descriptor at this byte offset expression.
    HeapSampler(String),
}

/// A table slot's register as the title root declares it: (`t`/`b`/`u`, register, space).
pub type Binding = (char, u32, u32);

struct Emitter<'a> {
    program: &'a NativeProgram,
    /// Inline sampler words of every generated program, and whether it compares; index n
    /// is `s{n}` in space 400.
    samplers: &'a mut Vec<([u32; 4], bool)>,
    /// Registers of root parameter 0's table slots, where every observed root agrees.
    slots: &'a [Option<Binding>],
    inputs: &'a [Element],
    outputs: &'a [Element],
    body: String,
    declarations: BTreeSet<String>,
    symbols: BTreeMap<u8, Symbol>,
    /// Scalars whose value is a known constant.
    constants: BTreeMap<u8, u32>,
    uses_heap: bool,
    /// Locals already declared for heap descriptors, by index expression.
    heap_locals: BTreeMap<String, String>,
    /// Their declarations, at function scope ahead of the blocks.
    prologue: String,
    /// The program branches on a lane's mask; a barrier there could deadlock the group.
    lane_branches: bool,
    /// VGPRs `v_writelane_b32` stores scalars into, one lane each: the console spills
    /// scalars that way. Each (register, lane) is a variable of its own.
    lane_stores: BTreeSet<u8>,
    /// Those variables already declared.
    lane_slots: BTreeSet<(u8, u32)>,
}

type Result<T> = std::result::Result<T, String>;

fn unsupported<T>(what: impl std::fmt::Display) -> Result<T> {
    Err(what.to_string())
}

/// SDWA select 0-3 is a byte, 4-5 a word, zero- or sign-extended; 6 the dword.
fn sdwa_select(bits: String, select: u8, signed: bool) -> Result<String> {
    let (shift, width) = match select {
        0..=3 => (8 * u32::from(select), 8),
        4 | 5 => (16 * u32::from(select - 4), 16),
        6 => return Ok(bits),
        other => return unsupported(format!("SDWA source select {other}")),
    };
    Ok(if signed {
        format!(
            "asuint(asint({bits} << {}u) >> {}u)",
            32 - shift - width,
            32 - width
        )
    } else {
        format!("(({bits} >> {shift}u) & {:#x}u)", (1u32 << width) - 1)
    })
}

fn float_literal(code: u8) -> Option<f32> {
    Some(match code {
        240 => 0.5,
        241 => -0.5,
        242 => 1.0,
        243 => -1.0,
        244 => 2.0,
        245 => -2.0,
        246 => 4.0,
        247 => -4.0,
        248 => 0.159_154_94,
        _ => return None,
    })
}

impl Emitter<'_> {
    fn line(&mut self, text: impl AsRef<str>) {
        self.body.push_str("    ");
        self.body.push_str(text.as_ref());
        self.body.push('\n');
    }

    /// The 32 bits of a source operand, as a `uint` expression.
    fn bits(&self, operand: &Operand) -> Result<String> {
        Ok(match *operand {
            Operand::Scalar { code, .. } if code < 106 => format!("s[{code}]"),
            Operand::Scalar { code: 106, .. } => "vcc".into(),
            Operand::Scalar { code: 124, .. } => "0u".into(),
            Operand::Scalar { code: 125, .. } => "0u".into(),
            // One lane's view of the execution mask.
            Operand::Scalar { code: 126, .. } => "(exec ? 1u : 0u)".into(),
            Operand::Scalar { code: 127, .. } => "0u".into(),
            Operand::Vector { reg, dwords }
                if (reg..reg.saturating_add(dwords)).any(|r| self.lane_stores.contains(&r)) =>
            {
                // Its value differs per lane; one lane's view cannot read it.
                return unsupported("a lane-written register read by the whole wave");
            }
            Operand::Vector { reg, .. } => format!("v[{reg}]"),
            Operand::Const(code @ 128..=192) => format!("{}u", code - 128),
            Operand::Const(code @ 193..=208) => format!("{}u", (-(i32::from(code) - 192)) as u32),
            Operand::Const(code) => match float_literal(code) {
                Some(value) => format!("{:#x}u", value.to_bits()),
                None => return unsupported(format!("source operand {code}")),
            },
            Operand::Literal(value) => format!("{value:#x}u"),
            ref other => return unsupported(format!("operand {other:?}")),
        })
    }

    fn known(&self) -> Known {
        (self.symbols.clone(), self.constants.clone())
    }

    /// The variable holding lane `lane` of a lane-written VGPR, declared on first use.
    fn lane_slot(&mut self, reg: u8, lane: u32) -> String {
        let name = format!("lane{reg}_{lane}");
        if self.lane_slots.insert((reg, lane)) {
            writeln!(self.prologue, "    uint {name} = 0u;").unwrap();
        }
        name
    }

    fn constant(&self, operand: &Operand) -> Option<u32> {
        match *operand {
            Operand::Scalar { code, .. } if code < 106 => self.constants.get(&code).copied(),
            Operand::Const(code @ 128..=192) => Some(u32::from(code - 128)),
            Operand::Const(code @ 193..=208) => Some((-(i32::from(code) - 192)) as u32),
            Operand::Const(code) => float_literal(code).map(f32::to_bits),
            Operand::Literal(value) => Some(value),
            Operand::Scalar { code: 125, .. } => Some(0),
            _ => None,
        }
    }

    /// SDWA source select: a byte (0-3) or word (4-5) of the register, zero- or
    /// sign-extended to 32 bits; 6 is the whole dword.
    fn source(&self, valu: &Valu, index: usize) -> Result<String> {
        let bits = self.bits(&valu.src[index])?;
        let Some(sdwa) = valu.sdwa else {
            return Ok(bits);
        };
        let Some(&select) = sdwa.src_sel.get(index) else {
            return Ok(bits);
        };
        sdwa_select(bits, select, sdwa.sext >> index & 1 != 0)
    }

    fn float(&self, valu: &Valu, index: usize) -> Result<String> {
        let mut text = format!("asfloat({})", self.source(valu, index)?);
        if valu.abs >> index & 1 != 0 {
            text = format!("abs({text})");
        }
        if valu.neg >> index & 1 != 0 {
            text = format!("(-{text})");
        }
        Ok(text)
    }

    fn uint(&self, valu: &Valu, index: usize) -> Result<String> {
        if (valu.abs | valu.neg) >> index & 1 != 0 {
            return unsupported("modifier on an integer source");
        }
        self.source(valu, index)
    }

    fn destination(&self, operand: &Option<Operand>) -> Result<String> {
        match operand {
            Some(Operand::Vector { reg, .. }) => Ok(format!("v[{reg}]")),
            Some(Operand::Scalar { code, .. }) if *code < 106 => Ok(format!("s[{code}]")),
            Some(Operand::Scalar { code: 106, .. }) => Ok("vcc".into()),
            other => unsupported(format!("destination {other:?}")),
        }
    }

    fn forget(&mut self, operand: &Option<Operand>) {
        if let Some(Operand::Scalar { code, dwords }) = operand {
            for reg in *code..code + dwords {
                self.symbols.remove(&reg);
                self.constants.remove(&reg);
            }
        }
    }

    fn assign_float(&mut self, valu: &Valu, value: String) -> Result<()> {
        let mut value = value;
        match valu.omod {
            1 => value = format!("({value}) * 2.0"),
            2 => value = format!("({value}) * 4.0"),
            3 => value = format!("({value}) * 0.5"),
            _ => {}
        }
        if valu.clamp {
            value = format!("saturate({value})");
        }
        let dst = self.destination(&valu.dst)?;
        self.forget(&valu.dst);
        self.line(format!("{dst} = asuint({value});"));
        Ok(())
    }

    fn assign_uint(&mut self, valu: &Valu, value: String) -> Result<()> {
        if valu.clamp || valu.omod != 0 {
            return unsupported("output modifier on an integer result");
        }
        let dst = self.destination(&valu.dst)?;
        self.forget(&valu.dst);
        self.line(format!("{dst} = {value};"));
        Ok(())
    }

    /// `v_fma_mix_f32`: each source is f32, or with op_sel_hi its low (op_sel: high)
    /// f16 half, converted exactly; neg_hi is the absolute value, applied before neg.
    fn fma_mix(&mut self, valu: &Valu) -> Result<()> {
        if valu.abs != 0 {
            return unsupported("v_fma_mix_f32 with abs");
        }
        let mut sources = Vec::new();
        for i in 0..3 {
            let operand = valu.src.get(i).ok_or("v_fma_mix_f32 operand")?;
            let bits = self.bits(operand)?;
            let mut text = if valu.opsel_hi >> i & 1 != 0 {
                // An f16 source reads float inline constants in f16 form, which `bits` does not give.
                if matches!(*operand, Operand::Const(code) if float_literal(code).is_some()) {
                    return unsupported("v_fma_mix_f32 with an f16 inline constant");
                }
                let shift = if valu.opsel >> i & 1 != 0 {
                    " >> 16"
                } else {
                    ""
                };
                format!("f16tof32(({bits}){shift})")
            } else {
                format!("asfloat({bits})")
            };
            if valu.neg_hi >> i & 1 != 0 {
                text = format!("abs({text})");
            }
            if valu.neg >> i & 1 != 0 {
                text = format!("(-{text})");
            }
            sources.push(text);
        }
        self.assign_float(
            valu,
            format!("mad({}, {}, {})", sources[0], sources[1], sources[2]),
        )
    }

    fn valu(&mut self, name: &str, valu: &Valu) -> Result<()> {
        // Source selects are applied when operands are read; a partial destination is not.
        if let Some(sdwa) = valu.sdwa
            && sdwa.dst_sel != 6
            && valu.dst.is_some()
        {
            return unsupported(format!("{name} with SDWA {sdwa:?}"));
        }
        if let Some(dpp) = valu.dpp {
            return unsupported(format!("{name} with DPP {dpp:?}"));
        }
        if name == "v_fma_mix_f32" {
            return self.fma_mix(valu);
        }
        if valu.opsel != 0 {
            return unsupported(format!("{name} with op_sel {:#x}", valu.opsel));
        }
        let f = |i| self.float(valu, i);
        let u = |i| self.uint(valu, i);
        // Compares: one lane's bit of the mask.
        if let Some(rest) = name.strip_prefix("v_cmp_").or(name.strip_prefix("v_cmpx_")) {
            if rest == "class_f32" {
                let condition = format!("FloatClass({}, {})", u(0)?, u(1)?);
                if name.starts_with("v_cmpx") {
                    self.line(format!("exec = exec && ({condition});"));
                    return Ok(());
                }
                let dst = self.destination(&valu.dst)?;
                self.forget(&valu.dst);
                self.line(format!("{dst} = (exec && ({condition})) ? 1u : 0u;"));
                return Ok(());
            }
            let (op, ty) = rest.rsplit_once('_').ok_or("compare name")?;
            let (a, b) = match ty {
                "f32" => (f(0)?, f(1)?),
                "u32" => (u(0)?, u(1)?),
                "i32" => (format!("asint({})", u(0)?), format!("asint({})", u(1)?)),
                _ => return unsupported(name),
            };
            let condition = match op {
                "lt" => format!("{a} < {b}"),
                "le" => format!("{a} <= {b}"),
                "gt" => format!("{a} > {b}"),
                "ge" => format!("{a} >= {b}"),
                "eq" => format!("{a} == {b}"),
                // `lg` is ordered not-equal; `neq` unordered.
                "lg" => format!("({a} < {b} || {a} > {b})"),
                // Negated forms: true when unordered.
                "nlt" => format!("!({a} < {b})"),
                "nle" => format!("!({a} <= {b})"),
                "ngt" => format!("!({a} > {b})"),
                "nge" => format!("!({a} >= {b})"),
                "nlg" => format!("!({a} < {b} || {a} > {b})"),
                "ne" | "neq" => format!("!({a} == {b})"),
                "o" => format!("({a} == {a} && {b} == {b})"),
                "u" => format!("({a} != {a} || {b} != {b})"),
                _ => return unsupported(name),
            };
            if name.starts_with("v_cmpx") {
                self.line(format!("exec = exec && ({condition});"));
                return Ok(());
            }
            let dst = self.destination(&valu.dst)?;
            self.forget(&valu.dst);
            self.line(format!("{dst} = (exec && ({condition})) ? 1u : 0u;"));
            return Ok(());
        }
        match name {
            "v_mov_b32" => self.assign_uint(valu, u(0)?),
            "v_readfirstlane_b32" => self.assign_uint(valu, u(0)?),
            // A lane of a lane-written register is that lane's variable.
            "v_readlane_b32"
                if matches!(valu.src.first(), Some(Operand::Vector { reg, .. }) if self.lane_stores.contains(reg)) =>
            {
                let Some(Operand::Vector { reg, .. }) = valu.src.first().copied() else {
                    unreachable!()
                };
                let lane = valu.src.get(1).and_then(|l| self.constant(l)).ok_or("v_readlane_b32 of a varying lane")?;
                let slot = self.lane_slot(reg, lane % 64);
                self.assign_uint(valu, slot)
            }
            // One lane's view: reading a lane reads this one; no lanes rank below it.
            "v_readlane_b32" => self.assign_uint(valu, u(0)?),
            "v_writelane_b32" => {
                let Some(Operand::Vector { reg, .. }) = valu.dst else {
                    return unsupported("v_writelane_b32 destination");
                };
                let lane = valu.src.get(1).and_then(|l| self.constant(l)).ok_or("v_writelane_b32 of a varying lane")?;
                let value = self.bits(valu.src.first().ok_or("v_writelane_b32 value")?)?;
                let slot = self.lane_slot(reg, lane % 64);
                self.line(format!("{slot} = {value};"));
                Ok(())
            }
            "v_mbcnt_lo_u32_b32" | "v_mbcnt_hi_u32_b32" => self.assign_uint(valu, u(1)?),
            "v_add_f32" => self.assign_float(valu, format!("{} + {}", f(0)?, f(1)?)),
            "v_sub_f32" => self.assign_float(valu, format!("{} - {}", f(0)?, f(1)?)),
            "v_subrev_f32" => self.assign_float(valu, format!("{} - {}", f(1)?, f(0)?)),
            "v_mul_f32" => self.assign_float(valu, format!("{} * {}", f(0)?, f(1)?)),
            "v_mul_legacy_f32" => self.assign_float(valu, format!("LegacyMultiply({}, {})", f(0)?, f(1)?)),
            "v_max_f32" => self.assign_float(valu, format!("max({}, {})", f(0)?, f(1)?)),
            "v_min_f32" => self.assign_float(valu, format!("min({}, {})", f(0)?, f(1)?)),
            "v_fma_f32" | "v_mad_f32" => {
                self.assign_float(valu, format!("mad({}, {}, {})", f(0)?, f(1)?, f(2)?))
            }
            "v_fma_legacy_f32" | "v_mad_legacy_f32" => self.assign_float(
                valu,
                format!("LegacyMultiply({}, {}) + {}", f(0)?, f(1)?, f(2)?),
            ),
            "v_fmac_f32" | "v_mac_f32" => {
                let dst = self.destination(&valu.dst)?;
                self.assign_float(valu, format!("mad({}, {}, asfloat({dst}))", f(0)?, f(1)?))
            }
            "v_fmac_legacy_f32" | "v_mac_legacy_f32" => {
                let dst = self.destination(&valu.dst)?;
                self.assign_float(
                    valu,
                    format!("LegacyMultiply({}, {}) + asfloat({dst})", f(0)?, f(1)?),
                )
            }
            "v_fmaak_f32" | "v_madak_f32" => {
                self.assign_float(valu, format!("mad({}, {}, {})", f(0)?, f(1)?, f(2)?))
            }
            "v_fmamk_f32" | "v_madmk_f32" => {
                self.assign_float(valu, format!("mad({}, {}, {})", f(0)?, f(2)?, f(1)?))
            }
            "v_max3_f32" => {
                self.assign_float(valu, format!("max(max({}, {}), {})", f(0)?, f(1)?, f(2)?))
            }
            "v_min3_f32" => {
                self.assign_float(valu, format!("min(min({}, {}), {})", f(0)?, f(1)?, f(2)?))
            }
            "v_med3_f32" => self.assign_float(valu, format!("Median({}, {}, {})", f(0)?, f(1)?, f(2)?)),
            "v_rcp_f32" | "v_rcp_iflag_f32" => self.assign_float(valu, format!("rcp({})", f(0)?)),
            "v_rsq_f32" => self.assign_float(valu, format!("rsqrt({})", f(0)?)),
            "v_sqrt_f32" => self.assign_float(valu, format!("sqrt({})", f(0)?)),
            "v_fract_f32" => self.assign_float(valu, format!("frac({})", f(0)?)),
            "v_trunc_f32" => self.assign_float(valu, format!("trunc({})", f(0)?)),
            "v_floor_f32" => self.assign_float(valu, format!("floor({})", f(0)?)),
            "v_ceil_f32" => self.assign_float(valu, format!("ceil({})", f(0)?)),
            "v_rndne_f32" => self.assign_float(valu, format!("round({})", f(0)?)),
            "v_exp_f32" => self.assign_float(valu, format!("exp2({})", f(0)?)),
            "v_log_f32" => self.assign_float(valu, format!("log2({})", f(0)?)),
            // The hardware takes the angle in turns.
            "v_sin_f32" => self.assign_float(valu, format!("sin({} * 6.28318531)", f(0)?)),
            "v_cos_f32" => self.assign_float(valu, format!("cos({} * 6.28318531)", f(0)?)),
            "v_cvt_f32_u32" => self.assign_float(valu, format!("(float){}", u(0)?)),
            "v_cvt_f32_i32" => self.assign_float(valu, format!("(float)asint({})", u(0)?)),
            "v_cvt_u32_f32" => self.assign_uint(valu, format!("(uint)max({}, 0.0)", f(0)?)),
            "v_cvt_i32_f32" => self.assign_uint(valu, format!("asuint((int){})", f(0)?)),
            "v_cvt_f32_ubyte0" => self.assign_float(valu, format!("(float)({} & 0xffu)", u(0)?)),
            "v_cvt_f32_ubyte1" => self.assign_float(valu, format!("(float)(({} >> 8) & 0xffu)", u(0)?)),
            "v_cvt_f32_ubyte2" => self.assign_float(valu, format!("(float)(({} >> 16) & 0xffu)", u(0)?)),
            "v_cvt_f32_ubyte3" => self.assign_float(valu, format!("(float)({} >> 24)", u(0)?)),
            "v_cvt_f32_f16" => self.assign_float(valu, format!("f16tof32({})", u(0)?)),
            "v_cvt_f16_f32" => self.assign_uint(valu, format!("f32tof16({})", f(0)?)),
            "v_cvt_pkrtz_f16_f32" => {
                self.assign_uint(valu, format!("PackRtz({}, {})", f(0)?, f(1)?))
            }
            "v_add_nc_u32" | "v_add_u32" => self.assign_uint(valu, format!("{} + {}", u(0)?, u(1)?)),
            "v_sub_nc_u32" | "v_sub_u32" => self.assign_uint(valu, format!("{} - {}", u(0)?, u(1)?)),
            "v_subrev_nc_u32" | "v_subrev_u32" => {
                self.assign_uint(valu, format!("{} - {}", u(1)?, u(0)?))
            }
            "v_and_b32" => self.assign_uint(valu, format!("{} & {}", u(0)?, u(1)?)),
            "v_or_b32" => self.assign_uint(valu, format!("{} | {}", u(0)?, u(1)?)),
            "v_xor_b32" => self.assign_uint(valu, format!("{} ^ {}", u(0)?, u(1)?)),
            "v_ffbl_b32" => self.assign_uint(valu, format!("firstbitlow({})", u(0)?)),
            "v_add_co_u32" | "v_add_co_ci_u32" => {
                // Two steps so a carry out of either addition is seen; the carry is this lane's bit.
                let carry_in = if name == "v_add_co_ci_u32" { u(2)? } else { "0u".into() };
                let (a, b) = (u(0)?, u(1)?);
                let carry = self.destination(&valu.carry)?;
                let dst = self.destination(&valu.dst)?;
                if valu.clamp || valu.omod != 0 {
                    return unsupported("output modifier on an integer result");
                }
                self.line(format!(
                    "{{ uint t = {a} + {b}; uint r = t + ({carry_in} != 0u ? 1u : 0u);                      {carry} = (exec && (t < {a} || r < t)) ? 1u : 0u; {dst} = r; }}"
                ));
                self.forget(&valu.carry);
                self.forget(&valu.dst);
                Ok(())
            }
            "v_not_b32" => self.assign_uint(valu, format!("~{}", u(0)?)),
            "v_lshlrev_b32" => self.assign_uint(valu, format!("{} << ({} & 31u)", u(1)?, u(0)?)),
            "v_lshrrev_b32" => self.assign_uint(valu, format!("{} >> ({} & 31u)", u(1)?, u(0)?)),
            "v_ashrrev_i32" => {
                self.assign_uint(valu, format!("asuint(asint({}) >> ({} & 31u))", u(1)?, u(0)?))
            }
            "v_lshl_or_b32" => {
                self.assign_uint(valu, format!("({} << ({} & 31u)) | {}", u(0)?, u(1)?, u(2)?))
            }
            "v_lshl_add_u32" => {
                self.assign_uint(valu, format!("({} << ({} & 31u)) + {}", u(0)?, u(1)?, u(2)?))
            }
            "v_add_lshl_u32" => {
                self.assign_uint(valu, format!("({} + {}) << ({} & 31u)", u(0)?, u(1)?, u(2)?))
            }
            "v_and_or_b32" => self.assign_uint(valu, format!("({} & {}) | {}", u(0)?, u(1)?, u(2)?)),
            "v_or3_b32" => self.assign_uint(valu, format!("{} | {} | {}", u(0)?, u(1)?, u(2)?)),
            "v_xad_u32" => self.assign_uint(valu, format!("({} ^ {}) + {}", u(0)?, u(1)?, u(2)?)),
            "v_mul_u32_u24" => self.assign_uint(
                valu,
                format!("({} & 0xffffffu) * ({} & 0xffffffu)", u(0)?, u(1)?),
            ),
            "v_mad_u32_u24" => self.assign_uint(
                valu,
                format!("({} & 0xffffffu) * ({} & 0xffffffu) + {}", u(0)?, u(1)?, u(2)?),
            ),
            "v_mul_lo_u32" => self.assign_uint(valu, format!("{} * {}", u(0)?, u(1)?)),
            "v_mul_hi_u32" => self.assign_uint(valu, format!("MultiplyHigh({}, {})", u(0)?, u(1)?)),
            "v_add3_u32" => self.assign_uint(valu, format!("{} + {} + {}", u(0)?, u(1)?, u(2)?)),
            "v_med3_u32" => self.assign_uint(
                valu,
                format!("max(min({0}, {1}), min(max({0}, {1}), {2}))", u(0)?, u(1)?, u(2)?),
            ),
            "v_med3_i32" => self.assign_uint(
                valu,
                format!(
                    "asuint(max(min(asint({0}), asint({1})), min(max(asint({0}), asint({1})), asint({2}))))",
                    u(0)?,
                    u(1)?,
                    u(2)?
                ),
            ),
            "v_min_u32" => self.assign_uint(valu, format!("min({}, {})", u(0)?, u(1)?)),
            "v_max_u32" => self.assign_uint(valu, format!("max({}, {})", u(0)?, u(1)?)),
            "v_min_i32" => self.assign_uint(valu, format!("asuint(min(asint({}), asint({})))", u(0)?, u(1)?)),
            "v_max_i32" => self.assign_uint(valu, format!("asuint(max(asint({}), asint({})))", u(0)?, u(1)?)),
            "v_bfe_u32" => self.assign_uint(
                valu,
                format!("BitfieldExtract({}, {}, {})", u(0)?, u(1)?, u(2)?),
            ),
            "v_bfi_b32" => self.assign_uint(
                valu,
                format!("({0} & {1}) | (~{0} & {2})", u(0)?, u(1)?, u(2)?),
            ),
            "v_bfrev_b32" => self.assign_uint(valu, format!("reversebits({})", u(0)?)),
            // The mask (third source, VCC for the short form) selects the second source.
            "v_cndmask_b32" => {
                let mask = self.bits(valu.src.get(2).ok_or("v_cndmask without mask")?)?;
                if (valu.abs | valu.neg) != 0 {
                    self.assign_float(valu, format!("{mask} != 0u ? {} : {}", f(1)?, f(0)?))
                } else {
                    self.assign_uint(valu, format!("{mask} != 0u ? {} : {}", u(1)?, u(0)?))
                }
            }
            _ => unsupported(name),
        }
    }

    fn salu(
        &mut self,
        name: &str,
        dst: &Option<Operand>,
        src: &[Operand],
        imm: Option<u16>,
    ) -> Result<()> {
        let b = |i: usize| self.bits(&src[i]);
        // `op_saveexec`: the destination gets the old mask, the mask the operation.
        if let Some(op) = name
            .strip_suffix("_saveexec_b64")
            .or(name.strip_suffix("_saveexec_b32"))
        {
            let source = b(0)?;
            let mask = match op {
                "s_and" => format!("{source} & (exec ? 1u : 0u)"),
                "s_or" => format!("{source} | (exec ? 1u : 0u)"),
                "s_xor" => format!("{source} ^ (exec ? 1u : 0u)"),
                "s_andn2" => format!("{source} & (exec ? 0u : 1u)"),
                "s_orn2" => format!("{source} | (exec ? 0u : 1u)"),
                "s_andn1" => format!("~{source} & (exec ? 1u : 0u)"),
                _ => return unsupported(name),
            };
            let target = self.destination(dst)?;
            self.forget(dst);
            self.line(format!("{{ uint saved = exec ? 1u : 0u; exec = (({mask}) & 1u) != 0u; {target} = saved; scc = exec; }}"));
            return Ok(());
        }
        let sets_scc = matches!(
            name,
            "s_and_b32"
                | "s_and_b64"
                | "s_or_b32"
                | "s_or_b64"
                | "s_xor_b32"
                | "s_xor_b64"
                | "s_andn2_b32"
                | "s_andn2_b64"
                | "s_orn2_b32"
                | "s_orn2_b64"
                | "s_not_b32"
                | "s_not_b64"
                | "s_lshl_b32"
                | "s_lshr_b32"
                | "s_ashr_i32"
                | "s_bfe_u32"
        );
        let set = |me: &mut Self, value: String, constant: Option<u32>| -> Result<()> {
            if matches!(
                dst,
                Some(Operand::Scalar {
                    code: 124 | 125,
                    ..
                })
            ) {
                return Ok(());
            }
            if matches!(dst, Some(Operand::Scalar { code: 126, .. })) {
                // Lane masks hold this lane's bit in bit 0.
                me.line(format!("exec = (({value}) & 1u) != 0u;"));
                if sets_scc {
                    me.line("scc = exec;");
                }
                return Ok(());
            }
            let target = me.destination(dst)?;
            me.forget(dst);
            me.line(format!("{target} = {value};"));
            if sets_scc {
                me.line(format!("scc = {target} != 0u;"));
            }
            if let (Some(c), Some(Operand::Scalar { code, .. })) = (constant, dst) {
                me.constants.insert(*code, c);
            }
            Ok(())
        };
        match name {
            "s_mov_b32" => {
                // Copies of a descriptor or table carry its meaning.
                let symbol = match (dst, &src[0]) {
                    (
                        Some(Operand::Scalar { code: to, .. }),
                        Operand::Scalar { code: from, .. },
                    ) => self.symbols.get(from).cloned().map(|s| (*to, s)),
                    _ => None,
                };
                let constant = self.constant(&src[0]);
                let value = b(0)?;
                set(self, value, constant)?;
                if let Some((to, symbol)) = symbol {
                    self.symbols.insert(to, symbol);
                }
                Ok(())
            }
            "s_movk_i32" => {
                let value = imm.ok_or("s_movk without immediate")? as i16 as i32 as u32;
                set(self, format!("{value:#x}u"), Some(value))
            }
            "s_addk_i32" => {
                let value = imm.ok_or("s_addk without immediate")? as i16 as i32 as u32;
                let target = self.destination(dst)?;
                set(self, format!("{target} + {value:#x}u"), None)
            }
            "s_mulk_i32" => {
                let value = imm.ok_or("s_mulk without immediate")? as i16 as i32 as u32;
                let target = self.destination(dst)?;
                set(self, format!("{target} * {value:#x}u"), None)
            }
            "s_cmpk_eq_u32" | "s_cmpk_lg_u32" => {
                let value = u32::from(imm.ok_or("s_cmpk without immediate")?);
                let op = if name == "s_cmpk_eq_u32" { "==" } else { "!=" };
                let register = self.bits(dst.as_ref().ok_or("s_cmpk without register")?)?;
                self.line(format!("scc = {register} {op} {value:#x}u;"));
                Ok(())
            }
            // Population count of a mask: this lane contributes its own bit.
            "s_bcnt1_i32_b32" | "s_bcnt1_i32_b64" => {
                let source = b(0)?;
                let value = format!("countbits({source})");
                self.line(format!("scc = {value} != 0u;"));
                set(self, value, None)
            }
            "s_brev_b32" => {
                let constant = self.constant(&src[0]).map(u32::reverse_bits);
                set(self, format!("reversebits({})", b(0)?), constant)
            }
            "s_mov_b64" => {
                // A lane mask copy (the execution mask reads as this lane running).
                let value = b(0)?;
                set(self, value, None)
            }
            "s_and_b32" | "s_and_b64" => set(self, format!("{} & {}", b(0)?, b(1)?), None),
            "s_or_b32" | "s_or_b64" => set(self, format!("{} | {}", b(0)?, b(1)?), None),
            "s_xor_b32" | "s_xor_b64" => set(self, format!("{} ^ {}", b(0)?, b(1)?), None),
            "s_andn2_b32" | "s_andn2_b64" => set(self, format!("{} & ~{}", b(0)?, b(1)?), None),
            "s_orn2_b32" | "s_orn2_b64" => set(self, format!("{} | ~{}", b(0)?, b(1)?), None),
            "s_not_b32" => set(self, format!("~{}", b(0)?), None),
            "s_lshl_b32" => {
                let constant = self
                    .constant(&src[0])
                    .zip(self.constant(&src[1]))
                    .map(|(a, s)| a << (s & 31));
                set(self, format!("{} << ({} & 31u)", b(0)?, b(1)?), constant)
            }
            "s_lshr_b32" => set(self, format!("{} >> ({} & 31u)", b(0)?, b(1)?), None),
            "s_ashr_i32" => set(
                self,
                format!("asuint(asint({}) >> ({} & 31u))", b(0)?, b(1)?),
                None,
            ),
            "s_add_u32" => {
                let (x, y) = (b(0)?, b(1)?);
                let carry = format!("scc = {x} + {y} < {x};");
                self.line(carry);
                set(self, format!("{x} + {y}"), None)
            }
            "s_sub_u32" => {
                let (x, y) = (b(0)?, b(1)?);
                let borrow = format!("scc = {y} > {x};");
                self.line(borrow);
                set(self, format!("{x} - {y}"), None)
            }
            "s_add_i32" => set(self, format!("{} + {}", b(0)?, b(1)?), None),
            "s_sub_i32" => set(self, format!("{} - {}", b(0)?, b(1)?), None),
            "s_not_b64" => set(self, format!("~{}", b(0)?), None),
            "s_min_i32" => set(
                self,
                format!("asuint(min(asint({}), asint({})))", b(0)?, b(1)?),
                None,
            ),
            "s_max_i32" => set(
                self,
                format!("asuint(max(asint({}), asint({})))", b(0)?, b(1)?),
                None,
            ),
            "s_mul_i32" => set(self, format!("{} * {}", b(0)?, b(1)?), None),
            "s_mul_hi_u32" => set(self, format!("MultiplyHigh({}, {})", b(0)?, b(1)?), None),
            "s_min_u32" => set(self, format!("min({}, {})", b(0)?, b(1)?), None),
            "s_max_u32" => set(self, format!("max({}, {})", b(0)?, b(1)?), None),
            "s_bfe_u32" => set(
                self,
                format!(
                    "BitfieldExtract({0}, {1} & 31u, ({1} >> 16) & 127u)",
                    b(0)?,
                    b(1)?
                ),
                None,
            ),
            "s_cselect_b32" | "s_cselect_b64" => {
                set(self, format!("scc ? {} : {}", b(0)?, b(1)?), None)
            }
            _ if name.starts_with("s_cmp_") => {
                let rest = &name[6..];
                let (op, ty) = rest.rsplit_once('_').ok_or("compare name")?;
                let (a, c) = match ty {
                    "u32" => (b(0)?, b(1)?),
                    "i32" => (format!("asint({})", b(0)?), format!("asint({})", b(1)?)),
                    _ => return unsupported(name),
                };
                let op = match op {
                    "eq" => "==",
                    "lg" => "!=",
                    "lt" => "<",
                    "le" => "<=",
                    "gt" => ">",
                    "ge" => ">=",
                    _ => return unsupported(name),
                };
                self.line(format!("scc = {a} {op} {c};"));
                Ok(())
            }
            "s_wqm_b64" | "s_wqm_b32" => Ok(()),
            "s_ff1_i32_b32" | "s_ff1_i32_b64" => set(self, format!("firstbitlow({})", b(0)?), None),
            "s_lshl1_add_u32" | "s_lshl2_add_u32" | "s_lshl3_add_u32" | "s_lshl4_add_u32" => {
                let shift = &name[6..7];
                set(self, format!("({} << {shift}u) + {}", b(0)?, b(1)?), None)
            }
            "s_barrier" => {
                self.line("GroupMemoryBarrierWithGroupSync();");
                Ok(())
            }
            _ => unsupported(name),
        }
    }

    fn slot_symbol(&self, operand: &Operand) -> Result<Symbol> {
        match operand {
            Operand::Scalar { code, .. } => self
                .symbols
                .get(code)
                .cloned()
                .ok_or_else(|| format!("s{code} is not a known descriptor")),
            other => unsupported(format!("descriptor operand {other:?}")),
        }
    }

    fn smem(
        &mut self,
        name: &str,
        data: &Option<Operand>,
        base: &Operand,
        offset: i32,
        soffset: &Operand,
    ) -> Result<()> {
        let Some(Operand::Scalar { code: dst, dwords }) = *data else {
            return unsupported(format!("{name} destination"));
        };
        let offset_constant = self.constant(soffset).map(|s| s as i64 + i64::from(offset));
        let offset_expr = format!("({} + {}u)", self.bits(soffset)?, offset as u32);
        let base_symbol = self.slot_symbol(base);
        if name.starts_with("s_load_dword") {
            match base_symbol? {
                Symbol::Table(param) => {
                    let byte = offset_constant.ok_or("table read at a variable offset")?;
                    let (slot, within) = (byte / 32, byte % 32);
                    if within != 0 {
                        return unsupported(format!("table read at byte {byte:#x}"));
                    }
                    let used = self.program.used.iter().find(|u| {
                        u.root == RootType::Table
                            && u.slot == param
                            && u.table_offset_dwords as i64 == byte / 4
                    });
                    let kind = used.map_or(
                        if dwords == 8 {
                            ResourceType::Srv
                        } else {
                            ResourceType::Cbv
                        },
                        |u| u.kind,
                    );
                    let stride = used.map_or(0, |u| u.stride);
                    self.forget(data);
                    self.symbols.insert(
                        dst,
                        Symbol::Descriptor {
                            param,
                            slot: slot as u32,
                            kind,
                            stride,
                        },
                    );
                    Ok(())
                }
                Symbol::RootDescriptor(param) => {
                    let kind = self
                        .program
                        .used
                        .iter()
                        .find(|u| u.root == RootType::Descriptor && u.slot == param)
                        .map_or(ResourceType::Cbv, |u| u.kind);
                    if kind != ResourceType::Cbv {
                        return unsupported(format!("root {kind:?} read as constants"));
                    }
                    self.declarations.insert(format!(
                        "cbuffer Root{param} : register(b0, space{}) {{ uint4 root{param}[4096]; }};",
                        600 + u32::from(param)
                    ));
                    for i in 0..u32::from(dwords) {
                        let at = match offset_constant {
                            Some(c) => format!("{}u", c + 4 * i64::from(i)),
                            None => format!("({offset_expr} + {}u)", 4 * i),
                        };
                        self.line(format!(
                            "s[{}] = root{param}[({at}) >> 4][(({at}) >> 2) & 3u];",
                            u32::from(dst) + i
                        ));
                    }
                    for reg in dst..dst + dwords {
                        self.symbols.remove(&reg);
                        self.constants.remove(&reg);
                    }
                    Ok(())
                }
                Symbol::ResourceHeap => {
                    let index = match offset_constant {
                        Some(byte) if byte % 32 == 0 => format!("{}u", byte / 32),
                        Some(byte) => return unsupported(format!("heap read at byte {byte:#x}")),
                        None => format!("({offset_expr}) >> 5"),
                    };
                    self.forget(data);
                    self.symbols.insert(dst, Symbol::HeapDescriptor(index));
                    self.uses_heap = true;
                    Ok(())
                }
                Symbol::SamplerHeap => {
                    self.forget(data);
                    self.symbols.insert(dst, Symbol::HeapSampler(offset_expr));
                    self.uses_heap = true;
                    Ok(())
                }
                _ => unsupported(format!("{name} from a descriptor")),
            }
        } else if name.starts_with("s_buffer_load_dword") {
            let base_symbol = base_symbol?;
            if let Symbol::HeapDescriptor(index) = &base_symbol {
                self.declarations
                    .insert("struct HeapConstants { uint4 rows[4096]; };".into());
                let local = self.heap_local(index, "ConstantBuffer<HeapConstants>");
                for i in 0..u32::from(dwords) {
                    let at = match offset_constant {
                        Some(c) => format!("{}u", c + 4 * i64::from(i)),
                        None => format!("({offset_expr} + {}u)", 4 * i),
                    };
                    self.line(format!(
                        "s[{}] = {local}.rows[({at}) >> 4][(({at}) >> 2) & 3u];",
                        u32::from(dst) + i
                    ));
                }
                for reg in dst..dst + dwords {
                    self.symbols.remove(&reg);
                    self.constants.remove(&reg);
                }
                return Ok(());
            }
            let Symbol::Descriptor {
                param, slot, kind, ..
            } = base_symbol
            else {
                return unsupported("buffer load without a table descriptor");
            };
            let count = u32::from(dwords);
            for i in 0..count {
                let at = match offset_constant {
                    Some(c) => format!("{}u", c + 4 * i64::from(i)),
                    None => format!("({offset_expr} + {}u)", 4 * i),
                };
                let read = self.constant_read(param, slot, kind, &at)?;
                self.line(format!("s[{}] = {read};", u32::from(dst) + i));
            }
            for reg in dst..dst + dwords {
                self.symbols.remove(&reg);
                self.constants.remove(&reg);
            }
            Ok(())
        } else {
            unsupported(name)
        }
    }

    /// The dword at byte `at` of a constant or raw buffer slot.
    /// Where table slot `slot` of parameter `param` is read from: the title's own
    /// register when its roots agree, else UnVI's typed view of the slot.
    ///
    /// `fixed`: the instruction itself says what the slot holds (an image or a
    /// structured buffer), so a root that declares another type there is one of
    /// RAGE's generic roots and the slot view is used instead.
    fn binding(&self, param: u8, slot: u32, kind: char, fixed: bool) -> Result<Binding> {
        if param == 0 {
            if let Some(Some(binding)) = self.slots.get(slot as usize) {
                if !fixed || binding.0 == kind {
                    return Ok(*binding);
                }
            }
        }
        // As many as `root_slots::SLOTS` in unvi-graphics.
        if slot >= 256 {
            return unsupported(format!("table slot {slot} without a known register"));
        }
        let base = match kind {
            't' => 100,
            'b' => 200,
            _ => 300,
        };
        Ok((kind, slot, base + u32::from(param)))
    }

    fn constant_read(
        &mut self,
        param: u8,
        slot: u32,
        kind: ResourceType,
        at: &str,
    ) -> Result<String> {
        let preferred = match kind {
            ResourceType::Cbv => 'b',
            ResourceType::Srv => 't',
            other => return unsupported(format!("constant read from {other:?}")),
        };
        match self.binding(param, slot, preferred, true)? {
            ('b', register, space) => {
                self.declarations.insert(format!(
                    "cbuffer Slot{param}_{slot} : register(b{register}, space{space}) {{ uint4 cb{param}_{slot}[4096]; }};"
                ));
                Ok(format!("cb{param}_{slot}[({at}) >> 4][(({at}) >> 2) & 3u]"))
            }
            ('t', register, space) => {
                self.declarations.insert(format!(
                    "ByteAddressBuffer raw{param}_{slot} : register(t{register}, space{space});"
                ));
                Ok(format!("raw{param}_{slot}.Load({at})"))
            }
            ('u', register, space) => {
                self.declarations.insert(format!(
                    "RWByteAddressBuffer raw{param}_{slot} : register(u{register}, space{space});"
                ));
                Ok(format!("raw{param}_{slot}.Load({at})"))
            }
            other => unsupported(format!("constant read from slot type {other:?}")),
        }
    }

    /// A local bound to heap descriptor `index` as `ty`, declared on first use.
    fn heap_local(&mut self, index: &str, ty: &str) -> String {
        let key = format!("{ty}|{index}");
        if let Some(name) = self.heap_locals.get(&key) {
            return name.clone();
        }
        let name = format!("heap{}", self.heap_locals.len());
        if index.ends_with('u') && index[..index.len() - 1].chars().all(|c| c.is_ascii_digit()) {
            // A constant index: declared once for the whole function.
            writeln!(
                self.prologue,
                "    {ty} {name} = ResourceDescriptorHeap[{index}];"
            )
            .unwrap();
        } else {
            // A computed index is only valid where it was computed.
            self.line(format!("{ty} {name} = ResourceDescriptorHeap[{index}];"));
            return name;
        }
        self.heap_locals.insert(key, name.clone());
        name
    }

    /// A sampler expression; `compare` asks for a comparison sampler, which gets an entry
    /// of its own because D3D12 gives comparison samplers their own filters.
    fn sampler(&mut self, operand: &Operand, compare: bool) -> Result<String> {
        let Operand::Scalar { code, .. } = *operand else {
            return unsupported("sampler operand");
        };
        if let Some(Symbol::HeapSampler(offset)) = self.symbols.get(&code) {
            if compare {
                return unsupported("comparison with a heap sampler");
            }
            return Ok(format!(
                "(SamplerState)SamplerDescriptorHeap[({offset}) >> 4]"
            ));
        }
        let words: Option<Vec<u32>> = (code..code + 4)
            .map(|r| self.constants.get(&r).copied())
            .collect();
        let Some(words) = words else {
            return unsupported("sampler not built from constants");
        };
        let words: [u32; 4] = words.try_into().unwrap();
        let index = match self
            .samplers
            .iter()
            .position(|known| *known == (words, compare))
        {
            Some(index) => index,
            None => {
                self.samplers.push((words, compare));
                self.samplers.len() - 1
            }
        };
        let kind = if compare {
            "SamplerComparisonState"
        } else {
            "SamplerState"
        };
        self.declarations.insert(format!(
            "{kind} inline{index} : register(s{index}, space400);"
        ));
        Ok(format!("inline{index}"))
    }

    fn image(&mut self, name: &str, fields: &Fields) -> Result<()> {
        let Fields::Image {
            data,
            addr,
            rsrc,
            sampler,
            dmask,
            dim,
            a16,
            d16,
            tfe,
            lwe,
            ..
        } = fields
        else {
            unreachable!()
        };
        if *a16 || *d16 || *tfe || *lwe {
            return unsupported(format!("{name} with 16-bit or feedback options"));
        }
        // Dimension codes: 1D, 2D, 3D, cube, 1D array, 2D array.
        let (texture, coords) = match dim {
            0 => ("Texture1D", 1),
            1 => ("Texture2D", 2),
            4 => ("Texture1DArray", 2),
            2 => ("Texture3D", 3),
            5 => ("Texture2DArray", 3),
            _ => return unsupported(format!("{name} dimension {dim}")),
        };
        let mut writable = false;
        let texture_name = match self.slot_symbol(rsrc)? {
            Symbol::Descriptor {
                param, slot, kind, ..
            } => {
                writable = kind == ResourceType::Uav || name == "image_store";
                let (letter, rw) = if writable { ('u', "RW") } else { ('t', "") };
                let (register, space) = match self.binding(param, slot, letter, true)? {
                    (l, register, space) if l == letter => (register, space),
                    other => return unsupported(format!("{name} from slot type {other:?}")),
                };
                self.declarations.insert(format!(
                    "{rw}{texture}<float4> tex{param}_{slot} : register({letter}{register}, space{space});"
                ));
                format!("tex{param}_{slot}")
            }
            Symbol::HeapDescriptor(index) => self.heap_local(&index, &format!("{texture}<float4>")),
            _ => return unsupported("image without a table or heap descriptor"),
        };
        let addresses: Vec<String> = match addr.as_slice() {
            [Operand::Vector { reg, dwords }] => {
                (0..*dwords).map(|i| format!("v[{}]", reg + i)).collect()
            }
            list => list.iter().map(|a| self.bits(a)).collect::<Result<_>>()?,
        };
        let vector = |n: usize, f: &dyn Fn(&String) -> String| -> Result<String> {
            if addresses.len() < n {
                return unsupported(format!("{name} with {} address dwords", addresses.len()));
            }
            let parts: Vec<String> = addresses[..n].iter().map(f).collect();
            Ok(format!("float{n}({})", parts.join(", ")).replace("float1(", "("))
        };
        let float = |a: &String| format!("asfloat({a})");
        let int = |a: &String| format!("asint({a})");
        let call = match name {
            "image_sample" => {
                let s = self.sampler(sampler.as_ref().ok_or("sample without sampler")?, false)?;
                format!("{texture_name}.Sample({s}, {})", vector(coords, &float)?)
            }
            "image_sample_lz" => {
                let s = self.sampler(sampler.as_ref().ok_or("sample without sampler")?, false)?;
                format!(
                    "{texture_name}.SampleLevel({s}, {}, 0)",
                    vector(coords, &float)?
                )
            }
            "image_sample_l" => {
                let s = self.sampler(sampler.as_ref().ok_or("sample without sampler")?, false)?;
                let lod = addresses.get(coords).ok_or("sample_l without lod")?;
                format!(
                    "{texture_name}.SampleLevel({s}, {}, asfloat({lod}))",
                    vector(coords, &float)?
                )
            }
            // The reference value is the first address, ahead of the coordinates; the result
            // is one channel. D3D samples level 0 for SampleCmpLevelZero, as `_lz` does.
            "image_sample_c_lz" => {
                if texture == "Texture3D" || dmask.count_ones() != 1 {
                    return unsupported(format!(
                        "image_sample_c_lz on a {texture} with dmask {dmask:#x}"
                    ));
                }
                if addresses.len() < coords + 1 {
                    return unsupported("image_sample_c_lz address");
                }
                let s = self.sampler(sampler.as_ref().ok_or("sample without sampler")?, true)?;
                let at: Vec<String> = addresses[1..=coords].iter().map(float).collect();
                let at = format!("float{coords}({})", at.join(", ")).replace("float1(", "(");
                let Operand::Vector { reg, .. } = *data else {
                    return unsupported("image destination");
                };
                self.line(format!(
                    "v[{reg}] = asuint({texture_name}.SampleCmpLevelZero({s}, {at}, asfloat({})));",
                    addresses[0]
                ));
                return Ok(());
            }
            // D3D Gather reads the view's base level and returns (u0,v1), (u1,v1), (u1,v0),
            // (u0,v0), the order gather4 writes; dmask picks the one component gathered.
            "image_gather4_lz" => {
                let component = match (texture, dmask) {
                    ("Texture3D" | "Texture1D" | "Texture1DArray", _) => {
                        return unsupported(format!("image_gather4_lz on a {texture}"));
                    }
                    (_, 1) => "Red",
                    (_, 2) => "Green",
                    (_, 4) => "Blue",
                    (_, 8) => "Alpha",
                    _ => return unsupported(format!("image_gather4_lz dmask {dmask:#x}")),
                };
                let s = self.sampler(sampler.as_ref().ok_or("gather without sampler")?, false)?;
                let call = format!(
                    "{texture_name}.Gather{component}({s}, {})",
                    vector(coords, &float)?
                );
                let Operand::Vector { reg, .. } = *data else {
                    return unsupported("image destination");
                };
                self.line(format!("{{ float4 texel = {call};"));
                for (i, letter) in "xyzw".chars().enumerate() {
                    self.line(format!(
                        "  v[{}] = asuint(texel.{letter});",
                        u32::from(reg) + i as u32
                    ));
                }
                self.line("}");
                return Ok(());
            }
            "image_store" => {
                let Operand::Vector { reg, .. } = *data else {
                    return unsupported("image_store data");
                };
                let mut next = reg;
                let mut channels = Vec::new();
                for channel in 0..4 {
                    if dmask >> channel & 1 != 0 {
                        channels.push(format!("asfloat(v[{next}])"));
                        next += 1;
                    } else {
                        channels.push("0.0".into());
                    }
                }
                let at =
                    vector(coords, &|a: &String| format!("asuint({a})"))?.replace("float", "uint");
                self.line(format!(
                    "{texture_name}[{at}] = float4({});",
                    channels.join(", ")
                ));
                return Ok(());
            }
            "image_load" if writable => {
                let at =
                    vector(coords, &|a: &String| format!("asuint({a})"))?.replace("float", "uint");
                format!("{texture_name}[{at}]")
            }
            "image_load" => format!("{texture_name}.Load(int{}({}, 0))", coords + 1, {
                let v = vector(coords, &int)?;
                v[v.find('(').unwrap() + 1..v.len() - 1].to_string()
            }),
            "image_load_mip" => format!("{texture_name}.Load(int{}({}))", coords + 1, {
                if addresses.len() < coords + 1 {
                    return unsupported("image_load_mip address");
                }
                addresses[..=coords]
                    .iter()
                    .map(int)
                    .collect::<Vec<_>>()
                    .join(", ")
            }),
            _ => return unsupported(name),
        };
        let Operand::Vector { reg, .. } = *data else {
            return unsupported("image destination");
        };
        self.line(format!("{{ float4 texel = {call};"));
        let mut out = reg;
        for (channel, letter) in "xyzw".chars().enumerate() {
            if dmask >> channel & 1 != 0 {
                self.line(format!("  v[{out}] = asuint(texel.{letter});"));
                out += 1;
            }
        }
        self.line("}");
        Ok(())
    }

    fn buffer(&mut self, name: &str, fields: &Fields) -> Result<()> {
        let Fields::Buffer {
            data,
            addr,
            rsrc,
            soffset,
            offset,
            offen,
            idxen,
            format,
            lds,
            tfe,
            cache,
            ..
        } = fields
        else {
            unreachable!()
        };
        if *lds || *tfe {
            return unsupported(format!("{name} with LDS or feedback"));
        }
        let symbol = self.slot_symbol(rsrc)?;
        let Symbol::Descriptor {
            param,
            slot,
            stride,
            kind,
        } = symbol
        else {
            let what = match symbol {
                Symbol::Table(_) => "a table address",
                Symbol::SamplerHeap => "the sampler heap",
                Symbol::RootDescriptor(_) => "a root descriptor address",
                Symbol::ResourceHeap => "the resource heap",
                Symbol::HeapDescriptor(_) => "a resource heap descriptor",
                Symbol::HeapSampler(_) => "a sampler heap descriptor",
                Symbol::Descriptor { .. } => unreachable!(),
            };
            return unsupported(format!("buffer without a table descriptor: {what}"));
        };
        let writable = kind == ResourceType::Uav;
        let (letter, rw) = if writable { ('u', "RW") } else { ('t', "") };
        let (register, space) = match self.binding(param, slot, letter, true)? {
            (l, register, space) if l == letter => (register, space),
            other => return unsupported(format!("{name} from slot type {other:?}")),
        };
        let Some(Operand::Vector {
            reg: data_reg,
            dwords,
        }) = *data
        else {
            return unsupported("buffer data operand");
        };
        // VGPR address: index first, then offset, when both are enabled.
        let Operand::Vector { reg: address, .. } = *addr else {
            return unsupported("buffer address operand");
        };
        let index = idxen.then(|| format!("v[{address}]"));
        let voffset = offen.then(|| format!("v[{}]", address + u8::from(*idxen)));
        let byte = format!(
            "({} + {}u + {})",
            voffset.clone().unwrap_or("0u".into()),
            offset,
            self.bits(soffset)?
        );
        let store = name.starts_with("buffer_store");
        let atomic = name.starts_with("buffer_atomic");
        let name_base = format!("buf{param}_{slot}");
        let data_value = |i: u32| format!("v[{}]", u32::from(data_reg) + i);
        // A constant buffer is an array of 16-byte registers whatever its descriptor's stride field.
        // Only when the program's metadata declares the CBV: `kind` alone may be a 4-dword default.
        let declared_cbv = self.program.used.iter().any(|u| {
            u.kind == ResourceType::Cbv
                && u.root == RootType::Table
                && u.slot == param
                && u.table_offset_dwords == slot * 8
        });
        if declared_cbv && format.is_none() && !name.contains("_format_") {
            if store || atomic {
                return unsupported(format!("{name} to a constant buffer"));
            }
            let at = index
                .as_ref()
                .map_or(byte.clone(), |index| format!("({index} * 16u + {byte})"));
            // The address is read before the data registers, which may overlap it, are written.
            self.line(format!("{{ uint at = {at};"));
            for i in 0..u32::from(dwords) {
                let read = self.constant_read(param, slot, kind, &format!("(at + {}u)", 4 * i))?;
                self.line(format!("  v[{}] = {read};", u32::from(data_reg) + i));
            }
            self.line("}");
            return Ok(());
        }
        if format.is_some() || name.contains("_format_") {
            // Typed: the view's format converts, element by element.
            let Some(index) = index.clone() else {
                return unsupported(format!("{name} without an index"));
            };
            if offen.then_some(()).is_some() {
                return unsupported(format!("{name} with an offset"));
            }
            self.declarations.insert(format!(
                "{rw}Buffer<float4> {name_base} : register({letter}{register}, space{space});"
            ));
            let channels = u32::from(dwords);
            if store {
                if !writable {
                    return unsupported("typed store to a read-only buffer");
                }
                let parts: Vec<String> = (0..4)
                    .map(|i| {
                        if i < channels {
                            format!("asfloat({})", data_value(i))
                        } else {
                            "0.0".into()
                        }
                    })
                    .collect();
                self.line(format!(
                    "{name_base}[{index}] = float4({});",
                    parts.join(", ")
                ));
            } else {
                let load = if writable {
                    format!("{name_base}[{index}]")
                } else {
                    format!("{name_base}.Load({index})")
                };
                self.line(format!("{{ float4 element = {load};"));
                for i in 0..channels {
                    self.line(format!(
                        "  v[{}] = asuint(element[{i}]);",
                        u32::from(data_reg) + i
                    ));
                }
                self.line("}");
            }
            return Ok(());
        }
        // Untyped: dwords at a byte address, `index * stride + offset` with a stride.
        let element = |me: &mut Self| -> Result<(String, String)> {
            if stride == 0 {
                if index.is_some() {
                    return unsupported(format!("{name} indexed without a stride"));
                }
                me.declarations.insert(format!(
                    "{rw}ByteAddressBuffer {name_base} : register({letter}{register}, space{space});"
                ));
                return Ok((String::new(), byte.clone()));
            }
            if stride % 4 != 0 || stride > 4096 {
                return unsupported(format!("buffer stride {stride}"));
            }
            me.declarations.insert(format!(
                "struct Element{stride} {{ uint d[{}]; }};",
                stride / 4
            ));
            me.declarations.insert(format!(
                "{rw}StructuredBuffer<Element{stride}> {name_base} : register({letter}{register}, space{space});"
            ));
            let element = match &index {
                Some(index) => format!("({index} + {byte} / {stride}u)"),
                None => format!("({byte} / {stride}u)"),
            };
            Ok((element, format!("(({byte} % {stride}u) >> 2)")))
        };
        let (element, within) = element(self)?;
        let at = |i: u32| -> String {
            if element.is_empty() {
                format!("{name_base}.Load({within} + {}u)", 4 * i)
            } else {
                format!("{name_base}[{element}].d[{within} + {i}u]")
            }
        };
        if atomic {
            if !writable {
                return unsupported("atomic on a read-only buffer");
            }
            let op = match name.trim_start_matches("buffer_atomic_") {
                "add" => "InterlockedAdd",
                "umin" => "InterlockedMin",
                "umax" => "InterlockedMax",
                "and" => "InterlockedAnd",
                "or" => "InterlockedOr",
                "xor" => "InterlockedXor",
                "swap" => "InterlockedExchange",
                other => return unsupported(format!("buffer_atomic_{other}")),
            };
            let target = if element.is_empty() {
                format!("{name_base}.{op}({within}, ")
            } else {
                format!("{op}({name_base}[{element}].d[{within}], ")
            };
            // With `glc` the previous value comes back in the data register.
            if cache.glc {
                self.line(format!(
                    "{{ uint previous; {target}{}, previous); {} = previous; }}",
                    data_value(0),
                    data_value(0)
                ));
            } else {
                self.line(format!(
                    "{{ uint previous; {target}{}, previous); }}",
                    data_value(0)
                ));
            }
            return Ok(());
        }
        if !store {
            // Every dword is read before the data registers, which may hold the address, are written.
            let reads: Vec<String> = (0..u32::from(dwords)).map(at).collect();
            self.line(format!(
                "{{ uint loaded[{dwords}] = {{ {} }};",
                reads.join(", ")
            ));
            for i in 0..u32::from(dwords) {
                self.line(format!("  {} = loaded[{i}];", data_value(i)));
            }
            self.line("}");
            return Ok(());
        }
        if !writable {
            return unsupported("store to a read-only buffer");
        }
        for i in 0..u32::from(dwords) {
            if element.is_empty() {
                self.line(format!(
                    "{name_base}.Store({within} + {}u, {});",
                    4 * i,
                    data_value(i)
                ));
            } else {
                self.line(format!(
                    "{name_base}[{element}].d[{within} + {i}u] = {};",
                    data_value(i)
                ));
            }
        }
        Ok(())
    }

    /// Group shared memory (LDS), addressed in bytes.
    fn lds(&mut self, name: &str, fields: &Fields) -> Result<()> {
        let Fields::Ds {
            dst,
            addr,
            data,
            offset0,
            offset1,
            gds,
        } = fields
        else {
            unreachable!()
        };
        if *gds {
            return unsupported("GDS");
        }
        let dwords = self.lds_dwords().ok_or("LDS outside a compute program")?;
        self.declarations
            .insert(format!("groupshared uint lds[{dwords}];"));
        let address = self.bits(addr.as_ref().ok_or("LDS address")?)?;
        let offset = u32::from(*offset1) << 8 | u32::from(*offset0);
        let reg = |op: &Option<Operand>| -> Result<u32> {
            match op {
                Some(Operand::Vector { reg, .. }) => Ok(u32::from(*reg)),
                other => unsupported(format!("LDS operand {other:?}")),
            }
        };
        let at = |byte: String| format!("lds[({byte}) >> 2]");
        let base = |extra: u32| format!("{address} + {extra}u");
        match name {
            "ds_read_b32" | "ds_read_b64" | "ds_read_b96" | "ds_read_b128" => {
                let count = match name {
                    "ds_read_b32" => 1,
                    "ds_read_b64" => 2,
                    "ds_read_b96" => 3,
                    _ => 4,
                };
                let out = reg(dst)?;
                for i in 0..count {
                    self.line(format!("v[{}] = {};", out + i, at(base(offset + 4 * i))));
                }
            }
            "ds_read2_b32" | "ds_read2_b64" | "ds_read2st64_b32" => {
                let (size, scale) = match name {
                    "ds_read2_b32" => (1, 4),
                    "ds_read2_b64" => (2, 8),
                    _ => (1, 256),
                };
                let out = reg(dst)?;
                for (k, o) in [u32::from(*offset0), u32::from(*offset1)]
                    .into_iter()
                    .enumerate()
                {
                    for i in 0..size {
                        self.line(format!(
                            "v[{}] = {};",
                            out + k as u32 * size + i,
                            at(base(o * scale + 4 * i))
                        ));
                    }
                }
            }
            "ds_write_b32" | "ds_write_b64" | "ds_write_b96" | "ds_write_b128" => {
                let count = match name {
                    "ds_write_b32" => 1,
                    "ds_write_b64" => 2,
                    "ds_write_b96" => 3,
                    _ => 4,
                };
                let value = reg(&data.first().copied())?;
                for i in 0..count {
                    self.line(format!("{} = v[{}];", at(base(offset + 4 * i)), value + i));
                }
            }
            "ds_write2_b32" | "ds_write2_b64" | "ds_write2st64_b32" => {
                let (size, scale) = match name {
                    "ds_write2_b32" => (1, 4),
                    "ds_write2_b64" => (2, 8),
                    _ => (1, 256),
                };
                for (k, o) in [u32::from(*offset0), u32::from(*offset1)]
                    .into_iter()
                    .enumerate()
                {
                    let value = reg(&data.get(k).copied())?;
                    for i in 0..size {
                        self.line(format!(
                            "{} = v[{}];",
                            at(base(o * scale + 4 * i)),
                            value + i
                        ));
                    }
                }
            }
            _ => {
                let (op, returns) = match name {
                    "ds_add_u32" => ("InterlockedAdd", false),
                    "ds_add_rtn_u32" => ("InterlockedAdd", true),
                    "ds_min_u32" => ("InterlockedMin", false),
                    "ds_min_rtn_u32" => ("InterlockedMin", true),
                    "ds_max_u32" => ("InterlockedMax", false),
                    "ds_max_rtn_u32" => ("InterlockedMax", true),
                    "ds_or_b32" => ("InterlockedOr", false),
                    "ds_and_b32" => ("InterlockedAnd", false),
                    _ => return unsupported(name),
                };
                let value = reg(&data.first().copied())?;
                let target = at(base(offset));
                if returns {
                    self.line(format!("{{ uint previous; {op}({target}, v[{value}], previous); v[{}] = previous; }}", reg(dst)?));
                } else {
                    self.line(format!("{op}({target}, v[{value}]);"));
                }
            }
        }
        Ok(())
    }

    /// LDS size of a compute program in dwords (`COMPUTE_PGM_RSRC2.LDS_SIZE`, 128-dword units).
    fn lds_dwords(&self) -> Option<u32> {
        let StageIo::Cs(io) = &self.program.io else {
            return None;
        };
        Some(((io.rsrc2 >> 15 & 0x1ff) * 128).clamp(1, 8192))
    }

    fn export(&mut self, fields: &Fields) -> Result<()> {
        let Fields::Exp {
            target, src, compr, ..
        } = fields
        else {
            unreachable!()
        };
        let values: Vec<Option<String>> = src
            .iter()
            .map(|s| s.as_ref().map(|o| self.bits(o)).transpose())
            .collect::<Result<_>>()?;
        let channels: Vec<String> = if *compr {
            // Two 16-bit values per register: (x, y) from the first, (z, w) from the third.
            let a = values[0].clone().unwrap_or("0u".into());
            let b = values[2].clone().unwrap_or("0u".into());
            vec![
                format!("f16tof32({a} & 0xffffu)"),
                format!("f16tof32({a} >> 16)"),
                format!("f16tof32({b} & 0xffffu)"),
                format!("f16tof32({b} >> 16)"),
            ]
        } else {
            values
                .iter()
                .map(|v| format!("asfloat({})", v.clone().unwrap_or("0u".into())))
                .collect()
        };
        let all = format!("float4({})", channels.join(", "));
        match *target {
            0..=7 => {
                let Some(element) = self
                    .outputs
                    .iter()
                    .find(|e| e.system == 64 && e.index == u32::from(*target))
                else {
                    return Ok(());
                };
                let width = element.width();
                let name = format!("target{}", element.index);
                let value = if width == 4 {
                    all
                } else {
                    format!("{all}.{}", &"xyzw"[..width as usize])
                };
                self.line(format!("output.{name} = {value};"));
            }
            9 => {}
            12 => {
                self.line(format!("output.position = {all};"));
            }
            32..=63 => {
                let param = target - 32;
                let StageIo::Vs { outputs, .. } = &self.program.io else {
                    return unsupported("parameter export outside a vertex shader");
                };
                let Some(out) = outputs.iter().find(|o| o.param == param) else {
                    // A parameter the signature does not declare is never read.
                    return Ok(());
                };
                if out.fp16 || out.pack2 {
                    return unsupported("16-bit parameter export");
                }
                let elements: Vec<&Element> = self
                    .outputs
                    .iter()
                    .filter(|e| e.register == u32::from(out.row) && e.system == 0)
                    .collect();
                if elements.is_empty() {
                    return unsupported(format!("no output element at register {}", out.row));
                }
                for element in elements {
                    let swizzle = element.swizzle();
                    let value = if element.component == 3 {
                        format!("{all}.{swizzle}")
                    } else {
                        format!(
                            "({})asuint({all}.{swizzle})",
                            element.hlsl_type(element.count())
                        )
                    };
                    self.line(format!("output.{} = {value};", element.member("o")));
                }
            }
            other => return unsupported(format!("export target {other}")),
        }
        Ok(())
    }

    fn interp(&mut self, name: &str, fields: &Fields) -> Result<()> {
        let Fields::Vintrp { dst, attr, .. } = fields else {
            unreachable!()
        };
        if name == "v_interp_p1_f32" {
            // The full value is written by the p2 half.
            return Ok(());
        }
        let Operand::Attr { index, chan, high } = *attr else {
            return unsupported("interpolation attribute");
        };
        if high {
            return unsupported("16-bit interpolation");
        }
        let StageIo::Ps { inputs, .. } = &self.program.io else {
            return unsupported("interpolation outside a pixel shader");
        };
        let input = inputs
            .iter()
            .find(|i| i.attr == index)
            .ok_or("attribute not in the program inputs")?;
        if input.fp16 || input.pack2 {
            return unsupported("16-bit pixel input");
        }
        let element = self
            .inputs
            .iter()
            .find(|e| {
                e.register == u32::from(input.row) && e.system == 0 && e.mask >> chan & 1 != 0
            })
            .ok_or("pixel input not in the signature")?;
        let read = element.channel("input.", "i", u32::from(chan));
        let dst = self.destination(&Some(*dst))?;
        self.line(format!("{dst} = asuint({read});"));
        Ok(())
    }

    fn instruction(&mut self, instruction: &Instruction) -> Result<()> {
        let name = instruction.name().ok_or("unknown opcode")?;
        let fields = instruction.fields(self.program.wave64);
        match name {
            "s_barrier" if self.lane_branches => {
                return unsupported("barrier with lane-divergent branches");
            }
            "s_nop" | "s_waitcnt" | "s_inst_prefetch" | "s_endpgm" | "s_setprio"
            | "s_waitcnt_vscnt" | "s_waitcnt_vmcnt" | "s_waitcnt_lgkmcnt" | "s_waitcnt_expcnt"
            | "s_dcache_inv" | "v_nop" | "s_setreg_imm32_b32" | "s_denorm_mode"
            | "s_round_mode" | "s_sleep" => return Ok(()),
            // The fetch shader call: vertex inputs are already in their registers.
            "s_swappc_b64" if self.program.stage == HwStage::Vs => return Ok(()),
            _ if name.starts_with("s_cbranch") || name == "s_branch" => return Ok(()),
            _ => {}
        }
        // Vector work happens only for a running lane; compares handle the mask themselves.
        let guarded = match &fields {
            Fields::Valu(_) => !name.starts_with("v_cmp") && name != "v_readfirstlane_b32",
            Fields::Image { .. }
            | Fields::Buffer { .. }
            | Fields::Exp { .. }
            | Fields::Vintrp { .. }
            | Fields::Ds { .. } => true,
            _ => false,
        };
        let start = self.body.len();
        match &fields {
            Fields::Valu(valu) => self.valu(name, valu),
            Fields::Sop { dst, src, imm } => self.salu(name, dst, src, *imm),
            Fields::Smem {
                data,
                base,
                offset,
                soffset,
                ..
            } => self.smem(name, data, base, *offset, soffset),
            Fields::Image { .. } => self.image(name, &fields),
            Fields::Buffer { .. } => self.buffer(name, &fields),
            Fields::Exp { .. } => self.export(&fields),
            Fields::Vintrp { .. } => self.interp(name, &fields),
            Fields::Ds { .. } => self.lds(name, &fields),
            _ => unsupported(name),
        }?;
        if guarded && self.body.len() > start {
            let added = self.body.split_off(start);
            self.line("if (exec) {");
            for line in added.lines() {
                self.body.push_str("    ");
                self.body.push_str(line);
                self.body.push('\n');
            }
            self.line("}");
        }
        Ok(())
    }
}

const HELPERS: &str = r#"bool FloatClass(uint bits, uint mask) {
    uint exponent = (bits >> 23) & 0xffu, mantissa = bits & 0x7fffffu;
    bool negative = (bits >> 31) != 0u;
    uint bit;
    if (exponent == 0xffu) bit = mantissa == 0u ? (negative ? 2u : 9u) : ((mantissa & 0x400000u) != 0u ? 1u : 0u);
    else if (exponent == 0u) bit = mantissa == 0u ? (negative ? 5u : 6u) : (negative ? 4u : 7u);
    else bit = negative ? 3u : 8u;
    return ((mask >> bit) & 1u) != 0u;
}
float LegacyMultiply(float a, float b) { return (a == 0.0 || b == 0.0) ? 0.0 : a * b; }
float Median(float a, float b, float c) { return max(min(a, b), min(max(a, b), c)); }
uint BitfieldExtract(uint value, uint offset, uint width) {
    offset &= 31u; width &= 31u;
    return width == 0u ? 0u : (value >> offset) & ((1u << width) - 1u);
}
uint RoundTowardZero(float value) {
    uint bits = f32tof16(value);
    if (!isnan(value) && !isinf(value) && abs(f16tof32(bits)) > abs(value)) bits -= 1u;
    return bits;
}
uint MultiplyHigh(uint a, uint b) { return (uint)(((uint64_t)a * (uint64_t)b) >> 32); }
uint PackRtz(float a, float b) { return RoundTowardZero(a) | (RoundTowardZero(b) << 16); }
"#;

/// What the scalar registers are known to hold: descriptor symbols and constants.
type Known = (BTreeMap<u8, Symbol>, BTreeMap<u8, u32>);

/// What every edge into a block agrees on; nothing when no edge was seen.
fn agreed_known(edges: Vec<Known>) -> Known {
    let mut edges = edges.into_iter();
    let Some((mut symbols, mut constants)) = edges.next() else {
        return Known::default();
    };
    for (other_symbols, other_constants) in edges {
        symbols.retain(|code, symbol| other_symbols.get(code) == Some(symbol));
        constants.retain(|code, value| other_constants.get(code) == Some(value));
    }
    (symbols, constants)
}

/// The HLSL source of one program, with `entry` as its entry point.
pub fn translate(
    program: &NativeProgram,
    samplers: &mut Vec<([u32; 4], bool)>,
    slots: &[Option<Binding>],
    inputs: &[Element],
    outputs: &[Element],
    entry: &str,
) -> Result<(String, bool)> {
    let code = gfx10::decode(&program.code).map_err(|e| e.to_string())?;
    let mut emitter = Emitter {
        program,
        samplers,
        slots,
        inputs,
        outputs,
        body: String::new(),
        declarations: BTreeSet::new(),
        symbols: BTreeMap::new(),
        constants: BTreeMap::new(),
        uses_heap: false,
        heap_locals: BTreeMap::new(),
        prologue: String::new(),
        lane_branches: false,
        lane_stores: BTreeSet::new(),
        lane_slots: BTreeSet::new(),
    };
    // Root parameters arrive in user SGPRs.
    for param in &program.layout {
        match param.root {
            RootType::Table => {
                emitter
                    .symbols
                    .insert(param.user_data, Symbol::Table(param.slot));
            }
            RootType::SamplerHeap => {
                emitter.symbols.insert(param.user_data, Symbol::SamplerHeap);
            }
            RootType::Descriptor => {
                emitter
                    .symbols
                    .insert(param.user_data, Symbol::RootDescriptor(param.slot));
            }
            RootType::ResourceHeap => {
                emitter
                    .symbols
                    .insert(param.user_data, Symbol::ResourceHeap);
            }
            RootType::Constants => {
                let names: Vec<String> = (0..param.sgprs)
                    .map(|k| format!("rc{}_{k}", param.slot))
                    .collect();
                emitter.declarations.insert(format!(
                    "cbuffer RootConstants{} : register(b0, space{}) {{ uint {}; }};",
                    param.slot,
                    900 + u32::from(param.slot),
                    names.join(", ")
                ));
                for (k, name) in names.iter().enumerate() {
                    let reg = u32::from(param.user_data) + k as u32;
                    emitter.line(format!("s[{reg}] = {name};"));
                }
            }
            RootType::ImmediateSampler => {}
            other => return unsupported(format!("root parameter {other:?}")),
        }
    }
    // Inputs into their registers.
    match &program.io {
        StageIo::Vs {
            inputs: fetched, ..
        } => {
            for input in fetched {
                for k in 0..4u32 {
                    if input.mask >> k & 1 == 0 {
                        continue;
                    }
                    let element = inputs
                        .iter()
                        .find(|e| e.register == u32::from(input.row) && e.mask >> k & 1 != 0)
                        .ok_or("vertex input not in the signature")?;
                    let read = element.channel("input.", "i", k);
                    emitter.line(format!(
                        "v[{}] = asuint({read});",
                        u32::from(input.vgpr) + k
                    ));
                }
            }
            if inputs.iter().any(|e| e.system == 6) {
                emitter.line("v[0] = vertexId;");
            }
            if inputs.iter().any(|e| e.system == 8) {
                emitter.line("v[3] = instanceId;");
            }
        }
        StageIo::Ps { input_addr, .. } => {
            // System values follow the barycentrics, in SPI_PS_INPUT_ADDR order.
            const SIZES: [u32; 16] = [2, 2, 2, 3, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1];
            let mut reg = 0;
            for (bit, size) in SIZES.iter().enumerate() {
                if input_addr >> bit & 1 == 0 {
                    continue;
                }
                match bit {
                    8..=11 => emitter.line(format!(
                        "v[{reg}] = asuint(input.position.{});",
                        &"xyzw"[bit - 8..=bit - 8]
                    )),
                    0..=7 => {}
                    other => return unsupported(format!("pixel system value bit {other}")),
                }
                reg += size;
            }
        }
        StageIo::Cs(io) => {
            let (ids, info) = io.system_sgprs();
            for (component, reg) in ids.iter().enumerate() {
                if let Some(reg) = reg {
                    emitter.line(format!(
                        "s[{reg}] = groupId.{};",
                        &"xyz"[component..=component]
                    ));
                }
            }
            if let Some(reg) = info {
                emitter.line(format!("s[{reg}] = 0u;"));
            }
            for component in 0..io.thread_id_vgprs() {
                emitter.line(format!(
                    "v[{component}] = local.{};",
                    &"xyz"[component as usize..=component as usize]
                ));
            }
        }
        _ => return unsupported("stage"),
    }
    // Blocks start at offset 0, at every branch target and after every branch.
    let target = |i: &Instruction| match i.fields(program.wave64) {
        Fields::Sopp { imm } => (i.offset as i64 + 4 + i64::from(imm as i16) * 4) as usize,
        _ => 0,
    };
    let is_branch = |name: &str| name.starts_with("s_cbranch") || name == "s_branch";
    let mut leaders = BTreeSet::new();
    for (index, instruction) in code.iter().enumerate() {
        let name = instruction.name().unwrap_or("");
        if is_branch(name) {
            leaders.insert(target(instruction));
            if let Some(next) = code.get(index + 1) {
                leaders.insert(next.offset);
            }
        }
    }
    let structured = !leaders.is_empty();
    emitter.lane_stores = code
        .iter()
        .filter(|i| i.name() == Some("v_writelane_b32"))
        .filter_map(|i| match i.fields(program.wave64) {
            Fields::Valu(valu) => match valu.dst {
                Some(Operand::Vector { reg, .. }) => Some(reg),
                _ => None,
            },
            _ => None,
        })
        .collect();
    emitter.lane_branches = code.iter().any(|i| {
        matches!(
            i.name(),
            Some("s_cbranch_execz" | "s_cbranch_execnz" | "s_cbranch_vccz" | "s_cbranch_vccnz")
        )
    });
    if structured {
        emitter.line("uint pc = 0u;");
        emitter.line("uint steps = 0u;");
        emitter.line("[loop] for (;;) {");
        emitter.line("// A bound on iterations: a translation fault must not hang the GPU.");
        emitter.line(if program.stage == HwStage::Cs {
            "if (++steps > 65536u) return;"
        } else {
            "if (++steps > 65536u) return output;"
        });
        emitter.line("switch (pc) {");
        emitter.line("case 0u: {");
    }
    let finish = match program.stage {
        HwStage::Ps => "if (!exec) discard; return output;",
        HwStage::Cs => "return;",
        _ => "return output;",
    };
    // A block after an unconditional branch never runs after the instruction above it:
    // it starts with what the earlier branches into it agree on.
    let mut incoming: BTreeMap<usize, Vec<Known>> = BTreeMap::new();
    let mut falls_through = true;
    for instruction in &code {
        let name = instruction.name().unwrap_or("");
        if structured && instruction.offset != 0 && leaders.contains(&instruction.offset) {
            let edges = incoming.remove(&instruction.offset).unwrap_or_default();
            // shortcut: blocks reached by fall-through, or only by later branches, keep the
            // linear view; a full data-flow pass would cover them once loops are handled.
            if !falls_through && !edges.is_empty() {
                let (symbols, constants) = agreed_known(edges);
                emitter.symbols = symbols;
                emitter.constants = constants;
            }
            emitter.line(format!("pc = {}u; break; }}", instruction.offset));
            emitter.line(format!("case {}u: {{", instruction.offset));
        }
        falls_through = true;
        if name == "s_endpgm" {
            emitter.line(finish);
            falls_through = false;
            continue;
        }
        if is_branch(name) {
            let to = target(instruction);
            if to > instruction.offset {
                incoming.entry(to).or_default().push(emitter.known());
            }
            falls_through = name != "s_branch";
            let condition = match name {
                "s_branch" => "true",
                "s_cbranch_scc0" => "!scc",
                "s_cbranch_scc1" => "scc",
                "s_cbranch_vccz" => "vcc == 0u",
                "s_cbranch_vccnz" => "vcc != 0u",
                "s_cbranch_execz" => "!exec",
                "s_cbranch_execnz" => "exec",
                other => return unsupported(format!("{:#x}: {other}", instruction.offset)),
            };
            emitter.line(format!(
                "if ({condition}) {{ pc = {}u; break; }}",
                target(instruction)
            ));
            continue;
        }
        emitter
            .instruction(instruction)
            .map_err(|e| format!("{:#x}: {e}", instruction.offset))?;
    }
    if structured {
        emitter.line(format!("{finish} }}"));
        emitter.line(format!("default: {finish}"));
        emitter.line("}");
        emitter.line("}");
    }

    // Signature structs.
    let is_vs = program.stage == HwStage::Vs;
    let mut source = String::new();
    writeln!(
        source,
        "// Generated by unvi-shadergen from the title's GFX10 code; do not edit by hand."
    )
    .unwrap();
    source.push_str(HELPERS);
    // Types first: resource declarations name them.
    let (types, resources): (Vec<&String>, Vec<&String>) = emitter
        .declarations
        .iter()
        .partition(|d| d.starts_with("struct "));
    for declaration in types.into_iter().chain(resources) {
        source.push_str(declaration);
        source.push('\n');
    }
    if program.stage != HwStage::Cs && inputs.iter().any(|e| matches!(e.system, 0 | 1)) {
        source.push_str("struct Input {\n");
        for element in inputs {
            match element.system {
                6 | 8 => {}
                // A pixel shader may leave out the clip distances its vertex shader writes; one that
                // reads them fails at the interpolation lookup, which only finds system value 0.
                2 if program.stage == HwStage::Ps => {}
                1 => source.push_str("    float4 position : SV_Position;\n"),
                0 => writeln!(
                    source,
                    "    {} {} : {};",
                    element.hlsl_type(element.count()),
                    element.member("i"),
                    element.semantic()
                )
                .unwrap(),
                other => return unsupported(format!("input system value {other}")),
            }
        }
        source.push_str("};\n");
    }
    if program.stage != HwStage::Cs {
        source.push_str("struct Output {\n");
        for element in outputs {
            match element.system {
                1 => source.push_str("    float4 position : SV_Position;\n"),
                64 => writeln!(
                    source,
                    "    float{} target{} : SV_Target{};",
                    element.width(),
                    element.index,
                    element.index
                )
                .unwrap(),
                0 => writeln!(
                    source,
                    "    {} {} : {};",
                    element.hlsl_type(element.count()),
                    element.member("o"),
                    element.semantic()
                )
                .unwrap(),
                other => return unsupported(format!("output system value {other}")),
            }
        }
        source.push_str("};\n");
    }
    let has_input = inputs.iter().any(|e| matches!(e.system, 0 | 1));
    let mut parameters = Vec::new();
    if has_input {
        parameters.push("Input input".to_string());
    }
    if is_vs && inputs.iter().any(|e| e.system == 6) {
        parameters.push("uint vertexId : SV_VertexID".into());
    }
    if is_vs && inputs.iter().any(|e| e.system == 8) {
        parameters.push("uint instanceId : SV_InstanceID".into());
    }
    if let StageIo::Cs(io) = &program.io {
        let [x, y, z] = io.threads;
        writeln!(
            source,
            "[numthreads({x}, {y}, {z})]\nvoid {entry}(uint3 groupId : SV_GroupID, uint3 local : SV_GroupThreadID) {{"
        )
        .unwrap();
        source.push_str("    uint s[128];\n    uint v[256];\n    uint vcc = 0u;\n    bool scc = false;\n    bool exec = true;\n    [unroll] for (uint r = 0; r < 128; r++) s[r] = 0u;\n");
        source.push_str(&emitter.prologue);
        source.push_str(&emitter.body);
        source.push_str("}\n");
        return Ok((source, emitter.uses_heap));
    }
    writeln!(source, "Output {entry}({}) {{", parameters.join(", ")).unwrap();
    source.push_str("    uint s[128];\n    uint v[256];\n    uint vcc = 0u;\n    bool scc = false;\n    bool exec = true;\n    Output output = (Output)0;\n    [unroll] for (uint r = 0; r < 128; r++) s[r] = 0u;\n");
    source.push_str(&emitter.prologue);
    source.push_str(&emitter.body);
    source.push_str("    return output;\n}\n");
    Ok((source, emitter.uses_heap))
}

#[cfg(test)]
mod tests {
    use super::sdwa_select;

    #[test]
    fn sdwa_selects_bytes_and_words() {
        let v = || "v[1]".to_owned();
        assert_eq!(sdwa_select(v(), 6, false).unwrap(), "v[1]");
        assert_eq!(
            sdwa_select(v(), 2, false).unwrap(),
            "((v[1] >> 16u) & 0xffu)"
        );
        assert_eq!(
            sdwa_select(v(), 5, false).unwrap(),
            "((v[1] >> 16u) & 0xffffu)"
        );
        assert_eq!(
            sdwa_select(v(), 4, true).unwrap(),
            "asuint(asint(v[1] << 16u) >> 16u)"
        );
        assert_eq!(
            sdwa_select(v(), 1, true).unwrap(),
            "asuint(asint(v[1] << 16u) >> 24u)"
        );
        assert!(sdwa_select(v(), 7, false).is_err());
    }

    /// A title VS indexes a cbuffer array with `buffer_load_dwordx4 idxen` into the
    /// same register as its index: 16-byte rows, index read before it is overwritten.
    #[test]
    fn constant_buffer_index_reads_rows_before_overwriting_the_index() {
        use victory_shader::native::{RootParam, UsedResource};
        use victory_shader::{HwStage, NativeProgram, ResourceType, RootType};
        let words = [
            0xf408_0004u32,
            0xfa00_0080, // s_load_dwordx4 s[0:3], s[8:9], 0x80
            0xe038_2000,
            0x8000_0606, // buffer_load_dwordx4 v[6:9], v6, s[0:3], 0 idxen
            0xbf81_0000, // s_endpgm
        ];
        let program = NativeProgram {
            stage: HwStage::Vs,
            wave64: true,
            vgprs: 16,
            layout: vec![RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 8,
                slot: 0,
            }],
            used: vec![UsedResource {
                kind: ResourceType::Cbv,
                root: RootType::Table,
                table_offset_dwords: 32,
                lower_bound: 2,
                stride: 0,
                dwords: 4,
                user_data: 8,
                slot: 0,
            }],
            io: victory_shader::native::StageIo::Vs {
                inputs: vec![],
                outputs: vec![],
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let (source, _) =
            super::translate(&program, &mut Vec::new(), &[], &[], &[], "Main").unwrap();
        let at = source.find("uint at = (v[6] * 16u").expect(&source);
        let first = source
            .find("v[6] = cb0_4[((at + 0u)) >> 4]")
            .expect(&source);
        assert!(
            at < first && source.contains("v[9] = cb0_4[((at + 12u)) >> 4]"),
            "{source}"
        );
    }

    /// `v_fma_mix_f32 v1, -sel_hi(v2), s3, abs(v4)`: the encoding VIctory's decoder test checks.
    #[test]
    fn fma_mix_reads_f16_halves_and_modifiers() {
        use victory_shader::{HwStage, NativeProgram};
        let words = [0xcc20_0c01u32, 0x2c10_0702, 0xbf81_0000];
        let program = NativeProgram {
            stage: HwStage::Vs,
            wave64: true,
            vgprs: 8,
            layout: vec![],
            used: vec![],
            io: victory_shader::native::StageIo::Vs {
                inputs: vec![],
                outputs: vec![],
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let (source, _) =
            super::translate(&program, &mut Vec::new(), &[], &[], &[], "Main").unwrap();
        assert!(
            source.contains(
                "v[1] = asuint(mad((-f16tof32((v[2]) >> 16)), asfloat(s[3]), abs(asfloat(v[4]))));"
            ),
            "{source}"
        );
    }

    /// Scalars spilled into lanes of one VGPR come back from the same lane; a whole-wave
    /// read of that VGPR is refused, since its value differs per lane.
    fn lane_program(words: &[u32]) -> victory_shader::NativeProgram {
        use victory_shader::{HwStage, NativeProgram};
        NativeProgram {
            stage: HwStage::Vs,
            wave64: true,
            vgprs: 8,
            layout: vec![],
            used: vec![],
            io: victory_shader::native::StageIo::Vs {
                inputs: vec![],
                outputs: vec![],
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        }
    }

    #[test]
    fn blocks_start_with_what_every_edge_agrees_on() {
        let edge = |table: u8, value: u32| -> super::Known {
            (
                [(0u8, super::Symbol::Table(table))].into_iter().collect(),
                [(9u8, value), (10u8, 1)].into_iter().collect(),
            )
        };
        let (symbols, constants) = super::agreed_known(vec![edge(1, 4), edge(1, 5)]);
        assert!(symbols.get(&0) == Some(&super::Symbol::Table(1)));
        assert_eq!(constants.get(&9), None);
        assert_eq!(constants.get(&10), Some(&1));
        let (symbols, _) = super::agreed_known(vec![edge(1, 4), edge(2, 4)]);
        assert!(symbols.is_empty());
        assert!(super::agreed_known(vec![]).0.is_empty());
    }

    #[test]
    fn spilled_lanes_are_variables_of_their_own() {
        let words = [
            0xd761_0005u32,
            3 | 130 << 9, // v_writelane_b32 v5, s3, 2
            0xd761_0005,
            4 | 131 << 9, // v_writelane_b32 v5, s4, 3
            0xd760_0007,
            (256 + 5) | 130 << 9, // v_readlane_b32 s7, v5, 2
            0xbf81_0000,          // s_endpgm
        ];
        let (source, _) = super::translate(
            &lane_program(&words),
            &mut Vec::new(),
            &[],
            &[],
            &[],
            "Main",
        )
        .unwrap();
        assert!(source.contains("lane5_2 = s[3];"), "{source}");
        assert!(source.contains("lane5_3 = s[4];"), "{source}");
        assert!(source.contains("s[7] = lane5_2;"), "{source}");
        // v_mov_b32 v1, v5 reads every lane of v5.
        let whole = [0xd761_0005u32, 3 | 130 << 9, 0x7e02_0305, 0xbf81_0000];
        assert!(
            super::translate(
                &lane_program(&whole),
                &mut Vec::new(),
                &[],
                &[],
                &[],
                "Main"
            )
            .is_err()
        );
    }
}
