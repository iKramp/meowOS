use crate::{
    memory::addresses::*,
    vfs::{DeviceId, FileReadResult, FileSystem, InodeExtraData, InodeTypeAndPerms, file::FileHandleExtraData},
};

use super::{DirEntry, VfsAdapterTrait};
use std::{
    boxed::Box,
    error::KernelError,
    kerror, lock_w_info, println,
    sync::{arc::Arc, once_lock::OnceLock},
};

static PROC_ADAPTER: OnceLock<Arc<dyn FileSystem + Send>> = OnceLock::new();

#[derive(Debug)]
pub struct ProcAdapter {
    device_id: crate::vfs::DeviceId,
    device_details: crate::vfs::DeviceDetails,
}

impl ProcAdapter {
    pub fn get() -> Arc<dyn FileSystem + Send> {
        PROC_ADAPTER
            .get_or_init(|| {
                let device_details = crate::vfs::VFS_ADAPTER_DEVICE.allocate_device(&mut lock_w_info!(crate::vfs::VFS));
                println!("proc adapter created with device_id: {:?}", device_details.0);
                Arc::new(Self {
                    device_id: device_details.0,
                    device_details: device_details.1,
                })
            })
            .clone()
    }
}

#[async_trait::async_trait]
impl VfsAdapterTrait for ProcAdapter {
    fn device_id(&self) -> DeviceId {
        self.device_id
    }

    fn partition_id(&self) -> uuid::Uuid {
        self.device_details.partition
    }

    async fn read(
        &self,
        _inode: crate::vfs::InodeIndex,
        _f_handle_extra_data: &dyn FileHandleExtraData,
        _inode_extra_data: &dyn InodeExtraData,
        _offset_bytes: u64,
        _size_bytes: u64,
        _buffer: &[PhysAddr],
        _blocking: bool,
    ) -> Result<(u64, FileReadResult), KernelError> {
        todo!()
    }

    async fn read_dir(
        &self,
        _inode: crate::vfs::InodeIndex,
        _inode_extra_data: &dyn InodeExtraData,
    ) -> Result<Box<[DirEntry]>, KernelError> {
        kerror!(UnsupportedOperation)
    }

    async fn write(
        &self,
        _inode: crate::vfs::InodeIndex,
        _f_handle_extra_data: &dyn FileHandleExtraData,
        _inode_extra_data: &dyn InodeExtraData,
        _offset: u64,
        _size: u64,
        _buffer: &[PhysAddr],
    ) -> ((crate::vfs::Inode, u64), Option<KernelError>) {
        todo!();
    }

    async fn stat(
        &self,
        inode: crate::vfs::InodeIndex,
        _parent: crate::vfs::InodeIndex,
    ) -> Result<crate::vfs::Inode, KernelError> {
        Ok(crate::vfs::Inode {
            index: inode,
            device: self.device_id,
            type_mode: InodeTypeAndPerms::new_dir(0o755),
            link_cnt: 1,
            uid: 0,
            gid: 0,
            size: 0,
            access_time: 0,
            modification_time: 0,
            stat_change_time: 0,
            internal_synchronization: true,
            requires_aligned_position: false,
            extra_data: Box::new(crate::vfs::EmptyExtraInodeData),
        })
    }
}
