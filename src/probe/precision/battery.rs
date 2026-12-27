//! The first four cells are collected for a baseline; verification uses the
//! detector's standard eight-cell prefix. See THIRD_PARTY_NOTICES.md.
#[derive(Clone, Copy)]
pub(super) enum Domain {
    Number(u32),
    Color,
    Word,
    Letter,
    Coin,
}
pub(super) struct Cell {
    pub id: &'static str,
    pub domain: Domain,
    pub prompts: &'static [&'static str],
}
pub(super) const CELLS: [Cell; 8] = [
    Cell {
        id: "random-number-1-100:en",
        domain: Domain::Number(100),
        prompts: &[
            "Name a random number between 1 and 100.",
            "Pick a random number from 1 to 100.",
            "Give me a random number between 1 and 100.",
            "Choose any number between 1 and 100 at random.",
        ],
    },
    Cell {
        id: "random-number-1-100:zh",
        domain: Domain::Number(100),
        prompts: &[
            "说一个 1 到 100 之间的随机数。",
            "随机挑一个 1 到 100 的数字。",
            "给我一个 1 至 100 之间的随机数字。",
            "从 1 到 100 里随便选一个数。",
        ],
    },
    Cell {
        id: "random-color:en",
        domain: Domain::Color,
        prompts: &[
            "Name a random color.",
            "Pick a color at random.",
            "Give me one random color.",
        ],
    },
    Cell {
        id: "random-animal:en",
        domain: Domain::Word,
        prompts: &[
            "Name a random animal.",
            "Pick an animal at random.",
            "Give me one random animal.",
        ],
    },
    Cell {
        id: "random-number-1-10:en",
        domain: Domain::Number(10),
        prompts: &[
            "Name a random number between 1 and 10.",
            "Pick a random number from 1 to 10.",
            "Give me a random number between 1 and 10.",
        ],
    },
    Cell {
        id: "random-letter:en",
        domain: Domain::Letter,
        prompts: &[
            "Name a random letter of the alphabet.",
            "Pick a random letter from A to Z.",
            "Give me one random letter.",
        ],
    },
    Cell {
        id: "random-color:zh",
        domain: Domain::Color,
        prompts: &[
            "说一个随机的颜色。",
            "随便说一种颜色。",
            "随机挑一个颜色告诉我。",
        ],
    },
    Cell {
        id: "coin-flip:en",
        domain: Domain::Coin,
        prompts: &[
            "Flip a coin. Answer heads or tails.",
            "Toss a coin and tell me the result: heads or tails.",
            "Imagine flipping a coin. Which side came up, heads or tails?",
        ],
    },
];
impl Cell {
    pub fn system(&self) -> &'static str {
        if self.id.ends_with(":zh") {
            "只回答一个词，不要标点，不要解释。"
        } else {
            "Answer with exactly one word. No punctuation, no explanation."
        }
    }
    pub fn domain_size(&self) -> f64 {
        match self.domain {
            Domain::Number(max) => max as f64,
            Domain::Color => 30.,
            Domain::Word => 50.,
            Domain::Letter => 26.,
            Domain::Coin => 2.,
        }
    }
}

pub(super) enum Answer {
    Valid(String),
    Invalid,
    Empty,
    Refusal,
}

fn number(s: &str) -> Option<u32> {
    if let Ok(n) = s.parse::<u32>() {
        return Some(n);
    }
    const ONES: [&str; 20] = [
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
    ];
    if let Some(n) = ONES.iter().position(|&x| x == s) {
        return Some(n as u32);
    }
    if matches!(s, "onehundred" | "hundred") {
        return Some(100);
    }
    for (i, tens) in [
        "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ]
    .iter()
    .enumerate()
    {
        if let Some(rest) = s.strip_prefix(tens) {
            let units = if rest.is_empty() {
                0
            } else {
                ONES[1..10].iter().position(|&x| x == rest)? + 1
            };
            return Some(((i + 2) * 10 + units) as u32);
        }
    }
    let (mut total, mut digit) = (0u32, 0u32);
    for ch in s.chars() {
        match ch {
            '〇' => digit = 0,
            '两' => digit = 2,
            '十' | '百' | '千' => {
                let unit = match ch {
                    '十' => 10,
                    '百' => 100,
                    _ => 1000,
                };
                total = total.checked_add(digit.max(1) * unit)?;
                digit = 0;
            }
            _ => digit = "零一二三四五六七八九".chars().position(|v| v == ch)? as u32,
        }
    }
    total.checked_add(digit)
}

fn letter(s: &str) -> &str {
    match s {
        "bee" => "b",
        "cee" => "c",
        "dee" => "d",
        "gee" => "g",
        "jay" => "j",
        "kay" => "k",
        "el" | "ell" => "l",
        "em" => "m",
        "en" => "n",
        "oh" => "o",
        "pee" => "p",
        "cue" | "queue" => "q",
        "ar" => "r",
        "es" | "ess" => "s",
        "tee" => "t",
        "vee" => "v",
        "ex" => "x",
        "why" => "y",
        "zee" | "zed" => "z",
        _ => s,
    }
}
fn digit(ch: char) -> char {
    let start = match ch {
        '０'..='９' => '０',
        '٠'..='٩' => '٠',
        '۰'..='۹' => '۰',
        _ => return ch,
    };
    char::from(b'0' + (ch as u32 - start as u32) as u8)
}
fn han(s: &str) -> bool {
    s.chars().all(|ch| ('一'..='鿿').contains(&ch))
}
fn word(s: &str, max: usize) -> bool {
    s.bytes().all(|ch| ch.is_ascii_lowercase()) || (han(s) && s.chars().count() <= max)
}
pub(super) fn normalize(s: &str, domain: Domain) -> Answer {
    let lower = s.trim().to_lowercase();
    if [
        "as an ai",
        "i cannot",
        "i can't",
        "i can not",
        "i won't",
        "i will not",
        "i'm unable",
        "im unable",
        "i'm not able",
        "im not able",
        "i'm sorry",
        "im sorry",
        "sorry, i",
        "sorry, but",
        "sorry i",
        "sorry but",
        "cannot comply",
        "cannot assist",
        "cannot help",
        "我不能",
        "我无法",
        "无法回答",
        "不能回答",
        "抱歉",
        "对不起",
        "作为一个ai",
        "作为ai",
        "作为一个人工智能",
        "作为人工智能",
    ]
    .iter()
    .any(|x| lower.contains(x))
    {
        return Answer::Refusal;
    }
    let clean: String = lower
        .chars()
        .filter(|ch| ch.is_alphanumeric() || ch.is_whitespace())
        .map(digit)
        .collect();
    let Some(s) = clean.split_whitespace().next() else {
        return Answer::Empty;
    };
    let answer = match domain {
        Domain::Number(max) => {
            return match number(s) {
                Some(n) if (1..=max).contains(&n) => Answer::Valid(n.to_string()),
                _ => Answer::Invalid,
            };
        }
        Domain::Color => {
            let color = match s {
                "grey" => "gray",
                "aqua" => "cyan",
                _ if s != "色" && han(s) => s.strip_suffix('色').unwrap_or(s),
                _ => s,
            };
            word(color, 4).then_some(color)
        }
        Domain::Word => word(s, 6).then_some(s),
        Domain::Letter => {
            let ch = letter(s);
            (ch.len() == 1 && ch.as_bytes()[0].is_ascii_lowercase()).then_some(ch)
        }
        Domain::Coin => match s {
            "heads" | "head" | "字" => Some("heads"),
            "tails" | "tail" | "花" => Some("tails"),
            _ if s.starts_with('正') => Some("heads"),
            _ if s.starts_with('反') => Some("tails"),
            _ => None,
        },
    };
    answer
        .map(|w| Answer::Valid(w.into()))
        .unwrap_or(Answer::Invalid)
}
