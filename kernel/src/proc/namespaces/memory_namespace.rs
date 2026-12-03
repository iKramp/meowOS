use bitfield::bitfield;
use std::{
    boxed::Box,
    error::KernelError,
    kerror, kerror_unwrapped, lock_w_info, println,
    sync::{arc::Arc, no_int_spinlock::NoIntSpinlock},
    vec::Vec,
};

use crate::{
    arch::{
        self,
        memory::{PAGING_LEVELS, flush_tlb},
        x86_64::memory::page_table_entry::PageTableEntry,
    },
    memory::{self, VirtualMemoryRange, VirtualMemoryRangeCapacity, addresses::*, physical_allocator, print_mem_mapping},
    proc::namespaces::ProcNamespace,
};

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(in crate::proc) enum MemoryRangeType {
    Stack = 0,
    Code = 1,
    RWData = 2,
    Shared = 3,
    StaticData = 4,
}

impl MemoryRangeType {
    pub fn from_u32(value: u32) -> Option<Self> {
        match value {
            0 => Some(MemoryRangeType::Stack),
            1 => Some(MemoryRangeType::Code),
            2 => Some(MemoryRangeType::RWData),
            3 => Some(MemoryRangeType::Shared),
            4 => Some(MemoryRangeType::StaticData),
            _ => None,
        }
    }
}

bitfield! {
    pub struct VirtualMemoryRangePermissions(u8);
    impl Debug;
    pub write, set_write: 0;
    pub execute, set_execute: 1;
}

#[derive(Debug)]
pub(in crate::proc) struct OwnedVirtualMemoryRange {
    pub shared_range: Arc<VirtualMemoryRange>,
    pub name: Box<str>,
    //really belongs in shared range but data there is management data, not metadata
    pub range_type: MemoryRangeType,
    pub map_address: VirtAddr,
    pub range_id: u32,
    //"top level" permissions. For manual mapping, lower permissions may restrict further
    perms: VirtualMemoryRangePermissions,
}

#[derive(Debug)]
pub struct MemoryNamespace {
    id: u64,
    page_tree_root: PhysAddr,
    pub(in crate::proc) dynamic_data: NoIntSpinlock<MemoryNamespaceDynamicData>,
}
#[derive(Debug)]
pub(in crate::proc) struct MemoryNamespaceDynamicData {
    range_counter: u32,
    memory_ranges: Vec<OwnedVirtualMemoryRange>,
}

fn get_new_tree_root() -> PhysAddr {
    let owned_root = physical_allocator::allocate();
    let root = owned_root.0;
    core::mem::forget(owned_root); //dealloc handled by drop impl
    unsafe { memset_at_addr(root, 0, 0x1000) };
    root
}

impl ProcNamespace for MemoryNamespace {
    fn get_id(&self) -> u64 {
        self.id
    }

    fn create_empty(id: u64, _other: &Self) -> Result<Self, KernelError> {
        //ignore other
        Ok(Self::new_empty(id))
    }

    fn create_from(id: u64, other: &Self) -> Result<MemoryNamespace, KernelError> {
        let new_namespace = MemoryNamespace::new_empty(id);

        //other threads can't allocate/deallocate
        let other_dynamic = lock_w_info!(other.dynamic_data);

        let other_root = other.page_tree_root;
        print_mem_mapping(Some((other_root, PAGING_LEVELS as u64)));

        for range in other_dynamic.memory_ranges.iter() {
            let new_shared = VirtualMemoryRange::clone_from(&range.shared_range);

            let res = new_namespace.add_mem_range(
                Arc::new(new_shared),
                range.name.clone(),
                range.range_type,
                range.map_address,
                range.perms,
            );
            res?;
        }

        #[cfg(debug_assertions)]
        {
            let new_dynamic = lock_w_info!(new_namespace.dynamic_data);
            assert_eq!(new_dynamic.memory_ranges.len(), other_dynamic.memory_ranges.len());
            assert_eq!(new_dynamic.range_counter, other_dynamic.range_counter);
        }

        Ok(new_namespace)
    }

    fn get_default(holder: &super::ProcNamespaces) -> Arc<Self> {
        holder.memory_namespace.clone()
    }
}

impl MemoryNamespace {
    //same as ProcNamespace::create_empty but doesn't need to be called on a namespace instance
    pub fn new_empty(id: u64) -> Self {
        let page_tree_root = get_new_tree_root();
        let existing_page_tree_root = arch::memory::current_root();
        memory::copy_higher_half(existing_page_tree_root, page_tree_root);

        Self {
            id,
            page_tree_root,
            dynamic_data: NoIntSpinlock::new(MemoryNamespaceDynamicData {
                memory_ranges: Vec::new(),
                range_counter: 1,
            }),
        }
    }

    pub fn page_tree_root(&self) -> PhysAddr {
        self.page_tree_root
    }

    ///returns ID
    pub(in crate::proc) fn add_mem_range(
        &self,
        range: Arc<VirtualMemoryRange>,
        name: Box<str>,
        range_type: MemoryRangeType,
        map_address: VirtAddr,
        permissions: VirtualMemoryRangePermissions,
    ) -> Result<u32, KernelError> {
        println!("Adding range {} to namespace {}", name, self.id);
        let alignment = 1u64 << (12 + 9 * range.level());

        if map_address.0 % alignment != 0 {
            #[cfg(debug_assertions)]
            panic!(
                "MemoryNamespace::add_mem_range: map_address {:#x} is not aligned to {:#x}",
                map_address.0, alignment
            );
            #[allow(unreachable_code)]
            return kerror!(InvalidArgument);
        }

        let new_range = range.reserved_range(map_address);
        if new_range.end.0 >= (1 << 48) {
            //disallow mapping in kernel space
            return kerror!(InvalidArgument);
        }
        let mut dynamic = lock_w_info!(self.dynamic_data);

        let illegal_map = dynamic.memory_ranges.iter().any(|r| {
            r.name == name || {
                let r_range = r.shared_range.reserved_range(r.map_address);
                r_range.start < new_range.end && new_range.start < r_range.end
            }
        });
        if illegal_map {
            return kerror!(InvalidArgument);
        }

        let Some(entry) = memory::get_page_table_entry_at_level(self.page_tree_root, map_address, range.level() + 1, true) else {
            println!("checks did not catch invalid map");
            return kerror!(InvalidArgument);
        };

        if entry.present() {
            return kerror!(InvalidArgument);
        }

        *entry = PageTableEntry::new(range.node_addr(), true, range.level() + 1);

        entry.set_executable(true);
        entry.set_writeable(true);
        flush_tlb(Some(map_address));
        //restrictions apply at lower levels

        let counter = dynamic.range_counter;
        dynamic.memory_ranges.push(OwnedVirtualMemoryRange {
            shared_range: range,
            name,
            range_type,
            map_address,
            range_id: counter,
            perms: permissions,
        });
        dynamic.range_counter += 1;
        Ok(counter)
    }

    pub fn send_memory_range(
        &self,
        range_id: u32,
        target_namespace: &MemoryNamespace,
        new_map_address: VirtAddr,
    ) -> Result<u32, KernelError> {
        let dynamic = lock_w_info!(self.dynamic_data);
        let range_info = dynamic
            .memory_ranges
            .iter()
            .find(|r| r.range_id == range_id)
            .ok_or(kerror_unwrapped!(NoEntry))?;
        let new_range_id = target_namespace.add_mem_range(
            range_info.shared_range.clone(),
            range_info.name.clone(),
            range_info.range_type,
            new_map_address,
            range_info.perms,
        )?;
        Ok(new_range_id)
    }

    pub fn clone_memory_range(
        &self,
        range_id: u32,
        target_namespace: &MemoryNamespace,
        new_map_address: VirtAddr,
    ) -> Result<u32, KernelError> {
        let dynamic = lock_w_info!(self.dynamic_data);
        let range_info = dynamic
            .memory_ranges
            .iter()
            .find(|r| r.range_id == range_id)
            .ok_or(kerror_unwrapped!(NoEntry))?;
        let new_range = VirtualMemoryRange::clone_from(&range_info.shared_range);
        let name = range_info.name.clone();
        let range_type = range_info.range_type;
        let permissions = range_info.perms;
        drop(dynamic); //drop before adding in case we're adding to the same namespace
        let new_range_id = target_namespace.add_mem_range(Arc::new(new_range), name, range_type, new_map_address, permissions)?;
        Ok(new_range_id)
    }

    pub fn remove_mem_range_by_name(&self, name: &str) -> Result<(), KernelError> {
        let mut dynamic_data = lock_w_info!(self.dynamic_data);
        let index = dynamic_data
            .memory_ranges
            .iter()
            .position(|r| *r.name == *name)
            .ok_or(kerror_unwrapped!(NoEntry))?;
        self.remove_mem_range_by_index(&mut dynamic_data, index as u32);
        Ok(())
    }

    pub fn remove_mem_range_by_id(&self, id: u32) -> Result<(), KernelError> {
        let mut dynamic_data = lock_w_info!(self.dynamic_data);
        let index = dynamic_data
            .memory_ranges
            .iter()
            .position(|r| r.range_id == id)
            .ok_or(kerror_unwrapped!(NoEntry))?;
        self.remove_mem_range_by_index(&mut dynamic_data, index as u32);
        Ok(())
    }

    //pass in locked data so it can't be modified between finding the index and removing the range
    fn remove_mem_range_by_index(&self, dynamic_data: &mut MemoryNamespaceDynamicData, index: u32) {
        let range = dynamic_data.memory_ranges.swap_remove(index as usize);
        let Some(table_entry) =
            memory::get_page_table_entry_at_level(self.page_tree_root, range.map_address, range.shared_range.level() + 1, false)
        else {
            println!("checks did not catch invalid unmap");
            return;
        };
        if table_entry.address(range.shared_range.level() + 1) != range.shared_range.node_addr() {
            println!("checks did not catch invalid unmap");
            return;
        }

        *table_entry = PageTableEntry(0);

        let current_root = arch::memory::current_root();
        if current_root == self.page_tree_root {
            // a single flush is enough, because it flushes all levels leading to this addr
            // This flushes the "root" too, which is now set to not present. For any address in
            // this range, the next access will load the root and find the entry not present
            arch::memory::flush_tlb(Some(range.map_address));
        }
    }

    //keep impl consistent with remove_mem_range_by_index
    //Doesn't call remove_mem_range_by_index for each range because flushing tlb is slow
    fn remove_all_mem_ranges(&self) {
        let mut dynamic_data = lock_w_info!(self.dynamic_data);
        for range in dynamic_data.memory_ranges.drain(..) {
            let Some(table_entry) = memory::get_page_table_entry_at_level(
                self.page_tree_root,
                range.map_address,
                range.shared_range.level() + 1,
                false,
            ) else {
                println!("checks did not catch invalid unmap");
                continue;
            };
            if table_entry.address(range.shared_range.level() + 1) != range.shared_range.node_addr() {
                println!("checks did not catch invalid unmap");
                continue;
            }
            *table_entry = PageTableEntry(0);
        }
        let current_root = arch::memory::current_root();
        if current_root == self.page_tree_root {
            arch::memory::flush_tlb(None);
        }
    }

    pub fn find_hole(&self, size: VirtualMemoryRangeCapacity) -> Option<VirtAddr> {
        let mut current_addr = VirtAddr(1);
        'repeat: loop {
            current_addr = size.align_up(current_addr);
            let curr_range = size.reserved_range(current_addr);
            if curr_range.end.0 >= (1 << 48) {
                //disallow mapping in kernel space
                return None;
            }
            for range in lock_w_info!(self.dynamic_data).memory_ranges.iter() {
                let r_range = range.shared_range.reserved_range(range.map_address);
                if r_range.start < curr_range.end && curr_range.start < r_range.end {
                    current_addr = r_range.end;
                    continue 'repeat;
                }
            }
            return Some(current_addr);
        }
    }

    //returns (range, base address)
    pub fn get_shared_range_from_address(
        &self,
        addr: VirtAddr,
    ) -> Option<(Arc<VirtualMemoryRange>, VirtAddr, VirtualMemoryRangePermissions)> {
        for range in lock_w_info!(self.dynamic_data).memory_ranges.iter() {
            let r_range = range.shared_range.reserved_range(range.map_address);
            if r_range.start <= addr && addr < r_range.end {
                return Some((range.shared_range.clone(), range.map_address, range.perms));
            }
        }
        None
    }

    pub fn get_shared_range_from_id(
        &self,
        id: u32,
    ) -> Option<(Arc<VirtualMemoryRange>, VirtAddr, VirtualMemoryRangePermissions)> {
        for range in lock_w_info!(self.dynamic_data).memory_ranges.iter() {
            if range.range_id == id {
                return Some((range.shared_range.clone(), range.map_address, range.perms));
            }
        }
        None
    }

    /// Tries to handle a page fault and returns true if it was handled. If it returns false, the
    /// proc has to be killed
    pub fn handle_page_fault(&self, addr: VirtAddr, write: bool, instruction_fetch: bool, user_mode: bool) -> bool {
        if !user_mode {
            return false;
        }
        let Some((range, base_addr, perms)) = self.get_shared_range_from_address(addr) else {
            return false;
        };

        if range.is_manually_managed() {
            return false;
        }

        if !perms.write() && write {
            return false;
        }
        if !perms.execute() && instruction_fetch {
            return false;
        }

        range.expand_to_address(base_addr, addr, 1).is_ok()
    }
}

impl MemoryNamespaceDynamicData {
    pub fn regions(&self) -> &Vec<OwnedVirtualMemoryRange> {
        &self.memory_ranges
    }
}

impl Drop for MemoryNamespace {
    fn drop(&mut self) {
        self.remove_all_mem_ranges();
        OwnedPhysAddr(self.page_tree_root); //drop root
    }
}
