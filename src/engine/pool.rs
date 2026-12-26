use std::cell::Cell;
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::lock::LockExt;

type Job = Box<dyn FnOnce() + Send + 'static>;

struct Queue {
    jobs: VecDeque<Job>,
    idle: usize,
    starting: usize,
    workers: usize,
}

const MAX_WORKERS: usize = 32;
pub const BULK_WORKERS: usize = MAX_WORKERS - 8;
const _: () = assert!(BULK_WORKERS > 0 && BULK_WORKERS < MAX_WORKERS);

thread_local! {
    static WORKER: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
thread_local! {
    static NO_THREADS: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
pub fn without_threads<T>(work: impl FnOnce() -> T) -> T {
    NO_THREADS.set(true);
    let result = catch_unwind(AssertUnwindSafe(work));
    NO_THREADS.set(false);
    result.unwrap_or_else(|payload| resume_unwind(payload))
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue { jobs: VecDeque::new(), idle: 0, starting: 0, workers: 0 });
static READY: Condvar = Condvar::new();
const IDLE_WORKER: Duration = if cfg!(test) { Duration::from_millis(500) } else { Duration::from_secs(10) };

fn push(job: Job) -> std::io::Result<()> {
    #[cfg(test)]
    if NO_THREADS.get() { return Err(std::io::ErrorKind::OutOfMemory.into()); }
    let mut q = QUEUE.locked();
    if q.jobs.len() >= q.idle + q.starting && q.workers < MAX_WORKERS {
        q.starting += 1;
        match std::thread::Builder::new().name("wisping-worker".into()).spawn(worker) {
            Ok(_) => q.workers += 1,
            Err(error) => {
                q.starting -= 1;
                if q.workers == 0 {
                    return Err(error);
                }
            }
        }
    }
    q.jobs.push_back(job);
    drop(q);
    READY.notify_one();
    Ok(())
}

#[expect(clippy::disallowed_methods)]
fn worker() {
    WORKER.set(true);
    let mut q = QUEUE.locked();
    q.starting -= 1;
    let mut idle_since = Instant::now();
    loop {
        if let Some(job) = q.jobs.pop_front() {
            drop(q);
            if let Err(payload) = catch_unwind(AssertUnwindSafe(job)) { drop_panic(payload); }
            super::cpu::normal();
            idle_since = Instant::now();
            q = QUEUE.locked();
            continue;
        }
        let remaining = IDLE_WORKER.saturating_sub(idle_since.elapsed());
        if remaining.is_zero() {
            q.workers -= 1;
            return;
        }
        q.idle += 1;
        q = READY.wait_timeout(q, remaining).unwrap_or_else(PoisonError::into_inner).0;
        q.idle -= 1;
    }
}

#[cfg(test)]
#[test]
#[expect(clippy::disallowed_methods)]
fn idle_workers_leave_and_new_work_still_runs() {
    let run = |count: usize| scope(|s| {
        let tasks: Vec<_> = (0..count).map(|index| s.spawn(move || index)).collect();
        tasks.into_iter().map(|task| task.join().unwrap()).sum::<usize>()
    });
    assert_eq!(run(50), 1225);
    let deadline = Instant::now() + Duration::from_secs(60);
    while QUEUE.locked().workers > 0 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(IDLE_WORKER / 50);
    }
    assert_eq!(run(50), 1225);
}

fn drop_panic(payload: Box<dyn std::any::Any + Send>) {
    catch_unwind(AssertUnwindSafe(|| drop(payload))).unwrap_or_else(|_| std::process::abort());
}

pub fn spawn(f: impl FnOnce() + Send + 'static) -> std::io::Result<()> { push(Box::new(f)) }

struct Slot<T> {
    value: Mutex<Option<std::thread::Result<T>>>,
    ready: Condvar,
}

impl<T> Slot<T> {
    fn new() -> Self {
        Self { value: Mutex::new(None), ready: Condvar::new() }
    }

    fn put(&self, result: std::thread::Result<T>) {
        *self.value.locked() = Some(result);
        self.ready.notify_all();
    }

    fn ready(&self) -> Option<std::thread::Result<T>> {
        self.value.locked().take()
    }

    fn take(&self) -> std::thread::Result<T> {
        let mut value = self.value.locked();
        loop {
            if let Some(result) = value.take() {
                return result;
            }
            value = self.ready.wait(value).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

struct Scheduled<T> {
    work: Mutex<Option<Box<dyn FnOnce() -> T + Send>>>,
    result: Slot<T>,
}

impl<T> Scheduled<T> {
    fn execute(&self) {
        let work = self.work.locked().take();
        if let Some(work) = work { self.result.put(catch_unwind(AssertUnwindSafe(work))); }
    }
}

pub struct Task<T>(Arc<Scheduled<T>>);

impl<T> Task<T> {
    pub fn join(self) -> std::thread::Result<T> {
        if WORKER.with(Cell::get) {
            let mode = super::cpu::mode();
            self.0.execute();
            super::cpu::resume(mode);
        }
        self.0.result.take()
    }
}

pub fn run<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Task<T> {
    let task = Arc::new(Scheduled { work: Mutex::new(Some(Box::new(f))), result: Slot::new() });
    let worker = task.clone();
    if let Err(e) = spawn(move || worker.execute()) { panic!("failed to spawn thread: {e}"); }
    Task(task)
}

struct Local {
    pending: usize,
    waiting: VecDeque<Job>,
}

struct ScopeState {
    local: Mutex<Local>,
    done: Condvar,
    lost: AtomicUsize,
}

impl ScopeState {
    fn claim(&self) -> Option<Job> {
        self.local.locked().waiting.pop_front()
    }

    fn complete(&self, job: Job) {
        let _finish = Finish(self);
        if let Err(payload) = catch_unwind(AssertUnwindSafe(job)) {
            self.lost.fetch_add(1, Ordering::SeqCst);
            drop_panic(payload);
        }
    }

    fn assist(&self, job: Job) {
        let mode = super::cpu::mode();
        self.complete(job);
        super::cpu::resume(mode);
    }

    fn help(&self) -> bool {
        if !WORKER.get() {
            return false;
        }
        let Some(job) = self.claim() else { return false };
        self.assist(job);
        true
    }
}

struct Finish<'a>(&'a ScopeState);

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        let mut local = self.0.local.locked();
        local.pending -= 1;
        if local.pending == 0 {
            self.0.done.notify_all();
        }
    }
}

pub struct Scope<'scope, 'env: 'scope> {
    state: Arc<ScopeState>,
    scope: PhantomData<&'scope mut &'scope ()>,
    env: PhantomData<&'env mut &'env ()>,
}

pub struct ScopedJoinHandle<'scope, T> {
    slot: Arc<Slot<T>>,
    state: Arc<ScopeState>,
    scope: PhantomData<&'scope ()>,
}

impl<'scope> Scope<'scope, '_> {
    pub fn spawn<F, T>(&'scope self, f: F) -> ScopedJoinHandle<'scope, T>
    where
        F: FnOnce() -> T + Send + 'scope,
        T: Send + 'scope,
    {
        let slot = Arc::new(Slot::new());
        let out = slot.clone();
        let state = self.state.clone();
        let job: Box<dyn FnOnce() + Send + 'scope> = Box::new(move || {
            let result = catch_unwind(AssertUnwindSafe(f));
            if result.is_err() {
                state.lost.fetch_add(1, Ordering::SeqCst);
            }
            out.put(result);
        });
        let job: Job = unsafe { std::mem::transmute::<Box<dyn FnOnce() + Send + 'scope>, Job>(job) };
        let state = self.state.clone();
        let ticket: Job = Box::new(move || {
            let job = state.claim();
            if let Some(job) = job {
                state.complete(job);
            }
        });
        let mut local = self.state.local.locked();
        if let Err(e) = push(ticket) {
            drop(local);
            panic!("failed to spawn thread: {e}");
        }
        local.waiting.push_back(job);
        local.pending += 1;
        drop(local);
        self.state.done.notify_all();
        ScopedJoinHandle { slot, state: self.state.clone(), scope: PhantomData }
    }
}

impl<T> ScopedJoinHandle<'_, T> {
    pub fn join(self) -> std::thread::Result<T> {
        let result = loop {
            if let Some(result) = self.slot.ready() {
                break result;
            }
            if !self.state.help() {
                break self.slot.take();
            }
        };
        if result.is_err() {
            self.state.lost.fetch_sub(1, Ordering::SeqCst);
        }
        result
    }
}

pub fn scope<'env, F, T>(f: F) -> T
where
    F: for<'scope> FnOnce(&'scope Scope<'scope, 'env>) -> T,
{
    let scope = Scope { state: Arc::new(ScopeState { local: Mutex::new(Local { pending: 0, waiting: VecDeque::new() }), done: Condvar::new(), lost: AtomicUsize::new(0) }), scope: PhantomData, env: PhantomData };
    let result = catch_unwind(AssertUnwindSafe(|| f(&scope)));
    let helper = WORKER.get();
    let mut local = scope.state.local.locked();
    while local.pending > 0 {
        let job = if helper { local.waiting.pop_front() } else { None };
        match job {
            Some(job) => {
                drop(local);
                scope.state.assist(job);
                local = scope.state.local.locked();
            }
            None => local = scope.state.done.wait(local).unwrap_or_else(PoisonError::into_inner),
        }
    }
    drop(local);
    match result {
        Err(payload) => resume_unwind(payload),
        Ok(_) if scope.state.lost.load(Ordering::SeqCst) > 0 => panic!("a scoped thread panicked"),
        Ok(value) => value,
    }
}
