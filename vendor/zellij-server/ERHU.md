Zellij Server 0.46.1 is vendored from the crates.io release. Cargo uses this
copy through the workspace's `[patch.crates-io]` entry. The upstream license
is included in this directory.

Erhu changes the scrollback catch-up path in `src/tab/mod.rs`, `src/tab/mouse_handler.rs`,
`src/panes/terminal_pane.rs`, and `src/screen.rs`. Pending PTY bytes follow
their pane and are parsed in order. Each catch-up instruction returns to the
screen event loop after 64 KiB or about 2 ms, checked between PTY reads.
Repaints use the existing Zellij render scheduler.

Erhu reserves one row outside the tab geometry in Screen::set_client_size.
screen/erhu_spc.rs handles the per-client terminal bar, Ctrl-D overlay and
action dispatch. screen/erhu_status.rs publishes the same actions and row to
native clients. The default Erhu layout and background configuration load
no plugins. Upstream plugin support remains available to custom layouts.
