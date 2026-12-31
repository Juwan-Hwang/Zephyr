use super::{Base, Issue, Value};
type Test = Result<(), Box<dyn std::error::Error>>;
fn field<'a>(
    root: &'a Value,
    section: &str,
    index: usize,
    key: &str,
) -> Result<&'a Value, &'static str> {
    root.get(section)
        .and_then(|list| list.get(index))
        .and_then(|v| v.get(key))
        .ok_or("missing field")
}

const BASE: &str = "# 订阅 🚀\r\nproxies:\r\n  - {name: A, type: http, server: a.test, port: 80} # keep\r\nproxy-groups:\r\n  - {name: G, type: select, proxies: [A, DIRECT]}\r\nrules: ['MATCH,G'] # tail";
const EXTRA: &str = r#"{"outbounds":[{"type":"http","tag":"A","server":"other.test","server_port":80},{"type":"naive","tag":"B","server":"b.test","server_port":443,"username":"u","password":"p","detour":"A","tls":{"enabled":true}}]}"#;

#[test]
fn pass_rule_is_a_builtin_for_both_groups_and_rules() -> Test {
    let primary = BASE
        .replace("[A, DIRECT]", "[DIRECT, PASS-RULE]")
        .replace("MATCH,G", "MATCH,PASS-RULE");
    let graft = Base::parse(primary.clone())?.graft_variants(EXTRA)?;
    assert_eq!(graft.added, 2);
    assert!(graft.text.contains("[DIRECT, PASS-RULE]"));
    assert!(graft.text.ends_with("rules: ['MATCH,PASS-RULE'] # tail"));
    assert!(!graft.text.contains("name: PASS-RULE"));
    let opts = submorph::ConvertOptions::default();
    let mihomo = submorph::convert(&graft.text, "mihomo", &opts)?;
    let rendered: Value = serde_yaml::from_str(&mihomo.output)?;
    let members = field(&rendered, "proxy-groups", 0, "proxies")?;
    let rules = rendered.get("rules").ok_or("missing rules")?;
    assert_eq!(members.get(1).and_then(Value::as_str), Some("PASS-RULE"));
    assert_eq!(
        rules.get(0).and_then(Value::as_str),
        Some("MATCH,PASS-RULE")
    );
    for target in ["sing-box", "xray", "shadowrocket"] {
        let converted = submorph::convert(&graft.text, target, &opts)?;
        assert!(!converted.output.contains("PASS-RULE"), "{target}");
        let diagnostics = &converted.diagnostics.items;
        for category in ["group ", "rule "] {
            assert!(
                diagnostics.iter().any(|d| d.location.starts_with(category)
                    && d.message.contains("PASS-RULE exists only in mihomo")),
                "{target}: {category}"
            );
        }
        assert!(
            !diagnostics
                .iter()
                .any(|d| d.message.contains("does not exist")),
            "{target}"
        );
    }
    let json = serde_json::to_string(&serde_yaml::from_str::<Value>(&primary)?)?;
    Base::parse(json.replace("PASS-RULE", r"PASS-\u0052ULE"))?;
    assert!(Base::parse(primary.replace("MATCH,PASS-RULE", "MATCH,missing")).is_err());
    assert!(Base::parse(primary.replace("PASS-RULE]", "missing]")).is_err());
    Ok(())
}

#[test]
fn explicit_global_is_a_selector_not_a_reserved_proxy() -> Test {
    let primary = BASE
        .replace("name: G,", "name: GLOBAL,")
        .replace("MATCH,G", "MATCH,GLOBAL");
    Base::parse(primary.clone())?;
    for invalid in [
        primary.replace("[A, DIRECT]", "[GLOBAL]"),
        primary.replace("[A, DIRECT]", "[missing]"),
        primary.replace("name: A,", "name: GLOBAL,"),
        primary.replace("name: GLOBAL,", "name: DIRECT,"),
        primary.replace("type: select", "type: fallback"),
        primary.replace(
            "proxy-groups:",
            "proxy-groups:\n  - {name: GLOBAL, type: select, proxies: [DIRECT]}",
        ),
    ] {
        assert!(Base::parse(invalid).is_err());
    }
    Ok(())
}

#[test]
fn collision_and_chain_follow_the_source_without_rewriting_original_lines() -> Test {
    let graft = Base::parse(BASE.to_owned())?.graft_variants(EXTRA)?;
    assert_eq!((graft.added, graft.variants), (2, 0));
    assert!(graft
        .text
        .starts_with(BASE.split("proxy-groups:").next().ok_or("header")?));
    assert!(graft.text.ends_with("rules: ['MATCH,G'] # tail"));
    assert!(!graft.text.replace("\r\n", "").contains('\n'));
    let root: Value = serde_yaml::from_str(&graft.text)?;
    assert_eq!(field(&root, "proxies", 1, "name")?, "A 2");
    assert_eq!(field(&root, "proxies", 2, "type")?, "naive");
    assert_eq!(field(&root, "proxies", 2, "dialer-proxy")?, "A 2");
    assert_eq!(field(&root, "proxies", 2, "x-origin")?, "sing-box");
    assert_eq!(
        field(&root, "proxy-groups", 0, "proxies")?,
        &serde_yaml::to_value(["A", "DIRECT", "A 2", "B"])?
    );
    assert!(!graft.text.contains("zephyr-source-index"));
    Ok(())
}

#[test]
fn fill_ins_and_fingerprints_only_affect_the_second_target() -> Test {
    let second = r#"{"outbounds":[{"type":"trojan","tag":"z","server":"a.test","server_port":443,"password":"p","tls":{"enabled":true,"server_name":"z.test","utls":{"enabled":true,"fingerprint":"firefox"}}}]}"#;
    for base in [
        "proxies: [{name: A, type: trojan, server: a.test, port: 443, password: p, client-fingerprint: chrome}]\n# END",
        "proxies:\n- name: A\n  type: trojan\n  server: a.test\n  port: 443\n  password: p\n# END",
    ] {
        let graft = Base::parse(base.to_owned())?.graft_variants(second)?;
        assert_eq!((graft.added,graft.variants),(0,1));
        assert!(graft.text.ends_with("# END"));
        let mut root: Value = serde_yaml::from_str(&graft.text)?;
        let node = root.get_mut("proxies").and_then(|list|list.get_mut(0)).ok_or("base")?;
        let variant = super::super::target_form(node,"sing-box").ok_or("variant")?;
        assert_eq!(variant.get("client-fingerprint").ok_or("fingerprint")?, "firefox");
        assert_eq!(variant.get("sni").ok_or("sni")?, "z.test");
        node.as_mapping_mut().ok_or("node")?.remove("x-variants");
        assert_eq!(root,serde_yaml::from_str::<Value>(base)?);
    }
    Ok(())
}

#[test]
fn never_imports_providers_or_repairs_broken_sources() -> Test {
    assert!(Base::parse("proxies: [broken".to_owned()).is_err());
    assert!(Base::parse(BASE.replace("MATCH,G", "MATCH,B")).is_err());
    assert!(Base::parse(BASE.to_owned())?
        .graft_variants(&EXTRA.replace("\"detour\":\"A\"", "\"detour\":\"missing\""))
        .is_err());
    let graft = Base::parse(BASE.to_owned())?.graft_variants("proxies: [{name: new, type: http, server: host.test, port: 80}]\nproxy-providers: {private: {type: http, url: 'https://other.test/token'}}\nrules: ['MATCH,DIRECT']")?;
    assert_eq!(graft.added, 1);
    assert!(!graft.text.contains("other.test") && !graft.text.contains("MATCH,DIRECT"));
    assert!(matches!(
        Base::parse(BASE.replace("- {name: A", "- &node {name: A"))?.graft_variants(EXTRA),
        Err(Issue::Layout)
    ));
    Ok(())
}

#[test]
fn compact_nodes_and_block_groups_only_extend_all_member_groups() -> Test {
    let base = "proxies: [{name: A, type: http, server: a.test, port: 80}, {name: B, type: http, server: b.test, port: 80}]\nproxy-groups:\n- name: 全部\n  type: select\n  proxies:\n    - A\n    - B\n- {name: 部分, type: select, proxies: [A]}";
    let graft = Base::parse(base.to_owned())?
        .graft_variants("proxies: [{name: Z, type: http, server: z.test, port: 80}]")?;
    assert!(graft
        .text
        .ends_with("- {name: 部分, type: select, proxies: [A]}"));
    let root: Value = serde_yaml::from_str(&graft.text)?;
    assert_eq!(
        field(&root, "proxy-groups", 0, "proxies")?
            .get(2)
            .ok_or("member")?,
        "Z"
    );
    Ok(())
}

#[test]
fn managed_import_preserves_the_primary_route_and_discards_no_rejections() -> Test {
    let source = r#"{"outbounds":[{"tag":"choose","type":"selector","outbounds":["bypass","n"],"default":"n"},{"tag":"bypass","type":"direct"},{"type":"naive","tag":"n","server":"n.test","server_port":443,"username":"u","password":"p","tls":{"enabled":true}}],"route":{"rules":[{"domain":"blocked.test","action":"reject"}]}}"#;
    let text = super::managed_subscription(source)?;
    let root: Value = serde_yaml::from_str(&text)?;
    assert_eq!(field(&root, "proxies", 0, "type")?, "naive");
    assert_eq!(field(&root, "proxies", 0, "x-origin")?, "sing-box");
    assert_eq!(
        field(&root, "proxy-groups", 0, "proxies")?,
        &serde_yaml::to_value(["n", "DIRECT"])?
    );
    assert_eq!(
        root.get("rules").ok_or("rules")?,
        &serde_yaml::to_value(["DOMAIN,blocked.test,REJECT", "MATCH,choose"])?
    );
    for bad in [
        source.replace("\"route\":", "\"inbounds\":[],\"route\":"),
        source.replace("\"domain\":", "\"protocol\":\"dns\",\"domain\":"),
        source.replace("\"default\":\"n\"", "\"default\":\"missing\""),
        source.replace("\"bypass\",\"type\"", "\"n\",\"type\""),
        source.replace("[\"bypass\",", "[\"DIRECT\","),
        source.replace("\"action\":\"reject\"", "\"outbound\":\"DIRECT\""),
    ] {
        assert!(super::managed_subscription(&bad).is_err());
    }
    Ok(())
}

#[test]
fn managed_ini_sources_preserve_their_group_and_rule() -> Test {
    for (family, proxy) in [
        ("surge", "http, a.test, 80"),
        ("loon", "Shadowsocks,a.test,443,aes-128-gcm,\"example\""),
    ] {
        let text = format!("[Proxy]\nA = {proxy}\n[Proxy Group]\nG = select, A\n[Rule]\nFINAL,G\n");
        let yaml = super::managed_subscription(&text)?;
        let root: Value = serde_yaml::from_str(&yaml)?;
        assert_eq!(field(&root, "proxies", 0, "x-origin")?, family);
        assert_eq!(
            root.get("rules").ok_or("rules")?,
            &serde_yaml::to_value(["MATCH,G"])?
        );
    }
    Ok(())
}

#[test]
fn managed_ini_never_discards_host_settings() -> Test {
    for proxy in [
        "http, a.test, 80",
        "Shadowsocks,a.test,443,aes-128-gcm,\"example\"",
    ] {
        let body = format!("[Proxy]\nA = {proxy}\n[Rule]\nFINAL,A\n");
        let prefix = "[General]\n# loglevel = info\n; ipv6 = false\n// comment\n";
        super::managed_subscription(&format!("{prefix}{body}"))?;
        for entry in [
            "http-listen = 127.0.0.1:8080",
            "socks5-listen = 192.0.2.1:1080",
            "external-controller-access = example@127.0.0.1:9090",
            "allow-wifi-access = false",
            "wifi-access-http-port = 8080",
            "wifi-access-socks5-port = 1080",
            "allow-lan = true",
            "bind-address = 192.0.2.1",
            "dns-server = 192.0.2.1",
            "loglevel = warning",
            "log-level = info",
            "ipv6 = false",
            "ip-mode = prefer-v6",
            "proxy-test-url = https://a.test/",
            "http-listen = invalid",
        ] {
            let text = format!("{prefix}{entry}\n{body}");
            assert!(super::managed_subscription(&text).is_err(), "{entry}");
        }
    }
    Ok(())
}

#[test]
fn secondary_and_managed_import_cannot_request_a_local_trust_file() -> Test {
    let text = r#"{"outbounds":[{"type":"naive","tag":"n","server":"n.test","server_port":443,"tls":{"enabled":true,"certificate_path":"local.pem"}}]}"#;
    assert!(super::managed_subscription(text).is_err());
    assert!(Base::parse(BASE.to_owned())?.graft_variants(text).is_err());
    Ok(())
}

#[test]
fn native_nodes_must_reproduce_the_original_fields_in_both_answers() -> Test {
    let valid = r#"{"outbounds":[{"type":"http","tag":"remote","server":"a.test","server_port":443,"tls":{"enabled":true}}]}"#;
    assert!(super::managed_subscription(valid).is_ok());
    assert!(Base::parse(BASE.to_owned())?.graft_variants(valid).is_ok());
    for bad in [
        valid.replace("443", "65979"),
        valid.replace("443", r#"80,"server_\u0070ort":443"#),
        valid.replace("true", r#"true,"certificate_public_key_sha256":["pinned"]"#),
        valid.replace("true", r#"true,"min_version":"1.3""#),
    ] {
        assert!(super::managed_subscription(&bad).is_err());
        assert!(Base::parse(BASE.to_owned())?.graft_variants(&bad).is_err());
    }
    Ok(())
}
