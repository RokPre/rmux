# rmux

rmux keeps named terminal sessions running independently of the terminal windows attached to them. Each session has one shared split layout and one or more independently running buffers.

## Contents

- [Terms](#terms)
- [Install and start](#install-and-start)
- [Remote sessions](#remote-sessions)
- [Controlling sessions](#controlling-sessions)
- [Keyboard controls](#keyboard-controls)
- [Vim navigation and selection](#vim-navigation-and-selection)
- [Lifetimes](#lifetimes)
- [Shared views and sizing](#shared-views-and-sizing)
- [Input prediction](input-prediction.md)

## Terms

| Term | Meaning |
| --- | --- |
| **Session** | A named rmux instance containing buffers and a shared layout. |
| **Buffer** | One running terminal process and its PTY. A new buffer starts an interactive shell by default. A buffer can be hidden or displayed in more than one rmux window. |
| **rmux window** | One pane in the session's split layout. Each rmux window displays exactly one buffer. |
| **Terminal window** | The outer application window, such as an `st` window. It runs an rmux client attached to a session; it is not an rmux window. |

A session's layout and focused rmux window are shared by every attached terminal window.

## Install and start

From the rmux source directory, install the Rust client into the location used by the i3 launchers:

```sh
make install PREFIX="$HOME/.local"
```

This builds the release binary and installs it as `~/.local/bin/rmux`. It replaces an older `rmux` command at that path, if present.

The basic commands are:

```sh
rmux new SESSION [--detached] [--cwd DIRECTORY] [-- COMMAND [ARG...]]
rmux attach SESSION
rmux kill SESSION
rmux ls [HOST]
rmux new HOST:SESSION [--detached] [--cwd DIRECTORY] [-- COMMAND [ARG...]]
rmux attach HOST:SESSION
rmux kill HOST:SESSION
rmux --version
rmux -v
```

For remote session commands, `HOST` may be `host` or `user@host`, as resolved by OpenSSH. `new` creates a session and attaches by default; `--detached` creates it without attaching or requiring a terminal. `new` fails if the name already exists. `attach` requires an existing session. Without a command, a new session starts the selected host user's interactive shell. When creating a session, `--cwd` selects its working directory on that host; `-- COMMAND ...` runs that argv there. `--detached` and `--cwd` can appear in either order before `--`.

Detached creation returns once the session is ready, not when its program finishes. If no terminal size is available, the session starts at 80 columns by 24 rows; attaching resizes visible buffers to the attached terminal. An interactive `new` checks that the terminal is usable before creating the session. If a later error says the session may exist, check `rmux ls` for a local session or `rmux ctl HOST:SESSION status` for a remote session before retrying.

Without a host prefix, session commands operate locally. `ls` without an argument, or with `local` or `localhost`, lists local sessions; `rmux ls HOST` lists sessions on that SSH host (optionally `user@host`).

`ls` lists live sessions. `kill` forcibly terminates a session and its child processes on the selected host, so unsaved work can be lost; normally exit the buffers you want to close instead.

## Remote sessions

Remote sessions use the system `ssh` command and your OpenSSH configuration, identities/agent, authentication, port, and proxy or jump-host settings. Install the same version of `rmux` on both the local and remote hosts; the remote executable must be available as `rmux` in the SSH command's `PATH`. Commands that attach require the SSH server to allow Unix-domain socket (StreamLocal) forwarding; detached creation and remote `ctl` do not.

The remote `rmux` server and its buffers run on the remote host. The local rmux client renders the terminal UI and handles local clipboard yanks (which require local `xclip` as described above). `--cwd` is a remote directory, and the command following `--` runs remotely with its arguments.

The remote login environment must have a usable per-user runtime directory: rmux uses `XDG_RUNTIME_DIR` when set, otherwise `/run/user/UID`. It must exist, be a directory owned by the remote user, and not be a symlink. Socket paths used for forwarding cannot contain a colon, newline, or NUL; in particular, a colon in `XDG_RUNTIME_DIR` prevents the remote attach from working.

Session names cannot be `.`, `..`, or contain `:`, `@`, `/`, or control characters; they are limited to 60 bytes. These delimiters keep `HOST:SESSION` unambiguous. Remote commands operate on sessions where they already live; rmux does not migrate local sessions to another host or move remote sessions between hosts.

To build the local client and run the remote SSH acceptance suite:

```sh
cargo build
bash tests/test-remote-ssh.sh
```

The script uses `target/debug/rmux` by default and starts its SSH fixture inside isolated user, mount, network, and PID namespaces; it does not connect to a configured remote host. It requires the namespace and SSH test tools listed by the script. Use `RMUX_BIN` to select a different local test binary, or set `RMUX_REMOTE_PATH` to the directory containing the `rmux` executable visible inside the fixture, for example `RMUX_REMOTE_PATH=/path/to/bin bash tests/test-remote-ssh.sh`.

## Controlling sessions

`rmux ctl SESSION ACTION [ARGS...]` controls an existing local session without attaching. Use `HOST:SESSION` to control a session on an SSH host; the session must already exist there. A failed remote request never falls back to a local session. Remote `ctl` runs a helper without a TTY, and the helper opens the session socket on the remote host. The remote executable must be available as `rmux` in the SSH command's `PATH`. Arguments, including spaces and shell metacharacters, are encoded using POSIX-style shell quoting, which the remote command shell must honor. Programs and working directories specified for a remote session are on the remote host.

Control requests work with attached or detached sessions and do not count as attachments. IDs are positive integers local to the session. An omitted optional `--window` targets the server's currently focused rmux window, not a particular terminal client. Use `status` to discover IDs.

```text
rmux ctl SESSION|HOST:SESSION status [--json]
rmux ctl SESSION|HOST:SESSION new-buffer [--name NAME] [--cwd DIR] [--window ID | --hidden] [-- PROGRAM ARG...]
rmux ctl SESSION|HOST:SESSION show-buffer --buffer ID [--window ID]
rmux ctl SESSION|HOST:SESSION rename-buffer --buffer ID NAME
rmux ctl SESSION|HOST:SESSION move-buffer --buffer ID left|right [COUNT]
rmux ctl SESSION|HOST:SESSION split-vertical [--window ID] [--buffer ID]
rmux ctl SESSION|HOST:SESSION split-horizontal [--window ID] [--buffer ID]
rmux ctl SESSION|HOST:SESSION focus-window --window ID
rmux ctl SESSION|HOST:SESSION move-window [--window ID] left|right|up|down
rmux ctl SESSION|HOST:SESSION resize-window [--window ID] left|right|up|down [--step N]
rmux ctl SESSION|HOST:SESSION equalize-windows
rmux ctl SESSION|HOST:SESSION close-window --window ID [ID ...] [--window ID [ID ...] ...]
rmux ctl SESSION|HOST:SESSION close-buffer SELECTOR [SELECTOR ...]
```

For `close-buffer`, each `SELECTOR` is `--buffer ID [ID ...]`, `--name NAME [NAME ...]`, or `--name=NAME`. Selector groups may be repeated and interleaved. Use `--name=NAME` for a literal label equal to `--buffer` or `--name`, or beginning with `--name=`; shell quoting alone does not prevent these from being parsed as options. For example, `--name=--buffer` selects the label `--buffer`, and `--name=--name=literal` selects `--name=literal`.

`status` prints the session name, attached-client count, ordered buffer IDs and display names (including hidden buffers), split tree and ratios, window-to-buffer assignments, focused window, and active buffer. `status --json` prints the same snapshot as one JSON object: `session`, `attached_clients`, and `layout`, with `tree`, `focused_window`, `active_buffer`, ordered `buffers`, and `buffer_names` keyed by ID. Tree nodes have `kind` `window` with `id` and `buffer`, or `kind` `split` with `axis`, `ratio`, `first`, and `second`. A split ratio is the first child's percentage. The active buffer may be null.

- `new-buffer` starts an interactive shell by default, in the session's starting directory unless `--cwd` is given. A relative `--cwd` is resolved against the session's starting directory, not the caller's working directory. An omitted or empty `--name` uses the numeric ID as the label. `-- PROGRAM ARG...` starts that program instead. It displays the new buffer in the focused window by default; `--window` selects another window and `--hidden` leaves it undisplayed. Neither changes focus, and the previous buffer keeps running. Success confirms startup, not program completion.
- `show-buffer` changes only the selected window's displayed buffer; it starts and stops no processes. `rename-buffer` changes the label without changing the ID; pass `''` to restore the numeric label. Names must be UTF-8 and cannot contain control characters.
- `move-buffer` reorders the buffer line without changing window assignments. `COUNT` defaults to 1; a positive count stops at the edge but fails if already there. `0` moves all the way to the edge and succeeds even if already there.
- `split-vertical` creates a right-hand window; `split-horizontal` creates a lower window. Both split the target in half, focus the new window, and show the original buffer unless `--buffer` selects another existing buffer. `focus-window` changes the shared focus for all clients and the next attachment.
- `move-window` swaps with the neighbor in the given direction using the keyboard neighbor rule, preserving window IDs and buffer assignments; it fails if there is no neighbor. `resize-window` moves the nearest matching divider in the requested direction by up to `N` percentage points (default 5, range 1–50), stopping at a ratio of 1% or 99%. It fails if there is no matching divider or that divider is already at the bound; it does not try an outer divider. `equalize-windows` rebalances areas while preserving window order, assignments, and focus.
- `close-window` validates all IDs before changing the layout, deduplicates them, and refuses to close every window. Buffers keep running. If focus is closed, focus moves to the next surviving window in layout order, or the previous one if there is no next one.
- `close-buffer` resolves all IDs and names before changing anything, rejects missing or ambiguous names, reports matching IDs for an ambiguous name, and deduplicates resolved IDs. It forcefully stops the selected programs, sending `SIGKILL` to their process groups where possible; unsaved work can be lost. Affected windows show the next surviving buffer, wrapping in buffer-line order. When closing all buffers, the server attempts to send the success reply before disconnecting clients and shutting down; shutdown proceeds even if the reply cannot be sent.

`new-buffer` prints the new buffer ID alone, and either split command prints the new window ID alone. Other changes print nothing on success. A successful request exits 0 only after the server confirms it; errors go to stderr with a nonzero exit status. A busy-layout rejection means the mutation was not applied. If a usable reply is lost after sending a request, the outcome is unknown: the mutation may have applied, and rmux does not retry. Inspect `status` before deciding what to do next, although it may fail after an uncertain final-buffer close because the session is shutting down or gone. For remote requests, a valid acknowledgement takes precedence over SSH's exit status; an SSH exit status of 0 alone does not confirm success. `new-buffer`, `rename-buffer`, and the split commands also reject changes that would exceed client layout limits. `ctl` does not send input to a program already running in a buffer.

For example:

```sh
rmux ctl work status --json
rmux ctl work new-buffer --name logs --hidden --cwd /var/log -- tail -f 'app log'
rmux ctl work split-vertical --window 1 --buffer 2
rmux ctl work close-window --window 2 3
rmux ctl work close-buffer --name logs
rmux ctl work close-buffer --buffer 2 --name logs --buffer 3 --name=--buffer
rmux ctl user@host:work new-buffer --name 'remote logs' --hidden -- tail -f '/tmp/app log'
rmux ctl user@host:work status
```

These examples are independent, not a sequence to run as written. Obtain the actual IDs and labels from the target session's status or from the creation commands. Closing a window only removes a view; closing a buffer stops its program.

## Keyboard controls

The buffer line is drawn across the top of each attached terminal. Labels appear in buffer order; an unrenamed buffer uses its numeric ID, and the focused buffer is shown in brackets, for example `shell  [editor]  3`. Renamed labels are shared across attachments and rmux windows.

| Keys | Action |
| --- | --- |
| `Ctrl-T` | Create an interactive-shell buffer and show it in the focused rmux window. |
| `Ctrl-W` | Close the focused buffer. Every rmux window showing it switches to a remaining buffer. |
| `Ctrl-H` / `Ctrl-L` | Show the previous / next buffer in the focused rmux window. |
| `Ctrl-R` | Rename the focused buffer. Enter saves, Escape cancels, Ctrl-U clears the name, Ctrl-Backspace deletes the previous word, and Ctrl-Left/Right move between words. An empty name restores the numeric ID. |
| `Ctrl-Shift-H` / `Ctrl-Shift-L` | Move the focused buffer left / right in the buffer line. |
| `Alt-V` / `Alt-B` | Split the focused rmux window vertically (side by side) / horizontally (top and bottom). The new window shows the same buffer. |
| `Alt-W` | Close the focused rmux window. The final rmux window cannot be closed. |
| `Alt-H` / `Alt-J` / `Alt-K` / `Alt-L` | Focus the rmux window left / down / up / right. |
| `Alt-Shift-H/J/K/L` | Move the focused rmux window left / down / up / right. |
| `Alt-Ctrl-H/J/K/L` | Move the nearest matching split boundary left / down / up / right by 5 percentage points. |
| `Alt+=` | Rebalance split ratios for approximately equal pane areas; terminal-cell rounding can leave small differences. |

Rmux consumes its shortcuts before forwarding other input to the application. The ordinary terminal encodings of Ctrl-T, Ctrl-W, Ctrl-H, Ctrl-L, and Ctrl-R are reserved for rmux, so their usual application functions are unavailable. In particular, Ctrl-H is often identical to Backspace, and Ctrl-L normally clears a terminal. Alt shortcuts use Escape-prefixed characters; Escape followed quickly by a bound character is indistinguishable from Alt. Ctrl-Shift-H/L use the sequences provided by the existing st keyboard-input patch. Build st without the rmux-specific `st-rmux-keybindings.diff`: that patch changes key encodings and is incompatible with the ordinary encodings rmux now expects.

## Vim navigation and selection

Vim mode is enabled by default for every buffer. Input starts in Insert mode: ordinary keys and bracketed paste go to the program running in the buffer. `Alt-Escape` enters Normal mode; `Escape` or `i` returns to Insert mode. `Alt-d` / `Alt-f` scroll up / down five rows per press in Insert, Normal or Visual mode; from Insert, they also enter Normal mode. Downward keyboard or mouse-wheel scrolling from Normal returns to Insert upon reaching the live bottom; Visual and Search do not switch automatically. `Ctrl-f` opens forward search from Insert, Normal or Visual mode.

The mouse wheel scrolls the focused buffer by one row per wheel event by default in Insert, Normal, or Visual mode. Set `[mouse] scroll_rows` to change this distance for each attached client. Scrolling cancels any pending Vim command, such as an unfinished yank or count. Scrolling from Insert enters Normal mode; scrolling in Visual mode preserves the selection. Press `i` or `Escape` from Normal mode to return to Insert. The terminal must support xterm mouse button reporting with SGR encoding; a phone terminal's scroll gesture works only if it sends those mouse reports. A gesture that sends arrow keys instead does not scroll rmux history this way.

While attached, rmux requests mouse reporting from the terminal. Mouse clicks and wheel events are not forwarded to programs in buffers, and the wheel does not select or focus the rmux window under the pointer. Terminals may provide their own modifier to bypass mouse reporting.

In Normal mode, `h`, `j`, `k`, `l` move the cursor; `w`, `b`, `e` and `W`, `B`, `E` move by small-word / whitespace-delimited-word motions. `0`, `^`, `$`, `gg`, and `G` move to line start, first nonblank, line end, oldest retained row, and newest row. Counts are supported for motions, for example `5j`. `H`, `M`, `L` move to the top, middle, and bottom visible row; `K` / `J` scroll up / down. `Ctrl-d` / `Ctrl-u` scroll half a page, and `Ctrl-b` scrolls back a page. `/` searches forward and `?` searches backward. Enter accepts a search and Escape cancels it. Search updates while typing; `,` and `;` move forward and backward through matches.
Search matches have a blue background; the current match is orange. Escape clears the search and its highlighting.

`v`, `V`, and `Ctrl-v` start or switch to character-, line-, and block-wise Visual selection, preserving the selection endpoints when switching. `o` switches the active selection end, and `t` cycles the selection type. `y` copies a Visual selection, exits Visual mode, and returns to Insert mode. In Normal mode, `yy` copies lines; `yw`, `yb`, `ye` and `yi{object}` / `ya{object}` copy supported motions and text objects (words, parentheses, brackets, braces, angle brackets, and quotes). `Escape` clears a Visual selection and returns to Normal mode. Numeric counts work with supported motions and yanks. The selected text is sent to both the X11 clipboard and primary selection; `xclip` must be installed and available in `PATH`. On failure rmux reports the clipboard error in the terminal status line.
Visual selections have a blue background and briefly flash orange when yanked.

Navigation, search, mode, and selection state belong to a buffer and are shared by every rmux window and attached client showing that buffer. Other buffers keep independent state. The screen history available to navigation, search, selection, and yanks is limited to the most recent 2,000 scrollback rows per buffer plus the current screen; rmux layout dividers and padding are not buffer contents.

Vim actions can be bound in `[bindings]` like rmux window actions. The configuration is read by each client at startup. For example, to use `n` and `N` for search-result navigation:

```toml
[bindings]
vim_match_forward = "n"
vim_match_backward = "N"
```

All configurable Vim actions and their default keys are:

| Action | Default key |
| --- | --- |
| `vim_left`, `vim_down`, `vim_up`, `vim_right` | `h`, `j`, `k`, `l` |
| `vim_word_forward`, `vim_word_backward`, `vim_word_end` | `w`, `b`, `e` |
| `vim_word_forward_big`, `vim_word_backward_big`, `vim_word_end_big` | `W`, `B`, `E` |
| `vim_line_start`, `vim_first_nonblank`, `vim_line_end` | `0`, `^`, `$` |
| `vim_document_start`, `vim_document_end` | `gg`, `G` |
| `vim_view_top`, `vim_view_middle`, `vim_view_bottom` | `H`, `M`, `L` |
| `vim_view_cursor_top`, `vim_view_cursor_bottom` | `K`, `J` (scroll up / down) |
| `vim_scroll_half_down`, `vim_scroll_half_up` | `Ctrl-d`, `Ctrl-u` |
| `vim_scroll_page_down`, `vim_scroll_page_up` | Page Down, `Ctrl-b` |
| `vim_document_line_start`, `vim_document_line_end` | `gh`, `gl` |
| `vim_visual_swap`, `vim_visual_cycle` | `o`, `t` in Visual |
| `vim_yank_inner`, `vim_yank_around` | `i`, `a` after `y` |
| `vim_insert_normal`, `vim_search_control` | `Alt-Escape`, `Ctrl-f` in Normal / Visual |
| `vim_search_accept`, `vim_search_cancel`, `vim_search_backspace` | Enter, Escape, Backspace in Search |
| `vim_insert_search`, `vim_search`, `vim_search_backward` | `Ctrl-f` in Insert, `/`, `?` |
| `vim_next_match`, `vim_match_next` | `n` |
| `vim_previous_match`, `vim_match_previous` | `N` |
| `vim_match_forward`, `vim_match_backward` | `,`, `;` |
| `vim_visual`, `vim_visual_line`, `vim_visual_block` | `v`, `V`, `Ctrl-v` |
| `vim_yank`, `vim_insert`, `vim_normal` | `y`, `i`, `Escape` |
| `vim_scroll_insert_down`, `vim_scroll_insert_up` | `Alt-d`, `Alt-f` |

Vim bindings are context-sensitive, so the same key may be assigned to actions whose modes do not overlap. The configured `vim_normal` also applies in Insert unless `vim_insert_normal` is explicitly configured. Search editing bindings must be control or named keys, not printable characters, which remain query text. Counts and text-object selectors such as `w`, `(` and `"` after `yi` / `ya` remain literal Vim grammar. Named keys include `enter`, `escape`, `backspace`, `tab`, `space`, `pageup`, `pagedown`, arrows, `home`, `end`, `delete`, and `alt+esc`.

In `[vim_colors]`, foreground and background can be set independently for the search prompt, ordinary and current search matches, Visual selection, and yank flash. Search prompt colors fall back to the rename prompt colors when omitted.

For a Neovim buffer to temporarily pass its own keys through to Neovim instead of treating Vim-mode keys as rmux commands, install the provided `contrib/rmux.nvim.lua` as `~/.config/nvim/lua/rmux.lua` (or another module on `runtimepath`) and load it from `init.lua`:

```lua
require("rmux")
```

The module sends buffer-scoped acquire/release requests on `VimEnter`, `VimSuspend`, `VimResume`, and `VimLeavePre`; nested Neovim processes are tracked separately, and dead owners are pruned if Neovim exits abnormally. While application control is active, rmux passes input through to that buffer's program and does not interpret Vim mode shortcuts there; rmux window-management shortcuts remain available. This protocol is specific to Neovim's UI and the provided hook; other applications do not disable Vim mode automatically. Application control does not configure terminal behavior dynamically.

For initial testing with the `st` terminal, start it with `st -V`. The rmux-specific `st-rmux-keybindings.diff` patch mentioned above is not required and must not be applied: it changes key encodings expected by rmux.


## Configuration

rmux reads `~/.config/rmux/config.toml`, or `$XDG_CONFIG_HOME/rmux/config.toml` when `XDG_CONFIG_HOME` is set. The file is read once when a client starts; there is no hot reload. Missing settings keep rmux's defaults; this example overrides selected settings. Invalid TOML, unknown keys/actions/colors, invalid values, and ambiguous key sequences stop startup with an error before a new session is created.

```toml
[bindings]
new_buffer = "ctrl+n"
focus_left = "alt+x"

[buffer_line]
bold = true # set to false for normal-weight buffer names
# rename_foreground = "#ff9e64" # defaults to focused_foreground
# rename_background = "#16161e" # defaults to background
focused_foreground = "white"
focused_background = "dark_grey"
shown_foreground = "white"
shown_background = "dark_grey"
hidden_foreground = "white"
hidden_background = "dark_grey"
focused_prefix = "["
focused_suffix = "]"
shown_prefix = ""
shown_suffix = ""
hidden_prefix = ""
hidden_suffix = ""
focused_prefix_foreground = "cyan" # optional; marker-specific overrides
shown_suffix_background = "#202030"
marker_color = false
background = "dark_grey" # also fills unused cells to the right

[vim_colors]
search_prompt_foreground = "#c0caf5"
search_prompt_background = "#1a1b26"
search_match_foreground = "#1a1b26"
search_match_background = "#7aa2f7"
search_current_foreground = "#1a1b26"
search_current_background = "#ff9e64"
selection_foreground = "#c0caf5"
selection_background = "#283457"
yank_foreground = "#1a1b26"
yank_background = "#ff9e64"

[divider]
foreground = "dark_grey"
vertical = "│"
horizontal = "─"

[margin]
foreground = "dark_grey"
background = "reset"
fill = "."

[mouse]
scroll_rows = 1

[resize]
step_percent = 5
```

`mouse.scroll_rows` sets the number of rows per wheel event, from 1 to 65535. It defaults to 1 and is read separately by each attached client.

Each buffer state has independent `*_prefix` and `*_suffix` strings. They default to the current brackets around the focused buffer and no markers on shown or hidden buffers. Marker strings may contain Unicode glyphs and are clipped by terminal cell width; control characters are rejected. For each state and side, optional `*_prefix_foreground`, `*_prefix_background`, `*_suffix_foreground`, and `*_suffix_background` values independently set marker colors; for example, `focused_prefix_foreground` or `shown_suffix_background`. Omit an individual color to use the existing fallback: with `marker_color = false` the marker uses that state's buffer foreground and background; with `marker_color = true` it uses the buffer-line background as foreground and that state's buffer background. `marker_color` defaults to `false`. Optional colors use the same accepted color names and `#rrggbb` syntax and invalid values stop startup.

For Neovim-style slanted separators in every state:

```toml
[buffer_line]
background = "#16161e"
focused_background = "#1a1b26"
shown_background = "#1a1b26"
hidden_background = "#16161e"
focused_prefix = ""
focused_suffix = ""
shown_prefix = ""
shown_suffix = ""
hidden_prefix = ""
hidden_suffix = ""
marker_color = true
```

Set `focused_background`, `shown_background`, and `hidden_background` to the corresponding buffer colors; `background` supplies the line color used as each separator's foreground.

Binding actions are `previous_buffer`, `next_buffer`, `rename_buffer`, `new_buffer`, `close_buffer`, `reorder_buffer_left`, `reorder_buffer_right`, `resize_left`, `resize_down`, `resize_up`, `resize_right`, `move_left`, `move_down`, `move_up`, `move_right`, `focus_left`, `focus_down`, `focus_up`, `focus_right`, `split_vertical`, `split_horizontal`, `close_window`, and `equalize`. Key values are one ASCII character or `ctrl+x`, `ctrl+shift+x`, `alt+x`, `alt+shift+x`, or `alt+ctrl+x` (for example `alt+=`); literal plus is `+` or `alt++`. Key sequences must be unique and may not prefix one another. Escape-prefixed Alt bindings retain the terminal's usual Escape-versus-Alt ambiguity.

Colors accept the standard names `reset`, `black`, `dark_grey`, `red`, `dark_red`, `green`, `dark_green`, `yellow`, `dark_yellow`, `blue`, `dark_blue`, `magenta`, `dark_magenta`, `cyan`, `dark_cyan`, `white`, and `grey`, or `#rrggbb`. Divider glyphs and the margin fill glyph must each occupy one printable terminal column. Margins retain their alternating glyph-and-space pattern, with configured foreground and background colors.

Buffer-line focused styling applies to the buffer in the focused rmux window; shown styling applies to buffers displayed in other visible windows; hidden styling applies to buffers not currently displayed. Buffer ordering and names remain shared session state. Bindings and colors belong to each attached client, so a new client reads its own config even when attaching to an existing session. The resize step is sent in the attach request and stored per client; it affects that client's resize shortcuts without changing other clients' settings. An older session server can still be attached to with the default 5% step; the client reports an actionable incompatibility if a different step is requested.

## Lifetimes

- Closing an **rmux window** only removes that view. Its buffer keeps running, even when no rmux window displays it.
- Closing a **buffer** with `Ctrl-W` stops that buffer's terminal process. If several windows display it, they all switch to a remaining buffer.
- Closing the last buffer ends the session. Exiting the last buffer's shell has the same effect.
- The last rmux window stays open; `Alt-W` cannot close it. This keeps the session available while buffers remain.
- Disconnecting or closing an outer terminal window detaches that client but leaves the session and buffers running. Reattach with `rmux attach NAME`.
- Sessions are processes on the host that owns them and do not survive that host's reboot.
## Shared views and sizing

All attached terminal windows show the same rmux split layout, focus, and buffer changes. Splitting copies the focused buffer into the new rmux window; switching a buffer in one rmux window does not change the buffer shown in other rmux windows.

A buffer displayed in multiple windows is rendered at the smallest available rows and columns across all of those panes and attached terminal clients. In a larger pane, rmux centers that buffer screen and fills the unused area with a background pattern. Resizing a client, changing a split or buffer view, attaching, and detaching clients can change the buffer's dimensions and redraw its views.
