use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use tokio::task::{JoinError, JoinHandle};

use super::ReaderKey;
use crate::git::diff::{DiffBasis, read_diff_basis};

#[derive(Debug)]
struct Job {
    key: ReaderKey,
    generation: u64,
    interrupt: Arc<AtomicBool>,
    task: JoinHandle<anyhow::Result<DiffBasis>>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.interrupt.store(true, Ordering::Relaxed);
    }
}

pub(in crate::tui) struct Completion {
    pub(super) key: ReaderKey,
    pub(super) generation: u64,
    pub(super) result: Result<anyhow::Result<DiffBasis>, JoinError>,
    pub(super) cancelled: bool,
}

#[derive(Debug, Default)]
pub(in crate::tui) struct ProbeJobs {
    active: Option<Job>,
}

impl ProbeJobs {
    pub(super) fn start(&mut self, key: ReaderKey, generation: u64) {
        if self.active.is_some() {
            return;
        }
        let interrupt = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&interrupt);
        let path = key.path.clone();
        let mode = key.mode;
        let target = key.target;
        let task = tokio::task::spawn_blocking(move || read_diff_basis(&path, mode, target, &flag));
        self.active = Some(Job {
            key,
            generation,
            interrupt,
            task,
        });
    }

    pub(in crate::tui) fn cancel(&self) {
        if let Some(job) = &self.active {
            job.interrupt.store(true, Ordering::Relaxed);
        }
    }

    pub(in crate::tui) async fn next(&mut self) -> Completion {
        let Some(job) = &mut self.active else {
            return std::future::pending().await;
        };
        let result = (&mut job.task).await;
        let completion = Completion {
            key: job.key.clone(),
            generation: job.generation,
            result,
            cancelled: job.interrupt.load(Ordering::Relaxed),
        };
        self.active = None;
        completion
    }

    pub(in crate::tui) async fn shutdown(&mut self) -> Result<(), JoinError> {
        self.cancel();
        if let Some(mut job) = self.active.take() {
            let _ = (&mut job.task).await?;
        }
        Ok(())
    }
}
