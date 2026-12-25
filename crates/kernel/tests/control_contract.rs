//! Contract tests for the Clash API dialects: the same assertions run over
//! each dialect's recorded answers.

use std::path::{Path, PathBuf};

use serde_json::Value;
use zephyr_kernel::{ClashDialect, ClashRequest, HttpMethod};

#[allow(clippy::expect_used)]
fn fixture(dialect: ClashDialect, name: &str) -> Value {
    let dir = match dialect {
        ClashDialect::Mihomo => "mihomo",
        ClashDialect::SingBox => "sing-box",
    };
    let path: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/control")
        .join(dir)
        .join(name);
    let text = std::fs::read_to_string(&path).expect("control fixture is present");
    serde_json::from_str(&text).expect("valid control fixture")
}

const DIALECTS: [ClashDialect; 2] = [ClashDialect::Mihomo, ClashDialect::SingBox];

#[test]
fn configs_answer_reports_mode_and_tun() {
    for dialect in DIALECTS {
        let configs = fixture(dialect, "configs.json");
        assert_eq!(dialect.config_mode(&configs), Some("rule"), "{dialect:?}");
        assert_eq!(
            dialect.config_tun_enabled(&configs),
            (dialect == ClashDialect::Mihomo).then_some(false),
            "{dialect:?}"
        );
        assert_eq!(
            dialect.config_tun_enabled(&serde_json::json!({"tun":{"enable":true}})),
            (dialect == ClashDialect::Mihomo).then_some(true)
        );
        assert_eq!(dialect.config_mode(&Value::Null), None);
        assert_eq!(dialect.config_tun_enabled(&serde_json::json!({})), None);
    }
}

#[test]
fn group_answer_reports_selection() {
    for dialect in DIALECTS {
        let group = fixture(dialect, "proxy_global.json");
        assert_eq!(dialect.proxy_now(&group), Some("Proxy"), "{dialect:?}");
        assert_eq!(dialect.proxy_now(&serde_json::json!({ "now": 1 })), None);
    }
}

#[test]
fn connections_answer_is_counted() {
    for dialect in DIALECTS {
        assert_eq!(
            dialect.connection_count(&fixture(ClashDialect::Mihomo, "connections.json")),
            Some(2)
        );
        for invalid in [
            serde_json::json!({}),
            serde_json::json!({"connections":false}),
        ] {
            assert_eq!(dialect.connection_count(&invalid), None);
        }
        // mihomo reports `null`, not `[]`, once every connection is closed.
        assert_eq!(
            dialect.connection_count(&fixture(dialect, "connections_empty.json")),
            Some(0),
            "{dialect:?}"
        );
    }
}

#[test]
fn managed_controls_require_a_real_selector_and_report_only_supported_facts() {
    let dialect = ClashDialect::SingBox;
    for proxy in [
        fixture(dialect, "synthetic_global.json"),
        serde_json::json!({"type":"Selector","now":"Proxy","all":["DIRECT"]}),
    ] {
        assert_eq!(dialect.proxy_now(&proxy), None);
    }
    assert_eq!(
        dialect.connection_count(&serde_json::json!({"connections":null})),
        None
    );
    assert_eq!(
        dialect.config_mode(&serde_json::json!({"mode":"Global"})),
        Some("global")
    );
    assert_eq!(
        dialect.config_mode(&serde_json::json!({"mode":"Other"})),
        None
    );
    assert!(dialect.patch_tun(true).is_none());
    assert!(dialect
        .put_configs(zephyr_kernel::ReloadSource::Inline("{}"))
        .is_none());
}

#[test]
fn requests_every_dialect_answers() {
    let requests = [
        (ClashRequest::version(), HttpMethod::Get, "/version"),
        (ClashRequest::get_configs(), HttpMethod::Get, "/configs"),
        (
            ClashRequest::patch_mode("rule"),
            HttpMethod::Patch,
            "/configs",
        ),
        (ClashRequest::proxies(), HttpMethod::Get, "/proxies"),
        (
            ClashRequest::proxy("GLOBAL"),
            HttpMethod::Get,
            "/proxies/GLOBAL",
        ),
        (
            ClashRequest::select("GLOBAL", "DIRECT"),
            HttpMethod::Put,
            "/proxies/GLOBAL",
        ),
        (
            ClashRequest::proxy_providers(),
            HttpMethod::Get,
            "/providers/proxies",
        ),
        (ClashRequest::rules(), HttpMethod::Get, "/rules"),
        (ClashRequest::connections(), HttpMethod::Get, "/connections"),
        (
            ClashRequest::close_all_connections(),
            HttpMethod::Delete,
            "/connections",
        ),
    ];
    for (request, method, path) in requests {
        assert_eq!(request.method, method, "{path}");
        assert_eq!(request.path_and_query(), path);
    }
}

/// Regenerate with `UPDATE_CLASH_FIXTURE=1` when the recorded API changes.
#[test]
fn desktop_normalization_contract() -> Result<(), Box<dyn std::error::Error>> {
    let dialect = ClashDialect::Mihomo;
    let config = fixture(dialect, "configs.json");
    let group = fixture(dialect, "proxy_global.json");
    let contract = serde_json::json!({
        "dialect": zephyr_kernel::Kernel::default().dialect(),
        "configs": { "mode": config.get("mode"), "tun": {"enable": config.pointer("/tun/enable")} },
        "proxies": { "proxies": { "GLOBAL": group } },
        "providers": { "providers": {} },
        "expected": {
            "mode": dialect.config_mode(&config),
            "tun": dialect.config_tun_enabled(&config),
            "selected": dialect.proxy_now(&group),
        }
    });
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/control/mihomo/desktop.json");
    if std::env::var("UPDATE_CLASH_FIXTURE").as_deref() == Ok("1") {
        std::fs::write(
            &path,
            format!("{}\n", serde_json::to_string_pretty(&contract)?),
        )?;
    }
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(path)?)?,
        contract
    );
    Ok(())
}
