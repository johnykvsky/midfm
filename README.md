# midrust

A simple single-panel file manager for the terminal.

[![CI](https://github.com/johnykvsky/midrust/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/johnykvsky/midrust/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
![Rust 1.88+](https://img.shields.io/badge/rust-1.88%2B-orange)
![Platform: Linux](https://img.shields.io/badge/platform-Linux-lightgrey)

![screenshot](midrust.png)

## Features

- One list with size, date, permissions and, if wanted, extensions in their own column
- Sorting by extension, name, size or date
- Marking one by one, several in a row, by pattern such as `*.jpg`, all, or inverted
- Finding a name while typing, bookmarks, and starting where you quit the last time
- Copy and move with a clipboard or to a typed path, with progress
- A question before anything is overwritten, with size and date of both files
- Delete to the trash, or forever
- Built-in viewer for text and binary files of any size, with search
- Editor of your choice on F4, such as its companion [nanorust](#companion-editor)
- Rename, new folder, permissions, extracting archives, copying paths as text
- Shell commands and a shell in the current folder
- Settings in one TOML file with comments
- Five colour themes, and every colour can be changed
- Small and quick: see [Benchmark](#benchmark)

## Download

[Releases](https://github.com/johnykvsky/midrust/releases) have a build for x86-64, made on Ubuntu
24.04: it needs glibc 2.39 or newer. To install it for the current user, with `~/.local/bin` in your
`PATH`:

```sh
tar -xzf midrust-*-linux-x86_64.tar.gz -C ~/.local --strip-components=1
```

## Build and install

Needs Rust 1.88 or newer.

```sh
make build
make install     # to ~/.local/bin
midrust [FOLDER]
```

Without a folder it starts where you quit the last time, or in the current folder if that one is
gone. `midrust .` always opens the current folder.

Archives are extracted by `bsdtar` (package `libarchive`), or by `tar`, `unzip`, `7z` or
`unrar` if it is missing.

## Keys

| Key | Action |
|---|---|
| Up, Down, PgUp, PgDn, Home, End | Move |
| Right, Enter | Open the folder. Enter opens a file in its default app |
| Left, Backspace, Enter on `..` | Folder above |
| Ctrl+D | Bookmarks: choose with the arrows, Enter goes there |
| Shift+Up, Shift+Down | Mark or unmark and move, for several in a row |
| Space, Insert | Mark or unmark. Ctrl+A marks all, Esc none |
| `/` | Find a name in this folder while typing. Down and Up: next and previous |
| `+`, `-` | Mark or unmark by pattern, such as `*.jpg` |
| `*` | Invert the marks |
| `c` | Copy the full path to the clipboard, or those of all marked. On `..`: this folder |
| F1, `?` | Help: version and all keys |
| F2, `r` | Rename |
| F3, `v` | View |
| F4, `e` | Edit |
| F5, `C` / F6, `M` | Copy / move to a typed path. Tab completes folders |
| F7, `n` | New folder |
| F8, `d` | Move to the trash |
| Shift+F8, `D` | Delete forever |
| F9, `m` | Permissions |
| F10, `q` | Quit, after a question |
| `y` or Ctrl+C, `x` or Ctrl+X, `p` or Ctrl+V | Copy, cut, paste |
| Ctrl+U | Extract the archive into a new folder. Enter accepts the suggested name |
| Ctrl+H | Show or hide hidden files |
| `s`, `S` | Next sort order, reverse |
| `:` | Run a command. `$f` is the current file, `"$@"` the marked ones. `cd` works |
| `!`, Ctrl+O | Shell in this folder; `exit` returns |
| `,` | Settings folder, with the cursor on `config.toml`: F4 edits it |
| `~`, `R` | Home folder, reload |

In the viewer: `/` or F7 search, `n` and `N` next and previous, `w` or F2 wrap, `h` or F4 hex,
Esc or F3 close.

### Good to know

- With marked files, copy, move, delete, permissions and `c` work on all of them. `..` can never
  be marked or changed.
- If a file exists: `o` overwrites, `s` skips, `a` and `k` do the same for all, Esc cancels.
- Permissions: arrows and Space change single ones, or type a number such as `755`.
- After a copy, move or delete, what failed or was skipped stays marked, to try again.
- Commands run in the normal terminal. Their output stays until you press Enter, and can be seen
  again with `!`.
- Commands use your `$SHELL` if it is like `sh` (bash, zsh, dash, ...), otherwise `sh`: `"$@"` does
  not work in fish. In `$f` and `"$@"`, a name that starts with `-` gets `./` in front, so that it
  is not taken for an option.
- Copies get a temporary name until they are complete, so there are no half files. An old file
  stays until the new one is ready.
- An entry in red with `?` cannot be read, for example a network drive that is gone.

## Settings

`~/.config/midrust/config.toml` is created on the first start, with a comment for every
setting. It is read at every start. Press `,` to go there. For example:

```toml
show_hidden = true
editor = "code -w"
bookmarks = ["~", "~/Downloads", "/etc"]
```

| Setting | Default | Meaning |
|---|---|---|
| `show_hidden` | `false` | Show names that start with a dot |
| `editor` | `""` | Command for F4. Empty: `$VISUAL`, `$EDITOR`, then `nano` or `vi` |
| `opener` | `""` | Command for Enter on a file. Empty: `xdg-open`, or `open` on macOS |
| `sort_by` | `"extension"` | `"name"`, `"size"`, `"date"` or `"extension"` |
| `sort_reverse` | `false` | `false`: A to Z, largest first, newest first |
| `folders_first` | `true` | Folders above files |
| `extension_column` | `false` | Extensions in their own column, in windows of 60 columns or more |
| `mark_moves_down` | `false` | Space and Insert also move the cursor down |
| `remember_folder` | `true` | Start where you quit the last time. `midrust .` opens the current folder |
| `bookmarks` | `["~", "~/Downloads"]` | Up to 6 folders for Ctrl+D |
| `theme` | `"terminal"` | Colours, see below |

### Companion editor

[nanorust](https://github.com/johnykvsky/nanorust) is a simple text editor for the terminal, made to
go with midrust: small and quick, with the usual keys and the same five colour themes. To use it for
F4, install it and set:

```toml
editor = "nanorust"
```

### Themes

| Theme | For terminals that are | Look |
|---|---|---|
| `terminal` | dark or light | The terminal's own colours |
| `mariana` | dark | Blue, orange and green |
| `catppuccin` | dark | Soft pastels |
| `gruvbox` | dark | Warm yellow, orange and olive |
| `light` | light | Strong, dark colours |

The background and normal text are always those of the terminal. All themes but `terminal` need a
terminal with 24-bit colours.

Single colours can be changed at the end of the file, with `#rrggbb` or a name such as `yellow`:

```toml
theme = "mariana"

[colors]
marked = "#ffcc66"
```

The names are `folder`, `link`, `program`, `special` (devices, pipes), `marked`, `error`,
`warning`, `border`, `hint`, `bar` and `bar_text`.

### Copying paths

Uses `xclip`, `xsel`, `wl-copy` or `pbcopy`. Without them, and over ssh, it asks the terminal
(OSC 52), which not every terminal allows.

## Benchmark

Compared with [Midnight Commander](https://midnight-commander.org) 4.8.33 (git 875ee98d9) and
[yazi](https://github.com/sxyazi/yazi) 26.9.1 (git 1c46bfbb), both built from source with their
release settings. December 2026, AMD Ryzen 7 5800H, Manjaro Linux. Lower is better.

| | midrust 0.0.1 | mc | yazi |
|---|---|---|---|
| Startup until files are visible | **5 ms** | 19 ms | 32 ms |
| Memory, 50 files | **2 MB** | 7 MB | 49 MB |
| 100,000 files: first names appear | 380 ms | 495 ms | **197 ms** |
| 100,000 files: complete and sorted | **380 ms** | 495 ms | 3,440 ms |
| Memory, 100,000 files | **22 MB** | 44 MB | 82 MB |
| Response to an arrow key | 1.7 ms | **0.8 ms** | 2.6 ms |
| Copy one file of 1 GB | 590 ms | 1,107 ms | 600 ms (1) |
| Copy 10,000 files of 4 KB | 542 ms | 1,674 ms | **331 ms** |
| Program size | **1.4 MB** | 5.4 MB | 39.6 MB |

- Medians of 3 to 25 runs in a simulated terminal of 140x40. A real terminal adds its own time.
- The three do not do the same work: yazi has previews, icons and plugins, mc has two panels and
  a shell in the background. Their default settings were used.
- Memory is the proportional share (PSS), including helper processes. The one with 50 files is a
  single reading, not a median.
- The copies ran on a RAM disk. A real disk was not measured; there the
  disk itself often sets the limit.
- (1) From a separate series of five runs, 553 to 654 ms: no real difference to midrust.

## Limits

- Copies, and moves to another disk, keep dates, permissions and hard links among the copied files,
  but not owners, ACLs or extended attributes. Moves on the same disk keep everything.
- The viewer shows text as UTF-8. In other encodings, letters outside ASCII appear as `·`, and
  UTF-16 files open as hex.
- No network, no image preview, no browsing inside archives, no archives with a password.
- A slow network drive can block the window while a folder is read.
- `kill -9` or a power cut during a copy can leave a hidden `.midrust-*.tmp` file.
- macOS is planned but was never built or tested. Specific to it so far: the trash
  (`src/trash.rs`), `open` as the default opener and `pbcopy` for copying paths.

## Development

`make check` runs formatting, clippy and all tests. GitHub runs the same on every push, and also
checks the oldest supported Rust and known security problems in the dependencies.

MIT license.
