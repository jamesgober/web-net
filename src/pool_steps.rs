//! The work pool's line step by step: the rule against a model written from
//! the docs' words, the numbers the docs give, the locks and the sweeper with
//! real threads, and jobs nobody waits for any more.
#![allow(clippy::unwrap_used)]
use super::*;
use crate::gate::Space;
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

const MS: Duration = Duration::from_millis(1);

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(12), "waited for {what}");
        std::thread::sleep(MS);
    }
}
fn key(n: u128) -> ClientKey {
    (Space::Address, n)
}

/// A step-by-step pool with no threads: the state machine alone.
struct Sim {
    work: Work,
    waiting: Vec<Card>,
    running: Vec<Card>,
    starts: u64,
    next: u32,
    /// The id of the job last taken out, noted by its drop.
    last: Arc<AtomicUsize>,
}
#[derive(Clone, Copy, Debug)]
struct Card {
    id: u32,
    claim: Claim,
    /// Starts seen when it joined the line.
    at: u64,
}
struct Tag(u32, Arc<AtomicBool>, Arc<AtomicUsize>);
impl Task for Tag {
    fn is_gone(&self) -> bool {
        self.1.load(SeqCst)
    }
    fn run(self: Box<Self>, _: Held) {}
}
impl Drop for Tag {
    fn drop(&mut self) {
        self.2.store(self.0 as usize, SeqCst);
    }
}
impl Sim {
    fn new(threads: usize, places: usize) -> Self {
        Sim {
            work: Work::new("sim", threads, places),
            waiting: vec![],
            running: vec![],
            starts: 0,
            next: 0,
            last: Arc::default(),
        }
    }
    /// A request joins; `None` when it is refused.
    fn ask(
        &mut self,
        client: Option<u128>,
        wide: Option<u128>,
        account: Option<u128>,
    ) -> Option<u32> {
        let place = self.work.place_for(client.map(key), wide, account)?;
        let claim = place.claim().unwrap();
        self.next += 1;
        let id = self.next;
        let w = Waiting {
            task: Box::new(Tag(id, Arc::default(), Arc::clone(&self.last))),
            place,
        };
        let mut s = self.work.shared.lock();
        if claim.is_kept() {
            s.vouched.push_back(w)
        } else {
            s.open.push_back(w)
        }
        drop(s);
        self.waiting.push(Card {
            id,
            claim,
            at: self.starts,
        });
        Some(id)
    }
    /// One free thread looks: the job it starts.
    fn start(&mut self) -> Option<Card> {
        let mut dead = vec![];
        let picked = self.work.shared.lock().pick(&mut dead);
        assert!(dead.is_empty());
        let Waiting { task, place } = picked?;
        std::mem::forget(place); // given back in `end`
        drop(task);
        let id = self.last.load(SeqCst) as u32;
        let at = self.waiting.iter().position(|c| c.id == id).unwrap();
        let card = self.waiting.remove(at);
        self.running.push(card);
        self.starts += 1;
        Some(card)
    }
    fn end(&mut self, at: usize) -> Card {
        let c = self.running.swap_remove(at);
        let mut s = self.work.shared.lock();
        s.give_back(&c.claim);
        s.finish(&c.claim);
        c
    }
    fn fill(&mut self) {
        while self.start().is_some() {}
    }
    fn of(&self, client: u128) -> usize {
        self.running
            .iter()
            .filter(|c| c.claim.client == Some(key(client)))
            .count()
    }
    /// The state's own counts against a count from scratch.
    fn check(&self) {
        let s = self.work.shared.lock();
        let all: Vec<&Card> = self.waiting.iter().chain(&self.running).collect();
        let kept = all.iter().filter(|c| c.claim.is_kept()).count();
        assert_eq!((s.kept, s.general), (kept, all.len() - kept));
        assert_eq!(s.busy, self.running.len());
        assert_eq!(
            s.busy_open,
            self.running.iter().filter(|c| !c.claim.is_kept()).count()
        );
        let (mut held, mut runs) = (HashMap::new(), HashMap::new());
        for c in &all {
            for k in c.claim.counts().into_iter().flatten() {
                *held.entry(k).or_insert(0usize) += 1;
            }
        }
        for c in &self.running {
            for k in c.claim.runs().into_iter().flatten() {
                *runs.entry(k).or_insert(0usize) += 1;
            }
        }
        assert_eq!((&s.held, &s.running), (&held, &runs));
        assert_eq!(s.vouched.len() + s.open.len(), self.waiting.len());
        assert!(s.busy <= s.threads && s.busy_open <= s.threads);
    }
}
impl Drop for Sim {
    fn drop(&mut self) {
        while !self.running.is_empty() {
            self.end(0);
        }
    }
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// The rule in the docs' words, written apart from the code:
///
/// - a job starts only if its client runs fewer jobs of its kind (vouched or
///   not) than threads stand idle to it, and its /48 fewer than three times
///   that; a job with no client key has no such limit;
/// - a vouched job may take any idle thread, another job only the threads
///   open to everyone: all but one from four threads up, once a vouched
///   request was seen;
/// - among the jobs with room, the oldest vouched one goes first, and the
///   oldest other one after three vouched starts in a row.
fn expected(sim: &Sim, threads: usize, seen: bool, streak: u32) -> Option<(bool, u32)> {
    let running = sim.running.len();
    if running >= threads {
        return None;
    }
    let open = if threads >= 4 && seen {
        threads - 1
    } else {
        threads
    };
    let open_running = sim.running.iter().filter(|c| !c.claim.is_kept()).count();
    let idle_all = threads - running;
    let idle_open = open.saturating_sub(open_running).min(idle_all);
    let room = |c: &Card, idle: usize| {
        let kind = sim
            .running
            .iter()
            .filter(|r| r.claim.is_kept() == c.claim.is_kept());
        let mine = kind
            .clone()
            .filter(|r| c.claim.client.is_some() && r.claim.client == c.claim.client)
            .count();
        let net = kind
            .filter(|r| c.claim.wide.is_some() && r.claim.wide == c.claim.wide)
            .count();
        idle > 0
            && (c.claim.client.is_none() || mine < idle)
            && (c.claim.wide.is_none() || net < 3 * idle)
    };
    let first = |kept: bool, idle: usize| {
        sim.waiting
            .iter()
            .filter(|c| c.claim.is_kept() == kept)
            .find(|c| room(c, idle))
            .map(|c| (kept, c.id))
    };
    let (v, o) = (first(true, idle_all), first(false, idle_open));
    if streak >= 3 { o.or(v) } else { v.or(o) }
}

#[test]
fn test_random_steps_follow_the_rule_and_every_job_starts_once() {
    for threads in [1usize, 2, 3, 4, 5, 16] {
        let (mut longest, mut total) = ([0u64; 2], 0u64);
        for seed in 1..=12u64 {
            let mut r = Rng(seed * 7919 + threads as u64);
            let mut sim = Sim::new(threads, threads * 5);
            let (mut seen, mut streak) = (false, 0u32);
            let mut started = std::collections::HashSet::new();
            let mut joined = 0usize;
            for step in 0..3000 {
                if step < 2400 && r.below(2) == 0 {
                    let client = match r.below(10) {
                        0 => None,
                        1..=5 => Some(1),
                        n => Some(n as u128),
                    };
                    let account = (r.below(3) == 0).then(|| r.below(40) as u128);
                    seen |= account.is_some();
                    joined +=
                        usize::from(sim.ask(client, client.map(|c| c / 3), account).is_some());
                } else if !sim.running.is_empty() && (step >= 2400 || r.below(3) > 0) {
                    let at = r.below(sim.running.len());
                    sim.end(at);
                }
                loop {
                    let want = expected(&sim, threads, seen, streak);
                    let got = sim.start();
                    assert_eq!(
                        got.map(|c| (c.claim.is_kept(), c.id)),
                        want,
                        "{threads} threads, seed {seed}, step {step}"
                    );
                    let Some(c) = got else { break };
                    assert!(started.insert(c.id), "started twice");
                    streak = if c.claim.is_kept() { streak + 1 } else { 0 };
                    let l = &mut longest[usize::from(c.claim.is_kept())];
                    *l = (*l).max(sim.starts - 1 - c.at);
                }
                sim.check();
            }
            // Nothing new arrives: every job left gets its turn.
            while !sim.running.is_empty() {
                sim.end(0);
                sim.fill();
                sim.check();
            }
            assert!(sim.waiting.is_empty(), "jobs left with every thread idle");
            total += joined as u64;
        }
        eprintln!(
            "{threads} threads: {total} jobs, longest wait in starts: open {} vouched {}",
            longest[0], longest[1]
        );
    }
}

/// Two busy clients leave a thread for a third.
#[test]
fn test_a_third_client_finds_a_thread() {
    let mut sim = Sim::new(16, 80);
    for _ in 0..20 {
        sim.ask(Some(1), None, None);
    }
    sim.fill();
    for _ in 0..20 {
        sim.ask(Some(2), None, None);
    }
    sim.fill();
    let third = sim.ask(Some(3), None, None).unwrap();
    sim.fill();
    let ran = sim.running.iter().any(|c| c.id == third);
    eprintln!(
        "two clients run {} and {}; a third starts: {ran}",
        sim.of(1),
        sim.of(2)
    );
    assert!(
        ran,
        "while the third waits, the first runs {} of 16",
        sim.of(1)
    );
}

/// A vouched request starts at the next free thread even when it shares
/// its address with a busy client.
#[test]
fn test_a_vouched_request_behind_a_busy_address_starts_at_the_next_free_thread() {
    let mut sim = Sim::new(16, 80);
    for _ in 0..12 {
        sim.ask(Some(1), None, None);
    }
    sim.fill();
    assert_eq!(sim.of(1), 8);
    for n in 0..60 {
        sim.ask(Some(10 + n), None, None);
    }
    sim.fill();
    let v = sim.ask(Some(1), None, Some(7)).unwrap();
    sim.fill();
    // Handlers end one by one, the oldest first; others keep asking.
    let (mut ended, mut ahead, mut spare) = (0, 0, 100u128);
    while !sim.running.iter().any(|c| c.id == v) {
        let oldest = (0..sim.running.len())
            .min_by_key(|i| sim.running[*i].id)
            .unwrap();
        // Those of the busy address are the slow ones: they end last.
        let at = (0..sim.running.len())
            .filter(|i| sim.running[*i].claim.client != Some(key(1)))
            .min_by_key(|i| sim.running[*i].id)
            .unwrap_or(oldest);
        sim.end(at);
        ended += 1;
        spare += 1;
        sim.ask(Some(spare), None, None);
        let before = sim.starts;
        sim.fill();
        ahead += sim.starts - before;
        if ended == 500 {
            break;
        }
    }
    eprintln!(
        "vouched behind a busy address: {ended} threads came free, {ahead} others started first"
    );
    assert!(ended <= 1);
}

/// The thread kept for vouched requests takes a vouched request whose
/// address runs open jobs.
#[test]
fn test_the_kept_thread_takes_a_waiting_vouched_request() {
    let mut sim = Sim::new(4, 40);
    sim.ask(Some(9), None, Some(9));
    sim.fill();
    sim.end(0);
    for n in 1..=3 {
        sim.ask(Some(n), None, None);
    }
    sim.fill();
    assert_eq!(sim.running.len(), 3);
    sim.ask(Some(1), None, Some(7)).unwrap();
    sim.fill();
    eprintln!(
        "4 threads: {} run, {} vouched wait",
        sim.running.len(),
        sim.waiting.len()
    );
    assert!(
        sim.waiting.is_empty(),
        "a kept thread is idle and a vouched request waits"
    );
}

/// An open request whose address also sends vouched ones, while others ask.
#[test]
fn test_an_open_request_beside_busy_vouched_accounts_gets_its_turn() {
    let mut sim = Sim::new(16, 80);
    let vouch = |sim: &mut Sim| {
        for a in 0..5 {
            sim.ask(Some(1), None, Some(a));
        }
    };
    vouch(&mut sim);
    for n in 0..70 {
        sim.ask(Some(10 + n), None, None);
    }
    sim.fill();
    let j = sim.ask(Some(1), None, None).unwrap();
    let (mut turns, mut n) = (0, 1000u128);
    let mut r = Rng(5);
    while !sim.running.iter().any(|c| c.id == j) && turns < 20_000 {
        let at = r.below(sim.running.len());
        sim.end(at);
        vouch(&mut sim);
        n += 1;
        sim.ask(Some(n), None, None);
        sim.fill();
        turns += 1;
    }
    eprintln!(
        "open request beside five busy vouched accounts of its address: {turns} jobs ended first"
    );
    assert!(turns < 400, "{turns}");
}

/// With one thread the docs give a bound; look for its edge.
#[test]
fn test_one_thread_keeps_the_documented_bound() {
    for ahead in 0..=12u128 {
        for streak in 0..=3u32 {
            let mut sim = Sim::new(1, 80);
            for s in 0..streak {
                sim.ask(Some(500 + u128::from(s)), None, Some(900 + u128::from(s)));
                sim.fill();
                if s + 1 < streak {
                    sim.end(0);
                }
            }
            if sim.running.is_empty() {
                sim.ask(Some(1), None, None);
                sim.fill();
            }
            for n in 0..60 {
                sim.ask(Some(100 + n), None, None);
            }
            for n in 0..ahead {
                sim.ask(Some(300 + n), None, Some(n)).unwrap();
            }
            let v = sim.ask(Some(400), None, Some(99)).unwrap();
            let (mut others, mut kept) = (0, 0);
            loop {
                sim.end(0);
                let c = sim.start().unwrap();
                if c.id == v {
                    break;
                }
                if c.claim.is_kept() {
                    kept += 1
                } else {
                    others += 1
                }
            }
            assert_eq!(kept, ahead);
            assert!(
                others <= ahead / 3 + 1,
                "{others} others, {ahead} ahead, streak {streak}"
            );
        }
    }
}

/// What one address alone runs, and how many addresses fill a pool, against
/// the numbers in the docs.
#[test]
fn test_numbers_for_one_address_alone() {
    let alone = |threads, seen: bool| {
        let mut sim = Sim::new(threads, 400);
        if seen {
            sim.ask(Some(9), None, Some(9));
            sim.fill();
            sim.end(0);
        }
        for _ in 0..100 {
            sim.ask(Some(1), None, None);
        }
        sim.fill();
        sim.of(1)
    };
    let got: Vec<_> = [1, 2, 3, 4, 5, 16, 40]
        .map(|t| (t, alone(t, false), alone(t, true)))
        .to_vec();
    assert_eq!(
        got,
        [
            (1, 1, 1),
            (2, 1, 1),
            (3, 2, 2),
            (4, 2, 2),
            (5, 3, 2),
            (16, 8, 8),
            (40, 20, 20)
        ]
    );
    let sim = Sim::new(2, 6);
    assert_eq!(
        sim.work.shared.lock().limits[0],
        2,
        "4 cores: 2 places an address"
    );
}

/// Addresses that each keep asking, one after another: how many it takes to
/// fill each pool.
#[test]
fn test_addresses_that_fill_a_pool() {
    let fill = |threads, seen: bool| {
        let mut sim = Sim::new(threads, threads * 40);
        if seen {
            sim.ask(Some(999), None, Some(9));
            sim.fill();
            sim.end(0);
        }
        let open = if threads >= 4 && seen {
            threads - 1
        } else {
            threads
        };
        let mut takes = vec![];
        for client in 1..=threads as u128 {
            for _ in 0..threads {
                sim.ask(Some(client), None, None);
            }
            sim.fill();
            takes.push(sim.of(client));
            if sim.running.len() == open {
                break;
            }
        }
        takes
    };
    assert_eq!(fill(1, false), [1]);
    assert_eq!(fill(2, false), [1, 1]);
    // A thread is kept from four threads up, not three.
    assert_eq!(fill(3, true), [2, 1]);
    assert_eq!(fill(4, false), [2, 1, 1]);
    assert_eq!(fill(4, true), [2, 1]);
    assert_eq!(fill(16, false), [8, 4, 2, 1, 1]);
    assert_eq!(fill(16, true), [8, 4, 2, 1]);
    assert_eq!(fill(40, true), [20, 10, 5, 2, 1, 1]);
}

/// Busy clients that ask in turn use at most about k/(k+1) of the threads.
#[test]
fn test_busy_clients_leave_threads_idle_for_the_next_one() {
    let busy = |threads, k: u128| {
        let mut sim = Sim::new(threads, threads * 40);
        for _ in 0..threads {
            for client in 1..=k {
                sim.ask(Some(client), None, None);
                sim.fill();
            }
        }
        sim.running.len()
    };
    assert_eq!(
        [1, 2, 3, 5].map(|k| busy(16, k)),
        [8, 11, 12, 14],
        "16 threads"
    );
    assert_eq!([1, 5].map(|k| busy(40, k)), [20, 34], "40 threads");
    // Whoever runs nothing still starts on an idle thread.
    let mut sim = Sim::new(16, 640);
    for _ in 0..16 {
        for client in 1..=5 {
            sim.ask(Some(client), None, None);
            sim.fill();
        }
    }
    let next = sim.ask(Some(77), None, None).unwrap();
    sim.fill();
    assert!(sim.running.iter().any(|c| c.id == next));
}

/// One /48 of many /64s, alone: at most 12 of 16 threads.
#[test]
fn test_a_48_alone_holds_at_most_three_quarters() {
    let mut sim = Sim::new(16, 640);
    for client in 1..=16u128 {
        for _ in 0..8 {
            sim.ask(Some(client), Some(7), None);
        }
    }
    sim.fill();
    assert_eq!(sim.running.len(), 12);
    let other = sim.ask(Some(500), Some(8), None).unwrap();
    sim.fill();
    assert!(sim.running.iter().any(|c| c.id == other));
}

/// One finish can make room for two jobs: the client's own next one, and
/// another client's that waited at the same count.
#[test]
fn test_one_finish_can_make_room_for_two() {
    let mut sim = Sim::new(6, 60);
    for client in [1u128, 1, 2, 2] {
        sim.ask(Some(client), None, None);
    }
    sim.fill();
    assert_eq!(sim.running.len(), 4);
    sim.ask(Some(2), None, None);
    sim.ask(Some(1), None, None);
    sim.fill();
    assert_eq!((sim.running.len(), sim.waiting.len()), (4, 2), "both wait");
    let first = (0..4)
        .find(|i| sim.running[*i].claim.client == Some(key(1)))
        .unwrap();
    sim.end(first);
    let before = sim.starts;
    sim.fill();
    assert_eq!(sim.starts - before, 2);
}

/// A job for real threads.
struct Real {
    id: usize,
    gone: Arc<AtomicBool>,
    log: Arc<Log>,
    work: u64,
}
#[derive(Default)]
struct Log {
    ran: Mutex<Vec<usize>>,
    dropped: AtomicUsize,
    open: AtomicBool,
    hold: AtomicBool,
}
impl Task for Real {
    fn is_gone(&self) -> bool {
        self.gone.load(SeqCst)
    }
    fn run(self: Box<Self>, held: Held) {
        self.log.ran.lock().unwrap().push(self.id);
        while self.log.hold.load(SeqCst) && !self.log.open.load(SeqCst) {
            std::thread::sleep(MS);
        }
        if self.work > 0 {
            std::thread::sleep(Duration::from_micros(self.work));
        }
        assert!(self.id % 7 != 3, "a job panics");
        drop(held);
    }
}
impl Drop for Real {
    fn drop(&mut self) {
        self.log.dropped.fetch_add(1, SeqCst);
    }
}
fn put(
    w: &Work,
    log: &Arc<Log>,
    id: usize,
    client: u128,
    account: Option<u128>,
    work: u64,
) -> Option<Arc<AtomicBool>> {
    let place = w.place_for(Some(key(client)), None, account)?;
    let gone = Arc::new(AtomicBool::new(false));
    w.run(
        place,
        Box::new(Real {
            id,
            gone: Arc::clone(&gone),
            log: Arc::clone(log),
            work,
        }),
    );
    Some(gone)
}

/// Real threads, panics, jobs that go while they wait: each job ends once,
/// nothing is left waiting (no lost wake-up), every count is back and every
/// thread, the sweeper too, ends with the pool.
#[test]
fn test_threads_lose_no_wake_up_and_all_end_with_the_pool() {
    for threads in [1usize, 2, 3, 4, 5, 16] {
        for round in 0..15 {
            let w = Arc::new(Work::new("web-net-io", threads, 60));
            let log = Arc::new(Log::default());
            let asked = Arc::new(AtomicUsize::new(0));
            let ts: Vec<_> = (0..3usize)
                .map(|t| {
                    let (w, log, asked) = (Arc::clone(&w), Arc::clone(&log), Arc::clone(&asked));
                    std::thread::spawn(move || {
                        let mut r = Rng((round * 31 + t * 7 + threads + 1) as u64);
                        for i in 0..60 {
                            let account = (r.below(3) == 0).then(|| r.below(9) as u128);
                            let client = r.below(8) as u128;
                            if let Some(g) =
                                put(&w, &log, t * 1000 + i, client, account, r.below(200) as u64)
                            {
                                asked.fetch_add(1, SeqCst);
                                if r.below(4) == 0 {
                                    g.store(true, SeqCst);
                                }
                            }
                            if r.below(5) == 0 {
                                std::thread::sleep(MS);
                            }
                        }
                    })
                })
                .collect();
            for t in ts {
                t.join().unwrap();
            }
            let asked = asked.load(SeqCst);
            until("every job ends", || log.dropped.load(SeqCst) == asked);
            until("every count is back", || w.counts() == (0, 0, 0, 0, 0));
            let mut ran = log.ran.lock().unwrap().clone();
            let n = ran.len();
            ran.sort_unstable();
            ran.dedup();
            assert_eq!(n, ran.len(), "a job ran twice");
            let left: Weak<Shared> = Arc::downgrade(&w.shared);
            drop(w);
            until("every thread ends", || left.strong_count() == 0);
        }
    }
}

/// The pool dropped by its own thread, with jobs waiting.
#[test]
fn test_a_pool_dropped_by_its_own_job_ends() {
    struct Last(Mutex<Option<Arc<Work>>>, Arc<AtomicBool>);
    impl Task for Last {
        fn is_gone(&self) -> bool {
            false
        }
        fn run(self: Box<Self>, _held: Held) {
            while !self.1.load(SeqCst) {
                std::thread::sleep(MS);
            }
            drop(self.0.lock().unwrap().take());
        }
    }
    let w = Arc::new(Work::new("web-net-io", 1, 8));
    let (go, log) = (Arc::new(AtomicBool::new(false)), Arc::new(Log::default()));
    let left = Arc::downgrade(&w.shared);
    let place = w.place_for(None, None, None).unwrap();
    w.run(
        place,
        Box::new(Last(Mutex::new(Some(Arc::clone(&w))), Arc::clone(&go))),
    );
    for i in 0..3 {
        put(&w, &log, 10 + i, i as u128, None, 0);
    }
    drop(w);
    go.store(true, SeqCst);
    until("the threads end", || left.strong_count() == 0);
    assert_eq!(
        (log.dropped.load(SeqCst), log.ran.lock().unwrap().len()),
        (3, 0)
    );
}

/// Not one thread could start: jobs run on the caller's thread, places back.
#[test]
fn test_no_thread_at_all_runs_jobs_on_the_caller() {
    let w = Work::new("web-net-io", 2, 8);
    w.started.set(false).unwrap();
    let log = Arc::new(Log::default());
    for i in 0..3 {
        put(&w, &log, i, 1, Some(i as u128), 0).unwrap();
    }
    assert_eq!((w.counts(), log.dropped.load(SeqCst)), ((0, 0, 0, 0, 0), 3));
}

/// A gone job behind a live one costs no refusal: the look before a refusal
/// goes through the whole line.
#[test]
fn test_a_gone_job_behind_a_live_one_costs_no_refusal() {
    let w = Work::new("web-net-io", 1, 8);
    let log = Arc::new(Log::default());
    log.hold.store(true, SeqCst);
    put(&w, &log, 0, 1, None, 0);
    until("one runs", || w.counts().4 == 1);
    put(&w, &log, 1, 2, None, 0);
    let gone = put(&w, &log, 2, 3, None, 0).unwrap();
    std::thread::sleep(MS * 30);
    let t = Instant::now();
    gone.store(true, SeqCst);
    // Even a refusal for want of places does not find it.
    let mut fillers = vec![];
    for n in 0..5u128 {
        fillers.extend(w.place_for(Some(key(50 + n)), None, None));
    }
    let refused = w.place_for(Some(key(90)), None, None).is_none();
    until("its place is back", || w.counts().0 == 2 + fillers.len());
    let took = t.elapsed();
    log.open.store(true, SeqCst);
    eprintln!(
        "a gone job behind a live one: place back after {took:?}; a request refused meanwhile: {refused}"
    );
    drop(fillers);
    assert!(!refused, "a gone job cost a refusal");
    assert!(took < MS * 200, "{took:?}");
}

/// A job whose drop panics (an identity with a panicking `Drop`), dropped by
/// a pool thread because nobody waits for it: the thread lives on.
#[test]
fn test_a_panicking_drop_of_a_gone_job_leaves_the_pool_working() {
    struct Bad(Arc<AtomicBool>);
    impl Task for Bad {
        fn is_gone(&self) -> bool {
            self.0.load(SeqCst)
        }
        fn run(self: Box<Self>, _: Held) {}
    }
    impl Drop for Bad {
        fn drop(&mut self) {
            panic!("a drop panics");
        }
    }
    let w = Work::new("web-net-io", 1, 12);
    let log = Arc::new(Log::default());
    log.hold.store(true, SeqCst);
    put(&w, &log, 0, 1, None, 0);
    until("one runs", || w.counts().4 == 1);
    let bad = |n| {
        let g = Arc::new(AtomicBool::new(false));
        w.run(
            w.place_for(Some(key(n)), None, None).unwrap(),
            Box::new(Bad(Arc::clone(&g))),
        );
        g
    };
    // The first ends the sweeper; the second is left for the pool thread.
    bad(2).store(true, SeqCst);
    until("the first is swept", || w.counts().3 == 0);
    std::thread::sleep(MS * 30);
    bad(3).store(true, SeqCst);
    std::thread::sleep(MS * 50);
    let swept = w.counts().3 == 0;
    log.open.store(true, SeqCst);
    until("the line is empty", || w.counts().3 == 0);
    std::thread::sleep(MS * 50);
    log.hold.store(false, SeqCst);
    put(&w, &log, 5, 4, None, 0);
    std::thread::sleep(MS * 300);
    let ran = log.ran.lock().unwrap().contains(&5);
    eprintln!("after a panicking drop: sweeper lives {swept}, the pool runs jobs {ran}");
    assert!(swept && ran);
}

/// How long one look for the next job takes when every waiting job belongs
/// to a client with no room, so the look goes through the whole line. A
/// measurement, run by hand in a release build:
/// `cargo test --release --lib measure_one_pick -- --ignored --nocapture`
#[test]
#[ignore = "a measurement, run by hand in a release build"]
fn measure_one_pick() {
    for waiting in [80usize, 640, 4_096] {
        let mut sim = Sim::new(16, waiting * 4 + 64);
        for _ in 0..waiting + 8 {
            sim.ask(Some(1), None, None).unwrap();
        }
        sim.fill();
        assert_eq!(sim.waiting.len(), waiting);
        let rounds = 20_000;
        let t = Instant::now();
        for _ in 0..rounds {
            let mut d = vec![];
            assert!(sim.work.shared.lock().pick(&mut d).is_none());
        }
        eprintln!("{waiting} waiting: one pick {:?}", t.elapsed() / rounds);
    }
}

/// How long an honest request can be passed over, for every pool size: by
/// vouched accounts of its own address (another place full of open requests
/// goes on asking), by many addresses, and by open jobs of its own address.
#[test]
fn test_nobody_is_passed_over_for_ever() {
    let mut worst = 0;
    for threads in [1usize, 2, 3, 4, 5, 16] {
        let mut line = String::new();
        for case in 0..4 {
            let mut sim = Sim::new(threads, threads * 5);
            let mut n = 1000u128;
            let mut r = Rng(17 + case);
            let mut press = |sim: &mut Sim| {
                n += 1;
                match case {
                    // Vouched accounts of the same address, and a crowd.
                    0 => {
                        for a in 0..9 {
                            sim.ask(Some(1), Some(1), Some(a));
                        }
                        sim.ask(Some(n), None, None);
                    }
                    // Vouched accounts of another address, and a crowd.
                    1 => {
                        for a in 0..9 {
                            sim.ask(Some(2), None, Some(a));
                        }
                        sim.ask(Some(n), None, None);
                    }
                    // Vouched accounts from the same /48, and a crowd.
                    2 => {
                        for a in 0..9 {
                            sim.ask(Some(5 + a), Some(1), Some(a));
                        }
                        sim.ask(Some(n), None, None);
                    }
                    // A crowd of addresses alone.
                    _ => {
                        sim.ask(Some(n), None, None);
                    }
                }
            };
            for _ in 0..threads * 5 - 1 {
                press(&mut sim);
            }
            sim.fill();
            while sim.ask(Some(1), Some(1), None).is_none() {
                sim.end(0);
                sim.fill();
            }
            let j = sim.next;
            let mut ended = 0;
            while !sim.running.iter().any(|c| c.id == j) && ended < 50_000 {
                let at = r.below(sim.running.len());
                sim.end(at);
                ended += 1;
                press(&mut sim);
                sim.fill();
            }
            worst = worst.max(ended);
            line += &format!(" {ended}");
        }
        eprintln!(
            "passed over, {threads} threads (own address's accounts, other accounts, own /48's accounts, crowd):{line}"
        );
    }
    assert!(worst < 5_000, "passed over by {worst} jobs");
}

/// A job that gave its place back but still hands its reply over keeps its
/// own thread only: the next job starts on another one.
#[test]
fn test_a_slow_hand_over_does_not_hold_the_next_job() {
    struct Slow(Arc<AtomicBool>, Arc<AtomicBool>);
    impl Task for Slow {
        fn is_gone(&self) -> bool {
            false
        }
        fn run(self: Box<Self>, held: Held) {
            until("the go", || self.0.load(SeqCst));
            drop(held);
            until("the end", || self.1.load(SeqCst));
        }
    }
    let w = Work::new("web-net-io", 2, 8);
    let log = Arc::new(Log::default());
    let (go, end) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let slow = Slow(Arc::clone(&go), Arc::clone(&end));
    w.run(
        w.place_for(Some(key(1)), None, None).unwrap(),
        Box::new(slow),
    );
    until("one runs", || w.counts().4 == 1);
    put(&w, &log, 1, 1, None, 0);
    std::thread::sleep(MS * 30);
    assert_eq!(w.counts().3, 1, "its client runs its share");
    go.store(true, SeqCst);
    until("the next one ran", || log.ran.lock().unwrap().len() == 1);
    end.store(true, SeqCst);
}

/// The two jobs one finish makes room for both start while the finishing
/// thread is still handing its reply over: the thread that starts the first
/// wakes another for the second.
#[test]
fn test_both_jobs_a_finish_frees_start_while_its_thread_hands_over() {
    struct Slow(Arc<AtomicBool>, Arc<AtomicBool>);
    impl Task for Slow {
        fn is_gone(&self) -> bool {
            false
        }
        fn run(self: Box<Self>, held: Held) {
            until("the go", || self.0.load(SeqCst));
            drop(held);
            until("the end", || self.1.load(SeqCst));
        }
    }
    let w = Work::new("web-net-io", 6, 60);
    let log = Arc::new(Log::default());
    log.hold.store(true, SeqCst);
    let (go, end) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    w.run(
        w.place_for(Some(key(1)), None, None).unwrap(),
        Box::new(Slow(Arc::clone(&go), Arc::clone(&end))),
    );
    put(&w, &log, 1, 1, None, 0);
    put(&w, &log, 2, 2, None, 0);
    put(&w, &log, 3, 2, None, 0);
    until("four run", || w.counts().4 == 4);
    // Two threads stand idle; clients 1 and 2 run two each, so neither
    // starts a third.
    put(&w, &log, 4, 2, None, 0);
    put(&w, &log, 5, 1, None, 0);
    std::thread::sleep(MS * 30);
    assert_eq!(w.counts().3, 2, "both wait");
    go.store(true, SeqCst);
    until("both start", || {
        let ran = log.ran.lock().unwrap();
        ran.contains(&4) && ran.contains(&5)
    });
    end.store(true, SeqCst);
    log.open.store(true, SeqCst);
}

/// Gone jobs: found right before a refusal, never started, and found behind
/// a live one too, within two seconds.
#[test]
fn test_gone_jobs_make_room_and_never_start() {
    for _ in 0..20 {
        let w = Work::new("web-net-io", 1, 4);
        let log = Arc::new(Log::default());
        log.hold.store(true, SeqCst);
        put(&w, &log, 0, 1, None, 0);
        until("one runs", || w.counts().4 == 1);
        let gone: Vec<_> = (1..4)
            .map(|i| put(&w, &log, i, 1 + i as u128, None, 0).unwrap())
            .collect();
        gone[0].store(true, SeqCst);
        let place = w.place_for(Some(key(9)), None, None);
        assert!(place.is_some(), "a gone job held the last place");
        gone[1].store(true, SeqCst);
        gone[2].store(true, SeqCst);
        log.open.store(true, SeqCst);
        until("the line is empty", || w.counts().3 == 0);
        until("all ended", || log.dropped.load(SeqCst) == 4);
        assert_eq!(*log.ran.lock().unwrap(), [0]);
    }
    let w = Work::new("web-net-io", 1, 8);
    let log = Arc::new(Log::default());
    log.hold.store(true, SeqCst);
    put(&w, &log, 0, 1, None, 0);
    until("one runs", || w.counts().4 == 1);
    put(&w, &log, 1, 2, None, 0);
    put(&w, &log, 2, 3, None, 0).unwrap().store(true, SeqCst);
    let t = Instant::now();
    until("the hidden one is found", || w.counts().3 == 1);
    assert!(t.elapsed() < MS * 2500);
    log.open.store(true, SeqCst);
}

/// Every way a gone job leaves the line gives its place back once, and
/// never later than it left: seen under the lock, places held by the line,
/// by running jobs and by nobody else.
#[test]
fn test_a_job_off_the_line_never_still_holds_its_place() {
    let w = Arc::new(Work::new("web-net-io", 2, 40));
    let log = Arc::new(Log::default());
    let stop = Arc::new(AtomicBool::new(false));
    let look = {
        let (w, stop) = (Arc::clone(&w), Arc::clone(&stop));
        std::thread::spawn(move || {
            let mut n = 0u64;
            while !stop.load(SeqCst) {
                let s = w.shared.lock();
                // Each place is one asked for and not yet in line (one at a
                // time here), one in line, or one running.
                let held = s.general + s.kept;
                let known = s.vouched.len() + s.open.len() + s.busy;
                assert!(
                    held >= known && held <= known + 1,
                    "{held} places, {known} jobs"
                );
                n += 1;
                drop(s);
                std::thread::yield_now();
            }
            n
        })
    };
    let mut r = Rng(21);
    let mut left = vec![];
    for i in 0..1200usize {
        let account = (r.below(3) == 0).then(|| r.below(30) as u128);
        if let Some(g) = put(&w, &log, i * 7, r.below(9) as u128, account, 300) {
            left.push(g);
        }
        if r.below(2) == 0 && !left.is_empty() {
            let at = r.below(left.len());
            left.swap_remove(at).store(true, SeqCst);
        }
        if i % 16 == 0 {
            std::thread::sleep(MS);
        }
    }
    until("all back", || w.counts() == (0, 0, 0, 0, 0));
    stop.store(true, SeqCst);
    assert!(look.join().unwrap() > 0);
}

/// Two gone jobs found in one look whose drops both panic: each is caught on
/// its own (caught together, the second would end the whole process).
#[test]
fn test_two_panicking_drops_in_one_look_end_nothing() {
    struct Bad(Arc<AtomicBool>);
    impl Task for Bad {
        fn is_gone(&self) -> bool {
            self.0.load(SeqCst)
        }
        fn run(self: Box<Self>, _: Held) {}
    }
    impl Drop for Bad {
        fn drop(&mut self) {
            panic!("a drop panics");
        }
    }
    let w = Work::new("web-net-io", 1, 4);
    let log = Arc::new(Log::default());
    log.hold.store(true, SeqCst);
    put(&w, &log, 0, 1, None, 0);
    until("one runs", || w.counts().4 == 1);
    let gone = Arc::new(AtomicBool::new(false));
    for n in 2..5 {
        let place = w.place_for(Some(key(n)), None, None).unwrap();
        w.run(place, Box::new(Bad(Arc::clone(&gone))));
    }
    gone.store(true, SeqCst);
    assert!(w.place_for(Some(key(9)), None, None).is_some());
    log.open.store(true, SeqCst);
    until("all back", || w.counts() == (0, 0, 0, 0, 0));
}

/// The hand-off alone: a place, the line, a thread's start and a wake-up
/// back, one job at a time. Release build, by hand:
/// `cargo test --release --lib measure_a_hand_off -- --ignored --nocapture`
#[test]
#[ignore = "a measurement, run by hand in a release build"]
fn measure_a_hand_off() {
    struct Ping(std::sync::mpsc::SyncSender<()>);
    impl Task for Ping {
        fn is_gone(&self) -> bool {
            false
        }
        fn run(self: Box<Self>, held: Held) {
            drop(held);
            let _ = self.0.send(());
        }
    }
    let w = Work::new("web-net-io", 16, 80);
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let mut took: Vec<Duration> = (0..20_000)
        .map(|_| {
            let t = Instant::now();
            let place = w.place_for(Some(key(1)), None, None).unwrap();
            w.run(place, Box::new(Ping(tx.clone())));
            rx.recv().unwrap();
            t.elapsed()
        })
        .collect();
    took.sort_unstable();
    eprintln!(
        "hand-off and back: median {:?}, 99 in 100 {:?}",
        took[10_000], took[19_800]
    );
}
