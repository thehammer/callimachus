//! `about`: what the latest build knows about one address.
//!
//! An address inside a routine resolves to that routine and the block holding
//! it, not only an address that is a routine's entry. A routine the code map
//! gave no block (a size-1 function can be one) still has one block: the
//! routine itself.

use serde_json::{Value, json};

use super::snapshot::{Block, Routine, Snapshot, fmt_addr};

/// The routine and block holding an address.
pub struct About<'a> {
    pub address: u64,
    pub routine: &'a Routine,
    /// The block holding the address, or the routine's only block.
    pub block: Option<&'a Block>,
    /// The block when the routine has none of its own: its whole extent.
    pub whole_routine: Option<(u64, u64)>,
}

/// The routine holding `address` by range first, then by block extent.
pub fn about(s: &Snapshot, address: u64) -> Option<About<'_>> {
    let routine = s
        .routines
        .iter()
        .find(|r| r.ranges.iter().any(|&(a, b)| a <= address && address <= b))
        .or_else(|| {
            s.routines.iter().find(|r| {
                r.blocks
                    .iter()
                    .any(|&b| s.blocks[b].start <= address && address <= s.blocks[b].end)
            })
        })?;
    let block = routine
        .blocks
        .iter()
        .map(|&b| &s.blocks[b])
        .find(|b| b.start <= address && address <= b.end)
        .or_else(|| (routine.blocks.len() == 1).then(|| &s.blocks[routine.blocks[0]]));
    let whole_routine = (block.is_none() && routine.blocks.is_empty()).then(|| {
        let lo = routine
            .ranges
            .iter()
            .map(|r| r.0)
            .min()
            .unwrap_or(routine.address);
        let hi = routine
            .ranges
            .iter()
            .map(|r| r.1)
            .max()
            .unwrap_or(routine.address);
        (lo, hi)
    });
    Some(About {
        address,
        routine,
        block,
        whole_routine,
    })
}

impl About<'_> {
    pub fn to_json(&self) -> Value {
        let block = match (self.block, self.whole_routine) {
            (Some(b), _) => Some((b.start, b.end, b.reached)),
            (None, Some((a, b))) => Some((a, b, self.routine.reached)),
            _ => None,
        };
        json!({
            "address": fmt_addr(self.address),
            "routine": {
                "address": fmt_addr(self.routine.address),
                "name": self.routine.name,
                "entity_id": self.routine.entity_id,
                "reached": self.routine.reached,
                "player_facing": self.routine.player_facing,
                "player_facing_basis": self.routine.player_facing_basis,
            },
            "block": block.map(|(start, end, reached)| json!({
                "start": fmt_addr(start),
                "end": fmt_addr(end),
                "status": if reached { "reached" } else { "static-only" },
            })),
        })
    }

    pub fn to_text(&self) -> String {
        let r = self.routine;
        let mut out = format!(
            "{} is in routine {} @ {} ({})\n",
            fmt_addr(self.address),
            r.name,
            fmt_addr(r.address),
            if r.reached { "reached" } else { "static-only" }
        );
        let block = match (self.block, self.whole_routine) {
            (Some(b), _) => Some((b.start, b.end, b.reached)),
            (None, Some((a, b))) => Some((a, b, r.reached)),
            _ => None,
        };
        match block {
            Some((a, b, reached)) => out.push_str(&format!(
                "block {}-{} ({})\n",
                fmt_addr(a),
                fmt_addr(b),
                if reached { "reached" } else { "static-only" }
            )),
            None => out.push_str("not inside any of its blocks\n"),
        }
        if r.player_facing {
            let basis: Vec<String> = r.player_facing_basis.iter().map(|b| b.text()).collect();
            out.push_str(&format!("player-facing by {}\n", basis.join(", ")));
        }
        out
    }
}
