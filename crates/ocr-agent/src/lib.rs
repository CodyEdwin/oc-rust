//! Streaming tool-calling agent runtime for `ocr`.
//!
//! `AgentRuntime` wires together configuration, credentials, the provider
//! client, per-project memory, tools, lifecycle state and session persistence.
//! Each user turn streams assistant text/reasoning, executes tool calls under
//! the agent's permission policy, feeds results back to the model and repeats
//! until a final answer (or `max_steps`).

pub mod guard;
pub mod prompt;

use futures_util::StreamExt;
use ocr_auth::AuthStore;
use ocr_config::{discover_instructions, load_agents, AgentDef, Config, Paths};
use ocr_memory::MemoryStore;
use ocr_provider::{ChatRequest, ProviderClient, ProviderError, StreamEvent};
use ocr_session::{Message, Part, Session, SessionError, SessionStore, TokenTotals};
use ocr_tools::{Approver, ToolContext, ToolError, ToolRegistry};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::{mpsc, Mutex};

/// Default maximum model/tool steps in one user turn. Large enough for real multi-file
/// tasks; reaching the limit triggers a tool-free wrap-up summary instead of failing.
pub const DEFAULT_MAX_STEPS: usize = 10_000;
/// Maximum memory digest characters injected into each system prompt.
pub const MEMORY_DIGEST_CHARS: usize = 4_500;

/// Errors from configuring or running an agent turn.
#[derive(Debug, Error)]
pub enum AgentError {
    /// Workspace path could not be prepared.
    #[error("workspace error at {path}: {source}")]
    Workspace {
        /// Involved path.
        path: PathBuf,
        /// Underlying I/O failure.
        source: std::io::Error,
    },
    /// Data directory setup failed.
    #[error("storage error at {path}: {source}")]
    Storage {
        /// Involved path.
        path: PathBuf,
        /// Underlying I/O failure.
        source: std::io::Error,
    },
    /// Session persistence failure.
    #[error(transparent)]
    Session(#[from] SessionError),
    /// Provider/catalog/auth failure.
    #[error(transparent)]
    Provider(#[from] ProviderError),
    /// Memory store failure.
    #[error("memory error: {0}")]
    Memory(#[from] ocr_memory::MemoryError),
    /// Requested agent name is not available.
    #[error("unknown agent `{0}`; available: autopilot, plan, build, verify, debug, review, release, operate, general, explore (plus custom markdown agents)")]
    UnknownAgent(String),
    /// Prompt was empty and the session has no content.
    #[error("prompt is empty")]
    EmptyPrompt,
    /// Tool loop hit its step limit without a final answer.
    #[error("agent stopped after {0} steps without a final answer; raise max_steps or narrow the request")]
    MaxSteps(usize),
}

/// Events emitted by a running turn (consumed by CLI and TUI).
#[derive(Clone, Debug)]
pub enum AgentEvent {
    /// Visible assistant text delta.
    TextDelta(String),
    /// Reasoning delta.
    ReasoningDelta(String),
    /// A tool call is starting.
    ToolStart {
        /// Provider call id.
        call_id: String,
        /// Tool name.
        name: String,
        /// Parsed input (or raw string when parsing failed).
        input: Value,
    },
    /// A tool call finished (success or error).
    ToolEnd {
        /// Provider call id.
        call_id: String,
        /// Tool name.
        name: String,
        /// Output or error text.
        output: String,
        /// True when the call was denied or failed.
        is_error: bool,
    },
    /// Token usage for the step just completed.
    Usage(TokenTotals),
    /// A steering prompt submitted mid-turn became a user message.
    UserSteered {
        /// Persisted user message id.
        message_id: String,
        /// Prompt text that was appended, so a surface that echoed it optimistically
        /// can confirm its own panel instead of rendering a duplicate.
        text: String,
    },
    /// One model/tool step was persisted.
    StepFinished {
        /// 1-based step number.
        step: usize,
        /// Persisted assistant message id.
        message_id: String,
    },
    /// Final answer for the turn (persisted).
    TurnFinished {
        /// Persisted assistant message id.
        message_id: String,
        /// Provider finish reason.
        finish_reason: Option<String>,
    },
    /// Fatal runtime/provider error for this turn.
    Error(String),
}

/// Summary of a completed turn.
#[derive(Clone, Debug)]
pub struct TurnOutcome {
    /// Final assistant message id.
    pub assistant_message_id: String,
    /// Final visible answer text.
    pub text: String,
    /// Total tool calls across all steps.
    pub tool_calls: usize,
    /// Number of model steps.
    pub steps: usize,
    /// Token usage summed across steps.
    pub usage: TokenTotals,
    /// Finish reason of the final step.
    pub finish_reason: Option<String>,
    /// Steering prompts queued mid-turn that no step boundary consumed before the
    /// turn ended. The caller owns them: the TUI re-queues them as the next prompt
    /// so a nudge is never silently lost or applied to a later turn.
    pub pending_steers: Vec<String>,
}

/// Options for one [`AgentRuntime::run_turn`] call.
#[derive(Clone, Debug, Default)]
pub struct RunOptions {
    /// Agent name; empty selects the configured default (autopilot).
    pub agent: String,
    /// Explicit model reference; `None` reuses the session model or config default.
    pub model: Option<String>,
    /// Override permission auto-approval; `None` uses the agent's setting.
    pub auto_approve: Option<bool>,
    /// Maximum model/tool steps.
    pub max_steps: Option<usize>,
    /// Optional output token cap.
    pub max_tokens: Option<u32>,
    /// Optional sampling temperature.
    pub temperature: Option<f32>,
    /// Optional reasoning effort.
    pub reasoning_effort: Option<String>,
}

/// Fully wired runtime shared by `ocr run`, `ocr tui` and tests.
pub struct AgentRuntime {
    workspace: PathBuf,
    config: Arc<Config>,
    paths: Paths,
    provider: ProviderClient,
    session_store: SessionStore,
    memory: Arc<Mutex<MemoryStore>>,
    tools: ToolRegistry,
    agents: Vec<AgentDef>,
    http: reqwest::Client,
    /// Steering prompts submitted mid-turn (OpenCode `delivery: "steer"`).
    /// The TUI pushes here while a turn is streaming; the runtime drains it at
    /// the next step boundary and appends the text as a user message so the
    /// model sees it without the turn being cancelled.
    steering: Arc<std::sync::Mutex<SteeringInbox>>,
}

/// The mid-turn steering inbox.
///
/// `active` marks whether a turn is currently in flight. A nudge that arrives
/// when no turn is running is refused instead of parked, so it can never be
/// drained later by an unrelated turn (the caller sends it as a normal prompt).
#[derive(Default)]
struct SteeringInbox {
    /// True between the start and end of [`AgentRuntime::run_turn`].
    active: bool,
    /// Prompts waiting for the next step boundary of the active turn.
    queued: Vec<String>,
}

/// Clears `active` when a turn ends, including early `?` returns and panics, so
/// the inbox is never left open for a turn that is no longer running.
struct SteeringTurn {
    inbox: Arc<std::sync::Mutex<SteeringInbox>>,
}

impl SteeringTurn {
    /// Mark the inbox active and return the guard that clears it again.
    fn begin(inbox: Arc<std::sync::Mutex<SteeringInbox>>) -> Self {
        if let Ok(mut guard) = inbox.lock() {
            guard.active = true;
            guard.queued.clear();
        }
        Self { inbox }
    }

    /// Close the inbox now, so a nudge typed after the turn finished is refused
    /// (and therefore sent as a normal prompt by the caller) instead of being
    /// accepted into an inbox nobody will drain. Idempotent with `Drop`.
    fn end(&self) {
        if let Ok(mut inbox) = self.inbox.lock() {
            inbox.active = false;
        }
    }
}

impl Drop for SteeringTurn {
    fn drop(&mut self) {
        if let Ok(mut inbox) = self.inbox.lock() {
            inbox.active = false;
        }
    }
}

impl AgentRuntime {
    /// Build the runtime for `workspace`.
    pub fn new(
        workspace: impl AsRef<Path>,
        config: Config,
        paths: Paths,
        auth: Arc<Mutex<AuthStore>>,
        http: reqwest::Client,
    ) -> Result<Self, AgentError> {
        let requested = workspace.as_ref();
        let workspace = std::fs::canonicalize(requested).map_err(|source| AgentError::Workspace {
            path: requested.to_path_buf(),
            source,
        })?;
        paths.ensure_data_dirs().map_err(|source| AgentError::Storage {
            path: paths.data_dir.clone(),
            source,
        })?;
        let config = Arc::new(config);
        let mut store = MemoryStore::open(&workspace, &paths)?;
        // Sync lifecycle artifacts (`.ocr/lifecycle`, `.opencode/lifecycle`) into the
        // memory database before the first model call. The injected <ocr-memory> digest
        // reads lifecycle state straight from disk, so without this the digest could
        // list memories while `memory status`/`list` reported 0 until someone called
        // `memory(action=sync_lifecycle)` by hand (Cody Reichenbach's report,
        // 2027-01-01, ~/ocr_issues.md item 3). Best effort: a broken lifecycle dir
        // must never stop the runtime from opening.
        let _ = store.sync_lifecycle();
        let memory = Arc::new(Mutex::new(store));
        let provider = ProviderClient::new(http.clone(), auth, config.clone(), paths.clone());
        let session_store = SessionStore::new(&paths);
        let tools = ToolRegistry::builtin(memory.clone(), &paths);
        let agents = load_agents(&workspace, &paths, &config);
        Ok(Self {
            workspace,
            config,
            paths,
            provider,
            session_store,
            memory,
            tools,
            agents,
            http,
            steering: Arc::new(std::sync::Mutex::new(SteeringInbox::default())),
        })
    }

    /// Override the Go inference root (tests and self-hosted gateways).
    pub fn with_go_base(mut self, go_base: impl Into<String>) -> Self {
        self.provider = self.provider.with_go_base(go_base);
        self
    }

    /// Override provider retry count.
    pub fn with_max_retries(mut self, retries: usize) -> Self {
        self.provider = self.provider.with_max_retries(retries);
        self
    }

    /// Canonical workspace root.
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Configuration in use.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Data/config/cache paths.
    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    /// Provider client (catalog, streaming, usage).
    pub fn provider(&self) -> &ProviderClient {
        &self.provider
    }

    /// Session store.
    pub fn session_store(&self) -> &SessionStore {
        &self.session_store
    }

    /// Shared per-project memory store.
    pub fn memory(&self) -> Arc<Mutex<MemoryStore>> {
        self.memory.clone()
    }

    /// Queue a steering prompt for the in-flight turn (OpenCode `delivery: "steer"`).
    ///
    /// The runtime drains the queue at the next model-step boundary and appends the
    /// text as a user message, so the assistant sees it during the same turn instead
    /// of waiting for the turn to finish. Returns `true` when the prompt was
    /// accepted for steering; `false` means no turn is running, so the caller must
    /// send it as a normal prompt (a refused nudge is never parked for later).
    pub fn steer(&self, prompt: &str) -> bool {
        let trimmed = prompt.trim();
        if trimmed.is_empty() {
            return false;
        }
        let Ok(mut inbox) = self.steering.lock() else {
            return false;
        };
        if !inbox.active {
            return false;
        }
        inbox.queued.push(trimmed.to_string());
        true
    }

    /// Take everything queued for steering and clear the queue.
    pub fn take_steering(&self) -> Vec<String> {
        match self.steering.lock() {
            Ok(mut inbox) => std::mem::take(&mut inbox.queued),
            Err(_) => Vec::new(),
        }
    }

    /// Shared HTTP client.
    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// Loaded built-in and markdown agents.
    pub fn agents(&self) -> &[AgentDef] {
        &self.agents
    }

    /// Resolve an agent definition (empty name -> configured default).
    pub fn resolve_agent(&self, name: &str) -> Result<&AgentDef, AgentError> {
        let wanted = if name.trim().is_empty() {
            self.config.selected_agent()
        } else {
            name.trim().to_string()
        };
        self.agents
            .iter()
            .find(|agent| agent.name == wanted)
            .ok_or(AgentError::UnknownAgent(wanted))
    }

    /// Create a new persisted session.
    pub fn create_session(&self, agent: &str, model: Option<&str>) -> Result<Session, AgentError> {
        let agent_def = self.resolve_agent(agent)?;
        let reference = model
            .filter(|m| !m.trim().is_empty())
            .map(str::to_string)
            .or_else(|| agent_def.model.clone())
            .unwrap_or_else(|| self.config.selected_model());
        Ok(self
            .session_store
            .create(&self.workspace, Some(&reference), &agent_def.name)?)
    }

    /// Load a session by id.
    pub fn load_session(&self, id: &str) -> Result<Session, AgentError> {
        Ok(self.session_store.load(id)?)
    }

    /// Current memory + lifecycle digest.
    pub async fn memory_digest(&self, session_id: &str) -> Result<String, AgentError> {
        let mut memory = self.memory.lock().await;
        Ok(memory.digest(MEMORY_DIGEST_CHARS, Some(session_id))?)
    }

    /// Summarise the earlier conversation and keep the recent tail (`/compact`).
    ///
    /// One tool-free model call over the *fitted* transcript writes a checkpoint
    /// summary of what was asked, what was decided and what is still open. The
    /// transcript is then rewritten as that checkpoint **followed by the recent
    /// messages, verbatim** — the same shape as upstream OpenCode's compaction,
    /// which keeps a `keep` tail so the work in flight survives. Only the turns
    /// the summary actually replaces are pruned.
    ///
    /// Replacing the whole transcript with the note (what this used to do) made
    /// `/compact` look like it threw the conversation away: the request being
    /// worked on, the last tool results and the answer in progress all vanished
    /// into a prose gist. Keeping the tail is the difference between compacting
    /// and deleting.
    ///
    /// The pre-compaction transcript stays on disk as `<id>.jsonl.bak` (see
    /// [`ocr_session::SessionStore::replace_messages`]) so nothing is lost.
    ///
    /// Returns the new summary message.
    pub async fn compact_session(
        &self,
        session: &mut Session,
        options: RunOptions,
    ) -> Result<Message, AgentError> {
        if session.messages.is_empty() {
            return Err(AgentError::EmptyPrompt);
        }
        let agent = self.resolve_agent(&options.agent)?.clone();
        let reference = options
            .model
            .as_deref()
            .filter(|m| !m.trim().is_empty())
            .map(|m| m.to_string())
            .or_else(|| session.meta.model.clone().filter(|m| !m.trim().is_empty()))
            .or_else(|| agent.model.clone().filter(|m| !m.trim().is_empty()))
            .unwrap_or_else(|| self.config.selected_model());
        let model = self.provider.resolve_model(&reference, false).await?;
        // The transcript is fitted to the same budget a normal step uses, so a
        // conversation too large for one request still compacts instead of failing.
        let transcript = prompt::fit_transcript(
            prompt::transcript_messages(session),
            prompt::transcript_budget(&model),
        );
        let mut messages = transcript;
        messages.push(ocr_provider::ProviderMessage::user(prompt::COMPACT_INSTRUCTION));
        let request = ChatRequest {
            model: model.clone(),
            session_id: session.meta.id.clone(),
            system: prompt::compact_system_prompt(&self.config),
            messages,
            // No tools: the summary is prose, and offering tools invites another
            // tool loop on a request that is meant to end immediately.
            tools: Vec::new(),
            max_tokens: options.max_tokens,
            temperature: options.temperature,
            reasoning_effort: options.reasoning_effort.clone(),
        };
        let mut stream = self.provider.stream(request).await?;
        let mut summary = String::new();
        let mut usage: Option<TokenTotals> = None;
        while let Some(item) = stream.next().await {
            match item? {
                StreamEvent::TextDelta(delta) => summary.push_str(&delta),
                StreamEvent::Usage(u) => {
                    usage = Some(TokenTotals {
                        input_tokens: u.input_tokens,
                        output_tokens: u.output_tokens,
                        cache_read_tokens: u.cache_read_tokens,
                        cache_write_tokens: u.cache_write_tokens,
                    });
                }
                _ => {}
            }
        }
        let summary = summary.trim().to_string();
        if summary.is_empty() {
            return Err(AgentError::Provider(ocr_provider::ProviderError::Stream(
                "compaction produced an empty summary".into(),
            )));
        }
        // The note is recorded as a USER message, not an assistant one.
        //
        // This is deliberate: the compacted transcript must be a valid
        // conversation for every provider we speak to. Anthropic Messages
        // requires the first message to have role `user`; OpenAI and Gemini
        // tolerate a leading assistant turn but treat it as an odd shape (the
        // model reads a summary as if it had written it and tried to continue
        // its own sentence). Recording the checkpoint as the operator's brief
        // makes the shape unambiguous everywhere: the checkpoint first, then
        // the retained tail of the real conversation.
        let mut message = Message::user(prompt::compaction_message(&summary));
        // Provenance: record which model wrote the note, so a later transcript read
        // can tell the handoff note came from a specific model rather than the operator.
        message.model = Some(model.id.clone());
        message.provider = Some(model.provider.clone());
        message.usage = usage;

        // Keep the recent tail verbatim, the way upstream OpenCode's compaction
        // keeps a `keep` tail (15 000 tokens by default): the checkpoint
        // summarises the older history, and the newest exchange stays word for
        // word so the request in flight, its tool results and the answer being
        // written are still there. Replacing the whole transcript with the note
        // alone (what this used to do) is what made `/compact` read as if it had
        // thrown the conversation away.
        let tail = prompt::compaction_tail(
            &session.messages,
            prompt::compaction_tail_budget(&model, prompt::compaction_chars(&session.messages)),
        );
        let mut compacted = Vec::with_capacity(1 + tail.len());
        compacted.push(message.clone());
        compacted.extend(tail);
        self.session_store.replace_messages(session, compacted)?;
        Ok(message)
    }

    /// Ask the model to name this conversation (`/title` with no argument).
    ///
    /// One tool-free model call, exactly like [`Self::compact_session`]: the
    /// fitted transcript is sent with a short "give me a title" instruction and
    /// the reply is reduced to a single safe title line. Nothing is written
    /// here — the caller decides whether to persist it, so a failed or silly
    /// reply can never rename a session on its own.
    ///
    /// Only the *most recent* transcript window is sent, because a title
    /// describes the conversation's subject and does not need the whole
    /// history re-billed (the same fitted budget a normal step uses).
    pub async fn generate_title(&self, session: &Session, options: RunOptions) -> Result<String, AgentError> {
        if session.messages.is_empty() {
            return Err(AgentError::EmptyPrompt);
        }
        let agent = self.resolve_agent(&options.agent)?.clone();
        let reference = options
            .model
            .as_deref()
            .filter(|m| !m.trim().is_empty())
            .map(|m| m.to_string())
            .or_else(|| session.meta.model.clone().filter(|m| !m.trim().is_empty()))
            .or_else(|| agent.model.clone().filter(|m| !m.trim().is_empty()))
            .unwrap_or_else(|| self.config.selected_model());
        let model = self.provider.resolve_model(&reference, false).await?;
        let mut messages = prompt::fit_transcript(
            prompt::transcript_messages(session),
            prompt::transcript_budget(&model),
        );
        messages.push(ocr_provider::ProviderMessage::user(prompt::TITLE_INSTRUCTION));
        let request = ChatRequest {
            model,
            session_id: session.meta.id.clone(),
            system: prompt::title_system_prompt(&self.config),
            messages,
            // No tools: a title is one line of prose, and offering tools invites
            // a tool loop on a request that should end immediately.
            tools: Vec::new(),
            max_tokens: options.max_tokens,
            temperature: options.temperature,
            reasoning_effort: options.reasoning_effort.clone(),
        };
        let mut stream = self.provider.stream(request).await?;
        let mut raw = String::new();
        while let Some(item) = stream.next().await {
            if let StreamEvent::TextDelta(delta) = item? {
                raw.push_str(&delta);
            }
        }
        let title = prompt::sanitise_generated_title(&raw);
        if title.is_empty() {
            return Err(AgentError::Provider(ocr_provider::ProviderError::Stream(
                "the model returned no usable title".into(),
            )));
        }
        Ok(title)
    }

    /// Execute one user turn: append the prompt, stream model output, run tools
    /// and persist each step. Progress is emitted on `events`.
    ///
    /// Wraps [`Self::run_turn_inner`] so steering prompts that arrived after the
    /// final step boundary are always drained: they are returned in
    /// [`TurnOutcome::pending_steers`] instead of sitting in the inbox and being
    /// applied to whatever turn runs next.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_turn(
        &self,
        session: &mut Session,
        prompt: &str,
        options: RunOptions,
        approver: Arc<dyn Approver>,
        events: mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<TurnOutcome, AgentError> {
        // Mark the inbox active for this turn only; the guard clears `active` on
        // exit (including `?` returns and panics), so a nudge sent right as the
        // turn finishes is refused instead of being parked for the next turn.
        let turn = SteeringTurn::begin(self.steering.clone());
        let mut result = self
            .run_turn_inner(session, prompt, options, approver, events)
            .await;
        // Close the inbox *before* draining: a nudge that arrives between these two
        // lines is then refused (and sent as a normal prompt by the caller) instead
        // of being accepted into an inbox nobody drains.
        turn.end();
        // Never leave a steer behind: an unconsumed nudge would otherwise be drained
        // by the first step boundary of the *next* turn. On success they travel back
        // in `TurnOutcome::pending_steers`. On failure they stay in the inbox so the
        // caller can recover them with `take_steering` (a nudge must not vanish just
        // because the turn errored), and the next turn's `SteeringTurn::begin` clears
        // anything left over, so they still cannot leak forward.
        if let Ok(outcome) = result.as_mut() {
            outcome.pending_steers = self.take_steering();
        }
        result
    }

    /// Body of one turn; see [`Self::run_turn`] for the public entry point.
    #[allow(clippy::too_many_arguments)]
    async fn run_turn_inner(
        &self,
        session: &mut Session,
        prompt: &str,
        options: RunOptions,
        approver: Arc<dyn Approver>,
        events: mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<TurnOutcome, AgentError> {
        let agent = self.resolve_agent(&options.agent)?.clone();
        if prompt.trim().is_empty() && session.messages.is_empty() {
            return Err(AgentError::EmptyPrompt);
        }
        let reference = if let Some(model) = options.model.as_deref().filter(|m| !m.trim().is_empty()) {
            model.trim().to_string()
        } else if !session.messages.is_empty()
            && session
                .meta
                .model
                .as_deref()
                .map(|m| !m.trim().is_empty())
                .unwrap_or(false)
        {
            session.meta.model.clone().unwrap_or_default()
        } else {
            agent
                .model
                .clone()
                .filter(|m| !m.trim().is_empty())
                .unwrap_or_else(|| self.config.selected_model())
        };
        let model = self.provider.resolve_model(&reference, false).await?;
        session.meta.model = Some(model.reference());
        session.meta.agent = Some(agent.name.clone());
        if !prompt.trim().is_empty() {
            let user_message = Message::user(prompt);
            self.session_store.append_message(session, user_message)?;
        } else {
            self.session_store.save_meta(&session.meta)?;
        }
        let instructions = discover_instructions(&self.workspace, &self.paths, &self.config);
        let auto_approve = options.auto_approve.unwrap_or(agent.auto_approve);
        // Shell for the `bash` tool: `OCR_SHELL`, then config `shell`, then `sh`.
        let shell = self.config.shell_executable();
        let tool_specs = self.tools.specs(|name| agent.allows_tool(name));
        // Like OpenCode, `steps` is unlimited by default and only set by agent config or --max-steps.
        let max_steps = options
            .max_steps
            .or(agent.steps)
            .unwrap_or(DEFAULT_MAX_STEPS)
            .max(1);
        let mut turn_usage = TokenTotals::default();
        let mut total_tool_calls = 0usize;
        // Loop/stall guard for this turn: suppresses repeated read-only calls,
        // reminds the model to answer after silent steps, and forces a tool-free
        // wrap-up when the turn stops making progress (see `crate::guard`).
        let mut guard = guard::TurnGuard::new();
        let mut forced_wrap_up_reason: Option<String> = None;
        // How many times this turn has already auto-continued because an active
        // lifecycle run still had open work (see `lifecycle_continuation`).
        let mut continuations = 0usize;

        for step in 0..max_steps {
            // Drain any steering prompts submitted while the previous step was streaming.
            // They become user messages in the same turn, so the model sees them at this
            // step boundary exactly like OpenCode's `delivery: "steer"` inbox.
            let mut steered_this_step = false;
            for steer in self.take_steering() {
                let message = Message::user(steer);
                let message_id = message.id.clone();
                let text = message.text();
                self.session_store.append_message(session, message)?;
                let _ = events.send(AgentEvent::UserSteered { message_id, text });
                steered_this_step = true;
            }
            if steered_this_step {
                // A fresh instruction from Cody Reichenbach resets the stall
                // counters: any reminder measured against the previous request
                // would be stale.
                guard = guard::TurnGuard::new();
            }
            // The loop breaker: a turn that has produced no visible text and no
            // workspace change for many steps exits to a tool-free answer instead
            // of spinning forever (live evidence: 68 silent steps in one turn).
            if guard.should_force_wrap_up() {
                forced_wrap_up_reason = Some(format!(
                    "no visible reply and no workspace change for {} steps",
                    guard.stalled_steps()
                ));
                break;
            }
            // Rebuild the digest every step so lifecycle/memory tool calls are reflected immediately.
            let digest = {
                let mut memory = self.memory.lock().await;
                memory.digest(MEMORY_DIGEST_CHARS, Some(&session.meta.id))?
            };
            let system = prompt::build_system_prompt(
                &agent,
                &self.config,
                &self.workspace,
                &model,
                &instructions,
                &digest,
            );
            let mut transcript = prompt::fit_transcript(
                prompt::transcript_messages(session),
                prompt::transcript_budget(&model),
            );
            // Stall reminder: after a few steps with no visible reply, put a fixed
            // note at the very end of the transcript (ephemeral — never persisted,
            // never part of the cached prefix) so the model is told that silently
            // restating the request is not progress.
            if guard.needs_reminder() {
                // A fixed string (no counters): the same bytes on every step keep
                // the provider's cached prompt prefix intact.
                transcript.push(ocr_provider::ProviderMessage::user(guard::STALL_REMINDER));
            }
            // Language reminder: the last visible reply drifted out of Cody
            // Reichenbach's language (live evidence: 58 Chinese replies in an
            // English session). Appended at the tail, ephemeral like the stall
            // reminder, so the cached prefix above stays byte-identical.
            if guard.language_drifted() {
                transcript.push(ocr_provider::ProviderMessage::user(guard::LANGUAGE_REMINDER));
            }
            let request = ChatRequest {
                model: model.clone(),
                session_id: session.meta.id.clone(),
                system,
                messages: transcript,
                tools: tool_specs.clone(),
                max_tokens: options.max_tokens,
                temperature: options.temperature,
                reasoning_effort: options.reasoning_effort.clone(),
            };
            let mut stream = match self.provider.stream(request).await {
                Ok(stream) => stream,
                Err(error) => {
                    let _ = events.send(AgentEvent::Error(error.to_string()));
                    return Err(error.into());
                }
            };

            let mut text = String::new();
            let mut reasoning = String::new();
            let mut partials: BTreeMap<usize, PartialToolCall> = BTreeMap::new();
            let mut stream_usage: Option<TokenTotals> = None;
            let mut finish_reason: Option<String> = None;
            let mut stream_error: Option<ProviderError> = None;
            while let Some(item) = stream.next().await {
                match item {
                    Ok(StreamEvent::TextDelta(delta)) => {
                        text.push_str(&delta);
                        let _ = events.send(AgentEvent::TextDelta(delta));
                    }
                    Ok(StreamEvent::ReasoningDelta(delta)) => {
                        reasoning.push_str(&delta);
                        let _ = events.send(AgentEvent::ReasoningDelta(delta));
                    }
                    Ok(StreamEvent::ToolCallDelta {
                        index,
                        id,
                        name,
                        arguments_delta,
                    }) => {
                        let entry = partials.entry(index).or_default();
                        if let Some(id) = id.filter(|s| !s.is_empty()) {
                            entry.id = Some(id);
                        }
                        if let Some(name) = name.filter(|s| !s.is_empty()) {
                            entry.name.push_str(&name);
                        }
                        entry.arguments.push_str(&arguments_delta);
                    }
                    Ok(StreamEvent::Usage(usage)) => {
                        stream_usage = Some(TokenTotals {
                            input_tokens: usage.input_tokens,
                            output_tokens: usage.output_tokens,
                            cache_read_tokens: usage.cache_read_tokens,
                            cache_write_tokens: usage.cache_write_tokens,
                        });
                    }
                    Ok(StreamEvent::Finish { reason }) => {
                        finish_reason = reason;
                    }
                    Err(error) => {
                        stream_error = Some(error);
                        break;
                    }
                }
            }
            if let Some(error) = stream_error {
                let _ = events.send(AgentEvent::Error(error.to_string()));
                return Err(error.into());
            }
            if let Some(usage) = &stream_usage {
                turn_usage.add(usage);
                let _ = events.send(AgentEvent::Usage(turn_usage.clone()));
            }

            // Finalize tool calls in provider index order.
            let mut calls: Vec<ParsedCall> = Vec::new();
            for (position, (_, partial)) in partials.into_iter().enumerate() {
                if partial.name.trim().is_empty() {
                    continue;
                }
                // Canonicalise once, here, so the availability gate, the repeat
                // guard, the permission lookup, the emitted tool result and the
                // persisted transcript all agree on the tool's real name. Models
                // (and upstream OpenCode) call the shell tool `bash`; `ocr` ships
                // it as `shell` (`oc_0009`).
                let name = ocr_config::canonical_tool_name(partial.name.trim()).to_string();
                let raw = if partial.arguments.trim().is_empty() {
                    "{}".to_string()
                } else {
                    partial.arguments
                };
                let call_id = partial
                    .id
                    .unwrap_or_else(|| format!("call_{}_{}", step + 1, position + 1));
                match serde_json::from_str::<Value>(&raw) {
                    Ok(value) if value.is_object() => calls.push(ParsedCall {
                        call_id,
                        name,
                        input: value,
                        parse_error: None,
                    }),
                    Ok(value) => calls.push(ParsedCall {
                        call_id,
                        name,
                        input: value,
                        parse_error: Some("tool arguments must be a JSON object".into()),
                    }),
                    Err(error) => calls.push(ParsedCall {
                        call_id,
                        input: json!({ "_raw": raw }),
                        parse_error: Some(format!("invalid JSON arguments for {name}: {error}")),
                        name,
                    }),
                }
            }

            if calls.is_empty() {
                // End of this turn — unless an active lifecycle run still has open
                // work, in which case the loop continues by itself (Cody
                // Reichenbach's rule: he must never have to type "continue").
                // The probe is a single read of one small JSON file, so it only
                // runs here, at the point where the turn would otherwise hand
                // control back — never per step and never per frame.
                if continuations < guard::MAX_AUTO_CONTINUATIONS {
                    if let Some(continuation) = self.lifecycle_continuation() {
                        continuations += 1;
                        // The assistant's "I'm done for now" prose still belongs in
                        // the transcript (it is what the model actually said), but
                        // it is not the end of the turn.
                        let mut assistant =
                            Message::assistant(Some(model.id.clone()), Some(model.provider.clone()));
                        if !reasoning.is_empty() {
                            assistant.parts.push(Part::reasoning(reasoning.clone()));
                        }
                        if !text.is_empty() {
                            assistant.parts.push(Part::text(text.clone()));
                        }
                        assistant.usage = stream_usage;
                        self.session_store.append_message(session, assistant)?;
                        // A real user message, not an ephemeral tail reminder: like
                        // OpenCode's auto-continue, the model must see that the loop
                        // is carrying on, and the transcript must stay valid if the
                        // process restarts mid-run.
                        let nudge = Message::user(continuation);
                        let nudge_id = nudge.id.clone();
                        self.session_store.append_message(session, nudge)?;
                        let _ = events.send(AgentEvent::UserSteered {
                            message_id: nudge_id,
                            text: continuation.to_string(),
                        });
                        // The nudge is a fresh instruction, so the stall counters
                        // measured against the previous request are stale.
                        guard = guard::TurnGuard::new();
                        continue;
                    }
                }
                // Final answer for this turn.
                let mut assistant = Message::assistant(Some(model.id.clone()), Some(model.provider.clone()));
                if !reasoning.is_empty() {
                    assistant.parts.push(Part::reasoning(reasoning.clone()));
                }
                if !text.is_empty() {
                    assistant.parts.push(Part::text(text.clone()));
                }
                assistant.usage = stream_usage;
                let message_id = assistant.id.clone();
                self.session_store.append_message(session, assistant)?;
                let _ = events.send(AgentEvent::TurnFinished {
                    message_id: message_id.clone(),
                    finish_reason: finish_reason.clone(),
                });
                return Ok(TurnOutcome {
                    assistant_message_id: message_id,
                    text,
                    tool_calls: total_tool_calls,
                    steps: step + 1,
                    usage: turn_usage,
                    finish_reason,
                    // Filled by `run_turn` from whatever is still in the inbox.
                    pending_steers: Vec::new(),
                });
            }

            let mut assistant = Message::assistant(Some(model.id.clone()), Some(model.provider.clone()));
            if !reasoning.is_empty() {
                assistant.parts.push(Part::reasoning(reasoning.clone()));
            }
            if !text.is_empty() {
                assistant.parts.push(Part::text(text.clone()));
            }
            let tool_ctx = ToolContext {
                workspace: &self.workspace,
                session_id: &session.meta.id,
                memory: &self.memory,
                permissions: &self.config.permission,
                auto_approve,
                approver: approver.as_ref(),
                http: &self.http,
                shell: &shell,
            };
            let mut changed_workspace = false;
            for call in calls {
                total_tool_calls += 1;
                let _ = events.send(AgentEvent::ToolStart {
                    call_id: call.call_id.clone(),
                    name: call.name.clone(),
                    input: call.input.clone(),
                });
                // Repeat suppression: an identical read-only call whose result is
                // already in the transcript is not executed again. Live evidence
                // (68 silent steps, 112 reads) shows the model happily re-running
                // the same search instead of answering; feeding back this message
                // breaks the loop without spending a model call.
                let repeat = if call.parse_error.is_none() && agent.allows_tool(&call.name) {
                    guard.suppress(&call.name, &call.input)
                } else {
                    None
                };
                let result: Result<String, ToolError> = if let Some(message) = repeat {
                    Ok(message)
                } else if let Some(error) = call.parse_error.clone() {
                    Err(ToolError::Invalid(error))
                } else if !agent.allows_tool(&call.name) {
                    Err(ToolError::Denied(format!(
                        "tool `{}` is not available for agent `{}`",
                        call.name, agent.name
                    )))
                } else {
                    // Two different questions, two different predicates:
                    // * suppressing a repeat needs certainty, so any call that
                    //   might write clears the read memo;
                    // * counting a step as progress only needs "did this change
                    //   anything", so a read-only chain that happens to end in
                    //   `echo` or `kill` still does not reset the stall counter.
                    if guard::TurnGuard::is_mutating(&call.name, &call.input) {
                        guard.note_mutating();
                    }
                    if !guard::TurnGuard::is_exploration(&call.name, &call.input) {
                        changed_workspace = true;
                    }
                    self.tools
                        .execute(&call.name, call.input.clone(), &tool_ctx)
                        .await
                };
                match result {
                    Ok(output) => {
                        let _ = events.send(AgentEvent::ToolEnd {
                            call_id: call.call_id.clone(),
                            name: call.name.clone(),
                            output: output.clone(),
                            is_error: false,
                        });
                        assistant.parts.push(Part::Tool {
                            call_id: call.call_id,
                            name: call.name,
                            input: call.input,
                            output: Some(output),
                            error: None,
                            status: "completed".into(),
                        });
                    }
                    Err(error) => {
                        let message = error.to_string();
                        let _ = events.send(AgentEvent::ToolEnd {
                            call_id: call.call_id.clone(),
                            name: call.name.clone(),
                            output: message.clone(),
                            is_error: true,
                        });
                        assistant.parts.push(Part::Tool {
                            call_id: call.call_id,
                            name: call.name,
                            input: call.input,
                            output: None,
                            error: Some(message),
                            status: "error".into(),
                        });
                    }
                }
            }
            // Feed the loop guard: a step that wrote visible text or changed the
            // workspace is progress; anything else is another silent read. The
            // visible text also feeds the language check, so a reply that drifted
            // out of Cody Reichenbach's language is nudged back on the next request.
            guard.end_step(!text.trim().is_empty(), changed_workspace);
            guard.note_visible_text(&text);
            assistant.usage = stream_usage;
            let message_id = assistant.id.clone();
            self.session_store.append_message(session, assistant)?;
            let _ = events.send(AgentEvent::StepFinished {
                step: step + 1,
                message_id,
            });
        }

        // Either the step limit ran out or the stall guard broke the loop. Never
        // fail the whole turn because the agent was still going: make one final
        // tool-free model call so the user always gets a usable answer.
        let wrap_up_note = match &forced_wrap_up_reason {
            Some(reason) => format!("\n\n[loop guard: {reason} — requesting a final answer without tools]\n"),
            None => {
                format!("\n\n[step limit {max_steps} reached — requesting a final summary without tools]\n")
            }
        };
        let _ = events.send(AgentEvent::TextDelta(wrap_up_note));
        let digest = {
            let mut memory = self.memory.lock().await;
            memory.digest(MEMORY_DIGEST_CHARS, Some(&session.meta.id))?
        };
        let mut system = prompt::build_system_prompt(
            &agent,
            &self.config,
            &self.workspace,
            &model,
            &instructions,
            &digest,
        );
        // The wrap-up instruction differs per reason, but each variant is a fixed
        // string so the cached prompt prefix is unaffected by anything dynamic.
        let wrap_up_section = match &forced_wrap_up_reason {
            Some(reason) => format!(
                "\n\n## Loop guard tripped ({reason})\nThis turn made no visible reply and no workspace change for many steps. Do not call any tools. Answer the question that was actually asked, in plain text, right now. If the work is unfinished, say exactly what you found, what you did not verify, and the single next step.\n"
            ),
            None => format!(
                "\n\n## Step limit reached ({max_steps} steps)\nYou have reached this turn's tool-step limit. Do not call any tools. Write a concise final answer now: summarize what you completed, what is still unfinished, and the exact next steps so the user can say \"continue\" if needed.\n"
            ),
        };
        system.push_str(&wrap_up_section);
        let transcript = prompt::fit_transcript(
            prompt::transcript_messages(session),
            prompt::transcript_budget(&model),
        );
        let request = ChatRequest {
            model: model.clone(),
            session_id: session.meta.id.clone(),
            system,
            messages: transcript,
            // No tools offered, so the model cannot loop again.
            tools: Vec::new(),
            max_tokens: options.max_tokens,
            temperature: options.temperature,
            reasoning_effort: options.reasoning_effort.clone(),
        };
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut wrap_usage: Option<TokenTotals> = None;
        let mut finish_reason: Option<String> = None;
        match self.provider.stream(request).await {
            Ok(mut stream) => {
                while let Some(item) = stream.next().await {
                    match item {
                        Ok(StreamEvent::TextDelta(delta)) => {
                            text.push_str(&delta);
                            let _ = events.send(AgentEvent::TextDelta(delta));
                        }
                        Ok(StreamEvent::ReasoningDelta(delta)) => {
                            reasoning.push_str(&delta);
                            let _ = events.send(AgentEvent::ReasoningDelta(delta));
                        }
                        Ok(StreamEvent::Usage(usage)) => {
                            wrap_usage = Some(TokenTotals {
                                input_tokens: usage.input_tokens,
                                output_tokens: usage.output_tokens,
                                cache_read_tokens: usage.cache_read_tokens,
                                cache_write_tokens: usage.cache_write_tokens,
                            });
                        }
                        Ok(StreamEvent::Finish { reason }) => finish_reason = reason,
                        // Tool call deltas are intentionally ignored: the wrap-up is tool-free.
                        Ok(StreamEvent::ToolCallDelta { .. }) => {}
                        Err(error) => {
                            let _ = events.send(AgentEvent::Error(error.to_string()));
                            return Err(error.into());
                        }
                    }
                }
            }
            Err(error) => {
                let _ = events.send(AgentEvent::Error(error.to_string()));
                return Err(error.into());
            }
        }
        if let Some(usage) = &wrap_usage {
            turn_usage.add(usage);
            let _ = events.send(AgentEvent::Usage(turn_usage.clone()));
        }
        if text.trim().is_empty() {
            // Even a model that ignores the tool-free instruction must not leave
            // Cody Reichenbach without text: emit what the guard knows.
            text = match &forced_wrap_up_reason {
                Some(reason) => format!(
                    "Loop guard stopped this turn after {reason}. No visible answer was produced — the work so far is saved in this session; send \"continue\" to resume."
                ),
                None => format!(
                    "Step limit reached after {max_steps} tool steps. Completed work is saved in this session — send \"continue\" to keep going."
                ),
            };
        }
        let mut assistant = Message::assistant(Some(model.id.clone()), Some(model.provider.clone()));
        if !reasoning.is_empty() {
            assistant.parts.push(Part::reasoning(reasoning));
        }
        assistant.parts.push(Part::text(text.clone()));
        assistant.usage = wrap_usage;
        let message_id = assistant.id.clone();
        self.session_store.append_message(session, assistant)?;
        // Distinguish the loop breaker from the step limit so the session log
        // shows *why* the turn stopped, and report the real step count.
        let wrap_reason = if forced_wrap_up_reason.is_some() {
            "loop_guard_wrapup"
        } else {
            "step_limit_wrapup"
        };
        let wrap_steps = if forced_wrap_up_reason.is_some() {
            guard.stalled_steps().min(max_steps)
        } else {
            max_steps
        };
        let _ = events.send(AgentEvent::StepFinished {
            step: wrap_steps + 1,
            message_id: message_id.clone(),
        });
        let _ = events.send(AgentEvent::TurnFinished {
            message_id: message_id.clone(),
            finish_reason: finish_reason.clone().or_else(|| Some(wrap_reason.into())),
        });
        Ok(TurnOutcome {
            assistant_message_id: message_id,
            text,
            tool_calls: total_tool_calls,
            steps: wrap_steps + 1,
            usage: turn_usage,
            finish_reason: finish_reason.or_else(|| Some(wrap_reason.into())),
            pending_steers: Vec::new(),
        })
    }

    /// Continuation prompt for an active lifecycle run that still has open work.
    ///
    /// This is the mechanism behind Cody Reichenbach's rule that he must never
    /// type "continue": when the model ends a turn with no tool calls while a run
    /// for this workspace is still `active` and unfinished, the loop carries on
    /// by itself. Read once per would-be turn end from the small on-disk state.
    ///
    /// Returns `None` when there is no run, the run is blocked (only Cody
    /// Reichenbach can answer, so handing control back is correct), or every
    /// task and criterion is already recorded.
    fn lifecycle_continuation(&self) -> Option<&'static str> {
        let state = ocr_lifecycle::Lifecycle::new(&self.workspace)
            .current()
            .ok()
            .flatten()?;
        // The guard only fires for a run that is still `active`: a `done` run is
        // finished, and a `blocked` run is waiting on Cody Reichenbach, so both
        // must hand control back.
        guard::lifecycle_continue_prompt(
            state.status == "active",
            state.status == "blocked",
            state.open_tasks(),
            state.open_criteria(),
        )
    }
}

#[derive(Default)]
struct PartialToolCall {
    id: Option<String>,
    name: String,
    arguments: String,
}

struct ParsedCall {
    call_id: String,
    name: String,
    input: Value,
    parse_error: Option<String>,
}

/// Helper for callers that want to build a request without running the loop.
pub fn tool_names_for_agent(registry: &ToolRegistry, agent: &AgentDef) -> Vec<&'static str> {
    registry
        .names()
        .into_iter()
        .filter(|name| agent.allows_tool(name))
        .collect()
}

/// Convenience conversion from provider usage to session totals (re-exported for TUI).
pub fn usage_totals(usage: ocr_provider::Usage) -> TokenTotals {
    TokenTotals {
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        cache_write_tokens: usage.cache_write_tokens,
    }
}
