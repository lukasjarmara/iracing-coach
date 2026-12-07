# iracing-coach

An ultra-lightweight Windows **iRacing career pace coach** in a single native `.exe` (Rust):

- **Braking countdown beeps.** Speed-compensated pips at 1.5 s, 1.0 s, 0.5 s and a final "BRAKE!" tone, all timed against a fast reference lap. Light brake brushes get a short two-tone cue instead.
- **Live dual-trace overlay.** A transparent, click-through, always-on-top window shows the last ~7 s of your brake and throttle traces (solid lines) laid over the reference lap's brake, throttle and speed traces (dashed lines). Both are aligned by lap distance. The top strip shows your live delta (`-0.24s` / `+0.31s`), a badge for the next braking zone (`Next: G3 · 108 km/h · 140m`) and the last radio call.
- **Optional NVIDIA NIM race engineer.** After each lap you get one short radio call (22 words or fewer) about your worst corner. It is only delivered while you are on track, on a straight, with iRacing reporting clear traffic (`CarLeftRight`), and only during the lap after the one it describes; stale calls are dropped. If no API key is configured, a deterministic local call is used instead.
- **Garage 61 reference laps.** Use a local CSV, or have the app download the N-th fastest clean lap with telemetry for your exact car and track layout once and cache it. The combo is identified by iRacing's numeric `CarID` and `TrackID`, matched against Garage 61's `platform` / `platform_id` catalog fields; ambiguous matches are refused rather than guessed.

Telemetry and beeps run at 60 Hz on their own thread, separate from the UI, so overlay rendering can never delay a cue. While driving the app typically uses under 1% CPU and about 30 MB of RAM.

## Quick start

1. Download `iracing-coach-windows-x64` from the GitHub Actions artifacts, or build it yourself (see below).
2. Copy `config.example.json` to `config.json` next to the exe. Fill in `garage61_token` and, optionally, `nvidia_nim_api_key`. You can also set the environment variables `GARAGE61_TOKEN` and `NVIDIA_NIM_API_KEY`.
3. Run iRacing in **borderless windowed** mode. Exclusive fullscreen hides every overlay.
4. Start the coach from a terminal:

```powershell
iracing-coach.exe                                  # live: overlay + beeps + radio
iracing-coach.exe --unlock-overlay                 # drag/resize the overlay, click "Save position"
iracing-coach.exe --beeps-only --ref fast.csv      # just the countdown, local reference lap
iracing-coach.exe --no-overlay                     # beeps + radio, console output only
iracing-coach.exe --offset 8                       # cue 8 m before the reference brake point
```

### Testing without iRacing

```powershell
# Replay your Garage 61 lap into the live overlay (loops; --replay-speed 2 for 2x)
iracing-coach.exe --replay my_lap.csv --ref fast_lap.csv

# CLI only: prints every cue, the corner-by-corner comparison JSON and the radio call
iracing-coach.exe --replay my_lap.csv --ref fast_lap.csv --headless
```

## CLI

| Flag | Meaning |
| --- | --- |
| `--live` | Live iRacing mode (default) |
| `--replay <lap.csv>` | Replay a Garage 61 CSV instead of reading iRacing |
| `--ref <ref.csv>` | Reference lap. Overrides `reference_csv` and the Garage 61 download. With `--replay` and no reference, the replayed lap is used. |
| `--headless` | With `--replay`: no window and no audio. The lap is processed instantly and the results are printed. |
| `--replay-speed <x>` | Overlay replay speed |
| `--beeps-only` | Countdown only: no overlay, no radio |
| `--no-overlay` | No window |
| `--offset <m>` | Brake-cue offset in meters (default 4.0 while learning a track) |
| `--config <path>` | Config file (default `config.json`) |
| `--unlock-overlay` | Makes the overlay movable and resizable instead of click-through, and adds a "Save position" button |

## Configuration (`config.json`)

| Key | Default | |
| --- | --- | --- |
| `garage61_token` | `""` | Garage 61 personal access token (`Authorization: Bearer`). The API only returns laps visible to this token's account (your own laps and laps shared with your teams), so the reference comes from that pool. |
| `nvidia_nim_api_key` | `""` | Empty = local fallback radio calls |
| `nvidia_nim_model` | `meta/llama-3.3-70b-instruct` | |
| `brake_offset_m` | `4.0` | Cue this many meters before the reference brake point |
| `min_brake_pct` | `12.0` | Brake % that starts a zone |
| `min_gap_pct` | `0.035` | Merge brake events closer than this fraction of a lap (trail-brake taps) |
| `include_light_zones` | `true` | Play the short cue for zones whose peak brake is under 30% |
| `enable_beeps` | `true` | |
| `enable_voice_coach` | `true` | Speak radio calls with Windows TTS |
| `g61_target_rank` | `5` | Use the N-th fastest visible clean lap with telemetry, which skips tow and alien laps (falls back to the next laps if one can't be downloaded) |
| `reference_csv` | `null` | Always use this local CSV |
| `cache_dir` | `cache` | Where downloaded laps are stored (`iracing_car_<CarID>__track_<TrackID>.csv`) |
| `overlay.*` | | `x`, `y`, `width`, `height`, `fps` (repaint rate while on track; ~4 Hz while disconnected), `trace_seconds`, `background_alpha` |

## How it works

| Module | |
| --- | --- |
| `src/irsdk.rs` | Opens `Local\IRSDKMemMapFileName` (`OpenFileMappingW` and `MapViewOfFile`) and waits on `Local\IRSDKDataValidEvent`. Parses and validates `irsdk_header` (112 bytes, `ver >= 2`, every offset/length checked against the committed, readable mapping) and `irsdk_varHeader` (144 bytes each). Copies the latest `varBuf` (highest `tickCount`) with volatile reads and re-checks its tick; on a torn read it re-reads the header and picks the newest buffer again. Session YAML is only accepted if `sessionInfoUpdate` did not change during the copy, and is parsed structurally for `WeekendInfo` (`TrackID`, `TrackDisplayName`, `TrackLength`) and the player's `DriverInfo.Drivers` entry (`CarIdx == DriverCarIdx`: `CarID`, `CarScreenName`). On other operating systems this is a stub. |
| `src/garage61.rs` | `/cars` and `/tracks` (exact `platform: "iracing"` + `platform_id` match), `/laps` (`unclean=false`, laps with downloadable telemetry only) and `/laps/{id}/csv`. Downloads are capped at 64 MiB (oversize is an error, not a truncation), parsed and checked for full-lap coverage *before* an atomic rename into `cache/`. HTTP 429 honors `Retry-After`; failed lookups are retried with bounded backoff and forgotten when iRacing disconnects. |
| `src/telemetry.rs` | CSV parsing, reference coverage validation (`<= 5%` to `>= 95%` of the lap, monotonic, no big gaps), circular braking-zone detection (a zone spanning start/finish is one zone), a 1000-bucket distance lookup (O(1) interpolated brake, throttle, speed and elapsed time) and `compare_laps` with windows that wrap across the line. |
| `src/beeps.rs` | Four 16-bit mono WAVs synthesized in RAM with 8 ms fades. Plays them with `PlaySoundW(SND_MEMORY \| SND_ASYNC)` and calls `timeBeginPeriod(1)`. The speed-compensated scheduler handles start/finish wrap-around, skips stale steps and fires a late "BRAKE!" if a tick is missed. |
| `src/overlay.rs` | The eframe/egui (glow) transparent overlay. |
| `src/nim.rs` | NVIDIA NIM chat completions on a background thread, the local fallback call, the delivery gate and Windows TTS. |
| `src/engine.rs` | The 60 Hz loop shared by live and replay modes. On each tick it plays any due cue first, then updates lap recording, delta and radio, then publishes `LiveState`. Closing the overlay sets a shared shutdown flag; the worker stops within ~50 ms and is joined before exit. |

## Build

Requires Rust 1.88 or newer (the crate's `rust-version`).

```powershell
cargo test
cargo build --release      # target\release\iracing-coach.exe
```

CI (`.github/workflows/build-windows.yml`) runs both commands on `windows-latest` and uploads the exe.
