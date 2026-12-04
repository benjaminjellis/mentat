# Mentat

## Install

From the root of this checkout, install the binary with Cargo:

```sh
cargo install --path app --locked
```

This installs `mentat` into `$CARGO_HOME/bin`, normally `~/.cargo/bin`. Make sure that directory is on your `PATH`, then run it from your repository:

```sh
mentat
mentat --cwd /path/to/repo
```

From the sidebar, select a ticket and use these workspace shortcuts:

| Shortcut | Action |
| --- | --- |
| `t` | Open the internal shell |
| `Shift-T` | Open the workspace in Ghostty (macOS and Linux) |
| `Shift-F` | Open the workspace in Finder (macOS) or the default file manager (Linux) |

Mentat creates the ticket's workspace if it does not exist. Press `Ctrl-G` to return to the sidebar from a terminal pane.

On Linux, these shortcuts require Ghostty 1.2 or newer with desktop/D-Bus integration and `xdg-open` on your `PATH`. Clipboard shortcuts use `wl-copy`/`wl-paste` on Wayland or `xclip` on X11; macOS uses the built-in clipboard tools.
