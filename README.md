# 8823 (はやぶさ)

A fast, keyboard-driven file manager for Windows and macOS, written in Rust, with first-class Japanese support.

## Features

- Instant folder listing on a background thread; virtualised list that only draws visible rows, so folders with 100k+ files stay smooth.
- Tabs (`Ctrl+T` / `Ctrl+W`, `Ctrl+Tab`, `Ctrl+1…9`, middle-click or `Ctrl+Enter` a folder to open it in a new tab). Drag tabs to reorder; show the tab strip on top or down the left side.
- Single or dual pane, side by side or top/bottom, switched from the toolbar icons (`Ctrl+\` toggles; Tab switches pane).
- In dual-pane view, each pane has its own tab strip. Tab shortcuts act on the focused pane.
- Click empty space in the address bar to edit the path. Click the current folder name to copy the full path, double-click it to edit, or click a parent folder name to go there.
- Hide the sidebar to give the lists the whole window: the button at the top left, or `Ctrl+B`.
- Drag files onto a folder to move them there: a folder in the list, a tab, a place in the sidebar, a part of the address bar, or the other pane as a whole. As in Explorer and Finder, files are copied instead when the folder is on another drive; hold `Ctrl` to copy or `Shift` to move (`⌥` and `⌘` on macOS). `Esc` cancels a drag. Held for a moment over a folder in the list or over a tab, the files open it, so a drop can go deeper. Dragged out of the window, files go to other apps.
- On Windows, dragging files in from File Explorer uses the same targets and keys. The highlighted destination follows the pointer in either pane. The label shows whether 8823 will copy or move the files. Open a folder or switch tabs by holding the files over it for a moment. Use `Ctrl+Z` in 8823 to undo the transfer.
- In dual-pane view, `F6` moves the selection to the other pane and `Shift+F6` copies it. A tab dragged onto the other pane joins that pane's strip, at the marked place.
- The window comes back as you left it: single or dual pane, the tabs of each pane with their folder, sort order and view, the sidebar, and the other view switches. They are kept in a plain text file, `session.txt`, beside the favorites. A folder named on the command line opens in a tab of its own.
- The few settings are behind the `⋯` button at the end of the status bar: type to filter, hidden files, remembering the preview panel, display scale, the shortcut list.
- Change the display scale there, or use `Ctrl+-` to fit more items on screen and `Ctrl+0` to reset. The scale is saved between launches.
- List or gallery view (`Ctrl+G`) with image thumbnails (PNG, JPEG, GIF, BMP, WebP, ICO, TIFF) decoded in the background.
- Drag from empty space in the list or between gallery tiles to select files inside a rectangle. Hold `Shift` to add to the selection or `Ctrl` (`⌘` on macOS) to toggle the enclosed items. Hold the pointer at the top or bottom to keep scrolling. `Esc` restores the previous selection.
- A preview panel at the right edge of the window: the button at the top right, `Ctrl+I`, or **Preview** in a file's context menu opens and closes it. It shows the item under the cursor, and follows the cursor: images, UTF-8 and BOM-marked UTF-16 text, the first page of a PDF, and for anything else its size and date. Drag its edge to make it wider. Files are read in the background, and only while the panel is open; text shows up to 64 KiB, and images and PDFs up to 80 MiB are rendered at up to 1280 pixels on the long side. The panel is closed when 8823 starts, unless **Remember preview panel** is turned on in the `⋯` menu: then it comes back open if it was open when 8823 was closed.
- On Windows, right-click a file and choose **Open with…** to open it in another app. Windows looks up available apps when you choose the command.
- Dark and light themes that follow the system setting (`THEME_8823=light|dark` forces one).
- Choose a macaron highlight from **⋯ → Highlight color**. Soda (the original blue), Pistachio, Lavender, Framboise, Apricot and Lemon apply to selections, tab markers, focus and drop targets in both light and dark mode. The choice is saved between launches.
- Type to filter: just start typing in the list (Japanese IME included); ↑↓ pick, Enter opens, Esc clears. Can be turned off in the `⋯` menu.
- Resizable columns: drag a header border; double-click a border to reset.
- Filter as you type (`Ctrl+F`) and recursive search (`Ctrl+Shift+F`) that streams results while it scans.
- Japanese-aware matching and sorting: full-width/half-width, hiragana/katakana and case are treated as equal, so `てすと` finds `テスト.txt` and `ﾃｽﾄ.txt`. Numbers sort naturally (`file2` before `file10`, `画像２` before `画像10`).
- Bundled UI font **8823 Gothic**: JetBrains Mono (Latin) and BIZ UDゴシック (Japanese) share one baseline. A full-width Japanese character uses two half-width cells, so mixed names stay aligned. Both fonts use SIL OFL 1.1 (`assets/fonts/OFL.txt`) and are merged by `tools/build_font.py`. The system Japanese font (Yu Gothic UI / Hiragino) serves as a fallback. To choose another font, set `FONT_8823`.
- macOS file names stored in decomposed form (NFD, e.g. ガ as カ + ゛) are shown composed, and match searches typed in normal (NFC) form.
- IME input (日本語入力) works in every text field: rename, filter, search, path bar.
- Copy / cut / paste through the system clipboard: files copied or cut here can be pasted in Explorer or Finder, and the other way round. On macOS, `⌥⌘V` moves the copied files, as in Finder.
- When a name is already taken where files are going, 8823 asks first: replace (the old item goes to the Recycle Bin or Trash), skip, or keep both.
- Undo with `Ctrl+Z`: the last copy, move, rename, new folder, or move to the Recycle Bin or Trash is taken back, up to 50 steps. Nothing is overwritten on the way back. `Ctrl+Shift+Z` (also `Ctrl+Y` on Windows) does it again.
- A copy or move that takes a while shows a Stop button in the status bar. It stops after the file in progress and leaves no half-copied item behind.
- Rename in place (F2), new folder, Recycle Bin delete, permanent delete with confirmation, drag files in from Explorer.
- Favorites in the sidebar: add any folder with the `+` next to FAVORITES, with `Ctrl+D`, or from the right-click menu. Drag to reorder, right-click to remove. They are kept in a plain text file, `favorites.txt`, under `%APPDATA%\8823` (Windows) or `~/Library/Application Support/8823` (macOS); set `CONFIG_8823` to use another folder.
- Go-to palette (`Ctrl+P`) over favorites, recent folders and drives. It also sends the selection to the folder you pick: `Ctrl+Enter` copies it there and `Shift+Enter` moves it (`⌥↩` and `⌘↩` on macOS).
- Press `F1` for every shortcut.
- The window title shows the version and includes the short commit ID in GitHub Actions builds.

## Why egui / eframe

| | egui (chosen) | Slint | iced | Win32/WinUI |
|---|---|---|---|---|
| Startup and redraw speed | Very fast, GPU, immediate mode | Fast | Fast | Fastest |
| Japanese IME | Works via winit | Works | Partial | Native |
| CJK fonts | Load any system font | Yes | Yes | Native |
| Single small .exe, no runtime | Yes | Yes | Yes | WinUI needs runtime |
| Cross-compile from Linux | Yes (mingw) | Yes | Yes | Harder |
| Effort for a dense custom list view | Low | Medium | Medium | High |

egui gives the best mix of raw speed, a fully custom look, and easy iteration. The file list is hand-painted rather than built from widgets, which is what keeps it fast.

## Build

Windows (native):

```
cargo build --release
target\release\8823.exe
```

From Linux (cross-compile):

```
rustup target add x86_64-pc-windows-gnu
sudo apt install mingw-w64
cargo build --release --target x86_64-pc-windows-gnu
```

macOS (.app for Apple Silicon):

```
./scripts/bundle-mac.sh      # → dist/8823-mac.zip
```

The app is built for Apple Silicon only, which keeps it half the size of a universal one. For a universal app that also runs on Intel Macs, run `ARCHS="aarch64 x86_64" ./scripts/bundle-mac.sh`.

The app is ad-hoc signed, not notarized. On first launch, right-click 8823.app → Open (or run `xattr -dr com.apple.quarantine 8823.app`).

GitHub Actions (`.github/workflows/build.yml`) builds `8823-win.zip` (containing `8823.exe`) and `8823-mac.zip` on every push and attaches both to releases for `v*` tags.

## macOS differences

- Shortcuts use ⌘ wherever Windows uses Ctrl, plus Finder conventions: ⌘⌫ Trash, ⌥⌘⌫ delete permanently, ⌘↑ parent, ⌘↓ / ⌘O open, ⌘[ ⌘] back/forward, ⇧⌘G go to folder, ⇧⌘. hidden files, ⌥⌘C copy path, ⌥⌘V paste and move.
- Both Ctrl+I and ⌘I show or hide the preview panel.
- Sidebar lists `/Volumes` (external disks, DMGs, network shares), iCloud Drive and `~/Library/CloudStorage` (Dropbox, Google Drive, OneDrive…).
- Files flagged hidden with `chflags hidden` are treated as hidden, like dotfiles.

## Keyboard (Windows; press F1 in the app for the current platform)

| Key | Action |
|---|---|
| ↑ ↓ PgUp PgDn Home End | Move (Shift extends selection) |
| Enter | Open |
| Ctrl+I | Show or hide the preview panel |
| Backspace, Alt+↑ | Parent folder |
| Alt+← / Alt+→ | Back / forward |
| Space / Ctrl+A | Toggle / select all |
| Ctrl+F / Ctrl+Shift+F | Filter / search subfolders |
| Ctrl+P / Ctrl+L | Go to folder (Ctrl+Enter copies the selection there, Shift+Enter moves it) / edit path |
| Ctrl+D | Add the selected folder (or this folder) to Favorites |
| Ctrl+C X V | Copy, cut, paste (shared with Explorer and other apps) |
| Ctrl+Z / Ctrl+Shift+Z | Undo / redo the last file operation |
| F6 / Shift+F6 | Move / copy the selection to the other pane |
| Ctrl+Shift+C | Copy full path |
| F2 | Rename |
| Delete / Shift+Delete | Recycle Bin / delete permanently |
| Ctrl+Shift+N | New folder |
| Ctrl+\\ / Tab | Dual pane / switch pane |
| Ctrl+B | Show or hide the sidebar |
| Ctrl+H | Show hidden files |
| Ctrl+- / Ctrl+0 | Zoom out / reset display scale |
| F5 | Refresh |
