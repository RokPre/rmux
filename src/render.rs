use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Write};

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::queue;
use crossterm::style::{
    Attribute, Color, Print, SetAttribute, SetBackgroundColor, SetForegroundColor,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use vt100::{Cell, Color as VtColor, Parser, Screen};

use crate::input::InputContext;
use crate::layout::{Divider, LayoutGeometry, LayoutSnapshot, PaneRect};
use crate::vim::VimScreen;

pub(crate) const BUFFER_SNAPSHOT: u8 = 4;
pub(crate) const BUFFER_OUTPUT: u8 = 5;
pub(crate) const VIM_STATE: u8 = crate::server::VIM_STATE;
pub(crate) const VIM_CURSOR_STATE: u8 = crate::server::VIM_CURSOR;

struct RowFrameCursorScreen<'a> {
    frame: &'a crate::row_state::RowFrame,
    history: Option<&'a HashMap<u64, crate::row_state::RowRecord>>,
    screen_start: usize,
    first_row: usize,
    last_row: usize,
    scrollback: usize,
}

impl<'a> RowFrameCursorScreen<'a> {
    fn new(frame: &'a crate::row_state::RowFrame, screen_start: usize) -> Option<Self> {
        if frame.rows == 0 || frame.cols == 0 {
            return None;
        }
        let complete = frame.cells.len() == usize::from(frame.rows)
            && frame.cells.iter().enumerate().all(|(index, row)| {
                usize::from(row.index) == index
                    && frame.origin.checked_add(index as u64) == Some(row.id)
                    && row.start_col == 0
                    && row.cells.len() == usize::from(frame.cols)
            });
        if !complete {
            return None;
        }
        let last_row = screen_start.checked_add(usize::from(frame.rows) - 1)?;
        Some(Self {
            frame,
            history: None,
            screen_start,
            first_row: screen_start,
            last_row,
            scrollback: 0,
        })
    }

    fn with_history(
        frame: &'a crate::row_state::RowFrame,
        screen_start: usize,
        history: Option<&'a HashMap<u64, crate::row_state::RowRecord>>,
    ) -> Option<Self> {
        let mut screen = Self::new(frame, screen_start)?;
        screen.history = history;
        while screen.first_row > 0 {
            let distance = screen_start - screen.first_row + 1;
            let Ok(distance) = u64::try_from(distance) else {
                break;
            };
            if frame.origin.checked_sub(distance).is_none() {
                break;
            }
            if screen.historical_row(screen.first_row - 1).is_none() {
                break;
            }
            screen.first_row -= 1;
        }
        Some(screen)
    }

    fn historical_row(&self, row: usize) -> Option<&crate::row_state::RowRecord> {
        let distance = u64::try_from(self.screen_start.checked_sub(row)?).ok()?;
        let id = self.frame.origin.checked_sub(distance)?;
        let record = self.history?.get(&id)?;
        (record.id == id
            && record.start_col == 0
            && record.cells.len() == usize::from(self.frame.cols))
        .then_some(record)
    }
    fn row_record(&self, row: usize) -> Option<&crate::row_state::RowRecord> {
        if row < self.screen_start {
            self.historical_row(row)
        } else {
            self.frame.cells.get(row.checked_sub(self.screen_start)?)
        }
    }

    fn has_row(&self, row: usize) -> bool {
        self.row_record(row).is_some()
    }

    fn cell(&self, row: usize, col: u16) -> Option<&crate::row_state::CellRecord> {
        self.row_record(row)?.cells.get(usize::from(col))
    }
}

impl crate::vim::VimScreen for RowFrameCursorScreen<'_> {
    fn dimensions(&self) -> (u16, u16) {
        (self.frame.rows, self.frame.cols)
    }

    fn history_len(&self) -> usize {
        self.screen_start
    }

    fn scrollback(&self) -> usize {
        self.scrollback
    }

    fn set_scrollback(&mut self, offset: usize) -> Result<(), crate::vim::MissingRow> {
        let offset = offset.min(self.screen_start);
        let top = self.screen_start - offset;
        let end = top
            .checked_add(usize::from(self.frame.rows))
            .ok_or(crate::vim::MissingRow { row: usize::MAX })?;
        for row in top..end {
            if !self.has_row(row) {
                return Err(crate::vim::MissingRow { row });
            }
        }
        self.scrollback = offset;
        Ok(())
    }

    fn cursor_position(&self) -> Option<(u16, u16)> {
        let row = u16::try_from(self.scrollback)
            .ok()?
            .checked_add(self.frame.cursor_row)?;
        (row < self.frame.rows).then_some((row, self.frame.cursor_col))
    }

    fn visit_cell(
        &mut self,
        row: usize,
        col: u16,
        visitor: &mut dyn FnMut(&str, bool),
    ) -> Result<(), crate::vim::MissingRow> {
        let Some(cell) = self.cell(row, col) else {
            return Err(crate::vim::MissingRow { row });
        };
        visitor(&cell.contents, cell.continuation);
        Ok(())
    }

    fn wrapped_row(&mut self, row: usize) -> Result<bool, crate::vim::MissingRow> {
        let wrapped = if row < self.screen_start {
            self.historical_row(row).map(|record| record.wrapped)
        } else {
            self.frame
                .cells
                .get(row.checked_sub(self.screen_start).unwrap_or(usize::MAX))
                .map(|record| record.wrapped)
        };
        wrapped.ok_or(crate::vim::MissingRow { row })
    }

    fn row_range(&self) -> (usize, usize) {
        let isolated_first = self
            .history
            .into_iter()
            .flat_map(|rows| rows.values())
            .filter_map(|record| {
                if record.id >= self.frame.origin
                    || record.start_col != 0
                    || record.cells.len() != usize::from(self.frame.cols)
                {
                    return None;
                }
                let distance = usize::try_from(self.frame.origin - record.id).ok()?;
                let row = self.screen_start.checked_sub(distance)?;
                Some(row)
            })
            .min()
            .unwrap_or(self.first_row);
        (self.first_row.min(isolated_first), self.last_row)
    }
}

#[derive(Clone, Debug, serde::Deserialize)]
struct VimView {
    buffer: u64,
    mode: String,
    cursor_row: usize,
    cursor_col: u16,
    selection: Option<(usize, u16, usize, u16)>,
    #[serde(default)]
    selection_anchor: Option<(usize, u16)>,
    #[serde(default)]
    yank_selection: Option<(usize, u16, usize, u16)>,
    #[serde(default)]
    yank_mode: Option<String>,
    #[serde(default)]
    selection_mode: Option<String>,
    matches: Vec<Vec<(usize, u16)>>,
    active_match: Option<usize>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    search: String,
    #[serde(default)]
    search_origin: Option<(usize, u16)>,
    #[serde(default)]
    prompt_direction: Option<String>,
    #[serde(default)]
    search_direction: Option<String>,
    app_control: bool,
    history_len: usize,
    scrollback: usize,
    #[serde(default)]
    count: usize,
    #[serde(default)]
    operator_pending: Option<String>,
    #[serde(default)]
    operator_count_started: bool,
    #[serde(default)]
    checkpoint_version: Option<u16>,
    #[serde(default)]
    continuation_version: Option<u16>,
    #[serde(default)]
    continuation_eligible: bool,
    #[serde(default)]
    server_retained_history_start: usize,
    #[serde(default)]
    server_retained_history_end: usize,
    #[serde(default)]
    screen_start: usize,
    #[serde(default)]
    screen_end: usize,
}
fn incremental_view(view: &VimView) -> bool {
    view.mode == "insert"
        && !view.app_control
        && view.selection.is_none()
        && view.yank_selection.is_none()
        && view.matches.is_empty()
        && view.prompt.is_none()
        && view.scrollback == 0
}

fn continuation_visual_mode(mode: &str) -> Option<crate::vim::Mode> {
    match mode {
        "visual" => Some(crate::vim::Mode::Visual(crate::vim::VisualKind::Character)),
        "visual-line" => Some(crate::vim::Mode::Visual(crate::vim::VisualKind::Line)),
        "visual-block" => Some(crate::vim::Mode::Visual(crate::vim::VisualKind::Block)),
        _ => None,
    }
}

fn visual_search_selection_matches(
    view: &VimView,
    continuation: &crate::vim::VimContinuation,
) -> bool {
    let Some(selection_mode) = view.selection_mode.as_deref() else {
        return false;
    };
    let Some(expected_mode) = continuation_visual_mode(selection_mode) else {
        return false;
    };
    let anchor = view
        .selection_anchor
        .map(|(row, col)| crate::vim::Position { row, col });
    let cursor = crate::vim::Position {
        row: view.cursor_row,
        col: view.cursor_col,
    };
    let expected_selection = anchor.zip(Some(cursor)).map(|(anchor, cursor)| {
        let (start, end) = if anchor <= cursor {
            (anchor, cursor)
        } else {
            (cursor, anchor)
        };
        (start.row, start.col, end.row, end.col)
    });
    continuation.mode == crate::vim::Mode::Search
        && continuation.return_mode == expected_mode
        && continuation.anchor == anchor
        && continuation.cursor == Some(cursor)
        && view.selection == expected_selection
}

fn cursor_prediction_view_eligible(
    view: &VimView,
    checkpoint: Option<&InitialCheckpoint>,
    continuation: Option<&crate::vim::VimContinuation>,
) -> bool {
    let visual = matches!(
        view.mode.as_str(),
        "visual" | "visual-line" | "visual-block"
    );
    let search = view.mode == "search";
    let insert = view.mode == "insert";
    let insert_navigation_ready =
        continuation.is_some_and(|continuation| continuation.mode == crate::vim::Mode::Insert);
    let visual_search_selection = search
        && view.selection.is_some()
        && continuation
            .is_some_and(|continuation| visual_search_selection_matches(view, continuation));
    let search_navigation_ready = continuation.is_some_and(|continuation| {
        let top = view.history_len.saturating_sub(view.scrollback);
        let bottom = top.saturating_add(view.screen_end.saturating_sub(view.screen_start));
        let visible: Vec<_> = continuation
            .matches
            .iter()
            .filter(|positions| {
                !positions.is_empty()
                    && positions
                        .iter()
                        .all(|position| position.row >= top && position.row < bottom)
            })
            .collect();
        // The serialized active index is the last selected match, so normal
        // motions can leave it stale; only the cursor-derived index matches VimView.
        let cursor = continuation.cursor;
        let active = visible
            .iter()
            .position(|positions| positions.first() == cursor.as_ref());
        continuation.mode == crate::vim::Mode::Normal
            && visible.len() == view.matches.len()
            && visible
                .iter()
                .zip(&view.matches)
                .all(|(positions, matches)| {
                    positions.len() == matches.len()
                        && positions
                            .iter()
                            .zip(matches)
                            .all(|(position, &(row, col))| {
                                (position.row, position.col) == (row, col)
                            })
                })
            && active == view.active_match
    });
    !view.app_control
        && (view.mode == "normal"
            || search
            || (visual && matches!(view.continuation_version, Some(3 | 4)))
            || (insert && insert_navigation_ready))
        && ((!visual || view.selection.is_some() && view.selection_anchor.is_some())
            && (visual || view.selection.is_none() || visual_search_selection))
        && view.operator_pending.is_none()
        && view.yank_selection.is_none()
        && (insert || visual || search || search_navigation_ready)
        && (search || view.prompt.is_none())
        && !view.operator_count_started
        && view.continuation_eligible
        && view.screen_end > view.screen_start
        && checkpoint.is_some_and(|checkpoint| {
            checkpoint.version == view.checkpoint_version.unwrap_or(0)
                && matches!(checkpoint.continuation_version, Some(3 | 4))
                && view.continuation_version == checkpoint.continuation_version
                && checkpoint.continuation_eligible
                && checkpoint.screen_range == (view.screen_start, view.screen_end)
                && checkpoint.server_retained_history_range
                    == (
                        view.server_retained_history_start,
                        view.server_retained_history_end,
                    )
        })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InitialCheckpoint {
    pub(crate) version: u16,
    pub(crate) mode: String,
    pub(crate) cursor_row: usize,
    pub(crate) cursor_col: u16,
    pub(crate) continuation_eligible: bool,
    pub(crate) server_retained_history_range: (usize, usize),
    pub(crate) continuation_version: Option<u16>,
    pub(crate) screen_range: (usize, usize),
    pub(crate) row_screen_identity: Option<(u64, u16, u16)>,
}
struct PendingRowFrame {
    parts: Vec<Option<Vec<u8>>>,
    total_bytes: usize,
}

#[derive(Clone)]
struct PendingCursorPrediction {
    sequence: u64,
    buffer: u64,
    focus: u64,
    epoch: u64,
    bytes: Vec<u8>,
    flush: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PredictedVisual {
    buffer: u64,
    anchor: crate::vim::Position,
    cursor: crate::vim::Position,
    mode: &'static str,
    yank_pending: bool,
}

#[derive(Clone)]
struct PredictedSearch {
    buffer: u64,
    prompt: Option<String>,
    matches: Vec<Vec<(usize, u16)>>,
    active_match: Option<usize>,
    cursor: crate::vim::Position,
    visual_selection: Option<PredictedVisual>,
}

pub(crate) const MAX_PENDING_CURSOR_PREDICTIONS: usize = 64;

pub(crate) const MAX_CACHED_HISTORY_ROWS_PER_BUFFER: usize = 2000;
const HISTORY_FETCH_ROWS: usize = 64;

pub(crate) struct Renderer {
    snapshot: Option<LayoutSnapshot>,
    history_cache: HashMap<u64, HashMap<u64, crate::row_state::RowRecord>>,
    history_cache_epochs: HashMap<u64, (u64, u16, u16, bool)>,
    history_fetch_pending: Option<(u64, u64, u64, usize, u64)>,
    history_prefetch_ranges: VecDeque<(u64, u64, u64, u64)>,
    next_history_request_id: u64,
    history_fetch_sent: bool,
    history_rows_supported: bool,
    parsers: HashMap<u64, Parser>,
    row_screens: HashMap<u64, crate::row_state::RowFrame>,
    pending_row_frames: HashMap<(u8, u64, u64), PendingRowFrame>,
    pending_row_bytes: usize,
    history_parsers: HashMap<u64, Parser>,
    history_offsets: HashMap<u64, usize>,
    vim: HashMap<u64, VimView>,
    initial_checkpoints: HashMap<u64, InitialCheckpoint>,
    vim_match_tables: HashMap<u64, (u64, Vec<Vec<(usize, u16)>>)>,
    vim_continuations: HashMap<u64, crate::vim::VimContinuation>,
    unavailable_vim_continuations: HashSet<u64>,
    unavailable_continuation_sequences: HashMap<u64, u64>,
    operator_sync_pending: HashSet<u64>,
    predicted_visual: Option<PredictedVisual>,
    last_rendered_prediction_status: Option<(Option<u64>, bool)>,
    pending_cursor_predictions: VecDeque<PendingCursorPrediction>,
    last_prediction_diagnostic: Option<(Option<u64>, &'static str)>,
    last_history_diagnostic: Option<(u64, u64, &'static str)>,
    predicted_search: Option<PredictedSearch>,
    predicted_mode: Option<(u64, crate::vim::Mode)>,
    cursor_prediction_requested: bool,
    cursor_prediction_ready: bool,
    cursor_prediction_suspended: bool,
    cursor_prediction_checkpoint_armed: bool,
    cursor_prediction_checkpoint_active: bool,
    cursor_prediction_resize_waiting: bool,
    resume_prediction_on_revision: bool,
    fenced_prediction_sequence: u64,
    acknowledged_prediction: (u64, u64),
    causally_confirmed_prediction_state: bool,
    cursor_prediction_barrier: u64,
    cursor_prediction_barrier_requires_checkpoint: bool,
    installed_revision: u64,
    cursor_overlay: Option<(u64, crate::vim::Position)>,
    cursor_viewport_top: Option<(u64, u64, usize)>,
    prediction_resync_requested: bool,
    checkpoint_request_ids_supported: bool,
    continuation_version_supported: bool,
    next_checkpoint_request_id: u64,
    expected_checkpoint_request_id: Option<u64>,
    checkpoint_transaction_request_id: Option<u64>,
    checkpoint_input_sequence_settled: Option<bool>,
    prompt: Option<(String, usize)>,
    bracketed_paste: Option<bool>,
    config: crate::config::Config,
    safe_output: Option<u64>,
    rendered: Vec<RenderedPane>,
}

struct RenderedPane {
    window: u64,
    buffer: u64,
    rect: PaneRect,
    origin: (u16, u16, u16, u16),
    terminal: (u16, u16),
    cells: Vec<Option<Cell>>,
}

impl Default for Renderer {
    fn default() -> Self {
        Self::with_config(crate::config::Config::default())
    }
}

impl Renderer {
    pub(crate) fn mouse_scroll_rows(&self) -> u16 {
        self.config.mouse.scroll_rows
    }

    pub(crate) fn with_config(config: crate::config::Config) -> Self {
        Self {
            snapshot: None,
            parsers: HashMap::new(),
            row_screens: HashMap::new(),
            history_cache: HashMap::new(),
            history_cache_epochs: HashMap::new(),
            history_fetch_pending: None,
            history_prefetch_ranges: VecDeque::new(),
            next_history_request_id: 0,
            history_fetch_sent: false,
            history_rows_supported: false,
            pending_row_frames: HashMap::new(),
            pending_row_bytes: 0,
            history_parsers: HashMap::new(),
            history_offsets: HashMap::new(),
            vim: HashMap::new(),
            initial_checkpoints: HashMap::new(),
            vim_match_tables: HashMap::new(),
            vim_continuations: HashMap::new(),
            unavailable_vim_continuations: HashSet::new(),
            unavailable_continuation_sequences: HashMap::new(),
            operator_sync_pending: HashSet::new(),
            predicted_visual: None,
            pending_cursor_predictions: VecDeque::new(),
            last_rendered_prediction_status: None,
            last_history_diagnostic: None,
            last_prediction_diagnostic: None,
            predicted_search: None,
            predicted_mode: None,
            prediction_resync_requested: false,
            checkpoint_request_ids_supported: false,
            continuation_version_supported: false,
            next_checkpoint_request_id: 0,
            expected_checkpoint_request_id: None,
            checkpoint_transaction_request_id: None,
            checkpoint_input_sequence_settled: None,
            cursor_prediction_requested: true,
            cursor_prediction_ready: false,
            cursor_prediction_suspended: false,
            resume_prediction_on_revision: false,
            cursor_prediction_checkpoint_armed: false,
            cursor_prediction_checkpoint_active: false,
            fenced_prediction_sequence: 0,
            acknowledged_prediction: (0, 0),
            causally_confirmed_prediction_state: false,
            installed_revision: 0,
            cursor_overlay: None,
            cursor_viewport_top: None,
            cursor_prediction_resize_waiting: false,
            cursor_prediction_barrier: 0,
            cursor_prediction_barrier_requires_checkpoint: false,
            prompt: None,
            bracketed_paste: None,
            config,
            safe_output: None,
            rendered: Vec::new(),
        }
    }
    pub(crate) fn initial_checkpoint(&self, buffer: u64) -> Option<&InitialCheckpoint> {
        self.initial_checkpoints.get(&buffer)
    }
    pub(crate) fn apply_vim_continuation(&mut self, payload: &[u8]) -> io::Result<()> {
        if payload.len() < 8 {
            return Err(invalid_frame("short Vim continuation"));
        }
        let buffer = read_u64(payload, 0);
        let mut continuation: crate::vim::VimContinuation =
            serde_json::from_slice(&payload[8..])
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

        if let Some(generation) = continuation.match_generation {
            let Some((cached_generation, matches)) = self.vim_match_tables.get(&buffer) else {
                self.unavailable_vim_continuations.insert(buffer);
                self.update_prediction_resync_request();
                return Ok(());
            };
            if *cached_generation != generation {
                self.unavailable_vim_continuations.insert(buffer);
                self.update_prediction_resync_request();
                return Ok(());
            }
            continuation.matches = matches
                .iter()
                .map(|positions| {
                    positions
                        .iter()
                        .map(|&(row, col)| crate::vim::Position { row, col })
                        .collect()
                })
                .collect();
        }

        self.vim_continuations.remove(&buffer);
        if !self.continuation_version_supported
            || !self
                .vim
                .get(&buffer)
                .is_some_and(|view| matches!(view.continuation_version, Some(3 | 4)))
        {
            return Ok(());
        }
        if continuation.version != 1
            || continuation
                .active_match
                .is_some_and(|index| index >= continuation.matches.len())
        {
            self.unavailable_vim_continuations.insert(buffer);
            self.update_prediction_resync_request();
            return Ok(());
        }
        self.unavailable_vim_continuations.remove(&buffer);
        self.vim_continuations.insert(buffer, continuation);
        if let Some(sequence) = self
            .unavailable_continuation_sequences
            .get(&buffer)
            .copied()
        {
            self.cursor_prediction_barrier = self.cursor_prediction_barrier.max(sequence);
            self.cursor_prediction_barrier_requires_checkpoint = true;
            self.cursor_prediction_checkpoint_active = false;
            self.cursor_prediction_checkpoint_armed = false;
            self.cursor_prediction_suspended = true;
            self.update_prediction_resync_request();
        }
        let causal_prefix_fenced = self.acknowledged_prediction.0 > 0
            && self.fenced_prediction_sequence >= self.acknowledged_prediction.0
            && self.installed_revision >= self.acknowledged_prediction.1;
        if causal_prefix_fenced
            && self
                .pending_cursor_predictions
                .front()
                .is_some_and(|prediction| prediction.sequence > self.fenced_prediction_sequence)
            && self.cursor_prediction_context_matches()
        {
            self.rebuild_cursor_overlay();
        }
        Ok(())
    }

    pub(crate) fn toggle_cursor_prediction(&mut self) -> bool {
        self.toggle_cursor_prediction_with_settled_input(false)
    }

    pub(crate) fn toggle_cursor_prediction_with_settled_input(
        &mut self,
        input_settled: bool,
    ) -> bool {
        self.cursor_prediction_requested = !self.cursor_prediction_requested;
        if !self.cursor_prediction_requested {
            self.discard_cursor_predictions();
        } else if self.cursor_prediction_ready {
            let coherent = input_settled
                && self.pending_cursor_predictions.is_empty()
                && !self.cursor_prediction_barrier_requires_checkpoint
                && !self.cursor_prediction_resize_waiting
                && self.installed_revision >= self.acknowledged_prediction.1
                && self.fenced_prediction_sequence >= self.acknowledged_prediction.0;
            if coherent {
                self.cursor_overlay = None;
                self.predicted_visual = None;
                self.cursor_prediction_suspended = false;
                self.resume_prediction_on_revision = false;
                self.prediction_resync_requested = false;
            } else {
                self.clear_cursor_predictions();
                self.prediction_resync_requested = true;
                self.cursor_prediction_barrier_requires_checkpoint = true;
            }
        }
        self.log_prediction_status(self.active_buffer_id());
        self.cursor_prediction_requested
    }

    pub(crate) fn cursor_prediction_requested(&self) -> bool {
        self.cursor_prediction_requested
    }
    pub(crate) fn set_checkpoint_request_ids_supported(&mut self, supported: bool) {
        self.checkpoint_request_ids_supported = supported;
    }
    pub(crate) fn set_continuation_version_supported(&mut self, supported: bool) {
        self.continuation_version_supported = supported;
        if !supported {
            self.prediction_resync_requested = false;
            self.vim_continuations.clear();
            self.unavailable_vim_continuations.clear();
            self.clear_cursor_predictions();
        }
    }
    pub(crate) fn checkpoint_request_outstanding(&self) -> bool {
        self.expected_checkpoint_request_id.is_some()
    }

    pub(crate) fn checkpoint_request_payload(&mut self) -> Vec<u8> {
        if !self.checkpoint_request_ids_supported {
            self.expected_checkpoint_request_id = None;
            return Vec::new();
        }
        self.next_checkpoint_request_id = self.next_checkpoint_request_id.saturating_add(1);
        self.expected_checkpoint_request_id = Some(self.next_checkpoint_request_id);
        self.next_checkpoint_request_id.to_be_bytes().to_vec()
    }
    pub(crate) fn checkpoint_payload_requires_suspension(&self, payload: &[u8]) -> bool {
        let correlated = payload.len() == 8
            && self.expected_checkpoint_request_id
                == Some(u64::from_be_bytes(payload.try_into().unwrap()));
        !self.cursor_prediction_ready
            || correlated
            || self.cursor_prediction_barrier_requires_checkpoint
            || !self.pending_cursor_predictions.is_empty()
            || !self.cursor_prediction_render_context_matches()
    }

    pub(crate) fn start_cursor_prediction_checkpoint_for_payload(&mut self, payload: &[u8]) {
        let request_id =
            (payload.len() == 8).then(|| u64::from_be_bytes(payload.try_into().unwrap()));
        let correlated = request_id.is_some() && request_id == self.expected_checkpoint_request_id;
        self.checkpoint_transaction_request_id = if correlated { request_id } else { None };
        self.checkpoint_input_sequence_settled = None;
        self.cursor_prediction_checkpoint_active = false;
    }

    pub(crate) fn finish_cursor_prediction_checkpoint(&mut self) {
        let Some(request_id) = self.checkpoint_transaction_request_id.take() else {
            return;
        };
        if self.expected_checkpoint_request_id == Some(request_id) {
            self.expected_checkpoint_request_id = None;
            self.cursor_prediction_checkpoint_active = false;
            self.cursor_prediction_checkpoint_armed = false;
        }
    }
    pub(crate) fn set_checkpoint_input_sequence_settled(&mut self, settled: bool) {
        self.checkpoint_input_sequence_settled = Some(settled);
    }

    pub(crate) fn set_cursor_prediction_ready(&mut self, ready: bool) {
        self.cursor_prediction_ready = ready;
        if !ready {
            self.clear_cursor_predictions();
        }
    }

    fn pending_prediction_sequence(&self) -> Option<u64> {
        self.pending_cursor_predictions
            .back()
            .map(|prediction| prediction.sequence)
    }

    pub(crate) fn clear_cursor_predictions(&mut self) {
        if let Some(sequence) = self.pending_prediction_sequence() {
            self.cursor_prediction_barrier = self.cursor_prediction_barrier.max(sequence);
            self.cursor_prediction_barrier_requires_checkpoint = true;
        }
        self.pending_cursor_predictions.clear();
        self.predicted_search = None;
        self.predicted_mode = None;
        self.cursor_overlay = None;
        self.cursor_viewport_top = None;
        self.predicted_visual = None;
        self.cursor_prediction_suspended = true;
        self.resume_prediction_on_revision = false;
        self.update_prediction_resync_request();
    }
    pub(crate) fn reject_uncommitted_prediction_state(&mut self) {
        self.clear_cursor_predictions();
        self.cursor_prediction_checkpoint_active = false;
        self.cursor_prediction_checkpoint_armed = false;
        self.expected_checkpoint_request_id = None;
        self.checkpoint_transaction_request_id = None;
    }

    pub(crate) fn clear_cursor_predictions_until_revision(&mut self) {
        self.clear_cursor_predictions();
        self.resume_prediction_on_revision = true;
        self.expected_checkpoint_request_id = None;
        self.checkpoint_transaction_request_id = None;
        self.cursor_prediction_barrier_requires_checkpoint = true;
        self.cursor_prediction_resize_waiting = true;
        self.cursor_prediction_checkpoint_armed = false;
        self.cursor_prediction_checkpoint_active = false;
        self.update_prediction_resync_request();
    }

    pub(crate) fn acknowledge_cursor_resize(&mut self) {
        self.cursor_prediction_resize_waiting = false;
        self.prediction_resync_requested = true;
        self.update_prediction_resync_request();
    }

    pub(crate) fn allow_ordered_resize_checkpoint_fallback(&mut self) {
        self.cursor_prediction_resize_waiting = false;
        self.prediction_resync_requested = false;
    }

    pub(crate) fn suspend_cursor_prediction_for_context_change(&mut self) -> bool {
        let requested = self.cursor_prediction_requested;
        self.clear_cursor_predictions();
        self.cursor_prediction_barrier_requires_checkpoint = true;
        self.cursor_prediction_checkpoint_active = false;
        self.cursor_prediction_checkpoint_armed = false;
        self.expected_checkpoint_request_id = None;
        self.checkpoint_transaction_request_id = None;
        self.prediction_resync_requested = requested;
        requested
    }

    pub(crate) fn arm_prediction_checkpoint(&mut self) {
        if !self.cursor_prediction_resize_waiting
            && (!self.cursor_prediction_barrier_requires_checkpoint
                || self.cursor_prediction_barrier <= self.acknowledged_prediction.0)
        {
            self.cursor_prediction_checkpoint_armed = true;
        }
    }

    pub(crate) fn start_cursor_prediction_checkpoint(&mut self) {
        self.cursor_prediction_checkpoint_active =
            std::mem::take(&mut self.cursor_prediction_checkpoint_armed);
    }

    fn discard_cursor_predictions(&mut self) {
        if let Some(sequence) = self.pending_prediction_sequence() {
            self.cursor_prediction_barrier = self.cursor_prediction_barrier.max(sequence);
            self.cursor_prediction_barrier_requires_checkpoint = true;
            self.cursor_prediction_checkpoint_active = false;
            self.cursor_prediction_checkpoint_armed = false;
        }
        self.pending_cursor_predictions.clear();
        self.cursor_overlay = None;
        self.cursor_viewport_top = None;
        self.predicted_visual = None;
        self.predicted_search = None;
        self.predicted_mode = None;
        self.cursor_prediction_suspended = true;
        self.update_prediction_resync_request();
    }

    fn record_cursor_prediction_barrier(&mut self, sequence: u64) {
        let new_barrier = !self.cursor_prediction_barrier_requires_checkpoint;
        self.cursor_prediction_barrier = self.cursor_prediction_barrier.max(sequence);
        self.cursor_prediction_barrier_requires_checkpoint = true;
        self.cursor_prediction_checkpoint_active = false;
        self.cursor_prediction_checkpoint_armed = false;
        self.pending_cursor_predictions.clear();
        self.predicted_search = None;
        self.cursor_overlay = None;
        self.cursor_viewport_top = None;
        self.predicted_visual = None;
        self.predicted_mode = None;
        self.cursor_prediction_suspended = true;
        self.update_prediction_resync_request();
        if new_barrier {
            let buffer = self.active_buffer_id();
            let epoch = buffer.and_then(|id| self.row_screens.get(&id).map(|frame| frame.epoch));
            crate::debug_log(format_args!(
                "prediction_barrier reason=causal_barrier buffer={} seq={} epoch={}",
                buffer.map_or_else(|| "none".to_owned(), |id| id.to_string()),
                sequence,
                epoch.map_or_else(|| "none".to_owned(), |value| value.to_string()),
            ));
        }
    }

    fn log_prediction_status(&mut self, buffer: Option<u64>) {
        let reason = prediction_status_reason(
            self.cursor_prediction_requested,
            self.continuation_version_supported,
            self.cursor_prediction_ready,
            self.cursor_prediction_suspended,
            buffer.is_some_and(|buffer| {
                self.unavailable_vim_continuations.contains(&buffer)
                    || self.unavailable_continuation_sequences.contains_key(&buffer)
            }),
            self.cursor_prediction_render_context_matches(),
            self.last_rendered_prediction_status
                .is_some_and(|(rendered_buffer, active)| rendered_buffer == buffer && active),
            buffer.is_none(),
        );
        if self.last_prediction_diagnostic == Some((buffer, reason)) {
            return;
        }
        self.last_prediction_diagnostic = Some((buffer, reason));
        if std::env::var_os("RMUX_DEBUG_LOG").is_none() {
            return;
        }
        let epoch = buffer.and_then(|id| self.row_screens.get(&id).map(|frame| frame.epoch));
        let sequence = self
            .pending_prediction_sequence()
            .unwrap_or(self.acknowledged_prediction.0);
        crate::debug_log(format_args!(
            "prediction_status reason={} buffer={} seq={} epoch={}",
            reason,
            buffer.map_or_else(|| "none".to_owned(), |id| id.to_string()),
            sequence,
            epoch.map_or_else(|| "none".to_owned(), |value| value.to_string()),
        ));
    }

    fn log_history_unavailable(&mut self, buffer: u64, epoch: u64, reason: &'static str) {
        if self.last_history_diagnostic == Some((buffer, epoch, reason)) {
            return;
        }
        self.last_history_diagnostic = Some((buffer, epoch, reason));
        let sequence = self
            .pending_prediction_sequence()
            .unwrap_or(self.acknowledged_prediction.0);
        crate::debug_log(format_args!(
            "history_unavailable reason={} buffer={} seq={} epoch={}",
            reason, buffer, sequence, epoch
        ));
    }

    fn update_prediction_resync_request(&mut self) {
        let acknowledged_sequence = self.acknowledged_prediction.0;
        if self.continuation_version_supported
            && self.cursor_prediction_requested
            && self.cursor_prediction_ready
            && !self.cursor_prediction_resize_waiting
            && self.cursor_prediction_barrier_requires_checkpoint
            && self.cursor_prediction_barrier <= acknowledged_sequence
        {
            self.prediction_resync_requested = true;
        }
    }

    pub(crate) fn take_prediction_resync_request(&mut self) -> bool {
        std::mem::take(&mut self.prediction_resync_requested)
    }

    pub(crate) fn cursor_prediction_suspended(&self) -> bool {
        self.cursor_prediction_suspended
    }

    pub(crate) fn record_cursor_prediction_ack(&mut self, sequence: u64, revision: u64) {
        self.record_cursor_prediction_ack_inner(sequence, revision, true);
    }

    fn record_cursor_prediction_ack_inner(&mut self, sequence: u64, revision: u64, causal: bool) {
        let (acknowledged_sequence, acknowledged_revision) = self.acknowledged_prediction;
        if sequence > acknowledged_sequence {
            self.acknowledged_prediction = (sequence, revision);
        } else if sequence == acknowledged_sequence {
            self.acknowledged_prediction = (sequence, acknowledged_revision.max(revision));
        }
        self.causally_confirmed_prediction_state = causal;
        self.update_prediction_resync_request();
    }

    pub(crate) fn acknowledge_causal_cursor_prediction(
        &mut self,
        sequence: u64,
        revision: u64,
    ) -> bool {
        self.acknowledge_cursor_prediction_inner(sequence, revision, true)
    }

    pub(crate) fn acknowledge_cursor_prediction(&mut self, sequence: u64, revision: u64) -> bool {
        self.acknowledge_cursor_prediction_inner(sequence, revision, false)
    }

    fn acknowledge_cursor_prediction_inner(
        &mut self,
        sequence: u64,
        revision: u64,
        causal: bool,
    ) -> bool {
        let previous_overlay = self.cursor_overlay;
        self.record_cursor_prediction_ack_inner(sequence, revision, causal);
        self.reconcile_cursor_predictions();
        previous_overlay != self.cursor_overlay
    }

    pub(crate) fn commit_cursor_revision(&mut self, revision: u64, checkpoint: bool) -> bool {
        self.installed_revision = self.installed_revision.max(revision);
        if checkpoint {
            self.cursor_prediction_ready = true;
            if let Some(buffer) = self
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.active_buffer)
            {
                let unavailable = self.vim.get(&buffer).is_some_and(|view| {
                    matches!(view.continuation_version, Some(3 | 4)) && view.continuation_eligible
                }) && !self.vim_continuations.contains_key(&buffer);
                if unavailable {
                    self.unavailable_vim_continuations.insert(buffer);
                } else {
                    self.unavailable_vim_continuations.remove(&buffer);
                }
            }
        }
        let previous_overlay = self.cursor_overlay;
        self.reconcile_cursor_predictions();
        if checkpoint {
            if self.checkpoint_transaction_request_id.is_some() {
                self.arm_prediction_checkpoint();
                self.cursor_prediction_checkpoint_active |=
                    std::mem::take(&mut self.cursor_prediction_checkpoint_armed);
            }
            let causal_checkpoint_confirms_barrier =
                self.checkpoint_input_sequence_settled.unwrap_or(false)
                    && self.causally_confirmed_prediction_state
                    && self.cursor_prediction_barrier_requires_checkpoint
                    && !self.cursor_prediction_resize_waiting
                    && self.pending_cursor_predictions.is_empty()
                    && self.cursor_prediction_barrier <= self.fenced_prediction_sequence
                    && self.installed_revision >= self.acknowledged_prediction.1
                    && self.cursor_prediction_render_context_matches();
            let fresh_checkpoint = std::mem::take(&mut self.cursor_prediction_checkpoint_active)
                || causal_checkpoint_confirms_barrier;
            if fresh_checkpoint
                && !self.cursor_prediction_resize_waiting
                && self.cursor_prediction_barrier <= self.fenced_prediction_sequence
            {
                self.unavailable_continuation_sequences
                    .retain(|_, sequence| *sequence > self.fenced_prediction_sequence);
                self.cursor_prediction_barrier = 0;
                self.cursor_prediction_barrier_requires_checkpoint = false;
                self.cursor_prediction_suspended = false;
                self.resume_prediction_on_revision = false;
                self.prediction_resync_requested = false;
                self.causally_confirmed_prediction_state = false;
                if causal_checkpoint_confirms_barrier {
                    self.expected_checkpoint_request_id = None;
                    self.checkpoint_transaction_request_id = None;
                    self.cursor_prediction_checkpoint_armed = false;
                }
            } else if !fresh_checkpoint
                && self.cursor_prediction_barrier == 0
                && !self.cursor_prediction_barrier_requires_checkpoint
                && !self.resume_prediction_on_revision
            {
                self.cursor_prediction_suspended = false;
            }
            self.update_prediction_resync_request();
            self.finish_cursor_prediction_checkpoint();
        }
        previous_overlay != self.cursor_overlay
    }

    pub(crate) fn resolve_prediction_barrier_after_causal_state(
        &mut self,
        input_settled: bool,
    ) -> bool {
        if !input_settled
            || !self.causally_confirmed_prediction_state
            || !self.cursor_prediction_barrier_requires_checkpoint
            || self.cursor_prediction_resize_waiting
            || !self.pending_cursor_predictions.is_empty()
            || self.cursor_prediction_barrier > self.fenced_prediction_sequence
            || self.installed_revision < self.acknowledged_prediction.1
            || !self.cursor_prediction_render_context_matches()
        {
            return false;
        }
        self.unavailable_continuation_sequences
            .retain(|_, sequence| *sequence > self.fenced_prediction_sequence);
        self.cursor_prediction_barrier = 0;
        self.cursor_prediction_suspended = false;
        self.resume_prediction_on_revision = false;
        self.cursor_prediction_barrier_requires_checkpoint = false;
        self.prediction_resync_requested = false;
        self.causally_confirmed_prediction_state = false;
        self.expected_checkpoint_request_id = None;
        self.checkpoint_transaction_request_id = None;
        self.cursor_prediction_checkpoint_armed = false;
        true
    }

    fn reconcile_cursor_predictions(&mut self) {
        let (acknowledged_sequence, acknowledged_revision) = self.acknowledged_prediction;
        let fence_advanced = self.installed_revision >= acknowledged_revision
            && acknowledged_sequence > self.fenced_prediction_sequence;
        if fence_advanced {
            self.fenced_prediction_sequence = acknowledged_sequence;
        }
        while self
            .pending_cursor_predictions
            .front()
            .is_some_and(|prediction| prediction.sequence <= self.fenced_prediction_sequence)
        {
            self.pending_cursor_predictions.pop_front();
        }
        if self.pending_cursor_predictions.is_empty() {
            self.cursor_overlay = None;
            self.cursor_viewport_top = None;
            self.predicted_visual = None;
            self.predicted_search = None;
            self.predicted_mode = None;
        } else if fence_advanced {
            self.rebuild_cursor_overlay();
        } else if !self.cursor_prediction_context_matches() {
            if let Some(prediction) = self.pending_cursor_predictions.back() {
                self.cursor_prediction_barrier =
                    self.cursor_prediction_barrier.max(prediction.sequence);
                self.cursor_prediction_barrier_requires_checkpoint = true;
            }
            self.discard_cursor_predictions();
            self.cursor_prediction_suspended = true;
            self.update_prediction_resync_request();
        }
    }

    pub(crate) fn predict_flush_pending(&mut self, sequence: u64) -> bool {
        self.log_prediction_status(self.active_buffer_id());
        let changed = self.cursor_overlay.is_some()
            || self.cursor_viewport_top.is_some()
            || self.predicted_visual.is_some()
            || self.predicted_search.is_some();
        if !self.cursor_prediction_context_matches()
            || self
                .pending_cursor_predictions
                .iter()
                .map(|prediction| prediction.bytes.len().max(usize::from(prediction.flush)))
                .sum::<usize>()
                >= MAX_PENDING_CURSOR_PREDICTIONS
        {
            if self.continuation_fallback_active() {
                if self.cursor_prediction_requested && self.cursor_prediction_ready {
                    self.track_unavailable_continuation_sequence(sequence);
                }
                return changed;
            }
            self.record_cursor_prediction_barrier(sequence);
            return changed;
        }
        let Some(snapshot) = self.snapshot.as_ref() else {
            self.record_cursor_prediction_barrier(sequence);
            return changed;
        };
        let Some(buffer) = snapshot.active_buffer else {
            self.record_cursor_prediction_barrier(sequence);
            return changed;
        };
        let Some(frame) = self.row_screens.get(&buffer) else {
            self.record_cursor_prediction_barrier(sequence);
            return changed;
        };
        self.pending_cursor_predictions
            .push_back(PendingCursorPrediction {
                sequence,
                buffer,
                focus: snapshot.focused_window,
                epoch: frame.epoch,
                bytes: Vec::new(),
                flush: true,
            });
        self.rebuild_cursor_overlay();
        changed
            || self.cursor_overlay.is_some()
            || self.predicted_visual.is_some()
            || self.predicted_search.is_some()
    }

    /// Queue only after the original frame has been written successfully.
    pub(crate) fn predict_cursor_bytes(&mut self, bytes: &[u8], sequence: u64) -> bool {
        self.log_prediction_status(self.active_buffer_id());
        let previous_overlay = self.cursor_overlay;
        if bytes.is_empty() {
            return false;
        }
        if !self.cursor_prediction_requested
            || !self.cursor_prediction_ready
            || self.cursor_prediction_suspended
            || bytes.len()
                > MAX_PENDING_CURSOR_PREDICTIONS.saturating_sub(
                    self.pending_cursor_predictions
                        .iter()
                        .map(|prediction| prediction.bytes.len().max(usize::from(prediction.flush)))
                        .sum::<usize>(),
                )
            || !self.cursor_prediction_context_matches()
        {
            if self.continuation_fallback_active() {
                if self.cursor_prediction_requested && self.cursor_prediction_ready {
                    self.track_unavailable_continuation_sequence(sequence);
                }
                return previous_overlay != self.cursor_overlay;
            }
            self.record_cursor_prediction_barrier(sequence);
            return previous_overlay != self.cursor_overlay;
        }
        let Some(snapshot) = self.snapshot.as_ref() else {
            self.record_cursor_prediction_barrier(sequence);
            return previous_overlay != self.cursor_overlay;
        };
        let Some(buffer) = snapshot.active_buffer else {
            self.record_cursor_prediction_barrier(sequence);
            return previous_overlay != self.cursor_overlay;
        };
        let Some(frame) = self.row_screens.get(&buffer) else {
            self.record_cursor_prediction_barrier(sequence);
            return previous_overlay != self.cursor_overlay;
        };
        let focus = snapshot.focused_window;
        let epoch = frame.epoch;
        self.pending_cursor_predictions
            .push_back(PendingCursorPrediction {
                sequence,
                buffer,
                focus,
                epoch,
                bytes: bytes.to_vec(),
                flush: false,
            });
        self.rebuild_cursor_overlay();
        let changed = previous_overlay != self.cursor_overlay
            || self.predicted_visual.is_some()
            || self.predicted_search.is_some()
            || self.predicted_mode.is_some();
        changed
    }
    fn active_buffer_id(&self) -> Option<u64> {
        self.snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.active_buffer)
    }

    fn continuation_fallback_active(&self) -> bool {
        self.active_buffer_id().is_some_and(|buffer| {
            self.unavailable_vim_continuations.contains(&buffer)
                || self
                    .unavailable_continuation_sequences
                    .contains_key(&buffer)
        })
    }

    fn track_unavailable_continuation_sequence(&mut self, sequence: u64) {
        if let Some(buffer) = self.active_buffer_id() {
            self.unavailable_continuation_sequences
                .entry(buffer)
                .and_modify(|tracked| *tracked = (*tracked).max(sequence))
                .or_insert(sequence);
            if self.vim_continuations.contains_key(&buffer) && self.cursor_prediction_suspended {
                self.cursor_prediction_barrier = self.cursor_prediction_barrier.max(sequence);
            }
        }
    }

    fn cursor_prediction_context_matches(&self) -> bool {
        !self.cursor_prediction_suspended && self.cursor_prediction_render_context_matches()
    }

    fn cursor_prediction_render_context_matches(&self) -> bool {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return false;
        };
        let Some(buffer) = snapshot.active_buffer else {
            return false;
        };
        let Some(view) = self.vim.get(&buffer) else {
            return false;
        };
        let continuation = self.vim_continuations.get(&buffer);
        let view_eligible = cursor_prediction_view_eligible(
            view,
            self.initial_checkpoints.get(&buffer),
            continuation,
        ) && continuation.is_some();
        if !self.cursor_prediction_requested || !self.cursor_prediction_ready || !view_eligible {
            return false;
        }
        let Some(frame) = self.row_screens.get(&buffer) else {
            return false;
        };
        if frame.alternate
            || frame.buffer != buffer
            || usize::from(frame.rows) != view.screen_end.saturating_sub(view.screen_start)
            || RowFrameCursorScreen::with_history(
                frame,
                view.history_len,
                self.history_cache.get(&buffer),
            )
            .is_none()
        {
            return false;
        }
        self.pending_cursor_predictions.iter().all(|prediction| {
            prediction.buffer == buffer
                && prediction.focus == snapshot.focused_window
                && prediction.epoch == frame.epoch
        })
    }
    fn cached_history_viewport_ready(&self, buffer: u64, rect: PaneRect) -> bool {
        let Some(view) = self.vim.get(&buffer) else {
            return false;
        };
        let Some(frame) = self.row_screens.get(&buffer) else {
            return false;
        };
        let (_, _, _, height) = centered_origin(rect, (frame.rows, frame.cols));
        let offset = self
            .history_offsets
            .get(&buffer)
            .copied()
            .unwrap_or(view.scrollback);
        let authoritative_top = view.history_len.saturating_sub(offset);
        let top = self
            .cursor_viewport_top
            .filter(|(viewport_buffer, epoch, _)| {
                *viewport_buffer == buffer && *epoch == frame.epoch
            })
            .map(|(_, _, top)| top)
            .unwrap_or(authoritative_top);
        row_viewport_top(
            frame,
            self.history_cache.get(&buffer),
            view.history_len,
            top,
            usize::from(height),
        ) == top
    }
    fn search_prediction_context_matches(&self, buffer: u64) -> bool {
        if !self.cursor_prediction_requested
            || self.cursor_prediction_suspended
            || !self
                .predicted_search
                .as_ref()
                .is_some_and(|search| search.buffer == buffer)
        {
            return false;
        }
        let Some(snapshot) = self.snapshot.as_ref() else {
            return false;
        };
        let Some(view) = self.vim.get(&buffer) else {
            return false;
        };
        let Some(frame) = self.row_screens.get(&buffer) else {
            return false;
        };
        !view.app_control
            && snapshot.active_buffer == Some(buffer)
            && !frame.alternate
            && frame.buffer == buffer
            && view.server_retained_history_start == 0
            && view.server_retained_history_end == view.history_len
            && RowFrameCursorScreen::with_history(
                frame,
                view.history_len,
                self.history_cache.get(&buffer),
            )
            .is_some_and(|screen| screen.row_range().0 == 0)
    }

    fn rebuild_cursor_overlay(&mut self) {
        let result = (|| {
            if !self.cursor_prediction_context_matches() {
                return None;
            }
            let snapshot = self.snapshot.as_ref()?;
            let buffer = snapshot.active_buffer?;
            let view = self.vim.get(&buffer)?;
            let frame = self.row_screens.get(&buffer)?;
            let mut screen = RowFrameCursorScreen::with_history(
                frame,
                view.history_len,
                self.history_cache.get(&buffer),
            )?;
            let authoritative_scrollback = self
                .history_offsets
                .get(&buffer)
                .copied()
                .unwrap_or(view.scrollback);
            let enters_live_mode = self.vim_continuations.get(&buffer).is_some_and(|state| {
                state.mode == crate::vim::Mode::Normal
                    && state.pending.is_empty()
                    && self
                        .pending_cursor_predictions
                        .front()
                        .is_some_and(|prediction| !prediction.flush && prediction.bytes == b"i")
            });
            let initial_scrollback = if enters_live_mode {
                0
            } else {
                authoritative_scrollback
            };
            if let Err(missing) = screen.set_scrollback(initial_scrollback) {
                return Some(Err((missing.row, false)));
            }
            let mut continuation =
                crate::vim::Vim::from_continuation(self.vim_continuations.get(&buffer)?.clone())?;
            let mut search_was_active =
                continuation.continuation().mode == crate::vim::Mode::Search;
            let mut yank_orientation = None;
            for prediction in &self.pending_cursor_predictions {
                if prediction.buffer != buffer
                    || prediction.focus != snapshot.focused_window
                    || prediction.epoch != frame.epoch
                {
                    return None;
                }
                if !prediction.flush {
                    continuation.clear_yank_flash();
                }
                if !prediction.flush {
                    if let Some(yank_index) = prediction.bytes.iter().position(|byte| *byte == b'y')
                    {
                        let mut probe = continuation.clone();
                        let mut probe_screen = RowFrameCursorScreen::with_history(
                            frame,
                            view.history_len,
                            self.history_cache.get(&buffer),
                        );
                        if let Some(probe_screen) = probe_screen.as_mut() {
                            if probe_screen.set_scrollback(screen.scrollback()).is_ok()
                                && probe
                                    .handle_bytes_on(probe_screen, &prediction.bytes[..yank_index])
                                    .is_ok()
                            {
                                if let crate::vim::Mode::Visual(kind) = probe.continuation().mode {
                                    if let (Some(anchor), Some(cursor)) =
                                        (probe.continuation().anchor, probe.continuation().cursor)
                                    {
                                        yank_orientation = Some((kind, anchor, cursor));
                                    }
                                }
                            }
                        }
                    }
                }
                let effects = if prediction.flush {
                    continuation.flush_pending_on(&mut screen)
                } else if let Some(key) = crate::vim::wheel_key(&prediction.bytes) {
                    continuation.handle_decoded_key_on(&mut screen, key)
                } else {
                    continuation.handle_bytes_on(&mut screen, &prediction.bytes)
                };
                if let Err(missing) = effects {
                    return Some(Err((
                        missing.row,
                        continuation.continuation().mode == crate::vim::Mode::Search,
                    )));
                }
                search_was_active |= continuation.continuation().mode == crate::vim::Mode::Search;
            }
            let state = continuation.continuation();
            let position = state.cursor?;
            let top = state
                .yank_flash
                .map(|flash| flash.viewport_top)
                .unwrap_or_else(|| {
                    if state.mode == crate::vim::Mode::Insert {
                        view.history_len
                    } else {
                        view.history_len.saturating_sub(screen.scrollback)
                    }
                });
            let visual = if let Some(flash) = state.yank_flash {
                let (kind, anchor, cursor) =
                    yank_orientation.unwrap_or((flash.kind, flash.range.start, flash.range.end));
                Some(PredictedVisual {
                    buffer,
                    mode: match kind {
                        crate::vim::VisualKind::Character => "visual",
                        crate::vim::VisualKind::Line => "visual-line",
                        crate::vim::VisualKind::Block => "visual-block",
                    },
                    anchor,
                    cursor,
                    yank_pending: true,
                })
            } else {
                match state.mode {
                    crate::vim::Mode::Visual(kind) => state.anchor.map(|anchor| PredictedVisual {
                        buffer,
                        mode: match kind {
                            crate::vim::VisualKind::Character => "visual",
                            crate::vim::VisualKind::Line => "visual-line",
                            crate::vim::VisualKind::Block => "visual-block",
                        },
                        anchor,
                        yank_pending: false,
                        cursor: position,
                    }),
                    _ => None,
                }
            };
            search_was_active |= state.mode == crate::vim::Mode::Search;
            let search = search_was_active.then(|| {
                let visual_selection = if state.mode == crate::vim::Mode::Search {
                    match state.return_mode {
                        crate::vim::Mode::Visual(kind) => {
                            state.anchor.map(|anchor| PredictedVisual {
                                buffer,
                                anchor,
                                cursor: position,
                                mode: match kind {
                                    crate::vim::VisualKind::Character => "visual",
                                    crate::vim::VisualKind::Line => "visual-line",
                                    crate::vim::VisualKind::Block => "visual-block",
                                },
                                yank_pending: false,
                            })
                        }
                        _ => None,
                    }
                } else {
                    visual
                };
                let matches: Vec<Vec<(usize, u16)>> = state
                    .matches
                    .iter()
                    .map(|items| {
                        items
                            .iter()
                            .map(|position| (position.row, position.col))
                            .collect()
                    })
                    .collect();
                let active_match = matches
                    .iter()
                    .position(|items| items.first() == Some(&(position.row, position.col)));
                PredictedSearch {
                    buffer,
                    prompt: (state.mode == crate::vim::Mode::Search).then(|| state.prompt.clone()),
                    matches,
                    active_match,
                    cursor: position,
                    visual_selection,
                }
            });
            Some(Ok((
                buffer,
                frame.epoch,
                position,
                top,
                visual,
                search,
                state.mode,
            )))
        })();
        match result {
            Some(Ok((buffer, epoch, position, top, visual, search, mode))) => {
                self.cursor_overlay =
                    (mode != crate::vim::Mode::Insert).then_some((buffer, position));
                self.cursor_viewport_top = Some((buffer, epoch, top));
                self.predicted_visual = visual;
                self.predicted_mode = Some((buffer, mode));
                self.predicted_search = search;
            }
            Some(Err((row, searching))) => {
                let buffer = self.active_buffer_id();
                let epoch =
                    buffer.and_then(|id| self.row_screens.get(&id).map(|frame| frame.epoch));
                if let (Some(buffer), Some(epoch)) = (buffer, epoch) {
                    self.log_history_unavailable(buffer, epoch, "history_missing");
                }
                self.request_history_for_active(Some(row), searching);
                self.cursor_overlay = None;
                self.cursor_viewport_top = None;
                self.predicted_visual = None;
                self.predicted_search = None;
                self.predicted_mode = None;
            }
            None => self.discard_cursor_predictions(),
        }
    }
    pub(crate) fn take_history_fetch_request(&mut self) -> Option<Vec<u8>> {
        let (buffer, epoch, start, count, request_id) = self.history_fetch_pending?;
        if !self.history_rows_supported || self.history_fetch_sent {
            return None;
        }
        self.history_fetch_sent = true;
        let mut payload = Vec::with_capacity(36);
        payload.extend_from_slice(&buffer.to_be_bytes());
        payload.extend_from_slice(&epoch.to_be_bytes());
        payload.extend_from_slice(&start.to_be_bytes());
        payload.extend_from_slice(&(count as u32).to_be_bytes());
        payload.extend_from_slice(&request_id.to_be_bytes());
        Some(payload)
    }

    pub(crate) fn set_history_rows_supported(&mut self, supported: bool) {
        self.history_rows_supported = supported;
    }
    pub(crate) fn history_fetch_pending(&self) -> bool {
        self.history_fetch_pending.is_some()
    }

    #[cfg(test)]
    pub(crate) fn test_cached_history_row(
        &self,
        buffer: u64,
        id: u64,
    ) -> Option<&crate::row_state::RowRecord> {
        self.history_cache.get(&buffer)?.get(&id)
    }

    fn request_history_before(
        &mut self,
        buffer: u64,
        frame: &crate::row_state::RowFrame,
        target_id: u64,
    ) {
        if !self.history_rows_supported {
            self.log_history_unavailable(buffer, frame.epoch, "history_fetch_unsupported");
            return;
        }
        if self.history_fetch_pending.is_some()
            || frame.alternate
            || frame.origin == 0
            || frame.rows == 0
            || target_id >= frame.origin
        {
            return;
        }
        let retained_start = self.vim.get(&buffer).map_or(0, |view| {
            let retained_rows = view
                .history_len
                .saturating_sub(view.server_retained_history_start);
            u64::try_from(retained_rows)
                .ok()
                .and_then(|rows| frame.origin.checked_sub(rows))
                .unwrap_or(0)
        });
        let target_id = target_id.max(retained_start);
        let viewport_top = self
            .vim
            .get(&buffer)
            .map(|view| {
                self.history_offsets
                    .get(&buffer)
                    .copied()
                    .unwrap_or(view.scrollback)
            })
            .unwrap_or_else(|| {
                usize::try_from(frame.origin.saturating_sub(target_id)).unwrap_or(usize::MAX)
            });
        let current_top_id = frame.origin.saturating_sub(viewport_top as u64);
        let destination_start = target_id;
        let destination_end = target_id
            .saturating_add(u64::from(frame.rows))
            .min(frame.origin);
        let current_start = current_top_id.max(retained_start);
        let current_end = current_top_id
            .saturating_add(u64::from(frame.rows))
            .min(frame.origin);
        if destination_end <= destination_start {
            return;
        }

        let current_range = (current_end > current_start).then_some((current_start, current_end));
        let (viewport_start, viewport_end, separate_current) =
            if let Some((current_start, current_end)) = current_range {
                if current_start <= destination_end && destination_start <= current_end {
                    (
                        destination_start.min(current_start),
                        destination_end.max(current_end),
                        None,
                    )
                } else {
                    (
                        destination_start,
                        destination_end,
                        Some((current_start, current_end)),
                    )
                }
            } else {
                (destination_start, destination_end, None)
            };
        let viewport_rows =
            usize::try_from(viewport_end.saturating_sub(viewport_start)).unwrap_or(usize::MAX);

        self.history_prefetch_ranges.clear();
        let older_rows = if viewport_rows < HISTORY_FETCH_ROWS {
            HISTORY_FETCH_ROWS - viewport_rows
        } else {
            HISTORY_FETCH_ROWS
        };
        let older_start = viewport_start
            .saturating_sub(older_rows as u64)
            .max(retained_start);
        let older_range = (older_start < viewport_start).then_some((older_start, viewport_start));
        if let Some((older_start, _)) = older_range {
            if viewport_end.saturating_sub(older_start) as usize <= HISTORY_FETCH_ROWS {
                self.history_prefetch_ranges.push_back((
                    buffer,
                    frame.epoch,
                    older_start,
                    viewport_end,
                ));
            } else {
                self.history_prefetch_ranges.push_back((
                    buffer,
                    frame.epoch,
                    viewport_start,
                    viewport_end,
                ));
                if let Some((current_start, current_end)) = separate_current {
                    self.history_prefetch_ranges.push_back((
                        buffer,
                        frame.epoch,
                        current_start,
                        current_end,
                    ));
                }
                self.history_prefetch_ranges.push_back((
                    buffer,
                    frame.epoch,
                    older_start,
                    viewport_start,
                ));
            }
        } else {
            self.history_prefetch_ranges.push_back((
                buffer,
                frame.epoch,
                viewport_start,
                viewport_end,
            ));
            if let Some((current_start, current_end)) = separate_current {
                self.history_prefetch_ranges.push_back((
                    buffer,
                    frame.epoch,
                    current_start,
                    current_end,
                ));
            }
        }
        self.advance_history_prefetch();
    }

    fn advance_history_prefetch(&mut self) {
        if !self.history_rows_supported || self.history_fetch_pending.is_some() {
            return;
        }
        while let Some(&(buffer, epoch, start, end)) = self.history_prefetch_ranges.front() {
            if self.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot
                    .active_buffer
                    .is_some_and(|active_buffer| active_buffer != buffer)
            }) {
                self.history_prefetch_ranges.clear();
                return;
            }
            let Some(frame) = self.row_screens.get(&buffer).filter(|frame| {
                frame.epoch == epoch
                    && !frame.alternate
                    && self
                        .history_cache_epochs
                        .get(&buffer)
                        .is_none_or(|identity| *identity == (epoch, frame.rows, frame.cols, false))
            }) else {
                self.history_prefetch_ranges.clear();
                return;
            };
            let cache = self.history_cache.get(&buffer);
            let Some(first_missing) =
                (start..end).find(|row| !cache.is_some_and(|cache| cache.contains_key(row)))
            else {
                self.history_prefetch_ranges.pop_front();
                continue;
            };
            let count = (first_missing..end)
                .take(HISTORY_FETCH_ROWS)
                .take_while(|row| !cache.is_some_and(|cache| cache.contains_key(row)))
                .count();
            if count == 0 {
                self.history_prefetch_ranges.pop_front();
                continue;
            }
            self.queue_history_fetch(buffer, frame.epoch, first_missing, count);
            return;
        }
    }
    fn queue_history_fetch(&mut self, buffer: u64, epoch: u64, start: u64, count: usize) {
        self.next_history_request_id = self.next_history_request_id.wrapping_add(1).max(1);
        self.history_fetch_pending =
            Some((buffer, epoch, start, count, self.next_history_request_id));
        self.history_fetch_sent = false;
    }

    fn remember_history_rows(&mut self, frame: &crate::row_state::RowFrame) {
        if self
            .history_fetch_pending
            .is_some_and(|(buffer, epoch, _, _, _)| buffer == frame.buffer && epoch != frame.epoch)
        {
            self.history_fetch_pending = None;
            self.history_fetch_sent = false;
            self.history_prefetch_ranges.clear();
        }
        let identity = (frame.epoch, frame.rows, frame.cols, frame.alternate);
        if self.history_cache_epochs.get(&frame.buffer) != Some(&identity) {
            self.history_cache.remove(&frame.buffer);
            self.history_cache_epochs.insert(frame.buffer, identity);
        }
        if frame.alternate {
            return;
        }
        let rows = self.history_cache.entry(frame.buffer).or_default();
        rows.retain(|id, _| *id < frame.origin);
        for row in frame.cells.iter().filter(|row| row.id < frame.origin) {
            rows.insert(row.id, row.clone());
        }
        trim_history_cache(rows);
    }

    fn apply_history_rows(&mut self, payload: &[u8]) -> io::Result<()> {
        let Some(rows) = crate::row_state::decode_history_rows(payload) else {
            return Err(invalid_frame("invalid history row response"));
        };
        let Some((buffer, epoch, requested_start, requested_count, request_id)) =
            self.history_fetch_pending
        else {
            return Ok(());
        };
        if rows.request_id != request_id || rows.epoch < epoch {
            return Ok(());
        }
        self.history_fetch_pending = None;
        self.history_fetch_sent = false;
        if rows.buffer != buffer || rows.epoch != epoch {
            self.history_prefetch_ranges.clear();
            self.abandon_history_prediction_fetch();
            return Ok(());
        }
        let Some(frame) = self.row_screens.get(&buffer) else {
            self.history_prefetch_ranges.clear();
            self.abandon_history_prediction_fetch();
            return Ok(());
        };
        if frame.epoch != epoch || frame.cols != rows.cols || frame.alternate {
            self.history_prefetch_ranges.clear();
            self.abandon_history_prediction_fetch();
            return Ok(());
        }
        let current_origin = frame.origin;
        let requested_end = requested_start.saturating_add(requested_count as u64);
        let received_end = rows.start.saturating_add(rows.rows.len() as u64);
        if rows.start < requested_start || received_end > requested_end {
            self.history_prefetch_ranges.clear();
            return Err(invalid_frame(
                "history row response outside requested range",
            ));
        }
        if rows
            .rows
            .iter()
            .enumerate()
            .any(|(offset, row)| rows.start.saturating_add(offset as u64) != row.id)
        {
            self.history_prefetch_ranges.clear();
            return Err(invalid_frame("history row identities do not match range"));
        }
        if let Some(cache) = self.history_cache.get_mut(&buffer) {
            cache.retain(|id, _| *id >= rows.available_start && *id < current_origin);
        }
        if rows.available_start > requested_start
            || rows.rows.is_empty()
            || rows.start > requested_start
        {
            self.log_history_unavailable(buffer, epoch, "server_history_unavailable");
            if let Some(prediction) = self.pending_cursor_predictions.back() {
                self.record_cursor_prediction_barrier(prediction.sequence);
            }
            self.cancel_history_fetch();
            return Ok(());
        }
        let received_start = rows.start;
        let received_count = rows.rows.len();
        let cache = self.history_cache.entry(buffer).or_default();
        for row in rows.rows {
            if row.id < current_origin {
                cache.insert(row.id, row);
            }
        }
        trim_history_cache(cache);
        let received_end = received_start.saturating_add(received_count as u64);
        let retained_response = self
            .history_cache
            .get(&buffer)
            .is_some_and(|cache| (received_start..received_end).all(|id| cache.contains_key(&id)));
        if !retained_response {
            self.history_prefetch_ranges.clear();
            if let Some(sequence) = self.pending_prediction_sequence() {
                self.log_history_unavailable(buffer, epoch, "history_cache_evicted");
                self.record_cursor_prediction_barrier(sequence);
            }
            return Ok(());
        }
        if received_end > received_start
            && received_end < requested_end
            && received_end < current_origin
        {
            self.queue_history_fetch(
                buffer,
                epoch,
                received_end,
                (requested_end - received_end) as usize,
            );
        }
        self.advance_history_prefetch();
        if !self.pending_cursor_predictions.is_empty() && self.cursor_prediction_context_matches() {
            self.rebuild_cursor_overlay();
        }
        Ok(())
    }
    fn abandon_history_prediction_fetch(&mut self) {
        if let Some(prediction) = self.pending_cursor_predictions.back() {
            self.record_cursor_prediction_barrier(prediction.sequence);
        }
    }

    pub(crate) fn cancel_history_fetch(&mut self) {
        self.history_fetch_pending = None;
        self.history_fetch_sent = false;
        self.history_prefetch_ranges.clear();
    }
    pub(crate) fn restart_history_fetch_after_checkpoint(&mut self) {
        let Some((buffer, epoch, start, count, _)) = self.history_fetch_pending else {
            return;
        };
        let identity_matches = self.row_screens.get(&buffer).is_some_and(|frame| {
            frame.epoch == epoch
                && !frame.alternate
                && self
                    .history_cache_epochs
                    .get(&buffer)
                    .is_some_and(|identity| *identity == (epoch, frame.rows, frame.cols, false))
        });
        let Some(end) = start.checked_add(count as u64) else {
            self.cancel_history_fetch();
            return;
        };
        let cache = self.history_cache.get(&buffer);
        let Some(first_missing) =
            (start..end).find(|row| !cache.is_some_and(|cache| cache.contains_key(row)))
        else {
            self.cancel_history_fetch();
            return;
        };
        if !identity_matches {
            self.cancel_history_fetch();
            return;
        }
        let missing_count = (first_missing..end)
            .take_while(|row| !cache.is_some_and(|cache| cache.contains_key(row)))
            .count();
        if missing_count == 0 {
            self.cancel_history_fetch();
            return;
        }
        self.queue_history_fetch(buffer, epoch, first_missing, missing_count);
    }

    fn apply_observed_history(&mut self, payload: &[u8]) -> io::Result<()> {
        let Some(observed) = crate::row_state::decode_observed_history(payload) else {
            return Err(invalid_frame("invalid observed history rows"));
        };
        let Some(frame) = self.row_screens.get(&observed.buffer) else {
            return Ok(());
        };
        if frame.epoch != observed.epoch || frame.cols != observed.cols || frame.alternate {
            return Ok(());
        }
        let cache = self.history_cache.entry(observed.buffer).or_default();
        cache.retain(|id, _| *id < observed.start || *id >= observed.end);
        for row in observed.rows {
            cache.insert(row.id, row);
        }
        trim_history_cache(cache);
        Ok(())
    }

    fn request_history_for_active(&mut self, target_row: Option<usize>, searching: bool) {
        let Some(target_row) = target_row else {
            return;
        };
        let Some(buffer) = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.active_buffer)
        else {
            return;
        };
        let Some(view) = self.vim.get(&buffer) else {
            return;
        };
        let Some(distance) = view
            .history_len
            .checked_sub(target_row)
            .and_then(|distance| u64::try_from(distance).ok())
        else {
            return;
        };
        let Some(frame) = self.row_screens.get(&buffer).cloned() else {
            return;
        };
        let Some(target_id) = frame.origin.checked_sub(distance) else {
            return;
        };
        if searching {
            self.history_prefetch_ranges.clear();
            self.request_history_range(buffer, &frame, target_id, HISTORY_FETCH_ROWS);
        } else {
            self.request_history_before(buffer, &frame, target_id);
        }
    }

    fn request_history_range(
        &mut self,
        buffer: u64,
        frame: &crate::row_state::RowFrame,
        start: u64,
        count: usize,
    ) {
        if !self.history_rows_supported
            || self.history_fetch_pending.is_some()
            || frame.alternate
            || frame.origin == 0
            || start >= frame.origin
            || count == 0
        {
            return;
        }
        let end = start.saturating_add(count as u64).min(frame.origin);
        let cache = self.history_cache.get(&buffer);
        let Some(missing_start) =
            (start..end).find(|row| !cache.is_some_and(|cache| cache.contains_key(row)))
        else {
            return;
        };
        let missing_end = (missing_start..end)
            .take_while(|row| !cache.is_some_and(|cache| cache.contains_key(row)))
            .last()
            .map_or(missing_start, |row| row.saturating_add(1));
        self.queue_history_fetch(
            buffer,
            frame.epoch,
            missing_start,
            (missing_end - missing_start) as usize,
        );
    }

    #[cfg(test)]
    pub(crate) fn test_row_screen(&self, buffer: u64) -> Option<&crate::row_state::RowFrame> {
        self.row_screens.get(&buffer)
    }
    #[cfg(test)]
    pub(crate) fn test_has_legacy_parser(&self, buffer: u64) -> bool {
        self.parsers.contains_key(&buffer)
    }
    pub(crate) fn apply_frame(&mut self, kind: u8, payload: &[u8]) -> io::Result<()> {
        match kind {
            crate::server::VIM_MATCH_TABLE => {
                if payload.len() < 16 {
                    return Err(invalid_frame("short Vim match table"));
                }
                let buffer = read_u64(payload, 0);
                let generation = read_u64(payload, 8);
                let matches = serde_json::from_slice(&payload[16..])
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                self.vim_match_tables.insert(buffer, (generation, matches));
            }
            BUFFER_SNAPSHOT => {
                self.safe_output = None;
                self.rendered.clear();
                if payload.len() < 12 {
                    return Err(invalid_frame("short buffer snapshot"));
                }
                let rows = read_u16(payload, 8);
                let cols = read_u16(payload, 10);
                let rows = std::num::NonZeroU16::new(rows)
                    .ok_or_else(|| invalid_frame("zero-sized buffer snapshot"))?;
                let cols = std::num::NonZeroU16::new(cols)
                    .ok_or_else(|| invalid_frame("zero-sized buffer snapshot"))?;
                let buffer = read_u64(payload, 0);
                if self.row_screens.contains_key(&buffer) {
                    return Err(invalid_frame("legacy snapshot after row checkpoint"));
                }
                let mut parser = Parser::new(rows, cols, 0);
                parser.process(&payload[12..]);
                self.parsers.insert(buffer, parser);
                self.initial_checkpoints.remove(&buffer);
                self.vim_continuations.remove(&buffer);
                self.row_screens.remove(&buffer);
            }
            BUFFER_OUTPUT => {
                if payload.len() < 8 {
                    return Err(invalid_frame("short buffer output"));
                }
                let buffer = read_u64(payload, 0);
                let bytes = &payload[8..];
                if self.row_screens.contains_key(&buffer) {
                    return Err(invalid_frame("raw output after row checkpoint"));
                }
                self.initial_checkpoints.remove(&buffer);
                let parser = self
                    .parsers
                    .get_mut(&buffer)
                    .ok_or_else(|| invalid_frame("buffer output before snapshot"))?;
                self.safe_output = (!bytes.is_empty()
                    && bytes.iter().all(|byte| (0x20..=0x7e).contains(byte)))
                .then_some(buffer);
                parser.process(bytes);
            }
            VIM_CURSOR_STATE => {
                self.safe_output = None;
                self.rendered.clear();
                if payload.len() != 18 {
                    return Err(invalid_frame("invalid Vim cursor delta"));
                }
                let buffer = read_u64(payload, 0);
                let row = usize::try_from(u64::from_be_bytes(payload[8..16].try_into().unwrap()))
                    .map_err(|_| invalid_frame("Vim cursor row is too large"))?;
                let col = read_u16(payload, 16);
                let view = self
                    .vim
                    .get_mut(&buffer)
                    .ok_or_else(|| invalid_frame("Vim cursor delta before state"))?;
                view.cursor_row = row;
                view.cursor_col = col;
            }
            crate::server::HISTORY_SNAPSHOT => {
                self.safe_output = None;
                self.rendered.clear();
                if payload.len() < 16 {
                    return Err(invalid_frame("short history snapshot"));
                }
                let buffer = read_u64(payload, 0);
                let rows = std::num::NonZeroU16::new(read_u16(payload, 8))
                    .ok_or_else(|| invalid_frame("zero-sized history snapshot"))?;
                let cols = std::num::NonZeroU16::new(read_u16(payload, 10))
                    .ok_or_else(|| invalid_frame("zero-sized history snapshot"))?;
                let offset = u32::from_be_bytes(payload[12..16].try_into().unwrap());
                let continuation = offset & (1 << 31) != 0;
                let offset = offset & !(1 << 31);
                if offset != 0 {
                    let identity_matches = self
                        .initial_checkpoints
                        .get(&buffer)
                        .and_then(|checkpoint| checkpoint.row_screen_identity)
                        .is_some_and(|(epoch, checkpoint_rows, checkpoint_cols)| {
                            checkpoint_rows == rows.get()
                                && checkpoint_cols == cols.get()
                                && self.row_screens.get(&buffer).is_some_and(|frame| {
                                    frame.epoch == epoch
                                        && frame.rows == checkpoint_rows
                                        && frame.cols == checkpoint_cols
                                        && self.vim.get(&buffer).is_some_and(|view| {
                                            self.initial_checkpoints.get(&buffer).is_some_and(
                                                |checkpoint| {
                                                    checkpoint.screen_range
                                                        == (view.screen_start, view.screen_end)
                                                },
                                            )
                                        })
                                })
                        });
                    if !identity_matches {
                        self.initial_checkpoints.remove(&buffer);
                    }
                }
                if continuation {
                    let parser = self
                        .history_parsers
                        .get_mut(&buffer)
                        .ok_or_else(|| invalid_frame("history continuation before snapshot"))?;
                    if parser.screen().size() != (rows, cols) {
                        return Err(invalid_frame("history continuation size changed"));
                    }
                    parser.process(&payload[16..]);
                } else if offset == 0 {
                    self.history_parsers.remove(&buffer);
                    self.history_offsets.remove(&buffer);
                } else {
                    let mut parser = Parser::new(rows, cols, 0);
                    parser.process(&payload[16..]);
                    self.history_parsers.insert(buffer, parser);
                    self.history_offsets.insert(buffer, offset as usize);
                }
            }
            crate::server::ROW_CHECKPOINT | crate::server::ROW_UPDATE => {
                self.safe_output = None;
                self.rendered.clear();
                let Some(part) = crate::row_state::RowFramePart::decode(payload) else {
                    self.clear_pending_row_frames();
                    return Err(invalid_frame("invalid row frame envelope"));
                };
                if let Some(frame) = self.stage_row_frame(kind, part)? {
                    self.apply_row_frame(kind, frame)?;
                }
            }
            crate::server::ROW_HISTORY_RESPONSE => self.apply_history_rows(payload)?,
            crate::server::ROW_HISTORY_OBSERVED => self.apply_observed_history(payload)?,
            VIM_STATE | crate::server::INITIAL_CHECKPOINT => {
                let raw: serde_json::Value = serde_json::from_slice(payload)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                let generation = raw
                    .get("match_generation")
                    .and_then(serde_json::Value::as_u64);
                let mut view: VimView = serde_json::from_value(raw)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                let full_matches = if let Some(generation) = generation {
                    let Some((cached_generation, matches)) =
                        self.vim_match_tables.get(&view.buffer)
                    else {
                        return Err(invalid_frame("Vim state references a missing match table"));
                    };
                    if *cached_generation != generation {
                        return Err(invalid_frame("Vim state references a stale match table"));
                    }
                    Some(matches.clone())
                } else {
                    None
                };
                if !self.continuation_version_supported {
                    view.continuation_version = None;
                }
                if kind == crate::server::INITIAL_CHECKPOINT
                    && !matches!(view.checkpoint_version, Some(1 | 2))
                {
                    return Err(invalid_frame("unsupported initial checkpoint version"));
                }
                if kind == crate::server::INITIAL_CHECKPOINT {
                    self.initial_checkpoints.insert(
                        view.buffer,
                        InitialCheckpoint {
                            version: view.checkpoint_version.unwrap(),
                            mode: view.mode.clone(),
                            cursor_row: view.cursor_row,
                            cursor_col: view.cursor_col,
                            continuation_eligible: view.continuation_eligible,
                            continuation_version: view.continuation_version,
                            server_retained_history_range: (
                                view.server_retained_history_start,
                                view.server_retained_history_end,
                            ),
                            row_screen_identity: self
                                .row_screens
                                .get(&view.buffer)
                                .map(|frame| (frame.epoch, frame.rows, frame.cols)),
                            screen_range: (view.screen_start, view.screen_end),
                        },
                    );
                }
                if kind == VIM_STATE
                    && let Some(checkpoint) = self.initial_checkpoints.get(&view.buffer)
                {
                    view.checkpoint_version = Some(checkpoint.version);
                    view.continuation_version = checkpoint.continuation_version;
                    view.continuation_eligible = checkpoint.continuation_eligible;
                    view.server_retained_history_start = checkpoint.server_retained_history_range.0;
                    view.server_retained_history_end = checkpoint.server_retained_history_range.1;
                    view.screen_start = checkpoint.screen_range.0;
                    view.screen_end = checkpoint.screen_range.1;
                }
                if let Some(matches) = full_matches {
                    let rows = self
                        .row_screens
                        .get(&view.buffer)
                        .map(|frame| usize::from(frame.rows))
                        .or_else(|| {
                            self.parsers
                                .get(&view.buffer)
                                .map(|parser| usize::from(parser.screen().size().0.get()))
                        })
                        .unwrap_or_else(|| view.screen_end.saturating_sub(view.screen_start))
                        .max(1);
                    let top = view.history_len.saturating_sub(view.scrollback);
                    let bottom = top.saturating_add(rows);
                    view.matches = matches
                        .into_iter()
                        .filter(|positions| {
                            !positions.is_empty()
                                && positions
                                    .iter()
                                    .all(|(row, _)| *row >= top && *row < bottom)
                        })
                        .collect();
                    view.active_match = view.matches.iter().position(|positions| {
                        positions.first() == Some(&(view.cursor_row, view.cursor_col))
                    });
                }
                let preserve = self.vim.get(&view.buffer).is_some_and(|previous| {
                    incremental_view(previous)
                        && incremental_view(&view)
                        && previous.history_len == view.history_len
                        && previous.scrollback == view.scrollback
                });
                if !preserve {
                    self.safe_output = None;
                    self.rendered.clear();
                }
                self.vim_continuations.remove(&view.buffer);
                self.operator_sync_pending.insert(view.buffer);
                self.vim.insert(view.buffer, view);
            }
            _ => return Err(invalid_frame("invalid renderer frame")),
        }
        Ok(())
    }
    pub(crate) fn clear_pending_row_frames(&mut self) {
        self.pending_row_frames.clear();
        self.pending_row_bytes = 0;
    }
    pub(crate) fn finish_row_frames(&mut self) -> io::Result<()> {
        if self.pending_row_frames.is_empty() {
            Ok(())
        } else {
            self.clear_pending_row_frames();
            Err(invalid_frame("incomplete row frame at event boundary"))
        }
    }
    pub(crate) fn validate_match_frames(&self, frames: &[(u8, Vec<u8>)]) -> io::Result<()> {
        let mut tables = HashMap::new();
        for (kind, payload) in frames {
            if *kind != crate::server::VIM_MATCH_TABLE {
                continue;
            }
            if payload.len() < 16 {
                return Err(invalid_frame("short Vim match table"));
            }
            let buffer = read_u64(payload, 0);
            let generation = read_u64(payload, 8);
            let matches: Vec<Vec<(usize, u16)>> = serde_json::from_slice(&payload[16..])
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            if let Some(previous) = tables.insert(buffer, (generation, matches.clone()))
                && previous != (generation, matches)
            {
                return Err(invalid_frame("conflicting Vim match tables in event"));
            }
        }
        let matches_generation = |buffer, generation| {
            tables.get(&buffer).map(|(cached, _)| *cached).or_else(|| {
                self.vim_match_tables
                    .get(&buffer)
                    .map(|(cached, _)| *cached)
            }) == Some(generation)
        };
        for (kind, payload) in frames {
            let (buffer, generation) =
                if *kind == VIM_STATE || *kind == crate::server::INITIAL_CHECKPOINT {
                    let value: serde_json::Value = serde_json::from_slice(payload)
                        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                    let Some(generation) = value
                        .get("match_generation")
                        .and_then(serde_json::Value::as_u64)
                    else {
                        continue;
                    };
                    let buffer = value
                        .get("buffer")
                        .and_then(serde_json::Value::as_u64)
                        .ok_or_else(|| invalid_frame("Vim state has no buffer"))?;
                    (buffer, generation)
                } else if *kind == crate::server::VIM_CONTINUATION {
                    if payload.len() < 8 {
                        return Err(invalid_frame("short Vim continuation"));
                    }
                    let value: serde_json::Value = serde_json::from_slice(&payload[8..])
                        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                    let Some(generation) = value
                        .get("match_generation")
                        .and_then(serde_json::Value::as_u64)
                    else {
                        continue;
                    };
                    (read_u64(payload, 0), generation)
                } else {
                    continue;
                };
            if !matches_generation(buffer, generation) {
                return Err(invalid_frame("Vim state references a missing match table"));
            }
        }
        Ok(())
    }

    pub(crate) fn validate_row_parts(&self, frames: &[(u8, Vec<u8>)]) -> io::Result<()> {
        struct Baseline {
            epoch: u64,
            origin: u64,
            rows: u16,
            cols: u16,
            alternate: bool,
            ids: Vec<u64>,
        }
        let mut assembler = Self::default();
        let mut baselines: HashMap<u64, Baseline> = self
            .row_screens
            .iter()
            .map(|(&buffer, frame)| {
                (
                    buffer,
                    Baseline {
                        epoch: frame.epoch,
                        rows: frame.rows,
                        cols: frame.cols,
                        origin: frame.origin,
                        alternate: frame.alternate,
                        ids: frame.cells.iter().map(|row| row.id).collect(),
                    },
                )
            })
            .collect();
        for (kind, payload) in frames {
            if *kind == crate::server::WINDOW_STATE {
                let snapshot = crate::client::decode_layout(payload)?;
                baselines.retain(|buffer, _| snapshot.buffers.contains(buffer));
                continue;
            }
            if !matches!(
                *kind,
                crate::server::ROW_CHECKPOINT | crate::server::ROW_UPDATE
            ) {
                continue;
            }
            let Some(part) = crate::row_state::RowFramePart::decode(payload) else {
                assembler.clear_pending_row_frames();
                return Err(invalid_frame("invalid row frame envelope"));
            };
            let Some(frame) = assembler.stage_row_frame(*kind, part)? else {
                continue;
            };
            let checkpoint = *kind == crate::server::ROW_CHECKPOINT;
            if frame.checkpoint != checkpoint
                || frame.rows == 0
                || frame.cols == 0
                || frame.cursor_row >= frame.rows
                || frame.cursor_col > frame.cols
                || frame
                    .origin
                    .checked_add(u64::from(frame.rows) - 1)
                    .is_none()
            {
                return Err(invalid_frame("invalid complete row frame"));
            }
            if checkpoint {
                if frame.cells.len() != usize::from(frame.rows)
                    || frame.cells.iter().enumerate().any(|(index, row)| {
                        usize::from(row.index) != index
                            || frame.origin.checked_add(index as u64) != Some(row.id)
                            || row.start_col != 0
                            || row.cells.len() != usize::from(frame.cols)
                    })
                {
                    return Err(invalid_frame("incomplete row checkpoint"));
                }
                let ids: Vec<_> = frame.cells.iter().map(|row| row.id).collect();
                if ids.iter().copied().collect::<HashSet<_>>().len() != ids.len() {
                    return Err(invalid_frame("duplicate row identity"));
                }
                baselines.insert(
                    frame.buffer,
                    Baseline {
                        epoch: frame.epoch,
                        rows: frame.rows,
                        cols: frame.cols,
                        alternate: frame.alternate,
                        ids,
                        origin: frame.origin,
                    },
                );
                continue;
            }
            let Some(baseline) = baselines.get_mut(&frame.buffer) else {
                return Err(invalid_frame("row update before checkpoint"));
            };
            if baseline.epoch != frame.epoch
                || baseline.rows != frame.rows
                || baseline.cols != frame.cols
                || baseline.alternate != frame.alternate
                || frame.origin < baseline.origin
            {
                return Err(invalid_frame("row update does not match checkpoint"));
            }
            let origin_shift = frame.origin - baseline.origin;
            let mut intervals: Vec<_> = frame
                .cells
                .iter()
                .map(|row| {
                    (
                        row.index,
                        row.start_col,
                        usize::from(row.start_col) + row.cells.len(),
                        row.id,
                        row.wrapped,
                        row.cells.is_empty(),
                    )
                })
                .collect();
            if intervals.iter().any(|(index, _, end, id, _, _)| {
                *index >= frame.rows
                    || *end > usize::from(frame.cols)
                    || frame.origin.checked_add(u64::from(*index)) != Some(*id)
            }) {
                return Err(invalid_frame("invalid row update identity or range"));
            }
            if origin_shift > 0 {
                for index in 0..frame.rows {
                    let id = frame.origin + u64::from(index);
                    let old_index = id
                        .checked_sub(baseline.origin)
                        .and_then(|offset| usize::try_from(offset).ok());
                    let existed =
                        old_index.and_then(|offset| baseline.ids.get(offset)) == Some(&id);
                    if !existed {
                        let mut updates = frame.cells.iter().filter(|row| row.index == index);
                        let row = updates.next().filter(|row| {
                            updates.next().is_none()
                                && row.id == id
                                && row.start_col == 0
                                && row.cells.len() == usize::from(frame.cols)
                        });
                        if row.is_none() {
                            return Err(invalid_frame("scroll delta omits a new row"));
                        }
                    }
                }
            }
            intervals.sort_unstable_by_key(|(index, start, _, _, _, _)| (*index, *start));
            let mut last: Option<(u16, usize, bool, bool)> = None;
            for (index, start, end, _, wrapped, empty) in intervals {
                if let Some((previous_index, previous_end, previous_empty, previous_wrapped)) = last
                {
                    if previous_index == index
                        && (usize::from(start) < previous_end
                            || (empty && previous_empty)
                            || (empty && previous_end > 0)
                            || (previous_empty && end > usize::from(start))
                            || previous_wrapped != wrapped)
                    {
                        return Err(invalid_frame(
                            "overlapping or inconsistent row update ranges",
                        ));
                    }
                }
                last = Some((index, end, empty, wrapped));
            }
            if origin_shift > 0 {
                baseline.origin = frame.origin;
                baseline.ids = (0..frame.rows)
                    .map(|index| frame.origin + u64::from(index))
                    .collect();
            }
        }
        assembler.finish_row_frames()
    }
    fn stage_row_frame(
        &mut self,
        kind: u8,
        part: crate::row_state::RowFramePart,
    ) -> io::Result<Option<crate::row_state::RowFrame>> {
        use crate::row_state::{MAX_ROW_FRAME_BYTES, ROW_FRAME_PART_BYTES};
        let key = (kind, part.buffer, part.epoch);
        let max_parts = MAX_ROW_FRAME_BYTES.div_ceil(ROW_FRAME_PART_BYTES);
        if part.parts == 0
            || usize::try_from(part.parts).unwrap_or(usize::MAX) > max_parts
            || part.part >= part.parts
            || part.data.is_empty()
            || part.data.len() > ROW_FRAME_PART_BYTES
            || (part.part + 1 < part.parts && part.data.len() != ROW_FRAME_PART_BYTES)
        {
            self.remove_pending_row_frame(&key);
            return Err(invalid_frame("invalid row frame part"));
        }
        if part.part == 0 {
            if !self.pending_row_frames.is_empty() {
                self.clear_pending_row_frames();
                return Err(invalid_frame("duplicate or interleaved row frame stream"));
            }
            self.pending_row_frames.insert(
                key,
                PendingRowFrame {
                    parts: (0..part.parts).map(|_| None).collect(),
                    total_bytes: 0,
                },
            );
        }
        let Some(pending) = self.pending_row_frames.get(&key) else {
            self.clear_pending_row_frames();
            return Err(invalid_frame("row frame continuation before first part"));
        };
        let part_index = usize::try_from(part.part).unwrap();
        let total_bytes = self.pending_row_bytes.checked_add(part.data.len());
        if pending.parts.len() != usize::try_from(part.parts).unwrap_or(usize::MAX)
            || pending.parts[part_index].is_some()
            || total_bytes.map_or(true, |total| total > MAX_ROW_FRAME_BYTES)
        {
            self.remove_pending_row_frame(&key);
            return Err(invalid_frame("duplicate or oversized row frame part"));
        }
        let pending = self.pending_row_frames.get_mut(&key).unwrap();
        pending.total_bytes += part.data.len();
        self.pending_row_bytes = total_bytes.unwrap();
        pending.parts[part_index] = Some(part.data);
        if pending.parts.iter().any(Option::is_none) {
            return Ok(None);
        }
        let pending = self.pending_row_frames.remove(&key).unwrap();
        self.pending_row_bytes -= pending.total_bytes;
        let mut bytes = Vec::with_capacity(pending.total_bytes);
        for chunk in pending.parts.into_iter().flatten() {
            bytes.extend_from_slice(&chunk);
        }
        let Some(frame) = crate::row_state::decode_row_frame(&bytes) else {
            self.clear_pending_row_frames();
            return Err(invalid_frame("invalid compact row frame"));
        };
        if frame.buffer != part.buffer || frame.epoch != part.epoch {
            return Err(invalid_frame("row frame envelope identity mismatch"));
        }
        Ok(Some(frame))
    }
    fn remove_pending_row_frame(&mut self, key: &(u8, u64, u64)) {
        if let Some(pending) = self.pending_row_frames.remove(key) {
            self.pending_row_bytes = self.pending_row_bytes.saturating_sub(pending.total_bytes);
        }
    }
    fn apply_row_frame(
        &mut self,
        kind: u8,
        mut frame: crate::row_state::RowFrame,
    ) -> io::Result<()> {
        if frame.rows == 0
            || frame.cols == 0
            || frame.cursor_row >= frame.rows
            || frame.cursor_col > frame.cols
            || frame
                .origin
                .checked_add(u64::from(frame.rows) - 1)
                .is_none()
            || frame.cells.iter().any(|row| {
                row.index >= frame.rows
                    || usize::from(row.start_col) + row.cells.len() > usize::from(frame.cols)
                    || frame.origin.checked_add(u64::from(row.index)) != Some(row.id)
            })
        {
            return Err(invalid_frame("invalid row checkpoint dimensions"));
        }
        let checkpoint = kind == crate::server::ROW_CHECKPOINT;
        if frame.checkpoint != checkpoint {
            return Err(invalid_frame("row frame kind does not match payload"));
        }
        let buffer = frame.buffer;
        if checkpoint {
            if frame.cells.len() != usize::from(frame.rows)
                || frame.cells.iter().enumerate().any(|(index, row)| {
                    usize::from(row.index) != index
                        || row.start_col != 0
                        || row.cells.len() != usize::from(frame.cols)
                })
            {
                return Err(invalid_frame("incomplete row checkpoint"));
            }
            let mut ids = HashSet::new();
            if frame.cells.iter().any(|row| !ids.insert(row.id)) {
                return Err(invalid_frame("duplicate row identity"));
            }
            let same_history = !frame.alternate
                && self
                    .history_cache_epochs
                    .get(&buffer)
                    .is_some_and(|identity| {
                        *identity == (frame.epoch, frame.rows, frame.cols, false)
                    });
            if !same_history {
                self.history_cache.remove(&buffer);
                self.history_cache_epochs.remove(&buffer);
                if self
                    .history_fetch_pending
                    .is_some_and(|(pending_buffer, _, _, _, _)| pending_buffer == buffer)
                {
                    self.cancel_history_fetch();
                }
            } else if self
                .history_fetch_pending
                .is_some_and(|(pending_buffer, epoch, _, _, _)| {
                    pending_buffer == buffer && epoch != frame.epoch
                })
            {
                self.cancel_history_fetch();
            }
            if same_history {
                if let Some(previous) = self.row_screens.get(&buffer).filter(|previous| {
                    previous.epoch == frame.epoch
                        && previous.rows == frame.rows
                        && previous.cols == frame.cols
                        && !previous.alternate
                }) {
                    let old_live_start = previous.origin;
                    let old_live_end = old_live_start.saturating_add(u64::from(previous.rows) - 1);
                    if let Some(cache) = self.history_cache.get_mut(&buffer) {
                        cache.retain(|id, _| *id < old_live_start || *id > old_live_end);
                    }
                }
            }
            self.parsers.remove(&buffer);
            self.row_screens.insert(buffer, frame);
        } else {
            let current = self
                .row_screens
                .get_mut(&buffer)
                .ok_or_else(|| invalid_frame("row update before checkpoint"))?;
            if current.epoch != frame.epoch
                || current.rows != frame.rows
                || current.cols != frame.cols
                || current.alternate != frame.alternate
                || frame.origin < current.origin
            {
                return Err(invalid_frame("row update does not match checkpoint"));
            }
            let origin_shift = frame.origin - current.origin;
            let mut row_wrapped = HashMap::new();
            if frame.cells.iter().any(|row| {
                row_wrapped
                    .insert(row.index, row.wrapped)
                    .is_some_and(|previous| previous != row.wrapped)
            }) {
                return Err(invalid_frame("inconsistent row wrap metadata"));
            }
            let mut intervals: Vec<_> = frame
                .cells
                .iter()
                .map(|row| {
                    (
                        row.index,
                        row.start_col,
                        usize::from(row.start_col) + row.cells.len(),
                        row.id,
                        row.cells.is_empty(),
                    )
                })
                .collect();
            if intervals.iter().any(|(index, _, end, id, _)| {
                *end > usize::from(frame.cols)
                    || frame.origin.checked_add(u64::from(*index)) != Some(*id)
            }) {
                return Err(invalid_frame("invalid row update identity or range"));
            }
            intervals.sort_unstable_by_key(|(index, start, _, _, _)| (*index, *start));
            let mut last: Option<(u16, usize, bool)> = None;
            for (index, start, end, _, empty) in intervals {
                if let Some((previous_index, previous_end, previous_empty)) = last {
                    if previous_index == index
                        && (usize::from(start) < previous_end
                            || (empty && previous_empty)
                            || (empty && previous_end > 0)
                            || (previous_empty && end > usize::from(start)))
                    {
                        return Err(invalid_frame("overlapping row update ranges"));
                    }
                }
                last = Some((index, end, empty));
            }
            if origin_shift > 0 {
                let mut shifted = Vec::with_capacity(usize::from(frame.rows));
                for index in 0..frame.rows {
                    let id = frame
                        .origin
                        .checked_add(u64::from(index))
                        .ok_or_else(|| invalid_frame("row origin overflow"))?;
                    let old = id
                        .checked_sub(current.origin)
                        .and_then(|old_index| usize::try_from(old_index).ok())
                        .and_then(|old_index| current.cells.get(old_index))
                        .filter(|row| row.id == id);
                    if let Some(old) = old {
                        let mut row = old.clone();
                        row.index = index;
                        shifted.push(row);
                    } else {
                        let mut updates = frame.cells.iter().filter(|row| row.index == index);
                        let row = updates
                            .next()
                            .filter(|row| {
                                updates.next().is_none()
                                    && row.id == id
                                    && row.start_col == 0
                                    && row.cells.len() == usize::from(frame.cols)
                            })
                            .ok_or_else(|| invalid_frame("scroll delta omits a new row"))?;
                        shifted.push(row.clone());
                    }
                }
                current.origin = frame.origin;
                current.cells = shifted;
            }
            for row in frame.cells.drain(..) {
                let index = usize::from(row.index);
                let start = usize::from(row.start_col);
                let end = start + row.cells.len();
                let screen_row = &mut current.cells[index];
                screen_row.wrapped = row.wrapped;
                screen_row.cells[start..end].clone_from_slice(&row.cells);
            }
            current.cursor_row = frame.cursor_row;
            current.cursor_col = frame.cursor_col;
            current.cursor_visible = frame.cursor_visible;
            current.bracketed_paste = frame.bracketed_paste;
        }
        if let Some(current) = self.row_screens.get(&buffer).cloned() {
            self.remember_history_rows(&current);
        }
        Ok(())
    }
    pub(crate) fn set_layout(&mut self, snapshot: LayoutSnapshot) {
        let previous_active = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.active_buffer);
        let active_buffer = snapshot.active_buffer;
        self.safe_output = None;
        self.rendered.clear();
        self.parsers
            .retain(|buffer, _| snapshot.buffers.contains(buffer));
        self.history_parsers
            .retain(|buffer, _| snapshot.buffers.contains(buffer));
        self.history_offsets
            .retain(|buffer, _| snapshot.buffers.contains(buffer));
        self.vim
            .retain(|buffer, _| snapshot.buffers.contains(buffer));
        self.vim_continuations
            .retain(|buffer, _| snapshot.buffers.contains(buffer));
        self.vim_match_tables
            .retain(|buffer, _| snapshot.buffers.contains(buffer));
        self.row_screens
            .retain(|buffer, _| snapshot.buffers.contains(buffer));
        self.pending_row_frames
            .retain(|(_, buffer, _), _| snapshot.buffers.contains(buffer));
        self.history_cache
            .retain(|buffer, _| snapshot.buffers.contains(buffer));
        self.history_cache_epochs
            .retain(|buffer, _| snapshot.buffers.contains(buffer));
        if self
            .history_fetch_pending
            .is_some_and(|(buffer, _, _, _, _)| !snapshot.buffers.contains(&buffer))
        {
            self.history_fetch_pending = None;
            self.history_fetch_sent = false;
        }
        self.pending_row_bytes = self
            .pending_row_frames
            .values()
            .map(|pending| pending.total_bytes)
            .sum();
        self.initial_checkpoints
            .retain(|buffer, _| snapshot.buffers.contains(buffer));
        self.operator_sync_pending
            .retain(|buffer| snapshot.buffers.contains(buffer));
        self.snapshot = Some(snapshot);
        if previous_active != active_buffer
            && let Some(buffer) = active_buffer
            && self.vim.contains_key(&buffer)
        {
            self.operator_sync_pending.insert(buffer);
        }
    }

    pub(crate) fn active_buffer(&self) -> Option<(u64, String)> {
        let snapshot = self.snapshot.as_ref()?;
        let buffer = snapshot.active_buffer?;
        let name = snapshot
            .buffer_names
            .get(&buffer)
            .cloned()
            .unwrap_or_else(|| buffer.to_string());
        Some((buffer, name))
    }

    pub(crate) fn take_operator_pending(&mut self) -> Option<(Option<String>, bool)> {
        let buffer = self.snapshot.as_ref()?.active_buffer?;
        if !self.operator_sync_pending.remove(&buffer) {
            return None;
        }
        self.vim
            .get(&buffer)
            .map(|view| (view.operator_pending.clone(), view.operator_count_started))
    }

    pub(crate) fn input_context(&self) -> InputContext {
        let Some(view) = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.active_buffer)
            .and_then(|buffer| self.vim.get(&buffer))
        else {
            return InputContext::AppDisabled;
        };
        if view.app_control {
            return InputContext::AppDisabled;
        }
        if let Some((buffer, mode)) = self.predicted_mode.as_ref().filter(|(buffer, _)| {
            self.snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.active_buffer)
                == Some(*buffer)
        }) {
            return match mode {
                crate::vim::Mode::Insert => InputContext::Insert,
                crate::vim::Mode::Search => InputContext::Search,
                crate::vim::Mode::Visual(_) => InputContext::Visual,
                crate::vim::Mode::Normal => InputContext::Normal,
            };
        }
        if let Some(predicted) = self.predicted_visual.filter(|predicted| {
            self.snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.active_buffer)
                == Some(predicted.buffer)
        }) {
            if predicted.yank_pending {
                return InputContext::Insert;
            }
            return match predicted.mode {
                "normal" => InputContext::Normal,
                "visual" | "visual-line" | "visual-block" => InputContext::Visual,
                _ => InputContext::AppDisabled,
            };
        }
        match view.mode.as_str() {
            "insert" => InputContext::Insert,
            "normal" => InputContext::Normal,
            "visual" | "visual-line" | "visual-block" => InputContext::Visual,
            "search" => InputContext::Search,
            _ => InputContext::AppDisabled,
        }
    }
    pub(crate) fn input_context_scope(&self) -> Option<(u64, u64)> {
        let snapshot = self.snapshot.as_ref()?;
        Some((snapshot.active_buffer?, snapshot.focused_window))
    }
    pub(crate) fn has_buffer(&self, buffer: u64) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.buffers.contains(&buffer))
    }
    pub(crate) fn set_prompt(&mut self, prompt: Option<(String, usize)>) {
        self.safe_output = None;
        self.rendered.clear();
        self.prompt = prompt;
    }
    pub(crate) fn draw(&mut self, output: &mut impl Write, cols: u16, rows: u16) -> io::Result<()> {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return Ok(());
        };
        let bracketed_paste = snapshot.active_buffer.is_some_and(|buffer| {
            let showing_flash = self
                .vim
                .get(&buffer)
                .is_some_and(|view| view.yank_selection.is_some());
            let live_setting = self
                .row_screens
                .get(&buffer)
                .map(|frame| frame.bracketed_paste)
                .or_else(|| {
                    self.parsers
                        .get(&buffer)
                        .map(|parser| parser.screen().bracketed_paste())
                })
                .unwrap_or(false);
            bracketed_paste_enabled(
                self.prompt.is_some(),
                self.history_parsers.contains_key(&buffer),
                showing_flash,
                live_setting,
            )
        });
        if self.bracketed_paste != Some(bracketed_paste) {
            if bracketed_paste {
                queue!(output, crossterm::event::EnableBracketedPaste)?;
            } else {
                queue!(output, crossterm::event::DisableBracketedPaste)?;
            }
            self.bracketed_paste = Some(bracketed_paste);
        }
        let geometry = snapshot.geometry(cols, rows);
        let vim_colors = ResolvedVimColors::new(&self.config);
        queue!(output, Hide)?;
        let prediction_active = prediction_status_active(
            self.cursor_prediction_requested,
            self.cursor_prediction_ready,
            self.cursor_prediction_suspended,
            self.continuation_version_supported,
            self.cursor_prediction_context_matches(),
            snapshot.active_buffer.is_some_and(|buffer| {
                geometry
                    .windows
                    .iter()
                    .find(|placement| placement.buffer == buffer)
                    .is_some_and(|placement| {
                        self.cached_history_viewport_ready(buffer, placement.rect)
                    })
            }),
        );
        let mut status_width =
            prediction_status_width(cols, self.cursor_prediction_requested, prediction_active);
        if rows >= 3 {
            if let Some((prompt, _)) = self.prompt.as_ref() {
                status_width = prediction_prompt_status_width(
                    cols,
                    prompt,
                    self.cursor_prediction_requested,
                    prediction_active,
                );
                let prompt_cols = cols.saturating_sub(status_width);
                draw_header_line(output, prompt, prompt_cols, &self.config)?;
            } else if let Some(search) = self
                .predicted_search
                .as_ref()
                .filter(|search| snapshot.active_buffer == Some(search.buffer))
                .and_then(|search| search.prompt.as_ref())
            {
                let prefix = snapshot
                    .active_buffer
                    .and_then(|buffer| self.vim.get(&buffer))
                    .and_then(|view| view.prompt_direction.as_deref())
                    .map_or(
                        "/",
                        |direction| if direction == "backward" { "?" } else { "/" },
                    );
                let line = format!("{prefix}{search}");
                status_width = prediction_prompt_status_width(
                    cols,
                    &line,
                    self.cursor_prediction_requested,
                    prediction_active,
                );
                let prompt_cols = cols.saturating_sub(status_width);
                draw_search_prompt_line(output, &line, prompt_cols, &self.config, vim_colors)?;
            } else if let Some(prompt) = snapshot
                .active_buffer
                .filter(|buffer| {
                    !self
                        .predicted_search
                        .as_ref()
                        .is_some_and(|search| search.buffer == *buffer && search.prompt.is_none())
                })
                .and_then(|buffer| self.vim.get(&buffer))
                .and_then(|view| view.prompt.as_ref())
            {
                let line = format!("/{prompt}");
                status_width = prediction_prompt_status_width(
                    cols,
                    &line,
                    self.cursor_prediction_requested,
                    prediction_active,
                );
                let prompt_cols = cols.saturating_sub(status_width);
                draw_search_prompt_line(output, &line, prompt_cols, &self.config, vim_colors)?;
            } else {
                let buffer_cols = cols.saturating_sub(status_width);
                draw_buffer_line(output, snapshot, buffer_cols, &geometry, &self.config)?;
            }
            if status_width > 0 {
                draw_prediction_status(
                    output,
                    cols,
                    self.cursor_prediction_requested,
                    prediction_active,
                    &self.config,
                )?;
            }
        }
        let can_cache = self.prompt.is_none()
            && rows >= 3
            && geometry.windows.iter().all(|placement| {
                !self.history_parsers.contains_key(&placement.buffer)
                    && !self.row_screens.contains_key(&placement.buffer)
                    && self
                        .vim
                        .get(&placement.buffer)
                        .is_some_and(incremental_view)
                    && self
                        .parsers
                        .get(&placement.buffer)
                        .is_some_and(|parser| !parser.screen().alternate_screen())
            });
        let can_diff = can_cache && self.safe_output.is_some();
        let mut next_rendered = Vec::new();
        let mut old_rendered = std::mem::take(&mut self.rendered);
        for placement in &geometry.windows {
            let base_view = self.vim.get(&placement.buffer);
            let mut predicted_search_view = self
                .predicted_search
                .as_ref()
                .filter(|search| search.buffer == placement.buffer)
                .and_then(|_| base_view.cloned());
            if let (Some(view), Some(search)) = (
                predicted_search_view.as_mut(),
                self.predicted_search.as_ref(),
            ) {
                view.prompt = search.prompt.clone();
                view.matches = search.matches.clone();
                view.active_match = search.active_match;
                view.cursor_row = search.cursor.row;
                view.cursor_col = search.cursor.col;
                if let Some(predicted) = search.visual_selection {
                    let start = predicted.anchor.min(predicted.cursor);
                    let end = predicted.anchor.max(predicted.cursor);
                    view.selection_mode = Some(predicted.mode.into());
                    view.selection_anchor = Some((predicted.anchor.row, predicted.anchor.col));
                    view.selection = Some((start.row, start.col, end.row, end.col));
                }
            }
            let predicted_view = self
                .predicted_visual
                .filter(|predicted| predicted.buffer == placement.buffer)
                .and_then(|predicted| {
                    base_view.map(|view| {
                        let mut view = predicted_search_view.as_ref().unwrap_or(view).clone();
                        let start = predicted.anchor.min(predicted.cursor);
                        let end = predicted.anchor.max(predicted.cursor);
                        view.mode = if predicted.yank_pending {
                            "insert".into()
                        } else {
                            predicted.mode.into()
                        };
                        view.selection_mode = None;
                        view.selection = None;
                        if predicted.yank_pending {
                            view.yank_selection = Some((start.row, start.col, end.row, end.col));
                            view.yank_mode = Some(predicted.mode.into());
                        } else {
                            view.yank_selection = None;
                            view.yank_mode = None;
                            if matches!(predicted.mode, "visual" | "visual-line" | "visual-block") {
                                view.selection_mode = Some(predicted.mode.into());
                                view.selection = Some((start.row, start.col, end.row, end.col));
                            }
                        }
                        (view, predicted)
                    })
                });
            let clear_authoritative_selection = self.predicted_visual.is_none()
                && self.predicted_mode.is_some_and(|(buffer, mode)| {
                    buffer == placement.buffer && !matches!(mode, crate::vim::Mode::Visual(_))
                })
                && !self.predicted_search.as_ref().is_some_and(|search| {
                    search.buffer == placement.buffer && search.visual_selection.is_some()
                });
            let predicted_selection_clear_view = clear_authoritative_selection
                .then(|| {
                    base_view
                        .filter(|view| view.selection.is_some() || view.selection_mode.is_some())
                        .map(|view| {
                            let mut view = view.clone();
                            view.selection = None;
                            view.selection_anchor = None;
                            view.selection_mode = None;
                            view.yank_selection = None;
                            view.yank_mode = None;
                            view
                        })
                })
                .flatten();
            if clear_authoritative_selection {
                if let Some(view) = predicted_search_view.as_mut() {
                    view.selection = None;
                    view.selection_anchor = None;
                    view.selection_mode = None;
                    view.yank_selection = None;
                    view.yank_mode = None;
                }
            }
            let view = predicted_view
                .as_ref()
                .map(|(view, _)| view)
                .or(predicted_search_view.as_ref())
                .or(predicted_selection_clear_view.as_ref())
                .or(base_view);
            let predicted_live_cursor = self.predicted_mode.is_some_and(|(buffer, mode)| {
                buffer == placement.buffer
                    && mode == crate::vim::Mode::Insert
                    && !self.predicted_visual.is_some_and(|predicted| {
                        predicted.buffer == buffer && predicted.yank_pending
                    })
            }) || self.predicted_visual.is_some_and(|predicted| {
                predicted.buffer == placement.buffer && !predicted.yank_pending
            });
            let history_offset = if predicted_live_cursor {
                0
            } else {
                self.history_offsets
                    .get(&placement.buffer)
                    .copied()
                    .unwrap_or_else(|| view.map_or(0, |view| view.scrollback))
            };
            let absolute_top =
                view.map_or(0, |view| view.history_len.saturating_sub(history_offset));
            let row_frame_candidate = self.row_screens.get(&placement.buffer);
            let use_cached_row_history = self.cursor_prediction_requested
                && snapshot.active_buffer == Some(placement.buffer)
                && (self.cursor_prediction_context_matches()
                    || self.search_prediction_context_matches(placement.buffer))
                && self.cached_history_viewport_ready(placement.buffer, placement.rect);
            let parser = if use_cached_row_history {
                None
            } else {
                self.history_parsers
                    .get(&placement.buffer)
                    .or_else(|| self.parsers.get(&placement.buffer))
            };
            let row_frame = if use_cached_row_history
                || !self.history_parsers.contains_key(&placement.buffer)
            {
                row_frame_candidate
            } else {
                None
            };
            let origin = parser
                .map(|parser| {
                    let size = parser.screen().size();
                    centered_origin(placement.rect, (size.0.get(), size.1.get()))
                })
                .or_else(|| {
                    row_frame.map(|frame| centered_origin(placement.rect, (frame.rows, frame.cols)))
                });
            let prior = old_rendered
                .iter()
                .position(|prior| {
                    can_diff
                        && prior.window == placement.id
                        && prior.buffer == placement.buffer
                        && prior.rect == placement.rect
                        && Some(prior.origin) == origin
                        && prior.terminal == (cols, rows)
                })
                .map(|index| old_rendered.remove(index));
            if can_diff && Some(placement.buffer) != self.safe_output && prior.is_some() {
                next_rendered.push(prior.unwrap());
                continue;
            }
            if parser.is_none()
                && let Some(frame) = row_frame
            {
                let history = self.history_cache.get(&placement.buffer);
                let screen_start = view.map_or(absolute_top, |view| view.history_len);
                let desired_top = self
                    .cursor_viewport_top
                    .filter(|(buffer, epoch, _)| {
                        *buffer == placement.buffer && *epoch == frame.epoch
                    })
                    .map(|(_, _, top)| top)
                    .unwrap_or(absolute_top);
                let (_, _, _, viewport_height) =
                    centered_origin(placement.rect, (frame.rows, frame.cols));
                let viewport_top = row_viewport_top(
                    frame,
                    history,
                    screen_start,
                    desired_top,
                    usize::from(viewport_height),
                );
                draw_row_pane(
                    output,
                    placement.rect,
                    frame,
                    view,
                    viewport_top,
                    history,
                    &self.config,
                    vim_colors,
                )?;
            } else if let (Some(parser), Some(origin)) = (parser, origin) {
                let current = can_cache.then(|| rendered_cells(parser.screen(), origin));
                if let Some(prior) = prior.as_ref() {
                    draw_pane_diff(
                        output,
                        placement.rect,
                        origin,
                        current.as_deref().unwrap(),
                        prior,
                    )?;
                } else {
                    draw_pane(
                        output,
                        placement.rect,
                        Some(parser),
                        view,
                        absolute_top,
                        &self.config,
                        vim_colors,
                    )?;
                }
                if let Some(cells) = current {
                    next_rendered.push(RenderedPane {
                        window: placement.id,
                        buffer: placement.buffer,
                        rect: placement.rect,
                        origin,
                        terminal: (cols, rows),
                        cells,
                    });
                }
            } else {
                draw_pane(
                    output,
                    placement.rect,
                    parser,
                    view,
                    absolute_top,
                    &self.config,
                    vim_colors,
                )?;
            }
        }
        self.rendered = next_rendered;
        self.safe_output = None;
        draw_dividers(output, &geometry, &self.config)?;
        if let Some((prompt, cursor_byte)) = self.prompt.as_ref() {
            if rows >= 3 && cols > 0 {
                let cursor_byte = (*cursor_byte).min(prompt.len());
                let cursor_byte = (0..=cursor_byte)
                    .rev()
                    .find(|&index| prompt.is_char_boundary(index))
                    .unwrap_or(0);
                let cursor_col = UnicodeWidthStr::width(&prompt[..cursor_byte])
                    .min(cols.saturating_sub(status_width).saturating_sub(1) as usize)
                    as u16;
                queue!(output, MoveTo(cursor_col, 0), Show)?;
            }
        } else if let Some(prompt) = self
            .predicted_search
            .as_ref()
            .filter(|search| snapshot.active_buffer == Some(search.buffer))
            .and_then(|search| search.prompt.as_ref())
            .or_else(|| {
                let buffer = snapshot.active_buffer?;
                if self
                    .predicted_search
                    .as_ref()
                    .is_some_and(|search| search.buffer == buffer && search.prompt.is_none())
                {
                    return None;
                }
                self.vim.get(&buffer)?.prompt.as_ref()
            })
        {
            let cursor_col = UnicodeWidthStr::width(prompt.as_str())
                .saturating_add(1)
                .min(cols.saturating_sub(status_width).saturating_sub(1) as usize)
                as u16;
            queue!(output, MoveTo(cursor_col, 0), Show)?;
        } else if let Some(placement) = geometry
            .windows
            .iter()
            .find(|window| window.id == snapshot.focused_window)
        {
            let predicted_insert = self.predicted_mode.is_some_and(|(buffer, mode)| {
                buffer == placement.buffer && mode == crate::vim::Mode::Insert
            });
            let use_cached_row_history = self.cursor_prediction_requested
                && snapshot.active_buffer == Some(placement.buffer)
                && (self.cursor_prediction_context_matches()
                    || self.search_prediction_context_matches(placement.buffer))
                && self.cached_history_viewport_ready(placement.buffer, placement.rect);
            let parser = if use_cached_row_history {
                None
            } else {
                self.history_parsers
                    .get(&placement.buffer)
                    .or_else(|| self.parsers.get(&placement.buffer))
            };
            if let Some(parser) = parser {
                let screen = parser.screen();
                let size = screen.size();
                let (left, top, width, height) =
                    centered_origin(placement.rect, (size.0.get(), size.1.get()));
                let vim_cursor = self.vim.get(&placement.buffer).filter(|view| {
                    !predicted_insert
                        && !view.app_control
                        && matches!(
                            view.mode.as_str(),
                            "normal" | "visual" | "visual-line" | "visual-block"
                        )
                });
                let (mut cursor_row, mut cursor_col) = if let Some(view) = vim_cursor {
                    let offset = self
                        .history_offsets
                        .get(&placement.buffer)
                        .copied()
                        .unwrap_or(view.scrollback);
                    let view_top = view.history_len.saturating_sub(offset);
                    (
                        view.cursor_row.saturating_sub(view_top),
                        usize::from(view.cursor_col),
                    )
                } else {
                    let (row, col) = screen.cursor_position();
                    (
                        usize::from(row),
                        usize::from(col.min(size.1.get().saturating_sub(1))),
                    )
                };
                if let Some((_, position)) = self
                    .cursor_overlay
                    .filter(|(buffer, _)| *buffer == placement.buffer)
                {
                    let offset = vim_cursor
                        .map(|view| {
                            self.history_offsets
                                .get(&placement.buffer)
                                .copied()
                                .unwrap_or(view.scrollback)
                        })
                        .unwrap_or(0);
                    let view_top = vim_cursor
                        .map(|view| view.history_len.saturating_sub(offset))
                        .unwrap_or(0);
                    cursor_row = position.row.saturating_sub(view_top);
                    cursor_col = usize::from(position.col);
                }
                let native_cursor_visible = vim_cursor.is_some()
                    || (!self.history_parsers.contains_key(&placement.buffer)
                        && !screen.hide_cursor());
                if native_cursor_visible
                    && cursor_row < usize::from(height)
                    && cursor_col < usize::from(width)
                {
                    queue!(
                        output,
                        MoveTo(left + cursor_col as u16, top + cursor_row as u16),
                        Show
                    )?;
                }
            } else if let Some(frame) = self.row_screens.get(&placement.buffer) {
                let (left, top, width, height) =
                    centered_origin(placement.rect, (frame.rows, frame.cols));
                let history_view = self
                    .vim
                    .get(&placement.buffer)
                    .filter(|view| !view.app_control);
                let vim_cursor = history_view.filter(|view| {
                    !predicted_insert
                        && matches!(
                            view.mode.as_str(),
                            "normal" | "visual" | "visual-line" | "visual-block"
                        )
                });
                let history = self.history_cache.get(&placement.buffer);
                let screen_start = history_view.map_or(0, |view| view.history_len);
                let requested_top = history_view.map_or(0, |view| {
                    let offset = self
                        .history_offsets
                        .get(&placement.buffer)
                        .copied()
                        .unwrap_or(view.scrollback);
                    view.history_len.saturating_sub(offset)
                });
                let desired_top = self
                    .cursor_viewport_top
                    .filter(|(buffer, epoch, _)| {
                        *buffer == placement.buffer && *epoch == frame.epoch
                    })
                    .map(|(_, _, top)| top)
                    .unwrap_or_else(|| {
                        self.cursor_overlay
                            .filter(|(buffer, _)| *buffer == placement.buffer)
                            .map_or(requested_top, |(_, position)| {
                                requested_top.min(position.row)
                            })
                    });
                let view_top = row_viewport_top(
                    frame,
                    history,
                    screen_start,
                    desired_top,
                    usize::from(height),
                );
                let (mut cursor_row, mut cursor_col) = vim_cursor.map_or(
                    (
                        usize::from(frame.cursor_row),
                        usize::from(frame.cursor_col.min(frame.cols.saturating_sub(1))),
                    ),
                    |view| {
                        (
                            view.cursor_row.saturating_sub(view_top),
                            usize::from(view.cursor_col),
                        )
                    },
                );
                if let Some((_, position)) = self
                    .cursor_overlay
                    .filter(|(buffer, _)| *buffer == placement.buffer)
                {
                    cursor_row = position.row.saturating_sub(view_top);
                    cursor_col = usize::from(position.col);
                }
                let predicted_search_cursor =
                    self.predicted_search.as_ref().is_some_and(|search| {
                        search.buffer == placement.buffer && search.prompt.is_none()
                    });
                let historical_yank_flash = self.predicted_visual.is_some_and(|predicted| {
                    predicted.buffer == placement.buffer
                        && predicted.yank_pending
                        && view_top < screen_start
                });
                if (vim_cursor.is_some()
                    || frame.cursor_visible && !historical_yank_flash
                    || predicted_search_cursor)
                    && cursor_row < usize::from(height)
                    && cursor_col < usize::from(width)
                {
                    queue!(
                        output,
                        MoveTo(left + cursor_col as u16, top + cursor_row as u16),
                        Show
                    )?;
                }
            }
        }
        queue!(output, SetAttribute(Attribute::Reset))?;
        let rendered_buffer = snapshot.active_buffer;
        output.flush()?;
        self.last_rendered_prediction_status = Some((rendered_buffer, prediction_active));
        self.log_prediction_status(rendered_buffer);
        Ok(())
    }
}

fn draw_buffer_line(
    output: &mut impl Write,
    snapshot: &LayoutSnapshot,
    cols: u16,
    geometry: &LayoutGeometry,
    config: &crate::config::Config,
) -> io::Result<()> {
    let color = |value: &str| crate::config::parse_color(value).unwrap();
    let line_background = color(&config.buffer_line.background);
    let intensity = if config.buffer_line.bold {
        Attribute::Bold
    } else {
        Attribute::NormalIntensity
    };
    let mut width = 0usize;
    queue!(output, MoveTo(0, 0))?;
    for (index, buffer) in snapshot.buffers.iter().enumerate() {
        if width >= cols as usize {
            break;
        }
        if index > 0 {
            let spaces = (cols as usize - width).min(2);
            queue!(
                output,
                SetForegroundColor(line_background),
                SetBackgroundColor(line_background),
                SetAttribute(intensity),
                Print(if spaces == 1 { " " } else { "  " })
            )?;
            width += spaces;
        }
        if width >= cols as usize {
            break;
        }
        let active = Some(*buffer) == snapshot.active_buffer;
        let shown = geometry
            .windows
            .iter()
            .any(|window| window.buffer == *buffer);
        let (fg, bg, prefix, suffix, prefix_fg, prefix_bg, suffix_fg, suffix_bg) = if active {
            (
                &config.buffer_line.focused_foreground,
                &config.buffer_line.focused_background,
                &config.buffer_line.focused_prefix,
                &config.buffer_line.focused_suffix,
                &config.buffer_line.focused_prefix_foreground,
                &config.buffer_line.focused_prefix_background,
                &config.buffer_line.focused_suffix_foreground,
                &config.buffer_line.focused_suffix_background,
            )
        } else if shown {
            (
                &config.buffer_line.shown_foreground,
                &config.buffer_line.shown_background,
                &config.buffer_line.shown_prefix,
                &config.buffer_line.shown_suffix,
                &config.buffer_line.shown_prefix_foreground,
                &config.buffer_line.shown_prefix_background,
                &config.buffer_line.shown_suffix_foreground,
                &config.buffer_line.shown_suffix_background,
            )
        } else {
            (
                &config.buffer_line.hidden_foreground,
                &config.buffer_line.hidden_background,
                &config.buffer_line.hidden_prefix,
                &config.buffer_line.hidden_suffix,
                &config.buffer_line.hidden_prefix_foreground,
                &config.buffer_line.hidden_prefix_background,
                &config.buffer_line.hidden_suffix_foreground,
                &config.buffer_line.hidden_suffix_background,
            )
        };
        let foreground = color(fg);
        let background = color(bg);
        let marker_foreground = if config.buffer_line.marker_color {
            line_background
        } else {
            foreground
        };
        let prefix_foreground = prefix_fg.as_deref().map(color).unwrap_or(marker_foreground);
        let prefix_background = prefix_bg.as_deref().map(color).unwrap_or(background);
        let suffix_foreground = suffix_fg.as_deref().map(color).unwrap_or(marker_foreground);
        let suffix_background = suffix_bg.as_deref().map(color).unwrap_or(background);
        queue!(
            output,
            SetForegroundColor(prefix_foreground),
            SetBackgroundColor(prefix_background),
            SetAttribute(intensity)
        )?;
        if !draw_clipped_text(output, prefix, cols, &mut width)? {
            break;
        }
        queue!(
            output,
            SetForegroundColor(foreground),
            SetBackgroundColor(background),
            SetAttribute(intensity)
        )?;
        let name = snapshot
            .buffer_names
            .get(buffer)
            .map(String::as_str)
            .unwrap_or_else(|| "");
        if name.is_empty() {
            if !draw_clipped_text(output, &buffer.to_string(), cols, &mut width)? {
                break;
            }
        } else if !draw_clipped_text(output, name, cols, &mut width)? {
            break;
        }
        queue!(
            output,
            SetForegroundColor(suffix_foreground),
            SetBackgroundColor(suffix_background),
            SetAttribute(intensity)
        )?;
        if !draw_clipped_text(output, suffix, cols, &mut width)? {
            break;
        }
    }
    queue!(
        output,
        SetForegroundColor(line_background),
        SetBackgroundColor(line_background),
        SetAttribute(intensity),
        Print(" ".repeat(cols as usize - width.min(cols as usize))),
        SetAttribute(Attribute::Reset)
    )
}

fn draw_clipped_text(
    output: &mut impl Write,
    text: &str,
    cols: u16,
    width: &mut usize,
) -> io::Result<bool> {
    for ch in text.chars() {
        let char_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if *width + char_width > cols as usize {
            return Ok(false);
        }
        queue!(output, Print(ch))?;
        *width += char_width;
    }
    Ok(true)
}

fn prediction_status_active(
    requested: bool,
    ready: bool,
    suspended: bool,
    continuation_supported: bool,
    context_matches: bool,
    viewport_ready: bool,
) -> bool {
    requested
        && ready
        && !suspended
        && continuation_supported
        && context_matches
        && viewport_ready
}

fn prediction_status_reason(
    requested: bool,
    continuation_supported: bool,
    ready: bool,
    suspended: bool,
    continuation_unavailable: bool,
    context_matches: bool,
    rendered_active: bool,
    no_active_buffer: bool,
) -> &'static str {
    if !requested {
        "disabled"
    } else if !continuation_supported {
        "continuation_unsupported"
    } else if !ready {
        "not_ready"
    } else if suspended {
        "suspended"
    } else if no_active_buffer {
        "no_active_buffer"
    } else if continuation_unavailable {
        "continuation_unavailable"
    } else if !context_matches || !rendered_active {
        "context_unavailable"
    } else {
        "active"
    }
}

fn prediction_status_label(cols: u16, requested: bool, active: bool) -> &'static str {
    let (full, compact) = match (requested, active) {
        (false, _) => ("Predict off", "P:off"),
        (true, true) => ("Predict active", "P:act"),
        (true, false) => ("Predict unavailable", "P:n/a"),
    };
    if full.len() * 2 > usize::from(cols) {
        compact
    } else {
        full
    }
}
fn prediction_status_width(cols: u16, requested: bool, active: bool) -> u16 {
    let width = prediction_status_label(cols, requested, active).len();
    if usize::from(cols) > width {
        width as u16
    } else {
        0
    }
}

fn prediction_prompt_status_width(cols: u16, prompt: &str, requested: bool, active: bool) -> u16 {
    let status_width = prediction_status_width(cols, requested, active);
    if status_width > 0
        && UnicodeWidthStr::width(prompt) + usize::from(status_width) < usize::from(cols)
    {
        status_width
    } else {
        0
    }
}

fn draw_prediction_status(
    output: &mut impl Write,
    cols: u16,
    requested: bool,
    active: bool,
    config: &crate::config::Config,
) -> io::Result<()> {
    let label = prediction_status_label(cols, requested, active);
    let width = label.len();
    if prediction_status_width(cols, requested, active) == 0 {
        return Ok(());
    }
    let foreground = config
        .buffer_line
        .rename_foreground
        .as_deref()
        .unwrap_or(&config.buffer_line.focused_foreground);
    let background = config
        .buffer_line
        .rename_background
        .as_deref()
        .unwrap_or(&config.buffer_line.background);
    queue!(
        output,
        MoveTo(cols - width as u16, 0),
        SetForegroundColor(crate::config::parse_color(foreground).unwrap()),
        SetBackgroundColor(crate::config::parse_color(background).unwrap()),
        SetAttribute(if config.buffer_line.bold {
            Attribute::Bold
        } else {
            Attribute::NormalIntensity
        }),
        Print(label)
    )
}

fn draw_header_line(
    output: &mut impl Write,
    line: &str,
    cols: u16,
    config: &crate::config::Config,
) -> io::Result<()> {
    let foreground = config
        .buffer_line
        .rename_foreground
        .as_deref()
        .unwrap_or(&config.buffer_line.focused_foreground);
    let background = config
        .buffer_line
        .rename_background
        .as_deref()
        .unwrap_or(&config.buffer_line.background);
    draw_styled_header_line(
        output,
        line,
        cols,
        crate::config::parse_color(foreground).unwrap(),
        crate::config::parse_color(background).unwrap(),
        config.buffer_line.bold,
    )
}

fn draw_search_prompt_line(
    output: &mut impl Write,
    line: &str,
    cols: u16,
    config: &crate::config::Config,
    colors: ResolvedVimColors,
) -> io::Result<()> {
    draw_styled_header_line(
        output,
        line,
        cols,
        colors.search_prompt_foreground,
        colors.search_prompt_background,
        config.buffer_line.bold,
    )
}

fn draw_styled_header_line(
    output: &mut impl Write,
    line: &str,
    cols: u16,
    foreground: Color,
    background: Color,
    bold: bool,
) -> io::Result<()> {
    let intensity = if bold {
        Attribute::Bold
    } else {
        Attribute::NormalIntensity
    };
    queue!(
        output,
        MoveTo(0, 0),
        SetBackgroundColor(background),
        SetForegroundColor(foreground),
        SetAttribute(intensity)
    )?;
    let mut visible = String::new();
    let mut width = 0;
    for character in line.chars() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if width + character_width > cols as usize {
            break;
        }
        visible.push(character);
        width += character_width;
    }
    queue!(
        output,
        Print(visible),
        Print(" ".repeat(cols as usize - width)),
        SetAttribute(Attribute::Reset)
    )
}

fn draw_pane(
    output: &mut impl Write,
    rect: PaneRect,
    parser: Option<&Parser>,
    vim: Option<&VimView>,
    absolute_top: usize,
    config: &crate::config::Config,
    vim_colors: ResolvedVimColors,
) -> io::Result<()> {
    let Some(parser) = parser else {
        return draw_pattern(output, rect, config);
    };
    let screen = parser.screen();
    let size = screen.size();
    let (origin_x, origin_y, width, height) = centered_origin(rect, (size.0.get(), size.1.get()));
    draw_pattern_margins(output, rect, origin_x, origin_y, width, height, config)?;

    let mut previous_style = None;
    for row in 0..height {
        queue!(output, MoveTo(origin_x, origin_y + row))?;
        for col in 0..width {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            let mut style = CellStyle {
                foreground: convert_color(cell.fgcolor()),
                background: convert_color(cell.bgcolor()),
                bold: cell.bold(),
                dim: cell.dim(),
                italic: cell.italic(),
                underline: cell.underline(),
                inverse: cell.inverse(),
            };
            if let Some(view) = vim {
                let absolute_row = absolute_top + usize::from(row);
                let selected = selection_contains(view, absolute_row, col);
                let yanked = yank_selection_contains(view, absolute_row, col);
                let matched = match_contains(view, absolute_row, col);
                let active_match = view
                    .active_match
                    .and_then(|index| view.matches.get(index))
                    .is_some_and(|positions| positions.contains(&(absolute_row, col)));
                apply_match_style(
                    &mut style,
                    selected,
                    yanked,
                    matched,
                    active_match,
                    vim_colors,
                );
            }
            apply_cell_style(output, previous_style, style)?;
            previous_style = Some(style);
            queue!(
                output,
                Print(if cell.contents().is_empty() {
                    " "
                } else {
                    cell.contents()
                })
            )?;
        }
    }
    queue!(output, SetAttribute(Attribute::Reset))
}
fn row_for_absolute<'a>(
    frame: &'a crate::row_state::RowFrame,
    history: Option<&'a HashMap<u64, crate::row_state::RowRecord>>,
    screen_start: usize,
    row: usize,
) -> Option<&'a crate::row_state::RowRecord> {
    let record = if row >= screen_start {
        frame.cells.get(row - screen_start)?
    } else {
        let distance = u64::try_from(screen_start - row).ok()?;
        let id = frame.origin.checked_sub(distance)?;
        history?.get(&id)?
    };
    (record.start_col == 0
        && record.cells.len() == usize::from(frame.cols)
        && row_for_record_id(frame, screen_start, row, record))
    .then_some(record)
}

fn row_for_record_id(
    frame: &crate::row_state::RowFrame,
    screen_start: usize,
    row: usize,
    record: &crate::row_state::RowRecord,
) -> bool {
    if row >= screen_start {
        frame.origin.checked_add((row - screen_start) as u64) == Some(record.id)
    } else {
        let distance = u64::try_from(screen_start - row).ok();
        distance.and_then(|distance| frame.origin.checked_sub(distance)) == Some(record.id)
    }
}

fn row_viewport_top(
    frame: &crate::row_state::RowFrame,
    history: Option<&HashMap<u64, crate::row_state::RowRecord>>,
    screen_start: usize,
    desired_top: usize,
    height: usize,
) -> usize {
    let complete = (0..height).all(|offset| {
        desired_top
            .checked_add(offset)
            .is_some_and(|row| row_for_absolute(frame, history, screen_start, row).is_some())
    });
    if complete { desired_top } else { screen_start }
}

fn draw_row_pane(
    output: &mut impl Write,
    rect: PaneRect,
    frame: &crate::row_state::RowFrame,
    vim: Option<&VimView>,
    absolute_top: usize,
    history: Option<&HashMap<u64, crate::row_state::RowRecord>>,
    config: &crate::config::Config,
    vim_colors: ResolvedVimColors,
) -> io::Result<()> {
    let (origin_x, origin_y, width, height) = centered_origin(rect, (frame.rows, frame.cols));
    draw_pattern_margins(output, rect, origin_x, origin_y, width, height, config)?;
    let screen_start = vim.map_or(absolute_top, |view| view.history_len);
    let mut previous_style = None;
    for row in 0..height {
        queue!(output, MoveTo(origin_x, origin_y + row))?;
        let absolute_row = absolute_top + usize::from(row);
        let Some(row_data) = row_for_absolute(frame, history, screen_start, absolute_row) else {
            continue;
        };
        for col in 0..width {
            let Some(cell) = row_data.cells.get(usize::from(col)) else {
                continue;
            };
            if cell.continuation {
                continue;
            }
            let mut style = CellStyle {
                foreground: convert_row_color(cell.foreground),
                background: convert_row_color(cell.background),
                bold: cell.bold,
                dim: cell.dim,
                italic: cell.italic,
                underline: cell.underline,
                inverse: cell.inverse,
            };
            if let Some(view) = vim {
                apply_match_style(
                    &mut style,
                    selection_contains(view, absolute_row, col),
                    yank_selection_contains(view, absolute_row, col),
                    match_contains(view, absolute_row, col),
                    view.active_match
                        .and_then(|index| view.matches.get(index))
                        .is_some_and(|positions| positions.contains(&(absolute_row, col))),
                    vim_colors,
                );
            }
            apply_cell_style(output, previous_style, style)?;
            previous_style = Some(style);
            queue!(
                output,
                Print(if cell.contents.is_empty() {
                    " "
                } else {
                    &cell.contents
                })
            )?;
        }
    }
    queue!(output, SetAttribute(Attribute::Reset))
}

fn convert_row_color(color: crate::row_state::ColorRecord) -> Color {
    match color {
        crate::row_state::ColorRecord::Default => Color::Reset,
        crate::row_state::ColorRecord::Indexed(index) => Color::AnsiValue(index),
        crate::row_state::ColorRecord::Rgb(r, g, b) => Color::Rgb { r, g, b },
    }
}
fn rendered_cells(screen: &Screen, origin: (u16, u16, u16, u16)) -> Vec<Option<Cell>> {
    let (_, _, width, height) = origin;
    let mut cells = Vec::with_capacity(usize::from(width) * usize::from(height));
    for row in 0..height {
        for col in 0..width {
            cells.push(screen.cell(row, col).cloned());
        }
    }
    cells
}

fn draw_pane_diff(
    output: &mut impl Write,
    _rect: PaneRect,
    origin: (u16, u16, u16, u16),
    current: &[Option<Cell>],
    previous: &RenderedPane,
) -> io::Result<()> {
    let (x, y, width, _) = origin;
    let mut previous_style = None;
    for (index, cell) in current.iter().enumerate() {
        if previous.cells.get(index) == Some(cell) {
            continue;
        }
        if cell
            .as_ref()
            .is_some_and(|cell| cell.is_wide_continuation())
        {
            continue;
        }
        let row = index / usize::from(width);
        let col = index % usize::from(width);
        let style = cell.as_ref().map_or(
            CellStyle {
                foreground: Color::Reset,
                background: Color::Reset,
                bold: false,
                dim: false,
                italic: false,
                underline: false,
                inverse: false,
            },
            |cell| CellStyle {
                foreground: convert_color(cell.fgcolor()),
                background: convert_color(cell.bgcolor()),
                bold: cell.bold(),
                dim: cell.dim(),
                italic: cell.italic(),
                underline: cell.underline(),
                inverse: cell.inverse(),
            },
        );
        queue!(output, MoveTo(x + col as u16, y + row as u16))?;
        apply_cell_style(output, previous_style, style)?;
        previous_style = Some(style);
        queue!(
            output,
            Print(cell.as_ref().map_or(" ", |cell| {
                if cell.contents().is_empty() {
                    " "
                } else {
                    cell.contents()
                }
            }))
        )?;
    }
    queue!(output, SetAttribute(Attribute::Reset))
}

fn bracketed_paste_enabled(
    prompt_active: bool,
    showing_history: bool,
    showing_yank_flash: bool,
    live_setting: bool,
) -> bool {
    !prompt_active && (!showing_history || showing_yank_flash) && live_setting
}

fn selection_contains(view: &VimView, row: usize, col: u16) -> bool {
    let Some((start_row, start_col, end_row, end_col)) = view.selection else {
        return false;
    };
    if row < start_row || row > end_row {
        return false;
    }
    match view.selection_mode.as_deref().unwrap_or(&view.mode) {
        "visual-line" => true,
        "visual-block" => (start_col.min(end_col)..=start_col.max(end_col)).contains(&col),
        "visual" => (row > start_row || col >= start_col) && (row < end_row || col <= end_col),
        _ => false,
    }
}

fn yank_selection_contains(view: &VimView, row: usize, col: u16) -> bool {
    let Some((start_row, start_col, end_row, end_col)) = view.yank_selection else {
        return false;
    };
    if row < start_row || row > end_row {
        return false;
    }
    match view.yank_mode.as_deref() {
        Some("visual-line") => true,
        Some("visual-block") => (start_col.min(end_col)..=start_col.max(end_col)).contains(&col),
        Some("visual") => {
            (row > start_row || col >= start_col) && (row < end_row || col <= end_col)
        }
        _ => false,
    }
}

fn match_contains(view: &VimView, row: usize, col: u16) -> bool {
    view.matches
        .iter()
        .flatten()
        .any(|&(match_row, match_col)| match_row == row && match_col == col)
}

#[derive(Clone, Copy)]
struct ResolvedVimColors {
    search_prompt_foreground: Color,
    search_prompt_background: Color,
    search_match_foreground: Color,
    search_match_background: Color,
    search_current_foreground: Color,
    search_current_background: Color,
    selection_foreground: Color,
    selection_background: Color,
    yank_foreground: Color,
    yank_background: Color,
}

impl ResolvedVimColors {
    fn new(config: &crate::config::Config) -> Self {
        let colors = &config.vim_colors;
        let parse = |value: &str| crate::config::parse_color(value).unwrap();
        let fallback_prompt_foreground = config
            .buffer_line
            .rename_foreground
            .as_deref()
            .unwrap_or(&config.buffer_line.focused_foreground);
        let fallback_prompt_background = config
            .buffer_line
            .rename_background
            .as_deref()
            .unwrap_or(&config.buffer_line.background);
        Self {
            search_prompt_foreground: parse(
                colors
                    .search_prompt_foreground
                    .as_deref()
                    .unwrap_or(fallback_prompt_foreground),
            ),
            search_prompt_background: parse(
                colors
                    .search_prompt_background
                    .as_deref()
                    .unwrap_or(fallback_prompt_background),
            ),
            search_match_foreground: parse(&colors.search_match_foreground),
            search_match_background: parse(&colors.search_match_background),
            search_current_foreground: parse(&colors.search_current_foreground),
            search_current_background: parse(&colors.search_current_background),
            selection_foreground: parse(&colors.selection_foreground),
            selection_background: parse(&colors.selection_background),
            yank_foreground: parse(&colors.yank_foreground),
            yank_background: parse(&colors.yank_background),
        }
    }
}

fn apply_match_style(
    style: &mut CellStyle,
    selected: bool,
    yanked: bool,
    matched: bool,
    active_match: bool,
    colors: ResolvedVimColors,
) {
    let color = if yanked {
        Some((colors.yank_foreground, colors.yank_background))
    } else if selected {
        Some((colors.selection_foreground, colors.selection_background))
    } else if active_match {
        Some((
            colors.search_current_foreground,
            colors.search_current_background,
        ))
    } else if matched {
        Some((
            colors.search_match_foreground,
            colors.search_match_background,
        ))
    } else {
        None
    };
    if let Some((foreground, background)) = color {
        style.foreground = foreground;
        style.background = background;
        style.inverse = false;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CellStyle {
    foreground: Color,
    background: Color,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    inverse: bool,
}

fn apply_cell_style(
    output: &mut impl Write,
    previous: Option<CellStyle>,
    style: CellStyle,
) -> io::Result<()> {
    if previous.is_none() {
        queue!(output, SetAttribute(Attribute::Reset))?;
    }
    if previous.is_none_or(|previous| previous.foreground != style.foreground) {
        queue!(output, SetForegroundColor(style.foreground))?;
    }
    if previous.is_none_or(|previous| previous.background != style.background) {
        queue!(output, SetBackgroundColor(style.background))?;
    }
    if previous.is_none_or(|previous| previous.bold != style.bold || previous.dim != style.dim) {
        if previous.is_some() {
            queue!(output, SetAttribute(Attribute::NormalIntensity))?;
        }
        if style.bold {
            queue!(output, SetAttribute(Attribute::Bold))?;
        }
        if style.dim {
            queue!(output, SetAttribute(Attribute::Dim))?;
        }
    }
    if previous.is_none_or(|previous| previous.italic != style.italic) && style.italic {
        queue!(output, SetAttribute(Attribute::Italic))?;
    } else if previous.is_some_and(|previous| previous.italic != style.italic) {
        queue!(output, SetAttribute(Attribute::NoItalic))?;
    }
    if previous.is_none_or(|previous| previous.underline != style.underline) && style.underline {
        queue!(output, SetAttribute(Attribute::Underlined))?;
    } else if previous.is_some_and(|previous| previous.underline != style.underline) {
        queue!(output, SetAttribute(Attribute::NoUnderline))?;
    }
    if previous.is_none_or(|previous| previous.inverse != style.inverse) && style.inverse {
        queue!(output, SetAttribute(Attribute::Reverse))?;
    } else if previous.is_some_and(|previous| previous.inverse != style.inverse) {
        queue!(output, SetAttribute(Attribute::NoReverse))?;
    }
    Ok(())
}

fn draw_pattern_margins(
    output: &mut impl Write,
    rect: PaneRect,
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    config: &crate::config::Config,
) -> io::Result<()> {
    let right = rect.x + rect.width;
    let bottom = rect.y + rect.height;
    if y > rect.y {
        draw_pattern(
            output,
            PaneRect {
                height: y - rect.y,
                ..rect
            },
            config,
        )?;
    }
    let content_bottom = y + height;
    if content_bottom < bottom {
        draw_pattern(
            output,
            PaneRect {
                y: content_bottom,
                height: bottom - content_bottom,
                ..rect
            },
            config,
        )?;
    }
    if x > rect.x {
        draw_pattern(
            output,
            PaneRect {
                y,
                width: x - rect.x,
                height,
                ..rect
            },
            config,
        )?;
    }
    let content_right = x + width;
    if content_right < right {
        draw_pattern(
            output,
            PaneRect {
                x: content_right,
                y,
                width: right - content_right,
                height,
                ..rect
            },
            config,
        )?;
    }
    Ok(())
}

fn draw_pattern(
    output: &mut impl Write,
    rect: PaneRect,
    config: &crate::config::Config,
) -> io::Result<()> {
    if rect.width == 0 || rect.height == 0 {
        return Ok(());
    }
    queue!(
        output,
        SetAttribute(Attribute::Reset),
        SetForegroundColor(crate::config::parse_color(&config.margin.foreground).unwrap()),
        SetBackgroundColor(crate::config::parse_color(&config.margin.background).unwrap())
    )?;
    for row in 0..rect.height {
        queue!(output, MoveTo(rect.x, rect.y + row))?;
        for col in 0..rect.width {
            queue!(
                output,
                Print(if (row + col) % 2 == 0 {
                    config.margin.fill.as_str()
                } else {
                    " "
                })
            )?;
        }
    }
    Ok(())
}

fn draw_dividers(
    output: &mut impl Write,
    geometry: &LayoutGeometry,
    config: &crate::config::Config,
) -> io::Result<()> {
    queue!(
        output,
        SetForegroundColor(crate::config::parse_color(&config.divider.foreground).unwrap()),
        SetBackgroundColor(Color::Reset)
    )?;
    for divider in &geometry.dividers {
        match *divider {
            Divider::Vertical { x, top, height } => {
                for row in top..top + height {
                    queue!(
                        output,
                        MoveTo(x, row),
                        Print(config.divider.vertical.as_str())
                    )?;
                }
            }
            Divider::Horizontal { y, left, width } => {
                for col in left..left + width {
                    queue!(
                        output,
                        MoveTo(col, y),
                        Print(config.divider.horizontal.as_str())
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn centered_origin(rect: PaneRect, (screen_rows, screen_cols): (u16, u16)) -> (u16, u16, u16, u16) {
    let width = rect.width.min(screen_cols);
    let height = rect.height.min(screen_rows);
    (
        rect.x + (rect.width - width) / 2,
        rect.y + (rect.height - height) / 2,
        width,
        height,
    )
}

fn convert_color(color: VtColor) -> Color {
    match color {
        VtColor::Default => Color::Reset,
        VtColor::Idx(index) => Color::AnsiValue(index),
        VtColor::Rgb(red, green, blue) => Color::Rgb {
            r: red,
            g: green,
            b: blue,
        },
    }
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_be_bytes(
        bytes[offset..offset + 8]
            .try_into()
            .expect("validated frame length"),
    )
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes(
        bytes[offset..offset + 2]
            .try_into()
            .expect("validated frame length"),
    )
}

fn trim_history_cache(cache: &mut HashMap<u64, crate::row_state::RowRecord>) {
    while cache.len() > MAX_CACHED_HISTORY_ROWS_PER_BUFFER {
        let Some(oldest) = cache.keys().min().copied() else {
            break;
        };
        cache.remove(&oldest);
    }
}

fn invalid_frame(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::INITIAL_CHECKPOINT;
    use crate::vim::VimScreen;
    fn row_cell(contents: &str, wide: bool, continuation: bool) -> crate::row_state::CellRecord {
        crate::row_state::CellRecord {
            contents: contents.to_owned(),
            wide,
            continuation,
            foreground: crate::row_state::ColorRecord::Indexed(2),
            background: crate::row_state::ColorRecord::Rgb(1, 2, 3),
            bold: true,
            dim: false,
            italic: true,
            underline: true,
            inverse: false,
        }
    }
    fn cache_row(id: u64, index: u16, text: &str) -> crate::row_state::RowRecord {
        crate::row_state::RowRecord {
            id,
            index,
            wrapped: index == 0,
            start_col: 0,
            cells: vec![row_cell(text, false, false)],
        }
    }

    fn history_test_frame(
        epoch: u64,
        origin: u64,
        rows: u16,
        cols: u16,
        alternate: bool,
        checkpoint: bool,
        records: Vec<crate::row_state::RowRecord>,
    ) -> crate::row_state::RowFrame {
        crate::row_state::RowFrame {
            buffer: 1,
            epoch,
            origin,
            rows,
            cols,
            alternate,
            cursor_row: 0,
            cursor_col: 0,
            cursor_visible: true,
            bracketed_paste: false,
            checkpoint,
            cells: records,
        }
    }

    #[test]
    fn row_backed_vim_screen_preserves_absolute_rows_cells_and_viewport() {
        let row = |id, index, wrapped, cells| crate::row_state::RowRecord {
            id,
            index,
            wrapped,
            start_col: 0,
            cells,
        };
        let frame = history_test_frame(
            3,
            20,
            2,
            2,
            false,
            true,
            vec![
                row(
                    20,
                    0,
                    true,
                    vec![row_cell("a", false, false), row_cell("b", false, false)],
                ),
                row(
                    21,
                    1,
                    false,
                    vec![row_cell("c", false, false), row_cell(" ", false, false)],
                ),
            ],
        );
        let history = HashMap::from([
            (
                18,
                row(
                    18,
                    0,
                    false,
                    vec![row_cell("x", false, false), row_cell("y", false, false)],
                ),
            ),
            (
                19,
                row(
                    19,
                    0,
                    true,
                    vec![row_cell("界", true, false), row_cell("", false, true)],
                ),
            ),
        ]);
        let mut screen = RowFrameCursorScreen::with_history(&frame, 2, Some(&history)).unwrap();

        assert_eq!(screen.history_len(), 2);
        assert_eq!(screen.row_range(), (0, 3));
        assert_eq!(screen.cursor_position(), Some((0, 0)));
        assert_eq!(screen.wrapped_row(0).unwrap(), false);
        assert_eq!(screen.wrapped_row(1).unwrap(), true);
        let mut cell = None;
        screen
            .visit_cell(1, 0, &mut |text, continuation| {
                cell = Some((text.to_owned(), continuation));
            })
            .unwrap();
        assert_eq!(cell, Some(("界".to_owned(), false)));
        screen
            .visit_cell(1, 1, &mut |text, continuation| {
                cell = Some((text.to_owned(), continuation));
            })
            .unwrap();
        assert_eq!(cell, Some(("".to_owned(), true)));

        screen.set_scrollback(1).unwrap();
        assert_eq!(screen.scrollback(), 1);
        screen.set_scrollback(2).unwrap();
        assert_eq!(screen.scrollback(), 2);
        assert_eq!(screen.visit_cell(4, 0, &mut |_, _| {}).unwrap_err().row, 4);
        assert_eq!(frame.cells[0].cells[0].contents, "a");
        let incomplete = HashMap::from([(19, history[&19].clone())]);
        let mut partial = RowFrameCursorScreen::with_history(&frame, 2, Some(&incomplete)).unwrap();
        assert_eq!(partial.row_range(), (1, 3));
        assert_eq!(partial.set_scrollback(2).unwrap_err().row, 0);
        let isolated = HashMap::from([(
            15,
            row(
                15,
                0,
                false,
                vec![row_cell("i", false, false), row_cell(" ", false, false)],
            ),
        )]);
        let screen = RowFrameCursorScreen::with_history(&frame, 100, Some(&isolated)).unwrap();
        assert_eq!(screen.row_range(), (95, 101));
    }
    #[test]
    fn history_response_evicted_before_replay_stops_prediction_retry() {
        let mut renderer = ready_prediction_renderer();
        renderer.row_screens.get_mut(&1).unwrap().origin = 2001;
        renderer.history_cache.insert(
            1,
            (1..=2000).map(|id| (id, cache_row(id, 0, "old"))).collect(),
        );
        renderer
            .history_cache
            .get_mut(&1)
            .unwrap()
            .insert(0, cache_row(0, 0, "oldest"));
        renderer.history_fetch_pending = Some((1, 2, 0, 1, 7));
        renderer
            .pending_cursor_predictions
            .push_back(PendingCursorPrediction {
                sequence: 3,
                buffer: 1,
                focus: 1,
                epoch: 2,
                bytes: b"k".to_vec(),
                flush: false,
            });
        let mut fetched = cache_row(0, 0, "f");
        fetched
            .cells
            .extend((0..3).map(|_| row_cell(" ", false, false)));
        let response = crate::row_state::HistoryRows {
            buffer: 1,
            epoch: 2,
            start: 0,
            request_id: 7,
            available_start: 0,
            cols: 4,
            rows: vec![fetched],
        };

        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&response).unwrap())
            .unwrap();

        assert!(renderer.test_cached_history_row(1, 0).is_none());
        assert!(renderer.test_cached_history_row(1, 1).is_some());
        assert!(renderer.pending_cursor_predictions.is_empty());
        assert!(renderer.cursor_prediction_suspended());
    }
    #[test]
    fn history_snapshot_preserves_only_matching_checkpoint_row_identity() {
        let payload = |rows: u16, cols: u16| {
            let mut payload = 1_u64.to_be_bytes().to_vec();
            payload.extend_from_slice(&rows.to_be_bytes());
            payload.extend_from_slice(&cols.to_be_bytes());
            payload.extend_from_slice(&1_u32.to_be_bytes());
            payload
        };
        let mut matching = ready_prediction_renderer();
        matching
            .initial_checkpoints
            .get_mut(&1)
            .unwrap()
            .row_screen_identity = Some((2, 3, 4));
        matching
            .apply_frame(crate::server::HISTORY_SNAPSHOT, &payload(3, 4))
            .unwrap();
        assert!(matching.initial_checkpoints.contains_key(&1));

        for (epoch, rows, cols) in [(1, 3, 4), (2, 4, 4), (2, 3, 5)] {
            let mut stale = ready_prediction_renderer();
            stale
                .initial_checkpoints
                .get_mut(&1)
                .unwrap()
                .row_screen_identity = Some((epoch, 3, 4));
            stale
                .apply_frame(crate::server::HISTORY_SNAPSHOT, &payload(rows, cols))
                .unwrap();
            assert!(!stale.initial_checkpoints.contains_key(&1));
        }
    }
    #[test]
    fn search_miss_fetches_forward_after_search_opener_is_acknowledged() {
        let mut renderer = ready_prediction_renderer();
        renderer.set_history_rows_supported(true);

        renderer.request_history_for_active(Some(0), true);
        let request = renderer.take_history_fetch_request().unwrap();

        assert_eq!(u64::from_be_bytes(request[16..24].try_into().unwrap()), 0);
        assert_eq!(u32::from_be_bytes(request[24..28].try_into().unwrap()), 12);
    }

    #[test]
    fn v4_match_table_is_full_but_view_matches_are_screen_filtered() {
        let mut renderer = Renderer::default();
        renderer.set_continuation_version_supported(true);
        let checkpoint = serde_json::json!({
            "buffer": 7,
            "mode": "normal",
            "cursor_row": 0,
            "cursor_col": 0,
            "selection": null,
            "matches": [],
            "active_match": null,
            "prompt": null,
            "app_control": false,
            "history_len": 0,
            "scrollback": 0,
            "checkpoint_version": 1,
            "continuation_version": 4,
            "continuation_eligible": true,
            "screen_start": 0,
            "screen_end": 24
        });
        renderer
            .apply_frame(
                INITIAL_CHECKPOINT,
                &serde_json::to_vec(&checkpoint).unwrap(),
            )
            .unwrap();

        let matches = vec![vec![(0_usize, 0_u16)], vec![(50_usize, 0_u16)]];
        let mut table = 7_u64.to_be_bytes().to_vec();
        table.extend_from_slice(&1_u64.to_be_bytes());
        table.extend_from_slice(&serde_json::to_vec(&matches).unwrap());
        let mut state = checkpoint.clone();
        state["matches"] = serde_json::json!([]);
        state["match_generation"] = serde_json::json!(1);
        for field in [
            "checkpoint_version",
            "continuation_version",
            "continuation_eligible",
            "screen_start",
            "screen_end",
        ] {
            state.as_object_mut().unwrap().remove(field);
        }
        let state = serde_json::to_vec(&state).unwrap();
        assert!(
            renderer
                .validate_match_frames(&[(VIM_STATE, state.clone())])
                .is_err()
        );
        let frames = vec![
            (crate::server::VIM_MATCH_TABLE, table.clone()),
            (crate::server::VIM_MATCH_TABLE, table.clone()),
            (VIM_STATE, state.clone()),
        ];
        renderer.validate_match_frames(&frames).unwrap();
        let mut conflicting = table.clone();
        conflicting[15] = 2;
        assert!(
            renderer
                .validate_match_frames(&[
                    (crate::server::VIM_MATCH_TABLE, table.clone()),
                    (crate::server::VIM_MATCH_TABLE, conflicting),
                ])
                .is_err()
        );
        renderer
            .apply_frame(crate::server::VIM_MATCH_TABLE, &table)
            .unwrap();
        renderer.apply_frame(VIM_STATE, &state).unwrap();
        assert_eq!(renderer.vim[&7].matches, vec![vec![(0, 0)]]);

        let mut continuation = crate::vim::Vim::new().continuation();
        continuation.mode = crate::vim::Mode::Normal;
        continuation.matches = matches
            .iter()
            .map(|matched| {
                matched
                    .iter()
                    .map(|&(row, col)| crate::vim::Position { row, col })
                    .collect()
            })
            .collect();
        continuation.active_match = Some(1);
        continuation.match_generation = Some(1);
        let mut payload = 7_u64.to_be_bytes().to_vec();
        payload.extend_from_slice(&serde_json::to_vec(&continuation).unwrap());
        renderer.apply_vim_continuation(&payload).unwrap();
        assert_eq!(renderer.vim_continuations[&7].matches.len(), 2);
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 8, buffer: 8 },
            focused_window: 8,
            active_buffer: Some(8),
            buffers: vec![8],
            buffer_names: HashMap::new(),
        });
        assert!(!renderer.vim_match_tables.contains_key(&7));
    }

    #[test]
    fn vim_continuation_frame_is_validated_and_reset_by_checkpoint() {
        let view = br#"{"buffer":7,"mode":"normal","cursor_row":0,"cursor_col":0,"selection":null,"matches":[],"active_match":null,"prompt":null,"app_control":false,"history_len":1,"scrollback":0,"checkpoint_version":1,"continuation_version":3,"continuation_eligible":true}"#;
        let mut renderer = Renderer::default();
        renderer.set_continuation_version_supported(true);
        renderer.apply_frame(INITIAL_CHECKPOINT, view).unwrap();

        let mut continuation = crate::vim::Vim::new().continuation();
        continuation.mode = crate::vim::Mode::Normal;
        continuation.cursor = Some(crate::vim::Position { row: 0, col: 0 });
        let mut payload = 7u64.to_be_bytes().to_vec();
        payload.extend(serde_json::to_vec(&continuation).unwrap());
        renderer.apply_vim_continuation(&payload).unwrap();
        assert!(renderer.vim_continuations.contains_key(&7));

        let mut unsupported = continuation.clone();
        unsupported.version = 99;
        let mut payload = 7u64.to_be_bytes().to_vec();
        payload.extend(serde_json::to_vec(&unsupported).unwrap());
        renderer.apply_vim_continuation(&payload).unwrap();
        assert!(!renderer.vim_continuations.contains_key(&7));
        let mut payload = 7u64.to_be_bytes().to_vec();
        payload.extend(serde_json::to_vec(&continuation).unwrap());
        renderer.apply_vim_continuation(&payload).unwrap();
        assert!(renderer.vim_continuations.contains_key(&7));
        renderer.apply_frame(INITIAL_CHECKPOINT, view).unwrap();
        assert!(!renderer.vim_continuations.contains_key(&7));
        renderer.apply_vim_continuation(&payload).unwrap();
        assert!(renderer.vim_continuations.contains_key(&7));
        renderer.set_continuation_version_supported(false);
        assert!(!renderer.vim_continuations.contains_key(&7));

        renderer.apply_vim_continuation(&[0; 7]).unwrap_err();
        let mut payload = 7u64.to_be_bytes().to_vec();
        payload.push(b'{');
        renderer.apply_vim_continuation(&payload).unwrap_err();
    }

    #[test]
    fn observed_rows_accumulate_across_scroll_and_keep_wrap_and_cell_data() {
        let mut renderer = Renderer::default();
        renderer.set_history_rows_supported(true);
        let checkpoint = history_test_frame(
            2,
            10,
            2,
            1,
            false,
            true,
            vec![cache_row(10, 0, "old"), cache_row(11, 1, "b")],
        );
        renderer
            .apply_row_frame(crate::server::ROW_CHECKPOINT, checkpoint)
            .unwrap();
        let departed = crate::row_state::ObservedHistoryRows {
            buffer: 1,
            epoch: 2,
            start: 10,
            end: 11,
            cols: 1,
            rows: vec![cache_row(10, 0, "final")],
        };
        renderer
            .apply_frame(
                crate::server::ROW_HISTORY_OBSERVED,
                &crate::row_state::encode_observed_history(&departed).unwrap(),
            )
            .unwrap();
        let delta = history_test_frame(
            2,
            11,
            2,
            1,
            false,
            false,
            vec![cache_row(11, 0, "changed"), cache_row(12, 1, "c")],
        );
        renderer
            .apply_row_frame(crate::server::ROW_UPDATE, delta)
            .unwrap();
        assert_eq!(
            renderer.test_cached_history_row(1, 10).unwrap().cells[0].contents,
            "final"
        );
        assert!(renderer.test_cached_history_row(1, 11).is_none());
        assert!(renderer.test_cached_history_row(1, 12).is_none());
        let screen = renderer.row_screens.get(&1).unwrap();
        assert_eq!(screen.cells[0].cells[0].contents, "changed");
        assert_eq!(screen.cells[1].cells[0].contents, "c");

        let current = renderer.row_screens.get(&1).unwrap().clone();
        renderer.request_history_before(1, &current, 9);
        let request = renderer.take_history_fetch_request().unwrap();
        assert_eq!(u64::from_be_bytes(request[16..24].try_into().unwrap()), 0);
        assert_eq!(u32::from_be_bytes(request[24..28].try_into().unwrap()), 10);
    }

    #[test]
    fn history_fetch_installs_only_matching_authoritative_epoch() {
        let mut renderer = Renderer::default();
        renderer.set_history_rows_supported(true);
        let screen = history_test_frame(
            4,
            30,
            2,
            1,
            false,
            true,
            vec![cache_row(30, 0, "x"), cache_row(31, 1, "y")],
        );
        renderer.row_screens.insert(1, screen);
        renderer.history_fetch_pending = Some((1, 4, 18, 4, 7));
        renderer.next_history_request_id = 7;
        renderer.history_fetch_sent = true;
        let response = crate::row_state::HistoryRows {
            buffer: 1,
            request_id: 7,
            epoch: 3,
            start: 18,
            available_start: 0,
            cols: 1,
            rows: vec![cache_row(18, 0, "stale")],
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&response).unwrap())
            .unwrap();
        assert!(renderer.test_cached_history_row(1, 18).is_none());
        assert!(renderer.history_fetch_pending());

        let response = crate::row_state::HistoryRows {
            buffer: 1,
            request_id: 7,
            epoch: 4,
            start: 18,
            available_start: 0,
            cols: 1,
            rows: vec![cache_row(18, 0, "fetched"), cache_row(19, 1, "row")],
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&response).unwrap())
            .unwrap();
        let next = renderer.take_history_fetch_request().unwrap();
        assert_eq!(u64::from_be_bytes(next[16..24].try_into().unwrap()), 20);
        assert_eq!(u32::from_be_bytes(next[24..28].try_into().unwrap()), 2);
        assert_eq!(u64::from_be_bytes(next[28..36].try_into().unwrap()), 8);
        let response = crate::row_state::HistoryRows {
            buffer: 1,
            request_id: 8,
            epoch: 4,
            start: 20,
            available_start: 0,
            cols: 1,
            rows: vec![cache_row(20, 0, "next"), cache_row(21, 1, "chunk")],
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&response).unwrap())
            .unwrap();
        assert_eq!(
            renderer.test_cached_history_row(1, 18).unwrap().cells[0].contents,
            "fetched"
        );
        assert!(!renderer.history_fetch_pending());
    }
    #[test]
    fn matching_newer_epoch_history_response_releases_pending_fetch() {
        let mut renderer = Renderer::default();
        renderer.history_fetch_pending = Some((1, 4, 18, 4, 7));
        renderer.history_fetch_sent = true;
        let response = crate::row_state::HistoryRows {
            buffer: 1,
            request_id: 7,
            epoch: 5,
            start: 18,
            available_start: 0,
            cols: 1,
            rows: Vec::new(),
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&response).unwrap())
            .unwrap();
        assert!(!renderer.history_fetch_pending());
        assert!(!renderer.history_fetch_sent);
    }
    #[test]
    fn unavailable_history_rows_falls_back_without_pending_fetch() {
        let mut renderer = ready_prediction_renderer();
        assert!(!renderer.predict_cursor_bytes(b"k", 1));
        assert!(!renderer.history_fetch_pending());
        assert!(renderer.take_history_fetch_request().is_none());
    }

    #[test]
    fn deep_history_motion_and_alt_scroll_use_a_target_centered_cache() {
        let mut renderer = ready_prediction_renderer();
        renderer.set_history_rows_supported(true);
        let mut frame = renderer.row_screens[&1].clone();
        frame.origin = 2_000;
        for row in &mut frame.cells {
            row.id = frame.origin + u64::from(row.index);
        }
        renderer
            .apply_row_frame(crate::server::ROW_CHECKPOINT, frame)
            .unwrap();
        {
            let view = renderer.vim.get_mut(&1).unwrap();
            view.history_len = 2_000;
            view.cursor_row = 1_000;
            view.scrollback = 1_000;
            view.screen_start = 2_000;
            view.screen_end = 2_003;
            view.server_retained_history_end = 2_000;
        }
        {
            let checkpoint = renderer.initial_checkpoints.get_mut(&1).unwrap();
            checkpoint.cursor_row = 1_000;
            checkpoint.screen_range = (2_000, 2_003);
            checkpoint.server_retained_history_range = (0, 2_000);
        }
        sync_prediction_continuation(&mut renderer);

        assert!(!renderer.predict_cursor_bytes(b"k", 1));
        let request = renderer.take_history_fetch_request().unwrap();
        assert_eq!(u64::from_be_bytes(request[16..24].try_into().unwrap()), 939);
        assert_eq!(u32::from_be_bytes(request[24..28].try_into().unwrap()), 64);
        let request_id = u64::from_be_bytes(request[28..36].try_into().unwrap());
        let rows = (939..1_003)
            .map(|id| {
                let mut row = cache_row(id, 0, " ");
                row.cells
                    .extend((0..3).map(|_| row_cell(" ", false, false)));
                row
            })
            .collect();
        let response = crate::row_state::HistoryRows {
            buffer: 1,
            epoch: 2,
            start: 939,
            request_id,
            available_start: 0,
            cols: 4,
            rows,
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&response).unwrap())
            .unwrap();
        assert_eq!(
            renderer.cursor_overlay,
            Some((1, crate::vim::Position { row: 999, col: 0 }))
        );
        assert!(!renderer.history_fetch_pending());

        renderer.pending_cursor_predictions.clear();
        renderer.predicted_mode = None;
        renderer.cursor_overlay = None;
        renderer.cursor_viewport_top = None;
        {
            let view = renderer.vim.get_mut(&1).unwrap();
            view.mode = "normal".into();
            view.cursor_row = 999;
            view.scrollback = 1_001;
        }
        sync_prediction_continuation(&mut renderer);
        assert!(renderer.cursor_prediction_context_matches());
        assert!(renderer.predict_cursor_bytes(b"\x1bd", 2));
        let scrolled_top = renderer.cursor_viewport_top.unwrap().2;
        assert!(scrolled_top < 999);
        assert!(renderer.predict_cursor_bytes(b"\x1bf", 3));
        assert_eq!(renderer.cursor_viewport_top.unwrap().2, 999);
        assert!(!renderer.history_fetch_pending());
        assert!(!renderer.take_prediction_resync_request());
    }
    #[test]
    fn far_history_jump_fetches_disjoint_viewports_without_the_gap() {
        let mut renderer = ready_prediction_renderer();
        renderer.set_history_rows_supported(true);
        let frame = history_test_frame(4, 10_000, 24, 1, false, true, Vec::new());
        renderer.row_screens.insert(1, frame.clone());
        renderer.history_cache_epochs.insert(1, (4, 24, 1, false));
        {
            let view = renderer.vim.get_mut(&1).unwrap();
            view.history_len = 10_000;
            view.scrollback = 100;
            view.server_retained_history_end = 10_000;
        }
        renderer.request_history_before(1, &frame, 0);

        let destination = renderer.take_history_fetch_request().unwrap();
        assert_eq!(
            u64::from_be_bytes(destination[16..24].try_into().unwrap()),
            0
        );
        assert_eq!(
            u32::from_be_bytes(destination[24..28].try_into().unwrap()),
            24
        );
        let destination_id = u64::from_be_bytes(destination[28..36].try_into().unwrap());
        let destination_rows = (0..24).map(|id| cache_row(id, 0, "row")).collect();
        let response = crate::row_state::HistoryRows {
            buffer: 1,
            epoch: 4,
            start: 0,
            request_id: destination_id,
            available_start: 0,
            cols: 1,
            rows: destination_rows,
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&response).unwrap())
            .unwrap();

        let current = renderer.take_history_fetch_request().unwrap();
        assert_eq!(
            u64::from_be_bytes(current[16..24].try_into().unwrap()),
            9_900
        );
        assert_eq!(u32::from_be_bytes(current[24..28].try_into().unwrap()), 24);
        let current_id = u64::from_be_bytes(current[28..36].try_into().unwrap());
        let current_rows = (9_900..9_924).map(|id| cache_row(id, 0, "row")).collect();
        let response = crate::row_state::HistoryRows {
            buffer: 1,
            epoch: 4,
            start: 9_900,
            request_id: current_id,
            available_start: 0,
            cols: 1,
            rows: current_rows,
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&response).unwrap())
            .unwrap();

        assert!(renderer.test_cached_history_row(1, 0).is_some());
        assert!(renderer.test_cached_history_row(1, 23).is_some());
        assert!(!renderer.history_fetch_pending());
        assert!(renderer.history_prefetch_ranges.is_empty());
        assert!(renderer.take_history_fetch_request().is_none());
    }

    #[test]
    fn staged_history_fetches_fill_viewport_before_older_rows_and_stop_at_gaps() {
        let mut renderer = Renderer::default();
        renderer.set_history_rows_supported(true);
        let frame = history_test_frame(4, 2_000, 100, 1, false, true, Vec::new());
        renderer.row_screens.insert(1, frame.clone());
        renderer.history_cache_epochs.insert(1, (4, 100, 1, false));
        renderer.request_history_before(1, &frame, 1_000);
        let apply = |renderer: &mut Renderer, request: &[u8], start: u64, count: usize| {
            let request_id = u64::from_be_bytes(request[28..36].try_into().unwrap());
            let rows = (start..start + count as u64)
                .map(|id| cache_row(id, 0, "row"))
                .collect();
            let response = crate::row_state::HistoryRows {
                buffer: 1,
                epoch: 4,
                start,
                request_id,
                available_start: 0,
                cols: 1,
                rows,
            };
            renderer
                .apply_history_rows(&crate::row_state::encode_history_rows(&response).unwrap())
                .unwrap();
        };

        let viewport_page = renderer.take_history_fetch_request().unwrap();
        assert_eq!(
            u64::from_be_bytes(viewport_page[16..24].try_into().unwrap()),
            1_000
        );
        assert_eq!(
            u32::from_be_bytes(viewport_page[24..28].try_into().unwrap()),
            64
        );
        apply(&mut renderer, &viewport_page, 1_000, 64);

        let viewport_tail = renderer.take_history_fetch_request().unwrap();
        assert_eq!(
            u64::from_be_bytes(viewport_tail[16..24].try_into().unwrap()),
            1_064
        );
        assert_eq!(
            u32::from_be_bytes(viewport_tail[24..28].try_into().unwrap()),
            36
        );
        apply(&mut renderer, &viewport_tail, 1_064, 36);

        let older_prefetch = renderer.take_history_fetch_request().unwrap();
        assert_eq!(
            u64::from_be_bytes(older_prefetch[16..24].try_into().unwrap()),
            936
        );
        assert_eq!(
            u32::from_be_bytes(older_prefetch[24..28].try_into().unwrap()),
            64
        );
        apply(&mut renderer, &older_prefetch, 936, 64);
        assert!(!renderer.history_fetch_pending());
        assert!(renderer.history_prefetch_ranges.is_empty());
        assert!(renderer.take_history_fetch_request().is_none());

        let mut unavailable = Renderer::default();
        unavailable.set_history_rows_supported(true);
        let frame = history_test_frame(2, 12, 3, 1, false, true, Vec::new());
        unavailable.row_screens.insert(1, frame.clone());
        unavailable.history_cache_epochs.insert(1, (2, 3, 1, false));
        unavailable.request_history_before(1, &frame, 10);
        let request = unavailable.take_history_fetch_request().unwrap();
        let response = crate::row_state::HistoryRows {
            buffer: 1,
            epoch: 2,
            start: 5,
            request_id: u64::from_be_bytes(request[28..36].try_into().unwrap()),
            available_start: 5,
            cols: 1,
            rows: vec![cache_row(5, 0, "row")],
        };
        unavailable
            .apply_history_rows(&crate::row_state::encode_history_rows(&response).unwrap())
            .unwrap();
        unavailable.advance_history_prefetch();
        assert!(!unavailable.history_fetch_pending());
        assert!(unavailable.history_prefetch_ranges.is_empty());
        assert!(unavailable.take_history_fetch_request().is_none());
    }

    #[test]
    fn cold_scroll_fetch_prefetches_back_and_through_the_viewport() {
        let mut renderer = Renderer::default();
        renderer.set_history_rows_supported(true);
        let frame = history_test_frame(
            4,
            12,
            2,
            1,
            false,
            true,
            vec![cache_row(12, 0, "x"), cache_row(13, 1, "y")],
        );
        renderer.row_screens.insert(1, frame.clone());
        renderer.history_cache_epochs.insert(1, (4, 2, 1, false));
        renderer.request_history_before(1, &frame, 10);

        let request = renderer.take_history_fetch_request().unwrap();
        assert_eq!(u64::from_be_bytes(request[16..24].try_into().unwrap()), 0);
        assert_eq!(u32::from_be_bytes(request[24..28].try_into().unwrap()), 12);
        assert!(renderer.take_history_fetch_request().is_none());
        let request_id = u64::from_be_bytes(request[28..36].try_into().unwrap());
        let rows = (0..12).map(|id| cache_row(id, 0, "row")).collect();
        let response = crate::row_state::HistoryRows {
            buffer: 1,
            epoch: 4,
            start: 0,
            request_id,
            available_start: 0,
            cols: 1,
            rows,
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&response).unwrap())
            .unwrap();
        for id in 0..12 {
            assert!(renderer.test_cached_history_row(1, id).is_some());
        }
        assert!(!renderer.history_fetch_pending());
    }

    #[test]
    fn history_range_fetch_is_forward_bounded_and_skips_cached_rows() {
        let mut renderer = Renderer::default();
        renderer.set_history_rows_supported(true);
        let frame = history_test_frame(
            4,
            2_000,
            2,
            1,
            false,
            true,
            vec![cache_row(2_000, 0, "x"), cache_row(2_001, 1, "y")],
        );
        renderer
            .history_cache
            .entry(1)
            .or_default()
            .insert(1_900, cache_row(1_900, 0, "cached"));
        renderer.request_history_range(1, &frame, 1_900, 4);
        let request = renderer.take_history_fetch_request().unwrap();
        assert_eq!(
            u64::from_be_bytes(request[16..24].try_into().unwrap()),
            1_901
        );
        assert_eq!(u32::from_be_bytes(request[24..28].try_into().unwrap()), 3);
    }

    #[test]
    fn history_response_before_available_start_stops_prediction_fetch() {
        let mut renderer = Renderer::default();
        renderer.set_history_rows_supported(true);
        let frame = history_test_frame(
            4,
            30,
            2,
            1,
            false,
            true,
            vec![cache_row(30, 0, "x"), cache_row(31, 1, "y")],
        );
        renderer.row_screens.insert(1, frame);
        renderer.history_fetch_pending = Some((1, 4, 10, 4, 7));
        renderer.history_fetch_sent = true;
        let response = crate::row_state::HistoryRows {
            buffer: 1,
            request_id: 7,
            epoch: 4,
            start: 10,
            available_start: 12,
            cols: 1,
            rows: Vec::new(),
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&response).unwrap())
            .unwrap();
        assert!(!renderer.history_fetch_pending());
        assert!(renderer.test_cached_history_row(1, 10).is_none());
    }

    #[test]
    fn same_epoch_checkpoint_replaces_old_live_interval_but_keeps_history() {
        let mut renderer = Renderer::default();
        let initial = history_test_frame(
            4,
            10,
            2,
            1,
            false,
            true,
            vec![cache_row(10, 0, "a"), cache_row(11, 1, "b")],
        );
        renderer
            .apply_row_frame(crate::server::ROW_CHECKPOINT, initial)
            .unwrap();
        renderer
            .history_cache
            .get_mut(&1)
            .unwrap()
            .insert(8, cache_row(8, 0, "history"));
        let recovered = history_test_frame(
            4,
            11,
            2,
            1,
            false,
            true,
            vec![cache_row(11, 0, "new"), cache_row(12, 1, "current")],
        );
        renderer
            .apply_row_frame(crate::server::ROW_CHECKPOINT, recovered)
            .unwrap();
        assert_eq!(
            renderer.test_cached_history_row(1, 8).unwrap().cells[0].contents,
            "history"
        );
        assert!(renderer.test_cached_history_row(1, 10).is_none());
        assert!(renderer.test_cached_history_row(1, 11).is_none());
    }
    #[test]
    fn same_range_stale_history_response_cannot_replace_new_request() {
        let mut renderer = Renderer::default();
        renderer.set_history_rows_supported(true);
        let frame = history_test_frame(
            4,
            30,
            2,
            1,
            false,
            true,
            vec![cache_row(30, 0, "x"), cache_row(31, 1, "y")],
        );
        renderer.row_screens.insert(1, frame.clone());
        renderer.request_history_before(1, &frame, 10);
        let first = renderer.take_history_fetch_request().unwrap();
        let first_id = u64::from_be_bytes(first[28..36].try_into().unwrap());
        renderer.cancel_history_fetch();
        renderer.request_history_before(1, &frame, 10);
        let second = renderer.take_history_fetch_request().unwrap();
        let second_id = u64::from_be_bytes(second[28..36].try_into().unwrap());
        assert_ne!(first_id, second_id);

        let stale = crate::row_state::HistoryRows {
            buffer: 1,
            request_id: first_id,
            epoch: 4,
            start: 10,
            available_start: 0,
            cols: 1,
            rows: vec![cache_row(10, 0, "stale")],
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&stale).unwrap())
            .unwrap();
        assert!(renderer.history_fetch_pending());
        assert!(renderer.test_cached_history_row(1, 10).is_none());

        let current = crate::row_state::HistoryRows {
            request_id: second_id,
            start: 0,
            rows: (0..12)
                .map(|id| {
                    if id == 10 {
                        cache_row(id, 0, "current")
                    } else {
                        cache_row(id, 0, " ")
                    }
                })
                .collect(),
            ..stale
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&current).unwrap())
            .unwrap();
        assert_eq!(
            renderer.test_cached_history_row(1, 10).unwrap().cells[0].contents,
            "current"
        );
    }
    #[test]
    fn history_row_identity_conflict_is_rejected_without_cache_mutation() {
        let mut renderer = Renderer::default();
        renderer.set_history_rows_supported(true);
        let frame = history_test_frame(
            4,
            30,
            2,
            1,
            false,
            true,
            vec![cache_row(30, 0, "x"), cache_row(31, 1, "y")],
        );
        renderer.row_screens.insert(1, frame.clone());
        renderer.request_history_before(1, &frame, 11);
        let conflict = crate::row_state::HistoryRows {
            buffer: 1,
            epoch: 4,
            start: 10,
            request_id: 1,
            available_start: 0,
            cols: 1,
            rows: vec![cache_row(11, 0, "conflict")],
        };
        let superseded = crate::row_state::HistoryRows {
            request_id: 2,
            ..conflict.clone()
        };
        let stale_payload = serde_json::to_vec(&superseded).unwrap();
        renderer.apply_history_rows(&stale_payload).unwrap();
        assert!(renderer.history_fetch_pending());
        let payload = serde_json::to_vec(&conflict).unwrap();
        assert!(renderer.apply_history_rows(&payload).is_err());
        assert!(renderer.test_cached_history_row(1, 11).is_none());
        assert!(!renderer.history_fetch_pending());
    }
    #[test]
    fn recovery_checkpoint_cancels_dropped_fetch_and_allows_retry() {
        let mut renderer = Renderer::default();
        renderer.set_history_rows_supported(true);
        let frame = history_test_frame(
            4,
            30,
            2,
            1,
            false,
            true,
            vec![cache_row(30, 0, "x"), cache_row(31, 1, "y")],
        );
        renderer.row_screens.insert(1, frame.clone());
        renderer
            .history_cache
            .entry(1)
            .or_default()
            .insert(10, cache_row(10, 0, "stale"));
        renderer.history_fetch_pending = Some((2, 4, 10, 20, 1));
        renderer.history_fetch_sent = true;
        renderer.cancel_history_fetch();

        renderer
            .apply_row_frame(crate::server::ROW_CHECKPOINT, frame)
            .unwrap();
        assert!(!renderer.history_fetch_pending());
        assert!(!renderer.history_fetch_sent);
        assert!(renderer.test_cached_history_row(1, 10).is_none());
        let frame = renderer.row_screens.get(&1).unwrap().clone();
        renderer.request_history_before(1, &frame, 10);
        assert!(renderer.history_fetch_pending());
        assert!(renderer.take_history_fetch_request().is_some());
    }

    #[test]
    fn history_cache_keeps_two_thousand_rows_per_buffer_and_not_screen_rows() {
        let mut renderer = Renderer::default();
        for buffer in [1, 2] {
            let frame = history_test_frame(
                8,
                2200,
                2,
                1,
                false,
                true,
                vec![
                    cache_row(2200, 0, "screen-a"),
                    cache_row(2201, 1, "screen-b"),
                ],
            );
            renderer.row_screens.insert(
                buffer,
                crate::row_state::RowFrame {
                    buffer,
                    ..frame.clone()
                },
            );
            renderer.remember_history_rows(&crate::row_state::RowFrame { buffer, ..frame });
            for start in (0..2200u64).step_by(256) {
                let end = (start + 256).min(2200);
                let observed = crate::row_state::ObservedHistoryRows {
                    buffer,
                    epoch: 8,
                    start,
                    end,
                    cols: 1,
                    rows: (start..end).map(|id| cache_row(id, 0, "history")).collect(),
                };
                renderer
                    .apply_observed_history(
                        &crate::row_state::encode_observed_history(&observed).unwrap(),
                    )
                    .unwrap();
            }
        }

        for buffer in [1, 2] {
            let cache = renderer.history_cache.get(&buffer).unwrap();
            assert_eq!(cache.len(), MAX_CACHED_HISTORY_ROWS_PER_BUFFER);
            assert!(renderer.test_cached_history_row(buffer, 199).is_none());
            assert!(renderer.test_cached_history_row(buffer, 200).is_some());
            assert!(renderer.test_cached_history_row(buffer, 2199).is_some());
            assert!(renderer.test_cached_history_row(buffer, 2200).is_none());
            assert!(renderer.test_cached_history_row(buffer, 2201).is_none());
        }

        renderer.remember_history_rows(&history_test_frame(
            9,
            2203,
            2,
            1,
            false,
            true,
            vec![
                cache_row(2202, 0, "new epoch"),
                cache_row(2203, 1, "screen"),
            ],
        ));
        assert!(renderer.test_cached_history_row(1, 200).is_none());
        assert_eq!(
            renderer.test_cached_history_row(1, 2202).unwrap().cells[0].contents,
            "new epoch"
        );
        assert_eq!(
            renderer.history_cache.get(&2).unwrap().len(),
            MAX_CACHED_HISTORY_ROWS_PER_BUFFER
        );
    }

    #[test]
    fn history_cache_drops_rows_outside_server_retention() {
        let mut renderer = Renderer::default();
        renderer.set_history_rows_supported(true);
        let frame = history_test_frame(
            4,
            30,
            2,
            1,
            false,
            true,
            vec![cache_row(30, 0, "x"), cache_row(31, 1, "y")],
        );
        renderer.row_screens.insert(1, frame);
        renderer.history_cache.insert(
            1,
            (10..14).map(|id| (id, cache_row(id, 0, "old"))).collect(),
        );
        renderer.history_fetch_pending = Some((1, 4, 10, 4, 7));
        renderer.history_fetch_sent = true;
        let response = crate::row_state::HistoryRows {
            buffer: 1,
            request_id: 7,
            epoch: 4,
            start: 10,
            available_start: 12,
            cols: 1,
            rows: Vec::new(),
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&response).unwrap())
            .unwrap();
        assert!(renderer.test_cached_history_row(1, 10).is_none());
        assert!(renderer.test_cached_history_row(1, 11).is_none());
        assert!(renderer.test_cached_history_row(1, 12).is_some());
        assert!(renderer.test_cached_history_row(1, 13).is_some());
    }

    #[test]
    fn alternate_screen_and_resize_keep_current_screen_out_of_history_cache() {
        let mut renderer = Renderer::default();
        renderer.remember_history_rows(&history_test_frame(
            1,
            0,
            1,
            1,
            false,
            true,
            vec![cache_row(0, 0, "primary")],
        ));
        renderer.remember_history_rows(&history_test_frame(
            2,
            0,
            1,
            1,
            true,
            true,
            vec![cache_row(0, 0, "alternate")],
        ));
        assert!(renderer.test_cached_history_row(1, 0).is_none());
        assert!(renderer.test_cached_history_row(1, 0).is_none());
        renderer.remember_history_rows(&history_test_frame(
            3,
            0,
            1,
            2,
            false,
            true,
            vec![cache_row(0, 0, "resized")],
        ));
        assert!(renderer.test_cached_history_row(1, 0).is_none());
    }
    #[test]
    fn missing_history_motion_requests_one_bounded_range_without_retrying_input() {
        let mut renderer = ready_prediction_renderer();
        renderer.set_history_rows_supported(true);
        renderer.predict_cursor_bytes(b"k", 1);
        let request = renderer.take_history_fetch_request().unwrap();
        assert_eq!(u64::from_be_bytes(request[0..8].try_into().unwrap()), 1);
        assert_eq!(u64::from_be_bytes(request[8..16].try_into().unwrap()), 2);
        assert_eq!(u64::from_be_bytes(request[16..24].try_into().unwrap()), 0);
        assert_eq!(u32::from_be_bytes(request[24..28].try_into().unwrap()), 12);
        assert!(renderer.history_fetch_pending());
        assert!(renderer.take_history_fetch_request().is_none());
        let request_id = u64::from_be_bytes(request[28..36].try_into().unwrap());
        let rows = (0..12).map(|id| {
            let mut row = cache_row(id, 0, " ");
            row.cells
                .extend((0..3).map(|_| row_cell(" ", false, false)));
            row
        });
        let response = crate::row_state::HistoryRows {
            buffer: 1,
            epoch: 2,
            start: 0,
            request_id,
            available_start: 0,
            cols: 4,
            rows: rows.collect(),
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&response).unwrap())
            .unwrap();
        assert_eq!(renderer.pending_cursor_predictions.len(), 1);
        assert_eq!(
            renderer.pending_cursor_predictions.front().unwrap().bytes,
            b"k"
        );
        assert_eq!(
            renderer.cursor_overlay,
            Some((1, crate::vim::Position { row: 11, col: 0 }))
        );
        assert!(!renderer.history_fetch_pending());
    }
    #[test]
    fn pending_history_prediction_recovers_after_causal_prefix_is_fenced() {
        let mut renderer = ready_prediction_renderer();
        renderer.set_history_rows_supported(true);
        assert!(renderer.predict_cursor_bytes(b"l", 1));
        renderer.acknowledge_cursor_prediction(1, 5);
        renderer.vim.get_mut(&1).unwrap().cursor_col = 1;
        sync_prediction_continuation(&mut renderer);
        renderer.commit_cursor_revision(5, false);

        assert!(!renderer.predict_cursor_bytes(b"k", 2));
        let request = renderer.take_history_fetch_request().unwrap();
        let request_id = u64::from_be_bytes(request[28..36].try_into().unwrap());
        renderer.vim_continuations.remove(&1);
        let rows = (0..12).map(|id| {
            let mut row = cache_row(id, 0, " ");
            row.cells
                .extend((0..3).map(|_| row_cell(" ", false, false)));
            row
        });
        let response = crate::row_state::HistoryRows {
            buffer: 1,
            epoch: 2,
            start: 0,
            request_id,
            available_start: 0,
            cols: 4,
            rows: rows.collect(),
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&response).unwrap())
            .unwrap();

        assert_eq!(renderer.pending_cursor_predictions.len(), 1);
        assert_eq!(renderer.cursor_overlay, None);
        let mut continuation = prediction_continuation();
        continuation.cursor = Some(crate::vim::Position { row: 12, col: 1 });
        install_prediction_continuation(&mut renderer, continuation);

        assert_eq!(
            renderer.cursor_overlay,
            Some((1, crate::vim::Position { row: 11, col: 1 }))
        );
        assert_eq!(renderer.pending_cursor_predictions.len(), 1);
        assert!(!renderer.history_fetch_pending());
    }
    fn prediction_view(app_control: bool) -> VimView {
        VimView {
            buffer: 1,
            mode: "normal".into(),
            cursor_row: 12,
            cursor_col: 0,
            selection: None,
            selection_anchor: None,
            yank_selection: None,
            yank_mode: None,
            selection_mode: None,
            matches: Vec::new(),
            active_match: None,
            prompt: None,
            search: String::new(),
            search_origin: None,
            prompt_direction: None,
            search_direction: None,
            app_control,
            history_len: 12,
            scrollback: 0,
            count: 0,
            operator_pending: None,
            operator_count_started: false,
            checkpoint_version: Some(1),
            continuation_version: Some(3),
            continuation_eligible: true,
            server_retained_history_start: 0,
            server_retained_history_end: 12,
            screen_start: 12,
            screen_end: 15,
        }
    }
    fn prediction_continuation() -> crate::vim::VimContinuation {
        let mut continuation = crate::vim::Vim::new().continuation();
        continuation.mode = crate::vim::Mode::Normal;
        continuation.cursor = Some(crate::vim::Position { row: 12, col: 0 });
        continuation
    }
    fn sync_prediction_continuation(renderer: &mut Renderer) {
        let Some(view) = renderer.vim.get(&1).cloned() else {
            return;
        };
        let Some(mut state) = renderer.vim_continuations.get(&1).cloned() else {
            return;
        };
        state.mode = match view.mode.as_str() {
            "insert" => crate::vim::Mode::Insert,
            "search" => crate::vim::Mode::Search,
            "visual" => crate::vim::Mode::Visual(crate::vim::VisualKind::Character),
            "visual-line" => crate::vim::Mode::Visual(crate::vim::VisualKind::Line),
            "visual-block" => crate::vim::Mode::Visual(crate::vim::VisualKind::Block),
            _ => crate::vim::Mode::Normal,
        };
        state.cursor = Some(crate::vim::Position {
            row: view.cursor_row,
            col: view.cursor_col,
        });
        state.anchor = view
            .selection_anchor
            .map(|(row, col)| crate::vim::Position { row, col });
        state.count = view.count;
        state.prompt = view.prompt.clone().unwrap_or_default();
        state.search = view.search.clone();
        state.search_origin = view
            .search_origin
            .map(|(row, col)| crate::vim::Position { row, col });
        install_prediction_continuation(renderer, state);
    }

    fn install_prediction_continuation(
        renderer: &mut Renderer,
        continuation: crate::vim::VimContinuation,
    ) {
        let mut payload = 1_u64.to_be_bytes().to_vec();
        payload.extend(serde_json::to_vec(&continuation).unwrap());
        renderer.apply_vim_continuation(&payload).unwrap();
    }

    fn ready_prediction_renderer() -> Renderer {
        let mut renderer = Renderer::default();
        renderer.set_continuation_version_supported(true);
        renderer.snapshot = Some(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 1 },
            focused_window: 1,
            active_buffer: Some(1),
            buffers: vec![1],
            buffer_names: HashMap::new(),
        });
        renderer
            .apply_frame(
                INITIAL_CHECKPOINT,
                &serde_json::to_vec(&serde_json::json!({
                    "buffer": 1,
                    "mode": "normal",
                    "cursor_row": 12,
                    "cursor_col": 0,
                    "selection": null,
                    "matches": [],
                    "active_match": null,
                    "prompt": null,
                    "app_control": false,
                    "history_len": 12,
                    "scrollback": 0,
                    "checkpoint_version": 1,
                    "continuation_version": 3,
                    "continuation_eligible": true,
                    "server_retained_history_start": 0,
                    "server_retained_history_end": 12,
                    "screen_start": 12,
                    "screen_end": 15
                }))
                .unwrap(),
            )
            .unwrap();
        install_prediction_continuation(&mut renderer, prediction_continuation());
        renderer.row_screens.insert(
            1,
            crate::row_state::RowFrame {
                buffer: 1,
                epoch: 2,
                origin: 12,
                rows: 3,
                cols: 4,
                alternate: false,
                cursor_row: 0,
                cursor_col: 0,
                cursor_visible: true,
                bracketed_paste: false,
                checkpoint: true,
                cells: (0u16..3)
                    .map(|index| crate::row_state::RowRecord {
                        id: 12 + u64::from(index),
                        index,
                        wrapped: false,
                        start_col: 0,
                        cells: (0..4).map(|_| row_cell(" ", false, false)).collect(),
                    })
                    .collect(),
            },
        );
        renderer.history_cache_epochs.insert(1, (2, 3, 4, false));
        renderer.cursor_prediction_ready = true;
        renderer
    }

    #[test]
    fn cached_insert_alt_scrolls_predict_before_ack_with_shared_vim_state() {
        let mut renderer = ready_prediction_renderer();
        renderer.vim.get_mut(&1).unwrap().mode = "insert".into();
        sync_prediction_continuation(&mut renderer);
        renderer.history_cache.insert(
            1,
            (0..12)
                .map(|id| {
                    let mut row = cache_row(id, 0, " ");
                    row.cells
                        .extend((0..3).map(|_| row_cell(" ", false, false)));
                    (id, row)
                })
                .collect(),
        );
        assert!(renderer.cursor_prediction_context_matches());

        assert!(renderer.predict_cursor_bytes(b"\x1bd", 1));
        assert_eq!(renderer.pending_cursor_predictions.len(), 1);
        assert_eq!(
            renderer.cursor_overlay,
            Some((1, crate::vim::Position { row: 7, col: 0 }))
        );
        assert_eq!(renderer.predicted_mode, Some((1, crate::vim::Mode::Normal)));

        assert!(renderer.predict_cursor_bytes(b"\x1bf", 2));
        assert_eq!(renderer.pending_cursor_predictions.len(), 2);
        assert_eq!(
            renderer.cursor_overlay,
            Some((1, crate::vim::Position { row: 12, col: 0 }))
        );
    }

    #[test]
    fn shared_dispatcher_replays_search_from_continuation() {
        let mut renderer = ready_prediction_renderer();
        let view = renderer.vim.get_mut(&1).unwrap();
        view.mode = "search".into();
        view.prompt = Some(String::new());
        view.search_origin = Some((12, 0));
        view.prompt_direction = Some("forward".into());
        for cell in &mut renderer.row_screens.get_mut(&1).unwrap().cells[0].cells {
            cell.contents = "a".into();
        }
        renderer.history_cache.insert(
            1,
            (0..12)
                .map(|id| {
                    let mut row = cache_row(id, 0, " ");
                    row.cells
                        .extend((0..3).map(|_| row_cell(" ", false, false)));
                    (id, row)
                })
                .collect(),
        );
        let mut state = prediction_continuation();
        state.mode = crate::vim::Mode::Search;
        state.prompt.clear();
        state.search_origin = Some(crate::vim::Position { row: 12, col: 0 });
        install_prediction_continuation(&mut renderer, state);
        assert!(renderer.cursor_prediction_context_matches());

        assert!(renderer.predict_cursor_bytes(b"a", 10));
        let predicted = renderer.predicted_search.as_ref().unwrap();
        assert_eq!(predicted.prompt.as_deref(), Some("a"));
        assert_eq!(predicted.cursor, crate::vim::Position { row: 12, col: 1 });
        assert_eq!(renderer.pending_cursor_predictions.len(), 1);
    }

    fn ready_visual_search_renderer() -> Renderer {
        let mut renderer = ready_prediction_renderer();
        let view = renderer.vim.get_mut(&1).unwrap();
        view.mode = "search".into();
        view.cursor_col = 1;
        view.selection = Some((12, 0, 12, 1));
        view.selection_anchor = Some((12, 0));
        view.selection_mode = Some("visual".into());
        view.prompt = Some("needle".into());
        view.search_origin = Some((12, 0));
        view.prompt_direction = Some("forward".into());
        renderer.history_cache.insert(
            1,
            (0..12)
                .map(|id| {
                    let mut row = cache_row(id, 0, " ");
                    row.cells
                        .extend((0..3).map(|_| row_cell(" ", false, false)));
                    (id, row)
                })
                .collect(),
        );
        let mut continuation = prediction_continuation();
        continuation.mode = crate::vim::Mode::Search;
        continuation.return_mode = crate::vim::Mode::Visual(crate::vim::VisualKind::Character);
        continuation.anchor = Some(crate::vim::Position { row: 12, col: 0 });
        continuation.cursor = Some(crate::vim::Position { row: 12, col: 1 });
        continuation.prompt = "needle".into();
        continuation.search_origin = Some(crate::vim::Position { row: 12, col: 0 });
        install_prediction_continuation(&mut renderer, continuation);
        renderer
    }
    fn install_visual_search_matches(renderer: &mut Renderer) {
        let matches = vec![vec![crate::vim::Position { row: 13, col: 1 }]];
        renderer.vim.get_mut(&1).unwrap().matches = vec![vec![(13, 1)]];
        renderer.vim.get_mut(&1).unwrap().active_match = Some(0);
        renderer.vim_continuations.get_mut(&1).unwrap().matches = matches;
        renderer.vim_continuations.get_mut(&1).unwrap().active_match = Some(0);
    }

    #[test]
    fn visual_search_replay_projects_final_matches_and_selection_for_all_exits() {
        let mut confirmed = ready_visual_search_renderer();
        {
            let view = confirmed.vim.get_mut(&1).unwrap();
            view.prompt = Some("n".into());
            view.matches = vec![vec![(13, 0)]];
        }
        confirmed.vim_continuations.get_mut(&1).unwrap().prompt = "n".into();
        confirmed.row_screens.get_mut(&1).unwrap().cells[1].cells[1] = row_cell("n", false, false);
        assert!(confirmed.predict_cursor_bytes(b"\r", 8));
        assert!(confirmed.predict_cursor_bytes(b"h", 9));
        let search = confirmed.predicted_search.as_ref().unwrap();
        assert_eq!(search.matches, vec![vec![(13, 1)]]);
        assert_eq!(search.cursor, crate::vim::Position { row: 13, col: 0 });
        assert_eq!(search.active_match, None);
        assert!(search.visual_selection.is_some());

        let mut canceled_twice = ready_visual_search_renderer();
        assert!(canceled_twice.predict_cursor_bytes(b"\x1b", 9));
        assert!(canceled_twice.predict_cursor_bytes(b"\x1b", 10));
        assert!(canceled_twice.predict_flush_pending(10));
        assert_eq!(
            canceled_twice.predicted_mode,
            Some((1, crate::vim::Mode::Normal))
        );
        assert!(canceled_twice.predicted_visual.is_none());
        let search = canceled_twice.predicted_search.as_ref().unwrap();
        assert!(search.matches.is_empty());
        assert!(search.visual_selection.is_none());

        let mut reopened = ready_visual_search_renderer();
        install_visual_search_matches(&mut reopened);
        {
            let view = reopened.vim.get_mut(&1).unwrap();
            view.mode = "visual".into();
            view.prompt = None;
            view.prompt_direction = None;
        }
        {
            let continuation = reopened.vim_continuations.get_mut(&1).unwrap();
            continuation.mode = crate::vim::Mode::Visual(crate::vim::VisualKind::Character);
            continuation.return_mode = crate::vim::Mode::Normal;
            continuation.prompt.clear();
        }
        assert!(reopened.predict_cursor_bytes(b"/", 11));
        assert!(reopened.predict_cursor_bytes(b"\x1b", 12));
        assert_eq!(
            reopened.predicted_mode,
            Some((
                1,
                crate::vim::Mode::Visual(crate::vim::VisualKind::Character)
            ))
        );
        let search = reopened.predicted_search.as_ref().unwrap();
        assert!(search.matches.is_empty());
        assert!(search.visual_selection.is_some());
    }

    #[test]
    fn settled_visual_search_replays_prompt_and_close_keys_with_full_history() {
        for (bytes, expected_prompt, expected_mode) in [
            (&b"x"[..], Some("needlex"), crate::vim::Mode::Search),
            (&b"\x7f"[..], Some("needl"), crate::vim::Mode::Search),
            (
                &b"\r"[..],
                None,
                crate::vim::Mode::Visual(crate::vim::VisualKind::Character),
            ),
            (
                &b"\x1b"[..],
                None,
                crate::vim::Mode::Visual(crate::vim::VisualKind::Character),
            ),
        ] {
            let mut renderer = ready_visual_search_renderer();
            assert!(renderer.cursor_prediction_context_matches());
            assert!(renderer.predict_cursor_bytes(bytes, 1));
            assert_eq!(renderer.predicted_mode, Some((1, expected_mode)));
            if let Some(prompt) = expected_prompt {
                assert_eq!(
                    renderer
                        .predicted_search
                        .as_ref()
                        .and_then(|search| search.prompt.as_deref()),
                    Some(prompt)
                );
                assert_eq!(
                    renderer
                        .predicted_search
                        .as_ref()
                        .unwrap()
                        .visual_selection
                        .as_ref()
                        .unwrap()
                        .anchor,
                    crate::vim::Position { row: 12, col: 0 }
                );
            } else {
                assert_eq!(
                    renderer
                        .predicted_search
                        .as_ref()
                        .and_then(|search| search.prompt.as_deref()),
                    None
                );
                assert_eq!(
                    renderer.predicted_visual.as_ref().unwrap().anchor,
                    crate::vim::Position { row: 12, col: 0 }
                );
            }
        }
    }

    #[test]
    fn visual_search_escape_clears_match_highlights_before_ack_and_keeps_selection() {
        let mut renderer = ready_visual_search_renderer();
        let matches = vec![vec![crate::vim::Position { row: 13, col: 1 }]];
        {
            let view = renderer.vim.get_mut(&1).unwrap();
            view.matches = vec![vec![(13, 1)]];
            view.active_match = Some(0);
        }
        {
            let continuation = renderer.vim_continuations.get_mut(&1).unwrap();
            continuation.matches = matches;
            continuation.active_match = Some(0);
        }

        assert!(renderer.predict_cursor_bytes(b"\x1b", 7));
        assert!(
            renderer
                .predicted_search
                .as_ref()
                .unwrap()
                .matches
                .is_empty()
        );
        assert!(renderer.predicted_visual.is_some());

        let mut output = Vec::new();
        renderer.draw(&mut output, 20, 8).unwrap();
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(8).unwrap(),
            std::num::NonZeroU16::new(20).unwrap(),
            0,
        );
        terminal.process(&output);
        let screen = terminal.screen();
        assert_ne!(screen.cell(1, 1).unwrap().bgcolor(), VtColor::Rgb(4, 5, 6));
        assert_eq!(
            renderer.predicted_mode,
            Some((
                1,
                crate::vim::Mode::Visual(crate::vim::VisualKind::Character)
            ))
        );

        // No acknowledgement is applied: the predicted visual selection and
        // cleared search highlights must remain the rendered state.
        assert_eq!(renderer.vim.get(&1).unwrap().matches.len(), 1);
        assert_eq!(
            renderer.predicted_visual.unwrap().anchor,
            crate::vim::Position { row: 12, col: 0 }
        );
    }

    #[test]
    fn visual_search_prediction_fails_closed_on_selection_geometry_mismatch() {
        let mut renderer = ready_visual_search_renderer();
        renderer.vim.get_mut(&1).unwrap().selection = Some((12, 0, 12, 2));
        assert!(!renderer.cursor_prediction_context_matches());
        assert!(!renderer.predict_cursor_bytes(b"x", 1));
        assert!(renderer.predicted_search.is_none());
        assert!(renderer.pending_cursor_predictions.is_empty());

        let mut renderer = ready_visual_search_renderer();
        renderer.vim_continuations.get_mut(&1).unwrap().return_mode = crate::vim::Mode::Normal;
        assert!(!renderer.cursor_prediction_context_matches());
    }
    fn ready_search_navigation_renderer(version: u16) -> Renderer {
        let mut renderer = ready_prediction_renderer();
        let matches = vec![
            vec![crate::vim::Position { row: 0, col: 0 }],
            vec![crate::vim::Position { row: 6, col: 0 }],
            vec![crate::vim::Position { row: 12, col: 0 }],
        ];
        let mut continuation = prediction_continuation();
        continuation.search = "x".into();
        continuation.matches = matches.clone();
        continuation.active_match = Some(2);
        if version == 4 {
            let mut table = 1_u64.to_be_bytes().to_vec();
            table.extend(1_u64.to_be_bytes());
            table.extend(
                serde_json::to_vec(
                    &matches
                        .iter()
                        .map(|items| {
                            items
                                .iter()
                                .map(|position| (position.row, position.col))
                                .collect::<Vec<_>>()
                        })
                        .collect::<Vec<_>>(),
                )
                .unwrap(),
            );
            renderer
                .apply_frame(crate::server::VIM_MATCH_TABLE, &table)
                .unwrap();
            let checkpoint = serde_json::json!({
                "buffer": 1,
                "mode": "normal",
                "cursor_row": 12,
                "cursor_col": 0,
                "selection": null,
                "matches": [],
                "active_match": null,
                "prompt": null,
                "search": "x",
                "app_control": false,
                "history_len": 12,
                "scrollback": 0,
                "checkpoint_version": 1,
                "continuation_version": 4,
                "continuation_eligible": true,
                "server_retained_history_start": 0,
                "server_retained_history_end": 12,
                "screen_start": 12,
                "screen_end": 15,
                "match_generation": 1
            });
            renderer
                .apply_frame(
                    crate::server::INITIAL_CHECKPOINT,
                    &serde_json::to_vec(&checkpoint).unwrap(),
                )
                .unwrap();
            renderer
                .apply_frame(VIM_STATE, &serde_json::to_vec(&checkpoint).unwrap())
                .unwrap();
            let mut continuation_value = serde_json::to_value(continuation).unwrap();
            continuation_value["match_generation"] = serde_json::json!(1);
            let mut payload = 1_u64.to_be_bytes().to_vec();
            payload.extend(serde_json::to_vec(&continuation_value).unwrap());
            renderer.apply_vim_continuation(&payload).unwrap();
        } else {
            let view = renderer.vim.get_mut(&1).unwrap();
            view.search = "x".into();
            view.matches = vec![vec![(12, 0)]];
            view.active_match = Some(0);
            install_prediction_continuation(&mut renderer, continuation);
        }
        renderer.history_cache.insert(
            1,
            (0..12)
                .map(|id| {
                    let mut row = cache_row(id, 0, "x");
                    row.cells
                        .extend((0..3).map(|_| row_cell(" ", false, false)));
                    (id, row)
                })
                .collect(),
        );
        renderer
    }

    #[test]
    fn backward_search_predicts_wrapped_match_from_cursor() {
        for version in [3, 4] {
            let mut renderer = ready_search_navigation_renderer(version);
            renderer.vim.get_mut(&1).unwrap().cursor_col = 1;
            renderer.vim.get_mut(&1).unwrap().active_match = None;
            renderer.vim_continuations.get_mut(&1).unwrap().cursor =
                Some(crate::vim::Position { row: 12, col: 1 });
            renderer.row_screens.get_mut(&1).unwrap().cells[2].cells[1].contents = "a".into();
            let continuation = renderer.vim_continuations.get(&1).unwrap();
            assert_eq!(continuation.active_match, Some(2), "version {version}");
            assert_eq!(continuation.matches.len(), 3, "version {version}");
            assert!(
                renderer.cursor_prediction_context_matches(),
                "version {version}"
            );
            assert!(
                renderer.predict_cursor_bytes(b"?a\r", 1),
                "version {version}"
            );
            assert_eq!(
                renderer.cursor_overlay,
                Some((1, crate::vim::Position { row: 14, col: 1 })),
                "version {version}"
            );
            assert!(renderer.predicted_search.is_none(), "version {version}");
        }
    }

    #[test]
    fn normal_search_navigation_replays_only_with_matching_cached_matches() {
        for version in [3, 4] {
            for (key, row) in [(b'n', 0), (b'N', 6), (b',', 0), (b';', 6)] {
                let mut renderer = ready_search_navigation_renderer(version);
                assert!(
                    renderer.cursor_prediction_context_matches(),
                    "version {version}"
                );
                assert!(
                    renderer.predict_cursor_bytes(&[key], 1),
                    "version {version}, key {}",
                    key as char
                );
                assert_eq!(
                    renderer.cursor_overlay.unwrap().1.row,
                    row,
                    "version {version}, key {}",
                    key as char
                );
            }

            let mut renderer = ready_search_navigation_renderer(version);
            renderer.vim_continuations.remove(&1);
            assert!(!renderer.cursor_prediction_context_matches());
            renderer.predict_cursor_bytes(b"n", 1);
            assert!(renderer.pending_cursor_predictions.is_empty());

            let mut renderer = ready_search_navigation_renderer(version);
            renderer.vim.get_mut(&1).unwrap().matches.clear();
            assert!(!renderer.cursor_prediction_context_matches());
            renderer.predict_cursor_bytes(b"n", 1);
            assert!(renderer.pending_cursor_predictions.is_empty());
        }
    }

    #[test]
    fn retiring_input_waits_for_authoritative_state_before_replaying_next_motion() {
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"l", 1));
        assert!(renderer.predict_cursor_bytes(b"l", 2));
        renderer.record_cursor_prediction_ack(1, 6);

        renderer.vim.get_mut(&1).unwrap().cursor_col = 1;
        sync_prediction_continuation(&mut renderer);
        renderer.commit_cursor_revision(6, false);

        assert_eq!(renderer.pending_cursor_predictions.len(), 1);
        assert_eq!(
            renderer
                .pending_cursor_predictions
                .front()
                .unwrap()
                .sequence,
            2
        );
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 2);
    }

    #[test]
    fn search_prompt_open_and_space_are_predicted() {
        let mut renderer = ready_prediction_renderer();
        renderer.vim.get_mut(&1).unwrap().mode = "normal".into();
        let row = &mut renderer.row_screens.get_mut(&1).unwrap().cells[0];
        for (cell, contents) in row.cells.iter_mut().zip(["a", " ", "b", " "]) {
            cell.contents = contents.into();
        }
        renderer.history_cache.insert(
            1,
            (0..12)
                .map(|id| {
                    (
                        id,
                        crate::row_state::RowRecord {
                            id,
                            index: 0,
                            wrapped: false,
                            start_col: 0,
                            cells: (0..4).map(|_| row_cell(" ", false, false)).collect(),
                        },
                    )
                })
                .collect(),
        );
        assert!(renderer.predict_cursor_bytes(b"/", 1));
        assert_eq!(
            renderer
                .predicted_search
                .as_ref()
                .unwrap()
                .prompt
                .as_deref(),
            Some("")
        );
        assert!(renderer.predict_cursor_bytes(b"a b", 2));
        assert_eq!(
            renderer
                .predicted_search
                .as_ref()
                .unwrap()
                .prompt
                .as_deref(),
            Some("a b")
        );
    }

    #[test]
    fn closing_search_suppresses_authoritative_prompt_until_ack() {
        let mut renderer = ready_prediction_renderer();
        let view = renderer.vim.get_mut(&1).unwrap();
        view.mode = "search".into();
        view.prompt = Some("old".into());
        view.prompt_direction = Some("forward".into());
        let mut state = prediction_continuation();
        state.mode = crate::vim::Mode::Search;
        state.prompt = "old".into();
        state.search_origin = Some(crate::vim::Position { row: 12, col: 0 });
        install_prediction_continuation(&mut renderer, state);

        assert!(renderer.predict_cursor_bytes(b"\x1b", 5));
        assert_eq!(renderer.predicted_search.as_ref().unwrap().prompt, None);
        let mut output = Vec::new();
        renderer.draw(&mut output, 20, 8).unwrap();
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(8).unwrap(),
            std::num::NonZeroU16::new(20).unwrap(),
            0,
        );
        terminal.process(&output);
        let row: String = (0..20)
            .flat_map(|col| terminal.screen().cell(0, col).unwrap().contents().chars())
            .collect();
        assert!(!row.contains("old"));

        renderer.record_cursor_prediction_ack(5, 6);
        renderer.vim.get_mut(&1).unwrap().mode = "normal".into();
        renderer.vim.get_mut(&1).unwrap().prompt = None;
        sync_prediction_continuation(&mut renderer);
        renderer.commit_cursor_revision(6, false);
        assert!(renderer.pending_cursor_predictions.is_empty());
        assert!(renderer.predicted_search.is_none());
    }

    #[test]
    fn entering_insert_uses_live_pty_cursor_until_authoritative_ack() {
        let mut renderer = ready_prediction_renderer();
        renderer.history_offsets.insert(1, 6);
        renderer.history_cache.insert(
            1,
            (0..12).map(|id| (id, cache_row(id, 0, "    "))).collect(),
        );
        {
            let frame = renderer.row_screens.get_mut(&1).unwrap();
            frame.cursor_row = 2;
            frame.cursor_col = 3;
        }

        assert!(renderer.predict_cursor_bytes(b"i", 1));
        assert_eq!(renderer.predicted_mode, Some((1, crate::vim::Mode::Insert)));
        assert_eq!(renderer.cursor_overlay, None);
        assert_eq!(renderer.cursor_viewport_top, Some((1, 2, 12)));

        let mut output = Vec::new();
        renderer.draw(&mut output, 20, 8).unwrap();
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(8).unwrap(),
            std::num::NonZeroU16::new(20).unwrap(),
            0,
        );
        terminal.process(&output);
        let placement = renderer.snapshot.as_ref().unwrap().geometry(20, 8).windows[0];
        let frame = renderer.row_screens.get(&1).unwrap();
        let (left, top, _, _) = centered_origin(placement.rect, (frame.rows, frame.cols));
        assert_eq!(
            terminal.screen().cursor_position(),
            (top + frame.cursor_row, left + frame.cursor_col)
        );

        renderer.record_cursor_prediction_ack(1, 6);
        renderer.vim.get_mut(&1).unwrap().mode = "insert".into();
        sync_prediction_continuation(&mut renderer);
        renderer.commit_cursor_revision(6, false);
        assert!(renderer.pending_cursor_predictions.is_empty());
        assert_eq!(renderer.cursor_overlay, None);
        assert_eq!(renderer.predicted_mode, None);
    }

    #[test]
    fn visual_yank_keeps_selection_preview_without_stale_insert_cursor() {
        let mut renderer = ready_prediction_renderer();
        renderer.history_cache.insert(
            1,
            (0..12)
                .map(|id| {
                    let mut row = cache_row(id, 0, " ");
                    row.cells
                        .extend((0..3).map(|_| row_cell(" ", false, false)));
                    (id, row)
                })
                .collect(),
        );
        renderer.history_offsets.insert(1, 6);
        renderer.vim.get_mut(&1).unwrap().cursor_row = 8;
        renderer.vim.get_mut(&1).unwrap().cursor_col = 3;
        renderer.row_screens.get_mut(&1).unwrap().cursor_col = 3;
        let mut continuation = prediction_continuation();
        continuation.cursor = Some(crate::vim::Position { row: 8, col: 3 });
        install_prediction_continuation(&mut renderer, continuation);

        let changed = renderer.predict_cursor_bytes(b"v2hy", 1);
        assert!(
            changed,
            "overlay={:?}, visual={:?}, mode={:?}, suspended={}",
            renderer.cursor_overlay,
            renderer.predicted_visual,
            renderer.predicted_mode,
            renderer.cursor_prediction_suspended
        );
        let preview = renderer.predicted_visual.unwrap();
        assert!(preview.yank_pending);
        assert_eq!((preview.anchor.col, preview.cursor.col), (3, 1));
        assert_eq!(renderer.cursor_overlay, None);
        assert_eq!(renderer.cursor_viewport_top, Some((1, 2, 6)));

        let mut output = Vec::new();
        renderer.draw(&mut output, 20, 8).unwrap();
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(8).unwrap(),
            std::num::NonZeroU16::new(20).unwrap(),
            0,
        );
        terminal.process(&output);
        assert!(terminal.screen().hide_cursor());
        let placement = renderer.snapshot.as_ref().unwrap().geometry(20, 8).windows[0];
        let frame = renderer.row_screens.get(&1).unwrap();
        let (left, top, _, _) = centered_origin(placement.rect, (frame.rows, frame.cols));
        let screen = terminal.screen();
        let selected_row = top + 2;
        let background = |col| screen.cell(selected_row, left + col).unwrap().bgcolor();
        if !std::env::var("NO_COLOR").is_ok_and(|value| !value.is_empty()) {
            assert_eq!(background(0), VtColor::Rgb(1, 2, 3));
            assert_ne!(background(1), VtColor::Rgb(1, 2, 3));
            assert_ne!(background(2), VtColor::Rgb(1, 2, 3));
            assert_ne!(background(3), VtColor::Rgb(1, 2, 3));
        }
    }
    #[test]
    fn live_yank_flash_keeps_native_cursor_visible() {
        let mut renderer = ready_prediction_renderer();
        renderer.vim.get_mut(&1).unwrap().cursor_col = 3;
        renderer.row_screens.get_mut(&1).unwrap().cursor_col = 3;
        sync_prediction_continuation(&mut renderer);

        assert!(renderer.predict_cursor_bytes(b"v2hy", 1));
        assert_eq!(renderer.cursor_viewport_top, Some((1, 2, 12)));

        let mut output = Vec::new();
        renderer.draw(&mut output, 20, 8).unwrap();
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(8).unwrap(),
            std::num::NonZeroU16::new(20).unwrap(),
            0,
        );
        terminal.process(&output);
        assert!(!terminal.screen().hide_cursor());
    }

    #[test]
    fn normal_to_visual_entry_predicts_one_cell_and_visual_context() {
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"v", 1));
        assert_eq!(
            renderer.predicted_visual,
            Some(PredictedVisual {
                buffer: 1,
                anchor: crate::vim::Position { row: 12, col: 0 },
                cursor: crate::vim::Position { row: 12, col: 0 },
                mode: "visual",
                yank_pending: false,
            })
        );
        assert_eq!(renderer.input_context(), InputContext::Visual);

        assert!(renderer.predict_cursor_bytes(b"3l", 2));
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 3);
        assert_eq!(renderer.predicted_visual.unwrap().cursor.col, 3);
    }
    #[test]
    fn page_down_frame_and_following_normal_binding_replay_as_frames() {
        let mut renderer = ready_prediction_renderer();
        renderer.history_cache.insert(
            1,
            (0..12)
                .map(|id| {
                    let mut row = cache_row(id, 0, " ");
                    row.cells
                        .extend((0..3).map(|_| row_cell(" ", false, false)));
                    (id, row)
                })
                .collect(),
        );
        renderer.history_offsets.insert(1, 6);

        assert!(renderer.predict_cursor_bytes(b"\x1b[6~", 1));
        assert!(renderer.predict_cursor_bytes(b"v", 2));

        assert_eq!(renderer.pending_cursor_predictions.len(), 2);
        assert_eq!(renderer.pending_cursor_predictions[0].bytes, b"\x1b[6~");
        assert_eq!(renderer.pending_cursor_predictions[1].bytes, b"v");
        assert_eq!(renderer.input_context(), InputContext::Visual);
        assert_eq!(
            renderer.predicted_mode,
            Some((
                1,
                crate::vim::Mode::Visual(crate::vim::VisualKind::Character)
            ))
        );
    }

    #[test]
    fn visual_entry_keeps_historical_cursor_viewport() {
        let mut renderer = ready_prediction_renderer();
        renderer.history_cache.insert(
            1,
            (0..12)
                .map(|id| {
                    let mut row = cache_row(id, 0, " ");
                    row.cells
                        .extend((0..3).map(|_| row_cell(" ", false, false)));
                    (id, row)
                })
                .collect(),
        );
        renderer.history_offsets.insert(1, 6);
        renderer.vim.get_mut(&1).unwrap().cursor_row = 8;
        let mut continuation = prediction_continuation();
        continuation.cursor = Some(crate::vim::Position { row: 8, col: 0 });
        install_prediction_continuation(&mut renderer, continuation);

        assert!(renderer.predict_cursor_bytes(b"v", 1));

        assert_eq!(renderer.predicted_visual.unwrap().anchor.row, 8);
        assert_eq!(renderer.predicted_visual.unwrap().cursor.row, 8);
        assert_eq!(renderer.cursor_viewport_top, Some((1, 2, 6)));
    }
    #[test]
    fn ignored_normal_keys_do_not_force_the_live_viewport() {
        for key in [b'a', b'A', b'I', b'o', b'O'] {
            let mut renderer = ready_prediction_renderer();
            renderer.history_cache.insert(
                1,
                (0..12)
                    .map(|id| {
                        let mut row = cache_row(id, 0, " ");
                        row.cells
                            .extend((0..3).map(|_| row_cell(" ", false, false)));
                        (id, row)
                    })
                    .collect(),
            );
            renderer.history_offsets.insert(1, 6);
            renderer.vim.get_mut(&1).unwrap().cursor_row = 8;
            let mut continuation = prediction_continuation();
            continuation.cursor = Some(crate::vim::Position { row: 8, col: 0 });
            install_prediction_continuation(&mut renderer, continuation);

            renderer.predict_cursor_bytes(&[key], 1);

            assert_eq!(renderer.predicted_mode, Some((1, crate::vim::Mode::Normal)));
            assert_eq!(renderer.cursor_viewport_top, Some((1, 2, 6)));
            assert_eq!(renderer.cursor_overlay.unwrap().1.row, 8);
        }
    }
    #[test]
    fn pending_normal_prefix_does_not_force_the_live_viewport() {
        let mut renderer = ready_prediction_renderer();
        renderer.history_cache.insert(
            1,
            (0..12)
                .map(|id| {
                    let mut row = cache_row(id, 0, " ");
                    row.cells
                        .extend((0..3).map(|_| row_cell(" ", false, false)));
                    (id, row)
                })
                .collect(),
        );
        renderer.history_offsets.insert(1, 6);
        renderer.vim.get_mut(&1).unwrap().cursor_row = 8;
        let mut continuation = prediction_continuation();
        continuation.cursor = Some(crate::vim::Position { row: 8, col: 0 });
        continuation.pending = "g".into();
        install_prediction_continuation(&mut renderer, continuation);

        renderer.predict_cursor_bytes(b"i", 1);

        assert_eq!(renderer.predicted_mode, Some((1, crate::vim::Mode::Normal)));
        assert_eq!(renderer.cursor_viewport_top, Some((1, 2, 6)));
        assert_eq!(renderer.cursor_overlay.unwrap().1.row, 8);
    }
    #[test]
    fn new_input_frames_clear_yank_flash_before_visual_reentry() {
        let mut renderer = ready_prediction_renderer();
        renderer.history_cache.insert(
            1,
            (0..12)
                .map(|id| {
                    let mut row = cache_row(id, 0, " ");
                    row.cells
                        .extend((0..3).map(|_| row_cell(" ", false, false)));
                    (id, row)
                })
                .collect(),
        );
        renderer.vim.get_mut(&1).unwrap().cursor_col = 3;
        renderer.row_screens.get_mut(&1).unwrap().cursor_col = 3;
        sync_prediction_continuation(&mut renderer);

        assert!(renderer.predict_cursor_bytes(b"v2hy", 1));
        assert!(renderer.predict_cursor_bytes(b"\x1b\x1b", 2));
        assert!(renderer.predict_cursor_bytes(b"v", 3));

        let visual = renderer.predicted_visual.unwrap();
        assert!(!visual.yank_pending);
        assert_eq!(visual.mode, "visual");
        assert_eq!(visual.anchor.col, visual.cursor.col);
    }

    #[test]
    fn predicted_visual_exit_clears_authoritative_selection() {
        let mut renderer = ready_prediction_renderer();
        let view = renderer.vim.get_mut(&1).unwrap();
        view.mode = "visual".into();
        view.selection = Some((12, 0, 12, 2));
        view.selection_anchor = Some((12, 0));
        view.selection_mode = Some("visual".into());
        let mut continuation = prediction_continuation();
        continuation.mode = crate::vim::Mode::Visual(crate::vim::VisualKind::Character);
        continuation.anchor = Some(crate::vim::Position { row: 12, col: 0 });
        continuation.cursor = Some(crate::vim::Position { row: 12, col: 2 });
        install_prediction_continuation(&mut renderer, continuation);

        let mut before = Vec::new();
        renderer.draw(&mut before, 20, 8).unwrap();
        let mut before_terminal = Parser::new(
            std::num::NonZeroU16::new(8).unwrap(),
            std::num::NonZeroU16::new(20).unwrap(),
            0,
        );
        before_terminal.process(&before);
        let placement = renderer.snapshot.as_ref().unwrap().geometry(20, 8).windows[0];
        let frame = renderer.row_screens.get(&1).unwrap();
        let (left, top, _, _) = centered_origin(placement.rect, (frame.rows, frame.cols));
        let before_background = before_terminal.screen().cell(top, left).unwrap().bgcolor();

        assert!(renderer.predict_cursor_bytes(b"\x1b", 1));
        assert!(renderer.predict_flush_pending(2));
        assert!(renderer.predict_cursor_bytes(b"/", 3));
        assert_eq!(renderer.predicted_visual, None);
        assert!(renderer.predicted_search.is_some());

        let mut after = Vec::new();
        renderer.draw(&mut after, 20, 8).unwrap();
        let mut after_terminal = Parser::new(
            std::num::NonZeroU16::new(8).unwrap(),
            std::num::NonZeroU16::new(20).unwrap(),
            0,
        );
        after_terminal.process(&after);
        if !std::env::var("NO_COLOR").is_ok_and(|value| !value.is_empty()) {
            assert_ne!(
                before_background,
                after_terminal.screen().cell(top, left).unwrap().bgcolor()
            );
        }
    }
    #[test]
    fn search_opened_from_visual_preserves_selection() {
        let mut renderer = ready_prediction_renderer();
        let view = renderer.vim.get_mut(&1).unwrap();
        view.mode = "visual".into();
        view.selection = Some((12, 0, 12, 2));
        view.selection_anchor = Some((12, 0));
        view.selection_mode = Some("visual".into());
        let mut continuation = prediction_continuation();
        continuation.mode = crate::vim::Mode::Visual(crate::vim::VisualKind::Character);
        continuation.anchor = Some(crate::vim::Position { row: 12, col: 0 });
        continuation.cursor = Some(crate::vim::Position { row: 12, col: 2 });
        install_prediction_continuation(&mut renderer, continuation);

        let mut before = Vec::new();
        renderer.draw(&mut before, 20, 8).unwrap();
        let mut before_terminal = Parser::new(
            std::num::NonZeroU16::new(8).unwrap(),
            std::num::NonZeroU16::new(20).unwrap(),
            0,
        );
        before_terminal.process(&before);
        let placement = renderer.snapshot.as_ref().unwrap().geometry(20, 8).windows[0];
        let frame = renderer.row_screens.get(&1).unwrap();
        let (left, top, _, _) = centered_origin(placement.rect, (frame.rows, frame.cols));
        let before_background = before_terminal.screen().cell(top, left).unwrap().bgcolor();

        assert!(renderer.predict_cursor_bytes(b"/", 1));
        let selection = renderer
            .predicted_search
            .as_ref()
            .unwrap()
            .visual_selection
            .unwrap();
        assert_eq!(selection.anchor.col, 0);
        assert_eq!(selection.cursor.col, 2);

        let mut after = Vec::new();
        renderer.draw(&mut after, 20, 8).unwrap();
        let mut after_terminal = Parser::new(
            std::num::NonZeroU16::new(8).unwrap(),
            std::num::NonZeroU16::new(20).unwrap(),
            0,
        );
        after_terminal.process(&after);
        if !std::env::var("NO_COLOR").is_ok_and(|value| !value.is_empty()) {
            assert_eq!(
                before_background,
                after_terminal.screen().cell(top, left).unwrap().bgcolor()
            );
        }
    }
    #[test]
    fn search_before_visual_ack_uses_replayed_selection_endpoint() {
        let mut renderer = ready_prediction_renderer();
        renderer.history_cache.insert(
            1,
            (0..12)
                .map(|id| {
                    let mut row = cache_row(id, 0, " ");
                    row.cells
                        .extend((0..3).map(|_| row_cell(" ", false, false)));
                    (id, row)
                })
                .collect(),
        );
        renderer.row_screens.get_mut(&1).unwrap().cells[1].cells[1].contents = "x".into();
        assert!(renderer.predict_cursor_bytes(b"v", 1));
        assert!(renderer.predict_cursor_bytes(b"/", 2));
        assert_eq!(renderer.predicted_mode, Some((1, crate::vim::Mode::Search)));
        assert!(renderer.predict_cursor_bytes(b"x", 3));
        assert_eq!(renderer.predicted_mode, Some((1, crate::vim::Mode::Search)));

        let visual = renderer
            .predicted_search
            .as_ref()
            .unwrap()
            .visual_selection
            .unwrap();
        assert_eq!(visual.anchor, crate::vim::Position { row: 12, col: 0 });
        assert_eq!(visual.cursor, crate::vim::Position { row: 13, col: 1 });
    }
    #[test]
    fn visual_prediction_preserves_reverse_orientation_and_yank_is_only_previewed() {
        let mut renderer = ready_prediction_renderer();
        renderer.vim.get_mut(&1).unwrap().cursor_col = 3;
        renderer.initial_checkpoints.get_mut(&1).unwrap().cursor_col = 3;
        renderer.row_screens.get_mut(&1).unwrap().cursor_col = 3;
        sync_prediction_continuation(&mut renderer);

        assert!(renderer.predict_cursor_bytes(b"V", 1));
        assert_eq!(renderer.predicted_visual.unwrap().mode, "visual-line");
        assert!(renderer.predict_cursor_bytes(b"2h", 2));
        let preview = renderer.predicted_visual.unwrap();
        assert_eq!(preview.anchor.col, 3);
        assert_eq!(preview.cursor.col, 1);
        assert!(renderer.predict_cursor_bytes(b"y", 3));
        let yanked = renderer.predicted_visual.unwrap();
        assert_eq!((yanked.anchor.col, yanked.cursor.col), (3, 1));
        assert!(yanked.yank_pending);
        assert_eq!(renderer.input_context(), InputContext::Insert);
        assert_eq!(
            renderer.pending_cursor_predictions.back().unwrap().bytes,
            b"y"
        );
    }

    #[test]
    fn visual_count_survives_shape_changes_and_escape_reanchors() {
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"v", 1));
        assert!(renderer.predict_cursor_bytes(b"2", 2));
        assert!(renderer.predict_cursor_bytes(b"t", 3));
        assert!(renderer.predict_cursor_bytes(b"o", 4));
        assert!(renderer.pending_cursor_predictions.len() >= 4);
        assert!(renderer.predict_cursor_bytes(b"l", 5));
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 2);

        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"v", 1));
        assert!(renderer.predict_cursor_bytes(b"\x1b", 2));
        assert!(renderer.predict_flush_pending(3));
        assert_eq!(renderer.input_context(), InputContext::Normal);
        assert!(renderer.predict_cursor_bytes(b"l", 4));
        assert!(renderer.predict_cursor_bytes(b"v", 5));
        let preview = renderer.predicted_visual.unwrap();
        assert_eq!(renderer.input_context(), InputContext::Visual);
        assert_eq!(preview.anchor.col, 1);
        assert_eq!(preview.cursor.col, 1);
    }

    #[test]
    fn counted_motions_and_scrolls_share_bounded_vim_helpers() {
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"2", 1));
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 0);
        assert!(renderer.predict_cursor_bytes(b"l", 2));
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 2);

        let mut renderer = ready_prediction_renderer();
        renderer.vim.get_mut(&1).unwrap().cursor_col = 1;
        renderer.initial_checkpoints.get_mut(&1).unwrap().cursor_col = 1;
        sync_prediction_continuation(&mut renderer);
        renderer.history_cache.entry(1).or_default().insert(
            11,
            crate::row_state::RowRecord {
                id: 11,
                index: 0,
                wrapped: false,
                start_col: 0,
                cells: (0..4)
                    .map(|col| match col {
                        0 => row_cell(" ", true, false),
                        1 => row_cell(" ", false, true),
                        _ => row_cell(" ", false, false),
                    })
                    .collect(),
            },
        );
        assert!(renderer.predict_cursor_bytes(b"K", 1));
        assert_eq!(renderer.cursor_viewport_top, Some((1, 2, 11)));
        assert_eq!(renderer.cursor_overlay.unwrap().1.row, 11);
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 0);
        assert!(renderer.predict_cursor_bytes(b"J", 2));
        assert_eq!(renderer.cursor_viewport_top, Some((1, 2, 12)));
        assert_eq!(renderer.cursor_overlay.unwrap().1.row, 12);
    }

    #[test]
    fn unsupported_mode_transition_cancels_speculation() {
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"l", 1));
        renderer.vim.get_mut(&1).unwrap().mode = "unsupported".into();
        renderer.predict_cursor_bytes(b"i", 2);
        assert!(renderer.cursor_overlay.is_none());
        assert!(renderer.pending_cursor_predictions.is_empty());
        assert!(renderer.cursor_prediction_suspended);
    }

    #[test]
    fn scroll_without_complete_cached_viewport_falls_back() {
        let mut renderer = ready_prediction_renderer();
        renderer.set_history_rows_supported(true);
        assert!(!renderer.predict_cursor_bytes(b"K", 1));
        assert!(renderer.cursor_overlay.is_none());
        assert_eq!(renderer.pending_cursor_predictions.len(), 1);
        assert_eq!(
            renderer.pending_cursor_predictions.front().unwrap().bytes,
            b"K"
        );
        assert!(renderer.history_fetch_pending());
        assert!(!renderer.cursor_prediction_suspended);
    }

    #[test]
    fn predictions_reconcile_only_after_ack_revision_fence() {
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"l", 1));
        assert_eq!(renderer.vim[&1].cursor_col, 0);
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 1);

        renderer.acknowledge_cursor_prediction(1, 8);
        assert_eq!(renderer.pending_cursor_predictions.len(), 1);
        renderer.commit_cursor_revision(7, false);
        assert_eq!(renderer.pending_cursor_predictions.len(), 1);
        renderer.commit_cursor_revision(8, false);
        assert!(renderer.pending_cursor_predictions.is_empty());
        assert!(renderer.cursor_overlay.is_none());
    }

    #[test]
    fn cumulative_ack_fences_multiple_in_flight_keys() {
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"l", 1));
        assert!(renderer.predict_cursor_bytes(b"l", 2));
        renderer.acknowledge_cursor_prediction(2, 12);
        assert_eq!(renderer.pending_cursor_predictions.len(), 2);
        renderer.commit_cursor_revision(11, false);
        assert_eq!(renderer.pending_cursor_predictions.len(), 2);
        renderer.commit_cursor_revision(12, false);
        assert!(renderer.pending_cursor_predictions.is_empty());
        assert!(renderer.cursor_overlay.is_none());
    }

    #[test]
    fn state_before_ack_keeps_matching_cursor_stable() {
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"l", 1));
        renderer.vim.get_mut(&1).unwrap().cursor_col = 1;
        sync_prediction_continuation(&mut renderer);
        renderer.commit_cursor_revision(8, false);
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 1);
        renderer.acknowledge_cursor_prediction(1, 8);
        assert!(renderer.cursor_overlay.is_none());
        assert_eq!(renderer.vim[&1].cursor_col, 1);
    }

    #[test]
    fn earlier_authoritative_prefix_before_ack_does_not_replay_twice() {
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"l", 1));
        assert!(renderer.predict_cursor_bytes(b"l", 2));
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 2);
        renderer.vim.get_mut(&1).unwrap().cursor_col = 1;
        sync_prediction_continuation(&mut renderer);
        renderer.commit_cursor_revision(6, false);
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 2);
        assert_eq!(renderer.vim[&1].cursor_col, 1);
        renderer.acknowledge_cursor_prediction(1, 6);
        assert_eq!(renderer.pending_cursor_predictions.len(), 1);
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 2);
    }
    #[test]
    fn later_input_replays_without_replaying_effectful_input() {
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"l", 1));
        renderer.acknowledge_cursor_prediction(1, 4);
        renderer.vim.get_mut(&1).unwrap().cursor_col = 1;
        sync_prediction_continuation(&mut renderer);
        renderer.commit_cursor_revision(4, false);
        assert!(renderer.pending_cursor_predictions.is_empty());

        assert!(renderer.predict_cursor_bytes(b"l", 2));
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 2);
        assert!(renderer.predict_cursor_bytes(b"paste", 3));
        assert_eq!(renderer.vim[&1].cursor_col, 1);
        let queued: Vec<_> = renderer
            .pending_cursor_predictions
            .iter()
            .map(|prediction| prediction.bytes.as_slice())
            .collect();
        assert_eq!(&queued[1..], &[b"paste".as_slice()]);
        assert!(!renderer.take_prediction_resync_request());
    }
    #[test]
    fn coalesced_motion_batch_replays_in_order_under_one_ack() {
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"hhhl", 1));
        assert_eq!(renderer.pending_cursor_predictions.len(), 1);
        assert!(
            renderer
                .pending_cursor_predictions
                .iter()
                .all(|prediction| prediction.sequence == 1)
        );
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 1);

        renderer.vim.get_mut(&1).unwrap().cursor_col = 1;
        sync_prediction_continuation(&mut renderer);
        renderer.commit_cursor_revision(5, false);
        renderer.acknowledge_cursor_prediction(1, 5);
        assert!(renderer.pending_cursor_predictions.is_empty());
        assert!(renderer.cursor_overlay.is_none());
        assert_eq!(renderer.vim[&1].cursor_col, 1);
    }

    #[test]
    fn other_client_revision_does_not_guess_input_attribution() {
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"l", 1));
        assert!(renderer.predict_cursor_bytes(b"l", 2));
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 2);
        renderer.vim.get_mut(&1).unwrap().cursor_row = 14;
        renderer.vim.get_mut(&1).unwrap().cursor_col = 1;
        renderer.commit_cursor_revision(9, false);
        assert_eq!(
            renderer.cursor_overlay,
            Some((1, crate::vim::Position { row: 12, col: 2 }))
        );
        assert_eq!(renderer.pending_cursor_predictions.len(), 2);
    }

    #[test]
    fn unsupported_prefixes_wait_for_ack_and_fresh_checkpoint() {
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"l", 1));
        renderer.vim.get_mut(&1).unwrap().mode = "unsupported".into();
        renderer.predict_cursor_bytes(b"l", 2);
        assert!(renderer.pending_cursor_predictions.is_empty());
        assert!(renderer.cursor_overlay.is_none());
        assert!(!renderer.take_prediction_resync_request());

        renderer.start_cursor_prediction_checkpoint();
        renderer.acknowledge_cursor_prediction(2, 5);
        assert!(renderer.take_prediction_resync_request());
        renderer.commit_cursor_revision(5, true);
        assert!(renderer.cursor_prediction_suspended);
        renderer.arm_prediction_checkpoint();
        renderer.start_cursor_prediction_checkpoint();
        renderer.commit_cursor_revision(5, true);
        assert!(!renderer.cursor_prediction_suspended);

        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"3l", 1));
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 3);
        assert_eq!(renderer.pending_cursor_predictions.len(), 1);
    }

    #[test]
    fn downgraded_v2_continuation_does_not_request_per_input_resync() {
        let mut renderer = ready_prediction_renderer();
        renderer.set_continuation_version_supported(false);
        assert!(renderer.cursor_prediction_requested);
        assert!(renderer.cursor_prediction_ready);

        for sequence in 1..=4 {
            renderer.record_cursor_prediction_barrier(sequence);
            renderer.acknowledge_cursor_prediction(sequence, sequence + 4);
            assert!(!renderer.take_prediction_resync_request());
        }
        assert!(renderer.cursor_prediction_barrier_requires_checkpoint);
    }
    #[test]
    fn missing_committed_continuation_tracks_skips_until_causal_recovery() {
        let mut renderer = ready_prediction_renderer();
        renderer.vim.get_mut(&1).unwrap().mode = "search".into();
        renderer.vim.get_mut(&1).unwrap().prompt = Some(String::new());
        renderer.vim.get_mut(&1).unwrap().search_origin = Some((12, 0));
        renderer.history_cache.insert(
            1,
            (0..12)
                .map(|id| {
                    (
                        id,
                        crate::row_state::RowRecord {
                            id,
                            index: 0,
                            wrapped: false,
                            start_col: 0,
                            cells: (0..4).map(|_| row_cell(" ", false, false)).collect(),
                        },
                    )
                })
                .collect(),
        );
        renderer.vim_continuations.remove(&1);
        renderer.commit_cursor_revision(4, true);

        assert!(renderer.unavailable_vim_continuations.contains(&1));
        for sequence in 1..=4 {
            assert!(!renderer.predict_cursor_bytes(b"l", sequence));
            renderer.acknowledge_cursor_prediction(sequence, sequence + 4);
            assert!(!renderer.take_prediction_resync_request());
            assert!(!renderer.cursor_prediction_barrier_requires_checkpoint);
        }
        assert!(renderer.predicted_search.is_none());
        assert!(!renderer.predict_flush_pending(5));
        renderer.acknowledge_cursor_prediction(5, 9);
        assert!(!renderer.take_prediction_resync_request());
        assert_eq!(
            renderer.unavailable_continuation_sequences.get(&1),
            Some(&5)
        );

        let mut continuation = prediction_continuation();
        continuation.mode = crate::vim::Mode::Search;
        continuation.search_origin = Some(crate::vim::Position { row: 12, col: 0 });
        install_prediction_continuation(&mut renderer, continuation);
        assert!(!renderer.unavailable_vim_continuations.contains(&1));
        assert!(renderer.cursor_prediction_suspended());
        assert_eq!(
            renderer.unavailable_continuation_sequences.get(&1),
            Some(&5)
        );
        assert!(renderer.cursor_prediction_barrier_requires_checkpoint);
        assert!(!renderer.predict_cursor_bytes(b"l", 6));
        assert!(renderer.pending_cursor_predictions.is_empty());
        assert!(renderer.predicted_search.is_none());
        assert!(renderer.take_prediction_resync_request());
        assert!(!renderer.take_prediction_resync_request());
        assert_eq!(renderer.cursor_prediction_barrier, 6);

        renderer.commit_cursor_revision(10, false);
        renderer.acknowledge_causal_cursor_prediction(6, 10);
        assert!(renderer.resolve_prediction_barrier_after_causal_state(true));
        assert!(!renderer.cursor_prediction_suspended());
        assert!(!renderer.unavailable_continuation_sequences.contains_key(&1));
        assert!(renderer.predict_cursor_bytes(b"l", 7));
        assert_eq!(renderer.pending_cursor_predictions.len(), 1);
        assert_eq!(
            renderer
                .predicted_search
                .as_ref()
                .unwrap()
                .prompt
                .as_deref(),
            Some("l")
        );
    }

    #[test]
    fn focus_mismatch_preserves_unacknowledged_sequence_barrier() {
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"l", 1));
        renderer.snapshot.as_mut().unwrap().focused_window = 2;
        renderer.commit_cursor_revision(5, false);
        assert!(renderer.pending_cursor_predictions.is_empty());
        assert!(renderer.cursor_overlay.is_none());
        assert!(renderer.cursor_prediction_suspended);
        assert!(!renderer.take_prediction_resync_request());
        renderer.acknowledge_cursor_prediction(1, 5);
        assert!(renderer.take_prediction_resync_request());
    }

    #[test]
    fn prediction_bounds_and_row_epoch_reset_fail_closed() {
        let mut renderer = ready_prediction_renderer();
        for sequence in 1..=MAX_PENDING_CURSOR_PREDICTIONS as u64 {
            renderer.predict_cursor_bytes(b"l", sequence);
        }
        assert_eq!(
            renderer.pending_cursor_predictions.len(),
            MAX_PENDING_CURSOR_PREDICTIONS
        );
        assert!(renderer.predict_cursor_bytes(b"l", 65));
        assert!(renderer.pending_cursor_predictions.is_empty());
        assert!(!renderer.take_prediction_resync_request());
        assert!(renderer.cursor_overlay.is_none());

        renderer.acknowledge_cursor_prediction(65, 10);
        assert!(renderer.take_prediction_resync_request());
        renderer.arm_prediction_checkpoint();
        renderer.start_cursor_prediction_checkpoint();
        renderer.commit_cursor_revision(10, true);
        assert!(renderer.predict_cursor_bytes(b"l", 66));
        renderer.row_screens.get_mut(&1).unwrap().epoch += 1;
        renderer.commit_cursor_revision(11, false);
        assert!(renderer.pending_cursor_predictions.is_empty());
        assert!(renderer.cursor_overlay.is_none());
        assert!(renderer.cursor_prediction_suspended);
        assert!(!renderer.take_prediction_resync_request());
        renderer.acknowledge_cursor_prediction(66, 11);
        assert!(renderer.take_prediction_resync_request());
        renderer.arm_prediction_checkpoint();
        renderer.start_cursor_prediction_checkpoint();
        renderer.commit_cursor_revision(11, true);
        assert!(!renderer.cursor_prediction_suspended);
        assert!(renderer.predict_cursor_bytes(b"l", 67));
    }

    #[test]
    fn resize_waits_for_fresh_checkpoint_not_unrelated_revision() {
        let mut renderer = ready_prediction_renderer();
        renderer.clear_cursor_predictions_until_revision();
        assert!(!renderer.take_prediction_resync_request());
        renderer.commit_cursor_revision(5, false);
        assert!(renderer.cursor_prediction_suspended);
        renderer.arm_prediction_checkpoint();
        renderer.start_cursor_prediction_checkpoint();
        renderer.commit_cursor_revision(5, true);
        assert!(renderer.cursor_prediction_suspended);

        renderer.acknowledge_cursor_resize();
        assert!(renderer.take_prediction_resync_request());
        renderer.arm_prediction_checkpoint();
        renderer.start_cursor_prediction_checkpoint();
        renderer.commit_cursor_revision(5, true);
        assert!(!renderer.cursor_prediction_suspended);
    }

    #[test]
    fn ordered_resize_checkpoint_fallback_reenables_prediction() {
        let mut renderer = ready_prediction_renderer();
        renderer.clear_cursor_predictions_until_revision();
        renderer.commit_cursor_revision(5, false);
        assert!(renderer.cursor_prediction_suspended);
        renderer.allow_ordered_resize_checkpoint_fallback();
        renderer.arm_prediction_checkpoint();
        renderer.start_cursor_prediction_checkpoint();
        renderer.commit_cursor_revision(5, true);
        assert!(!renderer.cursor_prediction_suspended);
    }

    #[test]
    fn interleaved_old_checkpoint_cannot_release_new_context_barrier() {
        let mut renderer = ready_prediction_renderer();
        renderer.set_checkpoint_request_ids_supported(true);
        assert!(renderer.suspend_cursor_prediction_for_context_change());
        assert!(renderer.take_prediction_resync_request());
        let older_request = renderer.checkpoint_request_payload();
        renderer.arm_prediction_checkpoint();

        assert!(renderer.suspend_cursor_prediction_for_context_change());
        assert!(renderer.take_prediction_resync_request());
        let current_request = renderer.checkpoint_request_payload();
        renderer.arm_prediction_checkpoint();

        renderer.start_cursor_prediction_checkpoint_for_payload(&older_request);
        renderer.commit_cursor_revision(5, true);
        assert!(renderer.cursor_prediction_suspended);
        assert!(renderer.checkpoint_request_outstanding());
        assert!(renderer.cursor_prediction_checkpoint_armed);

        renderer.start_cursor_prediction_checkpoint_for_payload(&current_request);
        assert!(renderer.checkpoint_request_outstanding());
        renderer.commit_cursor_revision(5, true);
        assert!(!renderer.cursor_prediction_suspended);
    }

    #[test]
    fn stale_uncorrelated_checkpoint_cannot_release_unacked_barrier() {
        let mut renderer = ready_prediction_renderer();
        renderer.set_checkpoint_request_ids_supported(true);
        renderer.record_cursor_prediction_barrier(3);
        let request = renderer.checkpoint_request_payload();
        renderer.arm_prediction_checkpoint();

        renderer.start_cursor_prediction_checkpoint_for_payload(&[]);
        renderer.set_checkpoint_input_sequence_settled(true);
        renderer.commit_cursor_revision(8, true);
        assert!(renderer.cursor_prediction_suspended);
        assert!(renderer.cursor_prediction_barrier_requires_checkpoint);
        assert!(renderer.checkpoint_request_outstanding());

        renderer.record_cursor_prediction_ack(3, 8);
        renderer.commit_cursor_revision(8, false);
        assert!(renderer.cursor_prediction_suspended);
        renderer.start_cursor_prediction_checkpoint_for_payload(&request);
        renderer.set_checkpoint_input_sequence_settled(true);
        renderer.commit_cursor_revision(8, true);
        assert!(!renderer.cursor_prediction_suspended);
        assert!(!renderer.checkpoint_request_outstanding());

        renderer.record_cursor_prediction_barrier(4);
        let next_request = renderer.checkpoint_request_payload();
        renderer.arm_prediction_checkpoint();
        renderer.start_cursor_prediction_checkpoint_for_payload(&[]);
        renderer.record_cursor_prediction_ack(4, 9);
        renderer.set_checkpoint_input_sequence_settled(true);
        renderer.commit_cursor_revision(9, true);
        assert!(!renderer.cursor_prediction_suspended);
        assert!(!renderer.cursor_prediction_barrier_requires_checkpoint);
        assert!(!renderer.checkpoint_request_outstanding());
        assert_ne!(request, next_request);
    }

    #[test]
    fn settled_causal_revision_resolves_barrier_without_resync_checkpoint() {
        let mut renderer = ready_prediction_renderer();
        renderer.set_checkpoint_request_ids_supported(true);
        assert!(renderer.cursor_prediction_render_context_matches());
        renderer.record_cursor_prediction_barrier(1);
        renderer.record_cursor_prediction_ack(1, 5);
        renderer.commit_cursor_revision(5, false);
        let _request = renderer.checkpoint_request_payload();
        assert!(renderer.checkpoint_request_outstanding());

        assert!(renderer.cursor_prediction_suspended);
        assert!(!renderer.resolve_prediction_barrier_after_causal_state(false));
        assert!(renderer.cursor_prediction_barrier_requires_checkpoint);
        assert!(renderer.resolve_prediction_barrier_after_causal_state(true));
        assert!(!renderer.cursor_prediction_suspended);
        assert!(!renderer.cursor_prediction_barrier_requires_checkpoint);
        assert!(!renderer.checkpoint_request_outstanding());
        assert!(!renderer.take_prediction_resync_request());
    }

    #[test]
    fn matching_checkpoint_waits_for_ack_then_commits_as_fresh() {
        let mut renderer = ready_prediction_renderer();
        renderer.set_checkpoint_request_ids_supported(true);
        assert!(renderer.predict_cursor_bytes(b"l", 1));
        renderer.record_cursor_prediction_barrier(1);
        let request = renderer.checkpoint_request_payload();
        renderer.arm_prediction_checkpoint();
        renderer.start_cursor_prediction_checkpoint_for_payload(&request);

        assert!(!renderer.cursor_prediction_checkpoint_active);
        assert!(renderer.checkpoint_request_outstanding());
        renderer.record_cursor_prediction_ack(1, 5);
        renderer.set_checkpoint_input_sequence_settled(true);
        assert!(renderer.cursor_prediction_suspended);
        renderer.commit_cursor_revision(5, true);
        assert!(!renderer.cursor_prediction_suspended);
        assert!(!renderer.checkpoint_request_outstanding());
    }

    #[test]
    fn focus_context_change_clears_overlay_before_resync() {
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"l", 1));
        assert!(renderer.cursor_overlay.is_some());
        assert!(renderer.suspend_cursor_prediction_for_context_change());
        assert!(renderer.cursor_overlay.is_none());
        assert!(renderer.pending_cursor_predictions.is_empty());
        assert!(renderer.cursor_prediction_suspended);
        assert!(renderer.take_prediction_resync_request());
        assert!(!renderer.cursor_prediction_checkpoint_armed);
        renderer.acknowledge_cursor_prediction(1, 5);
        assert!(renderer.take_prediction_resync_request());
    }

    #[test]
    fn uncommitted_state_rejection_clears_overlay_and_preserves_barrier() {
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"l", 1));
        renderer.arm_prediction_checkpoint();
        renderer.start_cursor_prediction_checkpoint();
        renderer.reject_uncommitted_prediction_state();
        assert!(renderer.cursor_overlay.is_none());
        assert!(renderer.pending_cursor_predictions.is_empty());
        assert!(renderer.cursor_prediction_suspended);
        assert!(!renderer.cursor_prediction_checkpoint_active);
        assert!(!renderer.take_prediction_resync_request());
        renderer.acknowledge_cursor_prediction(1, 5);
        assert!(renderer.take_prediction_resync_request());
    }

    #[test]
    fn checkpoint_started_before_barrier_ack_cannot_release_prediction() {
        let mut renderer = ready_prediction_renderer();
        renderer.arm_prediction_checkpoint();
        renderer.start_cursor_prediction_checkpoint();
        renderer.vim.get_mut(&1).unwrap().mode = "unsupported".into();
        renderer.predict_cursor_bytes(b"i", 1);
        renderer.acknowledge_cursor_prediction(1, 8);
        assert!(renderer.take_prediction_resync_request());
        renderer.commit_cursor_revision(8, true);
        assert!(renderer.cursor_prediction_suspended);
        renderer.arm_prediction_checkpoint();
        renderer.start_cursor_prediction_checkpoint();
        renderer.commit_cursor_revision(8, true);
        assert!(!renderer.cursor_prediction_suspended);
    }

    #[test]
    fn cursor_prediction_rejects_app_control_and_untrusted_checkpoints() {
        let checkpoint = InitialCheckpoint {
            version: 1,
            mode: "normal".into(),
            cursor_row: 12,
            cursor_col: 0,
            continuation_eligible: true,
            server_retained_history_range: (0, 12),
            continuation_version: Some(3),
            screen_range: (12, 15),
            row_screen_identity: Some((2, 3, 4)),
        };
        let continuation = prediction_continuation();
        assert!(cursor_prediction_view_eligible(
            &prediction_view(false),
            Some(&checkpoint),
            Some(&continuation)
        ));
        let mut legacy = checkpoint.clone();
        legacy.continuation_version = None;
        assert!(!cursor_prediction_view_eligible(
            &prediction_view(false),
            Some(&legacy),
            Some(&continuation)
        ));
        let mut row_only = legacy.clone();
        row_only.version = 2;
        assert!(!cursor_prediction_view_eligible(
            &prediction_view(false),
            Some(&row_only),
            Some(&continuation)
        ));

        assert!(!cursor_prediction_view_eligible(
            &prediction_view(true),
            Some(&checkpoint),
            Some(&continuation)
        ));
        let mut visual = prediction_view(false);
        visual.mode = "visual".into();
        visual.selection = Some((12, 0, 12, 0));
        visual.selection_anchor = Some((12, 0));
        let mut visual_continuation = continuation.clone();
        visual_continuation.mode = crate::vim::Mode::Visual(crate::vim::VisualKind::Character);
        visual_continuation.anchor = Some(crate::vim::Position { row: 12, col: 0 });
        assert!(cursor_prediction_view_eligible(
            &visual,
            Some(&checkpoint),
            Some(&visual_continuation)
        ));
        let mut untrusted = checkpoint;
        untrusted.continuation_eligible = false;
        assert!(!cursor_prediction_view_eligible(
            &prediction_view(false),
            Some(&untrusted),
            Some(&continuation)
        ));
    }

    #[test]
    fn row_attach_v2_without_continuation_capability_uses_safe_fallback() {
        let mut renderer = ready_prediction_renderer();
        renderer.set_continuation_version_supported(false);
        renderer.vim.get_mut(&1).unwrap().continuation_version = None;
        renderer
            .initial_checkpoints
            .get_mut(&1)
            .unwrap()
            .continuation_version = None;
        assert!(!renderer.predict_cursor_bytes(b"2", 1));
        assert!(renderer.cursor_overlay.is_none());
        assert!(renderer.pending_cursor_predictions.is_empty());
        assert!(!renderer.predict_cursor_bytes(b"l", 2));
        assert!(renderer.cursor_overlay.is_none());
    }

    #[test]
    fn borrowed_row_screen_maps_only_complete_current_rows() {
        let frame = crate::row_state::RowFrame {
            buffer: 1,
            epoch: 2,
            origin: 7,
            rows: 1,
            cols: 2,
            alternate: false,
            cursor_row: 0,
            cursor_col: 0,
            cursor_visible: true,
            bracketed_paste: false,
            checkpoint: true,
            cells: vec![crate::row_state::RowRecord {
                id: 7,
                index: 0,
                wrapped: false,
                start_col: 0,
                cells: vec![row_cell("界", true, false), row_cell("", false, true)],
            }],
        };
        let mut screen = RowFrameCursorScreen::new(&frame, 12).unwrap();
        assert_eq!(screen.row_range(), (12, 12));
        let mut continuation = None;
        screen
            .visit_cell(12, 1, &mut |_, is_continuation| {
                continuation = Some(is_continuation);
            })
            .unwrap();
        assert_eq!(continuation, Some(true));
        assert_eq!(
            screen.visit_cell(11, 1, &mut |_, _| {}).unwrap_err().row,
            11
        );

        let mut incomplete = frame.clone();
        incomplete.cells[0].cells.pop();
        assert!(RowFrameCursorScreen::new(&incomplete, 12).is_none());
    }
    #[test]
    fn cached_history_row_drives_prediction_and_scrolls_rendered_viewport() {
        let mut renderer = ready_prediction_renderer();
        let frame = renderer.row_screens[&1].clone();
        assert_eq!(row_viewport_top(&frame, None, 12, 11, 3), 12);
        renderer.remember_history_rows(&frame);
        let mut row_11 = cache_row(11, 0, "H");
        row_11
            .cells
            .extend((0..3).map(|_| row_cell(" ", false, false)));
        let mut row_10 = cache_row(10, 0, "h");
        row_10
            .cells
            .extend((0..3).map(|_| row_cell(" ", false, false)));
        renderer.history_fetch_pending = Some((1, 2, 10, 2, 42));
        renderer.history_fetch_sent = true;
        let response = crate::row_state::HistoryRows {
            buffer: 1,
            epoch: 2,
            start: 10,
            request_id: 42,
            available_start: 0,
            cols: 4,
            rows: vec![row_10, row_11],
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&response).unwrap())
            .unwrap();

        assert!(renderer.predict_cursor_bytes(b"kkj", 1));
        assert_eq!(
            renderer.cursor_overlay,
            Some((1, crate::vim::Position { row: 11, col: 0 }))
        );
        assert!(!renderer.history_fetch_pending());

        let frame = &renderer.row_screens[&1];
        assert_eq!(renderer.cursor_viewport_top, Some((1, 2, 10)));
        let history = renderer.history_cache.get(&1);
        assert_eq!(row_viewport_top(frame, history, 12, 10, 3), 10);
        let mut output = Vec::new();
        renderer.draw(&mut output, 4, 5).unwrap();
        assert!(output.contains(&b'H'));
        assert!(
            output
                .windows(b"\x1b[2;1H".len())
                .any(|window| window == b"\x1b[2;1H")
        );
    }
    #[test]
    fn alt_scroll_prediction_keeps_prediction_active_and_uses_cached_history() {
        let mut renderer = ready_prediction_renderer();
        let frame = renderer.row_screens.get_mut(&1).unwrap();
        frame.origin = 12;
        for (index, row) in frame.cells.iter_mut().enumerate() {
            row.id = 12 + index as u64;
        }
        let view = renderer.vim.get_mut(&1).unwrap();
        view.history_len = 12;
        view.cursor_row = 12;
        view.screen_start = 12;
        view.screen_end = 15;
        view.server_retained_history_end = 12;
        let checkpoint = renderer.initial_checkpoints.get_mut(&1).unwrap();
        checkpoint.cursor_row = 12;
        checkpoint.screen_range = (12, 15);
        checkpoint.server_retained_history_range = (0, 12);
        renderer.history_cache_epochs.insert(1, (2, 3, 4, false));
        renderer.history_cache.insert(
            1,
            (6..12)
                .map(|id| {
                    let mut row = cache_row(id, 0, " ");
                    row.cells
                        .extend((0..3).map(|_| row_cell(" ", false, false)));
                    (id, row)
                })
                .collect(),
        );

        assert!(renderer.predict_cursor_bytes(b"\x1bd", 1));
        assert_eq!(
            renderer.cursor_overlay,
            Some((1, crate::vim::Position { row: 7, col: 0 }))
        );
        assert_eq!(renderer.cursor_viewport_top, Some((1, 2, 7)));
        assert_eq!(renderer.pending_cursor_predictions.len(), 1);
        assert!(!renderer.cursor_prediction_suspended());
        assert!(!renderer.take_prediction_resync_request());
    }
    #[test]
    fn cold_history_fetch_recovers_warm_insert_alt_scroll_prediction() {
        let mut renderer = ready_prediction_renderer();
        renderer.set_history_rows_supported(true);
        {
            let frame = renderer.row_screens.get_mut(&1).unwrap();
            frame.origin = 50;
            for (index, row) in frame.cells.iter_mut().enumerate() {
                row.id = 50 + index as u64;
            }
        }
        {
            let view = renderer.vim.get_mut(&1).unwrap();
            view.history_len = 50;
            view.cursor_row = 50;
            view.screen_start = 50;
            view.screen_end = 53;
            view.server_retained_history_end = 50;
        }
        {
            let checkpoint = renderer.initial_checkpoints.get_mut(&1).unwrap();
            checkpoint.cursor_row = 50;
            checkpoint.screen_range = (50, 53);
            checkpoint.server_retained_history_range = (0, 50);
        }
        renderer.history_cache_epochs.insert(1, (2, 3, 4, false));
        sync_prediction_continuation(&mut renderer);

        assert!(!renderer.predict_cursor_bytes(b"k", 1));
        let request = renderer.take_history_fetch_request().unwrap();
        assert_eq!(u64::from_be_bytes(request[16..24].try_into().unwrap()), 0);
        assert_eq!(u32::from_be_bytes(request[24..28].try_into().unwrap()), 50);
        let request_id = u64::from_be_bytes(request[28..36].try_into().unwrap());
        let rows = (0..50)
            .map(|id| {
                let mut row = cache_row(id, 0, "H");
                row.cells
                    .extend((0..3).map(|_| row_cell(" ", false, false)));
                row
            })
            .collect();
        let response = crate::row_state::HistoryRows {
            buffer: 1,
            epoch: 2,
            start: 0,
            request_id,
            available_start: 0,
            cols: 4,
            rows,
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&response).unwrap())
            .unwrap();
        assert_eq!(
            renderer.cursor_overlay,
            Some((1, crate::vim::Position { row: 49, col: 0 }))
        );
        assert!(!renderer.history_fetch_pending());

        assert!(renderer.predict_cursor_bytes(b"i", 2));
        assert!(renderer.predict_cursor_bytes(b"\x1bd", 3));
        assert!(!renderer.cursor_prediction_suspended());
        let scrolled_top = renderer
            .cursor_viewport_top
            .expect("Alt-D should predict a cached viewport")
            .2;
        assert!(scrolled_top < 50);
        assert!(renderer.predict_cursor_bytes(b"\x1bf", 4));
        assert!(!renderer.cursor_prediction_suspended());
        assert_eq!(renderer.cursor_viewport_top.unwrap().2, 50);
        assert_eq!(renderer.pending_cursor_predictions.len(), 4);
        assert!(!renderer.history_fetch_pending());
        assert!(!renderer.take_prediction_resync_request());
    }

    #[test]
    fn cold_history_fetch_survives_same_epoch_recovery_checkpoint() {
        let mut renderer = ready_prediction_renderer();
        renderer.set_history_rows_supported(true);
        let frame = renderer.row_screens[&1].clone();
        renderer.remember_history_rows(&frame);

        assert!(!renderer.predict_cursor_bytes(b"k", 1));
        let request = renderer.take_history_fetch_request().unwrap();
        renderer.clear_cursor_predictions();
        renderer
            .apply_row_frame(crate::server::ROW_CHECKPOINT, frame)
            .unwrap();
        assert!(renderer.history_fetch_pending());

        let old_request_id = u64::from_be_bytes(request[28..36].try_into().unwrap());
        renderer.restart_history_fetch_after_checkpoint();
        let retry = renderer.take_history_fetch_request().unwrap();
        let request_id = u64::from_be_bytes(retry[28..36].try_into().unwrap());
        assert_ne!(old_request_id, request_id);
        let mut stale_row = cache_row(11, 0, "s");
        stale_row
            .cells
            .extend((0..3).map(|_| row_cell(" ", false, false)));
        let stale = crate::row_state::HistoryRows {
            buffer: 1,
            epoch: 2,
            start: 11,
            request_id: old_request_id,
            available_start: 0,
            cols: 4,
            rows: vec![stale_row],
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&stale).unwrap())
            .unwrap();
        assert!(renderer.history_fetch_pending());
        assert!(renderer.test_cached_history_row(1, 11).is_none());
        let rows = (0..12).map(|id| {
            let text = if id == 11 { "H" } else { " " };
            let mut row = cache_row(id, 0, text);
            row.cells
                .extend((0..3).map(|_| row_cell(" ", false, false)));
            row
        });
        let response = crate::row_state::HistoryRows {
            buffer: 1,
            epoch: 2,
            start: 0,
            request_id,
            available_start: 0,
            cols: 4,
            rows: rows.collect(),
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&response).unwrap())
            .unwrap();
        assert!(!renderer.history_fetch_pending());
        assert_eq!(
            renderer.test_cached_history_row(1, 11).unwrap().cells[0].contents,
            "H"
        );

        renderer.acknowledge_cursor_prediction(1, 5);
        renderer.arm_prediction_checkpoint();
        renderer.start_cursor_prediction_checkpoint();
        renderer.commit_cursor_revision(5, true);
        assert!(!renderer.cursor_prediction_suspended());
        assert!(renderer.predict_cursor_bytes(b"k", 2));
        assert_eq!(
            renderer.cursor_overlay,
            Some((1, crate::vim::Position { row: 11, col: 0 }))
        );
        assert!(!renderer.history_fetch_pending());
    }

    #[test]
    fn scrollback_prediction_uses_cached_rows_over_legacy_history_parser() {
        let mut renderer = ready_prediction_renderer();
        let mut frame = renderer.row_screens[&1].clone();
        frame.origin = 13;
        for (index, row) in frame.cells.iter_mut().enumerate() {
            row.id = 13 + index as u64;
        }
        renderer.row_screens.insert(1, frame.clone());
        renderer.remember_history_rows(&frame);
        let mut history = cache_row(12, 0, "H");
        history
            .cells
            .extend((0..3).map(|_| row_cell(" ", false, false)));
        renderer
            .history_cache
            .entry(1)
            .or_default()
            .insert(12, history);
        let view = renderer.vim.get_mut(&1).unwrap();
        view.history_len = 13;
        view.cursor_row = 13;
        view.scrollback = 1;
        view.screen_start = 13;
        view.screen_end = 16;
        let checkpoint = renderer.initial_checkpoints.get_mut(&1).unwrap();
        checkpoint.cursor_row = 13;
        checkpoint.screen_range = (13, 16);
        sync_prediction_continuation(&mut renderer);

        assert!(renderer.cursor_prediction_context_matches());
        assert!(renderer.predict_cursor_bytes(b"k", 1));
        assert_eq!(
            renderer.cursor_overlay,
            Some((1, crate::vim::Position { row: 12, col: 0 }))
        );
        assert_eq!(renderer.cursor_viewport_top, Some((1, 2, 12)));

        let mut legacy = Parser::new(
            std::num::NonZeroU16::new(3).unwrap(),
            std::num::NonZeroU16::new(4).unwrap(),
            0,
        );
        legacy.process(b"LLLL");
        renderer.history_parsers.insert(1, legacy);
        let mut output = Vec::new();
        renderer.draw(&mut output, 4, 5).unwrap();
        assert!(output.contains(&b'H'));
        assert!(!output.contains(&b'L'));
    }
    #[test]
    fn predicted_viewport_readiness_uses_cursor_viewport_top() {
        let mut renderer = ready_prediction_renderer();
        let mut frame = renderer.row_screens[&1].clone();
        frame.origin = 100;
        for (index, row) in frame.cells.iter_mut().enumerate() {
            row.id = 100 + index as u64;
        }
        renderer.row_screens.insert(1, frame.clone());
        renderer.remember_history_rows(&frame);
        for id in 90..100 {
            let mut row = cache_row(id, 0, if id == 91 { "H" } else { " " });
            row.cells
                .extend((0..3).map(|_| row_cell(" ", false, false)));
            renderer.history_cache.entry(1).or_default().insert(id, row);
        }
        let view = renderer.vim.get_mut(&1).unwrap();
        view.history_len = 100;
        view.cursor_row = 92;
        view.scrollback = 10;
        view.screen_start = 100;
        view.screen_end = 103;
        view.server_retained_history_end = 100;
        let checkpoint = renderer.initial_checkpoints.get_mut(&1).unwrap();
        checkpoint.cursor_row = 92;
        checkpoint.screen_range = (100, 103);
        checkpoint.server_retained_history_range = (0, 100);
        sync_prediction_continuation(&mut renderer);

        assert!(renderer.predict_cursor_bytes(b"j", 1));
        assert_eq!(renderer.cursor_overlay.unwrap().1.row, 93);
        assert_eq!(renderer.cursor_viewport_top, Some((1, 2, 91)));
        let rect = PaneRect {
            x: 0,
            y: 0,
            width: 4,
            height: 3,
        };
        assert!(renderer.cached_history_viewport_ready(1, rect));

        let mut legacy = Parser::new(
            std::num::NonZeroU16::new(3).unwrap(),
            std::num::NonZeroU16::new(4).unwrap(),
            0,
        );
        legacy.process(b"LLLL");
        renderer.history_parsers.insert(1, legacy);
        let mut output = Vec::new();
        renderer.draw(&mut output, 4, 5).unwrap();
        assert!(output.contains(&b'H'));
        assert!(!output.contains(&b'L'));
        assert!(
            output
                .windows(b"\x1b[?25h".len())
                .any(|window| window == b"\x1b[?25h")
        );
    }

    #[test]
    fn cursor_prediction_is_enabled_by_default_and_alt_p_toggles_it_off() {
        let mut renderer = Renderer::default();
        assert!(renderer.cursor_prediction_requested());
        assert!(!renderer.toggle_cursor_prediction());
        assert!(!renderer.cursor_prediction_requested());
        assert!(renderer.toggle_cursor_prediction());
        assert!(renderer.cursor_prediction_requested());
    }

    #[test]
    fn settled_toggle_enables_from_coherent_authoritative_state() {
        let mut renderer = ready_prediction_renderer();
        assert!(!renderer.toggle_cursor_prediction());
        assert!(renderer.cursor_prediction_suspended);
        assert!(renderer.toggle_cursor_prediction_with_settled_input(true));
        assert!(!renderer.cursor_prediction_suspended);
        assert!(!renderer.take_prediction_resync_request());
        assert!(renderer.predict_cursor_bytes(b"l", 1));
    }
    #[test]
    fn disabled_unsupported_input_requires_correlated_checkpoint_before_toggle() {
        let mut renderer = ready_prediction_renderer();
        renderer.set_checkpoint_request_ids_supported(true);
        assert!(!renderer.toggle_cursor_prediction());
        assert!(!renderer.predict_cursor_bytes(b"i", 1));
        renderer.acknowledge_cursor_prediction(1, 5);
        renderer.commit_cursor_revision(5, false);
        assert!(renderer.cursor_prediction_barrier_requires_checkpoint);
        assert!(renderer.toggle_cursor_prediction_with_settled_input(true));
        assert!(renderer.cursor_prediction_suspended);
        assert!(renderer.take_prediction_resync_request());

        let checkpoint_id = renderer.checkpoint_request_payload();
        renderer.arm_prediction_checkpoint();
        renderer.start_cursor_prediction_checkpoint_for_payload(&checkpoint_id);
        renderer.commit_cursor_revision(5, true);
        renderer
            .initial_checkpoints
            .get_mut(&1)
            .unwrap()
            .continuation_eligible = false;
        assert!(!renderer.predict_cursor_bytes(b"l", 2));
        assert!(renderer.cursor_overlay.is_none());
    }

    #[test]
    fn disabled_layout_change_blocks_fast_toggle_until_checkpoint() {
        let mut renderer = ready_prediction_renderer();
        renderer.set_checkpoint_request_ids_supported(true);
        let stale_request = renderer.checkpoint_request_payload();
        renderer.arm_prediction_checkpoint();
        assert!(!renderer.toggle_cursor_prediction());
        assert!(!renderer.suspend_cursor_prediction_for_context_change());
        assert!(renderer.cursor_prediction_barrier_requires_checkpoint);
        assert!(!renderer.checkpoint_request_outstanding());
        assert!(!renderer.take_prediction_resync_request());

        assert!(renderer.toggle_cursor_prediction_with_settled_input(true));
        assert!(renderer.cursor_prediction_suspended);
        assert!(renderer.take_prediction_resync_request());
        assert_ne!(renderer.checkpoint_request_payload(), stale_request);
        assert!(!renderer.predict_cursor_bytes(b"h", 1));
        assert!(renderer.cursor_overlay.is_none());
    }

    #[test]
    fn default_intent_does_not_predict_before_reconciliation() {
        let mut renderer = Renderer::default();
        assert!(renderer.cursor_prediction_requested());
        assert!(!renderer.predict_cursor_bytes(b"l", 1));
        assert!(!renderer.toggle_cursor_prediction());
        assert!(!renderer.predict_cursor_bytes(b"l", 2));
        assert!(renderer.toggle_cursor_prediction());
        assert!(!renderer.predict_cursor_bytes(b"l", 3));
    }

    #[test]
    fn negotiated_row_checkpoint_and_delta_render_cells_without_parser_reconstruction() {
        let mut renderer = Renderer::default();
        let checkpoint = crate::row_state::RowFrame {
            buffer: 7,
            epoch: 4,
            origin: 4 << 16,
            rows: 1,
            cols: 2,
            alternate: false,
            cursor_row: 0,
            cursor_col: 0,
            cursor_visible: true,
            bracketed_paste: false,
            checkpoint: true,
            cells: vec![crate::row_state::RowRecord {
                id: (4 << 16),
                index: 0,
                wrapped: true,
                start_col: 0,
                cells: vec![row_cell("界", true, false), row_cell("", false, true)],
            }],
        };
        for payload in crate::server::encode_row_frame_parts(checkpoint.clone()).unwrap() {
            renderer
                .apply_frame(crate::server::ROW_CHECKPOINT, &payload)
                .unwrap();
        }
        assert!(!renderer.parsers.contains_key(&7));
        assert_eq!(renderer.row_screens[&7].cells[0].cells[0].contents, "界");
        assert!(renderer.row_screens[&7].cells[0].wrapped);

        let delta = crate::row_state::RowFrame {
            cursor_col: 1,
            cursor_visible: false,
            bracketed_paste: true,
            checkpoint: false,
            cells: vec![crate::row_state::RowRecord {
                id: (4 << 16),
                index: 0,
                wrapped: false,
                start_col: 0,
                cells: vec![row_cell("雪", true, false), row_cell("", false, true)],
            }],
            ..checkpoint
        };
        for payload in crate::server::encode_row_frame_parts(delta).unwrap() {
            renderer
                .apply_frame(crate::server::ROW_UPDATE, &payload)
                .unwrap();
        }
        let screen = &renderer.row_screens[&7];
        assert_eq!(screen.cells[0].cells[0].contents, "雪");
        assert!(!screen.cells[0].wrapped);
        assert_eq!(screen.cursor_col, 1);
        assert!(!screen.cursor_visible);
        assert!(screen.bracketed_paste);

        let mut output = Vec::new();
        draw_row_pane(
            &mut output,
            PaneRect {
                x: 0,
                y: 0,
                width: 2,
                height: 1,
            },
            screen,
            None,
            0,
            None,
            &crate::config::Config::default(),
            ResolvedVimColors::new(&crate::config::Config::default()),
        )
        .unwrap();
        assert!(
            output
                .windows("雪".len())
                .any(|window| window == "雪".as_bytes())
        );
    }

    #[test]
    fn compact_changed_cell_run_preserves_other_cells_and_validates_baseline() {
        let mut renderer = Renderer::default();
        let mut checkpoint = crate::row_state::RowFrame {
            buffer: 8,
            epoch: 3,
            origin: 3 << 16,
            rows: 1,
            cols: 4,
            alternate: false,
            cursor_row: 0,
            cursor_col: 0,
            cursor_visible: true,
            bracketed_paste: false,
            checkpoint: true,
            cells: vec![crate::row_state::RowRecord {
                id: (3 << 16),
                index: 0,
                wrapped: false,
                start_col: 0,
                cells: vec![
                    row_cell("a", false, false),
                    row_cell("b", false, false),
                    row_cell("c", false, false),
                    row_cell("d", false, false),
                ],
            }],
        };
        for payload in crate::server::encode_row_frame_parts(checkpoint.clone()).unwrap() {
            renderer
                .apply_frame(crate::server::ROW_CHECKPOINT, &payload)
                .unwrap();
        }
        checkpoint.checkpoint = false;
        checkpoint.cursor_col = 2;
        checkpoint.cells = vec![crate::row_state::RowRecord {
            id: (3 << 16),
            index: 0,
            wrapped: false,
            start_col: 2,
            cells: vec![row_cell("X", false, false)],
        }];
        let frames: Vec<_> = crate::server::encode_row_frame_parts(checkpoint)
            .unwrap()
            .into_iter()
            .map(|payload| (crate::server::ROW_UPDATE, payload))
            .collect();
        renderer.validate_row_parts(&frames).unwrap();
        for (_, payload) in frames {
            renderer
                .apply_frame(crate::server::ROW_UPDATE, &payload)
                .unwrap();
        }
        let cells = &renderer.row_screens[&8].cells[0].cells;
        assert_eq!(
            cells
                .iter()
                .map(|cell| cell.contents.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "X", "d"]
        );
    }

    #[test]
    fn invalid_later_delta_rejects_whole_checkpoint_transaction() {
        let renderer = Renderer::default();
        let checkpoint = crate::row_state::RowFrame {
            buffer: 12,
            epoch: 8,
            origin: 12,
            rows: 1,
            cols: 1,
            alternate: false,
            cursor_row: 0,
            cursor_col: 0,
            cursor_visible: true,
            bracketed_paste: false,
            checkpoint: true,
            cells: vec![crate::row_state::RowRecord {
                id: 12,
                index: 0,
                wrapped: false,
                start_col: 0,
                cells: vec![row_cell("a", false, false)],
            }],
        };
        let mut invalid_delta = checkpoint.clone();
        invalid_delta.epoch = 9;
        invalid_delta.checkpoint = false;
        invalid_delta.cells[0].cells[0] = row_cell("b", false, false);
        let mut frames: Vec<_> = crate::server::encode_row_frame_parts(checkpoint)
            .unwrap()
            .into_iter()
            .map(|payload| (crate::server::ROW_CHECKPOINT, payload))
            .collect();
        frames.extend(
            crate::server::encode_row_frame_parts(invalid_delta)
                .unwrap()
                .into_iter()
                .map(|payload| (crate::server::ROW_UPDATE, payload)),
        );
        assert!(renderer.validate_row_parts(&frames).is_err());
        assert!(renderer.row_screens.is_empty());
    }

    #[test]
    fn row_part_assembly_rejects_overlimit_and_incomplete_streams() {
        use crate::row_state::{MAX_ROW_FRAME_BYTES, ROW_FRAME_PART_BYTES, RowFramePart};
        let mut renderer = Renderer::default();
        let overlimit = RowFramePart {
            buffer: 1,
            epoch: 1,
            part: 0,
            parts: u32::try_from(MAX_ROW_FRAME_BYTES.div_ceil(ROW_FRAME_PART_BYTES) + 1).unwrap(),
            data: vec![0],
        };
        assert!(
            renderer
                .apply_frame(crate::server::ROW_CHECKPOINT, &overlimit.encode(),)
                .is_err()
        );
        assert!(renderer.pending_row_frames.is_empty());
        assert_eq!(renderer.pending_row_bytes, 0);

        let first = RowFramePart {
            buffer: 1,
            epoch: 2,
            part: 0,
            parts: 2,
            data: vec![0; ROW_FRAME_PART_BYTES],
        };
        renderer
            .apply_frame(crate::server::ROW_CHECKPOINT, &first.encode())
            .unwrap();
        assert!(renderer.row_screens.is_empty());
        assert!(renderer.finish_row_frames().is_err());
        assert!(renderer.pending_row_frames.is_empty());
        assert_eq!(renderer.pending_row_bytes, 0);

        renderer
            .apply_frame(crate::server::ROW_CHECKPOINT, &first.encode())
            .unwrap();
        let interleaved = RowFramePart {
            buffer: 2,
            epoch: 2,
            part: 0,
            parts: 2,
            data: vec![0; ROW_FRAME_PART_BYTES],
        };
        assert!(
            renderer
                .apply_frame(crate::server::ROW_CHECKPOINT, &interleaved.encode())
                .is_err()
        );
        assert!(renderer.pending_row_frames.is_empty());
        assert_eq!(renderer.pending_row_bytes, 0);
    }

    fn checkpoint_payload() -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "buffer": 7,
            "mode": "normal",
            "cursor_row": 0,
            "cursor_col": 0,
            "selection": null,
            "matches": [],
            "active_match": null,
            "prompt": null,
            "app_control": false,
            "history_len": 0,
            "scrollback": 0,
            "operator_pending": null,
            "operator_count_started": false,
            "checkpoint_version": 1,
            "continuation_eligible": true,
            "server_retained_history_start": 0,
            "server_retained_history_end": 0,
            "screen_start": 0,
            "screen_end": 2
        }))
        .unwrap()
    }

    #[test]
    fn cursor_delta_updates_only_the_targeted_vim_view() {
        let mut renderer = Renderer::default();
        renderer
            .apply_frame(INITIAL_CHECKPOINT, &checkpoint_payload())
            .unwrap();
        let mut delta = Vec::new();
        delta.extend_from_slice(&7_u64.to_be_bytes());
        delta.extend_from_slice(&3_u64.to_be_bytes());
        delta.extend_from_slice(&5_u16.to_be_bytes());
        renderer.apply_frame(VIM_CURSOR_STATE, &delta).unwrap();
        let view = &renderer.vim[&7];
        assert_eq!((view.cursor_row, view.cursor_col), (3, 5));
        assert!(
            renderer
                .apply_frame(VIM_CURSOR_STATE, &delta[..17])
                .is_err()
        );
    }

    #[test]
    fn initial_checkpoint_remains_separate_from_live_vim_cursor() {
        let mut renderer = Renderer::default();
        let payload = serde_json::json!({
            "buffer": 7,
            "mode": "normal",
            "cursor_row": 4,
            "cursor_col": 2,
            "selection": null,
            "matches": [],
            "active_match": null,
            "prompt": null,
            "app_control": false,
            "history_len": 4,
            "scrollback": 0,
            "operator_pending": null,
            "operator_count_started": false,
            "checkpoint_version": 1,
            "continuation_eligible": true,
            "server_retained_history_start": 0,
            "server_retained_history_end": 4,
            "screen_start": 4,
            "screen_end": 28
        });
        renderer
            .apply_frame(INITIAL_CHECKPOINT, &serde_json::to_vec(&payload).unwrap())
            .unwrap();
        let view = renderer.vim.get(&7).unwrap();
        assert!(view.continuation_eligible);
        assert_eq!(
            (
                view.server_retained_history_start,
                view.server_retained_history_end,
            ),
            (0, 4)
        );

        let mut live_state = payload.clone();
        live_state["cursor_row"] = serde_json::json!(5);
        for field in [
            "checkpoint_version",
            "continuation_eligible",
            "server_retained_history_start",
            "server_retained_history_end",
            "screen_start",
            "screen_end",
        ] {
            live_state.as_object_mut().unwrap().remove(field);
        }
        renderer
            .apply_frame(VIM_STATE, &serde_json::to_vec(&live_state).unwrap())
            .unwrap();
        assert_eq!(renderer.vim.get(&7).unwrap().cursor_row, 5);
        assert_eq!(renderer.vim.get(&7).unwrap().checkpoint_version, Some(1));
        assert!(renderer.initial_checkpoint(7).is_some());

        let mut unsupported = payload;
        unsupported["checkpoint_version"] = serde_json::json!(3);
        assert!(
            renderer
                .apply_frame(
                    INITIAL_CHECKPOINT,
                    &serde_json::to_vec(&unsupported).unwrap()
                )
                .is_err()
        );
        unsupported["checkpoint_version"] = serde_json::json!(2);
        renderer
            .apply_frame(
                INITIAL_CHECKPOINT,
                &serde_json::to_vec(&unsupported).unwrap(),
            )
            .unwrap();
        assert_eq!(renderer.initial_checkpoint(7).unwrap().version, 2);
    }

    #[test]
    fn screen_output_and_history_invalidate_checkpoint_but_vim_and_layout_updates_preserve_it() {
        let mut renderer = Renderer::default();
        let mut screen = Vec::from(7u64.to_be_bytes());
        screen.extend_from_slice(&2u16.to_be_bytes());
        screen.extend_from_slice(&10u16.to_be_bytes());
        renderer.apply_frame(BUFFER_SNAPSHOT, &screen).unwrap();

        let attach = |renderer: &mut Renderer| {
            renderer
                .apply_frame(INITIAL_CHECKPOINT, &checkpoint_payload())
                .unwrap();
            assert!(renderer.initial_checkpoint(7).is_some());
        };

        let mut output = Vec::from(7u64.to_be_bytes());
        output.extend_from_slice(b"x");
        attach(&mut renderer);
        renderer.apply_frame(BUFFER_OUTPUT, &output).unwrap();
        assert!(renderer.initial_checkpoint(7).is_none());

        attach(&mut renderer);
        renderer.apply_frame(BUFFER_SNAPSHOT, &screen).unwrap();
        assert!(renderer.initial_checkpoint(7).is_none());

        attach(&mut renderer);
        let mut live_state: serde_json::Value =
            serde_json::from_slice(&checkpoint_payload()).unwrap();
        for field in [
            "checkpoint_version",
            "continuation_eligible",
            "server_retained_history_start",
            "server_retained_history_end",
            "screen_start",
            "screen_end",
        ] {
            live_state.as_object_mut().unwrap().remove(field);
        }
        renderer
            .apply_frame(VIM_STATE, &serde_json::to_vec(&live_state).unwrap())
            .unwrap();
        assert!(renderer.initial_checkpoint(7).is_some());

        attach(&mut renderer);
        let mut history = Vec::from(7u64.to_be_bytes());
        history.extend_from_slice(&2u16.to_be_bytes());
        history.extend_from_slice(&10u16.to_be_bytes());
        history.extend_from_slice(&0u32.to_be_bytes());
        renderer
            .apply_frame(crate::server::HISTORY_SNAPSHOT, &history)
            .unwrap();
        assert!(renderer.initial_checkpoint(7).is_some());
        let mut scrolled_history = history;
        scrolled_history[12..16].copy_from_slice(&1u32.to_be_bytes());
        renderer
            .apply_frame(crate::server::HISTORY_SNAPSHOT, &scrolled_history)
            .unwrap();
        assert!(renderer.initial_checkpoint(7).is_none());

        attach(&mut renderer);
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 7 },
            focused_window: 1,
            active_buffer: Some(7),
            buffers: vec![7],
            buffer_names: HashMap::new(),
        });
        assert!(renderer.initial_checkpoint(7).is_some());
    }
    #[test]
    fn bracketed_paste_follows_focused_buffer_and_rename_prompt() {
        let mut renderer = Renderer::default();
        for (id, mode) in [(1u64, b"\x1b[?2004h".as_slice()), (2, b"".as_slice())] {
            let mut snapshot = Vec::from(id.to_be_bytes());
            snapshot.extend_from_slice(&2u16.to_be_bytes());
            snapshot.extend_from_slice(&10u16.to_be_bytes());
            snapshot.extend_from_slice(mode);
            renderer.apply_frame(BUFFER_SNAPSHOT, &snapshot).unwrap();
        }
        let layout = |buffer| LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer },
            focused_window: 1,
            active_buffer: Some(buffer),
            buffers: vec![1, 2],
            buffer_names: HashMap::new(),
        };
        renderer.set_layout(layout(1));
        let mut output = Vec::new();
        renderer.draw(&mut output, 10, 3).unwrap();
        assert!(output.windows(8).any(|bytes| bytes == b"\x1b[?2004h"));
        output.clear();
        renderer.set_prompt(Some(("rename".into(), 6)));
        renderer.draw(&mut output, 10, 3).unwrap();
        assert!(output.windows(8).any(|bytes| bytes == b"\x1b[?2004l"));
        output.clear();
        renderer.set_prompt(None);
        renderer.draw(&mut output, 10, 3).unwrap();
        assert!(output.windows(8).any(|bytes| bytes == b"\x1b[?2004h"));
        output.clear();
        renderer.set_layout(layout(2));
        renderer.draw(&mut output, 10, 3).unwrap();
        assert!(output.windows(8).any(|bytes| bytes == b"\x1b[?2004l"));
    }
    #[test]
    fn input_context_tracks_mode_and_application_control() {
        let mut renderer = Renderer::default();
        assert_eq!(renderer.input_context(), InputContext::AppDisabled);
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 1 },
            focused_window: 1,
            active_buffer: Some(1),
            buffers: vec![1],
            buffer_names: HashMap::new(),
        });
        for (mode, expected) in [
            ("insert", InputContext::Insert),
            ("normal", InputContext::Normal),
            ("visual", InputContext::Visual),
            ("visual-line", InputContext::Visual),
            ("visual-block", InputContext::Visual),
            ("search", InputContext::Search),
        ] {
            let state = serde_json::json!({
                "buffer": 1,
                "mode": mode,
                "cursor_row": 0,
                "cursor_col": 0,
                "selection": null,
                "matches": [],
                "active_match": null,
                "prompt": null,
                "app_control": false,
                "history_len": 0,
                "scrollback": 0
            });
            renderer
                .apply_frame(VIM_STATE, &serde_json::to_vec(&state).unwrap())
                .unwrap();
            assert_eq!(renderer.input_context(), expected);
        }
        let state = serde_json::json!({
            "buffer": 1,
            "mode": "normal",
            "cursor_row": 0,
            "cursor_col": 0,
            "selection": null,
            "matches": [],
            "active_match": null,
            "prompt": null,
            "app_control": true,
            "history_len": 0,
            "scrollback": 0
        });
        renderer
            .apply_frame(VIM_STATE, &serde_json::to_vec(&state).unwrap())
            .unwrap();
        assert_eq!(renderer.input_context(), InputContext::AppDisabled);
    }

    #[test]
    fn shared_operator_snapshot_keeps_remapped_inner_object_selector_for_each_client() {
        let mut config = crate::config::Config::default();
        config.bindings.insert("vim_yank_inner".into(), "x".into());
        let mut clients = [
            (
                Renderer::with_config(config.clone()),
                crate::input::InputDecoder::configured(&config),
            ),
            (
                Renderer::with_config(config.clone()),
                crate::input::InputDecoder::configured(&config),
            ),
        ];
        let layout = || LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 1 },
            focused_window: 1,
            active_buffer: Some(1),
            buffers: vec![1],
            buffer_names: HashMap::new(),
        };
        let snapshot = |operator_pending: &str, operator_count_started: bool| {
            serde_json::json!({
                "buffer": 1,
                "mode": "normal",
                "selection_mode": null,
                "cursor_row": 0,
                "cursor_col": 0,
                "selection": null,
                "matches": [],
                "active_match": null,
                "prompt": null,
                "app_control": false,
                "history_len": 0,
                "scrollback": 0,
                "operator_pending": operator_pending,
                "operator_count_started": operator_count_started
            })
        };
        for (renderer, decoder) in &mut clients {
            renderer.set_layout(layout());
            let state = serde_json::to_vec(&snapshot("y", false)).unwrap();
            renderer.apply_frame(VIM_STATE, &state).unwrap();
            if let Some((operator_pending, count_started)) = renderer.take_operator_pending() {
                decoder.sync_operator(operator_pending.as_deref(), count_started);
            }
        }

        let (_, client_decoder) = &mut clients[1];
        let actions = client_decoder.feed_with_context(b"x", InputContext::Normal);
        assert_eq!(
            actions,
            vec![crate::input::InputAction::Command(
                crate::input::InputCommand {
                    kind: crate::server::VIM_KEY,
                    payload: b"i",
                }
            )]
        );

        let state = serde_json::to_vec(&snapshot("yi", false)).unwrap();
        for (renderer, decoder) in &mut clients {
            renderer.apply_frame(VIM_STATE, &state).unwrap();
            if let Some((operator_pending, count_started)) = renderer.take_operator_pending() {
                decoder.sync_operator(operator_pending.as_deref(), count_started);
            }
            assert_eq!(
                decoder.feed_with_context(b"w", InputContext::Normal),
                vec![crate::input::InputAction::Bytes(b"w".to_vec())]
            );
        }
    }

    #[test]
    fn operator_count_started_survives_snapshot_and_zero_selector_input() {
        let config = crate::config::Config::default();
        let mut renderer = Renderer::with_config(config.clone());
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 1 },
            focused_window: 1,
            active_buffer: Some(1),
            buffers: vec![1],
            buffer_names: HashMap::new(),
        });
        let state = serde_json::json!({
            "buffer": 1,
            "mode": "normal",
            "cursor_row": 0,
            "cursor_col": 0,
            "selection": null,
            "matches": [],
            "active_match": null,
            "prompt": null,
            "app_control": false,
            "history_len": 0,
            "scrollback": 0,
            "operator_pending": "yi",
            "operator_count_started": true
        });
        renderer
            .apply_frame(VIM_STATE, &serde_json::to_vec(&state).unwrap())
            .unwrap();
        let mut decoder = crate::input::InputDecoder::configured(&config);
        let (operator_pending, count_started) = renderer.take_operator_pending().unwrap();
        assert_eq!(operator_pending.as_deref(), Some("yi"));
        assert!(count_started);
        decoder.sync_operator(operator_pending.as_deref(), count_started);
        assert_eq!(
            decoder.feed_with_context(b"0w", InputContext::Normal),
            vec![crate::input::InputAction::Bytes(b"0w".to_vec())]
        );
    }

    #[test]
    fn absent_operator_snapshot_does_not_clear_local_pending_state() {
        let mut renderer = Renderer::default();
        let mut decoder = crate::input::InputDecoder::default();
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 1 },
            focused_window: 1,
            active_buffer: Some(1),
            buffers: vec![1],
            buffer_names: HashMap::new(),
        });
        let legacy_state = serde_json::json!({
            "buffer": 1,
            "mode": "normal",
            "cursor_row": 0,
            "cursor_col": 0,
            "selection": null,
            "matches": [],
            "active_match": null,
            "prompt": null,
            "app_control": false,
            "history_len": 0,
            "scrollback": 0
        });
        renderer
            .apply_frame(VIM_STATE, &serde_json::to_vec(&legacy_state).unwrap())
            .unwrap();
        if let Some((operator_pending, count_started)) = renderer.take_operator_pending() {
            decoder.sync_operator(operator_pending.as_deref(), count_started);
        }
        decoder.feed_with_context(b"y", InputContext::Normal);
        assert_eq!(renderer.take_operator_pending(), None);
        assert_eq!(
            decoder.feed_with_context(b"w", InputContext::Normal),
            vec![crate::input::InputAction::Bytes(b"w".to_vec())]
        );
    }

    #[test]
    fn snapshots_initialize_and_output_updates_the_matching_buffer() {
        let mut renderer = Renderer::default();
        let mut snapshot = Vec::from(7u64.to_be_bytes());
        snapshot.extend_from_slice(&2u16.to_be_bytes());
        snapshot.extend_from_slice(&4u16.to_be_bytes());
        snapshot.extend_from_slice(b"abcd");
        renderer.apply_frame(BUFFER_SNAPSHOT, &snapshot).unwrap();
        assert_eq!(
            renderer.parsers[&7].screen().cell(0, 0).unwrap().contents(),
            "a"
        );

        let mut output = Vec::from(7u64.to_be_bytes());
        output.extend_from_slice(b"\x1b[1;2H!");
        renderer.apply_frame(BUFFER_OUTPUT, &output).unwrap();
        assert_eq!(
            renderer.parsers[&7].screen().cell(0, 1).unwrap().contents(),
            "!"
        );
        assert!(!renderer.parsers.contains_key(&8));
    }

    #[test]
    fn historical_view_does_not_stop_live_parser_and_can_return_to_live() {
        let mut renderer = Renderer::default();
        let mut live = Vec::from(7u64.to_be_bytes());
        live.extend_from_slice(&2u16.to_be_bytes());
        live.extend_from_slice(&4u16.to_be_bytes());
        live.extend_from_slice(b"live");
        renderer.apply_frame(BUFFER_SNAPSHOT, &live).unwrap();

        let mut history = Vec::from(7u64.to_be_bytes());
        history.extend_from_slice(&2u16.to_be_bytes());
        history.extend_from_slice(&4u16.to_be_bytes());
        history.extend_from_slice(&1u32.to_be_bytes());
        history.extend_from_slice(b"past");
        renderer
            .apply_frame(crate::server::HISTORY_SNAPSHOT, &history)
            .unwrap();
        assert_eq!(
            renderer.history_parsers[&7]
                .screen()
                .cell(0, 0)
                .unwrap()
                .contents(),
            "p"
        );

        let mut output = Vec::from(7u64.to_be_bytes());
        output.extend_from_slice(b"\x1b[1;1H!");
        renderer.apply_frame(BUFFER_OUTPUT, &output).unwrap();
        assert_eq!(
            renderer.parsers[&7].screen().cell(0, 0).unwrap().contents(),
            "!"
        );
        assert_eq!(
            renderer.history_parsers[&7]
                .screen()
                .cell(0, 0)
                .unwrap()
                .contents(),
            "p"
        );

        history[12..16].copy_from_slice(&0u32.to_be_bytes());
        renderer
            .apply_frame(crate::server::HISTORY_SNAPSHOT, &history)
            .unwrap();
        assert!(!renderer.history_parsers.contains_key(&7));
    }

    #[test]
    fn drawing_centers_the_buffer_over_the_pattern() {
        let mut renderer = Renderer::default();
        let mut snapshot = Vec::from(7u64.to_be_bytes());
        snapshot.extend_from_slice(&2u16.to_be_bytes());
        snapshot.extend_from_slice(&4u16.to_be_bytes());
        snapshot.extend_from_slice("界x".as_bytes());
        renderer.apply_frame(BUFFER_SNAPSHOT, &snapshot).unwrap();
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 7 },
            focused_window: 1,
            active_buffer: Some(7),
            buffers: vec![7],
            buffer_names: HashMap::from([(7, "7".into())]),
        });

        let mut output = Vec::new();
        renderer.draw(&mut output, 10, 6).unwrap();
        assert!(!output.windows(5).any(|bytes| bytes == b"\x1b[59m"));
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(6).unwrap(),
            std::num::NonZeroU16::new(10).unwrap(),
            0,
        );
        terminal.process(&output);
        let screen = terminal.screen();
        assert_eq!(screen.cell(0, 0).unwrap().contents(), "[");
        assert_eq!(screen.cell(1, 0).unwrap().contents(), ".");
        assert_eq!(screen.cell(2, 3).unwrap().contents(), "界");
        assert!(screen.cell(2, 4).unwrap().is_wide_continuation());
        assert_eq!(screen.cell(2, 5).unwrap().contents(), "x");
    }

    #[test]
    fn first_pane_cell_retains_its_colors_before_default_text() {
        let mut renderer = Renderer::default();
        let mut snapshot = Vec::from(1u64.to_be_bytes());
        snapshot.extend_from_slice(&2u16.to_be_bytes());
        snapshot.extend_from_slice(&4u16.to_be_bytes());
        snapshot.extend_from_slice(b"\x1b[31;44mX\x1b[0mY");
        renderer.apply_frame(BUFFER_SNAPSHOT, &snapshot).unwrap();
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 1 },
            focused_window: 1,
            active_buffer: Some(1),
            buffers: vec![1],
            buffer_names: HashMap::from([(1, "1".into())]),
        });

        let mut output = Vec::new();
        renderer.draw(&mut output, 4, 3).unwrap();
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(3).unwrap(),
            std::num::NonZeroU16::new(4).unwrap(),
            0,
        );
        terminal.process(&output);
        let screen = terminal.screen();
        let first = screen.cell(1, 0).unwrap();
        assert_eq!(first.contents(), "X");
        if std::env::var("NO_COLOR").is_ok_and(|value| !value.is_empty()) {
            assert_eq!(first.fgcolor(), VtColor::Default);
            assert_eq!(first.bgcolor(), VtColor::Default);
        } else {
            assert_eq!(first.fgcolor(), VtColor::Idx(1));
            assert_eq!(first.bgcolor(), VtColor::Idx(4));
        }
        let next = screen.cell(1, 1).unwrap();
        assert_eq!(next.contents(), "Y");
        assert_eq!(next.fgcolor(), VtColor::Default);
        assert_eq!(next.bgcolor(), VtColor::Default);
    }

    #[test]
    fn buffer_line_displays_shared_names_and_marks_the_active_buffer() {
        let mut renderer = Renderer::default();
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 8 },
            focused_window: 1,
            active_buffer: Some(8),
            buffers: vec![7, 8],
            buffer_names: HashMap::from([(7, "shell".into()), (8, "雪".into())]),
        });

        let mut output = Vec::new();
        renderer.draw(&mut output, 20, 3).unwrap();
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(3).unwrap(),
            std::num::NonZeroU16::new(20).unwrap(),
            0,
        );
        terminal.process(&output);
        let screen = terminal.screen();

        assert_eq!(screen.cell(0, 0).unwrap().contents(), "s");
        assert_eq!(screen.cell(0, 7).unwrap().contents(), "[");
        assert_eq!(screen.cell(0, 8).unwrap().contents(), "雪");
        assert!(screen.cell(0, 9).unwrap().is_wide_continuation());
        assert_eq!(screen.cell(0, 10).unwrap().contents(), "]");
        assert_eq!(
            (15..20)
                .map(|column| screen.cell(0, column).unwrap().contents())
                .collect::<String>(),
            "P:n/a"
        );
        if !std::env::var("NO_COLOR").is_ok_and(|value| !value.is_empty()) {
            let marker = screen.cell(0, 7).unwrap();
            let name = screen.cell(0, 8).unwrap();
            assert_eq!(marker.fgcolor(), name.fgcolor());
            assert_eq!(marker.bgcolor(), name.bgcolor());
            assert_eq!(screen.cell(0, 10).unwrap().fgcolor(), name.fgcolor());
            assert_eq!(screen.cell(0, 10).unwrap().bgcolor(), name.bgcolor());
        }
    }
    #[test]
    fn configured_buffer_markers_use_per_state_text_and_separator_colors() {
        let mut config = crate::config::Config::default();
        config.buffer_line.focused_prefix = "".into();
        config.buffer_line.focused_suffix = "".into();
        config.buffer_line.shown_prefix = "<".into();
        config.buffer_line.shown_suffix = ">".into();
        config.buffer_line.hidden_prefix = "{".into();
        config.buffer_line.hidden_suffix = "}".into();
        config.buffer_line.marker_color = true;
        config.buffer_line.focused_background = "blue".into();
        config.buffer_line.shown_background = "green".into();
        config.buffer_line.hidden_background = "red".into();
        config.buffer_line.focused_prefix_foreground = Some("red".into());
        config.buffer_line.focused_prefix_background = Some("blue".into());
        config.buffer_line.focused_suffix_foreground = Some("yellow".into());
        config.buffer_line.shown_prefix_background = Some("magenta".into());
        config.buffer_line.shown_suffix_foreground = Some("cyan".into());
        config.buffer_line.hidden_suffix_foreground = Some("black".into());
        config.buffer_line.hidden_suffix_background = Some("white".into());
        let mut renderer = Renderer::with_config(config);
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Split {
                axis: crate::layout::Axis::Vertical,
                ratio: 50,
                first: Box::new(crate::layout::WindowNode::Window { id: 1, buffer: 1 }),
                second: Box::new(crate::layout::WindowNode::Window { id: 2, buffer: 2 }),
            },
            focused_window: 1,
            active_buffer: Some(1),
            buffers: vec![1, 2, 3],
            buffer_names: HashMap::from([(1, "A".into()), (2, "B".into()), (3, "C".into())]),
        });

        let mut output = Vec::new();
        renderer.draw(&mut output, 20, 3).unwrap();
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(3).unwrap(),
            std::num::NonZeroU16::new(20).unwrap(),
            0,
        );
        terminal.process(&output);
        let screen = terminal.screen();
        assert_eq!(screen.cell(0, 0).unwrap().contents(), "");
        assert_eq!(screen.cell(0, 1).unwrap().contents(), "A");
        assert_eq!(screen.cell(0, 2).unwrap().contents(), "");
        assert_eq!(screen.cell(0, 5).unwrap().contents(), "<");
        assert_eq!(screen.cell(0, 6).unwrap().contents(), "B");
        assert_eq!(screen.cell(0, 7).unwrap().contents(), ">");
        assert_eq!(screen.cell(0, 10).unwrap().contents(), "{");
        assert_eq!(screen.cell(0, 11).unwrap().contents(), "C");
        assert_eq!(screen.cell(0, 12).unwrap().contents(), "}");
        if !std::env::var("NO_COLOR").is_ok_and(|value| !value.is_empty()) {
            let focused_marker = screen.cell(0, 0).unwrap();
            assert_eq!(focused_marker.fgcolor(), VtColor::Idx(9));
            assert_eq!(focused_marker.bgcolor(), VtColor::Idx(12));
            let focused_name = screen.cell(0, 1).unwrap();
            assert_eq!(focused_name.fgcolor(), VtColor::Idx(15));
            assert_eq!(focused_name.bgcolor(), VtColor::Idx(12));
            assert_eq!(screen.cell(0, 2).unwrap().fgcolor(), VtColor::Idx(11));
            assert_eq!(screen.cell(0, 2).unwrap().bgcolor(), VtColor::Idx(12));
            let shown_marker = screen.cell(0, 5).unwrap();
            assert_eq!(shown_marker.fgcolor(), VtColor::Idx(8));
            assert_eq!(shown_marker.bgcolor(), VtColor::Idx(13));
            let shown_suffix = screen.cell(0, 7).unwrap();
            assert_eq!(shown_suffix.fgcolor(), VtColor::Idx(14));
            assert_eq!(shown_suffix.bgcolor(), VtColor::Idx(10));
            let hidden_marker = screen.cell(0, 10).unwrap();
            assert_eq!(hidden_marker.fgcolor(), VtColor::Idx(8));
            assert_eq!(hidden_marker.bgcolor(), VtColor::Idx(9));
            let hidden_suffix = screen.cell(0, 12).unwrap();
            assert_eq!(hidden_suffix.fgcolor(), VtColor::Idx(0));
            assert_eq!(hidden_suffix.bgcolor(), VtColor::Idx(15));
        }
    }

    #[test]
    fn custom_buffer_markers_clip_on_unicode_cell_boundaries() {
        let mut config = crate::config::Config::default();
        config.buffer_line.focused_prefix = "界".into();
        config.buffer_line.focused_suffix = "".into();
        let mut renderer = Renderer::with_config(config);
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 1 },
            focused_window: 1,
            active_buffer: Some(1),
            buffers: vec![1],
            buffer_names: HashMap::from([(1, "雪".into())]),
        });

        let mut output = Vec::new();
        renderer.draw(&mut output, 3, 3).unwrap();
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(3).unwrap(),
            std::num::NonZeroU16::new(3).unwrap(),
            0,
        );
        terminal.process(&output);
        let screen = terminal.screen();
        assert_eq!(screen.cell(0, 0).unwrap().contents(), "界");
        assert!(screen.cell(0, 1).unwrap().is_wide_continuation());
        assert_eq!(screen.cell(0, 2).unwrap().contents(), " ");
    }

    #[test]
    fn rename_prompt_shows_edit_text_then_restores_buffer_line() {
        let mut renderer = Renderer::default();
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 7 },
            focused_window: 1,
            active_buffer: Some(7),
            buffers: vec![7],
            buffer_names: HashMap::from([(7, "shell".into())]),
        });
        renderer.set_prompt(Some(("Rename 7: shell".into(), 15)));

        let mut output = Vec::new();
        renderer.draw(&mut output, 20, 3).unwrap();
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(3).unwrap(),
            std::num::NonZeroU16::new(20).unwrap(),
            0,
        );
        terminal.process(&output);
        {
            let screen = terminal.screen();
            assert_eq!(screen.cell(0, 0).unwrap().contents(), "R");
            assert_eq!(screen.cell(0, 10).unwrap().contents(), "s");
            assert_eq!(screen.cursor_position(), (0, 15));
        }

        renderer.set_prompt(None);
        output.clear();
        renderer.draw(&mut output, 20, 3).unwrap();
        terminal.process(&output);
        assert_eq!(terminal.screen().cell(0, 0).unwrap().contents(), "[");
    }

    #[test]
    fn rename_prompt_positions_cursor_by_unicode_display_width() {
        let mut renderer = Renderer::default();
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 7 },
            focused_window: 1,
            active_buffer: Some(7),
            buffers: vec![7],
            buffer_names: HashMap::new(),
        });
        let prompt = "名前: x";
        renderer.set_prompt(Some((prompt.into(), "名前: ".len())));

        let mut output = Vec::new();
        renderer.draw(&mut output, 20, 3).unwrap();
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(3).unwrap(),
            std::num::NonZeroU16::new(20).unwrap(),
            0,
        );
        terminal.process(&output);
        assert_eq!(terminal.screen().cursor_position(), (0, 6));
    }

    #[test]
    fn rename_prompt_inherits_colors_and_accepts_overrides() {
        for (overrides, expected_fg, expected_bg) in [
            ("", VtColor::Rgb(255, 158, 100), VtColor::Rgb(22, 22, 30)),
            (
                "rename_foreground = \"#010203\"\nrename_background = \"#040506\"\n",
                VtColor::Rgb(1, 2, 3),
                VtColor::Rgb(4, 5, 6),
            ),
        ] {
            let config: crate::config::Config = toml::from_str(&format!(
                "[buffer_line]\nbold = false\nfocused_foreground = \"#ff9e64\"\nbackground = \"#16161e\"\n{overrides}"
            )).unwrap();
            let mut output = Vec::new();
            draw_header_line(&mut output, "Rename 7: shell", 20, &config).unwrap();
            let mut terminal = Parser::new(
                std::num::NonZeroU16::new(3).unwrap(),
                std::num::NonZeroU16::new(20).unwrap(),
                0,
            );
            terminal.process(&output);
            let cell = terminal.screen().cell(0, 0).unwrap();
            assert_eq!(cell.contents(), "R");
            assert!(!cell.bold());
            if !std::env::var("NO_COLOR").is_ok_and(|value| !value.is_empty()) {
                assert_eq!(cell.fgcolor(), expected_fg);
                assert_eq!(cell.bgcolor(), expected_bg);
                assert_eq!(
                    terminal.screen().cell(0, 19).unwrap().bgcolor(),
                    expected_bg
                );
            }
        }
    }

    #[test]
    fn buffer_line_background_does_not_bleed_into_the_pane() {
        let mut renderer = Renderer::default();
        let mut snapshot = Vec::from(1u64.to_be_bytes());
        snapshot.extend_from_slice(&4u16.to_be_bytes());
        snapshot.extend_from_slice(&10u16.to_be_bytes());
        snapshot.extend_from_slice(b"prompt");
        renderer.apply_frame(BUFFER_SNAPSHOT, &snapshot).unwrap();
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 1 },
            focused_window: 1,
            active_buffer: Some(1),
            buffers: vec![1, 2, 3, 4, 5],
            buffer_names: HashMap::from([
                (1, "1".into()),
                (2, "2".into()),
                (3, "3".into()),
                (4, "4".into()),
                (5, "5".into()),
            ]),
        });

        let mut output = Vec::new();
        renderer.draw(&mut output, 10, 5).unwrap();
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(5).unwrap(),
            std::num::NonZeroU16::new(10).unwrap(),
            0,
        );
        terminal.process(&output);
        let screen = terminal.screen();

        let header_background = screen.cell(0, 0).unwrap().bgcolor();
        let pane_background = screen.cell(1, 0).unwrap().bgcolor();
        if std::env::var("NO_COLOR").is_ok_and(|value| !value.is_empty()) {
            assert_eq!(header_background, pane_background);
        } else {
            assert_ne!(header_background, pane_background);
        }
    }

    #[test]
    fn full_screen_redraw_stays_compact() {
        let mut renderer = Renderer::default();
        let mut snapshot = Vec::from(1u64.to_be_bytes());
        snapshot.extend_from_slice(&23u16.to_be_bytes());
        snapshot.extend_from_slice(&80u16.to_be_bytes());
        renderer.apply_frame(BUFFER_SNAPSHOT, &snapshot).unwrap();
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 1 },
            focused_window: 1,
            active_buffer: Some(1),
            buffers: vec![1],
            buffer_names: HashMap::from([(1, "1".into())]),
        });

        let mut output = Vec::new();
        renderer.draw(&mut output, 80, 24).unwrap();
        assert!(output.len() < 4096, "redraw wrote {} bytes", output.len());
    }

    #[test]
    fn identified_output_requires_an_initial_snapshot() {
        let mut renderer = Renderer::default();
        let mut output = Vec::from(8u64.to_be_bytes());
        output.extend_from_slice(b"x");
        assert_eq!(
            renderer
                .apply_frame(BUFFER_OUTPUT, &output)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }
    #[test]
    fn buffer_line_uses_focused_shown_hidden_and_fill_styles() {
        let mut config = crate::config::Config::default();
        config.buffer_line.focused_foreground = "#ff0000".into();
        config.buffer_line.focused_background = "#010203".into();
        config.buffer_line.shown_foreground = "#00ff00".into();
        config.buffer_line.shown_background = "#040506".into();
        config.buffer_line.hidden_foreground = "#0000ff".into();
        config.buffer_line.hidden_background = "#070809".into();
        config.buffer_line.background = "#0a0b0c".into();
        config.divider.foreground = "#abcdef".into();
        config.divider.vertical = "|".into();
        config.margin.foreground = "#123456".into();
        config.margin.background = "#654321".into();
        config.margin.fill = "~".into();
        let mut renderer = Renderer::with_config(config);
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Split {
                axis: crate::layout::Axis::Vertical,
                ratio: 50,
                first: Box::new(crate::layout::WindowNode::Window { id: 1, buffer: 1 }),
                second: Box::new(crate::layout::WindowNode::Window { id: 2, buffer: 2 }),
            },
            focused_window: 1,
            active_buffer: Some(1),
            buffers: vec![1, 2, 3],
            buffer_names: HashMap::from([(1, "a".into()), (2, "b".into()), (3, "c".into())]),
        });
        let mut output = Vec::new();
        renderer.draw(&mut output, 20, 3).unwrap();
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(3).unwrap(),
            std::num::NonZeroU16::new(20).unwrap(),
            0,
        );
        terminal.process(&output);
        let screen = terminal.screen();
        if std::env::var("NO_COLOR").is_ok_and(|value| !value.is_empty()) {
            for cell in [
                screen.cell(0, 0).unwrap(),
                screen.cell(0, 5).unwrap(),
                screen.cell(0, 8).unwrap(),
                screen.cell(1, 0).unwrap(),
            ] {
                assert_eq!(cell.fgcolor(), VtColor::Default);
                assert_eq!(cell.bgcolor(), VtColor::Default);
            }
        } else {
            assert_eq!(
                screen.cell(0, 0).unwrap().fgcolor(),
                VtColor::Rgb(255, 0, 0)
            );
            assert_eq!(screen.cell(0, 0).unwrap().bgcolor(), VtColor::Rgb(1, 2, 3));
            assert_eq!(
                screen.cell(0, 5).unwrap().fgcolor(),
                VtColor::Rgb(0, 255, 0)
            );
            assert_eq!(screen.cell(0, 5).unwrap().bgcolor(), VtColor::Rgb(4, 5, 6));
            assert_eq!(
                screen.cell(0, 8).unwrap().fgcolor(),
                VtColor::Rgb(0, 0, 255)
            );
            assert_eq!(screen.cell(0, 8).unwrap().bgcolor(), VtColor::Rgb(7, 8, 9));
            assert_eq!(
                screen.cell(0, 12).unwrap().bgcolor(),
                VtColor::Rgb(10, 11, 12)
            );
            assert_eq!(
                screen.cell(1, 0).unwrap().fgcolor(),
                VtColor::Rgb(18, 52, 86)
            );
            assert_eq!(
                screen.cell(1, 0).unwrap().bgcolor(),
                VtColor::Rgb(101, 67, 33)
            );
            assert_eq!(
                screen.cell(1, 9).unwrap().fgcolor(),
                VtColor::Rgb(171, 205, 239)
            );
        }
        assert!(screen.cell(0, 0).unwrap().bold());
        assert!(screen.cell(0, 5).unwrap().bold());
        assert!(screen.cell(0, 8).unwrap().bold());
        assert_eq!(screen.cell(1, 9).unwrap().contents(), "|");
    }

    #[test]
    fn buffer_line_bold_setting_controls_all_buffer_states() {
        let snapshot = LayoutSnapshot {
            tree: crate::layout::WindowNode::Split {
                axis: crate::layout::Axis::Vertical,
                ratio: 50,
                first: Box::new(crate::layout::WindowNode::Window { id: 1, buffer: 1 }),
                second: Box::new(crate::layout::WindowNode::Window { id: 2, buffer: 2 }),
            },
            focused_window: 1,
            active_buffer: Some(1),
            buffers: vec![1, 2, 3],
            buffer_names: HashMap::from([(1, "a".into()), (2, "b".into()), (3, "c".into())]),
        };
        for bold in [false, true] {
            let config: crate::config::Config =
                toml::from_str(&format!("[buffer_line]\nbold = {bold}\n")).unwrap();
            let mut output = b"\x1b[1m".to_vec();
            draw_buffer_line(
                &mut output,
                &snapshot,
                20,
                &snapshot.geometry(20, 3),
                &config,
            )
            .unwrap();
            let mut terminal = Parser::new(
                std::num::NonZeroU16::new(3).unwrap(),
                std::num::NonZeroU16::new(20).unwrap(),
                0,
            );
            terminal.process(&output);
            for col in [1, 5, 8] {
                assert_eq!(terminal.screen().cell(0, col).unwrap().bold(), bold);
            }
        }
    }

    #[test]
    fn narrow_buffer_line_does_not_wrap_separator_into_panes() {
        let snapshot = LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 1 },
            focused_window: 1,
            active_buffer: Some(1),
            buffers: vec![1, 2],
            buffer_names: HashMap::from([(1, "a".into()), (2, "b".into())]),
        };
        let geometry = snapshot.geometry(3, 1);
        let mut output = Vec::new();
        draw_buffer_line(
            &mut output,
            &snapshot,
            3,
            &geometry,
            &crate::config::Config::default(),
        )
        .unwrap();
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(2).unwrap(),
            std::num::NonZeroU16::new(3).unwrap(),
            0,
        );
        terminal.process(&output);
        assert_eq!(terminal.screen().cell(1, 0).unwrap().contents(), "");
    }

    #[test]
    fn absolute_visual_ranges_clip_at_viewport_and_keep_their_shape() {
        let mut view = VimView {
            buffer: 1,
            mode: "visual".into(),
            cursor_row: 8,
            cursor_col: 4,
            selection: Some((4, 2, 8, 4)),
            selection_anchor: Some((4, 2)),
            yank_selection: None,
            yank_mode: None,
            selection_mode: None,
            matches: Vec::new(),
            active_match: None,
            prompt: None,
            search: String::new(),
            search_origin: None,
            prompt_direction: None,
            search_direction: None,
            app_control: false,
            history_len: 12,
            scrollback: 6,
            count: 0,
            operator_pending: None,
            operator_count_started: false,
            checkpoint_version: None,
            continuation_version: None,
            continuation_eligible: false,
            server_retained_history_start: 0,
            server_retained_history_end: 0,
            screen_start: 0,
            screen_end: 0,
        };

        // The local viewport is absolute rows 6..8: a selection beginning in
        // scrollback still covers the visible part, not a saturated row zero.
        assert!(selection_contains(&view, 6, 0));
        assert!(selection_contains(&view, 8, 4));
        assert!(!selection_contains(&view, 8, 5));
        assert!(!selection_contains(&view, 9, 3));
        view.selection = Some((1, 1, 3, 4));
        assert!(!selection_contains(&view, 6, 0));

        view.matches = vec![vec![(6, 2), (8, 4)]];
        assert!(match_contains(&view, 6, 2));
        assert!(match_contains(&view, 8, 4));
        assert!(!match_contains(&view, 0, 2));
        assert!(!match_contains(&view, 9, 4));
        view.mode = "visual-line".into();
        view.selection = Some((6, 2, 8, 4));
        assert!(selection_contains(&view, 7, 0));
        view.mode = "visual-block".into();
        assert!(selection_contains(&view, 7, 3));
        view.mode = "search".into();
        view.selection_mode = Some("visual-block".into());
        assert!(selection_contains(&view, 7, 3));
        assert!(!selection_contains(&view, 7, 1));
        assert!(!selection_contains(&view, 7, 1));
    }

    #[test]
    fn yank_flash_selection_uses_original_visual_shape() {
        let view = VimView {
            buffer: 1,
            mode: "insert".into(),
            cursor_row: 0,
            cursor_col: 0,
            selection: None,
            selection_anchor: None,
            yank_selection: Some((4, 2, 6, 4)),
            yank_mode: Some("visual-block".into()),
            selection_mode: None,
            matches: Vec::new(),
            active_match: None,
            prompt: None,
            search: String::new(),
            search_origin: None,
            prompt_direction: None,
            search_direction: None,
            app_control: false,
            history_len: 8,
            scrollback: 4,
            count: 0,
            operator_pending: None,
            operator_count_started: false,
            checkpoint_version: None,
            continuation_version: None,
            continuation_eligible: false,
            server_retained_history_start: 0,
            server_retained_history_end: 0,
            screen_start: 0,
            screen_end: 0,
        };
        assert!(yank_selection_contains(&view, 5, 3));
        assert!(!yank_selection_contains(&view, 5, 1));
        assert!(!yank_selection_contains(&view, 7, 3));
    }

    #[test]
    fn search_and_visual_highlights_use_configured_colors_and_selection_priority() {
        let config = crate::config::Config::default();
        let colors = ResolvedVimColors::new(&config);
        let mut style = CellStyle {
            foreground: Color::White,
            background: Color::Black,
            bold: false,
            dim: false,
            italic: false,
            underline: false,
            inverse: true,
        };

        apply_match_style(&mut style, false, false, true, false, colors);
        assert_eq!(
            style.foreground,
            Color::Rgb {
                r: 0x1a,
                g: 0x1b,
                b: 0x26
            }
        );
        assert_eq!(
            style.background,
            Color::Rgb {
                r: 0x7a,
                g: 0xa2,
                b: 0xf7
            }
        );
        assert!(!style.inverse);

        apply_match_style(&mut style, false, false, true, true, colors);
        assert_eq!(
            style.foreground,
            Color::Rgb {
                r: 0x1a,
                g: 0x1b,
                b: 0x26
            }
        );
        assert_eq!(
            style.background,
            Color::Rgb {
                r: 0xff,
                g: 0x9e,
                b: 0x64
            }
        );

        apply_match_style(&mut style, true, false, true, true, colors);
        assert_eq!(
            style.foreground,
            Color::Rgb {
                r: 0xc0,
                g: 0xca,
                b: 0xf5
            }
        );
        assert_eq!(
            style.background,
            Color::Rgb {
                r: 0x28,
                g: 0x34,
                b: 0x57
            }
        );
        assert!(!style.inverse);
        apply_match_style(&mut style, true, true, true, true, colors);
        assert_eq!(
            style.foreground,
            Color::Rgb {
                r: 0x1a,
                g: 0x1b,
                b: 0x26
            }
        );
        assert_eq!(
            style.background,
            Color::Rgb {
                r: 0xff,
                g: 0x9e,
                b: 0x64
            }
        );
    }

    #[test]
    fn configured_vim_colors_style_rendered_cells_with_expected_priority() {
        let mut config = crate::config::Config::default();
        config.vim_colors.search_match_foreground = "#010203".into();
        config.vim_colors.search_match_background = "#040506".into();
        config.vim_colors.search_current_foreground = "#070809".into();
        config.vim_colors.search_current_background = "#0a0b0c".into();
        config.vim_colors.selection_foreground = "#0d0e0f".into();
        config.vim_colors.selection_background = "#101112".into();
        config.vim_colors.yank_foreground = "#131415".into();
        config.vim_colors.yank_background = "#161718".into();
        let vim_colors = ResolvedVimColors::new(&config);
        let mut parser = Parser::new(
            std::num::NonZeroU16::new(1).unwrap(),
            std::num::NonZeroU16::new(6).unwrap(),
            0,
        );
        parser.process(b"abcdef");
        let view = VimView {
            buffer: 1,
            mode: "visual".into(),
            cursor_row: 0,
            cursor_col: 3,
            selection: Some((0, 2, 0, 3)),
            yank_selection: Some((0, 3, 0, 4)),
            yank_mode: Some("visual".into()),
            selection_anchor: Some((0, 2)),
            selection_mode: None,
            matches: vec![vec![(0, 1)], vec![(0, 0), (0, 2), (0, 4)]],
            active_match: Some(0),
            prompt: None,
            search: String::new(),
            search_origin: None,
            prompt_direction: None,
            search_direction: None,
            app_control: false,
            history_len: 0,
            scrollback: 0,
            count: 0,
            operator_pending: None,
            operator_count_started: false,
            checkpoint_version: None,
            continuation_version: None,
            continuation_eligible: false,
            server_retained_history_start: 0,
            server_retained_history_end: 0,
            screen_start: 0,
            screen_end: 0,
        };
        let mut output = Vec::new();
        draw_pane(
            &mut output,
            PaneRect {
                x: 0,
                y: 0,
                width: 6,
                height: 1,
            },
            Some(&parser),
            Some(&view),
            0,
            &config,
            vim_colors,
        )
        .unwrap();
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(1).unwrap(),
            std::num::NonZeroU16::new(6).unwrap(),
            0,
        );
        terminal.process(&output);
        if !std::env::var("NO_COLOR").is_ok_and(|value| !value.is_empty()) {
            let screen = terminal.screen();
            assert_eq!(screen.cell(0, 0).unwrap().fgcolor(), VtColor::Rgb(1, 2, 3));
            assert_eq!(screen.cell(0, 0).unwrap().bgcolor(), VtColor::Rgb(4, 5, 6));
            assert_eq!(screen.cell(0, 1).unwrap().fgcolor(), VtColor::Rgb(7, 8, 9));
            assert_eq!(
                screen.cell(0, 1).unwrap().bgcolor(),
                VtColor::Rgb(10, 11, 12)
            );
            assert_eq!(
                screen.cell(0, 2).unwrap().fgcolor(),
                VtColor::Rgb(13, 14, 15)
            );
            assert_eq!(
                screen.cell(0, 2).unwrap().bgcolor(),
                VtColor::Rgb(16, 17, 18)
            );
            assert_eq!(
                screen.cell(0, 3).unwrap().bgcolor(),
                VtColor::Rgb(22, 23, 24)
            );
            assert_eq!(
                screen.cell(0, 4).unwrap().bgcolor(),
                VtColor::Rgb(22, 23, 24)
            );
            assert_eq!(screen.cell(0, 5).unwrap().fgcolor(), VtColor::Default);
        }
    }

    #[test]
    fn search_prompt_colors_are_independent_from_rename_prompt_colors() {
        let config: crate::config::Config = toml::from_str(
            "[buffer_line]\nrename_foreground = \"#010203\"\nrename_background = \"#040506\"\n\
             [vim_colors]\nsearch_prompt_foreground = \"#070809\"\nsearch_prompt_background = \"#0a0b0c\"\n",
        )
        .unwrap();
        let mut search_output = Vec::new();
        draw_search_prompt_line(
            &mut search_output,
            "/needle",
            10,
            &config,
            ResolvedVimColors::new(&config),
        )
        .unwrap();
        let mut rename_output = Vec::new();
        draw_header_line(&mut rename_output, "Rename:", 10, &config).unwrap();
        let mut search_terminal = Parser::new(
            std::num::NonZeroU16::new(3).unwrap(),
            std::num::NonZeroU16::new(10).unwrap(),
            0,
        );
        search_terminal.process(&search_output);
        let mut rename_terminal = Parser::new(
            std::num::NonZeroU16::new(3).unwrap(),
            std::num::NonZeroU16::new(10).unwrap(),
            0,
        );
        rename_terminal.process(&rename_output);
        if !std::env::var("NO_COLOR").is_ok_and(|value| !value.is_empty()) {
            let search_cell = search_terminal.screen().cell(0, 0).unwrap();
            assert_eq!(search_cell.fgcolor(), VtColor::Rgb(7, 8, 9));
            assert_eq!(search_cell.bgcolor(), VtColor::Rgb(10, 11, 12));
            let rename_cell = rename_terminal.screen().cell(0, 0).unwrap();
            assert_eq!(rename_cell.fgcolor(), VtColor::Rgb(1, 2, 3));
            assert_eq!(rename_cell.bgcolor(), VtColor::Rgb(4, 5, 6));
        }
        let mut fallback_config = config.clone();
        fallback_config.vim_colors.search_prompt_foreground = None;
        fallback_config.vim_colors.search_prompt_background = None;
        let mut fallback_output = Vec::new();
        draw_search_prompt_line(
            &mut fallback_output,
            "/needle",
            10,
            &fallback_config,
            ResolvedVimColors::new(&fallback_config),
        )
        .unwrap();
        let mut fallback_terminal = Parser::new(
            std::num::NonZeroU16::new(3).unwrap(),
            std::num::NonZeroU16::new(10).unwrap(),
            0,
        );
        fallback_terminal.process(&fallback_output);
        let fallback_search_cell = fallback_terminal.screen().cell(0, 0).unwrap();
        if !std::env::var("NO_COLOR").is_ok_and(|value| !value.is_empty()) {
            assert_eq!(fallback_search_cell.fgcolor(), VtColor::Rgb(1, 2, 3));
            assert_eq!(fallback_search_cell.bgcolor(), VtColor::Rgb(4, 5, 6));
        }
    }
    #[test]
    fn yank_flash_history_view_keeps_live_bracketed_paste_enabled() {
        assert!(bracketed_paste_enabled(false, true, true, true));
        assert!(!bracketed_paste_enabled(false, true, false, true));
        assert!(!bracketed_paste_enabled(true, true, true, true));
        assert!(!bracketed_paste_enabled(false, true, true, false));
    }

    #[test]
    fn incremental_pane_redraw_writes_changed_cells_and_clears_wide_tail() {
        let mut parser = Parser::new(
            std::num::NonZeroU16::new(1).unwrap(),
            std::num::NonZeroU16::new(4).unwrap(),
            0,
        );
        parser.process("界".as_bytes());
        let origin = (0, 0, 4, 1);
        let prior = RenderedPane {
            window: 1,
            buffer: 1,
            rect: PaneRect {
                x: 0,
                y: 0,
                width: 4,
                height: 1,
            },
            origin,
            terminal: (4, 3),
            cells: rendered_cells(parser.screen(), origin),
        };

        parser.process(b"\x1b[1;1Ha");
        let current = rendered_cells(parser.screen(), origin);
        let mut output = Vec::new();
        draw_pane_diff(&mut output, prior.rect, origin, &current, &prior).unwrap();
        assert!(output.windows(1).any(|bytes| bytes == b"a"));
        assert!(output.windows(1).any(|bytes| bytes == b" "));
        assert!(output.len() < 100);
    }

    #[test]
    fn ordinary_insert_output_does_not_redraw_the_entire_pane() {
        let mut renderer = Renderer::default();
        let mut snapshot = Vec::from(1u64.to_be_bytes());
        snapshot.extend_from_slice(&24u16.to_be_bytes());
        snapshot.extend_from_slice(&80u16.to_be_bytes());
        renderer.apply_frame(BUFFER_SNAPSHOT, &snapshot).unwrap();
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 1 },
            focused_window: 1,
            active_buffer: Some(1),
            buffers: vec![1],
            buffer_names: HashMap::new(),
        });
        let state = serde_json::json!({
            "buffer": 1,
            "mode": "insert",
            "cursor_row": 0,
            "cursor_col": 0,
            "selection": null,
            "matches": [],
            "active_match": null,
            "prompt": null,
            "app_control": false,
            "history_len": 0,
            "scrollback": 0
        });
        renderer
            .apply_frame(VIM_STATE, &serde_json::to_vec(&state).unwrap())
            .unwrap();
        renderer.draw(&mut Vec::new(), 80, 24).unwrap();

        let mut output_frame = Vec::from(1u64.to_be_bytes());
        output_frame.push(b'x');
        renderer.apply_frame(BUFFER_OUTPUT, &output_frame).unwrap();
        let mut output = Vec::new();
        renderer.draw(&mut output, 80, 24).unwrap();
        assert!(output.windows(1).any(|bytes| bytes == b"x"));
        assert!(
            output.len() < 500,
            "incremental draw wrote {} bytes",
            output.len()
        );
    }
    #[test]
    fn split_views_diff_duplicates_and_layout_change_invalidates_cache() {
        let mut renderer = Renderer::default();
        let mut snapshot = Vec::from(1u64.to_be_bytes());
        snapshot.extend_from_slice(&24u16.to_be_bytes());
        snapshot.extend_from_slice(&80u16.to_be_bytes());
        renderer.apply_frame(BUFFER_SNAPSHOT, &snapshot).unwrap();
        let layout = |ratio| LayoutSnapshot {
            tree: crate::layout::WindowNode::Split {
                axis: crate::layout::Axis::Vertical,
                ratio,
                first: Box::new(crate::layout::WindowNode::Window { id: 1, buffer: 1 }),
                second: Box::new(crate::layout::WindowNode::Window { id: 2, buffer: 1 }),
            },
            focused_window: 1,
            active_buffer: Some(1),
            buffers: vec![1],
            buffer_names: HashMap::new(),
        };
        renderer.set_layout(layout(50));
        let state = serde_json::json!({
            "buffer": 1,
            "mode": "insert",
            "cursor_row": 0,
            "cursor_col": 0,
            "selection": null,
            "matches": [],
            "active_match": null,
            "prompt": null,
            "app_control": false,
            "history_len": 0,
            "scrollback": 0
        });
        renderer
            .apply_frame(VIM_STATE, &serde_json::to_vec(&state).unwrap())
            .unwrap();
        renderer.draw(&mut Vec::new(), 80, 24).unwrap();

        let mut frame = Vec::from(1u64.to_be_bytes());
        frame.push(b'x');
        renderer.apply_frame(BUFFER_OUTPUT, &frame).unwrap();
        let mut output = Vec::new();
        renderer.draw(&mut output, 80, 24).unwrap();
        assert_eq!(output.iter().filter(|&&byte| byte == b'x').count(), 2);
        assert!(output.len() < 500);

        renderer.set_layout(layout(45));
        frame.truncate(8);
        frame.push(b'y');
        renderer.apply_frame(BUFFER_OUTPUT, &frame).unwrap();
        let mut output = Vec::new();
        renderer.draw(&mut output, 80, 24).unwrap();
        assert!(output.len() > 500, "layout change must force a full redraw");
    }
    #[test]
    fn split_redraw_skips_unchanged_other_buffer_pane() {
        let mut renderer = Renderer::default();
        for (id, initial) in [(1u64, b"".as_slice()), (2, b"z".as_slice())] {
            let mut snapshot = Vec::from(id.to_be_bytes());
            snapshot.extend_from_slice(&24u16.to_be_bytes());
            snapshot.extend_from_slice(&80u16.to_be_bytes());
            snapshot.extend_from_slice(initial);
            renderer.apply_frame(BUFFER_SNAPSHOT, &snapshot).unwrap();
        }
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Split {
                axis: crate::layout::Axis::Vertical,
                ratio: 50,
                first: Box::new(crate::layout::WindowNode::Window { id: 1, buffer: 1 }),
                second: Box::new(crate::layout::WindowNode::Window { id: 2, buffer: 2 }),
            },
            focused_window: 1,
            active_buffer: Some(1),
            buffers: vec![1, 2],
            buffer_names: HashMap::new(),
        });
        for id in [1u64, 2] {
            let state = serde_json::json!({
                "buffer": id,
                "mode": "insert",
                "cursor_row": 0,
                "cursor_col": 0,
                "selection": null,
                "matches": [],
                "active_match": null,
                "prompt": null,
                "app_control": false,
                "history_len": 0,
                "scrollback": 0
            });
            renderer
                .apply_frame(VIM_STATE, &serde_json::to_vec(&state).unwrap())
                .unwrap();
        }
        renderer.draw(&mut Vec::new(), 80, 24).unwrap();

        let mut frame = Vec::from(1u64.to_be_bytes());
        frame.push(b'x');
        renderer.apply_frame(BUFFER_OUTPUT, &frame).unwrap();
        let mut output = Vec::new();
        renderer.draw(&mut output, 80, 24).unwrap();
        assert!(output.windows(1).any(|byte| byte == b"x"));
        assert!(!output.windows(1).any(|byte| byte == b"z"));
        assert!(output.len() < 500);
    }
    #[test]
    fn prediction_status_reports_off_active_and_unavailable_states() {
        let mut output = Vec::new();
        for (requested, active, expected) in [
            (false, false, "Predict off"),
            (true, false, "Predict unavailable"),
            (true, true, "Predict active"),
        ] {
            output.clear();
            draw_prediction_status(
                &mut output,
                80,
                requested,
                active,
                &crate::config::Config::default(),
            )
            .unwrap();
            assert!(
                output
                    .windows(expected.len())
                    .any(|window| window == expected.as_bytes()),
                "expected rendered status {expected:?}"
            );
        }
    }
    #[test]
    fn prediction_status_is_visible_on_initial_render_and_after_toggle() {
        let mut renderer = Renderer::default();
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 7 },
            focused_window: 1,
            active_buffer: Some(7),
            buffers: vec![7],
            buffer_names: HashMap::new(),
        });

        let render_header = |renderer: &mut Renderer| {
            let mut output = Vec::new();
            renderer.draw(&mut output, 80, 3).unwrap();
            let mut terminal = Parser::new(
                std::num::NonZeroU16::new(3).unwrap(),
                std::num::NonZeroU16::new(80).unwrap(),
                0,
            );
            terminal.process(&output);
            (0..80)
                .map(|column| terminal.screen().cell(0, column).unwrap().contents())
                .collect::<String>()
        };

        assert!(render_header(&mut renderer).contains("Predict unavailable"));
        assert!(!renderer.toggle_cursor_prediction());
        assert!(render_header(&mut renderer).contains("Predict off"));
    }

    #[test]
    fn prediction_status_shares_prompt_header_without_covering_cursor() {
        let mut renderer = Renderer::default();
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 7 },
            focused_window: 1,
            active_buffer: Some(7),
            buffers: vec![7],
            buffer_names: HashMap::new(),
        });
        renderer.set_prompt(Some(("Rename: shell".into(), 8)));

        let mut output = Vec::new();
        renderer.draw(&mut output, 40, 3).unwrap();
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(3).unwrap(),
            std::num::NonZeroU16::new(40).unwrap(),
            0,
        );
        terminal.process(&output);
        let header = (0..40)
            .map(|column| terminal.screen().cell(0, column).unwrap().contents())
            .collect::<String>();
        assert!(header.starts_with("Rename: shell"));
        assert!(header.contains("Predict unavailable"));
        assert_eq!(terminal.screen().cursor_position(), (0, 8));

        output.clear();
        renderer.draw(&mut output, 10, 3).unwrap();
        terminal.process(&output);
        assert_eq!(terminal.screen().cell(0, 0).unwrap().contents(), "R");
        assert_eq!(terminal.screen().cursor_position(), (0, 8));
        assert!(
            !output
                .windows(b"Predict unavailable".len())
                .any(|window| window == b"Predict unavailable")
        );
    }
    #[test]
    fn exact_fit_prediction_status_yields_to_rename_prompt_cursor() {
        let mut renderer = Renderer::default();
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 7 },
            focused_window: 1,
            active_buffer: Some(7),
            buffers: vec![7],
            buffer_names: HashMap::new(),
        });
        renderer.set_prompt(Some(("Rename: shell".into(), 13)));

        let mut output = Vec::new();
        renderer.draw(&mut output, 18, 3).unwrap();
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(3).unwrap(),
            std::num::NonZeroU16::new(18).unwrap(),
            0,
        );
        terminal.process(&output);
        let header = (0..18)
            .map(|column| terminal.screen().cell(0, column).unwrap().contents())
            .collect::<String>();
        assert!(header.starts_with("Rename: shell"));
        assert_eq!(terminal.screen().cursor_position(), (0, 13));
        assert!(
            !output
                .windows(b"P:n/a".len())
                .any(|window| window == b"P:n/a")
        );
        assert!(
            !output
                .windows(b"Predict unavailable".len())
                .any(|window| window == b"Predict unavailable")
        );
    }

    #[test]
    fn prediction_status_shares_search_prompt_header() {
        let mut renderer = Renderer::default();
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 7 },
            focused_window: 1,
            active_buffer: Some(7),
            buffers: vec![7],
            buffer_names: HashMap::new(),
        });
        let state = serde_json::json!({
            "buffer": 7,
            "mode": "normal",
            "cursor_row": 0,
            "cursor_col": 0,
            "selection": null,
            "matches": [],
            "active_match": null,
            "prompt": "needle",
            "app_control": false,
            "history_len": 0,
            "scrollback": 0
        });
        renderer
            .apply_frame(VIM_STATE, &serde_json::to_vec(&state).unwrap())
            .unwrap();

        let mut output = Vec::new();
        renderer.draw(&mut output, 40, 3).unwrap();
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(3).unwrap(),
            std::num::NonZeroU16::new(40).unwrap(),
            0,
        );
        terminal.process(&output);
        let header = (0..40)
            .map(|column| terminal.screen().cell(0, column).unwrap().contents())
            .collect::<String>();
        assert!(header.starts_with("/needle"));
        assert!(header.contains("Predict unavailable"));
        assert_eq!(terminal.screen().cursor_position(), (0, 7));
    }
    #[test]
    fn exact_fit_prediction_status_yields_to_search_prompt_cursor() {
        let mut renderer = Renderer::default();
        renderer.set_layout(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 7 },
            focused_window: 1,
            active_buffer: Some(7),
            buffers: vec![7],
            buffer_names: HashMap::new(),
        });
        let state = serde_json::json!({
            "buffer": 7,
            "mode": "normal",
            "cursor_row": 0,
            "cursor_col": 0,
            "selection": null,
            "matches": [],
            "active_match": null,
            "prompt": "needle",
            "app_control": false,
            "history_len": 0,
            "scrollback": 0
        });
        renderer
            .apply_frame(VIM_STATE, &serde_json::to_vec(&state).unwrap())
            .unwrap();

        let mut output = Vec::new();
        renderer.draw(&mut output, 12, 3).unwrap();
        let mut terminal = Parser::new(
            std::num::NonZeroU16::new(3).unwrap(),
            std::num::NonZeroU16::new(12).unwrap(),
            0,
        );
        terminal.process(&output);
        let header = (0..12)
            .map(|column| terminal.screen().cell(0, column).unwrap().contents())
            .collect::<String>();
        assert!(header.starts_with("/needle"));
        assert_eq!(terminal.screen().cursor_position(), (0, 7));
        assert!(
            !output
                .windows(b"P:n/a".len())
                .any(|window| window == b"P:n/a")
        );
        assert!(
            !output
                .windows(b"Predict unavailable".len())
                .any(|window| window == b"Predict unavailable")
        );
    }

    #[test]
    fn prediction_status_reports_active_state_when_prediction_is_ready() {
        let mut renderer = ready_prediction_renderer();
        renderer.snapshot = Some(LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 1 },
            focused_window: 1,
            active_buffer: Some(1),
            buffers: vec![1],
            buffer_names: HashMap::new(),
        });
        renderer
            .history_cache
            .insert(1, (0..12).map(|id| (id, cache_row(id, 0, " "))).collect());
        let mut output = Vec::new();
        renderer.draw(&mut output, 80, 24).unwrap();
        assert!(renderer.cursor_prediction_context_matches());
        assert!(
            output
                .windows(b"Predict active".len())
                .any(|window| window == b"Predict active"),
            "active renderer should display the active status"
        );
    }
    #[test]
    fn prediction_diagnostic_matches_missing_cached_viewport_status() {
        let mut renderer = ready_prediction_renderer();
        renderer.history_offsets.insert(1, 1);
        let mut output = Vec::new();

        renderer.draw(&mut output, 80, 24).unwrap();
        assert!(output
            .windows(b"Predict unavailable".len())
            .any(|window| window == b"Predict unavailable"));
        assert_eq!(
            renderer.last_prediction_diagnostic,
            Some((Some(1), "context_unavailable"))
        );

        renderer
            .history_cache
            .insert(1, (0..12).map(|id| (id, cache_row(id, 0, " "))).collect());
        renderer.history_offsets.remove(&1);
        output.clear();
        renderer.draw(&mut output, 80, 24).unwrap();
        assert_eq!(renderer.last_rendered_prediction_status, Some((Some(1), true)));
        assert_eq!(renderer.last_prediction_diagnostic, Some((Some(1), "active")));
    }
}
