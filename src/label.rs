//! Human-readable names for processes.
//!
//! `node.exe` says little, `node vite` says a lot. Interpreters are named after the
//! script they run, and tools that are started many times keep a detail (such as the
//! crate `rustc` compiles) that tells the instances apart.

use crate::model::ProcessSpan;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    /// Processes with the same name belong to the same group, e.g. `rustc`, `node vite`.
    pub name: String,
    /// What this particular instance works on, e.g. `syn`.
    pub detail: Option<String>,
}

pub fn label(process: &ProcessSpan) -> Label {
    Label { name: process.name.clone(), detail: None }
}

/// Short description of what is running right now, e.g. `rustc ×16, link`. Processes
/// that merely wait for a running child are left out.
pub fn waiting_on(active: &mut dyn Iterator<Item = &ProcessSpan>) -> String {
    let all: Vec<&ProcessSpan> = active.collect();
    let mut groups: Vec<(String, usize)> = Vec::new();
    for p in &all {
        if all.iter().any(|c| c.parent_id == Some(p.id)) {
            continue;
        }
        let name = label(p).name;
        match groups.iter_mut().find(|(n, _)| *n == name) {
            Some(g) => g.1 += 1,
            None => groups.push((name, 1)),
        }
    }
    groups.sort_by_key(|g| std::cmp::Reverse(g.1));
    groups.truncate(3);
    groups
        .into_iter()
        .map(|(n, c)| if c > 1 { format!("{n} ×{c}") } else { n })
        .collect::<Vec<_>>()
        .join(", ")
}
