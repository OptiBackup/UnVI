//! Reads requests from stdin and writes unpacked blocks to stdout.
//!
//! Request: u8 BC format, u32 decoded size, u32 packed size, packed bytes.
//! Reply: u32 decoded size and the blocks, or u32 0 when the stream is
//! rejected (the reason goes to stderr). All integers are little-endian.

use std::io::{self, Read, Write};

use unvi_formats::bcpack::{self, Tables};

const MAX_BLOCK: usize = 64 * 1024 * 1024;

fn read_u32(input: &mut impl Read) -> io::Result<usize> {
    let mut bytes = [0; 4];
    input.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes) as usize)
}

fn main() -> io::Result<()> {
    let tables = Tables::builtin().map_err(io::Error::other)?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    loop {
        let mut bc = [0];
        match input.read_exact(&mut bc) {
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            other => other?,
        }
        let decoded_size = read_u32(&mut input)?;
        let packed_size = read_u32(&mut input)?;
        if decoded_size > MAX_BLOCK || packed_size > MAX_BLOCK {
            return Err(io::Error::other("request outside offline bound"));
        }
        let mut packed = vec![0; packed_size];
        input.read_exact(&mut packed)?;
        let mut decoded = vec![0; decoded_size];
        match bcpack::decode(bc[0], &packed, &mut decoded, &tables) {
            Ok(()) => {
                output.write_all(&(decoded.len() as u32).to_le_bytes())?;
                output.write_all(&decoded)?;
            }
            Err(error) => {
                eprintln!("BC{} {packed_size} -> {decoded_size}: {error}", bc[0]);
                output.write_all(&0u32.to_le_bytes())?;
            }
        }
        output.flush()?;
    }
}
