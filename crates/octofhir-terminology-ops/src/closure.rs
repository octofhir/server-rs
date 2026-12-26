use std::collections::{HashMap, HashSet};

/// A closure table storing transitive relationships between concepts.
#[derive(Debug, Clone, Default)]
pub struct ClosureTable {
    /// Version counter for the closure table
    pub version: u64,
    /// All concepts in the closure (code -> system)
    pub concepts: HashMap<String, String>,
    /// Subsumption relationships: parent -> set of children
    pub subsumes: HashMap<String, HashSet<String>>,
    /// Reverse relationships: child -> set of parents
    pub subsumed_by: HashMap<String, HashSet<String>>,
}

impl ClosureTable {
    /// Create a new empty closure table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a concept to the closure table with its relationships.
    pub fn add_concept(&mut self, code: &str, system: &str, parents: Vec<String>) {
        self.version += 1;
        self.concepts.insert(code.to_string(), system.to_string());

        // Add subsumption relationships
        for parent in parents {
            self.subsumes
                .entry(parent.clone())
                .or_default()
                .insert(code.to_string());

            self.subsumed_by
                .entry(code.to_string())
                .or_default()
                .insert(parent);
        }
    }

    /// Get the transitive closure for a concept (all ancestors).
    pub fn get_ancestors(&self, code: &str) -> HashSet<String> {
        let mut ancestors = HashSet::new();
        let mut to_visit = vec![code.to_string()];
        let mut visited = HashSet::new();

        while let Some(current) = to_visit.pop() {
            if visited.contains(&current) {
                continue;
            }
            visited.insert(current.clone());

            if let Some(parents) = self.subsumed_by.get(&current) {
                for parent in parents {
                    ancestors.insert(parent.clone());
                    to_visit.push(parent.clone());
                }
            }
        }

        ancestors
    }

    /// Get all descendants of a concept.
    pub fn get_descendants(&self, code: &str) -> HashSet<String> {
        let mut descendants = HashSet::new();
        let mut to_visit = vec![code.to_string()];
        let mut visited = HashSet::new();

        while let Some(current) = to_visit.pop() {
            if visited.contains(&current) {
                continue;
            }
            visited.insert(current.clone());

            if let Some(children) = self.subsumes.get(&current) {
                for child in children {
                    descendants.insert(child.clone());
                    to_visit.push(child.clone());
                }
            }
        }

        descendants
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_closure_table_basic() {
        let mut table = ClosureTable::new();

        // Add concepts with hierarchy: A -> B -> C
        table.add_concept("B", "http://example.org", vec!["A".to_string()]);
        table.add_concept("C", "http://example.org", vec!["B".to_string()]);

        assert_eq!(table.concepts.len(), 2);
        assert_eq!(table.version, 2);

        // Check ancestors of C
        let ancestors = table.get_ancestors("C");
        assert!(ancestors.contains("B"));
        assert!(ancestors.contains("A"));

        // Check descendants of A
        let descendants = table.get_descendants("A");
        assert!(descendants.contains("B"));
        assert!(descendants.contains("C"));
    }

    #[test]
    fn test_closure_table_multiple_parents() {
        let mut table = ClosureTable::new();

        // Diamond hierarchy: A, B -> C (C has two parents)
        table.add_concept(
            "C",
            "http://example.org",
            vec!["A".to_string(), "B".to_string()],
        );

        let ancestors = table.get_ancestors("C");
        assert!(ancestors.contains("A"));
        assert!(ancestors.contains("B"));
    }
}
