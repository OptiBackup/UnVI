//! Owned Windows D3D12 buffers for transfers between CPU and GPU memory.

use std::ffi::c_void;
use std::ptr::{NonNull, null, null_mut};

use windows_sys::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_POINTER};
use windows_sys::core::HRESULT;

use super::Guid;
use super::com::OwnedInterface;
use crate::{GraphicsCall, record_call};

const RESOURCE_IID: Guid = Guid {
    data1: 0x6964_42be,
    data2: 0xa72e,
    data3: 0x4059,
    data4: [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
};
const STATE_COMMON: u32 = 0;
const STATE_GENERIC_READ: u32 = 0xac3;
const STATE_COPY_DEST: u32 = 0x400;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum BufferMemory {
    Default = 1,
    Upload = 2,
    Readback = 3,
}

#[repr(C)]
struct HeapProperties {
    kind: u32,
    cpu_page_property: u32,
    memory_pool_preference: u32,
    creation_node_mask: u32,
    visible_node_mask: u32,
}

#[repr(C)]
struct BufferDesc {
    dimension: u32,
    alignment: u64,
    width: u64,
    height: u32,
    depth_or_array_size: u16,
    mip_levels: u16,
    format: u32,
    sample_count: u32,
    sample_quality: u32,
    layout: u32,
    flags: u32,
}

#[repr(C)]
struct DeviceResourceVtable {
    preceding_methods: [*const c_void; 27],
    create_committed_resource: unsafe extern "system" fn(
        *mut c_void,
        *const HeapProperties,
        u32,
        *const BufferDesc,
        u32,
        *const c_void,
        *const Guid,
        *mut *mut c_void,
    ) -> HRESULT,
}

#[derive(Default)]
#[repr(C)]
struct Range {
    begin: usize,
    end: usize,
}

#[repr(C)]
struct ResourceVtable {
    preceding_methods: [*const c_void; 8],
    map: unsafe extern "system" fn(*mut c_void, u32, *const Range, *mut *mut c_void) -> HRESULT,
    unmap: unsafe extern "system" fn(*mut c_void, u32, *const Range),
}

struct Mapping<'a> {
    resource: &'a OwnedInterface,
    address: NonNull<u8>,
    written: Range,
}

impl Drop for Mapping<'_> {
    fn drop(&mut self) {
        // SAFETY: the live resource was mapped once and is unmapped here.
        unsafe {
            (self.resource.vtable::<ResourceVtable>().unmap)(
                self.resource.as_ptr(),
                0,
                &self.written,
            )
        };
    }
}

pub struct NativeBuffer {
    resource: OwnedInterface,
    size: usize,
    memory: BufferMemory,
}

impl NativeBuffer {
    /// Creates a native buffer with the initial state required by its heap type.
    ///
    /// # Safety
    /// A non-null `device` must be a live Windows `ID3D12Device` interface.
    pub unsafe fn create(
        device: *mut c_void,
        size: usize,
        memory: BufferMemory,
    ) -> Result<Self, HRESULT> {
        if device.is_null() {
            return Err(E_POINTER);
        }
        if size == 0 || size > isize::MAX as usize {
            return Err(E_INVALIDARG);
        }
        let heap = HeapProperties {
            kind: memory as u32,
            cpu_page_property: 0,
            memory_pool_preference: 0,
            creation_node_mask: 1,
            visible_node_mask: 1,
        };
        let desc = BufferDesc {
            dimension: 1,
            alignment: 0,
            width: size as u64,
            height: 1,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 0,
            sample_count: 1,
            sample_quality: 0,
            layout: 1,
            flags: 0,
        };
        let state = match memory {
            BufferMemory::Default => STATE_COMMON,
            BufferMemory::Upload => STATE_GENERIC_READ,
            BufferMemory::Readback => STATE_COPY_DEST,
        };
        let mut out = null_mut();
        record_call(
            GraphicsCall::CreateResource,
            "ID3D12Device",
            "CreateCommittedResource",
        );
        // SAFETY: device and the buffer layouts follow the Windows SDK.
        let resource = unsafe {
            let vtable = &*device.cast::<*const DeviceResourceVtable>().read();
            let hr = (vtable.create_committed_resource)(
                device,
                &heap,
                0,
                &desc,
                state,
                null(),
                &RESOURCE_IID,
                &mut out,
            );
            OwnedInterface::from_output(hr, out)?
        };
        Ok(Self {
            resource,
            size,
            memory,
        })
    }

    /// Borrows the native resource interface. Keep the buffer live through GPU use.
    pub fn as_ptr(&self) -> *mut c_void {
        self.resource.as_ptr()
    }

    /// Fills part of an upload buffer directly through its CPU mapping.
    ///
    /// # Safety
    /// The caller must exclude other CPU and GPU access to this range while mapped.
    pub unsafe fn fill_upload(
        &mut self,
        offset: usize,
        size: usize,
        fill: impl FnOnce(&mut [u8]) -> Result<(), HRESULT>,
    ) -> Result<(), HRESULT> {
        if self.memory != BufferMemory::Upload {
            return Err(E_INVALIDARG);
        }
        let written = self.range(offset, size)?;
        let mapping = self.map(Range::default(), written)?;
        // SAFETY: the mapping covers the checked range and the caller excludes aliasing.
        let bytes =
            unsafe { std::slice::from_raw_parts_mut(mapping.address.as_ptr().add(offset), size) };
        fill(bytes)
    }

    /// Copies bytes from a completed GPU readback.
    ///
    /// # Safety
    /// GPU writes to this range must have completed before calling readback.
    /// `out` must not alias the resource mapping.
    pub unsafe fn readback(&self, offset: usize, out: &mut [u8]) -> Result<(), HRESULT> {
        if self.memory != BufferMemory::Readback {
            return Err(E_INVALIDARG);
        }
        let read = self.range(offset, out.len())?;
        let mapping = self.map(read, Range::default())?;
        // SAFETY: the mapping covers the checked range and GPU writes are complete.
        unsafe {
            std::ptr::copy_nonoverlapping(
                mapping.address.as_ptr().add(offset),
                out.as_mut_ptr(),
                out.len(),
            )
        };
        Ok(())
    }

    fn range(&self, offset: usize, size: usize) -> Result<Range, HRESULT> {
        let end = offset.checked_add(size).filter(|end| *end <= self.size);
        end.map(|end| Range { begin: offset, end })
            .ok_or(E_INVALIDARG)
    }

    fn map(&self, read: Range, written: Range) -> Result<Mapping<'_>, HRESULT> {
        let mut address = null_mut();
        // SAFETY: the owned Windows buffer has one mappable subresource.
        unsafe {
            let vtable = self.resource.vtable::<ResourceVtable>();
            let hr = (vtable.map)(self.as_ptr(), 0, &read, &mut address);
            if hr < 0 {
                return Err(hr);
            }
            let Some(address) = NonNull::new(address.cast()) else {
                (vtable.unmap)(self.as_ptr(), 0, &Range::default());
                return Err(E_FAIL);
            };
            Ok(Mapping {
                resource: &self.resource,
                address,
                written,
            })
        }
    }
}
