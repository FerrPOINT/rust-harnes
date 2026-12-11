//! The strategy input vocabulary: the current model-visible surface.
//!
//! Strategies never read the raw session log; they price and select over the
//! current surface — the message-bearing events (`system/message`,
//! `developer/message`, `user/message`, `assistant/message`, `tool/result`)
//! after every committed `surfaceOp` — supplied by the caller in model-visible
//! order. The loop owns the incremental fold (`dsh-loop` `SurfaceFold`);
//! replay of a raw log into nodes lives with the reader that needs it.

use dsh_protocol::ids::SessionSeq;
use dsh_protocol::message::Message;

/// One node of the current session surface: the owning event seq and the
/// projected message (`deriveEventMessage`).
#[derive(Debug, Clone, PartialEq)]
pub struct SurfaceNode {
    /// Seq of the event that placed this node on the surface.
    pub seq: SessionSeq,
    /// The message this node projects into the next request.
    pub message: Message,
}

impl SurfaceNode {
    /// Wrap one projected message with its owning seq.
    pub fn new(seq: SessionSeq, message: Message) -> Self {
        Self { seq, message }
    }
}
