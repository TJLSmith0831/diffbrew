//! Comments for coding agents, as on a pull request: while the inspector's
//! Agent tab is open, Diff shows the patch as rows with a + on each line and
//! the comment threads open beneath their lines ([`Diffbrew::render_comment_diff`]).
//! Send to agents hands the pending ones to the coding agents the person has
//! installed (`diffbrew_agents::acp`), one after another, in the working
//! repository: each comment card picks its own agents, and the Agent tab
//! watches their runs, in progress and complete.
//!
//! Comments live in memory, per repository, outside the repository: nothing
//! here writes to it. An agent starts only when the person presses Send, and
//! everything it says is shown as plain text.

use crate::*;
use diffbrew_agents::acp::{self, Event, Kind, Model, PermissionOption, Turn};
use diffbrew_agents::comments::{
    Anchor, CommentSet, Line, Status, Target, match_reply, parse_replies, render_prompt,
    strip_replies,
};
use diffbrew_ui::appearance::CodeFont;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{ListAlignment, ListState, list};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// The most of one agent's text the panel keeps, from its end.
const MAX_SAID: usize = 256 * 1024;
/// How often a running turn's events are read.
const POLL: Duration = Duration::from_millis(60);

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Tab {
    #[default]
    Details,
    Agent,
}

#[derive(Clone, PartialEq, Eq)]
enum AgentState {
    Queued,
    Running(Instant),
    /// How long it ran.
    Done(Duration),
    Stopped,
    Failed(String),
}

/// One agent's turn on its comments, as the Agent tab shows it: queued,
/// running, then complete, with what the agent said outside its replies.
struct RunRecord {
    kind: Kind,
    model: Model,
    comments: usize,
    state: AgentState,
    said: String,
}

/// One agent's share of a send: the threads that pick it, as one prompt.
struct Job {
    kind: Kind,
    model: Model,
    program: PathBuf,
    ids: Vec<u64>,
    prompt: String,
    /// Its entry in [`State::runs`].
    record: usize,
}

/// A send under way: each picked agent in turn, in the working repository.
struct Run {
    repository: PathBuf,
    queue: VecDeque<Job>,
    current: Option<(Job, Turn)>,
    /// The current agent's whole text, from which its replies are parsed.
    text: String,
    stopping: bool,
}

/// What an agent asks permission for, waiting on the person.
struct Permission {
    agent: &'static str,
    request: serde_json::Value,
    title: String,
    options: Vec<PermissionOption>,
}

/// One entry of the comment diff: a patch row, a thread opened beneath its
/// last commented row, or the new comment's composer. A thread carries what
/// changes its height, so the list measures it again when that changes.
#[derive(Clone, PartialEq, Eq)]
enum Item {
    Row(usize),
    Thread {
        id: u64,
        comments: usize,
        status: Status,
        replying: bool,
    },
    Composer,
}

/// The comment diff's list, its entries and the rows they name, kept between
/// frames so only a change to the entries measures them again.
struct CommentList {
    state: ListState,
    items: RefCell<Vec<Item>>,
    lines: RefCell<Rc<Vec<Line>>>,
    /// One line-number column's width for the shown patch.
    column: Cell<Pixels>,
}

impl Default for CommentList {
    fn default() -> Self {
        Self {
            state: ListState::new(0, ListAlignment::Top, px(400.)),
            items: RefCell::default(),
            lines: RefCell::default(),
            column: Cell::new(px(0.)),
        }
    }
}

/// What a composer is writing: a new thread's first comment, or a reply.
#[derive(Clone)]
enum Draft {
    New { target: Target, anchor: Anchor },
    Reply(u64),
}

/// An agent a thread goes to, and the model it runs there.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Pick {
    kind: Kind,
    model: Model,
}

impl Pick {
    /// `kind` on its smallest model.
    fn default_for(kind: Kind) -> Option<Self> {
        kind.models.first().map(|&model| Self { kind, model })
    }
}

#[derive(Default)]
pub(crate) struct State {
    pub(crate) tab: Tab,
    sets: HashMap<PathBuf, CommentSet>,
    /// Installed agents, looked up when comments or the Agent tab first open.
    agents: Option<Vec<(Kind, PathBuf)>>,
    /// The agents each thread goes to, by thread; every installed one unless
    /// its card unticks some.
    picks: HashMap<u64, Vec<Pick>>,
    /// The agents the open composer's new thread will go to.
    draft_picks: Vec<Pick>,
    draft: Option<Draft>,
    input: Option<Entity<TextareaState>>,
    run: Option<Run>,
    permission: Option<Permission>,
    /// Every agent turn sent from this window, newest last.
    runs: Vec<RunRecord>,
    notice: Option<String>,
    list: CommentList,
    _poll: Option<Task<()>>,
}

impl State {
    fn set(&self, repository: &Path) -> Option<&CommentSet> {
        self.sets.get(repository)
    }
}

/// The patch of `content` as rows the comments read.
fn patch_lines(patch: &str, rows: &[diffbrew_diff_model::gutter::LineNumbers]) -> Vec<Line> {
    patch
        .split('\n')
        .zip(rows)
        .map(|(text, numbers)| Line {
            old: numbers.old,
            new: numbers.new,
            text: text.to_owned(),
        })
        .collect()
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn path_bytes(path: &Path) -> Vec<u8> {
    path.to_string_lossy().as_bytes().to_vec()
}

impl Diffbrew {
    fn agent_repository(&self) -> Option<PathBuf> {
        self.path.clone()
    }

    fn agent_author(&self) -> String {
        self.profile
            .as_ref()
            .map(|profile| profile.name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "You".to_owned())
    }

    /// The file the diff shows and its comparison, as a comment's target.
    fn agent_target(&self) -> Option<Target> {
        let path = if self.mode == WorkspaceMode::Working {
            let (index, _) = self.working_selected?;
            self.work_status.as_ref()?.entries.get(index)?.path.clone()
        } else {
            self.files.get(self.selected_file?)?.path().to_owned()
        };
        let (base, head) = if self.mode == WorkspaceMode::Working {
            (None, None)
        } else {
            let revision = |scope: Option<diffbrew_core::PreviewAssetScope>| match scope {
                Some(diffbrew_core::PreviewAssetScope::Revision(oid)) => Some(oid),
                _ => None,
            };
            let origins = self.preview_origins();
            (revision(origins.old), revision(origins.new))
        };
        Some(Target {
            path: path_bytes(&path),
            base,
            head,
        })
    }

    /// The unified diff's rows, when the diff shows one.
    fn agent_patch(&self) -> Option<Vec<Line>> {
        match self.content.as_deref()? {
            Content::Text {
                patch,
                presentation,
                ..
            } => Some(patch_lines(patch, &presentation.rows)),
            _ => None,
        }
    }

    /// After a diff lands: moves the shown file's threads to where their lines
    /// now are and marks them in the gutter.
    pub(crate) fn sync_agent_comments(&mut self, cx: &mut Context<Self>) {
        let (Some(repository), Some(target), Some(lines)) = (
            self.agent_repository(),
            self.agent_target(),
            self.agent_patch(),
        ) else {
            return;
        };
        let rows = match self.agent.sets.get_mut(&repository) {
            Some(set) => {
                if target.head.is_none() {
                    set.reanchor(&target.path, &lines);
                }
                set.rows_for(&target)
            }
            None => Vec::new(),
        };
        if let Some(view) = &self.patch_view {
            view.update(cx, |view, cx| view.set_comment_rows(rows, cx));
        }
    }

    fn agent_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TextareaState> {
        if let Some(input) = &self.agent.input {
            return input.clone();
        }
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Write a comment for the agent")
                .rows(4)
        });
        self.agent.input = Some(input.clone());
        input
    }

    /// Looks the adapters up on PATH and in the usual install folders: a few
    /// file stats, once, when comments or the Agent tab first open.
    fn detect_agents(&mut self) {
        if self.agent.agents.is_none() {
            self.agent.agents = Some(acp::detect());
        }
    }

    fn installed(&self) -> Vec<Kind> {
        self.agent
            .agents
            .iter()
            .flatten()
            .map(|(kind, _)| *kind)
            .collect()
    }

    /// Every installed agent, each on its smallest model.
    fn default_picks(&self) -> Vec<Pick> {
        self.installed()
            .into_iter()
            .filter_map(Pick::default_for)
            .collect()
    }

    pub(crate) fn show_agent_tab(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.agent.tab = Tab::Agent;
        self.detect_agents();
        cx.notify();
    }

    /// Whether Diff shows the comment diff: the Agent tab is open beside a
    /// unified diff.
    pub(crate) fn comment_mode(&self) -> bool {
        self.agent.tab == Tab::Agent
            && self.text_mode == TextMode::Unified
            && self.patch_view.is_some()
    }

    /// A line's +: opens the composer on `row`, or with Shift from the open
    /// composer's first row through `row`.
    fn open_composer(
        &mut self,
        row: usize,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.agent.notice = None;
        let (Some(target), Some(lines)) = (self.agent_target(), self.agent_patch()) else {
            return;
        };
        let start = match &self.agent.draft {
            Some(Draft::New {
                target: open,
                anchor,
            }) if extend && *open == target => anchor.row,
            _ => row,
        };
        let Some(anchor) = Anchor::capture(&lines, start, row) else {
            return;
        };
        let keep_text = extend && matches!(self.agent.draft, Some(Draft::New { .. }));
        if !keep_text {
            self.detect_agents();
            self.agent.draft_picks = self.default_picks();
        }
        self.agent.draft = Some(Draft::New { target, anchor });
        let input = self.agent_input(window, cx);
        input.update(cx, |input, cx| {
            if !keep_text {
                input.set_value("", window, cx);
            }
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn start_reply(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.agent.draft = Some(Draft::Reply(id));
        let input = self.agent_input(window, cx);
        input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn submit_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(draft), Some(input), Some(repository)) = (
            self.agent.draft.clone(),
            self.agent.input.clone(),
            self.agent_repository(),
        ) else {
            return;
        };
        let body = input.read(cx).value().to_string();
        let author = self.agent_author();
        let set = self.agent.sets.entry(repository).or_default();
        let result = match draft {
            Draft::New { target, anchor } => set.add(target, anchor, &author, &body).map(|id| {
                self.agent.picks.insert(id, self.agent.draft_picks.clone());
            }),
            Draft::Reply(id) => set.reply(id, &author, &body),
        };
        match result {
            Ok(()) => {
                self.agent.draft = None;
                self.agent.notice = None;
                input.update(cx, |input, cx| input.set_value("", window, cx));
                self.sync_agent_comments(cx);
            }
            Err(refusal) => self.agent.notice = Some(refusal.message().into()),
        }
        cx.notify();
    }

    fn edit_thread(&mut self, id: u64, resolve: bool, cx: &mut Context<Self>) {
        if let Some(set) = self
            .agent_repository()
            .and_then(|repository| self.agent.sets.get_mut(&repository))
        {
            if resolve {
                let _ = set.resolve(id);
            } else {
                set.delete(id);
            }
        }
        self.sync_agent_comments(cx);
        cx.notify();
    }

    /// The agents thread `id` goes to, with their models.
    fn picks_of(&self, id: u64) -> Vec<Pick> {
        self.agent
            .picks
            .get(&id)
            .cloned()
            .unwrap_or_else(|| self.default_picks())
    }

    fn picks_for(&self, id: Option<u64>) -> Vec<Pick> {
        match id {
            Some(id) => self.picks_of(id),
            None => self.agent.draft_picks.clone(),
        }
    }

    /// A card's agent box or model menu: drops `kind` from thread `id`, or
    /// from the open composer's new thread when `id` is `None`, then adds it
    /// back on `model` unless that is `None`.
    fn set_pick(
        &mut self,
        id: Option<u64>,
        kind: Kind,
        model: Option<Model>,
        cx: &mut Context<Self>,
    ) {
        let mut picks = self.picks_for(id);
        picks.retain(|pick| pick.kind != kind);
        if let Some(model) = model {
            picks.push(Pick { kind, model });
        }
        match id {
            Some(id) => {
                self.agent.picks.insert(id, picks);
            }
            None => self.agent.draft_picks = picks,
        }
        cx.notify();
    }

    /// Pending threads that pick at least one installed agent: what Send sends.
    fn sendable(&self) -> usize {
        let installed = self.installed();
        self.agent_repository()
            .and_then(|repository| self.agent.set(&repository))
            .map_or(0, |set| {
                set.pending()
                    .filter(|thread| {
                        self.picks_of(thread.id)
                            .iter()
                            .any(|pick| installed.contains(&pick.kind))
                    })
                    .count()
            })
    }

    /// Send to agents: each installed agent, on each model a thread picks for
    /// it, gets in turn the pending threads that pick that pair, as one prompt.
    fn send_to_agents(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent.run.is_some() {
            return;
        }
        self.detect_agents();
        let Some(repository) = self.agent_repository() else {
            return;
        };
        let Some(set) = self.agent.set(&repository) else {
            return;
        };
        let mut queue = VecDeque::new();
        let mut records = Vec::new();
        for (kind, program) in self.agent.agents.iter().flatten() {
            for &model in kind.models {
                let pick = Pick { kind: *kind, model };
                let threads: Vec<_> = set
                    .pending()
                    .filter(|thread| self.picks_of(thread.id).contains(&pick))
                    .collect();
                if threads.is_empty() {
                    continue;
                }
                records.push(RunRecord {
                    kind: *kind,
                    model,
                    comments: threads.len(),
                    state: AgentState::Queued,
                    said: String::new(),
                });
                queue.push_back(Job {
                    kind: *kind,
                    model,
                    program: program.clone(),
                    ids: threads.iter().map(|thread| thread.id).collect(),
                    prompt: render_prompt(threads, true),
                    record: self.agent.runs.len() + records.len() - 1,
                });
            }
        }
        if queue.is_empty() {
            return;
        }
        self.agent.runs.extend(records);
        self.agent.notice = None;
        self.agent.run = Some(Run {
            repository,
            queue,
            current: None,
            text: String::new(),
            stopping: false,
        });
        self.start_next_agent();
        self.agent._poll = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                let running = this
                    .update(cx, |this, cx| this.poll_agents(cx))
                    .unwrap_or(false);
                if !running {
                    break;
                }
            }
        }));
        cx.notify();
    }

    fn record(&mut self, index: usize) -> Option<&mut RunRecord> {
        self.agent.runs.get_mut(index)
    }

    /// Starts the next queued agent, if any; marks one that cannot start.
    fn start_next_agent(&mut self) {
        loop {
            let Some(run) = self.agent.run.as_mut() else {
                return;
            };
            let Some(job) = run.queue.pop_front() else {
                return;
            };
            let record = job.record;
            if run.stopping {
                if let Some(entry) = self.record(record) {
                    entry.state = AgentState::Stopped;
                }
                continue;
            }
            match Turn::start(
                &job.program,
                &run.repository,
                Some(job.model.id),
                job.prompt.clone(),
            ) {
                Ok(turn) => {
                    run.text.clear();
                    run.current = Some((job, turn));
                    if let Some(entry) = self.record(record) {
                        entry.state = AgentState::Running(Instant::now());
                    }
                    return;
                }
                Err(error) => {
                    let message = format!("Could not start {}: {error}", job.kind.program);
                    if let Some(entry) = self.record(record) {
                        entry.state = AgentState::Failed(message);
                    }
                }
            }
        }
    }

    /// Reads what the running agent said; whether the send is still running.
    fn poll_agents(&mut self, cx: &mut Context<Self>) -> bool {
        let mut changed = false;
        loop {
            let Some(run) = self.agent.run.as_mut() else {
                return false;
            };
            let Some((job, turn)) = run.current.as_ref() else {
                break;
            };
            let (kind, record) = (job.kind, job.record);
            let Ok(event) = turn.events.try_recv() else {
                break;
            };
            changed = true;
            match event {
                Event::Started => {
                    // The agent took the prompt: its threads are sent, so its
                    // replies can land in them.
                    let (repository, ids) = (run.repository.clone(), job.ids.clone());
                    if let Some(set) = self.agent.sets.get_mut(&repository) {
                        let still_pending: Vec<u64> = ids
                            .into_iter()
                            .filter(|id| set.get(*id).is_some_and(|t| t.status == Status::Pending))
                            .collect();
                        set.mark_sent(&still_pending);
                    }
                }
                Event::Text(chunk) => {
                    run.text.push_str(&chunk);
                    if run.text.len() > MAX_SAID * 2 {
                        let mut cut = run.text.len() - MAX_SAID;
                        while !run.text.is_char_boundary(cut) {
                            cut += 1;
                        }
                        run.text.drain(..cut);
                    }
                    let said = strip_replies(&run.text);
                    if let Some(entry) = self.record(record) {
                        entry.said = said;
                    }
                }
                Event::Tool { title, status } => {
                    let line = match (title.is_empty(), status.is_empty()) {
                        (_, true) => format!("› {title}\n"),
                        (true, _) => format!("› {status}\n"),
                        _ => format!("› {title} · {status}\n"),
                    };
                    // Tool steps go into the text, so the next chunk keeps them.
                    run.text.push_str(&line);
                    let said = strip_replies(&run.text);
                    if let Some(entry) = self.record(record) {
                        entry.said = said;
                    }
                }
                Event::Permission {
                    request,
                    title,
                    options,
                } => {
                    self.agent.permission = Some(Permission {
                        agent: kind.name,
                        request,
                        title,
                        options,
                    });
                }
                Event::Done(reason) => self.finish_turn(true, Some(reason)),
                Event::Failed(error) => self.finish_turn(false, Some(error)),
            }
        }
        let running = self
            .agent
            .run
            .as_ref()
            .is_some_and(|run| run.current.is_some());
        if !running && self.agent.run.is_some() {
            self.agent.run = None;
            self.agent.permission = None;
            changed = true;
        }
        if changed || running {
            // The running agent's clock ticks too.
            cx.notify();
        }
        running
    }

    /// Routes the ended turn's replies into their threads, then starts the
    /// next agent. `detail` is the stop reason when `ok`, else the error.
    fn finish_turn(&mut self, ok: bool, detail: Option<String>) {
        let Some(run) = self.agent.run.as_mut() else {
            return;
        };
        let Some((job, _turn)) = run.current.take() else {
            return;
        };
        let stopped = run.stopping || (ok && detail.as_deref() == Some("cancelled"));
        let (replies, _) = parse_replies(&run.text);
        let repository = run.repository.clone();
        self.agent.permission = None;
        let mut unmatched = String::new();
        if let Some(set) = self.agent.sets.get_mut(&repository) {
            for reply in replies {
                let landed = match_reply(set, &reply)
                    .is_some_and(|id| set.agent_reply(id, job.kind.name, &reply.body).is_ok());
                if !landed {
                    unmatched.push_str(&format!(
                        "\nNot matched to a thread · {}: {}",
                        reply.file, reply.body
                    ));
                }
            }
        }
        if let Some(entry) = self.record(job.record) {
            entry.said.push_str(&unmatched);
            entry.state = match (&entry.state, stopped, ok) {
                (_, true, _) => AgentState::Stopped,
                (AgentState::Running(since), _, true) => AgentState::Done(since.elapsed()),
                (_, _, true) => AgentState::Done(Duration::ZERO),
                (_, _, false) => AgentState::Failed(detail.unwrap_or_default()),
            };
        }
        self.start_next_agent();
    }

    fn stop_agents(&mut self, cx: &mut Context<Self>) {
        if let Some(run) = self.agent.run.as_mut() {
            run.stopping = true;
            if let Some((_, turn)) = &run.current {
                turn.cancel();
            }
        }
        cx.notify();
    }

    fn answer_permission(&mut self, option: Option<String>, cx: &mut Context<Self>) {
        if let (Some(permission), Some(run)) =
            (self.agent.permission.take(), self.agent.run.as_ref())
            && let Some((_, turn)) = &run.current
        {
            turn.answer(&permission.request, option.as_deref());
        }
        cx.notify();
    }

    /// The inspector's Details | Agent switch, above whichever it shows.
    pub(crate) fn render_inspector_tabs(
        &self,
        details: AnyElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = palette(cx);
        let active = self
            .agent
            .runs
            .iter()
            .filter(|run| matches!(run.state, AgentState::Queued | AgentState::Running(_)))
            .count();
        let agent_label = if active > 0 {
            format!("Agent · {active}")
        } else {
            "Agent".to_owned()
        };
        let tab = self.agent.tab;
        // Details keeps the whole inspector: the Agent tab opens from the
        // diff's review row ([`Self::render_agent_toggle`]), and only it
        // draws this switch, to go back.
        if tab == Tab::Details {
            return details;
        }
        // As Compare's text modes: it wraps rather than overflow a narrow
        // inspector, which would cut its buttons' focus rings.
        let switch = div()
            .flex()
            .flex_wrap()
            .min_w_0()
            .max_w(relative(1.))
            .items_center()
            .gap_0p5()
            .p_0p5()
            .rounded(appearance::ui_size(9.))
            .bg(rgb(colors.subtle))
            .child(
                button("inspector-details-tab", "Details", "", tab == Tab::Details)
                    .toggled(tab == Tab::Details)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.agent.tab = Tab::Details;
                        cx.notify();
                    })),
            )
            .child(
                button("inspector-agent-tab", agent_label, "", tab == Tab::Agent)
                    .toggled(tab == Tab::Agent)
                    .on_click(cx.listener(|this, _, window, cx| this.show_agent_tab(window, cx))),
            );
        div()
            .size_full()
            .min_w_0()
            .flex()
            .flex_col()
            .bg(rgb(colors.panel))
            .border_l_1()
            .border_color(rgb(colors.border))
            .child(
                div()
                    .flex_shrink_0()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(colors.border))
                    .child(switch),
            )
            .child(div().flex_1().min_h_0().child(match tab {
                Tab::Details => details,
                Tab::Agent => self.render_agent_panel(cx),
            }))
            .into_any_element()
    }

    fn section_title(title: &str, cx: &App) -> Div {
        div()
            .text_size(appearance::ui_text(11.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgb(palette(cx).muted))
            .child(title.to_owned())
    }

    fn state_label(state: &AgentState) -> String {
        let clock = |d: Duration| format!("{}:{:02}", d.as_secs() / 60, d.as_secs() % 60);
        match state {
            AgentState::Queued => "Queued".to_owned(),
            AgentState::Running(since) => format!("In progress · {}", clock(since.elapsed())),
            AgentState::Done(took) => format!("Complete · {}", clock(*took)),
            AgentState::Stopped => "Stopped".to_owned(),
            AgentState::Failed(error) => format!("Failed · {error}"),
        }
    }

    /// The Agent tab: the agents' runs, in progress first, then complete,
    /// each with what its agent said; and a permission an agent asks for.
    fn render_agent_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = palette(cx);
        let mut body = div()
            .id("agent-panel")
            .size_full()
            .min_w_0()
            .overflow_y_scroll()
            .px_3()
            .py_2p5()
            .flex()
            .flex_col()
            .gap_3()
            .text_size(appearance::ui_text(12.))
            .text_color(rgb(colors.text));

        if let Some(notice) = &self.agent.notice {
            body = body.child(div().text_color(rgb(colors.warning)).child(notice.clone()));
        }
        if self.agent.agents.as_ref().is_some_and(Vec::is_empty) {
            body = body.child(div().text_color(rgb(colors.muted)).child(
                "No agents found. Install claude-agent-acp (Claude Code) or codex-acp (Codex), then reopen this tab.",
            ));
        }

        // An agent asking permission.
        if let Some(permission) = &self.agent.permission {
            let mut options = div().flex().flex_wrap().gap_2();
            for (index, option) in permission.options.iter().enumerate() {
                let id = option.id.clone();
                let allow = option.kind.starts_with("allow");
                options = options.child(
                    button(("agent-permission", index), option.name.clone(), "", allow).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.answer_permission(Some(id.clone()), cx)
                        }),
                    ),
                );
            }
            options = options.child(
                button("agent-permission-cancel", "Cancel", "", false)
                    .on_click(cx.listener(|this, _, _, cx| this.answer_permission(None, cx))),
            );
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_2p5()
                    .rounded(appearance::ui_size(7.))
                    .border_1()
                    .border_color(rgb(colors.accent))
                    .child(Self::section_title(
                        &format!("{} asks permission", permission.agent),
                        cx,
                    ))
                    .child(div().child(permission.title.clone()))
                    .child(options),
            );
        }

        let active =
            |run: &&RunRecord| matches!(run.state, AgentState::Queued | AgentState::Running(_));
        let groups = [
            (
                "In progress",
                self.agent
                    .runs
                    .iter()
                    .rev()
                    .filter(active)
                    .collect::<Vec<_>>(),
            ),
            (
                "Complete",
                self.agent
                    .runs
                    .iter()
                    .rev()
                    .filter(|run| !active(run))
                    .collect(),
            ),
        ];
        for (title, runs) in groups {
            let mut section = div().flex().flex_col().gap_2().child(Self::section_title(
                &format!("{title} · {}", runs.len()),
                cx,
            ));
            if runs.is_empty() {
                section = section.child(div().text_color(rgb(colors.muted)).child(if title == "In progress" {
                    "Nothing running. Comment on lines in Diff, pick agents on each card, then Send."
                } else {
                    "No finished runs yet."
                }));
            }
            for run in runs {
                let said = run.said.trim();
                section = section.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .p_2p5()
                        .rounded(appearance::ui_size(7.))
                        .border_1()
                        .border_color(rgb(colors.border))
                        .bg(rgb(colors.canvas))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .min_w_0()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(format!(
                                            "{} · {} · {}",
                                            run.kind.name,
                                            run.model.name,
                                            diffbrew_ui::counted(
                                                run.comments,
                                                "comment",
                                                "comments"
                                            )
                                        )),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_color(rgb(match run.state {
                                            AgentState::Failed(_) => colors.warning,
                                            AgentState::Running(_) => colors.accent,
                                            _ => colors.muted,
                                        }))
                                        .child(Self::state_label(&run.state)),
                                ),
                        )
                        .when(!said.is_empty(), |card| {
                            card.child(
                                div()
                                    .whitespace_normal()
                                    .text_color(rgb(colors.muted))
                                    .child(said.to_owned()),
                            )
                        }),
                );
            }
            body = body.child(section);
        }
        if self.agent.run.is_some() {
            body = body.child(div().flex().child(self.send_button(cx)));
        }
        body.into_any_element()
    }

    /// The review row's Comment toggle: opens the Agent tab, whose Diff
    /// takes comments, or goes back to Details.
    pub(crate) fn agent_tab_open(&self) -> bool {
        self.agent.tab == Tab::Agent
    }

    /// Comment on and off: opens the Agent tab, whose Diff takes comments,
    /// or goes back to Details.
    pub(crate) fn toggle_agent_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent_tab_open() {
            self.agent.tab = Tab::Details;
            cx.notify();
        } else {
            self.show_agent_tab(window, cx);
        }
    }

    /// The full review row's Comment toggle; the collapsed row has it in its
    /// Options menu.
    pub(crate) fn render_agent_toggle(
        &self,
        cx: &mut Context<Self>,
    ) -> gpui_kit::component::button::Button {
        let open = self.agent_tab_open();
        button(
            "agent-comment-toggle",
            diffbrew_diff_ui::text_review::COMMENT_TOGGLE,
            "plus",
            open,
        )
        .toggled(open)
        .tooltip("Comment on lines for your coding agents, as on a pull request")
        .on_click(cx.listener(|this, _, window, cx| this.toggle_agent_tab(window, cx)))
    }

    fn chip(thread: &diffbrew_agents::comments::Thread) -> &'static str {
        match (thread.status, thread.detached) {
            (Status::Resolved, _) => "resolved",
            (_, true) => "detached",
            (Status::Pending, _) => "pending",
            (Status::Sent, _) => "sent",
        }
    }

    /// Send to agents, or Stop while they run: in the Agent tab and above the
    /// comment diff.
    fn send_button(&self, cx: &mut Context<Self>) -> gpui_kit::component::button::Button {
        if self.agent.run.is_some() {
            return button("stop-agents", "Stop agents", "", false)
                .on_click(cx.listener(|this, _, _, cx| this.stop_agents(cx)));
        }
        let ready = self.sendable();
        let label = if ready > 0 {
            format!("Send {ready} to agents")
        } else {
            "Send to agents".to_owned()
        };
        button("send-to-agents", label, "", true)
            .disabled(ready == 0)
            .tooltip("Send each pending comment to the agents its card picks, one agent after another, in this repository")
            .on_click(cx.listener(|this, _, window, cx| this.send_to_agents(window, cx)))
    }

    /// A card's agent boxes, each with its model menu: which installed agents
    /// get thread `id`, or the open composer's new thread when `id` is `None`.
    fn render_picks(&self, id: Option<u64>, enabled: bool, cx: &mut Context<Self>) -> Div {
        let colors = palette(cx);
        let picks = self.picks_for(id);
        let mut row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_3()
            .child(div().text_color(rgb(colors.muted)).child("Send to"));
        let installed = self.installed();
        if installed.is_empty() {
            return row.child(
                div()
                    .text_color(rgb(colors.muted))
                    .child("no agents installed"),
            );
        }
        let owner = cx.entity().downgrade();
        let key = id.map_or(0, |id| id as usize + 1);
        for (index, kind) in installed.into_iter().enumerate() {
            let picked = picks.iter().find(|pick| pick.kind == kind).copied();
            let shown = picked
                .map(|pick| pick.model)
                .or_else(|| kind.models.first().copied());
            let mut entry = div().flex().items_center().gap_1().child(
                Checkbox::new(("agent-pick", key * 8 + index))
                    .label(kind.name)
                    .checked(picked.is_some())
                    .disabled(!enabled)
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        let model = checked
                            .then(|| Pick::default_for(kind).map(|pick| pick.model))
                            .flatten();
                        this.set_pick(id, kind, model, cx)
                    })),
            );
            if let Some(shown) = shown {
                let owner = owner.clone();
                entry = entry.child(
                    Button::new(("agent-model", key * 8 + index))
                        .small()
                        .outline()
                        .label(shown.name)
                        .dropdown_caret(true)
                        .disabled(!enabled || picked.is_none())
                        .tooltip(format!("The model {} runs for this comment", kind.name))
                        .app_menu(move |menu, _, _| {
                            kind.models.iter().fold(menu, |menu, &model| {
                                let owner = owner.clone();
                                menu.item(
                                    PopupMenuItem::element(move |_, cx| {
                                        let muted =
                                            gpui_kit::component::Theme::global(cx).muted_foreground;
                                        div()
                                            .flex()
                                            .flex_1()
                                            .min_w_0()
                                            .items_center()
                                            .gap_3()
                                            .child(div().flex_1().child(model.name))
                                            .child(div().text_color(muted).child(model.hint))
                                    })
                                    .accessibility_label(format!("{}, {}", model.name, model.hint))
                                    .checked(model == shown)
                                    .on_click(
                                        move |_, _, cx| {
                                            let _ = owner.update(cx, |this, cx| {
                                                this.set_pick(id, kind, Some(model), cx)
                                            });
                                        },
                                    ),
                                )
                            })
                        }),
                );
            }
            row = row.child(entry);
        }
        row
    }

    /// The composer, for a new thread or a reply, with its actions.
    fn render_composer(&self, title: String, add: &'static str, cx: &mut Context<Self>) -> Div {
        let colors = palette(cx);
        let Some(input) = &self.agent.input else {
            return div();
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2p5()
            .rounded(appearance::ui_size(7.))
            .border_1()
            .border_color(rgb(colors.border))
            .bg(rgb(colors.subtle))
            .text_size(appearance::ui_text(12.))
            .child(Self::section_title(&title, cx))
            .when(add == "Add comment", |composer| {
                composer.child(self.render_picks(None, true, cx))
            })
            .child(
                Textarea::new(input)
                    .aria_label(title.clone())
                    .h(appearance::ui_size(84.))
                    .text_size(appearance::ui_text(12.)),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        button("agent-comment-add", add, "", true).on_click(
                            cx.listener(|this, _, window, cx| this.submit_draft(window, cx)),
                        ),
                    )
                    .child(
                        button("agent-comment-cancel", "Cancel", "", false).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.agent.draft = None;
                                cx.notify();
                            },
                        )),
                    ),
            )
    }

    /// A thread beneath its lines: its comments, then Reply, Resolve and
    /// Delete, or the reply's composer. A resolved thread shows its heading.
    fn render_thread(
        &self,
        thread: &diffbrew_agents::comments::Thread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = palette(cx);
        let id = thread.id;
        let replying = matches!(self.agent.draft, Some(Draft::Reply(open)) if open == id);
        let mut card = div()
            .id(("agent-thread", id as usize))
            .flex()
            .flex_col()
            .gap_1p5()
            .p_2p5()
            .rounded(appearance::ui_size(7.))
            .border_1()
            .border_color(rgb(colors.border))
            .bg(rgb(colors.panel))
            .text_size(appearance::ui_text(12.))
            .text_color(rgb(colors.text))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(rgb(colors.muted))
                            .child(thread.label()),
                    )
                    .child(
                        div()
                            .text_color(rgb(colors.muted))
                            .child(Self::chip(thread)),
                    ),
            );
        if thread.status != Status::Resolved {
            for comment in &thread.comments {
                card = card.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(if comment.from_agent {
                                    colors.accent
                                } else {
                                    colors.text
                                }))
                                .child(comment.author.clone()),
                        )
                        .child(div().whitespace_normal().child(comment.body.clone())),
                );
            }
        }
        if thread.status == Status::Pending {
            card = card.child(self.render_picks(Some(id), self.agent.run.is_none(), cx));
        }
        if replying {
            card = card.child(self.render_composer("Reply".to_owned(), "Reply", cx));
        } else {
            card = card.child(
                div()
                    .flex()
                    .gap_2()
                    .ml(-diffbrew_ui::controls::ghost_pull(window))
                    .child(
                        button(("agent-thread-reply", id as usize), "Reply", "", false).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.start_reply(id, window, cx)
                            }),
                        ),
                    )
                    .when(thread.status != Status::Resolved, |row| {
                        row.child(
                            button(("agent-thread-resolve", id as usize), "Resolve", "", false)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.edit_thread(id, true, cx)
                                })),
                        )
                    })
                    .child(
                        button(("agent-thread-delete", id as usize), "Delete", "", false).on_click(
                            cx.listener(move |this, _, _, cx| this.edit_thread(id, false, cx)),
                        ),
                    ),
            );
        }
        card.into_any_element()
    }

    /// Diff while the Agent tab is open: the patch's rows, each changed or
    /// context line with a + on hover, and each thread opened beneath its
    /// last line, as on a pull request.
    pub(crate) fn render_comment_diff(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = palette(cx);
        let (Some(target), Some(lines)) = (self.agent_target(), self.agent_patch()) else {
            return div().into_any_element();
        };
        let set = self
            .agent_repository()
            .and_then(|repository| self.agent.set(&repository));
        let last = lines.len().saturating_sub(1);
        let mut items = Vec::with_capacity(lines.len() + 8);
        let mut beneath: HashMap<usize, Vec<Item>> = HashMap::new();
        for thread in set
            .iter()
            .flat_map(|set| &set.threads)
            .filter(|t| t.target == target)
        {
            let item = Item::Thread {
                id: thread.id,
                comments: thread.comments.len(),
                status: thread.status,
                replying: matches!(self.agent.draft, Some(Draft::Reply(open)) if open == thread.id),
            };
            if thread.detached {
                // Its lines are gone: it heads the file.
                items.push(item);
            } else {
                let end = (thread.anchor.row + thread.anchor.quote.len()).saturating_sub(1);
                beneath.entry(end.min(last)).or_default().push(item);
            }
        }
        let composer = match &self.agent.draft {
            Some(Draft::New {
                target: open,
                anchor,
            }) if *open == target => Some((anchor.row + anchor.quote.len()).saturating_sub(1)),
            _ => None,
        };
        for row in 0..lines.len() {
            items.push(Item::Row(row));
            if let Some(threads) = beneath.remove(&row) {
                items.extend(threads);
            }
            if composer == Some(row) {
                items.push(Item::Composer);
            }
        }
        let widest = lines
            .iter()
            .flat_map(|l| [l.old, l.new])
            .flatten()
            .max()
            .unwrap_or(0);
        let shown = &self.agent.list;
        shown
            .column
            .set(px(diffbrew_diff_model::gutter::line_number_column_width(
                widest,
            ) * appearance::code_scale()));
        *shown.lines.borrow_mut() = Rc::new(lines);
        if *shown.items.borrow() != items {
            // New entries are measured again; the rows in view stay put.
            let top = shown.state.logical_scroll_top();
            shown.state.reset(items.len());
            shown.state.scroll_to(top);
            *shown.items.borrow_mut() = items;
        }
        let pending = set.map_or(0, CommentSet::pending_count);
        let header = div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_1()
            .bg(rgb(colors.panel))
            .border_b_1()
            .border_color(rgb(colors.border))
            .text_size(appearance::ui_text(12.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(rgb(colors.muted))
                    .child("Click + on a line to comment · Shift-click + to cover several lines"),
            )
            .when(pending > 0, |header| {
                header.child(
                    div()
                        .text_color(rgb(colors.muted))
                        .child(format!("{pending} pending")),
                )
            })
            .child(self.send_button(cx));
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div().flex_1().min_h_0().bg(rgb(colors.canvas)).child(
                    list(
                        shown.state.clone(),
                        cx.processor(|this, index: usize, window, cx| {
                            this.render_comment_item(index, window, cx)
                        }),
                    )
                    .size_full(),
                ),
            )
            .into_any_element()
    }

    fn render_comment_item(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let item = self.agent.list.items.borrow().get(index).cloned();
        let inset = |child: AnyElement| div().px_3().py_1p5().child(child).into_any_element();
        match item {
            Some(Item::Row(row)) => self.render_comment_row(row, window, cx),
            Some(Item::Thread { id, .. }) => {
                let thread = self
                    .agent_repository()
                    .and_then(|repository| self.agent.set(&repository))
                    .and_then(|set| set.get(id))
                    .cloned();
                match thread {
                    Some(thread) => inset(self.render_thread(&thread, window, cx)),
                    None => div().into_any_element(),
                }
            }
            Some(Item::Composer) => {
                let title = match &self.agent.draft {
                    Some(Draft::New { target, anchor }) => {
                        let (old, new) = anchor.first_numbers();
                        let rows = anchor.quote.len();
                        match (new.or(old), rows) {
                            (Some(line), 1) => {
                                format!("Comment on {}:{line}", target.display_path())
                            }
                            (Some(line), rows) => {
                                format!(
                                    "Comment on {}:{line} · {rows} lines",
                                    target.display_path()
                                )
                            }
                            (None, _) => format!("Comment on {}", target.display_path()),
                        }
                    }
                    _ => "Comment".to_owned(),
                };
                inset(
                    self.render_composer(title, "Add comment", cx)
                        .into_any_element(),
                )
            }
            None => div().into_any_element(),
        }
    }

    /// One patch row: its old and new line numbers, its text on its change's
    /// colour, and on hover a + that opens the composer on it.
    fn render_comment_row(
        &self,
        row: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = palette(cx);
        let lines = self.agent.list.lines.borrow().clone();
        let Some(line) = lines.get(row) else {
            return div().into_any_element();
        };
        let column = self.agent.list.column.get();
        let scale = window.scale_factor();
        let height = px((f32::from(appearance::code_text()) * 1.5 * scale).round() / scale);
        let added = line.new.is_some() && line.old.is_none();
        let removed = line.old.is_some() && line.new.is_none();
        let commentable = line.old.is_some() || line.new.is_some();
        let selected = matches!(&self.agent.draft, Some(Draft::New { anchor, .. })
            if (anchor.row..anchor.row + anchor.quote.len()).contains(&row));
        let background = if selected {
            colors.selected
        } else if added {
            colors.added_background
        } else if removed {
            colors.removed_background
        } else if line.text.starts_with("@@") {
            colors.subtle
        } else {
            colors.canvas
        };
        let padding = px(diffbrew_diff_model::gutter::CELL_PADDING * appearance::code_scale());
        let number = |n: Option<u64>| {
            div()
                .w(column)
                .flex_shrink_0()
                .flex()
                .justify_end()
                .pr(padding)
                .text_color(rgb(colors.line_number))
                .child(n.map(|n| n.to_string()).unwrap_or_default())
        };
        let group = SharedString::from(format!("comment-row-{row}"));
        div()
            .id(("comment-row", row))
            .group(group.clone())
            .relative()
            .w_full()
            .h(height)
            .flex()
            .items_center()
            .bg(rgb(background))
            .text_size(appearance::code_text())
            .code_font(cx)
            .text_color(rgb(colors.text))
            .child(number(line.old))
            .child(number(line.new))
            .child(
                div()
                    .pl(px(8.))
                    .flex_1()
                    .min_w_0()
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .child(line.text.clone()),
            )
            .when(selected, |row| {
                row.child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(2.))
                        .bg(rgb(colors.accent)),
                )
            })
            .when(commentable, |element| {
                element.child(
                    div()
                        .id(("comment-row-add", row))
                        .absolute()
                        .left(px(2.))
                        .top_0()
                        .size(height)
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(4.))
                        .bg(rgb(colors.accent))
                        .opacity(0.)
                        .group_hover(group, |style| style.opacity(1.))
                        .cursor_pointer()
                        .child(diffbrew_ui::controls::icon(
                            "plus",
                            11.,
                            colors.accent_foreground,
                        ))
                        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                            this.open_composer(row, event.modifiers().shift, window, cx)
                        })),
                )
            })
            .into_any_element()
    }
}
