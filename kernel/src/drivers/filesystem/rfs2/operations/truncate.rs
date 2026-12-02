use std::{boxed::Box, error::KernelError};

use crate::drivers::filesystem::rfs2::{
    BLOCK_SIZE_SECTORS, BlockPtr, Rfs2, WorkingBlock,
    operations::{PTRS_IN_ROOT, PTRS_PER_BLOCK},
};

impl Rfs2 {
    #[heap_future::heap_future]
    pub(super) async fn truncate_locked(&self, file_root: u64, new_size_bytes: usize) -> Result<(), KernelError> {
        let mut error = None;

        let (mut file_info, err) = self.get_file_info(file_root).await;
        handle_error!(or, err, error);
        let current_size = file_info.size as usize;
        let current_blocks = current_size.div_ceil(BLOCK_SIZE_SECTORS * 512);
        let current_levels = file_info.levels;

        let needed_blocks = new_size_bytes.div_ceil(BLOCK_SIZE_SECTORS * 512);

        if needed_blocks >= current_blocks {
            return Ok(()); //no truncation needed
        }

        let needed_levels = if new_size_bytes <= (BLOCK_SIZE_SECTORS - 1) * 512 {
            0
        } else {
            let mut needed_blocks = needed_blocks;
            let mut needed_levles = 1;
            while needed_blocks > PTRS_IN_ROOT {
                needed_levles += 1;
                needed_blocks = needed_blocks.div_ceil(PTRS_PER_BLOCK);
            }
            needed_levles
        };

        let err = self
            .decrease_file_depth(file_root, current_levels as i8 - needed_levels as i8)
            .await;
        handle_error!(rr, err, error);
        let current_levels = current_levels.min(needed_levels);

        if current_levels == 0 {
            file_info.levels = 0;
            file_info.size = new_size_bytes as u64;
            let err = self.set_file_info(file_root, file_info).await;
            handle_error!(rr, err, error);
            return error.map_or(Ok(()), Err);
        }

        let mut working_block = WorkingBlock::new();
        let err = self
            .partition
            .read(
                file_root as usize * BLOCK_SIZE_SECTORS + 1,
                BLOCK_SIZE_SECTORS - 1,
                &[working_block.phys.0],
            )
            .await;
        handle_error!(rr, err, error);

        let pointers = working_block.get_as_mut::<[BlockPtr; PTRS_PER_BLOCK]>();
        let ptr_blocks = PTRS_PER_BLOCK.pow(current_levels as u32 - 1);
        let mut file_scanned_blocks = 0;
        for i in 0..PTRS_PER_BLOCK {
            if pointers[i] == 0 {
                break;
            }
            if file_scanned_blocks + ptr_blocks < needed_blocks {
                file_scanned_blocks += ptr_blocks;
                continue;
            }

            let err = self
                .decrease_file_size_recursively(pointers[i], current_levels - 1, needed_blocks - file_scanned_blocks)
                .await;
            handle_error!(rr, err, error);
            file_scanned_blocks += ptr_blocks;
            if file_scanned_blocks >= needed_blocks {
                for j in i..PTRS_PER_BLOCK {
                    if pointers[j] == 0 {
                        break;
                    }
                    let err = self.release_block(pointers[j]).await;
                    handle_error!(rr, err, error);
                    pointers[j] = 0;
                }
                break;
            }
        }

        let err = self
            .partition
            .write(
                file_root as usize * BLOCK_SIZE_SECTORS + 1,
                BLOCK_SIZE_SECTORS - 1,
                &[working_block.phys.0],
            )
            .await;
        handle_error!(rr, err, error);

        file_info.size = new_size_bytes as u64;
        file_info.levels = current_levels;
        let err = self.set_file_info(file_root, file_info).await;
        handle_error!(rr, err, error);

        error.map_or(Ok(()), Err)
    }

    #[heap_future::heap_future]
    async fn decrease_file_size_recursively(
        &self,
        block_ptr: BlockPtr,
        current_level: u8,
        left_to_keep: usize,
    ) -> Result<(), KernelError> {
        let mut error = None;
        if current_level == 0 {
            return Ok(()); //final block, does not contain pointers
        }

        let mut working_block = WorkingBlock::new();
        let err = self
            .partition
            .read(
                block_ptr as usize * BLOCK_SIZE_SECTORS,
                BLOCK_SIZE_SECTORS,
                &[working_block.phys.0],
            )
            .await;
        handle_error!(rr, err, error);

        let pointers = working_block.get_as_mut::<[BlockPtr; PTRS_PER_BLOCK]>();
        let ptr_blocks = PTRS_PER_BLOCK.pow(current_level as u32 - 1);
        let mut scanned_blocks = 0;
        for i in 0..PTRS_PER_BLOCK {
            if pointers[i] == 0 {
                break;
            }
            if scanned_blocks + ptr_blocks < left_to_keep {
                scanned_blocks += ptr_blocks;
                continue;
            }

            let err = self
                .decrease_file_size_recursively(pointers[i], current_level - 1, left_to_keep - scanned_blocks)
                .await;
            handle_error!(rr, err, error);
            scanned_blocks += ptr_blocks;
            if scanned_blocks >= left_to_keep {
                for j in i..PTRS_PER_BLOCK {
                    if pointers[j] == 0 {
                        break;
                    }
                    let err = self.release_block(pointers[j]).await;
                    handle_error!(rr, err, error);
                    pointers[j] = 0;
                }
                break;
            }
        }

        let err = self
            .partition
            .write(
                block_ptr as usize * BLOCK_SIZE_SECTORS,
                BLOCK_SIZE_SECTORS,
                &[working_block.phys.0],
            )
            .await;
        handle_error!(rr, err, error);

        error.map_or(Ok(()), Err)
    }

    #[heap_future::heap_future]
    async fn decrease_file_depth(&self, file_root: u64, decrease_by: i8) -> Result<(), KernelError> {
        let mut error = None;
        if decrease_by <= 0 {
            return Ok(());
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
        handle_error!(rr, err, error);

        for _ in 0..decrease_by {
            let first_ptr = *working_block.get_as_mut::<BlockPtr>();
            let err = self
                .partition
                .read(
                    first_ptr as usize * BLOCK_SIZE_SECTORS,
                    BLOCK_SIZE_SECTORS,
                    &[working_block.phys.0],
                )
                .await;
            handle_error!(rr, err, error);
            let err = self.release_block(first_ptr).await;
            handle_error!(rr, err, error);
        }

        let err = self
            .partition
            .write(
                file_root as usize * BLOCK_SIZE_SECTORS + 1,
                BLOCK_SIZE_SECTORS - 1,
                &[working_block.phys.0],
            )
            .await;
        handle_error!(rr, err, error);

        error.map_or(Ok(()), Err)
    }
}
