//! The Responses API's request body, and the token counts of a call.
//!
//! The receive side is read from raw JSON in `streaming.rs`: an event names
//! its `type`, and the fields a parser reads differ by type, so a typed
//! struct per event would fail the parse of an event whose other fields
//! moved. What is read is read field by field.

use serde::Serialize;
use serde_json::Value as JsonValue;

/// `POST /v1/responses`. Every call sends this one shape; what it leaves out
/// is left out on purpose (`instructions`, `previous_response_id`,
/// `conversation`, `background`, `service_tier`, `prompt_cache_key`,
/// `prompt_cache_options`, `safety_identifier`, `metadata`, `temperature`,
/// `top_p`, `truncation`, `text`): the request-shape test lists them.
///
/// The system prompt is the first item of `input`, a developer message, and
/// never `instructions`: "Models starting with GPT-6.2, including Astra and
/// Sol, append these instructions after `input`, beyond eligible cache
/// breakpoints", and they are billed at the uncached rate on every request
/// (OpenAI's prompt caching guide). As the first message the prompt is the
/// start of every request, where the cache holds it.
#[derive(Debug, Serialize)]
pub struct ResponsesRequest<'a> {
    pub model: &'a str,
    pub input: &'a [JsonValue],
    /// The function tools; left out, with `tool_choice`, when there are none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<&'a JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<&'static str>,
    pub reasoning: Reasoning<'a>,
    /// Visible output and reasoning together.
    pub max_output_tokens: u32,
    /// Nothing is kept on OpenAI's side: the request carries the
    /// conversation, and `store` defaults to true (30 days) when it is
    /// left out.
    pub store: bool,
    /// `reasoning.encrypted_content`: a reasoning item comes back with what
    /// the next request of the turn hands back to the model.
    pub include: &'static [&'static str],
    pub stream: bool,
}

#[derive(Debug, Serialize)]
pub struct Reasoning<'a> {
    /// `low|medium|high|xhigh|max`, sent as stored.
    pub effort: &'a str,
    /// `auto` while the operator reads the reasoning, else left out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<&'static str>,
}

/// The token counts of one model call, from the response's `usage`. A count
/// that is absent or not a whole number reads as `None`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenAiUsage {
    /// `input_tokens`: the whole input, cached part included.
    pub input: Option<u64>,
    /// `input_tokens_details.cached_tokens`: the part a cache served.
    pub cached: Option<u64>,
    /// `input_tokens_details.cache_write_tokens`: the part written to the
    /// cache, billed at its own rate. Not every response carries it.
    pub cache_write: Option<u64>,
    /// `output_tokens`: the output, reasoning included.
    pub output: Option<u64>,
    /// `output_tokens_details.reasoning_tokens`.
    pub reasoning: Option<u64>,
    /// `total_tokens`.
    pub total: Option<u64>,
}

impl OpenAiUsage {
    /// Read the counts from a `usage` value; `None` when it is not an object.
    pub fn from_json(value: &JsonValue) -> Option<Self> {
        value.as_object()?;
        let count = |pointer: &str| value.pointer(pointer).and_then(JsonValue::as_u64);
        Some(Self {
            input: count("/input_tokens"),
            cached: count("/input_tokens_details/cached_tokens"),
            cache_write: count("/input_tokens_details/cache_write_tokens"),
            output: count("/output_tokens"),
            reasoning: count("/output_tokens_details/reasoning_tokens"),
            total: count("/total_tokens"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_counts_are_read_where_the_api_puts_them() {
        let usage = OpenAiUsage::from_json(&json!({
            "input_tokens": 2400,
            "input_tokens_details": {"cached_tokens": 2048, "cache_write_tokens": 0},
            "output_tokens": 310,
            "output_tokens_details": {"reasoning_tokens": 256},
            "total_tokens": 2710
        }));
        assert_eq!(
            usage,
            Some(OpenAiUsage {
                input: Some(2400),
                cached: Some(2048),
                cache_write: Some(0),
                output: Some(310),
                reasoning: Some(256),
                total: Some(2710),
            })
        );
        // A count that is missing or not a number is no count; a usage that
        // is no object is no usage.
        let usage = OpenAiUsage::from_json(&json!({"input_tokens": "many", "output_tokens": 3})).unwrap();
        assert_eq!((usage.input, usage.output, usage.cached), (None, Some(3), None));
        assert_eq!(OpenAiUsage::from_json(&json!(7)), None);
        assert_eq!(OpenAiUsage::from_json(&json!(null)), None);
    }
}
