#![forbid(unsafe_code)]

use std::fmt;

mod image;

pub use image::{
    CodeViewInfo, ExportInfo, ImageInfo, ImportEntry, ImportModule, ImportSymbol, SectionInfo,
    TlsInfo,
};

pub const MACHINE_AMD64: u16 = 0x8664;

#[derive(Debug)]
pub enum PeError {
    Unsupported(String),
    Malformed(String),
}

impl fmt::Display for PeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(error) => write!(f, "unsupported image: {error}"),
            Self::Malformed(error) => write!(f, "malformed image: {error}"),
        }
    }
}

impl std::error::Error for PeError {}

impl From<object::read::Error> for PeError {
    fn from(error: object::read::Error) -> Self {
        Self::Malformed(error.to_string())
    }
}

const DOS_E_LFANEW: usize = 0x3C;
const PE_SIGNATURE_SIZE: usize = 4;
const FILE_HEADER_SIZE: usize = 20;
const SECTION_HEADER_SIZE: usize = 40;
const OPTIONAL_HEADER64_SIZE: usize = 240;
const OPT_DATA_DIRECTORY: usize = 112;
const OPT_NUMBER_OF_RVA_AND_SIZES: usize = 108;
const OPT_SIZE_OF_INITIALIZED_DATA: usize = 8;
const OPT_SIZE_OF_IMAGE: usize = 56;
const OPT_SIZE_OF_HEADERS: usize = 60;
const OPT_CHECKSUM: usize = 64;
const OPT_SECTION_ALIGNMENT: usize = 32;
const OPT_FILE_ALIGNMENT: usize = 36;
const DATA_DIRECTORY_SIZE: usize = 8;
const DIR_SECURITY: usize = 4;
const DIR_BOUND_IMPORT: usize = 11;
const DIR_IMPORT: usize = 1;
const DIR_IAT: usize = 12;
const DIR_DELAY_IMPORT: usize = 13;
const IMPORT_DESCRIPTOR_SIZE: usize = 20;
const IMPORT_THUNK_SIZE: usize = 8;
const IMPORT_THUNK_SIZE_U32: u32 = 8;
const IMAGE_ORDINAL_FLAG64: u64 = 1 << 63;
const MAX_IMPORT_DESCRIPTORS: usize = 65_536;
const MAX_IMPORT_THUNKS: usize = 1_048_576;
const MAX_IMPORT_NAME_LENGTH: usize = 4_096;
const SECTION_CHARACTERISTICS: u32 = 0x4000_0040;
const META_MAGIC: &[u8; 8] = b"UNVIPAT1";
const META_VERSION: u32 = 1;
const META_HEADER_SIZE: usize = 128;
const JOURNAL_ENTRY_SIZE: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataDirectory {
    pub address: u32,
    pub size: u32,
}

impl DataDirectory {
    pub fn present(self) -> bool {
        self.address != 0 && self.size != 0
    }

    pub fn any_nonzero(self) -> bool {
        self.address != 0 || self.size != 0
    }
}

#[derive(Debug, Clone)]
pub struct PeMetadata {
    pub pe_offset: usize,
    pub file_header_offset: usize,
    pub optional_header_offset: usize,
    pub section_table_offset: usize,
    pub number_of_sections: u16,
    pub optional_header_size: u16,
    pub size_of_headers: u32,
    pub size_of_image: u32,
    pub section_alignment: u32,
    pub file_alignment: u32,
    pub size_of_initialized_data: u32,
    pub checksum: u32,
    pub dll_characteristics: u16,
    pub security_directory: DataDirectory,
    pub bound_import_directory: DataDirectory,
    pub import_directory: DataDirectory,
    pub iat_directory: DataDirectory,
    pub delay_import_directory: DataDirectory,
}

#[derive(Debug, Clone)]
pub struct DescriptorRedirect {
    pub descriptor_index: usize,
    pub source_module: String,
    pub target_module: String,
    pub symbols: Vec<SymbolRedirect>,
}

#[derive(Debug, Clone)]
pub struct SymbolRedirect {
    pub source: ImportSymbol,
    pub alias: String,
}

#[derive(Debug, Clone)]
pub struct PatchReport {
    pub redirected_descriptors: usize,
    pub redirected_symbols: usize,
    pub preserved_iat_rvas: Vec<u32>,
    pub section_rva: u32,
    pub section_raw_offset: u32,
    pub section_raw_size: u32,
    pub original_file_size: usize,
    pub patched_file_size: usize,
}

#[derive(Debug, Clone)]
pub struct PatchResult {
    pub bytes: Vec<u8>,
    pub report: PatchReport,
}

#[derive(Debug, Clone)]
pub struct UnpatchResult {
    pub bytes: Vec<u8>,
    pub original_sha256: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PePatchError {
    Parse(String),
    Unsupported(String),
    Malformed(String),
    SignedImage,
    HeaderRoom,
    ExistingUnviSection,
    NoRedirects,
    InvalidRedirect(String),
    DelayImportConflict(String),
    MetadataMissing,
    MetadataMismatch(String),
}

impl fmt::Display for PePatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(error) => write!(f, "PE parse failed: {error}"),
            Self::Unsupported(error) => write!(f, "unsupported PE: {error}"),
            Self::Malformed(error) => write!(f, "malformed PE: {error}"),
            Self::SignedImage => f.write_str("image has an Authenticode security directory"),
            Self::HeaderRoom => f.write_str("PE headers have no room for another section"),
            Self::ExistingUnviSection => f.write_str("image already contains a .unvi section"),
            Self::NoRedirects => f.write_str("patch plan contains no verified redirects"),
            Self::InvalidRedirect(error) => write!(f, "invalid import redirect: {error}"),
            Self::DelayImportConflict(module) => {
                write!(
                    f,
                    "delay imports for {module} require a separate redirect plan"
                )
            }
            Self::MetadataMissing => f.write_str("reversible .unvi metadata was not found"),
            Self::MetadataMismatch(error) => write!(f, "patch metadata mismatch: {error}"),
        }
    }
}

impl std::error::Error for PePatchError {}

#[derive(Debug, Clone)]
struct RawImportSymbol {
    symbol: ImportSymbol,
    iat_slot_rva: u32,
}

#[derive(Debug, Clone)]
struct RawImportDescriptor {
    file_offset: usize,
    dll: String,
    symbols: Vec<RawImportSymbol>,
}

#[derive(Debug, Clone, Copy)]
struct SectionLocation {
    rva: u32,
    raw_offset: u32,
    raw_size: u32,
    virtual_size: u32,
    header_offset: usize,
}

pub fn parse(bytes: &[u8]) -> Result<ImageInfo, PePatchError> {
    let headers = PeHeaders::parse(bytes)?;
    let directory = headers.metadata.import_directory;
    if directory.any_nonzero() && !directory.present() {
        return Err(PePatchError::Malformed(
            "import directory has an incomplete address/size pair".into(),
        ));
    }

    let mut info = if directory.present() {
        let mut image_without_imports = bytes.to_vec();
        let import_directory_offset =
            headers.optional_header_offset + OPT_DATA_DIRECTORY + DIR_IMPORT * DATA_DIRECTORY_SIZE;
        write_u32(&mut image_without_imports, import_directory_offset, 0)?;
        write_u32(&mut image_without_imports, import_directory_offset + 4, 0)?;
        ImageInfo::parse(&image_without_imports)
            .map_err(|error| PePatchError::Parse(error.to_string()))?
    } else {
        ImageInfo::parse(bytes).map_err(|error| PePatchError::Parse(error.to_string()))?
    };
    info.imports = parse_import_table(bytes, &info, &headers.metadata)?;
    Ok(info)
}

fn parse_import_table(
    bytes: &[u8],
    info: &ImageInfo,
    metadata: &PeMetadata,
) -> Result<Vec<ImportModule>, PePatchError> {
    let directory = metadata.import_directory;
    if !directory.any_nonzero() {
        return Ok(Vec::new());
    }
    if !directory.present() {
        return Err(PePatchError::Malformed(
            "import directory has an incomplete address/size pair".into(),
        ));
    }
    if directory.size < IMPORT_DESCRIPTOR_SIZE as u32 {
        return Err(PePatchError::Malformed(
            "import directory is smaller than one descriptor".into(),
        ));
    }

    let mut imports = Vec::new();
    let declared_descriptors = (directory.size as usize)
        .div_ceil(IMPORT_DESCRIPTOR_SIZE)
        .saturating_add(1)
        .min(MAX_IMPORT_DESCRIPTORS);
    for index in 0..declared_descriptors {
        let descriptor_delta = index
            .checked_mul(IMPORT_DESCRIPTOR_SIZE)
            .and_then(|offset| u32::try_from(offset).ok())
            .ok_or_else(|| PePatchError::Malformed("import descriptor offset overflow".into()))?;
        let descriptor_rva = directory
            .address
            .checked_add(descriptor_delta)
            .ok_or_else(|| PePatchError::Malformed("import descriptor RVA overflow".into()))?;
        let (descriptor_offset, available) = rva_file_span(bytes, info, metadata, descriptor_rva)?;
        if available < IMPORT_DESCRIPTOR_SIZE {
            return Err(PePatchError::Malformed(
                "truncated import descriptor".into(),
            ));
        }
        let descriptor = bytes
            .get(descriptor_offset..descriptor_offset + IMPORT_DESCRIPTOR_SIZE)
            .ok_or_else(|| PePatchError::Malformed("import descriptor outside file".into()))?;
        let original_first_thunk = read_u32(descriptor, 0).unwrap();
        let timestamp = read_u32(descriptor, 4).unwrap();
        let forwarder_chain = read_u32(descriptor, 8).unwrap();
        let name_rva = read_u32(descriptor, 12).unwrap();
        let first_thunk = read_u32(descriptor, 16).unwrap();

        if original_first_thunk == 0
            && timestamp == 0
            && forwarder_chain == 0
            && name_rva == 0
            && first_thunk == 0
        {
            return Ok(imports);
        }
        if name_rva == 0 || first_thunk == 0 {
            return Err(PePatchError::Malformed("partial import descriptor".into()));
        }

        let dll = read_rva_string(bytes, info, metadata, name_rva, "import module name")?;
        let int_rva = if original_first_thunk == 0 {
            first_thunk
        } else {
            original_first_thunk
        };
        let entries = parse_import_thunks(bytes, info, metadata, int_rva, first_thunk)?;
        imports.push(ImportModule { dll, entries });
    }

    Err(PePatchError::Malformed(
        "import descriptor table has no terminator".into(),
    ))
}

fn parse_import_thunks(
    bytes: &[u8],
    info: &ImageInfo,
    metadata: &PeMetadata,
    int_rva: u32,
    iat_rva: u32,
) -> Result<Vec<ImportEntry>, PePatchError> {
    let mut entries = Vec::new();
    for index in 0..MAX_IMPORT_THUNKS {
        let thunk_delta = index
            .checked_mul(IMPORT_THUNK_SIZE)
            .and_then(|offset| u32::try_from(offset).ok())
            .ok_or_else(|| PePatchError::Malformed("import thunk offset overflow".into()))?;
        let thunk_rva = int_rva
            .checked_add(thunk_delta)
            .ok_or_else(|| PePatchError::Malformed("import thunk RVA overflow".into()))?;
        let (thunk_offset, available) = rva_file_span(bytes, info, metadata, thunk_rva)?;
        if available < IMPORT_THUNK_SIZE {
            return Err(PePatchError::Malformed("truncated import thunk".into()));
        }
        let value = read_u64(bytes, thunk_offset)
            .ok_or_else(|| PePatchError::Malformed("truncated import thunk".into()))?;
        if value == 0 {
            return Ok(entries);
        }

        let symbol = if value & IMAGE_ORDINAL_FLAG64 != 0 {
            if value & !(IMAGE_ORDINAL_FLAG64 | u64::from(u16::MAX)) != 0 {
                return Err(PePatchError::Malformed(
                    "ordinal import thunk contains reserved bits".into(),
                ));
            }
            ImportSymbol::Ordinal(value as u16)
        } else {
            let name_rva = u32::try_from(value).map_err(|_| {
                PePatchError::Malformed("import-by-name RVA exceeds PE32+ address width".into())
            })?;
            let (hint_offset, hint_available) = rva_file_span(bytes, info, metadata, name_rva)?;
            if hint_available < 2 {
                return Err(PePatchError::Malformed("truncated import hint".into()));
            }
            let hint = read_u16(bytes, hint_offset)
                .ok_or_else(|| PePatchError::Malformed("truncated import hint".into()))?;
            let symbol_name_rva = name_rva
                .checked_add(2)
                .ok_or_else(|| PePatchError::Malformed("import name RVA overflow".into()))?;
            let name =
                read_rva_string(bytes, info, metadata, symbol_name_rva, "import symbol name")?;
            ImportSymbol::Name { hint, name }
        };

        let iat_slot_rva = iat_rva
            .checked_add(thunk_delta)
            .filter(|rva| {
                rva.checked_add(IMPORT_THUNK_SIZE_U32)
                    .is_some_and(|end| end <= info.size_of_image)
            })
            .ok_or_else(|| PePatchError::Malformed("IAT runs outside the image".into()))?;
        entries.push(ImportEntry {
            symbol,
            iat_slot_rva,
        });
    }

    Err(PePatchError::Malformed(
        "import thunk table has no terminator".into(),
    ))
}

fn read_rva_string(
    bytes: &[u8],
    info: &ImageInfo,
    metadata: &PeMetadata,
    rva: u32,
    description: &str,
) -> Result<String, PePatchError> {
    let (offset, available) = rva_file_span(bytes, info, metadata, rva)?;
    let scan_length = available.min(MAX_IMPORT_NAME_LENGTH + 1);
    let end = offset
        .checked_add(scan_length)
        .ok_or_else(|| PePatchError::Malformed("import string range overflow".into()))?;
    let data = bytes
        .get(offset..end)
        .ok_or_else(|| PePatchError::Malformed(format!("{description} outside file")))?;
    let length = data
        .iter()
        .position(|byte| *byte == 0)
        .filter(|length| *length != 0 && *length <= MAX_IMPORT_NAME_LENGTH)
        .ok_or_else(|| PePatchError::Malformed(format!("invalid or unterminated {description}")))?;
    Ok(String::from_utf8_lossy(&data[..length]).into_owned())
}

pub fn metadata(bytes: &[u8]) -> Result<PeMetadata, PePatchError> {
    let info = parse(bytes)?;
    let headers = PeHeaders::parse(bytes)?;
    if info.machine != 0x8664 {
        return Err(PePatchError::Unsupported(format!(
            "machine 0x{:04X} is not AMD64",
            info.machine
        )));
    }
    Ok(headers.metadata)
}

pub fn patch_imports(
    bytes: &[u8],
    redirects: &[DescriptorRedirect],
    original_sha256: [u8; 32],
) -> Result<PatchResult, PePatchError> {
    if redirects.is_empty() {
        return Err(PePatchError::NoRedirects);
    }
    let info = parse(bytes)?;
    let headers = PeHeaders::parse(bytes)?;
    if info.machine != 0x8664 {
        return Err(PePatchError::Unsupported(format!(
            "machine 0x{:04X} is not AMD64",
            info.machine
        )));
    }
    if headers.metadata.security_directory.any_nonzero() {
        return Err(PePatchError::SignedImage);
    }
    if info
        .sections
        .iter()
        .any(|section| section.name.starts_with(".unvi"))
    {
        return Err(PePatchError::ExistingUnviSection);
    }

    let raw_descriptors = parse_raw_imports(bytes, &info, &headers.metadata)?;
    validate_redirects(redirects, &raw_descriptors, &info)?;
    for redirect in redirects {
        if info
            .delay_imports
            .iter()
            .any(|module| module.dll.eq_ignore_ascii_case(&redirect.source_module))
        {
            return Err(PePatchError::DelayImportConflict(
                redirect.source_module.clone(),
            ));
        }
    }

    let section_header_offset = headers
        .section_table_offset
        .checked_add(usize::from(headers.metadata.number_of_sections) * SECTION_HEADER_SIZE)
        .ok_or_else(|| PePatchError::Malformed("section table offset overflow".into()))?;
    let table_end = section_header_offset
        .checked_add(SECTION_HEADER_SIZE)
        .ok_or_else(|| PePatchError::Malformed("section table end overflow".into()))?;
    let first_raw = info
        .sections
        .iter()
        .filter(|section| section.file_size != 0)
        .map(|section| section.file_offset)
        .min()
        .ok_or_else(|| PePatchError::Malformed("image has no raw sections".into()))?;
    if table_end > headers.metadata.size_of_headers as usize || table_end > first_raw as usize {
        return Err(PePatchError::HeaderRoom);
    }
    if headers.metadata.number_of_sections == u16::MAX {
        return Err(PePatchError::Unsupported(
            "section count is already at its PE limit".into(),
        ));
    }

    let section_alignment = headers.metadata.section_alignment;
    let file_alignment = headers.metadata.file_alignment;
    if !valid_alignment(section_alignment) || !valid_alignment(file_alignment) {
        return Err(PePatchError::Malformed(
            "invalid section/file alignment".into(),
        ));
    }
    let max_section_end = info.sections.iter().try_fold(0u32, |end, section| {
        let extent = section.virtual_size.max(section.file_size);
        let section_end = section
            .rva
            .checked_add(extent)
            .ok_or_else(|| PePatchError::Malformed("section RVA overflow".into()))?;
        Ok::<u32, PePatchError>(end.max(section_end))
    })?;
    let section_rva = align_up(max_section_end, section_alignment)?;
    let raw_offset = align_up(
        u32::try_from(bytes.len())
            .map_err(|_| PePatchError::Unsupported("file exceeds PE32+ file offsets".into()))?,
        file_alignment,
    )?;

    let mut blob = vec![0u8; META_HEADER_SIZE];
    let module_name_offset = append_string(&mut blob, "unvi.dll");
    let module_name_rva = checked_rva(section_rva, module_name_offset)?;
    let mut journal = Vec::with_capacity(redirects.len());
    let mut preserved_iat_rvas = Vec::new();
    let mut redirected_symbols = 0usize;

    for redirect in redirects {
        let descriptor = &raw_descriptors[redirect.descriptor_index];
        let mut import_name_rvas = Vec::with_capacity(redirect.symbols.len());
        for symbol in &redirect.symbols {
            let offset = append_import_by_name(&mut blob, &symbol.alias)?;
            import_name_rvas.push(checked_rva(section_rva, offset)?);
        }
        align_blob(&mut blob, 8);
        let int_offset = blob.len();
        for import_name_rva in &import_name_rvas {
            blob.extend_from_slice(&u64::from(*import_name_rva).to_le_bytes());
        }
        blob.extend_from_slice(&0u64.to_le_bytes());
        let int_rva = checked_rva(section_rva, int_offset)?;

        let mut original_descriptor = [0u8; IMPORT_DESCRIPTOR_SIZE];
        original_descriptor.copy_from_slice(
            bytes
                .get(descriptor.file_offset..descriptor.file_offset + IMPORT_DESCRIPTOR_SIZE)
                .ok_or_else(|| PePatchError::Malformed("import descriptor outside file".into()))?,
        );
        journal.push((
            descriptor.file_offset,
            original_descriptor,
            module_name_rva,
            int_rva,
        ));
        preserved_iat_rvas.extend(descriptor.symbols.iter().map(|symbol| symbol.iat_slot_rva));
        redirected_symbols += descriptor.symbols.len();
    }

    align_blob(&mut blob, 4);
    let section_header_journal_offset = blob.len();
    let original_section_header = bytes
        .get(section_header_offset..section_header_offset + SECTION_HEADER_SIZE)
        .ok_or_else(|| PePatchError::Malformed("new section header slot outside file".into()))?;
    blob.extend_from_slice(original_section_header);

    align_blob(&mut blob, 4);
    let journal_offset = blob.len();
    for (file_offset, descriptor, name_rva, int_rva) in &journal {
        blob.extend_from_slice(
            &u32::try_from(*file_offset)
                .map_err(|_| {
                    PePatchError::Unsupported("descriptor file offset exceeds 4 GiB".into())
                })?
                .to_le_bytes(),
        );
        blob.extend_from_slice(descriptor);
        blob.extend_from_slice(&name_rva.to_le_bytes());
        blob.extend_from_slice(&int_rva.to_le_bytes());
    }

    let virtual_size = u32::try_from(blob.len())
        .map_err(|_| PePatchError::Unsupported(".unvi section exceeds 4 GiB".into()))?;
    let raw_size = align_up(virtual_size, file_alignment)?;
    let raw_end = raw_offset.checked_add(raw_size).ok_or_else(|| {
        PePatchError::Unsupported("patched file exceeds PE32+ file offsets".into())
    })?;
    let new_size_image = align_up(
        section_rva
            .checked_add(virtual_size.max(raw_size))
            .ok_or_else(|| PePatchError::Malformed("SizeOfImage overflow".into()))?,
        section_alignment,
    )?;
    let new_size_initialized = headers
        .metadata
        .size_of_initialized_data
        .checked_add(raw_size)
        .ok_or_else(|| PePatchError::Malformed("SizeOfInitializedData overflow".into()))?;

    write_metadata(
        &mut blob,
        &headers.metadata,
        bytes.len(),
        section_header_offset,
        raw_offset,
        raw_size,
        virtual_size,
        section_rva,
        section_header_journal_offset,
        journal_offset,
        journal.len(),
        redirected_symbols,
        original_sha256,
    )?;

    let mut output = bytes.to_vec();
    let raw_start = raw_offset as usize;
    output.resize(raw_start, 0);
    output.extend_from_slice(&blob);
    output.resize(raw_end as usize, 0);

    for (redirect, (_, _, name_rva, int_rva)) in redirects.iter().zip(&journal) {
        let descriptor = &raw_descriptors[redirect.descriptor_index];
        write_u32(&mut output, descriptor.file_offset, *int_rva)?;
        write_u32(&mut output, descriptor.file_offset + 4, 0)?;
        write_u32(&mut output, descriptor.file_offset + 8, 0)?;
        write_u32(&mut output, descriptor.file_offset + 12, *name_rva)?;
    }

    let section_header = section_header_offset;
    output[section_header..section_header + SECTION_HEADER_SIZE].fill(0);
    output[section_header..section_header + 5].copy_from_slice(b".unvi");
    write_u32(&mut output, section_header + 8, virtual_size)?;
    write_u32(&mut output, section_header + 12, section_rva)?;
    write_u32(&mut output, section_header + 16, raw_size)?;
    write_u32(&mut output, section_header + 20, raw_offset)?;
    write_u32(&mut output, section_header + 36, SECTION_CHARACTERISTICS)?;

    write_u16(
        &mut output,
        headers.file_header_offset + 2,
        headers.metadata.number_of_sections + 1,
    )?;
    write_u32(
        &mut output,
        headers.optional_header_offset + OPT_SIZE_OF_IMAGE,
        new_size_image,
    )?;
    write_u32(
        &mut output,
        headers.optional_header_offset + OPT_SIZE_OF_INITIALIZED_DATA,
        new_size_initialized,
    )?;
    write_u32(
        &mut output,
        headers.optional_header_offset + OPT_CHECKSUM,
        0,
    )?;
    if let Some(bound_directory_offset) = headers.bound_import_directory_offset {
        write_u32(&mut output, bound_directory_offset, 0)?;
        write_u32(&mut output, bound_directory_offset + 4, 0)?;
    }

    verify_patched(
        &output,
        &info,
        &headers.metadata,
        redirects,
        &preserved_iat_rvas,
    )?;

    Ok(PatchResult {
        report: PatchReport {
            redirected_descriptors: redirects.len(),
            redirected_symbols,
            preserved_iat_rvas,
            section_rva,
            section_raw_offset: raw_offset,
            section_raw_size: raw_size,
            original_file_size: bytes.len(),
            patched_file_size: output.len(),
        },
        bytes: output,
    })
}

pub fn unpatch_imports(bytes: &[u8]) -> Result<UnpatchResult, PePatchError> {
    let info = parse(bytes)?;
    let headers = PeHeaders::parse(bytes)?;
    if info.machine != 0x8664 {
        return Err(PePatchError::Unsupported(format!(
            "machine 0x{:04X} is not AMD64",
            info.machine
        )));
    }
    let last_section = info
        .sections
        .last()
        .ok_or_else(|| PePatchError::Malformed("image has no sections".into()))?;
    if last_section.name.trim_end_matches('\0') != ".unvi" {
        return Err(PePatchError::MetadataMissing);
    }
    let section_offset = last_section.file_offset as usize;
    let metadata_bytes = bytes
        .get(section_offset..section_offset + META_HEADER_SIZE)
        .ok_or(PePatchError::MetadataMissing)?;
    if metadata_bytes.get(0..8) != Some(META_MAGIC.as_slice())
        || read_u32(metadata_bytes, 8) != Some(META_VERSION)
        || read_u32(metadata_bytes, 12) != Some(META_HEADER_SIZE as u32)
    {
        return Err(PePatchError::MetadataMissing);
    }

    let original_file_size = read_u64(metadata_bytes, 16)
        .and_then(|size| usize::try_from(size).ok())
        .ok_or_else(|| PePatchError::MetadataMismatch("invalid original file size".into()))?;
    let original_number_of_sections = read_u16(metadata_bytes, 24)
        .ok_or_else(|| PePatchError::MetadataMismatch("missing original section count".into()))?;
    let original_size_of_image = read_u32(metadata_bytes, 28).unwrap();
    let original_size_initialized = read_u32(metadata_bytes, 32).unwrap();
    let original_checksum = read_u32(metadata_bytes, 36).unwrap();
    let original_bound = DataDirectory {
        address: read_u32(metadata_bytes, 40).unwrap(),
        size: read_u32(metadata_bytes, 44).unwrap(),
    };
    let section_header_file_offset = read_u32(metadata_bytes, 48).unwrap() as usize;
    let expected_raw_offset = read_u32(metadata_bytes, 52).unwrap();
    let expected_raw_size = read_u32(metadata_bytes, 56).unwrap();
    let expected_virtual_size = read_u32(metadata_bytes, 60).unwrap();
    let expected_section_rva = read_u32(metadata_bytes, 64).unwrap();
    let section_header_journal_offset = read_u32(metadata_bytes, 68).unwrap() as usize;
    let journal_offset = read_u32(metadata_bytes, 72).unwrap() as usize;
    let journal_count = read_u32(metadata_bytes, 76).unwrap() as usize;
    let original_sha256 = metadata_bytes[96..128]
        .try_into()
        .map_err(|_| PePatchError::MetadataMismatch("invalid original hash".into()))?;

    let expected_file_end = expected_raw_offset
        .checked_add(expected_raw_size)
        .ok_or_else(|| PePatchError::MetadataMismatch("patched file size overflow".into()))?;
    if headers.metadata.number_of_sections != original_number_of_sections.saturating_add(1)
        || last_section.file_offset != expected_raw_offset
        || last_section.file_size != expected_raw_size
        || last_section.virtual_size != expected_virtual_size
        || last_section.rva != expected_section_rva
        || section_header_file_offset
            != headers.section_table_offset
                + usize::from(original_number_of_sections) * SECTION_HEADER_SIZE
        || original_file_size > bytes.len()
        || (expected_raw_offset as usize) < original_file_size
        || bytes.len() != expected_file_end as usize
        || headers.metadata.import_directory.address != read_u32(metadata_bytes, 84).unwrap()
        || headers.metadata.import_directory.size != read_u32(metadata_bytes, 88).unwrap()
        || headers.metadata.bound_import_directory.any_nonzero()
    {
        return Err(PePatchError::MetadataMismatch(
            "section layout does not match the recorded patch".into(),
        ));
    }

    let section_data = bytes
        .get(section_offset..section_offset + expected_virtual_size as usize)
        .ok_or_else(|| PePatchError::MetadataMismatch("truncated .unvi section".into()))?;
    let original_section_header = section_data
        .get(section_header_journal_offset..section_header_journal_offset + SECTION_HEADER_SIZE)
        .ok_or_else(|| PePatchError::MetadataMismatch("section-header journal is missing".into()))?
        .to_vec();
    let journal_end = journal_offset
        .checked_add(
            journal_count
                .checked_mul(JOURNAL_ENTRY_SIZE)
                .ok_or_else(|| PePatchError::MetadataMismatch("journal size overflow".into()))?,
        )
        .ok_or_else(|| PePatchError::MetadataMismatch("journal end overflow".into()))?;
    let journal_bytes = section_data
        .get(journal_offset..journal_end)
        .ok_or_else(|| PePatchError::MetadataMismatch("descriptor journal is truncated".into()))?;

    let mut output = bytes.to_vec();
    for entry in journal_bytes.chunks_exact(JOURNAL_ENTRY_SIZE) {
        let descriptor_offset = read_u32(entry, 0).unwrap() as usize;
        let expected_name = read_u32(entry, 24).unwrap();
        let expected_oft = read_u32(entry, 28).unwrap();
        let current_name = read_u32(bytes, descriptor_offset + 12)
            .ok_or_else(|| PePatchError::MetadataMismatch("descriptor is truncated".into()))?;
        let current_oft = read_u32(bytes, descriptor_offset)
            .ok_or_else(|| PePatchError::MetadataMismatch("descriptor is truncated".into()))?;
        let current_first_thunk = read_u32(bytes, descriptor_offset + 16)
            .ok_or_else(|| PePatchError::MetadataMismatch("descriptor is truncated".into()))?;
        let original_first_thunk = read_u32(entry, 4 + 16).unwrap();
        if current_name != expected_name
            || current_oft != expected_oft
            || current_first_thunk != original_first_thunk
        {
            return Err(PePatchError::MetadataMismatch(
                "an import descriptor changed after patching".into(),
            ));
        }
        let original = &entry[4..24];
        output[descriptor_offset..descriptor_offset + IMPORT_DESCRIPTOR_SIZE]
            .copy_from_slice(original);
    }

    output[section_header_file_offset..section_header_file_offset + SECTION_HEADER_SIZE]
        .copy_from_slice(&original_section_header);
    write_u16(
        &mut output,
        headers.file_header_offset + 2,
        original_number_of_sections,
    )?;
    write_u32(
        &mut output,
        headers.optional_header_offset + OPT_SIZE_OF_IMAGE,
        original_size_of_image,
    )?;
    write_u32(
        &mut output,
        headers.optional_header_offset + OPT_SIZE_OF_INITIALIZED_DATA,
        original_size_initialized,
    )?;
    write_u32(
        &mut output,
        headers.optional_header_offset + OPT_CHECKSUM,
        original_checksum,
    )?;
    if let Some(bound_directory_offset) = headers.bound_import_directory_offset {
        write_u32(&mut output, bound_directory_offset, original_bound.address)?;
        write_u32(&mut output, bound_directory_offset + 4, original_bound.size)?;
    }
    output.truncate(original_file_size);
    Ok(UnpatchResult {
        bytes: output,
        original_sha256,
    })
}

fn verify_patched(
    bytes: &[u8],
    original: &ImageInfo,
    original_metadata: &PeMetadata,
    redirects: &[DescriptorRedirect],
    expected_iat: &[u32],
) -> Result<(), PePatchError> {
    let patched = parse(bytes)?;
    let actual_iat: Vec<u32> = patched
        .imports
        .iter()
        .filter(|module| module.dll.eq_ignore_ascii_case("unvi.dll"))
        .flat_map(|module| module.entries.iter().map(|entry| entry.iat_slot_rva))
        .collect();
    for redirect in redirects {
        if patched
            .imports
            .iter()
            .any(|module| module.dll.eq_ignore_ascii_case(&redirect.source_module))
        {
            return Err(PePatchError::Malformed(format!(
                "source module {} still has an import descriptor",
                redirect.source_module
            )));
        }
        // Each redirected descriptor keeps its own entry, so the target module
        // may appear once per source module.
        let targets: Vec<_> = patched
            .imports
            .iter()
            .filter(|module| module.dll.eq_ignore_ascii_case(&redirect.target_module))
            .collect();
        if targets.is_empty() {
            return Err(PePatchError::Malformed(
                "retargeted module was not parsed".into(),
            ));
        }
        for symbol in &redirect.symbols {
            if !targets.iter().flat_map(|target| &target.entries).any(|entry| {
                matches!(&entry.symbol, ImportSymbol::Name { name, .. } if name == &symbol.alias)
            }) {
                return Err(PePatchError::Malformed(format!(
                    "retargeted export alias {} was not parsed",
                    symbol.alias
                )));
            }
        }
    }
    let mut expected = expected_iat.to_vec();
    let mut actual = actual_iat;
    expected.sort_unstable();
    actual.sort_unstable();
    if !expected.iter().all(|slot| actual.contains(slot)) {
        return Err(PePatchError::Malformed(
            "one or more original IAT RVAs changed".into(),
        ));
    }
    if patched.sections.len() != original.sections.len() + 1
        || patched.machine != original.machine
        || patched.timestamp != original.timestamp
        || patched.image_base != original.image_base
        || patched.entry_rva != original.entry_rva
        || patched.subsystem != original.subsystem
        || patched.exports.len() != original.exports.len()
        || patched.tls.as_ref().map(|tls| &tls.callback_rvas)
            != original.tls.as_ref().map(|tls| &tls.callback_rvas)
        || patched.has_relocations != original.has_relocations
        || patched.has_exception_table != original.has_exception_table
        || patched.has_load_config != original.has_load_config
    {
        return Err(PePatchError::Malformed(
            "non-import PE metadata changed unexpectedly".into(),
        ));
    }
    let patched_metadata = metadata(bytes)?;
    if patched_metadata.import_directory != original_metadata.import_directory
        || patched_metadata.iat_directory != original_metadata.iat_directory
        || patched_metadata.delay_import_directory != original_metadata.delay_import_directory
        || patched_metadata.security_directory != original_metadata.security_directory
        || patched_metadata.dll_characteristics != original_metadata.dll_characteristics
    {
        return Err(PePatchError::Malformed(
            "data-directory or mitigation metadata changed unexpectedly".into(),
        ));
    }
    Ok(())
}

fn validate_redirects(
    redirects: &[DescriptorRedirect],
    descriptors: &[RawImportDescriptor],
    info: &ImageInfo,
) -> Result<(), PePatchError> {
    let mut seen = std::collections::HashSet::new();
    let mut aliases = std::collections::HashSet::new();
    for redirect in redirects {
        if !seen.insert(redirect.descriptor_index) {
            return Err(PePatchError::InvalidRedirect(
                "descriptor is listed more than once".into(),
            ));
        }
        if !redirect.target_module.eq_ignore_ascii_case("unvi.dll") {
            return Err(PePatchError::InvalidRedirect(
                "all compatibility imports must target unvi.dll".into(),
            ));
        }
        let descriptor = descriptors.get(redirect.descriptor_index).ok_or_else(|| {
            PePatchError::InvalidRedirect("descriptor index is outside import table".into())
        })?;
        if !descriptor.dll.eq_ignore_ascii_case(&redirect.source_module) {
            return Err(PePatchError::InvalidRedirect(
                "source module does not match descriptor".into(),
            ));
        }
        if redirect.symbols.len() != descriptor.symbols.len() || redirect.symbols.is_empty() {
            return Err(PePatchError::InvalidRedirect(
                "every import in the descriptor must have one alias".into(),
            ));
        }
        for (index, symbol) in redirect.symbols.iter().enumerate() {
            if !same_symbol(&symbol.source, &descriptor.symbols[index].symbol) {
                return Err(PePatchError::InvalidRedirect(
                    "source symbol does not match descriptor order".into(),
                ));
            }
            if symbol.alias.is_empty()
                || symbol.alias.as_bytes().contains(&0)
                || symbol.alias.len() > 4096
            {
                return Err(PePatchError::InvalidRedirect(
                    "alias name is invalid".into(),
                ));
            }
            if !aliases.insert(symbol.alias.to_ascii_lowercase()) {
                return Err(PePatchError::InvalidRedirect(
                    "two source imports produce the same alias".into(),
                ));
            }
        }
        let parsed_module = info.imports.get(redirect.descriptor_index).ok_or_else(|| {
            PePatchError::InvalidRedirect("parsed descriptor index is missing".into())
        })?;
        if parsed_module.entries.len() != descriptor.symbols.len() {
            return Err(PePatchError::InvalidRedirect(
                "raw and parsed import symbol counts differ".into(),
            ));
        }
    }
    for redirect in redirects {
        for (index, descriptor) in descriptors.iter().enumerate() {
            if descriptor.dll.eq_ignore_ascii_case(&redirect.source_module)
                && !seen.contains(&index)
            {
                return Err(PePatchError::InvalidRedirect(format!(
                    "all descriptors for {} must be redirected together",
                    redirect.source_module
                )));
            }
        }
    }
    Ok(())
}

fn parse_raw_imports(
    bytes: &[u8],
    info: &ImageInfo,
    metadata: &PeMetadata,
) -> Result<Vec<RawImportDescriptor>, PePatchError> {
    let directory = metadata.import_directory;
    if !directory.present() {
        return Err(PePatchError::Malformed(
            "image has no import directory".into(),
        ));
    }
    if directory.size < IMPORT_DESCRIPTOR_SIZE as u32 {
        return Err(PePatchError::Malformed(
            "import directory is smaller than one descriptor".into(),
        ));
    }
    let mut descriptors = Vec::new();
    let declared_descriptors = (directory.size as usize)
        .div_ceil(IMPORT_DESCRIPTOR_SIZE)
        .saturating_add(1)
        .min(MAX_IMPORT_DESCRIPTORS);
    for index in 0..declared_descriptors {
        let descriptor_delta = index
            .checked_mul(IMPORT_DESCRIPTOR_SIZE)
            .and_then(|offset| u32::try_from(offset).ok())
            .ok_or_else(|| PePatchError::Malformed("descriptor offset overflow".into()))?;
        let descriptor_rva = directory
            .address
            .checked_add(descriptor_delta)
            .ok_or_else(|| PePatchError::Malformed("descriptor RVA overflow".into()))?;
        let (file_offset, available) = rva_file_span(bytes, info, metadata, descriptor_rva)?;
        if available < IMPORT_DESCRIPTOR_SIZE {
            return Err(PePatchError::Malformed(
                "truncated import descriptor".into(),
            ));
        }
        let descriptor = bytes
            .get(file_offset..file_offset + IMPORT_DESCRIPTOR_SIZE)
            .ok_or_else(|| PePatchError::Malformed("import descriptor outside file".into()))?;
        let original_first_thunk = read_u32(descriptor, 0).unwrap();
        let timestamp = read_u32(descriptor, 4).unwrap();
        let forwarder_chain = read_u32(descriptor, 8).unwrap();
        let name_rva = read_u32(descriptor, 12).unwrap();
        let first_thunk = read_u32(descriptor, 16).unwrap();
        if original_first_thunk == 0
            && timestamp == 0
            && forwarder_chain == 0
            && name_rva == 0
            && first_thunk == 0
        {
            if descriptors.len() != info.imports.len() {
                return Err(PePatchError::Malformed(
                    "raw and parsed import descriptor counts differ".into(),
                ));
            }
            return Ok(descriptors);
        }
        if name_rva == 0 || first_thunk == 0 {
            return Err(PePatchError::Malformed("partial import descriptor".into()));
        }
        let parsed = info.imports.get(index).ok_or_else(|| {
            PePatchError::Malformed("raw import descriptor has no parsed counterpart".into())
        })?;
        let mut symbols = Vec::with_capacity(parsed.entries.len());
        for entry in &parsed.entries {
            symbols.push(RawImportSymbol {
                symbol: entry.symbol.clone(),
                iat_slot_rva: entry.iat_slot_rva,
            });
        }
        descriptors.push(RawImportDescriptor {
            file_offset,
            dll: parsed.dll.clone(),
            symbols,
        });
    }
    Err(PePatchError::Malformed(
        "import descriptor table has no terminator".into(),
    ))
}

fn rva_file_span(
    bytes: &[u8],
    info: &ImageInfo,
    metadata: &PeMetadata,
    rva: u32,
) -> Result<(usize, usize), PePatchError> {
    if rva >= info.size_of_image {
        return Err(PePatchError::Malformed(format!(
            "RVA {rva:#x} is outside SizeOfImage {:#x}",
            info.size_of_image
        )));
    }
    let image_remaining = usize::try_from(info.size_of_image - rva)
        .map_err(|_| PePatchError::Malformed("image span exceeds address space".into()))?;
    if rva < metadata.size_of_headers {
        let offset = usize::try_from(rva)
            .map_err(|_| PePatchError::Malformed("header RVA exceeds address space".into()))?;
        let available = usize::try_from(metadata.size_of_headers - rva)
            .map_err(|_| PePatchError::Malformed("header span exceeds address space".into()))?
            .min(image_remaining);
        let end = offset
            .checked_add(available)
            .ok_or_else(|| PePatchError::Malformed("header file range overflow".into()))?;
        if end > bytes.len() {
            return Err(PePatchError::Malformed(
                "SizeOfHeaders extends beyond file".into(),
            ));
        }
        return Ok((offset, available));
    }

    let mut result = None;
    for section in &info.sections {
        let Some(delta) = rva.checked_sub(section.rva) else {
            continue;
        };
        let backed_size = if section.virtual_size == 0 {
            section.file_size
        } else {
            section.virtual_size.min(section.file_size)
        };
        if delta >= backed_size {
            continue;
        }
        if result.is_some() {
            return Err(PePatchError::Malformed(
                "RVA maps to overlapping file-backed sections".into(),
            ));
        }
        let file_offset = section
            .file_offset
            .checked_add(delta)
            .ok_or_else(|| PePatchError::Malformed("RVA file offset overflow".into()))?;
        let available = usize::try_from(backed_size - delta)
            .map_err(|_| PePatchError::Malformed("section span exceeds address space".into()))?
            .min(image_remaining);
        let end = file_offset
            .checked_add(u32::try_from(available).map_err(|_| {
                PePatchError::Malformed("section span exceeds PE32+ address width".into())
            })?)
            .ok_or_else(|| PePatchError::Malformed("RVA file range overflow".into()))?;
        if end as usize > bytes.len() {
            return Err(PePatchError::Malformed(
                "section data extends beyond file".into(),
            ));
        }
        result = Some((file_offset as usize, available));
    }

    result.ok_or_else(|| {
        PePatchError::Malformed(format!(
            "RVA {rva:#x} is not backed by file data (file size {})",
            bytes.len()
        ))
    })
}

fn append_string(blob: &mut Vec<u8>, text: &str) -> usize {
    let offset = blob.len();
    blob.extend_from_slice(text.as_bytes());
    blob.push(0);
    offset
}

fn append_import_by_name(blob: &mut Vec<u8>, name: &str) -> Result<usize, PePatchError> {
    if name.is_empty() || name.as_bytes().contains(&0) {
        return Err(PePatchError::InvalidRedirect(
            "alias is empty or contains NUL".into(),
        ));
    }
    align_blob(blob, 2);
    let offset = blob.len();
    blob.extend_from_slice(&0u16.to_le_bytes());
    blob.extend_from_slice(name.as_bytes());
    blob.push(0);
    Ok(offset)
}

fn align_blob(blob: &mut Vec<u8>, alignment: usize) {
    while blob.len() % alignment != 0 {
        blob.push(0);
    }
}

fn checked_rva(section_rva: u32, offset: usize) -> Result<u32, PePatchError> {
    section_rva
        .checked_add(
            u32::try_from(offset).map_err(|_| {
                PePatchError::Unsupported(".unvi section offset exceeds 4 GiB".into())
            })?,
        )
        .ok_or_else(|| PePatchError::Malformed(".unvi RVA overflow".into()))
}

fn write_metadata(
    blob: &mut [u8],
    headers: &PeMetadata,
    original_file_size: usize,
    section_header_file_offset: usize,
    raw_offset: u32,
    raw_size: u32,
    virtual_size: u32,
    section_rva: u32,
    section_header_journal_offset: usize,
    journal_offset: usize,
    journal_count: usize,
    redirect_count: usize,
    original_sha256: [u8; 32],
) -> Result<(), PePatchError> {
    blob[0..8].copy_from_slice(META_MAGIC);
    put_u32(blob, 8, META_VERSION)?;
    put_u32(blob, 12, META_HEADER_SIZE as u32)?;
    put_u64(blob, 16, original_file_size as u64)?;
    put_u16(blob, 24, headers.number_of_sections)?;
    put_u32(blob, 28, headers.size_of_image)?;
    put_u32(blob, 32, headers.size_of_initialized_data)?;
    put_u32(blob, 36, headers.checksum)?;
    put_u32(blob, 40, headers.bound_import_directory.address)?;
    put_u32(blob, 44, headers.bound_import_directory.size)?;
    put_u32(blob, 48, to_u32(section_header_file_offset)?)?;
    put_u32(blob, 52, raw_offset)?;
    put_u32(blob, 56, raw_size)?;
    put_u32(blob, 60, virtual_size)?;
    put_u32(blob, 64, section_rva)?;
    put_u32(blob, 68, to_u32(section_header_journal_offset)?)?;
    put_u32(blob, 72, to_u32(journal_offset)?)?;
    put_u32(blob, 76, to_u32(journal_count)?)?;
    put_u32(blob, 80, to_u32(redirect_count)?)?;
    put_u32(blob, 84, headers.import_directory.address)?;
    put_u32(blob, 88, headers.import_directory.size)?;
    blob[96..128].copy_from_slice(&original_sha256);
    Ok(())
}

fn to_u32(value: usize) -> Result<u32, PePatchError> {
    u32::try_from(value)
        .map_err(|_| PePatchError::Unsupported("value exceeds PE32+ field width".into()))
}

fn valid_alignment(value: u32) -> bool {
    value != 0 && value.is_power_of_two()
}

fn same_symbol(left: &ImportSymbol, right: &ImportSymbol) -> bool {
    match (left, right) {
        (ImportSymbol::Name { name: left, .. }, ImportSymbol::Name { name: right, .. }) => {
            left == right
        }
        (ImportSymbol::Ordinal(left), ImportSymbol::Ordinal(right)) => left == right,
        _ => false,
    }
}

fn align_up(value: u32, alignment: u32) -> Result<u32, PePatchError> {
    if !valid_alignment(alignment) {
        return Err(PePatchError::Malformed("invalid alignment".into()));
    }
    value
        .checked_add(alignment - 1)
        .map(|value| value & !(alignment - 1))
        .ok_or_else(|| PePatchError::Malformed("alignment overflow".into()))
}

fn write_u16(bytes: &mut [u8], offset: usize, value: u16) -> Result<(), PePatchError> {
    let target = bytes
        .get_mut(offset..offset + 2)
        .ok_or_else(|| PePatchError::Malformed("write outside file".into()))?;
    target.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn write_u32(bytes: &mut [u8], offset: usize, value: u32) -> Result<(), PePatchError> {
    let target = bytes
        .get_mut(offset..offset + 4)
        .ok_or_else(|| PePatchError::Malformed("write outside file".into()))?;
    target.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn put_u16(bytes: &mut [u8], offset: usize, value: u16) -> Result<(), PePatchError> {
    write_u16(bytes, offset, value)
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) -> Result<(), PePatchError> {
    write_u32(bytes, offset, value)
}

fn put_u64(bytes: &mut [u8], offset: usize, value: u64) -> Result<(), PePatchError> {
    let target = bytes
        .get_mut(offset..offset + 8)
        .ok_or_else(|| PePatchError::Malformed("metadata write outside section".into()))?;
    target.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        bytes.get(offset..offset.checked_add(8)?)?.try_into().ok()?,
    ))
}

struct PeHeaders {
    metadata: PeMetadata,
    file_header_offset: usize,
    optional_header_offset: usize,
    section_table_offset: usize,
    bound_import_directory_offset: Option<usize>,
}

impl PeHeaders {
    fn parse(bytes: &[u8]) -> Result<Self, PePatchError> {
        if bytes.get(0..2) != Some(b"MZ") {
            return Err(PePatchError::Malformed("missing MZ signature".into()));
        }
        let pe_offset = read_u32(bytes, DOS_E_LFANEW)
            .ok_or_else(|| PePatchError::Malformed("missing e_lfanew".into()))?
            as usize;
        if bytes.get(pe_offset..pe_offset + PE_SIGNATURE_SIZE) != Some(b"PE\0\0") {
            return Err(PePatchError::Malformed("missing PE signature".into()));
        }
        let file_header_offset = pe_offset + PE_SIGNATURE_SIZE;
        let optional_header_offset = file_header_offset + FILE_HEADER_SIZE;
        let number_of_sections = read_u16(bytes, file_header_offset + 2)
            .ok_or_else(|| PePatchError::Malformed("truncated COFF header".into()))?;
        let optional_header_size = read_u16(bytes, file_header_offset + 16)
            .ok_or_else(|| PePatchError::Malformed("missing optional header size".into()))?;
        if optional_header_size < OPTIONAL_HEADER64_SIZE as u16
            || read_u16(bytes, optional_header_offset) != Some(0x20B)
        {
            return Err(PePatchError::Unsupported(
                "expected a complete PE32+ optional header".into(),
            ));
        }
        let number_of_directories =
            read_u32(bytes, optional_header_offset + OPT_NUMBER_OF_RVA_AND_SIZES)
                .ok_or_else(|| PePatchError::Malformed("missing data-directory count".into()))?;
        let directory = |index: usize| -> Result<DataDirectory, PePatchError> {
            if index as u32 >= number_of_directories {
                return Ok(DataDirectory {
                    address: 0,
                    size: 0,
                });
            }
            let offset = optional_header_offset + OPT_DATA_DIRECTORY + index * DATA_DIRECTORY_SIZE;
            Ok(DataDirectory {
                address: read_u32(bytes, offset)
                    .ok_or_else(|| PePatchError::Malformed("truncated data directory".into()))?,
                size: read_u32(bytes, offset + 4)
                    .ok_or_else(|| PePatchError::Malformed("truncated data directory".into()))?,
            })
        };
        let section_table_offset = optional_header_offset + usize::from(optional_header_size);
        let section_table_end = section_table_offset
            .checked_add(usize::from(number_of_sections) * SECTION_HEADER_SIZE)
            .ok_or_else(|| PePatchError::Malformed("section table overflow".into()))?;
        if section_table_end > bytes.len() {
            return Err(PePatchError::Malformed(
                "section table extends beyond file".into(),
            ));
        }
        let bound_import_directory_offset = if number_of_directories > DIR_BOUND_IMPORT as u32 {
            Some(
                optional_header_offset
                    + OPT_DATA_DIRECTORY
                    + DIR_BOUND_IMPORT * DATA_DIRECTORY_SIZE,
            )
        } else {
            None
        };
        Ok(Self {
            metadata: PeMetadata {
                pe_offset,
                file_header_offset,
                optional_header_offset,
                section_table_offset,
                number_of_sections,
                optional_header_size,
                size_of_headers: read_u32(bytes, optional_header_offset + OPT_SIZE_OF_HEADERS)
                    .ok_or_else(|| PePatchError::Malformed("missing SizeOfHeaders".into()))?,
                size_of_image: read_u32(bytes, optional_header_offset + OPT_SIZE_OF_IMAGE)
                    .ok_or_else(|| PePatchError::Malformed("missing SizeOfImage".into()))?,
                section_alignment: read_u32(bytes, optional_header_offset + OPT_SECTION_ALIGNMENT)
                    .ok_or_else(|| PePatchError::Malformed("missing SectionAlignment".into()))?,
                file_alignment: read_u32(bytes, optional_header_offset + OPT_FILE_ALIGNMENT)
                    .ok_or_else(|| PePatchError::Malformed("missing FileAlignment".into()))?,
                size_of_initialized_data: read_u32(
                    bytes,
                    optional_header_offset + OPT_SIZE_OF_INITIALIZED_DATA,
                )
                .ok_or_else(|| PePatchError::Malformed("missing SizeOfInitializedData".into()))?,
                checksum: read_u32(bytes, optional_header_offset + OPT_CHECKSUM)
                    .ok_or_else(|| PePatchError::Malformed("missing CheckSum".into()))?,
                dll_characteristics: read_u16(bytes, optional_header_offset + 70)
                    .ok_or_else(|| PePatchError::Malformed("missing DllCharacteristics".into()))?,
                security_directory: directory(DIR_SECURITY)?,
                bound_import_directory: directory(DIR_BOUND_IMPORT)?,
                import_directory: directory(DIR_IMPORT)?,
                iat_directory: directory(DIR_IAT)?,
                delay_import_directory: directory(DIR_DELAY_IMPORT)?,
            },
            file_header_offset,
            optional_header_offset,
            section_table_offset,
            bound_import_directory_offset,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_import_image() -> Vec<u8> {
        let mut data = vec![0u8; 0x400];
        data[0..2].copy_from_slice(b"MZ");
        data[DOS_E_LFANEW..DOS_E_LFANEW + 4].copy_from_slice(&0x80u32.to_le_bytes());
        data[0x80..0x84].copy_from_slice(b"PE\0\0");
        let file_header = 0x84;
        data[file_header..file_header + 2].copy_from_slice(&0x8664u16.to_le_bytes());
        data[file_header + 2..file_header + 4].copy_from_slice(&1u16.to_le_bytes());
        data[file_header + 16..file_header + 18].copy_from_slice(&240u16.to_le_bytes());
        data[file_header + 18..file_header + 20].copy_from_slice(&0x0022u16.to_le_bytes());
        let opt = 0x98;
        data[opt..opt + 2].copy_from_slice(&0x20Bu16.to_le_bytes());
        data[opt + 16..opt + 20].copy_from_slice(&0x1000u32.to_le_bytes());
        data[opt + 24..opt + 32].copy_from_slice(&0x1400_0000_0u64.to_le_bytes());
        data[opt + 32..opt + 36].copy_from_slice(&0x1000u32.to_le_bytes());
        data[opt + 36..opt + 40].copy_from_slice(&0x200u32.to_le_bytes());
        data[opt + OPT_SIZE_OF_INITIALIZED_DATA..opt + OPT_SIZE_OF_INITIALIZED_DATA + 4]
            .copy_from_slice(&0x200u32.to_le_bytes());
        data[opt + OPT_SIZE_OF_IMAGE..opt + OPT_SIZE_OF_IMAGE + 4]
            .copy_from_slice(&0x2000u32.to_le_bytes());
        data[opt + OPT_SIZE_OF_HEADERS..opt + OPT_SIZE_OF_HEADERS + 4]
            .copy_from_slice(&0x200u32.to_le_bytes());
        data[opt + 68..opt + 70].copy_from_slice(&2u16.to_le_bytes());
        data[opt + 70..opt + 72].copy_from_slice(&0x8160u16.to_le_bytes());
        data[opt + OPT_NUMBER_OF_RVA_AND_SIZES..opt + OPT_NUMBER_OF_RVA_AND_SIZES + 4]
            .copy_from_slice(&16u32.to_le_bytes());
        let import_directory = opt + OPT_DATA_DIRECTORY + DIR_IMPORT * DATA_DIRECTORY_SIZE;
        data[import_directory..import_directory + 4].copy_from_slice(&0x1100u32.to_le_bytes());
        data[import_directory + 4..import_directory + 8].copy_from_slice(&40u32.to_le_bytes());
        let iat_directory = opt + OPT_DATA_DIRECTORY + DIR_IAT * DATA_DIRECTORY_SIZE;
        data[iat_directory..iat_directory + 4].copy_from_slice(&0x1160u32.to_le_bytes());
        data[iat_directory + 4..iat_directory + 8].copy_from_slice(&16u32.to_le_bytes());
        let section = opt + OPTIONAL_HEADER64_SIZE;
        data[section..section + 6].copy_from_slice(b".idata");
        data[section + 8..section + 12].copy_from_slice(&0x200u32.to_le_bytes());
        data[section + 12..section + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        data[section + 16..section + 20].copy_from_slice(&0x200u32.to_le_bytes());
        data[section + 20..section + 24].copy_from_slice(&0x200u32.to_le_bytes());
        data[section + 36..section + 40].copy_from_slice(&0xC000_0040u32.to_le_bytes());

        let descriptor = 0x300;
        data[descriptor..descriptor + 4].copy_from_slice(&0x1140u32.to_le_bytes());
        data[descriptor + 12..descriptor + 16].copy_from_slice(&0x1180u32.to_le_bytes());
        data[descriptor + 16..descriptor + 20].copy_from_slice(&0x1160u32.to_le_bytes());
        data[0x340..0x348].copy_from_slice(&0x1190u64.to_le_bytes());
        data[0x348..0x350].copy_from_slice(&0u64.to_le_bytes());
        data[0x360..0x368].copy_from_slice(&0x1190u64.to_le_bytes());
        data[0x368..0x370].copy_from_slice(&0u64.to_le_bytes());
        data[0x380..0x389].copy_from_slice(b"chad.dll\0");
        data[0x390..0x392].copy_from_slice(&0u16.to_le_bytes());
        data[0x392..0x39F].copy_from_slice(b"XDspActivate\0");
        data
    }

    fn synthetic_delay_import_image() -> Vec<u8> {
        let mut data = synthetic_import_image();
        data.resize(0x600, 0);

        let opt = 0x98;
        let section = opt + OPTIONAL_HEADER64_SIZE;
        data[opt + OPT_SIZE_OF_INITIALIZED_DATA..opt + OPT_SIZE_OF_INITIALIZED_DATA + 4]
            .copy_from_slice(&0x400u32.to_le_bytes());
        data[section + 8..section + 12].copy_from_slice(&0x400u32.to_le_bytes());
        data[section + 16..section + 20].copy_from_slice(&0x400u32.to_le_bytes());

        let delay_directory = opt + OPT_DATA_DIRECTORY + DIR_DELAY_IMPORT * DATA_DIRECTORY_SIZE;
        data[delay_directory..delay_directory + 4].copy_from_slice(&0x1200u32.to_le_bytes());
        data[delay_directory + 4..delay_directory + 8].copy_from_slice(&64u32.to_le_bytes());

        // RVA-based IMAGE_DELAYLOAD_DESCRIPTOR at RVA 0x1200 / file offset 0x400.
        let descriptor = 0x400;
        data[descriptor..descriptor + 4].copy_from_slice(&1u32.to_le_bytes());
        data[descriptor + 4..descriptor + 8].copy_from_slice(&0x1240u32.to_le_bytes());
        data[descriptor + 8..descriptor + 12].copy_from_slice(&0x1250u32.to_le_bytes());
        data[descriptor + 12..descriptor + 16].copy_from_slice(&0x1260u32.to_le_bytes());
        data[descriptor + 16..descriptor + 20].copy_from_slice(&0x1280u32.to_le_bytes());

        data[0x440..0x449].copy_from_slice(b"chad.dll\0");
        data[0x460..0x468].copy_from_slice(&0x12A0u64.to_le_bytes());
        data[0x468..0x470].copy_from_slice(&0u64.to_le_bytes());
        data[0x480..0x488].copy_from_slice(&0x12A0u64.to_le_bytes());
        data[0x488..0x490].copy_from_slice(&0u64.to_le_bytes());
        data[0x4A0..0x4A2].copy_from_slice(&0u16.to_le_bytes());
        data[0x4A2..0x4AF].copy_from_slice(b"XDspActivate\0");
        data
    }

    fn synthetic_split_import_image() -> Vec<u8> {
        let mut data = synthetic_import_image();
        data.resize(0x600, 0);

        let file_header = 0x84;
        data[file_header + 2..file_header + 4].copy_from_slice(&2u16.to_le_bytes());
        let opt = 0x98;
        data[opt + OPT_SIZE_OF_INITIALIZED_DATA..opt + OPT_SIZE_OF_INITIALIZED_DATA + 4]
            .copy_from_slice(&0x400u32.to_le_bytes());
        data[opt + OPT_SIZE_OF_IMAGE..opt + OPT_SIZE_OF_IMAGE + 4]
            .copy_from_slice(&0x3000u32.to_le_bytes());

        let section = opt + OPTIONAL_HEADER64_SIZE + SECTION_HEADER_SIZE;
        data[section..section + 6].copy_from_slice(b".rdata");
        data[section + 8..section + 12].copy_from_slice(&0x200u32.to_le_bytes());
        data[section + 12..section + 16].copy_from_slice(&0x2000u32.to_le_bytes());
        data[section + 16..section + 20].copy_from_slice(&0x200u32.to_le_bytes());
        data[section + 20..section + 24].copy_from_slice(&0x400u32.to_le_bytes());
        data[section + 36..section + 40].copy_from_slice(&0x4000_0040u32.to_le_bytes());

        let descriptor = 0x300;
        data[descriptor..descriptor + 4].copy_from_slice(&0x2040u32.to_le_bytes());
        data[descriptor + 12..descriptor + 16].copy_from_slice(&0x2080u32.to_le_bytes());
        data[0x440..0x448].copy_from_slice(&0x2090u64.to_le_bytes());
        data[0x448..0x450].copy_from_slice(&0u64.to_le_bytes());
        data[0x480..0x489].copy_from_slice(b"chad.dll\0");
        data[0x490..0x492].copy_from_slice(&0u16.to_le_bytes());
        data[0x492..0x49F].copy_from_slice(b"XDspActivate\0");
        data
    }

    #[test]
    fn patch_preserves_iat_rva_and_unpatch_restores_original_bytes() {
        let original = synthetic_import_image();
        let parsed = parse(&original).unwrap();
        assert_eq!(parsed.import_count(), 1);
        assert_eq!(parsed.imports[0].dll, "chad.dll");
        let result = patch_imports(
            &original,
            &[DescriptorRedirect {
                descriptor_index: 0,
                source_module: "chad.dll".into(),
                target_module: "unvi.dll".into(),
                symbols: vec![SymbolRedirect {
                    source: ImportSymbol::Name {
                        hint: 0,
                        name: "XDspActivate".into(),
                    },
                    alias: "__unvi_chad_XDspActivate".into(),
                }],
            }],
            [0xA5; 32],
        )
        .unwrap();
        let patched = parse(&result.bytes).unwrap();
        assert_eq!(patched.imports[0].dll, "unvi.dll");
        assert_eq!(
            patched.imports[0].entries[0].iat_slot_rva,
            parsed.imports[0].entries[0].iat_slot_rva
        );
        assert!(matches!(
            &patched.imports[0].entries[0].symbol,
            ImportSymbol::Name { name, .. } if name == "__unvi_chad_XDspActivate"
        ));
        let restored = unpatch_imports(&result.bytes).unwrap();
        assert_eq!(restored.original_sha256, [0xA5; 32]);
        assert_eq!(restored.bytes, original);
    }

    #[test]
    fn parses_import_thunks_and_names_in_a_different_section() {
        let info = parse(&synthetic_split_import_image()).unwrap();
        assert_eq!(info.imports.len(), 1);
        assert_eq!(info.imports[0].dll, "chad.dll");
        assert!(matches!(
            &info.imports[0].entries[0].symbol,
            ImportSymbol::Name { name, .. } if name == "XDspActivate"
        ));
        assert_eq!(info.imports[0].entries[0].iat_slot_rva, 0x1160);
    }

    #[test]
    fn parses_ordinal_imports_and_iat_fallback() {
        let mut original = synthetic_import_image();
        original[0x300..0x304].copy_from_slice(&0u32.to_le_bytes());
        original[0x360..0x368].copy_from_slice(&(IMAGE_ORDINAL_FLAG64 | 42).to_le_bytes());

        let info = parse(&original).unwrap();
        assert_eq!(info.imports[0].entries.len(), 1);
        assert_eq!(info.imports[0].entries[0].symbol, ImportSymbol::Ordinal(42));
        assert_eq!(info.imports[0].entries[0].iat_slot_rva, 0x1160);
    }

    #[test]
    fn parses_delay_imports_and_refuses_a_conflicting_normal_redirect() {
        let original = synthetic_delay_import_image();
        let info = parse(&original).unwrap();
        assert_eq!(info.delay_imports.len(), 1);
        assert_eq!(info.delay_imports[0].dll, "chad.dll");
        assert_eq!(info.delay_imports[0].entries.len(), 1);
        assert_eq!(info.delay_imports[0].entries[0].iat_slot_rva, 0x1260);
        assert!(matches!(
            &info.delay_imports[0].entries[0].symbol,
            ImportSymbol::Name { name, .. } if name == "XDspActivate"
        ));

        let error = patch_imports(
            &original,
            &[DescriptorRedirect {
                descriptor_index: 0,
                source_module: "chad.dll".into(),
                target_module: "unvi.dll".into(),
                symbols: vec![SymbolRedirect {
                    source: ImportSymbol::Name {
                        hint: 0,
                        name: "XDspActivate".into(),
                    },
                    alias: "__unvi_chad_XDspActivate".into(),
                }],
            }],
            [0; 32],
        )
        .unwrap_err();
        assert_eq!(error, PePatchError::DelayImportConflict("chad.dll".into()));
    }

    #[test]
    fn signed_images_are_rejected_before_mutation() {
        let mut original = synthetic_import_image();
        original.extend_from_slice(&0x20u32.to_le_bytes());
        original.extend_from_slice(&0x0200u16.to_le_bytes());
        original.extend_from_slice(&0x0002u16.to_le_bytes());
        original.extend_from_slice(&[0u8; 24]);
        let opt = 0x98;
        let security = opt + OPT_DATA_DIRECTORY + DIR_SECURITY * DATA_DIRECTORY_SIZE;
        original[security..security + 4].copy_from_slice(&0x400u32.to_le_bytes());
        original[security + 4..security + 8].copy_from_slice(&0x20u32.to_le_bytes());
        let before = original.clone();
        let error = patch_imports(
            &original,
            &[DescriptorRedirect {
                descriptor_index: 0,
                source_module: "chad.dll".into(),
                target_module: "unvi.dll".into(),
                symbols: vec![SymbolRedirect {
                    source: ImportSymbol::Name {
                        hint: 0,
                        name: "XDspActivate".into(),
                    },
                    alias: "__unvi_chad_XDspActivate".into(),
                }],
            }],
            [0; 32],
        )
        .unwrap_err();
        assert_eq!(error, PePatchError::SignedImage);
        assert_eq!(original, before);
    }
}
