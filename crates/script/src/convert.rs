//! Conversion between [`serde_json::Value`] and [`tiger_evaluator::Value`].
//!
//! GridCraft's command registry uses JSON parameters and return values, while
//! Tiger scripts work with native Tiger values. Conversion enforces a nesting
//! depth limit so cyclic lists or dictionaries cannot exhaust the stack.

use serde_json::{Map, Number, Value as Json, json};
use tiger_evaluator::Value as TigerValue;

/// Maximum container nesting depth permitted when converting Tiger values to JSON.
pub const MAX_VALUE_DEPTH: usize = 64;

/// Converts a [`serde_json::Value`] into the corresponding Tiger [`TigerValue`].
pub fn json_to_tiger(value: &Json) -> TigerValue {
    match value {
        Json::Null => TigerValue::Null,
        Json::Bool(flag) => TigerValue::bool(*flag),
        Json::Number(number) => {
            if let Some(i) = number.as_i64() {
                TigerValue::int(i)
            } else if let Some(u) = number.as_u64() {
                TigerValue::float(u as f64)
            } else if let Some(f) = number.as_f64() {
                TigerValue::float(f)
            } else {
                TigerValue::Null
            }
        }
        Json::String(text) => TigerValue::string(text),
        Json::Array(items) => TigerValue::list(items.iter().map(json_to_tiger).collect()),
        Json::Object(entries) => TigerValue::string_dict(entries.iter().map(|(k, v)| (k.as_str(), json_to_tiger(v)))),
    }
}

/// Converts a Tiger [`TigerValue`] into a [`serde_json::Value`].
///
/// Rejects non-finite numbers, dictionaries with non-string keys, non-JSON
/// Tiger types (functions, classes, files, etc.), and containers nested deeper
/// than [`MAX_VALUE_DEPTH`] (including cyclic references).
pub fn tiger_to_json(value: &TigerValue) -> Result<Json, String> {
    tiger_to_json_inner(value, 0)
}

fn tiger_to_json_inner(value: &TigerValue, depth: usize) -> Result<Json, String> {
    if depth > MAX_VALUE_DEPTH {
        return Err(format!("value nesting exceeds maximum depth ({MAX_VALUE_DEPTH}) or contains a cycle"));
    }
    match value {
        TigerValue::Null => Ok(Json::Null),
        TigerValue::Bool(flag) => Ok(Json::Bool(*flag)),
        TigerValue::Number(number) => tiger_number_to_json(value, *number),
        TigerValue::String(text) => Ok(Json::String(text.to_string())),
        TigerValue::List(items) => {
            let borrowed = items.borrow();
            let mut out = Vec::with_capacity(borrowed.len());
            for item in borrowed.iter() {
                out.push(tiger_to_json_inner(item, depth + 1)?);
            }
            Ok(Json::Array(out))
        }
        TigerValue::Tuple(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items.iter() {
                out.push(tiger_to_json_inner(item, depth + 1)?);
            }
            Ok(Json::Array(out))
        }
        TigerValue::Dict(dict) => {
            let borrowed = dict.borrow();
            let mut map = Map::with_capacity(borrowed.entries.len());
            for (k, v) in &borrowed.entries {
                let Some(key) = k.as_str() else {
                    return Err(format!("JSON object keys must be strings, got {}", k.type_name()));
                };
                map.insert(key.to_string(), tiger_to_json_inner(v, depth + 1)?);
            }
            Ok(Json::Object(map))
        }
        other => Err(format!("cannot convert Tiger {} to JSON", other.type_name())),
    }
}

fn tiger_number_to_json(value: &TigerValue, number: f64) -> Result<Json, String> {
    if !number.is_finite() {
        return Err(format!("cannot convert non-finite number `{number}` to JSON"));
    }
    if let Some(int_val) = value.as_i64() {
        return Ok(Json::Number(Number::from(int_val)));
    }
    Number::from_f64(number).map(Json::Number).ok_or_else(|| format!("cannot convert number `{number}` to JSON"))
}

/// Converts a Tiger value to JSON when possible, falling back to a readable
/// structured or textual representation for non-JSON values (such as thrown
/// error objects or class instances) so return values and error payloads never
/// trigger unexpected secondary failures.
pub(crate) fn tiger_to_json_lossy(value: &TigerValue) -> Json {
    if let Ok(json_val) = tiger_to_json(value) {
        return json_val;
    }
    if let TigerValue::Error(err) = value {
        return json!({
            "kind": err.kind,
            "message": err.message,
            "origin": err.origin,
        });
    }
    let formatted = format!("{value:?}");
    let stripped = formatted.strip_prefix("Value(").and_then(|s| s.strip_suffix(')')).unwrap_or(&formatted);
    Json::String(stripped.to_string())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn round_trips_json_primitives_and_containers() {
        let original = json!({
            "null": null,
            "flag": true,
            "int": 42,
            "neg": -7,
            "float": 3.5,
            "text": "hello",
            "list": [1, "two", false, null, {"nested": [10, 20]}],
        });
        let tiger = json_to_tiger(&original);
        let back = tiger_to_json(&tiger).expect("round-trip to JSON");
        assert_eq!(back, original);
    }

    #[test]
    fn whole_floats_convert_to_integer_json_numbers() {
        let v = tiger_to_json(&TigerValue::float(12.0)).expect("whole float");
        assert_eq!(v.as_i64(), Some(12));
        assert_eq!(v.as_f64(), Some(12.0));
        let neg_zero = tiger_to_json(&TigerValue::float(-0.0)).expect("neg zero");
        assert_eq!(neg_zero.as_i64(), Some(0));
    }

    #[test]
    fn rejects_non_finite_numbers_and_non_string_dict_keys() {
        assert!(tiger_to_json(&TigerValue::float(f64::NAN)).is_err());
        assert!(tiger_to_json(&TigerValue::float(f64::INFINITY)).is_err());
        let bad_dict = TigerValue::dict([(TigerValue::int(1), TigerValue::string("a"))]).expect("dict");
        let err = tiger_to_json(&bad_dict).expect_err("non-string key");
        assert!(err.contains("strings"), "{err}");
    }

    #[test]
    fn rejects_cyclic_lists_without_stack_overflow() {
        let list = TigerValue::list(Vec::new());
        if let Some(backing) = list.as_list_ref() {
            backing.borrow_mut().push(list.clone());
        }
        let err = tiger_to_json(&list).expect_err("cycle rejected");
        assert!(err.contains("cycle") || err.contains("depth"), "{err}");
    }
}
