# rmux

**Sessions and layout:** Create a session, manage buffers and split windows, and attach a second terminal to the same session.

![rmux sessions and layout demo: create and attach a session, manage buffers, and split windows](docs/rmux-sessions.gif)

**Vim mode:** Navigate and scroll through terminal output, select text, and search for matches.

![rmux Vim mode demo: move through terminal history, scroll, select text, and navigate search matches](docs/rmux-vim.gif)

**Remote sessions:** Create and attach a session over SSH. After both clients attach, the demo adds latency to show local Vim-mode prediction ahead of server-confirmed updates.

![rmux remote demo: create, list, and attach an SSH session, with Vim-mode prediction under artificial latency](docs/rmux-remote.gif)

**Session control:** Use `rmux ctl` from a separate terminal to manage buffers and windows without attaching.

![rmux control demo: a separate terminal creates and closes buffers and windows in an attached session](docs/rmux-ctl.gif)

rmux keeps named terminal sessions running independently of the terminal windows attached to them. Each session has one shared split layout and one or more independently running buffers.

The [OMP extension](contrib/rmux-omp.ts) exposes the rmux CLI as an agent tool.
Load it with `omp -e /path/to/rmux/contrib/rmux-omp.ts`; `rmux` must be on
OMP's `PATH`. Use `new --detached` to create a session without a terminal.

See the [full guide](docs/README.md) for installation, keyboard controls, Vim navigation, and configuration.
