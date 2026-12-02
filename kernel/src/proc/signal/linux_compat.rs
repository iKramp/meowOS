//linux __sifields union

use core::fmt::Debug;

use crate::{memory::addresses::VirtAddr, proc::signal::SignalFields};

#[repr(C)]
#[derive(Clone, Copy)]
pub union LinSiSigval {
    pub sival_int: i32,
    pub sival_ptr: VirtAddr,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LinSiKillData {
    pub pid: u32,
    pub uid: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LinSiTimerData {
    pub timer_id: u32,
    pub overrun_count: u32,
    pub sigval: LinSiSigval,
    pub sys_private: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LinSiRtData {
    pub pid: u32,
    pub uid: u32,
    pub sigval: LinSiSigval,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LinSiSigchldData {
    pub pid: u32,
    pub uid: u32,
    pub status: u32,
    pub utime: u64,
    pub stime: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LinSiSigFaultAddrBnd {
    pub dummy_bnd: [u8; core::mem::align_of::<*const u8>()],
    pub lower_bound: VirtAddr,
    pub upper_bound: VirtAddr,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LinSiSigFaultAddrPkey {
    pub dummy_pkey: [u8; core::mem::align_of::<*const u8>()],
    pub pkey: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LinSiSigFaultPerf {
    pub data: u64,
    pub type_: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union LinSiSigFaultInner {
    pub trap_no: i32,
    pub addr_lsb: i16,
    pub addr_bnd: LinSiSigFaultAddrBnd,
    pub addr_pkey: LinSiSigFaultAddrPkey,
    pub perf: LinSiSigFaultPerf,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LinSiSigfaultData {
    pub addr: VirtAddr,
    pub inner: LinSiSigFaultInner,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LinSiSigpollData {
    pub band: i64,
    pub fd: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LinSiSigsysData {
    pub call_addr: VirtAddr,
    pub syscall: i32,
    pub arch: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union LinSiFields {
    pub kill: LinSiKillData,
    pub timer: LinSiTimerData,
    pub rt: LinSiRtData,
    pub sigchld: LinSiSigchldData,
    pub sigfault: LinSiSigfaultData,
    pub sigpoll: LinSiSigpollData,
    pub sigsys: LinSiSigsysData,
}

impl Default for LinSiFields {
    fn default() -> Self {
        Self {
            kill: LinSiKillData { pid: 0, uid: 0 },
        }
    }
}

impl SignalFields for LinSiFields {
    fn get_data_as_bytes(&self) -> &[u8] {
        let size = core::mem::size_of::<Self>();
        let ptr = self as *const Self as *const u8;
        unsafe { core::slice::from_raw_parts(ptr, size) }
    }
}

impl Debug for LinSiFields {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LinSiFields")
            .field("bytes", &self.get_data_as_bytes())
            .finish()
    }
}
