# MeetRec

Records a Google Meet call on Windows: the Meet window (or a whole screen), everything you
hear, and your microphone, into one MP4 file. Written in Rust, with no external tools needed
at run time.

It works for any window or screen, not only Meet.

## Build

Requires Rust (stable, MSVC toolchain) on Windows 10 version 1903 or later. Windows 11 is
recommended: it lets the recorder hide the yellow capture border.

```
cargo build --release
```

This produces two programs in `target\release`:

| File | What it is |
| --- | --- |
| `meetrec-gui.exe` | The desktop app. Double-click it. |
| `meetrec.exe` | The same recorder for the command line and scripts. |

Both are self-contained and can be copied anywhere.

## Installer and sharing

```
powershell -ExecutionPolicy Bypass -File installer\build.ps1
```

builds two files in `dist` (needs [Inno Setup 6](https://jrsoftware.org/isinfo.php)):

| File | What it is |
| --- | --- |
| `MeetRec-Setup-<version>.exe` | Installer: Start menu entry, optional desktop shortcut, uninstaller. Installs for the current user, so no administrator password is needed. |
| `MeetRec-<version>-portable.zip` | The same programs in a folder; unzip and run, nothing is installed. |

Either file is all another person needs. The programs carry their own C runtime, so the
target PC needs nothing installed first: just 64-bit Windows 10 (1903 or later) or 11.

The files are not code-signed. On a PC that downloads the installer, Windows SmartScreen
shows "Windows protected your PC"; the person clicks **More info**, then **Run anyway**.
Removing that warning requires a code-signing certificate from a certificate authority.

Uninstalling removes the program only; recordings and saved settings stay.

The version number comes from `Cargo.toml`. The icon is `assets\meetrec.ico`, and the guide
that ships with the app is `installer\ReadMe.txt`.

## Using the app

1. Open your Meet call in its own browser window, with the Meet tab in front.
2. Start `meetrec-gui.exe`. With **Automatic** selected it finds the Meet window by itself and
   says so. If no Meet window is open it records the whole screen instead.
3. Press **Start recording**. Press **Stop and save** when done.

**Automatic follows you.** While you are in the call, the Meet window is recorded. When you
switch to another window, for example to present a website, your whole screen is recorded
instead, and it goes back to the Meet window when you return to it. So what you show is what
gets recorded. Everything you bring to the front is recorded in this mode; choose
**Google Meet window only** if the recording should stay on the call whatever you do
elsewhere.

Recordings go to `Videos\MeetRec` unless you change the folder. Volumes can be adjusted while
recording. Closing the Meet window ends the recording and saves it.

To record **sound only**, choose "Sound only — no video" under "What to record". Nothing on
screen is captured and the result is an `.m4a` audio file (about 70 MB per hour). The app
always opens on Automatic; sound only is chosen each time you want it.

## Using the command line

```
meetrec                               record with the defaults (follow the Meet call, else the screen)
meetrec record --source meet          the Meet window only, whatever else you open
meetrec list                          show screens, windows and audio devices
meetrec record --source monitor:2     record the second screen
meetrec record --source "window:Meet" record the first window with "Meet" in its title
meetrec record --no-mic -o call.mp4   only the other participants, to a named file
meetrec record --audio-only           sound only, no video, saved as .m4a
meetrec record --help                 all options
```

While recording: **Enter** or **Ctrl+C** stops, **p** then **Enter** pauses and resumes.

| Option | Default | Meaning |
| --- | --- | --- |
| `--audio-only`, `-a` | off | Record sound only, as an `.m4a` file; video options are ignored |
| `--source` | `auto` | `auto` (follow the Meet call and what you present), `meet` (Meet window only), `primary`, `monitor:N`, `window:TEXT`, `follow:TEXT` (like `auto`, anchored on another window), `hwnd:0xHANDLE` |
| `--fps` | `30` | Frames per second, 1 to 60 |
| `--max-height` | `1080` | Scale taller sources down to this height; `0` keeps the source size |
| `--bitrate` | automatic | Video bitrate in kbit/s |
| `--no-system-audio`, `--no-mic` | | Leave out one audio source |
| `--system-device`, `--mic-device` | Windows default | Pick a device by name |
| `--system-gain`, `--mic-gain` | `1.0` | Volume of each source |
| `--no-voice-cleanup` | | Record the microphone untouched (see "Sound quality") |
| `--echo-cancel` | off | Ask Windows to remove speaker echo from the microphone |
| `--stats` | | Print audio timing statistics when the recording ends |
| `--no-cursor` | | Hide the mouse pointer |
| `--classic-mp4` | off | Write a classic MP4 instead of the crash-safe one |
| `--duration` | | Stop after this many seconds |

## Sound quality

The other participants are recorded exactly as you hear them. Your own voice is different:
Meet cleans your microphone before anyone hears it, but a recorder taps the microphone
directly and would get the raw signal, with room noise, hum and uneven volume. So MeetRec
cleans the microphone itself ("Clean up my voice", on by default):

1. a steep filter below 100 Hz removes rumble, desk thumps and mains hum;
2. a neural noise suppressor (RNNoise) turns background noise down by about 15 to 20 dB;
3. automatic level control brings quiet speech up and holds loud speech down. It stands
   still while the call's own audio is playing, so it never turns up the other participants
   leaking from your speakers into the microphone.

Turn it off (`--no-voice-cleanup`) to record the microphone untouched, for example with a
studio microphone you process yourself.

What it cannot fix is the microphone itself. A laptop's built-in microphone is far from
your mouth and many deliver nothing above 8 kHz, which sounds slightly muffled. A headset
or any microphone close to your mouth improves the recording more than any processing.

To hear what the clean-up does to an existing recording:

```
ffmpeg -i recording.mp4 -vn -ar 48000 -c:a pcm_s16le in.wav
cargo run --release --example clean_wav -- in.wav out.wav
```

## Good to know

- **When recording one window only, keep it visible.** Browsers stop drawing a window that
  is minimized or completely covered by another window, and the recording would show a
  frozen picture. It can be partly covered, or on a second screen. Automatic does not have
  this problem: it shows your screen whenever the Meet window is not the one in front.
- **Use headphones, or turn on echo reduction.** With speakers, your microphone also picks up
  the other participants, and they are heard twice in the recording.
- **The file survives a crash.** Recordings are written as fragmented MP4, which is saved
  continuously. If the PC crashes or loses power, everything up to the last second still
  plays. A few older video editors do not open fragmented files; for those, use
  `--classic-mp4`, or convert a finished recording without re-encoding:
  `ffmpeg -i in.mp4 -c copy out.mp4`.
- **Existing recordings are never overwritten.** If the file name is taken, a numbered name
  is used.
- **Tell people they are being recorded.** In many places recording a call without the
  participants' consent is illegal.

## How it works

```
Windows Graphics Capture ─► newest frame ─► 30 fps ticker ─► GPU scale + NV12 ─┐
                                                                               ├─► H.264 + AAC ─► MP4
WASAPI loopback (system) ─────────────────┐                                    │
                                          ├─► timeline mixer ─► 16-bit PCM ────┘
WASAPI capture (mic) ─► voice clean-up ───┘
```

- **One clock.** Windows Graphics Capture and WASAPI both timestamp against
  `QueryPerformanceCounter`. Every audio packet is placed on a timeline by its timestamp and
  every video frame is stamped from the same clock, which is what keeps picture and sound
  together over a long meeting.
- **Silence is handled.** WASAPI loopback delivers nothing while the PC is silent. Because
  packets are placed by timestamp, the gap stays silent instead of later audio sliding
  forward.
- **Constant frame rate.** Windows only delivers a frame when the picture changes. A ticker
  samples the newest frame at exactly the chosen rate, so the file plays and edits
  everywhere, and a still screen costs almost nothing.
- **The GPU does the heavy work.** Frames are scaled and converted on the GPU and handed to
  the hardware H.264 encoder (AMD, Intel or NVIDIA) without leaving video memory. Without a
  hardware encoder Windows falls back to its software encoder.
- **Devices can come and go.** If a device is unplugged, or the Windows default device
  changes mid-call (for example headphones being plugged in), the recorder reopens the
  right device and carries on.

| File | Role |
| --- | --- |
| `src/clock.rs` | The shared clock, and pause as removed time intervals |
| `src/audio.rs` | WASAPI capture threads for system audio and microphone |
| `src/mixer.rs` | Timeline mixer, gain, limiter |
| `src/dsp.rs` | Voice clean-up for the microphone |
| `src/capture.rs` | Screen and window capture, and following the person between them |
| `src/video.rs` | Frame ticker, GPU scaling and colour conversion |
| `src/encoder.rs` | Media Foundation H.264 / AAC / MP4 writer |
| `src/recorder.rs` | Starts, pauses and stops a recording session |
| `src/sources.rs` | Finds screens, windows and the Meet window |
| `src/main.rs`, `src/gui.rs` | Command line and desktop front ends |

Run the unit tests with `cargo test`.
