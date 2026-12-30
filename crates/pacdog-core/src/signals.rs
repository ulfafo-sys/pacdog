//! Holds back Ctrl-C while files are being swapped.

use std::mem::MaybeUninit;

/// While this exists, SIGINT, SIGTERM and SIGHUP wait. They arrive when it's dropped.
pub struct Deferred(libc::sigset_t);

pub fn defer() -> Deferred {
    // SAFETY: the sets are initialised by sigemptyset and pthread_sigmask before they're read, and
    // none of these calls can fail with valid arguments.
    unsafe {
        let mut block = MaybeUninit::uninit();
        libc::sigemptyset(block.as_mut_ptr());
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::sigaddset(block.as_mut_ptr(), signal);
        }
        let mut old = MaybeUninit::uninit();
        libc::sigemptyset(old.as_mut_ptr());
        libc::pthread_sigmask(libc::SIG_BLOCK, block.as_ptr(), old.as_mut_ptr());
        Deferred(old.assume_init())
    }
}

impl Drop for Deferred {
    fn drop(&mut self) {
        // SAFETY: restores the mask saved above.
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, std::ptr::null_mut()) };
    }
}
