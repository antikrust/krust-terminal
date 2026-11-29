//! Runs a cloud model over the OpenAI chat-completions API — Z.ai's GLM,
//! Groq, Gemini (see `ai::api_providers`) — with the same built-in file/code
//! tools and exposed MCP servers the Ollama runner gives tool-capable local
//! models.
//!
//! The wire is curl, as for Ollama, so a turn stays off the Tokio reactor:
//! the request body goes over stdin and the streamed reply (server-sent
//! events) is parsed line by line into `TurnEvent`s. The API key reaches curl
//! through its environment (`--variable` + `--expand-header`, curl 8.3+),
//! never its arguments, so it is not visible in `ps` and never touches disk.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use ai::agent::{PlanUpdate, ToolCallOutcome, TurnEvent, TurnUsage};
use command::r#async::Command;
use krustui::r#async::Timer;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::claude_stream_exec::{
    finish_harness_session, harness_cancel_for, register_harness_session,
    run_jsonl_stream_cancellable, steering_finished, take_steered_prompts,
};
use super::ollama_stream_exec::{
    builtin_local_tool_specs, dispatch_builtin_tool_with_read_window, emit_failed_turn,
    is_builtin_local_tool, ollama_tool_system_prompt, parse_text_tool_call,
    remove_turn_from_messages, todo_list_entries, todo_list_reply, truncate_from_turn,
    openai_wire_messages, turn_user_message, without_turn_ids, McpToolCaller, McpToolSpec,
    BUILTIN_TODO_LIST,
    TURN_ID_FIELD, completed_ids, todo_reply_message, truncate_after_checkpoint,
};
use super::plan_tracker::PlanTracker;
use crate::ai::conversation_transcripts::{
    lookup as lookup_conversation, lookup_pointer, record_note, search_conversation_tool_spec,
    SEARCH_CONVERSATION,
};
use super::anthropic_wire;
use crate::ai::api_providers::{
    anthropic_adaptive_thinking, anthropic_max_output, model_context_window, model_price,
    ApiRoute, CliRoute, FailoverTarget, ANTHROPIC_VERSION,
};
use crate::ai::failover_health::{self, Health};

/// The environment variable curl reads the key from.
pub const API_KEY_ENV: &str = "KRUST_API_KEY";

/// The header curl expands from [`API_KEY_ENV`]. A literal rather than a
/// `format!` because the `{{…}}` is curl's syntax, not Rust's.
const AUTHORIZATION_HEADER: &str = "Authorization: Bearer {{KRUST_API_KEY}}";

/// The window assumed for a model whose context window isn't listed.
const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;

/// The least and the most one `read_file` call returns to a cloud model,
/// whatever its window.
const MIN_READ_CHARS: usize = 48_000;
const MAX_READ_CHARS: usize = 1_000_000;

/// How much one `read_file` call returns to a model with `context_window`
/// tokens: about a quarter of the window. A token is roughly four characters,
/// so a quarter of N tokens is about N characters — ~128 KB (3,000 lines of
/// code) on a 128K model, ~1 MB on a 1M one — and most files come back whole.
/// Local models read far smaller windows (see
/// `ollama_stream_exec::READ_WINDOW_BYTES`).
fn read_window_chars(context_window: u64) -> usize {
    (context_window as usize).clamp(MIN_READ_CHARS, MAX_READ_CHARS)
}

/// How much tool output the conversation carries in full: about half the
/// window (half of N tokens is about 2N characters), leaving the rest for the
/// conversation itself and the reply.
fn tool_output_budget_chars(context_window: u64) -> usize {
    context_window as usize * 2
}

/// A tool result shorter than this is kept whatever its age: the note that
/// would replace it saves next to nothing.
const STALE_RESULT_MIN_CHARS: usize = 2_000;

/// How a dropped result's note begins — also how one is recognised, so it is
/// never replaced twice.
const DROPPED_RESULT_PREFIX: &str = "[An earlier tool result";

/// How the HTTP status curl prints after the reply (`--write-out`) begins,
/// so the parser can tell that line from the reply itself.
const HTTP_STATUS_MARKER: &str = "krust-http-status:";
/// Marks the line curl prints after the reply with the rate-limit headers
/// that say when a limit lifts: `Retry-After`, `x-ratelimit-reset-requests`
/// (OpenAI, Groq) and `X-RateLimit-Reset` (OpenRouter), `|`-separated.
const RATE_LIMIT_RESET_MARKER: &str = "krust-rate-limit-reset:";

/// The context window a local Ollama model is asked for: the one Krust's own
/// Ollama tool loop uses.
const LOCAL_NUM_CTX: u64 = 16_384;

/// How long a request may wait to connect.
const CONNECT_TIMEOUT_SECS: u32 = 30;
/// How long a cloud request may go without a byte coming back before it is abandoned.
const CLOUD_IDLE_SECS: u32 = 300;
/// The same for a local model, which can take a while to load and read a long prompt.
const LOCAL_IDLE_SECS: u32 = 900;

/// curl arguments for one streamed chat-completions request to the
/// OpenAI-compatible API at `base_url`.
fn api_curl_args(base_url: &str) -> Vec<String> {
    curl_args(base_url, &[AUTHORIZATION_HEADER.to_owned()], "chat/completions")
}

/// The header carrying the key to Anthropic's own API, expanded like
/// [`AUTHORIZATION_HEADER`].
const ANTHROPIC_KEY_HEADER: &str = "x-api-key: {{KRUST_API_KEY}}";

/// curl arguments for one streamed request to Anthropic's own Messages API at
/// `base_url`.
fn anthropic_curl_args(base_url: &str) -> Vec<String> {
    curl_args(
        base_url,
        &[
            ANTHROPIC_KEY_HEADER.to_owned(),
            format!("anthropic-version: {ANTHROPIC_VERSION}"),
        ],
        "messages",
    )
}

/// curl arguments for one streamed POST to `{base_url}/{endpoint}`, sending
/// `headers` (each may carry the `{{KRUST_API_KEY}}` placeholder).
fn curl_args(base_url: &str, headers: &[String], endpoint: &str) -> Vec<String> {
    let idle_secs = if base_url.contains("localhost") || base_url.contains("127.0.0.1") {
        LOCAL_IDLE_SECS
    } else {
        CLOUD_IDLE_SECS
    };
    let mut args = vec![
        "--silent".to_string(),
        "--show-error".to_string(),
        "--no-buffer".to_string(),
        "--connect-timeout".to_string(),
        CONNECT_TIMEOUT_SECS.to_string(),
        // Gives up (curl exit 28, the "took too long" failure that fails over) when nothing
        // arrives for `idle_secs`. Keep-alive comments count as data, so a provider that is
        // still working isn't cut off; one that has gone silent no longer hangs the turn.
        "--speed-limit".to_string(),
        "1".to_string(),
        "--speed-time".to_string(),
        idle_secs.to_string(),
        "--variable".to_string(),
        format!("%{API_KEY_ENV}"),
        "--header".to_string(),
        "Content-Type: application/json".to_string(),
        "--data-binary".to_string(),
        "@-".to_string(),
        "--write-out".to_string(),
        format!(
            "\n{HTTP_STATUS_MARKER}%{{http_code}}\n{RATE_LIMIT_RESET_MARKER}\
             %header{{retry-after}}|%header{{x-ratelimit-reset-requests}}|\
             %header{{x-ratelimit-reset}}\n"
        ),
    ];
    // After `--variable`, which reads the key the headers expand.
    for header in headers {
        args.push("--expand-header".to_string());
        args.push(header.clone());
    }
    args.push(format!("{base_url}/{endpoint}"));
    args
}

fn new_api_command(route: &ApiRoute, working_dir: &Path, path: &str) -> Command {
    let mut command = Command::new("/usr/bin/curl");
    command.args(if route.is_anthropic() {
        anthropic_curl_args(&route.base_url)
    } else {
        api_curl_args(&route.base_url)
    });
    command.env(API_KEY_ENV, &route.api_key);
    command.current_dir(working_dir);
    command.env("PATH", path);
    command
}

/// Per-session message history, so follow-ups keep their context. Held in
/// memory and saved to disk after every step (see [`save_history`]), so a
/// conversation picks up where it left off after an app restart, or after a
/// turn the user stopped. Not tied to one model: the chat-completions shape is
/// the same for every provider.
type ApiChatHistories = HashMap<Uuid, Vec<Value>>;

fn chat_histories() -> &'static Mutex<ApiChatHistories> {
    static HISTORIES: OnceLock<Mutex<ApiChatHistories>> = OnceLock::new();
    HISTORIES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Deregisters the session however the turn ends, so the cancel registry
/// can't leak entries.
struct SessionGuard(Uuid);

impl Drop for SessionGuard {
    fn drop(&mut self) {
        finish_harness_session(&self.0);
    }
}

/// How an API turn ended.
pub enum ApiTurnEnd {
    /// Answered, failed or stopped: every event of the turn has been sent.
    Finished,
    /// Failover reached a local agent app: the caller runs the turn on the
    /// first of `targets` (the rest stand by should it fail) in a fresh
    /// session, with `recap` — the request and what the turn already did — as
    /// its prompt. The turn has sent no `TurnCompleted`.
    HandOff {
        targets: Vec<CliRoute>,
        recap: String,
    },
}

/// Runs one turn on `route`: a cloud model, or a local Ollama model over
/// Ollama's OpenAI-compatible endpoint. Every request builds its own curl
/// command, with the key in [`API_KEY_ENV`].
///
/// When a request fails, the same request goes to the next of `failover`
/// (empty when BYOR failover is off), and the rest of the turn stays there.
/// A failure of the whole account (no credit, a rejected key, the host
/// unreachable) also rules out that provider's other failover models; one
/// confined to the model (rate-limited, overloaded) doesn't. Each is tried
/// once; the turn fails only when none is left — except for a model that is
/// only busy (rate-limited, overloaded): with nothing left to switch to, the
/// turn waits and sends the same request again, so a free tier's per-minute
/// limit pauses the turn instead of ending it. The model that answered is
/// reported in the turn's usage, so the caller can make it the selected one.
///
/// When the next in `failover` is a local agent app (Claude Code, Codex),
/// the turn is handed back to the caller to run there ([`ApiTurnEnd::HandOff`]).
/// That app can't hand it back, so API models listed after it are left out.
///
/// There is no step limit: the turn runs until the model answers or the user
/// stops it.
#[allow(clippy::too_many_arguments)]
pub async fn run_api_stream(
    prompt: &str,
    route: ApiRoute,
    session_id: &Uuid,
    working_dir: &Path,
    path: &str,
    mcp_tools: &[McpToolSpec],
    tool_caller: Option<Arc<dyn McpToolCaller>>,
    failover: Vec<FailoverTarget>,
    mut on_event: impl FnMut(TurnEvent),
) -> std::io::Result<ApiTurnEnd> {
    register_harness_session(*session_id);
    let _session_guard = SessionGuard(*session_id);

    // Opens the exchange straight away, so the prompt and the Sending…
    // shimmer show while the first request is in flight.
    on_event(TurnEvent::SessionInit {
        session_id: session_id.to_string(),
        model: Some(route.model_id.clone()),
        cwd: Some(working_dir.to_string_lossy().into_owned()),
    });

    let mut route = route;
    let mut failover = failover.into_iter();
    // Accounts (providers, custom endpoints) that failed as a whole this turn.
    let mut failed_accounts: Vec<String> = Vec::new();

    let tools: Vec<McpToolSpec> = builtin_local_tool_specs()
        .into_iter()
        .chain(std::iter::once(search_conversation_tool_spec()))
        .chain(mcp_tools.iter().cloned())
        .collect();
    let tool_defs: Vec<Value> = tools.iter().map(McpToolSpec::to_ollama_tool_json).collect();

    // Rebuilt every turn, so its opening line names the model now in use —
    // the conversation may have started on another one.
    let system_for = |route: &ApiRoute| {
        json!({
            "role": "system",
            "content": ollama_tool_system_prompt(
                &tools,
                &format!(
                    "{} ({}) from {}",
                    route.model_name, route.model, route.provider_name
                ),
            ),
        })
    };
    let system = system_for(&route);
    let mut messages = load_history(session_id).unwrap_or_default();
    match messages.first_mut() {
        Some(first) if first.get("role").and_then(Value::as_str) == Some("system") => {
            *first = system;
        }
        _ => messages.insert(0, system),
    }
    // `/compact` (the slash command, or the agent footer's compact button):
    // this turn compacts the conversation instead of answering a prompt.
    if let Some(focus) = compact_instructions(prompt) {
        compact_on_request(
            &route,
            &mut messages,
            focus,
            session_id,
            working_dir,
            path,
            &mut on_event,
        )
        .await;
        return Ok(ApiTurnEnd::Finished);
    }
    messages.push(turn_user_message(
        session_id,
        format!(
            "Current working directory: {}\n\nUser request:\n{prompt}",
            working_dir.display()
        ),
    ));

    let mut model = RouteModel::of(&route);
    // What every request of this turn cost, at each model's listed price.
    let mut turn_cost_usd = 0.0;
    let mut plan = PlanTracker::default();
    // Set when the context is near full or a task just finished; acted on once
    // the round's tool calls all have their results, a clean point to compact.
    let mut compact_next = false;
    // Times this turn compacted an input the model refused as too long.
    let mut input_compactions = 0;
    // Waits in a row for a busy model, and the seconds they have taken.
    let mut busy_waits = 0;
    let mut busy_waited_secs = 0;
    loop {
        // Prompts sent while the turn was running are read here, between two
        // steps, where every tool call has its result.
        for prompt in take_steered_prompts(session_id) {
            messages.push(turn_user_message(
                session_id,
                format!("User request:\n{prompt}"),
            ));
        }
        // A local model's window is a fraction of a cloud model's: it is sent
        // this turn only, trimmed on a copy so the saved history stays whole.
        let local_view;
        let sent: &[Value] = if route.is_local() {
            let mut view = local_turn_messages(&messages);
            // Earlier turns are left out of this view: say where they are.
            if view.len() < messages.len() {
                if let (Some(pointer), Some(content)) = (
                    lookup_pointer(session_id),
                    view.first().and_then(|first| first["content"].as_str()),
                ) {
                    let content = format!("{content}\n\n{pointer}");
                    view[0]["content"] = Value::String(content);
                }
            }
            compact_old_tool_results(&mut view, tool_output_budget_chars(model.context_window));
            local_view = view;
            &local_view
        } else {
            compact_old_tool_results(&mut messages, tool_output_budget_chars(model.context_window));
            &messages
        };
        let request = if route.is_anthropic() {
            anthropic_wire::request_body(
                &route.model,
                anthropic_max_output(route.provider, &route.model),
                route.effort(),
                anthropic_adaptive_thinking(route.provider, &route.model),
                &openai_wire_messages(sent),
                &tool_defs,
            )
        } else {
            let mut request = json!({
                "model": route.model,
                "messages": openai_wire_messages(sent),
                "tools": tool_defs,
                "stream": true,
            });
            if route.is_local() {
                request["options"] = json!({ "num_ctx": LOCAL_NUM_CTX });
            }
            // The effort picked in the model menu, for a model that takes one.
            if let Some(effort) = route.effort() {
                request["reasoning_effort"] = json!(effort);
            }
            request
        };
        let request = request.to_string();

        // Today's count, for the Agents page (a free tier's daily allowance goes fast).
        failover_health::note_request(&route.model_id);
        let command = new_api_command(&route, working_dir, path);
        let accumulator = Arc::new(Mutex::new(ApiChatAccumulator::for_route(&route)));
        let parser_accumulator = Arc::clone(&accumulator);
        log::info!(
            "api_stream: request to {} ({}): {} messages, {} bytes",
            route.model_id,
            route.provider_name,
            sent.len(),
            request.len()
        );
        let requested_at = Instant::now();
        let status = run_jsonl_stream_cancellable(
            command,
            &request,
            harness_cancel_for(session_id),
            move |line| {
                parser_accumulator
                    .lock()
                    .map(|mut accumulator| accumulator.push_line(line))
                    .unwrap_or_default()
            },
            &mut on_event,
        )
        .await?;
        log::info!(
            "api_stream: {} answered after {:.1}s ({}, http {:?})",
            route.model_id,
            requested_at.elapsed().as_secs_f32(),
            status,
            accumulator.lock().ok().and_then(|accumulator| accumulator.http_status)
        );

        // Killed by a stop, not broken: no error banner for a stop the user
        // asked for.
        if harness_cancel_for(session_id).is_some_and(|cancel| cancel.is_cancelled()) {
            log::info!("api_stream: turn cancelled");
            return Ok(ApiTurnEnd::Finished);
        }

        let rate_limit_reset = accumulator
            .lock()
            .ok()
            .and_then(|accumulator| accumulator.rate_limit_reset_secs);
        let response = if status.success() {
            let finished = accumulator
                .lock()
                .map(|accumulator| (accumulator.http_status, accumulator.clone().finish()));
            match finished {
                Ok((_, Ok(response))) => Ok(response),
                Ok((http_status, Err(error))) => Err(request_failure(
                    &route,
                    http_status,
                    &error,
                    rate_limit_reset,
                )),
                Err(_) => Err(request_failure(
                    &route,
                    None,
                    "the response state became unavailable",
                    None,
                )),
            }
        } else {
            Err(curl_failure(&route, status))
        };
        let response = match response {
            Ok(response) => response,
            Err(failure) => {
                // Longer than the model takes (Z.ai's 1261): compact the input
                // in the background and retry on the same model, instead of
                // failing over to models that would refuse it just the same.
                if failure.too_long
                    && input_compactions < MAX_INPUT_COMPACTIONS
                    && !fails_fast(session_id)
                {
                    input_compactions += 1;
                    on_event(TurnEvent::Text {
                        text: format!(
                            "_The input is over {}'s max length — compacting it in the \
                             background…_",
                            route.model_name
                        ),
                    });
                    if let Some(parts) = compact_oversized_input(
                        &route,
                        &mut messages,
                        session_id,
                        working_dir,
                        path,
                    )
                    .await
                    {
                        save_history(session_id, &messages);
                        on_event(TurnEvent::Text {
                            text: format!(
                                "_Compacted the input into a summary ({parts} part{}); \
                                 continuing._",
                                if parts == 1 { "" } else { "s" }
                            ),
                        });
                        continue;
                    }
                }
                // The failover list's light for this row (and, for a failure
                // of the whole account, every row of that account).
                failover_health::record(
                    &route.model_id,
                    &route.account,
                    failure.health,
                    failure.scope == FailureScope::Provider,
                );
                // A limit that lasts: the model (or its account's free models) rests until it
                // lifts, so no turn or queued task spends a request finding that out again.
                if let Some(rest) = failure.rest {
                    failover_health::rest(
                        &route.model_id,
                        &route.account,
                        failover_health::unix_now() + rest.secs,
                        rest.cause,
                        rest.free_wide,
                    );
                }
                if failure.scope == FailureScope::Provider {
                    failed_accounts.push(route.account.clone());
                }
                let next = failover.by_ref().find(|next| match next {
                    FailoverTarget::Api(next) => {
                        !failed_accounts.contains(&next.account)
                            && failover_health::resting(&next.model_id, &next.account).is_none()
                    }
                    FailoverTarget::Cli(_) => true,
                });
                let next = match next {
                    // Nothing to switch to, but the model is only busy: wait
                    // and send the same request again.
                    None if failure.busy
                        && busy_waited_secs < MAX_BUSY_WAIT_SECS
                        && !fails_fast(session_id) =>
                    {
                        // The provider's own word on when the limit lifts,
                        // else a growing guess.
                        let wait = rate_limit_reset
                            .map(|secs| secs.min(MAX_HEADER_WAIT_SECS))
                            .unwrap_or(
                                BUSY_RETRY_WAITS[busy_waits.min(BUSY_RETRY_WAITS.len() - 1)],
                            );
                        if busy_waits == 0 {
                            on_event(TurnEvent::Text {
                                text: format!("_{} — waiting, then carrying on._", failure.reason),
                            });
                        }
                        log::info!(
                            "api_stream: {} busy ({}); retrying in {wait}s{}",
                            route.model_id,
                            failure.detail,
                            if rate_limit_reset.is_some() { " (from its headers)" } else { "" }
                        );
                        busy_waits += 1;
                        busy_waited_secs += wait;
                        if !wait_unless_cancelled(session_id, &failure.reason, wait).await {
                            return Ok(ApiTurnEnd::Finished);
                        }
                        continue;
                    }
                    None => {
                        emit_failed_turn(&mut on_event, failure.detail);
                        return Ok(ApiTurnEnd::Finished);
                    }
                    Some(FailoverTarget::Cli(app)) => {
                        on_event(TurnEvent::Text {
                            text: format!(
                                "{} — switching to {} on {}.",
                                failure.reason, app.model_name, app.app_name
                            ),
                        });
                        log::info!(
                            "api_stream: {} failed ({}); handing the turn to {}",
                            route.model_id,
                            failure.detail,
                            app.model_id
                        );
                        let targets = std::iter::once(app)
                            .chain(failover.filter_map(|next| match next {
                                FailoverTarget::Cli(app) => Some(app),
                                FailoverTarget::Api(_) => None,
                            }))
                            .collect();
                        return Ok(ApiTurnEnd::HandOff {
                            targets,
                            recap: match record_note(session_id) {
                                Some(note) => format!("{}\n\n{note}", cli_recap(prompt, &messages)),
                                None => cli_recap(prompt, &messages),
                            },
                        });
                    }
                    Some(FailoverTarget::Api(next)) => next,
                };
                // The failed request added nothing to `messages`, so the
                // next model gets exactly the same one.
                on_event(TurnEvent::Text {
                    text: format!(
                        "{} — switching to {} on {}.",
                        failure.reason, next.model_name, next.provider_name
                    ),
                });
                log::info!(
                    "api_stream: {} failed ({}); failing over to {}",
                    route.model_id,
                    failure.detail,
                    next.model_id
                );
                route = next;
                model = RouteModel::of(&route);
                messages[0] = system_for(&route);
                continue;
            }
        };
        failover_health::record(&route.model_id, &route.account, Health::Good, false);
        busy_waits = 0;
        busy_waited_secs = 0;
        if let Some((input_price, output_price)) = model.price {
            turn_cost_usd += (response.prompt_tokens as f64 * input_price
                + response.completion_tokens as f64 * output_price)
                / 1_000_000.0;
        }
        // Token counts are the last request's — they say how full the
        // context is — while the cost covers every request in the turn.
        let usage = TurnUsage {
            input_tokens: response.prompt_tokens,
            output_tokens: response.completion_tokens,
            model_id: Some(route.model_id.clone()),
            cost_usd: model.price.map(|_| turn_cost_usd),
            context_window: model.listed_window,
            ..Default::default()
        };

        // Near the model's window: compact before it fills and the provider
        // rejects the request. Measured on the real prompt-token count the
        // provider just reported, against the model's own window.
        if let Some(window) = model.listed_window {
            if response.prompt_tokens as f64 >= window as f64 * COMPACT_AT_FILL {
                compact_next = true;
            }
        }

        // Structured calls first; otherwise a call some models write as JSON
        // text in their answer.
        let (content, tool_calls) = if !response.tool_calls.is_empty() {
            (response.content, response.tool_calls)
        } else if let Some(call) = parse_text_tool_call(&response.content, &tools) {
            (
                String::new(),
                vec![ApiToolCall {
                    id: new_wire_call_id(),
                    name: call.name,
                    arguments: Ok(call.arguments),
                    extra_content: None,
                }],
            )
        } else {
            if !response.content.trim().is_empty() {
                on_event(TurnEvent::Text {
                    text: response.content.clone(),
                });
            }
            messages.push(json!({ "role": "assistant", "content": response.content }));
            save_history(session_id, &messages);
            // A prompt sent while the model was answering: the turn goes on
            // with it (it is read at the top of the loop).
            if !steering_finished(session_id) {
                continue;
            }
            on_event(TurnEvent::TurnCompleted {
                usage: Some(usage),
                is_error: false,
                error_message: None,
            });
            return Ok(ApiTurnEnd::Finished);
        };

        // What the model said before calling its tools ("Let me check the
        // file…") — shown, as the CLI harnesses show theirs.
        if !content.trim().is_empty() {
            on_event(TurnEvent::Text {
                text: content.clone(),
            });
        }
        messages.push(assistant_tool_call_message(&content, &tool_calls));

        for call in tool_calls {
            // The checklist is this call's whole display: no tool card.
            if call.name == BUILTIN_TODO_LIST {
                let entries = call
                    .arguments
                    .clone()
                    .and_then(|arguments| todo_list_entries(&arguments));
                let mut completed = Vec::new();
                let reply = match entries {
                    Ok(entries) => {
                        let updates = plan.updates(&entries);
                        completed = completed_ids(&updates);
                        // A finished step is a natural point to compact: the
                        // work it produced is done with.
                        if updates.iter().any(|update| {
                            matches!(update, PlanUpdate::Complete(ids) if !ids.is_empty())
                        }) {
                            compact_next = true;
                        }
                        for update in updates {
                            on_event(TurnEvent::PlanUpdated { update });
                        }
                        todo_list_reply(&entries)
                    }
                    Err(error) => error,
                };
                messages.push(todo_reply_message(
                    json!({
                        "role": "tool",
                        "tool_call_id": call.id,
                        "content": reply,
                    }),
                    &completed,
                ));
                continue;
            }
            // The card's id is ours: provider ids are only unique within one
            // response, and a card id must be unique in the conversation.
            let card_id = format!("api-tool-{}", Uuid::new_v4());
            on_event(TurnEvent::ToolCallStarted {
                call_id: card_id.clone(),
                name: call.name.clone(),
                input: call.arguments.clone().unwrap_or(Value::Null),
            });
            let result = match &call.arguments {
                Err(error) => Err(error.clone()),
                Ok(arguments) if call.name == SEARCH_CONVERSATION => {
                    lookup_conversation(session_id, arguments)
                }
                Ok(arguments) if is_builtin_local_tool(&call.name) => {
                    dispatch_builtin_tool_with_read_window(
                        &call.name,
                        arguments,
                        working_dir,
                        path,
                        model.read_window,
                        harness_cancel_for(session_id),
                    )
                    .await
                }
                Ok(arguments) => match &tool_caller {
                    Some(tool_caller) => tool_caller.call(&call.name, arguments.clone()).await,
                    None => Err(format!("no tool named '{}' is available", call.name)),
                },
            };
            let tool_content = match result {
                Ok(text) => {
                    on_event(TurnEvent::ToolCallResult {
                        call_id: card_id,
                        outcome: ToolCallOutcome::Success(json!({ "result": text })),
                    });
                    text
                }
                Err(error) => {
                    on_event(TurnEvent::ToolCallResult {
                        call_id: card_id,
                        outcome: ToolCallOutcome::Error(error.clone()),
                    });
                    error
                }
            };
            // What this result may add before the history reaches the tool-output
            // budget: a result that still fits stays whole, and one that would
            // push the request out of the window is saved whole to a file with
            // its head and tail left in place (so the exact text stays one
            // read away), instead of its middle being dropped for good.
            let used: usize = messages.iter().map(|message| message.to_string().len()).sum();
            let budget = tool_output_budget_chars(model.context_window)
                .saturating_sub(used)
                .max(model.read_window);
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call.id,
                "content": super::ollama_context::clip_with_spill(
                    session_id,
                    &call.name,
                    &tool_content,
                    budget,
                ),
            }));
        }
        // A stop raised while the tools ran ends the turn here. A rewind
        // raises one and then cuts the saved history back: what this stopped
        // round did must not be written over that.
        if harness_cancel_for(session_id).is_some_and(|cancel| cancel.is_cancelled()) {
            log::info!("api_stream: turn cancelled");
            return Ok(ApiTurnEnd::Finished);
        }
        // Every call has its result now, so the history is a valid
        // conversation to resume from — keep it, in case the turn ends here.
        save_history(session_id, &messages);

        if compact_next {
            compact_next = false;
            compact_conversation(&route, &mut messages, &plan, session_id, working_dir, path)
                .await;
        }
    }
}

/// The share of the model's window at which a run is compacted — summarized,
/// and the step-by-step chatter dropped — so one model working a long task
/// doesn't grow the request until the provider rejects it.
const COMPACT_AT_FILL: f64 = 0.90;

/// Summarizes the work so far and replaces the turn's accumulated steps with
/// that summary, on the same model. A failed summary request leaves the
/// history untouched (the run goes on, uncompacted) rather than ending the
/// turn. The summary is the model's, so the model carries forward what the
/// next step needs; the plan still to do is appended so it is never lost.
async fn compact_conversation(
    route: &ApiRoute,
    messages: &mut Vec<Value>,
    plan: &PlanTracker,
    session_id: &Uuid,
    working_dir: &Path,
    path: &str,
) {
    let Some(summary) =
        summarize_for_compaction(route, messages, session_id, working_dir, path).await
    else {
        return;
    };
    let summary = with_lookup_pointer(summary, session_id);
    apply_compaction(messages, &summary, &plan.remaining(), session_id);
    save_history(session_id, messages);
}

/// Asks the model to summarize the conversation for carrying into a fresh
/// context. Sends no tools, so the reply is prose; returns None (compaction
/// skipped) if the request fails or comes back empty.
async fn summarize_for_compaction(
    route: &ApiRoute,
    messages: &[Value],
    session_id: &Uuid,
    working_dir: &Path,
    path: &str,
) -> Option<String> {
    let mut summary_messages = without_turn_ids(messages);
    summary_messages.push(json!({ "role": "user", "content": SUMMARY_REQUEST }));
    let text = ask_once(route, summary_messages, session_id, working_dir, path)
        .await
        .ok()?;
    (!text.trim().is_empty()).then_some(text)
}

/// A compaction's summary, followed by where the rest of the conversation can be looked up.
fn with_lookup_pointer(summary: String, session_id: &Uuid) -> String {
    match lookup_pointer(session_id) {
        Some(pointer) => format!("{summary}\n\n{pointer}"),
        None => summary,
    }
}

/// What a compaction asks the model for.
const SUMMARY_REQUEST: &str = "Write down what is needed to carry on this task in a fresh \
    context, as working notes, not a narrative: the task itself, what is done and what is left, \
    and every exact file path, name, address, value and decision the next step relies on. Leave \
    out the story of how you got here, tool mechanics, and anything the next step does not need. \
    Reply with only the notes.";

/// A history's size in characters, as sent (a token is about four).
fn history_chars(messages: &[Value]) -> usize {
    messages.iter().map(|message| message.to_string().len()).sum()
}

/// The command a turn compacts the conversation with, as in Claude Code:
/// `/compact`, optionally followed by what the summary should focus on.
pub(crate) const COMPACT_COMMAND: &str = "/compact";

/// What to focus the summary on (empty for nothing in particular), when
/// `prompt` is the compact command.
fn compact_instructions(prompt: &str) -> Option<&str> {
    let rest = prompt.trim().strip_prefix(COMPACT_COMMAND)?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
}

/// Compacts the whole conversation on request, on the turn's model: it
/// summarises the conversation — half at a time when that is too long for
/// one request — and the model's history becomes that summary. The
/// conversation on screen is untouched.
async fn compact_on_request(
    route: &ApiRoute,
    messages: &mut Vec<Value>,
    focus: &str,
    session_id: &Uuid,
    working_dir: &Path,
    path: &str,
    on_event: &mut impl FnMut(TurnEvent),
) {
    if messages.len() < 2 {
        on_event(TurnEvent::Text {
            text: "Nothing to compact yet.".to_string(),
        });
        on_event(TurnEvent::TurnCompleted {
            usage: None,
            is_error: false,
            error_message: None,
        });
        return;
    }
    let before = history_chars(messages);
    on_event(TurnEvent::Text {
        text: format!("_Compacting the conversation on {}…_", route.model_name),
    });

    let mut request = without_turn_ids(messages);
    request.push(json!({
        "role": "user",
        "content": if focus.is_empty() {
            SUMMARY_REQUEST.to_string()
        } else {
            format!("{SUMMARY_REQUEST} Focus the summary on: {focus}")
        },
    }));
    let summary = match ask_once(route, request, session_id, working_dir, path).await {
        Ok(text) if !text.trim().is_empty() => Some((text, 1)),
        // Too long to summarise in one go: in halves, like an input the
        // model refused.
        Err(error) if is_too_long_error(&error) => {
            summarise_in_parts(
                route,
                &transcript_text(&messages[1..]),
                session_id,
                working_dir,
                path,
            )
            .await
        }
        Ok(_) | Err(_) => None,
    };
    let Some((summary, parts)) = summary else {
        emit_failed_turn(
            on_event,
            format!(
                "Couldn't compact the conversation: {} didn't return a summary.",
                route.model_name
            ),
        );
        return;
    };

    let system = messages[0].clone();
    *messages = vec![
        system,
        json!({
            "role": "user",
            "content": format!(
                "[Our conversation so far, compacted on request. Carry on from this \
                 summary.]\n\n{}",
                with_lookup_pointer(summary, session_id)
            ),
        }),
        json!({
            "role": "assistant",
            "content": "Understood — I'll carry on from this summary.",
        }),
    ];
    save_history(session_id, messages);
    let in_parts = if parts > 1 {
        format!(", summarised in {parts} parts")
    } else {
        String::new()
    };
    on_event(TurnEvent::Text {
        text: format!(
            "Compacted the conversation: about {} tokens of history are now a {}-token \
             summary{in_parts}.",
            before / 4,
            history_chars(messages) / 4
        ),
    });
    on_event(TurnEvent::TurnCompleted {
        usage: None,
        is_error: false,
        error_message: None,
    });
}

/// Sends one tools-free request to the turn's model, apart from the
/// conversation, and returns the reply's text, or the provider's error.
/// Nothing is shown to the user: it is for background work like summarising.
async fn ask_once(
    route: &ApiRoute,
    messages: Vec<Value>,
    session_id: &Uuid,
    working_dir: &Path,
    path: &str,
) -> Result<String, String> {
    let request = if route.is_anthropic() {
        anthropic_wire::request_body(
            &route.model,
            anthropic_max_output(route.provider, &route.model),
            route.effort(),
            false,
            &messages,
            &[],
        )
    } else {
        let mut request = json!({
            "model": route.model,
            "messages": messages,
            "stream": true,
        });
        if route.is_local() {
            request["options"] = json!({ "num_ctx": LOCAL_NUM_CTX });
        }
        request
    };
    let request = request.to_string();

    let command = new_api_command(route, working_dir, path);
    let accumulator = Arc::new(Mutex::new(ApiChatAccumulator::for_route(route)));
    let parser_accumulator = Arc::clone(&accumulator);
    let mut sink = |_event: TurnEvent| {};
    let status = run_jsonl_stream_cancellable(
        command,
        &request,
        harness_cancel_for(session_id),
        move |line| {
            parser_accumulator
                .lock()
                .map(|mut accumulator| accumulator.push_line(line))
                .unwrap_or_default()
        },
        &mut sink,
    )
    .await
    .map_err(|error| error.to_string())?;
    if !status.success() {
        return Err(curl_failure_message(&route.provider_name, status));
    }
    let accumulator = accumulator
        .lock()
        .map_err(|_| "the response state became unavailable".to_string())?
        .clone();
    accumulator.finish().map(|response| response.content)
}

/// How many times one turn compacts an input the model refused as too long
/// before failing over as before.
const MAX_INPUT_COMPACTIONS: usize = 2;
/// The most parts an over-long input is cut into for summarising.
const MAX_SUMMARY_PARTS: usize = 32;

/// Compacts a conversation the model refused as too long (Z.ai's 1261). All
/// of it, the latest request included, is summarised half at a time in
/// separate background requests — a half still too long is halved again —
/// and the history becomes the turn's own opening message carrying the
/// joined summary, so the turn keeps its ID. Returns how many parts were
/// summarised, or None if it couldn't be done (the caller then fails over).
async fn compact_oversized_input(
    route: &ApiRoute,
    messages: &mut Vec<Value>,
    session_id: &Uuid,
    working_dir: &Path,
    path: &str,
) -> Option<usize> {
    let last_user = messages
        .iter()
        .rposition(|message| message.get("role").and_then(Value::as_str) == Some("user"))?;
    let system = messages.first().cloned()?;
    let (summary, parts) = summarise_in_parts(
        route,
        &transcript_text(&messages[1..]),
        session_id,
        working_dir,
        path,
    )
    .await?;
    let mut opening = messages[last_user].clone();
    opening["content"] = Value::String(format!(
        "[This conversation, the latest request included, was longer than this model accepts, \
         so it was compacted into the summary below. Carry on the work from it, starting with \
         the latest request.]\n\n{summary}"
    ));
    *messages = vec![system, opening];
    Some(parts)
}

/// Summarises `text` half at a time in background requests — a half still
/// too long for the model is halved again, up to [`MAX_SUMMARY_PARTS`] — and
/// returns the parts' summaries joined, with how many parts there were.
async fn summarise_in_parts(
    route: &ApiRoute,
    text: &str,
    session_id: &Uuid,
    working_dir: &Path,
    path: &str,
) -> Option<(String, usize)> {
    let mut queue: VecDeque<String> = split_in_half(text).into();
    if queue.is_empty() {
        return None;
    }
    let mut parts = queue.len();
    let mut summaries = Vec::new();
    while let Some(part) = queue.pop_front() {
        match summarise_part(route, &part, session_id, working_dir, path).await {
            PartSummary::Done(summary) => summaries.push(summary),
            PartSummary::TooLong if parts < MAX_SUMMARY_PARTS => {
                let halves = split_in_half(&part);
                if halves.len() < 2 {
                    return None;
                }
                parts += halves.len() - 1;
                for half in halves.into_iter().rev() {
                    queue.push_front(half);
                }
            }
            PartSummary::TooLong | PartSummary::Failed => return None,
        }
    }
    let count = summaries.len();
    Some((summaries.join("\n\n"), count))
}

/// The outcome of summarising one part of an over-long input.
enum PartSummary {
    Done(String),
    /// Still too long for the model: halve it and try again.
    TooLong,
    Failed,
}

async fn summarise_part(
    route: &ApiRoute,
    part: &str,
    session_id: &Uuid,
    working_dir: &Path,
    path: &str,
) -> PartSummary {
    let request = vec![json!({
        "role": "user",
        "content": format!(
            "Summarise this part of a long conversation so the work can continue from the \
             summary alone. Keep everything needed to carry on: the user's instructions and \
             requests, exact file paths, names, values, code that matters, decisions and \
             findings. Leave out tool mechanics. Reply with only the summary.\n\n---\n\n{part}"
        ),
    })];
    match ask_once(route, request, session_id, working_dir, path).await {
        Ok(text) if !text.trim().is_empty() => PartSummary::Done(text),
        Err(error) if is_too_long_error(&error) => PartSummary::TooLong,
        Ok(_) | Err(_) => PartSummary::Failed,
    }
}

/// A chat history as plain text to summarise: each message as `role: text`,
/// with the tool calls an assistant made.
fn transcript_text(messages: &[Value]) -> String {
    messages
        .iter()
        .filter_map(|message| {
            let role = message.get("role")?.as_str()?;
            let mut text = message
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            for call in message
                .get("tool_calls")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let function = &call["function"];
                text.push_str(&format!(
                    "\n[called {} with {}]",
                    function["name"].as_str().unwrap_or("a tool"),
                    function["arguments"]
                ));
            }
            (!text.trim().is_empty()).then(|| format!("{role}: {text}"))
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `text` in two halves, cut at a paragraph or line break near the middle
/// when there is one, so a message isn't split mid-line. Empty halves are
/// left out.
fn split_in_half(text: &str) -> Vec<String> {
    let mid = text.floor_char_boundary(text.len() / 2);
    let cut = text[..mid]
        .rfind("\n\n")
        .or_else(|| text[..mid].rfind('\n'))
        .filter(|&at| at > mid / 2)
        .map_or(mid, |at| at + 1);
    let (first, second) = text.split_at(cut);
    [first, second]
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .map(str::to_string)
        .collect()
}

/// Replaces the turn's accumulated steps with `summary`: keeps the system
/// message and every earlier turn, drops everything after the current turn's
/// opening request (an earlier compaction's summary included — the new one
/// covers it), and appends the summary as the assistant's word. `remaining`
/// (the plan not yet done) is appended so compaction never loses the
/// checklist. Then a user message, stamped as part of this turn, tells the
/// model to carry on: a history ending on the model's own summary reads as a
/// finished answer, and models reply with text and no tool call — which ends
/// the turn. The chat history is the model's own; the conversation the user
/// sees is built from events separately, so this does not touch it.
fn apply_compaction(
    messages: &mut Vec<Value>,
    summary: &str,
    remaining: &[String],
    session_id: &Uuid,
) {
    let Some(last_user) = messages
        .iter()
        .rposition(|message| message.get("role").and_then(Value::as_str) == Some("user"))
    else {
        return;
    };
    let opening = messages[last_user]
        .get(TURN_ID_FIELD)
        .and_then(Value::as_str)
        .and_then(|turn_id| {
            messages.iter().position(|message| {
                message.get(TURN_ID_FIELD).and_then(Value::as_str) == Some(turn_id)
            })
        })
        .unwrap_or(last_user);
    messages.truncate(opening + 1);
    let mut content = summary.to_string();
    if !remaining.is_empty() {
        content.push_str("\n\nStill to do:");
        for item in remaining {
            content.push_str(&format!("\n- {item}"));
        }
    }
    messages.push(json!({ "role": "assistant", "content": content }));
    messages.push(turn_user_message(
        session_id,
        "[The context was compacted into the summary above to free up space; the task is not \
         finished. Carry on now from where the summary leaves off: take the next step with your \
         tools, and keep going until every step is done.]"
            .to_string(),
    ));
}

/// What the turn's current model sizes: its price, its window, and how much
/// of a file one read returns to it.
struct RouteModel {
    /// USD per million (input, output) tokens; `None` when not known.
    price: Option<(f64, f64)>,
    /// The window as listed, for the context meter.
    listed_window: Option<u64>,
    /// The window the conversation is sized against.
    context_window: u64,
    /// How much one `read_file` returns. A tool result is clipped to this
    /// and its header (anything bigger keeps head and tail).
    read_window: usize,
}

impl RouteModel {
    fn of(route: &ApiRoute) -> Self {
        if route.is_local() {
            // Free, and asked for a 16K window: a read takes about a quarter.
            return Self {
                price: Some((0.0, 0.0)),
                listed_window: Some(LOCAL_NUM_CTX),
                context_window: LOCAL_NUM_CTX,
                read_window: LOCAL_NUM_CTX as usize,
            };
        }
        let listed_window = model_context_window(route.provider, &route.model);
        let context_window = listed_window.unwrap_or(DEFAULT_CONTEXT_WINDOW);
        Self {
            price: model_price(route.provider, &route.model),
            listed_window,
            context_window,
            read_window: read_window_chars(context_window),
        }
    }
}

/// How many earlier exchanges a handed-off turn's recap carries.
const RECAP_EARLIER_EXCHANGES: usize = 3;

/// The prompt a local agent app takes a turn over with, in a session of its
/// own that has seen none of this conversation: the last few exchanges, the
/// request word for word, and what this turn already did — what the model
/// said, and each tool call with the start of its result.
fn cli_recap(prompt: &str, messages: &[Value]) -> String {
    let role = |message: &Value| message.get("role").and_then(Value::as_str).map(str::to_owned);
    let text = |message: &Value| {
        message
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let turn_start = messages
        .iter()
        .rposition(|message| role(message).as_deref() == Some("user"))
        .unwrap_or(messages.len());

    // Earlier exchanges: each request, with the last thing said in answer.
    let mut exchanges: Vec<(String, String)> = Vec::new();
    for message in &messages[..turn_start] {
        match role(message).as_deref() {
            Some("user") => {
                let request = text(message);
                // The runner's own wrapping of the request.
                let request = request
                    .split_once("User request:\n")
                    .map_or(request.as_str(), |(_, request)| request)
                    .to_owned();
                exchanges.push((request, String::new()));
            }
            Some("assistant") => {
                let said = text(message);
                if let Some(last) = exchanges.last_mut().filter(|_| !said.is_empty()) {
                    last.1 = said;
                }
            }
            _ => {}
        }
    }

    let mut recap = String::from(
        "You are taking over a request another model was working on in this terminal; it \
         stopped partway. Carry on from where it left off rather than starting over, and check \
         the current state of anything it changed.\n",
    );
    let earlier = &exchanges[exchanges.len().saturating_sub(RECAP_EARLIER_EXCHANGES)..];
    if !earlier.is_empty() {
        recap.push_str("\nEarlier in this conversation:\n");
        for (request, answer) in earlier {
            recap.push_str(&format!("- User: {}\n", recap_line(request, 600)));
            if !answer.is_empty() {
                recap.push_str(&format!("  Answer: {}\n", recap_line(answer, 1_200)));
            }
        }
    }
    recap.push_str(&format!("\nThe request:\n{prompt}\n\nWhat was already done for it:\n"));
    let mut done = 0;
    for message in messages.iter().skip(turn_start + 1) {
        match role(message).as_deref() {
            Some("assistant") => {
                let said = text(message);
                if !said.is_empty() {
                    recap.push_str(&format!("- Said: {}\n", recap_line(&said, 600)));
                    done += 1;
                }
                let calls = message
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                for call in calls {
                    let name = call["function"]["name"].as_str().unwrap_or("a tool");
                    let arguments = call["function"]["arguments"].as_str().unwrap_or_default();
                    recap.push_str(&format!("- Ran {name} {}\n", recap_line(arguments, 200)));
                    done += 1;
                }
            }
            Some("tool") => {
                recap.push_str(&format!("  Result: {}\n", recap_line(&text(message), 300)));
            }
            _ => {}
        }
    }
    if done == 0 {
        recap.push_str("Nothing yet.\n");
    }
    recap
}

/// `text` on one line, cut to `limit` characters.
fn recap_line(text: &str, limit: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= limit {
        return line;
    }
    let cut: String = line.chars().take(limit).collect();
    format!("{cut}…")
}

/// What a local model is sent: the system message, noting that earlier turns
/// are left out, and this turn's messages (from its user request on).
fn local_turn_messages(messages: &[Value]) -> Vec<Value> {
    let turn_start = messages
        .iter()
        .rposition(|message| message.get("role").and_then(Value::as_str) == Some("user"))
        .unwrap_or(0);
    let mut sent = Vec::new();
    if let Some(system) = messages
        .first()
        .filter(|first| first.get("role").and_then(Value::as_str) == Some("system"))
    {
        let mut system = system.clone();
        if turn_start > 1 {
            let content = system["content"].as_str().unwrap_or_default();
            system["content"] = Value::String(format!(
                "{content}\n\nThis conversation had earlier turns; they are left out here to \
                 fit your context window. Work from the request below."
            ));
        }
        sent.push(system);
    }
    sent.extend(messages[turn_start..].iter().cloned());
    sent
}

/// Swaps the content of the oldest long tool results for a one-line note
/// until the tool output still carried in full fits in `budget_chars` (the
/// very latest result always stays). Until then nothing is dropped: a model
/// that forgets what it read a few calls ago reads it again, and again. Each
/// request resends the whole conversation, so on a small model a few
/// whole-file reads would otherwise overflow its window. The result's message
/// stays (its `tool_call_id` must still answer the assistant's call); only its
/// text shrinks. The model can run the tool again if it needs the output back.
fn compact_old_tool_results(messages: &mut [Value], budget_chars: usize) {
    let full_length = |message: &Value| {
        if message.get("role").and_then(Value::as_str) != Some("tool") {
            return None;
        }
        let content = message.get("content").and_then(Value::as_str)?;
        (!content.starts_with(DROPPED_RESULT_PREFIX)).then(|| content.chars().count())
    };
    let mut total_chars: usize = messages.iter().filter_map(full_length).sum();
    let Some(latest) = messages
        .iter()
        .rposition(|message| message.get("role").and_then(Value::as_str) == Some("tool"))
    else {
        return;
    };
    for message in &mut messages[..latest] {
        if total_chars <= budget_chars {
            break;
        }
        let Some(length) = full_length(message) else {
            continue;
        };
        if length < STALE_RESULT_MIN_CHARS {
            continue;
        }
        message["content"] = Value::String(format!(
            "{DROPPED_RESULT_PREFIX} ({length} characters) was dropped to keep the conversation \
             small. Run the tool again if you need it.]"
        ));
        total_chars -= length;
    }
}

/// Where a session's history is saved between app runs.
fn history_path(session_id: &Uuid) -> std::path::PathBuf {
    krust_core::paths::state_dir()
        .join("api-chat-histories")
        .join(format!("{session_id}.json"))
}

/// A session's history: the in-memory copy, else the one saved to disk.
fn load_history(session_id: &Uuid) -> Option<Vec<Value>> {
    if let Some(messages) = chat_histories()
        .lock()
        .ok()
        .and_then(|histories| histories.get(session_id).cloned())
    {
        return Some(messages);
    }
    let saved = std::fs::read_to_string(history_path(session_id)).ok()?;
    serde_json::from_str(&saved).ok()
}

/// Keeps a session's history in memory and on disk. Only ever called when
/// every tool call in it has its result, so what is saved can be resumed.
fn save_history(session_id: &Uuid, messages: &[Value]) {
    if let Ok(mut histories) = chat_histories().lock() {
        histories.insert(*session_id, messages.to_vec());
    }
    let path = history_path(session_id);
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| {
            let json = serde_json::to_string(messages).map_err(std::io::Error::other)?;
            std::fs::write(&path, json)
        });
    if let Err(error) = written {
        log::warn!("api_stream: could not save the conversation history: {error}");
    }
}

/// Makes the model forget a turn the user deleted, by dropping it from this
/// session's saved history.
pub(crate) fn forget_turn(session_id: &Uuid, turn_id: &str) {
    let Some(mut messages) = load_history(session_id) else {
        return;
    };
    if remove_turn_from_messages(&mut messages, turn_id) {
        save_history(session_id, &messages);
    }
}

/// Makes the model forget a turn and every turn after it, for a rewind.
pub(crate) fn forget_from_turn(session_id: &Uuid, turn_id: &str) {
    let Some(mut messages) = load_history(session_id) else {
        return;
    };
    if truncate_from_turn(&mut messages, turn_id) {
        save_history(session_id, &messages);
    }
}

/// Makes the model forget everything after `todo_id` was ticked off in the
/// turn `turn_id`, for a rewind to that point. False when the saved history
/// has no such point (a compaction since has folded it into a summary).
pub(crate) fn forget_after_checkpoint(session_id: &Uuid, turn_id: &str, todo_id: &str) -> bool {
    let Some(mut messages) = load_history(session_id) else {
        return false;
    };
    if !truncate_after_checkpoint(&mut messages, turn_id, todo_id) {
        return false;
    }
    save_history(session_id, &messages);
    true
}

/// Why curl itself failed (as opposed to the provider answering with an
/// error, which arrives as a body and is reported from the parse).
fn curl_failure_message(provider: &str, status: ExitStatus) -> String {
    match status.code() {
        // An option this curl doesn't know: `--variable` and
        // `--expand-header` arrived in curl 8.3.
        Some(2) => format!(
            "Could not call {provider}: this machine's curl is too old (cloud models need curl \
             8.3 or newer)"
        ),
        Some(6) | Some(7) => {
            format!("Could not reach {provider} — check the internet connection")
        }
        Some(28) => format!("{provider} took too long to answer"),
        code => format!(
            "Could not reach {provider} (curl exited with {})",
            code.map_or_else(|| "a signal".to_string(), |code| code.to_string())
        ),
    }
}

/// Seconds to wait before each retry of a busy model; the last repeats.
const BUSY_RETRY_WAITS: [u64; 5] = [5, 10, 20, 30, 60];

/// How long one stall on a busy model may last before the turn gives up: long
/// enough for a per-minute limit, not for a daily quota that is used up.
const MAX_BUSY_WAIT_SECS: u64 = 30 * 60;

/// Sessions that give up at once on a busy model or an oversized request, instead of waiting or
/// compacting: the agent queue's runs. There the queue, not the turn, picks what happens next — it
/// hands the task to another model — so a rate-limited free tier holds up nothing.
fn fail_fast_sessions() -> &'static Mutex<HashSet<Uuid>> {
    static SESSIONS: OnceLock<Mutex<HashSet<Uuid>>> = OnceLock::new();
    SESSIONS.get_or_init(Default::default)
}

/// Marks `session_id` as one that fails fast (see [`fail_fast_sessions`]).
pub(crate) fn fail_fast(session_id: &Uuid) {
    if let Ok(mut sessions) = fail_fast_sessions().lock() {
        sessions.insert(*session_id);
    }
}

fn fails_fast(session_id: &Uuid) -> bool {
    fail_fast_sessions()
        .lock()
        .is_ok_and(|sessions| sessions.contains(session_id))
}

/// Turns waiting out a busy model: why, and when the wait ends. The agent's
/// status line reads it (see [`waiting_note`]) in place of "Thinking...".
fn busy_waits() -> &'static Mutex<HashMap<Uuid, (String, Instant)>> {
    static WAITS: OnceLock<Mutex<HashMap<Uuid, (String, Instant)>>> = OnceLock::new();
    WAITS.get_or_init(Default::default)
}

/// What the status line shows while a turn waits out a busy model, counting
/// down: "GLM-4.7 Flash is rate-limited — carrying on in 12s".
pub(crate) fn waiting_note(session_id: &Uuid) -> Option<String> {
    let waits = busy_waits().lock().ok()?;
    let (reason, until) = waits.get(session_id)?;
    let secs = until.saturating_duration_since(Instant::now()).as_secs() + 1;
    Some(format!("{reason} — carrying on in {secs}s"))
}

/// Clears a turn's waiting note however its wait ends.
struct WaitingNoteGuard(Uuid);

impl Drop for WaitingNoteGuard {
    fn drop(&mut self) {
        if let Ok(mut waits) = busy_waits().lock() {
            waits.remove(&self.0);
        }
    }
}

/// Waits `secs` seconds, or less if the user stops the turn, showing
/// `reason` and a countdown on the status line. Returns false when it was
/// stopped.
async fn wait_unless_cancelled(session_id: &Uuid, reason: &str, secs: u64) -> bool {
    let cancel = harness_cancel_for(session_id);
    let deadline = Instant::now() + Duration::from_secs(secs);
    if let Ok(mut waits) = busy_waits().lock() {
        waits.insert(*session_id, (reason.to_string(), deadline));
    }
    let _note = WaitingNoteGuard(*session_id);
    while Instant::now() < deadline {
        if cancel.as_ref().is_some_and(|cancel| cancel.is_cancelled()) {
            return false;
        }
        Timer::after(Duration::from_millis(250)).await;
    }
    !cancel.is_some_and(|cancel| cancel.is_cancelled())
}

/// Seconds until a rate limit lifts, from the headers curl printed after the
/// reply (see [`RATE_LIMIT_RESET_MARKER`]): `Retry-After` in seconds, a reset
/// duration like `1m2.5s` or `250ms`, or a reset time as a Unix timestamp in
/// seconds or milliseconds. The first that reads is used, at least 1s. Not
/// capped: a daily reset hours away is what rests the model (a wait for it is
/// capped where the runner waits, [`MAX_HEADER_WAIT_SECS`]).
fn rate_limit_reset_secs(headers: &str) -> Option<u64> {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis() as f64;
    let secs = headers.split('|').map(str::trim).find_map(|value| {
        if value.is_empty() {
            return None;
        }
        if let Ok(number) = value.parse::<f64>() {
            return Some(if number > 1e12 {
                (number - now_ms) / 1000.0
            } else if number > 1e9 {
                number - now_ms / 1000.0
            } else {
                number
            });
        }
        go_duration_secs(value)
    })?;
    Some(secs.ceil().max(1.0) as u64)
}

/// The longest the runner waits on a busy model's own reset time before giving up on it; a limit
/// that lasts longer rests the model instead (see [`lasting_limit`]).
const MAX_HEADER_WAIT_SECS: u64 = 15 * 60;

/// Seconds until a limit lifts, from the provider's own words: Groq's "Please try again in
/// 1m26.4s", Gemini's "Please retry in 23.4s", "retry after 30".
fn retry_in_secs(lower: &str) -> Option<u64> {
    ["try again in ", "retry in ", "retry after "]
        .iter()
        .find_map(|lead| {
            let start = lower.find(lead)? + lead.len();
            let token: String = lower[start..]
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != ',' && *c != ')' && *c != '"')
                .collect();
            let token = token.trim_end_matches('.');
            token
                .parse::<f64>()
                .ok()
                .or_else(|| go_duration_secs(token))
                .map(|secs| secs.ceil().max(1.0) as u64)
        })
}

/// Seconds until a daily allowance starts again when the provider doesn't say: midnight UTC
/// (OpenRouter, Groq, most), or for Gemini midnight Pacific, taken as 08:00 UTC so it is never
/// early.
fn secs_until_daily_reset(provider_id: &str) -> u64 {
    let offset = if provider_id == "gemini" { 8 * 3_600 } else { 0 };
    let into_day = (failover_health::unix_now() + 86_400 - offset) % 86_400;
    86_400 - into_day
}

/// A rate limit that lasts: why, how long until it lifts, and whether it is the account's free
/// allowance as a whole (OpenRouter's free models share 50 or 1,000 requests a day). From the
/// provider's message and the reset its headers named. `None` for a passing limit whose end
/// nobody named — the runner waits a little and sends the request again.
fn lasting_limit(route: &ApiRoute, lower: &str, reset_secs: Option<u64>) -> Option<Rested> {
    let daily = [
        "per day",
        "per-day",
        "perday",
        "per_day",
        "daily",
        "(rpd)",
        "(tpd)",
        "requests per day",
        "tokens per day",
    ]
    .iter()
    .any(|word| lower.contains(word));
    let free_wide = lower.contains("free-models-per-day");
    let secs = match (reset_secs.or_else(|| retry_in_secs(lower)), daily || free_wide) {
        (Some(secs), _) => secs,
        (None, true) => secs_until_daily_reset(route.provider.id),
        (None, false) => return None,
    };
    // A long reset is the day's allowance gone, however it was worded.
    let daily = daily || free_wide || secs > 60 * 60;
    Some(Rested {
        secs,
        free_wide,
        cause: if daily { "daily limit" } else { "rate limit" },
    })
}

/// How long a model (or its account's free models) rests after a lasting limit, and why.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Rested {
    secs: u64,
    free_wide: bool,
    cause: &'static str,
}

/// A Go-style duration ("1m2.5s", "59.56s", "250ms") in seconds.
fn go_duration_secs(text: &str) -> Option<f64> {
    let mut total = 0.0;
    let mut rest = text;
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let number: f64 = rest[..digits].parse().ok()?;
        rest = &rest[digits..];
        let unit = rest.find(|c: char| c.is_ascii_digit()).unwrap_or(rest.len());
        total += number
            * match &rest[..unit] {
                "h" => 3600.0,
                "m" => 60.0,
                "s" => 1.0,
                "ms" => 0.001,
                _ => return None,
            };
        rest = &rest[unit..];
    }
    Some(total)
}

/// How far a failed request's failure reaches, for failover.
#[derive(Clone, Copy, Debug, PartialEq)]
enum FailureScope {
    /// The account or the provider itself — no credit, a rejected key, the
    /// host unreachable. Its other models would fail the same way.
    Provider,
    /// This one model — rate-limited, overloaded, missing, or the
    /// conversation too long for it. Another model, even on the same
    /// provider, may answer.
    Model,
}

/// A failed request, as failover and the user see it.
struct RequestFailure {
    scope: FailureScope,
    /// The light it leaves on the failover row: red for a failure that will
    /// last, amber for a busy or flaky model.
    health: Health,
    /// What the user is told on switching: "Gemini Flash is overloaded".
    reason: String,
    /// The full error, for the banner when no model is left.
    detail: String,
    /// The request was longer than the model accepts (Z.ai's code 1261, a
    /// context-length error): compacting the input can rescue it.
    too_long: bool,
    /// The model is rate-limited or overloaded, which passes: the same
    /// request can be sent again after a wait.
    busy: bool,
    /// The model hit a limit that lasts (a daily cap, or a reset the provider
    /// named): it rests until then, and nothing sends it a request before.
    rest: Option<Rested>,
}

/// Whether a provider's error says the request was too long for the model:
/// Z.ai's "Prompt exceeds max length (code 1261)", or a context-length error.
fn is_too_long_error(error: &str) -> bool {
    let lower = error.to_lowercase();
    lower.contains("(code 1261)")
        || lower.contains("exceeds max length")
        || lower.contains("prompt is too long")
        || (lower.contains("context")
            && (lower.contains("length") || lower.contains("window") || lower.contains("too long")))
}

/// Classifies a request the provider answered with an error. `http_status`
/// is what curl reported; `error` the provider's own message; `reset_secs`
/// when its headers said the limit lifts.
fn request_failure(
    route: &ApiRoute,
    http_status: Option<u16>,
    error: &str,
    reset_secs: Option<u64>,
) -> RequestFailure {
    let provider = &route.provider_name;
    let model = &route.model_name;
    let lower = error.to_lowercase();
    // "Insufficient balance / credits / funds", OpenAI's `insufficient_quota`:
    // the account, not the model. (A 429 that only says "quota" is usually a
    // free tier's per-model limit, so it isn't counted here.)
    let out_of_credit = lower.contains("insufficient") || lower.contains("balance");
    let too_long = is_too_long_error(error);
    // A rate limit (a 429, or one worded as one) that lasts: a daily cap, or a reset named.
    let rate_limited = http_status == Some(429)
        || lower.contains("rate limit")
        || lower.contains("resource_exhausted")
        || lower.contains("quota exceeded");
    let rest = (rate_limited && !out_of_credit && !too_long)
        .then(|| lasting_limit(route, &lower, reset_secs))
        .flatten();
    let long_rest = rest.filter(|rest| rest.secs > MAX_HEADER_WAIT_SECS);
    let (scope, health, reason) = match http_status {
        Some(401 | 403) => (
            FailureScope::Provider,
            Health::Down,
            format!("{provider} rejected the key"),
        ),
        Some(402) => (
            FailureScope::Provider,
            Health::Down,
            format!("{provider} is out of credit"),
        ),
        _ if out_of_credit => (
            FailureScope::Provider,
            Health::Down,
            format!("{provider} is out of credit"),
        ),
        // Says nothing about the model's health.
        _ if too_long => (
            FailureScope::Model,
            Health::Unknown,
            format!("The conversation is too long for {model}"),
        ),
        // A limit that lasts: the model rests (red) until it lifts, and the user is told when.
        _ if long_rest.is_some() => {
            let rest = long_rest.unwrap_or(Rested {
                secs: 0,
                free_wide: false,
                cause: "rate limit",
            });
            let until = failover_health::until_text(failover_health::unix_now() + rest.secs);
            let reason = match (rest.free_wide, rest.cause) {
                (true, _) => {
                    format!("{provider}'s free models have used up today's requests — resting until {until}")
                }
                (false, "daily limit") => {
                    format!("{model} has used up its daily limit on {provider} — resting until {until}")
                }
                (false, _) => format!("{model} is rate-limited — resting until {until}"),
            };
            (FailureScope::Model, Health::Down, reason)
        }
        Some(429) => (
            FailureScope::Model,
            Health::Degraded,
            match rest {
                Some(rest) => format!(
                    "{model} is rate-limited for about {}",
                    failover_health::span_text(rest.secs)
                ),
                None => format!("{model} is rate-limited"),
            },
        ),
        Some(503 | 529) => (
            FailureScope::Model,
            Health::Degraded,
            format!("{model} is overloaded"),
        ),
        _ if lower.contains("overloaded") => (
            FailureScope::Model,
            Health::Degraded,
            format!("{model} is overloaded"),
        ),
        Some(404) => (
            FailureScope::Model,
            Health::Down,
            format!("{model} isn't available"),
        ),
        Some(500..=599) => (
            FailureScope::Model,
            Health::Degraded,
            format!("{model} had a server error"),
        ),
        _ => {
            let shown: String = error.chars().take(160).collect();
            (
                FailureScope::Model,
                Health::Down,
                format!("{model} failed ({shown})"),
            )
        }
    };
    // Busy, or failing for now: rate limits, overload, the provider's own
    // server and network errors ("Network error ... please try again later",
    // Z.ai's code 1234). These pass, so the same request is worth sending again.
    // A limit that lasts for hours isn't worth waiting out: fail over, or say so.
    let busy = !out_of_credit
        && !too_long
        && long_rest.is_none()
        && (matches!(http_status, Some(429 | 500..=599))
            || lower.contains("overloaded")
            || lower.contains("try again later")
            || lower.contains("(code 1234)"));
    RequestFailure {
        scope,
        health,
        reason,
        detail: format!("{provider}: {error}"),
        too_long,
        busy,
        rest,
    }
}

/// Classifies a request curl itself couldn't complete.
fn curl_failure(route: &ApiRoute, status: ExitStatus) -> RequestFailure {
    let provider = &route.provider_name;
    let (scope, health, reason) = match status.code() {
        Some(28) => (
            FailureScope::Model,
            Health::Degraded,
            format!("{} took too long to answer", route.model_name),
        ),
        Some(6) | Some(7) => (
            FailureScope::Provider,
            Health::Down,
            format!("{provider} can't be reached"),
        ),
        _ => (
            FailureScope::Provider,
            Health::Down,
            format!("{provider} couldn't be called"),
        ),
    };
    RequestFailure {
        scope,
        health,
        reason,
        detail: curl_failure_message(&route.provider_name, status),
        too_long: false,
        busy: false,
        rest: None,
    }
}

/// The assistant turn that made `tool_calls`, as the API expects it back:
/// each call carries its id, and its arguments as a JSON string.
fn assistant_tool_call_message(content: &str, tool_calls: &[ApiToolCall]) -> Value {
    json!({
        "role": "assistant",
        // Null rather than "" when the model said nothing: some providers
        // reject an empty string next to tool calls.
        "content": (!content.is_empty()).then_some(content),
        "tool_calls": tool_calls
            .iter()
            .map(|call| {
                let mut wire = json!({
                    "id": call.id,
                    "type": "function",
                    "function": {
                        "name": call.name,
                        "arguments": match &call.arguments {
                            Ok(arguments) => arguments.to_string(),
                            Err(_) => "{}".to_string(),
                        },
                    },
                });
                // Sent back exactly as it came (see `ApiToolCall::extra_content`).
                if let Some(extra) = &call.extra_content {
                    wire["extra_content"] = extra.clone();
                }
                wire
            })
            .collect::<Vec<_>>(),
    })
}

fn new_wire_call_id() -> String {
    format!("call_{}", Uuid::new_v4().simple())
}

#[derive(Clone, Debug)]
struct ApiToolCall {
    /// The provider's id for the call, echoed back on the tool result.
    id: String,
    name: String,
    /// The parsed arguments, or why they couldn't be parsed — reported to the
    /// model as the tool's error so it can correct itself.
    arguments: Result<Value, String>,
    /// Provider data attached to the call that must go back with it — Gemini
    /// 3's `{"google": {"thought_signature": …}}`, without which its next
    /// request fails ("Function call is missing a thought_signature").
    extra_content: Option<Value>,
}

struct ApiChatResult {
    content: String,
    tool_calls: Vec<ApiToolCall>,
    prompt_tokens: u64,
    completion_tokens: u64,
}

/// A tool call as its fragments arrive: a stream sends the id and name first
/// and the arguments as string pieces after.
#[derive(Clone, Debug, Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
    extra_content: Option<Value>,
}

/// Folds one response's server-sent events into the text, the reasoning
/// (emitted as it streams), and the tool calls.
#[derive(Clone, Debug, Default)]
struct ApiChatAccumulator {
    content: String,
    tool_calls: Vec<PartialToolCall>,
    finish_reason: Option<String>,
    /// `data: [DONE]` arrived.
    done: bool,
    /// At least one `data:` event arrived — a streamed reply, not an error body.
    saw_events: bool,
    /// Lines that weren't events: an error body, which some providers
    /// pretty-print over several lines.
    raw: String,
    error: Option<String>,
    prompt_tokens: u64,
    completion_tokens: u64,
    /// The HTTP status curl printed after the reply (see
    /// [`HTTP_STATUS_MARKER`]).
    http_status: Option<u16>,
    /// Seconds until a rate limit lifts, when the reply's headers said (see
    /// [`RATE_LIMIT_RESET_MARKER`]).
    rate_limit_reset_secs: Option<u64>,
    /// The reply is Anthropic's Messages API stream, not chat-completions
    /// chunks.
    anthropic: bool,
    /// Anthropic: which tool call each `tool_use` content block (by index)
    /// fills.
    anthropic_tool_blocks: HashMap<usize, usize>,
}

#[derive(Deserialize)]
struct Chunk {
    choices: Option<Vec<ChunkChoice>>,
    usage: Option<ChunkUsage>,
    error: Option<Value>,
}

#[derive(Deserialize)]
struct ChunkChoice {
    delta: Option<ChunkDelta>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ChunkDelta {
    content: Option<String>,
    /// Z.ai's (and DeepSeek-style) reasoning stream.
    reasoning_content: Option<String>,
    /// Groq's name for the same thing.
    reasoning: Option<String>,
    tool_calls: Option<Vec<ToolCallDelta>>,
}

#[derive(Deserialize)]
struct ToolCallDelta {
    index: Option<usize>,
    id: Option<String>,
    function: Option<FunctionDelta>,
    extra_content: Option<Value>,
}

#[derive(Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    /// A string fragment, per the spec — but Z.ai documents a whole object
    /// in places, so both are accepted.
    arguments: Option<Value>,
}

#[derive(Deserialize)]
struct ChunkUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
}

impl ApiChatAccumulator {
    /// An accumulator for a reply from `route`'s API.
    fn for_route(route: &ApiRoute) -> Self {
        Self {
            anthropic: route.is_anthropic(),
            ..Self::default()
        }
    }

    /// One Messages API event: text, thinking summaries and tool-call input
    /// arrive as deltas on numbered content blocks; usage at the start and
    /// end; `message_stop` ends a complete reply. Thinking is shown as it
    /// streams and not kept: later requests carry the turns' text and tool
    /// calls only.
    fn push_anthropic_event(&mut self, data: &str) -> Vec<TurnEvent> {
        let event: Value = match serde_json::from_str(data) {
            Ok(event) => event,
            Err(error) => {
                log::warn!("api_stream: unreadable event: {error}");
                return Vec::new();
            }
        };
        let index = event["index"].as_u64().unwrap_or_default() as usize;
        let mut events = Vec::new();
        match event["type"].as_str().unwrap_or_default() {
            "message_start" => {
                let usage = &event["message"]["usage"];
                let tokens = |key: &str| usage[key].as_u64().unwrap_or_default();
                // Cached input is still in the window the meter measures.
                self.prompt_tokens = tokens("input_tokens")
                    + tokens("cache_read_input_tokens")
                    + tokens("cache_creation_input_tokens");
                self.completion_tokens = tokens("output_tokens");
            }
            "content_block_start" => {
                let block = &event["content_block"];
                if block["type"].as_str() == Some("tool_use") {
                    self.tool_calls.push(PartialToolCall {
                        id: block["id"].as_str().unwrap_or_default().to_owned(),
                        name: block["name"].as_str().unwrap_or_default().to_owned(),
                        arguments: String::new(),
                        extra_content: None,
                    });
                    self.anthropic_tool_blocks
                        .insert(index, self.tool_calls.len() - 1);
                }
            }
            "content_block_delta" => {
                let delta = &event["delta"];
                match delta["type"].as_str().unwrap_or_default() {
                    "text_delta" => {
                        if let Some(text) = delta["text"].as_str() {
                            self.content.push_str(text);
                        }
                    }
                    "thinking_delta" => {
                        if let Some(text) = delta["thinking"].as_str().filter(|text| !text.is_empty())
                        {
                            events.push(TurnEvent::Thinking {
                                text: text.to_owned(),
                            });
                        }
                    }
                    "input_json_delta" => {
                        if let (Some(slot), Some(piece)) = (
                            self.anthropic_tool_blocks.get(&index),
                            delta["partial_json"].as_str(),
                        ) {
                            if let Some(call) = self.tool_calls.get_mut(*slot) {
                                call.arguments.push_str(piece);
                            }
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(reason) = event["delta"]["stop_reason"].as_str() {
                    self.finish_reason = Some(reason.to_owned());
                }
                if let Some(output) = event["usage"]["output_tokens"].as_u64() {
                    self.completion_tokens = output;
                }
            }
            "message_stop" => self.done = true,
            "error" => self.error = Some(error_text(&event["error"])),
            _ => {}
        }
        events
    }

    fn push_line(&mut self, line: &str) -> Vec<TurnEvent> {
        let line = line.trim();
        if line.is_empty() || line.starts_with(':') || line.starts_with("event:") {
            return Vec::new();
        }
        if let Some(code) = line.strip_prefix(HTTP_STATUS_MARKER) {
            self.http_status = code.trim().parse().ok();
            return Vec::new();
        }
        if let Some(headers) = line.strip_prefix(RATE_LIMIT_RESET_MARKER) {
            self.rate_limit_reset_secs = rate_limit_reset_secs(headers);
            return Vec::new();
        }
        let Some(data) = line.strip_prefix("data:") else {
            self.raw.push_str(line);
            self.raw.push('\n');
            return Vec::new();
        };
        self.saw_events = true;
        let data = data.trim();
        if self.anthropic {
            return self.push_anthropic_event(data);
        }
        if data == "[DONE]" {
            self.done = true;
            return Vec::new();
        }
        let chunk: Chunk = match serde_json::from_str(data) {
            Ok(chunk) => chunk,
            Err(error) => {
                log::warn!("api_stream: unreadable event: {error}");
                return Vec::new();
            }
        };
        if let Some(error) = chunk.error {
            self.error = Some(error_text(&error));
        }
        if let Some(usage) = chunk.usage {
            self.prompt_tokens = usage.prompt_tokens;
            self.completion_tokens = usage.completion_tokens;
        }
        let mut events = Vec::new();
        for choice in chunk.choices.unwrap_or_default() {
            if let Some(reason) = choice.finish_reason {
                self.finish_reason = Some(reason);
            }
            let Some(delta) = choice.delta else {
                continue;
            };
            if let Some(text) = delta.content {
                self.content.push_str(&text);
            }
            if let Some(thinking) = delta.reasoning_content.or(delta.reasoning) {
                if !thinking.is_empty() {
                    events.push(TurnEvent::Thinking { text: thinking });
                }
            }
            for fragment in delta.tool_calls.unwrap_or_default() {
                self.push_tool_call_fragment(fragment);
            }
        }
        events
    }

    fn push_tool_call_fragment(&mut self, fragment: ToolCallDelta) {
        // Without an index (Gemini sends each call whole), a fragment that
        // carries an id starts a new call and anything else continues the last.
        let slot = match fragment.index {
            Some(index) => index,
            None if fragment.id.is_some() || self.tool_calls.is_empty() => self.tool_calls.len(),
            None => self.tool_calls.len() - 1,
        };
        while self.tool_calls.len() <= slot {
            self.tool_calls.push(PartialToolCall::default());
        }
        let call = &mut self.tool_calls[slot];
        if let Some(id) = fragment.id.filter(|id| !id.is_empty()) {
            call.id = id;
        }
        if let Some(extra) = fragment.extra_content.filter(|extra| !extra.is_null()) {
            call.extra_content = Some(extra);
        }
        let Some(function) = fragment.function else {
            return;
        };
        if let Some(name) = function.name.filter(|name| !name.is_empty()) {
            call.name = name;
        }
        match function.arguments {
            Some(Value::String(piece)) => call.arguments.push_str(&piece),
            Some(Value::Null) | None => {}
            Some(whole) => call.arguments = whole.to_string(),
        }
    }

    fn finish(self) -> Result<ApiChatResult, String> {
        if let Some(error) = self.error {
            return Err(error);
        }
        if !self.saw_events {
            let raw = self.raw.trim();
            if raw.is_empty() {
                return Err("the provider returned an empty response".to_string());
            }
            return Err(error_from_body(raw).unwrap_or_else(|| {
                let shown: String = raw.chars().take(300).collect();
                format!("unexpected response: {shown}")
            }));
        }
        match self.finish_reason.as_deref() {
            Some("sensitive") => {
                return Err("the provider declined to answer (it flagged the content)".to_string());
            }
            Some("network_error") => {
                return Err("the provider hit a network error mid-answer".to_string());
            }
            // Anthropic's safety classifiers declined the request.
            Some("refusal") => {
                return Err("the model declined to answer this request".to_string());
            }
            Some("max_tokens") if self.content.trim().is_empty() && self.tool_calls.is_empty() => {
                return Err("the model reached its output limit before answering".to_string());
            }
            Some("length" | "model_context_window_exceeded")
                if self.content.trim().is_empty() && self.tool_calls.is_empty() =>
            {
                return Err("the conversation no longer fits the model's context window — \
                     start a new conversation"
                    .to_string());
            }
            _ => {}
        }
        if !self.done && self.finish_reason.is_none() {
            return Err("the response ended before it was complete".to_string());
        }
        let tool_calls = self
            .tool_calls
            .into_iter()
            .filter(|call| !call.name.is_empty())
            .map(|call| {
                let arguments = if call.arguments.trim().is_empty() {
                    Ok(Value::Object(serde_json::Map::new()))
                } else {
                    serde_json::from_str::<Value>(&call.arguments).map_err(|error| {
                        format!(
                            "the arguments for {} were not valid JSON ({error}); call it again \
                             with a JSON object",
                            call.name
                        )
                    })
                };
                ApiToolCall {
                    id: if call.id.is_empty() {
                        new_wire_call_id()
                    } else {
                        call.id
                    },
                    name: call.name,
                    arguments,
                    extra_content: call.extra_content,
                }
            })
            .collect();
        Ok(ApiChatResult {
            content: self.content,
            tool_calls,
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
        })
    }
}

/// The message in an error body. Providers disagree on the shape:
/// `{"error":{"message":…}}` (OpenAI, Groq, Z.ai), `[{"error":{…}}]`
/// (Gemini), or a bare `{"message":…}`.
fn error_from_body(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    let value = match value {
        Value::Array(items) => items.into_iter().next()?,
        other => other,
    };
    match value.get("error") {
        Some(error) => Some(error_text(error)),
        None => value
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

fn error_text(error: &Value) -> String {
    match error {
        Value::String(text) => text.clone(),
        Value::Object(_) => {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            match error.get("code").filter(|code| !code.is_null()) {
                Some(Value::String(code)) => format!("{message} (code {code})"),
                Some(code) => format!("{message} (code {code})"),
                None => message.to_string(),
            }
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
#[path = "api_stream_exec_tests.rs"]
mod tests;
