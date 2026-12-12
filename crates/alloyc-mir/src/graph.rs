use rustc_hash::{FxHashMap, FxHashSet};

/// One top-level statement in the MIR def-use graph.
#[derive(Debug, Clone)]
pub struct StmtNode {
    pub index: usize,
    pub start: usize,
    pub end: usize,
    pub decls: Vec<String>,
    pub refs: FxHashSet<String>,
    pub is_root: bool,
    pub belongs_to_erased_pkg: bool,
    pub is_decl_stmt: bool,
}

/// O(V + E) backwards reachability graph over top-level bundle statements.
#[derive(Debug)]
pub struct ReachabilityGraph {
    pub nodes: Vec<StmtNode>,
    pub defs_by_name: FxHashMap<String, Vec<usize>>,
}

impl ReachabilityGraph {
    pub fn build(nodes: Vec<StmtNode>) -> Self {
        let mut defs_by_name: FxHashMap<String, Vec<usize>> = FxHashMap::default();
        for node in &nodes {
            for d in &node.decls {
                defs_by_name.entry(d.clone()).or_default().push(node.index);
            }
        }
        Self { nodes, defs_by_name }
    }

    /// Compute the exact set of live statement indices reachable from `is_root` nodes,
    /// enforcing the zero-ReferenceError invariant: any kept non-erased statement also
    /// marks all of its transitive dependencies live!
    pub fn compute_live_set(&self, has_provenance: bool) -> FxHashSet<usize> {
        let mut live = FxHashSet::default();
        let mut queue = Vec::new();

        for node in &self.nodes {
            if node.is_root {
                live.insert(node.index);
                queue.push(node.index);
            }
        }

        self.run_bfs(&mut live, &mut queue);

        if has_provenance {
            let mut extra_roots = Vec::new();
            for node in &self.nodes {
                if live.contains(&node.index) || node.belongs_to_erased_pkg {
                    continue;
                }
                // Dead user declaration referencing an erased package -> safe to delete!
                let refs_erased = node.refs.iter().any(|r| {
                    self.defs_by_name.get(r).is_some_and(|def_indices| {
                        def_indices
                            .iter()
                            .any(|&def_idx| self.nodes[def_idx].belongs_to_erased_pkg)
                    })
                });
                if node.is_decl_stmt && refs_erased {
                    continue;
                }
                live.insert(node.index);
                extra_roots.push(node.index);
            }
            if !extra_roots.is_empty() {
                self.run_bfs(&mut live, &mut extra_roots);
            }
        }

        live
    }

    fn run_bfs(&self, live: &mut FxHashSet<usize>, queue: &mut Vec<usize>) {
        while let Some(idx) = queue.pop() {
            for r in &self.nodes[idx].refs {
                if let Some(def_indices) = self.defs_by_name.get(r) {
                    for &def_idx in def_indices {
                        if live.insert(def_idx) {
                            queue.push(def_idx);
                        }
                    }
                }
            }
        }
    }
}
