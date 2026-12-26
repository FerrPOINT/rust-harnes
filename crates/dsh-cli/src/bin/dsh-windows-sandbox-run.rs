//! Native Windows sandbox launcher, installed beside dsh-rs.

fn main() {
    #[cfg(windows)]
    match dsh_sandbox::windows_runner::run(std::env::args_os().skip(1)) {
        Ok(code) => std::process::exit(code as i32),
        Err(error) => {
            eprintln!("windows-acl-run: {error}");
            std::process::exit(127);
        }
    }
    #[cfg(not(windows))]
    {
        eprintln!("windows-acl-run: Windows is required");
        std::process::exit(127);
    }
}
