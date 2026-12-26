//! Prism events are diagnostics. Never pass script errors, profile IDs,
//! patch names, file names or arbitrary watcher text into the log viewer.
use clash_prism_extension::PrismEvent;
use serde_json::{json, Value};

pub(super) fn project(event: &PrismEvent) -> Value {
    match event {
        PrismEvent::PatchApplied { stats, .. } => json!({
            "type": "PatchApplied",
            "added": stats.added,
            "removed": stats.removed,
            "modified": stats.modified,
            "duration": format!("{} µs", stats.duration_us),
        }),
        PrismEvent::PatchFailed { .. } => json!({
            "type": "PatchFailed",
            "error": "Check the patch and the active profile.",
        }),
        PrismEvent::ConfigReloaded { success, .. } => json!({
            "type": "ConfigReloaded",
            "success": success,
        }),
        PrismEvent::RulesChanged {
            added,
            removed,
            modified,
        } => json!({
            "type": "RulesChanged",
            "added": added,
            "removed": removed,
            "modified": modified,
        }),
        PrismEvent::WatcherEvent { change_type, .. } => {
            let kind = match change_type.as_str() {
                "created" => "created",
                "removed" => "removed",
                "modified" => "modified",
                _ => "changed",
            };
            json!({"type": "WatcherEvent", "change_type": kind})
        }
        PrismEvent::WatcherStatus {
            running,
            watching_count,
        } => json!({
            "type": "WatcherStatus",
            "running": running,
            "watching_count": watching_count,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clash_prism_extension::PatchStats;

    #[test]
    fn only_status_statistics_and_fixed_labels_reach_the_viewer() {
        let hostile = || "secret\nhttps://token.invalid/profile".to_owned();
        for event in [
            PrismEvent::PatchFailed {
                patch_id: hostile(),
                error: hostile(),
            },
            PrismEvent::WatcherEvent {
                file: hostile(),
                change_type: hostile(),
            },
            PrismEvent::ConfigReloaded {
                success: false,
                message: hostile(),
            },
        ] {
            let payload = project(&event).to_string();
            assert!(!payload.contains("secret") && !payload.contains("token"));
        }
        let applied = PrismEvent::PatchApplied {
            patch_id: hostile(),
            stats: PatchStats {
                added: 1,
                removed: 2,
                modified: 3,
                duration_us: 4,
            },
        };
        assert_eq!(
            project(&applied),
            json!({
                "type": "PatchApplied", "added": 1, "removed": 2, "modified": 3, "duration": "4 µs"
            })
        );
    }
}
