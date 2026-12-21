// Copyright (c) [2026] Dylan Perks
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0. If a copy of the MPL was not
// distributed with this file, You can obtain one at http://mozilla.org/MPL/2.0/.

//! The backend abstraction.
//!
//! This module declares each operation that the interface can do. The types
//! are not related to one provider. Thus a different forge, for example
//! GitLab, can supply an other implementation.

pub mod github;

use anyhow::Result;
use chrono::{DateTime, Utc};

/// The relation of a comment author to the repository or pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Owner,
    Member,
    Collaborator,
    Contributor,
    FirstTimeContributor,
    FirstTimer,
    Mannequin,
    None,
}

impl Role {
    pub const fn label(self) -> Option<&'static str> {
        match self {
            Self::Owner => Some("Owner"),
            Self::Member => Some("Member"),
            Self::Collaborator => Some("Collaborator"),
            Self::Contributor => Some("Contributor"),
            Self::FirstTimeContributor => Some("First-time contributor"),
            Self::FirstTimer => Some("First-timer"),
            Self::Mannequin => Some("Mannequin"),
            Self::None => None,
        }
    }
}

/// The type of a comment object. The type selects the correct edit and
/// delete operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentKind {
    /// The pull request description. An edit goes to the pull request.
    PrBody,
    /// A plain comment in the pull request conversation.
    Issue,
    /// The summary text of a review.
    ReviewBody,
    /// An inline review comment. It is part of a thread.
    ReviewComment,
}

#[derive(Debug, Clone)]
pub struct Comment {
    /// The provider node id. Mutations use this id.
    pub id: String,
    pub kind: CommentKind,
    pub author: String,
    pub role: Role,
    pub created_at: DateTime<Utc>,
    pub body: String,
    pub can_edit: bool,
    pub can_delete: bool,
    /// This is true for a review comment in the pending review of the
    /// viewer.
    pub pending: bool,
    /// The interface sets this text, for example "posting...", while an
    /// API call for the comment is not complete. A backend always sets
    /// `None`.
    pub in_flight: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffSide {
    Left,
    Right,
}

#[derive(Debug, Clone)]
pub struct ReviewThread {
    pub id: String,
    pub resolved: bool,
    pub outdated: bool,
    pub path: String,
    /// The anchor line in the file, on the given `side`. The value is
    /// `None` for an outdated thread that has no place in the current diff.
    pub line: Option<u32>,
    pub side: DiffSide,
    /// The id of the review that owns this thread.
    pub review_id: Option<String>,
    /// The numeric id of the root comment. An immediate reply uses this
    /// id.
    pub root_comment_db_id: Option<u64>,
    pub comments: Vec<Comment>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewState {
    Pending,
    Commented,
    Approved,
    ChangesRequested,
    Dismissed,
}

impl ReviewState {
    pub const fn verb(self) -> &'static str {
        match self {
            Self::Pending => "has a pending review",
            Self::Commented => "reviewed",
            Self::Approved => "approved these changes",
            Self::ChangesRequested => "requested changes",
            Self::Dismissed => "reviewed (dismissed)",
        }
    }
}

/// One entry of the conversation timeline, in display order.
#[derive(Debug, Clone)]
pub enum TimelineEntry {
    Comment(Comment),
    Review {
        id: String,
        state: ReviewState,
        /// The review summary. The text can be empty. The comment also
        /// holds the author, the date, and the roles.
        comment: Comment,
        /// The ids of the threads that this review opened. Find them in
        /// `PrData::threads`.
        thread_ids: Vec<String>,
    },
    /// An event without interaction. Examples: a commit, a label, a
    /// merge.
    Event {
        icon: &'static str,
        text: String,
        date: Option<DateTime<Utc>>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    Added,
    Removed,
    Modified,
    Renamed,
    Copied,
    Changed,
    Unchanged,
}

impl FileStatus {
    pub const fn glyph(self) -> char {
        match self {
            Self::Added => 'A',
            Self::Removed => 'D',
            Self::Modified | Self::Changed => 'M',
            Self::Renamed => 'R',
            Self::Copied => 'C',
            Self::Unchanged => ' ',
        }
    }
}

#[derive(Debug, Clone)]
pub struct FileChange {
    pub path: String,
    /// The path before a rename or a copy.
    pub old_path: Option<String>,
    pub status: FileStatus,
    pub additions: u64,
    pub deletions: u64,
    pub viewed: bool,
}

/// The version of a changed file to download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileSide {
    Base,
    Head,
}

#[derive(Debug, Clone)]
pub enum FileContent {
    Absent,
    Binary,
    Text(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewEvent {
    Approve,
    RequestChanges,
    Comment,
}

impl ReviewEvent {
    pub const fn requires_body(self) -> bool {
        matches!(self, Self::Comment)
    }
}

/// All data of one pull request, without the file contents.
#[derive(Debug, Clone)]
pub struct PrData {
    pub number: u64,
    pub title: String,
    /// The state text. Examples: "open", "draft", "merged", "closed".
    pub state: String,
    /// The login of the pull request author. The interface uses it for
    /// the "Author" badge.
    pub author: String,
    /// The login of the user of the token.
    pub viewer: String,
    /// The description. The interface shows it as a comment.
    pub description: Comment,
    pub timeline: Vec<TimelineEntry>,
    pub threads: Vec<ReviewThread>,
    pub files: Vec<FileChange>,
    pub has_pending_review: bool,
    /// The identifier of the head revision. It changes when the pull
    /// request gets new commits. A change makes the local file cache
    /// invalid.
    pub head: String,
}

impl PrData {
    pub fn thread(&self, id: &str) -> Option<&ReviewThread> {
        self.threads.iter().find(|t| t.id == id)
    }
}

/// Each operation that the interface can do, without relation to one
/// concrete forge. The application is generic across this trait. Thus the
/// trait can use plain async functions.
///
/// The interface shares one backend between two threads: the main thread
/// loads data, and a worker thread sends the mutations in order. Thus each
/// operation takes `&self`, and an implementation must be `Send + Sync`.
#[allow(async_fn_in_trait)]
pub trait Backend: Send + Sync + 'static {
    /// The "org/repo" text for the title bar.
    fn repo_slug(&self) -> String;

    /// Download all data for the two views. File contents are separate.
    async fn load(&self) -> Result<PrData>;

    /// Download one side of a changed file. The result is complete.
    async fn file_content(&self, path: &str, side: FileSide) -> Result<FileContent>;

    /// Post a plain comment in the pull request conversation.
    async fn post_pr_comment(&self, body: &str) -> Result<()>;

    /// Reply to a review thread. If `pending` is true, the reply goes
    /// into the pending review of the viewer. The operation creates the
    /// pending review if necessary. If `pending` is false, the operation
    /// posts the reply immediately.
    async fn reply_to_thread(&self, thread: &ReviewThread, body: &str, pending: bool)
    -> Result<()>;

    /// Start a new review thread in the pending review of the viewer.
    /// The operation creates the pending review if necessary.
    async fn start_pending_thread(
        &self,
        path: &str,
        line: u32,
        side: DiffSide,
        body: &str,
    ) -> Result<()>;

    /// Edit a comment of each kind. This includes the description.
    async fn edit_comment(&self, kind: CommentKind, id: &str, body: &str) -> Result<()>;

    /// Delete a comment. Only a conversation comment or a review comment
    /// can be deleted.
    async fn delete_comment(&self, kind: CommentKind, id: &str) -> Result<()>;

    /// Set or remove the resolved state of a review thread.
    async fn set_thread_resolved(&self, thread_id: &str, resolved: bool) -> Result<()>;

    /// Submit the review of the viewer. This includes the pending
    /// threads.
    async fn submit_review(&self, event: ReviewEvent, body: &str) -> Result<()>;

    /// Set or remove the viewed state of a file for the viewer.
    async fn set_file_viewed(&self, path: &str, viewed: bool) -> Result<()>;

    /// Change the pull request title.
    async fn set_title(&self, title: &str) -> Result<()>;
}
