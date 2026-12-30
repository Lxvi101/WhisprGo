# WhisprGo for Windows

A native Windows port of WhisprGo, written in Rust with [GPUI](https://www.gpui.rs) and
[gpui-component](https://github.com/longbridge/gpui-component). It lives next to the
macOS app and shares its behaviour: hold a key, speak, release, and the text appears
where you were typing.

- **Push to talk:** hold **Num 0** (works with NumLock on or off). **Ctrl + Num 0**
  starts/stops hands-free dictation; pressing Ctrl while holding Num 0 locks it.
- **Modes:** Fast (on device), Pro (Instruct cleanup with GPT-5.6 Luna, or Gemini 3.5
  Transcribe), ChatGPT (your ChatGPT plan via browser sign-in). Double-tap Right Shift
  to switch; Right Ctrl + Right Shift cycles Pro profiles; Ctrl + Alt + V pastes the
  last dictation. Every shortcut can be changed in Settings.
- **On-device models:** Parakeet TDT 0.6B v3 (default, 25 European languages) and
  Whisper Tiny/Base/Small/Large v3 Turbo, through sherpa-onnx (ONNX Runtime, CPU).
  Phonon 2.5 needs MLX/Metal and is Mac only.
- **Insertion:** paste (the clipboard is restored afterwards) or Unicode typing.
  Windows that run as administrator cannot receive input from a normal app; WhisprGo
  then copies the text and says so.
- **Pro context:** nearby text is read with UI Automation (never from password fields).
- **Microphones:** WASAPI, 16 kHz mono. Bluetooth headset microphones are never used
  unless you allow them, so headphones keep their high-quality profile.
- **Tray icon** with mode, recent dictations, and Settings; a click-through recording
  pill at the bottom of the active monitor.
- **History** of the last 50 dictations with audio, re-run, and copy.

## Install

Download `WhisprGo-<version>-windows-x64.zip` from
[Releases](https://github.com/Lxvi101/WhisprGo/releases/latest), extract the whole folder
somewhere permanent, and run `WhisprGo.exe`. Keep the files together. The build is not
code-signed yet, so SmartScreen may warn: choose **More info > Run anyway**.

## Building

Requirements: Rust 1.90+ (MSVC toolchain), Visual Studio 2022 Build Tools with the
Windows 11 SDK. No CMake, Clang, or CUDA is needed. `ffmpeg` on `PATH` is optional and
only used by the command line for formats Media Foundation cannot read.

```powershell
cd windows
cargo build --release            # target\release\WhisprGo.exe and whisprgo-cli.exe
cargo test --workspace --exclude whisprgo
```

No model is downloaded until you press **Download** in Settings > Models (Parakeet:
about 670 MB). Models are stored in `%LOCALAPPDATA%\WhisprGo\Models`.

`.github/workflows/windows.yml` tests this workspace and packages
`WhisprGo-<version>-windows-x64.zip`: both programs, the sherpa-onnx and ONNX Runtime
libraries, and the Visual C++ runtime.

## Command line

`whisprgo-cli` transcribes audio and video files with the same modes, settings,
profiles, keys, and sign-in as the app:

```powershell
whisprgo-cli transcribe -m fast lecture.mp4 > lecture.txt
whisprgo-cli transcribe -m chatgpt -t -o $HOME\Transcripts D:\Course
whisprgo-cli modes
whisprgo-cli transcribe -m fast --download lecture.mp4   # fetch a missing model first
```

Long recordings are split at quiet moments (`--chunk`), cloud modes send several
sections at once (`--jobs`), and finished files are skipped on the next run. Copy it as
`whisprgo.com` next to `WhisprGo.exe` to call it as `whisprgo` (a `.com` name wins over
`.exe` on Windows and avoids the case-insensitive clash with `WhisprGo.exe`).

## Where data lives

| What | Where |
| --- | --- |
| Settings, Pro profiles | `%APPDATA%\WhisprGo` |
| Models, history, logs | `%LOCALAPPDATA%\WhisprGo` |
| API keys, ChatGPT session | `%LOCALAPPDATA%\WhisprGo\Secrets`, encrypted with DPAPI for your Windows account |

`WHISPRGO_HOME` moves everything under one folder (useful for testing).
`WHISPRGO_OPENAI_API_KEY` and `WHISPRGO_GOOGLE_API_KEY` override saved keys.
`WHISPRGO_LOG=debug` raises log detail.

## Layout

| Crate | Purpose |
| --- | --- |
| `app` | GPUI app: engine, Settings window, overlay, tray, history, autostart |
| `crates/core` | Settings, modes, model catalog, hotkey model, profiles, paths, DPAPI secrets |
| `crates/audio` | WASAPI capture, device routing, WAV, Media Foundation/ffmpeg decoding |
| `crates/input` | Low-level keyboard hook, text insertion, UI Automation context |
| `crates/cloud` | OpenAI, Instruct Pro, Gemini, ChatGPT (OAuth + transcription) clients |
| `crates/asr` | sherpa-onnx runtime and model downloads |
| `crates/cli` | `whisprgo-cli` |

## Not yet done

- Installer, code signing, and update checks. Updating means replacing the folder.
- TinyASR and Cohere Transcribe 2 Nano, which the Mac app offers.
- Phonon 2.5 (needs a non-MLX runtime).
