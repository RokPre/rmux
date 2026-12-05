# Input prediction

rmux can render a local prediction of supported Vim-mode cursor, selection, and search actions before the session server's authoritative state arrives. This can reduce the visible response delay on a slow connection. Prediction does not change the bytes sent to the application or make the server state speculative.

## Scope and safety

Prediction is enabled by default for local and remote clients. The persistent status at the right end of the top line shows `Predict active` (or compact `P:act`) when prediction is currently usable, `Predict unavailable` (or `P:n/a`) when enabled but not currently usable, and `Predict off` (or `P:off`) when disabled. In Normal, Visual, and Operator contexts, `Alt-P` toggles prediction. Change the key with `prediction_toggle` in `[bindings]` in the client config. The status appears when the terminal is at least three rows tall and the top line has room; during a prompt, it shares the line only when the prompt and status both fit.

Prediction replays supported Vim input against a bounded, row-backed view. Common examples include Normal-mode cursor motions and scrolling (`h/j/k/l`, word and line motions, `gg`/`G`, visible-row motions, `K`/`J`, and page/half-page scrolling), transitions into Insert or Visual mode, Visual selection changes (`v`, `V`, `Ctrl-v`, `o`, `t`), and search prompt editing/navigation (`/`, `?`, query characters, Backspace, Enter/Escape, and match navigation with `n`/`N` or `,`/`;`). Insert-mode navigation can be predicted when its negotiated continuation supports it. The exact eligible set depends on the mode, key sequence, matching server continuation, and available row data; unsupported sequences stop the preview rather than guessing. The server remains authoritative for mode, cursor, selection, search results, and yanks. Input is sent to the server once, unchanged. A yank is never carried out locally as a prediction: the server computes selected text and returns it for the client to copy to the X11 clipboard and primary selection (`xclip` is required).

Prediction is unavailable or suspended while application control is active, on the alternate screen, when the client/server do not negotiate a compatible continuation, or when the authoritative checkpoint, viewport, or required row data is missing or stale. Insert and other modes/keys are eligible only where the negotiated continuation explicitly supports them. It also suspends on context/focus change, resize, an unsupported key sequence, causal uncertainty, or the bounded pending-input limit. The preview is cleared while rmux waits for acknowledgement and fresh authoritative state; ordinary input continues to the server. If a motion/search needs older rows, the client fetches them lazily in chunks of up to 64 rows. The client caches at most 2,000 fetched history rows per buffer; the current screen is separate, and there is no shared global history-cache limit. The server retains at most 2,000 scrollback rows per buffer, in addition to the current screen. Missing or stale rows suspend prediction until consistent history is available; navigation cannot reach scrollback the session no longer retains.

For remote prediction testing, build both the local client and the remote `rmux` executable from the worktree under test, and start a **new uniquely named remote session** after both builds. Remote commands ask SSH to run `rmux` from the remote account's `PATH`; an already-running session keeps the server process it started with, so rebuilding alone does not update that session. Keep the existing installed binary untouched: build in a dedicated remote worktree (`ssh HOST 'cd /path/to/rmux-worktree && cargo build'`) and arrange the remote SSH command environment to resolve `rmux` to that worktree's `target/debug/rmux` (when forwarding `PATH`, the remote SSH server must accept that environment variable). Verify the resolution with `ssh HOST 'command -v rmux'` and `ssh HOST 'rmux --version'`. From the local worktree, build the local client with `cargo build`, then run `target/debug/rmux new HOST:predict-test-UNIQUE` and attach with `target/debug/rmux attach HOST:predict-test-UNIQUE` as needed. Use a disposable session name, and close it when finished. If SSH resolves an older server binary, the client uses the older v2 compatibility path and prediction may be unavailable; that does not test the new server implementation.

## Safe local latency comparison

These steps use the debug binary and fresh private runtime directories. They do not install rmux, connect to a configured remote host, or attach to or stop any existing session. Use three terminal windows on the same local computer. Do not reuse a runtime directory that contains sessions. Runtime isolation applies only to sessions and sockets: clients still read the usual rmux config from `~/.config/rmux/config.toml` or `$XDG_CONFIG_HOME/rmux/config.toml`. If those keys are rebound, use the configured keys for the comparison.

In Terminal 1, from the rmux source directory, build and create an isolated session. Keep this terminal open:

```sh
cargo build
runtime=$(mktemp -d "${TMPDIR:-/tmp}/rmux-predict-runtime.XXXXXX")
chmod 700 "$runtime"
printf 'Private session runtime: %s\n' "$runtime"
XDG_RUNTIME_DIR="$runtime" target/debug/rmux new predict-latency
```

The session starts an interactive shell. At its prompt, run a command that leaves a visible navigation target:

```sh
printf 'prediction target one\nprediction target two\nprediction target three\n'
```

In Terminal 2, change to the rmux source directory (`cd /path/to/rmux`) and set `runtime` to the exact path printed by Terminal 1. Set up a separate client runtime and relay listener. The upstream path points only to the new session socket; the relay refuses to overwrite an existing listener path.

```sh
cd /path/to/rmux
runtime=/tmp/rmux-predict-runtime.REPLACE_WITH_PRINTED_PATH
client_runtime=$(mktemp -d "${TMPDIR:-/tmp}/rmux-predict-client.XXXXXX")
chmod 700 "$client_runtime"
printf 'Private client runtime: %s\n' "$client_runtime"
mkdir -m 700 -p "$client_runtime/rmux-v2/sessions"
python3 scripts/relay_core.py \
  --listen "$client_runtime/rmux-v2/sessions/predict-latency.sock" \
  --upstream "$runtime/rmux-v2/sessions/predict-latency.sock" \
  --client-to-server-ms 80 --server-to-client-ms 120
```

Leave the relay running in Terminal 2; its `relay ... -> ...` line confirms it is ready. In Terminal 3, change to the source directory, set both runtime paths to the exact paths printed in Terminals 1 and 2, then attach directly:

```sh
cd /path/to/rmux
runtime=/tmp/rmux-predict-runtime.REPLACE_WITH_PRINTED_PATH
client_runtime=/tmp/rmux-predict-client.REPLACE_WITH_PRINTED_PATH
XDG_RUNTIME_DIR="$runtime" target/debug/rmux attach predict-latency
```

For each run, enter Normal mode with `Alt-Escape`, press `gg` to reset the cursor to the oldest retained row, and wait about one second for that authoritative position to settle. The default-on client should show `Predict active` (or compact `P:act`); if it shows `Predict unavailable` (`P:n/a`), note that state rather than treating it as a valid prediction-on run. Press `j` five times and wait for the delayed cursor to settle. Then press `Alt-P` once to turn prediction off (the status should read `Predict off` or `P:off`) and repeat the reset, wait, and five `j` presses. Keep the same terminal size and key sequence.

To compare through the relay, close Terminal 3's window to detach the client and open a replacement Terminal 3. Change to the source directory again, set the same two runtime paths, and run:

```sh
cd /path/to/rmux
runtime=/tmp/rmux-predict-runtime.REPLACE_WITH_PRINTED_PATH
client_runtime=/tmp/rmux-predict-client.REPLACE_WITH_PRINTED_PATH
XDG_RUNTIME_DIR="$client_runtime" target/debug/rmux attach predict-latency
```

The replacement Terminal 3 is a new client and starts with prediction enabled. Confirm the status reads `Predict active` (or compact `P:act`), then perform the same `Alt-Escape`, `gg`, one-second wait, and five `j` presses. Press `Alt-P` once to turn prediction off and repeat the sequence. The relay adds the requested minimum delay to each stream read chunk in each direction, not a fixed end-to-end round trip time or bandwidth cap. For example, 80 ms client-to-server plus 120 ms server-to-client does not mean every action takes exactly 200 ms: chunking, buffering, scheduling, and the terminal also affect the observation. Prediction can make eligible local cursor feedback appear before the delayed authoritative response.

## Prediction diagnostics

Prediction diagnostics are opt-in. Set `RMUX_DEBUG_LOG` to a new private file path in the environment of the client and, for a session server's diagnostics, when creating that server. The log is append-only and created with owner-only permissions; existing log files are not truncated. Use a private directory and fresh file names:

```sh
log_dir=$(mktemp -d "${TMPDIR:-/tmp}/rmux-predict-log.XXXXXX")
chmod 700 "$log_dir"
runtime=$(mktemp -d "${TMPDIR:-/tmp}/rmux-predict-server.XXXXXX")
chmod 700 "$runtime"
printf 'Private log directory: %s\nPrivate server runtime: %s\n' "$log_dir" "$runtime"
RMUX_DEBUG_LOG="$log_dir/server.log" XDG_RUNTIME_DIR="$runtime" target/debug/rmux new predict-debug-UNIQUE
```

In another terminal, set `log_dir` and `runtime` to the exact printed paths, then attach with `XDG_RUNTIME_DIR="$runtime" RMUX_DEBUG_LOG="$log_dir/client.log" target/debug/rmux attach predict-debug-UNIQUE`. Do not reuse a session name: `new` must start a new server process for its logging environment to take effect. Remove the private log and runtime directories only after the test and its processes have stopped.

Prediction-specific entries include `prediction_status reason=...` and `prediction_history reason=...` (plus causal-barrier entries). They report state/reason and identifiers such as buffer, input sequence, and screen epoch; prediction diagnostics do not log input bytes or query text. The server's stderr is also redirected to the selected log when the server is started with `RMUX_DEBUG_LOG`; that file may therefore contain other application/session diagnostic metadata. Do not share it without reviewing it first.

When finished, close Terminal 3, exit the isolated shell in Terminal 1, then stop the relay in Terminal 2 with `Ctrl-C`. To reclaim temporary storage, remove only the two exact private runtime directories printed during setup, and only after confirming the session and relay have stopped. Do not use wildcard paths or remove an existing runtime directory.
