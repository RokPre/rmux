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
use crate::vim::CursorScreen;
use crate::layout::{Divider, LayoutGeometry, LayoutSnapshot, PaneRect};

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
}

impl<'a> RowFrameCursorScreen<'a> {
    fn new(frame: &'a crate::row_state::RowFrame, screen_start: usize) -> Option<Self> {
        if frame.rows == 0 || frame.cols == 0 {
            return None;
        }
        let complete = frame.cells.len() == usize::from(frame.rows)
            && frame.cells.iter().enumerate().all(|(index, row)| {
                usize::from(row.index) == index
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
    fn viewport_complete(&self, top: usize, rows: u16) -> bool {
        let Some(end) = top.checked_add(usize::from(rows)) else {
            return false;
        };
        (top..end.min(self.screen_start)).all(|row| self.historical_row(row).is_some())
            && end <= self.last_row.saturating_add(1)
    }

}

impl crate::vim::CursorScreen for RowFrameCursorScreen<'_> {
    fn dimensions(&self) -> (u16, u16) {
        (self.frame.rows, self.frame.cols)
    }

    fn cursor_range(&self) -> (usize, usize) {
        (self.first_row, self.last_row)
    }
    fn missing_rows_above(&self) -> bool {
        self.first_row > 0
    }

    fn wide_continuation(&mut self, row: usize, col: u16) -> Option<bool> {
        let continuation = if row < self.screen_start {
            self.historical_row(row)?
                .cells
                .get(usize::from(col))?
                .continuation
        } else {
            let index = row.checked_sub(self.screen_start)?;
            self.frame
                .cells
                .get(index)?
                .cells
                .get(usize::from(col))?
                .continuation
        };
        Some(continuation)
    }
}
impl crate::vim::SearchScreen for RowFrameCursorScreen<'_> {
    fn search_dimensions(&self) -> (u16, u16) {
        (self.frame.rows, self.frame.cols)
    }

    fn search_range(&self) -> (usize, usize) {
        (self.first_row, self.last_row)
    }
    fn visit_search_cell(
        &mut self,
        row: usize,
        col: u16,
        visitor: &mut dyn FnMut(&str, bool),
    ) -> Option<()> {
        let cell = if row < self.screen_start {
            self.historical_row(row)?.cells.get(usize::from(col))?
        } else {
            self.frame
                .cells
                .get(row.checked_sub(self.screen_start)?)?
                .cells
                .get(usize::from(col))?
        };
        visitor(&cell.contents, cell.continuation);
        Some(())
    }

    fn search_row_wrapped(&mut self, row: usize) -> Option<bool> {
        if row < self.screen_start {
            Some(self.historical_row(row)?.wrapped)
        } else {
            self.frame
                .cells
                .get(row.checked_sub(self.screen_start)?)?
                .wrapped
                .into()
        }
    }
}
fn apply_prediction_key(
    screen: &mut RowFrameCursorScreen<'_>,
    position: &mut crate::vim::Position,
    viewport_top: &mut usize,
    history_len: usize,
    rows: u16,
    key: char,
    count: usize,
) -> bool {
    if matches!(key, 'h' | 'j' | 'k' | 'l') {
        let Some(next) = crate::vim::cursor_motion(screen, *position, key, count) else {
            return false;
        };
        *position = next;
        *viewport_top =
            advance_cursor_viewport(*viewport_top, next, history_len, rows);
        return true;
    }
    if matches!(key, 'K' | 'J') {
        let delta = count.min(i32::MAX as usize) as i32 * if key == 'K' { 1 } else { -1 };
        if delta > 0 {
            let known_max = history_len.saturating_sub(screen.cursor_range().0);
            let requested = history_len
                .saturating_sub(*viewport_top)
                .saturating_add(delta as usize);
            if requested > known_max {
                return false;
            }
        }
        let Some((next, top)) = crate::vim::cursor_scroll(
            *position,
            *viewport_top,
            history_len,
            rows,
            screen.cursor_range().0,
            delta,
        ) else {
            return false;
        };
        let Some(next) = crate::vim::normalize_cursor_cell(screen, next) else {
            return false;
        };
        if !screen.viewport_complete(top, rows) {
            return false;
        }
        *position = next;
        *viewport_top = top;
        return true;
    }
    false
}
fn visual_mode_name(kind: crate::vim::VisualKind) -> &'static str {
    match kind {
        crate::vim::VisualKind::Character => "visual",
        crate::vim::VisualKind::Line => "visual-line",
        crate::vim::VisualKind::Block => "visual-block",
    }
}

fn predict_visual_sequence(
    screen: &mut RowFrameCursorScreen<'_>,
    view: &VimView,
    buffer: u64,
    mut position: crate::vim::Position,
    mut viewport_top: usize,
    mut count: usize,
    existing: Option<PredictedVisual>,
    bytes: &[u8],
    missing_history_target: &mut Option<usize>,
 ) -> Option<(crate::vim::Position, usize, usize, Option<PredictedVisual>)> {
    let mut predicted_mode = existing.map_or(view.mode.as_str(), |predicted| {
        if predicted.yank_pending { "insert" } else { predicted.mode }
    });
    let mut visual = existing
        .filter(|predicted| {
            !predicted.yank_pending
                && matches!(predicted.mode, "visual" | "visual-line" | "visual-block")
        })
        .map(|predicted| {
            let kind = match predicted.mode {
                "visual" => crate::vim::VisualKind::Character,
                "visual-line" => crate::vim::VisualKind::Line,
                _ => crate::vim::VisualKind::Block,
            };
            crate::vim::VisualPrediction {
                mode: crate::vim::Mode::Visual(kind),
                anchor: predicted.anchor,
                cursor: position,
                count,
            }
        });
    if visual.is_none()
        && existing.is_none()
        && matches!(view.mode.as_str(), "visual" | "visual-line" | "visual-block")
    {
        let (row, col) = view.selection_anchor?;
        let kind = match view.mode.as_str() {
            "visual" => crate::vim::VisualKind::Character,
            "visual-line" => crate::vim::VisualKind::Line,
            _ => crate::vim::VisualKind::Block,
        };
        visual = Some(crate::vim::VisualPrediction {
            mode: crate::vim::Mode::Visual(kind),
            anchor: crate::vim::Position { row, col },
            cursor: position,
            count,
        });
    }
    if let Some(state) = visual {
        screen.wide_continuation(state.anchor.row, state.anchor.col)?;
        screen.wide_continuation(state.cursor.row, state.cursor.col)?;
    }
    let mut preview = existing;
    if preview.is_none() {
        if let Some(state) = visual {
            if let crate::vim::Mode::Visual(kind) = state.mode {
                preview = Some(PredictedVisual {
                    buffer,
                    anchor: state.anchor,
                    cursor: state.cursor,
                    mode: visual_mode_name(kind),
                    yank_pending: false,
                });
            }
        }
    }
    if existing.is_some_and(|predicted| predicted.yank_pending) && !bytes.is_empty() {
        preview = None;
    }
    let mut yanked = false;
    if let Some(state) = visual
        && let crate::vim::Mode::Visual(kind) = state.mode
    {
        predicted_mode = visual_mode_name(kind);
    }
    let rows = screen.frame.rows;
    for &byte in bytes {
        if visual.is_some_and(|state| state.mode == crate::vim::Mode::Normal) {
            visual = None;
        }
        let key = char::from(byte);
        if yanked {
            return None;
        }
        if let Some(state) = visual {
            if key == 'y' {
                let (_, kind) = crate::vim::visual_prediction_range(state);
                preview = Some(PredictedVisual {
                    buffer,
                    anchor: state.anchor,
                    cursor: state.cursor,
                    mode: visual_mode_name(kind),
                    yank_pending: true,
                });
                visual = None;
                predicted_mode = "normal";
                yanked = true;
                continue;
            }
            if byte == 0x1b {
                let escaped = crate::vim::visual_prediction_escape(state)?;
                visual = Some(escaped);
                predicted_mode = "normal";
                preview = Some(PredictedVisual {
                    buffer,
                    anchor: escaped.anchor,
                    cursor: escaped.cursor,
                    mode: "normal",
                    yank_pending: false,
                });
                count = 0;
                continue;
            }
            let Some(next) = crate::vim::predict_visual_key(screen, state, key) else {
                if key == 'k'
                    && screen.missing_rows_above()
                    && state.cursor.row <= screen.cursor_range().0
                {
                    *missing_history_target = state.cursor.row.checked_sub(1);
                }
                return None;
            };
            position = next.cursor;
            count = next.count;
            viewport_top = advance_cursor_viewport(
                viewport_top,
                position,
                view.history_len,
                rows,
            );
            visual = Some(next);
            if let crate::vim::Mode::Visual(kind) = next.mode {
                predicted_mode = visual_mode_name(kind);
                preview = Some(PredictedVisual {
                    buffer,
                    anchor: next.anchor,
                    cursor: next.cursor,
                    mode: visual_mode_name(kind),
                    yank_pending: false,
                });
            }
            continue;
        }
        if let Some(next_count) = crate::vim::accumulate_count(count, key) {
            count = next_count;
            continue;
        }
        let kind = match key {
            'v' => Some(crate::vim::VisualKind::Character),
            'V' => Some(crate::vim::VisualKind::Line),
            '\u{16}' => Some(crate::vim::VisualKind::Block),
            _ => None,
        };
        if let Some(kind) = kind {
            if predicted_mode != "normal"
                && !matches!(predicted_mode, "visual" | "visual-line" | "visual-block")
            {
                return None;
            }
            let state = crate::vim::VisualPrediction {
                mode: crate::vim::enter_visual_mode(crate::vim::Mode::Normal, kind)?,
                anchor: position,
                cursor: position,
                count,
            };
            visual = Some(state);
            predicted_mode = visual_mode_name(kind);
            preview = Some(PredictedVisual {
                buffer,
                anchor: position,
                cursor: position,
                mode: visual_mode_name(kind),
                yank_pending: false,
            });
            continue;
        }
        if !apply_prediction_key(
            screen,
            &mut position,
            &mut viewport_top,
            view.history_len,
            rows,
            key,
            count.max(1),
        ) {
            if key == 'k'
                && screen.missing_rows_above()
                && position.row <= screen.cursor_range().0
            {
                *missing_history_target = position.row.checked_sub(1);
            }
            return None;
        }
        count = 0;
    }
    Some((position, viewport_top, count, preview))
}
fn pending_prediction_count(
    initial: usize,
    predictions: &VecDeque<PendingCursorPrediction>,
) -> usize {
    let mut count = initial;
    for prediction in predictions {
        if let Some(next) = crate::vim::accumulate_count(count, prediction.key) {
            count = next;
        } else if matches!(prediction.key, 'v' | 'V' | '\u{16}' | 't' | 'o') {
            // Vim carries a pending count through visual-mode changes.
        } else {
            count = 0;
    }
    }
    count
}
fn search_direction(value: Option<&str>) -> Option<crate::vim::SearchDirection> {
    match value {
        Some("forward") => Some(crate::vim::SearchDirection::Forward),
        Some("backward") => Some(crate::vim::SearchDirection::Backward),
        _ => None,
    }
}


fn advance_cursor_viewport(
    top: usize,
    position: crate::vim::Position,
    screen_start: usize,
    rows: u16,
) -> usize {
    let rows = usize::from(rows);
    if rows == 0 {
        return top;
    }
    if position.row < top {
        position.row
    } else if position.row.saturating_sub(top) >= rows {
        position
            .row
            .saturating_add(1)
            .saturating_sub(rows)
            .min(screen_start)
    } else {
        top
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

fn cursor_prediction_view_eligible(
    view: &VimView,
    checkpoint: Option<&InitialCheckpoint>,
) -> bool {
    let visual = matches!(view.mode.as_str(), "visual" | "visual-line" | "visual-block");
    !view.app_control
        && (view.mode == "normal" || (visual && view.continuation_version == Some(2)))
        && (!visual || view.selection.is_some() && view.selection_anchor.is_some())
        && (visual || view.selection.is_none())
        && view.operator_pending.is_none()
        && view.yank_selection.is_none()
        && view.matches.is_empty()
        && view.prompt.is_none()
        && !view.operator_count_started
        && view.continuation_eligible
        && view.screen_end > view.screen_start
        && checkpoint.is_some_and(|checkpoint| {
            checkpoint.version == view.checkpoint_version.unwrap_or(0)
                && matches!(checkpoint.continuation_version, Some(1 | 2))
                && view.continuation_version == checkpoint.continuation_version
                && checkpoint.continuation_eligible
                && checkpoint.screen_range == (view.screen_start, view.screen_end)
                && checkpoint.server_retained_history_range
                    == (view.server_retained_history_start, view.server_retained_history_end)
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
}
struct PendingRowFrame {
    parts: Vec<Option<Vec<u8>>>,
    total_bytes: usize,
}

#[derive(Clone, Copy)]
struct PendingCursorPrediction {
    sequence: u64,
    buffer: u64,
    focus: u64,
    epoch: u64,
    key: char,
    base_count: Option<usize>,
}
#[derive(Clone)]
struct PendingSearchPrediction {
    sequence: u64,
    buffer: u64,
    focus: u64,
    epoch: u64,
    bytes: Vec<u8>,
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
}

pub(crate) const MAX_PENDING_CURSOR_PREDICTIONS: usize = 64;
pub(crate) const MAX_PENDING_SEARCH_PREDICTIONS: usize = 64;
const MAX_PENDING_SEARCH_BYTES: usize = 4096;

pub(crate) const MAX_CACHED_HISTORY_ROWS: usize = 4096;
pub(crate) const MAX_CACHED_HISTORY_BYTES: usize = 8 * 1024 * 1024;
const HISTORY_FETCH_ROWS: usize = 64;

pub(crate) struct Renderer {

    snapshot: Option<LayoutSnapshot>,
    history_cache: HashMap<u64, HashMap<u64, crate::row_state::RowRecord>>,
    history_cache_epochs: HashMap<u64, (u64, u16, u16, bool)>,
    history_fetch_pending: Option<(u64, u64, u64, usize, u64)>,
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
    operator_sync_pending: HashSet<u64>,
    predicted_visual: Option<PredictedVisual>,
    pending_cursor_predictions: VecDeque<PendingCursorPrediction>,
    pending_search_predictions: VecDeque<PendingSearchPrediction>,
    pending_search_bytes: usize,
    predicted_search: Option<PredictedSearch>,
    cursor_prediction_requested: bool,
    cursor_prediction_ready: bool,
    cursor_prediction_suspended: bool,
    cursor_prediction_checkpoint_armed: bool,
    cursor_prediction_checkpoint_active: bool,
    cursor_prediction_resize_waiting: bool,
    resume_prediction_on_revision: bool,
    fenced_prediction_sequence: u64,
    acknowledged_prediction: (u64, u64),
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
    pub(crate) fn with_config(config: crate::config::Config) -> Self {
        Self {
            snapshot: None,
            parsers: HashMap::new(),
            row_screens: HashMap::new(),
            history_cache: HashMap::new(),
            history_cache_epochs: HashMap::new(),
            history_fetch_pending: None,
            next_history_request_id: 0,
            history_fetch_sent: false,
            history_rows_supported: false,
            pending_row_frames: HashMap::new(),
            pending_row_bytes: 0,
            history_parsers: HashMap::new(),
            history_offsets: HashMap::new(),
            vim: HashMap::new(),
            initial_checkpoints: HashMap::new(),
            operator_sync_pending: HashSet::new(),
            predicted_visual: None,
            cursor_prediction_requested: false,
            pending_cursor_predictions: VecDeque::new(),
            pending_search_predictions: VecDeque::new(),
            pending_search_bytes: 0,
            predicted_search: None,
            prediction_resync_requested: false,
            checkpoint_request_ids_supported: false,
            continuation_version_supported: false,
            next_checkpoint_request_id: 0,
            expected_checkpoint_request_id: None,
            cursor_prediction_ready: false,
            cursor_prediction_suspended: false,
            resume_prediction_on_revision: false,
            cursor_prediction_checkpoint_armed: false,
            cursor_prediction_checkpoint_active: false,
            fenced_prediction_sequence: 0,
            acknowledged_prediction: (0, 0),
            cursor_prediction_resize_waiting: false,
            installed_revision: 0,
            cursor_overlay: None,
            cursor_viewport_top: None,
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

    pub(crate) fn start_cursor_prediction_checkpoint_for_payload(&mut self, payload: &[u8]) {
        let correlated = payload.len() == 8
            && self.expected_checkpoint_request_id
                == Some(u64::from_be_bytes(payload.try_into().unwrap()));
        if correlated {
            self.expected_checkpoint_request_id = None;
        }
        self.cursor_prediction_checkpoint_active = correlated
            && std::mem::take(&mut self.cursor_prediction_checkpoint_armed);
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
            .into_iter()
            .chain(
                self.pending_search_predictions
                    .back()
                    .map(|prediction| prediction.sequence),
            )
            .max()
    }

    fn clear_search_predictions(&mut self) {
        self.pending_search_predictions.clear();
        self.pending_search_bytes = 0;
        self.predicted_search = None;
    }

    pub(crate) fn clear_cursor_predictions(&mut self) {
        if let Some(sequence) = self.pending_prediction_sequence() {
            self.cursor_prediction_barrier =
                self.cursor_prediction_barrier.max(sequence);
            self.cursor_prediction_barrier_requires_checkpoint = true;
        }
        self.pending_cursor_predictions.clear();
        self.clear_search_predictions();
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
    }

    pub(crate) fn clear_cursor_predictions_until_revision(&mut self) {
        self.clear_cursor_predictions();
        self.resume_prediction_on_revision = true;
        self.expected_checkpoint_request_id = None;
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
            self.cursor_prediction_barrier =
                self.cursor_prediction_barrier.max(sequence);
            self.cursor_prediction_barrier_requires_checkpoint = true;
            self.cursor_prediction_checkpoint_active = false;
            self.cursor_prediction_checkpoint_armed = false;
        }
        self.pending_cursor_predictions.clear();
        self.clear_search_predictions();
        self.cursor_overlay = None;
        self.cursor_viewport_top = None;
        self.predicted_visual = None;
        self.cursor_prediction_suspended = true;
        self.update_prediction_resync_request();
    }

    fn record_cursor_prediction_barrier(&mut self, sequence: u64) {
        self.cursor_prediction_barrier = self.cursor_prediction_barrier.max(sequence);
        self.cursor_prediction_barrier_requires_checkpoint = true;
        self.cursor_prediction_checkpoint_active = false;
        self.cursor_prediction_checkpoint_armed = false;
        self.pending_cursor_predictions.clear();
        self.clear_search_predictions();
        self.cursor_overlay = None;
        self.cursor_viewport_top = None;
        self.predicted_visual = None;
        self.cursor_prediction_suspended = true;
        self.update_prediction_resync_request();
    }

    fn update_prediction_resync_request(&mut self) {
        let acknowledged_sequence = self.acknowledged_prediction.0;
        if self.cursor_prediction_requested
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
        let (acknowledged_sequence, acknowledged_revision) = self.acknowledged_prediction;
        if sequence > acknowledged_sequence {
            self.acknowledged_prediction = (sequence, revision);
        } else if sequence == acknowledged_sequence {
            self.acknowledged_prediction = (sequence, acknowledged_revision.max(revision));
        }
        self.update_prediction_resync_request();
    }

    pub(crate) fn acknowledge_cursor_prediction(
        &mut self,
        sequence: u64,
        revision: u64,
    ) -> bool {
        let previous_overlay = self.cursor_overlay;
        self.record_cursor_prediction_ack(sequence, revision);
        self.reconcile_cursor_predictions();
        previous_overlay != self.cursor_overlay
    }

    pub(crate) fn commit_cursor_revision(&mut self, revision: u64, checkpoint: bool) -> bool {
        self.installed_revision = self.installed_revision.max(revision);
        if checkpoint {
            self.cursor_prediction_ready = true;
        }
        let previous_overlay = self.cursor_overlay;
        self.reconcile_cursor_predictions();
        if checkpoint {
            let fresh_checkpoint =
                std::mem::take(&mut self.cursor_prediction_checkpoint_active);
            if fresh_checkpoint
                && !self.cursor_prediction_resize_waiting
                && self.cursor_prediction_barrier <= self.fenced_prediction_sequence
            {
                self.cursor_prediction_barrier = 0;
                self.cursor_prediction_barrier_requires_checkpoint = false;
                self.cursor_prediction_suspended = false;
                self.resume_prediction_on_revision = false;
                self.prediction_resync_requested = false;
            } else if !fresh_checkpoint
                && self.cursor_prediction_barrier == 0
                && !self.cursor_prediction_barrier_requires_checkpoint
                && !self.resume_prediction_on_revision
            {
                self.cursor_prediction_suspended = false;
            }
            self.update_prediction_resync_request();
        }
        previous_overlay != self.cursor_overlay
    }

    fn reconcile_cursor_predictions(&mut self) {
        let (acknowledged_sequence, acknowledged_revision) = self.acknowledged_prediction;
        let fence_advanced = self.installed_revision >= acknowledged_revision
            && acknowledged_sequence > self.fenced_prediction_sequence;
        if fence_advanced {
            self.fenced_prediction_sequence = acknowledged_sequence;
        }
        while self.pending_cursor_predictions.front().is_some_and(|prediction| {
            prediction.sequence <= self.fenced_prediction_sequence
        }) {
            self.pending_cursor_predictions.pop_front();
        }
        if fence_advanced {
            if let Some(prediction) = self.pending_cursor_predictions.front_mut() {
                prediction.base_count = self.vim.get(&prediction.buffer).map(|view| view.count);
            }
        }
        if self.pending_cursor_predictions.is_empty() {
            self.cursor_overlay = None;
            self.cursor_viewport_top = None;
            self.predicted_visual = None;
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
        while self.pending_search_predictions.front().is_some_and(|prediction| {
            prediction.sequence <= self.fenced_prediction_sequence
        }) {
            if let Some(prediction) = self.pending_search_predictions.pop_front() {
                self.pending_search_bytes =
                    self.pending_search_bytes.saturating_sub(prediction.bytes.len());
            }
        }
        if !self.rebuild_search_overlay() {
            self.clear_search_predictions();
        }
    }
    fn predict_search_bytes(&mut self, bytes: &[u8], sequence: u64) -> Option<bool> {
        let snapshot = self.snapshot.as_ref()?;
        let buffer = snapshot.active_buffer?;
        let view = self.vim.get(&buffer)?;
        if !self.cursor_prediction_requested
            || !self.cursor_prediction_ready
            || self.cursor_prediction_suspended
            || !self.pending_cursor_predictions.is_empty()
            || view.app_control
            || view.operator_pending.is_some()
            || !matches!(view.mode.as_str(), "search" | "normal")
        {
            return None;
        }
        let awaiting_search_mode = self.pending_search_predictions.iter().any(|prediction| {
            prediction
                .bytes
                .first()
                .is_some_and(|byte| matches!(*byte, b'/' | b'?'))
        });
        let is_search_input = view.mode == "search" || awaiting_search_mode;
        let prompt_bytes = bytes.iter().all(|b| {
            b.is_ascii_graphic() || *b == b' ' || matches!(*b, 0x08 | 0x7f | b'\r' | b'\n' | 0x1b)
        });
        let opens_search = matches!(bytes.first(), Some(b'/' | b'?'))
            && bytes[1..].iter().all(|b| {
                b.is_ascii_graphic() || *b == b' ' || matches!(*b, 0x08 | 0x7f | b'\r' | b'\n' | 0x1b)
            });
        let wants_navigation = !is_search_input
            && !view.search.is_empty()
            && bytes.iter().all(|b| matches!(*b, b'n' | b'N'));
        if ((is_search_input || awaiting_search_mode) && !prompt_bytes)
            || (!is_search_input && !awaiting_search_mode && !wants_navigation && !opens_search)
        {
            return None;
        }
        if self.pending_search_predictions.len() >= MAX_PENDING_SEARCH_PREDICTIONS
            || bytes.len()
                > MAX_PENDING_SEARCH_BYTES.saturating_sub(self.pending_search_bytes)
        {
            let previous_overlay = self.cursor_overlay;
            self.record_cursor_prediction_barrier(sequence);
            return Some(previous_overlay != self.cursor_overlay);
        }
        let frame = self.row_screens.get(&buffer)?;
        if frame.alternate
            || frame.buffer != buffer
            || view.history_len != view.screen_start
            || view.server_retained_history_start != 0
            || view.server_retained_history_end != view.history_len
        {
            return None;
        }
        let screen = RowFrameCursorScreen::with_history(
            frame,
            view.history_len,
            self.history_cache.get(&buffer),
        )?;
        if screen.cursor_range().0 != 0 {
            return None;
        }
        let focus = snapshot.focused_window;
        let history_len = view.history_len;
        let scrollback = view.scrollback;
        let frame_epoch = frame.epoch;
        let frame_rows = frame.rows;
        let before = self.predicted_search.as_ref().map(|overlay| {
            (overlay.prompt.clone(), overlay.matches.clone(), overlay.cursor)
        });
        self.pending_search_bytes += bytes.len();
        self.pending_search_predictions.push_back(PendingSearchPrediction {
            sequence,
            buffer,
            focus,
            epoch: frame_epoch,
            bytes: bytes.to_vec(),
        });
        drop(screen);
        if !self.rebuild_search_overlay() {
            if let Some(prediction) = self.pending_search_predictions.pop_back() {
                self.pending_search_bytes =
                    self.pending_search_bytes.saturating_sub(prediction.bytes.len());
            }
            return None;
        }
        let after = self.predicted_search.as_ref().map(|overlay| {
            (
                overlay.prompt.clone(),
                overlay.matches.clone(),
                overlay.cursor,
            )
        });
        if let Some((_, _, cursor)) = after.as_ref() {
            let top = self
                .history_offsets
                .get(&buffer)
                .copied()
                .unwrap_or(scrollback);
            self.cursor_overlay = Some((buffer, *cursor));
            self.cursor_viewport_top = Some((
                buffer,
                frame_epoch,
                advance_cursor_viewport(
                    history_len.saturating_sub(top),
                    *cursor,
                    history_len,
                    frame_rows,
                ),
            ));
        }
        Some(before != after)
    }

    fn rebuild_search_overlay(&mut self) -> bool {
        let Some(snapshot) = self.snapshot.as_ref() else {
            self.predicted_search = None;
            return false;
        };
        let Some(buffer) = snapshot.active_buffer else {
            self.predicted_search = None;
            return false;
        };
        let Some(view) = self.vim.get(&buffer) else {
            self.predicted_search = None;
            return false;
        };
        let Some(frame) = self.row_screens.get(&buffer) else {
            self.predicted_search = None;
            return false;
        };
        if view.app_control
            || frame.alternate
            || frame.buffer != buffer
            || view.history_len != view.screen_start
            || view.server_retained_history_start != 0
            || view.server_retained_history_end != view.history_len
            || self.pending_search_predictions.iter().any(|prediction| {
                prediction.buffer != buffer
                    || prediction.focus != snapshot.focused_window
                    || prediction.epoch != frame.epoch
            })
        {
            self.predicted_search = None;
            return false;
        }
        let Some(mut screen) = RowFrameCursorScreen::with_history(
            frame,
            view.history_len,
            self.history_cache.get(&buffer),
        ) else {
            self.predicted_search = None;
            return false;
        };
        if screen.cursor_range().0 != 0 {
            self.predicted_search = None;
            return false;
        }
        let mut state = crate::vim::SearchPreviewState {
            prompt: view.prompt.clone(),
            query: view.search.clone(),
            search_mode: view.mode == "search",
            direction: search_direction(view.search_direction.as_deref())
                .unwrap_or(crate::vim::SearchDirection::Forward),
            prompt_direction: search_direction(view.prompt_direction.as_deref())
                .unwrap_or(crate::vim::SearchDirection::Forward),
            origin: view.search_origin.map(|(row, col)| crate::vim::Position { row, col }),
            matches: view
                .matches
                .iter()
                .map(|items| items.iter().map(|&(row, col)| crate::vim::Position { row, col }).collect())
                .collect(),
            active_match: view.active_match,
            cursor: crate::vim::Position {
                row: view.cursor_row,
                col: view.cursor_col,
            },
        };
        for prediction in &self.pending_search_predictions {
            for &byte in &prediction.bytes {
                if state.apply_byte(&mut screen, byte).is_none() {
                    return false;
                }
            }
        }
        if self.pending_search_predictions.is_empty() {
            self.predicted_search = None;
        } else {
            self.predicted_search = Some(PredictedSearch {
                buffer,
                prompt: state.search_mode.then_some(state.prompt.clone().unwrap_or_default()),
                matches: state
                    .matches
                    .iter()
                    .map(|items| items.iter().map(|item| (item.row, item.col)).collect())
                    .collect(),
                active_match: state.active_match,
                cursor: state.cursor,
            });
        }
        if let Some(search) = self.predicted_search.as_ref() {
            let top = self
                .history_offsets
                .get(&buffer)
                .copied()
                .unwrap_or(view.scrollback);
            self.cursor_overlay = Some((buffer, search.cursor));
            self.cursor_viewport_top = Some((
                buffer,
                frame.epoch,
                advance_cursor_viewport(
                    view.history_len.saturating_sub(top),
                    search.cursor,
                    view.history_len,
                    frame.rows,
                ),
            ));
        }
        true
    }


    /// Queue only after the original frame has been written successfully.
    pub(crate) fn predict_cursor_bytes(&mut self, bytes: &[u8], sequence: u64) -> bool {
        let previous_overlay = self.cursor_overlay;
        if let Some(changed) = self.predict_search_bytes(bytes, sequence) {
            return changed;
        }
        let supported_motion = !bytes.is_empty()
            && bytes.iter().all(|byte| {
                matches!(*byte, b'0'..=b'9' | b'h' | b'j' | b'k' | b'l' | b'K' | b'J'
                    | b'v' | b'V' | b't' | b'o' | b'y' | 0x16 | 0x1b)
            });
        if !self.cursor_prediction_requested {
            if !supported_motion || self.cursor_prediction_barrier_requires_checkpoint {
                self.record_cursor_prediction_barrier(sequence);
            }
            return previous_overlay != self.cursor_overlay;
        }
        if !self.cursor_prediction_ready
            || self.cursor_prediction_suspended
            || !supported_motion
            || bytes.len() > MAX_PENDING_CURSOR_PREDICTIONS
                .saturating_sub(self.pending_cursor_predictions.len())
        {
            self.record_cursor_prediction_barrier(sequence);
            return previous_overlay != self.cursor_overlay;
        }
        if self.pending_cursor_predictions.iter().any(|prediction| prediction.key == 'y') {
            self.record_cursor_prediction_barrier(sequence);
            return previous_overlay != self.cursor_overlay;
        }
        if !self.cursor_prediction_context_matches() {
            self.record_cursor_prediction_barrier(sequence);
            return previous_overlay != self.cursor_overlay;
        }
        let current_overlay = self.cursor_overlay;
        let mut missing_history_target = None;
        let Some((buffer, focus, epoch, position, viewport_top, predicted_visual)) = (|| {
            let snapshot = self.snapshot.as_ref()?;
            let buffer = snapshot.active_buffer?;
            let focus = snapshot.focused_window;
            let view = self.vim.get(&buffer)?;
            let frame = self.row_screens.get(&buffer)?;
            let position = if self.pending_cursor_predictions.is_empty() {
                crate::vim::Position {
                    row: view.cursor_row,
                    col: view.cursor_col,
                }
            } else {
                current_overlay.filter(|(overlay_buffer, _)| *overlay_buffer == buffer)?.1
            };
            let scrollback = self
                .history_offsets
                .get(&buffer)
                .copied()
                .unwrap_or(view.scrollback);
            let viewport_top = if self.pending_cursor_predictions.is_empty() {
                view.history_len.saturating_sub(scrollback)
            } else {
                self.cursor_viewport_top
                    .filter(|(viewport_buffer, viewport_epoch, _)| {
                        *viewport_buffer == buffer && *viewport_epoch == frame.epoch
                    })
                    .map(|(_, _, top)| top)
                    .unwrap_or_else(|| view.history_len.saturating_sub(scrollback))
            };
            let mut screen = RowFrameCursorScreen::with_history(
                frame,
                view.history_len,
                self.history_cache.get(&buffer),
            )?;
            let base_count = self
                .pending_cursor_predictions
                .front()
                .and_then(|prediction| prediction.base_count)
                .unwrap_or(view.count);
            let count = pending_prediction_count(base_count, &self.pending_cursor_predictions);
            let existing = self
                .predicted_visual
                .filter(|predicted| predicted.buffer == buffer);
            let (position, viewport_top, _, predicted_visual) = predict_visual_sequence(
                &mut screen,
                view,
                buffer,
                position,
                viewport_top,
                count,
                existing,
                bytes,
                &mut missing_history_target,
            )?;
            Some((
                buffer,
                focus,
                frame.epoch,
                position,
                viewport_top,
                predicted_visual,
            ))
        })() else {
            self.request_history_for_active(missing_history_target);
            self.record_cursor_prediction_barrier(sequence);
            return previous_overlay != self.cursor_overlay;
        };
        let base_count = self
            .pending_cursor_predictions
            .front()
            .and_then(|prediction| prediction.base_count)
            .or_else(|| self.vim.get(&buffer).map(|view| view.count));
        for (index, &byte) in bytes.iter().enumerate() {
            self.pending_cursor_predictions.push_back(PendingCursorPrediction {
                sequence,
                buffer,
                focus,
                epoch,
                key: char::from(byte),
                base_count: (index == 0 && self.pending_cursor_predictions.is_empty())
                    .then_some(base_count)
                    .flatten(),
            });
        }
        self.cursor_overlay = Some((buffer, position));
        self.cursor_viewport_top = Some((buffer, epoch, viewport_top));
        self.predicted_visual = predicted_visual;
        previous_overlay != self.cursor_overlay || predicted_visual.is_some()
    }

    fn cursor_prediction_context_matches(&self) -> bool {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return false;
        };
        let Some(buffer) = snapshot.active_buffer else {
            return false;
        };
        let Some(view) = self.vim.get(&buffer) else {
            return false;
        };
        let view_eligible =
            cursor_prediction_view_eligible(view, self.initial_checkpoints.get(&buffer));
        if !self.cursor_prediction_requested
            || !self.cursor_prediction_ready
            || self.cursor_prediction_suspended
            || !view_eligible
        {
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
        }) && (self.pending_cursor_predictions.is_empty() || self.cursor_overlay.is_some())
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
            .is_some_and(|screen| screen.cursor_range().0 == 0)
    }

    fn rebuild_cursor_overlay(&mut self) {
        let overlay = (|| {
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
            let scrollback = self
                .history_offsets
                .get(&buffer)
                .copied()
                .unwrap_or(view.scrollback);
            let viewport_top = view.history_len.saturating_sub(scrollback);
            let position = crate::vim::Position {
                row: view.cursor_row,
                col: view.cursor_col,
            };
            let base_count = self
                .pending_cursor_predictions
                .front()
                .and_then(|prediction| prediction.base_count)
                .unwrap_or(view.count);
            let count = base_count;
            let keys: Vec<u8> = self
                .pending_cursor_predictions
                .iter()
                .map(|prediction| prediction.key as u8)
                .collect();
            let mut ignored_missing_history_target = None;
            let (position, viewport_top, _, predicted_visual) = predict_visual_sequence(
                &mut screen,
                view,
                buffer,
                position,
                viewport_top,
                count,
                None,
                &keys,
                &mut ignored_missing_history_target,
            )?;
            Some((
                buffer,
                frame.epoch,
                position,
                viewport_top,
                predicted_visual,
            ))
        })();
        if let Some((buffer, epoch, position, viewport_top, predicted_visual)) = overlay {
            self.cursor_overlay = Some((buffer, position));
            self.cursor_viewport_top = Some((buffer, epoch, viewport_top));
            self.predicted_visual = predicted_visual;
        } else {
            self.discard_cursor_predictions();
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
        if !self.history_rows_supported
            || self.history_fetch_pending.is_some()
            || frame.alternate
            || frame.origin == 0
            || target_id >= frame.origin
        {
            return;
        }
        let end = target_id + 1;
        let start = target_id.saturating_sub(HISTORY_FETCH_ROWS.saturating_sub(1) as u64);
        let cache = self.history_cache.get(&buffer);
        if cache.is_some_and(|cache| cache.contains_key(&target_id)) {
            return;
        }
        let missing_start = (start..=target_id)
            .rev()
            .take_while(|row| !cache.is_some_and(|cache| cache.contains_key(row)))
            .last()
            .unwrap_or(target_id);
        let count = usize::try_from(end - missing_start).unwrap_or(HISTORY_FETCH_ROWS);
        self.queue_history_fetch(buffer, frame.epoch, missing_start, count);
    }
    fn queue_history_fetch(&mut self, buffer: u64, epoch: u64, start: u64, count: usize) {
        self.next_history_request_id = self.next_history_request_id.wrapping_add(1).max(1);
        self.history_fetch_pending = Some((
            buffer,
            epoch,
            start,
            count,
            self.next_history_request_id,
        ));
        self.history_fetch_sent = false;
    }

    fn remember_history_rows(&mut self, frame: &crate::row_state::RowFrame) {
        if self
            .history_fetch_pending
            .is_some_and(|(buffer, epoch, _, _, _)| {
                buffer == frame.buffer && epoch != frame.epoch
            })
        {
            self.history_fetch_pending = None;
            self.history_fetch_sent = false;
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
        for row in &frame.cells {
            rows.insert(row.id, row.clone());
        }
        trim_history_cache(&mut self.history_cache);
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
        self.cancel_history_fetch();
        if rows.buffer != buffer || rows.epoch != epoch {
            return Ok(());
        }
        let Some(frame) = self.row_screens.get(&buffer) else {
            return Ok(());
        };
        if frame.epoch != epoch || frame.cols != rows.cols || frame.alternate {
            return Ok(());
        }
        let requested_end = requested_start.saturating_add(requested_count as u64);
        let received_end = rows.start.saturating_add(rows.rows.len() as u64);
        if rows.start < requested_start || received_end > requested_end {
            return Err(invalid_frame("history row response outside requested range"));
        }
        if rows
            .rows
            .iter()
            .enumerate()
            .any(|(offset, row)| rows.start.saturating_add(offset as u64) != row.id)
        {
            return Err(invalid_frame("history row identities do not match range"));
        }
        let current_origin = frame.origin;
        let cache = self.history_cache.entry(buffer).or_default();
        for row in rows.rows {
            cache.insert(row.id, row);
        }
        trim_history_cache(&mut self.history_cache);
        if received_end > rows.start && received_end < requested_end && received_end < current_origin
        {
            self.queue_history_fetch(
                buffer,
                epoch,
                received_end,
                (requested_end - received_end) as usize,
            );
        }
        Ok(())
    }
    pub(crate) fn cancel_history_fetch(&mut self) {
        self.history_fetch_pending = None;
        self.history_fetch_sent = false;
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
                    .is_some_and(|identity| {
                        *identity == (epoch, frame.rows, frame.cols, false)
                    })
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
        trim_history_cache(&mut self.history_cache);
        Ok(())
    }

    fn request_history_for_active(&mut self, target_row: Option<usize>) {
        let Some(target_row) = target_row else {
            return;
        };
        let Some(buffer) = self.snapshot.as_ref().and_then(|snapshot| snapshot.active_buffer)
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
        self.request_history_before(buffer, &frame, target_id);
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
                    self.initial_checkpoints.remove(&buffer);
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
                let mut view: VimView = serde_json::from_slice(payload)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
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
                    view.server_retained_history_start =
                        checkpoint.server_retained_history_range.0;
                    view.server_retained_history_end =
                        checkpoint.server_retained_history_range.1;
                    view.screen_start = checkpoint.screen_range.0;
                    view.screen_end = checkpoint.screen_range.1;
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
                let snapshot: LayoutSnapshot = serde_json::from_slice(payload)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                baselines.retain(|buffer, _| snapshot.buffers.contains(buffer));
                continue;
            }
            if !matches!(*kind, crate::server::ROW_CHECKPOINT | crate::server::ROW_UPDATE) {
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
                    let existed = old_index
                        .and_then(|offset| baseline.ids.get(offset))
                        == Some(&id);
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
                if let Some((previous_index, previous_end, previous_empty, previous_wrapped)) = last {
                    if previous_index == index
                        && (usize::from(start) < previous_end
                            || (empty && previous_empty)
                            || (empty && previous_end > 0)
                            || (previous_empty && end > usize::from(start))
                            || previous_wrapped != wrapped)
                    {
                        return Err(invalid_frame("overlapping or inconsistent row update ranges"));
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
            } else if self.history_fetch_pending.is_some_and(
                |(pending_buffer, epoch, _, _, _)| {
                    pending_buffer == buffer && epoch != frame.epoch
                },
            ) {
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
                    let old_live_end =
                        old_live_start.saturating_add(u64::from(previous.rows) - 1);
                    if let Some(cache) = self.history_cache.get_mut(&buffer) {
                        cache.retain(|id, _| {
                            *id < old_live_start || *id > old_live_end
                        });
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
            let mut intervals: Vec<_> = frame.cells.iter().map(|row| {
                (
                    row.index,
                    row.start_col,
                    usize::from(row.start_col) + row.cells.len(),
                    row.id,
                    row.cells.is_empty(),
                )
            }).collect();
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
        if let Some(predicted) = self.predicted_visual.filter(|predicted| {
            self.snapshot.as_ref().and_then(|snapshot| snapshot.active_buffer)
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
        if rows >= 3 {
            if let Some((prompt, _)) = self.prompt.as_ref() {
                draw_header_line(output, prompt, cols, &self.config)?;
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
                    .map_or("/", |direction| if direction == "backward" { "?" } else { "/" });
                draw_search_prompt_line(
                    output,
                    &format!("{prefix}{search}"),
                    cols,
                    &self.config,
                    vim_colors,
                )?;
            } else if let Some(prompt) = snapshot
                .active_buffer
                .filter(|buffer| {
                    !self.predicted_search.as_ref().is_some_and(|search| {
                        search.buffer == *buffer && search.prompt.is_none()
                    })
                })
                .and_then(|buffer| self.vim.get(&buffer))
                .and_then(|view| view.prompt.as_ref())
            {
                draw_search_prompt_line(
                    output,
                    &format!("/{prompt}"),
                    cols,
                    &self.config,
                    vim_colors,
                )?;
            } else {
                draw_buffer_line(output, snapshot, cols, &geometry, &self.config)?;
                let prediction_active = self.cursor_prediction_requested
                    && self.cursor_prediction_ready
                    && !self.cursor_prediction_suspended
                    && self.continuation_version_supported
                    && self.cursor_prediction_context_matches()
                    && snapshot.active_buffer.is_some_and(|buffer| {
                        geometry
                            .windows
                            .iter()
                            .find(|placement| placement.buffer == buffer)
                            .is_some_and(|placement| {
                                self.cached_history_viewport_ready(buffer, placement.rect)
                            })
                    });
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
            if let (Some(view), Some(search)) =
                (predicted_search_view.as_mut(), self.predicted_search.as_ref())
            {
                view.prompt = search.prompt.clone();
                view.matches = search.matches.clone();
                view.active_match = search.active_match;
                view.cursor_row = search.cursor.row;
                view.cursor_col = search.cursor.col;
            }
            let predicted_view = self
                .predicted_visual
                .filter(|predicted| predicted.buffer == placement.buffer)
                .and_then(|predicted| {
                    base_view.map(|view| {
                        let mut view = view.clone();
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
            let view = predicted_view
                .as_ref()
                .map(|(view, _)| view)
                .or(predicted_search_view.as_ref())
                .or(base_view);
            let history_offset = self
                .history_offsets
                .get(&placement.buffer)
                .copied()
                .unwrap_or_else(|| view.map_or(0, |view| view.scrollback));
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
            let row_frame = if use_cached_row_history || !self.history_parsers.contains_key(&placement.buffer) {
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
                    row_frame.map(|frame| {
                        centered_origin(placement.rect, (frame.rows, frame.cols))
                    })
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
            if parser.is_none() && let Some(frame) = row_frame {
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
                    .min(cols.saturating_sub(1) as usize) as u16;
                queue!(output, MoveTo(cursor_col, 0), Show)?;
            }
        } else if let Some(prompt) = self
            .predicted_search
            .as_ref()
            .filter(|search| snapshot.active_buffer == Some(search.buffer))
            .and_then(|search| search.prompt.as_ref())
            .or_else(|| {
                let buffer = snapshot.active_buffer?;
                if self.predicted_search.as_ref().is_some_and(|search| {
                    search.buffer == buffer && search.prompt.is_none()
                }) {
                    return None;
                }
                self.vim.get(&buffer)?.prompt.as_ref()
            })
        {
            let cursor_col = UnicodeWidthStr::width(prompt.as_str())
                .saturating_add(1)
                .min(cols.saturating_sub(1) as usize) as u16;
            queue!(output, MoveTo(cursor_col, 0), Show)?;
        } else if let Some(placement) = geometry
            .windows
            .iter()
            .find(|window| window.id == snapshot.focused_window)
        {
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
                    !view.app_control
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
            }
            else if let Some(frame) = self.row_screens.get(&placement.buffer) {
                let (left, top, width, height) =
                    centered_origin(placement.rect, (frame.rows, frame.cols));
                let history_view = self
                    .vim
                    .get(&placement.buffer)
                    .filter(|view| !view.app_control);
                let vim_cursor = history_view.filter(|view| {
                    matches!(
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
                    |view| (
                        view.cursor_row.saturating_sub(view_top),
                        usize::from(view.cursor_col),
                    ),
                );
                if let Some((_, position)) = self
                    .cursor_overlay
                    .filter(|(buffer, _)| *buffer == placement.buffer)
                {
                    cursor_row = position.row.saturating_sub(view_top);
                    cursor_col = usize::from(position.col);
                }
                let predicted_search_cursor = self
                    .predicted_search
                    .as_ref()
                    .is_some_and(|search| {
                        search.buffer == placement.buffer && search.prompt.is_none()
                    });
                if (vim_cursor.is_some() || frame.cursor_visible || predicted_search_cursor)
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
        output.flush()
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

fn draw_prediction_status(
    output: &mut impl Write,
    cols: u16,
    requested: bool,
    active: bool,
    config: &crate::config::Config,
) -> io::Result<()> {
    if !requested {
        return Ok(());
    }
    let label = if active {
        "Predict on (active)"
    } else {
        "Predict on (inactive)"
    };
    let width = label.len();
    if width > usize::from(cols) {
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
    let (origin_x, origin_y, width, height) =
        centered_origin(rect, (frame.rows, frame.cols));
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

fn trim_history_cache(
    caches: &mut HashMap<u64, HashMap<u64, crate::row_state::RowRecord>>,
) {
    loop {
        let row_count = caches.values().map(HashMap::len).sum::<usize>();
        let mut byte_count = caches
            .capacity()
            .saturating_mul(std::mem::size_of::<(
                u64,
                HashMap<u64, crate::row_state::RowRecord>,
            )>());
        for rows in caches.values() {
            byte_count = byte_count.saturating_add(
                rows.capacity()
                    .saturating_mul(std::mem::size_of::<(u64, crate::row_state::RowRecord)>()),
            );
            for row in rows.values() {
                byte_count = byte_count.saturating_add(
                    row.cells
                        .capacity()
                        .saturating_mul(std::mem::size_of::<crate::row_state::CellRecord>()),
                );
                for cell in &row.cells {
                    byte_count = byte_count.saturating_add(cell.contents.capacity());
                }
            }
        }
        if row_count <= MAX_CACHED_HISTORY_ROWS && byte_count <= MAX_CACHED_HISTORY_BYTES {
            break;
        }
        let oldest = caches
            .iter()
            .filter_map(|(&buffer, rows)| rows.keys().min().map(|&row| (buffer, row)))
            .min_by_key(|&(buffer, row)| (row, buffer));
        let Some((buffer, row)) = oldest else {
            break;
        };
        if let Some(rows) = caches.get_mut(&buffer) {
            rows.remove(&row);
            if rows.is_empty() {
                caches.remove(&buffer);
            }
        }
    }
}

fn invalid_frame(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::INITIAL_CHECKPOINT;
    use crate::vim::CursorScreen;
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

        assert_eq!(
            renderer.test_cached_history_row(1, 10).unwrap().cells[0].contents,
            "final"
        );
        assert_eq!(
            renderer.test_cached_history_row(1, 11).unwrap().cells[0].contents,
            "changed"
        );
        assert_eq!(
            renderer.test_cached_history_row(1, 12).unwrap().cells[0].contents,
            "c"
        );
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
    fn deep_history_fetch_targets_missing_range_not_live_tail() {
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
        let view = renderer.vim.get_mut(&1).unwrap();
        view.history_len = 2_000;
        view.cursor_row = 1_000;
        view.scrollback = 1_000;
        view.screen_start = 2_000;
        view.screen_end = 2_003;
        view.server_retained_history_end = 2_000;
        let checkpoint = renderer.initial_checkpoints.get_mut(&1).unwrap();
        checkpoint.cursor_row = 1_000;
        checkpoint.screen_range = (2_000, 2_003);
        checkpoint.server_retained_history_range = (0, 2_000);

        assert!(!renderer.predict_cursor_bytes(b"k", 1));
        let request = renderer.take_history_fetch_request().unwrap();
        assert_eq!(u64::from_be_bytes(request[16..24].try_into().unwrap()), 936);
        assert_eq!(u32::from_be_bytes(request[24..28].try_into().unwrap()), 64);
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
        assert_eq!(
            renderer.test_cached_history_row(1, 11).unwrap().cells[0].contents,
            "new"
        );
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
            rows: vec![cache_row(10, 0, "current")],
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
        renderer.history_cache.entry(1).or_default().insert(10, cache_row(10, 0, "stale"));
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
    fn history_cache_is_bounded_and_epoch_changes_clear_identity() {
        let mut renderer = Renderer::default();
        for id in 0..=(MAX_CACHED_HISTORY_ROWS as u64) {
            renderer.remember_history_rows(&history_test_frame(
                8,
                id,
                1,
                1,
                false,
                true,
                vec![cache_row(id, 0, "x")],
            ));
        }
        assert!(renderer.test_cached_history_row(1, 0).is_none());
        assert!(renderer
            .test_cached_history_row(1, MAX_CACHED_HISTORY_ROWS as u64)
            .is_some());

        renderer.remember_history_rows(&history_test_frame(
            9,
            5000,
            1,
            1,
            false,
            true,
            vec![cache_row(5000, 0, "reset")],
        ));
        assert!(renderer.test_cached_history_row(1, 4000).is_none());
        assert_eq!(
            renderer.test_cached_history_row(1, 5000).unwrap().cells[0].contents,
            "reset"
        );
        let reconnect = Renderer::default();
        assert!(reconnect.test_cached_history_row(1, 5000).is_none());
    }
    #[test]
    fn history_cache_budget_counts_cell_and_string_allocations() {
        let mut renderer = Renderer::default();
        let cells = vec![
            row_cell("x", false, false);
            MAX_CACHED_HISTORY_BYTES / std::mem::size_of::<crate::row_state::CellRecord>() + 1
        ];
        let row = crate::row_state::RowRecord {
            id: 1,
            index: 0,
            wrapped: false,
            start_col: 0,
            cells,
        };
        renderer.remember_history_rows(&history_test_frame(
            1,
            1,
            1,
            1,
            false,
            true,
            vec![row],
        ));
        assert!(renderer.test_cached_history_row(1, 1).is_none());

        let contents = "x".repeat(MAX_CACHED_HISTORY_BYTES + 1);
        let mut cell = row_cell("", false, false);
        cell.contents = contents;
        let mut renderer = Renderer::default();
        renderer.remember_history_rows(&history_test_frame(
            1,
            1,
            1,
            1,
            false,
            true,
            vec![crate::row_state::RowRecord {
                id: 1,
                index: 0,
                wrapped: false,
                start_col: 0,
                cells: vec![cell],
            }],
        ));
        assert!(renderer.test_cached_history_row(1, 1).is_none());
    }

    #[test]
    fn alternate_screen_and_resize_do_not_reuse_primary_cached_rows() {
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
        assert_eq!(
            renderer.test_cached_history_row(1, 0).unwrap().cells[0].contents,
            "resized"
        );
    }
    #[test]
    fn missing_history_motion_requests_one_bounded_range_without_retrying_input() {
        let mut renderer = ready_prediction_renderer();
        renderer.set_history_rows_supported(true);
        renderer.predict_cursor_bytes(b"k", 1);
        let request = renderer.take_history_fetch_request().unwrap();
        assert_eq!(u64::from_be_bytes(request[0..8].try_into().unwrap()), 1);
        assert_eq!(u64::from_be_bytes(request[8..16].try_into().unwrap()), 2);
        assert_eq!(u64::from_be_bytes(request[16..24].try_into().unwrap()), 36);
        assert_eq!(u32::from_be_bytes(request[24..28].try_into().unwrap()), 64);
        assert!(renderer.history_fetch_pending());
        assert!(renderer.take_history_fetch_request().is_none());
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
            continuation_version: Some(1),
            continuation_eligible: true,
            server_retained_history_start: 0,
            server_retained_history_end: 12,
            screen_start: 12,
            screen_end: 15,
        }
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
        renderer.vim.insert(1, prediction_view(false));
        renderer.initial_checkpoints.insert(
            1,
            InitialCheckpoint {
                version: 1,
                mode: "normal".into(),
                cursor_row: 12,
                cursor_col: 0,
                continuation_eligible: true,
                server_retained_history_range: (0, 12),
                continuation_version: Some(1),
                screen_range: (12, 15),
            },
        );
        renderer.row_screens.insert(
            1,
            crate::row_state::RowFrame {
                buffer: 1,
                epoch: 2,
                origin: 100,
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
                        id: 100 + u64::from(index),
                        index,
                        wrapped: false,
                        start_col: 0,
                        cells: (0..4)
                            .map(|_| row_cell(" ", false, false))
                            .collect(),
                    })
                    .collect(),
            },
        );
        renderer.toggle_cursor_prediction();
        renderer.cursor_prediction_ready = true;
        renderer
    }
    #[test]
    fn search_prompt_and_matches_replay_after_delayed_ack_only_with_complete_history() {
        let mut renderer = ready_prediction_renderer();
        let view = renderer.vim.get_mut(&1).unwrap();
        view.mode = "search".into();
        view.prompt = Some(String::new());
        view.search_origin = Some((12, 0));
        view.prompt_direction = Some("forward".into());
        let frame = renderer.row_screens.get_mut(&1).unwrap();
        for (cell, contents) in frame.cells[0].cells.iter_mut().zip(["a", "b", "c", "d"]) {
            cell.contents = contents.into();
        }
        renderer.history_cache.insert(
            1,
            (88..100)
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

        assert!(renderer.predict_search_bytes(b"a", 10).unwrap());
        assert!(renderer.predict_search_bytes(b"b", 11).unwrap());
        let predicted = renderer.predicted_search.as_ref().unwrap();
        assert_eq!(predicted.prompt.as_deref(), Some("ab"));
        assert_eq!(predicted.matches.first().and_then(|items| items.first()), Some(&(12, 0)));
        assert_eq!(predicted.cursor, crate::vim::Position { row: 12, col: 0 });
        assert!(renderer.search_prediction_context_matches(1));
        assert!(renderer.cached_history_viewport_ready(
            1,
            PaneRect {
                x: 0,
                y: 0,
                width: 4,
                height: 3,
            },
        ));

        renderer.vim.get_mut(&1).unwrap().prompt = Some("a".into());
        renderer.acknowledge_cursor_prediction(10, 1);
        renderer.commit_cursor_revision(1, false);
        assert_eq!(
            renderer.predicted_search.as_ref().and_then(|search| search.prompt.as_deref()),
            Some("ab"),
            "the unacknowledged key must replay from the installed server prompt"
        );

        let mut incomplete = ready_prediction_renderer();
        let view = incomplete.vim.get_mut(&1).unwrap();
        view.mode = "search".into();
        view.prompt = Some(String::new());
        view.search_origin = Some((12, 0));
        incomplete.history_cache.insert(
            1,
            (89..100)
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
        assert!(incomplete.predict_search_bytes(b"a", 20).is_none());
        assert!(incomplete.predicted_search.is_none());
        assert!(incomplete.pending_search_predictions.is_empty());
    }
    fn ready_search_prediction_renderer() -> Renderer {
        let mut renderer = ready_prediction_renderer();
        let view = renderer.vim.get_mut(&1).unwrap();
        view.mode = "search".into();
        view.prompt = Some(String::new());
        view.search_origin = Some((12, 0));
        view.prompt_direction = Some("forward".into());
        renderer.history_cache.insert(
            1,
            (88..100)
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
        renderer
    }

    #[test]
    fn search_prediction_bounds_fall_back_and_clear_with_sequence_barrier() {
        let mut renderer = ready_search_prediction_renderer();
        for sequence in 1..=MAX_PENDING_SEARCH_PREDICTIONS as u64 {
            assert!(renderer.predict_cursor_bytes(b"a", sequence));
        }
        assert_eq!(
            renderer.pending_search_predictions.len(),
            MAX_PENDING_SEARCH_PREDICTIONS
        );
        renderer.predict_cursor_bytes(b"a", MAX_PENDING_SEARCH_PREDICTIONS as u64 + 1);
        assert!(renderer.pending_search_predictions.is_empty());
        assert!(renderer.predicted_search.is_none());
        assert_eq!(
            renderer.cursor_prediction_barrier,
            MAX_PENDING_SEARCH_PREDICTIONS as u64 + 1
        );

        let mut oversized = ready_search_prediction_renderer();
        let bytes = vec![b'a'; MAX_PENDING_SEARCH_BYTES + 1];
        oversized.predict_cursor_bytes(&bytes, 1);
        assert!(oversized.pending_search_predictions.is_empty());
        assert_eq!(oversized.cursor_prediction_barrier, 1);

        let mut cleared = ready_search_prediction_renderer();
        assert!(cleared.predict_cursor_bytes(b"a", 7));
        cleared.clear_cursor_predictions();
        assert!(cleared.pending_search_predictions.is_empty());
        assert!(cleared.predicted_search.is_none());
        assert_eq!(cleared.cursor_prediction_barrier, 7);
    }

    #[test]
    fn operator_pending_disables_search_prediction() {
        let mut renderer = ready_search_prediction_renderer();
        renderer.vim.get_mut(&1).unwrap().operator_pending = Some("d".into());
        renderer.predict_cursor_bytes(b"/", 1);
        assert!(renderer.pending_search_predictions.is_empty());
        assert!(renderer.predicted_search.is_none());
        assert_eq!(renderer.cursor_prediction_barrier, 1);
    }


    #[test]
    fn search_overflow_after_delayed_opener_never_falls_through_to_cursor_motion() {
        let mut renderer = ready_search_prediction_renderer();
        renderer.vim.get_mut(&1).unwrap().mode = "normal".into();
        renderer.vim.get_mut(&1).unwrap().prompt = None;
        assert!(renderer.predict_cursor_bytes(b"/", 1));
        for sequence in 2..=MAX_PENDING_SEARCH_PREDICTIONS as u64 {
            renderer.predict_cursor_bytes(b"a", sequence);
        }
        assert_eq!(
            renderer.pending_search_predictions.len(),
            MAX_PENDING_SEARCH_PREDICTIONS
        );

        renderer.predict_cursor_bytes(b"h", MAX_PENDING_SEARCH_PREDICTIONS as u64 + 1);
        assert!(renderer.pending_search_predictions.is_empty());
        assert!(renderer.pending_cursor_predictions.is_empty());
        assert!(renderer.predicted_search.is_none());
        assert!(renderer.cursor_overlay.is_none());
        assert_eq!(
            renderer.cursor_prediction_barrier,
            MAX_PENDING_SEARCH_PREDICTIONS as u64 + 1
        );
    }

    #[test]
    fn search_navigation_replays_from_authoritative_cursor_not_overlay() {
        let mut renderer = ready_prediction_renderer();
        let view = renderer.vim.get_mut(&1).unwrap();
        view.search = "a".into();
        view.matches = vec![vec![(12, 0)], vec![(13, 0)], vec![(14, 0)]];
        view.active_match = Some(0);
        for row in &mut renderer.row_screens.get_mut(&1).unwrap().cells {
            row.cells[0].contents = "a".into();
        }
        renderer.history_cache.insert(
            1,
            (88..100)
                .map(|id| (id, crate::row_state::RowRecord {
                    id,
                    index: 0,
                    wrapped: false,
                    start_col: 0,
                    cells: (0..4).map(|_| row_cell(" ", false, false)).collect(),
                }))
                .collect(),
        );

        assert!(renderer.predict_search_bytes(b"n", 1).unwrap());
        assert!(renderer.predict_search_bytes(b"n", 2).unwrap());
        assert_eq!(renderer.predicted_search.as_ref().unwrap().cursor.row, 14);
        renderer.row_screens.get_mut(&1).unwrap().cursor_visible = false;
        let mut output = Vec::new();
        renderer.draw(&mut output, 4, 5).unwrap();
        assert!(output
            .windows(b"\x1b[?25h".len())
            .any(|window| window == b"\x1b[?25h"));
    }
    #[test]
    fn confirming_search_retires_only_fenced_input_before_replaying_later_navigation() {
        let mut renderer = ready_prediction_renderer();
        let view = renderer.vim.get_mut(&1).unwrap();
        view.mode = "search".into();
        view.prompt = Some("a".into());
        view.search_origin = Some((12, 0));
        view.matches = vec![vec![(12, 0)], vec![(13, 0)], vec![(14, 0)]];
        for row in &mut renderer.row_screens.get_mut(&1).unwrap().cells {
            row.cells[0].contents = "a".into();
        }
        renderer.history_cache.insert(
            1,
            (88..100)
                .map(|id| (id, crate::row_state::RowRecord {
                    id,
                    index: 0,
                    wrapped: false,
                    start_col: 0,
                    cells: (0..4).map(|_| row_cell(" ", false, false)).collect(),
                }))
                .collect(),
        );
        assert!(renderer.predict_search_bytes(b"\r", 1).unwrap());
        assert!(renderer.predict_search_bytes(b"n", 2).unwrap());

        // Record the exact fence without replay, install the authoritative
        // Enter state, then rebuild the remaining `n` once.
        renderer.record_cursor_prediction_ack(1, 8);
        let view = renderer.vim.get_mut(&1).unwrap();
        view.mode = "normal".into();
        view.prompt = None;
        view.cursor_row = 12;
        view.cursor_col = 0;
        view.search = "a".into();
        view.active_match = Some(0);
        renderer.commit_cursor_revision(8, false);
        assert_eq!(renderer.pending_search_predictions.len(), 1);
        assert_eq!(renderer.predicted_search.as_ref().unwrap().cursor.row, 13);
    }

    #[test]
    fn historical_search_confirmation_uses_history_view_for_cursor_placement() {
        let mut renderer = ready_prediction_renderer();
        let view = renderer.vim.get_mut(&1).unwrap();
        view.mode = "search".into();
        view.prompt = Some("x".into());
        view.search_origin = Some((12, 0));
        view.prompt_direction = Some("forward".into());
        renderer.history_cache.insert(
            1,
            (88..100)
                .map(|id| {
                    let mut cells = (0..4)
                        .map(|_| row_cell(" ", false, false))
                        .collect::<Vec<_>>();
                    if id == 99 {
                        cells[0].contents = "x".into();
                    }
                    (
                        id,
                        crate::row_state::RowRecord {
                            id,
                            index: 0,
                            wrapped: false,
                            start_col: 0,
                            cells,
                        },
                    )
                })
                .collect(),
        );
        assert!(renderer.predict_search_bytes(b"\r", 1).unwrap());
        assert_eq!(renderer.predicted_search.as_ref().unwrap().cursor.row, 11);

        renderer.row_screens.get_mut(&1).unwrap().cursor_visible = false;
        let mut output = Vec::new();
        renderer.draw(&mut output, 4, 5).unwrap();
        assert!(output
            .windows(b"\x1b[?25h".len())
            .any(|window| window == b"\x1b[?25h"));
    }
    #[test]
    fn retiring_input_waits_for_authoritative_state_before_replaying_next_motion() {
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"l", 1));
        assert!(renderer.predict_cursor_bytes(b"l", 2));
        renderer.record_cursor_prediction_ack(1, 6);

        renderer.vim.get_mut(&1).unwrap().cursor_col = 1;
        renderer.commit_cursor_revision(6, false);

        assert_eq!(renderer.pending_cursor_predictions.len(), 1);
        assert_eq!(renderer.pending_cursor_predictions.front().unwrap().sequence, 2);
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
            (88..100)
                .map(|id| (id, crate::row_state::RowRecord {
                    id,
                    index: 0,
                    wrapped: false,
                    start_col: 0,
                    cells: (0..4).map(|_| row_cell(" ", false, false)).collect(),
                }))
                .collect(),
        );
        assert!(renderer.predict_search_bytes(b"/", 1).unwrap());
        assert_eq!(renderer.predicted_search.as_ref().unwrap().prompt.as_deref(), Some(""));
        assert!(renderer.predict_search_bytes(b"a b", 2).unwrap());
        assert_eq!(
            renderer.predicted_search.as_ref().unwrap().prompt.as_deref(),
            Some("a b")
        );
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
    fn visual_prediction_preserves_reverse_orientation_and_yank_is_only_previewed() {
        let mut renderer = ready_prediction_renderer();
        renderer.vim.get_mut(&1).unwrap().cursor_col = 3;
        renderer.initial_checkpoints.get_mut(&1).unwrap().cursor_col = 3;
        renderer.row_screens.get_mut(&1).unwrap().cursor_col = 3;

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
            renderer.pending_cursor_predictions.back().unwrap().key,
            'y'
        );
    }

    #[test]
    fn visual_count_survives_shape_changes_and_escape_reanchors() {
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"v", 1));
        assert!(renderer.predict_cursor_bytes(b"2", 2));
        assert!(renderer.predict_cursor_bytes(b"t", 3));
        assert!(renderer.predict_cursor_bytes(b"o", 4));
        assert_eq!(
            pending_prediction_count(0, &renderer.pending_cursor_predictions),
            2
        );
        assert!(renderer.predict_cursor_bytes(b"l", 5));
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 2);

        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"v", 1));
        assert!(renderer.predict_cursor_bytes(b"\x1b", 2));
        assert_eq!(renderer.input_context(), InputContext::Normal);
        assert!(renderer.predict_cursor_bytes(b"l", 3));
        assert!(renderer.predict_cursor_bytes(b"v", 4));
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
        renderer
            .history_cache
            .entry(1)
            .or_default()
            .insert(
                99,
                crate::row_state::RowRecord {
                    id: 99,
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
        renderer.predict_cursor_bytes(b"i", 2);
        assert!(renderer.cursor_overlay.is_none());
        assert!(renderer.pending_cursor_predictions.is_empty());
        assert!(renderer.cursor_prediction_suspended);
    }

    #[test]
    fn scroll_without_complete_cached_viewport_falls_back() {
        let mut renderer = ready_prediction_renderer();
        assert!(!renderer.predict_cursor_bytes(b"K", 1));
        assert!(renderer.cursor_overlay.is_none());
        assert!(renderer.pending_cursor_predictions.is_empty());
        assert!(renderer.cursor_prediction_suspended);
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
        renderer.vim.get_mut(&1).unwrap().cursor_col = 1;
        renderer.commit_cursor_revision(4, false);
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 1);
        assert!(renderer.predict_cursor_bytes(b"l", 2));
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 2);
        assert!(renderer.predict_cursor_bytes(b"paste", 3));
        assert_eq!(renderer.vim[&1].cursor_col, 1);
        assert!(renderer.pending_cursor_predictions.is_empty());
        assert!(renderer.cursor_overlay.is_none());
        assert!(!renderer.take_prediction_resync_request());
        renderer.acknowledge_cursor_prediction(3, 4);
        assert!(renderer.take_prediction_resync_request());
    }
    #[test]
    fn coalesced_motion_batch_replays_in_order_under_one_ack() {
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"hhhl", 1));
        assert_eq!(renderer.pending_cursor_predictions.len(), 4);
        assert!(
            renderer
                .pending_cursor_predictions
                .iter()
                .all(|prediction| prediction.sequence == 1)
        );
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 1);

        renderer.vim.get_mut(&1).unwrap().cursor_col = 1;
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
        let view = renderer.vim.get_mut(&1).unwrap();
        view.cursor_row = 14;
        view.cursor_col = 1;
        renderer.commit_cursor_revision(9, false);
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 2);
        assert_eq!(renderer.pending_cursor_predictions.len(), 2);
    }

    #[test]
    fn unsupported_prefixes_wait_for_ack_and_fresh_checkpoint() {
        for prefix in [b"i".as_slice()] {
            let mut renderer = ready_prediction_renderer();
            assert!(!renderer.predict_cursor_bytes(prefix, 1));
            assert!(!renderer.predict_cursor_bytes(b"l", 2));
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
        }
        let mut renderer = ready_prediction_renderer();
        assert!(renderer.predict_cursor_bytes(b"3l", 1));
        assert_eq!(renderer.cursor_overlay.unwrap().1.col, 3);
        assert_eq!(renderer.pending_cursor_predictions.len(), 2);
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
        assert!(!renderer.checkpoint_request_outstanding());
        renderer.commit_cursor_revision(5, true);
        assert!(!renderer.cursor_prediction_suspended);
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
            continuation_version: Some(1),
            screen_range: (12, 15),
        };
        assert!(cursor_prediction_view_eligible(
            &prediction_view(false),
            Some(&checkpoint)
        ));
        let mut legacy = checkpoint.clone();
        legacy.continuation_version = None;
        assert!(!cursor_prediction_view_eligible(
            &prediction_view(false),
            Some(&legacy)
        ));
        let mut row_only = legacy.clone();
        row_only.version = 2;
        assert!(!cursor_prediction_view_eligible(
            &prediction_view(false),
            Some(&row_only)
        ));

        assert!(!cursor_prediction_view_eligible(
            &prediction_view(true),
            Some(&checkpoint)
        ));
        let mut untrusted = checkpoint;
        untrusted.continuation_eligible = false;
        assert!(!cursor_prediction_view_eligible(
            &prediction_view(false),
            Some(&untrusted)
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
        assert_eq!(screen.cursor_range(), (12, 12));
        assert_eq!(screen.wide_continuation(12, 1), Some(true));
        assert_eq!(screen.wide_continuation(11, 1), None);
        assert_eq!(
            crate::vim::cursor_motion(
                &mut screen,
                crate::vim::Position { row: 12, col: 0 },
                'k',
                1,
            ),
            None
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
        let mut row_99 = cache_row(99, 0, "H");
        row_99.cells.extend((0..3).map(|_| row_cell(" ", false, false)));
        let mut row_98 = cache_row(98, 0, "h");
        row_98.cells.extend((0..3).map(|_| row_cell(" ", false, false)));
        renderer.history_fetch_pending = Some((1, 2, 98, 2, 42));
        renderer.history_fetch_sent = true;
        let response = crate::row_state::HistoryRows {
            buffer: 1,
            epoch: 2,
            start: 98,
            request_id: 42,
            available_start: 0,
            cols: 4,
            rows: vec![row_98, row_99],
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
        draw_row_pane(
            &mut output,
            PaneRect {
                x: 0,
                y: 0,
                width: 4,
                height: 3,
            },
            frame,
            Some(&renderer.vim[&1]),
            10,
            history,
            &crate::config::Config::default(),
            ResolvedVimColors::new(&crate::config::Config::default()),
        )
        .unwrap();
        assert!(output.contains(&b'H'));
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
        let mut stale_row = cache_row(36, 0, "s");
        stale_row.cells.extend((0..3).map(|_| row_cell(" ", false, false)));
        let stale = crate::row_state::HistoryRows {
            buffer: 1,
            epoch: 2,
            start: 36,
            request_id: old_request_id,
            available_start: 0,
            cols: 4,
            rows: vec![stale_row],
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&stale).unwrap())
            .unwrap();
        assert!(renderer.history_fetch_pending());
        assert!(renderer.test_cached_history_row(1, 36).is_none());
        let rows = (36..100)
            .map(|id| {
                let text = if id == 99 { "H" } else { " " };
                let mut row = cache_row(id, 0, text);
                row.cells.extend((0..3).map(|_| row_cell(" ", false, false)));
                row
            })
            .collect();
        let response = crate::row_state::HistoryRows {
            buffer: 1,
            epoch: 2,
            start: 36,
            request_id,
            available_start: 0,
            cols: 4,
            rows,
        };
        renderer
            .apply_history_rows(&crate::row_state::encode_history_rows(&response).unwrap())
            .unwrap();
        assert!(!renderer.history_fetch_pending());
        assert_eq!(
            renderer.test_cached_history_row(1, 99).unwrap().cells[0].contents,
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
        let frame = renderer.row_screens[&1].clone();
        renderer.remember_history_rows(&frame);
        let mut history = cache_row(99, 0, "H");
        history.cells.extend((0..3).map(|_| row_cell(" ", false, false)));
        renderer.history_cache.entry(1).or_default().insert(99, history);
        let view = renderer.vim.get_mut(&1).unwrap();
        view.history_len = 13;
        view.cursor_row = 13;
        view.scrollback = 1;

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
        let frame = renderer.row_screens[&1].clone();
        renderer.remember_history_rows(&frame);
        for id in 91..100 {
            let mut row = cache_row(id, 0, if id == 91 { "H" } else { " " });
            row.cells.extend((0..3).map(|_| row_cell(" ", false, false)));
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
        assert!(output
            .windows(b"\x1b[?25h".len())
            .any(|window| window == b"\x1b[?25h"));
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
        renderer.initial_checkpoints.get_mut(&1).unwrap().continuation_eligible = false;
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
    fn toggle_records_intent_without_enabling_unreconciled_prediction() {
        let mut renderer = Renderer::default();
        assert!(!renderer.cursor_prediction_requested());
        assert!(renderer.toggle_cursor_prediction());
        assert!(renderer.cursor_prediction_requested());
        assert!(!renderer.predict_cursor_bytes(b"l", 1));
        assert!(!renderer.toggle_cursor_prediction());
        assert!(!renderer.predict_cursor_bytes(b"l", 2));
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
        assert!(output.windows("雪".len()).any(|window| window == "雪".as_bytes()));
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
            renderer.apply_frame(crate::server::ROW_CHECKPOINT, &payload).unwrap();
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
            renderer.apply_frame(crate::server::ROW_UPDATE, &payload).unwrap();
        }
        let cells = &renderer.row_screens[&8].cells[0].cells;
        assert_eq!(
            cells.iter().map(|cell| cell.contents.as_str()).collect::<Vec<_>>(),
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
            parts: u32::try_from(MAX_ROW_FRAME_BYTES.div_ceil(ROW_FRAME_PART_BYTES) + 1)
                .unwrap(),
            data: vec![0],
        };
        assert!(
            renderer
                .apply_frame(
                    crate::server::ROW_CHECKPOINT,
                    &overlimit.encode(),
                )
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
            .apply_frame(
                crate::server::ROW_CHECKPOINT,
                &first.encode(),
            )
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
        assert!(renderer.apply_frame(VIM_CURSOR_STATE, &delta[..17]).is_err());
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
                .apply_frame(INITIAL_CHECKPOINT, &serde_json::to_vec(&unsupported).unwrap())
                .is_err()
        );
        unsupported["checkpoint_version"] = serde_json::json!(2);
        renderer
            .apply_frame(INITIAL_CHECKPOINT, &serde_json::to_vec(&unsupported).unwrap())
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
    fn prediction_status_is_hidden_when_off_and_reports_active_states_when_on() {
        let mut output = Vec::new();
        draw_prediction_status(
            &mut output,
            80,
            false,
            false,
            &crate::config::Config::default(),
        )
        .unwrap();
        assert!(output.is_empty());

        for (active, expected) in [
            (false, "Predict on (inactive)"),
            (true, "Predict on (active)"),
        ] {
            output.clear();
            draw_prediction_status(
                &mut output,
                80,
                true,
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
}
