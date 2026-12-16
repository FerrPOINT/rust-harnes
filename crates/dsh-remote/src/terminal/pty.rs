use std::fs::File;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dsh_protocol::terminal::{Page, SendResult, Signal, SignalResult, Status, WaitReason};
use dsh_tools::CancelToken;
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::process::{self, Pid, PidfdFlags, WaitId, WaitIdOptions};
use rustix::pty::{OpenptFlags, ioctl_tiocgptpeer, openpt, unlockpt};
use rustix::termios::{Winsize, tcgetpgrp, tcsetwinsize};
use tokio::io::{Interest, unix::AsyncFd};
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until};

use crate::linux_process::{signal_name, stop_session_members};

use super::screen::{Screen, StatusFrame};
use super::{TerminalError, TerminalFrame, TerminalOptions, input, lock};

const INPUT_PROBE_INTERVAL: Duration = Duration::from_millis(150);

pub(super) struct Pty {
    master: Arc<AsyncFd<OwnedFd>>,
    device: input::TerminalDevice,
    leader: Pid,
    pidfd: Arc<AsyncFd<OwnedFd>>,
    child: tokio::sync::Mutex<Child>,
    output: Arc<Mutex<Screen>>,
    changes: watch::Sender<u64>,
    reader: JoinHandle<()>,
    observer: JoinHandle<()>,
    sending: tokio::sync::Mutex<()>,
    closed: AtomicBool,
}

impl Pty {
    pub fn spawn(
        argv: &[String],
        cwd: File,
        marker: &str,
        options: &TerminalOptions,
    ) -> Result<Self, TerminalError> {
        let [program, args @ ..] = argv else {
            return Err(TerminalError::Start("empty terminal command".into()));
        };
        let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
        let master = openpt(flags)?;
        unlockpt(&master)?;
        let slave = std::fs::File::from(ioctl_tiocgptpeer(&master, flags)?);
        let device = input::TerminalDevice::from_slave(&slave.metadata()?);
        tcsetwinsize(
            &slave,
            Winsize {
                ws_row: options.rows,
                ws_col: options.cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )?;
        fcntl_setfl(&master, fcntl_getfl(&master)? | OFlags::NONBLOCK)?;
        // SAFETY: AsyncFd takes the OwnedFd for its whole registration lifetime.
        let master = Arc::new(unsafe { AsyncFd::register(master) }.map_err(io::Error::from)?);
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave))
            .kill_on_drop(true)
            .env_clear()
            .envs(std::env::vars_os().filter(|(key, _)| inherited(&key.to_string_lossy())))
            .env("TERM", "dumb")
            .env("PS1", marker)
            .env("PS2", "")
            .env("HISTFILE", "/dev/null")
            .env("HISTSIZE", "0");
        let parent = process::getpid();
        // The child's stdio already refers to the dedicated slave. Only
        // direct, async-signal-safe syscalls run here between fork and exec.
        unsafe {
            command.pre_exec(move || {
                process::fchdir(cwd.as_fd())?;
                process::setsid()?;
                process::ioctl_tiocsctty(rustix::stdio::stdin())?;
                process::set_parent_process_death_signal(Some(process::Signal::HUP))?;
                if process::getppid() != Some(parent) {
                    return Err(io::Error::from_raw_os_error(
                        rustix::io::Errno::SRCH.raw_os_error(),
                    ));
                }
                Ok(())
            });
        }
        let mut child = command
            .spawn()
            .map_err(|error| TerminalError::Start(error.to_string()))?;
        let leader = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw)
            .ok_or_else(|| TerminalError::Start("terminal has no live process identity".into()))?;
        let pidfd = match process::pidfd_open(leader, PidfdFlags::empty()) {
            // SAFETY: AsyncFd owns this pidfd and never swaps its descriptor.
            Ok(fd) => Arc::new(
                unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }
                    .map_err(io::Error::from)?,
            ),
            Err(error) => {
                let _ = child.start_kill();
                return Err(error.into());
            }
        };
        let output = Arc::new(Mutex::new(Screen::new(
            options.scrollback_bytes,
            marker.as_bytes(),
        )));
        let changes = watch::channel(0_u64).0;
        let reader = tokio::spawn(read_output(master.clone(), output.clone(), changes.clone()));
        let observer = tokio::spawn(observe_exit(pidfd.clone(), output.clone(), changes.clone()));
        Ok(Self {
            master,
            device,
            leader,
            pidfd,
            child: tokio::sync::Mutex::new(child),
            output,
            changes,
            reader,
            observer,
            sending: tokio::sync::Mutex::new(()),
            closed: AtomicBool::new(false),
        })
    }

    pub fn pid(&self) -> u32 {
        self.leader.as_raw_nonzero().get() as u32
    }

    pub fn status(&self) -> Status {
        lock(&self.output).status.clone()
    }

    pub async fn ready(
        &self,
        options: &TerminalOptions,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<String, TerminalError> {
        let mut changes = self.changes.subscribe();
        let ready = async {
            loop {
                {
                    let output = lock(&self.output);
                    if output.status != Status::Running && output.input_closed {
                        return Err(TerminalError::Start(
                            output.since(0, options.max_read_bytes).0,
                        ));
                    }
                    if output.status == Status::Running && output.prompts != 0 {
                        return Ok(output.since(0, options.max_read_bytes).0);
                    }
                }
                let _ = changes.changed().await;
            }
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(TerminalError::Cancelled),
            value = tokio::time::timeout_at(deadline, ready) =>
                value.map_err(|_| TerminalError::Timeout)?,
        }
    }

    pub async fn send(
        &self,
        text: &str,
        submit: bool,
        options: &TerminalOptions,
        cancel: &CancelToken,
        framed: Option<TerminalFrame<'_>>,
    ) -> Result<SendResult, TerminalError> {
        let _sending = self
            .sending
            .try_lock()
            .map_err(|_| TerminalError::SendActive)?;
        if cancel.is_cancelled() {
            return Err(TerminalError::Cancelled);
        }
        if self.closed.load(Ordering::Acquire) {
            return Err(TerminalError::Exited);
        }
        let status = self.status();
        if status != Status::Running {
            return if framed.is_some() {
                Ok(SendResult {
                    viewport: String::new(),
                    wait_reason: WaitReason::SessionExit,
                    session_status: status,
                    truncated: false,
                })
            } else {
                Err(TerminalError::Exited)
            };
        }
        let mut changes = self.changes.subscribe();
        let (cursor, prompts) = {
            let output = lock(&self.output);
            (output.cursor(), output.prompts)
        };
        let deadline = framed.as_ref().map_or_else(
            || Instant::now() + options.timeout(),
            |frame| frame.deadline,
        );
        if Instant::now() >= deadline {
            return Err(TerminalError::Timeout);
        }
        let mut frame = framed
            .as_ref()
            .map(|frame| StatusFrame::new(frame.start_line, frame.status_prefix, cursor));
        let mut input = text.as_bytes().to_vec();
        if submit {
            input.push(b'\r');
        }
        let mut written = 0;
        let reason = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                if written != 0 { let _ = self.signal(Signal::Sigint); }
                return Err(TerminalError::Cancelled);
            }
            result = tokio::time::timeout_at(deadline, self.write(&input, &mut written)) => match result {
                Ok(value) => { value?; None }
                Err(_) => Some(WaitReason::Timeout),
            }
        };
        let reason = if let Some(reason) = reason {
            reason
        } else {
            let idle = sleep(options.idle());
            let probe = sleep(INPUT_PROBE_INTERVAL);
            tokio::pin!(idle);
            tokio::pin!(probe);
            let mut input_wait = None;
            let mut command_completed = false;
            loop {
                let (exited, started, position) = {
                    let output = lock(&self.output);
                    if self.closed.load(Ordering::Acquire) {
                        break WaitReason::SessionExit;
                    }
                    if let Some(frame) = &mut frame
                        && !command_completed
                    {
                        command_completed = frame.seen(&output);
                    }
                    // The marker can arrive before Bash restores its PTY
                    // settings and enables the next Readline input.
                    let shell_ready = output.prompts > prompts
                        && tcgetpgrp(self.master.get_ref()) == Ok(self.leader);
                    if shell_ready && (frame.is_none() || command_completed) {
                        break WaitReason::StdinRead;
                    }
                    let exited = output.status != Status::Running;
                    if exited && output.input_closed {
                        break WaitReason::SessionExit;
                    }
                    if let Some((observed_position, group)) = input_wait.take()
                        && !exited
                        && !command_completed
                        && output.cursor() == observed_position
                        && self
                            .foreground()
                            .is_ok_and(|foreground| foreground == group)
                        && rustix::io::ioctl_fionread(self.master.get_ref()) == Ok(0)
                    {
                        break WaitReason::StdinRead;
                    }
                    (
                        exited,
                        !command_completed && frame.as_ref().is_none_or(|frame| frame.started),
                        output.cursor(),
                    )
                };
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        let _ = self.signal(Signal::Sigint);
                        return Err(TerminalError::Cancelled);
                    }
                    () = sleep_until(deadline) => break if exited { WaitReason::SessionExit } else { WaitReason::Timeout },
                    _ = changes.changed() => {
                        idle.as_mut().reset(Instant::now() + options.idle());
                        probe.as_mut().reset(Instant::now() + INPUT_PROBE_INTERVAL);
                    }
                    () = sleep(Duration::from_millis(100)), if exited => break WaitReason::SessionExit,
                    () = &mut idle, if frame.is_none() && !exited => break WaitReason::InferredIdle,
                    () = &mut probe, if started && submit && !exited => {
                        if let Ok(group) = self.foreground()
                            && (frame.is_some() || group != self.leader)
                        {
                            let leader = self.leader;
                            let device = self.device;
                            let observation = tokio::task::spawn_blocking(move || {
                                input::foreground_waiting(leader, group, device)
                            });
                            tokio::select! {
                                biased;
                                () = cancel.cancelled() => {
                                    let _ = self.signal(Signal::Sigint);
                                    return Err(TerminalError::Cancelled);
                                }
                                // Inspect the current frame once more before the outer
                                // deadline branch decides whether the command timed out.
                                () = sleep_until(deadline) => {}
                                result = observation => {
                                    if matches!(result, Ok(true)) {
                                        input_wait = Some((position, group));
                                    }
                                }
                            }
                        }
                        probe.as_mut().reset(Instant::now() + INPUT_PROBE_INTERVAL);
                    }
                }
            }
        };
        let output = lock(&self.output);
        let cap = if framed.is_some() {
            options.scrollback_bytes
        } else {
            options.max_read_bytes
        };
        let (viewport, truncated) = output.since(cursor, cap);
        Ok(SendResult {
            viewport,
            wait_reason: reason,
            session_status: output.status.clone(),
            truncated,
        })
    }

    async fn write(&self, bytes: &[u8], written: &mut usize) -> Result<(), TerminalError> {
        while *written < bytes.len() {
            let mut ready = self.master.writable().await?;
            if self.closed.load(Ordering::Acquire) {
                return Err(TerminalError::Exited);
            }
            match ready.try_io(|fd| {
                rustix::io::write(fd.get_ref(), &bytes[*written..]).map_err(Into::into)
            }) {
                Ok(Ok(0)) => return Err(TerminalError::Exited),
                Ok(Ok(count)) => *written += count,
                Ok(Err(error)) => return Err(error.into()),
                Err(_) => {}
            }
        }
        Ok(())
    }

    pub fn read(&self, offset: usize, count: usize, cap: usize) -> Page {
        lock(&self.output).page(offset, count, cap)
    }

    pub fn resize(&self, rows: u16, cols: u16) -> Result<(), TerminalError> {
        if rows == 0 || cols == 0 {
            return Err(TerminalError::Invalid("terminal size must be positive"));
        }
        if self.closed.load(Ordering::Acquire) || self.status() != Status::Running {
            return Err(TerminalError::Exited);
        }
        tcsetwinsize(
            self.master.get_ref(),
            Winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )?;
        Ok(())
    }

    fn foreground(&self) -> Result<Pid, TerminalError> {
        let group = tcgetpgrp(self.master.get_ref()).map_err(|_| TerminalError::Foreground)?;
        if group.as_raw_nonzero().get() <= 1 {
            return Err(TerminalError::Foreground);
        }
        Ok(group)
    }

    pub fn signal(&self, signal: Signal) -> Result<SignalResult, TerminalError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TerminalError::Exited);
        }
        let group = self.foreground()?;
        if process::getsid(Some(group)) != Ok(self.leader) {
            return Err(TerminalError::Foreground);
        }
        if matches!(signal, Signal::Sigkill) && group == self.leader {
            return Err(TerminalError::ShellKill);
        }
        process::kill_process_group(group, native_signal(signal))?;
        Ok(SignalResult {
            delivered: true,
            target_pgid: group.as_raw_nonzero().get(),
        })
    }

    pub async fn close(&self, grace: Duration) -> Result<(), TerminalError> {
        let mut child = self.child.lock().await;
        if child.id().is_none() {
            return Ok(());
        }
        self.closed.store(true, Ordering::Release);
        self.changes.send_modify(|current| *current += 1);
        match process::pidfd_send_signal(self.pidfd.get_ref(), process::Signal::KILL) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => {}
            Err(error) => return Err(error.into()),
        }
        // Reserve the session leader's identity until all remaining session
        // members have stopped. Signal children via pidfds to fence PID reuse.
        let stop = async {
            self.pidfd.readable().await.map(drop)?;
            while stop_session_members(self.leader)? {
                sleep(Duration::from_millis(10)).await;
            }
            Ok::<_, TerminalError>(())
        };
        tokio::time::timeout(grace, stop)
            .await
            .map_err(|_| TerminalError::Cleanup)??;
        let exit = tokio::time::timeout(grace, child.wait())
            .await
            .map_err(|_| TerminalError::Cleanup)??;
        lock(&self.output).status = Status::Exited {
            exit_code: exit.code(),
            signal: exit.signal().map(signal_name),
        };
        self.reader.abort();
        self.observer.abort();
        self.changes.send_modify(|current| *current += 1);
        Ok(())
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = process::pidfd_send_signal(self.pidfd.get_ref(), process::Signal::KILL);
        self.reader.abort();
        self.observer.abort();
    }
}

async fn read_output(
    master: Arc<AsyncFd<OwnedFd>>,
    output: Arc<Mutex<Screen>>,
    changes: watch::Sender<u64>,
) {
    let mut buffer = [0; 8192];
    while let Ok(mut ready) = master.readable().await {
        let result = {
            // Read and publish under one lock so an input observation cannot
            // miss output already removed from the PTY by this reader.
            let mut screen = lock(&output);
            let result =
                ready.try_io(|fd| rustix::io::read(fd.get_ref(), &mut buffer).map_err(Into::into));
            if let Ok(Ok(count @ 1..)) = result {
                screen.append(&buffer[..count]);
            }
            result
        };
        match result {
            Ok(Ok(1..)) => {
                changes.send_modify(|current| *current += 1);
            }
            Ok(_) => break,
            Err(_) => {}
        }
    }
    lock(&output).finish();
    changes.send_modify(|current| *current += 1);
}

async fn observe_exit(
    pidfd: Arc<AsyncFd<OwnedFd>>,
    output: Arc<Mutex<Screen>>,
    changes: watch::Sender<u64>,
) {
    if pidfd.readable().await.is_ok()
        && let Ok(Some(exit)) = process::waitid(
            WaitId::PidFd(pidfd.get_ref().as_fd()),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG,
        )
    {
        lock(&output).status = Status::Exited {
            exit_code: exit.exit_status(),
            signal: exit.terminating_signal().map(signal_name),
        };
        changes.send_modify(|current| *current += 1);
    }
}

fn inherited(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    !name.starts_with("DSH_")
        && !name.starts_with("BASH_FUNC_")
        && !matches!(
            name.as_str(),
            "BASH_ENV" | "ENV" | "SHELLOPTS" | "BASHOPTS" | "PROMPT_COMMAND"
        )
        && !["KEY", "PASSWORD", "SECRET", "TOKEN"]
            .iter()
            .any(|needle| name.contains(needle))
}

fn native_signal(signal: Signal) -> process::Signal {
    match signal {
        Signal::Sigint => process::Signal::INT,
        Signal::Sigterm => process::Signal::TERM,
        Signal::Sigkill => process::Signal::KILL,
        Signal::Sigtstp => process::Signal::TSTP,
        Signal::Sighup => process::Signal::HUP,
    }
}
