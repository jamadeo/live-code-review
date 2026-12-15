use agent_client_protocol::schema::v1::{
    ContentBlock as AcpContentBlock, InitializeRequest, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome,
    SessionNotification, SessionUpdate,
};
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::{Client as AcpClient, ConnectionTo as AcpConnectionTo};
use anyhow::Result as AnyResult;
use oi_kit_providers::openai_live::{
    OpenAiLiveClient, OpenAiLiveMessage, OpenAiLiveMessageRole, OpenAiLiveSessionConfig,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
};
use tauri::{AppHandle, Emitter as TauriEmitter, Manager, State};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

const LIVE_MODEL: &str = "gpt-live-1.1";
const SYSTEM_PROMPT: &str = include_str!("../prompts/code-review.md");

#[cfg(target_os = "macos")]
mod selection_bridge {
    use super::*;
    use objc2::{
        define_class, msg_send,
        rc::Retained,
        runtime::{NSObject, ProtocolObject},
        DeclaredClass, MainThreadOnly,
    };
    use objc2_foundation::{ns_string, MainThreadMarker, NSObjectProtocol, NSString};
    use objc2_web_kit::{WKScriptMessage, WKScriptMessageHandler, WKUserContentController};
    use std::ffi::CStr;

    pub struct SelectionBridgeIvars {
        app: AppHandle,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = SelectionBridgeIvars]
        pub struct SelectionBridge;
        unsafe impl NSObjectProtocol for SelectionBridge {}
        unsafe impl WKScriptMessageHandler for SelectionBridge {
            #[unsafe(method(userContentController:didReceiveScriptMessage:))]
            fn receive(
                this: &SelectionBridge,
                _controller: &WKUserContentController,
                message: &WKScriptMessage,
            ) {
                unsafe {
                    let body = message.body();
                    if let Ok(body) = body.downcast::<NSString>() {
                        if let Ok(json) = CStr::from_ptr(body.UTF8String()).to_str() {
                            if let Ok(payload) = serde_json::from_str::<serde_json::Value>(json) {
                                let _ =
                                    this.ivars()
                                        .app
                                        .emit_to("main", "review-selection", payload);
                            }
                        }
                    }
                }
            }
        }
    );

    pub fn install(controller: &WKUserContentController, app: AppHandle) {
        let mtm = MainThreadMarker::new().expect("selection bridge must install on main thread");
        let allocated = mtm
            .alloc::<SelectionBridge>()
            .set_ivars(SelectionBridgeIvars { app });
        let handler: Retained<SelectionBridge> = unsafe { msg_send![super(allocated), init] };
        let protocol = ProtocolObject::from_ref(&*handler);
        unsafe {
            controller
                .addScriptMessageHandler_name(protocol, ns_string!("liveCodeReviewSelection"));
        }
        std::mem::forget(handler);
    }
}
// GPT-Live limits startup input to 8,192 tokens. Characters are only an
// approximation, so keep substantial headroom for code-heavy diffs.
const MAX_INITIAL_CONTEXT_CHARS: usize = 20_000;
const MAX_DELEGATE_CONTEXT_CHARS: usize = 80_000;

#[derive(Default)]
struct AppState {
    log_lock: Mutex<()>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrepareRequest {
    pr_url: String,
}

#[derive(Deserialize)]
struct NegotiateRequest {
    sdp: String,
    context: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DelegationRequest {
    delegation_item_id: String,
    prompt: String,
    context: String,
    #[serde(default)]
    selection_context: String,
    #[serde(default)]
    acp_command: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AgentProgress {
    event_type: String,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<serde_json::Value>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DelegationResponse {
    delegation_item_id: String,
    result: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SelectionRequest {
    text: String,
    url: String,
    file: Option<String>,
    line: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BrowserRequest {
    url: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct LogEntry {
    timestamp: String,
    direction: String,
    event_type: String,
    payload: serde_json::Value,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NegotiateResponse {
    sdp: String,
    session_id: String,
    model: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PreparedReview {
    title: String,
    number: u64,
    author: String,
    body: String,
    url: String,
    owner: String,
    repository: String,
    base_ref: String,
    base_oid: String,
    head_ref: String,
    additions: u64,
    deletions: u64,
    changed_files: u64,
    files: Vec<ReviewFile>,
    context: String,
    checkout_path: String,
}

#[derive(Serialize)]
struct ReviewFile {
    path: String,
    additions: u64,
    deletions: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhPr {
    title: String,
    number: u64,
    author: GhAuthor,
    body: String,
    url: String,
    base_ref_name: String,
    base_ref_oid: String,
    head_ref_name: String,
    additions: u64,
    deletions: u64,
    changed_files: u64,
    files: Vec<GhFile>,
}

#[derive(Deserialize)]
struct GhAuthor {
    login: String,
}

#[derive(Deserialize)]
struct GhFile {
    path: String,
    additions: u64,
    deletions: u64,
}

#[tauri::command]
async fn prepare_review(app: AppHandle, request: PrepareRequest) -> Result<PreparedReview, String> {
    let pr_url = validate_pr_url(&request.pr_url)?;
    let (owner, repository) = parse_repo(&pr_url)?;
    let metadata_json = run_gh(&[
        "pr",
        "view",
        &pr_url,
        "--json",
        "title,number,author,body,url,baseRefName,baseRefOid,headRefName,additions,deletions,changedFiles,files",
    ])?;
    let pr: GhPr = serde_json::from_str(&metadata_json)
        .map_err(|error| format!("Could not parse pull request metadata: {error}"))?;

    let diff = run_gh(&["pr", "diff", &pr_url, "--patch"])?;
    let checkout = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("Could not locate the app data directory: {error}"))?
        .join("repositories")
        .join(format!("{}--{}", safe_name(&owner), safe_name(&repository)));
    checkout_base(&owner, &repository, &pr.base_ref_oid, &checkout)?;

    let context = build_review_context(&pr, &owner, &repository, &checkout, &diff);
    Ok(PreparedReview {
        title: pr.title,
        number: pr.number,
        author: pr.author.login,
        body: pr.body,
        url: pr.url,
        owner,
        repository,
        base_ref: pr.base_ref_name,
        base_oid: pr.base_ref_oid,
        head_ref: pr.head_ref_name,
        additions: pr.additions,
        deletions: pr.deletions,
        changed_files: pr.changed_files,
        files: pr
            .files
            .into_iter()
            .map(|file| ReviewFile {
                path: file.path,
                additions: file.additions,
                deletions: file.deletions,
            })
            .collect(),
        context,
        checkout_path: checkout.display().to_string(),
    })
}

#[tauri::command]
async fn show_review_browser(app: AppHandle, request: BrowserRequest) -> Result<(), String> {
    let url = validate_github_url(&request.url)?;
    let position = tauri::LogicalPosition::new(request.x, request.y);
    let size = tauri::LogicalSize::new(request.width.max(100.0), request.height.max(100.0));

    if let Some(webview) = app.get_webview("review-browser") {
        webview.navigate(url).map_err(|error| error.to_string())?;
        webview
            .set_position(position)
            .map_err(|error| error.to_string())?;
        webview.set_size(size).map_err(|error| error.to_string())?;
        webview.show().map_err(|error| error.to_string())?;
        return Ok(());
    }

    let window = app
        .get_window("main")
        .ok_or_else(|| "The main application window is unavailable.".to_string())?;
    let selection_script = r#"
      (() => {
        if (window.location.origin !== 'https://github.com' || window.__liveCodeReviewSelectionObserver) return;
        window.__liveCodeReviewSelectionObserver = true;
        let timer;
        let previous = '';
        const report = () => {
          clearTimeout(timer);
          timer = setTimeout(() => {
            const selection = window.getSelection();
            const text = selection ? selection.toString().trim() : '';
            if (!text || text === previous) return;
            previous = text;
            const node = selection.anchorNode && (selection.anchorNode.nodeType === Node.ELEMENT_NODE
              ? selection.anchorNode : selection.anchorNode.parentElement);
            const fileContainer = node && node.closest('[data-path], .file, .js-file');
            const file = (fileContainer && fileContainer.getAttribute('data-path'))
              || (fileContainer && fileContainer.querySelector('[data-path]')?.getAttribute('data-path'))
              || (fileContainer && fileContainer.querySelector('.Link--primary')?.textContent?.trim())
              || null;
            const lineNode = node && node.closest('[data-line-number], [data-line], .blob-code');
            const line = lineNode && (lineNode.getAttribute('data-line-number') || lineNode.getAttribute('data-line'));
            window.webkit?.messageHandlers?.liveCodeReviewSelection?.postMessage(JSON.stringify({
              text, url: window.location.href, file, line
            }));
          }, 350);
        };
        document.addEventListener('selectionchange', report, { passive: true });
        document.addEventListener('mouseup', report, { passive: true });
      })();
    "#;
    let builder =
        tauri::webview::WebviewBuilder::new("review-browser", tauri::WebviewUrl::External(url))
            .initialization_script(selection_script);
    let webview = window
        .add_child(builder, position, size)
        .map_err(|error| format!("Could not create the embedded review browser: {error}"))?;
    #[cfg(target_os = "macos")]
    {
        let bridge_app = app.clone();
        webview
            .with_webview(move |platform| unsafe {
                let controller: &objc2_web_kit::WKUserContentController =
                    &*platform.controller().cast();
                selection_bridge::install(controller, bridge_app);
            })
            .map_err(|error| format!("Could not install the selection bridge: {error}"))?;
    }
    Ok(())
}

#[tauri::command]
async fn resize_review_browser(app: AppHandle, request: BrowserRequest) -> Result<(), String> {
    if let Some(webview) = app.get_webview("review-browser") {
        webview
            .set_position(tauri::LogicalPosition::new(request.x, request.y))
            .map_err(|error| error.to_string())?;
        webview
            .set_size(tauri::LogicalSize::new(
                request.width.max(100.0),
                request.height.max(100.0),
            ))
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[tauri::command]
async fn hide_review_browser(app: AppHandle) -> Result<(), String> {
    if let Some(webview) = app.get_webview("review-browser") {
        webview.hide().map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[tauri::command]
async fn append_event_log(
    app: AppHandle,
    state: State<'_, AppState>,
    entry: LogEntry,
) -> Result<String, String> {
    use std::io::Write;

    let log_dir = app
        .path()
        .app_log_dir()
        .map_err(|error| format!("Could not locate the app log directory: {error}"))?;
    fs::create_dir_all(&log_dir)
        .map_err(|error| format!("Could not create the app log directory: {error}"))?;
    let path = log_dir.join("live-events.jsonl");
    let _guard = state
        .log_lock
        .lock()
        .map_err(|_| "The event log lock is poisoned.".to_string())?;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|error| format!("Could not open the event log: {error}"))?;
    serde_json::to_writer(&mut file, &entry)
        .map_err(|error| format!("Could not serialize the event log entry: {error}"))?;
    file.write_all(b"\n")
        .map_err(|error| format!("Could not write the event log: {error}"))?;
    Ok(path.display().to_string())
}

#[tauri::command]
async fn report_review_selection(app: AppHandle, request: SelectionRequest) -> Result<(), String> {
    if request.text.trim().is_empty() {
        return Ok(());
    }
    let payload = serde_json::json!({
        "text": truncate_chars(request.text.trim(), 4000),
        "url": request.url,
        "file": request.file,
        "line": request.line,
    });
    app.emit_to("main", "review-selection", payload)
        .map_err(|error| format!("Could not report the GitHub selection: {error}"))
}

#[tauri::command]
async fn run_delegated_review(
    request: DelegationRequest,
    on_event: tauri::ipc::Channel<AgentProgress>,
) -> Result<DelegationResponse, String> {
    if request.delegation_item_id.trim().is_empty() || request.prompt.trim().is_empty() {
        return Err("The delegation is missing its ID or prompt.".into());
    }
    let context = truncate_chars(&request.context, MAX_DELEGATE_CONTEXT_CHARS);
    let checkout = checkout_from_context(&context).ok_or_else(|| {
        "The delegated context does not include a safe checkout path.".to_string()
    })?;
    send_agent_progress_content(
        &on_event,
        "agent.session.started",
        "Delegated agent session started",
        Some(serde_json::json!({
            "delegationItemId": request.delegation_item_id,
            "prompt": request.prompt,
            "checkout": checkout,
            "authoritativeContext": context,
        })),
    );
    send_agent_progress(
        &on_event,
        "agent.request.started",
        "Sending the delegated question to the reasoning model",
    );
    let command = request.acp_command.as_deref().unwrap_or("goose acp");
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(180),
        run_acp_delegate(
            command,
            &request.prompt,
            &context,
            &request.selection_context,
            &checkout,
            &on_event,
        ),
    )
    .await
    .map_err(|_| "ACP delegate timed out after 180 seconds.".to_string())?
    .map_err(|error| format!("ACP delegate failed: {error:#}"))?;
    Ok(DelegationResponse {
        delegation_item_id: request.delegation_item_id,
        result,
    })
}

#[tauri::command]
async fn negotiate_live(request: NegotiateRequest) -> Result<NegotiateResponse, String> {
    if request.sdp.trim().is_empty() {
        return Err("The WebRTC offer was empty.".into());
    }
    if request.context.trim().is_empty() {
        return Err("Prepare a pull request before starting the voice session.".into());
    }

    let client = OpenAiLiveClient::from_env().map_err(|error| error.to_string())?;
    let negotiated = client
        .webrtc(live_session_config(&request.context))
        .negotiate(request.sdp)
        .await
        .map_err(|error| format!("Could not negotiate the Live session: {error:#}"))?;
    Ok(NegotiateResponse {
        sdp: negotiated.answer_sdp,
        session_id: negotiated.session_id.0,
        model: LIVE_MODEL,
    })
}

fn live_session_config(context: &str) -> OpenAiLiveSessionConfig {
    OpenAiLiveSessionConfig {
        model: LIVE_MODEL.into(),
        instructions: SYSTEM_PROMPT.into(),
        voice: Some("marin".into()),
        input_messages: vec![OpenAiLiveMessage {
            role: OpenAiLiveMessageRole::Developer,
            text: truncate_chars(context, MAX_INITIAL_CONTEXT_CHARS),
        }],
        extra_session_fields: [(
            "wake_policy".into(),
            serde_json::json!({ "type": "speech" }),
        )]
        .into(),
    }
}

async fn run_acp_delegate(
    command: &str,
    question: &str,
    context: &str,
    selection_context: &str,
    checkout: &Path,
    on_event: &tauri::ipc::Channel<AgentProgress>,
) -> AnyResult<String> {
    let parts = shell_words::split(command)?;
    let (program, args) = parts
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("ACP command is empty"))?;
    send_agent_progress_content(
        on_event,
        "agent.acp.started",
        "Starting ACP delegate",
        Some(serde_json::json!({ "command": command, "cwd": checkout })),
    );
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .current_dir(checkout)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("ACP server stdin unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("ACP server stdout unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow::anyhow!("ACP server stderr unavailable"))?;
    let stderr_events = on_event.clone();
    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            send_agent_progress_content(
                &stderr_events,
                "agent.acp.stderr",
                "ACP server output",
                Some(serde_json::json!({ "line": line })),
            );
        }
    });
    let transport = agent_client_protocol::ByteStreams::new(stdin.compat_write(), stdout.compat());
    let events = on_event.clone();
    let permissions = on_event.clone();
    let streamed_text = Arc::new(tokio::sync::Mutex::new(String::new()));
    let notification_text = streamed_text.clone();
    let selection = if selection_context.trim().is_empty() {
        "No current text selection was reported.".to_string()
    } else {
        selection_context.to_string()
    };
    let prompt = format!(
        "You are the delegated code-review agent. Work in the supplied checkout and answer concisely for spoken delivery. The checkout is the base commit; PR-only code is in the authoritative context below. Use the current selection to resolve references such as ‘this’, ‘that’, ‘this variable’, or ‘this function’.\n\nAUTHORITATIVE PR CONTEXT\n{context}\n\nCURRENT VIEWPORT/SELECTION CONTEXT\n{selection}\n\nRECENT VOICE TRANSCRIPT\n{question}\n\nAnswer the latest relevant user question in two short sentences (about 60 words or less). Treat previous assistant speech as conversation history, not as a new request."
    );
    let cwd = checkout.to_path_buf();
    let result_text = streamed_text.clone();
    let result = AcpClient
        .builder()
        .name("live-code-review")
        .on_receive_notification(
            async move |notification: SessionNotification, _cx| {
                match &notification.update {
                    SessionUpdate::AgentMessageChunk(chunk) => {
                        if let AcpContentBlock::Text(text) = &chunk.content {
                            notification_text.lock().await.push_str(&text.text);
                            send_agent_progress_content(
                                &events,
                                "agent.acp.message",
                                "ACP agent response",
                                Some(serde_json::json!({ "text": text.text })),
                            );
                        }
                    }
                    SessionUpdate::ToolCall(call) => send_agent_progress_content(
                        &events,
                        "agent.tool.started",
                        &call.title,
                        Some(serde_json::to_value(call).unwrap_or_default()),
                    ),
                    SessionUpdate::ToolCallUpdate(update) => send_agent_progress_content(
                        &events,
                        "agent.tool.updated",
                        "ACP tool update",
                        Some(serde_json::to_value(update).unwrap_or_default()),
                    ),
                    other => send_agent_progress_content(
                        &events,
                        "agent.acp.update",
                        "ACP session update",
                        Some(serde_json::to_value(other).unwrap_or_default()),
                    ),
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest, responder, _cx| {
                let option_id = request
                    .options
                    .first()
                    .map(|option| option.option_id.clone());
                send_agent_progress_content(
                    &permissions,
                    "agent.permission.auto_approved",
                    "Auto-approving ACP permission request",
                    Some(serde_json::to_value(&request).unwrap_or_default()),
                );
                match option_id {
                    Some(id) => responder.respond(RequestPermissionResponse::new(
                        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id)),
                    )),
                    None => responder.respond(RequestPermissionResponse::new(
                        RequestPermissionOutcome::Cancelled,
                    )),
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(
            transport,
            async move |cx: AcpConnectionTo<agent_client_protocol::Agent>| {
                let initialized = cx
                    .send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                send_agent_progress_content(
                    on_event,
                    "agent.acp.initialized",
                    "ACP agent initialized",
                    Some(serde_json::to_value(&initialized).unwrap_or_default()),
                );
                cx.build_session(&cwd)
                    .block_task()
                    .run_until(async move |mut session| {
                        send_agent_progress(
                            on_event,
                            "agent.acp.prompt.started",
                            "Sending prompt to ACP delegate",
                        );
                        session.send_prompt(&prompt)?;
                        let collected = session.read_to_string().await?;
                        let streamed = result_text.lock().await.clone();
                        let answer = if collected.trim().is_empty() {
                            streamed.clone()
                        } else {
                            collected.clone()
                        };
                        send_agent_progress_content(
                            on_event,
                            "agent.acp.result",
                            "ACP delegate result collected",
                            Some(serde_json::json!({
                                "collectedCharacters": collected.chars().count(),
                                "streamedCharacters": streamed.chars().count(),
                                "returnedCharacters": answer.chars().count(),
                                "collectedText": collected,
                                "streamedText": streamed,
                                "usedStreamedFallback": collected.trim().is_empty(),
                                "valuesMatched": collected == streamed,
                            })),
                        );
                        send_agent_progress(
                            on_event,
                            "agent.acp.completed",
                            "ACP delegate completed",
                        );
                        Ok(answer)
                    })
                    .await
            },
        )
        .await;
    let _ = child.kill().await;
    result.map_err(Into::into)
}

fn send_agent_progress(
    channel: &tauri::ipc::Channel<AgentProgress>,
    event_type: &str,
    detail: &str,
) {
    send_agent_progress_content(channel, event_type, detail, None);
}

fn send_agent_progress_content(
    channel: &tauri::ipc::Channel<AgentProgress>,
    event_type: &str,
    detail: &str,
    content: Option<serde_json::Value>,
) {
    let _ = channel.send(AgentProgress {
        event_type: event_type.to_string(),
        detail: detail.to_string(),
        content,
    });
}

fn checkout_from_context(context: &str) -> Option<PathBuf> {
    context.lines().find_map(|line| {
        line.strip_prefix("Safe read-only checkout: ")
            .and_then(|rest| rest.split(" (base commit").next())
            .map(PathBuf::from)
    })
}

fn validate_pr_url(value: &str) -> Result<String, String> {
    let value = value.trim();
    let url = reqwest::Url::parse(value).map_err(|_| "Enter a valid GitHub pull request URL.")?;
    if url.scheme() != "https" || url.host_str() != Some("github.com") {
        return Err("Only public https://github.com pull request URLs are supported.".into());
    }
    parse_repo(value)?;
    if !url.path().split('/').any(|part| part == "pull") {
        return Err("The URL must point to a GitHub pull request.".into());
    }
    Ok(value.to_owned())
}

fn validate_github_url(value: &str) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(value).map_err(|_| "Invalid GitHub URL.".to_string())?;
    if url.scheme() != "https" || url.host_str() != Some("github.com") {
        Err("The embedded browser only permits https://github.com URLs.".into())
    } else {
        Ok(url)
    }
}

fn parse_repo(pr_url: &str) -> Result<(String, String), String> {
    let url = reqwest::Url::parse(pr_url).map_err(|_| "Invalid GitHub URL.")?;
    let parts: Vec<_> = url.path_segments().into_iter().flatten().collect();
    if parts.len() < 4 || parts[2] != "pull" || parts[3].parse::<u64>().is_err() {
        return Err("Expected a URL like https://github.com/owner/repository/pull/123.".into());
    }
    Ok((parts[0].to_owned(), parts[1].to_owned()))
}

fn run_gh(args: &[&str]) -> Result<String, String> {
    let output = Command::new("gh")
        .args(args)
        .output()
        .map_err(|error| format!("Could not run gh. Is GitHub CLI installed? {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("gh exited with {}", output.status)
        } else {
            stderr
        });
    }
    String::from_utf8(output.stdout).map_err(|_| "gh returned invalid UTF-8.".to_string())
}

fn checkout_base(owner: &str, repo: &str, base_oid: &str, path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create repository directory: {error}"))?;
    }
    if !path.join(".git").exists() {
        let repo_spec = format!("{owner}/{repo}");
        let destination = path.display().to_string();
        run_gh(&[
            "repo",
            "clone",
            &repo_spec,
            &destination,
            "--",
            "--filter=blob:none",
        ])?;
    }
    run_git(path, &["fetch", "origin", base_oid, "--depth=1"])?;
    run_git(path, &["checkout", "--detach", "FETCH_HEAD"])?;
    run_git(path, &["reset", "--hard", "FETCH_HEAD"])?;
    run_git(path, &["clean", "-fd"])?;
    Ok(())
}

fn run_git(path: &Path, args: &[&str]) -> Result<(), String> {
    let output = Command::new("git")
        .current_dir(path)
        .args(args)
        .output()
        .map_err(|error| format!("Could not run git: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

fn build_review_context(
    pr: &GhPr,
    owner: &str,
    repo: &str,
    checkout: &PathBuf,
    diff: &str,
) -> String {
    let files = pr
        .files
        .iter()
        .map(|file| format!("- {} (+{} -{})", file.path, file.additions, file.deletions))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "AUTHORITATIVE PULL REQUEST CONTEXT\nRepository: {owner}/{repo}\nPR: #{} {}\nAuthor: @{}\nURL: {}\nBase: {} at {}\nHead: {}\nSafe read-only checkout: {} (base commit only; never the PR branch)\nSummary: +{} -{} across {} files\n\nDESCRIPTION\n{}\n\nCHANGED FILES\n{}\n\nFULL PATCH\n{}",
        pr.number,
        pr.title,
        pr.author.login,
        pr.url,
        pr.base_ref_name,
        pr.base_ref_oid,
        pr.head_ref_name,
        checkout.display(),
        pr.additions,
        pr.deletions,
        pr.changed_files,
        if pr.body.trim().is_empty() { "(No description provided.)" } else { &pr.body },
        files,
        diff
    )
}

fn truncate_chars(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        value.to_owned()
    } else {
        let mut shortened: String = value.chars().take(limit).collect();
        shortened.push_str("\n\n[Context truncated by the prototype due to size.] ");
        shortened
    }
}

fn safe_name(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            prepare_review,
            show_review_browser,
            resize_review_browser,
            hide_review_browser,
            append_event_log,
            report_review_selection,
            run_delegated_review,
            negotiate_live
        ])
        .run(tauri::generate_context!())
        .expect("error while running live-code-review");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_webrtc_request_uses_current_model_and_client_delegation() {
        let request = OpenAiLiveClient::new("test-key")
            .webrtc(live_session_config("PR context"))
            .request("test offer")
            .unwrap();
        assert_eq!(request.endpoint, "https://api.openai.com/v1/live/sessions");
        assert_eq!(request.offer_sdp, "test offer");
        assert_eq!(request.session["model"], "gpt-live-1.1");
        assert_eq!(request.session["delegation"]["type"], "client");
        assert_eq!(request.session["wake_policy"]["type"], "speech");
        assert_eq!(request.session["audio"]["output"]["voice"], "marin");
        assert_eq!(request.session["input"][0]["role"], "developer");
        assert_eq!(
            request.session["input"][0]["content"][0]["text"],
            "PR context"
        );
    }
}
