//! Discovery through the parent-owned catalogs of a durable subagent tree.

use std::collections::HashSet;

use dsh_protocol::events::{SessionEventKind, SubagentCatalogData, SubagentCatalogMode};
use dsh_protocol::ids::SessionId;
use dsh_protocol::session::{SessionHeader, SessionOrigin, SessionRecord};

use crate::{SessionAccess, SessionError, SessionStore};

/// Why an edge cannot be explored as a supported local session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchDiagnostic {
    /// Damaged catalog or conflicting child identity.
    Corrupt,
    /// Unknown catalog mode or an unsupported journal.
    Unsupported,
    /// A referenced local journal could not be opened or read.
    Unavailable,
}

/// One child or diagnostic in parent catalog order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentBranch {
    /// Parent's durable description of this child.
    pub child: SubagentCatalogData,
    /// A name relative to the root, absent through an unnamed historical edge.
    pub path: Option<String>,
    /// Failed or unsupported branches retain their catalog identity.
    pub diagnostic: Option<BranchDiagnostic>,
}

/// Read the tree from its root using each parent's own catalog. A local
/// child's identity must agree with the parent record before reading its
/// catalog. External children have no local subtree.
pub async fn list_subagent_descendants(
    store: &dyn SessionStore,
    root: &SessionId,
) -> Result<Vec<SubagentBranch>, SessionError> {
    let catalog = read_catalog(store, root, None).await?;
    let mut pending = Vec::new();
    push_children(&mut pending, root, Some(""), catalog);
    let mut visited = HashSet::from([root.clone()]);
    let mut result = Vec::new();
    while let Some((parent, child, path)) = pending.pop() {
        if visited.contains(&child.child_id) {
            continue;
        }
        let descendants = match child.mode {
            SubagentCatalogMode::External => Ok(Vec::new()),
            _ => read_catalog(store, &child.child_id, Some((&parent, &child))).await,
        };
        let diagnostic = match descendants {
            Ok(catalog) => {
                visited.insert(child.child_id.clone());
                push_children(&mut pending, &child.child_id, path.as_deref(), catalog);
                (child.mode == SubagentCatalogMode::Unknown)
                    .then_some(BranchDiagnostic::Unsupported)
            }
            Err(error) => Some(match error {
                SessionError::Corruption(_) | SessionError::Record(_) => BranchDiagnostic::Corrupt,
                SessionError::FormatUnsupported(_) | SessionError::Migration(_) => {
                    BranchDiagnostic::Unsupported
                }
                _ => BranchDiagnostic::Unavailable,
            }),
        };
        result.push(SubagentBranch {
            child,
            path,
            diagnostic,
        });
    }
    Ok(result)
}

type PendingBranch = (SessionId, SubagentCatalogData, Option<String>);

fn push_children(
    pending: &mut Vec<PendingBranch>,
    parent: &SessionId,
    parent_path: Option<&str>,
    children: Vec<SubagentCatalogData>,
) {
    pending.extend(children.into_iter().rev().map(|child| {
        let path = match (parent_path, child.name.as_deref()) {
            (Some(""), Some(name)) => Some(name.to_owned()),
            (Some(path), Some(name)) => Some(format!("{path}/{name}")),
            _ => None,
        };
        (parent.clone(), child, path)
    }));
}

async fn read_catalog(
    store: &dyn SessionStore,
    id: &SessionId,
    expected: Option<(&SessionId, &SubagentCatalogData)>,
) -> Result<Vec<SubagentCatalogData>, SessionError> {
    if expected.is_some() {
        let snapshot = store
            .stat(id)
            .await?
            .ok_or_else(|| SessionError::NotFound {
                session_id: id.as_str().to_owned(),
            })?;
        verify_identity(&snapshot.header, id, expected)?;
    }
    let handle = store.open(id, SessionAccess::Read).await?;
    let records = match verify_identity(handle.header(), id, expected) {
        Ok(()) => handle.read(handle.inherited_event_count(), None).await,
        Err(error) => Err(error),
    };
    let close = handle.close().await;
    let records = records?;
    close?;
    catalog_entries(records)
}

fn verify_identity(
    header: &SessionHeader,
    id: &SessionId,
    expected: Option<(&SessionId, &SubagentCatalogData)>,
) -> Result<(), SessionError> {
    let authorized = match expected {
        Some((parent, child)) => {
            header.origin == Some(SessionOrigin::Subagent)
                && header.parent_session.as_ref() == Some(parent)
                && header.created_at == child.child_created_at
        }
        None => header.origin != Some(SessionOrigin::Subagent),
    };
    if authorized && &header.id == id {
        Ok(())
    } else {
        Err(SessionError::Corruption(format!(
            "session {id:?} does not match the catalog owner and child identity"
        )))
    }
}

fn catalog_entries(records: Vec<SessionRecord>) -> Result<Vec<SubagentCatalogData>, SessionError> {
    let mut children = Vec::new();
    for record in records {
        let SessionRecord::Event(event) = record else {
            continue;
        };
        let SessionEventKind::SubagentCatalog(child) = event.kind else {
            continue;
        };
        validate_child(&child)?;
        children.push(child);
    }
    Ok(children)
}

fn validate_child(child: &SubagentCatalogData) -> Result<(), SessionError> {
    let supported = match child.mode {
        SubagentCatalogMode::OneShot => matches!(child.version, 0 | 1) && child.name.is_none(),
        SubagentCatalogMode::Unknown => child.version == 1 && child.name.is_none(),
        SubagentCatalogMode::Continuable => {
            child.label.is_some()
                && match child.version {
                    0 | 1 => child.name.is_none(),
                    3 => child.name.as_deref().is_some_and(valid_subagent_name),
                    _ => false,
                }
        }
        SubagentCatalogMode::External => match child.version {
            2 => child.name.is_none(),
            3 => child.name.as_deref().is_some_and(valid_subagent_name),
            _ => false,
        },
    };
    if supported && child.child_created_at.0 >= 0 {
        return Ok(());
    }
    if child.version > 3 {
        return Err(SessionError::FormatUnsupported(format!(
            "unsupported subagent catalog version {}",
            child.version
        )));
    }
    Err(SessionError::Corruption(format!(
        "invalid subagent catalog entry for {:?}",
        child.child_id
    )))
}

/// Whether a catalog name is a single model-facing subagent address component.
pub fn valid_subagent_name(name: &str) -> bool {
    name != "lead"
        && name.len() <= 32
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}
