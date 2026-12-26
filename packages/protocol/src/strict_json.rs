//! Decode keys with serde_json before comparing them. Each object owns its
//! keys, including objects in arrays and fields a downstream DTO may ignore.
//! Keep serde_json's recursion limit enabled on every wire entry point.

use serde::de::{DeserializeOwned, Error, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, map::Entry};

/// A JSON tree built without overwriting any object member.
pub struct StrictValue(Value);

impl StrictValue {
    pub fn into_inner(self) -> Value {
        self.0
    }
}

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        de.deserialize_any(StrictVisitor).map(Self)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JSON with unique object keys")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut input: A) -> Result<Value, A::Error> {
        let mut object = Map::new();
        while let Some(key) = input.next_key::<String>()? {
            let Entry::Vacant(slot) = object.entry(key) else {
                return Err(A::Error::custom("duplicate JSON key"));
            };
            slot.insert(input.next_value::<StrictValue>()?.0);
        }
        Ok(Value::Object(object))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut input: A) -> Result<Value, A::Error> {
        let mut array = Vec::new();
        while let Some(StrictValue(value)) = input.next_element()? {
            array.push(value);
        }
        Ok(Value::Array(array))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(v.into())
    }
}

/// For HTTP extractors and typed messages with open or dynamic fields.
/// Closed, fully typed DTOs already reject duplicate fields through Serde.
pub struct StrictJson<T>(pub T);

impl<'de, T: DeserializeOwned> Deserialize<'de> for StrictJson<T> {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let StrictValue(value) = StrictValue::deserialize(de)?;
        serde_json::from_value(value)
            .map(Self)
            .map_err(|_| D::Error::custom("invalid JSON payload"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_keys_are_scoped_to_decoded_names_in_one_object() {
        let text = r#"{"a":"a","A":"a","a\"b":"a\"b","é":1,"e\u0301":2,
            "nested":[{"a":true},{"a":null},["a","a","\\","\":{}"]],
            "numbers":[-1,1.5,1e2,18446744073709551615]}"#;
        assert_eq!(
            serde_json::from_str::<StrictValue>(text)
                .unwrap()
                .into_inner(),
            serde_json::from_str::<Value>(text).unwrap()
        );
        for raw in [
            r#"{"":1,"":1}"#,
            r#"{"a\"b":1,"a\u0022b":2}"#,
            r#"{"\/":null,"/":null}"#,
            r#"[{"references":[{"path":"a","path":"b"}]}]"#,
            r#"{"binding":{"connection_generation":0,"connection_generation":1}}"#,
            r#"{"type":"delegation_call","parent_session_id":"a","parent_session_id":"b"}"#,
            r#"{"target_handle":null,"target_\u0068andle":"x"}"#,
        ] {
            assert!(
                serde_json::from_slice::<StrictValue>(raw.as_bytes()).is_err(),
                "{raw}"
            );
        }
    }

    #[test]
    fn typed_handshake_rejects_duplicate_keys_even_in_unknown_fields() {
        let ready =
            r#"{"type":"daemon_ready","protocol":1,"environment_id":"env","extra":{"x":1}}"#;
        let parse = |text: &str| serde_json::from_str::<StrictJson<crate::DaemonReady>>(text);
        assert!(parse(ready).is_ok());
        let duplicate = ready.replace(r#""x":1"#, r#""x":1,"\u0078":2"#);
        assert!(parse(&duplicate).is_err());
    }

    #[test]
    fn duplicate_keys_at_depth_limit_and_invalid_json_fail_closed() {
        let nested = |n, inner: &str| format!("{}{inner}{}", "[".repeat(n), "]".repeat(n));
        // serde_json allows 127 open containers, including the innermost object.
        let valid = nested(126, r#"{"x":1}"#);
        assert!(serde_json::from_str::<StrictValue>(&valid).is_ok());
        for invalid in [
            nested(126, r#"{"x":1,"x":2}"#),
            nested(127, "{}"),
            nested(10_000, "0"),
            r#"{"\ud800":1}"#.to_owned(),
            "{} {}".to_owned(),
        ] {
            assert!(serde_json::from_str::<StrictValue>(&invalid).is_err());
        }
    }
}
