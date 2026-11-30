# Input prediction

rmux can render a local prediction of supported Vim-mode cursor and search actions before the session server's authoritative state arrives. This reduces the visible response delay on a slow connection; it does not change which input is sent to the application or make the server state speculative.

## Scope and safety

The label at the right end of the top line reads `Predict on (active)` when prediction is currently usable, or `Predict on (inactive)` when it is enabled but cannot safely predict the current view. It is shown only when the terminal is tall and wide enough, so its absence alone does not indicate whether prediction is enabled. The key can be rebound with `prediction_toggle` in `[bindings]`.

When active, rmux predicts a bounded set of Vim-mode cursor motions, scrolling, Visual selection changes, and search editing/navigation. Input is still sent to the server once, unchanged. The server remains authoritative for the cursor, mode, selection, search results, and yanks; the client reconciles its preview against sequenced input acknowledgements and authoritative state revisions/checkpoints. A yank is never performed locally as a prediction: the server computes the selected text and sends it back for the local client to copy to the X11 clipboard and primary selection (`xclip` is required).

Prediction is deliberately limited to a coherent, supported view. It is inactive or suspended while application control is active, in Insert or other unsupported Vim modes, on the alternate screen, or when the client lacks a matching authoritative checkpoint and row data. It also stops speculating on an unsupported key sequence, context/focus change, resize, missing history, or bounded-queue limit. rmux clears the preview and waits for acknowledgement plus fresh authoritative state before resuming; ordinary input continues to the server. If needed, the client fetches retained history rows in bounded chunks on demand. Navigation cannot reach scrollback the session no longer retains (at most 2,000 scrollback rows per buffer, in addition to the current screen).

## Safe local latency comparison

These steps use the debug binary and a new, private runtime directory. They do not install rmux, connect to a configured remote host, or attach to or stop any existing session. Use three terminal windows on the same local computer. Do not reuse a runtime directory that contains sessions. Runtime isolation applies only to sessions and sockets: clients still read the usual rmux config from `~/.config/rmux/config.toml` or `$XDG_CONFIG_HOME/rmux/config.toml`. If those keys are rebound, use the configured keys for the comparison.

In Terminal 1, from the rmux source directory, build and create an isolated session. Keep this terminal open:

```sh
cargo build
runtime=$(mktemp -d "${TMPDIR:-/tmp}/rmux-predict-runtime.XXXXXX")
chmod 700 "$runtime"
printf 'Private session runtime: %s\n' "$runtime"
XDG_RUNTIME_DIR="$runtime" target/debug/rmux new predict-latency
```

The session starts an interactive shell. At its prompt, run a command that leaves a visible navigation target, for example:

```sh
printf 'prediction target one\nprediction target two\nprediction target three\n'
```

In Terminal 2, change to the rmux source directory (`cd /path/to/rmux`) and set `runtime` to the exact path printed by Terminal 1. Set up a separate client runtime and relay listener. The upstream path points only to the new session socket; the relay refuses to overwrite an existing listener path.

```sh
cd /path/to/rmux
runtime=/tmp/rmux-predict-runtime.REPLACE_WITH_PRINTED_PATH
client_runtime=$(mktemp -d "${TMPDIR:-/tmp}/rmux-predict-client.XXXXXX")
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

For each run, enter Normal mode with `Alt-Escape`, press `gg` to reset the cursor to the oldest retained row, and wait about one second for that authoritative position to settle. Then press `j` five times. Do this first with prediction off, then press `Alt-P` and repeat the reset, wait, and five `j` presses with prediction on. `Predict on (active)` indicates the preview is usable. Wait for the delayed cursor to settle before judging each run. Keep the same terminal size and key sequence.

To compare through the relay, close Terminal 3's window to detach the client and open a replacement Terminal 3. Change to the source directory again, set the same two runtime paths, and run:

```sh
cd /path/to/rmux
runtime=/tmp/rmux-predict-runtime.REPLACE_WITH_PRINTED_PATH
client_runtime=/tmp/rmux-predict-client.REPLACE_WITH_PRINTED_PATH
XDG_RUNTIME_DIR="$client_runtime" target/debug/rmux attach predict-latency
```

Repeat the same `Alt-Escape`, `gg`, one-second wait, and five `j` presses, first with prediction off and then on with `Alt-P`. The relay adds the requested minimum delay to each stream read chunk in each direction, not a fixed end-to-end round trip time or bandwidth cap. For example, 80 ms client-to-server plus 120 ms server-to-client does not mean every action takes exactly 200 ms: chunking, buffering, scheduling, and the terminal also affect the observation. Prediction can make eligible local cursor feedback appear before the delayed authoritative response.

When finished, close Terminal 3, exit the isolated shell in Terminal 1, then stop the relay in Terminal 2 with `Ctrl-C`. To reclaim temporary storage, remove only the two exact private runtime directories printed during setup, and only after confirming the session and relay have stopped. Do not use wildcard paths or remove an existing runtime directory.
