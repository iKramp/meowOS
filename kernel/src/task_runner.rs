use core::{
    future::Future as StdFuture,
    pin::Pin,
    sync::atomic::{AtomicBool, AtomicU64},
    task::{Context, Poll as StdPoll},
};
use std::{
    alloc::collections::BTreeMap,
    boxed::Box,
    ffi_future::{
        TaskContinuationMode,
        future::{Future, Poll},
        wake::*,
    },
    lock_w_info, println,
    sync::{arc::Arc, no_int_spinlock::NoIntSpinlock, rw_lock::RWSpinlock},
    time::{Instant, UsDuration},
    vec::Vec,
    w_lock_w_info,
};

use crate::{
    acpi::cpu_locals::CpuLocals,
    arch,
    proc::{self, Pid, ProcessData, get_proc},
};

static REPEATING_TASKS: RWSpinlock<Vec<Box<dyn Fn() + Send>>> = RWSpinlock::new(Vec::new());

pub fn add_repeating_task(task: Box<dyn Fn() + Send>) {
    let mut tasks = w_lock_w_info!(REPEATING_TASKS);
    tasks.push(task);
}

pub fn run_repeating_tasks() {
    let tasks = w_lock_w_info!(REPEATING_TASKS);
    for task in tasks.iter() {
        task();
    }
}

pub fn has_tasks_to_process() -> bool {
    let locals = CpuLocals::get();
    locals
        .async_task_data
        .has_tasks_to_process
        .load(core::sync::atomic::Ordering::Acquire)
}

pub fn block_task<T>(task: Future<T>) -> T {
    let mut locals = CpuLocals::get_mut();
    locals.lock_info.blocking_task();
    drop(locals);
    let data = loop {
        match unsafe { (task.poll_fn)(task.data, Waker::noop()) } {
            Poll::Ready(data) => break data,
            Poll::Pending => {}
        }
    };
    locals = CpuLocals::get_mut();
    locals.lock_info.unblocking_task();
    data
}

//probably won't change return type, tasks should modify process state or other things themselves (through
//a pointer)
pub type AsyncTask<'a> = Future<'a, ()>;
struct AsyncTaskWrapper<'a> {
    task: AsyncTask<'a>,
    proc_id: Option<Pid>,
    id: u64,
    times_polled: u64,
}

impl core::fmt::Debug for AsyncTaskWrapper<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FfiSafeAsyncTaskInternal")
            .field("proc_id", &self.proc_id)
            .field("id", &self.id)
            .finish()
    }
}

impl core::cmp::PartialEq for AsyncTaskWrapper<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl core::cmp::Eq for AsyncTaskWrapper<'_> {}

impl core::cmp::PartialOrd for AsyncTaskWrapper<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl core::cmp::Ord for AsyncTaskWrapper<'_> {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.id.cmp(&other.id)
    }
}

pub struct AsyncTaskData {
    task_id_counter: AtomicU64,
    task_list: NoIntSpinlock<BTreeMap<u64, AsyncTaskWrapper<'static>>>,
    tasks_to_wake: NoIntSpinlock<Vec<u64>>,
    waiting_tasks: NoIntSpinlock<BTreeMap<u64, AsyncTaskWrapper<'static>>>,
    process_killed_tasks: NoIntSpinlock<BTreeMap<u64, AsyncTaskWrapper<'static>>>,
    interrupted_tasks: NoIntSpinlock<BTreeMap<u64, AsyncTaskWrapper<'static>>>,
    has_tasks_to_process: AtomicBool,
}

impl AsyncTaskData {
    pub const fn new() -> Self {
        Self {
            task_id_counter: AtomicU64::new(0),
            task_list: NoIntSpinlock::new(BTreeMap::new()),
            tasks_to_wake: NoIntSpinlock::new(Vec::new()),
            waiting_tasks: NoIntSpinlock::new(BTreeMap::new()),
            process_killed_tasks: NoIntSpinlock::new(BTreeMap::new()),
            interrupted_tasks: NoIntSpinlock::new(BTreeMap::new()),
            has_tasks_to_process: AtomicBool::new(false),
        }
    }
}

pub fn yield_now() -> YieldOnce {
    YieldOnce { yielded: false }
}

pub struct YieldOnce {
    yielded: bool,
}

impl StdFuture for YieldOnce {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> StdPoll<Self::Output> {
        let mut locals = CpuLocals::get_mut();
        //ack, for debug purposes, but don't do anything with it. Yield once
        if locals.async_task_continue_mode == TaskContinuationMode::Interrupted {
            locals.async_task_continue_mode = TaskContinuationMode::Continue;
        }
        if locals.async_task_continue_mode == TaskContinuationMode::ProcKilled {
            locals.async_task_continue_mode = TaskContinuationMode::Continue;
        }
        drop(locals);

        if self.yielded {
            StdPoll::Ready(())
        } else {
            self.yielded = true;
            cx.waker().wake_by_ref();
            StdPoll::Pending
        }
    }
}

#[repr(C)]
pub enum PidOption {
    None,
    Some(Pid),
}

pub extern "C" fn add_task(task: AsyncTask<'static>, pid: PidOption) {
    let locals = CpuLocals::get();

    let id = locals
        .async_task_data
        .task_id_counter
        .fetch_add(1, core::sync::atomic::Ordering::AcqRel);

    let pid = match pid {
        PidOption::None => None,
        PidOption::Some(pid) => Some(pid),
    };

    let internal = AsyncTaskWrapper {
        task,
        proc_id: pid,
        id,
        times_polled: 0,
    };

    let mut task_list = lock_w_info!(locals.async_task_data.task_list);
    task_list.insert(id, internal);

    if let Some(pid) = pid {
        if let Some(proc) = get_proc(pid) {
            proc.get_mutable().add_async_task(id);
        }
    }
}

pub fn wake_task(task_id: u64, apic_id: u8) {
    assert_eq!(apic_id, 0); //this code is very broken lmao, cpu locals aren't in an array
    let locals = CpuLocals::get();
    let locals_start = locals.self_addr.0 - (locals.apic_id as u64 * core::mem::size_of::<CpuLocals>() as u64);
    let target_locals = locals_start + (apic_id as u64 * core::mem::size_of::<CpuLocals>() as u64);
    let locals = unsafe { &mut *(target_locals as *mut CpuLocals) };

    let mut to_wake = lock_w_info!(locals.async_task_data.tasks_to_wake);
    to_wake.push(task_id);
    locals
        .async_task_data
        .has_tasks_to_process
        .store(true, core::sync::atomic::Ordering::Release);
}

fn sleep_task(task: AsyncTaskWrapper<'static>) {
    let locals = CpuLocals::get();
    let mut waiting_lock = lock_w_info!(locals.async_task_data.waiting_tasks);
    waiting_lock.insert(task.id, task);
    drop(waiting_lock);
    drop(locals);
}

fn wake_tasks_in_list(locals: &mut CpuLocals) {
    let mut wake_lock = lock_w_info!(locals.async_task_data.tasks_to_wake);
    let to_wake = core::mem::take(&mut *wake_lock);
    drop(wake_lock);

    if !to_wake.is_empty() {
        let mut task_list = lock_w_info!(locals.async_task_data.task_list);
        let mut waiting_lock = lock_w_info!(locals.async_task_data.waiting_tasks);
        for task_id in to_wake {
            if let Some(task) = waiting_lock.remove(&task_id) {
                task_list.insert(task_id, task);
            } else {
                println!(level:warn, "Tried to wake non-existing async task {}", task_id);
            }
        }
        drop(waiting_lock);
        drop(task_list);
    }
}

//moves task to the specified list. This effectively wakes the task
//A task may be moved Waiting/Active -> Interrupted -> Killed (or waiting/active directly to killed)
pub fn interrupt_task(task_id: u64, killed: bool) {
    let locals = CpuLocals::get();
    let lists = [
        &locals.async_task_data.task_list,
        &locals.async_task_data.waiting_tasks,
        &locals.async_task_data.interrupted_tasks,
        &locals.async_task_data.process_killed_tasks,
    ];

    let lists_to_check = if killed { &lists[..3] } else { &lists[..2] };

    for list in lists_to_check {
        let mut list_lock = lock_w_info!(list);
        if let Some(task) = list_lock.remove(&task_id) {
            drop(list_lock);
            let target_list = if killed {
                &locals.async_task_data.process_killed_tasks
            } else {
                &locals.async_task_data.interrupted_tasks
            };
            let mut target_lock = lock_w_info!(target_list);
            target_lock.insert(task_id, task);
            drop(target_lock);
            locals
                .async_task_data
                .has_tasks_to_process
                .store(true, core::sync::atomic::Ordering::Release);
            return;
        }
    }
}

pub fn process_tasks() {
    let mut locals = CpuLocals::get_mut();
    locals
        .async_task_data
        .has_tasks_to_process
        .store(false, core::sync::atomic::Ordering::Release);
    wake_tasks_in_list(&mut locals);
    drop(locals);

    unsafe { CpuLocals::get_lock_info().assert_no_locks() };

    process_task_list(TaskContinuationMode::Continue);
    process_task_list(TaskContinuationMode::ProcKilled);
    process_task_list(TaskContinuationMode::Interrupted);
}

pub fn process_task_list(list: TaskContinuationMode) {
    loop {
        let locals = CpuLocals::get_mut();
        // let mut task_list = lock_w_info!(locals.async_task_data.task_list);
        let mut task_list = match list {
            TaskContinuationMode::Continue => lock_w_info!(locals.async_task_data.task_list),
            TaskContinuationMode::ProcKilled => lock_w_info!(locals.async_task_data.process_killed_tasks),
            TaskContinuationMode::Interrupted => lock_w_info!(locals.async_task_data.interrupted_tasks),
        };
        let Some(mut task) = task_list.pop_first() else {
            break;
        };
        drop(task_list);

        let new_pid = task.1.proc_id;
        let proc;
        if let Some(pid) = new_pid {
            let tmp_proc = proc::get_proc(pid);
            if tmp_proc.is_none() {
                task.1.proc_id = None;
                lock_w_info!(locals.async_task_data.process_killed_tasks).insert(task.0, task.1);
                continue; //current task is removed because its process was killed
            }
            proc = tmp_proc;
        } else {
            proc = None;
        }
        drop(locals);
        switch_mem_tree(&mut None, proc.as_ref());
        let task_process_start = Instant::now();
        process_single_task(task.1, list);
        let task_process_end = Instant::now();

        if let Some(proc) = proc {
            let cpu_time = task_process_end.duration_since(task_process_start);
            let cpu_time_us = cpu_time.as_micros() as i64;
            let cpu_time = UsDuration::from_micros(cpu_time_us);
            proc.add_cpu_time_kernelspace(cpu_time);
        }
    }
}

extern "C" fn w_clone(this_data: *const ()) -> RawWaker {
    let data = unsafe { &*(this_data as *mut WakerData) };
    let cloned = WakerData {
        apic_id: data.apic_id,
        task_id: data.task_id,
    };
    ros_raw_waker(Box::new(cloned))
}
extern "C" fn w_wake(this_data: *const ()) {
    let data = unsafe { Box::from_raw(this_data as *mut WakerData) };
    wake_task(data.task_id, data.apic_id);
}
extern "C" fn w_wake_by_ref(this_data: *const ()) {
    let data = unsafe { &*(this_data as *const WakerData) };
    wake_task(data.task_id, data.apic_id);
}
extern "C" fn w_drop(this_data: *const ()) {
    let _data = unsafe { Box::from_raw(this_data as *mut WakerData) };
}

struct WakerData {
    apic_id: u8,
    task_id: u64,
}

fn ros_raw_waker(data: Box<WakerData>) -> RawWaker {
    let ptr = Box::into_raw(data) as *const ();
    static VTABLE: RawWakerVTable = RawWakerVTable::new(w_clone, w_wake, w_wake_by_ref, w_drop);
    RawWaker::new(ptr, &VTABLE)
}
fn ros_waker(data: Box<WakerData>) -> Waker {
    unsafe { Waker::from_raw(ros_raw_waker(data)) }
}

fn process_single_task(mut task: AsyncTaskWrapper<'static>, cont_mode: TaskContinuationMode) {
    let mut locals = CpuLocals::get_mut();
    let apic_id = locals.apic_id;
    locals.current_async_task_id = Some(task.id);
    if task.times_polled > 0 {
        locals.async_task_continue_mode = cont_mode;
    } else {
        //task likely can't ack the continuation mode on the first poll
        locals.async_task_continue_mode = TaskContinuationMode::Continue;
    }
    drop(locals);

    let waker_data = Box::new(WakerData {
        apic_id,
        task_id: task.id,
    });
    let result = unsafe { (task.task.poll_fn)(task.task.data, &ros_waker(waker_data)) };

    task.times_polled += 1;

    #[cfg(debug_assertions)]
    {
        let locals = CpuLocals::get();
        assert!(
            locals.async_task_continue_mode == TaskContinuationMode::Continue,
            "async task did not ack the continuation mode"
        );
    }

    match result {
        Poll::Pending => {
            sleep_task(task);
        }
        Poll::Ready(_) => {
            if let Some(pid) = task.proc_id {
                if let Some(proc) = get_proc(pid) {
                    proc.get_mutable().remove_async_task(task.id);
                }
            }
        }
    }
}

fn switch_mem_tree<'a>(old_proc: &mut Option<&'a Arc<ProcessData>>, new_proc: Option<&'a Arc<ProcessData>>) {
    if let Some(new) = new_proc {
        let addr = new.get().page_tree();
        arch::memory::set_page_tree_root(addr);
    } else {
        proc::switch_to_generic_mem_tree();
    }

    *old_proc = new_proc;
}
