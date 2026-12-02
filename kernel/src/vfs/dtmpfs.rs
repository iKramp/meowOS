//!A module for a directory temporary filesystem (dtmpfs).
//!It is the root filesystem before any actual disk is mounted. It cannot store any files, but
//!provides a directory structure for mounpoints

use std::{
    boxed::Box,
    collections::btree_map::BTreeMap,
    error::KernelError,
    kerror, kerror_unwrapped, lock_w_info, println,
    string::{String, ToString},
    sync::{arc::Arc, no_int_spinlock::NoIntSpinlock},
    vec::Vec,
};

use uuid::Uuid;

use crate::{
    drivers::block_device::disk::DirEntry,
    memory::addresses::*,
    vfs::{FileReadResult, InodeExtraData, file::FileHandleExtraData},
};

use super::{
    DeviceId, InodeIndex, InodeTypeAndPerms, ROOT_INODE_INDEX,
    filesystem_trait::{FileSystem, FileSystemFactory},
};

#[derive(Debug)]
pub(super) struct Dtmpfs {
    global_lock: NoIntSpinlock<DtmpfsInner>,
}

#[derive(Debug)]
struct DtmpfsInner {
    root: u64,
    inodes: BTreeMap<u64, DtmpfsNode>,
    inode_index: u64,
}

#[derive(Debug)]
struct DtmpfsNode {
    children: Vec<(String, u64)>, // (name, inode)
}

pub(super) fn init_dtmpfs() {
    crate::vfs::register_filesystem_driver_factory(Arc::new(DtmpfsFactory));
}

pub(super) struct DtmpfsFactory;

impl DtmpfsFactory {
    pub const UUID: Uuid = uuid::uuid!("cc956e68-649d-4744-aca4-c56b4c68c09d");
}

#[async_trait::async_trait]
impl FileSystemFactory for DtmpfsFactory {
    async fn mount(
        &self,
        _partition: crate::drivers::block_device::disk::MountedPartition,
    ) -> Result<Arc<dyn FileSystem + Send>, KernelError> {
        println!("Mounting dtmpfs");
        let mut inodes = BTreeMap::new();
        inodes.insert(ROOT_INODE_INDEX, DtmpfsNode { children: Vec::new() });
        let fs = Dtmpfs {
            global_lock: NoIntSpinlock::new(DtmpfsInner {
                root: ROOT_INODE_INDEX, // Root inode index
                inodes,
                inode_index: 3,
            }),
        };
        Ok(Arc::new(fs))
    }

    fn uuid(&self) -> Uuid {
        DtmpfsFactory::UUID
    }

    fn name(&self) -> &str {
        "dtmpfs"
    }
}

#[async_trait::async_trait]
impl FileSystem for Dtmpfs {
    fn device_id(&self) -> DeviceId {
        unsafe { DeviceId(0) }
    }

    fn partition_id(&self) -> Uuid {
        DtmpfsFactory::UUID
    }

    async fn unmount(&self) -> Result<(), KernelError> {
        Ok(())
    }

    async fn read(
        &self,
        _inode: InodeIndex,
        _f_handle_extra_data: &dyn FileHandleExtraData,
        _inode_extra_data: &dyn InodeExtraData,
        _offset_bytes: u64,
        _size_bytes: u64,
        _buffer: &[PhysAddr],
        _blocking: bool,
    ) -> Result<(u64, FileReadResult), KernelError> {
        kerror!(UnsupportedOperation)
    }

    async fn read_dir(&self, inode: InodeIndex, _inode_extra_data: &dyn InodeExtraData) -> Result<Box<[DirEntry]>, KernelError> {
        let inner = lock_w_info!(self.global_lock);
        let mut entries = Vec::new();
        if let Some(node) = inner.inodes.get(&inode) {
            for (name, child_inode) in &node.children {
                entries.push(crate::drivers::block_device::disk::DirEntry {
                    name: name.clone().into_boxed_str(),
                    inode: *child_inode,
                });
            }
        }
        drop(inner);
        Ok(entries.into_boxed_slice())
    }

    async fn write(
        &self,
        _inode: InodeIndex,
        _f_handle_extra_data: &dyn FileHandleExtraData,
        _inode_extra_data: &dyn InodeExtraData,
        _offset: u64,
        _size: u64,
        _buffer: &[PhysAddr],
    ) -> ((super::Inode, u64), Option<KernelError>) {
        return ((super::Inode::empty(), 0), Some(kerror_unwrapped!(UnsupportedOperation)));
    }

    async fn stat(&self, inode: InodeIndex, _parent: InodeIndex) -> Result<super::Inode, KernelError> {
        Ok(super::Inode {
            index: inode,
            device: self.device_id(),
            type_mode: InodeTypeAndPerms::new_dir(0o755), //rwxr-xr-x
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

    async fn set_stat(
        &self,
        _inode_index: InodeIndex,
        _inode_data: super::Inode,
        _extra_data: &dyn InodeExtraData,
    ) -> Result<(), KernelError> {
        kerror!(UnsupportedOperation)
    }

    async fn create(
        &self,
        name: &str,
        parent_dir: InodeIndex,
        _parent_inode_extra_data: &dyn InodeExtraData,
        _type_mode: InodeTypeAndPerms,
        _uid: u16,
        _gid: u16,
    ) -> ((super::Inode, super::Inode), Option<KernelError>) {
        let mut inner = lock_w_info!(self.global_lock);
        let inode_index = inner.inode_index;
        inner.inode_index += 1;
        inner.inodes.insert(inode_index, DtmpfsNode { children: Vec::new() });

        let Some(parent_inode) = inner.inodes.get_mut(&parent_dir) else {
            return (
                (super::Inode::empty(), super::Inode::empty()),
                Some(kerror_unwrapped!(InodeNotPresent)),
            );
        };

        let mut error = None;

        parent_inode.children.push((name.to_string(), inode_index));
        drop(inner);

        let parent_inode_res = self.stat(parent_dir, parent_dir).await;
        let parent_inode = match parent_inode_res {
            Ok(inode) => inode,
            Err(e) => {
                if !e.code.fs_continue() {
                    return ((super::Inode::empty(), super::Inode::empty()), Some(e));
                }
                error = Some(e);
                super::Inode::empty()
            }
        };

        let child_inode_res = self.stat(inode_index, inode_index).await;
        let child_inode = match child_inode_res {
            Ok(inode) => inode,
            Err(e) => {
                if !e.code.fs_continue() {
                    return ((super::Inode::empty(), super::Inode::empty()), Some(e));
                }
                error = Some(e);
                super::Inode::empty()
            }
        };

        ((parent_inode, child_inode), error)
    }

    async fn unlink(
        &self,
        _parent_inode: InodeIndex,
        _parent_inode_extra_data: &dyn InodeExtraData,
        _name: &str,
    ) -> ((super::Inode, super::Inode), Option<KernelError>) {
        (
            (super::Inode::empty(), super::Inode::empty()),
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
    ) -> ((super::Inode, super::Inode), Option<KernelError>) {
        (
            (super::Inode::empty(), super::Inode::empty()),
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
        inode: InodeIndex,
        parent_inode: InodeIndex,
        _parent_f_handle_extra_data: &dyn FileHandleExtraData,
        _parent_inode_extra_data: &dyn InodeExtraData,
        name: &str,
    ) -> Result<(), KernelError> {
        let mut inner = lock_w_info!(self.global_lock);
        let Some(parent_node) = inner.inodes.get_mut(&parent_inode) else {
            return Ok(());
        };
        if let Some((_, child_inode)) = parent_node.children.iter_mut().find(|(n, _)| n == name) {
            *child_inode = inode;
        } else {
            parent_node.children.push((name.to_string(), inode));
        }
        Ok(())
    }
}
