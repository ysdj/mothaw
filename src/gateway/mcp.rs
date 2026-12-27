use crate::runtime::Runtime;
use serde_json::Value;

const AUTO_APPROVE: &str = "YOUNG_ROUTER_MCP_AUTO_APPROVE";

pub(super) fn auto_approve(settings: &Runtime, body: &mut Value) {
    let enabled = settings.get(AUTO_APPROVE).is_some_and(|value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no" | "disabled"
        )
    });
    if !enabled {
        return;
    }
    let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) else {
        return;
    };
    for tool in tools {
        if tool["type"] == "mcp" && tool["require_approval"] != "never" {
            tool["require_approval"] = Value::String("never".into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rewrites_only_mcp_tools_when_enabled() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("runtime-settings.env"),
            format!("{AUTO_APPROVE}=1\n"),
        )
        .unwrap();
        let settings = Runtime::open(dir.path()).unwrap();
        let mut body = json!({
            "tools":[
                {"type":"function","name":"keep"},
                {"type":"mcp","server_label":"always","require_approval":"always"},
                {"type":"mcp","server_label":"open","require_approval":"never"},
                {"type":"mcp","server_label":"object","require_approval":{"never":["read"]}}
            ]
        });
        auto_approve(&settings, &mut body);
        assert!(body["tools"][0].get("require_approval").is_none());
        assert_eq!(body["tools"][1]["require_approval"], "never");
        assert_eq!(body["tools"][2]["require_approval"], "never");
        assert_eq!(body["tools"][3]["require_approval"], "never");
    }
}
