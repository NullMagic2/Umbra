// Shared Linux poll(2) ABI for display and audio readiness.
use std::ffi::c_int;

#[repr(C)]
pub(crate) struct PollFd {
    pub fd: c_int,
    pub events: i16,
    pub revents: i16,
}

#[allow(unsafe_code)]
unsafe extern "C" {
    pub(crate) fn poll(fds: *mut PollFd, nfds: usize, timeout: c_int) -> c_int;
}
