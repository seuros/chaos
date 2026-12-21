use super::*;
use crate::representer::ResponsesRepresenter;
use chaos_abi::FunctionToolDef;
use chaos_abi::ReasoningConfig;
use chaos_test_fixtures::TEST_MODEL;
use serde_json::json;

fn make_req(model: &str) -> TurnRequest {
    TurnRequest {
        ephemeral: Vec::new(),
        continuation: None,
        model: model.to_string(),
        instructions: String::new(),
        input: vec![],
        tools: vec![],
        parallel_tool_calls: false,
        reasoning: None,
        output_schema: None,
        verbosity: None,
        turn_state: None,
        extensions: serde_json::Map::new(),
    }
}

#[test]
fn ordinary_responses_request_bytes_are_unchanged() {
    let api = turn_request_to_api_request(make_req("model"), &ResponsesRepresenter).unwrap();
    assert_eq!(
        serde_json::to_string(&api).unwrap(),
        concat!(
            r#"{"model":"model","instructions":"","input":[],"tools":[],"tool_choice":"auto","#,
            r#""parallel_tool_calls":false,"reasoning":null,"store":false,"#,
            r#""stream":true,"include":[]}"#
        )
    );
}

#[test]
fn output_cap_survives_responses_dialects_and_both_websocket_projections() {
    use crate::common::ResponseCreateWsRequest;
    use crate::common::ResponseCreateWsRequestRef;
    use crate::representer::SessionRepresenter;

    for representer in [
        SessionRepresenter::openai(),
        SessionRepresenter::for_compatible_endpoint("https://api.x.ai/v1"),
        SessionRepresenter::for_compatible_endpoint("https://api.moonshot.ai/v1"),
    ] {
        let baseline =
            turn_request_to_api_request(make_req("model"), representer.as_representer()).unwrap();
        for cap in [1, 37, u32::MAX] {
            let mut req = make_req("model");
            req.extensions
                .insert("max_output_tokens".into(), json!(cap));
            let mut api = turn_request_to_api_request(req, representer.as_representer()).unwrap();
            let http = serde_json::to_value(&api).unwrap();
            let owned_ws = serde_json::to_value(ResponseCreateWsRequest::from(&api)).unwrap();
            let borrowed_ws = serde_json::to_value(ResponseCreateWsRequestRef::from(&api)).unwrap();
            for body in [&http, &owned_ws, &borrowed_ws] {
                assert_eq!(body["max_output_tokens"], cap);
                assert!(body.get("max_tokens").is_none());
            }
            let mut expected_ws = http;
            expected_ws.as_object_mut().unwrap().remove("stream");
            assert_eq!(owned_ws, expected_ws);
            expected_ws["type"] = json!("response.create");
            assert_eq!(borrowed_ws, expected_ws);

            api.max_output_tokens = None;
            assert_eq!(
                serde_json::to_vec(&api).unwrap(),
                serde_json::to_vec(&baseline).unwrap(),
                "the opt-in cap must not alter other request bytes"
            );
        }
        assert!(
            serde_json::to_value(ResponseCreateWsRequest::from(&baseline))
                .unwrap()
                .get("max_output_tokens")
                .is_none()
        );
        assert!(
            serde_json::to_value(ResponseCreateWsRequestRef::from(&baseline))
                .unwrap()
                .get("max_output_tokens")
                .is_none()
        );
    }
}

#[test]
fn invalid_output_caps_fail_instead_of_producing_uncapped_requests() {
    for invalid in [
        json!(0),
        json!(-1),
        json!(1.5),
        json!("37"),
        json!(null),
        json!(u64::from(u32::MAX) + 1),
    ] {
        let mut req = make_req("model");
        req.extensions.insert("max_output_tokens".into(), invalid);
        // A legacy limit must not mask an invalid explicit canonical cap.
        req.extensions.insert("max_tokens".into(), json!(8192));
        std::assert_matches!(
            crate::chat_completions::build_request_body(&req, "model", true),
            Err(AbiError::InvalidRequest { .. })
        );
        std::assert_matches!(
            crate::anthropic::build_request_body(&req, "model"),
            Err(AbiError::InvalidRequest { .. })
        );
        std::assert_matches!(
            turn_request_to_api_request(req, &ResponsesRepresenter),
            Err(AbiError::InvalidRequest { .. })
        );
    }
}

#[test]
fn kimi_request_uses_plaintext_reasoning_controls_and_preserves_output_schema() {
    let representer = crate::representer::SessionRepresenter::for_compatible_endpoint(
        "https://api.moonshot.ai/v1",
    );
    let mut req = make_req("kimi-k3");
    req.reasoning = Some(ReasoningConfig {
        effort: Some(chaos_abi::ReasoningEffort::Medium),
        summary: Some(chaos_abi::ReasoningSummary::Auto),
    });
    req.verbosity = Some(VerbosityConfig::High);
    req.extensions
        .insert("service_tier".into(), json!("priority"));
    req.output_schema = Some(json!({"type": "object"}));

    let api = turn_request_to_api_request(req, representer.as_representer()).unwrap();
    let body = serde_json::to_value(api).unwrap();
    assert_eq!(body["reasoning"], json!({"effort": "high"}));
    assert_eq!(body["include"], json!([]));
    assert!(body.get("service_tier").is_none());
    assert!(body["text"].get("verbosity").is_none());
    assert_eq!(body["text"]["format"]["schema"], json!({"type": "object"}));
}

#[test]
fn kimi_reasoning_effort_maps_to_supported_levels() {
    use chaos_abi::ReasoningEffort;
    for base_url in [
        "https://api.moonshot.ai/v1",
        "https://api.moonshot.cn/v1/",
        "https://api.kimi.ai/coding/v1",
        "https://api.kimi.com/coding/v1/",
    ] {
        let representer = crate::representer::SessionRepresenter::for_compatible_endpoint(base_url);
        for (effort, expected) in [
            (ReasoningEffort::None, "low"),
            (ReasoningEffort::Minimal, "low"),
            (ReasoningEffort::Low, "low"),
            (ReasoningEffort::Medium, "high"),
            (ReasoningEffort::High, "high"),
            (ReasoningEffort::XHigh, "max"),
            (ReasoningEffort::Max, "max"),
            (ReasoningEffort::Ultra, "max"),
        ] {
            let mut req = make_req("kimi-for-coding");
            req.reasoning = Some(ReasoningConfig {
                effort: Some(effort),
                summary: None,
            });
            req.verbosity = Some(VerbosityConfig::Low);
            let api = turn_request_to_api_request(req, representer.as_representer()).unwrap();
            let body = serde_json::to_value(api).unwrap();
            assert_eq!(
                body["reasoning"]["effort"], expected,
                "{base_url}: {effort}"
            );
            assert!(body.get("text").is_none());
        }
    }
}

#[test]
fn kimi_does_not_inject_effort_when_it_is_unspecified() {
    let representer = crate::representer::SessionRepresenter::for_compatible_endpoint(
        "https://api.kimi.ai/coding/v1",
    );
    for reasoning in [
        None,
        Some(ReasoningConfig {
            effort: None,
            summary: Some(chaos_abi::ReasoningSummary::Auto),
        }),
    ] {
        let mut req = make_req("kimi-for-coding");
        req.reasoning = reasoning;
        let api = turn_request_to_api_request(req, representer.as_representer()).unwrap();
        let body = serde_json::to_value(api).unwrap();
        assert!(body["reasoning"].get("effort").is_none());
    }
}

#[test]
fn none_effort_is_preserved_for_non_kimi_providers() {
    for representer in [
        crate::representer::SessionRepresenter::openai(),
        crate::representer::SessionRepresenter::for_compatible_endpoint("https://api.x.ai/v1"),
        crate::representer::SessionRepresenter::for_compatible_endpoint("https://custom.test/v1"),
    ] {
        let mut req = make_req("test-model");
        req.reasoning = Some(ReasoningConfig {
            effort: Some(chaos_abi::ReasoningEffort::None),
            summary: None,
        });
        let api = turn_request_to_api_request(req, representer.as_representer()).unwrap();
        let body = serde_json::to_value(api).unwrap();
        assert_eq!(body["reasoning"]["effort"], "none");
    }
}

#[test]
fn recursive_mcp_schema_survives_provider_requests() -> Result<(), Box<dyn std::error::Error>> {
    let schema: Value = serde_json::from_str(include_str!("../sanitize/testdata/run_tree.json"))?;
    let tool = crate::sanitize::mcp_tool_to_responses_api_tool(
        "run_tree".into(),
        None,
        schema.clone(),
        None,
        false,
    )?;
    let mut request = make_req(TEST_MODEL);
    let mut function = serde_json::to_value(&tool)?;
    function["type"] = json!("function");
    request
        .extensions
        .insert("openai_tools".into(), json!([function]));
    request.tools.push(ToolDef::Function(FunctionToolDef {
        name: tool.name,
        description: tool.description,
        parameters: Value::from(&tool.parameters),
        strict: tool.strict,
    }));

    let chat = crate::chat_completions::build_request_body(&request, TEST_MODEL, true)?;
    assert_eq!(chat["tools"][0]["function"]["parameters"], schema);
    let anthropic = crate::anthropic::build_request_body(&request, TEST_MODEL)?;
    assert_eq!(anthropic["tools"][0]["input_schema"], schema);
    let responses = turn_request_to_api_request(request.clone(), &ResponsesRepresenter)?;
    assert_eq!(responses.tools[0]["parameters"], schema);
    request.extensions.clear();
    let fallback = turn_request_to_api_request(request, &ResponsesRepresenter)?;
    assert_eq!(fallback.tools[0]["parameters"], schema);
    Ok(())
}

#[test]
fn openai_defaults_are_local_to_schema_positions_on_the_wire() -> Result<(), AbiError> {
    let mut request = make_req(TEST_MODEL);
    for parameters in [
        json!({"type": "object"}),
        json!({"$ref": "#/$defs/args", "$defs": {
            "args": {"type": "object", "properties": {
                "next": {"$ref": "#"},
                "values": {"type": "array", "default": [{"type": "array"}]}
            }}
        }}),
    ] {
        request.tools.push(ToolDef::Function(FunctionToolDef {
            name: format!("tool_{}", request.tools.len()),
            description: String::new(),
            parameters,
            strict: false,
        }));
    }
    let anthropic = crate::anthropic::build_request_body(&request, TEST_MODEL)?;
    assert_eq!(
        anthropic["tools"][0]["input_schema"],
        json!({"type": "object"})
    );
    let chat = crate::chat_completions::build_request_body(&request, TEST_MODEL, true)?;
    let api = turn_request_to_api_request(request, &ResponsesRepresenter)?;
    for (i, tool) in api.tools.iter().enumerate() {
        assert_eq!(
            chat["tools"][i]["function"]["parameters"],
            tool["parameters"]
        );
    }
    assert_eq!(
        api.tools[0]["parameters"],
        json!({"type": "object", "properties": {}})
    );
    let root = &api.tools[1]["parameters"];
    assert_eq!(root["$ref"], "#/$defs/args");
    assert!(root.get("properties").is_none());
    let props = &root["$defs"]["args"]["properties"];
    assert_eq!(props["next"], json!({"$ref": "#"}));
    assert_eq!(
        props["values"],
        json!({"type": "array", "items": {}, "default": [{"type": "array"}]})
    );
    Ok(())
}

#[test]
fn turn_request_converts_to_responses_api_request() {
    let req = TurnRequest {
        ephemeral: Vec::new(),
        continuation: None,
        model: TEST_MODEL.to_string(),
        instructions: "Be helpful.".to_string(),
        input: vec![],
        tools: vec![ToolDef::Function(FunctionToolDef {
            name: "get_weather".to_string(),
            description: "Get weather for a location".to_string(),
            parameters: json!({"type": "object", "properties": {"location": {"type": "string"}}}),
            strict: true,
        })],
        parallel_tool_calls: true,
        reasoning: Some(ReasoningConfig {
            effort: Some(chaos_abi::ReasoningEffort::High),
            summary: None,
        }),
        output_schema: None,
        verbosity: None,
        turn_state: None,
        extensions: serde_json::Map::new(),
    };

    let api_req = turn_request_to_api_request(req, &ResponsesRepresenter).unwrap();

    assert_eq!(api_req.model, TEST_MODEL);
    assert_eq!(api_req.instructions, "Be helpful.");
    assert_eq!(api_req.tool_choice, "auto");
    assert!(api_req.parallel_tool_calls);
    assert!(api_req.stream);
    assert!(!api_req.store);
    assert_eq!(api_req.tools.len(), 1);
    assert_eq!(api_req.tools[0]["name"], "get_weather");
    assert!(api_req.reasoning.is_some());
    assert_eq!(
        api_req.include,
        vec!["reasoning.encrypted_content".to_string()]
    );
}

#[test]
fn ultra_effort_clamps_to_max_on_the_wire() {
    let mut req = make_req("gpt-5.6-sol");
    req.reasoning = Some(ReasoningConfig {
        effort: Some(chaos_abi::ReasoningEffort::Ultra),
        summary: None,
    });

    let api_req = turn_request_to_api_request(req, &ResponsesRepresenter).unwrap();

    let reasoning = api_req.reasoning.expect("reasoning present");
    assert_eq!(reasoning.effort, Some(chaos_abi::ReasoningEffort::Max));
    assert_eq!(
        serde_json::to_value(&reasoning).unwrap()["effort"],
        serde_json::json!("max")
    );
}

#[test]
fn compatible_provider_preserves_ultra_effort_on_the_wire() {
    use crate::representer::OpenwAInnabeRepresenter;
    use crate::representer::SystemRole;

    let mut req = make_req("grok-4");
    req.reasoning = Some(ReasoningConfig {
        effort: Some(chaos_abi::ReasoningEffort::Ultra),
        summary: None,
    });

    let representer = OpenwAInnabeRepresenter::new(SystemRole::Anywhere);
    let api_req = turn_request_to_api_request(req, &representer).unwrap();

    let reasoning = api_req.reasoning.expect("reasoning present");
    assert_eq!(reasoning.effort, Some(chaos_abi::ReasoningEffort::Ultra));
    assert_eq!(
        serde_json::to_value(&reasoning).unwrap()["effort"],
        serde_json::json!("ultra")
    );
}

#[test]
fn extensions_populate_openai_specific_fields() {
    let mut extensions = serde_json::Map::new();
    extensions.insert("store".to_string(), json!(true));
    extensions.insert("service_tier".to_string(), json!("priority"));
    extensions.insert("prompt_cache_key".to_string(), json!("conv-123"));

    let req = TurnRequest {
        ephemeral: Vec::new(),
        continuation: None,
        model: TEST_MODEL.to_string(),
        instructions: String::new(),
        input: vec![],
        tools: vec![],
        parallel_tool_calls: false,
        reasoning: None,
        output_schema: None,
        verbosity: None,
        turn_state: None,
        extensions,
    };

    let api_req = turn_request_to_api_request(req, &ResponsesRepresenter).unwrap();

    assert!(api_req.store);
    assert_eq!(api_req.service_tier.as_deref(), Some("priority"));
    assert_eq!(api_req.prompt_cache_key.as_deref(), Some("conv-123"));
}

#[test]
fn openai_tools_extension_overrides_neutral_tool_conversion() {
    let mut extensions = serde_json::Map::new();
    extensions.insert(
        "openai_tools".to_string(),
        json!([{
            "type": "local_shell"
        }]),
    );

    let req = TurnRequest {
        ephemeral: Vec::new(),
        continuation: None,
        model: TEST_MODEL.to_string(),
        instructions: String::new(),
        input: vec![],
        tools: vec![ToolDef::Function(FunctionToolDef {
            name: "should_not_be_used".to_string(),
            description: "ignored".to_string(),
            parameters: json!({"type": "object"}),
            strict: false,
        })],
        parallel_tool_calls: false,
        reasoning: None,
        output_schema: None,
        verbosity: None,
        turn_state: None,
        extensions,
    };

    let api_req = turn_request_to_api_request(req, &ResponsesRepresenter).unwrap();
    assert_eq!(api_req.tools, vec![json!({"type": "local_shell"})]);
}

#[test]
fn wannabe_representer_used_via_turn_request_conversion() {
    use crate::representer::OpenwAInnabeRepresenter;
    use crate::representer::SystemRole;
    use chaos_abi::ResponseItem;
    let req = TurnRequest {
        input: vec![
            ResponseItem::Message {
                id: None,
                role: "system".into(),
                content: vec![],
                end_turn: None,
                phase: None,
            },
            ResponseItem::Reasoning {
                id: "rs".into(),
                summary: vec![],
                content: None,
                encrypted_content: None,
            },
        ],
        ..make_req("grok-4")
    };
    let representer = OpenwAInnabeRepresenter::new(SystemRole::Anywhere);
    let api_req = turn_request_to_api_request(req, &representer).unwrap();
    assert_eq!(api_req.input.len(), 1, "Reasoning item must be dropped");
    std::assert_matches!(
        &api_req.input[0], ResponseItem::Message { role, .. } if role == "system",
        "system role must pass through unchanged for wannabe"
    );
}

#[test]
fn response_event_roundtrips_through_turn_event() {
    let event = ResponseEvent::OutputTextDelta("hello".to_string());
    let turn: TurnEvent = event.into();
    let back: ResponseEvent = turn.into();
    std::assert_matches!(back, ResponseEvent::OutputTextDelta(ref s) if s == "hello");
}

#[test]
fn api_error_semantics_are_preserved_in_abi_error() {
    let err: crate::error::ApiError = crate::TransportError::Http {
        status: rama::http::StatusCode::UNAUTHORIZED,
        url: Some("https://api.openai.com/v1/responses".to_string()),
        headers: None,
        body: Some("unauthorized".to_string()),
    }
    .into();

    let abi: AbiError = err.into();
    std::assert_matches!(
        abi,
        AbiError::Transport { status: 401, message } if message == "unauthorized"
    );

    let outage: crate::error::ApiError = crate::TransportError::Http {
        status: rama::http::StatusCode::NOT_FOUND,
        url: Some(format!(
            "{}?client_version=47.2.0",
            chaos_services::openai::CHATGPT_MODELS_URL
        )),
        headers: None,
        body: None,
    }
    .into();
    std::assert_matches!(outage, crate::error::ApiError::ServiceUnavailable);
    let abi: AbiError = outage.into();
    std::assert_matches!(abi, AbiError::ServiceUnavailable);

    for transport in [
        crate::TransportError::Http {
            status: rama::http::StatusCode::NOT_FOUND,
            url: Some("https://example.com/v1/models".to_string()),
            headers: None,
            body: None,
        },
        crate::TransportError::Http {
            status: rama::http::StatusCode::NOT_FOUND,
            url: Some(chaos_services::openai::CHATGPT_RESPONSES_URL.to_string()),
            headers: None,
            body: Some(r#"{"error":{"message":"not found"}}"#.to_string()),
        },
    ] {
        std::assert_matches!(
            crate::error::ApiError::from(transport),
            crate::error::ApiError::Transport(_)
        );
    }

    let invalid_encrypted_content: crate::error::ApiError = crate::TransportError::Http {
        status: rama::http::StatusCode::BAD_REQUEST,
        url: Some("https://api.openai.com/v1/responses".to_string()),
        headers: None,
        body: Some(
            json!({
                "error": {
                    "message": "encrypted reasoning was rejected",
                    "code": "invalid_encrypted_content"
                }
            })
            .to_string(),
        ),
    }
    .into();
    std::assert_matches!(
        &invalid_encrypted_content,
        crate::error::ApiError::InvalidEncryptedContent { message }
            if message == "encrypted reasoning was rejected"
    );
    let abi: AbiError = invalid_encrypted_content.into();
    std::assert_matches!(
        abi,
        AbiError::InvalidEncryptedContent { message }
            if message == "encrypted reasoning was rejected"
    );
}

#[test]
fn freeform_tool_converts_to_custom_json() {
    let tool = ToolDef::Freeform(chaos_abi::FreeformToolDef {
        name: "apply_patch".to_string(),
        description: "Apply a patch".to_string(),
        format_type: "xml".to_string(),
        syntax: "xml-patch".to_string(),
        definition: "<patch>...</patch>".to_string(),
    });

    let json = tool_def_to_openai(tool);
    assert_eq!(json["type"], "custom");
    assert_eq!(json["name"], "apply_patch");
    assert_eq!(json["format"]["type"], "xml");
}
