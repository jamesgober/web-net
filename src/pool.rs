//! Bounded thread pools: the reader threads that read the later parts of
//! a large reply, and the work pools that run the handlers of routes marked
//! `WorkClass::Cpu` or `WorkClass::Io`, so slow work holds up no other
//! connection on serve-net's worker.
//!
//! A pool's threads start with its first job and stop when the application
//! is dropped. Every job takes a place first; with every place taken the
//! caller decides what happens (a part is read on the worker, a handler is
//! answered with 503). A job that panics leaves its thread working.
//!
//! A work pool is fair: no client holds more than a quarter of its places,
//! and a quarter more places, on top of them, are kept for requests the
//! gate vouches for (see `Gate::pool_claim`), so a crowd of requests never
//! locks out a client the gate knows, and a gate that vouches for
//! nobody leaves no place unused.
//!
//! Readers: only a reply whose last read was slow ([`SLOW`] or more) sends
//! its next part to a reader. A read from the page cache takes
//! microseconds, less than the hand-off to another thread and back, so fast
//! sources stay on the worker. Each read is timed, so a reply moves back to
//! the worker once its reads are fast again.

use std::collections::HashMap;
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

/// One job for a pool thread.
pub(crate) type Job = Box<dyn FnOnce() + Send>;

/// The most parts waiting for a reader at once, per application.
const QUEUE: usize = 1024;

/// A bounded pool of threads.
pub(crate) struct Pool {
    name: &'static str,
    threads: usize,
    /// Running and waiting jobs together.
    places: usize,
    queued: Arc<AtomicUsize>,
    /// The shares of a fair pool; `None` for one that only counts.
    fair: Option<Arc<Mutex<Fair>>>,
    /// The queue, made with the first job; `None` when no thread started.
    jobs: OnceLock<Option<Sender<Job>>>,
}

/// Who holds the places of a fair pool.
struct Fair {
    /// Places on top of the pool's, only for requests the gate vouches for.
    reserve: usize,
    /// Places taken outside the reserve, and inside it.
    general: usize,
    kept: usize,
    /// Places held per counted thing; an entry leaves with its last place.
    held: HashMap<Count, usize>,
    /// The most places one of each kind may hold.
    limits: [usize; 5],
}

/// What a place is counted against.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Count {
    /// A client, and an IPv6 client's /48, in the pool's own places.
    Client(u128),
    Wide(u128),
    /// The same in the kept places, and the account a place is kept for.
    KeptClient(u128),
    KeptWide(u128),
    Account(u128),
}

impl Count {
    fn kind(self) -> usize {
        match self {
            Count::Client(_) => 0,
            Count::Wide(_) => 1,
            Count::KeptClient(_) => 2,
            Count::KeptWide(_) => 3,
            Count::Account(_) => 4,
        }
    }
}

impl Fair {
    /// Takes a place counted against each of `counts`, if none holds its
    /// limit.
    fn take(&mut self, counts: &[Option<Count>; 3]) -> bool {
        for c in counts.iter().flatten() {
            if self.held.get(c).copied().unwrap_or(0) >= self.limits[c.kind()] {
                return false;
            }
        }
        for c in counts.iter().flatten() {
            *self.held.entry(*c).or_insert(0) += 1;
        }
        true
    }
}

/// A place in a pool, held until its job has run.
pub(crate) struct Place(Holder);

enum Holder {
    Counted(Arc<AtomicUsize>),
    Fair {
        fair: Arc<Mutex<Fair>>,
        /// Taken from the reserve.
        kept: bool,
        /// What it is counted against.
        counts: [Option<Count>; 3],
    },
}

impl Drop for Place {
    fn drop(&mut self) {
        match &self.0 {
            Holder::Counted(queued) => {
                queued.fetch_sub(1, Ordering::AcqRel);
            }
            Holder::Fair { fair, kept, counts } => {
                let mut f = fair.lock().unwrap_or_else(PoisonError::into_inner);
                if *kept {
                    f.kept -= 1;
                } else {
                    f.general -= 1;
                }
                for c in counts.iter().flatten() {
                    if let Some(n) = f.held.get_mut(c) {
                        *n -= 1;
                        if *n == 0 {
                            f.held.remove(c);
                        }
                    }
                }
            }
        }
    }
}

impl Pool {
    /// `threads` threads named `name`, with `places` jobs running or
    /// waiting at once.
    pub(crate) fn new(name: &'static str, threads: usize, places: usize) -> Self {
        Self {
            name,
            threads,
            places,
            queued: Arc::new(AtomicUsize::new(0)),
            fair: None,
            jobs: OnceLock::new(),
        }
    }

    /// A fair pool: no client holds more than a quarter of the places (an
    /// IPv6 /48 half), and a quarter more is kept, on top, for vouched
    /// requests, one per account, a quarter of them per client (a /48 half).
    pub(crate) fn fair(name: &'static str, threads: usize, places: usize) -> Self {
        let quarter = |n: usize| n.div_ceil(4).max(1);
        let half = |n: usize| n.div_ceil(2).max(1);
        let reserve = quarter(places);
        let fair = Fair {
            reserve,
            general: 0,
            kept: 0,
            held: HashMap::new(),
            limits: [
                quarter(places),
                half(places),
                quarter(reserve),
                half(reserve),
                1,
            ],
        };
        Self {
            fair: Some(Arc::new(Mutex::new(fair))),
            ..Self::new(name, threads, places)
        }
    }

    /// A place in a fair pool for a request from `client` (and its /48,
    /// `wide`), kept for `account` when there is one, or `None`: the pool
    /// has no threads, a share is held, or every place it may take is
    /// taken. A vouched request that finds no kept place counts like any
    /// other.
    pub(crate) fn place_for(
        &self,
        client: Option<u128>,
        wide: Option<u128>,
        account: Option<u128>,
    ) -> Option<Place> {
        let Some(fair) = &self.fair else {
            return self.place();
        };
        if self.threads == 0 {
            return None;
        }
        let mut f = fair.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(account) = account {
            let counts = [
                Some(Count::Account(account)),
                client.map(Count::KeptClient),
                wide.map(Count::KeptWide),
            ];
            if f.kept < f.reserve && f.take(&counts) {
                f.kept += 1;
                return Some(Place(Holder::Fair {
                    fair: Arc::clone(fair),
                    kept: true,
                    counts,
                }));
            }
        }
        if f.general >= self.places {
            return None;
        }
        let counts = [client.map(Count::Client), wide.map(Count::Wide), None];
        if !f.take(&counts) {
            return None;
        }
        f.general += 1;
        Some(Place(Holder::Fair {
            fair: Arc::clone(fair),
            kept: false,
            counts,
        }))
    }

    /// Whether the pool has threads to run on.
    pub(crate) fn is_on(&self) -> bool {
        self.threads > 0
    }

    /// A place for one job, or `None` when every place is taken or the pool
    /// has no threads.
    pub(crate) fn place(&self) -> Option<Place> {
        if self.threads == 0 {
            return None;
        }
        if self.fair.is_some() {
            return self.place_for(None, None, None);
        }
        if self.queued.fetch_add(1, Ordering::AcqRel) >= self.places {
            self.queued.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Place(Holder::Counted(Arc::clone(&self.queued))))
    }

    /// Queues `job`; gives it back when no thread could be started.
    pub(crate) fn run(&self, job: Job) -> Result<(), Job> {
        let jobs = self.jobs.get_or_init(|| start(self.name, self.threads));
        match jobs {
            Some(tx) => tx.send(job).map_err(|e| e.0),
            None => Err(job),
        }
    }

    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        self.queued.load(Ordering::Acquire)
    }
}

/// The reader threads of one application.
pub(crate) struct Readers {
    pool: Pool,
    /// Every later part goes to a reader, slow or not (tests).
    always: bool,
}

impl Readers {
    /// `threads` readers; `0` reads every part on the worker.
    pub(crate) fn new(threads: usize) -> Self {
        Self {
            pool: Pool::new("web-net-reader", threads, QUEUE),
            always: false,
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
        if !(slow || self.always) {
            return None;
        }
        self.pool.place()
    }

    /// Queues `job`; gives it back when no reader could be started.
    pub(crate) fn run(&self, job: Job) -> Result<(), Job> {
        self.pool.run(job)
    }
}

/// Starts the threads; `None` when not one could be started.
fn start(name: &'static str, threads: usize) -> Option<Sender<Job>> {
    let (tx, rx) = channel::<Job>();
    let rx = Arc::new(Mutex::new(rx));
    let mut started = 0;
    for _ in 0..threads {
        let rx = Arc::clone(&rx);
        let spawned = std::thread::Builder::new()
            .name(name.into())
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
        // A job that panics drops what it held (a reply's token ends that
        // reply); the thread goes on with the next one.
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
            if readers.pool.queued() == 0 {
                break;
            }
            std::thread::yield_now();
        }
        assert_eq!(readers.pool.queued(), 0);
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
    fn test_a_pool_holds_its_places_and_names_its_threads() {
        let pool = Pool::new("web-net-cpu", 2, 3);
        let held: Vec<Place> = (0..3).map(|_| pool.place().unwrap()).collect();
        assert!(
            pool.place().is_none(),
            "two running and one waiting at most"
        );
        drop(held);
        let place = pool.place().unwrap();
        let (tx, rx) = sync_channel(1);
        let job: Job = Box::new(move || {
            let _place = place;
            tx.send(std::thread::current().name().map(str::to_owned))
                .unwrap();
        });
        assert!(pool.run(job).is_ok());
        assert_eq!(rx.recv().unwrap().as_deref(), Some("web-net-cpu"));
        assert!(Pool::new("web-net-io", 0, 8).place().is_none());
        assert!(!Pool::new("web-net-io", 0, 8).is_on());
    }

    #[test]
    fn test_a_fair_pool_holds_each_client_to_its_share() {
        // 8 places, 2 per client, a /48 4; 2 kept places, 1 per client.
        let pool = Pool::fair("web-net-cpu", 2, 8);
        let a: Vec<Place> = (0..2)
            .map(|_| pool.place_for(Some(1), None, None).unwrap())
            .collect();
        assert!(
            pool.place_for(Some(1), None, None).is_none(),
            "client 1 holds its share"
        );
        let others: Vec<Place> = (2..8)
            .map(|k| pool.place_for(Some(k), None, None).unwrap())
            .collect();
        assert!(
            pool.place_for(Some(9), None, None).is_none(),
            "the open places are taken"
        );
        assert!(pool.place_for(None, None, None).is_none());
        // The kept places: one per account, one per client.
        let kept = pool.place_for(Some(1), None, Some(10)).unwrap();
        assert!(
            pool.place_for(Some(1), None, Some(11)).is_none(),
            "client 1 holds its kept share"
        );
        assert!(
            pool.place_for(Some(2), None, Some(10)).is_none(),
            "account 10 holds its place"
        );
        let kept2 = pool.place_for(Some(2), None, Some(11)).unwrap();
        assert!(
            pool.place_for(Some(3), None, Some(12)).is_none(),
            "both kept places taken"
        );
        drop(a);
        assert!(
            pool.place_for(Some(1), None, None).is_some(),
            "the share comes back"
        );
        drop((others, kept, kept2));
        let f = pool.fair.as_ref().unwrap().lock().unwrap();
        assert_eq!(
            (f.general, f.kept, f.held.len()),
            (0, 0, 0),
            "every place came back"
        );
    }

    #[test]
    fn test_a_wide_network_holds_half_and_a_vouched_request_past_the_reserve_counts_as_any() {
        let pool = Pool::fair("web-net-cpu", 2, 8);
        // Four /64s of one /48 take half the places; a fifth is refused.
        let wide: Vec<Place> = (0..4)
            .map(|k| pool.place_for(Some(100 + k), Some(7), None).unwrap())
            .collect();
        assert!(
            pool.place_for(Some(200), Some(7), None).is_none(),
            "the /48 holds half"
        );
        assert!(pool.place_for(Some(200), Some(8), None).is_some());
        drop(wide);
        // Past its kept share, a vouched client counts like any other.
        let small = Pool::fair("web-net-cpu", 1, 4);
        let kept = small.place_for(Some(1), None, Some(1)).unwrap();
        let open = small.place_for(Some(1), None, Some(2)).unwrap();
        assert!(
            small.place_for(Some(1), None, Some(3)).is_none(),
            "its share of 1 in 4 holds"
        );
        drop((kept, open));
        assert!(
            Pool::fair("web-net-cpu", 0, 4)
                .place_for(None, None, Some(1))
                .is_none()
        );
        let tiny = Pool::fair("web-net-cpu", 1, 1);
        let one = tiny.place_for(Some(1), None, None).unwrap();
        assert!(tiny.place_for(Some(2), None, None).is_none());
        assert!(
            tiny.place_for(Some(2), None, Some(5)).is_some(),
            "one kept place on top"
        );
        drop(one);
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
