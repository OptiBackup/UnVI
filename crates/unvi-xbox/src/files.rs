//! Console drive paths used by DirectStorage, translated to host folders.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::CreateFileW as HostCreateFileW;

const VERBATIM: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
const SEPARATORS: [u16; 2] = [b'\\' as u16, b'/' as u16];

fn game_root() -> PathBuf {
    std::env::var_os("UNVI_GAME_ROOT")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(Path::to_owned))
        })
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn temp_root() -> PathBuf {
    std::env::var_os("UNVI_TEMP_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("UnVI"))
}

fn join_confined(root: &Path, tail: &[u16]) -> Option<PathBuf> {
    let tail = String::from_utf16_lossy(tail);
    let mut out = root.to_owned();
    for component in Path::new(&tail).components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                if out != root {
                    out.pop();
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

fn translate_console_path(path: &[u16], game: &Path, temp: &Path) -> Option<Vec<u16>> {
    let path = path.strip_suffix(&[0]).unwrap_or(path);
    let rest = path.strip_prefix(&VERBATIM).unwrap_or(path);
    let &letter = rest.first()?;
    if rest.get(1) != Some(&(b':' as u16)) {
        return None;
    }
    let letter = u8::try_from(letter).ok()?.to_ascii_uppercase();
    let tail = &rest[2..];
    let tail = tail
        .iter()
        .position(|c| !SEPARATORS.contains(c))
        .map_or(&[][..], |i| &tail[i..]);
    let root = match letter {
        b'G' | b'X' => game,
        b'T' => temp,
        _ => return None,
    };
    let mapped = join_confined(root, tail)?;
    Some(mapped.as_os_str().encode_wide().chain([0]).collect())
}

/// Host path of a NUL-terminated title path on a console drive (`G:`, `X:`, `T:`),
/// or `None` for paths Windows already understands.
pub fn host_path(path: &[u16]) -> Option<Vec<u16>> {
    translate_console_path(path, &game_root(), &temp_root())
}

/// `CreateFileW` for title paths. `G:` and `X:` resolve under the game root;
/// `T:` resolves under the temporary root. Other paths remain native host paths.
#[allow(non_snake_case, clippy::too_many_arguments)]
pub fn CreateFileW(
    path: *const u16,
    desired_access: u32,
    share_mode: u32,
    security: *const c_void,
    creation_disposition: u32,
    flags_and_attributes: u32,
    template: HANDLE,
) -> HANDLE {
    if path.is_null() {
        return INVALID_HANDLE_VALUE;
    }
    // SAFETY: the title passes a NUL-terminated UTF-16 path.
    let wide = unsafe {
        let len = (0..).take_while(|&i| *path.add(i) != 0).count();
        std::slice::from_raw_parts(path, len + 1)
    };
    let mapped = translate_console_path(wide, &game_root(), &temp_root());
    let actual = mapped.as_deref().unwrap_or(wide);
    // SAFETY: arguments retain the Win32 CreateFileW contract; security is
    // opaque here and is forwarded unchanged.
    unsafe {
        HostCreateFileW(
            actual.as_ptr(),
            desired_access,
            share_mode,
            security.cast::<SECURITY_ATTRIBUTES>(),
            creation_disposition,
            flags_and_attributes,
            template,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_game_and_temp_drives_resolve_under_the_configured_roots() {
        let game = Path::new(r"C:\Games\GTA");
        let temp = Path::new(r"C:\Temp\UnVI");
        let path: Vec<u16> = r"G:\update\textures.rpf"
            .encode_utf16()
            .chain([0])
            .collect();
        let translated = translate_console_path(&path, game, temp).unwrap();
        assert_eq!(
            String::from_utf16_lossy(&translated[..translated.len() - 1]),
            r"C:\Games\GTA\update\textures.rpf"
        );

        let path: Vec<u16> = r"\\?\T:\cache\chunk.bin"
            .encode_utf16()
            .chain([0])
            .collect();
        let translated = translate_console_path(&path, game, temp).unwrap();
        assert_eq!(
            String::from_utf16_lossy(&translated[..translated.len() - 1]),
            r"C:\Temp\UnVI\cache\chunk.bin"
        );
    }

    #[test]
    fn console_path_parent_components_cannot_escape_the_root() {
        let game = Path::new(r"C:\Games\GTA");
        let temp = Path::new(r"C:\Temp\UnVI");
        let path: Vec<u16> = r"G:\..\outside.rpf".encode_utf16().chain([0]).collect();
        let translated = translate_console_path(&path, game, temp).unwrap();
        assert_eq!(
            String::from_utf16_lossy(&translated[..translated.len() - 1]),
            r"C:\Games\GTA\outside.rpf"
        );
    }

    #[test]
    fn ordinary_host_drives_are_not_rewritten() {
        let path: Vec<u16> = r"E:\Juegos\GTA\file.rpf"
            .encode_utf16()
            .chain([0])
            .collect();
        assert!(
            translate_console_path(&path, Path::new("C:\\Game"), Path::new("C:\\Temp")).is_none()
        );
    }
}
