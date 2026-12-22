use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn replay_speed_that_overflows_clock_reports_an_error() {
    let directory = tempfile::tempdir().unwrap();
    let lap = directory.path().join("lap.csv");
    let mut csv = std::fs::File::create(&lap).unwrap();
    writeln!(csv, "LapDistPct,Speed,Brake,Throttle").unwrap();
    for sample in 0..=300 {
        writeln!(csv, "{},50,0,1", f64::from(sample) / 300.0).unwrap();
    }

    let output = Command::new(env!("CARGO_BIN_EXE_iracing-coach"))
        .current_dir(directory.path())
        .args(["--no-overlay", "--beeps-only", "--replay-speed", "1e-300"])
        .arg("--replay")
        .arg(lap)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("Increase --replay-speed"), "{stderr}");
}

/// The main window holds the other end of the coach's stdin.
#[test]
fn the_coach_runs_until_its_window_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.json");
    std::fs::write(&config, "{}").unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_iracing-coach"));
    cmd.args(["--live", "--with-window", "--beeps-only", "--config"])
        .arg(&config)
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    let mut coach = cmd.spawn().unwrap();
    std::thread::sleep(Duration::from_secs(2));
    assert!(coach.try_wait().unwrap().is_none(), "stopped by itself");

    drop(coach.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(10);
    while coach.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            coach.kill().unwrap();
            panic!("still running without its window");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
