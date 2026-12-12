use rustc_hash::FxHashMap;

/// Zero-allocation stack-undo lexical scope tracker for Oxc AST visitors.
///
/// Borrows `&'a str` directly from the Oxc AST bump arena and maintains an
/// undo log so entering/exiting any function, arrow, block, `for`, or `catch`
/// scope is O(new_bindings) with **zero `HashSet::clone()`** and **zero heap
/// `String` allocations**.
#[derive(Default)]
pub struct ScopeStack<'a> {
    counts: FxHashMap<&'a str, u32>,
    undo: Vec<&'a str>,
}

impl<'a> ScopeStack<'a> {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn mark(&self) -> usize {
        self.undo.len()
    }

    #[inline]
    pub fn push(&mut self, name: &'a str) {
        self.undo.push(name);
        *self.counts.entry(name).or_insert(0) += 1;
    }

    #[inline]
    pub fn push_if<F: FnOnce(&str) -> bool>(&mut self, name: &'a str, predicate: F) {
        if predicate(name) {
            self.push(name);
        }
    }

    #[inline]
    pub fn pop_to(&mut self, mark: usize) {
        while self.undo.len() > mark {
            if let Some(name) = self.undo.pop() {
                if let Some(c) = self.counts.get_mut(name) {
                    if *c <= 1 {
                        self.counts.remove(name);
                    } else {
                        *c -= 1;
                    }
                }
            }
        }
    }

    #[inline]
    pub fn is_shadowed(&self, name: &str) -> bool {
        self.counts.contains_key(name)
    }
}
