//! Index of offline GDeflate sidecars for console-compressed file ranges.
//!
//! `index.tsv` lists packs (`P`, name, size, SHA-256) and ranges (`R`, console
//! path, source offset, source size, decoded size, console compression bits,
//! pack, pack offset, pack size, decoded SHA-256). Every pack is hashed before
//! any range is used.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_HASH_HANDLE, BCRYPT_SHA256_ALG_HANDLE, BCryptCreateHash, BCryptDestroyHash,
    BCryptFinishHash, BCryptHashData,
};

/// Console request option bits that select Zlib (bit 0) and BCPack (bits 1-4).
pub const COMPRESSION_BITS: u64 = 0x1f;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    path: String,
    source_offset: u64,
    source_size: u32,
    decoded_size: u32,
    compression: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub pack: usize,
    pub offset: u64,
    pub size: u32,
    pub decoded_sha256: [u8; 32],
}

#[derive(Debug)]
pub struct Index {
    packs: Vec<PathBuf>,
    ranges: HashMap<Key, Range>,
}

fn normalize(path: &str) -> String {
    path.to_ascii_uppercase()
}

pub(super) fn sha256_file(path: &Path) -> Result<[u8; 32], String> {
    struct Hash(BCRYPT_HASH_HANDLE);
    impl Drop for Hash {
        fn drop(&mut self) {
            unsafe { BCryptDestroyHash(self.0) };
        }
    }
    let mut handle = std::ptr::null_mut();
    let status = unsafe {
        BCryptCreateHash(
            BCRYPT_SHA256_ALG_HANDLE,
            &mut handle,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
            0,
            0,
        )
    };
    if status < 0 {
        return Err(format!("BCryptCreateHash failed: {status:#x}"));
    }
    let hash = Hash(handle);
    let mut file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut buffer = vec![0; 1 << 20];
    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        let status = unsafe { BCryptHashData(hash.0, buffer.as_ptr(), n as u32, 0) };
        if status < 0 {
            return Err(format!("BCryptHashData failed: {status:#x}"));
        }
    }
    let mut digest = [0; 32];
    let status = unsafe { BCryptFinishHash(hash.0, digest.as_mut_ptr(), 32, 0) };
    if status < 0 {
        return Err(format!("BCryptFinishHash failed: {status:#x}"));
    }
    Ok(digest)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn digest(field: &str, line: usize) -> Result<[u8; 32], String> {
    let invalid = || format!("index.tsv:{line}: invalid SHA-256");
    if field.len() != 64 || !field.is_ascii() {
        return Err(invalid());
    }
    let mut out = [0; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&field[i * 2..i * 2 + 2], 16).map_err(|_| invalid())?;
    }
    Ok(out)
}

fn number<T: std::str::FromStr>(field: &str, line: usize) -> Result<T, String> {
    field
        .parse()
        .map_err(|_| format!("index.tsv:{line}: invalid number {field:?}"))
}

impl Index {
    /// Loads `dir/index.tsv` and verifies every pack it names.
    pub fn load(dir: &Path) -> Result<Index, String> {
        let text = std::fs::read_to_string(dir.join("index.tsv"))
            .map_err(|e| format!("{}: {e}", dir.join("index.tsv").display()))?;
        // `stamps.tsv` (name, size, last write in ns since 1970, SHA-256) is written by the
        // offline bundler after it hashed each pack; a pack matching its stamp is not rehashed,
        // because hashing 100 GB at startup outlasts the title's 30 s watchdog.
        let stamps = std::fs::read_to_string(dir.join("stamps.tsv")).unwrap_or_default();
        let stamps: HashMap<&str, (&str, &str, &str)> = stamps
            .lines()
            .filter_map(|line| match line.split('\t').collect::<Vec<_>>()[..] {
                [name, size, written, sha] => Some((name, (size, written, sha))),
                _ => None,
            })
            .collect();
        let mut packs = Vec::new();
        let mut sizes = Vec::new();
        let mut ranges = HashMap::new();
        for (at, line) in text.lines().enumerate() {
            let line_number = at + 1;
            let fields: Vec<&str> = line.split('\t').collect();
            match fields.as_slice() {
                ["P", name, size, sha] => {
                    if name.is_empty() || name.contains(['/', '\\', ':']) || name.contains("..") {
                        return Err(format!("index.tsv:{line_number}: invalid pack name"));
                    }
                    let path = dir.join(name);
                    let size: u64 = number(size, line_number)?;
                    let metadata =
                        std::fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                    let actual = metadata.len();
                    if actual != size {
                        return Err(format!(
                            "{}: size {actual}, expected {size}",
                            path.display()
                        ));
                    }
                    let written = metadata
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|age| age.as_nanos().to_string());
                    let stamped = stamps.get(name).is_some_and(|&(s, w, h)| {
                        s == size.to_string()
                            && Some(w) == written.as_deref()
                            && h.eq_ignore_ascii_case(sha)
                    });
                    if stamped {
                        tracing::info!(pack = %path.display(), "sidecar pack matches its offline stamp; not rehashed");
                    } else {
                        let digest = hex(&sha256_file(&path)?);
                        if !digest.eq_ignore_ascii_case(sha) {
                            return Err(format!(
                                "{}: SHA-256 {digest}, expected {sha}",
                                path.display()
                            ));
                        }
                    }
                    packs.push(path);
                    sizes.push(size);
                }
                [
                    "R",
                    path,
                    source_offset,
                    source_size,
                    decoded_size,
                    compression,
                    pack,
                    offset,
                    size,
                    sha,
                ] => {
                    let key = Key {
                        path: normalize(path),
                        source_offset: number(source_offset, line_number)?,
                        source_size: number(source_size, line_number)?,
                        decoded_size: number(decoded_size, line_number)?,
                        compression: number(compression, line_number)?,
                    };
                    let range = Range {
                        pack: number(pack, line_number)?,
                        offset: number(offset, line_number)?,
                        size: number(size, line_number)?,
                        decoded_sha256: digest(sha, line_number)?,
                    };
                    let fits = sizes.get(range.pack).is_some_and(|&pack_size| {
                        range
                            .offset
                            .checked_add(u64::from(range.size))
                            .is_some_and(|end| end <= pack_size)
                    });
                    if key.compression == 0
                        || key.compression & !COMPRESSION_BITS != 0
                        || key.source_size == 0
                        || key.decoded_size == 0
                        || range.size == 0
                        || !fits
                    {
                        return Err(format!("index.tsv:{line_number}: invalid range"));
                    }
                    if ranges.insert(key, range).is_some() {
                        return Err(format!("index.tsv:{line_number}: duplicate range"));
                    }
                }
                _ => return Err(format!("index.tsv:{line_number}: unrecognized record")),
            }
        }
        Ok(Index { packs, ranges })
    }

    /// Adds the packs and ranges of another sidecar directory; a range both
    /// directories list is refused rather than silently picked.
    pub fn merge(&mut self, other: Index) -> Result<(), String> {
        let base = self.packs.len();
        self.packs.extend(other.packs);
        for (key, mut range) in other.ranges {
            range.pack += base;
            if self.ranges.insert(key.clone(), range).is_some() {
                return Err(format!(
                    "{} at {}: range in two sidecar directories",
                    key.path, key.source_offset
                ));
            }
        }
        Ok(())
    }

    pub fn packs(&self) -> &[PathBuf] {
        &self.packs
    }

    /// The sidecar for one console request, matched on every recorded field.
    pub fn find(
        &self,
        path: &str,
        source_offset: u64,
        source_size: u32,
        decoded_size: u32,
        options: u64,
    ) -> Option<Range> {
        let key = Key {
            path: normalize(path),
            source_offset,
            source_size,
            decoded_size,
            compression: options & COMPRESSION_BITS,
        };
        self.ranges.get(&key).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(index: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.bin"), b"abc").unwrap();
        std::fs::write(dir.path().join("index.tsv"), index).unwrap();
        dir
    }

    // SHA-256("abc").
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn ranges_match_on_every_field() {
        let dir = fixture(&format!(
            "P\ta.bin\t3\t{ABC}\nR\tG:\\common.rpf\t4096\t100\t65536\t1\t0\t1\t2\t{ABC}\n"
        ));
        let index = Index::load(dir.path()).unwrap();
        let hit = Range {
            pack: 0,
            offset: 1,
            size: 2,
            decoded_sha256: digest(ABC, 0).unwrap(),
        };
        assert_eq!(
            index.find("g:\\COMMON.rpf", 4096, 100, 65536, 0x200001),
            Some(hit)
        );
        assert_eq!(
            index.find("G:\\common.rpf", 4096, 100, 65536, 0x20000e),
            None
        );
        assert_eq!(index.find("G:\\common.rpf", 4097, 100, 65536, 1), None);
        assert_eq!(index.find("G:\\common.rpf", 4096, 100, 65535, 1), None);
    }

    #[test]
    fn stamped_packs_skip_the_hash_only_while_unchanged() {
        // a.bin holds "abc", not the zero hash the index names: only a matching stamp passes.
        let zero = "0".repeat(64);
        let dir = fixture(&format!("P\ta.bin\t3\t{zero}\n"));
        let written = std::fs::metadata(dir.path().join("a.bin"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let stamps = dir.path().join("stamps.tsv");
        std::fs::write(&stamps, format!("a.bin\t3\t{written}\t{zero}\n")).unwrap();
        assert!(Index::load(dir.path()).is_ok());
        std::fs::write(&stamps, format!("a.bin\t3\t{}\t{zero}\n", written + 100)).unwrap();
        assert!(Index::load(dir.path()).is_err());
        std::fs::write(&stamps, format!("a.bin\t3\t{written}\t{ABC}\n")).unwrap();
        assert!(Index::load(dir.path()).is_err());
    }

    #[test]
    fn merged_directories_renumber_packs_and_refuse_overlaps() {
        let range =
            |path: &str| format!("P\ta.bin\t3\t{ABC}\nR\t{path}\t0\t1\t1\t1\t0\t0\t3\t{ABC}\n");
        let (first, second) = (fixture(&range(r"G:\x")), fixture(&range(r"G:\y")));
        let mut index = Index::load(first.path()).unwrap();
        index.merge(Index::load(second.path()).unwrap()).unwrap();
        assert_eq!(
            index.packs(),
            [first.path().join("a.bin"), second.path().join("a.bin")]
        );
        assert_eq!(index.find(r"g:\y", 0, 1, 1, 1).unwrap().pack, 1);
        assert_eq!(index.find(r"G:\x", 0, 1, 1, 1).unwrap().pack, 0);
        assert!(index.merge(Index::load(second.path()).unwrap()).is_err());
    }

    #[test]
    #[ignore = "requires UNVI_DSTORAGE_SIDECARS with a bundled index"]
    fn bundled_index_loads() {
        let dir = std::env::var_os("UNVI_DSTORAGE_SIDECARS").expect("UNVI_DSTORAGE_SIDECARS");
        let index = Index::load(Path::new(&dir)).unwrap();
        println!(
            "{} packs, {} ranges",
            index.packs().len(),
            index.ranges.len()
        );
        assert!(!index.ranges.is_empty());
    }

    #[test]
    fn invalid_packs_and_ranges_are_rejected() {
        let bad_hash = ABC.replace('b', "c");
        for index in [
            format!("P\ta.bin\t3\t{bad_hash}\n"),
            format!("P\ta.bin\t4\t{ABC}\n"),
            format!("P\t..\\a.bin\t3\t{ABC}\n"),
            format!("P\ta.bin\t3\t{ABC}\nR\tG:\\x\t0\t1\t1\t1\t0\t2\t2\t{ABC}\n"),
            format!("P\ta.bin\t3\t{ABC}\nR\tG:\\x\t0\t1\t1\t0\t0\t0\t1\t{ABC}\n"),
            format!("P\ta.bin\t3\t{ABC}\nR\tG:\\x\t0\t1\t1\t1\t1\t0\t1\t{ABC}\n"),
            format!(
                "P\ta.bin\t3\t{ABC}\nR\tG:\\x\t0\t1\t1\t1\t0\t0\t1\t{ABC}\nR\tG:\\x\t0\t1\t1\t1\t0\t1\t1\t{ABC}\n"
            ),
            format!("P\ta.bin\t3\t{ABC}\nR\tG:\\x\t0\t1\t1\t1\t0\t0\t1\tzz\n"),
            "X\n".to_owned(),
        ] {
            assert!(Index::load(fixture(&index).path()).is_err(), "{index}");
        }
    }
}
