use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};

use std::time::{Duration, Instant};
use crate::Request;
use crate::input::{InputAction, InputDecoder};
use crate::render::{BUFFER_OUTPUT, BUFFER_SNAPSHOT, Renderer, VIM_CURSOR_STATE, VIM_STATE};
use crate::runtime::{SessionPaths, write_request};
#[cfg(test)]
use crate::server::read_frame;
use crate::server::{
    CLOSE, HISTORY_SNAPSHOT, HISTORY_VIEW, INPUT, INPUT_ACK, INPUT_SYNC, RENAME_BUFFER, RESIZE,
    VIM_FLUSH_SYNC, VIM_KEY, VIM_KEY_SYNC, WINDOW_STATE, YANK, write_frame,
    INITIAL_CHECKPOINT, STATE_CHECKPOINT_END, STATE_CHECKPOINT_START, STATE_EVENT_END, STATE_RESYNC,
    STATE_REVISION,
};

const PROMPT_ESCAPE_TIMEOUT: Duration = Duration::from_millis(40);
const PROMPT_KEYS: &[&[u8]] = &[b"\x1b\x7f", b"\x1b\x08", b"\x1b[1;5D", b"\x1b[1;5C"];
pub(crate) const CLIENT_MAX_FRAME_SIZE: usize = 1024 * 1024;
const MAX_LAYOUT_NESTING: usize = 192;

pub(crate) fn decode_layout(payload: &[u8]) -> io::Result<crate::layout::LayoutSnapshot> {
    let mut depth = 0_usize;
    let mut quoted = false;
    let mut escaped = false;
    for &byte in payload {
        if quoted {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
        } else {
            match byte {
                b'"' => quoted = true,
                b'{' | b'[' => {
                    depth += 1;
                    if depth > MAX_LAYOUT_NESTING {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "layout is too deep"));
                    }
                }
                b'}' | b']' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    use serde::Deserialize;
    let mut deserializer = serde_json::Deserializer::from_slice(payload);
    deserializer.disable_recursion_limit();
    let snapshot = crate::layout::LayoutSnapshot::deserialize(&mut deserializer)
        .and_then(|snapshot| deserializer.end().map(|()| snapshot))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(snapshot)
}

fn supports_vim_continuation(version: Option<u16>) -> bool {
    matches!(version, Some(3 | 4))
}

fn configure_vim_continuation(renderer: &mut Renderer, supported: bool) {
    renderer.set_continuation_version_supported(supported);
}

#[derive(Default)]
struct IncrementalFrameReader {
    header: [u8; 5],
    header_len: usize,
    payload_len: Option<usize>,
    payload: Vec<u8>,
    eof: bool,
}

impl IncrementalFrameReader {
    fn frame_ready(&self) -> bool {
        self.payload_len.is_some_and(|length| self.payload.len() == length)
    }

    fn is_eof(&self) -> bool {
        self.eof
    }

    fn read_available(&mut self, reader: &mut impl Read) -> io::Result<Option<(u8, Vec<u8>)>> {
        if self.frame_ready() {
            return Ok(Some(self.take_frame()));
        }

        let remaining = if self.header_len < self.header.len() {
            self.header.len() - self.header_len
        } else {
            self.payload_len.unwrap() - self.payload.len()
        };
        let mut received = [0; 64 * 1024];
        let read_len = remaining.min(received.len());
        let count = match reader.read(&mut received[..read_len]) {
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => return Err(error),
        };
        if count == 0 {
            self.eof = true;
            if self.header_len < self.header.len() {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "incomplete frame payload",
            ));
        }

        if self.header_len < self.header.len() {
            let header_count = count.min(self.header.len() - self.header_len);
            self.header[self.header_len..self.header_len + header_count]
                .copy_from_slice(&received[..header_count]);
            self.header_len += header_count;
            if self.header_len == self.header.len() {
                let length = u32::from_be_bytes(self.header[1..].try_into().unwrap()) as usize;
                if length > CLIENT_MAX_FRAME_SIZE {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "frame is too large",
                    ));
                }
                self.payload = Vec::with_capacity(length);
                self.payload_len = Some(length);
                self.payload.extend_from_slice(&received[header_count..count]);
            }
        } else {
            self.payload.extend_from_slice(&received[..count]);
        }

        if self.frame_ready() {
            Ok(Some(self.take_frame()))
        } else {
            Ok(None)
        }
    }

    fn take_frame(&mut self) -> (u8, Vec<u8>) {
        let kind = self.header[0];
        self.header_len = 0;
        self.payload_len = None;
        (kind, std::mem::take(&mut self.payload))
    }
}


struct RawMode;
struct TerminalScreen;
pub(crate) fn validate_terminal() -> io::Result<()> {
    use std::io::IsTerminal;

    let stdin = io::stdin();
    let stdout = io::stdout();
    let usable = |fd, wrong_access| {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        flags >= 0 && flags & libc::O_ACCMODE != wrong_access
    };
    if !stdin.is_terminal()
        || !stdout.is_terminal()
        || !usable(stdin.as_raw_fd(), libc::O_WRONLY)
        || !usable(stdout.as_raw_fd(), libc::O_RDONLY)
    {
        return Err(io::Error::other(
            "interactive session requires a readable terminal on stdin and a writable terminal on stdout; use --detached for headless creation",
        ));
    }

    crossterm::terminal::enable_raw_mode()
        .and_then(|()| crossterm::terminal::disable_raw_mode())
        .map_err(|error| io::Error::other(format!("cannot use terminal: {error}")))
}


impl RawMode {
    fn enable() -> io::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

impl TerminalScreen {
    fn enter() -> io::Result<Self> {
        crossterm::execute!(
            io::stdout(),
            crossterm::terminal::EnterAlternateScreen,
            crossterm::style::Print("\x1b_st-vim;0\x1b\\"),
            crossterm::style::Print("\x1b[?1000h\x1b[?1006h"),
            crossterm::cursor::Hide
        )?;
        Ok(Self)
    }
}

impl Drop for TerminalScreen {
    fn drop(&mut self) {
        let _ = crossterm::execute!(
            io::stdout(),
            crossterm::style::Print("\x1b_st-vim;1\x1b\\"),
            crossterm::style::Print("\x1b[?1000l\x1b[?1006l"),
            crossterm::event::DisableBracketedPaste,
            crossterm::style::SetAttribute(crossterm::style::Attribute::Reset),
            crossterm::cursor::Show,
            crossterm::terminal::LeaveAlternateScreen
        );
    }
}

struct RenamePrompt {
    buffer: u64,
    name: String,
    cursor: usize,
    pending_escape: Vec<u8>,
    escape_started: Option<Instant>,
    pending_utf8: Vec<u8>,
}

#[derive(Default)]
struct InputSequence {
    sent: u64,
    scroll_fence: Option<u64>,
    acknowledged: u64,
    acknowledged_revision: Option<u64>,
    causal: bool,
    ack_revisions: BTreeMap<u64, u64>,
    event_revisions: BTreeMap<u64, u64>,
    fenced: u64,
    fenced_revision: u64,
    checkpoint_ack: Option<(u64, u64)>,
    state_revision: StateRevision,
}

impl InputSequence {
    fn send(&mut self, server: &mut UnixStream, kind: u8, bytes: &[u8]) -> io::Result<u64> {
        let sequence = self
            .sent
            .checked_add(1)
            .ok_or_else(|| io::Error::other("input sequence exhausted"))?;
        let mut payload = Vec::with_capacity(8 + bytes.len());
        payload.extend_from_slice(&sequence.to_be_bytes());
        payload.extend_from_slice(bytes);
        write_frame(server, kind, &payload)?;
        self.sent = sequence;
        Ok(sequence)
    }

    fn acknowledge(&mut self, sequence: u64, revision: Option<u64>) -> Option<(u64, u64)> {
        let sequence = sequence.min(self.sent);
        if sequence > self.acknowledged {
            self.acknowledged = sequence;
            self.acknowledged_revision = revision;
        } else if sequence == self.acknowledged {
            if let Some(revision) = revision {
                self.acknowledged_revision =
                    Some(self.acknowledged_revision.unwrap_or(0).max(revision));
            }
        }
        if self.causal {
            if let Some(revision) = revision {
                self.ack_revisions.insert(sequence, revision);
            }
            self.advance_fence()
        } else {
            None
        }
    }

    fn tagged_event(&mut self, sequence: u64, revision: u64) -> Option<(u64, u64)> {
        if !self.causal || sequence == 0 || sequence > self.sent {
            return None;
        }
        self.event_revisions.insert(sequence, revision);
        self.advance_fence()
    }

    fn advance_fence(&mut self) -> Option<(u64, u64)> {
        let mut advanced = false;
        while self.fenced < self.sent {
            let next = self.fenced + 1;
            let (Some(ack_revision), Some(event_revision)) = (
                self.ack_revisions.get(&next).copied(),
                self.event_revisions.get(&next).copied(),
            ) else {
                break;
            };
            if ack_revision != event_revision {
                break;
            }
            self.ack_revisions.remove(&next);
            self.event_revisions.remove(&next);
            self.fenced = next;
            self.fenced_revision = event_revision;
            advanced = true;
        }
        advanced.then_some((self.fenced, self.fenced_revision))
    }

    fn settled(&self) -> bool {
        self.acknowledged == self.sent
            && (!self.state_revision.enabled
                || (self.state_revision.initial_ready
                    && self.state_revision.is_installed(if self.causal {
                        self.fenced_revision
                    } else {
                        self.acknowledged_revision.unwrap_or(0)
                    })
                    && (!self.causal || self.fenced == self.sent)))
    }

}
fn reconcile_input_context(
    decoder: &mut InputDecoder,
    input: &InputSequence,
    scope: Option<(u64, u64)>,
    boundary_sequence: u64,
) -> u64 {
    let confirmed_sequence = if input.causal {
        input.fenced
    } else if input
        .acknowledged_revision
        .is_some_and(|revision| revision <= input.state_revision.installed)
    {
        input.acknowledged
    } else {
        0
    };
    decoder.confirm_context_sequence(confirmed_sequence);
    decoder.finish_context_boundary(boundary_sequence, scope);
    confirmed_sequence
}
fn reconcile_legacy_input_ack(
    decoder: &mut InputDecoder,
    input: &mut InputSequence,
    sequence: u64,
    context: crate::input::InputContext,
    scope: Option<(u64, u64)>,
) {
    input.acknowledge(sequence, None);
    decoder.confirm_context_sequence(input.acknowledged);
    decoder.finish_context_boundary(input.acknowledged, scope);
    decoder.authoritative_context_installed(context, input.acknowledged, scope);
}
#[derive(Default)]
struct StateRevision {
    enabled: bool,
    initial_ready: bool,
    installed: u64,
    pending: Option<u64>,
    gap: bool,
    checkpoint_active: bool,
}


impl StateRevision {
    fn checkpoint_start(&mut self) {
        self.checkpoint_active = true;
        self.pending = None;
    }
    fn receive(&mut self, revision: u64) -> bool {
        let newly_gapped = self.initial_ready
            && revision > self.installed.saturating_add(1)
            && !self.gap;
        self.gap |= newly_gapped;
        self.pending = Some(revision);
        newly_gapped
    }

    fn event_end(&mut self, revision: u64) -> bool {
        if self.pending != Some(revision) {
            let newly_gapped = !self.gap;
            self.gap = true;
            return newly_gapped;
        }
        self.installed = self.installed.max(revision);
        self.pending = None;
        false
    }

    fn checkpoint_end(&mut self, revision: u64) {
        if revision >= self.installed {
            self.installed = revision;
            self.pending = None;
            self.gap = false;
            self.initial_ready = true;
            self.checkpoint_active = false;
        }
    }

    fn is_installed(&self, revision: u64) -> bool {
        !self.gap
            && !self.checkpoint_active
            && self.pending.is_none()
            && self.installed >= revision
    }
    fn suspends_state_frames(&self) -> bool {
        self.enabled && self.gap && !self.checkpoint_active
    }
}
impl StateRevision {
    fn matches_event(&self, revision: u64) -> bool {
        !self.gap && self.pending == Some(revision)
    }
    fn matches_checkpoint(&self, revision: u64) -> bool {
        (self.checkpoint_active || !self.initial_ready) && revision >= self.installed
    }
    fn reject_uncommitted_event(&mut self) {
        self.gap = true;
        self.pending = None;
    }
}
fn checkpoint_failed(failures: &mut u8) -> bool {
    *failures = failures.saturating_add(1);
    *failures >= 2
}

fn checkpoint_succeeded(failures: &mut u8) {
    *failures = 0;
}

const MAX_PENDING_STATE_BYTES: usize = 128 * 1024 * 1024;
const MAX_PENDING_STATE_FRAMES: usize = 8192;

fn queue_state_frame(
    frames: &mut Vec<(u8, Vec<u8>)>,
    total_bytes: &mut usize,
    kind: u8,
    payload: Vec<u8>,
) -> bool {
    let Some(total) = total_bytes.checked_add(payload.len()) else {
        return false;
    };
    if total > MAX_PENDING_STATE_BYTES || frames.len() >= MAX_PENDING_STATE_FRAMES {
        return false;
    }
    *total_bytes = total;
    frames.push((kind, payload));
    true
}

fn commit_state_frames(
    renderer: &mut Renderer,
    frames: &mut Vec<(u8, Vec<u8>)>,
    total_bytes: &mut usize,
) -> io::Result<bool> {
    if frames.is_empty() {
        *total_bytes = 0;
        return Ok(false);
    }
    renderer.validate_row_parts(frames)?;
    for (kind, payload) in frames.drain(..) {
        if kind == WINDOW_STATE {
            let snapshot = decode_layout(&payload)?;
            renderer.set_layout(snapshot);
        } else if kind == crate::server::VIM_CONTINUATION {
            renderer.apply_vim_continuation(&payload)?;
        } else {
            renderer.apply_frame(kind, &payload)?;
        }
    }
    *total_bytes = 0;
    Ok(true)
}

fn stage_state_frame(
    renderer: &mut Renderer,
    frames: &mut Vec<(u8, Vec<u8>)>,
    total_bytes: &mut usize,
    transactional: bool,
    kind: u8,
    payload: Vec<u8>,
) -> io::Result<bool> {
    if transactional {
        Ok(queue_state_frame(frames, total_bytes, kind, payload))
    } else if kind == WINDOW_STATE {
        let snapshot = decode_layout(&payload)?;
        renderer.set_layout(snapshot);
        Ok(true)
    } else if kind == crate::server::VIM_CONTINUATION {
        renderer.apply_vim_continuation(&payload)?;
        Ok(true)
    } else {
        renderer.apply_frame(kind, &payload)?;
        Ok(true)
    }
}


#[derive(Clone, Copy, PartialEq, Eq)]
enum PromptResult {
    Editing,
    Commit,
    Cancel,
}

impl RenamePrompt {
    fn new(buffer: u64, name: String) -> Self {
        let cursor = name.len();
        Self {
            buffer,
            name,
            cursor,
            pending_escape: Vec::new(),
            escape_started: None,
            pending_utf8: Vec::new(),
        }
    }

    fn display(&self) -> (String, usize) {
        let prefix = format!("Rename {}: ", self.buffer);
        let cursor = prefix.len() + self.cursor;
        (prefix + &self.name, cursor)
    }

    fn feed(&mut self, bytes: &[u8]) -> (PromptResult, usize) {
        for (index, &byte) in bytes.iter().enumerate() {
            if !self.pending_escape.is_empty() {
                self.pending_escape.push(byte);
                if PROMPT_KEYS.contains(&self.pending_escape.as_slice()) {
                    match self.pending_escape.as_slice() {
                        b"\x1b\x7f" | b"\x1b\x08" => self.delete_previous_word(),
                        b"\x1b[1;5D" => self.cursor = self.previous_word(),
                        b"\x1b[1;5C" => self.cursor = self.next_word(),
                        _ => unreachable!(),
                    }
                    self.pending_escape.clear();
                    self.escape_started = None;
                } else if !PROMPT_KEYS
                    .iter()
                    .any(|key| key.starts_with(&self.pending_escape))
                {
                    return (PromptResult::Cancel, bytes.len());
                }
                continue;
            }
            match byte {
                b'\r' | b'\n' => return (PromptResult::Commit, index + 1),
                b'\x1b' => {
                    self.pending_utf8.clear();
                    self.pending_escape.push(byte);
                    self.escape_started = Some(Instant::now());
                }
                b'\x03' => return (PromptResult::Cancel, bytes.len()),
                b'\x08' | b'\x7f' => {
                    self.pending_utf8.clear();
                    if let Some((start, _)) = self.name[..self.cursor].char_indices().next_back() {
                        self.name.drain(start..self.cursor);
                        self.cursor = start;
                    }
                }
                b'\x17' => {
                    self.pending_utf8.clear();
                    self.delete_previous_word();
                }
                b'\x15' => {
                    self.pending_utf8.clear();
                    self.name.clear();
                    self.cursor = 0;
                }
                byte if byte.is_ascii_control() => self.pending_utf8.clear(),
                byte if byte.is_ascii() => {
                    self.name.insert(self.cursor, byte as char);
                    self.cursor += 1;
                }
                byte => self.push_utf8_byte(byte),
            }
        }
        (PromptResult::Editing, bytes.len())
    }

    fn previous_word(&self) -> usize {
        self.name[..self.cursor]
            .trim_end_matches(char::is_whitespace)
            .trim_end_matches(|character: char| !character.is_whitespace())
            .len()
    }

    fn delete_previous_word(&mut self) {
        let start = self.previous_word();
        self.name.drain(start..self.cursor);
        self.cursor = start;
    }

    fn next_word(&self) -> usize {
        let suffix = &self.name[self.cursor..];
        let word_end = suffix.find(char::is_whitespace).unwrap_or(suffix.len());
        let rest = &suffix[word_end..];
        self.cursor + word_end + rest.len() - rest.trim_start_matches(char::is_whitespace).len()
    }

    fn push_utf8_byte(&mut self, byte: u8) {
        self.pending_utf8.push(byte);
        match std::str::from_utf8(&self.pending_utf8) {
            Ok(character) => {
                if !character.chars().any(char::is_control) {
                    self.name.insert_str(self.cursor, character);
                    self.cursor += character.len();
                }
                self.pending_utf8.clear();
            }
            Err(error) if error.error_len().is_none() => {}
            Err(_) => self.pending_utf8.clear(),
        }
    }
}

fn read_response_cancellable(
    reader: &mut impl Read,
    interrupted: impl Fn() -> bool,
    timeout: Duration,
) -> io::Result<crate::Response> {
    let started = Instant::now();
    let mut response_line = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        if interrupted() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted"));
        }
        if started.elapsed() >= timeout {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for session handshake",
            ));
        }
        match reader.read(&mut byte) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "invalid response",
                ));
            }
            Ok(_) if byte[0] == b'\n' => {
                return serde_json::from_slice(&response_line).map_err(io::Error::other);
            }
            Ok(_) => {
                response_line.push(byte[0]);
                if response_line.len() > 4096 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid response",
                    ));
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn attach(
    paths: &SessionPaths,
    name: &str,
    config: crate::config::Config,
) -> io::Result<()> {
    attach_socket(&paths.socket_path(name), name, config)
}

pub(crate) fn attach_socket(
    socket_path: &std::path::Path,
    name: &str,
    config: crate::config::Config,
) -> io::Result<()> {
    let cancellation = crate::remote::Cancellation::install()?;
    match attach_socket_cancellable(socket_path, name, config, &cancellation) {
        Err(error) if cancellation.is_interrupted() => Ok(()),
        result => result,
    }
}
pub(crate) fn attach_socket_cancellable(
    socket_path: &std::path::Path,
    name: &str,
    config: crate::config::Config,
    cancellation: &crate::remote::Cancellation,
) -> io::Result<()> {
    if cancellation.is_interrupted() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted"));
    }
    let (cols, rows) = terminal_size();
    let mut writer = UnixStream::connect(socket_path)?;
    writer.set_read_timeout(Some(Duration::from_millis(100)))?;
    writer.set_write_timeout(Some(Duration::from_secs(5)))?;
    write_request(
        &mut writer,
        &Request {
            op: "attach".into(),
            name: name.into(),
            action: None,
            args: None,
            rows: rows.max(1),
            cols: cols.max(1),
            resize_step: config.resize.step_percent,
            initial_attach_version: Some(2),
            state_revision_version: Some(4),
            resize_ack_version: Some(1),
            history_rows_version: Some(2),
            continuation_version: Some(4),
        },
    )?;
    let mut reader = std::io::BufReader::new(writer.try_clone()?);
    let response = read_response_cancellable(
        &mut reader,
        || cancellation.is_interrupted(),
        Duration::from_secs(30),
    )?;
    if !response.ok {
        return Err(io::Error::other(response.error));
    }
    ensure_vim_protocol(response.supports_vim_protocol)?;
    ensure_input_ack_support(response.supports_input_ack)?;
    ensure_resize_support(config.resize.step_percent, response.supports_resize_step)?;
    let initial_attach_supported = matches!(response.initial_attach_version, Some(1 | 2));
    let initial_attach_negotiated = response.initial_attach_version == Some(2);
    let vim_continuation_negotiated =
        supports_vim_continuation(response.continuation_version);
    let state_revision_negotiated = matches!(response.state_revision_version, Some(2 | 3 | 4));
    let checkpoint_request_ids_negotiated = matches!(response.state_revision_version, Some(3 | 4));
    let history_rows_negotiated = response.history_rows_version == Some(2);
    let resize_ack_negotiated = response.resize_ack_version == Some(1);

    let _raw_mode = RawMode::enable()?;
    let _terminal_screen = TerminalScreen::enter()?;
    crate::debug_log(format_args!(
        "client connected session={name} size={cols}x{rows}"
    ));
    writer.set_read_timeout(None)?;
    writer.set_write_timeout(None)?;

    let stdin = io::stdin();
    let stdin_fd = stdin.as_raw_fd();
    let server_fd = reader.get_ref().as_raw_fd();
    let mut frame_reader = IncrementalFrameReader::default();
    let stdout = io::stdout();
    let mut output = stdout.lock();
    let mut input = stdin.lock();
    let mut last_size = (cols, rows);
    let mut last_resize_check = Instant::now();
    let mut input_buffer = [0u8; 16 * 1024];
    let mut queued_input = VecDeque::new();
    let mut renderer = Renderer::with_config(config.clone());
    renderer.set_checkpoint_request_ids_supported(checkpoint_request_ids_negotiated);
    configure_vim_continuation(&mut renderer, vim_continuation_negotiated);
    renderer.set_history_rows_supported(history_rows_negotiated);
    let mut pending_state_frames = Vec::new();
    let mut pending_state_bytes = 0;
    let mut input_decoder = InputDecoder::configured(&config);
    let mut rename_prompt = None;
    let mut vim_escape_started = None;
    let mut input_sequence = InputSequence::default();
    input_sequence.state_revision.enabled = state_revision_negotiated;
    input_sequence.causal = response.state_revision_version == Some(4);
    let mut row_render_pending = initial_attach_supported;
    let mut state_checkpoint_pending = initial_attach_supported;
    let mut checkpoint_failures = 0;
    let mut resize_sequence = 0u64;
    let mut prediction_resync_after_checkpoint = false;
    let mut resize_fallback_after_checkpoint = false;

    loop {
        if input_sequence.scroll_fence.is_some() && input_sequence.settled() {
            input_sequence.scroll_fence = None;
        }
        while input_sequence.scroll_fence.is_none() && !queued_input.is_empty() {
            let context = input_decoder.context_for_scope(
                renderer.input_context(),
                renderer.input_context_scope(),
            );
            let count = if matches!(
                context,
                crate::input::InputContext::Insert | crate::input::InputContext::AppDisabled
            ) && input_decoder.is_idle()
                && queued_input.front() != Some(&0x1b)
            {
                queued_input
                    .iter()
                    .position(|byte| *byte == 0x1b)
                    .unwrap_or(queued_input.len())
            } else if input_decoder.is_idle() {
                let first = queued_input[0];
                let width = match first {
                    0xc2..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf4 => 4,
                    _ => 1,
                };
                width.min(queued_input.len())
            } else {
                1
            };
            let bytes: Vec<u8> = queued_input.drain(..count).collect();
            send_input(
                &mut writer,
                &mut input_decoder,
                &mut renderer,
                &mut rename_prompt,
                &mut output,
                last_size,
                &mut input_sequence,
                &bytes,
            )?;
            vim_escape_started = ends_with_unpaired_escape(&bytes, vim_escape_started.is_some())
                .then(Instant::now);
        }
        if cancellation.is_interrupted() {
            crate::debug_log(format_args!("client interrupted session={name}"));
            let _ = write_frame(&mut writer, 3, &[]);
            break;
        }
        if rename_prompt.as_ref().is_some_and(|prompt: &RenamePrompt| {
            prompt
                .escape_started
                .is_some_and(|started| started.elapsed() >= PROMPT_ESCAPE_TIMEOUT)
        }) {
            rename_prompt = None;
            renderer.set_prompt(None);
            renderer.draw(&mut output, last_size.0, last_size.1)?;
        }
        if let Some(action) = input_decoder.expire(Instant::now()) {
            let keep_escape_timeout =
                matches!(
                    &action,
                    InputAction::Bytes(bytes) | InputAction::ModeBytes(bytes, _)
                        if bytes.ends_with(&[0x1b])
                );
            handle_input_action(
                &mut writer,
                &mut input_decoder,
                &mut renderer,
                &mut rename_prompt,
                &mut output,
                last_size,
                &mut input_sequence,
                action,
            )?;
            if !keep_escape_timeout {
                vim_escape_started = None;
            }
        }
        if vim_escape_started
            .is_some_and(|started: Instant| started.elapsed() >= PROMPT_ESCAPE_TIMEOUT)
        {
            let sequence = input_sequence.send(&mut writer, VIM_FLUSH_SYNC, &[])?;
            predict_vim_flush(&mut writer, &mut renderer, &mut output, last_size, sequence)?;
            vim_escape_started = None;
        }
        let now = Instant::now();
        let mut timeout = input_decoder
            .remaining_timeout(now)
            .unwrap_or(Duration::from_millis(100));
        if let Some(started) = rename_prompt
            .as_ref()
            .and_then(|prompt| prompt.escape_started)
        {
            timeout =
                timeout.min(PROMPT_ESCAPE_TIMEOUT.saturating_sub(now.duration_since(started)));
        }
        if let Some(started) = vim_escape_started {
            timeout =
                timeout.min(PROMPT_ESCAPE_TIMEOUT.saturating_sub(now.duration_since(started)));
        }
        let server_data_buffered =
            frame_reader.frame_ready() || !reader.buffer().is_empty();
        let timeout = if server_data_buffered {
            0
        } else {
            timeout.as_millis().clamp(1, 100) as i32
        };
        let mut descriptors = [
            libc::pollfd {
                fd: stdin_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: server_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let ready =
            unsafe { libc::poll(descriptors.as_mut_ptr(), descriptors.len() as _, timeout) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }

        if descriptors[0].revents & libc::POLLIN != 0 {
            let length = input.read(&mut input_buffer)?;
            if length == 0 {
                crate::debug_log(format_args!("client terminal input closed session={name}"));
                let _ = write_frame(&mut writer, 3, &[]);
                break;
            }
            queued_input.extend(&input_buffer[..length]);
        }
        let server_revents = descriptors[1].revents;
        if server_revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
            || frame_reader.frame_ready()
            || !reader.buffer().is_empty()
        {
            let suspend_state_frames = input_sequence.state_revision.suspends_state_frames();
            if let Some((kind, bytes)) = frame_reader.read_available(&mut reader)? {
                match (kind, bytes) {
                    (
                        BUFFER_SNAPSHOT
                        | BUFFER_OUTPUT
                        | HISTORY_SNAPSHOT
                        | VIM_STATE
                        | VIM_CURSOR_STATE
                        | INITIAL_CHECKPOINT
                        | crate::server::ROW_CHECKPOINT
                        | crate::server::ROW_UPDATE
                        | crate::server::ROW_HISTORY_OBSERVED
                        | crate::server::VIM_CONTINUATION
                        | crate::server::VIM_MATCH_TABLE
                        | WINDOW_STATE,
                        _,
                    ) if suspend_state_frames => {}
                    (crate::server::ROW_HISTORY_RESPONSE, bytes) => {
                        renderer.apply_frame(crate::server::ROW_HISTORY_RESPONSE, &bytes)?;
                        renderer.draw(&mut output, last_size.0, last_size.1)?;
                        if let Some(request) = renderer.take_history_fetch_request() {
                            write_frame(
                                &mut writer,
                                crate::server::ROW_HISTORY_REQUEST,
                                &request,
                            )?;
                        }
                    }
                    (STATE_CHECKPOINT_START, bytes)
                        if state_revision_negotiated
                            && (bytes.is_empty()
                                || (checkpoint_request_ids_negotiated && bytes.len() == 8)) =>
                    {
                        pending_state_frames.clear();
                        pending_state_bytes = 0;
                        let suspend_prediction =
                            renderer.checkpoint_payload_requires_suspension(&bytes);
                        renderer.start_cursor_prediction_checkpoint_for_payload(&bytes);
                        if suspend_prediction {
                            renderer.clear_cursor_predictions();
                        }
                        state_checkpoint_pending = true;
                        row_render_pending |= initial_attach_supported;
                        input_sequence.state_revision.checkpoint_start();
                    }
                    (
                        kind @ (BUFFER_SNAPSHOT
                        | BUFFER_OUTPUT
                        | HISTORY_SNAPSHOT
                        | VIM_STATE
                        | VIM_CURSOR_STATE
                        | INITIAL_CHECKPOINT
                        | crate::server::ROW_CHECKPOINT
                        | crate::server::ROW_UPDATE
                        | crate::server::ROW_HISTORY_OBSERVED
                        | crate::server::VIM_CONTINUATION
                        | crate::server::VIM_MATCH_TABLE
                        | WINDOW_STATE),
                        bytes,
                    ) if (kind != crate::server::VIM_CONTINUATION
                        || vim_continuation_negotiated)
                        && (kind != crate::server::VIM_MATCH_TABLE
                            || response.continuation_version == Some(4))
                        && (!matches!(
                            kind,
                            crate::server::ROW_CHECKPOINT | crate::server::ROW_UPDATE
                        ) || initial_attach_negotiated) =>
                    {
                        if !stage_state_frame(
                            &mut renderer,
                            &mut pending_state_frames,
                            &mut pending_state_bytes,
                            state_revision_negotiated,
                            kind,
                            bytes,
                        )? {
                            let checkpoint_overflow = state_checkpoint_pending;
                            pending_state_frames.clear();
                            pending_state_bytes = 0;
                            renderer.clear_pending_row_frames();
                            renderer.reject_uncommitted_prediction_state();
                            if !checkpoint_overflow {
                                renderer.draw(&mut output, last_size.0, last_size.1)?;
                            }
                            if checkpoint_overflow {
                                return Err(io::Error::other(
                                    "authoritative checkpoint exceeds 128 MiB client staging limit",
                                ));
                            }
                            input_sequence.state_revision.reject_uncommitted_event();
                            state_checkpoint_pending = false;
                            request_state_resync(&mut writer, &mut renderer)?;
                        } else if state_revision_negotiated {
                            row_render_pending = true;
                        } else {
                            renderer.draw(&mut output, last_size.0, last_size.1)?;
                            input_decoder.authoritative_context_installed(
                                renderer.input_context(),
                                input_sequence.acknowledged,
                                renderer.input_context_scope(),
                            );
                        }
                    }
                    (YANK, bytes) => report_yank(&bytes, &mut output, last_size),
                    (INPUT_ACK, bytes) if state_revision_negotiated && bytes.len() == 16 => {
                        let sequence = u64::from_be_bytes(bytes[..8].try_into().unwrap());
                        let revision = u64::from_be_bytes(bytes[8..16].try_into().unwrap());
                        let fenced = if state_checkpoint_pending {
                            input_sequence.checkpoint_ack = Some((sequence, revision));
                            input_sequence.acknowledged = sequence.min(input_sequence.sent);
                            input_sequence.acknowledged_revision = Some(revision);
                            None
                        } else {
                            input_sequence.acknowledge(sequence, Some(revision))
                        };
                        let confirmed_context_sequence = reconcile_input_context(
                            &mut input_decoder,
                            &input_sequence,
                            renderer.input_context_scope(),
                            if state_checkpoint_pending {
                                input_sequence.fenced
                            } else {
                                input_sequence.acknowledged
                            },
                        );
                        if !state_checkpoint_pending {
                            input_decoder.authoritative_context_installed(
                                renderer.input_context(),
                                confirmed_context_sequence,
                                renderer.input_context_scope(),
                            );
                        }
                        let overlay_changed = if let Some((sequence, revision)) = fenced {
                            renderer.acknowledge_causal_cursor_prediction(sequence, revision)
                        } else if !input_sequence.causal {
                            renderer.acknowledge_cursor_prediction(
                                input_sequence.acknowledged,
                                input_sequence.acknowledged_revision.unwrap_or(0),
                            )
                        } else {
                            false
                        };
                        renderer.resolve_prediction_barrier_after_causal_state(
                            input_sequence.settled(),
                        );
                        if overlay_changed {
                            renderer.draw(&mut output, last_size.0, last_size.1)?;
                        }
                        if !state_checkpoint_pending && input_sequence.settled() {
                            if renderer.cursor_prediction_suspended() {
                                if renderer.take_prediction_resync_request() {
                                    request_state_resync(&mut writer, &mut renderer)?;
                                }
                            } else {
                                prediction_resync_after_checkpoint = false;
                                renderer.take_prediction_resync_request();
                            }
                        }
                    }
                    (crate::server::RESIZE_ACK, bytes)
                        if resize_ack_negotiated && bytes.len() == 8 =>
                    {
                        let sequence = u64::from_be_bytes(bytes[..8].try_into().unwrap());
                        if sequence == resize_sequence {
                            renderer.acknowledge_cursor_resize();
                            if renderer.take_prediction_resync_request() {
                                if state_checkpoint_pending {
                                    prediction_resync_after_checkpoint = true;
                                } else {
                                    request_state_resync(&mut writer, &mut renderer)?;
                                }
                            }
                        }
                    }
                    (INPUT_ACK, bytes) if !state_revision_negotiated && bytes.len() == 8 => {
                        let sequence = u64::from_be_bytes(bytes[..8].try_into().unwrap());
                        reconcile_legacy_input_ack(
                            &mut input_decoder,
                            &mut input_sequence,
                            sequence,
                            renderer.input_context(),
                            renderer.input_context_scope(),
                        );
                        renderer.clear_cursor_predictions();
                    }
                    (STATE_REVISION, bytes) if state_revision_negotiated && bytes.len() == 8 => {
                        if input_sequence
                            .state_revision
                            .receive(u64::from_be_bytes(bytes[..8].try_into().unwrap()))
                        {
                            if state_checkpoint_pending {
                                renderer.finish_cursor_prediction_checkpoint();
                            }
                            pending_state_frames.clear();
                            pending_state_bytes = 0;
                            state_checkpoint_pending = false;
                            input_sequence.state_revision.reject_uncommitted_event();
                            renderer.clear_cursor_predictions();
                            renderer.clear_pending_row_frames();
                            request_state_resync(&mut writer, &mut renderer)?;
                        }
                    }
                    (STATE_EVENT_END, bytes)
                        if state_revision_negotiated
                            && (bytes.len() == 8 || input_sequence.causal && bytes.len() == 16) =>
                    {
                        let revision = u64::from_be_bytes(bytes[..8].try_into().unwrap());
                        let tagged_sequence = (bytes.len() == 16)
                            .then(|| u64::from_be_bytes(bytes[8..16].try_into().unwrap()));
                        if renderer.validate_row_parts(&pending_state_frames).is_err()
                            || renderer.validate_match_frames(&pending_state_frames).is_err()
                        {
                            if state_checkpoint_pending && checkpoint_failed(&mut checkpoint_failures) {
                                return Err(io::Error::other(
                                    "repeated incomplete authoritative checkpoint",
                                ));
                            }
                            if state_checkpoint_pending {
                                renderer.finish_cursor_prediction_checkpoint();
                            }
                            pending_state_frames.clear();
                            pending_state_bytes = 0;
                            renderer.clear_cursor_predictions();
                            input_sequence.state_revision.reject_uncommitted_event();
                            state_checkpoint_pending = false;
                            request_state_resync(&mut writer, &mut renderer)?;
                        } else if state_checkpoint_pending {
                            // Keep the whole checkpoint staged until its end fence.
                        } else if !input_sequence.state_revision.matches_event(revision) {
                            pending_state_frames.clear();
                            pending_state_bytes = 0;
                            input_sequence.state_revision.reject_uncommitted_event();
                            renderer.clear_cursor_predictions();
                            request_state_resync(&mut writer, &mut renderer)?;
                        } else if input_sequence.state_revision.event_end(revision) {
                            input_sequence.state_revision.reject_uncommitted_event();
                            renderer.clear_cursor_predictions();
                            request_state_resync(&mut writer, &mut renderer)?;
                        } else {
                            if let Some(sequence) = tagged_sequence
                                && let Some((sequence, revision)) =
                                    input_sequence.tagged_event(sequence, revision)
                            {
                                renderer.record_cursor_prediction_ack(sequence, revision);
                            }
                            let changed = commit_state_frames(
                                &mut renderer,
                                &mut pending_state_frames,
                                &mut pending_state_bytes,
                            )?;
                            let confirmed_context_sequence = reconcile_input_context(
                                &mut input_decoder,
                                &input_sequence,
                                renderer.input_context_scope(),
                                input_sequence.acknowledged,
                            );
                            input_decoder.authoritative_context_installed(
                                renderer.input_context(),
                                confirmed_context_sequence,
                                renderer.input_context_scope(),
                            );
                            let prediction_changed =
                                renderer.commit_cursor_revision(revision, false);
                            renderer.resolve_prediction_barrier_after_causal_state(
                                input_sequence.settled(),
                            );
                            if input_sequence.settled() && renderer.take_prediction_resync_request() {
                                request_state_resync(&mut writer, &mut renderer)?;
                            }
                            if changed || prediction_changed || row_render_pending {
                                if rename_prompt
                                    .as_ref()
                                    .is_some_and(|prompt: &RenamePrompt| !renderer.has_buffer(prompt.buffer))
                                {
                                    rename_prompt = None;
                                    renderer.set_prompt(None);
                                }
                                renderer.draw(&mut output, last_size.0, last_size.1)?;
                                row_render_pending = false;
                            }
                        }
                    }
                    (STATE_CHECKPOINT_END, bytes)
                        if state_revision_negotiated && bytes.len() == 8 =>
                    {
                        let revision = u64::from_be_bytes(bytes[..8].try_into().unwrap());
                        if !state_checkpoint_pending {
                            // Ignore the end marker for a checkpoint already rejected at its event fence.
                        } else if !input_sequence.state_revision.matches_checkpoint(revision)
                            || renderer.validate_match_frames(&pending_state_frames).is_err()
                        {
                            if checkpoint_failed(&mut checkpoint_failures) {
                                return Err(io::Error::other(
                                    "repeated invalid authoritative checkpoint",
                                ));
                            }
                            renderer.finish_cursor_prediction_checkpoint();
                            pending_state_frames.clear();
                            pending_state_bytes = 0;
                            renderer.clear_cursor_predictions();
                            input_sequence.state_revision.reject_uncommitted_event();
                            state_checkpoint_pending = false;
                            request_state_resync(&mut writer, &mut renderer)?;
                        } else {
                            input_sequence.state_revision.checkpoint_end(revision);
                            if let Some((sequence, ack_revision)) =
                                input_sequence.checkpoint_ack.take()
                            {
                                if ack_revision <= revision {
                                    input_sequence.fenced = sequence.min(input_sequence.sent);
                                    input_sequence.fenced_revision = ack_revision;
                                    renderer.record_cursor_prediction_ack(
                                        input_sequence.fenced,
                                        ack_revision,
                                    );
                                } else {
                                    prediction_resync_after_checkpoint = true;
                                }
                            }
                            commit_state_frames(
                                &mut renderer,
                                &mut pending_state_frames,
                                &mut pending_state_bytes,
                            )?;
                            let confirmed_context_sequence = reconcile_input_context(
                                &mut input_decoder,
                                &input_sequence,
                                renderer.input_context_scope(),
                                input_sequence.acknowledged,
                            );
                            input_decoder.authoritative_context_installed(
                                renderer.input_context(),
                                confirmed_context_sequence,
                                renderer.input_context_scope(),
                            );
                            renderer.set_checkpoint_input_sequence_settled(
                                input_sequence.settled(),
                            );
                            let checkpoint_prediction_changed =
                                renderer.commit_cursor_revision(revision, true);
                            checkpoint_succeeded(&mut checkpoint_failures);
                            state_checkpoint_pending = false;
                            let resize_fallback =
                                std::mem::take(&mut resize_fallback_after_checkpoint);
                            let resync_requested = renderer.take_prediction_resync_request();
                            renderer.restart_history_fetch_after_checkpoint();
                            let retry_prediction_resync = resync_requested
                                || (prediction_resync_after_checkpoint
                                    && renderer.cursor_prediction_suspended());
                            if resize_fallback {
                                renderer.allow_ordered_resize_checkpoint_fallback();
                                request_state_resync(&mut writer, &mut renderer)?;
                            } else if retry_prediction_resync && input_sequence.settled() {
                                request_state_resync(&mut writer, &mut renderer)?;
                            } else if retry_prediction_resync {
                                prediction_resync_after_checkpoint = true;
                            } else if let Some(request) = renderer.take_history_fetch_request() {
                                write_frame(
                                    &mut writer,
                                    crate::server::ROW_HISTORY_REQUEST,
                                    &request,
                                )?;
                            }
                            if input_sequence.settled() {
                                prediction_resync_after_checkpoint = false;
                            }
                            if row_render_pending || checkpoint_prediction_changed {
                                renderer.draw(&mut output, last_size.0, last_size.1)?;
                                row_render_pending = false;
                            }
                            if rename_prompt
                                .as_ref()
                                .is_some_and(|prompt: &RenamePrompt| !renderer.has_buffer(prompt.buffer))
                            {
                                rename_prompt = None;
                                renderer.set_prompt(None);
                            }
                        }
                    }
                    (crate::server::ROW_ATTACH_ERROR, bytes) => {
                        return Err(io::Error::other(
                            String::from_utf8_lossy(&bytes).into_owned(),
                        ));
                    }
                    (CLOSE, _) => {
                        crate::debug_log(format_args!("client received close session={name}"));
                        break;
                    }
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid server frame",
                        ));
                    }
                }
            } else if frame_reader.is_eof() {
                crate::debug_log(format_args!(
                    "client server connection closed session={name}"
                ));
                break;
            }
        }
        if descriptors[1].revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
            crate::debug_log(format_args!(
                "client server poll closed session={name} revents={}",
                descriptors[1].revents
            ));
            break;
        }

        if last_resize_check.elapsed() >= Duration::from_millis(200) {
            last_resize_check = Instant::now();
            let size = terminal_size();
            if size != last_size {
                crate::debug_log(format_args!(
                    "client terminal resize session={name} size={}x{}",
                    size.0, size.1
                ));
                renderer.clear_cursor_predictions_until_revision();
                resize_sequence = resize_sequence.saturating_add(1);
                let mut payload = Vec::with_capacity(4);
                payload.extend_from_slice(&size.1.max(1).to_be_bytes());
                payload.extend_from_slice(&size.0.max(1).to_be_bytes());
                write_frame(&mut writer, RESIZE, &payload)?;
                if !resize_ack_negotiated {
                    if state_checkpoint_pending {
                        resize_fallback_after_checkpoint = true;
                    } else {
                        renderer.allow_ordered_resize_checkpoint_fallback();
                        request_state_resync(&mut writer, &mut renderer)?;
                    }
                }
                last_size = size;
                renderer.draw(&mut output, last_size.0, last_size.1)?;
            }
        }
    }
    Ok(())
}

fn ensure_resize_support(step: u8, supported: bool) -> io::Result<()> {
    if step != 5 && !supported {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "session server does not support per-client resize_step; set resize.step_percent to 5 to attach",
        ));
    }
    Ok(())
}

fn ensure_vim_protocol(supported: bool) -> io::Result<()> {
    if !supported {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "session server does not support the Vim protocol; exit this session and restart it with the current rmux before attaching",
        ));
    }
    Ok(())
}

fn ensure_input_ack_support(supported: bool) -> io::Result<()> {
    if !supported {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "session server does not support sequenced input acknowledgements; exit this session and restart it with the current rmux before attaching",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod input_ack_tests {
    use super::*;

    #[test]
    fn server_must_support_sequenced_input_acknowledgements() {
        let error = ensure_input_ack_support(false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(
            error
                .to_string()
                .contains("sequenced input acknowledgements")
        );
        ensure_input_ack_support(true).unwrap();
    }

    #[test]
    fn legacy_ack_releases_only_the_sequenced_focus_boundary() {
        let scope = Some((7, 1));
        let mut decoder = InputDecoder::default();
        decoder.begin_context_boundary();
        decoder.bind_context_boundary_sequence(2);
        let mut input = InputSequence {
            sent: 2,
            ..InputSequence::default()
        };

        reconcile_legacy_input_ack(
            &mut decoder,
            &mut input,
            1,
            crate::input::InputContext::Normal,
            scope,
        );
        assert_eq!(
            decoder.context_for_scope(crate::input::InputContext::Normal, scope),
            crate::input::InputContext::AppDisabled
        );
        reconcile_legacy_input_ack(
            &mut decoder,
            &mut input,
            2,
            crate::input::InputContext::Normal,
            scope,
        );
        assert_eq!(
            decoder.context_for_scope(crate::input::InputContext::Normal, scope),
            crate::input::InputContext::Normal
        );
    }

    #[test]
    fn legacy_search_ack_reconciles_origin_after_remote_exit() {
        let scope = Some((1, 1));
        let mut config = crate::config::Config::default();
        config
            .bindings
            .insert("vim_search_cancel".into(), "ctrl+q".into());
        let mut decoder = InputDecoder::configured(&config);
        assert!(
            decoder
                .feed_with_context(b"/", crate::input::InputContext::Normal)
                .iter()
                .any(|action| matches!(action, InputAction::ModeBytes(_, crate::input::InputContext::Search)))
        );
        decoder.record_context_transition(crate::input::InputContext::Search);
        decoder.bind_context_sequence(1, scope);
        decoder.authoritative_context_installed(crate::input::InputContext::Search, 0, scope);
        decoder.authoritative_context_installed(crate::input::InputContext::Insert, 0, scope);

        let mut input = InputSequence {
            sent: 1,
            ..InputSequence::default()
        };
        reconcile_legacy_input_ack(
            &mut decoder,
            &mut input,
            1,
            crate::input::InputContext::Insert,
            scope,
        );
        assert_eq!(
            decoder.feed_with_context(b"\x11", crate::input::InputContext::Search),
            vec![InputAction::ModeCommand(
                crate::input::InputCommand {
                    kind: crate::server::VIM_KEY,
                    payload: b"\x1b",
                },
                crate::input::InputContext::Unknown,
            )]
        );
    }

    #[test]
    fn successful_checkpoint_resets_consecutive_failure_limit() {
        let mut failures = 0;
        assert!(!checkpoint_failed(&mut failures));
        checkpoint_succeeded(&mut failures);
        assert!(!checkpoint_failed(&mut failures));
    }

    #[test]
    fn sequenced_utf8_input_is_forwarded_once_with_unchanged_bytes() {
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        let mut input = InputSequence::default();
        let mut renderer = Renderer::default();
        renderer.toggle_cursor_prediction();
        let mut output = Vec::new();
        send_vim_key(
            &mut client,
            &mut input,
            &mut renderer,
            &mut output,
            (80, 24),
            "雪".as_bytes(),
        )
        .unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();

        let mut expected = 1u64.to_be_bytes().to_vec();
        expected.extend_from_slice("雪".as_bytes());
        assert_eq!(
            crate::server::read_frame(&mut peer).unwrap(),
            Some((VIM_KEY_SYNC, expected))
        );
        assert_eq!(crate::server::read_frame(&mut peer).unwrap(), None);
        assert_eq!(input.sent, 1);
    }
    #[test]
    fn visual_yank_keys_are_sent_once_and_wait_for_server_confirmation() {
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        let mut input = InputSequence::default();
        let mut renderer = Renderer::default();
        renderer.toggle_cursor_prediction();
        let mut output = Vec::new();

        send_vim_key(&mut client, &mut input, &mut renderer, &mut output, (80, 24), b"v")
            .unwrap();
        send_vim_key(&mut client, &mut input, &mut renderer, &mut output, (80, 24), b"y")
            .unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();

        for (sequence, key) in [(1u64, b"v".as_slice()), (2, b"y".as_slice())] {
            let mut expected = sequence.to_be_bytes().to_vec();
            expected.extend_from_slice(key);
            assert_eq!(
                crate::server::read_frame(&mut peer).unwrap(),
                Some((VIM_KEY_SYNC, expected))
            );
        }
        assert_eq!(crate::server::read_frame(&mut peer).unwrap(), None);
        assert_eq!(input.sent, 2);
    }

    #[test]
    fn pending_local_input_defers_operator_snapshot_sync_until_acknowledged() {
        let mut input = InputSequence {
            sent: 2,
            acknowledged: 0,
            acknowledged_revision: None,
            ..InputSequence::default()
        };
        assert!(!input.settled());
        input.acknowledge(1, None);
        assert!(!input.settled());
        input.acknowledge(2, None);
        assert!(input.settled());
        input.acknowledge(9, None);
        assert!(input.settled());
    }

    #[test]
    fn input_ack_requires_its_revision_and_gap_recovery_boundary() {
        let mut input = InputSequence {
            sent: 1,
            acknowledged: 0,
            acknowledged_revision: None,
            state_revision: StateRevision {
                enabled: true,
                ..StateRevision::default()
            },
            ..InputSequence::default()
        };
        input.acknowledge(1, Some(4));
        input.state_revision.receive(2);
        assert!(!input.settled());
        input.state_revision.event_end(2);
        assert!(!input.settled());
        input.state_revision.checkpoint_end(2);
        input.state_revision.receive(4);
        input.state_revision.checkpoint_end(4);
        assert!(input.settled());
    }
    #[test]
    fn causal_fence_joins_exact_ack_and_tagged_event_in_order() {
        let mut input = InputSequence {
            sent: 2,
            causal: true,
            ..InputSequence::default()
        };
        assert_eq!(input.acknowledge(1, Some(5)), None);
        assert_eq!(input.tagged_event(2, 6), None);
        assert_eq!(input.tagged_event(1, 5), Some((1, 5)));
        assert_eq!(input.acknowledge(2, Some(6)), Some((2, 6)));
        assert_eq!(input.fenced, 2);

        let mut unrelated = InputSequence {
            sent: 1,
            causal: true,
            ..InputSequence::default()
        };
        assert_eq!(unrelated.acknowledge(1, Some(8)), None);
        assert_eq!(unrelated.tagged_event(0, 8), None);
        assert_eq!(unrelated.fenced, 0);
    }


    #[test]
    fn multi_frame_transaction_installs_only_its_end_boundary() {
        let mut revision = StateRevision {
            enabled: true,
            initial_ready: true,
            installed: 5,
            ..StateRevision::default()
        };
        assert!(!revision.receive(6));
        assert!(!revision.receive(6));
        assert_eq!(revision.installed, 5);
        assert!(!revision.event_end(6));
        assert_eq!(revision.installed, 6);
        assert!(revision.receive(8));
        assert!(revision.gap);
    }

    #[test]
    fn unsettled_state_without_ack_stays_blocked_until_recovery_checkpoint() {
        let mut input = InputSequence {
            state_revision: StateRevision {
                enabled: true,
                initial_ready: true,
                installed: 5,
                ..StateRevision::default()
            },
            ..InputSequence::default()
        };
        assert!(input.settled());
        assert!(input.state_revision.receive(7));
        assert!(!input.settled());
        assert!(input.state_revision.suspends_state_frames());
        input.state_revision.checkpoint_start();
        assert!(!input.state_revision.suspends_state_frames());
        assert!(!input.settled());
        input.state_revision.checkpoint_end(7);
        assert!(input.settled());
    }

    #[test]
    fn checkpoint_start_invalidates_an_installed_readiness_base() {
        let mut input = InputSequence {
            state_revision: StateRevision {
                enabled: true,
                initial_ready: true,
                installed: 9,
                ..StateRevision::default()
            },
            ..InputSequence::default()
        };
        assert!(input.settled());
        input.state_revision.checkpoint_start();
        assert!(!input.settled());
        input.state_revision.checkpoint_end(9);
        assert!(input.settled());
    }

    #[test]
    fn queued_state_keeps_input_context_and_installed_revision_committed() {
        let mut renderer = Renderer::default();
        renderer.set_layout(crate::layout::LayoutSnapshot {
            tree: crate::layout::WindowNode::Window { id: 1, buffer: 1 },
            focused_window: 1,
            active_buffer: Some(1),
            buffers: vec![1],
            buffer_names: std::collections::HashMap::new(),
        });
        let view = serde_json::json!({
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
        let mut frames = Vec::new();
        let mut total_bytes = 0;
        assert!(
            stage_state_frame(
                &mut renderer,
                &mut frames,
                &mut total_bytes,
                true,
                VIM_STATE,
                serde_json::to_vec(&view).unwrap(),
            )
            .unwrap()
        );
        assert_eq!(renderer.input_context(), crate::input::InputContext::AppDisabled);

        let mut revision = StateRevision {
            enabled: true,
            initial_ready: true,
            installed: 5,
            ..StateRevision::default()
        };
        assert!(!revision.receive(6));
        assert_eq!(revision.installed, 5);
        assert!(revision.matches_event(6));
        commit_state_frames(&mut renderer, &mut frames, &mut total_bytes).unwrap();
        assert_eq!(renderer.input_context(), crate::input::InputContext::Normal);
        assert!(!revision.event_end(6));
        assert_eq!(revision.installed, 6);

        assert!(!revision.receive(7));
        revision.reject_uncommitted_event();
        assert_eq!(revision.installed, 6);
        assert!(!revision.is_installed(7));
    }

    #[test]
    fn state_event_queue_rejects_frames_over_its_bound() {
        let mut frames = Vec::new();
        let mut total_bytes = MAX_PENDING_STATE_BYTES;
        assert!(!queue_state_frame(
            &mut frames,
            &mut total_bytes,
            VIM_STATE,
            vec![0],
        ));
        assert!(frames.is_empty());
        assert_eq!(total_bytes, MAX_PENDING_STATE_BYTES);
    }

    #[test]
    fn state_event_queue_bounds_zero_length_frames() {
        let mut frames = Vec::new();
        let mut total_bytes = 0;
        for _ in 0..MAX_PENDING_STATE_FRAMES {
            assert!(queue_state_frame(
                &mut frames,
                &mut total_bytes,
                VIM_STATE,
                Vec::new(),
            ));
        }
        assert_eq!(frames.len(), MAX_PENDING_STATE_FRAMES);
        assert!(!queue_state_frame(
            &mut frames,
            &mut total_bytes,
            VIM_STATE,
            Vec::new(),
        ));
        assert_eq!(frames.len(), MAX_PENDING_STATE_FRAMES);
        assert_eq!(total_bytes, 0);
    }
    #[test]
    fn continuation_frame_is_staged_until_revision_commit() {
        let mut renderer = Renderer::default();
        let mut frames = Vec::new();
        let mut total_bytes = 0;
        assert!(
            stage_state_frame(
                &mut renderer,
                &mut frames,
                &mut total_bytes,
                true,
                crate::server::VIM_CONTINUATION,
                vec![],
            )
            .unwrap()
        );
        assert_eq!(
            frames,
            vec![(crate::server::VIM_CONTINUATION, Vec::new())]
        );
        assert_eq!(total_bytes, 0);
        assert_eq!(
            commit_state_frames(&mut renderer, &mut frames, &mut total_bytes)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(frames.is_empty());
    }
}

fn ends_with_unpaired_escape(bytes: &[u8], previous_pending: bool) -> bool {
    let trailing = bytes.iter().rev().take_while(|&&byte| byte == 0x1b).count();
    let previous = if previous_pending && bytes.iter().all(|&byte| byte == 0x1b) {
        1
    } else {
        0
    };
    (trailing + previous) % 2 == 1
}

fn request_state_resync(server: &mut UnixStream, renderer: &mut Renderer) -> io::Result<()> {
    if renderer.checkpoint_request_outstanding() {
        return Ok(());
    }
    let payload = renderer.checkpoint_request_payload();
    write_frame(server, STATE_RESYNC, &payload)?;
    renderer.arm_prediction_checkpoint();
    Ok(())
}
fn predict_cursor_input(
    server: &mut UnixStream,
    renderer: &mut Renderer,
    output: &mut impl io::Write,
    size: (u16, u16),
    bytes: &[u8],
    sequence: u64,
) -> io::Result<()> {
    let changed = renderer.predict_cursor_bytes(bytes, sequence);
    if changed {
        renderer.draw(output, size.0, size.1)?;
    }
    if renderer.take_prediction_resync_request() {
        request_state_resync(server, renderer)?;
    }
    if let Some(payload) = renderer.take_history_fetch_request() {
        write_frame(server, crate::server::ROW_HISTORY_REQUEST, &payload)?;
    }
    Ok(())
}
fn predict_vim_flush(
    server: &mut UnixStream,
    renderer: &mut Renderer,
    output: &mut impl io::Write,
    size: (u16, u16),
    sequence: u64,
) -> io::Result<()> {
    let changed = renderer.predict_flush_pending(sequence);
    if changed {
        renderer.draw(output, size.0, size.1)?;
    }
    if renderer.take_prediction_resync_request() {
        request_state_resync(server, renderer)?;
    }
    if let Some(payload) = renderer.take_history_fetch_request() {
        write_frame(server, crate::server::ROW_HISTORY_REQUEST, &payload)?;
    }
    Ok(())
}

fn send_input(
    server: &mut UnixStream,
    decoder: &mut InputDecoder,
    renderer: &mut Renderer,
    rename_prompt: &mut Option<RenamePrompt>,
    output: &mut impl io::Write,
    size: (u16, u16),
    input_sequence: &mut InputSequence,
    bytes: &[u8],
) -> io::Result<()> {
    if rename_prompt.is_some() {
        return handle_prompt_input(
            server,
            decoder,
            renderer,
            rename_prompt,
            output,
            size,
            input_sequence,
            bytes,
        );
    }
    if input_sequence.settled() {
        if let Some((operator_pending, count_started)) = renderer.take_operator_pending() {
            decoder.sync_operator(operator_pending.as_deref(), count_started);
        }
    }
    let context = decoder.context_for_scope(
        renderer.input_context(),
        renderer.input_context_scope(),
    );
    if !decoder.should_decode_with_context(bytes, context) {
        return if matches!(
            context,
            crate::input::InputContext::Normal
                | crate::input::InputContext::Visual
                | crate::input::InputContext::Search
        ) {
            let sequence = input_sequence.send(server, INPUT_SYNC, bytes)?;
            decoder.observe_passthrough_context(context, bytes);
            decoder.bind_context_sequence(sequence, renderer.input_context_scope());
            if context == crate::input::InputContext::Normal && is_downward_scroll(bytes) {
                input_sequence.scroll_fence = Some(sequence);
            }
            predict_cursor_input(server, renderer, output, size, bytes, sequence)
        } else {
            write_frame(server, INPUT, bytes)
        };
    }
    let actions = decoder.feed_with_context(bytes, context);
    for action in actions {
        handle_input_action(
            server,
            decoder,
            renderer,
            rename_prompt,
            output,
            size,
            input_sequence,
            action,
        )?;
    }
    Ok(())
}

fn send_vim_key(
    server: &mut UnixStream,
    input_sequence: &mut InputSequence,
    renderer: &mut Renderer,
    output: &mut impl io::Write,
    size: (u16, u16),
    bytes: &[u8],
)-> io::Result<u64> {
    let wheel_payload = if matches!(bytes, crate::vim::WHEEL_UP | crate::vim::WHEEL_DOWN) {
        Some([bytes, &renderer.mouse_scroll_rows().to_be_bytes()].concat())
    } else {
        None
    };
    let bytes = wheel_payload.as_deref().unwrap_or(bytes);
    let sequence = input_sequence.send(server, VIM_KEY_SYNC, bytes)?;
    predict_cursor_input(server, renderer, output, size, bytes, sequence)?;
    Ok(sequence)
}

fn is_downward_scroll(bytes: &[u8]) -> bool {
    matches!(bytes, b"J" | b"\x04" | b"\x1b[6~" | b"\x1bf")
        || bytes.starts_with(crate::vim::WHEEL_DOWN)
}

fn command_changes_cursor_context(kind: u8) -> bool {
    matches!(
        kind,
        crate::server::NEW_BUFFER
            | crate::server::CLOSE_BUFFER
            | crate::server::PREVIOUS_BUFFER
            | crate::server::NEXT_BUFFER
            | crate::server::SPLIT_VERTICAL
            | crate::server::SPLIT_HORIZONTAL
            | crate::server::CLOSE_WINDOW
            | crate::server::FOCUS_WINDOW
            | crate::server::MOVE_WINDOW
            | crate::server::REORDER_BUFFER_LEFT
            | crate::server::REORDER_BUFFER_RIGHT
            | crate::server::EQUALIZE_WINDOWS
            | crate::server::RESIZE_WINDOW
    )
}

fn command_changes_input_scope(kind: u8) -> bool {
    matches!(
        kind,
        crate::server::NEW_BUFFER
            | crate::server::CLOSE_BUFFER
            | crate::server::PREVIOUS_BUFFER
            | crate::server::NEXT_BUFFER
            | crate::server::SPLIT_VERTICAL
            | crate::server::SPLIT_HORIZONTAL
            | crate::server::CLOSE_WINDOW
            | crate::server::FOCUS_WINDOW
            | crate::server::MOVE_WINDOW
            | crate::server::REORDER_BUFFER_LEFT
            | crate::server::REORDER_BUFFER_RIGHT
    )
}

fn command_requires_causal_fence(kind: u8) -> bool {
    command_changes_input_scope(kind)
        || matches!(
            kind,
            crate::server::RESIZE_WINDOW | crate::server::EQUALIZE_WINDOWS
        )
}

fn handle_input_action(
    server: &mut UnixStream,
    decoder: &mut InputDecoder,
    renderer: &mut Renderer,
    rename_prompt: &mut Option<RenamePrompt>,
    output: &mut impl io::Write,
    size: (u16, u16),
    input_sequence: &mut InputSequence,
    action: InputAction,
) -> io::Result<()> {
    if rename_prompt.is_some() {
        return match action {
            InputAction::Bytes(bytes) | InputAction::ModeBytes(bytes, _) => handle_prompt_input(
                server,
                decoder,
                renderer,
                rename_prompt,
                output,
                size,
                input_sequence,
                &bytes,
            ),
            InputAction::Command(_) | InputAction::ModeCommand(_, _) => Ok(()),
        };
    }
    let normal = decoder.context_for_scope(
        renderer.input_context(),
        renderer.input_context_scope(),
    ) == crate::input::InputContext::Normal;
    let downward = normal
        && match &action {
            InputAction::Bytes(bytes) | InputAction::ModeBytes(bytes, _) => is_downward_scroll(bytes),
            InputAction::Command(command) | InputAction::ModeCommand(command, _) => {
                command.kind == VIM_KEY && is_downward_scroll(command.payload)
            }
        };
    let previous_sequence = input_sequence.sent;
    let result = match action {
        InputAction::ModeBytes(bytes, context) => {
            let sequence = input_sequence.send(server, INPUT_SYNC, &bytes)?;
            decoder.record_context_transition(context);
            decoder.bind_context_sequence(sequence, renderer.input_context_scope());
            predict_cursor_input(server, renderer, output, size, &bytes, sequence)
        }
        InputAction::Bytes(bytes) => {
            let context = decoder.context_for_scope(
                renderer.input_context(),
                renderer.input_context_scope(),
            );
            if matches!(
                context,
                crate::input::InputContext::Normal
                    | crate::input::InputContext::Visual
                    | crate::input::InputContext::Search
            ) {
                let sequence = input_sequence.send(server, INPUT_SYNC, &bytes)?;
                decoder.bind_context_sequence(sequence, renderer.input_context_scope());
                predict_cursor_input(server, renderer, output, size, &bytes, sequence)
            } else {
                write_frame(server, INPUT, &bytes)
            }
        }
        InputAction::Command(command)
            if command.kind == crate::input::TOGGLE_CURSOR_PREDICTION =>
        {
            renderer.toggle_cursor_prediction_with_settled_input(input_sequence.settled());
            if input_sequence.settled() && renderer.take_prediction_resync_request() {
                request_state_resync(server, renderer)?;
            }
            renderer.draw(output, size.0, size.1)
        }
        InputAction::Command(command)
            if command.kind == RENAME_BUFFER && command.payload.is_empty() =>
        {
            if let Some((buffer, name)) = renderer.active_buffer() {
                decoder.reset();
                let prompt = RenamePrompt::new(buffer, name);
                renderer.set_prompt(Some(prompt.display()));
                *rename_prompt = Some(prompt);
                renderer.draw(output, size.0, size.1)?;
            }
            Ok(())
        }
        InputAction::ModeCommand(command, context) => {
            let key_sequence =
                send_vim_key(server, input_sequence, renderer, output, size, command.payload)?;
            decoder.record_context_transition(context);
            let sequence = if command.payload == b"\x1b" {
                let sequence = input_sequence.send(server, VIM_FLUSH_SYNC, &[])?;
                predict_vim_flush(server, renderer, output, size, sequence)?;
                sequence
            } else {
                key_sequence
            };
            decoder.bind_context_sequence(sequence, renderer.input_context_scope());
            Ok(())
        }
        InputAction::Command(command) if command.kind == VIM_KEY => {
            let key_sequence =
                send_vim_key(server, input_sequence, renderer, output, size, command.payload)?;
            decoder.bind_context_sequence(key_sequence, renderer.input_context_scope());
            if command.payload == b"\x1b" {
                let sequence = input_sequence.send(server, VIM_FLUSH_SYNC, &[])?;
                predict_vim_flush(server, renderer, output, size, sequence)?;
            }
            Ok(())
        }
        InputAction::Command(command) => {
            let context_change = command_changes_cursor_context(command.kind)
                && renderer.suspend_cursor_prediction_for_context_change();
            let scope_boundary = command_changes_input_scope(command.kind);
            let causal_fence = command_requires_causal_fence(command.kind);
            if scope_boundary {
                decoder.begin_context_boundary();
            }
            write_frame(server, command.kind, command.payload)?;
            if causal_fence {
                let sequence = input_sequence.send(server, INPUT_SYNC, &[])?;
                if scope_boundary {
                    decoder.bind_context_boundary_sequence(sequence);
                }
            }
            if context_change {
                renderer.draw(output, size.0, size.1)?;
                if renderer.take_prediction_resync_request() {
                    request_state_resync(server, renderer)?;
                }
            }
            Ok(())
        }
    };
    if downward && input_sequence.sent > previous_sequence {
        input_sequence.scroll_fence = Some(input_sequence.sent);
    }
    result
}
#[cfg(test)]
mod handshake_tests {
    use super::*;
    use crate::runtime::read_response;
    use std::io::Write;

    #[test]
    fn refuses_servers_without_vim_protocol_support() {
        let error = ensure_vim_protocol(false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(
            error
                .to_string()
                .contains("exit this session and restart it")
        );
    }

    #[test]
    fn accepts_servers_with_vim_protocol_support() {
        ensure_vim_protocol(true).unwrap();
    }

    #[test]
    fn handshake_wait_has_an_overall_deadline() {
        let (mut reader, _writer) = UnixStream::pair().unwrap();
        reader
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        let started = Instant::now();
        let error = read_response_cancellable(&mut reader, || false, Duration::from_millis(35))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() >= Duration::from_millis(35));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn response_and_initial_frame_in_one_write_are_both_read() {
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        let mut payload = b"{\"ok\":true,\"name\":\"test\",\"supports_resize_step\":true,\"supports_input_ack\":true}\n".to_vec();
        payload.extend_from_slice(&[BUFFER_SNAPSHOT, 0, 0, 0, 12]);
        payload.extend_from_slice(&1u64.to_be_bytes());
        payload.extend_from_slice(&24u16.to_be_bytes());
        payload.extend_from_slice(&80u16.to_be_bytes());
        sender.write_all(&payload).unwrap();
        drop(sender);

        let mut reader = std::io::BufReader::new(receiver);
        let response = read_response(&mut reader).unwrap();
        assert!(response.ok);
        let (kind, frame) = read_frame(&mut reader).unwrap().unwrap();
        assert_eq!(kind, BUFFER_SNAPSHOT);
        assert_eq!(&frame[..8], &1u64.to_be_bytes());
        assert_eq!(&frame[8..10], &24u16.to_be_bytes());
        assert_eq!(&frame[10..12], &80u16.to_be_bytes());
        assert!(read_frame(&mut reader).unwrap().is_none());
    }
    #[test]
    fn focus_command_suspends_prediction_and_sends_empty_input_fence() {
        let mut renderer = Renderer::default();
        renderer.set_cursor_prediction_ready(true);
        let mut decoder = InputDecoder::default();
        let mut prompt = None;
        let mut input_sequence = InputSequence::default();
        let mut output = Vec::new();
        let (mut client, mut peer) = UnixStream::pair().unwrap();

        handle_input_action(
            &mut client,
            &mut decoder,
            &mut renderer,
            &mut prompt,
            &mut output,
            (20, 3),
            &mut input_sequence,
            InputAction::Command(crate::input::InputCommand {
                kind: crate::server::FOCUS_WINDOW,
                payload: b"h",
            }),
        )
        .unwrap();

        assert_eq!(
            crate::server::read_frame(&mut peer).unwrap(),
            Some((crate::server::FOCUS_WINDOW, b"h".to_vec()))
        );
        let (kind, payload) = crate::server::read_frame(&mut peer).unwrap().unwrap();
        assert_eq!(kind, INPUT_SYNC);
        assert_eq!(payload, 1u64.to_be_bytes());
        assert!(renderer.cursor_prediction_suspended());
    }

    #[test]
    fn geometry_commands_fence_after_pending_input_and_wait_for_their_state_event() {
        for (kind, command_payload) in [
            (crate::server::RESIZE_WINDOW, b"h".as_slice()),
            (crate::server::EQUALIZE_WINDOWS, b"".as_slice()),
        ] {
            let mut renderer = Renderer::default();
            let mut decoder = InputDecoder::default();
            let mut prompt = None;
            let mut input_sequence = InputSequence {
                causal: true,
                ..InputSequence::default()
            };
            let mut output = Vec::new();
            let (mut client, mut peer) = UnixStream::pair().unwrap();

            input_sequence
                .send(&mut client, INPUT_SYNC, b"prior")
                .unwrap();
            handle_input_action(
                &mut client,
                &mut decoder,
                &mut renderer,
                &mut prompt,
                &mut output,
                (20, 3),
                &mut input_sequence,
                InputAction::Command(crate::input::InputCommand {
                    kind,
                    payload: command_payload,
                }),
            )
            .unwrap();

            let mut prior_payload = 1u64.to_be_bytes().to_vec();
            prior_payload.extend_from_slice(b"prior");
            assert_eq!(
                crate::server::read_frame(&mut peer).unwrap(),
                Some((INPUT_SYNC, prior_payload))
            );
            assert_eq!(
                crate::server::read_frame(&mut peer).unwrap(),
                Some((kind, command_payload.to_vec()))
            );
            assert_eq!(
                crate::server::read_frame(&mut peer).unwrap(),
                Some((INPUT_SYNC, 2u64.to_be_bytes().to_vec()))
            );
            assert!(!input_sequence.settled());

            assert_eq!(input_sequence.acknowledge(1, Some(1)), None);
            assert_eq!(input_sequence.tagged_event(1, 1), Some((1, 1)));
            assert!(!input_sequence.settled());

            assert_eq!(input_sequence.tagged_event(2, 2), None);
            assert!(!input_sequence.settled());
            assert_eq!(input_sequence.acknowledge(2, Some(2)), Some((2, 2)));
            assert!(input_sequence.settled());
        }
    }

    #[test]
    fn stale_checkpoint_does_not_supersede_outstanding_resync() {
        let mut renderer = Renderer::default();
        renderer.set_checkpoint_request_ids_supported(true);
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        let first_request = renderer.checkpoint_request_payload();
        renderer.arm_prediction_checkpoint();
        write_frame(&mut client, STATE_RESYNC, &first_request).unwrap();
        assert_eq!(
            crate::server::read_frame(&mut peer).unwrap(),
            Some((STATE_RESYNC, first_request.clone()))
        );

        request_state_resync(&mut client, &mut renderer).unwrap();
        peer.set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        assert!(matches!(
            crate::server::read_frame(&mut peer),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                )
        ));
        assert!(renderer.checkpoint_request_outstanding());
    }

}

fn handle_prompt_input(
    server: &mut UnixStream,
    decoder: &mut InputDecoder,
    renderer: &mut Renderer,
    rename_prompt: &mut Option<RenamePrompt>,
    output: &mut impl io::Write,
    size: (u16, u16),
    input_sequence: &mut InputSequence,
    bytes: &[u8],
) -> io::Result<()> {
    let Some(prompt) = rename_prompt.as_mut() else {
        return send_input(
            server,
            decoder,
            renderer,
            rename_prompt,
            output,
            size,
            input_sequence,
            bytes,
        );
    };
    let (result, consumed) = prompt.feed(bytes);
    match result {
        PromptResult::Editing => {
            renderer.set_prompt(Some(prompt.display()));
            renderer.draw(output, size.0, size.1)?;
        }
        PromptResult::Commit => {
            let buffer = prompt.buffer;
            let name = prompt.name.as_bytes().to_vec();
            decoder.reset();
            *rename_prompt = None;
            renderer.set_prompt(None);
            let mut payload = Vec::with_capacity(8 + name.len());
            payload.extend_from_slice(&buffer.to_be_bytes());
            payload.extend_from_slice(&name);
            write_frame(server, RENAME_BUFFER, &payload)?;
            renderer.draw(output, size.0, size.1)?;
            if consumed < bytes.len() {
                send_input(
                    server,
                    decoder,
                    renderer,
                    rename_prompt,
                    output,
                    size,
                    input_sequence,
                    &bytes[consumed..],
                )?;
            }
        }
        PromptResult::Cancel => {
            decoder.reset();
            *rename_prompt = None;
            renderer.set_prompt(None);
            renderer.draw(output, size.0, size.1)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{LayoutSnapshot, WindowNode};

    #[test]
    fn incremental_frame_reader_handles_would_block_between_fragments() {
        use std::io::Write;

        let (mut writer, reader) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut reader = std::io::BufReader::new(reader);
        let mut frames = IncrementalFrameReader::default();

        assert_eq!(frames.read_available(&mut reader).unwrap(), None);
        writer.write_all(&[41, 0, 0]).unwrap();
        assert_eq!(frames.read_available(&mut reader).unwrap(), None);
        assert_eq!(frames.read_available(&mut reader).unwrap(), None);
        writer.write_all(&[0, 3, b'a']).unwrap();
        assert_eq!(frames.read_available(&mut reader).unwrap(), None);
        writer.write_all(b"bc").unwrap();
        assert_eq!(frames.read_available(&mut reader).unwrap(), None);
        assert_eq!(
            frames.read_available(&mut reader).unwrap(),
            Some((41, b"abc".to_vec()))
        );
    }

    #[test]
    fn incremental_frame_reader_preserves_coalesced_frames_and_zero_payloads() {
        let bytes = [41, 0, 0, 0, 1, b'a', 42, 0, 0, 0, 0];
        let mut reader = std::io::Cursor::new(bytes);
        let mut frames = IncrementalFrameReader::default();
        let first = loop {
            if let Some(frame) = frames.read_available(&mut reader).unwrap() {
                break frame;
            }
        };
        assert_eq!(first, (41, b"a".to_vec()));
        assert_eq!(frames.read_available(&mut reader).unwrap(), Some((42, Vec::new())));
    }

    #[test]
    fn incremental_frame_reader_enforces_the_frame_size_limit() {
        let mut payload = vec![b'x'; CLIENT_MAX_FRAME_SIZE];
        let mut bytes = Vec::with_capacity(5 + payload.len());
        bytes.extend_from_slice(&[41, 0, 0x10, 0, 0]);
        bytes.append(&mut payload);
        let mut reader = std::io::Cursor::new(bytes);
        let mut frames = IncrementalFrameReader::default();
        let frame = loop {
            if let Some(frame) = frames.read_available(&mut reader).unwrap() {
                break frame;
            }
        };
        assert_eq!(frame.0, 41);
        assert_eq!(frame.1.len(), CLIENT_MAX_FRAME_SIZE);

        let mut reader = std::io::Cursor::new([41, 0, 0x10, 0, 1]);
        let error = IncrementalFrameReader::default()
            .read_available(&mut reader)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn incremental_frame_reader_distinguishes_truncated_headers_and_payloads() {
        let mut reader = std::io::Cursor::new([41, 0, 0]);
        let mut frames = IncrementalFrameReader::default();
        assert_eq!(frames.read_available(&mut reader).unwrap(), None);
        assert_eq!(frames.read_available(&mut reader).unwrap(), None);
        assert!(frames.is_eof());

        let mut reader = std::io::Cursor::new([41, 0, 0, 0, 3, b'a']);
        let mut frames = IncrementalFrameReader::default();
        assert_eq!(frames.read_available(&mut reader).unwrap(), None);
        assert_eq!(frames.read_available(&mut reader).unwrap(), None);
        let error = frames.read_available(&mut reader).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    fn renderer_with_buffer() -> Renderer {
        let mut renderer = Renderer::default();
        renderer.set_layout(LayoutSnapshot {
            tree: WindowNode::Window { id: 1, buffer: 7 },
            focused_window: 1,
            active_buffer: Some(7),
            buffers: vec![7],
            buffer_names: std::collections::HashMap::from([(7, "7".into())]),
        });
        renderer
    }

    #[test]
    fn escape_mode_transition_waits_for_the_vim_flush_sequence() {
        let mut renderer = renderer_with_buffer();
        let scope = renderer.input_context_scope();
        let mut decoder = InputDecoder::default();
        let mut prompt = None;
        let mut input_sequence = InputSequence::default();
        let mut output = Vec::new();
        let (mut client, mut peer) = UnixStream::pair().unwrap();

        handle_input_action(
            &mut client,
            &mut decoder,
            &mut renderer,
            &mut prompt,
            &mut output,
            (20, 3),
            &mut input_sequence,
            InputAction::ModeCommand(
                crate::input::InputCommand {
                    kind: VIM_KEY,
                    payload: b"\x1b",
                },
                crate::input::InputContext::Insert,
            ),
        )
        .unwrap();

        let (kind, key_payload) = crate::server::read_frame(&mut peer).unwrap().unwrap();
        assert_eq!(kind, crate::server::VIM_KEY_SYNC);
        let key_sequence = u64::from_be_bytes(key_payload[..8].try_into().unwrap());
        let (kind, flush_payload) = crate::server::read_frame(&mut peer).unwrap().unwrap();
        assert_eq!(kind, crate::server::VIM_FLUSH_SYNC);
        let flush_sequence = u64::from_be_bytes(flush_payload[..8].try_into().unwrap());
        assert!(flush_sequence > key_sequence);
        assert_eq!(
            decoder.context_for_scope(crate::input::InputContext::Normal, scope),
            crate::input::InputContext::Insert
        );
        decoder.confirm_context_sequence(key_sequence);
        assert_eq!(
            decoder.context_for_scope(crate::input::InputContext::Normal, scope),
            crate::input::InputContext::Insert
        );
        decoder.confirm_context_sequence(flush_sequence);
        assert_eq!(
            decoder.context_for_scope(crate::input::InputContext::Normal, scope),
            crate::input::InputContext::Normal
        );
    }


    #[test]
    fn focus_boundary_waits_for_its_empty_input_fence() {
        let mut renderer = renderer_with_buffer();
        let scope = renderer.input_context_scope();
        let mut decoder = InputDecoder::default();
        let mut prompt = None;
        let mut input_sequence = InputSequence::default();
        let mut output = Vec::new();
        let (mut client, mut peer) = UnixStream::pair().unwrap();

        handle_input_action(
            &mut client,
            &mut decoder,
            &mut renderer,
            &mut prompt,
            &mut output,
            (20, 3),
            &mut input_sequence,
            InputAction::Command(crate::input::InputCommand {
                kind: crate::server::NEXT_BUFFER,
                payload: b"",
            }),
        )
        .unwrap();

        assert_eq!(
            crate::server::read_frame(&mut peer).unwrap().unwrap(),
            (crate::server::NEXT_BUFFER, b"".to_vec())
        );
        let (kind, payload) = crate::server::read_frame(&mut peer).unwrap().unwrap();
        assert_eq!(kind, INPUT_SYNC);
        assert_eq!(payload.len(), 8);
        let fence_sequence = u64::from_be_bytes(payload.try_into().unwrap());
        assert_eq!(
            decoder.context_for_scope(crate::input::InputContext::Normal, scope),
            crate::input::InputContext::AppDisabled
        );
        decoder.finish_context_boundary(fence_sequence - 1, scope);
        assert_eq!(
            decoder.context_for_scope(crate::input::InputContext::Normal, scope),
            crate::input::InputContext::AppDisabled
        );
        decoder.finish_context_boundary(fence_sequence, scope);
        assert_eq!(
            decoder.context_for_scope(crate::input::InputContext::Normal, scope),
            crate::input::InputContext::Normal
        );
    }
    #[test]
    fn recovery_ack_does_not_release_focus_boundary_before_checkpoint_fence() {
        let scope = Some((1, 1));
        let mut decoder = InputDecoder::default();
        decoder.begin_context_boundary();
        decoder.bind_context_boundary_sequence(2);
        let mut input = InputSequence {
            sent: 2,
            acknowledged: 2,
            causal: true,
            fenced: 1,
            ..InputSequence::default()
        };

        reconcile_input_context(&mut decoder, &input, scope, input.fenced);
        assert_eq!(
            decoder.context_for_scope(crate::input::InputContext::Normal, scope),
            crate::input::InputContext::AppDisabled
        );

        input.fenced = 2;
        reconcile_input_context(&mut decoder, &input, scope, input.acknowledged);
        assert_eq!(
            decoder.context_for_scope(crate::input::InputContext::Insert, scope),
            crate::input::InputContext::Insert
        );
    }

    #[test]
    fn intermediate_self_snapshot_cannot_roll_back_same_read_inner_selector() {
        let mut config = crate::config::Config::default();
        config.bindings.insert("vim_yank_inner".into(), "x".into());
        config
            .bindings
            .insert("vim_word_forward".into(), "z".into());
        let mut renderer = Renderer::with_config(config.clone());
        renderer.set_layout(LayoutSnapshot {
            tree: WindowNode::Window { id: 1, buffer: 7 },
            focused_window: 1,
            active_buffer: Some(7),
            buffers: vec![7],
            buffer_names: std::collections::HashMap::new(),
        });
        let initial_state = serde_json::json!({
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
            "scrollback": 0
        });
        renderer
            .apply_frame(VIM_STATE, &serde_json::to_vec(&initial_state).unwrap())
            .unwrap();
        let mut decoder = InputDecoder::configured(&config);
        let mut input_sequence = InputSequence::default();
        let mut prompt = None;
        let mut output = Vec::new();
        let (mut client, mut peer) = UnixStream::pair().unwrap();

        send_input(
            &mut client,
            &mut decoder,
            &mut renderer,
            &mut prompt,
            &mut output,
            (20, 3),
            &mut input_sequence,
            b"yx",
        )
        .unwrap();
        let mut y = 1u64.to_be_bytes().to_vec();
        y.push(b'y');
        let mut inner = 2u64.to_be_bytes().to_vec();
        inner.push(b'i');
        assert_eq!(
            crate::server::read_frame(&mut peer).unwrap(),
            Some((INPUT_SYNC, y))
        );
        assert_eq!(
            crate::server::read_frame(&mut peer).unwrap(),
            Some((VIM_KEY_SYNC, inner))
        );

        let intermediate_state = serde_json::json!({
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
            "operator_pending": "y"
        });
        renderer
            .apply_frame(VIM_STATE, &serde_json::to_vec(&intermediate_state).unwrap())
            .unwrap();
        input_sequence.acknowledge(1, None);
        assert!(!input_sequence.settled());

        send_input(
            &mut client,
            &mut decoder,
            &mut renderer,
            &mut prompt,
            &mut output,
            (20, 3),
            &mut input_sequence,
            b"w",
        )
        .unwrap();
        let mut selector = 3u64.to_be_bytes().to_vec();
        selector.push(b'w');
        assert_eq!(
            crate::server::read_frame(&mut peer).unwrap(),
            Some((INPUT_SYNC, selector))
        );
        assert_eq!(
            renderer.take_operator_pending(),
            Some((Some("y".into()), false))
        );
    }

    #[test]
    fn insert_passthrough_does_not_wait_for_input_acknowledgements() {
        let mut renderer = renderer_with_buffer();
        let state = serde_json::json!({
            "buffer": 7,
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
        let mut decoder = InputDecoder::default();
        let mut input_sequence = InputSequence::default();
        let mut prompt = None;
        let mut output = Vec::new();
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        send_input(
            &mut client,
            &mut decoder,
            &mut renderer,
            &mut prompt,
            &mut output,
            (20, 3),
            &mut input_sequence,
            b"a",
        )
        .unwrap();
        assert_eq!(
            crate::server::read_frame(&mut peer).unwrap(),
            Some((INPUT, b"a".to_vec()))
        );
        assert_eq!(input_sequence.sent, 0);
    }

    fn send(
        server: &mut UnixStream,
        decoder: &mut InputDecoder,
        renderer: &mut Renderer,
        prompt: &mut Option<RenamePrompt>,
        output: &mut Vec<u8>,
        bytes: &[u8],
    ) {
        let mut input_sequence = InputSequence::default();
        send_input(
            server,
            decoder,
            renderer,
            prompt,
            output,
            (20, 3),
            &mut input_sequence,
            bytes,
        )
        .unwrap();
    }

    #[test]
    fn semantic_normal_escape_flushes_vim_escape_immediately() {
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        let mut decoder = InputDecoder::default();
        let mut renderer = renderer_with_buffer();
        let mut prompt = None;
        let mut input_sequence = InputSequence::default();
        let mut output = Vec::new();
        handle_input_action(
            &mut client,
            &mut decoder,
            &mut renderer,
            &mut prompt,
            &mut output,
            (20, 3),
            &mut input_sequence,
            InputAction::Command(crate::input::InputCommand {
                kind: VIM_KEY,
                payload: b"\x1b",
            }),
        )
        .unwrap();

        let mut expected = 1u64.to_be_bytes().to_vec();
        expected.push(b'\x1b');
        assert_eq!(
            crate::server::read_frame(&mut peer).unwrap(),
            Some((VIM_KEY_SYNC, expected))
        );
        assert_eq!(
            crate::server::read_frame(&mut peer).unwrap(),
            Some((VIM_FLUSH_SYNC, 2u64.to_be_bytes().to_vec()))
        );
    }
    #[test]
    fn rename_edits_words_at_unicode_cursor_boundaries() {
        let mut prompt = RenamePrompt::new(7, "one 雪  three".into());
        assert!(matches!(prompt.feed(b"\x1b[1;5D").0, PromptResult::Editing));
        assert_eq!(&prompt.name[prompt.cursor..], "three");
        assert!(matches!(prompt.feed(b"\x1b[").0, PromptResult::Editing));
        assert!(matches!(prompt.feed(b"1;5D").0, PromptResult::Editing));
        assert_eq!(&prompt.name[prompt.cursor..], "雪  three");
        assert!(matches!(
            prompt.feed("山".as_bytes()).0,
            PromptResult::Editing
        ));
        assert_eq!(prompt.name, "one 山雪  three");
        assert!(matches!(prompt.feed(b"\x1b[1;5C").0, PromptResult::Editing));
        assert_eq!(&prompt.name[prompt.cursor..], "three");
        assert!(matches!(prompt.feed(b"\x1b").0, PromptResult::Editing));
        assert!(matches!(prompt.feed(b"\x7f").0, PromptResult::Editing));
        assert_eq!(prompt.name, "one three");
        assert_eq!(prompt.cursor, 4);
        assert!(matches!(prompt.feed(b"\x17").0, PromptResult::Editing));
        assert_eq!(prompt.name, "three");
        assert_eq!(prompt.cursor, 0);
        assert!(matches!(prompt.feed(b"\x1b\x7f").0, PromptResult::Editing));
        assert_eq!(prompt.name, "three");
    }

    #[test]
    fn ctrl_r_commits_the_name_without_forwarding_prompt_text() {
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        let mut decoder = InputDecoder::default();
        let mut renderer = renderer_with_buffer();
        let mut prompt = None;
        let mut output = Vec::new();

        send(
            &mut client,
            &mut decoder,
            &mut renderer,
            &mut prompt,
            &mut output,
            b"\x12",
        );
        send(
            &mut client,
            &mut decoder,
            &mut renderer,
            &mut prompt,
            &mut output,
            b"\x15renamed \xe9",
        );
        send(
            &mut client,
            &mut decoder,
            &mut renderer,
            &mut prompt,
            &mut output,
            b"\x9b\xaa\r",
        );

        let mut expected = 7u64.to_be_bytes().to_vec();
        expected.extend_from_slice("renamed 雪".as_bytes());
        assert_eq!(
            crate::server::read_frame(&mut peer).unwrap(),
            Some((RENAME_BUFFER, expected))
        );
        assert!(prompt.is_none());
    }

    #[test]
    fn ctrl_u_resets_the_buffer_label_to_its_numeric_id() {
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        let mut decoder = InputDecoder::default();
        let mut renderer = renderer_with_buffer();
        let mut prompt = None;
        let mut output = Vec::new();

        send(
            &mut client,
            &mut decoder,
            &mut renderer,
            &mut prompt,
            &mut output,
            b"\x12",
        );
        send(
            &mut client,
            &mut decoder,
            &mut renderer,
            &mut prompt,
            &mut output,
            b"\x15\r",
        );

        assert_eq!(
            crate::server::read_frame(&mut peer).unwrap(),
            Some((RENAME_BUFFER, 7u64.to_be_bytes().to_vec()))
        );
    }

    #[test]
    fn escape_cancels_the_prompt_without_sending_text_to_the_shell() {
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        let mut decoder = InputDecoder::default();
        let mut renderer = renderer_with_buffer();
        let mut prompt = None;
        let mut output = Vec::new();

        send(
            &mut client,
            &mut decoder,
            &mut renderer,
            &mut prompt,
            &mut output,
            b"\x12",
        );
        send(
            &mut client,
            &mut decoder,
            &mut renderer,
            &mut prompt,
            &mut output,
            b"not-a-command\x1bx",
        );

        peer.set_nonblocking(true).unwrap();
        let mut byte = [0];
        assert_eq!(
            peer.read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(prompt.is_none());
    }
    #[test]
    fn history_view_request_encodes_buffer_and_scrollback_offset() {
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        set_history_view(&mut client, 42, 17).unwrap();
        let mut expected = 42u64.to_be_bytes().to_vec();
        expected.extend_from_slice(&17u32.to_be_bytes());
        assert_eq!(
            crate::server::read_frame(&mut peer).unwrap(),
            Some((HISTORY_VIEW, expected))
        );
    }

    #[test]
    fn resize_step_requires_server_capability_only_when_nondefault() {
        assert!(ensure_resize_support(5, false).is_ok());
        assert!(ensure_resize_support(12, true).is_ok());
        assert_eq!(
            ensure_resize_support(12, false).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn escape_timeout_ignores_complete_alt_escape_sequences() {
        assert!(ends_with_unpaired_escape(b"\x1b", false));
        assert!(!ends_with_unpaired_escape(b"\x1b\x1b", false));
        assert!(!ends_with_unpaired_escape(b"\x1b", true));
        assert!(ends_with_unpaired_escape(b"\x1b\x1b", true));
    }
    #[test]
    fn vim_continuation_frames_require_a_negotiated_version() {
        assert!(supports_vim_continuation(Some(3)));
        assert!(supports_vim_continuation(Some(4)));
        assert!(!supports_vim_continuation(Some(2)));
        assert!(!supports_vim_continuation(None));
        let mut renderer = Renderer::default();
        configure_vim_continuation(
            &mut renderer,
            supports_vim_continuation(Some(2)),
        );
        configure_vim_continuation(
            &mut renderer,
            supports_vim_continuation(Some(3)),
        );
    }

}

pub(crate) fn set_history_view(
    server: &mut UnixStream,
    buffer: u64,
    scrollback_rows: u32,
) -> io::Result<()> {
    let mut payload = Vec::with_capacity(12);
    payload.extend_from_slice(&buffer.to_be_bytes());
    payload.extend_from_slice(&scrollback_rows.to_be_bytes());
    write_frame(server, HISTORY_VIEW, &payload)
}

pub(crate) fn terminal_size() -> (u16, u16) {
    match crossterm::terminal::size() {
        Ok((cols, rows)) if cols > 0 && rows > 0 => (cols, rows),
        _ => (80, 24),
    }
}
fn set_clipboard(bytes: &[u8]) -> io::Result<()> {
    for selection in ["clipboard", "primary"] {
        let mut child = Command::new("xclip")
            .args(["-selection", selection])
            .stdin(Stdio::piped())
            .spawn()?;
        let Some(mut stdin) = child.stdin.take() else {
            return Err(io::Error::other("xclip stdin unavailable"));
        };
        std::io::Write::write_all(&mut stdin, bytes)?;
        drop(stdin);
        let status = child.wait()?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "xclip {selection} exited with {status}"
            )));
        }
    }
    Ok(())
}
fn report_yank(bytes: &[u8], output: &mut impl io::Write, size: (u16, u16)) {
    if let Err(error) = set_clipboard(bytes) {
        let _ = report_yank_error(error, output, size);
    }
}

fn report_yank_error(
    error: io::Error,
    output: &mut impl io::Write,
    size: (u16, u16),
) -> io::Result<()> {
    let reason = error
        .to_string()
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    let message = format!("rmux: clipboard yank failed (xclip): {reason}");
    crossterm::queue!(
        output,
        crossterm::cursor::MoveTo(0, size.1.saturating_sub(1)),
        crossterm::terminal::Clear(crossterm::terminal::ClearType::CurrentLine),
        crossterm::style::Print(message)
    )?;
    output.flush()
}

#[cfg(test)]
mod clipboard_tests {
    use super::*;

    #[test]
    fn clipboard_errors_are_reported_in_terminal_status() {
        let mut output = Vec::new();
        report_yank_error(
            io::Error::new(io::ErrorKind::NotFound, "xclip unavailable\n"),
            &mut output,
            (80, 24),
        )
        .unwrap();
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("rmux: clipboard yank failed (xclip): xclip unavailable "));
        assert!(!text.contains('\n'));
    }
}
