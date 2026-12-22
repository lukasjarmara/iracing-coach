//! `iracing-coach.exe` entry point. No arguments (or a telemetry file): the main window,
//! which runs the live coach alongside iRacing. Flags: the coach or debrief from the CLI.

// GUI exe on Windows: no console window on double-click. CLI runs attach to the terminal.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod setup;

use anyhow::{bail, Context, Result};
use clap::Parser;
use iracing_coach::config::Config;
use iracing_coach::engine::{
    resolve_reference, run_live, run_replay, CoachEngine, EngineOptions, Reference, Shutdown,
};
use iracing_coach::overlay::{run_overlay, LiveState, OverlayOptions, SharedState};
use iracing_coach::storage;
use iracing_coach::telemetry::load_g61_csv;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Parser, Debug)]
#[command(
    name = "iracing-coach",
    version,
    about = "Ultra-lightweight iRacing career pace coach: braking countdown beeps, live dual-trace overlay, NVIDIA NIM radio.",
    after_help = "Examples:\n  iracing-coach                                   main window; starts the coach with iRacing\n  iracing-coach --live                            live: overlay + beeps + radio\n  iracing-coach debrief stint.ibt                 corner-by-corner debrief in the terminal\n  iracing-coach --beeps-only --ref lap.csv        live beeps only\n  iracing-coach --replay my.csv --ref fast.csv    replay into the overlay\n  iracing-coach --replay my.csv --ref fast.csv --headless\n  iracing-coach --unlock-overlay                  position the overlay, then 'Save position'"
)]
struct Cli {
    /// Live mode: read iRacing telemetry (overlay + beeps + radio) without the main window.
    #[arg(long, conflicts_with = "replay")]
    live: bool,

    /// Set by the main window: stop when it is gone (stdin closes).
    #[arg(long, hide = true, requires = "live")]
    with_window: bool,

    /// Replay a Garage 61 lap CSV instead of reading iRacing.
    #[arg(long, value_name = "LAP_CSV")]
    replay: Option<PathBuf>,

    /// Reference lap CSV (overrides config `reference_csv` and Garage 61 download).
    #[arg(long = "ref", value_name = "REF_CSV")]
    reference: Option<PathBuf>,

    /// With --replay: no window, no audio; process instantly and print cues + lap analysis.
    #[arg(long, requires = "replay")]
    headless: bool,

    /// Replay speed multiplier for the overlay replay.
    #[arg(long, value_name = "X", default_value_t = 1.0)]
    replay_speed: f64,

    /// Braking countdown only: no overlay, no radio.
    #[arg(long)]
    beeps_only: bool,

    /// Run without the overlay window (beeps + radio in the console).
    #[arg(long)]
    no_overlay: bool,

    /// Cue this many meters before the reference brake point (overrides config).
    #[arg(long, value_name = "METERS", allow_negative_numbers = true)]
    offset: Option<f32>,

    /// Config file path [default: Documents/iRacing Coach/config.json].
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Open the setup window to save or update your credentials and reference CSV.
    #[arg(long, conflicts_with_all = ["live", "replay", "reference", "no_overlay", "beeps_only", "offset", "unlock_overlay", "replay_speed"])]
    setup: bool,

    /// Make the overlay draggable/resizable (not click-through) to position and save it.
    #[arg(long)]
    unlock_overlay: bool,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let gui_file = match args.as_slice() {
        [] => Some(None),
        [f] if !f.starts_with('-') && f != "debrief" && std::path::Path::new(f).is_file() => {
            Some(Some(PathBuf::from(f)))
        }
        _ => None,
    };
    if let Some(initial_file) = gui_file {
        return match iracing_coach::app::run(initial_file) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                attach_parent_console();
                eprintln!("error: {e:#}");
                ExitCode::FAILURE
            }
        };
    }
    attach_parent_console();
    if args.first().map(String::as_str) == Some("debrief") {
        return match iracing_coach::debrief::print_cli_debrief(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        };
    }
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let config_path = match &cli.config {
        Some(path) => path.clone(),
        None => storage::config_path(&std::env::current_exe()?),
    };
    if cli.setup {
        return setup::run(config_path);
    }

    let show_overlay = !(cli.no_overlay || cli.beeps_only || cli.headless);
    if show_overlay
        && cli.replay.is_none()
        && cli.reference.is_none()
        && !cli.unlock_overlay
        && !config_path.try_exists()?
    {
        // Setup and the overlay each need their own main-thread window event loop.
        let status = Command::new(std::env::current_exe()?)
            .arg("--setup")
            .arg("--config")
            .arg(&config_path)
            .status()
            .context("opening setup window")?;
        if !status.success() {
            bail!("setup window exited with {status}");
        }
        if !config_path.try_exists()? {
            // Closing setup without saving cancels this launch.
            return Ok(());
        }
    }

    let mut cfg = Config::load(&config_path)?;
    cfg.cache_dir = cfg
        .cache_dir_from(&config_path)
        .to_string_lossy()
        .into_owned();
    if let Some(off) = cli.offset {
        if !off.is_finite() {
            bail!("--offset must be a number");
        }
        cfg.brake_offset_m = off;
    }
    if !config_path.exists() {
        eprintln!(
            "[config] {} not found, using defaults (run with --setup to configure)",
            config_path.display()
        );
    }

    let opts = EngineOptions {
        audio: !cli.headless,
        radio: !cli.beeps_only,
        tts: !cli.beeps_only && !cli.headless,
        log: !show_overlay,
        headless: cli.headless,
    };
    let shutdown: Shutdown = Arc::new(AtomicBool::new(false));
    let state: SharedState = Arc::new(Mutex::new(LiveState {
        trace_seconds: f64::from(cfg.overlay.trace_seconds),
        ..LiveState::default()
    }));

    println!(
        "iracing-coach {} | brake offset {:.1} m | beeps {} | radio {} | NIM {}",
        env!("CARGO_PKG_VERSION"),
        cfg.brake_offset_m,
        if cfg.enable_beeps { "on" } else { "off" },
        if opts.radio { "on" } else { "off" },
        if cfg.nvidia_nim_api_key.is_empty() {
            "off (local fallback)"
        } else {
            "on"
        },
    );

    if let Some(lap_path) = cli.replay.clone() {
        let lap = load_g61_csv(&lap_path, cfg.sample_hz)?;
        // No --ref: use config reference, else the replayed lap itself.
        let ref_path = cli
            .reference
            .clone()
            .or_else(|| {
                cfg.reference_csv
                    .as_deref()
                    .filter(|p| !p.trim().is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| lap_path.clone());
        let reference =
            Reference::load(&ref_path, None, &cfg, None).context("loading reference lap")?;
        print!("{}", reference.describe());
        println!("Replaying {} ({} samples)", lap_path.display(), lap.len());

        let mut engine = CoachEngine::new(cfg.clone(), opts, state.clone());
        engine.set_status(&format!("REPLAY {}", file_name(&lap_path)), true);
        engine.set_reference(Some(reference));

        if cli.headless {
            run_replay(&mut engine, &lap, false, 1.0, false, &shutdown)?;
            println!("Cues fired: {}", engine.cues_fired);
            if engine.last_comparison.is_none() {
                println!("(lap incomplete or no reference: no comparison)");
            }
            return Ok(());
        }
        let speed = cli.replay_speed;
        let stop = shutdown.clone();
        let worker = move || {
            let mut engine = engine;
            run_replay(&mut engine, &lap, true, speed, true, &stop)
        };
        return run_with_optional_overlay(
            worker,
            show_overlay,
            state,
            shutdown,
            &cli,
            &cfg,
            config_path,
        );
    }

    if cli.with_window {
        std::thread::spawn(|| {
            // An orphan would beep along with the coach of the next window.
            let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
            std::process::exit(0);
        });
    }

    // Live mode (default).
    let engine = CoachEngine::new(cfg.clone(), opts, state.clone());
    let worker_cfg = cfg.clone();
    let cli_ref = cli.reference.clone();
    if let Some(p) = &cli_ref {
        // Fail fast on a bad --ref before waiting for the sim.
        resolve_reference(&cfg, Some(p), None, None)
            .with_context(|| format!("loading --ref {}", p.display()))?;
    }
    let stop = shutdown.clone();
    let worker = move || {
        run_live(engine, worker_cfg, cli_ref, stop);
        Ok(())
    };
    run_with_optional_overlay(
        worker,
        show_overlay,
        state,
        shutdown,
        &cli,
        &cfg,
        config_path,
    )
}

/// Lets a GUI-subsystem exe print to the terminal it was started from. Output that is
/// already redirected (e.g. to the coach log) is left alone.
fn attach_parent_console() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
        // SAFETY: plain Win32 call; failing (no parent console) is harmless.
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }
}

fn file_name(p: &std::path::Path) -> String {
    p.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Sets the shutdown flag when dropped, so the overlay closes even if the worker panics.
struct SignalOnDrop(Shutdown);

impl Drop for SignalOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Run `worker` (the 60 Hz loop) on a dedicated thread and the overlay on
/// the main thread (required by winit on Windows); without overlay just run the worker.
/// Closing the overlay sets `shutdown`, and the worker is joined before returning.
fn run_with_optional_overlay<F>(
    worker: F,
    show_overlay: bool,
    state: SharedState,
    shutdown: Shutdown,
    cli: &Cli,
    cfg: &Config,
    config_path: PathBuf,
) -> Result<()>
where
    F: FnOnce() -> Result<()> + Send + 'static,
{
    if !show_overlay {
        return worker();
    }
    let guard = SignalOnDrop(shutdown.clone());
    let handle = std::thread::Builder::new()
        .name("telemetry-60hz".into())
        .spawn(move || {
            let _guard = guard;
            worker()
        })
        .context("spawning telemetry thread")?;
    if cli.unlock_overlay {
        println!("Overlay unlocked: drag it into place, click 'Save position', then restart without --unlock-overlay.");
    }
    let result = run_overlay(
        state,
        OverlayOptions {
            unlock: cli.unlock_overlay,
            config_path,
            overlay: cfg.overlay.clone(),
            shutdown: shutdown.clone(),
        },
    );
    // Overlay gone (closed or failed): stop the worker and wait for it.
    shutdown.store(true, Ordering::Relaxed);
    let worker_result = handle
        .join()
        .unwrap_or_else(|_| Err(anyhow::anyhow!("telemetry thread panicked")));
    result.and(worker_result)
}
