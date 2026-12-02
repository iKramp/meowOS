use core::{mem::MaybeUninit, time::Duration};
use std::{
    boxed::Box,
    ffi_future::TaskContinuationMode,
    local_lock_read_w_info, local_lock_write_w_info,
    sync::{
        arc::Arc,
        local_lock::{LocalLock, LocalLockReadGuard, LocalLockWriteGuard},
        lock_info::{LockInfo, set_lock_info_func},
    },
    time::Instant,
    vec::Vec,
};

use crate::{
    arch::cpu_locals::{ArchCpuLocals, init_dummy_cpu_local},
    clocks::AcceptedScheduledEvent,
    memory::addresses::*,
};

use crate::{acpi::platform_info::PlatformInfo, proc::ProcessData, task_runner::AsyncTaskData};

pub static mut CPU_LOCALS: MaybeUninit<Box<[VirtAddr]>> = MaybeUninit::uninit();

#[repr(C)]
pub struct CpuLocals {
    //keep this here
    pub self_addr: VirtAddr,
    //keep this here for syscall reasons
    pub kernel_stack_base: VirtAddr,
    //keep this here for syscall reasons
    pub userspace_stack_base: u64,
    pub stack_size_pages: u64,

    pub current_process: Option<(Arc<ProcessData>, Instant)>,
    //id of scheduled event for preemtion, used to cancel preemption
    pub preemtion_id: Option<u64>,

    pub async_task_data: AsyncTaskData,
    pub current_async_task_id: Option<u64>,
    pub async_task_continue_mode: TaskContinuationMode,

    pub apic_id: u8,
    pub processor_id: u8,
    pub proc_initialized: bool,
    pub lock_info: LockInfo,
    lock_addr: VirtAddr,

    pub int_depth: u32,
    //does not track atomic interrupts. They should be rare and fast
    pub int_time: Duration,

    pub scheduled_event_id_counter: u64,
    pub scheduled_events: Vec<AcceptedScheduledEvent>,
    pub arch_specific: ArchCpuLocals,
}

pub fn init(platform_info: &PlatformInfo) {
    std::ffi_future::set_get_continuation_mode(get_continuation_mode);
    let num_cpus = platform_info.max_apic_id as usize + 1;
    #[allow(clippy::slow_vector_initialization)] //it's non const ffs
    let mut vec = Vec::with_capacity(num_cpus);
    vec.resize(num_cpus, VirtAddr(0));
    let mut locals_boxed_slice = MaybeUninit::new(vec.into_boxed_slice());
    unsafe { std::mem::swap(&mut locals_boxed_slice, &mut CPU_LOCALS) }
    let old_bsp_local = unsafe { locals_boxed_slice.assume_init_mut()[0] };

    unsafe {
        let cpu_locals = CPU_LOCALS.assume_init_mut();
        let apic_id = platform_info.boot_processor.apic_id;
        cpu_locals[apic_id as usize] = old_bsp_local;
        let bsp_local = get_at_addr::<CpuLocals, _>(old_bsp_local); //same addr
        bsp_local.apic_id = apic_id;
        bsp_local.processor_id = platform_info.boot_processor.processor_id;
        let bsp_local_ptr_addr = VirtAddr(cpu_locals[apic_id as usize].0);
        crate::msr::set_msr(0xC0000101, bsp_local_ptr_addr.0);
    }

    //explicitly drop so compiler doesn't drop before writing to msr
    #[allow(clippy::drop_non_drop)]
    drop(locals_boxed_slice);
}

pub fn init_dummy_cpu_locals() {
    std::ffi_future::set_get_continuation_mode(get_continuation_mode);
    #[allow(clippy::slow_vector_initialization)] //it's non const ffs
    let mut vec = Vec::with_capacity(1);
    vec.resize(1, VirtAddr(0));
    unsafe { CPU_LOCALS = MaybeUninit::new(vec.into_boxed_slice()) }

    let bsp_local = init_dummy_cpu_local();
    let bsp_local_ptr = add_cpu_locals(bsp_local);
    crate::msr::set_msr(0xC0000101, bsp_local_ptr.0);

    set_lock_info_func(|| unsafe { CpuLocals::get_lock_info() });
}

pub fn add_cpu_locals(locals: CpuLocals) -> VirtAddr {
    let apic_id = locals.apic_id;

    let mut locals_on_heap = Box::new(locals);
    let locals_addr = locals_on_heap.as_ref() as *const CpuLocals as u64;
    locals_on_heap.self_addr = VirtAddr(locals_addr);

    let locked_locals = Box::new(LocalLock::new(locals_on_heap));
    let lock_addr = Box::leak(locked_locals) as *const _ as u64;

    unsafe {
        let cpu_locals_arr = CPU_LOCALS.assume_init_mut();

        let locals_ptr = locals_addr as *mut CpuLocals;
        let lock_addr_ptr = (locals_ptr.byte_add(core::mem::offset_of!(CpuLocals, lock_addr))) as *mut VirtAddr;
        lock_addr_ptr.write(VirtAddr(lock_addr));

        cpu_locals_arr[apic_id as usize] = VirtAddr(locals_addr);
        VirtAddr(cpu_locals_arr[apic_id as usize].0)
    }
}

impl CpuLocals {
    pub fn new(
        kernel_stack_base: VirtAddr,
        stack_size_pages: u64,
        apic_id: u8,
        processor_id: u8,
        arch_specific: ArchCpuLocals,
    ) -> Self {
        Self {
            self_addr: VirtAddr(0), //will be set later
            kernel_stack_base,
            userspace_stack_base: 0,
            stack_size_pages,

            current_process: None,
            preemtion_id: None,

            async_task_data: AsyncTaskData::new(),
            current_async_task_id: None,
            async_task_continue_mode: TaskContinuationMode::Continue,

            apic_id,
            processor_id,
            proc_initialized: false,
            lock_info: LockInfo::new(),
            lock_addr: VirtAddr(0),

            int_depth: 0,
            int_time: Duration::ZERO,

            scheduled_event_id_counter: 0,
            scheduled_events: Vec::new(),
            arch_specific,
        }
    }

    pub fn get() -> LocalLockReadGuard<'static, Box<CpuLocals>> {
        unsafe {
            let cpu_locals: *mut Self;
            core::arch::asm!(
                "mov {cpu_locals}, gs:0",
                cpu_locals = out(reg) cpu_locals
            );
            let immut_ref = &mut *cpu_locals;

            let lock_addr = immut_ref.lock_addr;
            let lock = get_at_addr::<LocalLock<Box<CpuLocals>>, _>(lock_addr);
            local_lock_read_w_info!(lock)
        }
    }

    pub fn get_mut() -> LocalLockWriteGuard<'static, Box<CpuLocals>> {
        unsafe {
            let cpu_locals: *mut Self;
            core::arch::asm!(
                "mov {cpu_locals}, gs:0",
                cpu_locals = out(reg) cpu_locals
            );
            let mut_ref = &mut *cpu_locals;

            let lock_addr = mut_ref.lock_addr;
            let lock = get_at_addr::<LocalLock<Box<CpuLocals>>, _>(lock_addr);
            local_lock_write_w_info!(lock)
        }
    }

    ///# Safety
    /// Ensure only 1 mutable reference at a time
    /// NEVER get a lock when calling this, because this is called when Cpu locals lock is being
    /// acquired. Interrupts are already disabled when get_lock_info is called
    pub unsafe fn get_lock_info() -> &'static mut LockInfo {
        unsafe {
            let cpu_locals: *mut Self;
            core::arch::asm!(
                "mov {cpu_locals}, gs:0",
                cpu_locals = out(reg) cpu_locals
            );
            let mut_ref = &mut *cpu_locals;
            &mut mut_ref.lock_info
        }
    }
}

fn get_continuation_mode() -> TaskContinuationMode {
    CpuLocals::get().async_task_continue_mode
}

//FS register contains thread local storage of a process
