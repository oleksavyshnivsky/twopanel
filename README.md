# twopanel

A basic, portable two-panel terminal file manager written in Rust
(Norton Commander / Midnight Commander style). Built with the main
use case of managing files on USB flash drives.

Because it's a terminal app with no GUI framework and no installer,
the compiled binary is small (~600 KB) and fully self-contained — you
can drop it directly onto a flash drive and run it on any machine with
a terminal.

## Build

Requires Rust (https://rustup.rs). Then:

```
cargo build --release
```

The binary will be at `target/release/twopanel` (or `twopanel.exe` on
Windows). Copy that single file anywhere you like — including onto the
flash drive itself — no other files or installation needed.

Cross-compiling for other platforms (run this on the target OS, or
use `cargo install cross`):

- Windows: `cargo build --release --target x86_64-pc-windows-gnu`
- macOS: `cargo build --release --target x86_64-apple-darwin`
- Linux: `cargo build --release --target x86_64-unknown-linux-gnu`

## Run

```
./target/release/twopanel
```

Both panels start in the current directory. Use `F9` to jump straight
to a connected drive or mounted volume (this is what makes it handy
for flash drives — it lists Windows drive letters, or on Linux/macOS,
common mount points like `/media`, `/mnt`, `/run/media`, and their
subfolders where USB sticks usually get auto-mounted).

## Keys

| Key            | Action                                   |
|----------------|-------------------------------------------|
| Tab            | Switch active panel (left/right)          |
| ↑ / ↓ or j / k | Move selection                            |
| Enter / →      | Open folder                               |
| Backspace / ←  | Go up one folder                          |
| PageUp/PageDown| Move a page at a time                     |
| Home / End     | Jump to top / bottom of listing           |
| F2             | Rename selected item                      |
| F5             | Copy selected item to the other panel     |
| F6             | Move selected item to the other panel     |
| F7             | Create new folder                         |
| F8 / Delete    | Delete selected item (asks to confirm)    |
| F9             | Jump to a drive / mounted volume          |
| F10 / q / Esc  | Quit                                      |

## Notes

- Copy and move both work recursively on folders.
- Move falls back to a copy-then-delete if a plain rename fails, which
  is the normal case when moving files onto or off of a different
  drive (e.g. from your hard disk onto a flash drive).
- All operations act on the item currently selected in the *active*
  panel, copying/moving it into the directory currently shown in the
  *other* panel — the classic two-panel workflow.
- This is a deliberately basic tool: no tabs, no search, no archive
  handling, no built-in viewer. It's meant to be a lightweight,
  dependency-free way to shuffle files on and off a flash drive from
  any machine.
