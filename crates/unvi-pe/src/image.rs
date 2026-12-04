//! Read-only view of a PE32+ x86-64 image, built on the `object` crate.
//! The import writer and its reversal journal live in `lib.rs`.

use object::LittleEndian as LE;
use object::Object;
use object::pe::{self, ImageNtHeaders64, ImageTlsDirectory64};
use object::read::pe::{
    ImageNtHeaders, ImageOptionalHeader, Import, ImportThunkList, PeFile64, SectionTable,
};
use object::read::{ExportFlags, ExportTarget, NameOrOrdinal};

use crate::{MACHINE_AMD64, PeError};

/// The image metadata the patcher reports and plans with.
#[derive(Debug, Clone)]
pub struct ImageInfo {
    pub machine: u16,
    /// `IMAGE_FILE_HEADER::Characteristics`.
    pub characteristics: u16,
    pub timestamp: u32,
    pub subsystem: u16,
    /// `IMAGE_OPTIONAL_HEADER64::DllCharacteristics`.
    pub dll_characteristics: u16,
    pub image_base: u64,
    pub size_of_image: u32,
    pub entry_rva: u32,
    pub stack_reserve: u64,
    pub stack_commit: u64,
    pub sections: Vec<SectionInfo>,
    pub imports: Vec<ImportModule>,
    pub delay_imports: Vec<ImportModule>,
    pub exports: Vec<ExportInfo>,
    pub tls: Option<TlsInfo>,
    pub has_relocations: bool,
    pub has_exception_table: bool,
    pub has_load_config: bool,
    pub codeview: Option<CodeViewInfo>,
}

#[derive(Debug, Clone)]
pub struct SectionInfo {
    pub name: String,
    pub rva: u32,
    pub virtual_size: u32,
    pub file_offset: u32,
    pub file_size: u32,
    pub characteristics: u32,
}

/// One imported DLL and the functions taken from it.
#[derive(Debug, Clone)]
pub struct ImportModule {
    /// DLL name exactly as written in the image (case preserved).
    pub dll: String,
    pub entries: Vec<ImportEntry>,
}

#[derive(Debug, Clone)]
pub struct ImportEntry {
    pub symbol: ImportSymbol,
    /// RVA of the 8-byte IAT slot the loader fills in.
    pub iat_slot_rva: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ImportSymbol {
    Name { hint: u16, name: String },
    Ordinal(u16),
}

impl std::fmt::Display for ImportSymbol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportSymbol::Name { name, .. } => f.write_str(name),
            ImportSymbol::Ordinal(ordinal) => write!(f, "#{ordinal}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExportInfo {
    pub name: Option<String>,
    pub ordinal: u16,
    /// `None` for forwarded exports.
    pub rva: Option<u32>,
    /// `"dll.name"` or `"dll.#ordinal"` for forwarded exports.
    pub forward: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TlsInfo {
    /// RVA of `IMAGE_TLS_DIRECTORY64`.
    pub directory_rva: u32,
    /// VA (at the preferred base) of the callback array, 0 if none.
    pub callbacks_va: u64,
    /// Callback RVAs, in call order.
    pub callback_rvas: Vec<u32>,
}

/// CodeView (RSDS) record: identifies the exact build that produced an image.
#[derive(Debug, Clone)]
pub struct CodeViewInfo {
    pub pdb_path: String,
    pub guid: [u8; 16],
    pub age: u32,
}

impl CodeViewInfo {
    /// Symbol-server key: the GUID in its textual field order, then the age.
    pub fn symbol_key(&self) -> String {
        let g = &self.guid;
        let data1 = u32::from_le_bytes([g[0], g[1], g[2], g[3]]);
        let data2 = u16::from_le_bytes([g[4], g[5]]);
        let data3 = u16::from_le_bytes([g[6], g[7]]);
        let data4: String = g[8..].iter().map(|b| format!("{b:02X}")).collect();
        format!("{data1:08X}{data2:04X}{data3:04X}{data4}{:X}", self.age)
    }
}

/// Bounds the TLS callback walk on images whose array has no terminator.
const MAX_TLS_CALLBACKS: usize = 1024;

impl ImageInfo {
    /// Parses a complete PE32+ x86-64 image from its file bytes.
    pub fn parse(data: &[u8]) -> Result<Self, PeError> {
        let kind = object::FileKind::parse(data)?;
        if kind != object::FileKind::Pe64 {
            return Err(PeError::Unsupported(format!(
                "expected PE32+, found {kind:?}"
            )));
        }
        let file = PeFile64::parse(data)?;
        let file_header = file.nt_headers().file_header();
        let optional = file.nt_headers().optional_header();

        let machine = file_header.machine.get(LE).0;
        if machine != MACHINE_AMD64 {
            return Err(PeError::Unsupported(format!(
                "machine 0x{machine:04x} is not AMD64"
            )));
        }
        let characteristics = file_header.characteristics.get(LE).0;
        let size_of_image = optional.size_of_image();
        let image_base = optional.image_base();

        let sections = read_sections(file.section_table(), data.len())?;
        let has_directory = |index: usize| {
            file.data_directory(index)
                .is_some_and(|d| d.virtual_address.get(LE) != 0 && d.size.get(LE) != 0)
        };

        Ok(ImageInfo {
            machine,
            characteristics,
            timestamp: file_header.time_date_stamp.get(LE),
            subsystem: optional.subsystem().0,
            dll_characteristics: optional.dll_characteristics().0,
            image_base,
            size_of_image,
            entry_rva: optional.address_of_entry_point(),
            stack_reserve: optional.size_of_stack_reserve(),
            stack_commit: optional.size_of_stack_commit(),
            sections,
            imports: read_imports(&file, size_of_image)?,
            delay_imports: read_delay_imports(&file, size_of_image)?,
            exports: read_exports(&file, image_base)?,
            tls: read_tls(&file, data, image_base)?,
            has_relocations: has_directory(pe::IMAGE_DIRECTORY_ENTRY_BASERELOC)
                && characteristics & pe::IMAGE_FILE_RELOCS_STRIPPED.0 == 0,
            has_exception_table: has_directory(pe::IMAGE_DIRECTORY_ENTRY_EXCEPTION),
            has_load_config: has_directory(pe::IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG),
            codeview: file.pdb_info()?.map(|cv| CodeViewInfo {
                pdb_path: lossy(cv.path()),
                guid: cv.guid(),
                age: cv.age(),
            }),
        })
    }

    pub fn is_dll(&self) -> bool {
        self.characteristics & pe::IMAGE_FILE_DLL.0 != 0
    }

    /// Maps an RVA to an offset in the file, if it is backed by file data.
    pub fn rva_to_file_offset(&self, rva: u32) -> Option<u32> {
        self.sections.iter().find_map(|section| {
            let delta = rva.checked_sub(section.rva)?;
            // Raw data padded past the virtual size is not part of the section in memory.
            let mapped = match section.virtual_size {
                0 => section.file_size,
                virtual_size => virtual_size.min(section.file_size),
            };
            if delta >= mapped {
                return None;
            }
            // Header values are untrusted: an offset near 4 GiB overflows.
            section.file_offset.checked_add(delta)
        })
    }

    pub fn import_count(&self) -> usize {
        self.imports.iter().map(|module| module.entries.len()).sum()
    }

    pub fn subsystem_name(&self) -> &'static str {
        match pe::Subsystem(self.subsystem) {
            pe::IMAGE_SUBSYSTEM_WINDOWS_GUI => "windows-gui",
            pe::IMAGE_SUBSYSTEM_WINDOWS_CUI => "windows-cui",
            pe::IMAGE_SUBSYSTEM_XBOX => "xbox",
            pe::IMAGE_SUBSYSTEM_XBOX_CODE_CATALOG => "xbox-code-catalog",
            _ => "other",
        }
    }
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Reads the section headers and rejects raw data that runs past the file.
fn read_sections(table: SectionTable<'_>, file_len: usize) -> Result<Vec<SectionInfo>, PeError> {
    table
        .iter()
        .map(|header| {
            let section = SectionInfo {
                name: lossy(header.raw_name()),
                rva: header.virtual_address.get(LE),
                virtual_size: header.virtual_size.get(LE),
                file_offset: header.pointer_to_raw_data.get(LE),
                file_size: header.size_of_raw_data.get(LE),
                characteristics: header.characteristics.get(LE).0,
            };
            let end = u64::from(section.file_offset) + u64::from(section.file_size);
            if section.file_size != 0 && end > file_len as u64 {
                return Err(PeError::Malformed(format!(
                    "section '{}' extends beyond file bounds",
                    section.name
                )));
            }
            Ok(section)
        })
        .collect()
}

fn read_imports(file: &PeFile64<'_>, size_of_image: u32) -> Result<Vec<ImportModule>, PeError> {
    let Some(table) = file.import_table()? else {
        return Ok(Vec::new());
    };
    let mut modules = Vec::new();
    let mut descriptors = table.descriptors()?;
    while let Some(descriptor) = descriptors.next()? {
        let iat_rva = descriptor.first_thunk.get(LE);
        // Old linkers leave the name table empty and keep names only in the IAT.
        let names_rva = match descriptor.original_first_thunk.get(LE) {
            0 => iat_rva,
            rva => rva,
        };
        modules.push(ImportModule {
            dll: lossy(table.name(descriptor.name.get(LE))?),
            entries: pair_with_iat(table.thunks(names_rva)?, iat_rva, size_of_image, |thunk| {
                table.import::<ImageNtHeaders64>(thunk)
            })?,
        });
    }
    Ok(modules)
}

fn read_delay_imports(
    file: &PeFile64<'_>,
    size_of_image: u32,
) -> Result<Vec<ImportModule>, PeError> {
    let Some(table) = file.delay_load_import_table()? else {
        return Ok(Vec::new());
    };
    let mut modules = Vec::new();
    let mut descriptors = table.descriptors()?;
    while let Some(descriptor) = descriptors.next()? {
        let names_rva = descriptor.import_name_table_rva.get(LE);
        modules.push(ImportModule {
            dll: lossy(table.name(descriptor.dll_name_rva.get(LE))?),
            entries: pair_with_iat(
                table.thunks(names_rva)?,
                descriptor.import_address_table_rva.get(LE),
                size_of_image,
                |thunk| table.import::<ImageNtHeaders64>(thunk),
            )?,
        });
    }
    Ok(modules)
}

/// Pairs each name-table thunk with its IAT slot. `object` does not check the
/// IAT RVA, so every slot is checked to lie inside the image here.
fn pair_with_iat<'data>(
    mut thunks: ImportThunkList<'data>,
    iat_rva: u32,
    size_of_image: u32,
    resolve: impl Fn(pe::ImageThunkData64) -> object::read::Result<Import<'data>>,
) -> Result<Vec<ImportEntry>, PeError> {
    let mut entries = Vec::new();
    while let Some(thunk) = thunks.next::<ImageNtHeaders64>()? {
        let slot = u64::from(iat_rva) + 8 * entries.len() as u64;
        if slot + 8 > u64::from(size_of_image) {
            return Err(PeError::Malformed(format!(
                "IAT at {iat_rva:#x} runs outside the image"
            )));
        }
        let symbol = match resolve(thunk)? {
            Import::Ordinal(ordinal) => ImportSymbol::Ordinal(ordinal),
            Import::Name(hint, name) => ImportSymbol::Name {
                hint,
                name: lossy(name),
            },
        };
        entries.push(ImportEntry {
            symbol,
            iat_slot_rva: slot as u32,
        });
    }
    Ok(entries)
}

/// Uses the generic export iterator: it yields every name of an ordinal,
/// while the PE-specific table keeps only the last name of each slot.
fn read_exports(file: &PeFile64<'_>, image_base: u64) -> Result<Vec<ExportInfo>, PeError> {
    let exports = file
        .exports()
        .map_err(|e| PeError::Malformed(format!("export table: {e}")))?;
    exports
        .map(|export| {
            let export = export.map_err(|e| PeError::Malformed(format!("export: {e}")))?;
            let ordinal = match export.flags() {
                ExportFlags::Pe { ordinal } => ordinal.0,
                _ => 0,
            };
            let name = match export.name() {
                NameOrOrdinal::Name(name) => Some(lossy(name)),
                NameOrOrdinal::Ordinal(_) => None,
            };
            let (rva, forward) = match export.target() {
                // The generic iterator reports addresses at the image base.
                ExportTarget::Address { address } => {
                    (Some(address.wrapping_sub(image_base) as u32), None)
                }
                ExportTarget::Reexport { library, name } => {
                    let symbol = match name {
                        NameOrOrdinal::Name(name) => lossy(name),
                        NameOrOrdinal::Ordinal(ordinal) => format!("#{ordinal}"),
                    };
                    (None, Some(format!("{}.{symbol}", lossy(library))))
                }
                _ => (None, None),
            };
            Ok(ExportInfo {
                name,
                ordinal,
                rva,
                forward,
            })
        })
        .collect()
}

fn read_tls(file: &PeFile64<'_>, data: &[u8], image_base: u64) -> Result<Option<TlsInfo>, PeError> {
    let directory_rva = file
        .data_directory(pe::IMAGE_DIRECTORY_ENTRY_TLS)
        .map_or(0, |d| d.virtual_address.get(LE));
    if directory_rva == 0 {
        return Ok(None);
    }
    let sections = file.section_table();
    let bytes = sections
        .pe_data_at(data, directory_rva)
        .ok_or_else(|| PeError::Malformed("TLS directory outside of sections".into()))?;
    let (directory, _) = object::pod::from_bytes::<ImageTlsDirectory64>(bytes)
        .map_err(|_| PeError::Malformed("truncated TLS directory".into()))?;
    let callbacks_va = directory.address_of_call_backs.get(LE);

    let mut callback_rvas = Vec::new();
    if callbacks_va != 0 {
        let array = sections
            .pe_data_at(data, va_to_rva(callbacks_va, image_base)?)
            .ok_or_else(|| PeError::Malformed("TLS callback array outside of sections".into()))?;
        let callbacks = array
            .as_chunks::<8>()
            .0
            .iter()
            .map(|slot| u64::from_le_bytes(*slot))
            .take_while(|&va| va != 0)
            .take(MAX_TLS_CALLBACKS);
        for va in callbacks {
            callback_rvas.push(va_to_rva(va, image_base)?);
        }
    }
    Ok(Some(TlsInfo {
        directory_rva,
        callbacks_va,
        callback_rvas,
    }))
}

fn va_to_rva(va: u64, image_base: u64) -> Result<u32, PeError> {
    va.checked_sub(image_base)
        .and_then(|rva| u32::try_from(rva).ok())
        .ok_or_else(|| PeError::Malformed(format!("VA 0x{va:x} is outside the image")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The test binary itself is a real MSVC-linked PE32+ image.
    fn own_image() -> Vec<u8> {
        std::fs::read(std::env::current_exe().unwrap()).unwrap()
    }

    #[test]
    fn parses_own_test_binary() {
        let info = ImageInfo::parse(&own_image()).unwrap();
        assert_eq!(info.machine, MACHINE_AMD64);
        assert!(!info.is_dll());
        assert!(info.entry_rva != 0);
        assert!(info.has_exception_table, "x64 images always carry .pdata");
        assert!(info.sections.iter().any(|s| s.name.starts_with(".text")));
        let kernel32 = info
            .imports
            .iter()
            .find(|m| m.dll.eq_ignore_ascii_case("kernel32.dll"))
            .expect("Rust std imports kernel32");
        assert!(kernel32.entries.iter().all(|e| e.iat_slot_rva != 0));
        // Rust std uses static TLS, so a TLS directory must be present (its
        // callback array may legitimately be empty).
        assert!(info.tls.is_some());
    }

    #[test]
    fn rva_to_file_offset_maps_entry_point() {
        let data = own_image();
        let info = ImageInfo::parse(&data).unwrap();
        let off = info.rva_to_file_offset(info.entry_rva).unwrap() as usize;
        assert!(off < data.len());
    }

    #[test]
    fn rva_to_file_offset_rejects_offsets_past_4_gib() {
        let mut info = ImageInfo::parse(&own_image()).unwrap();
        let rva = info.sections[0].rva + 0x20;
        assert!(info.rva_to_file_offset(rva).is_some());
        // Used to overflow (a panic in debug builds, a wrong offset in
        // release ones).
        info.sections[0].file_offset = u32::MAX - 0x10;
        assert_eq!(info.rva_to_file_offset(rva), None);
    }

    #[test]
    fn rejects_garbage_without_panicking() {
        assert!(ImageInfo::parse(b"").is_err());
        assert!(ImageInfo::parse(b"MZ not really").is_err());
        let mut truncated = own_image();
        truncated.truncate(0x200);
        assert!(ImageInfo::parse(&truncated).is_err());
    }

    #[test]
    fn rejects_iat_outside_image() {
        let mut data = own_image();
        let import_rva = PeFile64::parse(&*data)
            .unwrap()
            .data_directory(pe::IMAGE_DIRECTORY_ENTRY_IMPORT)
            .unwrap()
            .virtual_address
            .get(LE);
        let desc = ImageInfo::parse(&data)
            .unwrap()
            .rva_to_file_offset(import_rva)
            .unwrap() as usize;
        // First descriptor's FirstThunk, at the 4 GiB limit: used to overflow.
        data[desc + 16..desc + 20].copy_from_slice(&0xFFFF_FFF8u32.to_le_bytes());
        assert!(matches!(
            ImageInfo::parse(&data),
            Err(PeError::Malformed(_))
        ));
    }
    /// A minimal PE32+ image: one section at RVA 0x1000 holding `body`, with
    /// the export directory (RVA 0x1000, 0x80 bytes) pointing at it.
    fn synthetic_image(body: &[u8]) -> Vec<u8> {
        let mut d = vec![0u8; 0x200];
        d[0..2].copy_from_slice(b"MZ");
        d[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        d[0x40..0x44].copy_from_slice(b"PE\0\0");
        d[0x44..0x46].copy_from_slice(&MACHINE_AMD64.to_le_bytes());
        d[0x46..0x48].copy_from_slice(&1u16.to_le_bytes()); // sections
        d[0x54..0x56].copy_from_slice(&240u16.to_le_bytes()); // optional header size
        d[0x56..0x58].copy_from_slice(&0x2022u16.to_le_bytes()); // DLL, large address aware
        let opt = 0x58;
        d[opt..opt + 2].copy_from_slice(&0x20Bu16.to_le_bytes());
        d[opt + 24..opt + 32].copy_from_slice(&0x1_8000_0000u64.to_le_bytes());
        d[opt + 32..opt + 36].copy_from_slice(&0x1000u32.to_le_bytes());
        d[opt + 36..opt + 40].copy_from_slice(&0x200u32.to_le_bytes());
        d[opt + 56..opt + 60].copy_from_slice(&0x2000u32.to_le_bytes());
        d[opt + 60..opt + 64].copy_from_slice(&0x200u32.to_le_bytes());
        d[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes());
        d[opt + 112..opt + 116].copy_from_slice(&0x1000u32.to_le_bytes());
        d[opt + 116..opt + 120].copy_from_slice(&0x80u32.to_le_bytes());
        let sec = opt + 240;
        d[sec..sec + 6].copy_from_slice(b".edata");
        d[sec + 8..sec + 12].copy_from_slice(&0x200u32.to_le_bytes()); // virtual size
        d[sec + 12..sec + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        d[sec + 16..sec + 20].copy_from_slice(&0x200u32.to_le_bytes()); // raw size
        d[sec + 20..sec + 24].copy_from_slice(&0x200u32.to_le_bytes()); // raw offset
        d.extend_from_slice(body);
        d.resize(0x400, 0);
        d
    }

    #[test]
    fn rejects_section_extending_beyond_file() {
        // Create a synthetic PE image.
        let mut data = synthetic_image(&vec![0u8; 0x200]);

        // Remove the export directory to isolate section validation.
        let opt = 0x58;
        data[opt + 112..opt + 120].fill(0);

        // Verify the baseline PE is accepted.
        assert!(
            ImageInfo::parse(&data).is_ok(),
            "baseline synthetic image must be valid"
        );

        // The section header starts after the 240-byte optional header.
        let sec = opt + 240;

        // Declare 4096 bytes of raw section data.
        // The actual file contains only 1024 bytes.
        data[sec + 16..sec + 20].copy_from_slice(&0x1000u32.to_le_bytes());

        // Investigate whether the parser rejects this malformed image.
        assert!(
            ImageInfo::parse(&data).is_err(),
            "section extends beyond physical file bounds"
        );
    }

    #[test]
    fn accepts_section_ending_at_file_boundary() {
        let mut data = synthetic_image(&vec![0u8; 0x200]);

        // Disable the export directory to isolate section validation.
        let opt = 0x58;
        data[opt + 112..opt + 120].fill(0);

        // Raw section: offset 0x200 + size 0x200 = file length 0x400.
        let info = ImageInfo::parse(&data);

        assert!(
            info.is_ok(),
            "section ending exactly at EOF should be accepted"
        );
    }

    #[test]
    fn accepts_section_with_zero_raw_size() {
        let mut data = synthetic_image(&vec![0u8; 0x200]);

        // Disable the export directory.
        let opt = 0x58;
        data[opt + 112..opt + 120].fill(0);

        // Section header begins after the optional header.
        let sec = opt + 240;

        // A section may occupy virtual memory without having raw data.
        data[sec + 16..sec + 20].copy_from_slice(&0u32.to_le_bytes());

        let info = ImageInfo::parse(&data);

        assert!(
            info.is_ok(),
            "section with zero raw size should be accepted"
        );
    }

    #[test]
    fn unused_export_slots_are_not_exports() {
        // Ordinal base 1; three address slots: "alpha", an unused hole (0),
        // and "gamma". The Windows loader treats address 0 as "not exported".
        let mut body = vec![0u8; 0x100];
        let put32 =
            |b: &mut Vec<u8>, at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        put32(&mut body, 12, 0x1040); // name of the DLL
        put32(&mut body, 16, 1); // ordinal base
        put32(&mut body, 20, 3); // number of functions
        put32(&mut body, 24, 2); // number of names
        put32(&mut body, 28, 0x1028); // address table
        put32(&mut body, 32, 0x1034); // name pointer table
        put32(&mut body, 36, 0x103C); // name ordinal table
        put32(&mut body, 0x28, 0x1200);
        put32(&mut body, 0x2C, 0);
        put32(&mut body, 0x30, 0x1204);
        put32(&mut body, 0x34, 0x1044);
        put32(&mut body, 0x38, 0x104A);
        body[0x3C..0x3E].copy_from_slice(&0u16.to_le_bytes());
        body[0x3E..0x40].copy_from_slice(&2u16.to_le_bytes());
        body[0x40..0x44].copy_from_slice(b"t.dl");
        body[0x44..0x4A].copy_from_slice(b"alpha\0");
        body[0x4A..0x50].copy_from_slice(b"gamma\0");

        let info = ImageInfo::parse(&synthetic_image(&body)).unwrap();
        let exports: Vec<_> = info
            .exports
            .iter()
            .map(|e| (e.name.as_deref(), e.ordinal, e.rva))
            .collect();
        assert_eq!(
            exports,
            [
                (Some("alpha"), 1, Some(0x1200)),
                (Some("gamma"), 3, Some(0x1204))
            ]
        );
    }

    #[test]
    fn every_name_of_a_shared_ordinal_survives() {
        // Two names for address slot 0, one for slot 1. The PE-specific
        // export table keeps only one name per slot, so "alpha" would be
        // lost; the generic iterator keeps both.
        let mut body = vec![0u8; 0x100];
        let put32 =
            |b: &mut Vec<u8>, at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        put32(&mut body, 12, 0x1040); // name of the DLL
        put32(&mut body, 16, 1); // ordinal base
        put32(&mut body, 20, 2); // number of functions
        put32(&mut body, 24, 3); // number of names
        put32(&mut body, 28, 0x1028); // address table
        put32(&mut body, 32, 0x1034); // name pointer table
        put32(&mut body, 36, 0x1044); // name ordinal table
        put32(&mut body, 0x28, 0x1200);
        put32(&mut body, 0x2C, 0x1204);
        put32(&mut body, 0x34, 0x1050);
        put32(&mut body, 0x38, 0x1056);
        put32(&mut body, 0x3C, 0x105C);
        body[0x40..0x46].copy_from_slice(b"t.dll\0");
        body[0x44..0x46].copy_from_slice(&0u16.to_le_bytes());
        body[0x46..0x48].copy_from_slice(&0u16.to_le_bytes());
        body[0x48..0x4A].copy_from_slice(&1u16.to_le_bytes());
        body[0x50..0x56].copy_from_slice(b"alpha\0");
        body[0x56..0x5B].copy_from_slice(b"beta\0");
        body[0x5C..0x62].copy_from_slice(b"gamma\0");

        let info = ImageInfo::parse(&synthetic_image(&body)).unwrap();
        let exports: Vec<_> = info
            .exports
            .iter()
            .map(|e| (e.name.as_deref(), e.ordinal, e.rva))
            .collect();
        assert_eq!(
            exports,
            [
                (Some("alpha"), 1, Some(0x1200)),
                (Some("beta"), 1, Some(0x1200)),
                (Some("gamma"), 2, Some(0x1204)),
            ]
        );
    }

    #[test]
    fn export_forwarders_are_preserved_as_forwarder_strings() {
        let mut body = vec![0u8; 0x100];
        let put32 = |bytes: &mut Vec<u8>, at: usize, value: u32| {
            bytes[at..at + 4].copy_from_slice(&value.to_le_bytes())
        };
        put32(&mut body, 12, 0x1060); // DLL name
        put32(&mut body, 16, 1); // ordinal base
        put32(&mut body, 20, 1); // function count
        put32(&mut body, 24, 1); // name count
        put32(&mut body, 28, 0x1028); // address table
        put32(&mut body, 32, 0x1030); // name pointer table
        put32(&mut body, 36, 0x1034); // name ordinal table
        put32(&mut body, 0x28, 0x1070); // RVA inside the export directory: forwarder
        put32(&mut body, 0x30, 0x1050); // exported name
        body[0x34..0x36].copy_from_slice(&0u16.to_le_bytes());
        body[0x50..0x5A].copy_from_slice(b"Forwarded\0");
        body[0x60..0x66].copy_from_slice(b"t.dll\0");
        body[0x70..0x7F].copy_from_slice(b"KERNEL32.Sleep\0");

        let info = ImageInfo::parse(&synthetic_image(&body)).unwrap();
        assert_eq!(info.exports.len(), 1);
        let export = &info.exports[0];
        assert_eq!(export.name.as_deref(), Some("Forwarded"));
        assert_eq!(export.ordinal, 1);
        assert_eq!(export.rva, None);
        assert_eq!(export.forward.as_deref(), Some("KERNEL32.Sleep"));
    }
}
