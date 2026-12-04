use crate::{
    background::Task,
    config::Config,
    session::{Pane, SessionContext},
    ticket::PendingPaste,
};
use anyhow::{Context, Result};
use crossterm::{
    cursor::SetCursorStyle,
    event::{KeyEvent, MouseEvent},
};
use ratatui::layout::Rect;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    time::Duration,
};
use terminal::{input, pty::Session};

pub enum Input {
    Key(KeyEvent),
    Paste(String),
    Mouse(MouseEvent),
    Resize(u16, u16),
    Ticket(linear::Issue),
    Active(bool),
}

enum Event {
    Ready(Config),
    Notice(String),
}

struct Snapshot {
    screen: vt100::Screen,
    cursor_style: SetCursorStyle,
}

/// Owns display state only. Its worker owns the PTY and all process operations.
pub struct Terminal {
    pub screen: vt100::Screen,
    pub cursor_style: SetCursorStyle,
    pub config: Option<Config>,
    pub notices: Vec<String>,
    input: Sender<Input>,
    snapshots: Arc<Mutex<Option<Snapshot>>>,
    events: Receiver<Event>,
    task: Option<Task<()>>,
    active: bool,
}

impl Terminal {
    pub fn start(
        context: Arc<SessionContext>,
        pane: Pane,
        area: Rect,
        issue: linear::Issue,
        paste: bool,
        resume: Option<String>,
    ) -> Self {
        let (input, receiver) = mpsc::channel();
        let (events_tx, events) = mpsc::channel();
        let snapshots = Arc::new(Mutex::new(None));
        let worker_snapshots = snapshots.clone();
        let task = Task::spawn(move |cancel| {
            let result = (|| {
                let mut config = context.wait(&cancel)?.config.clone();
                if resume.is_some() {
                    config.resume = resume;
                    config.new_conversation = false;
                }
                let mut pending_paste = None;
                if pane == Pane::Primary && config.agent_mode {
                    let seed = paste && (config.resume.is_none() || config.new_conversation);
                    crate::agent_session::prepare(&mut config, cancel.clone())?;
                    if let Some(id) = &config.resume {
                        context
                            .workspaces
                            .save_conversation(&issue.id, config.agent.name(), id)?;
                    }
                    config.new_conversation = false;
                    pending_paste = seed.then(|| PendingPaste::new(&issue));
                }
                anyhow::ensure!(!cancel.load(Ordering::Relaxed), "Operation cancelled");
                let command = match pane {
                    Pane::Primary => config.command.clone(),
                    Pane::Editor => config.editor.command(),
                    Pane::Shell => {
                        vec![std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into())]
                    }
                };
                let mut session = Session::spawn(&command, &config.cwd, area.width, area.height)?;
                let _ = events_tx.send(Event::Ready(config));
                let result = run(
                    &mut session,
                    receiver,
                    &worker_snapshots,
                    &cancel,
                    pending_paste,
                    &events_tx,
                );
                let shutdown = session.shutdown();
                result.and(shutdown)
            })();
            if cancel.load(Ordering::Relaxed) {
                Ok(())
            } else {
                result
            }
        });
        Self {
            screen: vt100::Parser::new(area.height.max(1), area.width.max(1), 0)
                .screen()
                .clone(),
            cursor_style: SetCursorStyle::DefaultUserShape,
            config: None,
            notices: Vec::new(),
            input,
            snapshots,
            events,
            task: Some(task),
            active: true,
        }
    }

    pub fn send(&self, input: Input) -> Result<()> {
        self.input.send(input).context("Terminal stopped")
    }

    pub fn set_active(&mut self, active: bool) {
        if self.active != active {
            self.active = active;
            let _ = self.send(Input::Active(active));
        }
    }

    pub fn poll(&mut self) -> Result<(bool, bool)> {
        let mut changed = false;
        // A busy parser must never hold up input or drawing.
        if let Ok(mut snapshot) = self.snapshots.try_lock()
            && let Some(snapshot) = snapshot.take()
        {
            self.screen = snapshot.screen;
            self.cursor_style = snapshot.cursor_style;
            changed = true;
        }
        for event in self.events.try_iter() {
            match event {
                Event::Ready(config) => self.config = Some(config),
                Event::Notice(message) => self.notices.push(message),
            }
            changed = true;
        }
        if let Some(result) = self.task.as_mut().and_then(Task::poll) {
            self.task = None;
            result?;
            return Ok((true, true));
        }
        Ok((changed, false))
    }

    pub fn cancel(&self) {
        if let Some(task) = &self.task {
            task.cancel();
        }
    }

    pub fn finish(mut self) -> Result<()> {
        self.cancel();
        self.task.take().map_or(Ok(()), Task::finish)
    }
}

fn run(
    session: &mut Session,
    receiver: Receiver<Input>,
    snapshots: &Mutex<Option<Snapshot>>,
    cancel: &AtomicBool,
    mut paste: Option<PendingPaste>,
    events: &Sender<Event>,
) -> Result<()> {
    while !cancel.load(Ordering::Relaxed) {
        match receiver.recv_timeout(Duration::from_millis(8)) {
            Ok(command) => handle_input(session, command, cancel, &mut paste)?,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        // Bound each batch so continuous input cannot starve screen updates.
        for command in receiver.try_iter().take(63) {
            handle_input(session, command, cancel, &mut paste)?;
        }
        if let Some(pending) = &paste {
            match pending.poll_with_cancel(session, cancel) {
                Ok(false) => {}
                Ok(true) => paste = None,
                Err(error) => {
                    let _ = events.send(Event::Notice(error.to_string()));
                    paste = None;
                }
            }
        }
        if session.changed.swap(false, Ordering::Relaxed) {
            let parser = session.parser.lock().unwrap_or_else(|e| e.into_inner());
            *snapshots.lock().unwrap_or_else(|e| e.into_inner()) = Some(Snapshot {
                screen: parser.screen().clone(),
                cursor_style: parser.callbacks().cursor_style,
            });
        }
        if let Some(error) = session
            .reader_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            anyhow::bail!("Terminal output failed: {error}");
        }
        if session.poll_exit()? {
            break;
        }
    }
    Ok(())
}

fn handle_input(
    session: &Session,
    command: Input,
    cancel: &AtomicBool,
    paste: &mut Option<PendingPaste>,
) -> Result<()> {
    let bytes = match command {
        Input::Key(key) => {
            let parser = session.parser.lock().unwrap_or_else(|e| e.into_inner());
            input::encode(key, parser.screen().application_cursor())
        }
        Input::Paste(text) => {
            let parser = session.parser.lock().unwrap_or_else(|e| e.into_inner());
            input::paste(&text, parser.screen().bracketed_paste())
        }
        Input::Mouse(mouse) => {
            let mut parser = session.parser.lock().unwrap_or_else(|e| e.into_inner());
            if input::scroll_history(parser.screen_mut(), mouse) {
                session.changed.store(true, Ordering::Relaxed);
                return Ok(());
            }
            input::mouse(
                mouse,
                parser.screen().mouse_protocol_mode(),
                parser.screen().mouse_protocol_encoding(),
            )
        }
        Input::Resize(cols, rows) => {
            session.resize(cols, rows)?;
            session.changed.store(true, Ordering::Relaxed);
            return Ok(());
        }
        Input::Ticket(issue) => {
            *paste = Some(PendingPaste::new(&issue));
            return Ok(());
        }
        Input::Active(active) => {
            if !active {
                *paste = None;
            }
            return Ok(());
        }
    };
    session.write_with_cancel(&bytes, cancel)
}
