use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Value};
use std::fmt;

pub(crate) struct MessageError {
    pub(crate) code: &'static str,
    pub(crate) message: &'static str,
}

const INVALID_JSON: MessageError = MessageError {
    code: "invalid_message",
    message: "IPC message is not valid JSON",
};
const INVALID_UTF8: MessageError = MessageError {
    code: "invalid_message",
    message: "IPC message must be UTF-8",
};
const DUPLICATE_KEY: MessageError = MessageError {
    code: "invalid_message",
    message: "IPC message contains a duplicate key",
};
const TOO_LARGE: MessageError = MessageError {
    code: "message_too_large",
    message: "IPC message exceeds the size limit",
};
const TOO_DEEP: MessageError = MessageError {
    code: "invalid_request",
    message: "IPC payload is too deeply nested",
};
const NOT_OBJECT: MessageError = MessageError {
    code: "invalid_request",
    message: "message must be an object",
};

struct UniqueValue(Value);

impl<'de> Deserialize<'de> for UniqueValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ValueVisitor;

        impl<'de> Visitor<'de> for ValueVisitor {
            type Value = UniqueValue;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a JSON value without repeated object keys")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Bool(value)))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Number(value.into())))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Number(value.into())))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                serde_json::Number::from_f64(value)
                    .map(Value::Number)
                    .map(UniqueValue)
                    .ok_or_else(|| E::custom(INVALID_JSON.message))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::String(value.to_owned())))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::String(value)))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Null))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Null))
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: Deserializer<'de>,
            {
                UniqueValue::deserialize(deserializer)
            }

            fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut values = Vec::new();
                while let Some(value) = sequence.next_element::<UniqueValue>()? {
                    values.push(value.0);
                }
                Ok(UniqueValue(Value::Array(values)))
            }

            fn visit_map<A>(self, mut object: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut values = Map::new();
                while let Some(key) = object.next_key::<String>()? {
                    if values.contains_key(&key) {
                        return Err(de::Error::custom("duplicate key"));
                    }
                    let value = object.next_value::<UniqueValue>()?;
                    values.insert(key, value.0);
                }
                Ok(UniqueValue(Value::Object(values)))
            }
        }

        deserializer
            .deserialize_any(ValueVisitor)
            .map(|value| value)
    }
}

fn too_deep(value: &Value, depth: usize) -> bool {
    if depth > 32 {
        return true;
    }
    match value {
        Value::Array(items) => items.iter().any(|item| too_deep(item, depth + 1)),
        Value::Object(items) => items.values().any(|item| too_deep(item, depth + 1)),
        _ => false,
    }
}

pub(crate) fn decode(raw: &[u8]) -> Result<Value, MessageError> {
    if raw.len() > 16 * 1024 * 1024 {
        return Err(TOO_LARGE);
    }
    let text = std::str::from_utf8(raw).map_err(|_| INVALID_UTF8)?;
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let value = UniqueValue::deserialize(&mut deserializer).map_err(|error| {
        if error.to_string().contains("duplicate key") {
            DUPLICATE_KEY
        } else {
            INVALID_JSON
        }
    })?;
    deserializer.end().map_err(|_| INVALID_JSON)?;
    if too_deep(&value.0, 0) {
        return Err(TOO_DEEP);
    }
    Ok(value.0)
}

pub(crate) fn decode_object(raw: &[u8]) -> Result<Value, MessageError> {
    let value = decode(raw)?;
    value.is_object().then_some(value).ok_or(NOT_OBJECT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoding_rejects_duplicates_non_objects_and_bad_utf8_like_the_original() {
        assert_eq!(
            decode_object(br#"{"a":1,"a":2}"#).unwrap_err().message,
            "IPC message contains a duplicate key"
        );
        assert_eq!(decode_object(b"[]").unwrap_err().code, "invalid_request");
        assert_eq!(
            decode_object(b"[]").unwrap_err().message,
            "message must be an object"
        );
        assert_eq!(
            decode_object(&[0xff]).unwrap_err().message,
            "IPC message must be UTF-8"
        );
        assert_eq!(
            decode_object(br#"{"a":1} trailing"#).unwrap_err().message,
            "IPC message is not valid JSON"
        );
    }
}
