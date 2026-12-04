//! XGameSave for the offline local user: saves kept on disk next to the title.
//!
//! Part of the approved offline-user exception (see `offline_user`): Windows'
//! save service rejects a user it did not sign in (`XGameSaveInitializeProvider`
//! fails with 0x8924010C), and the title cannot start without a save provider.
//!
//! A provider is a folder per service configuration under `saves/<xuid>/`, a
//! container a folder in it. An update is all or nothing: it writes a complete
//! new version (`v<N>.new/`, unchanged blobs hard-linked), flushed, and one
//! directory rename commits it (`v<N>`). A crash leaves the old version or
//! the new one, never a mix; leftovers are removed on sight.

use std::ffi::{CStr, CString, c_char, c_void};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::offline_user::{Guid, HRESULT, Object, finish, put, result};

pub(super) const PROVIDER: Guid = Guid(
    0x704c_3f58,
    0xe629,
    0x4cc2,
    [0xb1, 0x97, 0x30, 0x51, 0x1b, 0x99, 0x6f, 0xe2],
);
/// As GTA VI asks for it; its slots take the public API's arguments.
pub(super) const IID_2026: Guid = Guid(
    0x1bff_f3af,
    0xf14a,
    0x40a3,
    [0x8e, 0x35, 0x9a, 0xda, 0x90, 0x65, 0x93, 0xf9],
);

const S_OK: HRESULT = 0;
const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;
const E_NOTIMPL: HRESULT = 0x8000_4001_u32 as i32;
const E_NOT_SUFFICIENT_BUFFER: HRESULT = 0x8007_007a_u32 as i32;
// The public API's error codes.
const INVALID_CONTAINER_NAME: HRESULT = 0x8083_0001_u32 as i32;
const NO_ACCESS: HRESULT = 0x8083_0002_u32 as i32;
const OUT_OF_LOCAL_STORAGE: HRESULT = 0x8083_0003_u32 as i32;
const UPDATE_TOO_BIG: HRESULT = 0x8083_0005_u32 as i32;
const QUOTA_EXCEEDED: HRESULT = 0x8083_0006_u32 as i32;
const BUFFER_TOO_SMALL: HRESULT = 0x8083_0007_u32 as i32;
const BLOB_NOT_FOUND: HRESULT = 0x8083_0008_u32 as i32;

/// Per user and title, as documented.
const QUOTA: u64 = 256 << 20;
/// What one update may write in all, as documented.
const MAX_UPDATE: usize = 16 << 20;
const MANIFEST: &str = "manifest";
/// Readable part of a container's folder name, at most.
const READABLE: usize = 100;
/// The offline user's id (`offline_user`), naming its folder.
const XUID: u64 = 0x0009_0000_0000_0001;

/// Every save operation, so none sees another's half-made version.
static SAVES: Mutex<()> = Mutex::new(());

fn saves_lock() -> std::sync::MutexGuard<'static, ()> {
    SAVES.lock().unwrap_or_else(|e| e.into_inner())
}

fn text(name: *const c_char) -> Option<String> {
    (!name.is_null()).then(|| {
        unsafe { CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned()
    })
}

/// `name` as a file name: letters, digits, `-` and `_` stay, every other byte
/// becomes `%XX`. The result never contains a dot.
fn file_name(name: &str) -> String {
    name.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The container's folder: its name made safe, cut short, then `~` and a hash
/// of the exact name (64-bit FNV-1a, stable across builds).
fn container_dir(root: &Path, name: &str) -> PathBuf {
    let hash = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    let mut readable = file_name(name);
    readable.truncate(READABLE);
    root.join(format!("{readable}~{hash:016x}"))
}

/// Documented: the path part letters, digits, `_` and `/`; the file part
/// letters, digits, `_`, `.` and `-`, not empty, not ending in `.`, no `..`.
fn valid_container(name: &str) -> bool {
    let (path, file) = name.rsplit_once('/').unwrap_or(("", name));
    name.len() <= 256
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'/')
        && !file.is_empty()
        && !file.ends_with('.')
        && !file.contains("..")
        && file
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// A committed version of a container.
struct Version {
    dir: PathBuf,
    number: u64,
    name: String,
    display: String,
    /// Blob names; blob `i` is the file `i`.
    blobs: Vec<String>,
}

impl Version {
    fn blob(&self, i: usize) -> PathBuf {
        self.dir.join(i.to_string())
    }

    fn sizes(&self) -> Vec<(String, u64)> {
        let size = |i| std::fs::metadata(self.blob(i)).map_or(0, |m| m.len());
        self.blobs
            .iter()
            .enumerate()
            .map(|(i, n)| (n.clone(), size(i)))
            .collect()
    }
}

/// Length-prefixed strings (u32 LE): container name, display name, blob names.
fn manifest(name: &str, display: &str, blobs: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    for s in [name, display].into_iter().chain(blobs.iter().copied()) {
        out.extend_from_slice(&(s.len() as u32).to_le_bytes());
        out.extend_from_slice(s.as_bytes());
    }
    out
}

fn parse_manifest(bytes: &[u8]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let (len, tail) = rest.split_first_chunk::<4>()?;
        let len = u32::from_le_bytes(*len) as usize;
        out.push(String::from_utf8(tail.get(..len)?.to_vec()).ok()?);
        rest = &tail[len..];
    }
    (out.len() >= 2).then_some(out)
}

/// The newest committed version, removing what a crash left behind.
fn current(dir: &Path) -> std::io::Result<Option<Version>> {
    let mut committed = Vec::new();
    for entry in std::fs::read_dir(dir)?.flatten() {
        let file = entry.file_name();
        let file = file.to_string_lossy();
        if file.ends_with(".new") {
            std::fs::remove_dir_all(entry.path())?;
        } else if let Some(n) = file.strip_prefix('v').and_then(|n| n.parse::<u64>().ok()) {
            committed.push(n);
        }
    }
    committed.sort_unstable();
    let Some(&number) = committed.last() else {
        return Ok(None);
    };
    let version = dir.join(format!("v{number}"));
    let bad = || std::io::Error::new(std::io::ErrorKind::InvalidData, "bad save manifest");
    let manifest = std::fs::read(version.join(MANIFEST)).map_err(|_| bad())?;
    let mut names = parse_manifest(&manifest).ok_or_else(bad)?;
    let blobs = names.split_off(2);
    let [name, display] = <[String; 2]>::try_from(names).map_err(|_| bad())?;
    for old in &committed[..committed.len() - 1] {
        std::fs::remove_dir_all(dir.join(format!("v{old}")))?;
    }
    Ok(Some(Version {
        dir: version,
        number,
        name,
        display,
        blobs,
    }))
}

/// The version of container `name`; none for a missing one or another name
/// that hashes alike.
fn current_named(dir: &Path, name: &str) -> std::io::Result<Option<Version>> {
    match current(dir) {
        Ok(v) => Ok(v.filter(|v| v.name == name)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// A blob of a new version: new data, or the previous version's file.
enum Source<'a> {
    Data(&'a [u8]),
    Kept(PathBuf),
}

/// Writes version `number` of the container in `dir` and commits it.
fn commit(
    dir: &Path,
    number: u64,
    name: &str,
    display: &str,
    blobs: &[(&str, Source<'_>)],
) -> std::io::Result<()> {
    let staged = dir.join(format!("v{number}.new"));
    if staged.exists() {
        std::fs::remove_dir_all(&staged)?;
    }
    std::fs::create_dir_all(&staged)?;
    let write = |path: PathBuf, data: &[u8]| -> std::io::Result<()> {
        let mut file = std::fs::File::create(path)?;
        file.write_all(data)?;
        file.sync_all()
    };
    for (i, (_, source)) in blobs.iter().enumerate() {
        let path = staged.join(i.to_string());
        match source {
            Source::Data(data) => write(path, data)?,
            // Files are never changed in place, so sharing one is safe.
            Source::Kept(from) => {
                std::fs::hard_link(from, &path).or_else(|_| std::fs::copy(from, &path).map(drop))?
            }
        }
    }
    let names: Vec<&str> = blobs.iter().map(|(n, _)| *n).collect();
    write(staged.join(MANIFEST), &manifest(name, display, &names))?;
    std::fs::rename(&staged, dir.join(format!("v{number}")))
}

/// The containers under a provider's root, by exact name.
fn containers(root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        let file = entry.file_name().to_string_lossy().into_owned();
        if !path.is_dir() {
            continue;
        }
        if file.ends_with(".gone") {
            let _ = std::fs::remove_dir_all(&path);
        } else if file.contains('~') {
            if let Ok(Some(v)) = current(&path) {
                out.push((v.name, path));
            }
        }
    }
    out.sort();
    out
}

fn used_bytes(root: &Path) -> u64 {
    containers(root)
        .iter()
        .filter_map(|(name, dir)| current_named(dir, name).ok().flatten())
        .map(|v| v.sizes().iter().map(|(_, size)| size).sum::<u64>())
        .sum()
}

struct Provider {
    root: PathBuf,
}
struct Container {
    name: String,
    dir: PathBuf,
}
struct Update {
    name: String,
    dir: PathBuf,
    display: Option<String>,
    /// Blob writes (`Some`) and deletions (`None`), in order.
    changes: Vec<(String, Option<Vec<u8>>)>,
}

fn get<'a, T>(handle: *const T) -> Option<&'a T> {
    // SAFETY: handles are boxes we created and the title has not closed.
    unsafe { handle.as_ref() }
}
fn give<T>(value: T) -> *mut T {
    Box::into_raw(Box::new(value))
}
fn take<T>(handle: *mut T) {
    if !handle.is_null() {
        drop(unsafe { Box::from_raw(handle) });
    }
}
/// Handles are null on failure, as documented; titles close whatever they hold.
fn clear<T>(out: *mut *mut T) {
    let _ = put(out, std::ptr::null_mut());
}

/// `saves/` next to the title executable.
fn saves_root() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.join("saves"))
}

impl Provider {
    /// The provider for the user and `config` (the service configuration id);
    /// an empty id names no configuration, like none.
    fn open(saves: &Path, config: Option<&str>) -> Result<Provider, HRESULT> {
        let config = config.filter(|c| !c.is_empty()).unwrap_or("default");
        let root = saves.join(format!("{XUID:016X}")).join(file_name(config));
        std::fs::create_dir_all(&root).map_err(|_| NO_ACCESS)?;
        Ok(Provider { root })
    }

    fn remaining(&self) -> u64 {
        let _saves = saves_lock();
        QUOTA.saturating_sub(used_bytes(&self.root))
    }

    fn container(&self, name: &str) -> Container {
        Container {
            name: name.to_owned(),
            dir: container_dir(&self.root, name),
        }
    }
}

fn io_error(dir: &Path, e: &std::io::Error) -> HRESULT {
    unvi_diagnostics::record(
        unvi_diagnostics::Severity::Warning,
        "offline-saves",
        format!("{}: {e}", dir.display()),
    );
    if e.kind() == std::io::ErrorKind::StorageFull {
        OUT_OF_LOCAL_STORAGE
    } else {
        NO_ACCESS
    }
}

impl Update {
    /// Applies the update as one new version of the container.
    fn submit(&self) -> HRESULT {
        let _saves = saves_lock();
        let current = match current(&self.dir) {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return io_error(&self.dir, &e),
        };
        if current.as_ref().is_some_and(|v| v.name != self.name) {
            // Another container's name hashes alike: never mix the two.
            return NO_ACCESS;
        }
        let mut blobs: Vec<(&str, Source<'_>)> = current
            .iter()
            .flat_map(|v| {
                v.blobs
                    .iter()
                    .enumerate()
                    .map(|(i, n)| (n.as_str(), Source::Kept(v.blob(i))))
            })
            .collect();
        for (name, data) in &self.changes {
            blobs.retain(|(n, _)| n != name);
            if let Some(data) = data {
                blobs.push((name, Source::Data(data)));
            }
        }
        blobs.sort_by(|a, b| a.0.cmp(b.0));
        let written: usize = blobs
            .iter()
            .map(|(_, s)| match s {
                Source::Data(d) => d.len(),
                Source::Kept(_) => 0,
            })
            .sum();
        if written > MAX_UPDATE {
            return UPDATE_TOO_BIG;
        }
        let replaced: u64 = current.as_ref().map_or(0, |v| {
            let sizes = v.sizes();
            let changed = sizes
                .iter()
                .filter(|(n, _)| self.changes.iter().any(|(c, _)| c == n));
            changed.map(|(_, size)| size).sum()
        });
        let root = self.dir.parent().unwrap_or(&self.dir);
        if written as u64 > QUOTA.saturating_sub(used_bytes(root)) + replaced {
            return QUOTA_EXCEEDED;
        }
        let display = self
            .display
            .as_deref()
            .or(current.as_ref().map(|v| v.display.as_str()));
        let number = current.as_ref().map_or(1, |v| v.number + 1);
        if let Err(e) = commit(&self.dir, number, &self.name, display.unwrap_or(""), &blobs) {
            return io_error(&self.dir, &e);
        }
        // The old version is garbage now; a crash here leaves it for later.
        if let Some(old) = &current {
            let _ = std::fs::remove_dir_all(&old.dir);
        }
        S_OK
    }
}

/// Deletes a container: renamed away (one step), then removed.
fn delete(root: &Path, name: &str) -> HRESULT {
    let _saves = saves_lock();
    let dir = container_dir(root, name);
    match current_named(&dir, name) {
        Ok(Some(_)) => {}
        Ok(None) => return S_OK,
        Err(e) => return io_error(&dir, &e),
    }
    let gone = dir.with_extension("gone");
    let _ = std::fs::remove_dir_all(&gone);
    if let Err(e) = std::fs::rename(&dir, &gone) {
        return io_error(&dir, &e);
    }
    let _ = std::fs::remove_dir_all(&gone);
    S_OK
}

/// Reads the named blobs (all of them for `None`) of a container.
fn read(c: &Container, names: Option<Vec<String>>) -> Result<Vec<(String, Vec<u8>)>, HRESULT> {
    let _saves = saves_lock();
    let version = current_named(&c.dir, &c.name)
        .map_err(|e| io_error(&c.dir, &e))?
        .ok_or(BLOB_NOT_FOUND)?;
    let names = names.unwrap_or_else(|| version.blobs.clone());
    names
        .into_iter()
        .map(|name| {
            let i = version
                .blobs
                .iter()
                .position(|b| *b == name)
                .ok_or(BLOB_NOT_FOUND)?;
            let data = std::fs::read(version.blob(i)).map_err(|e| io_error(&c.dir, &e))?;
            Ok((name, data))
        })
        .collect()
}

/// One blob as the public API lays it out: name, size, data.
const BLOB: usize = 24;

/// The blob array, then each name (NUL-terminated) and its data, with
/// pointers `base` plus offset.
fn layout(blobs: &[(String, Vec<u8>)], base: usize) -> Vec<u8> {
    let mut out = vec![0u8; blobs.len() * BLOB];
    for (i, (name, data)) in blobs.iter().enumerate() {
        let name_at = base + out.len();
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        let data_at = base + out.len();
        out.extend_from_slice(data);
        let entry = &mut out[i * BLOB..(i + 1) * BLOB];
        entry[..8].copy_from_slice(&name_at.to_le_bytes());
        entry[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
        entry[16..].copy_from_slice(&data_at.to_le_bytes());
    }
    out
}

/// The names a title passes (`count` strings, or all blobs if null).
fn names(names: *const *const c_char, count: u32) -> Option<Vec<String>> {
    if names.is_null() {
        return None;
    }
    let names = unsafe { std::slice::from_raw_parts(names, count as usize) };
    Some(names.iter().map(|&n| text(n).unwrap_or_default()).collect())
}

type This = *const Object;
type ContainerCallback = unsafe extern "system" fn(*const ContainerInfo, *mut c_void) -> bool;
type BlobCallback = unsafe extern "system" fn(*const BlobInfo, *mut c_void) -> bool;

#[repr(C)]
struct ContainerInfo {
    name: *const c_char,
    display_name: *const c_char,
    blob_count: u32,
    total_size: u64,
    last_modified: i64,
    needs_sync: bool,
}

#[repr(C)]
struct BlobInfo {
    name: *const c_char,
    size: u32,
}

fn cstring(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap_or_default()
}

/// Calls `callback` with each container passing `keep` until it returns
/// false; never under our lock (it may call us).
fn report(
    root: &Path,
    keep: impl Fn(&str) -> bool,
    context: *mut c_void,
    callback: ContainerCallback,
) {
    let infos: Vec<(CString, CString, u32, u64, i64)> = {
        let _saves = saves_lock();
        containers(root)
            .into_iter()
            .filter(|(name, _)| keep(name))
            .filter_map(|(name, dir)| current_named(&dir, &name).ok().flatten())
            .map(|v| {
                let modified = std::fs::metadata(v.dir.join(MANIFEST))
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs() as i64);
                let size = v.sizes().iter().map(|(_, s)| s).sum();
                (
                    cstring(&v.name),
                    cstring(&v.display),
                    v.blobs.len() as u32,
                    size,
                    modified,
                )
            })
            .collect()
    };
    for (name, display, blob_count, total_size, last_modified) in &infos {
        let info = ContainerInfo {
            name: name.as_ptr(),
            display_name: display.as_ptr(),
            blob_count: *blob_count,
            total_size: *total_size,
            last_modified: *last_modified,
            needs_sync: false,
        };
        if !unsafe { callback(&info, context) } {
            break;
        }
    }
}

/// Async identities: tell our calls apart on the same block.
static INIT: u8 = 0;
static QUOTA_CALL: u8 = 0;
static DELETE: u8 = 0;
static READ: u8 = 0;
static SUBMIT: u8 = 0;

fn bytes<T: Copy>(value: T) -> Vec<u8> {
    let mut out = vec![0u8; size_of::<T>()];
    unsafe { out.as_mut_ptr().cast::<T>().write_unaligned(value) };
    out
}

unsafe extern "system" fn add_ref(_: This) -> u32 {
    1
}
unsafe extern "system" fn missing(_: This) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn initialize_async(
    _: This,
    _user: *const c_void,
    config: *const c_char,
    _sync_on_demand: bool,
    block: *mut c_void,
) -> HRESULT {
    let result = saves_root()
        .ok_or(NO_ACCESS)
        .and_then(|saves| Provider::open(&saves, text(config).as_deref()))
        .map(|p| bytes(give(p)));
    unvi_diagnostics::record(
        unvi_diagnostics::Severity::Info,
        "offline-saves",
        format!(
            "XGameSaveInitializeProviderAsync config={:?} -> {}",
            text(config),
            result.is_ok()
        ),
    );
    unsafe { finish(block, &INIT, result) }
}
unsafe extern "system" fn initialize_result(
    _: This,
    block: *mut c_void,
    out: *mut *mut Provider,
) -> HRESULT {
    clear(out);
    unsafe {
        result(
            block,
            &INIT,
            size_of::<*mut Provider>(),
            out.cast(),
            std::ptr::null_mut(),
        )
    }
}
unsafe extern "system" fn close_provider(_: This, provider: *mut Provider) {
    take(provider);
}

unsafe extern "system" fn quota_async(
    _: This,
    provider: *const Provider,
    block: *mut c_void,
) -> HRESULT {
    let result = get(provider)
        .ok_or(E_INVALIDARG)
        .map(|p| bytes(p.remaining() as i64));
    unsafe { finish(block, &QUOTA_CALL, result) }
}
unsafe extern "system" fn quota_result(_: This, block: *mut c_void, out: *mut i64) -> HRESULT {
    unsafe { result(block, &QUOTA_CALL, 8, out.cast(), std::ptr::null_mut()) }
}

unsafe extern "system" fn delete_async(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    block: *mut c_void,
) -> HRESULT {
    let hr = match (get(provider), text(name)) {
        (Some(p), Some(name)) if valid_container(&name) => delete(&p.root, &name),
        (Some(_), Some(_)) => INVALID_CONTAINER_NAME,
        _ => E_INVALIDARG,
    };
    unsafe {
        finish(
            block,
            &DELETE,
            if hr < 0 { Err(hr) } else { Ok(Vec::new()) },
        )
    }
}
unsafe extern "system" fn delete_result(_: This, block: *mut c_void) -> HRESULT {
    unsafe {
        result(
            block,
            &DELETE,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    }
}

/// Reports the container if it exists; a missing one is no error.
unsafe extern "system" fn container_info(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    context: *mut c_void,
    callback: Option<ContainerCallback>,
) -> HRESULT {
    let (Some(p), Some(name), Some(callback)) = (get(provider), text(name), callback) else {
        return E_INVALIDARG;
    };
    if !valid_container(&name) {
        return INVALID_CONTAINER_NAME;
    }
    report(&p.root, |n| n == name, context, callback);
    S_OK
}

unsafe extern "system" fn enumerate_containers(
    _: This,
    provider: *const Provider,
    context: *mut c_void,
    callback: Option<ContainerCallback>,
) -> HRESULT {
    let (Some(p), Some(callback)) = (get(provider), callback) else {
        return E_INVALIDARG;
    };
    report(&p.root, |_| true, context, callback);
    S_OK
}

/// The container exists once an update to it is submitted.
unsafe extern "system" fn create_container(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    out: *mut *mut Container,
) -> HRESULT {
    clear(out);
    let (Some(p), Some(name)) = (get(provider), text(name)) else {
        return E_INVALIDARG;
    };
    if !valid_container(&name) {
        return INVALID_CONTAINER_NAME;
    }
    put(out, give(p.container(&name)))
}
unsafe extern "system" fn close_container(_: This, container: *mut Container) {
    take(container);
}

unsafe extern "system" fn enumerate_blobs(
    _: This,
    container: *const Container,
    prefix: *const c_char,
    context: *mut c_void,
    callback: Option<BlobCallback>,
) -> HRESULT {
    let (Some(c), Some(callback)) = (get(container), callback) else {
        return E_INVALIDARG;
    };
    let prefix = text(prefix).unwrap_or_default();
    let blobs = {
        let _saves = saves_lock();
        current_named(&c.dir, &c.name)
            .ok()
            .flatten()
            .map(|v| v.sizes())
            .unwrap_or_default()
    };
    for (name, size) in blobs.into_iter().filter(|(n, _)| n.starts_with(&prefix)) {
        let name = cstring(&name);
        let info = BlobInfo {
            name: name.as_ptr(),
            size: size as u32,
        };
        if !unsafe { callback(&info, context) } {
            break;
        }
    }
    S_OK
}

unsafe extern "system" fn read_blobs(
    _: This,
    container: *const Container,
    blob_names: *const *const c_char,
    count: *mut u32,
    size: usize,
    out: *mut u8,
) -> HRESULT {
    let Some(c) = get(container) else {
        return E_INVALIDARG;
    };
    let wanted = unsafe { count.as_ref() }.copied().unwrap_or(0);
    let blobs = match read(c, names(blob_names, wanted)) {
        Ok(blobs) => blobs,
        Err(hr) => return hr,
    };
    let bytes = layout(&blobs, out as usize);
    if out.is_null() || size < bytes.len() {
        return BUFFER_TOO_SMALL;
    }
    unsafe { out.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
    put(count, blobs.len() as u32)
}

/// Read at once; pointers are relative to the title's buffer until it takes them.
unsafe extern "system" fn read_async(
    _: This,
    container: *const Container,
    blob_names: *const *const c_char,
    count: u32,
    block: *mut c_void,
) -> HRESULT {
    let result = match get(container) {
        Some(c) => read(c, names(blob_names, count)).map(|blobs| layout(&blobs, 0)),
        None => Err(E_INVALIDARG),
    };
    unsafe { finish(block, &READ, result) }
}
unsafe extern "system" fn read_result(
    _: This,
    block: *mut c_void,
    size: usize,
    out: *mut u8,
    count: *mut u32,
) -> HRESULT {
    let mut used = 0;
    let hr = unsafe { result(block, &READ, size, out.cast(), &mut used) };
    // The documented error for a small buffer; the result stays for a retry.
    if hr == E_NOT_SUFFICIENT_BUFFER {
        return BUFFER_TOO_SMALL;
    }
    if hr < 0 {
        return hr;
    }
    // The first name follows the blob array, so its offset gives the count.
    let blobs = if used == 0 {
        0
    } else {
        unsafe { out.cast::<usize>().read_unaligned() / BLOB }
    };
    for i in 0..blobs {
        for field in [0, 16] {
            unsafe {
                let p = out.add(i * BLOB + field).cast::<usize>();
                p.write_unaligned(p.read_unaligned() + out as usize);
            }
        }
    }
    put(count, blobs as u32)
}

unsafe extern "system" fn create_update(
    _: This,
    container: *const Container,
    display: *const c_char,
    out: *mut *mut Update,
) -> HRESULT {
    clear(out);
    let Some(c) = get(container) else {
        return E_INVALIDARG;
    };
    put(
        out,
        give(Update {
            name: c.name.clone(),
            dir: c.dir.clone(),
            display: text(display),
            changes: Vec::new(),
        }),
    )
}
unsafe extern "system" fn close_update(_: This, update: *mut Update) {
    take(update);
}

unsafe extern "system" fn write_blob(
    _: This,
    update: *mut Update,
    name: *const c_char,
    data: *const u8,
    size: usize,
) -> HRESULT {
    let (Some(update), Some(name)) = (unsafe { update.as_mut() }, text(name)) else {
        return E_INVALIDARG;
    };
    if name.is_empty() || (data.is_null() && size > 0) {
        return E_INVALIDARG;
    }
    if size > MAX_UPDATE {
        return UPDATE_TOO_BIG;
    }
    let data = if size == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(data, size) }.to_vec()
    };
    // The GDK permits one write or delete of a blob per update.
    if update.changes.iter().any(|(n, _)| *n == name) {
        return E_INVALIDARG;
    }
    update.changes.push((name, Some(data)));
    S_OK
}

unsafe extern "system" fn delete_blob(
    _: This,
    update: *mut Update,
    name: *const c_char,
) -> HRESULT {
    match (unsafe { update.as_mut() }, text(name)) {
        (Some(update), Some(name))
            if !name.is_empty() && !update.changes.iter().any(|(n, _)| *n == name) =>
        {
            update.changes.push((name, None));
            S_OK
        }
        _ => E_INVALIDARG,
    }
}

unsafe extern "system" fn submit_async(
    _: This,
    update: *const Update,
    block: *mut c_void,
) -> HRESULT {
    let hr = get(update).map_or(E_INVALIDARG, Update::submit);
    unsafe {
        finish(
            block,
            &SUBMIT,
            if hr < 0 { Err(hr) } else { Ok(Vec::new()) },
        )
    }
}
unsafe extern "system" fn submit_result(_: This, block: *mut c_void) -> HRESULT {
    unsafe {
        result(
            block,
            &SUBMIT,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    }
}

struct Methods([*const (); 30]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}

static VTABLE: Methods = Methods([
    missing as *const (),              // 0x00 QueryInterface
    add_ref as *const (),              // 0x08 AddRef
    add_ref as *const (),              // 0x10 Release: the object is static
    missing as *const (),              // 0x18 initialize (blocking)
    initialize_async as *const (),     // 0x20
    initialize_result as *const (),    // 0x28
    close_provider as *const (),       // 0x30
    missing as *const (),              // 0x38 remaining quota (blocking)
    quota_async as *const (),          // 0x40
    quota_result as *const (),         // 0x48
    missing as *const (),              // 0x50 delete (blocking)
    delete_async as *const (),         // 0x58
    delete_result as *const (),        // 0x60
    container_info as *const (),       // 0x68
    enumerate_containers as *const (), // 0x70
    missing as *const (),              // 0x78 by name prefix
    create_container as *const (),     // 0x80
    close_container as *const (),      // 0x88
    missing as *const (),              // 0x90 all blob info
    enumerate_blobs as *const (),      // 0x98 by name prefix
    read_blobs as *const (),           // 0xa0
    read_async as *const (),           // 0xa8
    read_result as *const (),          // 0xb0
    create_update as *const (),        // 0xb8
    close_update as *const (),         // 0xc0
    write_blob as *const (),           // 0xc8
    delete_blob as *const (),          // 0xd0
    missing as *const (),              // 0xd8 submit (blocking)
    submit_async as *const (),         // 0xe0
    submit_result as *const (),        // 0xe8
]);

static OBJECT: Object = Object {
    vtable: VTABLE.0.as_ptr(),
};

pub(super) fn object() -> &'static Object {
    &OBJECT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_commit_whole_versions_and_read_back() {
        let root = std::env::temp_dir().join(format!("unvi-saves-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let provider = Provider::open(&root, Some("scid")).unwrap();
        let container = provider.container("profile/slot_1");
        let update = |changes: Vec<(String, Option<Vec<u8>>)>| Update {
            name: container.name.clone(),
            dir: container.dir.clone(),
            display: Some("Slot 1".into()),
            changes,
        };
        assert_eq!(
            update(vec![
                ("a".into(), Some(b"one".to_vec())),
                ("b".into(), Some(b"two".to_vec()))
            ])
            .submit(),
            S_OK
        );
        assert_eq!(
            update(vec![
                ("a".into(), Some(b"uno".to_vec())),
                ("b".into(), None)
            ])
            .submit(),
            S_OK
        );
        let blobs = read(&container, None).unwrap();
        assert_eq!(blobs, vec![("a".to_string(), b"uno".to_vec())]);
        assert_eq!(
            read(&container, Some(vec!["b".into()])),
            Err(BLOB_NOT_FOUND)
        );
        assert!(valid_container("profile/slot_1") && !valid_container("../x"));
        assert_eq!(delete(&provider.root, "profile/slot_1"), S_OK);
        assert!(containers(&provider.root).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
