use core::pin::Pin;
use core::task::{Poll, Waker};
use std::boxed::Box;
use std::error::KernelError;
use std::queue::DataQueueHead;
use std::sync::arc::Arc;
use std::sync::no_int_spinlock::NoIntSpinlock;
use std::sync::once_lock::OnceLock;
use std::{kerror, kerror_unwrapped, lock_w_info, println};

use uuid::Uuid;

use crate::acpi::cpu_locals;
use crate::memory::addresses::{PhysAddr, VirtAddr};
use crate::tty::{self, TTY};
use crate::vfs::file::FileHandleExtraData;
use crate::vfs::{DeviceId, FileReadResult, FileSystem, Inode, InodeExtraData, InodeIndex, InodeTypeAndPerms};

use super::{DirEntry, VfsAdapterTrait};

static PROC_ADAPTER: OnceLock<Arc<dyn FileSystem + Send>> = OnceLock::new();

#[derive(Debug)]
pub struct TtyAdapter {
    device_id: crate::vfs::DeviceId,
    device_details: crate::vfs::DeviceDetails,
    write_lock: NoIntSpinlock<()>,
}

impl TtyAdapter {
    pub fn get() -> Arc<dyn FileSystem + Send> {
        PROC_ADAPTER
            .get_or_init(|| {
                let device_details = crate::vfs::VFS_ADAPTER_DEVICE.allocate_device(&mut lock_w_info!(crate::vfs::VFS));
                println!("tty adapter created with device_id: {:?}", device_details.0);
                lock_w_info!(TTY).set_input_hook(Some(wake_tty_readers));
                Arc::new(Self {
                    device_id: device_details.0,
                    device_details: device_details.1,
                    write_lock: NoIntSpinlock::new(()),
                })
            })
            .clone()
    }

    fn get_inode(&self, index: InodeIndex) -> crate::vfs::Inode {
        crate::vfs::Inode {
            index,
            device: self.device_id,
            type_mode: InodeTypeAndPerms::new_file(0o777),
            link_cnt: 1,
            uid: 0,
            gid: 0,
            size: lock_w_info!(tty::TTY).data_len() as u64,
            access_time: 0,
            modification_time: 0,
            stat_change_time: 0,
            internal_synchronization: true,
            requires_aligned_position: false,
            extra_data: Box::new(crate::vfs::EmptyExtraInodeData),
        }
    }
}

fn wake_tty_readers() {
    let mut wait_queue = lock_w_info!(WAIT_QUEUE);
    let readers = wait_queue.take_queue();
    drop(wait_queue);
    for waker in readers {
        waker.wake();
    }
}

static WAIT_QUEUE: NoIntSpinlock<DataQueueHead<Waker>> = NoIntSpinlock::new(DataQueueHead::new(usize::MAX));

struct TtyWaiter;

impl Future for TtyWaiter {
    type Output = Result<(), KernelError>;

    fn poll(self: Pin<&mut Self>, cx: &mut core::task::Context<'_>) -> Poll<Self::Output> {
        let mut locals = cpu_locals::CpuLocals::get_mut();
        if locals.async_task_continue_mode == std::ffi_future::TaskContinuationMode::Interrupted {
            locals.async_task_continue_mode = std::ffi_future::TaskContinuationMode::Continue;
            return Poll::Ready(kerror!(Interrupted));
        }
        if locals.async_task_continue_mode == std::ffi_future::TaskContinuationMode::ProcKilled {
            locals.async_task_continue_mode = std::ffi_future::TaskContinuationMode::Continue;
            return Poll::Ready(kerror!(ProcKilled));
        }
        drop(locals);

        let mut wait_queue = lock_w_info!(WAIT_QUEUE);
        if lock_w_info!(tty::TTY).data_len() > 0 {
            Poll::Ready(Ok(()))
        } else {
            wait_queue.push(cx.waker().clone());
            Poll::Pending
        }
    }
}

#[async_trait::async_trait]
impl VfsAdapterTrait for TtyAdapter {
    fn device_id(&self) -> DeviceId {
        self.device_id
    }

    fn partition_id(&self) -> Uuid {
        self.device_details.partition
    }

    async fn read(
        &self,
        _inode: crate::vfs::InodeIndex,
        _f_handle_extra_data: &dyn FileHandleExtraData,
        _inode_extra_data: &dyn InodeExtraData,
        _offset_bytes: u64,
        size_bytes: u64,
        buffer: &[PhysAddr],
        blocking: bool,
    ) -> Result<(u64, FileReadResult), KernelError> {
        let mut ready_input = loop {
            let input = lock_w_info!(tty::TTY).get_input(size_bytes);
            match input {
                Some(input) => break input,
                None => {
                    if !blocking {
                        return Ok((0, FileReadResult::TemporaryEof));
                    }
                    drop(input);
                    TtyWaiter.await?;
                }
            }
        };
        let mut block = 0;
        let mut read_size = 0;
        loop {
            if ready_input.0.is_empty() {
                break;
            }
            let size_to_read = 4096.min(ready_input.0.len() as u64);
            let Some(phys_ptr) = buffer.get(block as usize) else {
                break;
            };
            let virt_ptr: VirtAddr = (*phys_ptr).into();
            let ptr = virt_ptr.0 as *mut u8;
            let slice = unsafe { core::slice::from_raw_parts_mut(ptr, size_to_read as usize) };
            slice.copy_from_slice(&ready_input.0.as_bytes()[..size_to_read as usize]);
            ready_input.0.drain(..size_to_read as usize);
            block += 1;
            read_size += size_to_read;
        }

        let read_res = if ready_input.1 {
            FileReadResult::PermanentEof
        } else {
            FileReadResult::Normal
        };

        Ok((read_size, read_res))
    }

    async fn read_dir(
        &self,
        _inode: crate::vfs::InodeIndex,
        _inode_extra_data: &dyn InodeExtraData,
    ) -> Result<Box<[DirEntry]>, KernelError> {
        kerror!(UnsupportedOperation)
    }

    async fn write(
        &self,
        inode: crate::vfs::InodeIndex,
        _f_handle_extra_data: &dyn FileHandleExtraData,
        _inode_extra_data: &dyn InodeExtraData,
        _offset: u64,
        size: u64,
        buffer: &[PhysAddr],
    ) -> ((Inode, u64), Option<KernelError>) {
        let tty = lock_w_info!(tty::TTY);
        for i in 0..(size / 4096) {
            let Some(phys_ptr) = buffer.get(i as usize) else {
                return ((self.get_inode(inode), 0), Some(kerror_unwrapped!(InvalidArgument)));
            };
            let virt_ptr: VirtAddr = (*phys_ptr).into();
            let ptr = virt_ptr.0 as *const u8;
            let str = unsafe { core::str::from_raw_parts(ptr, 4096) };
            tty.print(str);
        }
        let Some(phys_ptr) = buffer.last() else {
            return ((self.get_inode(inode), size), None);
        };
        let virt_ptr: VirtAddr = (*phys_ptr).into();
        let ptr = virt_ptr.0 as *const u8;
        let str = unsafe { core::str::from_raw_parts(ptr, (size % 4096) as usize) };

        tty.print(str);

        drop(tty);

        ((self.get_inode(inode), size), None)
    }

    async fn stat(&self, inode: crate::vfs::InodeIndex, _parent: InodeIndex) -> Result<Inode, KernelError> {
        Ok(self.get_inode(inode))
    }
}
