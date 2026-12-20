//! OpenAI-specific JSON Schema sanitization.
//!
//! The OpenAI Responses API accepts a limited subset of JSON Schema for tool
//! parameters. This module provides the `JsonSchema` enum that models those
//! constraints and a `sanitize_json_schema` function that coerces arbitrary
//! JSON Schema values into the supported subset.
//!
//! This code lives in the API driver — not the kernel — because it is
//! provider-specific. Other providers (Anthropic, etc.) may accept richer
//! schemas and should not be penalized by OpenAI's limitations.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use serde_json::json;
use serde_json::{self};

/// Generic JSON-Schema subset accepted by the OpenAI Responses API.
///
/// Does NOT support `$ref`, `$defs`, `anyOf`, `oneOf`, or union types.
/// Use [`sanitize_json_schema`] to coerce richer schemas into this subset
/// before deserialization.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum JsonSchema {
    Boolean {
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    String {
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(rename = "enum", default, skip_serializing_if = "Vec::is_empty")]
        values: Vec<String>,
    },
    /// Preserve integer constraints: tool handlers may reject floating-point JSON.
    Integer {
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    Number {
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    Array {
        items: Box<JsonSchema>,

        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    Object {
        properties: BTreeMap<String, JsonSchema>,
        #[serde(skip_serializing_if = "Option::is_none")]
        required: Option<Vec<String>>,
        #[serde(
            rename = "additionalProperties",
            skip_serializing_if = "Option::is_none"
        )]
        additional_properties: Option<AdditionalProperties>,
    },
}

impl JsonSchema {
    pub fn string(description: Option<String>) -> Self {
        Self::String {
            description,
            values: Vec::new(),
        }
    }
}

impl From<&JsonSchema> for JsonValue {
    #[allow(clippy::expect_used)]
    fn from(schema: &JsonSchema) -> Self {
        // JsonSchema contains only JSON primitives, string-keyed maps, and
        // recursive JsonSchema values, so its derived Serialize impl cannot
        // produce a serde_json data-model error.
        serde_json::to_value(schema).expect("JsonSchema is always representable as JSON")
    }
}

/// Whether additional properties are allowed, and if so, any required schema
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum AdditionalProperties {
    Boolean(bool),
    Schema(Box<JsonSchema>),
}

impl From<bool> for AdditionalProperties {
    fn from(b: bool) -> Self {
        Self::Boolean(b)
    }
}

impl From<JsonSchema> for AdditionalProperties {
    fn from(s: JsonSchema) -> Self {
        Self::Schema(Box::new(s))
    }
}

/// Parse a raw JSON Schema value into the OpenAI-compatible [`JsonSchema`]
/// enum, sanitizing it first.
pub fn parse_tool_input_schema(input_schema: &JsonValue) -> Result<JsonSchema, serde_json::Error> {
    let mut input_schema = input_schema.clone();
    sanitize_json_schema(&mut input_schema);
    serde_json::from_value::<JsonSchema>(input_schema)
}

/// An OpenAI Responses API function tool definition.
///
/// When serialized, produces the `{"type": "function", "name": ..., "parameters": ...}`
/// shape expected by the Responses API.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ResponsesApiTool {
    pub name: String,
    pub description: String,
    pub strict: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defer_loading: Option<bool>,
    pub parameters: JsonSchema,
    #[serde(skip)]
    pub output_schema: Option<JsonValue>,
}

/// Converts raw MCP tool fields into an OpenAI [`ResponsesApiTool`].
///
/// Takes the provider-neutral fields (description, input_schema, output_schema)
/// and produces the OpenAI-specific tool definition with sanitized schemas.
/// The kernel calls this with fields destructured from `McpToolInfo` so that
/// `chaos-parrot` never depends on MCP types.
pub fn mcp_tool_to_responses_api_tool(
    name: String,
    description: Option<String>,
    input_schema: JsonValue,
    output_schema: Option<JsonValue>,
    deferred: bool,
) -> Result<ResponsesApiTool, serde_json::Error> {
    let mut schema = input_schema;

    // OpenAI models mandate the "properties" field in the schema. Some MCP
    // servers omit it (or set it to null), so we insert an empty object to
    // match the behavior of the Agents SDK.
    if let JsonValue::Object(obj) = &mut schema
        && obj.get("properties").is_none_or(JsonValue::is_null)
    {
        obj.insert(
            "properties".to_string(),
            JsonValue::Object(serde_json::Map::new()),
        );
    }

    let parameters = parse_tool_input_schema(&schema)?;

    let output_schema = if deferred {
        None
    } else {
        let structured = output_schema.unwrap_or_else(|| JsonValue::Object(serde_json::Map::new()));
        Some(mcp_call_tool_result_output_schema(structured))
    };

    Ok(ResponsesApiTool {
        name,
        description: description.unwrap_or_default(),
        strict: false,
        defer_loading: if deferred { Some(true) } else { None },
        parameters,
        output_schema,
    })
}

/// Wraps an MCP tool's structured output schema in the OpenAI call-tool
/// result envelope (`content`, `structuredContent`, `isError`, `_meta`).
pub fn mcp_call_tool_result_output_schema(structured_content_schema: JsonValue) -> JsonValue {
    json!({
        "type": "object",
        "properties": {
            "content": {
                "type": "array",
                "items": {}
            },
            "structuredContent": structured_content_schema,
            "isError": {
                "type": "boolean"
            },
            "_meta": {}
        },
        "required": ["content"],
        "additionalProperties": false
    })
}

/// Sanitize a JSON Schema (as `serde_json::Value`) so it fits the limited
/// [`JsonSchema`] enum accepted by OpenAI.
///
/// This function:
/// - Ensures every schema object has a `"type"`. If missing, infers it from
///   common keywords (`properties` → object, `items` → array, `enum`/`const`/`format` → string)
///   and otherwise defaults to `"string"`.
/// - Normalizes union types (`["string", "null"]`) to a single type.
/// - Expands local `$ref` pointers and unwraps nullable `anyOf`/`oneOf`
///   wrappers into the underlying non-null schema when possible.  A
///   recursive reference is cut to the kind of schema it names.
/// - Projects unions of objects onto their combined properties and common
///   required fields. Handlers remain responsible for variant validation.
/// - Fills required child fields (e.g. array items, object properties) with
///   permissive defaults when absent.
pub fn sanitize_json_schema(value: &mut JsonValue) {
    let root = value.clone();
    RefExpander {
        root: &root,
        stack: Vec::new(),
        budget: MAX_REF_EXPANSIONS,
    }
    .expand(value);
    sanitize_json_schema_subset(value);
}

/// Inline expansions allowed per schema.  Bounds schemas whose references
/// fan out without recursing; past it every reference is cut.
const MAX_REF_EXPANSIONS: usize = 512;

/// Inlines local `$ref` pointers.  The wire model cannot express recursion,
/// so a reference back into a definition that is still being expanded is
/// cut (see [`cut_reference`]) instead of expanded again.
struct RefExpander<'a> {
    root: &'a JsonValue,
    stack: Vec<String>,
    budget: usize,
}

impl RefExpander<'_> {
    fn expand(&mut self, value: &mut JsonValue) {
        match value {
            JsonValue::Array(arr) => {
                for v in arr.iter_mut() {
                    self.expand(v);
                }
            }
            JsonValue::Object(map) => {
                if let Some(reference) = local_reference(map) {
                    if let Some(expanded) = self.expand_reference(map, reference) {
                        *value = expanded;
                    }
                    return;
                }

                for child in map.values_mut() {
                    self.expand(child);
                }

                if let Some(collapsed) = collapse_single_schema_combiners(map) {
                    *value = collapsed;
                    self.expand(value);
                }
            }
            _ => {}
        }
    }

    /// The schema that replaces `map`, or `None` to leave an unresolvable
    /// reference as it is.
    fn expand_reference(
        &mut self,
        map: &serde_json::Map<String, JsonValue>,
        reference: String,
    ) -> Option<JsonValue> {
        let target = if reference == "#" {
            self.root
        } else {
            self.root.pointer(reference.strip_prefix('#')?)?
        };
        let cut = self.budget == 0 || self.stack.contains(&reference);
        let mut expanded = if cut {
            cut_reference(target)
        } else {
            target.clone()
        };
        if let JsonValue::Object(expanded_map) = &mut expanded {
            for (key, value) in map {
                if key != "$ref" {
                    expanded_map.insert(key.clone(), value.clone());
                }
            }
        }
        if cut {
            return Some(expanded);
        }
        self.budget -= 1;
        self.stack.push(reference);
        self.expand(&mut expanded);
        self.stack.pop();
        Some(expanded)
    }
}

fn local_reference(map: &serde_json::Map<String, JsonValue>) -> Option<String> {
    map.get("$ref")
        .and_then(JsonValue::as_str)
        .filter(|reference| reference.starts_with('#'))
        .map(str::to_string)
}

/// A cut reference keeps the kind of the schema it pointed at and nothing
/// else, so a recursive value is still accepted where it appears.
fn cut_reference(target: &JsonValue) -> JsonValue {
    match schema_kind(target) {
        Some(kind) => json!({ "type": kind }),
        None => json!({}),
    }
}

fn schema_kind(schema: &JsonValue) -> Option<&'static str> {
    const KINDS: [&str; 6] = ["object", "array", "string", "number", "integer", "boolean"];
    let map = schema.as_object()?;
    let declared = match map.get("type") {
        Some(JsonValue::String(ty)) => Some(ty.as_str()),
        Some(JsonValue::Array(types)) => types
            .iter()
            .filter_map(JsonValue::as_str)
            .find(|ty| *ty != "null"),
        _ => None,
    };
    if let Some(ty) = declared {
        return KINDS.into_iter().find(|kind| *kind == ty);
    }
    if ["properties", "required", "additionalProperties"]
        .iter()
        .any(|key| map.contains_key(*key))
    {
        return Some("object");
    }
    if map.contains_key("items") || map.contains_key("prefixItems") {
        return Some("array");
    }
    let mut kind = None;
    for combiner in ["anyOf", "oneOf", "allOf"] {
        for branch in map
            .get(combiner)
            .and_then(JsonValue::as_array)
            .into_iter()
            .flatten()
        {
            if is_null_schema(branch) {
                continue;
            }
            let branch_kind = schema_kind(branch)?;
            if kind.is_some_and(|kind| kind != branch_kind) {
                return None;
            }
            kind = Some(branch_kind);
        }
    }
    kind
}

fn collapse_single_schema_combiners(map: &serde_json::Map<String, JsonValue>) -> Option<JsonValue> {
    for combiner in ["anyOf", "oneOf"] {
        if let Some(options) = map.get(combiner).and_then(JsonValue::as_array) {
            let branch = select_single_non_null_branch(options)
                .cloned()
                .or_else(|| merge_string_choices(options))
                .or_else(|| merge_object_schema_branches(options));
            if let Some(branch) = branch {
                return Some(merge_schema_branch(map, combiner, branch));
            }
        }
    }

    if let Some(options) = map.get("allOf").and_then(JsonValue::as_array)
        && let [branch] = options.as_slice()
    {
        return Some(merge_schema_branch(map, "allOf", branch.clone()));
    }

    None
}

/// A union is a finite set of strings only when *every* non-null branch is
/// constrained. In particular, don't narrow a free-form string to a sibling's tag.
fn merge_string_choices(options: &[JsonValue]) -> Option<JsonValue> {
    let mut choices = Vec::new();
    for option in options.iter().filter(|option| !is_null_schema(option)) {
        let values = match option.get("const") {
            Some(value) => std::slice::from_ref(value),
            None => option.get("enum")?.as_array()?.as_slice(),
        };
        for value in values {
            let value = value.as_str()?;
            if !choices.contains(&value) {
                choices.push(value);
            }
        }
    }
    (!choices.is_empty()).then(|| json!({"type": "string", "enum": choices}))
}

/// The limited wire model cannot express tagged unions. Keep their object
/// shape rather than advertising a JSON string that the handler cannot accept.
fn merge_object_schema_branches(options: &[JsonValue]) -> Option<JsonValue> {
    let branches: Vec<_> = options
        .iter()
        .filter(|branch| !is_null_schema(branch))
        .collect();
    if branches.is_empty()
        || branches.iter().any(|branch| {
            branch.get("type").and_then(JsonValue::as_str) != Some("object")
                || !branch.get("properties").is_some_and(JsonValue::is_object)
        })
    {
        return None;
    }
    let mut properties = serde_json::Map::new();
    let mut required = branches[0]
        .get("required")
        .and_then(JsonValue::as_array)
        .cloned()
        .unwrap_or_default();
    for branch in branches {
        required.retain(|name| {
            branch
                .get("required")
                .and_then(JsonValue::as_array)
                .is_some_and(|names| names.contains(name))
        });
        for (name, schema) in branch.get("properties")?.as_object()? {
            if let Some(existing) = properties.get_mut(name) {
                if existing != schema {
                    // Preserve alternatives (including discriminator values)
                    // for the combiner pass instead of keeping the first schema.
                    let common_type = existing
                        .get("type")
                        .filter(|ty| Some(*ty) == schema.get("type"))
                        .cloned();
                    let mut union = json!({"anyOf": [existing.clone(), schema.clone()]});
                    if let Some(ty) = common_type {
                        union["type"] = ty;
                    }
                    *existing = union;
                }
            } else {
                properties.insert(name.clone(), schema.clone());
            }
        }
    }
    Some(json!({
        "type": "object",
        "properties": properties,
        "required": required
    }))
}

fn select_single_non_null_branch(options: &[JsonValue]) -> Option<&JsonValue> {
    let mut branch = None;
    for option in options {
        if is_null_schema(option) {
            continue;
        }
        if branch.is_some() {
            return None;
        }
        branch = Some(option);
    }
    branch
}

fn is_null_schema(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null => true,
        JsonValue::Object(map) => match map.get("type") {
            Some(JsonValue::String(ty)) => ty == "null",
            Some(JsonValue::Array(types)) => {
                !types.is_empty() && types.iter().all(|ty| ty.as_str() == Some("null"))
            }
            _ => map.get("const").is_some_and(JsonValue::is_null),
        },
        _ => false,
    }
}

fn merge_schema_branch(
    original: &serde_json::Map<String, JsonValue>,
    combiner: &str,
    mut branch: JsonValue,
) -> JsonValue {
    if let JsonValue::Object(branch_map) = &mut branch {
        for (key, value) in original {
            if key != combiner {
                branch_map.insert(key.clone(), value.clone());
            }
        }
    }
    branch
}

fn sanitize_json_schema_subset(value: &mut JsonValue) {
    match value {
        JsonValue::Bool(_) => {
            // JSON Schema boolean form: true/false. Coerce to an accept-all string.
            *value = json!({ "type": "string" });
        }
        JsonValue::Array(arr) => {
            for v in arr.iter_mut() {
                sanitize_json_schema_subset(v);
            }
        }
        JsonValue::Object(map) => {
            // First, recursively sanitize known nested schema holders
            if let Some(props) = map.get_mut("properties")
                && let Some(props_map) = props.as_object_mut()
            {
                for (_k, v) in props_map.iter_mut() {
                    sanitize_json_schema_subset(v);
                }
            }
            if let Some(items) = map.get_mut("items") {
                sanitize_json_schema_subset(items);
            }
            // Some schemas use oneOf/anyOf/allOf - sanitize their entries
            for combiner in ["oneOf", "anyOf", "allOf", "prefixItems"] {
                if let Some(v) = map.get_mut(combiner) {
                    sanitize_json_schema_subset(v);
                }
            }

            // Normalize/ensure type
            let mut ty = map.get("type").and_then(|v| v.as_str()).map(str::to_string);

            // If type is an array (union), pick first supported; else leave to inference
            if ty.is_none()
                && let Some(JsonValue::Array(types)) = map.get("type")
            {
                for t in types {
                    if let Some(tt) = t.as_str()
                        && matches!(
                            tt,
                            "object" | "array" | "string" | "number" | "integer" | "boolean"
                        )
                    {
                        ty = Some(tt.to_string());
                        break;
                    }
                }
            }

            // Infer type if still missing
            if ty.is_none() {
                if map.contains_key("properties")
                    || map.contains_key("required")
                    || map.contains_key("additionalProperties")
                {
                    ty = Some("object".to_string());
                } else if map.contains_key("items") || map.contains_key("prefixItems") {
                    ty = Some("array".to_string());
                } else if map.contains_key("enum")
                    || map.contains_key("const")
                    || map.contains_key("format")
                {
                    ty = Some("string".to_string());
                } else if map.contains_key("minimum")
                    || map.contains_key("maximum")
                    || map.contains_key("exclusiveMinimum")
                    || map.contains_key("exclusiveMaximum")
                    || map.contains_key("multipleOf")
                {
                    ty = Some("number".to_string());
                }
            }
            // If we still couldn't infer, default to string
            let ty = ty.unwrap_or_else(|| "string".to_string());
            map.insert("type".to_string(), JsonValue::String(ty.to_string()));

            if ty == "string" {
                if let Some(value) = map.get("const").and_then(JsonValue::as_str) {
                    map.insert("enum".to_string(), json!([value]));
                } else if let Some(values) = map.get_mut("enum") {
                    // Drop unsupported mixed-type enums rather than rejecting the tool.
                    if !values
                        .as_array()
                        .is_some_and(|v| v.iter().all(JsonValue::is_string))
                    {
                        map.remove("enum");
                    }
                }
            }

            // Ensure object schemas have properties map
            if ty == "object" {
                if !map.contains_key("properties") {
                    map.insert(
                        "properties".to_string(),
                        JsonValue::Object(serde_json::Map::new()),
                    );
                }
                // If additionalProperties is an object schema, sanitize it too.
                // Leave booleans as-is, since JSON Schema allows boolean here.
                if let Some(ap) = map.get_mut("additionalProperties") {
                    let is_bool = matches!(ap, JsonValue::Bool(_));
                    if !is_bool {
                        sanitize_json_schema_subset(ap);
                    }
                }
            }

            // Ensure array schemas have items
            if ty == "array" && !map.contains_key("items") {
                map.insert("items".to_string(), json!({ "type": "string" }));
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests;
