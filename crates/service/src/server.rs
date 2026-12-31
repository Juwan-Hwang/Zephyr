//! The service binary (Windows only).

mod install;
mod launch;
mod pipe;
mod runtime;
mod snapshot;
mod token;
mod wfp;

use std::process::ExitCode;

/// The service's file layout.
fn layout() -> Result<zephyr_service::layout::Layout, String> {
    let data = zephyr_service::win::program_data().ok_or("missing system data folder")?;
    Ok(zephyr_service::layout::Layout::new(&data))
}

pub fn main() -> ExitCode {
    let command = std::env::args_os().nth(1);
    let result = match command.as_ref().and_then(|c| c.to_str()) {
        Some("run") => runtime::run_dispatcher(),
        Some("install") => install::install(),
        Some("uninstall") => install::uninstall(),
        _ => {
            eprintln!("usage: zephyr-service.exe install | uninstall | run");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(_failure) => {
            eprintln!("Zephyr service operation failed");
            ExitCode::FAILURE
        }
    }
}
