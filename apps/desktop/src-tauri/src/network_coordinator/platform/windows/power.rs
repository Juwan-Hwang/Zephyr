//! The power callback never borrows the network watcher's IP Helper context.
use std::ffi::c_void;
use windows_sys::Win32::{
    Foundation::NO_ERROR,
    System::Power::{
        PowerRegisterSuspendResumeNotification, PowerUnregisterSuspendResumeNotification,
        DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, HPOWERNOTIFY,
    },
    UI::WindowsAndMessaging::{
        DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND,
    },
};

unsafe extern "system" fn notify(_: *const c_void, event: u32, _: *const c_void) -> u32 {
    match event {
        PBT_APMSUSPEND => super::network::power(true),
        PBT_APMRESUMEAUTOMATIC => super::network::power(false),
        PBT_APMRESUMESUSPEND if super::network::sleeping() => super::network::power(false),
        _ => (),
    }
    NO_ERROR
}

pub(super) struct Registration(HPOWERNOTIFY);

impl Registration {
    pub(super) fn start() -> Option<Self> {
        let mut params = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(notify),
            Context: std::ptr::null_mut(),
        };
        let mut handle = std::ptr::null_mut();
        // SAFETY: Win32 copies the callback and null context at registration.
        // The output slot is writable; no watcher data escapes into callbacks.
        let status = unsafe {
            PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                std::ptr::from_mut(&mut params).cast(),
                &mut handle,
            )
        };
        (status == NO_ERROR && !handle.is_null()).then(|| Self(handle as HPOWERNOTIFY))
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: Only a successful registration owns this handle, exactly once.
        unsafe { PowerUnregisterSuspendResumeNotification(self.0) };
    }
}
