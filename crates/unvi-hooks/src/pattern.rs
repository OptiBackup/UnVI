//! Byte-pattern scanning in the style of Hooking.Patterns: IDA-like
//! signatures such as `"48 8B 05 ? ? ? ? 48 85 C0"`.

use std::fmt;

const DOS_E_LFANEW: usize = 0x3C;
/// PE signature size; the file header follows it.
const NT_SIGNATURE: usize = 4;
const FILE_NUMBER_OF_SECTIONS: usize = 2;
const FILE_SIZE_OF_OPTIONAL_HEADER: usize = 16;
const FILE_HEADER: usize = 20;
const SECTION_HEADER: usize = 40;
const SECTION_VIRTUAL_SIZE: usize = 8;
const SECTION_VIRTUAL_ADDRESS: usize = 12;
const SECTION_CHARACTERISTICS: usize = 36;
const IMAGE_SCN_MEM_READ: u32 = 0x4000_0000;
const HEADER_PAGE: usize = 0x1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatternError {
    Empty,
    InvalidToken(String),
    InvalidImage,
}

impl fmt::Display for PatternError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("pattern has no bytes"),
            Self::InvalidToken(token) => write!(f, "invalid pattern token `{token}`"),
            Self::InvalidImage => f.write_str("module base does not hold a PE32+ header"),
        }
    }
}

impl std::error::Error for PatternError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern {
    /// `None` is a wildcard byte.
    bytes: Vec<Option<u8>>,
}

impl Pattern {
    pub fn parse(signature: &str) -> Result<Self, PatternError> {
        let bytes = signature
            .split_whitespace()
            .map(|token| match token {
                "?" | "??" => Ok(None),
                _ if token.len() == 2 => u8::from_str_radix(token, 16)
                    .map(Some)
                    .map_err(|_| PatternError::InvalidToken(token.to_owned())),
                _ => Err(PatternError::InvalidToken(token.to_owned())),
            })
            .collect::<Result<Vec<_>, _>>()?;
        if bytes.is_empty() {
            return Err(PatternError::Empty);
        }
        Ok(Self { bytes })
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    fn matches_at(&self, window: &[u8]) -> bool {
        self.bytes
            .iter()
            .zip(window)
            .all(|(expected, actual)| expected.is_none_or(|byte| byte == *actual))
    }

    /// The longest run of fixed bytes and its offset in the pattern.
    fn anchor(&self) -> (usize, Vec<u8>) {
        let mut best = (0, Vec::new());
        let mut run = (0, Vec::new());
        for (index, byte) in self.bytes.iter().enumerate() {
            match byte {
                Some(byte) => {
                    if run.1.is_empty() {
                        run.0 = index;
                    }
                    run.1.push(*byte);
                    if run.1.len() > best.1.len() {
                        best = run.clone();
                    }
                }
                None => run.1.clear(),
            }
        }
        best
    }

    /// Offsets of every match inside `haystack`.
    pub fn find_all(&self, haystack: &[u8]) -> Vec<usize> {
        let (start, anchor) = self.anchor();
        if anchor.is_empty() {
            return haystack
                .windows(self.bytes.len())
                .enumerate()
                .filter(|(_, window)| self.matches_at(window))
                .map(|(offset, _)| offset)
                .collect();
        }
        // A SIMD search for the fixed run finds the candidates; scanning every byte of a
        // 180 MB image per pattern took about half a second each at startup.
        let finder = memchr::memmem::Finder::new(&anchor);
        let mut matches = Vec::new();
        let mut from = 0;
        while let Some(found) = finder.find(&haystack[from..]) {
            let hit = from + found;
            if let Some(offset) = hit.checked_sub(start)
                && haystack
                    .get(offset..offset + self.bytes.len())
                    .is_some_and(|window| self.matches_at(window))
            {
                matches.push(offset);
            }
            // Advance by one byte so overlapping matches are still reported.
            from = hit + 1;
        }
        matches
    }

    /// Absolute addresses of every match inside the readable sections of
    /// the loaded image at `base`. Sections without read access, such as
    /// `.retplne`, are skipped; matches never span two sections.
    ///
    /// # Safety
    /// `base` must be the base of a PE image mapped in this process.
    pub unsafe fn find_in_module(&self, base: *const u8) -> Result<Vec<usize>, PatternError> {
        // SAFETY: every mapped image keeps at least its first header page readable.
        let header = unsafe { std::slice::from_raw_parts(base, HEADER_PAGE) };
        let sections = readable_sections(header).ok_or(PatternError::InvalidImage)?;
        let mut matches = Vec::new();
        for (rva, size) in sections {
            // SAFETY: the loader maps each section's virtual range with read access.
            let section = unsafe { std::slice::from_raw_parts(base.add(rva), size) };
            matches.extend(
                self.find_all(section)
                    .into_iter()
                    .map(|offset| base as usize + rva + offset),
            );
        }
        Ok(matches)
    }
}

/// `(rva, virtual_size)` of every section with `IMAGE_SCN_MEM_READ`.
fn readable_sections(header: &[u8]) -> Option<Vec<(usize, usize)>> {
    if !header.starts_with(b"MZ") {
        return None;
    }
    let file = read_u32(header, DOS_E_LFANEW)? as usize + NT_SIGNATURE;
    let count = read_u16(header, file + FILE_NUMBER_OF_SECTIONS)? as usize;
    let optional_size = read_u16(header, file + FILE_SIZE_OF_OPTIONAL_HEADER)? as usize;
    let table = file + FILE_HEADER + optional_size;
    (0..count)
        .map(|index| {
            let entry = table + index * SECTION_HEADER;
            Some((
                read_u32(header, entry + SECTION_VIRTUAL_ADDRESS)? as usize,
                read_u32(header, entry + SECTION_VIRTUAL_SIZE)? as usize,
                read_u32(header, entry + SECTION_CHARACTERISTICS)?,
            ))
        })
        .filter(|section| {
            !matches!(section, Some((_, size, flags)) if flags & IMAGE_SCN_MEM_READ == 0 || *size == 0)
        })
        .map(|section| section.map(|(rva, size, _)| (rva, size)))
        .collect()
}

fn read_u16(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        data.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn read_u32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        data.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

/// Target of a RIP-relative operand, as in injector's `ReadRelativeOffset`.
/// `displacement_offset` is where the rel32 starts and `instruction_len`
/// is the full instruction size, e.g. `call rel32` is `(1, 5)`.
///
/// # Safety
/// `instruction` must point to `instruction_len` readable bytes.
pub unsafe fn rip_relative_target(
    instruction: usize,
    displacement_offset: usize,
    instruction_len: usize,
) -> usize {
    // SAFETY: the caller guarantees the instruction bytes are readable.
    let displacement =
        unsafe { std::ptr::read_unaligned((instruction + displacement_offset) as *const i32) };
    (instruction + instruction_len).wrapping_add_signed(displacement as isize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bytes_and_wildcards() {
        let pattern = Pattern::parse("48 8B ? ?? 05").unwrap();
        assert_eq!(
            pattern.bytes,
            [Some(0x48), Some(0x8B), None, None, Some(0x05)]
        );
        assert_eq!(Pattern::parse("  "), Err(PatternError::Empty));
        assert!(Pattern::parse("4G").is_err());
        assert!(Pattern::parse("488B").is_err());
    }

    #[test]
    fn finds_every_match_with_wildcards() {
        let haystack = [0x90, 0xE8, 1, 2, 3, 4, 0xC3, 0xE8, 9, 9, 9, 9, 0xC3];
        let pattern = Pattern::parse("E8 ? ? ? ? C3").unwrap();
        assert_eq!(pattern.find_all(&haystack), [1, 7]);
        assert!(Pattern::parse("CC").unwrap().find_all(&haystack).is_empty());
    }

    #[test]
    fn anchored_search_matches_a_byte_by_byte_scan() {
        let mut state = 0x2545_f491_u32;
        let haystack: Vec<u8> = (0..20_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                [0x00, 0x48, 0x8B, 0xE8, 0xC3][state as usize % 5]
            })
            .collect();
        for signature in [
            "00 00",
            "? 48 8B ? 00",
            "E8 ? ? 00 00 C3",
            "? ?",
            "48 ? 48 ? 48",
        ] {
            let pattern = Pattern::parse(signature).unwrap();
            let expected: Vec<usize> = haystack
                .windows(pattern.len())
                .enumerate()
                .filter(|(_, window)| pattern.matches_at(window))
                .map(|(offset, _)| offset)
                .collect();
            assert_eq!(pattern.find_all(&haystack), expected, "{signature}");
        }
    }

    #[test]
    fn resolves_rel32_call_target() {
        // call -0x10 at offset 0x20 lands at 0x20 + 5 - 0x10.
        let mut code = [0u8; 0x30];
        code[0x20] = 0xE8;
        code[0x21..0x25].copy_from_slice(&(-0x10i32).to_le_bytes());
        let base = code.as_ptr() as usize;
        let target = unsafe { rip_relative_target(base + 0x20, 1, 5) };
        assert_eq!(target, base + 0x15);
    }

    #[test]
    fn scans_the_current_module() {
        unsafe extern "system" {
            fn GetModuleHandleW(name: *const u16) -> *const u8;
        }
        // SAFETY: a null name returns the base of the running executable.
        let base = unsafe { GetModuleHandleW(std::ptr::null()) };
        static MARKER: [u8; 8] = [0x55, 0x6E, 0x56, 0x49, 0xA5, 0x5A, 0xC3, 0x3C];
        let pattern = Pattern::parse("55 6E 56 49 A5 5A C3 3C").unwrap();
        // SAFETY: `base` is the mapped image of this test binary.
        let matches = unsafe { pattern.find_in_module(base) }.unwrap();
        assert!(matches.contains(&(MARKER.as_ptr() as usize)));
    }

    /// Run with `UNVI_GAME_EXE=<path> cargo test -p unvi-hooks -- --ignored`.
    #[test]
    #[ignore]
    fn finds_d3d12_device_call_in_game_file() {
        // IAT slot of `D3D12XboxCreateDevice` in the reference dump.
        const IAT_RVA: u32 = 0x0679_3C18;
        let path = std::env::var("UNVI_GAME_EXE").expect("UNVI_GAME_EXE is not set");
        let data = std::fs::read(path).unwrap();
        let image = unvi_pe::ImageInfo::parse(&data).unwrap();
        let text = image.sections.iter().find(|s| s.name == ".text").unwrap();
        let start = text.file_offset as usize;
        let bytes = &data[start..start + text.file_size as usize];
        let rel32_hits = |signature: &str, len: usize, target: u32| -> Vec<u32> {
            Pattern::parse(signature)
                .unwrap()
                .find_all(bytes)
                .into_iter()
                .filter(|&offset| {
                    let field = offset + len - 4;
                    let displacement =
                        i32::from_le_bytes(bytes[field..field + 4].try_into().unwrap());
                    let next = text.rva + (offset + len) as u32;
                    next.wrapping_add_signed(displacement) == target
                })
                .map(|offset| text.rva + offset as u32)
                .collect()
        };
        // The linker routes the import through a `jmp [rip+iat]` thunk.
        let thunks = rel32_hits("FF 25 ? ? ? ?", 6, IAT_RVA);
        let calls: Vec<u32> = thunks
            .iter()
            .flat_map(|&thunk| rel32_hits("E8 ? ? ? ?", 5, thunk))
            .collect();
        println!("D3D12XboxCreateDevice thunks {thunks:x?}, callsites {calls:x?}");
        assert!(!calls.is_empty());
    }
}
