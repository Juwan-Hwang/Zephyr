//! Windows main-window subclass guard and process-lifetime session shutdown watcher.
//!
//! Provides two Windows-specific reliability guards:
//!
//! 1. **Main-window drag/resize guard (`SetWindowSubclass` on `"main"`)**:
//!    Works around a `tao 0.37.3` bug where `handle_os_dragging()` sets
//!    `WindowState::dragging = true` before posting `WM_NCLBUTTONDOWN`, and only
//!    clears it inside `WM_EXITSIZEMOVE`. When `DefWindowProcW` returns from
//!    `WM_NCLBUTTONDOWN` without entering a modal move/size loop (e.g. quick click
//!    released before the posted message is dequeued, or drag-resize on a maximized
//!    window), `WM_EXITSIZEMOVE` never fires and `dragging` stays `true` permanently,
//!    blocking all subsequent titlebar drags until a manual `WM_EXITSIZEMOVE`.
//!    This subclass detects that condition and forwards a synthetic `WM_EXITSIZEMOVE`
//!    to `tao`'s `WndProc` (a harmless no-op once upstream `tao` resets `dragging`).
//!
//! 2. **Process-lifetime session-shutdown watcher (`WM_ENDSESSION`)**:
//!    Creates a lightweight hidden top-level `WS_OVERLAPPED` window on the main UI
//!    thread so Windows `WM_ENDSESSION` broadcasts are received even in lightweight
//!    tray-only mode after the `"main"` window has been destroyed. When Windows
//!    confirms session teardown (`wparam != 0`), it immediately stops the `WebView2`
//!    watchdog and `NetworkCoordinator`, while ignoring cancelled shutdowns (`wparam == 0`).

#![cfg(target_os = "windows")]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use tauri::{AppHandle, Manager as _, WebviewWindow};
use windows_sys::Win32::Foundation::{GetLastError, SetLastError, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    DefSubclassProc, GetWindowSubclass, RemoveWindowSubclass, SetWindowSubclass,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowLongPtrW, IsWindow, RegisterClassW,
    SetWindowLongPtrW, GWLP_USERDATA, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTLEFT,
    HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, WM_ENDSESSION, WM_ENTERSIZEMOVE, WM_EXITSIZEMOVE,
    WM_NCDESTROY, WM_NCLBUTTONDOWN, WNDCLASSW, WS_OVERLAPPED,
};

/// Unique `comctl32` subclass identifier (`"ZEPH"`).
const MAIN_WINDOW_GUARD_SUBCLASS_ID: usize = 0x5A45_5048;

/// Ensures the process-lifetime hidden session-shutdown window is created at most once.
static SESSION_WATCHER_INSTALLED: AtomicBool = AtomicBool::new(false);

struct MainWindowGuardState {
    in_size_move: AtomicBool,
    exit_size_move_seq: AtomicU64,
    destroyed: AtomicBool,
}

impl MainWindowGuardState {
    const fn new() -> Self {
        Self {
            in_size_move: AtomicBool::new(false),
            exit_size_move_seq: AtomicU64::new(0),
            destroyed: AtomicBool::new(false),
        }
    }
}

/// Returns `true` for non-client hit-test codes that `tao`'s `handle_os_dragging()`
/// posts via `WM_NCLBUTTONDOWN` (`HTCAPTION` for titlebar drag, `HTLEFT..=HTBOTTOMRIGHT`
/// for border/corner drag-resize).
#[must_use]
const fn is_drag_or_resize_hit_test(wparam: WPARAM) -> bool {
    matches!(
        wparam,
        x if x == HTCAPTION as usize
            || x == HTLEFT as usize
            || x == HTRIGHT as usize
            || x == HTTOP as usize
            || x == HTTOPLEFT as usize
            || x == HTTOPRIGHT as usize
            || x == HTBOTTOM as usize
            || x == HTBOTTOMLEFT as usize
            || x == HTBOTTOMRIGHT as usize
    )
}

/// Install the Windows main-window drag/resize subclass guard on `window`.
///
/// Must be called on the UI thread that owns `window`'s HWND. Idempotent:
/// repeated calls for the same HWND are a no-op and never leak state.
pub(crate) fn install_main_window_guard(window: &WebviewWindow) {
    let Ok(raw_hwnd) = window.hwnd() else {
        return;
    };
    let hwnd = raw_hwnd.0 as HWND;
    let state = Arc::new(MainWindowGuardState::new());
    let _ = install_guard_on_hwnd(hwnd, state);
}

fn install_guard_on_hwnd(hwnd: HWND, state: Arc<MainWindowGuardState>) -> bool {
    if hwnd.is_null() {
        return false;
    }
    // SAFETY: `IsWindow` safely validates any HWND value.
    if unsafe { IsWindow(hwnd) } == 0 {
        return false;
    }

    let mut existing_ref_data: usize = 0;
    // SAFETY: `GetWindowSubclass` checks whether this exact `(proc, id)` subclass
    // is already installed on `hwnd` without mutating it.
    let already_installed = unsafe {
        GetWindowSubclass(
            hwnd,
            Some(main_window_guard_proc),
            MAIN_WINDOW_GUARD_SUBCLASS_ID,
            &mut existing_ref_data,
        )
    } != 0;
    if already_installed {
        return true;
    }

    let raw_ptr = Arc::into_raw(state);
    // SAFETY: `hwnd` is a valid window owned by the calling UI thread, `main_window_guard_proc`
    // has the `SUBCLASSPROC` ABI, and `raw_ptr` transfers one strong `Arc` reference to the
    // subclass until `WM_NCDESTROY` removes the subclass and drops it.
    let installed = unsafe {
        SetWindowSubclass(
            hwnd,
            Some(main_window_guard_proc),
            MAIN_WINDOW_GUARD_SUBCLASS_ID,
            raw_ptr as usize,
        )
    } != 0;
    if !installed {
        // SAFETY: `SetWindowSubclass` failed so it never took ownership of `raw_ptr`;
        // reclaim and drop it here to avoid leaking the `Arc`.
        drop(unsafe { Arc::from_raw(raw_ptr) });
        return false;
    }
    true
}

/// `comctl32` subclass window procedure wrapping `tao`'s main-window `WndProc`.
unsafe extern "system" fn main_window_guard_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    uid_subclass: usize,
    dw_ref_data: usize,
) -> LRESULT {
    if dw_ref_data == 0 {
        // SAFETY: Valid `DefSubclassProc` forwarding inside a subclass callback.
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }

    let state_ptr = dw_ref_data as *const MainWindowGuardState;
    // SAFETY: `dw_ref_data` owns a live strong reference to `MainWindowGuardState`
    // until `WM_NCDESTROY` removes the subclass. Incrementing the refcount before
    // `Arc::from_raw` gives this stack frame its own `Arc` clone so a re-entrant
    // `WM_NCDESTROY` inside `DefSubclassProc` can never cause a use-after-free.
    unsafe { Arc::increment_strong_count(state_ptr) };
    // SAFETY: Matches the strong-count increment directly above.
    let state = unsafe { Arc::from_raw(state_ptr) };

    match msg {
        WM_ENTERSIZEMOVE => {
            state.in_size_move.store(true, Ordering::Release);
            // SAFETY: Standard `DefSubclassProc` forwarding inside a subclass callback.
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }
        WM_EXITSIZEMOVE => {
            state.in_size_move.store(false, Ordering::Release);
            state.exit_size_move_seq.fetch_add(1, Ordering::AcqRel);
            // SAFETY: Standard `DefSubclassProc` forwarding inside a subclass callback.
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }
        WM_NCLBUTTONDOWN if is_drag_or_resize_hit_test(wparam) => {
            let seq_before = state.exit_size_move_seq.load(Ordering::Acquire);
            // SAFETY: Standard `DefSubclassProc` forwarding inside a subclass callback.
            // The modal move/size loop runs synchronously inside `DefWindowProcW`, so
            // any real drag has already delivered `WM_EXITSIZEMOVE` before this returns.
            let res = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };

            let saw_exit_size_move = state.exit_size_move_seq.load(Ordering::Acquire) != seq_before;
            let in_size_move = state.in_size_move.load(Ordering::Acquire);
            let destroyed = state.destroyed.load(Ordering::Acquire);
            // SAFETY: `IsWindow` safely validates any HWND value.
            let hwnd_still_valid = !destroyed && unsafe { IsWindow(hwnd) } != 0;
            if !saw_exit_size_move && !in_size_move && hwnd_still_valid {
                // `DefWindowProcW` returned without starting a move/size loop.
                // Forward a synthetic `WM_EXITSIZEMOVE` to the underlying `tao`
                // `WndProc` so `tao 0.37.3` clears `WindowState::dragging = false`
                // instead of leaving titlebar dragging permanently broken.
                // SAFETY: `hwnd` is verified valid and we are outside any modal
                // size/move loop; `DefSubclassProc` targets only underlying `WndProc`s.
                let _ = unsafe { DefSubclassProc(hwnd, WM_EXITSIZEMOVE, 0, 0) };
            }
            res
        }
        WM_NCDESTROY => {
            state.destroyed.store(true, Ordering::Release);
            // SAFETY: Removing the subclass inside `WM_NCDESTROY` before forwarding
            // to `DefSubclassProc` is the canonical `comctl32` cleanup order.
            let removed =
                unsafe { RemoveWindowSubclass(hwnd, Some(main_window_guard_proc), uid_subclass) }
                    != 0;
            if removed {
                // SAFETY: `RemoveWindowSubclass` succeeded for our installation, so we
                // uniquely reclaim the `Arc::into_raw` reference created in `install_guard_on_hwnd`.
                // This stack frame still owns its separate `state` clone until return.
                drop(unsafe { Arc::from_raw(state_ptr) });
            }
            // SAFETY: Standard `DefSubclassProc` forwarding inside a subclass callback.
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }
        _ => {
            // SAFETY: Standard `DefSubclassProc` forwarding inside a subclass callback.
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }
    }
}

/// Callback state stored on the process-lifetime hidden top-level window that
/// receives Windows `WM_ENDSESSION` broadcasts even in tray-only lightweight mode.
struct SessionShutdownState {
    on_confirmed_end_session: Box<dyn Fn() + Send + Sync>,
}

/// Create a hidden top-level `WS_OVERLAPPED` window on the main UI thread so
/// Windows `WM_ENDSESSION` broadcasts stop background workers even when
/// lightweight mode has destroyed the `"main"` `WebView` window.
///
/// Must be called on the main UI thread during application setup. Idempotent.
pub(crate) fn install_session_shutdown_watcher(app: &AppHandle) {
    if SESSION_WATCHER_INSTALLED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }

    let app_handle = app.clone();
    let state = Arc::new(SessionShutdownState {
        on_confirmed_end_session: Box::new(move || {
            crate::webview_recovery::stop_watchdog();
            if let Some(coordinator) =
                app_handle.try_state::<crate::network_coordinator::NetworkCoordinatorHandle>()
            {
                coordinator.shutdown();
            }
        }),
    });
    if create_session_shutdown_window("ZephyrSessionShutdownWatcher", state).is_none() {
        SESSION_WATCHER_INSTALLED.store(false, Ordering::Release);
    }
}

fn create_session_shutdown_window(
    class_name: &str,
    state: Arc<SessionShutdownState>,
) -> Option<HWND> {
    let class_utf16: Vec<u16> = class_name.encode_utf16().chain(Some(0)).collect();
    // SAFETY: Null module name returns the current executable's `HINSTANCE`.
    let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(session_shutdown_wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: std::ptr::null_mut(),
        hCursor: std::ptr::null_mut(),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class_utf16.as_ptr(),
    };
    // RegisterClassW may return 0 if the class is already registered in this process;
    // CreateWindowExW below validates whether window creation succeeds.
    // SAFETY: `wc` is fully initialized with a NUL-terminated class name.
    let _ = unsafe { RegisterClassW(&wc) };

    // Top-level hidden window (`parent = null`, `WS_OVERLAPPED`, not `WS_VISIBLE`,
    // and NOT `HWND_MESSAGE` which does not receive `WM_ENDSESSION` broadcasts).
    // SAFETY: Valid hidden top-level window on the calling UI thread.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_utf16.as_ptr(),
            class_utf16.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        return None;
    }

    let raw_ptr = Arc::into_raw(state);
    // Clear last error before `SetWindowLongPtrW` so a 0 return from an empty
    // initial slot can be distinguished from an actual Win32 error.
    // SAFETY: Updates only the calling thread's last-error code.
    unsafe {
        SetLastError(0);
    }
    // SAFETY: Stores one owned `Arc` reference in `GWLP_USERDATA`; reclaimed once on `WM_NCDESTROY`.
    let prev = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_ptr as isize) };
    // SAFETY: Reads the calling thread's last-error code set by `SetWindowLongPtrW`.
    let err = unsafe { GetLastError() };
    if prev == 0 && err != 0 {
        // SAFETY: Store failed so `GWLP_USERDATA` does not hold `raw_ptr`; reclaim and destroy window.
        drop(unsafe { Arc::from_raw(raw_ptr) });
        // SAFETY: `hwnd` was created on this thread above and is being cleaned up on failure.
        let _ = unsafe { DestroyWindow(hwnd) };
        return None;
    }
    Some(hwnd)
}

unsafe extern "system" fn session_shutdown_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ENDSESSION if wparam != 0 => {
            // SAFETY: Reads pointer stored by `create_session_shutdown_window`.
            let raw = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
            if raw != 0 {
                let ptr = raw as *const SessionShutdownState;
                // SAFETY: `GWLP_USERDATA` owns a live `Arc` until `WM_NCDESTROY`;
                // clone for this stack frame before invoking the callback.
                unsafe { Arc::increment_strong_count(ptr) };
                // SAFETY: Matches the increment directly above.
                let state = unsafe { Arc::from_raw(ptr) };
                (state.on_confirmed_end_session)();
            }
        }
        WM_NCDESTROY => {
            // SAFETY: Atomically clears `GWLP_USERDATA` and returns the previously stored pointer.
            let raw = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
            if raw != 0 {
                // SAFETY: Reclaims the single `Arc::into_raw` reference created in `create_session_shutdown_window`.
                drop(unsafe { Arc::from_raw(raw as *const SessionShutdownState) });
            }
        }
        _ => {}
    }
    // SAFETY: Standard `DefWindowProcW` fallback.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, PostMessageW, SendMessageW, TranslateMessage, HTCLIENT,
        HTCLOSE, HTMINBUTTON, MSG, PM_REMOVE, WS_OVERLAPPEDWINDOW,
    };

    struct MockTaoState {
        dragging: AtomicBool,
        exit_size_move_count: AtomicUsize,
        simulate_modal_loop: AtomicBool,
    }

    unsafe extern "system" fn mock_tao_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: `GWLP_USERDATA` stores a pointer to `MockTaoState` for the test window's lifetime.
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const MockTaoState;
        if !ptr.is_null() {
            // SAFETY: `ptr` remains live until after `DestroyWindow` returns in the test.
            let mock = unsafe { &*ptr };
            match msg {
                WM_EXITSIZEMOVE => {
                    mock.dragging.store(false, Ordering::SeqCst);
                    mock.exit_size_move_count.fetch_add(1, Ordering::SeqCst);
                    return 0;
                }
                WM_NCLBUTTONDOWN => {
                    if mock.simulate_modal_loop.load(Ordering::SeqCst) {
                        // Simulate Windows running a real modal move/size loop inside DefWindowProcW.
                        // SAFETY: Re-entrant `SendMessageW` to this window's own subclass chain.
                        let _ = unsafe { SendMessageW(hwnd, WM_ENTERSIZEMOVE, 0, 0) };
                        // SAFETY: Re-entrant `SendMessageW` ending the simulated move/size loop.
                        let _ = unsafe { SendMessageW(hwnd, WM_EXITSIZEMOVE, 0, 0) };
                        return 0;
                    }
                    // Otherwise delegate to real `DefWindowProcW` (with no mouse button held,
                    // Windows returns without entering a move/size loop).
                    // SAFETY: Standard `DefWindowProcW` fallback.
                    return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
                }
                _ => {}
            }
        }
        // SAFETY: Standard `DefWindowProcW` fallback.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn create_test_window(mock: &MockTaoState) -> HWND {
        static CLASS_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = CLASS_SEQ.fetch_add(1, Ordering::Relaxed);
        let class_name: Vec<u16> = format!("ZephyrGuardTestClass_{seq}\0")
            .encode_utf16()
            .collect();
        // SAFETY: Null module name returns the current executable's `HINSTANCE`.
        let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(mock_tao_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        // SAFETY: `wc` is fully initialized with a NUL-terminated class name.
        let atom = unsafe { RegisterClassW(&wc) };
        assert_ne!(atom, 0, "RegisterClassW failed");

        // SAFETY: Valid hidden top-level window on the test thread.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                class_name.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                200,
                150,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null(),
            )
        };
        assert!(!hwnd.is_null(), "CreateWindowExW failed");
        // SAFETY: Associates `mock` pointer with `hwnd`; cleared before `DestroyWindow`.
        let _ =
            unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, std::ptr::from_ref(mock) as isize) };
        hwnd
    }

    fn pump_messages(hwnd: HWND) {
        let mut msg = MSG {
            hwnd: std::ptr::null_mut(),
            message: 0,
            wParam: 0,
            lParam: 0,
            time: 0,
            pt: windows_sys::Win32::Foundation::POINT { x: 0, y: 0 },
        };
        // SAFETY: `PeekMessageW` reads queued messages for `hwnd` on the current thread.
        while unsafe { PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE) } != 0 {
            // SAFETY: Standard Win32 message dispatch.
            let _ = unsafe { TranslateMessage(&msg) };
            // SAFETY: Standard Win32 message dispatch.
            let _ = unsafe { DispatchMessageW(&msg) };
        }
    }

    #[test]
    fn hit_test_filter_matches_only_drag_and_resize_areas() {
        assert!(is_drag_or_resize_hit_test(HTCAPTION as usize));
        for code in [
            HTLEFT,
            HTRIGHT,
            HTTOP,
            HTTOPLEFT,
            HTTOPRIGHT,
            HTBOTTOM,
            HTBOTTOMLEFT,
            HTBOTTOMRIGHT,
        ] {
            assert!(is_drag_or_resize_hit_test(code as usize));
        }
        assert!(!is_drag_or_resize_hit_test(HTCLIENT as usize));
        assert!(!is_drag_or_resize_hit_test(HTCLOSE as usize));
        assert!(!is_drag_or_resize_hit_test(HTMINBUTTON as usize));
    }

    #[test]
    fn guard_synthesizes_exit_size_move_when_no_modal_loop_starts_and_frees_on_destroy() {
        let mock = MockTaoState {
            dragging: AtomicBool::new(false),
            exit_size_move_count: AtomicUsize::new(0),
            simulate_modal_loop: AtomicBool::new(false),
        };
        let hwnd = create_test_window(&mock);

        let guard_state = Arc::new(MainWindowGuardState::new());
        let weak_guard = Arc::downgrade(&guard_state);
        assert!(install_guard_on_hwnd(hwnd, Arc::clone(&guard_state)));
        // Second installation on the same HWND must be an idempotent no-op.
        assert!(install_guard_on_hwnd(
            hwnd,
            Arc::new(MainWindowGuardState::new())
        ));
        drop(guard_state);
        assert!(weak_guard.upgrade().is_some());

        // Case 1: Simulate tao 0.37.3 setting `dragging = true` and posting `WM_NCLBUTTONDOWN`
        // when no mouse button is held (DefWindowProcW returns without starting a move loop).
        mock.dragging.store(true, Ordering::SeqCst);
        // SAFETY: Posts a benign non-client hit-test click to our own hidden test window.
        let posted_first = unsafe { PostMessageW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION as usize, 0) };
        assert_ne!(posted_first, 0);
        pump_messages(hwnd);

        assert!(
            !mock.dragging.load(Ordering::SeqCst),
            "guard must synthesize WM_EXITSIZEMOVE so tao clears stuck dragging state"
        );
        assert_eq!(mock.exit_size_move_count.load(Ordering::SeqCst), 1);

        // Case 2: When a real modal move/size loop runs and emits WM_EXITSIZEMOVE itself,
        // the guard must NOT synthesize a duplicate WM_EXITSIZEMOVE.
        mock.simulate_modal_loop.store(true, Ordering::SeqCst);
        mock.dragging.store(true, Ordering::SeqCst);
        // SAFETY: Posts `WM_NCLBUTTONDOWN` to trigger our simulated modal loop.
        let posted_second = unsafe { PostMessageW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION as usize, 0) };
        assert_ne!(posted_second, 0);
        pump_messages(hwnd);

        assert!(!mock.dragging.load(Ordering::SeqCst));
        assert_eq!(
            mock.exit_size_move_count.load(Ordering::SeqCst),
            2,
            "guard must not synthesize a duplicate WM_EXITSIZEMOVE after a real move loop"
        );

        // Clean teardown: DestroyWindow triggers WM_NCDESTROY, removing the subclass and
        // releasing the sole remaining strong reference to `MainWindowGuardState`.
        // SAFETY: Clear user data pointer before destroying window.
        let _ = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
        // SAFETY: Destroys our test window on its owning thread.
        assert_ne!(unsafe { DestroyWindow(hwnd) }, 0);
        assert!(
            weak_guard.upgrade().is_none(),
            "MainWindowGuardState Arc must be freed on WM_NCDESTROY"
        );
    }

    #[test]
    fn session_shutdown_watcher_ignores_cancelled_shutdown_and_fires_on_confirmed_end_session() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let state = Arc::new(SessionShutdownState {
            on_confirmed_end_session: Box::new(move || {
                calls_cb.fetch_add(1, Ordering::SeqCst);
            }),
        });
        let weak_state = Arc::downgrade(&state);

        let hwnd = create_session_shutdown_window("ZephyrSessionWatcherTestClass", state)
            .expect("create_session_shutdown_window failed");

        // Cancelled shutdown (`wparam == 0`) must NOT invoke the callback.
        // SAFETY: Sends `WM_ENDSESSION` with `wparam = 0` to our own hidden test window.
        let _ = unsafe { SendMessageW(hwnd, WM_ENDSESSION, 0, 0) };
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // Confirmed shutdown (`wparam = 1`) must invoke the callback.
        // SAFETY: Sends `WM_ENDSESSION` with `wparam = 1` to our own hidden test window.
        let _ = unsafe { SendMessageW(hwnd, WM_ENDSESSION, 1, 0) };
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Destroying the window must reclaim `SessionShutdownState` without leaking.
        // SAFETY: Destroys our hidden test window on its owning thread.
        assert_ne!(unsafe { DestroyWindow(hwnd) }, 0);
        assert!(
            weak_state.upgrade().is_none(),
            "SessionShutdownState Arc must be freed on WM_NCDESTROY"
        );
    }
}
