//! The blocking ask_user_question tool shared by SDK and Fleet.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dsh_loop::LoopSession;
use dsh_protocol::events::ToolError;
use dsh_protocol::fleet::{FleetInteraction, FleetQuestion};
use dsh_protocol::jsonrpc::{
    UserQuestionAskParams, UserQuestionCancelledParams, UserQuestionResult, method,
};
use dsh_protocol::message::ContentBlock;
use dsh_protocol::user_questions::{QuestionItem, QuestionOption, UserQuestionAnswer};
use dsh_tools::{CancelToken, Tool, ToolFailure, ToolRunContext};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::fleet_interactions::{Answer, FleetInteractions};
use crate::server::lock;
use crate::transport::JsonRpcPeer;

pub(crate) enum QuestionTransport {
    Fleet(Arc<FleetInteractions>),
    Sdk(Arc<Mutex<Option<JsonRpcPeer>>>),
    Unavailable,
}

pub(crate) struct QuestionTool {
    session: LoopSession,
    transport: QuestionTransport,
    schema: Map<String, Value>,
}

#[derive(Deserialize)]
struct Input {
    questions: Vec<ModelQuestion>,
}

#[derive(Deserialize)]
struct ModelQuestion {
    id: String,
    question: String,
    header: Option<String>,
    options: Option<Vec<QuestionOption>>,
    multi_select: Option<bool>,
}

impl From<ModelQuestion> for QuestionItem {
    fn from(value: ModelQuestion) -> Self {
        Self {
            id: value.id,
            question: value.question,
            header: value.header,
            options: value.options,
            multi_select: value.multi_select,
            detail: None,
            intent: None,
        }
    }
}

impl QuestionTool {
    pub(crate) fn new(session: LoopSession, transport: QuestionTransport) -> Self {
        let schema = Map::from_iter([
            ("type".to_owned(), json!("object")),
            ("required".to_owned(), json!(["questions"])),
            (
                "properties".to_owned(),
                json!({
                    "questions": {
                        "type": "array",
                        "description": "Questions to ask the user before continuing.",
                        "items": {
                            "type": "object",
                            "required": ["id", "question"],
                            "properties": {
                                "id": {"type": "string", "description": "Stable ID echoed in the answer."},
                                "question": {"type": "string", "description": "The specific question to ask."},
                                "header": {"type": "string", "description": "Optional short heading."},
                                "options": {
                                    "type": "array",
                                    "description": "Offered choices. Put the recommended choice first.",
                                    "items": {
                                        "type": "object", "required": ["label"],
                                        "properties": {"label": {"type": "string"}, "description": {"type": "string"}}
                                    }
                                },
                                "multi_select": {"type": "boolean", "description": "Allows selecting more than one choice."}
                            }
                        }
                    }
                }),
            ),
        ]);
        Self {
            session,
            transport,
            schema,
        }
    }

    pub(crate) fn available(&self) -> bool {
        !matches!(self.transport, QuestionTransport::Unavailable)
    }

    pub(crate) async fn ask(
        &self,
        params: UserQuestionAskParams,
        cancel: &CancelToken,
    ) -> Result<UserQuestionResult, ToolFailure> {
        if cancel.is_cancelled() {
            return Err(aborted());
        }
        match &self.transport {
            QuestionTransport::Fleet(fleet) => {
                // This model-facing tool only asks ordinary questions. Tool
                // elevation uses the independent approval policy and choices.
                let questions = params
                    .questions
                    .into_iter()
                    .map(|question| FleetQuestion {
                        id: question.id,
                        question: question.question,
                        detail: question.detail,
                        header: question.header,
                        options: question.options,
                        multi_select: question.multi_select.unwrap_or(false),
                        allow_custom: true,
                    })
                    .collect::<Vec<_>>();
                if serde_json::to_vec(&questions).map_or(true, |json| json.len() > 49_152) {
                    return Err(question_error(
                        "PROVIDER_ERROR",
                        "Questions exceed Fleet limits",
                    ));
                }
                let request = FleetInteraction::Question {
                    request_id: params.request_id,
                    questions,
                };
                match fleet.ask(&self.session, request, cancel).await {
                    Ok(Answer::Question(answer)) => Ok(answer),
                    _ if cancel.is_cancelled() => Err(aborted()),
                    _ => Err(provider_error()),
                }
            }
            QuestionTransport::Sdk(slot) => {
                let peer = lock(slot).clone().ok_or_else(no_provider)?;
                let request = serde_json::to_value(&params).map_err(|_| provider_error())?;
                let reply = tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        let event = UserQuestionCancelledParams {
                            request_id: params.request_id,
                            session_id: params.session_id,
                        };
                        if let Ok(value) = serde_json::to_value(event) {
                            peer.notify(method::USER_QUESTION_CANCELLED, Some(value));
                        }
                        return Err(aborted());
                    }
                    reply = peer.request(method::USER_QUESTION_ASK, request) => reply,
                }
                .map_err(|_| provider_error())?;
                if !lock(slot)
                    .as_ref()
                    .is_some_and(|attached| attached.same(&peer))
                {
                    return Err(provider_error());
                }
                serde_json::from_value(reply).map_err(|_| bad_answer())
            }
            QuestionTransport::Unavailable => Err(no_provider()),
        }
    }
}

#[async_trait]
impl Tool for QuestionTool {
    fn name(&self) -> &str {
        "ask_user_question"
    }

    fn description(&self) -> &str {
        "Ask the user a concise question when you need confirmation, a choice, or missing information before proceeding."
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.schema
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        let input: Input = serde_json::from_value(args.clone()).map_err(|_| {
            question_error(
                "BAD_QUESTION",
                "Expected a list of questions with IDs and text",
            )
        })?;
        if input.questions.is_empty() {
            return Err(question_error(
                "EMPTY_QUESTIONS",
                "ask_user_question requires at least one question",
            ));
        }
        let mut ids = HashSet::new();
        if input.questions.iter().any(|q| {
            q.id.trim().is_empty() || q.question.trim().is_empty() || !ids.insert(q.id.clone())
        }) {
            return Err(question_error(
                "BAD_QUESTION",
                "Questions require distinct IDs and non-empty text",
            ));
        }
        let params = UserQuestionAskParams {
            request_id: uuid::Uuid::new_v4().to_string(),
            session_id: self.session.id().await,
            questions: input
                .questions
                .into_iter()
                .map(QuestionItem::from)
                .collect(),
        };
        match self.ask(params, ctx.cancel_token()).await? {
            UserQuestionResult::Answer(answer) if valid_ids(&answer, &ids) => {
                serde_json::to_value(answer).map_err(|_| provider_error())
            }
            UserQuestionResult::Cancelled(value) if value.cancelled => Err(question_error(
                "ASK_CANCELLED",
                "The user dismissed the question",
            )),
            _ => Err(bad_answer()),
        }
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: value.to_string(),
        }]
    }
}

fn valid_ids(answer: &UserQuestionAnswer, ids: &HashSet<String>) -> bool {
    let answered: HashSet<_> = answer.answers.iter().map(|item| &item.id).collect();
    answer.answers.len() == ids.len()
        && answered.len() == ids.len()
        && ids.iter().all(|id| answered.contains(id))
}

fn no_provider() -> ToolFailure {
    question_error("NO_PROVIDER", "No host can answer the user question")
}

fn aborted() -> ToolFailure {
    question_error(
        "ASK_ABORTED",
        "The question was cancelled before the host answered",
    )
}

fn provider_error() -> ToolFailure {
    question_error(
        "PROVIDER_ERROR",
        "The host could not answer the user question",
    )
}

fn bad_answer() -> ToolFailure {
    question_error(
        "BAD_ANSWER",
        "The host must answer each question ID exactly once",
    )
}

fn question_error(code: &str, message: &str) -> ToolFailure {
    ToolFailure::with_info(
        message,
        ToolError {
            name: "UserQuestionError".to_owned(),
            code: code.to_owned(),
            reason: None,
        },
    )
}
