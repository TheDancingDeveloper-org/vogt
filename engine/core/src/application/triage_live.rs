//! The live seams for forge triage (WI-5662): DeepSeek through the estate's
//! LiteLLM router, and a project's GitHub or Forgejo repository through the
//! existing credentialed providers.
//!
//! The LiteLLM key is read from the environment (`VOGT_TRIAGE_LITELLM_KEY`,
//! delivered by the stack's agent-auth manifest) at call time; it is never in
//! config files, DTOs, logs or errors.

use std::time::Duration;

use serde_json::{json, Value};

use crate::adapters::forge::registry::{match_repo, ForgeClient, ForgeKind};
use crate::adapters::forge::{ForgeProvider, IssuesItem, RepoRef, WriteBackOutcome};
use crate::application::context::AppContext;
use crate::application::services::sessions::{start_session, SessionBudget, StartSessionParams};
use crate::application::triage::{EscalationRequest, Escalator, PolledThread, TriageRepo};
use crate::application::triage_harness::{ChatModel, ChatTurn, ToolCall, TriageForge};
use crate::config::VogtConfig;
use crate::core::{Clock, IdFactory, Project};
use crate::errors::VogtError;

pub const KEY_ENV: &str = "VOGT_TRIAGE_LITELLM_KEY";
const MODEL_TIMEOUT: Duration = Duration::from_secs(60);

// -- LiteLLM -------------------------------------------------------------------------

/// DeepSeek (or the configured `triage_model`) on the LiteLLM router's
/// OpenAI-compatible `/v1/chat/completions`.
pub struct LiteLlmModel {
    base_url: String,
    model: String,
    key: String,
}

impl LiteLlmModel {
    /// `None` when no router URL or no key is configured.
    pub fn from_config(config: &VogtConfig) -> Option<Self> {
        let base_url = config
            .triage_litellm_url
            .clone()
            .or_else(|| config.usage_litellm_url.clone())?;
        let key = std::env::var(KEY_ENV)
            .ok()
            .filter(|key| !key.trim().is_empty())?;
        Some(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            model: config.triage_model.clone(),
            key: key.trim().to_string(),
        })
    }
}

/// Parse one chat-completions response into a turn.
pub fn parse_completion(body: &Value) -> Result<ChatTurn, String> {
    let message = body
        .pointer("/choices/0/message")
        .ok_or_else(|| "the response has no choices[0].message".to_string())?;
    let tool_calls = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|calls| {
            calls
                .iter()
                .map(|call| ToolCall {
                    id: call["id"].as_str().unwrap_or_default().to_string(),
                    name: call["function"]["name"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    arguments: match &call["function"]["arguments"] {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    },
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(ChatTurn {
        content: message
            .get("content")
            .and_then(Value::as_str)
            .map(str::to_string),
        tool_calls,
        tokens_in: body
            .pointer("/usage/prompt_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        tokens_out: body
            .pointer("/usage/completion_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        cost_usd: body.pointer("/usage/cost").and_then(Value::as_f64),
    })
}

impl ChatModel for LiteLlmModel {
    fn model_name(&self) -> String {
        self.model.clone()
    }

    fn chat(&self, messages: &[Value], tools: &[Value]) -> Result<ChatTurn, String> {
        let request = json!({
            "model": self.model,
            "messages": messages,
            "tools": tools,
            "tool_choice": "auto",
            "temperature": 0.2,
        });
        let agent: ureq::Agent = crate::adapters::http_client::builder()
            .timeout_global(Some(MODEL_TIMEOUT))
            .http_status_as_error(false)
            .build()
            .into();
        let body = request.to_string();
        let request = ureq::http::Request::builder()
            .method("POST")
            .uri(format!("{}/v1/chat/completions", self.base_url))
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {}", self.key))
            .body(body.as_bytes())
            .map_err(|err| err.to_string())?;
        let response = agent
            .run(request)
            .map_err(|err| format!("LiteLLM unreachable: {err}"))?;
        let status = response.status().as_u16();
        let mut bytes = Vec::new();
        use std::io::Read;
        response
            .into_body()
            .as_reader()
            .take(4 * 1024 * 1024)
            .read_to_end(&mut bytes)
            .map_err(|err| err.to_string())?;
        if !(200..300).contains(&status) {
            // The body is the router's error, never our key; still cut it short.
            let text = String::from_utf8_lossy(&bytes);
            let text: String = text.chars().take(300).collect();
            return Err(format!(
                "LiteLLM answered {status}: {}",
                crate::observability::redact(&text)
            ));
        }
        let value: Value =
            serde_json::from_slice(&bytes).map_err(|err| format!("LiteLLM response: {err}"))?;
        parse_completion(&value)
    }
}

/// Stands in when no model is configured: every call fails, so a run ends as
/// an error and the thread goes to the maintainer.
pub struct NoModel;

impl ChatModel for NoModel {
    fn model_name(&self) -> String {
        "none".to_string()
    }
    fn chat(&self, _: &[Value], _: &[Value]) -> Result<ChatTurn, String> {
        Err(format!(
            "no triage model configured ({KEY_ENV} or triage_litellm_url missing)"
        ))
    }
}

// -- forge -----------------------------------------------------------------------------

/// One project's repository through a credentialed provider.
pub struct LiveRepo {
    client: ForgeClient,
    repo: RepoRef,
    forge: &'static str,
    bot: Option<String>,
}

/// The project's repository, with the instance's writer credential.
pub fn repo_for<C: Clock + 'static, I: IdFactory + 'static>(
    ctx: &AppContext<C, I>,
    project: &Project,
) -> Result<Box<dyn TriageRepo>, VogtError> {
    let url = project.repo_url.as_deref();
    let matched = match_repo(url, Some(&ctx.config)).ok_or_else(|| {
        VogtError::NotLinked(format!(
            "{} has no GitHub or Forgejo repository",
            project.slug
        ))
    })?;
    let (client, _) =
        crate::application::services::forge_writeback::writer_provider(ctx, None, url)?;
    let client = client.ok_or_else(|| {
        VogtError::UpstreamWriteRefused(format!("no forge credential for {}", matched.repo.host))
    })?;
    let bot = client.identity().ok().flatten().map(|(login, _)| login);
    Ok(Box::new(LiveRepo {
        client,
        repo: matched.repo,
        forge: match matched.kind {
            ForgeKind::GitHub => "github",
            ForgeKind::Forgejo => "forgejo",
        },
        bot,
    }))
}

fn written(result: crate::adapters::forge::WriteBackResult) -> Result<Option<String>, String> {
    match result.outcome {
        WriteBackOutcome::Succeeded => Ok(result.source_url),
        _ => Err(result
            .detail
            .unwrap_or_else(|| "the forge refused the write".to_string())),
    }
}

impl TriageForge for LiveRepo {
    fn search_threads(&self, query: &str, state: Option<&str>) -> Result<Vec<Value>, String> {
        let words: Vec<String> = query
            .to_lowercase()
            .split_whitespace()
            .map(str::to_string)
            .collect();
        let items = self
            .client
            .issues_updated_since(&self.repo, None)
            .map_err(|err| err.to_string())?;
        Ok(items
            .iter()
            .map(|item| match item {
                IssuesItem::Issue(issue) => {
                    (issue.number, issue.title.clone(), issue.state.clone())
                }
                IssuesItem::Pull(pull) => (pull.number, pull.title.clone(), pull.state.clone()),
            })
            .filter(|(_, _, issue_state)| match state {
                Some("open") => issue_state == "open",
                Some("closed") => issue_state != "open",
                _ => true,
            })
            .filter(|(_, title, _)| {
                let title = title.to_lowercase();
                words.is_empty() || words.iter().any(|word| title.contains(word))
            })
            .take(10)
            .map(|(number, title, state)| json!({"number": number, "title": title, "state": state}))
            .collect())
    }

    fn read_file(&self, path: &str) -> Result<Option<String>, String> {
        self.client
            .read_file(&self.repo, path)
            .map(|bytes| bytes.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
            .map_err(|err| err.to_string())
    }

    fn list_releases(&self) -> Result<Vec<String>, String> {
        self.client
            .releases(&self.repo)
            .map(|releases| {
                releases
                    .into_iter()
                    .map(|release| match release.published_at {
                        Some(at) => format!("{} ({at})", release.tag),
                        None => release.tag,
                    })
                    .collect()
            })
            .map_err(|err| err.to_string())
    }
}

impl TriageRepo for LiveRepo {
    fn forge(&self) -> String {
        self.forge.to_string()
    }
    fn host(&self) -> String {
        self.repo.host.clone()
    }
    fn repo(&self) -> String {
        self.repo.slug()
    }
    fn bot_login(&self) -> Option<String> {
        self.bot.clone()
    }

    fn poll(&self, since: Option<&str>) -> Result<Vec<PolledThread>, String> {
        let web = self.client.web_url(&self.repo);
        let mut threads = Vec::new();
        for item in self
            .client
            .issues_updated_since(&self.repo, since)
            .map_err(|err| err.to_string())?
        {
            let IssuesItem::Issue(issue) = item else {
                continue;
            };
            threads.push(PolledThread {
                number: issue.number,
                kind: "issue".to_string(),
                url: issue
                    .source_url
                    .clone()
                    .unwrap_or_else(|| format!("{web}/issues/{}", issue.number)),
                title: issue.title,
                body: issue.body.unwrap_or_default(),
                author_is_bot: issue.author_type.as_deref() == Some("Bot"),
                author: issue.author.unwrap_or_default(),
                author_association: issue.author_association,
                labels: issue.labels,
                comments: issue.comments,
                state: issue.state,
                updated_at: issue.updated_at.unwrap_or_default(),
            });
        }
        for pull in self
            .client
            .pulls_updated_since(&self.repo, since)
            .map_err(|err| err.to_string())?
        {
            threads.push(PolledThread {
                number: pull.number,
                kind: "pr".to_string(),
                url: pull
                    .source_url
                    .clone()
                    .unwrap_or_else(|| format!("{web}/pull/{}", pull.number)),
                title: pull.title,
                body: pull.body.unwrap_or_default(),
                author_is_bot: pull.author_type.as_deref() == Some("Bot"),
                author: pull.author.unwrap_or_default(),
                author_association: pull.author_association,
                labels: pull.labels,
                comments: 0,
                state: pull.state,
                updated_at: pull.updated_at.unwrap_or_default(),
            });
        }
        threads.retain(|thread| !thread.author.is_empty() && !thread.updated_at.is_empty());
        threads.sort_by(|a, b| a.updated_at.cmp(&b.updated_at));
        Ok(threads)
    }

    fn comment(&self, number: i64, body: &str) -> Result<Option<String>, String> {
        self.client
            .comment(&self.repo, number, body)
            .map_err(|err| err.to_string())
            .and_then(written)
    }

    fn add_labels(&self, number: i64, labels: &[String]) -> Result<Option<String>, String> {
        self.client
            .add_labels(&self.repo, number, labels)
            .map_err(|err| err.to_string())
            .and_then(written)
    }
}

// -- Tier-2 escalation (WI-5664) -------------------------------------------------------

/// Starts an escalated triage worker as a Vogt session on the configured
/// isolated template (`triage_escalation_template`). The worker gets the
/// thread by reference only and hands back through `triage.verdict`.
pub struct SessionEscalator<'a, C: Clock + 'static, I: IdFactory + 'static> {
    pub ctx: &'a AppContext<C, I>,
}

/// The start parameters for an escalated worker on `template`.
pub fn escalation_params(request: &EscalationRequest, template: &str) -> StartSessionParams {
    StartSessionParams {
        project: Some(request.project_slug.clone()),
        work_item: None,
        name: Some(format!(
            "triage-{}-{}",
            request.escalation.kind(),
            request.thread_id
        )),
        template: Some(template.to_string()),
        placement: None,
        task: Some(request.task()),
        reason: format!(
            "forge triage escalated {} ({})",
            request.thread_id,
            request.escalation.kind()
        ),
        model: None,
        effort: None,
        resume: None,
        permission_mode: "default".to_string(),
        autopilot: Some(true),
        role: "worker".to_string(),
        purpose: None,
        review_of: None,
        from_handoff: None,
        budget: Some(SessionBudget {
            turns: Some(40),
            context_tokens: None,
            wall_clock_minutes: Some(30),
            session_wall_clock_minutes: Some(30),
        }),
        worktree: Some(true),
        repo_map: Some(false),
        // The narrow set: the worker needs triage.verdict, nothing estate-wide.
        mcp_set: Some("worker".to_string()),
        pod_placement: None,
        cold_wake_opt_out: false,
        wake_on: Vec::new(),
        explicit_null: Vec::new(),
        override_reason: None,
        account: None,
    }
}

impl<C: Clock + 'static, I: IdFactory + 'static> Escalator for SessionEscalator<'_, C, I> {
    fn escalate(&self, request: &EscalationRequest) -> Result<String, String> {
        let Some(template) = self
            .ctx
            .config
            .triage_escalation_template
            .as_deref()
            .filter(|template| !template.trim().is_empty())
        else {
            return Err(
                "triage_escalation_template is not set, so no isolated worker can be started"
                    .to_string(),
            );
        };
        start_session(self.ctx, &escalation_params(request, template))
            .map(|started| started.session.id)
            .map_err(|err| err.to_string())
    }
}
