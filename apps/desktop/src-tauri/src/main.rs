// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    #[cfg(target_os = "macos")]
    {
        let mut args = std::env::args_os().skip(1);
        let action = args.next();
        if action.as_deref() == Some(std::ffi::OsStr::new("--kernel-filter-output")) {
            my_clash_gui_lib::kernel::supervisor::macos_root::filter_output();
            return;
        }
        if action.as_deref() == Some(std::ffi::OsStr::new("--kernel-process-time")) {
            let token = args
                .next()
                .and_then(|arg| arg.to_str()?.parse::<u32>().ok())
                .and_then(my_clash_gui_lib::kernel::supervisor::macos_root::process_timestamp);
            if let Some(timestamp) = token {
                println!("{timestamp}");
                return;
            }
            std::process::exit(1);
        }
    }
    my_clash_gui_lib::run();
}
