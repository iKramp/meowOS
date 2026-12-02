use core::{fmt::Debug, sync::atomic::AtomicU32};
use std::{boxed::Box, error::KernelError, kerror, kerror_unwrapped};

use crate::{
    drivers::block_device::disk::DirEntry,
    memory::addresses::PhysAddr,
    vfs::{
        FileReadResult, InodeExtraData,
        file::{EmptyFileHandleExtraData, FileHandleExtraData},
    },
};

use super::{DeviceDetails, DeviceId, Inode, InodeIndex, Vfs, filesystem_trait::FileSystem};

mod fb_adapter;
mod null_adapter;
mod proc_adapter;
mod static_fs_adapter;
mod tty_adapter;

pub use fb_adapter::{FbAdapter, framebuffer_has_users};
pub use null_adapter::NullAdapter;
pub use proc_adapter::ProcAdapter;
pub use static_fs_adapter::StaticFsAdapter;
pub use tty_adapter::TtyAdapter;
use uuid::Uuid;

#[derive(Debug)]
pub(super) struct VfsAdapterDevice {
    part_count: AtomicU32,
}

impl VfsAdapterDevice {
    pub const fn new() -> Self {
        Self {
            part_count: AtomicU32::new(0),
        }
    }

    fn get_partition(&self) -> u64 {
        self.part_count.fetch_add(1, core::sync::atomic::Ordering::SeqCst) as u64
    }

    pub fn allocate_device(&self, vfs: &mut Vfs) -> (DeviceId, DeviceDetails) {
        let new_part = self.get_partition();
        let device = vfs.allocate_device();
        let dev_details = DeviceDetails {
            drive: Uuid::nil(),
            partition: Uuid::from_u64_pair(0, new_part),
        };
        vfs.devices.insert(device, dev_details.clone());
        (device, dev_details)
    }
}

#[allow(clippy::too_many_arguments)]
#[async_trait::async_trait]
pub trait VfsAdapterTrait: Debug + Send + Sync {
    fn device_id(&self) -> DeviceId;
    fn partition_id(&self) -> Uuid;
    //Might be unused by some filesystems, but this is called for every new FileHandle, not Inode
    //Filesystems may return extra data to be used later, but it can't be data that may become
    //inconsistent by writes/reads to other instances of FileHandle to the same Inode.
    //Open may also be called for FileHandles that are cloned from existing FileHandles (extra data
    //is not blindly copied). This happens when cloning namespaces
    fn open(&self, _inode: InodeIndex, _extra_data: &dyn InodeExtraData) -> Result<Box<dyn FileHandleExtraData>, KernelError> {
        Ok(Box::new(EmptyFileHandleExtraData))
    }
    fn close(&self, _inode: InodeIndex, _extra_data: Box<dyn FileHandleExtraData>) -> Result<(), KernelError> {
        Ok(())
    }
    async fn read(
        &self,
        inode: InodeIndex,
        f_handle_extra_data: &dyn FileHandleExtraData,
        inode_extra_data: &dyn InodeExtraData,
        offset_bytes: u64,
        size_bytes: u64,
        buffer: &[PhysAddr],
        blocking: bool,
    ) -> Result<(u64, FileReadResult), KernelError>;
    async fn read_dir(&self, inode: InodeIndex, inode_extra_data: &dyn InodeExtraData) -> Result<Box<[DirEntry]>, KernelError>;
    async fn write(
        &self,
        inode: InodeIndex,
        f_handle_extra_data: &dyn FileHandleExtraData,
        inode_extra_data: &dyn InodeExtraData,
        offset: u64,
        size: u64,
        buffer: &[PhysAddr],
    ) -> ((Inode, u64), Option<KernelError>);
    async fn stat(&self, inode: InodeIndex, parent: InodeIndex) -> Result<Inode, KernelError>;
}

#[async_trait::async_trait]
impl<T: VfsAdapterTrait> FileSystem for T {
    fn device_id(&self) -> DeviceId {
        VfsAdapterTrait::device_id(self)
    }

    fn partition_id(&self) -> Uuid {
        VfsAdapterTrait::partition_id(self)
    }

    fn f_handle_open(
        &self,
        inode: InodeIndex,
        inode_extra_data: &dyn InodeExtraData,
    ) -> Result<Box<dyn FileHandleExtraData>, KernelError> {
        VfsAdapterTrait::open(self, inode, inode_extra_data)
    }

    fn f_handle_close(&self, inode: InodeIndex, extra_data: Box<dyn FileHandleExtraData>) -> Result<(), KernelError> {
        VfsAdapterTrait::close(self, inode, extra_data)
    }

    async fn read(
        &self,
        inode: InodeIndex,
        f_handle_extra_data: &dyn FileHandleExtraData,
        inode_extra_data: &dyn InodeExtraData,
        offset_bytes: u64,
        size_bytes: u64,
        buffer: &[PhysAddr],
        blocking: bool,
    ) -> Result<(u64, FileReadResult), KernelError> {
        VfsAdapterTrait::read(
            self,
            inode,
            f_handle_extra_data,
            inode_extra_data,
            offset_bytes,
            size_bytes,
            buffer,
            blocking,
        )
        .await
    }

    async fn read_dir(&self, inode: InodeIndex, inode_extra_data: &dyn InodeExtraData) -> Result<Box<[DirEntry]>, KernelError> {
        VfsAdapterTrait::read_dir(self, inode, inode_extra_data).await
    }

    async fn write(
        &self,
        inode: InodeIndex,
        f_handle_extra_data: &dyn FileHandleExtraData,
        inode_extra_data: &dyn InodeExtraData,
        offset: u64,
        size: u64,
        buffer: &[PhysAddr],
    ) -> ((Inode, u64), Option<KernelError>) {
        VfsAdapterTrait::write(self, inode, f_handle_extra_data, inode_extra_data, offset, size, buffer).await
    }

    async fn stat(&self, inode: InodeIndex, parent: InodeIndex) -> Result<Inode, KernelError> {
        VfsAdapterTrait::stat(self, inode, parent).await
    }

    async fn unmount(&self) -> Result<(), KernelError> {
        kerror!(UnsupportedOperation)
    }

    async fn set_stat(
        &self,
        _inode_index: InodeIndex,
        _inode_data: Inode,
        _inode_extra_data: &dyn InodeExtraData,
    ) -> Result<(), KernelError> {
        kerror!(UnsupportedOperation)
    }

    async fn create(
        &self,
        _name: &str,
        _parent_dir: InodeIndex,
        _parent_inode_extra_data: &dyn InodeExtraData,
        _type_mode: super::InodeTypeAndPerms,
        _uid: u16,
        _gid: u16,
    ) -> ((Inode, Inode), Option<KernelError>) {
        return (
            (Inode::empty(), Inode::empty()),
            Some(kerror_unwrapped!(UnsupportedOperation)),
        );
    }

    async fn unlink(
        &self,
        _parent_inode: InodeIndex,
        _parent_inode_extra_data: &dyn InodeExtraData,
        _name: &str,
    ) -> ((Inode, Inode), Option<KernelError>) {
        (
            (Inode::empty(), Inode::empty()),
            Some(kerror_unwrapped!(UnsupportedOperation)),
        )
    }

    async fn remove_inode(&self, _inode: InodeIndex) -> Result<(), KernelError> {
        kerror!(UnsupportedOperation)
    }

    async fn link(
        &self,
        _inode: InodeIndex,
        _parent_dir: InodeIndex,
        _parent_inode_extra_data: &dyn InodeExtraData,
        _name: &str,
    ) -> ((Inode, Inode), Option<KernelError>) {
        (
            (Inode::empty(), Inode::empty()),
            Some(kerror_unwrapped!(UnsupportedOperation)),
        )
    }

    async fn truncate(
        &self,
        _inode: InodeIndex,
        _f_handle_extra_data: &dyn FileHandleExtraData,
        _inode_extra_data: &dyn InodeExtraData,
        _size: u64,
    ) -> Result<(), KernelError> {
        kerror!(UnsupportedOperation)
    }

    async fn rename(
        &self,
        _inode: InodeIndex,
        _parent_inode: InodeIndex,
        _parent_f_handle_extra_data: &dyn FileHandleExtraData,
        _parent_inode_extra_data: &dyn InodeExtraData,
        _name: &str,
    ) -> Result<(), KernelError> {
        kerror!(UnsupportedOperation)
    }
}
