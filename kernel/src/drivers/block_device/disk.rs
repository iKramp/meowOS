use crate::{
    drivers::block_device::block_dev_cache::{BLOCK_DEVICE_CACHE, GetEntryResult},
    memory::{addresses::*, physical_allocator},
};
use core::{
    cell::{Cell, UnsafeCell},
    fmt::Debug,
    mem::{ManuallyDrop, forget},
    pin::Pin,
    ptr::drop_in_place,
    task::{Context, Poll},
};
use std::{alloc::boxed::Box, error::KernelError, lock_w_info, println, string::String, sync::arc::Arc, vec::Vec};

use uuid::Uuid;

use crate::vfs::{DeviceId, InodeIndex};

//assuming 512B sector
const SECTORS_PER_PAGE: usize = 4096 / 512;

const USE_CACHE: bool = true;
const DO_CACHE_LOGGING: bool = false;

#[async_trait::async_trait]
pub trait BlockDevice: Debug + Send + Sync {
    async fn read(&self, sector: usize, sec_count: usize, buffer: &[PhysAddr]) -> Result<(), KernelError>;
    async fn write(&self, sector: usize, sec_count: usize, buffer: &[PhysAddr]) -> Result<(), KernelError>;
}

#[async_trait::async_trait]
pub trait PartitionSchemeDriver {
    async fn guid(&self, disk: &dyn BlockDevice) -> Result<Uuid, KernelError>;
    ///returns a vector of partition guids (not filesystem ids) and partition objects
    async fn partitions(&self, disk: &dyn BlockDevice) -> Result<Vec<(Uuid, Partition)>, KernelError>;
}

//Make sure this is ALWAYS send + sync
#[derive(Debug)]
pub struct MountedPartition {
    pub disk: Arc<dyn BlockDevice>,
    pub partition: Partition,
}

#[derive(Debug, Clone)]
pub struct Partition {
    pub fs_type: Uuid,
    pub part_id: Uuid,
    pub device: DeviceId,
    pub start_sector: usize,
    pub size_sectors: usize,
    pub name: String,
}

impl MountedPartition {
    pub fn new(disk: Arc<dyn BlockDevice>, partition: Partition) -> Self {
        Self { disk, partition }
    }

    pub async fn read(&self, sector: usize, sec_count: usize, buffer: &[PhysAddr]) -> Result<(), KernelError> {
        assert!(sector + sec_count <= self.partition.size_sectors);
        if USE_CACHE {
            let sector = self.partition.start_sector + sector;
            if DO_CACHE_LOGGING {
                println!(
                    "reading {} sectors at {} from partition {} (device {:?}). Using cache",
                    sec_count, sector, self.partition.part_id, self.partition.device
                );
            }
            CacheReader {
                device: self.disk.clone(),
                device_ref: self.disk.get(),
                device_id: self.partition.device,
                sector,
                sec_count,
                read_sectors: Cell::new(0),
                currently_reading_addr: ManuallyDrop::new(UnsafeCell::new(OwnedPhysAddr(PhysAddr(0)))),
                currently_reading_fut: UnsafeCell::new(None),
                destination: buffer,
                error: Cell::new(None),
            }
            .await
        } else {
            self.disk.read(self.partition.start_sector + sector, sec_count, buffer).await
        }
    }

    pub async fn write(&self, sector: usize, sec_count: usize, buffer: &[PhysAddr]) -> Result<(), KernelError> {
        assert!(sector + sec_count <= self.partition.size_sectors);
        if USE_CACHE {
            let sector = self.partition.start_sector + sector;
            if DO_CACHE_LOGGING {
                println!(
                    "writing {} sectors at {} to partition {} (device {:?}). Using cache",
                    sec_count, sector, self.partition.part_id, self.partition.device
                );
            }
            let mut cache = lock_w_info!(BLOCK_DEVICE_CACHE);
            for i in 0..sec_count {
                let arr_index = i / SECTORS_PER_PAGE;
                let src_ptr = VirtAddr::from(buffer[arr_index]).0 as *const u8;
                let slice = unsafe { core::slice::from_raw_parts(src_ptr, 4096) };
                let chunks: &[[u8; 512]] = slice.as_chunks().0;
                let data = chunks[i % SECTORS_PER_PAGE];
                if DO_CACHE_LOGGING {
                    println!("updating cache for sector {}", sector + i);
                }
                let callback = cache.update_entry(self.partition.device, sector, &data, false);
                if let Some(callback) = callback {
                    if DO_CACHE_LOGGING {
                        println!("evicting entry for sector {}", sector + i);
                    }
                    callback(self.disk.clone());
                }
            }
            Ok(())
        } else {
            self.disk.write(self.partition.start_sector + sector, sec_count, buffer).await
        }
    }
}

#[derive(Debug)]
pub struct DirEntry {
    pub inode: InodeIndex,
    pub name: Box<str>,
}

type CacheReadRetType = Result<(), KernelError>;
type CacheReadFuture<'a> = Pin<Box<dyn Future<Output = CacheReadRetType> + 'a + Send>>;

pub struct CacheReader<'a> {
    device: Arc<dyn BlockDevice>,
    device_ref: &'a dyn BlockDevice,
    device_id: DeviceId,
    sector: usize,
    sec_count: usize,
    read_sectors: Cell<usize>,
    currently_reading_addr: ManuallyDrop<UnsafeCell<OwnedPhysAddr>>,
    currently_reading_fut: UnsafeCell<Option<CacheReadFuture<'a>>>,
    destination: &'a [PhysAddr],
    error: Cell<Option<KernelError>>,
}

impl<'a> Future for CacheReader<'a> {
    type Output = Result<(), KernelError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        loop {
            'check_curr_fut: {
                let mut curr_fut = None;
                unsafe { core::ptr::swap(&raw mut curr_fut, self.currently_reading_fut.get()) };

                let Some(mut curr_fut) = curr_fut else {
                    break 'check_curr_fut;
                };
                let res = Future::poll(curr_fut.as_mut(), cx);
                match res {
                    Poll::Ready(Ok(())) => {
                        cache_reader_poll_ready_body(&self);
                    }
                    Poll::Ready(Err(e)) if e.code.fs_continue() => {
                        //non fatal. Complete to keep FS consistency
                        cache_reader_poll_ready_body(&self);
                        self.error.set(Some(e));
                    }
                    Poll::Ready(Err(e)) => {
                        if DO_CACHE_LOGGING {
                            println!(
                                "CacheReader: read from disk failed for sector {} (device {:?})",
                                self.sector + self.read_sectors.get(),
                                self.device_id
                            );
                        }
                        let phys_addr = self.currently_reading_addr.get();
                        unsafe { drop_in_place(phys_addr) };
                        return Poll::Ready(Err(e));
                    }
                    Poll::Pending => {
                        if DO_CACHE_LOGGING {
                            println!(
                                "CacheReader: read from disk pending for sector {} (device {:?})",
                                self.sector + self.read_sectors.get(),
                                self.device_id
                            );
                        }
                        unsafe { *self.currently_reading_fut.get() = Some(curr_fut) }
                        return Poll::Pending;
                    }
                }
            }

            let read_sectors = self.read_sectors.get();
            let to_read_sector = self.sector + read_sectors;

            if read_sectors >= self.sec_count {
                let res = if let Some(e) = self.error.take() { Err(e) } else { Ok(()) };
                return Poll::Ready(res);
            }

            let mut cache = lock_w_info!(BLOCK_DEVICE_CACHE);

            if DO_CACHE_LOGGING {
                println!(
                    "CacheReader: Getting cache entry for sector {} (device {:?})",
                    to_read_sector, self.device_id
                );
            }
            let entry = cache.get_entry(self.device_id, to_read_sector, cx.waker());
            match entry {
                GetEntryResult::Found(cache_entry) => {
                    if DO_CACHE_LOGGING {
                        println!("CacheReader: Found cache entry",);
                    }
                    let dest_arr_index = read_sectors / SECTORS_PER_PAGE;
                    let offset_in_page = (read_sectors % SECTORS_PER_PAGE) * 512;
                    let dest = VirtAddr::from(self.destination[dest_arr_index]).0 + offset_in_page as u64;
                    let dest = dest as *mut u8;

                    let src = cache_entry.data.as_ptr();
                    unsafe { core::ptr::copy(src, dest, 512) };
                    if DO_CACHE_LOGGING {
                        println!("CacheReader: Copied sector {} to destination", to_read_sector);
                    }
                    self.read_sectors.set(read_sectors + 1);
                }
                GetEntryResult::Reading => return Poll::Pending, //will be waken up eventually
                GetEntryResult::NotFound => {
                    if DO_CACHE_LOGGING {
                        println!(
                            "CacheReader: Cache entry not found for sector {} (device {:?}). Reading from disk.",
                            to_read_sector, self.device_id
                        );
                    }
                    let mut frame = physical_allocator::allocate();
                    unsafe { core::ptr::swap(self.currently_reading_addr.get(), &raw mut frame) };
                    forget(frame);

                    let phys_addr_ptr = self.currently_reading_addr.get();
                    let phys_addr_slice = unsafe { core::slice::from_raw_parts(phys_addr_ptr as *const PhysAddr, 1) };

                    let res = Box::pin(self.device_ref.read(to_read_sector, SECTORS_PER_PAGE, phys_addr_slice));
                    unsafe { *self.currently_reading_fut.get() = Some(res) }
                    continue;
                }
            }
        }
    }
}

fn cache_reader_poll_ready_body<'a>(fut: &CacheReader<'a>) {
    if DO_CACHE_LOGGING {
        println!(
            "CacheReader: read from disk completed for sector {} (device {:?})",
            fut.sector + fut.read_sectors.get(),
            fut.device_id
        );
    }
    //read SECTORS_PER_PAGE sectors into currently_reading_addr
    let phys_addr = unsafe { *(fut.currently_reading_addr.get() as *const PhysAddr) };

    let mut cache = lock_w_info!(BLOCK_DEVICE_CACHE);
    let page_ptr = VirtAddr::from(phys_addr).0 as *const u8;
    let page_slice = unsafe { core::slice::from_raw_parts(page_ptr, 4096) };
    let chunks: &[[u8; 512]] = page_slice.as_chunks().0;

    let read_sectors = fut.read_sectors.get();
    let curr_sector = fut.sector + read_sectors;

    for (i, sec_data) in chunks.iter().enumerate() {
        let update_res = cache.update_entry(fut.device_id, curr_sector + i, sec_data, true);
        if let Some(callback) = update_res {
            callback(fut.device.clone())
        }

        if read_sectors + i >= fut.sec_count {
            continue;
        }

        let dest_arr_index = (read_sectors + i) / SECTORS_PER_PAGE;
        let offset_in_page = ((read_sectors + i) % SECTORS_PER_PAGE) * 512;
        let dest = VirtAddr::from(fut.destination[dest_arr_index]).0 + offset_in_page as u64;
        let dest = dest as *mut u8;
        let src = sec_data.as_ptr();
        unsafe { core::ptr::copy(src, dest, 512) };
    }
    fut.read_sectors.set(read_sectors + chunks.len());

    //last
    let owned_addr = OwnedPhysAddr(phys_addr);
    drop(owned_addr);
}
