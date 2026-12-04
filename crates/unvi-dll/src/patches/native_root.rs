//! Create the observed colored-vertex roots from their complete title descriptors.

use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicUsize, Ordering};

use unvi_diagnostics::{Severity, record};
use unvi_hooks::patch::{Patch, make_call};

const ROOT_CALL: usize = 0x2476f91;
const ORIGINAL_RVA: usize = 0xfa09f0;
const PARSER_RVA: usize = 0x55ac630;
const DEVICE_RVA: usize = 0x8759d00;
const ROOT_IID_RVA: usize = 0x61e06c8;
const ROOT_CALL_BYTES: [u8; 5] = [0xe8, 0x5a, 0x9a, 0xb2, 0xfe];
const PARSER_BYTES: [u8; 29] = [
    0x55, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x68,
    0x48, 0x8d, 0x6c, 0x24, 0x60, 0xc7, 0x45, 0xa8, 0x02, 0x00, 0x00, 0x00, 0x4c,
];
const ROOT_IID: [u8; 16] = [
    0x66, 0x6b, 0x4a, 0xc5, 0xdf, 0x72, 0xe8, 0x4e, 0x8b, 0xe5, 0xa9, 0x46, 0xa1, 0x42, 0x92, 0x14,
];
const B5_PRIV: &[u8] = &[
    0xdc, 0xe2, 0x02, 0x01, 0x08, 0x11, 0, 0, 0x14, 0, 0, 0, 0x11, 0, 0x50, 0, 0x09, 0xfa, 0, 0,
];
const B8_PRIV_1076: &[u8] = &[
    0xdc, 0xe2, 0x02, 0x01, 0x08, 0x11, 0, 0, 0x34, 0, 0x12, 0, 0xa0, 0, 0x21, 0, 0x85, 0, 0x09,
    0xfa,
];
const B8_PRIV_1084: &[u8] = &[
    0xdc, 0xe2, 0x02, 0x01, 0x08, 0x11, 0, 0, 0x44, 0, 0x22, 0, 0xbd, 0x80, 0, 0x21, 0, 0x68, 0,
    0x09, 0xfa, 0, 0, 0,
];
const E_FAIL: i32 = 0x80004005u32 as i32;
static HOST: AtomicUsize = AtomicUsize::new(0);

type CreateTitleRoot = unsafe extern "system" fn(u32, *const u8, *mut *mut c_void) -> i32;
type ParseRoot = unsafe extern "system" fn(*const u8, *const u8, *mut *mut c_void) -> i32;
type CreateRoot = unsafe extern "system" fn(
    *mut c_void,
    u32,
    *const c_void,
    usize,
    *const c_void,
    *mut *mut c_void,
) -> i32;

fn word(bytes: &[u8], offset: usize) -> Option<usize> {
    Some(u32::from_le_bytes(bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?) as usize)
}

fn priv_payload(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.get(..4)? != b"DXBC" || word(bytes, 24)? != bytes.len() {
        return None;
    }
    let count = word(bytes, 28)?;
    let table_end = 32usize.checked_add(count.checked_mul(4)?)?;
    if table_end > bytes.len() {
        return None;
    }
    let mut result = None;
    for index in 0..count {
        let offset = word(bytes, 32 + index * 4)?;
        let start = offset.checked_add(8)?;
        let end = start.checked_add(word(bytes, offset.checked_add(4)?)?)?;
        if offset < table_end || end > bytes.len() {
            return None;
        }
        if bytes.get(offset..offset.checked_add(4)?)? == b"PRIV" {
            if result.is_some() {
                return None;
            }
            result = Some(bytes.get(start..end)?);
        }
    }
    result
}

fn expected_priv(length: usize, hash: u64) -> Option<&'static [u8]> {
    match (length, hash) {
        (1060, 0x36d9db32d177085f) => Some(B5_PRIV),
        (1076, 0x1d37496529ec7149) => Some(B8_PRIV_1076),
        (1084, 0x7d8f51dc60f63513) => Some(B8_PRIV_1084),
        _ => None,
    }
}

fn recognized_priv(bytes: &[u8]) -> Option<&[u8]> {
    let id = unvi_shaders::fingerprint(bytes);
    let expected = expected_priv(id.length, id.fnv1a64)?;
    let payload = priv_payload(bytes)?;
    (payload == expected).then_some(payload)
}

unsafe extern "system" fn create_title_root(
    node_mask: u32,
    shader: *const u8,
    out: *mut *mut c_void,
) -> i32 {
    let host = HOST.load(Ordering::Acquire);
    let original: CreateTitleRoot = unsafe { std::mem::transmute(host + ORIGINAL_RVA) };
    let mut header = [0u8; 32];
    if node_mask != 1
        || out.is_null()
        || !super::read_capture(shader as usize, &mut header)
        || header[..4] != *b"DXBC"
    {
        return unsafe { original(node_mask, shader, out) };
    }
    let Some(length @ (1060 | 1076 | 1084)) = word(&header, 24) else {
        return unsafe { original(node_mask, shader, out) };
    };
    let mut bytes = vec![0u8; length];
    if !super::read_capture(shader as usize, &mut bytes) {
        return unsafe { original(node_mask, shader, out) };
    }
    let Some(payload) = recognized_priv(&bytes) else {
        return unsafe { original(node_mask, shader, out) };
    };

    // The title cache compares only the shared PRIV header, not its descriptor ranges.
    unsafe { out.write(null_mut()) };
    let device = unsafe { *((host + DEVICE_RVA) as *const *mut c_void) };
    if device.is_null() {
        return E_FAIL;
    }
    let parse: ParseRoot = unsafe { std::mem::transmute(host + PARSER_RVA) };
    let mut blob: *mut c_void = null_mut();
    let hr = unsafe {
        parse(
            payload.as_ptr().add(2),
            payload.as_ptr().add(payload.len()),
            &mut blob,
        )
    };
    let hr = if blob.is_null() {
        if hr < 0 { hr } else { E_FAIL }
    } else {
        let table = unsafe { *blob.cast::<*const usize>() };
        let release: unsafe extern "system" fn(*mut c_void) -> u32 =
            unsafe { std::mem::transmute(*table.add(2)) };
        let hr = if hr < 0 {
            hr
        } else {
            let pointer: unsafe extern "system" fn(*mut c_void) -> *const c_void =
                unsafe { std::mem::transmute(*table.add(3)) };
            let size: unsafe extern "system" fn(*mut c_void) -> usize =
                unsafe { std::mem::transmute(*table.add(4)) };
            let data = unsafe { pointer(blob) };
            let length = unsafe { size(blob) };
            if data.is_null() || length == 0 {
                E_FAIL
            } else {
                let table = unsafe { *device.cast::<*const usize>() };
                let create: CreateRoot = unsafe { std::mem::transmute(*table.add(16)) };
                unsafe {
                    create(
                        device,
                        node_mask,
                        data,
                        length,
                        (host + ROOT_IID_RVA) as *const c_void,
                        out,
                    )
                }
            }
        };
        unsafe { release(blob) };
        hr
    };
    record(
        Severity::Info,
        "native-root",
        format!(
            "colored vertex root {:016x} -> {hr:#010x}, root={:p}",
            unvi_shaders::fingerprint(&bytes).fnv1a64,
            unsafe { *out }
        ),
    );
    hr
}

pub(super) unsafe fn install(host: *const u8) -> Option<Patch> {
    let base = host as usize;
    let call = base.checked_add(ROOT_CALL)?;
    let mut call_bytes = [0; ROOT_CALL_BYTES.len()];
    let mut parser_bytes = [0; PARSER_BYTES.len()];
    let mut iid = [0; ROOT_IID.len()];
    if !super::read_capture(call, &mut call_bytes)
        || call_bytes != ROOT_CALL_BYTES
        || !super::read_capture(base.checked_add(PARSER_RVA)?, &mut parser_bytes)
        || parser_bytes != PARSER_BYTES
        || !super::read_capture(base.checked_add(ROOT_IID_RVA)?, &mut iid)
        || iid != ROOT_IID
    {
        record(
            Severity::Warning,
            "native-root",
            "title root signature sites did not match",
        );
        return None;
    }
    let thunk = unsafe { super::allocate_thunk(call, create_title_root as *const () as usize) }?;
    HOST.store(base, Ordering::Release);
    match unsafe { make_call(call, thunk) } {
        Ok(patch) => {
            record(
                Severity::Info,
                "native-root",
                format!("title root hook installed at {call:#x}"),
            );
            Some(patch)
        }
        Err(error) => {
            record(
                Severity::Error,
                "native-root",
                format!("title root hook: {error}"),
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflicting_priv_headers_do_not_identify_the_same_descriptor() {
        let b0 = [
            0xdc, 0xe2, 0x02, 0x01, 0x08, 0x11, 0, 0, 0x24, 0, 0x11, 0, 0x20, 0, 0x11, 0, 0, 0,
            0x09, 0xfa,
        ];
        assert_eq!(&b0[3..7], &B5_PRIV[3..7]);
        assert_eq!(&B5_PRIV[3..7], &B8_PRIV_1076[3..7]);
        assert_ne!(b0.as_slice(), B5_PRIV);
        assert_ne!(B5_PRIV, B8_PRIV_1076);
        assert_eq!(expected_priv(1060, 0x36d9db32d177085f), Some(B5_PRIV));
        assert_eq!(expected_priv(1060, 0x8bb464ff7502f784), None);
    }

    #[test]
    fn priv_chunk_requires_a_complete_bounded_container() {
        let mut bytes = vec![0u8; 44 + B5_PRIV.len()];
        bytes[..4].copy_from_slice(b"DXBC");
        let length = bytes.len() as u32;
        bytes[24..28].copy_from_slice(&length.to_le_bytes());
        bytes[28..32].copy_from_slice(&1u32.to_le_bytes());
        bytes[32..36].copy_from_slice(&36u32.to_le_bytes());
        bytes[36..40].copy_from_slice(b"PRIV");
        bytes[40..44].copy_from_slice(&(B5_PRIV.len() as u32).to_le_bytes());
        bytes[44..].copy_from_slice(B5_PRIV);
        assert_eq!(priv_payload(&bytes), Some(B5_PRIV));
        assert!(recognized_priv(&bytes).is_none());
        bytes[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(priv_payload(&bytes).is_none());
    }
}
