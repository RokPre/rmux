# TODOs

- [ ] TODO: Add configurable per-window borders and gaps [window_borders](#window_borders)
- [ ] TODO: Polish for 1.0.0 release [polish_1_0](#polish_1_0)
  - [ ] TODO: Improve current mode indicator [mode_indicator](#mode_indicator)
  - [ ] TODO: Return to insert mode when scrolling to the bottom [scroll_bottom_insert](#scroll_bottom_insert)
    - [ ] TODO: Deliver scrolling-to-Insert behavior [bottom_change](#bottom_change)
      - [ ] TODO: Implement and verify scrolling-to-Insert behavior [bottom_work](#bottom_work)
        - [ ] TODO: Switch Normal mode to Insert after scrolling down to the live bottom [bottom_transition](#bottom_transition)
        - [ ] TODO: Keep immediate input synchronized across the bottom transition [bottom_input_sync](#bottom_input_sync)
        - [ ] TODO: Add tests for wheel and keyboard bottom transitions and mode preservation [bottom_mode_tests](#bottom_mode_tests)
        - [ ] TODO: Add tests for immediate typing and client-server synchronization at the bottom [bottom_sync_tests](#bottom_sync_tests)
        - [ ] TODO: Update user-facing scrolling behavior documentation [bottom_docs](#bottom_docs)
        - [ ] TODO: Update the package version for the scrolling behavior change [bottom_version](#bottom_version)

## window_borders

- Scope: coordinated
- Dependency: configuration

Add optional individual borders around rmux windows, with configurable characters and distinct focused and unfocused colors, plus configurable gaps between adjacent borders or dividers. Preserve the existing single-divider layout as the default. Ensure borders and gaps are reflected consistently in rendering and shared buffer sizing, including small windows and multiple differently sized clients. Revisit and update border configuration when the implementation is designed.

## polish_1_0

- Children: mode_indicator & scroll_bottom_insert

Polish rmux in preparation for the 1.0.0 release.

## mode_indicator

Make the current mode easier to identify, possibly by changing the color of the buffer line.

## scroll_bottom_insert

- Scope: coordinated
- Difficulty: 5 kyu
- Role: material
- Children: bottom_change

When a mouse-wheel or keyboard downward scroll in Normal mode reaches the live bottom, switch to Insert so subsequent typing reaches the application. Remain in Normal above the bottom, preserve Visual selections and Search behavior, and keep client prediction and authoritative server state consistent. Scope spans shared Vim state, client input handling, tests, and affected user documentation. Difficulty reflects the timing-sensitive client/server input path. No new task dependencies.

## bottom_change

- Role: composite
- Scope: coordinated
- Difficulty: 5 kyu
- Children: bottom_work

One coherent commit containing the behavior, new regression tests, documentation, and version update.

## bottom_work

- Role: molecule
- Scope: coordinated
- Difficulty: 5 kyu
- Children: bottom_transition & bottom_input_sync & bottom_mode_tests & bottom_sync_tests & bottom_docs & bottom_version

Implement the shared Normal-to-Insert transition and synchronized input, add new regression tests, and update documentation and version together for review.

## bottom_transition

- Role: atomic

After a downward mouse-wheel or keyboard scroll in Normal mode reaches the live bottom, switch the buffer to Insert mode. Stay in Normal while history remains above the live view; do not make Visual or Search switch to Insert. Preserve existing behavior when scrolling up.

## bottom_input_sync

- Role: atomic

Ensure the client input decoder, local prediction, and authoritative server handle the bottom-to-Insert transition consistently, including typing immediately after the scroll before server acknowledgement. Use the existing sequencing and reconciliation mechanisms.

## bottom_mode_tests

- Role: atomic

Add regression tests for mouse-wheel and keyboard scrolling: reaching and overshooting the live bottom from Normal enters Insert; stopping above it remains Normal; Visual selection and Search behavior are preserved; scrolling up retains its existing behavior.

## bottom_sync_tests

- Role: atomic

Add regression tests that scroll to the bottom and immediately type, verifying the input reaches the application and client prediction and server state converge. Cover the relevant prediction and acknowledgement timing paths.

## bottom_docs

- Role: atomic

Update the user-facing Vim navigation documentation to explain that downward mouse-wheel and keyboard scrolling from Normal returns to Insert at the live bottom, while Visual and Search do not automatically switch modes.

## bottom_version

- Role: atomic

Update the rmux package version in Cargo.toml according to the repository Semantic Versioning policy for the delivered backward-compatible behavior change, and update any affected version artifacts.

# DONEs

- [x] DONE: Deliver persistent rmux sessions [rmux](#rmux)
  - [x] DONE: Implement and integrate rmux [delivery](#delivery)
    - [x] DONE: Build and verify the Bash CLI [cli](#cli)
      - [x] DONE: Choose private runtime socket storage [runtime](#runtime)
      - [x] DONE: Parse and validate CLI arguments [arguments](#arguments)
      - [x] DONE: Implement safe socket liveness handling [liveness](#liveness)
      - [x] DONE: Implement session commands [sessions](#sessions)
      - [x] DONE: Test disconnect and reconnect [reconnect](#reconnect)
      - [x] DONE: Test live and stale sockets [stale](#stale)
      - [x] DONE: Test command and working directory [cwd](#cwd)
      - [x] DONE: Test attach-or-create behavior [up](#up)
      - [x] DONE: Test session exit and reuse [exit](#exit)
    - [x] DONE: Integrate and verify dotfiles launchers [integration](#integration)
      - [x] DONE: Make rmux available to launchers [path](#path)
      - [x] DONE: Switch the terminal launcher [terminal](#terminal)
      - [x] DONE: Switch the OMP launcher [omp](#omp)
      - [x] DONE: Test the real launcher paths [launcher_test](#launcher_test)
      - [x] DONE: Document rmux usage [docs](#docs)

- [x] DONE: Deliver named session termination [kill_feature](#kill_feature)
  - [x] DONE: Implement session termination [kill_change](#kill_change)
    - [x] DONE: Build and verify the kill command [kill_session](#kill_session)
      - [x] DONE: Determine safe termination mechanism [kill_method](#kill_method)
      - [x] DONE: Implement the kill command [kill_command](#kill_command)
      - [x] DONE: Update command usage [kill_usage](#kill_usage)
      - [x] DONE: Test terminating a live session [kill_live_test](#kill_live_test)
      - [x] DONE: Test attached clients and isolation [kill_clients_test](#kill_clients_test)
      - [x] DONE: Test termination error cases [kill_errors_test](#kill_errors_test)
      - [x] DONE: Test session lifecycle races [kill_race_test](#kill_race_test)

- [x] DONE: Select or create sessions in both launchers [session_picker](#session_picker)
  - [x] DONE: Deliver session selection for both launchers [picker_delivery](#picker_delivery)
    - [x] DONE: Implement and verify session selection [picker_work](#picker_work)
      - [x] DONE: Identify current session naming and creation [picker_naming](#picker_naming)
      - [x] DONE: List existing rmux sessions [picker_list](#picker_list)
      - [x] DONE: Filter sessions for the selected checkout [picker_filter](#picker_filter)
      - [x] DONE: Create a clean session when none exists [picker_empty](#picker_empty)
      - [x] DONE: Offer existing sessions and new session [picker_choice](#picker_choice)
      - [x] DONE: Create an additional suffixed session [picker_new](#picker_new)
      - [x] DONE: Verify both launcher workflows [picker_verify](#picker_verify)

- [x] DONE: Deliver interactive rmux sessions [interactive_mux](#interactive_mux)
  - [x] DONE: Decide the interactive architecture [design_stage](#design_stage)
    - [x] DONE: Determine the implementation architecture [architecture](#architecture)
      - [x] DONE: Inspect the existing CLI and launcher contracts [inspect_contract](#inspect_contract)
      - [x] DONE: Assess terminal emulation and multiplexer implementation options [assess_engines](#assess_engines)
      - [x] DONE: Assess whether dtach can support the required session model [assess_dtach](#assess_dtach)
      - [x] DONE: Inspect st key mappings and window-manager interception [inspect_st_keys](#inspect_st_keys)
      - [x] DONE: Choose the session, client and terminal architecture [select_design](#select_design)
  - [x] DONE: Deliver persistent session and buffer runtime [runtime_stage](#runtime_stage)
    - [x] DONE: Implement named session runtime [session_runtime](#session_runtime)
      - [x] DONE: Implement existing new, up, attach, ls and kill commands [preserve_cli](#preserve_cli)
      - [x] DONE: Create the persistent session process [session_server](#session_server)
      - [x] DONE: Connect an interactive client to a named session [client_attach](#client_attach)
      - [x] DONE: Keep the session running when a terminal disconnects [client_detach](#client_detach)
      - [x] DONE: Track simultaneous attached terminal clients [attachment_tracking](#attachment_tracking)
      - [x] DONE: Clean up session resources after session termination [session_cleanup](#session_cleanup)
      - [x] DONE: Adapt affected terminal and OMP launchers to the new runtime [launcher_migration](#launcher_migration)
    - [x] DONE: Implement terminal buffers [buffer_runtime](#buffer_runtime)
      - [x] DONE: Start a terminal program for a new buffer [buffer_process](#buffer_process)
      - [x] DONE: Maintain the terminal screen state for each buffer [terminal_state](#terminal_state)
      - [x] DONE: Keep an undisplayed buffer running [hidden_buffer](#hidden_buffer)
      - [x] DONE: Maintain the ordered buffer list [buffer_order](#buffer_order)
      - [x] DONE: Terminate the selected buffer and its program [buffer_close](#buffer_close)
      - [x] DONE: Remove a buffer when its program exits [buffer_exit](#buffer_exit)
      - [x] DONE: End the session when its last buffer closes [final_buffer](#final_buffer)
  - [x] DONE: Deliver shared interactive views [interface_stage](#interface_stage)
    - [x] DONE: Implement shared rmux windows [window_layout](#window_layout)
      - [x] DONE: Display the initial buffer in one rmux window [initial_window](#initial_window)
      - [x] DONE: Split a window vertically showing its existing buffer [vertical_split](#vertical_split)
      - [x] DONE: Split a window horizontally showing its existing buffer [horizontal_split](#horizontal_split)
      - [x] DONE: Close an rmux window without closing its buffer [close_window](#close_window)
      - [x] DONE: Ignore window-close requests for the final rmux window [last_window](#last_window)
      - [x] DONE: Move focus between adjacent windows by direction [focus_window](#focus_window)
      - [x] DONE: Move the focused window in the requested direction [move_window](#move_window)
      - [x] DONE: Resize the focused window in the requested direction [resize_window](#resize_window)
      - [x] DONE: Switch the focused window to the previous or next buffer [switch_buffer](#switch_buffer)
      - [x] DONE: Move the focused buffer left or right in the buffer list [reorder_buffer](#reorder_buffer)
      - [x] DONE: Show a newly created buffer in the focused window [new_buffer_view](#new_buffer_view)
      - [x] DONE: Replace a closed buffer in every window displaying it [closed_buffer_views](#closed_buffer_views)
    - [x] DONE: Render shared sessions across attached terminals [presentation](#presentation)
      - [x] DONE: Render the shared window layout for each attached terminal [render_layout](#render_layout)
      - [x] DONE: Render the ordered buffer line with the focused buffer identified [buffer_line](#buffer_line)
      - [x] DONE: Compute each displayed buffer size from the minimum view width and height across all clients [buffer_geometry](#buffer_geometry)
      - [x] DONE: Notify the buffer program when its terminal size changes [notify_resize](#notify_resize)
      - [x] DONE: Center each buffer screen within a larger rmux window [centered_view](#centered_view)
      - [x] DONE: Fill unused window space with a background pattern [background_pattern](#background_pattern)
      - [x] DONE: Recalculate buffer sizes when views, attachments or terminal sizes change [geometry_updates](#geometry_updates)
      - [x] DONE: Propagate shared layout, focus and buffer changes to all attached clients [shared_redraw](#shared_redraw)
    - [x] DONE: Implement interactive keyboard controls [input_controls](#input_controls)
      - [x] DONE: Choose a distinguishable input encoding and application key-passthrough policy [key_protocol](#key_protocol)
      - [x] DONE: Bind Ctrl-T and Ctrl-W to buffer creation and closure [buffer_keys](#buffer_keys)
      - [x] DONE: Bind Ctrl-H and Ctrl-L to buffer navigation [buffer_navigation_keys](#buffer_navigation_keys)
      - [x] DONE: Bind Ctrl-Shift-H and Ctrl-Shift-L to buffer reordering [buffer_move_keys](#buffer_move_keys)
      - [x] DONE: Bind Alt-V and Alt-B to vertical and horizontal splits [window_split_keys](#window_split_keys)
      - [x] DONE: Bind Alt-W to closing an rmux window [window_close_key](#window_close_key)
      - [x] DONE: Bind Alt-H, J, K and L to directional window focus [window_focus_keys](#window_focus_keys)
      - [x] DONE: Bind Alt-Shift directional keys to window movement [window_move_keys](#window_move_keys)
      - [x] DONE: Bind Alt-Ctrl directional keys to window resizing [window_size_keys](#window_size_keys)
      - [x] DONE: Update st key handling if the chosen bindings require it [st_integration](#st_integration)
    - [x] DONE: Add user-visible names for terminal buffers [buffer_rename](#buffer_rename)
      - [x] DONE: Track display names alongside buffer IDs [buffer_name_state](#buffer_name_state)
      - [x] DONE: Rename the active buffer with Ctrl-R [rename_buffer_key](#rename_buffer_key)
    - [x] DONE: Equalize the sizes of rmux windows [equalize_windows](#equalize_windows)
      - [x] DONE: Rebalance split ratios across visible windows [equalize_layout](#equalize_layout)
      - [x] DONE: Bind window equalization to Alt+= [equalize_key](#equalize_key)
  - [x] DONE: Verify and document the delivered interface [acceptance_stage](#acceptance_stage)
    - [x] DONE: Verify the complete interactive contract [verification](#verification)
      - [x] DONE: Verify the existing CLI creation, attachment, listing and kill behavior [verify_cli](#verify_cli)
      - [x] DONE: Verify the real terminal and OMP launcher paths [verify_launchers](#verify_launchers)
      - [x] DONE: Verify session and buffers survive terminal disconnect and reattach [verify_detach](#verify_detach)
      - [x] DONE: Verify a hidden buffer keeps running and can be displayed again [verify_hidden](#verify_hidden)
      - [x] DONE: Verify both split directions initially show the same live buffer [verify_splits](#verify_splits)
      - [x] DONE: Verify switching one rmux window leaves another window buffer unchanged [verify_independent_switch](#verify_independent_switch)
      - [x] DONE: Verify closing windows preserves buffers and the last window stays open [verify_window_close](#verify_window_close)
      - [x] DONE: Verify buffer closure updates all views and the last buffer ends the session [verify_buffer_close](#verify_buffer_close)
      - [x] DONE: Verify buffer line navigation and reordering [verify_buffer_line](#verify_buffer_line)
      - [x] DONE: Verify directional window focus, movement and resizing [verify_window_controls](#verify_window_controls)
      - [x] DONE: Verify two attachments share layout, focus and actions [verify_shared_clients](#verify_shared_clients)
      - [x] DONE: Verify minimum buffer dimensions across views and differently sized clients [verify_shared_size](#verify_shared_size)
      - [x] DONE: Verify centered screen placement and background in larger views [verify_centering](#verify_centering)
      - [x] DONE: Verify application dimensions update after resize, view changes and detach [verify_resize_events](#verify_resize_events)
      - [x] DONE: Verify the agreed key combinations through the actual st and i3 path [verify_keys](#verify_keys)
      - [x] DONE: Verify non-rmux input reaches interactive terminal applications [verify_application_input](#verify_application_input)
      - [x] DONE: Check whether rmux needs the custom st key patch [verify_st_patch](#verify_st_patch)
      - [x] DONE: Verify buffer rename behavior [verify_buffer_rename](#verify_buffer_rename)
      - [x] DONE: Verify rmux window equalization [verify_equalize](#verify_equalize)
      - [x] DONE: Verify Atuin cursor-position queries [verify_atuin](#verify_atuin)
      - [x] DONE: Verify first pane text colors [verify_pane_color](#verify_pane_color)
    - [x] DONE: Update user-facing usage [usage_docs](#usage_docs)
      - [x] DONE: Document session, buffer and rmux window terminology [document_terms](#document_terms)
      - [x] DONE: Document the supported keyboard controls and conflicts [document_controls](#document_controls)
      - [x] DONE: Document session, buffer and window lifetime behavior [document_lifecycle](#document_lifecycle)
      - [x] DONE: Document shared attachments and buffer sizing [document_views](#document_views)

- [x] DONE: Add --version and -v flags [version_flags](#version_flags)

- [x] DONE: Add user configuration for rmux [configuration](#configuration)
  - [x] DONE: Load TOML configuration with defaults [config_loading](#config_loading)
    - [x] DONE: Define configuration types and defaults [config_schema](#config_schema)
    - [x] DONE: Locate the configuration file [config_path](#config_path)
    - [x] DONE: Read the configuration file [config_read](#config_read)
    - [x] DONE: Parse TOML into configuration [config_parse](#config_parse)
    - [x] DONE: Validate configuration values [config_validate](#config_validate)
    - [x] DONE: Test configuration loading and errors [config_load_tests](#config_load_tests)
    - [x] DONE: Load configuration when rmux starts [config_startup](#config_startup)
    - [x] DONE: Test configuration across session startup and attachment [config_start_tests](#config_start_tests)
  - [x] DONE: Configure rmux keybindings [config_keys](#config_keys)
    - [x] DONE: Define keybinding syntax [keys_syntax](#keys_syntax)
    - [x] DONE: Parse configured keybindings [keys_parse](#keys_parse)
    - [x] DONE: Apply configured keybindings [keys_apply](#keys_apply)
    - [x] DONE: Test configurable keybindings [keys_tests](#keys_tests)
  - [x] DONE: Configure buffer-line colors [config_buffer_colors](#config_buffer_colors)
    - [x] DONE: Identify buffer visibility states [buffer_color_states](#buffer_color_states)
    - [x] DONE: Render configured buffer-line colors [buffer_color_render](#buffer_color_render)
    - [x] DONE: Test buffer-line colors [buffer_color_tests](#buffer_color_tests)
  - [x] DONE: Configure existing window dividers [config_dividers](#config_dividers)
    - [x] DONE: Render configured divider styles [divider_style](#divider_style)
    - [x] DONE: Test divider styles [divider_tests](#divider_tests)
  - [x] DONE: Configure unused-space fill [config_margin](#config_margin)
    - [x] DONE: Render configured margin fill [margin_style](#margin_style)
    - [x] DONE: Test margin fill [margin_tests](#margin_tests)
  - [x] DONE: Configure window resize step [config_resize](#config_resize)
    - [x] DONE: Apply configured window resize step [resize_apply](#resize_apply)
    - [x] DONE: Test configurable resize step [resize_tests](#resize_tests)
  - [x] DONE: Document user configuration [config_docs](#config_docs)
- [x] DONE: Configure buffer-line prefixes and suffixes [buffer_line_markers](#buffer_line_markers)
- [x] DONE: Investigate OMP multiline paste submission [omp_paste_submission](#omp_paste_submission)

- [x] DONE: Add word editing to buffer rename [rename_word_editing](#rename_word_editing)

- [x] DONE: Investigate OMP crash on resize [omp_resize_crash](#omp_resize_crash)
- [x] DONE: Add buffer-scoped Vim mode matching st [vim_mode](#vim_mode)
  - [x] DONE: Establish terminal and OMP behavior [vim_research](#vim_research)
    - [x] DONE: Investigate reference and OMP behavior [vim_observe](#vim_observe)
      - [x] DONE: Catalog reference Vim interactions [vim_reference](#vim_reference)
      - [x] DONE: Inspect the OMP re-render command [omp_replay](#omp_replay)
      - [x] DONE: Trace OMP terminal output safely [omp_trace](#omp_trace)
    - [x] DONE: Choose history and control designs [vim_design](#vim_design)
      - [x] DONE: Choose history and view representation [vim_history_design](#vim_history_design)
      - [x] DONE: Choose application control mechanism [vim_control_design](#vim_control_design)
  - [x] DONE: Make buffer history available for navigation [vim_history](#vim_history)
    - [x] DONE: Implement and verify buffer history [history_work](#history_work)
      - [x] DONE: Retain 2,000 rows of buffer history [history_capacity](#history_capacity)
      - [x] DONE: Expose historical buffer rows [history_access](#history_access)
      - [x] DONE: Maintain a shared buffer viewport [history_views](#history_views)
      - [x] DONE: Handle history changes during navigation [history_lifecycle](#history_lifecycle)
      - [x] DONE: Verify buffer history behavior [history_verify](#history_verify)
  - [x] DONE: Implement buffer-scoped mode transitions [vim_transitions](#vim_transitions)
    - [x] DONE: Implement and verify mode transitions [transitions_work](#transitions_work)
      - [x] DONE: Implement mode entry shortcuts [vim_entry](#vim_entry)
      - [x] DONE: Implement Normal mode exits [vim_exit](#vim_exit)
      - [x] DONE: Implement Visual mode entry [visual_entry](#visual_entry)
      - [x] DONE: Implement Visual cancellation [visual_escape](#visual_escape)
      - [x] DONE: Verify mode transitions and passthrough [transitions_verify](#transitions_verify)
  - [x] DONE: Implement reference-style navigation [vim_navigation](#vim_navigation)
    - [x] DONE: Implement and verify navigation [navigation_work](#navigation_work)
      - [x] DONE: Implement cursor motions and counts [vim_motions](#vim_motions)
      - [x] DONE: Implement viewport scrolling [vim_scrolling](#vim_scrolling)
      - [x] DONE: Render navigation feedback [vim_feedback](#vim_feedback)
      - [x] DONE: Verify navigation behavior [navigation_verify](#navigation_verify)
  - [x] DONE: Implement interactive history search [vim_search](#vim_search)
    - [x] DONE: Design and implement search [search_work](#search_work)
      - [x] DONE: Define search inside Visual mode [search_visual_design](#search_visual_design)
      - [x] DONE: Implement search prompt transitions [search_prompt](#search_prompt)
      - [x] DONE: Implement search and match navigation [search_matches](#search_matches)
      - [x] DONE: Verify search behavior [search_verify](#search_verify)
  - [x] DONE: Implement Visual selection and yank [vim_selection](#vim_selection)
    - [x] DONE: Implement and verify Visual selection [selection_work](#selection_work)
      - [x] DONE: Implement Visual selection ranges [selection_ranges](#selection_ranges)
      - [x] DONE: Render Visual selection [selection_render](#selection_render)
      - [x] DONE: Copy Visual selection [selection_yank](#selection_yank)
      - [x] DONE: Verify selection and copying [selection_verify](#selection_verify)
  - [x] DONE: Support application-controlled Vim bindings [vim_app_control](#vim_app_control)
    - [x] DONE: Implement application binding control [app_control_work](#app_control_work)
      - [x] DONE: Implement buffer-scoped binding control [app_control](#app_control)
      - [x] DONE: Integrate Neovim lifecycle [nvim_hook](#nvim_hook)
      - [x] DONE: Verify application binding isolation [app_control_verify](#app_control_verify)
  - [x] DONE: Validate and document the complete workflow [vim_acceptance](#vim_acceptance)
    - [x] DONE: Verify real terminal workflows [vim_end_to_end](#vim_end_to_end)
      - [x] DONE: Compare behavior with plain st [vim_compare](#vim_compare)
      - [x] DONE: Verify OMP chat navigation [omp_acceptance](#omp_acceptance)
      - [x] DONE: Verify Neovim and OMP isolation [nvim_acceptance](#nvim_acceptance)
    - [x] DONE: Document and version Vim mode [vim_release](#vim_release)
      - [x] DONE: Document Vim mode in repository docs [vim_docs](#vim_docs)
      - [x] DONE: Bump rmux version for Vim mode [vim_version](#vim_version)
  - [x] DONE: Make Vim bindings configurable [vim_config](#vim_config)
    - [x] DONE: Implement and verify configurable bindings [config_work](#config_work)
      - [x] DONE: Define Vim binding configuration [vim_config_design](#vim_config_design)
      - [x] DONE: Implement configurable Vim bindings [vim_config_impl](#vim_config_impl)
      - [x] DONE: Verify configurable Vim bindings [vim_config_verify](#vim_config_verify)
- [x] DONE: Manage remote rmux sessions over SSH [remote_sessions](#remote_sessions)
  - [x] DONE: Parse local and remote session addresses [remote_addresses](#remote_addresses)
    - [x] DONE: Implement and verify address parsing [address_work](#address_work)
      - [x] DONE: Reject colon and at-sign in session names [remote_names](#remote_names)
      - [x] DONE: Parse host and user-at-host session addresses [remote_parse](#remote_parse)
      - [x] DONE: Parse local and remote list destinations [remote_list_parse](#remote_list_parse)
      - [x] DONE: Test local and remote address parsing [remote_parse_tests](#remote_parse_tests)
  - [x] DONE: Manage session lifecycle on the remote host [remote_control](#remote_control)
    - [x] DONE: Prepare remote sessions and discover sockets [remote_prepare_work](#remote_prepare_work)
      - [x] DONE: Add remote create and attach-or-create without attaching [remote_prepare](#remote_prepare)
      - [x] DONE: Expose the remote session socket through existing runtime resolution [remote_socket_path](#remote_socket_path)
    - [x] DONE: Run remote lifecycle commands safely [remote_command_work](#remote_command_work)
      - [x] DONE: Safely transmit remote working directory and command arguments [remote_argv](#remote_argv)
      - [x] DONE: Dispatch remote list and kill through remote rmux [remote_commands](#remote_commands)
      - [x] DONE: Test remote lifecycle and argument handling [remote_control_tests](#remote_control_tests)
  - [x] DONE: Attach the local client through SSH [remote_tunnel](#remote_tunnel)
    - [x] DONE: Establish and reuse SSH connections [ssh_transport_work](#ssh_transport_work)
      - [x] DONE: Establish an authenticated SSH connection [ssh_connection](#ssh_connection)
      - [x] DONE: Reuse the authenticated SSH connection within an invocation [remote_connection_reuse](#remote_connection_reuse)
    - [x] DONE: Attach through a managed SSH forward [forward_work](#forward_work)
      - [x] DONE: Allow the local client to attach to a selected socket path [tunnel_client](#tunnel_client)
      - [x] DONE: Forward a private local socket to the remote session socket [tunnel_forward](#tunnel_forward)
      - [x] DONE: Determine when the SSH forward is usable [tunnel_ready](#tunnel_ready)
      - [x] DONE: Clean up the SSH forward when attachment ends [tunnel_cleanup](#tunnel_cleanup)
      - [x] DONE: Report SSH and forwarding failures without local fallback [tunnel_failures](#tunnel_failures)
      - [x] DONE: Test forwarded attachment and cleanup [tunnel_tests](#tunnel_tests)
  - [x] DONE: Verify the remote session workflow [remote_acceptance](#remote_acceptance)
    - [x] DONE: Verify remote and local workflows [remote_e2e_work](#remote_e2e_work)
      - [x] DONE: Verify remote new, up, attach, list and kill over SSH [remote_lifecycle_verify](#remote_lifecycle_verify)
      - [x] DONE: Verify remote sessions survive SSH disconnection [remote_detach_verify](#remote_detach_verify)
      - [x] DONE: Verify remote shared windows, Vim and local clipboard [remote_views_verify](#remote_views_verify)
      - [x] DONE: Verify remote failures never target local sessions [remote_failure_verify](#remote_failure_verify)
      - [x] DONE: Verify existing local session workflows [remote_local_verify](#remote_local_verify)
  - [x] DONE: Document and version remote session support [remote_release](#remote_release)
    - [x] DONE: Document and version the delivered feature [remote_release_work](#remote_release_work)
      - [x] DONE: Document remote session usage and prerequisites [remote_docs](#remote_docs)
      - [x] DONE: Update the package version for remote session support [remote_version](#remote_version)

- [x] DONE: Predict Vim interactions on rmux clients [input_prediction](#input_prediction)
  - [x] DONE: Define the safe prediction model [prediction_design](#prediction_design)
    - [x] DONE: Set prediction constraints [prediction_constraints](#prediction_constraints)
      - [x] DONE: Define prediction state and revision rules [prediction_invariants](#prediction_invariants)
      - [x] DONE: Define prediction side-effect boundaries [prediction_side_effects](#prediction_side_effects)
      - [x] DONE: Choose a shared prediction toggle [prediction_controls](#prediction_controls)
      - [x] DONE: Define capability compatibility [prediction_protocol](#prediction_protocol)
      - [x] DONE: Investigate a minimal safe history representation [history_representation](#history_representation)
  - [x] DONE: Build a nonblocking latency relay [latency_infrastructure](#latency_infrastructure)
    - [x] DONE: Implement isolated relay and traffic control [relay_core](#relay_core)
      - [x] DONE: Relay Unix sockets through isolated paths [latency_relay](#latency_relay)
      - [x] DONE: Delay both directions without blocking [latency_queues](#latency_queues)
      - [x] DONE: Add deterministic traffic gates [latency_gates](#latency_gates)
      - [x] DONE: Verify relay behavior and cleanup [latency_verify](#latency_verify)
  - [x] DONE: Synchronize initial and incremental authoritative state [prediction_state](#prediction_state)
    - [x] DONE: Transfer current state on attach [initial_attach](#initial_attach)
      - [x] DONE: Send current screen on attach [history_initial](#history_initial)
      - [x] DONE: Transfer required Vim continuation state [vim_state_transfer](#vim_state_transfer)
      - [x] DONE: Negotiate prediction support [state_compatibility](#state_compatibility)
    - [x] DONE: Maintain ordered incremental state [incremental_state](#incremental_state)
      - [x] DONE: Sync ordinary output and screen changes [history_changes](#history_changes)
      - [x] DONE: Order state, output, and acknowledgements [state_revisions](#state_revisions)
      - [x] DONE: Recover from missed updates and reconnect [state_recovery](#state_recovery)
      - [x] DONE: Synchronize resize changes [history_resize](#history_resize)
      - [x] DONE: Test attach and incremental state [state_tests](#state_tests)
      - [x] DONE: Measure incremental row-update traffic [row_bandwidth](#row_bandwidth)
  - [x] DONE: Implement end-to-end cursor prediction [vim_prediction](#vim_prediction)
    - [x] DONE: Predict simple cursor movement [cursor_prediction](#cursor_prediction)
      - [x] DONE: Reuse the existing Vim engine on client state [prediction_engine](#prediction_engine)
      - [x] DONE: Predict basic cursor motions [prediction_motion](#prediction_motion)
      - [x] DONE: Send original input to the server once [prediction_input_once](#prediction_input_once)
      - [x] DONE: Use one prediction toggle locally and remotely [prediction_ui_toggle](#prediction_ui_toggle)
      - [x] DONE: Test simple cursor prediction [prediction_unit_tests](#prediction_unit_tests)
    - [x] DONE: Reconcile pending predictions with authority [prediction_reconcile](#prediction_reconcile)
      - [x] DONE: Track pending actions and context [pending_predictions](#pending_predictions)
      - [x] DONE: Confirm predictions by server revision [confirm_predictions](#confirm_predictions)
      - [x] DONE: Replay pending input after state changes [replay_predictions](#replay_predictions)
      - [x] DONE: Fallback on focus or ownership conflicts [conflict_fallback](#conflict_fallback)
      - [x] DONE: Prevent duplicate effects during replay [reconcile_effects](#reconcile_effects)
      - [x] DONE: Avoid jumps for matching confirmations [reconcile_redraw](#reconcile_redraw)
      - [x] DONE: Bound pending state and define fallback [prediction_bounds](#prediction_bounds)
      - [x] DONE: Test ACK, replay, conflict, and bounds [reconcile_tests](#reconcile_tests)
    - [x] DONE: Verify the cursor prediction cycle under latency [cursor_latency](#cursor_latency)
      - [x] DONE: Verify cursor feedback before server response [cursor_latency_feedback](#cursor_latency_feedback)
      - [x] DONE: Verify matching cursor confirmations do not jump [cursor_latency_match](#cursor_latency_match)
      - [x] DONE: Verify cursor conflicts and bounded fallback under delay [cursor_latency_conflicts](#cursor_latency_conflicts)
      - [x] DONE: Compare cursor prediction on and off under delay [cursor_latency_compare](#cursor_latency_compare)
  - [x] DONE: Add bounded lazy history for prediction [lazy_history](#lazy_history)
    - [x] DONE: Accumulate terminal history incrementally [history_accumulation](#history_accumulation)
      - [x] DONE: Accumulate history from terminal output [history_incremental](#history_incremental)
      - [x] DONE: Preserve row wrapping and cell fidelity [history_cells](#history_cells)
      - [x] DONE: Fetch missing history on demand [history_fetch](#history_fetch)
      - [x] DONE: Optionally prefetch nearby history [history_prefetch](#history_prefetch)
      - [x] DONE: Bound cache and define eviction [history_bounds](#history_bounds)
      - [x] DONE: Test lazy history fidelity and fallback [history_cache_tests](#history_cache_tests)
  - [x] DONE: Extend prediction to other Vim interactions [extended_prediction](#extended_prediction)
    - [x] DONE: Predict scrolling, counts, and modes [scroll_modes](#scroll_modes)
      - [x] DONE: Predict safe scrolling [prediction_scroll](#prediction_scroll)
      - [x] DONE: Predict count-prefixed motions [prediction_counts](#prediction_counts)
      - [x] DONE: Predict mode changes [prediction_modes](#prediction_modes)
      - [x] DONE: Test scroll/count/mode prediction [scroll_modes_tests](#scroll_modes_tests)
    - [x] DONE: Predict search with authoritative fallback [search_prediction](#search_prediction)
      - [x] DONE: Predict search prompts and navigation [prediction_search](#prediction_search)
      - [x] DONE: Test search latency and reconciliation [search_tests](#search_tests)
    - [x] DONE: Preview visual selection and yank safely [visual_yank](#visual_yank)
      - [x] DONE: Preview visual selection [prediction_visual](#prediction_visual)
      - [x] DONE: Preview yank feedback only [prediction_yank](#prediction_yank)
      - [x] DONE: Write confirmed yank once [prediction_clipboard](#prediction_clipboard)
      - [x] DONE: Test selection and yank under latency [visual_yank_tests](#visual_yank_tests)
  - [x] DONE: Verify prediction end to end [prediction_acceptance](#prediction_acceptance)
    - [x] DONE: Verify latency, output, and conflicts [latency_acceptance](#latency_acceptance)
      - [x] DONE: Verify feedback precedes delayed response [latency_responsiveness](#latency_responsiveness)
      - [x] DONE: Verify confirmations do not jump [latency_no_jumps](#latency_no_jumps)
      - [x] DONE: Test simultaneous-client conflicts [latency_conflicts](#latency_conflicts)
      - [x] DONE: Test prediction during terminal output [latency_output](#latency_output)
      - [x] DONE: Test truncation, alternate screen, resize, reconnect [latency_boundaries](#latency_boundaries)
    - [x] DONE: Verify effects, toggles, and existing workflows [effects_and_compat](#effects_and_compat)
      - [x] DONE: Test clipboard, PTY input, and app control [latency_effects](#latency_effects)
      - [x] DONE: Test prediction on/off locally and over SSH [latency_modes](#latency_modes)
      - [x] DONE: Test existing local and remote workflows [latency_existing](#latency_existing)
      - [x] DONE: Test explicit prediction and cache limits [latency_limits](#latency_limits)
      - [x] DONE: Compare prediction modes under delay [latency_compare](#latency_compare)
  - [x] DONE: Document and version prediction [prediction_release](#prediction_release)
    - [x] DONE: Prepare user-facing release artifacts [release_artifacts](#release_artifacts)
      - [x] DONE: Document prediction behavior and safety [prediction_docs](#prediction_docs)
      - [x] DONE: Document reproducible latency comparisons [latency_docs](#latency_docs)
      - [x] DONE: Update package version [prediction_version](#prediction_version)
  - [x] DONE: Address input prediction review feedback [prediction_review](#prediction_review)
    - [x] DONE: Make prediction toggle observable and reliable [feedback_toggle](#feedback_toggle)
      - [x] DONE: Handle toggle across pending mode transitions [toggle_context](#toggle_context)
      - [x] DONE: Display clear prediction status [toggle_status](#toggle_status)
      - [x] DONE: Verify toggle under latency and app control [toggle_verify](#toggle_verify)
    - [x] DONE: Predict available Vim interactions [feedback_motion](#feedback_motion)
      - [x] DONE: Inventory Vim interaction prediction coverage [motion_inventory](#motion_inventory)
      - [x] DONE: Predict Vim actions with the shared engine [motion_shared](#motion_shared)
      - [x] DONE: Verify Vim prediction against authority [motion_verify](#motion_verify)
    - [x] DONE: Fetch missing prediction history [feedback_history](#feedback_history)
      - [x] DONE: Fetch missing scrolling history [history_scroll_fix](#history_scroll_fix)
      - [x] DONE: Fetch missing motion target history [history_targets](#history_targets)
      - [x] DONE: Verify cache misses and reuse [feedback_history_verify](#feedback_history_verify)
      - [x] DONE: Keep retained history fetchable after terminal changes [history_identity_recovery](#history_identity_recovery)
      - [x] DONE: Retain history independently per buffer [history_buffer_retention](#history_buffer_retention)
      - [x] DONE: Resume prediction after history becomes available [history_prediction_recovery](#history_prediction_recovery)
      - [x] DONE: Add reproducible interactive shell history checks [history_shell_reproduction](#history_shell_reproduction)
      - [x] DONE: Verify repeated shell history navigation [history_shell_warm](#history_shell_warm)
    - [x] DONE: Verify and document prediction experience [feedback_acceptance](#feedback_acceptance)
      - [x] DONE: Verify Vim interactions under latency [action_latency](#action_latency)
      - [x] DONE: Assess optional prediction diagnostics [prediction_diagnostics](#prediction_diagnostics)
      - [x] DONE: Verify local and remote regression safety [feedback_regression](#feedback_regression)
      - [x] DONE: Update user-facing prediction guidance [feedback_docs](#feedback_docs)
      - [x] DONE: Reduce repeated search-state traffic [match_state_traffic](#match_state_traffic)
      - [x] DONE: Verify Visual-origin search reconciliation [visual_search_review](#visual_search_review)
      - [x] DONE: Verify remote prediction and PTY input [remote_pty_verification](#remote_pty_verification)
      - [x] DONE: Run final prediction acceptance checks [final_prediction_check](#final_prediction_check)
    - [x] DONE: Compose reviewed prediction changes [feedback_compose](#feedback_compose)
- [x] DONE: Deliver three focused README demos [demo_three_gifs](#demo_three_gifs)
  - [x] DONE: Deliver sessions and layout GIF [demo_sessions_composite](#demo_sessions_composite)
    - [x] DONE: Implement sessions and layout demo [demo_sessions_molecule](#demo_sessions_molecule)
      - [x] DONE: Adapt recording script for separate GIFs [demo_recorder](#demo_recorder)
      - [x] DONE: Record sessions and layout demo [demo_local](#demo_local)
      - [x] DONE: Integrate and verify sessions GIF [demo_sessions_readme](#demo_sessions_readme)
  - [x] DONE: Deliver Vim mode GIF [demo_vim_composite](#demo_vim_composite)
    - [x] DONE: Implement Vim mode demo [demo_vim_molecule](#demo_vim_molecule)
      - [x] DONE: Record Vim mode demo [demo_vim](#demo_vim)
      - [x] DONE: Integrate and verify Vim GIF [demo_vim_readme](#demo_vim_readme)
  - [x] DONE: Deliver remote sessions GIF [demo_remote_composite](#demo_remote_composite)
    - [x] DONE: Implement remote sessions and prediction demo [demo_remote_molecule](#demo_remote_molecule)
      - [x] DONE: Verify remote latency setup [demo_remote_latency](#demo_remote_latency)
      - [x] DONE: Record remote session and prediction demo [demo_remote](#demo_remote)
      - [x] DONE: Integrate and verify remote GIF [demo_remote_readme](#demo_remote_readme)

- [x] DONE: Control running sessions without attaching [session_ctl](#session_ctl)
  - [x] DONE: Send a one-shot control request to a named session [ctl_request](#ctl_request)
    - [x] DONE: Parse ctl session addresses and keep action arguments separate [ctl_address](#ctl_address)
    - [x] DONE: Define the one-shot ctl request and reply format [ctl_wire](#ctl_wire)
    - [x] DONE: Exchange one ctl request and reply on the existing session socket [ctl_socket](#ctl_socket)
    - [x] DONE: Route ctl requests without registering a client and reject a mismatched session name [ctl_dispatch](#ctl_dispatch)
    - [x] DONE: Route remote ctl through SSH while preserving arguments and exit status [ctl_ssh](#ctl_ssh)
    - [x] DONE: Report a lost reply as outcome unknown without retrying [ctl_reply_loss](#ctl_reply_loss)
    - [x] DONE: Verify requests for missing sessions never create or fall back to a local session [ctl_target_check](#ctl_target_check)
    - [x] DONE: Verify a lost reply reports uncertainty without a second request [ctl_loss_check](#ctl_loss_check)
  - [x] DONE: Report one snapshot of buffers, windows, focus and attachments [ctl_status](#ctl_status)
    - [x] DONE: Parse status and document its JSON flag in CLI help [ctl_status_args](#ctl_status_args)
    - [x] DONE: Read layout, buffer names, focus and client count in one server snapshot [ctl_status_snapshot](#ctl_status_snapshot)
    - [x] DONE: Render the status snapshot for terminal readers [ctl_status_text](#ctl_status_text)
    - [x] DONE: Serialize the status snapshot for scripts [ctl_status_json](#ctl_status_json)
    - [x] DONE: Verify both status formats describe the same layout and count only attachments [ctl_status_check](#ctl_status_check)
  - [x] DONE: Create a named, visible or hidden buffer [ctl_new_buffer](#ctl_new_buffer)
    - [x] DONE: Parse and document new-buffer arguments in CLI help [ctl_spawn_args](#ctl_spawn_args)
    - [x] DONE: Start a buffer with the requested program, name, cwd and visibility [ctl_spawn_apply](#ctl_spawn_apply)
    - [x] DONE: Verify new-buffer returns the live buffer ID and handles invalid starts without replacing a view [ctl_spawn_check](#ctl_spawn_check)
  - [x] DONE: Show an existing buffer in a window [ctl_show_buffer](#ctl_show_buffer)
    - [x] DONE: Parse and document show-buffer arguments in CLI help [ctl_show_args](#ctl_show_args)
    - [x] DONE: Assign the chosen live buffer to exactly one window [ctl_show_apply](#ctl_show_apply)
    - [x] DONE: Verify show-buffer leaves focus and other windows unchanged [ctl_show_check](#ctl_show_check)
  - [x] DONE: Change a buffer display name [ctl_rename_buffer](#ctl_rename_buffer)
    - [x] DONE: Parse and document rename-buffer arguments in CLI help [ctl_rename_args](#ctl_rename_args)
    - [x] DONE: Set or reset the selected buffer display name [ctl_rename_apply](#ctl_rename_apply)
    - [x] DONE: Verify rename-buffer preserves the buffer ID and resets an empty name [ctl_rename_check](#ctl_rename_check)
  - [x] DONE: Move a buffer in the buffer line [ctl_move_buffer](#ctl_move_buffer)
    - [x] DONE: Parse and document move-buffer arguments in CLI help [ctl_reorder_args](#ctl_reorder_args)
    - [x] DONE: Move a buffer by the requested count or to the requested edge [ctl_reorder_apply](#ctl_reorder_apply)
    - [x] DONE: Verify buffer reordering for omitted, positive and zero counts at both edges [ctl_reorder_check](#ctl_reorder_check)
  - [x] DONE: Split a window vertically and return the new window ID [ctl_split_window](#ctl_split_window)
    - [x] DONE: Parse and document split-vertical arguments in CLI help [ctl_vertical_args](#ctl_vertical_args)
    - [x] DONE: Split a targeted window vertically and return the new focused window ID [ctl_vertical_apply](#ctl_vertical_apply)
    - [x] DONE: Verify vertical placement, inherited and explicit buffer selection, and the returned ID [ctl_vertical_check](#ctl_vertical_check)
  - [x] DONE: Set the shared focus by window ID [ctl_focus_window](#ctl_focus_window)
    - [x] DONE: Parse and document focus-window arguments in CLI help [ctl_focus_args](#ctl_focus_args)
    - [x] DONE: Set shared session focus to the selected window [ctl_focus_apply](#ctl_focus_apply)
    - [x] DONE: Verify focus-window changes the focus seen by attached and later clients [ctl_focus_check](#ctl_focus_check)
  - [x] DONE: Swap a window with its directional neighbor [ctl_move_window](#ctl_move_window)
    - [x] DONE: Parse and document move-window arguments in CLI help [ctl_swap_args](#ctl_swap_args)
    - [x] DONE: Swap the target with its directional neighbor without changing window IDs [ctl_swap_apply](#ctl_swap_apply)
    - [x] DONE: Verify directional window swap preserves buffer assignments and rejects a missing neighbor [ctl_swap_check](#ctl_swap_check)
  - [x] DONE: Move a window split divider [ctl_resize_window](#ctl_resize_window)
    - [x] DONE: Parse and document resize-window arguments in CLI help [ctl_resize_args](#ctl_resize_args)
    - [x] DONE: Move the nearest matching divider by the requested step [ctl_resize_apply](#ctl_resize_apply)
    - [x] DONE: Verify default and explicit resize steps, a missing divider and a saturated divider [ctl_resize_check](#ctl_resize_check)
  - [x] DONE: Equalize window areas [ctl_equalize](#ctl_equalize)
    - [x] DONE: Parse and document equalize-windows arguments in CLI help [ctl_balance_args](#ctl_balance_args)
    - [x] DONE: Apply existing split equalization to the shared layout [ctl_balance_apply](#ctl_balance_apply)
    - [x] DONE: Verify equalize-windows changes ratios without moving focus or reassigning buffers [ctl_balance_check](#ctl_balance_check)
  - [x] DONE: Close selected windows in one request [ctl_close_window](#ctl_close_window)
    - [x] DONE: Parse and document multiple explicit window IDs [ctl_close_win_args](#ctl_close_win_args)
    - [x] DONE: Validate and deduplicate window IDs before changing the layout [ctl_validate_windows](#ctl_validate_windows)
    - [x] DONE: Remove the validated windows and update focus without stopping buffers [ctl_remove_windows](#ctl_remove_windows)
    - [x] DONE: Verify invalid batches leave the layout unchanged and the last window cannot close [ctl_close_win_check](#ctl_close_win_check)
    - [x] DONE: Verify a valid batch preserves buffers and selects the correct surviving focus [ctl_close_win_focus](#ctl_close_win_focus)
  - [x] DONE: Close selected buffers in one request [ctl_close_buffer](#ctl_close_buffer)
    - [x] DONE: Parse and document mixed buffer IDs and names [ctl_close_buf_args](#ctl_close_buf_args)
    - [x] DONE: Resolve all selectors and reject missing or ambiguous names before changing state [ctl_resolve_buffers](#ctl_resolve_buffers)
    - [x] DONE: Stop selected buffers and replace their views using surviving buffer order [ctl_remove_buffers](#ctl_remove_buffers)
    - [x] DONE: Send the last-buffer success reply before shutdown [ctl_close_buf_reply](#ctl_close_buf_reply)
    - [x] DONE: Verify mixed selectors, duplicate targets, atomic rejection and view replacement [ctl_close_buf_check](#ctl_close_buf_check)
    - [x] DONE: Verify closing all buffers returns success before the session disappears [ctl_close_last_check](#ctl_close_last_check)
  - [x] DONE: Verify the control contract on local and SSH sessions [ctl_acceptance](#ctl_acceptance)
    - [x] DONE: Run the local ctl scenarios on attached and detached sessions [ctl_local_accept](#ctl_local_accept)
    - [x] DONE: Run the SSH ctl scenarios, including argument fidelity and session isolation [ctl_ssh_accept](#ctl_ssh_accept)
    - [x] DONE: Verify interactive attach and keyboard controls still work alongside ctl [ctl_existing_accept](#ctl_existing_accept)
  - [x] DONE: Document ctl syntax and examples [ctl_docs](#ctl_docs)
    - [x] DONE: Check CLI help against all implemented action names and arguments [ctl_help_review](#ctl_help_review)
    - [x] DONE: Document ctl targeting, outputs and local and SSH examples in the user guide [ctl_guide](#ctl_guide)
  - [x] DONE: Bump the minor version for ctl [ctl_version](#ctl_version)
  - [x] DONE: Split a window horizontally and return the new window ID [ctl_split_horizontal](#ctl_split_horizontal)
    - [x] DONE: Parse and document split-horizontal arguments in CLI help [ctl_horizontal_args](#ctl_horizontal_args)
    - [x] DONE: Call the shared targeted split operation with the horizontal divider [ctl_horizontal_apply](#ctl_horizontal_apply)
    - [x] DONE: Verify that horizontal split creates and focuses the returned window below the original [ctl_horizontal_check](#ctl_horizontal_check)

- [x] DONE: Remove the up session command [remove_up](#remove_up)
- [x] DONE: Support detached session creation [detached_sessions](#detached_sessions)
  - [x] DONE: Implement detached session creation [detached_feature](#detached_feature)
    - [x] DONE: Create and attach detached local sessions [detached_local_molecule](#detached_local_molecule)
      - [x] DONE: Parse the detached flag for new sessions [detached_cli](#detached_cli)
      - [x] DONE: Create local detached sessions without attaching [detached_local](#detached_local)
      - [x] DONE: Test detached flag parsing and invalid combinations [detached_cli_tests](#detached_cli_tests)
      - [x] DONE: Test detached local creation and duplicate names [detached_local_tests](#detached_local_tests)
      - [x] DONE: Test attached terminal resizing after detached creation [detached_resize_tests](#detached_resize_tests)
    - [x] DONE: Create detached remote sessions [detached_remote_molecule](#detached_remote_molecule)
      - [x] DONE: Create remote detached sessions without forwarding or attaching [detached_remote](#detached_remote)
      - [x] DONE: Test remote detached creation and failure behavior [detached_remote_tests](#detached_remote_tests)
    - [x] DONE: Make session creation failures explicit [creation_safety_molecule](#creation_safety_molecule)
      - [x] DONE: Check terminal availability before interactive creation [interactive_terminal](#interactive_terminal)
      - [x] DONE: Report uncertain session creation after post-creation failures [creation_uncertainty](#creation_uncertainty)
      - [x] DONE: Test terminal preflight and uncertain creation errors [interactive_failure_tests](#interactive_failure_tests)
    - [x] DONE: Document detached creation [detached_docs_molecule](#detached_docs_molecule)
      - [x] DONE: Document detached creation in the OMP tool [detached_tool](#detached_tool)
      - [x] DONE: Document detached session creation and failure semantics [detached_docs](#detached_docs)

## rmux

- Role: material
- Scope: coordinated
- Difficulty: 3 kyu
- Children: delivery

Implement and integrate the full specification as one material. Difficulty lies in safe lifecycle management and real interactive launcher verification; there are no prerequisites.

## delivery

- Role: composite
- Scope: coordinated
- Difficulty: 4 kyu
- Children: cli & integration

One coherent change spanning the CLI, session tests, and dotfiles integration. CLI behavior must be verified before launcher integration.

## cli

- Role: molecule
- Scope: local
- Difficulty: 4 kyu
- Children: runtime & arguments & liveness & sessions & reconnect & stale & cwd & up & exit

Provide the specified dtach session lifecycle and verify it with real terminal clients. Liveness and creation races are the main risks; no prerequisites.

## runtime

- Role: atomic

Create user-specific runtime storage with safe permissions; sessions must not survive reboot.

## arguments

- Role: atomic

Implement new, ls, attach and up syntax; reject unsafe names and clearly report missing dtach.

## liveness

- Role: atomic

Distinguish live, stale and unreachable sockets; cleanup and concurrent creation must not disrupt live sessions.

## sessions

- Role: atomic

Create, list, attach and attach-or-create with dtach; preserve arguments and apply cwd and command only on creation.

## reconnect

- Role: atomic

Disconnect a terminal and reconnect to the same running application.

## stale

- Role: atomic

Check ls excludes stale sockets, stale names can be reused, live sessions are preserved, and creation races are safe.

## cwd

- Role: atomic

Verify argument boundaries, requested cwd, default shell and meaningful errors.

## up

- Role: atomic

Run up twice, verify the same process is attached and replacement cwd and command do not affect it.

## exit

- Role: atomic

Exit the application, verify its session disappears and reuse its name.

## integration

- Role: molecule
- Scope: coordinated
- Difficulty: 5 kyu
- Dependency: cli
- Children: path & terminal & omp & launcher_test & docs

Retain selection, session names and OMP command while switching the real launcher paths to rmux. Depends on the verified CLI; i3 PATH and interactive redraw are the main risks.

## path

- Role: atomic

Determine and implement a portable synced installation or explicit executable path that works from the actual i3 launcher environment.

## terminal

- Role: atomic

Preserve repository and worktree selection and existing session naming; use rmux up in the selected directory.

## omp

- Role: atomic

Preserve selection, session naming and the custom resume extension; use rmux up in the selected directory.

## launcher_test

- Role: atomic

Exercise the actual terminal and OMP entry points, including terminal close and OMP redraw.

## docs

- Role: atomic

The CLI usage message is the intended user-facing documentation; no separate usage document is required.

## kill_feature

- Role: material
- Scope: local
- Difficulty: 4 kyu
- Children: kill_change

Provide and verify named session termination as one material. Identifying the correct dtach session without affecting others is the main difficulty; no prerequisite feature work.

## kill_change

- Role: composite
- Scope: local
- Difficulty: 4 kyu
- Children: kill_session

One coherent CLI change including process identification, termination, help, and focused tests. The safe termination mechanism must be established before implementation.

## kill_session

- Role: molecule
- Scope: local
- Difficulty: 4 kyu
- Children: kill_method & kill_command & kill_usage & kill_live_test & kill_clients_test & kill_errors_test & kill_race_test

Implement and test rmux kill NAME as a single reviewable outcome. Investigate dtach behavior first; session lifecycle races and isolation are the main risks.

## kill_method

- Role: atomic

Track the dtach master identity when creating a session; pre-existing sessions without tracked identity must be ended manually. Investigate safe identity verification and application termination.

## kill_command

- Role: atomic

Add rmux kill NAME for sessions created with tracked identity. Stop the running application and report missing, untracked or unreachable sessions without affecting other sessions.

## kill_usage

- Role: atomic

Include kill NAME in the CLI usage message and help message.

## kill_live_test

- Role: atomic

Verify a detached application stops, the session is no longer listed, and its name can be reused.

## kill_clients_test

- Role: atomic

Verify attached clients disconnect and another live session remains unaffected.

## kill_errors_test

- Role: atomic

Verify invalid names, missing sessions and stale or unreachable sockets cannot terminate unrelated processes.

## kill_race_test

- Role: atomic

Exercise termination alongside session creation or attachment and verify it does not terminate a replacement or unrelated session.

## session_picker

- Role: material
- Scope: coordinated
- Difficulty: 4 kyu
- Children: picker_delivery

Allow independent persistent terminal and OMP sessions for the selected repository or worktree. Preserve existing clean session names, repository and worktree selection, and the OMP resume command.

## picker_delivery

- Role: composite
- Scope: coordinated
- Difficulty: 5 kyu
- Children: picker_work

One coherent change covering session selection in both dotfiles launchers and verification of both workflows. It depends on understanding the existing naming and creation behavior.

## picker_work

- Role: molecule
- Scope: coordinated
- Difficulty: 5 kyu
- Children: picker_naming & picker_list & picker_filter & picker_empty & picker_choice & picker_new & picker_verify

Update both launchers to list and filter live rmux sessions, create the first session directly, and otherwise offer attachment or creation of an additional uniquely suffixed session. Take care not to match another checkout merely because its name shares a prefix.

## picker_naming

- Role: atomic

Inspect how both launchers construct session names and create or attach to sessions.

## picker_list

- Role: atomic

Use rmux ls to obtain live session names for the launchers.

## picker_filter

- Role: atomic

Select the sessions belonging to the chosen repository or worktree and launcher type, including the existing clean name and additional suffixed names.

## picker_empty

- Role: atomic

When no matching sessions exist, create the session using the existing clean name and selected directory.

## picker_choice

- Role: atomic

When matching sessions exist, show them in a picker alongside a new-session option; attach to the chosen existing session and honor cancellation.

## picker_new

- Role: atomic

When new session is selected, create an independent session with a unique hash suffix, preserving the selected directory and launcher command.

## picker_verify

- Role: atomic

Exercise both launchers for clean creation, filtering, attachment, additional session creation, cancellation, and preserved worktree and OMP command behavior.

## interactive_mux

- Role: material
- Scope: coordinated
- Difficulty: 1 kyu
- Uncertainty: high
- Children: design_stage & runtime_stage & interface_stage & acceptance_stage

Deliver shared, persistent named sessions containing independent terminal buffers and a shared split-window view. Scope spans architecture, terminal rendering, input, lifecycle, existing CLI and launcher integration, and real interactive verification. Difficulty is high because terminal emulation, process lifetime, simultaneous attachments, and resize behavior interact. Architecture research precedes implementation; all child goals are required.

## design_stage

- Role: composite
- Scope: coordinated
- Difficulty: 2 kyu
- Children: architecture

Group the research into one coherent design decision and reviewable commit. Scope covers existing contracts, terminal technology and input; difficulty is high because the choice governs persistence and shared rendering. No prerequisites.

## architecture

- Role: molecule
- Scope: coordinated
- Difficulty: 2 kyu
- Uncertainty: high
- Children: inspect_contract & assess_engines & assess_dtach & inspect_st_keys & select_design

Investigate the current implementation, existing terminal technology and st input before choosing a design. This cross-cutting decision is difficult because buffers need terminal state, multiple views and persistent processes. It precedes implementation and must preserve existing interfaces unless a deliberate migration is needed.

## inspect_contract

- Role: atomic

The Bash CLI currently supports new, up, attach, ls and kill with --cwd and command forwarding. Tests cover session lifecycle, attach/detach, concurrent up and guarded process-tree kill. The i3 and OMP launchers rely on named sessions, checkout-specific cwd, four-hex additional-session suffixes, and the OMP custom-resume command; preserve these contracts during migration.

## assess_engines

- Role: atomic

Use a Rust session server/client with one PTY and vt100 terminal screen per buffer, a shared server-owned layout/focus model, and independently rendered attached clients. portable-pty provides PTYs and vt100 parses terminal streams into screen state; this directly models buffers referenced by multiple windows. tmux provides mature sessions and panes but its pane/window model does not directly allow one live buffer to appear in multiple layout cells, so using it unchanged would violate the contract.

## assess_dtach

- Role: atomic

dtach remains suitable only for the current one-command attach/detach session. Its one socket and one terminal stream do not provide independent PTYs/screens, shared split layout/focus, or the required minimum size across multiple views. Replace it as the interactive runtime rather than layering window behavior on the existing socket.

## inspect_st_keys

- Role: atomic

The checked-out and installed st binaries match. st maps Ctrl-Shift-H/L to CSI-u sequences; ordinary Ctrl letters are emitted as control bytes, so Ctrl-T/W/H/L need explicit distinct CSI-u mappings. Alt-letter combinations are emitted with an ESC prefix. The inspected i3 keybindings use Super-modified Alt or Ctrl combinations, not the proposed bare Alt controls. Verify end-to-end key delivery through live st/i3 during acceptance.

## select_design

- Role: atomic
- Dependency: inspect_contract & assess_engines & assess_dtach & inspect_st_keys

Decision: replace the dtach runtime with a Rust per-session server and attached terminal clients. The server owns session metadata, ordered buffer identities, shared window layout and focus, one PTY plus vt100 screen per buffer, and the attachment set. Each client renders the shared state into its local terminal; windows may reference the same buffer or none. Compute each buffer’s PTY dimensions as the minimum width and height among all windows showing it across all clients, then center that screen and fill unused window space with a patterned background. Use portable-pty for PTY management and vt100 for terminal parsing. Keep the public session CLI and launcher conventions; extend st key encoding for control chords that otherwise collapse to C0 bytes. This is chosen over unchanged tmux/dtach because neither existing process model directly supports a single live buffer referenced by multiple layout cells.

## runtime_stage

- Role: composite
- Scope: coordinated
- Difficulty: 2 kyu
- Children: session_runtime & buffer_runtime
- Dependency: design_stage

Group session lifecycle and terminal buffer work into one coherent runtime commit. Scope covers processes, clients, terminal state and compatibility; difficulty is high because lifecycle and terminal state interact. Depends on the architecture decision.

## session_runtime

- Role: molecule
- Scope: coordinated
- Difficulty: 2 kyu
- Children: preserve_cli & session_server & client_attach & client_detach & attachment_tracking & session_cleanup & launcher_migration
- Dependency: architecture

Provide the persistent session and attachment lifecycle using the chosen architecture while preserving the existing CLI and launcher behavior. This spans process management and clients; difficulty lies in safe lifetime and concurrent attachments. Depends on the architecture decision.

## preserve_cli

- Role: atomic
- Dependency: architecture

Preserve name handling, creation command and working directory semantics, and safe session termination.

## session_server

- Role: atomic
- Dependency: architecture

## client_attach

- Role: atomic
- Dependency: architecture

## client_detach

- Role: atomic
- Dependency: architecture

## attachment_tracking

- Role: atomic
- Dependency: architecture

## session_cleanup

- Role: atomic
- Dependency: architecture

## launcher_migration

- Role: atomic
- Dependency: architecture

Preserve project and worktree selection, multiple named sessions and the OMP resume command.

## buffer_runtime

- Role: molecule
- Scope: coordinated
- Difficulty: 2 kyu
- Children: buffer_process & terminal_state & hidden_buffer & buffer_order & buffer_close & buffer_exit & final_buffer
- Dependency: architecture & session_runtime

Manage running terminal programs independently of their display windows. Scope includes terminal state and process lifecycle; difficulty is preserving interactive application behavior while buffers are hidden or multiply displayed. Depends on the architecture decision and persistent session runtime.

## buffer_process

- Role: atomic
- Dependency: architecture & session_runtime

## terminal_state

- Role: atomic
- Dependency: architecture & session_runtime

## hidden_buffer

- Role: atomic
- Dependency: architecture & session_runtime

## buffer_order

- Role: atomic
- Dependency: architecture & session_runtime

## buffer_close

- Role: atomic
- Dependency: architecture & session_runtime

## buffer_exit

- Role: atomic
- Dependency: architecture & session_runtime

## final_buffer

- Role: atomic
- Dependency: architecture & session_runtime

## interface_stage

- Role: composite
- Scope: coordinated
- Difficulty: 2 kyu
- Children: window_layout & presentation & input_controls & buffer_rename & equalize_windows
- Dependency: runtime_stage

Group shared window layout, rendering, and keyboard controls into one interactive interface. This spans layout state, attached-client rendering, and input; the existing window behavior is complete, with buffer naming and window equalization added as cross-cutting interface features. Depends on the runtime.

## window_layout

- Role: molecule
- Scope: coordinated
- Difficulty: 2 kyu
- Children: initial_window & vertical_split & horizontal_split & close_window & last_window & focus_window & move_window & resize_window & switch_buffer & reorder_buffer & new_buffer_view & closed_buffer_views
- Dependency: buffer_runtime

Represent the split layout and focused rmux window once per session. A window displays one buffer, while a buffer may appear in multiple windows or none. Scope covers layout and navigation; difficulty is preserving shared state and handling window and buffer lifecycle transitions. Depends on terminal buffers.

## initial_window

- Role: atomic
- Dependency: buffer_runtime

## vertical_split

- Role: atomic
- Dependency: buffer_runtime

## horizontal_split

- Role: atomic
- Dependency: buffer_runtime

## close_window

- Role: atomic
- Dependency: buffer_runtime

## last_window

- Role: atomic
- Dependency: buffer_runtime

## focus_window

- Role: atomic
- Dependency: buffer_runtime

## move_window

- Role: atomic
- Dependency: buffer_runtime

## resize_window

- Role: atomic
- Dependency: buffer_runtime

## switch_buffer

- Role: atomic
- Dependency: buffer_runtime

## reorder_buffer

- Role: atomic
- Dependency: buffer_runtime

## new_buffer_view

- Role: atomic
- Dependency: buffer_runtime

## closed_buffer_views

- Role: atomic
- Dependency: buffer_runtime

Select a remaining buffer when available; closing the final buffer ends the session.

## presentation

- Role: molecule
- Scope: coordinated
- Difficulty: 2 kyu
- Children: render_layout & buffer_line & buffer_geometry & notify_resize & centered_view & background_pattern & geometry_updates & shared_redraw
- Dependency: buffer_runtime & window_layout & session_runtime

Draw the shared layout, buffer line and terminal states in each attached terminal, including different sizes. This is difficult because a buffer has one application size despite multiple views and clients. Depends on buffers, shared windows and attachment tracking.

## render_layout

- Role: atomic
- Dependency: buffer_runtime & window_layout & session_runtime

## buffer_line

- Role: atomic
- Dependency: buffer_runtime & window_layout & session_runtime

## buffer_geometry

- Role: atomic
- Dependency: buffer_runtime & window_layout & session_runtime

## notify_resize

- Role: atomic
- Dependency: buffer_runtime & window_layout & session_runtime

## centered_view

- Role: atomic
- Dependency: buffer_runtime & window_layout & session_runtime

## background_pattern

- Role: atomic
- Dependency: buffer_runtime & window_layout & session_runtime

## geometry_updates

- Role: atomic
- Dependency: buffer_runtime & window_layout & session_runtime

## shared_redraw

- Role: atomic
- Dependency: buffer_runtime & window_layout & session_runtime

## input_controls

- Role: molecule
- Scope: coordinated
- Difficulty: 3 kyu
- Children: key_protocol & buffer_keys & buffer_navigation_keys & buffer_move_keys & window_split_keys & window_close_key & window_focus_keys & window_move_keys & window_size_keys & st_integration
- Dependency: architecture & buffer_runtime & window_layout

Translate the agreed shortcuts into shared session actions while allowing terminal applications to receive other input. Difficulty lies in terminal encoding, existing application bindings and st or i3 interception. Depends on architecture, buffers and windows; exact encoding and conflict policy require investigation.

## key_protocol

- Role: atomic
- Dependency: architecture & buffer_runtime & window_layout

## buffer_keys

- Role: atomic
- Dependency: architecture & buffer_runtime & window_layout

## buffer_navigation_keys

- Role: atomic
- Dependency: architecture & buffer_runtime & window_layout

## buffer_move_keys

- Role: atomic
- Dependency: architecture & buffer_runtime & window_layout

## window_split_keys

- Role: atomic
- Dependency: architecture & buffer_runtime & window_layout

## window_close_key

- Role: atomic
- Dependency: architecture & buffer_runtime & window_layout

## window_focus_keys

- Role: atomic
- Dependency: architecture & buffer_runtime & window_layout

## window_move_keys

- Role: atomic
- Dependency: architecture & buffer_runtime & window_layout

## window_size_keys

- Role: atomic
- Dependency: architecture & buffer_runtime & window_layout

## st_integration

- Role: atomic
- Dependency: architecture & buffer_runtime & window_layout

Preserve existing st functionality and use the synced configuration if a change is needed.

## acceptance_stage

- Role: composite
- Scope: coordinated
- Difficulty: 2 kyu
- Children: verification & usage_docs
- Dependency: interface_stage

Group end-to-end acceptance and usage documentation into one coherent delivery commit. Scope includes real clients, launchers and user-facing documentation; difficulty is high because interactive behavior needs verification across terminals. Depends on the interactive interface.

## verification

- Role: molecule
- Scope: coordinated
- Difficulty: 2 kyu
- Children: verify_cli & verify_launchers & verify_detach & verify_hidden & verify_splits & verify_independent_switch & verify_window_close & verify_buffer_close & verify_buffer_line & verify_window_controls & verify_shared_clients & verify_shared_size & verify_centering & verify_resize_events & verify_keys & verify_application_input & verify_st_patch & verify_buffer_rename & verify_equalize & verify_atuin & verify_pane_color
- Dependency: session_runtime & buffer_runtime & window_layout & presentation & input_controls

Automated runtime checks pass, and the user confirmed Alt-V and Alt-B in st without the rmux-specific patch. Complete real desktop verification of all key combinations, SGR 59 warning behavior, buffer-line background, equalization and the i3 launcher path. The former rmux-specific st keybinding patch is incompatible with the current ordinary-key decoder.

## verify_cli

- Role: atomic
- Dependency: session_runtime & buffer_runtime & window_layout & presentation & input_controls

## verify_launchers

- Role: atomic
- Dependency: session_runtime & buffer_runtime & window_layout & presentation & input_controls

## verify_detach

- Role: atomic
- Dependency: session_runtime & buffer_runtime & window_layout & presentation & input_controls

## verify_hidden

- Role: atomic
- Dependency: session_runtime & buffer_runtime & window_layout & presentation & input_controls

## verify_splits

- Role: atomic
- Dependency: session_runtime & buffer_runtime & window_layout & presentation & input_controls

## verify_independent_switch

- Role: atomic
- Dependency: session_runtime & buffer_runtime & window_layout & presentation & input_controls

## verify_window_close

- Role: atomic
- Dependency: session_runtime & buffer_runtime & window_layout & presentation & input_controls

## verify_buffer_close

- Role: atomic
- Dependency: session_runtime & buffer_runtime & window_layout & presentation & input_controls

## verify_buffer_line

- Role: atomic
- Dependency: session_runtime & buffer_runtime & window_layout & presentation & input_controls

## verify_window_controls

- Role: atomic
- Dependency: session_runtime & buffer_runtime & window_layout & presentation & input_controls

## verify_shared_clients

- Role: atomic
- Dependency: session_runtime & buffer_runtime & window_layout & presentation & input_controls

## verify_shared_size

- Role: atomic
- Dependency: session_runtime & buffer_runtime & window_layout & presentation & input_controls

## verify_centering

- Role: atomic
- Dependency: session_runtime & buffer_runtime & window_layout & presentation & input_controls

## verify_resize_events

- Role: atomic
- Dependency: session_runtime & buffer_runtime & window_layout & presentation & input_controls

## verify_keys

- Role: atomic
- Dependency: session_runtime & buffer_runtime & window_layout & presentation & input_controls & verify_st_patch

The user verified the real Super+Ctrl+T i3 launcher and two attachments to one session. They tested window splits, focus, movement, resizing, buffer navigation, reordering and renaming, Alt+= equalization, final-window protection, final-buffer session termination, and reattachment after closing both terminal windows. Ctrl-Shift-H/L, Alt-H/J/K/L, Alt-Shift-H/J/K/L, and Alt-Ctrl-H/J/K/L were confirmed individually. Automated PTY and lifecycle tests cover ordinary input and shared sessions.

## verify_application_input

- Role: atomic
- Dependency: session_runtime & buffer_runtime & window_layout & presentation & input_controls

## usage_docs

- Role: molecule
- Scope: coordinated
- Difficulty: 5 kyu
- Children: document_terms & document_controls & document_lifecycle & document_views
- Dependency: verification

Document the delivered session, buffer and rmux window model, controls, lifetime and attachment behavior. Scope is user-facing guidance; difficulty depends on the final implementation and verified shortcuts. Depends on complete interactive verification.

## document_terms

- Role: atomic
- Dependency: verification

## document_controls

- Role: atomic
- Dependency: verification & buffer_rename & equalize_windows

Document all supported keyboard controls and application conflicts, including Ctrl-R buffer renaming and Alt+= window equalization after those features are implemented. State any verified physical-key fallback required by st.

## document_lifecycle

- Role: atomic
- Dependency: verification

## document_views

- Role: atomic
- Dependency: verification

## verify_st_patch

- Role: atomic
- Scope: coordinated
- Difficulty: 5 kyu
- Uncertainty: high
- Dependency: input_controls & st_integration

The user verified the installed runtime works with their unchanged st and no rmux-specific keybinding patch. Alt-V/B, Ctrl-Shift-H/L, Alt-H/J/K/L, Alt-Shift-H/J/K/L, and Alt-Ctrl-H/J/K/L work; the user also confirmed the SGR 59 warning is gone and the pane colors are correct.

## buffer_rename

- Role: molecule
- Scope: coordinated
- Difficulty: 5 kyu
- Uncertainty: high
- Dependency: buffer_runtime & presentation & input_controls
- Children: buffer_name_state & rename_buffer_key

Keep stable numeric IDs separate from user-visible labels. Initialize each name from its numeric ID, share names through layout snapshots, and show the names in the buffer line across attachments and windows. Ctrl-R opens a prefilled rename prompt for the focused buffer; Enter commits, Escape cancels, and Ctrl-U clears the name so Enter restores the numeric label.

## buffer_name_state

- Role: atomic
- Scope: coordinated
- Difficulty: 5 kyu
- Dependency: buffer_runtime & presentation

Store a user-visible name alongside each stable buffer ID, initialize it from the current numeric label, include it in shared layout state, and render the same name in every attached client.

## rename_buffer_key

- Role: atomic
- Scope: coordinated
- Difficulty: 5 kyu
- Dependency: buffer_name_state & input_controls

Ctrl-R opens a local prompt for the focused buffer, prefilled with its current display name. Enter commits the UTF-8 name and broadcasts it to all attached clients; Escape cancels without changing the old name. Ctrl-U clears the field, so committing an empty name restores the numeric buffer ID. Prompt input must never reach the buffer's terminal program.

## verify_buffer_rename

- Role: atomic
- Scope: coordinated
- Difficulty: 5 kyu
- Dependency: buffer_rename

Verify through automated tests that Ctrl-R enters the local prompt, Enter commits a UTF-8 label, Escape cancels, and prompt text never reaches the terminal program. Check that the shared label is visible to a second attachment, remains associated with the same buffer ID and order, persists when switching away and back, and is used when multiple rmux windows show that buffer. Confirm clearing with Ctrl-U restores the numeric label.

## equalize_windows

- Role: molecule
- Scope: coordinated
- Difficulty: 5 kyu
- Uncertainty: high
- Dependency: window_layout & input_controls
- Children: equalize_layout & equalize_key

Provide a shared layout command that makes visible rmux windows approximately equal in terminal-cell area while preserving the split tree, buffers, and focus. This molecule covers the ratio algorithm, Alt+= CSI-u command path, and st key mapping. Physical key delivery remains tracked by verify_equalize and verify_st_patch.

## equalize_layout

- Role: atomic
- Scope: local
- Difficulty: 5 kyu
- Dependency: window_layout

Rebalance ratios recursively from the number of window leaves in each child subtree. Rounded percentage ratios approximate equal pane area; geometry deterministically assigns integer remainder cells. Changing ratios alone preserves the split tree, window and buffer IDs, and focus.

## equalize_key

- Role: atomic
- Scope: coordinated
- Difficulty: 5 kyu
- Dependency: equalize_layout & input_controls & st_integration

Decode CSI-u Alt+= (ESC[61;3u) as the equalize command, leave unmatched input unchanged, dispatch it through the shared session layout, and add the matching XK_equal/Mod1Mask mapping to st-rmux-keybindings.diff.

## verify_equalize

- Role: atomic
- Scope: coordinated
- Difficulty: 5 kyu
- Dependency: equalize_windows

Automated geometry and two-client integration tests confirm ordinary Alt+= balances pane areas and broadcasts the shared layout while preserving axes, IDs, and focus. The user tested Alt+= using Alt+Shift+0 with two terminal windows attached to the same session and reported that the two rmux windows were equalized correctly.

## verify_atuin

- Role: atomic
- Scope: coordinated

Atuin interactive history search previously timed out because the rmux buffer terminal did not answer CSI 6 n. The runtime now responds from its per-buffer terminal parser. Automated tests cover fragmented requests and cursor replies with and without attached clients. The user tested the installed fix in a new session and reported that Atuin appears to work.

## verify_pane_color

- Role: atomic
- Scope: local

The user reported that the first uncolored text appeared gray after the buffer line. Fixed a renderer ordering bug that reset the first pane cell after setting its colors. A color-enabled regression test verifies the first colored cell and subsequent default-colored cell. The user opened a fresh session through Super+Ctrl+T, cleared the screen, and confirmed the color was correct.

## version_flags

Implement --version and -v so either flag prints the installed rmux version. Use Semantic Versioning (https://semver.org/): increment MAJOR for incompatible changes, MINOR for backward-compatible functionality, and PATCH for backward-compatible bug fixes. During initial development (0.y.z), the public interface is not considered stable.

## configuration

- Scope: coordinated
- Children: config_loading & config_keys & config_buffer_colors & config_dividers & config_margin & config_resize & config_docs
- Difficulty: 4 kyu
- Uncertainty: high
- Role: material

Add user configuration in ~/.config/rmux/config.toml, retaining current behavior when settings are omitted. Cover existing rmux keybindings, buffer-line colors, current single-divider characters and colors, unused-space fill and color, and window resize step. Keep configuration for future per-window borders best effort: the border design may change when window_borders is implemented. Buffer-line markers are tracked by buffer_line_markers; Vim-mode configuration belongs with vim_mode when implemented. Define exact syntax and error behavior during implementation.

Grouped plan:

- Material: develop the complete configuration feature in a worktree.
- Composite 1: configuration and controls. Review the TOML loading and defaults as one molecule, then keybindings and resize-step behavior as a second molecule; commit them together.
- Composite 2: configuration appearance and documentation. Review buffer-line colors as one molecule, divider and unused-space styling as a second molecule, and the documentation after those settings work; commit them together.
- Keep the feature groups and their atomic steps as the completion checklist. The grouped plan can change as implementation reveals better boundaries.

Load configuration at startup or attachment. Hot reload is outside the scope of this task and will not be implemented.

## config_loading

- Role: molecule
- Scope: coordinated
- Difficulty: 6 kyu
- Children: config_schema & config_path & config_read & config_parse & config_validate & config_load_tests & config_startup & config_start_tests

Load ~/.config/rmux/config.toml and apply existing defaults for omitted settings; report invalid configuration clearly.

## config_keys

- Role: molecule
- Dependency: config_loading
- Scope: coordinated
- Difficulty: 4 kyu
- Children: keys_syntax & keys_parse & keys_apply & keys_tests

Apply configured shortcuts to every existing rmux command and retain the existing defaults for omitted bindings.

## config_buffer_colors

- Role: molecule
- Dependency: config_loading
- Scope: coordinated
- Difficulty: 5 kyu
- Children: buffer_color_states & buffer_color_render & buffer_color_tests

Configure the line background and foreground and background colors for focused, shown-but-not-focused, and unshown buffers.

## config_dividers

- Role: molecule
- Dependency: config_loading
- Scope: local
- Difficulty: 6 kyu
- Children: divider_style & divider_tests

Configure the characters and color of the existing single dividers, preserving their current appearance by default; future border settings are best effort.

## config_margin

- Role: molecule
- Dependency: config_loading
- Scope: local
- Difficulty: 6 kyu
- Children: margin_style & margin_tests

Configure the fill and color around buffer views smaller than their windows.

## config_resize

- Role: molecule
- Dependency: config_loading
- Scope: coordinated
- Difficulty: 5 kyu
- Children: resize_apply & resize_tests

Apply a configured resize step to window resizing while retaining the current default.

## config_docs

- Role: atomic
- Dependency: config_keys & config_buffer_colors & config_dividers & config_margin & config_resize

Document the supported TOML settings, defaults, and keybinding syntax after the behavior works.

## config_schema

- Role: atomic

Represent supported TOML settings with defaults matching existing behavior.

## config_path

- Role: atomic

Resolve the agreed ~/.config/rmux/config.toml path without requiring the file to exist.

## config_read

- Role: atomic
- Dependency: config_path

Read the file when present and report file access errors.

## config_parse

- Role: atomic
- Dependency: config_schema & config_read

Parse the file into the configuration types and report malformed TOML.

## config_validate

- Role: atomic
- Dependency: config_parse

Reject invalid settings with actionable errors while retaining defaults for omitted values.

## config_load_tests

- Role: atomic
- Dependency: config_validate

Cover missing and partial files, valid TOML, malformed TOML, invalid settings, and read errors.

## keys_syntax

- Role: atomic
- Dependency: config_loading

Choose a readable representation for existing commands and terminal key sequences, including conflicting bindings.

## keys_parse

- Role: atomic
- Dependency: keys_syntax

Convert configured keys to input sequences and reject invalid or conflicting bindings.

## keys_apply

- Role: atomic
- Dependency: keys_parse

Use configured bindings for existing commands while keeping omitted bindings at their defaults.

## keys_tests

- Role: atomic
- Dependency: keys_apply

Verify remapping, defaults, conflicts, and ordinary input passthrough through the client.

## buffer_color_states

- Role: atomic
- Dependency: config_loading

Distinguish focused, shown-but-not-focused, and unshown buffers in the buffer line.

## buffer_color_render

- Role: atomic
- Dependency: buffer_color_states

Apply the configured background and each state foreground and background.

## buffer_color_tests

- Role: atomic
- Dependency: buffer_color_render

Verify state-specific colors and defaults with multiple visible and hidden buffers.

## divider_style

- Role: atomic
- Dependency: config_loading

Apply configured characters and color to existing horizontal and vertical dividers without changing default geometry.

## divider_tests

- Role: atomic
- Dependency: divider_style

Verify custom divider appearance and existing defaults.

## margin_style

- Role: atomic
- Dependency: config_loading

Apply the configured fill and color to unused space around smaller buffer views.

## margin_tests

- Role: atomic
- Dependency: margin_style

Verify custom and default fill in differently sized views of the same buffer.

## resize_apply

- Role: atomic
- Dependency: config_loading

Use the configured step for window resizing while retaining the current default.

## resize_tests

- Role: atomic
- Dependency: resize_apply

Verify configured and default resize steps and boundary behavior.

## config_startup

- Role: atomic
- Dependency: config_validate

Integrate configuration loading into client and session-server startup and provide the resulting settings to their consumers. Define which settings belong to an attachment and which belong to a session.

## config_start_tests

- Role: atomic
- Dependency: config_startup

Verify settings reach the client and server, including attachment to an existing session and changes to the configuration between launches.

## buffer_line_markers

- Dependency: configuration

Allow independent prefix and suffix characters for buffer names in each buffer-line state: focused, shown in another rmux window, and unshown. Configure them alongside the corresponding colors in ~/.config/rmux/config.toml. Support ASCII and Unicode characters, including Nerd Font glyphs, and account for their terminal display widths. Preserve the current focused-buffer brackets and other existing appearance as defaults.

## omp_paste_submission

When OMP runs inside rmux, pasting multiline text with Ctrl+Shift+V can submit lines as separate messages without pressing Enter, causing the agent to start before receiving the full input. The reported example was a paragraph with a trailing newline. Outside rmux, the same paste remains in the chat input without submission. Reproduce the difference, identify and fix the underlying input-handling issue, and verify that multiline and trailing-newline pastes remain intact without being sent until explicitly submitted.

## rename_word_editing

In the buffer rename prompt, make Ctrl-Backspace delete the preceding word without leaving rename mode. Support Ctrl-Left and Ctrl-Right to move the cursor between words while editing the name.

## omp_resize_crash

Fix the rmux client disconnect reported during repeated st floating-mode toggles and when resuming a busy OMP session. Diagnostic logs captured the server disconnecting the client because its 64-message output queue filled; the rmux server and OMP process remained alive. Prevent output bursts from disconnecting clients while preserving terminal output and session responsiveness, and verify resizing and busy OMP sessions.

The user previously observed the problem with one OMP session and more often with two. Missing cursor-position replies were an earlier unconfirmed hypothesis.

## vim_mode

- Scope: coordinated
- Difficulty: 2 kyu
- Children: vim_research & vim_history & vim_transitions & vim_navigation & vim_search & vim_selection & vim_app_control & vim_acceptance & vim_config
- Role: material

Provide Vim-style navigation, search and selection scoped to the focused buffer, following dotFiles st-meta-vim-full unless specified otherwise. Share mode, navigation, search and selection state across windows and attached clients displaying the same buffer; different buffers remain independent. Retain about 2,000 terminal history rows per buffer. Dividers, borders, gaps and unused-space padding are display decorations, not buffer contents: exclude them from history, search, selection and copied text. Insert mode passes ordinary input through; Alt+Escape enters Normal, Alt+d/f enter and scroll, and Ctrl+f opens search. Normal Escape/i returns to Insert; v, V and Ctrl+v enter character, line and block Visual modes. Visual Escape clears selection and returns to Normal; y copies and returns to Insert. Search from Visual retains the selection; comma and semicolon navigate matches. Applications can disable rmux Vim bindings for their buffer, leaving window-management shortcuts available; Neovim integration restores them on exit. OMP should remain navigable. Test initially with st -V; dynamic st control is future work, not a dependency. Do not implement mouse yanks. Difficulty: coordinated changes to terminal history, input, rendering and application control; exact protocol and search interaction need investigation.

## vim_research

- Scope: coordinated
- Difficulty: 4 kyu
- Uncertainty: high
- Role: composite
- Children: vim_observe & vim_design

Investigate the installed reference and actual OMP rendering, replay and alternate-screen behavior before selecting a history design. High uncertainty: cached sources may differ from the installed binary. No running user sessions should be disturbed.

## vim_history

- Scope: coordinated
- Difficulty: 3 kyu
- Role: composite
- Children: history_work
- Dependency: vim_history_design & omp_trace

Retain bounded terminal history and provide one shared navigation view per buffer, rendered in every window and attached client displaying it, without disrupting live output processing. Keep dividers, borders, gaps and padding outside the history. Difficulty: resize, replay, alternate screens, concurrent output and multiple clients require careful handling. Depends on the history design and OMP observations.

## vim_transitions

- Scope: coordinated
- Difficulty: 4 kyu
- Role: composite
- Children: transitions_work
- Dependency: vim_history_design & vim_control_design

Handle Insert, Normal and the three Visual modes per buffer without intercepting application input in Insert mode except agreed entry bindings. Share mode state between windows and attached clients displaying the same buffer, while keeping different buffers independent. Difficulty: state and input routing must remain consistent across clients. Depends on the view representation and application-control design.

## vim_navigation

- Scope: coordinated
- Difficulty: 4 kyu
- Role: composite
- Children: navigation_work
- Dependency: history_views & transitions_verify & vim_reference

Reproduce relevant st motions, counts, scrolling and cursor feedback in a shared buffer history view. Difficulty: movement across history, wrapped rows and resize must remain consistent. Depends on history access and mode transitions.

## vim_search

- Scope: coordinated
- Difficulty: 4 kyu
- Role: composite
- Children: search_work
- Dependency: navigation_verify & vim_reference

Reproduce reference search and highlighting in buffer content, sharing search state across views of the same buffer while preserving the originating Normal or Visual context. Exclude dividers, borders, gaps and padding from search. Difficulty: Visual search interaction needs explicit design. Depends on navigation and the reference behavior catalog.

## vim_selection

- Scope: coordinated
- Difficulty: 4 kyu
- Role: composite
- Children: selection_work
- Dependency: navigation_verify & visual_entry

Select and copy only the focused buffer content, with character, line and rectangular shapes and reference-style feedback. Share selection across windows and clients displaying that buffer; exclude dividers, borders, gaps and padding. Difficulty: terminal cells, wide characters and line boundaries affect copied text. Depends on navigation and Visual entry.

## vim_app_control

- Scope: coordinated
- Difficulty: 3 kyu
- Role: composite
- Children: app_control_work
- Dependency: vim_control_design

Provide buffer-scoped enable and disable controls and a Neovim hook, without disabling rmux window shortcuts. Difficulty: restoration, nesting and unexpected exits need reliable semantics. Depends on application-control design.

## vim_acceptance

- Scope: coordinated
- Difficulty: 4 kyu
- Dependency: vim_navigation & vim_search & vim_selection & vim_app_control & vim_config
- Role: composite
- Children: vim_end_to_end & vim_release

Compare real st and rmux interactions, verify OMP and Neovim end to end, document the feature and bump the package version. Difficulty: terminal lifecycle and real application behavior need integration testing. Depends on navigation, search, selection, application control and configurable bindings.

## vim_config

- Scope: coordinated
- Difficulty: 4 kyu
- Dependency: vim_navigation & vim_search & vim_selection
- Role: composite
- Children: config_work

Allow users to configure Vim-mode actions and keybindings using the existing rmux configuration. Preserve the agreed st-style bindings as defaults, while supporting alternatives such as n and Shift+n for search matches. Difficulty: mode-specific input and conflicts with other bindings need a clear resolution. Depends on the Vim navigation, search and selection behavior.

## vim_observe

- Role: molecule
- Scope: coordinated
- Difficulty: 4 kyu
- Children: vim_reference & omp_replay & omp_trace

Investigate reference and OMP behavior. Scope: coordinate the listed tasks as one reviewable outcome. Difficulty: follow the parent task and its dependencies; resolve open questions before implementation.

## vim_reference

- Role: atomic

Inspected dotFiles/st-0.8.5/normalMode.c, config.h, st.c and x.c. Reference supports counted movement, word motions, search with smart case, comma/semicolon match movement, three Visual shapes, text-object yanks and clipboard feedback. Keep specified rmux differences, including buffer scope and no mouse yanks.

## omp_replay

- Role: atomic

The dotfiles OMP extension omp/agent/extensions/rerender.ts registers /rerender and calls ctx.reload(). An isolated --no-session PTY run emitted two CSI 3 J scrollback clears on /rerender, without entering the alternate screen; it exited normally.

## omp_trace

- Role: atomic

Isolated --no-session OMP PTY runs exercised startup, resize, a synthetic shell-output transcript, /rerender and normal exit without touching active sessions. Resize temporarily entered and left the alternate screen and cleared scrollback; /rerender cleared scrollback and replayed the synthetic marker. Subsequent acceptance tested a real local Ollama assistant response inside rmux: Vim search and yank returned the exact marker before and after /rerender.

## vim_design

- Role: molecule
- Scope: coordinated
- Difficulty: 4 kyu
- Children: vim_history_design & vim_control_design
- Dependency: vim_observe

Choose history and control designs. Scope: coordinate the listed tasks as one reviewable outcome. Difficulty: follow the parent task and its dependencies; resolve open questions before implementation.

## vim_history_design

- Role: atomic

Keep the authoritative vt100 parser and approximately 2,000 scrollback rows in each server buffer. Maintain one navigation position per buffer, synchronized across clients and windows. Send historical snapshots separately from the live client parser, leaving live PTY output and terminal replies active. Clamp or rebase view and selection across eviction, resize, CSI 3 J replay and temporary alternate-screen transitions; exclude rmux decorations.

## vim_control_design

- Role: atomic

Applications send an OSC 777;rmux-app;acquire|release;PID request through their buffer PTY. The server tracks requesting process identities by PID and process start time, scopes each request to the originating buffer, prunes dead owners and leaves unrelated rmux shortcuts enabled. The Neovim hook acquires on entry and resume, and releases on suspend and exit; a remaining live owner keeps bindings disabled.

## history_work

- Role: molecule
- Scope: coordinated
- Difficulty: 4 kyu
- Children: history_capacity & history_access & history_views & history_lifecycle & history_verify

Implement and verify buffer history. Scope: coordinate the listed tasks as one reviewable outcome. Difficulty: follow the parent task and its dependencies; resolve open questions before implementation.

## history_capacity

- Role: atomic

Set the agreed approximate 2,000-row bound and define how overflow evicts old rows.

## history_access

- Role: atomic

Provide historical terminal cells for buffer navigation while preserving attributes and the live screen; exclude rmux decorations.

## history_views

- Role: atomic

Store one navigation position per buffer, shared across its windows and attached clients; keep different buffers independent.

## history_lifecycle

- Role: atomic

Keep view positions and selections valid through output, eviction, reset, replay and resize.

## history_verify

- Role: atomic

Test bounds, shared views across windows and attached clients, isolation between buffers, differently sized windows, attach, live output, resize, resets and OMP replay as applicable. Verify decorations never enter history.

## transitions_work

- Role: molecule
- Scope: coordinated
- Difficulty: 4 kyu
- Children: vim_entry & vim_exit & visual_entry & visual_escape & transitions_verify

Implement and verify mode transitions. Scope: coordinate the listed tasks as one reviewable outcome. Difficulty: follow the parent task and its dependencies; resolve open questions before implementation.

## vim_entry

- Role: atomic

Implement Alt+Escape and Alt+d/f from Insert, including five-row scrolling.

## vim_exit

- Role: atomic

Return to Insert on Escape or i and restore ordinary input routing.

## visual_entry

- Role: atomic

Enter character, line or block Visual mode using v, V or Ctrl+v from Normal.

## visual_escape

- Role: atomic

Clear the selection and return to Normal on Escape.

## transitions_verify

- Role: atomic

Test each agreed transition, shared state across windows and clients, isolation between buffers and unbound application input.

## navigation_work

- Role: molecule
- Scope: coordinated
- Difficulty: 4 kyu
- Children: vim_motions & vim_scrolling & vim_feedback & navigation_verify

Implement and verify navigation. Scope: coordinate the listed tasks as one reviewable outcome. Difficulty: follow the parent task and its dependencies; resolve open questions before implementation.

## vim_motions

- Role: atomic

Implement reference movement commands and numeric counts over buffer history.

## vim_scrolling

- Role: atomic

Implement reference scrolling commands and keep the navigation cursor visible.

## vim_feedback

- Role: atomic

Render the shared navigation cursor and mode feedback in windows displaying the buffer without affecting different buffers.

## navigation_verify

- Role: atomic

Test motions, counts, scroll bounds, focus, shared buffer views across windows and attached clients, and isolation between buffers.

## search_work

- Role: molecule
- Scope: coordinated
- Difficulty: 4 kyu
- Children: search_visual_design & search_prompt & search_matches & search_verify

Design and implement search. Scope: coordinate the listed tasks as one reviewable outcome. Difficulty: follow the parent task and its dependencies; resolve open questions before implementation.

## search_visual_design

- Role: atomic

Specify prompt cancellation, confirmation, match navigation and selection-anchor behavior with the user before implementation.

## search_prompt

- Role: atomic

Open search with Ctrl+f from Insert, Normal and Visual; return to the appropriate context on confirmation or cancellation.

## search_matches

- Role: atomic

Implement incremental smart-case search, match highlighting, comma forward and semicolon backward, plus applicable reference search bindings.

## search_verify

- Role: atomic

Test case sensitivity, both directions, no matches, prompt transitions, shared state across views, isolation between buffers, decoration exclusion and Visual selection retention.

## selection_work

- Role: molecule
- Scope: coordinated
- Difficulty: 4 kyu
- Children: selection_ranges & selection_render & selection_yank & selection_verify

Implement and verify Visual selection. Scope: coordinate the listed tasks as one reviewable outcome. Difficulty: follow the parent task and its dependencies; resolve open questions before implementation.

## selection_ranges

- Role: atomic

Track character, whole-line and rectangular selection from anchor to cursor.

## selection_render

- Role: atomic

Highlight selected buffer cells in every window displaying that buffer, without highlighting decorations or different buffers.

## selection_yank

- Role: atomic

Yank the selected text to the clipboard, provide feedback and return to Insert.

## selection_verify

- Role: atomic

Test each shape, reversed endpoints, text boundaries, clipboard content, shared selection across windows and clients, and isolation between buffers. Verify differently sized windows and scrolling never select or copy dividers, borders, gaps or padding.

## app_control_work

- Role: molecule
- Scope: coordinated
- Difficulty: 4 kyu
- Children: app_control & nvim_hook & app_control_verify

Implement application binding control. Scope: coordinate the listed tasks as one reviewable outcome. Difficulty: follow the parent task and its dependencies; resolve open questions before implementation.

## app_control

- Role: atomic

Provide an application-accessible control for disabling and restoring rmux Vim bindings in the correct buffer.

## nvim_hook

- Role: atomic

Provide a minimal Neovim Lua integration that disables rmux Vim bindings while active and restores them on exit.

## app_control_verify

- Role: atomic

Test Neovim lifecycle, restoration and other buffers, including relevant failure and nesting cases.

## config_work

- Role: molecule
- Scope: coordinated
- Difficulty: 4 kyu
- Children: vim_config_design & vim_config_impl & vim_config_verify

Implement and verify configurable bindings. Scope: coordinate the listed tasks as one reviewable outcome. Difficulty: follow the parent task and its dependencies; resolve open questions before implementation.

## vim_config_design

- Role: atomic

Specify how users map keys to Vim actions, including mode-specific bindings and conflicts, consistently with existing rmux configuration.

## vim_config_impl

- Role: atomic
- Dependency: vim_config_design

Apply configured Vim bindings while retaining the agreed defaults for omitted settings.

## vim_config_verify

- Role: atomic
- Dependency: vim_config_impl

Test default bindings and overrides, including n and Shift+n for next and previous search matches, and mode-specific conflicts.

## vim_end_to_end

- Role: molecule
- Scope: coordinated
- Difficulty: 4 kyu
- Children: vim_compare & omp_acceptance & nvim_acceptance

Verify real terminal workflows. Scope: coordinate the listed tasks as one reviewable outcome. Difficulty: follow the parent task and its dependencies; resolve open questions before implementation.

## vim_compare

- Role: atomic

Exercise matching navigation, search and selection scenarios in st and rmux using st -V for rmux.

## omp_acceptance

- Role: atomic

Navigate, search and copy earlier OMP conversation output while OMP is running, including after re-render.

## nvim_acceptance

- Role: atomic

Confirm Neovim receives its bindings while OMP remains navigable in another buffer.

## vim_release

- Role: molecule
- Scope: coordinated
- Difficulty: 4 kyu
- Children: vim_docs & vim_version
- Dependency: vim_end_to_end & vim_config

Document and version Vim mode. Scope: coordinate the listed tasks as one reviewable outcome. Difficulty: follow the parent task and its dependencies; resolve open questions before implementation.

## vim_docs

- Role: atomic
- Dependency: vim_config & vim_compare & omp_acceptance & nvim_acceptance

Document Vim mode in the repository docs, including default and configurable bindings with an n and Shift+n search example, 2,000-row history, shared buffer-scoped navigation and selection, application control, st -V setup and intentional differences from st.

## vim_version

- Role: atomic
- Dependency: vim_docs

After implementation, verification and documentation, update the package version in Cargo.toml and affected lockfile metadata according to the repository Semantic Versioning policy; verify the resulting package version.

## remote_sessions

- Scope: coordinated
- Difficulty: 3 kyu
- Children: remote_addresses & remote_control & remote_tunnel & remote_acceptance & remote_release
- Role: material

Add native remote session management using the system SSH client and a forwarded Unix socket. Support new, up, attach and kill with host:session or user@host:session, and ls with an optional host; ls, ls local and ls localhost list only local sessions. Disallow colon and at-sign in session names, including local names; existing sessions with such names need no migration or transitional support. Preserve other local behavior. Run the client and renderer locally and session processes remotely, reusing remote runtime path resolution and session lifecycle logic. SSH handles authentication and configuration; rmux must be installed remotely. Reuse an authenticated SSH connection within one invocation so discovery, lifecycle operations and forwarding do not unnecessarily prompt for authentication multiple times. Remote failures must never target a local session. Prediction and proactive history synchronization are separate work. The coordinated work is difficult because lifecycle, argument fidelity, SSH forwarding and failure cleanup must work together; it has no unfinished prerequisites.

## remote_addresses

- Scope: local
- Difficulty: 5 kyu
- Children: address_work
- Role: composite

Define the command-line boundary between local names and remote destinations. This local change requires care around the intentional name compatibility break and malformed addresses; it has no prerequisites.

## remote_control

- Scope: coordinated
- Difficulty: 3 kyu
- Children: remote_prepare_work & remote_command_work
- Dependency: remote_addresses
- Role: composite

Reuse remote rmux runtime path resolution, locking and lifecycle operations for create, attach-or-create, socket discovery, listing and safe termination. Preserve remote cwd and argv without shell injection or lost argument boundaries. This coordinated work is difficult because SSH invokes a remote shell and lifecycle races must retain existing semantics; it depends on address parsing.

## remote_tunnel

- Scope: coordinated
- Difficulty: 3 kyu
- Children: ssh_transport_work & forward_work
- Dependency: remote_control
- Role: composite

Keep the existing server protocol and local renderer, using a private forwarded Unix socket and the system SSH client. Reuse one authenticated connection for remote operations and forwarding within an invocation. The coordinated work is difficult because authentication prompts, forwarding readiness, cleanup and disconnects must be handled without affecting the remote session; it depends on remote lifecycle and socket discovery.

## remote_acceptance

- Scope: coordinated
- Difficulty: 4 kyu
- Children: remote_e2e_work
- Dependency: remote_tunnel
- Role: composite

Exercise the full local-client and remote-server workflow over real SSH, including persistence, shared views and failure isolation. This coordinated verification is difficult because it spans both hosts and SSH lifecycle behavior; it depends on the remote control and tunnel work.

## remote_release

- Scope: coordinated
- Difficulty: 5 kyu
- Children: remote_release_work
- Dependency: remote_acceptance
- Role: composite

Describe the user-facing syntax, SSH and remote-install prerequisites, lifecycle and compatibility break. This coordinated release work requires care because local session names change; it follows successful remote verification.

## address_work

- Role: molecule
- Scope: local
- Difficulty: 4 kyu
- Children: remote_names & remote_parse & remote_list_parse & remote_parse_tests

Parse supported local and remote destinations and test the name restriction. Until remote dispatch is implemented, reject remote operations rather than target local sessions. This local work has no prerequisites.

## remote_names

- Role: atomic

## remote_parse

- Role: atomic

## remote_list_parse

- Role: atomic

Treat ls without a target, ls local and ls localhost as local; other host and user-at-host targets are remote.

## remote_parse_tests

- Role: atomic

Cover valid addresses, SSH aliases, reserved local list targets, invalid names and malformed destinations.

## remote_prepare_work

- Role: molecule
- Scope: coordinated
- Difficulty: 4 kyu
- Children: remote_prepare & remote_socket_path
- Dependency: remote_addresses

Reuse remote session lifecycle and runtime path resolution, preserving process and SSH stream lifetimes. This coordinated work follows address parsing.

## remote_prepare

- Role: atomic

Reuse existing remote lifecycle checks and locking; preserve new and up semantics and initialize the remote session without starting a remote interactive client. Ensure the new server does not retain the SSH subprocess standard input, output or error streams, so the remote creation command can finish while the session stays running.

## remote_socket_path

- Role: atomic

## remote_command_work

- Role: molecule
- Scope: coordinated
- Difficulty: 4 kyu
- Children: remote_argv & remote_commands & remote_control_tests
- Dependency: remote_addresses

Preserve remote command arguments and reuse remote list and kill operations; test the lifecycle and argument handling. This coordinated work follows address parsing.

## remote_argv

- Role: atomic

Preserve argument boundaries and shell escaping, including spaces, quotes and shell metacharacters; paths and commands refer to the remote host.

## remote_commands

- Role: atomic

Reuse remote listing and safe kill checks, with no local session fallback.

## remote_control_tests

- Role: atomic

Cover existing and missing sessions, new and up semantics, custom cwd and command arguments, shell metacharacters, and concurrent creation. Verify remote creation returns without waiting for the running server to close SSH standard streams.

## ssh_transport_work

- Role: molecule
- Scope: coordinated
- Difficulty: 4 kyu
- Children: ssh_connection & remote_connection_reuse
- Dependency: remote_control

Authenticate before raw mode and reuse the connection for remote operations and forwarding. This coordinated work follows remote lifecycle support.

## ssh_connection

- Role: atomic

Use system SSH configuration and allow interactive authentication to complete before the local rmux client enters terminal raw mode.

## remote_connection_reuse

- Role: atomic

Share the connection across remote session preparation, socket discovery and forwarding so the user is not unnecessarily asked to authenticate multiple times. OpenSSH multiplexing is one possible approach.

## forward_work

- Role: molecule
- Scope: coordinated
- Difficulty: 4 kyu
- Children: tunnel_client & tunnel_forward & tunnel_ready & tunnel_cleanup & tunnel_failures & tunnel_tests
- Dependency: ssh_transport_work

Connect the local client through a private forward, confirm readiness with the attach handshake, and handle cleanup and failure without local fallback. This coordinated work follows remote lifecycle support.

## tunnel_client

- Role: atomic

Preserve the session name in the handshake and existing capability checks.

## tunnel_forward

- Role: atomic

Establish a private local Unix socket forward to the remote session socket over the authenticated SSH connection, without colliding with local session sockets.

## tunnel_ready

- Role: atomic

Wait for the local forward to become ready, then use the existing attachment handshake as the final remote connectivity check: a local socket alone does not prove that the remote session socket is reachable.

## tunnel_cleanup

- Role: atomic

Handle normal detach, connection failure and interruption without terminating the remote session, affecting another forward or closing an independently owned SSH connection.

## tunnel_failures

- Role: atomic

Keep remote failures separate from local create, attach and kill operations.

## tunnel_tests

- Role: atomic

Cover authentication and forwarding failures, interrupted and repeated attachments, socket isolation, incompatible capabilities and session survival. Verify authentication completes before raw mode, one invocation does not unnecessarily authenticate multiple times, and an available local forward with an unreachable remote socket fails the attach handshake.

## remote_e2e_work

- Role: molecule
- Scope: coordinated
- Difficulty: 4 kyu
- Children: remote_lifecycle_verify & remote_detach_verify & remote_views_verify & remote_failure_verify & remote_local_verify
- Dependency: remote_tunnel

Exercise SSH lifecycle, persistence, shared views, failures and existing local workflows. This coordinated verification follows SSH forwarding.

## remote_lifecycle_verify

- Role: atomic

Check local-only listing variants, an SSH alias, remote cwd and command execution, and isolation from similarly named local sessions.

## remote_detach_verify

- Role: atomic

Reconnect after disconnect and confirm remote processes and session state remain available.

## remote_views_verify

- Role: atomic

Check local and remote attachments share layout and buffer state; exercise resizing, Vim navigation and yank to the local clipboard.

## remote_failure_verify

- Role: atomic

Exercise unreachable hosts, authentication and forwarding failures, missing remote rmux and missing sessions while checking local session isolation.

## remote_local_verify

- Role: atomic

Check local CLI and launcher behavior apart from the intentional session-name restriction.

## remote_release_work

- Role: molecule
- Scope: coordinated
- Difficulty: 4 kyu
- Children: remote_docs & remote_version
- Dependency: remote_acceptance

Document the remote workflow and apply the repository versioning policy after acceptance. This coordinated release work follows remote verification.

## remote_docs

- Role: atomic

Document SSH configuration, remote installation, list targets, remote cwd and commands, local clipboard behavior, and the colon and at-sign naming restriction.

## remote_version

- Role: atomic

Apply the repository semantic-versioning policy for the added functionality and name compatibility break.

## input_prediction

- Role: material
- Scope: coordinated
- Difficulty: 2 kyu
- Uncertainty: high
- Dependency: remote_sessions
- Children: prediction_design & latency_infrastructure & prediction_state & vim_prediction & lazy_history & extended_prediction & prediction_acceptance & prediction_release & prediction_review

Make Vim mode responsive under reasonable network latency. The server remains authoritative and state is shared across clients. Use the same prediction path for local and remote clients and reuse the existing Vim engine on authoritative row-backed terminal data. Keep vt100 parsing on the server; synchronize changed cells or rows incrementally, measure bandwidth, and do not fork or replace vt100 unless necessary. Start with bounded, safe cursor prediction and expand only when synchronized state and history make an action reliable. Transfer the current screen on attach, accumulate local history as output arrives, and fetch missing history lazily. Reconcile ordered pending input against server revisions, fall back safely on incomplete or conflicting state, and resume only when valid. Never duplicate PTY or application effects; show yank feedback speculatively but write the initiating client clipboard only once after authoritative confirmation. Do not predict split-window operations, buffer switches, or other application-controlled actions unless later explicitly proven safe. Verify fidelity through fragmented escapes, recovery, resize, alternate screens and history changes. Preserve existing rmux and local/remote session behavior.

## prediction_design

- Role: composite
- Children: prediction_constraints
- Scope: coordinated
- Difficulty: 3 kyu

Specify invariants, permitted side effects, compatibility, user control, and the terminal/history representation that makes client prediction safe.

## latency_infrastructure

- Role: composite
- Children: relay_core
- Scope: coordinated
- Difficulty: 3 kyu

Exercise real Unix-socket clients and servers under controlled delay with independent directional queues, concurrent in-flight traffic, and deterministic gates.

## prediction_state

- Role: composite
- Children: initial_attach & incremental_state
- Dependency: prediction_design
- Scope: coordinated
- Difficulty: 3 kyu

Attach with authoritative current-screen cells, row identities and Vim continuation state, not all retained history. Synchronize only changed rows or cells during ordinary output; never rely on reconstructing hidden vt100 parser state. Use ordered revisions, capability checks and recovery. Measure traffic before adding compression or complicated synchronization.

## vim_prediction

- Role: composite
- Children: cursor_prediction & prediction_reconcile & cursor_latency
- Dependency: prediction_state & latency_infrastructure
- Scope: coordinated
- Difficulty: 3 kyu

Reuse the existing Vim engine to predict simple cursor movement; use one toggle and reconcile authoritative state with pending input safely.

## lazy_history

- Role: composite
- Children: history_accumulation
- Dependency: vim_prediction
- Scope: coordinated
- Difficulty: 3 kyu

Accumulate history incrementally and retrieve missing rows on demand, retaining exact terminal row identity, wrapping, and cell contents within explicit memory bounds.

## extended_prediction

- Role: composite
- Children: scroll_modes & search_prediction & visual_yank
- Dependency: vim_prediction & lazy_history
- Scope: coordinated
- Difficulty: 3 kyu

Add scrolling/counts/modes, search, and visual selection/yank in separate molecules with authoritative fallback where state is incomplete.

## prediction_acceptance

- Role: composite
- Children: latency_acceptance & effects_and_compat
- Dependency: latency_infrastructure & vim_prediction & lazy_history & extended_prediction
- Scope: coordinated
- Difficulty: 3 kyu

Prove behavior under latency, concurrency, terminal output, session boundaries, and existing local/remote workflows with prediction enabled and disabled.

## prediction_release

- Role: composite
- Children: release_artifacts
- Dependency: prediction_acceptance
- Scope: coordinated
- Difficulty: 3 kyu

Document behavior, safety/fallback, clipboard confirmation, and reproducible latency comparisons; update package version after acceptance.

## prediction_constraints

- Role: molecule
- Children: prediction_invariants & prediction_side_effects & prediction_controls & prediction_protocol & history_representation
- Dependency: remote_sessions
- Scope: coordinated
- Difficulty: 4 kyu

Resolve state invariants, effect ownership, protocol compatibility, controls, and the safe representation of terminal history.

## prediction_invariants

- Role: atomic
- Dependency: remote_sessions

Maintain a coherent server checkpoint with a monotonic state revision and the originating client input sequence it includes. An input acknowledgement alone does not confirm that matching state has arrived: retire a pending input only when its authoritative effect is included in the installed checkpoint. Keep bounded, ordered pending inputs with buffer and focus context. Apply each new checkpoint atomically, then replay only still-pending safe inputs in their original order. Server-side ordering must include competing clients, terminal output, resize and shared focus changes. On gaps, snapshot recovery, stale context or reconnect, invalidate unsafe predictions until a coherent base is available; never replay input from a previous connection.

## prediction_side_effects

- Role: atomic
- Dependency: remote_sessions

Send each original input to the server once. Prediction, reconciliation, history fetch and replay are visual/state computations only: they must not send input again, write to the PTY or update the clipboard. Application-controlled bindings and uncertain modes or targets use server-authoritative behavior. The server computes yank text; only the initiating client writes its clipboard after receiving the authoritative yank. Do not duplicate that write.

## prediction_controls

- Role: atomic
- Dependency: remote_sessions

Use one client-side prediction toggle for local and remote attachments and for the latency comparison. Prediction remains disabled for ordinary use until cursor prediction and reconciliation have been verified together. Disabling it preserves existing authoritative behavior.

## prediction_protocol

- Role: atomic
- Dependency: remote_sessions

Negotiate an explicit prediction protocol capability on attachment. Use revised state only when both peers support its ordering and checkpoint semantics. If either peer lacks support or synchronization becomes invalid, retain server-authoritative behavior; do not interpret an acknowledgement as a complete state checkpoint.

## history_representation

- Role: atomic
- Dependency: remote_sessions

The server terminal parser is authoritative. Synchronize a row-backed representation containing cell contents, attributes, wrapping and retained-row coordinates. Track ordinary primary-screen scroll and eviction; observe terminal control sequences across output chunks and invalidate the affected cache epoch for ambiguous row movement, partial scroll regions, reset, resize, alternate screens or other uncertain state. Never infer identity from matching contents. Missing or invalidated history falls back to the server. Send only the current screen initially, accumulate history incrementally, and fetch missing older rows on demand. Do not modify, fork or replace vt100 unless necessary. Bound cached rows, requests and pending inputs; fetching never resubmits input.

## relay_core

- Role: molecule
- Children: latency_relay & latency_queues & latency_gates & latency_verify
- Scope: coordinated
- Difficulty: 4 kyu

Build the relay core independently of prediction; preserve ordered byte streams without blocking client handling.

## latency_relay

- Role: atomic

Create isolated runtime socket paths and relay real client/server connections without disturbing existing sessions.

## latency_queues

- Role: atomic

Delay each direction independently while preserving order and allowing multiple inputs in flight; do not block the client event loop or turn ordinary delay into unintended backpressure.

## latency_gates

- Role: atomic

Provide controls to hold and release directional traffic at known points for reproducible race and ACK tests.

## latency_verify

- Role: atomic

Test directional delays, ordering, concurrent sessions, socket isolation, and cleanup on normal and failed shutdown.

## initial_attach

- Role: molecule
- Children: history_initial & vim_state_transfer & state_compatibility
- Dependency: prediction_design & relay_core
- Scope: coordinated
- Difficulty: 4 kyu

Transfer the authoritative current-screen cells and the continuation state needed to start prediction; identify retained and cached row ranges without transferring complete history. Establish a coherent capability-negotiated checkpoint and retain server-authoritative fallback.

## history_initial

- Role: atomic
- Dependency: prediction_design & relay_core

Send authoritative current-screen cells, attributes, wrapped-row boundaries and row identities on attach; identify cached and server-retained history separately without transferring complete history.

## vim_state_transfer

- Role: atomic
- Dependency: prediction_design & relay_core

Transfer only shared Vim-engine state required for correct continuation, including mode, counts and sequences, search and selection anchors as applicable; fall back when continuation state is unavailable.

## state_compatibility

- Role: atomic
- Dependency: prediction_design & relay_core

Keep server-authoritative behavior when peer capabilities or state formats do not match.

## incremental_state

- Role: molecule
- Children: history_changes & state_revisions & state_recovery & history_resize & state_tests & row_bandwidth
- Dependency: initial_attach & relay_core
- Scope: coordinated
- Difficulty: 4 kyu

Synchronize ordinary terminal output and Vim state updates incrementally after the initial attach snapshot.

## history_changes

- Role: atomic
- Dependency: initial_attach & relay_core

Synchronize ordinary output as incremental authoritative changed cells or rows, not raw terminal bytes interpreted by a second parser. Do not repeatedly send complete screens or retained history; measure traffic before adding compression or elaborate optimization.

## state_revisions

- Role: atomic
- Dependency: initial_attach & relay_core

Associate server processing, client ACK, buffer state, and shared focus with monotonic ordering/revisions.

## state_recovery

- Role: atomic
- Dependency: initial_attach & relay_core

Detect gaps and restore a valid authoritative snapshot before resuming prediction.

## history_resize

- Role: atomic
- Dependency: initial_attach & relay_core

Keep screen dimensions, cursor and relevant Vim state consistent across resize.

## state_tests

- Role: atomic
- Dependency: initial_attach & relay_core

Cover initial screen, incremental changed-row traffic, fragmented escape sequences, recovery, revisions, resize, alternate screens, history changes and unsupported peers. Compare rendered cells and attributes rather than raw output bytes.

## cursor_prediction

- Role: molecule
- Children: prediction_engine & prediction_motion & prediction_input_once & prediction_ui_toggle & prediction_unit_tests
- Dependency: prediction_state & latency_infrastructure
- Scope: coordinated
- Difficulty: 4 kyu

Reuse the established engine for a narrow safe cursor-motion subset; pass original input through exactly once.

## prediction_engine

- Role: atomic
- Dependency: prediction_state & latency_infrastructure

Invoke the shared engine against client prediction state rather than a separate key interpreter.

## prediction_motion

- Role: atomic
- Dependency: prediction_state & latency_infrastructure

Predict simple navigation first; leave unsupported motions and uncertain commands authoritative.

## prediction_input_once

- Role: atomic
- Dependency: prediction_state & latency_infrastructure

Preserve normal PTY passthrough and app control; local prediction and replay never resubmit input.

## prediction_ui_toggle

- Role: atomic
- Dependency: prediction_state & latency_infrastructure

Use the same control and behavior for local and remote clients.

## prediction_unit_tests

- Role: atomic
- Dependency: prediction_state & latency_infrastructure

Test simple cursor prediction under latency, including the shared local/remote path, prediction disabled, unsafe-state fallback, application-controlled bindings and PTY passthrough.

## prediction_reconcile

- Role: molecule
- Children: pending_predictions & confirm_predictions & replay_predictions & conflict_fallback & reconcile_effects & reconcile_redraw & prediction_bounds & reconcile_tests
- Dependency: cursor_prediction & relay_core
- Scope: coordinated
- Difficulty: 4 kyu

Maintain authoritative state plus ordered optimistic actions; match ACKs, replay safe input, and bound queued state.

## pending_predictions

- Role: atomic
- Dependency: cursor_prediction & relay_core

Record input order, originating client, buffer/focus context, and authoritative base revision.

## confirm_predictions

- Role: atomic
- Dependency: cursor_prediction & relay_core

Retire only predictions confirmed by corresponding authoritative revision and ACK.

## replay_predictions

- Role: atomic
- Dependency: cursor_prediction & relay_core

Replay in original order only when updated authoritative state and context permit.

## conflict_fallback

- Role: atomic
- Dependency: cursor_prediction & relay_core

Discard unsafe predictions when shared focus, ownership, or state is ambiguous and resume from authority.

## reconcile_effects

- Role: atomic
- Dependency: cursor_prediction & relay_core

Keep rollback/replay visual-only; never repeat PTY, clipboard, or application side effects.

## reconcile_redraw

- Role: atomic
- Dependency: cursor_prediction & relay_core

Keep displayed cursor stable when server confirms predicted state.

## prediction_bounds

- Role: atomic
- Dependency: cursor_prediction & relay_core

Bound pending actions, bytes and synchronization queues. On a stalled connection or exceeded limit, fall back to authoritative behavior without losing or duplicating input; resume prediction only with coherent state.

## reconcile_tests

- Role: atomic
- Dependency: cursor_prediction & relay_core

Exercise in-flight actions, delayed ACKs, mismatches, other-client changes, focus changes, limits, fallback, and resumption.

## history_accumulation

- Role: molecule
- Children: history_incremental & history_cells & history_fetch & history_prefetch & history_bounds & history_cache_tests
- Dependency: vim_prediction
- Scope: coordinated
- Difficulty: 4 kyu

Accumulate locally observed history and request missing older rows on demand. Preserve row identity, wrapping and cell contents without assuming the vt100 parser can prepend rows. Bound the cache and outstanding requests; handle truncation, history clearing, alternate screens, resize, stale responses and reconnects. Fall back to server behavior when history is insufficient.

## history_incremental

- Role: atomic
- Dependency: vim_prediction

Accumulate locally observed history using stable retained-row coordinates through ordinary scrolling and eviction. Observe fragmented terminal sequences and invalidate affected caches whenever row identity is ambiguous; do not infer identities from contents. Fall back to authoritative server behavior when cache coverage is uncertain.

## history_cells

- Role: atomic
- Dependency: vim_prediction

Preserve authoritative wrapped-row boundaries, Unicode cell contents, widths and terminal attributes in the row-backed representation used by the shared Vim engine and renderer.

## history_fetch

- Role: atomic
- Dependency: vim_prediction

Request missing row ranges when needed; return authoritative data or safely fall back when unavailable.

## history_prefetch

- Role: atomic
- Dependency: vim_prediction

Consider prefetching near the cached boundary only if it improves responsiveness without unnecessary complexity; do not require a sophisticated cache.

## history_bounds

- Role: atomic
- Dependency: vim_prediction

Specify row/byte limits, eviction, reset/alternate-screen/resize/reconnect behavior, and explicitly mark incomplete ranges.

## history_cache_tests

- Role: atomic
- Dependency: vim_prediction

Test identity, wrapping/cells, demand fetch, prefetch, bounds, eviction, resets, alternate screen, resize, reconnect, and incomplete-cache fallback.

## scroll_modes

- Role: molecule
- Children: prediction_scroll & prediction_counts & prediction_modes & scroll_modes_tests
- Dependency: lazy_history & vim_prediction
- Scope: coordinated
- Difficulty: 4 kyu

Extend only actions whose state is represented and reconciled; test latency timing and reconciliation.

## prediction_scroll

- Role: atomic
- Dependency: lazy_history & vim_prediction

Predict supported scrolling only when required rows and screen geometry are available.

## prediction_counts

- Role: atomic
- Dependency: lazy_history & vim_prediction

Handle count accumulation and cancellation consistently with the shared engine.

## prediction_modes

- Role: atomic
- Dependency: lazy_history & vim_prediction

Predict supported transitions while leaving unsupported/app-controlled bindings authoritative.

## scroll_modes_tests

- Role: atomic
- Dependency: lazy_history & vim_prediction

Under delay, verify feedback, ACK matching, replay/conflict, and incomplete-state fallback.

## search_prediction

- Role: molecule
- Children: prediction_search & search_tests
- Dependency: scroll_modes
- Scope: coordinated
- Difficulty: 4 kyu

Show search prompt and matches only when local history is complete enough; otherwise defer to the server.

## prediction_search

- Role: atomic
- Dependency: scroll_modes

Predict prompt editing and match navigation when relevant history is present; otherwise use server-authoritative search, including searches that require the complete retained history.

## search_tests

- Role: atomic
- Dependency: scroll_modes

Test gated prompt/match feedback, delayed ACK, conflicting output, and incomplete-history fallback.

## visual_yank

- Role: molecule
- Children: prediction_visual & prediction_yank & prediction_clipboard & visual_yank_tests
- Dependency: search_prediction
- Scope: coordinated
- Difficulty: 4 kyu

Predict selection feedback and yank preview; write initiating client clipboard exactly once after server confirmation.

## prediction_visual

- Role: atomic
- Dependency: search_prediction

Predict highlighting only while anchors and referenced rows remain valid.

## prediction_yank

- Role: atomic
- Dependency: search_prediction

Show speculative feedback without clipboard writes or external effects.

## prediction_clipboard

- Role: atomic
- Dependency: search_prediction

Write only the server-confirmed yank to initiating client clipboard, at most once.

## visual_yank_tests

- Role: atomic
- Dependency: search_prediction

Verify selection reconciliation, delayed confirmation, exactly-once clipboard, replay/conflict safety, and no speculative write.

## latency_acceptance

- Role: molecule
- Children: latency_responsiveness & latency_no_jumps & latency_conflicts & latency_output & latency_boundaries
- Dependency: extended_prediction
- Scope: coordinated
- Difficulty: 4 kyu

Run focused end-to-end tests with relay/gates, covering prediction timing and reconciliation.

## latency_responsiveness

- Role: atomic
- Dependency: extended_prediction

Show supported cursor feedback before releasing the response gate.

## latency_no_jumps

- Role: atomic
- Dependency: extended_prediction

Confirm matching ACK leaves cursor/selection visually stable.

## latency_conflicts

- Role: atomic
- Dependency: extended_prediction

Interleave clients and verify authority, replay/discard, and no cross-client corruption.

## latency_output

- Role: atomic
- Dependency: extended_prediction

Interleave ordinary output/history changes with pending predictions.

## latency_boundaries

- Role: atomic
- Dependency: extended_prediction

Verify fallback and recovery across truncation, screen changes, resize, reconnect.

## effects_and_compat

- Role: molecule
- Children: latency_effects & latency_modes & latency_existing & latency_limits & latency_compare
- Dependency: extended_prediction
- Scope: coordinated
- Difficulty: 4 kyu

Exercise no-duplicate-effect and compatibility requirements against real app/session workflows.

## latency_effects

- Role: atomic
- Dependency: extended_prediction

Include Neovim-controlled bindings; assert no duplicate PTY input, clipboard writes, or other effects.

## latency_modes

- Role: atomic
- Dependency: extended_prediction

Verify shared toggle and authority with prediction enabled and disabled locally and over SSH.

## latency_existing

- Role: atomic
- Dependency: extended_prediction

Run existing session workflows unchanged with prediction disabled and enabled where supported.

## latency_limits

- Role: atomic
- Dependency: extended_prediction

Exercise queue/cache limits, fallback at limits, and resumption after state becomes usable.

## release_artifacts

- Role: molecule
- Children: prediction_docs & latency_docs & prediction_version
- Dependency: prediction_acceptance
- Scope: coordinated
- Difficulty: 4 kyu

Update docs after acceptance proves behavior; apply repository package versioning policy.

## prediction_docs

- Role: atomic
- Dependency: prediction_acceptance

Document supported predictions, authority, fallback, compatibility, toggle, and clipboard confirmation.

## latency_docs

- Role: atomic
- Dependency: prediction_acceptance

Describe safe relay/gate usage and comparing enabled/disabled without disrupting sessions.

## prediction_version

- Role: atomic
- Dependency: prediction_acceptance

Apply repository semantic-versioning policy and name any compatibility break.

## latency_compare

- Role: atomic
- Dependency: extended_prediction

Make manual prediction-on/off comparisons easy without affecting existing sessions or installed binaries; validate how the shared toggle is selected.

## cursor_latency

- Role: molecule
- Scope: coordinated
- Difficulty: 3 kyu
- Dependency: prediction_reconcile & relay_core
- Children: cursor_latency_feedback & cursor_latency_match & cursor_latency_conflicts & cursor_latency_compare

Use the early latency relay to verify simple cursor prediction and reconciliation before extending prediction. This coordinated work depends on cursor reconciliation and is difficult because several inputs and competing updates may be in flight.

## cursor_latency_feedback

- Role: atomic
- Dependency: prediction_reconcile & relay_core

## cursor_latency_match

- Role: atomic
- Dependency: prediction_reconcile & relay_core

## cursor_latency_conflicts

- Role: atomic
- Dependency: prediction_reconcile & relay_core

Cover simultaneous clients, multiple inputs in flight and stalled connections.

## cursor_latency_compare

- Role: atomic
- Dependency: prediction_reconcile & relay_core

Use the same implementation for local and remote sessions and keep the test isolated from existing sessions and installations.

## row_bandwidth

- Role: atomic
- Dependency: initial_attach & relay_core

Measure bytes sent for ordinary typing, scrolling and style-heavy output relative to full-screen checkpoints. Verify unchanged rows and complete history are not repeatedly transferred; use the measurements to guide optimization without adding premature compression.

## prediction_review

- Role: composite
- Scope: coordinated
- Children: feedback_toggle & feedback_motion & feedback_history & feedback_acceptance & feedback_compose

Implement the reviewed prediction feedback as one composite in the input_prediction worktree. First restore and verify the persistent status indicator; then add reproducible shell and st -V history checks and repair history addressing, per-buffer retention and prediction recovery; finally verify latency and regressions and update user guidance. Preserve server authority, exact-once input and clipboard effects, and the same prediction path locally and remotely. Do not include mixed-ownership work in a commit.

## feedback_toggle

- Role: molecule
- Scope: coordinated
- Children: toggle_context & toggle_status & toggle_verify
- Difficulty: 5 kyu
- Uncertainty: low

Restore the always-visible disabled, active and unavailable indicator for debugging, including startup, and verify that it remains correct across history recovery, mode transitions and application control without changing application input.

## toggle_context

- Role: atomic
- Scope: coordinated

Ensure the local toggle is not lost during Vim mode transitions and does not intercept application input.

## toggle_status

- Role: atomic
- Scope: local

The indicator is shown from the first render and alongside rename/search prompts when space permits. It reports disabled, active or unavailable prediction; narrow headers use compact labels, while prompts reserve a cursor cell.

## toggle_verify

- Role: atomic
- Scope: coordinated
- Dependency: toggle_status

All 128 renderer tests passed, including startup, status states, prompts, exact-fit widths and narrow buffer names. Gated Visual/yank and search tests and application-controlled Neovim input tests passed after the change.

## feedback_motion

- Role: molecule
- Scope: coordinated
- Children: motion_inventory & motion_shared & motion_verify

Reuse the existing Vim engine to predict supported motions and interactions when sufficient authoritative row state is cached; preserve fallback and side-effect boundaries.

## motion_inventory

- Role: atomic
- Scope: coordinated

Compare all existing Vim interactions against prediction and identify required information and safe fallback.

## motion_shared

- Role: atomic
- Scope: coordinated

Predict existing Vim motions, counts, prefixes, selections and yanks when required data are available, without duplicating Vim semantics or side effects.

## motion_verify

- Role: atomic
- Scope: coordinated

Compare supported predicted interactions with authoritative Vim behavior including boundaries, Unicode, counts and remapped bindings.

## feedback_history

- Role: molecule
- Scope: coordinated
- Children: history_scroll_fix & history_targets & feedback_history_verify & history_identity_recovery & history_buffer_retention & history_prediction_recovery & history_shell_reproduction & history_shell_warm
- Difficulty: 3 kyu
- Uncertainty: high

Cache up to 2,000 scrollback rows per buffer in each attached client, including observed output and fetched history, without the current shared 8 MiB cap. The current screen is separate; older history is fetched lazily rather than preloaded. Begin with reproducible shell and st -V checks, then restore addressable history, fetch missing viewports and resume prediction after valid state arrives. Preserve server authority and submit each input only once.

## history_scroll_fix

- Role: atomic
- Scope: coordinated
- Dependency: history_shell_reproduction

Fetch missing viewport rows in bounded stages and prefetch adjacent older history. Distant viewports use separate ranges rather than fetching the gap. Renderer regressions cover deep motion, large viewports, cache reuse and unavailable rows; the gated title and lazy-history integration cases passed.

## history_targets

- Role: atomic
- Scope: coordinated

Fetch required history for gg, G and other motions when target data is missing, safely handling truncation and invalidation.

## feedback_history_verify

- Role: atomic
- Scope: coordinated
- Dependency: history_identity_recovery & history_scroll_fix & history_buffer_retention & history_prediction_recovery & history_shell_reproduction & history_shell_warm

After implementation, 414 Rust tests passed; the prediction/relay suite passed 36 enabled tests with 13 isolated-SSH tests skipped; 45 local session and Vim regressions passed against the debug binary; and the real st -V interactive Bash test passed with gated historical motions, Alt-F/Alt-D and search. A cross-component read-only review found no concrete P1/P2 issue.

## feedback_acceptance

- Role: molecule
- Scope: coordinated
- Children: action_latency & prediction_diagnostics & feedback_regression & feedback_docs & match_state_traffic & visual_search_review & remote_pty_verification & final_prediction_check
- Difficulty: 5 kyu
- Uncertainty: high

User tested navigation, selection, scrolling and search and reported that they work. Automated checks passed for gated prediction, real st -V shell interactions, local workflows and an isolated loopback SSH fixture. Composition remains separate and requires safe ownership of the overlapping worktree changes.

## action_latency

- Role: atomic
- Scope: coordinated
- Dependency: feedback_history & feedback_toggle

The gated prediction matrix passed for supported motions, scrolling, selection and search. A real st -V interactive Bash test also passed for retained historical hjkl/gh/gl, Alt-F/Alt-D and search before gated ACKs with exact-once input.

## prediction_diagnostics

- Role: atomic
- Scope: coordinated
- Dependency: feedback_history & feedback_toggle

The indicator and opt-in diagnostic use the same rendered eligibility, including cached viewport readiness; status is logged after successful redraw without input, terminal or clipboard contents. Focused status tests passed and independent review found no concrete defect.

## feedback_regression

- Role: atomic
- Scope: coordinated
- Dependency: feedback_history & feedback_toggle

The 45 local session and Vim regressions passed against the debug binary. All 13 remote regressions passed against a private, unprivileged loopback SSHD fixture without namespaces; the standard namespace fixture could not start because newuidmap/setgroups are unavailable. Existing installed binaries and live sessions were not changed.

## feedback_docs

- Role: atomic
- Scope: local
- Dependency: feedback_history & feedback_toggle

Updated prediction guidance for the persistent status and compact labels, per-buffer 2,000-row lazy cache, fallback and reproducible private latency comparison.

## match_state_traffic

- Role: atomic
- Scope: coordinated

A 960-match modeled continuation update was approximately 19,143 bytes before the negotiated match-table reference path and 207 bytes for an unchanged-table continuation afterward. Keep match tables bounded and generation-tagged; retain v2/v3 compatibility and authoritative fallback when a table cannot fit. Mixed-client, overflow and recovery cases have focused tests and reviews.

## visual_search_review

- Role: atomic
- Scope: coordinated

Reviewed Visual-origin Search eligibility and replay, including cancellation, confirmation, selection geometry and cursor-derived active-match highlighting. Focused renderer tests pass; rerun the gated suite on final source.

## remote_pty_verification

- Role: atomic
- Scope: coordinated

The isolated nonprivileged loopback SSH test passed with v4 state and continuation negotiation. A passive observer saw Insert → Normal → Insert; both prediction toggle labels appeared, Vim navigation did not reach the application, and the application captured exactly one Z. The client PTY must be drained; this SSH smoke did not use a latency gate.

## final_prediction_check

- Role: atomic
- Scope: coordinated
- Dependency: feedback_history & feedback_toggle & action_latency & feedback_regression & feedback_docs

After the last code edit, cargo test --locked passed 415 tests; cargo build --locked passed; the prediction/relay suite passed 36 enabled tests, with 13 remote tests separately run and passed in a non-namespaced private loopback SSHD fixture. The 45 local workflow/Vim tests and real st -V warm-history gated test passed. The repository launcher currently lacks executable permission; local workflow tests used the debug binary directly instead of changing the worktree launcher.

## feedback_compose

- Role: atomic
- Scope: coordinated
- Dependency: feedback_acceptance

Compose the reviewed prediction changes and task updates into one commit. The user confirmed that the overlapping unrecorded feature changes were made by coding agents and approved committing them. Leave unrelated file-mode changes and build artifacts out.

## history_identity_recovery

- Role: atomic
- Scope: coordinated
- Difficulty: 4 kyu
- Uncertainty: high
- Dependency: history_shell_reproduction

Harmless OSC 0/1/2 title changes preserve row identities, including fragmented sequences. When an identity reset is necessary, rebase the new epoch on retained primary scrollback so older rows remain fetchable; resize and alternate-screen recovery use the same principle. Focused server tests and the gated post-title integration regression passed; independent static review found no remaining defects.

## history_buffer_retention

- Role: atomic
- Scope: coordinated
- Difficulty: 5 kyu
- Uncertainty: high

Retain at most 2,000 scrollback rows per buffer per client, independently of the current screen. Observed history is received before the matching screen update, so ingest it first and prune rows that remain on screen after the update. Remove the shared 8 MiB history-cache limit, preserve buffer isolation and evict rows outside server retention. Focused bounds and observed-frame ordering tests passed; the change received a read-only review.

## history_prediction_recovery

- Role: atomic
- Scope: coordinated
- Difficulty: 4 kyu
- Uncertainty: high
- Dependency: history_identity_recovery & history_scroll_fix

Rebuild queued predictions when a valid continuation becomes available only after the acknowledged prefix is fenced and installed. This resumes preview without resending input while avoiding double prediction when state arrives before an ACK. Renderer and gated reconciliation tests passed; the change received read-only review.

## history_shell_reproduction

- Role: atomic
- Scope: coordinated
- Difficulty: 5 kyu
- Uncertainty: high

Added a gated OSC-title history regression and an opt-in st -V test with an interactive Bash session in private runtimes. Both first reproduced the post-title prediction failure and later passed after the fix. The st test checks execution order, historical cursor position, exact movement, ACK gating and exact-once input.

## history_shell_warm

- Role: atomic
- Scope: coordinated
- Difficulty: 5 kyu
- Uncertainty: high
- Dependency: history_prediction_recovery

An isolated real st -V interactive Bash test passed with gated ACKs for historical hjkl/gh/gl, Alt-F/Alt-D and search, checking exact movement and exactly-once input. Repeat after remaining changes as part of final acceptance.

## demo_three_gifs

- Role: material
- Scope: coordinated
- Difficulty: 4 kyu
- Uncertainty: high
- Children: demo_sessions_composite & demo_vim_composite & demo_remote_composite

Develop the three independently reviewable GIFs in a worktree and merge them together. Preserve existing sessions and avoid system-wide network changes.

## demo_sessions_composite

- Role: composite
- Scope: coordinated
- Difficulty: 5 kyu
- Uncertainty: low
- Children: demo_sessions_molecule

One coherent commit adapting the shared recorder and adding the sessions and layout GIF to the README. Establishes the recording workflow for the other GIFs.

## demo_sessions_molecule

- Role: molecule
- Scope: coordinated
- Difficulty: 5 kyu
- Uncertainty: low
- Children: demo_recorder & demo_local & demo_sessions_readme

Adapt the recorder, capture the local sessions and layout sequence, integrate it in the README, and verify it visually. This is the first recording unit and establishes reusable recording behavior.

## demo_recorder

- Role: atomic

Refactor the existing recorder to capture and export independently selectable demos using its existing X11 and i3 workflow; retain safe output and workspace handling.

## demo_local

- Role: atomic
- Dependency: demo_recorder

Show session creation, buffer creation and renaming, window splits, session listing and attachment, and scrolling in a clear sequence.

## demo_sessions_readme

- Role: atomic
- Dependency: demo_local

Add the sessions GIF to the README and inspect the recording for legibility, requested behavior, and a working asset link.

## demo_vim_composite

- Role: composite
- Scope: coordinated
- Difficulty: 5 kyu
- Uncertainty: low
- Dependency: demo_sessions_composite
- Children: demo_vim_molecule

One coherent commit adding the Vim mode recording and README integration; depends on the shared recording workflow.

## demo_vim_molecule

- Role: molecule
- Scope: coordinated
- Difficulty: 5 kyu
- Uncertainty: low
- Children: demo_vim & demo_vim_readme

Record and integrate a focused Vim mode demonstration using the established recorder; inspect the result and README link.

## demo_vim

- Role: atomic

Show hjkl motion, scrolling, visual selection, and search with readable content and pacing.

## demo_vim_readme

- Role: atomic
- Dependency: demo_vim

Add the Vim GIF to the README and inspect the recording for legibility, requested behavior, and a working asset link.

## demo_remote_composite

- Role: composite
- Scope: coordinated
- Difficulty: 4 kyu
- Uncertainty: high
- Dependency: demo_sessions_composite
- Children: demo_remote_molecule

One coherent commit adding the remote SSH and prediction recording and README integration. Depends on the established recorder and access to pcdc.

## demo_remote_molecule

- Role: molecule
- Scope: coordinated
- Difficulty: 4 kyu
- Uncertainty: high
- Children: demo_remote_latency & demo_remote & demo_remote_readme

Verify the actual SSH and latency setup, record the remote session lifecycle and prediction, and integrate and inspect the GIF. Avoid changes to system-wide networking.

## demo_remote_latency

- Role: atomic

Identify and test an isolated delay mechanism on the real SSH path to pcdc, with compatible rmux binaries and a fresh uniquely named session. Confirm cleanup does not affect existing sessions or network settings.

## demo_remote

- Role: atomic
- Dependency: demo_remote_latency

Show creation and listing of a real session on pcdc, attach two clients to it, and demonstrate supported Vim-mode prediction under an artificial delay.

## demo_remote_readme

- Role: atomic
- Dependency: demo_remote

Add the remote GIF to the README and inspect the recording for legibility, actual SSH behavior, visible prediction under delay, and a working asset link.

## session_ctl

- Scope: coordinated
- Difficulty: 4 kyu
- Children: ctl_request & ctl_status & ctl_new_buffer & ctl_show_buffer & ctl_rename_buffer & ctl_move_buffer & ctl_split_window & ctl_focus_window & ctl_move_window & ctl_resize_window & ctl_equalize & ctl_close_window & ctl_close_buffer & ctl_acceptance & ctl_docs & ctl_version & ctl_split_horizontal
- Role: material

Provide `rmux ctl SESSION ACTION [ARGS...]` and `rmux ctl HOST:SESSION ACTION [ARGS...]` for existing sessions with or without attached clients. Reuse the session server and existing layout behavior. Never create a session or fall back from a remote target to a local one. Sending input to an existing program remains a separate task.

### Worktree and review order

The whole feature is one material: branch `session-ctl`, worktree `/home/rok/sync/worktrees/rmux/session-ctl`, merge target `master`. Create the branch after the plan is approved and committed on `master`.

Each row is one composite (one commit) and contains one molecule (one implementation and review unit). The task IDs identify the groups of atomic work included in that molecule. Finish the focused checks, review the molecule, and record its completion before making that commit and starting the next row. The dependency chain keeps the rows in this order.

| Order | Composite (commit)     | Molecule (review unit)                                                                                                                                                      |
| ----- | ---------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1     | Add `status`           | Read-only control, end to end (`ctl_request`, `ctl_status`). Add the one-shot socket request and SSH routing with the first working command; do not register an attachment. |
| 2     | Add `new-buffer`       | Buffer creation and placement (`ctl_new_buffer`).                                                                                                                           |
| 3     | Add `show-buffer`      | Display an existing buffer in a window (`ctl_show_buffer`).                                                                                                                 |
| 4     | Add `rename-buffer`    | Set and reset a buffer label (`ctl_rename_buffer`).                                                                                                                         |
| 5     | Add `move-buffer`      | Reorder buffers by count or to an edge (`ctl_move_buffer`).                                                                                                                 |
| 6     | Add `split-vertical`   | Add shared split handling and the right-hand split (`ctl_split_window`).                                                                                                    |
| 7     | Add `split-horizontal` | Reuse the same split handling for the lower window (`ctl_split_horizontal`).                                                                                                |
| 8     | Add `focus-window`     | Set shared window focus (`ctl_focus_window`).                                                                                                                               |
| 9     | Add `move-window`      | Swap windows by direction (`ctl_move_window`).                                                                                                                              |
| 10    | Add `resize-window`    | Move split dividers (`ctl_resize_window`).                                                                                                                                  |
| 11    | Add `equalize-windows` | Rebalance window areas (`ctl_equalize`).                                                                                                                                    |
| 12    | Add `close-window`     | Close a batch of windows without stopping buffers (`ctl_close_window`).                                                                                                     |
| 13    | Add `close-buffer`     | Close a batch by ID or name and reply before last-buffer shutdown (`ctl_close_buffer`).                                                                                     |
| 14    | Prepare the release    | Verify the full local and SSH interface, finish the user guide, and bump the minor version (`ctl_acceptance`, `ctl_docs`, `ctl_version`).                                   |

## ctl_request

- Scope: coordinated
- Difficulty: 5 kyu
- Children: ctl_address & ctl_wire & ctl_socket & ctl_dispatch & ctl_ssh & ctl_reply_loss & ctl_target_check & ctl_loss_check

Return success only after the server confirms the operation. Exit 0 on success; on failure exit nonzero and explain why on stderr. If the reply is lost, report outcome unknown and do not retry. Optional window targets resolve to the server-side focused window; all IDs identify objects within one running session.

## ctl_status

- Dependency: ctl_request
- Scope: coordinated
- Difficulty: 6 kyu
- Children: ctl_status_args & ctl_status_snapshot & ctl_status_text & ctl_status_json & ctl_status_check

status prints a readable summary; status --json returns the same data in JSON. Include ordered buffer IDs and display names, including hidden buffers; the split layout, window IDs and buffer assignments; the focused window; and the attached-client count. A control connection does not count as an attachment. Do not report device names.

## ctl_new_buffer

- Dependency: ctl_status
- Scope: coordinated
- Difficulty: 5 kyu
- Children: ctl_spawn_args & ctl_spawn_apply & ctl_spawn_check
- Role: molecule

new-buffer [--name NAME] [--cwd DIR] [--window ID | --hidden] [-- PROGRAM ARG...] prints the new buffer ID alone. Start an interactive shell by default and use the session starting directory unless asked otherwise. Display in the focused window by default; an explicit window or hidden creation does not change focus. Leave the old buffer running. The program and cwd are on the session host. Success confirms startup, not completion.

## ctl_show_buffer

- Dependency: ctl_new_buffer
- Scope: coordinated
- Difficulty: 7 kyu
- Children: ctl_show_args & ctl_show_apply & ctl_show_check
- Role: molecule

show-buffer --buffer ID [--window ID] changes only that window; no process starts or stops. No stdout on success.

## ctl_rename_buffer

- Dependency: ctl_show_buffer
- Scope: coordinated
- Difficulty: 7 kyu
- Children: ctl_rename_args & ctl_rename_apply & ctl_rename_check
- Role: molecule

rename-buffer --buffer ID NAME keeps the ID; an empty name restores the numeric label. No stdout on success.

## ctl_move_buffer

- Dependency: ctl_rename_buffer
- Scope: coordinated
- Difficulty: 6 kyu
- Children: ctl_reorder_args & ctl_reorder_apply & ctl_reorder_check
- Role: molecule

move-buffer --buffer ID left|right [COUNT] defaults to one. A positive count stops at the edge and fails if already there; zero means move all the way and succeeds if already there. Do not change any window assignment. No stdout on success.

## ctl_split_window

- Dependency: ctl_move_buffer
- Scope: coordinated
- Difficulty: 5 kyu
- Children: ctl_vertical_args & ctl_vertical_apply & ctl_vertical_check
- Role: molecule

split-vertical [--window ID] [--buffer ID] splits the target in half. Keep the original on the left, create the new window on the right, and focus it. Show the original buffer unless another existing buffer is selected. Print the new window ID alone. Introduce the shared split handling in this commit.

## ctl_focus_window

- Dependency: ctl_split_horizontal
- Scope: coordinated
- Difficulty: 7 kyu
- Children: ctl_focus_args & ctl_focus_apply & ctl_focus_check
- Role: molecule

focus-window --window ID sets focus for all clients and the next attachment. No stdout on success.

## ctl_move_window

- Dependency: ctl_focus_window
- Scope: coordinated
- Difficulty: 6 kyu
- Children: ctl_swap_args & ctl_swap_apply & ctl_swap_check
- Role: molecule

move-window [--window ID] left|right|up|down uses the keyboard neighbor rule and retains IDs and buffer assignments. Fail if there is no neighbor. No stdout on success.

## ctl_resize_window

- Dependency: ctl_move_window
- Scope: coordinated
- Difficulty: 6 kyu
- Children: ctl_resize_args & ctl_resize_apply & ctl_resize_check
- Role: molecule

resize-window [--window ID] left|right|up|down [--step N] moves the nearest matching divider in the requested direction. Default to 5 percentage points; accept 1–50. Fail if there is no matching divider or it cannot move farther. No stdout on success.

## ctl_equalize

- Dependency: ctl_resize_window
- Scope: coordinated
- Difficulty: 7 kyu
- Children: ctl_balance_args & ctl_balance_apply & ctl_balance_check
- Role: molecule

equalize-windows keeps window order, buffer assignments and focus. No stdout on success.

## ctl_close_window

- Dependency: ctl_equalize
- Scope: coordinated
- Difficulty: 5 kyu
- Children: ctl_close_win_args & ctl_validate_windows & ctl_remove_windows & ctl_close_win_check & ctl_close_win_focus
- Role: molecule

close-window --window ID [ID ...] checks every target before changing the layout, deduplicates IDs, and refuses to close every window. Buffers keep running. If focus is removed, select the next surviving window in layout order or the previous one if there is no next one. No stdout on success.

## ctl_close_buffer

- Dependency: ctl_close_window
- Scope: coordinated
- Difficulty: 4 kyu
- Children: ctl_close_buf_args & ctl_resolve_buffers & ctl_remove_buffers & ctl_close_buf_reply & ctl_close_buf_check & ctl_close_last_check
- Role: molecule

close-buffer accepts --buffer ID [ID ...], --name NAME [NAME ...], or both. Resolve all targets before changing anything, reject missing or ambiguous names, report the matching IDs on ambiguity, and deduplicate resolved IDs. Stop selected programs and show the next surviving buffer in each affected window, wrapping in buffer-line order. If no buffers survive, acknowledge success before session shutdown. No stdout on success.

## ctl_acceptance

- Scope: coordinated
- Dependency: ctl_new_buffer & ctl_show_buffer & ctl_rename_buffer & ctl_move_buffer & ctl_split_window & ctl_split_horizontal & ctl_focus_window & ctl_move_window & ctl_resize_window & ctl_equalize & ctl_close_window & ctl_close_buffer
- Difficulty: 5 kyu
- Children: ctl_local_accept & ctl_ssh_accept & ctl_existing_accept

Exercise detached and attached sessions, status and attachment counts, returned IDs, session isolation and missing targets, buffer movement at both edges, invalid batch targets leaving state unchanged, duplicate and ambiguous selectors, the last-window guard, and acknowledgement before the last-buffer shutdown. Verify failed remote requests never affect a local session and a lost reply is not retried.

## ctl_docs

- Dependency: ctl_acceptance
- Scope: coordinated
- Difficulty: 8 kyu
- Children: ctl_help_review & ctl_guide

Update CLI help and the user guide with targeting, output, local and SSH examples, and the difference between closing a window and closing a buffer.

## ctl_version

- Dependency: ctl_acceptance & ctl_docs
- Role: atomic

Update the package version and any affected tracked version metadata after the new CLI passes acceptance checks.

## ctl_split_horizontal

- Dependency: ctl_split_window
- Scope: coordinated
- Difficulty: 7 kyu
- Children: ctl_horizontal_args & ctl_horizontal_apply & ctl_horizontal_check
- Role: molecule

split-horizontal [--window ID] [--buffer ID] uses the same rules as split-vertical, with the original on top and the new window below. Print the new window ID alone.

## ctl_address

- Role: atomic

## ctl_wire

- Role: atomic
- Dependency: ctl_address

## ctl_socket

- Role: atomic
- Dependency: ctl_wire

## ctl_dispatch

- Role: atomic
- Dependency: ctl_wire

## ctl_ssh

- Role: atomic
- Dependency: ctl_address

## ctl_reply_loss

- Role: atomic
- Dependency: ctl_socket & ctl_ssh

## ctl_target_check

- Role: atomic
- Dependency: ctl_dispatch & ctl_reply_loss

## ctl_loss_check

- Role: atomic
- Dependency: ctl_dispatch & ctl_reply_loss

## ctl_status_args

- Role: atomic
- Dependency: ctl_request

## ctl_status_snapshot

- Role: atomic
- Dependency: ctl_status_args

## ctl_status_text

- Role: atomic
- Dependency: ctl_status_snapshot

## ctl_status_json

- Role: atomic
- Dependency: ctl_status_snapshot

## ctl_status_check

- Role: atomic
- Dependency: ctl_status_text & ctl_status_json

## ctl_spawn_args

- Role: atomic
- Dependency: ctl_status

## ctl_spawn_apply

- Role: atomic
- Dependency: ctl_spawn_args

## ctl_spawn_check

- Role: atomic
- Dependency: ctl_spawn_apply

## ctl_show_args

- Role: atomic
- Dependency: ctl_new_buffer

## ctl_show_apply

- Role: atomic
- Dependency: ctl_show_args

## ctl_show_check

- Role: atomic
- Dependency: ctl_show_apply

## ctl_rename_args

- Role: atomic
- Dependency: ctl_show_buffer

## ctl_rename_apply

- Role: atomic
- Dependency: ctl_rename_args

## ctl_rename_check

- Role: atomic
- Dependency: ctl_rename_apply

## ctl_reorder_args

- Role: atomic
- Dependency: ctl_rename_buffer

## ctl_reorder_apply

- Role: atomic
- Dependency: ctl_reorder_args

## ctl_reorder_check

- Role: atomic
- Dependency: ctl_reorder_apply

## ctl_vertical_args

- Role: atomic
- Dependency: ctl_move_buffer

## ctl_vertical_apply

- Role: atomic
- Dependency: ctl_vertical_args

## ctl_vertical_check

- Role: atomic
- Dependency: ctl_vertical_apply

## ctl_horizontal_args

- Role: atomic
- Dependency: ctl_split_window

## ctl_horizontal_apply

- Role: atomic
- Dependency: ctl_horizontal_args

## ctl_horizontal_check

- Role: atomic
- Dependency: ctl_horizontal_apply

## ctl_focus_args

- Role: atomic
- Dependency: ctl_split_horizontal

## ctl_focus_apply

- Role: atomic
- Dependency: ctl_focus_args

## ctl_focus_check

- Role: atomic
- Dependency: ctl_focus_apply

## ctl_swap_args

- Role: atomic
- Dependency: ctl_focus_window

## ctl_swap_apply

- Role: atomic
- Dependency: ctl_swap_args

## ctl_swap_check

- Role: atomic
- Dependency: ctl_swap_apply

## ctl_resize_args

- Role: atomic
- Dependency: ctl_move_window

## ctl_resize_apply

- Role: atomic
- Dependency: ctl_resize_args

## ctl_resize_check

- Role: atomic
- Dependency: ctl_resize_apply

## ctl_balance_args

- Role: atomic
- Dependency: ctl_resize_window

## ctl_balance_apply

- Role: atomic
- Dependency: ctl_balance_args

## ctl_balance_check

- Role: atomic
- Dependency: ctl_balance_apply

## ctl_close_win_args

- Role: atomic
- Dependency: ctl_equalize

## ctl_validate_windows

- Role: atomic
- Dependency: ctl_close_win_args

## ctl_remove_windows

- Role: atomic
- Dependency: ctl_validate_windows

## ctl_close_win_check

- Role: atomic
- Dependency: ctl_remove_windows

## ctl_close_win_focus

- Role: atomic
- Dependency: ctl_remove_windows

## ctl_close_buf_args

- Role: atomic
- Dependency: ctl_close_window

## ctl_resolve_buffers

- Role: atomic
- Dependency: ctl_close_buf_args

## ctl_remove_buffers

- Role: atomic
- Dependency: ctl_resolve_buffers

## ctl_close_buf_reply

- Role: atomic
- Dependency: ctl_remove_buffers

## ctl_close_buf_check

- Role: atomic
- Dependency: ctl_remove_buffers

## ctl_close_last_check

- Role: atomic
- Dependency: ctl_close_buf_reply

## ctl_local_accept

- Role: atomic
- Dependency: ctl_close_buffer

## ctl_ssh_accept

- Role: atomic
- Dependency: ctl_close_buffer

## ctl_existing_accept

- Role: atomic
- Dependency: ctl_close_buffer

## ctl_help_review

- Role: atomic
- Dependency: ctl_acceptance

## ctl_guide

- Role: atomic
- Dependency: ctl_acceptance

## remove_up

- Scope: coordinated

Remove `rmux up` and retain `rmux new` for session creation. Update the CLI, local and remote behavior, callers, tests, help, and documentation for a clean cutover without an `up` alias.

## detached_sessions

- Scope: coordinated
- Role: material
- Children: detached_feature

Develop the detached session feature in a dedicated worktree and merge it into master after the composite is reviewed. Add --detached to new for local and SSH sessions without attaching; preserve interactive behavior and expose uncertain creation outcomes. The material is ready when the composite and its tests are reviewed and complete.

## detached_feature

- Role: composite
- Scope: coordinated
- Difficulty: 4 kyu
- Uncertainty: high
- Children: detached_local_molecule & detached_remote_molecule & creation_safety_molecule & detached_docs_molecule

One coherent feature commit covering detached creation, honest failure reporting, tests, and documentation. Develop in the detached_sessions material worktree; compose after all molecules are reviewed.

## detached_local_molecule

- Role: molecule
- Scope: coordinated
- Difficulty: 5 kyu
- Uncertainty: low
- Children: detached_cli & detached_local & detached_cli_tests & detached_local_tests & detached_resize_tests

Implement local detached creation and its CLI, with focused parsing, lifecycle, duplicate-name, and attach-resize tests.

## detached_cli

- Role: atomic

## detached_local

- Role: atomic

## detached_cli_tests

- Role: atomic

## detached_local_tests

- Role: atomic

## detached_resize_tests

- Role: atomic

## detached_remote_molecule

- Role: molecule
- Scope: coordinated
- Difficulty: 5 kyu
- Uncertainty: high
- Dependency: detached_local_molecule
- Children: detached_remote & detached_remote_tests

Reuse remote session preparation without forwarding or attaching; verify remote creation and errors using the isolated SSH fixture.

## detached_remote

- Role: atomic

## detached_remote_tests

- Role: atomic

## creation_safety_molecule

- Role: molecule
- Scope: coordinated
- Difficulty: 5 kyu
- Uncertainty: high
- Dependency: detached_remote_molecule
- Children: interactive_terminal & creation_uncertainty & interactive_failure_tests

Check terminal availability before interactive creation and report when subsequent local or remote failures leave the creation outcome uncertain; verify both cases.

## interactive_terminal

- Role: atomic

## creation_uncertainty

- Role: atomic

## interactive_failure_tests

- Role: atomic

## detached_docs_molecule

- Role: molecule
- Scope: coordinated
- Difficulty: 7 kyu
- Uncertainty: low
- Dependency: creation_safety_molecule
- Children: detached_tool & detached_docs

Update the rmux guide, skill, and OMP tool guidance to match verified local and remote behavior and failure semantics.

## detached_tool

- Role: atomic

## detached_docs

- Role: atomic
