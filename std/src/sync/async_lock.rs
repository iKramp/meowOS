use core::{
    cell::{Cell, UnsafeCell},
    ops::{Deref, DerefMut},
    pin::Pin,
    sync::atomic::{AtomicU8, Ordering::*},
    task::{Context, Poll},
};

use alloc::boxed::Box;

use crate::{
    error::KernelError,
    ffi_future::{self, TaskContinuationMode},
    kerror_unwrapped, lock_w_info,
};

use super::no_int_spinlock::NoIntSpinlock;

#[derive(Debug)]
pub struct AsyncSpinlock<T: ?Sized> {
    state: AtomicU8,
    wakers: NoIntSpinlock<Option<Box<WakerNode>>>,
    data: UnsafeCell<T>,
}

unsafe impl<T: ?Sized + Send> Send for AsyncSpinlock<T> {}
unsafe impl<T: ?Sized + Send> Sync for AsyncSpinlock<T> {}

pub struct AsyncSpinlockGuard<'a, T: ?Sized + 'a> {
    lock: &'a AsyncSpinlock<T>,
}
unsafe impl<T: ?Sized> Send for AsyncSpinlockGuard<'_, T> {}
unsafe impl<T: ?Sized + Sync> Sync for AsyncSpinlockGuard<'_, T> {}

struct AsyncSpinLockFuture<'a, T: ?Sized + 'a> {
    lock: &'a AsyncSpinlock<T>,
    error: Cell<Option<KernelError>>,
    continue_on_error: bool,
}

#[derive(Debug)]
struct WakerNode {
    waker: core::task::Waker,
    next: Option<Box<WakerNode>>,
}

impl<T> AsyncSpinlock<T> {
    pub const fn new(t: T) -> Self {
        Self {
            state: AtomicU8::new(0),
            data: UnsafeCell::new(t),
            wakers: NoIntSpinlock::new(None),
        }
    }

    //always either returns a guard or an error
    pub async fn lock(&self) -> Result<AsyncSpinlockGuard<'_, T>, KernelError> {
        let (guard, err) = AsyncSpinLockFuture {
            lock: self,
            error: Cell::new(None),
            continue_on_error: false,
        }
        .await;

        match guard {
            Some(g) => Ok(g),
            None => Err(err.expect("lock future should always return an error if no guard is returned")),
        }
    }

    //always returns a guard, may also return an error
    pub async fn lock_continue_on_error(&self) -> (AsyncSpinlockGuard<'_, T>, Option<KernelError>) {
        let (guard, err) = AsyncSpinLockFuture {
            lock: self,
            error: Cell::new(None),
            continue_on_error: true,
        }
        .await;
        match guard {
            Some(g) => (g, err),
            None => panic!("lock future should always return a guard if continue_on_error is true"),
        }
    }

    ///function to get a poitner to read only data in T
    /// # Safety
    ///
    /// This is unsafe as the caller must ensure that data is never modified
    pub unsafe fn get_read_ptr(&self) -> &T {
        unsafe { &*self.data.get() }
    }
}

impl<'a, T: 'a> Future for AsyncSpinLockFuture<'a, T> {
    type Output = (Option<AsyncSpinlockGuard<'a, T>>, Option<KernelError>);

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let task_cont_mode = crate::ffi_future::get_continuation_mode();
        if task_cont_mode == crate::ffi_future::TaskContinuationMode::ProcKilled {
            ffi_future::set_continuation_mode(TaskContinuationMode::Continue);
            if self.continue_on_error {
                self.error.set(Some(kerror_unwrapped!(ProcKilled)));
            } else {
                return Poll::Ready((None, Some(kerror_unwrapped!(ProcKilled))));
            }
        }
        if task_cont_mode == crate::ffi_future::TaskContinuationMode::Interrupted {
            ffi_future::set_continuation_mode(TaskContinuationMode::Continue);
            if self.continue_on_error {
                self.error.set(Some(kerror_unwrapped!(Interrupted)));
            } else {
                return Poll::Ready((None, Some(kerror_unwrapped!(Interrupted))));
            }
        }

        if self.lock.state.compare_exchange(0, 1, Acquire, Relaxed).is_ok() {
            Poll::Ready((Some(AsyncSpinlockGuard { lock: self.lock }), self.error.take()))
        } else {
            let info = unsafe { super::lock_info::GET_LOCK_INFO() };
            if !info.is_blocking_task() {
                //waking executor
                let mut wakers = lock_w_info!(self.lock.wakers);
                let new_node = Box::new(WakerNode {
                    waker: cx.waker().clone(),
                    next: wakers.take(),
                });
                *wakers = Some(new_node);
            }
            Poll::Pending
        }
    }
}

impl<T: ?Sized> Drop for AsyncSpinlockGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.state.store(0, Release);
        //wake 1 waiting task
        let mut wakers = lock_w_info!(self.lock.wakers);
        if let Some(node) = wakers.take() {
            if let Some(next_node) = node.next {
                *wakers = Some(next_node);
            }
            node.waker.wake();
        }
    }
}

impl<T: ?Sized> DerefMut for AsyncSpinlockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T: ?Sized> Deref for AsyncSpinlockGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}
