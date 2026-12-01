use std::{collections::VecDeque, path::PathBuf};
use tokio::task::JoinHandle;

use super::{
    App, Mode,
    theme_store::{self, ThemeId},
};
use crate::syntax::themes::{self, Selection};

#[derive(Debug)]
enum Choice {
    Icons(ThemeId),
    Syntax(Selection),
}
impl Choice {
    fn same_kind(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
    fn save(&self, directory: &std::path::Path) -> anyhow::Result<()> {
        match self {
            Self::Icons(id) => theme_store::save_selection(directory, id),
            Self::Syntax(selection) => themes::save_selection(directory, selection),
        }
    }
}

#[derive(Debug)]
struct Request {
    directory: PathBuf,
    choice: Choice,
}
#[derive(Debug)]
struct Job {
    choice: Choice,
    task: JoinHandle<anyhow::Result<()>>,
}

#[derive(Debug, Default)]
pub(super) struct Preferences {
    active: Option<Job>,
    pending: VecDeque<Request>,
}
pub(super) struct Completion {
    syntax: bool,
    result: Result<(), String>,
}

impl Preferences {
    pub fn save_icons(&mut self, directory: PathBuf, id: ThemeId) {
        self.request(Request {
            directory,
            choice: Choice::Icons(id),
        });
    }
    pub fn save_syntax(&mut self, directory: PathBuf, selection: Selection) {
        self.request(Request {
            directory,
            choice: Choice::Syntax(selection),
        });
    }
    fn request(&mut self, request: Request) {
        self.pending
            .retain(|pending| !pending.choice.same_kind(&request.choice));
        self.pending.push_back(request);
        self.start_next();
    }
    fn start_next(&mut self) {
        if self.active.is_some() {
            return;
        }
        let Some(request) = self.pending.pop_front() else {
            return;
        };
        let choice = match &request.choice {
            Choice::Icons(id) => Choice::Icons(id.clone()),
            Choice::Syntax(selection) => Choice::Syntax(selection.clone()),
        };
        let task = tokio::task::spawn_blocking(move || request.choice.save(&request.directory));
        self.active = Some(Job { choice, task });
    }
    pub async fn next(&mut self) -> Completion {
        let Some(job) = &mut self.active else {
            return std::future::pending().await;
        };
        let result = (&mut job.task).await;
        let Some(job) = self.active.take() else {
            return std::future::pending().await;
        };
        let superseded = self
            .pending
            .iter()
            .any(|request| request.choice.same_kind(&job.choice));
        self.start_next();
        Completion {
            syntax: matches!(job.choice, Choice::Syntax(_)),
            result: if superseded {
                Ok(())
            } else {
                result
                    .map_err(|error| error.to_string())
                    .and_then(|result| result.map_err(|error| format!("{error:#}")))
            },
        }
    }
    pub async fn shutdown(&mut self) -> anyhow::Result<()> {
        let mut error = None;
        while self.active.is_some() {
            let completion = self.next().await;
            if let Err(message) = completion.result {
                error = Some(message);
            }
        }
        error.map_or(Ok(()), |message| Err(anyhow::anyhow!(message)))
    }
}

impl App {
    pub(super) fn apply_preference_save(&mut self, completion: Completion) {
        if let Err(error) = completion.result {
            let message = format!(
                "Theme applied for this session, but selection could not be saved: {error}"
            );
            if completion.syntax
                && let Mode::Read(reader) = &mut self.mode
            {
                reader.viewer.message = Some(message);
            } else {
                self.error = Some(message);
            }
        }
    }
}
