// Copyright (c) [2026] Dylan Perks
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0. If a copy of the MPL was not
// distributed with this file, You can obtain one at http://mozilla.org/MPL/2.0/.

//! The GitHub implementation of the [`Backend`] trait.
//!
//! Most operations use the GraphQL API. The REST API cannot resolve a
//! thread, hold a pending review, or keep the viewed state. The REST API
//! is used for these tasks: the changed-file list, which has the rename
//! data; the raw file contents; the merge-base search; and the immediate
//! replies.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use octocrab::Octocrab;
use octocrab::models::CommentId;
use octocrab::models::repos::{DiffEntry, DiffEntryStatus};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    Backend, Comment, CommentKind, DiffSide, FileChange, FileContent, FileSide, FileStatus, PrData,
    ReviewEvent, ReviewState, ReviewThread, Role, TimelineEntry,
};

pub struct GitHubBackend {
    crab: Octocrab,
    owner: String,
    repo: String,
    number: u64,
    /// The `load` operation fills this state. A lock protects it: the
    /// interface sends the mutations from a worker thread, and it loads the
    /// file contents from the main thread at the same time. No code holds
    /// the lock across an `await`.
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    pr_id: String,
    head_sha: String,
    merge_base_sha: String,
    pending_review_id: Option<String>,
    /// Map each path to its old path, for a rename or a copy, and its
    /// status.
    file_meta: HashMap<String, (Option<String>, FileStatus)>,
    /// Changed-file skeleton (viewed state excluded) cached per head commit,
    /// so post-mutation refreshes skip the REST file list and merge-base
    /// lookup entirely.
    cached_files: Vec<FileChange>,
}

impl GitHubBackend {
    pub fn new(token: &str, owner: &str, repo: &str, number: u64) -> Result<Self> {
        let crab = Octocrab::builder()
            .personal_token(token.to_owned())
            .build()
            .context("failed to construct GitHub client")?;
        Ok(Self {
            crab,
            owner: owner.to_owned(),
            repo: repo.to_owned(),
            number,
            state: Mutex::new(State::default()),
        })
    }

    /// Lock the mutable state. A panic on an other thread cannot make the
    /// state invalid, so a poisoned lock is still usable.
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn pr_id(&self) -> String {
        self.state().pr_id.clone()
    }

    async fn gql(&self, query: &str, vars: Value) -> Result<Value> {
        self.crab
            .graphql(&json!({ "query": query, "variables": vars }))
            .await
            .map_err(api_err)
    }

    async fn ensure_pending_review(&self) -> Result<String> {
        let (existing, pr_id) = {
            let st = self.state();
            (st.pending_review_id.clone(), st.pr_id.clone())
        };
        if let Some(id) = existing {
            return Ok(id);
        }
        let data = self
            .gql(
                "mutation($pr:ID!) { addPullRequestReview(input:{pullRequestId:$pr}) { \
                   pullRequestReview { id } } }",
                json!({ "pr": pr_id }),
            )
            .await?;
        let id = data["addPullRequestReview"]["pullRequestReview"]["id"]
            .as_str()
            .context("no pending review id returned")?
            .to_owned();
        self.state().pending_review_id = Some(id.clone());
        Ok(id)
    }
}

fn api_err(e: octocrab::Error) -> anyhow::Error {
    match e {
        octocrab::Error::GitHub { source, .. } => anyhow!("GitHub: {}", source.message),
        octocrab::Error::Graphql { source, .. } => anyhow!(
            "GitHub: {}",
            source
                .0
                .iter()
                .map(|e| e.message.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        ),
        other => anyhow!("{other}"),
    }
}

// ---------------------------------------------------------------------------
// The GraphQL response types
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct PageInfo {
    #[serde(rename = "hasNextPage")]
    has_next_page: bool,
    #[serde(rename = "endCursor")]
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
struct Conn<T> {
    #[serde(rename = "pageInfo")]
    page_info: PageInfo,
    nodes: Vec<Option<T>>,
}

#[derive(Deserialize)]
struct Actor {
    login: String,
}

/// Give the login of an actor, or "ghost" for a removed account.
fn who(a: Option<&Actor>) -> &str {
    a.map_or("ghost", |a| a.login.as_str())
}

#[derive(Deserialize)]
struct NameObj {
    name: String,
}

/// A union member with a `login` or a `name`. Examples: a user, a bot, a
/// team.
#[derive(Deserialize)]
struct Named {
    login: Option<String>,
    name: Option<String>,
}

impl Named {
    fn display(&self) -> &str {
        self.login
            .as_deref()
            .or(self.name.as_deref())
            .unwrap_or("unknown")
    }
}

#[derive(Deserialize)]
struct IdObj {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrCore {
    id: String,
    number: u64,
    title: String,
    state: String,
    is_draft: bool,
    body: String,
    created_at: DateTime<Utc>,
    author: Option<Actor>,
    author_association: String,
    viewer_can_update: bool,
    head_ref_oid: String,
    base_ref_oid: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommentNode {
    id: String,
    full_database_id: Option<Value>,
    author: Option<Actor>,
    author_association: String,
    body: String,
    created_at: DateTime<Utc>,
    viewer_can_update: bool,
    #[serde(default)]
    viewer_can_delete: bool,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    pull_request_review: Option<IdObj>,
}

impl CommentNode {
    fn to_comment(&self, kind: CommentKind) -> Comment {
        Comment {
            id: self.id.clone(),
            kind,
            author: who(self.author.as_ref()).to_owned(),
            role: map_role(&self.author_association),
            created_at: self.created_at,
            body: self.body.clone(),
            can_edit: self.viewer_can_update,
            can_delete: self.viewer_can_delete
                && matches!(kind, CommentKind::Issue | CommentKind::ReviewComment),
            pending: self.state.as_deref() == Some("PENDING"),
            in_flight: None,
        }
    }

    fn db_id(&self) -> Option<u64> {
        match &self.full_database_id {
            Some(Value::Number(n)) => n.as_u64(),
            Some(Value::String(s)) => s.parse().ok(),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadNode {
    id: String,
    is_resolved: bool,
    is_outdated: bool,
    path: String,
    line: Option<u32>,
    diff_side: String,
    comments: Conn<CommentNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewNode {
    id: String,
    author: Option<Actor>,
    author_association: String,
    body: String,
    created_at: DateTime<Utc>,
    viewer_can_update: bool,
    state: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommitNode {
    abbreviated_oid: String,
    message_headline: String,
    committed_date: DateTime<Utc>,
    author: Option<CommitAuthor>,
}

#[derive(Deserialize)]
struct CommitAuthor {
    name: Option<String>,
    user: Option<Actor>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActorEvent {
    actor: Option<Actor>,
    created_at: DateTime<Utc>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LabelEvent {
    actor: Option<Actor>,
    label: NameObj,
    created_at: DateTime<Utc>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssignEvent {
    actor: Option<Actor>,
    assignee: Option<Named>,
    created_at: DateTime<Utc>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewReqEvent {
    actor: Option<Actor>,
    requested_reviewer: Option<Named>,
    created_at: DateTime<Utc>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RenameEvent {
    actor: Option<Actor>,
    previous_title: String,
    current_title: String,
    created_at: DateTime<Utc>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ForcePushEvent {
    actor: Option<Actor>,
    before_commit: Option<OidObj>,
    after_commit: Option<OidObj>,
    created_at: DateTime<Utc>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OidObj {
    abbreviated_oid: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BaseRefEvent {
    actor: Option<Actor>,
    previous_ref_name: String,
    current_ref_name: String,
    created_at: DateTime<Utc>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MilestoneEvent {
    actor: Option<Actor>,
    milestone_title: String,
    created_at: DateTime<Utc>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CrossRefEvent {
    actor: Option<Actor>,
    created_at: DateTime<Utc>,
    source: Option<CrossRefSource>,
}

#[derive(Deserialize)]
struct CrossRefSource {
    #[serde(rename = "__typename", default)]
    typename: String,
    number: Option<u64>,
    title: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum TimelineNode {
    IssueComment(CommentNode),
    PullRequestReview(ReviewNode),
    PullRequestCommit {
        commit: CommitNode,
    },
    LabeledEvent(LabelEvent),
    UnlabeledEvent(LabelEvent),
    AssignedEvent(AssignEvent),
    UnassignedEvent(AssignEvent),
    ReviewRequestedEvent(ReviewReqEvent),
    ReviewRequestRemovedEvent(ReviewReqEvent),
    ReviewDismissedEvent(ActorEvent),
    RenamedTitleEvent(RenameEvent),
    HeadRefForcePushedEvent(ForcePushEvent),
    BaseRefChangedEvent(BaseRefEvent),
    ClosedEvent(ActorEvent),
    ReopenedEvent(ActorEvent),
    MergedEvent(ActorEvent),
    ReadyForReviewEvent(ActorEvent),
    ConvertToDraftEvent(ActorEvent),
    MilestonedEvent(MilestoneEvent),
    DemilestonedEvent(MilestoneEvent),
    CrossReferencedEvent(CrossRefEvent),
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileNode {
    path: String,
    viewer_viewed_state: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingReviewNode {
    id: String,
    author: Option<Actor>,
}

fn map_role(s: &str) -> Role {
    match s {
        "OWNER" => Role::Owner,
        "MEMBER" => Role::Member,
        "COLLABORATOR" => Role::Collaborator,
        "CONTRIBUTOR" => Role::Contributor,
        "FIRST_TIME_CONTRIBUTOR" => Role::FirstTimeContributor,
        "FIRST_TIMER" => Role::FirstTimer,
        "MANNEQUIN" => Role::Mannequin,
        _ => Role::None,
    }
}

fn map_review_state(s: &str) -> ReviewState {
    match s {
        "PENDING" => ReviewState::Pending,
        "APPROVED" => ReviewState::Approved,
        "CHANGES_REQUESTED" => ReviewState::ChangesRequested,
        "DISMISSED" => ReviewState::Dismissed,
        _ => ReviewState::Commented,
    }
}

const fn map_status(s: &DiffEntryStatus) -> FileStatus {
    match s {
        DiffEntryStatus::Added => FileStatus::Added,
        DiffEntryStatus::Removed => FileStatus::Removed,
        DiffEntryStatus::Modified => FileStatus::Modified,
        DiffEntryStatus::Renamed => FileStatus::Renamed,
        DiffEntryStatus::Copied => FileStatus::Copied,
        DiffEntryStatus::Changed => FileStatus::Changed,
        _ => FileStatus::Unchanged,
    }
}

/// Percent-encode a repository path for a REST route. Keep the `/`
/// separators.
fn encode_path(path: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(b as char);
            }
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// The queries
// ---------------------------------------------------------------------------

const TIMELINE_TYPES: &str = "PULL_REQUEST_COMMIT, PULL_REQUEST_REVIEW, ISSUE_COMMENT, \
    LABELED_EVENT, UNLABELED_EVENT, ASSIGNED_EVENT, UNASSIGNED_EVENT, REVIEW_REQUESTED_EVENT, \
    REVIEW_REQUEST_REMOVED_EVENT, REVIEW_DISMISSED_EVENT, RENAMED_TITLE_EVENT, \
    HEAD_REF_FORCE_PUSHED_EVENT, BASE_REF_CHANGED_EVENT, CLOSED_EVENT, REOPENED_EVENT, \
    MERGED_EVENT, READY_FOR_REVIEW_EVENT, CONVERT_TO_DRAFT_EVENT, MILESTONED_EVENT, \
    DEMILESTONED_EVENT, CROSS_REFERENCED_EVENT";

const TIMELINE_NODES: &str = r"
  __typename
  ... on IssueComment { id fullDatabaseId author{login} authorAssociation body createdAt viewerCanUpdate viewerCanDelete }
  ... on PullRequestReview { id author{login} authorAssociation body createdAt viewerCanUpdate state }
  ... on PullRequestCommit { commit { abbreviatedOid messageHeadline committedDate author { name user { login } } } }
  ... on LabeledEvent { actor{login} label{name} createdAt }
  ... on UnlabeledEvent { actor{login} label{name} createdAt }
  ... on AssignedEvent { actor{login} assignee{ ... on User{login} ... on Bot{login} ... on Mannequin{login} ... on Organization{name} } createdAt }
  ... on UnassignedEvent { actor{login} assignee{ ... on User{login} ... on Bot{login} ... on Mannequin{login} ... on Organization{name} } createdAt }
  ... on ReviewRequestedEvent { actor{login} requestedReviewer{ ... on User{login} ... on Team{name} ... on Mannequin{login} } createdAt }
  ... on ReviewRequestRemovedEvent { actor{login} requestedReviewer{ ... on User{login} ... on Team{name} ... on Mannequin{login} } createdAt }
  ... on ReviewDismissedEvent { actor{login} createdAt }
  ... on RenamedTitleEvent { actor{login} previousTitle currentTitle createdAt }
  ... on HeadRefForcePushedEvent { actor{login} beforeCommit{abbreviatedOid} afterCommit{abbreviatedOid} createdAt }
  ... on BaseRefChangedEvent { actor{login} previousRefName currentRefName createdAt }
  ... on ClosedEvent { actor{login} createdAt }
  ... on ReopenedEvent { actor{login} createdAt }
  ... on MergedEvent { actor{login} createdAt }
  ... on ReadyForReviewEvent { actor{login} createdAt }
  ... on ConvertToDraftEvent { actor{login} createdAt }
  ... on MilestonedEvent { actor{login} milestoneTitle createdAt }
  ... on DemilestonedEvent { actor{login} milestoneTitle createdAt }
  ... on CrossReferencedEvent { actor{login} createdAt source{ __typename ... on Issue{number title} ... on PullRequest{number title} } }
";

const COMMENT_NODES: &str = "id fullDatabaseId author{login} authorAssociation body createdAt \
    viewerCanUpdate viewerCanDelete state pullRequestReview{id}";

fn thread_nodes() -> String {
    format!(
        "id isResolved isOutdated path line diffSide \
         comments(first:100){{ pageInfo{{hasNextPage endCursor}} nodes{{ {COMMENT_NODES} }} }}"
    )
}

fn main_query() -> String {
    format!(
        r"query($owner:String!, $name:String!, $number:Int!) {{
  viewer {{ login }}
  repository(owner:$owner, name:$name) {{
    pullRequest(number:$number) {{
      id number title state isDraft body createdAt
      author {{ login }} authorAssociation viewerCanUpdate
      headRefOid baseRefOid
      reviews(states:[PENDING], first:10) {{
        pageInfo {{ hasNextPage endCursor }}
        nodes {{ id author{{login}} }}
      }}
      timelineItems(first:100, itemTypes:[{TIMELINE_TYPES}]) {{
        pageInfo {{ hasNextPage endCursor }}
        nodes {{ {TIMELINE_NODES} }}
      }}
      reviewThreads(first:50) {{
        pageInfo {{ hasNextPage endCursor }}
        nodes {{ {} }}
      }}
      files(first:100) {{
        pageInfo {{ hasNextPage endCursor }}
        nodes {{ path viewerViewedState }}
      }}
    }}
  }}
}}",
        thread_nodes()
    )
}

impl GitHubBackend {
    /// Download the other pages of one connection (`timelineItems`,
    /// `reviewThreads`, or `files`). Push the raw nodes to `out`.
    async fn paginate_pr_conn(
        &self,
        conn_query: &str,
        conn_name: &str,
        mut page: PageInfo,
        out: &mut Vec<Value>,
    ) -> Result<()> {
        while page.has_next_page {
            let cursor = page.end_cursor.clone().context("missing endCursor")?;
            let data = self
                .gql(
                    conn_query,
                    json!({
                        "owner": self.owner, "name": self.repo,
                        "number": self.number, "cursor": cursor,
                    }),
                )
                .await?;
            let mut conn = data["repository"]["pullRequest"][conn_name].clone();
            page = serde_json::from_value(conn["pageInfo"].take())?;
            if let Value::Array(nodes) = conn["nodes"].take() {
                out.extend(nodes);
            }
        }
        Ok(())
    }

    /// Collect the full timeline from the first connection page.
    async fn collect_timeline(&self, mut conn: Value) -> Result<Vec<TimelineEntry>> {
        let (page, mut nodes) = take_conn(&mut conn)?;
        let query = format!(
            "query($owner:String!, $name:String!, $number:Int!, $cursor:String!) {{ \
               repository(owner:$owner, name:$name) {{ pullRequest(number:$number) {{ \
                 timelineItems(first:100, after:$cursor, itemTypes:[{TIMELINE_TYPES}]) {{ \
                   pageInfo{{hasNextPage endCursor}} nodes{{ {TIMELINE_NODES} }} }} }} }} }}"
        );
        self.paginate_pr_conn(&query, "timelineItems", page, &mut nodes)
            .await?;
        let mut timeline = Vec::new();
        for raw in nodes {
            if raw.is_null() {
                continue;
            }
            let node: TimelineNode = serde_json::from_value(raw)?;
            if let Some(entry) = timeline_entry(node) {
                timeline.push(entry);
            }
        }
        Ok(timeline)
    }

    /// Collect all review threads from the first connection page.
    async fn collect_threads(&self, mut conn: Value) -> Result<Vec<ReviewThread>> {
        let (page, mut nodes) = take_conn(&mut conn)?;
        let query = format!(
            "query($owner:String!, $name:String!, $number:Int!, $cursor:String!) {{ \
               repository(owner:$owner, name:$name) {{ pullRequest(number:$number) {{ \
                 reviewThreads(first:50, after:$cursor) {{ \
                   pageInfo{{hasNextPage endCursor}} nodes{{ {} }} }} }} }} }}",
            thread_nodes()
        );
        self.paginate_pr_conn(&query, "reviewThreads", page, &mut nodes)
            .await?;
        let mut threads = Vec::new();
        for raw in nodes {
            if raw.is_null() {
                continue;
            }
            let node: ThreadNode = serde_json::from_value(raw)?;
            let ThreadNode {
                id,
                is_resolved,
                is_outdated,
                path,
                line,
                diff_side,
                comments,
            } = node;
            let mut comment_opts = comments.nodes;
            self.paginate_thread_comments(&id, comments.page_info, &mut comment_opts)
                .await?;
            let comment_nodes: Vec<CommentNode> = comment_opts.into_iter().flatten().collect();
            let review_id = comment_nodes
                .first()
                .and_then(|c| c.pull_request_review.as_ref())
                .map(|r| r.id.clone());
            let root_comment_db_id = comment_nodes.first().and_then(CommentNode::db_id);
            threads.push(ReviewThread {
                id,
                resolved: is_resolved,
                outdated: is_outdated,
                path,
                line,
                side: if diff_side == "LEFT" {
                    DiffSide::Left
                } else {
                    DiffSide::Right
                },
                review_id,
                root_comment_db_id,
                comments: comment_nodes
                    .iter()
                    .map(|c| c.to_comment(CommentKind::ReviewComment))
                    .collect(),
            });
        }
        Ok(threads)
    }

    /// Collect the per-viewer viewed state of each changed file.
    async fn collect_viewed(&self, mut conn: Value) -> Result<HashMap<String, bool>> {
        let mut viewed = HashMap::new();
        if conn.is_null() {
            return Ok(viewed);
        }
        let (page, mut nodes) = take_conn(&mut conn)?;
        let query = "query($owner:String!, $name:String!, $number:Int!, $cursor:String!) { \
               repository(owner:$owner, name:$name) { pullRequest(number:$number) { \
                 files(first:100, after:$cursor) { \
                   pageInfo{hasNextPage endCursor} nodes{ path viewerViewedState } } } } }";
        self.paginate_pr_conn(query, "files", page, &mut nodes)
            .await?;
        for n in nodes {
            if let Ok(f) = serde_json::from_value::<FileNode>(n) {
                viewed.insert(f.path, f.viewer_viewed_state == "VIEWED");
            }
        }
        Ok(viewed)
    }

    /// Attach the thread ids to their reviews. Also add a timeline entry for
    /// the pending review of the viewer if the timeline does not show it.
    fn attach_threads(
        &self,
        timeline: &mut Vec<TimelineEntry>,
        threads: &[ReviewThread],
        viewer: &str,
    ) {
        let ids_of = |rid: &str| -> Vec<String> {
            threads
                .iter()
                .filter(|t| t.review_id.as_deref() == Some(rid))
                .map(|t| t.id.clone())
                .collect()
        };
        for entry in timeline.iter_mut() {
            if let TimelineEntry::Review { id, thread_ids, .. } = entry {
                *thread_ids = ids_of(id);
            }
        }
        let pending_id = self.state().pending_review_id.clone();
        if let Some(pid) = pending_id {
            let present = timeline
                .iter()
                .any(|e| matches!(e, TimelineEntry::Review { id, .. } if *id == pid));
            if !present {
                let thread_ids = ids_of(&pid);
                timeline.push(TimelineEntry::Review {
                    id: pid.clone(),
                    state: ReviewState::Pending,
                    comment: Comment {
                        id: pid,
                        kind: CommentKind::ReviewBody,
                        author: viewer.to_owned(),
                        role: Role::None,
                        created_at: Utc::now(),
                        body: String::new(),
                        can_edit: true,
                        can_delete: false,
                        pending: true,
                        in_flight: None,
                    },
                    thread_ids,
                });
            }
        }
    }

    /// Update the file list and the merge base. Do the REST calls only when
    /// the head commit changed. Thus a refresh after a comment is fast.
    async fn refresh_files(&self, core: &PrCore) -> Result<()> {
        {
            let st = self.state();
            if st.head_sha == core.head_ref_oid && !st.cached_files.is_empty() {
                return Ok(());
            }
        }
        // The REST file list supplies the rename metadata.
        let first_page: octocrab::Page<DiffEntry> = self
            .crab
            .get(
                format!(
                    "/repos/{}/{}/pulls/{}/files",
                    self.owner, self.repo, self.number
                ),
                Some(&[("per_page", "100")]),
            )
            .await
            .map_err(api_err)?;
        let rest_files: Vec<DiffEntry> = self.crab.all_pages(first_page).await.map_err(api_err)?;
        let file_meta = rest_files
            .iter()
            .map(|d| {
                (
                    d.filename.clone(),
                    (d.previous_filename.clone(), map_status(&d.status)),
                )
            })
            .collect();
        let cached_files = rest_files
            .iter()
            .map(|d| FileChange {
                path: d.filename.clone(),
                old_path: d.previous_filename.clone(),
                status: map_status(&d.status),
                additions: d.additions,
                deletions: d.deletions,
                viewed: false,
            })
            .collect();

        // The GitHub diff goes from the merge base to the head. Find the
        // merge base. Then the local diff agrees with github.com.
        let cmp = self
            .crab
            .commits(&self.owner, &self.repo)
            .compare(core.base_ref_oid.clone(), core.head_ref_oid.clone())
            .per_page(1u8)
            .send()
            .await
            .map_err(api_err)?;
        // Store the new state in one step. Then a concurrent file load
        // never sees a merge base of an other head.
        let mut st = self.state();
        st.head_sha.clone_from(&core.head_ref_oid);
        st.file_meta = file_meta;
        st.cached_files = cached_files;
        st.merge_base_sha = cmp.merge_base_commit.sha;
        drop(st);
        Ok(())
    }

    /// Fetch all comments of one thread beyond the first page.
    async fn paginate_thread_comments(
        &self,
        thread_id: &str,
        mut page: PageInfo,
        out: &mut Vec<Option<CommentNode>>,
    ) -> Result<()> {
        let query = format!(
            "query($id:ID!, $cursor:String!) {{ node(id:$id) {{ \
               ... on PullRequestReviewThread {{ comments(first:100, after:$cursor) {{ \
                 pageInfo{{hasNextPage endCursor}} nodes{{ {COMMENT_NODES} }} }} }} }} }}"
        );
        while page.has_next_page {
            let cursor = page.end_cursor.clone().context("missing endCursor")?;
            let data = self
                .gql(&query, json!({ "id": thread_id, "cursor": cursor }))
                .await?;
            let conn: Conn<CommentNode> = serde_json::from_value(data["node"]["comments"].clone())?;
            page = conn.page_info;
            out.extend(conn.nodes);
        }
        Ok(())
    }
}

/// Give the name of a possibly unknown account or team.
fn named(o: Option<&Named>) -> &str {
    o.map_or("unknown", Named::display)
}

/// Change a comment node or a review node into a timeline entry. Send the
/// event nodes to `event_entry`.
/// Split a GraphQL connection value into its page data and its nodes.
fn take_conn(conn: &mut Value) -> Result<(PageInfo, Vec<Value>)> {
    let page: PageInfo = serde_json::from_value(conn["pageInfo"].take())?;
    let nodes = match conn["nodes"].take() {
        Value::Array(a) => a,
        _ => Vec::new(),
    };
    Ok((page, nodes))
}

fn timeline_entry(node: TimelineNode) -> Option<TimelineEntry> {
    match node {
        TimelineNode::IssueComment(c) => {
            Some(TimelineEntry::Comment(c.to_comment(CommentKind::Issue)))
        }
        TimelineNode::PullRequestReview(r) => Some(TimelineEntry::Review {
            id: r.id.clone(),
            state: map_review_state(&r.state),
            comment: Comment {
                id: r.id,
                kind: CommentKind::ReviewBody,
                author: who(r.author.as_ref()).to_owned(),
                role: map_role(&r.author_association),
                created_at: r.created_at,
                body: r.body,
                can_edit: r.viewer_can_update,
                can_delete: false,
                pending: r.state == "PENDING",
                in_flight: None,
            },
            thread_ids: Vec::new(),
        }),
        TimelineNode::Other => None,
        node => event_entry(node),
    }
}

/// Change an event node into a text timeline entry.
#[allow(clippy::too_many_lines)] // One short match arm for each event type.
fn event_entry(node: TimelineNode) -> Option<TimelineEntry> {
    let (text, date) = match node {
        TimelineNode::PullRequestCommit { commit } => {
            let author = commit
                .author
                .as_ref()
                .and_then(|a| {
                    a.user
                        .as_ref()
                        .map(|u| u.login.clone())
                        .or_else(|| a.name.clone())
                })
                .unwrap_or_else(|| "unknown".into());
            (
                format!(
                    "{author} committed {}: {}",
                    commit.abbreviated_oid, commit.message_headline
                ),
                commit.committed_date,
            )
        }
        TimelineNode::LabeledEvent(e) => (
            format!(
                "{} added the '{}' label",
                who(e.actor.as_ref()),
                e.label.name
            ),
            e.created_at,
        ),
        TimelineNode::UnlabeledEvent(e) => (
            format!(
                "{} removed the '{}' label",
                who(e.actor.as_ref()),
                e.label.name
            ),
            e.created_at,
        ),
        TimelineNode::AssignedEvent(e) => (
            format!(
                "{} assigned {}",
                who(e.actor.as_ref()),
                named(e.assignee.as_ref())
            ),
            e.created_at,
        ),
        TimelineNode::UnassignedEvent(e) => (
            format!(
                "{} unassigned {}",
                who(e.actor.as_ref()),
                named(e.assignee.as_ref())
            ),
            e.created_at,
        ),
        TimelineNode::ReviewRequestedEvent(e) => (
            format!(
                "{} requested a review from {}",
                who(e.actor.as_ref()),
                named(e.requested_reviewer.as_ref())
            ),
            e.created_at,
        ),
        TimelineNode::ReviewRequestRemovedEvent(e) => (
            format!(
                "{} removed the review request for {}",
                who(e.actor.as_ref()),
                named(e.requested_reviewer.as_ref())
            ),
            e.created_at,
        ),
        TimelineNode::ReviewDismissedEvent(e) => (
            format!("{} dismissed a review", who(e.actor.as_ref())),
            e.created_at,
        ),
        TimelineNode::RenamedTitleEvent(e) => (
            format!(
                "{} changed the title: '{}' -> '{}'",
                who(e.actor.as_ref()),
                e.previous_title,
                e.current_title
            ),
            e.created_at,
        ),
        TimelineNode::HeadRefForcePushedEvent(e) => (
            format!(
                "{} force-pushed {} -> {}",
                who(e.actor.as_ref()),
                e.before_commit
                    .as_ref()
                    .map_or("?", |c| c.abbreviated_oid.as_str()),
                e.after_commit
                    .as_ref()
                    .map_or("?", |c| c.abbreviated_oid.as_str())
            ),
            e.created_at,
        ),
        TimelineNode::BaseRefChangedEvent(e) => (
            format!(
                "{} changed the base branch: {} -> {}",
                who(e.actor.as_ref()),
                e.previous_ref_name,
                e.current_ref_name
            ),
            e.created_at,
        ),
        TimelineNode::ClosedEvent(e) => (
            format!("{} closed this", who(e.actor.as_ref())),
            e.created_at,
        ),
        TimelineNode::ReopenedEvent(e) => (
            format!("{} reopened this", who(e.actor.as_ref())),
            e.created_at,
        ),
        TimelineNode::MergedEvent(e) => (
            format!("{} merged this", who(e.actor.as_ref())),
            e.created_at,
        ),
        TimelineNode::ReadyForReviewEvent(e) => (
            format!("{} marked this as ready for review", who(e.actor.as_ref())),
            e.created_at,
        ),
        TimelineNode::ConvertToDraftEvent(e) => (
            format!("{} converted this to draft", who(e.actor.as_ref())),
            e.created_at,
        ),
        TimelineNode::MilestonedEvent(e) => (
            format!(
                "{} added this to the '{}' milestone",
                who(e.actor.as_ref()),
                e.milestone_title
            ),
            e.created_at,
        ),
        TimelineNode::DemilestonedEvent(e) => (
            format!(
                "{} removed this from the '{}' milestone",
                who(e.actor.as_ref()),
                e.milestone_title
            ),
            e.created_at,
        ),
        TimelineNode::CrossReferencedEvent(e) => {
            let src = e.source.as_ref().map_or_else(
                || "another item".into(),
                |s| {
                    format!(
                        "{} #{}: {}",
                        if s.typename == "Issue" { "issue" } else { "PR" },
                        s.number.unwrap_or(0),
                        s.title.as_deref().unwrap_or("")
                    )
                },
            );
            (
                format!("{} mentioned this in {src}", who(e.actor.as_ref())),
                e.created_at,
            )
        }
        _ => return None,
    };
    Some(TimelineEntry::Event {
        icon: "·",
        text,
        date: Some(date),
    })
}

impl Backend for GitHubBackend {
    fn repo_slug(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }

    async fn load(&self) -> Result<PrData> {
        let vars = json!({ "owner": self.owner, "name": self.repo, "number": self.number });
        let mut data = self.gql(&main_query(), vars).await?;
        let viewer = data["viewer"]["login"]
            .as_str()
            .context("missing viewer login")?
            .to_owned();
        let mut pr = data["repository"]["pullRequest"].take();
        if pr.is_null() {
            bail!(
                "pull request #{} not found in {}/{}",
                self.number,
                self.owner,
                self.repo
            );
        }
        let core: PrCore = serde_json::from_value(pr.clone())?;
        // Find the pending review of the viewer, if one exists.
        let pending: Conn<PendingReviewNode> = serde_json::from_value(pr["reviews"].take())?;
        let pending_review_id = pending
            .nodes
            .into_iter()
            .flatten()
            .find(|r| who(r.author.as_ref()) == viewer)
            .map(|r| r.id);
        let has_pending_review = pending_review_id.is_some();
        {
            let mut st = self.state();
            st.pr_id.clone_from(&core.id);
            st.pending_review_id = pending_review_id;
        }

        let mut timeline = self.collect_timeline(pr["timelineItems"].take()).await?;
        let threads = self.collect_threads(pr["reviewThreads"].take()).await?;
        let viewed_map = self.collect_viewed(pr["files"].take()).await?;
        self.attach_threads(&mut timeline, &threads, &viewer);
        self.refresh_files(&core).await?;

        let files: Vec<FileChange> = self
            .state()
            .cached_files
            .iter()
            .map(|f| FileChange {
                viewed: *viewed_map.get(&f.path).unwrap_or(&false),
                ..f.clone()
            })
            .collect();

        let state = if core.state == "MERGED" {
            "merged"
        } else if core.state == "CLOSED" {
            "closed"
        } else if core.is_draft {
            "draft"
        } else {
            "open"
        };

        Ok(PrData {
            number: core.number,
            title: core.title.clone(),
            state: state.to_owned(),
            author: who(core.author.as_ref()).to_owned(),
            description: Comment {
                id: core.id,
                kind: CommentKind::PrBody,
                author: who(core.author.as_ref()).to_owned(),
                role: map_role(&core.author_association),
                created_at: core.created_at,
                body: core.body,
                can_edit: core.viewer_can_update,
                can_delete: false,
                pending: false,
                in_flight: None,
            },
            viewer,
            timeline,
            threads,
            files,
            has_pending_review,
            head: core.head_ref_oid,
        })
    }

    async fn file_content(&self, path: &str, side: FileSide) -> Result<FileContent> {
        let (old_path, status, merge_base_sha, head_sha) = {
            let st = self.state();
            let (old_path, status) = st
                .file_meta
                .get(path)
                .cloned()
                .unwrap_or((None, FileStatus::Modified));
            (
                old_path,
                status,
                st.merge_base_sha.clone(),
                st.head_sha.clone(),
            )
        };
        let (sha, fetch_path) = match side {
            FileSide::Base => {
                if status == FileStatus::Added {
                    return Ok(FileContent::Absent);
                }
                (merge_base_sha, old_path.unwrap_or_else(|| path.to_owned()))
            }
            FileSide::Head => {
                if status == FileStatus::Removed {
                    return Ok(FileContent::Absent);
                }
                (head_sha, path.to_owned())
            }
        };
        let resp = self
            .crab
            .repos(&self.owner, &self.repo)
            .raw_file(
                octocrab::params::repos::Commitish(sha),
                encode_path(&fetch_path),
            )
            .await
            .map_err(api_err)?;
        if resp.status() == 404 {
            return Ok(FileContent::Absent);
        }
        if !resp.status().is_success() {
            bail!("GitHub: HTTP {} fetching {fetch_path}", resp.status());
        }
        match self.crab.body_to_string(resp).await {
            Ok(s) if s.contains('\0') => Ok(FileContent::Binary),
            Ok(s) => Ok(FileContent::Text(s)),
            Err(octocrab::Error::InvalidUtf8 { .. }) => Ok(FileContent::Binary),
            Err(e) => Err(api_err(e)),
        }
    }

    async fn post_pr_comment(&self, body: &str) -> Result<()> {
        self.gql(
            "mutation($id:ID!, $body:String!) { \
               addComment(input:{subjectId:$id, body:$body}) { clientMutationId } }",
            json!({ "id": self.pr_id(), "body": body }),
        )
        .await?;
        Ok(())
    }

    async fn reply_to_thread(
        &self,
        thread: &ReviewThread,
        body: &str,
        pending: bool,
    ) -> Result<()> {
        if pending {
            let rid = self.ensure_pending_review().await?;
            self.gql(
                "mutation($rid:ID!, $tid:ID!, $body:String!) { \
                   addPullRequestReviewThreadReply(input:{ \
                     pullRequestReviewId:$rid, pullRequestReviewThreadId:$tid, body:$body}) { \
                   clientMutationId } }",
                json!({ "rid": rid, "tid": thread.id, "body": body }),
            )
            .await?;
        } else {
            let db_id = thread
                .root_comment_db_id
                .context("cannot reply to this thread")?;
            self.crab
                .pulls(&self.owner, &self.repo)
                .reply_to_comment(self.number, CommentId(db_id), body)
                .await
                .map_err(api_err)?;
        }
        Ok(())
    }

    async fn start_pending_thread(
        &self,
        path: &str,
        line: u32,
        side: DiffSide,
        body: &str,
    ) -> Result<()> {
        let rid = self.ensure_pending_review().await?;
        self.gql(
            "mutation($rid:ID!, $path:String!, $line:Int!, $side:DiffSide!, $body:String!) { \
               addPullRequestReviewThread(input:{ \
                 pullRequestReviewId:$rid, path:$path, line:$line, side:$side, body:$body}) { \
               clientMutationId } }",
            json!({
                "rid": rid, "path": path, "line": line,
                "side": if side == DiffSide::Left { "LEFT" } else { "RIGHT" },
                "body": body,
            }),
        )
        .await?;
        Ok(())
    }

    async fn edit_comment(&self, kind: CommentKind, id: &str, body: &str) -> Result<()> {
        let (query, vars) = match kind {
            CommentKind::PrBody => (
                "mutation($id:ID!, $body:String!) { \
                   updatePullRequest(input:{pullRequestId:$id, body:$body}) { clientMutationId } }",
                json!({ "id": id, "body": body }),
            ),
            CommentKind::Issue => (
                "mutation($id:ID!, $body:String!) { \
                   updateIssueComment(input:{id:$id, body:$body}) { clientMutationId } }",
                json!({ "id": id, "body": body }),
            ),
            CommentKind::ReviewBody => (
                "mutation($id:ID!, $body:String!) { \
                   updatePullRequestReview(input:{pullRequestReviewId:$id, body:$body}) { \
                   clientMutationId } }",
                json!({ "id": id, "body": body }),
            ),
            CommentKind::ReviewComment => (
                "mutation($id:ID!, $body:String!) { \
                   updatePullRequestReviewComment(input:{ \
                     pullRequestReviewCommentId:$id, body:$body}) { clientMutationId } }",
                json!({ "id": id, "body": body }),
            ),
        };
        self.gql(query, vars).await?;
        Ok(())
    }

    async fn delete_comment(&self, kind: CommentKind, id: &str) -> Result<()> {
        let query = match kind {
            CommentKind::Issue => {
                "mutation($id:ID!) { deleteIssueComment(input:{id:$id}) { clientMutationId } }"
            }
            CommentKind::ReviewComment => {
                "mutation($id:ID!) { \
                   deletePullRequestReviewComment(input:{id:$id}) { clientMutationId } }"
            }
            CommentKind::PrBody | CommentKind::ReviewBody => {
                bail!("this comment cannot be deleted")
            }
        };
        self.gql(query, json!({ "id": id })).await?;
        Ok(())
    }

    async fn set_thread_resolved(&self, thread_id: &str, resolved: bool) -> Result<()> {
        let query = if resolved {
            "mutation($id:ID!) { resolveReviewThread(input:{threadId:$id}) { clientMutationId } }"
        } else {
            "mutation($id:ID!) { unresolveReviewThread(input:{threadId:$id}) { clientMutationId } }"
        };
        self.gql(query, json!({ "id": thread_id })).await?;
        Ok(())
    }

    async fn submit_review(&self, event: ReviewEvent, body: &str) -> Result<()> {
        let ev = match event {
            ReviewEvent::Approve => "APPROVE",
            ReviewEvent::RequestChanges => "REQUEST_CHANGES",
            ReviewEvent::Comment => "COMMENT",
        };
        let body_val = if body.trim().is_empty() {
            Value::Null
        } else {
            Value::String(body.to_owned())
        };
        let pending_id = self.state().pending_review_id.clone();
        if let Some(rid) = pending_id {
            self.gql(
                "mutation($rid:ID!, $event:PullRequestReviewEvent!, $body:String) { \
                   submitPullRequestReview(input:{ \
                     pullRequestReviewId:$rid, event:$event, body:$body}) { clientMutationId } }",
                json!({ "rid": rid, "event": ev, "body": body_val }),
            )
            .await?;
        } else {
            self.gql(
                "mutation($pr:ID!, $event:PullRequestReviewEvent!, $body:String) { \
                   addPullRequestReview(input:{pullRequestId:$pr, event:$event, body:$body}) { \
                   clientMutationId } }",
                json!({ "pr": self.pr_id(), "event": ev, "body": body_val }),
            )
            .await?;
        }
        self.state().pending_review_id = None;
        Ok(())
    }

    async fn set_file_viewed(&self, path: &str, viewed: bool) -> Result<()> {
        let query = if viewed {
            "mutation($pr:ID!, $path:String!) { \
               markFileAsViewed(input:{pullRequestId:$pr, path:$path}) { clientMutationId } }"
        } else {
            "mutation($pr:ID!, $path:String!) { \
               unmarkFileAsViewed(input:{pullRequestId:$pr, path:$path}) { clientMutationId } }"
        };
        self.gql(query, json!({ "pr": self.pr_id(), "path": path }))
            .await?;
        Ok(())
    }

    async fn set_title(&self, title: &str) -> Result<()> {
        self.gql(
            "mutation($id:ID!, $title:String!) { \
               updatePullRequest(input:{pullRequestId:$id, title:$title}) { clientMutationId } }",
            json!({ "id": self.pr_id(), "title": title }),
        )
        .await?;
        Ok(())
    }
}
