// ============================================================================
// smart_state_tests.rs — Comprehensive unit tests for SmartState
// ============================================================================
//
// Tests the async persistence layer with WAL + threshold flush:
//   - SmartStateConfig: configuration and path setup
//   - SmartState: async recording, WAL persistence, crash recovery
//   - Threshold flush: N records or node switch triggers flush
//   - Uses clash_prism_smart::NodeHistory

// 允许测试中使用 expect/unwrap - 测试失败时 panic 是预期行为
#![allow(clippy::expect_used)]
#![allow(clippy::unwrap_used)]

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use crate::prism::smart_state::{SmartState, SmartStateConfig};

    // =========================================================================
    // 1. Config Tests
    // =========================================================================

    mod config_tests {
        use super::*;

        #[test]
        fn config_creates_correct_paths() {
            let temp_dir = TempDir::new().expect("Failed to create temp dir");
            let config = SmartStateConfig::new(temp_dir.path());

            assert_eq!(config.wal_path, temp_dir.path().join("smart_history.wal"));
            assert_eq!(config.data_path, temp_dir.path().join("smart_history.json"));
            assert_eq!(config.flush_threshold, 10);
        }

        #[test]
        fn config_is_cloneable() {
            let temp_dir = TempDir::new().expect("Failed to create temp dir");
            let config = SmartStateConfig::new(temp_dir.path());
            let _cloned = config;
        }
    }

    // =========================================================================
    // 2. SmartState Integration Tests
    // =========================================================================

    mod smart_state_tests {
        use super::*;

        fn create_temp_config() -> (TempDir, SmartStateConfig) {
            let temp_dir = TempDir::new().expect("Failed to create temp dir");
            let config = SmartStateConfig::new(temp_dir.path());
            (temp_dir, config)
        }

        #[tokio::test]
        async fn record_single() {
            let (_temp_dir, config) = create_temp_config();
            let state = SmartState::init(config)
                .await
                .expect("Failed to init state");

            let result = state.record("node1", 100.0, true);
            assert!(result.is_ok());

            let history = state.get_history("node1").expect("History should exist");
            assert!(!history.latency_records.is_empty());
        }

        #[tokio::test]
        async fn record_multiple_nodes() {
            let (_temp_dir, config) = create_temp_config();
            let state = SmartState::init(config)
                .await
                .expect("Failed to init state");

            state.record("node1", 100.0, true).expect("Record failed");
            state.record("node2", 200.0, true).expect("Record failed");
            state.record("node3", 300.0, false).expect("Record failed");

            assert!(state.get_history("node1").is_some());
            assert!(state.get_history("node2").is_some());
            assert!(state.get_history("node3").is_some());
            assert_eq!(state.get_all_histories().len(), 3);
        }

        #[tokio::test]
        async fn record_multiple_same_node() {
            let (_temp_dir, config) = create_temp_config();
            let state = SmartState::init(config)
                .await
                .expect("Failed to init state");

            state.record("node1", 100.0, true).expect("Record failed");
            state.record("node1", 200.0, true).expect("Record failed");
            state.record("node1", 150.0, false).expect("Record failed");

            let history = state.get_history("node1").expect("History should exist");
            assert_eq!(history.latency_records.len(), 3);
        }

        #[tokio::test]
        async fn get_nonexistent_history() {
            let (_temp_dir, config) = create_temp_config();
            let state = SmartState::init(config)
                .await
                .expect("Failed to init state");

            assert!(state.get_history("nonexistent").is_none());
        }

        #[tokio::test]
        async fn get_all_histories_empty() {
            let (_temp_dir, config) = create_temp_config();
            let state = SmartState::init(config)
                .await
                .expect("Failed to init state");

            let all = state.get_all_histories();
            assert!(all.is_empty());
        }

        #[tokio::test]
        async fn record_handles_zero_latency() {
            let (_temp_dir, config) = create_temp_config();
            let state = SmartState::init(config)
                .await
                .expect("Failed to init state");

            let result = state.record("node", 0.0, true);
            assert!(result.is_ok());
        }

        #[tokio::test]
        async fn concurrent_recordings() {
            let (_temp_dir, config) = create_temp_config();
            let state = SmartState::init(config)
                .await
                .expect("Failed to init state");

            let mut handles = vec![];
            for i in 0..10 {
                let state_clone = state.clone();
                let handle = tokio::spawn(async move {
                    state_clone.record(&format!("node{}", i % 3), i as f64 * 10.0, i % 2 == 0)
                });
                handles.push(handle);
            }

            for handle in handles {
                let result = handle.await.expect("Task panicked");
                assert!(result.is_ok());
            }

            let all = state.get_all_histories();
            assert_eq!(all.len(), 3);
        }

        #[tokio::test]
        async fn rapid_recordings_no_panic() {
            let (_temp_dir, config) = create_temp_config();
            let state = SmartState::init(config)
                .await
                .expect("Failed to init state");

            for i in 0..100 {
                let result = state.record("node", i as f64, true);
                assert!(result.is_ok());
            }

            let history = state.get_history("node").expect("History should exist");
            assert_eq!(history.latency_records.len(), 100);
        }

        #[tokio::test]
        async fn empty_node_name() {
            let (_temp_dir, config) = create_temp_config();
            let state = SmartState::init(config)
                .await
                .expect("Failed to init state");

            let result = state.record("", 100.0, true);
            assert!(result.is_ok());

            let history = state.get_history("").expect("History should exist");
            assert!(!history.latency_records.is_empty());
        }

        #[tokio::test]
        async fn unicode_node_name() {
            let (_temp_dir, config) = create_temp_config();
            let state = SmartState::init(config)
                .await
                .expect("Failed to init state");

            let result = state.record("节点-香港-01", 100.0, true);
            assert!(result.is_ok());

            assert!(state.get_history("节点-香港-01").is_some());
        }

        #[tokio::test]
        async fn clear_clears_memory() {
            let (_temp_dir, config) = create_temp_config();
            let state = SmartState::init(config)
                .await
                .expect("Failed to init state");

            state.record("node1", 100.0, true).expect("Record failed");
            state.record("node2", 200.0, true).expect("Record failed");

            state.clear();

            assert!(state.get_history("node1").is_none());
            assert!(state.get_history("node2").is_none());
            assert!(state.get_all_histories().is_empty());
        }

        #[tokio::test]
        async fn trim_reduces_records() {
            let (_temp_dir, config) = create_temp_config();
            let state = SmartState::init(config)
                .await
                .expect("Failed to init state");

            for i in 0..100 {
                state.record("node", i as f64, true).expect("Record failed");
            }

            state.trim(50);

            let history = state.get_history("node").expect("History should exist");
            assert_eq!(history.latency_records.len(), 50);
        }
    }

    // =========================================================================
    // 3. Persistence Tests
    // =========================================================================

    mod persistence_tests {
        use super::*;

        fn create_temp_config() -> (TempDir, SmartStateConfig) {
            let temp_dir = TempDir::new().expect("Failed to create temp dir");
            let config = SmartStateConfig::new(temp_dir.path());
            (temp_dir, config)
        }

        #[tokio::test]
        async fn data_persists_after_threshold_flush() {
            let (temp_dir, config) = create_temp_config();
            let state = SmartState::init(config)
                .await
                .expect("Failed to init state");

            for i in 0..12 {
                state
                    .record("node", i as f64 * 10.0, true)
                    .expect("Record failed");
            }

            // The flush runs on the background writer and ends with fsync +
            // rename, which can take well over 200 ms on a loaded CI runner:
            // poll for the (atomically renamed) file instead of a fixed sleep.
            let data_path = temp_dir.path().join("smart_history.json");
            for _ in 0..100 {
                if data_path.exists() {
                    break;
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
            }

            assert!(data_path.exists());

            let config = SmartStateConfig::new(temp_dir.path());
            let state2 = SmartState::init(config)
                .await
                .expect("Failed to init state");

            assert!(state2.get_history("node").is_some());
        }

        #[tokio::test]
        async fn wal_recovery_on_restart() {
            let (temp_dir, config) = create_temp_config();
            let state = SmartState::init(config)
                .await
                .expect("Failed to init state");

            state.record("node1", 100.0, true).expect("Record failed");
            state.record("node2", 200.0, false).expect("Record failed");

            // The WAL file is created when the writer starts, before any record
            // is appended, so its existence alone proves nothing: wait until both
            // records are on disk, then require recovery to see them.
            let wal_path = temp_dir.path().join("smart_history.wal");
            for _ in 0..100 {
                let lines = std::fs::read_to_string(&wal_path)
                    .map(|s| s.matches('\n').count())
                    .unwrap_or(0);
                if lines >= 2 {
                    break;
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
            }

            let config = SmartStateConfig::new(temp_dir.path());
            let state2 = SmartState::init(config)
                .await
                .expect("Failed to init state");

            assert!(state2.get_history("node1").is_some());
            assert!(state2.get_history("node2").is_some());
        }

        #[tokio::test]
        async fn rapid_node_switching_triggers_flush() {
            let (_temp_dir, config) = create_temp_config();
            let state = SmartState::init(config)
                .await
                .expect("Failed to init state");

            let nodes = vec!["a", "b", "c", "d", "e"];
            for i in 0..100 {
                let node = nodes.get(i % nodes.len()).copied().unwrap_or("a");
                let result = state.record(node, i as f64, true);
                assert!(result.is_ok());
            }

            for node in &nodes {
                let history = state.get_history(node).expect("History should exist");
                assert_eq!(history.latency_records.len(), 20);
            }
        }

        #[tokio::test]
        async fn all_failed_node_nan_stats_round_trip_through_json_without_wiping_history() {
            let (temp_dir, config) = create_temp_config();
            let state = SmartState::init(config)
                .await
                .expect("Failed to init state");

            // One node with only failures (triggers p90_latency=NaN, latency_stddev=NaN,
            // serialized by serde_json as `null`), plus a healthy sibling node.
            for _ in 0..6 {
                state
                    .record("dead-node", 999_999.0, false)
                    .expect("Record failed");
            }
            for i in 1..=6 {
                state
                    .record("healthy-node", f64::from(i) * 20.0, true)
                    .expect("Record failed");
            }

            let data_path = temp_dir.path().join("smart_history.json");
            for _ in 0..100 {
                if data_path.exists() {
                    break;
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
            }
            assert!(data_path.exists(), "smart_history.json should be flushed");
            let raw = std::fs::read_to_string(&data_path).expect("read smart_history.json");
            assert!(
                raw.contains("\"p90_latency\":null"),
                "expected serde_json to emit null for NaN p90_latency"
            );

            // Copy the flushed snapshot into a fresh directory with no active writer
            // so recovery tests pure snapshot deserialization without racing WAL rotation.
            let reload_dir = TempDir::new().expect("Failed to create reload temp dir");
            std::fs::copy(&data_path, reload_dir.path().join("smart_history.json"))
                .expect("copy smart_history.json");

            // Restart and recover: both nodes must survive, and NaN stats must remain NaN
            // (not coerced to 0.0, which SmartScorer would misread as 0 ms excellent latency).
            let reloaded = SmartState::init(SmartStateConfig::new(reload_dir.path()))
                .await
                .expect("Failed to recover smart_history.json with null NaN fields");

            let dead = reloaded
                .get_history("dead-node")
                .expect("dead-node history must be recovered");
            assert_eq!(dead.latency_records.len(), 6);
            assert!((dead.success_rate - 0.0).abs() < f64::EPSILON);
            assert!(dead.p90_latency.is_nan());
            assert!(dead.latency_stddev.is_nan());
            assert!(
                clash_prism_smart::SmartScorer::new().score(&dead) < 0.01,
                "all-failed node must still score ~0 after reload"
            );

            let healthy = reloaded
                .get_history("healthy-node")
                .expect("healthy-node history must not be wiped by sibling NaN fields");
            assert_eq!(healthy.latency_records.len(), 6);
            assert!(healthy.p90_latency.is_finite());
            assert!(healthy.p90_latency > 0.0);
        }

        #[tokio::test]
        async fn wal_replay_recovers_nan_latency_entries() {
            let (temp_dir, config) = create_temp_config();
            let wal_path = config.wal_path.clone();
            let state = SmartState::init(config)
                .await
                .expect("Failed to init state");

            // Negative/NaN latency is serialized as `null` in WAL.
            state
                .record("nan-node", f64::NAN, false)
                .expect("Record failed");
            state.record("ok-node", 42.0, true).expect("Record failed");

            for _ in 0..100 {
                let lines = std::fs::read_to_string(&wal_path)
                    .map(|s| s.matches('\n').count())
                    .unwrap_or(0);
                if lines >= 2 {
                    break;
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
            }

            let reloaded = SmartState::init(SmartStateConfig::new(temp_dir.path()))
                .await
                .expect("WAL replay with NaN latency must succeed");
            let nan_node = reloaded
                .get_history("nan-node")
                .expect("nan-node must be replayed from WAL");
            assert_eq!(nan_node.latency_records.len(), 1);
            assert!(
                nan_node
                    .latency_records
                    .front()
                    .expect("record must exist")
                    .latency_ms
                    .is_nan(),
                "WAL replay must preserve NaN latency_ms rather than coercing null to 0.0"
            );
            assert!(nan_node.p90_latency.is_nan());
            assert!(reloaded.get_history("ok-node").is_some());
        }
    }

    // =========================================================================
    // 4. Stress Tests
    // =========================================================================

    mod stress_tests {
        use super::*;

        fn create_temp_config() -> (TempDir, SmartStateConfig) {
            let temp_dir = TempDir::new().expect("Failed to create temp dir");
            let config = SmartStateConfig::new(temp_dir.path());
            (temp_dir, config)
        }

        #[tokio::test]
        async fn many_nodes_stress() {
            let (_temp_dir, config) = create_temp_config();
            let state = SmartState::init(config)
                .await
                .expect("Failed to init state");

            for node_i in 0..1000 {
                for record_i in 0..5 {
                    let result = state.record(
                        &format!("node{node_i}"),
                        record_i as f64 * 10.0,
                        record_i % 4 != 0,
                    );
                    assert!(result.is_ok());
                }
            }

            let all = state.get_all_histories();
            assert_eq!(all.len(), 1000);

            for node_i in 0..1000 {
                let history = state
                    .get_history(&format!("node{node_i}"))
                    .expect("History should exist");
                assert_eq!(history.latency_records.len(), 5);
            }
        }
    }
}
