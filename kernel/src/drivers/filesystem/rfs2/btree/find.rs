use std::{boxed::Box, error::KernelError};

use crate::drivers::filesystem::rfs2::{
    BlockPtr, InodeIndex, Rfs2,
    btree::{BTREE_KEY_CNT, BTreeNode},
};

impl BTreeNode {
    pub async fn find_inode_root(inode_index: InodeIndex, rfs: &Rfs2) -> (Option<BlockPtr>, Option<KernelError>) {
        let mut error = None;
        let superblock = rfs.get_superblock().await;
        if superblock.inode_tree_root_ptr == 0 {
            panic!("Inode tree root pointer is 0");
        }
        let (root_block, res) = rfs.get_disk_block(superblock.inode_tree_root_ptr).await;
        handle_error!(res, error, None);
        let root_node = root_block.get_as::<BTreeNode>();
        let (res, err) = root_node.find_inode(inode_index, rfs).await;
        handle_error!(err, error, None);
        (res, error)
    }

    async fn find_inode(&self, inode_index: InodeIndex, rfs: &Rfs2) -> (Option<BlockPtr>, Option<KernelError>) {
        let mut error = None;
        for i in 0..BTREE_KEY_CNT {
            if self.key_indexes[i] == 0 {
                return (None, None);
            }
            if self.key_indexes[i] > inode_index {
                let child_ptr = self.children[i];
                if child_ptr == 0 {
                    return (None, None);
                }
                let (child_block, err) = rfs.get_disk_block(child_ptr).await;
                handle_error!(err, error, None);
                let child_node = child_block.get_as::<BTreeNode>();
                let (res, err) = Box::pin(child_node.find_inode(inode_index, rfs)).await;
                handle_error!(err, error, None);
                return (res, error);
            }
            if self.key_indexes[i] == inode_index {
                return (Some(self.key_ptrs[i]), error);
            }
        }
        if self.children[BTREE_KEY_CNT] != 0 {
            return (Some(self.children[BTREE_KEY_CNT]), error);
        }
        (None, error)
    }
}
