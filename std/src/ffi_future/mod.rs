pub mod future;
pub mod wake;

//the following isn't specific to FFI futures
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskContinuationMode {
    Continue,
    ProcKilled,
    Interrupted,
}

static mut GET_CONTINUATION_MODE: fn() -> TaskContinuationMode = || TaskContinuationMode::Continue;
static mut SET_CONTINUATION_MODE: fn(TaskContinuationMode) = |_| {};

pub fn set_get_continuation_mode(f: fn() -> TaskContinuationMode) {
    unsafe {
        GET_CONTINUATION_MODE = f;
    }
}

pub fn get_continuation_mode() -> TaskContinuationMode {
    unsafe { GET_CONTINUATION_MODE() }
}

pub fn set_continuation_mode(mode: TaskContinuationMode) {
    unsafe { SET_CONTINUATION_MODE(mode) }
}
