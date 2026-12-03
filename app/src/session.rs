use crate::{
    config::Config,
    workspace::{WorkspaceLock, Workspaces},
};
use anyhow::Result;
use ratatui::layout::Rect;
use std::time::Instant;

#[derive(Clone, Copy, PartialEq)]
pub enum View {
    Manager,
    Overview,
    Primary,
    Editor,
    Shell,
}

impl View {
    /// The child terminal a view shows, if it shows one at all.
    pub fn pane(self) -> Option<Pane> {
        match self {
            Self::Primary => Some(Pane::Primary),
            Self::Editor => Some(Pane::Editor),
            Self::Shell => Some(Pane::Shell),
            Self::Manager | Self::Overview => None,
        }
    }
}

/// The terminals a ticket can own. Indexing [`TicketSession::children`] by this
/// keeps every traversal in one place instead of naming the three slots by hand.
#[derive(Clone, Copy, PartialEq)]
pub enum Pane {
    Primary,
    Editor,
    Shell,
}

impl Pane {
    pub const ALL: [Self; 3] = [Self::Primary, Self::Editor, Self::Shell];

    pub fn view(self) -> View {
        match self {
            Self::Primary => View::Primary,
            Self::Editor => View::Editor,
            Self::Shell => View::Shell,
        }
    }
}

/// Prepared once per ticket. Workers wait here; the UI only reads ready state.
pub struct SessionContext {
    pub workspaces: std::sync::Arc<Workspaces>,
    ready: std::sync::OnceLock<Result<PreparedSession, String>>,
}

pub struct PreparedSession {
    pub config: Config,
    pub _lock: WorkspaceLock,
}

impl SessionContext {
    pub fn wait(&self, cancel: &std::sync::atomic::AtomicBool) -> Result<&PreparedSession> {
        loop {
            anyhow::ensure!(
                !cancel.load(std::sync::atomic::Ordering::Relaxed),
                "Operation cancelled"
            );
            if let Some(result) = self.ready.get() {
                return result
                    .as_ref()
                    .map_err(|error| anyhow::anyhow!(error.clone()));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

pub struct TicketSession {
    pub config: Config,
    pub children: [Option<crate::pane::Terminal>; 3],
    pub starting_at: Option<Instant>,
    pub last: View,
    pub context: std::sync::Arc<SessionContext>,
    preparation: Option<crate::background::Task<()>>,
}

impl TicketSession {
    pub fn new(
        config: Config,
        issue: linear::Issue,
        workspaces: std::sync::Arc<Workspaces>,
    ) -> Self {
        let context = std::sync::Arc::new(SessionContext {
            workspaces,
            ready: std::sync::OnceLock::new(),
        });
        let worker_context = context.clone();
        let mut prepared_config = config.clone();
        let preparation = crate::background::Task::spawn(move |_| {
            let result = (|| {
                let workspaces = &worker_context.workspaces;
                let record = workspaces.ensure(&issue.id, &issue.identifier)?;
                let lock = workspaces.lock(&record)?;
                prepared_config.cwd = record.path;
                if prepared_config.resume.is_none() && !prepared_config.new_conversation {
                    prepared_config.resume =
                        workspaces.conversation(&issue.id, prepared_config.agent.name())?;
                }
                Ok(PreparedSession {
                    config: prepared_config,
                    _lock: lock,
                })
            })();
            let _ = worker_context
                .ready
                .set(result.map_err(|error: anyhow::Error| format!("{error:#}")));
            Ok(())
        });
        Self {
            config,
            children: [None, None, None],
            starting_at: None,
            last: View::Primary,
            context,
            preparation: Some(preparation),
        }
    }

    pub fn pane(&self, pane: Pane) -> Option<&crate::pane::Terminal> {
        self.children[pane as usize].as_ref()
    }

    pub fn child(&self, view: View) -> Option<&crate::pane::Terminal> {
        self.pane(view.pane()?)
    }

    pub fn pane_view(&self, view: View) -> View {
        if view == View::Manager {
            self.last
        } else {
            view
        }
    }

    pub fn has_content(&self) -> bool {
        self.child(self.last).is_some()
    }

    pub fn has_children(&self) -> bool {
        self.preparation.is_some() || self.children.iter().any(Option::is_some)
    }

    pub fn protected(&self) -> bool {
        self.pane(Pane::Editor).is_some()
            || self.pane(Pane::Shell).is_some()
            || (self.config.protect_child && self.pane(Pane::Primary).is_some())
    }

    pub fn open_pane(
        &mut self,
        pane: Pane,
        area: Rect,
        issue: &linear::Issue,
        paste: bool,
    ) -> Result<()> {
        if let Some(child) = self.pane(pane) {
            if pane == Pane::Primary && paste && self.config.agent_mode {
                child.send(crate::pane::Input::Ticket(issue.clone()))?;
            }
            return Ok(());
        }
        if pane == Pane::Primary {
            self.starting_at = Some(Instant::now());
        }
        let resume = self.config.resume.clone();
        self.children[pane as usize] = Some(crate::pane::Terminal::start(
            self.context.clone(),
            pane,
            area,
            issue.clone(),
            paste,
            resume,
        ));
        Ok(())
    }

    pub fn poll_preparation(&mut self) -> Result<bool> {
        let Some(result) = self
            .preparation
            .as_mut()
            .and_then(crate::background::Task::poll)
        else {
            return Ok(false);
        };
        self.preparation = None;
        if let Err(error) = result {
            let _ = self.context.ready.set(Err(format!("{error:#}")));
        }
        let prepared = self
            .context
            .ready
            .get()
            .expect("preparation completed")
            .as_ref()
            .map_err(|error| anyhow::anyhow!(error.clone()))?;
        self.config = prepared.config.clone();
        Ok(true)
    }

    /// Called after the terminal UI closes, or by a cleanup worker.
    pub fn shutdown(&mut self) -> Result<()> {
        for child in self.children.iter().flatten() {
            child.cancel();
        }
        let mut error = None;
        for child in &mut self.children {
            if let Some(child) = child.take()
                && let Err(e) = child.finish()
            {
                error.get_or_insert(e);
            }
        }
        if let Some(task) = self.preparation.take()
            && let Err(e) = task.finish()
        {
            error.get_or_insert(e);
        }
        error.map_or(Ok(()), Err)
    }
}

/// The area a child terminal occupies at a given host size.
pub fn content_area(size: (u16, u16), sidebar_visible: bool) -> Rect {
    ui::areas(Rect::new(0, 0, size.0, size.1), sidebar_visible).content
}
