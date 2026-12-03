use core::{mem::MaybeUninit, ops::Range};
use std::{println, vec::Vec};

use super::{flush_tlb, page_table_entry::PageTableEntry};
use crate::{
    arch::memory::{PAGE_SIZE_BITS, PAGING_LEVELS},
    memory::{addresses::*, physical_allocator},
    proc::namespaces::memory_namespace::VirtualMemoryRangePermissions,
};

#[repr(C)]
pub struct PageTable {
    pub(super) entries: [PageTableEntry; 512],
}

const _: () = {
    assert!(core::mem::size_of::<PageTable>() == 4096);
};

impl PageTable {
    pub fn clear(&mut self) {
        let default_entry = PageTableEntry::blank();
        self.entries = [default_entry; 512];
    }

    pub fn new_empty() -> PageTable {
        PageTable {
            entries: [PageTableEntry::blank(); 512],
        }
    }

    ///Deallocates the physical memory taken up by the page tree
    ///Optionally deallocates the physical memory this tree eventually points to
    ///Level 1 is the lowest valid level
    pub fn delete(self_phys: PhysAddr, level: u8, dealloc_phys: bool) {
        if level == 0 {
            if dealloc_phys {
                drop(OwnedPhysAddr(self_phys));
            }
            return;
        }

        if level != 1 || dealloc_phys {
            let self_obj = unsafe { get_at_addr::<Self, _>(self_phys) };

            for entry in &self_obj.entries {
                if !entry.present() {
                    continue;
                }
                let phys_addr = entry.address(level);

                if level == 1 {
                    if dealloc_phys {
                        drop(OwnedPhysAddr(phys_addr));
                    }
                    continue;
                }

                if entry.huge_page(level) {
                    if dealloc_phys {
                        let size_pages = 512_u64.pow(level as u32 - 1);
                        let range_to_dealloc = PhysRange {
                            start: phys_addr,
                            n_pages: size_pages,
                        };
                        drop(OwnedPhysRange(range_to_dealloc));
                    }
                    continue;
                }

                Self::delete(phys_addr, level - 1, dealloc_phys);
            }
        }

        drop(OwnedPhysAddr(self_phys));
    }

    pub fn entries(&self) -> impl Iterator<Item = &PageTableEntry> {
        self.entries.iter()
    }

    pub fn entries_mut(&mut self) -> impl Iterator<Item = &mut PageTableEntry> {
        self.entries.iter_mut()
    }

    /// Intended to be used for MMIO, or physical ram in very rare cases.
    /// Caller must ensure the phys_addr is valid and owned
    /// Retursns the first page table entry, useful when mapping a single page
    pub unsafe fn kernel_manual_map(
        &mut self,
        phys_addr: PhysAddr,
        virt_addr: VirtAddr,
        n_pages: u64,
        current_node_virt: VirtAddr,
        current_node_level: u8,
    ) -> (&'static mut PageTableEntry, u64) {
        assert!(n_pages > 0);

        let addr_diff = virt_addr - current_node_virt;
        let start_index = (addr_diff.0 >> (12 + 9 * (current_node_level - 1))) & 0x1FF;

        if current_node_level == 1 {
            let max_index = (start_index + n_pages).min(self.entries.len() as u64);

            for i in start_index..max_index {
                let entry = &mut self.entries[i as usize];

                if entry.present() {
                    panic!("mapping already mapped virtual area");
                }

                let addr_offset = (i - start_index) * 0x1000;
                *entry = PageTableEntry::new(phys_addr + addr_offset, false, current_node_level);
                flush_tlb(Some(virt_addr + addr_offset))
            }

            return (
                unsafe { set_static_lifetime_mut(&mut self.entries[start_index as usize]) },
                max_index - start_index,
            );
        }

        let mut index = start_index;
        let mut allocated = 0;
        let mut first_entry = MaybeUninit::uninit();
        while allocated < n_pages && index < self.entries.len() as u64 {
            let entry = &mut self.entries[index as usize];

            let lower_table_phys;
            if !entry.present() {
                let new_frame = physical_allocator::allocate();
                unsafe { memset_at_addr(new_frame.0, 0, 4096) };
                *entry = PageTableEntry::new(new_frame.0, false, current_node_level);
                lower_table_phys = new_frame.0;
                core::mem::forget(new_frame); //don't deallocate the frame
            } else {
                lower_table_phys = entry.address(current_node_level);
            }

            if entry.huge_page(current_node_level) {
                panic!("not dealing with huge pages");
            }

            let new_table = unsafe { get_at_addr::<PageTable, _>(lower_table_phys) };
            let new_node_virt = current_node_virt + (index << (12 + 9 * (current_node_level - 1)));

            let left_to_alloc = n_pages - allocated;

            let (first_entry_, newly_allocated) = unsafe {
                new_table.kernel_manual_map(
                    phys_addr + allocated * 0x1000,
                    virt_addr + allocated * 0x1000,
                    left_to_alloc,
                    new_node_virt,
                    current_node_level - 1,
                )
            };
            allocated += newly_allocated;

            if index == start_index {
                first_entry.write(first_entry_);
            }

            index += 1;
        }
        flush_tlb(None);
        (unsafe { first_entry.assume_init() }, allocated)
    }

    /// Intended to be used for MMIO, or physical ram in very rare cases.
    /// Caller must release the physical memory
    pub unsafe fn kernel_manual_unmap(
        &mut self,
        virt_addr: VirtAddr,
        n_pages: u64,
        current_node_virt: VirtAddr,
        current_node_level: u8,
    ) -> u64 {
        assert!(n_pages > 0);
        let addr_diff = virt_addr - current_node_virt;
        let start_index = (addr_diff.0 >> (12 + 9 * (current_node_level - 1))) & 0x1FF;

        if current_node_level == 1 {
            let max_index = (start_index + n_pages).min(self.entries.len() as u64);
            for i in start_index..max_index {
                let entry = &mut self.entries[i as usize];

                if !entry.present() {
                    panic!("unmapping already unmapped area")
                }

                let addr_offset = (i - start_index) * 0x1000;
                entry.set_present(false);
                flush_tlb(Some(virt_addr + addr_offset));
            }

            return max_index - start_index;
        }

        let mut index = start_index;
        let mut freed = 0;
        while freed < n_pages && index < self.entries.len() as u64 {
            let entry = &mut self.entries[index as usize];

            if !entry.present() {
                panic!("unmapping unmapped area");
            }
            if entry.huge_page(current_node_level) {
                panic!("not dealing with huge pages");
            }

            let lower_table_phys = entry.address(current_node_level);
            let lower_table = unsafe { get_at_addr::<PageTable, _>(lower_table_phys) };
            let new_node_virt = current_node_virt + (index << (12 + 9 * (current_node_level - 1)));

            let left_to_alloc = n_pages - freed;

            let newly_freed = unsafe {
                lower_table.kernel_manual_unmap(
                    virt_addr + freed * 0x1000,
                    left_to_alloc,
                    new_node_virt,
                    current_node_level - 1,
                )
            };

            if lower_table.entries.iter().all(|e| !e.present()) {
                entry.set_present(false);
                drop(OwnedPhysAddr(lower_table_phys));
            }

            freed += newly_freed;
            index += 1;
        }
        freed
    }

    pub fn userspace_map(
        &mut self,
        page_range: Range<u32>,
        permissions: VirtualMemoryRangePermissions,
        table_level: u8,
        table_page_index: u32,
    ) {
        if page_range.is_empty() {
            return;
        }
        let pages_per_entry = 512_u64.pow(table_level as u32 - 1) as u32;

        let start_page = page_range.start.max(table_page_index);
        let end_page = page_range.end.min(table_page_index + pages_per_entry * 512);

        let start_index = ((start_page - table_page_index) / pages_per_entry) as usize;
        let end_index = (end_page - table_page_index).div_ceil(pages_per_entry) as usize;

        for i in start_index..end_index {
            let entry = &mut self.entries[i];

            if table_level == 1 {
                if entry.present() {
                    entry.set_writeable(permissions.write());
                    entry.set_executable(permissions.execute());
                    continue;
                }
                let entry_phys = physical_allocator::allocate();
                *entry = PageTableEntry::new(entry_phys.0, true, table_level);
                entry.set_writeable(permissions.write());
                entry.set_executable(permissions.execute());
                core::mem::forget(entry_phys); //don't deallocate the frame
                println!("allocated userspace page: {:X?}", entry);
                continue;
            }

            //not lowest level
            if !entry.present() {
                let new_frame = physical_allocator::allocate();
                unsafe { memset_at_addr(new_frame.0, 0, 4096) };
                *entry = PageTableEntry::new(new_frame.0, true, table_level);
                core::mem::forget(new_frame); //don't deallocate the frame
            } else if entry.huge_page(table_level) {
                panic!("no huge pages in userspace for now")
            }

            entry.set_writeable(entry.writeable() || permissions.write());
            entry.set_no_execute(entry.no_execute() && !permissions.execute());

            let lower_table = unsafe { get_at_addr::<PageTable, _>(entry.address(table_level)) };
            let lower_table_page_index = table_page_index + (i as u32) * pages_per_entry;
            lower_table.userspace_map(page_range.clone(), permissions, table_level - 1, lower_table_page_index);
        }
        flush_tlb(None);
    }

    pub fn userspace_unmap(&mut self, page_range: Range<u32>, table_level: u8, table_page_index: u32) {
        if page_range.is_empty() {
            return;
        }
        let pages_per_entry = 512_u64.pow(table_level as u32 - 1) as u32;

        let start_page = page_range.start.max(table_page_index);
        let end_page = page_range.end.min(table_page_index + pages_per_entry * 512);
        let start_index = ((start_page - table_page_index) / pages_per_entry) as usize;
        let end_index = (end_page - table_page_index).div_ceil(pages_per_entry) as usize;
        let mut freed_phys = Vec::new();

        for i in start_index..end_index {
            let entry = &mut self.entries[i];

            if !entry.present() {
                continue;
            }

            if table_level == 1 {
                freed_phys.push(entry.address(table_level));
                *entry = PageTableEntry::blank();
                continue;
            }

            //not lowest level
            if entry.huge_page(table_level) {
                panic!("no huge pages in userspace for now")
            }

            let lower_table_phys = entry.address(table_level);
            let lower_table = unsafe { get_at_addr::<PageTable, _>(lower_table_phys) };
            let lower_table_page_index = table_page_index + (i as u32) * pages_per_entry;
            lower_table.userspace_unmap(page_range.clone(), table_level - 1, lower_table_page_index);

            if lower_table.entries.iter().all(|e| !e.present()) {
                *entry = PageTableEntry::blank();
                drop(OwnedPhysAddr(lower_table_phys));
            }
        }
    }

    pub fn set_prot(
        &mut self,
        addr_range: Range<VirtAddr>,
        permissions: VirtualMemoryRangePermissions,
        table_level: u8,
        table_addr: VirtAddr,
    ) {
        if addr_range.is_empty() {
            return;
        }
        let pages_per_entry = 512_u64.pow(table_level as u32 - 1);
        println!("pages per entry at level {}: {}", table_level, pages_per_entry);

        let start_addr = addr_range.start.max(table_addr);
        let end_addr = addr_range.end.min(table_addr + pages_per_entry * 512 * 4096);
        let start_index = (start_addr - table_addr).0 / (pages_per_entry * 4096);
        let end_index = (end_addr - table_addr).0.div_ceil(pages_per_entry * 4096);
        println!(
            "setting prot for addr range {:X?} at level {}, start index: {}, end index: {}",
            addr_range, table_level, start_index, end_index
        );
        println!("start addr: {:X?}, end addr: {:X?}", start_addr, end_addr);

        for i in start_index..end_index {
            let entry = &mut self.entries[i as usize];

            if !entry.present() {
                println!("entry not present at level {}, index {}, skipping", table_level, i);
                continue;
            }

            println!(
                "setting prot at level {} for addr_range: {:X?}, permissions: {:?}",
                table_level, addr_range, permissions
            );
            if table_level == 1 || entry.huge_page(table_level) {
                println!("setting prot at lowest level or huge page, entry before: {:X?}", entry);
                entry.set_writeable(permissions.write());
                entry.set_no_execute(!permissions.execute());
                flush_tlb(Some(table_addr + i * pages_per_entry * 4096));
                continue;
            }

            entry.set_writeable(entry.writeable() || permissions.write());
            entry.set_no_execute(entry.no_execute() && !permissions.execute());

            println!("setting prot at level {}, entry after: {:X?}", table_level, entry);

            let lower_table_phys = entry.address(table_level);
            assert!(
                lower_table_phys.0 & !(u64::MAX << PAGE_SIZE_BITS) == 0,
                "lower table phys address is not page aligned: {:X}",
                lower_table_phys.0
            );
            let lower_table = unsafe { get_at_addr::<PageTable, _>(lower_table_phys) };
            let lower_table_addr = table_addr + i * pages_per_entry * 4096;
            println!(
                "recursively setting prot for lower table at level {}, page addr: {:X?}",
                table_level - 1,
                lower_table_addr
            );
            lower_table.set_prot(start_addr..end_addr, permissions, table_level - 1, lower_table_addr);
        }
    }

    pub fn get_prot(mut self: &Self, addr: VirtAddr, level: u8) -> Option<VirtualMemoryRangePermissions> {
        let mut w = true;
        let mut x = true;
        let mut current_node_virt = VirtAddr(0);
        let mut current_node_level = PAGING_LEVELS;
        for _ in (1..=PAGING_LEVELS).rev() {
            let addr_diff = addr - current_node_virt;
            let index = (addr_diff.0 >> (12 + 9 * (current_node_level - 1))) & 0x1FF;
            let entry = &self.entries[index as usize];

            if !entry.present() {
                return None;
            }

            w &= entry.writeable();
            x &= entry.executable();

            if current_node_level == level || entry.huge_page(current_node_level) {
                return Some(*VirtualMemoryRangePermissions(0).set_write(w).set_execute(x));
            }

            current_node_virt += VirtAddr(index << (12 + 9 * (current_node_level - 1)));
            current_node_level -= 1;
            let lower_table_phys = entry.address(current_node_level);
            self = unsafe { get_at_addr::<PageTable, _>(lower_table_phys) };
        }
        None
    }

    pub fn get_page_table_entry(
        &mut self,
        virt_addr: VirtAddr,
        current_node_virt: VirtAddr,
        current_node_level: u8,
        desired_level: u8,
        allocate_missing: bool,
    ) -> Option<&'static mut PageTableEntry> {
        let addr_diff = virt_addr - current_node_virt;
        let index = (addr_diff.0 >> (12 + 9 * (current_node_level - 1))) & 0x1FF;
        let entry = &mut self.entries[index as usize];

        if current_node_level == desired_level {
            return unsafe { Some(set_static_lifetime_mut(entry)) };
        }

        if !entry.present() {
            if allocate_missing {
                let new_frame = physical_allocator::allocate();
                let new_frame_non_owned = new_frame.0;
                core::mem::forget(new_frame); //don't deallocate the frame
                println!(
                    "Allocated new frame for page table entry at level {}: {:X?}",
                    current_node_level, new_frame_non_owned.0
                );
                unsafe { memset_at_addr(new_frame_non_owned, 0, 4096) };
                let user_mode = virt_addr.0 < (1 << 48);
                *entry = PageTableEntry::new(new_frame_non_owned, user_mode, current_node_level);
                entry.set_writeable(true);
                entry.set_no_execute(false); //permissions on lower levels
                let new_addr = entry.address(current_node_level);
                if new_addr != new_frame_non_owned {
                    panic!(
                        "Failed to set address in page table entry at level {}: expected {:X?}, got {:X?}",
                        current_node_level, new_frame_non_owned, new_addr.0
                    );
                }
            } else {
                return None;
            }
        }

        if entry.huge_page(current_node_level) {
            println!("huge page entry while getting entry at level");
            return None;
        }

        let lower_table_phys = entry.address(current_node_level);
        println!(
            "lower table phys address at level {}: {:X?}",
            current_node_level, lower_table_phys
        );
        let new_table = unsafe { get_at_addr::<PageTable, _>(lower_table_phys) };
        let new_node_virt = current_node_virt + (index << (12 + 9 * (current_node_level - 1)));

        new_table.get_page_table_entry(
            virt_addr,
            new_node_virt,
            current_node_level - 1,
            desired_level,
            allocate_missing,
        )
    }

    pub fn get_table_at_level(
        &self,
        addr: VirtAddr,
        current_node_virt: VirtAddr,
        current_node_level: u8,
        wanted_node_level: u8,
    ) -> Option<&'static mut PageTable> {
        let addr_diff = addr - current_node_virt;
        let index = (addr_diff.0 >> (12 + 9 * (current_node_level - 1))) & 0x1FF;
        let entry = &self.entries[index as usize];

        if !entry.present() {
            return None;
        }

        if current_node_level == 1 {
            panic!("level 1 page tables don't point to other tables");
        }

        if entry.huge_page(current_node_level) {
            return None;
        }

        let lower_table_phys = entry.address(current_node_level);
        let new_node_virt = current_node_virt + (index << (12 + 9 * (current_node_level - 1)));
        let new_node = unsafe { get_at_addr::<PageTable, _>(lower_table_phys) };
        if current_node_level == wanted_node_level + 1 {
            Some(new_node)
        } else {
            new_node.get_table_at_level(addr, new_node_virt, current_node_level - 1, wanted_node_level)
        }
    }

    pub fn get_free_ranges(&mut self, current_node_virt: VirtAddr, current_node_level: u8) -> Vec<(VirtAddr, u64)> {
        let mut res = Vec::new();
        let mut curr_range = None;

        for (index, entry) in self.entries.iter().enumerate() {
            let addr = current_node_virt + ((index as u64) << (12 + 9 * (current_node_level as u64 - 1)));

            if !entry.present() {
                let mut curr = curr_range.take().unwrap_or((addr, 0));
                let pages = 1 << ((current_node_level - 1) * 9);
                curr.1 += pages;
                curr_range = Some(curr);
                continue;
            }

            //entry is present
            if entry.huge_page(current_node_level) || current_node_level == 1 {
                if let Some(curr) = curr_range.take() {
                    res.push(curr);
                }
                continue;
            }

            //entry is present and has lower node
            let lower_table = unsafe { get_at_addr::<PageTable, _>(entry.address(current_node_level)) };
            let mut lower_ranges = lower_table.get_free_ranges(addr, current_node_level - 1);
            if let Some(range) = &curr_range
                && let Some(first) = lower_ranges.first()
                && range.0 + range.1 * 0x1000 == first.0
            {
                let mut curr = unsafe { curr_range.take().unwrap_unchecked() };
                curr.1 += first.1;
                lower_ranges[0] = curr;
            }
            if let Some(curr) = curr_range.take() {
                res.push(curr);
            }
            curr_range = lower_ranges.pop();
            res.extend(lower_ranges);
        }

        if let Some(curr) = curr_range {
            res.push(curr);
        }

        res
    }
}
