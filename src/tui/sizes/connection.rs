use super::{
    cache::WatchId,
    watch::Guard,
    worker::{self, Progress, Scan},
};
use std::{
    io,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Debug)]
pub(super) struct Request {
    pub parent: PathBuf,
    pub selected: PathBuf,
    pub parent_ready: bool,
    pub parent_rejected: bool,
    pub fallback_ready: bool,
    pub id: WatchId,
}

#[derive(Debug)]
pub(super) struct Connection {
    pub watcher: Option<Guard>,
    pub baseline: Option<Scan>,
    pub rejected: Option<PathBuf>,
    pub warning: Option<String>,
}

pub(super) fn prepare(
    input: Request,
    cancelled: &AtomicBool,
    progress: &Progress,
) -> io::Result<Connection> {
    let mut rejected = input.parent_rejected;
    let mut parent_ready = input.parent_ready;
    if !rejected && !parent_ready {
        parent_ready = worker::scan(&input.parent, false, cancelled, progress)
            .is_ok_and(|scan| scan.root.complete);
        rejected = !parent_ready;
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
    }
    let rejected = (rejected && !input.parent_rejected).then_some(input.parent.clone());
    let mut output = Connection {
        watcher: None,
        baseline: None,
        rejected,
        warning: None,
    };
    let (root, verify) = if parent_ready {
        (input.parent, true)
    } else if input.fallback_ready {
        (input.selected, false)
    } else {
        return Ok(output);
    };
    match Guard::start(&root, input.id) {
        Ok(watcher) => {
            if verify {
                match worker::scan(&root, false, cancelled, progress) {
                    Ok(scan) if scan.root.complete => output.baseline = Some(scan),
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
                    Err(error) => output.warning = Some(format!("Scope verification: {error}")),
                }
            }
            output.watcher = Some(watcher);
        }
        Err(error) => output.warning = Some(format!("Watching unavailable: {error}")),
    }
    Ok(output)
}
