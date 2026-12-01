use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::Result;
use serde::Serialize;

pub(crate) fn save(directory: &Path, name: &str, value: &impl Serialize) -> Result<()> {
    static ID: AtomicU64 = AtomicU64::new(0);
    let data = serde_json::to_vec(value)?;
    let (temporary, mut file) = loop {
        let path = directory.join(format!(
            "{name}-{}-{}.tmp",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => break (path, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    };
    let result = (|| -> Result<()> {
        file.write_all(&data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, directory.join(name))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}
