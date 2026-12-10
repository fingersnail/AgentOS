//! Borrow tool signatures while encoding. Property order matches the sorted
//! JSON maps used by existing providers, including the first (uncached) turn.
use super::wire_name;
use alloc::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    string::String,
    sync::Arc,
    vec::Vec,
};
use iface_environment::ValueType;
use iface_model::{ModelError, Tool};
use serde::Serialize;
use serde_json::value::{RawValue, to_raw_value};

#[derive(Serialize)]
#[serde(tag = "type", rename = "function")]
struct Declaration<'a> {
    function: Function<'a>,
}
#[derive(Serialize)]
struct Function<'a> {
    name: Cow<'a, str>,
    description: &'a str,
    parameters: Parameters<'a>,
}
#[derive(Serialize)]
struct Parameters<'a> {
    #[serde(rename = "additionalProperties")]
    additional_properties: bool,
    properties: BTreeMap<&'a str, Property<'a>>,
    required: Vec<&'a str>,
    #[serde(rename = "type")]
    kind: &'static str,
}
#[derive(Serialize)]
struct Property<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    items: Option<Byte>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minimum: Option<u8>,
    #[serde(rename = "type")]
    kind: &'static str,
}
#[derive(Serialize)]
struct Byte {
    maximum: u8,
    minimum: u8,
    #[serde(rename = "type")]
    kind: &'static str,
}

pub(super) fn encode(
    tools: &[Tool],
    portable: bool,
) -> Result<Arc<RawValue>, ModelError> {
    let mut names = BTreeSet::new();
    let mut declarations = Vec::with_capacity(tools.len());
    for tool in tools {
        if tool.name.is_empty() || !names.insert(&tool.name) {
            return Err(ModelError::InvalidRequest);
        }
        let mut properties = BTreeMap::new();
        let mut required = Vec::with_capacity(tool.signature.parameters.len());
        for (index, param) in tool.signature.parameters.iter().enumerate() {
            let kind = match param.kind {
                ValueType::Unit => "null",
                ValueType::Bool => "boolean",
                ValueType::I64 | ValueType::U64 => "integer",
                ValueType::Text | ValueType::Object => "string",
                ValueType::Bytes => "array",
            };
            let property = Property {
                description: tool.parameter_descriptions.get(index)
                    .map(String::as_str)
                    .filter(|s| !s.is_empty()),
                items: (param.kind == ValueType::Bytes).then_some(Byte {
                    maximum: 255,
                    minimum: 0,
                    kind: "integer",
                }),
                minimum: (param.kind == ValueType::U64).then_some(0),
                kind,
            };
            if param.name.is_empty() || properties.insert(param.name.as_str(), property).is_some() {
                return Err(ModelError::InvalidRequest);
            }
            required.push(param.name.as_str());
        }
        declarations.push(Declaration {
            function: Function {
                name: if portable {
                    Cow::Owned(wire_name(&tool.name, true))
                } else {
                    Cow::Borrowed(&tool.name)
                },
                description: &tool.description,
                parameters: Parameters {
                    additional_properties: false,
                    properties,
                    required,
                    kind: "object",
                },
            },
        });
    }
    to_raw_value(&declarations)
        .map(Arc::from)
        .map_err(|_| ModelError::InvalidRequest)
}
