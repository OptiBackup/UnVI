//! Bounded, opt-in capture of distinct title shaders for native pass analysis.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use crate::fingerprint;

const MAX_SHADERS: usize = 4096;
const MAX_BYTES: usize = 128 * 1024 * 1024;

#[derive(Default)]
struct Capture {
    seen: HashSet<(u32, usize, u64)>,
    bytes: usize,
}

pub fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("UNVI_CAPTURE_NATIVE_PASSES").is_some())
}

pub fn shader(stage: u32, code: &[u8]) -> io::Result<()> {
    if !enabled() || !code.starts_with(b"DXBC") {
        return Ok(());
    }
    static STATE: OnceLock<Mutex<Capture>> = OnceLock::new();
    let mut state = STATE
        .get_or_init(|| Mutex::new(Capture::default()))
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    let id = fingerprint(code);
    let key = (stage, id.length, id.fnv1a64);
    if state.seen.contains(&key)
        || state.seen.len() >= MAX_SHADERS
        || code.len() > MAX_BYTES - state.bytes
    {
        return Ok(());
    }
    let folder = Path::new("unvi-native-pass-capture");
    fs::create_dir_all(folder)?;
    let filename = format!("{stage}-{}-{:016x}.dxbc", id.length, id.fnv1a64);
    let path = folder.join(filename);
    // Do not overwrite a previous capture if this directory is reused.
    match OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(mut file) => file.write_all(code)?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if fs::read(&path)? != code {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "shader fingerprint collision",
                ));
            }
        }
        Err(error) => return Err(error),
    }
    state.seen.insert(key);
    state.bytes += code.len();
    Ok(())
}
