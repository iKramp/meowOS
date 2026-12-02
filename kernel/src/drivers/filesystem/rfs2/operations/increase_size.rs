use std::boxed::Box;
use std::error::KernelError;

use crate::memory::addresses::*;

use crate::{
    drivers::filesystem::rfs2::{
        BLOCK_SIZE_SECTORS, BlockPtr, Rfs2, WorkingBlock,
        operations::{PTRS_IN_ROOT, PTRS_PER_BLOCK},
    },
    memory::physical_allocator,
};

impl Rfs2 {
    //potentially after a commit point of some other function, always complete operation
    #[heap_future::heap_future]
    pub(super) async fn increase_file_size(&self, file_root: BlockPtr, new_size: usize) -> ((), Option<KernelError>) {
        let mut error = None;
        let (mut file_info, err) = self.get_file_info(file_root).await;
        handle_error!(err, error, ());

        if new_size < (BLOCK_SIZE_SECTORS - 1) * 512 {
            file_info.size = new_size as u64;
            let err = self.set_file_info(file_root, file_info).await;
            return ((), err.err()); //small file, no increase
        }

        let current_size = file_info.size;
        let current_blocks = (current_size as usize).div_ceil(BLOCK_SIZE_SECTORS * 512);
        let current_levels = file_info.levels;

        let needed_blocks = new_size.div_ceil(BLOCK_SIZE_SECTORS * 512);

        if needed_blocks <= current_blocks {
            return ((), None);
        }

        let needed_levels = {
            let mut needed_blocks = needed_blocks;
            let mut needed_levles = 1;
            while needed_blocks > PTRS_IN_ROOT {
                needed_levles += 1;
                needed_blocks = needed_blocks.div_ceil(PTRS_PER_BLOCK);
            }
            needed_levles
        };

        self.increase_file_depth(file_root, needed_levels as i8 - current_levels as i8)
            .await;
        let current_levels = current_levels.max(needed_levels);

        let mut working_block = WorkingBlock::new();
        let res = self
            .partition
            .read(
                file_root as usize * BLOCK_SIZE_SECTORS + 1,
                BLOCK_SIZE_SECTORS - 1,
                &[working_block.phys.0],
            )
            .await;
        if let Err(e) = res {
            let e = Some(e);
            handle_error!(e, error, ());
        }
        let pointers = working_block.get_as_mut::<[BlockPtr; PTRS_PER_BLOCK]>();
        let last_ptr = (pointers.iter().find(|ptr| **ptr == 0).cloned().unwrap_or(512) as usize).saturating_sub(1);
        let mut left_to_allocate = needed_blocks - current_blocks;
        for i in last_ptr..PTRS_IN_ROOT {
            let mut is_new_block = false;
            if pointers[i] == 0 {
                let (new_block, err) = self.allocate_block().await;
                handle_error!(err, error, ());
                pointers[i] = new_block;
                is_new_block = true;
            }

            let (allocated_res, err) = self
                .increase_file_size_recursively(pointers[i], current_levels - 1, left_to_allocate, is_new_block)
                .await;
            handle_error!(err, error, ());
            left_to_allocate = left_to_allocate.saturating_sub(allocated_res);

            if left_to_allocate == 0 {
                break;
            }
        }

        let res = self
            .partition
            .write(
                file_root as usize * BLOCK_SIZE_SECTORS + 1,
                BLOCK_SIZE_SECTORS - 1,
                &[working_block.phys.0],
            )
            .await;
        if let Err(e) = res {
            error = Some(e);
        }

        file_info.size = new_size as u64;
        file_info.levels = current_levels;
        let res = self.set_file_info(file_root, file_info).await;
        handle_error!(ro, res, error, ());

        ((), error)
    }

    #[heap_future::heap_future]
    async fn increase_file_size_recursively(
        &self,
        working_block_ptr: BlockPtr,
        current_level: u8,
        left_blocks_to_allocate: usize,
        new_block: bool,
    ) -> (usize, Option<KernelError>) {
        let mut error = None;
        if current_level == 0 {
            if !new_block {
                return (0, None);
            }
            let frame = physical_allocator::allocate();
            unsafe { memset_at_addr(&frame, 0, 4096) };
            if let Err(e) = self
                .partition
                .write(
                    working_block_ptr as usize * BLOCK_SIZE_SECTORS,
                    BLOCK_SIZE_SECTORS,
                    &[frame.0],
                )
                .await
            {
                error = Some(e);
            }
            return (1, error); //final block, does not contain pointers
        }

        let mut working_block = WorkingBlock::new();

        if !new_block {
            let res = self
                .partition
                .read(
                    working_block_ptr as usize * BLOCK_SIZE_SECTORS,
                    BLOCK_SIZE_SECTORS,
                    &[working_block.phys.0],
                )
                .await;
            handle_error!(ro, res, error, 0);
        } else {
            unsafe { memset_at_addr(&working_block.phys, 0, 4096) };
        }

        let pointers = working_block.get_as_mut::<[BlockPtr; PTRS_PER_BLOCK]>();
        let last_ptr = (pointers.iter().find(|ptr| **ptr == 0).cloned().unwrap_or(512) as usize).saturating_sub(1);
        let mut left_to_allocate = left_blocks_to_allocate;
        let mut allocated = 0;

        for i in last_ptr..PTRS_PER_BLOCK {
            let mut is_new_block = false;
            if pointers[i] == 0 {
                let (new_block, err) = self.allocate_block().await;
                handle_error!(err, error, allocated);
                pointers[i] = new_block;
                is_new_block = true;
            }
            let (allocated_here, err) = self
                .increase_file_size_recursively(pointers[i], current_level - 1, left_to_allocate, is_new_block)
                .await;
            handle_error!(err, error, allocated);
            left_to_allocate = left_to_allocate.saturating_sub(allocated_here);
            allocated += allocated_here;
            if left_to_allocate == 0 {
                break;
            }
        }

        (allocated, error)
    }

    #[heap_future::heap_future]
    async fn increase_file_depth(&self, file_root: BlockPtr, increase_by: i8) -> ((), Option<KernelError>) {
        let mut error = None;
        if increase_by <= 0 {
            return ((), error);
        }

        let mut working_block = WorkingBlock::new();
        *working_block.get_as_mut::<[u8; 4096]>() = [0_u8; 4096];

        let err = self
            .partition
            .read(
                file_root as usize * BLOCK_SIZE_SECTORS + 1,
                BLOCK_SIZE_SECTORS - 1,
                &[working_block.phys.0],
            )
            .await;
        handle_error!(ro, err, error, ());

        for _ in 0..increase_by {
            let (new_block, err) = self.allocate_block().await;
            handle_error!(err, error, ());
            if let Err(e) = self
                .partition
                .write(
                    new_block as usize * BLOCK_SIZE_SECTORS,
                    BLOCK_SIZE_SECTORS,
                    &[working_block.phys.0],
                )
                .await
            {
                let e = Some(e);
                handle_error!(e, error, ());
            }

            *working_block.get_as_mut::<[u8; 4096]>() = [0_u8; 4096];
            *working_block.get_as_mut::<BlockPtr>() = new_block;
        }

        if let Err(e) = self
            .partition
            .write(
                file_root as usize * BLOCK_SIZE_SECTORS,
                BLOCK_SIZE_SECTORS,
                &[working_block.phys.0],
            )
            .await
        {
            let e = Some(e);
            handle_error!(e, error, ());
        }

        ((), error)
    }
}
