//! The in-memory table of download jobs: progress, pause, resume and cancel.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use reqwest::StatusCode;
use serde::Serialize;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use utoipa::ToSchema;

use super::downloader::{
    DownloadError, Downloader, FileSpec, Outcome, bytes_on_disk, lock, part_path,
};

/// Where a job stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    Running,
    Paused,
    Done,
    Failed,
}

/// Runs after the last file of a job, off the runtime threads. A retry must be safe.
pub type Completion = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

/// A new job: the files of one model, such as the shards of a split GGUF.
#[derive(Clone)]
pub struct JobSpec {
    pub id: String,
    pub format: String,
    pub files: Vec<FileSpec>,
    /// Bearer token of the source. The table never returns it.
    pub token: Option<String>,
    pub on_complete: Completion,
}

impl fmt::Debug for JobSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobSpec")
            .field("id", &self.id)
            .field("format", &self.format)
            .field("files", &self.files)
            .finish_non_exhaustive()
    }
}

/// What the job list shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct JobView {
    pub id: String,
    pub format: String,
    pub state: JobState,
    pub done_bytes: u64,
    /// `null` while the size of a file is unknown.
    pub total_bytes: Option<u64>,
    pub error: Option<String>,
}

/// Why the table refused an operation.
#[derive(Debug)]
pub enum JobError {
    Duplicate,
    NotFound,
    NoFiles,
    /// The state of the job does not allow the operation.
    WrongState(JobState),
    Preflight(DownloadError),
    /// A partial file could not be removed. The job stays.
    Remove(io::Error),
}

impl JobError {
    /// The HTTP status of this error.
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Duplicate | Self::WrongState(_) => StatusCode::CONFLICT,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::NoFiles => StatusCode::BAD_REQUEST,
            Self::Preflight(DownloadError::DiskFull { .. }) => StatusCode::INSUFFICIENT_STORAGE,
            Self::Preflight(_) | Self::Remove(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl fmt::Display for JobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Duplicate => f.write_str("a download with this id exists"),
            Self::NotFound => f.write_str("no download has this id"),
            Self::NoFiles => f.write_str("the download has no files"),
            Self::WrongState(state) => write!(f, "the download is {state:?}"),
            Self::Preflight(error) => error.fmt(f),
            Self::Remove(error) => write!(f, "cannot remove a partial file: {error}"),
        }
    }
}

impl std::error::Error for JobError {}

#[derive(Debug)]
struct Status {
    state: JobState,
    error: Option<String>,
    /// Bytes on disk and total size of each file.
    files: Vec<(u64, Option<u64>)>,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
    /// Files this job renamed into place, which a cancel removes.
    created: Vec<PathBuf>,
}

#[derive(Debug)]
struct Job {
    spec: JobSpec,
    status: Mutex<Status>,
}

impl Job {
    fn status(&self) -> MutexGuard<'_, Status> {
        // Every write is a single assignment or push, so a poisoned value is still consistent.
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn view(&self) -> JobView {
        let status = self.status();
        JobView {
            id: self.spec.id.clone(),
            format: self.spec.format.clone(),
            state: status.state,
            done_bytes: status.files.iter().map(|(done, _)| done).sum(),
            total_bytes: status.files.iter().map(|(_, total)| *total).sum(),
            error: status.error.clone(),
        }
    }
}

#[derive(Debug)]
struct Inner {
    downloader: Downloader,
    jobs: Mutex<Vec<Arc<Job>>>,
    /// Serializes start, pause, resume and cancel.
    operations: tokio::sync::Mutex<()>,
}

/// The download jobs of this process. A clone shares the table.
#[derive(Debug, Clone)]
pub struct JobTable {
    inner: Arc<Inner>,
}

impl JobTable {
    pub fn new(downloader: Downloader) -> Self {
        Self {
            inner: Arc::new(Inner {
                downloader,
                jobs: Mutex::default(),
                operations: tokio::sync::Mutex::default(),
            }),
        }
    }

    /// The jobs in start order.
    pub fn list(&self) -> Vec<JobView> {
        self.jobs().iter().map(|job| job.view()).collect()
    }

    /// Checks the disk and starts a job. A done job with the same id is replaced.
    ///
    /// # Errors
    /// [`JobError::NoFiles`], [`JobError::Duplicate`] or [`JobError::Preflight`].
    pub async fn start(&self, spec: JobSpec) -> Result<JobView, JobError> {
        let _operation = self.inner.operations.lock().await;
        if spec.files.is_empty() {
            return Err(JobError::NoFiles);
        }
        if self
            .jobs()
            .iter()
            .any(|job| job.spec.id == spec.id && job.status().state != JobState::Done)
        {
            return Err(JobError::Duplicate);
        }
        self.preflight(&spec.files)?;
        let job = Arc::new(Job {
            status: Mutex::new(Status {
                state: JobState::Running,
                error: None,
                files: Vec::new(),
                stop: watch::channel(false).0,
                task: None,
                created: Vec::new(),
            }),
            spec,
        });
        self.spawn(&job);
        let mut jobs = self.jobs();
        jobs.retain(|other| other.spec.id != job.spec.id);
        jobs.push(Arc::clone(&job));
        Ok(job.view())
    }

    /// Stops a running job and keeps its part file. The job can end as done when it already
    /// runs its completion callback.
    ///
    /// # Errors
    /// [`JobError::NotFound`] or [`JobError::WrongState`].
    pub async fn pause(&self, id: &str) -> Result<JobView, JobError> {
        let _operation = self.inner.operations.lock().await;
        let job = self.find(id)?;
        let state = job.status().state;
        if state != JobState::Running {
            return Err(JobError::WrongState(state));
        }
        stop(&job).await;
        Ok(job.view())
    }

    /// Continues a paused or failed job from its part file.
    ///
    /// # Errors
    /// [`JobError::NotFound`], [`JobError::WrongState`] or [`JobError::Preflight`].
    pub async fn resume(&self, id: &str) -> Result<JobView, JobError> {
        let _operation = self.inner.operations.lock().await;
        let job = self.find(id)?;
        let state = job.status().state;
        if !matches!(state, JobState::Paused | JobState::Failed) {
            return Err(JobError::WrongState(state));
        }
        self.preflight(&job.spec.files)?;
        self.spawn(&job);
        Ok(job.view())
    }

    /// Stops a job and drops it. Unless it is done, this removes its part files and the files it
    /// finished.
    ///
    /// # Errors
    /// [`JobError::NotFound`] or [`JobError::Remove`].
    pub async fn cancel(&self, id: &str) -> Result<(), JobError> {
        let _operation = self.inner.operations.lock().await;
        let job = self.find(id)?;
        stop(&job).await;
        let (state, created) = {
            let status = job.status();
            (status.state, status.created.clone())
        };
        if state != JobState::Done {
            remove_files(&job.spec.files, &created).map_err(JobError::Remove)?;
        }
        self.jobs().retain(|other| !Arc::ptr_eq(other, &job));
        Ok(())
    }

    fn jobs(&self) -> MutexGuard<'_, Vec<Arc<Job>>> {
        self.inner
            .jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn find(&self, id: &str) -> Result<Arc<Job>, JobError> {
        self.jobs()
            .iter()
            .find(|job| job.spec.id == id)
            .map(Arc::clone)
            .ok_or(JobError::NotFound)
    }

    /// Checks that the bytes still missing of all files fit.
    fn preflight(&self, files: &[FileSpec]) -> Result<(), JobError> {
        let remaining = files
            .iter()
            .filter_map(|file| Some(file.size?.saturating_sub(bytes_on_disk(file))))
            .fold(0_u64, u64::saturating_add);
        let Some(dir) = files.first().and_then(|file| file.dest.parent()) else {
            return Ok(());
        };
        self.inner
            .downloader
            .preflight(dir, remaining)
            .map_err(JobError::Preflight)
    }

    fn spawn(&self, job: &Arc<Job>) {
        let (sender, receiver) = watch::channel(false);
        let mut status = job.status();
        status.state = JobState::Running;
        status.error = None;
        status.files = job
            .spec
            .files
            .iter()
            .map(|file| (bytes_on_disk(file), file.size))
            .collect();
        status.stop = sender;
        status.task = Some(tokio::spawn(run(
            self.inner.downloader.clone(),
            Arc::clone(job),
            receiver,
        )));
    }
}

/// Stops the task of a job and waits for it, so no write runs afterwards.
async fn stop(job: &Job) {
    let task = {
        let mut status = job.status();
        status.stop.send_replace(true);
        status.task.take()
    };
    if let Some(task) = task
        && let Err(error) = task.await
    {
        let mut status = job.status();
        status.state = JobState::Failed;
        status.error = Some(error.to_string());
    }
}

async fn run(downloader: Downloader, job: Arc<Job>, mut stop: watch::Receiver<bool>) {
    let result = download_files(&downloader, &job, &mut stop).await;
    let mut status = job.status();
    match result {
        Ok(()) => status.state = JobState::Done,
        Err(None) => status.state = JobState::Paused,
        Err(Some(message)) => {
            status.state = JobState::Failed;
            status.error = Some(message);
        }
    }
}

/// `Err(None)` means a stop, `Err(Some)` a failure.
async fn download_files(
    downloader: &Downloader,
    job: &Job,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), Option<String>> {
    for (index, file) in job.spec.files.iter().enumerate() {
        let progress = |done, total: Option<u64>| {
            if let Some(slot) = job.status().files.get_mut(index) {
                *slot = (done, total.or(slot.1));
            }
        };
        let token = job.spec.token.as_deref();
        match downloader.download(file, token, &progress, stop).await {
            Ok(Outcome::Downloaded) => job.status().created.push(file.dest.clone()),
            Ok(Outcome::Reused) => {}
            Err(DownloadError::Stopped) => return Err(None),
            Err(error) => return Err(Some(error.to_string())),
        }
    }
    let on_complete = Arc::clone(&job.spec.on_complete);
    tokio::task::spawn_blocking(move || on_complete())
        .await
        .map_err(|error| Some(error.to_string()))?
        .map_err(Some)
}

/// Removes the finished files and every part file that no other process holds.
fn remove_files(files: &[FileSpec], created: &[PathBuf]) -> io::Result<()> {
    for path in created {
        remove(path)?;
    }
    for file in files {
        let part = part_path(&file.dest);
        if part.exists()
            && let Ok(_lock) = lock(&part)
        {
            remove(&part)?;
        }
    }
    Ok(())
}

fn remove(path: &std::path::Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::super::downloader::DISK_RESERVE_BYTES;
    use super::super::downloader::tests::{downloader, raw_server};
    use super::*;

    async fn server() -> MockServer {
        let server = MockServer::start().await;
        for (route, body) in [("/a", "aaaa"), ("/b", "bb")] {
            Mock::given(path(route))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
        }
        server
    }

    fn file(dir: &Path, url: String, name: &str, size: u64) -> FileSpec {
        FileSpec {
            url,
            dest: dir.join(name),
            size: Some(size),
            sha256: None,
        }
    }

    fn job(id: &str, files: Vec<FileSpec>, on_complete: Completion) -> JobSpec {
        JobSpec {
            id: id.to_owned(),
            format: "gguf".to_owned(),
            files,
            token: Some("secret".to_owned()),
            on_complete,
        }
    }

    fn succeeds() -> Completion {
        Arc::new(|| Ok(()))
    }

    async fn settled(table: &JobTable, id: &str) -> JobView {
        let job = table.find(id).unwrap();
        let task = job.status().task.take();
        task.unwrap().await.unwrap();
        job.view()
    }

    /// A job whose second file stalls after 2 of 4 bytes.
    async fn stalled(dir: &Path, table: &JobTable) -> JobSpec {
        let done = server().await;
        let url = raw_server("HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\n", b"cc", true).await;
        let files = vec![
            file(dir, format!("{}/a", done.uri()), "one", 4),
            file(dir, url, "two", 4),
        ];
        let spec = job("m", files, succeeds());
        table.start(spec.clone()).await.unwrap();
        while table.list()[0].done_bytes < 6 {
            tokio::task::yield_now().await;
        }
        spec
    }

    #[tokio::test]
    async fn the_callback_runs_after_the_last_file_and_a_retry_reuses_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let server = server().await;
        let table = JobTable::new(downloader());
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let fails_once: Completion =
            Arc::new(move || match counted.fetch_add(1, Ordering::SeqCst) {
                0 => Err("registry is read-only".to_owned()),
                _ => Ok(()),
            });
        let files = vec![
            file(dir.path(), format!("{}/a", server.uri()), "one", 4),
            file(dir.path(), format!("{}/b", server.uri()), "two", 2),
        ];
        let spec = job("org/m:q4", files, fails_once);
        let view = table.start(spec.clone()).await.unwrap();
        assert_eq!(view.state, JobState::Running);
        assert_eq!(view.total_bytes, Some(6));
        let view = settled(&table, "org/m:q4").await;
        assert_eq!(view.state, JobState::Failed);
        assert_eq!(view.error.as_deref(), Some("registry is read-only"));
        let duplicate = table.start(spec.clone()).await.unwrap_err();
        assert_eq!(duplicate.status(), StatusCode::CONFLICT);

        table.resume("org/m:q4").await.unwrap();
        let view = settled(&table, "org/m:q4").await;
        assert_eq!((view.state, view.done_bytes), (JobState::Done, 6));
        for error in [
            table.pause("org/m:q4").await.unwrap_err(),
            table.resume("org/m:q4").await.unwrap_err(),
        ] {
            assert!(matches!(error, JobError::WrongState(JobState::Done)));
        }

        table.start(spec).await.unwrap();
        settled(&table, "org/m:q4").await;
        assert_eq!(table.list().len(), 1);
        table.cancel("org/m:q4").await.unwrap();
        assert!(table.list().is_empty());
        assert!(dir.path().join("one").exists());
    }

    #[tokio::test]
    async fn a_pause_keeps_the_part_and_a_cancel_removes_every_file_of_the_job() {
        let dir = tempfile::tempdir().unwrap();
        let table = JobTable::new(downloader());
        stalled(dir.path(), &table).await;
        let view = table.pause("m").await.unwrap();
        assert_eq!((view.state, view.done_bytes), (JobState::Paused, 6));
        assert!(dir.path().join("two.part").exists());
        table.cancel("m").await.unwrap();
        assert!(!dir.path().join("one").exists());
        assert!(!dir.path().join("two.part").exists());
    }

    #[tokio::test]
    async fn a_cancel_stops_a_running_job_and_leaves_a_part_that_another_process_holds() {
        let dir = tempfile::tempdir().unwrap();
        let table = JobTable::new(downloader());
        stalled(dir.path(), &table).await;
        table.pause("m").await.unwrap();
        let held = lock(&dir.path().join("two.part")).unwrap();
        table.resume("m").await.unwrap();
        let view = settled(&table, "m").await;
        assert_eq!(view.state, JobState::Failed);
        table.cancel("m").await.unwrap();
        assert!(dir.path().join("two.part").exists());
        drop(held);
    }

    #[tokio::test]
    async fn a_failed_removal_keeps_the_job() {
        let dir = tempfile::tempdir().unwrap();
        let table = JobTable::new(downloader());
        stalled(dir.path(), &table).await;
        // A folder in place of the finished file cannot be removed as a file.
        std::fs::remove_file(dir.path().join("one")).unwrap();
        std::fs::create_dir(dir.path().join("one")).unwrap();
        let error = table.cancel("m").await.unwrap_err();
        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(table.list().len(), 1);
    }

    #[tokio::test]
    async fn refused_jobs_name_the_reason() {
        let dir = tempfile::tempdir().unwrap();
        let full = Downloader::with_free_disk(|_| Some(DISK_RESERVE_BYTES)).unwrap();
        let table = JobTable::new(full);
        let spec = job("m", Vec::new(), succeeds());
        let empty = table.start(spec).await.unwrap_err();
        assert_eq!(empty.status(), StatusCode::BAD_REQUEST);
        let files = vec![file(dir.path(), String::new(), "one", 1)];
        let spec = job("m", files, succeeds());
        assert!(!format!("{spec:?}").contains("secret"));
        let too_big = table.start(spec).await.unwrap_err();
        assert_eq!(too_big.status(), StatusCode::INSUFFICIENT_STORAGE);
        for error in [
            table.pause("m").await.unwrap_err(),
            table.resume("m").await.unwrap_err(),
            table.cancel("m").await.unwrap_err(),
        ] {
            assert_eq!(error.status(), StatusCode::NOT_FOUND);
        }
        for error in [
            empty,
            too_big,
            JobError::Duplicate,
            JobError::NotFound,
            JobError::WrongState(JobState::Done),
            JobError::Remove(io::Error::other("busy")),
        ] {
            assert!(!error.to_string().is_empty());
        }
    }
}
