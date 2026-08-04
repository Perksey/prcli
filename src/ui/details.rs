//! PR details (conversation) view: description, timeline, review threads.

use std::collections::{HashMap, HashSet};

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::backend::{
    Backend, Comment, CommentKind, PrData, ReviewState, ReviewThread, TimelineEntry,
};

use super::{
    Action, ApiOp, App, ComposeIntent, GHOST, PENDING, SELECTED, bar_color, collapsed_thread_line,
    comment_lines, ensure_visible,
};

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ItemId {
    Description,
    Issue(String),
    ReviewHeader(String),
    ThreadComment { thread: String, comment: String },
}

pub struct DetailsState {
    pub selected: Option<ItemId>,
    pub ghost: Option<ItemId>,
    /// Explicit user collapse/expand overrides, by thread id.
    pub collapse_override: HashMap<String, bool>,
    pub scroll: usize,
    pub scroll_to_bottom: bool,
    /// Set on keyboard navigation: the next render scrolls the selection
    /// into view. Mouse-wheel scrolling leaves it unset.
    pub snap: bool,
    pub viewport: usize,
    /// Last-rendered area, used to map mouse clicks to items.
    pub area: Rect,
}

impl DetailsState {
    pub fn new() -> Self {
        Self {
            selected: None,
            ghost: None,
            collapse_override: HashMap::new(),
            scroll: 0,
            scroll_to_bottom: false,
            snap: false,
            viewport: 1,
            area: Rect::default(),
        }
    }

    pub fn collapsed(&self, t: &ReviewThread) -> bool {
        self.collapse_override
            .get(&t.id)
            .copied()
            .unwrap_or(t.resolved)
    }
}

/// Thread ids not attached to any review entry in the timeline (defensive:
/// they are rendered at the end so nothing is ever hidden).
fn leftover_threads(data: &PrData) -> Vec<String> {
    let covered: HashSet<&str> = data
        .timeline
        .iter()
        .filter_map(|e| match e {
            TimelineEntry::Review { thread_ids, .. } => Some(thread_ids),
            _ => None,
        })
        .flatten()
        .map(String::as_str)
        .collect();
    data.threads
        .iter()
        .filter(|t| !covered.contains(t.id.as_str()) && !t.comments.is_empty())
        .map(|t| t.id.clone())
        .collect()
}

/// The navigable items, in display order, honoring collapsed threads.
pub fn item_order<B: Backend>(app: &App<B>) -> Vec<ItemId> {
    let data = &app.data;
    let mut out = vec![ItemId::Description];
    let push_thread = |out: &mut Vec<ItemId>, tid: &str| {
        let Some(t) = data.thread(tid) else { return };
        let Some(root) = t.comments.first() else {
            return;
        };
        out.push(ItemId::ThreadComment {
            thread: t.id.clone(),
            comment: root.id.clone(),
        });
        if !app.details.collapsed(t) {
            for c in &t.comments[1..] {
                out.push(ItemId::ThreadComment {
                    thread: t.id.clone(),
                    comment: c.id.clone(),
                });
            }
        }
    };
    for entry in &data.timeline {
        match entry {
            TimelineEntry::Comment(c) => out.push(ItemId::Issue(c.id.clone())),
            TimelineEntry::Review { id, thread_ids, .. } => {
                out.push(ItemId::ReviewHeader(id.clone()));
                for tid in thread_ids {
                    push_thread(&mut out, tid);
                }
            }
            TimelineEntry::Event { .. } => {}
        }
    }
    for tid in leftover_threads(data) {
        push_thread(&mut out, &tid);
    }
    out
}

pub fn reconcile<B: Backend>(app: &mut App<B>) {
    let order = item_order(app);
    if let Some(sel) = &app.details.selected
        && !order.contains(sel)
    {
        app.details.selected = None;
    }
    if let Some(g) = &app.details.ghost
        && !order.contains(g)
    {
        app.details.ghost = None;
    }
}

fn comment_for<'a>(data: &'a PrData, id: &ItemId) -> Option<&'a Comment> {
    match id {
        ItemId::Description => Some(&data.description),
        ItemId::Issue(cid) => data.timeline.iter().find_map(|e| match e {
            TimelineEntry::Comment(c) if &c.id == cid => Some(c),
            _ => None,
        }),
        ItemId::ReviewHeader(rid) => data.timeline.iter().find_map(|e| match e {
            TimelineEntry::Review { id, comment, .. } if id == rid => Some(comment),
            _ => None,
        }),
        ItemId::ThreadComment { thread, comment } => data
            .thread(thread)
            .and_then(|t| t.comments.iter().find(|c| &c.id == comment)),
    }
}

// ---------------------------------------------------------------------------
// Key handling
// ---------------------------------------------------------------------------

pub fn handle_key<B: Backend>(app: &mut App<B>, key: KeyEvent) -> Option<Action> {
    match key.code {
        KeyCode::Down | KeyCode::Up => {
            let order = item_order(app);
            if order.is_empty() {
                return None;
            }
            app.details.ghost = None;
            app.details.snap = true;
            let next = match &app.details.selected {
                None => 0,
                Some(sel) => {
                    let idx = order.iter().position(|i| i == sel).unwrap_or(0);
                    if key.code == KeyCode::Down {
                        (idx + 1).min(order.len() - 1)
                    } else {
                        idx.saturating_sub(1)
                    }
                }
            };
            app.details.selected = Some(order[next].clone());
            None
        }
        KeyCode::Left => {
            if let Some(ItemId::ThreadComment { thread, .. }) = app.details.selected.clone()
                && let Some(t) = app.data.thread(&thread)
            {
                let root = t.comments.first().map(|c| c.id.clone());
                app.details.collapse_override.insert(thread.clone(), true);
                if let Some(root) = root {
                    app.details.selected = Some(ItemId::ThreadComment {
                        thread,
                        comment: root,
                    });
                }
            }
            None
        }
        KeyCode::Right => {
            if let Some(ItemId::ThreadComment { thread, .. }) = app.details.selected.clone() {
                app.details.collapse_override.insert(thread, false);
            }
            None
        }
        KeyCode::Esc => {
            if let Some(sel) = app.details.selected.take() {
                app.details.ghost = Some(sel);
            }
            None
        }
        KeyCode::Enter => {
            match app.details.selected.clone() {
                Some(ItemId::ThreadComment { thread, .. }) => {
                    let title = app
                        .data
                        .thread(&thread)
                        .map(|t| {
                            format!(
                                "Reply to thread on {}{}",
                                t.path,
                                t.line.map(|l| format!(":{l}")).unwrap_or_default()
                            )
                        })
                        .unwrap_or_else(|| "Reply".into());
                    app.open_compose(
                        ComposeIntent::Reply { thread_id: thread },
                        title,
                        String::new(),
                    );
                }
                _ => {
                    // Not a review comment (or nothing selected): comment on
                    // the PR itself, from the bottom of the conversation.
                    app.details.scroll_to_bottom = true;
                    app.open_compose(
                        ComposeIntent::PrComment,
                        "Comment on pull request".into(),
                        String::new(),
                    );
                }
            }
            None
        }
        KeyCode::Char('r') => {
            if let Some(ItemId::ThreadComment { thread, .. }) = app.details.selected.clone() {
                let resolved = app
                    .data
                    .thread(&thread)
                    .map(|t| t.resolved)
                    .unwrap_or(false);
                return Some(Action::Api(ApiOp::SetResolved {
                    thread_id: thread,
                    resolved: !resolved,
                }));
            }
            None
        }
        KeyCode::Char('e') => {
            if let Some(sel) = app.details.selected.clone()
                && let Some(c) = comment_for(&app.data, &sel)
            {
                if c.can_edit {
                    let (kind, id, body) = (c.kind, c.id.clone(), c.body.clone());
                    let title = match kind {
                        CommentKind::PrBody => "Edit PR description",
                        _ => "Edit comment",
                    };
                    app.open_compose(ComposeIntent::Edit { kind, id }, title.into(), body);
                } else {
                    app.notify("You cannot edit this comment: it is not yours.");
                }
            }
            None
        }
        KeyCode::Char('d') => {
            if let Some(sel) = app.details.selected.clone()
                && let Some(c) = comment_for(&app.data, &sel)
            {
                let c = c.clone();
                app.request_delete(&c);
            }
            None
        }
        KeyCode::PageDown => {
            app.details.scroll = app.details.scroll.saturating_add(app.details.viewport / 2);
            None
        }
        KeyCode::PageUp => {
            app.details.scroll = app.details.scroll.saturating_sub(app.details.viewport / 2);
            None
        }
        _ => None,
    }
}

pub fn key_hints<B: Backend>(app: &App<B>) -> Vec<(String, String)> {
    let mut keys: Vec<(String, String)> = vec![("↑↓".into(), "navigate".into())];
    match &app.details.selected {
        Some(ItemId::ThreadComment { thread, .. }) => {
            let resolved = app.data.thread(thread).map(|t| t.resolved).unwrap_or(false);
            keys.push(("←→".into(), "collapse/expand".into()));
            keys.push(("Enter".into(), "reply".into()));
            keys.push(("e".into(), "edit".into()));
            keys.push(("d".into(), "delete".into()));
            keys.push((
                "r".into(),
                if resolved { "unresolve" } else { "resolve" }.into(),
            ));
            keys.push(("Esc".into(), "deselect".into()));
        }
        Some(_) => {
            keys.push(("Enter".into(), "comment on PR".into()));
            keys.push(("e".into(), "edit".into()));
            keys.push(("d".into(), "delete".into()));
            keys.push(("Esc".into(), "deselect".into()));
        }
        None => {
            keys.push(("Enter".into(), "comment on PR".into()));
            keys.push(("PgUp/PgDn".into(), "scroll".into()));
        }
    }
    keys
}

/// Select the comment under a mouse click, if any.
pub fn handle_click<B: Backend>(app: &mut App<B>, col: u16, row: u16) {
    let area = app.details.area;
    if !area.contains(Position::new(col, row)) {
        return;
    }
    let width = (area.width.saturating_sub(1) as usize).max(20);
    let blocks = build_blocks(app, width);
    let target = app.details.scroll + (row - area.y) as usize;
    let mut y = 0;
    for b in blocks {
        let h = b.lines.len();
        if target < y + h {
            if let Some(item) = b.item {
                app.details.ghost = None;
                app.details.selected = Some(item);
            }
            return;
        }
        y += h;
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

struct BlockSpec {
    lines: Vec<Line<'static>>,
    item: Option<ItemId>,
}

fn state_color(state: ReviewState) -> Color {
    match state {
        ReviewState::Approved => Color::Green,
        ReviewState::ChangesRequested => Color::Red,
        ReviewState::Pending => PENDING,
        _ => Color::Rgb(90, 90, 110),
    }
}

fn indent(mut lines: Vec<Line<'static>>, pad: &'static str) -> Vec<Line<'static>> {
    for line in &mut lines {
        line.spans.insert(0, Span::raw(pad));
    }
    lines
}

fn build_blocks<B: Backend>(app: &App<B>, width: usize) -> Vec<BlockSpec> {
    let data = &app.data;
    let sel = &app.details.selected;
    let ghost = &app.details.ghost;
    let mut blocks = Vec::new();

    let is_sel = |id: &ItemId| Some(id) == sel.as_ref();
    let is_ghost = |id: &ItemId| Some(id) == ghost.as_ref();

    let push_comment = |blocks: &mut Vec<BlockSpec>,
                        c: &Comment,
                        id: ItemId,
                        extra: Option<&str>,
                        bar: Option<Color>| {
        let bar = bar.unwrap_or_else(|| bar_color(is_sel(&id), is_ghost(&id), c.pending, false));
        let bar = if is_sel(&id) {
            SELECTED
        } else if is_ghost(&id) {
            GHOST
        } else {
            bar
        };
        let mut lines = comment_lines(c, &app.author_badges(c), width, bar, extra);
        lines.push(Line::raw(""));
        blocks.push(BlockSpec {
            lines,
            item: Some(id),
        });
    };

    // Description first, treated as a comment.
    push_comment(
        &mut blocks,
        &data.description,
        ItemId::Description,
        Some("(description)"),
        None,
    );

    let push_thread = |blocks: &mut Vec<BlockSpec>, tid: &str| {
        let Some(t) = data.thread(tid) else { return };
        let Some(root) = t.comments.first() else {
            return;
        };
        let root_id = ItemId::ThreadComment {
            thread: t.id.clone(),
            comment: root.id.clone(),
        };
        if app.details.collapsed(t) {
            let line = collapsed_thread_line(t, is_sel(&root_id), is_ghost(&root_id), width);
            blocks.push(BlockSpec {
                lines: vec![line, Line::raw("")],
                item: Some(root_id),
            });
            return;
        }
        // Context line + root comment.
        let mut ctx = format!(
            "▾ {}{}",
            t.path,
            t.line.map(|l| format!(":{l}")).unwrap_or_default()
        );
        if t.resolved {
            ctx.push_str("  [resolved]");
        }
        if t.outdated {
            ctx.push_str("  [outdated]");
        }
        let mut lines = vec![Line::from(Span::styled(
            ctx,
            Style::new().fg(Color::DarkGray).italic(),
        ))];
        let bar = bar_color(
            is_sel(&root_id),
            is_ghost(&root_id),
            root.pending,
            t.resolved,
        );
        lines.extend(comment_lines(
            root,
            &app.author_badges(root),
            width,
            bar,
            None,
        ));
        blocks.push(BlockSpec {
            lines,
            item: Some(root_id),
        });
        for c in &t.comments[1..] {
            let id = ItemId::ThreadComment {
                thread: t.id.clone(),
                comment: c.id.clone(),
            };
            let bar = bar_color(is_sel(&id), is_ghost(&id), c.pending, t.resolved);
            let lines = indent(
                comment_lines(c, &app.author_badges(c), width.saturating_sub(4), bar, None),
                "    ",
            );
            blocks.push(BlockSpec {
                lines,
                item: Some(id),
            });
        }
        blocks.push(BlockSpec {
            lines: vec![Line::raw("")],
            item: None,
        });
    };

    for entry in &data.timeline {
        match entry {
            TimelineEntry::Comment(c) => {
                push_comment(&mut blocks, c, ItemId::Issue(c.id.clone()), None, None);
            }
            TimelineEntry::Event { icon, text, date } => {
                let when = date
                    .map(|d| format!("  {}", d.format("%Y-%m-%d %H:%M")))
                    .unwrap_or_default();
                blocks.push(BlockSpec {
                    lines: vec![
                        Line::from(vec![
                            Span::styled(format!(" {icon} "), Style::new().fg(Color::DarkGray)),
                            Span::styled(text.clone(), Style::new().fg(Color::Gray)),
                            Span::styled(when, Style::new().fg(Color::DarkGray)),
                        ]),
                        Line::raw(""),
                    ],
                    item: None,
                });
            }
            TimelineEntry::Review {
                id,
                state,
                comment,
                thread_ids,
            } => {
                let hid = ItemId::ReviewHeader(id.clone());
                push_comment(
                    &mut blocks,
                    comment,
                    hid,
                    Some(state.verb()),
                    Some(state_color(*state)),
                );
                for tid in thread_ids {
                    push_thread(&mut blocks, tid);
                }
            }
        }
    }
    for tid in leftover_threads(data) {
        push_thread(&mut blocks, &tid);
    }
    blocks
}

pub fn render<B: Backend>(app: &mut App<B>, f: &mut Frame, area: Rect) {
    app.details.area = area;
    let width = area.width.saturating_sub(1) as usize;
    let blocks = build_blocks(app, width.max(20));
    let heights: Vec<usize> = blocks.iter().map(|b| b.lines.len()).collect();
    let total: usize = heights.iter().sum();
    let viewport = area.height as usize;
    app.details.viewport = viewport;

    let max_scroll = total.saturating_sub(viewport);
    if app.details.scroll_to_bottom {
        app.details.scroll = max_scroll;
        app.details.scroll_to_bottom = false;
    }
    if app.details.snap
        && let Some(sel) = &app.details.selected
    {
        let mut y = 0;
        for (b, h) in blocks.iter().zip(&heights) {
            if b.item.as_ref() == Some(sel) {
                ensure_visible(&mut app.details.scroll, y, *h, viewport);
                break;
            }
            y += h;
        }
    }
    app.details.snap = false;
    app.details.scroll = app.details.scroll.min(max_scroll);

    let all: Vec<Line> = blocks.into_iter().flat_map(|b| b.lines).collect();
    let visible: Vec<Line> = all
        .into_iter()
        .skip(app.details.scroll)
        .take(viewport)
        .collect();
    f.render_widget(Paragraph::new(visible), area);
}
