#![deny(unsafe_op_in_unsafe_fn)]

pub mod acphal;
pub mod com;
#[cfg(windows)]
pub mod files;
#[cfg(windows)]
pub mod native_dstorage;
pub use unvi_xma as xma;

pub mod xapu;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XboxModule {
    pub name: &'static str,
    pub import_count_in_candidate: Option<u16>,
    pub implementation_ready: bool,
}

pub const MODULES: [XboxModule; 11] = [
    XboxModule {
        name: "chad.dll",
        import_count_in_candidate: Some(5),
        implementation_ready: false,
    },
    XboxModule {
        name: "xmem.dll",
        import_count_in_candidate: Some(12),
        implementation_ready: false,
    },
    XboxModule {
        name: "d3d12_xs.dll",
        import_count_in_candidate: Some(3),
        implementation_ready: false,
    },
    XboxModule {
        name: "xg_xs.dll",
        import_count_in_candidate: Some(2),
        implementation_ready: false,
    },
    XboxModule {
        name: "XCRDAPI.dll",
        import_count_in_candidate: Some(1),
        implementation_ready: false,
    },
    XboxModule {
        name: "xapu.dll",
        import_count_in_candidate: Some(5),
        implementation_ready: false,
    },
    XboxModule {
        name: "AcpHal.dll",
        import_count_in_candidate: Some(9),
        implementation_ready: false,
    },
    XboxModule {
        name: "XboxBvhBuilder.dll",
        import_count_in_candidate: Some(7),
        implementation_ready: false,
    },
    XboxModule {
        name: "amd_fidelityfx_loader_xbox.dll",
        import_count_in_candidate: Some(4),
        implementation_ready: false,
    },
    XboxModule {
        name: "libHttpClient.GDK.dll",
        import_count_in_candidate: Some(38),
        implementation_ready: false,
    },
    XboxModule {
        name: "Bink2Scarlett.dll",
        import_count_in_candidate: Some(23),
        implementation_ready: false,
    },
];
