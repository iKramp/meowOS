use core::{
    cell::{Cell, UnsafeCell},
    ops::{Deref, DerefMut},
    pin::Pin,
    sync::atomic::{AtomicU16, Ordering::*},
    task::{Context, Poll},
};

use super::no_int_spinlock::NoIntSpinlock;
use crate::{
    error::KernelError,
    ffi_future::{self, TaskContinuationMode},
    kerror, kerror_unwrapped, lock_w_info,
};
use alloc::boxed::Box;

#[derive(Debug)]
pub struct AsyncRWlock<T: ?Sized> {
    state: AtomicU16,
    wakers: NoIntSpinlock<Option<Box<WakerNode>>>,
    data: UnsafeCell<T>,
}

unsafe impl<T: ?Sized + Send> Send for AsyncRWlock<T> {}
unsafe impl<T: ?Sized + Send> Sync for AsyncRWlock<T> {}

pub struct AsyncRWLockModeRead;
pub struct AsyncRWLockModeWrite;

pub struct AsyncRWlockGuard<'a, T: ?Sized + 'a, M> {
    lock: &'a AsyncRWlock<T>,
    marker: core::marker::PhantomData<M>,
}
unsafe impl<T: ?Sized, M> Send for AsyncRWlockGuard<'_, T, M> {}
unsafe impl<T: ?Sized + Sync, M> Sync for AsyncRWlockGuard<'_, T, M> {}

// Standard futures
struct AsyncRWLockFuture<'a, T: ?Sized + 'a, M> {
    lock: &'a AsyncRWlock<T>,
    marker: core::marker::PhantomData<M>,
}

//for getting write lock: Sets highest bit to indicate writing is requested
struct AsyncRWLockWriteWaitBeforeSetFuture<'a, T: ?Sized + 'a> {
    lock: &'a AsyncRWlock<T>,
}

//for getting write lock: Waits for all readers to finish
struct AsyncRWLockWriteWaitAfterSetFuture<'a, T: ?Sized + 'a> {
    upgrading: bool,
    lock: &'a AsyncRWlock<T>,
}

// Continuation-aware futures
struct AsyncRWLockFutureReadContinue<'a, T: ?Sized + 'a> {
    lock: &'a AsyncRWlock<T>,
    error: Cell<Option<KernelError>>,
    continue_on_error: bool,
}

struct AsyncRWLockFutureWriteBeforeContinue<'a, T: ?Sized + 'a> {
    lock: &'a AsyncRWlock<T>,
    error: Cell<Option<KernelError>>,
    continue_on_error: bool,
}

struct AsyncRWLockFutureWriteAfterContinue<'a, T: ?Sized + 'a> {
    upgrading: bool,
    lock: &'a AsyncRWlock<T>,
    error: Cell<Option<KernelError>>,
    continue_on_error: bool,
}

#[derive(Debug)]
struct WakerNode {
    waker: core::task::Waker,
    next: Option<Box<WakerNode>>,
}

impl<T> AsyncRWlock<T> {
    pub const fn new(t: T) -> Self {
        Self {
            state: AtomicU16::new(0),
            data: UnsafeCell::new(t),
            wakers: NoIntSpinlock::new(None),
        }
    }
}

impl<T> AsyncRWlock<T> {
    #[allow(private_interfaces)] //caller doesn't need to know about Read
    pub async fn lock_read(&self) -> Result<AsyncRWlockGuard<'_, T, AsyncRWLockModeRead>, KernelError> {
        AsyncRWLockFuture {
            lock: self,
            marker: core::marker::PhantomData::<AsyncRWLockModeRead>,
        }
        .await
    }

    #[allow(private_interfaces)] //caller doesn't need to know about Write
    pub async fn lock_write(&self) -> Result<AsyncRWlockGuard<'_, T, AsyncRWLockModeWrite>, KernelError> {
        AsyncRWLockWriteWaitBeforeSetFuture { lock: self }.await?;
        AsyncRWLockWriteWaitAfterSetFuture {
            lock: self,
            upgrading: false,
        }
        .await
    }

    /// Always returns a read guard. May return an error in the tuple if the task was killed/interrupted.
    #[allow(private_interfaces)]
    pub async fn lock_read_continue_on_error(&self) -> (AsyncRWlockGuard<'_, T, AsyncRWLockModeRead>, Option<KernelError>) {
        let (guard, err) = AsyncRWLockFutureReadContinue {
            lock: self,
            error: Cell::new(None),
            continue_on_error: true,
        }
        .await;
        match guard {
            Some(g) => (g, err),
            None => panic!("read lock future should always return a guard when continue_on_error is true"),
        }
    }

    /// Always returns a write guard. May return an error in the tuple if the task was killed/interrupted.
    #[allow(private_interfaces)]
    pub async fn lock_write_continue_on_error(&self) -> (AsyncRWlockGuard<'_, T, AsyncRWLockModeWrite>, Option<KernelError>) {
        let (guard, err) = AsyncRWLockFutureWriteBeforeContinue {
            lock: self,
            error: Cell::new(None),
            continue_on_error: true,
        }
        .await;
        match guard {
            Some(g) => {
                let (_, err2) = AsyncRWLockFutureWriteAfterContinue {
                    lock: g.lock,
                    upgrading: false,
                    error: Cell::new(err), // Carry forward previous error if any
                    continue_on_error: true,
                }
                .await;
                (g, err2)
            }
            None => panic!("write lock future should always return a guard when continue_on_error is true"),
        }
    }

    ///# Safety
    ///Only to be used for read only data within the struct
    pub unsafe fn get_read_reference(&self) -> &T {
        unsafe { &*self.data.get() }
    }
}

impl<'a, T: 'a> AsyncRWlockGuard<'a, T, AsyncRWLockModeRead> {
    pub async fn upgrade_to_write(self) -> Result<AsyncRWlockGuard<'a, T, AsyncRWLockModeWrite>, KernelError> {
        let lock = &self.lock;
        AsyncRWLockWriteWaitBeforeSetFuture { lock }.await?;
        AsyncRWLockWriteWaitAfterSetFuture { lock, upgrading: true }.await
        //self is dropped here, releasing the read lock
    }

    /// Always returns a write guard. May return an error in the tuple if the task was killed/interrupted.
    pub async fn upgrade_to_write_continue_on_error(
        self,
    ) -> (AsyncRWlockGuard<'a, T, AsyncRWLockModeWrite>, Option<KernelError>) {
        let lock = &self.lock;
        let (guard, err) = AsyncRWLockFutureWriteBeforeContinue {
            lock,
            error: Cell::new(None),
            continue_on_error: true,
        }
        .await;
        match guard {
            Some(g) => {
                let (_, err2) = AsyncRWLockFutureWriteAfterContinue {
                    lock: g.lock,
                    upgrading: true,
                    error: Cell::new(err),
                    continue_on_error: true,
                }
                .await;
                // self is dropped here, releasing the read lock
                (g, err2)
            }
            None => panic!("upgrade lock future should always return a guard when continue_on_error is true"),
        }
    }
}

impl<'a, T: 'a> AsyncRWlockGuard<'a, T, AsyncRWLockModeWrite> {
    pub fn downgrade_to_read(self) -> AsyncRWlockGuard<'a, T, AsyncRWLockModeRead> {
        //guaranteed to be the only writer and no readers
        let guard = AsyncRWlockGuard {
            lock: self.lock,
            marker: core::marker::PhantomData,
        };
        self.lock.state.store(1, SeqCst);
        wake_all_tasks(self.lock);
        core::mem::forget(self); //don't try to drop
        guard
    }
}

// --- Standard Future Implementations ---

impl<'a, T: 'a> Future for AsyncRWLockFuture<'a, T, AsyncRWLockModeRead> {
    type Output = Result<AsyncRWlockGuard<'a, T, AsyncRWLockModeRead>, KernelError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let task_cont_mode = ffi_future::get_continuation_mode();
        if task_cont_mode == TaskContinuationMode::ProcKilled {
            ffi_future::set_continuation_mode(TaskContinuationMode::Continue);
            return Poll::Ready(kerror!(ProcKilled));
        }
        if task_cont_mode == TaskContinuationMode::Interrupted {
            ffi_future::set_continuation_mode(TaskContinuationMode::Continue);
            return Poll::Ready(kerror!(Interrupted));
        }

        let state = self.lock.state.load(Relaxed);
        if (state & 0x8000) != 0 {
            //write locked
            wait(self.lock, cx);
            return Poll::Pending;
        }
        if self.lock.state.compare_exchange(state, state + 1, Acquire, Relaxed).is_ok() {
            Poll::Ready(Ok(AsyncRWlockGuard {
                lock: self.lock,
                marker: core::marker::PhantomData,
            }))
        } else {
            wait(self.lock, cx);
            Poll::Pending
        }
    }
}

impl<'a, T: 'a> Future for AsyncRWLockWriteWaitBeforeSetFuture<'a, T> {
    type Output = Result<(), KernelError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let task_cont_mode = ffi_future::get_continuation_mode();
        if task_cont_mode == TaskContinuationMode::ProcKilled {
            ffi_future::set_continuation_mode(TaskContinuationMode::Continue);
            return Poll::Ready(kerror!(ProcKilled));
        }
        if task_cont_mode == TaskContinuationMode::Interrupted {
            ffi_future::set_continuation_mode(TaskContinuationMode::Continue);
            return Poll::Ready(kerror!(Interrupted));
        }
        loop {
            let current = self.lock.state.load(Relaxed);
            if current & 0x8000 == 0x8000 {
                //locked
                wait(self.lock, cx);
                return Poll::Pending;
            }

            let new = current | 0x8000;
            let success = self.lock.state.compare_exchange(current, new, Acquire, Relaxed);
            if success.is_ok() {
                return Poll::Ready(Ok(()));
            }
        }
    }
}

//upgrading means a read guard must be released after this guard is returned and before it is used
//
//Highest bit was already set, now only waiting for all readers to finish
//When aborting, clear highest bit
impl<'a, T: 'a> Future for AsyncRWLockWriteWaitAfterSetFuture<'a, T> {
    type Output = Result<AsyncRWlockGuard<'a, T, AsyncRWLockModeWrite>, KernelError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let task_cont_mode = ffi_future::get_continuation_mode();
        if task_cont_mode == TaskContinuationMode::ProcKilled {
            ffi_future::set_continuation_mode(TaskContinuationMode::Continue);
            self.lock.state.fetch_and(0x7FFF, Release);
            return Poll::Ready(kerror!(ProcKilled));
        }
        if task_cont_mode == TaskContinuationMode::Interrupted {
            ffi_future::set_continuation_mode(TaskContinuationMode::Continue);
            self.lock.state.fetch_and(0x7FFF, Release);
            return Poll::Ready(kerror!(Interrupted));
        }

        let target = if self.upgrading { 0x8001 } else { 0x8000 };

        if self.lock.state.load(Acquire) != target {
            wait(self.lock, cx);
            Poll::Pending
        } else {
            Poll::Ready(Ok(AsyncRWlockGuard {
                lock: self.lock,
                marker: core::marker::PhantomData,
            }))
        }
    }
}

// --- Continuation-Aware Future Implementations ---

impl<'a, T: 'a> Future for AsyncRWLockFutureReadContinue<'a, T> {
    type Output = (Option<AsyncRWlockGuard<'a, T, AsyncRWLockModeRead>>, Option<KernelError>);

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let task_cont_mode = ffi_future::get_continuation_mode();
        if task_cont_mode == TaskContinuationMode::ProcKilled {
            ffi_future::set_continuation_mode(TaskContinuationMode::Continue);
            if self.continue_on_error {
                self.error.set(Some(kerror_unwrapped!(ProcKilled)));
            } else {
                return Poll::Ready((None, Some(kerror_unwrapped!(ProcKilled))));
            }
        }
        if task_cont_mode == TaskContinuationMode::Interrupted {
            ffi_future::set_continuation_mode(TaskContinuationMode::Continue);
            if self.continue_on_error {
                self.error.set(Some(kerror_unwrapped!(Interrupted)));
            } else {
                return Poll::Ready((None, Some(kerror_unwrapped!(Interrupted))));
            }
        }

        let state = self.lock.state.load(Relaxed);
        if (state & 0x8000) != 0 {
            wait(self.lock, cx);
            return Poll::Pending;
        }
        if self.lock.state.compare_exchange(state, state + 1, Acquire, Relaxed).is_ok() {
            Poll::Ready((
                Some(AsyncRWlockGuard {
                    lock: self.lock,
                    marker: core::marker::PhantomData,
                }),
                self.error.take(),
            ))
        } else {
            wait(self.lock, cx);
            Poll::Pending
        }
    }
}

impl<'a, T: 'a> Future for AsyncRWLockFutureWriteBeforeContinue<'a, T> {
    type Output = (Option<AsyncRWlockGuard<'a, T, AsyncRWLockModeWrite>>, Option<KernelError>);

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let task_cont_mode = ffi_future::get_continuation_mode();
        if task_cont_mode == TaskContinuationMode::ProcKilled {
            ffi_future::set_continuation_mode(TaskContinuationMode::Continue);
            if self.continue_on_error {
                self.error.set(Some(kerror_unwrapped!(ProcKilled)));
            } else {
                return Poll::Ready((None, Some(kerror_unwrapped!(ProcKilled))));
            }
        }
        if task_cont_mode == TaskContinuationMode::Interrupted {
            ffi_future::set_continuation_mode(TaskContinuationMode::Continue);
            if self.continue_on_error {
                self.error.set(Some(kerror_unwrapped!(Interrupted)));
            } else {
                return Poll::Ready((None, Some(kerror_unwrapped!(Interrupted))));
            }
        }

        loop {
            let current = self.lock.state.load(Relaxed);
            if current & 0x8000 == 0x8000 {
                wait(self.lock, cx);
                return Poll::Pending;
            }

            let new = current | 0x8000;
            let success = self.lock.state.compare_exchange(current, new, Acquire, Relaxed);
            if success.is_ok() {
                return Poll::Ready((
                    Some(AsyncRWlockGuard {
                        lock: self.lock,
                        marker: core::marker::PhantomData::<AsyncRWLockModeWrite>,
                    }),
                    self.error.take(),
                ));
            }
        }
    }
}

impl<'a, T: 'a> Future for AsyncRWLockFutureWriteAfterContinue<'a, T> {
    type Output = (Option<AsyncRWlockGuard<'a, T, AsyncRWLockModeWrite>>, Option<KernelError>);

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let task_cont_mode = ffi_future::get_continuation_mode();
        if task_cont_mode == TaskContinuationMode::ProcKilled {
            ffi_future::set_continuation_mode(TaskContinuationMode::Continue);
            if self.continue_on_error {
                self.lock.state.fetch_and(0x7FFF, Release);
                self.error.set(Some(kerror_unwrapped!(ProcKilled)));
            } else {
                self.lock.state.fetch_and(0x7FFF, Release);
                return Poll::Ready((None, Some(kerror_unwrapped!(ProcKilled))));
            }
        }
        if task_cont_mode == TaskContinuationMode::Interrupted {
            ffi_future::set_continuation_mode(TaskContinuationMode::Continue);
            if self.continue_on_error {
                self.lock.state.fetch_and(0x7FFF, Release);
                self.error.set(Some(kerror_unwrapped!(Interrupted)));
            } else {
                self.lock.state.fetch_and(0x7FFF, Release);
                return Poll::Ready((None, Some(kerror_unwrapped!(Interrupted))));
            }
        }

        let target = if self.upgrading { 0x8001 } else { 0x8000 };

        if self.lock.state.load(Acquire) != target {
            wait(self.lock, cx);
            Poll::Pending
        } else {
            Poll::Ready((
                Some(AsyncRWlockGuard {
                    lock: self.lock,
                    marker: core::marker::PhantomData::<AsyncRWLockModeWrite>,
                }),
                self.error.take(),
            ))
        }
    }
}

fn wait<T>(lock: &AsyncRWlock<T>, cx: &mut Context<'_>) {
    let lock_info = unsafe { super::lock_info::GET_LOCK_INFO() };
    if !lock_info.is_blocking_task() {
        //waking executor
        let mut wakers = lock_w_info!(lock.wakers);
        let new_node = Box::new(WakerNode {
            waker: cx.waker().clone(),
            next: wakers.take(),
        });
        *wakers = Some(new_node);
    }
}

impl<T: ?Sized, M> Drop for AsyncRWlockGuard<'_, T, M> {
    fn drop(&mut self) {
        let current_state = self.lock.state.load(Relaxed);
        if current_state == 0x8000 {
            //was write locked
            self.lock.state.store(0, Release);
        } else {
            //was read locked
            self.lock.state.fetch_sub(1, Release);
            if self.lock.state.load(Relaxed) != 0 {
                //other readers still exist
                return;
            }
        }

        //wake 1 waiting task
        wake_all_tasks(self.lock);
    }
}

fn wake_all_tasks<T: ?Sized>(lock: &AsyncRWlock<T>) {
    let mut wakers = lock_w_info!(lock.wakers);
    while let Some(node) = wakers.take() {
        if let Some(next_node) = node.next {
            *wakers = Some(next_node);
        }
        node.waker.wake();
    }
}

impl<T: ?Sized> DerefMut for AsyncRWlockGuard<'_, T, AsyncRWLockModeWrite> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T: ?Sized, M> Deref for AsyncRWlockGuard<'_, T, M> {
    type Target = T;

    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}
