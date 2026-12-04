#![deny(unsafe_op_in_unsafe_fn)]

pub mod texture;
pub mod xg;

pub use xg::{
    Computer, LayoutOut, MipOut, PackedMips, PlaneOut, ResourceDesc, SubresourceTiling, This,
};
pub use xg::{XGCreateTextureComputer, XGSuggestSwizzleMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XgExport {
    pub name: &'static str,
    pub abi_verified: bool,
    pub implemented: bool,
}

pub const EXPORTS: [XgExport; 2] = [
    XgExport {
        name: "XGCreateTextureComputer",
        abi_verified: false,
        implemented: true,
    },
    XgExport {
        name: "XGSuggestSwizzleMode",
        abi_verified: false,
        implemented: true,
    },
];
