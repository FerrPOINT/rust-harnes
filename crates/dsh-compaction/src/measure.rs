//! Per-node token pricing for the compaction strategies.
//!
//! Prices use the fixed-density heuristic of the dsh-llm token meter
//! (`estimateMessage`): ceil(len/4) per text plus structural overheads. The
//! exact provider-reported usage is not per-node data (it prices a whole
//! call), so strategy decisions use the heuristic uniformly — the same
//! estimator whose prices are recorded as shadow prices on `compaction/prune`
//! and `compaction/summary` events.

use dsh_llm::meter::estimate::estimate_message;
use dsh_protocol::ids::SessionSeq;

use crate::surface::SurfaceNode;

/// Heuristic price of one surface node (`TokenMeasurement` node).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodePrice {
    /// Owning surface seq.
    pub seq: SessionSeq,
    /// Estimated tokens of the projected message.
    pub tokens: u64,
}

/// Price every surface node with the fixed heuristic (`TokenMeter.measure`
/// node list).
pub fn price_nodes(nodes: &[SurfaceNode]) -> Vec<NodePrice> {
    nodes
        .iter()
        .map(|node| NodePrice {
            seq: node.seq,
            tokens: estimate_message(&node.message) as u64,
        })
        .collect()
}

/// The estimated total of a priced surface (`TokenMeasurement.totalTokens`;
/// request-envelope tools are priced separately by the caller when it wants
/// the full request price).
pub fn total_tokens(prices: &[NodePrice]) -> u64 {
    prices.iter().map(|node| node.tokens).sum()
}
