use super::*;
use codex_tools::JsonSchemaPrimitiveType;
use codex_tools::JsonSchemaType;
use codex_utils_output_truncation::approx_token_count;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test]
fn spawn_agent_tool_v2_requires_task_name() {
    let tool = create_spawn_agent_tool_v2(
        SpawnAgentToolOptions {
            agent_type_description: "role help".to_string(),
            expose_agent_type: true,
            hide_agent_type_model_reasoning: false,
            expose_spawn_agent_model_overrides: true,
            expose_service_tier: true,
            usage_hint_text: None,
            ..Default::default()
        },
        /*description_override*/ None,
    );

    let ToolSpec::Function(ResponsesApiTool {
        description,
        parameters,
        output_schema,
        ..
    }) = tool
    else {
        panic!("spawn_agent should be a function tool");
    };
    assert_eq!(
        parameters.schema_type,
        Some(JsonSchemaType::Single(JsonSchemaPrimitiveType::Object))
    );
    let properties = parameters
        .properties
        .as_ref()
        .expect("spawn_agent should use object params");
    assert!(description.contains("Spawns an agent to work on the specified task."));
    assert!(description.contains("The spawned agent will have the same tools as you"));
    assert!(!description.contains("max_concurrent_threads_per_session"));
    assert!(description.contains(SPAWN_AGENT_INHERITED_MODEL_GUIDANCE));
    assert!(properties.contains_key("task_name"));
    assert!(properties.contains_key("message"));
    assert_eq!(
        properties
            .get("message")
            .and_then(|schema| schema.encrypted),
        Some(true)
    );
    assert!(properties.contains_key("fork_turns"));
    assert!(!properties.contains_key("items"));
    assert!(!properties.contains_key("fork_context"));
    assert_eq!(
        properties
            .get("model")
            .and_then(|schema| schema.description.as_deref()),
        Some(SPAWN_AGENT_MODEL_OVERRIDE_DESCRIPTION)
    );
    assert_eq!(
        properties
            .get("reasoning_effort")
            .and_then(|schema| schema.description.as_deref()),
        Some("Reasoning effort override for the new agent. Omit to inherit the parent effort.")
    );
    assert!(properties.contains_key("service_tier"));
    assert_eq!(
        parameters.required.as_deref(),
        Some(["task_name".to_string(), "message".to_string()].as_slice())
    );
    assert_eq!(
        output_schema.expect("spawn_agent output schema").to_value()["required"],
        json!(["task_name", "nickname"])
    );
}

#[test]
fn spawn_agent_catalog_description_preserves_generated_context() {
    let options = SpawnAgentToolOptions {
        agent_type_description: "Available agent roles: explorer".to_string(),
        expose_spawn_agent_model_overrides: true,
        usage_hint_text: Some("Local usage hint.".to_string()),
        ..Default::default()
    };
    let ToolSpec::Function(default_tool) =
        create_spawn_agent_tool_v2(options.clone(), /*description_override*/ None)
    else {
        panic!("spawn_agent should be a function tool");
    };
    let ToolSpec::Function(mut configured_tool) =
        create_spawn_agent_tool_v2(options, Some("Catalog spawning guidance."))
    else {
        panic!("spawn_agent should be a function tool");
    };
    assert!(
        configured_tool
            .description
            .contains("Catalog spawning guidance.")
    );
    assert!(
        configured_tool
            .description
            .contains(SPAWN_AGENT_INHERITED_MODEL_GUIDANCE)
    );
    assert!(configured_tool.description.ends_with("Local usage hint."));
    assert!(
        !configured_tool
            .description
            .contains("Spawns an agent to work on the specified task.")
    );
    configured_tool.description = default_tool.description.clone();
    assert_eq!(configured_tool, default_tool);
}

#[test]
fn spawn_agent_tool_v1_keeps_legacy_fork_context_field() {
    let tool = create_spawn_agent_tool_v1(SpawnAgentToolOptions {
        agent_type_description: "role help".to_string(),
        expose_agent_type: true,
        hide_agent_type_model_reasoning: false,
        expose_spawn_agent_model_overrides: true,
        expose_service_tier: true,
        usage_hint_text: None,
        ..Default::default()
    });

    let ToolSpec::Namespace(namespace) = tool else {
        panic!("spawn_agent v1 should be a namespace tool");
    };
    assert_eq!(namespace.name, MULTI_AGENT_V1_NAMESPACE);
    let Some(ResponsesApiNamespaceTool::Function(ResponsesApiTool { parameters, .. })) =
        namespace.tools.first()
    else {
        panic!("spawn_agent should be a namespace function tool");
    };
    assert_eq!(
        parameters.schema_type.clone(),
        Some(JsonSchemaType::Single(JsonSchemaPrimitiveType::Object))
    );
    let properties = parameters
        .properties
        .as_ref()
        .expect("spawn_agent should use object params");

    assert!(properties.contains_key("fork_context"));
    assert!(!properties.contains_key("fork_turns"));
    assert_eq!(
        properties.get("agent_type"),
        Some(&JsonSchema::string(Some(format!(
            "{SPAWN_AGENT_TYPE_OVERRIDE_DESCRIPTION_V1}\nrole help"
        ))))
    );
    assert_eq!(
        properties
            .get("message")
            .and_then(|schema| schema.encrypted),
        None
    );
    assert_eq!(
        properties
            .get("model")
            .and_then(|schema| schema.description.as_deref()),
        Some(SPAWN_AGENT_MODEL_OVERRIDE_DESCRIPTION)
    );
    assert!(properties.contains_key("service_tier"));
}

#[test_case::test_case(false; "inline_catalog")]
#[test_case::test_case(true; "context_catalog")]
fn spawn_agent_tool_keeps_model_controls_when_spawn_metadata_is_hidden(
    model_catalog_in_context: bool,
) {
    let tool = create_spawn_agent_tool_v2(
        SpawnAgentToolOptions {
            agent_type_description: "role help".to_string(),
            expose_agent_type: false,
            hide_agent_type_model_reasoning: true,
            expose_spawn_agent_model_overrides: true,
            expose_service_tier: true,
            model_catalog_in_context,
            usage_hint_text: None,
            ..Default::default()
        },
        /*description_override*/ None,
    );

    let ToolSpec::Function(ResponsesApiTool {
        description,
        parameters,
        ..
    }) = tool
    else {
        panic!("spawn_agent should be a function tool");
    };
    let properties = parameters
        .properties
        .as_ref()
        .expect("spawn_agent should use object params");

    assert!(!properties.contains_key("agent_type"));
    assert!(properties.contains_key("model"));
    assert!(properties.contains_key("reasoning_effort"));
    assert!(properties.contains_key("service_tier"));
    assert!(!description.contains(SPAWN_AGENT_INHERITED_MODEL_GUIDANCE));
    assert_eq!(
        description.contains(SPAWN_AGENT_INHERITED_MODEL_GUIDANCE_V2),
        model_catalog_in_context
    );
}

#[test]
fn spawn_agent_tool_hides_model_controls_without_override_exposure() {
    let tool = create_spawn_agent_tool_v2(
        SpawnAgentToolOptions {
            agent_type_description: "role help".to_string(),
            expose_agent_type: false,
            hide_agent_type_model_reasoning: true,
            expose_spawn_agent_model_overrides: false,
            expose_service_tier: true,
            usage_hint_text: None,
            ..Default::default()
        },
        Some(""),
    );

    let ToolSpec::Function(ResponsesApiTool {
        description,
        parameters,
        ..
    }) = tool
    else {
        panic!("spawn_agent should be a function tool");
    };
    let properties = parameters
        .properties
        .as_ref()
        .expect("spawn_agent should use object params");

    for property in ["agent_type", "model", "reasoning_effort", "service_tier"] {
        assert!(!properties.contains_key(property));
    }
    assert!(!description.contains(SPAWN_AGENT_INHERITED_MODEL_GUIDANCE));
    assert!(!description.contains("Available model overrides"));
}

#[test]
fn send_message_tool_requires_message_and_has_no_output_schema() {
    let ToolSpec::Function(ResponsesApiTool {
        parameters,
        output_schema,
        ..
    }) = create_send_message_tool()
    else {
        panic!("send_message should be a function tool");
    };
    assert_eq!(
        parameters.schema_type,
        Some(JsonSchemaType::Single(JsonSchemaPrimitiveType::Object))
    );
    let properties = parameters
        .properties
        .as_ref()
        .expect("send_message should use object params");
    assert!(properties.contains_key("target"));
    assert!(properties.contains_key("message"));
    assert_eq!(
        properties
            .get("message")
            .and_then(|schema| schema.encrypted),
        Some(true)
    );
    assert!(!properties.contains_key("interrupt"));
    assert!(!properties.contains_key("items"));
    assert_eq!(
        properties
            .get("target")
            .and_then(|schema| schema.description.as_deref()),
        Some("Relative or canonical task name to message (from spawn_agent).")
    );
    assert_eq!(
        parameters.required.as_deref(),
        Some(["target".to_string(), "message".to_string()].as_slice())
    );
    assert_eq!(output_schema, None);
}

#[test]
fn followup_task_tool_requires_message_and_has_no_output_schema() {
    let ToolSpec::Function(ResponsesApiTool {
        name,
        description,
        parameters,
        output_schema,
        ..
    }) = create_followup_task_tool()
    else {
        panic!("followup_task should be a function tool");
    };
    assert_eq!(name, "followup_task");
    assert_eq!(
        description,
        "Send a follow-up task to an existing non-root target agent and trigger a turn if it is idle. If the target is already running, deliver the task promptly at message boundaries while sampling, or after the pending tool call completes."
    );
    assert_eq!(
        parameters.schema_type,
        Some(JsonSchemaType::Single(JsonSchemaPrimitiveType::Object))
    );
    let properties = parameters
        .properties
        .as_ref()
        .expect("followup_task should use object params");
    assert!(properties.contains_key("target"));
    assert!(properties.contains_key("message"));
    assert_eq!(
        properties
            .get("message")
            .and_then(|schema| schema.encrypted),
        Some(true)
    );
    assert!(!properties.contains_key("items"));
    assert_eq!(
        parameters.required.as_deref(),
        Some(["target".to_string(), "message".to_string()].as_slice())
    );
    assert_eq!(output_schema, None);
}

#[test]
fn wait_agent_tool_v2_uses_timeout_only_summary_output() {
    let ToolSpec::Function(ResponsesApiTool {
        description,
        parameters,
        output_schema,
        ..
    }) = create_wait_agent_tool_v2(WaitAgentTimeoutOptions {
        default_timeout_ms: 30_000,
        min_timeout_ms: 10_000,
        max_timeout_ms: 3_600_000,
    })
    else {
        panic!("wait_agent should be a function tool");
    };
    assert_eq!(
        parameters.schema_type,
        Some(JsonSchemaType::Single(JsonSchemaPrimitiveType::Object))
    );
    let properties = parameters
        .properties
        .as_ref()
        .expect("wait_agent should use object params");
    assert!(!properties.contains_key("targets"));
    assert!(properties.contains_key("timeout_ms"));
    assert!(description.contains(
        "Does not return the content; returns either a summary of which agents have updates (if any)"
    ));
    assert_eq!(
        properties
            .get("timeout_ms")
            .and_then(|schema| schema.description.as_deref()),
        Some("Timeout in milliseconds. Defaults to 30000, min 10000, max 3600000.")
    );
    assert_eq!(parameters.required.as_ref(), None);
    assert_eq!(
        output_schema.expect("wait output schema").to_value()["properties"]["message"]["description"],
        json!(
            "Brief wait summary without the agent's final content, including any timeout adjustment."
        )
    );
}

#[test]
fn list_agents_tool_includes_path_prefix_and_agent_fields() {
    let ToolSpec::Function(ResponsesApiTool {
        parameters,
        output_schema,
        ..
    }) = create_list_agents_tool()
    else {
        panic!("list_agents should be a function tool");
    };
    assert_eq!(
        parameters.schema_type,
        Some(JsonSchemaType::Single(JsonSchemaPrimitiveType::Object))
    );
    let properties = parameters
        .properties
        .as_ref()
        .expect("list_agents should use object params");
    assert!(properties.contains_key("path_prefix"));
    assert_eq!(
        properties
            .get("path_prefix")
            .and_then(|schema| schema.description.as_deref()),
        Some("Task-path prefix filter without a trailing slash. Omit to list all live agents.")
    );
    assert_eq!(
        output_schema.expect("list_agents output schema").to_value()["properties"]["agents"]["items"]
            ["required"],
        json!(["agent_name", "agent_status"])
    );
}

#[test]
fn list_agents_tool_status_schema_includes_interrupted() {
    let ToolSpec::Function(ResponsesApiTool { output_schema, .. }) = create_list_agents_tool()
    else {
        panic!("list_agents should be a function tool");
    };

    assert_eq!(
        output_schema.expect("list_agents output schema").to_value()["properties"]["agents"]["items"]
            ["properties"]["agent_status"]["allOf"][0]["oneOf"][0]["enum"],
        json!([
            "pending_init",
            "running",
            "interrupted",
            "shutdown",
            "not_found"
        ])
    );
}

#[test]
fn spawn_agent_schema_caps_dynamic_model_visible_text() {
    let options = SpawnAgentToolOptions {
        agent_type_description: "large role ".repeat(20_000),
        usage_hint_text: Some("large usage hint ".repeat(20_000)),
        expose_agent_type: true,
        ..SpawnAgentToolOptions::default()
    };
    let specs = [
        create_spawn_agent_tool_v1(options.clone()),
        create_spawn_agent_tool_v2(options, /*description_override*/ None),
    ];

    for spec in specs {
        let ResponsesApiTool {
            description,
            parameters,
            ..
        } = match spec {
            ToolSpec::Function(tool) => tool,
            ToolSpec::Namespace(ResponsesApiNamespace { tools, .. }) => {
                let [ResponsesApiNamespaceTool::Function(tool)] = tools.as_slice() else {
                    panic!("spawn_agent namespace should contain one function tool");
                };
                tool.clone()
            }
            _ => panic!("spawn_agent should be a function tool"),
        };

        assert!(
            approx_token_count(&description) <= MAX_SPAWN_AGENT_TOOL_DESCRIPTION_TOKENS,
            "description exceeded token cap"
        );
        let agent_type_description = parameters
            .properties
            .as_ref()
            .and_then(|properties| properties.get("agent_type"))
            .and_then(|schema| schema.description.as_deref())
            .expect("agent_type should have a description");
        assert!(
            approx_token_count(agent_type_description) <= MAX_AGENT_TYPE_DESCRIPTION_TOKENS,
            "agent_type description exceeded token cap"
        );
    }
}

#[test]
fn grok_without_catalog_version_is_available_as_v2_model_override() {
    let mut grok = codex_protocol::openai_models::ModelPreset::from(
        codex_models_manager::model_info::model_info_from_slug("grok"),
    );
    grok.model = "xai/grok-4.5".to_string();
    grok.show_in_picker = true;
    grok.multi_agent_version = None;

    let ToolSpec::Function(ResponsesApiTool { description, .. }) = create_spawn_agent_tool_v2(
        SpawnAgentToolOptions {
            available_models: vec![grok],
            expose_spawn_agent_model_overrides: true,
            multi_agent_version: MultiAgentVersion::V2,
            ..SpawnAgentToolOptions::default()
        },
        /*description_override*/ None,
    ) else {
        panic!("spawn_agent should be a function tool");
    };

    assert!(description.contains("`xai/grok-4.5`"));
}

#[test]
fn wait_timeout_preserves_reserved_number_schema_for_both_tool_versions() {
    let options = WaitAgentTimeoutOptions {
        default_timeout_ms: 30_000,
        min_timeout_ms: 10_000,
        max_timeout_ms: 3_600_000,
    };
    // 校验最终公开工具 JSON，避免内部参数正确但命名空间或序列化仍漂移。
    for (tool, pointer) in [
        (create_wait_agent_tool_v1(options), "/tools/0"),
        (create_wait_agent_tool_v2(options), ""),
    ] {
        let wire = serde_json::to_value(tool).expect("serialize public wait tool");
        let function = wire.pointer(pointer).expect("public function declaration");
        assert_eq!(function["name"], "wait_agent");
        assert_eq!(
            function["parameters"]["properties"]["timeout_ms"]["type"],
            "number"
        );
        assert_eq!(function["parameters"]["additionalProperties"], false);
    }
}

#[test]
fn wait_timeout_repairs_only_reserved_legacy_catalog_parameters() {
    use crate::tools::handlers::multi_agents_v2::WaitAgentHandler;
    use crate::tools::multi_agent_tool::multi_agent_v2_handler;

    for (namespace, catalog_type, wire_type) in [
        ("collaboration", "integer", "number"),
        ("multi_agent_v1", "integer", "number"),
        ("collaboration", "number", "number"),
        ("collaboration", "string", "string"),
        ("custom", "integer", "integer"),
    ] {
        let mut parameters = json!({
            "type": "object",
            "properties": {
                "timeout_ms": { "type": catalog_type, "description": "catalog timeout" },
            },
            "additionalProperties": false,
        });
        let tool = multi_agent_v2_handler(
            WaitAgentHandler::default(),
            Some(namespace),
            None,
            Some(&parameters.to_string()),
        );
        let wire = serde_json::to_value(tool.spec()).expect("serialize catalog wait tool");
        parameters["properties"]["timeout_ms"]["type"] = json!(wire_type);
        assert_eq!(wire["tools"][0]["parameters"], parameters);
    }
}
