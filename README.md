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

Use `F9` to jump straight to a connected drive or mounted volume (this is what makes it handy
for flash drives — it lists Windows drive letters, or on Linux/macOS,
common mount points like `/media`, `/mnt`, `/run/media`, and their
subfolders where USB sticks usually get auto-mounted). On launch, the
left panel opens the Documents folder. The right panel opens the first
connected removable drive when available; otherwise it restores the
directory used in the previous session.

## Keys

| Key            | Action                                   |
|----------------|-------------------------------------------|
| Tab            | Switch active panel (left/right)          |
| Ctrl+O         | Open active panel's path in other panel   |
| Ctrl+D         | Open folder bookmarks                     |
| ↑ / ↓ or j / k | Move selection                            |
| Shift+↑ / ↓    | Select a range of items                   |
| Enter / →      | Open folder or browse a ZIP archive       |
| Backspace / ←  | Go up one folder                          |
| PageUp/PageDown| Move a page at a time                     |
| Home / End     | Jump to top / bottom of listing           |
| F2             | Rename selected item                      |
| F5             | Copy to or extract from the other panel, including ZIPs |
| F6             | Move selected item to the other panel     |
| F7             | Create new folder                         |
| F8 / Delete    | Delete selected item (asks to confirm)    |
| F9             | Jump to a drive / mounted volume          |
| F10 / q / Esc  | Quit                                      |

Shift+↑/↓ extends or shrinks the marked range from the current item, while
preserving items marked beforehand. Space and Ctrl+↑/↓ still toggle marks.
Ctrl+O also works inside ZIP archives; when it changes the other panel's path,
it clears that panel's search and recursive view.

Letter shortcuts (including Ctrl/letter combinations) follow the physical
Latin-layout key, so they keep working while a Cyrillic layout is active.
Text prompts still enter characters from the active keyboard layout.

## Folder bookmarks

Press Ctrl+D to open bookmarks. Press A to save the active panel's folder,
select a bookmark with the arrow keys and press Enter to open it in that panel,
or press Delete to remove it. Bookmarks also work for folders inside ZIPs.
Unavailable folders stay in the list and can be removed or retried later.
Bookmarks are saved in `.twopanel-bookmarks` beside the normal app state.
Bookmark paths must be valid Unicode and cannot contain line breaks.

## Password-protected ZIP archives

Mark files with Space or Ctrl+Up/Down, then press Ctrl+A (or choose
`Archive selected...` from Ctrl+M). If nothing is marked, the current item is
archived. The ZIP is created in the other panel. The app locates 7-Zip on PATH or in its standard installation
directory, including 7-Zip bundled with PeaZip.

The password picker always includes today's date in `YYYYMMDD` and `DDMM`
formats. Press A to add a saved preset, E to edit one, Delete to remove one, or Enter to create
an AES-256 encrypted `.zip` with a collision-safe numeric filename. Saved
passwords are stored in `.twopanel-archive-passwords` beside the normal app
state. ZIP file names remain visible even when content is encrypted; protect
access to that user profile because password values are stored as
plain text.

On Windows, use Ctrl+V or Shift+Insert in the password editor to paste text
from the clipboard without administrator privileges. Pasted passwords must be
single-line and contain no control characters.

## Browsing ZIP archives

Press Enter on a `.zip` file to browse it in the current panel. Enter opens
folders, and Backspace returns to the parent folder or leaves the archive.
Mark entries with Space or Ctrl+Up/Down, then press F5 to extract the marked
entries (or the highlighted entry) into the other panel's directory. A password
is requested when selected files are encrypted, including AES-encrypted ZIPs.

Press Enter on a file to open a temporary extracted copy in its usual application
(a password is requested when needed). Changes to that copy are not written back
to the ZIP. Opened copies, including decrypted files, remain in
`twopanel-open-*` folders in the system temporary directory after the app exits;
delete those folders when they are no longer needed.

With a filesystem panel active and a ZIP open in the other panel, F5 adds
the selected files or folders to the ZIP's current folder. Existing files
require confirmation before replacement; their old compressed bytes remain
recoverable in the ZIP. Existing folders are merged. If the ZIP contains
encrypted entries, enter their common password to add new files with AES-256
encryption. Direct copying between two ZIP panels is not supported.
Symbolic links and folders containing the destination ZIP cannot be added.
File modification dates outside ZIP's 1980–2107 range are clamped to that range.

Renaming, moving and deleting entries inside ZIP panels are not supported.
Extraction supports stored and deflated ZIP entries, and does not overwrite
existing files. Choose another destination or move the existing files first.
Unsafe archive paths and symbolic links are rejected. Extraction errors may
leave files already extracted in the destination. On Windows, Ctrl+V or
Shift+Insert pastes a single-line password into the extraction prompt.

## Notes

- Copy and move both work recursively on folders.
- Move falls back to a copy-then-delete if a plain rename fails, which
  is the normal case when moving files onto or off of a different
  drive (e.g. from your hard disk onto a flash drive).
- All operations act on the item currently selected in the *active*
  panel, copying/moving it into the directory currently shown in the
  *other* panel — the classic two-panel workflow.
- ZIP browsing and extraction are built in; creating encrypted archives still
  requires 7-Zip as described above.
