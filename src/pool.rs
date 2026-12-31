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
//! A work pool is fair in its places and in its threads.
//!
//! - Places: no client holds more than a quarter of them (an IPv6 /48
//!   half). A quarter more, on top, is kept for requests the gate vouches
//!   for (see `Gate::pool_claim`): one per account, a quarter of those per
//!   client.
//! - Threads: a job starts only while its client runs fewer jobs of its
//!   kind (vouched or not) than threads stand idle to it, and its /48 fewer
//!   than three times that. A job with no client key has no such limit. A
//!   free thread takes the oldest vouched job with room, then the oldest
//!   other job with room; after three vouched starts in a row another job
//!   goes first, if one waits. From four threads up one thread takes only
//!   vouched jobs, once the pool has seen one.
//! - Jobs nobody waits for any more (the client left, the reply deadline
//!   passed) give their places back when they are found: before a refusal
//!   (the whole line at most once per [`REFUSAL_SWEEP`]), at the front of
//!   the line every [`SWEEP`], and anywhere in it every [`FULL_SWEEP`].
//!
//! Readers: only a reply whose last read was slow ([`SLOW`] or more) sends
//! its next part to a reader. A read from the page cache takes
//! microseconds, less than the hand-off to another thread and back, so fast
//! sources stay on the worker. Each read is timed, so a reply moves back to
//! the worker once its reads are fast again.

use std::collections::{HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// A read that takes this long sends the reply's next part to a reader.
pub(crate) const SLOW: Duration = Duration::from_millis(1);

/// How often a work pool's line is looked over, while jobs wait, for jobs
/// nobody waits for any more. The oldest are looked at each time, all of
/// them every [`FULL_SWEEP`].
pub(crate) const SWEEP: Duration = Duration::from_millis(10);
const FULL_SWEEP: Duration = Duration::from_secs(1);

/// The shortest time between two looks over the whole line before a
/// refusal, so many refusals in a row cannot make them dear.
const REFUSAL_SWEEP: Duration = Duration::from_millis(1);

/// Drops jobs nobody waits for any more, each on its own: one whose drop
/// panics (a gate's identity, say) costs no thread and skips no other.
fn drop_quietly(dead: impl IntoIterator<Item = Waiting>) {
    for w in dead {
        let _ = catch_unwind(AssertUnwindSafe(move || drop(w)));
    }
}

/// Vouched starts in a row before another waiting job goes first.
const VOUCHED_RUN: u32 = 3;

/// Times `read`: its result, and whether it was slow.
pub(crate) fn timed<T>(read: impl FnOnce() -> T) -> (T, bool) {
    let start = Instant::now();
    let out = read();
    (out, start.elapsed() >= SLOW)
}

/// One job for a reader thread.
pub(crate) type Job = Box<dyn FnOnce() + Send>;

/// The most parts waiting for a reader at once, per application.
const QUEUE: usize = 1024;

/// A bounded pool of threads that takes jobs in turn (the readers).
pub(crate) struct Pool {
    name: &'static str,
    threads: usize,
    /// Running and waiting jobs together.
    places: usize,
    queued: Arc<AtomicUsize>,
    /// The queue, made with the first job; `None` when no thread started.
    jobs: OnceLock<Option<Sender<Job>>>,
}

/// A client, as a claim names it.
pub(crate) type ClientKey = (crate::gate::Space, u128);

/// What a place is counted against.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Count {
    /// A client, and an IPv6 client's /48, in the pool's own places.
    Client(ClientKey),
    Wide(u128),
    /// The same in the kept places, and the account a place is kept for.
    KeptClient(ClientKey),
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

/// What a running job is counted against: vouched jobs apart from the
/// rest, as their places are, so neither kind holds the other back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Run {
    Client(ClientKey),
    Wide(u128),
    KeptClient(ClientKey),
    KeptWide(u128),
}

/// Who a place in a work pool belongs to.
#[derive(Clone, Copy, Debug)]
struct Claim {
    client: Option<ClientKey>,
    wide: Option<u128>,
    /// The account of a kept place, which waits in the vouched line; `None`
    /// for the pool's own places.
    kept: Option<u128>,
}

impl Claim {
    fn is_kept(&self) -> bool {
        self.kept.is_some()
    }

    /// What its place is counted against.
    fn counts(&self) -> [Option<Count>; 3] {
        match self.kept {
            Some(account) => [
                Some(Count::Account(account)),
                self.client.map(Count::KeptClient),
                self.wide.map(Count::KeptWide),
            ],
            None => [
                self.client.map(Count::Client),
                self.wide.map(Count::Wide),
                None,
            ],
        }
    }

    fn runs(&self) -> [Option<Run>; 2] {
        if self.is_kept() {
            [
                self.client.map(Run::KeptClient),
                self.wide.map(Run::KeptWide),
            ]
        } else {
            [self.client.map(Run::Client), self.wide.map(Run::Wide)]
        }
    }
}

/// A place in a pool, held until its job has run.
pub(crate) struct Place(Holder);

enum Holder {
    Counted(Arc<AtomicUsize>),
    Fair {
        shared: Arc<Shared>,
        claim: Claim,
    },
    /// Given back already.
    Returned,
}

impl Place {
    fn claim(&self) -> Option<Claim> {
        match &self.0 {
            Holder::Counted(_) | Holder::Returned => None,
            Holder::Fair { claim, .. } => Some(*claim),
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        match &self.0 {
            Holder::Counted(queued) => {
                queued.fetch_sub(1, Ordering::AcqRel);
            }
            Holder::Fair { shared, claim } => shared.lock().give_back(claim),
            Holder::Returned => {}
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
            jobs: OnceLock::new(),
        }
    }

    /// A place for one job, or `None` when every place is taken or the pool
    /// has no threads.
    pub(crate) fn place(&self) -> Option<Place> {
        if self.threads == 0 {
            return None;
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

/// A job waiting in a work pool.
pub(crate) trait Task: Send {
    /// Whether nobody waits for its answer any more.
    fn is_gone(&self) -> bool;
    /// Runs it. Dropping `held` gives back its place and its share of the
    /// threads, before the answer leaves.
    fn run(self: Box<Self>, held: Held);
}

/// A running job's place and share of the threads, given back together
/// on drop.
pub(crate) struct Held {
    place: Place,
    /// Not for a job run on the caller's thread.
    running: Option<Arc<Shared>>,
}

impl Held {
    fn new(place: Place, running: Option<Arc<Shared>>) -> Self {
        #[cfg(test)]
        HELD_HERE.with(|n| n.set(n.get() + 1));
        Self { place, running }
    }

    /// For a job run on the caller's thread: only the place.
    pub(crate) fn inline(place: Place) -> Self {
        Self::new(place, None)
    }
}

#[cfg(test)]
thread_local! {
    /// Places this thread holds for running jobs (tests).
    static HELD_HERE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Replies handed over by a thread that still held its job's place (tests):
/// the place goes back before the answer leaves.
#[cfg(test)]
pub(crate) static HANDED_OVER_HOLDING: AtomicUsize = AtomicUsize::new(0);

/// Notes a reply handed over while this thread holds a job's place (tests).
#[cfg(test)]
pub(crate) fn note_hand_over() {
    if HELD_HERE.with(std::cell::Cell::get) > 0 {
        HANDED_OVER_HOLDING.fetch_add(1, Ordering::SeqCst);
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        #[cfg(test)]
        HELD_HERE.with(|n| n.set(n.get().saturating_sub(1)));
        let Some(shared) = self.running.take() else {
            return;
        };
        let Holder::Fair { claim, .. } = std::mem::replace(&mut self.place.0, Holder::Returned)
        else {
            return;
        };
        let mut state = shared.lock();
        state.give_back(&claim);
        state.finish(&claim);
        let wake = state.sleeping > 0 && !state.is_empty();
        drop(state);
        if wake {
            shared.bell.notify_one();
        }
    }
}

struct Waiting {
    task: Box<dyn Task>,
    place: Place,
}

/// A fair work pool: places and threads shared out by client (see the
/// module docs).
pub(crate) struct Work {
    name: &'static str,
    threads: usize,
    shared: Arc<Shared>,
    pub(crate) started: OnceLock<bool>,
}

struct Shared {
    state: Mutex<State>,
    /// Wakes a free thread.
    bell: Condvar,
    /// Wakes the thread that looks the line over.
    sweeper: Condvar,
    /// Locks taken, and how many had to wait (tests).
    #[cfg(test)]
    locks: AtomicUsize,
    #[cfg(test)]
    contended: AtomicUsize,
    #[cfg(test)]
    waited_ns: std::sync::atomic::AtomicU64,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        #[cfg(test)]
        {
            self.locks.fetch_add(1, Ordering::Relaxed);
            match self.state.try_lock() {
                Ok(state) => state,
                Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    self.contended.fetch_add(1, Ordering::Relaxed);
                    let start = Instant::now();
                    let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                    let ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
                    self.waited_ns.fetch_add(ns, Ordering::Relaxed);
                    state
                }
            }
        }
        #[cfg(not(test))]
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A work pool's places, its line and its running jobs, under one lock.
struct State {
    places: usize,
    /// Places on top of the pool's, only for requests the gate vouches for.
    reserve: usize,
    /// Places taken outside the reserve, and inside it.
    general: usize,
    kept: usize,
    /// Places held per counted thing; an entry leaves with its last place.
    held: HashMap<Count, usize>,
    /// The most places one of each kind may hold.
    limits: [usize; 5],
    /// Waiting jobs, oldest first: those in kept places, and the rest.
    vouched: VecDeque<Waiting>,
    open: VecDeque<Waiting>,
    /// Running jobs per client and per /48; an entry leaves with its last.
    running: HashMap<Run, usize>,
    /// Running jobs, and those of them from the open line.
    busy: usize,
    busy_open: usize,
    /// Threads that run jobs, and those of them waiting for one.
    threads: usize,
    sleeping: usize,
    /// Vouched starts in a row.
    streak: u32,
    /// A vouched request came: from four threads up one is kept for them.
    vouched_seen: bool,
    stop: bool,
    /// When the whole line was last looked over by the sweeper, and before
    /// a refusal, with how long that took.
    swept: Instant,
    refusal_swept: Option<Instant>,
    refusal_sweep: Duration,
}

impl State {
    /// Counts a place against each of `counts`, if none holds its limit.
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

    fn give_back(&mut self, claim: &Claim) {
        if claim.is_kept() {
            self.kept -= 1;
        } else {
            self.general -= 1;
        }
        for c in claim.counts().iter().flatten() {
            if let Some(n) = self.held.get_mut(c) {
                *n -= 1;
                if *n == 0 {
                    self.held.remove(c);
                }
            }
        }
    }

    /// A place for a request from `client` (and its /48, `wide`), kept for
    /// `account` when there is one and a kept place is free.
    fn admit(
        &mut self,
        client: Option<ClientKey>,
        wide: Option<u128>,
        account: Option<u128>,
    ) -> Option<Claim> {
        if let Some(account) = account {
            self.vouched_seen = true;
            let claim = Claim {
                client,
                wide,
                kept: Some(account),
            };
            if self.kept < self.reserve && self.take(&claim.counts()) {
                self.kept += 1;
                return Some(claim);
            }
        }
        if self.general >= self.places {
            return None;
        }
        let claim = Claim {
            client,
            wide,
            kept: None,
        };
        if !self.take(&claim.counts()) {
            return None;
        }
        self.general += 1;
        Some(claim)
    }

    fn is_empty(&self) -> bool {
        self.vouched.is_empty() && self.open.is_empty()
    }

    fn runs(&self, run: Run) -> usize {
        self.running.get(&run).copied().unwrap_or(0)
    }

    /// Whether a job may start with `idle` threads free to it: its client
    /// runs fewer jobs of its kind than that, and its /48 fewer than three
    /// times that. A job with no client key has no such limit.
    fn has_room(&self, w: &Waiting, idle: usize) -> bool {
        let Some(claim) = w.place.claim() else {
            return true;
        };
        let [client, wide] = claim.runs();
        client.is_none_or(|r| self.runs(r) < idle)
            && wide.is_none_or(|r| self.runs(r) < idle.saturating_mul(3))
    }

    /// The next job for a free thread, if one may start; jobs found gone on
    /// the way go to `dead`, to be dropped without the lock.
    ///
    /// The oldest vouched job with room goes first, then the oldest other
    /// job with room; after three vouched starts in a row the other goes
    /// first. A vouched job may take any idle thread; another job only the
    /// threads open to everyone, all but one from four threads up once the
    /// pool has seen a vouched request.
    fn pick(&mut self, dead: &mut Vec<Waiting>) -> Option<Waiting> {
        let threads = self.threads;
        let open = threads - usize::from(threads >= 4 && self.vouched_seen);
        loop {
            let idle = threads.saturating_sub(self.busy);
            if idle == 0 {
                return None;
            }
            let idle_open = open.saturating_sub(self.busy_open).min(idle);
            let vouched = self.vouched.iter().position(|w| self.has_room(w, idle));
            let other = if idle_open > 0 {
                self.open.iter().position(|w| self.has_room(w, idle_open))
            } else {
                None
            };
            let (from_vouched, at) = match (vouched, other) {
                (Some(_), Some(o)) if self.streak >= VOUCHED_RUN => (false, o),
                (Some(v), _) => (true, v),
                (None, Some(o)) => (false, o),
                (None, None) => return None,
            };
            let line = if from_vouched {
                &mut self.vouched
            } else {
                &mut self.open
            };
            let w = line.remove(at)?;
            if w.task.is_gone() {
                dead.push(self.retire(w));
                continue;
            }
            if let Some(claim) = w.place.claim() {
                for run in claim.runs().into_iter().flatten() {
                    *self.running.entry(run).or_insert(0) += 1;
                }
            }
            self.busy += 1;
            if from_vouched {
                self.streak = self.streak.saturating_add(1);
            } else {
                self.busy_open += 1;
                self.streak = 0;
            }
            return Some(w);
        }
    }

    fn finish(&mut self, claim: &Claim) {
        for run in claim.runs().into_iter().flatten() {
            if let Some(n) = self.running.get_mut(&run) {
                *n -= 1;
                if *n == 0 {
                    self.running.remove(&run);
                }
            }
        }
        self.busy -= 1;
        if !claim.is_kept() {
            self.busy_open -= 1;
        }
    }

    /// Takes out the jobs nobody waits for any more: the oldest of each
    /// line, or with `all` every one.
    /// Gives the place of a job nobody waits for back now, under the lock
    /// that took it off the line.
    fn retire(&mut self, mut w: Waiting) -> Waiting {
        if let Holder::Fair { claim, .. } = &w.place.0 {
            let claim = *claim;
            self.give_back(&claim);
            w.place.0 = Holder::Returned;
        }
        w
    }

    /// Takes jobs nobody waits for off the line, the front or all of it,
    /// with their places given back: a refusal never sees neither the job
    /// nor its place.
    fn sweep(&mut self, all: bool) -> Vec<Waiting> {
        let mut dead = Vec::new();
        for line in [&mut self.vouched, &mut self.open] {
            while line.front().is_some_and(|w| w.task.is_gone()) {
                dead.extend(line.pop_front());
            }
            if all {
                for _ in 0..line.len() {
                    if let Some(w) = line.pop_front() {
                        if w.task.is_gone() {
                            dead.push(w);
                        } else {
                            line.push_back(w);
                        }
                    }
                }
            }
        }
        dead.into_iter().map(|w| self.retire(w)).collect()
    }
}

impl Work {
    /// `threads` threads named `name`, `places` jobs running or waiting at
    /// once, and a quarter more kept for vouched requests.
    pub(crate) fn new(name: &'static str, threads: usize, places: usize) -> Self {
        let quarter = |n: usize| n.div_ceil(4).max(1);
        let half = |n: usize| n.div_ceil(2).max(1);
        let reserve = quarter(places);
        let state = State {
            places,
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
            vouched: VecDeque::new(),
            open: VecDeque::new(),
            running: HashMap::new(),
            busy: 0,
            busy_open: 0,
            threads,
            sleeping: 0,
            streak: 0,
            vouched_seen: false,
            stop: false,
            swept: Instant::now(),
            refusal_swept: None,
            refusal_sweep: Duration::ZERO,
        };
        Self {
            name,
            threads,
            shared: Arc::new(Shared {
                state: Mutex::new(state),
                bell: Condvar::new(),
                sweeper: Condvar::new(),
                #[cfg(test)]
                locks: AtomicUsize::new(0),
                #[cfg(test)]
                contended: AtomicUsize::new(0),
                #[cfg(test)]
                waited_ns: std::sync::atomic::AtomicU64::new(0),
            }),
            started: OnceLock::new(),
        }
    }

    /// Whether the pool has threads to run on.
    pub(crate) fn is_on(&self) -> bool {
        self.threads > 0
    }

    /// A place for a request from `client` (and its /48, `wide`), kept for
    /// `account` when there is one, or `None`: the pool has no threads, a
    /// share is held, or every place it may take is taken. A vouched request
    /// that finds no kept place counts like any other.
    pub(crate) fn place_for(
        &self,
        client: Option<ClientKey>,
        wide: Option<u128>,
        account: Option<u128>,
    ) -> Option<Place> {
        if self.threads == 0 {
            return None;
        }
        let mut state = self.shared.lock();
        if let Some(claim) = state.admit(client, wide, account) {
            return Some(self.place(claim));
        }
        // Before a refusal, jobs nobody waits for any more give their places
        // back: the whole line at most once per REFUSAL_SWEEP (less often
        // when looking takes longer than a quarter of that), the oldest
        // otherwise.
        let now = Instant::now();
        let all = state
            .refusal_swept
            .is_none_or(|at| now.duration_since(at) >= REFUSAL_SWEEP.max(state.refusal_sweep * 4));
        let dead = state.sweep(all);
        if all {
            state.refusal_swept = Some(now);
            state.refusal_sweep = now.elapsed();
        }
        let claim = state.admit(client, wide, account);
        drop(state);
        drop_quietly(dead);
        Some(self.place(claim?))
    }

    fn place(&self, claim: Claim) -> Place {
        Place(Holder::Fair {
            shared: Arc::clone(&self.shared),
            claim,
        })
    }

    /// Puts `task` in the line, or runs it here when not one thread could
    /// be started.
    pub(crate) fn run(&self, place: Place, task: Box<dyn Task>) {
        if !*self.started.get_or_init(|| self.start()) {
            task.run(Held::inline(place));
            return;
        }
        let kept = place.claim().is_some_and(|c| c.is_kept());
        let mut state = self.shared.lock();
        let was_empty = state.is_empty();
        let w = Waiting { task, place };
        if kept {
            state.vouched.push_back(w);
        } else {
            state.open.push_back(w);
        }
        let wake = state.sleeping > 0;
        drop(state);
        if wake {
            self.shared.bell.notify_one();
        }
        if was_empty {
            self.shared.sweeper.notify_one();
        }
    }

    /// Starts the threads; `false` when not one could be started.
    fn start(&self) -> bool {
        let mut started = 0;
        for _ in 0..self.threads {
            let shared = Arc::clone(&self.shared);
            let spawned = std::thread::Builder::new()
                .name(self.name.into())
                .spawn(move || work(&shared));
            if spawned.is_ok() {
                started += 1;
            }
        }
        if started == 0 {
            return false;
        }
        self.shared.lock().threads = started;
        // Without it the line is still looked over before each refusal.
        let shared = Arc::clone(&self.shared);
        let _ = std::thread::Builder::new()
            .name(self.name.into())
            .spawn(move || sweep(&shared));
        true
    }

    /// Places taken outside the reserve and inside it, counted things,
    /// waiting jobs and running jobs (tests).
    #[cfg(test)]
    pub(crate) fn counts(&self) -> (usize, usize, usize, usize, usize) {
        let s = self.shared.lock();
        (
            s.general,
            s.kept,
            s.held.len(),
            s.vouched.len() + s.open.len(),
            s.busy,
        )
    }

    #[cfg(test)]
    pub(crate) fn held_capacity(&self) -> usize {
        self.shared.lock().held.capacity()
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.stop = true;
        let rest = (
            std::mem::take(&mut state.vouched),
            std::mem::take(&mut state.open),
        );
        drop(state);
        self.shared.bell.notify_all();
        self.shared.sweeper.notify_all();
        drop_quietly(rest.0);
        drop_quietly(rest.1);
    }
}

/// A work pool thread: runs jobs from the line until the pool is dropped.
fn work(shared: &Arc<Shared>) {
    let mut state = shared.lock();
    loop {
        if state.stop {
            return;
        }
        let mut dead = Vec::new();
        let picked = state.pick(&mut dead);
        if picked.is_none() && dead.is_empty() {
            state.sleeping += 1;
            state = shared
                .bell
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
            state.sleeping -= 1;
            continue;
        }
        if picked.is_some() && state.sleeping > 0 && state.busy < state.threads && !state.is_empty()
        {
            // Another job may be able to start too: one finish can make room
            // for two (test_both_jobs_a_finish_frees_start_while_its_thread_hands_over).
            shared.bell.notify_one();
        }
        drop(state);
        drop_quietly(dead);
        if let Some(Waiting { task, place }) = picked {
            let held = Held::new(place, Some(Arc::clone(shared)));
            // A job that panics drops what it held (its reply's token ends
            // that reply); the thread goes on with the next one.
            let _ = catch_unwind(AssertUnwindSafe(move || task.run(held)));
        }
        state = shared.lock();
    }
}

/// Looks the line over while jobs wait, until the pool is dropped.
fn sweep(shared: &Arc<Shared>) {
    let mut state = shared.lock();
    loop {
        if state.stop {
            return;
        }
        if state.is_empty() {
            state = shared
                .sweeper
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
            continue;
        }
        state = shared
            .sweeper
            .wait_timeout(state, SWEEP)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
        if state.stop {
            return;
        }
        let all = state.swept.elapsed() >= FULL_SWEEP;
        if all {
            state.swept = Instant::now();
        }
        let dead = state.sweep(all);
        if !dead.is_empty() {
            drop(state);
            drop_quietly(dead);
            state = shared.lock();
        }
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
            .spawn(move || read(&rx));
        if spawned.is_ok() {
            started += 1;
        }
    }
    (started > 0).then_some(tx)
}

/// A reader thread: runs jobs until the application is dropped.
fn read(rx: &Mutex<Receiver<Job>>) {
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
    /// A program key, for the tests.
    fn k(n: u128) -> ClientKey {
        (crate::gate::Space::Key, n)
    }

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
        assert!(!Work::new("web-net-io", 0, 8).is_on());
    }

    #[test]
    fn test_a_fair_pool_holds_each_client_to_its_share() {
        // 8 places, 2 per client, a /48 4; 2 kept places, 1 per client.
        let pool = Work::new("web-net-cpu", 2, 8);
        let a: Vec<Place> = (0..2)
            .map(|_| pool.place_for(Some(k(1)), None, None).unwrap())
            .collect();
        assert!(
            pool.place_for(Some(k(1)), None, None).is_none(),
            "client 1 holds its share"
        );
        let others: Vec<Place> = (2..8)
            .map(|n| pool.place_for(Some(k(n)), None, None).unwrap())
            .collect();
        assert!(
            pool.place_for(Some(k(9)), None, None).is_none(),
            "the open places are taken"
        );
        assert!(pool.place_for(None, None, None).is_none());
        // The kept places: one per account, one per client.
        let kept = pool.place_for(Some(k(1)), None, Some(10)).unwrap();
        assert!(
            pool.place_for(Some(k(1)), None, Some(11)).is_none(),
            "client 1 holds its kept share"
        );
        assert!(
            pool.place_for(Some(k(2)), None, Some(10)).is_none(),
            "account 10 holds its place"
        );
        let kept2 = pool.place_for(Some(k(2)), None, Some(11)).unwrap();
        assert!(
            pool.place_for(Some(k(3)), None, Some(12)).is_none(),
            "both kept places taken"
        );
        drop(a);
        assert!(
            pool.place_for(Some(k(1)), None, None).is_some(),
            "the share comes back"
        );
        drop((others, kept, kept2));
        assert_eq!(pool.counts(), (0, 0, 0, 0, 0), "every place came back");
    }

    #[test]
    fn test_a_wide_network_holds_half_and_a_vouched_request_past_the_reserve_counts_as_any() {
        let pool = Work::new("web-net-cpu", 2, 8);
        // Four /64s of one /48 take half the places; a fifth is refused.
        let wide: Vec<Place> = (0..4)
            .map(|n| pool.place_for(Some(k(100 + n)), Some(7), None).unwrap())
            .collect();
        assert!(
            pool.place_for(Some(k(200)), Some(7), None).is_none(),
            "the /48 holds half"
        );
        assert!(pool.place_for(Some(k(200)), Some(8), None).is_some());
        drop(wide);
        // Past its kept share, a vouched client counts like any other.
        let small = Work::new("web-net-cpu", 1, 4);
        let kept = small.place_for(Some(k(1)), None, Some(1)).unwrap();
        let open = small.place_for(Some(k(1)), None, Some(2)).unwrap();
        assert!(
            small.place_for(Some(k(1)), None, Some(3)).is_none(),
            "its share of 1 in 4 holds"
        );
        drop((kept, open));
        assert!(
            Work::new("web-net-cpu", 0, 4)
                .place_for(None, None, Some(1))
                .is_none()
        );
        let tiny = Work::new("web-net-cpu", 1, 1);
        let one = tiny.place_for(Some(k(1)), None, None).unwrap();
        assert!(tiny.place_for(Some(k(2)), None, None).is_none());
        assert!(
            tiny.place_for(Some(k(2)), None, Some(5)).is_some(),
            "one kept place on top"
        );
        drop(one);
    }

    /// A job for the line: waits for its gate, can be marked gone, and
    /// notes that it ran and that it was dropped, each at most once.
    struct Probe {
        name: u32,
        gone: Arc<std::sync::atomic::AtomicBool>,
        log: Arc<Log>,
    }

    #[derive(Default)]
    struct Log {
        started: Mutex<Vec<u32>>,
        open: Mutex<bool>,
        bell: std::sync::Condvar,
        dropped: Mutex<Vec<u32>>,
    }

    impl Log {
        fn release(&self) {
            *self.open.lock().unwrap() = true;
            self.bell.notify_all();
        }
        fn started(&self) -> Vec<u32> {
            self.started.lock().unwrap().clone()
        }
    }

    impl Task for Probe {
        fn is_gone(&self) -> bool {
            self.gone.load(Ordering::SeqCst)
        }
        fn run(self: Box<Self>, held: Held) {
            self.log.started.lock().unwrap().push(self.name);
            let open = self.log.open.lock().unwrap();
            let _open = self
                .log
                .bell
                .wait_timeout_while(open, Duration::from_secs(20), |o| !*o)
                .unwrap();
            drop(held);
        }
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            let mut d = self.log.dropped.lock().unwrap();
            assert!(!d.contains(&self.name), "job {} dropped twice", self.name);
            d.push(self.name);
        }
    }

    fn until(what: &str, mut f: impl FnMut() -> bool) {
        let start = Instant::now();
        while !f() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "waited for {what}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Queues job `name` from `client` (kept for `account`, if any).
    fn send(
        work: &Work,
        log: &Arc<Log>,
        name: u32,
        client: u128,
        account: Option<u128>,
    ) -> Arc<std::sync::atomic::AtomicBool> {
        let gone = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let place = work
            .place_for(Some(k(client)), None, account)
            .expect("a place");
        let probe = Probe {
            name,
            gone: Arc::clone(&gone),
            log: Arc::clone(log),
        };
        work.run(place, Box::new(probe));
        gone
    }

    fn running(work: &Work) -> usize {
        work.counts().4
    }

    #[test]
    fn test_five_busy_clients_fill_sixteen_threads_eight_four_two_one_one() {
        // A job starts only while its client runs fewer jobs than threads
        // stand idle: one client alone takes 8 of 16, the next 4, then 2,
        // 1 and 1.
        let work = Work::new("web-net-io", 16, 400);
        let log = Arc::new(Log::default());
        let mut name = 0;
        let mut total = 0;
        for (client, takes) in [(1u128, 8usize), (2, 4), (3, 2), (4, 1), (5, 1)] {
            for _ in 0..12 {
                send(&work, &log, name, client, None);
                name += 1;
            }
            total += takes;
            until("the client's turn", || running(&work) == total);
            std::thread::sleep(Duration::from_millis(30));
            assert_eq!(running(&work), total, "client {client} takes {takes}");
        }
        assert_eq!(total, 16);
        log.release();
        until("all done", || work.counts() == (0, 0, 0, 0, 0));
        assert_eq!(log.started().len(), 60);
    }

    #[test]
    fn test_a_job_with_no_client_key_has_no_limit() {
        // A program's own client behind no key: every thread, as many as
        // it asks for.
        let work = Work::new("web-net-io", 16, 64);
        let log = Arc::new(Log::default());
        for n in 0..20 {
            let place = work.place_for(None, None, None).expect("a place");
            let probe = Probe {
                name: n,
                gone: Arc::default(),
                log: Arc::clone(&log),
            };
            work.run(place, Box::new(probe));
        }
        until("16 running", || running(&work) == 16);
        log.release();
        until("all done", || work.counts() == (0, 0, 0, 0, 0));
        assert_eq!(log.started().len(), 20);
    }

    #[test]
    fn test_with_a_vouched_request_seen_one_thread_is_kept_for_them() {
        let work = Work::new("web-net-io", 4, 40);
        let log = Arc::new(Log::default());
        // A vouched request, run and finished, keeps a thread from then on.
        send(&work, &log, 0, 50, Some(50));
        until("it ran", || log.started() == [0]);
        // Before it is let through, open jobs from many clients fill the
        // three other threads; the kept one stays free.
        for n in 1..=8 {
            send(&work, &log, n, u128::from(n), None);
        }
        until("4 running", || running(&work) == 4);
        let open = Arc::clone(&log);
        open.release();
        until("all done", || work.counts() == (0, 0, 0, 0, 0));
        // Now with the threads held by open jobs: a vouched one still starts.
        let log = Arc::new(Log::default());
        for n in 1..=8 {
            send(&work, &log, n, u128::from(n), None);
        }
        until("3 running", || running(&work) == 3);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(running(&work), 3, "the fourth thread is kept");
        send(&work, &log, 99, 99, Some(99));
        until("the vouched job runs", || log.started().contains(&99));
        log.release();
        until("all done", || work.counts() == (0, 0, 0, 0, 0));
    }

    #[test]
    fn test_vouched_jobs_go_first_and_others_get_every_fourth_turn() {
        let work = Work::new("web-net-cpu", 1, 20);
        let log = Arc::new(Log::default());
        send(&work, &log, 0, 1000, None);
        until("the first runs", || log.started() == [0]);
        for n in 1..=3 {
            send(&work, &log, n, u128::from(n), None);
        }
        for n in 11..=15 {
            send(&work, &log, n, u128::from(n), Some(u128::from(n)));
        }
        log.release();
        until("all done", || work.counts() == (0, 0, 0, 0, 0));
        assert_eq!(log.started(), [0, 11, 12, 13, 1, 14, 15, 2, 3]);
    }

    #[test]
    fn test_jobs_nobody_waits_for_leave_the_line_and_never_run() {
        let work = Work::new("web-net-io", 1, 8);
        let log = Arc::new(Log::default());
        send(&work, &log, 0, 1, None);
        until("the first runs", || log.started() == [0]);
        let gone: Vec<_> = (1..=5)
            .map(|n| send(&work, &log, n, u128::from(n) + 1, None))
            .collect();
        for g in &gone[..3] {
            g.store(true, Ordering::SeqCst);
        }
        // The line is looked over without a new request or a free thread.
        until("three places back", || work.counts().0 == 3);
        assert_eq!(work.counts().3, 2, "two still wait");
        log.release();
        until("all done", || work.counts() == (0, 0, 0, 0, 0));
        let mut ran = log.started();
        ran.sort_unstable();
        assert_eq!(ran, [0, 4, 5]);
        let mut dropped = log.dropped.lock().unwrap().clone();
        dropped.sort_unstable();
        assert_eq!(dropped, [0, 1, 2, 3, 4, 5], "each dropped once");
    }

    #[test]
    fn test_drops_sweeps_and_a_stop_together_give_each_place_back_once() {
        for round in 0..20 {
            let work = Work::new("web-net-io", 2, 64);
            let shared = Arc::clone(&work.shared);
            let log = Arc::new(Log::default());
            let mut gone = Vec::new();
            for n in 0..40 {
                gone.push(send(&work, &log, n, u128::from(n % 9), None));
            }
            let work = Arc::new(work);
            let asking = {
                let work = Arc::clone(&work);
                std::thread::spawn(move || {
                    // Refusals look the line over.
                    for _ in 0..200 {
                        drop(work.place_for(Some(k(5)), None, None));
                    }
                })
            };
            for (i, g) in gone.iter().enumerate() {
                if (i + round) % 2 == 0 {
                    g.store(true, Ordering::SeqCst);
                }
            }
            if round % 3 == 0 {
                log.release();
            }
            asking.join().unwrap();
            // The stop: the last owner drops the pool while jobs still wait.
            drop(work);
            log.release();
            until("every job dropped", || {
                log.dropped.lock().unwrap().len() == 40
            });
            until("every place back", || {
                let s = shared.lock();
                (s.general, s.kept, s.held.len(), s.busy) == (0, 0, 0, 0)
            });
            for n in log.started() {
                assert!(
                    (n as usize + round) % 2 != 0 || round % 3 == 0 || n < 2,
                    "round {round}: job {n} was gone but ran"
                );
            }
        }
    }

    /// A job that does nothing but give back what it holds.
    struct Nothing(Arc<AtomicUsize>);

    impl Task for Nothing {
        fn is_gone(&self) -> bool {
            false
        }
        fn run(self: Box<Self>, held: Held) {
            drop(held);
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Queues `jobs` jobs from four callers, each job from a client of its
    /// own, waiting for a place when the pool is full; returns when all ran.
    fn fill_with_jobs(work: &Arc<Work>, jobs: usize) {
        let done = Arc::new(AtomicUsize::new(0));
        let callers: Vec<_> = (0..4u128)
            .map(|c| {
                let work = Arc::clone(work);
                let done = Arc::clone(&done);
                std::thread::spawn(move || {
                    for n in 0..(jobs / 4) as u128 {
                        let place = loop {
                            match work.place_for(Some(k((c << 64) | n)), None, None) {
                                Some(place) => break place,
                                None => std::thread::yield_now(),
                            }
                        };
                        work.run(place, Box::new(Nothing(Arc::clone(&done))));
                    }
                })
            })
            .collect();
        for c in callers {
            c.join().unwrap();
        }
        until("all ran", || done.load(Ordering::SeqCst) == jobs / 4 * 4);
    }

    #[test]
    fn test_a_job_takes_few_turns_of_the_line_lock() {
        // Taking a place, joining the line, starting and giving back: four
        // turns of the lock per job, and a few for the sweeper and threads
        // that find nothing to do.
        let work = Arc::new(Work::new("web-net-io", 16, 4_000));
        fill_with_jobs(&work, 4_000);
        let locks = work.shared.locks.load(Ordering::Relaxed);
        eprintln!("{locks} turns of the line lock for 4,000 jobs");
        assert!(
            locks <= 4_000 * 5,
            "{locks} turns of the lock for 4,000 jobs"
        );
    }

    /// The most jobs a second the line passes on 16 threads, with jobs that
    /// do nothing. A measurement, run by hand in a release build:
    /// `cargo test --release --lib measure_the_line -- --ignored --nocapture`
    #[test]
    #[ignore = "a measurement, run by hand in a release build"]
    fn measure_the_line() {
        for _ in 0..3 {
            let work = Arc::new(Work::new("web-net-io", 16, 65_536));
            let jobs = 1_000_000;
            let start = Instant::now();
            fill_with_jobs(&work, jobs);
            let took = start.elapsed();
            let locks = work.shared.locks.load(Ordering::Relaxed);
            let waited = work.shared.contended.load(Ordering::Relaxed);
            eprintln!(
                "{jobs} jobs in {took:?}: {:.0} a second, {:.2} locks a job, {:.0}% waited",
                jobs as f64 / took.as_secs_f64(),
                locks as f64 / jobs as f64,
                100.0 * waited as f64 / locks as f64
            );
        }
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

#[cfg(test)]
#[path = "pool_steps.rs"]
mod steps;
