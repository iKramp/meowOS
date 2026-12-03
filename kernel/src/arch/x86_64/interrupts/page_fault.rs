use crate::{
    arch::{self, memory::PAGING_LEVELS},
    interrupts::InterruptReturnType,
    memory::addresses::*,
    proc::{ProcessData, kill_process, namespaces::memory_namespace::MemoryNamespace, signal::signal_return_fn},
};
use std::{
    println, printlnc,
    sync::arc::Arc,
    time::{Instant, UsDuration},
};

use crate::{interrupts::InterruptProcessorState, memory};

#[derive(Debug)]
#[allow(dead_code)] //not actually dead, is used in println
struct PageFaultErrorCode {
    protection_violation: bool,
    caused_by_write: bool,
    user_mode: bool,
    malformed_table: bool,
    instruction_fetch: bool,
}

impl From<u64> for PageFaultErrorCode {
    fn from(value: u64) -> Self {
        Self {
            protection_violation: value & (1 << 0) != 0,
            caused_by_write: value & (1 << 1) != 0,
            user_mode: value & (1 << 2) != 0,
            malformed_table: value & (1 << 3) != 0,
            instruction_fetch: value & (1 << 4) != 0,
        }
    }
}

pub extern "C" fn page_fault(
    cpu_data: &mut InterruptProcessorState,
    proc_data: Option<&Arc<ProcessData>>,
) -> InterruptReturnType {
    let page_fault_addr: u64;
    unsafe {
        core::arch::asm!("mov {}, cr2", out(reg) page_fault_addr);
    }

    if cpu_data.interrupt_frame.rip >= core::ptr::addr_of!(crate::memory::probe_functions_start) as u64
        && cpu_data.interrupt_frame.rip < core::ptr::addr_of!(crate::memory::probe_functions_end) as u64 + 0x1000
    {
        println!(level:warn, "Page fault at a probe function, returning failure");
        cpu_data.interrupt_frame.rip = crate::memory::probe_fail as *const () as u64;
        return InterruptReturnType::Normal;
    }

    let page_fault_code = PageFaultErrorCode::from(cpu_data.err_code);

    if let Some(proc_data) = proc_data {
        debug_assert!(
            page_fault_code.user_mode,
            "Page fault in kernel mode for process {:?}",
            proc_data.pid()
        );
        user_page_fault(cpu_data, proc_data, page_fault_addr, page_fault_code)
    } else {
        debug_assert!(!page_fault_code.user_mode, "Page fault in user mode with no process data");
        fatal_page_fault(cpu_data, page_fault_addr)
    }
}

fn fatal_page_fault(cpu_data: &InterruptProcessorState, page_fault_addr: u64) -> ! {
    println!("cpu_data ptr: {:X}", cpu_data as *const InterruptProcessorState as usize);
    printlnc!(level:error,
        (0, 0, 255),
        "EXCEPTION: PAGE FAULT at {:X}. error code: {:#X?}\nproc state: {:#X?}, rip: {:?}",
        page_fault_addr,
        PageFaultErrorCode::from(cpu_data.err_code),
        cpu_data,
        cpu_data.interrupt_frame.rip,
    );

    for level in (1..=PAGING_LEVELS).rev() {
        let entry = memory::get_page_table_entry_at_level(arch::memory::current_root(), VirtAddr(page_fault_addr), level, false);
        if let Some(entry) = entry {
            printlnc!(level:error, (255, 0, 0), "Level {} entry: {:#X?}", level, entry);
        } else {
            printlnc!(level:error, (255, 0, 0), "Level {} entry: None", level);
            break;
        }
    }
    unsafe {
        loop {
            core::arch::asm!("hlt");
        }
    }
}

fn user_page_fault(
    cpu_data: &mut InterruptProcessorState,
    proc_data: &Arc<ProcessData>,
    page_fault_addr: u64,
    error_code: PageFaultErrorCode,
) -> InterruptReturnType {
    let page_fault_start_time = Instant::now();

    if page_fault_addr == signal_return_fn as *const () as u64 {
        let success = signal_return_fn(cpu_data);
        if success {
            return InterruptReturnType::Normal;
        } else {
            println!(level:error, "Failed to return from signal handler for process {:?}", proc_data.pid());
            kill_process(proc_data.pid(), 0xDEAD);
            return InterruptReturnType::ForceReschedule;
        }
    }

    let proc_mut = proc_data.get_mutable();
    let namespaces = proc_mut.get_namespaces();
    let mem_namespace = namespaces
        .get_namespace::<MemoryNamespace>(0)
        .expect("Process should always have a memory namespace");

    let handled = mem_namespace.handle_page_fault(
        VirtAddr(page_fault_addr),
        error_code.caused_by_write,
        error_code.instruction_fetch,
        true,
    );

    //assume interrupts won't happen :3
    let page_fault_duration = Instant::now() - page_fault_start_time;
    let page_fault_duration_us = page_fault_duration.as_micros();
    proc_data.add_cpu_time_kernelspace(UsDuration::from_micros(page_fault_duration_us as i64));

    if handled {
        return InterruptReturnType::Normal;
    }

    //print details about the page fault
    printlnc!(level:warn, (255, 255, 0), "User page fault at {:X}. error code: {:#X?}\nproc state: {:#X?}, rip: {:X?}",
        page_fault_addr,
        error_code,
        cpu_data,
        cpu_data.interrupt_frame.rip,
    );
    drop(proc_mut);

    kill_process(proc_data.pid(), 0xDEAD);
    InterruptReturnType::ForceReschedule
}
