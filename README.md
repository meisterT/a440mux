<img src="assets/a440mux.svg" alt="a440mux logo" width="88" align="left" />

# a440mux

A ClusterSSH replacement written in Rust, built on `libghostty-vt`, `russh`, and `wgpu`.

<br clear="left" />

It connects to a group of hosts over SSH directly in-process (no local `ssh` child processes or PTYs per host), broadcasts keystrokes across them, and highlights where output diverges so you can spot broken or outlier machines immediately.

![a440mux on 12 DOMjudge judgehosts: broadcast checks spot a failed judgedaemon, an old kernel, a full disk, and a missing pypy3; the judgedaemon and pypy3 get fixed](docs/demo-domjudge.gif)

Twelve DOMjudge judgehosts (simulated): one broadcast command per check, and the odd host lights up. Narrow to it, fix it, then confirm across the fleet.

## What it does

- Speaks SSH natively via `russh`: reads `~/.ssh/config` (including `ProxyJump` and `Include`), authenticates via `ssh-agent` or identity files, and verifies `~/.ssh/known_hosts` with an interactive prompt (or `--tofu`).
- Starts in broadcast-all mode; switch to a single host or a custom subset (`Ctrl+Click`) at any time.
- Diffs visible panes inline, normalizing out shell prompts, hostnames, IPs, timestamps, and PIDs so actual differences stand out. Clicking `Outliers`, `Fail`, `Disc`, or `Auth` in the top bar narrows broadcast to just those hosts.
- Supports paginated grids (5×5 by default), a Focus + Filmstrip layout for larger fleets, scrollback search across all hosts, and Tokyo Day / Tokyo Dark themes.
- Takes hosts from CLI arguments (`~/.ssh/config` aliases or `[user@]host[:port]`), Ansible INI inventories (`--ansible`), or local shells (`--local N`) for testing.

## Install

Prebuilt Linux tarballs and Debian/Ubuntu `.deb` packages (`x86_64` and `arm64`, with `libghostty-vt` linked statically) are available on the [Releases](https://github.com/meisterT/a440mux/releases) page:

```bash
# Debian / Ubuntu
sudo apt install ./a440mux_*.deb

# Or from tarball
tar -xzf a440mux-*.tar.gz
install -m 755 a440mux-*/a440mux ~/.local/bin/
```

### Building from source

You need a compiled `libghostty-vt` from [Ghostty](https://github.com/ghostty-org/ghostty). The build script looks in `$LIBGHOSTTY_VT_LIB_DIR`, `~/ghostty/zig-out/lib`, and `/usr/local/lib` automatically. Set `LIBGHOSTTY_VT_STATIC=1` to link statically.

```bash
cargo build --release --bin a440mux
cargo test --workspace
```

## Usage

```bash
# Try it locally with 4 shells (no SSH needed)
a440mux --local 4

# Connect using ~/.ssh/config aliases or direct targets
a440mux web-01 web-02 admin@db-01:2222

# Load from an Ansible INI inventory
a440mux --ansible ./inventory.ini --group web

# Dark theme, smaller grid pages, auto-trust unknown host keys
a440mux web-01 web-02 --theme tokyo-dark --max-cols 3 --max-rows 3 --tofu
```

Run `a440mux --help` for the full flag list. Theme and font size changes are saved to `~/.config/a440mux/config.toml`.

## Shortcuts

Shortcuts use `Ctrl+Shift`, `Ctrl+Alt`, or `Alt` so normal `Ctrl+<key>` chords pass through to your shell, `vim`, and `tmux`. Press `F1` or `Ctrl+Shift+?` in the app to view this list.

| Key / Mouse | Action |
| :--- | :--- |
| `Ctrl+Shift+K` | Launcher (jump to host, `@tag`, glob `web-0[1-9]`, `connect <host>`) |
| `Ctrl+Shift+B` | Cycle broadcast scope (`All` / `Single` / `Subset`) |
| `Ctrl+Click` | Toggle a pane in `Subset` scope |
| `Alt+1` / `Alt+2` | Grid / Focus + Filmstrip view |
| `Alt+Arrows` | Move focus between panes |
| `Ctrl+Shift+Enter` | Zoom focused pane (or double-click its header) |
| `Ctrl+PgUp` / `PgDn` | Previous / next grid page (when paginated) |
| `Ctrl+Shift+D` / `N` | Toggle inline diff / diff normalization |
| `Ctrl+Alt+F` / `O` / `D` | Target failed / outlier / disconnected hosts |
| `Ctrl+Shift+F` | Search scrollback (`Enter` / `Shift+Enter` to jump) |
| `Ctrl+Shift+R` | Reconnect disconnected targeted hosts |
| `Ctrl+Shift+W` | Close focused pane |
| `Ctrl+Shift+Q` | Quit app (press twice if panes are open) |
| `Ctrl+Shift+T` | Toggle light / dark theme |
| `Ctrl+=` / `-` / `0` | Font size up / down / reset |
| `Ctrl+Shift+C` / `V` | Copy selection (or screen) / paste to targets |
| Double / triple-click | Select word / line (middle-click pastes to clicked pane) |
| `Shift+Wheel` | Scroll all targeted panes together |

## License

Apache-2.0
