//! Global and per-namespace revision tracking.
//!
//! A commit increments the global revision once and advances `last_changed`
//! for every namespace it touches. Namespace chains allow clients that only
//! subscribe to one namespace to detect missed events despite unrelated churn.

use std::collections::BTreeMap;

use crate::path::Namespace;

/// State needed to assign revisions to commits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RevisionState {
    global: u64,
    namespace_revisions: BTreeMap<Namespace, u64>,
}

/// Revision values assigned to one commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitRevision {
    pub global: u64,
    pub previous: BTreeMap<Namespace, u64>,
}

impl RevisionState {
    /// Creates a fresh revision state at zero.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the current global revision.
    pub fn global(&self) -> u64 {
        self.global
    }

    /// Returns the last revision that changed a namespace.
    pub fn last_changed(&self, namespace: &Namespace) -> u64 {
        self.namespace_revisions
            .get(namespace)
            .copied()
            .unwrap_or(0)
    }

    /// Returns all namespace revisions in deterministic order.
    pub fn namespace_revisions(&self) -> &BTreeMap<Namespace, u64> {
        &self.namespace_revisions
    }

    /// Assigns the next revision to a commit touching `namespaces`.
    pub fn begin_commit(&mut self, namespaces: &[Namespace]) -> CommitRevision {
        let previous = namespaces
            .iter()
            .map(|namespace| (namespace.clone(), self.last_changed(namespace)))
            .collect();
        self.global += 1;
        for namespace in namespaces {
            self.namespace_revisions
                .insert(namespace.clone(), self.global);
        }
        CommitRevision {
            global: self.global,
            previous,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_chains_detect_namespace_changes() {
        let theme = Namespace::parse("config.theme").unwrap();
        let osd = Namespace::parse("config.osd").unwrap();
        let mut revisions = RevisionState::new();

        let first = revisions.begin_commit(std::slice::from_ref(&theme));
        assert_eq!(first.global, 1);
        assert_eq!(first.previous.get(&theme), Some(&0));

        let second = revisions.begin_commit(std::slice::from_ref(&osd));
        assert_eq!(second.global, 2);
        assert_eq!(second.previous.get(&osd), Some(&0));
        assert_eq!(revisions.last_changed(&theme), 1);
        assert_eq!(revisions.last_changed(&osd), 2);

        let third = revisions.begin_commit(&[theme.clone(), osd.clone()]);
        assert_eq!(third.global, 3);
        assert_eq!(third.previous.get(&theme), Some(&1));
        assert_eq!(third.previous.get(&osd), Some(&2));
        assert_eq!(revisions.namespace_revisions().len(), 2);
        assert_eq!(revisions.namespace_revisions().get(&theme), Some(&3));
    }
}
