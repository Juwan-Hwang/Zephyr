//! The service binary (Windows only).

mod install;
mod launch;
mod log;
mod pipe;
mod runtime;
mod token;

use std::process::ExitCode;

/// The service's file layout.
fn layout() -> zephyr_service::layout::Layout {
    zephyr_service::layout::Layout::new(&zephyr_service::win::program_data())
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
        Err(e) => {
            log::write(&format!("{command:?} failed: {e}"));
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
