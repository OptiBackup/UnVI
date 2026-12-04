//! Descriptor-table ranges of a serialized root signature (`RTS0`, versions 1.0 and 1.1).
//!
//! Hand-written replacements must declare the register the title root puts at
//! each table position, so the ranges are read from the blob the title passes.

/// One descriptor range: D3D12 range type (0 SRV, 1 UAV, 2 CBV, 3 sampler).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub kind: u32,
    pub count: u32,
    pub register: u32,
    pub space: u32,
}

impl std::fmt::Display for Range {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let letter = ["t", "u", "b", "s"].get(self.kind as usize).unwrap_or(&"?");
        write!(
            f,
            "{letter}{}x{}/space{}",
            self.register, self.count, self.space
        )
    }
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// The `RTS0` payload of a DXBC container, or the blob itself when it is bare.
fn payload(blob: &[u8]) -> Option<&[u8]> {
    if blob.get(..4) != Some(b"DXBC") {
        return Some(blob);
    }
    let parts = u32_at(blob, 28)? as usize;
    (0..parts).find_map(|part| {
        let at = u32_at(blob, 32 + 4 * part)? as usize;
        let size = u32_at(blob, at + 4)? as usize;
        (blob.get(at..at + 4)? == b"RTS0").then(|| blob.get(at + 8..at + 8 + size))?
    })
}

/// The ranges of each root parameter, in parameter order; empty for non-tables.
pub fn tables(blob: &[u8]) -> Option<Vec<Vec<Range>>> {
    let rts = payload(blob)?;
    let version = u32_at(rts, 0)?;
    let range_size = match version {
        1 => 20,
        2 => 24,
        _ => return None,
    };
    let (count, params) = (u32_at(rts, 4)? as usize, u32_at(rts, 8)? as usize);
    (0..count)
        .map(|index| {
            let at = params + 12 * index;
            if u32_at(rts, at)? != 0 {
                return Some(Vec::new());
            }
            let table = u32_at(rts, at + 8)? as usize;
            let (ranges, first) = (
                u32_at(rts, table)? as usize,
                u32_at(rts, table + 4)? as usize,
            );
            (0..ranges)
                .map(|range| {
                    let at = first + range_size * range;
                    Some(Range {
                        kind: u32_at(rts, at)?,
                        count: u32_at(rts, at + 4)?,
                        register: u32_at(rts, at + 8)?,
                        space: u32_at(rts, at + 12)?,
                    })
                })
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_title_table_of_a_version_1_1_root() {
        // A title root seen in v162: a table (t2, b0 in space1) and root constants b500.
        let mut rts = Vec::new();
        for word in [2u32, 2, 0x18, 0, 0x74, 0x801] {
            rts.extend(word.to_le_bytes());
        }
        for word in [0u32, 0, 0x30, 1, 0, 0x68] {
            rts.extend(word.to_le_bytes());
        }
        for word in [2u32, 0x38] {
            rts.extend(word.to_le_bytes());
        }
        for word in [0u32, 1, 2, 1, 1, u32::MAX, 2, 1, 0, 1, 1, u32::MAX] {
            rts.extend(word.to_le_bytes());
        }
        for word in [500u32, 0, 2] {
            rts.extend(word.to_le_bytes());
        }
        let parsed = tables(&rts).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed[0]
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["t2x1/space1", "b0x1/space1"]
        );
        assert!(parsed[1].is_empty());
        assert!(tables(b"DXBC").is_none());
    }
}
