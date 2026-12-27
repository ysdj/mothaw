pub(crate) mod providers;
use crate::{
    config::{Config, token},
    core::Failure,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Instant,
};
const BAD: Failure = (
    "invalid_file_capability",
    "The selected file is unavailable",
);
const EXPORT_BAD: Failure = ("invalid_file_capability", "The export is unavailable");
const INVALID: Failure = ("invalid_package", "Invalid configuration package");
const INVALID_PLAN: Failure = ("invalid_import_plan", "Choose the import file again");
const INVALID_SECTIONS: Failure = (
    "invalid_sections",
    "Choose only sections detected in the selected file",
);
const CONFLICT: Failure = (
    "revision_conflict",
    "Configuration changed; reload before editing",
);
const FORMAT: &str = "young-router-configuration-package";
const CORE: &str = "young-router-core-package";
const DOMAIN: &str = "young-router-domain-settings";
type DomainValidator<'a> =
    dyn Fn(&str, &Value, &serde_json::Map<String, Value>) -> Result<(), Failure> + 'a;
pub struct Pair {
    pub config: String,
    pub disabled: Option<String>,
}
pub struct Imported {
    pub providers: Option<Pair>,
    pub language: Option<String>,
    pub runtime: Option<crate::runtime::Draft>,
    pub other: serde_json::Map<String, Value>,
}
fn unpack(mut file: Value) -> Result<serde_json::Map<String, Value>, Failure> {
    if file["version"] != 1 {
        return Err(INVALID);
    }
    let format = file["format"].take();
    let fields = file.as_object().ok_or(INVALID)?.len();
    if format == DOMAIN {
        let name = file["domain"]
            .as_str()
            .filter(|s| matches!(*s, "providers_models" | "runtime"))
            .ok_or(INVALID)?
            .to_owned();
        if fields != 4 || !file["settings"].is_object() {
            return Err(INVALID);
        }
        return Ok([(name, file["settings"].take())].into_iter().collect());
    }
    if fields != 3 || (format != FORMAT && format != CORE) {
        return Err(INVALID);
    }
    let Value::Object(mut sections) = file["sections"].take() else {
        return Err(INVALID);
    };
    if format == FORMAT
        && let Some(values) = sections.remove("runtime_settings")
        && sections.insert("runtime".into(), values).is_some()
    {
        return Err(INVALID);
    }
    if sections.is_empty() {
        return Err(INVALID);
    }
    for (name, section) in &mut sections {
        if !matches!(
            name.as_str(),
            "providers_models"
                | "runtime"
                | "language"
                | "relay_accounts"
                | "codex"
                | "claude"
                | "webdav"
        ) || !section.is_object()
        {
            return Err(INVALID);
        }
        if name != "language"
            && let Some(domain) = section.as_object_mut().unwrap().remove("domain")
            && domain != name.as_str()
        {
            return Err(INVALID);
        }
    }
    Ok(sections)
}
fn comparable_path(path: &Path) -> PathBuf {
    if let Ok(path) = std::fs::canonicalize(path) {
        return path;
    }
    if let Some(parent) = path.parent()
        && let Ok(parent) = std::fs::canonicalize(parent)
    {
        return parent.join(path.file_name().unwrap_or_default());
    }
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|current| current.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}
fn same_path(left: &Path, right: &Path) -> bool {
    comparable_path(left) == comparable_path(right)
}
enum Data {
    Destination,
    Download(Vec<u8>),
    Upload(Vec<u8>, String),
    ExportPath(PathBuf),
    ImportPath(PathBuf),
    #[allow(dead_code)]
    ClaudeProfilePath(PathBuf),
    Plan(u64, Box<Imported>),
}
struct Entry {
    owner: String,
    created: Instant,
    data: Data,
}
#[derive(Default)]
pub struct Store(HashMap<String, Entry>);
impl Store {
    pub fn remove(&mut self, s: &str) {
        self.0.retain(|_, e| e.owner != s)
    }
    fn put_file(&mut self, s: &str, data: Data) -> String {
        let id = token();
        self.0.insert(
            id.clone(),
            Entry {
                owner: s.into(),
                created: Instant::now(),
                data,
            },
        );
        id
    }
    fn put_plan(&mut self, s: &str, data: Data) -> Result<String, Failure> {
        self.0.retain(|_, e| {
            !matches!(e.data, Data::Plan(..)) || e.created.elapsed().as_secs() < 600
        });
        let mut owned = self
            .0
            .iter()
            .filter(|(_, e)| e.owner == s && matches!(e.data, Data::Plan(..)))
            .map(|(id, e)| (id.clone(), e.created))
            .collect::<Vec<_>>();
        owned.sort_by_key(|(_, created)| *created);
        while owned.len() >= 16 {
            let (id, _) = owned.remove(0);
            self.0.remove(&id);
        }
        let id = token();
        self.0.insert(
            id.clone(),
            Entry {
                owner: s.into(),
                created: Instant::now(),
                data,
            },
        );
        Ok(id)
    }
    fn take_import(&mut self, s: &str, id: &Value) -> Result<Data, Failure> {
        let id = id.as_str().ok_or(BAD)?;
        let valid = self.0.get(id).is_some_and(|entry| match &entry.data {
            Data::ImportPath(_) => true,
            Data::Upload(..) => entry.owner == s,
            _ => false,
        });
        if !valid {
            return Err(BAD);
        }
        Ok(self.0.remove(id).unwrap().data)
    }
    fn take_download(&mut self, s: &str, id: &Value) -> Result<Data, Failure> {
        let id = id.as_str().ok_or(BAD)?;
        if self
            .0
            .get(id)
            .is_none_or(|entry| entry.owner != s || !matches!(&entry.data, Data::Download(_)))
        {
            return Err(BAD);
        }
        Ok(self.0.remove(id).unwrap().data)
    }
    pub fn import_path(&mut self, _s: &str, id: &Value) -> Result<PathBuf, Failure> {
        let id = id.as_str().ok_or(BAD)?;
        let valid = self
            .0
            .get(id)
            .is_some_and(|entry| matches!(entry.data, Data::ImportPath(_)));
        if !valid {
            return Err(BAD);
        }
        let Data::ImportPath(path) = self.0.remove(id).unwrap().data else {
            unreachable!("import capability validated above")
        };
        Ok(path)
    }
    pub fn register_path(&mut self, s: &str, p: &Value) -> Result<Value, Failure> {
        let object = p.as_object().ok_or(BAD)?;
        if object.len() != 2 || !object.contains_key("purpose") || !object.contains_key("path") {
            return Err(BAD);
        }
        let purpose = p["purpose"].as_str().ok_or(BAD)?.trim();
        let raw_path = p["path"].as_str().ok_or(BAD)?;
        if raw_path.is_empty() || raw_path.len() > 16_384 || raw_path.contains(['\0', '\r', '\n']) {
            return Err(BAD);
        }
        let path = if raw_path == "~" || raw_path.starts_with("~/") {
            let home = std::env::var_os("HOME").map(PathBuf::from).ok_or(BAD)?;
            home.join(raw_path.strip_prefix("~/").unwrap_or(""))
        } else {
            PathBuf::from(raw_path)
        };
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                return Err(BAD);
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && purpose == "export" => {}
            Err(_) => return Err(BAD),
        }
        let data = match purpose {
            "import" => Data::ImportPath(path),
            "export" => Data::ExportPath(path),
            "claude-profile" => Data::ClaudeProfilePath(path),
            _ => return Err(BAD),
        };
        Ok(json!({"protocol_version":1,"token":self.put_file(s,data)}))
    }
    pub fn transfer(&mut self, s: &str, p: &Value, upload: bool) -> Result<Value, Failure> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let n = p.as_object().ok_or(BAD)?.len();
        if !upload && n == 1 {
            let Data::Download(b) = self.take_download(s, &p["token"]).map_err(|_| EXPORT_BAD)?
            else {
                return Err(EXPORT_BAD);
            };
            return Ok(json!({"protocol_version":1,"data":STANDARD.encode(b)}));
        }
        let name = p["name"]
            .as_str()
            .filter(|v| !v.is_empty() && v.len() <= 255)
            .ok_or(BAD)?;
        let data = if upload
            && n == 4
            && p["purpose"] == "import"
            && matches!(
                Path::new(name)
                    .extension()
                    .and_then(|value| value.to_str())
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                Some("json" | "yaml" | "yml" | "toml" | "sql")
            ) {
            let b = STANDARD
                .decode(p["data"].as_str().ok_or(BAD)?)
                .map_err(|_| BAD)?;
            if b.len() > 6 * 1024 * 1024 || p["size"] != b.len() {
                return Err(BAD);
            }
            Data::Upload(b, name.to_owned())
        } else if !upload && n == 2 && p["purpose"] == "export" {
            Data::Destination
        } else {
            return Err(BAD);
        };
        Ok(json!({"protocol_version":1,"token":self.put_file(s,data)}))
    }
    #[allow(clippy::too_many_arguments)]
    pub fn execute(
        &mut self,
        m: &str,
        s: &str,
        p: &Value,
        rev: u64,
        settings_revision: u64,
        original: &str,
        disabled: Option<&str>,
        language: &str,
        language_dirty: bool,
        runtime: &crate::runtime::Draft,
        settings: &crate::runtime::Runtime,
        other: &serde_json::Map<String, Value>,
        dirty_domains: &serde_json::Map<String, Value>,
        active_paths: &[PathBuf],
        validate_other: &DomainValidator<'_>,
    ) -> Result<(Value, Option<Imported>), Failure> {
        let requested = if m == "import_preview" {
            Vec::new()
        } else {
            let requested = p["sections"]
                .as_array()
                .ok_or(("invalid_sections", "Choose configuration sections"))?;
            if requested.is_empty()
                || requested.iter().any(|v| {
                    !matches!(
                        v.as_str(),
                        Some(
                            "providers_models"
                                | "language"
                                | "runtime"
                                | "relay_accounts"
                                | "codex"
                                | "claude"
                                | "webdav"
                        )
                    )
                })
                || requested
                    .iter()
                    .enumerate()
                    .any(|(i, v)| requested[..i].contains(v))
            {
                return Err(("invalid_sections", "Choose configuration sections"));
            }
            requested.clone()
        };
        let preview = |names: &[Value]| -> Value {
            Value::Object(
                names
                    .iter()
                    .map(|name| {
                        let name = name.as_str().unwrap();
                        let replacing = match name {
                            "runtime" => runtime.dirty(),
                            "language" => language_dirty,
                            domain => dirty_domains
                                .get(domain)
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        };
                        (
                            name.into(),
                            json!({"available":true,"will_replace_draft":replacing}),
                        )
                    })
                    .collect(),
            )
        };
        if m == "export" {
            let id = p["destination_token"].as_str().ok_or(BAD)?;
            let entry = self
                .0
                .get(id)
                .filter(|entry| match &entry.data {
                    Data::ExportPath(_) => true,
                    Data::Destination => entry.owner == s,
                    _ => false,
                })
                .ok_or(BAD)?;
            let destination = match &entry.data {
                Data::Destination => None,
                Data::ExportPath(path) => Some(path.clone()),
                _ => return Err(BAD),
            };
            let core = requested.iter().any(|value| {
                value == "language"
                    || !matches!(value.as_str(), Some("providers_models" | "runtime"))
            });
            let mut sections = serde_json::Map::new();
            if requested.iter().any(|v| v == "providers_models") {
                let mut section = json!({"document":{"config":original,"disabled":disabled}});
                if core || requested.len() == 1 {
                    section["providers"] = providers::export(&Pair {
                        config: original.to_owned(),
                        disabled: disabled.map(str::to_owned),
                    })?;
                    if core {
                        section["domain"] = "providers_models".into();
                    }
                }
                sections.insert("providers_models".into(), section);
            }
            if requested.iter().any(|v| v == "language") {
                sections.insert(
                    "language".into(),
                    json!({"domain":"language","choice":language}),
                );
            }
            if requested.iter().any(|v| v == "runtime") {
                if core {
                    sections.insert(
                        "runtime".into(),
                        json!({"domain":"runtime","values":runtime.export_values()}),
                    );
                } else if requested.len() == 1 {
                    sections.insert("runtime".into(), json!({"values":runtime.export_values()}));
                } else {
                    sections.insert(
                        "runtime_settings".into(),
                        json!({"values":settings.draft()?.export_values()}),
                    );
                }
            }
            for name in ["relay_accounts", "codex", "claude", "webdav"] {
                if requested.iter().any(|value| value == name) {
                    sections.insert(name.into(), other.get(name).cloned().ok_or(INVALID)?);
                }
            }
            let package = if !core && requested.len() == 1 {
                let name = requested[0].as_str().unwrap();
                json!({"format":DOMAIN,"version":1,"domain":name,"settings":sections.remove(name)})
            } else {
                json!({"format":if core {CORE} else {FORMAT},"version":1,"sections":sections})
            };
            let encoded = package.to_string();
            let bytes = encoded.as_bytes();
            if bytes.len() > 6 * 1024 * 1024 {
                return Err(("export_failed", "Package exceeds the size limit"));
            }
            if let Some(path) = destination {
                self.0.remove(id);
                if std::fs::symlink_metadata(&path)
                    .is_ok_and(|metadata| metadata.file_type().is_symlink() || !metadata.is_file())
                {
                    return Err(BAD);
                }
                if active_paths.iter().any(|active| same_path(&path, active)) {
                    return Err((
                        "export_failed",
                        "Choose a file outside the active settings files",
                    ));
                }
                crate::config::save(&path, &encoded).map_err(|_| {
                    (
                        "export_failed",
                        "The selected settings could not be exported",
                    )
                })?;
            } else {
                self.0
                    .get_mut(id)
                    .expect("destination capability still exists")
                    .data = Data::Download(bytes.to_vec());
            }
            return Ok((
                json!({"revision":rev,"section_count":requested.len(),"sections":requested}),
                None,
            ));
        }
        // import_preview owns its temporary source capability regardless of
        // whether the requested revision is still current. Spend it before
        // the conflict check so refused previews cannot be retried with a
        // stale upload or keep temporary import bytes/path capabilities alive.
        let preview_source = if m == "import_preview" {
            Some(self.take_import(s, &p["source_token"])?)
        } else {
            None
        };
        if m != "import"
            && !crate::core::revision_covers(p["revision"].as_u64(), rev, settings_revision)
        {
            return Err(if m == "import_preview" {
                CONFLICT
            } else {
                INVALID
            });
        }
        if m == "import_preview" {
            let (b, upload_name, source_path) = match preview_source.expect("preview source") {
                Data::Upload(bytes, name) => (bytes, Some(name), None),
                Data::ImportPath(path) => {
                    let bytes = std::fs::read(&path).map_err(|_| BAD)?;
                    (bytes, None, Some(path))
                }
                _ => return Err(BAD),
            };
            let parsed = serde_json::from_slice::<Value>(&b).ok();
            let native = parsed.as_ref().and_then(|file| file["format"].as_str());
            let sections = if native.is_some_and(|format| matches!(format, CORE | DOMAIN | FORMAT))
            {
                unpack(parsed.expect("recognized package has parsed JSON"))?
            } else {
                let imported = match source_path {
                    Some(path) => crate::import_external::import_explicit(&path)?,
                    None => {
                        let name = upload_name.expect("uploaded import has a filename");
                        let extension = Path::new(&name)
                            .extension()
                            .and_then(|value| value.to_str())
                            .map(|value| format!(".{}", value.to_ascii_lowercase()))
                            .unwrap_or_default();
                        let mut temporary = tempfile::Builder::new()
                            .suffix(&extension)
                            .tempfile()
                            .map_err(|_| BAD)?;
                        use std::io::Write;
                        temporary.write_all(&b).map_err(|_| BAD)?;
                        temporary.flush().map_err(|_| BAD)?;
                        crate::import_external::import_explicit(temporary.path())?
                    }
                };
                let rows = imported["providers"].as_array().ok_or(INVALID)?;
                json!({"providers_models":{"providers":rows}})
                    .as_object()
                    .cloned()
                    .ok_or(INVALID)?
            };
            let imported_runtime = if let Some(sec) = sections.get("runtime") {
                if sec.as_object().is_none_or(|o| o.len() != 1) || !sec["values"].is_object() {
                    return Err(INVALID);
                }
                let mut draft = runtime.clone();
                draft
                    .patch(&json!({"type":"patch","payload":sec}))
                    .map_err(|_| INVALID)?;
                Some(draft)
            } else {
                None
            };
            let providers = if let Some(sec) = sections.get("providers_models") {
                if sec
                    .as_object()
                    .is_none_or(|o| o.keys().any(|k| k != "document" && k != "providers"))
                    || sec.get("providers").is_some_and(|v| !v.is_array())
                {
                    return Err(INVALID);
                }
                let pair = if let Some(doc) = sec.get("document") {
                    if doc.as_object().is_none_or(|o| o.len() != 2)
                        || !matches!(doc.get("disabled"), Some(Value::String(_) | Value::Null))
                    {
                        return Err(INVALID);
                    }
                    let raw = doc["config"].as_str().ok_or(INVALID)?;
                    Config::parse(raw).map_err(|_| INVALID)?;
                    let disabled = doc["disabled"].as_str().map(str::to_owned);
                    crate::core::validate_disabled(disabled.as_deref()).map_err(|_| INVALID)?;
                    Pair {
                        config: raw.into(),
                        disabled,
                    }
                } else {
                    if sec.get("providers").is_none() {
                        return Err(INVALID);
                    }
                    Pair {
                        config: original.to_owned(),
                        disabled: disabled.map(str::to_owned),
                    }
                };
                Some(match sec.get("providers") {
                    Some(rows) => providers::import(pair, rows)?,
                    None => pair,
                })
            } else {
                None
            };
            let imported_language = if let Some(sec) = sections.get("language") {
                if sec.as_object().is_none_or(|o| o.len() != 2) || sec["domain"] != "language" {
                    return Err(INVALID);
                }
                let choice = sec["choice"]
                    .as_str()
                    .filter(|v| ["system", "en", "zh-Hans"].contains(v))
                    .ok_or(INVALID)?;
                Some(choice.to_owned())
            } else {
                None
            };
            let mut imported_other = serde_json::Map::new();
            for name in ["relay_accounts", "codex", "claude", "webdav"] {
                if let Some(section) = sections.get(name) {
                    match name {
                        "relay_accounts"
                            if section.as_object().is_some_and(|fields| {
                                fields.len() == 1 && section["storage"].is_object()
                            }) => {}
                        "codex"
                            if section.as_object().is_some_and(|fields| {
                                fields.len() == 2
                                    && section["config_text"].is_string()
                                    && section["auth_text"].is_string()
                            }) => {}
                        "claude"
                            if section.as_object().is_some_and(|fields| {
                                fields.contains_key("settings")
                                    && fields.keys().all(|key| {
                                        matches!(key.as_str(), "settings" | "desktop" | "developer")
                                    })
                                    && section["settings"].is_object()
                                    && section.get("desktop").is_none_or(|desktop| {
                                        desktop.as_object().is_some_and(|rows| {
                                            rows.len() == 1 && desktop["config"].is_object()
                                        })
                                    })
                                    && section.get("developer").is_none_or(Value::is_object)
                            }) => {}
                        "webdav"
                            if section.as_object().is_some_and(|fields| {
                                fields.len() == 2
                                    && section["settings"].is_object()
                                    && section["enabled"].is_boolean()
                            }) => {}
                        _ => return Err(INVALID),
                    }
                    let mut restored = section.clone();
                    restored["domain"] = name.into();
                    validate_other(name, &restored, &sections)?;
                    imported_other.insert(name.into(), restored);
                }
            }
            let detected: Vec<Value> = sections.keys().map(|s| s.clone().into()).collect();
            let id = self.put_plan(
                s,
                Data::Plan(
                    rev,
                    Box::new(Imported {
                        providers,
                        language: imported_language,
                        runtime: imported_runtime,
                        other: imported_other,
                    }),
                ),
            )?;
            Ok((
                json!({"revision":rev,"import_plan_token":id,"detected_sections":detected,"preview":preview(&detected)}),
                None,
            ))
        } else {
            let token = p["import_plan_token"]
                .as_str()
                .filter(|token| !token.is_empty() && token.len() <= 256)
                .ok_or(INVALID_PLAN)?;
            let entry = self
                .0
                .get(token)
                .filter(|entry| entry.owner == s && entry.created.elapsed().as_secs() < 600)
                .ok_or(INVALID_PLAN)?;
            let Data::Plan(plan_revision, imported) = &entry.data else {
                return Err(INVALID_PLAN);
            };
            let expected_revision = p["revision"].as_u64().ok_or(INVALID)?;
            if expected_revision != rev || *plan_revision != rev {
                return Err(CONFLICT);
            }
            let present = |key: &str| match key {
                "providers_models" => imported.providers.is_some(),
                "language" => imported.language.is_some(),
                "runtime" => imported.runtime.is_some(),
                other => imported.other.contains_key(other),
            };
            if requested
                .iter()
                .filter_map(Value::as_str)
                .any(|name| !present(name))
            {
                return Err(INVALID_SECTIONS);
            }
            let Some(Entry {
                data: Data::Plan(_, imported),
                ..
            }) = self.0.remove(token)
            else {
                return Err(INVALID_PLAN);
            };
            let mut imported = *imported;
            let select = |key: &str, present: bool| -> Result<bool, Failure> {
                let wanted = requested.iter().any(|v| v == key);
                if wanted && !present {
                    return Err(INVALID_SECTIONS);
                }
                Ok(wanted)
            };
            if !select("providers_models", imported.providers.is_some())? {
                imported.providers = None;
            }
            if !select("language", imported.language.is_some())? {
                imported.language = None;
            }
            if !select("runtime", imported.runtime.is_some())? {
                imported.runtime = None;
            }
            for name in ["relay_accounts", "codex", "claude", "webdav"] {
                if !select(name, imported.other.contains_key(name))? {
                    imported.other.remove(name);
                }
            }
            Ok((
                json!({"draft_domains":requested,"preview":preview(&requested)}),
                Some(imported),
            ))
        }
    }
}
