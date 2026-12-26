#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() -> std::process::ExitCode {
    use std::process::ExitCode;

    let result = run();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("dsh-ssh-helper: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args_os().len() != 1 {
        return Err("the SSH helper takes no command arguments".into());
    }
    // SAFETY: this dedicated helper starts single-threaded, owning all fds.
    unsafe { dsh_remote::ssh::helper::run_stdio(dsh_remote::ssh::helper::WorkspaceRoot::Named) }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() -> std::process::ExitCode {
    eprintln!("dsh-ssh-helper requires Linux or macOS");
    std::process::ExitCode::FAILURE
}
