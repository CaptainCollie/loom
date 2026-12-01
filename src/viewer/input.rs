use std::{
    fs::File,
    io::{self, Cursor, Read, Seek, SeekFrom},
    sync::Arc,
};

use crate::file_metadata::FileVersion;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContentVersion {
    File(FileVersion),
    Snapshot(u64),
}

#[derive(Debug, Clone)]
pub(crate) struct Snapshot {
    pub text: Arc<str>,
    pub identity: u64,
}

impl AsRef<[u8]> for Snapshot {
    fn as_ref(&self) -> &[u8] {
        self.text.as_bytes()
    }
}

pub(crate) enum Stream {
    File(File),
    Snapshot(Cursor<Snapshot>),
}

impl Stream {
    pub(crate) fn file(&self) -> Option<&File> {
        match self {
            Self::File(file) => Some(file),
            Self::Snapshot(_) => None,
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::File(file) => file.read(buffer),
            Self::Snapshot(cursor) => cursor.read(buffer),
        }
    }
}

impl Seek for Stream {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        match self {
            Self::File(file) => file.seek(position),
            Self::Snapshot(cursor) => cursor.seek(position),
        }
    }
}
