use std::fmt::Write as FmtWrite;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::layout::{Axis, LayoutSnapshot, WindowNode};
use crate::runtime::SessionPaths;

#[derive(Serialize)]
struct ControlRequest<'a> {
    op: &'static str,
    name: &'a str,
    action: &'static str,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ControlResponse {
    pub(crate) ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) status: Option<StatusSnapshot>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct StatusSnapshot {
    pub(crate) session: String,
    pub(crate) attached_clients: usize,
    pub(crate) layout: LayoutSnapshot,
}

pub(crate) fn status(paths: &SessionPaths, name: &str) -> Result<StatusSnapshot, String> {
    let mut stream = UnixStream::connect(paths.socket_path(name))
        .map_err(|error| format!("cannot reach session {name:?}: {error}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .and_then(|()| stream.set_write_timeout(Some(Duration::from_secs(5))))
        .map_err(|error| format!("cannot configure session {name:?} connection: {error}"))?;
    let unknown = |reason: &str| {
        format!(
            "status request to session {name:?}: outcome unknown ({reason}); request was not retried"
        )
    };
    let request = ControlRequest {
        op: "ctl",
        name,
        action: "status",
    };
    serde_json::to_writer(&mut stream, &request)
        .and_then(|()| stream.write_all(b"\n").map_err(serde_json::Error::io))
        .map_err(|error| unknown(&format!("could not send request: {error}")))?;

    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .map_err(|error| unknown(&format!("could not read reply: {error}")))?;
    if !line.ends_with('\n') {
        return Err(unknown("reply was lost or incomplete"));
    }
    let mut deserializer = serde_json::Deserializer::from_str(&line);
    // A live split tree can exceed serde_json's default nesting limit.
    deserializer.disable_recursion_limit();
    let response = ControlResponse::deserialize(&mut deserializer)
        .and_then(|response| deserializer.end().map(|()| response))
        .map_err(|error| unknown(&format!("invalid reply: {error}")))?;
    if !response.ok {
        let reason = match response.error.as_str() {
            "unknown request" => {
                "server does not support control requests; it may be an older rmux version"
            }
            "" => "server rejected the request without an explanation",
            reason => reason,
        };
        return Err(format!(
            "status request to session {name:?} failed: {reason}"
        ));
    }
    let snapshot = response
        .status
        .ok_or_else(|| unknown("reply contained no status"))?;
    if snapshot.session != name {
        return Err(unknown("reply has a different session name"));
    }
    Ok(snapshot)
}

impl StatusSnapshot {
    pub(crate) fn text(&self) -> Result<String, String> {
        let mut output = String::new();
        writeln!(output, "Session: {:?}", self.session).unwrap();
        writeln!(output, "Attached clients: {}", self.attached_clients).unwrap();
        writeln!(output, "Buffers (in order):").unwrap();
        for id in &self.layout.buffers {
            let name = self
                .layout
                .buffer_names
                .get(id)
                .ok_or_else(|| format!("status reply has no name for buffer {id}"))?;
            writeln!(output, "  {id}: {name:?}").unwrap();
        }
        writeln!(output, "Layout:").unwrap();
        render_tree(&mut output, &self.layout.tree, 1);
        writeln!(output, "Focused window: {}", self.layout.focused_window).unwrap();
        match self.layout.active_buffer {
            Some(id) => writeln!(output, "Active buffer: {id}").unwrap(),
            None => writeln!(output, "Active buffer: none").unwrap(),
        }
        Ok(output)
    }
}

fn render_tree(output: &mut String, node: &WindowNode, depth: usize) {
    let indent = "  ".repeat(depth);
    match node {
        WindowNode::Window { id, buffer } => {
            writeln!(output, "{indent}window {id}: buffer {buffer}").unwrap();
        }
        WindowNode::Split {
            axis,
            ratio,
            first,
            second,
        } => {
            let axis = match axis {
                Axis::Vertical => "vertical",
                Axis::Horizontal => "horizontal",
            };
            writeln!(output, "{indent}split {axis}: {ratio}%").unwrap();
            render_tree(output, first, depth + 1);
            render_tree(output, second, depth + 1);
        }
    }
}
