const DEFAULT_HTTP_PROVIDERS: &[(&str, &str, i64)] = &[
    ("Qwen3.5-397B-A17B", "ovh", 4096),
    ("Qwen2.5-VL-72B-Instruct", "ovh", 4096),
    ("Qwen3.6-27B", "ovh", 4096),
    ("Qwen3.5-9B", "ovh", 4096),
];
fn local_only(config:&Value) -> bool { config["localOnlyVision"] == true }
fn ordered_providers(configured:Vec<Value>, defaults:Vec<Value>)->Vec<Value>{ configured.into_iter().chain(defaults).collect() }
