use crate::memory::addresses::*;
use std::{boxed::Box, error::KernelError, vec::Vec};

use crate::{
    drivers::filesystem::rfs2::{BlockPtr, InodeIndex, Rfs2, operations::DirEntry},
    memory::physical_allocator,
};

impl Rfs2 {
    //contains an additional allocation for linking
    #[heap_future::heap_future]
    pub(super) async fn read_direntries(
        &self,
        dir_root: BlockPtr,
    ) -> Result<(OwnedPhysRange, &'static mut [DirEntry]), KernelError> {
        let (dir_info, err) = self.get_file_info(dir_root).await;
        if let Some(e) = err {
            return Err(e);
        }
        let size_pages = (dir_info.size + core::mem::size_of::<DirEntry>() as u64).div_ceil(4096);

        let buf = physical_allocator::allocate_contiguous(size_pages as u32);
        let buf_virt = VirtRange::from(&buf);
        self.read_locked(dir_root, 0, dir_info.size, &buf.0.get_addresses().collect::<Vec<_>>())
            .await?;
        let entries = dir_info.size as usize / core::mem::size_of::<DirEntry>();
        let entry_slice = unsafe { core::slice::from_raw_parts_mut(buf_virt.start.0 as *mut DirEntry, entries + 1) };
        let last = entry_slice.last_mut().expect("must have at least 1 entry");
        last.inode = 0;
        last.name = [0; 256 - core::mem::size_of::<InodeIndex>() - 1];
        Ok((buf, entry_slice))
    }

    #[heap_future::heap_future]
    pub(super) async fn write_direntries(
        &self,
        dir_root: BlockPtr,
        buffer: PhysRange,
        num_entries: usize,
    ) -> Result<(), KernelError> {
        let mut error = None;
        let resw = self
            .write_locked(
                dir_root,
                0,
                num_entries as u64 * core::mem::size_of::<DirEntry>() as u64,
                &buffer.get_addresses().collect::<Vec<_>>(),
            )
            .await;
        if let Some(e) = resw.1 {
            if !e.code.fs_continue() {
                return Err(e);
            }
            error = Some(e);
        }
        let rest = self
            .truncate_locked(dir_root, num_entries * core::mem::size_of::<DirEntry>())
            .await;
        if let Err(e) = rest {
            if !e.code.fs_continue() {
                return Err(e);
            }
            error = Some(e);
        }
        if let Some(e) = error {
            return Err(e);
        }
        Ok(())
    }
}
