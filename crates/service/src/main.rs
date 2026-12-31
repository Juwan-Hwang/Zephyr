//! `zephyr-service`: the privileged host that runs the Zephyr core with
//! administrator rights for TUN mode. See the library docs for the design and
//! the trust model.
//!
//! ```text
//! zephyr-service.exe install     (elevated) install or upgrade the service
//!                                and allow the calling account to use it
//! zephyr-service.exe uninstall   (elevated) stop and remove the service
//! zephyr-service.exe run         the service entry point (used by the SCM)
//! zephyr-service run UID PID START_US   macOS: authorize one desktop lifetime
//! ```

#[cfg(target_os = "linux")]
mod nft;
#[cfg(target_os = "windows")]
mod server;

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "windows")]
    {
        server::main()
    }
    #[cfg(target_os = "macos")]
    {
        let args = std::env::args_os().skip(1);
        if zephyr_service::darwin::run(args).is_ok() {
            std::process::ExitCode::SUCCESS
        } else {
            std::process::ExitCode::FAILURE
        }
    }
    #[cfg(target_os = "linux")]
    {
        if nft::serve().is_ok() {
            std::process::ExitCode::SUCCESS
        } else {
            std::process::ExitCode::FAILURE
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        eprintln!("zephyr-service runs on Windows and macOS only");
        std::process::ExitCode::FAILURE
    }
}
