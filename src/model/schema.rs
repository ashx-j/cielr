//! A tool's JSON schema as the Responses API takes it. The API refuses a request over 1 schema
//! it cannot read, and a found tool stays in every later request of its thread, so an MCP
//! server's schema never goes out as it came. This keeps the keywords the API documents, each
//! only with a value of its own kind, as Codex does for its MCP tools
//! (`codex-rs/tools/src/json_schema.rs`). The server still checks the arguments itself.

use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

const TYPES: [&str; 7] = [
    "string", "number", "boolean", "integer", "object", "array", "null",
];
const DEFINITIONS: [&str; 2] = ["$defs", "definitions"];
const UNIONS: [&str; 3] = ["anyOf", "oneOf", "allOf"];

/// `schema` as a function's `parameters`: an object schema with `properties`, and with no union
/// at its top. `None` when its top level is not an object.
pub fn parameters(schema: &RawValue) -> Option<Box<RawValue>> {
    let root: Value = serde_json::from_str(schema.get()).ok()?;
    let mut top = root.as_object()?.clone();
    if let Some(target) = target(&root, top.remove("$ref").as_ref()) {
        for (key, value) in target {
            top.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    let object = match top.get("type") {
        None => true,
        Some(Value::Array(types)) => types.iter().any(|kind| kind == "object"),
        Some(kind) => kind == "object",
    };
    if !object {
        return None;
    }
    top.insert("type".to_owned(), json!("object"));
    merge_unions(&mut top, &root);
    for key in ["enum", "const", "not"] {
        top.remove(key);
    }
    let mut top = clean_object(&top, &root);
    for table in DEFINITIONS {
        if let Some(Value::Object(definitions)) = root.get(table) {
            top.insert(table.to_owned(), clean_each(definitions, &root));
        }
    }
    serde_json::value::to_raw_value(&top).ok()
}

/// Moves the properties of the branches of a union at the top into the top's own, since the
/// API takes no union there. A property that differs between branches may be any of them.
fn merge_unions(top: &mut Map<String, Value>, root: &Value) {
    let mut found: Vec<(String, Vec<Value>)> = Vec::new();
    for key in UNIONS {
        let Some(Value::Array(branches)) = top.remove(key) else {
            continue;
        };
        for branch in &branches {
            let branch = target(root, branch.get("$ref")).or(branch.as_object());
            let Some(Value::Object(properties)) = branch.and_then(|b| b.get("properties")) else {
                continue;
            };
            for (name, schema) in properties {
                match found.iter_mut().find(|(known, _)| known == name) {
                    Some((_, schemas)) if schemas.contains(schema) => {}
                    Some((_, schemas)) => schemas.push(schema.clone()),
                    None => found.push((name.clone(), vec![schema.clone()])),
                }
            }
        }
    }
    if found.is_empty() {
        return;
    }
    let mut properties = match top.remove("properties") {
        Some(Value::Object(properties)) => properties,
        _ => Map::new(),
    };
    for (name, mut schemas) in found {
        properties
            .entry(name)
            .or_insert_with(|| match &mut schemas[..] {
                [only] => only.take(),
                _ => json!({ "anyOf": schemas }),
            });
    }
    top.insert("properties".to_owned(), Value::Object(properties));
}

/// The schema a local `$ref` names.
fn target<'r>(root: &'r Value, reference: Option<&Value>) -> Option<&'r Map<String, Value>> {
    let pointer = reference?.as_str()?.strip_prefix('#')?;
    let table = pointer.strip_prefix('/')?.split('/').next()?;
    let target = DEFINITIONS.contains(&table).then(|| root.pointer(pointer));
    target.flatten()?.as_object()
}

fn clean(schema: &Value, root: &Value) -> Value {
    match schema {
        Value::Object(map) => Value::Object(clean_object(map, root)),
        // `true`, or no schema at all: anything goes.
        _ => json!({}),
    }
}

fn clean_each(schemas: &Map<String, Value>, root: &Value) -> Value {
    let cleaned = (schemas.iter()).map(|(name, schema)| (name.clone(), clean(schema, root)));
    Value::Object(cleaned.collect())
}

fn clean_object(map: &Map<String, Value>, root: &Value) -> Map<String, Value> {
    let all = |schemas: &[Value]| -> Value { schemas.iter().map(|s| clean(s, root)).collect() };
    let mut out = Map::new();
    for (key, value) in map {
        let value = match (key.as_str(), value) {
            ("description", Value::String(_))
            | ("additionalProperties", Value::Bool(_))
            | (
                "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" | "multipleOf",
                Value::Number(_),
            ) => value.clone(),
            ("minItems" | "maxItems" | "minLength" | "maxLength", count) if count.is_u64() => {
                value.clone()
            }
            ("enum", Value::Array(values)) if !values.is_empty() => value.clone(),
            ("const", value) => {
                out.insert("enum".to_owned(), json!([value]));
                continue;
            }
            ("$ref", reference) if reference == "#" || target(root, Some(reference)).is_some() => {
                value.clone()
            }
            ("type", kind) => match known_types(kind) {
                Some(kind) => kind,
                None => continue,
            },
            ("required", Value::Array(names)) => {
                let mut names: Vec<&str> = names.iter().filter_map(Value::as_str).collect();
                names.sort_unstable();
                names.dedup();
                json!(names)
            }
            ("properties", Value::Object(properties)) => clean_each(properties, root),
            ("additionalProperties", schema) => clean(schema, root),
            // A list here gives each place its own schema, which the API does not take.
            ("items", Value::Array(places)) if !places.is_empty() => json!({"anyOf": all(places)}),
            ("items", schema) => clean(schema, root),
            ("anyOf" | "oneOf" | "allOf", Value::Array(branches)) if !branches.is_empty() => {
                all(branches)
            }
            _ => continue,
        };
        out.insert(key.clone(), value);
    }
    let has = |keys: &[&str]| keys.iter().any(|key| out.contains_key(*key));
    if !has(&["type", "$ref", "anyOf", "oneOf", "allOf"]) {
        let kind = match () {
            () if has(&["properties", "required", "additionalProperties"]) => Some("object"),
            () if has(&["items"]) || map.contains_key("prefixItems") => Some("array"),
            () => None,
        };
        if let Some(kind) = kind {
            out.insert("type".to_owned(), json!(kind));
        }
    }
    for (kind, child) in [("object", "properties"), ("array", "items")] {
        let is_kind = match out.get("type") {
            Some(Value::Array(types)) => types.iter().any(|known| known == kind),
            Some(known) => known == kind,
            None => false,
        };
        if is_kind {
            out.entry(child).or_insert_with(|| json!({}));
        }
    }
    out
}

/// The JSON types `kind` names, without any the API does not know.
fn known_types(kind: &Value) -> Option<Value> {
    let known = |kind: &Value| kind.as_str().is_some_and(|kind| TYPES.contains(&kind));
    match kind {
        Value::Array(kinds) => {
            let kinds: Vec<&Value> = kinds.iter().filter(|kind| known(kind)).collect();
            (!kinds.is_empty()).then(|| json!(kinds))
        }
        kind => known(kind).then(|| kind.clone()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::value::to_raw_value;
    use serde_json::{Value, json};

    fn parameters(schema: Value) -> Option<Value> {
        let cleaned = super::parameters(&to_raw_value(&schema).unwrap())?;
        let again = super::parameters(&cleaned).expect("still an object schema");
        assert_eq!(cleaned.get(), again.get(), "a second pass changes nothing");
        Some(serde_json::from_str(cleaned.get()).unwrap())
    }

    #[test]
    fn every_schema_becomes_an_object_schema_the_api_takes_or_none() {
        let empty = json!({"type": "object", "properties": {}});
        let closed = json!({"type": "object", "properties": {}, "additionalProperties": false});
        let cases = [
            // `ciel_worktree_status` and `ciel_environment_links`.
            (
                json!({"type": "object", "additionalProperties": false}),
                closed,
            ),
            (json!({"type": "object", "properties": null}), empty.clone()),
            (json!({}), empty.clone()),
            (json!({"type": ["object", "null"], "enum": [{}]}), empty),
            // A tagged union.
            (
                json!({"type": "object", "properties": {"id": {"type": "string"}}, "oneOf": [
                    {"properties": {"id": {}, "do": {"const": "a"}, "x": {"type": "number"}}},
                    {"$ref": "#/$defs/B"}], "$defs": {"B": {"properties": {"do": {"const": "b"}}}}}),
                json!({"type": "object", "properties": {"id": {"type": "string"},
                    "do": {"anyOf": [{"enum": ["a"]}, {"enum": ["b"]}]}, "x": {"type": "number"}},
                    "$defs": {"B": {"type": "object", "properties": {"do": {"enum": ["b"]}}}}}),
            ),
            (
                json!({"$ref": "#/definitions/A", "definitions": {"A": {"type": "object",
                    "properties": {"next": {"$ref": "#/definitions/A"}}}}}),
                json!({"type": "object", "properties": {"next": {"$ref": "#/definitions/A"}},
                    "definitions": {"A": {"type": "object",
                        "properties": {"next": {"$ref": "#/definitions/A"}}}}}),
            ),
            // Shapes the API refuses inside a property.
            (
                json!({"type": "object", "required": ["a", "a", 1], "properties": {
                    "a": {"type": "array"}, "b": {"type": "array", "items": [{"type": "string"}]},
                    "c": true, "d": {"type": "any", "description": "D", "format": "uri"},
                    "e": {"type": "object"}, "f": {"$ref": "#/$defs/gone"},
                    "g": {"type": "string", "enum": [], "pattern": "(?=x)", "maxLength": 9},
                    "h": {"type": "number", "exclusiveMinimum": true, "minimum": 1}}}),
                json!({"type": "object", "required": ["a"], "properties": {
                    "a": {"type": "array", "items": {}},
                    "b": {"type": "array", "items": {"anyOf": [{"type": "string"}]}},
                    "c": {}, "d": {"description": "D"}, "e": {"type": "object", "properties": {}},
                    "f": {}, "g": {"type": "string", "maxLength": 9},
                    "h": {"type": "number", "minimum": 1}}}),
            ),
        ];
        for (schema, expected) in cases {
            assert_eq!(parameters(schema.clone()), Some(expected), "{schema}");
        }
        for schema in [json!({"type": "string"}), json!(true), json!({"type": []})] {
            assert_eq!(parameters(schema.clone()), None, "{schema}");
        }
    }
}
