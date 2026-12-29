use super::{Failure, INVALID};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Value, json};
use std::{fmt, sync::LazyLock};

pub(super) const RETAIN: &str = "__YOUNG_ROUTER_RETAIN_EXISTING__";
const MIB: f64 = 1048576.;

#[derive(Deserialize)]
pub(super) struct Spec {
    pub key: String,
    pub kind: String,
    pub default: String,
    minimum: Option<f64>,
    maximum: Option<f64>,
    #[serde(default)]
    options: Vec<String>,
    #[serde(default)]
    pub secret: bool,
    #[serde(default)]
    hidden: bool,
    #[serde(flatten)]
    metadata: serde_json::Map<String, Value>,
}
pub(super) static SCHEMA: LazyLock<Vec<Spec>> =
    LazyLock::new(|| serde_json::from_str(include_str!("schema.json")).expect("runtime schema"));
pub(super) fn spec(key: &str) -> Result<&'static Spec, Failure> {
    SCHEMA.iter().find(|s| s.key == key).ok_or(INVALID)
}
fn decimal(n: f64) -> String {
    format!("{n:.6}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}
fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}
impl Spec {
    // Environment overrides historically accept out-of-range durations and clamp them.
    pub fn environment_value(&self, raw: &str) -> Option<String> {
        if self.kind == "int" {
            let n = raw.trim().parse::<isize>().ok()?;
            return Some(
                n.clamp(self.minimum? as isize, self.maximum? as isize)
                    .to_string(),
            );
        }
        if self.kind == "float" {
            let n = raw.trim().parse::<f64>().ok().filter(|n| n.is_finite())?;
            return Some(decimal(n.clamp(self.minimum?, self.maximum?)));
        }
        self.normalize(raw).ok()
    }
    pub fn normalize(&self, raw: &str) -> Result<String, Failure> {
        if raw == RETAIN || raw.contains('\0') {
            return Err(INVALID);
        }
        let text = raw.trim();
        let text = if text.is_empty() {
            self.default.as_str()
        } else {
            text
        };
        match self.kind.as_str() {
            "optional_int" if text.is_empty() => Ok(String::new()),
            "int" | "float" | "optional_int" | "mb" => {
                let int = self.kind.ends_with("int");
                let valid = digits(text)
                    || (!int
                        && text
                            .split_once('.')
                            .is_some_and(|(a, b)| digits(a) && digits(b)));
                if !valid {
                    return Err(INVALID);
                }
                let n = text.parse::<f64>().map_err(|_| INVALID)?;
                if !n.is_finite()
                    || self.minimum.is_some_and(|min| n < min)
                    || self.maximum.is_some_and(|max| n > max)
                {
                    return Err(INVALID);
                }
                Ok(decimal(n))
            }
            "bool" => match text.to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => Ok("1".into()),
                "0" | "false" | "no" | "off" => Ok("0".into()),
                _ => Err(INVALID),
            },
            "enum" => {
                let choice = text.to_ascii_lowercase();
                self.options
                    .contains(&choice)
                    .then_some(choice)
                    .ok_or(INVALID)
            }
            "string" if !raw.contains(['\n', '\r', '#']) => Ok(text.to_owned()),
            "json" if text.len() <= 256 * 1024 => {
                let StrictJson(value) = serde_json::from_str(text).map_err(|_| INVALID)?;
                value.is_object().then(|| value.to_string()).ok_or(INVALID)
            }
            _ => Err(INVALID),
        }
    }
    pub fn decode(&self, stored: &str) -> Result<String, Failure> {
        if self.kind == "mb" {
            if !digits(stored) {
                return Err(INVALID);
            }
            let bytes = stored.parse::<u64>().map_err(|_| INVALID)?;
            return self.normalize(&decimal(bytes as f64 / MIB));
        }
        if self.kind == "json"
            && let Some(encoded) = stored.strip_prefix("base64:")
        {
            let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| INVALID)?;
            return self.normalize(std::str::from_utf8(&bytes).map_err(|_| INVALID)?);
        }
        self.normalize(stored)
    }
    pub fn encode(&self, value: &str) -> String {
        match self.kind.as_str() {
            "json" => format!("base64:{}", URL_SAFE_NO_PAD.encode(value)),
            "mb" => (value.parse::<f64>().unwrap() * MIB)
                .round_ties_even()
                .to_string(),
            _ => value.to_owned(),
        }
    }
    pub fn field(&self, default: &str, value: &str, original: &str) -> Value {
        let kind = match self.kind.as_str() {
            "int" | "optional_int" => "integer",
            "mb" | "float" => "number",
            "bool" => "toggle",
            "enum" => "choice",
            "string" => "text",
            k => k,
        };
        let configured = value != default;
        let retained = self.secret && original != default;
        let mut field = json!({"key":self.key,"id":self.key,"kind":kind,"storage_kind":self.kind,"default":default,
            "minimum":self.minimum,"maximum":self.maximum,"secret":self.secret,"hidden":self.hidden,
            "configured":configured,"retained":retained,"will_clear":retained&&!configured,
            "options":self.options.iter().filter(|o|*o!="inherit").collect::<Vec<_>>(),
            "value": if self.secret&&configured {"configured"}else{value},"unit":""});
        field.as_object_mut().unwrap().extend(self.metadata.clone());
        if self.key == "LITELLM_PORT" {
            field["host_stated"] = false.into()
        }
        field
    }
}

// Value's default map decoder silently replaces repeated provider fields.
struct StrictJson(Value);
impl<'de> Deserialize<'de> for StrictJson {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Strict;
        impl<'de> Visitor<'de> for Strict {
            type Value = StrictJson;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("JSON without duplicate keys")
            }
            fn visit_unit<E: de::Error>(self) -> Result<StrictJson, E> {
                Ok(StrictJson(Value::Null))
            }
            fn visit_i64<E: de::Error>(self, n: i64) -> Result<StrictJson, E> {
                Ok(StrictJson(n.into()))
            }
            fn visit_u64<E: de::Error>(self, n: u64) -> Result<StrictJson, E> {
                Ok(StrictJson(n.into()))
            }
            fn visit_f64<E: de::Error>(self, n: f64) -> Result<StrictJson, E> {
                Ok(StrictJson(n.into()))
            }
            fn visit_bool<E: de::Error>(self, b: bool) -> Result<StrictJson, E> {
                Ok(StrictJson(b.into()))
            }
            fn visit_str<E: de::Error>(self, s: &str) -> Result<StrictJson, E> {
                Ok(StrictJson(s.into()))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<StrictJson, A::Error> {
                let mut items = vec![];
                while let Some(StrictJson(v)) = seq.next_element()? {
                    items.push(v)
                }
                Ok(StrictJson(Value::Array(items)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<StrictJson, A::Error> {
                let mut items = serde_json::Map::new();
                while let Some((k, StrictJson(v))) = map.next_entry()? {
                    if items.insert(k, v).is_some() {
                        return Err(de::Error::custom("duplicate key"));
                    }
                }
                Ok(StrictJson(Value::Object(items)))
            }
        }
        d.deserialize_any(Strict)
    }
}
