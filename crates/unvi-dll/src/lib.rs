#![allow(non_snake_case)]

use std::ffi::c_void;

use unvi_dsp::{Command, Dsp, HResult, Status, Stream, StreamDesc};

mod crash;
mod patches;
mod thread_sampler;
mod tracing_bridge;

/// Patches applied to the host image; kept for restoration and inspection.
static GAME_PATCHES: std::sync::OnceLock<Vec<unvi_hooks::patch::Patch>> =
    std::sync::OnceLock::new();

const VERSION: &[u8] = b"UnVI 0.1.0\0";

#[repr(C)]
pub struct UnviMetrics {
    pub imports_resolved: u64,
    pub imports_pending: u64,
    pub hooks_installed: u64,
    pub graphics_calls: u64,
    pub shader_bytes_seen: u64,
}

const DLL_PROCESS_ATTACH: u32 = 1;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
}

#[cfg(windows)]
#[unsafe(no_mangle)]
pub extern "system" fn DllMain(_module: *mut c_void, reason: u32, _reserved: *mut c_void) -> i32 {
    if reason == DLL_PROCESS_ATTACH {
        // Native API hosts must not receive title-specific patches or diagnostics.
        if std::env::var_os("UNVI_NATIVE_ONLY").is_some_and(|value| value == "1") {
            return 1;
        }
        crash::install();
        tracing_bridge::install();
        thread_sampler::start();
        thread_sampler::watch();
        // SAFETY: a null name returns the base of the host executable.
        let host = unsafe { GetModuleHandleW(std::ptr::null()) };
        unvi_diagnostics::record(
            unvi_diagnostics::Severity::Info,
            "exports",
            format!("unvi.dll attached, host base {host:p}"),
        );
        // SAFETY: the loader runs DLL initializers before any game thread starts.
        GAME_PATCHES.get_or_init(|| unsafe { patches::apply(host.cast()) });
        // Reading the shader folder takes seconds; do it before a render thread waits on it.
        std::thread::spawn(|| unvi_shaders::generated::inline_samplers().len());
    }
    1
}

#[unsafe(no_mangle)]
pub extern "system" fn UnviInitialize() -> HResult {
    if unvi_runtime::initialize() {
        unvi_diagnostics::record(
            unvi_diagnostics::Severity::Info,
            "exports",
            "UnviInitialize completed",
        );
        0
    } else {
        0x8000_4005_u32 as i32
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn UnviGetVersion() -> *const u8 {
    VERSION.as_ptr()
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn UnviGetMetrics(out: *mut UnviMetrics) -> HResult {
    if out.is_null() {
        return 0x8000_4003_u32 as i32;
    }
    let snapshot = unvi_diagnostics::metrics().snapshot();
    // SAFETY: the caller provides a writable metrics structure.
    unsafe {
        out.write(UnviMetrics {
            imports_resolved: snapshot.imports_resolved,
            imports_pending: snapshot.imports_pending,
            hooks_installed: snapshot.hooks_installed,
            graphics_calls: snapshot.graphics_calls,
            shader_bytes_seen: snapshot.shader_bytes_seen,
        })
    };
    0
}

#[unsafe(no_mangle)]
pub extern "system" fn UnviGetGraphicsTraceCount() -> u32 {
    unvi_graphics::snapshot().len().min(u32::MAX as usize) as u32
}

#[unsafe(no_mangle)]
pub extern "system" fn UnviRecordGraphicsCall(call_id: u32) -> HResult {
    let (call, module, symbol) = match call_id {
        1 => (
            unvi_graphics::GraphicsCall::XboxCreateDevice,
            "d3d12_xs.dll",
            "D3D12XboxCreateDevice",
        ),
        2 => (
            unvi_graphics::GraphicsCall::ConfigureVirtualMemory,
            "d3d12_xs.dll",
            "D3D12ConfigureVirtualMemoryX",
        ),
        3 => (
            unvi_graphics::GraphicsCall::CreateCommandQueue,
            "ID3D12Device",
            "CreateCommandQueue",
        ),
        4 => (
            unvi_graphics::GraphicsCall::CreateResource,
            "ID3D12Device",
            "CreateCommittedResource",
        ),
        5 => (
            unvi_graphics::GraphicsCall::ExecuteCommandLists,
            "ID3D12CommandQueue",
            "ExecuteCommandLists",
        ),
        6 => (
            unvi_graphics::GraphicsCall::SignalFence,
            "ID3D12CommandQueue",
            "Signal",
        ),
        7 => (
            unvi_graphics::GraphicsCall::WaitFence,
            "ID3D12Fence",
            "Wait",
        ),
        8 => (
            unvi_graphics::GraphicsCall::CreatePipeline,
            "ID3D12Device",
            "CreatePipelineState",
        ),
        9 => (
            unvi_graphics::GraphicsCall::SerializeRootSignature,
            "d3d12_xs.dll",
            "D3D12SerializeVersionedRootSignature",
        ),
        _ => return 0x8007_0057_u32 as i32,
    };
    unvi_graphics::record_call(call, module, symbol);
    0
}

#[unsafe(no_mangle)]
pub extern "system" fn UnviGetInstalledHookCount() -> u32 {
    unvi_hooks::installed_hooks().len().min(u32::MAX as usize) as u32
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn UnviInstallIatHook(
    slot: *mut *mut c_void,
    expected: *mut c_void,
    replacement: *mut c_void,
    out_id: *mut u64,
) -> HResult {
    if out_id.is_null() {
        return 0x8000_4003_u32 as i32;
    }
    // SAFETY: caller supplies the loaded module's IAT slot and expected value.
    match unsafe { unvi_hooks::install_global_iat(slot, expected, replacement) } {
        Ok(record) => {
            // SAFETY: output pointer was checked above.
            unsafe { out_id.write(record.id) };
            0
        }
        Err(error) => hook_error_hresult(error),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn UnviInstallVTableHook(
    slot: *mut *mut c_void,
    expected: *mut c_void,
    replacement: *mut c_void,
    out_id: *mut u64,
) -> HResult {
    if out_id.is_null() {
        return 0x8000_4003_u32 as i32;
    }
    // SAFETY: caller supplies a live COM vtable slot and expected value.
    match unsafe { unvi_hooks::install_global_vtable(slot, expected, replacement) } {
        Ok(record) => {
            // SAFETY: output pointer was checked above.
            unsafe { out_id.write(record.id) };
            0
        }
        Err(error) => hook_error_hresult(error),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn UnviRemoveHook(id: u64) -> HResult {
    // SAFETY: the hook manager validates the id and restores only its own slot.
    match unsafe { unvi_hooks::remove_global(id) } {
        Ok(_) => 0,
        Err(error) => hook_error_hresult(error),
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_chad_XDspConnectWithMaximumStreamLimit(
    base: *mut c_void,
    base_length: u32,
    ir_seconds: u32,
    max_streams: u32,
    max_channels: u32,
    out: *mut *mut c_void,
) -> HResult {
    // SAFETY: signature follows the observed XDsp declaration; ABI is provisional.
    unsafe {
        unvi_dsp::connect(
            base,
            base_length,
            ir_seconds,
            max_streams,
            max_channels,
            out.cast::<*mut Dsp>(),
        )
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_chad_XDspDisconnect(dsp: *mut c_void) -> HResult {
    // SAFETY: signature follows the observed XDsp declaration; ABI is provisional.
    unsafe { unvi_dsp::disconnect(dsp.cast::<Dsp>()) }
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_chad_XDspActivate(
    dsp: *mut c_void,
    desc: *const c_void,
    status: *mut *const c_void,
    stream: *mut *mut c_void,
) -> HResult {
    // SAFETY: signature follows the observed XDsp declaration; ABI is provisional.
    unsafe {
        unvi_dsp::activate(
            dsp.cast::<Dsp>(),
            desc.cast::<StreamDesc>(),
            status.cast::<*const Status>(),
            stream.cast::<*mut Stream>(),
        )
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_chad_XDspDeactivate(stream: *mut c_void) -> HResult {
    // SAFETY: signature follows the observed XDsp declaration; ABI is provisional.
    unsafe { unvi_dsp::deactivate(stream.cast::<Stream>()) }
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_chad_XDspSubmitCommand(
    stream: *mut c_void,
    command: *const c_void,
    ticket: *mut u32,
) -> HResult {
    // SAFETY: signature follows the observed XDsp declaration; ABI is provisional.
    unsafe { unvi_dsp::submit_command(stream.cast::<Stream>(), command.cast::<Command>(), ticket) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn __unvi_xapu_XApuConnect(
    input: *const c_void,
    output: *mut c_void,
    handle: *mut *mut c_void,
) -> HResult {
    // SAFETY: the wrapper preserves pointer-sized ABI fields; the GDK layout is provisional.
    unsafe { unvi_xbox::xapu::XApuConnect(input.cast(), output.cast(), handle.cast()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn __unvi_xapu_XApuDisconnect(handle: *mut c_void) -> HResult {
    // SAFETY: the opaque handle is owned by XApuConnect; the GDK ABI is provisional.
    unsafe { unvi_xbox::xapu::XApuDisconnect(handle.cast()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn __unvi_xapu_XApuEnqueueCommand(
    handle: *mut c_void,
    command: *const c_void,
    total: *mut u32,
) -> HResult {
    // SAFETY: the wrapper preserves pointer-sized ABI fields; the GDK layout is provisional.
    unsafe { unvi_xbox::xapu::XApuEnqueueCommand(handle.cast(), command.cast(), total) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn __unvi_xapu_XApuDequeueResult(
    handle: *mut c_void,
    out: *mut c_void,
) -> HResult {
    // SAFETY: the wrapper preserves pointer-sized ABI fields; the GDK layout is provisional.
    unsafe { unvi_xbox::xapu::XApuDequeueResult(handle.cast(), out.cast()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn __unvi_xapu_XApuGetResultCount(
    handle: *mut c_void,
    total: *mut u32,
) -> u32 {
    // SAFETY: the wrapper preserves pointer-sized ABI fields; the GDK layout is provisional.
    unsafe { unvi_xbox::xapu::XApuGetResultCount(handle.cast(), total) }
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_acphal_AcpHalAllocateShapeContexts(
    contexts: *mut unvi_xbox::acphal::ShapeContexts,
) -> HResult {
    unvi_xbox::acphal::AcpHalAllocateShapeContexts(contexts)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_acphal_AcpHalCreate(
    out: *mut *mut unvi_xbox::acphal::Acp,
) -> HResult {
    unvi_xbox::acphal::AcpHalCreate(out)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_acphal_AcpHalReleaseShapeContexts(hal: *mut c_void) -> HResult {
    unvi_xbox::acphal::AcpHalReleaseShapeContexts(hal)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_acphal_ApuAlloc(
    out: *mut *mut c_void,
    apu: *mut u32,
    size: u32,
    align: u32,
    flags: u32,
) -> HResult {
    unvi_xbox::acphal::ApuAlloc(out, apu, size, align, flags)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_acphal_ApuCreateHeap(cached: u32, non_cached: u32) -> HResult {
    unvi_xbox::acphal::ApuCreateHeap(cached, non_cached)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_acphal_ApuFree(ptr: *mut c_void) {
    unvi_xbox::acphal::ApuFree(ptr)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_acphal_ApuIsVirtualAddressValid(
    ptr: *const c_void,
    align: u32,
) -> i32 {
    unvi_xbox::acphal::ApuIsVirtualAddressValid(ptr, align)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_acphal_ApuMapApuAddress(apu: u32) -> *mut c_void {
    unvi_xbox::acphal::ApuMapApuAddress(apu)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_acphal_ApuMapVirtualAddress(ptr: *const c_void) -> u32 {
    unvi_xbox::acphal::ApuMapVirtualAddress(ptr)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_xmem_XMemAlloc(size: usize, attributes: u64) -> *mut c_void {
    unvi_memory::xmem::XMemAlloc(size, attributes)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_xmem_XMemAllocDefault(size: usize, attributes: u64) -> *mut c_void {
    unvi_memory::xmem::XMemAllocDefault(size, attributes)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_xmem_XMemAllocatePhysicalPages(
    flags: u64,
    count: *mut usize,
    pages: *mut usize,
) -> i32 {
    unvi_memory::xmem::XMemAllocatePhysicalPages(flags, count, pages)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_xmem_XMemFree(address: *mut c_void, attributes: u64) {
    unvi_memory::xmem::XMemFree(address, attributes)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_xmem_XMemFreeDefault(address: *mut c_void, attributes: u64) {
    unvi_memory::xmem::XMemFreeDefault(address, attributes)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_xmem_XMemFreePhysicalPages(count: usize, pages: *const usize) -> i32 {
    unvi_memory::xmem::XMemFreePhysicalPages(count, pages)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_xmem_XMemGetWorkingSetStatistics(
    which: u32,
    out: *mut unvi_memory::xmem::WorkingSet,
) -> i32 {
    unvi_memory::xmem::XMemGetWorkingSetStatistics(which, out)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_xmem_XMemIsToolsMemAvailable() -> i32 {
    unvi_memory::xmem::XMemIsToolsMemAvailable()
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_xmem_XMemMapPhysicalPages(
    address: *mut c_void,
    count: usize,
    pages: *const usize,
) -> *mut c_void {
    unvi_memory::xmem::XMemMapPhysicalPages(address, count, pages)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_xmem_XMemMapPhysicalPagesScatter(
    addresses: *const *mut c_void,
    count: usize,
    pages: *const usize,
) -> i32 {
    unvi_memory::xmem::XMemMapPhysicalPagesScatter(addresses, count, pages)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_xmem_XMemTransferMemory(kind: u32, size: usize) -> i32 {
    unvi_memory::xmem::XMemTransferMemory(kind, size)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_xmem_XMemVirtualAlloc(
    base: *mut c_void,
    size: usize,
    kind: u32,
    flags: u64,
    protect: u32,
) -> *mut c_void {
    unvi_memory::xmem::XMemVirtualAlloc(base, size, kind, flags, protect)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_xmem_XMemVirtualQuery(
    process: *mut c_void,
    address: *const c_void,
    out: *mut unvi_memory::xmem::BasicInformation,
) -> i32 {
    unvi_memory::xmem::XMemVirtualQuery(process, address, out)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_xg_XGCreateTextureComputer(
    desc: *const unvi_xg::ResourceDesc,
    out: *mut unvi_xg::This,
) -> HResult {
    unvi_xg::XGCreateTextureComputer(desc, out)
}

#[unsafe(no_mangle)]
pub extern "system" fn __unvi_xg_XGSuggestSwizzleMode(
    desc: *const unvi_xg::ResourceDesc,
    flags: u32,
    out: *mut u32,
) -> HResult {
    unvi_xg::XGSuggestSwizzleMode(desc, flags, out)
}

#[cfg(windows)]
#[unsafe(no_mangle)]
pub extern "system" fn __unvi_dstorage_DStorageGetFactory(
    iid: *const unvi_xbox::com::Guid,
    out: *mut *mut c_void,
) -> HResult {
    unsafe { unvi_xbox::native_dstorage::get_factory(iid, out) }
}

// Native ABI targets for callers that have already been adapted to Windows COM.
#[cfg(windows)]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn __unvi_dstorage_OpenWindowsFile(
    factory: *mut c_void,
    path: *const u16,
    out: *mut *mut c_void,
) -> HResult {
    unsafe { unvi_xbox::native_dstorage::linear::open_file(factory, path, out) }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn __unvi_dstorage_CreateWindowsQueue(
    factory: *mut c_void,
    source: u64,
    capacity: u16,
    priority: i8,
    name: *const std::ffi::c_char,
    out: *mut *mut c_void,
) -> HResult {
    unsafe {
        unvi_xbox::native_dstorage::linear::create_queue(
            factory, source, capacity, priority, name, out,
        )
    }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn __unvi_dstorage_CreateWindowsDeviceQueue(
    factory: *mut c_void,
    source: u64,
    capacity: u16,
    priority: i8,
    name: *const std::ffi::c_char,
    device: *mut c_void,
    out: *mut *mut c_void,
) -> HResult {
    unsafe {
        unvi_xbox::native_dstorage::linear::create_queue_with_device(
            factory, source, capacity, priority, name, device, out,
        )
    }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn __unvi_dstorage_CreateWindowsStatusArray(
    factory: *mut c_void,
    capacity: u32,
    name: *const std::ffi::c_char,
    out: *mut *mut c_void,
) -> HResult {
    unsafe { unvi_xbox::native_dstorage::linear::create_status_array(factory, capacity, name, out) }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn __unvi_dstorage_EnqueueWindowsLinearRequest(
    queue: *mut c_void,
    request: *const unvi_xbox::native_dstorage::linear::LinearRequest,
    compression: u32,
) -> HResult {
    let Some(request) = (unsafe { request.as_ref() }) else {
        return 0x8007_0057_u32 as i32;
    };
    match compression {
        0 => unsafe { unvi_xbox::native_dstorage::linear::enqueue(queue, request) },
        1 => unsafe { unvi_xbox::native_dstorage::linear::enqueue_gdeflate(queue, request) },
        _ => 0x8000_4001_u32 as i32,
    }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn __unvi_dstorage_EnqueueWindowsBufferRequest(
    queue: *mut c_void,
    request: *const unvi_xbox::native_dstorage::linear::LinearRequest,
    offset: u64,
    compression: u32,
) -> HResult {
    let Some(request) = (unsafe { request.as_ref() }) else {
        return 0x8007_0057_u32 as i32;
    };
    match compression {
        0 | 1 => unsafe {
            unvi_xbox::native_dstorage::linear::enqueue_buffer(
                queue,
                request,
                offset,
                compression == 1,
            )
        },
        _ => 0x8000_4001_u32 as i32,
    }
}

/// # Safety
/// Native Windows interfaces, COMMON subresources and exact native footprints are required.
#[cfg(windows)]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn __unvi_dstorage_EnqueueWindowsTextureRange(
    queue: *mut c_void,
    device: *mut c_void,
    request: *const unvi_xbox::native_dstorage::linear::LinearRequest,
    first: u32,
    count: u32,
    compression: u32,
) -> HResult {
    let Some(request) = (unsafe { request.as_ref() }) else {
        return 0x8007_0057_u32 as i32;
    };
    match compression {
        0 | 1 => unsafe {
            unvi_xbox::native_dstorage::linear::enqueue_texture_range(
                queue,
                device,
                request,
                first,
                count,
                compression == 1,
            )
        },
        _ => 0x8000_4001_u32 as i32,
    }
}

/// # Safety
/// Native factory and valid caller-owned memory; no concurrent destination access.
#[cfg(windows)]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn __unvi_dstorage_ReadWindowsObservedMemory(
    factory: *mut c_void,
    request: *const unvi_xbox::native_dstorage::linear::LinearRequest,
    compression: u32,
    timeout_ms: u32,
) -> HResult {
    let Some(request) = (unsafe { request.as_ref() }) else {
        return 0x8007_0057_u32 as i32;
    };
    match compression {
        0 | 1 => unsafe {
            unvi_xbox::native_dstorage::linear::read_observed(
                factory,
                request,
                compression == 1,
                timeout_ms,
            )
        },
        _ => 0x8000_4001_u32 as i32,
    }
}

/// # Safety
/// The description and output slots must satisfy the Windows serializer contract.
#[cfg(windows)]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn __unvi_d3d12_xs_D3D12SerializeVersionedRootSignature(
    desc: *const c_void,
    blob: *mut *mut c_void,
    error: *mut *mut c_void,
) -> HResult {
    // SAFETY: the caller must satisfy the host serializer's pointer contract.
    unsafe { unvi_graphics::d3d12::serialize_versioned_root_signature(desc, blob, error) }
}

/// Native device entry point. The Xbox create parameters are logged, not applied.
///
/// # Safety
/// `out` must be a writable interface slot.
#[cfg(windows)]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn __unvi_d3d12_xs_D3D12XboxCreateDevice(
    adapter: *mut c_void,
    params: *const u8,
    iid: *const c_void,
    out: *mut *mut c_void,
) -> HResult {
    // The candidate callsite zero-fills 0x50 bytes of parameters.
    let params = (!params.is_null())
        .then(|| unsafe { std::slice::from_raw_parts(params, 0x50) }.to_vec())
        .unwrap_or_default();
    unvi_diagnostics::record(
        unvi_diagnostics::Severity::Info,
        "d3d12",
        format!("D3D12XboxCreateDevice adapter={adapter:p} iid={iid:p} params={params:02x?}"),
    );
    // SAFETY: `out` is forwarded; the native helper requests ID3D12Device11.
    let hr = unsafe { unvi_graphics::d3d12::create_native_device11(std::ptr::null_mut(), out) };
    if hr >= 0 {
        // SAFETY: a successful call stored a live ID3D12Device11 in `out`.
        unsafe {
            unvi_graphics::d3d12::native_sync::set_device(*out);
            unvi_graphics::d3d12::xbox_abi::install_device_shims(*out);
        };
    }
    unvi_diagnostics::record(
        unvi_diagnostics::Severity::Info,
        "d3d12",
        format!("D3D12XboxCreateDevice -> {hr:#010x}"),
    );
    hr
}

/// shortcut: accepts the GPU VA layout without reserving it, implement once the caller's reservation is traced.
///
/// # Safety
/// `desc` must be null or point to the 32-byte block the candidate passes.
#[cfg(windows)]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn __unvi_d3d12_xs_D3D12ConfigureVirtualMemoryX(
    desc: *const u8,
) -> HResult {
    let bytes = (!desc.is_null())
        .then(|| unsafe { std::slice::from_raw_parts(desc, 0x20) }.to_vec())
        .unwrap_or_default();
    unvi_diagnostics::record(
        unvi_diagnostics::Severity::Warning,
        "d3d12",
        format!("D3D12ConfigureVirtualMemoryX desc={bytes:02x?} (accepted without effect)"),
    );
    0
}

/// # Safety
/// Same contract as the Windows SDK function of the same name.
#[cfg(windows)]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn __unvi_d3d12_xs_D3D12CreateRootSignatureDeserializer(
    data: *const c_void,
    size: usize,
    iid: *const c_void,
    out: *mut *mut c_void,
) -> HResult {
    // SAFETY: forwarded from the caller.
    unsafe { unvi_graphics::d3d12::create_root_signature_deserializer(data, size, iid, out) }
}

fn hook_error_hresult(error: unvi_hooks::HookError) -> HResult {
    match error {
        unvi_hooks::HookError::InvalidSlot => 0x8007_0057_u32 as i32,
        unvi_hooks::HookError::TargetChanged => 0x8000_4005_u32 as i32,
        unvi_hooks::HookError::Protection => 0x8007_0005_u32 as i32,
        unvi_hooks::HookError::HookNotFound => 0x8007_0490_u32 as i32,
        unvi_hooks::HookError::AlreadyRemoved => 0x8000_4005_u32 as i32,
        unvi_hooks::HookError::InlineBackendUnavailable => 0x8000_4001_u32 as i32,
    }
}

#[cfg(all(test, windows))]
mod native_dstorage_test;

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::ptr::{null, null_mut};

    #[test]
    fn d3d12_root_signature_export_returns_a_native_blob() {
        #[repr(C)]
        struct RootSignatureDesc {
            parameter_count: u32,
            parameters: *const c_void,
            sampler_count: u32,
            samplers: *const c_void,
            flags: u32,
        }

        #[repr(C)]
        struct VersionedRootSignatureDesc {
            version: u32,
            desc: RootSignatureDesc,
        }

        #[repr(C)]
        struct BlobVTable {
            query_interface: *const c_void,
            add_ref: *const c_void,
            release: unsafe extern "system" fn(*mut c_void) -> u32,
            get_buffer_pointer: unsafe extern "system" fn(*mut c_void) -> *const u8,
            get_buffer_size: unsafe extern "system" fn(*mut c_void) -> usize,
        }

        let desc = VersionedRootSignatureDesc {
            version: 1,
            desc: RootSignatureDesc {
                parameter_count: 0,
                parameters: null(),
                sampler_count: 0,
                samplers: null(),
                flags: 0,
            },
        };
        let mut blob = null_mut();
        // SAFETY: desc uses the Windows SDK layout for an empty version 1.0 root signature.
        let hr = unsafe {
            __unvi_d3d12_xs_D3D12SerializeVersionedRootSignature(
                std::ptr::from_ref(&desc).cast(),
                &mut blob,
                null_mut(),
            )
        };
        assert_eq!(hr, 0, "serializer returned {hr:#010x}");
        assert!(!blob.is_null());
        // SAFETY: the successful call returned one owned ID3DBlob reference.
        let magic = unsafe {
            let vtable = &**blob.cast::<*const BlobVTable>();
            let bytes = (vtable.get_buffer_pointer)(blob);
            let size = (vtable.get_buffer_size)(blob);
            let magic = (!bytes.is_null() && size >= 4).then(|| bytes.cast::<[u8; 4]>().read());
            (vtable.release)(blob);
            magic
        };
        assert_eq!(magic, Some(*b"DXBC"));
    }
}
