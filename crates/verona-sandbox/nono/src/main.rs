//! Single-use nono worker for approved local shells and packaged tools (#215, #1591).
//!
//! The parent owns the process group, I/O and deadlines. Applying an OS
//! sandbox is irreversible, so this process installs one policy and execs
//! the selected shell or program. Nothing here starts an agent or reads user settings.

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod platform;

fn main() -> std::process::ExitCode {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    match platform::run() {
        Ok(()) => return std::process::ExitCode::SUCCESS,
        Err(error) => eprintln!("Verona shell sandbox: {error}"),
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    eprintln!("Verona shell sandbox: requires macOS or Linux");
    std::process::ExitCode::from(125)
}
