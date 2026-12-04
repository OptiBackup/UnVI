#![forbid(unsafe_code)]

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SymbolId {
    Name(String),
    Ordinal(u16),
}

impl fmt::Display for SymbolId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Name(name) => f.write_str(name),
            Self::Ordinal(ordinal) => write!(f, "#{ordinal}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleClass {
    WindowsNative,
    NativeRuntime,
    GameProvided,
    XboxRuntime,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImplementationState {
    Implemented,
    Stubbed,
    WrapperOnly,
    Pending,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbiStatus {
    Verified,
    CandidateVerified,
    Provisional,
    Unknown,
}

#[derive(Debug, Clone, Copy)]
pub struct ExportBinding {
    pub source_module: &'static str,
    pub source_name: &'static str,
    pub alias: &'static str,
    pub state: ImplementationState,
    pub abi: AbiStatus,
    pub detail: &'static str,
}

impl ExportBinding {
    pub const fn redirectable(&self) -> bool {
        matches!(self.state, ImplementationState::Implemented)
            && matches!(self.abi, AbiStatus::Verified)
    }
}

pub const DSP_EXPORTS: [ExportBinding; 5] = [
    ExportBinding {
        source_module: "chad.dll",
        source_name: "XDspActivate",
        alias: "__unvi_chad_XDspActivate",
        state: ImplementationState::Stubbed,
        abi: AbiStatus::Provisional,
        detail: "Stream processing currently returns silence",
    },
    ExportBinding {
        source_module: "chad.dll",
        source_name: "XDspConnectWithMaximumStreamLimit",
        alias: "__unvi_chad_XDspConnectWithMaximumStreamLimit",
        state: ImplementationState::Implemented,
        abi: AbiStatus::Provisional,
        detail: "Connection handle and stream-limit state are implemented; DSP processing and ABI remain incomplete",
    },
    ExportBinding {
        source_module: "chad.dll",
        source_name: "XDspDeactivate",
        alias: "__unvi_chad_XDspDeactivate",
        state: ImplementationState::Implemented,
        abi: AbiStatus::Provisional,
        detail: "Stream lifecycle teardown is implemented; DSP processing and ABI remain incomplete",
    },
    ExportBinding {
        source_module: "chad.dll",
        source_name: "XDspDisconnect",
        alias: "__unvi_chad_XDspDisconnect",
        state: ImplementationState::Implemented,
        abi: AbiStatus::Provisional,
        detail: "Active-stream guard and client release are implemented; DSP ABI remains provisional",
    },
    ExportBinding {
        source_module: "chad.dll",
        source_name: "XDspSubmitCommand",
        alias: "__unvi_chad_XDspSubmitCommand",
        state: ImplementationState::Stubbed,
        abi: AbiStatus::Provisional,
        detail: "Command output is zero-filled",
    },
];

pub const XAPU_EXPORTS: [ExportBinding; 5] = [
    ExportBinding {
        source_module: "xapu.dll",
        source_name: "XApuConnect",
        alias: "__unvi_xapu_XApuConnect",
        state: ImplementationState::Implemented,
        abi: AbiStatus::Provisional,
        detail: "Opus decoder and connection state are implemented; the GDK ABI remains unverified",
    },
    ExportBinding {
        source_module: "xapu.dll",
        source_name: "XApuDisconnect",
        alias: "__unvi_xapu_XApuDisconnect",
        state: ImplementationState::Implemented,
        abi: AbiStatus::Provisional,
        detail: "Connection teardown is implemented; the GDK ABI remains unverified",
    },
    ExportBinding {
        source_module: "xapu.dll",
        source_name: "XApuEnqueueCommand",
        alias: "__unvi_xapu_XApuEnqueueCommand",
        state: ImplementationState::Implemented,
        abi: AbiStatus::Provisional,
        detail: "Opus command processing and result queue are implemented; the GDK ABI remains unverified",
    },
    ExportBinding {
        source_module: "xapu.dll",
        source_name: "XApuDequeueResult",
        alias: "__unvi_xapu_XApuDequeueResult",
        state: ImplementationState::Implemented,
        abi: AbiStatus::Provisional,
        detail: "Result dequeue is implemented; the GDK ABI remains unverified",
    },
    ExportBinding {
        source_module: "xapu.dll",
        source_name: "XApuGetResultCount",
        alias: "__unvi_xapu_XApuGetResultCount",
        state: ImplementationState::Implemented,
        abi: AbiStatus::Provisional,
        detail: "Pending/dequeued result counters are implemented; the GDK ABI remains unverified",
    },
];

pub const XMEM_EXPORTS: [ExportBinding; 13] = [
    ExportBinding {
        source_module: "xmem.dll",
        source_name: "XMemAlloc",
        alias: "__unvi_xmem_XMemAlloc",
        state: ImplementationState::Implemented,
        abi: AbiStatus::Provisional,
        detail: "XMem allocator with candidate hook export support; GDK ABI remains provisional",
    },
    ExportBinding {
        source_module: "xmem.dll",
        source_name: "XMemAllocDefault",
        alias: "__unvi_xmem_XMemAllocDefault",
        state: ImplementationState::Implemented,
        abi: AbiStatus::Provisional,
        detail: "Host-backed allocator with XMem alignment attributes; GDK ABI remains provisional",
    },
    ExportBinding {
        source_module: "xmem.dll",
        source_name: "XMemAllocatePhysicalPages",
        alias: "__unvi_xmem_XMemAllocatePhysicalPages",
        state: ImplementationState::Implemented,
        abi: AbiStatus::Provisional,
        detail: "64 KiB pagefile-section allocator and page-number registry; console ABI remains provisional",
    },
    ExportBinding {
        source_module: "xmem.dll",
        source_name: "XMemFree",
        alias: "__unvi_xmem_XMemFree",
        state: ImplementationState::Implemented,
        abi: AbiStatus::Provisional,
        detail: "Uses the executable's __XMemAllocationHooks__ export when present; GDK ABI remains provisional",
    },
    ExportBinding {
        source_module: "xmem.dll",
        source_name: "XMemFreeDefault",
        alias: "__unvi_xmem_XMemFreeDefault",
        state: ImplementationState::Implemented,
        abi: AbiStatus::Provisional,
        detail: "Frees UnVI host allocations using the matching XMem attributes; GDK ABI remains provisional",
    },
    ExportBinding {
        source_module: "xmem.dll",
        source_name: "XMemFreePhysicalPages",
        alias: "__unvi_xmem_XMemFreePhysicalPages",
        state: ImplementationState::Implemented,
        abi: AbiStatus::Provisional,
        detail: "Removes physical page ownership while preserving still-mapped views; console ABI remains provisional",
    },
    ExportBinding {
        source_module: "xmem.dll",
        source_name: "XMemGetWorkingSetStatistics",
        alias: "__unvi_xmem_XMemGetWorkingSetStatistics",
        state: ImplementationState::Implemented,
        abi: AbiStatus::Provisional,
        detail: "Host process/physical-memory approximation using the ported 0x50-byte layout; flags and full GDK contract remain provisional",
    },
    ExportBinding {
        source_module: "xmem.dll",
        source_name: "XMemIsToolsMemAvailable",
        alias: "__unvi_xmem_XMemIsToolsMemAvailable",
        state: ImplementationState::Implemented,
        abi: AbiStatus::Provisional,
        detail: "Returns available for the observed candidate assertion; UnVI currently exposes a zero-sized tools partition",
    },
    ExportBinding {
        source_module: "xmem.dll",
        source_name: "XMemMapPhysicalPages",
        alias: "__unvi_xmem_XMemMapPhysicalPages",
        state: ImplementationState::Implemented,
        abi: AbiStatus::Provisional,
        detail: "Maps registered 64 KiB section pages into reserved placeholders; D3D12 observer integration remains pending",
    },
    ExportBinding {
        source_module: "xmem.dll",
        source_name: "XMemMapPhysicalPagesScatter",
        alias: "__unvi_xmem_XMemMapPhysicalPagesScatter",
        state: ImplementationState::Implemented,
        abi: AbiStatus::Provisional,
        detail: "Scatter maps or unmaps registered 64 KiB pages using the ported view manager; D3D12 observer integration remains pending",
    },
    ExportBinding {
        source_module: "xmem.dll",
        source_name: "XMemTransferMemory",
        alias: "__unvi_xmem_XMemTransferMemory",
        state: ImplementationState::Stubbed,
        abi: AbiStatus::Provisional,
        detail: "Supports zero-length transfers and kind 0 title-to-system accounting; nonzero tools transfer kinds remain unsupported",
    },
    ExportBinding {
        source_module: "xmem.dll",
        source_name: "XMemVirtualAlloc",
        alias: "__unvi_xmem_XMemVirtualAlloc",
        state: ImplementationState::Implemented,
        abi: AbiStatus::CandidateVerified,
        detail: "Scarlett x64 call sites confirm five arguments and a pointer result; Windows loader replay covers the observed reservations and commit, with Xbox GPU semantics still pending",
    },
    ExportBinding {
        source_module: "xmem.dll",
        source_name: "XMemVirtualQuery",
        alias: "__unvi_xmem_XMemVirtualQuery",
        state: ImplementationState::WrapperOnly,
        abi: AbiStatus::Provisional,
        detail: "Host VirtualQueryEx plus XMem flags; committed pages report graphics memory for the BVH builder",
    },
];

pub const XG_EXPORTS: [ExportBinding; 2] = [
    ExportBinding {
        source_module: "xg_xs.dll",
        source_name: "XGCreateTextureComputer",
        alias: "__unvi_xg_XGCreateTextureComputer",
        state: ImplementationState::Implemented,
        abi: AbiStatus::CandidateVerified,
        detail: "Candidate call sites confirm ResourceDesc 0x38, output object and used vtable slots 0x08/0x10/0x40/0x50; unobserved slots and full GDK layout semantics remain provisional",
    },
    ExportBinding {
        source_module: "xg_xs.dll",
        source_name: "XGSuggestSwizzleMode",
        alias: "__unvi_xg_XGSuggestSwizzleMode",
        state: ImplementationState::Implemented,
        abi: AbiStatus::CandidateVerified,
        detail: "Candidate call sites confirm desc/flags/out and HRESULT; swizzle selection is a heuristic and is not verified against the newer GDK implementation",
    },
];

pub const DSTORAGE_EXPORTS: [ExportBinding; 1] = [ExportBinding {
    source_module: "xcrdapi.dll",
    source_name: "DStorageGetFactory",
    alias: "__unvi_dstorage_DStorageGetFactory",
    state: ImplementationState::WrapperOnly,
    abi: AbiStatus::CandidateVerified,
    detail: "Console factory IID returns thin console interfaces over the official Windows DirectStorage runtime; compressed ranges need verified GDeflate sidecars",
}];

pub const D3D12_EXPORTS: [ExportBinding; 4] = [
    ExportBinding {
        source_module: "d3d12_xs.dll",
        source_name: "D3D12SerializeVersionedRootSignature",
        alias: "__unvi_d3d12_xs_D3D12SerializeVersionedRootSignature",
        state: ImplementationState::WrapperOnly,
        abi: AbiStatus::CandidateVerified,
        detail: "Both Scarlett callers pass a D3D12 v1.1 descriptor and two blob outputs; Windows loader replay covers local and populated descriptors, with full Xbox flag semantics still pending",
    },
    ExportBinding {
        source_module: "d3d12_xs.dll",
        source_name: "D3D12XboxCreateDevice",
        alias: "__unvi_d3d12_xs_D3D12XboxCreateDevice",
        state: ImplementationState::Implemented,
        abi: AbiStatus::CandidateVerified,
        detail: "Creates a native ID3D12Device11 behind a shadow vtable that bridges struct returns and maps observed Xbox slots; create parameters are logged, not applied",
    },
    ExportBinding {
        source_module: "d3d12_xs.dll",
        source_name: "D3D12ConfigureVirtualMemoryX",
        alias: "__unvi_d3d12_xs_D3D12ConfigureVirtualMemoryX",
        state: ImplementationState::Stubbed,
        abi: AbiStatus::Provisional,
        detail: "Accepts the 32-byte layout block without reserving GPU VA",
    },
    ExportBinding {
        source_module: "d3d12_xs.dll",
        source_name: "D3D12CreateRootSignatureDeserializer",
        alias: "__unvi_d3d12_xs_D3D12CreateRootSignatureDeserializer",
        state: ImplementationState::WrapperOnly,
        abi: AbiStatus::Provisional,
        detail: "Forwards to the Windows D3D12 runtime",
    },
];

pub const ACPHAL_EXPORTS: [ExportBinding; 9] = [
    ExportBinding {
        source_module: "AcpHal.dll",
        source_name: "AcpHalAllocateShapeContexts",
        alias: "__unvi_acphal_AcpHalAllocateShapeContexts",
        state: ImplementationState::Implemented,
        abi: AbiStatus::CandidateVerified,
        detail: "Candidate confirms count[4] at +0x10, xmaContextArray at +0x38 and 64-byte XMA stride; 0x60 total layout and 32-bit APU fields remain reference-derived",
    },
    ExportBinding {
        source_module: "AcpHal.dll",
        source_name: "AcpHalCreate",
        alias: "__unvi_acphal_AcpHalCreate",
        state: ImplementationState::Stubbed,
        abi: AbiStatus::CandidateVerified,
        detail: "Out-pointer and HRESULT are observed; slots 0, 1, 2 and 5 are used, while slots 3/4 and non-XMA SHAPE execution remain provisional",
    },
    ExportBinding {
        source_module: "AcpHal.dll",
        source_name: "AcpHalReleaseShapeContexts",
        alias: "__unvi_acphal_AcpHalReleaseShapeContexts",
        state: ImplementationState::Implemented,
        abi: AbiStatus::CandidateVerified,
        detail: "Candidate teardown calls this after vtable slot 5; the handle is treated as opaque and context teardown waits for the XMA reader",
    },
    ExportBinding {
        source_module: "AcpHal.dll",
        source_name: "ApuAlloc",
        alias: "__unvi_acphal_ApuAlloc",
        state: ImplementationState::Implemented,
        abi: AbiStatus::CandidateVerified,
        detail: "Five-argument shape is confirmed; the observed flags=2 request fits non-cached capacity; flags routing is reference-derived and never falls back to cached",
    },
    ExportBinding {
        source_module: "AcpHal.dll",
        source_name: "ApuCreateHeap",
        alias: "__unvi_acphal_ApuCreateHeap",
        state: ImplementationState::Implemented,
        abi: AbiStatus::CandidateVerified,
        detail: "Candidate passes cached and non-cached capacities and checks HRESULT; the bounded host pools are an approximation of the APU address space",
    },
    ExportBinding {
        source_module: "AcpHal.dll",
        source_name: "ApuFree",
        alias: "__unvi_acphal_ApuFree",
        state: ImplementationState::Implemented,
        abi: AbiStatus::CandidateVerified,
        detail: "Candidate callsites pass one host pointer; return value is unused, and allocator returns the block to its originating pool",
    },
    ExportBinding {
        source_module: "AcpHal.dll",
        source_name: "ApuIsVirtualAddressValid",
        alias: "__unvi_acphal_ApuIsVirtualAddressValid",
        state: ImplementationState::Implemented,
        abi: AbiStatus::CandidateVerified,
        detail: "Candidate callsites pass a host pointer and alignment and consume AL; the callsites do not distinguish BOOL from BOOLEAN width",
    },
    ExportBinding {
        source_module: "AcpHal.dll",
        source_name: "ApuMapApuAddress",
        alias: "__unvi_acphal_ApuMapApuAddress",
        state: ImplementationState::Implemented,
        abi: AbiStatus::CandidateVerified,
        detail: "Candidate callsites pass a 32-bit APU address and consume a host pointer",
    },
    ExportBinding {
        source_module: "AcpHal.dll",
        source_name: "ApuMapVirtualAddress",
        alias: "__unvi_acphal_ApuMapVirtualAddress",
        state: ImplementationState::Implemented,
        abi: AbiStatus::CandidateVerified,
        detail: "Candidate callsites pass a host pointer and consume a 32-bit APU address",
    },
];

pub fn normalize_module(name: &str) -> String {
    name.rsplit(['\\', '/'])
        .next()
        .unwrap_or(name)
        .trim()
        .to_ascii_lowercase()
}

pub fn classify_module(name: &str) -> ModuleClass {
    let name = normalize_module(name);
    if name.starts_with("api-ms-win-crt-") {
        return ModuleClass::NativeRuntime;
    }
    if name.starts_with("api-ms-win-") || name.starts_with("ext-ms-win-") {
        return ModuleClass::WindowsNative;
    }

    if matches!(
        name.as_str(),
        "kernel32.dll"
            | "kernelbase.dll"
            | "ntdll.dll"
            | "user32.dll"
            | "gdi32.dll"
            | "advapi32.dll"
            | "bcrypt.dll"
            | "ws2_32.dll"
            | "winhttp.dll"
            | "mfplat.dll"
            | "mfreadwrite.dll"
            | "ole32.dll"
            | "oleaut32.dll"
            | "gameinput.dll"
            | "xaudio2_9.dll"
            | "crypt32.dll"
    ) {
        return ModuleClass::WindowsNative;
    }

    if matches!(
        name.as_str(),
        "msvcp140.dll"
            | "msvcp140_1.dll"
            | "msvcp140_2.dll"
            | "msvcp140_atomic_wait.dll"
            | "msvcp140_codecvt_ids.dll"
            | "vcruntime140.dll"
            | "vcruntime140_1.dll"
            | "concrt140.dll"
            | "vcomp140.dll"
            | "vccorlib140.dll"
    ) {
        return ModuleClass::NativeRuntime;
    }

    if matches!(
        name.as_str(),
        "chad.dll"
            | "xmem.dll"
            | "d3d12_xs.dll"
            | "xg_xs.dll"
            | "xcrdapi.dll"
            | "xapu.dll"
            | "acphal.dll"
    ) {
        return ModuleClass::XboxRuntime;
    }

    if matches!(
        name.as_str(),
        "xboxbvhbuilder.dll"
            | "amd_fidelityfx_loader_xbox.dll"
            | "libhttpclient.gdk.dll"
            | "bink2scarlett.dll"
            | "gameinput.dll"
    ) {
        return ModuleClass::GameProvided;
    }

    ModuleClass::Unknown
}

pub fn find_binding(module: &str, symbol: &SymbolId) -> Option<&'static ExportBinding> {
    let module = normalize_module(module);
    let SymbolId::Name(symbol) = symbol else {
        return None;
    };
    DSP_EXPORTS
        .iter()
        .chain(XAPU_EXPORTS.iter())
        .chain(XMEM_EXPORTS.iter())
        .chain(XG_EXPORTS.iter())
        .chain(DSTORAGE_EXPORTS.iter())
        .chain(D3D12_EXPORTS.iter())
        .chain(ACPHAL_EXPORTS.iter())
        .find(|binding| {
            normalize_module(binding.source_module) == module && binding.source_name == symbol
        })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AliasError {
    EmptyModule,
    EmptyName,
}

impl fmt::Display for AliasError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyModule => f.write_str("module name is empty"),
            Self::EmptyName => f.write_str("symbol name is empty"),
        }
    }
}

impl std::error::Error for AliasError {}

pub fn make_alias(module: &str, symbol: &SymbolId) -> Result<String, AliasError> {
    let module = normalize_module(module);
    if module.is_empty() {
        return Err(AliasError::EmptyModule);
    }

    let stem = module.strip_suffix(".dll").unwrap_or(&module);
    let module_token = if stem
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        stem.to_owned()
    } else {
        format!("{}_m{}", sanitize(stem.as_bytes()), hex(stem.as_bytes()))
    };
    let symbol_token = match symbol {
        SymbolId::Name(name) if !name.is_empty() => {
            if name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                name.clone()
            } else {
                format!("hex_{}", hex(name.as_bytes()))
            }
        }
        SymbolId::Name(_) => return Err(AliasError::EmptyName),
        SymbolId::Ordinal(ordinal) => format!("ordinal_{ordinal}"),
    };

    Ok(format!("__unvi_{module_token}_{symbol_token}"))
}

fn sanitize(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len());
    for byte in bytes {
        if byte.is_ascii_alphanumeric() || *byte == b'_' {
            output.push((*byte as char).to_ascii_lowercase());
        } else {
            output.push('_');
        }
    }
    output
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(DIGITS[(byte >> 4) as usize] as char);
        output.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_preserve_module_identity() {
        let symbol = SymbolId::Name("CreateDevice".into());
        assert_eq!(
            make_alias("chad.dll", &symbol).unwrap(),
            "__unvi_chad_CreateDevice"
        );
        assert_eq!(
            make_alias("xmem.dll", &symbol).unwrap(),
            "__unvi_xmem_CreateDevice"
        );
    }

    #[test]
    fn module_lookup_is_case_insensitive() {
        let symbol = SymbolId::Name("XDspActivate".into());
        assert_eq!(
            find_binding("CHAD.DLL", &symbol).unwrap().alias,
            "__unvi_chad_XDspActivate"
        );
    }

    #[test]
    fn mangled_names_are_encoded_without_loss() {
        let alias = make_alias(
            "XboxBvhBuilder.dll",
            &SymbolId::Name("?Build@XboxBvhBuilder@@QEAA".into()),
        )
        .unwrap();
        assert_eq!(
            alias,
            "__unvi_xboxbvhbuilder_hex_3f4275696c644058626f784276684275696c646572404051454141"
        );
    }

    #[test]
    fn ordinal_aliases_are_explicit() {
        assert_eq!(
            make_alias("ws2_32.dll", &SymbolId::Ordinal(111)).unwrap(),
            "__unvi_ws2_32_ordinal_111"
        );
    }

    #[test]
    fn punctuation_in_module_names_cannot_collapse_to_the_same_alias() {
        let symbol = SymbolId::Name("Open".into());
        let first = make_alias("api-ms-win-core-file-l1-1-0.dll", &symbol).unwrap();
        let second = make_alias("api_ms_win_core_file_l1_1_0.dll", &symbol).unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn provisional_dsp_bindings_are_not_patchable() {
        assert!(DSP_EXPORTS.iter().all(|binding| !binding.redirectable()));
    }

    #[test]
    fn xapu_implementations_remain_pending_until_the_gdk_abi_is_verified() {
        let binding = find_binding("xapu.dll", &SymbolId::Name("XApuConnect".into())).unwrap();
        assert_eq!(binding.alias, "__unvi_xapu_XApuConnect");
        assert_eq!(binding.state, ImplementationState::Implemented);
        assert_eq!(binding.abi, AbiStatus::Provisional);
        assert!(!binding.redirectable());
    }

    #[test]
    fn xmem_exports_have_unique_aliases_and_remain_unpatchable_until_abi_verification() {
        let mut aliases: Vec<_> = XMEM_EXPORTS.iter().map(|binding| binding.alias).collect();
        aliases.sort_unstable();
        aliases.dedup();
        assert_eq!(aliases.len(), XMEM_EXPORTS.len());
        assert!(XMEM_EXPORTS.iter().all(|binding| !binding.redirectable()));
        let binding =
            find_binding("XMEM.DLL", &SymbolId::Name("XMemMapPhysicalPages".into())).unwrap();
        assert_eq!(binding.alias, "__unvi_xmem_XMemMapPhysicalPages");
        assert_eq!(binding.state, ImplementationState::Implemented);
        assert_eq!(binding.abi, AbiStatus::Provisional);
        let allocate =
            find_binding("xmem.dll", &SymbolId::Name("XMemVirtualAlloc".into())).unwrap();
        assert_eq!(allocate.abi, AbiStatus::CandidateVerified);
    }

    #[test]
    fn xg_candidate_abis_are_confirmed_but_remain_unpatchable_without_sdk_verification() {
        let mut aliases: Vec<_> = XG_EXPORTS.iter().map(|binding| binding.alias).collect();
        aliases.sort_unstable();
        aliases.dedup();
        assert_eq!(aliases.len(), XG_EXPORTS.len());
        assert!(XG_EXPORTS.iter().all(|binding| !binding.redirectable()));
        let binding = find_binding(
            "XG_XS.DLL",
            &SymbolId::Name("XGCreateTextureComputer".into()),
        )
        .unwrap();
        assert_eq!(binding.alias, "__unvi_xg_XGCreateTextureComputer");
        assert_eq!(binding.state, ImplementationState::Implemented);
        assert_eq!(binding.abi, AbiStatus::CandidateVerified);
        let suggest =
            find_binding("xg_xs.dll", &SymbolId::Name("XGSuggestSwizzleMode".into())).unwrap();
        assert_eq!(suggest.abi, AbiStatus::CandidateVerified);
        assert!(!suggest.redirectable());
    }

    #[test]
    fn dstorage_factory_alias_is_unique_and_only_candidate_verified() {
        let binding = &DSTORAGE_EXPORTS[0];
        assert_eq!(binding.alias, "__unvi_dstorage_DStorageGetFactory");
        assert_eq!(binding.state, ImplementationState::WrapperOnly);
        assert_eq!(binding.abi, AbiStatus::CandidateVerified);
        assert!(!binding.redirectable());
        let resolved =
            find_binding("XCRDAPI.DLL", &SymbolId::Name("DStorageGetFactory".into())).unwrap();
        assert_eq!(resolved.alias, binding.alias);
        assert_eq!(resolved.source_module, binding.source_module);
    }

    #[test]
    fn d3d12_root_signature_wrapper_has_a_candidate_abi() {
        let symbol = SymbolId::Name("D3D12SerializeVersionedRootSignature".into());
        let binding = find_binding("d3d12_xs.dll", &symbol).unwrap();
        assert_eq!(binding.alias, make_alias("d3d12_xs.dll", &symbol).unwrap());
        assert_eq!(binding.state, ImplementationState::WrapperOnly);
        assert_eq!(binding.abi, AbiStatus::CandidateVerified);
        assert!(!binding.redirectable());
    }

    #[test]
    fn acphal_candidate_bindings_are_exported_but_not_globally_redirectable() {
        assert_eq!(ACPHAL_EXPORTS.len(), 9);
        let mut aliases: Vec<_> = ACPHAL_EXPORTS.iter().map(|binding| binding.alias).collect();
        aliases.sort_unstable();
        aliases.dedup();
        assert_eq!(aliases.len(), ACPHAL_EXPORTS.len());
        assert!(
            ACPHAL_EXPORTS
                .iter()
                .all(|binding| binding.abi == AbiStatus::CandidateVerified
                    && !binding.redirectable())
        );
        let binding = find_binding("ACPHAL.DLL", &SymbolId::Name("ApuCreateHeap".into())).unwrap();
        assert_eq!(binding.alias, "__unvi_acphal_ApuCreateHeap");
        assert_eq!(binding.state, ImplementationState::Implemented);
    }
}
