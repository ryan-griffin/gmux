//! A background thread fed through pending work that callers edit in place.
use super::ipc::Wake;
use std::{
    sync::{Arc, Condvar, Mutex, mpsc},
    thread::JoinHandle,
};

#[derive(Default)]
struct State<Q> {
    pending: Q,
    closed: bool,
}

/// Runs jobs taken from `Q` in order. Owners choose how pending work is bounded
/// and coalesced. Dropping the worker finishes pending work first.
pub struct Worker<Q, R> {
    name: &'static str,
    state: Arc<(Mutex<State<Q>>, Condvar)>,
    pub results: mpsc::Receiver<R>,
    thread: Option<JoinHandle<()>>,
}

impl<Q: Default + Send + 'static, R: Send + 'static> Worker<Q, R> {
    /// `name` identifies the worker in errors.
    /// `run` returns `None` when nobody needs to hear about a job.
    pub fn new<J>(
        name: &'static str,
        wake: Wake,
        take: impl Fn(&mut Q) -> Option<J> + Send + 'static,
        run: impl Fn(J) -> Option<R> + Send + 'static,
    ) -> Self {
        let state = Arc::new((Mutex::new(State::<Q>::default()), Condvar::new()));
        let shared = state.clone();
        let (sender, results) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let (lock, ready) = &*shared;
            loop {
                let mut state = lock.lock().unwrap();
                let job = loop {
                    if let Some(job) = take(&mut state.pending) {
                        break job;
                    }
                    if state.closed {
                        return;
                    }
                    state = ready.wait(state).unwrap();
                };
                drop(state);
                if let Some(result) = run(job) {
                    if sender.send(result).is_err() {
                        return;
                    }
                    wake.notify();
                }
            }
        });
        Self {
            name,
            state,
            results,
            thread: Some(thread),
        }
    }

    pub fn submit<T>(&self, edit: impl FnOnce(&mut Q) -> anyhow::Result<T>) -> anyhow::Result<T> {
        let (lock, ready) = &*self.state;
        let mut state = lock.lock().unwrap();
        anyhow::ensure!(!state.closed, "{} is closed", self.name);
        let result = edit(&mut state.pending)?;
        ready.notify_one();
        Ok(result)
    }
}

impl<Q, R> Worker<Q, R> {
    /// Reject further work, with a last chance to discard what is pending.
    pub fn close(&self, edit: impl FnOnce(&mut Q)) {
        let (lock, ready) = &*self.state;
        let mut state = lock.lock().unwrap();
        state.closed = true;
        edit(&mut state.pending);
        ready.notify_one();
    }

    /// Wait for pending work and report whether the thread stopped cleanly.
    pub fn finish(&mut self) -> bool {
        self.close(|_| ());
        self.thread
            .take()
            .is_none_or(|thread| thread.join().is_ok())
    }
}

impl<Q, R> Drop for Worker<Q, R> {
    fn drop(&mut self) {
        self.finish();
    }
}
