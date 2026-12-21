// Copyright (c) [2026] Dylan Perks
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0. If a copy of the MPL was not
// distributed with this file, You can obtain one at http://mozilla.org/MPL/2.0/.

//! The background queue for the API mutations.
//!
//! A mutation does not block the interface. The interface gives it to a
//! worker thread and changes its own copy of the data at once (an
//! optimistic update). For example, a new comment shows immediately with a
//! "posting..." marker. The worker sends the mutations one at a time, in
//! the order of the user actions. When the queue is empty, it loads the
//! pull request again and gives the new data to the interface. The
//! interface then applies the mutations that are still in the queue to
//! that data again, so their optimistic changes stay visible.

use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::JoinHandle;

use anyhow::{Result, anyhow};
use chrono::Utc;
use tokio::runtime::Handle;

use crate::backend::{
    Backend, Comment, CommentKind, DiffSide, PrData, ReviewEvent, ReviewState, ReviewThread, Role,
    TimelineEntry,
};

use super::ComposeIntent;

/// The id prefix of an item that exists only in the interface, because
/// its API call is not complete.
pub const LOCAL_PREFIX: &str = "local:";

/// Tell if `id` belongs to an item that exists only in the interface.
pub fn is_local(id: &str) -> bool {
    id.starts_with(LOCAL_PREFIX)
}

/// One mutation for the backend.
#[derive(Clone, Debug)]
pub enum ApiOp {
    PostPrComment {
        body: String,
    },
    Reply {
        thread_id: String,
        body: String,
        pending: bool,
    },
    NewThread {
        path: String,
        line: u32,
        side: DiffSide,
        body: String,
    },
    EditComment {
        kind: CommentKind,
        id: String,
        body: String,
    },
    DeleteComment {
        kind: CommentKind,
        id: String,
    },
    SetResolved {
        thread_id: String,
        resolved: bool,
    },
    SubmitReview {
        event: ReviewEvent,
        body: String,
    },
    SetViewed {
        path: String,
        viewed: bool,
    },
    SetTitle {
        title: String,
    },
}

impl ApiOp {
    /// The status text while the operation is in the queue.
    pub const fn busy_text(&self) -> &'static str {
        match self {
            Self::PostPrComment { .. } => "Posting comment...",
            Self::Reply { .. } => "Posting reply...",
            Self::NewThread { .. } => "Adding pending review comment...",
            Self::EditComment { .. } => "Saving edit...",
            Self::DeleteComment { .. } => "Deleting comment...",
            Self::SetResolved { .. } => "Updating thread...",
            Self::SubmitReview { .. } => "Submitting review...",
            Self::SetViewed { .. } => "Updating viewed state...",
            Self::SetTitle { .. } => "Updating title...",
        }
    }

    /// The text for an error message: "Could not `failure_text`".
    const fn failure_text(&self) -> &'static str {
        match self {
            Self::PostPrComment { .. } => "post the comment",
            Self::Reply { .. } => "post the reply",
            Self::NewThread { .. } => "add the pending review comment",
            Self::EditComment { .. } => "save the edit",
            Self::DeleteComment { .. } => "delete the comment",
            Self::SetResolved { .. } => "update the thread",
            Self::SubmitReview { .. } => "submit the review",
            Self::SetViewed { .. } => "update the viewed state",
            Self::SetTitle { .. } => "update the title",
        }
    }

    /// Tell if the data must be loaded again after the operation. A
    /// viewed-state change is small and frequent, and the optimistic update
    /// is exact. Thus it does not cause a reload.
    const fn needs_reload(&self) -> bool {
        !matches!(self, Self::SetViewed { .. })
    }

    /// Give the id of an item that the operation changes, if the
    /// operation changes an item that already exists.
    pub fn target_id(&self) -> Option<&str> {
        match self {
            Self::Reply { thread_id, .. } | Self::SetResolved { thread_id, .. } => Some(thread_id),
            Self::EditComment { id, .. } | Self::DeleteComment { id, .. } => Some(id),
            _ => None,
        }
    }
}

/// The composer content of an operation. If the operation fails, the
/// interface opens the composer again with this content. Thus the text is
/// not lost.
pub struct Draft {
    pub intent: ComposeIntent,
    pub title: String,
    pub initial: String,
    pub body: String,
}

/// One operation that the worker has not completed.
struct Outstanding {
    id: u64,
    op: ApiOp,
    draft: Option<Draft>,
}

/// One unit of work for the worker.
struct Job {
    id: u64,
    op: ApiOp,
    /// The thread of a reply. The interface supplies it, because the
    /// worker has no copy of the data.
    thread: Option<ReviewThread>,
}

/// A message from the worker.
enum WorkerMsg {
    Done { id: u64, result: Result<()> },
    Reloaded(Result<Box<PrData>>),
}

/// An event for the interface, after the worker reported a result.
pub enum ApiEvent {
    /// An operation failed. The data will be loaded again.
    Failed {
        message: String,
        draft: Option<Draft>,
    },
    /// The worker loaded the data again. The outstanding operations are
    /// already applied to it.
    Reloaded(Box<PrData>),
    /// The reload failed.
    ReloadFailed(String),
    /// An operation succeeded, and no reload follows.
    Completed,
}

pub struct ApiQueue {
    jobs: Option<Sender<Job>>,
    results: Receiver<WorkerMsg>,
    worker: Option<JoinHandle<()>>,
    next_id: u64,
    outstanding: Vec<Outstanding>,
}

impl ApiQueue {
    /// Start the worker thread. It uses `handle` to run the async
    /// operations of `backend`.
    pub fn start<B: Backend>(backend: Arc<B>, handle: Handle) -> Self {
        let (job_tx, job_rx) = mpsc::channel();
        let (res_tx, res_rx) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("prcli-api".to_owned())
            .spawn(move || worker(&*backend, &handle, &job_rx, &res_tx))
            .ok();
        Self {
            jobs: worker.as_ref().map(|_| job_tx),
            results: res_rx,
            worker,
            next_id: 0,
            outstanding: Vec::new(),
        }
    }

    /// The number of operations that are not complete.
    pub const fn pending(&self) -> usize {
        self.outstanding.len()
    }

    /// The status text of the oldest operation that is not complete.
    pub fn status(&self) -> Option<&'static str> {
        self.outstanding.first().map(|o| o.op.busy_text())
    }

    /// Give `op` to the worker, and apply it to `data` at once. `thread`
    /// is the thread of a reply.
    pub fn submit(
        &mut self,
        data: &mut PrData,
        op: ApiOp,
        thread: Option<ReviewThread>,
        draft: Option<Draft>,
    ) -> Result<()> {
        let id = self.next_id;
        self.next_id += 1;
        let job = Job {
            id,
            op: op.clone(),
            thread,
        };
        self.jobs
            .as_ref()
            .and_then(|tx| tx.send(job).ok())
            .ok_or_else(|| anyhow!("the API worker is not running"))?;
        apply(data, id, &op);
        self.outstanding.push(Outstanding { id, op, draft });
        Ok(())
    }

    /// Get the next result from the worker, if one is available.
    pub fn poll(&mut self) -> Option<ApiEvent> {
        let msg = self.results.try_recv().ok()?;
        Some(match msg {
            WorkerMsg::Done { id, result } => {
                let pos = self.outstanding.iter().position(|o| o.id == id);
                let done = pos.map(|p| self.outstanding.remove(p));
                match (result, done) {
                    (Ok(()), _) => ApiEvent::Completed,
                    (Err(e), Some(o)) => ApiEvent::Failed {
                        message: format!("Could not {}: {e:#}", o.op.failure_text()),
                        draft: o.draft,
                    },
                    (Err(e), None) => ApiEvent::Failed {
                        message: format!("{e:#}"),
                        draft: None,
                    },
                }
            }
            WorkerMsg::Reloaded(Ok(mut data)) => {
                for o in &self.outstanding {
                    apply(&mut data, o.id, &o.op);
                }
                ApiEvent::Reloaded(data)
            }
            WorkerMsg::Reloaded(Err(e)) => ApiEvent::ReloadFailed(format!("{e:#}")),
        })
    }

    /// Stop the acceptance of new operations. The worker completes the
    /// operations in the queue and then stops, without a reload.
    pub fn close(&mut self) {
        self.jobs = None;
    }

    /// Tell if the worker thread has stopped.
    pub fn worker_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Wait for the worker thread. Call this only after `close`.
    pub fn join(&mut self) {
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }

    /// The status texts of the operations that are not complete.
    pub fn outstanding_texts(&self) -> Vec<&'static str> {
        self.outstanding.iter().map(|o| o.op.busy_text()).collect()
    }
}

/// The worker loop. It runs until the interface closes the job channel.
fn worker<B: Backend>(
    backend: &B,
    handle: &Handle,
    jobs: &Receiver<Job>,
    results: &Sender<WorkerMsg>,
) {
    let mut reload = false;
    loop {
        let job = match jobs.try_recv() {
            Ok(job) => job,
            // The interface is closing. Do not reload.
            Err(TryRecvError::Disconnected) => return,
            Err(TryRecvError::Empty) if reload => {
                // The queue is empty. Load the data once for all of the
                // operations before.
                reload = false;
                let data = handle.block_on(backend.load()).map(Box::new);
                if results.send(WorkerMsg::Reloaded(data)).is_err() {
                    return;
                }
                continue;
            }
            Err(TryRecvError::Empty) => match jobs.recv() {
                Ok(job) => job,
                Err(_) => return,
            },
        };
        let result = handle.block_on(run(backend, &job));
        // A failure also causes a reload: it removes the optimistic change.
        reload |= result.is_err() || job.op.needs_reload();
        if results
            .send(WorkerMsg::Done { id: job.id, result })
            .is_err()
        {
            return;
        }
    }
}

/// Send one operation to the backend.
async fn run<B: Backend>(backend: &B, job: &Job) -> Result<()> {
    match &job.op {
        ApiOp::PostPrComment { body } => backend.post_pr_comment(body).await,
        ApiOp::Reply { body, pending, .. } => match &job.thread {
            Some(t) => backend.reply_to_thread(t, body, *pending).await,
            None => Err(anyhow!("thread no longer exists")),
        },
        ApiOp::NewThread {
            path,
            line,
            side,
            body,
        } => backend.start_pending_thread(path, *line, *side, body).await,
        ApiOp::EditComment { kind, id, body } => backend.edit_comment(*kind, id, body).await,
        ApiOp::DeleteComment { kind, id } => backend.delete_comment(*kind, id).await,
        ApiOp::SetResolved {
            thread_id,
            resolved,
        } => backend.set_thread_resolved(thread_id, *resolved).await,
        ApiOp::SubmitReview { event, body } => backend.submit_review(*event, body).await,
        ApiOp::SetViewed { path, viewed } => backend.set_file_viewed(path, *viewed).await,
        ApiOp::SetTitle { title } => backend.set_title(title).await,
    }
}

// ---------------------------------------------------------------------------
// The optimistic updates
// ---------------------------------------------------------------------------

/// Make a comment that exists only in the interface.
fn placeholder(data: &PrData, id: String, kind: CommentKind, body: &str, pending: bool) -> Comment {
    Comment {
        id,
        kind,
        author: data.viewer.clone(),
        role: Role::None,
        created_at: Utc::now(),
        body: body.to_owned(),
        can_edit: false,
        can_delete: false,
        pending,
        in_flight: Some("posting..."),
    }
}

/// Find each comment with the id `id`.
fn comment_mut<'a>(data: &'a mut PrData, id: &str) -> Option<&'a mut Comment> {
    if data.description.id == id {
        return Some(&mut data.description);
    }
    for entry in &mut data.timeline {
        match entry {
            TimelineEntry::Comment(c) | TimelineEntry::Review { comment: c, .. } if c.id == id => {
                return Some(c);
            }
            _ => {}
        }
    }
    data.threads
        .iter_mut()
        .flat_map(|t| t.comments.iter_mut())
        .find(|c| c.id == id)
}

/// Apply the expected result of `op` to `data`. `seq` is the queue id of
/// the operation. It makes the ids of new items.
fn apply(data: &mut PrData, seq: u64, op: &ApiOp) {
    let local_id = format!("{LOCAL_PREFIX}{seq}");
    match op {
        ApiOp::PostPrComment { body } => {
            let c = placeholder(data, local_id, CommentKind::Issue, body, false);
            data.timeline.push(TimelineEntry::Comment(c));
        }
        ApiOp::Reply {
            thread_id,
            body,
            pending,
        } => {
            let c = placeholder(data, local_id, CommentKind::ReviewComment, body, *pending);
            if let Some(t) = data.threads.iter_mut().find(|t| t.id == *thread_id) {
                t.comments.push(c);
            }
        }
        ApiOp::NewThread {
            path,
            line,
            side,
            body,
        } => {
            let c = placeholder(
                data,
                local_id.clone(),
                CommentKind::ReviewComment,
                body,
                true,
            );
            // Show the thread in the conversation too, under the pending
            // review, if the conversation has one.
            let mut review_id = None;
            for entry in &mut data.timeline {
                if let TimelineEntry::Review {
                    id,
                    state: ReviewState::Pending,
                    thread_ids,
                    ..
                } = entry
                {
                    thread_ids.push(local_id.clone());
                    review_id = Some(id.clone());
                    break;
                }
            }
            data.threads.push(ReviewThread {
                id: local_id,
                resolved: false,
                outdated: false,
                path: path.clone(),
                line: Some(*line),
                side: *side,
                review_id,
                root_comment_db_id: None,
                comments: vec![c],
            });
            data.has_pending_review = true;
        }
        ApiOp::EditComment { kind, id, body } => {
            if *kind == CommentKind::PrBody {
                data.description.body.clone_from(body);
                data.description.in_flight = Some("saving...");
            } else if let Some(c) = comment_mut(data, id) {
                c.body.clone_from(body);
                c.in_flight = Some("saving...");
            }
        }
        ApiOp::DeleteComment { id, .. } => {
            if let Some(c) = comment_mut(data, id) {
                c.in_flight = Some("deleting...");
            }
        }
        ApiOp::SetResolved {
            thread_id,
            resolved,
        } => {
            if let Some(t) = data.threads.iter_mut().find(|t| t.id == *thread_id) {
                t.resolved = *resolved;
            }
        }
        ApiOp::SubmitReview { .. } => {
            for entry in &mut data.timeline {
                if let TimelineEntry::Review {
                    state: ReviewState::Pending,
                    comment,
                    ..
                } = entry
                {
                    comment.in_flight = Some("submitting...");
                }
            }
        }
        ApiOp::SetViewed { path, viewed } => {
            if let Some(f) = data.files.iter_mut().find(|f| f.path == *path) {
                f.viewed = *viewed;
            }
        }
        ApiOp::SetTitle { title } => data.title.clone_from(title),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::backend::{FileChange, FileStatus};

    fn comment(id: &str, kind: CommentKind) -> Comment {
        Comment {
            id: id.to_owned(),
            kind,
            author: "someone".to_owned(),
            role: Role::None,
            created_at: Utc::now(),
            body: "text".to_owned(),
            can_edit: true,
            can_delete: true,
            pending: false,
            in_flight: None,
        }
    }

    fn data() -> PrData {
        PrData {
            number: 1,
            title: "Title".to_owned(),
            state: "open".to_owned(),
            author: "someone".to_owned(),
            viewer: "me".to_owned(),
            description: comment("pr", CommentKind::PrBody),
            timeline: vec![TimelineEntry::Comment(comment("c1", CommentKind::Issue))],
            threads: vec![ReviewThread {
                id: "t1".to_owned(),
                resolved: false,
                outdated: false,
                path: "a.rs".to_owned(),
                line: Some(3),
                side: DiffSide::Right,
                review_id: None,
                root_comment_db_id: Some(7),
                comments: vec![comment("rc1", CommentKind::ReviewComment)],
            }],
            files: vec![FileChange {
                path: "a.rs".to_owned(),
                old_path: None,
                status: FileStatus::Modified,
                additions: 1,
                deletions: 0,
                viewed: false,
            }],
            has_pending_review: false,
            head: "abc".to_owned(),
        }
    }

    #[test]
    fn new_comment_shows_as_posting() {
        let mut d = data();
        apply(
            &mut d,
            4,
            &ApiOp::PostPrComment {
                body: "hello".to_owned(),
            },
        );
        let Some(TimelineEntry::Comment(c)) = d.timeline.last() else {
            panic!("no comment added");
        };
        assert_eq!(c.id, "local:4");
        assert_eq!(c.author, "me");
        assert_eq!(c.body, "hello");
        assert_eq!(c.in_flight, Some("posting..."));
        assert!(is_local(&c.id));
    }

    #[test]
    fn reply_and_new_thread_are_added() {
        let mut d = data();
        apply(
            &mut d,
            1,
            &ApiOp::Reply {
                thread_id: "t1".to_owned(),
                body: "reply".to_owned(),
                pending: false,
            },
        );
        assert_eq!(d.threads[0].comments.len(), 2);
        apply(
            &mut d,
            2,
            &ApiOp::NewThread {
                path: "a.rs".to_owned(),
                line: 9,
                side: DiffSide::Left,
                body: "new".to_owned(),
            },
        );
        let t = d.thread("local:2").unwrap();
        assert_eq!(t.line, Some(9));
        assert!(t.comments[0].pending);
        assert!(d.has_pending_review);
    }

    #[test]
    fn state_changes_are_applied() {
        let mut d = data();
        apply(
            &mut d,
            0,
            &ApiOp::SetViewed {
                path: "a.rs".to_owned(),
                viewed: true,
            },
        );
        apply(
            &mut d,
            1,
            &ApiOp::SetResolved {
                thread_id: "t1".to_owned(),
                resolved: true,
            },
        );
        apply(
            &mut d,
            2,
            &ApiOp::EditComment {
                kind: CommentKind::ReviewComment,
                id: "rc1".to_owned(),
                body: "edited".to_owned(),
            },
        );
        apply(
            &mut d,
            3,
            &ApiOp::DeleteComment {
                kind: CommentKind::Issue,
                id: "c1".to_owned(),
            },
        );
        apply(
            &mut d,
            4,
            &ApiOp::SetTitle {
                title: "New".to_owned(),
            },
        );
        assert!(d.files[0].viewed);
        assert!(d.threads[0].resolved);
        assert_eq!(d.threads[0].comments[0].body, "edited");
        assert_eq!(d.threads[0].comments[0].in_flight, Some("saving..."));
        let TimelineEntry::Comment(c) = &d.timeline[0] else {
            panic!("comment missing");
        };
        assert_eq!(c.in_flight, Some("deleting..."));
        assert_eq!(d.title, "New");
    }

    /// A backend that records the calls. `delete_comment` fails.
    #[derive(Default)]
    struct Fake {
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl Fake {
        fn log(&self, call: &str) {
            self.calls.lock().unwrap().push(call.to_owned());
        }
    }

    // The fake answers at once, so its async functions do not await.
    #[allow(clippy::unused_async_trait_impl)]
    impl Backend for Fake {
        fn repo_slug(&self) -> String {
            "o/r".to_owned()
        }
        async fn load(&self) -> Result<PrData> {
            self.log("load");
            Ok(data())
        }
        async fn file_content(
            &self,
            _: &str,
            _: crate::backend::FileSide,
        ) -> Result<crate::backend::FileContent> {
            Ok(crate::backend::FileContent::Absent)
        }
        async fn post_pr_comment(&self, body: &str) -> Result<()> {
            self.log(&format!("comment {body}"));
            Ok(())
        }
        async fn reply_to_thread(&self, t: &ReviewThread, _: &str, _: bool) -> Result<()> {
            self.log(&format!("reply {}", t.id));
            Ok(())
        }
        async fn start_pending_thread(&self, _: &str, _: u32, _: DiffSide, _: &str) -> Result<()> {
            Ok(())
        }
        async fn edit_comment(&self, _: CommentKind, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        async fn delete_comment(&self, _: CommentKind, _: &str) -> Result<()> {
            self.log("delete");
            Err(anyhow!("refused"))
        }
        async fn set_thread_resolved(&self, _: &str, _: bool) -> Result<()> {
            Ok(())
        }
        async fn submit_review(&self, _: ReviewEvent, _: &str) -> Result<()> {
            Ok(())
        }
        async fn set_file_viewed(&self, path: &str, _: bool) -> Result<()> {
            self.log(&format!("viewed {path}"));
            Ok(())
        }
        async fn set_title(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }

    /// Collect events until `done` returns true.
    fn wait_for(q: &mut ApiQueue, mut done: impl FnMut(&ApiEvent) -> bool) -> Vec<ApiEvent> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut events = Vec::new();
        while std::time::Instant::now() < deadline {
            if let Some(e) = q.poll() {
                let stop = done(&e);
                events.push(e);
                if stop {
                    return events;
                }
            } else {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        panic!("timed out");
    }

    #[test]
    fn worker_runs_in_order_and_reports_failures() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let fake = Arc::new(Fake::default());
        let mut q = ApiQueue::start(Arc::clone(&fake), rt.handle().clone());
        let mut d = data();
        q.submit(
            &mut d,
            ApiOp::SetViewed {
                path: "a.rs".to_owned(),
                viewed: true,
            },
            None,
            None,
        )
        .unwrap();
        q.submit(
            &mut d,
            ApiOp::PostPrComment {
                body: "hi".to_owned(),
            },
            None,
            None,
        )
        .unwrap();
        q.submit(
            &mut d,
            ApiOp::DeleteComment {
                kind: CommentKind::Issue,
                id: "c1".to_owned(),
            },
            None,
            Some(Draft {
                intent: ComposeIntent::PrComment,
                title: String::new(),
                initial: String::new(),
                body: "kept".to_owned(),
            }),
        )
        .unwrap();
        assert_eq!(q.pending(), 3);
        let events = wait_for(&mut q, |e| matches!(e, ApiEvent::Reloaded(_)));
        assert_eq!(q.pending(), 0);
        assert!(events.iter().any(|e| matches!(
            e,
            ApiEvent::Failed { message, draft: Some(d) }
                if message.contains("delete the comment") && d.body == "kept"
        )));
        q.close();
        q.join();
        // The operations run in order, and one reload follows them all.
        assert_eq!(
            *fake.calls.lock().unwrap(),
            ["viewed a.rs", "comment hi", "delete", "load"]
        );
    }

    #[test]
    fn close_completes_the_queue_without_reload() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let fake = Arc::new(Fake::default());
        let mut q = ApiQueue::start(Arc::clone(&fake), rt.handle().clone());
        let mut d = data();
        for body in ["one", "two"] {
            q.submit(
                &mut d,
                ApiOp::PostPrComment {
                    body: body.to_owned(),
                },
                None,
                None,
            )
            .unwrap();
        }
        q.close();
        q.join();
        let calls = fake.calls.lock().unwrap().clone();
        assert_eq!(&calls[..2], ["comment one", "comment two"]);
        // A reload can start only before the close. After the close, none
        // starts.
        assert!(calls.len() <= 3);
        assert!(
            q.submit(
                &mut d,
                ApiOp::SetTitle {
                    title: "x".to_owned()
                },
                None,
                None
            )
            .is_err()
        );
    }

    #[test]
    fn reload_keeps_outstanding_changes() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let fake = Arc::new(Fake::default());
        let mut q = ApiQueue::start(Arc::clone(&fake), rt.handle().clone());
        q.outstanding.push(Outstanding {
            id: 99,
            op: ApiOp::PostPrComment {
                body: "later".to_owned(),
            },
            draft: None,
        });
        let (tx, rx) = mpsc::channel();
        q.results = rx;
        tx.send(WorkerMsg::Reloaded(Ok(Box::new(data())))).unwrap();
        let Some(ApiEvent::Reloaded(d)) = q.poll() else {
            panic!("no reload");
        };
        assert!(d.timeline.iter().any(|e| matches!(
            e,
            TimelineEntry::Comment(c) if c.id == "local:99" && c.in_flight.is_some()
        )));
        q.close();
        q.join();
    }
}
