//! AskUserQuestion vocabulary (`contracts/common/user-questions.json`).

use serde::{Deserialize, Deserializer, Serialize};

use crate::ids::ToolCallId;

/// One selectable option of a question (`option`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionOption {
    /// Short option label.
    pub label: String,
    /// Longer option description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Localized text: `en` is required, other locales are passed through.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalizedText {
    /// English text (required by the contract).
    pub en: String,
    /// Additional locales keyed by language tag.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Subject of an approval question (`intent.subject`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionSubject {
    /// Subject name.
    pub name: String,
    /// Subject icon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

/// Localized display strings of an approval question (`intent.display`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalDisplay {
    /// Question text.
    pub question: LocalizedText,
    /// Detail text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<LocalizedText>,
    /// Approve-button text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approve: Option<LocalizedText>,
}

/// Presentation intent of a question (`intent`); never changes the answer
/// encoding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum QuestionIntent {
    /// Review of a plan (`plan-review`).
    #[serde(rename = "plan-review")]
    PlanReview {
        /// Approve-button label.
        approve: String,
        /// Tool call the plan belongs to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<ToolCallId>,
    },
    /// Approval of a guarded action (`approval`).
    #[serde(rename = "approval")]
    Approval {
        /// Approve-button label.
        approve: String,
        /// Reject-button label.
        reject: String,
        /// Always-allow button label.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        always: Option<String>,
        /// Subject of the approval.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subject: Option<QuestionSubject>,
        /// Localized display strings.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<Box<ApprovalDisplay>>,
    },
}

/// One question of an AskUserQuestion request (`item`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuestionItem {
    /// Question id.
    pub id: String,
    /// Question text.
    pub question: String,
    /// Additional detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Short header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    /// Selectable options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<QuestionOption>>,
    /// Whether multiple options may be selected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_select: Option<bool>,
    /// Presentation intent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<QuestionIntent>,
}

/// Answer to one question (`answerItem`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnswerItem {
    /// Id of the answered question.
    pub id: String,
    /// Labels of the selected options.
    pub selected: Vec<String>,
    /// Free-form custom answer.
    #[serde(
        default,
        deserialize_with = "custom_text",
        skip_serializing_if = "Option::is_none"
    )]
    pub custom: Option<String>,
}

fn custom_text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

/// Answers to an AskUserQuestion request (`answer`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserQuestionAnswer {
    /// Per-question answers.
    pub answers: Vec<AnswerItem>,
}
