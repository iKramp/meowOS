use std::{boxed::Box, println, sync::arc::Arc};

use crate::{
    memory::{self, VirtualMemoryRangeManagementMode, addresses::VirtAddr},
    proc::{
        MemoryNamespace, MemoryRangeType, ProcessData, VirtualMemoryRangePermissions,
        syscall::{self, SyscallCpuState, SyscallHandler},
    },
};

pub fn init_mem_syscalls() {
    let handlers: [(SyscallHandler, &'static str); _] = [
        (make_region, "make_reagion"),
        (remove_region, "remove_region"),
        (list_regions, "list_regions"),
        (set_prot, "set_prot"),
        (mmap, "mmap"),
        (munmap, "munmap"),
        (clone_region, "clone_region"),
    ];

    let mem_syscalls = crate::proc::syscall::SyscallPack::new(Box::new(handlers));
    crate::proc::syscall::register_syscall_pack("memory".into(), Arc::new(mem_syscalls));
}

fn make_region(args: &SyscallCpuState, proc: &Arc<ProcessData>) {
    let namespace_id = args.get_namespace_id();

    let start_addr = args.get_arg(0);
    let size_order = args.get_arg(1);
    let permissions = args.get_arg(2) as u8;
    let region_type = args.get_arg(3);
    let management_mode = args.get_arg(4);
    let region_name_len = args.get_arg(5);
    let region_name_ptr = args.get_arg(6);

    let Some(region_name) = syscall::string_from_args(region_name_ptr, region_name_len) else {
        proc.set_syscall_return(&[u64::MAX]);
        return;
    };

    let Some(range_capacity) = memory::VirtualMemoryRangeCapacity::from_level(size_order as u8) else {
        proc.set_syscall_return(&[u64::MAX]);
        return;
    };
    let mut start_addr = range_capacity.align_down(VirtAddr(start_addr));
    let permissions = VirtualMemoryRangePermissions(permissions);
    let Some(region_type) = MemoryRangeType::from_u32(region_type as u32) else {
        proc.set_syscall_return(&[u64::MAX]);
        return;
    };

    let Some(management_mode) = VirtualMemoryRangeManagementMode::from_u64(management_mode) else {
        proc.set_syscall_return(&[u64::MAX]);
        return;
    };

    let mutable = proc.get_mutable();
    let namespaces = mutable.get_namespaces();
    let memory_namespace = namespaces.get_namespace::<MemoryNamespace>(namespace_id);
    drop(mutable);
    let Some(memory_namespace) = memory_namespace else {
        proc.set_syscall_return(&[u64::MAX]);
        return;
    };

    if start_addr.0 == 0 {
        if let Some(addr) = memory_namespace.find_hole(range_capacity) {
            start_addr = addr;
        } else {
            proc.set_syscall_return(&[u64::MAX]);
            return;
        }
    }

    //------checks passed------

    let virtual_memory_range = memory::VirtualMemoryRange::create(range_capacity, management_mode);

    let res = memory_namespace.add_mem_range(
        Arc::new(virtual_memory_range),
        region_name.into_boxed_str(),
        region_type,
        start_addr,
        permissions,
    );

    let Ok(res) = res else {
        proc.set_syscall_return(&[u64::MAX]);
        return;
    };

    proc.set_syscall_return(&[res as u64, start_addr.0]);
}

fn remove_region(args: &SyscallCpuState, proc: &Arc<ProcessData>) {
    let namespace_id = args.get_namespace_id();
    let region_id = args.get_arg(0) as u32;

    let mutable = proc.get_mutable();
    let namespaces = mutable.get_namespaces();
    let Some(memory_namespace) = namespaces.get_namespace::<MemoryNamespace>(namespace_id) else {
        proc.set_syscall_return(&[u64::MAX]);
        return;
    };
    let res = memory_namespace.remove_mem_range_by_id(region_id);
    let err_code = if res.is_ok() { 0 } else { u64::MAX };
    proc.set_syscall_return(&[err_code]);
}

fn list_regions(args: &SyscallCpuState, proc: &Arc<ProcessData>) {
    println!("list regions called with args: {:#x?}, proc: {:#x?}", args, proc);
    todo!()
}

fn set_prot(args: &SyscallCpuState, proc: &Arc<ProcessData>) {
    println!("set prot called with args: {:#x?}, proc: {:#x?}", args, proc);
    todo!()
}

fn mmap(args: &SyscallCpuState, proc: &Arc<ProcessData>) {
    let namespace_id = args.get_namespace_id();
    let region_id = args.get_arg(0) as u32;
    let mut offset = args.get_arg(1);
    let num_pages = args.get_arg(2);
    let permissions = args.get_arg(3) as u8;
    let permissions = VirtualMemoryRangePermissions(permissions);

    let mutable = proc.get_mutable();
    let namespaces = mutable.get_namespaces();
    let Some(memory_namespace) = namespaces.get_namespace::<MemoryNamespace>(namespace_id) else {
        proc.set_syscall_return(&[u64::MAX]);
        return;
    };

    let ret = if region_id == 0 {
        memory_namespace.get_shared_range_from_address(VirtAddr(offset))
    } else {
        memory_namespace.get_shared_range_from_id(region_id)
    };

    let Some((range, base_addr, _)) = ret else {
        proc.set_syscall_return(&[u64::MAX]);
        return;
    };
    if region_id == 0 {
        offset -= base_addr.0;
    }

    let pages_start = offset as u32 / 0x1000;
    let pages_end = pages_start + num_pages as u32;

    let ret = range.allocate_manual_external(pages_start..pages_end, permissions);
    let err_code = if ret.is_ok() { 0 } else { u64::MAX };
    proc.set_syscall_return(&[err_code]);
}

fn munmap(args: &SyscallCpuState, proc: &Arc<ProcessData>) {
    let namespace_id = args.get_namespace_id();
    let region_id = args.get_arg(0) as u32;
    let mut offset = args.get_arg(1);
    let num_pages = args.get_arg(2);

    let mutable = proc.get_mutable();
    let namespaces = mutable.get_namespaces();
    let Some(memory_namespace) = namespaces.get_namespace::<MemoryNamespace>(namespace_id) else {
        proc.set_syscall_return(&[u64::MAX]);
        return;
    };

    let ret = if region_id == 0 {
        memory_namespace.get_shared_range_from_address(VirtAddr(offset))
    } else {
        memory_namespace.get_shared_range_from_id(region_id)
    };

    let Some((range, base_addr, _)) = ret else {
        proc.set_syscall_return(&[u64::MAX]);
        return;
    };
    if region_id == 0 {
        offset -= base_addr.0;
    }

    let pages_start = offset as u32 / 0x1000;
    let pages_end = pages_start + num_pages as u32;

    let ret = range.free_manual_external(pages_start..pages_end);
    let err_code = if ret.is_ok() { 0 } else { u64::MAX };
    proc.set_syscall_return(&[err_code]);
}

fn clone_region(args: &SyscallCpuState, proc: &Arc<ProcessData>) {
    let namespace_id = args.get_namespace_id();
    let region_id = args.get_arg(0) as u32;
    let target_namespace_id = args.get_arg(1);
    let new_region_address = args.get_arg(2);
    let shared = args.get_arg(3) != 0;

    let mutable = proc.get_mutable();
    let namespaces = mutable.get_namespaces();
    let Some(memory_namespace) = namespaces.get_namespace::<MemoryNamespace>(namespace_id) else {
        proc.set_syscall_return(&[u64::MAX]);
        return;
    };
    let Some(target_memory_namespace) = namespaces.get_namespace::<MemoryNamespace>(target_namespace_id) else {
        proc.set_syscall_return(&[u64::MAX]);
        return;
    };

    let res = if !shared {
        memory_namespace.send_memory_range(region_id, &target_memory_namespace, VirtAddr(new_region_address))
    } else {
        memory_namespace.clone_memory_range(region_id, &target_memory_namespace, VirtAddr(new_region_address))
    };
    let Ok(new_region_id) = res else {
        proc.set_syscall_return(&[u64::MAX]);
        return;
    };

    proc.set_syscall_return(&[new_region_id as u64]);
}
