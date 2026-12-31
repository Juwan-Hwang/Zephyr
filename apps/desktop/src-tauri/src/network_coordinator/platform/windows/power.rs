//! The power callback never borrows the network watcher's IP Helper context.
use std::ffi::c_void;
use windows_sys::Win32::{
    Foundation::NO_ERROR,
    System::Power::{
        PowerRegisterSuspendResumeNotification, PowerUnregisterSuspendResumeNotification,
        DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, HPOWERNOTIFY,
    },
    System::{SystemInformation::GetTickCount64, WindowsProgramming::QueryUnbiasedInterruptTime},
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

struct Registration(HPOWERNOTIFY);

impl Registration {
    fn start() -> Option<Self> {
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

// Uptime includes suspend; unbiased interrupt time counts only awake time.
// Neither clock follows wall-clock adjustments or changes in network address.
fn suspended_ms() -> Option<u64> {
    let mut awake = 0;
    // SAFETY: the output is a writable u64, not retained by Windows.
    if unsafe { QueryUnbiasedInterruptTime(&mut awake) } == 0 {
        return None;
    }
    // SAFETY: reading system uptime takes no arguments or handles.
    let uptime = unsafe { GetTickCount64() };
    Some(uptime.saturating_sub(awake / 10_000))
}

fn missed_wake(previous: Option<u64>, current: Option<u64>) -> bool {
    // Leave room for clock granularity and the two separate reads.
    previous
        .zip(current)
        .is_some_and(|(old, new)| new.saturating_sub(old) > 100)
}

pub(super) struct Watch {
    registration: Option<Registration>,
    suspended: Option<u64>,
}

impl Watch {
    pub(super) fn start() -> Self {
        let suspended = suspended_ms();
        let registration = Registration::start();
        if registration.is_none() {
            emit_warn!(
                System,
                SYS_NETWORK_COORDINATOR_ERROR,
                "Windows power notifications unavailable; polling for resume and retrying registration"
            );
        }
        Self {
            registration,
            suspended,
        }
    }

    pub(super) fn poll(&mut self) {
        if self.registration.is_some() {
            return;
        }
        self.registration = Registration::start();
        let current = suspended_ms();
        if missed_wake(self.suspended, current) && !super::network::sleeping() {
            super::network::power(false);
        }
        if current.is_some() {
            self.suspended = current;
        }
    }
}

#[cfg(test)]
#[test]
fn fallback_detects_suspend_without_an_address_event() {
    assert!(!missed_wake(None, Some(2000)));
    assert!(!missed_wake(Some(2000), Some(2016)));
    assert!(!missed_wake(Some(2016), Some(2000)));
    assert!(missed_wake(Some(2000), Some(62000)));
    assert!(!missed_wake(Some(62000), Some(62000)));
}

impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: Only a successful registration owns this handle, exactly once.
        unsafe { PowerUnregisterSuspendResumeNotification(self.0) };
    }
}
