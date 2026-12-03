use core::{
    mem::MaybeUninit,
    sync::atomic::{AtomicU32, AtomicU64},
};
use scheduler::Scheduler;
use std::{
    boxed::Box,
    error::KernelError,
    kerror, lock_w_info, println,
    string::ToString,
    sync::{arc::Arc, no_int_spinlock::NoIntSpinlock},
    vec::Vec,
};

use crate::{
    arch,
    interrupts::InterruptProcessorState,
    memory::{addresses::*, physical_allocator},
    proc::{context::builder::create_process_from_context, namespaces::*},
    vfs::{self, ResolvedPathBorrowed, file::OpenFlags},
};

mod context;
mod context_switch;
mod dispatcher;
mod loaders;
mod memory_syscall_pack;
pub mod namespaces;
mod proc_syscall_pack;
mod process_data;
mod scheduler;
pub mod signal;
pub mod syscall;
mod time_syscall_pack;
pub use context::CommandSplitter;
pub use context_switch::{context_switch, interrupt_context_switch};
pub use process_data::CpuStateType;
pub use process_data::{ProcessData, StackCpuStateData};
pub use scheduler::{release_current_proc, save_cpu_state};

static SCHEDULER: NoIntSpinlock<MaybeUninit<Scheduler>> = NoIntSpinlock::new(MaybeUninit::uninit());

static PROCESS_ID_COUNTER: AtomicU32 = AtomicU32::new(1);

//0 is default
static NAMESPACE_ID_COUNTER: AtomicU64 = AtomicU64::new(1);

pub static mut PROC_INITIALIZED: bool = false;
static mut GENERIC_PAGE_TREE: PhysAddr = PhysAddr(0);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[repr(transparent)]
pub struct Pid(pub u32);

pub fn get_namespace_id() -> u64 {
    NAMESPACE_ID_COUNTER.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
}

pub fn init() {
    // Initialize the scheduler
    let mut scheduler = lock_w_info!(SCHEDULER);
    *scheduler = MaybeUninit::new(Scheduler::new());
    drop(scheduler);
    loaders::init_process_loaders();
    namespaces::init_namespace_management_syscalls();
    proc_syscall_pack::init_proc_syscalls();
    memory_syscall_pack::init_mem_syscalls();
    time_syscall_pack::init_time_syscalls();

    syscall::init();
    set_proc_initialized();
}

pub fn init_ap() {
    syscall::init();
}

///Can only be used from the kernel shell, not by processes. It doesn't use any external namespaces
///and initializes default namespaces for the created processes
#[heap_future::heap_future]
pub async fn run_process_default_env(path: ResolvedPathBorrowed<'_>, cmdline: &str, cwd: &str) -> Result<Pid, KernelError> {
    let file_handle = vfs::open_file(path, None, OpenFlags(1), &get_kernel_mount_namespace()).await?;
    let stat = vfs::stat_file(&file_handle).await?;
    let buf_pages = stat.size.div_ceil(4096);
    let phys_buf = physical_allocator::allocate_contiguous(buf_pages as u32);
    let buf = VirtRange::from(&phys_buf);

    let phys_buf_vec = phys_buf.get_range().get_addresses().collect::<Vec<_>>();
    let read_res = vfs::read_file(&file_handle, &phys_buf_vec, stat.size, false).await?.0;
    if read_res != stat.size {
        println!(level:warn, "Read length not equal to requested: {:?} vs {:?}", read_res, stat.size);
        return kerror!(InternalFSError);
    }

    let context = match loaders::load_process_context(
        unsafe { core::slice::from_raw_parts(buf.start.0 as *const u8, stat.size as usize) },
        cmdline,
    ) {
        Ok(context) => context,
        Err(e) => {
            println!(level:error, "Failed to load process from file: {}", path.to_string());
            println!(level:error, "Error: {:?}", e);
            return kerror!(InvalidProcessFile);
        }
    };

    let cwd_resolved = vfs::resolve_path(cwd);
    let file_handle = vfs::open_file((&cwd_resolved).into(), None, OpenFlags(1), &get_kernel_mount_namespace()).await?;

    let new_pid = match create_process_from_context(&context, file_handle) {
        Ok(pid) => pid,
        Err(e) => {
            println!(level:error, "Failed to create process from file: {}, error: {:?}", path.to_string(), e);
            return Err(e);
        }
    };

    drop(phys_buf); //delay drop

    Ok(new_pid)
}

pub fn spawn_process(cpu_state: InterruptProcessorState, namespaces: ProcNamespaces, name: &str) -> Result<Pid, KernelError> {
    let pid = Pid(PROCESS_ID_COUNTER.fetch_add(1, core::sync::atomic::Ordering::Relaxed));
    let process_data = ProcessData::new(
        pid,
        false,
        name.to_string().into_boxed_str(),
        CpuStateType::Interrupt(cpu_state),
        namespaces,
    );

    let mut scheduler_lock = lock_w_info!(SCHEDULER);
    let scheduler = unsafe { scheduler_lock.assume_init_mut() };
    scheduler.accept_new_process(pid, process_data);

    Ok(pid)
}

pub fn switch_to_generic_mem_tree() {
    arch::memory::set_page_tree_root(unsafe { GENERIC_PAGE_TREE });
}

//set this AFTER the process with pid 0
pub fn set_proc_initialized() {
    unsafe {
        GENERIC_PAGE_TREE = arch::memory::current_root();
        PROC_INITIALIZED = true;
    }
}

pub fn get_proc(pid: Pid) -> Option<Arc<ProcessData>> {
    let mut scheduler_lock = lock_w_info!(SCHEDULER);
    let scheduler = unsafe { scheduler_lock.assume_init_mut() };
    scheduler.get_proc(pid)
}

pub fn kill_process(pid: Pid, status: u64) {
    println!("process with pid {:?} exited/killed with status code {}", pid, status);
    let Some(process) = (unsafe { lock_w_info!(SCHEDULER).assume_init_mut().remove_process(pid) }) else {
        return;
    };
    process.call_kill_tasks(status);
}

pub fn wake_process(pid: Pid) {
    let mut scheduler_lock = lock_w_info!(SCHEDULER);
    let scheduler = unsafe { scheduler_lock.assume_init_mut() };
    scheduler.wake_proc(pid);
}

pub fn sleep_process(pid: Pid) {
    let mut scheduler_lock = lock_w_info!(SCHEDULER);
    let scheduler = unsafe { scheduler_lock.assume_init_mut() };
    scheduler.sleep_proc(pid);
}
