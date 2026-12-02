use core::{
    fmt::Debug,
    sync::atomic::{AtomicBool, AtomicU64},
};
use std::{
    boxed::Box,
    lock_w_info,
    sync::no_int_spinlock::{NoIntSpinlock, NoIntSpinlockGuard},
    time::{AtomicDuration, Instant, UsDuration},
    vec::Vec,
};

use crate::{
    interrupts::InterruptProcessorState,
    memory::addresses::PhysAddr,
    proc::{
        ProcNamespaces, SCHEDULER,
        signal::{SignalData, SignalState},
        syscall::SyscallCpuState,
    },
    task_runner,
};

use super::Pid;

type ProcExitHook = Box<dyn FnOnce(u64, &ProcessData) + Send>;

///Describes the process metadata like memory mapping, open files, etc.
pub struct ProcessData {
    pid: Pid,
    sleeping: AtomicBool,
    killed: AtomicBool,
    is_32_bit: bool,
    page_tree_root: AtomicU64,
    cmdline: Box<str>,
    internal: NoIntSpinlock<ProcessDataMutable>,
    exit_hooks: NoIntSpinlock<Vec<ProcExitHook>>,
    //tracks the start time in absolute monotonic time. Time namespace may change the value returned
    //on syscalls
    proc_start_time: Instant,
    cpu_time_userspace: AtomicDuration,
    cpu_time_kernelspace: AtomicDuration,
}

impl Debug for ProcessData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessData")
            .field("pid", &self.pid)
            .field("sleeping", &self.sleeping)
            .field("is_32_bit", &self.is_32_bit)
            .field("page_tree_root", &self.page_tree_root)
            .field("cmdline", &self.cmdline)
            .field("internal", &self.internal)
            .field("proc_start_time", &self.proc_start_time)
            .finish()
    }
}

#[derive(Debug)]
pub struct ProcessDataMutable {
    cpu_state: CpuStateType,
    namespaces: ProcNamespaces,
    //maybe a namespace with signal handlers, configuration,...
    signal_state: SignalState,
    async_tasks: Vec<u64>, //ids of async tasks that belong to this process
}

impl ProcessDataMutable {
    pub fn get_namespaces(&self) -> &ProcNamespaces {
        &self.namespaces
    }

    pub(in crate::proc) fn get_namespaces_mut(&mut self) -> &mut ProcNamespaces {
        &mut self.namespaces
    }

    pub(super) fn get_signal_state(&self) -> &SignalState {
        &self.signal_state
    }

    pub(super) fn get_signal_state_mut(&mut self) -> &mut SignalState {
        &mut self.signal_state
    }

    pub fn add_async_task(&mut self, task_id: u64) {
        self.async_tasks.push(task_id);
    }

    pub fn remove_async_task(&mut self, task_id: u64) {
        if let Some(pos) = self.async_tasks.iter().position(|&id| id == task_id) {
            self.async_tasks.remove(pos);
        }
    }

    pub fn get_async_tasks(&self) -> &[u64] {
        &self.async_tasks
    }

    fn stop_all_async_tasks(&self, killed: bool) {
        for &task_id in self.async_tasks.iter() {
            task_runner::interrupt_task(task_id, killed);
        }
    }
}

#[derive(Debug)]
pub enum CpuStateType {
    Interrupt(InterruptProcessorState),
    Syscall(SyscallCpuState),
    None, //is currently running, was taken
}

impl CpuStateType {
    pub fn get_stack_pointer(&self) -> Option<u64> {
        match self {
            CpuStateType::Interrupt(state) => Some(state.get_stack_pointer()),
            CpuStateType::Syscall(state) => Some(state.get_stack_pointer()),
            CpuStateType::None => None,
        }
    }
}

pub enum StackCpuStateData<'a> {
    Interrupt(&'a InterruptProcessorState),
    Syscall(&'a SyscallCpuState),
}

impl ProcessData {
    pub(in crate::proc) fn new(
        pid: Pid,
        is_32_bit: bool,
        cmdline: Box<str>,
        cpu_state: CpuStateType,
        namespaces: ProcNamespaces,
    ) -> Self {
        let root = namespaces.memory_namespace.page_tree_root();
        Self {
            pid,
            sleeping: AtomicBool::new(false),
            killed: AtomicBool::new(false),
            is_32_bit,
            page_tree_root: AtomicU64::new(root.0),
            cmdline,
            internal: NoIntSpinlock::new(ProcessDataMutable {
                cpu_state,
                namespaces,
                signal_state: SignalState::new(),
                async_tasks: Vec::new(),
            }),
            exit_hooks: NoIntSpinlock::new(Vec::new()),
            proc_start_time: Instant::now(),
            cpu_time_userspace: AtomicDuration::new(UsDuration::from_micros(0)),
            cpu_time_kernelspace: AtomicDuration::new(UsDuration::from_micros(0)),
        }
    }

    pub fn get_mutable<'a>(&'a self) -> NoIntSpinlockGuard<'a, ProcessDataMutable> {
        lock_w_info!(self.internal)
    }

    pub fn call_kill_tasks(&self, exit_code: u64) {
        debug_assert!(
            !self.killed.load(core::sync::atomic::Ordering::Acquire),
            "exit hooks called on already killed process"
        );
        let mut hooks = lock_w_info!(self.exit_hooks);
        for hook in hooks.drain(..) {
            hook(exit_code, self);
        }
        let mutable = lock_w_info!(self.internal);
        mutable.stop_all_async_tasks(true);
        self.killed.store(true, core::sync::atomic::Ordering::Release);
    }

    pub fn is_killed(&self) -> bool {
        self.killed.load(core::sync::atomic::Ordering::Acquire)
    }

    pub fn add_exit_hook(&self, hook: Box<dyn FnOnce(u64, &ProcessData) + Send>) {
        let mut hooks = lock_w_info!(self.exit_hooks);
        hooks.push(hook);
    }

    pub fn set_legacy_syscall_return(&self, val: u64, err: u64) {
        let internal = &mut lock_w_info!(self.internal);
        if let CpuStateType::Syscall(syscall_state) = &mut internal.cpu_state {
            syscall_state.rax = val;
            syscall_state.rdx = err;
        } else {
            panic!("set syscall return from non-syscall context: kill process");
        }
    }

    pub fn set_syscall_return(&self, values: &[u64]) {
        let internal = &mut lock_w_info!(self.internal);
        if let CpuStateType::Syscall(syscall_state) = &mut internal.cpu_state {
            if values.len() > 10 {
                panic!("too many return values for syscall");
            }

            let args_ptr = &raw mut syscall_state.rdx;
            for (i, &val) in values.iter().enumerate() {
                unsafe {
                    core::ptr::write_volatile(args_ptr.add(i), val);
                }
            }
        } else {
            panic!("set syscall return from non-syscall context: kill process");
        }
    }

    pub fn set_cpu_data(&self, cpu_state: CpuStateType) {
        let internal = &mut lock_w_info!(self.internal);
        internal.cpu_state = cpu_state;
    }

    pub fn pid(&self) -> Pid {
        self.pid
    }

    pub fn page_tree(&self) -> PhysAddr {
        PhysAddr(self.page_tree_root.load(core::sync::atomic::Ordering::Acquire))
    }

    pub fn set_page_tree(&self, new_root: PhysAddr) {
        self.page_tree_root.store(new_root.0, core::sync::atomic::Ordering::Release);
    }

    pub fn take_cpu_state(&self) -> CpuStateType {
        let internal = &mut lock_w_info!(self.internal);
        core::mem::replace(&mut internal.cpu_state, CpuStateType::None)
    }

    pub fn set_sleeping(&self, sleeping: bool) {
        self.sleeping.store(sleeping, core::sync::atomic::Ordering::Release);
    }

    pub fn is_sleeping(&self) -> bool {
        self.sleeping.load(core::sync::atomic::Ordering::Acquire)
    }

    pub fn get_start_time(&self) -> Instant {
        self.proc_start_time
    }

    pub fn add_cpu_time_userspace(&self, duration: UsDuration) {
        self.cpu_time_userspace
            .fetch_add(duration, core::sync::atomic::Ordering::Relaxed);
    }

    pub fn add_cpu_time_kernelspace(&self, duration: UsDuration) {
        self.cpu_time_kernelspace
            .fetch_add(duration, core::sync::atomic::Ordering::Relaxed);
    }

    pub fn get_cpu_time_userspace(&self) -> UsDuration {
        self.cpu_time_userspace.load(core::sync::atomic::Ordering::Relaxed)
    }

    pub fn get_cpu_time_kernelspace(&self) -> UsDuration {
        self.cpu_time_kernelspace.load(core::sync::atomic::Ordering::Relaxed)
    }

    pub fn send_signal(&self, signal: SignalData) {
        let mut internal = lock_w_info!(self.internal);
        let signal_state = &mut internal.signal_state;
        signal_state.send_signal(signal, self.pid);

        internal.stop_all_async_tasks(false);

        //this handles only the special case of no tasks for process, only a pure sleep
        //Otherwise, the completion of the task will wake the process
        if internal.get_async_tasks().len() == 0 {
            drop(internal);
            unsafe { lock_w_info!(SCHEDULER).assume_init_mut().wake_proc(self.pid) };
        }
    }
}
