//! Locale-owned sandbox approval text (port of
//! `packages/sandbox/sandbox/src/locales.ts`); audit inputs stay verbatim in
//! every translation.

use serde::Serialize;

use crate::escalation::EscalationEnvironment;

/// Translations of one escalation prompt for the Client localized-text
/// resolver. `en` is the required base locale; every field is always
/// populated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalizedReason {
    /// English.
    pub en: String,
    /// Chinese.
    pub zh: String,
    /// Japanese.
    pub ja: String,
    /// Spanish.
    pub es: String,
    /// French.
    pub fr: String,
    /// German.
    pub de: String,
    /// Russian.
    pub ru: String,
    /// Portuguese.
    pub pt: String,
}

/// The prompt of a call on this host, per locale.
fn escalation(mode: &str, justification: &str) -> LocalizedReason {
    LocalizedReason {
        en: format!("Allow this operation with {mode} permissions: {justification}"),
        zh: format!("允许本次操作使用 {mode} 权限：{justification}"),
        ja: format!("{mode} 権限でこの操作を許可します：{justification}"),
        es: format!("Permitir esta operación con permisos {mode}: {justification}"),
        fr: format!("Autoriser cette opération avec les permissions {mode} : {justification}"),
        de: format!("Diesen Vorgang mit {mode}-Berechtigungen zulassen: {justification}"),
        ru: format!("Разрешить эту операцию с правами {mode}: {justification}"),
        pt: format!("Permitir esta operação com permissões {mode}: {justification}"),
    }
}

/// The prompt of a call in a named execution environment, per locale.
fn escalation_in(mode: &str, host: &str, directory: &str, justification: &str) -> LocalizedReason {
    LocalizedReason {
        en: format!(
            "Allow this operation on {host} in {directory} with {mode} permissions: {justification}"
        ),
        zh: format!("允许本次操作在 {host} 的 {directory} 中使用 {mode} 权限：{justification}"),
        ja: format!(
            "{mode} 権限で {host} の {directory} におけるこの操作を許可します：{justification}"
        ),
        es: format!(
            "Permitir esta operación en {host} dentro de {directory} con permisos {mode}: {justification}"
        ),
        fr: format!(
            "Autoriser cette opération sur {host} dans {directory} avec les permissions {mode} : {justification}"
        ),
        de: format!(
            "Diesen Vorgang auf {host} in {directory} mit {mode}-Berechtigungen zulassen: {justification}"
        ),
        ru: format!(
            "Разрешить эту операцию на {host} в {directory} с правами {mode}: {justification}"
        ),
        pt: format!(
            "Permitir esta operação em {host} dentro de {directory} com permissões {mode}: {justification}"
        ),
    }
}

/// Build translations for the localized-text resolver (TS
/// `escalationDisplayReason`). The raw model justification and the
/// environment naming are preserved verbatim in every translation.
pub fn escalation_display_reason(
    mode: &str,
    justification: &str,
    environment: Option<&EscalationEnvironment>,
) -> LocalizedReason {
    match environment {
        None => escalation(mode, justification),
        Some(environment) => escalation_in(
            mode,
            &environment.name,
            &environment.directory,
            justification,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Characters a template or a translation could mangle, which every
    /// locale must keep as the model and the provider wrote them.
    const JUSTIFICATION: &str = "rebuild `$TARGET` under ~/.cache — 缓存 & \"quotes\"";

    #[test]
    fn translates_a_local_call_keeping_the_justification_verbatim() {
        let texts = escalation_display_reason("workspace-write", JUSTIFICATION, None);
        assert_eq!(
            texts.en,
            format!("Allow this operation with workspace-write permissions: {JUSTIFICATION}")
        );
        assert_eq!(
            texts.zh,
            format!("允许本次操作使用 workspace-write 权限：{JUSTIFICATION}")
        );
        assert_eq!(
            texts.ja,
            format!("workspace-write 権限でこの操作を許可します：{JUSTIFICATION}")
        );
        for text in [
            &texts.en, &texts.zh, &texts.ja, &texts.es, &texts.fr, &texts.de, &texts.ru, &texts.pt,
        ] {
            assert!(text.contains("workspace-write"));
            assert!(text.ends_with(JUSTIFICATION));
        }
    }

    #[test]
    fn names_the_environment_and_its_directory_in_every_locale() {
        let environment = EscalationEnvironment {
            name: "GPU box (eu-1)".to_string(),
            directory: "/srv/工作 dir".to_string(),
        };
        let texts =
            escalation_display_reason("danger-full-access", JUSTIFICATION, Some(&environment));
        let local = escalation_display_reason("danger-full-access", JUSTIFICATION, None);
        assert_eq!(
            texts.en,
            format!(
                "Allow this operation on GPU box (eu-1) in /srv/工作 dir with danger-full-access permissions: {JUSTIFICATION}"
            )
        );
        assert_eq!(
            texts.zh,
            format!(
                "允许本次操作在 GPU box (eu-1) 的 /srv/工作 dir 中使用 danger-full-access 权限：{JUSTIFICATION}"
            )
        );
        for text in [
            &texts.en, &texts.zh, &texts.ja, &texts.es, &texts.fr, &texts.de, &texts.ru, &texts.pt,
        ] {
            assert!(text.contains("danger-full-access"));
            assert!(text.contains("GPU box (eu-1)"));
            assert!(text.contains("/srv/工作 dir"));
            assert!(text.ends_with(JUSTIFICATION));
        }
        assert_ne!(texts, local);
    }
}
