pub(crate) mod input;
mod source;
mod worker;

use std::{
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
};

pub(crate) use input::{ContentVersion, Snapshot};
pub(crate) use source::{Hit, Page, View};
use worker::{Client, Command};

#[derive(Debug)]
pub(crate) struct Viewer {
    pub path: PathBuf,
    pub page: Option<Arc<Page>>,
    pub message: Option<String>,
    pub busy: bool,
    pub invalidated: bool,
    pub query: String,
    pub viewport: (usize, usize),
    client: Client,
    request_id: u64,
    pending_view: Option<View>,
    syntax: crate::syntax::Client,
    pub syntax_theme: Option<Arc<syntect::highlighting::Theme>>,
    pub syntax_page: Option<crate::syntax::HighlightedPage>,
    pub syntax_message: Option<String>,
}

impl Viewer {
    pub fn open(path: PathBuf) -> std::io::Result<Self> {
        Self::open_input(path, None, None)
    }

    pub fn open_snapshot(path: PathBuf, snapshot: Snapshot) -> std::io::Result<Self> {
        Self::open_input(path, Some(snapshot), None)
    }

    pub fn open_encoded(path: PathBuf, format: crate::text::Format) -> std::io::Result<Self> {
        Self::open_input(path, None, Some(format))
    }

    fn open_input(
        path: PathBuf,
        snapshot: Option<Snapshot>,
        format: Option<crate::text::Format>,
    ) -> std::io::Result<Self> {
        let client = Client::start(path.clone(), snapshot.clone(), format)?;
        let syntax = crate::syntax::Client::start(path.clone(), snapshot, format)?;
        Ok(Self {
            path,
            page: None,
            message: None,
            busy: false,
            invalidated: false,
            query: String::new(),
            viewport: (0, 0),
            client,
            request_id: 0,
            pending_view: None,
            syntax,
            syntax_theme: Some(crate::syntax::themes::builtin()),
            syntax_page: None,
            syntax_message: None,
        })
    }

    pub fn view(&self) -> View {
        let mut view = self
            .pending_view
            .clone()
            .or_else(|| self.page.as_ref().map(|page| page.view.clone()))
            .unwrap_or(View {
                selected: 1,
                top: 1,
                left: 0,
                height: self.viewport.0,
                width: self.viewport.1,
                hit: None,
            });
        view.height = self.viewport.0.max(1);
        view.width = self.viewport.1.max(1);
        view
    }

    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        if let Some(response) = self.client.poll() {
            if response.id != self.request_id {
                return false;
            }
            changed = true;
            self.busy = false;
            match response.result {
                Ok(page) => {
                    self.busy = !page.complete;
                    self.message = page.notice.clone();
                    if page.complete {
                        self.pending_view = None;
                    }
                    self.page = Some(page);
                    self.request_syntax();
                }
                Err(error) => {
                    self.invalidate(format!("{error}. Waiting for file to become available."));
                }
            }
        }
        if let Some(result) = self.syntax.poll() {
            changed = true;
            match result {
                Ok(page)
                    if self
                        .page
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &page.page)) =>
                {
                    self.syntax_message = page.notice.clone();
                    self.syntax_page = Some(page);
                }
                Ok(_) => {}
                Err(error) => self.syntax_message = Some(error),
            }
        }
        changed
    }

    pub fn set_syntax_theme(&mut self, theme: Option<Arc<syntect::highlighting::Theme>>) {
        self.syntax_page = None;
        self.syntax_theme = theme;
        self.request_syntax();
    }

    fn request_syntax(&mut self) {
        if self.page.as_ref().is_some_and(|page| !page.complete) {
            self.syntax.cancel();
            self.syntax_page = None;
            return;
        }
        if let (Some(page), Some(highlighted)) = (&self.page, &mut self.syntax_page)
            && Arc::ptr_eq(&page.rows, &highlighted.page.rows)
        {
            highlighted.page = page.clone();
            return;
        }
        self.syntax.cancel();
        self.syntax_page = None;
        self.syntax_message = None;
        if let (Some(page), Some(theme)) = (&self.page, &self.syntax_theme) {
            self.syntax.request(page.clone(), theme.clone());
        }
    }

    fn send(&mut self, command: Command) {
        if self.invalidated {
            return;
        }
        self.message = None;
        self.syntax.cancel();
        self.busy = true;
        self.request_id = self.client.request(command);
    }

    pub fn load(&mut self, view: View) {
        if self.invalidated {
            return;
        }
        let mut view = view;
        if let Some(total) = self.page.as_ref().and_then(|page| page.total) {
            view.selected = view.selected.clamp(1, total.max(1));
        }
        self.pending_view = Some(view.clone());
        self.send(Command::Page(view));
    }

    pub fn last(&mut self) {
        self.send(Command::Last(self.view()));
    }

    pub fn search(&mut self, backwards: bool, initial: bool) {
        if self.query.is_empty() {
            self.message = Some("Enter a search query with /".into());
            return;
        }
        self.send(Command::Search {
            query: self.query.clone(),
            backwards,
            initial,
            view: self.view(),
        });
    }

    pub fn cancel(&mut self) {
        self.client.cancel();
        self.syntax.cancel();
        self.busy = false;
        self.pending_view = None;
        self.message = Some("Cancelled".into());
    }

    pub fn invalidate(&mut self, message: String) {
        let mut view = self.view();
        view.hit = None;
        self.cancel();
        self.pending_view = Some(view);
        self.page = None;
        self.invalidated = true;
        self.syntax_page = None;
        self.message = Some(message);
    }

    pub fn reopen(&mut self) -> std::io::Result<()> {
        let mut view = self.view();
        view.hit = None;
        let mut replacement = Self::open(self.path.clone())?;
        replacement.viewport = self.viewport;
        replacement.query = self.query.clone();
        replacement.syntax_theme = self.syntax_theme.clone();
        replacement.pending_view = Some(view.clone());
        self.cancel();
        *self = replacement;
        self.load(view);
        Ok(())
    }

    pub fn needs_reload(&self) -> bool {
        !self.busy && self.page.is_none() && self.pending_view.is_some()
    }

    pub fn restore(&mut self, mut view: View, query: String) {
        view.hit = None;
        self.viewport = (view.height, view.width);
        self.pending_view = Some(view.clone());
        self.query = query;
        self.load(view);
    }

    pub fn progress(&self) -> String {
        let offset = self.client.progress.offset.load(Ordering::Relaxed);
        let length = self.client.progress.length.load(Ordering::Relaxed);
        format!("Reading: {offset}/{length} bytes | Esc cancels")
    }
}
