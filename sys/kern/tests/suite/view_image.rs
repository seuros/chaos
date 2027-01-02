use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chaos_ipc::config_types::ReasoningSummary;
use chaos_ipc::openai_models::ConfigShellToolType;
use chaos_ipc::openai_models::InputModality;
use chaos_ipc::openai_models::ModelInfo;
use chaos_ipc::openai_models::ModelVisibility;
use chaos_ipc::openai_models::ModelsResponse;
use chaos_ipc::openai_models::ReasoningEffort;
use chaos_ipc::openai_models::ReasoningEffortPreset;
use chaos_ipc::openai_models::TruncationPolicyConfig;
use chaos_ipc::protocol::EventMsg;
use chaos_ipc::protocol::SandboxPolicy;
use chaos_ipc::user_input::UserInput;
use chaos_kern::ChaosAuth;
use chaos_kern::Process;
use core_test_support::mount_call_then_done;
use core_test_support::responses;
use core_test_support::responses::ResponseMock;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::mount_models_once;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::sse_with_event;
use core_test_support::submit_root_turn;
use core_test_support::test_chaos::TestChaos;
use core_test_support::test_chaos::test_chaos;
use core_test_support::user_turn;
use core_test_support::wait_for_completion;
use core_test_support::wait_for_completion_within;
use core_test_support::wait_for_event_with_timeout;
use image::DynamicImage;
use image::GenericImageView;
use image::ImageBuffer;
use image::Rgba;
use image::load_from_memory;
use pretty_assertions::assert_eq;
use serde_json::Value;
use std::path::Path;
use std::path::PathBuf;
use tempfile::TempDir;
use tokio::time::Duration;
use wiremock::BodyPrintLimit;
use wiremock::MockServer;
#[cfg(not(debug_assertions))]
use wiremock::ResponseTemplate;
#[cfg(not(debug_assertions))]
use wiremock::matchers::body_string_contains;

fn image_messages(body: &Value) -> Vec<&Value> {
    body.get("input")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| {
                    item.get("type").and_then(Value::as_str) == Some("message")
                        && item
                            .get("content")
                            .and_then(Value::as_array)
                            .map(|content| {
                                content.iter().any(|span| {
                                    span.get("type").and_then(Value::as_str) == Some("input_image")
                                })
                            })
                            .unwrap_or(false)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn find_image_message(body: &Value) -> Option<&Value> {
    image_messages(body).into_iter().next()
}

fn workspace_file_path(cwd: &TempDir, rel_path: &str) -> std::io::Result<PathBuf> {
    let abs_path = cwd.path().join(rel_path);
    if let Some(parent) = abs_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(abs_path)
}

fn save_large_image(
    cwd: &TempDir,
    rel_path: &str,
    rgba: [u8; 4],
) -> anyhow::Result<(PathBuf, u32, u32)> {
    let (width, height) = (2304, 864);
    Ok((
        save_image(cwd, rel_path, width, height, rgba)?,
        width,
        height,
    ))
}

fn save_image(
    cwd: &TempDir,
    rel_path: &str,
    width: u32,
    height: u32,
    rgba: [u8; 4],
) -> anyhow::Result<PathBuf> {
    let abs_path = workspace_file_path(cwd, rel_path)?;
    let image = ImageBuffer::from_pixel(width, height, Rgba(rgba));
    image.save(&abs_path)?;
    Ok(abs_path)
}

async fn mount_view_image_call(
    server: &MockServer,
    call_id: &str,
    arguments: &str,
) -> ResponseMock {
    mount_call_then_done(
        server,
        ev_function_call(call_id, "view_image", arguments),
        ["resp-1", "msg-1", "resp-2"],
    )
    .await
}

async fn submit_local_image_turn(
    chaos: &Process,
    path: PathBuf,
    cwd: &Path,
    model: String,
) -> chaos_kern::error::Result<String> {
    chaos
        .submit(user_turn(
            vec![UserInput::LocalImage { path }],
            cwd,
            &SandboxPolicy::RootAccess,
            model,
        ))
        .await
}

fn content_items(function_output: &Value) -> &Vec<Value> {
    function_output
        .get("output")
        .and_then(Value::as_array)
        .expect("function_call_output should be a content item array")
}

fn image_url_of(item: &Value) -> &str {
    item.get("image_url")
        .and_then(Value::as_str)
        .expect("image_url present")
}

fn decode_image_url(image_url: &str) -> (&str, DynamicImage) {
    let (prefix, encoded) = image_url
        .split_once(',')
        .expect("image url contains data prefix");
    let decoded = BASE64_STANDARD
        .decode(encoded)
        .expect("image data decodes from base64 for request");
    (
        prefix,
        load_from_memory(&decoded).expect("load resized image"),
    )
}

fn output_text(request: &ResponsesRequest, call_id: &str) -> String {
    request
        .function_call_output_content_and_success(call_id)
        .and_then(|(content, _)| content)
        .expect("output text present")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_turn_with_local_image_attaches_image() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;

    let TestChaos {
        process: chaos,
        cwd,
        session_configured,
        home: _home,
        ..
    } = test_chaos().build(&server).await?;

    let rel_path = "user-turn/example.png";
    let (abs_path, original_width, original_height) =
        save_large_image(&cwd, rel_path, [20, 40, 60, 255])?;

    let response = sse_with_event("resp-1", ev_assistant_message("msg-1", "done"));
    let mock = responses::mount_sse_once(&server, response).await;

    submit_local_image_turn(
        &chaos,
        abs_path.clone(),
        cwd.path(),
        session_configured.model.clone(),
    )
    .await?;

    // Empirically, image attachment can be slow in CI.
    wait_for_completion_within(&chaos, Duration::from_secs(10)).await;

    let body = mock.single_request().body_json();
    let image_message =
        find_image_message(&body).expect("pending input image message not included in request");
    let image_url = image_message
        .get("content")
        .and_then(Value::as_array)
        .and_then(|content| {
            content.iter().find_map(|span| {
                if span.get("type").and_then(Value::as_str) == Some("input_image") {
                    span.get("image_url").and_then(Value::as_str)
                } else {
                    None
                }
            })
        })
        .expect("image_url present");

    let (prefix, resized) = decode_image_url(image_url);
    assert_eq!(prefix, "data:image/png;base64");
    let (width, height) = resized.dimensions();
    assert!(width <= 2048);
    assert!(height <= 768);
    assert!(width < original_width);
    assert!(height < original_height);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn view_image_tool_attaches_local_image() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;

    let TestChaos {
        process: chaos,
        cwd,
        session_configured,
        home: _home,
        ..
    } = test_chaos().build(&server).await?;

    let rel_path = "assets/example.png";
    let (abs_path, original_width, original_height) =
        save_large_image(&cwd, rel_path, [255, 0, 0, 255])?;

    let call_id = "view-image-call";
    let arguments = serde_json::json!({ "path": rel_path }).to_string();

    let mock = mount_view_image_call(&server, call_id, &arguments).await;

    submit_root_turn(
        &chaos,
        "please add the screenshot",
        cwd.path(),
        session_configured.model.clone(),
    )
    .await?;

    let mut tool_event = None;
    wait_for_event_with_timeout(
        &chaos,
        |event| match event {
            EventMsg::ViewImageToolCall(_) => {
                tool_event = Some(event.clone());
                false
            }
            EventMsg::TurnComplete(_) => true,
            _ => false,
        },
        // Empirically, we have seen this run slow on arm Linux in CI.
        Duration::from_secs(10),
    )
    .await;

    let tool_event = match tool_event.expect("view image tool event emitted") {
        EventMsg::ViewImageToolCall(event) => event,
        _ => unreachable!("stored event must be ViewImageToolCall"),
    };
    assert_eq!(tool_event.call_id, call_id);
    assert_eq!(tool_event.path, abs_path);

    let req = mock.single_request();
    let body = req.body_json();
    assert!(
        find_image_message(&body).is_none(),
        "view_image tool should not inject a separate image message"
    );

    let function_output = req.function_call_output(call_id);
    let output_items = content_items(&function_output);
    assert_eq!(
        output_items.len(),
        1,
        "view_image should return only the image content item (no tag/label text)"
    );
    assert_eq!(
        output_items[0].get("type").and_then(Value::as_str),
        Some("input_image"),
        "view_image should return only an input_image content item"
    );
    let image_url = image_url_of(&output_items[0]);

    let (prefix, resized) = decode_image_url(image_url);
    assert_eq!(prefix, "data:image/png;base64");
    let (resized_width, resized_height) = resized.dimensions();
    assert!(resized_width <= 2048);
    assert!(resized_height <= 768);
    assert!(resized_width < original_width);
    assert!(resized_height < original_height);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn view_image_tool_errors_clearly_for_unsupported_detail_values() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let mut builder = test_chaos().with_model("gpt-5.3-codex");
    let TestChaos {
        process: chaos,
        cwd,
        session_configured,
        home: _home,
        ..
    } = builder.build(&server).await?;

    let rel_path = "assets/unsupported-detail.png";
    save_image(&cwd, rel_path, 256, 128, [0, 80, 255, 255])?;

    let call_id = "view-image-unsupported-detail";
    let arguments = serde_json::json!({ "path": rel_path, "detail": "low" }).to_string();

    let mock = mount_view_image_call(&server, call_id, &arguments).await;

    submit_root_turn(
        &chaos,
        "please attach the image at low detail",
        cwd.path(),
        session_configured.model.clone(),
    )
    .await?;

    wait_for_completion(&chaos).await;

    let req = mock.single_request();
    let body_with_tool_output = req.body_json();
    let output_text = output_text(&req, call_id);
    assert_eq!(
        output_text,
        "view_image.detail only supports `original`; omit `detail` for default resized behavior, got `low`"
    );

    assert!(
        find_image_message(&body_with_tool_output).is_none(),
        "unsupported detail values should not produce an input_image message"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn view_image_tool_treats_null_detail_as_omitted() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let mut builder = test_chaos().with_model("gpt-5.3-codex");
    let TestChaos {
        process: chaos,
        cwd,
        session_configured,
        home: _home,
        ..
    } = builder.build(&server).await?;

    let rel_path = "assets/null-detail.png";
    let (_, original_width, original_height) = save_large_image(&cwd, rel_path, [0, 80, 255, 255])?;

    let call_id = "view-image-null-detail";
    let arguments = serde_json::json!({ "path": rel_path, "detail": null }).to_string();

    let mock = mount_view_image_call(&server, call_id, &arguments).await;

    submit_root_turn(
        &chaos,
        "please attach the image with a null detail",
        cwd.path(),
        session_configured.model.clone(),
    )
    .await?;

    wait_for_completion(&chaos).await;

    let req = mock.single_request();
    let function_output = req.function_call_output(call_id);
    let output_items = content_items(&function_output);
    assert_eq!(output_items.len(), 1);
    assert_eq!(output_items[0].get("detail"), None);
    let image_url = image_url_of(&output_items[0]);

    let (_, resized) = decode_image_url(image_url);
    let (width, height) = resized.dimensions();
    assert!(width <= 2048);
    assert!(height <= 768);
    assert!(width < original_width);
    assert!(height < original_height);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn view_image_tool_resizes_when_model_lacks_original_detail_support() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let mut builder = test_chaos().with_model("gpt-5.4");
    let TestChaos {
        process: chaos,
        cwd,
        session_configured,
        home: _home,
        ..
    } = builder.build(&server).await?;

    let rel_path = "assets/original-example-lower-model.png";
    let (_, original_width, original_height) = save_large_image(&cwd, rel_path, [0, 80, 255, 255])?;

    let call_id = "view-image-original-lower-model";
    let arguments = serde_json::json!({ "path": rel_path }).to_string();

    let mock = mount_view_image_call(&server, call_id, &arguments).await;

    submit_root_turn(
        &chaos,
        "please add the screenshot",
        cwd.path(),
        session_configured.model.clone(),
    )
    .await?;

    wait_for_completion_within(&chaos, Duration::from_secs(10)).await;

    let req = mock.single_request();
    let function_output = req.function_call_output(call_id);
    let output_items = content_items(&function_output);
    assert_eq!(output_items.len(), 1);
    assert_eq!(output_items[0].get("detail"), None);

    let image_url = image_url_of(&output_items[0]);

    let (prefix, resized) = decode_image_url(image_url);
    assert_eq!(prefix, "data:image/png;base64");
    let (resized_width, resized_height) = resized.dimensions();
    assert!(resized_width <= 2048);
    assert!(resized_height <= 768);
    assert!(resized_width < original_width);
    assert!(resized_height < original_height);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn view_image_tool_does_not_force_original_resolution_with_capability_feature_only()
-> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let mut builder = test_chaos().with_model("gpt-5.3-codex");
    let TestChaos {
        process: chaos,
        cwd,
        session_configured,
        home: _home,
        ..
    } = builder.build(&server).await?;

    let rel_path = "assets/original-example-capability-only.png";
    let (_, original_width, original_height) = save_large_image(&cwd, rel_path, [0, 80, 255, 255])?;

    let call_id = "view-image-capability-only";
    let arguments = serde_json::json!({ "path": rel_path }).to_string();

    let mock = mount_view_image_call(&server, call_id, &arguments).await;

    submit_root_turn(
        &chaos,
        "please add the screenshot",
        cwd.path(),
        session_configured.model.clone(),
    )
    .await?;

    wait_for_completion_within(&chaos, Duration::from_secs(10)).await;

    let req = mock.single_request();
    let function_output = req.function_call_output(call_id);
    let output_items = content_items(&function_output);
    assert_eq!(output_items.len(), 1);
    assert_eq!(output_items[0].get("detail"), None);
    let image_url = image_url_of(&output_items[0]);

    let (_, resized) = decode_image_url(image_url);
    let (resized_width, resized_height) = resized.dimensions();
    assert!(resized_width <= 2048);
    assert!(resized_height <= 768);
    assert!(resized_width < original_width);
    assert!(resized_height < original_height);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn view_image_tool_errors_when_path_is_directory() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;

    let TestChaos {
        process: chaos,
        cwd,
        session_configured,
        home: _home,
        ..
    } = test_chaos().build(&server).await?;

    let rel_path = "assets";
    let abs_path = cwd.path().join(rel_path);
    std::fs::create_dir_all(&abs_path)?;

    let call_id = "view-image-directory";
    let arguments = serde_json::json!({ "path": rel_path }).to_string();

    let mock = mount_view_image_call(&server, call_id, &arguments).await;

    submit_root_turn(
        &chaos,
        "please attach the folder",
        cwd.path(),
        session_configured.model.clone(),
    )
    .await?;

    wait_for_completion(&chaos).await;

    let req = mock.single_request();
    let body_with_tool_output = req.body_json();
    let output_text = output_text(&req, call_id);
    let expected_message = format!("image path `{}` is not a file", abs_path.display());
    assert_eq!(output_text, expected_message);

    assert!(
        find_image_message(&body_with_tool_output).is_none(),
        "directory path should not produce an input_image message"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn view_image_tool_placeholder_for_non_image_files() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;

    let TestChaos {
        process: chaos,
        cwd,
        session_configured,
        home: _home,
        ..
    } = test_chaos().build(&server).await?;

    let rel_path = "assets/example.json";
    let abs_path = workspace_file_path(&cwd, rel_path)?;
    std::fs::write(&abs_path, br#"{ "message": "hello" }"#)?;

    let call_id = "view-image-non-image";
    let arguments = serde_json::json!({ "path": rel_path }).to_string();

    let mock = mount_view_image_call(&server, call_id, &arguments).await;

    submit_root_turn(
        &chaos,
        "please use the view_image tool to read the json file",
        cwd.path(),
        session_configured.model.clone(),
    )
    .await?;

    wait_for_completion(&chaos).await;

    let request = mock.single_request();
    assert!(
        request.inputs_of_type("input_image").is_empty(),
        "non-image file should not produce an input_image message"
    );
    let (placeholder, success) = request
        .function_call_output_content_and_success(call_id)
        .expect("function_call_output should be present");
    assert_eq!(success, None);
    let placeholder = placeholder.expect("placeholder text present");

    assert!(
        placeholder.contains("Chaos could not read the local image at")
            && placeholder.contains("unsupported MIME type `application/json`"),
        "placeholder should describe the unsupported file type: {placeholder}"
    );
    assert!(
        placeholder.contains(&abs_path.display().to_string()),
        "placeholder should mention path: {placeholder}"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn view_image_tool_errors_when_file_missing() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;

    let TestChaos {
        process: chaos,
        cwd,
        session_configured,
        home: _home,
        ..
    } = test_chaos().build(&server).await?;

    let rel_path = "missing/example.png";
    let abs_path = cwd.path().join(rel_path);

    let call_id = "view-image-missing";
    let arguments = serde_json::json!({ "path": rel_path }).to_string();

    let mock = mount_view_image_call(&server, call_id, &arguments).await;

    submit_root_turn(
        &chaos,
        "please attach the missing image",
        cwd.path(),
        session_configured.model.clone(),
    )
    .await?;

    wait_for_completion(&chaos).await;

    let req = mock.single_request();
    let body_with_tool_output = req.body_json();
    let output_text = output_text(&req, call_id);
    let expected_prefix = format!("unable to locate image at `{}`:", abs_path.display());
    assert!(
        output_text.starts_with(&expected_prefix),
        "expected error to start with `{expected_prefix}` but got `{output_text}`"
    );

    assert!(
        find_image_message(&body_with_tool_output).is_none(),
        "missing file should not produce an input_image message"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn view_image_tool_returns_unsupported_message_for_text_only_model() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    // Use MockServer directly (not start_mock_server) so the first /models request returns our
    // text-only model. start_mock_server mounts empty models first, causing get_model_info to
    // fall back to model_info_from_slug with default_input_modalities (Text+Image), which would
    // incorrectly allow view_image.
    let server = MockServer::builder()
        .body_print_limit(BodyPrintLimit::Limited(80_000))
        .start()
        .await;
    let model_slug = "text-only-view-image-test-model";
    let text_only_model = ModelInfo {
        slug: model_slug.to_string(),
        model_family: Default::default(),
        display_name: "Text-only view_image test model".to_string(),
        description: Some("Remote model for view_image unsupported-path coverage".to_string()),
        default_reasoning_level: Some(ReasoningEffort::Medium),
        supported_reasoning_levels: vec![ReasoningEffortPreset {
            effort: ReasoningEffort::Medium,
            description: ReasoningEffort::Medium.to_string(),
        }],
        shell_type: ConfigShellToolType::ShellCommand,
        visibility: ModelVisibility::List,
        supported_in_api: true,
        input_modalities: vec![InputModality::Text],
        used_fallback_model_metadata: false,
        priority: 1,
        base_instructions: "base instructions".to_string(),
        model_messages: None,
        supports_reasoning_summaries: false,
        default_reasoning_summary: ReasoningSummary::Auto,
        support_verbosity: false,
        default_verbosity: None,
        availability_nux: None,
        apply_patch_tool_type: None,
        web_search_tool_type: Default::default(),
        truncation_policy: TruncationPolicyConfig::bytes(10_000),
        supports_parallel_tool_calls: false,
        supports_image_detail_original: false,
        context_window: Some(272_000),
        auto_compact_token_limit: None,
        effective_context_window_percent: 95,
        experimental_supported_tools: Vec::new(),
        native_server_side_tools: vec![],
    };
    mount_models_once(
        &server,
        ModelsResponse {
            models: vec![text_only_model],
        },
    )
    .await;

    let TestChaos {
        process: chaos,
        cwd,
        home: _home,
        ..
    } = test_chaos()
        .with_auth(ChaosAuth::create_dummy_chatgpt_auth_for_testing())
        .with_model(model_slug)
        .build(&server)
        .await?;

    let rel_path = "assets/example.png";
    save_image(&cwd, rel_path, 20, 20, [255, 0, 0, 255])?;

    let call_id = "view-image-unsupported-model";
    let arguments = serde_json::json!({ "path": rel_path }).to_string();
    let mock = mount_view_image_call(&server, call_id, &arguments).await;

    submit_root_turn(
        &chaos,
        "please attach the image",
        cwd.path(),
        model_slug.to_string(),
    )
    .await?;

    wait_for_completion(&chaos).await;

    let output_text = output_text(&mock.single_request(), call_id);
    assert_eq!(
        output_text,
        "view_image is not allowed because you do not support image inputs"
    );

    Ok(())
}

#[cfg(not(debug_assertions))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replaces_invalid_local_image_after_bad_request() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;

    const INVALID_IMAGE_ERROR: &str =
        "The image data you provided does not represent a valid image";

    let invalid_image_mock = responses::mount_response_once_match(
        &server,
        body_string_contains("\"input_image\""),
        ResponseTemplate::new(400)
            .insert_header("content-type", "text/plain")
            .set_body_string(INVALID_IMAGE_ERROR),
    )
    .await;

    let success_response = sse_with_event("resp-2", ev_assistant_message("msg-1", "done"));

    let completion_mock = responses::mount_sse_once(&server, success_response).await;

    let TestChaos {
        process: chaos,
        cwd,
        session_configured,
        home: _home,
        ..
    } = test_chaos().build(&server).await?;

    let rel_path = "assets/poisoned.png";
    let abs_path = save_image(&cwd, rel_path, 1024, 512, [10, 20, 30, 255])?;

    submit_local_image_turn(
        &chaos,
        abs_path.clone(),
        cwd.path(),
        session_configured.model.clone(),
    )
    .await?;

    wait_for_completion(&chaos).await;

    let first_body = invalid_image_mock.single_request().body_json();
    assert!(
        find_image_message(&first_body).is_some(),
        "initial request should include the uploaded image"
    );

    let second_request = completion_mock.single_request();
    let second_body = second_request.body_json();
    assert!(
        find_image_message(&second_body).is_none(),
        "second request should replace the invalid image"
    );
    let user_texts = second_request.message_input_texts("user");
    assert!(user_texts.iter().any(|text| text == "Invalid image"));

    Ok(())
}
