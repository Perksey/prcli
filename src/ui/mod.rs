// Copyright (c) [2026] Dylan Perks
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0. If a copy of the MPL was not
// distributed with this file, You can obtain one at http://mozilla.org/MPL/2.0/.

//! The application shell.
//!
//! This module controls the terminal, the event loop, and the overlays
//! (the composer and the dialogs). It gives the API mutations to the
//! background queue in [`api`]. It also has the render helpers that the two
//! views share.

pub mod api;
pub mod composer;
pub mod details;
pub mod files;

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::{execute, terminal::supports_keyboard_enhancement};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::{DefaultTerminal, Frame};
use tokio::runtime::Runtime;
use unicode_width::UnicodeWidthChar;

use crate::backend::{Backend, Comment, CommentKind, DiffSide, PrData, ReviewEvent, ReviewThread};
use crate::highlight::Highlighter;
pub use api::ApiOp;
use api::{ApiEvent, ApiQueue, Draft};
use composer::Composer;
use details::DetailsState;
use files::FilesState;

/// The message for an action on an item that is still being posted.
const STILL_POSTING: &str = "This comment is still being posted. Try again in a moment.";

// The color palette.
pub const SELECTED: Color = Color::Cyan;
pub const GHOST: Color = Color::DarkGray;
pub const PENDING: Color = Color::Yellow;
pub const RESOLVED: Color = Color::DarkGray;
pub const ADD_FG: Color = Color::Green;
pub const DEL_FG: Color = Color::Red;
pub const ADD_BG: Color = Color::Rgb(18, 51, 24);
pub const DEL_BG: Color = Color::Rgb(66, 24, 24);
pub const CURSOR_BG: Color = Color::Rgb(50, 50, 70);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum View {
    Details,
    Files,
}

#[derive(Clone)]
pub enum ComposeIntent {
    PrComment,
    Reply {
        thread_id: String,
    },
    NewThread {
        path: String,
        line: u32,
        side: DiffSide,
    },
    Edit {
        kind: CommentKind,
        id: String,
    },
    ReviewSubmit {
        event: ReviewEvent,
    },
    EditTitle,
}

impl ComposeIntent {
    const fn single_line(&self) -> bool {
        matches!(self, Self::EditTitle)
    }
}

pub struct ComposeState {
    intent: ComposeIntent,
    title: String,
    composer: Composer,
    initial: String,
}

pub enum Overlay {
    Compose(ComposeState),
    ConfirmDiscard {
        resume: ComposeState,
    },
    /// Ask where a reply must go. The default posts it immediately. The
    /// other option puts it in the pending review of the viewer.
    ReplyChoice {
        resume: ComposeState,
    },
    ConfirmDelete {
        kind: CommentKind,
        id: String,
    },
    Notify {
        msg: String,
        resume: Option<ComposeState>,
    },
}

pub enum Action {
    Quit,
    Api(ApiOp),
}

/// The time between two checks for API results while no input arrives.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// The frames of the activity indicator.
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

pub struct App<B: Backend> {
    pub rt: Runtime,
    pub backend: Arc<B>,
    pub data: PrData,
    pub view: View,
    pub details: DetailsState,
    pub files: FilesState,
    pub overlay: Option<Overlay>,
    /// The notifications that wait until the current overlay closes. A
    /// background failure must not replace the overlay that the user works
    /// in.
    pub notices: VecDeque<Overlay>,
    /// The mutations that run in the background.
    pub api: ApiQueue,
    /// The frame counter of the activity indicator.
    pub spinner: usize,
    pub shift_enter: bool,
    pub highlighter: Highlighter,
}

pub fn run<B: Backend>(rt: Runtime, backend: B) -> Result<()> {
    let mut terminal = ratatui::init();
    let shift_enter = matches!(supports_keyboard_enhancement(), Ok(true));
    if shift_enter {
        let _ = execute!(
            std::io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    }
    let _ = execute!(std::io::stdout(), EnableMouseCapture);
    let result = run_inner(&mut terminal, rt, backend, shift_enter);
    let _ = execute!(std::io::stdout(), DisableMouseCapture);
    if shift_enter {
        let _ = execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
    }
    ratatui::restore();
    result
}

fn run_inner<B: Backend>(
    terminal: &mut DefaultTerminal,
    rt: Runtime,
    backend: B,
    shift_enter: bool,
) -> Result<()> {
    draw_splash(terminal, "Loading pull request...")?;
    let data = rt.block_on(backend.load())?;
    let backend = Arc::new(backend);
    let api = ApiQueue::start(Arc::clone(&backend), rt.handle().clone());
    let mut app = App {
        rt,
        backend,
        data,
        view: View::Details,
        details: DetailsState::new(),
        files: FilesState::new(),
        overlay: None,
        notices: VecDeque::new(),
        api,
        spinner: 0,
        shift_enter,
        highlighter: Highlighter::new(),
    };
    // Set the base value for head-change detection. Without it, the
    // first refresh looks like a head change. That change would remove all
    // per-file view state.
    app.files.last_head.clone_from(&app.data.head);
    let mut redraw = true;
    loop {
        if redraw {
            terminal.draw(|f| app.render(f))?;
            redraw = false;
        }
        if event::poll(POLL_INTERVAL)? {
            redraw = true;
            match event::read()? {
                Event::Key(key)
                    if key.kind == KeyEventKind::Press || key.kind == KeyEventKind::Repeat =>
                {
                    match app.handle_key(key) {
                        Some(Action::Quit) => break,
                        Some(Action::Api(op)) => app.submit_api(op),
                        None => {}
                    }
                }
                Event::Mouse(me) => app.handle_mouse(me),
                _ => {}
            }
        }
        if app.api.pending() > 0 {
            // Animate the activity indicator.
            app.spinner = app.spinner.wrapping_add(1);
            redraw = true;
        }
        redraw |= app.process_api_events();
        redraw |= app.show_next_notice();
    }
    app.shutdown(terminal)
}

fn draw_splash(terminal: &mut DefaultTerminal, msg: &str) -> Result<()> {
    terminal.draw(|f| {
        let area = f.area();
        let line = Line::from(msg).centered();
        let y = area.y + area.height / 2;
        f.render_widget(line, Rect::new(area.x, y, area.width, 1));
    })?;
    Ok(())
}

impl<B: Backend> App<B> {
    // -------------------------------------------------------------------
    // The key handlers
    // -------------------------------------------------------------------

    fn handle_key(&mut self, key: KeyEvent) -> Option<Action> {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Some(Action::Quit);
        }
        if self.overlay.is_some() {
            return self.handle_overlay_key(key);
        }
        match key.code {
            KeyCode::Char('f') => {
                self.view = if self.view == View::Details {
                    View::Files
                } else {
                    View::Details
                };
                None
            }
            KeyCode::Char('t') => {
                self.open_compose(
                    ComposeIntent::EditTitle,
                    "Edit PR title".into(),
                    self.data.title.clone(),
                );
                None
            }
            KeyCode::Char('a') => self.open_review(ReviewEvent::Approve),
            KeyCode::Char('o') => self.open_review(ReviewEvent::RequestChanges),
            KeyCode::Char('c') => self.open_review(ReviewEvent::Comment),
            _ => match self.view {
                View::Details => details::handle_key(self, key),
                View::Files => files::handle_key(self, key),
            },
        }
    }

    fn handle_mouse(&mut self, me: MouseEvent) {
        if self.overlay.is_some() {
            return;
        }
        match me.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let down = me.kind == MouseEventKind::ScrollDown;
                match self.view {
                    View::Details => {
                        // Scroll without a limit. The render step clamps
                        // the value to the content height.
                        self.details.scroll = if down {
                            self.details.scroll.saturating_add(3)
                        } else {
                            self.details.scroll.saturating_sub(3)
                        };
                    }
                    View::Files => files::handle_scroll(self, me.column, me.row, down),
                }
            }
            MouseEventKind::Down(MouseButton::Left) => match self.view {
                View::Details => details::handle_click(self, me.column, me.row),
                View::Files => files::handle_click(self, me.column, me.row),
            },
            _ => {}
        }
    }

    /// Ask for confirmation before the deletion of `c`. If deletion is
    /// not possible, tell the user why.
    pub fn request_delete(&mut self, c: &Comment) {
        if api::is_local(&c.id) {
            self.notify_still_posting();
            return;
        }
        match c.kind {
            CommentKind::PrBody => self.notify("The PR description cannot be deleted."),
            CommentKind::ReviewBody => self.notify("Review summaries cannot be deleted."),
            _ if !c.can_delete => self.notify("You cannot delete this comment: it is not yours."),
            _ => {
                self.overlay = Some(Overlay::ConfirmDelete {
                    kind: c.kind,
                    id: c.id.clone(),
                });
            }
        }
    }

    fn open_review(&mut self, event: ReviewEvent) -> Option<Action> {
        let title = match event {
            ReviewEvent::Approve => "Approve pull request",
            ReviewEvent::RequestChanges => "Request changes",
            ReviewEvent::Comment => "Submit review comment",
        };
        let pending_note = if self.data.has_pending_review {
            " (includes pending comments)"
        } else {
            ""
        };
        self.open_compose(
            ComposeIntent::ReviewSubmit { event },
            format!("{title}{pending_note}"),
            String::new(),
        );
        None
    }

    pub fn open_compose(&mut self, intent: ComposeIntent, title: String, initial: String) {
        // An item that is still being posted has no id on the forge yet.
        // Thus it cannot be edited or get a reply.
        let target = match &intent {
            ComposeIntent::Reply { thread_id } => Some(thread_id),
            ComposeIntent::Edit { id, .. } => Some(id),
            _ => None,
        };
        if target.is_some_and(|id| api::is_local(id)) {
            self.notify_still_posting();
            return;
        }
        self.overlay = Some(Overlay::Compose(ComposeState {
            intent,
            title,
            composer: Composer::with_text(&initial),
            initial,
        }));
    }

    fn handle_overlay_key(&mut self, key: KeyEvent) -> Option<Action> {
        let overlay = self.overlay.take()?;
        match overlay {
            Overlay::Notify { resume, .. } => {
                // Each key closes the notification.
                self.overlay = resume.map(Overlay::Compose);
                None
            }
            Overlay::ConfirmDiscard { resume } => match key.code {
                KeyCode::Char('y' | 'Y') | KeyCode::Enter => None,
                _ => {
                    self.overlay = Some(Overlay::Compose(resume));
                    None
                }
            },
            Overlay::ConfirmDelete { kind, id } => match key.code {
                KeyCode::Char('y' | 'Y') | KeyCode::Enter => {
                    Some(Action::Api(ApiOp::DeleteComment { kind, id }))
                }
                _ => None,
            },
            Overlay::ReplyChoice { resume } => {
                let thread_id = match &resume.intent {
                    ComposeIntent::Reply { thread_id } => thread_id.clone(),
                    _ => String::new(),
                };
                let body = resume.composer.text();
                match key.code {
                    KeyCode::Enter | KeyCode::Char('i' | 'p') if !thread_id.is_empty() => {
                        let pending = key.code == KeyCode::Char('p');
                        // Put the composer back. Then a failure returns
                        // the user to it.
                        self.overlay = Some(Overlay::Compose(resume));
                        Some(Action::Api(ApiOp::Reply {
                            thread_id,
                            body,
                            pending,
                        }))
                    }
                    _ => {
                        // Esc, or an other key, goes back to the composer.
                        self.overlay = Some(Overlay::Compose(resume));
                        None
                    }
                }
            }
            Overlay::Compose(mut cs) => {
                let newline = key.code == KeyCode::Enter
                    && (key.modifiers.contains(KeyModifiers::SHIFT)
                        || key.modifiers.contains(KeyModifiers::ALT));
                match key.code {
                    KeyCode::Enter if newline && !cs.intent.single_line() => {
                        cs.composer.insert_newline();
                        self.overlay = Some(Overlay::Compose(cs));
                    }
                    KeyCode::Enter if !newline => return self.submit_compose(cs),
                    KeyCode::Esc => {
                        if cs.composer.text() != cs.initial {
                            self.overlay = Some(Overlay::ConfirmDiscard { resume: cs });
                        }
                    }
                    KeyCode::Backspace => {
                        cs.composer.backspace();
                        self.overlay = Some(Overlay::Compose(cs));
                    }
                    KeyCode::Delete => {
                        cs.composer.delete();
                        self.overlay = Some(Overlay::Compose(cs));
                    }
                    KeyCode::Left => {
                        cs.composer.move_left();
                        self.overlay = Some(Overlay::Compose(cs));
                    }
                    KeyCode::Right => {
                        cs.composer.move_right();
                        self.overlay = Some(Overlay::Compose(cs));
                    }
                    KeyCode::Up => {
                        cs.composer.move_up();
                        self.overlay = Some(Overlay::Compose(cs));
                    }
                    KeyCode::Down => {
                        cs.composer.move_down();
                        self.overlay = Some(Overlay::Compose(cs));
                    }
                    KeyCode::Home => {
                        cs.composer.move_home();
                        self.overlay = Some(Overlay::Compose(cs));
                    }
                    KeyCode::End => {
                        cs.composer.move_end();
                        self.overlay = Some(Overlay::Compose(cs));
                    }
                    KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        cs.composer.insert_char(ch);
                        self.overlay = Some(Overlay::Compose(cs));
                    }
                    _ => {
                        self.overlay = Some(Overlay::Compose(cs));
                    }
                }
                None
            }
        }
    }

    fn submit_compose(&mut self, cs: ComposeState) -> Option<Action> {
        let body = cs.composer.text();
        let empty = body.trim().is_empty();
        // The forge refuses an empty text, except for an approval or a
        // change request. For an empty text, keep the composer open.
        let needs_body = !matches!(
            cs.intent,
            ComposeIntent::ReviewSubmit { event } if !event.requires_body()
        );
        if empty && needs_body {
            if let ComposeIntent::ReviewSubmit { .. } = cs.intent {
                self.overlay = Some(Overlay::Notify {
                    msg: "A comment is required for a review without approval or rejection.".into(),
                    resume: Some(cs),
                });
            } else {
                self.overlay = Some(Overlay::Compose(cs));
            }
            return None;
        }
        // A reply asks the user where it must go. But if the thread is a
        // pending draft, only the pending review is possible. Then do not
        // ask.
        if let ComposeIntent::Reply { thread_id } = &cs.intent {
            let root_pending = self
                .data
                .thread(thread_id)
                .and_then(|t| t.comments.first())
                .is_some_and(|c| c.pending);
            if !root_pending {
                self.overlay = Some(Overlay::ReplyChoice { resume: cs });
                return None;
            }
            let op = ApiOp::Reply {
                thread_id: thread_id.clone(),
                body,
                pending: true,
            };
            self.overlay = Some(Overlay::Compose(cs));
            return Some(Action::Api(op));
        }
        let op = match &cs.intent {
            ComposeIntent::PrComment => ApiOp::PostPrComment { body },
            ComposeIntent::Reply { .. } => unreachable!("handled above"),
            ComposeIntent::NewThread { path, line, side } => ApiOp::NewThread {
                path: path.clone(),
                line: *line,
                side: *side,
                body,
            },
            ComposeIntent::Edit { kind, id } => ApiOp::EditComment {
                kind: *kind,
                id: id.clone(),
                body,
            },
            ComposeIntent::ReviewSubmit { event } => ApiOp::SubmitReview {
                event: *event,
                body,
            },
            ComposeIntent::EditTitle => ApiOp::SetTitle { title: body },
        };
        self.overlay = Some(Overlay::Compose(cs));
        Some(Action::Api(op))
    }

    // -------------------------------------------------------------------
    // The API calls
    // -------------------------------------------------------------------

    /// Give `op` to the background queue. Close the composer at once. If
    /// the operation fails later, the composer opens again with its text.
    fn submit_api(&mut self, op: ApiOp) {
        let compose = match self.overlay.take() {
            Some(Overlay::Compose(cs)) => Some(cs),
            other => {
                self.overlay = other;
                None
            }
        };
        if op.target_id().is_some_and(api::is_local) {
            self.overlay = Some(Overlay::Notify {
                msg: STILL_POSTING.into(),
                resume: compose,
            });
            return;
        }
        let thread = match &op {
            ApiOp::Reply { thread_id, .. } => {
                let t = self.data.thread(thread_id).cloned();
                if t.is_none() {
                    self.overlay = Some(Overlay::Notify {
                        msg: "The thread no longer exists.".into(),
                        resume: compose,
                    });
                    return;
                }
                t
            }
            _ => None,
        };
        let draft = compose.map(|cs| Draft {
            body: cs.composer.text(),
            intent: cs.intent,
            title: cs.title,
            initial: cs.initial,
        });
        if let Err(e) = self.api.submit(&mut self.data, op, thread, draft) {
            self.notify(format!("{e:#}"));
            return;
        }
        // The optimistic update can add or change items.
        self.after_reload();
    }

    /// Handle the results of the background operations. Return true if
    /// the interface must be drawn again.
    fn process_api_events(&mut self) -> bool {
        let mut changed = false;
        while let Some(event) = self.api.poll() {
            changed = true;
            match event {
                ApiEvent::Completed => {}
                ApiEvent::Failed { message, draft } => {
                    let resume = draft.map(|d| ComposeState {
                        composer: Composer::with_text(&d.body),
                        intent: d.intent,
                        title: d.title,
                        initial: d.initial,
                    });
                    self.notices.push_back(Overlay::Notify {
                        msg: message,
                        resume,
                    });
                }
                ApiEvent::Reloaded(data) => {
                    self.data = *data;
                    self.after_reload();
                }
                ApiEvent::ReloadFailed(e) => {
                    self.notices.push_back(Overlay::Notify {
                        msg: format!("Saved, but refresh failed: {e}"),
                        resume: None,
                    });
                }
            }
        }
        changed
    }

    /// Show the next waiting notification if no overlay is open. Return
    /// true if it showed one.
    fn show_next_notice(&mut self) -> bool {
        if self.overlay.is_some() {
            return false;
        }
        self.overlay = self.notices.pop_front();
        self.overlay.is_some()
    }

    /// Wait for the background operations before the program exits. A
    /// second Ctrl-C stops the wait. Return an error that lists each
    /// operation that failed or did not complete.
    fn shutdown(mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        self.api.close();
        let mut failures: Vec<String> = Vec::new();
        let mut abandoned = Vec::new();
        while self.api.pending() > 0 {
            let n = self.api.pending();
            let msg = format!(
                "{} Waiting for {n} pending GitHub change{}... (Ctrl-C to quit now)",
                SPINNER[self.spinner % SPINNER.len()],
                if n == 1 { "" } else { "s" }
            );
            draw_splash(terminal, &msg)?;
            self.spinner = self.spinner.wrapping_add(1);
            if event::poll(POLL_INTERVAL)?
                && let Event::Key(key) = event::read()?
                && key.code == KeyCode::Char('c')
                && key.modifiers.contains(KeyModifiers::CONTROL)
            {
                abandoned = self.api.outstanding_texts();
                break;
            }
            while let Some(event) = self.api.poll() {
                if let ApiEvent::Failed { message, draft } = event {
                    failures.push(message);
                    if let Some(d) = draft
                        && !d.body.trim().is_empty()
                    {
                        failures.push(format!("Your text was:\n{}", d.body));
                    }
                }
            }
        }
        if self.api.worker_finished() {
            self.api.join();
        } else {
            // The worker still waits for a network response. A shutdown of
            // the runtime under it could make it panic, and the process
            // exits now anyway. Thus leave the runtime alive.
            std::mem::forget(self.rt);
        }
        for text in abandoned {
            failures.push(format!("Not sent: {}", text.trim_end_matches("...")));
        }
        if !failures.is_empty() {
            bail!("{}", failures.join("\n"));
        }
        Ok(())
    }

    /// Tell the user that an item is not posted yet.
    fn notify_still_posting(&mut self) {
        self.notify(STILL_POSTING);
    }

    fn after_reload(&mut self) {
        details::reconcile(self);
        files::reconcile(self);
    }

    pub fn notify<M: Into<String>>(&mut self, msg: M) {
        self.overlay = Some(Overlay::Notify {
            msg: msg.into(),
            resume: None,
        });
    }

    /// Give the badges for a comment author: the author marker and the
    /// role.
    pub fn author_badges(&self, c: &Comment) -> Vec<String> {
        let mut badges = Vec::new();
        if c.author == self.data.author {
            badges.push("Author".to_owned());
        }
        if let Some(role) = c.role.label() {
            badges.push(role.to_owned());
        }
        badges
    }

    // -------------------------------------------------------------------
    // The render functions
    // -------------------------------------------------------------------

    fn render(&mut self, f: &mut Frame) {
        let [title_bar, body, bottom_bar] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(f.area());

        self.render_title_bar(f, title_bar);
        match self.view {
            View::Details => details::render(self, f, body),
            View::Files => files::render(self, f, body),
        }
        self.render_bottom_bar(f, bottom_bar);
        self.render_overlay(f, body);
    }

    fn render_title_bar(&self, f: &mut Frame, area: Rect) {
        let state = format!("[{}]", self.data.state);
        let line = Line::from(vec![
            Span::styled(
                " prcli ",
                Style::new().bold().fg(Color::Black).bg(Color::Cyan),
            ),
            Span::raw(" "),
            Span::styled(
                format!("#{} {}", self.data.number, self.data.title),
                Style::new().bold(),
            ),
            Span::raw(" — "),
            Span::styled(self.backend.repo_slug(), Style::new().fg(Color::Cyan)),
            Span::raw(" "),
            Span::styled(state, Style::new().fg(Color::Magenta)),
        ]);
        f.render_widget(Paragraph::new(line).bg(Color::Rgb(30, 30, 40)), area);
    }

    fn render_bottom_bar(&self, f: &mut Frame, area: Rect) {
        // The status of the background operations goes on the right. The
        // key hints stay visible, because the operations do not block.
        let area = self.render_api_status(f, area);
        let keys = self.current_keys();
        let mut spans = Vec::new();
        for (key, desc) in keys {
            spans.push(Span::styled(
                format!(" {key} "),
                Style::new().bold().fg(Color::Black).bg(Color::Gray),
            ));
            spans.push(Span::raw(format!(" {desc}  ")));
        }
        f.render_widget(
            Paragraph::new(Line::from(spans)).bg(Color::Rgb(30, 30, 40)),
            area,
        );
    }

    /// Draw the status of the background operations on the right of the
    /// bottom bar. The key hints stay visible, because the operations do
    /// not block. Return the area that remains for the key hints.
    fn render_api_status(&self, f: &mut Frame, area: Rect) -> Rect {
        let Some(status) = self.api.status() else {
            return area;
        };
        let n = self.api.pending();
        let more = if n > 1 {
            format!(" (+{} more)", n - 1)
        } else {
            String::new()
        };
        let text = format!(" {} {status}{more} ", SPINNER[self.spinner % SPINNER.len()]);
        let width = clamp_u16(text.chars().count()).min(area.width);
        let [keys_area, status_area] =
            Layout::horizontal([Constraint::Min(0), Constraint::Length(width)]).areas(area);
        f.render_widget(
            Paragraph::new(Line::from(text)).bg(Color::Rgb(60, 60, 30)),
            status_area,
        );
        keys_area
    }

    /// Give the key hints for the current interface state.
    fn current_keys(&self) -> Vec<(String, String)> {
        let newline_key = if self.shift_enter {
            "S-Enter"
        } else {
            "M-Enter"
        };
        match &self.overlay {
            Some(Overlay::Compose(cs)) => {
                let mut keys: Vec<(String, String)> = Vec::new();
                let submit = match cs.intent {
                    ComposeIntent::ReviewSubmit { .. } => "submit review",
                    ComposeIntent::EditTitle => "save title",
                    ComposeIntent::Edit { .. } => "save",
                    _ => "post",
                };
                keys.push(("Enter".into(), submit.into()));
                if !cs.intent.single_line() {
                    keys.push((newline_key.into(), "newline".into()));
                }
                keys.push(("Esc".into(), "discard".into()));
                keys.push(("^C".into(), "quit".into()));
                keys
            }
            Some(Overlay::ConfirmDiscard { .. }) => vec![
                ("y/Enter".into(), "discard".into()),
                ("n/Esc".into(), "keep writing".into()),
            ],
            Some(Overlay::ConfirmDelete { .. }) => vec![
                ("y/Enter".into(), "delete".into()),
                ("n/Esc".into(), "cancel".into()),
            ],
            Some(Overlay::ReplyChoice { .. }) => vec![
                ("Enter/i".into(), "post now".into()),
                (
                    "p".into(),
                    if self.data.has_pending_review {
                        "add to pending review"
                    } else {
                        "start pending review"
                    }
                    .into(),
                ),
                ("Esc".into(), "back".into()),
            ],
            Some(Overlay::Notify { .. }) => vec![("any key".into(), "dismiss".into())],
            None => {
                let mut keys: Vec<(String, String)> = match self.view {
                    View::Details => details::key_hints(self),
                    View::Files => files::key_hints(self),
                };
                keys.push((
                    "f".into(),
                    if self.view == View::Details {
                        "files"
                    } else {
                        "conversation"
                    }
                    .into(),
                ));
                keys.push(("t".into(), "title".into()));
                keys.push(("a".into(), "approve".into()));
                keys.push(("o".into(), "req changes".into()));
                keys.push(("c".into(), "comment".into()));
                keys.push(("^C".into(), "quit".into()));
                keys
            }
        }
    }

    fn render_overlay(&self, f: &mut Frame, body: Rect) {
        match &self.overlay {
            None => {}
            Some(Overlay::Compose(cs)) => render_compose(f, body, cs),
            Some(Overlay::ConfirmDiscard { .. }) => {
                render_dialog(
                    f,
                    body,
                    "Discard comment?",
                    &[
                        "Discard what you have written so far?",
                        "",
                        "y/Enter: discard    n/Esc: keep writing",
                    ],
                    Color::Red,
                );
            }
            Some(Overlay::ConfirmDelete { .. }) => {
                render_dialog(
                    f,
                    body,
                    "Delete comment?",
                    &[
                        "Permanently delete this comment?",
                        "",
                        "y/Enter: delete    n/Esc: cancel",
                    ],
                    Color::Red,
                );
            }
            Some(Overlay::ReplyChoice { .. }) => {
                let pending_line = if self.data.has_pending_review {
                    "p: add it to your pending review"
                } else {
                    "p: start a new pending review with it"
                };
                render_dialog(
                    f,
                    body,
                    "Post reply",
                    &[
                        "Enter: post the reply immediately",
                        pending_line,
                        "",
                        "Esc: back to editing",
                    ],
                    Color::Cyan,
                );
            }
            Some(Overlay::Notify { msg, .. }) => {
                let wrapped = wrap_text(msg, (body.width.saturating_sub(8)) as usize);
                let mut lines: Vec<&str> =
                    wrapped.iter().map(std::string::String::as_str).collect();
                lines.push("");
                lines.push("press any key");
                render_dialog(f, body, "Notice", &lines, Color::Yellow);
            }
        }
    }
}

fn render_compose(f: &mut Frame, body: Rect, cs: &ComposeState) {
    let width = body.width.saturating_sub(4).max(10);
    let inner_width = (width - 2) as usize;
    let (rows, cursor) = cs.composer.wrapped(inner_width);
    let want = clamp_u16(rows.len())
        .saturating_add(2)
        .clamp(3, body.height.max(3));
    let area = Rect::new(
        body.x + 2,
        body.y + body.height.saturating_sub(want),
        width,
        want,
    );
    f.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(SELECTED))
        .title(format!(" {} ", cs.title));
    let inner = block.inner(area);
    f.render_widget(block, area);
    // Keep the cursor row visible.
    let visible = (inner.height as usize).max(1);
    let scroll = cursor.0.saturating_sub(visible - 1);
    let text: Vec<Line> = rows
        .iter()
        .skip(scroll)
        .take(visible)
        .map(|r| Line::from(r.as_str()))
        .collect();
    f.render_widget(Paragraph::new(text), inner);
    let cur_y = inner.y + clamp_u16(cursor.0 - scroll);
    let cur_x = inner.x + clamp_u16(cursor.1).min(inner.width.saturating_sub(1));
    if cur_y < inner.y + inner.height {
        f.set_cursor_position((cur_x, cur_y));
    }
}

fn render_dialog(f: &mut Frame, body: Rect, title: &str, lines: &[&str], color: Color) {
    let width = clamp_u16(lines.iter().map(|l| display_width(l)).max().unwrap_or(0))
        .saturating_add(6)
        .clamp(30, body.width.saturating_sub(4).max(30));
    let height = clamp_u16(lines.len())
        .saturating_add(2)
        .min(body.height.saturating_sub(2).max(3));
    let area = Rect::new(
        body.x + (body.width.saturating_sub(width)) / 2,
        body.y + (body.height.saturating_sub(height)) / 2,
        width,
        height,
    );
    f.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(color))
        .title(format!(" {title} "));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let text: Vec<Line> = lines.iter().map(|l| Line::from(*l).centered()).collect();
    f.render_widget(Paragraph::new(text), inner);
}

// ---------------------------------------------------------------------------
// The text helpers
// ---------------------------------------------------------------------------

/// Wrap the text at word limits. Cut a word that is too long for one
/// row. The result has one row or more.
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(4);
    let mut out = Vec::new();
    for raw_line in text.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        if display_width(line) <= width {
            out.push(line.to_owned());
            continue;
        }
        let mut current = String::new();
        let mut current_w = 0;
        for word in line.split(' ') {
            let ww = display_width(word);
            if current_w != 0 && current_w + 1 + ww > width {
                out.push(std::mem::take(&mut current));
                current_w = 0;
            }
            if current_w != 0 {
                current.push(' ');
                current_w += 1;
            }
            if ww > width {
                // Cut a word that is too long for one row.
                for ch in word.chars() {
                    let cw = UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
                    if current_w + cw > width {
                        out.push(std::mem::take(&mut current));
                        current_w = 0;
                    }
                    current.push(ch);
                    current_w += cw;
                }
            } else {
                current.push_str(word);
                current_w += ww;
            }
        }
        out.push(current);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

pub fn display_width(s: &str) -> usize {
    s.chars()
        .map(|c| UnicodeWidthChar::width(c).unwrap_or(0))
        .sum()
}

/// Cut `s` to a maximum of `width` display columns. Add `…` after a
/// cut.
pub fn truncate_width(s: &str, width: usize) -> String {
    if display_width(s) <= width {
        return s.to_owned();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = UnicodeWidthChar::width(c).unwrap_or(0);
        if w + cw > width.saturating_sub(1) {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

/// Replace each tab with spaces. Then the column counts stay correct.
pub fn expand_tabs(s: &str) -> String {
    if s.contains('\t') {
        s.replace('\t', "    ")
    } else {
        s.to_owned()
    }
}

/// Build the display lines of one comment. The first line shows the
/// author, the roles, and the date. The body follows after a colored quote
/// bar.
pub fn comment_lines(
    c: &Comment,
    badges: &[String],
    width: usize,
    bar: Color,
    header_extra: Option<&str>,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut spans = vec![
        Span::styled("┌ ".to_owned(), Style::new().fg(bar)),
        Span::styled(c.author.clone(), Style::new().bold()),
    ];
    for b in badges {
        spans.push(Span::styled(
            format!(" [{b}]"),
            Style::new().fg(Color::Magenta),
        ));
    }
    spans.push(Span::styled(
        format!("  {}", c.created_at.format("%Y-%m-%d %H:%M")),
        Style::new().fg(Color::DarkGray),
    ));
    if c.pending {
        spans.push(Span::styled(
            "  PENDING".to_owned(),
            Style::new().fg(PENDING).bold(),
        ));
    }
    if let Some(state) = c.in_flight {
        spans.push(Span::styled(
            format!("  {state}"),
            Style::new().fg(Color::Yellow).italic(),
        ));
    }
    if let Some(extra) = header_extra {
        spans.push(Span::styled(
            format!("  {extra}"),
            Style::new().fg(Color::DarkGray),
        ));
    }
    lines.push(Line::from(spans));
    let body = if c.body.trim().is_empty() {
        "(no text)".to_owned()
    } else {
        c.body.clone()
    };
    for row in wrap_text(&body, width.saturating_sub(2)) {
        lines.push(Line::from(vec![
            Span::styled("│ ".to_owned(), Style::new().fg(bar)),
            Span::raw(row),
        ]));
    }
    lines.push(Line::from(Span::styled(
        "└".to_owned(),
        Style::new().fg(bar),
    )));
    lines
}

/// The selection state of a comment.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Emphasis {
    Selected,
    Ghost,
    Normal,
}

/// Make the selection state from the two selection flags.
pub const fn emphasis(selected: bool, ghost: bool) -> Emphasis {
    if selected {
        Emphasis::Selected
    } else if ghost {
        Emphasis::Ghost
    } else {
        Emphasis::Normal
    }
}

/// Give the border color of a comment for its state.
pub const fn bar_color(emph: Emphasis, pending: bool, resolved: bool) -> Color {
    match emph {
        Emphasis::Selected => SELECTED,
        Emphasis::Ghost => GHOST,
        Emphasis::Normal => {
            if pending {
                PENDING
            } else if resolved {
                RESOLVED
            } else {
                Color::Rgb(90, 90, 110)
            }
        }
    }
}

/// Change a `usize` value into a `u16` value. A too-large value becomes the
/// `u16` maximum.
fn clamp_u16(v: usize) -> u16 {
    u16::try_from(v).unwrap_or(u16::MAX)
}

/// Clamp `scroll` to make the block visible. The block starts at
/// `block_y` and is `block_h` lines high. The viewport is `viewport` lines
/// high.
pub fn ensure_visible(scroll: &mut usize, block_y: usize, block_h: usize, viewport: usize) {
    if viewport == 0 {
        return;
    }
    if block_y < *scroll {
        *scroll = block_y;
    } else {
        let bottom = block_y + block_h.min(viewport);
        if bottom > *scroll + viewport {
            *scroll = bottom - viewport;
        }
    }
}

/// Build the one-line summary of a collapsed thread.
pub fn collapsed_thread_line(
    t: &ReviewThread,
    selected: bool,
    ghost: bool,
    width: usize,
) -> Line<'static> {
    let color = bar_color(
        emphasis(selected, ghost),
        t.comments.first().is_some_and(|c| c.pending),
        t.resolved,
    );
    let mut text = format!(
        "▸ {}{} — {} comment{}",
        t.path,
        t.line.map(|l| format!(":{l}")).unwrap_or_default(),
        t.comments.len(),
        if t.comments.len() == 1 { "" } else { "s" },
    );
    if t.resolved {
        text.push_str("  [resolved]");
    }
    if t.outdated {
        text.push_str("  [outdated]");
    }
    Line::from(Span::styled(
        truncate_width(&text, width),
        Style::new().fg(color),
    ))
}
