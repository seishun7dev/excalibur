# Excalibur

Share your screen at up to 4K 60 fps, straight from one computer to another. There is an app for Mac and Windows. People in a room can talk to each other. A small server introduces people and passes on chat. Video and sound never go through it.

## Folders

| Folder | What it is |
|---|---|
| `crates/app` | The Mac and Windows app (gpui) |
| `crates/win-media` | Windows screen capture, sound, video encode and decode |
| `crates/protocol` | The messages between the server and its clients |
| `crates/server` | The server: rooms, people, chat |
| `web` | The web page. The server does not serve it yet, and it still uses its old message format. |
| `vendor` | Four patched libraries. Our changes are marked `streamer:` |

## Run

| What | Command |
|---|---|
| App | `cargo run --release -p app` |
| Server on this computer | `PORT=3999 cargo run -p server` |
| App with that server | `STREAMER_SERVER=ws://127.0.0.1:3999/ws cargo run --release -p app` |
| Mac app to double-click | `sh package-mac.sh` makes `dist/Excalibur.app` and the installer `dist/Excalibur.dmg` |
| Windows app to double-click | `cargo build --release -p app` makes `target\release\Excalibur.exe`. Then `iscc windows-installer.iss` (Inno Setup) makes the installer. |

Without `STREAMER_SERVER` the app uses `wss://excalibur-server.onrender.com/ws`.

## Test

| What | Command |
|---|---|
| Server and messages | `cargo test -p protocol -p server` |
| App | `cargo test -p app` |
| App, full path (Mac; needs the server on port 3999, Screen Recording permission and `dist/Excalibur-mac.zip`) | `cargo test --release -p app -- --include-ignored --test-threads=1` |
| Windows parts, from a Mac | `cargo check -p win-media --target x86_64-pc-windows-msvc` |

The app itself does not build for Windows on a Mac.

## Server on Render

| Setting | Value |
|---|---|
| Root directory | empty |
| Build command | `cargo build --release -p server` |
| Start command | `./target/release/server` |
| Health check | `/health` |
| `LATEST` | `<version> <SHA-256 of Excalibur-mac.zip> <SHA-256 of Excalibur.exe>` |

`LATEST` is what makes the green download icon appear in older apps. Set it last, when the release is on GitHub.

## Release

GitHub builds both apps (`.github/workflows/release.yml`).

1. Set the new version in `crates/app/Cargo.toml`, run `cargo check -p app` (it updates `Cargo.lock`), commit and push.
2. Push a tag with the same version: `git tag v0.40.3`, then `git push origin v0.40.3`.
3. When the run is green, the release has `Excalibur.dmg` and `Excalibur-Setup.exe` for a first install, and `Excalibur-mac.zip` and `Excalibur.exe` for the app's own updates.
4. Copy the `LATEST` line from the run's summary page into Render.

The Mac app has no Apple certificate. So macOS may ask for the Screen Recording permission again after an update.

To test a build without a release: Actions > Release > Run workflow. The files are at the bottom of the run's page.

## Video path

```
Mac host:       ScreenCaptureKit -> tone map and Colors (hdr.rs) -> VideoToolbox -> WebRTC
Windows host:   Windows.Graphics.Capture -> GPU video processor -> Media Foundation -> WebRTC
Mac viewer:     WebRTC -> VideoToolbox -> window
Windows viewer: WebRTC -> patched webrtc-sys (tap.rs) -> Media Foundation (gpu_decode.rs) -> window
```

A viewer can pass the stream on to another viewer, who asks with "Watch from" in the people list. It sends on the video as it came (tap.rs), so only the sound is encoded again.

The WebRTC engine is Google's, through LiveKit's `libwebrtc`.

## App code

| File in `crates/app/src` | Job |
|---|---|
| `main.rs` | The window, its state and its keys |
| `screens.rs`, `widgets.rs`, `theme.rs`, `sketch.rs`, `textfield.rs` | What you see |
| `people.rs` | The left pane: who gets the picture from whom |
| `sound_card.rs` | The sound card below it, and the volume ring on each friend |
| `model.rs` | The choices in the settings. H.264 is the default codec. |
| `share_picker.rs` | Choose a display, window or app to share |
| `room.rs`, `signal.rs` | The room and its one server connection |
| `lk.rs` | The WebRTC links: one encoder for all viewers, and passing a stream on |
| `voice.rs` | Voice: its own engine and links, echo and noise taken out |
| `devices.rs` | The speakers and microphones: which ones there are, our choice, and when they change |
| `overlay.rs` | The sharer's bar on top of other apps: microphone, how many watch, Stop |
| `capture.rs`, `capture/` | Screen and sound capture for each system |
| `own_encoder.rs`, `own_encoder/` | Video encoder for each system |
| `hdr.rs`, `tone.rs`, `colors.rs` | HDR to SDR and the Colors window (Mac host) |
| `tap.rs` | Received video frames: to pass on, and for the Windows viewer |
| `gpu_decode.rs`, `frame_view.rs` | Windows viewer |
| `video_view.rs` | Mac viewer |
| `reactions.rs` | Emoji over the video. They go through the server's signal relay, so the server needs no change. |
| `glow.rs`, `awake.rs`, `snapshot.rs` | Video glow, screen stays on, Save frame |
| `metrics.rs` | The stats panel |
| `chat.rs`, `store.rs` | Chat history and saved settings |
| `update.rs` | Download, check, swap and restart |

## Rules that must hold

- Video and sound go directly between computers (STUN only, no relay).
- The encoder never sends more than the engine's target bitrate.
- Codec and Sound apply from the next Start.
- Color: sRGB primaries and transfer, BT.709 matrix, full range.
- A room has at most 10 people. Names have 1 to 64 characters.
- Saved settings stay in the folder `streamer`, so older installs keep theirs.

## Licence

MIT, see [LICENSE](LICENSE). The libraries in `vendor/` and the fonts in `crates/app/assets/fonts/` keep their own licences.
