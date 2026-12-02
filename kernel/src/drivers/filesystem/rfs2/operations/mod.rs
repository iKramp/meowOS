use crate::memory::addresses::*;
use crate::vfs::file::FileHandleExtraData;
use core::str::{self};
use std::{boxed::Box, error::KernelError, println, string::ToString, vec::Vec};
use std::{kerror, kerror_unwrapped};

use super::InodeIndex;
use crate::vfs::{DeviceId, Inode as VfsInode, InodeExtraData};
use crate::vfs::{FileReadResult, InodeIndex as VfsInodeIndex};
use crate::{
    drivers::{
        block_device::disk::DirEntry as VfsDirEntry,
        filesystem::rfs2::{BLOCK_SIZE_SECTORS, BlockPtr, Rfs2, WorkingBlock, btree::BTreeNode},
    },
    memory::physical_allocator,
    vfs::{FileSystem, InodeTypeAndPerms},
};

mod dir_ops;
mod format;
mod increase_size;
mod read;
mod truncate;
mod write;

const PTRS_PER_BLOCK: usize = 4096 / core::mem::size_of::<BlockPtr>();
const PTRS_IN_ROOT: usize = (BLOCK_SIZE_SECTORS - 1) * 512 / core::mem::size_of::<BlockPtr>();

#[repr(C)]
#[derive(Debug, Clone)]
struct DirEntry {
    inode: InodeIndex,
    len: u8,
    name: [u8; 256 - core::mem::size_of::<InodeIndex>() - 1],
}

impl DirEntry {
    pub fn is_name(&self, name: &str) -> bool {
        let name_bytes = name.as_bytes();
        if name_bytes.len() != self.len as usize {
            return false;
        }
        &self.name[0..name_bytes.len()] == name_bytes
    }

    pub fn set_name(&mut self, name: &str) {
        let name_bytes = name.as_bytes();
        self.len = name_bytes.len() as u8;
        self.name[..name_bytes.len()].copy_from_slice(name_bytes);
    }
}

#[allow(clippy::from_over_into)]
impl Into<VfsDirEntry> for &DirEntry {
    fn into(self) -> VfsDirEntry {
        let name = &self.name[0..self.len as usize];
        let name_str = str::from_utf8(name).unwrap_or("non-utf8 name");
        VfsDirEntry {
            inode: self.inode as VfsInodeIndex,
            name: name_str.to_string().into_boxed_str(),
        }
    }
}

#[derive(Debug, Clone)]
#[repr(C)]
struct InodeInfo {
    size: u64,
    levels: u8,
    type_flags: InodeTypeAndPerms,
    owner_uid: u16,
    owner_gid: u16,
    link_count: u16,
    creation_seconds_since_epoch: u64,
    modification_seconds_since_epoch: u64,
    stat_change_seconds_since_epoch: u64,
}

const _: () = {
    assert!(core::mem::size_of::<InodeInfo>() <= 512);
};

impl InodeInfo {
    #[allow(clippy::wrong_self_convention)]
    fn into_vfs(&self, index: InodeIndex, rfs: &Rfs2) -> VfsInode {
        VfsInode {
            index: index as VfsInodeIndex,
            device: rfs.partition.partition.device,
            type_mode: self.type_flags.clone(),
            link_cnt: self.link_count,
            uid: self.owner_uid,
            gid: self.owner_gid,
            size: self.size,
            access_time: 0,
            modification_time: self.modification_seconds_since_epoch,
            stat_change_time: self.stat_change_seconds_since_epoch,
            internal_synchronization: false, //possibly true but... meh
            requires_aligned_position: true,
            extra_data: Box::new(crate::vfs::EmptyExtraInodeData),
        }
    }

    fn from_vfs(existing_info: InodeInfo, inode: &VfsInode) -> Self {
        //only allow changing some fields like owner uid/gid, times and flags
        Self {
            size: existing_info.size,
            levels: existing_info.levels,
            type_flags: inode.type_mode.clone(),
            owner_uid: inode.uid,
            owner_gid: inode.gid,
            link_count: existing_info.link_count,
            creation_seconds_since_epoch: existing_info.creation_seconds_since_epoch,
            modification_seconds_since_epoch: inode.modification_time,
            stat_change_seconds_since_epoch: inode.stat_change_time,
        }
    }

    fn empty() -> Self {
        Self {
            size: 0,
            levels: 0,
            type_flags: InodeTypeAndPerms::new_file(0),
            owner_uid: 0,
            owner_gid: 0,
            link_count: 0,
            creation_seconds_since_epoch: 0,
            modification_seconds_since_epoch: 0,
            stat_change_seconds_since_epoch: 0,
        }
    }
}

const _: () = {
    assert!(core::mem::size_of::<InodeInfo>() <= 512);
};

impl Rfs2 {
    async fn get_file_root_block(&self, inode_index: InodeIndex) -> Result<BlockPtr, KernelError> {
        let (lock, _) = self.inode_lock.lock_continue_on_error().await;
        let (block_index_res, err) = BTreeNode::find_inode_root(inode_index, self).await;
        if let Some(e) = err {
            return Err(e);
        }
        let Some(block_index) = block_index_res else {
            println!("inode {} not found in tree", inode_index);
            return kerror!(InodeNotPresent);
        };
        drop(lock);
        Ok(block_index)
    }

    async fn get_file_info(&self, file_root: BlockPtr) -> (InodeInfo, Option<KernelError>) {
        let working_buffer = WorkingBlock::new();
        let res = self
            .partition
            .read(file_root as usize * BLOCK_SIZE_SECTORS, 1, &[working_buffer.phys.0])
            .await;
        let inode_info = working_buffer.get_as::<InodeInfo>().clone();
        (inode_info, res.err())
    }

    async fn set_file_info(&self, file_root: BlockPtr, info: InodeInfo) -> Result<(), KernelError> {
        let mut working_buffer = WorkingBlock::new();
        let inode_info = working_buffer.get_as_mut::<InodeInfo>();
        *inode_info = info;
        self.partition
            .write(file_root as usize * BLOCK_SIZE_SECTORS, 1, &[working_buffer.phys.0])
            .await
    }
}

#[async_trait::async_trait]
impl FileSystem for Rfs2 {
    fn device_id(&self) -> DeviceId {
        self.partition.partition.device
    }
    fn partition_id(&self) -> uuid::Uuid {
        self.partition.partition.part_id
    }

    async fn unmount(&self) -> Result<(), KernelError> {
        //nothing to do rn
        Ok(())
    }
    ///Offset must be page aligned
    async fn read(
        &self,
        inode: VfsInodeIndex,
        _f_handle_extra_data: &dyn FileHandleExtraData,
        _inode_extra_data: &dyn InodeExtraData,
        offset_bytes: u64,
        size_bytes: u64,
        buffer: &[PhysAddr],
        _blocking: bool,
    ) -> Result<(u64, FileReadResult), KernelError> {
        if !offset_bytes.is_multiple_of(4096) {
            panic!("non-page-aligned offset not yet supported");
        }
        for phys in buffer {
            if phys.0 % 4096 != 0 {
                return kerror!(InvalidArgument);
            }
        }

        let lock = self.get_file_lock(inode as InodeIndex);
        let locked = lock.lock().await?;

        let file_root_res = self.get_file_root_block(inode as InodeIndex).await;
        let file_root = match file_root_res {
            Ok(root) => root,
            Err(e) => {
                return Err(e);
            }
        };

        let offset_blocks = offset_bytes / 4096;
        let res = self.read_locked(file_root, offset_blocks, size_bytes, buffer).await?;
        drop(locked);
        Ok((res, FileReadResult::Invalid))
    }

    async fn read_dir(
        &self,
        inode: VfsInodeIndex,
        _inode_extra_data: &dyn InodeExtraData,
    ) -> Result<Box<[VfsDirEntry]>, KernelError> {
        let lock = self.get_file_lock(inode as InodeIndex);
        let locked = lock.lock().await?;

        let file_root_res = self.get_file_root_block(inode as InodeIndex).await;
        let file_root = match file_root_res {
            Ok(root) => root,
            Err(e) => {
                return Err(e);
            }
        };

        let (file_info, res) = self.get_file_info(file_root).await;
        if let Some(e) = res {
            return Err(e);
        }
        let size_pages = file_info.size.div_ceil(4096);

        let buf = physical_allocator::allocate_contiguous(size_pages as u32);
        let buf_vec = buf.get_range().get_addresses().collect::<Vec<_>>();
        let res = self.read_locked(file_root, 0, file_info.size, &buf_vec).await?;

        drop(locked);

        let buf_virt = VirtAddr::from(buf.0.start);
        let num_dir_entries = res as usize / core::mem::size_of::<DirEntry>();
        let direntry_slice = unsafe { core::slice::from_raw_parts(buf_virt.0 as *const DirEntry, num_dir_entries) };

        let vfs_direntries: Vec<VfsDirEntry> = direntry_slice.iter().map(|dent| dent.into()).collect();

        Ok(vfs_direntries.into_boxed_slice())
    }

    ///Offset must be page aligned. Returns the new inode
    async fn write(
        &self,
        inode: VfsInodeIndex,
        _f_handle_extra_data: &dyn FileHandleExtraData,
        _inode_extra_data: &dyn InodeExtraData,
        offset_bytes: u64,
        size: u64,
        buffer: &[PhysAddr],
    ) -> ((VfsInode, u64), Option<KernelError>) {
        let mut error = None;
        if !offset_bytes.is_multiple_of(4096) {
            panic!("non-page-aligned offset not yet supported");
        }
        for phys in buffer {
            if phys.0 % 4096 != 0 {
                return ((VfsInode::empty(), 0), Some(kerror_unwrapped!(InvalidArgument)));
            }
        }

        let lock = self.get_file_lock(inode as InodeIndex);
        let (locked, err) = lock.lock_continue_on_error().await;
        handle_error!(oo, err, error, (VfsInode::empty(), 0));

        let file_root_res = self.get_file_root_block(inode as InodeIndex).await;
        let file_root = match file_root_res {
            Ok(root) => root,
            Err(e) => {
                return ((VfsInode::empty(), 0), Some(e));
            }
        };

        let offset_blocks = offset_bytes / 4096;
        let (written, err) = self.write_locked(file_root, offset_blocks, size, buffer).await;
        handle_error!(err, error, (VfsInode::empty(), 0));
        drop(locked);

        let (file_info, err) = self.get_file_info(file_root).await;
        handle_error!(err, error, (VfsInode::empty(), 0));
        ((file_info.into_vfs(inode as InodeIndex, self), written), error)
    }

    async fn stat(&self, inode: VfsInodeIndex, _parent: VfsInodeIndex) -> Result<VfsInode, KernelError> {
        let file_root_res = self.get_file_root_block(inode as InodeIndex).await;
        let file_root = match file_root_res {
            Ok(root) => root,
            Err(e) => {
                return Err(e);
            }
        };
        let (inode_info, res) = self.get_file_info(file_root).await;
        if let Some(e) = res {
            return Err(e);
        }
        Ok(inode_info.into_vfs(inode as InodeIndex, self))
    }

    async fn set_stat(
        &self,
        inode_index: VfsInodeIndex,
        inode_data: VfsInode,
        _inode_extra_data: &dyn InodeExtraData,
    ) -> Result<(), KernelError> {
        let lock = self.get_file_lock(inode_index as InodeIndex);
        let (locked, _err) = lock.lock_continue_on_error().await;

        let file_root = self.get_file_root_block(inode_index as InodeIndex).await?;
        let (existing_info, res) = self.get_file_info(file_root).await;
        if let Some(e) = res {
            return Err(e);
        }
        let mut new_info = InodeInfo::from_vfs(existing_info, &inode_data);

        let since_epoch = std::time::Instant::now().duration_since(std::time::UNIX_EPOCH).as_secs();
        new_info.stat_change_seconds_since_epoch = since_epoch;

        let res = self.set_file_info(file_root, new_info).await;
        drop(locked);
        res
    }

    ///returns the new parent inode in the first field and the new inode in the second
    async fn create(
        &self,
        name: &str,
        parent_dir: VfsInodeIndex,
        parent_inode_extra_data: &dyn InodeExtraData,
        type_mode: InodeTypeAndPerms,
        uid: u16,
        gid: u16,
    ) -> ((VfsInode, VfsInode), Option<KernelError>) {
        let mut error = None;

        let (new_block, err) = self.allocate_block().await;
        if let Some(e) = err {
            //safe to exit here
            return ((VfsInode::empty(), VfsInode::empty()), Some(e));
        }
        let (new_inode, err) = self.allocate_inode().await;
        if let Some(mut e) = err {
            //safe to exit here
            if let Err(e_) = self.release_block(new_block).await {
                e = e_;
            }
            return ((VfsInode::empty(), VfsInode::empty()), Some(e));
        }

        //commit point - complete operation (allocations)

        let (inode_lock, err) = self.inode_lock.lock_continue_on_error().await;
        handle_error!(err, error, (VfsInode::empty(), VfsInode::empty()));
        let (_, err) = BTreeNode::insert_inode_root(new_inode, new_block, self).await;
        handle_error!(err, error, (VfsInode::empty(), VfsInode::empty()));
        drop(inode_lock);

        let since_epoch = std::time::Instant::now().duration_since(std::time::UNIX_EPOCH).as_secs();
        let new_inode_info = InodeInfo {
            size: 0,
            levels: 0,
            type_flags: type_mode,
            owner_uid: uid,
            owner_gid: gid,
            link_count: 0,
            creation_seconds_since_epoch: since_epoch,
            modification_seconds_since_epoch: since_epoch,
            stat_change_seconds_since_epoch: since_epoch,
        };

        let err = self.set_file_info(new_block, new_inode_info.clone()).await;
        handle_error!(ro, err, error, (VfsInode::empty(), VfsInode::empty()));

        println!("created new file, linking");
        let (res, err) = self
            .link(new_inode as VfsInodeIndex, parent_dir, parent_inode_extra_data, name)
            .await;
        handle_error!(err, error, (VfsInode::empty(), VfsInode::empty()));
        (res, error)
    }

    async fn unlink(
        &self,
        parent_inode: VfsInodeIndex,
        _parent_inode_extra_data: &dyn InodeExtraData,
        name: &str,
    ) -> ((VfsInode, VfsInode), Option<KernelError>) {
        if name.len() > 256 {
            return (
                (VfsInode::empty(), VfsInode::empty()),
                Some(kerror_unwrapped!(InvalidArgument)),
            );
        }
        if name.is_empty() {
            return (
                (VfsInode::empty(), VfsInode::empty()),
                Some(kerror_unwrapped!(InvalidArgument)),
            );
        }

        let parent_lock = self.get_file_lock(parent_inode as InodeIndex);
        let parent_locked = parent_lock.lock().await;
        if let Err(e) = parent_locked {
            return ((VfsInode::empty(), VfsInode::empty()), Some(e));
        }

        // let (binding, entries) = self.read_direntries(parent_inode).await;
        let read_direntries_res = self.read_direntries(parent_inode).await;
        let (binding, entries) = match read_direntries_res {
            Ok((b, e)) => (b, e),
            Err(e) => {
                return ((VfsInode::empty(), VfsInode::empty()), Some(e));
            }
        };

        let Some(pos) = entries.iter_mut().position(|ent| ent.is_name(name)) else {
            drop(parent_locked);
            return (
                (VfsInode::empty(), VfsInode::empty()),
                Some(kerror_unwrapped!(InvalidArgument)),
            );
        };

        let child_inode = entries[pos].inode;

        let child_lock = self.get_file_lock(child_inode);
        let child_locked = child_lock.lock().await;
        if let Err(e) = child_locked {
            return ((VfsInode::empty(), VfsInode::empty()), Some(e));
        }

        let parent_root_res = self.get_file_root_block(parent_inode as InodeIndex).await;
        let parent_root = match parent_root_res {
            Ok(root) => root,
            Err(e) => {
                return ((VfsInode::empty(), VfsInode::empty()), Some(e));
            }
        };
        let child_root_res = self.get_file_root_block(child_inode).await;
        let child_root = match child_root_res {
            Ok(root) => root,
            Err(e) => {
                return ((VfsInode::empty(), VfsInode::empty()), Some(e));
            }
        };

        entries[pos] = entries[entries.len() - 2].clone();
        entries[entries.len() - 2] = entries[entries.len() - 1].clone();

        //commit point - complete operation
        let mut error = None;

        let err = self.write_direntries(parent_inode, binding.0, entries.len() - 2).await;
        handle_error!(ro, err, error, (VfsInode::empty(), VfsInode::empty()));

        let (parent_info, err) = self.get_file_info(parent_root).await;
        handle_error!(err, error, (VfsInode::empty(), VfsInode::empty()));
        let parent_vfs_inode = parent_info.into_vfs(parent_inode as InodeIndex, self);

        let (mut child_info, err) = self.get_file_info(child_root).await;
        handle_error!(err, error, (VfsInode::empty(), VfsInode::empty()));
        child_info.link_count -= 1;

        let child_vfs_inode = child_info.into_vfs(child_inode, self);

        drop(child_locked);
        drop(parent_locked);

        ((parent_vfs_inode, child_vfs_inode), error)
    }

    async fn remove_inode(&self, inode: VfsInodeIndex) -> Result<(), KernelError> {
        let lock = self.get_file_lock(inode as InodeIndex);
        let locked = lock.lock().await?;

        let inode_root = self.get_file_root_block(inode as InodeIndex).await?;
        let (inode_info, err) = self.get_file_info(inode_root).await;
        if let Some(e) = err {
            return Err(e);
        }

        if inode_info.link_count > 0 {
            return kerror!(InvalidArgument);
        }

        //commit point - complete operation
        let mut error = None;
        let res = self.truncate_locked(inode_root, 0).await;
        if let Err(e) = res {
            let cont = e.code.fs_continue();
            if !cont {
                return Err(e);
            }
            error = Some(e);
        }

        let (inode_lock, err) = self.inode_lock.lock_continue_on_error().await;
        handle_error!(or, err, error);

        let (_, err) = BTreeNode::remove_key_root(inode as InodeIndex, self).await;
        handle_error!(or, err, error);
        let res = self.release_inode(inode as InodeIndex).await;
        handle_error!(rr, res, error);
        drop(inode_lock);

        let res = self.release_block(inode_root).await;
        handle_error!(rr, res, error);
        drop(locked);

        if let Some(e) = error {
            return Err(e);
        }
        Ok(())
    }

    ///returns the new parent inode
    async fn link(
        &self,
        child_inode: VfsInodeIndex,
        parent_inode: VfsInodeIndex,
        _parent_inode_extra_data: &dyn InodeExtraData,
        name: &str,
    ) -> ((VfsInode, VfsInode), Option<KernelError>) {
        if name.len() > 256 {
            return (
                (VfsInode::empty(), VfsInode::empty()),
                Some(kerror_unwrapped!(InvalidArgument)),
            );
        }
        if name.is_empty() {
            return (
                (VfsInode::empty(), VfsInode::empty()),
                Some(kerror_unwrapped!(InvalidArgument)),
            );
        }

        let lock = self.get_file_lock(parent_inode as InodeIndex);
        let locked = lock.lock().await;
        if let Err(e) = locked {
            return ((VfsInode::empty(), VfsInode::empty()), Some(e));
        }
        let child_lock = self.get_file_lock(child_inode as InodeIndex);
        let child_locked = child_lock.lock().await;
        if let Err(e) = child_locked {
            return ((VfsInode::empty(), VfsInode::empty()), Some(e));
        }

        //check if child inode exists
        let inode_lock = self.inode_lock.lock().await;
        if let Err(e) = inode_lock {
            return ((VfsInode::empty(), VfsInode::empty()), Some(e));
        }
        let (child_root_res, err) = BTreeNode::find_inode_root(child_inode as InodeIndex, self).await;
        if let Some(e) = err {
            return ((VfsInode::empty(), VfsInode::empty()), Some(e));
        }
        drop(inode_lock);
        if child_root_res.is_none() {
            return (
                (VfsInode::empty(), VfsInode::empty()),
                Some(kerror_unwrapped!(InodeNotPresent)),
            );
        }

        let parent_root_res = self.get_file_root_block(parent_inode as InodeIndex).await;
        let parent_root = match parent_root_res {
            Ok(root) => root,
            Err(e) => {
                return ((VfsInode::empty(), VfsInode::empty()), Some(e));
            }
        };
        let child_root_res = self.get_file_root_block(child_inode as InodeIndex).await;
        let child_root = match child_root_res {
            Ok(root) => root,
            Err(e) => {
                return ((VfsInode::empty(), VfsInode::empty()), Some(e));
            }
        };

        let read_direntries_res = self.read_direntries(parent_inode).await;
        let (binding, entries) = match read_direntries_res {
            Ok((b, e)) => (b, e),
            Err(e) => {
                return ((VfsInode::empty(), VfsInode::empty()), Some(e));
            }
        };

        for entry in entries.iter() {
            if entry.inode == 0 {
                continue;
            }

            if entry.is_name(name) {
                drop(locked);
                return (
                    (VfsInode::empty(), VfsInode::empty()),
                    Some(kerror_unwrapped!(InvalidArgument)),
                );
            }
        }

        let last = entries.last_mut().expect("exists");

        last.inode = child_inode as InodeIndex;
        last.set_name(name);

        //commit point - complete operation
        let mut error = None;

        let res = self.write_direntries(parent_root, binding.0, entries.len()).await;
        if let Err(e) = res {
            let e = Some(e);
            handle_error!(e, error, (VfsInode::empty(), VfsInode::empty()));
        }

        let (mut child_info, err) = self.get_file_info(child_root).await;
        handle_error!(err, error, (VfsInode::empty(), VfsInode::empty()));
        child_info.link_count += 1;
        let new_child_inode = child_info.into_vfs(child_inode as InodeIndex, self);
        let res = self.set_file_info(child_root, child_info).await;
        if let Err(e) = res {
            let e = Some(e);
            handle_error!(e, error, (VfsInode::empty(), VfsInode::empty()));
        }

        let (parent_info, err) = self.get_file_info(parent_root).await;
        handle_error!(err, error, (VfsInode::empty(), VfsInode::empty()));
        let new_parent_inode = parent_info.into_vfs(parent_inode as InodeIndex, self);

        drop(locked);
        drop(child_locked);

        ((new_parent_inode, new_child_inode), error)
    }

    async fn truncate(
        &self,
        inode: VfsInodeIndex,
        _f_handle_extra_data: &dyn FileHandleExtraData,
        _inode_extra_data: &dyn InodeExtraData,
        size: u64,
    ) -> Result<(), KernelError> {
        let lock = self.get_file_lock(inode as InodeIndex);
        let locked = lock.lock().await?;

        let file_root = self.get_file_root_block(inode as InodeIndex).await?;
        self.truncate_locked(file_root, size as usize).await?;
        drop(locked);

        Ok(())
    }

    async fn rename(
        &self,
        inode: VfsInodeIndex,
        parent_inode: VfsInodeIndex,
        _parent_f_handle_extra_data: &dyn FileHandleExtraData,
        _parent_inode_extra_data: &dyn InodeExtraData,
        name: &str,
    ) -> Result<(), KernelError> {
        if name.len() > 256 {
            return kerror!(InvalidArgument);
        }
        if name.is_empty() {
            return kerror!(InvalidArgument);
        }

        let lock = self.get_file_lock(parent_inode as InodeIndex);
        let locked = lock.lock().await?;

        let read_direntries_res = self.read_direntries(parent_inode).await;
        let (binding, entries) = match read_direntries_res {
            Ok((b, e)) => (b, e),
            Err(e) => {
                return Err(e);
            }
        };
        let Some(entry) = entries.iter_mut().find(|ent| ent.inode == inode as InodeIndex) else {
            drop(locked);
            return kerror!(InodeNotPresent);
        };
        entry.set_name(name);

        self.write_direntries(parent_inode, binding.0, entries.len() - 1).await
    }
}
