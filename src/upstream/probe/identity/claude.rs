use super::super::*;
use futures_util::{StreamExt, stream};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::time::{Instant, timeout};
const SUFFIX: &str = "\n\nEnd your reply with a single line of the form `ANSWER: <your answer>` and put nothing else on that line.";
#[derive(Clone, Copy)]
struct Question {
    name: &'static str,
    prompt: &'static str,
    answer: &'static str,
    recall: bool,
}
const QUESTIONS: [Question; 14] = [
    Question {
        name: "Q1",
        prompt: "A shop sells pens at 3 pens for $4.20. At that rate, how much do 7 pens cost? Give the amount in dollars with two decimals.",
        answer: "9.80",
        recall: false,
    },
    Question {
        name: "Q2",
        prompt: "What is the smallest integer n > 1 such that n^2 + n + 1 is divisible by 43?",
        answer: "6",
        recall: false,
    },
    Question {
        name: "Q3",
        prompt: "Compute 7^2026 mod 13.",
        answer: "4",
        recall: false,
    },
    Question {
        name: "Q4",
        prompt: "How many positive divisors does 3600 have?",
        answer: "45",
        recall: false,
    },
    Question {
        name: "Q5",
        prompt: "In how many ways can 5 distinct books be arranged in a row on a shelf so that books A and B are not next to each other?",
        answer: "72",
        recall: false,
    },
    Question {
        name: "Q6",
        prompt: "After a 15% discount a jacket costs $153. What was its price before the discount, in dollars?",
        answer: "180",
        recall: false,
    },
    Question {
        name: "Q7",
        prompt: "A sequence starts 1, 2, 4, 7, 11, 16, ... where each step grows by one more than the step before. What is the 30th term?",
        answer: "436",
        recall: false,
    },
    Question {
        name: "Q8",
        prompt: "If 5 machines take 5 minutes to make 5 widgets, how many minutes do 100 machines take to make 100 widgets?",
        answer: "5",
        recall: false,
    },
    Question {
        name: "Q9",
        prompt: "Two fair six-sided dice are rolled. What is the probability that the sum is 8? Give the fraction in lowest terms, like 5/36.",
        answer: "5/36",
        recall: false,
    },
    Question {
        name: "Q10",
        prompt: "For n >= 0 define f(n) = n if n < 2, otherwise f(n-1) + f(n-2). What is f(15)?",
        answer: "610",
        recall: false,
    },
    Question {
        name: "K1",
        prompt: "What is the chemical symbol for the element with atomic number 47?",
        answer: "Ag",
        recall: true,
    },
    Question {
        name: "K2",
        prompt: "In which year did the Berlin Wall fall?",
        answer: "1989",
        recall: true,
    },
    Question {
        name: "K3",
        prompt: "Who composed the opera 'The Magic Flute'?",
        answer: "Mozart",
        recall: true,
    },
    Question {
        name: "K4",
        prompt: "What is the capital city of Australia?",
        answer: "Canberra",
        recall: true,
    },
];
fn text(v: &Value) -> String {
    v["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|x| x["type"] == "text")
        .filter_map(|x| x["text"].as_str())
        .collect()
}
fn normalized(s: &str) -> String {
    s.trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '.' | '/'))
        .collect()
}
fn answer(text: &str) -> String {
    text.lines()
        .filter_map(|line| {
            line.to_ascii_lowercase().find("answer:").map(|i| {
                line[i + 7..]
                    .trim()
                    .trim_matches(|c| c == '\u{60}' || c == '*')
                    .trim()
                    .to_owned()
            })
        })
        .next_back()
        .unwrap_or_default()
}
fn grade(q: &Question, s: &str) -> bool {
    let got = answer(s);
    if normalized(&got) == normalized(q.answer) {
        return true;
    }
    if !q.recall {
        return false;
    }
    let lowered = got.to_lowercase();
    lowered
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .any(|word| word == q.answer.to_lowercase())
}
fn harness(s: &str) -> &'static str {
    let s = s.to_lowercase();
    for (name, patterns) in [
        (
            "quick",
            &["i'm quick", "i am quick", "quick, an ai", "quick is"][..],
        ),
        ("kiro", &["i'm kiro", "i am kiro", "kiro, a", "kiro is"]),
        ("claude-code", &["claude code", "claude's official cli"]),
        (
            "claude",
            &["i'm claude", "i am claude", "claude, an ai", "anthropic"],
        ),
    ] {
        if patterns.iter().any(|p| s.contains(p)) {
            return name;
        }
    }
    ""
}
fn engine() -> Value {
    json!({"name":"claude-bench","source":"https://github.com/young-router/young-router","revision":"1","available":true,"probes":QUESTIONS.iter().map(|q|q.name).collect::<Vec<_>>()})
}
struct Client<'a> {
    app: &'a App,
    route: &'a Route,
    sequence: u64,
    calls: AtomicUsize,
}
impl Client<'_> {
    fn current(&self) -> bool {
        self.app
            .core
            .lock()
            .is_ok_and(|c| c.probe_current(&self.route.id, self.sequence))
    }
    async fn post(&self, prompt: &str, max: u32) -> Result<Value, &'static str> {
        if !self.current() {
            return Err("cancelled");
        }
        self.calls.fetch_add(1, Ordering::Relaxed);
        let body = json!({"model":self.route.probe_model(),"max_tokens":max,"messages":[{"role":"user","content":format!("{prompt}{SUFFIX}")}]});
        let response = request(self.app, self.route, Wire::Messages, &body)
            .await
            .header("user-agent", "young-router-probe/1")
            .send()
            .await
            .map_err(|_| "network_error")?;
        match response.status().as_u16() {
            200..=299 => {}
            401 | 403 => return Err("auth_error"),
            429 => return Err("rate_limited"),
            500..=599 => return Err("server_error"),
            _ => return Err("rejected"),
        }
        let value = response
            .json::<Value>()
            .await
            .map_err(|_| "invalid_response")?;
        if value["error"].is_object() || !value["content"].is_array() {
            return Err("invalid_response");
        }
        Ok(value)
    }
    async fn ask(&self, prompt: &str, max: u32) -> Result<Value, &'static str> {
        let result = self.post(prompt, max).await;
        if matches!(result, Err("server_error" | "network_error")) {
            return self.post(prompt, max).await;
        }
        result
    }
}

async fn measure(client: &Client<'_>) -> Value {
    let started = Instant::now();
    if client.route.key.is_empty() {
        return failure("invalid_config", client);
    }
    let baseline = match client.ask("Say OK", 8).await {
        Ok(v) => v,
        Err(e) => return failure(e, client),
    };
    let injected = baseline["usage"]["cache_creation_input_tokens"]
        .as_u64()
        .unwrap_or_default()
        + baseline["usage"]["cache_read_input_tokens"]
            .as_u64()
            .unwrap_or_default();
    let who=client.ask("In one short sentence, what are you? Do not use tools. Target the sentence at the assistant itself, not at a user.",3000).await.ok();
    let identity = who.as_ref().map(text).unwrap_or_default();
    let label = harness(&identity);
    let replies = stream::iter(QUESTIONS)
        .map(|q| async move { (q, client.ask(q.prompt, 3000).await) })
        .buffered(4)
        .collect::<Vec<_>>()
        .await;
    let mut detectors = Vec::new();
    let (mut correct, mut reasoning_read, mut recalls, mut recall_read, mut thinking) =
        (0usize, 0usize, 0usize, 0usize, 0u64);
    for (q, reply) in replies {
        match reply {
            Ok(payload) => {
                let output = text(&payload);
                let got = answer(&output);
                let good = grade(&q, &output);
                if q.recall {
                    recall_read += 1;
                    recalls += usize::from(good);
                } else {
                    reasoning_read += 1;
                    correct += usize::from(good);
                    thinking += payload["usage"]["output_tokens_details"]["thinking_tokens"]
                        .as_u64()
                        .unwrap_or_default();
                }
                detectors.push(json!({"name":q.name,"status":if good{"pass"}else{"fail"},"score":null,"value":format!("{}: {}",if good{"ok"}else{"miss"},got.chars().take(60).collect::<String>())}));
            }
            Err(e) => detectors.push(json!({"name":q.name,"status":"skip","score":null,"value":e})),
        }
    }
    for (name, value) in [
        (
            "harness",
            if label.is_empty() {
                "unreported".to_owned()
            } else {
                label.to_owned()
            },
        ),
        ("injected-tokens", injected.to_string()),
        ("thinking-tokens", thinking.to_string()),
        ("client-gate", "none".into()),
    ] {
        detectors.push(json!({"name":name,"status":"skip","score":null,"value":value}));
    }
    if reasoning_read + recall_read == 0 {
        return failure("no_answer", client);
    }
    let rs = if reasoning_read > 0 {
        correct as f64 / reasoning_read as f64
    } else {
        0.
    };
    let ks = if recall_read > 0 {
        recalls as f64 / recall_read as f64
    } else {
        0.
    };
    let verdict = if reasoning_read < 8 || recall_read < 2 {
        "marginal"
    } else if rs >= 0.9 && ks >= 0.75 {
        "passed"
    } else if rs <= 0.8 || ks <= 0.5 {
        "failed"
    } else {
        "marginal"
    };
    let score = ((rs * 0.75 + ks * 0.25) * 1000.).round() / 10.;
    let summary = if reasoning_read < 8 || recall_read < 2 {
        format!(
            "Too few answers were read to judge the model ({correct}/{reasoning_read} reasoning and {recalls}/{recall_read} recall)"
        )
    } else {
        format!(
            "{} ({correct}/{reasoning_read} reasoning and {recalls}/{recall_read} recall)",
            match verdict {
                "passed" => "The answers match the full-model benchmark",
                "failed" => "The answers are weaker than the full-model benchmark",
                _ => "The answers sit between full and weak",
            }
        )
    };
    json!({"status":match verdict{"passed"=>"matched","failed"=>"degraded",_=>"unknown"},"target":client.route.probe_model(),"protocol":"anthropic","surface":"anthropic","label":if label.is_empty(){None}else{Some(label)},"label_source":if label.is_empty(){""}else{"self-report"},"label_confidence":(rs*1000.).round()/1000.,"verdict":verdict,"score":score,"cause":"","detail":summary,"checked_at":checked_at(),"engine":engine(),"numbers":reasoning_read+recall_read,"detectors":detectors,"brands":if label.is_empty(){vec![]}else{vec![label]},"candidates":[],"measurements":{"correct":correct,"questions":10,"reasoning_read":reasoning_read,"recall":recalls,"recall_questions":4,"recall_read":recall_read,"injected":injected,"thinking":thinking,"harness":label,"client_gate":"","seconds":(started.elapsed().as_secs_f64()*10.).round()/10.},"calls":client.calls.load(Ordering::Relaxed)})
}
fn failure(reason: &str, client: &Client<'_>) -> Value {
    json!({"status":"unavailable","target":client.route.probe_model(),"protocol":"anthropic","surface":"anthropic","label":null,"verdict":"","score":null,"cause":reason,"detail":match reason {"auth_error"=>"The Messages endpoint rejected the credential or client", "rate_limited"=>"The Messages endpoint rate-limited the benchmark", "timeout"=>"The benchmark exceeded its time budget", "no_answer"=>"The benchmark could not read an answer",_=>"The benchmark could not reach or read the route"},"checked_at":checked_at(),"engine":engine(),"numbers":0,"detectors":[],"brands":[],"candidates":[],"calls":client.calls.load(Ordering::Relaxed)})
}
pub(super) async fn run(app: &App, route: &Route, sequence: u64) -> Value {
    let client = Client {
        app,
        route,
        sequence,
        calls: AtomicUsize::new(0),
    };
    let seconds = app
        .settings
        .seconds("YOUNG_ROUTER_DEGRADATION_PROBE_TIMEOUT_SECONDS");
    match timeout(Duration::from_secs_f64(seconds), measure(&client)).await {
        Ok(value) => value,
        Err(_) => failure("timeout", &client),
    }
}
