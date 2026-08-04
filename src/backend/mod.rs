//! Backend abstraction: every operation the UI can perform, expressed over
//! provider-neutral domain types so a non-GitHub forge can be plugged in.

pub mod github;

use anyhow::Result;
use chrono::{DateTime, Utc};

/// Relationship of a comment author to the repository/PR.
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
    pub fn label(self) -> Option<&'static str> {
        match self {
            Role::Owner => Some("Owner"),
            Role::Member => Some("Member"),
            Role::Collaborator => Some("Collaborator"),
            Role::Contributor => Some("Contributor"),
            Role::FirstTimeContributor => Some("First-time contributor"),
            Role::FirstTimer => Some("First-timer"),
            Role::Mannequin => Some("Mannequin"),
            Role::None => None,
        }
    }
}

/// What kind of object a comment is, which determines how it is edited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentKind {
    /// The PR description (edited via the pull request itself).
    PrBody,
    /// A plain comment on the PR conversation.
    Issue,
    /// The summary body of a submitted review.
    ReviewBody,
    /// An inline review comment (part of a thread).
    ReviewComment,
}

#[derive(Debug, Clone)]
pub struct Comment {
    /// Provider node id used for mutations.
    pub id: String,
    pub kind: CommentKind,
    pub author: String,
    pub role: Role,
    pub created_at: DateTime<Utc>,
    pub body: String,
    pub can_edit: bool,
    pub can_delete: bool,
    /// True for review comments belonging to the viewer's pending review.
    pub pending: bool,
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
    /// Anchor line in the file (on `side`); `None` for outdated threads that
    /// no longer map to the current diff.
    pub line: Option<u32>,
    pub side: DiffSide,
    /// Id of the review this thread belongs to.
    pub review_id: Option<String>,
    /// Numeric id of the root comment, used for immediate (non-pending) replies.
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
    pub fn verb(self) -> &'static str {
        match self {
            ReviewState::Pending => "has a pending review",
            ReviewState::Commented => "reviewed",
            ReviewState::Approved => "approved these changes",
            ReviewState::ChangesRequested => "requested changes",
            ReviewState::Dismissed => "reviewed (dismissed)",
        }
    }
}

/// One entry of the PR conversation timeline, in display order.
#[derive(Debug, Clone)]
pub enum TimelineEntry {
    Comment(Comment),
    Review {
        id: String,
        state: ReviewState,
        /// Review summary body, possibly empty; carries author/date/roles.
        comment: Comment,
        /// Ids into `PrData::threads` for threads opened by this review.
        thread_ids: Vec<String>,
    },
    /// Non-interactive event (commit pushed, label added, merged, ...).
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
    pub fn glyph(self) -> char {
        match self {
            FileStatus::Added => 'A',
            FileStatus::Removed => 'D',
            FileStatus::Modified | FileStatus::Changed => 'M',
            FileStatus::Renamed => 'R',
            FileStatus::Copied => 'C',
            FileStatus::Unchanged => ' ',
        }
    }
}

#[derive(Debug, Clone)]
pub struct FileChange {
    pub path: String,
    /// Previous path for renames/copies.
    pub old_path: Option<String>,
    pub status: FileStatus,
    pub additions: u64,
    pub deletions: u64,
    pub viewed: bool,
}

/// Which version of a changed file to fetch.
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
    pub fn requires_body(self) -> bool {
        matches!(self, ReviewEvent::Comment)
    }
}

#[derive(Debug, Clone)]
pub struct PrData {
    pub number: u64,
    pub title: String,
    /// e.g. "open", "draft", "merged", "closed".
    pub state: String,
    /// The PR author's login; used to attach an "Author" badge to comments.
    pub author: String,
    /// The PR description, treated as a comment for UI purposes.
    pub description: Comment,
    pub timeline: Vec<TimelineEntry>,
    pub threads: Vec<ReviewThread>,
    pub files: Vec<FileChange>,
    pub has_pending_review: bool,
    /// Identifier of the head revision; changes when the PR is updated, which
    /// invalidates locally cached file contents.
    pub head: String,
}

impl PrData {
    pub fn thread(&self, id: &str) -> Option<&ReviewThread> {
        self.threads.iter().find(|t| t.id == id)
    }
}

/// All operations the UI performs, abstracted away from any concrete forge.
/// The app is generic over this trait (static dispatch), so plain async fns
/// work without boxing.
#[allow(async_fn_in_trait)]
pub trait Backend {
    /// Human-readable "org/repo" for the title bar.
    fn repo_slug(&self) -> String;

    /// Fetch everything needed to render both views (except file contents).
    async fn load(&mut self) -> Result<PrData>;

    /// Fetch one side of a changed file, in full (never truncated).
    async fn file_content(&mut self, path: &str, side: FileSide) -> Result<FileContent>;

    /// Post a plain comment on the PR conversation.
    async fn post_pr_comment(&mut self, body: &str) -> Result<()>;

    /// Reply to an existing review thread. With `pending`, the reply joins
    /// the viewer's pending review (creating one if necessary); otherwise it
    /// is posted immediately.
    async fn reply_to_thread(
        &mut self,
        thread: &ReviewThread,
        body: &str,
        pending: bool,
    ) -> Result<()>;

    /// Start a new review thread as part of the viewer's pending review,
    /// creating the pending review if necessary.
    async fn start_pending_thread(
        &mut self,
        path: &str,
        line: u32,
        side: DiffSide,
        body: &str,
    ) -> Result<()>;

    /// Edit an existing comment (of any kind, including the PR description).
    async fn edit_comment(&mut self, kind: CommentKind, id: &str, body: &str) -> Result<()>;

    /// Delete a comment. Only plain conversation comments and review comments
    /// can be deleted.
    async fn delete_comment(&mut self, kind: CommentKind, id: &str) -> Result<()>;

    /// Resolve or unresolve a review thread.
    async fn set_thread_resolved(&mut self, thread_id: &str, resolved: bool) -> Result<()>;

    /// Submit the viewer's review (including any pending threads).
    async fn submit_review(&mut self, event: ReviewEvent, body: &str) -> Result<()>;

    /// Mark or unmark a file as viewed for the viewer.
    async fn set_file_viewed(&mut self, path: &str, viewed: bool) -> Result<()>;

    /// Change the PR title.
    async fn set_title(&mut self, title: &str) -> Result<()>;
}
