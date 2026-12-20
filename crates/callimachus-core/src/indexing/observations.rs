//! Observation lines for the `observed` grounding mode: what recorded
//! evidence runs showed about one routine, rendered as a few stable lines.
//!
//! The lines come from the corpus's latest knowledge-base snapshot (see
//! `docs/knowledge-base.md`). They must change only when the *qualitative*
//! picture changes (a new state, a newly reached block, a new calling
//! routine), because the grounding hash covers them and a changed hash makes
//! the LLM passes re-derive the entity. So they never carry frame numbers, run
//! ids, run counts or frame counts, and instruction addresses are omitted.

use std::collections::HashMap;

use crate::kb::snapshot::{Routine, Snapshot, fmt_addr};

/// Sub-header of the observation section.
pub const SUBHEADER: &str = "Observed in recorded runs (absence is not proof):";
/// Most observation lines for one entity.
pub const MAX_OBSERVATION_LINES: usize = 6;
/// Most characters in the observation section (sub-header included).
pub const OBSERVATION_BUDGET: usize = 800;

const MAX_RANGES: usize = 4;
const MAX_ROUTINES: usize = 4;
const MAX_TABLES: usize = 3;

/// The latest snapshot indexed for per-entity lookups.
pub struct Observations {
    snapshot: Snapshot,
    by_entity: HashMap<String, usize>,
    by_address: HashMap<u64, usize>,
}

/// True when the snapshot has at least one resolved run: only then do
/// observations mean anything.
pub fn has_resolved_run(snapshot: &Snapshot) -> bool {
    snapshot.runs.iter().any(|r| r.resolved())
}

impl Observations {
    pub fn new(mut snapshot: Snapshot) -> Self {
        // The per-run block rows are large and not needed here.
        snapshot.observations = Vec::new();
        let mut by_entity = HashMap::new();
        let mut by_address = HashMap::new();
        for (i, r) in snapshot.routines.iter().enumerate() {
            by_entity.insert(r.entity_id.clone(), i);
            by_address.insert(r.address, i);
        }
        Self {
            snapshot,
            by_entity,
            by_address,
        }
    }

    /// The observation section for an entity: the sub-header and its lines,
    /// within the section's own budget; empty when there is nothing to say.
    pub fn section(&self, entity_id: &str) -> String {
        let lines = self.lines(entity_id);
        if lines.is_empty() {
            return String::new();
        }
        let mut out = String::from(SUBHEADER);
        for line in lines.into_iter().take(MAX_OBSERVATION_LINES) {
            if out.len() + 1 + line.len() > OBSERVATION_BUDGET {
                break;
            }
            out.push('\n');
            out.push_str(&line);
        }
        if out == SUBHEADER { String::new() } else { out }
    }

    /// The observation lines of an entity, in order, not yet budgeted.
    pub fn lines(&self, entity_id: &str) -> Vec<String> {
        let Some(&i) = self.by_entity.get(entity_id) else {
            return Vec::new();
        };
        let routine = &self.snapshot.routines[i];
        let mut lines = Vec::new();
        if !routine.reached {
            lines.push("- never observed running in any recorded run".to_string());
        } else if let Some(line) = self.state_line(routine) {
            lines.push(line);
        }
        if routine.reached {
            lines.extend(self.block_line(routine));
            lines.extend(self.entered_line(routine));
            lines.extend(self.dispatch_line(routine));
        }
        lines.extend(topic_line(routine));
        lines
    }

    fn state_line(&self, routine: &Routine) -> Option<String> {
        if self.snapshot.states.is_empty() {
            return None;
        }
        let mut states = routine.states.clone();
        states.sort();
        states.dedup();
        Some(if states.is_empty() {
            "- observed running in no named state".to_string()
        } else {
            format!("- observed running in states: {}", states.join(", "))
        })
    }

    fn block_line(&self, routine: &Routine) -> Option<String> {
        let blocks: Vec<_> = routine
            .blocks
            .iter()
            .map(|&b| &self.snapshot.blocks[b])
            .filter(|b| !b.pseudo)
            .collect();
        if blocks.is_empty() {
            return None;
        }
        let reached = blocks.iter().filter(|b| b.reached).count();
        let mut line = format!("- blocks: {reached} of {} reached", blocks.len());
        let mut unreached: Vec<(u64, u64)> = blocks
            .iter()
            .filter(|b| !b.reached)
            .map(|b| (b.start, b.end))
            .collect();
        unreached.sort();
        let mut merged: Vec<(u64, u64)> = Vec::new();
        for (start, end) in unreached {
            match merged.last_mut() {
                Some(last) if start <= last.1.saturating_add(1) => last.1 = last.1.max(end),
                _ => merged.push((start, end)),
            }
        }
        if !merged.is_empty() {
            let shown: Vec<String> = merged
                .iter()
                .take(MAX_RANGES)
                .map(|&(a, b)| format!("{}-{}", fmt_addr(a), fmt_addr(b)))
                .collect();
            line.push_str(&format!("; never reached: {}", shown.join(", ")));
            line.push_str(&more(merged.len(), MAX_RANGES));
        }
        Some(line)
    }

    fn entered_line(&self, routine: &Routine) -> Option<String> {
        let callers: Vec<&Routine> = routine
            .entered_by
            .iter()
            .filter_map(|a| self.by_address.get(a))
            .map(|&i| &self.snapshot.routines[i])
            .collect();
        if callers.is_empty() {
            return routine
                .entered_by_interrupt
                .then(|| "- entered by interrupt".to_string());
        }
        let shown: Vec<String> = callers
            .iter()
            .take(MAX_ROUTINES)
            .map(|c| format!("{} ({})", c.name, fmt_addr(c.address)))
            .collect();
        Some(format!(
            "- entered from routines: {}{}",
            shown.join(", "),
            more(callers.len(), MAX_ROUTINES)
        ))
    }

    fn dispatch_line(&self, routine: &Routine) -> Option<String> {
        let mut tables = Vec::new();
        for table in &self.snapshot.dispatch {
            let hit: Vec<u32> = table
                .targets
                .iter()
                .enumerate()
                .filter(|(i, t)| {
                    **t == Some(routine.address) && table.observed.contains(&(*i as u32))
                })
                .map(|(i, _)| i as u32)
                .collect();
            if !hit.is_empty() {
                tables.push(format!(
                    "table {} (indices observed: {})",
                    fmt_addr(table.address),
                    index_ranges(&hit)
                ));
            }
        }
        if tables.is_empty() {
            return None;
        }
        let total = tables.len();
        tables.truncate(MAX_TABLES);
        Some(format!(
            "- dispatched through {}{}",
            tables.join("; "),
            more(total, MAX_TABLES)
        ))
    }
}

fn topic_line(routine: &Routine) -> Option<String> {
    if routine.topics.is_empty() {
        return None;
    }
    let mut topics: Vec<_> = routine.topics.iter().collect();
    topics.sort_by(|a, b| a.topic.cmp(&b.topic).then(a.basis.cmp(&b.basis)));
    let shown: Vec<String> = topics
        .iter()
        .map(|t| format!("{} (by {})", t.topic, t.basis))
        .collect();
    Some(format!("- topics: {}", shown.join(", ")))
}

/// `" and N more"` when `total` exceeds `shown`, else empty.
fn more(total: usize, shown: usize) -> String {
    if total > shown {
        format!(" and {} more", total - shown)
    } else {
        String::new()
    }
}

/// Sorted indices as `0-3, 5, 7-8`.
fn index_ranges(indices: &[u32]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < indices.len() {
        let mut j = i;
        while j + 1 < indices.len() && indices[j + 1] == indices[j] + 1 {
            j += 1;
        }
        parts.push(if j > i {
            format!("{}-{}", indices[i], indices[j])
        } else {
            indices[i].to_string()
        });
        i = j + 1;
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_ranges_collapse_runs() {
        assert_eq!(index_ranges(&[0, 1, 2, 3]), "0-3");
        assert_eq!(index_ranges(&[0, 2, 5, 6]), "0, 2, 5-6");
        assert_eq!(index_ranges(&[4]), "4");
    }

    #[test]
    fn more_names_the_remainder() {
        assert_eq!(more(4, 4), "");
        assert_eq!(more(7, 4), " and 3 more");
    }
}
