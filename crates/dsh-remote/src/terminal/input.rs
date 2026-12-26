//! Linux observations of a terminal's own foreground input wait.

use std::fs::{self, File, Metadata};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt};
use std::path::Path;

use rustix::process::Pid;

#[derive(Clone, Copy)]
pub(super) struct TerminalDevice {
    device: u64,
    inode: u64,
    number: u64,
}

impl TerminalDevice {
    pub fn from_slave(stat: &Metadata) -> Self {
        Self {
            device: stat.dev(),
            inode: stat.ino(),
            number: stat.rdev(),
        }
    }

    fn is_input(self, thread: &Path) -> bool {
        let input = thread.join("fd/0");
        fs::metadata(&input).is_ok_and(|status| {
            status.file_type().is_char_device()
                && ((status.dev() == self.device && status.ino() == self.inode)
                    || fs::read_link(input).is_ok_and(|name| name == Path::new("/dev/tty")))
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Identity {
    group: i32,
    session: i32,
    device: u32,
    start: u64,
}

impl Identity {
    fn read(path: &Path) -> Option<Self> {
        let text = fs::read_to_string(path.join("stat")).ok()?;
        let (_, suffix) = text.rsplit_once(") ")?;
        let mut fields = suffix.split_ascii_whitespace();
        let state = fields.next()?;
        if matches!(state, "Z" | "X" | "x") {
            return None;
        }
        Some(Self {
            group: fields.nth(1)?.parse().ok()?,
            session: fields.next()?.parse().ok()?,
            device: fields.next()?.parse::<i32>().ok()? as u32,
            // Field 22, after tty_nr (field 7).
            start: fields.nth(14)?.parse().ok()?,
        })
    }
}

pub(super) fn foreground_waiting(leader: Pid, group: Pid, terminal: TerminalDevice) -> bool {
    let leader = leader.as_raw_nonzero().get();
    let group = group.as_raw_nonzero().get();
    let group_path = format!("/proc/{group}");
    if waiting(Path::new(&group_path), leader, group, terminal) {
        return true;
    }
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    entries.filter_map(Result::ok).any(|entry| {
        numeric(&entry.file_name())
            && entry.path() != Path::new(&group_path)
            && waiting(&entry.path(), leader, group, terminal)
    })
}

fn numeric(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_digit()))
}

fn waiting(process: &Path, leader: i32, group: i32, terminal: TerminalDevice) -> bool {
    let Ok(handle) = File::open(process) else {
        return false;
    };
    // Keep references under one proc directory inode even if its PID is reused.
    let pinned = format!("/proc/self/fd/{}", handle.as_raw_fd());
    let process = Path::new(&pinned);
    let Some(identity) = Identity::read(process) else {
        return false;
    };
    if identity.group != group
        || identity.session != leader
        || u64::from(identity.device) != terminal.number
    {
        return false;
    }
    let Ok(threads) = fs::read_dir(process.join("task")) else {
        return false;
    };
    threads.filter_map(Result::ok).any(|thread| {
        let thread = thread.path();
        let sample = thread.join("syscall");
        let Ok(call) = fs::read_to_string(&sample) else {
            return false;
        };
        terminal.is_input(&thread)
            && waits_on_input(&thread, &call)
            && fs::read_to_string(sample).is_ok_and(|current| current == call)
            && Identity::read(process).as_ref() == Some(&identity)
    })
}

fn waits_on_input(thread: &Path, observation: &str) -> bool {
    let mut fields = observation.split_ascii_whitespace();
    let Some(call) = fields
        .next()
        .and_then(|value| value.parse::<libc::c_long>().ok())
    else {
        return false;
    };
    let mut args = fields.take(3).map(|field| {
        field
            .strip_prefix("0x")
            .and_then(|value| u64::from_str_radix(value, 16).ok())
    });
    let (Some(Some(first)), Some(Some(second)), Some(Some(third))) =
        (args.next(), args.next(), args.next())
    else {
        return false;
    };
    if [libc::SYS_read, libc::SYS_readv].contains(&call) {
        return first == 0 && third > 0;
    }
    if call == libc::SYS_pselect6 || legacy_select(call) {
        let mut first_word = [0; size_of::<usize>()];
        return first >= 1
            && read_wait_arguments(thread, second, &mut first_word)
            && usize::from_ne_bytes(first_word) & 1 != 0;
    }
    if call == libc::SYS_ppoll || legacy_poll(call) {
        let length = second.min(1024) as usize * 8;
        let mut descriptors = vec![0; length];
        return length > 0
            && read_wait_arguments(thread, first, &mut descriptors)
            && descriptors.chunks_exact(8).any(|fd| {
                fd[..4] == 0_i32.to_ne_bytes()
                    && i16::from_ne_bytes([fd[4], fd[5]]) & libc::POLLIN != 0
            });
    }
    if call == libc::SYS_epoll_pwait || call == libc::SYS_epoll_pwait2 || legacy_epoll_wait(call) {
        return fs::read_to_string(thread.join("fdinfo").join(first.to_string())).is_ok_and(
            |info| {
                info.lines().any(|line| {
                    let mut fields = line.split_ascii_whitespace();
                    fields.next() == Some("tfd:")
                        && fields.next() == Some("0")
                        && fields.next() == Some("events:")
                        && fields.next().is_some_and(|events| {
                            u32::from_str_radix(events, 16)
                                .is_ok_and(|bits| bits & libc::EPOLLIN as u32 != 0)
                        })
                })
            },
        );
    }
    false
}

// Inspect only the bounded Linux wait-argument structures of a thread already
// identified in this PTY's session. A denied or changing observation is unknown.
fn read_wait_arguments(thread: &Path, address: u64, buffer: &mut [u8]) -> bool {
    address != 0
        && File::open(thread.join("mem"))
            .and_then(|memory| memory.read_exact_at(buffer, address))
            .is_ok()
}

fn legacy_select(_call: libc::c_long) -> bool {
    #[cfg(target_arch = "x86_64")]
    return _call == libc::SYS_select;
    #[cfg(not(target_arch = "x86_64"))]
    false
}

fn legacy_poll(_call: libc::c_long) -> bool {
    #[cfg(target_arch = "x86_64")]
    return _call == libc::SYS_poll;
    #[cfg(not(target_arch = "x86_64"))]
    false
}

fn legacy_epoll_wait(_call: libc::c_long) -> bool {
    #[cfg(target_arch = "x86_64")]
    return _call == libc::SYS_epoll_wait;
    #[cfg(not(target_arch = "x86_64"))]
    false
}
