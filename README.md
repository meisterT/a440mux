<img src="assets/a440mux.svg" alt="a440mux logo" width="88" align="left" />

# a440mux

A ClusterSSH replacement written in Rust, built on `libghostty-vt`, `russh`,
and `wgpu`.

<br clear="left" />

`a440mux` connects to your hosts over SSH in-process (no local `ssh` child
processes or PTYs per host), broadcasts keystrokes across them, and highlights
where output diverges. The name comes from A440, the concert tuning pitch -
when a group of machines is supposed to be in tune, it helps to see which one
isn't.

![a440mux on 12 DOMjudge judgehosts: broadcast checks spot a failed judgedaemon, an old kernel, a full disk, and a missing pypy3; the judgedaemon and pypy3 get fixed](docs/demo-domjudge.gif)

Twelve simulated DOMjudge judgehosts: running checks across all of them
highlights the misbehaving hosts so you can isolate and fix them.

## What it does

- Speaks SSH directly via `russh`, reading `~/.ssh/config` (including
  `ProxyJump`, `Include`, `IdentitiesOnly`, `IdentityAgent`, and
  `ForwardAgent`), and verifying `~/.ssh/known_hosts` with an interactive prompt
  or `--tofu`.
- Logs in with `ssh-agent`, identity files, passwords, or one-time codes. It
  asks for passwords and key passphrases when needed, and one password can be
  used for all hosts that ask (`Ctrl+Enter`).
- Broadcasts to all hosts by default, or narrows to one host or a subset, e.g.
  via `Ctrl+Click`.
- Diffs panes inline across up to 64 connected hosts (visible panes first),
  normalizing out shell prompts, hostnames, IPs, timestamps, and PIDs.
- Clicking `Outliers`, `Fail`, `Disc`, or `Auth` in the top bar targets those
  hosts.
- Supports paginated grids (5×5 by default), a Focus + Filmstrip layout for
  larger groups of hosts, a Merge view that collapses hosts with identical
  normalized output into one pane, and scrollback search across all panes.
- Takes hosts from CLI arguments (`~/.ssh/config` aliases or
  `[user@]host[:port]`), Ansible INI inventories (`--ansible`, combinable with
  extra CLI hosts), or local shells (`--local N`, the default when run with no
  arguments).

## Install

Prebuilt Linux tarballs and Debian/Ubuntu `.deb` packages are available on the
[Releases](https://github.com/meisterT/a440mux/releases) page. They target
`x86_64` and `arm64` on glibc 2.35+ (Debian 12+, Ubuntu 22.04+) with
`libghostty-vt` linked statically.

```bash
# Debian / Ubuntu
sudo apt install ./a440mux_*.deb

# Or from tarball
tar -xzf a440mux-*.tar.gz
install -m 755 a440mux-*/a440mux ~/.local/bin/
```

### Building from source

You need `libghostty-vt`, preferably **1.0 or newer** (from your distribution's package
repository, e.g. `libghostty-vt` on Arch Linux, or built from a
[libghostty-vt release](https://lib.ghostty.org/vt/) /
[Ghostty](https://github.com/ghostty-org/ghostty) with
`zig build -Demit-lib-vt=true -Doptimize=ReleaseFast`) and standard Linux GUI dev
libraries (`pkg-config`, `libfontconfig1-dev`, `libx11-dev`,
`libxkbcommon-dev`, `libwayland-dev`). The build script checks
`$LIBGHOSTTY_VT_LIB_DIR`, `pkg-config` (`libghostty-vt`),
`~/ghostty/zig-out/lib`, and `/usr/local/lib` automatically. Set
`LIBGHOSTTY_VT_STATIC=1` to link statically.

Builds of Ghostty's main branch from before the 1.0 release (they report
version 0.1.0-dev) also work; CI tests commit `4c725242b`. The build script
detects which API the library has, so there is nothing to configure.

```bash
cargo build --release --bin a440mux
cargo test --workspace
```

## Usage

```bash
# Try it locally with 4 shells (no SSH needed, also the default with no args)
a440mux --local 4

# Connect using ~/.ssh/config aliases or direct targets
a440mux web-01 web-02 admin@db-01:2222

# Load from an Ansible INI inventory (optionally plus extra hosts)
a440mux --ansible ./inventory.ini --group web

# Dark theme, smaller grid pages, auto-trust unknown host keys
a440mux web-01 web-02 --theme tokyo-dark --max-cols 3 --max-rows 3 --tofu
```

Run `a440mux --help` for the full flag list. Theme, font size, and diff toggles
are saved to `~/.config/a440mux/config.toml`, where you can also set
`font_family`, `max_scrollback`, `max_cols`, and `max_rows`. Nerd Font icons
render out of the box from a built-in Symbols Nerd Font Mono; if your
`font_family` is a patched Nerd Font, its own icons are used instead.

`max_scrollback` is the number of lines kept per pane (default 5000). Once full,
that takes about 4 MB per pane at 80 columns and 9 MB at 200. A pre-1.0
`libghostty-vt` uses about 9 MB at either width, and more than 20 MB if a full
80-column pane is widened to 200. It also only guarantees the number of lines
in panes up to 200 columns wide.

## Shortcuts

Shortcuts use `Ctrl+Shift`, `Ctrl+Alt`, or `Alt` so normal `Ctrl+<key>` chords
pass through to your shell, `vim`, and `tmux`. Press `F1` or `Ctrl+Shift+?` in
the app to view this list.

| Key / Mouse | Action |
| :--- | :--- |
| `Ctrl+Shift+K` | Launcher (jump to host, `@tag`, glob `web-0[1-9]`, `connect <host>`) |
| `Ctrl+Shift+B` | Cycle broadcast scope (`All` / `Single` / `Subset`) |
| `Ctrl+Click` | Toggle a pane (or merged group) in `Subset` scope |
| `Alt+1` / `2` / `3` | Grid / Focus + Filmstrip / Merge identical view |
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
| `Shift+Drag` | Select text in programs that use the mouse (`vim`, `htop`) |

## License

Apache-2.0
