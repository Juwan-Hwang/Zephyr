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
