use crate::core::Failure;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};

const INVALID: Failure = ("invalid_config", "Unsupported language");
const IO: Failure = (
    "persistence_error",
    "Cannot read or save language preference",
);
const CONFLICT: Failure = (
    "revision_conflict",
    "Language preference changed; reload before editing",
);
const OPTIONS: [&str; 3] = ["system", "en", "zh-Hans"];

pub fn resolve(choice: &str) -> &str {
    if choice != "system" {
        return choice;
    }
    let locale = system_locale().trim().to_lowercase().replace('_', "-");
    if locale == "zh" || locale.starts_with("zh-") {
        "zh-Hans"
    } else {
        "en"
    }
}

fn system_locale() -> String {
    for name in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(name)
            && !value.is_empty()
            && value != "C"
            && value != "C.UTF-8"
            && value != "POSIX"
        {
            return value;
        }
    }
    #[cfg(target_os = "macos")]
    if let Ok(output) = std::process::Command::new("defaults")
        .args(["read", "-g", "AppleLanguages"])
        .output()
        && output.status.success()
    {
        let value = String::from_utf8_lossy(&output.stdout);
        if let Some(language) = value
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with('"') && line.ends_with('"'))
        {
            return language.trim_matches('"').to_owned();
        }
    }
    "en".into()
}

pub struct Language {
    path: PathBuf,
    choice: String,
    baseline: Option<String>,
}
#[derive(Clone)]
pub struct Draft {
    baseline: Option<String>,
    choice: String,
    original: String,
    path: PathBuf,
}

fn read(path: &Path) -> Result<Option<String>, Failure> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => return Err(IO),
        Ok(_) => (),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(IO),
    }
    match fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(_) => Err(IO),
    }
}
fn parse(raw: Option<&str>) -> Result<String, Failure> {
    let Some(raw) = raw else {
        return Ok("system".into());
    };
    let value: Value = serde_json::from_str(raw).map_err(|_| INVALID)?;
    let obj = value.as_object().ok_or(INVALID)?;
    let choice = match obj.get("language") {
        Some(value) => value.as_str().ok_or(INVALID)?,
        None => "system",
    };
    OPTIONS
        .contains(&choice)
        .then_some(choice.to_owned())
        .ok_or(INVALID)
}
impl Language {
    pub fn open(root: &Path) -> Result<Self, Failure> {
        let path = std::env::var_os("YOUNG_ROUTER_LANGUAGE_FILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("language.json"));
        let baseline = read(&path)?;
        Ok(Self {
            choice: parse(baseline.as_deref())?,
            path,
            baseline,
        })
    }
    pub fn draft(&self) -> Result<Draft, Failure> {
        Ok(Draft {
            baseline: self.baseline.clone(),
            original: self.choice.clone(),
            choice: self.choice.clone(),
            path: self.path.clone(),
        })
    }
    pub fn apply(&mut self, draft: &Draft) -> Result<(), Failure> {
        if read(&self.path)? != draft.baseline {
            return Err(CONFLICT);
        }
        let text =
            serde_json::to_string_pretty(&json!({"language":draft.choice})).map_err(|_| IO)? + "\n";
        crate::config::save(&self.path, &text).map_err(|_| IO)?;
        self.choice = draft.choice.clone();
        self.baseline = Some(text);
        Ok(())
    }
    pub fn reload(&mut self) -> Result<(), Failure> {
        let baseline = read(&self.path)?;
        self.choice = parse(baseline.as_deref())?;
        self.baseline = baseline;
        Ok(())
    }
    pub fn choice(&self) -> &str {
        &self.choice
    }
}
impl Draft {
    pub fn dirty(&self) -> bool {
        self.choice != self.original
    }
    fn reload(&mut self) -> Result<(), Failure> {
        let baseline = read(&self.path)?;
        let choice = parse(baseline.as_deref())?;
        self.baseline = baseline;
        self.original = choice.clone();
        self.choice = choice;
        Ok(())
    }
    pub fn patch(&mut self, action: &Value) -> Result<(), Failure> {
        let name = action
            .get("type")
            .or_else(|| action.get("action"))
            .or_else(|| action.get("name"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .replace(['-', '.', '/'], "_")
            .to_ascii_lowercase();
        if name == "reload" {
            return self.reload();
        }
        if !matches!(
            name.as_str(),
            "set" | "select" | "set_language" | "setlanguage" | "set_apply"
        ) {
            return Err(INVALID);
        }
        let payload = action.get("payload").unwrap_or(action);
        let value = payload
            .get("language")
            .or_else(|| payload.get("choice"))
            .and_then(Value::as_str)
            .or_else(|| payload.as_str())
            .ok_or(INVALID)?;
        if OPTIONS.contains(&value) {
            self.choice = value.into();
            Ok(())
        } else {
            Err(INVALID)
        }
    }
    pub fn snapshot(&self, revision: u64) -> Value {
        let resolved = resolve(&self.choice);
        json!({"domain":"language","revision":revision,"choice":self.choice,"resolved":resolved,"options":OPTIONS})
    }
}
