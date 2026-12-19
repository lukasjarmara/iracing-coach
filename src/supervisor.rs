//! Runs the live coach (`--live`, its own process with the overlay) while iRacing is
//! running, so the main window can stay minimized all session without costing anything.

use crate::irsdk;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_secs(2);
/// iRacing gone this long: stop the coach (and its overlay).
const SIM_GONE_GRACE: Duration = Duration::from_secs(20);
/// A coach that keeps failing is left stopped after this many tries per iRacing session.
const MAX_FAILURES: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoachState {
    Off,
    NeedsSetup,
    WaitingForSim,
    Running,
    /// The coach exited on its own (overlay closed or an error); not restarted until
    /// iRacing restarts or the user asks.
    Exited(String),
}

impl CoachState {
    pub fn label(&self) -> &'static str {
        match self {
            CoachState::Off => "Coach off",
            CoachState::NeedsSetup => "Coach needs setup",
            CoachState::WaitingForSim => "Coach waiting for iRacing",
            CoachState::Running => "Coach running",
            CoachState::Exited(_) => "Coach stopped",
        }
    }
}

struct Inner {
    enabled: bool,
    child: Option<Child>,
    state: CoachState,
    /// Set when the overlay is closed or the coach keeps failing; cleared when iRacing
    /// disconnects.
    hold: bool,
    failures: u32,
    sim_last_seen: Option<Instant>,
    shutdown: bool,
    settings_changed: bool,
}

#[derive(Clone)]
pub struct Supervisor {
    inner: Arc<Mutex<Inner>>,
    exe: PathBuf,
    config: PathBuf,
}

impl Supervisor {
    /// Starts the background loop; `on_change` runs (on that thread) when the state changes.
    pub fn start(exe: PathBuf, config: PathBuf, on_change: impl Fn() + Send + 'static) -> Self {
        let sup = Supervisor {
            inner: Arc::new(Mutex::new(Inner {
                enabled: true,
                child: None,
                state: CoachState::WaitingForSim,
                hold: false,
                failures: 0,
                sim_last_seen: None,
                shutdown: false,
                settings_changed: false,
            })),
            exe,
            config,
        };
        let worker = sup.clone();
        let _ = std::thread::Builder::new()
            .name("coach-supervisor".into())
            .spawn(move || loop {
                let before = worker.state();
                if !worker.tick() {
                    break;
                }
                if worker.state() != before {
                    on_change();
                }
                std::thread::sleep(POLL);
            });
        sup
    }

    pub fn state(&self) -> CoachState {
        self.lock().state.clone()
    }

    pub fn enabled(&self) -> bool {
        self.lock().enabled
    }

    pub fn set_enabled(&self, on: bool) {
        let mut g = self.lock();
        g.enabled = on;
        g.hold = false;
        if on {
            g.state = CoachState::WaitingForSim;
        } else {
            kill(&mut g.child);
            g.state = CoachState::Off;
        }
    }

    /// Restarts the coach now (e.g. after settings changed) if iRacing is running.
    pub fn restart(&self) {
        let mut g = self.lock();
        kill(&mut g.child);
        g.hold = false;
        g.failures = 0;
        g.state = CoachState::WaitingForSim;
    }

    /// Stops the coach for good (app exit or update).
    pub fn shutdown(&self) {
        let mut g = self.lock();
        g.shutdown = true;
        kill(&mut g.child);
    }

    pub fn config_path(&self) -> &Path {
        &self.config
    }

    pub fn log_path(&self) -> PathBuf {
        self.config.with_file_name("coach.log")
    }

    /// True once after the settings window saved a change.
    pub fn take_settings_changed(&self) -> bool {
        std::mem::take(&mut self.lock().settings_changed)
    }

    /// Opens the coach settings window; restarts a running coach if the settings changed.
    /// `on_change` runs after a change was saved.
    pub fn open_setup(&self, on_change: impl Fn() + Send + 'static) {
        let before = std::fs::read(&self.config).ok();
        let mut cmd = Command::new(&self.exe);
        cmd.arg("--setup").arg("--config").arg(&self.config);
        prepare(&mut cmd, &self.exe);
        let Ok(mut child) = cmd.spawn() else { return };
        let sup = self.clone();
        let _ = std::thread::Builder::new()
            .name("coach-setup".into())
            .spawn(move || {
                let _ = child.wait();
                let changed = std::fs::read(&sup.config).ok() != before;
                if changed {
                    let retry = {
                        let mut g = sup.lock();
                        g.settings_changed = true;
                        // Failed starts may be down to the old settings.
                        g.enabled && (g.state == CoachState::Running || g.failures > 0)
                    };
                    if retry {
                        sup.restart();
                    }
                    on_change();
                }
            });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// One poll; false once shut down.
    fn tick(&self) -> bool {
        let mut g = self.lock();
        if g.shutdown {
            kill(&mut g.child);
            return false;
        }
        if !g.enabled {
            return true;
        }
        if let Some(child) = g.child.as_mut() {
            if let Ok(Some(status)) = child.try_wait() {
                g.child = None;
                if status.success() {
                    g.hold = true;
                    g.state = CoachState::Exited("Overlay closed".into());
                } else {
                    g.failures += 1;
                    g.hold = g.failures >= MAX_FAILURES;
                    g.state = CoachState::Exited(format!(
                        "Exited with {status}; see {}",
                        self.log_path().display()
                    ));
                }
            }
        }
        if !self.config.exists() {
            kill(&mut g.child);
            g.state = CoachState::NeedsSetup;
            return true;
        }

        let now = Instant::now();
        // Release the lock around the shared-memory probe.
        drop(g);
        let sim = irsdk::sim_connected();
        let mut g = self.lock();
        if !g.enabled || g.shutdown {
            return !g.shutdown;
        }
        if sim {
            g.sim_last_seen = Some(now);
        }
        let sim_recent = g
            .sim_last_seen
            .is_some_and(|t| now.duration_since(t) < SIM_GONE_GRACE);

        if !sim_recent {
            kill(&mut g.child);
            g.hold = false;
            g.failures = 0;
            g.state = CoachState::WaitingForSim;
        } else if g.child.is_none() && sim && !g.hold {
            match self.spawn_coach() {
                Ok(child) => {
                    g.child = Some(child);
                    g.state = CoachState::Running;
                }
                Err(e) => {
                    g.failures += 1;
                    g.hold = g.failures >= MAX_FAILURES;
                    g.state = CoachState::Exited(format!("Could not start: {e}"));
                }
            }
        }
        true
    }

    fn spawn_coach(&self) -> std::io::Result<Child> {
        let log = std::fs::File::create(self.log_path())?;
        let mut cmd = Command::new(&self.exe);
        cmd.arg("--live").arg("--config").arg(&self.config);
        prepare(&mut cmd, &self.exe);
        cmd.stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log));
        cmd.spawn()
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        kill(&mut self.child);
    }
}

fn kill(child: &mut Option<Child>) {
    if let Some(mut c) = child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

fn prepare(cmd: &mut Command, exe: &Path) {
    cmd.current_dir(exe.parent().unwrap_or(Path::new(".")))
        .stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
}
