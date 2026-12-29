//! A tool's JSON schema as the Responses API takes it. The API refuses a request over 1 schema
//! it cannot read, and a found tool stays in every later request of its thread, so an MCP
//! server's schema never goes out as it came. This keeps the keywords the API documents, each
//! only with a value of its own kind, as Codex does for its MCP tools
//! (`codex-rs/tools/src/json_schema.rs`), and puts what a dropped one said in the description.
//! The server still checks the arguments itself.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::{iter, ptr};

use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

use crate::limits::{SCHEMA_HINT_MAX_BYTES, SCHEMA_MAX_BYTES, SCHEMA_MAX_STEPS};

const TYPES: [&str; 7] = [
    "string", "number", "boolean", "integer", "object", "array", "null",
];
const DEFINITIONS: [&str; 2] = ["$defs", "definitions"];
const UNIONS: [&str; 3] = ["anyOf", "oneOf", "allOf"];

/// `schema` as a function's `parameters`: an object schema with `properties`, and with no union
/// at its top. `None` when its top level is not an object, or it is past a limit. A second
/// rewrite changes nothing.
pub fn parameters(schema: &RawValue) -> Option<Box<RawValue>> {
    let top = serde_json::value::to_raw_value(&rewrite(schema)?).ok()?;
    (top.get().len() <= SCHEMA_MAX_BYTES).then_some(top)
}

pub fn has_no_required_fields(schema: &RawValue) -> bool {
    rewrite(schema).is_some_and(|top| !top.contains_key("required"))
}

fn rewrite(schema: &RawValue) -> Option<Map<String, Value>> {
    if schema.get().len() > SCHEMA_MAX_BYTES {
        return None;
    }
    let root: Value = serde_json::from_str(schema.get()).ok()?;
    let mut rewrite = Rewrite {
        root: &root,
        moved: Vec::new(),
        steps: Cell::new(0),
    };
    let chain = rewrite.chain(root.as_object()?);
    if !chain.iter().all(|schema| takes_objects(schema)) {
        return None;
    }
    let fields = rewrite.fields(&chain, &mut Vec::new())?;
    let mut top = Map::new();
    for (key, value) in chain.into_iter().flatten() {
        top.entry(key.clone()).or_insert_with(|| value.clone());
    }
    for key in ["$ref", "enum", "const", "not", "properties"]
        .iter()
        .chain(&UNIONS)
    {
        top.remove(*key);
    }
    top.insert("type".to_owned(), json!("object"));
    top.insert("required".to_owned(), json!(fields.required));
    let mut top = rewrite.clean_object(&top);
    // The branches that contributed these alternatives have already been counted.
    let properties = (fields.properties.into_iter()).map(|(name, schemas)| {
        let schema = match &schemas[..] {
            [only] => rewrite.clean(only),
            _ => {
                let alternatives: Value =
                    schemas.iter().map(|schema| rewrite.clean(schema)).collect();
                json!({ "anyOf": alternatives })
            }
        };
        (name, schema)
    });
    top.insert("properties".to_owned(), Value::Object(properties.collect()));
    if fields.required.is_empty() {
        top.remove("required");
    }
    top.extend(rewrite.definitions());
    (rewrite.steps.get() <= SCHEMA_MAX_STEPS).then_some(top)
}

/// What an object schema says about its properties, with its unions and `$ref`s followed.
#[derive(Default)]
struct Fields {
    /// By name, each with the schemas it may have.
    properties: Vec<(String, Vec<Value>)>,
    required: BTreeSet<String>,
}

impl Fields {
    fn add_properties(&mut self, properties: Vec<(String, Vec<Value>)>) {
        for (name, schemas) in properties {
            let Some((_, known)) = self.properties.iter_mut().find(|(n, _)| *n == name) else {
                self.properties.push((name, schemas));
                continue;
            };
            for schema in schemas {
                if !known.contains(&schema) {
                    known.push(schema);
                }
            }
        }
    }
}

struct Rewrite<'r> {
    /// The whole schema, which every `$ref` points into.
    root: &'r Value,
    /// The schemas that get a name in `$defs`, since the API documents a `$ref` to a definition
    /// only: those a `$ref` finds elsewhere, or by a name with other characters.
    moved: Vec<(String, &'r Map<String, Value>)>,
    /// The `$ref`s and branches followed so far.
    steps: Cell<usize>,
}

impl<'r> Rewrite<'r> {
    /// Counts 1 step. `None` past the limit, where the rewrite only has to end.
    fn step(&self) -> Option<()> {
        self.steps.set(self.steps.get() + 1);
        (self.steps.get() <= SCHEMA_MAX_STEPS).then_some(())
    }

    /// The schema a local `$ref` names.
    fn target(&self, reference: Option<&Value>) -> Option<&'r Map<String, Value>> {
        let reference = reference?.as_str()?;
        self.step()?;
        let pointer = percent_decoded(reference.strip_prefix('#')?)?;
        self.root.pointer(&pointer)?.as_object()
    }

    /// `schema`, the schema its `$ref` names, the one that one's names, and so on.
    fn chain(&self, schema: &'r Map<String, Value>) -> Vec<&'r Map<String, Value>> {
        let mut chain = vec![schema];
        while let Some(next) = self.target(chain[chain.len() - 1].get("$ref"))
            && !chain.iter().any(|known| ptr::eq(*known, next))
        {
            chain.push(next);
        }
        chain
    }

    /// The fields of the first schema in `chain`. Its own definition of a property counts over those of its
    /// branches, which are alternatives, since the API takes no union at the top. `within` holds
    /// the schemas this one is part of, so a schema that contains itself ends.
    fn fields(
        &self,
        chain: &[&'r Map<String, Value>],
        within: &mut Vec<&'r Map<String, Value>>,
    ) -> Option<Fields> {
        if self.steps.get() > SCHEMA_MAX_STEPS {
            return None;
        }
        let (&schema, rest) = chain.split_first()?;
        let mut fields = Fields::default();
        if within.iter().any(|outer| ptr::eq(*outer, schema)) {
            return Some(fields);
        }
        within.push(schema);
        if let Some(Value::Object(properties)) = schema.get("properties") {
            let own = properties.iter();
            fields.properties = own.map(|(n, s)| (n.clone(), vec![s.clone()])).collect();
        }
        if let Some(Value::Array(names)) = schema.get("required") {
            let names = names.iter().filter_map(Value::as_str);
            fields.required = names.map(str::to_owned).collect();
        }

        let mut inner = Fields::default();
        if !rest.is_empty() {
            let target = self.fields(rest, within)?;
            inner.add_properties(target.properties);
            fields.required.extend(target.required);
        }
        for key in UNIONS {
            let Some(Value::Array(branches)) = schema.get(key) else {
                continue;
            };
            let mut required: Option<BTreeSet<String>> = None;
            for branch in branches {
                self.step()?;
                let branch = match branch {
                    Value::Object(branch) => {
                        let chain = self.chain(branch);
                        if !chain.iter().all(|part| takes_objects(part)) {
                            continue;
                        }
                        self.fields(&chain, within)?
                    }
                    Value::Bool(false) => continue,
                    _ => Fields::default(),
                };
                inner.add_properties(branch.properties);
                match &mut required {
                    None => required = Some(branch.required),
                    Some(others) if key == "allOf" => others.extend(branch.required),
                    Some(others) => others.retain(|name| branch.required.contains(name)),
                }
            }
            fields.required.extend(required.unwrap_or_default());
        }
        (inner.properties).retain(|(name, _)| !fields.properties.iter().any(|(n, _)| n == name));
        fields.properties.append(&mut inner.properties);
        within.pop();
        Some(fields)
    }

    /// The tables of definitions: the root's own, and the schemas that moved.
    fn definitions(&mut self) -> Map<String, Value> {
        let mut tables = Map::new();
        for table in DEFINITIONS {
            if let Some(Value::Object(own)) = self.root.get(table) {
                let named = own.iter().filter(|(name, _)| is_plain(name));
                let cleaned = named.map(|(name, schema)| (name.clone(), self.clean(schema)));
                tables.insert(table.to_owned(), Value::Object(cleaned.collect()));
            }
        }
        // Cleaning one can move more.
        let mut next = 0;
        while let Some((name, schema)) = self.moved.get(next).cloned() {
            let cleaned = Value::Object(self.clean_object(schema));
            tables.entry(DEFINITIONS[0]).or_insert_with(|| json!({}))[name] = cleaned;
            next += 1;
        }
        tables
    }

    /// `reference` as the rewritten schema has it, or `None` when it names nothing, or only leads
    /// from one `$ref` to the next in a circle.
    fn reference(&mut self, reference: &Value) -> Option<Value> {
        if reference == "#" {
            self.step()?;
            return Some(reference.clone());
        }
        let target = self.target(Some(reference))?;
        if let Some(end) = self.chain(target).last()
            && self.target(end.get("$ref")).is_some()
        {
            return None;
        }
        let pointer = percent_decoded(reference.as_str()?)?;
        let parts: Vec<&str> = pointer.split('/').collect();
        if let ["#", table, name] = parts[..]
            && DEFINITIONS.contains(&table)
            && self.root.get(table).is_some_and(Value::is_object)
            && is_plain(name)
        {
            return Some(json!(pointer));
        }
        let moved = self.moved.iter().find(|(_, known)| ptr::eq(*known, target));
        let name = match moved {
            Some((name, _)) => name.clone(),
            None => {
                let name = self.free_name(parts[parts.len() - 1]);
                self.moved.push((name.clone(), target));
                name
            }
        };
        Some(json!(format!("#/{}/{name}", DEFINITIONS[0])))
    }

    /// A name for a schema that moves to `$defs`, like `wanted`.
    fn free_name(&self, wanted: &str) -> String {
        let plain = |c: char| if is_plain_char(c) { c } else { '_' };
        let base: String = wanted.chars().map(plain).collect();
        let taken = |name: &str| {
            let own = self.root.get(DEFINITIONS[0]);
            own.is_some_and(|own| own.get(name).is_some())
                || self.moved.iter().any(|(moved, _)| moved == name)
        };
        let numbered = (2..).map(|number| format!("{base}_{number}"));
        let mut names = iter::once(base.clone()).chain(numbered);
        names
            .find(|name| !name.is_empty() && !taken(name))
            .expect("some number is free")
    }

    fn clean(&mut self, schema: &Value) -> Value {
        match schema {
            Value::Object(map) => Value::Object(self.clean_object(map)),
            // `true`, or no schema at all: anything goes.
            _ => json!({}),
        }
    }

    fn clean_object(&mut self, map: &Map<String, Value>) -> Map<String, Value> {
        let mut out = Map::new();
        let mut hints = Vec::new();
        let tuple = places(map);
        for (key, value) in map {
            if self.steps.get() > SCHEMA_MAX_STEPS {
                return out;
            }
            let value = match (key.as_str(), value) {
                ("description", Value::String(_))
                | (
                    "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum",
                    Value::Number(_),
                ) => value.clone(),
                ("multipleOf", Value::Number(step)) if step.as_f64() > Some(0.0) => value.clone(),
                ("minItems" | "maxItems" | "minLength" | "maxLength", count) if count.is_u64() => {
                    value.clone()
                }
                ("enum", Value::Array(values)) if !values.is_empty() => value.clone(),
                ("const", value) => {
                    out.insert("enum".to_owned(), json!([value]));
                    continue;
                }
                ("$ref", reference) => match self.reference(reference) {
                    Some(reference) => reference,
                    None => continue,
                },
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
                ("properties", Value::Object(properties)) => {
                    let each = properties.iter();
                    each.map(|(name, schema)| (name.clone(), self.clean(schema)))
                        .collect()
                }
                // The names `patternProperties` allows would count as additional without it.
                ("additionalProperties", _) if has_patterns(map) => continue,
                ("additionalProperties", Value::Bool(_)) => value.clone(),
                ("items", _) if tuple.is_some() => continue,
                ("additionalProperties" | "items", schema) => self.clean(schema),
                ("anyOf" | "oneOf" | "allOf", Value::Array(branches)) if !branches.is_empty() => {
                    let mut cleaned = Vec::new();
                    for branch in branches {
                        if self.step().is_none() {
                            return out;
                        }
                        if !matches!(branch, Value::Bool(false)) {
                            cleaned.push(self.clean(branch));
                        }
                    }
                    if cleaned.is_empty() {
                        continue;
                    }
                    Value::Array(cleaned)
                }
                ("pattern" | "format", Value::String(text)) => {
                    hints.push(format!("{key}: {text}"));
                    continue;
                }
                ("default", value) => {
                    hints.push(format!("default: {value}"));
                    continue;
                }
                ("patternProperties", patterns) if has_patterns(map) => {
                    hints.push(format!("properties by name pattern: {patterns}"));
                    continue;
                }
                _ => continue,
            };
            out.insert(key.clone(), value);
        }
        // A dropped constraint can make two exclusive choices match the same value.
        if let Some(choices) = out.remove("oneOf") {
            if out.contains_key("anyOf") {
                let all = out.entry("allOf").or_insert_with(|| json!([]));
                all.as_array_mut()
                    .expect("only arrays survive")
                    .push(json!({"anyOf": choices}));
            } else {
                out.insert("anyOf".to_owned(), choices);
            }
        }
        if let Some((places, rest)) = tuple {
            // The API takes 1 schema for every place.
            let items = match rest {
                None | Some(Value::Bool(true)) => json!({}),
                _ => {
                    let all = places.iter().chain(rest.filter(|rest| rest.is_object()));
                    let all: Value = all.map(|place| self.clean(place)).collect();
                    json!({ "anyOf": all })
                }
            };
            out.insert("items".to_owned(), items);
            let kinds: Vec<String> = places.iter().map(kind_words).collect();
            hints.push(format!("items in order: {}", kinds.join(", ")));
        }
        hints.retain(|hint| hint.len() <= SCHEMA_HINT_MAX_BYTES);
        if !hints.is_empty() {
            let hints = hints.join("; ");
            let description = match out.get("description").and_then(Value::as_str) {
                Some(own) if !own.is_empty() => format!("{own} ({hints})"),
                _ => hints,
            };
            out.insert("description".to_owned(), json!(description));
        }
        add_kind(&mut out, map);
        out
    }
}

/// Gives `out`, cleaned from `map`, the type its other keywords show, and the child schema the
/// API wants with that type.
fn add_kind(out: &mut Map<String, Value>, map: &Map<String, Value>) {
    let has = |keys: &[&str]| keys.iter().any(|key| out.contains_key(*key));
    if !has(&["type", "$ref", "anyOf", "oneOf", "allOf"]) {
        let kind = match () {
            () if has(&["properties", "required", "additionalProperties"]) || has_patterns(map) => {
                Some("object")
            }
            () if has(&["items"]) => Some("array"),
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
}

/// Whether an object can match `schema`, by its `type` alone.
fn takes_objects(schema: &Map<String, Value>) -> bool {
    match schema.get("type") {
        None => true,
        Some(Value::Array(types)) => types.iter().any(|kind| kind == "object"),
        Some(kind) => kind == "object",
    }
}

fn has_patterns(map: &Map<String, Value>) -> bool {
    let patterns = map.get("patternProperties").and_then(Value::as_object);
    patterns.is_some_and(|patterns| !patterns.is_empty())
}

/// The schemas an array gives its first places, and the one for the places after them.
fn places(map: &Map<String, Value>) -> Option<(&[Value], Option<&Value>)> {
    let (places, rest) = match (map.get("prefixItems"), map.get("items")) {
        (Some(Value::Array(places)), rest) => (places, rest),
        (_, Some(Value::Array(places))) => (places, map.get("additionalItems")),
        _ => return None,
    };
    (!places.is_empty()).then_some((places, rest))
}

/// The types of a schema in words, such as `string or null`.
fn kind_words(schema: &Value) -> String {
    match schema.get("type") {
        Some(Value::String(kind)) => kind.clone(),
        Some(Value::Array(kinds)) => {
            let kinds: Vec<&str> = kinds.iter().filter_map(Value::as_str).collect();
            kinds.join(" or ")
        }
        _ => "any".to_owned(),
    }
}

fn is_plain(name: &str) -> bool {
    !name.is_empty() && name.chars().all(is_plain_char)
}

fn is_plain_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')
}

fn percent_decoded(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.bytes();
    while let Some(byte) = rest.next() {
        if byte != b'%' {
            bytes.push(byte);
            continue;
        }
        let mut digit = || char::from(rest.next()?).to_digit(16);
        bytes.push((digit()? * 16 + digit()?) as u8);
    }
    String::from_utf8(bytes).ok()
}

/// The JSON types `kind` names, without any the API does not know.
fn known_types(kind: &Value) -> Option<Value> {
    let known = |kind: &Value| kind.as_str().is_some_and(|kind| TYPES.contains(&kind));
    match kind {
        Value::Array(kinds) => {
            let mut kinds: Vec<&str> = (kinds.iter().filter(|kind| known(kind)))
                .filter_map(Value::as_str)
                .collect();
            let mut seen = BTreeSet::new();
            kinds.retain(|kind| seen.insert(*kind));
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
                    "b": {"type": "array", "items": {},
                        "description": "items in order: string"},
                    "c": {}, "d": {"description": "D (format: uri)"}, "e": {"type": "object", "properties": {}},
                    "f": {}, "g": {"type": "string", "maxLength": 9, "description": "pattern: (?=x)"},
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

    #[test]
    fn a_dropped_keyword_leaves_a_hint_and_never_closes_the_object_to_what_it_allowed() {
        let long = "x".repeat(super::SCHEMA_HINT_MAX_BYTES);
        let schema = json!({"type": "object", "properties": {
            "env": {"patternProperties": {"^A": {}}, "additionalProperties": false},
            "at": {"description": "When.", "format": "date", "default": null, "pattern": long},
            "pair": {"prefixItems": [{"type": "string"}, {"const": 1}], "items": false},
            "row": {"items": [{"type": ["number", "null"]}], "additionalItems": {"type": "boolean"}}}});
        assert_eq!(
            parameters(schema).unwrap()["properties"],
            json!({
                "env": {"type": "object", "properties": {},
                    "description": r#"properties by name pattern: {"^A":{}}"#},
                "at": {"description": "When. (default: null; format: date)"},
                "pair": {"type": "array", "items": {"anyOf": [{"type": "string"}, {"enum": [1]}]},
                    "description": "items in order: string, any"},
                "row": {"items": {"anyOf": [{"type": ["number", "null"]}, {"type": "boolean"}]},
                    "type": "array", "description": "items in order: number or null"}})
        );
    }

    #[test]
    fn a_reference_outside_the_definitions_or_with_an_encoded_name_becomes_a_plain_one() {
        let schema = json!({"type": "object", "properties": {
                "a": {"type": "object", "properties": {"up": {"$ref": "#/properties/a"}}},
                "b": {"$ref": "#/properties/a"},
                "c": {"$ref": "#/$defs/List%3CT%3E"},
                "d": {"$ref": "#/$defs/P/allOf/0"}},
            "$defs": {"List<T>": {"type": "array", "items": {"$ref": "#/$defs/a"}},
                "a": {"type": "string"}, "P": {"allOf": [{"type": "number"}]}}});
        let a = json!({"type": "object", "properties": {"up": {"$ref": "#/$defs/a_2"}}});
        assert_eq!(
            parameters(schema),
            Some(json!({"type": "object", "properties": {
                    "a": a, "b": {"$ref": "#/$defs/a_2"},
                    "c": {"$ref": "#/$defs/List_T_"}, "d": {"$ref": "#/$defs/0"}},
                "$defs": {"a": {"type": "string"}, "P": {"allOf": [{"type": "number"}]}, "a_2": a,
                    "List_T_": {"type": "array", "items": {"$ref": "#/$defs/a"}},
                    "0": {"type": "number"}}}))
        );
    }

    #[test]
    fn a_union_at_the_top_keeps_what_every_choice_requires() {
        let schema = json!({"$ref": "#/$defs/Alias", "required": ["top"], "$defs": {
            "Alias": {"$ref": "#/$defs/Call"},
            "Call": {
                "allOf": [
                    {"$ref": "#/$defs/Base"},
                    {"properties": {"x": {"type": "number"}}, "required": ["x"]}],
                "oneOf": [
                    {"allOf": [{"$ref": "#/$defs/Base"}, {"required": ["do", "y"]}],
                        "properties": {"do": {"const": "a"}, "y": {}}},
                    {"anyOf": [{"required": ["do"]}, {"required": ["do", "z"]}],
                        "properties": {"do": {"const": "b"}, "z": {}}},
                    {"type": "null"}]},
            "Base": {"properties": {"id": {"type": "string"}, "self": {"$ref": "#/$defs/Call"}},
                "required": ["id"], "allOf": [{"$ref": "#/$defs/Call"}]}}});
        let rewritten = parameters(schema).unwrap();
        assert_eq!(rewritten["required"], json!(["do", "id", "top", "x"]));
        assert_eq!(
            rewritten["properties"],
            json!({"id": {"type": "string"}, "self": {"$ref": "#/$defs/Call"},
                "x": {"type": "number"}, "y": {}, "z": {},
                "do": {"anyOf": [{"enum": ["a"]}, {"enum": ["b"]}]}})
        );
    }

    #[test]
    fn rewritten_choices_still_accept_the_strings_the_server_allows() {
        let schema = json!({"properties": {
            "word": {"oneOf": [{"type":"string","pattern":"^a"}, {"type":"string","pattern":"^b"}]},
            "text": {"oneOf": [false, {"type":"string"}]},
            "both": {"anyOf": [{"minLength":1}], "oneOf": [false, {"type":"string"}]}
        }});
        let properties = &parameters(schema).unwrap()["properties"];
        assert_eq!(
            properties["word"],
            json!({"anyOf": [
                {"type":"string","description":"pattern: ^a"},
                {"type":"string","description":"pattern: ^b"}
            ]})
        );
        assert_eq!(properties["text"], json!({"anyOf": [{"type":"string"}]}));
        assert_eq!(
            properties["both"],
            json!({
                "anyOf": [{"minLength":1}], "allOf": [{"anyOf":[{"type":"string"}]}]
            })
        );
    }

    #[test]
    fn both_tuple_dialects_keep_the_rest_open_unless_restricted() {
        for (prefix, rest) in [("prefixItems", "items"), ("items", "additionalItems")] {
            for (tail, expected) in [
                (None, json!({})),
                (Some(json!(true)), json!({})),
                (Some(json!(false)), json!({"anyOf":[{"type":"string"}]})),
                (
                    Some(json!({"type":"number"})),
                    json!({"anyOf":[{"type":"string"},{"type":"number"}]}),
                ),
            ] {
                let mut tuple = json!({(prefix): [{"type":"string"}], "minItems": 2});
                if let Some(tail) = tail {
                    tuple[rest] = tail;
                }
                let schema = parameters(json!({"properties":{"row":tuple}})).unwrap();
                let row = &schema["properties"]["row"];
                assert_eq!(row["items"], expected);
                assert_eq!(row["description"], "items in order: string");
                assert_eq!(row["minItems"], 2);
            }
        }
    }

    #[test]
    fn the_branch_limit_counts_original_choices_at_every_depth() {
        let limit = super::SCHEMA_MAX_STEPS;
        for count in [limit, limit + 1] {
            let branches: Vec<_> = (0..count)
                .map(|i| json!({"properties":{"x":{"const":i}}}))
                .collect();
            let union = json!({"anyOf": branches});
            for schema in [union.clone(), json!({"properties":{"value":union}})] {
                assert_eq!(parameters(schema).is_some(), count == limit);
            }
            let mixed = json!({"anyOf":[{"$ref":"#/$defs/row"}], "$defs":{"row":{}},
                "properties":{"value":{"anyOf":vec![json!({});count - 2]}}});
            assert_eq!(parameters(mixed).is_some(), count == limit);
        }
    }

    #[test]
    fn a_schema_past_a_limit_is_left_out() {
        // Each definition leads to the next one twice, so 2^25 paths lead to the last.
        let definitions = (0..25).map(|at| {
            let next = json!({"$ref": format!("#/$defs/A{}", at + 1)});
            (format!("A{at}"), json!({"allOf": [next, next]}))
        });
        let definitions: Value = definitions.collect::<serde_json::Map<_, _>>().into();
        let paths = json!({"$ref": "#/$defs/A0", "$defs": definitions});
        let long = json!({"description": "x".repeat(super::SCHEMA_MAX_BYTES)});
        // A `$ref` into each level copies all levels below it.
        let mut nested = json!({"description": "x".repeat(10_000)});
        for _ in 0..50 {
            nested = json!({"properties": {"in": nested}});
        }
        let mut nested = json!({"properties": {"in": nested}});
        for level in 1..50 {
            let pointer = format!("#{}", "/properties/in".repeat(level));
            nested["properties"][format!("r{level}")] = json!({"$ref": pointer});
        }
        for schema in [paths, long, nested] {
            assert_eq!(parameters(schema), None);
        }
    }

    #[test]
    fn what_json_schema_does_not_allow_is_dropped() {
        let schema = json!({"properties": {
                "self": {"$ref": "#/properties/self"}, "loop": {"$ref": "#/$defs/A"},
                "twice": {"type": ["null", "string", "null"]}, "step": {"multipleOf": 0}},
            "$defs": {"A": {"$ref": "#/$defs/B"}, "B": {"$ref": "#/$defs/A"}}});
        let rewritten = parameters(schema).unwrap();
        assert_eq!(
            rewritten["properties"],
            json!({"self": {}, "loop": {}, "twice": {"type": ["null", "string"]}, "step": {}})
        );
        assert_eq!(rewritten["$defs"], json!({"A": {}, "B": {}}));

        let list = json!({"properties": {"a": {"$ref": "#/$defs/0"}}, "$defs": [{"type": "null"}]});
        assert_eq!(
            parameters(list).unwrap()["$defs"],
            json!({"0": {"type": "null"}})
        );
    }
}
