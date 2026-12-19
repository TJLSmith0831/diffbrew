//! Changes' scrolling diff: every listed change's patch, one section per
//! file, read in the background (`Job::WorkingPatches`) and drawn as one
//! virtualized list while no file is chosen. It is read-only: each section's
//! header stages, discards or opens its file, and the opened file's own view
//! keeps line and hunk staging.

use super::*;
use diffbrew_core::ChangeArea;
use diffbrew_ui::appearance::CodeFont as _;
use diffbrew_worker::FilePatch;
use gpui_kit::{ListAlignment, ListState, list};

/// The patches a read brought and the list rows they flatten into, built
/// once as the read lands so a frame only draws the rows on screen.
pub(crate) struct WorkingDiff {
    pub(crate) patches: Arc<Vec<FilePatch>>,
    rows: Vec<Row>,
    /// The list's scroll and measured heights: headers stand taller than
    /// code lines, so rows are measured as they come on screen.
    state: ListState,
}

#[derive(Clone, Copy)]
enum Row {
    Header(usize),
    Line(usize, usize),
    Note(usize),
}

impl WorkingDiff {
    pub(crate) fn new(patches: Arc<Vec<FilePatch>>) -> Self {
        let mut rows = Vec::new();
        for (file, patch) in patches.iter().enumerate() {
            rows.push(Row::Header(file));
            match &patch.lines {
                Ok(lines) => rows.extend((0..lines.len()).map(|line| Row::Line(file, line))),
                Err(_) => rows.push(Row::Note(file)),
            }
        }
        let state = ListState::new(rows.len(), ListAlignment::Top, px(400.));
        Self {
            patches,
            rows,
            state,
        }
    }
}

impl Diffbrew {
    /// Owes the scrolling diff a read of every listed change's patch, each
    /// file's unstaged side, then each staged one, as the list groups them.
    pub(crate) fn request_working_patches(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.working_diff_owed = true;
        self.try_working_patches(window, cx);
    }

    /// Reads the scrolling diff owed, unless another passive read holds the
    /// reader: that read calls this again as it ends
    /// (`try_automatic_refresh`).
    pub(crate) fn try_working_patches(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.working_diff_owed || self.reader_held() || self.operation_busy.is_some() {
            return;
        }
        self.working_diff_owed = false;
        let (Some(repo), Some(status)) = (self.repository.clone(), self.work_status.clone()) else {
            return;
        };
        if self.mode != WorkspaceMode::Working
            || self.working_selected.is_some()
            || status.entries.is_empty()
        {
            self.working_diff = None;
            self.working_diff_task = None;
            return;
        }
        let unstaged = status
            .entries
            .iter()
            .filter(|entry| entry.unstaged.is_some() || entry.untracked || entry.conflicted)
            .map(|entry| (entry.clone(), ChangeArea::Unstaged));
        let staged = status
            .entries
            .iter()
            .filter(|entry| entry.staged.is_some())
            .map(|entry| (entry.clone(), ChangeArea::Staged));
        let files = unstaged.chain(staged).collect();
        let repository = repo.path().to_owned();
        let response = self.worker.submit(Job::WorkingPatches { repo, files });
        self.working_diff_task = Some(cx.spawn_in(window, async move |this, cx| {
            let reply = response.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.working_diff_task = None;
                // A read for another repository, or one that lands after a
                // file was opened, shows nothing.
                let shown = this.path.as_ref() == Some(&repository)
                    && this.mode == WorkspaceMode::Working
                    && this.working_selected.is_none();
                match reply {
                    Ok(Ok(Output::WorkingPatches(patches))) if shown => {
                        this.working_diff = Some(WorkingDiff::new(patches));
                        cx.notify();
                    }
                    // Superseded by a read started since, which asks again
                    // as it ends. A read that failed with none running
                    // leaves the pane's empty state until the next status.
                    _ if shown && this.reader_held() => this.working_diff_owed = true,
                    _ => {}
                }
                this.try_automatic_refresh(window, cx);
            });
        }));
    }

    /// Back from one file's view to every change's: the selection goes and
    /// the scrolling diff is read again.
    pub(crate) fn show_all_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.operation_busy.is_some() {
            return;
        }
        self.invalidate_read();
        self.working_selected = None;
        self.clear_preview();
        self.files.clear();
        self.file_paths.reset();
        self.selected_file = None;
        self.request_working_patches(window, cx);
        cx.notify();
    }

    /// Opens a section's file in its own view, found again in the status by
    /// its raw path, so a status read since the patches came cannot open
    /// another file.
    pub(crate) fn open_patch(&mut self, file: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(patch) = self
            .working_diff
            .as_ref()
            .and_then(|diff| diff.patches.get(file))
        else {
            return;
        };
        let (path, area) = (patch.entry.path.clone(), patch.area);
        let index = self.work_status.as_ref().and_then(|status| {
            status
                .entries
                .iter()
                .position(|entry| crate::working_selection::same_path(&entry.path, &path))
        });
        if let Some(index) = index {
            self.select_working(index, area, window, cx);
        }
    }

    pub(crate) fn render_working_diff(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let state = self.working_diff.as_ref()?.state.clone();
        Some(
            div()
                .debug_selector(|| "working-diff".into())
                .size_full()
                .child(
                    list(
                        state,
                        cx.processor(|this, row: usize, window, cx| {
                            this.render_working_diff_row(row, window, cx)
                        }),
                    )
                    .size_full(),
                )
                .into_any_element(),
        )
    }

    fn render_working_diff_row(
        &self,
        row: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = palette(cx);
        let Some(diff) = self.working_diff.as_ref() else {
            return div().into_any_element();
        };
        let scale = window.scale_factor();
        let height = px((f32::from(appearance::ui_size(40.)) * scale).round() / scale);
        let line_height = px((f32::from(appearance::code_text()) * 1.5 * scale).round() / scale);
        match diff.rows[row] {
            Row::Header(file) => {
                let patch = &diff.patches[file];
                let staged = patch.area == ChangeArea::Staged;
                let path = patch.entry.path.display().to_string();
                let busy = self.operation_busy.is_some();
                let paths = patch.entry.paths();
                let shown = patch.entry.path.clone();
                let discard = (!staged && !patch.entry.conflicted).then(|| {
                    let entry = patch.entry.clone();
                    button(("working-diff-discard", file), "Discard", "", false)
                        .flex_shrink_0()
                        .tab_stop(false)
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_discard(entry.clone(), window, cx)
                        }))
                });
                // Its buttons are the pointer's: out of the Tab order, as
                // the file list's rows stage, discard (their menu) and open
                // (selecting them) each file by keyboard.
                // The path takes what room the buttons leave, down to its
                // minimum; narrower than that, the buttons wrap beneath it,
                // each whole.
                div()
                    .id(("working-diff-header", file))
                    .min_h(height)
                    .px_3()
                    .py_1()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .bg(rgb(colors.panel))
                    .border_t_1()
                    .border_b_1()
                    .border_color(rgb(colors.border))
                    .child(
                        div()
                            .flex_1()
                            .min_w(appearance::ui_size(96.))
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .child(path),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(appearance::ui_text(11.))
                            .text_color(rgb(colors.muted))
                            .child(if staged { "Staged" } else { "Unstaged" }),
                    )
                    .child(
                        button(
                            ("working-diff-stage", file),
                            if staged { "Unstage" } else { "Stage" },
                            "",
                            false,
                        )
                        .flex_shrink_0()
                        .tab_stop(false)
                        .disabled(busy || patch.entry.conflicted)
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.stage_working_paths(paths.clone(), &shown, staged, window, cx)
                            },
                        )),
                    )
                    .children(discard)
                    .child(
                        button(("working-diff-open", file), "Open", "", false)
                            .flex_shrink_0()
                            .tab_stop(false)
                            .debug_selector(move || format!("working-diff-open-{file}"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_patch(file, window, cx)
                            })),
                    )
                    .into_any_element()
            }
            Row::Note(file) => {
                let why = diff.patches[file]
                    .lines
                    .as_ref()
                    .err()
                    .cloned()
                    .unwrap_or_default();
                div()
                    .min_h(height)
                    .px_3()
                    .py_2()
                    .text_color(rgb(colors.muted))
                    .child(why)
                    .into_any_element()
            }
            Row::Line(file, line) => {
                let text = diff.patches[file]
                    .lines
                    .as_ref()
                    .ok()
                    .and_then(|lines| lines.get(line))
                    .cloned()
                    .unwrap_or_default();
                let (background, color) = if text.starts_with("@@") {
                    (colors.subtle, colors.muted)
                } else if text.starts_with('+') {
                    (colors.added_background, colors.text)
                } else if text.starts_with('-') {
                    (colors.removed_background, colors.text)
                } else {
                    (colors.canvas, colors.text)
                };
                // A long line wraps: the list measures each row as it comes
                // on screen, so a wrapped line only stands taller.
                div()
                    .min_h(line_height)
                    .px_3()
                    .whitespace_normal()
                    .bg(rgb(background))
                    .text_color(rgb(color))
                    .text_size(appearance::code_text())
                    .line_height(line_height)
                    .code_font(cx)
                    .child(text)
                    .into_any_element()
            }
        }
    }
}
