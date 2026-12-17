//! Registry descriptors → the Responses API's function tools.
//!
//! A tool is `{type: "function", name, description, parameters, strict}`,
//! flat (Chat Completions nests the same fields under `function`). The
//! `parameters` are the OpenAI-compatible wire's own: one function cleans a
//! schema for both ([`openai_compat::tool_schema::translate_schema`]), so a
//! tool is described to OpenAI exactly as it is to Ollama and LM Studio.
//!
//! `strict` is sent, and false. Left out, the API "attempts to use strict
//! validation when the schema is compatible, and falls back to non-strict
//! validation otherwise" (the reference for creating a response), which
//! would make the treatment of a tool depend on the shape of its schema.
//! Strict schemas would be a change of every provider's manifest.
//!
//! [`openai_compat::tool_schema::translate_schema`]: crate::provider::openai_compat::tool_schema::translate_schema

use serde_json::Value as JsonValue;

use crate::provider::openai_compat::tool_schema::{TranslateError, translate_schema};
use crate::tools::registry::ToolDescriptor;

/// Every descriptor as a function tool, sorted by name.
pub fn translate(descriptors: &[&'static ToolDescriptor]) -> Result<JsonValue, TranslateError> {
    let mut tools: Vec<JsonValue> = Vec::with_capacity(descriptors.len());
    for d in descriptors {
        let parameters = translate_schema(d.name, (d.input_schema)())?;
        tools.push(serde_json::json!({
            "type": "function",
            "name": d.name,
            "description": d.description,
            "parameters": parameters,
            "strict": false,
        }));
    }
    tools.sort_by(|a, b| name_of(a).cmp(name_of(b)));
    Ok(JsonValue::Array(tools))
}

fn name_of(tool: &JsonValue) -> &str {
    tool.get("name").and_then(JsonValue::as_str).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::registry;

    fn every_tool() -> Vec<&'static ToolDescriptor> {
        registry::all_descriptors().collect()
    }

    /// Every registry tool, once, sorted, in the flat shape, not strict.
    #[test]
    fn every_tool_is_a_flat_function_tool_sorted_by_name() {
        let descriptors = every_tool();
        let manifest = translate(&descriptors).expect("every tool translates");
        let tools = manifest.as_array().expect("a list of tools");
        assert_eq!(tools.len(), descriptors.len());
        let names: Vec<&str> = tools.iter().map(name_of).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(names, sorted, "sorted by name, each once");
        for tool in tools {
            let fields: Vec<&str> = tool.as_object().unwrap().keys().map(String::as_str).collect();
            assert_eq!(fields, ["description", "name", "parameters", "strict", "type"], "{}", name_of(tool));
            assert_eq!(tool["type"], "function");
            assert_eq!(tool["strict"], false);
            assert!(tool["description"].as_str().is_some_and(|d| !d.is_empty()), "{}", name_of(tool));
            let parameters = tool["parameters"].as_object().expect("an object schema");
            assert!(parameters.contains_key("properties"), "{}", name_of(tool));
            for combinator in ["oneOf", "allOf", "anyOf"] {
                assert!(!parameters.contains_key(combinator), "{}: a top-level {combinator}", name_of(tool));
            }
        }
    }

    /// A tool is described to OpenAI as it is to the OpenAI-compatible
    /// servers: the same parameters, the same name and description.
    #[test]
    fn a_tools_parameters_are_the_openai_compatible_wires_own() {
        let descriptors = every_tool();
        let ours = translate(&descriptors).unwrap();
        let theirs = crate::provider::openai_compat::tool_schema::translate(&descriptors).unwrap();
        let ours = ours.as_array().unwrap();
        let theirs = theirs.as_array().unwrap();
        assert_eq!(ours.len(), theirs.len());
        for (a, b) in ours.iter().zip(theirs) {
            assert_eq!(a["name"], b["function"]["name"]);
            assert_eq!(a["description"], b["function"]["description"]);
            assert_eq!(a["parameters"], b["function"]["parameters"], "{}", name_of(a));
        }
    }

    #[test]
    fn no_descriptors_is_an_empty_list() {
        assert_eq!(translate(&[]).unwrap(), serde_json::json!([]));
    }
}
