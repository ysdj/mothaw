use super::*;
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

fn field<'a>(text: &'a str, pattern: &str) -> Result<&'a str> {
    Regex::new(pattern)?
        .captures(text)
        .and_then(|c| c.get(1))
        .map(|s| s.as_str())
        .with_context(|| format!("unrecognized upstream declaration {pattern}"))
}
fn list(value: &Value) -> Result<Vec<&str>> {
    value
        .as_array()
        .context("expected list")?
        .iter()
        .map(|x| x.as_str().context("expected string"))
        .collect()
}
fn text(url: &str) -> Result<String> {
    Ok(String::from_utf8(download(url)?)?)
}
fn source(repo: &str, tag: &str, path: &str) -> Result<String> {
    text(&format!(
        "https://raw.githubusercontent.com/{repo}/{tag}/{path}"
    ))
}
fn number(row: &Value, field: &str) -> Result<u64> {
    row[field]
        .as_u64()
        .with_context(|| format!("missing {field}"))
}
fn string<'a>(row: &'a Value, field: &str) -> Result<&'a str> {
    row[field]
        .as_str()
        .with_context(|| format!("missing {field}"))
}

fn vision(js: &str) -> Result<String> {
    let rows: Vec<Value> =
        json5::from_str(field(js, r"(?ms)DEFAULT_HTTP_PROVIDERS\s*=\s*(\[.*?^\])")?)?;
    ensure!(!rows.is_empty(), "no vision providers");
    let mut out = String::from("const DEFAULT_HTTP_PROVIDERS: &[(&str, &str, i64)] = &[\n");
    for row in rows {
        ensure!(
            row["apiKeyEnv"] == ""
                && row["baseURL"] == "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1",
            "vision transport changed"
        );
        let max = i64::try_from(number(&row, "maxTokens")?)?;
        writeln!(
            out,
            "    ({:?}, {:?}, {max}),",
            string(&row, "model")?,
            string(&row, "name")?
        )?;
    }
    out.push_str("];\n");
    let field = field(
        js,
        r"(?s)function localOnlyVisionEnabled\(.*?config\.(\w+)\s*=== true",
    )?;
    writeln!(
        out,
        "fn local_only(config:&Value) -> bool {{ config[{field:?}] == true }}"
    )?;
    let order = field_order(js)?;
    writeln!(
        out,
        "fn ordered_providers(configured:Vec<Value>, defaults:Vec<Value>)->Vec<Value>{{ {order} }}"
    )?;
    Ok(out)
}
fn field_order(js: &str) -> Result<&'static str> {
    let body = field(
        js,
        r"(?ms)function httpProvidersOf\(.*?return \[(.*?)\n  \]",
    )?;
    let configured = body
        .find("...configured")
        .context("configured provider list")?;
    let defaults = body
        .find("...DEFAULT_HTTP_PROVIDERS")
        .context("built-in provider list")?;
    Ok(if configured < defaults {
        "configured.into_iter().chain(defaults).collect()"
    } else {
        "defaults.into_iter().chain(configured).collect()"
    })
}
fn cam(js: &str) -> Result<String> {
    let expression = field(js, r"CODEX_IMAGE_LINE_BYTES\s*=\s*([\d_ *]+);")?;
    let mut limit = 1usize;
    for number in expression.split('*') {
        limit = limit
            .checked_mul(number.trim().replace('_', "").parse()?)
            .context("line size overflow")?;
    }
    let correction: usize = field(js, r"mcpLine\(\{ id, result: 0 \}\)\)\s*\+\s*(\d+)")?.parse()?;
    Ok(format!(
        "const LINE_LIMIT: usize = {limit};\nfn result_budget(limit:usize,envelope:usize)->usize {{ limit.saturating_sub(envelope).saturating_add({correction}) }}\n"
    ))
}

fn pattern(js: &str, rule: &str) -> Result<String> {
    let value = field(js, rule)?.replace(r"\/", "/");
    let (pattern, flags) = value.rsplit_once('/').context("missing regex flags")?;
    let regex = match flags {
        "i" => format!("(?i){pattern}"),
        "" => pattern.to_owned(),
        _ => bail!("unsupported regex flags"),
    };
    Regex::new(&regex)?;
    Ok(regex)
}

fn ofm(js: &str, protocol: &str) -> Result<String> {
    let mut out = String::new();
    for (key, source) in [
        ("ALWAYS_FREE", js),
        ("MESSAGES_MODELS", protocol),
        ("RESPONSES_MODELS", protocol),
    ] {
        let data: Value = json5::from_str(field(
            source,
            &format!(r"{key}\s*=\s*new Set\((\[[^\]]*\])\)"),
        )?)?;
        writeln!(out, "const {key}: &[&str] = &{:?};", list(&data)?)?;
    }
    for (key, source, rule) in [
        (
            "FREE",
            js,
            r"(?s)function isFreeLane\(.*?return /([^\n]+?/[i]?)\.test\(base\)",
        ),
        ("VL", js, r"!entry\.vision && /([^\n]+?/i?)\.test\(base\)"),
        (
            "MUSE",
            protocol,
            r"(?s)function isMuseSpark\(.*?return /([^\n]+?/i?)\.test\(base\)",
        ),
        (
            "IMAGE",
            js,
            r"(?s)function isImageModality\(.*?&& /([^\n]+?/i?)\.test\(input",
        ),
        (
            "SUFFIX",
            protocol,
            r"(?s)function baseModelId\(.*?replace\(/([^\n]+?/i?),",
        ),
    ] {
        let value = pattern(source, rule)?;
        writeln!(
            out,
            "static {key}: LazyLock<Regex> = LazyLock::new(|| Regex::new({value:?}).unwrap());"
        )?;
    }
    let wire = field(protocol, r"(?ms)function wireFor\(.*?\{(.*?)^\}")?;
    out.push_str(
        "pub(super) fn wire(id:&str,kilo:bool)->Wire {\n    if kilo { return Wire::Chat; }\n",
    );
    for line in wire.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let item = field(line, r"return '(\w+)'")?;
        let value = match item {
            "responses" => "Wire::Responses",
            "messages" => "Wire::Messages",
            "chat" => "Wire::Chat",
            _ => bail!("unknown wire"),
        };
        if line.starts_with("return ") {
            writeln!(out, "    {value}")?;
        } else {
            let expr = match field(line, r"if \((\w+)\(modelId\)\)")? {
                "isResponsesModel" => {
                    "RESPONSES_MODELS.contains(&id) || MUSE.is_match(id.rsplit('/').next().unwrap_or(id))"
                }
                "isMessagesModel" => "MESSAGES_MODELS.contains(&id)",
                _ => bail!("unknown protocol condition"),
            };
            writeln!(out, "    if {expr} {{ return {value}; }}")?;
        }
    }
    out.push_str("}\n");
    let exact: Value = json5::from_str(field(js, r"(?ms)FREE_ID_OVERRIDES\s*=\s*(\{.*?^\})")?)?;
    let mut measured = Vec::new();
    out.push_str("fn exact_capabilities(id: &str) -> Option<(u64, u64, bool, &'static [&'static str])> {\n    Some(match id {\n");
    for (id, row) in exact
        .as_object()
        .filter(|v| !v.is_empty())
        .context("no free model overrides")?
    {
        let levels = if row["efforts"].is_null() {
            Vec::new()
        } else {
            list(&row["efforts"])?
        };
        if row["measuredVision"] == true {
            measured.push(id);
        }
        writeln!(
            out,
            "        {id:?} => ({}, {}, {}, &{levels:?}),",
            number(row, "contextWindow")?,
            number(row, "maxOutput")?,
            row["vision"].as_bool().context("vision")?
        )?;
    }
    out.push_str("        _ => return None,\n    })\n}\n");
    writeln!(out, "const MEASURED_VISION: &[&str] = &{measured:?};")?;
    let families = field(js, r"(?ms)\bCAPABILITIES\s*=\s*(\[.*?^\])")?;
    let re = Regex::new(r"match:\s*/([^/]+)/,")?;
    let families = re.replace_all(families, |caps: &regex::Captures| {
        format!("match: {:?},", &caps[1])
    });
    let rows: Vec<Value> = json5::from_str(&families)?;
    ensure!(!rows.is_empty(), "no model families");
    out.push_str("const FAMILIES: &[(&str, u64, u64, bool)] = &[\n");
    for row in rows {
        let expr = string(&row, "match")?;
        Regex::new(expr)?;
        writeln!(
            out,
            "    ({expr:?}, {}, {}, {}),",
            number(&row, "contextWindow")?,
            number(&row, "maxOutput")?,
            row["vision"].as_bool().context("vision")?
        )?;
    }
    out.push_str("];\n");
    let condition = field(
        js,
        r"if \((base === [^\n]+)\) \{\s*merged\.contextWindow = Math\.min",
    )?;
    let ceilings: Vec<_> = condition
        .split(" || ")
        .map(|v| field(v, r"^base === '([^']+)'$"))
        .collect::<Result<_>>()?;
    writeln!(out, "const CEILINGS:&[&str]=&{ceilings:?};")?;
    Ok(out)
}

fn precision(constants: &str, verdict: &str) -> Result<String> {
    let mut out = String::new();
    for (name, symbol, kind) in [
        ("CAP", "PROBE_MAX_TOKENS", "usize"),
        ("POST_CAP", "POST_REASONING_MAX_TOKENS", "usize"),
        ("MATCH", "JSD_MATCH_THRESHOLD", "f64"),
        ("MISMATCH", "JSD_MISMATCH_THRESHOLD", "f64"),
        ("FLOOR", "MIN_COMPARABLE_CELLS", "usize"),
        ("SPLIT_MIN", "MIN_SPLIT_HALF_SAMPLES", "usize"),
        ("SPLIT_WARN", "SPLIT_HALF_WARN_THRESHOLD", "f64"),
        ("SAMPLES", "MIN_VALID_SAMPLES_PER_CELL", "usize"),
        ("BASE_SELF", "JSD_BASELINE_SELF", "f64"),
        ("BASE_CROSS", "JSD_BASELINE_CROSS_PROVIDER", "f64"),
        ("BASE_DIFFERENT", "JSD_BASELINE_DIFFERENT_MODEL", "f64"),
    ] {
        let number = field(
            constants,
            &format!(r"(?m)const {symbol}\s*=\s*([\d_.]+)\s*$"),
        )?
        .replace('_', "");
        let literal = if kind == "usize" {
            number.parse::<usize>()?.to_string()
        } else {
            format!("{:?}", number.parse::<f64>()?)
        };
        writeln!(out, "const {name}: {kind} = {literal};")?;
    }
    let body = field(verdict, r"(?ms)function decideVerdict\(.*?\{(.*?)^\}")?;
    out.push_str("fn verdict(jsd:Option<f64>,cells:usize)->&'static str {\n");
    for line in body.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let value = field(line, r"return '([a-z]+)'")?;
        if line.starts_with("return ") {
            writeln!(out, "    {value:?}")?;
            continue;
        }
        let condition = field(line, r"if \((.*)\) return")?;
        let mut terms = Vec::new();
        for clause in condition.split(" || ") {
            if clause == "meanJsd === null" {
                terms.push("jsd.is_none()".to_owned());
                continue;
            }
            let op = field(clause, r"^\w+ (<=|<|>=|>) \w+$")?;
            let rhs = match clause.split_whitespace().last() {
                Some("JSD_MATCH_THRESHOLD") => "MATCH",
                Some("JSD_MISMATCH_THRESHOLD") => "MISMATCH",
                Some("MIN_COMPARABLE_CELLS") => "FLOOR",
                _ => bail!("unknown verdict threshold"),
            };
            terms.push(if clause.starts_with("comparableCellCount ") {
                format!("cells {op} {rhs}")
            } else if clause.starts_with("meanJsd ") {
                format!("jsd.is_some_and(|x|x {op} {rhs})")
            } else {
                bail!("unknown verdict condition")
            });
        }
        writeln!(out, "    if {} {{return {value:?};}}", terms.join(" || "))?;
    }
    out.push_str("}\n");
    Ok(out)
}

fn modelprint(data: Vec<u8>, commit: &str) -> Result<String> {
    let mut rows = Vec::new();
    let mut generated = None;
    let mut count = 0;
    let mut texts = std::collections::BTreeMap::new();
    let mut tar = tar::Archive::new(GzDecoder::new(data.as_slice()));
    for entry in tar.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path()?.into_owned();
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let parent = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str());
        if parent == Some("probes")
            && matches!(
                stem,
                "tok-english" | "tok-chinese" | "tok-code" | "tok-emoji"
            )
        {
            let mut source = String::new();
            entry.read_to_string(&mut source)?;
            let expression = field(&source, r"(?ms)^const TEXT = (.*?);$")?;
            let mut value = String::new();
            for line in expression.lines() {
                value.push_str(&json5::from_str::<String>(
                    line.trim().trim_start_matches('+').trim(),
                )?);
            }
            texts.insert(stem.to_owned(), value);
        }
        if parent == Some("fingerprints") && stem == "index" {
            let index: Value = serde_json::from_reader(entry)?;
            generated = index["generated"].as_str().map(str::to_owned);
            continue;
        }
        if parent != Some("fingerprints")
            || !stem.contains("__")
            || path.extension().is_none_or(|ext| ext != "json")
        {
            continue;
        }
        let item: Value = serde_json::from_reader(entry)?;
        let versions = item["versions"]
            .as_array()
            .context("missing measurements")?;
        ensure!(!versions.is_empty(), "missing measurements");
        // A handful of aggregate upstream entries have no single host. They
        // are still useful model references and must not abort the whole
        // daily snapshot import.
        let host = item["host"].as_str().unwrap_or_default();
        let mut row = serde_json::json!({"stem":stem,"model":string(&item,"model")?,"host":host,"values":{}});
        for key in [
            "tok-english",
            "tok-chinese",
            "tok-code",
            "tok-emoji",
            "template-offset",
            "err-temperature",
            "err-maxtokens",
            "err-code-family",
            "finish-vocab",
            "lp-geometry",
        ] {
            // The publisher appends a version when any probe changes. A
            // provider quota error is not a model fingerprint, so retain the
            // most recent usable reading of this probe. New valid readings
            // replace old ones, including when another probe caused the
            // version to be written.
            if let Some((value, seen)) = versions.iter().rev().find_map(|version| {
                version["values"].get(key).and_then(|value| {
                    modelprint_reference_value(key, value.as_str()?)
                        .then(|| (value.clone(), version["last_seen"].clone()))
                })
            }) {
                row["values"][key] = value;
                row[key] = seen;
            }
        }
        if row["values"].as_object().is_some_and(|values| !values.is_empty()) {
            rows.push(row);
            count += 1;
        }
    }
    let generated = generated.context("missing fingerprint snapshot date")?;
    ensure!(count > 0 && texts.len() == 4, "missing quick probes");
    rows.sort_by(|a, b| a["stem"].as_str().cmp(&b["stem"].as_str()));
    let mut out = format!(
        "const MODELPRINT_COMMIT:&str={commit:?};\nconst MODELPRINT_GENERATED:&str={generated:?};\n"
    );
    out.push_str("const TEXTS: [(&str, &str); 4] = [\n");
    for key in ["tok-english", "tok-chinese", "tok-code", "tok-emoji"] {
        writeln!(out, "    ({key:?}, {:?}),", texts[key])?;
    }
    writeln!(
        out,
        "];\nconst BASELINES:&str={:?};",
        serde_json::to_string(&rows)?
    )?;
    Ok(out)
}

fn modelprint_reference_value(key: &str, value: &str) -> bool {
    let safe = !value.contains(['\n', '\r', '\t']) && !value.contains("://");
    if !safe {
        return false;
    }
    let digits = |value: &str| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit());
    let number = |value: &str| value.parse::<f64>().is_ok_and(f64::is_finite);
    fn strip<'a>(value: &'a str, key: &str) -> Option<&'a str> {
        value.strip_prefix(key).filter(|v| !v.is_empty())
    }
    match key {
        "tok-english" | "tok-chinese" | "tok-code" | "tok-emoji" => {
            digits(value.trim()) && value.trim().parse::<u64>().is_ok()
        }
        "template-offset" => value
            .strip_prefix('+')
            .and_then(|value| value.split_once(" (delta "))
            .is_some_and(|(before, after)| {
                digits(before)
                    && after.strip_suffix(')').is_some_and(|delta| {
                        delta == "0"
                            || delta
                                .strip_prefix('-')
                                .map_or_else(|| digits(delta), digits)
                    })
            }),
        // A temperature rejection can be the model's validation prose, but
        // account quota, retired routing lanes and unrelated argument checks
        // also use rejected requests. These are failures of the collector's
        // account or lane, not characteristics of the model.
        "err-temperature" => {
            value == "accepts 2.0 (ceiling >= 2)"
                || (value.len() <= 300
                    && !value.contains("max_tokens")
                    && !value.contains("Key limit")
                    && !value.contains("Insufficient credits")
                    && !value.contains("No endpoints")
                    && !value.contains("ERROR")
                    && value.to_ascii_lowercase().contains("temperature")
                    && (value.contains("[0, 2")
                        || value.contains("[0.0, 2.0")
                        || value.contains("range 0..1")))
        }
        "err-maxtokens" => {
            value == "router-validated (no upstream signal)"
                || value == "accepted 10^9 (silently capped)"
                || value
                    .strip_prefix("router-reported limit: ")
                    .and_then(|value| value.strip_suffix(" tokens"))
                    .is_some_and(digits)
        }
        "err-code-family" => {
            if value == "router-validated (no upstream signal)"
                || value == "no upstream error (accepts 2.0)"
                || value == "opaque-text"
                || value == "opaque (host hides errors)"
                || value == ""
            {
                return true;
            }
            value.split(" · ").all(|part| {
                matches!(
                    part,
                    "numeric-code" | "string-code" | "message-only" | "param-field"
                ) || strip(part, "type:").is_some_and(|kind| {
                    kind.bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                })
            })
        }
        "finish-vocab" => {
            value.split(" · ").all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            }) && !value.is_empty()
        }
        "lp-geometry" => {
            value == "logprobs-unsupported"
                || value
                    .strip_prefix("δ=")
                    .and_then(|value| value.split_once(" · span="))
                    .and_then(|(mean, rest)| {
                        rest.split_once(" · k=")
                            .filter(|(_, k)| digits(k))
                            .map(|(span, _)| (mean, span))
                    })
                    .is_some_and(|(mean, span)| [mean, span].iter().all(|v| number(v)))
        }
        _ => false,
    }
}

/// Fetch the exact npm data release reported as latest and publish the
/// detector bundle into the crate's generated data directory. The detector is
/// a zstd stream split across ordered parts; verify both the compressed
/// chunks and their joined decompression against the package manifest.
pub(super) fn dubias(version: &str) -> Result<Vec<(&'static str, Vec<u8>)>> {
    let url = format!("https://registry.npmjs.org/lmfpd-data/-/lmfpd-data-{version}.tgz");
    let bytes = download(&url)?;
    let mut archive = tar::Archive::new(GzDecoder::new(bytes.as_slice()));
    let mut bundle = None;
    let mut parts = std::collections::BTreeMap::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path()?.into_owned();
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or_default();
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        if path == Path::new("package/bundle.json") {
            bundle = Some(data);
        } else if path.parent() == Some(Path::new("package/chunks")) {
            parts.insert(name.to_owned(), data);
        }
    }
    let bundle = bundle.context("lmfpd-data package has no bundle.json")?;
    let manifest: Value = serde_json::from_slice(&bundle)?;
    ensure!(manifest["schema"] == "lmfpd-data-v1", "unsupported Dubias data schema");
    ensure!(manifest["detector_schema"] == "shared-detector-v2", "unsupported Dubias detector schema");
    let info = manifest["files"]["shared_detector.bin"]
        .as_object()
        .context("Dubias bundle has no detector")?;
    let expected = info["sha256"].as_str().context("Dubias detector has no SHA-256")?;
    let size = info["bytes"].as_u64().context("Dubias detector has no size")?;
    let names = info["parts"]
        .as_array()
        .context("Dubias detector has no parts")?;
    ensure!(!names.is_empty(), "Dubias detector has no parts");
    let mut compressed = Vec::new();
    for name in names {
        let name = name.as_str().context("Dubias detector part is not a filename")?;
        let part = parts.get(name).with_context(|| format!("missing Dubias detector part {name}"))?;
        compressed.extend_from_slice(part);
    }
    let mut detector = Vec::new();
    ruzstd::decoding::StreamingDecoder::new(compressed.as_slice())
        .map_err(|error| anyhow::anyhow!(error.to_string()))?
        .read_to_end(&mut detector)?;
    // bundle.json's `bytes` describes the wire detector payload (the size of
    // the compressed stream), while `sha256` binds the decoded binary.
    ensure!(compressed.len() as u64 == size, "Dubias detector size does not match bundle.json");
    let digest = format!("{:x}", Sha256::digest(&detector));
    ensure!(digest == expected, "Dubias detector SHA-256 does not match bundle.json");
    ensure!(manifest["built_at"].as_str().is_some(), "Dubias bundle has no built_at");
    // Validate the binary before publishing a particular model corpus.
    let zip: Value = serde_json::from_slice(&bundle)?;
    ensure!(zip["models"].as_array().is_some_and(|rows| rows.iter().any(|m| m["id"] == "gpt-6.3-astra")), "Dubias bundle has no gpt-6.3-astra reference");
    let mut metadata = format!("const DUBIAS_DATA_VERSION:&str={version:?};\n");
    let built = manifest["built_at"].as_str().unwrap();
    let _ = writeln!(metadata, "const DUBIAS_DATA_BUILT_AT:&str={built:?};");
    let _ = writeln!(metadata, "const DUBIAS_DATA_SHA256:&str={expected:?};");
    Ok(vec![
        ("generated/dubias.rs", metadata.into_bytes()),
        ("generated/dubias/shared_detector.bin", detector),
        ("generated/dubias/unified_bank.json", bundle),
    ])
}

pub(super) fn port(_root: &Path, name: &str, tag: &str) -> Result<(&'static str, String)> {
    match name {
        "context-attachment-manager" => Ok((
            "generated/cam.rs",
            cam(&source(
                "chipfighter/context-attachment-manager",
                tag,
                "plugin/src/core/mcp-line.ts",
            )?)?,
        )),
        "dsh-vision-router" => {
            let bytes = download(&format!(
                "https://registry.npmjs.org/{name}/-/{name}-{tag}.tgz"
            ))?;
            let mut archive = tar::Archive::new(GzDecoder::new(bytes.as_slice()));
            for item in archive.entries()? {
                let mut entry = item?;
                if entry.path()?.as_ref() == Path::new("package/lib/core-primitives.js") {
                    let mut js = String::new();
                    entry.read_to_string(&mut js)?;
                    return Ok(("generated/vision.rs", vision(&js)?));
                }
            }
            bail!("vision provider definitions not found")
        }
        "dsh-our-free-model" => {
            let repo = "Ebony-Vinyl/dsh-our-free-model";
            Ok((
                "generated/free_models.rs",
                ofm(
                    &source(repo, tag, "src/catalog.js")?,
                    &source(repo, tag, "src/upstream.js")?,
                )?,
            ))
        }
        "llm-fingerprint-detector" => {
            let repo = "ToseaAI/llm-fingerprint-detector";
            Ok((
                "generated/precision.rs",
                precision(
                    &source(repo, "HEAD", "src/constants.ts")?,
                    &source(repo, "HEAD", "src/verdict.ts")?,
                )?,
            ))
        }
        "modelprint" => Ok((
            "generated/modelprint.rs",
            modelprint(
                download(&format!(
                    "https://codeload.github.com/unclecode/modelprint/tar.gz/{tag}",
                ))?,
                tag,
            )?,
        )),
        _ => bail!("Rust port required for {name} {tag}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn modelprint_ignores_account_errors_and_keeps_valid_per_probe() {
        for invalid in [
            "Key limit exceeded (total limit). Manage it using https://openrouter.ai",
            "Insufficient credits · code 402",
            "No endpoints found for x. Every candidate was removed · code 404",
            "{\"error\":{\"message\":\"max_tokens must be at least 16\"}}",
            "{\"error\":{\"code\":1210,\"message\":\"temperature ... [0,1]\"}}",
            "ERROR",
        ] {
            assert!(
                !modelprint_reference_value("err-temperature", invalid),
                "{invalid}"
            );
        }
        for valid in [
            "accepts 2.0 (ceiling >= 2)",
            "temperature must be in [0, 2.0]",
        ] {
            assert!(
                modelprint_reference_value("err-temperature", valid),
                "{valid}"
            );
        }
        assert!(!modelprint_reference_value(
            "err-temperature",
            "{'temperature' must be Float}"
        ));
        assert!(modelprint_reference_value("tok-english", "47"));
        assert!(!modelprint_reference_value("tok-english", "-30"));
        assert!(modelprint_reference_value(
            "template-offset",
            "+89 (delta -72)"
        ));
        assert!(modelprint_reference_value(
            "err-code-family",
            "string-code · type:invalid_request_error · param-field"
        ));
        assert!(!modelprint_reference_value(
            "err-code-family",
            "probe-failed: timeout"
        ));
        assert!(modelprint_reference_value(
            "finish-vocab",
            "completed · max_output_tokens"
        ));
        assert!(modelprint_reference_value(
            "lp-geometry",
            "δ=0.45 · span=0.40 · k=10"
        ));
        assert!(!modelprint_reference_value(
            "lp-geometry",
            "δ=NaN · span=0.40 · k=?"
        ));
    }
    #[test]
    fn vision_order_changes_with_release() {
        let first = "function httpProvidersOf(config) { return [\n    ...configured, ...DEFAULT_HTTP_PROVIDERS\n  ]}";
        let second = first.replace(
            "...configured, ...DEFAULT_HTTP_PROVIDERS",
            "...DEFAULT_HTTP_PROVIDERS, ...configured",
        );
        assert!(field_order(first).unwrap().starts_with("configured."));
        assert!(field_order(&second).unwrap().starts_with("defaults."));
        assert!(field_order(&second.replace("configured", "custom")).is_err());
    }
    #[test]
    fn line_budget_updates_both_terms() {
        let input = "const CODEX_IMAGE_LINE_BYTES = 8 * 1024;\nreturn CODEX_IMAGE_LINE_BYTES - Buffer.byteLength(mcpLine({ id, result: 0 })) + 2;";
        let result = cam(input).unwrap();
        assert!(result.contains("8192") && result.contains("saturating_add(2)"));
        assert!(cam(&input.replace("8 * 1024", "getLimit()")).is_err());
    }
    #[test]
    fn unsupported_expression_is_rejected() {
        assert!(pattern("return /x/g.test(base)", r"return /([^ ]+/g)\.test").is_err());
    }
}
