//! Durable omission of individual input-image occurrences.

use std::collections::HashSet;

use dsh_llm::error::codes;
use dsh_protocol::events::{ImageOffloadData, ImageOffloadTarget, SessionEventKind};
use dsh_protocol::ids::SessionSeq;
use dsh_protocol::llm::LlmFailure;
use dsh_protocol::message::{ContentBlock, Message};
use tokio_util::sync::CancellationToken;

use crate::error::LoopError;
use crate::session::{EventDraft, LoopSession, SurfaceFold, SurfaceNode};

pub(crate) fn required_count(failure: &LlmFailure) -> Option<u64> {
    if failure.code != codes::IMAGE_OFFLOAD_REQUIRED {
        return None;
    }
    let count = u64::try_from(failure.offload_images?).ok()?;
    (count > 0).then_some(count)
}

pub(crate) async fn commit(
    session: &LoopSession,
    surface: &SurfaceFold,
    within: Option<&[SessionSeq]>,
    count: u64,
    cancel: &CancellationToken,
) -> Result<bool, LoopError> {
    let data = choose(surface.nodes(), within, count);
    if data.targets.is_empty() {
        return Ok(false);
    }
    let changed = session
        .replace_surface(surface, cancel, |_| {
            [EventDraft::plain(SessionEventKind::ImageOffload(data))]
        })
        .await?
        .is_some();
    if changed {
        session.flush().await?;
    }
    Ok(changed)
}

fn input_content(message: &mut Message) -> Option<&mut [ContentBlock]> {
    match message {
        Message::User(message) => Some(&mut message.content),
        Message::Tool(message) => Some(&mut message.content),
        _ => None,
    }
}

/// Choose the oldest images within the failed request. Count the already
/// offloaded occurrences when determining the stable per-message index.
pub(crate) fn choose(
    nodes: &[SurfaceNode],
    within: Option<&[SessionSeq]>,
    mut remaining: u64,
) -> ImageOffloadData {
    let mut targets = Vec::new();
    let within = within.map(|seqs| seqs.iter().copied().collect::<HashSet<_>>());
    for node in nodes {
        if remaining == 0 {
            break;
        }
        if within
            .as_ref()
            .is_some_and(|seqs| !seqs.contains(&node.seq))
        {
            continue;
        }
        let content = match &node.message {
            Message::User(message) => &message.content,
            Message::Tool(message) => &message.content,
            _ => continue,
        };
        let mut indexes = Vec::new();
        for (index, block) in content
            .iter()
            .filter(|block| matches!(block, ContentBlock::Image { .. }))
            .enumerate()
        {
            if matches!(block, ContentBlock::Image { offloaded, .. } if *offloaded != Some(true)) {
                indexes.push(index as i64);
                remaining -= 1;
                if remaining == 0 {
                    break;
                }
            }
        }
        if !indexes.is_empty() {
            targets.push(ImageOffloadTarget {
                seq: node.seq,
                image_indexes: indexes,
            });
        }
    }
    ImageOffloadData { targets }
}

/// Validate the entire event before altering any node. The same projection
/// handles live writes and restores from records.
pub(crate) fn project(nodes: &mut [SurfaceNode], data: &ImageOffloadData) -> Result<(), LoopError> {
    if data.targets.is_empty() {
        return Err(invalid("targets must be nonempty"));
    }
    let mut seen = HashSet::new();
    let mut updates = Vec::with_capacity(data.targets.len());
    for target in &data.targets {
        if !seen.insert(target.seq) {
            return Err(invalid(format!("duplicate target seq {}", target.seq.0)));
        }
        let position = nodes
            .iter()
            .position(|node| node.seq == target.seq)
            .ok_or_else(|| {
                invalid(format!(
                    "target seq {} is not a current surface node",
                    target.seq.0
                ))
            })?;
        let mut message = nodes[position].message.clone();
        let content = input_content(&mut message).ok_or_else(|| {
            invalid(format!(
                "target seq {} must be user/message or tool/result",
                target.seq.0
            ))
        })?;
        offload_occurrences(content, &target.image_indexes)?;
        updates.push((position, message));
    }
    for (position, message) in updates {
        nodes[position].message = message;
    }
    Ok(())
}

fn offload_occurrences(content: &mut [ContentBlock], indexes: &[i64]) -> Result<(), LoopError> {
    if indexes.is_empty() || indexes[0] < 0 || indexes.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(invalid(
            "imageIndexes must be nonempty and strictly increasing non-negative integers",
        ));
    }
    let mut selected = indexes.iter().copied().peekable();
    let mut index = 0_i64;
    for block in content {
        if let ContentBlock::Image { offloaded, .. } = block {
            if selected.peek() == Some(&index) {
                if *offloaded == Some(true) {
                    return Err(invalid(format!("image index {index} is already offloaded")));
                }
                *offloaded = Some(true);
                selected.next();
            }
            index += 1;
        }
    }
    if let Some(missing) = selected.next() {
        return Err(invalid(format!("image index {missing} does not exist")));
    }
    Ok(())
}

fn invalid(message: impl std::fmt::Display) -> LoopError {
    LoopError::projection(format!("image/offload: {message}"))
}
