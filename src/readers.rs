//! The threads that read the later parts of a large reply (a static file,
//! a handler's reader), so a slow disk or a slow reader holds up no other
//! connection on serve-net's worker.
//!
//! Only a reply whose last read was slow ([`SLOW`] or more) sends its next
//! part to a reader: a read from the page cache takes microseconds, less
//! than the hand-off to another thread and back, so fast sources stay on
//! the worker. Each read is timed, so a reply moves back to the worker once
//! its reads are fast again.
//!
//! Each part is one job: read the part, hand it to serve-net through the
//! reply's token, and put the record back for the next one. The threads
//! start with the first job and stop when the application is dropped. When
//! every place in the queue is taken, the part is read on the worker, as
//! with no readers at all.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// A read that takes this long sends the reply's next part to a reader.
pub(crate) const SLOW: Duration = Duration::from_millis(1);

/// Times `read`: its result, and whether it was slow.
pub(crate) fn timed<T>(read: impl FnOnce() -> T) -> (T, bool) {
    let start = Instant::now();
    let out = read();
    (out, start.elapsed() >= SLOW)
}

/// One part to read and hand over.
pub(crate) type Job = Box<dyn FnOnce() + Send>;

/// The most parts waiting for a reader at once, per application.
const QUEUE: usize = 1024;

/// The reader threads of one application.
pub(crate) struct Readers {
    threads: usize,
    /// Every later part goes to a reader, slow or not (tests).
    always: bool,
    queued: Arc<AtomicUsize>,
    /// The queue, made with the first job; `None` when no thread started.
    jobs: OnceLock<Option<Sender<Job>>>,
}

/// A place in the queue, held until its job has run.
pub(crate) struct Place(Arc<AtomicUsize>);

impl Drop for Place {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Readers {
    /// `threads` readers; `0` reads every part on the worker.
    pub(crate) fn new(threads: usize) -> Self {
        Self {
            threads,
            always: false,
            queued: Arc::new(AtomicUsize::new(0)),
            jobs: OnceLock::new(),
        }
    }

    /// Readers that take every later part, slow or not.
    #[cfg(test)]
    pub(crate) fn always(threads: usize) -> Self {
        Self {
            always: true,
            ..Self::new(threads)
        }
    }

    /// A place for the next part of a reply whose last read was `slow`, or
    /// `None`: read it on the worker.
    pub(crate) fn place(&self, slow: bool) -> Option<Place> {
        if self.threads == 0 || !(slow || self.always) {
            return None;
        }
        if self.queued.fetch_add(1, Ordering::AcqRel) >= QUEUE {
            self.queued.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Place(Arc::clone(&self.queued)))
    }

    /// Queues `job`; gives it back when no reader could be started.
    pub(crate) fn run(&self, job: Job) -> Result<(), Job> {
        let jobs = self.jobs.get_or_init(|| start(self.threads));
        match jobs {
            Some(tx) => tx.send(job).map_err(|e| e.0),
            None => Err(job),
        }
    }
}

/// Starts the threads; `None` when not one could be started.
fn start(threads: usize) -> Option<Sender<Job>> {
    let (tx, rx) = channel::<Job>();
    let rx = Arc::new(Mutex::new(rx));
    let mut started = 0;
    for _ in 0..threads {
        let rx = Arc::clone(&rx);
        let spawned = std::thread::Builder::new()
            .name("web-net-reader".into())
            .spawn(move || work(&rx));
        if spawned.is_ok() {
            started += 1;
        }
    }
    (started > 0).then_some(tx)
}

/// Runs jobs until the application is dropped.
fn work(rx: &Mutex<Receiver<Job>>) {
    loop {
        let job = rx.lock().unwrap_or_else(PoisonError::into_inner).recv();
        let Ok(job) = job else {
            return;
        };
        // A job that panics drops its token, which ends that reply; the
        // thread goes on with the next one.
        let _ = catch_unwind(AssertUnwindSafe(job));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::sync_channel;

    #[test]
    fn test_no_threads_reads_on_the_worker() {
        assert!(Readers::new(0).place(true).is_none());
    }

    #[test]
    fn test_only_slow_replies_get_a_place() {
        let readers = Readers::new(2);
        assert!(readers.place(false).is_none());
        assert!(readers.place(true).is_some());
        assert!(Readers::always(2).place(false).is_some());
    }

    #[test]
    fn test_timed_reports_slow_reads() {
        assert!(!timed(|| 1).1);
        let ((), slow) = timed(|| std::thread::sleep(SLOW * 2));
        assert!(slow);
    }

    #[test]
    fn test_jobs_run_and_places_return() {
        let readers = Readers::new(2);
        let (tx, rx) = sync_channel(8);
        for i in 0..8 {
            let place = readers.place(true).expect("room");
            let tx = tx.clone();
            let job: Job = Box::new(move || {
                let _place = place;
                tx.send(i).unwrap();
            });
            assert!(readers.run(job).is_ok());
        }
        let mut got: Vec<i32> = (0..8).map(|_| rx.recv().unwrap()).collect();
        got.sort_unstable();
        assert_eq!(got, (0..8).collect::<Vec<_>>());
        // Every place came back once its job ran.
        for _ in 0..100 {
            if readers.queued.load(Ordering::Acquire) == 0 {
                break;
            }
            std::thread::yield_now();
        }
        assert_eq!(readers.queued.load(Ordering::Acquire), 0);
    }

    #[test]
    fn test_a_full_queue_gives_no_place() {
        let readers = Readers::new(1);
        let held: Vec<Place> = (0..QUEUE).map(|_| readers.place(true).unwrap()).collect();
        assert!(readers.place(true).is_none());
        drop(held);
        assert!(readers.place(true).is_some());
    }

    #[test]
    fn test_a_panicking_job_leaves_the_reader_working() {
        let readers = Readers::new(1);
        assert!(
            readers
                .run(Box::new(|| panic!("a reader job panicked")))
                .is_ok()
        );
        let (tx, rx) = sync_channel(1);
        assert!(readers.run(Box::new(move || tx.send(7).unwrap())).is_ok());
        assert_eq!(rx.recv().unwrap(), 7);
    }
}
