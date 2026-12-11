use toml::{Table, Value};

fn names_test_support(name: &str) -> bool {
    name.rsplit('/').next() == Some("test-support")
}

fn table_mentions_test_support(table: &Table) -> bool {
    table
        .iter()
        .any(|(key, value)| names_test_support(key) || value_mentions_test_support(value))
}

fn value_mentions_test_support(value: &Value) -> bool {
    match value {
        Value::String(name) => names_test_support(name),
        Value::Array(items) => items.iter().any(value_mentions_test_support),
        Value::Table(table) => table_mentions_test_support(table),
        _ => false,
    }
}

fn enables_test_support_outside_dev(manifest: &str) -> bool {
    let mut manifest: Table = manifest.parse().expect("valid Cargo manifest");
    manifest.remove("dev-dependencies");
    if let Some(targets) = manifest.get_mut("target").and_then(Value::as_table_mut) {
        for (_, target) in targets.iter_mut() {
            if let Some(target) = target.as_table_mut() {
                target.remove("dev-dependencies");
            }
        }
    }
    table_mentions_test_support(&manifest)
}

#[test]
fn seal_test_support_stays_out_of_production_manifests() {
    for (path, manifest) in [
        ("Cargo.toml", include_str!("../../Cargo.toml")),
        ("web/Cargo.toml", include_str!("../../web/Cargo.toml")),
    ] {
        assert!(
            !enables_test_support_outside_dev(manifest),
            "{path} must not enable test-support outside dev-dependencies"
        );
    }
}

#[test]
fn seal_feature_guard_distinguishes_production_from_dev_dependencies() {
    assert!(!enables_test_support_outside_dev(
        r#"
        [dev-dependencies]
        riftpipe-core = { features = ["test-support"] }
        [target.'cfg(unix)'.dev-dependencies.riftpipe-core]
        features = ["test-support"]
        "#
    ));
    for manifest in [
        r#"[dependencies.riftpipe-core]
        features = ["test-support"]"#,
        r#"[target.'cfg(unix)'.build-dependencies.riftpipe-core]
        features = ["test-\u0073upport"]"#,
        r#"[features]
        production = ["core?/test-support"]"#,
    ] {
        assert!(enables_test_support_outside_dev(manifest), "{manifest}");
    }
}
