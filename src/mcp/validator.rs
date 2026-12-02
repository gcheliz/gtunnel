use anyhow::{bail, Result};
use serde_json::Value;

use super::protocol::{
    JsonRpcError, ResourceDefinition, ResourceTemplate, ToolDefinition, INVALID_PARAMS,
};
use super::tools::{all_resource_templates, all_resources, all_tools};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationSummary {
    pub tools_count: usize,
    pub resources_count: usize,
    pub templates_count: usize,
}

pub struct ToolValidator;

impl ToolValidator {
    /// Validates that a tool definition structurally complies with MCP and JSON Schema.
    pub fn validate_definition(tool: &ToolDefinition) -> Result<()> {
        if tool.name.is_empty() {
            bail!("Tool name cannot be empty");
        }
        if tool.description.is_empty() {
            bail!("Tool '{}' must have a non-empty description", tool.name);
        }
        if tool.title.is_empty() {
            bail!("Tool '{}' must have a non-empty title", tool.name);
        }
        if tool.annotations.read_only_hint && tool.annotations.destructive_hint {
            bail!(
                "Tool '{}' cannot be both read-only and destructive",
                tool.name
            );
        }
        if let Some(out) = &tool.output_schema
            && out.get("type").and_then(Value::as_str) != Some("object")
        {
            bail!(
                "Tool '{}' outputSchema must be an object with 'type': 'object'",
                tool.name
            );
        }
        let schema = &tool.input_schema;
        if !schema.is_object() {
            bail!("Tool '{}' inputSchema must be a JSON object", tool.name);
        }
        if schema.get("type").and_then(Value::as_str) != Some("object") {
            bail!(
                "Tool '{}' inputSchema must have 'type': 'object'",
                tool.name
            );
        }
        if let Some(props) = schema.get("properties")
            && !props.is_object()
        {
            bail!(
                "Tool '{}' inputSchema.properties must be an object",
                tool.name
            );
        }
        if let Some(req) = schema.get("required") {
            let Some(req_arr) = req.as_array() else {
                bail!("Tool '{}' inputSchema.required must be an array", tool.name);
            };
            for r in req_arr {
                if !r.is_string() {
                    bail!(
                        "Tool '{}' inputSchema.required entries must be strings",
                        tool.name
                    );
                }
            }
        }
        Ok(())
    }

    /// Validates incoming tool call arguments against the tool's inputSchema.
    pub fn validate_call_params(
        tool: &ToolDefinition,
        args: Option<&Value>,
    ) -> Result<(), JsonRpcError> {
        let schema = &tool.input_schema;
        let required: Vec<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();

        let properties = schema.get("properties").and_then(Value::as_object);

        match args {
            None | Some(Value::Null) => {
                if let Some(first_req) = required.first() {
                    return Err(JsonRpcError::new(
                        INVALID_PARAMS,
                        format!("Missing required parameter '{first_req}'"),
                    ));
                }
                Ok(())
            }
            Some(Value::Object(map)) => {
                // Check for missing required properties
                for req in &required {
                    match map.get(*req) {
                        None | Some(Value::Null) => {
                            return Err(JsonRpcError::new(
                                INVALID_PARAMS,
                                format!("Missing required parameter '{req}'"),
                            ));
                        }
                        _ => {}
                    }
                }

                // Check types for supplied properties
                if let Some(props) = properties {
                    for (key, val) in map {
                        if val.is_null() {
                            continue;
                        }
                        if let Some(prop_def) = props.get(key)
                            && let Some(expected_type) =
                                prop_def.get("type").and_then(Value::as_str)
                        {
                            let matches = match expected_type {
                                "string" => val.is_string(),
                                "integer" => val.is_i64() || val.is_u64(),
                                "boolean" => val.is_boolean(),
                                "array" => val.is_array(),
                                "object" => val.is_object(),
                                _ => true,
                            };
                            if !matches {
                                return Err(JsonRpcError::new(
                                    INVALID_PARAMS,
                                    format!("Parameter '{key}' must be of type {expected_type}"),
                                ));
                            }
                        }
                    }
                }
                Ok(())
            }
            Some(_) => Err(JsonRpcError::new(
                INVALID_PARAMS,
                "Tool arguments must be a JSON object",
            )),
        }
    }
}

/// Runs self-validation checks across all registered tools and resources.
pub fn validate_registered_tools() -> Result<ValidationSummary, Vec<String>> {
    validate_all(&all_tools(), &all_resources(), &all_resource_templates())
}

/// Checks every tool, resource and resource template given and collects every
/// fault, so one bad definition does not hide the next.
pub fn validate_all(
    tools: &[ToolDefinition],
    resources: &[ResourceDefinition],
    templates: &[ResourceTemplate],
) -> Result<ValidationSummary, Vec<String>> {
    let mut errors = Vec::new();

    for tool in tools {
        if let Err(e) = ToolValidator::validate_definition(tool) {
            errors.push(format!("Tool '{}' validation error: {e}", tool.name));
        }
    }

    for resource in resources {
        if resource.uri.is_empty() {
            errors.push("Resource URI cannot be empty".to_string());
        }
        if resource.name.is_empty() {
            errors.push(format!(
                "Resource '{}' must have a non-empty name",
                resource.uri
            ));
        }
    }

    for template in templates {
        if template.uri_template.is_empty() || template.name.is_empty() {
            errors.push("Resource template needs a uriTemplate and a name".to_string());
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    Ok(ValidationSummary {
        tools_count: tools.len(),
        resources_count: resources.len(),
        templates_count: templates.len(),
    })
}

/// CLI command runner for `gtunnel mcp --validate`.
#[allow(clippy::print_stdout, clippy::print_stderr)]
pub fn run_validate() -> Result<()> {
    match validate_registered_tools() {
        Ok(summary) => {
            println!(
                "Validated {} tools, {} resources and {} resource template{} successfully.",
                summary.tools_count,
                summary.resources_count,
                summary.templates_count,
                if summary.templates_count == 1 {
                    ""
                } else {
                    "s"
                }
            );
            Ok(())
        }
        Err(errors) => {
            eprintln!("Tool validation failed with {} error(s):", errors.len());
            for err in errors {
                eprintln!("  - {err}");
            }
            bail!("Validation failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_with_an_empty_title_is_rejected() {
        let mut tool = all_tools().remove(0);
        tool.title = String::new();
        let err = ToolValidator::validate_definition(&tool).unwrap_err();
        assert!(err.to_string().contains("title"), "got: {err}");
    }

    #[test]
    fn an_output_schema_that_is_not_an_object_schema_is_rejected() {
        let mut tool = all_tools().remove(0);
        tool.output_schema = Some(serde_json::json!({"type": "array"}));
        let err = ToolValidator::validate_definition(&tool).unwrap_err();
        assert!(err.to_string().contains("outputSchema"), "got: {err}");
    }

    #[test]
    fn a_read_only_tool_marked_destructive_is_rejected() {
        let mut tool = all_tools().remove(0);
        tool.annotations.read_only_hint = true;
        tool.annotations.destructive_hint = true;
        let err = ToolValidator::validate_definition(&tool).unwrap_err();
        assert!(err.to_string().contains("destructive"), "got: {err}");
    }

    use serde_json::json;

    /// A tool `validate_definition` accepts, to break one way at a time
    fn valid() -> ToolDefinition {
        let tool = all_tools().remove(0);
        ToolValidator::validate_definition(&tool).expect("the first registered tool is valid");
        tool
    }

    /// A way to break a valid definition, and the words its refusal must hold
    type Fault = (fn(&mut ToolDefinition), &'static str);

    #[test]
    fn every_structural_fault_is_refused_with_its_own_words() {
        let cases: &[Fault] = &[
            (|t| t.name.clear(), "name cannot be empty"),
            (|t| t.description.clear(), "non-empty description"),
            (|t| t.title.clear(), "non-empty title"),
            (
                |t| {
                    t.annotations.read_only_hint = true;
                    t.annotations.destructive_hint = true
                },
                "both read-only and destructive",
            ),
            (
                |t| t.output_schema = Some(json!({"type": "array"})),
                "outputSchema must be an object",
            ),
            (
                |t| t.input_schema = json!([]),
                "inputSchema must be a JSON object",
            ),
            (
                |t| t.input_schema = json!({"type": "string"}),
                "must have 'type': 'object'",
            ),
            (
                |t| t.input_schema = json!({"type": "object", "properties": []}),
                "properties must be an object",
            ),
            (
                |t| t.input_schema = json!({"type": "object", "required": "x"}),
                "required must be an array",
            ),
            (
                |t| t.input_schema = json!({"type": "object", "required": [1]}),
                "entries must be strings",
            ),
        ];
        for (break_it, words) in cases {
            let mut tool = valid();
            break_it(&mut tool);
            let err = ToolValidator::validate_definition(&tool)
                .expect_err(&format!("accepted a tool that should fail with {words:?}"));
            assert!(err.to_string().contains(words), "{words:?} not in: {err}");
        }
    }

    fn tool_with(schema: serde_json::Value) -> ToolDefinition {
        let mut tool = valid();
        tool.input_schema = schema;
        tool
    }

    fn refusal(tool: &ToolDefinition, args: Option<&serde_json::Value>) -> JsonRpcError {
        ToolValidator::validate_call_params(tool, args).expect_err("the arguments were accepted")
    }

    #[test]
    fn null_arguments_with_a_required_parameter_name_it() {
        let tool = tool_with(json!({"type": "object", "required": ["name"]}));
        for args in [None, Some(&serde_json::Value::Null)] {
            let err = refusal(&tool, args);
            assert_eq!(err.code, INVALID_PARAMS);
            assert_eq!(err.message, "Missing required parameter 'name'");
        }
    }

    #[test]
    fn arguments_that_are_not_an_object_are_refused() {
        let tool = tool_with(json!({"type": "object"}));
        let err = refusal(&tool, Some(&json!([1])));
        assert_eq!(err.code, INVALID_PARAMS);
        assert_eq!(err.message, "Tool arguments must be a JSON object");
    }

    #[test]
    fn each_declared_type_is_checked() {
        for (kind, wrong) in [
            ("string", json!(1)),
            ("integer", json!(1.5)),
            ("boolean", json!("yes")),
            ("array", json!({})),
            ("object", json!([])),
        ] {
            let tool = tool_with(json!({"type": "object", "properties": {"k": {"type": kind}}}));
            let err = refusal(&tool, Some(&json!({ "k": wrong })));
            assert_eq!(err.message, format!("Parameter 'k' must be of type {kind}"));
        }
    }

    #[test]
    fn a_null_optional_argument_is_not_a_type_error() {
        let tool = tool_with(json!({"type": "object", "properties": {"k": {"type": "string"}}}));
        assert!(ToolValidator::validate_call_params(&tool, Some(&json!({"k": null}))).is_ok());
    }

    #[test]
    fn a_tool_with_nothing_required_takes_no_arguments() {
        let tool = tool_with(json!({"type": "object", "properties": {"k": {"type": "string"}}}));
        assert!(ToolValidator::validate_call_params(&tool, None).is_ok());
        assert!(ToolValidator::validate_call_params(&tool, Some(&json!(null))).is_ok());
    }

    #[test]
    fn an_object_missing_a_required_parameter_names_it() {
        let tool = tool_with(json!({
            "type": "object",
            "properties": {"k": {"type": "string"}},
            "required": ["k"],
        }));
        for args in [json!({}), json!({"k": null})] {
            let err =
                ToolValidator::validate_call_params(&tool, Some(&args)).expect_err("k is required");
            assert!(err.message.contains("'k'"), "{}", err.message);
        }
    }

    #[test]
    fn undeclared_arguments_and_unknown_types_are_not_checked() {
        let tool = tool_with(json!({
            "type": "object",
            "properties": {"n": {"type": "number"}, "free": {}},
        }));
        let args = json!({"n": "not a number", "free": 1, "extra": true});
        assert!(ToolValidator::validate_call_params(&tool, Some(&args)).is_ok());
    }

    #[test]
    fn validate_all_collects_every_fault_not_just_the_first() {
        let mut nameless = valid();
        nameless.name.clear();
        let mut untitled = valid();
        untitled.title.clear();
        let resource = ResourceDefinition {
            uri: String::new(),
            name: String::new(),
            description: None,
            mime_type: None,
        };
        let errors = validate_all(&[nameless, untitled, valid()], &[resource], &[])
            .expect_err("two bad tools and a bad resource");
        assert_eq!(errors.len(), 4, "{errors:?}");
    }

    #[test]
    fn a_template_missing_either_its_uri_or_its_name_is_a_fault() {
        let template = |uri_template: &str, name: &str| ResourceTemplate {
            uri_template: uri_template.to_string(),
            name: name.to_string(),
            title: "title".to_string(),
            description: "description".to_string(),
            mime_type: "application/json".to_string(),
        };
        assert!(validate_all(&[], &[], &[template("gtunnel://x/{id}", "x")]).is_ok());
        for bad in [template("", "x"), template("gtunnel://x/{id}", "")] {
            let errors = validate_all(&[], &[], &[bad]).expect_err("an incomplete template");
            assert_eq!(errors.len(), 1, "{errors:?}");
        }
    }

    #[test]
    fn validate_all_counts_what_it_accepted() {
        let summary = validate_all(&[valid(), valid()], &[], &[]).unwrap();
        assert_eq!(
            summary,
            ValidationSummary {
                tools_count: 2,
                resources_count: 0,
                templates_count: 0,
            }
        );
    }
}
