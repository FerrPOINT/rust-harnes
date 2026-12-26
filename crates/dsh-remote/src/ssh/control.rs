use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;

const CONTROL_FD: libc::c_int = 7;

/// Keep fd 7 occupied until the helper finishes spawning processes, so the
/// OS cannot assign it to the subprocess error-reporting pipe.
pub struct ControlSlot(OwnedFd);

impl ControlSlot {
    /// Reserve the fixed child descriptor in a dedicated helper before
    /// starting the async runtime.
    ///
    /// # Safety
    ///
    /// The caller must exclusively own fd 7, including any inherited copy.
    /// No other thread or Rust object may use or manage that descriptor.
    pub unsafe fn reserve() -> io::Result<Self> {
        use rustix::fs::{Mode, OFlags, open};
        let marker = open("/dev/null", OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())?;
        if marker.as_raw_fd() == CONTROL_FD {
            return Ok(Self(marker));
        }
        // SAFETY: marker is open and the caller owns the destination slot.
        let fd = unsafe { libc::dup3(marker.as_raw_fd(), CONTROL_FD, libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: dup3 succeeded and this is the sole owner of its new descriptor.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// # Safety
    ///
    /// Call only after fork in the child, before exec. The parent must retain
    /// its slot, and both socket ends must otherwise close on exec.
    pub(crate) unsafe fn install_in_child(&self, peer: &UnixStream) -> io::Result<()> {
        // SAFETY: the source is a live socket, distinct from the reserved slot.
        // dup2 clears CLOEXEC on the child copy and preserves it on the source.
        let result = unsafe { libc::dup2(peer.as_raw_fd(), self.0.as_raw_fd()) };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
