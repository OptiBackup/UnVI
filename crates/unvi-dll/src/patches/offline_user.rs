//! One offline local user for the title's XUser calls.
//!
//! EXCEPTION to the native-only rule, approved by the project owner on
//! 2026-11-30. The title will not leave its first screen without an
//! `XUserHandle`, and Windows only hands one out after an Xbox account signs
//! in.
//!
//! The title's GDK stub fetches `QueryApiImpl` from the Windows game runtime
//! with `GetProcAddress`. That lookup is hooked so the user areas are answered
//! by a static user object here. Every other area, including the task queue
//! our adds complete through, stays on the real Windows runtime.

use std::ffi::{CStr, c_void};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use unvi_diagnostics::{Severity, record};

pub(super) type HRESULT = i32;
const S_OK: HRESULT = 0;
const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;
const E_NOTIMPL: HRESULT = 0x8000_4001_u32 as i32;
const E_NOT_SUFFICIENT_BUFFER: HRESULT = 0x8007_007a_u32 as i32;
/// The documented "no such user" error.
const USER_NOT_FOUND: HRESULT = 0x8924_5104_u32 as i32;
/// The documented "failed to get token": tokens come from the Xbox service.
const FAILED_TO_GET_TOKEN: HRESULT = 0x8924_5111_u32 as i32;

const XUID: u64 = 0x0009_0000_0000_0001;
const LOCAL_ID: u64 = 1;
const GAMERTAG: &str = "Player";

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Guid(pub u32, pub u16, pub u16, pub [u8; 8]);

/// The user provider; GTA VI also asks with it as the interface id.
const USER_PROVIDER: Guid = Guid(
    0x01ac_d177,
    0x91f9,
    0x4763,
    [0xa3, 0x8e, 0xcc, 0xbb, 0x55, 0xce, 0x32, 0xe0],
);
const USER_IID: Guid = Guid(
    0xeb9b_f948,
    0x18dc,
    0x4d82,
    [0xbb, 0xcc, 0x40, 0xe0, 0xa8, 0x09, 0xc4, 0xc0],
);
const GAMERTAG_IID: Guid = Guid(
    0xcef4_fac0,
    0x7676,
    0x4a94,
    [0xa1, 0x19, 0x4c, 0x43, 0xf9, 0xeb, 0x5b, 0x74],
);
const DEVICE_PROVIDER: Guid = Guid(
    0x7d82_4997,
    0x10dc,
    0x45ab,
    [0x86, 0xb7, 0x27, 0x37, 0x76, 0x7c, 0x0b, 0xf1],
);
const DEVICE_IID: Guid = Guid(
    0x0cc6_a956,
    0xe7e1,
    0x4fdf,
    [0x93, 0x41, 0x9d, 0x5d, 0xa6, 0x49, 0xeb, 0xc8],
);
/// The task-queue provider, also its interface id: async blocks run there.
const TASK_PROVIDER: Guid = Guid(
    0x073b_7dcb,
    0x1fcf,
    0x4030,
    [0x94, 0xbe, 0xe3, 0xc9, 0xeb, 0x62, 0x34, 0x28],
);

/// A runtime object as title code calls it: its first word is the method table.
#[repr(C)]
pub(super) struct Object {
    pub(super) vtable: *const *const (),
}
// SAFETY: the tables are static arrays of function addresses.
unsafe impl Sync for Object {}

type This = *const Object;
/// The only user; a handle is its address.
static USER: u8 = 0;
type Handle = *const u8;
fn user() -> Handle {
    &USER
}

static GET_PROC_ADDRESS: AtomicUsize = AtomicUsize::new(0);
/// The Windows runtime's `QueryApiImpl`.
static QUERY: AtomicUsize = AtomicUsize::new(0);

type Query = unsafe extern "system" fn(*const Guid, *const Guid, *mut *mut c_void) -> HRESULT;

/// `XAsyncProviderData`.
#[repr(C)]
struct ProviderData {
    block: *mut c_void,
    buffer_size: usize,
    buffer: *mut c_void,
    context: *mut c_void,
}

pub(super) fn put<T>(out: *mut T, value: T) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes room for a `T`.
    unsafe { out.write(value) };
    S_OK
}

/// Copies `text` and a NUL into a `size`-byte buffer, reporting the bytes needed.
fn put_string(text: &str, size: usize, buffer: *mut u8, used: *mut usize) -> HRESULT {
    let len = text.len() + 1;
    if !used.is_null() {
        // SAFETY: checked non-null.
        unsafe { used.write(len) };
    }
    if buffer.is_null() || size < len {
        return E_NOT_SUFFICIENT_BUFFER;
    }
    // SAFETY: the buffer holds `size >= len` bytes.
    unsafe {
        buffer.copy_from_nonoverlapping(text.as_ptr(), text.len());
        buffer.add(text.len()).write(0);
    }
    S_OK
}

/// The real task-queue object, from the Windows runtime.
unsafe fn task_queue() -> Result<*const *const usize, HRESULT> {
    let query = QUERY.load(Ordering::Acquire);
    if query == 0 {
        return Err(E_NOTIMPL);
    }
    let query: Query = unsafe { std::mem::transmute(query) };
    let mut object = std::ptr::null_mut();
    let hr = unsafe { query(&TASK_PROVIDER, &TASK_PROVIDER, &mut object) };
    if hr < 0 || object.is_null() {
        return Err(if hr < 0 { hr } else { E_NOTIMPL });
    }
    Ok(object.cast())
}

/// Method `offset` of the real task-queue object.
unsafe fn task_method<F: Copy>(offset: usize) -> Result<(*const c_void, F), HRESULT> {
    let object = unsafe { task_queue()? };
    let method = unsafe { (*object).add(offset / 8).read() };
    Ok((object.cast(), unsafe { std::mem::transmute_copy(&method) }))
}

/// What an async call we answer finishes with: its HRESULT and result bytes.
struct Completion {
    hr: HRESULT,
    bytes: Vec<u8>,
}

/// Completes during `Begin`; hands the result bytes over and frees them at cleanup.
unsafe extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
    const BEGIN: u32 = 0;
    const GET_RESULT: u32 = 2;
    const CLEANUP: u32 = 4;
    let data = unsafe { &*data };
    let completion = data.context.cast::<Completion>();
    match op {
        BEGIN => {
            type Complete = unsafe extern "system" fn(*const c_void, *mut c_void, HRESULT, usize);
            let (hr, size) = unsafe { ((*completion).hr, (*completion).bytes.len()) };
            match unsafe { task_method::<Complete>(0x50) } {
                Ok((this, complete)) => unsafe {
                    complete(this, data.block, hr, if hr < 0 { 0 } else { size })
                },
                Err(error) => return error,
            }
            S_OK
        }
        GET_RESULT => {
            let bytes = unsafe { &(*completion).bytes };
            if data.buffer.is_null() || data.buffer_size < bytes.len() {
                return E_NOT_SUFFICIENT_BUFFER;
            }
            unsafe {
                data.buffer
                    .cast::<u8>()
                    .copy_from_nonoverlapping(bytes.as_ptr(), bytes.len())
            };
            S_OK
        }
        CLEANUP => {
            drop(unsafe { Box::from_raw(completion) });
            S_OK
        }
        _ => S_OK,
    }
}

/// Starts an async call on the real runtime that finishes at once with `result`.
pub(super) unsafe fn finish(
    block: *mut c_void,
    identity: *const u8,
    result: Result<Vec<u8>, HRESULT>,
) -> HRESULT {
    type Begin = unsafe extern "system" fn(
        *const c_void,
        *mut c_void,
        *mut c_void,
        *const c_void,
        *const u8,
        unsafe extern "system" fn(u32, *const ProviderData) -> HRESULT,
    ) -> HRESULT;
    let completion = Box::into_raw(Box::new(match result {
        Ok(bytes) => Completion { hr: S_OK, bytes },
        Err(hr) => Completion {
            hr,
            bytes: Vec::new(),
        },
    }));
    let hr = match unsafe { task_method::<Begin>(0x38) } {
        Ok((this, begin)) => unsafe {
            begin(
                this,
                block,
                completion.cast(),
                identity.cast(),
                std::ptr::null(),
                provider,
            )
        },
        Err(error) => error,
    };
    if hr < 0 {
        // Never begun, so cleanup never runs.
        drop(unsafe { Box::from_raw(completion) });
    }
    hr
}

/// The result of an async call started with [`finish`].
pub(super) unsafe fn result(
    block: *mut c_void,
    identity: *const u8,
    size: usize,
    out: *mut c_void,
    used: *mut usize,
) -> HRESULT {
    type GetResult = unsafe extern "system" fn(
        *const c_void,
        *mut c_void,
        *const c_void,
        usize,
        *mut c_void,
        *mut usize,
    ) -> HRESULT;
    match unsafe { task_method::<GetResult>(0x58) } {
        Ok((this, get)) => unsafe { get(this, block, identity.cast(), size, out, used) },
        Err(error) => error,
    }
}

/// Async identities: tell our calls apart on the same block.
static ADD: u8 = 0;
static RESOLVE: u8 = 0;
static TOKEN: u8 = 0;

unsafe extern "system" fn add_ref(_: This) -> u32 {
    1
}
/// A slot no title has been seen to call.
unsafe extern "system" fn missing<const SLOT: usize>(_: This) -> HRESULT {
    record(
        Severity::Warning,
        "offline-user",
        format!("user method {:#x} not implemented", SLOT * 8),
    );
    E_NOTIMPL
}
unsafe extern "system" fn duplicate(_: This, _: Handle, out: *mut Handle) -> HRESULT {
    put(out, user())
}
unsafe extern "system" fn close(_: This, _: Handle) {}
unsafe extern "system" fn compare(_: This, a: Handle, b: Handle) -> i32 {
    i32::from(a != b)
}
/// Any options add the one user, silently.
unsafe extern "system" fn add_async(_: This, options: u32, block: *mut c_void) -> HRESULT {
    record(
        Severity::Info,
        "offline-user",
        format!("XUserAddAsync options={options:#x}: offline local user"),
    );
    unsafe { finish(block, &ADD, Ok((user() as usize).to_le_bytes().to_vec())) }
}
unsafe extern "system" fn add_result(_: This, block: *mut c_void, out: *mut Handle) -> HRESULT {
    unsafe {
        result(
            block,
            &ADD,
            size_of::<Handle>(),
            out.cast(),
            std::ptr::null_mut(),
        )
    }
}
unsafe extern "system" fn get_local_id(_: This, _: Handle, out: *mut u64) -> HRESULT {
    put(out, LOCAL_ID)
}
unsafe extern "system" fn find_by_local_id(_: This, id: u64, out: *mut Handle) -> HRESULT {
    if id == LOCAL_ID {
        put(out, user())
    } else {
        USER_NOT_FOUND
    }
}
unsafe extern "system" fn get_id(_: This, _: Handle, out: *mut u64) -> HRESULT {
    put(out, XUID)
}
unsafe extern "system" fn find_by_id(_: This, id: u64, out: *mut Handle) -> HRESULT {
    if id == XUID {
        put(out, user())
    } else {
        USER_NOT_FOUND
    }
}
unsafe extern "system" fn get_is_guest(_: This, _: Handle, out: *mut bool) -> HRESULT {
    put(out, false)
}
/// 0: signed in.
unsafe extern "system" fn get_state(_: This, _: Handle, out: *mut u32) -> HRESULT {
    put(out, 0)
}
/// Every `XUserGamertagComponent` is the name, except the empty modern suffix (2).
unsafe extern "system" fn get_gamertag(
    _: This,
    _: Handle,
    component: u32,
    size: usize,
    buffer: *mut u8,
    used: *mut usize,
) -> HRESULT {
    put_string(
        if component == 2 { "" } else { GAMERTAG },
        size,
        buffer,
        used,
    )
}
/// 3: adult.
unsafe extern "system" fn get_age_group(_: This, _: Handle, out: *mut u32) -> HRESULT {
    put(out, 3)
}
/// Granted, deny reason 0.
unsafe extern "system" fn check_privilege(
    _: This,
    _: Handle,
    _options: u32,
    _privilege: u32,
    has: *mut bool,
    reason: *mut u32,
) -> HRESULT {
    if !reason.is_null() {
        // SAFETY: checked non-null.
        unsafe { reason.write(0) };
    }
    put(has, true)
}
unsafe extern "system" fn resolve_privilege_async(
    _: This,
    _: Handle,
    _options: u32,
    _privilege: u32,
    block: *mut c_void,
) -> HRESULT {
    unsafe { finish(block, &RESOLVE, Ok(Vec::new())) }
}
unsafe extern "system" fn resolve_privilege_result(_: This, block: *mut c_void) -> HRESULT {
    unsafe {
        result(
            block,
            &RESOLVE,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    }
}
/// Offline: the service that issues tokens is never reached.
#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn token_async(
    _: This,
    _: Handle,
    _options: u32,
    _method: *const u8,
    _url: *const u8,
    _header_count: usize,
    _headers: *const c_void,
    _body_size: usize,
    _body: *const c_void,
    block: *mut c_void,
) -> HRESULT {
    unsafe { finish(block, &TOKEN, Err(FAILED_TO_GET_TOKEN)) }
}
unsafe extern "system" fn token_size(_: This, _block: *mut c_void, out: *mut usize) -> HRESULT {
    let _ = put(out, 0);
    FAILED_TO_GET_TOKEN
}
unsafe extern "system" fn token_result(
    _: This,
    block: *mut c_void,
    size: usize,
    buffer: *mut c_void,
) -> HRESULT {
    unsafe { result(block, &TOKEN, size, buffer, std::ptr::null_mut()) }
}
/// The user never changes and no device is reassociated, so callbacks never fire.
unsafe extern "system" fn register(
    _: This,
    _queue: *const c_void,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    put(out, NEXT.fetch_add(1, Ordering::Relaxed))
}
unsafe extern "system" fn unregister(_: This, _token: u64, _wait: bool) -> bool {
    true
}
/// Every non-zero `APP_LOCAL_DEVICE_ID` belongs to the one user.
unsafe extern "system" fn find_for_device(
    _: This,
    device: *const [u8; 32],
    out: *mut Handle,
) -> HRESULT {
    if device.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    if unsafe { *device } == [0; 32] {
        USER_NOT_FOUND
    } else {
        put(out, user())
    }
}

struct Methods<const N: usize>([*const (); N]);
// SAFETY: function addresses only.
unsafe impl<const N: usize> Sync for Methods<N> {}

static USER_VTABLE: Methods<35> = Methods([
    missing::<0> as *const (),             // 0x00 QueryInterface
    add_ref as *const (),                  // 0x08 AddRef
    add_ref as *const (),                  // 0x10 Release: the object is static
    duplicate as *const (),                // 0x18
    close as *const (),                    // 0x20
    compare as *const (),                  // 0x28
    missing::<6> as *const (),             // 0x30 maximum users
    add_async as *const (),                // 0x38
    add_result as *const (),               // 0x40
    get_local_id as *const (),             // 0x48
    find_by_local_id as *const (),         // 0x50
    get_id as *const (),                   // 0x58
    find_by_id as *const (),               // 0x60
    get_is_guest as *const (),             // 0x68
    get_state as *const (),                // 0x70
    get_gamertag as *const (),             // 0x78 older gamertag slot
    missing::<16> as *const (),            // 0x80 gamer picture: begin
    missing::<17> as *const (),            // 0x88 result size
    missing::<18> as *const (),            // 0x90 result
    get_age_group as *const (),            // 0x98
    check_privilege as *const (),          // 0xa0
    resolve_privilege_async as *const (),  // 0xa8 with UI
    resolve_privilege_result as *const (), // 0xb0
    token_async as *const (),              // 0xb8 token and signature
    token_size as *const (),               // 0xc0
    token_result as *const (),             // 0xc8
    missing::<26> as *const (),            // 0xd0 the same, UTF-16: begin
    missing::<27> as *const (),            // 0xd8 result size
    missing::<28> as *const (),            // 0xe0 result
    missing::<29> as *const (),            // 0xe8 resolve issue with UI: begin
    missing::<30> as *const (),            // 0xf0 result
    missing::<31> as *const (),            // 0xf8 the same, UTF-16: begin
    missing::<32> as *const (),            // 0x100 result
    register as *const (),                 // 0x108 change event
    unregister as *const (),               // 0x110
]);
static GAMERTAG_VTABLE: Methods<4> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    get_gamertag as *const (), // 0x18
]);
static DEVICE_VTABLE: Methods<6> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    find_for_device as *const (), // 0x18
    register as *const (),        // 0x20 device association changed
    unregister as *const (),      // 0x28
]);

static USER_OBJECT: Object = Object {
    vtable: USER_VTABLE.0.as_ptr(),
};
static GAMERTAG_OBJECT: Object = Object {
    vtable: GAMERTAG_VTABLE.0.as_ptr(),
};
static DEVICE_OBJECT: Object = Object {
    vtable: DEVICE_VTABLE.0.as_ptr(),
};

fn user_object(provider: Guid, iid: Guid) -> Option<&'static Object> {
    match (provider, iid) {
        (USER_PROVIDER, USER_IID | USER_PROVIDER) => Some(&USER_OBJECT),
        (USER_PROVIDER, GAMERTAG_IID) => Some(&GAMERTAG_OBJECT),
        (DEVICE_PROVIDER, DEVICE_IID) => Some(&DEVICE_OBJECT),
        // The title's own installation, as the console always runs it.
        (super::offline_package::PROVIDER, super::offline_package::IID_2026) => {
            Some(super::offline_package::object())
        }
        // Saves belong to the user, so they are kept locally too.
        (
            super::offline_saves::PROVIDER,
            super::offline_saves::PROVIDER | super::offline_saves::IID_2026,
        ) => Some(super::offline_saves::object()),
        _ => None,
    }
}

/// The user areas are ours; everything else goes to the Windows runtime.
unsafe extern "system" fn query_api(
    provider: *const Guid,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> HRESULT {
    let ours = match unsafe { (provider.as_ref(), iid.as_ref()) } {
        (Some(&provider), Some(&iid)) => user_object(provider, iid),
        _ => None,
    };
    if let Some(object) = ours {
        return put(out, (object as *const Object).cast_mut().cast());
    }
    let query: Query = unsafe { std::mem::transmute(QUERY.load(Ordering::Acquire)) };
    let hr = unsafe { query(provider, iid, out) };
    if let (Some(provider), Some(iid)) = unsafe { (provider.as_ref(), iid.as_ref()) } {
        census(*provider, *iid, hr);
        if let Some(area) = WATCHED
            .iter()
            .position(|(watched, _)| *watched == *provider)
        {
            if hr >= 0 && !out.is_null() {
                unsafe { out.write(area_proxy(area, out.read())) };
            }
        }
    }
    hr
}

/// Diagnostic: these areas stay on the Windows runtime; a proxy logs what the title
/// calls there and what comes back, unchanged.
const WATCHED: [(Guid, &str); 5] = [
    (
        Guid(
            0x37e5_6907,
            0x2f10,
            0x41e8,
            [0xb7, 0x2f, 0x36, 0xed, 0xb1, 0x85, 0x33, 0x1a],
        ),
        "networking",
    ),
    (
        Guid(
            0xaf40_6016,
            0xe850,
            0x4aa8,
            [0xa8, 0x8d, 0x2f, 0x3d, 0xcb, 0x9d, 0xac, 0x7e],
        ),
        "package",
    ),
    (
        Guid(
            0xf4fa_f4d4,
            0x2d04,
            0x4fce,
            [0xb3, 0xe0, 0x47, 0x4a, 0x71, 0x3a, 0x3e, 0x84],
        ),
        "storage",
    ),
    (
        Guid(
            0x973a_344e,
            0x24bf,
            0x4d0f,
            [0x84, 0x57, 0x56, 0xc5, 0x34, 0x89, 0x2b, 0x29],
        ),
        "game",
    ),
    (
        Guid(
            0xe349_bd1a,
            0xfc20,
            0x4e40,
            [0xb9, 0x9c, 0x41, 0x78, 0xcc, 0x6b, 0x40, 0x9f],
        ),
        "system",
    ),
];
const PROXY_SLOTS: usize = 48;

#[repr(C)]
struct Proxy {
    vtable: *const *const (),
    inner: *mut c_void,
    area: usize,
}

unsafe extern "system" fn forward<const SLOT: usize>(
    this: *const Proxy,
    a: u64,
    b: u64,
    c: u64,
    d: u64,
    e: u64,
    f: u64,
    g: u64,
    h: u64,
    i: u64,
    j: u64,
) -> u64 {
    static CALLS: std::sync::Mutex<[[u32; PROXY_SLOTS]; 5]> =
        std::sync::Mutex::new([[0; PROXY_SLOTS]; 5]);
    let (inner, area) = unsafe { ((*this).inner, (*this).area) };
    let method: unsafe extern "system" fn(
        *mut c_void,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
    ) -> u64 = unsafe { std::mem::transmute((*inner.cast::<*const usize>()).add(SLOT).read()) };
    let result = unsafe { method(inner, a, b, c, d, e, f, g, h, i, j) };
    let count = {
        let mut calls = CALLS.lock().unwrap_or_else(|e| e.into_inner());
        calls[area][SLOT] += 1;
        calls[area][SLOT]
    };
    if SLOT > 2 && (count <= 3 || count.is_power_of_two()) {
        record(
            Severity::Warning,
            "runtime-calls",
            format!(
                "{} slot {:#x} call {count}: args {a:#x} {b:#x} {c:#x} -> {:#010x}",
                WATCHED[area].1,
                SLOT * 8,
                result as u32
            ),
        );
    }
    result
}

macro_rules! forwarders {
    ($($n:literal)*) => { ProxyTable([$(forward::<$n> as *const ()),*]) };
}
struct ProxyTable([*const (); PROXY_SLOTS]);
// SAFETY: function addresses only.
unsafe impl Sync for ProxyTable {}
static PROXY_VTABLE: ProxyTable = forwarders!(
    0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32 33 34 35 36 37 38 39 40 41 42 43 44 45 46 47
);

/// One proxy per runtime object, kept for the process.
fn area_proxy(area: usize, inner: *mut c_void) -> *mut c_void {
    static PROXIES: std::sync::Mutex<Vec<(usize, usize)>> = std::sync::Mutex::new(Vec::new());
    let mut proxies = PROXIES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&(_, proxy)) = proxies.iter().find(|(object, _)| *object == inner as usize) {
        return proxy as *mut c_void;
    }
    let proxy = Box::into_raw(Box::new(Proxy {
        vtable: PROXY_VTABLE.0.as_ptr(),
        inner,
        area,
    }));
    proxies.push((inner as usize, proxy as usize));
    proxy.cast()
}

/// Diagnostic: each runtime area the title asks the Windows runtime for, logged on its
/// 1st, 10th, 100th... query, so steady polling stands out.
fn census(provider: Guid, iid: Guid, hr: HRESULT) {
    static SEEN: std::sync::Mutex<Vec<(Guid, Guid, u64)>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let count = match seen
        .iter_mut()
        .find(|(p, i, _)| *p == provider && *i == iid)
    {
        Some(entry) => {
            entry.2 += 1;
            entry.2
        }
        None => {
            seen.push((provider, iid, 1));
            1
        }
    };
    if count == 1 || (count >= 10 && count.ilog10() > (count - 1).ilog10()) {
        let Guid(a, b, c, d) = provider;
        let Guid(e, ..) = iid;
        record(
            Severity::Info,
            "runtime-census",
            format!(
                "{a:08x}-{b:04x}-{c:04x}-{:02x}{:02x} iid {e:08x}: query #{count} -> {hr:#010x}",
                d[0], d[1]
            ),
        );
    }
}

unsafe extern "system" fn get_proc_address(module: *mut c_void, name: *const u8) -> *mut c_void {
    type F = unsafe extern "system" fn(*mut c_void, *const u8) -> *mut c_void;
    let original: F = unsafe { std::mem::transmute(GET_PROC_ADDRESS.load(Ordering::Acquire)) };
    let found = unsafe { original(module, name) };
    // Names below 0x10000 are ordinals.
    if found.is_null()
        || (name as usize) < 0x1_0000
        || unsafe { CStr::from_ptr(name.cast()) }.to_bytes() != b"QueryApiImpl"
    {
        return found;
    }
    QUERY.store(found as usize, Ordering::Release);
    record(
        Severity::Info,
        "offline-user",
        "QueryApiImpl routed: offline local user",
    );
    query_api as *mut c_void
}

/// # Safety
/// `host` is the mapped title image with its imports bound; no title thread runs yet.
pub(super) unsafe fn install(host: *const u8) {
    let imports = unsafe { super::console_paths::named_imports(host) };
    let mut slots = imports
        .iter()
        .filter(|(name, _)| *name == b"GetProcAddress");
    let (Some(&(_, slot)), None) = (slots.next(), slots.next()) else {
        record(
            Severity::Warning,
            "offline-user",
            "GetProcAddress: expected one import",
        );
        return;
    };
    let current = unsafe { slot.read() };
    GET_PROC_ADDRESS.store(current as usize, Ordering::Release);
    if let Err(error) =
        unsafe { unvi_hooks::install_global_iat(slot, current, get_proc_address as *mut c_void) }
    {
        record(
            Severity::Error,
            "offline-user",
            format!("GetProcAddress hook failed: {error}"),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe fn method<F: Copy>(object: &Object, offset: usize) -> F {
        unsafe { std::mem::transmute_copy(&object.vtable.add(offset / 8).read()) }
    }

    #[test]
    fn user_areas_are_answered_and_others_are_forwarded() {
        unsafe extern "system" fn windows(
            _: *const Guid,
            _: *const Guid,
            out: *mut *mut c_void,
        ) -> HRESULT {
            unsafe { out.write(8 as *mut c_void) };
            7
        }
        QUERY.store(windows as *const () as usize, Ordering::Release);
        let mut out = std::ptr::null_mut();
        unsafe {
            assert_eq!(query_api(&USER_PROVIDER, &USER_PROVIDER, &mut out), S_OK);
            assert_eq!(out.cast_const(), (&USER_OBJECT as *const Object).cast());
            assert_eq!(query_api(&TASK_PROVIDER, &TASK_PROVIDER, &mut out), 7);
            assert_eq!(out as usize, 8);

            type Gamertag =
                unsafe extern "system" fn(This, Handle, u32, usize, *mut u8, *mut usize) -> HRESULT;
            let (mut name, mut used) = ([0xff_u8; 8], 0);
            let get: Gamertag = method(&GAMERTAG_OBJECT, 0x18);
            assert_eq!(
                get(&GAMERTAG_OBJECT, user(), 0, 2, name.as_mut_ptr(), &mut used),
                E_NOT_SUFFICIENT_BUFFER
            );
            assert_eq!(used, 7);
            assert_eq!(
                get(&GAMERTAG_OBJECT, user(), 0, 8, name.as_mut_ptr(), &mut used),
                S_OK
            );
            assert_eq!(&name[..7], b"Player\0");

            type Find = unsafe extern "system" fn(This, *const [u8; 32], *mut Handle) -> HRESULT;
            let find: Find = method(&DEVICE_OBJECT, 0x18);
            let mut handle = std::ptr::null();
            assert_eq!(find(&DEVICE_OBJECT, &[0; 32], &mut handle), USER_NOT_FOUND);
            assert_eq!(find(&DEVICE_OBJECT, &[1; 32], &mut handle), S_OK);
            assert_eq!(handle, user());
        }
    }
}
