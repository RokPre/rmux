---
name: rmux
description: Inspect and control local or SSH-hosted rmux sessions, buffers, and split windows from the command line. Use when working with an existing rmux session or arranging its processes and layout without attaching.
---

# rmux

Use `rmux` to manage terminal sessions and `rmux ctl` to inspect or change an existing session without attaching. Check `command -v rmux` and `rmux --help` if the installed version or syntax is uncertain. The rmux repository's `docs/README.md` is the authoritative reference for detailed behavior.

## Model and preflight

- A session contains buffers (running processes and their PTYs) and a shared layout of rmux windows (panes). A buffer can be hidden or shown in multiple windows. The layout and focused window are shared by all attached clients.
- List sessions with `rmux ls` or `rmux ls HOST`. Inspect the target with `rmux ctl SESSION status --json` before choosing IDs; the snapshot includes buffer names and order, the split tree, focused window, and window-to-buffer assignments. IDs are positive integers local to that session.
- Control requests work whether the session is attached or detached, without becoming an attachment. An omitted optional `--window` means the server's currently focused window, not a particular client's window. Specify IDs when targeting matters.
- Use `HOST:SESSION` or `user@host:SESSION` for remote operations. SSH configuration and authentication apply; a compatible `rmux` must be on the remote SSH command's `PATH`. Remote commands and working directories are on that host. Remote control does not require a TTY or StreamLocal forwarding, and failures do not fall back to a local session.

## Session commands

```sh
rmux ls [HOST|local|localhost]
rmux new SESSION [--detached] [--cwd DIRECTORY] [-- COMMAND ARG...]
rmux attach SESSION
rmux kill SESSION
```

`new` creates and attaches by default; `--detached` creates without attaching or requiring a terminal. It fails if the name already exists. `attach` requires an existing session. These also accept `HOST:SESSION`. If a creation error says the session may exist, check `rmux ls` or `rmux ls HOST` before retrying. `kill` forcibly terminates the session and its child processes; do not use it unless the user has authorized that destructive action.

## Control commands

Replace `SESSION` with the actual local or remote target and obtain IDs from status or creation output.

```sh
rmux ctl SESSION status [--json]
rmux ctl SESSION new-buffer [--name NAME] [--cwd DIR] [--window ID | --hidden] [-- PROGRAM ARG...]
rmux ctl SESSION show-buffer --buffer ID [--window ID]
rmux ctl SESSION rename-buffer --buffer ID NAME
rmux ctl SESSION move-buffer --buffer ID left|right [COUNT]
rmux ctl SESSION split-vertical [--window ID] [--buffer ID]
rmux ctl SESSION split-horizontal [--window ID] [--buffer ID]
rmux ctl SESSION focus-window --window ID
rmux ctl SESSION move-window [--window ID] left|right|up|down
rmux ctl SESSION resize-window [--window ID] left|right|up|down [--step N]
rmux ctl SESSION equalize-windows
rmux ctl SESSION close-window --window ID [ID ...] [--window ID [ID ...] ...]
rmux ctl SESSION close-buffer SELECTOR [SELECTOR ...]
```

- `new-buffer` starts an interactive shell by default, or the exact program and arguments after `--`. It displays the new buffer in the focused window unless `--window` or `--hidden` is specified; the previous buffer continues running. Relative `--cwd` is relative to the session's starting directory. Success confirms startup, not completion. The command prints the new buffer ID.
- `show-buffer` changes a window's view without starting or stopping a process. `rename-buffer` changes the label, not the ID; an empty name restores the numeric label. `move-buffer` changes buffer-line order, not window assignments; count `0` moves to the edge.
- `split-vertical` creates a window on the right; `split-horizontal` creates one below. Both focus the new window and print its ID. Without `--buffer`, it shows the original window's buffer. Focus changes affect every client. Resizing defaults to 5 percentage points; `--step` accepts 1–50.
- `close-window` removes views but leaves buffers running and refuses to close every window. `close-buffer` forcibly stops the selected programs, potentially losing unsaved work; closing all buffers shuts down the session. Do not close buffers without authorization for that consequence.
- A close-buffer selector is `--buffer ID [ID ...]`, `--name NAME [NAME ...]`, or `--name=NAME`; groups can be repeated and interleaved. Names must resolve uniquely. Use `--name=NAME` for labels that could be parsed as selector options, such as `--name=--buffer`.

## Confirming changes

A successful request exits zero after server confirmation; errors go to stderr with a nonzero status. If the reply is lost after a request was sent, its outcome is unknown: inspect `status` before deciding whether to retry. A final-buffer close may leave the session gone. Do not infer success solely from an SSH exit status of zero. Reinspect status after layout changes to verify the intended shared state.
