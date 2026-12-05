use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
};

use regex_cursor::{
    Input,
    engines::meta::Regex,
    regex_automata::{
        PatternID,
        util::{
            captures::{Captures, GroupInfo},
            syntax,
        },
    },
};
use ropey::{Rope, RopeBuilder};

#[derive(Debug, Clone, Default)]
pub(crate) struct Options {
    pub query: String,
    pub regex: bool,
    pub case_sensitive: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Direction {
    Keep,
    Next,
    Previous,
}

#[derive(Debug, Clone)]
pub(crate) enum Operation {
    Scan(Direction),
    ReplaceOne(String),
    ReplaceAll(String),
}

#[derive(Debug, Clone)]
pub(crate) struct Request {
    pub text: Rope,
    pub revision: u64,
    pub options: Options,
    pub operation: Operation,
    pub active: Option<Range<usize>>,
    pub caret: usize,
    pub visible: Vec<Range<usize>>,
    pub newline: &'static str,
}

#[derive(Debug)]
pub(crate) struct Matches {
    pub count: u64,
    pub ordinal: u64,
    pub active: Option<Range<usize>>,
    pub visible: Vec<Range<usize>>,
}

#[derive(Debug)]
pub(crate) struct Replacement {
    pub text: Rope,
    pub count: u64,
    pub first: usize,
    pub all: bool,
    pub caret: usize,
}

#[derive(Debug)]
pub(crate) enum Output {
    Matches(Matches),
    Replacement(Replacement),
}

#[derive(Debug)]
struct Work {
    id: u64,
    request: Request,
    cancelled: Arc<AtomicBool>,
}

#[derive(Debug)]
pub(crate) struct Response {
    pub revision: u64,
    pub result: Result<Output, String>,
}

#[derive(Debug)]
pub(crate) struct Client {
    requests: SyncSender<Work>,
    results: Receiver<(u64, Response)>,
    cancellation: Arc<AtomicBool>,
    pending: Option<Work>,
    generation: u64,
}

impl Client {
    pub fn start() -> std::io::Result<Self> {
        let (requests, incoming) = mpsc::sync_channel::<Work>(1);
        let (outgoing, results) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("loom-editor-search".into())
            .spawn(move || {
                while let Ok(work) = incoming.recv() {
                    if work.cancelled.load(Ordering::Relaxed) {
                        continue;
                    }
                    let revision = work.request.revision;
                    let result = execute(&work.request, &work.cancelled);
                    if !work.cancelled.load(Ordering::Relaxed)
                        && outgoing
                            .send((work.id, Response { revision, result }))
                            .is_err()
                    {
                        break;
                    }
                }
            })?;
        Ok(Self {
            requests,
            results,
            cancellation: Arc::new(AtomicBool::new(false)),
            pending: None,
            generation: 0,
        })
    }
    pub fn cancel(&mut self) {
        self.cancellation.store(true, Ordering::Relaxed);
        self.generation += 1;
        self.pending = None;
    }
    pub fn request(&mut self, request: Request) {
        self.cancel();
        self.cancellation = Arc::new(AtomicBool::new(false));
        self.pending = Some(Work {
            id: self.generation,
            request,
            cancelled: self.cancellation.clone(),
        });
        self.flush();
    }
    fn flush(&mut self) {
        if let Some(work) = self.pending.take()
            && let Err(mpsc::TrySendError::Full(work)) = self.requests.try_send(work)
        {
            self.pending = Some(work);
        }
    }
    pub fn poll(&mut self) -> Option<Response> {
        self.flush();
        let mut latest = None;
        while let Ok((id, response)) = self.results.try_recv() {
            if id == self.generation {
                latest = Some(response);
            }
        }
        latest
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn execute(request: &Request, cancelled: &AtomicBool) -> Result<Output, String> {
    if request.options.query.is_empty() {
        return Err("Enter a search query".into());
    }
    if request.options.query.len() > 64 * 1024 {
        return Err("Query exceeds 64 KiB".into());
    }
    let pattern = if request.options.regex {
        request.options.query.clone()
    } else {
        regex::escape(&request.options.query)
    };
    let regex = Regex::builder()
        .syntax(
            syntax::Config::new()
                .case_insensitive(!request.options.case_sensitive)
                .crlf(true),
        )
        .build(&pattern)
        .map_err(|error| error.to_string())?;
    match &request.operation {
        Operation::Scan(direction) => {
            scan(&regex, request, *direction, cancelled).map(Output::Matches)
        }
        Operation::ReplaceOne(replacement) | Operation::ReplaceAll(replacement) => {
            let all = matches!(request.operation, Operation::ReplaceAll(_));
            replace(&regex, request, replacement, all, cancelled).map(Output::Replacement)
        }
    }
}

fn scan(
    regex: &Regex,
    request: &Request,
    direction: Direction,
    cancelled: &AtomicBool,
) -> Result<Matches, String> {
    let text = &request.text;
    let active = request
        .active
        .as_ref()
        .map(|range| text.char_to_byte(range.start)..text.char_to_byte(range.end));
    let caret = text.char_to_byte(request.caret.min(text.len_chars()));
    let visible: Vec<_> = request
        .visible
        .iter()
        .map(|range| text.char_to_byte(range.start)..text.char_to_byte(range.end))
        .collect();
    let mut count = 0;
    let mut first = None;
    let mut last = None;
    let mut previous = None;
    let mut next = None;
    let mut current = None;
    let mut anchor = None;
    let mut before_anchor = None;
    let mut ranges = Vec::new();
    for found in regex.find_iter(Input::new(text)) {
        if cancelled.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        count += 1;
        let range = found.range();
        let item = (count, range.clone());
        first.get_or_insert_with(|| item.clone());
        if current.is_some() && next.is_none() {
            next = Some(item.clone());
        }
        if active.as_ref() == Some(&range) {
            previous = last.clone();
            current = Some(item.clone());
        }
        if anchor.is_none() && range.start >= caret {
            anchor = Some(item.clone());
        }
        if range.start < caret {
            before_anchor = Some(item.clone());
        }
        let visible_index = visible.partition_point(|view| view.end < range.start);
        if ranges.len() < 4096
            && visible
                .get(visible_index)
                .is_some_and(|view| range.start <= view.end && range.end >= view.start)
        {
            ranges.push(text.byte_to_char(range.start)..text.byte_to_char(range.end));
        }
        last = Some(item);
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let selected = match (direction, current) {
        (Direction::Keep, Some(current)) => Some(current),
        (Direction::Next, Some(_)) => next.or_else(|| first.clone()),
        (Direction::Previous, Some(_)) => previous.or_else(|| last.clone()),
        (Direction::Previous, None) => before_anchor.or(last),
        _ => anchor.or(first),
    };
    Ok(Matches {
        count,
        ordinal: selected.as_ref().map_or(0, |item| item.0),
        active: selected
            .map(|(_, range)| text.byte_to_char(range.start)..text.byte_to_char(range.end)),
        visible: ranges,
    })
}

#[derive(Debug)]
enum Part {
    Literal(String),
    Group(usize),
}

fn template(
    value: &str,
    regex: bool,
    groups: &GroupInfo,
    newline: &str,
) -> Result<Vec<Part>, String> {
    if !regex {
        return Ok(vec![Part::Literal(value.into())]);
    }
    let mut parts = Vec::new();
    let mut literal = String::new();
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some('n') => literal.push_str(newline),
                Some('t') => literal.push('\t'),
                Some('\\') => literal.push('\\'),
                _ => return Err("Replacement supports \\n, \\t and \\\\ escapes".into()),
            },
            '$' => {
                if chars.peek() == Some(&'$') {
                    chars.next();
                    literal.push('$');
                    continue;
                }
                let braced = chars.peek() == Some(&'{');
                if braced {
                    chars.next();
                }
                let mut name = String::new();
                if braced {
                    while chars.peek().is_some_and(|ch| *ch != '}') {
                        if let Some(ch) = chars.next() {
                            name.push(ch);
                        }
                    }
                } else {
                    while chars
                        .peek()
                        .is_some_and(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
                    {
                        if let Some(ch) = chars.next() {
                            name.push(ch);
                        }
                    }
                }
                if name.is_empty() || (braced && chars.next() != Some('}')) {
                    return Err("Invalid replacement capture; use $$ for a dollar sign".into());
                }
                let index = name
                    .parse::<usize>()
                    .ok()
                    .filter(|&index| index < groups.group_len(PatternID::ZERO))
                    .or_else(|| groups.to_index(PatternID::ZERO, &name))
                    .ok_or_else(|| format!("Unknown capture: {name}"))?;
                if !literal.is_empty() {
                    parts.push(Part::Literal(std::mem::take(&mut literal)));
                }
                parts.push(Part::Group(index));
            }
            _ => literal.push(ch),
        }
    }
    if !literal.is_empty() {
        parts.push(Part::Literal(literal));
    }
    Ok(parts)
}

fn append(builder: &mut RopeBuilder, text: &Rope, bytes: Range<usize>) {
    for chunk in text.byte_slice(bytes).chunks() {
        builder.append(chunk);
    }
}

fn expand(builder: &mut RopeBuilder, parts: &[Part], captures: &Captures, text: &Rope) {
    for part in parts {
        match part {
            Part::Literal(value) => builder.append(value),
            Part::Group(index) => {
                if let Some(span) = captures.get_group(*index) {
                    append(builder, text, span.range());
                }
            }
        }
    }
}

fn replace(
    regex: &Regex,
    request: &Request,
    value: &str,
    all: bool,
    cancelled: &AtomicBool,
) -> Result<Replacement, String> {
    let text = &request.text;
    let parts = template(
        value,
        request.options.regex,
        regex.group_info(),
        request.newline,
    )?;
    let active = request
        .active
        .as_ref()
        .map(|range| text.char_to_byte(range.start)..text.char_to_byte(range.end));
    if !all && active.is_none() {
        return Err("Select a match first".into());
    }
    let mut builder = RopeBuilder::new();
    let mut offset = 0;
    let mut count = 0;
    let mut first = 0;
    let mut caret = 0;
    for captures in regex.captures_iter(Input::new(text)) {
        if cancelled.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        let Some(found) = captures.get_match() else {
            continue;
        };
        let range = found.range();
        if !all && active.as_ref() != Some(&range) {
            continue;
        }
        if count == 0 {
            first = text.byte_to_char(range.start);
        }
        append(&mut builder, text, offset..range.start);
        expand(&mut builder, &parts, &captures, text);
        if !all {
            let inserted: usize = parts
                .iter()
                .map(|part| match part {
                    Part::Literal(value) => value.chars().count(),
                    Part::Group(index) => captures.get_group(*index).map_or(0, |span| {
                        text.byte_to_char(span.end) - text.byte_to_char(span.start)
                    }),
                })
                .sum();
            caret = first + inserted;
            if range.is_empty() && inserted == 0 {
                caret = caret.saturating_add(1);
            }
        }
        offset = range.end;
        count += 1;
        if !all {
            break;
        }
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    append(&mut builder, text, offset..text.len_bytes());
    Ok(Replacement {
        text: builder.finish(),
        count,
        first,
        all,
        caret,
    })
}
