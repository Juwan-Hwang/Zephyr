use serde::Serialize;
use std::collections::HashMap;
use std::sync::Mutex;
use tauri::{command, AppHandle, State};
use tauri_plugin_global_shortcut::{GlobalShortcutExt as _, Shortcut, ShortcutState};

/// Maximum number of global shortcuts allowed.
const MAX_SHORTCUTS: usize = 20;

/// Payload sent to the frontend when a global shortcut is triggered.
#[derive(Debug, Clone, Serialize)]
pub struct ShortcutPayload {
    pub action: String,
}

/// Internal state tracking registered shortcuts.
pub struct ShortcutRegistry(Mutex<HashMap<String, String>>);

impl Default for ShortcutRegistry {
    fn default() -> Self {
        Self(Mutex::new(HashMap::new()))
    }
}

/// The actions the frontend can bind (`SUPPORTED_ACTIONS` in
/// `src/ui/global-shortcut.js`).
const KNOWN_ACTIONS: [&str; 6] = [
    "toggle-window",
    "toggle-proxy",
    "toggle-tun",
    "mode-rule",
    "mode-global",
    "mode-direct",
];

/// The supported action named `action`, or `None` for anything else.
#[must_use]
pub fn known_action(action: &str) -> Option<&'static str> {
    KNOWN_ACTIONS.iter().copied().find(|known| *known == action)
}

/// Register a global shortcut.
///
/// `action` is a human-readable identifier (e.g. "toggle-window").
/// `accelerator` is a Tauri shortcut string (e.g. "CmdOrCtrl+Shift+Z").
const MAX_ACTION_LEN: usize = 64;
const MAX_ACCELERATOR_LEN: usize = 128;

#[command]
#[allow(clippy::needless_pass_by_value)]
pub fn register_shortcut(
    app: AppHandle,
    state: State<'_, ShortcutRegistry>,
    action: String,
    accelerator: String,
) -> Result<(), String> {
    // Input validation
    if action.len() > MAX_ACTION_LEN {
        return Err(format!("Action too long (max {MAX_ACTION_LEN} chars)"));
    }
    if accelerator.len() > MAX_ACCELERATOR_LEN {
        return Err(format!(
            "Accelerator too long (max {MAX_ACCELERATOR_LEN} chars)"
        ));
    }

    // S2: Enforce maximum shortcut count
    {
        let map = state
            .0
            .lock()
            .map_err(|e| format!("Failed to lock state: {e}"))?;
        if map.len() >= MAX_SHORTCUTS && !map.contains_key(&action) {
            return Err(format!(
                "Maximum number of shortcuts ({MAX_SHORTCUTS}) reached. Unregister a shortcut first."
            ));
        }
    }

    let shortcut: Shortcut = accelerator
        .parse::<Shortcut>()
        .map_err(|e| format!("Invalid shortcut: {e}"))?;

    // Release the previous binding for this action first. If the OS keeps
    // it, stop here: replacing the entry would leave that key live but
    // untracked, so nothing could release it later.
    let previous = state
        .0
        .lock()
        .map_err(|e| format!("Failed to lock state: {e}"))?
        .get(&action)
        .cloned();
    // Already bound to this very key: keep it. Releasing it only to bind it
    // again could lose a working key if the second step failed (a rejected
    // change restores the old key this way).
    if previous.as_deref() == Some(accelerator.as_str()) {
        return Ok(());
    }
    if let Some(old_accel) = previous {
        if let Ok(old_shortcut) = old_accel.parse::<Shortcut>() {
            release(&app, old_shortcut)?;
        }
        // The old key is gone: drop its entry now, so a failed registration
        // below leaves the registry matching what the OS holds.
        let mut registry = state
            .0
            .lock()
            .map_err(|e| format!("Failed to lock state: {e}"))?;
        if registry.get(&action) == Some(&old_accel) {
            registry.remove(&action);
        }
    }

    let action_clone = action.clone();
    app.global_shortcut()
        .on_shortcut(shortcut, move |app_handle, _shortcut, event| {
            if event.state() == ShortcutState::Pressed {
                crate::backend_event::emit_to_main(
                    app_handle,
                    "global-shortcut",
                    ShortcutPayload {
                        action: action_clone.clone(),
                    },
                );
            }
        })
        .map_err(|e| format!("Failed to register shortcut: {e}"))?;

    state
        .0
        .lock()
        .map_err(|e| format!("Failed to lock state: {e}"))?
        .insert(action, accelerator);
    Ok(())
}

/// Unregister a previously registered global shortcut by action name.
#[command]
#[allow(clippy::needless_pass_by_value)]
pub fn unregister_shortcut(
    app: AppHandle,
    state: State<'_, ShortcutRegistry>,
    action: String,
) -> Result<(), String> {
    // The entry stays until the OS has let go of the key: a failed release
    // can then be retried (turning shortcuts off releases every entry).
    let accelerator = state
        .0
        .lock()
        .map_err(|e| format!("Failed to lock state: {e}"))?
        .get(&action)
        .cloned()
        .ok_or_else(|| format!("Shortcut '{action}' not registered"))?;

    let shortcut: Shortcut = accelerator
        .parse()
        .map_err(|e| format!("Invalid shortcut: {e}"))?;

    release(&app, shortcut)?;

    // Only the entry released here: a registration in between keeps its own.
    {
        let mut registry = state
            .0
            .lock()
            .map_err(|e| format!("Failed to lock state: {e}"))?;
        if registry.get(&action) == Some(&accelerator) {
            registry.remove(&action);
        }
    }

    Ok(())
}

/// Release `shortcut` from the OS. A key the plugin no longer holds counts as
/// released, so an entry whose key an earlier call already let go of can
/// still be cleared instead of failing forever.
fn release(app: &AppHandle, shortcut: Shortcut) -> Result<(), String> {
    let manager = app.global_shortcut();
    match manager.unregister(shortcut) {
        Ok(()) => Ok(()),
        Err(_) if !manager.is_registered(shortcut) => Ok(()),
        Err(e) => Err(format!("Failed to unregister shortcut: {e}")),
    }
}
