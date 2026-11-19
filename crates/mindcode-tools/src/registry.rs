use crate::Tool;
use mindcode_core::ToolSpec;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

/// Tools by name, in registration order.
#[derive(Default)]
pub struct ToolRegistry {
    tools: Vec<(ToolSpec, Arc<dyn Tool>)>,
    index: HashMap<String, usize>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) -> Result<(), String> {
        let spec = tool.spec();
        if spec.name.trim().is_empty() {
            return Err("tool name must not be empty".into());
        }
        if self.index.contains_key(&spec.name) {
            return Err(format!("tool {} is already registered", spec.name));
        }
        self.index.insert(spec.name.clone(), self.tools.len());
        self.tools.push((spec, tool));
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<(&ToolSpec, &Arc<dyn Tool>)> {
        let (spec, tool) = &self.tools[*self.index.get(name)?];
        Some((spec, tool))
    }

    /// Definitions as offered to the model.
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|(spec, _)| spec.clone()).collect()
    }
}

fn type_matches(expected: &str, value: &Value) -> bool {
    match expected {
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        // Anything more elaborate is left to the tool.
        _ => true,
    }
}

/// Checks arguments against the top level of a tool's JSON Schema: required
/// keys, unknown keys, primitive types and enums. An optional argument may be
/// passed as `null`.
pub(crate) fn validate_arguments(schema: &Value, arguments: &Value) -> Result<(), String> {
    let Some(arguments) = arguments.as_object() else {
        return Err("arguments must be a JSON object".into());
    };
    let required: Vec<&str> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    for key in &required {
        if arguments.get(*key).is_none_or(Value::is_null) {
            return Err(format!("missing required argument: {key}"));
        }
    }
    for (key, value) in arguments {
        let Some(property) = schema["properties"].get(key) else {
            if schema["additionalProperties"] == false {
                return Err(format!("unknown argument: {key}"));
            }
            continue;
        };
        if value.is_null() {
            continue;
        }
        if let Some(expected) = property["type"].as_str() {
            if !type_matches(expected, value) {
                return Err(format!("argument {key} must be of type {expected}"));
            }
        }
        if let Some(allowed) = property["enum"].as_array() {
            if !allowed.contains(value) {
                return Err(format!(
                    "argument {key} must be one of {}",
                    Value::Array(allowed.clone())
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "start_line": {"type": "integer"},
                "mode": {"type": "string", "enum": ["a", "b"]},
                "env": {"type": "object"},
            },
            "required": ["path"],
            "additionalProperties": false,
        })
    }

    #[test]
    fn accepts_valid_arguments_and_null_optionals() {
        let schema = schema();
        assert!(validate_arguments(&schema, &json!({"path": "x"})).is_ok());
        assert!(validate_arguments(
            &schema,
            &json!({"path": "x", "start_line": 3, "mode": "b", "env": {}})
        )
        .is_ok());
        assert!(validate_arguments(&schema, &json!({"path": "x", "start_line": null})).is_ok());
    }

    #[test]
    fn rejects_missing_unknown_and_mistyped_arguments() {
        let schema = schema();
        for bad in [
            json!([]),
            json!({}),
            json!({"path": null}),
            json!({"path": 1}),
            json!({"path": "x", "start_line": 1.5}),
            json!({"path": "x", "start_line": "1"}),
            json!({"path": "x", "mode": "c"}),
            json!({"path": "x", "extra": true}),
        ] {
            assert!(validate_arguments(&schema, &bad).is_err(), "{bad}");
        }
        // Open schemas let unknown keys through.
        let open = json!({"type": "object", "properties": {}});
        assert!(validate_arguments(&open, &json!({"anything": 1})).is_ok());
    }
}
