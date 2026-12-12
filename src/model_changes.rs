//! Model-only line decorations. Deleted text never goes into the live buffer.
use similar::{ChangeTag, TextDiff};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default)]
pub struct ModelChanges {
    pub added: BTreeSet<usize>,
    // Keyed by the gap immediately before a zero-based line, including EOF.
    pub removed: BTreeMap<usize, String>,
}

impl ModelChanges {
    pub fn preview(text: &str) -> Self {
        let mut marks = ModelChanges::default();
        let mut hunk = false;
        for (i, line) in text.lines().enumerate() {
            if line.starts_with("@@ ") {
                hunk = true;
            }
            if !hunk {
                continue;
            }
            match line.as_bytes().first() {
                Some(b'+') => {
                    marks.added.insert(i);
                }
                Some(b'-') => {
                    marks.removed.insert(i, String::new());
                }
                _ => {}
            }
        }
        marks
    }

    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }

    /// Reconstruct just the model's starting point, preserving the user's edits.
    pub fn before(&self, current: &str) -> String {
        let mut out = String::new();
        let mut end = 0;
        for (i, line) in current.split_inclusive('\n').enumerate() {
            if let Some(old) = self.removed.get(&i) {
                out.push_str(old);
            }
            if !self.added.contains(&i) {
                out.push_str(line);
            }
            end = i + 1;
        }
        if let Some(old) = self.removed.get(&end) {
            out.push_str(old);
        }
        out
    }

    pub fn model_edit(&self, old: &str, new: &str) -> Self {
        let base;
        let original = if self.is_empty() {
            old
        } else {
            base = self.before(old);
            &base
        };
        let mut marks = Self::default();
        let mut row = 0;
        for change in TextDiff::from_lines(original, new).iter_all_changes() {
            match change.tag() {
                ChangeTag::Delete => marks
                    .removed
                    .entry(row)
                    .or_default()
                    .push_str(change.value()),
                ChangeTag::Insert => {
                    marks.added.insert(row);
                    row += 1;
                }
                ChangeTag::Equal => row += 1,
            }
        }
        marks
    }

    /// Hand edits move existing marks with unchanged lines, never creating new ones.
    pub fn user_edit(&self, old: &str, new: &str) -> Self {
        let mut marks = Self::default();
        let diff = TextDiff::from_lines(old, new);
        for op in diff.ops() {
            if let similar::DiffOp::Equal {
                old_index,
                new_index,
                len,
            } = *op
            {
                let range = old_index..old_index + len;
                for i in self.added.range(range.clone()) {
                    marks.added.insert(new_index + (i - old_index));
                }
                for (i, deleted) in self.removed.range(range) {
                    marks
                        .removed
                        .insert(new_index + (i - old_index), deleted.clone());
                }
            }
        }
        if let Some(tail) = self.removed.get(&old.lines().count()) {
            marks.removed.insert(new.lines().count(), tail.clone());
        }
        marks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_keep_only_model_changes_across_shifts_and_reverts() {
        let start = "my code\nold\nkeep\nlast\n";
        let edited = "my code\nnew\nkeep\n";
        let marks = ModelChanges::default().model_edit(start, edited);
        assert_eq!(marks.added, BTreeSet::from([1]));
        assert_eq!(marks.before(edited), start);
        let typed = "header\nmy code\nnew\nkeep\n";
        let moved = marks.user_edit(edited, typed);
        assert_eq!(moved.added, BTreeSet::from([2]));
        let base = format!("header\n{start}");
        assert_eq!(moved.before(typed), base);
        assert!(moved.model_edit(typed, &base).is_empty());
        assert!(
            moved
                .user_edit(typed, "header\nmy code\nmine\nkeep\n")
                .added
                .is_empty()
        );
    }
}
