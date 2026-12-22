//! The threads that do the background work of every index (lot M6 of the
//! segment writer design): seals, merges, folds and syncs.
//!
//! There are few of them, however many indices there are, in three groups by
//! the time their work takes, so that a merge of minutes never keeps a seal of
//! milliseconds waiting. A group runs its jobs in the order they came. A job
//! does one piece of work, a seal or a merge, and submits what is left behind
//! the jobs of the others: an index that always has something to do gets one
//! turn in each round, as any other.
//!
//! A job never waits for another thread to finish something, or enough of them
//! would leave nobody to do it. If it cannot go on, it leaves a [`Job`] with
//! whoever is in the way, who submits it again:
//!
//! - the turn of a [`Lane`] is taken: its holder does ([`Lane::park`]);
//! - a batch sequenced into the generation to seal is not inserted yet: the
//!   last one does;
//! - another thread seals or installs the oldest generation: it does.
//!
//! What a job takes for a moment, as the store lock, it still waits for.
//!
//! A job keeps neither the state nor the writer of its index alive: see
//! [`super::closing`].
//!
//! A thread is started when a job finds none free, and ends after a while
//! without work.

use std::sync::{Condvar, MutexGuard, OnceLock, Weak};

use super::closing::WeakState;
use super::index_writer::IndexWriter;
use super::merge_lane::Lane;
use super::*;

pub(super) type Job = Box<dyn FnOnce() + Send>;

/// How long a thread waits for work before it ends.
const IDLE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Class {
    /// Seals, folds and merges of small segments.
    Short,
    /// Merges of large segments or of large forward maps.
    Long,
    /// Work that mostly waits for the disk.
    Disk,
}

/// See the [module documentation](self).
pub(super) struct Background {
    groups: [Group; 3],
}

struct Group {
    name: &'static str,
    limit: usize,
    state: Mutex<GroupState>,
    submitted: Condvar,
}

#[derive(Default)]
struct GroupState {
    jobs: VecDeque<Job>,
    threads: usize,
    /// Those that wait for a job.
    idle: usize,
}

impl Background {
    /// The threads of the process.
    pub(super) fn shared() -> Arc<Self> {
        static SHARED: OnceLock<Arc<Background>> = OnceLock::new();
        let shared = SHARED.get_or_init(|| {
            let cores = std::thread::available_parallelism().map_or(1, usize::from);
            // Tests hold jobs at pause points, many at once.
            Self::with_limits(match cfg!(test) {
                true => [64, 64, 16],
                false => [(cores / 4).clamp(2, 8), (cores / 8).clamp(1, 4), 2],
            })
        });
        Arc::clone(shared)
    }

    /// At most `limits` threads, by [`Class`].
    pub(super) fn with_limits([short, long, disk]: [usize; 3]) -> Arc<Self> {
        let group = |name, limit| Group {
            name,
            limit,
            state: Mutex::default(),
            submitted: Condvar::new(),
        };
        Arc::new(Self {
            groups: [
                group("surch-short", short),
                group("surch-long", long),
                group("surch-disk", disk),
            ],
        })
    }

    /// Run `job` once a thread of `class` is free. A leaf for the locks: may be
    /// called while holding any of them.
    pub(super) fn submit(self: &Arc<Self>, class: Class, job: Job) {
        let group = &self.groups[class as usize];
        let start = {
            let mut state = group.lock();
            state.jobs.push_back(job);
            let start = state.jobs.len() > state.idle && state.threads < group.limit;
            state.threads += usize::from(start);
            start
        };
        group.submitted.notify_one();
        if start {
            let shared = Arc::clone(self);
            let spawned = std::thread::Builder::new()
                .name(group.name.to_owned())
                .spawn(move || shared.groups[class as usize].run());
            if let Err(error) = spawned {
                // The job stays queued for the other threads, or for one the
                // next job starts. Writers do without: they seal for
                // themselves once their queue is full.
                tracing::warn!(%error, "no thread for background work");
                group.lock().threads -= 1;
            }
        }
    }

    /// Threads of each class.
    #[cfg(test)]
    pub(super) fn threads(&self) -> [usize; 3] {
        std::array::from_fn(|class| self.groups[class].lock().threads)
    }
}

impl Group {
    /// Jobs and counters, valid whatever their last holder was doing.
    fn lock(&self) -> MutexGuard<'_, GroupState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn run(&self) {
        let mut state = self.lock();
        loop {
            if let Some(job) = state.jobs.pop_front() {
                drop(state);
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
                    tracing::error!("background work panicked");
                }
                state = self.lock();
                continue;
            }
            state.idle += 1;
            let woken = self.submitted.wait_timeout(state, IDLE);
            let (next, waited) = woken.unwrap_or_else(std::sync::PoisonError::into_inner);
            state = next;
            state.idle -= 1;
            if waited.timed_out() && state.jobs.is_empty() {
                state.threads -= 1;
                return;
            }
        }
    }
}

// --- Work of a lane ---------------------------------------------------------

/// What became of one piece of work.
pub(super) enum Progress {
    /// Nothing is left to do.
    Done,
    /// Come back for the next piece, in this class.
    More(Class),
    /// Another thread has the turn of the lane.
    Blocked,
}

/// One piece of the work of a lane, on a thread of the class given last. It
/// takes the turn with [`Lane::try_turn`].
pub(super) type LaneWork =
    fn(&AppState, &str, &Arc<IndexWriter>, Class) -> Result<Progress, RefreshError>;

/// The background job of a [`Lane`], of which there is one at most: queued,
/// running, or left with who has the turn.
#[derive(Clone)]
struct LaneJob {
    background: Arc<Background>,
    state: WeakState,
    index: String,
    writer: Weak<IndexWriter>,
    lane: fn(&IndexWriter) -> &Lane,
    work: LaneWork,
    /// The class it starts in.
    class: Class,
}

impl AppState {
    /// Have a background thread do the `work` of `lane`, piece by piece, until
    /// nothing is left. If it is on it already, it looks again before it stops.
    pub(super) fn start_work(
        &self,
        class: Class,
        index: &str,
        writer: &Arc<IndexWriter>,
        lane: fn(&IndexWriter) -> &Lane,
        work: LaneWork,
    ) {
        if lane(writer).claim_work() {
            let job = LaneJob {
                background: Arc::clone(&self.background),
                state: WeakState::new(self),
                index: index.to_owned(),
                writer: Arc::downgrade(writer),
                lane,
                work,
                class,
            };
            job.submit(class);
        }
    }
}

impl LaneJob {
    fn submit(self, class: Class) {
        let background = Arc::clone(&self.background);
        background.submit(class, Box::new(move || self.run(class)));
    }

    fn run(self, class: Class) {
        let Some(state) = self.state.enter(&self.writer) else {
            return;
        };
        let Some(writer) = self.writer.upgrade() else {
            return;
        };
        let lane = (self.lane)(&writer);
        lane.work_starts();
        let work = || (self.work)(&state, &self.index, &writer, class);
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
        lane.work_pauses();
        match done {
            Ok(Ok(Progress::More(class))) => return self.submit(class),
            Ok(Ok(Progress::Blocked)) => {
                let again = self.clone();
                if !lane.park(Box::new(move || again.submit(class))) {
                    self.submit(class);
                }
                return;
            }
            Ok(Ok(Progress::Done)) => {}
            Ok(Err(error)) => state.log_deferred(&self.index, Err(error)),
            Err(_) => {
                // Nothing was installed: the index stays as it is.
                tracing::error!(index = %self.index, "background work on an index panicked");
            }
        }
        if !lane.work_stops() {
            let class = self.class;
            self.submit(class);
        }
    }
}
