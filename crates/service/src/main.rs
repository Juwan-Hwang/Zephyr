//! `zephyr-service`: the Windows service that runs the Zephyr core with
//! administrator rights for TUN mode. See the library docs for the design and
//! the trust model.
//!
//! ```text
//! zephyr-service.exe install     (elevated) install or upgrade the service
//!                                and allow the calling account to use it
//! zephyr-service.exe uninstall   (elevated) stop and remove the service
//! zephyr-service.exe run         the service entry point (used by the SCM)
//! ```

#[cfg(target_os = "windows")]
mod server;

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "windows")]
    {
        server::main()
    }
    #[cfg(not(target_os = "windows"))]
    {
        eprintln!("zephyr-service runs on Windows only");
        std::process::ExitCode::FAILURE
    }
}
