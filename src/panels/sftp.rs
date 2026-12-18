//! `SftpPanel`: remote file browser over the SFTP subsystem of an existing
//! [`SshSession`] (the *same* connection as the terminal — CLAUDE.md §2: one
//! Session, one connection). Renders a layout driven by gpui-component
//! primitives:
//!
//! 1. Toolbar — `Button` icon buttons (new file / new folder / upload /
//!    download / delete / up / refresh) with tooltips.
//! 2. Path bar — current remote path + copy-path button.
//! 3. File list — `DataTable` with 4 columns (name / mtime / size / perms),
//!    sortable, keyboard-navigable, virtual-scrolled.
//! 4. Status row — total item count + total bytes.
//! 5. Transfers section — header + live list of background downloads/uploads
//!    with progress bars (or empty-state "无传输记录").
//! 6. Bottom path bar — full path echo.
//!
//! The top (file browser) and bottom (transfers) panes are split by a
//! gpui-kit `v_resizable` group, so the divider carries the standard themed
//! handle (hairline + hover/drag pill) and clamps resizing to the available
//! panel height.
//!
//! Background transfers (CLAUDE.md §2 + the SshSession refactor): every
//! download/upload runs as a tokio task spawned by the session thread, so the
//! SSH shell channel stays responsive during transfers. The panel listens to
//! `TransferEvent`s via `cx.spawn`-ed pump tasks that update the matching
//! `Transfer` row and call `cx.notify()` to trigger a repaint.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use gpui_kit::component::button::{Button, ButtonVariants, DropdownButton};
use gpui_kit::component::dock::{BasePanel, Panel, PanelEvent};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::resizable::{resizable_panel, v_resizable};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::table::{
    Column, ColumnSort, DataTable, TableDelegate, TableEvent, TableState,
};
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable, StyledExt, WindowExt,
};
use gpui_kit::{
    App, AppContext, AsyncApp, Background, ClipboardItem, Context, Div, Entity, FocusHandle,
    Focusable, InteractiveElement, IntoElement, ParentElement, Pixels, Render, SharedString,
    Stateful, StatefulInteractiveElement, Styled, Subscription, TextAlign, WeakEntity, Window, div,
    prelude::FluentBuilder, px,
};

use crate::panels::icons::{AppIcon, icon};
use crate::ui::{UiTokensExt, empty_state, inset_focus_ring, tabular_nums};
use crate::workspace::Workspace;

use crate::terminal::ssh::{
    SftpEntry, SshSession, TransferDirection, TransferEvent, TransferHandle,
};

/// Status of a single transfer.
#[derive(Clone, Debug, PartialEq, Eq)]
enum TransferStatus {
    Queued,
    Active,
    /// User-paused: the streaming loop stopped doing I/O but its file
    /// handles are still open (see `SshSession::sftp_pause`). Set locally
    /// by `pause_transfer`/cleared by `resume_transfer` — no backend
    /// round-trip event exists for this transition.
    Paused,
    Done,
    /// A directory transfer completed but skipped one or more files
    /// (`TransferEvent::DoneWithFailures`) — carries their remote paths for
    /// display. Never constructed for single-file transfers.
    DoneWithFailures(Vec<String>),
    Failed(String),
    Cancelled,
}

/// One row in the transfer list (the bottom section of the panel).
struct Transfer {
    id: u64,
    name: String,
    direction: TransferDirection,
    total: u64,
    transferred: u64,
    status: TransferStatus,
    started_at: Instant,
    /// Cumulative time this transfer has spent `Paused`, excluding any
    /// currently-ongoing pause (see `paused_since`) — added there instead.
    /// Kept out of `speed_bytes_per_sec`'s elapsed-time denominator so a
    /// paused transfer's average speed doesn't permanently understate
    /// itself after resuming.
    paused_duration: Duration,
    /// `Some(when this pause began)` while `status == Paused`, `None`
    /// otherwise. `resume_transfer` folds the elapsed time into
    /// `paused_duration` and clears this back to `None`.
    paused_since: Option<Instant>,
    /// The local-disk path of this transfer (download destination or upload
    /// source) — powers the completed-transfer context menu's "open
    /// file"/"open folder"/"delete"/"properties" actions, all of which are
    /// OS-level operations on the local copy regardless of transfer
    /// direction. Empty until known: for uploads, the path isn't picked
    /// until the async file-picker dialog resolves.
    local_path: PathBuf,
}

impl Transfer {
    /// 0.0..=1.0 — safe when `total == 0` (treats as fully done if status
    /// says so).
    fn progress(&self) -> f32 {
        if self.total == 0 {
            match self.status {
                TransferStatus::Done | TransferStatus::DoneWithFailures(_) => 1.0,
                _ => 0.0,
            }
        } else {
            (self.transferred as f32 / self.total as f32).clamp(0.0, 1.0)
        }
    }

    /// Average transfer rate since the transfer started, in bytes/sec,
    /// excluding any time spent `Paused` (both completed pauses, in
    /// `paused_duration`, and a currently-ongoing one via `paused_since`).
    /// Averaged over the whole (pause-adjusted) elapsed duration — simple,
    /// needs no extra polling, and re-derives itself from
    /// `transferred`/`started_at` on every render as new progress events
    /// arrive. `elapsed` is floored at 50ms so a transfer whose first
    /// render already has a large `transferred` (a fast local disk, or a
    /// big first chunk arriving before much wall-clock time has passed)
    /// doesn't produce a spuriously huge rate from dividing by a
    /// near-zero duration.
    fn speed_bytes_per_sec(&self) -> f64 {
        let mut paused = self.paused_duration;
        if let Some(since) = self.paused_since {
            paused += since.elapsed();
        }
        let elapsed = self
            .started_at
            .elapsed()
            .saturating_sub(paused)
            .as_secs_f64()
            .max(0.05);
        self.transferred as f64 / elapsed
    }
}

/// Kind of pending new-fs-item creation. When set, an inline name-entry
/// row is rendered below the toolbar; Enter commits the operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingOpKind {
    NewFile,
    NewFolder,
    /// Renaming the entry at this row index (in `FileTableDelegate::entries`).
    Rename(usize),
}

/// Delegate that feeds the `DataTable` from the panel's `entries` vec.
struct FileTableDelegate {
    /// Every entry the server returned for the current directory,
    /// unfiltered. `entries` (below) is derived from this by
    /// `apply_hidden_filter` — kept separately so toggling hidden files
    /// doesn't need a fresh SFTP round-trip.
    all_entries: Vec<SftpEntry>,
    entries: Vec<SftpEntry>,
    columns: Vec<Column>,
    /// Mirrors `TableState::selected_row()` from `TableEvent::SelectRow` so
    /// `render_tr` can draw the accent stripe without re-reading the table
    /// entity while it is being updated.
    selected_row: Option<usize>,
    panel: WeakEntity<SftpPanel>,
}

impl FileTableDelegate {
    fn new(panel: WeakEntity<SftpPanel>) -> Self {
        Self {
            all_entries: Vec::new(),
            entries: Vec::new(),
            selected_row: None,
            columns: vec![
                Column::new("name", rust_i18n::t!("Sftp.col_name")).width(px(220.)).sortable(),
                Column::new("size", rust_i18n::t!("Sftp.col_size")).width(px(64.)).sortable().text_right(),
                Column::new("mtime", rust_i18n::t!("Sftp.col_mtime")).width(px(110.)),
                Column::new("perms", rust_i18n::t!("Sftp.col_perms")).width(px(72.)),
            ],
            panel,
        }
    }

    /// Recompute the displayed `entries` from `all_entries`, filtering out
    /// dotfiles (names starting with `.`) unless `show_hidden` is true, and
    /// re-fit the Name column to the (possibly changed) set of visible
    /// names — this runs on every fresh directory load and hidden-file
    /// toggle, the two moments the directory's contents actually change; a
    /// manual column drag in between is left alone.
    fn apply_hidden_filter(&mut self, show_hidden: bool) {
        self.entries = if show_hidden {
            self.all_entries.clone()
        } else {
            self.all_entries
                .iter()
                .filter(|e| !e.name.starts_with('.'))
                .cloned()
                .collect()
        };
        if let Some(col) = self.columns.iter_mut().find(|c| c.key.as_ref() == "name") {
            col.width = fit_name_column_width(&self.entries);
        }
    }
}

impl TableDelegate for FileTableDelegate {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.entries.len()
    }

    /// Re-translates `name` fresh on every call rather than trusting
    /// whatever was baked into `self.columns` at construction time —
    /// `FileTableDelegate` (and its `SftpPanel`/`TableState`) live for as
    /// long as the SFTP tab stays open, easily longer than one language
    /// switch, and gpui-component's own `render_th` already calls this on
    /// every header repaint, so this needs no extra sync/observer plumbing
    /// the way `SessionsPanel`'s search placeholder did. `width`/`sortable`/
    /// etc. still come from `self.columns[col_ix]` — that's real persisted
    /// state (user-resized widths, see `SftpPanel`'s `ColumnWidthsChanged`
    /// handling), not translated text, so it must NOT be rebuilt from
    /// scratch here.
    fn column(&self, col_ix: usize, _: &App) -> Column {
        let mut col = self.columns[col_ix].clone();
        col.name = match col.key.as_ref() {
            "name" => rust_i18n::t!("Sftp.col_name").into(),
            "mtime" => rust_i18n::t!("Sftp.col_mtime").into(),
            "size" => rust_i18n::t!("Sftp.col_size").into(),
            "perms" => rust_i18n::t!("Sftp.col_perms").into(),
            _ => col.name,
        };
        col
    }

    fn th_bg(&self, _col_ix: usize, cx: &App) -> Option<Background> {
        Some(cx.ui().colors.table_head.into())
    }

    fn render_th(
        &mut self,
        col_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let t = cx.ui();
        let col = &self.columns[col_ix];
        let name: SharedString = match col.key.as_ref() {
            "name" => rust_i18n::t!("Sftp.col_name").into(),
            "mtime" => rust_i18n::t!("Sftp.col_mtime").into(),
            "size" => rust_i18n::t!("Sftp.col_size").into(),
            "perms" => rust_i18n::t!("Sftp.col_perms").into(),
            other => SharedString::from(other.to_string()),
        };
        let is_right = col.align == TextAlign::Right;
        div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .when(is_right, |d| d.justify_end())
            .text_size(t.text.xs)
            .font_medium()
            .text_color(t.colors.text_secondary)
            .child(name)
    }

    fn render_tr(
        &mut self,
        row_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> Stateful<Div> {
        let t = cx.ui();
        div().id(("row", row_ix)).when(
            self.selected_row == Some(row_ix),
            |d| d.border_l_2().border_color(t.colors.primary),
        )
    }

    fn context_menu(
        &mut self,
        row_ix: usize,
        menu: PopupMenu,
        _window: &mut Window,
        _cx: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        let Some(entry) = self.entries.get(row_ix) else {
            return menu;
        };
        let is_dir = entry.is_dir;
        let name_for_open = entry.name.clone();

        let panel_open = self.panel.clone();
        let panel_download = self.panel.clone();
        let panel_rename = self.panel.clone();
        let panel_properties = self.panel.clone();
        let panel_copy = self.panel.clone();
        let panel_delete = self.panel.clone();

        let open_icon = if is_dir {
            Icon::new(IconName::FolderOpen)
        } else {
            Icon::new(IconName::FileText)
        };

        menu.item(
            PopupMenuItem::new(rust_i18n::t!("Sftp.open"))
                .icon(open_icon)
                .on_click(move |_ev, window, cx| {
                    let _ = panel_open.update(cx, |panel, cx| {
                        if is_dir {
                            panel.enter_dir(&name_for_open, window, cx);
                        } else {
                            panel.download(&name_for_open, cx);
                        }
                    });
                }),
        )
        .item(
            PopupMenuItem::new(rust_i18n::t!("Sftp.download"))
                .icon(icon(AppIcon::Download))
                .on_click(move |_ev, window, cx| {
                    let _ = panel_download.update(cx, |panel, cx| panel.download_selected(window, cx));
                }),
        )
        .separator()
        .item(
            PopupMenuItem::new(rust_i18n::t!("Sftp.rename"))
                .icon(icon(AppIcon::Pencil))
                .on_click(move |_ev, window, cx| {
                    let _ = panel_rename.update(cx, |panel, cx| panel.rename_entry(row_ix, window, cx));
                }),
        )
        .item(
            PopupMenuItem::new(rust_i18n::t!("Sftp.properties"))
                .icon(Icon::new(IconName::Info))
                .on_click(move |_ev, window, cx| {
                    let _ = panel_properties
                        .update(cx, |panel, cx| panel.show_properties(row_ix, window, cx));
                }),
        )
        .separator()
        .item(
            PopupMenuItem::new(rust_i18n::t!("Sftp.copy_path"))
                .icon(Icon::new(IconName::Copy))
                .on_click(move |_ev, _window, cx| {
                    let _ = panel_copy.update(cx, |panel, cx| panel.copy_entry_path(row_ix, cx));
                }),
        )
        .separator()
        .item(
            PopupMenuItem::new(rust_i18n::t!("Sftp.delete"))
                .icon(icon(AppIcon::Delete))
                .danger()
                .on_click(move |_ev, window, cx| {
                    let _ = panel_delete.update(cx, |panel, cx| panel.delete_selected(window, cx));
                }),
        )
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let t = cx.ui();
        let entry = &self.entries[row_ix];
        let col = &self.columns[col_ix];

        match col.key.as_ref() {
            "name" => {
                let display_name = if entry.is_dir {
                    format!("{}/", entry.name)
                } else {
                    entry.name.clone()
                };
                let (file_icon, icon_color) = if entry.is_dir {
                    (AppIcon::Folder, t.colors.primary)
                } else {
                    (AppIcon::NewFile, t.colors.text_tertiary)
                };
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(t.space.sm)
                    .overflow_hidden()
                    .child(icon(file_icon).size(px(14.0)).text_color(icon_color))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_color(t.colors.text_primary)
                            .when(entry.is_dir, |d| d.font_medium())
                            .child(SharedString::from(display_name)),
                    )
                    .into_any_element()
            }
            "mtime" => div()
                .w_full()
                .text_size(t.text.xs)
                .font_features(tabular_nums())
                .text_color(t.colors.text_tertiary)
                .child(SharedString::from(human_mtime(entry.mtime)))
                .into_any_element(),
            "size" => div()
                .w_full()
                .text_size(t.text.xs)
                .font_features(tabular_nums())
                .text_right()
                .text_color(t.colors.text_tertiary)
                .child(SharedString::from(if entry.is_dir {
                    "—".to_string()
                } else {
                    human_size(entry.size)
                }))
                .into_any_element(),
            "perms" => div()
                .w_full()
                .text_size(t.text.xs)
                .text_color(t.colors.text_tertiary)
                .child(SharedString::from(human_perms(entry.perms)))
                .into_any_element(),
            _ => div().into_any_element(),
        }
    }

    fn perform_sort(
        &mut self,
        col_ix: usize,
        sort: ColumnSort,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) {
        let key = self.columns[col_ix].key.as_ref();
        match (key, sort) {
            ("name", ColumnSort::Ascending) => self.entries.sort_by(|a, b| a.name.cmp(&b.name)),
            ("name", ColumnSort::Descending) => self.entries.sort_by(|a, b| b.name.cmp(&a.name)),
            ("size", ColumnSort::Ascending) => self.entries.sort_by_key(|e| e.size),
            ("size", ColumnSort::Descending) => {
                self.entries.sort_by_key(|e| std::cmp::Reverse(e.size))
            }
            ("mtime", ColumnSort::Ascending) => self.entries.sort_by_key(|e| e.mtime),
            ("mtime", ColumnSort::Descending) => {
                self.entries.sort_by_key(|e| std::cmp::Reverse(e.mtime))
            }
            _ => {}
        }
    }
}

pub struct SftpPanel {
    session: Arc<SshSession>,
    label: SharedString,
    focus_handle: FocusHandle,
    path: String,
    /// Monotonic generation for in-flight `read_dir` requests. Only the most
    /// recently issued refresh may apply its result, so a stale response
    /// from an earlier directory cannot overwrite the current listing.
    read_dir_seq: u64,
    table_state: Entity<TableState<FileTableDelegate>>,
    status: String,
    /// True while a `read_dir` request is in flight (drives the loading
    /// placeholder and the status row spinner).
    loading: bool,
    /// When true the path bar shows the editable input instead of the
    /// breadcrumb trail (toggled by the pencil button / Enter / blur).
    path_editing: bool,
    transfers: Vec<Transfer>,
    path_input: Option<Entity<InputState>>,
    _path_sub: Option<Subscription>,
    /// Initial height of the bottom (transfers) pane. The live height is
    /// managed by the panel's `v_resizable` group.
    transfer_pane_height: Pixels,
    /// Inline name-entry row: shown when the user clicks 新建文件 / 新建文件夹.
    pending_op: Option<(PendingOpKind, Entity<InputState>)>,
    /// Default local download directory. Editable in the bottom bar.
    download_dir: PathBuf,
    /// Whether dotfiles (names starting with `.`) are shown. Toggled by the
    /// toolbar's hidden-files button; not persisted.
    show_hidden: bool,
    /// Most-recently-visited directories, oldest first, capped at 20. Shown
    /// by the path bar's history dropdown; not persisted.
    history: Vec<String>,
    /// Back-reference for cwd-sync — see `send_path_to_terminal`/
    /// `sync_cwd_from_terminal`.
    workspace: WeakEntity<Workspace>,
}

impl SftpPanel {
    pub fn new(
        session: Arc<SshSession>,
        label: impl Into<SharedString>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let download_dir = download_default_dir();
        let panel = cx.entity().downgrade();
        let delegate = FileTableDelegate::new(panel);
        let table_state = cx.new(|cx| {
            TableState::new(delegate, window, cx)
                .row_selectable(true)
                .col_resizable(true)
                .sortable(true)
        });
        let mut this = Self {
            session,
            label: label.into(),
            focus_handle: cx.focus_handle(),
            path: ".".to_string(),
            read_dir_seq: 0,
            table_state,
            status: String::new(),
            loading: true,
            path_editing: false,
            transfers: Vec::new(),
            path_input: None,
            _path_sub: None,
            transfer_pane_height: px(200.0),
            pending_op: None,
            download_dir,
            show_hidden: false,
            history: Vec::new(),
            workspace,
        };
        // Wire double-click → enter dir / download. Needs `window`, so we
        // call it here in `new()` before `refresh`.
        this.wire_table_events(window, cx);
        this.refresh(cx);

        // Resolve "." → absolute home dir so the bottom path bar and top
        // path input show e.g. /home/user immediately.
        let session = this.session.clone();
        let _table_state = this.table_state.clone();
        cx.spawn(async move |this, cx| {
            let rx = session.sftp_realpath(".".to_string());
            if let Ok(Ok(resolved)) = rx.recv_async().await {
                let fin = resolved.trim_end_matches('/').to_string();
                let fin = if fin.is_empty() { "/".to_string() } else { fin };
                let _ = this.update(cx, |this, cx| {
                    // Only adopt the resolved home path if the user hasn't
                    // already navigated somewhere else while it was in
                    // flight; otherwise this late reply would yank the
                    // panel back home.
                    if this.path == "." {
                        if fin != this.path {
                            this.path = fin;
                            this.refresh(cx);
                        }
                        cx.notify();
                    }
                });
            }
        })
        .detach();

        this
    }

    /// Lazy initializer for the path-bar `InputState`. Called from
    /// `Render::render` (which has `&mut Window`). Returns a clone of the
    /// `Entity` so callers can pass it straight into `Input::new(...)`.
    fn ensure_path_input(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some(e) = &self.path_input {
            return e.clone();
        }
        let initial = self.path.clone();
        let entity = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("~")
                .submit_on_enter(true)
        });
        entity.update(cx, |s, cx| {
            s.set_value(initial, window, cx);
        });
        let sub = cx.subscribe_in(&entity, window, |this, _state, event, window, cx| {
            match event {
                InputEvent::PressEnter { .. } => this.commit_path(window, cx),
                InputEvent::Blur => {
                    if this.path_editing {
                        this.path_editing = false;
                        cx.notify();
                    }
                }
                _ => {}
            }
        });
        self._path_sub = Some(sub);
        self.path_input = Some(entity.clone());
        entity
    }

    /// Replaces the breadcrumb row with the path input and focuses it.
    fn begin_path_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.path_editing = true;
        if let Some(input) = &self.path_input {
            let path = self.path.clone();
            input.update(cx, |state, cx| {
                state.set_value(path, window, cx);
                state.focus(window, cx);
            });
        }
        cx.notify();
    }

    /// Shared navigation: set `self.path`, push it onto `history` (skipping
    /// a consecutive duplicate, capped at 20 entries), sync the path-bar
    /// input, and refresh. Every navigation call site (`enter_dir`, `go_up`,
    /// committing a typed path, the history dropdown, and cwd-sync) routes
    /// through this so history-pushing has exactly one implementation.
    fn navigate_to(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.history.last() != Some(&path) {
            self.history.push(path.clone());
            if self.history.len() > 20 {
                self.history.remove(0);
            }
        }
        self.path = path;
        self.sync_path_input(window, cx);
        self.refresh(cx);
        cx.notify();
    }

    fn commit_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self
            .path_input
            .as_ref()
            .expect("path_input created on first render before any Enter");
        let raw = input.read(cx).value().to_string();
        let new = if raw.trim().is_empty() || raw.trim() == "~" {
            ".".to_string()
        } else {
            raw.trim().to_string()
        };
        self.path_editing = false;
        self.navigate_to(new, window, cx);
    }

    /// Re-list the current directory.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.read_dir_seq = self.read_dir_seq.wrapping_add(1);
        let seq = self.read_dir_seq;
        self.loading = true;
        self.status.clear();
        let rx = self.session.sftp_read_dir(self.path.clone());
        let table_state = self.table_state.clone();
        cx.spawn(async move |this, cx| {
            let result = rx.recv_async().await;
            this.update(cx, |this, cx| {
                // A newer navigation superseded this request — drop the
                // stale reply rather than overwriting the current listing.
                if this.read_dir_seq != seq {
                    return;
                }
                this.loading = false;
                match result {
                    Ok(Ok(entries)) => {
                        let show_hidden = this.show_hidden;
                        table_state.update(cx, |state, cx| {
                            state.delegate_mut().all_entries = entries;
                            state.delegate_mut().apply_hidden_filter(show_hidden);
                            state.delegate_mut().selected_row = None;
                            state.refresh(cx);
                        });
                    }
                    Ok(Err(e)) => this.status = format!("read_dir failed: {e}"),
                    Err(_) => this.status = "session closed".to_string(),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn toggle_hidden_files(&mut self, cx: &mut Context<Self>) {
        self.show_hidden = !self.show_hidden;
        let show_hidden = self.show_hidden;
        self.table_state.update(cx, |state, cx| {
            state.delegate_mut().apply_hidden_filter(show_hidden);
            state.refresh(cx);
        });
        cx.notify();
    }

    fn enter_dir(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let path = remote_join(&self.path, name);
        self.navigate_to(path, window, cx);
    }

    fn go_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = remote_parent(&self.path);
        self.navigate_to(path, window, cx);
    }

    fn sync_path_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.path_input.as_ref() else {
            return;
        };
        // Skip while the user is actively editing: this runs on every
        // render (called unconditionally from `Render::render`), and
        // typing a character notifies this same input, which re-triggers
        // a render — without this guard, every keystroke would be
        // immediately overwritten by `self.path` (the last *committed*
        // navigation), making the field appear impossible to type into.
        if input.read(cx).focus_handle(cx).is_focused(window) {
            return;
        }
        let v = self.path.clone();
        let current = input.read(cx).value().to_string();
        if current != v {
            input.update(cx, |s, cx| {
                s.set_value(v, window, cx);
            });
        }
    }

    /// Ask the user where to save `name` (native Save dialog, starting in
    /// the current download directory), then start the file transfer there.
    fn download(&mut self, name: &str, cx: &mut Context<Self>) {
        let remote = remote_join(&self.path, name);
        let display_name = name.to_string();
        let suggested_name = name.to_string();
        let initial_dir = self.download_dir.clone();
        let session = self.session.clone();

        let rx = cx.prompt_for_new_path(&initial_dir, Some(&suggested_name));
        cx.spawn(async move |this, cx| {
            let local = match rx.await {
                Ok(Ok(Some(local))) => local,
                // User cancelled the dialog.
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(e)) => {
                    log::error!("failed to open save dialog for {display_name}: {e}");
                    return;
                }
            };
            this.update(cx, |this, cx| {
                this.start_download(remote, local, display_name, session, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Push a queued download row for `local` and stream `remote` into it.
    fn start_download(
        &mut self,
        remote: String,
        local: PathBuf,
        display_name: String,
        session: Arc<SshSession>,
        cx: &mut Context<Self>,
    ) {
        if let Some(parent) = local.parent()
            && !parent.as_os_str().is_empty()
        {
            if let Err(e) = std::fs::create_dir_all(parent) {
                log::warn!("failed to create download directory {}: {e}", parent.display());
            } else {
                self.download_dir = parent.to_path_buf();
            }
        }

        let placeholder_ix = self.transfers.len();
        self.transfers.push(Transfer {
            id: 0,
            name: display_name.clone(),
            direction: TransferDirection::Download,
            total: 0,
            transferred: 0,
            status: TransferStatus::Queued,
            started_at: Instant::now(),
            paused_duration: Duration::ZERO,
            paused_since: None,
            local_path: local.clone(),
        });
        cx.notify();

        cx.spawn(async move |this, cx| {
            let hrx = session.sftp_download(remote, local.clone());
            let handle = match hrx.recv_async().await {
                Ok(h) => h,
                Err(_) => {
                    this.update(cx, |this, cx| {
                        if let Some(t) = this.transfers.get_mut(placeholder_ix) {
                            t.status = TransferStatus::Failed("session closed".into());
                        }
                        cx.notify();
                    })
                    .ok();
                    return;
                }
            };
            let TransferHandle { id, events } = handle;
            let final_name = local
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or(display_name);
            let patched = this
                .update(cx, |this, cx| {
                    if let Some(t) = this.transfers.get_mut(placeholder_ix) {
                        t.id = id;
                        t.name = final_name.clone();
                        t.status = TransferStatus::Active;
                    }
                    cx.notify();
                })
                .is_ok();
            if patched {
                Self::pump_events(this, id, events, cx).await;
            }
        })
        .detach();
    }

    fn download_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (name, is_dir) = {
            let state = self.table_state.read(cx);
            let Some(ix) = state.selected_row() else {
                window.push_notification(
                    (NotificationType::Warning, rust_i18n::t!("Sftp.select_file_to_download")),
                    cx,
                );
                return;
            };
            let entries = &state.delegate().entries;
            let Some(entry) = entries.get(ix) else {
                return;
            };
            (entry.name.clone(), entry.is_dir)
        };
        if is_dir {
            self.download_dir_entry(&name, cx);
        } else {
            self.download(&name, cx);
        }
    }

    /// Ask the user which folder to download the remote directory into, then
    /// fetch the whole subtree into `<chosen>/<name>` via `sftp_download_dir`.
    /// The resulting `Transfer` row shows aggregate progress across every
    /// file in the tree (see `TransferEvent::DoneWithFailures` for the
    /// partial-failure case).
    fn download_dir_entry(&mut self, name: &str, cx: &mut Context<Self>) {
        let remote = remote_join(&self.path, name);
        let display_name = name.to_string();
        let session = self.session.clone();

        let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let dest_dir = match rx.await {
                Ok(Ok(Some(paths))) => match paths.into_iter().next() {
                    Some(path) => path,
                    None => return,
                },
                // User cancelled the dialog.
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(e)) => {
                    log::error!("failed to open folder picker for {display_name}: {e}");
                    return;
                }
            };
            let local = dest_dir.join(&display_name);
            this.update(cx, |this, cx| {
                this.start_download_dir(remote, local, display_name, dest_dir, session, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Push a queued download row for the directory transfer and stream the
    /// remote subtree into `local`.
    fn start_download_dir(
        &mut self,
        remote: String,
        local: PathBuf,
        display_name: String,
        dest_dir: PathBuf,
        session: Arc<SshSession>,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = std::fs::create_dir_all(&dest_dir) {
            log::warn!("failed to create download directory {}: {e}", dest_dir.display());
        } else {
            self.download_dir = dest_dir;
        }

        let placeholder_ix = self.transfers.len();
        self.transfers.push(Transfer {
            id: 0,
            name: display_name,
            direction: TransferDirection::Download,
            total: 0,
            transferred: 0,
            status: TransferStatus::Queued,
            started_at: Instant::now(),
            paused_duration: Duration::ZERO,
            paused_since: None,
            local_path: local.clone(),
        });
        cx.notify();

        cx.spawn(async move |this, cx| {
            let hrx = session.sftp_download_dir(remote, local.clone());
            let handle = match hrx.recv_async().await {
                Ok(h) => h,
                Err(_) => {
                    this.update(cx, |this, cx| {
                        if let Some(t) = this.transfers.get_mut(placeholder_ix) {
                            t.status = TransferStatus::Failed("session closed".into());
                        }
                        cx.notify();
                    })
                    .ok();
                    return;
                }
            };
            let TransferHandle { id, events } = handle;
            let patched = this
                .update(cx, |this, cx| {
                    if let Some(t) = this.transfers.get_mut(placeholder_ix) {
                        t.id = id;
                        t.status = TransferStatus::Active;
                    }
                    cx.notify();
                })
                .is_ok();
            if patched {
                Self::pump_events(this, id, events, cx).await;
            }
        })
        .detach();
    }

    fn upload(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        let session = self.session.clone();
        let path = self.path.clone();

        let placeholder_ix = self.transfers.len();
        self.transfers.push(Transfer {
            id: 0,
            name: "(selecting…)".into(),
            direction: TransferDirection::Upload,
            total: 0,
            transferred: 0,
            status: TransferStatus::Queued,
            started_at: Instant::now(),
            paused_duration: Duration::ZERO,
            paused_since: None,
            local_path: PathBuf::new(),
        });
        cx.notify();

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                // Dialog was cancelled (or errored) before any file was picked —
                // drop the placeholder row instead of showing a spurious failure.
                this.update(cx, |this, cx| {
                    if placeholder_ix < this.transfers.len() {
                        this.transfers.remove(placeholder_ix);
                    }
                    cx.notify();
                })
                .ok();
                return;
            };
            let Some(local) = paths.into_iter().next() else {
                this.update(cx, |this, cx| {
                    if placeholder_ix < this.transfers.len() {
                        this.transfers.remove(placeholder_ix);
                    }
                    cx.notify();
                })
                .ok();
                return;
            };
            let name = local
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "upload.bin".to_string());
            let local_path = local.clone();
            let remote = remote_join(&path, &name);
            let hrx = session.sftp_upload(local, remote);
            let handle = match hrx.recv_async().await {
                Ok(h) => h,
                Err(_) => {
                    this.update(cx, |this, cx| {
                        if let Some(t) = this.transfers.get_mut(placeholder_ix) {
                            t.status = TransferStatus::Failed("session closed".into());
                        }
                        cx.notify();
                    })
                    .ok();
                    return;
                }
            };
            let TransferHandle { id, events } = handle;
            this.update(cx, |this, cx| {
                if let Some(t) = this.transfers.get_mut(placeholder_ix) {
                    t.id = id;
                    t.name = name.clone();
                    t.status = TransferStatus::Active;
                    t.local_path = local_path.clone();
                }
                cx.notify();
            })
            .ok();
            Self::pump_events(this, id, events, cx).await;
        })
        .detach();
    }

    /// Mirrors `upload`, but lets the user pick a local folder (via a
    /// directories-only native picker — mixing file and folder selection in
    /// one dialog isn't reliably supported, hence the separate toolbar
    /// button/menu item) and uploads the whole subtree via
    /// `sftp_upload_dir`.
    fn upload_dir(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: None,
        });
        let session = self.session.clone();
        let path = self.path.clone();

        let placeholder_ix = self.transfers.len();
        self.transfers.push(Transfer {
            id: 0,
            name: "(selecting…)".into(),
            direction: TransferDirection::Upload,
            total: 0,
            transferred: 0,
            status: TransferStatus::Queued,
            started_at: Instant::now(),
            paused_duration: Duration::ZERO,
            paused_since: None,
            local_path: PathBuf::new(),
        });
        cx.notify();

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                this.update(cx, |this, cx| {
                    if placeholder_ix < this.transfers.len() {
                        this.transfers.remove(placeholder_ix);
                    }
                    cx.notify();
                })
                .ok();
                return;
            };
            let Some(local) = paths.into_iter().next() else {
                this.update(cx, |this, cx| {
                    if placeholder_ix < this.transfers.len() {
                        this.transfers.remove(placeholder_ix);
                    }
                    cx.notify();
                })
                .ok();
                return;
            };
            let name = local
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "upload".to_string());
            let local_path = local.clone();
            let remote = remote_join(&path, &name);
            let hrx = session.sftp_upload_dir(local, remote);
            let handle = match hrx.recv_async().await {
                Ok(h) => h,
                Err(_) => {
                    this.update(cx, |this, cx| {
                        if let Some(t) = this.transfers.get_mut(placeholder_ix) {
                            t.status = TransferStatus::Failed("session closed".into());
                        }
                        cx.notify();
                    })
                    .ok();
                    return;
                }
            };
            let TransferHandle { id, events } = handle;
            this.update(cx, |this, cx| {
                if let Some(t) = this.transfers.get_mut(placeholder_ix) {
                    t.id = id;
                    t.name = name.clone();
                    t.status = TransferStatus::Active;
                    t.local_path = local_path.clone();
                }
                cx.notify();
            })
            .ok();
            Self::pump_events(this, id, events, cx).await;
        })
        .detach();
    }

    fn new_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let entity = cx.new(|cx| InputState::new(window, cx).submit_on_enter(true));
        cx.subscribe_in(&entity, window, |this: &mut Self, _state, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.commit_pending_op(window, cx);
            }
        })
        .detach();
        self.pending_op = Some((PendingOpKind::NewFile, entity));
        cx.notify();
    }

    fn new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let entity = cx.new(|cx| InputState::new(window, cx).submit_on_enter(true));
        cx.subscribe_in(&entity, window, |this: &mut Self, _state, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.commit_pending_op(window, cx);
            }
        })
        .detach();
        self.pending_op = Some((PendingOpKind::NewFolder, entity));
        cx.notify();
    }

    fn rename_entry(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(old_name) = self
            .table_state
            .read(cx)
            .delegate()
            .entries
            .get(ix)
            .map(|e| e.name.clone())
        else {
            return;
        };
        let entity = cx.new(|cx| {
            InputState::new(window, cx).submit_on_enter(true).default_value(old_name)
        });
        cx.subscribe_in(&entity, window, |this: &mut Self, _state, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.commit_pending_op(window, cx);
            }
        })
        .detach();
        self.pending_op = Some((PendingOpKind::Rename(ix), entity));
        cx.notify();
    }

    fn commit_pending_op(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some((kind, input)) = self.pending_op.as_ref() else {
            return;
        };
        let name = input.read(cx).value().trim().to_string();
        let kind = *kind;
        self.pending_op = None;
        cx.notify();
        if name.is_empty() {
            return;
        }
        if let PendingOpKind::Rename(_) = kind {
            if name.contains('/') {
                self.status = rust_i18n::t!("Sftp.rename_failed_slash").to_string();
                cx.notify();
                return;
            }
        }
        let remote = remote_join(&self.path, &name);
        let session = self.session.clone();
        match kind {
            PendingOpKind::NewFile => {
                cx.spawn(async move |this, cx| {
                    let rx = session.sftp_create_file(remote);
                    let _ = rx.recv_async().await;
                    this.update(cx, |this, cx| {
                        this.refresh(cx);
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            PendingOpKind::NewFolder => {
                cx.spawn(async move |this, cx| {
                    let rx = session.sftp_mkdir(remote);
                    let _ = rx.recv_async().await;
                    this.update(cx, |this, cx| {
                        this.refresh(cx);
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            PendingOpKind::Rename(ix) => {
                let Some(old_name) = self
                    .table_state
                    .read(cx)
                    .delegate()
                    .entries
                    .get(ix)
                    .map(|e| e.name.clone())
                else {
                    return;
                };
                let old_remote = remote_join(&self.path, &old_name);
                let new_remote = remote;
                let table_state = self.table_state.clone();
                let new_name = name.clone();
                cx.spawn(async move |this, cx| {
                    let rx = session.sftp_rename(old_remote, new_remote);
                    match rx.recv_async().await {
                        Ok(Ok(())) => {
                            this.update(cx, |_this, cx| {
                                table_state.update(cx, |state, cx| {
                                    if let Some(entry) = state.delegate_mut().entries.get_mut(ix) {
                                        entry.name = new_name.clone();
                                    }
                                    state.refresh(cx);
                                });
                                cx.notify();
                            })
                            .ok();
                        }
                        Ok(Err(e)) => {
                            this.update(cx, |this, cx| {
                                this.status =
                                    rust_i18n::t!("Sftp.rename_failed_error", error = e).to_string();
                                cx.notify();
                            })
                            .ok();
                        }
                        Err(_) => {
                            this.update(cx, |this, cx| {
                                this.status = rust_i18n::t!("Sftp.rename_failed_session_closed").to_string();
                                cx.notify();
                            })
                            .ok();
                        }
                    }
                })
                .detach();
            }
        }
    }

    fn delete_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (name, is_dir) = {
            let state = self.table_state.read(cx);
            let Some(ix) = state.selected_row() else {
                window.push_notification(
                    (NotificationType::Warning, rust_i18n::t!("Sftp.select_item_to_delete")),
                    cx,
                );
                return;
            };
            let entries = &state.delegate().entries;
            let Some(entry) = entries.get(ix) else {
                return;
            };
            (entry.name.clone(), entry.is_dir)
        };

        let session = self.session.clone();
        let path = self.path.clone();
        let table_state = self.table_state.clone();
        let weak_panel = cx.entity().downgrade();
        let delete_name = name.clone();

        window.open_alert_dialog(cx, move |alert, _window, _cx| {
            // `open_alert_dialog`'s builder is an `Fn` (invoked on every render of
            // the dialog), so it must not move its captures out. Clone them into
            // locals here and let the `on_ok` closure move the locals instead.
            let weak_panel = weak_panel.clone();
            let session = session.clone();
            let table_state = table_state.clone();
            let delete_name = delete_name.clone();
            let path = path.clone();
            let folder_note = if is_dir {
                rust_i18n::t!("Sftp.confirm_delete_folder_note").to_string()
            } else {
                String::new()
            };
            alert
                .title(rust_i18n::t!("Sftp.confirm_delete_title"))
                .description(rust_i18n::t!(
                    "Sftp.confirm_delete_body",
                    name = name,
                    folder_note = folder_note
                ))
                .confirm()
                .on_ok(move |_, window, cx| {
                    window.close_dialog(cx);
                    let weak_panel = weak_panel.clone();
                    let session = session.clone();
                    let table_state = table_state.clone();
                    let name = delete_name.clone();
                    let remote = remote_join(&path, &name);
                    cx.spawn(async move |cx| {
                        weak_panel.update(cx, |this, cx| {
                            this.status = rust_i18n::t!("Sftp.deleting").to_string();
                            cx.notify();
                        }).ok();
                        let rx = session.sftp_remove(remote, is_dir);
                        match rx.recv_async().await {
                            Ok(Ok(())) => {
                                weak_panel.update(cx, |_this, cx| {
                                    table_state.update(cx, |state, cx| {
                                        state.delegate_mut().entries.retain(|e| e.name != name);
                                        state.refresh(cx);
                                    });
                                    cx.notify();
                                }).ok();
                            }
                            Ok(Err(e)) => {
                                weak_panel.update(cx, |this, cx| {
                                    this.status =
                                        rust_i18n::t!("Sftp.delete_failed_error", error = e).to_string();
                                    cx.notify();
                                }).ok();
                            }
                            Err(_) => {
                                weak_panel.update(cx, |this, cx| {
                                    this.status = rust_i18n::t!("Sftp.delete_failed_session_closed").to_string();
                                    cx.notify();
                                }).ok();
                            }
                        }
                    })
                    .detach();
                    true
                })
        });
    }

    fn cancel_transfer(&self, id: u64) {
        self.session.sftp_cancel(id);
    }

    /// Pauses an Active transfer: flips its status locally and tells the
    /// backend to stop doing I/O on that transfer id (see
    /// `SshSession::sftp_pause`). No-op if the transfer isn't currently
    /// Active (e.g. already Paused, or already finished).
    fn pause_transfer(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
            if matches!(t.status, TransferStatus::Active) {
                t.status = TransferStatus::Paused;
                t.paused_since = Some(Instant::now());
                self.session.sftp_pause(id);
                cx.notify();
            }
        }
    }

    /// Resumes a Paused transfer: folds the just-ended pause into
    /// `paused_duration`, flips status back to Active, and tells the
    /// backend to resume I/O on that transfer id.
    fn resume_transfer(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
            if matches!(t.status, TransferStatus::Paused) {
                if let Some(since) = t.paused_since.take() {
                    t.paused_duration += since.elapsed();
                }
                t.status = TransferStatus::Active;
                self.session.sftp_resume(id);
                cx.notify();
            }
        }
    }

    /// Removes a transfer row from the list without touching any local
    /// file — pure list bookkeeping, no confirmation (matches
    /// `clear_completed_transfers`'s existing no-confirm convention).
    fn remove_transfer(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(ix) = self.transfers.iter().position(|t| t.id == id) {
            self.transfers.remove(ix);
            cx.notify();
        }
    }

    /// Drops every transfer whose status is terminal (`Done`,
    /// `DoneWithFailures`, `Failed`, or `Cancelled`) — success, partial
    /// failure, hard failure, and user-cancelled all count as "completed"
    /// for clearing purposes. In-flight transfers (`Queued`/`Active`/
    /// `Paused`) are untouched — a paused transfer is still in flight, not
    /// completed.
    fn clear_completed_transfers(&mut self, cx: &mut Context<Self>) {
        self.transfers.retain(|t| {
            matches!(
                t.status,
                TransferStatus::Queued | TransferStatus::Active | TransferStatus::Paused
            )
        });
        cx.notify();
    }

    /// Opens a completed transfer's local file with the OS default handler.
    fn open_transfer_file(&self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(t) = self.transfers.iter().find(|t| t.id == id) else {
            return;
        };
        if let Err(e) = open::that(&t.local_path) {
            window.push_notification(
                (NotificationType::Error, rust_i18n::t!("Sftp.open_local_failed", error = e.to_string())),
                cx,
            );
        }
    }

    /// Opens the folder containing a completed transfer's local file.
    fn open_transfer_folder(&self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(t) = self.transfers.iter().find(|t| t.id == id) else {
            return;
        };
        let target = t.local_path.parent().unwrap_or(&t.local_path);
        if let Err(e) = open::that(target) {
            window.push_notification(
                (NotificationType::Error, rust_i18n::t!("Sftp.open_local_failed", error = e.to_string())),
                cx,
            );
        }
    }

    /// Deletes a completed transfer's local file (after confirmation) and
    /// drops its row from the transfer list.
    fn delete_transfer_file(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(t) = self.transfers.iter().find(|t| t.id == id) else {
            return;
        };
        let local_path = t.local_path.clone();
        let name = t.name.clone();
        let is_dir = local_path.is_dir();
        let weak_panel = cx.entity().downgrade();

        window.open_alert_dialog(cx, move |alert, _window, _cx| {
            let weak_panel = weak_panel.clone();
            let local_path = local_path.clone();
            alert
                .title(rust_i18n::t!("Sftp.confirm_delete_title"))
                .description(rust_i18n::t!(
                    "Sftp.confirm_delete_body",
                    name = name.clone(),
                    folder_note = if is_dir {
                        rust_i18n::t!("Sftp.confirm_delete_folder_note").to_string()
                    } else {
                        String::new()
                    }
                ))
                .confirm()
                .on_ok(move |_, window, cx| {
                    window.close_dialog(cx);
                    if is_dir {
                        let _ = std::fs::remove_dir_all(&local_path);
                    } else {
                        let _ = std::fs::remove_file(&local_path);
                    }
                    let _ = weak_panel.update(cx, |this, cx| {
                        if let Some(ix) = this.transfers.iter().position(|t| t.id == id) {
                            this.transfers.remove(ix);
                        }
                        cx.notify();
                    });
                    true
                })
        });
    }

    /// Shows a properties dialog for a completed transfer's local file.
    fn show_transfer_properties(&self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(t) = self.transfers.iter().find(|t| t.id == id) else {
            return;
        };
        let local_path = t.local_path.clone();
        let name = t.name.clone();
        let path_str = local_path.to_string_lossy().to_string();
        let meta = std::fs::metadata(&local_path).ok();
        let size = meta.as_ref().map(|m| human_size(m.len())).unwrap_or_else(|| "—".to_string());
        let mtime = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| human_mtime(d.as_secs() as u32))
            .unwrap_or_else(|| "—".to_string());

        window.open_alert_dialog(cx, move |alert, _window, cx| {
            let grid = div()
                .flex()
                .flex_col()
                .gap_1()
                .child(properties_row(rust_i18n::t!("Sftp.col_name"), &name, cx))
                .child(properties_row(rust_i18n::t!("Sftp.path_label"), &path_str, cx))
                .child(properties_row(rust_i18n::t!("Sftp.col_size"), &size, cx))
                .child(properties_row(rust_i18n::t!("Sftp.col_mtime"), &mtime, cx));
            alert.title(rust_i18n::t!("Sftp.properties")).description(grid)
        });
    }

    async fn pump_events(
        this: gpui_kit::WeakEntity<Self>,
        id: u64,
        events: flume::Receiver<TransferEvent>,
        cx: &mut AsyncApp,
    ) {
        while let Ok(event) = events.recv_async().await {
            let done = matches!(
                event,
                TransferEvent::Done { .. }
                    | TransferEvent::Failed { .. }
                    | TransferEvent::Cancelled { .. }
                    | TransferEvent::DoneWithFailures { .. }
            );
            let updated = this
                .update(cx, |this, cx| {
                    let Some(t) = this.transfers.iter_mut().find(|t| t.id == id) else {
                        return false;
                    };
                    match event {
                        TransferEvent::Started { total } => {
                            t.total = total;
                            t.status = TransferStatus::Active;
                        }
                        TransferEvent::Progress { transferred } => {
                            t.transferred = transferred;
                        }
                        TransferEvent::Done { transferred } => {
                            t.transferred = transferred;
                            t.status = TransferStatus::Done;
                        }
                        TransferEvent::DoneWithFailures { transferred, failed_paths } => {
                            t.transferred = transferred;
                            t.status = TransferStatus::DoneWithFailures(failed_paths);
                        }
                        TransferEvent::Failed { error } => {
                            t.status = TransferStatus::Failed(error);
                        }
                        TransferEvent::Cancelled { transferred } => {
                            t.transferred = transferred;
                            t.status = TransferStatus::Cancelled;
                        }
                    }
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !updated || done {
                break;
            }
        }
    }

    fn copy_path(&mut self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(self.path.clone()));
    }

    fn send_path_to_terminal(&self, cx: &mut Context<Self>) {
        let cmd = format!("cd '{}'", self.path.replace('\'', "'\\''"));
        // `update`, not `read_with`: sending text now mutates the terminal
        // entity (it invalidates that terminal's input tracking).
        let _ = self.workspace.update(cx, |ws, cx| {
            ws.send_to_focused_terminal(&cmd, true, cx);
        });
    }

    fn sync_cwd_from_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            let Ok(task) = workspace.update(cx, |ws, cx| ws.guess_focused_terminal_cwd(cx))
            else {
                return;
            };
            let guess = task.await;
            let _ = cx.update(|window, cx| {
                let _ = this.update(cx, |this, cx| match guess {
                    Some(path) => this.navigate_to(path, window, cx),
                    None => {
                        this.status = rust_i18n::t!("Sftp.cwd_sync_failed").to_string();
                        cx.notify();
                    }
                });
            });
        })
        .detach();
    }

    fn copy_entry_path(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(name) = self.table_state.read(cx).delegate().entries.get(ix).map(|e| e.name.clone())
        else {
            return;
        };
        let remote = remote_join(&self.path, &name);
        cx.write_to_clipboard(ClipboardItem::new_string(remote));
    }

    fn show_properties(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.table_state.read(cx).delegate().entries.get(ix).cloned() else {
            return;
        };
        let path = remote_join(&self.path, &entry.name);
        let kind = if entry.is_dir {
            rust_i18n::t!("Sftp.kind_folder").to_string()
        } else {
            rust_i18n::t!("Sftp.kind_file").to_string()
        };
        let size = if entry.is_dir { "—".to_string() } else { human_size(entry.size) };
        let mtime = human_mtime(entry.mtime);
        let perms = human_perms(entry.perms);
        let name = entry.name;

        window.open_alert_dialog(cx, move |alert, _window, cx| {
            let grid = div()
                .flex()
                .flex_col()
                .gap_1()
                .child(properties_row(rust_i18n::t!("Sftp.col_name"), &name, cx))
                .child(properties_row(rust_i18n::t!("Sftp.path_label"), &path, cx))
                .child(properties_row(rust_i18n::t!("Sftp.type_label"), &kind, cx))
                .child(properties_row(rust_i18n::t!("Sftp.col_size"), &size, cx))
                .child(properties_row(rust_i18n::t!("Sftp.col_mtime"), &mtime, cx))
                .child(properties_row(rust_i18n::t!("Sftp.col_perms"), &perms, cx));
            alert.title(rust_i18n::t!("Sftp.properties")).description(grid)
        });
    }
}

impl Focusable for SftpPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl gpui_kit::EventEmitter<PanelEvent> for SftpPanel {}

impl BasePanel for SftpPanel {
    fn panel_name(&self) -> &'static str {
        "SftpPanel"
    }
}

impl Panel for SftpPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        rust_i18n::t!("Sftp.panel_title", label = self.label.clone())
    }
}

// --- placeholder for non-SSH focused terminals -----------------------------

pub struct SftpPlaceholder {
    focus_handle: FocusHandle,
}

impl SftpPlaceholder {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
        }
    }
}

impl Focusable for SftpPlaceholder {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl gpui_kit::EventEmitter<PanelEvent> for SftpPlaceholder {}

impl BasePanel for SftpPlaceholder {
    fn panel_name(&self) -> &'static str {
        "SftpPlaceholder"
    }
}

impl Panel for SftpPlaceholder {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        SharedString::from("SFTP")
    }
}

impl Render for SftpPlaceholder {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .track_focus(&self.focus_handle)
            .size_full()
            .child(empty_state(
                icon(AppIcon::Terminal).size(px(18.0)),
                rust_i18n::t!("Sftp.connect_session_to_browse").to_string(),
                Some(rust_i18n::t!("Sftp.connect_session_hint").to_string().into()),
                cx,
            ))
    }
}

// --- main render ----------------------------------------------------------

impl Render for SftpPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let path_input = self.ensure_path_input(window, cx);
        self.sync_path_input(window, cx);

        let title_bar = self.render_title_bar(cx);
        let toolbar = self.render_toolbar(window, cx);
        let pending_op = self.render_pending_op_row(cx);
        let path_bar = self.render_path_bar(&path_input, cx);
        let file_list = self.render_file_list(cx);
        let blank_area = self.render_blank_area(cx);
        let status_row = self.render_status_row(cx);

        let transfer_header = self.render_transfer_header(cx);
        let transfer_body = self.render_transfer_body(cx);
        let download_dir_bar = self.render_download_dir_bar(cx);

        let top_pane = div()
            .flex()
            .flex_col()
            .size_full()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .child(title_bar)
            .child(toolbar)
            .child(pending_op)
            .child(path_bar)
            .child(file_list)
            .child(blank_area)
            .child(status_row);

        let bottom_pane = div()
            .flex()
            .flex_col()
            .size_full()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .child(transfer_header)
            .child(transfer_body)
            .child(download_dir_bar);

        div()
            .flex()
            .flex_col()
            .size_full()
            .min_w(px(0.0))
            .overflow_hidden()
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .min_h(px(0.0))
                    .child(
                        v_resizable("sftp-panes")
                            .child(
                                resizable_panel()
                                    .size_range(px(120.0)..Pixels::MAX)
                                    .child(top_pane),
                            )
                            .child(
                                resizable_panel()
                                    .size(self.transfer_pane_height)
                                    .size_range(px(80.0)..px(600.0))
                                    .fixed()
                                    .child(bottom_pane),
                            ),
                    ),
            )
    }
}

// --- render sub-sections --------------------------------------------------

impl SftpPanel {
    fn render_title_bar(&self, cx: &Context<Self>) -> impl IntoElement {
        let t = cx.ui();
        div()
            .flex()
            .flex_row()
            .items_center()
            .px(t.space.md)
            .py(t.space.sm)
            .border_b_1()
            .border_color(t.colors.hairline)
            .bg(t.colors.surface_2)
            .text_size(t.text.xs)
            .font_medium()
            .text_color(t.colors.text_secondary)
            .child(rust_i18n::t!("Sftp.file_browser_title"))
    }

    fn render_pending_op_row(&self, cx: &Context<Self>) -> impl IntoElement {
        let t = cx.ui();
        let Some((kind, input)) = self.pending_op.as_ref() else {
            return div().into_any_element();
        };
        let label = match kind {
            PendingOpKind::NewFile => rust_i18n::t!("Sftp.new_file_prefix").to_string(),
            PendingOpKind::NewFolder => rust_i18n::t!("Sftp.new_folder_prefix").to_string(),
            PendingOpKind::Rename(ix) => {
                let old_name = self
                    .table_state
                    .read(cx)
                    .delegate()
                    .entries
                    .get(*ix)
                    .map(|e| e.name.clone())
                    .unwrap_or_default();
                rust_i18n::t!("Sftp.rename_prefix", old_name = old_name).to_string()
            }
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(t.space.sm)
            .px(t.space.md)
            .py(t.space.sm)
            .border_b_1()
            .border_color(t.colors.hairline)
            .bg(t.colors.surface_1)
            .child(
                div()
                    .text_size(t.text.xs)
                    .text_color(t.colors.text_tertiary)
                    .child(label),
            )
            .child(div().flex_1().child(Input::new(input).xsmall()))
            .into_any_element()
    }

    fn render_toolbar(&self, _window: &mut Window, cx: &Context<Self>) -> impl IntoElement {
        let t = cx.ui();
        let has_selection = self.table_state.read(cx).selected_row().is_some();

        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(t.space.xs)
            .px(t.space.sm)
            .py(t.space.xs)
            .w_full()
            .min_w(px(0.0))
            .overflow_hidden()
            .border_b_1()
            .border_color(t.colors.hairline)
            .bg(t.colors.surface_1)
            .child(
                // Leading actions live in a clipping cluster. The old
                // `.flex_1()` spacer collapsed to zero when the sidebar
                // was narrower than the icon row; the buttons themselves
                // do not shrink, so the trailing eye painted past the
                // resize handle into the terminal.
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .child(
                        Button::new("sftp-new-file")
                            .xsmall()
                            .ghost()
                            .icon(icon(AppIcon::NewFile))
                            .tooltip(rust_i18n::t!("Sftp.new_file_tooltip"))
                            .on_click(cx.listener(|this, _, window, cx| this.new_file(window, cx))),
                    )
                    .child(
                        Button::new("sftp-new-folder")
                            .xsmall()
                            .ghost()
                            .icon(icon(AppIcon::NewFolder))
                            .tooltip(rust_i18n::t!("Sftp.new_folder_tooltip"))
                            .on_click(cx.listener(|this, _, window, cx| this.new_folder(window, cx))),
                    )
                    .child(
                        Button::new("sftp-upload")
                            .xsmall()
                            .ghost()
                            .icon(icon(AppIcon::Upload))
                            .tooltip(rust_i18n::t!("Sftp.upload_tooltip"))
                            .on_click(cx.listener(|this, _, _w, cx| this.upload(cx))),
                    )
                    .child(
                        Button::new("sftp-upload-dir")
                            .xsmall()
                            .ghost()
                            .icon(icon(AppIcon::UploadFolder))
                            .tooltip(rust_i18n::t!("Sftp.upload_folder_tooltip"))
                            .on_click(cx.listener(|this, _, _w, cx| this.upload_dir(cx))),
                    )
                    .child(
                        Button::new("sftp-download")
                            .xsmall()
                            .ghost()
                            .icon(icon(AppIcon::Download))
                            .tooltip(rust_i18n::t!("Sftp.download"))
                            .disabled(!has_selection)
                            .on_click(cx.listener(|this, _, window, cx| this.download_selected(window, cx))),
                    )
                    .child(
                        div().w(px(1.)).h(px(20.)).bg(cx.theme().border),
                    )
                    .child(
                        Button::new("sftp-delete")
                            .xsmall()
                            .ghost()
                            .icon(icon(AppIcon::Delete))
                            .tooltip(rust_i18n::t!("Sftp.delete"))
                            .disabled(!has_selection)
                            .on_click(cx.listener(|this, _, window, cx| this.delete_selected(window, cx))),
                    )
                    .child(
                        Button::new("sftp-up")
                            .xsmall()
                            .ghost()
                            .icon(icon(AppIcon::Up))
                            .tooltip(rust_i18n::t!("Sftp.go_up_tooltip"))
                            .on_click(cx.listener(|this, _, window, cx| this.go_up(window, cx))),
                    )
                    .child(
                        Button::new("sftp-refresh")
                            .xsmall()
                            .ghost()
                            .icon(icon(AppIcon::Refresh))
                            .tooltip(rust_i18n::t!("Sftp.refresh_tooltip"))
                            .on_click(cx.listener(|this, _, _w, cx| this.refresh(cx))),
                    ),
            )
            .child(
                Button::new("sftp-toggle-hidden")
                    .xsmall()
                    .ghost()
                    .flex_shrink_0()
                    .icon(if self.show_hidden { IconName::EyeOff } else { IconName::Eye })
                    .tooltip(if self.show_hidden {
                        rust_i18n::t!("Sftp.hide_dotfiles_tooltip")
                    } else {
                        rust_i18n::t!("Sftp.show_hidden_files_tooltip")
                    })
                    .on_click(cx.listener(|this, _, _w, cx| this.toggle_hidden_files(cx))),
            )
    }

    fn render_path_bar(
        &self,
        path_input: &Entity<InputState>,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let t = cx.ui();
        let path_widget: gpui_kit::AnyElement = if self.path_editing {
            div()
                .flex_1()
                .min_w(px(0.0))
                .child(Input::new(path_input).xsmall())
                .into_any_element()
        } else {
            let weak = cx.entity().downgrade();
            let crumbs = remote_crumbs(&self.path);
            let total = crumbs.len();
            let mut row = div()
                .id("sftp-breadcrumbs")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(2.0))
                .flex_1()
                .min_w(px(0.0))
                .overflow_hidden();
            for (ix, (label, target)) in crumbs.into_iter().enumerate() {
                let is_last = ix + 1 == total;
                if ix > 0 {
                    row = row.child(
                        icon(AppIcon::ChevronRight)
                            .size(px(10.0))
                            .text_color(t.colors.text_tertiary),
                    );
                }
                if target.is_empty() {
                    row = row.child(
                        div()
                            .px(t.space.xs)
                            .text_size(t.text.xs)
                            .text_color(t.colors.text_tertiary)
                            .child(label),
                    );
                } else {
                    let weak = weak.clone();
                    row = row.child(
                        div()
                            .id(SharedString::from(format!("sftp-crumb-{ix}")))
                            .flex()
                            .items_center()
                            .min_w(px(0.0))
                            .px(px(4.0))
                            .py(px(2.0))
                            .rounded(t.radius.sm)
                            .text_size(t.text.xs)
                            .when(is_last, |d| {
                                d.font_medium().text_color(t.colors.text_primary)
                            })
                            .when(!is_last, |d| d.text_color(t.colors.text_secondary))
                            .hover(|s| {
                                s.bg(t.colors.surface_hover)
                                    .text_color(t.colors.text_primary)
                            })
                            .focusable()
                            .focus_visible(move |style| {
                                style.shadow(inset_focus_ring(t.colors.ring))
                            })
                            .child(
                                div()
                                    .min_w(px(0.0))
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(label),
                            )
                            .on_click(move |_ev, window, cx| {
                                let target = target.clone();
                                let _ = weak.update(cx, |this, cx| {
                                    this.navigate_to(target, window, cx)
                                });
                            }),
                    );
                }
            }
            row.into_any_element()
        };

        let edit_button = if self.path_editing {
            Button::new("sftp-confirm-path")
                .xsmall()
                .ghost()
                .icon(IconName::Check)
                .tooltip(rust_i18n::t!("Sftp.confirm_path_tooltip"))
                .on_click(cx.listener(|this, _, window, cx| this.commit_path(window, cx)))
        } else {
            Button::new("sftp-edit-path")
                .xsmall()
                .ghost()
                .icon(icon(AppIcon::Pencil))
                .tooltip(rust_i18n::t!("Sftp.edit_path_tooltip"))
                .on_click(cx.listener(|this, _, window, cx| this.begin_path_edit(window, cx)))
        };

        let actions = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(t.space.xs)
            .w_full()
            .min_w(px(0.0))
            .child(edit_button)
            .child(
                Button::new("sftp-copy-path")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Copy)
                    .tooltip(rust_i18n::t!("Sftp.copy_path"))
                    .on_click(cx.listener(|this, _, _w, cx| this.copy_path(cx))),
            )
            .child({
                let history = self.history.clone();
                let weak = cx.entity().downgrade();
                DropdownButton::new("sftp-history")
                    .xsmall()
                    .button(
                        Button::new("sftp-history-btn")
                            .xsmall()
                            .ghost()
                            .icon(IconName::Undo2)
                            .tooltip(rust_i18n::t!("Sftp.recent_paths_tooltip")),
                    )
                    .dropdown_menu(move |menu, _window, _cx| {
                        if history.is_empty() {
                            return menu.label(rust_i18n::t!("Sftp.no_history"));
                        }
                        let mut menu = menu;
                        for path in history.iter().rev().take(5) {
                            let path = path.clone();
                            let weak = weak.clone();
                            menu = menu.item(PopupMenuItem::new(path.clone()).on_click(
                                move |_ev, window, cx| {
                                    let path = path.clone();
                                    let _ = weak.update(cx, |this, cx| {
                                        this.navigate_to(path, window, cx);
                                    });
                                },
                            ));
                        }
                        menu
                    })
            })
            .child(
                Button::new("sftp-send-to-terminal")
                    .xsmall()
                    .ghost()
                    .icon(IconName::ArrowRight)
                    .tooltip(rust_i18n::t!("Sftp.send_path_to_terminal_tooltip"))
                    .on_click(cx.listener(|this, _, _w, cx| this.send_path_to_terminal(cx))),
            )
            .child(
                Button::new("sftp-sync-from-terminal")
                    .xsmall()
                    .ghost()
                    .icon(IconName::ArrowLeft)
                    .tooltip(rust_i18n::t!("Sftp.sync_cwd_from_terminal_tooltip"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.sync_cwd_from_terminal(window, cx)
                    })),
            );

        div()
            .flex()
            .flex_col()
            .gap(t.space.xs)
            .px(t.space.sm)
            .py(t.space.xs)
            .border_b_1()
            .border_color(t.colors.hairline)
            .bg(t.colors.surface_1)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(t.space.xs)
                    .w_full()
                    .min_w(px(0.0))
                    .child(path_widget),
            )
            .child(actions)
    }

    fn render_file_list(&self, cx: &Context<Self>) -> impl IntoElement {
        let t = cx.ui();
        let count = self.table_state.read(cx).delegate().entries.len();

        let content = if self.loading && count == 0 {
            div()
                .size_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(t.space.sm)
                .child(Spinner::new().small().color(t.colors.primary))
                .child(
                    div()
                        .text_size(t.text.xs)
                        .text_color(t.colors.text_tertiary)
                        .child(rust_i18n::t!("Sftp.loading").to_string()),
                )
                .into_any_element()
        } else if count == 0 && !self.status.is_empty() {
            empty_state(
                icon(AppIcon::Folder).size(px(18.0)),
                rust_i18n::t!("Sftp.load_failed").to_string(),
                Some(self.status.clone().into()),
                cx,
            )
            .into_any_element()
        } else if count == 0 {
            empty_state(
                icon(AppIcon::Folder).size(px(18.0)),
                rust_i18n::t!("Sftp.empty_dir").to_string(),
                Some(rust_i18n::t!("Sftp.empty_dir_hint").to_string().into()),
                cx,
            )
            .into_any_element()
        } else {
            div()
                .size_full()
                // Horizontal scrollbar disabled: gpui-component's DataTable
                // draws it as an absolute overlay pinned to the table's bottom
                // edge (not a layout participant), so in a narrow sidebar it
                // paints on top of the last visible row. The Name column
                // ellipsis-truncates instead.
                .child(
                    DataTable::new(&self.table_state)
                        .small()
                        .bordered(false)
                        .stripe(false)
                        .scrollbar_visible(true, false),
                )
                .into_any_element()
        };

        div()
            .flex_1()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .child(content)
    }

    /// Wire up table event handlers (double-click to enter/download). Called
    /// once from `new()` where `window` is available for `subscribe_in`.
    fn wire_table_events(&self, window: &mut Window, cx: &mut Context<Self>) {
        let table_state = self.table_state.clone();
        cx.subscribe_in(&self.table_state, window, move |this, _, event, window, cx| {
            match event {
                TableEvent::DoubleClickedRow(ix) => {
                    let name = {
                        let state = table_state.read(cx);
                        state.delegate().entries.get(*ix).map(|e| e.name.clone())
                    };
                    if let Some(name) = name {
                        let is_dir = {
                            let state = table_state.read(cx);
                            state.delegate().entries.get(*ix).map(|e| e.is_dir).unwrap_or(false)
                        };
                        if is_dir {
                            this.enter_dir(&name, window, cx);
                        } else {
                            this.download(&name, cx);
                        }
                    }
                }
                TableEvent::RightClickedRow(Some(ix)) => {
                    select_row_for_context_menu(&table_state, *ix, cx);
                }
                TableEvent::SelectRow(ix) => {
                    table_state.update(cx, |state, _cx| {
                        state.delegate_mut().selected_row = Some(*ix);
                    });
                }
                // `TableState::refresh` (called on every directory load —
                // `SftpPanel::refresh`/`toggle_hidden_files`) rebuilds its
                // column layout from `FileTableDelegate::columns`, not from
                // whatever the user last dragged a column to. Without
                // writing resized widths back here, every directory
                // navigation silently reverted them to the hardcoded
                // defaults from `FileTableDelegate::new`.
                TableEvent::ColumnWidthsChanged(widths) => {
                    table_state.update(cx, |state, _cx| {
                        let delegate = state.delegate_mut();
                        for (col, width) in delegate.columns.iter_mut().zip(widths.iter()) {
                            col.width = *width;
                        }
                    });
                }
                _ => {}
            }
        })
        .detach();
    }

    fn render_status_row(&self, cx: &Context<Self>) -> impl IntoElement {
        let t = cx.ui();
        let (count, total_bytes) = {
            let state = self.table_state.read(cx);
            let entries = &state.delegate().entries;
            let count = entries.len();
            let total_bytes: u64 = entries.iter().filter(|e| !e.is_dir).map(|e| e.size).sum();
            (count, total_bytes)
        };
        let summary = rust_i18n::t!("Sftp.status_row", count = count, size = human_size(total_bytes));
        let content: gpui_kit::AnyElement = if self.loading {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(t.space.xs)
                .child(Spinner::new().xsmall().color(t.colors.text_tertiary))
                .child(
                    div()
                        .text_size(t.text.xs)
                        .text_color(t.colors.text_tertiary)
                        .child(rust_i18n::t!("Sftp.loading").to_string()),
                )
                .into_any_element()
        } else if !self.status.is_empty() {
            div()
                .text_size(t.text.xs)
                .text_color(t.colors.danger)
                .child(SharedString::from(self.status.clone()))
                .into_any_element()
        } else {
            div()
                .text_size(t.text.xs)
                .font_features(tabular_nums())
                .text_color(t.colors.text_tertiary)
                .child(SharedString::from(summary))
                .into_any_element()
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .px(t.space.md)
            .py(t.space.xs)
            .border_t_1()
            .border_color(t.colors.hairline)
            .bg(t.colors.surface_2)
            .child(content)
    }

    /// A thin, always-present strip below the file list — right-clicking it
    /// shows root-level actions (new file/folder, refresh, upload). A
    /// separate sibling rather than a context menu on the file list itself:
    /// `gpui_component`'s `DataTable` already wraps its entire table in one
    /// `ContextMenuExt::context_menu()` whose builder checks
    /// `right_clicked_row`, but that field goes stale for a genuine
    /// blank-space click; stacking a second `.context_menu()` on top would
    /// also risk firing simultaneously with a row's own menu, since
    /// `ContextMenuExt`'s right-click handler never calls
    /// `stop_propagation()`. `sessions.rs`'s `render_blank_area` solves the
    /// identical problem the same way, for its own (non-virtualized) list.
    fn render_blank_area(&self, cx: &Context<Self>) -> impl IntoElement {
        let t = cx.ui();
        let weak = cx.entity().downgrade();
        div()
            .id("sftp-blank-area")
            .h(px(24.0))
            .flex_shrink_0()
            .bg(t.colors.surface_1)
            .hover(|s| s.bg(t.colors.surface_hover))
            .context_menu(move |menu, _window, _cx| {
                let new_file = weak.clone();
                let new_folder = weak.clone();
                let refresh = weak.clone();
                let upload = weak.clone();
                let upload_dir = weak.clone();
                let copy_path = weak.clone();
                menu.item(
                    PopupMenuItem::new(rust_i18n::t!("Sftp.new_file_tooltip"))
                        .icon(icon(AppIcon::NewFile))
                        .on_click(move |_ev, window, cx| {
                            let _ = new_file.update(cx, |panel, cx| panel.new_file(window, cx));
                        }),
                )
                .item(
                    PopupMenuItem::new(rust_i18n::t!("Sftp.new_folder_tooltip"))
                        .icon(icon(AppIcon::NewFolder))
                        .on_click(move |_ev, window, cx| {
                            let _ = new_folder.update(cx, |panel, cx| panel.new_folder(window, cx));
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new(rust_i18n::t!("Sftp.refresh_tooltip"))
                        .icon(icon(AppIcon::Refresh))
                        .on_click(move |_ev, _window, cx| {
                            let _ = refresh.update(cx, |panel, cx| panel.refresh(cx));
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new(rust_i18n::t!("Sftp.upload_tooltip"))
                        .icon(icon(AppIcon::Upload))
                        .on_click(move |_ev, _window, cx| {
                            let _ = upload.update(cx, |panel, cx| panel.upload(cx));
                        }),
                )
                .item(
                    PopupMenuItem::new(rust_i18n::t!("Sftp.upload_folder_tooltip"))
                        .icon(icon(AppIcon::UploadFolder))
                        .on_click(move |_ev, _window, cx| {
                            let _ = upload_dir.update(cx, |panel, cx| panel.upload_dir(cx));
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new(rust_i18n::t!("Sftp.copy_path"))
                        .icon(Icon::new(IconName::Copy))
                        .on_click(move |_ev, _window, cx| {
                            let _ = copy_path.update(cx, |panel, cx| panel.copy_path(cx));
                        }),
                )
            })
    }

    fn render_transfer_header(&self, cx: &Context<Self>) -> impl IntoElement {
        let t = cx.ui();
        let has_completed = self.transfers.iter().any(|t| {
            matches!(
                t.status,
                TransferStatus::Done
                    | TransferStatus::DoneWithFailures(_)
                    | TransferStatus::Failed(_)
                    | TransferStatus::Cancelled
            )
        });
        div()
            .flex()
            .flex_row()
            .items_center()
            .px(t.space.md)
            .py(t.space.xs)
            .border_t_1()
            .border_color(t.colors.hairline)
            .bg(t.colors.surface_2)
            .text_size(t.text.xs)
            .font_medium()
            .text_color(t.colors.text_secondary)
            .child(div().flex_1().child(rust_i18n::t!("Sftp.file_transfers_header")))
            .child(
                Button::new("sftp-clear-completed-transfers")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Delete)
                    .tooltip(rust_i18n::t!("Sftp.clear_completed_transfers_tooltip"))
                    .disabled(!has_completed)
                    .on_click(cx.listener(|this, _, _w, cx| this.clear_completed_transfers(cx))),
            )
    }

    fn render_transfer_body(&self, cx: &Context<Self>) -> impl IntoElement {
        let tokens = cx.ui();
        if self.transfers.is_empty() {
            div()
                .flex_1()
                .min_h(px(0.0))
                .child(empty_state(
                    icon(AppIcon::Download).size(px(16.0)),
                    rust_i18n::t!("Sftp.no_transfers").to_string(),
                    None,
                    cx,
                ))
                .into_any_element()
        } else {
            let weak_panel = cx.entity().downgrade();
            let rows = self.transfers.iter().map(|t| {
                let label = match t.direction {
                    TransferDirection::Download => "↓",
                    TransferDirection::Upload => "↑",
                };
                let status_text = match &t.status {
                    TransferStatus::Queued => rust_i18n::t!("Sftp.transfer_queued").to_string(),
                    TransferStatus::Active => format!(
                        "{} / {} · {}",
                        human_size(t.transferred),
                        human_size(t.total),
                        human_speed(t.speed_bytes_per_sec())
                    ),
                    TransferStatus::Paused => format!(
                        "{} / {} · {}",
                        human_size(t.transferred),
                        human_size(t.total),
                        rust_i18n::t!("Sftp.transfer_paused")
                    ),
                    TransferStatus::Done => {
                        rust_i18n::t!("Sftp.transfer_done", size = human_size(t.transferred)).to_string()
                    }
                    TransferStatus::DoneWithFailures(failed) => rust_i18n::t!(
                        "Sftp.transfer_done_with_failures",
                        size = human_size(t.transferred),
                        count = failed.len()
                    )
                    .to_string(),
                    TransferStatus::Failed(e) => rust_i18n::t!("Sftp.transfer_failed", error = e).to_string(),
                    TransferStatus::Cancelled => rust_i18n::t!("Sftp.transfer_cancelled").to_string(),
                };
                let progress = t.progress();
                let bar_color = match t.status {
                    TransferStatus::Failed(_) => cx.theme().danger,
                    TransferStatus::Done => cx.theme().success,
                    TransferStatus::DoneWithFailures(_) => cx.theme().warning,
                    TransferStatus::Cancelled => cx.theme().muted_foreground,
                    TransferStatus::Paused => cx.theme().warning,
                    _ => cx.theme().primary,
                };
                // Every `TransferStatus` variant is either still in flight
                // (`is_running`) or in a terminal state (`is_finished`) —
                // these two groupings are exhaustive and mutually exclusive.
                let is_running = matches!(
                    t.status,
                    TransferStatus::Queued | TransferStatus::Active | TransferStatus::Paused
                );
                let is_done = matches!(
                    t.status,
                    TransferStatus::Done | TransferStatus::DoneWithFailures(_)
                );
                let is_finished = matches!(
                    t.status,
                    TransferStatus::Done
                        | TransferStatus::DoneWithFailures(_)
                        | TransferStatus::Failed(_)
                        | TransferStatus::Cancelled
                );
                let transfer_id = t.id;
                let row = div()
                    .id(("transfer-row", transfer_id))
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .px(tokens.space.md)
                    .py(tokens.space.sm)
                    .border_b_1()
                    .border_color(tokens.colors.hairline)
                    .child(
                        // Name gets its own full-width row (rather than
                        // sharing one with the status text) so a long
                        // filename's `.text_ellipsis()` truncates against
                        // the row's own width instead of squeezing the
                        // status text — `min_w(px(0.0))` is required
                        // alongside `flex_1()` for that truncation to
                        // engage at all: a flex item's default min-width is
                        // its content size, which silently defeats
                        // `overflow_hidden`/`text_ellipsis` without it
                        // (same gotcha already hit and fixed for vertical
                        // scroll regions elsewhere in this codebase).
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(tokens.text.xs)
                                    .text_color(tokens.colors.text_tertiary)
                                    .child(label),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .text_size(tokens.text.xs)
                                    .text_color(tokens.colors.text_primary)
                                    .child(SharedString::from(t.name.clone())),
                            )
                            .when(is_running, |d| {
                                d.child(
                                    Button::new(format!("sftp-cancel-{transfer_id}"))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Delete)
                                        .tooltip(rust_i18n::t!("Sftp.cancel_transfer_tooltip"))
                                        .on_click(cx.listener(
                                            move |this, _, _w, _cx| {
                                                this.cancel_transfer(transfer_id);
                                            },
                                        )),
                                )
                            }),
                    )
                    .child(
                        div()
                            .min_w(px(0.0))
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_size(tokens.text.xs)
                            .font_features(tabular_nums())
                            .text_color(tokens.colors.text_tertiary)
                            .child(SharedString::from(status_text)),
                    )
                    .child(
                        div()
                            .h(px(3.0))
                            .w_full()
                            .rounded_sm()
                            .bg(tokens.colors.border)
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui_kit::DefiniteLength::Fraction(progress))
                                    .rounded_sm()
                                    .bg(bar_color),
                            ),
                    );

                if is_finished {
                    // Every finished row (Done/DoneWithFailures/Failed/
                    // Cancelled) gets a menu; only Done/DoneWithFailures
                    // (`is_done`) additionally gets open-file/open-folder/
                    // properties — a Failed/Cancelled transfer's local file
                    // is likely partial or was never created.
                    let panel_open = weak_panel.clone();
                    let panel_open_folder = weak_panel.clone();
                    let panel_properties = weak_panel.clone();
                    let panel_remove = weak_panel.clone();
                    let panel_delete_file = weak_panel.clone();
                    row.context_menu(move |menu, _window, _cx| {
                        // `context_menu`'s builder is an `Fn` (invoked on every render of
                        // the menu), so it must not move its captures — clone into locals
                        // per invocation and let the `on_click` closures move those instead
                        // (same reasoning as `delete_selected`'s `open_alert_dialog` builder).
                        let panel_open = panel_open.clone();
                        let panel_open_folder = panel_open_folder.clone();
                        let panel_properties = panel_properties.clone();
                        let panel_remove = panel_remove.clone();
                        let panel_delete_file = panel_delete_file.clone();
                        let mut menu = menu;
                        if is_done {
                            menu = menu
                                .item(PopupMenuItem::new(rust_i18n::t!("Sftp.open_file")).on_click(
                                    move |_ev, window, cx| {
                                        let _ = panel_open.update(cx, |panel, cx| {
                                            panel.open_transfer_file(transfer_id, window, cx)
                                        });
                                    },
                                ))
                                .item(PopupMenuItem::new(rust_i18n::t!("Sftp.open_folder")).on_click(
                                    move |_ev, window, cx| {
                                        let _ = panel_open_folder.update(cx, |panel, cx| {
                                            panel.open_transfer_folder(transfer_id, window, cx)
                                        });
                                    },
                                ))
                                .item(PopupMenuItem::new(rust_i18n::t!("Sftp.properties")).on_click(
                                    move |_ev, window, cx| {
                                        let _ = panel_properties.update(cx, |panel, cx| {
                                            panel.show_transfer_properties(transfer_id, window, cx)
                                        });
                                    },
                                ));
                        }
                        menu.item(PopupMenuItem::new(rust_i18n::t!("Sftp.remove_transfer")).on_click(
                            move |_ev, _window, cx| {
                                let _ = panel_remove.update(cx, |panel, cx| {
                                    panel.remove_transfer(transfer_id, cx)
                                });
                            },
                        ))
                        .item(PopupMenuItem::new(rust_i18n::t!("Sftp.delete_local_file")).on_click(
                            move |_ev, window, cx| {
                                let _ = panel_delete_file.update(cx, |panel, cx| {
                                    panel.delete_transfer_file(transfer_id, window, cx)
                                });
                            },
                        ))
                    })
                    .into_any_element()
                } else if is_running {
                    // Queued/Active/Paused. Pause only shown while Active;
                    // Resume only shown while Paused; Cancel always shown
                    // (matches the inline "✕" button's own `is_running`
                    // condition — this menu is additive to it, not a
                    // replacement).
                    let status_for_menu = t.status.clone();
                    let panel_pause = weak_panel.clone();
                    let panel_resume = weak_panel.clone();
                    let panel_cancel = weak_panel.clone();
                    row.context_menu(move |menu, _window, _cx| {
                        let panel_pause = panel_pause.clone();
                        let panel_resume = panel_resume.clone();
                        let panel_cancel = panel_cancel.clone();
                        let mut menu = menu;
                        if matches!(status_for_menu, TransferStatus::Active) {
                            menu = menu.item(PopupMenuItem::new(rust_i18n::t!("Sftp.pause")).on_click(
                                move |_ev, _window, cx| {
                                    let _ = panel_pause.update(cx, |panel, cx| {
                                        panel.pause_transfer(transfer_id, cx)
                                    });
                                },
                            ));
                        }
                        if matches!(status_for_menu, TransferStatus::Paused) {
                            menu = menu.item(PopupMenuItem::new(rust_i18n::t!("Sftp.resume")).on_click(
                                move |_ev, _window, cx| {
                                    let _ = panel_resume.update(cx, |panel, cx| {
                                        panel.resume_transfer(transfer_id, cx)
                                    });
                                },
                            ));
                        }
                        menu.item(
                            PopupMenuItem::new(rust_i18n::t!("Sftp.cancel_transfer_tooltip")).on_click(
                                move |_ev, _window, cx| {
                                    let _ = panel_cancel.update(cx, |panel, _cx| {
                                        panel.cancel_transfer(transfer_id)
                                    });
                                },
                            ),
                        )
                    })
                    .into_any_element()
                } else {
                    // Unreachable today (is_finished/is_running are
                    // exhaustive over every TransferStatus variant) — kept
                    // as a defensive fallback rather than a `match` that
                    // would panic if a future variant is added and this
                    // grouping isn't updated to match.
                    row.into_any_element()
                }
            });
            let list: gpui_kit::Stateful<gpui_kit::Div> = div()
                .id("sftp-transfer-list")
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll();
            list.children(rows).into_any_element()
        }
    }

    fn render_download_dir_bar(
        &self,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let t = cx.ui();
        let path_str = self.download_dir.to_string_lossy().to_string();
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(t.space.xs)
            .px(t.space.md)
            .py(t.space.xs)
            .border_t_1()
            .border_color(t.colors.hairline)
            .bg(t.colors.surface_2)
            .child(
                div()
                    .text_size(t.text.xs)
                    .text_color(t.colors.text_tertiary)
                    .child(rust_i18n::t!("Sftp.download_to_prefix")),
            )
            .child(
                div()
                    .flex_1()
                    .text_size(t.text.xs)
                    .text_color(t.colors.text_secondary)
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(SharedString::from(path_str)),
            )
    }
}

// --- helpers --------------------------------------------------------------

fn home_dir() -> PathBuf {
    std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

fn download_default_dir() -> PathBuf {
    let p = home_dir();
    let downloads = p.join("Downloads");
    if downloads.is_dir() {
        downloads
    } else {
        p
    }
}

/// Join a remote directory and a child name (POSIX paths).
fn remote_join(base: &str, name: &str) -> String {
    if base == "." || base.is_empty() {
        name.to_string()
    } else if base.ends_with('/') {
        format!("{base}{name}")
    } else {
        format!("{base}/{name}")
    }
}

/// Parent of a remote path (stays within where browsing started).
fn remote_parent(path: &str) -> String {
    match path.rfind('/') {
        Some(0) => "/".to_string(),
        Some(i) => path[..i].to_string(),
        None => ".".to_string(),
    }
}

/// Split a remote path into `(label, target)` breadcrumb segments. Relative
/// paths (`.`, `~`, `foo`) stay a single segment. Deep paths are compressed to
/// `first / … / last-two` so the bar stays readable in a narrow sidebar.
fn remote_crumbs(path: &str) -> Vec<(String, String)> {
    let path = path.trim();
    if path.is_empty() {
        return vec![(".".to_string(), ".".to_string())];
    }
    if !path.starts_with('/') {
        return vec![(path.to_string(), path.to_string())];
    }

    let mut crumbs: Vec<(String, String)> = vec![("/".to_string(), "/".to_string())];
    let mut acc = String::new();
    for part in path.split('/').filter(|p| !p.is_empty()) {
        acc.push('/');
        acc.push_str(part);
        crumbs.push((part.to_string(), acc.clone()));
    }

    if crumbs.len() > 5 {
        let tail = crumbs.split_off(crumbs.len() - 2);
        let mut compressed = Vec::with_capacity(4);
        compressed.extend(crumbs.into_iter().take(1));
        compressed.push(("…".to_string(), String::new()));
        compressed.extend(tail);
        return compressed;
    }
    crumbs
}

/// Bounds for the Name column's auto-fit width — narrower than the min
/// would clip almost every name; wider than the max would let one
/// absurdly long name dominate the whole panel (names outside this range
/// still fall back to `render_td`'s `text_ellipsis` truncation).
const NAME_COL_MIN_WIDTH: f32 = 150.0;
const NAME_COL_MAX_WIDTH: f32 = 300.0;
/// Rough allowance (px) for the row's non-text chrome at the name
/// column's text size: the folder/file icon, the gap after it, and the
/// cell's own padding.
const NAME_COL_CHROME_WIDTH: f32 = 40.0;
/// Rough average glyph width (px) for the table's default text size —
/// precise enough for a *default* width since the column stays
/// user-resizable afterward.
const NAME_COL_CHAR_WIDTH: f32 = 7.0;

/// Auto-fit width for the Name column, sized to the *longest* display
/// name among `entries` (directories counted with their rendered
/// trailing "/"), clamped to `NAME_COL_MIN_WIDTH..=NAME_COL_MAX_WIDTH`.
///
/// Anchored to the max rather than e.g. the median: a median-sized
/// column would leave roughly half of a directory's entries truncated,
/// which is worse for a file browser than letting a rare outlier hit the
/// clamp and ellipsize.
fn fit_name_column_width(entries: &[SftpEntry]) -> Pixels {
    let max_len = entries
        .iter()
        .map(|e| e.name.chars().count() + if e.is_dir { 1 } else { 0 })
        .max()
        .unwrap_or(0);
    let width = NAME_COL_CHROME_WIDTH + max_len as f32 * NAME_COL_CHAR_WIDTH;
    px(width.clamp(NAME_COL_MIN_WIDTH, NAME_COL_MAX_WIDTH))
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes}{}", UNITS[0])
    } else {
        format!("{size:.1}{}", UNITS[unit])
    }
}

/// `1258291.2` -> `"1.2M/s"` — reuses `human_size`'s unit ladder so a
/// transfer's speed reads in the same units as its size.
fn human_speed(bytes_per_sec: f64) -> String {
    format!("{}/s", human_size(bytes_per_sec.max(0.0) as u64))
}

/// Select `row_ix` after a right-click while keeping `right_clicked_row`
/// pointing at it. `set_selected_row` clears that marker, and `DataTable`
/// builds the row context menu later (deferred) from `right_clicked_row` —
/// clearing it makes the builder return an empty menu, so nothing opens.
fn select_row_for_context_menu<D: TableDelegate>(
    table_state: &Entity<TableState<D>>,
    row_ix: usize,
    cx: &mut App,
) {
    table_state.update(cx, |state, cx| {
        state.set_selected_row(row_ix, cx);
        state.set_right_clicked_row(Some(row_ix), cx);
    });
}

fn human_perms(perms: u32) -> String {
    let p = perms & 0o777;
    let rwx = |bits: u32| -> String {
        let mut s = String::with_capacity(3);
        s.push(if bits & 0o4 != 0 { 'r' } else { '-' });
        s.push(if bits & 0o2 != 0 { 'w' } else { '-' });
        s.push(if bits & 0o1 != 0 { 'x' } else { '-' });
        s
    };
    format!("{}{}{}", rwx((p >> 6) & 0o7), rwx((p >> 3) & 0o7), rwx(p & 0o7))
}

/// One label/value row in the properties dialog's key/value grid.
fn properties_row(label: impl Into<SharedString>, value: &str, cx: &App) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .gap_3()
        .child(
            div()
                .min_w(px(64.0))
                .text_color(cx.theme().muted_foreground)
                .child(label.into()),
        )
        .child(div().child(SharedString::from(value.to_string())))
}

fn human_mtime(mtime: u32) -> String {
    if mtime == 0 {
        return "—".to_string();
    }
    let secs = mtime as i64;
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let hour = (secs_of_day / 3600) as u32;
    let minute = ((secs_of_day % 3600) / 60) as u32;

    // civil_from_days: convert days-since-1970-01-01 (with +719_468 offset to
    // align the civil-day epoch) to (y, m, d). Handles leap years / month
    // lengths correctly, unlike a fixed 365/30 approximation.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

#[cfg(test)]
mod transfer_progress_tests {
    use super::*;
    use std::time::Duration;

    fn transfer_with(status: TransferStatus, total: u64, transferred: u64) -> Transfer {
        Transfer {
            id: 1,
            name: "test".to_string(),
            direction: TransferDirection::Download,
            total,
            transferred,
            status,
            started_at: Instant::now(),
            paused_duration: Duration::ZERO,
            paused_since: None,
            local_path: PathBuf::new(),
        }
    }

    #[test]
    fn speed_bytes_per_sec_computes_average_rate_since_start() {
        let mut t = transfer_with(TransferStatus::Active, 1_000_000, 500_000);
        t.started_at = Instant::now() - Duration::from_secs(2);
        let speed = t.speed_bytes_per_sec();
        // ~250,000 B/s (500,000 bytes / 2s) — a small tolerance absorbs the
        // real wall-clock time this test itself takes to run.
        assert!((speed - 250_000.0).abs() < 5_000.0, "expected ~250000 B/s, got {speed}");
    }

    #[test]
    fn speed_bytes_per_sec_floors_elapsed_to_avoid_a_spike_at_transfer_start() {
        // `started_at` defaults to "now" — elapsed is near-zero, so without
        // the 50ms floor this would report an absurd multi-GB/s rate.
        let t = transfer_with(TransferStatus::Active, 1_000_000, 100_000);
        let speed = t.speed_bytes_per_sec();
        assert!(speed <= 100_000.0 / 0.05, "expected a floored rate, got {speed}");
    }

    #[test]
    fn speed_bytes_per_sec_excludes_completed_paused_duration() {
        let mut t = transfer_with(TransferStatus::Paused, 1_000_000, 500_000);
        // Started 3s ago, but 1s of that was spent paused — only 2s should
        // count, same expected rate as the "computes_average_rate" test.
        t.started_at = Instant::now() - Duration::from_secs(3);
        t.paused_duration = Duration::from_secs(1);
        let speed = t.speed_bytes_per_sec();
        assert!((speed - 250_000.0).abs() < 5_000.0, "expected ~250000 B/s, got {speed}");
    }

    #[test]
    fn speed_bytes_per_sec_excludes_an_ongoing_pause() {
        let mut t = transfer_with(TransferStatus::Paused, 1_000_000, 500_000);
        // Started 3s ago; still paused, and became paused 1s ago — same
        // pause-adjusted 2s of real transfer time as the test above.
        t.started_at = Instant::now() - Duration::from_secs(3);
        t.paused_since = Some(Instant::now() - Duration::from_secs(1));
        let speed = t.speed_bytes_per_sec();
        assert!((speed - 250_000.0).abs() < 5_000.0, "expected ~250000 B/s, got {speed}");
    }

    #[test]
    fn human_speed_appends_per_second_suffix() {
        assert_eq!(human_speed(0.0), "0B/s");
        assert_eq!(human_speed(1_258_291.2), "1.2M/s");
    }

    #[test]
    fn done_with_failures_reports_full_progress_when_total_is_zero() {
        let t = transfer_with(TransferStatus::DoneWithFailures(vec!["a.txt".into()]), 0, 0);
        assert_eq!(t.progress(), 1.0);
    }

    #[test]
    fn done_with_failures_reports_ratio_when_total_is_known() {
        let t = transfer_with(TransferStatus::DoneWithFailures(vec!["a.txt".into()]), 100, 80);
        assert_eq!(t.progress(), 0.8);
    }

    #[test]
    fn clear_completed_transfers_keeps_only_in_flight_rows() {
        let mut transfers = vec![
            transfer_with(TransferStatus::Queued, 100, 0),
            transfer_with(TransferStatus::Active, 100, 50),
            transfer_with(TransferStatus::Paused, 100, 50),
            transfer_with(TransferStatus::Done, 100, 100),
            transfer_with(TransferStatus::DoneWithFailures(vec!["a".into()]), 100, 90),
            transfer_with(TransferStatus::Failed("boom".into()), 100, 0),
            transfer_with(TransferStatus::Cancelled, 100, 10),
        ];
        transfers.retain(|t| {
            matches!(
                t.status,
                TransferStatus::Queued | TransferStatus::Active | TransferStatus::Paused
            )
        });
        assert_eq!(transfers.len(), 3);
    }
}

#[cfg(test)]
mod name_column_width_tests {
    use super::*;

    fn entry(name: &str, is_dir: bool) -> SftpEntry {
        SftpEntry {
            name: name.to_string(),
            is_dir,
            size: 0,
            mtime: 0,
            perms: 0,
        }
    }

    #[test]
    fn empty_directory_clamps_to_min_width() {
        assert_eq!(fit_name_column_width(&[]), px(NAME_COL_MIN_WIDTH));
    }

    #[test]
    fn fits_the_longest_name_not_the_median() {
        let entries = vec![entry("a", false), entry("bb", false), entry("a_very_long_filename.txt", false)];
        let longest = "a_very_long_filename.txt".chars().count();
        let expected = (NAME_COL_CHROME_WIDTH + longest as f32 * NAME_COL_CHAR_WIDTH)
            .clamp(NAME_COL_MIN_WIDTH, NAME_COL_MAX_WIDTH);
        assert_eq!(fit_name_column_width(&entries), px(expected));
        // A median-based width (from "bb", len 2) would be far narrower —
        // this asserts we're not accidentally doing that instead.
        assert!(f32::from(fit_name_column_width(&entries)) > 100.0);
    }

    #[test]
    fn directory_entries_get_credit_for_the_rendered_trailing_slash() {
        // Long enough that the +1 char for "/" moves the (unclamped)
        // estimate, rather than both sides landing on NAME_COL_MIN_WIDTH.
        let name = "a".repeat(20);
        let with_slash = fit_name_column_width(&[entry(&name, true)]);
        let without_slash = fit_name_column_width(&[entry(&name, false)]);
        assert!(f32::from(with_slash) > f32::from(without_slash));
    }

    #[test]
    fn one_absurdly_long_name_clamps_to_max_width_instead_of_dominating() {
        let entries = vec![entry(&"x".repeat(500), false)];
        assert_eq!(fit_name_column_width(&entries), px(NAME_COL_MAX_WIDTH));
    }
}

#[cfg(test)]
mod breadcrumb_tests {
    use super::*;

    #[test]
    fn absolute_path_builds_cumulative_targets() {
        assert_eq!(
            remote_crumbs("/home/user/proj"),
            vec![
                ("/".to_string(), "/".to_string()),
                ("home".to_string(), "/home".to_string()),
                ("user".to_string(), "/home/user".to_string()),
                ("proj".to_string(), "/home/user/proj".to_string()),
            ]
        );
    }

    #[test]
    fn relative_paths_stay_a_single_segment() {
        assert_eq!(remote_crumbs("."), vec![(".".to_string(), ".".to_string())]);
        assert_eq!(remote_crumbs("~"), vec![("~".to_string(), "~".to_string())]);
    }

    #[test]
    fn deep_paths_compress_the_middle_segments() {
        let crumbs = remote_crumbs("/a/b/c/d/e/f");
        assert_eq!(crumbs.len(), 4);
        assert_eq!(crumbs[0], ("/".to_string(), "/".to_string()));
        assert_eq!(crumbs[1], ("…".to_string(), String::new()));
        assert_eq!(crumbs[2], ("e".to_string(), "/a/b/c/d/e".to_string()));
        assert_eq!(crumbs[3], ("f".to_string(), "/a/b/c/d/e/f".to_string()));
    }
}

#[cfg(test)]
mod context_menu_tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    struct OneRowDelegate;

    impl TableDelegate for OneRowDelegate {
        fn columns_count(&self, _: &App) -> usize {
            1
        }

        fn rows_count(&self, _: &App) -> usize {
            1
        }

        fn column(&self, _: usize, _: &App) -> Column {
            Column::new("name", "Name")
        }

        fn render_td(
            &mut self,
            _: usize,
            _: usize,
            _: &mut Window,
            _: &mut Context<TableState<Self>>,
        ) -> impl IntoElement {
            div()
        }
    }

    struct BlankHost;

    impl Render for BlankHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    #[test]
    fn selecting_a_right_clicked_row_keeps_right_clicked_row_set() {
        let app = gpui_kit::TestAppContext::single();
        app.update(gpui_kit::init);
        let slot: Rc<RefCell<Option<Entity<TableState<OneRowDelegate>>>>> =
            Rc::new(RefCell::new(None));
        let window = {
            let slot = slot.clone();
            app.update(|cx| {
                cx.open_window(gpui_kit::WindowOptions::default(), move |window, cx| {
                    let table = cx.new(|cx| TableState::new(OneRowDelegate, window, cx));
                    *slot.borrow_mut() = Some(table);
                    cx.new(|_| BlankHost)
                })
            })
        };
        let _window = app.foreground_executor().block_test(window).unwrap();
        let table = slot.borrow().clone().expect("table state created");

        app.update(|cx| select_row_for_context_menu(&table, 0, cx));

        app.read(|cx| {
            let state = table.read(cx);
            assert_eq!(state.selected_row(), Some(0));
            assert_eq!(
                state.right_clicked_row(),
                Some(0),
                "DataTable builds its context menu from right_clicked_row after the \
                 RightClickedRow event; clearing it opens no menu"
            );
        });
    }
}
