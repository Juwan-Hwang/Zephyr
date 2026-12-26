//! Tauri implementation of `CoreEventCallback` — bridges core events to Tauri's event system.

use std::sync::Arc;
use zephyr_core::event::{CoreEvent, CoreEventCallback, EventLevel, EventModule};

/// Tauri-specific implementation of `CoreEventCallback`.
///
/// Converts `CoreEvent` from the core crate into `BackendEvent` used by
/// the existing Tauri event pipeline, then forwards through `emit_backend_event()`.
pub struct TauriEventCallback;

impl CoreEventCallback for TauriEventCallback {
    fn on_event(&self, event: CoreEvent) {
        use crate::backend_event::{emit_backend_event, BackendEvent, BackendLevel};
        let level = match event.level {
            EventLevel::Fatal => BackendLevel::Fatal,
            EventLevel::Error => BackendLevel::Error,
            EventLevel::Warn => BackendLevel::Warn,
            EventLevel::Info => BackendLevel::Info,
        };
        emit_backend_event(&BackendEvent::new(
            level,
            convert_module(&event.module),
            event.code,
        ));
    }
}

/// Install the Tauri event callback as the global dispatcher for core events.
/// Call once during app setup, after `init_app_handle()`.
pub fn install_core_event_bridge() {
    zephyr_core::event::init_event_dispatcher(Arc::new(TauriEventCallback));
}

const fn convert_module(module: &EventModule) -> crate::backend_event::BackendModule {
    match module {
        EventModule::Core => crate::backend_event::BackendModule::Core,
        EventModule::Subscription => crate::backend_event::BackendModule::Subscription,
        EventModule::Prism => crate::backend_event::BackendModule::Prism,
        EventModule::Config => crate::backend_event::BackendModule::Config,
        EventModule::Plugin => crate::backend_event::BackendModule::Plugin,
        EventModule::System => crate::backend_event::BackendModule::System,
        EventModule::Updater => crate::backend_event::BackendModule::Updater,
        EventModule::Override => crate::backend_event::BackendModule::Override,
        EventModule::Rule => crate::backend_event::BackendModule::Rule,
        EventModule::Smart => crate::backend_event::BackendModule::Smart,
    }
}
