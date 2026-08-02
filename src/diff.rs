//! Local diff computation. Base and head blobs are fetched in full and
//! diffed here, so changes are never truncated regardless of PR size.

use std::collections::HashSet;

use similar::{ChangeTag, TextDiff};

use crate::backend::DiffSide;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    Context,
    Del,
    Add,
}

/// One line of the computed diff over the whole file.
#[derive(Debug, Clone, Copy)]
pub struct DiffRow {
    pub kind: RowKind,
    /// 1-based line number in the base file.
    pub old_line: Option<u32>,
    /// 1-based line number in the head file.
    pub new_line: Option<u32>,
}

#[derive(Debug)]
pub struct FileDiff {
    pub rows: Vec<DiffRow>,
    pub old_lines: Vec<String>,
    pub new_lines: Vec<String>,
}

impl FileDiff {
    pub fn compute(old: &str, new: &str) -> Self {
        let diff = TextDiff::from_lines(old, new);
        let mut rows = Vec::new();
        for change in diff.iter_all_changes() {
            let (kind, old_line, new_line) = match change.tag() {
                ChangeTag::Equal => (
                    RowKind::Context,
                    change.old_index().map(|i| i as u32 + 1),
                    change.new_index().map(|i| i as u32 + 1),
                ),
                ChangeTag::Delete => (RowKind::Del, change.old_index().map(|i| i as u32 + 1), None),
                ChangeTag::Insert => (RowKind::Add, None, change.new_index().map(|i| i as u32 + 1)),
            };
            rows.push(DiffRow {
                kind,
                old_line,
                new_line,
            });
        }
        FileDiff {
            rows,
            old_lines: old.lines().map(String::from).collect(),
            new_lines: new.lines().map(String::from).collect(),
        }
    }

    /// Index of the row a review comment anchors to.
    pub fn find_row(&self, side: DiffSide, line: u32) -> Option<usize> {
        match side {
            DiffSide::Left => self
                .rows
                .iter()
                .position(|r| r.kind == RowKind::Del && r.old_line == Some(line))
                .or_else(|| self.rows.iter().position(|r| r.old_line == Some(line))),
            DiffSide::Right => self.rows.iter().position(|r| r.new_line == Some(line)),
        }
    }
}

/// A row of the rendered (folded) diff: either a real diff row or a marker
/// standing in for a fold of hidden context lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayRow {
    Row(usize),
    /// `gap` is a stable index usable to expand this fold; `hidden` is the
    /// number of rows folded away.
    Gap {
        gap: usize,
        hidden: usize,
    },
}

/// Fold unchanged lines further than `context` lines from any change, except
/// for gaps whose index is in `expanded`.
pub fn display_rows(
    rows: &[DiffRow],
    context: usize,
    expanded: &HashSet<usize>,
) -> Vec<DisplayRow> {
    let mut keep = vec![false; rows.len()];
    for (i, row) in rows.iter().enumerate() {
        if row.kind != RowKind::Context {
            let lo = i.saturating_sub(context);
            let hi = (i + context + 1).min(rows.len());
            for k in keep.iter_mut().take(hi).skip(lo) {
                *k = true;
            }
        }
    }
    let mut out = Vec::new();
    let mut gap_index = 0;
    let mut i = 0;
    while i < rows.len() {
        if keep[i] {
            out.push(DisplayRow::Row(i));
            i += 1;
        } else {
            let start = i;
            while i < rows.len() && !keep[i] {
                i += 1;
            }
            if expanded.contains(&gap_index) {
                out.extend((start..i).map(DisplayRow::Row));
            } else {
                out.push(DisplayRow::Gap {
                    gap: gap_index,
                    hidden: i - start,
                });
            }
            gap_index += 1;
        }
    }
    out
}

/// One row of the split (side-by-side) view. Deleted and added runs are
/// paired up; context and gap rows span both panes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitRow {
    pub left: Option<usize>,
    pub right: Option<usize>,
    pub gap: Option<(usize, usize)>, // (gap index, hidden count)
}

pub fn split_rows(rows: &[DiffRow], display: &[DisplayRow]) -> Vec<SplitRow> {
    let mut out = Vec::new();
    let mut dels: Vec<usize> = Vec::new();
    let mut adds: Vec<usize> = Vec::new();
    let flush = |out: &mut Vec<SplitRow>, dels: &mut Vec<usize>, adds: &mut Vec<usize>| {
        let n = dels.len().max(adds.len());
        for k in 0..n {
            out.push(SplitRow {
                left: dels.get(k).copied(),
                right: adds.get(k).copied(),
                gap: None,
            });
        }
        dels.clear();
        adds.clear();
    };
    for d in display {
        match *d {
            DisplayRow::Row(i) => match rows[i].kind {
                RowKind::Del => dels.push(i),
                RowKind::Add => adds.push(i),
                RowKind::Context => {
                    flush(&mut out, &mut dels, &mut adds);
                    out.push(SplitRow {
                        left: Some(i),
                        right: Some(i),
                        gap: None,
                    });
                }
            },
            DisplayRow::Gap { gap, hidden } => {
                flush(&mut out, &mut dels, &mut adds);
                out.push(SplitRow {
                    left: None,
                    right: None,
                    gap: Some((gap, hidden)),
                });
            }
        }
    }
    flush(&mut out, &mut dels, &mut adds);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nums(s: &str, n: usize) -> String {
        (1..=n).map(|i| format!("{s}{i}\n")).collect()
    }

    #[test]
    fn compute_basic() {
        let old = "a\nb\nc\n";
        let new = "a\nB\nc\nd\n";
        let d = FileDiff::compute(old, new);
        let kinds: Vec<RowKind> = d.rows.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            vec![
                RowKind::Context,
                RowKind::Del,
                RowKind::Add,
                RowKind::Context,
                RowKind::Add
            ]
        );
        assert_eq!(d.rows[1].old_line, Some(2));
        assert_eq!(d.rows[2].new_line, Some(2));
        assert_eq!(d.old_lines[1], "b");
        assert_eq!(d.new_lines[1], "B");
    }

    #[test]
    fn find_rows_by_side() {
        let d = FileDiff::compute("a\nb\nc\n", "a\nB\nc\n");
        assert_eq!(d.find_row(DiffSide::Left, 2), Some(1));
        assert_eq!(d.find_row(DiffSide::Right, 2), Some(2));
        assert_eq!(d.find_row(DiffSide::Right, 3), Some(3));
        assert_eq!(d.find_row(DiffSide::Right, 9), None);
    }

    #[test]
    fn folding_and_expansion() {
        // 20 identical lines, one change in the middle.
        let old = nums("l", 20);
        let new = old.replace("l10\n", "L10\n");
        let d = FileDiff::compute(&old, &new);
        let display = display_rows(&d.rows, 3, &HashSet::new());
        // Leading gap, 3 ctx, del, add, 3 ctx, trailing gap.
        assert!(matches!(display[0], DisplayRow::Gap { gap: 0, hidden: 6 }));
        assert!(matches!(
            display.last(),
            Some(DisplayRow::Gap { gap: 1, hidden: 7 })
        ));
        assert_eq!(display.len(), 1 + 3 + 2 + 3 + 1);

        let expanded: HashSet<usize> = [0].into_iter().collect();
        let display = display_rows(&d.rows, 3, &expanded);
        assert!(matches!(display[0], DisplayRow::Row(0)));
        assert!(matches!(
            display.last(),
            Some(DisplayRow::Gap { gap: 1, hidden: 7 })
        ));
    }

    #[test]
    fn unchanged_file_is_one_gap() {
        let content = nums("x", 5);
        let d = FileDiff::compute(&content, &content);
        let display = display_rows(&d.rows, 3, &HashSet::new());
        assert_eq!(display, vec![DisplayRow::Gap { gap: 0, hidden: 5 }]);
    }

    #[test]
    fn split_pairs_del_add_runs() {
        let d = FileDiff::compute("a\nx\ny\nb\n", "a\nX\nb\n");
        let display = display_rows(&d.rows, 3, &HashSet::new());
        let split = split_rows(&d.rows, &display);
        // ctx a | a ; x | X ; y | - ; ctx b | b
        assert_eq!(split.len(), 4);
        assert_eq!(split[0].left, split[0].right);
        assert_eq!(d.rows[split[1].left.unwrap()].kind, RowKind::Del);
        assert_eq!(d.rows[split[1].right.unwrap()].kind, RowKind::Add);
        assert_eq!(d.rows[split[2].left.unwrap()].kind, RowKind::Del);
        assert_eq!(split[2].right, None);
    }
}
