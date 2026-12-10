# Screen Capture

A Lightshot-style screenshot tool for Windows and Linux, written in Rust. Press **PrtSc**,
select an area, draw on it, copy it. Press **Ctrl+PrtSc** to keep the capture floating on screen,
to compare it with what changes. Press **Shift+PrtSc** to record the area as an animated GIF or an
MP4 video.

A single executable (about 1.3 MB on Windows) that lives in the notification area / system tray.

![The capture overlay: a selected area with an arrow, a circle, a box, numbered steps and pixelated emails, with the toolbars beside it](docs/editor.png)

## Build

```sh
cargo build --release
# Windows: target/release/screen-capture.exe
# Linux:   target/release/screen-capture
```

**Windows**: requires the MSVC Rust toolchain (`x86_64-pc-windows-msvc`) and the Windows SDK
(installed with Visual Studio Build Tools), which is used to embed the icon and DPI manifest. No
runtime dependencies.

**Linux**: needs a C and C++ toolchain (the C++ compiler builds the bundled OpenH264 encoder for
MP4), clang (for the PipeWire bindings) and the PipeWire headers. `nasm`, if installed, makes
OpenH264 faster; without it, it's built without assembly.

| Distribution | Packages |
|---|---|
| Debian / Ubuntu | `build-essential pkg-config clang libpipewire-0.3-dev` |
| Fedora | `gcc gcc-c++ pkgconf clang-devel pipewire-devel` |
| Arch | `base-devel clang pipewire` |

At runtime it needs `libpipewire-0.3` and `libstdc++` (both present on any current desktop).
Optional extras:

- `tesseract` (packages `tesseract-ocr` / `tesseract`): makes pixelate safe for text (see
  below). Without it, pixelate falls back to a color mosaic.
- `zenity` (or `kdialog` on KDE): the Save dialog and the custom color picker. Without them,
  Ctrl+S saves straight to `~/Pictures/Screen Capture/`.
- A tray that supports StatusNotifierItem: KDE, XFCE, Cinnamon, sway/waybar and most others
  do; GNOME needs the "AppIndicator and KStatusNotifierItem Support" extension. Without a tray,
  use PrtSc and the command line below.

## Use

| Key / action | What it does |
|---|---|
| **PrtSc** | Open the capture overlay |
| **Ctrl+PrtSc** | Pin an area: select it (or click a window) and it floats on screen right away (see [Pinned captures](#pinned-captures)) |
| **Shift+PrtSc** | Record a GIF or an MP4 (see [Recordings](#recordings-gif-or-mp4)): select an area (or click a window) and recording starts immediately; **Tab** switches the format first |
| **PrtSc** while recording | Stop and save the recording |
| Tray icon click | Capture; right-click for the menu |

On Windows, Alt/Win+PrtSc are left alone, so the Windows built-ins keep working.

Over an admin (elevated) window, Windows keeps PrtSc from other apps, so Screen Capture opens the
editor from the screenshot Windows copies to the clipboard instead. There every PrtSc opens the
editor (or stops a recording), since Ctrl and Shift can't be read; the editor takes the keyboard
after your first click in it. This needs the Windows setting that makes PrtSc open the Snipping
Tool to be off.

### In the overlay

- **Drag** to select an area, or **click** to snap to the window under the cursor (the desktop
  snaps to the whole monitor). A magnifier shows exact pixels and colors; **C** copies the color
  under the cursor as `#RRGGBB`.
- Move the selection by dragging inside it, resize with the handles or edges. Arrow keys nudge
  it (Shift = 10 px), Ctrl+arrows resize. Ctrl+A selects the whole monitor.
- **Tools** (vertical toolbar): Pen `P`, Line `L`, Arrow `A`, Rectangle `R`, Ellipse `E`,
  Marker `M`, Text `T`, Step numbers `N`, Pixelate `X`. Hold **Shift** for 45° lines and
  squares/circles. Step numbers count up with each click (1, 2, 3…); hold the button to drag one
  into place.
  Click the color dot for the palette: colors (the `+` for any color), sizes and the outline. The
  **size** row has five sizes, thin to thick, for the current tool: stroke width for lines and
  shapes, or the marker's width, the text size, the step numbers' size or pixelate's block size.
  The **mouse wheel** changes it in finer steps, and the palette shows the exact value.
- **Outline**: drawings get a halo so they're visible on any background. Pick it in the palette's
  Outline row: off, **auto** (the default), white, black, or a custom color. Auto picks black or
  white per drawing: it always contrasts with the drawing's color, and for mid-tone colors (red,
  blue, green…) it also stands out from the background under the drawing. **O** toggles it off
  and back on. It applies to what you draw next and is remembered. The marker and pixelate don't
  get one.
- **Moving and deleting**: with no tool selected, **drag any drawing to move it** (lines and
  outlines are grabbed by their stroke, so clicking inside a rectangle still moves the selection).
  Pointing at a drawing shows a small **×** on its corner: click it to remove the drawing (it
  stays a moment after you move away, so you can reach it). **Delete** removes the drawing under
  the cursor too. Ctrl+Z undoes moves and deletes.
- **Text**: click to place, type (Enter for a new line, Ctrl+V pastes), click elsewhere or
  press Esc to finish. The arrow keys, Home and End move the cursor in the text (Ctrl+Left/Right
  by words), and a click in the text puts it there. **Click a text to edit it** again, or drag it
  (also while typing). This works with no tool selected or with the Text tool.
- **Pixelate** works on anything and is safe for passwords and keys. Plain pixelated text can be
  read back by rendering guesses in the same font and comparing (tools like Depix do this). So
  before pixelating, OCR finds the words (the engine built into Windows; Tesseract on Linux),
  and they're replaced with random fake words of the same size, color and roughly the same
  width. Images are pixelated normally, and text looks like pixelated text, just not the real
  text. What still shows is where words are and roughly how long, as with any redaction box.
  Text the OCR misses gets ordinary pixelation; if OCR isn't available at all, the area becomes
  a mosaic of its colors instead. The result is frozen when you draw it, so in recordings nothing
  typed behind it shows.
- **Ctrl+C**, **Enter** or **double-click** copies the image to the clipboard and closes.
  **Ctrl+Shift+C** copies it as a base64 data URL instead (`data:image/png;base64,…`, as text),
  to paste straight into HTML, CSS, Markdown or JSON.
  **Ctrl+P** or the pin button copies it and pins it on screen. **Ctrl+S** saves a PNG. **Ctrl+Z / Ctrl+Y** undo/redo. **G** (or the GIF / MP4 button) records the selection; **Tab** switches between GIF and MP4.
  **Esc** closes. **Right-click** steps back (cancels tool, then selection, then closes).

Pixelate next to plain pixelation. In the self-test (see [Development](#development)), a
Depix-style attack reads plain pixelated passwords back 15 out of 15 times, and 0 out of 15 with
this pixelate:

<table>
<tr><td>Original</td><td><img src="docs/pixelate-original.png" width="330" alt="The text: password: maple-river-73"></td></tr>
<tr><td>Plain pixelation</td><td><img src="docs/pixelate-plain.png" width="330" alt="The same text, plainly pixelated"></td></tr>
<tr><td>Screen Capture</td><td><img src="docs/pixelate-safe.png" width="330" alt="The same text, with the words replaced by fake ones and then pixelated"></td></tr>
</table>

### Pinned captures

![A code editor with two pinned captures floating over it: a chart at 75% zoom with the pin toolbar, and a small card at 60% opacity](docs/pin.png)

**Ctrl+PrtSc** skips the editor: select an area (or click a window) and it's pinned and copied at
once; draw on it later with the pin's edit button if you need to. The editor's pin button pins
an annotated capture. A pinned capture floats above other windows, exactly where it was taken, so
you can compare it with the screen as it changes (or with another pin):

- Hovering it shows a small **toolbar**: the zoom (when it isn't 100%; click to go back),
  **opacity** (cycles 100, 80, 60, 40%), **copy**, **save**, **edit** and **×** to close.
- **Edit** (the pencil, or **Ctrl+E**) reopens it in the editor right where it is, with every
  tool. Drawings you made before can still be moved or deleted. Finishing (Enter, Ctrl+C, the pin
  button) updates the pin, keeping its place, zoom and opacity; Esc leaves it as it was.
- **Drag** it anywhere; **drag an edge or corner** to resize it (the picture keeps its
  proportions). The **arrow keys** nudge it by a pixel (Shift = 10 px) to line it up.
- **Mouse wheel** zooms (10–800%, around the cursor); **Ctrl+0** goes back to 100%.
- **Ctrl+wheel** changes its opacity: lower it and lay the old capture over the live screen to see
  what moved.
- **Ctrl+C** copies it, **Ctrl+Shift+C** copies it as a base64 data URL, **Ctrl+S** saves it,
  **Esc** or **double-click** closes it. On Windows, **right-click** opens a menu with these, edit,
  opacity presets and "Close all pins"; on Linux it shows the controls again.
- Pins hide while you take a new capture, so they don't end up in it. (Recordings show them.)

**Recent captures** in the tray menu lists the last 10 captures (copied, saved or pinned) with
thumbnails; click one to pin it again. The history is kept in memory only: it's gone when the app
exits, and "Clear history" empties it right away.

### Recordings (GIF or MP4)

![A task board being recorded: a red frame around two columns and the recording bar below it showing REC 00:07, 108 frames and a Stop button](docs/recording.png)

Recordings are saved as an animated **GIF** or an **MP4** video. Choose in the tray menu
(**Recording format**), or press **Tab** in the editor or while selecting the area after
Shift+PrtSc; the record button and the hint show the current format. The choice is remembered.
Everything else works the same in both formats:

- **Draw while recording** (Windows 10 version 2004 or later): the drawing toolbar stays next to
  the recorded area (inside it when there's no room; drag it by its background if it's in the
  way), with the same tools, colors and outline as the editor. Pick a tool and draw on the area:
  the drawing is in the recording from that moment on, and leaves it when you delete it, so you
  can point something out and wipe it again: pointing at a drawing shows a **×** on its corner
  that removes it. While a tool is picked, the area takes the mouse and the keyboard, so the
  editor's keys work (tool letters, **Delete** for the drawing under the cursor, **Ctrl+Z /
  Ctrl+Y**, **O**, the wheel for the size). **Esc** or **right-click** puts the tool away: clicks
  go to your apps again and the keyboard goes back to the window you were in. With no tool,
  drawings can still be dragged or removed with their ×. The trash button clears them all (Ctrl+Z
  brings them back). Text shows up in the recording as you type it. A pixelate goes in once you
  let go of it, made safe as usual from what's on screen then.
- Annotations drawn in the editor before pressing **G** are in the recording from the start, and
  can be moved or deleted while it runs.
- A red frame marks the recorded area. The floating bar shows the time and has **Stop** and
  **discard** buttons (drag it by its background if it's in the way). It and the drawing toolbar
  are excluded from the recording.
- Recordings are saved to `Pictures\Screen Capture\` (`~/Pictures/Screen Capture/` on Linux) and
  put on the clipboard as a file, so they paste (still animated) into a file manager, Slack,
  Discord, Teams, e-mail and so on. Click the notification to show the file.
- Frame rate (10–30 fps) and whether the mouse cursor is recorded are in the tray menu.
- Unchanged frames are merged: a frame stays up until something changes. Frames that can't be
  encoded as fast as they're captured are finished after Stop, with progress in the bar.

**GIF** plays anywhere an image does and loops. Each frame stores only the changed rectangle,
with unchanged pixels transparent; each frame gets its own palette, and quantization runs in
parallel. Typical UI recordings stay small.

**MP4** (H.264) keeps full color and is usually many times smaller, especially with motion,
scrolling or photos. It plays in browsers, chat apps and video players, with the index at the
start so it can stream.

- **Windows** uses the H.264 encoder built into Windows (the graphics card's, where it has one),
  so nothing is bundled. Windows "N" editions need Microsoft's Media Feature Pack for MP4; GIFs
  work without it.
- **Linux** uses OpenH264, built into the app.
- H.264 needs even sizes and has limits, so an odd width or height loses its last pixel, areas
  under 34 px (16 px on Linux) are enlarged by a whole factor, and areas over 4096 × 2304
  (3840 × 2160 on Linux; turned for portrait) are scaled down. The notification shows the size
  stored.

### Tray menu

Capture, Capture and pin, Record GIF / MP4, Recent captures, Close all pins (when there are any),
**Recording format** (GIF or MP4), recording frame rate, cursor in recordings, open the recordings
folder, **Start with Windows** /
**Start at login** (registers the executable's current path; move it to its final location
first), About (version, links to Pixobit Solutions and the source code), Exit.

Command line: `screen-capture --capture`, `--pin` or `--record` triggers a capture in the running
instance (handy for binding to another key or a shortcut). `--record` records in the chosen
format; `--gif`, its name before MP4, still works and does the same. Like PrtSc, `--capture` during
a recording stops it; on Linux, `--stop` does only that.

Settings: `%APPDATA%\screen-capture\settings.ini` on Windows,
`~/.config/screen-capture/settings.ini` on Linux.

## Linux notes

Everything above works the same on X11 and Wayland, with these differences.

**X11**: PrtSc is grabbed directly. Many desktops already bind PrtSc to their own screenshot tool
(GNOME, KDE, XFCE, Cinnamon, openbox's default config…); then the app says so on startup, and you
can free the key or bind another one in the desktop's keyboard settings to
`screen-capture --capture` (and Ctrl+PrtSc to `screen-capture --pin`, Shift+PrtSc to
`screen-capture --record`). Pins stay on top, and Ctrl+wheel opacity works with a compositing window
manager (GNOME, KDE, XFCE with compositing, picom…).

**Wayland** doesn't let apps read the screen or grab keys directly, so the app goes through the
desktop portals (`xdg-desktop-portal` plus your desktop's backend):

- **Screenshots** use the Screenshot portal. GNOME asks once whether to allow it.
- **PrtSc** is registered through the GlobalShortcuts portal where the desktop has one (KDE
  Plasma 5.27+, GNOME 48+); the desktop may ask you to confirm or pick the key. Elsewhere (sway,
  Hyprland, …), the app explains this once on startup; bind the keys in your compositor config,
  e.g. for sway:

  ```
  bindsym Print exec screen-capture --capture
  bindsym Ctrl+Print exec screen-capture --pin
  bindsym Shift+Print exec screen-capture --record
  ```

- **Recording** uses the ScreenCast portal and PipeWire. The first recording asks which
  screen to share; the choice is remembered.
- Wayland doesn't tell apps where windows are, so **a click selects the whole screen** instead of
  a window. The overlay covers one monitor (the primary one), and the recording bar is placed by
  the compositor (drag it aside if needed); there's no red frame around the recorded area.
- **Drawing while recording** isn't available on Linux yet (on X11 or Wayland): annotations drawn
  in the editor before pressing **G** are recorded, but can't be changed during the recording.
- **Pins** can be dragged, zoomed, copied and saved, but Wayland leaves the rest to the
  compositor: they don't stay above other windows, don't open exactly where the capture was,
  can't change opacity or be nudged with the arrow keys, and can't hide while you take a new
  capture (drag them aside or close them first).
- wlroots compositors (sway, Hyprland, river, …) need `xdg-desktop-portal-wlr` (or
  `xdg-desktop-portal-hyprland`) **and** `xdg-desktop-portal-gtk`: the Screenshot portal only
  works when a backend for its permission dialog is installed too.

## Development

Debug builds include a non-interactive self-test that captures the screen, renders the overlay
offscreen, checks text editing, drawing, pin mode, pin zoom and opacity (on Windows with a real,
off-screen pin window), drawing on a recording (on Windows also with a real drawing window and a
short real recording, so the toolbar and the recording bar show for a moment), the history,
outlines and pixelate (including an attack that tries to read pixelated passwords back), encodes
GIFs and MP4s (synthetic and from the screen; odd, tiny and huge sizes; drawings changing
mid-recording; cancelling) and checks the files, and writes the results to a folder:

```sh
cargo run -- --selftest out [photo-tests-dir]
```

The optional folder holds `photo_*.png` images with a photo in the left 320 px and text on the
right, to check that pixelate scrambles the text and leaves the photo alone.

Linux debug builds also have `--dump-screen <file.png>` (save the X screen), `--portal-test <dir>`
(portal screenshot plus a 3-second screen-cast recording) and
`--pipewire-test <dir> <node> <w> <h>` (record from any PipeWire video node).

| Module | Purpose |
|---|---|
| `editor.rs` | The overlay: selection, toolbars, magnifier, annotation editing, and drawing on a recording (live mode); platform-neutral |
| `annotate.rs` | Shapes and their rasterization (tiny-skia), safe pixelate |
| `ocr.rs` | Shared OCR preparation and word/line merging for pixelate |
| `recording.rs` | Recording formats, frames and the drawings stamped on each, results; picks the encoder |
| `gif_enc.rs` | GIF encoder (frame diffing, quantization, parallel LZW) |
| `mp4_enc.rs` | MP4: frame timing, H.264 size limits, YUV conversion, moving the index to the front; each platform supplies the H.264 writer |
| `recbar.rs` | The recording bar, drawn the same on both platforms |
| `pin.rs` | A pinned capture's zoom, opacity, labels and drawing; each platform's window feeds it input |
| `history.rs` | The last 10 captures, compressed in memory, for the tray menu |
| `text.rs`, `ui.rs`, `icon.rs` | Font rendering, UI drawing and icons, app icon |
| `win/` | Windows: tray, PrtSc keyboard hook, overlay and pin windows, GDI and Desktop Duplication capture, clipboard, WinRT OCR, recording and its see-through drawing window, Media Foundation MP4 writer |
| `linux/` | Linux: tray (StatusNotifierItem), X11 key grab and capture, portals, pin windows, PipeWire recording, OpenH264 MP4 writer, Tesseract OCR, dialogs |

## About

Made by [Pixobit Solutions](https://pixobit.eu). Source code:
[github.com/heyitsistvan/screen-capture](https://github.com/heyitsistvan/screen-capture).
