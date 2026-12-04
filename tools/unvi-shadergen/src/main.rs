//! Rewrites the captured title shaders as native HLSL, compiles them with DXC
//! and writes the lookup table `unvi-shaders` selects replacements from.
//!
//! Usage: unvi-shadergen <capture dir> <output dir> [dxc.exe]
//! The output dir receives `<id>.hlsl`, `<id>.dxil`, `index.tsv` and `report.txt`.
//! `index.tsv` lists inline samplers (`S`, or `C` for comparison samplers, four words,
//! in register order) and
//! programs (`P`, stage, title length, title fnv1a64, DXIL file) and the geometry program
//! completing rectangle lists for a vertex program (`G`, vertex DXIL file, geometry DXIL
//! file); unvi.dll loads
//! it from the `shaders` folder beside the game.

mod rectangle;
mod signature;
mod translate;

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::PathBuf;
use std::process::Command;

use victory_shader::{Container, FourCC, HwStage, NativeProgram, native_programs};

struct Captured {
    stage: u32,
    length: usize,
    fnv: u64,
    bytes: Vec<u8>,
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01B3)
    })
}

fn program(bytes: &[u8], stage: u32) -> Option<NativeProgram> {
    let container = Container::parse(bytes).ok()?;
    let part = container.part(FourCC(*b"DXIL"))?;
    let want = match stage {
        1 => HwStage::Vs,
        2 => HwStage::Ps,
        _ => HwStage::Cs,
    };
    native_programs(part.data)
        .ok()?
        .into_iter()
        .find(|p| p.stage == want)
}

/// Same code, I/O, resource use and signatures: one native program serves all.
fn group_key(bytes: &[u8], program: &NativeProgram) -> String {
    let used: Vec<String> = program
        .used
        .iter()
        .map(|u| {
            format!(
                "{:?}/{:?}/{}/{}/{}/{}",
                u.kind, u.root, u.table_offset_dwords, u.stride, u.dwords, u.slot
            )
        })
        .collect();
    let layout: Vec<String> = program
        .layout
        .iter()
        .map(|p| {
            format!(
                "{:?}/{}/{}/{}/{}",
                p.root, p.table_offset_dwords, p.sgprs, p.user_data, p.slot
            )
        })
        .collect();
    let names = |fourcc: &[u8; 4]| -> String {
        signature::elements(bytes, fourcc)
            .iter()
            .map(|e| {
                format!(
                    "{}{}:{}:{}:{}:{}",
                    e.name, e.index, e.system, e.component, e.register, e.mask
                )
            })
            .collect::<Vec<_>>()
            .join(",")
    };
    format!(
        "{:x}|{:?}|{}|{}|{}|{}|{}",
        fnv1a(&program.code),
        program.io,
        used.join(","),
        layout.join(","),
        program.wave64,
        names(b"ISG1"),
        names(b"OSG1")
    )
}

/// `slot_types.txt` (from `slot_types.py`): each shader's table slot registers.
fn slot_bindings(path: &std::path::Path) -> BTreeMap<String, Vec<Option<translate::Binding>>> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    text.lines()
        .filter_map(|line| {
            let (key, slots) = line.split_once(' ')?;
            let slots = slots
                .split(' ')
                .map(|slot| {
                    let (kind, rest) = slot.split_at(1);
                    let (register, space) = rest.split_once(':')?;
                    Some((
                        kind.chars().next()?,
                        register.parse().ok()?,
                        space.parse().ok()?,
                    ))
                })
                .collect();
            Some((key.to_string(), slots))
        })
        .collect()
}

/// The slot registers every member of a group agrees on.
fn agreed(
    members: &[Captured],
    bindings: &BTreeMap<String, Vec<Option<translate::Binding>>>,
) -> Vec<Option<translate::Binding>> {
    let mut slots: Option<Vec<Option<translate::Binding>>> = None;
    for member in members {
        let key = format!("{}-{}-{:016x}", member.stage, member.length, member.fnv);
        let Some(mine) = bindings.get(&key) else {
            continue;
        };
        slots = Some(match slots {
            None => mine.clone(),
            Some(known) => (0..known.len().max(mine.len()))
                .map(|i| {
                    match (
                        known.get(i).copied().flatten(),
                        mine.get(i).copied().flatten(),
                    ) {
                        (Some(a), Some(b)) if a == b => Some(a),
                        (Some(a), None) if i >= mine.len() => Some(a),
                        (None, Some(b)) if i >= known.len() => Some(b),
                        _ => None,
                    }
                })
                .collect(),
        });
    }
    slots.unwrap_or_default()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (capture, output) = (PathBuf::from(&args[1]), PathBuf::from(&args[2]));
    let dxc = args.get(3).cloned().unwrap_or_else(|| {
        r"C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64\dxc.exe".into()
    });
    std::fs::create_dir_all(&output).unwrap();
    let bindings = slot_bindings(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("slot_types.txt"));

    let mut groups: BTreeMap<String, Vec<Captured>> = BTreeMap::new();
    for entry in std::fs::read_dir(&capture).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        let parts: Vec<&str> = name.split('-').collect();
        let [stage, length, fnv] = parts[..] else {
            continue;
        };
        let stage: u32 = stage.parse().unwrap();
        if !matches!(stage, 1 | 2 | 6) {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        let Some(program) = program(&bytes, stage) else {
            continue;
        };
        let key = format!("{stage}|{}", group_key(&bytes, &program));
        groups.entry(key).or_default().push(Captured {
            stage,
            length: length.parse().unwrap(),
            fnv: u64::from_str_radix(fnv, 16).unwrap(),
            bytes,
        });
    }

    let mut rows = Vec::new();
    // RAGE's two common inline samplers first, as `root_slots` documents them.
    let mut samplers: Vec<([u32; 4], bool)> = vec![
        ([0x92, 0x00c0_0000, 0x1450_0000, 0], false),
        ([0x92, 0x00c0_0000, 0x1400_0000, 0], false),
    ];
    let mut report = String::new();
    let (mut generated, mut refused, mut rejected) = (0, 0, 0);
    let mut compiled_geometry: BTreeMap<String, bool> = BTreeMap::new();
    let mut geometry_rows = Vec::new();
    let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
    for (key, members) in &groups {
        let first = &members[0];
        let program = program(&first.bytes, first.stage).unwrap();
        let inputs = signature::elements(&first.bytes, b"ISG1");
        let outputs = signature::elements(&first.bytes, b"OSG1");
        let stage = match first.stage {
            1 => "vs",
            2 => "ps",
            _ => "cs",
        };
        let id = format!("{stage}_{:016x}", fnv1a(key.as_bytes()));
        let slots = agreed(members, &bindings);
        let (source, heap) = match translate::translate(
            &program,
            &mut samplers,
            &slots,
            &inputs,
            &outputs,
            "Main",
        ) {
            Ok(result) => result,
            Err(reason) => {
                refused += members.len();
                let short = reason.split(": ").last().unwrap_or(&reason).to_string();
                *reasons.entry(short).or_default() += members.len();
                // Diagnostic: UNVI_SHADERGEN_DUMP=<id> lists a refused program's instructions.
                if std::env::var("UNVI_SHADERGEN_DUMP").is_ok_and(|dump| dump == id) {
                    for i in victory_shader::gfx10::decode(&program.code).unwrap_or_default() {
                        eprintln!(
                            "{:#06x} {:?} {:?}",
                            i.offset,
                            i.name(),
                            i.fields(program.wave64)
                        );
                    }
                }
                let wave = if program.wave64 { ", wave64" } else { "" };
                writeln!(
                    report,
                    "refused {id} ({} shaders{wave}): {reason}",
                    members.len()
                )
                .unwrap();
                continue;
            }
        };
        let hlsl = output.join(format!("{id}.hlsl"));
        let dxil = output.join(format!("{id}.dxil"));
        std::fs::write(&hlsl, source).unwrap();
        let profile = format!("{stage}_6_{}", if heap { 6 } else { 0 });
        let compiled = Command::new(&dxc)
            .args(["-nologo", "-T", &profile, "-E", "Main", "-O3", "-Fo"])
            .arg(&dxil)
            .arg(&hlsl)
            .output()
            .unwrap();
        if !compiled.status.success() {
            rejected += members.len();
            let error = String::from_utf8_lossy(&compiled.stderr);
            let line = error.lines().find(|l| l.contains("error")).unwrap_or("");
            writeln!(report, "dxc rejected {id}: {line}").unwrap();
            let _ = std::fs::remove_file(&dxil);
            continue;
        }
        generated += members.len();
        if let Some(geometry) = (stage == "vs")
            .then(|| rectangle::geometry(&outputs))
            .flatten()
        {
            let gs = format!("gs_{:016x}", fnv1a(geometry.as_bytes()));
            let ready = *compiled_geometry.entry(gs.clone()).or_insert_with(|| {
                let hlsl = output.join(format!("{gs}.hlsl"));
                std::fs::write(&hlsl, &geometry).unwrap();
                let status = Command::new(&dxc)
                    .args(["-nologo", "-T", "gs_6_0", "-E", "Main", "-O3", "-Fo"])
                    .arg(output.join(format!("{gs}.dxil")))
                    .arg(&hlsl)
                    .output()
                    .unwrap();
                if !status.status.success() {
                    writeln!(report, "dxc rejected {gs} (rectangle geometry for {id})").unwrap();
                }
                status.status.success()
            });
            if ready {
                geometry_rows.push(format!("G	{id}.dxil	{gs}.dxil"));
            }
        }
        for member in members {
            rows.push(format!(
                "P	{}	{}	{:016x}	{id}.dxil",
                member.stage, member.length, member.fnv
            ));
        }
    }
    rows.sort();
    let mut index = String::new();
    for (w, compare) in &samplers {
        let kind = if *compare { 'C' } else { 'S' };
        writeln!(index, "{kind}	{:x}	{:x}	{:x}	{:x}", w[0], w[1], w[2], w[3]).unwrap();
    }
    for row in &rows {
        writeln!(index, "{row}").unwrap();
    }
    for row in &geometry_rows {
        writeln!(index, "{row}").unwrap();
    }
    std::fs::write(output.join("index.tsv"), index).unwrap();
    let mut summary = format!(
        "generated {generated}, refused {refused}, rejected by dxc {rejected}, groups {}\n",
        groups.len()
    );
    let mut sorted: Vec<_> = reasons.into_iter().collect();
    sorted.sort_by(|a, b| b.1.cmp(&a.1));
    for (reason, count) in sorted.iter().take(40) {
        writeln!(summary, "{count:5} {reason}").unwrap();
    }
    std::fs::write(output.join("report.txt"), format!("{summary}\n{report}")).unwrap();
    print!("{summary}");
}
