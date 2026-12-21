//! Native tool builders and imported function schemas.
//!
//! An imported schema is a complete document. Keep its references relative to
//! that document, and apply wire-specific defaults only in the adapter.

use std::collections::BTreeMap;

use serde::Serialize;
use serde::de::Error as _;
use serde_json::Value as JsonValue;
use serde_json::json;

/// Typed builders for native tools, or a schema supplied by a tool publisher.
/// Serialize only: decoding a publisher's `type: object` into `Object` would
/// silently discard its definitions and other keywords.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum JsonSchema {
    Boolean {
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    String {
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(rename = "enum", skip_serializing_if = "Vec::is_empty")]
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
    #[serde(untagged)]
    Imported(JsonValue),
}

impl JsonSchema {
    pub fn string(description: Option<String>) -> Self {
        Self::String {
            description,
            values: Vec::new(),
        }
    }
}

impl TryFrom<JsonValue> for JsonSchema {
    type Error = serde_json::Error;

    /// Check the function argument envelope without interpreting subschemas.
    fn try_from(schema: JsonValue) -> Result<Self, Self::Error> {
        if !schema.is_object() || schema.get("type").is_some_and(|ty| ty != "object") {
            return Err(Self::Error::custom(
                "tool parameters must describe an object",
            ));
        }
        if let Some(properties) = schema.get("properties")
            && !properties.is_null()
            && !properties.is_object()
        {
            return Err(Self::Error::custom("tool properties must be an object"));
        }
        if let Some(required) = schema.get("required")
            && !required
                .as_array()
                .is_some_and(|names| names.iter().all(JsonValue::is_string))
        {
            return Err(Self::Error::custom(
                "tool required must be an array of names",
            ));
        }
        Ok(Self::Imported(schema))
    }
}

impl From<&JsonSchema> for JsonValue {
    #[allow(clippy::expect_used)]
    fn from(schema: &JsonSchema) -> Self {
        if let JsonSchema::Imported(document) = schema {
            return document.clone();
        }
        // Native builders contain only JSON primitives and string-keyed maps.
        serde_json::to_value(schema).expect("JsonSchema is always representable as JSON")
    }
}

/// Whether additional properties are allowed, and if so, any required schema
#[derive(Debug, Clone, Serialize, PartialEq)]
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

/// Import a borrowed tool schema without projecting it onto the native builders.
pub fn parse_tool_input_schema(input_schema: &JsonValue) -> Result<JsonSchema, serde_json::Error> {
    JsonSchema::try_from(input_schema.clone())
}

/// A function tool. The enclosing tool spec supplies `"type": "function"`.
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

/// Import provider-neutral MCP fields without depending on MCP types.
pub fn mcp_tool_to_responses_api_tool(
    name: String,
    description: Option<String>,
    input_schema: JsonValue,
    output_schema: Option<JsonValue>,
    deferred: bool,
) -> Result<ResponsesApiTool, serde_json::Error> {
    Ok(ResponsesApiTool {
        name,
        description: description.unwrap_or_default(),
        strict: false,
        defer_loading: deferred.then_some(true),
        parameters: JsonSchema::try_from(input_schema)?,
        output_schema: (!deferred).then(|| {
            mcp_call_tool_result_output_schema(output_schema.unwrap_or_else(|| json!({})))
        }),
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

/// Supply missing fields on the OpenAI wire copy only. A root reference
/// describes its own properties; don't put an empty map over it.
pub fn sanitize_json_schema(parameters: &mut JsonValue) {
    let Some(root) = parameters.as_object_mut() else {
        return;
    };
    if !root.contains_key("$ref") {
        root.entry("type").or_insert_with(|| json!("object"));
        if root.get("properties").is_none_or(JsonValue::is_null) {
            root.insert("properties".into(), json!({}));
        }
    }
    fill_array_items(parameters);
}

/// Walk only schema positions, never references or data such as `default`.
/// An unconstrained item can be any JSON value, not just a string.
fn fill_array_items(schema: &mut JsonValue) {
    let Some(map) = schema.as_object_mut() else {
        return;
    };
    if map.get("type").is_some_and(|ty| ty == "array") && !map.contains_key("$ref") {
        map.entry("items").or_insert_with(|| json!({}));
    }
    for (keyword, value) in map {
        match keyword.as_str() {
            "properties" | "patternProperties" | "$defs" | "definitions" => {
                if let Some(children) = value.as_object_mut() {
                    children.values_mut().for_each(fill_array_items);
                }
            }
            "anyOf" | "oneOf" | "allOf" | "prefixItems" => {
                if let Some(branches) = value.as_array_mut() {
                    branches.iter_mut().for_each(fill_array_items);
                }
            }
            "items" | "additionalProperties" => fill_array_items(value),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
