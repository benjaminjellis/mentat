use anyhow::{Result, anyhow};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

/// The UI may poll a task, but only shutdown code may wait for it.
pub struct Task<T> {
    worker: Option<JoinHandle<Result<T>>>,
    cancel: Arc<AtomicBool>,
}

impl<T: Send + 'static> Task<T> {
    pub fn spawn(operation: impl FnOnce(Arc<AtomicBool>) -> Result<T> + Send + 'static) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let span = tracing::Span::current();
        let worker = thread::spawn(move || {
            let _entered = span.enter();
            operation(worker_cancel)
        });
        Self {
            worker: Some(worker),
            cancel,
        }
    }

    pub fn poll(&mut self) -> Option<Result<T>> {
        if !self.worker.as_ref()?.is_finished() {
            return None;
        }
        Some(self.join())
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn finish(mut self) -> Result<T> {
        self.join()
    }

    fn join(&mut self) -> Result<T> {
        self.worker
            .take()
            .expect("task already finished")
            .join()
            .map_err(|_| anyhow!("Background task panicked"))?
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
