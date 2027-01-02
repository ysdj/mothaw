use super::viewport::ChildViewport;
use super::{Api, Value, egui, json, text};
use crate::SemiboldText;
use crate::settings::{DecisionResult, decision_buttons, show_decision_viewport};
use crate::theme::ThemeTokens;
use eframe::egui::{CursorIcon, FontId, Margin, RichText, Sense, Stroke, Vec2};
use std::collections::{BTreeMap, VecDeque};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProbeKind {
    Reachability,
    Speed,
    Identity,
    Precision,
    Context,
    Full,
}

impl ProbeKind {
    const ORDER: [Self; 6] = [
        Self::Reachability,
        Self::Speed,
        Self::Identity,
        Self::Precision,
        Self::Context,
        Self::Full,
    ];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Reachability => "reachability",
            Self::Speed => "speed",
            Self::Identity => "identity",
            Self::Precision => "precision",
            Self::Context => "context",
            Self::Full => "full",
        }
    }

    fn label(self, english: bool) -> &'static str {
        match (self, english) {
            (Self::Reachability, false) => "连通性（协议是否可用）",
            (Self::Reachability, true) => "Reachability (does the wire answer?)",
            (Self::Speed, false) => "测速（首输出延迟 / tokens/秒）",
            (Self::Speed, true) => "Speed (first output / tokens per sec)",
            (Self::Identity, false) => "真伪（回答特征有已知基准才判定）",
            (Self::Identity, true) => "Identity (needs a known answer baseline)",
            (Self::Precision, false) => "回答分布对比（同一线路前后比较；首次只记录基线）",
            (Self::Precision, true) => {
                "Answer distribution comparison (same route over time; first run records a baseline)"
            }
            (Self::Context, false) => "上下文上限",
            (Self::Context, true) => "Context ceiling",
            (Self::Full, false) => "全部（较慢）",
            (Self::Full, true) => "Everything (slowest)",
        }
    }
}

pub(super) struct ProbeNotes {
    reachability: Option<String>,
    identity: Option<String>,
    context: Option<String>,
}

impl ProbeNotes {
    pub(super) fn get(&self, kind: ProbeKind) -> Option<&str> {
        match kind {
            ProbeKind::Reachability => self.reachability.as_deref(),
            ProbeKind::Identity => self.identity.as_deref(),
            ProbeKind::Context => self.context.as_deref(),
            _ => None,
        }
    }
}

pub(super) struct ProbePresentation {
    pub(super) compact_sentence: String,
    pub(super) tooltip: String,
    pub(super) full: String,
    pub(super) probing: bool,
}

#[derive(Default)]
struct RouteProbe {
    pending: Option<Pending>,
    result: Option<StoredResult>,
    dropped: bool,
}

struct Pending {
    id: u64,
    fingerprint: String,
}

struct StoredResult {
    fingerprint: String,
    result: Value,
}

struct RecommendationCheck {
    provider_id: String,
    model_id: String,
    fingerprint: String,
    surface: String,
}

struct ProbeRecommendation {
    provider_id: String,
    model_id: String,
    fingerprint: String,
    surface: String,
    message: String,
    size: [f32; 2],
    english: bool,
}

struct ApplyPending {
    id: u64,
    provider_id: String,
    model_id: String,
}

struct RekeyPending {
    provider_id: String,
    model_id: String,
}

#[derive(Default)]
pub(super) struct ProbePanel {
    routes: BTreeMap<String, RouteProbe>,
    details: Option<String>,
    recommendation_checks: VecDeque<RecommendationCheck>,
    recommendation: Option<ProbeRecommendation>,
    apply_pending: Option<ApplyPending>,
    rekey_pending: Option<RekeyPending>,
}

enum ProbeSource<'a> {
    Stored,
    Suppressed,
    Value(&'a Value),
}

pub(super) fn route_key(provider_id: &str, model_id: &str) -> String {
    format!("{provider_id}\x1f{model_id}")
}

fn display_upstream_model(value: &str) -> &str {
    let value = value.trim();
    let Some((prefix, rest)) = value.split_once('/') else {
        return value;
    };
    if prefix.eq_ignore_ascii_case("openai")
        || prefix.eq_ignore_ascii_case("anthropic")
        || prefix.eq_ignore_ascii_case("chatgpt")
    {
        rest.trim()
    } else {
        value
    }
}

pub(super) fn input_fingerprint(provider: &Value, model: &Value) -> String {
    let endpoint = text(&provider["endpoint"]);
    let provider_base = if endpoint.is_empty() {
        text(&provider["api_base"])
    } else {
        endpoint
    };
    let upstream_raw = if text(&model["upstream_model"]).is_empty() {
        text(&model["litellm_model"])
    } else {
        text(&model["upstream_model"])
    };
    let upstream = display_upstream_model(upstream_raw);
    let key_binding = if text(&model["provider_key_id"]).is_empty() {
        text(&model["api_key_name"])
    } else {
        text(&model["provider_key_id"])
    };
    let protocol_mode = if text(&model["upstream_protocol_mode"]).is_empty() {
        "fallback"
    } else {
        text(&model["upstream_protocol_mode"])
    };
    [
        provider_base.trim(),
        upstream,
        text(&model["litellm_model"]),
        text(&model["api_base"]),
        key_binding,
        protocol_mode,
        text(&model["upstream_url_surface"]),
        if model["api_key_configured"] == true {
            "1"
        } else {
            "0"
        },
    ]
    .join("\x1f")
}

pub(super) fn build_notes(model: &Value, providers: &[Value], english: bool) -> ProbeNotes {
    let serves_images = model["serves_images"] == true;
    let serves_video = model["serves_video"] == true;
    let serves_generation = serves_images || serves_video;
    let reachability = if serves_video {
        Some(
            if english {
                "Sends one video request to test availability (billed)"
            } else {
                "发一次生视频请求验可用性（会计费）"
            }
            .to_owned(),
        )
    } else if serves_images {
        Some(
            if english {
                "Sends one image request to test availability (billed)"
            } else {
                "发一次生图请求验可用性（会计费）"
            }
            .to_owned(),
        )
    } else {
        None
    };
    let identity = (model["deep_probe"]["includes_degradation"] == true).then(|| {
        if model["deep_probe"]["engine"]["name"] == "claude-bench" {
            if english {
                "Grades the answers against a full model (10 reasoning + 4 recall, ~15 requests)"
            } else {
                "按答案核对是否满血（10 道推理 + 4 道常识，约 15 次请求）"
            }
        } else if english {
            "Sends 3 generated number-sequence challenges; compares reply features with bundled official references (billed, can take minutes)"
        } else {
            "发送 3 轮随机数字序列题，对照内置官方参考比较回答特征（会计费，可能需数分钟）"
        }
        .to_owned()
    });
    let context = if serves_generation {
        None
    } else {
        let public_name = text(&model["model_name"]).trim();
        let custom = (!public_name.is_empty())
            .then(|| {
                providers
                    .iter()
                    .flat_map(|provider| provider["models"].as_array().into_iter().flatten())
                    .filter(|candidate| text(&candidate["model_name"]).trim() == public_name)
                    .filter_map(|candidate| candidate["max_input_tokens"].as_u64())
                    .filter(|value| *value > 0)
                    .min()
            })
            .flatten();
        let upstream = model["upstream_context_window"]
            .as_u64()
            .filter(|value| *value > 0);
        let tokens = custom.or(upstream);
        Some(match tokens {
            Some(tokens) if english => format!("tests {} tokens first", format_grouped(tokens)),
            Some(tokens) => format!("先测 {} tokens", format_grouped(tokens)),
            None if english => "up to 2.2M tokens".to_owned(),
            None => "最多 220 万 tokens".to_owned(),
        })
    };
    ProbeNotes {
        reachability,
        identity,
        context,
    }
}

fn format_grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(character);
    }
    out
}

fn paint_probe_button(
    ui: &mut egui::Ui,
    label: &str,
    busy: bool,
    enabled: bool,
    arrow: bool,
) -> egui::Response {
    use shadcn_egui::icons::lucide;
    let button = if arrow {
        crate::kit::Button::menu_trigger(label)
    } else {
        crate::kit::Button::secondary(label)
    };
    let button = button.enabled(enabled).busy(busy).icon(&lucide::SCAN_LINE);
    button.show(ui)
}

pub(super) fn probe_action_button(
    ui: &mut egui::Ui,
    label: &str,
    busy: bool,
    enabled: bool,
) -> egui::Response {
    paint_probe_button(ui, label, busy, enabled, false)
}

pub(super) fn probe_menu_button(
    ui: &mut egui::Ui,
    label: &str,
    busy: bool,
    enabled: bool,
    notes: &ProbeNotes,
    english: bool,
) -> Option<ProbeKind> {
    let response = paint_probe_button(ui, label, busy, enabled, true);
    let menu_position = egui::pos2(
        (response.rect.left() - 34.).max(ui.ctx().content_rect().left() + 6.),
        response.rect.bottom() + 4.,
    );
    let mut selected = None;
    egui::Popup::menu(&response)
        .align(egui::RectAlign::BOTTOM_START)
        .align_alternatives(&[])
        .at_position(menu_position)
        .width(if english { 380. } else { 312. })
        .show(|ui| {
            for kind in ProbeKind::ORDER {
                let mut item = kind.label(english).to_owned();
                if let Some(note) = notes.get(kind) {
                    item.push_str(" · ");
                    item.push_str(note);
                }
                // Menu choices are not page actions. Let egui's menu layout
                // own their focus and truncation instead of painting another
                // family of push buttons here.
                let response = ui.add(egui::Button::new(&item).truncate());
                response.ctx.accesskit_node_builder(response.id, |node| {
                    node.set_role(egui::accesskit::Role::MenuItem);
                });
                if response.clicked() {
                    selected = Some(kind);
                    ui.close();
                }
            }
        });
    selected
}

pub(super) fn probe_finding(ui: &mut egui::Ui, sentence: &str, tooltip: &str) -> bool {
    if ui.available_width() < 12. {
        return false;
    }
    ui.scope(|ui| {
        ui.set_max_width(ui.available_width());
        let ink = ui.tokens().primary;
        let response = ui.add(
            egui::Label::new(RichText::new(sentence).size(13.).color(ink).underline())
                .truncate()
                .sense(Sense::click()),
        );
        let response = if tooltip.is_empty() {
            response
        } else {
            response.on_hover_text(tooltip)
        };
        response.on_hover_cursor(CursorIcon::PointingHand).clicked()
    })
    .inner
}

fn null_value() -> Value {
    Value::Null
}

fn coalesced_object<'a>(
    result: Option<&'a Value>,
    probe: &'a Value,
    field: &str,
    null: &'a Value,
) -> &'a Value {
    let value = result
        .and_then(|result| result.get(field))
        .filter(|value| !value.is_null())
        .or_else(|| probe.get(field))
        .unwrap_or(null);
    if value.is_object() { value } else { null }
}

fn is_nonempty_object(value: &Value) -> bool {
    value.as_object().is_some_and(|object| !object.is_empty())
}

fn join_nonempty(parts: &[String], separator: &str) -> String {
    parts
        .iter()
        .filter(|part| !part.is_empty())
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(separator)
}

fn join_probe_summary(parts: &[String]) -> String {
    let mut unique: Vec<&str> = Vec::new();
    for part in parts {
        if !part.is_empty() && !unique.contains(&part.as_str()) {
            unique.push(part);
        }
    }
    let kept: Vec<&str> = unique
        .iter()
        .copied()
        .filter(|candidate| {
            !unique
                .iter()
                .any(|other| other != candidate && other.contains(*candidate))
        })
        .collect();
    kept.join(" · ")
}

fn public_model_tokens_text(value: f64, english: bool) -> String {
    if value == 0. {
        return if english { "N/A" } else { "不适用" }.to_owned();
    }
    if !value.is_finite() || value <= 0. {
        return if english { "None" } else { "无" }.to_owned();
    }
    format_grouped(value.round() as u64)
}

fn number_text(value: &Value, fallback: &str) -> String {
    match value {
        Value::Number(number) => number.to_string(),
        Value::String(value) if !value.is_empty() => value.clone(),
        _ => fallback.to_owned(),
    }
}

fn surface_label(surface: &str, english: bool) -> &'static str {
    match surface {
        "openai/responses" => "OpenAI Responses",
        "openai/chat" => "OpenAI Chat Completions",
        "anthropic" => "Anthropic Messages",
        "openai/images" => "OpenAI Images",
        "openai/videos" => "OpenAI Videos",
        _ if english => "Not probed",
        _ => "尚未探测",
    }
}

fn inline_status(status: &str, english: bool) -> Option<&'static str> {
    Some(match status {
        "egress_blocked" => {
            if english {
                "Egress refused"
            } else {
                "出口被拒"
            }
        }
        "auth_error" => {
            if english {
                "Key refused"
            } else {
                "密钥被拒"
            }
        }
        "rate_limited" => {
            if english {
                "Rate limited"
            } else {
                "被限流"
            }
        }
        "model_unavailable" => {
            if english {
                "Account does not serve it"
            } else {
                "账号不提供此模型"
            }
        }
        "unsupported" => {
            if english {
                "No such route"
            } else {
                "无此协议"
            }
        }
        "http_error" => {
            if english {
                "Upstream error"
            } else {
                "上游报错"
            }
        }
        "invalid_response" => {
            if english {
                "Bad reply"
            } else {
                "返回异常"
            }
        }
        "invalid_config" => {
            if english {
                "Incomplete config"
            } else {
                "配置不完整"
            }
        }
        _ => return None,
    })
}

#[derive(Default)]
struct SpeedReading {
    rate: String,
    detail: String,
    protocol_line: String,
    sample_line: String,
}

fn speed_reading(speed: &Value, english: bool) -> SpeedReading {
    if !is_nonempty_object(speed) {
        return SpeedReading::default();
    }
    let status = text(&speed["status"]);
    if status.is_empty() {
        return SpeedReading::default();
    }
    if status != "ok" {
        return SpeedReading {
            rate: if english {
                "Speed unavailable"
            } else {
                "测速不可用"
            }
            .to_owned(),
            detail: text(&speed["detail"]).to_owned(),
            ..SpeedReading::default()
        };
    }
    let ttft = speed["first_token_seconds"]
        .as_f64()
        .map(|seconds| format!("{:.0}", seconds * 1000.));
    let per_second = speed["output_token_count_per_second"]
        .as_f64()
        .map(|rate| format!("{rate:.1}"));
    let output_count = speed["output_token_count"].as_u64().unwrap_or_default();
    let protocol_line = speed_protocol_line(speed, english);
    let sample_line = speed_sample_line(speed, english);
    if per_second.is_none() {
        let reason = if output_count <= 1 {
            if english {
                format!("only {output_count} output token, too little to assess streaming cadence")
            } else {
                format!("只测到 {output_count} 个输出 token，样本不足以判断流式节奏")
            }
        } else if english {
            "multiple output tokens arrived together during sampling, so no rate could be estimated"
                .to_owned()
        } else {
            "多个输出 token 在采样中集中到达，无法估算生成速率".to_owned()
        };
        return SpeedReading {
            rate: ttft
                .as_deref()
                .map(|value| {
                    if english {
                        format!("First output {value} ms ({reason})")
                    } else {
                        format!("首输出 {value} ms（{reason}）")
                    }
                })
                .unwrap_or_else(|| {
                    if english {
                        "Speed unavailable".to_owned()
                    } else {
                        "测速不可用".to_owned()
                    }
                }),
            detail: text(&speed["detail"]).to_owned(),
            protocol_line,
            sample_line,
        };
    }
    let phrase = join_nonempty(
        &[
            ttft.as_ref()
                .map(|value| {
                    if english {
                        format!("First output {value} ms")
                    } else {
                        format!("首输出 {value} ms")
                    }
                })
                .unwrap_or_default(),
            per_second
                .as_ref()
                .map(|value| format!("{value} tok/s"))
                .unwrap_or_default(),
        ],
        " · ",
    );
    let detail = if ttft.is_some() || per_second.is_some() {
        let basis = if text(&speed["counted_by"]) == "upstream" {
            if english {
                "endpoint-reported usage"
            } else {
                "按上游报告的用量"
            }
        } else if english {
            "estimated from text; the endpoint reported no usage"
        } else {
            "上游未报用量，按文本估算"
        };
        let tokens = number_text(&speed["output_token_count"], "?");
        let total = speed["seconds"]
            .as_f64()
            .map(|value| format!("{value:.1}"))
            .unwrap_or_else(|| "?".to_owned());
        if english {
            format!(
                "Time to first output {} ms, {} generated tokens/sec ({basis}), {tokens} tokens in {total}s",
                ttft.as_deref().unwrap_or("?"),
                per_second.as_deref().unwrap_or("?")
            )
        } else {
            format!(
                "首输出延迟 {} ms，生成 {} tokens/秒（{basis}），本次 {tokens} tokens 总用时 {total} 秒",
                ttft.as_deref().unwrap_or("?"),
                per_second.as_deref().unwrap_or("?")
            )
        }
    } else {
        text(&speed["detail"]).to_owned()
    };
    SpeedReading {
        rate: if phrase.is_empty() {
            String::new()
        } else if english {
            format!("Speed: {phrase}")
        } else {
            format!("速度: {phrase}")
        },
        detail,
        protocol_line,
        sample_line,
    }
}

fn speed_protocol_line(speed: &Value, english: bool) -> String {
    let protocol = if !text(&speed["protocol"]).is_empty() {
        text(&speed["protocol"])
    } else {
        text(&speed["surface"])
    };
    if protocol.is_empty() {
        return String::new();
    }
    let window = speed["window_seconds"]
        .as_f64()
        .map(number_to_text)
        .unwrap_or_else(|| "?".to_owned());
    let rounds = speed["rounds"]
        .as_f64()
        .map(number_to_text)
        .unwrap_or_else(|| "?".to_owned());
    if english {
        format!("{protocol} · {window}s window · {rounds} rounds")
    } else {
        format!("{protocol} · {window} 秒窗口 · {rounds} 轮")
    }
}

fn speed_sample_line(speed: &Value, english: bool) -> String {
    let sample = text(&speed["sample"]);
    if sample.trim().is_empty() {
        String::new()
    } else if english {
        format!("Answer sample: {sample}")
    } else {
        format!("回答片段: {sample}")
    }
}

fn number_to_text(value: f64) -> String {
    if value.fract() == 0. {
        format!("{value:.0}")
    } else {
        value.to_string()
    }
}

fn context_line(context: &Value, english: bool, detailed: bool) -> String {
    if !is_nonempty_object(context) {
        return String::new();
    }
    if text(&context["status"]) != "measured" {
        let reason = text(&context["value"]).trim();
        return match (reason.is_empty(), english) {
            (true, true) => "Context: not measured".to_owned(),
            (true, false) => "上下文: 未测".to_owned(),
            (false, true) => format!("Context: not measured ({reason})"),
            (false, false) => format!("上下文: 未测（{reason}）"),
        };
    }
    let accepted = context["accepted"].as_f64().unwrap_or(0.);
    let rejected = context["rejected"].as_f64().unwrap_or(0.);
    let tokens = public_model_tokens_text(accepted, english);
    let value = if rejected > 0. {
        let rejected = public_model_tokens_text(rejected, english);
        format!("> {tokens} ≤ {rejected}")
    } else {
        format!("≥ {tokens}")
    };
    if !detailed {
        return if english {
            format!("Context: {value}")
        } else {
            format!("上下文: {value}")
        };
    }
    let protocol = if text(&context["protocol"]).is_empty() {
        "?"
    } else {
        text(&context["protocol"])
    };
    let calls = number_text(&context["calls"], "0");
    let detail = text(&context["detail"]);
    if english {
        format!("Context ceiling: {value} on {protocol} in {calls} requests. {detail}")
    } else {
        format!("上下文上限: {value}（{protocol}，{calls} 次请求）。{detail}")
    }
}

fn precise_line(precise: &Value, english: bool, detailed: bool) -> String {
    if !is_nonempty_object(precise) {
        return String::new();
    }
    match text(&precise["status"]) {
        "measured" => {
            let verdict = text(&precise["verdict"]);
            let line = match verdict {
                "match" => {
                    if english {
                        "Answer distribution: matches this route's earlier baseline"
                    } else {
                        "答案分布: 与此前基准一致"
                    }
                }
                "mismatch" => {
                    if english {
                        "Answer distribution: changed"
                    } else {
                        "答案分布: 与此前基准不同"
                    }
                }
                _ => {
                    if english {
                        "Answer distribution: inconclusive"
                    } else {
                        "答案分布: 无法判定"
                    }
                }
            };
            if !detailed {
                return line.to_owned();
            }
            let reading = precise["mean_jsd"]
                .as_f64()
                .map(|value| format!("meanJSD {value:.3}"))
                .unwrap_or_default();
            let detail = if english {
                format!("Against this route's earlier baseline: {line}")
            } else {
                format!("与此前保存的同线路基准比较: {line}")
            };
            join_nonempty(&[detail, reading], " · ")
        }
        "captured" => if english {
            "Answer distribution recorded on this route for future comparison"
        } else {
            "已记录本线路的回答分布，仅作以后对比"
        }
        .to_owned(),
        "insufficient" => if english {
            "Answer distribution: too few samples"
        } else {
            "答案分布: 样本不足"
        }
        .to_owned(),
        "skipped" | "not_run" => String::new(),
        "over_budget" => if english {
            "Answer distribution: timed out"
        } else {
            "答案分布: 超时"
        }
        .to_owned(),
        _ => if english {
            "Answer distribution: not measured"
        } else {
            "答案分布: 未测"
        }
        .to_owned(),
    }
}

enum FailureKind {
    Refused,
    Timeout,
    Auth,
    Egress,
    RateLimited,
    ModelUnavailable,
    Unsupported,
    Http,
    InvalidResponse,
    Unreachable,
    Error,
}

fn failure_kind(cause: &str) -> FailureKind {
    match cause {
        "refused" => FailureKind::Refused,
        "timeout" => FailureKind::Timeout,
        "auth_error" => FailureKind::Auth,
        "egress_blocked" => FailureKind::Egress,
        "rate_limited" => FailureKind::RateLimited,
        "model_unavailable" => FailureKind::ModelUnavailable,
        "unsupported" => FailureKind::Unsupported,
        "http_error" => FailureKind::Http,
        "invalid_response" => FailureKind::InvalidResponse,
        "network_error" | "skipped" => FailureKind::Unreachable,
        _ => FailureKind::Error,
    }
}

fn failure_text(kind: FailureKind, english: bool) -> &'static str {
    match (kind, english) {
        (FailureKind::Refused, false) => "拒绝连接",
        (FailureKind::Refused, true) => "Refused",
        (FailureKind::Timeout, false) => "无响应",
        (FailureKind::Timeout, true) => "Timed out",
        (FailureKind::Auth, false) => "密钥被拒",
        (FailureKind::Auth, true) => "Key refused",
        (FailureKind::Egress, false) => "出口被拒",
        (FailureKind::Egress, true) => "Egress refused",
        (FailureKind::RateLimited, false) => "被限流",
        (FailureKind::RateLimited, true) => "Rate limited",
        (FailureKind::ModelUnavailable, false) => "账号不提供此模型",
        (FailureKind::ModelUnavailable, true) => "Account does not serve it",
        (FailureKind::Unsupported, false) => "无此协议",
        (FailureKind::Unsupported, true) => "No such route",
        (FailureKind::Http, false) => "上游报错",
        (FailureKind::Http, true) => "Upstream error",
        (FailureKind::InvalidResponse, false) => "返回异常",
        (FailureKind::InvalidResponse, true) => "Bad reply",
        (FailureKind::Unreachable, false) => "上游未响应",
        (FailureKind::Unreachable, true) => "Upstream did not respond",
        (_, false) => "核验失败",
        (_, true) => "Check failed",
    }
}

fn degradation_line(degradation: &Value, english: bool, detailed: bool) -> String {
    if !is_nonempty_object(degradation) {
        return String::new();
    }
    let target = text(&degradation["target"]);
    let label = text(&degradation["label"]);
    match text(&degradation["status"]) {
        "matched" => {
            if detailed {
                let target = if !label.is_empty() { label } else { target };
                if english {
                    format!(
                        "Answer features match the reference for {target} (evidence, not proof)"
                    )
                } else {
                    format!("回答特征与 {target} 的参考一致（只是证据，不是身份证明）")
                }
            } else if english {
                "Features match a reference".to_owned()
            } else {
                "特征与参考一致".to_owned()
            }
        }
        "mismatch" => {
            if detailed {
                let label = if label.is_empty() { "?" } else { label };
                if english {
                    format!("Answer features differ from {target}; they resemble {label}")
                } else {
                    format!("回答特征与 {target} 不符，更接近 {label}")
                }
            } else if !label.is_empty() {
                if english {
                    format!("Differs from expected; resembles {label}")
                } else {
                    format!("特征不符，接近 {label}")
                }
            } else if english {
                "Answer features differ from the expected model".to_owned()
            } else {
                "回答特征与预期模型不符".to_owned()
            }
        }
        "degraded" => if detailed {
            if english {
                "Check failed: the answers are weaker than the full model"
            } else {
                "核验未通过：答案不如满血模型（见推理/知识得分）"
            }
        } else if english {
            "Looks degraded"
        } else {
            "疑似降智"
        }
        .to_owned(),
        "unknown" => if english {
            if label.is_empty() {
                "No confident match"
            } else {
                "Reference features differ"
            }
        } else if label.is_empty() {
            "暂无足够证据下结论"
        } else {
            "回答特征与预期参考不同"
        }
        .to_owned(),
        "unavailable" => if english {
            "Check unavailable"
        } else {
            "核验不可用"
        }
        .to_owned(),
        "error" => {
            let kind = failure_kind(text(&degradation["cause"]));
            if matches!(kind, FailureKind::Unreachable) {
                if english {
                    "Check failed"
                } else {
                    "核验失败"
                }
                .to_owned()
            } else {
                failure_text(kind, english).to_owned()
            }
        }
        "unreachable" => {
            failure_text(failure_kind(text(&degradation["cause"])), english).to_owned()
        }
        "refused" => if english { "Refused" } else { "拒绝连接" }.to_owned(),
        "timeout" => if english { "Timed out" } else { "无响应" }.to_owned(),
        "skipped" => if english {
            "Authenticity: nothing to compare"
        } else {
            "真伪: 无可比对指纹"
        }
        .to_owned(),
        _ => String::new(),
    }
}

fn degradation_details(degradation: &Value, english: bool) -> String {
    if !is_nonempty_object(degradation) || text(&degradation["status"]) == "not_run" {
        return String::new();
    }
    let engine = &degradation["engine"];
    let revision: String = text(&engine["revision"]).chars().take(12).collect();
    let snapshot = text(&engine["snapshot"]);
    let data_version = text(&engine["data_version"]);
    let engine_line = if text(&engine["name"]).is_empty() {
        String::new()
    } else {
        let version = if !revision.is_empty() {
            revision
        } else {
            data_version.to_owned()
        };
        let parts = [
            text(&engine["name"]).to_owned(),
            if version.is_empty() {
                "?".into()
            } else {
                version
            },
            if snapshot.is_empty() {
                String::new()
            } else if english {
                format!("snapshot {snapshot}")
            } else {
                format!("参考库 {snapshot}")
            },
            text(&engine["source"]).to_owned(),
        ];
        parts
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" · ")
    };
    let detail = text(&degradation["detail"]);
    let detail_line = if detail.is_empty() {
        String::new()
    } else if english {
        format!("Authenticity check: {detail}")
    } else {
        format!("真伪核验: {detail}")
    };
    let detectors = degradation["detectors"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let candidates = degradation["candidates"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let evidence = if detectors.is_empty() && candidates.is_empty() {
        String::new()
    } else {
        let evidence =
            serde_json::to_string_pretty(&json!({"detectors":detectors,"candidates":candidates}))
                .unwrap_or_default();
        if english {
            format!("Answer readings and candidate references\n{evidence}")
        } else {
            format!("回答读数与候选参考（仅作比对证据）\n{evidence}")
        }
    };
    join_nonempty(&[detail_line, engine_line, evidence], "\n")
}

fn probe_presentation(model: &Value, source: ProbeSource<'_>, english: bool) -> ProbePresentation {
    let null = null_value();
    let (result, probe) = match source {
        ProbeSource::Stored => (None, &model["probe"]),
        ProbeSource::Suppressed => (None, &null),
        ProbeSource::Value(value) => (Some(value), value),
    };
    if !is_nonempty_object(probe) {
        return ProbePresentation {
            compact_sentence: String::new(),
            tooltip: String::new(),
            full: String::new(),
            probing: false,
        };
    }
    let speed_test = coalesced_object(result, probe, "speed_test", &null);
    let speed_reading = speed_reading(speed_test, english);
    let context = coalesced_object(result, probe, "context", &null);
    let context_detail = context_line(context, english, true);
    let context_reading = context_line(context, english, false);
    let result_record = result.filter(|value| value.is_object());
    let kind = result_record
        .map(|value| text(&value["kind"]))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| text(&probe["kind"]));
    let context_only = kind == "context";
    let identity_only = kind == "identity";
    let availability_requested = kind.is_empty() || kind == "reachability";

    struct Surface {
        surface: String,
        available: bool,
        status: Option<String>,
        original_request: Value,
    }
    let mut surfaces = Vec::new();
    if let Some(items) = result_record.and_then(|value| value["surfaces"].as_array()) {
        for item in items {
            let original = item["original_request"].clone();
            surfaces.push(Surface {
                surface: text(&item["surface"]).to_owned(),
                available: item["available"] == true,
                status: item["status"].as_str().map(str::to_owned),
                original_request: if original.is_object() {
                    original
                } else {
                    json!({})
                },
            });
        }
    } else if let Some(items) = probe["surfaces"].as_object() {
        for (surface, value) in items {
            let original = value["original_request"].clone();
            surfaces.push(Surface {
                surface: surface.clone(),
                available: value["available"] == true,
                status: Some(text(&value["status"]).to_owned()),
                original_request: if original.is_object() {
                    original
                } else {
                    json!({})
                },
            });
        }
    }
    let available_count = surfaces.iter().filter(|surface| surface.available).count();
    let transport = text(&probe["summary"]["transport"]);
    let statuses: Vec<&str> = surfaces
        .iter()
        .map(|surface| surface.status.as_deref().unwrap_or(""))
        .collect();
    let uniform_status =
        if !statuses.is_empty() && statuses.iter().all(|status| *status == statuses[0]) {
            statuses[0]
        } else {
            ""
        };
    let availability_inline = if !availability_requested {
        String::new()
    } else if !surfaces.is_empty() {
        if available_count == surfaces.len() {
            if english {
                "Responsive"
            } else {
                "响应正常"
            }
            .to_owned()
        } else if available_count > 0 {
            if english {
                "Partly responsive"
            } else {
                "上游响应不全"
            }
            .to_owned()
        } else {
            match transport {
                "refused" => {
                    if english {
                        "Refused"
                    } else {
                        "拒绝连接"
                    }
                }
                "timeout" => {
                    if english {
                        "Timed out"
                    } else {
                        "无响应"
                    }
                }
                "mixed" => {
                    if english {
                        "Conn. trouble"
                    } else {
                        "连接异常"
                    }
                }
                _ => inline_status(uniform_status, english).unwrap_or(if english {
                    "Unusable route"
                } else {
                    "协议不通"
                }),
            }
            .to_owned()
        }
    } else if probe["unreachable"] == true {
        if english {
            "Upstream did not answer"
        } else {
            "上游未响应"
        }
        .to_owned()
    } else if english {
        "Unavailable".to_owned()
    } else {
        "不可用".to_owned()
    };
    let availability_count = if !availability_requested {
        String::new()
    } else if !surfaces.is_empty() {
        if english {
            format!("{available_count}/{} available", surfaces.len())
        } else {
            format!("{available_count}/{} 可用", surfaces.len())
        }
    } else {
        availability_inline.clone()
    };
    let availability_sentence = if !availability_requested {
        String::new()
    } else if !surfaces.is_empty() {
        if english {
            format!("{available_count}/{} available", surfaces.len())
        } else {
            format!("{available_count}/{} 可用", surfaces.len())
        }
    } else {
        availability_inline.clone()
    };
    let statuses_line = surfaces
        .iter()
        .map(|surface| {
            format!(
                "{}: {}",
                surface_label(&surface.surface, english),
                surface.status.as_deref().unwrap_or("unavailable")
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let summary_line = if availability_requested {
        join_nonempty(&[availability_inline.clone(), statuses_line], "; ")
    } else {
        String::new()
    };
    let requests = surfaces
        .iter()
        .map(|surface| {
            json!({
                "surface": surface.surface,
                "status": surface.status.as_deref().unwrap_or("unavailable"),
                "original_request": surface.original_request,
            })
        })
        .collect::<Vec<_>>();
    let degradation = coalesced_object(result, probe, "degradation", &null);
    let precise = coalesced_object(result, probe, "precise", &null);
    let precise_compact = precise_line(precise, english, false);
    let precise_sentence = precise_line(precise, english, true);
    let deep_test_included = model["deep_probe"]["includes_degradation"] == true;
    let degradation_present =
        (identity_only || kind == "full" || (kind.is_empty() && deep_test_included))
            && is_nonempty_object(degradation)
            && text(&degradation["status"]) != "not_run"
            && !(kind == "full"
                && precise["status"] == "measured"
                && text(&degradation["status"]) == "skipped");
    let degradation_compact = if degradation_present {
        degradation_line(degradation, english, false)
    } else {
        String::new()
    };
    let degradation_sentence = if degradation_present {
        degradation_line(degradation, english, true)
    } else {
        String::new()
    };
    let compact_finding_raw = [
        degradation_compact,
        precise_compact,
        speed_reading.rate.clone(),
        context_reading,
    ];
    let compact_finding = {
        let joined = join_nonempty(&compact_finding_raw, "; ");
        if !joined.is_empty() {
            joined
        } else if kind == "identity" {
            if english {
                "No comparison result"
            } else {
                "未产生可比对的核验结果"
            }
            .to_owned()
        } else if context_only || (!surfaces.is_empty() && available_count == surfaces.len()) {
            String::new()
        } else {
            availability_inline.clone()
        }
    };
    let compact = join_nonempty(&[availability_count, compact_finding], "; ");
    let compact_sentence = if context_only {
        compact
    } else if english {
        format!("Result: {compact}")
    } else {
        format!("结果: {compact}")
    };
    let tips = join_probe_summary(&[
        compact_sentence.clone(),
        if context_only {
            String::new()
        } else {
            availability_sentence
        },
        degradation_sentence,
        precise_sentence,
        speed_reading.detail.clone(),
        context_detail,
    ]);
    let result_detail = result
        .and_then(|value| value.get("detail"))
        .filter(|detail| !detail.is_null())
        .and_then(Value::as_str)
        .unwrap_or_default();
    let degradation_detail = text(&degradation["detail"]);
    let detail_line = if result_detail.is_empty() || result_detail == degradation_detail {
        String::new()
    } else {
        result_detail.to_owned()
    };
    let request_line = if requests.is_empty() {
        String::new()
    } else {
        let request = serde_json::to_string_pretty(&Value::Array(requests)).unwrap_or_default();
        if english {
            format!("Original request: {request}")
        } else {
            format!("原始请求: {request}")
        }
    };
    let raw = join_nonempty(
        &[
            speed_reading.protocol_line,
            speed_reading.sample_line,
            summary_line,
            degradation_details(degradation, english),
            detail_line,
            request_line,
        ],
        "\n\n",
    );
    let full = join_nonempty(&[tips.clone(), raw], "\n\n");
    ProbePresentation {
        compact_sentence,
        tooltip: tips,
        full,
        probing: false,
    }
}

impl ProbePanel {
    pub(super) fn presentation(
        &self,
        key: &str,
        fingerprint: &str,
        model: &Value,
        english: bool,
    ) -> ProbePresentation {
        if let Some(state) = self.routes.get(key) {
            if state.pending.is_some() {
                let mut presentation = probe_presentation(model, ProbeSource::Suppressed, english);
                presentation.probing = true;
                return presentation;
            }
            if !state.dropped
                && let Some(stored) = &state.result
                && stored.fingerprint == fingerprint
            {
                return probe_presentation(model, ProbeSource::Value(&stored.result), english);
            }
            return probe_presentation(model, ProbeSource::Suppressed, english);
        }
        probe_presentation(model, ProbeSource::Stored, english)
    }

    pub(super) fn start(
        &mut self,
        api: &mut Api,
        provider_id: &str,
        model_id: &str,
        fingerprint: String,
        kind: ProbeKind,
    ) {
        let key = route_key(provider_id, model_id);
        if self
            .routes
            .get(&key)
            .is_some_and(|state| state.pending.is_some())
        {
            return;
        }
        self.recommendation = None;
        self.recommendation_checks
            .retain(|check| check.provider_id != provider_id || check.model_id != model_id);
        let state = self.routes.entry(key).or_default();
        state.result = None;
        state.dropped = true;
        let mut params = json!({
            "domain": "providers_models",
            "kind": kind.as_str(),
            "model_id": model_id,
        });
        if !provider_id.is_empty() {
            params["provider_id"] = provider_id.into();
        }
        let id = api.ipc("probe", params);
        state.pending = Some(Pending { id, fingerprint });
    }

    pub(super) fn open_details(&mut self, full: String) {
        if !full.is_empty() {
            self.details = Some(full);
        }
    }

    pub(super) fn poll(&mut self, api: &mut Api) {
        if let Some(pending) = &self.apply_pending
            && let Some(reply) = api.take(pending.id)
        {
            let pending = self.apply_pending.take().expect("checked apply pending");
            match reply {
                Ok(_) => {
                    self.rekey_pending = Some(RekeyPending {
                        provider_id: pending.provider_id,
                        model_id: pending.model_id,
                    });
                }
                Err(error) => api.error(error),
            }
        }
        if !api.loading
            && let Some(rekey) = &self.rekey_pending
            && let Some((provider, model)) =
                find_provider_model(&api.snapshot, &rekey.provider_id, &rekey.model_id)
        {
            let fingerprint = input_fingerprint(provider, model);
            if let Some(state) = self
                .routes
                .get_mut(&route_key(&rekey.provider_id, &rekey.model_id))
                && let Some(stored) = state.result.as_mut()
            {
                stored.fingerprint = fingerprint;
            }
            self.rekey_pending = None;
        }

        let jobs: Vec<(String, u64)> = self
            .routes
            .iter()
            .filter_map(|(key, state)| {
                state
                    .pending
                    .as_ref()
                    .map(|pending| (key.clone(), pending.id))
            })
            .collect();
        let mut refresh = false;
        for (key, id) in jobs {
            let Some(reply) = api.take(id) else {
                continue;
            };
            let Some(state) = self.routes.get_mut(&key) else {
                continue;
            };
            let Some(pending) = state.pending.as_ref().filter(|pending| pending.id == id) else {
                continue;
            };
            let fingerprint = pending.fingerprint.clone();
            state.pending = None;
            match reply {
                Ok(result) => {
                    if text(&result["status"]) == "cancelled" {
                        state.result = None;
                        state.dropped = true;
                    } else {
                        let recommended = result["recommended_surface"].as_str();
                        let recommended = recommended
                            .filter(|surface| {
                                matches!(*surface, "openai/responses" | "openai/chat" | "anthropic")
                            })
                            .map(str::to_owned);
                        let (provider_id, model_id) = split_route_key(&key);
                        state.result = Some(StoredResult {
                            fingerprint: fingerprint.clone(),
                            result,
                        });
                        state.dropped = false;
                        refresh = true;
                        if state
                            .result
                            .as_ref()
                            .is_some_and(|stored| stored.result["ok"] == true)
                            && let Some(surface) = recommended
                        {
                            self.recommendation_checks.push_back(RecommendationCheck {
                                provider_id,
                                model_id,
                                fingerprint,
                                surface,
                            });
                        }
                    }
                }
                Err(error) => {
                    state.result = Some(StoredResult {
                        fingerprint,
                        result: json!({
                            "ok": false,
                            "protocols": [],
                            "detail": error,
                        }),
                    });
                    state.dropped = false;
                }
            }
        }
        if refresh {
            api.refresh();
        }
        if !api.loading && self.recommendation.is_none() {
            while let Some(check) = self.recommendation_checks.pop_front() {
                let Some((provider, model)) =
                    find_provider_model(&api.snapshot, &check.provider_id, &check.model_id)
                else {
                    continue;
                };
                if input_fingerprint(provider, model) != check.fingerprint
                    || text(&model["probe"]["recommended_surface"]) != check.surface
                {
                    continue;
                }
                let current_surface = if text(&model["upstream_url_surface"]).is_empty() {
                    "openai/responses"
                } else {
                    text(&model["upstream_url_surface"])
                };
                if current_surface == check.surface {
                    continue;
                }
                let english = api.english();
                let mode = if text(&model["upstream_protocol_mode"]) == "fixed" {
                    if english {
                        "Fixed protocol"
                    } else {
                        "指定协议"
                    }
                } else if english {
                    "Auto-adapt"
                } else {
                    "自动适配"
                };
                let current = surface_label(current_surface, english);
                let next = surface_label(&check.surface, english);
                let mut message = if english {
                    format!(
                        "Only the interface protocol changes; protocol mode stays {mode}.\nCurrent interface protocol: {current}\nSwitch to: {next}\nConfirming saves all current provider and model changes."
                    )
                } else {
                    format!(
                        "只改接口协议，协议方式保持「{mode}」。\n当前接口协议: {current}\n改为: {next}\n确认后会立即保存当前所有供应商与模型更改。"
                    )
                };
                if api.snapshot["disk"]["providers_models"]["changed"] == true {
                    message.push_str("\n\n");
                    message.push_str(if english {
                        "The file changed after this window edited it. Keep the current changes and replace the newer disk version?"
                    } else {
                        "该文件在本窗口修改后发生了变化。是否保留当前更改并替换磁盘上的新版文件？"
                    });
                }
                self.recommendation = Some(ProbeRecommendation {
                    provider_id: check.provider_id,
                    model_id: check.model_id,
                    fingerprint: check.fingerprint,
                    surface: check.surface,
                    size: recommendation_size(&message),
                    message,
                    english,
                });
                break;
            }
        }
    }

    pub(super) fn show_overlays(&mut self, ctx: &egui::Context, api: &mut Api) {
        self.show_details(ctx, api);
        self.show_recommendation(ctx, api);
    }

    fn show_details(&mut self, ctx: &egui::Context, api: &Api) {
        let Some(text) = self.details.clone() else {
            return;
        };
        let english = api.english();
        let title = if english {
            "Probe details"
        } else {
            "探测详情"
        };
        let inner_size = if cfg!(target_os = "windows") {
            [760., 520.]
        } else {
            [760., 560.]
        };
        let viewport = ChildViewport::new(
            "probe-details-viewport",
            "probe-details-viewport",
            title,
            inner_size,
            [560., 348.],
            true,
        );
        let (close_requested, native_close) = viewport.show(ctx, |ui, _| {
            let escaped = ui.input(|input| input.key_pressed(egui::Key::Escape));
            ui.scope(|ui| {
                egui::Frame::NONE
                    .inner_margin(Margin::same(16))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.add(
                            egui::Label::new(RichText::new(title).size(13.).semibold()).truncate(),
                        );
                        ui.add_space(12.);
                        let button_height = crate::kit::BUTTON_HEIGHT;
                        let editor_height = (ui.available_height() - 14. - button_height).max(120.);
                        egui::Frame::NONE
                            .fill(ui.tokens().background)
                            .stroke(Stroke::new(1.0_f32, ui.tokens().border))
                            .show(ui, |ui| {
                                let inner_height = (editor_height - 2.).max(100.);
                                ui.set_min_size(Vec2::new(ui.available_width(), inner_height));
                                ui.set_max_height(inner_height);
                                egui::ScrollArea::both()
                                    .auto_shrink([false, false])
                                    .max_height(inner_height)
                                    .show(ui, |ui| {
                                        ui.add_space(8.);
                                        ui.horizontal(|ui| {
                                            ui.add_space(8.);
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(text.as_str()).monospace(),
                                                )
                                                .selectable(true)
                                                .wrap(),
                                            );
                                        });
                                        ui.add_space(8.);
                                    });
                            });
                        ui.add_space(14.);
                        let mut close_clicked = false;
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let label = if english { "Close" } else { "关闭" };
                            close_clicked = crate::kit::Button::secondary(label).show(ui).clicked();
                        });
                        escaped || close_clicked
                    })
                    .inner
            })
            .inner
        });
        if close_requested || native_close {
            self.details = None;
        }
    }

    fn show_recommendation(&mut self, ctx: &egui::Context, api: &mut Api) {
        let Some(recommendation) = &self.recommendation else {
            return;
        };
        let title = if recommendation.english {
            "Switch to the probed protocol?"
        } else {
            "改用探测推荐的接口协议?"
        };
        let message = recommendation.message.clone();
        let size = recommendation.size;
        let english = recommendation.english;
        let answer = show_decision_viewport(
            ctx,
            "probe-recommendation",
            egui::Id::new("probe-recommendation-window"),
            title,
            Vec2::from(size),
            |ui, _native| {
                ui.label(RichText::new(message.as_str()).size(13.));
                decision_buttons(
                    ui,
                    if english { "Cancel" } else { "取消" },
                    if english { "Confirm" } else { "确认" },
                    crate::kit::DecisionKind::Primary,
                )
            },
        );
        match answer {
            DecisionResult::Open => {}
            DecisionResult::Cancel => self.recommendation = None,
            DecisionResult::Confirm => {
                let recommendation = self.recommendation.take().expect("recommendation is open");
                let Some((provider, model)) = find_provider_model(
                    &api.snapshot,
                    &recommendation.provider_id,
                    &recommendation.model_id,
                ) else {
                    return;
                };
                if input_fingerprint(provider, model) != recommendation.fingerprint
                    || text(&model["probe"]["recommended_surface"]) != recommendation.surface
                {
                    return;
                }
                let current_surface = if text(&model["upstream_url_surface"]).is_empty() {
                    "openai/responses"
                } else {
                    text(&model["upstream_url_surface"])
                };
                if current_surface == recommendation.surface {
                    return;
                }
                let id = api.dispatch_live(
                    "model.patch",
                    json!({
                        "provider_id": recommendation.provider_id,
                        "model_id": recommendation.model_id,
                        "changes": {"upstream_url_surface": recommendation.surface},
                    }),
                );
                self.apply_pending = Some(ApplyPending {
                    id,
                    provider_id: recommendation.provider_id,
                    model_id: recommendation.model_id,
                });
            }
        }
    }
}

fn find_provider_model<'a>(
    snapshot: &'a Value,
    provider_id: &str,
    model_id: &str,
) -> Option<(&'a Value, &'a Value)> {
    let provider = snapshot["domains"]["providers_models"]["providers"]
        .as_array()?
        .iter()
        .find(|provider| text(&provider["id"]) == provider_id)?;
    let model = provider["models"]
        .as_array()?
        .iter()
        .find(|model| text(&model["id"]) == model_id)?;
    Some((provider, model))
}

fn split_route_key(key: &str) -> (String, String) {
    key.split_once('\x1f').map_or_else(
        || (key.to_owned(), String::new()),
        |(provider, model)| (provider.to_owned(), model.to_owned()),
    )
}

fn recommendation_size(message: &str) -> [f32; 2] {
    let width = 420.;
    let available = width - 40.;
    let mut visual_lines = 0usize;
    for line in message.lines() {
        let line_width: f32 = line
            .chars()
            .map(|character| if character.is_ascii() { 7. } else { 13. })
            .sum();
        visual_lines += ((line_width / available).ceil() as usize).max(1);
    }
    let height = (136. + visual_lines as f32 * 18.).clamp(154., 360.);
    [width, height]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_probe_preserves_the_in_flight_request_and_its_view_state() {
        let mut api = Api::new(
            egui::Context::default(),
            "http://127.0.0.1:9".into(),
            None,
            None,
        );
        let mut panel = ProbePanel::default();
        let key = route_key("fixture-provider", "fixture-model");
        panel.routes.insert(
            key.clone(),
            RouteProbe {
                pending: Some(Pending {
                    id: 9001,
                    fingerprint: "original".into(),
                }),
                result: Some(StoredResult {
                    fingerprint: "original".into(),
                    result: json!({"status":"fixture"}),
                }),
                dropped: false,
            },
        );
        panel.recommendation_checks.push_back(RecommendationCheck {
            provider_id: "fixture-provider".into(),
            model_id: "fixture-model".into(),
            fingerprint: "original".into(),
            surface: "openai/chat".into(),
        });
        panel.start(
            &mut api,
            "fixture-provider",
            "fixture-model",
            "replacement".into(),
            ProbeKind::Full,
        );
        let state = &panel.routes[&key];
        assert_eq!(state.pending.as_ref().unwrap().id, 9001);
        assert_eq!(state.pending.as_ref().unwrap().fingerprint, "original");
        assert_eq!(state.result.as_ref().unwrap().result["status"], "fixture");
        assert!(!state.dropped);
        assert_eq!(panel.recommendation_checks.len(), 1);
    }

    #[test]
    fn reachability_presentation_uses_native_counts_and_details() {
        let result = json!({
            "kind": "reachability",
            "surfaces": [
                {"surface":"openai/responses","available":true,"status":"ok"},
                {"surface":"openai/chat","available":true,"status":"ok"},
                {"surface":"anthropic","available":false,"status":"unsupported"}
            ]
        });
        let model = json!({"probe": result});
        let presentation = probe_presentation(&model, ProbeSource::Value(&model["probe"]), false);
        assert_eq!(
            presentation.compact_sentence,
            "结果: 2/3 可用; 上游响应不全"
        );
        assert!(presentation.full.contains("OpenAI Responses: ok"));
        assert!(
            presentation
                .full
                .contains("Anthropic Messages: unsupported")
        );
    }

    #[test]
    fn context_and_precision_readings_follow_the_original_sentences() {
        let context = json!({
            "kind": "context",
            "context": {"status":"measured","accepted":128000,"rejected":200000,"calls":4,"protocol":"OpenAI Chat"}
        });
        let presentation =
            probe_presentation(&json!({"probe": context}), ProbeSource::Stored, false);
        assert_eq!(presentation.compact_sentence, "上下文: > 128,000 ≤ 200,000");
        assert!(
            presentation
                .full
                .contains("上下文上限: > 128,000 ≤ 200,000（OpenAI Chat，4 次请求）")
        );

        let precise = json!({
            "kind": "precision",
            "precise": {"status":"measured","verdict":"match","mean_jsd":0.01234}
        });
        let presentation =
            probe_presentation(&json!({"probe": precise}), ProbeSource::Stored, true);
        assert_eq!(
            presentation.compact_sentence,
            "Result: Answer distribution: matches this route's earlier baseline"
        );
        assert!(presentation.full.contains("meanJSD 0.012"));
        assert!(
            presentation
                .full
                .contains("Against this route's earlier baseline")
        );
    }

    #[test]
    fn first_distribution_capture_and_unmatched_reference_are_not_verdicts() {
        let captured = json!({
            "kind":"precision",
            "precise": {"status":"captured","detail":"fixture"},
            "degradation": {"status":"skipped"}
        });
        let presentation =
            probe_presentation(&json!({"probe": captured}), ProbeSource::Stored, false);
        assert_eq!(
            presentation.compact_sentence,
            "结果: 已记录本线路的回答分布，仅作以后对比"
        );
        assert!(!presentation.full.contains("一致"));

        let unknown = json!({
            "kind":"identity",
            "degradation": {"status":"unknown","target":"gpt-6.3-astra"}
        });
        let presentation =
            probe_presentation(&json!({"probe": unknown}), ProbeSource::Stored, false);
        assert_eq!(presentation.compact_sentence, "结果: 暂无足够证据下结论");
        assert!(!presentation.full.contains("掺水"));
    }

    #[test]
    fn fingerprint_tracks_every_model_input_used_by_the_original() {
        let provider = json!({"endpoint":"https://api.example/v1"});
        let mut model = json!({
            "litellm_model":"openai/demo",
            "upstream_model":"demo",
            "api_base":"https://api.example/v1",
            "provider_key_id":"key-1",
            "upstream_protocol_mode":"fallback",
            "upstream_url_surface":"openai/chat",
            "api_key_configured":true
        });
        let before = input_fingerprint(&provider, &model);
        model["upstream_url_surface"] = json!("openai/responses");
        assert_ne!(before, input_fingerprint(&provider, &model));
    }

    #[test]
    fn buffered_speed_burst_is_labelled_and_keeps_protocol_and_sample() {
        let speed = json!({
            "status":"ok",
            "first_token_seconds":0.25,
            "output_token_count_per_second":null,
            "output_token_count":1000,
            "seconds":0.0,
            "detail":"Measured 1000 output tokens; they arrived together during sampling, so no generation rate could be estimated",
            "protocol":"openai/responses",
            "window_seconds":6,
            "rounds":1,
            "sample":"streamed words here "
        });
        let zh = speed_reading(&speed, false);
        assert_eq!(
            zh.rate,
            "首输出 250 ms（多个输出 token 在采样中集中到达，无法估算生成速率）"
        );
        assert_eq!(zh.protocol_line, "openai/responses · 6 秒窗口 · 1 轮");
        assert_eq!(zh.sample_line, "回答片段: streamed words here ");
        let en = speed_reading(&speed, true);
        assert_eq!(
            en.rate,
            "First output 250 ms (multiple output tokens arrived together during sampling, so no rate could be estimated)"
        );
        assert_eq!(en.protocol_line, "openai/responses · 6s window · 1 rounds");

        let mut no_wait = speed.clone();
        no_wait["first_token_seconds"] = Value::Null;
        assert_eq!(speed_reading(&no_wait, true).rate, "Speed unavailable");
    }

    #[test]
    fn one_token_speed_sample_does_not_claim_the_upstream_buffered_a_burst() {
        let speed = json!({
            "status":"ok",
            "first_token_seconds":13.271,
            "output_token_count_per_second":null,
            "output_token_count":1,
            "seconds":0.0,
            "detail":"Measured 1 output token; there is not enough output to assess streaming cadence",
            "protocol":"openai/responses",
            "window_seconds":6,
            "rounds":1,
            "sample":"\n"
        });
        assert!(speed_reading(&speed, false).sample_line.is_empty());
        assert_eq!(
            speed_reading(&speed, false).rate,
            "首输出 13271 ms（只测到 1 个输出 token，样本不足以判断流式节奏）"
        );
        assert_eq!(
            speed_reading(&speed, true).rate,
            "First output 13271 ms (only 1 output token, too little to assess streaming cadence)"
        );
    }
}
