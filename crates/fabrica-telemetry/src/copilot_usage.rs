use fabrica_core::telemetry::CopilotUsage;
use serde_json::{Map, Value};

/// Decode stored `copilot.completed` fields, not the broader CLI usage-file format.
pub(crate) fn decode(fields: &Map<String, Value>) -> CopilotUsage {
    CopilotUsage {
        ai_credits: fields
            .get("ai_credits")
            .or_else(|| fields.get("credits"))
            .and_then(Value::as_f64)
            .filter(|credits| credits.is_finite() && *credits >= 0.0),
        input_tokens: fields.get("input_tokens").and_then(Value::as_u64),
        output_tokens: fields.get("output_tokens").and_then(Value::as_u64),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::decode;
    use serde_json::json;

    #[test]
    fn measured_zero_is_distinct_from_missing_or_invalid_usage() {
        for (fields, credits, input, output) in [
            (json!({}), None, None, None),
            (
                json!({"ai_credits": 0, "credits": 2, "input_tokens": 0, "output_tokens": 0}),
                Some(0.0),
                Some(0),
                Some(0),
            ),
            (
                json!({"ai_credits": null, "credits": 1, "input_tokens": 1.5, "output_tokens": 3}),
                None,
                None,
                Some(3),
            ),
            (
                json!({"ai_credits": -1, "credits": 4, "input_tokens": -2, "output_tokens": "5"}),
                None,
                None,
                None,
            ),
            (
                json!({"credits": 0.25, "input_tokens": u64::MAX}),
                Some(0.25),
                Some(u64::MAX),
                None,
            ),
        ] {
            let usage = decode(fields.as_object().unwrap());
            assert_eq!(
                (usage.ai_credits, usage.input_tokens, usage.output_tokens),
                (credits, input, output),
                "{fields}"
            );
        }
    }
}
