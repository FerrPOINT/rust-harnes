//! Plan-mode guidance and the explicit user review tool.

use std::sync::Arc;

use async_trait::async_trait;
use dsh_loop::LoopSession;
use dsh_loop::prompt::RenderedSection;
use dsh_loop::session::{EXIT_PLAN_MODE, PLAN_REVIEW_APPROVED, SessionState};
use dsh_protocol::events::ToolError;
use dsh_protocol::jsonrpc::{UserQuestionAskParams, UserQuestionResult};
use dsh_protocol::message::ContentBlock;
use dsh_protocol::user_questions::{QuestionIntent, QuestionItem, QuestionOption};
use dsh_tools::{Tool, ToolFailure, ToolRunContext};
use serde_json::{Map, Value, json};

use crate::questions::QuestionTool;

const POLICY: &str = concat!(
    "You are in plan mode. Explore the workspace with read-only operations. ",
    "Prepare the implementation, then submit the complete Markdown plan through exit_plan_mode. ",
    "A general agreement or an answer to another question leaves plan mode active. Use ",
    "exit_plan_mode as the only and final tool call in the response. Apply user feedback to the ",
    "next revision. Implementation starts in a later step after explicit approval or a user mode ",
    "switch. Include the goal, changes, edge cases, rollout and verification in the plan."
);
const POLICY_SECTION: &str = "plan:policy";
const REVIEW_ID: &str = "plan-review";
const APPROVE: &str = "Approve";
const KEEP: &str = "Keep planning";

pub(crate) fn section(state: &SessionState) -> Option<RenderedSection> {
    if state.plan.active {
        Some(RenderedSection::Active {
            name: POLICY_SECTION.into(),
            order: 500.0,
            text: POLICY.into(),
            replacement: None,
            complete: false,
        })
    } else if state
        .sections
        .sections
        .iter()
        .any(|entry| entry.name == POLICY_SECTION)
    {
        Some(RenderedSection::Retired {
            name: POLICY_SECTION.into(),
            order: 500.0,
            notice: "Plan mode has ended.".into(),
            complete: false,
        })
    } else {
        None
    }
}

pub(crate) struct PlanReview {
    session: LoopSession,
    questions: Arc<QuestionTool>,
    parameters: Map<String, Value>,
}

impl PlanReview {
    pub(crate) fn new(session: LoopSession, questions: Arc<QuestionTool>) -> Self {
        Self {
            session,
            questions,
            parameters: Map::from_iter([
                ("type".into(), json!("object")),
                ("required".into(), json!(["plan"])),
                (
                    "properties".into(),
                    json!({
                        "plan":{"type":"string","description":"The complete plan, as markdown, starting with a # heading that names it."}
                    }),
                ),
                ("additionalProperties".into(), json!(false)),
            ]),
        }
    }
}

fn plan_error(code: &str, message: impl Into<String>) -> ToolFailure {
    ToolFailure::with_info(
        message,
        ToolError {
            name: "PlanModeError".into(),
            code: code.into(),
            reason: None,
        },
    )
}

#[async_trait]
impl Tool for PlanReview {
    fn name(&self) -> &str {
        EXIT_PLAN_MODE
    }

    fn description(&self) -> &str {
        "Use only in plan mode. Present the complete plan for user review. Approval lets the next step carry out the plan. Incorporate feedback and submit a new plan when the user keeps planning."
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        if !self.session.state().await.plan.active {
            return Err(plan_error(
                "PLAN_INACTIVE",
                "exit_plan_mode is only available in plan mode",
            ));
        }
        let plan = args["plan"]
            .as_str()
            .filter(|plan| {
                plan.trim()
                    .lines()
                    .next()
                    .and_then(|line| line.strip_prefix('#'))
                    .is_some_and(|heading| {
                        heading.starts_with(char::is_whitespace) && !heading.trim().is_empty()
                    })
            })
            .ok_or_else(|| {
                plan_error(
                    "INVALID_PLAN",
                    "exit_plan_mode requires a non-empty markdown plan starting with a # heading",
                )
            })?;
        if !self.questions.available() {
            return Err(plan_error(
                "NO_PROVIDER",
                "no user-questions channel is available to review the plan; ask the user to switch the session mode instead",
            ));
        }
        let request = UserQuestionAskParams {
            request_id: uuid::Uuid::new_v4().to_string(),
            session_id: self.session.id().await,
            questions: vec![QuestionItem {
                id: REVIEW_ID.into(),
                header: Some("Plan review".into()),
                question: "Approve this plan and leave plan mode?".into(),
                detail: Some(plan.to_owned()),
                options: Some(vec![
                    QuestionOption {
                        label: APPROVE.into(),
                        description: Some(
                            "Leave plan mode; the plan is carried out from the next step.".into(),
                        ),
                    },
                    QuestionOption {
                        label: KEEP.into(),
                        description: Some(
                            "Stay in plan mode; feedback goes back to the model.".into(),
                        ),
                    },
                ]),
                multi_select: None,
                intent: Some(QuestionIntent::PlanReview {
                    approve: APPROVE.into(),
                    call_id: Some(ctx.execution().call_id().clone()),
                }),
            }],
        };
        match self.questions.ask(request, ctx.cancel_token()).await? {
            UserQuestionResult::Cancelled(value) if value.cancelled => {
                ctx.conclude_turn();
                Ok(json!({"approved":false}))
            }
            UserQuestionResult::Answer(answer) => {
                let [item] = answer.answers.as_slice() else {
                    return Err(plan_error(
                        "BAD_ANSWER",
                        "The host must answer the plan review exactly once",
                    ));
                };
                if item.id != REVIEW_ID {
                    return Err(plan_error(
                        "BAD_ANSWER",
                        "The host must answer the plan review exactly once",
                    ));
                }
                if item.selected == [APPROVE] && item.custom.is_none() {
                    return Ok(json!({"approved":true}));
                }
                let text = match item.custom.as_deref().filter(|text| !text.is_empty()) {
                    Some(feedback) => {
                        format!("The user chose to keep planning; their feedback: {feedback}")
                    }
                    None => {
                        "The user chose to keep planning; revise the plan and present it again."
                            .into()
                    }
                };
                Err(plan_error("PLAN_REVISION_REQUESTED", text))
            }
            _ => Err(plan_error(
                "BAD_ANSWER",
                "The host must answer the plan review exactly once",
            )),
        }
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        let text = if value["approved"] == true {
            "Plan approved — plan mode exited; carry out the plan starting with your next step."
        } else {
            "The user dismissed the plan review to reply in their own words; plan mode remains active."
        };
        vec![ContentBlock::Text { text: text.into() }]
    }

    fn presentation_meta(&self, _args: &Value, value: &Value) -> Option<Value> {
        (value["approved"] == true).then(|| json!({(PLAN_REVIEW_APPROVED):true}))
    }
}
