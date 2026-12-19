# lcdcap

Play any video on the **Corsair iCUE LCD Cap for Elite Capellix coolers** — straight over USB, no iCUE required for the screen.

A small Rust tray app for Windows and Linux. Pick a video — or paste a **YouTube link** and it streams straight from the pipe — to the 480×480 round LCD at 20 fps and loops it. Starts with the OS and replays your last video at logon.

**Tested on:** CORSAIR iCUE H150i Elite with the official *LCD Cap for Elite Capellix coolers* (`1b1c:0c39`), Windows 11.

**Install:** grab the [latest release](https://github.com/j0e1an/lcdcap/releases/latest), extract, run `lcdcap` — **ffmpeg and yt-dlp are bundled** in the archive, nothing to install. (`lcdcap` prefers `ffmpeg`/`yt-dlp` binaries sitting next to it and falls back to `PATH`.)

## What it is

The LCD Cap (`1b1c:0c39`) is a 480×480 JPEG-frame display hanging off the pump's USB. Corsair's iCUE drives it, but the transport is simple enough to talk to directly:

- Each frame is a 480×480 JPEG, chunked into 1016-byte pieces.
- Each chunk goes out as a 1024-byte HID report (report ID `0x02`):

```
offset  meaning
0       0x02  report id
1       0x05  fixed
2       0x03  live framebuffer   (0x40 = slow gallery write — see gotchas)
3       is_last chunk of frame (0/1)
4-5     chunk index, u16 LE, restarts per frame
6-7     valid bytes in this chunk, u16 LE (≤ 1016)
8..     JPEG bytes, zero-padded to 1024
```

- ~1 ms sleep between writes; pace frames at your target fps.

`lcdcap` shells out to **ffmpeg** to decode any video and pipe MJPEG frames, then writes them to the cap itself. It works alongside a running iCUE — iCUE keeps your fan curves and the RGB ring (e.g. ASUS Aura Sync), while lcdcap owns the screen.

## Features

- Tray app: **Play video…**, **Play YouTube…**, **Stop**, **Orientation (0°/90°/180°/270°)**, **Loop** (default on), **Quit**
- **Play YouTube…**: paste any YouTube link into the popup — `yt-dlp` streams the video straight into ffmpeg, so playback starts in seconds no matter how long the video is (audio is skipped, ≤480p is picked)
- Double-click the tray icon to open the file picker
- Autostarts with Windows (HKCU `Run` key) and autoplays the last video or link
- Accepts a file **or YouTube URL** argument — drag onto the exe, or *Open with → lcdcap*
- Center-crop fill (a 16:9 video loses its side edges instead of gaining letterbox bars)
- Settings persisted to `%APPDATA%\lcdcap\settings.json`

## Build from source

Requires ffmpeg on `PATH` for development, plus:

- **Windows:** MSVC toolchain
- **Linux:** `sudo apt install libudev-dev libgtk-3-dev libxdo-dev`

```sh
cargo build --release
# target/release/lcdcap.exe  (Windows)  /  target/release/lcdcap  (Linux)
```

Autostart registers itself on first run: HKCU `Run` key on Windows, `~/.config/autostart/lcdcap.desktop` on Linux.

## Gotchas learned the hard way

- **Header byte 2** decides everything: `0x03` streams live at 20 fps; the `0x40` used by some community tools is a gallery-slot write — intermediate frames never render, only the last image lands, and heavy use **wedges the cap** until it is power-cycled (lift it off the pump's pogo pins for 5 s — no tools needed).
- The cap reverts to its stored iCUE picture when nothing is streaming to it.
- One writer at a time: close iCUE's LCD editor (or any other tool) while streaming.
- No audio — the cap has no speaker.

## Credits

Protocol groundwork from the community:

- [corsair-lcd-blank](https://github.com/toshokanneko/corsair-lcd-blank) — first public JPEG-chunk writer for the Capellix cap
- [Algor](https://github.com/SRGP74mex/Algor) — pcap-verified protocol notes for the sibling Nautilus LCD Cap ([PROTOCOLO_LCD_CAP_OBSERVADO.md](https://github.com/SRGP74mex/Algor/blob/main/docs/PROTOCOLO_LCD_CAP_OBSERVADO.md))
