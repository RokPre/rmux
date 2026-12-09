use serde::ser::{SerializeSeq, Serializer};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::num::NonZeroU16;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::layout::{Axis, Direction, WindowLayout, WindowNode};

use crate::runtime::{SessionPaths, process_start_time};
use crate::{Request, Response};

pub(crate) const INPUT: u8 = 1;
pub(crate) const RESIZE: u8 = 2;
pub(crate) const RESIZE_ACK: u8 = 34;
const DETACH: u8 = 3;
pub(crate) const NEW_BUFFER: u8 = 4;
pub(crate) const CLOSE_BUFFER: u8 = 5;
pub(crate) const PREVIOUS_BUFFER: u8 = 6;
pub(crate) const NEXT_BUFFER: u8 = 7;
pub(crate) const SPLIT_VERTICAL: u8 = 8;
pub(crate) const SPLIT_HORIZONTAL: u8 = 9;
pub(crate) const CLOSE_WINDOW: u8 = 10;
pub(crate) const FOCUS_WINDOW: u8 = 11;
pub(crate) const MOVE_WINDOW: u8 = 12;
pub(crate) const RESIZE_WINDOW: u8 = 13;
pub(crate) const REORDER_BUFFER_LEFT: u8 = 14;
pub(crate) const REORDER_BUFFER_RIGHT: u8 = 15;
pub(crate) const RENAME_BUFFER: u8 = 16;
pub(crate) const EQUALIZE_WINDOWS: u8 = 17;
pub(crate) const HISTORY_VIEW: u8 = 18;
pub(crate) const CLOSE: u8 = 2;
pub(crate) const WINDOW_STATE: u8 = 3;
pub(crate) const BUFFER_SNAPSHOT: u8 = 4;
pub(crate) const BUFFER_OUTPUT: u8 = 5;
pub(crate) const HISTORY_SNAPSHOT: u8 = 6;
pub(crate) const VIM_STATE: u8 = 7;
pub(crate) const VIM_FLUSH: u8 = 19;
pub(crate) const YANK: u8 = 8;
pub(crate) const VIM_KEY: u8 = 20;
pub(crate) const INPUT_SYNC: u8 = 21;
pub(crate) const VIM_KEY_SYNC: u8 = 22;
pub(crate) const VIM_FLUSH_SYNC: u8 = 23;
pub(crate) const INPUT_ACK: u8 = 9;
pub(crate) const INITIAL_CHECKPOINT: u8 = 24;
pub(crate) const STATE_REVISION: u8 = 25;
pub(crate) const STATE_CHECKPOINT_END: u8 = 26;
pub(crate) const STATE_EVENT_END: u8 = 28;
pub(crate) const STATE_RESYNC: u8 = 29;
pub(crate) const STATE_CHECKPOINT_START: u8 = 30;
pub(crate) const VIM_CURSOR: u8 = 27;
pub(crate) const ROW_CHECKPOINT: u8 = 31;
pub(crate) const ROW_UPDATE: u8 = 32;
pub(crate) const ROW_ATTACH_ERROR: u8 = 33;
pub(crate) const ROW_HISTORY_REQUEST: u8 = 34;
pub(crate) const ROW_HISTORY_RESPONSE: u8 = 35;
pub(crate) const ROW_HISTORY_OBSERVED: u8 = 36;
pub(crate) const VIM_CONTINUATION: u8 = 37;
pub(crate) const VIM_MATCH_TABLE: u8 = 38;
const MAX_FRAME: usize = 1024 * 1024;
const SCROLLBACK_LIMIT: usize = 2000;
const YANK_FLASH_DURATION: Duration = Duration::from_millis(400);

pub(crate) enum Outgoing {
    BufferSnapshot(Vec<u8>),
    BufferOutput(Vec<u8>),
    RowCheckpoint(Vec<u8>),
    RowUpdate(Vec<u8>),
    RowAttachError(Vec<u8>),
    ObservedHistoryRows(Vec<u8>),
    InputAck(u64, u64, bool),
    HistorySnapshot(Vec<u8>),
    HistoryRows(Vec<u8>),
    VimState(Vec<u8>),
    VimCursor(Vec<u8>, Vec<u8>),
    VimStateContinuation(Vec<u8>, Vec<u8>),
    VimCursorContinuation(Vec<u8>, Vec<u8>, Vec<u8>),
    VimStateIncremental(Option<Vec<u8>>, Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>, Option<Vec<u8>>),
    VimContinuation(Vec<u8>),
    VimMatchTable(Vec<u8>),
    InitialCheckpoint(Vec<u8>),
    Yank(Vec<u8>),
    Layout(Vec<u8>),
    Revision(u64),
    CheckpointEnd(u64),
    CheckpointStart(Option<u64>),
    ResizeAck(u64),
    StateEventEnd(u64, Option<u64>),
    Refresh,
    Close,
}

struct Client {
    sender: SyncSender<Outgoing>,
    stream: UnixStream,
    rows: u16,
    cols: u16,
    resize_step: u8,
    initial_attach_version: Option<u16>,
    continuation_version: Option<u16>,
    row_attach: bool,
    state_sync: bool,
    history_rows: bool,
    state_revision_version: u16,
    pending_checkpoint_id: Option<u64>,
    resize_ack: bool,
    vim_baselines: HashSet<u64>,
    continuation_baselines: HashSet<u64>,
    snapshot_only: Arc<AtomicBool>,
    refresh_pending: Arc<AtomicBool>,
    last_input_seq: Option<u64>,
    resize_sequence: u64,
    pending_yanks: Vec<Vec<u8>>,
}

struct Buffer {
    writer: Box<dyn Write + Send>,
    master: Box<dyn MasterPty + Send>,
    parser: vt100::Parser<TerminalReplies>,
    child: Box<dyn portable_pty::Child>,
    session_id: Option<libc::pid_t>,
    child_identity: Option<crate::vim_control::ProcessIdentity>,
    vim: crate::vim::Vim,
    yank_flash_deadline: Option<Instant>,
    app_control: crate::vim_control::AppControl,
    last_vim_state: Option<Vec<u8>>,
    last_match_table: Arc<[Vec<crate::vim::Position>]>,
    last_v4_continuation: Option<Vec<u8>>,
    oversized_legacy_continuation: Option<(Arc<[Vec<crate::vim::Position>]>, Vec<u8>)>,
    oversized_match_table: Option<Arc<[Vec<crate::vim::Position>]>>,
    match_generation: u64,
    pending_input_owner: Option<u64>,
    last_vim_continuation: Option<Vec<u8>>,
    row_epoch: u64,
    row_cache: Option<crate::row_state::RowFrame>,
    row_origin: u64,
    row_observer: RowObserver,
}

struct RowObserver {
    parser: vte::Parser,
    classifier: RowClassifier,
    pending_escape: bool,
}

struct RowClassifier {
    full_scroll_region: bool,
    alternate_screen: bool,
    rows: u16,
    reset: bool,
    invalidated: bool,
}

impl RowObserver {
    fn observe(&mut self, bytes: &[u8], rows: u16) -> bool {
        self.classifier.invalidated = false;
        self.classifier.reset = false;
        self.classifier.rows = rows;
        for &byte in bytes {
            if self.pending_escape && matches!(byte, b'X' | b'^' | b'_') {
                // VTE consumes SOS, PM, and APC strings without a Perform callback.
                self.classifier.invalidated = true;
            }
            self.pending_escape = byte == 0x1b;
        }
        self.parser.advance(&mut self.classifier, bytes);
        self.classifier.invalidated
    }
}

impl Default for RowObserver {
    fn default() -> Self {
        Self {
            parser: vte::Parser::new(),
            classifier: RowClassifier {
                full_scroll_region: true,
                alternate_screen: false,
                rows: 0,
                invalidated: false,
                reset: false,
            },
            pending_escape: false,
        }
    }
}

impl vte::Perform for RowClassifier {
    fn print(&mut self, character: char) {
        if character == '\u{fffd}' || ('\u{80}'..'\u{a0}').contains(&character) {
            self.invalidated = true;
        }
        if self.alternate_screen || !self.full_scroll_region {
            self.invalidated = true;
        }
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            0x0a | 0x0b | 0x0c if self.alternate_screen || !self.full_scroll_region => {
                self.invalidated = true;
            }
            0x18 | 0x1a => self.invalidated = true,
            0x00..=0x1f => {}
            _ => self.invalidated = true,
        }
    }

    fn hook(&mut self, _: &vte::Params, _: &[u8], _: bool, _: char) {
        self.invalidated = true;
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _: bool) {
        // OSC 0/1/2 update terminal labels, not cells; keep row identity across title changes.
        if !matches!(params.first().copied(), Some(b"0" | b"1" | b"2")) {
            self.invalidated = true;
        }
    }

    fn csi_dispatch(
        &mut self,
        params: &vte::Params,
        intermediates: &[u8],
        ignore: bool,
        action: char,
    ) {
        if ignore {
            self.invalidated = true;
            // vt100 applies retained parameters even when VTE reports overflow.
            // In particular, an overflowing DECSTBM can make the active region partial.
            self.full_scroll_region = false;
            return;
        }
        if intermediates == b"?" {
            if !matches!(action, 'h' | 'l') {
                self.invalidated = true;
                return;
            }
            let mut found = false;
            for parameter in params.iter() {
                found = true;
                let mode = parameter.first().copied().unwrap_or(0);
                match mode {
                    47 | 1047 | 1049 => {
                        self.alternate_screen = action == 'h';
                        // vt100 keeps independent scroll margins for each screen. We do not
                        // mirror both, so require a new DECSTBM/reset/resize before trusting LF.
                        self.full_scroll_region = false;
                        self.invalidated = true;
                    }
                    1 | 5 | 6 | 7 | 12 | 25 | 1000 | 1002 | 1003 | 1004 | 1005
                    | 1006 | 1015 | 1016 | 1048 | 2004 | 2026 => {}
                    _ => self.invalidated = true,
                }
            }
            if !found {
                self.invalidated = true;
            }
            return;
        }
        if !intermediates.is_empty() {
            self.invalidated = true;
            self.full_scroll_region = false;
            return;
        }

        match action {
            'r' => {
                let mut params = params.iter();
                let top = params.next().and_then(|p| p.first().copied()).unwrap_or(0);
                let bottom = params.next().and_then(|p| p.first().copied()).unwrap_or(0);
                let top = if top == 0 { 1 } else { top };
                let bottom = if bottom == 0 { self.rows } else { bottom };
                self.full_scroll_region = top == 1 && bottom == self.rows;
                self.invalidated = true;
            }
            'J' | 'K' | 'S' | 'T' | 'L' | 'M' | '@' | 'P' | 'X' | 't' => {
                self.invalidated = true;
            }
            'h' | 'l' => {
                if params.iter().any(|param| {
                    !matches!(param.first().copied().unwrap_or(0), 4 | 20)
                }) {
                    self.invalidated = true;
                }
            }
            'm' | 'A' | 'B' | 'C' | 'D' | 'E' | 'F' | 'G' | 'H' | 'f' | 'd'
            | '`' | 'a' | 'c' | 'n' | 'q' | 's' | 'u' => {}
            _ => self.invalidated = true,
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        if ignore || !intermediates.is_empty() {
            self.invalidated = true;
        } else if byte == b'c' {
            self.invalidated = true;
            self.reset = true;
            self.full_scroll_region = true;
            self.alternate_screen = false;
        } else if !matches!(byte, b'7' | b'8' | b'=' | b'>') {
            self.invalidated = true;
        }
    }
}

#[derive(Default)]
struct TerminalReplies {
    pending: Vec<u8>,
    app_requests: Vec<Vec<u8>>,
    dropped_primary_rows: usize,
}

impl TerminalReplies {
    fn record_primary_eviction(&mut self, alternate_screen: bool) {
        if !alternate_screen {
            self.dropped_primary_rows = self.dropped_primary_rows.saturating_add(1);
        }
    }
}

impl vt100::Callbacks for TerminalReplies {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        command: char,
    ) {
        if i1.is_none() && i2.is_none() && command == 'n' && params == [&[6][..]] {
            let (row, col) = screen.cursor_position();
            write!(
                &mut self.pending,
                "\x1b[{};{}R",
                u32::from(row) + 1,
                u32::from(col) + 1
            )
            .expect("writing to a Vec cannot fail");
        }
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        if params.first().copied() == Some(&b"777"[..])
            && params.get(1).copied() == Some(&b"rmux-app"[..])
        {
            let mut payload = Vec::new();
            for (index, param) in params.iter().enumerate() {
                if index > 0 {
                    payload.push(b';');
                }
                payload.extend_from_slice(param);
            }
            self.app_requests.push(payload);
        }
    }

    fn on_scroll(&mut self, _contents: vt100::capture::RowContents<'_>, alternate_screen: bool) {
        self.record_primary_eviction(alternate_screen);
    }
}

#[derive(serde::Serialize)]
struct VimSnapshot {
    buffer: u64,
    mode: String,
    selection_mode: Option<String>,
    cursor_row: usize,
    cursor_col: u16,
    selection: Option<(usize, u16, usize, u16)>,
    selection_anchor: Option<(usize, u16)>,
    yank_selection: Option<(usize, u16, usize, u16)>,
    yank_mode: Option<String>,
    matches: Vec<Vec<(usize, u16)>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    match_generation: Option<u64>,
    active_match: Option<usize>,
    prompt: Option<String>,
    search: String,
    search_origin: Option<(usize, u16)>,
    prompt_direction: Option<String>,
    search_direction: Option<String>,
    app_control: bool,
    history_len: usize,
    scrollback: usize,
    count: usize,
    operator_pending: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    checkpoint_version: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    continuation_version: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    continuation_eligible: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_retained_history_start: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_retained_history_end: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    screen_start: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    screen_end: Option<usize>,
    operator_count_started: bool,
}

struct SessionState {
    clients: HashMap<u64, Client>,
    buffers: HashMap<u64, Buffer>,
    buffer_names: HashMap<u64, String>,
    order: Vec<u64>,
    layout: WindowLayout,
    history_offsets: HashMap<u64, usize>,
    next_buffer: u64,
    layout_command_owner: Option<u64>,
    state_revision: u64,
    state_event_pending: bool,
}
struct Session {
    name: String,
    cwd: PathBuf,
    state: Mutex<SessionState>,
    next_client: AtomicU64,
    shutdown: std::sync::atomic::AtomicBool,
    closing: AtomicBool,
    pending_input_changed: Condvar,
}

pub(crate) fn run_server(args: &[std::ffi::OsString]) -> io::Result<()> {
    let (name, socket_path, size, cwd, command) = parse_server_args(args)?;
    // Keep unreaped children as stable PID anchors, even when the caller
    // inherited SIGCHLD=SIG_IGN.
    let _child_reaping = ChildReapGuard::new()?;
    let paths = SessionPaths::new()?;
    if socket_path != paths.socket_path(&name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid session socket path",
        ));
    }

    let cwd = match cwd {
        Some(cwd) if cwd.is_absolute() => cwd,
        Some(cwd) => std::env::current_dir()?.join(cwd),
        None => std::env::current_dir()?,
    };
    let mut initial_process = InitialProcess::default();
    let (initial_buffer, reader) = match spawn_buffer_inner(
        command, &cwd, size, Some(&mut initial_process),
    ) {
        Ok(buffer) => buffer,
        Err(error) => return Err(failed_start(error, initial_process)),
    };
    // Leave failed-start PID records in place: a previous server can still
    // publish a replacement while the creator holds the name lock.
    let listener = (|| {
        let pid = std::process::id();
        let start_time = process_start_time(pid)?;
        paths.write_pid(&name, pid, start_time)?;

        let listener = UnixListener::bind(&socket_path)?;
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok::<_, io::Error>(listener)
    })();
    let listener = match listener {
        Ok(listener) => listener,
        Err(error) => {
            let error = failed_start(error, initial_process);
            // A socket at this path may have been replaced by another process.
            // Leave it for the next startup's stale-socket check.
            return Err(error);
        }
    };

    let session = Arc::new(Session {
        name: name.clone(),
        cwd,
        state: Mutex::new(SessionState {
            clients: HashMap::new(),
            buffers: HashMap::from([(1, initial_buffer)]),
            buffer_names: HashMap::from([(1, "1".to_owned())]),
            order: vec![1],
            layout: WindowLayout::new(1),
            history_offsets: HashMap::new(),
            next_buffer: 2,
            layout_command_owner: None,
            state_revision: 0,
            state_event_pending: false,
        }),
        next_client: AtomicU64::new(1),
        shutdown: std::sync::atomic::AtomicBool::new(false),
        closing: AtomicBool::new(false),
        pending_input_changed: Condvar::new(),
    });
    crate::debug_log(format_args!("server started session={name}"));
    spawn_output_reader(reader, Arc::clone(&session), 1);

    let mut last_app_prune = Instant::now();
    loop {
        expire_yank_flashes(&session);
        if session.shutdown.load(Ordering::Acquire) || reap_exited_buffers(&session)? {
            break;
        }
        if last_app_prune.elapsed() >= Duration::from_secs(1) {
            last_app_prune = Instant::now();
            prune_app_controls(&session);
        }

        match listener.accept() {
            Ok((stream, _)) => {
                let session = Arc::clone(&session);
                thread::spawn(move || {
                    if let Err(error) = handle_client(stream, session) {
                        crate::debug_log(format_args!("client handler error: {error}"));
                    }
                });
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    }


    {
        let mut state = lock_state(&session);
        for buffer in state.buffers.values_mut() {
            terminate_child(buffer.child.as_mut(), buffer.session_id);
        }
        state.buffers.clear();
        state.order.clear();
        close_clients(&mut state);
    }
    paths.remove_socket(&name);
    paths.remove_pid(&name);
    Ok(())
}

fn parse_server_args(
    args: &[OsString],
) -> io::Result<(String, PathBuf, PtySize, Option<PathBuf>, Vec<OsString>)> {
    if args.len() < 5 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid server arguments",
        ));
    }
    let name = args[0]
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid session name"))?
        .to_owned();
    let socket_path = PathBuf::from(&args[1]);
    let rows = parse_dimension(&args[2])?;
    let cols = parse_dimension(&args[3])?;
    let mut index = 4;
    let mut cwd = None;
    if args.get(index).is_some_and(|arg| arg == "--cwd") {
        cwd = Some(PathBuf::from(args.get(index + 1).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "missing working directory")
        })?));
        index += 2;
    }
    if args.get(index).is_none_or(|arg| arg != "--") || index + 1 >= args.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing terminal command",
        ));
    }
    Ok((
        name,
        socket_path,
        PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        },
        cwd,
        args[index + 1..].to_vec(),
    ))
}

fn parse_dimension(value: &std::ffi::OsStr) -> io::Result<u16> {
    value
        .to_str()
        .and_then(|value| value.parse().ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid terminal size"))
}

fn row_history_origin(alternate: bool, retained_history_rows: usize) -> u64 {
    if alternate {
        0
    } else {
        u64::try_from(retained_history_rows).unwrap_or(u64::MAX)
    }
}

fn update_row_identity(
    epoch: &mut u64,
    origin: &mut u64,
    cache: &mut Option<crate::row_state::RowFrame>,
    observer: &RowObserver,
    explicitly_invalidated: bool,
    alternate: bool,
    scrolled_rows: usize,
    retained_history_rows: usize,
) -> bool {
    let next_origin = if scrolled_rows == 0 {
        Some(*origin)
    } else {
        u64::try_from(scrolled_rows)
            .ok()
            .and_then(|rows| (*origin).checked_add(rows))
    };
    let invalidated = explicitly_invalidated
        || next_origin.is_none()
        || (scrolled_rows > 0 && (!observer.classifier.full_scroll_region || alternate));
    if invalidated {
        *epoch = (*epoch).saturating_add(1);
        *origin = row_history_origin(alternate, retained_history_rows);
        *cache = None;
    } else if let Some(next_origin) = next_origin {
        *origin = next_origin;
    }
    invalidated
}

pub(crate) struct ChildReapGuard(libc::sigaction);

impl ChildReapGuard {
    pub(crate) fn new() -> io::Result<Self> {
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = libc::SIG_DFL;
        unsafe { libc::sigemptyset(&mut action.sa_mask) };
        if unsafe { libc::sigaction(libc::SIGCHLD, &action, &mut previous) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(previous))
    }
}

impl Drop for ChildReapGuard {
    fn drop(&mut self) {
        unsafe { libc::sigaction(libc::SIGCHLD, &self.0, std::ptr::null_mut()) };
    }
}

#[derive(Default)]
struct InitialProcess {
    spawned: bool,
    pid: Option<u32>,
    start_time: Option<u64>,
    spawn: Option<InitialSpawn>,
}

#[derive(Clone, Copy)]
struct InitialSpawn {
    thread_id: u32,
    device: u64,
    inode: u64,
    rdev: u64,
}

fn report_startup(record: &str) {
    let _ = io::stdout().write_all(record.as_bytes());
}

fn failed_start(error: io::Error, initial: InitialProcess) -> io::Error {
    report_startup(&format!("E {}\n", error.to_string().replace('\n', " ")));
    // The creator owns startup cleanup while its pipe is open. If it has
    // disappeared, clean up here instead, without reaping the PTY child first.
    let _ = io::stdin().read(&mut [0]);
    let cleanup = if let Some(pid) = initial.pid {
        terminate_startup_session(
            pid, initial.start_time, std::process::id(),
            Instant::now() + Duration::from_secs(2),
        )
    } else if initial.spawned {
        Err(io::Error::other("initial PTY process identity is unavailable"))
    } else {
        Ok(())
    };
    match cleanup {
        Ok(()) => error,
        Err(cleanup) => io::Error::other(format!("{error}; startup cleanup failed: {cleanup}; session processes may remain")),
    }
}

fn spawn_buffer(
    command: Vec<OsString>,
    cwd: &Path,
    size: PtySize,
) -> io::Result<(Buffer, Box<dyn Read + Send>)> {
    spawn_buffer_inner(command, cwd, size, None)
}

fn spawn_buffer_inner(
    command: Vec<OsString>,
    cwd: &Path,
    size: PtySize,
    mut initial: Option<&mut InitialProcess>,
) -> io::Result<(Buffer, Box<dyn Read + Send>)> {
    let pair = native_pty_system()
        .openpty(size)
        .map_err(io::Error::other)?;
    let mut command_builder = CommandBuilder::from_argv(command);
    command_builder.cwd(cwd);
    if initial.is_some() {
        let thread_id = unsafe { libc::syscall(libc::SYS_gettid) } as u32;
        let children = format!("/proc/self/task/{thread_id}/children");
        if fs::read_to_string(children).is_ok_and(|children| children.trim().is_empty()) {
            if let Some(metadata) = pair.master.tty_name().and_then(|path| fs::metadata(path).ok()) {
                report_startup(&format!(
                    "S {thread_id} {} {} {}\n", metadata.dev(), metadata.ino(), metadata.rdev()
                ));
            }
        }
    }
    let child = pair
        .slave
        .spawn_command(command_builder)
        .map_err(io::Error::other)?;
    if let Some(initial) = initial.as_mut() {
        initial.spawned = true;
        report_startup("U\n");
        initial.pid = child.process_id();
        if let Some(pid) = initial.pid {
            report_startup(&format!("P {pid}\n"));
        }
    }
    drop(pair.slave);
    let master = pair.master;
    let session_id = child.process_id().map(|pid| pid as libc::pid_t);
    let child_identity = session_id.and_then(|pid| {
        process_start_time(pid as u32)
            .ok()
            .map(|start_time| crate::vim_control::ProcessIdentity {
                pid: pid as u32,
                start_time,
            })
    });
    if let (Some(initial), Some(identity)) = (initial, child_identity) {
        initial.start_time = Some(identity.start_time);
        report_startup(&format!("I {} {}\n", identity.pid, identity.start_time));
    }
    let writer = master.take_writer().map_err(io::Error::other)?;
    let reader = master.try_clone_reader().map_err(io::Error::other)?;
    let parser = vt100::Parser::new_with_callbacks(
        NonZeroU16::new(size.rows).unwrap_or(NonZeroU16::MIN),
        NonZeroU16::new(size.cols).unwrap_or(NonZeroU16::MIN),
        SCROLLBACK_LIMIT,
        TerminalReplies::default(),
    );
    Ok((
        Buffer {
            writer,
            master,
            parser,
            child,
            session_id,
            child_identity,
            vim: crate::vim::Vim::new(),
            yank_flash_deadline: None,
            app_control: crate::vim_control::AppControl::default(),
            last_vim_state: None,
            last_vim_continuation: None,
            last_match_table: Arc::from([]),
            last_v4_continuation: None,
            oversized_match_table: None,
            oversized_legacy_continuation: None,
            match_generation: 0,
            pending_input_owner: None,
            row_epoch: 1,
            row_cache: None,
            row_origin: 0,
            row_observer: RowObserver::default(),
        },
        reader,
    ))
}
fn spawn_output_reader(mut reader: Box<dyn Read + Send>, session: Arc<Session>, buffer_id: u64) {
    thread::spawn(move || {
        let mut output = [0u8; 16 * 1024];
        loop {
            match reader.read(&mut output) {
                Ok(0) => break,
                Ok(length) => {
                    let mut state = lock_state(&session);
                    if let Some(buffer) = state.buffers.get_mut(&buffer_id) {
                        let old_alternate = buffer.parser.screen().alternate_screen();
                        let old_history_len = buffer.parser.screen().scrollback_len();
                        let had_search_matches = !buffer.vim.search_matches().is_empty();
                        let rows = buffer.parser.screen().size().0.get();
                        buffer.row_observer.classifier.alternate_screen = old_alternate;
                        let observer_invalidated =
                            buffer.row_observer.observe(&output[..length], rows);
                        let ris = buffer.row_observer.classifier.reset;
                        buffer.parser.process(&output[..length]);
                        let history_len_changed =
                            buffer.parser.screen().scrollback_len() != old_history_len;
                        let dropped_rows =
                            std::mem::take(&mut buffer.parser.callbacks_mut().dropped_primary_rows);
                        let scrolled_rows = buffer
                            .parser
                            .screen()
                            .scrollback_len()
                            .saturating_sub(old_history_len)
                            .saturating_add(dropped_rows);
                        let alternate_changed =
                            buffer.parser.screen().alternate_screen() != old_alternate;
                        let row_invalidated = update_row_identity(
                            &mut buffer.row_epoch,
                            &mut buffer.row_origin,
                            &mut buffer.row_cache,
                            &buffer.row_observer,
                            observer_invalidated || ris || alternate_changed,
                            buffer.parser.screen().alternate_screen(),
                            scrolled_rows,
                            buffer.parser.screen().scrollback_len(),
                        );
                        let mut terminal_state_changed = row_invalidated;
                        {
                            let screen = buffer.parser.screen_mut();
                            let dropped_rows = if screen.alternate_screen() {
                                0
                            } else {
                                dropped_rows
                            };
                            terminal_state_changed |= alternate_changed || dropped_rows > 0;
                            buffer.vim.history_changed(
                                screen,
                                if ris { None } else { Some(dropped_rows) },
                                alternate_changed || ris,
                            );
                        }
                        let app_control_changed = process_app_requests(buffer);
                        if app_control_changed {
                            buffer.vim.cancel_pending_sequence();
                            buffer.pending_input_owner = None;
                            session.pending_input_changed.notify_all();
                        }
                        let replies = std::mem::take(&mut buffer.parser.callbacks_mut().pending);
                        if !replies.is_empty() && buffer.writer.write_all(&replies).is_err() {
                            break;
                        }
                        if state.layout.is_buffer_visible(buffer_id) {
                            let mut payload = Vec::with_capacity(8 + length);
                            payload.extend_from_slice(&buffer_id.to_be_bytes());
                            payload.extend_from_slice(&output[..length]);
                            broadcast(&mut state, Outgoing::BufferOutput(payload));
                            let collect_history =
                                state.clients.values().any(|client| client.history_rows);
                            let row_update = state
                                .buffers
                                .get_mut(&buffer_id)
                                .and_then(|buffer| {
                                    row_frame_bytes(buffer, buffer_id, false, collect_history)
                                });
                            if let Some((is_checkpoint, payloads, observed_history)) = row_update {
                                if let Some(payload) = observed_history {
                                    broadcast(&mut state, Outgoing::ObservedHistoryRows(payload));
                                }
                                for payload in payloads {
                                    broadcast(
                                        &mut state,
                                        if is_checkpoint {
                                            Outgoing::RowCheckpoint(payload)
                                        } else {
                                            Outgoing::RowUpdate(payload)
                                        },
                                    );
                                }
                            } else {
                                broadcast(
                                    &mut state,
                                    Outgoing::RowAttachError(
                                        b"authoritative row screen exceeds supported checkpoint size".to_vec(),
                                    ),
                                );
                            }
                            let history_offset =
                                state.history_offsets.get(&buffer_id).copied().unwrap_or(0);
                            let publish_metadata =
                                state.buffers.get(&buffer_id).is_some_and(|buffer| {
                                    should_publish_live_metadata(
                                        buffer.vim.mode(),
                                        buffer.app_control.is_enabled(),
                                        app_control_changed,
                                        terminal_state_changed,
                                        history_len_changed,
                                        had_search_matches,
                                        !buffer.vim.search_matches().is_empty(),
                                        buffer.vim.yank_flash().is_some(),
                                        history_offset,
                                    )
                                });
                            if publish_metadata {
                                send_vim_snapshot(&mut state, buffer_id);
                                let updated_history_offset =
                                    state.history_offsets.get(&buffer_id).copied().unwrap_or(0);
                                if history_offset != 0 || updated_history_offset != 0 {
                                    send_buffer_history_snapshots(&mut state, buffer_id);
                                }
                            }
                        } else if app_control_changed {
                            send_vim_snapshot(&mut state, buffer_id);
                        }
                        finish_state_event(&mut state);
                    } else {
                        break;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });
}

fn lock_state(session: &Session) -> std::sync::MutexGuard<'_, SessionState> {
    session
        .state
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

fn lock_control_state<'a>(
    session: &'a Session,
    peer: Option<&UnixStream>,
) -> Result<MutexGuard<'a, SessionState>, String> {
    let state = if peer.is_none() {
        lock_state(session)
    } else {
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            match session.state.try_lock() {
                Ok(state) => break state,
                Err(std::sync::TryLockError::Poisoned(poison)) => break poison.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    return Err("session layout is busy; request was not applied".into());
                }
            }
        }
    };
    if session.closing.load(Ordering::Acquire) || session.shutdown.load(Ordering::Acquire) {
        return Err("session is shutting down".into());
    }
    if peer.is_some_and(control_peer_closed) {
        return Err("control client disconnected; request was not applied".into());
    }
    Ok(state)
}
fn wait_for_pending_input<'a>(
    session: &'a Session,
    client_id: u64,
    mut state: MutexGuard<'a, SessionState>,
) -> MutexGuard<'a, SessionState> {
    loop {
        let blocked = active_buffer(&state)
            .and_then(|active| state.buffers.get(&active))
            .is_some_and(|buffer| {
                buffer
                    .pending_input_owner
                    .is_some_and(|owner| owner != client_id)
            });
        let blocked_by_command = state
            .layout_command_owner
            .is_some_and(|owner| owner != client_id);
        if !(blocked || blocked_by_command) || session.shutdown.load(Ordering::Acquire) {
            return state;
        }
        state = session
            .pending_input_changed
            .wait_timeout(state, Duration::from_millis(100))
            .unwrap_or_else(|poison| poison.into_inner())
            .0;
    }
}

fn update_pending_input_owner(buffer: &mut Buffer, client_id: u64) -> bool {
    let previous_owner = buffer.pending_input_owner;
    buffer.pending_input_owner = if buffer.app_control.is_enabled() {
        None
    } else if buffer.vim.has_pending_sequence() {
        Some(previous_owner.unwrap_or(client_id))
    } else {
        None
    };
    previous_owner.is_some() && buffer.pending_input_owner.is_none()
}
struct LayoutCommandGuard<'a> {
    session: &'a Session,
    client_id: u64,
}

impl Drop for LayoutCommandGuard<'_> {
    fn drop(&mut self) {
        let mut state = lock_state(self.session);
        if state.layout_command_owner == Some(self.client_id) {
            state.layout_command_owner = None;
            self.session.pending_input_changed.notify_all();
        }
    }
}

fn reserve_layout_command(session: &Session, client_id: u64) -> LayoutCommandGuard<'_> {
    let mut state = lock_state(session);
    loop {
        if session.closing.load(Ordering::Acquire) || session.shutdown.load(Ordering::Acquire) {
            break;
        }
        let pending_from_other_client = state.buffers.values().any(|buffer| {
            buffer
                .pending_input_owner
                .is_some_and(|owner| owner != client_id)
        });
        if state.layout_command_owner.is_none()
            && !pending_from_other_client
            && !session.shutdown.load(Ordering::Acquire)
        {
            let cancelled: Vec<_> = state
                .buffers
                .iter_mut()
                .filter_map(|(&buffer_id, buffer)| {
                    (buffer.pending_input_owner == Some(client_id)).then(|| {
                        buffer.vim.cancel_pending_sequence();
                        buffer.pending_input_owner = None;
                        buffer_id
                    })
                })
                .collect();
            for buffer_id in &cancelled {
                send_vim_snapshot(&mut state, *buffer_id);
            }
            finish_state_event(&mut state);
            state.layout_command_owner = Some(client_id);
            if !cancelled.is_empty() {
                session.pending_input_changed.notify_all();
            }
            break;
        }
        state = session
            .pending_input_changed
            .wait_timeout(state, Duration::from_millis(100))
            .unwrap_or_else(|poison| poison.into_inner())
            .0;
    }
    LayoutCommandGuard { session, client_id }
}

fn reserve_control_layout_command<'a>(
    session: &'a Session,
    peer: &UnixStream,
) -> Result<LayoutCommandGuard<'a>, String> {
    let mut state = lock_control_state(session, Some(peer))?;
    if state.layout_command_owner.is_some()
        || state.buffers.values().any(|buffer| buffer.pending_input_owner.is_some())
    {
        return Err("session layout is busy; request was not applied".into());
    }
    state.layout_command_owner = Some(0);
    Ok(LayoutCommandGuard { session, client_id: 0 })
}

fn is_layout_command(kind: u8) -> bool {
    matches!(
        kind,
        NEW_BUFFER
            | CLOSE_BUFFER
            | PREVIOUS_BUFFER
            | NEXT_BUFFER
            | SPLIT_VERTICAL
            | SPLIT_HORIZONTAL
            | CLOSE_WINDOW
            | FOCUS_WINDOW
            | MOVE_WINDOW
            | RESIZE_WINDOW
            | REORDER_BUFFER_LEFT
            | REORDER_BUFFER_RIGHT
            | RENAME_BUFFER
            | EQUALIZE_WINDOWS
    )
}
fn active_buffer(state: &SessionState) -> Option<u64> {
    state.layout.focused_buffer()
}
fn process_app_requests(buffer: &mut Buffer) -> bool {
    let was_enabled = buffer.app_control.is_enabled();
    let requests = std::mem::take(&mut buffer.parser.callbacks_mut().app_requests);
    for payload in requests {
        let Some(request) = crate::vim_control::parse_request(&payload) else {
            continue;
        };
        let Ok(start_time) = process_start_time(request.pid) else {
            continue;
        };
        let identity = crate::vim_control::ProcessIdentity {
            pid: request.pid,
            start_time,
        };
        if buffer_process_owns(buffer, identity) {
            buffer.app_control.apply(request, identity);
        }
    }
    let child_identity = buffer.child_identity;
    let session_id = buffer.session_id.map(|pid| pid as u32);
    buffer
        .app_control
        .prune_dead(|identity| process_is_owned(identity, child_identity, session_id));
    was_enabled != buffer.app_control.is_enabled()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProcessStat {
    state: char,
    parent_pid: u32,
    session_id: u32,
    start_time: u64,
}

impl ProcessStat {
    fn is_alive(self) -> bool {
        !matches!(self.state, 'Z' | 'X')
    }
}

fn process_stat(pid: u32) -> Option<ProcessStat> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_process_stat(&stat)
}

fn parse_process_stat(stat: &str) -> Option<ProcessStat> {
    let fields = stat
        .rsplit_once(") ")?
        .1
        .split_whitespace()
        .collect::<Vec<_>>();
    Some(ProcessStat {
        state: fields.first()?.chars().next()?,
        parent_pid: fields.get(1)?.parse().ok()?,
        session_id: fields.get(3)?.parse().ok()?,
        start_time: fields.get(19)?.parse().ok()?,
    })
}

fn process_is_owned(
    identity: crate::vim_control::ProcessIdentity,
    child_identity: Option<crate::vim_control::ProcessIdentity>,
    session_id: Option<u32>,
) -> bool {
    process_is_owned_with(identity, child_identity, session_id, process_stat)
}

fn process_is_owned_with(
    identity: crate::vim_control::ProcessIdentity,
    child_identity: Option<crate::vim_control::ProcessIdentity>,
    session_id: Option<u32>,
    mut get_stat: impl FnMut(u32) -> Option<ProcessStat>,
) -> bool {
    let Some(stat) = get_stat(identity.pid) else {
        return false;
    };
    if !stat.is_alive() || stat.start_time != identity.start_time {
        return false;
    }

    let Some(child) = child_identity else {
        return false;
    };
    if !get_stat(child.pid)
        .is_some_and(|stat| stat.is_alive() && stat.start_time == child.start_time)
    {
        return false;
    }
    if session_id == Some(stat.session_id) {
        return true;
    }

    let mut pid = identity.pid;
    let mut visited = HashSet::new();
    while pid != 0 && visited.insert(pid) {
        if pid == child.pid {
            return get_stat(pid).is_some_and(|stat| stat.start_time == child.start_time);
        }
        let Some(stat) = get_stat(pid) else {
            return false;
        };
        pid = stat.parent_pid;
    }
    false
}

fn buffer_process_owns(buffer: &Buffer, identity: crate::vim_control::ProcessIdentity) -> bool {
    process_is_owned(
        identity,
        buffer.child_identity,
        buffer.session_id.map(|pid| pid as u32),
    )
}

fn is_insert_passthrough(
    was_insert: bool,
    is_insert: bool,
    effects: &[crate::vim::Effect],
) -> bool {
    was_insert
        && is_insert
        && effects
            .iter()
            .all(|effect| matches!(effect, crate::vim::Effect::Forward(_)))
}
fn should_publish_live_metadata(
    mode: crate::vim::Mode,
    app_control_enabled: bool,
    app_control_changed: bool,
    terminal_state_changed: bool,
    history_len_changed: bool,
    had_search_matches: bool,
    has_search_matches: bool,
    has_yank_flash: bool,
    history_offset: usize,
) -> bool {
    app_control_changed
        || app_control_enabled
        || terminal_state_changed
        || history_len_changed
        || had_search_matches
        || has_search_matches
        || has_yank_flash
        || history_offset != 0
        || mode != crate::vim::Mode::Insert
}

fn flash_scrollback(flash: crate::vim::YankFlash, history_len: usize) -> usize {
    history_len.saturating_sub(flash.viewport_top)
}
fn vim_continuation_payload(buffer: &crate::vim::Vim, id: u64) -> Option<Vec<u8>> {
    vim_continuation_frame_payload(&buffer.continuation_ref(), id)
}

fn vim_continuation_v4_payload(
    buffer: &crate::vim::Vim,
    id: u64,
    generation: u64,
) -> Option<Vec<u8>> {
    vim_continuation_frame_payload(&buffer.continuation_v4_ref(generation), id)
}

fn vim_continuation_frame_payload(
    continuation: &impl serde::Serialize,
    id: u64,
) -> Option<Vec<u8>> {
    let mut writer = CappedVecWriter::new(MAX_FRAME);
    writer.write_all(&id.to_be_bytes()).ok()?;
    serde_json::to_writer(&mut writer, continuation).ok()?;
    Some(writer.into_inner())
}

struct CappedVecWriter {
    bytes: Vec<u8>,
    limit: usize,
}

impl CappedVecWriter {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(limit.min(4096)),
            limit,
        }
    }

    fn into_inner(self) -> Vec<u8> {
        self.bytes
    }
}

impl Write for CappedVecWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "continuation frame exceeds limit",
            ));
        }
        let needed = self.bytes.len() + bytes.len();
        if needed > self.bytes.capacity() {
            let capacity = self
                .bytes
                .capacity()
                .max(1)
                .saturating_mul(2)
                .max(needed)
                .min(self.limit);
            self.bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .map_err(|error| io::Error::new(io::ErrorKind::Other, error))?;
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn send_vim_continuation(state: &mut SessionState, id: u64) {
    if !state
        .clients
        .values()
        .any(|client| matches!(client.continuation_version, Some(3 | 4)))
    {
        return;
    }
    if state.clients.values().any(|client| client.continuation_version == Some(4)) {
        send_vim_snapshot(state, id);
        return;
    }
    let continuation = {
        let Some(buffer) = state.buffers.get(&id) else {
            return;
        };
        vim_continuation_payload(&buffer.vim, id)
    };
    let Some(payload) = continuation else {
        send_vim_snapshot(state, id);
        return;
    };
    {
        let Some(buffer) = state.buffers.get_mut(&id) else {
            return;
        };
        if buffer.last_vim_continuation.as_deref() == Some(payload.as_slice()) {
            return;
        }
        buffer.last_vim_continuation = Some(payload.clone());
    }
    broadcast(state, Outgoing::VimContinuation(payload));
}

fn serialize_vim_v4_payloads(
    id: u64,
    state: &[u8],
    continuation: &[u8],
    matches: &[Vec<(usize, u16)>],
    generation: &mut u64,
    last_matches: &mut Vec<Vec<(usize, u16)>>,
    force_table: bool,
) -> Option<(Vec<u8>, Vec<u8>, Option<Vec<u8>>)> {
    let changed = *generation == 0 || matches != last_matches;
    let send_table = changed || force_table;
    let current_generation = if changed {
        generation.checked_add(1)?
    } else {
        *generation
    };
    let table = if send_table {
        let mut table = id.to_be_bytes().to_vec();
        table.extend_from_slice(&current_generation.to_be_bytes());
        table.extend_from_slice(&serde_json::to_vec(matches).ok()?);
        if table.len() > MAX_FRAME {
            return None;
        }
        Some(table)
    } else {
        None
    };
    let state = replace_json_fields(
        state,
        &[("matches", b"[]".as_slice()), ("match_generation", &serde_json::to_vec(&current_generation).ok()?)],
    )?;

    let continuation_json = continuation.get(8..)?;
    let continuation_json = replace_json_fields(
        continuation_json,
        &[("matches", b"[]".as_slice()), ("match_generation", &serde_json::to_vec(&current_generation).ok()?)],
    )?;
    let mut continuation_v4 = id.to_be_bytes().to_vec();
    continuation_v4.extend_from_slice(&continuation_json);
    if state.len() > MAX_FRAME || continuation_v4.len() > MAX_FRAME {
        return None;
    }

    if changed {
        *generation = current_generation;
        last_matches.clear();
        last_matches.extend_from_slice(matches);
    }
    Some((state, continuation_v4, table))
}

fn replace_json_fields(input: &[u8], replacements: &[(&str, &[u8])]) -> Option<Vec<u8>> {
    let mut output = Vec::with_capacity(input.len());
    let mut field_count = 0usize;
    let mut cursor = 0;
    let mut found = vec![false; replacements.len()];
    let mut index = skip_json_ws(input, cursor);
    if input.get(index) != Some(&b'{') {
        return None;
    }
    index += 1;
    output.extend_from_slice(&input[..index]);
    cursor = index;
    loop {
        index = skip_json_ws(input, index);
        output.extend_from_slice(&input[cursor..index]);
        cursor = index;
        if input.get(index) == Some(&b'}') {
            output.extend_from_slice(&input[index..]);
            break;
        }
        if input.get(index) == Some(&b',') {
            output.push(b',');
            index += 1;
            cursor = index;
            index = skip_json_ws(input, index);
        }
        field_count += 1;
        let key_start = index;
        let key_end = scan_json_string(input, index)?;
        let key: String = serde_json::from_slice(&input[key_start..key_end]).ok()?;
        index = skip_json_ws(input, key_end);
        if input.get(index) != Some(&b':') {
            return None;
        }
        index = skip_json_ws(input, index + 1);
        let value_end = scan_json_value(input, index)?;
        if let Some((replacement_index, (_, replacement))) = replacements
            .iter()
            .enumerate()
            .find(|(_, (name, _))| *name == key)
        {
            output.extend_from_slice(&input[cursor..index]);
            output.extend_from_slice(replacement);
            found[replacement_index] = true;
        } else {
            output.extend_from_slice(&input[cursor..value_end]);
        }
        cursor = value_end;
        index = value_end;
        if input.get(index) == Some(&b'}') {
            output.extend_from_slice(&input[cursor..]);
            break;
        }
    }
    if found.iter().any(|was_found| !was_found) {
        let close = output.iter().rposition(|byte| *byte == b'}')?;
        let mut additions = Vec::new();
        for (replacement_index, (name, value)) in replacements.iter().enumerate() {
            if !found[replacement_index] {
                if field_count > 0 {
                    additions.push(b',');
                }
                additions.push(b'"');
                additions.extend_from_slice(name.as_bytes());
                additions.extend_from_slice(b"\":");
                additions.extend_from_slice(value);
                field_count += 1;
            }
        }
        output.splice(close..close, additions);
    }
    Some(output)
}

fn skip_json_ws(input: &[u8], mut index: usize) -> usize {
    while input.get(index).is_some_and(u8::is_ascii_whitespace) {
        index += 1;
    }
    index
}

fn scan_json_string(input: &[u8], start: usize) -> Option<usize> {
    if input.get(start) != Some(&b'"') {
        return None;
    }
    let mut index = start + 1;
    while let Some(&byte) = input.get(index) {
        match byte {
            b'"' => return Some(index + 1),
            b'\\' => index += 1,
            _ => {}
        }
        index += 1;
    }
    None
}

fn scan_json_value(input: &[u8], start: usize) -> Option<usize> {
    let mut index = start;
    let mut stack = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(&byte) = input.get(index) {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'[' | b'{' => stack.push(byte),
                b']' => {
                    if stack.pop()? != b'[' {
                        return None;
                    }
                    if stack.is_empty() {
                        return Some(index + 1);
                    }
                }
                b'}' if stack.is_empty() => return Some(index),
                b'}' => {
                    if stack.pop()? != b'{' {
                        return None;
                    }
                    if stack.is_empty() {
                        return Some(index + 1);
                    }
                }
                b',' if stack.is_empty() => return Some(index),
                _ => {}
            }
        }
        index += 1;
    }
    if stack.is_empty() && !in_string { Some(index) } else { None }
}

fn search_matches_equal(
    vim: &crate::vim::Vim,
    cached: &[Vec<crate::vim::Position>],
) -> bool {
    let matches = vim.search_matches();
    matches.len() == cached.len()
        && matches
            .iter()
            .zip(cached)
            .all(|(matched, previous)| matched == previous)
}

fn search_matches_changed(buffer: &Buffer) -> bool {
    let current = buffer.vim.search_matches();
    if buffer.match_generation == 0 {
        !buffer
            .oversized_match_table
            .as_deref()
            .is_some_and(|matches| current == matches)
    } else {
        !search_matches_equal(&buffer.vim, &buffer.last_match_table)
    }
}

fn full_match_table_matches(
    id: u64,
    generation: u64,
    matches: &[Vec<crate::vim::Position>],
) -> Option<Vec<u8>> {
    let mut bytes = id.to_be_bytes().to_vec();
    bytes.extend_from_slice(&generation.to_be_bytes());
    let mut writer = CappedVecWriter::new(MAX_FRAME - bytes.len());
    let mut serializer = serde_json::Serializer::new(&mut writer);
    let mut seq = serializer.serialize_seq(None).ok()?;
    for matched in matches {
        seq.serialize_element(&PositionTuples(matched)).ok()?;
    }
    seq.end().ok()?;
    bytes.extend_from_slice(&writer.into_inner());
    Some(bytes)
}

fn full_match_table(
    id: u64,
    generation: u64,
    vim: &crate::vim::Vim,
) -> Option<Vec<u8>> {
    full_match_table_matches(id, generation, vim.search_matches())
}


fn vim_v4_payloads(
    buffer: &mut Buffer,
    id: u64,
    state: &[u8],
    continuation: &[u8],
    force_table: bool,
    _legacy_source: bool,
) -> Option<(Vec<u8>, Vec<u8>, Option<Vec<u8>>)> {
    if _legacy_source {
        let matches: Vec<Vec<(usize, u16)>> = buffer
            .vim
            .search_matches()
            .iter()
            .map(|matched| {
                matched
                    .iter()
                    .map(|position| (position.row, position.col))
                    .collect()
            })
            .collect();
        let mut generation = buffer.match_generation;
        let mut cached = Vec::new();
        return serialize_vim_v4_payloads(
            id,
            state,
            continuation,
            &matches,
            &mut generation,
            &mut cached,
            force_table,
        );
    }
    let changed = search_matches_changed(buffer);
    if buffer
        .oversized_match_table
        .as_deref()
        .is_some_and(|matches| buffer.vim.search_matches() == matches)
    {
        return None;
    }
    let generation = if changed {
        buffer.match_generation.checked_add(1)?
    } else {
        buffer.match_generation
    };
    if state.len() > MAX_FRAME || continuation.len() > MAX_FRAME {
        return None;
    }
    let matches = buffer.vim.search_matches_arc();
    let table = if changed || force_table {
        match full_match_table_matches(id, generation, matches) {
            Some(table) => Some(table),
            None => {
                buffer.oversized_match_table = Some(Arc::clone(matches));
                return None;
            }
        }
    } else {
        None
    };
    if changed {
        buffer.last_match_table = Arc::clone(matches);
        buffer.match_generation = generation;
    }
    buffer.oversized_match_table = None;
    let state = state.to_vec();
    let continuation = continuation.to_vec();
    buffer.last_v4_continuation = Some(continuation.clone());
    Some((state, continuation, table))
}


fn vim_v4_checkpoint_payloads(
    buffer: &mut Buffer,
    id: u64,
    include_checkpoint: bool,
    force_table: bool,
) -> Option<(Vec<u8>, Vec<u8>, Option<Vec<u8>>)> {
    let generation = if search_matches_changed(buffer) {
        buffer.match_generation.checked_add(1)?
    } else {
        buffer.match_generation
    };
    let state = vim_snapshot_payload_with_matches(
        buffer,
        id,
        include_checkpoint,
        Some(4),
        false,
        Some(generation),
    )?;
    let continuation = vim_continuation_v4_payload(&buffer.vim, id, generation)?;
    vim_v4_payloads(buffer, id, &state, &continuation, force_table, false)
}

struct PositionTuples<'a>(&'a [crate::vim::Position]);

impl serde::Serialize for PositionTuples<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for position in self.0 {
            seq.serialize_element(&(position.row, position.col))?;
        }
        seq.end()
    }
}

fn legacy_continuation_payload(buffer: &mut Buffer, id: u64) -> Option<Vec<u8>> {
    let matches = Arc::clone(buffer.vim.search_matches_arc());
    let mut writer = CappedVecWriter::new(MAX_FRAME);
    if serde_json::to_writer(&mut writer, &buffer.vim.continuation_v4_ref(0)).is_err() {
        return vim_continuation_payload(&buffer.vim, id);
    }
    let scalar_signature = writer.into_inner();
    if buffer
        .oversized_legacy_continuation
        .as_ref()
        .is_some_and(|(cached_matches, signature)| {
            Arc::ptr_eq(cached_matches, &matches) && signature == &scalar_signature
        })
    {
        return None;
    }

    match vim_continuation_payload(&buffer.vim, id) {
        Some(payload) => {
            buffer.oversized_legacy_continuation = None;
            Some(payload)
        }
        None => {
            buffer.oversized_legacy_continuation = Some((matches, scalar_signature));
            None
        }
    }
}

fn send_vim_snapshot(state: &mut SessionState, id: u64) {
    let force_baseline = state
        .clients
        .values()
        .any(|client| !client.vim_baselines.contains(&id));
    let force_v4_table = state.clients.values().any(|client| {
        client.continuation_version == Some(4)
            && !client.continuation_baselines.contains(&id)
    });
    let want_continuation = state
        .clients
        .values()
        .any(|client| matches!(client.continuation_version, Some(3 | 4)));
    let want_v4 = state.clients.values().any(|client| client.continuation_version == Some(4));
    let want_legacy_continuation = state
        .clients
        .values()
        .any(|client| client.continuation_version == Some(3));
    let want_legacy = state.clients.values().any(|client| client.continuation_version != Some(4));
    let update = {
        let Some(buffer) = state.buffers.get_mut(&id) else {
            return;
        };
        let v4_matches_changed = want_v4 && search_matches_changed(buffer);
        let scalar_generation = if want_v4 {
            if search_matches_changed(buffer) {
                buffer.match_generation.checked_add(1)
            } else {
                Some(buffer.match_generation)
            }
        } else {
            None
        };
        let payload = if want_v4 && !want_legacy {
            if let Some(generation) = scalar_generation {
                vim_snapshot_payload_with_matches(
                    buffer,
                    id,
                    false,
                    None,
                    false,
                    Some(generation),
                )
            } else {
                vim_snapshot_payload(buffer, id, false, None)
            }
        } else {
            vim_snapshot_payload(buffer, id, false, None)
        };
        if !want_legacy_continuation {
            buffer.last_vim_continuation = None;
        }
        let continuation = if want_legacy_continuation {
            legacy_continuation_payload(buffer, id)
        } else {
            None
        };
        let scalar_v4_continuation = want_v4
            .then(|| scalar_generation.and_then(|generation| {
                vim_continuation_v4_payload(&buffer.vim, id, generation)
            }))
            .flatten();
        let scrollback = buffer.vim.yank_flash().map_or_else(
            || buffer.parser.screen().scrollback(),
            |flash| flash_scrollback(flash, buffer.parser.screen().scrollback_len()),
        );
        state.history_offsets.insert(id, scrollback);
        payload.and_then(|payload| {
            let continuation_unchanged = continuation.as_deref()
                == buffer.last_vim_continuation.as_deref();
            let scalar_v4_continuation_unchanged = scalar_v4_continuation.as_deref()
                == buffer.last_v4_continuation.as_deref();
            let (unchanged, cursor_delta) =
                retain_vim_snapshot(&mut buffer.last_vim_state, &payload, force_baseline);
            if unchanged
                && (!want_continuation || continuation_unchanged)
                && (!want_v4 || scalar_v4_continuation_unchanged)
                && !force_baseline
                && !force_v4_table
                && !v4_matches_changed
            {
                return None;
            }
            // A v3 client must observe a full state when its continuation is
            // unavailable so it drops stale prediction state and falls back.
            let delta = if (want_legacy_continuation && continuation.is_none())
                || (want_v4 && scalar_v4_continuation.is_none()) {
                buffer.last_vim_continuation = None;
                None
            } else {
                cursor_delta
            };
            // Full state invalidates the client's cached continuation. Keep the
            // pair atomic even when only state metadata changed.
            let continuation = continuation.filter(|bytes| {
                let changed = force_baseline
                    || force_v4_table
                    || buffer.last_vim_continuation.as_deref() != Some(bytes.as_slice());
                buffer.last_vim_continuation = Some(bytes.clone());
                include_vim_continuation(delta.is_some(), changed)
            });
            if want_v4 {
                let scalar_state = if want_legacy {
                    scalar_generation.and_then(|generation| {
                        vim_snapshot_payload_with_matches(
                            buffer,
                            id,
                            false,
                            None,
                            false,
                            Some(generation),
                        )
                    })
                } else {
                    Some(payload.clone())
                };
                if let (Some(scalar_state), Some(scalar_continuation)) =
                    (scalar_state, scalar_v4_continuation.as_deref())
                {
                    if let Some((state_v4, continuation_v4, table)) = vim_v4_payloads(
                        buffer,
                        id,
                        &scalar_state,
                        scalar_continuation,
                        force_v4_table,
                        false,
                    ) {
                        return Some(Outgoing::VimStateIncremental(
                            delta.clone(),
                            payload,
                            continuation.clone().unwrap_or_default(),
                            state_v4,
                            continuation_v4,
                            table,
                        ));
                    }
                }
                let fallback = vim_snapshot_payload(buffer, id, false, None)?;
                buffer.last_vim_state = Some(fallback.clone());
                buffer.last_v4_continuation = None;
                if continuation.is_none() {
                    buffer.last_vim_continuation = None;
                }
                if want_legacy {
                    return Some(Outgoing::VimStateIncremental(
                        None,
                        payload,
                        continuation.clone().unwrap_or_default(),
                        fallback,
                        Vec::new(),
                        None,
                    ));
                }
                return Some(Outgoing::VimState(fallback));
            }
            Some(select_vim_update(
                delta,
                payload,
                continuation,
                want_continuation,
            ))
        })
    };
    let v4_fallback = want_v4
        && match &update {
            Some(Outgoing::VimState(_)) => true,
            Some(Outgoing::VimStateIncremental(_, _, _, _, continuation, None)) => {
                continuation.is_empty()
            }
            _ => false,
        };
    if let Some(update) = update {
        let sent_v4_table = matches!(
            &update,
            Outgoing::VimStateIncremental(_, _, _, _, _, Some(_))
        );
        broadcast(state, update);
        for client in state.clients.values_mut() {
            client.vim_baselines.insert(id);
            if sent_v4_table && client.continuation_version == Some(4) {
                client.continuation_baselines.insert(id);
            } else if v4_fallback && client.continuation_version == Some(4) {
                client.continuation_baselines.remove(&id);
            }
        }
    }
}

fn retain_vim_snapshot(
    previous: &mut Option<Vec<u8>>,
    current: &[u8],
    force_baseline: bool,
) -> (bool, Option<Vec<u8>>) {
    let unchanged = previous.as_deref() == Some(current);
    let cursor_delta = (!force_baseline)
        .then(|| previous.as_deref())
        .flatten()
        .and_then(|previous| vim_cursor_delta(previous, current));
    *previous = Some(current.to_vec());
    (unchanged, cursor_delta)
}

fn include_vim_continuation(has_cursor_delta: bool, continuation_changed: bool) -> bool {
    !has_cursor_delta || continuation_changed
}

fn select_vim_update(
    cursor_delta: Option<Vec<u8>>,
    full_state: Vec<u8>,
    continuation: Option<Vec<u8>>,
    continuation_required: bool,
) -> Outgoing {
    let delta = if continuation_required && continuation.is_none() {
        None
    } else {
        cursor_delta
    };
    match (delta, continuation) {
        (Some(delta), Some(continuation)) => {
            Outgoing::VimCursorContinuation(delta, full_state, continuation)
        }
        (Some(delta), None) => Outgoing::VimCursor(delta, full_state),
        (None, Some(continuation)) => Outgoing::VimStateContinuation(full_state, continuation),
        (None, None) => Outgoing::VimState(full_state),
    }
}


fn vim_cursor_delta(previous: &[u8], current: &[u8]) -> Option<Vec<u8>> {
    let mut before: serde_json::Value = serde_json::from_slice(previous).ok()?;
    let mut after: serde_json::Value = serde_json::from_slice(current).ok()?;
    let buffer = after.get("buffer")?.as_u64()?;
    let row = after.get("cursor_row")?.as_u64()?;
    let col = u16::try_from(after.get("cursor_col")?.as_u64()?).ok()?;
    for view in [&mut before, &mut after] {
        let fields = view.as_object_mut()?;
        fields.remove("cursor_row");
        fields.remove("cursor_col");
    }
    if before != after {
        return None;
    }
    let mut payload = Vec::with_capacity(18);
    payload.extend_from_slice(&buffer.to_be_bytes());
    payload.extend_from_slice(&row.to_be_bytes());
    payload.extend_from_slice(&col.to_be_bytes());
    Some(payload)
}

fn initial_attach_requested(version: Option<u16>) -> bool {
    matches!(version, Some(1 | 2))
}

fn row_attach_requested(version: Option<u16>) -> bool {
    version == Some(2)
}

fn continuation_sequence_pending(
    has_pending_sequence: bool,
    count: Option<usize>,
    continuation_version: Option<u16>,
) -> bool {
    has_pending_sequence
        && !matches!(continuation_version, Some(3 | 4))
        && (continuation_version != Some(2) || count.is_none())
}

fn checkpoint_continuation_eligible(
    mode: &str,
    pending: bool,
    app_control: bool,
    has_selection: bool,
    search_text: &str,
    has_search_matches: bool,
    _scrollback: usize,
    continuation_version: Option<u16>,
) -> bool {
    let shared_continuation = matches!(continuation_version, Some(3 | 4));
    (matches!(mode, "insert" | "normal") && !has_selection
        || matches!(mode, "visual" | "visual-line" | "visual-block") && has_selection
        || shared_continuation && mode == "search")
        && !pending
        && !app_control
        && (shared_continuation || search_text.is_empty() && !has_search_matches)
}

fn vim_snapshot_payload(
    buffer: &mut Buffer,
    id: u64,
    include_checkpoint: bool,
    continuation_version: Option<u16>,
) -> Option<Vec<u8>> {
    vim_snapshot_payload_with_matches(buffer, id, include_checkpoint, continuation_version, true, None)
}

fn vim_snapshot_payload_with_matches(
    buffer: &mut Buffer,
    id: u64,
    include_checkpoint: bool,
    continuation_version: Option<u16>,
    include_matches: bool,
    match_generation: Option<u64>,
) -> Option<Vec<u8>> {
    let flash = buffer.vim.yank_flash();
    let (operator_pending, operator_count_started) = buffer
        .vim
        .operator_pending()
        .map_or((None, false), |(prefix, count_started)| {
            (Some(prefix.to_owned()), count_started)
        });
    let selection_anchor = buffer
        .vim
        .selection_anchor()
        .map(|anchor| (anchor.row, anchor.col));
    let screen = buffer.parser.screen_mut();
    let cursor = buffer.vim.cursor(screen);
    let selection = buffer.vim.selection(screen).map(|range| {
        (
            range.start.row,
            range.start.col,
            range.end.row,
            range.end.col,
        )
    });
    let history_len = screen.scrollback_len();
    let scrollback = flash.map_or(screen.scrollback(), |flash| {
        flash_scrollback(flash, history_len)
    });
    let (rows, _) = screen.size();
    let top = history_len.saturating_sub(scrollback);
    let bottom = top + usize::from(rows.get()) - 1;
    let matches = include_matches.then(|| visible_matches(&buffer.vim, top, bottom)).unwrap_or_default();
    let has_search_matches = !buffer.vim.search_matches().is_empty();
    let search_text = buffer.vim.search_text();
    let mode = vim_mode_name(buffer.vim.mode());
    let yank_selection = flash.map(|flash| {
        (
            flash.range.start.row,
            flash.range.start.col,
            flash.range.end.row,
            flash.range.end.col,
        )
    });
    let yank_mode = flash.map(|flash| {
        match flash.kind {
            crate::vim::VisualKind::Character => "visual",
            crate::vim::VisualKind::Line => "visual-line",
            crate::vim::VisualKind::Block => "visual-block",
        }
        .to_owned()
    });
    let count = buffer.vim.continuation_count().unwrap_or(0);
    serde_json::to_vec(&VimSnapshot {
        buffer: id,
        mode: mode.to_owned(),
        selection_mode: buffer.vim.selection_mode().map(|mode| mode.to_owned()),
        cursor_row: cursor.row,
        cursor_col: cursor.col,
        selection,
        selection_anchor,
        yank_selection,
        yank_mode,
        active_match: if include_matches {
            visible_active_match(&buffer.vim, top, bottom, cursor.row, cursor.col)
        } else {
            buffer.vim.search_matches().iter().position(|matched| {
                matched.first().is_some_and(|position| {
                    position.row == cursor.row && position.col == cursor.col
                })
            })
        },
        matches: if include_matches { matches } else { Vec::new() },
        match_generation: if include_matches { None } else { match_generation },
        prompt: (mode == "search").then(|| buffer.vim.prompt_text().to_owned()),
        search: search_text.to_owned(),
        search_origin: buffer
            .vim
            .search_origin()
            .map(|origin| (origin.row, origin.col)),
        prompt_direction: (mode == "search").then(|| {
            match buffer.vim.prompt_direction() {
                crate::vim::SearchDirection::Forward => "forward",
                crate::vim::SearchDirection::Backward => "backward",
            }
            .to_owned()
        }),
        search_direction: (!search_text.is_empty()).then(|| {
            match buffer.vim.search_direction() {
                crate::vim::SearchDirection::Forward => "forward",
                crate::vim::SearchDirection::Backward => "backward",
            }
            .to_owned()
        }),
        history_len,
        count,
        app_control: buffer.app_control.is_enabled(),
        scrollback,
        operator_pending,
        checkpoint_version: include_checkpoint.then_some(1),
        continuation_version: include_checkpoint
            .then_some(continuation_version)
            .flatten(),
        continuation_eligible: include_checkpoint.then(|| {
            checkpoint_continuation_eligible(
                mode,
                continuation_sequence_pending(
                    buffer.vim.has_pending_sequence(),
                    buffer.vim.continuation_count(),
                    continuation_version,
                ),
                buffer.app_control.is_enabled(),
                selection.is_some(),
                search_text,
                has_search_matches,
                scrollback,
                continuation_version,
            )
        }),
        server_retained_history_start: include_checkpoint.then_some(0),
        server_retained_history_end: include_checkpoint.then_some(history_len),
        screen_start: include_checkpoint.then_some(history_len),
        screen_end: include_checkpoint.then_some(history_len + usize::from(rows.get())),
        operator_count_started,
    })
    .ok()
}

fn vim_mode_name(mode: crate::vim::Mode) -> &'static str {
    match mode {
        crate::vim::Mode::Insert => "insert",
        crate::vim::Mode::Normal => "normal",
        crate::vim::Mode::Visual(crate::vim::VisualKind::Character) => "visual",
        crate::vim::Mode::Visual(crate::vim::VisualKind::Line) => "visual-line",
        crate::vim::Mode::Visual(crate::vim::VisualKind::Block) => "visual-block",
        crate::vim::Mode::Search => "search",
    }
}

fn visible_matches(vim: &crate::vim::Vim, top: usize, bottom: usize) -> Vec<Vec<(usize, u16)>> {
    const MAX_MATCH_POSITIONS: usize = 8192;
    let mut positions = 0;
    vim.search_matches()
        .iter()
        .filter_map(|matched| {
            if matched.is_empty() || matched.iter().any(|p| p.row < top || p.row > bottom) {
                return None;
            }
            if positions + matched.len() > MAX_MATCH_POSITIONS {
                return None;
            }
            positions += matched.len();
            Some(matched.iter().map(|p| (p.row, p.col)).collect())
        })
        .collect()
}
fn visible_active_match(
    vim: &crate::vim::Vim,
    top: usize,
    bottom: usize,
    row: usize,
    col: u16,
) -> Option<usize> {
    let mut positions = 0usize;
    let mut visible_index = 0usize;
    for matched in vim.search_matches() {
        if matched.is_empty() || matched.iter().any(|position| position.row < top || position.row > bottom) {
            continue;
        }
        if positions + matched.len() > 8192 {
            continue;
        }
        positions += matched.len();
        if matched.first().is_some_and(|position| position.row == row && position.col == col) {
            return Some(visible_index);
        }
        visible_index += 1;
    }
    None
}

fn expire_yank_flashes(session: &Session) {
    let now = Instant::now();
    let mut state = lock_state(session);
    let expired: Vec<_> = state
        .buffers
        .iter_mut()
        .filter_map(|(&id, buffer)| {
            (buffer
                .yank_flash_deadline
                .is_some_and(|deadline| deadline <= now))
            .then(|| {
                buffer.yank_flash_deadline = None;
                buffer.vim.clear_yank_flash();
                id
            })
        })
        .collect();
    for id in expired {
        send_vim_snapshot(&mut state, id);
        send_buffer_history_snapshots(&mut state, id);
    }
    finish_state_event(&mut state);
}

fn enqueue_yank(state: &mut SessionState, client_id: u64, bytes: Vec<u8>) {
    let Some(client) = state.clients.get_mut(&client_id) else {
        return;
    };
    if client.snapshot_only.load(Ordering::Acquire) {
        client.pending_yanks.push(bytes);
        return;
    }
    if let Err(TrySendError::Full(Outgoing::Yank(bytes))) =
        client.sender.try_send(Outgoing::Yank(bytes))
    {
        client.pending_yanks.push(bytes);
        client.snapshot_only.store(true, Ordering::Release);
        client.refresh_pending.store(true, Ordering::Release);
        let _ = client.sender.try_send(Outgoing::Refresh);
    }
}
fn flush_vim_pending(state: &mut SessionState, buffer_id: u64, client_id: u64) {
    let mut forwarded = Vec::new();
    let mut yanks = Vec::new();
    if let Some(buffer) = state.buffers.get_mut(&buffer_id) {
        for effect in buffer.vim.flush_pending(buffer.parser.screen_mut()) {
            match effect {
                crate::vim::Effect::Forward(bytes) => forwarded.extend(bytes),
                crate::vim::Effect::Yank(text) => yanks.push(text.into_bytes()),
                crate::vim::Effect::SearchPrompt(_) | crate::vim::Effect::SearchClosed => {}
            }
        }
        if !forwarded.is_empty() {
            let _ = buffer.writer.write_all(&forwarded);
            let _ = buffer.writer.flush();
        }
    }
    for bytes in yanks {
        enqueue_yank(state, client_id, bytes);
    }
    send_vim_snapshot(state, buffer_id);
    send_buffer_history_snapshots(state, buffer_id);
}
fn prune_app_controls(session: &Session) {
    let mut state = lock_state(session);
    let changed: Vec<_> = state
        .buffers
        .iter_mut()
        .filter_map(|(&id, buffer)| {
            let before = buffer.app_control.is_enabled();
            let child_identity = buffer.child_identity;
            let session_id = buffer.session_id.map(|pid| pid as u32);
            buffer
                .app_control
                .prune_dead(|identity| process_is_owned(identity, child_identity, session_id));
            let changed = before != buffer.app_control.is_enabled();
            if changed {
                buffer.vim.cancel_pending_sequence();
                buffer.pending_input_owner = None;
            }
            changed.then_some(id)
        })
        .collect();
    let app_control_changed = !changed.is_empty();
    for id in changed {
        send_vim_snapshot(&mut state, id);
    }
    if app_control_changed {
        session.pending_input_changed.notify_all();
        finish_state_event(&mut state);
    }
}

fn broadcast(state: &mut SessionState, message: Outgoing) {
    let revision = state.state_revision.checked_add(1).expect("state revision exhausted");
    state.state_event_pending = true;
    let mut disconnected = Vec::new();
    for (&id, client) in &state.clients {
        if client.snapshot_only.load(Ordering::Acquire) {
            if matches!(message, Outgoing::Close) {
                if let Err(TrySendError::Disconnected(_)) = client.sender.try_send(Outgoing::Close)
                {
                    disconnected.push(id);
                }
            } else if !client.refresh_pending.swap(true, Ordering::AcqRel) {
                match client.sender.try_send(Outgoing::Refresh) {
                    Ok(()) | Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Disconnected(_)) => disconnected.push(id),
                }
            }
            continue;
        }
        let marker_result = if client.state_sync {
            client.sender.try_send(Outgoing::Revision(revision))
        } else {
            Ok(())
        };
        let result = match marker_result {
            Err(error) => Err(error),
            Ok(()) => match &message {
                Outgoing::BufferSnapshot(bytes) if !client.row_attach => client
                    .sender
                    .try_send(Outgoing::BufferSnapshot(bytes.clone())),
                Outgoing::BufferOutput(bytes) if !client.row_attach => client
                    .sender
                    .try_send(Outgoing::BufferOutput(bytes.clone())),
                Outgoing::RowCheckpoint(bytes) if client.row_attach => client
                    .sender
                    .try_send(Outgoing::RowCheckpoint(bytes.clone())),
                Outgoing::RowUpdate(bytes) if client.row_attach => client
                    .sender
                    .try_send(Outgoing::RowUpdate(bytes.clone())),
                Outgoing::RowAttachError(bytes) if client.row_attach => client
                    .sender
                    .try_send(Outgoing::RowAttachError(bytes.clone())),
                Outgoing::ObservedHistoryRows(bytes) if client.history_rows => client
                    .sender
                    .try_send(Outgoing::ObservedHistoryRows(bytes.clone())),
                Outgoing::VimState(bytes) => {
                    client.sender.try_send(Outgoing::VimState(bytes.clone()))
                }
                Outgoing::VimCursor(delta, full) => {
                    if client.state_sync {
                        client.sender.try_send(Outgoing::VimCursor(
                            delta.clone(),
                            full.clone(),
                        ))
                    } else {
                        client.sender.try_send(Outgoing::VimState(full.clone()))
                    }
                }
                Outgoing::VimStateIncremental(delta, legacy_state, legacy_continuation, state_v4, continuation_v4, table) => {
                    let outgoing = if client.continuation_version == Some(4) {
                        if continuation_v4.is_empty() {
                            Outgoing::VimState(state_v4.clone())
                        } else {
                            Outgoing::VimStateIncremental(
                                delta.clone(),
                                Vec::new(),
                                Vec::new(),
                                state_v4.clone(),
                                continuation_v4.clone(),
                                table.clone(),
                            )
                        }
                    } else if client.continuation_version == Some(3) && legacy_continuation.is_empty() {
                        Outgoing::VimState(legacy_state.clone())
                    } else if client.continuation_version == Some(3) {
                        if let Some(delta) = delta.as_ref().filter(|_| client.state_sync) {
                            Outgoing::VimCursorContinuation(
                                delta.clone(),
                                legacy_state.clone(),
                                legacy_continuation.clone(),
                            )
                        } else {
                            Outgoing::VimStateContinuation(
                                legacy_state.clone(),
                                legacy_continuation.clone(),
                            )
                        }
                    } else if let Some(delta) = delta.as_ref().filter(|_| client.state_sync) {
                        Outgoing::VimCursor(delta.clone(), legacy_state.clone())
                    } else {
                        Outgoing::VimState(legacy_state.clone())
                    };
                    client.sender.try_send(outgoing)
                }
                Outgoing::VimStateContinuation(state_bytes, continuation)
                | Outgoing::VimCursorContinuation(_, state_bytes, continuation)
                    if matches!(client.continuation_version, Some(3 | 4)) =>
                {
                    let delta = match &message {
                        Outgoing::VimCursorContinuation(delta, _, _) if client.state_sync => {
                            Some(delta.clone())
                        }
                        _ => None,
                    };
                    if let Some(delta) = delta {
                        client.sender.try_send(Outgoing::VimCursorContinuation(
                            delta,
                            state_bytes.clone(),
                            continuation.clone(),
                        ))
                    } else {
                        client.sender.try_send(Outgoing::VimStateContinuation(
                            state_bytes.clone(),
                            continuation.clone(),
                        ))
                    }
                }
                Outgoing::VimStateContinuation(bytes, _) => {
                    client.sender.try_send(Outgoing::VimState(bytes.clone()))
                }
                Outgoing::VimCursorContinuation(delta, full, _) => {
                    if client.state_sync {
                        client.sender.try_send(Outgoing::VimCursor(
                            delta.clone(),
                            full.clone(),
                        ))
                    } else {
                        client.sender.try_send(Outgoing::VimState(full.clone()))
                    }
                }
                Outgoing::VimMatchTable(bytes) if client.continuation_version == Some(4) => client
                    .sender
                    .try_send(Outgoing::VimMatchTable(bytes.clone())),
                Outgoing::VimContinuation(bytes) if matches!(client.continuation_version, Some(3 | 4)) => {
                    client
                        .sender
                        .try_send(Outgoing::VimContinuation(bytes.clone()))
                }
                Outgoing::VimContinuation(_) => Ok(()),
                Outgoing::InitialCheckpoint(bytes) => client
                    .sender
                    .try_send(Outgoing::InitialCheckpoint(bytes.clone())),
                Outgoing::Yank(bytes) => client.sender.try_send(Outgoing::Yank(bytes.clone())),
                Outgoing::Layout(bytes) => client.sender.try_send(Outgoing::Layout(bytes.clone())),
                Outgoing::Refresh => client.sender.try_send(Outgoing::Refresh),
                Outgoing::HistorySnapshot(bytes) => client
                    .sender
                    .try_send(Outgoing::HistorySnapshot(bytes.clone())),
                Outgoing::InputAck(sequence, ack_revision, revisioned) => {
                    client.sender.try_send(Outgoing::InputAck(
                        *sequence,
                        *ack_revision,
                        *revisioned && client.state_sync,
                    ))
                }
                Outgoing::Revision(_)
                | Outgoing::CheckpointStart(_)
                | Outgoing::CheckpointEnd(_)
                | Outgoing::ResizeAck(_)
                | Outgoing::StateEventEnd(_, _)
                | Outgoing::BufferSnapshot(_)
                | Outgoing::BufferOutput(_)
                | Outgoing::RowCheckpoint(_)
                | Outgoing::RowUpdate(_)
                | Outgoing::RowAttachError(_)
                | Outgoing::HistoryRows(_)
                | Outgoing::ObservedHistoryRows(_)
                | Outgoing::VimMatchTable(_) => Ok(()),
                Outgoing::Close => client.sender.try_send(Outgoing::Close),
            },
        };
        if let Err(TrySendError::Full(_)) = result {
            client.snapshot_only.store(true, Ordering::Release);
            client.refresh_pending.store(false, Ordering::Release);
            let _ = client.sender.try_send(Outgoing::Refresh);
            crate::debug_log(format_args!("client switched to snapshot-only client={id}"));
        }
    }
    for id in disconnected {
        state.clients.remove(&id);
    }
}


fn finish_state_event(state: &mut SessionState) {
    finish_state_event_from(state, None);
}

fn finish_state_event_from(
    state: &mut SessionState,
    origin: Option<(u64, u64)>,
) -> bool {
    if !state.state_event_pending {
        return false;
    }
    state.state_revision = state.state_revision.checked_add(1).expect("state revision exhausted");
    state.state_event_pending = false;
    let revision = state.state_revision;
    for (&id, client) in &state.clients {
        if !client.state_sync {
            continue;
        }
        if origin.is_some_and(|(origin_id, _)| origin_id == id) {
            continue;
        }
        if let Err(TrySendError::Full(_)) = client
            .sender
            .try_send(Outgoing::StateEventEnd(revision, None))
        {
            client.snapshot_only.store(true, Ordering::Release);
            client.refresh_pending.store(true, Ordering::Release);
            let _ = client.sender.try_send(Outgoing::Refresh);
        }
    }
    true
}

fn acknowledge_input(
    state: &mut SessionState,
    id: u64,
    input_seq: u64,
    input_created_event: bool,
) {
    if let Some(client) = state.clients.get_mut(&id) {
        client.last_input_seq = Some(client.last_input_seq.unwrap_or(0).max(input_seq));
    } else {
        return;
    }
    let attributed_event = input_created_event
        && finish_state_event_from(state, Some((id, input_seq)));
    if !attributed_event {
        finish_state_event(state);
    }
    let revision = state.state_revision;
    let Some(client) = state.clients.get_mut(&id) else {
        return;
    };
    if client.state_sync && !attributed_event {
        match client.sender.try_send(Outgoing::Revision(revision)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                client.snapshot_only.store(true, Ordering::Release);
                client.refresh_pending.store(true, Ordering::Release);
                let _ = client.sender.try_send(Outgoing::Refresh);
                return;
            }
            Err(TrySendError::Disconnected(_)) => return,
        }
    }
    if let Err(error) = client.sender.try_send(Outgoing::InputAck(
        input_seq,
        revision,
        client.state_sync,
    )) {
        if matches!(error, TrySendError::Full(_)) {
            client.snapshot_only.store(true, Ordering::Release);
            client.refresh_pending.store(true, Ordering::Release);
            let _ = client.sender.try_send(Outgoing::Refresh);
        }
        return;
    }
    if client.state_sync {
        let sequence = (client.state_revision_version >= 4).then_some(input_seq);
        if let Err(TrySendError::Full(_)) = client
            .sender
            .try_send(Outgoing::StateEventEnd(revision, sequence))
        {
            client.snapshot_only.store(true, Ordering::Release);
            client.refresh_pending.store(true, Ordering::Release);
            let _ = client.sender.try_send(Outgoing::Refresh);
        }
    }
}

fn handle_client(stream: UnixStream, session: Arc<Session>) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let request = read_request(&mut reader)?;
    match request.op.as_str() {
        "ping" | "identity" => {
            write_response(&stream, &identity_response(&session.name))?;
        }
        "kill" => {
            write_response(&stream, &identity_response(&session.name))?;
            reader
                .get_ref()
                .set_read_timeout(Some(Duration::from_secs(1)))?;
            let mut closing = [0];
            let _ = reader.read(&mut closing);
            let _state = lock_state(&session);
            if !session.closing.load(Ordering::Acquire) {
                session.shutdown.store(true, Ordering::Release);
            }
        }
        "ctl" => {
            stream.set_write_timeout(Some(Duration::from_secs(2)))?;
            if request.name != session.name {
                write_response(&stream, &error_response("session name does not match"))?;
                return Ok(());
            }
            let action = request.action.as_deref().unwrap_or("");
            if action == "status" {
                let status = lock_control_state(&session, None).map(|state| {
                    crate::control::StatusSnapshot {
                        session: session.name.clone(),
                        attached_clients: state.clients.len(),
                        layout: state.layout.snapshot_data(&state.order, &state.buffer_names),
                    }
                });
                match status {
                    Ok(status) => write_response(&stream, &crate::control::ControlResponse {
                        ok: true, error: String::new(), status: Some(status), id: None,
                    })?,
                    Err(error) => write_control_result(&stream, Err(error))?,
                }
            } else {
                let result = match reserve_control_layout_command(&session, &stream) {
                    Ok(reservation) => {
                        let result = handle_control_mutation(&session, action, request.args, &stream);
                        drop(reservation);
                        result
                    }
                    Err(error) => Err(error),
                };
                let shutdown = result.as_ref().is_ok_and(|(_, last)| *last);
                let reply = write_control_result(&stream, result.map(|(id, _)| id));
                if shutdown {
                    let mut state = lock_state(&session);
                    close_clients(&mut state);
                    session.shutdown.store(true, Ordering::Release);
                    session.pending_input_changed.notify_all();
                }
                reply?;
            }
        }
        "attach" => {
            if request.name != session.name {
                write_response(&stream, &error_response("session name does not match"))?;
                return Ok(());
            }
            reader.get_ref().set_read_timeout(None)?;
            attach_client(stream, reader, session, request)?;
        }
        _ => write_response(&stream, &error_response("unknown request"))?,
    }
    Ok(())
}

fn control_peer_closed(stream: &UnixStream) -> bool {
    let mut fd = libc::pollfd { fd: stream.as_raw_fd(), events: 0, revents: 0 };
    (unsafe { libc::poll(&mut fd, 1, 0) > 0 })
        && fd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

fn handle_control_mutation(
    session: &Arc<Session>,
    action: &str,
    args: Option<serde_json::Value>,
    peer: &UnixStream,
) -> Result<(Option<u64>, bool), String> {
    if action == "close-buffer" {
        let args = parse_control_args(args, action)?;
        let mut state = lock_control_state(session, Some(peer))?;
        let last = close_control_buffers(&mut state, args)?;
        if last {
            session.closing.store(true, Ordering::Release);
        }
        return Ok((None, last));
    }
    let result = match action {
        "new-buffer" => parse_control_args(args, action)
            .and_then(|args| create_control_buffer(session, args, Some(peer))).map(Some),
        "show-buffer" => parse_control_args(args, action)
            .and_then(|args| show_control_buffer(session, args, Some(peer))).map(|()| None),
        "rename-buffer" => {
            let args: crate::control::RenameBufferArgs = parse_control_args(args, action)?;
            set_buffer_name(session, args.buffer, &args.name, Some(peer)).map(|()| None)
        }
        "move-buffer" => parse_control_args(args, action)
            .and_then(|args| move_control_buffer(session, args, Some(peer))).map(|()| None),
        "split-vertical" | "split-horizontal" => {
            let axis = if action == "split-vertical" { Axis::Vertical } else { Axis::Horizontal };
            parse_control_args(args, action)
                .and_then(|args| split_control_window(session, args, axis, Some(peer))).map(Some)
        }
        "focus-window" => {
            let args: crate::control::FocusWindowArgs = parse_control_args(args, action)?;
            focus_control_window(session, args.window, Some(peer)).map(|()| None)
        }
        "move-window" => parse_control_args(args, action)
            .and_then(|args| move_control_window(session, args, Some(peer))).map(|()| None),
        "resize-window" => parse_control_args(args, action)
            .and_then(|args| resize_control_window(session, args, Some(peer))).map(|()| None),
        "equalize-windows" => {
            if args.is_some() {
                return Err("equalize-windows accepts no arguments".into());
            }
            let mut state = lock_control_state(session, Some(peer))?;
            if state.layout.equalize() {
                resize_visible_buffers(&mut state);
                send_layout(&mut state);
                send_visible_buffer_snapshots(&mut state);
            }
            Ok(None)
        }
        "close-window" => parse_control_args(args, action)
            .and_then(|args| close_control_windows(session, args, Some(peer))).map(|()| None),
        _ => Err("unknown control action".into()),
    };
    result.map(|id| (id, false))
}

fn decode_sequenced_input(kind: u8, payload: Vec<u8>) -> io::Result<(u8, Vec<u8>, Option<u64>)> {
    let inner_kind = match kind {
        INPUT_SYNC => INPUT,
        VIM_KEY_SYNC => VIM_KEY,
        VIM_FLUSH_SYNC => VIM_FLUSH,
        _ => return Ok((kind, payload, None)),
    };
    if payload.len() < 8 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "short sequenced input frame",
        ));
    }
    let sequence = u64::from_be_bytes(payload[..8].try_into().unwrap());
    Ok((inner_kind, payload[8..].to_vec(), Some(sequence)))
}

fn negotiated_history_rows_version(version: Option<u16>) -> Option<u16> {
    version.filter(|version| *version == 2)
}
fn negotiated_continuation_version(
    requested: Option<u16>,
    state_revision: Option<u16>,
) -> Option<u16> {
    match (requested, state_revision) {
        (Some(2), _) => Some(2),
        (Some(3), Some(2 | 3 | 4)) => Some(3),
        (Some(4), Some(4)) => Some(4),
        _ => None,
    }
}

fn continuation_checkpoint_required(
    initial_attach_version: Option<u16>,
    continuation_version: Option<u16>,
    checkpointed: bool,
) -> bool {
    initial_attach_version.is_some()
        && matches!(continuation_version, Some(3 | 4))
        && !checkpointed
}

fn attach_client(
    stream: UnixStream,
    mut reader: BufReader<UnixStream>,
    session: Arc<Session>,
    request: Request,
) -> io::Result<()> {
    let rows = request.rows.max(1);
    let cols = request.cols.max(1);
    let id = session.next_client.fetch_add(1, Ordering::Relaxed);
    crate::debug_log(format_args!(
        "client attached session={} client={id} size={cols}x{rows}",
        session.name
    ));
    let (sender, receiver) = mpsc::sync_channel(64);
    let snapshot_only = Arc::new(AtomicBool::new(false));
    let refresh_pending = Arc::new(AtomicBool::new(false));
    let output_stream = stream.try_clone()?;
    let mut response = identity_response(&session.name);
    response.initial_attach_version = request.initial_attach_version.filter(|version| matches!(version, 1 | 2));
    response.state_revision_version = request
        .state_revision_version
        .filter(|version| matches!(version, 2 | 3 | 4));
    response.continuation_version =
        negotiated_continuation_version(request.continuation_version, response.state_revision_version);
    response.resize_ack_version = request.resize_ack_version.filter(|version| *version == 1);
    response.history_rows_version = negotiated_history_rows_version(request.history_rows_version);
    if session.closing.load(Ordering::Acquire) || session.shutdown.load(Ordering::Acquire) {
        return write_response(&stream, &error_response("session is shutting down"));
    }
    write_response(&stream, &response)?;

    {
        let mut state = lock_state(&session);
        if session.closing.load(Ordering::Acquire) || session.shutdown.load(Ordering::Acquire) {
            return Ok(());
        }
        state.clients.insert(
            id,
            Client {
                sender,
                stream: stream.try_clone()?,
                rows,
                cols,
                resize_step: request.resize_step.clamp(1, 50),
                initial_attach_version: request.initial_attach_version.filter(|version| matches!(version, 1 | 2)),
                continuation_version: response.continuation_version,
                row_attach: row_attach_requested(request.initial_attach_version),
                history_rows: negotiated_history_rows_version(request.history_rows_version).is_some(),
                state_revision_version: request.state_revision_version.unwrap_or(0),
                pending_checkpoint_id: None,
                state_sync: matches!(request.state_revision_version, Some(2 | 3 | 4)),
                resize_ack: request.resize_ack_version == Some(1),
                vim_baselines: HashSet::new(),
                continuation_baselines: HashSet::new(),
                snapshot_only: Arc::clone(&snapshot_only),
                refresh_pending: Arc::clone(&refresh_pending),
                last_input_seq: None,
                pending_yanks: Vec::new(),
                resize_sequence: 0,
            },
        );
        resize_visible_buffers(&mut state);
        send_layout_to_client(&mut state, id);
        send_visible_buffer_snapshots(&mut state);
        send_initial_checkpoints(&mut state, id);
    }
    let output_session = Arc::clone(&session);
    thread::spawn(move || {
        output_loop(
            output_stream,
            receiver,
            output_session,
            id,
            snapshot_only,
            refresh_pending,
        )
    });

    loop {
        let (kind, payload) = match read_frame(&mut reader) {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(error) => {
                crate::debug_log(format_args!("client read error client={id}: {error}"));
                break;
            }
        };
        let (kind, payload, input_seq) = match decode_sequenced_input(kind, payload) {
            Ok(decoded) => decoded,
            Err(_) => break,
        };
        let _layout_command = is_layout_command(kind).then(|| reserve_layout_command(&session, id));
        if session.closing.load(Ordering::Acquire) {
            let mut state = lock_state(&session);
            while !session.shutdown.load(Ordering::Acquire) {
                state = session.pending_input_changed.wait(state)
                    .unwrap_or_else(|poison| poison.into_inner());
            }
            break;
        }
        if session.shutdown.load(Ordering::Acquire) {
            break;
        }
        match kind {
            INPUT | VIM_KEY => {
                let mut state = wait_for_pending_input(&session, id, lock_state(&session));
                finish_state_event(&mut state);
                let mut released_pending_input = false;
                if let Some(active) = active_buffer(&state) {
                    let mut forwarded = Vec::new();
                    let mut yanks = Vec::new();
                    let mut publish_vim_state = true;
                    if let Some(buffer) = state.buffers.get_mut(&active) {
                        let had_yank_flash = buffer.vim.yank_flash().is_some();
                        buffer.vim.clear_yank_flash();
                        buffer.yank_flash_deadline = None;
                        if buffer.app_control.is_enabled() {
                            if kind == INPUT {
                                forwarded.extend_from_slice(&payload);
                            }
                        } else {
                            let was_insert = buffer.vim.mode() == crate::vim::Mode::Insert;
                            let effects = if kind == VIM_KEY {
                                if let Some(key) = crate::vim::wheel_key(&payload) {
                                    buffer.vim.handle_decoded_key(buffer.parser.screen_mut(), key)
                                } else {
                                    buffer.vim.handle_bytes(buffer.parser.screen_mut(), &payload)
                                }
                            } else {
                                buffer.vim.handle_bytes(buffer.parser.screen_mut(), &payload)
                            };
                            buffer.yank_flash_deadline = buffer
                                .vim
                                .yank_flash()
                                .map(|_| Instant::now() + YANK_FLASH_DURATION);
                            publish_vim_state = had_yank_flash
                                || !is_insert_passthrough(
                                    was_insert,
                                    buffer.vim.mode() == crate::vim::Mode::Insert,
                                    &effects,
                                );
                            for effect in effects {
                                match effect {
                                    crate::vim::Effect::Forward(bytes) => forwarded.extend(bytes),
                                    crate::vim::Effect::Yank(text) => yanks.push(text.into_bytes()),
                                    crate::vim::Effect::SearchPrompt(_)
                                    | crate::vim::Effect::SearchClosed => {}
                                }
                            }
                        }
                        if !forwarded.is_empty() {
                            if buffer.writer.write_all(&forwarded).is_err() {
                                break;
                            }
                            let _ = buffer.writer.flush();
                        }
                        released_pending_input |= update_pending_input_owner(buffer, id);
                    }
                    for bytes in yanks {
                        enqueue_yank(&mut state, id, bytes);
                    }
                    if publish_vim_state {
                        send_vim_snapshot(&mut state, active);
                        send_buffer_history_snapshots(&mut state, active);
                    } else {
                        send_vim_continuation(&mut state, active);
                    }
                }
                if released_pending_input {
                    session.pending_input_changed.notify_all();
                }
                if let Some(input_seq) = input_seq {
                    let input_created_event = state.state_event_pending;
                    acknowledge_input(&mut state, id, input_seq, input_created_event);
                } else {
                    finish_state_event(&mut state);
                }
            }
            VIM_FLUSH if payload.is_empty() => {
                let mut state = wait_for_pending_input(&session, id, lock_state(&session));
                finish_state_event(&mut state);
                let mut released_pending_input = false;
                if let Some(active) = active_buffer(&state) {
                    flush_vim_pending(&mut state, active, id);
                    if let Some(buffer) = state.buffers.get_mut(&active) {
                        released_pending_input = update_pending_input_owner(buffer, id);
                    }
                }
                if released_pending_input {
                    session.pending_input_changed.notify_all();
                }
                if let Some(input_seq) = input_seq {
                    let input_created_event = state.state_event_pending;
                    acknowledge_input(&mut state, id, input_seq, input_created_event);
                } else {
                    finish_state_event(&mut state);
                }
            }
            STATE_RESYNC if payload.is_empty() || payload.len() == 8 => {
                let mut state = lock_state(&session);
                if let Some(client) = state.clients.get_mut(&id)
                    && client.state_sync
                    && (payload.is_empty() || client.state_revision_version >= 3)
                {
                    if payload.len() == 8 {
                        client.pending_checkpoint_id =
                            Some(u64::from_be_bytes(payload.try_into().unwrap()));
                    }
                    client.snapshot_only.store(true, Ordering::Release);
                    client.refresh_pending.store(true, Ordering::Release);
                    let _ = client.sender.try_send(Outgoing::Refresh);
                }
            }
            RESIZE if payload.len() == 4 => {
                let mut state = lock_state(&session);
                let resize_ack_sequence = if let Some(client) = state.clients.get_mut(&id) {
                    client.rows = u16::from_be_bytes([payload[0], payload[1]]).max(1);
                    client.cols = u16::from_be_bytes([payload[2], payload[3]]).max(1);
                    client.resize_sequence = client.resize_sequence.saturating_add(1);
                    crate::debug_log(format_args!(
                        "client resize client={id} size={}x{}",
                        client.cols, client.rows
                    ));
                    client.resize_ack.then_some(client.resize_sequence)
                } else {
                    None
                };
                for buffer in state.buffers.values_mut() {
                    buffer.vim.clear_yank_flash();
                    buffer.yank_flash_deadline = None;
                }
                resize_visible_buffers(&mut state);
                send_visible_buffer_snapshots(&mut state);
                if let Some(sequence) = resize_ack_sequence {
                    if let Some(client) = state.clients.get(&id) {
                        if let Err(TrySendError::Full(_)) =
                            client.sender.try_send(Outgoing::ResizeAck(sequence))
                        {
                            client.snapshot_only.store(true, Ordering::Release);
                            client.refresh_pending.store(true, Ordering::Release);
                            let _ = client.sender.try_send(Outgoing::Refresh);
                        }
                    }
                }
            }
            HISTORY_VIEW if payload.len() == 12 => {
                let buffer = u64::from_be_bytes(payload[..8].try_into().unwrap());
                let offset = u32::from_be_bytes(payload[8..12].try_into().unwrap()) as usize;
                let mut state = lock_state(&session);
                if !state.clients.contains_key(&id) {
                    continue;
                }
                if let Some(buffer) = state.buffers.get_mut(&buffer) {
                    buffer.vim.clear_yank_flash();
                    buffer.yank_flash_deadline = None;
                }
                state.history_offsets.insert(buffer, offset);
                send_vim_snapshot(&mut state, buffer);
                state.history_offsets.insert(buffer, offset);
                send_buffer_history_snapshots(&mut state, buffer);
                finish_state_event(&mut state);
            }
            ROW_HISTORY_REQUEST if payload.len() == 36 => {
                let buffer_id = u64::from_be_bytes(payload[0..8].try_into().unwrap());
                let epoch = u64::from_be_bytes(payload[8..16].try_into().unwrap());
                let start = u64::from_be_bytes(payload[16..24].try_into().unwrap());
                let count = u32::from_be_bytes(payload[24..28].try_into().unwrap()) as usize;
                let request_id = u64::from_be_bytes(payload[28..36].try_into().unwrap());
                let mut state = lock_state(&session);
                let can_fetch = state
                    .clients
                    .get(&id)
                    .is_some_and(|client| client.history_rows);
                let mut rows = if can_fetch {
                    state.buffers.get_mut(&buffer_id).and_then(|buffer| {
                        history_row_range(buffer, buffer_id, epoch, start, count, request_id)
                    })
                } else {
                    None
                };
                if let (Some(rows), Some(client)) = (rows.as_mut(), state.clients.get(&id)) {
                    if let Some(payload) = crate::row_state::encode_history_rows(rows) {
                        if client.sender.try_send(Outgoing::HistoryRows(payload)).is_err() {
                            client.snapshot_only.store(true, Ordering::Release);
                            client.refresh_pending.store(true, Ordering::Release);
                            let _ = client.sender.try_send(Outgoing::Refresh);
                        }
                    }
                }
            }
            NEW_BUFFER if payload.is_empty() => create_buffer(&session),
            CLOSE_BUFFER if payload.is_empty() => close_active_buffer(&session),
            PREVIOUS_BUFFER if payload.is_empty() => switch_buffer(&session, false),
            NEXT_BUFFER if payload.is_empty() => switch_buffer(&session, true),
            SPLIT_VERTICAL if payload.is_empty() => split_focused(&session, Axis::Vertical),
            SPLIT_HORIZONTAL if payload.is_empty() => split_focused(&session, Axis::Horizontal),
            CLOSE_WINDOW if payload.is_empty() => close_focused_window(&session),
            FOCUS_WINDOW if payload.len() == 1 => focus_window(&session, payload[0]),
            MOVE_WINDOW if payload.len() == 1 => move_focused_window(&session, payload[0]),
            RESIZE_WINDOW if payload.len() == 1 => {
                let step = lock_state(&session)
                    .clients
                    .get(&id)
                    .map_or(5, |client| client.resize_step);
                resize_focused_window(&session, payload[0], step);
            }
            REORDER_BUFFER_LEFT if payload.is_empty() => reorder_buffer(&session, false),
            REORDER_BUFFER_RIGHT if payload.is_empty() => reorder_buffer(&session, true),
            EQUALIZE_WINDOWS if payload.is_empty() => equalize_windows(&session),
            RENAME_BUFFER => rename_buffer(&session, &payload),
            DETACH => break,
            _ => break,
        }
    }

    {
        crate::debug_log(format_args!(
            "client detach session={} client={id}",
            session.name
        ));
        let mut state = lock_state(&session);
        let released_buffers: Vec<_> = state
            .buffers
            .iter_mut()
            .filter_map(|(&buffer_id, buffer)| {
                (buffer.pending_input_owner == Some(id)).then(|| {
                    buffer.vim.cancel_pending_sequence();
                    buffer.pending_input_owner = None;
                    buffer_id
                })
            })
            .collect();
        if let Some(client) = state.clients.remove(&id) {
            let _ = client.stream.shutdown(std::net::Shutdown::Both);
        }
        resize_visible_buffers(&mut state);
        send_visible_buffer_snapshots(&mut state);
        for buffer_id in &released_buffers {
            send_vim_snapshot(&mut state, *buffer_id);
        }
        finish_state_event(&mut state);
        if !released_buffers.is_empty() {
            session.pending_input_changed.notify_all();
        }
    }
    Ok(())
}

fn parse_control_args<T: serde::de::DeserializeOwned>(
    args: Option<serde_json::Value>,
    action: &str,
) -> Result<T, String> {
    let args = args.ok_or_else(|| format!("missing {action} arguments"))?;
    serde_json::from_value(args)
        .map_err(|error| format!("invalid {action} arguments: {error}"))
}

fn write_control_result(stream: &UnixStream, result: Result<Option<u64>, String>) -> io::Result<()> {
    match result {
        Ok(id) => write_response(stream, &crate::control::ControlResponse {
            ok: true, error: String::new(), status: None, id,
        }),
        Err(error) => write_response(stream, &error_response(&error)),
    }
}

fn close_control_buffers(
    state: &mut SessionState,
    args: crate::control::CloseBufferArgs,
) -> Result<bool, String> {
    if args.buffers.is_empty() && args.names.is_empty() {
        return Err("close-buffer requires at least one buffer ID or name".into());
    }
    let mut closing = HashSet::new();
    for id in args.buffers {
        if !state.buffers.contains_key(&id) {
            return Err(format!("buffer does not exist: {id}"));
        }
        closing.insert(id);
    }
    for name in args.names {
        let matches: Vec<_> = state.order.iter().copied()
            .filter(|id| state.buffer_names.get(id) == Some(&name))
            .collect();
        match matches.as_slice() {
            [] => return Err(format!("buffer name does not exist: {name:?}")),
            [id] => { closing.insert(*id); }
            _ => {
                let ids = matches.iter().map(u64::to_string).collect::<Vec<_>>().join(", ");
                return Err(format!("buffer name {name:?} is ambiguous; matching IDs: {ids}"));
            }
        }
    }
    let last = closing.len() == state.order.len();
    if !last {
        let replacements: Vec<_> = state.order.iter().enumerate()
            .filter(|(_, id)| closing.contains(id))
            .map(|(index, id)| {
                let replacement = state.order[index + 1..].iter()
                    .chain(state.order[..index].iter())
                    .find(|candidate| !closing.contains(candidate))
                    .expect("at least one buffer must survive");
                (*id, *replacement)
            })
            .collect();
        for (old, new) in replacements {
            state.layout.replace_buffer(old, new);
        }
    }
    state.order.retain(|id| !closing.contains(id));
    for id in closing {
        if let Some(mut buffer) = state.buffers.remove(&id) {
            terminate_child(buffer.child.as_mut(), buffer.session_id);
        }
        state.history_offsets.remove(&id);
        state.buffer_names.remove(&id);
    }
    if !last {
        resize_visible_buffers(state);
        send_layout(state);
        send_visible_buffer_snapshots(state);
    }
    Ok(last)
}

fn layout_fits_clients(
    layout: &WindowLayout,
    order: &[u64],
    names: &HashMap<u64, String>,
) -> bool {
    let snapshot = layout.snapshot_data(order, names);
    let mut windows = 0_usize;
    let mut nodes = vec![&snapshot.tree];
    while let Some(node) = nodes.pop() {
        match node {
            WindowNode::Window { .. } => windows += 1,
            WindowNode::Split { first, second, .. } => {
                nodes.push(first);
                nodes.push(second);
            }
        }
    }
    let Ok(bytes) = serde_json::to_vec(&snapshot) else {
        return false;
    };
    // Reserve room for IDs and ratios to grow during mutations that do not add
    // windows, buffers, or names (for example showing a buffer in many windows).
    let numeric_headroom = (3 * windows + 2 * order.len() + 2) * 20;
    bytes.len().saturating_add(numeric_headroom) <= crate::client::CLIENT_MAX_FRAME_SIZE
        && crate::client::decode_layout(&bytes).is_ok()
}

fn layout_fits_new_buffer(
    state: &SessionState,
    id: u64,
    name: &str,
    window: Option<u64>,
) -> bool {
    let mut layout = state.layout.clone();
    if let Some(window) = window {
        if !layout.set_window_buffer(window, id) {
            return false;
        }
    }
    let mut order = state.order.clone();
    order.push(id);
    let mut names = state.buffer_names.clone();
    names.insert(id, name.to_owned());
    layout_fits_clients(&layout, &order, &names)
}

fn close_control_windows(
    session: &Session,
    args: crate::control::CloseWindowArgs,
    peer: Option<&UnixStream>,
) -> Result<(), String> {
    let mut state = lock_control_state(session, peer)?;
    state.layout.close_windows(&args.windows)?;
    resize_visible_buffers(&mut state);
    send_layout(&mut state);
    send_visible_buffer_snapshots(&mut state);
    Ok(())
}

fn resize_control_window(
    session: &Session,
    args: crate::control::ResizeWindowArgs,
    peer: Option<&UnixStream>,
) -> Result<(), String> {
    if !(1..=50).contains(&args.step) {
        return Err("resize-window step must be between 1 and 50".into());
    }
    let mut state = lock_control_state(session, peer)?;
    let window = args.window.unwrap_or_else(|| state.layout.focused_window());
    if state.layout.window_buffer(window).is_none() {
        return Err(format!("window does not exist: {window}"));
    }
    if !state.layout.resize_window(window, args.direction, args.step) {
        return Err(format!("window {window} has no movable divider in that direction"));
    }
    resize_visible_buffers(&mut state);
    send_layout(&mut state);
    send_visible_buffer_snapshots(&mut state);
    Ok(())
}

fn move_control_window(
    session: &Session,
    args: crate::control::MoveWindowArgs,
    peer: Option<&UnixStream>,
) -> Result<(), String> {
    let mut state = lock_control_state(session, peer)?;
    let window = args.window.unwrap_or_else(|| state.layout.focused_window());
    if state.layout.window_buffer(window).is_none() {
        return Err(format!("window does not exist: {window}"));
    }
    if !state.layout.move_window(window, args.direction) {
        return Err(format!("window {window} has no neighbor in that direction"));
    }
    resize_visible_buffers(&mut state);
    send_layout(&mut state);
    send_visible_buffer_snapshots(&mut state);
    Ok(())
}

fn focus_control_window(session: &Session, window: u64, peer: Option<&UnixStream>) -> Result<(), String> {
    let mut state = lock_control_state(session, peer)?;
    let changed = state.layout.focused_window() != window;
    if !state.layout.set_focused_window(window) {
        return Err(format!("window does not exist: {window}"));
    }
    if changed {
        send_layout(&mut state);
        finish_state_event(&mut state);
    }
    Ok(())
}

fn split_control_window(
    session: &Session,
    args: crate::control::SplitWindowArgs,
    axis: Axis,
    peer: Option<&UnixStream>,
) -> Result<u64, String> {
    let mut state = lock_control_state(session, peer)?;
    let window = args.window.unwrap_or_else(|| state.layout.focused_window());
    let current = state.layout.window_buffer(window)
        .ok_or_else(|| format!("window does not exist: {window}"))?;
    let buffer = args.buffer.unwrap_or(current);
    if !state.buffers.contains_key(&buffer) {
        return Err(format!("buffer does not exist: {buffer}"));
    }
    let mut layout = state.layout.clone();
    let id = layout.split_window(window, buffer, axis)
        .ok_or_else(|| "could not allocate a new window ID".to_owned())?;
    if !layout_fits_clients(&layout, &state.order, &state.buffer_names) {
        return Err("layout would exceed client limits".into());
    }
    state.layout = layout;
    resize_visible_buffers(&mut state);
    send_layout(&mut state);
    send_visible_buffer_snapshots(&mut state);
    Ok(id)
}

fn move_control_buffer(
    session: &Session,
    args: crate::control::MoveBufferArgs,
    peer: Option<&UnixStream>,
) -> Result<(), String> {
    let mut state = lock_control_state(session, peer)?;
    let index = state.order.iter().position(|id| *id == args.buffer)
        .ok_or_else(|| format!("buffer does not exist: {}", args.buffer))?;
    let last = state.order.len() - 1;
    let distance = usize::try_from(args.count).unwrap_or(usize::MAX);
    let destination = if args.count == 0 {
        if args.right { last } else { 0 }
    } else if args.right {
        index.saturating_add(distance).min(last)
    } else {
        index.saturating_sub(distance)
    };
    if index == destination {
        if args.count == 0 {
            return Ok(());
        }
        return Err(format!("buffer {} is already at that edge", args.buffer));
    }
    let buffer = state.order.remove(index);
    state.order.insert(destination, buffer);
    send_layout(&mut state);
    finish_state_event(&mut state);
    Ok(())
}

fn show_control_buffer(
    session: &Session,
    args: crate::control::ShowBufferArgs,
    peer: Option<&UnixStream>,
) -> Result<(), String> {
    let mut state = lock_control_state(session, peer)?;
    if !state.buffers.contains_key(&args.buffer) {
        return Err(format!("buffer does not exist: {}", args.buffer));
    }
    let window = args.window.unwrap_or_else(|| state.layout.focused_window());
    let current = state.layout.window_buffer(window)
        .ok_or_else(|| format!("window does not exist: {window}"))?;
    if current != args.buffer {
        state.layout.set_window_buffer(window, args.buffer);
        resize_visible_buffers(&mut state);
        send_layout(&mut state);
        send_visible_buffer_snapshots(&mut state);
    }
    Ok(())
}

fn create_control_buffer(
    session: &Arc<Session>,
    args: crate::control::NewBufferArgs,
    peer: Option<&UnixStream>,
) -> Result<u64, String> {
    if args.hidden && args.window.is_some() {
        return Err("--window and --hidden cannot be combined".into());
    }
    if args.name.as_ref().is_some_and(|name| name.chars().any(char::is_control)) {
        return Err("buffer name cannot contain control characters".into());
    }
    let cwd = args.cwd.map(|cwd| PathBuf::from(OsString::from_vec(cwd)))
        .map_or_else(|| session.cwd.clone(), |cwd| session.cwd.join(cwd));
    let metadata = fs::metadata(&cwd)
        .map_err(|error| format!("invalid working directory {}: {error}", cwd.display()))?;
    if !metadata.is_dir() {
        return Err(format!("working directory is not a directory: {}", cwd.display()));
    }
    let command = if args.command.is_empty() {
        vec![
            std::env::var_os("SHELL").unwrap_or_else(|| OsString::from("/bin/sh")),
            OsString::from("-i"),
        ]
    } else {
        args.command.into_iter().map(OsString::from_vec).collect()
    };
    let (window, size) = {
        let state = lock_control_state(session, peer)?;
        let window = args.window.unwrap_or_else(|| state.layout.focused_window());
        let buffer = state.layout.window_buffer(window)
            .ok_or_else(|| format!("window does not exist: {window}"))?;
        let window = (!args.hidden).then_some(window);
        let id = state.next_buffer;
        let name = args.name.as_deref().filter(|name| !name.is_empty())
            .map(str::to_owned).unwrap_or_else(|| id.to_string());
        if !layout_fits_new_buffer(&state, id, &name, window) {
            return Err("layout would exceed client limits".into());
        }
        let size = state.buffers.get(&buffer)
            .and_then(|buffer| buffer.master.get_size().ok())
            .unwrap_or(PtySize { rows: 24, cols: 80, pixel_width: 0, pixel_height: 0 });
        (window, size)
    };
    let (buffer, reader) = spawn_buffer(command, &cwd, size)
        .map_err(|error| format!("could not start buffer: {error}"))?;
    install_control_buffer(session, window, args.name.as_deref(), peer, buffer, reader)
}

fn install_control_buffer(
    session: &Arc<Session>,
    window: Option<u64>,
    name: Option<&str>,
    peer: Option<&UnixStream>,
    mut buffer: Buffer,
    reader: Box<dyn Read + Send>,
) -> Result<u64, String> {
    let admission = lock_control_state(session, peer).and_then(|state| {
        if window.is_some_and(|id| state.layout.window_buffer(id).is_none()) {
            return Err("target window disappeared".to_owned());
        }
        let id = state.next_buffer;
        let name = name.filter(|name| !name.is_empty())
            .map(str::to_owned).unwrap_or_else(|| id.to_string());
        if !layout_fits_new_buffer(&state, id, &name, window) {
            return Err("layout would exceed client limits".to_owned());
        }
        Ok((state, id, name))
    });
    let (mut state, id, name) = match admission {
        Ok(admission) => admission,
        Err(error) => {
            terminate_child(buffer.child.as_mut(), buffer.session_id);
            let reason = error.strip_suffix("; request was not applied").unwrap_or(&error);
            return Err(format!("buffer program started but the buffer could not be installed: {reason}"));
        }
    };
    state.next_buffer = id.wrapping_add(1).max(1);
    state.order.push(id);
    state.buffers.insert(id, buffer);
    state.buffer_names.insert(id, name);
    if let Some(window) = window {
        state.layout.set_window_buffer(window, id);
        resize_visible_buffers(&mut state);
    }
    send_layout(&mut state);
    if window.is_some() {
        send_visible_buffer_snapshots(&mut state);
    } else {
        finish_state_event(&mut state);
    }
    drop(state);
    spawn_output_reader(reader, Arc::clone(session), id);
    Ok(id)
}

fn create_buffer(session: &Arc<Session>) {
    let (id, size) = {
        let mut state = lock_state(session);
        let id = state.next_buffer;
        if !layout_fits_new_buffer(&state, id, &id.to_string(), Some(state.layout.focused_window())) {
            return;
        }
        state.next_buffer = id.wrapping_add(1).max(1);
        let size = active_buffer(&state)
            .and_then(|active| state.buffers.get(&active))
            .and_then(|buffer| buffer.master.get_size().ok())
            .unwrap_or(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            });
        (id, size)
    };
    let shell = std::env::var_os("SHELL").unwrap_or_else(|| OsString::from("/bin/sh"));
    let (mut buffer, reader) =
        match spawn_buffer(vec![shell, OsString::from("-i")], &session.cwd, size) {
            Ok(buffer) => buffer,
            Err(_) => return,
        };
    {
        let mut state = lock_state(session);
        if session.shutdown.load(Ordering::Acquire)
            || !layout_fits_new_buffer(&state, id, &id.to_string(), Some(state.layout.focused_window()))
        {
            terminate_child(buffer.child.as_mut(), buffer.session_id);
            return;
        }
        state.order.push(id);
        state.buffers.insert(id, buffer);
        state.buffer_names.insert(id, id.to_string());
        state.layout.set_focused_buffer(id);
        resize_visible_buffers(&mut state);
        send_layout(&mut state);
        send_visible_buffer_snapshots(&mut state);
    }
    spawn_output_reader(reader, Arc::clone(session), id);
}

fn close_active_buffer(session: &Session) {
    let mut state = lock_state(session);
    let Some(closing) = state.layout.focused_buffer() else {
        return;
    };
    let Some(index) = state.order.iter().position(|id| *id == closing) else {
        return;
    };
    if state.order.len() == 1 {
        if let Some(mut buffer) = state.buffers.remove(&closing) {
            terminate_child(buffer.child.as_mut(), buffer.session_id);
        }
        state.history_offsets.remove(&closing);
        state.order.clear();
        close_clients(&mut state);
        session.shutdown.store(true, Ordering::Release);
        return;
    }
    let replacement = state.order[(index + 1) % state.order.len()];
    state.order.remove(index);
    state.layout.replace_buffer(closing, replacement);
    if let Some(mut buffer) = state.buffers.remove(&closing) {
        terminate_child(buffer.child.as_mut(), buffer.session_id);
    }
    state.history_offsets.remove(&closing);
    state.buffer_names.remove(&closing);
    resize_visible_buffers(&mut state);
    send_layout(&mut state);
    send_visible_buffer_snapshots(&mut state);
}

fn switch_buffer(session: &Session, next: bool) {
    let mut state = lock_state(session);
    if state.order.len() < 2 {
        return;
    }
    let Some(active) = state.layout.focused_buffer() else {
        return;
    };
    let index = state.order.iter().position(|id| *id == active).unwrap_or(0);
    let new_index = if next {
        (index + 1) % state.order.len()
    } else {
        (index + state.order.len() - 1) % state.order.len()
    };
    let buffer = state.order[new_index];
    state.layout.set_focused_buffer(buffer);
    resize_visible_buffers(&mut state);
    send_layout(&mut state);
    send_visible_buffer_snapshots(&mut state);
}

fn reorder_buffer(session: &Session, right: bool) {
    let mut state = lock_state(session);
    let Some(active) = state.layout.focused_buffer() else {
        return;
    };
    let Some(index) = state.order.iter().position(|id| *id == active) else {
        return;
    };
    let destination = if right {
        index + 1
    } else {
        index.saturating_sub(1)
    };
    if destination >= state.order.len() || destination == index {
        return;
    }
    state.order.swap(index, destination);
    send_layout(&mut state);
    finish_state_event(&mut state);
}

fn split_focused(session: &Session, axis: Axis) {
    let mut state = lock_state(session);
    let mut layout = state.layout.clone();
    if layout.split_focused(axis) && layout_fits_clients(&layout, &state.order, &state.buffer_names) {
        state.layout = layout;
        resize_visible_buffers(&mut state);
        send_layout(&mut state);
        send_visible_buffer_snapshots(&mut state);
    }
}

fn close_focused_window(session: &Session) {
    let mut state = lock_state(session);
    if state.layout.close_focused_window() {
        resize_visible_buffers(&mut state);
        send_layout(&mut state);
        send_visible_buffer_snapshots(&mut state);
    }
}

fn focus_window(session: &Session, encoded_direction: u8) {
    let Some(direction) = Direction::from_byte(encoded_direction) else {
        return;
    };
    let mut state = lock_state(session);
    if state.layout.focus_direction(direction) {
        send_layout(&mut state);
        finish_state_event(&mut state);
    }
}

fn move_focused_window(session: &Session, encoded_direction: u8) {
    let Some(direction) = Direction::from_byte(encoded_direction) else {
        return;
    };
    let mut state = lock_state(session);
    if state.layout.move_focused_window(direction) {
        resize_visible_buffers(&mut state);
        send_layout(&mut state);
        send_visible_buffer_snapshots(&mut state);
    }
}

fn resize_focused_window(session: &Session, encoded_direction: u8, step: u8) {
    let Some(direction) = Direction::from_byte(encoded_direction) else {
        return;
    };
    let mut state = lock_state(session);
    if state.layout.resize_focused_window(direction, step) {
        resize_visible_buffers(&mut state);
        send_layout(&mut state);
        send_visible_buffer_snapshots(&mut state);
    }
}

fn equalize_windows(session: &Session) {
    let mut state = lock_state(session);
    if state.layout.equalize() {
        resize_visible_buffers(&mut state);
        send_layout(&mut state);
        send_visible_buffer_snapshots(&mut state);
    }
}

fn send_layout(state: &mut SessionState) {
    let snapshot = state.layout.snapshot(&state.order, &state.buffer_names);
    broadcast(state, Outgoing::Layout(snapshot));
}
fn send_layout_to_client(state: &mut SessionState, id: u64) {
    let snapshot = state.layout.snapshot(&state.order, &state.buffer_names);
    if let Some(client) = state.clients.get(&id) {
        if client.state_sync {
            let revision = state.state_revision;
            let _ = client.sender.try_send(Outgoing::Revision(revision));
            let _ = client.sender.try_send(Outgoing::Layout(snapshot));
            let _ = client.sender.try_send(Outgoing::StateEventEnd(revision, None));
        } else {
            let _ = client.sender.try_send(Outgoing::Layout(snapshot));
        }
    }
}
fn rename_buffer(session: &Session, payload: &[u8]) {
    if payload.len() < 8 {
        return;
    }
    let target = u64::from_be_bytes(payload[..8].try_into().expect("eight-byte buffer ID"));
    let Ok(name) = std::str::from_utf8(&payload[8..]) else {
        return;
    };
    let _ = set_buffer_name(session, target, name, None);
}

fn set_buffer_name(session: &Session, target: u64, name: &str, peer: Option<&UnixStream>) -> Result<(), String> {
    if name.chars().any(char::is_control) {
        return Err("buffer name cannot contain control characters".into());
    }
    let mut state = lock_control_state(session, peer)?;
    if !state.buffers.contains_key(&target) {
        return Err(format!("buffer does not exist: {target}"));
    }
    let name = if name.is_empty() {
        target.to_string()
    } else {
        name.to_owned()
    };
    let previous = state.buffer_names.insert(target, name);
    if !layout_fits_clients(&state.layout, &state.order, &state.buffer_names) {
        if let Some(previous) = previous {
            state.buffer_names.insert(target, previous);
        } else {
            state.buffer_names.remove(&target);
        }
        return Err("layout would exceed client limits".into());
    }
    send_layout(&mut state);
    finish_state_event(&mut state);
    Ok(())
}
fn extract_row_records(
    screen: &vt100::Screen,
    origin: u64,
) -> Option<Vec<crate::row_state::RowRecord>> {
    let (rows, cols) = screen.size();
    let cell_count = usize::from(rows.get()).checked_mul(usize::from(cols.get()))?;
    let mut encoded_upper_bound = cell_count
        .checked_mul(48)?
        .checked_add(usize::from(rows.get()).checked_mul(64)?)?;
    if encoded_upper_bound > crate::row_state::MAX_ROW_FRAME_BYTES {
        return None;
    }
    let mut records = Vec::with_capacity(usize::from(rows.get()));
    for row in 0..rows.get() {
        let mut cells = Vec::with_capacity(usize::from(cols.get()));
        for col in 0..cols.get() {
            let cell = screen.cell(row, col)?;
            let color = |color| match color {
                vt100::Color::Default => crate::row_state::ColorRecord::Default,
                vt100::Color::Idx(value) => crate::row_state::ColorRecord::Indexed(value),
                vt100::Color::Rgb(red, green, blue) => {
                    crate::row_state::ColorRecord::Rgb(red, green, blue)
                }
            };
            encoded_upper_bound = encoded_upper_bound
                .checked_add(cell.contents().len().checked_mul(6)?)?;
            if encoded_upper_bound > crate::row_state::MAX_ROW_FRAME_BYTES {
                return None;
            }
            cells.push(crate::row_state::CellRecord {
                contents: cell.contents().to_owned(),
                wide: cell.is_wide(),
                continuation: cell.is_wide_continuation(),
                foreground: color(cell.fgcolor()),
                background: color(cell.bgcolor()),
                bold: cell.bold(),
                dim: cell.dim(),
                italic: cell.italic(),
                underline: cell.underline(),
                inverse: cell.inverse(),
            });
        }
        records.push(crate::row_state::RowRecord {
            id: origin.checked_add(u64::from(row))?,
            index: row,
            wrapped: screen.row_wrapped(row),
            start_col: 0,
            cells,
        });
    }
    Some(records)
}
fn changed_row_frame(
    mut current: crate::row_state::RowFrame,
    previous: &crate::row_state::RowFrame,
) -> crate::row_state::RowFrame {
    current.checkpoint = false;
    let mut updates = Vec::new();
    for row in current.cells.drain(..) {
        let old = row
            .id
            .checked_sub(previous.origin)
            .and_then(|index| usize::try_from(index).ok())
            .and_then(|index| previous.cells.get(index))
            .filter(|old| old.id == row.id);
        let Some(old) = old else {
            // Newly exposed identities have no client-side row to inherit.
            updates.push(row);
            continue;
        };
        if old.cells.len() != row.cells.len() {
            updates.push(row);
            continue;
        }
        let before = updates.len();
        let mut col = 0;
        while col < row.cells.len() {
            if row.cells[col] == old.cells[col] {
                col += 1;
                continue;
            }
            let start = col;
            while col < row.cells.len() && row.cells[col] != old.cells[col] {
                col += 1;
            }
            updates.push(crate::row_state::RowRecord {
                id: row.id,
                index: row.index,
                wrapped: row.wrapped,
                start_col: start as u16,
                cells: row.cells[start..col].to_vec(),
            });
        }
        if updates.len() == before && old.wrapped != row.wrapped {
            updates.push(crate::row_state::RowRecord {
                id: row.id,
                index: row.index,
                wrapped: row.wrapped,
                start_col: 0,
                cells: Vec::new(),
            });
        }
    }
    current.cells = updates;
    current
}

pub(crate) fn encode_row_frame_parts(
    frame: crate::row_state::RowFrame,
) -> Option<Vec<Vec<u8>>> {
    use crate::row_state::{MAX_ROW_FRAME_BYTES, ROW_FRAME_PART_BYTES, RowFramePart};
    let bytes = crate::row_state::encode_row_frame(&frame)?;
    if bytes.len() > MAX_ROW_FRAME_BYTES {
        return None;
    }
    let count = bytes.len().div_ceil(ROW_FRAME_PART_BYTES).max(1);
    let parts = u32::try_from(count).ok()?;
    let mut payloads = Vec::with_capacity(count);
    for (part, chunk) in bytes.chunks(ROW_FRAME_PART_BYTES).enumerate() {
        let envelope = RowFramePart {
            buffer: frame.buffer,
            epoch: frame.epoch,
            part: u32::try_from(part).ok()?,
            parts,
            data: chunk.to_vec(),
        };
        let payload = envelope.encode();
        if payload.len() > MAX_FRAME {
            return None;
        }
        payloads.push(payload);
    }
    Some(payloads)
}
fn row_frame_from_screen(
    screen: &vt100::Screen,
    id: u64,
    epoch: u64,
    checkpoint: bool,
) -> Option<crate::row_state::RowFrame> {
    row_frame_with_origin(screen, id, epoch, 0, checkpoint)
}

fn row_frame_with_origin(
    screen: &vt100::Screen,
    id: u64,
    epoch: u64,
    origin: u64,
    checkpoint: bool,
) -> Option<crate::row_state::RowFrame> {
    let (rows, cols) = screen.size();
    let (cursor_row, cursor_col) = screen.cursor_position();
    Some(crate::row_state::RowFrame {
        buffer: id,
        epoch,
        origin,
        rows: rows.get(),
        cols: cols.get(),
        alternate: screen.alternate_screen(),
        cursor_row,
        cursor_col,
        cursor_visible: !screen.hide_cursor(),
        bracketed_paste: screen.bracketed_paste(),
        checkpoint,
        cells: extract_row_records(screen, origin)?,
    })
}

fn row_frame_bytes(
    buffer: &mut Buffer,
    id: u64,
    checkpoint: bool,
    collect_history: bool,
) -> Option<(bool, Vec<Vec<u8>>, Option<Vec<u8>>)> {
    let previous_origin = buffer.row_cache.as_ref().map(|frame| frame.origin);
    let screen = buffer.parser.screen_mut();
    let saved_scrollback = screen.scrollback();
    screen.set_scrollback(0);
    let (rows, cols) = screen.size();
    let alternate = screen.alternate_screen();
    let structural_change = buffer.row_cache.as_ref().is_some_and(|old| {
        old.rows != rows.get() || old.cols != cols.get() || old.alternate != alternate
    });
    if structural_change {
        buffer.row_epoch = buffer.row_epoch.saturating_add(1);
        buffer.row_origin = row_history_origin(alternate, screen.scrollback_len());
    }
    let checkpoint = checkpoint || structural_change || buffer.row_cache.is_none();
    let current = row_frame_with_origin(
        screen,
        id,
        buffer.row_epoch,
        buffer.row_origin,
        checkpoint,
    );
    screen.set_scrollback(saved_scrollback);
    let mut current = current?;
    let previous = buffer.row_cache.replace(current.clone());
    if !checkpoint {
        current = changed_row_frame(current, previous.as_ref()?);
    }
    let payloads = encode_row_frame_parts(current)?;
    let observed = if collect_history && !checkpoint && !alternate {
        previous_origin
            .filter(|origin| *origin < buffer.row_origin)
            .and_then(|start| {
                observed_history_payload(
                    buffer.parser.screen_mut(),
                    id,
                    buffer.row_epoch,
                    start,
                    buffer.row_origin,
                )
            })
    } else {
        None
    };
    Some((checkpoint, payloads, observed))
}
fn estimated_history_row_bytes(screen: &vt100::Screen, row: u16) -> Option<usize> {
    let cols = usize::from(screen.size().1.get());
    const CELL_JSON_BOUND: usize = 512;
    const CELL_CONTENT_ESCAPE_FACTOR: usize = 6;
    let mut bytes = 256usize;
    if cols > crate::row_state::MAX_HISTORY_RANGE_BYTES / CELL_JSON_BOUND {
        return None;
    }
    for col in 0..screen.size().1.get() {
        let cell = screen.cell(row, col)?;
        bytes = bytes.checked_add(CELL_JSON_BOUND)?;
        bytes =
            bytes.checked_add(cell.contents().len().checked_mul(CELL_CONTENT_ESCAPE_FACTOR)?)?;
        if bytes > crate::row_state::MAX_HISTORY_RANGE_BYTES {
            return None;
        }
    }
    Some(bytes)
}

fn extract_history_row(
    screen: &vt100::Screen,
    row: u16,
    id: u64,
    index: u16,
) -> Option<crate::row_state::RowRecord> {
    let cols = screen.size().1.get();
    let mut cells = Vec::with_capacity(usize::from(cols));
    for col in 0..cols {
        let cell = screen.cell(row, col)?;
        let color = |color| match color {
            vt100::Color::Default => crate::row_state::ColorRecord::Default,
            vt100::Color::Idx(value) => crate::row_state::ColorRecord::Indexed(value),
            vt100::Color::Rgb(red, green, blue) => {
                crate::row_state::ColorRecord::Rgb(red, green, blue)
            }
        };
        cells.push(crate::row_state::CellRecord {
            contents: cell.contents().to_owned(),
            wide: cell.is_wide(),
            continuation: cell.is_wide_continuation(),
            foreground: color(cell.fgcolor()),
            background: color(cell.bgcolor()),
            bold: cell.bold(),
            dim: cell.dim(),
            italic: cell.italic(),
            underline: cell.underline(),
            inverse: cell.inverse(),
        });
    }
    Some(crate::row_state::RowRecord {
        id,
        index,
        wrapped: screen.row_wrapped(row),
        start_col: 0,
        cells,
    })
}

fn observed_history_payload(
    screen: &mut vt100::Screen,
    id: u64,
    epoch: u64,
    start: u64,
    end: u64,
) -> Option<Vec<u8>> {
    let (_, cols) = screen.size();
    let mut observed = crate::row_state::ObservedHistoryRows {
        buffer: id,
        epoch,
        start,
        end,
        cols: cols.get(),
        rows: Vec::new(),
    };
    if start >= end || screen.alternate_screen() {
        return crate::row_state::encode_observed_history(&observed);
    }
    const HISTORY_ENCODE_BUDGET: usize = crate::row_state::MAX_HISTORY_RANGE_BYTES - 512;
    let available_start =
        end.saturating_sub(u64::try_from(screen.scrollback_len()).ok()?);
    let first = start
        .max(available_start)
        .max(end.saturating_sub(crate::row_state::MAX_HISTORY_RANGE_ROWS as u64));
    let saved_scrollback = screen.scrollback();
    let mut row_id = first;
    let mut estimated_bytes = 256usize;
    while row_id < end && observed.rows.len() < crate::row_state::MAX_HISTORY_RANGE_ROWS {
        let Ok(offset) = usize::try_from(end - row_id) else {
            break;
        };
        screen.set_scrollback(offset);
        let Some(row_bytes) = estimated_history_row_bytes(screen, 0) else {
            break;
        };
        let Some(next_bytes) = estimated_bytes.checked_add(row_bytes) else {
            break;
        };
        if next_bytes > HISTORY_ENCODE_BUDGET {
            break;
        }
        let index = observed.rows.len() as u16;
        let Some(row) = extract_history_row(screen, 0, row_id, index) else {
            break;
        };
        observed.rows.push(row);
        estimated_bytes = next_bytes;
        row_id = row_id.saturating_add(1);
    }
    screen.set_scrollback(saved_scrollback);
    crate::row_state::encode_observed_history(&observed)
}

fn history_row_range(
    buffer: &mut Buffer,
    id: u64,
    requested_epoch: u64,
    requested_start: u64,
    requested_count: usize,
    request_id: u64,
) -> Option<crate::row_state::HistoryRows> {
    history_row_range_from_screen(
        buffer.parser.screen_mut(),
        id,
        buffer.row_epoch,
        buffer.row_origin,
        requested_epoch,
        requested_start,
        requested_count,
        request_id,
    )
}

fn history_row_range_from_screen(
    screen: &mut vt100::Screen,
    id: u64,
    current_epoch: u64,
    current_origin: u64,
    requested_epoch: u64,
    requested_start: u64,
    requested_count: usize,
    request_id: u64,
) -> Option<crate::row_state::HistoryRows> {
    let (rows, cols) = screen.size();
    let available_start =
        current_origin.saturating_sub(u64::try_from(screen.scrollback_len()).ok()?);
    let mut result = crate::row_state::HistoryRows {
        buffer: id,
        request_id,
        epoch: current_epoch,
        start: requested_start,
        available_start,
        cols: cols.get(),
        rows: Vec::new(),
    };
    if requested_epoch != current_epoch
        || screen.alternate_screen()
        || requested_count == 0
        || requested_count > crate::row_state::MAX_HISTORY_RANGE_ROWS
        || requested_start >= current_origin
    {
        return Some(result);
    }
    let start = requested_start.max(available_start);
    let end = requested_start
        .checked_add(requested_count as u64)?
        .min(current_origin);
    if start >= end {
        return Some(result);
    }
    result.start = start;
    let fetch_count = usize::try_from(end - start).ok()?.min(usize::from(rows.get()));
    let scrollback = usize::try_from(current_origin - start).ok()?;
    let saved_scrollback = screen.scrollback();
    screen.set_scrollback(scrollback);
    let mut estimated_bytes = 0usize;
    for index in 0..fetch_count {
        let Ok(row_index) = u16::try_from(index) else {
            break;
        };
        let Some(row_bytes) = estimated_history_row_bytes(screen, row_index) else {
            break;
        };
        let Some(next_bytes) = estimated_bytes.checked_add(row_bytes) else {
            break;
        };
        if next_bytes > crate::row_state::MAX_HISTORY_RANGE_BYTES {
            break;
        }
        let row_id = start.saturating_add(index as u64);
        let Some(row) = extract_history_row(screen, row_index, row_id, row_index) else {
            break;
        };
        result.rows.push(row);
        estimated_bytes = next_bytes;
    }
    screen.set_scrollback(saved_scrollback);
    Some(result)
}
fn send_new_continuation_checkpoints(state: &mut SessionState, buffer_ids: &[u64]) {
    for &buffer_id in buffer_ids {
        let clients: Vec<_> = state
            .clients
            .iter()
            .filter_map(|(&client_id, client)| {
                continuation_checkpoint_required(
                    client.initial_attach_version,
                    client.continuation_version,
                    client.continuation_baselines.contains(&buffer_id),
                )
                .then_some((client_id, client.continuation_version))
            })
            .collect();
        if clients.is_empty() {
            continue;
        }
        let needs_v4 = clients.iter().any(|(_, version)| *version == Some(4));
        let payloads = state.buffers.get_mut(&buffer_id).map(|buffer| {
            let checkpoint = vim_snapshot_payload(buffer, buffer_id, true, Some(3));
            let continuation = vim_continuation_payload(&buffer.vim, buffer_id);
            let generation_before = buffer.match_generation;
            let v4 = needs_v4
                .then(|| vim_v4_checkpoint_payloads(buffer, buffer_id, true, true))
                .flatten()
                .map(|payloads| (payloads, buffer.match_generation != generation_before));
            (checkpoint, continuation, v4)
        });
        let Some((checkpoint, continuation, v4)) = payloads else {
            continue;
        };
        let generation_changed = v4.as_ref().is_some_and(|(_, changed)| *changed);
        let mut failed_table_deliveries = HashSet::new();
        if generation_changed {
            if let Some(((_, _, Some(table)), _)) = v4.as_ref() {
                for (&client_id, client) in &state.clients {
                    if client.continuation_version == Some(4)
                        && client.sender.try_send(Outgoing::VimMatchTable(table.clone())).is_err()
                    {
                        failed_table_deliveries.insert(client_id);
                        client.snapshot_only.store(true, Ordering::Release);
                        client.refresh_pending.store(true, Ordering::Release);
                        let _ = client.sender.try_send(Outgoing::Refresh);
                    }
                }
            }
        }
        for (client_id, version) in clients {
            let (checkpoint, continuation, needs_table) = if version == Some(4) {
                let Some(((checkpoint_v4, continuation_v4, table), _)) = v4.as_ref() else {
                    continue;
                };
                (checkpoint_v4, continuation_v4, !generation_changed && table.is_some())
            } else {
                let (Some(checkpoint), Some(continuation)) =
                    (checkpoint.as_ref(), continuation.as_ref())
                else {
                    continue;
                };
                (checkpoint, continuation, false)
            };
            let Some(client) = state.clients.get_mut(&client_id) else {
                continue;
            };
            if failed_table_deliveries.contains(&client_id) {
                continue;
            }
            let failed = (needs_table
                && v4.as_ref().and_then(|((_, _, table), _)| table.as_ref()).is_some_and(
                    |table| client.sender.try_send(Outgoing::VimMatchTable(table.clone())).is_err(),
                ))
                || client
                    .sender
                    .try_send(Outgoing::InitialCheckpoint(checkpoint.clone()))
                    .is_err()
                || client
                    .sender
                    .try_send(Outgoing::VimContinuation(continuation.clone()))
                    .is_err();
            if failed {
                client.snapshot_only.store(true, Ordering::Release);
                client.refresh_pending.store(true, Ordering::Release);
                let _ = client.sender.try_send(Outgoing::Refresh);
                continue;
            }
            client.continuation_baselines.insert(buffer_id);
        }
    }
}

fn send_visible_buffer_snapshots(state: &mut SessionState) {
    let snapshots: Vec<_> = state
        .layout
        .visible_buffer_ids()
        .into_iter()
        .filter_map(|id| {
            state.buffers.get_mut(&id).map(|buffer| {
                let screen = buffer.parser.screen_mut();
                let saved_scrollback = screen.scrollback();
                screen.set_scrollback(0);
                let (rows, cols) = screen.size();
                let mut contents = Vec::new();
                if screen.alternate_screen() {
                    contents.extend_from_slice(b"\x1b[?1049h");
                }
                contents.extend_from_slice(screen.contents_formatted().as_bytes());
                if screen.bracketed_paste() {
                    contents.extend_from_slice(b"\x1b[?2004h");
                }
                screen.set_scrollback(saved_scrollback);
                (id, rows.get(), cols.get(), contents, row_frame_bytes(buffer, id, true, false))
            })
        })
        .collect();

    for (id, rows, cols, contents, row_frame) in snapshots {
        let mut offset = 0;
        let mut first = true;
        loop {
            let end = (offset + MAX_FRAME - 12).min(contents.len());
            let mut payload = Vec::with_capacity(12 + end - offset);
            payload.extend_from_slice(&id.to_be_bytes());
            payload.extend_from_slice(&rows.to_be_bytes());
            payload.extend_from_slice(&cols.to_be_bytes());
            payload.extend_from_slice(&contents[offset..end]);
            let message = if first {
                Outgoing::BufferSnapshot(payload)
            } else {
                Outgoing::BufferOutput(payload)
            };
            broadcast(state, message);
            if end == contents.len() {
                break;
            }
            offset = end;
            first = false;
        }
        if let Some((_, payloads, _)) = row_frame {
            for payload in payloads {
                broadcast(state, Outgoing::RowCheckpoint(payload));
            }
        } else {
            broadcast(
                state,
                Outgoing::RowAttachError(
                    b"authoritative row screen exceeds supported checkpoint size".to_vec(),
                ),
            );
        }
    }
    let ids: Vec<_> = state.layout.visible_buffer_ids().into_iter().collect();
    send_new_continuation_checkpoints(state, &ids);
    for id in ids {
        send_vim_snapshot(state, id);
        send_buffer_history_snapshots(state, id);
    }
    finish_state_event(state);
}
fn send_initial_checkpoints(state: &mut SessionState, client_id: u64) {
    let Some(client) = state.clients.get(&client_id) else {
        return;
    };
    let initial_attach_version = client.initial_attach_version;
    let continuation_version = client.continuation_version;
    let state_sync = client.state_sync;
    if initial_attach_version.is_some() {
        let payloads: Vec<_> = state
            .layout
            .visible_buffer_ids()
            .into_iter()
            .filter_map(|id| {
                state.buffers.get_mut(&id).and_then(|buffer| {
                    if continuation_version == Some(4) {
                        if let Some((checkpoint, continuation, table)) =
                            vim_v4_checkpoint_payloads(buffer, id, true, true)
                        {
                            Some((id, checkpoint, Some(continuation), table))
                        } else {
                            vim_snapshot_payload(buffer, id, true, Some(4))
                                .map(|checkpoint| (id, checkpoint, None, None))
                        }
                    } else {
                        let checkpoint =
                            vim_snapshot_payload(buffer, id, true, continuation_version)?;
                        let continuation = matches!(continuation_version, Some(3))
                            .then(|| vim_continuation_payload(&buffer.vim, id))
                            .flatten();
                        Some((id, checkpoint, continuation, None))
                    }
                })
            })
            .collect();
        let revision = state.state_revision;
        let Some(client) = state.clients.get_mut(&client_id) else {
            return;
        };
        if state_sync {
            if let Err(TrySendError::Full(_)) =
                client.sender.try_send(Outgoing::Revision(revision))
            {
                client.snapshot_only.store(true, Ordering::Release);
                client.refresh_pending.store(true, Ordering::Release);
                let _ = client.sender.try_send(Outgoing::Refresh);
            }
        }
        for (buffer_id, payload, continuation, table) in payloads {
            if let Some(table) = table
                && client.sender.try_send(Outgoing::VimMatchTable(table)).is_err()
            {
                client.snapshot_only.store(true, Ordering::Release);
                client.refresh_pending.store(true, Ordering::Release);
                let _ = client.sender.try_send(Outgoing::Refresh);
                break;
            }
            if client
                .sender
                .try_send(Outgoing::InitialCheckpoint(payload))
                .is_err()
            {
                client.snapshot_only.store(true, Ordering::Release);
                client.refresh_pending.store(true, Ordering::Release);
                let _ = client.sender.try_send(Outgoing::Refresh);
                break;
            }
            if let Some(continuation) = continuation {
                if client
                    .sender
                    .try_send(Outgoing::VimContinuation(continuation))
                    .is_err()
                {
                    client.snapshot_only.store(true, Ordering::Release);
                    client.refresh_pending.store(true, Ordering::Release);
                    let _ = client.sender.try_send(Outgoing::Refresh);
                    break;
                }
                client.continuation_baselines.insert(buffer_id);
            }
        }
    }
    if state_sync {
        let revision = state.state_revision;
        if let Some(client) = state.clients.get(&client_id) {
            if let Err(TrySendError::Full(_)) =
                client.sender.try_send(Outgoing::CheckpointEnd(revision))
            {
                client.snapshot_only.store(true, Ordering::Release);
                client.refresh_pending.store(true, Ordering::Release);
                let _ = client.sender.try_send(Outgoing::Refresh);
            }
        }
    }
}

fn send_client_history_snapshots(state: &mut SessionState) {
    let mut seen = HashSet::new();
    let buffers: Vec<_> = state
        .layout
        .visible_buffer_ids()
        .into_iter()
        .filter(|buffer| seen.insert(*buffer) && state.history_offsets.contains_key(buffer))
        .collect();
    for buffer in buffers {
        send_buffer_history_snapshots(state, buffer);
    }
}

fn send_buffer_history_snapshots(state: &mut SessionState, buffer_id: u64) {
    let Some(&requested_offset) = state.history_offsets.get(&buffer_id) else {
        return;
    };
    let Some(chunks) = history_snapshot(state, buffer_id, requested_offset) else {
        return;
    };
    for payload in chunks {
        broadcast(state, Outgoing::HistorySnapshot(payload));
    }
}

fn resize_scrollback(
    old_scrollback: usize,
    old_top: usize,
    dropped_rows: usize,
    new_history_len: usize,
) -> usize {
    if old_scrollback == 0 {
        return 0;
    }
    new_history_len.saturating_sub(old_top.saturating_sub(dropped_rows))
}

fn resize_visible_buffers(state: &mut SessionState) {
    let mut sizes = HashMap::<u64, (u16, u16)>::new();
    for client in state.clients.values() {
        for window in state.layout.geometry(client.cols, client.rows).windows {
            let rows = window.rect.height.max(1);
            let cols = window.rect.width.max(1);
            let size = sizes.entry(window.buffer).or_insert((rows, cols));
            size.0 = size.0.min(rows);
            size.1 = size.1.min(cols);
        }
    }

    for (id, (rows, cols)) in sizes {
        let Some(buffer) = state.buffers.get_mut(&id) else {
            continue;
        };
        let pty_size = PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        };
        let pty_matches = buffer
            .master
            .get_size()
            .is_ok_and(|size| size.rows == rows && size.cols == cols);
        let (screen_rows, screen_cols) = buffer.parser.screen().size();
        let screen_matches = screen_rows.get() == rows && screen_cols.get() == cols;
        if pty_matches && screen_matches {
            continue;
        }
        if !pty_matches && buffer.master.resize(pty_size).is_err() {
            continue;
        }
        if !screen_matches {
            buffer.row_epoch = buffer.row_epoch.saturating_add(1);
            buffer.row_cache = None;
            buffer.row_observer.classifier.rows = rows;
            buffer.row_observer.classifier.full_scroll_region = true;
            let screen = buffer.parser.screen_mut();
            let old_scrollback = screen.scrollback();
            let old_top = screen.scrollback_len().saturating_sub(old_scrollback);
            let was_alternate = screen.alternate_screen();
            buffer.parser.set_size(
                NonZeroU16::new(rows).expect("pane rows are at least one"),
                NonZeroU16::new(cols).expect("pane columns are at least one"),
            );
            let dropped_rows =
                std::mem::take(&mut buffer.parser.callbacks_mut().dropped_primary_rows);
            let screen = buffer.parser.screen_mut();
            let dropped_rows = if screen.alternate_screen() {
                0
            } else {
                dropped_rows
            };
            let new_scrollback = resize_scrollback(
                old_scrollback,
                old_top,
                dropped_rows,
                screen.scrollback_len(),
            );
            screen.set_scrollback(new_scrollback);
            let alternate_changed = was_alternate != screen.alternate_screen();
            buffer
                .vim
                .history_changed(screen, Some(dropped_rows), alternate_changed);
            buffer.vim.resized(screen);
            let offset = screen.scrollback();
            buffer.row_origin =
                row_history_origin(screen.alternate_screen(), screen.scrollback_len());
            state.history_offsets.insert(id, offset);
        }
    }
}

fn reap_exited_buffers(session: &Session) -> io::Result<bool> {
    let mut state = lock_state(session);
    let mut exited = Vec::new();
    for (&id, buffer) in &mut state.buffers {
        if let Some(status) = buffer.child.try_wait().map_err(io::Error::other)? {
            crate::debug_log(format_args!(
                "buffer exited session={} buffer={id} status={status:?}",
                session.name
            ));
            exited.push(id);
        }
    }
    if exited.is_empty() {
        return Ok(false);
    }

    let old_order = state.order.clone();
    let exited_set: HashSet<_> = exited.iter().copied().collect();
    for id in &exited {
        if let Some(mut buffer) = state.buffers.remove(id) {
            terminate_child(buffer.child.as_mut(), buffer.session_id);
        }
        state.history_offsets.remove(id);
        state.buffer_names.remove(id);
    }
    state.order.retain(|id| !exited_set.contains(id));
    if state.order.is_empty() {
        close_clients(&mut state);
        session.shutdown.store(true, Ordering::Release);
        return Ok(true);
    }

    for id in exited {
        let Some(index) = old_order.iter().position(|old_id| *old_id == id) else {
            continue;
        };
        let replacement = (1..old_order.len())
            .map(|offset| old_order[(index + offset) % old_order.len()])
            .find(|candidate| !exited_set.contains(candidate));
        if let Some(replacement) = replacement {
            state.layout.replace_buffer(id, replacement);
        }
    }
    resize_visible_buffers(&mut state);
    send_layout(&mut state);
    send_visible_buffer_snapshots(&mut state);
    Ok(false)
}

fn output_loop(
    mut stream: UnixStream,
    receiver: mpsc::Receiver<Outgoing>,
    session: Arc<Session>,
    id: u64,
    snapshot_only: Arc<AtomicBool>,
    refresh_pending: Arc<AtomicBool>,
) {
    loop {
        let message = match receiver.recv() {
            Ok(message) => message,
            Err(_) => break,
        };
        if matches!(message, Outgoing::Close) {
            let _ = write_frame(&mut stream, CLOSE, &[]);
            break;
        }
        if snapshot_only.load(Ordering::Acquire) {
            let dequeued_yanks = match message {
                Outgoing::Yank(bytes) => vec![bytes],
                _ => Vec::new(),
            };
            if write_recovery_snapshot(
                &mut stream,
                &receiver,
                &session,
                id,
                &refresh_pending,
                dequeued_yanks,
            )
            .is_err()
            {
                break;
            }
            continue;
        }
        if write_message(&mut stream, message).is_err() {
            break;
        }
        if snapshot_only.load(Ordering::Acquire)
            && write_recovery_snapshot(
                &mut stream,
                &receiver,
                &session,
                id,
                &refresh_pending,
                Vec::new(),
            )
            .is_err()
        {
            break;
        }
    }
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

fn write_message(stream: &mut UnixStream, message: Outgoing) -> io::Result<()> {
    match message {
        Outgoing::BufferSnapshot(bytes) => write_frame(stream, BUFFER_SNAPSHOT, &bytes),
        Outgoing::BufferOutput(bytes) => write_frame(stream, BUFFER_OUTPUT, &bytes),
        Outgoing::RowCheckpoint(bytes) => write_frame(stream, ROW_CHECKPOINT, &bytes),
        Outgoing::HistoryRows(bytes) => write_frame(stream, ROW_HISTORY_RESPONSE, &bytes),
        Outgoing::RowUpdate(bytes) => write_frame(stream, ROW_UPDATE, &bytes),
        Outgoing::RowAttachError(bytes) => write_frame(stream, ROW_ATTACH_ERROR, &bytes),
        Outgoing::ObservedHistoryRows(bytes) => write_frame(stream, ROW_HISTORY_OBSERVED, &bytes),
        Outgoing::Yank(bytes) => write_frame(stream, YANK, &bytes),
        Outgoing::InputAck(sequence, revision, true) => {
            let mut payload = [0; 16];
            payload[..8].copy_from_slice(&sequence.to_be_bytes());
            payload[8..].copy_from_slice(&revision.to_be_bytes());
            write_frame(stream, INPUT_ACK, &payload)
        }
        Outgoing::InputAck(sequence, _, false) => write_frame(stream, INPUT_ACK, &sequence.to_be_bytes()),
        Outgoing::Layout(snapshot) => write_frame(stream, WINDOW_STATE, &snapshot),
        Outgoing::HistorySnapshot(bytes) => write_frame(stream, HISTORY_SNAPSHOT, &bytes),
        Outgoing::VimState(bytes) => write_frame(stream, VIM_STATE, &bytes),
        Outgoing::VimCursor(bytes, _) => write_frame(stream, VIM_CURSOR, &bytes),
        Outgoing::VimStateIncremental(_, _, _, state, continuation, table) => {
            if let Some(table) = table {
                write_frame(stream, VIM_MATCH_TABLE, &table)?;
            }
            write_frame(stream, VIM_STATE, &state)?;
            write_frame(stream, VIM_CONTINUATION, &continuation)
        }
        Outgoing::VimStateContinuation(bytes, continuation) => {
            write_frame(stream, VIM_STATE, &bytes)?;
            write_frame(stream, VIM_CONTINUATION, &continuation)
        }
        Outgoing::VimCursorContinuation(delta, _, continuation) => {
            write_frame(stream, VIM_CURSOR, &delta)?;
            write_frame(stream, VIM_CONTINUATION, &continuation)
        }
        Outgoing::VimMatchTable(bytes) => write_frame(stream, VIM_MATCH_TABLE, &bytes),
        Outgoing::VimContinuation(bytes) => write_frame(stream, VIM_CONTINUATION, &bytes),
        Outgoing::InitialCheckpoint(bytes) => write_frame(stream, INITIAL_CHECKPOINT, &bytes),
        Outgoing::Revision(revision) => {
            write_frame(stream, STATE_REVISION, &revision.to_be_bytes())
        }
        Outgoing::CheckpointStart(Some(id)) => {
            write_frame(stream, STATE_CHECKPOINT_START, &id.to_be_bytes())
        }
        Outgoing::CheckpointStart(None) => write_frame(stream, STATE_CHECKPOINT_START, &[]),
        Outgoing::CheckpointEnd(revision) => {
            write_frame(stream, STATE_CHECKPOINT_END, &revision.to_be_bytes())
        }
        Outgoing::ResizeAck(sequence) => write_frame(stream, RESIZE_ACK, &sequence.to_be_bytes()),
        Outgoing::StateEventEnd(revision, sequence) => {
            if let Some(sequence) = sequence {
                let mut payload = [0; 16];
                payload[..8].copy_from_slice(&revision.to_be_bytes());
                payload[8..].copy_from_slice(&sequence.to_be_bytes());
                write_frame(stream, STATE_EVENT_END, &payload)
            } else {
                write_frame(stream, STATE_EVENT_END, &revision.to_be_bytes())
            }
        }
        Outgoing::Refresh => Ok(()),
        Outgoing::Close => write_frame(stream, CLOSE, &[]),
    }
}

fn write_recovery_snapshot(
    stream: &mut UnixStream,
    receiver: &mpsc::Receiver<Outgoing>,
    session: &Session,
    id: u64,
    refresh_pending: &AtomicBool,
    mut dequeued_yanks: Vec<Vec<u8>>,
) -> io::Result<()> {
    loop {
        let snapshots = {
            let mut state = lock_state(session);
            while session.closing.load(Ordering::Acquire)
                && !session.shutdown.load(Ordering::Acquire)
            {
                state = session.pending_input_changed.wait(state)
                    .unwrap_or_else(|poison| poison.into_inner());
            }
            if session.closing.load(Ordering::Acquire) {
                return Ok(());
            }
            let mut queued_yanks = Vec::new();
            let mut closed = false;
            loop {
                match receiver.try_recv() {
                    Ok(Outgoing::Yank(bytes)) => queued_yanks.push(bytes),
                    Ok(Outgoing::Close) => {
                        closed = true;
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            if closed {
                return write_frame(stream, CLOSE, &[]);
            }
            prepend_queued_yanks(
                &mut state,
                id,
                std::mem::take(&mut dequeued_yanks),
                queued_yanks,
            );
            refresh_pending.store(false, Ordering::Release);
            recovery_snapshot(&mut state, id)
        };
        for message in snapshots {
            write_message(stream, message)?;
        }

        match receiver.try_recv() {
            Ok(Outgoing::Yank(bytes)) => {
                dequeued_yanks.push(bytes);
                refresh_pending.store(false, Ordering::Release);
            }
            Ok(Outgoing::Close) => return write_frame(stream, CLOSE, &[]),
            Ok(_) => {
                refresh_pending.store(false, Ordering::Release);
            }
            Err(mpsc::TryRecvError::Empty) => {
                let state = lock_state(session);
                if refresh_pending.load(Ordering::Acquire) {
                    continue;
                }
                match receiver.try_recv() {
                    Ok(Outgoing::Yank(bytes)) => dequeued_yanks.push(bytes),
                    Ok(Outgoing::Close) => return write_frame(stream, CLOSE, &[]),
                    Ok(_) => {}
                    Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                    Err(mpsc::TryRecvError::Empty) => {
                        if let Some(client) = state.clients.get(&id) {
                            client.snapshot_only.store(false, Ordering::Release);
                        }
                        return Ok(());
                    }
                }
                refresh_pending.store(false, Ordering::Release);
            }
            Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
        }
        if !lock_state(session).clients.contains_key(&id) {
            return Ok(());
        }
    }
}

fn prepend_queued_yanks(
    state: &mut SessionState,
    client_id: u64,
    mut dequeued_yanks: Vec<Vec<u8>>,
    mut queued_yanks: Vec<Vec<u8>>,
) {
    dequeued_yanks.append(&mut queued_yanks);
    if let Some(client) = state.clients.get_mut(&client_id) {
        dequeued_yanks.append(&mut client.pending_yanks);
        client.pending_yanks = dequeued_yanks;
    }
}

fn recovery_snapshot(state: &mut SessionState, client_id: u64) -> Vec<Outgoing> {
    let revision = state.state_revision;
    let state_sync = state
        .clients
        .get(&client_id)
        .is_some_and(|client| client.state_sync);
    let mut messages = Vec::new();
    if state_sync {
        let checkpoint_id = state
            .clients
            .get_mut(&client_id)
            .and_then(|client| client.pending_checkpoint_id.take());
        messages.push(Outgoing::CheckpointStart(checkpoint_id));
        messages.push(Outgoing::Revision(revision));
    }
    messages.push(Outgoing::Layout(
        state.layout.snapshot(&state.order, &state.buffer_names),
    ));
    let pending_yanks = state
        .clients
        .get_mut(&client_id)
        .map(|client| std::mem::take(&mut client.pending_yanks))
        .unwrap_or_default();
    messages.extend(pending_yanks.into_iter().map(Outgoing::Yank));
    let row_attach = state
        .clients
        .get(&client_id)
        .is_some_and(|client| client.row_attach);
    let mut seen = HashSet::new();
    for buffer_id in state.layout.visible_buffer_ids() {
        if !seen.insert(buffer_id) {
            continue;
        }
        let Some(buffer) = state.buffers.get_mut(&buffer_id) else {
            continue;
        };
        let screen = buffer.parser.screen_mut();
        let saved_scrollback = screen.scrollback();
        screen.set_scrollback(0);
        let (rows, cols) = screen.size();
        let mut contents = Vec::new();
        if screen.alternate_screen() {
            contents.extend_from_slice(b"\x1b[?1049h");
        }
        contents.extend_from_slice(screen.state_formatted().as_bytes());
        if screen.bracketed_paste() {
            contents.extend_from_slice(b"\x1b[?2004h");
        }
        screen.set_scrollback(saved_scrollback);
        let row_frame = row_frame_bytes(buffer, buffer_id, true, false);
        let mut offset = 0;
        let mut first = true;
        loop {
            let end = (offset + MAX_FRAME - 12).min(contents.len());
            let mut payload = Vec::with_capacity(12 + end - offset);
            payload.extend_from_slice(&buffer_id.to_be_bytes());
            payload.extend_from_slice(&rows.get().to_be_bytes());
            payload.extend_from_slice(&cols.get().to_be_bytes());
            payload.extend_from_slice(&contents[offset..end]);
            if !row_attach {
                messages.push(if first {
                    Outgoing::BufferSnapshot(payload)
                } else {
                    Outgoing::BufferOutput(payload)
                });
            }
            if end == contents.len() {
                break;
            }
            offset = end;
            first = false;
        }
        if row_attach {
            if let Some((_, payloads, _)) = row_frame {
                messages.extend(payloads.into_iter().map(Outgoing::RowCheckpoint));
            } else {
                messages.push(Outgoing::RowAttachError(
                    b"authoritative row screen exceeds supported checkpoint size".to_vec(),
                ));
            }
        }
        let has_v4_checkpoint = state.clients.get(&client_id).is_some_and(|client| {
            client.initial_attach_version.is_some() && client.continuation_version == Some(4)
        });
        if !has_v4_checkpoint {
            let vim_payload = state
                .buffers
                .get_mut(&buffer_id)
                .and_then(|buffer| vim_snapshot_payload(buffer, buffer_id, false, None));
            if let Some(payload) = vim_payload {
                messages.push(Outgoing::VimState(payload));
                if let Some(client) = state.clients.get_mut(&client_id) {
                    client.vim_baselines.insert(buffer_id);
                }
            }
        }
        if let Some(&history_offset) = state.history_offsets.get(&buffer_id) {
            if let Some(chunks) = history_snapshot(state, buffer_id, history_offset) {
                messages.extend(chunks.into_iter().map(Outgoing::HistorySnapshot));
            }
        }
        let checkpoint_capabilities = state
            .clients
            .get(&client_id)
            .and_then(|client| client.initial_attach_version.map(|_| client.continuation_version));
        if let Some(continuation_version) = checkpoint_capabilities {
            let checkpoint = state.buffers.get_mut(&buffer_id).and_then(|buffer| {
                if continuation_version == Some(4) {
                    if let Some((checkpoint, continuation, table)) =
                        vim_v4_checkpoint_payloads(buffer, buffer_id, true, true)
                    {
                        Some((checkpoint, Some(continuation), table))
                    } else {
                        vim_snapshot_payload(buffer, buffer_id, true, Some(4))
                            .map(|checkpoint| (checkpoint, None, None))
                    }
                } else {
                    let checkpoint =
                        vim_snapshot_payload(buffer, buffer_id, true, continuation_version)?;
                    let continuation = matches!(continuation_version, Some(3))
                        .then(|| vim_continuation_payload(&buffer.vim, buffer_id))
                        .flatten();
                    Some((checkpoint, continuation, None))
                }
            });
            if let Some((checkpoint, continuation, table)) = checkpoint {
                let table_included = table.is_some();
                if let Some(table) = table {
                    messages.push(Outgoing::VimMatchTable(table));
                }
                messages.push(Outgoing::InitialCheckpoint(checkpoint));
                if let Some(client) = state.clients.get_mut(&client_id) {
                    client.vim_baselines.insert(buffer_id);
                }
                if let Some(continuation) = continuation {
                    messages.push(Outgoing::VimContinuation(continuation));
                    if let Some(client) = state.clients.get_mut(&client_id)
                        && (continuation_version != Some(4) || table_included)
                    {
                        client.continuation_baselines.insert(buffer_id);
                    }
                }
            }
        }
    }
    for buffer_id in hidden_buffer_ids(state.buffers.keys().copied(), &seen) {
        if let Some(client) = state.clients.get_mut(&client_id)
            && client.continuation_version == Some(4)
        {
            client.continuation_baselines.remove(&buffer_id);
        }
        if let Some(buffer) = state.buffers.get_mut(&buffer_id) {
            if let Some(payload) = vim_snapshot_payload(buffer, buffer_id, false, None) {
                messages.push(Outgoing::VimState(payload));
                if let Some(client) = state.clients.get_mut(&client_id) {
                    client.vim_baselines.insert(buffer_id);
                }
            }
        }
        let checkpoint_capability = state.clients.get(&client_id).and_then(|client| {
            client
                .initial_attach_version
                .map(|_| client.continuation_version)
        });
        if let Some(Some(3)) = checkpoint_capability {
            if let Some(checkpoint) = state
                .buffers
                .get_mut(&buffer_id)
                .and_then(|buffer| vim_snapshot_payload(buffer, buffer_id, true, Some(3)))
            {
                messages.push(Outgoing::InitialCheckpoint(checkpoint));
                if let Some(buffer) = state.buffers.get(&buffer_id)
                    && let Some(continuation) =
                        vim_continuation_payload(&buffer.vim, buffer_id)
                {
                    messages.push(Outgoing::VimContinuation(continuation));
                    if let Some(client) = state.clients.get_mut(&client_id) {
                        client.continuation_baselines.insert(buffer_id);
                    }
                }
            }
        }
    }
    if let Some(sequence) = state
        .clients
        .get(&client_id)
        .and_then(|client| client.last_input_seq)
    {
        messages.push(Outgoing::InputAck(sequence, revision, state_sync));
    }
    if let Some((resize_ack, sequence)) = state
        .clients
        .get(&client_id)
        .map(|client| (client.resize_ack, client.resize_sequence))
        && resize_ack
    {
        messages.push(Outgoing::ResizeAck(sequence));
    }
    if state_sync {
        messages.push(Outgoing::CheckpointEnd(revision));
    }
    messages
}

fn hidden_buffer_ids(buffer_ids: impl Iterator<Item = u64>, visible: &HashSet<u64>) -> Vec<u64> {
    buffer_ids.filter(|id| !visible.contains(id)).collect()
}

fn history_snapshot(
    state: &mut SessionState,
    buffer_id: u64,
    requested_offset: usize,
) -> Option<Vec<Vec<u8>>> {
    let buffer = state.buffers.get_mut(&buffer_id)?;
    let screen = buffer.parser.screen_mut();
    let previous_offset = screen.scrollback();
    screen.set_scrollback(requested_offset);
    let (rows, cols) = screen.size();
    let actual_offset = screen.scrollback() as u32;
    let contents = if actual_offset == 0 {
        Vec::new()
    } else {
        screen.contents_formatted().into_bytes()
    };
    screen.set_scrollback(previous_offset);
    Some(history_snapshot_chunks(
        buffer_id,
        rows.get(),
        cols.get(),
        actual_offset,
        &contents,
    ))
}

fn history_snapshot_chunks(
    buffer_id: u64,
    rows: u16,
    cols: u16,
    actual_offset: u32,
    contents: &[u8],
) -> Vec<Vec<u8>> {
    let mut chunks = Vec::new();
    let mut offset = 0;
    loop {
        let end = (offset + MAX_FRAME - 16).min(contents.len());
        let mut payload = Vec::with_capacity(16 + end - offset);
        payload.extend_from_slice(&buffer_id.to_be_bytes());
        payload.extend_from_slice(&rows.to_be_bytes());
        payload.extend_from_slice(&cols.to_be_bytes());
        let continuation = if offset == 0 { 0 } else { 1 << 31 };
        payload.extend_from_slice(&(actual_offset | continuation).to_be_bytes());
        payload.extend_from_slice(&contents[offset..end]);
        chunks.push(payload);
        if end == contents.len() {
            break;
        }
        offset = end;
    }
    chunks
}

fn close_clients(state: &mut SessionState) {
    for (_, client) in state.clients.drain() {
        let _ = client.sender.try_send(Outgoing::Close);
        let _ = client.stream.shutdown(std::net::Shutdown::Both);
    }
}

fn terminate_child(child: &mut dyn portable_pty::Child, session_id: Option<libc::pid_t>) {
    let groups = session_id
        .filter(|session| *session > 1)
        .and_then(|session| process_groups_in_session(session).ok());
    let mut killed = false;
    if let Some(groups) = groups {
        for group in groups {
            if group > 1 && group != unsafe { libc::getpgrp() } {
                killed |= unsafe { libc::kill(-group, libc::SIGKILL) == 0 };
            }
        }
    }
    if !killed {
        let _ = child.kill();
    }
    let _ = child.wait();
}

fn process_groups_in_session(session_id: libc::pid_t) -> io::Result<Vec<libc::pid_t>> {
    let mut groups = HashSet::new();
    for process in fs::read_dir("/proc")? {
        let process = match process {
            Ok(process) => process,
            Err(_) => continue,
        };
        let stat = match fs::read_to_string(process.path().join("stat")) {
            Ok(stat) => stat,
            Err(_) => continue,
        };
        let Some((_, fields)) = stat.rsplit_once(')') else {
            continue;
        };
        let mut fields = fields.split_whitespace();
        let _state = fields.next();
        let _parent = fields.next();
        let Some(group) = fields
            .next()
            .and_then(|value| value.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        let Some(session) = fields
            .next()
            .and_then(|value| value.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        if session == session_id {
            groups.insert(group);
        }
    }
    Ok(groups.into_iter().collect())
}

pub(crate) struct StartupReport {
    output: std::process::ChildStdout,
    pending: Vec<u8>,
    initial: InitialProcess,
    failure: Option<String>,
    setup_error: Option<String>,
}

impl StartupReport {
    pub(crate) fn new(output: std::process::ChildStdout) -> Self {
        let flags = unsafe { libc::fcntl(output.as_raw_fd(), libc::F_GETFL) };
        let setup_error = if flags < 0
            || unsafe { libc::fcntl(output.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
        {
            Some(io::Error::last_os_error().to_string())
        } else {
            None
        };
        Self { output, pending: Vec::new(), initial: InitialProcess::default(), failure: None, setup_error }
    }

    pub(crate) fn read(&mut self) -> io::Result<()> {
        if let Some(error) = &self.setup_error {
            return Err(io::Error::other(format!("cannot read startup report: {error}")));
        }
        let mut bytes = [0; 1024];
        loop {
            match self.output.read(&mut bytes) {
                Ok(0) => break,
                Ok(count) => self.pending.extend_from_slice(&bytes[..count]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        while let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line = String::from_utf8(self.pending.drain(..=end).collect())
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            let line = line.trim_end_matches('\n');
            if line == "U" {
                self.initial.spawned = true;
            } else if let Some(spawn) = line.strip_prefix("S ") {
                let mut fields = spawn.split_whitespace();
                let invalid = || io::Error::other("invalid startup spawn identity");
                let thread_id = fields.next().and_then(|field| field.parse().ok()).ok_or_else(invalid)?;
                let device = fields.next().and_then(|field| field.parse().ok()).ok_or_else(invalid)?;
                let inode = fields.next().and_then(|field| field.parse().ok()).ok_or_else(invalid)?;
                let rdev = fields.next().and_then(|field| field.parse().ok()).ok_or_else(invalid)?;
                if thread_id == 0 || fields.next().is_some() || self.initial.spawn.is_some() {
                    return Err(invalid());
                }
                self.initial.spawn = Some(InitialSpawn { thread_id, device, inode, rdev });
            } else if let Some(pid) = line.strip_prefix("P ") {
                self.initial.pid = Some(pid.parse().map_err(|error| {
                    io::Error::new(io::ErrorKind::InvalidData, error)
                })?);
            } else if let Some(identity) = line.strip_prefix("I ") {
                let mut fields = identity.split_whitespace();
                let pid: u32 = fields.next().and_then(|field| field.parse().ok())
                    .ok_or_else(|| io::Error::other("invalid startup process identity"))?;
                let start = fields.next().and_then(|field| field.parse().ok())
                    .ok_or_else(|| io::Error::other("invalid startup process identity"))?;
                if self.initial.pid != Some(pid) || fields.next().is_some() {
                    return Err(io::Error::other("inconsistent startup process identity"));
                }
                self.initial.start_time = Some(start);
            } else if let Some(error) = line.strip_prefix("E ") {
                self.failure = Some(error.to_owned());
            } else {
                return Err(io::Error::other("invalid startup report"));
            }
        }
        Ok(())
    }

    pub(crate) fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    pub(crate) fn spawned(&self) -> bool {
        self.initial.spawned
    }
}

fn proc_pid_namespace_matches(status: &str, pid: u32) -> bool {
    let mut lines = status.lines().filter_map(|line| line.strip_prefix("NSpid:"));
    let Some(line) = lines.next() else { return false };
    let mut ids = line.split_whitespace();
    ids.next().and_then(|id| id.parse::<u32>().ok()) == Some(pid)
        && ids.next().is_none()
        && lines.next().is_none()
}

fn ensure_proc_pid_namespace() -> io::Result<()> {
    let status = fs::read_to_string("/proc/self/status")?;
    if !proc_pid_namespace_matches(&status, std::process::id()) {
        return Err(io::Error::other("procfs PID namespace does not match the caller"));
    }
    Ok(())
}

fn open_pidfd(pid: u32) -> io::Result<OwnedFd> {
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) as libc::c_int };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn signal_pidfd(fd: &OwnedFd, signal: libc::c_int) -> io::Result<()> {
    let result = unsafe {
        libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), signal, 0, 0)
    };
    if result < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn pidfd_exited(fd: &OwnedFd) -> io::Result<bool> {
    let mut pollfd = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    let result = unsafe { libc::poll(&mut pollfd, 1, 0) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    if pollfd.revents & (libc::POLLNVAL | libc::POLLERR) != 0 {
        return Err(io::Error::other("cannot inspect process descriptor"));
    }
    if result > 0 && pollfd.revents & (libc::POLLIN | libc::POLLHUP) == 0 {
        return Err(io::Error::other("unexpected process descriptor state"));
    }
    Ok(result > 0)
}

fn startup_stat(pid: u32) -> io::Result<Option<ProcessStat>> {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => parse_process_stat(&stat).map(Some)
            .ok_or_else(|| io::Error::other("invalid process stat during startup cleanup")),
        Err(error) if error.kind() == io::ErrorKind::NotFound
            || error.raw_os_error() == Some(libc::ESRCH) => Ok(None),
        Err(error) => Err(error),
    }
}

// The server must retain the initial child, including its zombie, until this
// scan is over. Recheck that anchor before signalling every session member.
fn validate_startup_anchor(session_id: u32, start_time: u64, server_pid: u32) -> io::Result<()> {
    let leader = startup_stat(session_id)?
        .ok_or_else(|| io::Error::other("initial PTY process identity is no longer available"))?;
    if leader.parent_pid != server_pid || leader.session_id != session_id
        || leader.start_time != start_time
    {
        return Err(io::Error::other("initial PTY process identity no longer matches"));
    }
    Ok(())
}

fn terminate_startup_session(
    session_id: u32,
    start_time: Option<u64>,
    server_pid: u32,
    deadline: Instant,
) -> io::Result<()> {
    ensure_proc_pid_namespace()?;
    if session_id <= 1 {
        return Err(io::Error::other("invalid initial PTY process identity"));
    }
    let initial = startup_stat(session_id)?
        .ok_or_else(|| io::Error::other("initial PTY process identity is no longer available"))?;
    let start_time = start_time.unwrap_or(initial.start_time);
    validate_startup_anchor(session_id, start_time, server_pid)?;

    loop {
        validate_startup_anchor(session_id, start_time, server_pid)?;
        let mut alive = false;
        let mut scan_error = None;
        for entry in fs::read_dir("/proc")? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    scan_error.get_or_insert(error);
                    continue;
                }
            };
            let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok())
                .filter(|pid| *pid <= libc::pid_t::MAX as u32)
            else {
                continue;
            };
            // getsid does not require opening another process's protected
            // procfs files, so unrelated unreadable entries do not stop cleanup.
            let session = unsafe { libc::getsid(pid as libc::pid_t) };
            if session < 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    scan_error.get_or_insert(error);
                }
                continue;
            }
            if session as u32 != session_id {
                continue;
            }
            let stat = match startup_stat(pid) {
                Ok(Some(stat)) if stat.session_id == session_id => stat,
                Ok(_) => { alive = true; continue; }
                Err(error) => { scan_error.get_or_insert(error); continue; }
            };
            let fd = match open_pidfd(pid) {
                Ok(fd) => fd,
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {
                    alive = true;
                    continue;
                }
                Err(error) => {
                    scan_error.get_or_insert(io::Error::other(format!(
                        "cannot safely identify PTY process {pid}: {error}"
                    )));
                    continue;
                }
            };
            match pidfd_exited(&fd) {
                Ok(true) => continue,
                Ok(false) => alive = true,
                Err(error) => { scan_error.get_or_insert(error); continue; }
            }
            let current = match startup_stat(pid) {
                Ok(current) => current,
                Err(error) => { scan_error.get_or_insert(error); continue; }
            };
            if !current.is_some_and(|current| {
                current.start_time == stat.start_time && current.session_id == session_id
            }) {
                continue;
            }
            validate_startup_anchor(session_id, start_time, server_pid)?;
            if let Err(error) = signal_pidfd(&fd, libc::SIGKILL) {
                if error.raw_os_error() != Some(libc::ESRCH) {
                    scan_error.get_or_insert(io::Error::other(format!(
                        "cannot safely signal PTY process {pid}: {error}"
                    )));
                }
            }
        }
        validate_startup_anchor(session_id, start_time, server_pid)?;
        if !alive {
            return scan_error.map_or(Ok(()), Err);
        }
        if Instant::now() >= deadline {
            return Err(scan_error.unwrap_or_else(|| {
                io::Error::new(io::ErrorKind::TimedOut, "timed out terminating PTY session")
            }));
        }
        thread::sleep(Duration::from_millis(5));
    }
}
// An exited leader has no fd table to identify its PTY. A surviving member
// of its anchored session can still prove ownership through its terminal fds.
fn startup_session_has_pty(
    session_id: u32,
    start_time: u64,
    server_pid: u32,
    spawn: InitialSpawn,
) -> io::Result<bool> {
    validate_startup_anchor(session_id, start_time, server_pid)?;
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok())
            .filter(|pid| *pid <= libc::pid_t::MAX as u32)
        else {
            continue;
        };
        if unsafe { libc::getsid(pid as libc::pid_t) } != session_id as libc::pid_t {
            continue;
        }
        let Some(before) = startup_stat(pid)? else { continue };
        if before.session_id != session_id {
            continue;
        }
        let fd = match open_pidfd(pid) {
            Ok(fd) => fd,
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => continue,
            Err(error) => return Err(error),
        };
        if pidfd_exited(&fd)? {
            continue;
        }
        let tasks = match fs::read_dir(format!("/proc/{pid}/task")) {
            Ok(tasks) => tasks,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for task in tasks {
            let task = task?;
            let matches_pty = (0..=2).all(|descriptor| {
                fs::metadata(task.path().join("fd").join(descriptor.to_string()))
                    .is_ok_and(|metadata| {
                        (metadata.dev(), metadata.ino(), metadata.rdev())
                            == (spawn.device, spawn.inode, spawn.rdev)
                    })
            });
            if matches_pty && !pidfd_exited(&fd)?
                && startup_stat(pid)?.is_some_and(|after| {
                    after.start_time == before.start_time && after.session_id == session_id
                })
            {
                validate_startup_anchor(session_id, start_time, server_pid)?;
                return Ok(true);
            }
        }
    }
    Ok(false)
}


fn verify_initial_pty(
    pid: u32,
    server_pid: u32,
    initial: ProcessStat,
    spawn: InitialSpawn,
    mut metadata: impl FnMut(u32) -> io::Result<fs::Metadata>,
) -> io::Result<ProcessStat> {
    let verification = (|| {
        for descriptor in 0..=2 {
            let metadata = metadata(descriptor)
                .map_err(|error| io::Error::other(format!("cannot identify initial PTY: {error}")))?;
            if (metadata.dev(), metadata.ino(), metadata.rdev())
                != (spawn.device, spawn.inode, spawn.rdev)
            {
                return Err(io::Error::other("initial PTY process identity does not match the PTY"));
            }
        }
        Ok(())
    })();
    let current = startup_stat(pid)?
        .ok_or_else(|| io::Error::other("initial PTY process identity is unavailable"))?;
    if current.parent_pid != server_pid || current.start_time != initial.start_time {
        return Err(io::Error::other("initial PTY process identity no longer matches"));
    }
    if current.is_alive() {
        verification?;
    }
    Ok(current)
}

fn terminate_exited_initial(
    pid: u32,
    initial: ProcessStat,
    server_pid: u32,
    spawn: InitialSpawn,
    deadline: Instant,
) -> io::Result<()> {
    if initial.session_id == pid
        && startup_session_has_pty(pid, initial.start_time, server_pid, spawn)?
    {
        return terminate_startup_session(pid, Some(initial.start_time), server_pid, deadline);
    }
    Err(io::Error::other("cannot identify PTY of exited initial process"))
}

// The server is stopped while its unreaped children are inspected. The
// spawning thread had no children when it reported the newly allocated PTY.
fn terminate_unreported_initial(
    server_pid: u32,
    spawn: InitialSpawn,
    deadline: Instant,
) -> io::Result<()> {
    let children_path = format!("/proc/{server_pid}/task/{}/children", spawn.thread_id);
    let children = fs::read_to_string(&children_path)?;
    let mut children = children.split_whitespace();
    let pid: u32 = children.next().and_then(|pid| pid.parse().ok())
        .ok_or_else(|| io::Error::other("initial PTY process identity is unavailable"))?;
    if pid <= 1 || children.next().is_some() {
        return Err(io::Error::other("initial PTY process identity is ambiguous"));
    }

    let server = startup_stat(server_pid)?
        .ok_or_else(|| io::Error::other("session server identity is unavailable"))?;
    let initial = startup_stat(pid)?
        .ok_or_else(|| io::Error::other("initial PTY process identity is unavailable"))?;
    if initial.parent_pid != server_pid {
        return Err(io::Error::other("initial PTY process identity no longer matches"));
    }
    if !initial.is_alive() {
        return terminate_exited_initial(pid, initial, server_pid, spawn, deadline);
    }
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) as libc::c_int };
    if raw < 0 {
        return Err(io::Error::other(format!(
            "cannot safely identify initial PTY process {pid}: {}", io::Error::last_os_error()
        )));
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let current = verify_initial_pty(pid, server_pid, initial, spawn, |descriptor| {
        fs::metadata(format!("/proc/{pid}/fd/{descriptor}"))
    })?;
    if !current.is_alive() {
        return terminate_exited_initial(pid, current, server_pid, spawn, deadline);
    }

    let signal = |signal: libc::c_int| {
        let result = unsafe {
            libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), signal, 0, 0)
        };
        if result < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    };
    signal(libc::SIGSTOP)?;
    let cleanup = (|| {
        let stopped = loop {
            let stat = startup_stat(pid)?
                .ok_or_else(|| io::Error::other("initial PTY process identity is unavailable"))?;
            if stat.parent_pid != server_pid || stat.start_time != initial.start_time {
                return Err(io::Error::other("initial PTY process identity no longer matches"));
            }
            if !stat.is_alive() || matches!(stat.state, 'T' | 't') {
                break stat;
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out stopping initial PTY process"));
            }
            thread::sleep(Duration::from_millis(5));
        };
        let children = fs::read_to_string(&children_path)?;
        let mut children = children.split_whitespace();
        if children.next().and_then(|child| child.parse::<u32>().ok()) != Some(pid)
            || children.next().is_some()
        {
            return Err(io::Error::other("initial PTY process identity is ambiguous"));
        }
        if stopped.session_id == pid {
            return terminate_startup_session(pid, Some(initial.start_time), server_pid, deadline);
        }
        if !stopped.is_alive() || stopped.session_id != server.session_id {
            return Err(io::Error::other("initial PTY session identity is unavailable"));
        }
        signal(libc::SIGKILL)?;
        loop {
            let stat = startup_stat(pid)?
                .ok_or_else(|| io::Error::other("initial PTY process identity is unavailable"))?;
            if stat.parent_pid != server_pid || stat.start_time != initial.start_time {
                return Err(io::Error::other("initial PTY process identity no longer matches"));
            }
            if !stat.is_alive() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out terminating initial PTY process"));
            }
            thread::sleep(Duration::from_millis(5));
        }
    })();
    if cleanup.is_err() {
        let _ = signal(libc::SIGCONT);
    }
    cleanup
}

fn child_pidfd(child: &std::process::Child) -> io::Result<OwnedFd> {
    let fd = open_pidfd(child.id())?;
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // waitid checks that this pidfd still refers to our child, without
    // reaping it and releasing its PID.
    if unsafe {
        libc::waitid(
            libc::P_PIDFD, fd.as_raw_fd() as libc::id_t, &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

// A vfork parent cannot take SIGSTOP until its child execs or exits. A pending
// stop still prevents it from returning to userspace, so its retained PTY
// child remains an identity anchor while cleanup runs. Fail closed if procfs
// cannot establish that this is a single-threaded vfork wait.
fn server_waiting_in_vfork(pid: u32) -> bool {
    use std::os::unix::fs::FileExt;

    let path = format!("/proc/{pid}");
    let Ok(syscall) = fs::read_to_string(format!("{path}/syscall")) else { return false };
    let mut fields = syscall.split_whitespace();
    let Some(number) = fields.next().and_then(|field| field.parse::<libc::c_long>().ok()) else {
        return false;
    };
    let hex = |field: &str| field.strip_prefix("0x")
        .and_then(|field| u64::from_str_radix(field, 16).ok());
    let argument = fields.next().and_then(hex);
    let second_argument = fields.next().and_then(hex);

    #[cfg(any(
        target_arch = "x86", target_arch = "x86_64", target_arch = "arm",
        target_arch = "s390x", target_arch = "powerpc", target_arch = "powerpc64",
        target_arch = "sparc64", target_arch = "m68k",
    ))]
    let vfork = number == libc::SYS_vfork;
    #[cfg(not(any(
        target_arch = "x86", target_arch = "x86_64", target_arch = "arm",
        target_arch = "s390x", target_arch = "powerpc", target_arch = "powerpc64",
        target_arch = "sparc64", target_arch = "m68k",
    )))]
    let vfork = false;

    let flags = if number == libc::SYS_clone {
        // s390 reverses the first two clone arguments; the remaining
        // exceptional ABIs are left unsupported rather than guessing.
        #[cfg(target_arch = "s390x")]
        { second_argument }
        #[cfg(any(target_arch = "sparc64", target_arch = "m68k"))]
        { None }
        #[cfg(not(any(target_arch = "s390x", target_arch = "sparc64", target_arch = "m68k")))]
        { argument }
    } else if number == libc::SYS_clone3 {
        // clone3's first argument points to a struct whose first field is flags.
        argument.filter(|_| second_argument.is_some_and(|size| size >= 8)).and_then(|address| {
            let mut flags = [0; 8];
            fs::File::open(format!("{path}/mem")).ok()?.read_exact_at(&mut flags, address).ok()?;
            Some(u64::from_ne_bytes(flags))
        })
    } else {
        None
    };
    if !vfork && !flags.is_some_and(|flags| flags & libc::CLONE_VFORK as u64 != 0) {
        return false;
    }

    let Ok(wchan) = fs::read_to_string(format!("{path}/wchan")) else { return false };
    if !matches!(wchan.trim(), "kernel_clone" | "_do_fork" | "wait_for_vfork_done") {
        return false;
    }
    let Ok(status) = fs::read_to_string(format!("{path}/status")) else { return false };
    let field = |name: &str| status.lines().find_map(|line| line.strip_prefix(name)).map(str::trim);
    let pending = ["SigPnd:", "ShdPnd:"].iter().filter_map(|name| {
        field(name).and_then(|value| u64::from_str_radix(value, 16).ok())
    }).any(|signals| signals & (1_u64 << (libc::SIGSTOP - 1)) != 0);
    pending
        && field("Threads:") == Some("1")
        && startup_stat(pid).is_ok_and(|stat| stat.is_some_and(|stat| stat.state == 'D'))
        && fs::read_to_string(format!("{path}/syscall")).is_ok_and(|current| current == syscall)
}

fn stop_starting_server(
    child: &mut std::process::Child,
    fd: &OwnedFd,
    deadline: Instant,
) -> io::Result<()> {
    if child.try_wait()?.is_some() {
        return Err(io::Error::other("server exited before its PTY could be inspected"));
    }
    signal_pidfd(fd, libc::SIGSTOP)?;
    loop {
        if child.try_wait()?.is_some() {
            return Err(io::Error::other("server exited before its PTY could be inspected"));
        }
        if startup_stat(child.id())?.is_some_and(|stat| matches!(stat.state, 'T' | 't'))
            || server_waiting_in_vfork(child.id())
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out stopping session server"));
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn kill_starting_server(
    child: &mut std::process::Child,
    fd: Option<&OwnedFd>,
) -> io::Result<()> {
    kill_starting_server_with(child, fd, signal_pidfd)
}

fn kill_starting_server_with(
    child: &mut std::process::Child,
    fd: Option<&OwnedFd>,
    signal: impl FnOnce(&OwnedFd, libc::c_int) -> io::Result<()>,
) -> io::Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    // ChildReapGuard keeps our child unreaped until try_wait above confirms it
    // has exited. Child::kill is safe without pidfds while that anchor exists.
    let result = match fd {
        Some(fd) => signal(fd, libc::SIGKILL).or_else(|_| child.kill()),
        None => child.kill(),
    };
    if let Err(error) = result {
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error);
        }
    }
    // Stopping the server or its PTY can exhaust their deadline. Give the
    // server a separate interval to actually exit and be reaped after SIGKILL.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out terminating session server"));
        }
        thread::sleep(Duration::from_millis(5));
    }
}

pub(crate) fn terminate_starting_server(
    child: &mut std::process::Child,
    report: &mut StartupReport,
) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let fd = child_pidfd(child);
    let cleanup = fd.as_ref()
        .map_err(|error| io::Error::other(format!("cannot safely identify session server: {error}")))
        .and_then(|fd| ensure_proc_pid_namespace().and_then(|()| stop_starting_server(child, fd, deadline)))
        .and_then(|()| {
        report.read()?;
        if let Some(pid) = report.initial.pid {
            terminate_startup_session(pid, report.initial.start_time, child.id(), deadline)
        } else if report.failure.is_some() && !report.initial.spawned {
            Ok(())
        } else if let Some(spawn) = report.initial.spawn {
            terminate_unreported_initial(child.id(), spawn, deadline)?;
            report.initial.spawned = true;
            Ok(())
        } else {
            Err(io::Error::other("initial PTY process identity is unavailable"))
        }
    });
    let server = kill_starting_server(child, fd.as_ref().ok());
    match (cleanup, server) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(cleanup), Ok(())) => Err(cleanup),
        (Ok(()), Err(server)) => Err(server),
        (Err(cleanup), Err(server)) => Err(io::Error::other(format!("{cleanup}; {server}"))),
    }
}

fn read_request(reader: &mut impl BufRead) -> io::Result<Request> {
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if !line.ends_with('\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid request",
        ));
    }
    serde_json::from_str(&line).map_err(io::Error::other)
}

fn write_response(stream: &UnixStream, response: &impl serde::Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut &*stream, response)?;
    (&*stream).write_all(b"\n")
}

fn identity_response(name: &str) -> Response {
    Response {
        ok: true,
        error: String::new(),
        name: name.into(),
        pid: std::process::id(),
        start_time: process_start_time(std::process::id()).unwrap_or_default(),
        supports_resize_step: true,
        supports_vim_protocol: true,
        supports_input_ack: true,
        initial_attach_version: Some(1),
        state_revision_version: Some(2),
        resize_ack_version: Some(1),
        history_rows_version: None,
        continuation_version: None,
    }
}

fn error_response(error: &str) -> Response {
    Response {
        ok: false,
        error: error.into(),
        name: String::new(),
        pid: 0,
        start_time: 0,
        supports_resize_step: true,
        supports_vim_protocol: true,
        supports_input_ack: false,
        initial_attach_version: Some(1),
        state_revision_version: None,
        resize_ack_version: None,
        history_rows_version: None,
        continuation_version: None,
    }
}

pub(crate) fn write_frame(writer: &mut impl Write, kind: u8, payload: &[u8]) -> io::Result<()> {
    let length = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame is too large"))?;
    writer.write_all(&[kind])?;
    writer.write_all(&length.to_be_bytes())?;
    writer.write_all(payload)
}

pub(crate) fn read_frame(reader: &mut impl Read) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut header = [0; 5];
    match reader.read_exact(&mut header) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let length = u32::from_be_bytes(header[1..5].try_into().unwrap()) as usize;
    if length > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame is too large",
        ));
    }
    let mut payload = vec![0; length];
    reader.read_exact(&mut payload)?;
    Ok(Some((header[0], payload)))
}

#[cfg(test)]
mod startup_cleanup_tests {
    use super::*;

    #[test]
    fn proc_ids_must_use_the_callers_pid_namespace() {
        assert!(proc_pid_namespace_matches("Name:\ttest\nNSpid:\t42\n", 42));
        assert!(!proc_pid_namespace_matches("NSpid:\t42\t42\n", 42));
        assert!(!proc_pid_namespace_matches("NSpid:\t100\t42\n", 42));
        assert!(!proc_pid_namespace_matches("NSpid:\t100\n", 42));
        assert!(!proc_pid_namespace_matches("NSpid:\t42\nNSpid:\t42\n", 42));
        assert!(!proc_pid_namespace_matches("Name:\ttest\n", 42));
    }

    #[test]
    fn denied_pidfd_signal_falls_back_to_unreaped_child_kill() {
        let mut child = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let fd = child_pidfd(&child).unwrap();
        kill_starting_server_with(&mut child, Some(&fd), |_, signal| {
            assert_eq!(signal, libc::SIGKILL);
            Err(io::Error::from_raw_os_error(libc::EPERM))
        }).unwrap();
        assert!(child.try_wait().unwrap().is_some());
    }

    #[test]
    fn leader_exiting_during_descriptor_lookup_uses_zombie_identity() {
        let mut child = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        let initial = startup_stat(pid).unwrap().unwrap();
        let spawn = InitialSpawn { thread_id: 0, device: 0, inode: 0, rdev: 0 };
        assert!(verify_initial_pty(pid, std::process::id(), initial, spawn, |_| {
            Err(io::Error::from_raw_os_error(libc::ENOENT))
        }).is_err());
        let current = verify_initial_pty(pid, std::process::id(), initial, spawn, |_| {
            child.kill().unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while startup_stat(pid).unwrap().unwrap().is_alive() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
            Err(io::Error::from_raw_os_error(libc::ENOENT))
        }).unwrap();
        assert!(!current.is_alive());
        let wrong_identity = ProcessStat { start_time: initial.start_time + 1, ..initial };
        assert!(verify_initial_pty(pid, std::process::id(), wrong_identity, spawn, |_| {
            Err(io::Error::from_raw_os_error(libc::ENOENT))
        }).is_err());
        child.wait().unwrap();
    }
}

#[cfg(test)]
mod control_tests {
    use super::*;
    use std::net::Shutdown;

    fn test_session() -> Arc<Session> {
        let (buffer, _reader) = spawn_buffer(
            vec!["/bin/sleep".into(), "30".into()],
            Path::new("/tmp"),
            PtySize { rows: 24, cols: 80, pixel_width: 0, pixel_height: 0 },
        ).unwrap();
        Arc::new(Session {
            name: "test".into(),
            cwd: PathBuf::from("/tmp"),
            state: Mutex::new(SessionState {
                clients: HashMap::new(),
                buffers: HashMap::from([(1, buffer)]),
                buffer_names: HashMap::from([(1, "1".into())]),
                order: vec![1],
                layout: WindowLayout::new(1),
                history_offsets: HashMap::new(),
                next_buffer: 2,
                layout_command_owner: None,
                state_revision: 0,
                state_event_pending: false,
            }),
            next_client: AtomicU64::new(1),
            shutdown: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            pending_input_changed: Condvar::new(),
        })
    }

    fn cleanup(session: &Session) {
        let mut state = lock_state(session);
        for buffer in state.buffers.values_mut() {
            terminate_child(buffer.child.as_mut(), buffer.session_id);
        }
    }

    fn control_request(session: &Arc<Session>, request: serde_json::Value) -> serde_json::Value {
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let session = Arc::clone(session);
        let handler = thread::spawn(move || handle_client(server, session));
        writeln!(peer, "{request}").unwrap();
        let mut line = String::new();
        BufReader::new(peer).read_line(&mut line).unwrap();
        handler.join().unwrap().unwrap();
        assert!(line.ends_with('\n'));
        serde_json::from_str(&line).unwrap()
    }

    #[test]
    fn control_request_requires_newline_but_accepts_write_half_close() {
        let session = test_session();
        lock_state(&session).layout.split_focused(Axis::Vertical);
        let (server, mut peer) = UnixStream::pair().unwrap();
        let worker_session = Arc::clone(&session);
        let handler = thread::spawn(move || handle_client(server, worker_session));
        write!(peer, r#"{{"op":"ctl","name":"test","action":"focus-window","args":{{"window":1}}}}"#).unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        assert!(handler.join().unwrap().is_err());
        assert_eq!(lock_state(&session).layout.focused_window(), 2);

        let (server, mut peer) = UnixStream::pair().unwrap();
        let worker_session = Arc::clone(&session);
        let handler = thread::spawn(move || handle_client(server, worker_session));
        writeln!(peer, r#"{{"op":"ctl","name":"test","action":"focus-window","args":{{"window":1}}}}"#).unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        let mut line = String::new();
        BufReader::new(peer).read_line(&mut line).unwrap();
        handler.join().unwrap().unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&line).unwrap()["ok"], true);
        assert_eq!(lock_state(&session).layout.focused_window(), 1);
        cleanup(&session);
    }

    #[test]
    fn control_busy_request_is_not_applied_after_pending_input_clears() {
        let session = test_session();
        {
            let mut state = lock_state(&session);
            state.layout.split_focused(Axis::Vertical);
            state.buffers.get_mut(&1).unwrap().pending_input_owner = Some(7);
        }
        let request = serde_json::json!({
            "op":"ctl", "name":"test", "action":"resize-window",
            "args":{"window":2,"direction":"left","step":5}
        });
        let before = lock_state(&session).layout.snapshot(&[1], &HashMap::from([(1, "1".into())]));
        let reply = control_request(&session, request.clone());
        assert_eq!(reply["ok"], false);
        assert!(reply["error"].as_str().unwrap().contains("busy"));
        lock_state(&session).buffers.get_mut(&1).unwrap().pending_input_owner = None;
        thread::sleep(Duration::from_millis(50));
        assert_eq!(lock_state(&session).layout.snapshot(&[1], &HashMap::from([(1, "1".into())])), before);
        assert_eq!(control_request(&session, request)["ok"], true);
        cleanup(&session);
    }

    #[test]
    fn control_disconnected_while_waiting_does_not_mutate() {
        let session = test_session();
        let mut state = lock_state(&session);
        state.layout.split_focused(Axis::Vertical);
        let (server, mut peer) = UnixStream::pair().unwrap();
        let worker_session = Arc::clone(&session);
        let handler = thread::spawn(move || handle_client(server, worker_session));
        writeln!(peer, r#"{{"op":"ctl","name":"test","action":"focus-window","args":{{"window":1}}}}"#).unwrap();
        drop(peer);
        thread::sleep(Duration::from_millis(30));
        drop(state);
        let _ = handler.join().unwrap();
        assert_eq!(lock_state(&session).layout.focused_window(), 2);
        cleanup(&session);
    }

    #[test]
    fn control_disconnected_after_reservation_does_not_mutate() {
        let session = test_session();
        lock_state(&session).layout.split_focused(Axis::Vertical);
        let (server, peer) = UnixStream::pair().unwrap();
        let reservation = reserve_control_layout_command(&session, &server).unwrap();
        let state = lock_state(&session);
        let worker_session = Arc::clone(&session);
        let worker = thread::spawn(move || focus_control_window(&worker_session, 1, Some(&server)));
        drop(peer);
        thread::sleep(Duration::from_millis(30));
        drop(state);
        assert!(worker.join().unwrap().unwrap_err().contains("disconnected"));
        drop(reservation);
        assert_eq!(lock_state(&session).layout.focused_window(), 2);
        cleanup(&session);
    }

    fn marker_path() -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("rmux-buffer-test-{}-{nonce}", std::process::id()))
    }

    fn marker_command(marker: &Path) -> Vec<OsString> {
        vec![
            "/bin/sh".into(), "-c".into(),
            "printf started > \"$1\"; exec /bin/sleep 30".into(), "sh".into(),
            marker.as_os_str().to_owned(),
        ]
    }

    #[test]
    fn new_buffer_busy_before_start_does_not_run_program() {
        let session = test_session();
        let marker = marker_path();
        let command = marker_command(&marker).into_iter()
            .map(|arg| arg.into_vec()).collect();
        let (server, _peer) = UnixStream::pair().unwrap();
        let state = lock_state(&session);
        let worker_session = Arc::clone(&session);
        let worker = thread::spawn(move || create_control_buffer(
            &worker_session,
            crate::control::NewBufferArgs {
                name: None, cwd: None, window: None, hidden: true, command,
            },
            Some(&server),
        ));
        let error = worker.join().unwrap().unwrap_err();
        assert!(error.contains("request was not applied"), "{error}");
        assert!(!marker.exists());
        assert_eq!(state.order, vec![1]);
        drop(state);
        cleanup(&session);
    }

    #[test]
    fn new_buffer_reports_side_effects_when_installation_fails_after_start() {
        for (scenario, reason) in [
            ("busy", "busy"), ("disconnected", "disconnected"),
            ("missing window", "target window"), ("shutdown", "shutting down"),
        ] {
            let session = test_session();
            let marker = marker_path();
            let (buffer, reader) = spawn_buffer(
                marker_command(&marker), Path::new("/tmp"),
                PtySize { rows: 24, cols: 80, pixel_width: 0, pixel_height: 0 },
            ).unwrap();
            let pid = buffer.child.process_id().unwrap() as libc::pid_t;
            let deadline = Instant::now() + Duration::from_secs(3);
            while fs::read(&marker).ok().as_deref() != Some(b"started")
                && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(fs::read(&marker).unwrap(), b"started", "{scenario}");
            let (server, peer) = UnixStream::pair().unwrap();
            let _peer = if scenario == "disconnected" {
                drop(peer);
                None
            } else {
                Some(peer)
            };
            if scenario == "shutdown" {
                session.shutdown.store(true, Ordering::Release);
            }
            let state = (scenario == "busy").then(|| lock_state(&session));
            let window = if scenario == "missing window" { Some(99) } else { Some(1) };
            let worker_session = Arc::clone(&session);
            let worker = thread::spawn(move || install_control_buffer(
                &worker_session, window, None, Some(&server), buffer, reader,
            ));
            let error = worker.join().unwrap().unwrap_err();
            drop(state);
            assert!(error.contains("program started"), "{scenario}: {error}");
            assert!(error.contains("could not be installed"), "{scenario}: {error}");
            assert!(!error.contains("request was not applied"), "{scenario}: {error}");
            assert!(error.contains(reason), "{scenario}: {error}");
            assert_eq!(fs::read(&marker).unwrap(), b"started");
            fs::remove_file(marker).unwrap();
            assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "{scenario}: program survived");
            let state = lock_state(&session);
            assert_eq!(state.order, vec![1]);
            assert_eq!(state.next_buffer, 2);
            drop(state);
            cleanup(&session);
        }
    }

    #[test]
    fn control_rejects_unattachable_layouts_without_mutating_them() {
        let session = test_session();
        let mut splits = 0;
        loop {
            let before = {
                let state = lock_state(&session);
                state.layout.snapshot(&state.order, &state.buffer_names)
            };
            let result = split_control_window(&session, crate::control::SplitWindowArgs {
                window: None, buffer: None,
            }, Axis::Vertical, None);
            if let Err(error) = result {
                assert!(error.contains("client limits"), "{error}");
                let state = lock_state(&session);
                assert_eq!(state.layout.snapshot(&state.order, &state.buffer_names), before);
                assert!(crate::client::decode_layout(&before).is_ok());
                break;
            }
            splits += 1;
            assert!(splits < 250);
        }
        assert!(splits >= 140);
        let before = lock_state(&session).buffer_names.clone();
        let huge_name = "\"".repeat(600_000);
        assert!(set_buffer_name(&session, 1, &huge_name, None).unwrap_err().contains("client limits"));
        assert_eq!(lock_state(&session).buffer_names, before);
        let result = create_control_buffer(&session, crate::control::NewBufferArgs {
            name: Some(huge_name), cwd: None, window: None, hidden: true,
            command: vec![b"/bin/sleep".to_vec(), b"30".to_vec()],
        }, None);
        assert!(result.unwrap_err().contains("client limits"));
        let state = lock_state(&session);
        assert_eq!(state.order, vec![1]);
        assert_eq!(state.next_buffer, 2);
        drop(state);
        cleanup(&session);
    }

    #[test]
    fn blocked_error_reply_does_not_reserve_layout_or_queue_another_close() {
        let session = test_session();
        let (server, mut peer) = UnixStream::pair().unwrap();
        let send_buffer: libc::c_int = 4096;
        assert_eq!(unsafe {
            libc::setsockopt(server.as_raw_fd(), libc::SOL_SOCKET, libc::SO_SNDBUF,
                &send_buffer as *const _ as *const libc::c_void,
                std::mem::size_of_val(&send_buffer) as libc::socklen_t)
        }, 0);
        let worker_session = Arc::clone(&session);
        let handler = thread::spawn(move || handle_client(server, worker_session));
        writeln!(peer, "{}", serde_json::json!({
            "op":"ctl", "name":"test", "action":"close-buffer",
            "args":{"buffers":[], "names":["x".repeat(300_000)]}
        })).unwrap();
        let mut fd = libc::pollfd { fd: peer.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        assert!(unsafe { libc::poll(&mut fd, 1, 1000) } > 0);
        let focused = control_request(&session, serde_json::json!({
            "op":"ctl", "name":"test", "action":"focus-window", "args":{"window":1}
        }));
        assert_eq!(focused["ok"], true);
        let closed = control_request(&session, serde_json::json!({
            "op":"ctl", "name":"test", "action":"close-buffer",
            "args":{"buffers":[1],"names":[]}
        }));
        assert_eq!(closed["ok"], true);
        drop(peer);
        let _ = handler.join().unwrap();
    }

    #[test]
    fn control_rejects_shutdown_after_waiting_for_state_lock() {
        let session = test_session();
        let state = lock_state(&session);
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let worker_session = Arc::clone(&session);
        let handler = thread::spawn(move || handle_client(server, worker_session));
        writeln!(peer, r#"{{"op":"ctl","name":"test","action":"status"}}"#).unwrap();
        thread::sleep(Duration::from_millis(30));
        session.shutdown.store(true, Ordering::Release);
        drop(state);
        let mut line = String::new();
        BufReader::new(peer).read_line(&mut line).unwrap();
        handler.join().unwrap().unwrap();
        let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["ok"], false);
        assert!(reply["error"].as_str().unwrap().contains("shutting down"));
        for (action, args) in [
            ("focus-window", serde_json::json!({"window":1})),
            ("resize-window", serde_json::json!({"window":1,"direction":"left","step":5})),
        ] {
            let reply = control_request(&session, serde_json::json!({
                "op":"ctl", "name":"test", "action":action, "args":args
            }));
            assert_eq!(reply["ok"], false);
            assert!(reply["error"].as_str().unwrap().contains("shutting down"));
        }
        cleanup(&session);
    }

    fn add_attached_client(session: &Session) -> (UnixStream, mpsc::Receiver<Outgoing>) {
        let (stream, peer) = UnixStream::pair().unwrap();
        let (sender, receiver) = mpsc::sync_channel(4);
        lock_state(session).clients.insert(1, Client {
            sender, stream, rows: 24, cols: 80, resize_step: 5,
            initial_attach_version: None, continuation_version: None,
            row_attach: false, history_rows: false, state_sync: false,
            state_revision_version: 0, pending_checkpoint_id: None, resize_ack: false,
            vim_baselines: HashSet::new(), continuation_baselines: HashSet::new(),
            snapshot_only: Arc::new(AtomicBool::new(false)),
            refresh_pending: Arc::new(AtomicBool::new(false)),
            last_input_seq: None, resize_sequence: 0, pending_yanks: Vec::new(),
        });
        (peer, receiver)
    }

    fn start_blocked_final_close(
        session: &Arc<Session>,
    ) -> (UnixStream, thread::JoinHandle<io::Result<()>>) {
        let (mut server, mut peer) = UnixStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        let filler = [b'x'; 4096];
        loop {
            match server.write(&filler) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("could not fill socket: {error}"),
            }
        }
        server.set_nonblocking(false).unwrap();
        let worker_session = Arc::clone(session);
        let handler = thread::spawn(move || handle_client(server, worker_session));
        writeln!(peer, r#"{{"op":"ctl","name":"test","action":"close-buffer","args":{{"buffers":[1],"names":[]}}}}"#).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while !session.closing.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(session.closing.load(Ordering::Acquire));
        assert!(!session.shutdown.load(Ordering::Acquire));
        (peer, handler)
    }

    fn receive_blocked_close_reply(mut peer: UnixStream) {
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut reply = Vec::new();
        loop {
            let mut chunk = [0; 8192];
            let count = peer.read(&mut chunk).unwrap();
            assert_ne!(count, 0);
            reply.extend_from_slice(&chunk[..count]);
            if reply.ends_with(b"\n") { break; }
        }
        let start = reply.iter().position(|byte| *byte == b'{').unwrap();
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&reply[start..]).unwrap()["ok"], true);
    }

    #[test]
    fn control_last_close_replies_before_attached_disconnect_even_if_reply_is_blocked() {
        for disconnect_requester in [false, true] {
            let session = test_session();
            let (mut attached, _receiver) = add_attached_client(&session);
            attached.set_read_timeout(Some(Duration::from_millis(40))).unwrap();
            let (peer, handler) = start_blocked_final_close(&session);
            let mut byte = [0];
            assert!(matches!(attached.read(&mut byte), Err(error) if
                matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)));
            let status = control_request(&session, serde_json::json!({
                "op":"ctl", "name":"test", "action":"status"
            }));
            assert_eq!(status["ok"], false);
            let (server, mut kill_peer) = UnixStream::pair().unwrap();
            kill_peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            let worker_session = Arc::clone(&session);
            let kill_handler = thread::spawn(move || handle_client(server, worker_session));
            writeln!(kill_peer, r#"{{"op":"kill","name":"test"}}"#).unwrap();
            kill_peer.shutdown(Shutdown::Write).unwrap();
            let mut reply = String::new();
            BufReader::new(kill_peer).read_line(&mut reply).unwrap();
            kill_handler.join().unwrap().unwrap();
            assert_eq!(serde_json::from_str::<serde_json::Value>(&reply).unwrap()["ok"], true);
            assert!(!session.shutdown.load(Ordering::Acquire));
            assert!(matches!(attached.read(&mut byte), Err(error) if
                matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)));

            if disconnect_requester {
                drop(peer);
            } else {
                receive_blocked_close_reply(peer);
            }
            let _ = handler.join().unwrap();
            assert!(session.shutdown.load(Ordering::Acquire));
            attached.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            assert_eq!(attached.read(&mut byte).unwrap(), 0);
        }
    }

    #[test]
    fn recovery_waits_for_last_close_reply_instead_of_emitting_empty_layout() {
        for disconnect_requester in [false, true] {
            let session = test_session();
            let (mut attached, receiver) = add_attached_client(&session);
            attached.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
            let mut stream = lock_state(&session).clients[&1].stream.try_clone().unwrap();
            let (peer, handler) = start_blocked_final_close(&session);
            let worker_session = Arc::clone(&session);
            let (started_tx, started_rx) = mpsc::sync_channel(0);
            let (finished_tx, finished_rx) = mpsc::sync_channel(1);
            let recovery = thread::spawn(move || {
                started_tx.send(()).unwrap();
                let result = write_recovery_snapshot(
                    &mut stream, &receiver, &worker_session, 1, &AtomicBool::new(true), Vec::new(),
                );
                finished_tx.send(result).unwrap();
            });
            started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
            let mut byte = [0];
            assert!(matches!(attached.read(&mut byte), Err(error) if
                matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)));
            assert!(matches!(finished_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
            assert!(!session.shutdown.load(Ordering::Acquire));

            if disconnect_requester {
                drop(peer);
            } else {
                receive_blocked_close_reply(peer);
            }
            let _ = handler.join().unwrap();
            finished_rx.recv_timeout(Duration::from_secs(1)).unwrap().unwrap();
            recovery.join().unwrap();
            attached.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            assert_eq!(attached.read(&mut byte).unwrap(), 0);
        }
    }

    #[test]
    fn kill_without_final_close_still_shuts_down() {
        let session = test_session();
        let (server, mut peer) = UnixStream::pair().unwrap();
        let worker_session = Arc::clone(&session);
        let handler = thread::spawn(move || handle_client(server, worker_session));
        writeln!(peer, r#"{{"op":"kill","name":"test"}}"#).unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        let mut reply = String::new();
        BufReader::new(peer).read_line(&mut reply).unwrap();
        handler.join().unwrap().unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&reply).unwrap()["ok"], true);
        assert!(session.shutdown.load(Ordering::Acquire));
        cleanup(&session);
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;
    #[test]
    fn ordinary_scrolls_use_compact_identity_deltas_through_scrollback_eviction() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(3).unwrap(),
            NonZeroU16::new(8).unwrap(),
            1,
            TerminalReplies::default(),
        );
        parser.process(b"ROW0\r\nROW1\r\nROW2");
        let mut observer = RowObserver::default();
        let mut epoch = 1;
        let mut origin = 0;
        let mut cache = Some(row_frame_from_screen(parser.screen(), 1, epoch, true).unwrap());
        let mut renderer = crate::render::Renderer::default();
        for part in encode_row_frame_parts(cache.as_ref().unwrap().clone()).unwrap() {
            renderer.apply_frame(ROW_CHECKPOINT, &part).unwrap();
        }

        for (output, expected_text, expected_evictions) in
            [(b"\r\nNEW1".as_slice(), "NEW1", 0_usize), (b"\r\nNEW2".as_slice(), "NEW2", 1_usize)]
        {
            let old_history_len = parser.screen().scrollback_len();
            let invalidated = observer.observe(output, 3);
            parser.process(output);
            let evicted = std::mem::take(&mut parser.callbacks_mut().dropped_primary_rows);
            assert_eq!(evicted, expected_evictions);
            let scrolled_rows = parser
                .screen()
                .scrollback_len()
                .saturating_sub(old_history_len)
                .saturating_add(evicted);
            assert_eq!(scrolled_rows, 1);
            assert!(!update_row_identity(
                &mut epoch,
                &mut origin,
                &mut cache,
                &observer,
                invalidated,
                parser.screen().alternate_screen(),
                scrolled_rows,
                parser.screen().scrollback_len(),
            ));

            let current =
                row_frame_with_origin(parser.screen(), 1, epoch, origin, false).unwrap();
            let delta = changed_row_frame(
                current.clone(),
                cache.as_ref().expect("normal scroll retains the cache"),
            );
            assert!(!delta.checkpoint);
            assert_eq!(delta.origin, origin);
            assert_eq!(delta.cells.len(), 1);
            assert_eq!(delta.cells[0].index, 2);
            assert_eq!(delta.cells[0].id, origin + 2);
            assert_eq!(delta.cells[0].start_col, 0);
            assert_eq!(delta.cells[0].cells.len(), 8);
            for part in encode_row_frame_parts(delta).unwrap() {
                renderer.apply_frame(ROW_UPDATE, &part).unwrap();
            }
            let rendered = renderer.test_row_screen(1).unwrap();
            assert_eq!(rendered.origin, current.origin);
            assert_eq!(rendered.cells, current.cells);
            let last_row: String = current.cells[2]
                .cells
                .iter()
                .map(|cell| cell.contents.as_str())
                .collect();
            assert!(last_row.contains(expected_text));
            assert_eq!(parser.screen().scrollback_len(), 1);
            cache = Some(current);
        }
        assert_eq!(origin, 2);
        assert_eq!(renderer.test_row_screen(1).unwrap().origin, 2);
        assert_eq!(
            renderer.test_row_screen(1).unwrap().cells.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![2_u64, 3, 4]
        );
    }
    #[test]
    fn batched_scroll_sends_final_retained_departed_row() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(8).unwrap(),
            10,
        );
        parser.process(b"a\r\nb\r\nc");
        let end = u64::try_from(parser.screen().scrollback_len()).unwrap();
        assert!(end > 0);
        let payload =
            observed_history_payload(parser.screen_mut(), 7, 3, 0, end).unwrap();
        let observed = crate::row_state::decode_observed_history(&payload).unwrap();
        assert_eq!((observed.start, observed.end), (0, end));
        assert!(observed.rows.iter().any(|row| {
            row.cells
                .iter()
                .any(|cell| cell.contents.contains('a'))
        }));
    }
    #[test]
    fn oversized_observed_history_is_rejected_before_row_allocation() {
        let cols = NonZeroU16::new(60_000).unwrap();
        let mut parser = vt100::Parser::new(NonZeroU16::new(2).unwrap(), cols, 4);
        parser.process(b"first\r\nsecond\r\n");
        let end = u64::try_from(parser.screen().scrollback_len()).unwrap();
        assert!(end > 0);
        let payload = observed_history_payload(parser.screen_mut(), 7, 3, 0, end).unwrap();
        assert!(payload.len() <= crate::row_state::MAX_HISTORY_RANGE_BYTES);
        let observed = crate::row_state::decode_observed_history(&payload).unwrap();
        assert!(observed.rows.is_empty());
    }

    #[test]
    fn primary_scroll_identity_tracks_rows_across_scrollback_eviction() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(16).unwrap(),
            1,
            TerminalReplies::default(),
        );
        let mut observer = RowObserver::default();
        let mut epoch = 1;
        let mut origin = 0;
        let mut cache = Some(row_frame_from_screen(parser.screen(), 1, epoch, true).unwrap());
        let old_history_len = parser.screen().scrollback_len();
        let output = b"one\r\ntwo\r\nthree\r\nfour\r\n";
        let observer_invalidated = observer.observe(output, 2);
        parser.process(output);
        let evicted = std::mem::take(&mut parser.callbacks_mut().dropped_primary_rows);
        let new_history_len = parser.screen().scrollback_len();
        let scrolled_rows = new_history_len
            .saturating_sub(old_history_len)
            .saturating_add(evicted);
        assert!(!update_row_identity(
            &mut epoch,
            &mut origin,
            &mut cache,
            &observer,
            observer_invalidated,
            parser.screen().alternate_screen(),
            scrolled_rows,
            parser.screen().scrollback_len(),
        ));
        assert_eq!(scrolled_rows, 3);
        assert_eq!(parser.screen().scrollback_len(), 1);
        assert_eq!(epoch, 1);
        assert_eq!(origin, 3);
        let scrolled = row_frame_with_origin(parser.screen(), 1, epoch, origin, true).unwrap();
        assert_eq!(scrolled.origin, 3);
        assert_eq!(scrolled.cells[0].id, 3);
        assert_eq!(scrolled.cells[1].id, 4);
        assert_eq!(cache.as_ref().unwrap().origin, 0);
    }

    #[test]
    fn fragmented_alternate_and_partial_scroll_sequences_invalidate_identity() {
        let mut observer = RowObserver::default();
        let mut epoch = 1;
        let mut origin = 9;
        let mut cache = Some(row_frame_from_screen(
            vt100::Parser::new(
                NonZeroU16::new(4).unwrap(),
                NonZeroU16::new(8).unwrap(),
                8,
            )
            .screen(),
            2,
            epoch,
            true,
        )
        .unwrap());

        assert!(!observer.observe(b"\x1b[?104", 4));
        assert!(observer.observe(b"9h", 4));
        assert!(observer.classifier.alternate_screen);
        assert!(update_row_identity(
            &mut epoch,
            &mut origin,
            &mut cache,
            &observer,
            true,
            true,
            0,
            0,
        ));
        assert_eq!((epoch, origin), (2, 0));
        assert!(cache.is_none());

        assert!(!observer.observe(b"\x1b[2;", 4));
        assert!(observer.observe(b"3r", 4));
        assert!(!observer.classifier.full_scroll_region);
        assert!(update_row_identity(
            &mut epoch,
            &mut origin,
            &mut cache,
            &observer,
            true,
            observer.classifier.alternate_screen,
            0,
            0,
        ));
        assert_eq!(epoch, 3);
        let linefeed_invalidated = observer.observe(b"\n", 4);
        assert!(linefeed_invalidated);
        assert!(update_row_identity(
            &mut epoch,
            &mut origin,
            &mut cache,
            &observer,
            linefeed_invalidated,
            observer.classifier.alternate_screen,
            0,
            0,
        ));
        assert_eq!(epoch, 4);
        assert!(observer.observe(b"\x1bc", 4));
        assert!(observer.classifier.full_scroll_region);
        assert!(!observer.classifier.alternate_screen);
    }

    #[test]
    fn fragmented_osc_titles_preserve_row_identity() {
        for (prefix, suffix) in [
            (&b"\x1b]0;title"[..], &b"\x07"[..]),
            (&b"\x1b]1;icon"[..], &b"\x07"[..]),
            (&b"\x1b]2;window"[..], &b"\x07"[..]),
        ] {
            let parser =
                vt100::Parser::new(NonZeroU16::new(2).unwrap(), NonZeroU16::new(8).unwrap(), 8);
            let mut observer = RowObserver::default();
            let mut epoch = 5;
            let mut origin = 3;
            let mut cache = Some(row_frame_from_screen(parser.screen(), 2, epoch, true).unwrap());

            assert!(!observer.observe(prefix, 2));
            assert!(!observer.observe(suffix, 2));
            assert!(!update_row_identity(
                &mut epoch,
                &mut origin,
                &mut cache,
                &observer,
                false,
                false,
                0,
                0,
            ));
            assert_eq!((epoch, origin), (5, 3));
            assert!(cache.is_some());
        }

        assert!(RowObserver::default().observe(b"\x1b]10;rgb:ff/ff/ff\x07", 2));
    }

    #[test]
    fn genuine_invalidation_readdresses_retained_history_for_fetch() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(8).unwrap(),
            20,
            TerminalReplies::default(),
        );
        parser.process(b"old1\r\nold2\r\nold3\r\nold4");
        let mut observer = RowObserver::default();
        let mut epoch = 1;
        let mut origin = 0;
        let mut cache = Some(row_frame_from_screen(parser.screen(), 7, epoch, true).unwrap());

        let invalidated = observer.observe(b"\x1b[2J", 2);
        parser.process(b"\x1b[2J");
        assert!(invalidated);
        let retained_history_rows = parser.screen().scrollback_len();
        assert!(retained_history_rows > 0);
        assert!(update_row_identity(
            &mut epoch,
            &mut origin,
            &mut cache,
            &observer,
            invalidated,
            parser.screen().alternate_screen(),
            0,
            retained_history_rows,
        ));
        assert_eq!(origin, retained_history_rows as u64);

        let history = history_row_range_from_screen(
            parser.screen_mut(),
            7,
            epoch,
            origin,
            epoch,
            0,
            retained_history_rows,
            19,
        )
        .unwrap();
        assert_eq!(history.available_start, 0);
        assert!(!history.rows.is_empty());
        assert!(history.rows.iter().any(|row| {
            let text = row
                .cells
                .iter()
                .map(|cell| cell.contents.as_str())
                .collect::<String>();
            text.contains("old1")
        }));
    }

    #[test]
    fn resize_rebases_origin_to_retained_primary_history() {
        let mut parser =
            vt100::Parser::new(NonZeroU16::new(2).unwrap(), NonZeroU16::new(8).unwrap(), 20);
        parser.process(b"row0\r\nrow1\r\nrow2\r\nrow3\r\nrow4\r\nrow5");
        parser.set_size(NonZeroU16::new(3).unwrap(), NonZeroU16::new(8).unwrap());

        let retained_history_rows = parser.screen().scrollback_len();
        assert!(retained_history_rows > 0);
        let epoch = 2;
        let origin = row_history_origin(false, retained_history_rows);
        let history = history_row_range_from_screen(
            parser.screen_mut(),
            9,
            epoch,
            origin,
            epoch,
            0,
            retained_history_rows,
            20,
        )
        .unwrap();
        assert_eq!(history.available_start, 0);
        assert!(!history.rows.is_empty());
        assert_eq!(history.rows[0].id, 0);
    }

    #[test]
    fn leaving_alternate_screen_readdresses_primary_history() {
        let mut parser =
            vt100::Parser::new(NonZeroU16::new(2).unwrap(), NonZeroU16::new(8).unwrap(), 20);
        parser.process(b"primary0\r\nprimary1\r\nprimary2\r\nprimary3");
        let mut observer = RowObserver::default();
        let mut epoch = 1;
        let mut origin = 0;
        let mut cache = Some(row_frame_from_screen(parser.screen(), 10, epoch, true).unwrap());

        for (sequence, alternate) in [(&b"\x1b[?1049h"[..], true), (&b"\x1b[?1049l"[..], false)] {
            let invalidated = observer.observe(sequence, 2);
            parser.process(sequence);
            assert!(invalidated);
            let retained_history_rows = parser.screen().scrollback_len();
            assert!(update_row_identity(
                &mut epoch,
                &mut origin,
                &mut cache,
                &observer,
                invalidated,
                alternate,
                0,
                retained_history_rows,
            ));
        }

        let retained_history_rows = parser.screen().scrollback_len();
        assert!(retained_history_rows > 0);
        assert_eq!(origin, retained_history_rows as u64);
        let history = history_row_range_from_screen(
            parser.screen_mut(),
            10,
            epoch,
            origin,
            epoch,
            0,
            retained_history_rows,
            21,
        )
        .unwrap();
        assert!(!history.rows.is_empty());
        assert!(
            history
                .rows
                .iter()
                .any(|row| row.cells.iter().any(|cell| cell.contents == "p"))
        );
    }

    #[test]
    fn screen_line_and_string_controls_are_conservatively_invalidated() {
        for sequence in [
            &b"\x1b[2J"[..],
            &b"\x1b[3J"[..],
            &b"\x1b[2K"[..],
            &b"\x1b[2S"[..],
            &b"\x1b[2T"[..],
            &b"\x1b[2L"[..],
            &b"\x1b[2M"[..],
            &b"\x1b[?9999h"[..],
            &b"\x1bc"[..],
        ] {
            assert!(
                RowObserver::default().observe(sequence, 4),
                "sequence was not invalidated: {sequence:?}"
            );
        }

        let mut observer = RowObserver::default();
        assert!(observer.observe(b"\x1b]title\x07", 4));
        assert!(observer.observe(b"\x1bP1;2qopaque\x07", 4));
        assert!(observer.observe(b"\x1b[?1049h", 4));
        assert!(observer.classifier.alternate_screen);

        let mut observer = RowObserver::default();
        assert!(observer.observe(b"\x1b_", 4));
        let mut explicit_full_region = RowObserver::default();
        assert!(explicit_full_region.observe(b"\x1b[1;4r", 4));
        assert!(explicit_full_region.classifier.full_scroll_region);
        assert!(explicit_full_region.observe(b"\x1b[0;0r", 4));
        assert!(explicit_full_region.classifier.full_scroll_region);
    }

    #[test]
    fn alternate_screen_margin_changes_do_not_preserve_primary_row_identity() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(4).unwrap(),
            NonZeroU16::new(8).unwrap(),
            8,
            TerminalReplies::default(),
        );
        parser.process(b"\x1b[1;1HAAAA\x1b[2;1HBBBB\x1b[3;1HCCCC\x1b[4;1HDDDD");
        assert_eq!(parser.screen().cell(1, 0).unwrap().contents(), "B");
        assert_eq!(parser.screen().cell(2, 0).unwrap().contents(), "C");
        let mut observer = RowObserver::default();
        let mut epoch = 1;
        let mut origin = 0;
        let mut cache = Some(row_frame_from_screen(parser.screen(), 1, epoch, true).unwrap());

        // The primary keeps margins 2–3 while the alternate gets reset to full-screen.
        let controls = b"\x1b[2;3r\x1b[?1049h\x1b[r\x1b[?1049l";
        let invalidated = observer.observe(controls, 4);
        parser.process(controls);
        assert!(invalidated);
        assert!(update_row_identity(
            &mut epoch,
            &mut origin,
            &mut cache,
            &observer,
            invalidated,
            parser.screen().alternate_screen(),
            0,
            parser.screen().scrollback_len(),
        ));
        assert_eq!(epoch, 2);

        // A primary partial-region LF moves rows without creating scrollback.
        let linefeed = b"\x1b[3;1H\n";
        let invalidated = observer.observe(linefeed, 4);
        parser.process(linefeed);
        assert!(invalidated);
        assert_eq!(parser.screen().scrollback_len(), 0);
        assert_eq!(parser.screen().cell(1, 0).unwrap().contents(), "C");
        assert_eq!(parser.screen().cell(2, 0).unwrap().contents(), "");
        assert!(parser.screen().contents_formatted().contains("CCCC"));
        assert!(update_row_identity(
            &mut epoch,
            &mut origin,
            &mut cache,
            &observer,
            invalidated,
            parser.screen().alternate_screen(),
            0,
            parser.screen().scrollback_len(),
        ));
        assert_eq!(epoch, 3);
        assert_eq!(origin, 0);
        assert!(cache.is_none());
    }

    #[test]
    fn malformed_alternate_exit_keeps_primary_margin_uncertain() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(4).unwrap(),
            NonZeroU16::new(8).unwrap(),
            8,
            TerminalReplies::default(),
        );
        parser.process(b"\x1b[1;1HAAAA\x1b[2;1HBBBB\x1b[3;1HCCCC\x1b[4;1HDDDD");
        let mut observer = RowObserver::default();
        let mut epoch = 1;
        let mut origin = 0;
        let mut cache = Some(row_frame_from_screen(parser.screen(), 1, epoch, true).unwrap());

        let enter_alternate = b"\x1b[2;3r\x1b[?1049h\x1b[r";
        let invalidated = observer.observe(enter_alternate, 4);
        parser.process(enter_alternate);
        assert!(invalidated);
        assert!(parser.screen().alternate_screen());
        assert!(update_row_identity(
            &mut epoch,
            &mut origin,
            &mut cache,
            &observer,
            invalidated,
            parser.screen().alternate_screen(),
            0,
            parser.screen().scrollback_len(),
        ));
        assert_eq!(epoch, 2);

        // vt100 dispatches this intermediate-bearing private mode and restores primary margins.
        let malformed_exit = b"\x1b[?1049 l";
        let invalidated = observer.observe(malformed_exit, 4);
        parser.process(malformed_exit);
        assert!(invalidated);
        assert!(!parser.screen().alternate_screen());
        assert!(!observer.classifier.full_scroll_region);
        assert!(update_row_identity(
            &mut epoch,
            &mut origin,
            &mut cache,
            &observer,
            invalidated,
            parser.screen().alternate_screen(),
            0,
            parser.screen().scrollback_len(),
        ));
        assert_eq!(epoch, 3);

        // The server synchronizes active-screen state from vt100 before observing the next read.
        observer.classifier.alternate_screen = parser.screen().alternate_screen();
        let linefeed = b"\x1b[3;1H\n";
        let invalidated = observer.observe(linefeed, 4);
        parser.process(linefeed);
        assert!(invalidated);
        assert_eq!(parser.screen().scrollback_len(), 0);
        assert_eq!(parser.screen().cell(1, 0).unwrap().contents(), "C");
        assert_eq!(parser.screen().cell(2, 0).unwrap().contents(), "");
        assert!(update_row_identity(
            &mut epoch,
            &mut origin,
            &mut cache,
            &observer,
            invalidated,
            parser.screen().alternate_screen(),
            0,
            parser.screen().scrollback_len(),
        ));
        assert_eq!(epoch, 4);
        assert!(cache.is_none());
    }

    #[test]
    fn overflowing_csi_keeps_scroll_region_uncertain_across_reads() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(4).unwrap(),
            NonZeroU16::new(8).unwrap(),
            8,
            TerminalReplies::default(),
        );
        parser.process(b"\x1b[1;1HAAAA\x1b[2;1HBBBB\x1b[3;1HCCCC\x1b[4;1HDDDD");
        assert_eq!(parser.screen().cell(1, 0).unwrap().contents(), "B");
        assert_eq!(parser.screen().cell(2, 0).unwrap().contents(), "C");
        let mut observer = RowObserver::default();
        let mut epoch = 1;
        let mut origin = 0;
        let mut cache = Some(row_frame_from_screen(parser.screen(), 1, epoch, true).unwrap());
        let mut overflowing_margin = b"\x1b[2;3;".to_vec();
        for _ in 0..32 {
            overflowing_margin.extend_from_slice(b"0;");
        }
        overflowing_margin.push(b'r');

        let invalidated = observer.observe(&overflowing_margin, 4);
        parser.process(&overflowing_margin);
        assert!(invalidated);
        assert!(!observer.classifier.full_scroll_region);
        assert!(update_row_identity(
            &mut epoch,
            &mut origin,
            &mut cache,
            &observer,
            invalidated,
            parser.screen().alternate_screen(),
            0,
            parser.screen().scrollback_len(),
        ));
        assert_eq!(epoch, 2);

        let linefeed = b"\x1b[3;1H\n";
        let invalidated = observer.observe(linefeed, 4);
        parser.process(linefeed);
        assert!(invalidated);
        assert_eq!(parser.screen().scrollback_len(), 0);
        assert_eq!(parser.screen().cell(1, 0).unwrap().contents(), "C");
        assert_eq!(parser.screen().cell(2, 0).unwrap().contents(), "");
        assert!(parser.screen().contents_formatted().contains("CCCC"));
        assert!(update_row_identity(
            &mut epoch,
            &mut origin,
            &mut cache,
            &observer,
            invalidated,
            parser.screen().alternate_screen(),
            0,
            parser.screen().scrollback_len(),
        ));
        assert_eq!(epoch, 3);
        assert_eq!(origin, 0);
        assert!(cache.is_none());
    }

    #[test]
    fn split_csi_recovery_uses_server_row_checkpoint_and_delta() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(8).unwrap(),
            10,
        );
        let initial = row_frame_from_screen(parser.screen(), 7, 1, true).unwrap();
        let mut renderer = crate::render::Renderer::default();
        for part in encode_row_frame_parts(initial.clone()).unwrap() {
            renderer.apply_frame(ROW_CHECKPOINT, &part).unwrap();
        }

        parser.process(b"\x1b[1;31");
        let after_prefix = row_frame_from_screen(parser.screen(), 7, 1, false).unwrap();
        let prefix_delta = changed_row_frame(after_prefix, &initial);
        for part in encode_row_frame_parts(prefix_delta).unwrap() {
            renderer.apply_frame(ROW_UPDATE, &part).unwrap();
        }

        let raw_output = [&7_u64.to_be_bytes()[..], b"mRECOVERED"].concat();
        assert!(
            renderer
                .apply_frame(crate::render::BUFFER_OUTPUT, &raw_output)
                .is_err()
        );

        let recovery = row_frame_from_screen(parser.screen(), 7, 2, true).unwrap();
        for part in encode_row_frame_parts(recovery.clone()).unwrap() {
            renderer.apply_frame(ROW_CHECKPOINT, &part).unwrap();
        }
        parser.process(b"mRECOVERED");
        let after_continuation = row_frame_from_screen(parser.screen(), 7, 2, false).unwrap();
        let continuation_delta = changed_row_frame(after_continuation, &recovery);
        for part in encode_row_frame_parts(continuation_delta).unwrap() {
            renderer.apply_frame(ROW_UPDATE, &part).unwrap();
        }

        let server_cell = parser.screen().cell(0, 0).unwrap();
        assert_eq!(server_cell.contents(), "R");
        assert_eq!(server_cell.fgcolor(), vt100::Color::Idx(1));
        assert!(server_cell.bold());
        let client_cell = &renderer.test_row_screen(7).unwrap().cells[0].cells[0];
        assert_eq!(client_cell.contents, "R");
        assert_eq!(
            client_cell.foreground,
            crate::row_state::ColorRecord::Indexed(1)
        );
        assert!(client_cell.bold);
        assert!(!renderer.test_has_legacy_parser(7));
    }

    #[test]
    fn pending_wrap_cursor_sentinel_survives_checkpoint_and_next_character() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(4).unwrap(),
            10,
        );
        parser.process(b"abcd");
        let checkpoint = row_frame_from_screen(parser.screen(), 14, 1, true).unwrap();
        assert_eq!(checkpoint.cursor_col, checkpoint.cols);
        let checkpoint_parts = encode_row_frame_parts(checkpoint.clone()).unwrap();
        let checkpoint_frames: Vec<_> = checkpoint_parts
            .into_iter()
            .map(|payload| (ROW_CHECKPOINT, payload))
            .collect();
        let mut renderer = crate::render::Renderer::default();
        renderer.validate_row_parts(&checkpoint_frames).unwrap();
        for (_, payload) in checkpoint_frames {
            renderer.apply_frame(ROW_CHECKPOINT, &payload).unwrap();
        }
        assert_eq!(
            renderer.test_row_screen(14).unwrap().cursor_col,
            checkpoint.cols
        );

        parser.process(b"e");
        let after = row_frame_from_screen(parser.screen(), 14, 1, false).unwrap();
        let delta = changed_row_frame(after.clone(), &checkpoint);
        let update_frames: Vec<_> = encode_row_frame_parts(delta)
            .unwrap()
            .into_iter()
            .map(|payload| (ROW_UPDATE, payload))
            .collect();
        renderer.validate_row_parts(&update_frames).unwrap();
        for (_, payload) in update_frames {
            renderer.apply_frame(ROW_UPDATE, &payload).unwrap();
        }
        let restored = renderer.test_row_screen(14).unwrap();
        assert_eq!(restored.cells[1].cells[0].contents, "e");
        assert!(restored.cells[0].wrapped);
        assert_eq!(
            (restored.cursor_row, restored.cursor_col),
            (after.cursor_row, after.cursor_col)
        );
    }
    #[test]
    fn blank_row_checkpoint_is_compact_and_applied_atomically() {
        let parser = vt100::Parser::new(
            NonZeroU16::new(60).unwrap(),
            NonZeroU16::new(200).unwrap(),
            10,
        );
        let frame = row_frame_from_screen(parser.screen(), 9, 1, true).unwrap();
        let parts = encode_row_frame_parts(frame).unwrap();
        assert_eq!(parts.len(), 1);
        assert!(parts.iter().all(|part| part.len() <= MAX_FRAME));
        assert!(parts.iter().map(Vec::len).sum::<usize>() < 2_759);

        let mut renderer = crate::render::Renderer::default();
        for part in parts {
            renderer.apply_frame(ROW_CHECKPOINT, &part).unwrap();
        }
        assert_eq!(renderer.test_row_screen(9).unwrap().cells.len(), 60);
    }

    #[test]
    fn large_compact_checkpoint_is_fragmented_and_applied_atomically() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(1).unwrap(),
            NonZeroU16::new(2).unwrap(),
            10,
        );
        parser.process(b"x");
        let mut frame = row_frame_from_screen(parser.screen(), 9, 1, true).unwrap();
        let large_cell_bytes = MAX_FRAME / 2 + 4096;
        frame.cells[0].cells[0].contents = "x".repeat(large_cell_bytes);
        frame.cells[0].cells[1].contents = "y".repeat(large_cell_bytes);
        let parts = encode_row_frame_parts(frame).unwrap();
        assert!(parts.len() > 1);
        assert!(parts.iter().map(Vec::len).sum::<usize>() > MAX_FRAME);
        assert!(parts.iter().all(|part| part.len() <= MAX_FRAME));

        let mut renderer = crate::render::Renderer::default();
        for (index, part) in parts.iter().enumerate() {
            renderer.apply_frame(ROW_CHECKPOINT, part).unwrap();
            if index + 1 != parts.len() {
                assert!(renderer.test_row_screen(9).is_none());
            }
        }
        let restored = &renderer.test_row_screen(9).unwrap().cells[0].cells;
        assert_eq!(restored[0].contents.len(), large_cell_bytes);
        assert_eq!(restored[1].contents.len(), large_cell_bytes);
    }
    #[test]
    fn row_records_preserve_unicode_wide_cells_styles_and_wrapping() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(4).unwrap(),
            10,
        );
        parser.process("\x1b[1;3;4;31;44mA界e\u{301}z".as_bytes());
        let rows = extract_row_records(parser.screen(), 3).unwrap();
        assert_eq!(rows[0].cells[0].contents, "A");
        assert_eq!(rows[0].cells[1].contents, "界");
        assert!(rows[0].cells[1].wide);
        assert!(rows[0].cells[2].continuation);
        assert_eq!(rows[0].cells[3].contents, "e\u{301}");
        assert!(rows[0].cells[0].bold);
        assert!(rows[0].cells[0].italic);
        assert!(rows[0].cells[0].underline);
        assert_eq!(rows[0].cells[0].foreground, crate::row_state::ColorRecord::Indexed(1));
        assert_eq!(rows[0].cells[0].background, crate::row_state::ColorRecord::Indexed(4));
        assert!(rows[0].wrapped);
        assert_eq!(rows[1].cells[0].contents, "z");
    }

    #[test]
    fn row_checkpoint_modes_preserve_alternate_cursor_and_bracketed_paste() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(8).unwrap(),
            10,
        );
        parser.process(b"\x1b[?1049h\x1b[?2004h\x1b[?25l");
        let screen = parser.screen();
        assert!(screen.alternate_screen());
        assert!(screen.bracketed_paste());
        assert!(screen.hide_cursor());
        let frame = crate::row_state::RowFrame {
            buffer: 5,
            epoch: 1,
            origin: 1,
            rows: 2,
            cols: 8,
            alternate: screen.alternate_screen(),
            cursor_row: screen.cursor_position().0,
            cursor_col: screen.cursor_position().1,
            cursor_visible: !screen.hide_cursor(),
            bracketed_paste: screen.bracketed_paste(),
            checkpoint: true,
            cells: extract_row_records(screen, 1).unwrap(),
        };
        assert!(frame.alternate);
        assert!(!frame.cursor_visible);
        assert!(frame.bracketed_paste);
        assert_eq!(frame.cells.len(), 2);
        let mut renderer = crate::render::Renderer::default();
        for payload in encode_row_frame_parts(frame.clone()).unwrap() {
            renderer.apply_frame(ROW_CHECKPOINT, &payload).unwrap();
        }
        let restored = renderer.test_row_screen(5).unwrap();
        assert!(restored.alternate);
        assert!(!restored.cursor_visible);
        assert!(restored.bracketed_paste);
        assert_eq!(restored.cursor_row, frame.cursor_row);
        assert_eq!(restored.cursor_col, frame.cursor_col);
    }

    #[test]
    fn negotiated_row_frames_preserve_authority_across_terminal_transitions() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(3).unwrap(),
            NonZeroU16::new(8).unwrap(),
            16,
        );
        let mut renderer = crate::render::Renderer::default();
        let baseline = row_frame_from_screen(parser.screen(), 27, 1, true).unwrap();
        apply_test_row_frame(&mut renderer, ROW_CHECKPOINT, baseline.clone());
        assert_row_state_eq(renderer.test_row_screen(27).unwrap(), &baseline);

        parser.process(b"\x1b[1;31");
        let prefix = row_frame_from_screen(parser.screen(), 27, 1, false).unwrap();
        let delta = changed_row_frame(prefix, &baseline);
        apply_test_row_frame(&mut renderer, ROW_UPDATE, delta);
        parser.process("mA界e\u{301}\x1b[0m".as_bytes());
        let updated = row_frame_from_screen(parser.screen(), 27, 1, false).unwrap();
        let delta = changed_row_frame(updated, &baseline);
        let delta_bytes = encode_row_frame_parts(delta.clone()).unwrap().iter()
            .map(|part| 5 + part.len()).sum::<usize>();
        apply_test_row_frame(&mut renderer, ROW_UPDATE, delta);
        let authoritative = row_frame_from_screen(parser.screen(), 27, 1, true).unwrap();
        assert_row_state_eq(renderer.test_row_screen(27).unwrap(), &authoritative);

        parser.process(b"\x1b[?1049h\x1b[?2004h\x1b[?25l\x1b[1;34mALT");
        let alt = row_frame_from_screen(parser.screen(), 27, 2, true).unwrap();
        apply_test_row_frame(&mut renderer, ROW_CHECKPOINT, alt.clone());
        assert_row_state_eq(renderer.test_row_screen(27).unwrap(), &alt);
        assert!(alt.alternate);
        assert!(alt.bracketed_paste);
        assert!(!alt.cursor_visible);

        parser.process(b"\x1b[?1049l");
        let primary = row_frame_from_screen(parser.screen(), 27, 3, true).unwrap();
        apply_test_row_frame(&mut renderer, ROW_CHECKPOINT, primary.clone());
        assert_row_state_eq(renderer.test_row_screen(27).unwrap(), &primary);
        assert!(!primary.alternate);
        assert_eq!(primary.cells[0].cells[0].contents, "A");
        assert!(delta_bytes > 0);
        parser.set_size(NonZeroU16::new(4).unwrap(), NonZeroU16::new(6).unwrap());
        let resized = row_frame_from_screen(parser.screen(), 27, 4, true).unwrap();
        apply_test_row_frame(&mut renderer, ROW_CHECKPOINT, resized.clone());
        assert_row_state_eq(renderer.test_row_screen(27).unwrap(), &resized);
        assert_eq!((resized.rows, resized.cols), (4, 6));
        parser.process(b"\x1b[3J");
        let history_reset = row_frame_from_screen(parser.screen(), 27, 5, true).unwrap();
        apply_test_row_frame(&mut renderer, ROW_CHECKPOINT, history_reset.clone());
        assert_row_state_eq(renderer.test_row_screen(27).unwrap(), &history_reset);
    }

    #[test]
    fn sparse_row_update_bandwidth_is_measured_against_checkpoint() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            100,
        );
        let checkpoint = row_frame_from_screen(parser.screen(), 28, 1, true).unwrap();
        let checkpoint_bytes = encode_row_frame_parts(checkpoint.clone()).unwrap().iter()
            .map(|part| 5 + part.len()).sum::<usize>();
        parser.process(b"\x1b[1;31mX");
        let delta = changed_row_frame(
            row_frame_from_screen(parser.screen(), 28, 1, false).unwrap(),
            &checkpoint,
        );
        assert_eq!(delta.cells.len(), 1);
        assert_eq!(delta.cells[0].start_col, 0);
        assert_eq!(delta.cells[0].cells.len(), 1);
        let update_bytes = encode_row_frame_parts(delta).unwrap().iter()
            .map(|part| 5 + part.len()).sum::<usize>();
        assert!(update_bytes < checkpoint_bytes, "update={update_bytes}, checkpoint={checkpoint_bytes}");
    }

    fn apply_test_row_frame(
        renderer: &mut crate::render::Renderer,
        kind: u8,
        frame: crate::row_state::RowFrame,
    ) {
        for payload in encode_row_frame_parts(frame).unwrap() {
            renderer.apply_frame(kind, &payload).unwrap();
        }
    }

    fn assert_row_state_eq(
        actual: &crate::row_state::RowFrame,
        expected: &crate::row_state::RowFrame,
    ) {
        assert_eq!(actual.buffer, expected.buffer);
        assert_eq!(actual.epoch, expected.epoch);
        assert_eq!(actual.origin, expected.origin);
        assert_eq!((actual.rows, actual.cols), (expected.rows, expected.cols));
        assert_eq!(actual.alternate, expected.alternate);
        assert_eq!((actual.cursor_row, actual.cursor_col), (expected.cursor_row, expected.cursor_col));
        assert_eq!(actual.cursor_visible, expected.cursor_visible);
        assert_eq!(actual.bracketed_paste, expected.bracketed_paste);
        assert_eq!(actual.cells, expected.cells);
    }


    #[test]
    fn cursor_only_vim_changes_use_a_compact_delta() {
        let previous = serde_json::json!({
            "buffer": 3,
            "cursor_row": 1,
            "cursor_col": 2,
            "mode": "normal"
        });
        let mut current = previous.clone();
        current["cursor_row"] = serde_json::json!(4);
        current["cursor_col"] = serde_json::json!(7);
        let delta = vim_cursor_delta(
            &serde_json::to_vec(&previous).unwrap(),
            &serde_json::to_vec(&current).unwrap(),
        )
        .unwrap();
        assert_eq!(&delta[..8], &3_u64.to_be_bytes());
        assert_eq!(&delta[8..16], &4_u64.to_be_bytes());
        assert_eq!(&delta[16..18], &7_u16.to_be_bytes());

        current["mode"] = serde_json::json!("insert");
        assert!(
            vim_cursor_delta(
                &serde_json::to_vec(&previous).unwrap(),
                &serde_json::to_vec(&current).unwrap()
            )
            .is_none()
        );
    }

    #[test]
    fn retained_vim_snapshot_baseline_enables_later_cursor_deltas() {
        let snapshot = |row, col, mode| {
            serde_json::to_vec(&serde_json::json!({
                "buffer": 3,
                "cursor_row": row,
                "cursor_col": col,
                "mode": mode
            }))
            .unwrap()
        };
        let mut baseline = None;
        let (unchanged, delta) =
            retain_vim_snapshot(&mut baseline, &snapshot(1, 2, "normal"), true);
        assert!(!unchanged);
        assert!(delta.is_none());

        let (unchanged, delta) =
            retain_vim_snapshot(&mut baseline, &snapshot(1, 3, "normal"), false);
        assert!(!unchanged);
        assert_eq!(delta.unwrap()[16..], 3_u16.to_be_bytes());

        let (unchanged, delta) =
            retain_vim_snapshot(&mut baseline, &snapshot(1, 3, "insert"), false);
        assert!(!unchanged);
        assert!(delta.is_none());

        let (unchanged, delta) =
            retain_vim_snapshot(&mut baseline, &snapshot(2, 3, "insert"), false);
        assert!(!unchanged);
        assert_eq!(delta.unwrap()[8..16], 2_u64.to_be_bytes());
    }



    #[test]
    fn input_ack_wire_shape_is_versioned() {
        let (mut stream, mut peer) = UnixStream::pair().unwrap();
        write_message(&mut stream, Outgoing::InputAck(5, 9, true)).unwrap();
        let (kind, revisioned) = read_frame(&mut peer).unwrap().unwrap();
        assert_eq!(kind, INPUT_ACK);
        assert_eq!(revisioned.len(), 16);
        assert_eq!(&revisioned[..8], &5_u64.to_be_bytes());
        assert_eq!(&revisioned[8..], &9_u64.to_be_bytes());

        write_message(&mut stream, Outgoing::InputAck(6, 10, false)).unwrap();
        let (kind, legacy) = read_frame(&mut peer).unwrap().unwrap();
        assert_eq!(kind, INPUT_ACK);
        assert_eq!(legacy, 6_u64.to_be_bytes());
    }

    #[test]
    fn compact_vim_frame_falls_back_for_legacy_clients() {
        let (sync_stream, _sync_peer) = UnixStream::pair().unwrap();
        let (legacy_stream, _legacy_peer) = UnixStream::pair().unwrap();
        let (sync_sender, sync_receiver) = mpsc::sync_channel(4);
        let (legacy_sender, legacy_receiver) = mpsc::sync_channel(4);
        let make_client = |sender, stream, state_sync| Client {
            sender,
            stream,
            rows: 24,
            cols: 80,
            resize_step: 5,
            initial_attach_version: None,
            continuation_version: None,
            row_attach: false,
            history_rows: false,
            state_sync,
            state_revision_version: if state_sync { 2 } else { 0 },
            pending_checkpoint_id: None,
            resize_ack: false,
            vim_baselines: HashSet::new(),
            continuation_baselines: HashSet::new(),
            snapshot_only: Arc::new(AtomicBool::new(false)),
            refresh_pending: Arc::new(AtomicBool::new(false)),
            last_input_seq: None,
            resize_sequence: 0,
            pending_yanks: Vec::new(),
        };
        let clients = HashMap::from([
            (1, make_client(sync_sender, sync_stream, true)),
            (2, make_client(legacy_sender, legacy_stream, false)),
        ]);
        let mut state = SessionState {
            clients,
            buffers: HashMap::new(),
            buffer_names: HashMap::new(),
            order: Vec::new(),
            layout: WindowLayout::new(1),
            history_offsets: HashMap::new(),
            next_buffer: 2,
            layout_command_owner: None,
            state_revision: 0,
            state_event_pending: false,
        };
        broadcast(
            &mut state,
            Outgoing::VimCursor(b"delta".to_vec(), b"complete state".to_vec()),
        );
        assert!(matches!(
            sync_receiver.try_recv(),
            Ok(Outgoing::Revision(1))
        ));
        assert!(matches!(sync_receiver.try_recv(), Ok(Outgoing::VimCursor(_, _))));
        assert!(matches!(
            legacy_receiver.try_recv(),
            Ok(Outgoing::VimState(bytes)) if bytes.as_slice() == b"complete state"
        ));
    }
    #[test]
    fn confirmed_yank_is_delivered_once_only_to_initiating_client() {
        let (stream_one, _peer_one) = UnixStream::pair().unwrap();
        let (stream_two, _peer_two) = UnixStream::pair().unwrap();
        let (sender_one, receiver_one) = mpsc::sync_channel(4);
        let (sender_two, receiver_two) = mpsc::sync_channel(4);
        let make_client = |sender, stream| Client {
            sender,
            stream,
            rows: 24,
            cols: 80,
            resize_step: 5,
            initial_attach_version: Some(2),
            continuation_version: Some(2),
            row_attach: true,
            history_rows: true,
            state_sync: true,
            state_revision_version: 4,
            pending_checkpoint_id: None,
            resize_ack: true,
            vim_baselines: HashSet::new(),
            continuation_baselines: HashSet::new(),
            snapshot_only: Arc::new(AtomicBool::new(false)),
            refresh_pending: Arc::new(AtomicBool::new(false)),
            last_input_seq: None,
            resize_sequence: 0,
            pending_yanks: Vec::new(),
        };
        let mut state = SessionState {
            clients: HashMap::from([
                (1, make_client(sender_one, stream_one)),
                (2, make_client(sender_two, stream_two)),
            ]),
            buffers: HashMap::new(),
            buffer_names: HashMap::new(),
            order: Vec::new(),
            layout: WindowLayout::new(1),
            history_offsets: HashMap::new(),
            next_buffer: 3,
            layout_command_owner: None,
            state_revision: 0,
            state_event_pending: false,
        };

        enqueue_yank(&mut state, 1, b"confirmed".to_vec());

        assert!(matches!(
            receiver_one.try_recv(),
            Ok(Outgoing::Yank(bytes)) if bytes == b"confirmed"
        ));
        assert!(receiver_one.try_recv().is_err());
        assert!(receiver_two.try_recv().is_err());
    }
    #[test]
    fn row_frames_are_sent_only_to_negotiated_clients() {
        let (legacy_stream, _legacy_peer) = UnixStream::pair().unwrap();
        let (row_stream, _row_peer) = UnixStream::pair().unwrap();
        let (legacy_sender, legacy_receiver) = mpsc::sync_channel(4);
        let (row_sender, row_receiver) = mpsc::sync_channel(4);
        let make_client = |sender, stream, row_attach: bool, history_rows| Client {
            sender,
            stream,
            rows: 24,
            cols: 80,
            resize_step: 5,
            initial_attach_version: row_attach.then_some(2),
            continuation_version: None,
            row_attach,
            history_rows,
            state_sync: false,
            state_revision_version: 0,
            pending_checkpoint_id: None,
            resize_ack: false,
            vim_baselines: HashSet::new(),
            continuation_baselines: HashSet::new(),
            snapshot_only: Arc::new(AtomicBool::new(false)),
            refresh_pending: Arc::new(AtomicBool::new(false)),
            last_input_seq: None,
            resize_sequence: 0,
            pending_yanks: Vec::new(),
        };
        let mut state = SessionState {
            clients: HashMap::from([
                (1, make_client(legacy_sender, legacy_stream, false, false)),
                (2, make_client(row_sender, row_stream, true, true)),
            ]),
            buffers: HashMap::new(),
            buffer_names: HashMap::new(),
            order: Vec::new(),
            layout: WindowLayout::new(1),
            history_offsets: HashMap::new(),
            next_buffer: 2,
            layout_command_owner: None,
            state_revision: 0,
            state_event_pending: false,
        };
        broadcast(
            &mut state,
            Outgoing::BufferSnapshot(b"legacy".to_vec()),
        );
        broadcast(
            &mut state,
            Outgoing::RowCheckpoint(b"rows".to_vec()),
        );
        assert!(matches!(
            legacy_receiver.try_recv(),
            Ok(Outgoing::BufferSnapshot(bytes)) if bytes.as_slice() == b"legacy"
        ));
        assert!(legacy_receiver.try_recv().is_err());
        assert!(matches!(
            row_receiver.try_recv(),
            Ok(Outgoing::RowCheckpoint(bytes)) if bytes.as_slice() == b"rows"
        ));
        assert!(row_receiver.try_recv().is_err());
        broadcast(&mut state, Outgoing::ObservedHistoryRows(b"history".to_vec()));
        assert!(legacy_receiver.try_recv().is_err());
        assert!(matches!(
            row_receiver.try_recv(),
            Ok(Outgoing::ObservedHistoryRows(bytes)) if bytes.as_slice() == b"history"
        ));
    }
    #[test]
    fn state_revision_precedes_updates_and_acknowledges_same_boundary() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let (sender, receiver) = mpsc::sync_channel(16);
        let client_id = 1;
        let clients = HashMap::from([(
            client_id,
            Client {
                sender,
                stream,
                rows: 24,
                cols: 80,
                resize_step: 5,
                initial_attach_version: None,
                continuation_version: None,
                row_attach: false,
                history_rows: false,
                state_sync: true,
                state_revision_version: 2,
                pending_checkpoint_id: None,
                resize_ack: false,
                vim_baselines: HashSet::new(),
                continuation_baselines: HashSet::new(),
                snapshot_only: Arc::new(AtomicBool::new(false)),
                refresh_pending: Arc::new(AtomicBool::new(false)),
                last_input_seq: None,
                resize_sequence: 0,
                pending_yanks: Vec::new(),
            },
        )]);
        let mut state = SessionState {
            clients,
            buffers: HashMap::new(),
            buffer_names: HashMap::new(),
            order: Vec::new(),
            layout: WindowLayout::new(1),
            history_offsets: HashMap::new(),
            next_buffer: 2,
            layout_command_owner: None,
            state_revision: 0,
            state_event_pending: false,
        };

        broadcast(&mut state, Outgoing::BufferOutput(b"pty".to_vec()));
        broadcast(&mut state, Outgoing::Layout(Vec::new()));
        broadcast(&mut state, Outgoing::BufferSnapshot(b"resize".to_vec()));
        finish_state_event(&mut state);
        acknowledge_input(&mut state, client_id, 12, false);

        assert!(matches!(receiver.try_recv(), Ok(Outgoing::Revision(1))));
        assert!(matches!(receiver.try_recv(), Ok(Outgoing::BufferOutput(_))));
        assert!(matches!(receiver.try_recv(), Ok(Outgoing::Revision(1))));
        assert!(matches!(receiver.try_recv(), Ok(Outgoing::Layout(_))));
        assert!(matches!(receiver.try_recv(), Ok(Outgoing::Revision(1))));
        assert!(matches!(receiver.try_recv(), Ok(Outgoing::BufferSnapshot(_))));
        assert!(matches!(receiver.try_recv(), Ok(Outgoing::StateEventEnd(1, None))));
        assert!(matches!(receiver.try_recv(), Ok(Outgoing::Revision(1))));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Outgoing::InputAck(12, 1, true))
        ));
        assert!(matches!(receiver.try_recv(), Ok(Outgoing::StateEventEnd(1, None))));
        broadcast(&mut state, Outgoing::Layout(b"next transaction".to_vec()));
        finish_state_event(&mut state);
        assert!(matches!(receiver.try_recv(), Ok(Outgoing::Revision(2))));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Outgoing::Layout(bytes)) if bytes.as_slice() == b"next transaction"
        ));
        assert!(matches!(receiver.try_recv(), Ok(Outgoing::StateEventEnd(2, None))));
    }


    #[test]
    fn input_attribution_fence_follows_ack_and_uses_version_four() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let (sender, receiver) = mpsc::sync_channel(8);
        let id = 9;
        let clients = HashMap::from([(
            id,
            Client {
                sender,
                stream,
                rows: 24,
                cols: 80,
                resize_step: 5,
                initial_attach_version: None,
                continuation_version: None,
                row_attach: false,
                history_rows: false,
                state_sync: true,
                state_revision_version: 4,
                pending_checkpoint_id: None,
                resize_ack: false,
                vim_baselines: HashSet::new(),
                continuation_baselines: HashSet::new(),
                snapshot_only: Arc::new(AtomicBool::new(false)),
                refresh_pending: Arc::new(AtomicBool::new(false)),
                last_input_seq: None,
                resize_sequence: 0,
                pending_yanks: Vec::new(),
            },
        )]);
        let mut state = SessionState {
            clients,
            buffers: HashMap::new(),
            buffer_names: HashMap::new(),
            order: Vec::new(),
            layout: WindowLayout::new(1),
            history_offsets: HashMap::new(),
            next_buffer: 2,
            layout_command_owner: None,
            state_revision: 0,
            state_event_pending: true,
        };
        acknowledge_input(&mut state, id, 1, true);
        assert!(matches!(
            receiver.try_recv(),
            Ok(Outgoing::InputAck(1, 1, true))
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Outgoing::StateEventEnd(1, Some(1)))
        ));
        acknowledge_input(&mut state, id, 2, false);
        assert!(matches!(receiver.try_recv(), Ok(Outgoing::Revision(1))));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Outgoing::InputAck(2, 1, true))
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Outgoing::StateEventEnd(1, Some(2)))
        ));
    }
    #[test]
    fn recovery_checkpoint_fences_the_latest_ack_revision() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let (sender, _receiver) = mpsc::sync_channel(8);
        let client_id = 2;
        let clients = HashMap::from([(
            client_id,
            Client {
                sender,
                stream,
                rows: 24,
                cols: 80,
                resize_step: 5,
                initial_attach_version: None,
                continuation_version: None,
                row_attach: false,
                history_rows: false,
                state_sync: true,
                state_revision_version: 3,
                pending_checkpoint_id: Some(77),
                resize_ack: true,
                vim_baselines: HashSet::new(),
                continuation_baselines: HashSet::new(),
                snapshot_only: Arc::new(AtomicBool::new(true)),
                refresh_pending: Arc::new(AtomicBool::new(false)),
                last_input_seq: Some(8),
                resize_sequence: 3,
                pending_yanks: Vec::new(),
            },
        )]);
        let mut state = SessionState {
            clients,
            buffers: HashMap::new(),
            buffer_names: HashMap::new(),
            order: Vec::new(),
            layout: WindowLayout::new(1),
            history_offsets: HashMap::new(),
            next_buffer: 2,
            layout_command_owner: None,
            state_revision: 4,
            state_event_pending: false,
        };
        let messages = recovery_snapshot(&mut state, client_id);
        assert!(matches!(
            messages.first(),
            Some(Outgoing::CheckpointStart(Some(77)))
        ));
        assert!(matches!(messages.get(1), Some(Outgoing::Revision(4))));
        assert!(matches!(
            messages.get(3),
            Some(Outgoing::InputAck(8, 4, true))
        ));
        assert!(matches!(messages.get(4), Some(Outgoing::ResizeAck(3))));
        assert!(matches!(
            messages.last(),
            Some(Outgoing::CheckpointEnd(4))
        ));
    }
    #[test]
    fn revision_capability_is_opt_in_and_versioned() {
        let legacy: Request = serde_json::from_str(r#"{"op":"attach","name":"s"}"#).unwrap();
        assert_eq!(legacy.state_revision_version, None);
        let offered: Request = serde_json::from_str(
            r#"{"op":"attach","state_revision_version":4}"#,
        )
        .unwrap();
        assert_eq!(offered.state_revision_version, Some(4));
        let mut response = identity_response("s");
        response.state_revision_version = offered
            .state_revision_version
            .filter(|version| matches!(version, 2 | 3 | 4));
        assert_eq!(response.state_revision_version, Some(4));
        response.state_revision_version = Some(3).filter(|version| matches!(version, 2 | 3 | 4));
        assert_eq!(response.state_revision_version, Some(3));
        response.state_revision_version = Some(1).filter(|version| matches!(version, 2 | 3 | 4));
        assert_eq!(response.state_revision_version, None);
    }
    #[test]
    fn history_rows_capability_requires_matching_request_protocol() {
        let legacy: Request = serde_json::from_str(r#"{"op":"attach","name":"s"}"#).unwrap();
        assert_eq!(negotiated_history_rows_version(legacy.history_rows_version), None);
        assert_eq!(negotiated_history_rows_version(Some(1)), None);
        assert_eq!(negotiated_history_rows_version(Some(2)), Some(2));
        let mut response = identity_response("s");
        assert_eq!(response.history_rows_version, None);
        response.history_rows_version = negotiated_history_rows_version(Some(2));
        assert_eq!(response.history_rows_version, Some(2));
    }
    #[test]
    fn initial_attach_negotiation_is_optional_and_versioned() {
        let legacy: Request = serde_json::from_str(r#"{"op":"attach","name":"s"}"#).unwrap();
        assert_eq!(legacy.initial_attach_version, None);
        assert_eq!(legacy.continuation_version, None);

        let row_client: Request =
            serde_json::from_str(r#"{"op":"attach","initial_attach_version":2}"#).unwrap();
        assert_eq!(row_client.initial_attach_version, Some(2));
        assert_eq!(row_client.continuation_version, None);
        assert!(row_attach_requested(row_client.initial_attach_version));

        let offered: Request = serde_json::from_str(
            r#"{"op":"attach","initial_attach_version":2,"continuation_version":2}"#,
        )
        .unwrap();
        assert_eq!(offered.continuation_version, Some(2));
        assert!(initial_attach_requested(Some(1)));
        assert!(initial_attach_requested(Some(2)));
        assert!(!initial_attach_requested(None));
        assert!(!initial_attach_requested(Some(3)));
        assert!(row_attach_requested(Some(2)));

        let legacy_response: Response = serde_json::from_str(r#"{"ok":true}"#).unwrap();
        assert_eq!(legacy_response.initial_attach_version, None);
        assert_eq!(legacy_response.continuation_version, None);
        let mut row_response = identity_response("s");
        row_response.initial_attach_version = row_client
            .initial_attach_version
            .filter(|version| matches!(version, 1 | 2));
        row_response.continuation_version = row_client.continuation_version.filter(|v| *v == 2);
        assert_eq!(row_response.initial_attach_version, Some(2));
        assert_eq!(row_response.continuation_version, None);
        let mut response = row_response;
        response.continuation_version = offered.continuation_version.filter(|v| *v == 2);
        assert_eq!(response.initial_attach_version, Some(2));
        assert_eq!(response.continuation_version, Some(2));
        response.continuation_version = Some(1).filter(|v| *v == 2);
        assert_eq!(response.continuation_version, None);
        assert_eq!(identity_response("s").initial_attach_version, Some(1));
    }

    #[test]
    fn pending_count_is_checkpoint_safe_only_for_negotiated_clients() {
        assert!(!continuation_sequence_pending(true, Some(2), Some(2)));
        assert!(continuation_sequence_pending(true, Some(2), Some(1)));
        assert!(continuation_sequence_pending(true, None, Some(2)));
        assert!(!continuation_sequence_pending(false, Some(2), None));
    }

    #[test]
    fn continuation_checkpoint_requires_a_clean_supported_mode() {
        assert!(checkpoint_continuation_eligible(
            "insert", false, false, false, "", false, 0, None
        ));
        assert!(checkpoint_continuation_eligible(
            "normal", false, false, false, "", false, 0, None
        ));
        assert!(checkpoint_continuation_eligible(
            "visual", false, false, true, "", false, 0, None
        ));
        for (mode, pending, app_control, selection, search, matches) in [
            ("normal", true, false, false, "", false),
            ("insert", false, true, false, "", false),
            ("normal", false, false, true, "", false),
            ("normal", false, false, false, "", true),
            ("normal", false, false, false, "unmatched query", false),
            ("visual", false, false, false, "", false),
            ("search", false, false, false, "", false),
        ] {
            assert!(!checkpoint_continuation_eligible(
                mode, pending, app_control, selection, search, matches, 0, None
            ));
        }
    }
    #[test]
    fn shared_continuation_checkpoint_supports_search_and_cached_history() {
        assert!(checkpoint_continuation_eligible(
            "normal", false, false, false, "needle", true, 3, Some(3)
        ));
        assert!(checkpoint_continuation_eligible(
            "search", false, false, false, "need", true, 3, Some(3)
        ));
        assert!(!checkpoint_continuation_eligible(
            "search", false, false, false, "need", true, 3, Some(2)
        ));
    }

    #[test]
    fn visual_return_search_checkpoints_require_shared_continuation_versions() {
        for version in [Some(3), Some(4)] {
            assert!(checkpoint_continuation_eligible(
                "search", false, false, true, "needle", true, 0, version
            ));
        }
        for version in [None, Some(1), Some(2)] {
            assert!(!checkpoint_continuation_eligible(
                "search", false, false, true, "needle", true, 0, version
            ));
        }
    }

    #[test]
    fn full_vim_state_always_repeats_unchanged_continuation() {
        assert!(include_vim_continuation(false, false));
        assert!(include_vim_continuation(false, true));
        assert!(!include_vim_continuation(true, false));
        assert!(include_vim_continuation(true, true));
    }
    #[test]
    fn scrolled_server_checkpoint_remains_continuation_eligible() {
        use std::num::NonZeroU16;

        let mut parser = vt100::Parser::new(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(12).unwrap(),
            20,
        );
        parser.process(b"one\r\ntwo\r\nthree");
        let screen = parser.screen_mut();
        assert!(screen.scrollback_len() > 0);
        screen.set_scrollback(1);
        let scrollback = screen.scrollback();
        assert_eq!(scrollback, 1);
        assert!(checkpoint_continuation_eligible(
            "normal", false, false, false, "", false, scrollback, None
        ));
    }

    #[test]
    fn unmatched_search_text_disqualifies_continuation() {
        use std::num::NonZeroU16;

        let mut parser = vt100::Parser::new(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(12).unwrap(),
            20,
        );
        parser.process(b"alpha\r\nbeta");
        let mut screen = parser.screen().clone();
        let mut vim = crate::vim::Vim::new();
        vim.handle_key(&mut screen, crate::vim::Key::Ctrl('f'));
        vim.handle_bytes(&mut screen, b"absent\r");

        assert_eq!(vim.search_text(), "absent");
        assert!(vim.search_matches().is_empty());
        assert!(!checkpoint_continuation_eligible(
            "normal",
            false,
            false,
            false,
            vim.search_text(),
            false,
            0,
            None,
        ));
    }

    #[test]
    fn offscreen_search_match_still_disqualifies_continuation() {
        use std::num::NonZeroU16;

        let mut parser = vt100::Parser::new(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(16).unwrap(),
            20,
        );
        parser.process(b"needle\r\nmiddle\r\nlast");
        let mut screen = parser.screen().clone();
        let mut vim = crate::vim::Vim::new();
        vim.handle_key(&mut screen, crate::vim::Key::Ctrl('f'));
        vim.handle_bytes(&mut screen, b"needle\r");
        screen.set_scrollback(0);

        let top = screen.scrollback_len();
        let bottom = top + usize::from(screen.size().0.get()) - 1;
        assert!(!vim.search_matches().is_empty());
        assert!(visible_matches(&vim, top, bottom).is_empty());
        assert!(!checkpoint_continuation_eligible(
            "normal",
            false,
            false,
            false,
            vim.search_text(),
            !vim.search_matches().is_empty(),
            0,
            None,
        ));
    }

    #[test]
    fn negotiated_checkpoint_uses_its_versioned_wire_frame() {
        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        let payload = br#"{"checkpoint_version":1}"#;
        write_message(
            &mut writer,
            Outgoing::InitialCheckpoint(payload.to_vec()),
        )
        .unwrap();
        assert_eq!(
            read_frame(&mut reader).unwrap(),
            Some((INITIAL_CHECKPOINT, payload.to_vec()))
        );
    }
    #[test]
    fn insert_passthrough_does_not_publish_vim_state() {
        let forwarded = [crate::vim::Effect::Forward(b"ordinary input".to_vec())];
        assert!(is_insert_passthrough(true, true, &forwarded));
        assert!(is_insert_passthrough(true, true, &[]));
        assert!(!is_insert_passthrough(false, false, &forwarded));
        assert!(!is_insert_passthrough(true, false, &forwarded));
    }

    #[test]
    fn yank_flash_scrollback_tracks_history_growth_and_eviction() {
        let mut flash = crate::vim::YankFlash {
            range: crate::vim::CellRange {
                start: crate::vim::Position { row: 6, col: 0 },
                end: crate::vim::Position { row: 6, col: 2 },
            },
            kind: crate::vim::VisualKind::Character,
            viewport_top: 4,
        };
        assert_eq!(flash_scrollback(flash, 10), 6);
        assert_eq!(flash_scrollback(flash, 13), 9);
        flash.viewport_top = flash.viewport_top.saturating_sub(2);
        flash.range.start.row -= 2;
        flash.range.end.row -= 2;
        assert_eq!(flash_scrollback(flash, 11), 9);
    }

    #[test]
    fn insert_mode_transitions_and_search_updates_publish_vim_state() {
        let search = [crate::vim::Effect::SearchPrompt("query".into())];
        assert!(!is_insert_passthrough(true, false, &search));
        assert!(!is_insert_passthrough(false, false, &search));
    }
    #[test]
    fn live_insert_output_skips_metadata_only_when_safe() {
        use crate::vim::Mode;

        let should_publish = |history_len_changed, had_search_matches, has_search_matches| {
            should_publish_live_metadata(
                Mode::Insert,
                false,
                false,
                false,
                history_len_changed,
                had_search_matches,
                has_search_matches,
                false,
                0,
            )
        };
        assert!(!should_publish(false, false, false));
        assert!(should_publish(true, false, false));
        assert!(should_publish(false, false, true));
        assert!(should_publish(false, true, false));
        assert!(should_publish_live_metadata(
            Mode::Normal,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            0,
        ));
        assert!(should_publish_live_metadata(
            Mode::Search,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            0,
        ));
        assert!(should_publish_live_metadata(
            Mode::Insert,
            false,
            true,
            false,
            false,
            false,
            false,
            false,
            0,
        ));
        assert!(should_publish_live_metadata(
            Mode::Insert,
            false,
            false,
            true,
            false,
            false,
            false,
            false,
            0,
        ));
        assert!(should_publish_live_metadata(
            Mode::Insert,
            true,
            false,
            false,
            false,
            false,
            false,
            false,
            0,
        ));
        assert!(should_publish_live_metadata(
            Mode::Insert,
            false,
            false,
            false,
            false,
            false,
            false,
            true,
            0,
        ));
        assert!(should_publish_live_metadata(
            Mode::Insert,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            1,
        ));
    }

    #[test]
    fn server_scrollback_is_bounded_and_csi_three_j_clears_it() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(8).unwrap(),
            2000,
        );
        assert_eq!(parser.screen().scrollback_capacity(), 2000);
        parser.process(b"one\r\ntwo\r\nthree\r\nfour\r\nfive");
        assert!(parser.screen().scrollback_len() > 0);
        parser.process(b"\x1b[3J\x1b[3J");
        assert_eq!(parser.screen().scrollback_len(), 0);
        assert_eq!(parser.screen().scrollback(), 0);
    }

    #[test]
    fn alternate_screen_round_trip_restores_primary_history() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(8).unwrap(),
            2000,
        );
        parser.process(b"one\r\ntwo\r\nthree\r\n");
        let history_len = parser.screen().scrollback_len();
        assert!(history_len > 0);
        parser.process(b"\x1b[?1049h\x1b[?1049l");
        assert!(!parser.screen().alternate_screen());
        assert_eq!(parser.screen().scrollback_len(), history_len);
    }

    #[test]
    fn ris_reset_clears_terminal_and_is_detected_across_reads() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(8).unwrap(),
            20,
            TerminalReplies::default(),
        );
        parser.process(b"before\r\nscrollback");
        assert!(parser.screen().scrollback_len() > 0);
        let mut observer = RowObserver::default();
        assert!(!observer.observe(b"\x1b", 2));
        assert!(!observer.classifier.reset);
        assert!(observer.observe(b"c", 2));
        assert!(observer.classifier.reset);
        parser.process(b"\x1bc");
        assert_eq!(parser.screen().scrollback_len(), 0);
        assert!(!parser.screen().alternate_screen());
        assert!(!parser.screen().contents_formatted().contains("before"));
    }

    #[test]
    fn ris_after_unterminated_osc_is_detected_but_st_after_osc_is_not() {
        let mut observer = RowObserver::default();
        assert!(!observer.observe(b"\x1b]title", 2));
        assert!(observer.observe(b"\x1bc", 2));
        assert!(observer.classifier.reset);

        let mut observer = RowObserver::default();
        assert!(observer.observe(b"\x1b]title\x1b\\", 2));
        assert!(!observer.observe(b"\x07", 2));
        assert!(!observer.classifier.reset);

    }
    #[test]
    fn alternate_screen_scrolls_do_not_count_as_primary_evictions() {
        let mut callbacks = TerminalReplies::default();
        callbacks.record_primary_eviction(true);
        assert_eq!(callbacks.dropped_primary_rows, 0);
        callbacks.record_primary_eviction(false);
        assert_eq!(callbacks.dropped_primary_rows, 1);
    }

    #[test]
    fn resize_keeps_scrolled_absolute_top_and_live_view_at_bottom() {
        assert_eq!(resize_scrollback(2, 5, 1, 6), 2);
        assert_eq!(resize_scrollback(0, 5, 0, 9), 0);
    }
    #[test]
    fn zombie_owner_is_pruned_even_when_its_session_matches() {
        let mut fields = vec!["0"; 20];
        fields[0] = "Z";
        fields[1] = "1";
        fields[3] = "42";
        fields[19] = "99";
        let owner_stat =
            parse_process_stat(&format!("123 (nvim worker) {}", fields.join(" "))).unwrap();
        assert_eq!(owner_stat.state, 'Z');

        let child = ProcessStat {
            state: 'S',
            parent_pid: 1,
            session_id: 42,
            start_time: 10,
        };
        let owner = crate::vim_control::ProcessIdentity {
            pid: 123,
            start_time: 99,
        };
        let child_identity = crate::vim_control::ProcessIdentity {
            pid: 42,
            start_time: 10,
        };
        assert!(!process_is_owned_with(
            owner,
            Some(child_identity),
            Some(42),
            |pid| {
                match pid {
                    123 => Some(owner_stat),
                    42 => Some(child),
                    _ => None,
                }
            }
        ));
    }

    #[test]
    fn process_ownership_checks_start_time_and_descendant_chain() {
        let child = ProcessStat {
            state: 'S',
            parent_pid: 1,
            session_id: 42,
            start_time: 10,
        };
        let intermediate = ProcessStat {
            state: 'S',
            parent_pid: 42,
            session_id: 99,
            start_time: 30,
        };
        let owner_stat = ProcessStat {
            state: 'S',
            parent_pid: 43,
            session_id: 99,
            start_time: 40,
        };
        let owner = crate::vim_control::ProcessIdentity {
            pid: 44,
            start_time: 40,
        };
        let child_identity = crate::vim_control::ProcessIdentity {
            pid: 42,
            start_time: 10,
        };
        let mut get_stat = |pid| match pid {
            42 => Some(child),
            43 => Some(intermediate),
            44 => Some(owner_stat),
            _ => None,
        };
        assert!(process_is_owned_with(
            owner,
            Some(child_identity),
            Some(42),
            &mut get_stat
        ));

        let reused_pid = crate::vim_control::ProcessIdentity {
            pid: 44,
            start_time: 41,
        };
        assert!(!process_is_owned_with(
            reused_pid,
            Some(child_identity),
            Some(42),
            get_stat
        ));
    }

    #[test]
    fn recovery_preserves_yank_order_across_dequeued_queued_and_pending() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let (sender, _receiver) = mpsc::sync_channel(1);
        let mut clients = HashMap::new();
        clients.insert(
            7,
            Client {
                sender,
                stream,
                rows: 24,
                cols: 80,
                resize_step: 5,
                initial_attach_version: None,
                continuation_version: None,
                row_attach: false,
                history_rows: false,
                state_sync: false,
                state_revision_version: 0,
                pending_checkpoint_id: None,
                resize_ack: false,
                vim_baselines: HashSet::new(),
                continuation_baselines: HashSet::new(),
                snapshot_only: Arc::new(AtomicBool::new(true)),
                refresh_pending: Arc::new(AtomicBool::new(false)),
                last_input_seq: None,
                resize_sequence: 0,
                pending_yanks: vec![b"newer".to_vec()],
            },
        );
        let mut state = SessionState {
            clients,
            buffers: HashMap::new(),
            buffer_names: HashMap::new(),
            order: Vec::new(),
            layout: WindowLayout::new(1),
            history_offsets: HashMap::new(),
            next_buffer: 2,
            layout_command_owner: None,
            state_revision: 0,
            state_event_pending: false,
        };

        prepend_queued_yanks(
            &mut state,
            7,
            vec![b"dequeued".to_vec()],
            vec![b"older-1".to_vec(), b"older-2".to_vec()],
        );
        assert_eq!(
            state.clients[&7].pending_yanks,
            [
                b"dequeued".to_vec(),
                b"older-1".to_vec(),
                b"older-2".to_vec(),
                b"newer".to_vec()
            ]
        );
    }

    #[test]
    fn recovery_writes_dequeued_yank_before_queued_and_pending_yanks() {
        let (mut stream, mut peer) = UnixStream::pair().unwrap();
        let (sender, receiver) = mpsc::sync_channel(4);
        sender
            .try_send(Outgoing::Yank(b"queued-1".to_vec()))
            .unwrap();
        sender
            .try_send(Outgoing::Yank(b"queued-2".to_vec()))
            .unwrap();
        let client_id = 7;
        let mut clients = HashMap::new();
        clients.insert(
            client_id,
            Client {
                sender,
                stream: stream.try_clone().unwrap(),
                rows: 24,
                cols: 80,
                resize_step: 5,
                initial_attach_version: None,
                continuation_version: None,
                row_attach: false,
                history_rows: false,
                state_sync: false,
                state_revision_version: 0,
                pending_checkpoint_id: None,
                resize_ack: false,
                vim_baselines: HashSet::new(),
                continuation_baselines: HashSet::new(),
                snapshot_only: Arc::new(AtomicBool::new(true)),
                refresh_pending: Arc::new(AtomicBool::new(false)),
                last_input_seq: None,
                resize_sequence: 0,
                pending_yanks: vec![b"pending".to_vec()],
            },
        );
        let session = Session {
            name: "test".into(),
            cwd: PathBuf::new(),
            state: Mutex::new(SessionState {
                clients,
                buffers: HashMap::new(),
                buffer_names: HashMap::new(),
                order: Vec::new(),
                layout: WindowLayout::new(1),
                history_offsets: HashMap::new(),
                next_buffer: 2,
                layout_command_owner: None,
                state_revision: 0,
                state_event_pending: false,
            }),
            next_client: AtomicU64::new(8),
            shutdown: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            pending_input_changed: Condvar::new(),
        };
        let refresh_pending = AtomicBool::new(false);

        write_recovery_snapshot(
            &mut stream,
            &receiver,
            &session,
            client_id,
            &refresh_pending,
            vec![b"dequeued".to_vec()],
        )
        .unwrap();
        assert!(
            !session.state.lock().unwrap().clients[&client_id]
                .snapshot_only
                .load(Ordering::Acquire)
        );

        let mut yanks = Vec::new();
        let (first_kind, _) = read_frame(&mut peer).unwrap().unwrap();
        assert_eq!(first_kind, WINDOW_STATE);
        while yanks.len() < 4 {
            let (kind, payload) = read_frame(&mut peer).unwrap().unwrap();
            if kind == YANK {
                yanks.push(payload);
            }
        }
        assert_eq!(
            yanks,
            [
                b"dequeued".to_vec(),
                b"queued-1".to_vec(),
                b"queued-2".to_vec(),
                b"pending".to_vec(),
            ]
        );
    }

    #[test]
    fn recovery_retains_a_yank_dequeued_before_snapshot() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let (sender, receiver) = mpsc::sync_channel(1);
        let client_id = 7;
        assert!(sender.try_send(Outgoing::Yank(b"copied".to_vec())).is_ok());
        let Outgoing::Yank(_) = receiver.try_recv().unwrap() else {
            unreachable!();
        };
        let mut clients = HashMap::new();
        clients.insert(
            client_id,
            Client {
                sender,
                stream,
                rows: 24,
                cols: 80,
                resize_step: 5,
                initial_attach_version: None,
                continuation_version: None,
                row_attach: false,
                history_rows: false,
                state_sync: false,
                state_revision_version: 0,
                pending_checkpoint_id: None,
                resize_ack: false,
                vim_baselines: HashSet::new(),
                continuation_baselines: HashSet::new(),
                snapshot_only: Arc::new(AtomicBool::new(true)),
                refresh_pending: Arc::new(AtomicBool::new(false)),
                last_input_seq: Some(17),
                resize_sequence: 0,
                pending_yanks: Vec::new(),
            },
        );
        let mut state = SessionState {
            clients,
            buffers: HashMap::new(),
            buffer_names: HashMap::new(),
            order: Vec::new(),
            layout: WindowLayout::new(1),
            history_offsets: HashMap::new(),
            next_buffer: 2,
            layout_command_owner: None,
            state_revision: 0,
            state_event_pending: false,
        };

        prepend_queued_yanks(&mut state, client_id, vec![b"copied".to_vec()], Vec::new());
        let messages = recovery_snapshot(&mut state, client_id);
        assert!(matches!(
            messages.get(1),
            Some(Outgoing::Yank(bytes)) if bytes.as_slice() == b"copied"
        ));
        assert!(state.clients[&client_id].pending_yanks.is_empty());
        assert!(matches!(messages.last(), Some(Outgoing::InputAck(17, 0, false))));
    }

    #[test]
    fn recovery_does_not_emit_ack_for_legacy_client_without_sequenced_input() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let (sender, _receiver) = mpsc::sync_channel(1);
        let client_id = 7;
        let mut clients = HashMap::new();
        clients.insert(
            client_id,
            Client {
                sender,
                stream,
                rows: 24,
                cols: 80,
                resize_step: 5,
                initial_attach_version: None,
                continuation_version: None,
                row_attach: false,
                history_rows: false,
                state_sync: false,
                state_revision_version: 0,
                pending_checkpoint_id: None,
                resize_ack: false,
                vim_baselines: HashSet::new(),
                continuation_baselines: HashSet::new(),
                snapshot_only: Arc::new(AtomicBool::new(true)),
                refresh_pending: Arc::new(AtomicBool::new(false)),
                last_input_seq: None,
                resize_sequence: 0,
                pending_yanks: Vec::new(),
            },
        );
        let mut state = SessionState {
            clients,
            buffers: HashMap::new(),
            buffer_names: HashMap::new(),
            order: Vec::new(),
            layout: WindowLayout::new(1),
            history_offsets: HashMap::new(),
            next_buffer: 2,
            layout_command_owner: None,
            state_revision: 0,
            state_event_pending: false,
        };

        let messages = recovery_snapshot(&mut state, client_id);
        assert!(
            !messages
                .iter()
                .any(|message| matches!(message, Outgoing::InputAck(_, _, _)))
        );
    }

    #[test]
    fn hidden_v4_recovery_invalidates_continuation_baseline() {
        let cwd = std::env::current_dir().unwrap();
        let size = PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        };
        let (buffer, _reader) = spawn_buffer(vec!["/bin/sh".into()], &cwd, size).unwrap();
        let (stream, _peer) = UnixStream::pair().unwrap();
        let (sender, _receiver) = mpsc::sync_channel(16);
        let client_id = 7;
        let client = Client {
            sender,
            stream,
            rows: 24,
            cols: 80,
            resize_step: 5,
            initial_attach_version: Some(4),
            continuation_version: Some(4),
            row_attach: false,
            history_rows: false,
            state_sync: true,
            state_revision_version: 4,
            pending_checkpoint_id: None,
            resize_ack: false,
            vim_baselines: HashSet::from([2]),
            continuation_baselines: HashSet::from([2]),
            snapshot_only: Arc::new(AtomicBool::new(false)),
            refresh_pending: Arc::new(AtomicBool::new(false)),
            last_input_seq: None,
            resize_sequence: 0,
            pending_yanks: Vec::new(),
        };
        let mut state = SessionState {
            clients: HashMap::from([(client_id, client)]),
            buffers: HashMap::from([(2, buffer)]),
            buffer_names: HashMap::new(),
            order: vec![1, 2],
            layout: WindowLayout::new(1),
            history_offsets: HashMap::new(),
            next_buffer: 3,
            layout_command_owner: None,
            state_revision: 0,
            state_event_pending: false,
        };

        let messages = recovery_snapshot(&mut state, client_id);
        assert!(messages.iter().any(|message| matches!(message, Outgoing::VimState(_))));
        assert!(!state.clients[&client_id].continuation_baselines.contains(&2));
    }

    #[test]
    fn recovery_keeps_v4_table_baseline_missing_when_v4_payload_exceeds_frame_limit() {
        let cwd = std::env::current_dir().unwrap();
        let size = PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        };
        let (mut buffer, _reader) = spawn_buffer(vec!["/bin/sh".into()], &cwd, size).unwrap();
        let mut search_len = MAX_FRAME;
        loop {
            let mut continuation = buffer.vim.continuation();
            continuation.search = "x".repeat(search_len);
            continuation.matches = vec![vec![crate::vim::Position { row: 0, col: 0 }]];
            buffer.vim = crate::vim::Vim::from_continuation(continuation).unwrap();
            let target = MAX_FRAME - 1;
            let Some(checkpoint) =
                vim_snapshot_payload(&mut buffer, 2, true, Some(4))
            else {
                search_len -= 64;
                continue;
            };
            let Some(legacy) = vim_continuation_payload(&buffer.vim, 2) else {
                search_len -= 64;
                continue;
            };
            if checkpoint.len() == target {
                assert!(
                    vim_v4_payloads(&mut buffer, 2, &checkpoint, &legacy, true, true).is_none(),
                    "the legacy checkpoint fits while v4 metadata pushes it over the frame limit"
                );
                break;
            }
            if checkpoint.len() > target {
                search_len -= checkpoint.len() - target;
            } else {
                search_len += target - checkpoint.len();
            }
        }

        let (stream, _peer) = UnixStream::pair().unwrap();
        let (sender, _receiver) = mpsc::sync_channel(16);
        let client_id = 7;
        let client = Client {
            sender,
            stream,
            rows: 24,
            cols: 80,
            resize_step: 5,
            initial_attach_version: Some(4),
            continuation_version: Some(4),
            row_attach: false,
            history_rows: false,
            state_sync: true,
            state_revision_version: 4,
            pending_checkpoint_id: None,
            resize_ack: false,
            vim_baselines: HashSet::new(),
            continuation_baselines: HashSet::new(),
            snapshot_only: Arc::new(AtomicBool::new(false)),
            refresh_pending: Arc::new(AtomicBool::new(false)),
            last_input_seq: None,
            resize_sequence: 0,
            pending_yanks: Vec::new(),
        };
        let mut state = SessionState {
            clients: HashMap::from([(client_id, client)]),
            buffers: HashMap::from([(2, buffer)]),
            buffer_names: HashMap::new(),
            order: vec![2],
            layout: WindowLayout::new(2),
            history_offsets: HashMap::new(),
            next_buffer: 3,
            layout_command_owner: None,
            state_revision: 0,
            state_event_pending: false,
        };

        let messages = recovery_snapshot(&mut state, client_id);
        assert!(!messages.iter().any(|message| matches!(message, Outgoing::VimContinuation(_))));
        assert!(messages.iter().any(|message| matches!(message, Outgoing::InitialCheckpoint(_))));
        assert!(!messages.iter().any(|message| matches!(message, Outgoing::VimMatchTable(_))));
        assert!(!state.clients[&client_id].continuation_baselines.contains(&2));
        let checkpoint = messages.iter().find_map(|message| match message {
            Outgoing::InitialCheckpoint(payload) => Some(payload),
            _ => None,
        }).unwrap();
        let checkpoint: serde_json::Value = serde_json::from_slice(checkpoint).unwrap();
        assert_eq!(checkpoint["matches"].as_array().unwrap().len(), 1);
        assert!(checkpoint.get("match_generation").is_none());

    }
    #[test]
    fn v4_recovery_uses_scalar_continuation_when_legacy_table_exceeds_frame() {
        let cwd = std::env::current_dir().unwrap();
        let mut buffer = spawn_buffer(
            vec![OsString::from("/bin/sleep"), OsString::from("30")],
            &cwd,
            PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            },
        )
        .unwrap()
        .0;
        let mut continuation = buffer.vim.continuation();
        continuation.matches = (0..65_000)
            .map(|row| {
                vec![crate::vim::Position {
                    row: row + 10_000,
                    col: 0,
                }]
            })
            .collect();
        buffer.vim = crate::vim::Vim::from_continuation(continuation).unwrap();
        assert!(
            vim_continuation_payload(&buffer.vim, 2).is_none(),
            "legacy continuation contains the full table and exceeds its frame"
        );
        assert!(full_match_table(2, 1, &buffer.vim).is_some());

        let (stream, _peer) = UnixStream::pair().unwrap();
        let (sender, _receiver) = mpsc::sync_channel(16);
        let client_id = 7;
        let client = Client {
            sender,
            stream,
            rows: 24,
            cols: 80,
            resize_step: 5,
            initial_attach_version: Some(4),
            continuation_version: Some(4),
            row_attach: false,
            history_rows: false,
            state_sync: true,
            state_revision_version: 4,
            pending_checkpoint_id: None,
            resize_ack: false,
            vim_baselines: HashSet::new(),
            continuation_baselines: HashSet::new(),
            snapshot_only: Arc::new(AtomicBool::new(false)),
            refresh_pending: Arc::new(AtomicBool::new(false)),
            last_input_seq: None,
            resize_sequence: 0,
            pending_yanks: Vec::new(),
        };
        let mut state = SessionState {
            clients: HashMap::from([(client_id, client)]),
            buffers: HashMap::from([(2, buffer)]),
            buffer_names: HashMap::new(),
            order: vec![2],
            layout: WindowLayout::new(2),
            history_offsets: HashMap::new(),
            next_buffer: 3,
            layout_command_owner: None,
            state_revision: 0,
            state_event_pending: false,
        };

        let messages = recovery_snapshot(&mut state, client_id);
        assert!(messages.iter().any(|message| matches!(message, Outgoing::VimMatchTable(_))));
        let continuation = messages.iter().find_map(|message| match message {
            Outgoing::VimContinuation(bytes) => Some(bytes),
            _ => None,
        }).expect("v4 scalar recovery continuation must be emitted");
        let restored: crate::vim::VimContinuation =
            serde_json::from_slice(&continuation[8..]).unwrap();
        assert!(restored.matches.is_empty());
        assert_eq!(restored.match_generation, Some(1));
        assert!(state.clients[&client_id].continuation_baselines.contains(&2));

        let buffer = state.buffers.get_mut(&2).unwrap();
        buffer.child.kill().unwrap();
        buffer.child.wait().unwrap();
    }

    #[test]
    fn snapshot_recovery_includes_hidden_buffers_for_state_sync() {
        let visible = HashSet::from([1, 3]);
        assert_eq!(hidden_buffer_ids([1, 2, 3].into_iter(), &visible), vec![2]);
    }
    #[test]
    fn zero_offset_history_snapshot_contains_only_its_header() {
        let chunks = history_snapshot_chunks(9, 3, 12, 0, &[]);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), 16);
        assert_eq!(&chunks[0][..8], &9_u64.to_be_bytes());
        assert_eq!(&chunks[0][8..10], &3_u16.to_be_bytes());
        assert_eq!(&chunks[0][10..12], &12_u16.to_be_bytes());
        assert_eq!(&chunks[0][12..16], &0_u32.to_be_bytes());
    }
    #[test]
    fn mixed_v3_v4_snapshot_keeps_legacy_and_scalar_payloads_separate() {
        let cwd = std::env::current_dir().unwrap();
        let (buffer, _reader) = spawn_buffer(
            vec![OsString::from("/bin/sleep"), OsString::from("30")],
            &cwd,
            PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            },
        )
        .unwrap();
        let make_client = |sender, stream, version| Client {
            sender,
            stream,
            rows: 24,
            cols: 80,
            resize_step: 5,
            initial_attach_version: Some(version),
            continuation_version: Some(version),
            row_attach: false,
            state_sync: false,
            history_rows: false,
            state_revision_version: version,
            pending_checkpoint_id: None,
            resize_ack: false,
            vim_baselines: HashSet::new(),
            continuation_baselines: HashSet::new(),
            snapshot_only: Arc::new(AtomicBool::new(false)),
            refresh_pending: Arc::new(AtomicBool::new(false)),
            last_input_seq: None,
            resize_sequence: 0,
            pending_yanks: Vec::new(),
        };
        let (v3_sender, v3_receiver) = mpsc::sync_channel(8);
        let (v4_sender, v4_receiver) = mpsc::sync_channel(8);
        let (v3_stream, _v3_peer) = UnixStream::pair().unwrap();
        let (v4_stream, _v4_peer) = UnixStream::pair().unwrap();
        let mut state = SessionState {
            clients: HashMap::from([
                (3, make_client(v3_sender, v3_stream, 3)),
                (4, make_client(v4_sender, v4_stream, 4)),
            ]),
            buffers: HashMap::from([(1, buffer)]),
            buffer_names: HashMap::new(),
            order: vec![1],
            layout: WindowLayout::new(1),
            history_offsets: HashMap::new(),
            next_buffer: 2,
            layout_command_owner: None,
            state_revision: 0,
            state_event_pending: false,
        };

        send_vim_snapshot(&mut state, 1);
        let Outgoing::VimStateContinuation(legacy_state, legacy_continuation) =
            v3_receiver.try_recv().unwrap()
        else {
            panic!("v3 client should receive legacy full state and continuation");
        };
        let legacy_state: serde_json::Value = serde_json::from_slice(&legacy_state).unwrap();
        let legacy_continuation: serde_json::Value =
            serde_json::from_slice(&legacy_continuation[8..]).unwrap();
        assert!(legacy_state["matches"].is_array());
        assert!(legacy_state.get("match_generation").is_none());
        assert!(legacy_continuation["matches"].is_array());
        assert!(legacy_continuation.get("match_generation").is_none());

        let Outgoing::VimStateIncremental(_, legacy_state, legacy_continuation, v4_state, v4_continuation, Some(table)) =
            v4_receiver.try_recv().unwrap()
        else {
            panic!("v4 client should receive scalar references and a table baseline");
        };
        assert!(legacy_state.is_empty());
        assert!(legacy_continuation.is_empty());
        let v4_state: serde_json::Value = serde_json::from_slice(&v4_state).unwrap();
        let v4_continuation: serde_json::Value =
            serde_json::from_slice(&v4_continuation[8..]).unwrap();
        assert_eq!(v4_state["matches"], serde_json::json!([]));
        assert_eq!(v4_state["match_generation"], 1);
        assert_eq!(v4_continuation["matches"], serde_json::json!([]));
        assert_eq!(v4_continuation["match_generation"], 1);
        assert_eq!(u64::from_be_bytes(table[8..16].try_into().unwrap()), 1);

        let buffer = state.buffers.get_mut(&1).unwrap();
        buffer.child.kill().unwrap();
        buffer.child.wait().unwrap();
    }

    #[test]
    fn mixed_v2_v4_live_update_does_not_require_legacy_continuation() {
        let cwd = std::env::current_dir().unwrap();
        let mut buffer = spawn_buffer(
            vec![OsString::from("/bin/sleep"), OsString::from("30")],
            &cwd,
            PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            },
        )
        .unwrap()
        .0;
        let mut continuation = buffer.vim.continuation();
        continuation.matches = (0..65_000)
            .map(|row| {
                vec![crate::vim::Position {
                    row: row + 10_000,
                    col: 0,
                }]
            })
            .collect();
        buffer.vim = crate::vim::Vim::from_continuation(continuation).unwrap();
        assert!(vim_continuation_payload(&buffer.vim, 1).is_none());
        let make_client = |sender, stream, version| Client {
            sender,
            stream,
            rows: 24,
            cols: 80,
            resize_step: 5,
            initial_attach_version: Some(version),
            continuation_version: Some(version),
            row_attach: false,
            state_sync: false,
            history_rows: false,
            state_revision_version: version,
            pending_checkpoint_id: None,
            resize_ack: false,
            vim_baselines: HashSet::new(),
            continuation_baselines: HashSet::new(),
            snapshot_only: Arc::new(AtomicBool::new(false)),
            refresh_pending: Arc::new(AtomicBool::new(false)),
            last_input_seq: None,
            resize_sequence: 0,
            pending_yanks: Vec::new(),
        };
        let (v2_sender, v2_receiver) = mpsc::sync_channel(8);
        let (v4_sender, v4_receiver) = mpsc::sync_channel(8);
        let (v2_stream, _v2_peer) = UnixStream::pair().unwrap();
        let (v4_stream, _v4_peer) = UnixStream::pair().unwrap();
        let mut state = SessionState {
            clients: HashMap::from([
                (2, make_client(v2_sender, v2_stream, 2)),
                (4, make_client(v4_sender, v4_stream, 4)),
            ]),
            buffers: HashMap::from([(1, buffer)]),
            buffer_names: HashMap::new(),
            order: vec![1],
            layout: WindowLayout::new(1),
            history_offsets: HashMap::new(),
            next_buffer: 2,
            layout_command_owner: None,
            state_revision: 0,
            state_event_pending: false,
        };

        send_vim_snapshot(&mut state, 1);
        let Outgoing::VimState(legacy_state) = v2_receiver.try_recv().unwrap() else {
            panic!("v2 receives authoritative legacy state");
        };
        let legacy_state: serde_json::Value = serde_json::from_slice(&legacy_state).unwrap();
        assert!(legacy_state["matches"].is_array());
        let Outgoing::VimStateIncremental(_, legacy_state, legacy_continuation, state_v4, continuation_v4, Some(table)) =
            v4_receiver.try_recv().unwrap()
        else {
            panic!("v4 must receive a scalar update despite legacy continuation overflow");
        };
        assert!(legacy_state.is_empty());
        assert!(legacy_continuation.is_empty());
        let decoded: Vec<Vec<(usize, u16)>> = serde_json::from_slice(&table[16..]).unwrap();
        assert_eq!(decoded.len(), 65_000);
        let state_v4: serde_json::Value = serde_json::from_slice(&state_v4).unwrap();
        assert_eq!(state_v4["match_generation"], 1);
        let continuation_v4: crate::vim::VimContinuation =
            serde_json::from_slice(&continuation_v4[8..]).unwrap();
        assert!(continuation_v4.matches.is_empty());
        assert_eq!(continuation_v4.match_generation, Some(1));

        {
            let buffer = state.buffers.get_mut(&1).unwrap();
            buffer.vim.handle_bytes(buffer.parser.screen_mut(), b"\x1b");
        }
        send_vim_snapshot(&mut state, 1);
        assert!(matches!(v2_receiver.try_recv().unwrap(), Outgoing::VimState(_)));
        let Outgoing::VimStateIncremental(_, _, _, _, continuation_v4, None) =
            v4_receiver.try_recv().unwrap()
        else {
            panic!("fragmented Insert ESC must publish a v4 scalar continuation update");
        };
        let continuation_v4: crate::vim::VimContinuation =
            serde_json::from_slice(&continuation_v4[8..]).unwrap();
        assert_eq!(continuation_v4.insert_pending, [0x1b]);
        send_vim_snapshot(&mut state, 1);
        assert!(v2_receiver.try_recv().is_err());
        assert!(v4_receiver.try_recv().is_err());
        {
            let buffer = state.buffers.get_mut(&1).unwrap();
            buffer.vim.handle_bytes(buffer.parser.screen_mut(), b"d");
            assert_eq!(buffer.vim.mode(), crate::vim::Mode::Normal);
        }
        send_vim_snapshot(&mut state, 1);
        assert!(matches!(v2_receiver.try_recv().unwrap(), Outgoing::VimState(_)));
        assert!(matches!(
            v4_receiver.try_recv().unwrap(),
            Outgoing::VimStateIncremental(_, _, _, _, _, None)
        ));
        let mut changed = state.buffers[&1].vim.continuation();
        changed.matches[0][0].row += 100;
        state.buffers.get_mut(&1).unwrap().vim =
            crate::vim::Vim::from_continuation(changed).unwrap();
        send_vim_snapshot(&mut state, 1);
        assert!(matches!(v2_receiver.try_recv().unwrap(), Outgoing::VimState(_)));
        let Outgoing::VimStateIncremental(_, _, _, next_state, _, Some(next_table)) =
            v4_receiver.try_recv().unwrap()
        else {
            panic!("offscreen match changes must reach v4 even when legacy state is unchanged");
        };
        assert_eq!(u64::from_be_bytes(next_table[8..16].try_into().unwrap()), 2);
        let next_state: serde_json::Value = serde_json::from_slice(&next_state).unwrap();
        assert_eq!(next_state["match_generation"], 2);

        let buffer = state.buffers.get_mut(&1).unwrap();
        buffer.child.kill().unwrap();
        buffer.child.wait().unwrap();
    }

    #[test]
    fn unchanged_v4_snapshot_resends_table_for_missing_hidden_baseline() {
        let cwd = std::env::current_dir().unwrap();
        let mut buffer = spawn_buffer(
            vec![OsString::from("/bin/sleep"), OsString::from("30")],
            &cwd,
            PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            },
        )
        .unwrap()
        .0;
        buffer.match_generation = 1;
        buffer.last_match_table = Arc::clone(buffer.vim.search_matches_arc());
        buffer.last_vim_state =
            vim_snapshot_payload_with_matches(&mut buffer, 1, false, None, false, Some(1));
        buffer.last_vim_continuation = vim_continuation_v4_payload(&buffer.vim, 1, 1);
        let (sender, receiver) = mpsc::sync_channel(8);
        let (stream, _peer) = UnixStream::pair().unwrap();
        let client = Client {
            sender,
            stream,
            rows: 24,
            cols: 80,
            resize_step: 5,
            initial_attach_version: Some(4),
            continuation_version: Some(4),
            row_attach: false,
            state_sync: false,
            history_rows: false,
            state_revision_version: 4,
            pending_checkpoint_id: None,
            resize_ack: false,
            vim_baselines: HashSet::from([1]),
            continuation_baselines: HashSet::new(),
            snapshot_only: Arc::new(AtomicBool::new(false)),
            refresh_pending: Arc::new(AtomicBool::new(false)),
            last_input_seq: None,
            resize_sequence: 0,
            pending_yanks: Vec::new(),
        };
        let mut state = SessionState {
            clients: HashMap::from([(1, client)]),
            buffers: HashMap::from([(1, buffer)]),
            buffer_names: HashMap::new(),
            order: vec![1],
            layout: WindowLayout::new(1),
            history_offsets: HashMap::new(),
            next_buffer: 2,
            layout_command_owner: None,
            state_revision: 0,
            state_event_pending: false,
        };

        send_vim_snapshot(&mut state, 1);

        let Outgoing::VimStateIncremental(_, _, _, _, _, Some(table)) =
            receiver.try_recv().unwrap()
        else {
            panic!("a v4 client missing the baseline must receive a table");
        };
        assert_eq!(u64::from_be_bytes(table[8..16].try_into().unwrap()), 1);
        assert_eq!(state.buffers[&1].match_generation, 1);

        let buffer = state.buffers.get_mut(&1).unwrap();
        buffer.child.kill().unwrap();
        buffer.child.wait().unwrap();
    }

    #[test]
    fn oversized_v4_match_table_falls_back_without_referencing_missing_table() {
        let cwd = std::env::current_dir().unwrap();
        let mut buffer = spawn_buffer(
            vec![OsString::from("/bin/sleep"), OsString::from("30")],
            &cwd,
            PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            },
        )
        .unwrap()
        .0;
        let mut continuation = buffer.vim.continuation();
        continuation.matches = (0..150_000)
            .map(|row| {
                vec![crate::vim::Position {
                    row: if row == 0 { 0 } else { row + 10_000 },
                    col: 0,
                }]
            })
            .collect();
        buffer.vim = crate::vim::Vim::from_continuation(continuation).unwrap();
        let (sender, receiver) = mpsc::sync_channel(8);
        let (stream, _peer) = UnixStream::pair().unwrap();
        let client = Client {
            sender,
            stream,
            rows: 24,
            cols: 80,
            resize_step: 5,
            initial_attach_version: Some(4),
            continuation_version: Some(4),
            row_attach: false,
            state_sync: false,
            history_rows: false,
            state_revision_version: 4,
            pending_checkpoint_id: None,
            resize_ack: false,
            vim_baselines: HashSet::from([1]),
            continuation_baselines: HashSet::from([1]),
            snapshot_only: Arc::new(AtomicBool::new(false)),
            refresh_pending: Arc::new(AtomicBool::new(false)),
            last_input_seq: None,
            resize_sequence: 0,
            pending_yanks: Vec::new(),
        };
        let mut state = SessionState {
            clients: HashMap::from([(1, client)]),
            buffers: HashMap::from([(1, buffer)]),
            buffer_names: HashMap::new(),
            order: vec![1],
            layout: WindowLayout::new(1),
            history_offsets: HashMap::new(),
            next_buffer: 2,
            layout_command_owner: None,
            state_revision: 0,
            state_event_pending: false,
        };

        send_vim_snapshot(&mut state, 1);
        let Outgoing::VimState(payload) = receiver.try_recv().unwrap() else {
            panic!("oversized table should reset to authoritative state without continuation");
        };
        let state_payload: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(state_payload["matches"].as_array().unwrap().len(), 1);
        assert!(state_payload.get("match_generation").is_none());
        assert!(state.buffers[&1].match_generation == 0);
        assert!(!state.clients[&1].continuation_baselines.contains(&1));
        assert!(Arc::ptr_eq(
            state.buffers[&1].oversized_match_table.as_ref().unwrap(),
            state.buffers[&1].vim.search_matches_arc()
        ));
        send_vim_snapshot(&mut state, 1);
        let Outgoing::VimState(payload) = receiver.try_recv().unwrap() else {
            panic!("unchanged oversized matches must remain on the fallback path");
        };
        let state_payload: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(state_payload["matches"].as_array().unwrap().len(), 1);
        assert_eq!(state.buffers[&1].match_generation, 0);

        let buffer = state.buffers.get_mut(&1).unwrap();
        buffer.child.kill().unwrap();
        buffer.child.wait().unwrap();
    }

    #[test]
    fn oversized_legacy_continuation_cache_uses_match_and_scalar_identity() {
        let cwd = std::env::current_dir().unwrap();
        let mut buffer = spawn_buffer(
            vec![OsString::from("/bin/sleep"), OsString::from("30")],
            &cwd,
            PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            },
        )
        .unwrap()
        .0;
        let mut continuation = buffer.vim.continuation();
        continuation.matches = (0..65_000)
            .map(|row| vec![crate::vim::Position { row, col: 0 }])
            .collect();
        buffer.vim = crate::vim::Vim::from_continuation(continuation).unwrap();
        assert!(vim_continuation_payload(&buffer.vim, 1).is_none());
        assert!(legacy_continuation_payload(&mut buffer, 1).is_none());
        let (cached_matches, signature) =
            buffer.oversized_legacy_continuation.as_ref().unwrap();
        assert!(Arc::ptr_eq(cached_matches, buffer.vim.search_matches_arc()));
        let signature = signature.clone();
        assert!(legacy_continuation_payload(&mut buffer, 1).is_none());
        assert_eq!(
            buffer.oversized_legacy_continuation.as_ref().unwrap().1,
            signature
        );

        let mut continuation = buffer.vim.continuation();
        continuation.search.push('x');
        buffer.vim = crate::vim::Vim::from_continuation(continuation).unwrap();
        assert!(legacy_continuation_payload(&mut buffer, 1).is_none());
        assert_ne!(
            buffer.oversized_legacy_continuation.as_ref().unwrap().1,
            signature
        );

        buffer.child.kill().unwrap();
        buffer.child.wait().unwrap();
    }

    #[test]
    fn newly_visible_v4_buffer_sends_client_table_baseline_without_generation_churn() {
        let cwd = std::env::current_dir().unwrap();
        let size = PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        };
        let (buffer, _reader) = spawn_buffer(vec!["/bin/sh".into()], &cwd, size).unwrap();
        let make_client = |version, vim_baselines, continuation_baselines| {
            let (sender, _receiver) = mpsc::sync_channel(16);
            let (stream, _peer) = UnixStream::pair().unwrap();
            Client {
                sender,
                stream,
                rows: 24,
                cols: 80,
                resize_step: 5,
                initial_attach_version: Some(4),
                continuation_version: Some(version),
                row_attach: false,
                state_sync: false,
                history_rows: false,
                state_revision_version: 0,
                pending_checkpoint_id: None,
                resize_ack: false,
                vim_baselines,
                continuation_baselines,
                snapshot_only: Arc::new(AtomicBool::new(false)),
                refresh_pending: Arc::new(AtomicBool::new(false)),
                last_input_seq: None,
                resize_sequence: 0,
                pending_yanks: Vec::new(),
            }
        };
        let mut state = SessionState {
            clients: HashMap::from([
                (1, make_client(4, HashSet::new(), HashSet::new())),
                (2, make_client(4, HashSet::new(), HashSet::new())),
            ]),
            buffers: HashMap::from([(1, buffer)]),
            buffer_names: HashMap::new(),
            order: vec![1],
            layout: WindowLayout::new(1),
            history_offsets: HashMap::new(),
            next_buffer: 2,
            layout_command_owner: None,
            state_revision: 0,
            state_event_pending: false,
        };

        send_vim_snapshot(&mut state, 1);
        let generation = state.buffers[&1].match_generation;
        assert_eq!(generation, 1);
        for client in state.clients.values_mut() {
            client.vim_baselines.insert(1);
            client.continuation_baselines.insert(1);
        }

        // Client C recovered while buffer 1 was hidden: it has Vim state, but
        // no v4 match-table baseline.
        let (sender, receiver) = mpsc::sync_channel(16);
        let (stream, _peer) = UnixStream::pair().unwrap();
        state.clients.insert(
            3,
            Client {
                sender,
                stream,
                rows: 24,
                cols: 80,
                resize_step: 5,
                initial_attach_version: Some(4),
                continuation_version: Some(4),
                row_attach: false,
                state_sync: false,
                history_rows: false,
                state_revision_version: 0,
                pending_checkpoint_id: None,
                resize_ack: false,
                vim_baselines: HashSet::from([1]),
                continuation_baselines: HashSet::new(),
                snapshot_only: Arc::new(AtomicBool::new(false)),
                refresh_pending: Arc::new(AtomicBool::new(false)),
                last_input_seq: None,
                resize_sequence: 0,
                pending_yanks: Vec::new(),
            },
        );

        send_visible_buffer_snapshots(&mut state);
        assert_eq!(state.buffers[&1].match_generation, generation);
        let mut saw_table = false;
        let mut saw_checkpoint = false;
        while let Ok(message) = receiver.try_recv() {
            match message {
                Outgoing::VimMatchTable(table) => {
                    assert_eq!(
                        u64::from_be_bytes(table[8..16].try_into().unwrap()),
                        generation
                    );
                    saw_table = true;
                }
                Outgoing::InitialCheckpoint(_) => saw_checkpoint = true,
                _ => {}
            }
        }
        assert!(saw_table, "newly visible client must receive the table baseline");
        assert!(saw_checkpoint, "newly visible client must receive a checkpoint");
        assert!(state.clients[&3].continuation_baselines.contains(&1));

        send_vim_snapshot(&mut state, 1);
        assert_eq!(state.buffers[&1].match_generation, generation);
        assert!(receiver.try_recv().is_err(), "baseline should not be resent");

        // A newly attached client's checkpoint can observe changed matches.
        // Existing v4 clients must receive that new generation before any
        // state referring to it, even though only D needs a checkpoint.
        state.buffers.get_mut(&1).unwrap().last_match_table =
            Arc::from(vec![vec![crate::vim::Position { row: 0, col: 0 }]]);
        let (sender, next_receiver) = mpsc::sync_channel(16);
        let (stream, _peer) = UnixStream::pair().unwrap();
        state.clients.insert(
            4,
            Client {
                sender,
                stream,
                rows: 24,
                cols: 80,
                resize_step: 5,
                initial_attach_version: Some(4),
                continuation_version: Some(4),
                row_attach: false,
                state_sync: false,
                history_rows: false,
                state_revision_version: 0,
                pending_checkpoint_id: None,
                resize_ack: false,
                vim_baselines: HashSet::from([1]),
                continuation_baselines: HashSet::new(),
                snapshot_only: Arc::new(AtomicBool::new(false)),
                refresh_pending: Arc::new(AtomicBool::new(false)),
                last_input_seq: None,
                resize_sequence: 0,
                pending_yanks: Vec::new(),
            },
        );
        send_visible_buffer_snapshots(&mut state);
        assert_eq!(state.buffers[&1].match_generation, generation + 1);
        let mut c_received_new_generation = false;
        while let Ok(message) = receiver.try_recv() {
            if let Outgoing::VimMatchTable(table) = message {
                assert_eq!(
                    u64::from_be_bytes(table[8..16].try_into().unwrap()),
                    generation + 1
                );
                c_received_new_generation = true;
            }
        }
        assert!(
            c_received_new_generation,
            "existing v4 clients must receive a globally advanced table"
        );
        assert!(next_receiver.try_recv().is_ok());
    }

    #[test]
    fn v4_match_table_is_sent_once_and_references_keep_full_search_results() {
        let matches: Vec<Vec<(usize, u16)>> = (0..960).map(|row| vec![(row, 0)]).collect();
        let state = serde_json::json!({
            "buffer": 7,
            "mode": "normal",
            "cursor_row": 0,
            "cursor_col": 0,
            "matches": matches,
            "active_match": 0
        });
        let state = serde_json::to_vec(&state).unwrap();
        let continuation = serde_json::json!({
            "version": 1,
            "mode": "Normal",
            "matches": matches,
            "active_match": 0
        });
        let mut continuation_payload = 7_u64.to_be_bytes().to_vec();
        continuation_payload.extend_from_slice(&serde_json::to_vec(&continuation).unwrap());

        let mut generation = 0;
        let mut cached = Vec::new();
        let (state_v4, continuation_v4, table) = serialize_vim_v4_payloads(
            7, &state, &continuation_payload, &matches, &mut generation, &mut cached, false,
        )
        .unwrap();
        let table = table.expect("first update must establish complete table");
        assert_eq!(generation, 1);
        assert_eq!(&table[..8], &7_u64.to_be_bytes());
        assert_eq!(&table[8..16], &1_u64.to_be_bytes());
        let decoded: Vec<Vec<(usize, u16)>> = serde_json::from_slice(&table[16..]).unwrap();
        assert_eq!(decoded, matches);

        let (next_state, next_continuation, next_table) = serialize_vim_v4_payloads(
            7, &state, &continuation_payload, &matches, &mut generation, &mut cached, false,
        )
        .unwrap();
        assert!(next_table.is_none(), "unchanged table must not be retransmitted");
        let (_, _, repeated_table) = serialize_vim_v4_payloads(
            7, &state, &continuation_payload, &matches, &mut generation, &mut cached, true,
        )
        .unwrap();
        let repeated_table = repeated_table.unwrap();
        assert_eq!(generation, 1, "resending must not invalidate other clients");
        assert_eq!(u64::from_be_bytes(repeated_table[8..16].try_into().unwrap()), 1);
        let framed = |payloads: &[&[u8]]| payloads.iter().map(|payload| payload.len() + 5).sum::<usize>();
        let legacy_bytes = framed(&[&state, &continuation_payload]);
        let v4_first_bytes = framed(&[&table, &state_v4, &continuation_v4]);
        let v4_next_bytes = framed(&[&next_state, &next_continuation]);
        eprintln!(
            "search-sync bytes: legacy={} v4-first={} v4-continuation={}",
            legacy_bytes, v4_first_bytes, v4_next_bytes
        );
        assert!(v4_first_bytes < legacy_bytes);
        assert!(v4_next_bytes < legacy_bytes);
        assert!(serde_json::from_slice::<serde_json::Value>(&next_state).unwrap()["matches"]
            .as_array().unwrap().is_empty());
        assert!(serde_json::from_slice::<serde_json::Value>(&next_continuation[8..]).unwrap()["matches"]
            .as_array().unwrap().is_empty());
    }

    #[test]
    fn v4_match_table_preserves_offscreen_matches_beyond_legacy_position_limit() {
        let make_vim = |count: usize| {
            let mut continuation = crate::vim::Vim::new().continuation();
            continuation.matches = (0..count)
                .map(|row| {
                    vec![crate::vim::Position {
                        row: row + 10_000,
                        col: 3,
                    }]
                })
                .collect();
            crate::vim::Vim::from_continuation(continuation).unwrap()
        };
        let vim = make_vim(9_000);
        let table = full_match_table(4, 1, &vim).unwrap();
        let decoded: Vec<Vec<(usize, u16)>> = serde_json::from_slice(&table[16..]).unwrap();
        assert_eq!(decoded.len(), 9_000);
        assert_eq!(decoded.first(), Some(&vec![(10_000, 3)]));
        assert_eq!(decoded.last(), Some(&vec![(18_999, 3)]));

        let oversized = make_vim(150_000);
        assert!(
            full_match_table(4, 1, &oversized).is_none(),
            "oversized full tables must fall back rather than truncate"
        );
    }

    #[test]
    fn v4_reference_expansion_respects_final_frame_limit_without_advancing_generation() {
        let state = br#"{"buffer":7,"matches":[]}"#;
        let base = serde_json::json!({"matches": [], "search": ""});
        let base_len = serde_json::to_vec(&base).unwrap().len();
        let search_len = MAX_FRAME - 8 - base_len - 10;
        let continuation = serde_json::json!({
            "matches": [],
            "search": "x".repeat(search_len)
        });
        let mut continuation_payload = 7_u64.to_be_bytes().to_vec();
        continuation_payload.extend_from_slice(&serde_json::to_vec(&continuation).unwrap());
        assert!(continuation_payload.len() < MAX_FRAME);

        let mut generation = 0;
        let mut cached = Vec::new();
        assert!(serialize_vim_v4_payloads(
            7, state, &continuation_payload, &[], &mut generation, &mut cached, false,
        ).is_none());
        assert_eq!(generation, 0);
        assert!(cached.is_empty());
    }

    #[test]
    fn continuation_negotiation_requires_revisioned_state_and_preserves_legacy_v2() {
        assert_eq!(negotiated_continuation_version(Some(4), Some(4)), Some(4));
        assert_eq!(negotiated_continuation_version(Some(4), Some(3)), None);
        assert_eq!(negotiated_continuation_version(Some(2), None), Some(2));
        assert_eq!(negotiated_continuation_version(Some(3), Some(4)), Some(3));
        assert_eq!(negotiated_continuation_version(Some(3), None), None);
        assert_eq!(negotiated_continuation_version(Some(1), Some(4)), None);
    }
    #[test]
    fn continuation_checkpoint_is_only_required_for_capable_uncheckpointed_buffers() {
        assert!(continuation_checkpoint_required(Some(2), Some(3), false));
        assert!(!continuation_checkpoint_required(Some(2), Some(3), true));
        assert!(!continuation_checkpoint_required(None, Some(3), false));
        assert!(!continuation_checkpoint_required(Some(2), Some(2), false));
        assert!(!continuation_checkpoint_required(None, None, false));
        assert!(continuation_checkpoint_required(Some(2), Some(4), false));
        assert!(!continuation_checkpoint_required(Some(2), Some(4), true));
    }


    #[test]
    fn continuation_snapshot_frame_follows_vim_state_in_same_message() {
        let continuation = vim_continuation_payload(&crate::vim::Vim::new(), 0x0102).unwrap();
        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        write_message(
            &mut writer,
            Outgoing::VimStateContinuation(b"state".to_vec(), continuation.clone()),
        )
        .unwrap();
        assert_eq!(
            read_frame(&mut reader).unwrap(),
            Some((VIM_STATE, b"state".to_vec()))
        );
        assert_eq!(
            read_frame(&mut reader).unwrap(),
            Some((VIM_CONTINUATION, continuation.clone()))
        );
        assert_eq!(&continuation[..8], &0x0102_u64.to_be_bytes());
        let decoded: crate::vim::VimContinuation =
            serde_json::from_slice(&continuation[8..]).unwrap();
        assert_eq!(
            &continuation[8..],
            serde_json::to_vec(&crate::vim::Vim::new().continuation()).unwrap()
        );
    }
    #[test]
    fn continuation_frame_accepts_exact_limit_and_rejects_one_byte_over() {
        let mut continuation = crate::vim::Vim::new().continuation();
        let empty_len = serde_json::to_vec(&continuation).unwrap().len();
        let search_len = MAX_FRAME - 8 - empty_len;
        continuation.search = "x".repeat(search_len);
        let payload = vim_continuation_frame_payload(&continuation, 7).unwrap();
        assert_eq!(payload.len(), MAX_FRAME);
        assert_eq!(&payload[..8], &7_u64.to_be_bytes());

        continuation.search.push('x');
        assert!(vim_continuation_frame_payload(&continuation, 7).is_none());
    }
    #[test]
    fn capped_writer_grows_geometrically_without_exceeding_limit() {
        let limit = 128 * 1024;
        let mut writer = CappedVecWriter::new(limit);
        let chunk = [b'x'; 17];
        let mut capacity = writer.bytes.capacity();
        let mut growths = 0;
        while writer.bytes.len() < limit {
            let length = chunk.len().min(limit - writer.bytes.len());
            writer.write_all(&chunk[..length]).unwrap();
            if writer.bytes.capacity() != capacity {
                growths += 1;
                capacity = writer.bytes.capacity();
                assert!(capacity <= limit);
            }
        }
        assert_eq!(writer.bytes.len(), limit);
        assert!(growths <= 6, "unexpectedly frequent growth: {growths}");
        assert!(writer.write_all(b"x").is_err());
    }

    #[test]
    fn oversized_continuation_falls_back_to_authoritative_full_state() {
        let mut continuation = crate::vim::Vim::new().continuation();
        continuation.search = "x".repeat(MAX_FRAME);
        assert!(vim_continuation_frame_payload(&continuation, 7).is_none());

        let update = select_vim_update(
            Some(b"cursor".to_vec()),
            b"authoritative state".to_vec(),
            None,
            true,
        );
        assert!(matches!(update, Outgoing::VimState(_)));

        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        write_message(&mut writer, update).unwrap();
        assert_eq!(
            read_frame(&mut reader).unwrap(),
            Some((VIM_STATE, b"authoritative state".to_vec()))
        );
    }
    #[test]
    fn continuation_only_overflow_broadcasts_full_state_to_v3_and_v2() {
        let make_client = |sender, stream, continuation_version| Client {
            sender,
            stream,
            rows: 24,
            cols: 80,
            resize_step: 5,
            initial_attach_version: None,
            continuation_version,
            row_attach: false,
            state_sync: true,
            history_rows: false,
            state_revision_version: 4,
            pending_checkpoint_id: None,
            resize_ack: false,
            vim_baselines: HashSet::from([7]),
            continuation_baselines: HashSet::from([7]),
            snapshot_only: Arc::new(AtomicBool::new(false)),
            refresh_pending: Arc::new(AtomicBool::new(false)),
            last_input_seq: None,
            resize_sequence: 0,
            pending_yanks: Vec::new(),
        };
        let (new_stream, _new_peer) = UnixStream::pair().unwrap();
        let (legacy_stream, _legacy_peer) = UnixStream::pair().unwrap();
        let (new_sender, new_receiver) = mpsc::sync_channel(8);
        let (legacy_sender, legacy_receiver) = mpsc::sync_channel(8);
        let (mut buffer, _reader) = spawn_buffer(
            vec![OsString::from("/bin/sleep"), OsString::from("30")],
            Path::new("/tmp"),
            PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            },
        )
        .unwrap();
        let old_continuation = vim_continuation_payload(&buffer.vim, 7).unwrap();
        buffer.last_vim_state = vim_snapshot_payload(&mut buffer, 7, false, None);
        buffer.last_vim_continuation = Some(old_continuation);
        let mut continuation = buffer.vim.continuation();
        continuation.mode = crate::vim::Mode::Insert;
        continuation.insert_pending = vec![b'x'; MAX_FRAME];
        buffer.vim = crate::vim::Vim::from_continuation(continuation).unwrap();
        let mut state = SessionState {
            clients: HashMap::from([
                (1, make_client(new_sender, new_stream, Some(3))),
                (2, make_client(legacy_sender, legacy_stream, Some(2))),
            ]),
            buffers: HashMap::from([(7, buffer)]),
            buffer_names: HashMap::new(),
            order: vec![7],
            layout: WindowLayout::new(1),
            history_offsets: HashMap::new(),
            next_buffer: 8,
            layout_command_owner: None,
            state_revision: 0,
            state_event_pending: false,
        };

        send_vim_continuation(&mut state, 7);

        let new_messages: Vec<_> = new_receiver.try_iter().collect();
        let legacy_messages: Vec<_> = legacy_receiver.try_iter().collect();
        assert!(
            new_messages
                .iter()
                .any(|message| matches!(message, Outgoing::VimState(_)))
        );
        assert!(
            legacy_messages
                .iter()
                .any(|message| matches!(message, Outgoing::VimState(_)))
        );
        assert!(
            new_messages
                .iter()
                .all(|message| !matches!(message, Outgoing::VimContinuation(_)))
        );
        assert!(
            legacy_messages
                .iter()
                .all(|message| !matches!(message, Outgoing::VimContinuation(_)))
        );
        assert!(state.buffers[&7].last_vim_continuation.is_none());
        let buffer = state.buffers.get_mut(&7).unwrap();
        buffer.child.kill().unwrap();
        buffer.child.wait().unwrap();
    }

    #[test]
    fn continuation_only_update_precedes_ack_and_skips_v2_clients() {
        let make_client = |sender, stream, continuation_version| Client {
            sender,
            stream,
            rows: 24,
            cols: 80,
            resize_step: 5,
            initial_attach_version: None,
            continuation_version,
            row_attach: false,
            state_sync: true,
            history_rows: false,
            state_revision_version: 4,
            pending_checkpoint_id: None,
            resize_ack: false,
            vim_baselines: HashSet::new(),
            continuation_baselines: HashSet::new(),
            snapshot_only: Arc::new(AtomicBool::new(false)),
            refresh_pending: Arc::new(AtomicBool::new(false)),
            last_input_seq: None,
            resize_sequence: 0,
            pending_yanks: Vec::new(),
        };
        let (new_stream, _new_peer) = UnixStream::pair().unwrap();
        let (legacy_stream, _legacy_peer) = UnixStream::pair().unwrap();
        let (new_sender, new_receiver) = mpsc::sync_channel(8);
        let (legacy_sender, legacy_receiver) = mpsc::sync_channel(8);
        let mut state = SessionState {
            clients: HashMap::from([
                (1, make_client(new_sender, new_stream, Some(3))),
                (2, make_client(legacy_sender, legacy_stream, Some(2))),
            ]),
            buffers: HashMap::new(),
            buffer_names: HashMap::new(),
            order: Vec::new(),
            layout: WindowLayout::new(1),
            history_offsets: HashMap::new(),
            next_buffer: 1,
            layout_command_owner: None,
            state_revision: 0,
            state_event_pending: false,
        };
        let payload = vec![1, 2, 3];
        broadcast(&mut state, Outgoing::VimContinuation(payload.clone()));
        acknowledge_input(&mut state, 1, 9, true);

        assert!(matches!(new_receiver.try_recv(), Ok(Outgoing::Revision(1))));
        assert!(matches!(
            new_receiver.try_recv(),
            Ok(Outgoing::VimContinuation(bytes)) if bytes == payload
        ));
        assert!(matches!(
            new_receiver.try_recv(),
            Ok(Outgoing::InputAck(9, 1, true))
        ));
        assert!(matches!(
            new_receiver.try_recv(),
            Ok(Outgoing::StateEventEnd(1, Some(9)))
        ));
        assert!(matches!(
            legacy_receiver.try_recv(),
            Ok(Outgoing::Revision(1))
        ));
        assert!(matches!(
            legacy_receiver.try_recv(),
            Ok(Outgoing::StateEventEnd(1, None))
        ));
        assert!(legacy_receiver.try_recv().is_err());
    }
}
