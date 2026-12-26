//! Shared cleanup of an owned POSIX session. The caller keeps its leader
//! unreaped while checking and signalling the remaining members.

use rustix::process::{self, Pid, PidfdFlags};

pub(crate) fn stop_session_members(leader: Pid) -> std::io::Result<bool> {
    let mut live = false;
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
            .filter(|id| *id > 1)
            .and_then(Pid::from_raw)
        else {
            continue;
        };
        if pid == leader || process::getsid(Some(pid)) != Ok(leader) {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        if stat
            .rsplit_once(") ")
            .is_some_and(|(_, fields)| fields.starts_with("Z ") || fields.starts_with("X "))
        {
            continue;
        }
        let fd = match process::pidfd_open(pid, PidfdFlags::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::SRCH) => continue,
            Err(error) => return Err(error.into()),
        };
        if process::getsid(Some(pid)) == Ok(leader) {
            match process::pidfd_send_signal(&fd, process::Signal::KILL) {
                Ok(()) => live = true,
                Err(rustix::io::Errno::SRCH) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(live)
}

pub(crate) fn signal_name(signal: i32) -> String {
    match signal {
        n if n == process::Signal::INT.as_raw() => "SIGINT".to_owned(),
        n if n == process::Signal::TERM.as_raw() => "SIGTERM".to_owned(),
        n if n == process::Signal::KILL.as_raw() => "SIGKILL".to_owned(),
        n if n == process::Signal::TSTP.as_raw() => "SIGTSTP".to_owned(),
        n if n == process::Signal::HUP.as_raw() => "SIGHUP".to_owned(),
        n => format!("SIG{n}"),
    }
}
