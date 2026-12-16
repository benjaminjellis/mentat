use crate::{
    background::Task,
    config::Config,
    host::{Host, TerminalGuard, draw_frame, host_disconnected, host_io},
    linear_state::Linear,
    pane::Input,
    session::{Pane, TicketSession, View, content_area},
    settings,
    workspace::{Workspace, Workspaces},
};
use anyhow::{Context, Result, bail};
use base64::Engine as _;
use crossterm::{
    cursor::SetCursorStyle,
    event::{
        self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
        MouseEventKind,
    },
    terminal,
};
use ratatui::{Terminal, backend::CrosstermBackend, layout::Rect};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use std::{
    collections::{HashMap, HashSet},
    io::{self, BufWriter, IsTerminal, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// A busy child can change far faster than anyone can read. Draw at most this
/// often, and wait at most this long for the next host event.
const FRAME: Duration = Duration::from_millis(16);
const POLL: Duration = Duration::from_millis(16);
const CLEANUP_DELAY: Duration = Duration::from_secs(10 * 60);

#[derive(Default)]
struct CleanupSchedule {
    deadlines: HashMap<String, Instant>,
}

impl CleanupSchedule {
    fn observe(&mut self, id: &str, state: ::linear::TicketState, now: Instant) {
        if state == ::linear::TicketState::Closed {
            self.deadlines
                .entry(id.into())
                .or_insert(now + CLEANUP_DELAY);
        } else {
            self.deadlines.remove(id);
        }
    }

    fn due(&self, id: &str, now: Instant) -> bool {
        self.deadlines
            .get(id)
            .is_some_and(|deadline| now >= *deadline)
    }
}

/// What a mouse event asks of us: text for the host clipboard, and whether our
/// own view changed. Events forwarded to a child redraw when the child answers.
#[derive(Default)]
struct MouseOutcome {
    copied: Option<String>,
    redraw: bool,
}

struct StatusPicker {
    statuses: Vec<String>,
    selected: usize,
}

struct ClipboardPaste {
    fallback: Option<String>,
    ticket: Option<String>,
    view: View,
    editing: Option<String>,
    searching: bool,
}

struct CleanupResult {
    ticket: String,
    result: Result<bool>,
}

impl MouseOutcome {
    fn redraw() -> Self {
        Self {
            copied: None,
            redraw: true,
        }
    }
}

struct App {
    config: Config,
    workspaces: Arc<Workspaces>,
    sessions: HashMap<String, TicketSession>,
    current: Option<String>,
    linear: Linear,
    view: View,
    sidebar_visible: bool,
    searching: bool,
    status_picker: Option<StatusPicker>,
    selection: Option<ui::TerminalSelection>,
    overview_selection: Option<ui::TextSelection>,
    clipboard: Option<String>,
    operations: HashMap<String, Task<String>>,
    retired: Vec<Task<()>>,
    native_clipboard: crate::clipboard::Clipboard,
    clipboard_paste: Option<ClipboardPaste>,
    cleanup_scan: Option<Task<Vec<Workspace>>>,
    cleanup: Option<Task<Vec<CleanupResult>>>,
    cleaning: HashSet<String>,
    ticket_states: HashMap<String, ::linear::TicketState>,
    cleanup_schedule: CleanupSchedule,
    help: bool,
    status: bool,
    quit_prompt: bool,
    notice: String,
    forms: HashMap<String, crate::issue_form::Form>,
    editing: Option<String>,
    activity: HashMap<String, Vec<String>>,
    activity_scroll: usize,
    overview_scroll: u16,
    next_refresh: Instant,
    next_cleanup: Instant,
}

pub fn run(config: Config) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("Mentat needs an interactive terminal");
    }
    let mut initialization = Task::spawn(move |_| load(config));
    let stop = Arc::new(AtomicBool::new(false));
    let mut signals = Vec::new();
    for signal in [SIGINT, SIGTERM, SIGHUP] {
        signals.push(signal_hook::flag::register(signal, stop.clone())?);
    }
    let old_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        drop(TerminalGuard);
        old_hook(info);
    }));
    let _guard = TerminalGuard::enter()?;
    let output: Box<dyn Write> = Box::new(BufWriter::new(io::stdout()));
    let mut host = Terminal::new(CrosstermBackend::new(output))?;
    let mut shutdown = None;
    let result = (|| {
        let Some(mut app) = wait_for_app(&mut initialization, &mut host, &stop)? else {
            return Ok(());
        };
        let result = app.event_loop(&mut host, &stop);
        shutdown = Some(Task::spawn(move |_| app.shutdown()));
        result
    })();
    // Discard Ratatui's redundant cleanup output if the host has disconnected.
    *host.backend_mut() = CrosstermBackend::new(Box::new(io::sink()));
    drop(host);
    drop(_guard);
    for signal in signals {
        signal_hook::low_level::unregister(signal);
    }
    // Any remaining waits happen after the UI closes; workers own all teardown.
    let stopped = shutdown.map_or(Ok(()), Task::finish);
    result.and(stopped)
}

fn load(config: Config) -> Result<App> {
    tracing::info!(workspace_backend = ?config.workspace, agent = config.agent.name(), "Opening repository");
    let workspaces = Workspaces::open(
        &config.cwd,
        &settings::state_directory()?,
        config.workspace_root.as_deref(),
        config.workspace,
    )?;
    let tracked = workspaces
        .list()?
        .into_iter()
        .map(|w| w.ticket_id)
        .collect();
    let (store, snapshot, workspace) =
        workspaces.linear_state(&settings::directory()?, config.linear.as_ref())?;
    let linear = Linear::new(config.linear.clone(), tracked, store, snapshot, workspace);
    Ok(App {
        config,
        workspaces: Arc::new(workspaces),
        sessions: HashMap::new(),
        current: None,
        linear,
        view: View::Manager,
        sidebar_visible: true,
        searching: false,
        status_picker: None,
        selection: None,
        overview_selection: None,
        clipboard: None,
        operations: HashMap::new(),
        retired: Vec::new(),
        native_clipboard: crate::clipboard::Clipboard::start(),
        clipboard_paste: None,
        cleanup_scan: None,
        cleanup: None,
        cleaning: HashSet::new(),
        ticket_states: HashMap::new(),
        cleanup_schedule: CleanupSchedule::default(),
        help: false,
        status: false,
        quit_prompt: false,
        notice: String::new(),
        forms: HashMap::new(),
        editing: None,
        activity: HashMap::new(),
        activity_scroll: 0,
        overview_scroll: 0,
        next_refresh: Instant::now() + Duration::from_secs(60),
        next_cleanup: Instant::now(),
    })
}

fn wait_for_app(task: &mut Task<App>, host: &mut Host, stop: &AtomicBool) -> Result<Option<App>> {
    loop {
        if stop.load(Ordering::Relaxed) || host_disconnected()? {
            return Ok(None);
        }
        if let Some(result) = task.poll() {
            return result.map(Some);
        }
        if host_io(draw_frame(host, |frame| {
            frame.render_widget(
                ratatui::widgets::Paragraph::new("Opening repository…"),
                frame.area(),
            );
            SetCursorStyle::DefaultUserShape
        }))?
        .is_none()
        {
            return Ok(None);
        }
        let Some(ready) = host_io(event::poll(POLL))? else {
            return Ok(None);
        };
        if ready {
            let Some(event) = host_io(event::read())? else {
                return Ok(None);
            };
            if let Event::Key(key) = event
                && (key.code == KeyCode::Char('q')
                    || (key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL)))
            {
                return Ok(None);
            }
        }
    }
}

impl App {
    /// Runs on a worker after the event loop returns.
    fn shutdown(mut self) -> Result<()> {
        for task in self.operations.values() {
            task.cancel();
        }
        if let Some(task) = &self.cleanup {
            task.cancel();
        }
        for session in self.sessions.values() {
            for child in session.children.iter().flatten() {
                child.cancel();
            }
        }
        let mut error = None;
        for session in self.sessions.values_mut() {
            if let Err(e) = session.shutdown() {
                error.get_or_insert(e);
            }
        }
        for (_, task) in self.operations.drain() {
            let _ = task.finish();
        }
        if let Some(task) = self.cleanup.take() {
            let _ = task.finish();
        }
        if let Some(task) = self.cleanup_scan.take() {
            let _ = task.finish();
        }
        for task in self.retired.drain(..) {
            let _ = task.finish();
        }
        self.native_clipboard.shutdown();
        error.map_or(Ok(()), Err)
    }

    fn session(&self) -> Option<&TicketSession> {
        self.current.as_ref().and_then(|id| self.sessions.get(id))
    }

    fn pane_view(&self) -> View {
        match self.session() {
            Some(session) => session.pane_view(self.view),
            None if self.view == View::Manager => View::Overview,
            None => self.view,
        }
    }

    /// The area a child terminal occupies at the given host size.
    fn content_area(&self, size: (u16, u16)) -> Rect {
        content_area(size, self.sidebar_visible)
    }

    /// Whether a popup owns the keyboard, so children must not receive input.
    fn modal_open(&self) -> bool {
        self.help
            || self.status
            || self.quit_prompt
            || self.linear.picker.is_some()
            || self.status_picker.is_some()
    }

    /// The view to show when focus leaves the sidebar: the ticket's own pane
    /// when it has one, and the overview otherwise.
    fn focus_content(&self) -> View {
        self.session()
            .filter(|session| session.has_content())
            .map_or(View::Overview, |session| session.last)
    }

    fn focus_sidebar(&mut self, size: (u16, u16)) -> Result<()> {
        self.view = View::Manager;
        if !self.sidebar_visible {
            self.sidebar_visible = true;
            self.resize_children(size)?;
        }
        Ok(())
    }

    /// Focus a ticket, creating its workspace and session on first use, and
    /// open the terminal the requested view shows.
    fn open_ticket(&mut self, view: View, paste: bool, size: (u16, u16)) -> Result<()> {
        let issue = self
            .linear
            .issue()
            .cloned()
            .context("Select a Linear ticket first")?;
        self.ensure_session(&issue)?;
        self.current = Some(issue.id.clone());
        let area = self.content_area(size);
        if let Some(pane) = view.pane() {
            self.session_mut(&issue.id)
                .open_pane(pane, area, &issue, paste)?;
            if pane == Pane::Primary && self.config.agent_mode {
                self.config.resume = None;
                self.config.new_conversation = false;
            }
        }
        self.session_mut(&issue.id).last = view;
        self.view = view;
        let label = match view {
            View::Primary => "Agent opened",
            View::Editor => "Editor opened",
            View::Shell => "Shell opened",
            _ => "Ticket opened",
        };
        if let Some(id) = self.current.clone() {
            self.record(id, label.into());
        }
        self.notice.clear();
        Ok(())
    }

    fn session_mut(&mut self, id: &str) -> &mut TicketSession {
        self.sessions.get_mut(id).expect("ticket session exists")
    }

    /// Claim the ticket's workspace and hold its lock for as long as the
    /// session lives. Does nothing once the session exists.
    fn ensure_session(&mut self, issue: &linear::Issue) -> Result<()> {
        if self.sessions.contains_key(&issue.id) {
            return Ok(());
        }
        anyhow::ensure!(
            !self.cleaning.contains(&issue.id),
            "Workspace cleanup is active; try again shortly"
        );
        self.sessions.insert(
            issue.id.clone(),
            TicketSession::new(self.config.clone(), issue.clone(), self.workspaces.clone()),
        );
        Ok(())
    }

    fn record(&mut self, id: String, message: String) {
        record_event(&mut self.activity, id, message);
    }

    fn poll(&mut self) -> Result<bool> {
        let selected = self.linear.issue().map(|issue| issue.id.clone());
        let mut redraw = self.linear.poll();
        redraw |= self.poll_edits();
        if matches!(self.view, View::Manager | View::Overview)
            && selected.as_deref() != self.linear.issue().map(|issue| issue.id.as_str())
        {
            self.selection_changed();
        }
        self.retired.retain_mut(|task| task.poll().is_none());
        redraw |= self.poll_operations();
        redraw |= self.poll_clipboard()?;
        redraw |= self.poll_linear()?;
        redraw |= self.poll_sessions()?;
        redraw |= self.poll_cleanup()?;
        Ok(redraw)
    }

    fn poll_operations(&mut self) -> bool {
        let mut redraw = false;
        self.operations.retain(|id, task| {
            let Some(result) = task.poll() else {
                return true;
            };
            let message = match result {
                Ok(message) => message,
                Err(error) => {
                    crate::logging::failure("workspace_action", &error);
                    format!("{error:#}")
                }
            };
            self.notice = message.clone();
            record_event(&mut self.activity, id.clone(), message);
            redraw = true;
            false
        });
        redraw
    }

    fn poll_clipboard(&mut self) -> Result<bool> {
        let Some(result) = self.native_clipboard.poll() else {
            return Ok(false);
        };
        let Some(target) = self.clipboard_paste.take() else {
            return Ok(false);
        };
        let result = result.or_else(|error| target.fallback.ok_or(error));
        // A late clipboard response must not paste into a different pane or form.
        if target.ticket != self.current
            || target.view != self.view
            || target.editing != self.editing
            || target.searching != self.searching
        {
            return Ok(false);
        }
        match result {
            Ok(text) => self.paste(&text)?,
            Err(error) => self.notice = format!("{error:#}"),
        }
        Ok(true)
    }

    fn poll_edits(&mut self) -> bool {
        let mut redraw = false;
        for (id, result) in std::mem::take(&mut self.linear.edited) {
            match result {
                Ok(result) => {
                    if result.submitted {
                        self.record(id.clone(), "Saved to Linear.".into());
                    }
                    let form = self.forms.entry(id.clone()).or_default();
                    if let Some(details) = result.details {
                        self.linear.update_issue(details.issue.clone());
                        form.loaded(details, result.submitted);
                    } else {
                        form.busy = false;
                        if form.posting {
                            form.comment.clear();
                        } else {
                            form.dirty = false;
                            form.details = None;
                        }
                    }
                    if let Some(warning) = result.warning {
                        form.message = warning.clone();
                        self.record(id.clone(), warning);
                    }

                    if result.submitted {
                        self.linear.start(false);
                    }
                }
                Err(error) => {
                    self.record(id.clone(), error.clone());
                    let form = self.forms.entry(id).or_default();
                    form.busy = false;
                    form.message = error;
                }
            }
            redraw = true;
        }
        if let Some(id) = self.linear.issue().map(|issue| issue.id.clone())
            && !self.forms.contains_key(&id)
        {
            let mut form = crate::issue_form::Form::default();
            form.load_pending = self.config.linear.is_some();
            if !form.load_pending {
                form.message = "Connect Linear to load comments.".into();
            }
            self.forms.insert(id, form);
            redraw = true;
        }
        if !self.linear.busy()
            && self.linear.picker.is_none()
            && let Some(id) = self
                .forms
                .iter()
                .find(|(_, form)| form.load_pending)
                .map(|(id, _)| id.clone())
        {
            let started = self.linear.edit(id.clone(), ::linear::EditOperation::Load);
            let form = self.forms.get_mut(&id).unwrap();
            form.load_pending = false;
            form.busy = started;
            if !started {
                form.message = "Connect Linear before editing this issue.".into();
            }
            redraw = true;
        }
        redraw
    }

    /// Reconcile workspace states, and refresh issues on a timer.
    fn poll_linear(&mut self) -> Result<bool> {
        let mut redraw = false;
        if !self.linear.ticket_states.is_empty() {
            let now = Instant::now();
            for (id, state) in self.linear.ticket_states.drain() {
                self.cleanup_schedule.observe(&id, state, now);
                if self.ticket_states.insert(id.clone(), state) != Some(state)
                    && state == ::linear::TicketState::Closed
                {
                    record_event(
                        &mut self.activity,
                        id,
                        "Ticket closed; terminals will close and workspace cleanup will start in 10 minutes."
                            .into(),
                    );
                    redraw = true;
                }
            }
            self.next_cleanup = now;
        }
        if Instant::now() >= self.next_refresh {
            self.linear.start(false);
            self.next_refresh = Instant::now() + Duration::from_secs(60);
        }
        Ok(redraw)
    }

    /// Advance every ticket: finish agent startup, reap exited terminals, and
    /// deliver a pending ticket paste once the agent accepts one.
    fn poll_sessions(&mut self) -> Result<bool> {
        let mut redraw = false;
        let mut failed = Vec::new();
        for (id, session) in &mut self.sessions {
            match session.poll_preparation() {
                Ok(true) => {
                    if !self.linear.tracked.contains(id) {
                        self.linear.tracked.push(id.clone());
                    }
                    redraw = true;
                }
                Ok(false) => {}
                Err(error) => {
                    failed.push(id.clone());
                    crate::logging::failure("workspace_startup", &error);
                    record_event(&mut self.activity, id.clone(), format!("{error:#}"));
                    redraw = true;
                }
            }
            let visible = self.current.as_ref() == Some(id);
            let pane_view = session.pane_view(self.view);
            for (pane, slot) in Pane::ALL.into_iter().zip(&mut session.children) {
                let Some(child) = slot else {
                    continue;
                };
                child.set_active(visible && self.view == pane.view());
                let result = child.poll();
                for notice in child.notices.drain(..) {
                    record_event(&mut self.activity, id.clone(), notice);
                    redraw = true;
                }
                if let Some(config) = child.config.take()
                    && pane == Pane::Primary
                {
                    session.config = config;
                }
                if pane == Pane::Primary
                    && session.starting_at.is_some()
                    && !child.screen.contents().trim().is_empty()
                {
                    let started = session.starting_at.take().unwrap();
                    tracing::info!(ticket_id = %id, elapsed_ms = started.elapsed().as_millis() as u64, "Agent produced output");
                    redraw = true;
                }
                let mut failure = None;
                let exited = match result {
                    Ok((changed, exited)) => {
                        redraw |= changed && visible && pane_view == pane.view();
                        exited
                    }
                    Err(error) => {
                        crate::logging::failure("terminal", &error);
                        failure = Some(format!("Agent startup failed: {error:#}"));
                        true
                    }
                };
                if exited {
                    let message = match pane {
                        Pane::Primary => "Agent exited · a to reopen",
                        Pane::Editor => "Editor exited · e to reopen",
                        Pane::Shell => "Shell exited · t to reopen",
                    };
                    record_event(
                        &mut self.activity,
                        id.clone(),
                        failure.unwrap_or_else(|| message.into()),
                    );
                    *slot = None;
                    if pane == Pane::Primary {
                        session.starting_at = None;
                    }
                    if visible && pane_view == pane.view() {
                        self.view = View::Manager;
                        self.notice = "Terminal exited. Open it again to restart.".into();
                    }
                    redraw = true;
                }
            }
        }
        for id in failed {
            if let Some(mut session) = self.sessions.remove(&id) {
                self.retired.push(Task::spawn(move |_| session.shutdown()));
            }
        }
        Ok(redraw)
    }

    /// Scan and remove closed workspaces in workers. The UI only reserves tickets
    /// and applies results, so cleanup cannot race a new session or push.
    fn poll_cleanup(&mut self) -> Result<bool> {
        let mut redraw = false;
        if let Some(result) = self.cleanup.as_mut().and_then(Task::poll) {
            self.cleanup = None;
            self.cleaning.clear();
            self.next_cleanup = Instant::now() + Duration::from_secs(5);
            match result {
                Ok(results) => {
                    for CleanupResult { ticket: id, result } in results {
                        let message = match result {
                            Ok(true) => {
                                self.linear.tracked.retain(|tracked| tracked != &id);
                                self.ticket_states.remove(&id);
                                self.cleanup_schedule.deadlines.remove(&id);
                                "Closed ticket workspace removed.".into()
                            }
                            Ok(false) => {
                                "Closed ticket workspace retained because it has local changes."
                                    .into()
                            }
                            Err(error) => {
                                crate::logging::failure("workspace_cleanup", &error);
                                format!("Workspace cleanup deferred: {error:#}")
                            }
                        };
                        self.record(id, message);
                    }
                }
                Err(error) => self.notice = format!("Workspace cleanup deferred: {error:#}"),
            }
            redraw = true;
        }
        if let Some(result) = self.cleanup_scan.as_mut().and_then(Task::poll) {
            self.cleanup_scan = None;
            self.next_cleanup = Instant::now() + Duration::from_secs(5);
            match result {
                Ok(records) => {
                    let mut candidates = Vec::new();
                    for record in records.into_iter().filter(|record| record.cleanup) {
                        if self.ticket_states.get(&record.ticket_id)
                            != Some(&::linear::TicketState::Closed)
                        {
                            continue;
                        }
                        if !self.cleanup_schedule.due(&record.ticket_id, Instant::now()) {
                            continue;
                        }
                        if self.operations.contains_key(&record.ticket_id) {
                            continue;
                        }
                        let session = self.sessions.remove(&record.ticket_id);
                        if session.is_some() && self.current.as_ref() == Some(&record.ticket_id) {
                            self.view = View::Manager;
                        }
                        self.cleaning.insert(record.ticket_id.clone());
                        candidates.push((record, session));
                    }
                    if !candidates.is_empty() {
                        redraw = true;
                        let workspaces = self.workspaces.clone();
                        self.cleanup = Some(Task::spawn(move |cancel| {
                            let mut results = Vec::new();
                            for (record, session) in candidates {
                                let result = (|| {
                                    if let Some(mut session) = session {
                                        session.shutdown()?;
                                    }
                                    if cancel.load(Ordering::Relaxed) {
                                        return Ok(false);
                                    }
                                    workspaces.cleanup(&record)
                                })();
                                results.push(CleanupResult {
                                    ticket: record.ticket_id,
                                    result,
                                });
                            }
                            Ok(results)
                        }));
                    }
                }
                Err(error) => {
                    self.notice = format!("Workspace cleanup deferred: {error:#}");
                    redraw = true;
                }
            }
        }
        if self.cleanup_scan.is_none()
            && self.cleanup.is_none()
            && Instant::now() >= self.next_cleanup
        {
            let workspaces = self.workspaces.clone();
            let ticket_states = self.ticket_states.clone();
            self.cleanup_scan = Some(Task::spawn(move |_| {
                workspaces.update_ticket_states(&ticket_states)?;
                workspaces.list()
            }));
        }
        Ok(redraw)
    }

    fn draw(&self, host: &mut Host) -> io::Result<()> {
        draw_frame(host, |frame| {
            let tickets = self.tickets();
            let display = ui::Tickets {
                items: &tickets,
                selected: self.linear.selected,
                busy: self.linear.busy_elapsed(),
                status_filter: self.linear.status_filter.as_deref(),
                search: (self.searching || !self.linear.search_query.is_empty()).then_some(
                    ui::Search {
                        query: &self.linear.search_query,
                        active: self.searching && !self.modal_open(),
                    },
                ),
            };
            let content = ui::draw(
                frame,
                &display,
                &self.workspaces.source.to_string_lossy(),
                self.view == View::Manager,
                self.sidebar_visible,
            );
            let cursor_style = self.draw_content(frame, content);
            let activity_area = ui::areas(frame.area(), self.sidebar_visible).activity;
            let events = self
                .editing
                .as_deref()
                .or_else(|| self.linear.issue().map(|issue| issue.id.as_str()))
                .and_then(|id| self.activity.get(id));
            let mut events: std::borrow::Cow<'_, [String]> =
                std::borrow::Cow::Borrowed(events.map_or(&[], Vec::as_slice));
            if let Some(form) = self.editing.as_ref().and_then(|id| self.forms.get(id))
                && !form.message.is_empty()
                && !events
                    .last()
                    .is_some_and(|event| event.ends_with(&form.message))
            {
                events.to_mut().push(form.message.clone());
            }
            ui::draw_activity(
                frame,
                activity_area,
                &events,
                self.activity_scroll,
                self.session().and_then(|session| {
                    session
                        .starting_at
                        .map(|started| (session.config.agent.name(), started.elapsed()))
                }),
            );
            self.draw_overlays(frame);
            cursor_style
        })?;
        Ok(())
    }

    /// Borrow the cached issues as the view model the `ui` crate draws from.
    fn tickets(&self) -> Vec<ui::Ticket<'_>> {
        self.linear
            .issues()
            .map(|issue| self.ticket(issue))
            .collect()
    }

    fn ticket<'a>(&self, issue: &'a ::linear::Issue) -> ui::Ticket<'a> {
        ui::Ticket {
            identifier: &issue.identifier,
            has_workspace: self.linear.tracked.contains(&issue.id),
            title: &issue.title,
            status: &issue.state.name,
            team: &issue.team.name,
            url: &issue.url,
            description: issue.description.as_deref(),
        }
    }

    fn overview_text(&self) -> ratatui::text::Text<'_> {
        let issue = self.linear.issue();
        let ticket = issue.map(|issue| self.ticket(issue));
        let mut text = ui::details(ticket.as_ref());
        if let Some(details) = issue
            .and_then(|issue| self.forms.get(&issue.id))
            .and_then(|form| form.details.as_ref())
        {
            let comments: Vec<_> = details
                .comments
                .iter()
                .map(|comment| ui::Comment {
                    author: comment
                        .user
                        .as_ref()
                        .map_or("Unknown", |user| user.name.as_str()),
                    created_at: &comment.created_at,
                    body: &comment.body,
                })
                .collect();
            ui::append_comments(&mut text, &comments);
        }
        text
    }

    fn overview_visible(&self) -> bool {
        let pane = self.pane_view();
        self.session().is_none_or(|session| {
            session.child(pane).is_none()
                || (pane == View::Primary && session.starting_at.is_some())
        })
    }

    /// The main pane: a live child terminal, a frozen selection over it, or the
    /// ticket overview while nothing is running there.
    fn draw_content(&self, frame: &mut ratatui::Frame, content: Rect) -> SetCursorStyle {
        if let Some(form) = self.editing.as_ref().and_then(|id| self.forms.get(id)) {
            form.draw(frame, content);
            return SetCursorStyle::DefaultUserShape;
        }
        let pane_view = self.pane_view();
        // Keep the overview visible until the agent paints its first frame.
        let child = self
            .session()
            .and_then(|s| s.child(pane_view))
            .filter(|_| !self.overview_visible());
        let Some(child) = child else {
            ui::draw_details(
                frame,
                content,
                self.overview_text(),
                self.view == View::Overview,
                self.overview_scroll,
                self.overview_selection.as_ref(),
            );
            return SetCursorStyle::DefaultUserShape;
        };
        if let Some(selection) = &self.selection {
            frame.render_widget(selection, content);
            SetCursorStyle::DefaultUserShape
        } else {
            let focused = self.view != View::Manager && !self.modal_open();
            ui::draw_terminal(frame, content, &child.screen, focused);
            if focused {
                child.cursor_style
            } else {
                SetCursorStyle::DefaultUserShape
            }
        }
    }

    fn draw_overlays(&self, frame: &mut ratatui::Frame) {
        if let Some(picker) = &self.status_picker {
            ui::status_filter(frame, &picker.statuses, picker.selected);
        }
        if let Some(picker) = &self.linear.picker {
            ui::workspace_picker(
                frame,
                ui::WorkspacePicker {
                    repository: &self.workspaces.source.to_string_lossy(),
                    current: self.linear.workspace.as_ref().map(|w| w.name.as_str()),
                    available: picker.available.as_ref().map(|w| w.name.as_str()),
                    is_current: picker
                        .available
                        .as_ref()
                        .zip(self.linear.workspace.as_ref())
                        .is_some_and(|(a, b)| a.id == b.id),
                    api_key: picker.api_key,
                    busy: self.linear.busy(),
                    message: &picker.message,
                },
            );
        }
        if self.help {
            ui::help(
                frame,
                self.config.escape,
                self.config.editor.name(),
                self.config.pane_navigation,
            );
        }
        if self.status {
            ui::status_popup(frame, self.status_text());
        }
        if self.quit_prompt {
            ui::quit_popup(frame);
        }
    }

    fn status_text(&self) -> String {
        let directory = self
            .session()
            .map_or(self.workspaces.source.as_path(), |s| s.config.cwd.as_path());
        let logs = crate::logging::directory()
            .map_or_else(|_| "Unavailable".into(), |path| path.display().to_string());
        format!(
            "{}\n\nLinear workspace: {}\nRepository: {}\n\nDirectory: {}\nLogs: {}\n\n{}",
            self.linear.status,
            self.linear
                .workspace
                .as_ref()
                .map_or("Not mapped — press l to connect", |w| w.name.as_str()),
            self.workspaces.source.display(),
            directory.display(),
            logs,
            self.notice
        )
    }

    fn request_quit(&mut self) -> bool {
        if self.sessions.values().any(TicketSession::protected) {
            self.quit_prompt = true;
            false
        } else {
            true
        }
    }

    /// Route a key to whatever currently owns the keyboard. Returns `true` to quit.
    fn key(&mut self, key: KeyEvent, size: (u16, u16), host: &mut Host) -> Result<bool> {
        if !self.modal_open() && key.modifiers == KeyModifiers::CONTROL {
            match key.code {
                KeyCode::Char('c') => {
                    let text = self
                        .overview_selection
                        .as_ref()
                        .filter(|selection| selection.moved())
                        .map(ui::TextSelection::text)
                        .or_else(|| {
                            self.selection
                                .as_ref()
                                .filter(|selection| selection.moved())
                                .map(ui::TerminalSelection::text)
                        });
                    if let Some(text) = text {
                        self.copy(host, text)?;
                        return Ok(false);
                    }
                }
                KeyCode::Char('v') => {
                    if self.clipboard_paste.is_none() {
                        self.native_clipboard.paste()?;
                        self.clipboard_paste = Some(ClipboardPaste {
                            fallback: self.clipboard.clone(),
                            ticket: self.current.clone(),
                            view: self.view,
                            editing: self.editing.clone(),
                            searching: self.searching,
                        });
                    }
                    return Ok(false);
                }
                _ => {}
            }
        }
        self.selection = None;
        self.overview_selection = None;
        if self.quit_prompt {
            return Ok(self.key_quit_prompt(key));
        }
        if self.linear.picker.is_some() {
            self.key_picker(key);
        } else if self.status {
            self.status = !matches!(key.code, KeyCode::Esc | KeyCode::Char('s'));
        } else if self.help {
            self.help = !matches!(key.code, KeyCode::Esc | KeyCode::Char('?'));
        } else if self.status_picker.is_some() {
            self.key_status_filter(key);
        } else if let Some(id) = self.editing.clone() {
            if key.code == KeyCode::Esc || self.config.is_escape(key) {
                self.editing = None;
                self.view = View::Overview;
            } else if let Some(operation) = self.forms.get_mut(&id).and_then(|form| form.key(key)) {
                let started = self.linear.edit(id.clone(), operation);
                let form = self.forms.get_mut(&id).unwrap();
                form.busy = started;
                form.message = if started {
                    "Saving…"
                } else {
                    "Linear is busy or disconnected. Try again shortly."
                }
                .into();
            }
        } else if self.searching {
            self.key_search(key);
        } else if let Some(code) = self.pane_navigation_key(key) {
            match code {
                'h' => self.focus_sidebar(size)?,
                _ => self.view = self.focus_content(),
            }
        } else if self.config.is_escape(key) {
            self.focus_sidebar(size)?;
        } else if !matches!(self.view, View::Manager | View::Overview) {
            self.key_child(key)?;
        } else {
            return self.key_manager(key, size);
        }
        Ok(false)
    }

    fn key_quit_prompt(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Char('f' | 'F') => return true,
            KeyCode::Esc => self.quit_prompt = false,
            _ => {}
        }
        false
    }

    fn key_picker(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc | KeyCode::Char('l') => self.linear.close_picker(),
            KeyCode::Enter => {
                self.linear.confirm_workspace();
                // Saving continues in the background; show where it is reported.
                if self.linear.picker.is_none() && self.linear.busy() {
                    self.status = true;
                }
            }
            KeyCode::Char('r') if !self.linear.busy() => self.linear.open_picker(),
            _ => {}
        }
    }

    fn key_status_filter(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Esc || self.config.is_escape(key) {
            self.status_picker = None;
            return;
        }
        let Some(picker) = &mut self.status_picker else {
            return;
        };
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                picker.selected = (picker.selected + 1).min(picker.statuses.len());
            }
            KeyCode::Char('k') | KeyCode::Up => {
                picker.selected = picker.selected.saturating_sub(1);
            }
            KeyCode::Enter => {
                let status = picker
                    .selected
                    .checked_sub(1)
                    .and_then(|index| picker.statuses.get(index))
                    .cloned();
                self.linear.filter_status(status);
                self.status_picker = None;
                self.selection_changed();
            }
            _ => {}
        }
    }

    /// `Ctrl-H`/`Ctrl-L` move focus between the sidebar and the content pane,
    /// but only while the sidebar has the keyboard; a child owns them otherwise.
    fn pane_navigation_key(&self, key: KeyEvent) -> Option<char> {
        let KeyCode::Char(code @ ('h' | 'l')) = key.code else {
            return None;
        };
        (self.config.pane_navigation
            && matches!(self.view, View::Manager | View::Overview)
            && key.modifiers == KeyModifiers::CONTROL)
            .then_some(code)
    }

    /// Forward a key to the focused child, returning it to the live screen first.
    fn key_child(&mut self, key: KeyEvent) -> Result<()> {
        let Some(child) = self.session().and_then(|s| s.child(self.view)) else {
            return Ok(());
        };
        child.send(Input::Key(key))
    }

    /// Ticket and application shortcuts, active while the sidebar has focus.
    fn key_manager(&mut self, key: KeyEvent, size: (u16, u16)) -> Result<bool> {
        match key.code {
            KeyCode::Char('/')
                if self.view == View::Manager
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.searching = true
            }
            KeyCode::Char('S')
                if self.view == View::Manager
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let statuses = self.linear.statuses();
                let selected = self
                    .linear
                    .status_filter
                    .as_ref()
                    .and_then(|status| statuses.iter().position(|item| item == status))
                    .map_or(0, |index| index + 1);
                self.status_picker = Some(StatusPicker { statuses, selected });
            }
            KeyCode::Esc
                if !self.linear.search_query.is_empty() || self.linear.status_filter.is_some() =>
            {
                self.linear.filter_status(None);
                self.search(String::new());
            }
            KeyCode::Char('q') => return Ok(self.request_quit()),
            KeyCode::Char('f') => {
                self.sidebar_visible = !self.sidebar_visible;
                self.resize_children(size)?;
                if !self.sidebar_visible {
                    self.view = self.focus_content();
                }
            }
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char('s') => self.status = true,
            KeyCode::Char('l') => self.linear.open_picker(),
            KeyCode::Char('r') => {
                self.linear.start(false);
                if let Some(id) = self.linear.issue().map(|i| i.id.clone()) {
                    self.forms.entry(id).or_default().load_pending = true;
                }
            }

            KeyCode::Char('o') => self.open_in_linear()?,
            KeyCode::Char('T') => self.open_workspace(crate::desktop::Target::Terminal)?,
            KeyCode::Char('F') => self.open_workspace(crate::desktop::Target::Files)?,
            KeyCode::Char('b') => self.create_bookmark()?,
            KeyCode::Char('d') => self.describe_ticket()?,
            KeyCode::Char('p') => self.push_ticket()?,
            KeyCode::Char('j' | 'k') | KeyCode::Down | KeyCode::Up
                if self.view == View::Overview =>
            {
                self.overview_scroll = if matches!(key.code, KeyCode::Char('j') | KeyCode::Down) {
                    self.overview_scroll.saturating_add(1)
                } else {
                    self.overview_scroll.saturating_sub(1)
                };
            }
            KeyCode::Char('j' | 'k') | KeyCode::Down | KeyCode::Up => {
                let step = if matches!(key.code, KeyCode::Char('j') | KeyCode::Down) {
                    1
                } else {
                    -1
                };
                self.linear.select(step);
                self.selection_changed();
            }
            KeyCode::Char('i') => {
                if let Some(id) = self.linear.issue().map(|issue| issue.id.clone()) {
                    self.current = Some(id.clone());
                    self.view = View::Overview;
                    self.overview_scroll = 0;
                    let form = self.forms.entry(id).or_default();
                    if !form.busy {
                        form.load_pending = self.config.linear.is_some();
                    }
                }
            }
            KeyCode::Char('e') if self.view == View::Overview => {
                if let Some(id) = self.linear.issue().map(|i| i.id.clone()) {
                    let started = self.linear.edit(id.clone(), ::linear::EditOperation::Load);
                    let form = self.forms.entry(id.clone()).or_default();
                    form.load_pending = !started && !form.busy && self.config.linear.is_some();
                    form.busy |= started;
                    form.message = if form.busy || form.load_pending {
                        "Loading issue…"
                    } else {
                        "Connect Linear before editing this issue."
                    }
                    .into();
                    self.editing = Some(id);
                    self.view = View::Overview;
                }
            }
            KeyCode::Char('a') => self.open_ticket(View::Primary, false, size)?,
            KeyCode::Enter => self.open_ticket(View::Primary, true, size)?,
            KeyCode::Char('e') => self.open_ticket(View::Editor, false, size)?,
            KeyCode::Char('t') => self.open_ticket(View::Shell, false, size)?,
            _ => {}
        }
        Ok(false)
    }

    fn key_search(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Esc || self.config.is_escape(key) {
            self.searching = false;
            self.search(String::new());
            return;
        }
        match key.code {
            KeyCode::Enter => self.searching = false,
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                self.search(String::new())
            }
            KeyCode::Up | KeyCode::Down => {
                self.linear
                    .select(if key.code == KeyCode::Down { 1 } else { -1 });
                self.selection_changed();
            }
            KeyCode::Backspace => {
                let mut query = self.linear.search_query.clone();
                query.pop();
                self.search(query);
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !c.is_control() =>
            {
                let mut query = self.linear.search_query.clone();
                query.push(c);
                self.search(query);
            }
            _ => {}
        }
    }

    fn search(&mut self, query: String) {
        self.linear.search(query);
        self.selection_changed();
    }

    fn selection_changed(&mut self) {
        self.selection = None;
        self.overview_selection = None;
        self.current = self.linear.issue().map(|issue| issue.id.clone());
        self.notice.clear();
        self.activity_scroll = 0;
        self.overview_scroll = 0;
        if let Some(id) = &self.current
            && let Some(form) = self.forms.get_mut(id)
            && !form.busy
        {
            form.load_pending = self.config.linear.is_some();
        }
    }

    fn ticket_operation(
        &mut self,
        issue: linear::Issue,
        operation: impl FnOnce(&std::path::Path, Arc<AtomicBool>) -> Result<String> + Send + 'static,
    ) -> Result<()> {
        anyhow::ensure!(
            !self.operations.contains_key(&issue.id),
            "An operation is already active for this ticket"
        );
        self.ensure_session(&issue)?;
        let context = self.sessions[&issue.id].context.clone();
        self.operations.insert(
            issue.id,
            Task::spawn(move |cancel| {
                let directory = &context.wait(&cancel)?.config.cwd;
                operation(directory, cancel)
            }),
        );
        Ok(())
    }

    fn selected_issue(&self) -> Result<linear::Issue> {
        self.linear
            .issue()
            .cloned()
            .context("Select a Linear ticket first")
    }

    fn push_ticket(&mut self) -> Result<()> {
        anyhow::ensure!(
            self.config.workspace == crate::settings::WorkspaceKind::Jj,
            "jj git push requires the jj workspace backend"
        );
        let issue = self.selected_issue()?;
        self.record(
            issue.id.clone(),
            format!("Started jj git push for {}.", issue.identifier),
        );
        self.ticket_operation(issue, |directory, cancel| {
            let mut push = crate::workspace::Push::start(directory)?;
            loop {
                anyhow::ensure!(!cancel.load(Ordering::Relaxed), "Push cancelled");
                if let Some(message) = push.poll()? {
                    return Ok(message);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        })
    }

    fn describe_ticket(&mut self) -> Result<()> {
        anyhow::ensure!(
            self.config.workspace == crate::settings::WorkspaceKind::Jj,
            "Linear descriptions require the jj workspace backend"
        );
        let issue = self.selected_issue()?;
        let description = format!("[{}] {}", issue.identifier, issue.title);
        self.ticket_operation(issue, move |directory, _| {
            crate::workspace::describe(directory, &description)?;
            Ok(format!("Set description at @ to {description}"))
        })
    }

    fn create_bookmark(&mut self) -> Result<()> {
        anyhow::ensure!(
            self.config.workspace == crate::settings::WorkspaceKind::Jj,
            "Linear bookmarks require the jj workspace backend"
        );
        let issue = self.selected_issue()?;
        let name = issue
            .branch_name
            .as_ref()
            .filter(|name| !name.trim().is_empty())
            .context("This issue has no Linear branch name; press r to refresh issues")?
            .clone();
        let identifier = issue.identifier.clone();
        self.ticket_operation(issue, move |directory, _| {
            crate::workspace::create_bookmark(directory, &name)?;
            Ok(format!(
                "Set bookmark {name} at @ in {identifier} and track it on origin."
            ))
        })
    }

    fn open_workspace(&mut self, target: crate::desktop::Target) -> Result<()> {
        let application = target.name();
        let issue = self.selected_issue()?;
        self.record(
            issue.id.clone(),
            format!("Opening {} in {application}…", issue.identifier),
        );
        self.ticket_operation(issue, move |directory, _| {
            let status = target.command(directory).status().with_context(|| {
                format!(
                    "Cannot open workspace in {application}. {}",
                    target.requirements()
                )
            })?;
            anyhow::ensure!(
                status.success(),
                "Could not open {application}. {}",
                target.requirements()
            );
            Ok(format!("Opened in {application}."))
        })
    }

    fn open_in_linear(&mut self) -> Result<()> {
        let issue = self.selected_issue()?;
        anyhow::ensure!(
            issue.url.starts_with("https://linear.app/"),
            "This ticket does not have a valid Linear URL"
        );
        anyhow::ensure!(
            !self.operations.contains_key(&issue.id),
            "An operation is already active for this ticket"
        );
        self.record(
            issue.id.clone(),
            format!("Opening {} in Linear…", issue.identifier),
        );
        self.operations.insert(
            issue.id,
            Task::spawn(move |_| {
                let status = crate::browser::open(&issue.url).status().with_context(|| {
                    format!(
                        "Cannot open Linear; check that {} is installed",
                        crate::browser::program()
                    )
                })?;
                anyhow::ensure!(
                    status.success(),
                    "Could not open Linear. Check your system's default browser or URL handler."
                );
                Ok("Opened issue in Linear.".into())
            }),
        );
        Ok(())
    }

    fn mouse(&mut self, mut mouse: MouseEvent, size: (u16, u16)) -> Result<MouseOutcome> {
        let overview = ui::details_area(self.content_area(size));
        if let Some(selection) = &mut self.overview_selection
            && selection.dragging
            && matches!(
                mouse.kind,
                MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
            )
        {
            selection.update(
                mouse.row.saturating_sub(overview.y),
                mouse.column.saturating_sub(overview.x),
            );
            if mouse.kind == MouseEventKind::Up(MouseButton::Left) {
                selection.dragging = false;
                if selection.moved() {
                    return Ok(MouseOutcome {
                        copied: Some(selection.text()),
                        redraw: true,
                    });
                }
                self.overview_selection = None;
            }
            return Ok(MouseOutcome::redraw());
        }
        if self.editing.is_none()
            && self.overview_visible()
            && overview.contains((mouse.column, mouse.row).into())
        {
            match mouse.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    self.overview_selection = Some(ui::select_details(
                        self.overview_text(),
                        overview,
                        self.overview_scroll,
                        mouse.row - overview.y,
                        mouse.column - overview.x,
                    ));
                    return Ok(MouseOutcome::redraw());
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    self.overview_selection = None;
                    self.overview_scroll = if mouse.kind == MouseEventKind::ScrollDown {
                        self.overview_scroll.saturating_add(3)
                    } else {
                        self.overview_scroll.saturating_sub(3)
                    };
                    return Ok(MouseOutcome::redraw());
                }
                _ => {}
            }
        }
        let activity = ui::areas(Rect::new(0, 0, size.0, size.1), self.sidebar_visible).activity;
        if activity.contains((mouse.column, mouse.row).into()) {
            let before = self.activity_scroll;
            match mouse.kind {
                MouseEventKind::ScrollUp => {
                    self.activity_scroll = self.activity_scroll.saturating_add(1).min(199)
                }
                MouseEventKind::ScrollDown => {
                    self.activity_scroll = self.activity_scroll.saturating_sub(1)
                }
                _ => {}
            }
            return Ok(MouseOutcome {
                copied: None,
                redraw: before != self.activity_scroll,
            });
        }
        if self.editing.is_some() {
            return Ok(MouseOutcome::default());
        }
        let area = self.content_area(size);
        let inside = area.contains((mouse.column, mouse.row).into());
        mouse.column = mouse
            .column
            .saturating_sub(area.x)
            .min(area.width.saturating_sub(1));
        mouse.row = mouse
            .row
            .saturating_sub(area.y)
            .min(area.height.saturating_sub(1));

        if let Some(selection) = &mut self.selection
            && selection.dragging
            && matches!(
                mouse.kind,
                MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
            )
        {
            selection.update(mouse.row, mouse.column);
            if mouse.kind == MouseEventKind::Up(MouseButton::Left) {
                selection.dragging = false;
                if selection.moved() {
                    return Ok(MouseOutcome {
                        copied: Some(selection.text()),
                        redraw: true,
                    });
                }
                self.selection = None;
            }
            return Ok(MouseOutcome::redraw());
        }

        let mut outcome = MouseOutcome::default();
        if matches!(
            mouse.kind,
            MouseEventKind::Down(_)
                | MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
                | MouseEventKind::ScrollLeft
                | MouseEventKind::ScrollRight
        ) {
            outcome.redraw |= self.selection.take().is_some();
        }
        if inside && let Some(child) = self.session().and_then(|s| s.child(self.pane_view())) {
            let screen = &child.screen;
            let mode = screen.mouse_protocol_mode();
            let ours = mode == ::terminal::input::MouseProtocolMode::None;
            if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                && (self.view == View::Manager || ours)
            {
                self.selection = Some(ui::TerminalSelection::new(
                    screen.clone(),
                    mouse.row,
                    mouse.column,
                ));
            } else if self.view != View::Manager || ours {
                child.send(Input::Mouse(mouse))?;
            }
        }
        Ok(outcome)
    }

    fn resize_children(&self, size: (u16, u16)) -> Result<()> {
        let area = self.content_area(size);
        for session in self.sessions.values() {
            for child in session.children.iter().flatten() {
                child.send(Input::Resize(area.width, area.height))?;
            }
        }
        Ok(())
    }

    fn copy(&mut self, host: &mut Host, text: String) -> Result<()> {
        // OSC 52 also reaches the host clipboard over SSH. Native commands cover
        // local terminals that disable OSC 52 or cannot expose it to Ctrl-V.
        self.native_clipboard.copy(text.clone());
        let encoded = base64::engine::general_purpose::STANDARD.encode(&text);
        write!(host.backend_mut(), "\x1b]52;c;{encoded}\x1b\\")?;
        host.backend_mut().flush()?;
        self.clipboard = Some(text);
        Ok(())
    }

    fn paste(&mut self, text: &str) -> Result<()> {
        self.selection = None;
        self.overview_selection = None;
        if self.searching {
            let mut query = self.linear.search_query.clone();
            query.extend(text.chars().filter(|c| !c.is_control()));
            self.search(query);
        } else if let Some(form) = self.editing.as_ref().and_then(|id| self.forms.get_mut(id)) {
            form.paste(text);
        } else if let Some(child) = self.session().and_then(|session| session.child(self.view)) {
            child.send(Input::Paste(text.to_owned()))?;
        }
        Ok(())
    }

    fn event_loop(&mut self, host: &mut Host, stop: &AtomicBool) -> Result<()> {
        let mut redraw = true;
        let mut last_draw = Instant::now() - FRAME;
        let mut last_animation = Instant::now();
        loop {
            if host_disconnected()? {
                return Ok(());
            }
            if stop.swap(false, Ordering::Relaxed) {
                if self.request_quit() {
                    return Ok(());
                }
                redraw = true;
            }
            redraw |= self.poll()?;
            if (self.linear.busy() || self.session().is_some_and(|s| s.starting_at.is_some()))
                && last_animation.elapsed() >= Duration::from_millis(100)
            {
                redraw = true;
                last_animation = Instant::now();
            }
            if redraw && last_draw.elapsed() >= FRAME {
                if host_io(self.draw(host))?.is_none() {
                    return Ok(());
                }
                redraw = false;
                last_draw = Instant::now();
            }
            // A pending frame must not wait out a full poll interval.
            let wait = if redraw {
                FRAME.saturating_sub(last_draw.elapsed()).min(POLL)
            } else {
                POLL
            };
            let Some(ready) = host_io(event::poll(wait))? else {
                return Ok(());
            };
            if !ready {
                continue;
            }
            let Some(event) = host_io(event::read())? else {
                return Ok(());
            };
            match event {
                Event::Resize(cols, rows) => {
                    self.selection = None;
                    self.overview_selection = None;
                    self.resize_children((cols, rows))?;
                    redraw = true;
                }
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let Some(size) = host_io(terminal::size())? else {
                        return Ok(());
                    };
                    redraw = true;
                    match self.key(key, size, host) {
                        Ok(true) => return Ok(()),
                        Ok(false) => {}
                        Err(error) => {
                            crate::logging::failure("ui_action", &error);
                            if let Some(id) = self.current.clone() {
                                self.record(id, format!("{error:#}"));
                            } else {
                                self.notice = format!("{error:#}");
                            }
                            self.view = View::Manager;
                        }
                    }
                }
                Event::Mouse(mouse) if !self.modal_open() && !self.searching => {
                    let Some((cols, rows)) = host_io(terminal::size())? else {
                        return Ok(());
                    };
                    let outcome = self.mouse(mouse, (cols, rows))?;
                    redraw |= outcome.redraw;
                    if let Some(text) = outcome.copied {
                        self.copy(host, text)?;
                    }
                }
                Event::Paste(text) if !self.modal_open() => {
                    redraw = true;
                    self.paste(&text)?;
                }
                _ => {}
            }
        }
    }
}

fn record_event(activity: &mut HashMap<String, Vec<String>>, id: String, message: String) {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        % 86400;
    let events = activity.entry(id).or_default();
    if events.last().is_some_and(|event| event.ends_with(&message)) {
        return;
    }
    events.push(format!(
        "{:02}:{:02}:{:02} UTC  {}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        message
    ));
    if events.len() > 200 {
        events.remove(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::linear::TicketState::{Closed, Open};

    #[test]
    fn cleanup_delay_survives_refreshes_and_resets_when_a_ticket_reopens() {
        let mut schedule = CleanupSchedule::default();
        let now = Instant::now();
        let deadline = now + Duration::from_secs(600);
        assert!(!schedule.due("ticket", deadline));

        schedule.observe("ticket", Closed, now);
        schedule.observe("ticket", Closed, now + Duration::from_secs(60));
        assert!(!schedule.due("ticket", deadline - Duration::from_millis(1)));
        assert!(schedule.due("ticket", deadline));

        schedule.observe("ticket", Open, deadline);
        assert!(!schedule.due("ticket", deadline + CLEANUP_DELAY));
        schedule.observe("ticket", Closed, deadline);
        assert!(!schedule.due("ticket", deadline));
        assert!(schedule.due("ticket", deadline + CLEANUP_DELAY));
    }
}
