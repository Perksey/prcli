// Copyright (c) [2026] Dylan Perks
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0. If a copy of the MPL was not
// distributed with this file, You can obtain one at http://mozilla.org/MPL/2.0/.

//! Local diff computation.
//!
//! The application downloads the two full file versions and compares them
//! here. Thus the diff is always complete, for each pull request size.

use std::collections::HashSet;

use similar::{ChangeTag, TextDiff};

use crate::backend::DiffSide;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    Context,
    Del,
    Add,
}

/// One line of the diff across the full file.
#[derive(Debug, Clone, Copy)]
pub struct DiffRow {
    pub kind: RowKind,
    /// The line number in the base file. The first line is line 1.
    pub old_line: Option<u32>,
    /// The line number in the head file. The first line is line 1.
    pub new_line: Option<u32>,
}

#[derive(Debug)]
pub struct FileDiff {
    pub rows: Vec<DiffRow>,
    pub old_lines: Vec<String>,
    pub new_lines: Vec<String>,
}

/// Change a zero-based index into a one-based line number.
fn line_no(index: usize) -> u32 {
    u32::try_from(index).map_or(u32::MAX, |i| i.saturating_add(1))
}

impl FileDiff {
    /// Compare the two texts and record one row for each line.
    pub fn compute(old: &str, new: &str) -> Self {
        let diff = TextDiff::from_lines(old, new);
        let mut rows = Vec::new();
        for change in diff.iter_all_changes() {
            let (kind, old_line, new_line) = match change.tag() {
                ChangeTag::Equal => (
                    RowKind::Context,
                    change.old_index().map(line_no),
                    change.new_index().map(line_no),
                ),
                ChangeTag::Delete => (RowKind::Del, change.old_index().map(line_no), None),
                ChangeTag::Insert => (RowKind::Add, None, change.new_index().map(line_no)),
            };
            rows.push(DiffRow {
                kind,
                old_line,
                new_line,
            });
        }
        Self {
            rows,
            old_lines: old.lines().map(String::from).collect(),
            new_lines: new.lines().map(String::from).collect(),
        }
    }

    /// Find the index of the row that holds a review comment.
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

/// One row of the folded diff. A row is a real diff row or a fold marker.
/// A fold marker replaces a group of hidden context lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayRow {
    Row(usize),
    /// The `gap` value is a stable index. Use it to expand this fold. The
    /// `hidden` value is the number of rows in the fold.
    Gap {
        gap: usize,
        hidden: usize,
    },
}

/// Fold the unchanged lines that are more than `context` lines away from a
/// change. Do not fold a gap that has its index in `expanded`.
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

/// One row of the split (side-by-side) view. The build step aligns each
/// deleted run with the related added run. A context row and a gap row use
/// the two panes together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitRow {
    pub left: Option<usize>,
    pub right: Option<usize>,
    /// The fold data as (gap index, hidden count).
    pub gap: Option<(usize, usize)>,
}

/// Build the split-view rows from the folded diff rows.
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
#[allow(clippy::unwrap_used)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    fn nums(s: &str, n: usize) -> String {
        let mut out = String::new();
        for i in 1..=n {
            let _ = writeln!(out, "{s}{i}");
        }
        out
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
        // The input has 20 equal lines and one change in the middle.
        let old = nums("l", 20);
        let new = old.replace("l10\n", "L10\n");
        let d = FileDiff::compute(&old, &new);
        let display = display_rows(&d.rows, 3, &HashSet::new());
        // The output is: gap, 3 context, del, add, 3 context, gap.
        assert!(matches!(display[0], DisplayRow::Gap { gap: 0, hidden: 6 }));
        assert!(matches!(
            display.last(),
            Some(DisplayRow::Gap { gap: 1, hidden: 7 })
        ));
        assert_eq!(display.len(), 1 + 3 + 2 + 3 + 1);

        let expanded: HashSet<usize> = std::iter::once(0).collect();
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
        // The pairs are: (a, a), (x, X), (y, empty), (b, b).
        assert_eq!(split.len(), 4);
        assert_eq!(split[0].left, split[0].right);
        assert_eq!(d.rows[split[1].left.unwrap()].kind, RowKind::Del);
        assert_eq!(d.rows[split[1].right.unwrap()].kind, RowKind::Add);
        assert_eq!(d.rows[split[2].left.unwrap()].kind, RowKind::Del);
        assert_eq!(split[2].right, None);
    }
}
