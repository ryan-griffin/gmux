//! Owned Kitty media requests crossing between the terminal and filesystem workers.

use super::*;
use gmux_platform::unix::ipc::Wake;
use std::{
    ptr::NonNull,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

const MAX_JOBS: usize = 2;
const READ_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn enabled() -> bool {
    std::env::var_os("GMUX_KITTY_LOCAL_TRANSFERS").is_some_and(|value| value == "1")
}

pub(crate) struct Request(NonNull<GmuxKittyMediaRequest>);

// Native requests own their paths and parameters. The cancellation flag is
// atomic, and worker reads never use a terminal or its allocator context.
unsafe impl Send for Request {}
unsafe impl Sync for Request {}

impl Request {
    pub(super) fn read(&self) -> Option<Loaded> {
        NonNull::new(unsafe { gmux_engine_read_kitty_media(self.0.as_ptr()) }).map(Loaded)
    }

    fn cancel(&self) {
        unsafe { gmux_engine_cancel_kitty_media(self.0.as_ptr()) };
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        unsafe { gmux_engine_free_kitty_media_request(self.0.as_ptr()) };
    }
}

pub(crate) struct Loaded(NonNull<GmuxKittyMediaResult>);

// Results are uniquely owned and only moved to the terminal owner.
unsafe impl Send for Loaded {}

impl Drop for Loaded {
    fn drop(&mut self) {
        unsafe { gmux_engine_free_kitty_media_result(self.0.as_ptr()) };
    }
}

pub(crate) enum Completion {
    Read(Option<Loaded>),
    Busy,
    TimedOut,
    Cancelled,
}

impl Engine {
    pub(crate) fn take_kitty_media(&mut self) -> Option<Request> {
        NonNull::new(unsafe { gmux_engine_take_kitty_media(self.raw.as_ptr()) }).map(Request)
    }

    pub(crate) fn finish_kitty_media(&mut self, request: &Request, result: Completion) {
        let (result_ptr, status) = match &result {
            Completion::Read(loaded) => (
                loaded
                    .as_ref()
                    .map_or(std::ptr::null_mut(), |loaded| loaded.0.as_ptr()),
                0,
            ),
            Completion::Busy => (std::ptr::null_mut(), 1),
            Completion::TimedOut => (std::ptr::null_mut(), 2),
            Completion::Cancelled => (std::ptr::null_mut(), 3),
        };
        unsafe {
            gmux_engine_complete_kitty_media(
                self.raw.as_ptr(),
                request.0.as_ptr(),
                result_ptr,
                status,
            );
        }
    }
}

struct Job {
    request: Request,
    slots: Arc<AtomicUsize>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.slots.fetch_sub(1, Ordering::Relaxed);
    }
}

struct Work {
    job: Arc<Job>,
    complete: mpsc::Sender<Option<Loaded>>,
    ready: Arc<AtomicBool>,
}

pub(crate) struct Loader {
    send: mpsc::Sender<Work>,
    slots: Arc<AtomicUsize>,
}

pub(crate) struct Pending {
    result: mpsc::Receiver<Option<Loaded>>,
    job: Arc<Job>,
    ready: Arc<AtomicBool>,
    pub(crate) deadline: Instant,
}

impl Loader {
    pub(crate) fn new(wake: Wake) -> std::io::Result<Self> {
        let (send, work) = mpsc::channel::<Work>();
        let work = Arc::new(Mutex::new(work));
        for _ in 0..MAX_JOBS {
            let work = work.clone();
            let wake = wake.clone();
            std::thread::Builder::new()
                .name("gmux-image-io".into())
                .spawn(move || {
                    loop {
                        let next = work.lock().unwrap().recv();
                        let Ok(Work {
                            job,
                            complete,
                            ready,
                        }) = next
                        else {
                            break;
                        };
                        let result = job.request.read();
                        let delivered = complete.send(result).is_ok();
                        drop(job);
                        if delivered {
                            ready.store(true, Ordering::Release);
                            wake.notify();
                        }
                    }
                })?;
        }
        Ok(Self {
            send,
            slots: Arc::default(),
        })
    }

    pub(crate) fn submit(&self, request: Request) -> Result<Pending, Request> {
        if self
            .slots
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                (used < MAX_JOBS).then_some(used + 1)
            })
            .is_err()
        {
            return Err(request);
        }
        let job = Arc::new(Job {
            request,
            slots: self.slots.clone(),
        });
        let (complete, result) = mpsc::channel();
        let ready = Arc::new(AtomicBool::new(false));
        if self
            .send
            .send(Work {
                job: job.clone(),
                complete,
                ready: ready.clone(),
            })
            .is_err()
        {
            // All workers have exited. Let the normal completion path report the failure.
            ready.store(true, Ordering::Release);
        }
        Ok(Pending {
            result,
            job,
            ready,
            deadline: Instant::now() + READ_TIMEOUT,
        })
    }
}

impl Pending {
    pub(crate) fn cancel(self, engine: &mut Engine) {
        self.job.request.cancel();
        engine.finish_kitty_media(&self.job.request, Completion::Cancelled);
    }

    pub(crate) fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub(crate) fn finish(&self, engine: &mut Engine) {
        let result = match self.result.try_recv() {
            Ok(result) => Completion::Read(result),
            Err(mpsc::TryRecvError::Disconnected) => Completion::Busy,
            Err(mpsc::TryRecvError::Empty) => {
                self.job.request.cancel();
                Completion::TimedOut
            }
        };
        engine.finish_kitty_media(&self.job.request, result);
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.job.request.cancel();
    }
}
