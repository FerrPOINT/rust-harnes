//! Fleet ingress on the same agents and JSONL journals as the SDK.

mod http;
pub(crate) mod hub;
mod journal;
mod research;
mod workspace;

pub use hub::{HubCallbackConfig, PROVIDER as FLEET_HUB_PROVIDER};
pub(crate) use workspace::WorkspaceCommand;
pub use workspace::WorkspaceCommandConfig;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use dsh_loop::{LoopSession, system_clock};
use dsh_protocol::events::{InboxTarget, TurnEndCancelCause};
use dsh_protocol::fleet::{FleetRunIdentity, FleetTaskScope};
use dsh_protocol::ids::{FLEET_RUN_PREFIX, MessageId, SessionId};
use dsh_protocol::message::{ContentBlock, MessageSource, UserMessage, UserRole};
use dsh_protocol::session::{SessionOrigin, SessionRecord};
use dsh_session::{SessionAccess, SessionError, SessionStore};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use super::{SdkError, SdkServer, SessionEntry, SessionEnvironment, lock};
use crate::composition::SdkComposition;
use crate::fleet_interactions::{Answer, DecisionError};
use crate::fleet_workflow::WorkflowTools;
use crate::prompt::SessionTools;
use http::{FleetError, Submit};
use journal::{Run, Status};
use research::{ResearchPolicy, background_run};

/// Runtime configuration from the Fleet deployment descriptor.
#[derive(Default)]
pub struct FleetOptions {
    pub workflow_env_keys: Option<Vec<String>>,
    pub workspace_command: Option<WorkspaceCommandConfig>,
    pub research_policy_sha256: Option<String>,
    pub hub_callback: Option<HubCallbackConfig>,
    pub prompt: Option<FleetPromptConfig>,
}

/// Persona and installed skill catalog of a Fleet generation.
#[derive(Debug, Clone)]
pub struct FleetPromptConfig {
    pub persona: Option<String>,
    pub skills_dir: PathBuf,
}

/// One configured, authenticated Fleet deployment over the native SDK runtime.
pub struct FleetServer {
    sdk: SdkServer,
    deployment: String,
    revision: String,
    provider: String,
    model: String,
    bearer: String,
    workflow: Option<Arc<WorkflowTools>>,
    workspace: Option<Arc<WorkspaceCommand>>,
    research: Option<Arc<ResearchPolicy>>,
}

impl FleetServer {
    /// Validate the profile and prepare its selected model before binding HTTP.
    pub async fn new(
        composition: SdkComposition,
        deployment: String,
        revision: String,
        token: &str,
        mut initialize: serde_json::Map<String, serde_json::Value>,
        options: FleetOptions,
    ) -> Result<Self, SdkError> {
        if !identifier(&deployment)
            || !digest(&revision)
            || !(32..=200).contains(&token.len())
            || !token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        {
            return Err(SdkError::validation(
                "Invalid DSH Fleet deployment identity or credential",
            ));
        }
        initialize.insert("approvalRequests".to_owned(), serde_json::Value::Bool(true));
        initialize.insert(
            "capabilities".to_owned(),
            serde_json::json!({"userQuestions":true}),
        );
        let hub = if let Some(callback) = options.hub_callback {
            if initialize
                .get("provider")
                .and_then(serde_json::Value::as_str)
                != Some(FLEET_HUB_PROVIDER)
            {
                return Err(SdkError::validation(
                    "The Fleet signed model requires the fleet-hub route",
                ));
            }
            let model = initialize
                .get("model")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    SdkError::validation("The Fleet signed model requires a declared model")
                })?;
            Some(Arc::new(
                hub::HubRoute::load(
                    callback,
                    &deployment,
                    &revision,
                    model,
                    options.research_policy_sha256.is_some(),
                )
                .await?,
            ))
        } else {
            None
        };
        let sdk = SdkServer::new_with_fleet(composition, hub, options.prompt);
        sdk.initialize(&initialize).await?;
        let config = sdk.session_config()?;
        if !Path::new(&config.cwd).is_dir() {
            return Err(SdkError::validation(
                "Fleet working directory does not exist",
            ));
        }
        let cwd = Path::new(&config.cwd);
        let (workflow, research) = if let Some(sha256) = options.research_policy_sha256 {
            if options.workspace_command.is_some() {
                return Err(SdkError::validation(
                    "Fleet research and Developer workspace require separate deployments",
                ));
            }
            let keys = options.workflow_env_keys.as_deref().ok_or_else(|| {
                SdkError::validation("Fleet research requires its signed environment")
            })?;
            (
                None,
                Some(Arc::new(
                    ResearchPolicy::load(sha256, keys, &deployment, &revision, token, cwd).await?,
                )),
            )
        } else {
            let workflow = options
                .workflow_env_keys
                .as_deref()
                .map(|keys| {
                    WorkflowTools::load(keys, &deployment, &revision, token, Path::new(&config.cwd))
                })
                .transpose()?
                .map(Arc::new);
            (workflow, None)
        };
        let workspace = if let Some(command) = options.workspace_command {
            let workflow = workflow.as_ref().ok_or_else(|| {
                SdkError::validation(
                    "Forge workspace preparation requires the Fleet Workflow environment",
                )
            })?;
            Some(Arc::new(
                WorkspaceCommand::load(command, workflow.environment(), Path::new(&config.cwd))
                    .await?,
            ))
        } else {
            None
        };
        // The run registry is the session store, so readiness requires a
        // writable catalog and the same workspace boundary as ordinary SDK.
        let store = &sdk.inner.composition.store;
        tokio::fs::create_dir_all(store.root())
            .await
            .map_err(dsh_session::SessionError::Io)?;
        sdk.inner
            .composition
            .check_workspace(Path::new(&config.cwd))?;
        let probe = store
            .root()
            .join(format!(".fleet-readiness-{}", uuid::Uuid::new_v4()));
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
            .await
            .map_err(dsh_session::SessionError::Io)?;
        drop(file);
        tokio::fs::remove_file(probe)
            .await
            .map_err(dsh_session::SessionError::Io)?;
        Ok(Self {
            sdk,
            deployment,
            revision,
            provider: config.provider,
            model: config.model,
            bearer: format!("Bearer {token}"),
            workflow,
            workspace,
            research,
        })
    }

    /// Run HTTP until shutdown, cancel active streams, and close the agents.
    pub async fn serve(
        self,
        listener: TcpListener,
        shutdown: CancellationToken,
    ) -> Result<(), SdkError> {
        let server = Arc::new(self);
        let signal = shutdown.clone();
        let http = axum::serve(listener, http::router(Arc::clone(&server), shutdown))
            .with_graceful_shutdown(signal.cancelled_owned())
            .await;
        let result = server.sdk.shutdown().await.map(drop);
        http.map_err(|error| SdkError::Internal(format!("Fleet HTTP listener failed: {error}")))?;
        result
    }

    /// Exposed for the launcher to report its confirmed HTTP bind.
    pub fn deployment_id(&self) -> &str {
        &self.deployment
    }

    async fn stored(&self, id: &str) -> Result<Vec<SessionRecord>, SdkError> {
        let live = lock(&self.sdk.inner.sessions).get(id).cloned();
        if let Some(entry) = live {
            return Ok(entry.session.committed_records().await?);
        }
        let id = SessionId::new(id);
        let store = &self.sdk.inner.composition.store;
        let handle = match store.open(&id, SessionAccess::Read).await {
            Ok(handle) => handle,
            Err(SessionError::NotFound { .. }) => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let records = handle.read(0, None).await;
        handle.close().await?;
        Ok(records?)
    }

    async fn get(&self, id: &str, after: Option<u64>) -> Result<Run, FleetError> {
        let log = self.stored(id).await?;
        let acceptance = journal::admission(&log).ok_or_else(FleetError::missing)?;
        if acceptance.identity.deployment_id != self.deployment {
            return Err(FleetError::missing());
        }
        Ok(Run::project(id, acceptance, &log, after))
    }

    async fn open_agent(
        &self,
        run_id: &str,
        session_id: &str,
        scope: Option<FleetTaskScope>,
    ) -> Result<Arc<SessionEntry>, SdkError> {
        if let Some(record) = lock(&self.sdk.inner.sessions).get(run_id).cloned() {
            return Ok(record);
        }
        let research_run = background_run(session_id, &self.deployment)?;
        let tools = match (&self.research, research_run, scope) {
            (Some(policy), run, None) => SessionTools::Research(run.map(|run| policy.bind(run))),
            (None, None, Some(scope)) => {
                let workspace = if scope.tracker.forge_session_id.is_some() {
                    Some(self.workspace.clone().ok_or_else(|| {
                        SdkError::validation(
                            "The current Fleet runtime cannot bind the saved Forge assignment",
                        )
                    })?)
                } else {
                    None
                };
                let workflow = self
                    .workflow
                    .as_ref()
                    .map(|workflow| workflow.bind(scope, workspace))
                    .ok_or_else(|| {
                        SdkError::validation(
                            "The current Fleet runtime cannot bind the saved task assignment",
                        )
                    })?;
                SessionTools::Workflow(workflow.tools())
            }
            (None, None, None) => SessionTools::Ordinary,
            _ => {
                return Err(SdkError::validation(
                    "The current Fleet runtime cannot bind the saved run scope",
                ));
            }
        };
        let id = SessionId::new(run_id);
        let store = &self.sdk.inner.composition.store;
        let record = if let Some(snapshot) = store.stat(&id).await? {
            let config = self.sdk.session_config()?;
            if snapshot.header.origin == Some(SessionOrigin::Subagent)
                || snapshot.header.cwd.as_deref() != Some(config.cwd.as_str())
            {
                return Err(SdkError::validation("Original Fleet workspace is required"));
            }
            self.sdk
                .inner
                .composition
                .check_workspace(Path::new(&config.cwd))?;
            let handle = store.open(&id, SessionAccess::Write).await?;
            let session = LoopSession::from_handle(handle, system_clock(), None).await?;
            self.sdk
                .attach_session(id, session, config, tools, SessionEnvironment::Local)
                .await?
        } else {
            self.sdk.create_session(run_id, tools).await?
        };
        lock(&self.sdk.inner.sessions).insert(run_id.to_owned(), Arc::clone(&record));
        Ok(record)
    }

    async fn accept(&self, submission: Submit, lookup: bool) -> Result<Receipt, FleetError> {
        let _admitting = self.sdk.inner.create_lock.lock().await;
        if self.sdk.is_shutting_down() {
            return Err(SdkError::ShuttingDown.into());
        }
        let run_id = run_id(&self.deployment, &submission.key);
        let records = self.stored(&run_id).await?;
        if let Some(accepted) = journal::admission(&records) {
            if !accepted.matches(&submission.identity, &submission.input) {
                return Err(FleetError::conflict(
                    "Operation key belongs to another request",
                ));
            }
            // A previous response may have failed after enqueue but before the
            // durability drain. Complete that drain before returning a replay.
            let live = lock(&self.sdk.inner.sessions).get(&run_id).cloned();
            if let Some(entry) = live {
                entry.session.flush().await.map_err(SdkError::from)?;
            }
            let run = Run::project(&run_id, accepted, &records, None);
            return Ok(Receipt::new(
                run_id,
                run.status_label(),
                true,
                &submission.identity,
            ));
        }
        if lookup {
            return Err(FleetError::missing());
        }
        if submission.identity.revision != self.revision {
            return Err(FleetError::conflict("DSH configuration changed"));
        }
        if !submission.supports(
            &self.provider,
            &self.model,
            self.workflow.is_some(),
            self.workspace.is_some(),
            self.research.is_some(),
        ) {
            return Err(FleetError::scope(
                "Run configuration differs from the configured DSH deployment",
            ));
        }
        let entry = self
            .open_agent(
                &run_id,
                &submission.identity.session_id,
                submission.identity.task_scope.clone(),
            )
            .await?;
        entry
            .agent
            .send(
                text_prompt(
                    &submission.input,
                    MessageSource::FleetUser(Box::new(submission.identity.clone())),
                ),
                InboxTarget::NextTurn,
                false,
            )
            .await
            .map_err(SdkError::from)?;
        // Make the acceptance durable before the agent can call the provider.
        entry.session.flush().await.map_err(SdkError::from)?;
        entry.agent.wake_pending();
        Ok(Receipt::new(run_id, "started", false, &submission.identity))
    }

    async fn respond(&self, id: &str, request_id: &str, answer: Answer) -> Result<(), FleetError> {
        let run = self.get(id, None).await?;
        if self.sdk.is_shutting_down() || run.revision != self.revision || !run.status.active() {
            return Err(FleetError::conflict(
                "Original DSH run is unavailable for the decision",
            ));
        }
        self.sdk
            .inner
            .approval
            .fleet
            .answer(id, request_id, answer)
            .await
            .map_err(|error| match error {
                DecisionError::Invalid => FleetError::bad("Decision does not match the request"),
                DecisionError::NotPending => {
                    FleetError::conflict("That request is no longer pending for this run")
                }
                DecisionError::Unavailable => FleetError::unavailable(),
            })
    }

    async fn control(&self, id: &str, stop: bool) -> Result<Run, FleetError> {
        let _admitting = self.sdk.inner.create_lock.lock().await;
        if self.sdk.is_shutting_down() {
            return Err(SdkError::ShuttingDown.into());
        }
        let saved = self.get(id, None).await?;
        if !saved.status.active() {
            return Ok(saved);
        }
        if saved.revision != self.revision {
            return Err(FleetError::conflict(
                "Original DSH configuration is required",
            ));
        }
        let entry = self
            .open_agent(id, &saved.session_id, saved.task_scope)
            .await?;
        if stop {
            entry
                .agent
                .cancel(TurnEndCancelCause::User, false)
                .await
                .map_err(SdkError::from)?;
            entry.agent.when_idle().await;
        }
        entry.session.flush().await.map_err(SdkError::from)?;
        let run = self.get(id, None).await?;
        if !stop && run.status == Status::Queued {
            entry.agent.wake_pending();
        }
        Ok(run)
    }

    async fn steer(&self, id: &str, input: &str) -> Result<(), FleetError> {
        let _admitting = self.sdk.inner.create_lock.lock().await;
        let saved = self.get(id, None).await?;
        let entry = lock(&self.sdk.inner.sessions).get(id).cloned();
        let Some(entry) = entry
            .filter(|entry| entry.agent.status() == dsh_loop::AgentStatus::Running)
            .filter(|_| saved.revision == self.revision && saved.status == Status::Running)
        else {
            return Err(FleetError::conflict(
                "Original DSH run cannot accept guidance",
            ));
        };
        entry
            .agent
            .inject(text_prompt(
                input,
                MessageSource::User {
                    client_time_zone: None,
                    rpc_id: None,
                },
            ))
            .await
            .map_err(SdkError::from)?;
        entry.session.flush().await.map_err(SdkError::from)?;
        Ok(())
    }
}

fn text_prompt(input: &str, source: MessageSource) -> UserMessage {
    UserMessage {
        id: MessageId::new(uuid::Uuid::new_v4().to_string()),
        role: UserRole::Expected,
        content: vec![ContentBlock::Text {
            text: input.to_owned(),
        }],
        source,
    }
}

#[derive(Serialize)]
struct Receipt {
    run_id: String,
    status: &'static str,
    replayed: bool,
    deployment_revision: String,
    #[serde(skip)]
    session_id: String,
}

impl Receipt {
    fn new(
        run_id: String,
        status: &'static str,
        replayed: bool,
        identity: &FleetRunIdentity,
    ) -> Self {
        Self {
            run_id,
            status,
            replayed,
            deployment_revision: identity.revision.clone(),
            session_id: identity.session_id.clone(),
        }
    }
}

fn identifier(text: &str) -> bool {
    (1..=255).contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_:.@/-".contains(&byte))
}

fn digest_len(text: &str, length: usize) -> bool {
    text.len() == length
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn digest(text: &str) -> bool {
    digest_len(text, 64)
}

fn run_id(deployment: &str, key: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(deployment);
    hash.update(b"\0");
    hash.update(key);
    format!("{FLEET_RUN_PREFIX}{:x}", hash.finalize())
}

fn valid_run_id(text: &str) -> bool {
    text.strip_prefix(FLEET_RUN_PREFIX).is_some_and(digest)
}
