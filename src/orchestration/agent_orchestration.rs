//! Orchestration functions for agents with integrated state
//!
//! These functions work with agents that have tightly coupled components
//! (like ABK's Agent).
//!
//! This provides the orchestration logic extraction without forcing
//! architectural changes on the consuming agent.

use anyhow::{Context, Result};
use tokio_util::sync::CancellationToken;
use umf::GenerateResult;
use std::collections::HashMap;

use super::output::{OutputEvent, SharedSink};
use umf::chatml::count_tokens_for_text;

/// Tool execution result (re-export from tools module to avoid circular dependency)
#[derive(Debug, Clone)]
pub struct ToolExecutionResult {
    pub tool_call_id: String,
    pub tool_name: String,
    pub content: String,
    pub success: bool,
    /// Optional description (e.g., from bash "description" param)
    pub description: Option<String>,
}

/// Agent context trait - minimal interface needed for orchestration
/// 
/// Instead of 8 separate traits, we have ONE trait that agents implement
pub trait AgentContext {
    // Session state
    fn is_running(&self) -> bool;
    fn set_running(&mut self, running: bool);
    fn current_iteration(&self) -> u32;
    fn set_current_iteration(&mut self, iteration: u32);
    fn api_call_count(&self) -> u32;
    fn increment_api_call_count(&mut self);
    
    // Configuration
    fn max_history(&self) -> usize;
    fn max_tokens(&self) -> u32;
    fn max_retries(&self) -> u32;
    fn request_interval_seconds(&self) -> Option<u64>;
    /// Base delay in seconds for retry backoff (default: 1).
    fn retry_base_delay_seconds(&self) -> u64 {
        1
    }
    /// Retry strategy: "fixed", "exponential", or "linear" (default: "exponential").
    fn retry_strategy(&self) -> crate::config::RetryStrategy {
        crate::config::RetryStrategy::Exponential
    }

    /// Automatic session-compaction gate, called before each request build
    /// (opencode-derived, conservative v1). Default: disabled no-op — only
    /// the real agent overrides it. Implementations must be cheap when
    /// `[compaction].auto` is false and MUST be fail-open (log, never
    /// propagate — a failed optimization must not kill the user's turn).
    async fn maybe_auto_compact(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn enable_task_classification(&self) -> bool;
    fn streaming_enabled(&self) -> bool;
    
    // Chat management
    fn chat_formatter_mut(&mut self) -> &mut umf::chatml::ChatMLFormatter;
    fn count_tokens(&self) -> usize;
    fn validate_messages(&self) -> bool;
    fn to_openai_messages(&self) -> Vec<serde_json::Value>;
    
    // Provider interaction
    fn provider(&self) -> &dyn crate::provider::LlmProvider;
    fn provider_name(&self) -> String;
    fn default_model(&self) -> String;
    
    // LLM generation - agents implement this to call their provider appropriately
    async fn generate_with_provider(
        &mut self,
        tools: Option<Vec<umf::Tool>>,
        max_tokens: u32,
        streaming: bool,
    ) -> Result<GenerateResult>;
    
    // Tool execution
    async fn execute_tool_calls_structured(&mut self, tool_calls: Vec<umf::ToolCall>) 
        -> Result<Vec<ToolExecutionResult>>;
    fn generate_assistant_content_for_tools(&self, tool_calls: &[umf::ToolCall]) -> String;
    fn get_tool_schemas(&self) -> Vec<serde_json::Value>;
    
    // Lifecycle/templates
    async fn load_template(&self, name: &str) -> Result<String>;
    async fn render_template(&self, template: &str, variables: &[(String, String)]) -> Result<String>;
    
    // Logging
    fn log_workflow_iteration(&self, iteration: u32, context: Option<&str>) -> Result<()>;
    fn log_llm_interaction(&self, messages: &[serde_json::Value], response: &str, model: &str) -> Result<()>;
    fn log_llm_response(&self, response: &str, model: Option<&str>) -> Result<()>;
    fn log_error(&self, message: &str, context: Option<&str>) -> Result<()>;
    fn log_completion(&self, reason: &str) -> Result<()>;
    fn log_info(&self, message: &str);
    
    /// Tee-print: write raw message to both stdout and log file.
    /// Use for output that should be mirrored exactly to the log file.
    fn log_tee(&self, message: &str);
    
    // Error formatting
    async fn format_error(&self, error_type: &str, message: &str, context: &HashMap<String, serde_json::Value>) -> Result<String>;
    
    // Session management
    async fn create_workflow_checkpoint(&mut self, iteration: u32) -> Result<()>;
    fn should_checkpoint(&self) -> bool;
    async fn finalize_checkpoint_session(&mut self) -> Result<()>;
    
    // Classification state
    fn classification_done(&self) -> bool;
    fn set_classification_done(&mut self, done: bool);
    fn classified_task_type(&self) -> Option<String>;
    fn set_classified_task_type(&mut self, task_type: Option<String>);
    fn template_sent(&self) -> bool;
    fn set_template_sent(&mut self, sent: bool);
    fn initial_task_description(&self) -> &str;
    fn working_dir(&self) -> &std::path::Path;
    
    // Conversation turn management
    fn get_current_turn_id(&self) -> Option<&String>;
    fn start_conversation_turn(&mut self) -> String;
    fn end_conversation_turn(&mut self);
    
    // Output sink for structured events (TUI/CLI/log consumers)
    fn output_sink(&self) -> &SharedSink;

    // Optional channel to send incremental resume_info after each checkpoint.
    // Used by TUI to preserve session context when ESC cancels mid-workflow.
    // Returns a cloned sender to avoid borrow conflicts with &mut self methods.
    fn take_on_checkpoint_sender(&mut self) -> Option<tokio::sync::mpsc::UnboundedSender<Option<crate::resume::ResumeInfo>>>;

    /// Restore the checkpoint sender after a take (for reuse across workflow iterations).
    fn restore_on_checkpoint_sender(&mut self, sender: Option<tokio::sync::mpsc::UnboundedSender<Option<crate::resume::ResumeInfo>>>);

    /// Create a final checkpoint and return resume info for session continuity.
    /// Called by the orchestration layer to send incremental resume_info after
    /// each workflow iteration's checkpoint (for TUI ESC-cancel preservation).
    async fn create_final_checkpoint_and_get_resume_info(&mut self) -> Option<crate::resume::ResumeInfo>;

    // LLM helpers
    fn parse_response(&self, response: &str) -> (Option<String>, Option<String>, bool);
    fn extract_tool_calls(&self, response: &str) -> Result<Vec<umf::ToolCall>>;
}

/// Detect an anomalous no-op turn (nghr b29371e2).
///
/// The Content variant means NO tool calls by construction — so a
/// Content-shaped turn with EMPTY text produced neither visible content nor
/// actions. Two shapes hit this (both field-proven 2026-10-31):
///   - reasoning streamed but no tool-call deltas arrived (the model emitted
///     the call inside the reasoning block, or assembly lost it) — the turn
///     ends with clear tool intent and zero actions;
///   - a COMPLETELY EMPTY turn (no content, no reasoning — the model emitted
///     EOS immediately; degenerate, and it slips a reasoning-required
///     signature — the guard MUST NOT require reasoning).
/// Either shape completes the workflow with zero actions — the "workflow
/// completed without acting" class. Such a turn must never complete the
/// workflow silently: the caller retries once, then fails loud.
fn is_anomalous_noop_turn(text: &str, reasoning: &Option<String>) -> bool {
    let _ = reasoning; // deliberately ignored — see doc: the empty-turn shape has none
    text.trim().is_empty()
}

/// Run non-streaming workflow - reusable for any agent
pub async fn run_workflow<A: AgentContext>(agent: &mut A, max_iterations: u32, cancel_token: Option<CancellationToken>) -> Result<String> {
    if !agent.is_running() {
        return Ok("Agent session not started. Call start_session() first.".to_string());
    }

    // Ensure conversation turn exists
    if agent.get_current_turn_id().is_none() {
        let turn_id = agent.start_conversation_turn();
        agent.output_sink().emit(OutputEvent::Info {
            message: format!("🔑 Started conversation turn: {}", turn_id),
        });
        agent.log_info(&format!("🔑 Started conversation turn: {}", turn_id));
    }

    // Anomalous-turn retry budget (nghr b29371e2): one retry for a turn that
    // produced reasoning but neither content nor tool calls, then fail loud.
    let mut noop_retry_count: u32 = 0;

    for iteration in agent.current_iteration()..=max_iterations {
        // Check cancellation at the top of each iteration
        if let Some(ref token) = cancel_token {
            if token.is_cancelled() {
                return stop_session(agent, "Cancelled by user").await;
            }
        }
        agent.set_current_iteration(iteration);

        // Log iteration
        let context_tokens = agent.count_tokens();
        agent.log_workflow_iteration(iteration, Some(&format!("Context = {}", context_tokens)))?;

        // Checkpoint if enabled
        if agent.should_checkpoint() {
            if let Err(e) = agent.create_workflow_checkpoint(iteration).await {
                agent.log_error(&format!("Failed to create checkpoint: {}", e), None)?;
            }
            // Send incremental resume_info so TUI can preserve context on ESC cancel.
            // No-op when no channel is registered (non-TUI mode).
            send_checkpoint_resume_info(agent).await;
        }

        // Compaction gate (default-off; see [compaction] config) — runs
        // before the history trim so a compacted history is what gets
        // trimmed. Fail-open by contract: the override logs its own failures.
        let _ = agent.maybe_auto_compact().await;

        // Limit history — pin-aware: the leading system message AND a
        // compaction checkpoint wrapper directly behind it survive the trim
        // (plain limit_history would silently drop the wrapper). Lives in
        // crate::resume (feature-neutral) — no agent-module dependency.
        let max_history = agent.max_history();
        crate::resume::limit_history_keeping_checkpoint(
            agent.chat_formatter_mut(),
            max_history,
        );

        // Validate messages
        if !agent.validate_messages() {
            return Err(anyhow::anyhow!("Invalid message structure detected"));
        }

        // Log LLM interaction
        let messages = agent.to_openai_messages();
        agent.log_llm_interaction(&messages, "", &agent.default_model())?;

        // Request interval
        if let Some(interval) = agent.request_interval_seconds() {
            if interval > 0 {
                tokio::time::sleep(std::time::Duration::from_secs(interval)).await;
            }
        }

        // Generate with retry
        let response = generate_with_retry(agent).await?;

        // Process response
        match response {
            GenerateResult::ToolCalls { calls: tool_calls, content, reasoning } => {
                // Execute tools and continue loop
                handle_tool_calls(agent, tool_calls, content, reasoning, cancel_token.as_ref()).await?;
                // Per-turn budget reset (5f191266 §5a): the no-op retry
                // budget is PER-TURN, not per-workflow — a productive
                // ToolCalls turn re-arms it. The fatal specimens (one
                // recovered no-op early + one independent no-op anywhere
                // later in the SAME workflow) died on the workflow-lifetime
                // budget; each turn now gets its own. Fail-loud on two
                // CONSECUTIVE no-ops is unchanged.
                noop_retry_count = 0;
            }
            GenerateResult::Content { text: response_text, reasoning } => {
                // nghr b29371e2: a turn with reasoning but neither content nor
                // tool calls is anomalous (lost tool-call assembly or a stalled
                // model) — retry once before completing; a second occurrence
                // fails LOUD instead of the silent "Task completed".
                if is_anomalous_noop_turn(&response_text, &reasoning) {
                    if noop_retry_count == 0 {
                        noop_retry_count += 1;
                        let shape = if reasoning.as_ref().map(|r| !r.trim().is_empty()).unwrap_or(false) {
                            "reasoning without content or tool calls"
                        } else {
                            "completely empty turn (no content, no reasoning, no tool calls)"
                        };
                        agent.log_info(&format!(
                            "⚠️ Anomalous no-op turn: {} — retrying once (nghr b29371e2)",
                            shape
                        ));
                        // (b) Nudge on retry (5f191266 §5b): the bare
                        // `continue` re-asked the SAME history — a model
                        // stalled on this context stalled again (the elan
                        // fatal specimen: two reasoning-only turns). Inject
                        // a synthetic user turn naming the failure so the
                        // retry is not context-identical. Fail-loud
                        // PRESERVED: the second occurrence still errors
                        // below.
                        agent.chat_formatter_mut().add_user_message(
                            format!(
                                "[no-op guard] Your previous turn was anomalous: {}. Re-emit the tool call or the final answer now — an empty turn completes nothing (nghr b29371e2).",
                                shape
                            ),
                            None,
                        );
                        agent.log_info(
                            "⚠️ No-op guard: synthetic nudge injected — the retry is not context-identical",
                        );
                        continue;
                    }
                    let err = "Anomalous no-op turn repeated: content and tool calls both absent — failing loud instead of silent completion (nghr b29371e2)";
                    agent.log_error(err, None)?;
                    return Err(anyhow::anyhow!(err));
                }
                // LLM finished naturally - stop the loop.
                // streaming_enabled: false because we're inside the non-streaming
                // run_workflow; LlmResponse event IS needed here.
                handle_content_response(agent, response_text, reasoning, false).await?;
                return stop_session(agent, "Task completed").await;
            }
        }
    }

    stop_session(agent, &format!("Maximum iterations ({}) reached", max_iterations)).await
}

/// Run streaming workflow
pub async fn run_workflow_streaming<A: AgentContext>(agent: &mut A, max_iterations: u32, cancel_token: Option<CancellationToken>) -> Result<String> {
    if !agent.is_running() {
        return Ok("Agent session not started. Call start_session() first.".to_string());
    }

    if !agent.streaming_enabled() {
        return run_workflow(agent, max_iterations, cancel_token).await;
    }

    agent.output_sink().emit(OutputEvent::WorkflowStarted {
        task_description: agent.initial_task_description().to_string(),
    });
    agent.log_info("🚀 Starting TRUE unified streaming workflow");

    let mut stream_retry_count: u32 = 0;
    let max_stream_retries: u32 = 3; // Same as default max_retries

    // Anomalous-turn retry budget (nghr b29371e2): one retry for a turn that
    // produced reasoning but neither content nor tool calls, then fail loud.
    let mut noop_retry_count: u32 = 0;

    loop {
        // Check cancellation at the top of each loop iteration
        if let Some(ref token) = cancel_token {
            if token.is_cancelled() {
                return stop_session(agent, "Cancelled by user").await;
            }
        }

        // Checkpoint
        if agent.should_checkpoint() {
            if let Err(e) = agent.create_workflow_checkpoint(agent.current_iteration()).await {
                agent.log_error(&format!("Checkpoint failed: {}", e), None)?;
            }
            // Send incremental resume_info so TUI can preserve context on ESC cancel.
            // No-op when no channel is registered (non-TUI mode).
            send_checkpoint_resume_info(agent).await;
        }

        // Get tools
        let tools = get_tools_for_call(agent);

        // Log API call
        agent.increment_api_call_count();
        let tool_count = tools.as_ref().map(|t| t.len()).unwrap_or(0);
        let tool_tokens = tools.as_ref().map(|t| count_tool_tokens(t)).unwrap_or(0);
        let msg_tokens = agent.count_tokens();
        agent.output_sink().emit(OutputEvent::ApiCallStarted {
            call_number: agent.api_call_count(),
            model: agent.default_model(),
            tool_count,
            streaming: true,
            context_tokens: msg_tokens,
            tool_tokens,
        });
        agent.log_info(&format!(
            "🔥 API Call {} | Ctx={}(Msg={},Tool={}) | Streaming | Model: {} | Tools: {}",
            agent.api_call_count(),
            msg_tokens + tool_tokens,
            msg_tokens,
            tool_tokens,
            agent.default_model(),
            tool_count
        ));

        // Request interval throttle (same as non-streaming path)
        if let Some(interval) = agent.request_interval_seconds() {
            if interval > 0 {
                tokio::time::sleep(std::time::Duration::from_secs(interval)).await;
            }
        }

        // Make streaming API call
        let max_tokens = agent.max_tokens();
        match agent.generate_with_provider(tools, max_tokens, true).await {
            Ok(result) => {
                stream_retry_count = 0; // Reset on success
                agent.output_sink().emit(OutputEvent::Info {
                    message: "📡 Streaming API call completed successfully".to_string(),
                });
                agent.log_info("📡 Streaming API call completed successfully");
                
                // Increment iteration after successful API call
                agent.set_current_iteration(agent.current_iteration() + 1);
                
                // Check iteration limit
                if agent.current_iteration() > max_iterations {
                    return stop_session(agent, &format!("Maximum iterations ({}) reached", max_iterations)).await;
                }
                
                match result {
                    GenerateResult::ToolCalls { calls: tool_calls, content, reasoning } => {
                        // Execute tools and continue loop
                        handle_tool_calls(agent, tool_calls, content, reasoning, cancel_token.as_ref()).await?;
                        // Per-turn budget reset (5f191266 §5a) — same
                        // contract as the non-streaming path: a productive
                        // turn re-arms the no-op retry budget.
                        noop_retry_count = 0;
                        continue;
                    }
                    GenerateResult::Content { text: response_text, reasoning } => {
                        // nghr b29371e2: a turn with reasoning but neither
                        // content nor tool calls is anomalous (lost tool-call
                        // assembly or a stalled model) — retry once before
                        // completing; a second occurrence fails LOUD instead
                        // of the silent "Task completed" that made workflows
                        // finish without acting.
                        if is_anomalous_noop_turn(&response_text, &reasoning) {
                            if noop_retry_count == 0 {
                                noop_retry_count += 1;
                                let shape = if reasoning.as_ref().map(|r| !r.trim().is_empty()).unwrap_or(false) {
                                    "reasoning without content or tool calls"
                                } else {
                                    "completely empty turn (no content, no reasoning, no tool calls)"
                                };
                                agent.log_info(&format!(
                                    "⚠️ Anomalous no-op turn: {} — retrying once (nghr b29371e2)",
                                    shape
                                ));
                                // (b) Nudge on retry (5f191266 §5b) — same
                                // contract as the non-streaming path: the
                                // retry must not be context-identical.
                                agent.chat_formatter_mut().add_user_message(
                                    format!(
                                        "[no-op guard] Your previous turn was anomalous: {}. Re-emit the tool call or the final answer now — an empty turn completes nothing (nghr b29371e2).",
                                        shape
                                    ),
                                    None,
                                );
                                agent.log_info(
                                    "⚠️ No-op guard: synthetic nudge injected — the retry is not context-identical",
                                );
                                continue;
                            }
                            let err = "Anomalous no-op turn repeated: content and tool calls both absent — failing loud instead of silent completion (nghr b29371e2)";
                            agent.log_error(err, None)?;
                            return Err(anyhow::anyhow!(err));
                        }
                        // LLM finished naturally - stop the loop.
                        // streaming_enabled: true because we're inside run_workflow_streaming;
                        // pass true so handle_content_response skips the redundant
                        // LlmResponse event (the full text was already streamed
                        // chunk-by-chunk via StreamingChunk events in generate_with_provider).
                        handle_content_response(agent, response_text, reasoning, true).await?;
                        return stop_session(agent, "Task completed").await;
                    }
                }
            }
            Err(e) => {
                let err_msg = format!("{:#}", e);
                if err_msg.contains("Task completed") {
                    return stop_session(agent, &err_msg).await;
                } else if err_msg.contains("Maximum iterations") {
                    return stop_session(agent, &format!("Maximum iterations ({}) reached", max_iterations)).await;
                } else if crate::api_error::is_terminal_api_error(&*e) {
                    // fffe9141 F2: deterministic 4xx (400/401/403/404/422…) —
                    // the provider will repeat it identically; fail fast
                    // instead of burning identical retries.
                    agent.log_error(
                        &format!("LLM call failed (terminal 4xx): {} — not retrying", err_msg),
                        None,
                    )?;
                    return Err(e).context("Streaming workflow failed");
                } else {
                    // Retry on any other error (connection refused, timeout, rate limit,
                    // stream errors, etc.) — same behavior as the non-streaming path.
                    stream_retry_count += 1;
                    if stream_retry_count > max_stream_retries {
                        agent.log_error(&format!(
                            "Streaming failed after {} retries: {}",
                            max_stream_retries, err_msg
                        ), None)?;
                        return Err(anyhow::anyhow!(
                            "Streaming failed after {} retries: {}",
                            max_stream_retries, err_msg
                        )).context("Streaming workflow failed");
                    }
                    // Use configurable retry strategy — lifted to the
                    // rate-limit cooldown floor when the failure is a typed
                    // 429 (the birth-loss class fix, paydar f5218e68 §b).
                    let delay = retry_delay_for(
                        agent.retry_strategy(),
                        agent.retry_base_delay_seconds(),
                        crate::api_error::is_rate_limited(&*e),
                        stream_retry_count - 1,
                    );
                    agent.output_sink().emit(OutputEvent::Error {
                        message: format!("Streaming failed (retryable, attempt {}/{}): {} — retrying in {}s", stream_retry_count, max_stream_retries, err_msg, delay),
                        context: None,
                    });
                    agent.log_error(&format!(
                        "Streaming failed (retryable, attempt {}/{}): {} — retrying in {}s",
                        stream_retry_count, max_stream_retries, err_msg, delay
                    ), None)?;
                    tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                    continue;
                }
            }
        }
    }
}

/// Cooldown floor for rate-limited retries (the birth-loss class fix,
/// paydar f5218e68 §b): a 429 needs a cooldown, not the strategy's 1/2/4s
/// — an instant retry re-enters the provider client's own 4-attempt
/// Retry-After loop (60s default per attempt) and multiplies the burn.
/// 30s ≈ half the provider client's no-header default.
const RATE_LIMIT_COOLDOWN_FLOOR_SECS: u64 = 30;

/// Retry delay for an LLM-call failure: the configured strategy delay,
/// lifted to the rate-limit cooldown floor when the error chain carries a
/// typed 429. The floor is a FLOOR, not a cap — a strategy delay above it
/// passes through unchanged.
fn retry_delay_for(
    strategy: crate::config::RetryStrategy,
    base: u64,
    rate_limited: bool,
    attempt: u32,
) -> u64 {
    let delay = strategy.delay_secs(attempt, base);
    if rate_limited {
        delay.max(RATE_LIMIT_COOLDOWN_FLOOR_SECS)
    } else {
        delay
    }
}

/// Generate with retry logic
async fn generate_with_retry<A: AgentContext>(agent: &mut A) -> Result<GenerateResult> {
    let mut last_error = None;
    
    for attempt in 0..=agent.max_retries() {
        let tools = get_tools_for_call(agent);
        let max_tokens = agent.max_tokens();
        let streaming_enabled = agent.streaming_enabled();
        
        agent.increment_api_call_count();
        let tool_count = tools.as_ref().map(|t| t.len()).unwrap_or(0);
        let tool_tokens = tools.as_ref().map(|t| count_tool_tokens(t)).unwrap_or(0);
        let msg_tokens = agent.count_tokens();
        agent.output_sink().emit(OutputEvent::ApiCallStarted {
            call_number: agent.api_call_count(),
            model: agent.default_model(),
            tool_count,
            streaming: streaming_enabled,
            context_tokens: msg_tokens,
            tool_tokens,
        });
        agent.log_info(&format!(
            "🔥 API Call {} | Ctx={}(Msg={},Tool={}) | Iteration {} | Model: {} | Tools: {}",
            agent.api_call_count(),
            msg_tokens + tool_tokens,
            msg_tokens,
            tool_tokens,
            agent.current_iteration(),
            agent.default_model(),
            tool_count
        ));

        // Call the agent's generate method
        match agent.generate_with_provider(tools, max_tokens, streaming_enabled).await {
            Ok(result) => return Ok(result),
            Err(e) => {
                // fffe9141 F2: terminal 4xx fails fast — deterministic
                // provider errors stop masquerading as transient.
                if crate::api_error::is_terminal_api_error(&*e) {
                    return Err(e);
                }
                let rate_limited = crate::api_error::is_rate_limited(&*e);
                last_error = Some(e);
                if attempt < agent.max_retries() {
                    let delay = retry_delay_for(
                        agent.retry_strategy(),
                        agent.retry_base_delay_seconds(),
                        rate_limited,
                        attempt,
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                }
            }
        }
    }

    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("Unknown error")))
}

/// Handle tool calls - executes tools and returns Ok(()) 
async fn handle_tool_calls<A: AgentContext>(
    agent: &mut A, 
    tool_calls: Vec<umf::ToolCall>,
    content: Option<String>,
    reasoning: Option<String>,
    cancel_token: Option<&CancellationToken>,
) -> Result<()> {
    let tool_names: Vec<String> = tool_calls.iter().map(|tc| tc.function.name.clone()).collect();
    let hints: Vec<Option<String>> = tool_calls.iter().map(|tc| extract_hint(&tc.function.name, &tc.function.arguments)).collect();
    agent.output_sink().emit(OutputEvent::ToolsExecuting {
        tool_names: tool_names.clone(),
        hints,
    });
    agent.log_info(&format!(
        "🔧 Executing {} tools: [{}]",
        tool_names.len(),
        tool_names.join(", ")
    ));

    // Add assistant message - use provided content or generate placeholder
    let message_content = content.unwrap_or_else(|| agent.generate_assistant_content_for_tools(&tool_calls));
    
    if let Some(reasoning_content) = reasoning {
        agent.chat_formatter_mut().add_assistant_message_with_reasoning(
            message_content,
            reasoning_content,
            Some(tool_calls.clone()),
        );
    } else {
        agent.chat_formatter_mut().add_assistant_message_with_tool_calls(message_content, tool_calls.clone());
    }

    // Execute tools
    let results = agent.execute_tool_calls_structured(tool_calls).await?;

    // Emit per-tool completion events
    for result in &results {
        agent.output_sink().emit(OutputEvent::ToolCompleted {
            tool_name: result.tool_name.clone(),
            success: result.success,
            content: result.content.clone(),
            description: result.description.clone(),
        });
    }

    // Add tool messages to conversation history BEFORE checking cancellation.
    // This ensures that when ESC is pressed during a tool call (e.g. a file
    // write), the completed tool results are recorded in the conversation and
    // captured in the final checkpoint.  Without this, the checkpoint would
    // be missing the iteration that performed the tool call, causing a
    // silent desync between the on-disk state and the session context.
    for result in &results {
        agent.chat_formatter_mut().add_tool_message(
            result.content.clone(),
            result.tool_call_id.clone(),
            result.tool_name.clone(),
        );
    }

    // After tool messages are safely recorded, check if we were cancelled
    // during execution.  This allows ESC pressed during a long bash command
    // to take effect immediately after the tool returns (instead of waiting
    // for the next iteration), while still preserving the checkpoint.
    if let Some(token) = cancel_token {
        if token.is_cancelled() {
            return Err(anyhow::anyhow!("Cancelled by user"));
        }
    }

    // Log results
    let summary = results.iter()
        .map(|r| format!("Tool: {}\n{}: {}", r.tool_name, 
            if r.success { "Result" } else { "Error" }, r.content))
        .collect::<Vec<_>>()
        .join("\n\n");
    agent.log_info(&format!("Tool results: {}", summary));

    // Send classification template if classification just completed
    maybe_send_template(agent).await?;

    Ok(())
}

/// Send task-specific template after classification if not already sent
async fn maybe_send_template<A: AgentContext>(agent: &mut A) -> Result<()> {
    // Only send if classification is done and template hasn't been sent yet
    if !agent.classification_done() || agent.template_sent() {
        return Ok(());
    }

    if let Some(task_type) = agent.classified_task_type() {
        let template_name = format!("task/{}", task_type);
        
        // Try to load the task-specific template
        if let Ok(template) = agent.load_template(&template_name).await {
            let variables = vec![
                ("task_description".to_string(), agent.initial_task_description().to_string()),
                ("task_type".to_string(), task_type.clone()),
                ("working_dir".to_string(), agent.working_dir().display().to_string()),
            ];
            
            // Render and add to conversation
            if let Ok(content) = agent.render_template(&template, &variables).await {
                agent.output_sink().emit(OutputEvent::Info {
                    message: format!("📋 Sending task template for: {}", task_type),
                });
                agent.log_info(&format!("📋 Sending task template for: {}", task_type));
                agent.chat_formatter_mut().add_user_message(content, None);
                agent.set_template_sent(true);
            }
        }
    }

    Ok(())
}

/// Handle content response - LLM finished naturally, add message and stop.
/// Returns Ok(()) - the caller should stop the loop.
async fn handle_content_response<A: AgentContext>(agent: &mut A, response_text: String, reasoning: Option<String>, was_streamed: bool) -> Result<()> {
    // Emit the LLM response so sinks can display it — but ONLY when the response
    // was NOT already streamed chunk-by-chunk.  In streaming mode the full text
    // has already been emitted via StreamingChunk events in generate_with_provider(),
    // so emitting LlmResponse here would print it a second time.
    if !was_streamed {
        agent.output_sink().emit(OutputEvent::LlmResponse {
            text: response_text.clone(),
            model: agent.default_model(),
        });
    }

    // Structured log entry (always written to the log file).
    agent.log_llm_response(&response_text, Some(&agent.default_model()))?;

    // Store assistant message in conversation history (for checkpoints and context)
    if let Some(reasoning_content) = reasoning {
        agent.chat_formatter_mut().add_assistant_message_with_reasoning(
            response_text.clone(),
            reasoning_content,
            None,
        );
    } else {
        agent.chat_formatter_mut().add_assistant_message(response_text.clone(), None);
    }

    // LLM finished naturally - no error, just stop
    Ok(())
}

/// Stop session
async fn stop_session<A: AgentContext>(agent: &mut A, reason: &str) -> Result<String> {
    agent.set_running(false);
    
    // Save final checkpoint with all messages including last assistant response.
    // Note: create_workflow_checkpoint ignores the passed iteration parameter and
    // reads current_iteration from context directly.
    if agent.should_checkpoint() {
        if let Err(e) = agent.create_workflow_checkpoint(0).await {
            agent.log_error(&format!("Failed to create final checkpoint: {}", e), None)?;
        }
    }
    
    if let Some(turn_id) = agent.get_current_turn_id() {
        agent.output_sink().emit(OutputEvent::Info {
            message: format!("🔑 Ending conversation turn: {}", turn_id),
        });
        agent.log_info(&format!("🔑 Ending conversation turn: {}", turn_id));
    }
    agent.end_conversation_turn();
    
    agent.finalize_checkpoint_session().await?;
    agent.log_completion(reason)?;
    
    Ok(format!("Session completed: {}", reason))
}

/// Send incremental resume_info via the checkpoint channel (if registered).
/// No-op when no channel is set (non-TUI mode).
async fn send_checkpoint_resume_info<A: AgentContext>(agent: &mut A) {
    let tx = match agent.take_on_checkpoint_sender() {
        Some(tx) => tx,
        None => return,
    };
    let resume_info = agent.create_final_checkpoint_and_get_resume_info().await;
    let _ = tx.send(resume_info);
    // Restore the sender so subsequent iterations can also send resume_info.
    agent.restore_on_checkpoint_sender(Some(tx));
}

/// Count tokens consumed by tool definitions sent to the API.
pub(crate) fn count_tool_tokens(tools: &[umf::Tool]) -> usize {
    let json = serde_json::to_string(tools).unwrap_or_default();
    count_tokens_for_text(&json)
}

/// Get tools for current call (exclude classify_task if done)
fn get_tools_for_call<A: AgentContext>(agent: &A) -> Option<Vec<umf::Tool>> {
    let mut tools: Vec<_> = agent.get_tool_schemas()
        .into_iter()
        .map(|def| umf::Tool {
            r#type: "function".to_string(),
            function: umf::Function {
                name: def["function"]["name"].as_str().unwrap_or("").to_string(),
                description: def["function"]["description"].as_str().unwrap_or("").to_string(),
                parameters: def["function"]["parameters"].clone(),
            },
        })
        .collect();

    // Remove classify_task if classification is done (regardless of config)
    if agent.classification_done() {
        tools.retain(|t| t.function.name != "classify_task");
    }

    Some(tools)
}

/// Extract a short display hint from a tool call's JSON arguments.
///
/// - `read` / `edit` / `write` / `multiedit` → basename of `file_path`
/// - `bash` → `description` if present, else the command truncated to 60 chars
/// - everything else → `None`
fn extract_hint(name: &str, args_json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(args_json).ok()?;
    match name {
        "read" | "edit" | "write" | "multiedit" | "list" => {
            let raw = v.get("file_path")
                .or_else(|| v.get("filePath"))
                .or_else(|| v.get("path"))
                .and_then(|p| p.as_str())?;
            // Return just the last two path components to keep it short
            let parts: Vec<&str> = raw.trim_end_matches('/').rsplitn(3, '/').collect();
            Some(match parts.len() {
                1 => parts[0].to_string(),
                2 => format!("{}/{}", parts[1], parts[0]),
                _ => format!("…/{}/{}", parts[1], parts[0]),
            })
        }
        "bash" => {
            if let Some(desc) = v.get("description").and_then(|d| d.as_str()) {
                return Some(desc.to_string());
            }
            let cmd = v.get("command").and_then(|c| c.as_str())?;
            const MAX: usize = 60;
            if cmd.len() > MAX {
                Some(format!("{}…", &cmd[..MAX]))
            } else {
                Some(cmd.to_string())
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod noop_turn_tests {
    use super::is_anomalous_noop_turn;

    /// The b29371e2 failure signature (shape 1): reasoning present (with tool
    /// intent), content EMPTY, no tool calls — the turn that used to complete
    /// the workflow silently with zero actions.
    #[test]
    fn reasoning_with_empty_content_is_anomalous() {
        let reasoning = Some("Let me read my inbox with the canonical NO-argument form.".to_string());
        assert!(is_anomalous_noop_turn("", &reasoning));
        assert!(is_anomalous_noop_turn("   \n", &reasoning));
    }

    /// The b29371e2 failure signature (shape 2, field-proven 2026-10-31 on
    /// zobde's resumed session): a COMPLETELY EMPTY turn — no content, no
    /// reasoning, no tool calls. The model emitted EOS immediately. A
    /// reasoning-required signature MISSES this shape; the guard must not.
    #[test]
    fn completely_empty_turn_is_anomalous() {
        assert!(is_anomalous_noop_turn("", &None));
        assert!(is_anomalous_noop_turn("", &Some(String::new())));
        assert!(is_anomalous_noop_turn("   \n", &Some("  ".to_string())));
    }

    /// A turn with real content completes normally — never retried.
    #[test]
    fn content_turn_is_not_anomalous() {
        let reasoning = Some("thinking".to_string());
        assert!(!is_anomalous_noop_turn("Here is the answer.", &reasoning));
        assert!(!is_anomalous_noop_turn("Yes.", &None));
    }
}

#[cfg(test)]
mod retry_delay_tests {
    use super::{retry_delay_for, RATE_LIMIT_COOLDOWN_FLOOR_SECS};
    use crate::config::RetryStrategy;

    /// A rate-limited retry never rides the strategy's sub-floor delays —
    /// the 1/2/4s exponential ladder is an instant-retry shape that
    /// re-enters the provider's own Retry-After loop (the birth-loss
    /// class, paydar f5218e68 §b).
    #[test]
    fn rate_limited_delay_hits_the_cooldown_floor() {
        for strategy in [
            RetryStrategy::Fixed,
            RetryStrategy::Exponential,
            RetryStrategy::Linear,
        ] {
            for attempt in 0..3u32 {
                let d = retry_delay_for(strategy, 1, true, attempt);
                assert!(
                    d >= RATE_LIMIT_COOLDOWN_FLOOR_SECS,
                    "{strategy:?} attempt {attempt}: {d}s < floor"
                );
            }
        }
    }

    /// A non-rate-limited retry keeps the strategy delay EXACTLY — the
    /// floor must never widen the transient-error path.
    #[test]
    fn transient_delay_is_untouched() {
        assert_eq!(retry_delay_for(RetryStrategy::Exponential, 1, false, 0), 1);
        assert_eq!(retry_delay_for(RetryStrategy::Exponential, 1, false, 1), 2);
        assert_eq!(retry_delay_for(RetryStrategy::Exponential, 1, false, 2), 4);
        assert_eq!(retry_delay_for(RetryStrategy::Linear, 3, false, 2), 9);
    }

    /// A strategy delay ABOVE the floor passes through unchanged when
    /// rate-limited (the floor is a floor, not a cap).
    #[test]
    fn floor_is_a_floor_not_a_cap() {
        assert_eq!(retry_delay_for(RetryStrategy::Exponential, 60, true, 3), 480);
    }
}
