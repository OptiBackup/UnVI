//! Title shaders rewritten as HLSL by `tools/unvi-shadergen`, compiled to DXIL,
//! and loaded from the `shaders` folder beside the game (or `UNVI_SHADERS_DIR`).
//!
//! `index.tsv` lists the inline samplers (`S`, or `C` for comparison samplers,
//! four hex words, in register order) and the programs (`P`, stage, title length, title fnv1a64, DXIL file).
//! Regenerate the folder with the tool rather than editing it. Hand-written
//! replacements are consulted first.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::fingerprint;

#[derive(Debug, Default)]
struct Table {
    samplers: Vec<[u32; 4]>,
    /// Per sampler: whether programs compare with it.
    compares: Vec<bool>,
    /// Stage, title length, title fnv1a64, DXIL, file name in `index.tsv`.
    programs: Vec<(u32, usize, u64, Vec<u8>, String)>,
    /// Geometry programs completing rectangle lists, by the vertex program's code.
    rectangles: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Table {
    fn load(dir: &Path) -> Result<Table, String> {
        let index = dir.join("index.tsv");
        let text =
            std::fs::read_to_string(&index).map_err(|e| format!("{}: {e}", index.display()))?;
        let mut table = Table::default();
        let mut files: std::collections::HashMap<String, usize> = Default::default();
        for (at, line) in text.lines().enumerate() {
            let invalid = || format!("{}:{}: invalid record", index.display(), at + 1);
            let fields: Vec<&str> = line.split('\t').collect();
            match fields.as_slice() {
                [kind @ ("S" | "C"), words @ ..] if words.len() == 4 => {
                    let mut sampler = [0; 4];
                    for (word, field) in sampler.iter_mut().zip(words) {
                        *word = u32::from_str_radix(field, 16).map_err(|_| invalid())?;
                    }
                    table.samplers.push(sampler);
                    table.compares.push(*kind == "C");
                }
                ["P", stage, length, fnv, file] => {
                    let stage: u32 = stage.parse().map_err(|_| invalid())?;
                    let length: usize = length.parse().map_err(|_| invalid())?;
                    let fnv = u64::from_str_radix(fnv, 16).map_err(|_| invalid())?;
                    if !matches!(stage, 1 | 2 | 6)
                        || file.contains(['/', '\\', ':'])
                        || file.contains("..")
                    {
                        return Err(invalid());
                    }
                    let path = dir.join(file);
                    let code =
                        std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                    // D3D12 checks the container hash itself; this only rejects foreign files.
                    if !code.starts_with(b"DXBC") || code.windows(4).any(|part| part == b"XDAT") {
                        return Err(format!("{}: not a native DXIL container", path.display()));
                    }
                    files.insert(file.to_string(), table.programs.len());
                    table
                        .programs
                        .push((stage, length, fnv, code, file.to_string()));
                }
                ["G", vertex, geometry] => {
                    if geometry.contains(['/', '\\', ':']) || geometry.contains("..") {
                        return Err(invalid());
                    }
                    let program = *files.get(*vertex).ok_or_else(invalid)?;
                    let path = dir.join(geometry);
                    let code =
                        std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                    if !code.starts_with(b"DXBC") {
                        return Err(format!("{}: not a native DXIL container", path.display()));
                    }
                    table
                        .rectangles
                        .push((table.programs[program].3.clone(), code));
                }
                _ => return Err(invalid()),
            }
        }
        Ok(table)
    }
}

fn shader_dir() -> Option<PathBuf> {
    std::env::var_os("UNVI_SHADERS_DIR")
        .map(PathBuf::from)
        .or_else(|| Some(std::env::current_exe().ok()?.with_file_name("shaders")))
}

fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| {
        let Some(dir) = shader_dir() else {
            return Table::default();
        };
        match Table::load(&dir) {
            Ok(table) => {
                tracing::info!(dir = %dir.display(), programs = table.programs.len(), samplers = table.samplers.len(), "native shaders loaded");
                table
            }
            Err(error) => {
                tracing::error!(%error, "native shader folder unavailable; title shaders have no replacement");
                Table::default()
            }
        }
    })
}

/// Inline sampler words of the generated programs: entry n is `s{n}` in space 400.
pub fn inline_samplers() -> &'static [[u32; 4]] {
    &table().samplers
}

/// The generated geometry program completing rectangle lists for a generated vertex program.
pub fn rectangle_geometry(vertex: &[u8]) -> Option<&'static [u8]> {
    table()
        .rectangles
        .iter()
        .find(|(code, _)| code.as_slice() == vertex)
        .map(|(_, geometry)| geometry.as_slice())
}

/// Per inline sampler: whether it is a comparison sampler.
pub fn inline_sampler_compares() -> &'static [bool] {
    &table().compares
}

/// The generated program for a title shader of `stage` (1 vertex, 2 pixel, 6 compute).
fn program(stage: u32, bytecode: &[u8]) -> Option<&'static [u8]> {
    let id = fingerprint(bytecode);
    table()
        .programs
        .iter()
        .find(|(s, length, fnv, ..)| *s == stage && *length == id.length && *fnv == id.fnv1a64)
        .map(|(_, _, _, code, _)| code.as_slice())
}

/// Diagnostic: `UNVI_GENERATED_PS=lo-hi[,lo-hi...]` limits generated pixel programs to
/// those fnv1a64 ranges of the title shader, to bisect a faulting pass.
fn pixel_allowed(bytecode: &[u8]) -> bool {
    static RANGES: std::sync::OnceLock<Option<Vec<(u64, u64)>>> = std::sync::OnceLock::new();
    let ranges = RANGES.get_or_init(|| {
        let text = std::env::var("UNVI_GENERATED_PS").ok()?;
        text.split(',')
            .map(|range| {
                let (lo, hi) = range.split_once('-')?;
                Some((
                    u64::from_str_radix(lo, 16).ok()?,
                    u64::from_str_radix(hi, 16).ok()?,
                ))
            })
            .collect()
    });
    let fnv = fingerprint(bytecode).fnv1a64;
    ranges
        .as_ref()
        .is_none_or(|ranges| ranges.iter().any(|&(lo, hi)| (lo..=hi).contains(&fnv)))
}

pub fn replacement(vertex: &[u8], pixel: &[u8]) -> Option<(&'static [u8], &'static [u8])> {
    if !pixel_allowed(pixel) {
        return None;
    }
    Some((program(1, vertex)?, program(2, pixel)?))
}

/// The generated program for a title compute shader.
pub fn compute(bytecode: &[u8]) -> Option<&'static [u8]> {
    program(6, bytecode)
}

/// The `index.tsv` file names holding this DXIL; distinct sources can compile alike.
pub fn file_names(code: &[u8]) -> impl Iterator<Item = &'static str> {
    table()
        .programs
        .iter()
        .filter(move |(.., program, _)| program.as_slice() == code)
        .map(|(.., file)| file.as_str())
}

pub fn is_program_pair(vertex: &[u8], pixel: &[u8]) -> bool {
    let generated = |stage, code: &[u8]| {
        table()
            .programs
            .iter()
            .any(|(s, _, _, program, _)| *s == stage && program.as_slice() == code)
    };
    generated(1, vertex) && generated(2, pixel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs a generated shaders folder in UNVI_SHADERS_DIR"]
    fn generated_folder_holds_native_dxil() {
        let table = Table::load(&shader_dir().unwrap()).unwrap();
        assert!(!table.programs.is_empty());
        assert!(table.samplers.len() >= 2);
        // RAGE's linear and point samplers come first, as root_slots documents.
        assert_eq!(table.samplers[0], [0x92, 0xc0_0000, 0x1450_0000, 0]);
        assert_eq!(table.samplers[1], [0x92, 0xc0_0000, 0x1400_0000, 0]);
    }

    #[test]
    fn foreign_or_escaping_entries_are_rejected() {
        let dir = std::env::temp_dir().join(format!("unvi-shaders-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.dxil"), b"XDATnot dxil").unwrap();
        for index in [
            "P\t1\t4\t0\ta.dxil\n",
            "P\t1\t4\t0\t..\\a.dxil\n",
            "P\t3\t4\t0\ta.dxil\n",
            "S\t1\t2\n",
        ] {
            std::fs::write(dir.join("index.tsv"), index).unwrap();
            assert!(Table::load(&dir).is_err(), "{index}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unknown_shaders_have_no_replacement() {
        assert!(replacement(&[0; 1016], &[0; 1088]).is_none());
    }
}
