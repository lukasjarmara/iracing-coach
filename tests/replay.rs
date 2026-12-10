use std::io::Write;
use std::process::Command;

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
