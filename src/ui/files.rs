// Copyright (c) [2026] Dylan Perks
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0. If a copy of the MPL was not
// distributed with this file, You can obtain one at http://mozilla.org/MPL/2.0/.

//! The file changes view.
//!
//! This view has the file tree sidebar and the diff panes. The diff panes
//! show inline review threads. The user can also start pending comments
//! here.

use std::collections::{BTreeMap, HashMap, HashSet};

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use unicode_width::UnicodeWidthChar;

use crate::backend::{Backend, DiffSide, FileContent, FileSide, PrData, ReviewThread};
use crate::diff::{DiffRow, DisplayRow, FileDiff, RowKind, display_rows, split_rows};
use crate::highlight::StyledLine;

use super::{
    ADD_BG, ADD_FG, Action, ApiOp, App, CURSOR_BG, ComposeIntent, DEL_BG, DEL_FG, GHOST, SELECTED,
    bar_color, collapsed_thread_line, comment_lines, display_width, emphasis, ensure_visible,
    expand_tabs, truncate_width, wrap_text,
};

const CONTEXT: usize = 3;
const THREAD_INDENT: &str = "      ";
const HSCROLL_STEP: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Tree,
    Content,
    Left,
    Right,
}

pub struct FileView {
    pub diff: FileDiff,
    pub hl_old: Vec<StyledLine>,
    pub hl_new: Vec<StyledLine>,
    /// The message that replaces the diff. Examples: a binary file, a
    /// load error.
    pub message: Option<String>,
    pub expanded: HashSet<usize>,
    pub cursor: usize,
    pub scroll: usize,
    /// Key navigation sets this flag. Then the next render scrolls the
    /// cursor, or the selected thread comment, into view. Wheel scrolling
    /// does not set the flag.
    pub snap: bool,
    /// The horizontal scroll of the code panes, in display columns.
    pub hscroll: usize,
    /// The width of the widest code line. It limits horizontal scroll.
    pub max_line_width: usize,
    /// This flag is true in the thread-navigation mode on the cursor
    /// line.
    pub in_threads: bool,
    pub thread_sel: Option<(String, String)>,
    pub collapse_override: HashMap<String, bool>,
}

pub struct FilesState {
    pub collapsed_dirs: HashSet<String>,
    pub tree_sel: usize,
    pub tree_scroll: usize,
    /// Key navigation and clicks set this flag. Then the next render
    /// scrolls the tree selection into view. Wheel scrolling does not set
    /// the flag, so the tree can scroll away from the selection.
    pub tree_snap: bool,
    pub pane: Pane,
    pub split: bool,
    pub current: Option<String>,
    pub cache: HashMap<String, FileView>,
    pub last_head: String,
    /// The pane rectangles of the last render. Mouse handlers use them.
    pub side_rect: Rect,
    pub content_rect: Rect,
}

impl FilesState {
    pub fn new() -> Self {
        Self {
            collapsed_dirs: HashSet::new(),
            tree_sel: 0,
            tree_scroll: 0,
            tree_snap: true,
            pane: Pane::Tree,
            split: false,
            current: None,
            cache: HashMap::new(),
            last_head: String::new(),
            side_rect: Rect::default(),
            content_rect: Rect::default(),
        }
    }
}

pub fn reconcile<B: Backend>(app: &mut App<B>) {
    if app.files.last_head != app.data.head {
        app.files.last_head = app.data.head.clone();
        app.files.cache.clear();
    }
    let paths: HashSet<&str> = app.data.files.iter().map(|f| f.path.as_str()).collect();
    if let Some(cur) = &app.files.current
        && !paths.contains(cur.as_str())
    {
        app.files.current = None;
    }
    // Remove a thread selection that does not exist now.
    for view in app.files.cache.values_mut() {
        if let Some((tid, cid)) = view.thread_sel.clone() {
            let ok = app
                .data
                .thread(&tid)
                .is_some_and(|t| t.comments.iter().any(|c| c.id == cid));
            if !ok {
                view.thread_sel = None;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The file tree
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum TreeRow {
    Dir { path: String, depth: usize },
    File { index: usize, depth: usize },
}

#[derive(Default)]
struct TreeNode {
    dirs: BTreeMap<String, Self>,
    files: Vec<(String, usize)>,
}

/// Build the visible rows of the file tree. Do not enter a collapsed
/// directory. Directories come before files. Each group is alphabetical.
/// Walk one tree node and push its visible rows.
fn walk_tree(
    node: &TreeNode,
    prefix: &str,
    depth: usize,
    collapsed: &HashSet<String>,
    out: &mut Vec<TreeRow>,
) {
    for (name, child) in &node.dirs {
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        out.push(TreeRow::Dir {
            path: path.clone(),
            depth,
        });
        if !collapsed.contains(&path) {
            walk_tree(child, &path, depth + 1, collapsed, out);
        }
    }
    let mut files = node.files.clone();
    files.sort();
    for (_, idx) in files {
        out.push(TreeRow::File { index: idx, depth });
    }
}

pub fn build_tree(paths: &[&str], collapsed: &HashSet<String>) -> Vec<TreeRow> {
    let mut root = TreeNode::default();
    for (idx, path) in paths.iter().enumerate() {
        let mut node = &mut root;
        let parts: Vec<&str> = path.split('/').collect();
        for part in &parts[..parts.len() - 1] {
            node = node.dirs.entry((*part).to_owned()).or_default();
        }
        node.files
            .push(((*parts.last().unwrap_or(&"")).to_owned(), idx));
    }
    let mut out = Vec::new();
    walk_tree(&root, "", 0, collapsed, &mut out);
    out
}

fn tree_rows<B: Backend>(app: &App<B>) -> Vec<TreeRow> {
    let paths: Vec<&str> = app.data.files.iter().map(|f| f.path.as_str()).collect();
    build_tree(&paths, &app.files.collapsed_dirs)
}

// ---------------------------------------------------------------------------
// The file loader
// ---------------------------------------------------------------------------

fn ensure_loaded<B: Backend>(app: &mut App<B>, path: &str) {
    if app.files.cache.contains_key(path) {
        return;
    }
    let base = app
        .rt
        .block_on(app.backend.file_content(path, FileSide::Base));
    let head = app
        .rt
        .block_on(app.backend.file_content(path, FileSide::Head));
    let view = match (base, head) {
        (Err(e), _) | (_, Err(e)) => error_view(format!("Failed to load file: {e:#}")),
        (Ok(FileContent::Binary), _) | (_, Ok(FileContent::Binary)) => {
            error_view("Binary file not rendered.".to_owned())
        }
        (Ok(base), Ok(head)) => {
            let old_text = expand_lines(match &base {
                FileContent::Text(t) => t,
                _ => "",
            });
            let new_text = expand_lines(match &head {
                FileContent::Text(t) => t,
                _ => "",
            });
            let diff = FileDiff::compute(&old_text, &new_text);
            let hl_old = app.highlighter.highlight_file(path, &diff.old_lines);
            let hl_new = app.highlighter.highlight_file(path, &diff.new_lines);
            let max_line_width = diff
                .old_lines
                .iter()
                .chain(&diff.new_lines)
                .map(|l| display_width(l))
                .max()
                .unwrap_or(0);
            FileView {
                diff,
                hl_old,
                hl_new,
                message: None,
                expanded: HashSet::new(),
                cursor: 0,
                scroll: 0,
                snap: false,
                hscroll: 0,
                max_line_width,
                in_threads: false,
                thread_sel: None,
                collapse_override: HashMap::new(),
            }
        }
    };
    app.files.cache.insert(path.to_owned(), view);
}

fn error_view(message: String) -> FileView {
    FileView {
        diff: FileDiff::compute("", ""),
        hl_old: Vec::new(),
        hl_new: Vec::new(),
        message: Some(message),
        expanded: HashSet::new(),
        cursor: 0,
        scroll: 0,
        snap: false,
        hscroll: 0,
        max_line_width: 0,
        in_threads: false,
        thread_sel: None,
        collapse_override: HashMap::new(),
    }
}

fn expand_lines(text: &str) -> String {
    if text.contains('\t') {
        text.split('\n')
            .map(expand_tabs)
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        text.to_owned()
    }
}

// ---------------------------------------------------------------------------
// The anchors: the diff rows that hold review threads
// ---------------------------------------------------------------------------

/// Map each row of `diff.rows` to its thread indices. The indices point
/// into `data.threads`.
fn anchors(data: &PrData, path: &str, diff: &FileDiff) -> HashMap<usize, Vec<usize>> {
    let mut map: HashMap<usize, Vec<usize>> = HashMap::new();
    for (i, t) in data.threads.iter().enumerate() {
        if t.path != path || t.comments.is_empty() {
            continue;
        }
        let Some(line) = t.line else { continue };
        if let Some(row) = diff.find_row(t.side, line) {
            map.entry(row).or_default().push(i);
        }
    }
    map
}

/// Give the threads at one content-list index. The index is an inline
/// row or a split row.
fn threads_at<B: Backend>(
    app: &App<B>,
    view: &FileView,
    anchor_map: &HashMap<usize, Vec<usize>>,
    idx: usize,
) -> Vec<usize> {
    let display = display_rows(&view.diff.rows, CONTEXT, &view.expanded);
    if app.files.split {
        let split = split_rows(&view.diff.rows, &display);
        let Some(sr) = split.get(idx) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for side in [sr.left, sr.right] {
            if let Some(r) = side
                && let Some(v) = anchor_map.get(&r)
            {
                for t in v {
                    if !out.contains(t) {
                        out.push(*t);
                    }
                }
            }
        }
        out
    } else {
        match display.get(idx) {
            Some(DisplayRow::Row(r)) => anchor_map.get(r).cloned().unwrap_or_default(),
            _ => Vec::new(),
        }
    }
}

/// Give the (thread id, comment id) pairs at one row, in order. A
/// collapsed thread supplies only its root pair.
fn thread_items<B: Backend>(
    app: &App<B>,
    view: &FileView,
    threads: &[usize],
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for &ti in threads {
        let t = &app.data.threads[ti];
        let collapsed = view
            .collapse_override
            .get(&t.id)
            .copied()
            .unwrap_or(t.resolved);
        if let Some(root) = t.comments.first() {
            out.push((t.id.clone(), root.id.clone()));
            if !collapsed {
                for c in &t.comments[1..] {
                    out.push((t.id.clone(), c.id.clone()));
                }
            }
        }
    }
    out
}

/// The (line, side) a new comment on this content row should anchor to.
fn comment_target<B: Backend>(
    app: &App<B>,
    view: &FileView,
    idx: usize,
) -> Option<(u32, DiffSide)> {
    let display = display_rows(&view.diff.rows, CONTEXT, &view.expanded);
    let row_target = |r: &DiffRow| -> Option<(u32, DiffSide)> {
        match r.kind {
            RowKind::Del => r.old_line.map(|l| (l, DiffSide::Left)),
            // A context line is equal on the two sides. GitHub attaches a
            // context comment to the right side.
            RowKind::Add | RowKind::Context => r.new_line.map(|l| (l, DiffSide::Right)),
        }
    };
    if app.files.split {
        let split = split_rows(&view.diff.rows, &display);
        let sr = split.get(idx)?;
        let (primary, fallback) = if app.files.pane == Pane::Left {
            (sr.left, sr.right)
        } else {
            (sr.right, sr.left)
        };
        let r = primary.or(fallback)?;
        row_target(&view.diff.rows[r])
    } else {
        match display.get(idx)? {
            DisplayRow::Row(r) => row_target(&view.diff.rows[*r]),
            DisplayRow::Gap { .. } => None,
        }
    }
}

fn content_len<B: Backend>(app: &App<B>, view: &FileView) -> usize {
    let display = display_rows(&view.diff.rows, CONTEXT, &view.expanded);
    if app.files.split {
        split_rows(&view.diff.rows, &display).len()
    } else {
        display.len()
    }
}

// ---------------------------------------------------------------------------
// The key handlers
// ---------------------------------------------------------------------------

pub fn handle_key<B: Backend>(app: &mut App<B>, key: KeyEvent) -> Option<Action> {
    match key.code {
        KeyCode::Tab => {
            app.files.pane = match (app.files.pane, app.files.split) {
                (Pane::Tree, false) => Pane::Content,
                (Pane::Tree, true) => Pane::Left,
                (Pane::Content | Pane::Right, _) => Pane::Tree,
                (Pane::Left, _) => Pane::Right,
            };
            None
        }
        KeyCode::Char('v') => {
            toggle_split(app);
            None
        }
        KeyCode::Char('x') => {
            let path = match tree_rows(app).get(app.files.tree_sel) {
                Some(TreeRow::File { index, .. }) if app.files.pane == Pane::Tree => {
                    Some(app.data.files[*index].path.clone())
                }
                _ => app.files.current.clone(),
            };
            if let Some(path) = path {
                let viewed = app
                    .data
                    .files
                    .iter()
                    .find(|f| f.path == path)
                    .is_some_and(|f| f.viewed);
                return Some(Action::Api(ApiOp::SetViewed {
                    path,
                    viewed: !viewed,
                }));
            }
            None
        }
        _ if app.files.pane == Pane::Tree => tree_key(app, key),
        _ => content_key(app, key),
    }
}

fn toggle_split<B: Backend>(app: &mut App<B>) {
    // Map the cursor to the same diff row in the other layout.
    let path = app.files.current.clone();
    let to_split = !app.files.split;
    if let Some(view) = path.as_ref().and_then(|p| app.files.cache.get_mut(p)) {
        let display = display_rows(&view.diff.rows, CONTEXT, &view.expanded);
        let split = split_rows(&view.diff.rows, &display);
        if to_split {
            if let Some(DisplayRow::Row(r)) = display.get(view.cursor)
                && let Some(pos) = split
                    .iter()
                    .position(|s| s.left == Some(*r) || s.right == Some(*r))
            {
                view.cursor = pos;
            }
        } else if let Some(sr) = split.get(view.cursor)
            && let Some(r) = sr.right.or(sr.left)
            && let Some(pos) = display.iter().position(|d| *d == DisplayRow::Row(r))
        {
            view.cursor = pos;
        }
    }
    app.files.split = to_split;
    app.files.pane = match (app.files.pane, to_split) {
        (Pane::Content, true) => Pane::Left,
        (Pane::Left | Pane::Right, false) => Pane::Content,
        (p, _) => p,
    };
}

fn tree_key<B: Backend>(app: &mut App<B>, key: KeyEvent) -> Option<Action> {
    let rows = tree_rows(app);
    if rows.is_empty() {
        return None;
    }
    match key.code {
        KeyCode::Down => {
            app.files.tree_sel = (app.files.tree_sel + 1).min(rows.len() - 1);
        }
        KeyCode::Up => {
            app.files.tree_sel = app.files.tree_sel.saturating_sub(1);
        }
        KeyCode::Left => {
            if let Some(TreeRow::Dir { path, .. }) = rows.get(app.files.tree_sel) {
                app.files.collapsed_dirs.insert(path.clone());
            }
        }
        KeyCode::Right => {
            if let Some(TreeRow::Dir { path, .. }) = rows.get(app.files.tree_sel) {
                app.files.collapsed_dirs.remove(path);
            }
        }
        KeyCode::Enter => match rows.get(app.files.tree_sel) {
            // Enter opens the highlighted file. The arrow keys only move
            // the highlight, so that a file does not load at each step.
            Some(TreeRow::File { index, .. }) => {
                app.files.current = Some(app.data.files[*index].path.clone());
            }
            // Enter on a directory folds or unfolds it.
            Some(TreeRow::Dir { path, .. }) => {
                let dirs = &mut app.files.collapsed_dirs;
                let _ = dirs.remove(path) || dirs.insert(path.clone());
            }
            None => {}
        },
        _ => return None,
    }
    app.files.tree_snap = true;
    None
}

fn content_key<B: Backend>(app: &mut App<B>, key: KeyEvent) -> Option<Action> {
    let path = app.files.current.clone()?;
    ensure_loaded(app, &path);
    let anchor_map = {
        let view = app.files.cache.get(&path)?;
        anchors(&app.data, &path, &view.diff)
    };

    // In thread-navigation mode, the thread handler gets the key.
    let in_threads = app.files.cache.get(&path)?.in_threads;
    if in_threads {
        return thread_mode_key(app, &path, &anchor_map, key);
    }

    let len = {
        let view = app.files.cache.get(&path)?;
        content_len(app, view)
    };
    match key.code {
        KeyCode::Down | KeyCode::Up => {
            let view = app.files.cache.get_mut(&path)?;
            view.snap = true;
            if key.code == KeyCode::Down {
                view.cursor = (view.cursor + 1).min(len.saturating_sub(1));
            } else {
                view.cursor = view.cursor.saturating_sub(1);
            }
        }
        KeyCode::PageDown | KeyCode::PageUp => {
            let view = app.files.cache.get_mut(&path)?;
            let step = 20;
            view.snap = true;
            if key.code == KeyCode::PageDown {
                view.cursor = (view.cursor + step).min(len.saturating_sub(1));
            } else {
                view.cursor = view.cursor.saturating_sub(step);
            }
        }
        KeyCode::Right => {
            // On a fold row, expand the fold. On an other row, scroll
            // the code columns.
            let split_mode = app.files.split;
            let view = app.files.cache.get_mut(&path)?;
            let display = display_rows(&view.diff.rows, CONTEXT, &view.expanded);
            let gap = if split_mode {
                split_rows(&view.diff.rows, &display)
                    .get(view.cursor)
                    .and_then(|s| s.gap.map(|(g, _)| g))
            } else {
                match display.get(view.cursor) {
                    Some(DisplayRow::Gap { gap, .. }) => Some(*gap),
                    _ => None,
                }
            };
            if let Some(g) = gap {
                view.expanded.insert(g);
            } else {
                view.hscroll = (view.hscroll + HSCROLL_STEP)
                    .min(view.max_line_width.saturating_sub(HSCROLL_STEP));
            }
        }
        KeyCode::Left => {
            let view = app.files.cache.get_mut(&path)?;
            view.hscroll = view.hscroll.saturating_sub(HSCROLL_STEP);
        }
        KeyCode::Enter => {
            let (threads, gap) = {
                let view = app.files.cache.get(&path)?;
                let display = display_rows(&view.diff.rows, CONTEXT, &view.expanded);
                let gap = if app.files.split {
                    split_rows(&view.diff.rows, &display)
                        .get(view.cursor)
                        .and_then(|s| s.gap.map(|(g, _)| g))
                } else {
                    match display.get(view.cursor) {
                        Some(DisplayRow::Gap { gap, .. }) => Some(*gap),
                        _ => None,
                    }
                };
                let threads = threads_at(app, view, &anchor_map, view.cursor);
                (threads, gap)
            };
            if let Some(g) = gap {
                // Enter on a fold marker also expands the fold.
                app.files.cache.get_mut(&path)?.expanded.insert(g);
            } else if threads.is_empty() {
                open_new_thread(app, &path);
            } else {
                let first = {
                    let view = app.files.cache.get(&path)?;
                    thread_items(app, view, &threads).into_iter().next()
                };
                let view = app.files.cache.get_mut(&path)?;
                view.in_threads = true;
                view.snap = true;
                view.thread_sel = first;
            }
        }
        _ => return None,
    }
    None
}

fn open_new_thread<B: Backend>(app: &mut App<B>, path: &str) {
    let target = {
        let Some(view) = app.files.cache.get(path) else {
            return;
        };
        comment_target(app, view, view.cursor)
    };
    match target {
        Some((line, side)) => {
            let side_label = if side == DiffSide::Left { "old" } else { "new" };
            app.open_compose(
                ComposeIntent::NewThread {
                    path: path.to_owned(),
                    line,
                    side,
                },
                format!("New review comment on {path}:{line} ({side_label}) — pending"),
                String::new(),
            );
        }
        None => app.notify("This line cannot receive a comment."),
    }
}

/// Find one thread comment by its thread id and comment id.
fn find_thread_comment<B: Backend>(
    app: &App<B>,
    tid: &str,
    cid: &str,
) -> Option<crate::backend::Comment> {
    app.data
        .thread(tid)
        .and_then(|t| t.comments.iter().find(|c| c.id == cid))
        .cloned()
}

/// Open the reply composer for one thread.
fn open_reply<B: Backend>(app: &mut App<B>, tid: String) {
    let title = app.data.thread(&tid).map_or_else(
        || "Reply".into(),
        |t| {
            format!(
                "Reply to thread on {}{}",
                t.path,
                t.line.map(|l| format!(":{l}")).unwrap_or_default()
            )
        },
    );
    app.open_compose(
        ComposeIntent::Reply { thread_id: tid },
        title,
        String::new(),
    );
}

/// Open the edit composer for one thread comment.
fn open_thread_edit<B: Backend>(app: &mut App<B>, tid: &str, cid: &str) {
    if let Some(c) = find_thread_comment(app, tid, cid) {
        if c.can_edit {
            app.open_compose(
                ComposeIntent::Edit {
                    kind: c.kind,
                    id: c.id.clone(),
                },
                "Edit comment".into(),
                c.body,
            );
        } else {
            app.notify("You cannot edit this comment: it is not yours.");
        }
    }
}

fn thread_mode_key<B: Backend>(
    app: &mut App<B>,
    path: &str,
    anchor_map: &HashMap<usize, Vec<usize>>,
    key: KeyEvent,
) -> Option<Action> {
    let (items, sel) = {
        let view = app.files.cache.get(path)?;
        let threads = threads_at(app, view, anchor_map, view.cursor);
        (thread_items(app, view, &threads), view.thread_sel.clone())
    };
    match key.code {
        KeyCode::Esc => {
            let view = app.files.cache.get_mut(path)?;
            if view.thread_sel.take().is_none() {
                view.in_threads = false;
            }
        }
        KeyCode::Down | KeyCode::Up => {
            if items.is_empty() {
                let view = app.files.cache.get_mut(path)?;
                view.in_threads = false;
                return content_key(app, key);
            }
            let idx = sel.as_ref().and_then(|s| items.iter().position(|i| i == s));
            let next = idx.map_or(0, |i| {
                if key.code == KeyCode::Down {
                    (i + 1).min(items.len() - 1)
                } else {
                    i.saturating_sub(1)
                }
            });
            let view = app.files.cache.get_mut(path)?;
            view.snap = true;
            view.thread_sel = Some(items[next].clone());
        }
        KeyCode::Left => {
            if let Some((tid, _)) = sel {
                let root = app
                    .data
                    .thread(&tid)
                    .and_then(|t| t.comments.first())
                    .map(|c| c.id.clone());
                let view = app.files.cache.get_mut(path)?;
                view.collapse_override.insert(tid.clone(), true);
                view.snap = true;
                if let Some(root) = root {
                    view.thread_sel = Some((tid, root));
                }
            }
        }
        KeyCode::Right => {
            if let Some((tid, _)) = sel {
                app.files
                    .cache
                    .get_mut(path)?
                    .collapse_override
                    .insert(tid, false);
            }
        }
        KeyCode::Enter => match sel {
            Some((tid, _)) => open_reply(app, tid),
            None => open_new_thread(app, path),
        },
        KeyCode::Char('r') => {
            if let Some((tid, _)) = sel {
                let resolved = app.data.thread(&tid).is_some_and(|t| t.resolved);
                return Some(Action::Api(ApiOp::SetResolved {
                    thread_id: tid,
                    resolved: !resolved,
                }));
            }
        }
        KeyCode::Char('d') => {
            if let Some((tid, cid)) = sel
                && let Some(c) = find_thread_comment(app, &tid, &cid)
            {
                app.request_delete(&c);
            }
        }
        KeyCode::Char('e') => {
            if let Some((tid, cid)) = sel {
                open_thread_edit(app, &tid, &cid);
            }
        }
        _ => {}
    }
    None
}

pub fn key_hints<B: Backend>(app: &App<B>) -> Vec<(String, String)> {
    if app.files.pane == Pane::Tree {
        return vec![
            ("↑↓".into(), "move".into()),
            ("Enter".into(), "open file".into()),
            ("←→".into(), "fold dir".into()),
            ("x".into(), "viewed".into()),
            ("Tab".into(), "pane".into()),
            ("v".into(), "split/inline".into()),
        ];
    }
    let in_threads = app
        .files
        .current
        .as_ref()
        .and_then(|p| app.files.cache.get(p))
        .map(|v| (v.in_threads, v.thread_sel.is_some()));
    match in_threads {
        Some((true, true)) => vec![
            ("↑↓".into(), "comment".into()),
            ("←→".into(), "collapse".into()),
            ("Enter".into(), "reply".into()),
            ("e".into(), "edit".into()),
            ("d".into(), "delete".into()),
            ("r".into(), "resolve".into()),
            ("Esc".into(), "deselect".into()),
        ],
        Some((true, false)) => vec![
            ("Enter".into(), "new pending comment".into()),
            ("↑↓".into(), "select comment".into()),
            ("Esc".into(), "back to lines".into()),
        ],
        _ => vec![
            ("↑↓".into(), "line".into()),
            ("←→".into(), "columns / expand fold".into()),
            ("Enter".into(), "comment".into()),
            ("Tab".into(), "pane".into()),
            ("v".into(), "split/inline".into()),
            ("x".into(), "viewed".into()),
        ],
    }
}

/// Route a mouse-wheel event to the pane under the pointer. The two panes
/// scroll without a selection or cursor move: the shown file changes only
/// on a click or on Enter.
pub fn handle_scroll<B: Backend>(app: &mut App<B>, col: u16, row: u16, down: bool) {
    let pos = Position::new(col, row);
    if app.files.side_rect.contains(pos) {
        // The render clamps the scroll to the last full page.
        app.files.tree_scroll = if down {
            app.files.tree_scroll.saturating_add(3)
        } else {
            app.files.tree_scroll.saturating_sub(3)
        };
    } else if app.files.content_rect.contains(pos)
        && let Some(path) = app.files.current.clone()
        && let Some(view) = app.files.cache.get_mut(&path)
    {
        view.scroll = if down {
            view.scroll.saturating_add(3)
        } else {
            view.scroll.saturating_sub(3)
        };
    }
}

/// Map a mouse click to what it landed on: a tree row selects that file, a
/// diff line moves the cursor there (focusing the clicked pane), and an
/// inline thread comment jumps straight into thread navigation on it.
pub fn handle_click<B: Backend>(app: &mut App<B>, col: u16, row: u16) {
    let pos = Position::new(col, row);
    let side = app.files.side_rect;
    if side.contains(pos) {
        let inner_y = side.y + 1;
        let inner_h = side.height.saturating_sub(2);
        if row < inner_y || row >= inner_y + inner_h {
            return;
        }
        let idx = app.files.tree_scroll + (row - inner_y) as usize;
        let rows = tree_rows(app);
        if idx < rows.len() {
            app.files.pane = Pane::Tree;
            app.files.tree_sel = idx;
            app.files.tree_snap = true;
            if let Some(TreeRow::File { index, .. }) = rows.get(idx) {
                app.files.current = Some(app.data.files[*index].path.clone());
            }
        }
        return;
    }
    let content = app.files.content_rect;
    if !content.contains(pos) {
        return;
    }
    let inner = Rect::new(
        content.x + 1,
        content.y + 1,
        content.width.saturating_sub(2),
        content.height.saturating_sub(2),
    );
    // The row at `inner.y` is the file header. Content starts below it.
    if !inner.contains(pos) || row == inner.y {
        return;
    }
    let Some(path) = app.files.current.clone() else {
        return;
    };
    ensure_loaded(app, &path);
    let hit = {
        let Some(view) = app.files.cache.get(&path) else {
            return;
        };
        if view.message.is_some() {
            return;
        }
        let width = inner.width as usize;
        let anchor_map = anchors(&app.data, &path, &view.diff);
        let display = display_rows(&view.diff.rows, CONTEXT, &view.expanded);
        let blocks = if app.files.split {
            build_split_blocks(app, view, &display, &anchor_map, width)
        } else {
            build_inline_blocks(app, view, &display, &anchor_map, width)
        };
        let target = view.scroll + (row - inner.y - 1) as usize;
        let mut y = 0;
        let mut hit = None;
        for b in &blocks {
            let h = b.lines.len();
            if target < y + h {
                hit = Some((b.row, b.comment.clone()));
                break;
            }
            y += h;
        }
        hit
    };
    let Some((brow, bcomment)) = hit else {
        return;
    };
    app.files.pane = if app.files.split {
        let half = (inner.width as usize).saturating_sub(1) / 2;
        if (col as usize) < inner.x as usize + half {
            Pane::Left
        } else {
            Pane::Right
        }
    } else {
        Pane::Content
    };
    let Some(view) = app.files.cache.get_mut(&path) else {
        return;
    };
    if let Some(r) = brow {
        view.cursor = r;
    }
    if let Some(sel) = bcomment {
        view.in_threads = true;
        view.thread_sel = Some(sel);
    } else {
        view.in_threads = false;
        view.thread_sel = None;
    }
}

// ---------------------------------------------------------------------------
// The render functions
// ---------------------------------------------------------------------------

pub fn render<B: Backend>(app: &mut App<B>, f: &mut Frame, area: Rect) {
    // Load the shown file if necessary. This occurs on the first render.
    if app.files.current.is_none() {
        let rows = tree_rows(app);
        if let Some(TreeRow::File { index, .. }) =
            rows.iter().find(|r| matches!(r, TreeRow::File { .. }))
        {
            app.files.current = Some(app.data.files[*index].path.clone());
            app.files.tree_sel = rows
                .iter()
                .position(|r| matches!(r, TreeRow::File { .. }))
                .unwrap_or(0);
            app.files.tree_snap = true;
        }
    }
    if let Some(path) = app.files.current.clone() {
        ensure_loaded(app, &path);
    }

    let sidebar_w = (area.width / 4).clamp(24, 44).min(area.width);
    let [side_area, content_area] =
        Layout::horizontal([Constraint::Length(sidebar_w), Constraint::Min(10)]).areas(area);
    app.files.side_rect = side_area;
    app.files.content_rect = content_area;

    render_tree(app, f, side_area);
    render_content(app, f, content_area);
}

fn render_tree<B: Backend>(app: &mut App<B>, f: &mut Frame, area: Rect) {
    let active = app.files.pane == Pane::Tree;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(if active {
            Style::new().fg(SELECTED)
        } else {
            Style::new().fg(Color::DarkGray)
        })
        .title(" files ");
    let inner = block.inner(area);
    f.render_widget(block, area);

    let rows = tree_rows(app);
    app.files.tree_sel = app.files.tree_sel.min(rows.len().saturating_sub(1));
    let viewport = inner.height as usize;
    if std::mem::take(&mut app.files.tree_snap) {
        ensure_visible(&mut app.files.tree_scroll, app.files.tree_sel, 1, viewport);
    }
    app.files.tree_scroll = app
        .files
        .tree_scroll
        .min(rows.len().saturating_sub(viewport));

    let mut lines = Vec::new();
    for (i, row) in rows
        .iter()
        .enumerate()
        .skip(app.files.tree_scroll)
        .take(viewport)
    {
        let selected = i == app.files.tree_sel;
        let mut spans = Vec::new();
        match row {
            TreeRow::Dir { path, depth } => {
                let name = path.rsplit('/').next().unwrap_or(path);
                let arrow = if app.files.collapsed_dirs.contains(path) {
                    "▸"
                } else {
                    "▾"
                };
                spans.push(Span::raw("  ".repeat(*depth)));
                spans.push(Span::styled(
                    format!("{arrow} {name}/"),
                    Style::new().fg(Color::Blue).bold(),
                ));
            }
            TreeRow::File { index, depth } => {
                let fc = &app.data.files[*index];
                let name = fc.path.rsplit('/').next().unwrap_or(&fc.path);
                spans.push(Span::raw("  ".repeat(*depth)));
                spans.push(Span::styled(
                    format!("{} ", fc.status.glyph()),
                    Style::new().fg(match fc.status.glyph() {
                        'A' => ADD_FG,
                        'D' => DEL_FG,
                        _ => Color::Yellow,
                    }),
                ));
                let is_current = app.files.current.as_deref() == Some(fc.path.as_str());
                spans.push(Span::styled(
                    name.to_owned(),
                    if is_current {
                        Style::new().bold()
                    } else {
                        Style::new()
                    },
                ));
                spans.push(Span::styled(
                    format!(" +{} -{}", fc.additions, fc.deletions),
                    Style::new().fg(Color::DarkGray),
                ));
                if fc.viewed {
                    spans.push(Span::styled(" ✓", Style::new().fg(ADD_FG)));
                }
            }
        }
        let mut line = Line::from(spans);
        if selected {
            line.style = Style::new().bg(if active {
                CURSOR_BG
            } else {
                Color::Rgb(40, 40, 48)
            });
        }
        lines.push(line);
    }
    f.render_widget(Paragraph::new(lines), inner);
}

/// Remove the first `n` display columns from a styled span list. This
/// makes the horizontal scroll. A wide character on the limit is removed
/// as a whole.
fn skip_cols(spans: &[(Style, String)], n: usize) -> Vec<(Style, String)> {
    if n == 0 {
        return spans.to_vec();
    }
    let mut to_skip = n;
    let mut out = Vec::new();
    for (style, text) in spans {
        if to_skip == 0 {
            out.push((*style, text.clone()));
            continue;
        }
        let w = display_width(text);
        if w <= to_skip {
            to_skip -= w;
            continue;
        }
        let mut acc = String::new();
        for ch in text.chars() {
            if to_skip > 0 {
                to_skip = to_skip.saturating_sub(UnicodeWidthChar::width(ch).unwrap_or(0));
                continue;
            }
            acc.push(ch);
        }
        out.push((*style, acc));
    }
    out
}

/// Make a span list exactly `width` columns wide. Add spaces or cut the
/// text. Apply the base style below the spans, for example the diff tint
/// or the cursor background.
fn fit_spans(spans: &[(Style, String)], width: usize, base: Style) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut w = 0;
    for (style, text) in spans {
        if w >= width {
            break;
        }
        let tw = display_width(text);
        let text = if w + tw > width {
            truncate_width(text, width - w)
        } else {
            text.clone()
        };
        w += display_width(&text);
        out.push(Span::styled(text, style.patch(base)));
    }
    if w < width {
        out.push(Span::styled(" ".repeat(width - w), base));
    }
    out
}

fn styled_row(view: &FileView, row: &DiffRow) -> Vec<(Style, String)> {
    match row.kind {
        RowKind::Del => row
            .old_line
            .and_then(|l| view.hl_old.get(l as usize - 1).cloned())
            .unwrap_or_default(),
        _ => row
            .new_line
            .and_then(|l| view.hl_new.get(l as usize - 1).cloned())
            .or_else(|| {
                row.old_line
                    .and_then(|l| view.hl_old.get(l as usize - 1).cloned())
            })
            .unwrap_or_default(),
    }
}

struct ContentBlock {
    lines: Vec<Line<'static>>,
    /// The content-list index of this block. The cursor logic uses it.
    row: Option<usize>,
    /// Set when this block is a thread comment: (thread id, comment id).
    comment: Option<(String, String)>,
}

fn gap_line(hidden: usize, width: usize) -> Line<'static> {
    Line::from(Span::styled(
        truncate_width(
            &format!(
                "  ⋯ {hidden} unchanged line{} (→ to expand) ⋯",
                if hidden == 1 { "" } else { "s" }
            ),
            width,
        ),
        Style::new().fg(Color::DarkGray).italic(),
    ))
}

#[allow(clippy::too_many_arguments)]
fn thread_blocks<B: Backend>(
    app: &App<B>,
    view: &FileView,
    threads: &[usize],
    row_idx: usize,
    width: usize,
) -> Vec<ContentBlock> {
    let mut out = Vec::new();
    let inner_w = width.saturating_sub(THREAD_INDENT.len());
    for &ti in threads {
        let t: &ReviewThread = &app.data.threads[ti];
        let collapsed = view
            .collapse_override
            .get(&t.id)
            .copied()
            .unwrap_or(t.resolved);
        let Some(root) = t.comments.first() else {
            continue;
        };
        let sel_of = |cid: &str| {
            view.in_threads
                && view
                    .thread_sel
                    .as_ref()
                    .is_some_and(|(st, sc)| st == &t.id && sc == cid)
        };
        let ghost = view.in_threads && view.thread_sel.is_none();
        if collapsed {
            let line = collapsed_thread_line(t, sel_of(&root.id), ghost, inner_w);
            let mut spans = vec![Span::raw(THREAD_INDENT)];
            spans.extend(line.spans);
            out.push(ContentBlock {
                lines: vec![Line::from(spans)],
                row: Some(row_idx),
                comment: Some((t.id.clone(), root.id.clone())),
            });
            continue;
        }
        for (ci, c) in t.comments.iter().enumerate() {
            let bar = bar_color(emphasis(sel_of(&c.id), ghost), c.pending, t.resolved);
            let mut lines = comment_lines(c, &app.author_badges(c), inner_w, bar, None);
            if ci == 0
                && t.resolved
                && let Some(first) = lines.first_mut()
            {
                first
                    .spans
                    .push(Span::styled("  [resolved]", Style::new().fg(GHOST)));
            }
            let lines: Vec<Line> = lines
                .into_iter()
                .map(|mut l| {
                    l.spans.insert(0, Span::raw(THREAD_INDENT));
                    l
                })
                .collect();
            out.push(ContentBlock {
                lines,
                row: Some(row_idx),
                comment: Some((t.id.clone(), c.id.clone())),
            });
        }
    }
    out
}

/// Give the title of the content pane for the active pane.
fn content_title(pane: Pane, split_mode: bool) -> String {
    if split_mode {
        let l = if pane == Pane::Left {
            " [old] "
        } else {
            " old "
        };
        let r = if pane == Pane::Right {
            " [new] "
        } else {
            " new "
        };
        format!("{l}│{r}")
    } else if pane == Pane::Content {
        " [changes] ".to_owned()
    } else {
        " changes ".to_owned()
    }
}

/// Build the header line of the content pane. The line shows the path, the
/// change counts, an old path, and the viewed state.
fn content_head_line<B: Backend>(app: &App<B>, path: &str, width: usize) -> Line<'static> {
    use std::fmt::Write as _;
    let fc = app.data.files.iter().find(|f| f.path == path);
    let extra = fc
        .map(|fc| {
            let mut s = format!(" +{} -{}", fc.additions, fc.deletions);
            if let Some(old) = &fc.old_path {
                let _ = write!(s, "  (from {old})");
            }
            if fc.viewed {
                s.push_str("  viewed ✓");
            }
            s
        })
        .unwrap_or_default();
    Line::from(vec![
        Span::styled(
            truncate_width(path, width.saturating_sub(display_width(&extra))),
            Style::new().bold(),
        ),
        Span::styled(extra, Style::new().fg(Color::DarkGray)),
    ])
}

/// Find the scroll value that shows the target block, if snap is on.
fn content_scroll(view: &FileView, blocks: &[ContentBlock], viewport: usize) -> usize {
    let mut scroll = view.scroll;
    let total: usize = blocks.iter().map(|b| b.lines.len()).sum();
    let mut y = 0;
    for b in blocks {
        let h = b.lines.len();
        let is_target = if view.in_threads {
            match (&view.thread_sel, &b.comment) {
                (Some(sel), Some(c)) => sel == c,
                (None, _) => b.row == Some(view.cursor) && b.comment.is_none(),
                _ => false,
            }
        } else {
            b.row == Some(view.cursor) && b.comment.is_none()
        };
        if is_target {
            if view.snap {
                ensure_visible(&mut scroll, y, h, viewport);
            }
            break;
        }
        y += h;
    }
    scroll.min(total.saturating_sub(viewport))
}

fn render_content<B: Backend>(app: &mut App<B>, f: &mut Frame, area: Rect) {
    let split_mode = app.files.split;
    let pane = app.files.pane;
    let active = matches!(pane, Pane::Content | Pane::Left | Pane::Right);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(if active {
            Style::new().fg(SELECTED)
        } else {
            Style::new().fg(Color::DarkGray)
        })
        .title(content_title(pane, split_mode));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let Some(path) = app.files.current.clone() else {
        f.render_widget(
            Paragraph::new(Line::from("No file selected.").centered()),
            inner,
        );
        return;
    };
    let width = inner.width as usize;
    let viewport = (inner.height as usize).saturating_sub(1);
    let head_line = content_head_line(app, &path, width);

    let Some(view) = app.files.cache.get(&path) else {
        return;
    };
    if let Some(msg) = &view.message {
        let mut lines = vec![head_line, Line::raw("")];
        for row in wrap_text(msg, width) {
            lines.push(Line::from(row));
        }
        f.render_widget(Paragraph::new(lines), inner);
        return;
    }

    let anchor_map = anchors(&app.data, &path, &view.diff);
    let display = display_rows(&view.diff.rows, CONTEXT, &view.expanded);
    let blocks = if split_mode {
        build_split_blocks(app, view, &display, &anchor_map, width)
    } else {
        build_inline_blocks(app, view, &display, &anchor_map, width)
    };

    let scroll = content_scroll(view, &blocks, viewport);
    if let Some(view) = app.files.cache.get_mut(&path) {
        view.scroll = scroll;
        view.snap = false;
    }

    let mut lines = vec![head_line];
    let mut emitted = 0;
    let mut skip = scroll;
    'outer: for b in &blocks {
        for line in &b.lines {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            if emitted >= viewport {
                break 'outer;
            }
            lines.push(line.clone());
            emitted += 1;
        }
    }
    f.render_widget(Paragraph::new(lines), inner);
}

/// Give the width of the line-number column for a file with `lines` lines.
fn gutter_width(lines: usize) -> usize {
    let digits = lines.checked_ilog10().map_or(1, |d| d.saturating_add(1));
    usize::try_from(digits).unwrap_or(3).max(3)
}

fn build_inline_blocks<B: Backend>(
    app: &App<B>,
    view: &FileView,
    display: &[DisplayRow],
    anchor_map: &HashMap<usize, Vec<usize>>,
    width: usize,
) -> Vec<ContentBlock> {
    let gutter = gutter_width(view.diff.new_lines.len().max(view.diff.old_lines.len()));
    let mut out = Vec::new();
    for (idx, d) in display.iter().enumerate() {
        let cursor_here = app.files.pane == Pane::Content && !view.in_threads && idx == view.cursor;
        match d {
            DisplayRow::Gap { hidden, .. } => {
                let mut line = gap_line(*hidden, width);
                if cursor_here {
                    line.style = Style::new().bg(CURSOR_BG);
                }
                out.push(ContentBlock {
                    lines: vec![line],
                    row: Some(idx),
                    comment: None,
                });
            }
            DisplayRow::Row(r) => {
                let row = &view.diff.rows[*r];
                let (marker, base) = match row.kind {
                    RowKind::Add => ("+", Style::new().bg(ADD_BG)),
                    RowKind::Del => ("-", Style::new().bg(DEL_BG)),
                    RowKind::Context => (" ", Style::new()),
                };
                let base = if cursor_here {
                    Style::new().bg(CURSOR_BG)
                } else {
                    base
                };
                let threads = anchor_map.get(r);
                let mark = if threads.is_some() { "●" } else { " " };
                let old = row
                    .old_line
                    .map_or_else(|| " ".repeat(gutter), |l| format!("{l:>gutter$}"));
                let new = row
                    .new_line
                    .map_or_else(|| " ".repeat(gutter), |l| format!("{l:>gutter$}"));
                let mut spans = vec![
                    Span::styled(
                        format!("{old} {new} "),
                        Style::new().fg(Color::DarkGray).patch(base),
                    ),
                    Span::styled(mark.to_owned(), Style::new().fg(Color::Yellow).patch(base)),
                    Span::styled(
                        marker.to_owned(),
                        Style::new()
                            .fg(match row.kind {
                                RowKind::Add => ADD_FG,
                                RowKind::Del => DEL_FG,
                                RowKind::Context => Color::DarkGray,
                            })
                            .patch(base),
                    ),
                ];
                let used: usize = 2 * gutter + 3;
                spans.extend(fit_spans(
                    &skip_cols(&styled_row(view, row), view.hscroll),
                    width.saturating_sub(used),
                    base,
                ));
                out.push(ContentBlock {
                    lines: vec![Line::from(spans)],
                    row: Some(idx),
                    comment: None,
                });
                if let Some(threads) = threads {
                    out.extend(thread_blocks(app, view, threads, idx, width));
                }
            }
        }
    }
    out
}

/// The shared layout values for one split row.
struct SplitSideCtx {
    gutter: usize,
    half: usize,
    cursor_here: bool,
}

/// Build the spans of one side of one split row.
fn split_side_spans<B: Backend>(
    app: &App<B>,
    view: &FileView,
    anchor_map: &HashMap<usize, Vec<usize>>,
    ctx: &SplitSideCtx,
    row_idx: Option<usize>,
    left: bool,
) -> Vec<Span<'static>> {
    let pane_active = if left {
        app.files.pane == Pane::Left
    } else {
        app.files.pane == Pane::Right
    };
    row_idx.map_or_else(
        || {
            let base = if ctx.cursor_here && pane_active {
                Style::new().bg(CURSOR_BG)
            } else {
                Style::new().bg(Color::Rgb(28, 28, 34))
            };
            vec![Span::styled(" ".repeat(ctx.half), base)]
        },
        |r| {
            let row = &view.diff.rows[r];
            let (marker, tint) = match row.kind {
                RowKind::Add => ("+", Style::new().bg(ADD_BG)),
                RowKind::Del => ("-", Style::new().bg(DEL_BG)),
                RowKind::Context => (" ", Style::new()),
            };
            let base = if ctx.cursor_here && pane_active {
                Style::new().bg(CURSOR_BG)
            } else {
                tint
            };
            let n = if left { row.old_line } else { row.new_line };
            let gutter = ctx.gutter;
            let num = n.map_or_else(|| " ".repeat(gutter), |l| format!("{l:>gutter$}"));
            let mark = if anchor_map.contains_key(&r) {
                "●"
            } else {
                " "
            };
            let mut spans = vec![
                Span::styled(
                    format!("{num} "),
                    Style::new().fg(Color::DarkGray).patch(base),
                ),
                Span::styled(mark.to_owned(), Style::new().fg(Color::Yellow).patch(base)),
                Span::styled(
                    marker.to_owned(),
                    Style::new()
                        .fg(match row.kind {
                            RowKind::Add => ADD_FG,
                            RowKind::Del => DEL_FG,
                            RowKind::Context => Color::DarkGray,
                        })
                        .patch(base),
                ),
            ];
            spans.extend(fit_spans(
                &skip_cols(&styled_row(view, row), view.hscroll),
                ctx.half.saturating_sub(gutter + 3),
                base,
            ));
            spans
        },
    )
}

fn build_split_blocks<B: Backend>(
    app: &App<B>,
    view: &FileView,
    display: &[DisplayRow],
    anchor_map: &HashMap<usize, Vec<usize>>,
    width: usize,
) -> Vec<ContentBlock> {
    let split = split_rows(&view.diff.rows, display);
    let gutter = gutter_width(view.diff.new_lines.len().max(view.diff.old_lines.len()));
    let half = width.saturating_sub(1) / 2;
    let mut out = Vec::new();
    for (idx, sr) in split.iter().enumerate() {
        let cursor_here = !view.in_threads
            && matches!(app.files.pane, Pane::Left | Pane::Right)
            && idx == view.cursor;
        if let Some((_, hidden)) = sr.gap {
            let mut line = gap_line(hidden, width);
            if cursor_here {
                line.style = Style::new().bg(CURSOR_BG);
            }
            out.push(ContentBlock {
                lines: vec![line],
                row: Some(idx),
                comment: None,
            });
            continue;
        }
        let ctx = SplitSideCtx {
            gutter,
            half,
            cursor_here,
        };
        let mut spans = split_side_spans(app, view, anchor_map, &ctx, sr.left, true);
        spans.push(Span::styled("│", Style::new().fg(Color::DarkGray)));
        spans.extend(split_side_spans(
            app, view, anchor_map, &ctx, sr.right, false,
        ));
        out.push(ContentBlock {
            lines: vec![Line::from(spans)],
            row: Some(idx),
            comment: None,
        });
        // A thread from one of the two sides shows below the pair, in
        // full width.
        let mut threads: Vec<usize> = Vec::new();
        for side in [sr.left, sr.right] {
            if let Some(r) = side
                && let Some(v) = anchor_map.get(&r)
            {
                for t in v {
                    if !threads.contains(t) {
                        threads.push(*t);
                    }
                }
            }
        }
        if !threads.is_empty() {
            out.extend(thread_blocks(app, view, &threads, idx, width));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spans(parts: &[&str]) -> Vec<(Style, String)> {
        parts
            .iter()
            .map(|p| (Style::new(), p.to_string()))
            .collect()
    }

    #[test]
    fn skip_cols_across_spans() {
        let s = spans(&["abc", "def"]);
        let out = skip_cols(&s, 0);
        assert_eq!(out.len(), 2);
        let out = skip_cols(&s, 2);
        assert_eq!(out[0].1, "c");
        assert_eq!(out[1].1, "def");
        let out = skip_cols(&s, 4);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1, "ef");
        let out = skip_cols(&s, 6);
        assert!(out.is_empty());
        let out = skip_cols(&s, 99);
        assert!(out.is_empty());
    }

    #[test]
    fn skip_cols_wide_char_straddle() {
        // '世' is 2 columns; skipping 1 drops it whole.
        let s = spans(&["世x"]);
        let out = skip_cols(&s, 1);
        assert_eq!(out[0].1, "x");
    }

    #[test]
    fn tree_dirs_before_files() {
        let paths = ["b.rs", "a/x.rs", "a/b/y.rs"];
        let rows = build_tree(&paths, &HashSet::new());
        assert_eq!(
            rows,
            vec![
                TreeRow::Dir {
                    path: "a".into(),
                    depth: 0
                },
                TreeRow::Dir {
                    path: "a/b".into(),
                    depth: 1
                },
                TreeRow::File { index: 2, depth: 2 },
                TreeRow::File { index: 1, depth: 1 },
                TreeRow::File { index: 0, depth: 0 },
            ]
        );
        let collapsed: HashSet<String> = ["a".to_owned()].into();
        let rows = build_tree(&paths, &collapsed);
        assert_eq!(rows.len(), 2); // a/ (collapsed) and b.rs
    }
}
