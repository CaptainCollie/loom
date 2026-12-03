use crate::file_metadata::{self, FileVersion};
use crate::text::{self, columns};
use ignore::{Walk, WalkBuilder};
use regex::{Regex, RegexBuilder};
use std::{
    fs::{self, File, OpenOptions},
    io::{self},
    ops::Range,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread,
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Files,
    Content,
}
#[derive(Clone, Debug)]
pub(crate) struct Options {
    pub root: PathBuf,
    pub query: String,
    pub kind: Kind,
    pub regex: bool,
    pub case_sensitive: bool,
}
#[derive(Clone, Debug)]
pub(crate) struct Hit {
    pub path: PathBuf,
    pub content: Option<ContentHit>,
}
#[derive(Clone, Debug)]
pub(crate) struct ContentHit {
    pub version: FileVersion,
    pub format: text::Format,
    pub line: u64,
    pub bytes: Range<u64>,
    pub column: u64,
    pub end_column: u64,
    pub snippet: String,
    pub ranges: Vec<Range<usize>>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Running,
    Paused,
    PageComplete,
    Finished,
    Failed(String),
}
#[derive(Clone, Debug, Default)]
pub(crate) struct Progress {
    pub files: u64,
    pub skipped: u64,
    pub long_lines: u64,
    pub errors: u64,
    pub decoding_errors: u64,
}
#[derive(Debug)]
pub(crate) struct Event {
    pub generation: u64,
    pub hits: Vec<Hit>,
    pub progress: Progress,
    pub state: State,
}
#[derive(Default, Debug)]
struct Control {
    generation: u64,
    reset: Option<Options>,
    pause: bool,
    more: bool,
    cancel: bool,
    stop: bool,
}
#[derive(Debug)]
pub(crate) struct Client {
    shared: Arc<(Mutex<Control>, Condvar)>,
    events: Receiver<Event>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Client {
    pub fn start() -> io::Result<Self> {
        let shared = Arc::new((Mutex::new(Control::default()), Condvar::new()));
        let (tx, events) = mpsc::sync_channel(8);
        let work = shared.clone();
        let worker = thread::Builder::new()
            .name("loom-search".into())
            .spawn(move || worker(work, tx))?;
        Ok(Self {
            shared,
            events,
            worker: Some(worker),
        })
    }
    pub fn reset(&mut self, options: Options) -> u64 {
        let mut c = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        c.generation = c.generation.wrapping_add(1);
        c.reset = Some(options);
        c.cancel = false;
        c.pause = false;
        c.more = false;
        self.shared.1.notify_one();
        c.generation
    }
    pub fn more(&mut self) {
        let mut c = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        c.more = true;
        self.shared.1.notify_one();
    }
    pub fn pause(&mut self) {
        self.shared
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pause = true;
        self.shared.1.notify_one();
    }
    pub fn resume(&mut self) {
        self.shared
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pause = false;
        self.shared.1.notify_one();
    }
    pub fn cancel(&mut self) {
        let mut c = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        c.generation = c.generation.wrapping_add(1);
        c.reset = None;
        c.cancel = true;
        self.shared.1.notify_one();
    }
    pub fn poll(&mut self) -> Option<Event> {
        let generation = self
            .shared
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation;
        for _ in 0..8 {
            match self.events.try_recv() {
                Ok(e) if e.generation == generation => return Some(e),
                Ok(_) => {}
                Err(_) => return None,
            }
        }
        None
    }
    pub async fn shutdown(&mut self) -> io::Result<()> {
        self.stop();
        if let Some(worker) = self.worker.take() {
            tokio::task::spawn_blocking(move || worker.join())
                .await
                .map_err(io::Error::other)?
                .map_err(|_| io::Error::other("search worker panicked"))?;
        }
        Ok(())
    }
    fn stop(&self) {
        let mut c = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        c.stop = true;
        c.generation = c.generation.wrapping_add(1);
        self.shared.1.notify_one();
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        self.stop();
    }
}
struct Scan {
    options: Options,
    walker: Walk,
    matcher: Regex,
    file: Option<Lines>,
    progress: Progress,
    page: usize,
    state: State,
    generation: u64,
}
struct Lines {
    path: PathBuf,
    reader: text::Reader<File>,
    version: FileVersion,
    line: text::Line,
    number: u64,
    oversized: bool,
    decoding_reported: bool,
    checked: u64,
    eof: bool,
}
impl Scan {
    fn new(options: Options, generation: u64) -> Result<Self, String> {
        if options.query.len() > 65536 {
            return Err("Search query exceeds 64 KiB".into());
        }
        let metadata = fs::symlink_metadata(&options.root).map_err(|e| e.to_string())?;
        if file_metadata::kind(&metadata) != file_metadata::Kind::Directory {
            return Err("Search root is not a regular directory".into());
        }
        fs::read_dir(&options.root).map_err(|e| e.to_string())?;
        let pattern = if options.kind == Kind::Files || !options.regex {
            regex::escape(&options.query)
        } else {
            options.query.clone()
        };
        let matcher = RegexBuilder::new(&pattern)
            .case_insensitive(options.kind == Kind::Files || !options.case_sensitive)
            .size_limit(8 * 1024 * 1024)
            .dfa_size_limit(2 * 1024 * 1024)
            .build()
            .map_err(|e| e.to_string())?;
        let walker = WalkBuilder::new(&options.root)
            .hidden(false)
            .ignore(false)
            .git_global(false)
            .git_exclude(false)
            .git_ignore(true)
            .require_git(false)
            .follow_links(false)
            .sort_by_file_path(|a, b| a.cmp(b))
            .filter_entry(|e| {
                e.file_name() != ".git"
                    && fs::symlink_metadata(e.path()).is_ok_and(|m| {
                        matches!(
                            file_metadata::kind(&m),
                            file_metadata::Kind::File | file_metadata::Kind::Directory
                        )
                    })
            })
            .build();
        Ok(Self {
            options,
            walker,
            matcher,
            file: None,
            progress: Progress::default(),
            page: 0,
            state: State::Running,
            generation,
        })
    }
    fn step(&mut self) -> Option<Hit> {
        if let Some(lines) = self.file.as_mut() {
            match lines.next(&self.matcher, &mut self.progress) {
                Ok(Some(content)) => {
                    return Some(Hit {
                        path: lines.path.clone(),
                        content: Some(content),
                    });
                }
                Ok(None) if !lines.eof => return None,
                Ok(None) => {}
                Err(_) => self.progress.errors += 1,
            }
            self.file = None;
            return None;
        }
        match self.walker.next() {
            None => self.state = State::Finished,
            Some(Err(_)) => self.progress.errors += 1,
            Some(Ok(entry)) => {
                if entry.depth() == 0 {
                    return None;
                }
                let path = entry.into_path();
                let metadata = match fs::symlink_metadata(&path) {
                    Ok(m) => m,
                    Err(_) => {
                        self.progress.errors += 1;
                        return None;
                    }
                };
                if !file_metadata::regular(&metadata) {
                    return None;
                }
                self.progress.files += 1;
                if self.options.kind == Kind::Files {
                    let relative = path
                        .strip_prefix(&self.options.root)
                        .unwrap_or(&path)
                        .to_string_lossy();
                    #[cfg(windows)]
                    let relative = relative.replace('\\', "/");
                    if self.matcher.is_match(&relative) {
                        return Some(Hit {
                            path,
                            content: None,
                        });
                    }
                } else {
                    match Lines::open(path, &metadata) {
                        Ok(Some(lines)) => self.file = Some(lines),
                        Ok(None) => self.progress.skipped += 1,
                        Err(_) => self.progress.errors += 1,
                    }
                }
            }
        }
        None
    }
}
impl Lines {
    fn open(path: PathBuf, metadata: &fs::Metadata) -> io::Result<Option<Self>> {
        let version = FileVersion::from_metadata(metadata);
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.custom_flags(0x00200000);
        }
        let file = options.open(&path)?;
        let opened = file.metadata()?;
        if !file_metadata::regular(&opened) || FileVersion::from_metadata(&opened) != version {
            return Ok(None);
        }
        let reader = text::Reader::new(file, None)?;
        if reader.is_binary() {
            return Ok(None);
        }
        let mut line = text::Line::default();
        line.clear(reader.position());
        Ok(Some(Self {
            path,
            reader,
            version,
            line,
            number: 0,
            oversized: false,
            decoding_reported: false,
            checked: 0,
            eof: false,
        }))
    }
    fn valid(&self) -> bool {
        self.reader.get_ref().metadata().is_ok_and(|m| {
            file_metadata::regular(&m) && FileVersion::from_metadata(&m) == self.version
        }) && fs::symlink_metadata(&self.path).is_ok_and(|m| {
            file_metadata::regular(&m) && FileVersion::from_metadata(&m) == self.version
        })
    }
    fn next(&mut self, matcher: &Regex, progress: &mut Progress) -> io::Result<Option<ContentHit>> {
        if self.reader.position().saturating_sub(self.checked) >= 65536 {
            self.checked = self.reader.position();
            if !self.valid() {
                self.eof = true;
                progress.skipped += 1;
                return Ok(None);
            }
        }
        let begin = self.reader.position();
        while self.reader.position().saturating_sub(begin) < 65536 {
            let character = self.reader.next()?;
            if !self.decoding_reported
                && (self.reader.has_replacements() || self.reader.format().uncertain)
            {
                self.decoding_reported = true;
                progress.decoding_errors += 1;
            }
            let Some(character) = character else {
                self.eof = true;
                return if self.line.as_str().is_empty() && !self.oversized {
                    Ok(None)
                } else {
                    Ok(self.finish_line(matcher, progress, false))
                };
            };
            if character.ch == '\n' {
                return Ok(self.finish_line(matcher, progress, true));
            }
            if !self.oversized {
                if self.line.as_str().len() + character.ch.len_utf8() > 1024 * 1024 {
                    self.oversized = true;
                    self.line.clear(self.reader.position());
                } else {
                    self.line.push(character);
                }
            }
        }
        Ok(None)
    }
    fn finish_line(
        &mut self,
        matcher: &Regex,
        progress: &mut Progress,
        newline: bool,
    ) -> Option<ContentHit> {
        self.number += 1;
        if self.oversized {
            self.oversized = false;
            self.line.clear(self.reader.position());
            progress.long_lines += 1;
            return None;
        }
        if newline && self.line.as_str().ends_with('\r') {
            self.line.pop();
        }
        let text = self.line.as_str();
        let result = matcher.find(text).map(|first| {
            let (snippet, ranges) = snippet(text, matcher, first.start());
            ContentHit {
                version: self.version,
                format: self.reader.format(),
                line: self.number,
                bytes: self.line.source(first.start()..first.end()),
                column: columns(&text[..first.start()]),
                end_column: columns(&text[..first.end()]),
                snippet,
                ranges,
            }
        });
        self.line.clear(self.reader.position());
        if result.is_some() && !self.valid() {
            self.eof = true;
            progress.skipped += 1;
            return None;
        }
        result
    }
}
fn snippet(text: &str, matcher: &Regex, first: usize) -> (String, Vec<Range<usize>>) {
    let chars: Vec<usize> = text
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(text.len()))
        .collect();
    let index = chars.partition_point(|&i| i < first);
    let begin = index.saturating_sub(32);
    let end = (begin + 256).min(chars.len() - 1);
    // Keep the window on grapheme boundaries so a split emoji cannot alter tab stops.
    let start = text
        .grapheme_indices(true)
        .map(|(i, _)| i)
        .take_while(|&i| i <= chars[begin])
        .last()
        .unwrap_or(0);
    let stop = text
        .grapheme_indices(true)
        .map(|(i, _)| i)
        .find(|&i| i >= chars[end])
        .unwrap_or(text.len());
    let ranges: Vec<Range<usize>> = matcher
        .find_iter(text)
        .take_while(|m| m.start() <= stop)
        .filter_map(|m| {
            let a = m.start().max(start);
            let b = m.end().min(stop);
            (a <= b && m.end() >= start && m.start() <= stop).then_some((a - start)..(b - start))
        })
        .collect();
    let raw = &text[start..stop];
    let mut visible = String::new();
    let mut mapping = vec![0; raw.len() + 1];
    let mut column = columns(&text[..start]);
    for (offset, grapheme) in raw.grapheme_indices(true) {
        let width = text::cell_width(grapheme, column);
        for (index, ch) in grapheme.char_indices() {
            mapping[offset + index] = visible.len();
            if ch == '\t' {
                visible.extend(std::iter::repeat_n(' ', width as usize));
            } else if ch.is_control() {
                visible.push('\u{fffd}');
            } else {
                visible.push(ch);
            }
            mapping[offset + index + ch.len_utf8()] = visible.len();
        }
        column += width;
    }
    let limit = visible
        .char_indices()
        .nth(256)
        .map_or(visible.len(), |(i, _)| i);
    visible.truncate(limit);
    (
        visible,
        ranges
            .into_iter()
            .filter_map(|r| {
                let start = mapping[r.start];
                let end = mapping[r.end].min(limit);
                (start <= end).then_some(start..end)
            })
            .collect(),
    )
}
fn worker(shared: Arc<(Mutex<Control>, Condvar)>, tx: SyncSender<Event>) {
    let mut scan: Option<Scan> = None;
    let mut pending: Option<Event> = None;
    let mut hits = Vec::new();
    let mut last = Instant::now();
    let mut reported: Option<State> = None;
    loop {
        let mut c = shared.0.lock().unwrap_or_else(|e| e.into_inner());
        if c.stop {
            break;
        }
        let retired = if c.cancel {
            let retired = scan.take();
            pending = None;
            hits.clear();
            c.cancel = false;
            reported = None;
            retired
        } else {
            None
        };
        if let Some(options) = c.reset.take() {
            let generation = c.generation;
            drop(c);
            drop(retired);
            hits.clear();
            pending = None;
            reported = None;
            scan = match Scan::new(options, generation) {
                Ok(s) => Some(s),
                Err(message) => {
                    pending = Some(Event {
                        generation,
                        hits: vec![],
                        progress: Progress::default(),
                        state: State::Failed(message),
                    });
                    None
                }
            };
            continue;
        }
        if let Some(s) = scan.as_mut() {
            if c.more {
                if s.state == State::PageComplete {
                    s.page = 0;
                    s.state = State::Running;
                    c.pause = false;
                }
                if s.state == State::Paused {
                    s.state = State::Running;
                    c.pause = false;
                }
                c.more = false;
            }
            if c.pause && s.state == State::Running {
                s.state = State::Paused;
            } else if !c.pause && s.state == State::Paused {
                s.state = State::Running;
            }
        }
        drop(c);
        drop(retired);
        if let Some(event) = pending.take() {
            match tx.try_send(event) {
                Ok(()) => {}
                Err(TrySendError::Full(event)) => {
                    pending = Some(event);
                    thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(TrySendError::Disconnected(_)) => break,
            }
        }
        if let Some(s) = scan.as_mut() {
            if s.state == State::Running
                && let Some(hit) = s.step()
            {
                hits.push(hit);
                s.page += 1;
                if s.page == 1000 {
                    s.state = State::PageComplete;
                }
            }
            if hits.len() >= 64
                || (s.state == State::Running && last.elapsed() >= Duration::from_millis(50))
                || reported.as_ref() != Some(&s.state)
            {
                pending = Some(Event {
                    generation: s.generation,
                    hits: std::mem::take(&mut hits),
                    progress: s.progress.clone(),
                    state: s.state.clone(),
                });
                reported = Some(s.state.clone());
                last = Instant::now();
                continue;
            }
            if s.state == State::Running {
                continue;
            }
        }
        let c = shared.0.lock().unwrap_or_else(|e| e.into_inner());
        let _ = shared.1.wait_timeout(c, Duration::from_millis(25));
    }
}
